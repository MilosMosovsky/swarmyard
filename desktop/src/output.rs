//! On-demand output from local CLI session logs. Only counters and opaque event
//! keys stay in memory. The webview gets minute totals, never transcript data.
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::SystemTime;
use swarmyard::forecast::measured_usage;
use swarmyard::provider::{QUOTA_WEEKLY, Reading};
use swarmyard::server::StatusResult;

const HOUR: i64 = 3600;
const PACE_HOURS: i64 = 3;
const BLOCK: u64 = 512 * 1024;

#[derive(Default, Serialize)]
pub struct Output {
    codex: Option<u64>,
    claude: Option<u64>,
    minutes: Vec<u64>,
    per_hour: u64,
    pace_tokens: BTreeMap<&'static str, u64>,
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
type Roots = Vec<(Source, PathBuf)>;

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
    report(source, serde_json::from_str(line).ok()?)
}

fn report(source: Source, record: Record) -> Option<Event> {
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
    metadata: Option<fs::Metadata>,
    checkpoint: u64,
    offset: u64,
    events: Vec<Event>,
    last_total: Option<u64>,
}

// Check the append boundary without retaining transcript bytes. A truncate and
// rewrite between ticks can leave a longer file with the same inode.
fn checkpoint(file: &mut File, offset: u64) -> io::Result<u64> {
    let mut buffer = [0; 4096];
    let start = offset.saturating_sub(buffer.len() as u64);
    file.seek(SeekFrom::Start(start))?;
    let bytes = &mut buffer[..(offset - start) as usize];
    file.read_exact(bytes)?;
    let mut hash = DefaultHasher::new();
    hash.write(bytes);
    Ok(hash.finish())
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(not(unix))]
    {
        a.created().ok() == b.created().ok()
    }
}

impl Tail {
    fn refresh(
        &mut self,
        path: &Path,
        meta: fs::Metadata,
        source: Source,
        cutoff: i64,
    ) -> io::Result<()> {
        if let Some(old) = &self.metadata {
            if !same_file(old, &meta) || meta.len() < old.len() {
                *self = Self::default();
            } else if meta.len() == old.len() {
                if meta.modified()? == old.modified()? {
                    return Ok(());
                }
                *self = Self::default();
            }
        }
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        if self.offset > 0
            && (meta.len() < self.offset || checkpoint(&mut file, self.offset)? != self.checkpoint)
        {
            *self = Self::default();
        }
        self.update(&mut file, source, meta.len(), cutoff)?;
        self.metadata = Some(meta);
        Ok(())
    }

