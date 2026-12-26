//! On-demand output from local CLI session logs. Only counters and opaque event
//! keys stay in memory. The webview gets minute totals, never transcript data.
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::SystemTime;
use swarmyard::forecast::measured_usage;
use swarmyard::provider::{QUOTA_WEEKLY, Reading};
use swarmyard::server::StatusResult;

const HOUR: i64 = 3600;
const BLOCK: u64 = 512 * 1024;

#[derive(Default, Serialize)]
pub struct Output {
    codex: Option<u64>,
    claude: Option<u64>,
    minutes: Vec<u64>,
    per_hour: u64,
    targets: Targets,
    estimating: bool,
    partial: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Codex,
    Claude,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Window {
    start: Timestamp,
    end: Timestamp,
    reset: Timestamp,
    points: f64,
    left: f64,
}

pub type Windows = BTreeMap<&'static str, Window>;
type Targets = BTreeMap<&'static str, u64>;
type Roots = [(Source, PathBuf); 2];

pub fn windows(status: &StatusResult, history: &[Reading]) -> Windows {
    let mut windows = Windows::new();
    let since = status.now - SignedDuration::from_hours(12);
    for source in [Source::Claude, Source::Codex] {
        let name = source.name();
        let Some(p) = status
            .providers
            .iter()
            .find(|p| p.provider == name && p.state == "fresh")
        else {
            continue;
        };
        let Some(q) = p.quotas.iter().find(|q| q.quota == QUOTA_WEEKLY) else {
            continue;
        };
        // Local logs don't reliably distinguish accounts. Never assign one
        // account's output to another account's quota.
        let [a] = q.accounts.as_slice() else { continue };
        if a.stale || a.inactive || a.resets_at <= status.now || !a.account.is_empty() {
            continue;
        }
        let Some((start, end, points)) = measured_usage(name, &q.quota, a, history, since) else {
            continue;
        };
        if end > status.now || end >= a.resets_at {
            continue;
        }
        windows.insert(
            name,
            Window {
                start,
                end,
                reset: a.resets_at,
                points,
                left: (100.0 - a.used_pct).max(0.0),
            },
        );
    }
    windows
}

impl Window {
    fn target(&self, tokens: u64, now: i64) -> Option<u64> {
        if tokens == 0 || self.reset.as_second() <= now {
            return None;
        }
        let hours = self.reset.duration_since(self.end).as_secs_f64() / HOUR as f64;
        Some((tokens as f64 / self.points * self.left / hours).round() as u64)
    }
}

struct Event {
    at: Timestamp,
    tokens: u64,
    key: Key,
}

#[derive(Hash, Eq, PartialEq)]
enum Key {
    Codex(Timestamp, u64),
    Claude(String),
}

#[derive(Deserialize)]
struct Usage {
    output_tokens: u64,
}

#[derive(Deserialize)]
struct Info {
    last_token_usage: Usage,
    total_token_usage: Usage,
}

#[derive(Deserialize)]
struct Payload {
    r#type: String,
    info: Option<Info>,
}

#[derive(Deserialize)]
struct Message {
    id: String,
    usage: Usage,
}

#[derive(Deserialize)]
struct Record {
    timestamp: String,
    r#type: String,
    payload: Option<Payload>,
    message: Option<Message>,
}

fn event(source: Source, line: &[u8]) -> Option<Event> {
    let line = std::str::from_utf8(line).ok()?;
    if !line.contains("\"output_tokens\"") {
        return None;
    }
    let record: Record = serde_json::from_str(line).ok()?;
    let at = record.timestamp.parse().ok()?;
    let (key, tokens) = match (source, record.r#type.as_str()) {
        (Source::Codex, "event_msg") => {
            let payload = record.payload?;
            if payload.r#type != "token_count" {
                return None;
            }
            let info = payload.info?;
            (
                Key::Codex(at, info.total_token_usage.output_tokens),
                info.last_token_usage.output_tokens,
            )
        }
        (Source::Claude, "assistant") => {
            let message = record.message?;
            (Key::Claude(message.id), message.usage.output_tokens)
        }
        _ => return None,
    };
    Some(Event { at, key, tokens })
}

#[derive(Default)]
struct Tail {
    offset: u64,
    events: Vec<Event>,
    last_total: Option<u64>,
}