    // A resumed session can be several GB. Read backwards as far as the
    // preceding report on first open, then only complete, newly appended lines.
    fn update(&mut self, file: &mut File, source: Source, end: u64, cutoff: i64) -> io::Result<()> {
        let mut start = end;
        let mut boundary = end;
        let mut next = self.offset;
        let mut added = Vec::new();
        let mut line = Vec::new();
        while start > self.offset {
            start = start.saturating_sub(BLOCK).max(self.offset);
            file.seek(SeekFrom::Start(start))?;
            let limit = boundary;
            let mut reader = BufReader::new(&mut *file);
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
            while pos < limit {
                line.clear();
                // Tool attachments can be large. Bound the scratch buffer.
                const MAX_LINE: u64 = 16 * 1024 * 1024;
                let mut size = (&mut reader)
                    .take(MAX_LINE.min(limit - pos))
                    .read_until(b'\n', &mut line)? as u64;
                if line.ends_with(b"\n") {
                    if let Some(report) = event(source, &line) {
                        added.push(report);
                    }
                } else if size == MAX_LINE {
                    // Locate a complete line, then stream it so large attachments
                    // in otherwise valid reports don't grow the scratch buffer.
                    size += (&mut reader).take(limit - pos - size).skip_until(b'\n')? as u64;
                    reader.seek(SeekFrom::Start(pos + size - 1))?;
                    let mut last = [0];
                    reader.read_exact(&mut last)?;
                    if last[0] != b'\n' {
                        break;
                    }
                    reader.seek(SeekFrom::Start(pos))?;
                    match serde_json::from_reader((&mut reader).take(size)) {
                        Ok(record) => added.extend(report(source, record)),
                        Err(err) if err.is_io() => return Err(err.into()),
                        Err(_) => {
                            reader.seek(SeekFrom::Start(pos + size))?;
                        }
                    }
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
        self.checkpoint = checkpoint(file, next)?;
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
    scan_partial: bool,
    cutoff: Option<i64>,
}

impl Meter {
    fn sample(&mut self, roots: Roots, now: i64, windows: &Windows) -> Output {
        let cutoff = windows
            .values()
            .map(|w| w.start.as_second() - 1)
            .fold(now - PACE_HOURS * HOUR, i64::min);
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
        // A history result is cached for the whole window, so always discover
        // sessions when matching a new reading, even after a quick refresh.
        let discover = !windows.is_empty()
            || self
                .last_scan
                .is_none_or(|last| !(0..10).contains(&(now - last)));
        if discover {
            self.last_scan = Some(now);
            self.scan_partial = false;
        }
        let mut keep = HashSet::new();
        let mut reports = HashMap::new();
        for (source, root) in roots {
            // A log folder may itself be a link. Links below it are not followed.
            let Some(meta) = readable(root.metadata(), &mut output.partial) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            if discover {
                collect(&root, source, 0, cutoff, &mut files, &mut self.scan_partial);
            } else {
                let mut checked = HashSet::new();
                for path in self.files.keys().filter(|path| path.starts_with(&root)) {
                    if checked_path(&root, path, &mut checked, &mut self.scan_partial)
                        && let Some(meta) =
                            readable(path.symlink_metadata(), &mut self.scan_partial)
                        && meta.is_file()
                    {
                        files.push((path.clone(), meta));
                    }
                }
            }
            let total = match source {
                Source::Codex => &mut output.codex,
                Source::Claude => &mut output.claude,
            };
            *total = Some(0);
            for (path, meta) in files {
                let tail = self.files.entry(path.clone()).or_default();
                if let Err(err) = tail.refresh(&path, meta, source, cutoff) {
                    if err.kind() == io::ErrorKind::NotFound {
                        continue;
                    }
                    // Retry next tick without showing stale events in the meantime.
                    output.partial = true;
                    *tail = Tail::default();
                }
                keep.insert(path);
            }
        }
        output.partial |= self.scan_partial;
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
            // The target may need older reports. Keep both display windows independent.
            if age < PACE_HOURS * HOUR {
                *output.pace_tokens.entry(source.name()).or_default() += e.tokens;
            }
            if age >= HOUR {
                continue;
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
        // Include quiet minutes, even immediately after opening the popup.
        let total: u64 = output.pace_tokens.values().sum();
        output.per_hour = (total + PACE_HOURS as u64 / 2) / PACE_HOURS as u64;
        output
    }
}

// A parent may have become a link since discovery. Check from the root out,
// once per active directory per tick, before looking at anything beneath it.
fn checked_path(
    root: &Path,
    path: &Path,
    checked: &mut HashSet<PathBuf>,
    partial: &mut bool,
) -> bool {
    let Some(relative) = path.strip_prefix(root).ok().and_then(Path::parent) else {
        return false;
    };
    let mut parent = root.to_owned();
    for component in relative {
        parent.push(component);
        if checked.contains(&parent) {
            continue;
        }
        if !readable(parent.symlink_metadata(), partial).is_some_and(|meta| meta.is_dir()) {
            return false;
        }
        checked.insert(parent.clone());
    }
    true
}

// A disappearing log is normal. Other failures make the reading a lower
// bound, but shouldn't discard readable sessions from the same provider.
fn readable<T>(result: io::Result<T>, partial: &mut bool) -> Option<T> {
    result
        .map_err(|err| *partial |= err.kind() != io::ErrorKind::NotFound)
        .ok()
}

fn collect(
    dir: &Path,
    source: Source,
    depth: usize,
    cutoff: i64,
    files: &mut Vec<(PathBuf, fs::Metadata)>,
    partial: &mut bool,
) {
    let Some(entries) = readable(fs::read_dir(dir), partial) else {
        return;
    };
    for entry in entries {
        let Some(entry) = readable(entry, partial) else {
            continue;
        };
        let Some(kind) = readable(entry.file_type(), partial) else {
            continue;
        };
        if kind.is_dir() {
            // Codex uses year/month/day. Claude uses project/session/subagents,
            // with workflow agents one directory below subagents/workflows.
            let descend = match source {
                Source::Codex => depth < 3,
                Source::Claude => match depth {
                    0 | 1 | 4 => true,
                    2 => entry.file_name() == "subagents",
                    3 => entry.file_name() == "workflows",
                    _ => false,
                },
            };
            if descend {
                collect(&entry.path(), source, depth + 1, cutoff, files, partial);
            }
        } else if kind.is_file()
            && (source == Source::Codex || matches!(depth, 1 | 3 | 5))
            && entry.path().extension().is_some_and(|ext| ext == "jsonl")
            && let Some(meta) = readable(entry.metadata(), partial)
            && let Some(modified) = readable(meta.modified(), partial)
            && modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
                > cutoff
        {
            files.push((entry.path(), meta));
        }
    }
}

// The initial history scan can take seconds on large sessions. Keep it
// off the live tick and reuse it until a provider reports a new reading.
#[derive(Default)]
struct Reader {
    live: Meter,
    history: Arc<Mutex<Meter>>,
    windows: Windows,
    targets: Arc<OnceLock<Option<Targets>>>,
    retry_after: i64,
}

impl Reader {
    fn read(&mut self, roots: Roots, now: i64, windows: &Windows) -> Output {
        let mut output = self.live.sample(roots.clone(), now, &Windows::new());
        let retry =
            !output.partial && now >= self.retry_after && matches!(self.targets.get(), Some(None));
        if windows != &self.windows || retry {
            // Retry once promptly, then limit repeated failures to discovery cadence.
            self.retry_after = now + if retry { 10 } else { 1 };
            self.windows.clone_from(windows);
            self.targets = Arc::default();
            if !windows.is_empty() {
                let windows = windows.clone();
                let history = self.history.clone();
                let targets = self.targets.clone();
                std::thread::spawn(move || {
                    let result = history.lock().ok().and_then(|mut meter| {
                        let sample = meter.sample(roots, now, &windows);
                        (!sample.partial).then_some(sample.targets)
                    });
                    let _ = targets.set(result);
                });
            }
        }
        if !output.partial && !windows.is_empty() {
            let result = self.targets.get();
            if let Some(Some(targets)) = result {
                for (&name, &target) in targets {
                    if windows[name].reset.as_second() > now {
                        output.targets.insert(name, target);
                    }
                }
            } else {
                output.estimating = result.is_none();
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
    let roots = vec![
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

    const AT: &str = "2026-01-01T11:00:00Z";

    fn now() -> i64 {
        AT.parse::<Timestamp>().unwrap().as_second()
    }

    fn window(name: &'static str) -> Windows {
        Windows::from([(
            name,
            Window {
                start: "2026-01-01T08:00:00Z".parse().unwrap(),
                end: AT.parse().unwrap(),
                reset: "2026-01-01T21:00:00Z".parse().unwrap(),
                points: 10.0,
                left: 50.0,
            },
        )])
    }

    struct Logs(PathBuf);

    impl Logs {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("swarmyard-{name}-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn roots(&self) -> Roots {
            vec![
                (Source::Codex, self.0.join("sessions")),
                (Source::Claude, self.0.join("projects")),
            ]
        }

        fn write(&self, path: &str, record: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("{record}\n")).unwrap();
            path
        }
    }

    impl Drop for Logs {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn unrelated_claude_subtrees_are_ignored() {
        let logs = Logs::new("unrelated");
        logs.write("projects/p/s/tools/agent.jsonl", &claude(AT, 1830));
        assert_eq!(
            Meter::default()
                .sample(logs.roots(), now(), &Windows::new())
                .per_hour,
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_log_roots_are_read() {
        let logs = Logs::new("linked-root");
        logs.write("elsewhere/p/s.jsonl", &claude(AT, 1830));
        std::os::unix::fs::symlink(logs.0.join("elsewhere"), logs.0.join("projects")).unwrap();
        let mut meter = Meter::default();
        // The first sample discovers the files, the second follows the known ones.
        for _ in 0..2 {
            let sample = meter.sample(logs.roots(), now(), &Windows::new());
            assert_eq!((sample.claude, sample.per_hour), (Some(1830), 610));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cached_paths_do_not_follow_replaced_parent_links() {
        let logs = Logs::new("linked");
        logs.write("projects/p/s.jsonl", &claude(AT, 500));
        let mut meter = Meter::default();
        assert_eq!(
            meter.sample(logs.roots(), now(), &Windows::new()).per_hour,
            167
        );
        fs::rename(logs.0.join("projects/p"), logs.0.join("old")).unwrap();
        logs.write("outside/s.jsonl", &claude(AT, 1830));
        std::os::unix::fs::symlink(logs.0.join("outside"), logs.0.join("projects/p")).unwrap();
        assert_eq!(
            meter.sample(logs.roots(), now(), &Windows::new()).per_hour,
            0
        );
    }

    #[test]
    fn workflow_agent_counts_once_and_expires() {
        let logs = Logs::new("workflow");
        let agent = "projects/p/s/subagents/workflows/w/agent.jsonl";
        logs.write(agent, &claude(AT, 1830));
        logs.write(
            "projects/p/s/subagents/workflows/w/replay.jsonl",
            &claude(AT, 1830),
        );
        logs.write(
            "projects/p/s/subagents/other/w/agent.jsonl",
            &claude(AT, 9000),
        );
        logs.write(
            "projects/p/s/subagents/workflows/w/other/agent.jsonl",
            &claude(AT, 9000),
        );
        #[cfg(unix)]
        {
            logs.write("outside/agent.jsonl", &claude(AT, 9000));
            std::os::unix::fs::symlink(
                logs.0.join("outside"),
                logs.0.join("projects/p/s/subagents/workflows/link"),
            )
            .unwrap();
        }
        let mut meter = Meter::default();
        let sample = meter.sample(logs.roots(), now(), &window("claude"));
        assert_eq!(
            (sample.claude, sample.minutes[59], sample.per_hour),
            (Some(1830), 1830, 610)
        );
        assert_eq!(sample.targets["claude"], 915);
        for (age, pace) in [
            (30, 610),
            (60, 610),
            (3599, 610),
            (3600, 610),
            (10799, 610),
            (10800, 0),
        ] {
            let sample = meter.sample(logs.roots(), now() + age, &Windows::new());
            assert_eq!(sample.per_hour, pace);
            assert_eq!(sample.claude, Some(if age >= 3600 { 0 } else { 1830 }));
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_sibling_preserves_readable_logs() {
        use std::os::unix::fs::PermissionsExt;
        let logs = Logs::new("blocked");
        logs.write("projects/good/session.jsonl", &claude(AT, 1830));
        let blocked = logs.0.join("projects/blocked");
        fs::create_dir(&blocked).unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        let mut meter = Meter::default();
        let sample = meter.sample(logs.roots(), now(), &Windows::new());
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            (sample.claude, sample.per_hour, sample.partial),
            (Some(1830), 610, true)
        );
    }

    #[test]
    fn refresh_discovers_new_history_within_ten_seconds() {
        let logs = Logs::new("refresh");
        logs.write("sessions/a.jsonl", &codex(AT, 1000, 1000));
        let mut meter = Meter::default();
        let mut windows = window("codex");
        assert_eq!(
            meter.sample(logs.roots(), now(), &windows).targets["codex"],
            500
        );
        logs.write(
            "sessions/b.jsonl",
            &codex("2026-01-01T11:00:02Z", 1000, 1000),
        );
        let w = windows.get_mut("codex").unwrap();
        w.end = "2026-01-01T11:00:05Z".parse().unwrap();
        w.reset = "2026-01-01T21:00:05Z".parse().unwrap();
        w.points = 20.0;
        w.left = 40.0;
        // Two 1000-token sessions / 20 points × 40 points / 10 hours.
        assert_eq!(
            meter.sample(logs.roots(), now() + 5, &windows).targets["codex"],
            400
        );
    }

    #[test]
    fn a_failed_target_is_unavailable_during_retry_backoff() {
        let logs = Logs::new("backoff");
        let windows = window("codex");
        let mut reader = Reader {
            windows: windows.clone(),
            retry_after: now() + 10,
            ..Reader::default()
        };
        assert!(reader.read(logs.roots(), now(), &windows).estimating);
        reader.targets.set(None).unwrap();
        let sample = reader.read(logs.roots(), now() + 1, &windows);
        assert!(sample.targets.is_empty());
        assert!(!sample.estimating);
    }

    #[cfg(unix)]
    #[test]
    fn failed_history_is_retried_without_a_new_window() {
        use std::os::unix::fs::PermissionsExt;
        let logs = Logs::new("retry");
        let file = logs.write("sessions/a.jsonl", &codex(AT, 100, 100));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        let mut reader = Reader::default();
        let windows = window("codex");
        let wait = |reader: &Reader| {
            let start = std::time::Instant::now();
            while Arc::strong_count(&reader.history) > 1 {
                assert!(start.elapsed().as_secs() < 5);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        assert!(reader.read(logs.roots(), now(), &windows).partial);
        wait(&reader);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        reader.read(logs.roots(), now() + 1, &windows);
        wait(&reader);
        let sample = reader.read(logs.roots(), now() + 2, &windows);
        assert_eq!(sample.targets.get("codex"), Some(&50));
        assert_eq!(sample.codex, Some(100));
        assert!(!sample.estimating);
    }

    fn rewritten_log(atomic: bool, longer: bool) {
        let logs = Logs::new(&format!("rewrite-{atomic}-{longer}"));
        let path = logs.write("projects/p/s.jsonl", &claude(AT, 1830));
        let mut meter = Meter::default();
        assert_eq!(
            meter.sample(logs.roots(), now(), &Windows::new()).per_hour,
            610
        );
        let mut replacement = format!("{} \n", claude(AT, 500));
        assert_eq!(replacement.len() as u64, path.metadata().unwrap().len());
        if longer {
            replacement.push_str(&claude(AT, 100).replace("\"a\"", "\"b\""));
            replacement.push('\n');
        }
        if atomic {
            let new = logs.0.join("new");
            fs::write(&new, replacement).unwrap();
            fs::rename(new, path).unwrap();
        } else {
            fs::write(path, replacement).unwrap();
        }
        let sample = meter.sample(logs.roots(), now(), &Windows::new());
        assert_eq!(
            (sample.claude, sample.per_hour),
            if longer {
                (Some(600), 200)
            } else {
                (Some(500), 167)
            }
        );
    }

    #[test]
    fn same_length_replacement() {
        rewritten_log(true, false);
    }

    #[test]
    fn longer_replacement() {
        rewritten_log(true, true);
    }

    #[test]
    fn same_length_rewrite() {
        rewritten_log(false, false);
    }

    #[test]
    fn longer_rewrite() {
        rewritten_log(false, true);
    }

    fn oversized() -> String {
        claude(AT, 1830).replacen(
            '{',
            &format!(r#"{{"attachment":"{}","#, "x".repeat(17_000_000)),
            1,
        )
    }

    #[test]
    fn oversized_report_counts() {
        let logs = Logs::new("oversized");
        logs.write("projects/p/s.jsonl", &oversized());
        let sample = Meter::default().sample(logs.roots(), now(), &Windows::new());
        assert_eq!((sample.claude, sample.per_hour), (Some(1830), 610));
    }

    #[test]
    fn oversized_report_waits_for_newline() {
        let logs = Logs::new("oversized-append");
        let path = logs.write("projects/p/s.jsonl", "");
        let mut file = File::create(&path).unwrap();
        write!(file, "{}", oversized()).unwrap();
        let mut meter = Meter::default();
        assert_eq!(
            meter.sample(logs.roots(), now(), &Windows::new()).per_hour,
            0
        );
        assert_eq!(meter.files[&path].offset, 0);
        writeln!(file).unwrap();
        assert_eq!(
            meter.sample(logs.roots(), now(), &Windows::new()).per_hour,
            610
        );
    }

    #[test]
    fn target_counts_only_matching_output_and_keeps_old_tokens_out_of_the_live_hour() {
        let root = std::env::temp_dir().join(format!("swarmyard-target-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let roots = vec![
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
        assert_eq!(sample.pace_tokens["codex"], 190);
        assert_eq!(sample.per_hour, 63);
        assert_eq!(sample.minutes.iter().sum::<u64>(), 90);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rolling_counts_handle_replay_partial_appends_and_expiry() {
        let root = std::env::temp_dir().join(format!("swarmyard-output-{}", std::process::id()));
        let roots = vec![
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
        assert_eq!(tick.per_hour, 41);
        let later = meter.sample(roots.clone(), now + 1, &Windows::new());
        assert_eq!(later.per_hour, 41);
        assert_eq!(later.minutes, tick.minutes);
        assert_eq!(
            meter.sample(roots.clone(), now + 5, &Windows::new()).codex,
            Some(10)
        );
        let idle = meter.sample(roots.clone(), now + 60, &Windows::new());
        assert_eq!(idle.minutes[59], 0);
        assert_eq!(idle.per_hour, 41);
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