impl Tail {
    // A resumed session can be several GB. Read backwards as far as the
    // preceding report on first open, then only complete, newly appended lines.
    fn update(&mut self, file: &mut File, source: Source, end: u64, cutoff: i64) -> io::Result<()> {
        if end < self.offset {
            *self = Self::default();
        }
        let mut start = end;
        let mut boundary = end;
        let mut next = self.offset;
        let mut added = Vec::new();
        let mut line = Vec::new();
        while start > self.offset {
            start = start.saturating_sub(BLOCK).max(self.offset);
            file.seek(SeekFrom::Start(start))?;
            let mut reader = BufReader::new(file.take(boundary - start));
            let mut pos = start;
            if start != self.offset {
                // Leave the line that crosses this boundary to the previous block.
                // One unusually long line may span several blocks.
                let skipped = (&mut reader).take(BLOCK).skip_until(b'\n')?;
                if skipped as u64 == BLOCK && start + BLOCK < boundary {
                    continue;
                }
                pos += skipped as u64;
            }
            boundary = pos;
            let first = added.len();
            while pos < end {
                line.clear();
                // Tool attachments can be large. Bound the scratch buffer.
                const MAX_LINE: u64 = 16 * 1024 * 1024;
                let mut size = (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line)? as u64;
                if line.ends_with(b"\n") {
                    if let Some(report) = event(source, &line) {
                        added.push(report);
                    }
                } else if size == MAX_LINE {
                    // Oversized context snapshots aren't usage reports. Skip
                    // them without losing the reports on either side.
                    size += reader.skip_until(b'\n')? as u64;
                } else {
                    break;
                }
                pos += size;
                next = next.max(pos);
            }
            added[first..].reverse();
            if added.last().is_some_and(|e| e.at.as_second() <= cutoff) {
                break;
            }
        }
        self.offset = next;
        for report in added.into_iter().rev() {
            // Codex can emit the same cumulative reading again on rate limit updates.
            if let Key::Codex(_, total) = report.key
                && self.last_total.replace(total) == Some(total)
            {
                continue;
            }
            if report.at.as_second() > cutoff {
                self.events.push(report);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Meter {
    files: HashMap<PathBuf, Tail>,
    last_scan: Option<i64>,
    cutoff: Option<i64>,
}

impl Meter {
    fn sample(&mut self, roots: Roots, now: i64, windows: &Windows) -> Output {
        let cutoff = windows
            .values()
            .map(|w| w.start.as_second() - 1)
            .fold(now - HOUR, i64::min);
        // If a quota has only just gained enough history, include the older
        // reports in previously opened files as well.
        if self.cutoff.is_some_and(|old| cutoff < old) {
            self.files.clear();
            self.last_scan = None;
        }
        self.cutoff = Some(cutoff);
        let mut output = Output {
            minutes: vec![0; 60],
            ..Output::default()
        };
        // Follow active files every second. Discover new or resumed sessions
        // separately so each tick doesn't stat years of archived logs.
        let discover = self
            .last_scan
            .is_none_or(|last| !(0..10).contains(&(now - last)));
        if discover {
            self.last_scan = Some(now);
        }
        let mut keep = HashSet::new();
        let mut reports = HashMap::new();
        for (source, root) in roots {
            match root.try_exists() {
                Ok(false) => continue,
                Err(_) => {
                    output.partial = true;
                    continue;
                }
                Ok(true) => {}
            }
            let mut files = Vec::new();
            if discover {
                if collect(&root, 3, cutoff, &mut files).is_err() {
                    self.last_scan = None;
                    output.partial = true;
                    continue;
                }
            } else {
                for path in self.files.keys().filter(|path| path.starts_with(&root)) {
                    match path.symlink_metadata() {
                        Ok(meta) if meta.is_file() => files.push((path.clone(), meta.len())),
                        Err(err) if err.kind() != io::ErrorKind::NotFound => output.partial = true,
                        _ => {}
                    }
                }
            }
            let total = match source {
                Source::Codex => &mut output.codex,
                Source::Claude => &mut output.claude,
            };
            *total = Some(0);
            for (path, len) in files {
                let tail = self.files.entry(path.clone()).or_default();
                if len != tail.offset
                    && File::open(&path)
                        .and_then(|mut file| tail.update(&mut file, source, len, cutoff))
                        .is_err()
                {
                    output.partial = true;
                }
                keep.insert(path);
            }
        }
        self.files.retain(|path, _| keep.contains(path));
        for tail in self.files.values_mut() {
            tail.events.retain(|e| e.at.as_second() > cutoff);
            for e in &tail.events {
                if e.at.as_second() <= now {
                    // Claude repeats usage for each block of the same assistant message.
                    let best = reports.entry(&e.key).or_insert(e);
                    if (e.tokens, e.at) > (best.tokens, best.at) {
                        *best = e;
                    }
                }
            }
        }
        // A weighted mean over the last minute smooths batched reports.
        // Weights 60, 59, …, 1 sum to 1830. A steady 1 token/s gives 3600/h.
        let mut weighted = 0u128;
        let mut matched = HashMap::new();
        for e in reports.values() {
            let source = match e.key {
                Key::Codex(..) => Source::Codex,
                Key::Claude(_) => Source::Claude,
            };
            if let Some(window) = windows.get(source.name())
                && e.at > window.start
                && e.at <= window.end
            {
                *matched.entry(source).or_insert(0u64) += e.tokens;
            }
            let age = now - e.at.as_second();
            if age >= HOUR {
                continue;
            }
            if age < 60 {
                weighted += u128::from(e.tokens) * (60 - age) as u128;
            }
            let index = 59 - (age / 60) as usize;
            output.minutes[index] += e.tokens;
            let total = match source {
                Source::Codex => &mut output.codex,
                Source::Claude => &mut output.claude,
            };
            *total.get_or_insert(0) += e.tokens;
        }
        if !output.partial {
            for (source, tokens) in matched {
                let name = source.name();
                if let Some(target) = windows[name].target(tokens, now) {
                    output.targets.insert(name, target);
                }
            }
        }
        output.per_hour = ((weighted * 3600 + 915) / 1830) as u64;
        output
    }
}

// Codex uses year/month/day and Claude Code uses project/session/subagents.
// Do not follow links or read files from unrelated subtrees.
fn collect(
    dir: &Path,
    depth: usize,
    cutoff: i64,
    files: &mut Vec<(PathBuf, u64)>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() && depth > 0 {
            collect(&path, depth - 1, cutoff, files)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
            let meta = entry.metadata()?;
            let modified = meta
                .modified()?
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default();
            if modified.as_secs() as i64 > cutoff {
                files.push((path, meta.len()));
            }
        }
    }
    Ok(())
}

// The initial history scan can take seconds on large sessions. Keep it
// off the live tick and reuse it until a provider reports a new reading.
#[derive(Default)]
struct Reader {
    live: Meter,
    history: Arc<Mutex<Meter>>,
    windows: Windows,
    targets: Arc<OnceLock<Targets>>,
}

impl Reader {
    fn read(&mut self, roots: Roots, now: i64, windows: &Windows) -> Output {
        let mut output = self.live.sample(roots.clone(), now, &Windows::new());
        if windows != &self.windows {
            self.windows.clone_from(windows);
            self.targets = Arc::default();
            if !windows.is_empty() {
                let windows = windows.clone();
                let history = self.history.clone();
                let targets = self.targets.clone();
                std::thread::spawn(move || {
                    let result = history
                        .lock()
                        .map(|mut meter| meter.sample(roots, now, &windows).targets);
                    let _ = targets.set(result.unwrap_or_default());
                });
            }
        }
        if !output.partial && !windows.is_empty() {
            if let Some(targets) = self.targets.get() {
                for (&name, &target) in targets {
                    if windows[name].reset.as_second() > now {
                        output.targets.insert(name, target);
                    }
                }
            } else {
                output.estimating = true;
            }
        }
        output
    }
}

pub fn read(windows: &Windows) -> Result<Output, String> {
    static READER: LazyLock<Mutex<Reader>> = LazyLock::new(Mutex::default);
    let home = std::env::home_dir().ok_or("Home folder unavailable")?;
    let root = |var, default: &str| {
        std::env::var_os(var)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(default))
    };
    let roots = [
        (Source::Codex, root("CODEX_HOME", ".codex").join("sessions")),
        (
            Source::Claude,
            root("CLAUDE_CONFIG_DIR", ".claude").join("projects"),
        ),
    ];
    let mut reader = READER.lock().map_err(|_| "Output unavailable")?;
    Ok(reader.read(roots, Timestamp::now().as_second(), windows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn codex(at: &str, total: u64, tokens: u64) -> String {
        serde_json::json!({"type":"event_msg","timestamp":at,"payload":{"type":"token_count",
            "info":{"last_token_usage":{"output_tokens":tokens,"input_tokens":800},
            "total_token_usage":{"output_tokens":total}}}})
        .to_string()
    }

    fn claude(at: &str, tokens: u64) -> String {
        serde_json::json!({"type":"assistant","timestamp":at,"message":{"id":"a","usage":{
            "output_tokens":tokens,"cache_read_input_tokens":4096}}})
        .to_string()
    }

    #[test]
    fn target_counts_only_matching_output_and_keeps_old_tokens_out_of_the_live_hour() {
        let root = std::env::temp_dir().join(format!("swarmyard-target-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let roots = [
            (Source::Codex, root.clone()),
            (Source::Claude, root.join("missing")),
        ];
        let start = "2026-01-01T08:00:00Z";
        let end = "2026-01-01T11:00:00Z";
        let now = "2026-01-01T12:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_second();
        let window = Window {
            start: start.parse().unwrap(),
            end: end.parse().unwrap(),
            reset: "2026-01-01T21:00:00Z".parse().unwrap(),
            points: 10.0,
            left: 50.0,
        };
        assert_eq!(window.target(0, now), None);
        assert_eq!(window.target(100, window.reset.as_second()), None);
        let windows = Windows::from([("codex", window)]);
        let mut log = File::create(root.join("log.jsonl")).unwrap();
        writeln!(log, "{}", codex(start, 10, 10)).unwrap();
        writeln!(log, "{}", codex("2026-01-01T09:30:00Z", 70, 60)).unwrap();
        writeln!(log, "{}", codex(end, 110, 40)).unwrap();
        writeln!(log, "{}", codex("2026-01-01T11:59:59Z", 200, 90)).unwrap();
        let sample = Meter::default().sample(roots, now, &windows);
        // 100 tokens / 10 points × 50 remaining points / 10 hours.
        assert_eq!(sample.targets["codex"], 50);
        assert_eq!(sample.codex, Some(90));
        assert_eq!(sample.minutes.iter().sum::<u64>(), 90);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rolling_counts_handle_replay_partial_appends_and_expiry() {
        let root = std::env::temp_dir().join(format!("swarmyard-output-{}", std::process::id()));
        let roots = [
            (Source::Codex, root.join("sessions")),
            (Source::Claude, root.join("projects")),
        ];
        let now = "2026-01-01T12:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_second();
        let mut meter = Meter::default();
        assert_eq!(
            meter
                .sample(roots.clone(), now - 10, &Windows::new())
                .claude,
            None
        );
        let agents = roots[1].1.join("project/session/subagents");
        fs::create_dir_all(&agents).unwrap();
        fs::create_dir_all(&roots[0].1).unwrap();
        let file = roots[0].1.join("a.jsonl");
        let before = "2026-01-01T11:00:00Z";
        let first = "2026-01-01T11:00:05Z";
        let latest = "2026-01-01T11:59:58Z";
        let next = codex(latest, 116, 10);
        let mut log = File::create(&file).unwrap();
        writeln!(log, "{}", codex(before, 100, 99)).unwrap();
        writeln!(log, "{}", codex(first, 100, 99)).unwrap();
        writeln!(log, "{}", codex(first, 106, 6)).unwrap();
        writeln!(log, "{}", "x".repeat(16 * 1024 * 1024 + 7)).unwrap();
        write!(log, "{next}").unwrap();
        let claude_log = format!(
            "{}\n{}\n{}\n",
            claude(latest, 1),
            claude(latest, 7),
            claude(latest, 7)
        );
        fs::write(agents.join("b.jsonl"), &claude_log).unwrap();
        fs::write(agents.join("c.jsonl"), &claude_log).unwrap();
        let sample = meter.sample(roots.clone(), now, &Windows::new());
        assert_eq!((sample.codex, sample.claude), (Some(6), Some(7)));
        assert_eq!((sample.minutes[0], sample.minutes[59]), (6, 7));
        writeln!(log).unwrap();
        writeln!(log, "{}", codex("2026-01-01T11:59:59Z", 116, 10)).unwrap();
        let tick = meter.sample(roots.clone(), now, &Windows::new());
        assert_eq!(tick.minutes[59], 17);
        assert_eq!(tick.per_hour, 1940);
        let later = meter.sample(roots.clone(), now + 1, &Windows::new());
        assert_eq!(later.per_hour, 1906);
        assert_eq!(later.minutes, tick.minutes);
        assert_eq!(
            meter.sample(roots.clone(), now + 5, &Windows::new()).codex,
            Some(10)
        );
        let idle = meter.sample(roots.clone(), now + 60, &Windows::new());
        assert_eq!(idle.minutes[59], 0);
        assert_eq!(idle.per_hour, 0);
        fs::write(file, b"").unwrap();
        assert_eq!(
            meter.sample(roots.clone(), now + 65, &Windows::new()).codex,
            Some(0)
        );
        assert_eq!(
            meter.sample(roots, now + 3600, &Windows::new()).claude,
            Some(0)
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
