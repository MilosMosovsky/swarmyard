//! Routing cell resolution and step-by-step model selection.

use crate::config::{Cell, Config, ConfigError, Entry};
use crate::pace::{Assessment, Choice, Input, ProviderState, Use, assess};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PaceError {
    #[error("step {step}: {source}")]
    Step { step: usize, source: ConfigError },
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Step {
    #[schemars(description = "task kind, a cell in the routing config")]
    pub kind: String,
    #[schemars(description = "low, medium or ultrahard")]
    pub difficulty: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Assignment {
    pub kind: String,
    pub difficulty: String,
    pub cell: String,
    pub model: String,
    pub cli_model_id: String,
    pub effort: String,
    pub wrapper: String,
    pub provider: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub warning: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fallback: bool,
    #[serde(skip)]
    pub unavailable: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub use_est: Use,
    pub model: String,
    pub cell: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOption {
    pub model: String,
    pub provider: String,
    pub tier: String,
    pub effort: String,
    pub band: i32,
    pub ahead: f64,
}

#[derive(Debug, Clone)]
pub struct Output {
    pub assignments: Vec<Assignment>,
    pub cursors: HashMap<String, String>,
    pub new_pending: Vec<Planned>,
    pub stale: Vec<String>,
    pub options: Vec<Vec<ModelOption>>,
}

#[derive(Debug, Clone)]
struct ModelState {
    state: ProviderState, // Fresh (measurable), Unknown, Unavailable
    ahead: f64,
    depleted: bool,
    free_at: Option<Timestamp>,
    why: String,
    basis: String,
}

impl ModelState {
    fn eligible(&self) -> bool {
        self.state == ProviderState::Fresh && !self.depleted
    }
}

fn eval_model(as_state: &Assessment, cfg: &Config, id: &str) -> ModelState {
    let m = &cfg.models[id];
    match as_state.providers.get(&m.provider) {
        Some(ProviderState::Unavailable) => {
            return ModelState {
                state: ProviderState::Unavailable,
                ahead: 0.0,
                depleted: false,
                free_at: None,
                why: as_state
                    .reasons
                    .get(&m.provider)
                    .cloned()
                    .unwrap_or_default(),
                basis: String::new(),
            };
        }
        Some(ProviderState::Unknown) | None => {
            return ModelState {
                state: ProviderState::Unknown,
                ahead: 0.0,
                depleted: false,
                free_at: None,
                why: as_state
                    .reasons
                    .get(&m.provider)
                    .cloned()
                    .unwrap_or_default(),
                basis: String::new(),
            };
        }
        Some(ProviderState::Fresh | ProviderState::Stale) => {}
    }

    let mut st = ModelState {
        state: ProviderState::Fresh,
        ahead: f64::NEG_INFINITY,
        depleted: false,
        free_at: None,
        why: String::new(),
        basis: if as_state.providers.get(&m.provider) == Some(&ProviderState::Stale) {
            as_state
                .reasons
                .get(&m.provider)
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        },
    };

    for quota in &m.quotas {
        let Some(q) = as_state.quota(&m.provider, quota) else {
            return ModelState {
                state: ProviderState::Unknown,
                ahead: 0.0,
                depleted: false,
                free_at: None,
                why: format!("no {quota} reading"),
                basis: String::new(),
            };
        };
        if !q.known {
            return ModelState {
                state: ProviderState::Unknown,
                ahead: 0.0,
                depleted: false,
                free_at: None,
                why: format!("no {quota} reading"),
                basis: String::new(),
            };
        }
        st.ahead = st.ahead.max(q.ahead);
        if q.depleted() {
            st.depleted = true;
            if let Some(t) = q.free_at(as_state.now)
                && st.free_at.is_none_or(|cur| t > cur)
            {
                st.free_at = Some(t);
            }
        }
    }
    st
}

pub fn cells(cfg: &Config, steps: &[Step]) -> Result<Vec<Cell>, PaceError> {
    let mut out = Vec::with_capacity(steps.len());
    for (i, s) in steps.iter().enumerate() {
        let c = cfg
            .cell(&s.kind, &s.difficulty)
            .map_err(|source| PaceError::Step {
                step: i + 1,
                source,
            })?;
        out.push(c);
    }
    Ok(out)
}

pub fn plan(input: &Input<'_>, steps: &[Step]) -> Result<Output, PaceError> {
    let resolved = cells(input.config, steps)?;
    plan_cells(input, steps, &resolved)
}

pub fn plan_cells(input: &Input<'_>, steps: &[Step], cells: &[Cell]) -> Result<Output, PaceError> {
    if cells.len() != steps.len() {
        return Err(PaceError::Invalid("need one cell per step".to_string()));
    }
    let cfg = input.config;
    let mut as_state = assess(input);
    let mut cursors = input.cursors.clone();
    let mut out = Output {
        assignments: Vec::with_capacity(steps.len()),
        cursors: HashMap::new(),
        new_pending: Vec::new(),
        stale: as_state.stale_providers(),
        options: Vec::with_capacity(steps.len()),
    };

    for (i, s) in steps.iter().enumerate() {
        let cell = &cells[i];
        if cell.entries.is_empty() {
            return Err(PaceError::Invalid(format!("empty cell {:?}", cell.key)));
        }
        let step_opts = options(cfg, &as_state, cell);
        let mut pref = input.prefer.get(i).cloned().unwrap_or_default();
        if !pref.model.is_empty() && !step_opts.iter().any(|o| o.model == pref.model) {
            pref.rejected = true;
        }
        out.options.push(step_opts);

        let (entry, mut a) = pick(cfg, &as_state, cell, &cursors, &pref);
        let m = &cfg.models[&entry.model];
        a.kind = s.kind.clone();
        a.difficulty = s.difficulty.clone();
        a.cell = cell.key.clone();
        a.model = entry.model.clone();
        a.cli_model_id = m.cli_model_id.clone();
        a.effort = entry.effort.clone();
        a.wrapper = m.wrapper.clone();
        a.provider = m.provider.clone();

        if !a.fallback && a.warning.is_empty() {
            cursors.insert(cell.key.clone(), entry.model.clone());
            out.cursors.insert(cell.key.clone(), entry.model.clone());
        }
        let est = cfg
            .pending_estimates
            .get(&s.difficulty)
            .copied()
            .unwrap_or(0.0);
        for quota in &m.quotas {
            as_state.add_pending(&m.provider, quota, est);
            out.new_pending.push(Planned {
                use_est: Use {
                    provider: m.provider.clone(),
                    quota: quota.clone(),
                    pct: est,
                    created_at: None,
                },
                model: entry.model.clone(),
                cell: cell.key.clone(),
            });
        }
        out.assignments.push(a);
    }

    Ok(out)
}

fn options(cfg: &Config, as_state: &Assessment, cell: &Cell) -> Vec<ModelOption> {
    let mut band = 0;
    for e in &cell.entries {
        if e.weight > band && eval_model(as_state, cfg, &e.model).eligible() {
            band = e.weight;
        }
    }
    let mut out = Vec::new();
    for e in &cell.entries {
        let st = eval_model(as_state, cfg, &e.model);
        if e.weight != band || !st.eligible() {
            continue;
        }
        let m = &cfg.models[&e.model];
        let mut ahead = (st.ahead * 10.0).round() / 10.0;
        if ahead == 0.0 {
            ahead = 0.0;
        }
        out.push(ModelOption {
            model: e.model.clone(),
            provider: m.provider.clone(),
            tier: m.tier.clone(),
            effort: e.effort.clone(),
            band: e.weight,
            ahead,
        });
    }
    out
}

fn empty_assignment() -> Assignment {
    Assignment {
        kind: String::new(),
        difficulty: String::new(),
        cell: String::new(),
        model: String::new(),
        cli_model_id: String::new(),
        effort: String::new(),
        wrapper: String::new(),
        provider: String::new(),
        reason: String::new(),
        warning: String::new(),
        fallback: false,
        unavailable: false,
    }
}

fn pick(
    cfg: &Config,
    as_state: &Assessment,
    cell: &Cell,
    cursors: &HashMap<String, String>,
    pref: &Choice,
) -> (Entry, Assignment) {
    let mut states: HashMap<String, ModelState> = HashMap::new();
    let mut avail: Vec<&Entry> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut noted: HashSet<String> = HashSet::new();

    let skip = |noted: &mut HashSet<String>,
                notes: &mut Vec<String>,
                e: &Entry,
                what: &str,
                st: &ModelState| {
        let prov = &cfg.models[&e.model].provider;
        let key = format!("{prov}|{what}|{}", st.why);
        if noted.insert(key) {
            notes.push(format!("{prov} {what} ({})", st.why));
        }
    };

    for e in &cell.entries {
        let st = eval_model(as_state, cfg, &e.model);
        if st.state == ProviderState::Unavailable {
            skip(&mut noted, &mut notes, e, "unavailable", &st);
            states.insert(e.model.clone(), st);
            continue;
        }
        if !st.basis.is_empty() {
            let prov = &cfg.models[&e.model].provider;
            if noted.insert(prov.clone()) {
                notes.push(format!("{prov} {}", st.basis));
            }
        }
        states.insert(e.model.clone(), st);
        avail.push(e);
    }

    let note = |notes: &[String], s: String| -> String {
        if notes.is_empty() {
            s
        } else {
            format!("{s}; {}", notes.join("; "))
        }
    };

    if !pref.model.is_empty() && !pref.rejected {
        for &e in &avail {
            if e.model == pref.model {
                let mut a = empty_assignment();
                a.reason = note(
                    &notes,
                    format!(
                        "{}: picked by {} ({}); {}",
                        e.model,
                        pref.by,
                        pref.reason,
                        pace_note(states[&e.model].ahead)
                    ),
                );
                return (e.clone(), a);
            }
        }
    }
    if !pref.model.is_empty() {
        notes.push(format!(
            "{}'s pick {} was not an option (under pace in the band in use)",
            pref.by, pref.model
        ));
    }

    if avail.is_empty() {
        let mut a = empty_assignment();
        a.fallback = true;
        a.unavailable = true;
        a.reason = note(&notes, "every model in the cell is unavailable".to_string());
        a.warning = format!(
            "no model in {} can run now; returned the first listed",
            cell.key
        );
        return (cell.entries[0].clone(), a);
    }

    let top = avail.iter().map(|e| e.weight).max().unwrap_or(0);
    let mut known: Vec<&Entry> = Vec::new();
    for &e in &avail {
        let st = &states[&e.model];
        if st.state == ProviderState::Fresh {
            known.push(e);
        } else {
            skip(&mut noted, &mut notes, e, "skipped, usage unknown", st);
        }
    }

    if known.is_empty() {
        let mut a = empty_assignment();
        a.fallback = true;
        a.reason = note(
            &notes,
            "pacing skipped: no model in the cell has a known usage; first-listed top-band model"
                .to_string(),
        );
        return (first_with_weight(&avail, top).clone(), a);
    }

    let cursor = cursors.get(&cell.key).map(String::as_str).unwrap_or("");
    for w in weights_desc(&known) {
        let band = with_weight(&known, w);
        if let Some(chosen) = next_eligible(&band, &states, cursor) {
            let mut reason = format!(
                "{}: {} (band {w})",
                chosen.model,
                pace_note(states[&chosen.model].ahead)
            );
            if w != top {
                reason.push_str("; higher bands ahead of pace");
            }
            let mut a = empty_assignment();
            a.reason = note(&notes, reason);
            return (chosen.clone(), a);
        }
    }

    let mut best = known[0];
    for &e in &known[1..] {
        if states[&e.model].ahead < states[&best.model].ahead {
            best = e;
        }
    }
    let st = &states[&best.model];
    let mut a = empty_assignment();
    a.reason = note(
        &notes,
        format!(
            "every model in {} is ahead of pace; {} is least ahead ({:.1} points)",
            cell.key, best.model, st.ahead
        ),
    );
    a.warning = format!(
        "{} is {:.1} points ahead of pace; quota frees up at {}",
        best.model,
        st.ahead,
        format_rfc3339_utc(st.free_at)
    );
    (best.clone(), a)
}

fn pace_note(ahead: f64) -> String {
    if ahead > 0.0 {
        format!("{ahead:.1} points ahead of pace, within slack")
    } else {
        let under = if ahead == 0.0 { 0.0 } else { -ahead };
        format!("{under:.1} points under pace")
    }
}

fn format_rfc3339_utc(ts: Option<Timestamp>) -> String {
    match ts {
        Some(t) => Timestamp::from_second(t.as_second())
            .map(|s| s.to_string())
            .unwrap_or_else(|_| t.to_string()),
        None => "0001-01-01T00:00:00Z".to_string(),
    }
}

fn next_eligible<'a>(
    band: &[&'a Entry],
    states: &HashMap<String, ModelState>,
    cursor: &str,
) -> Option<&'a Entry> {
    let mut start = 0;
    for (i, e) in band.iter().enumerate() {
        if e.model == cursor {
            start = i + 1;
        }
    }
    for k in 0..band.len() {
        let e = band[(start + k) % band.len()];
        if states[&e.model].eligible() {
            return Some(e);
        }
    }
    None
}

fn first_with_weight<'a>(entries: &[&'a Entry], w: i32) -> &'a Entry {
    entries
        .iter()
        .copied()
        .find(|e| e.weight == w)
        .unwrap_or(entries[0])
}

fn with_weight<'a>(entries: &[&'a Entry], w: i32) -> Vec<&'a Entry> {
    entries.iter().copied().filter(|e| e.weight == w).collect()
}

fn weights_desc(entries: &[&Entry]) -> Vec<i32> {
    let set: BTreeSet<i32> = entries.iter().map(|e| e.weight).collect();
    set.into_iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Reading, ReadingStatus, Window};
    use jiff::SignedDuration;
    use std::collections::BTreeMap;

    const WEEK_SECS: i64 = 7 * 24 * 3600;

    fn now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
    }

    fn week() -> SignedDuration {
        SignedDuration::from_secs(WEEK_SECS)
    }

    const TEST_YAML: &str = r#"
providers:
  claude: {reserve: 10}
  codex: {}
  gemini: {}
models:
  sonnet: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  opus:   {provider: claude, cli_model_id: opus,   wrapper: claude-agent, tier: standard}
  fable:  {provider: claude, cli_model_id: fable,  wrapper: claude-agent, tier: standard, quotas: [weekly, fable]}
  sol:    {provider: codex,  cli_model_id: gpt-6.2-sol, wrapper: codex-wrapper, tier: standard}
  neon:   {provider: gemini, cli_model_id: gemini-4-neon-medium, wrapper: agy-wrapper, tier: standard}
cells:
  implementation:
    low:
      - {model: sol,    weight: 50, effort: medium}
      - {model: neon,   weight: 50, effort: medium}
      - {model: sonnet, weight: 20, effort: high}
  equal:
    default:
      - {model: sol,    weight: 50, effort: medium}
      - {model: neon,   weight: 50, effort: medium}
      - {model: sonnet, weight: 50, effort: high}
  review:
    ultrahard:
      - {model: fable, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: xhigh}
    medium:
      - {model: opus, weight: 50, effort: high}
  solfirst:
    default:
      - {model: sol,  weight: 50, effort: high}
      - {model: opus, weight: 20, effort: high}
  fable:
    default:
      - {model: fable, weight: 50, effort: high}
pending_estimates: {low: 0.2, medium: 0.5, ultrahard: 1.5}
"#;

    fn load_cfg() -> Config {
        Config::from_yaml(TEST_YAML, "test").unwrap()
    }

    fn win(quota: &str, account: &str, used: f64, elapsed: f64) -> Window {
        let left_secs = (1.0 - elapsed) * (WEEK_SECS as f64);
        let left = SignedDuration::try_from_secs_f64(left_secs).unwrap();
        Window {
            quota: quota.to_string(),
            account: account.to_string(),
            used_pct: used,
            resets_at: now().checked_add(left).unwrap(),
            length: week(),
            read_at: now(),
            ok: true,
            active: false,
        }
    }

    fn ok_reading(prov: &str, ws: Vec<Window>) -> Reading {
        Reading {
            provider: prov.to_string(),
            taken_at: now(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: ws,
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
        }
    }

    fn world<'a>(cfg: &'a Config, overrides: Vec<Reading>) -> Input<'a> {
        let mut readings = BTreeMap::new();
        readings.insert(
            "codex".to_string(),
            ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
        );
        readings.insert(
            "gemini".to_string(),
            ok_reading("gemini", vec![win("weekly", "", 10.0, 0.5)]),
        );
        readings.insert(
            "claude".to_string(),
            ok_reading(
                "claude",
                vec![win("weekly", "1", 10.0, 0.5), win("fable", "1", 5.0, 0.5)],
            ),
        );
        for r in overrides {
            readings.insert(r.provider.clone(), r);
        }
        Input {
            config: cfg,
            now: now(),
            readings,
            pending: Vec::new(),
            cursors: HashMap::new(),
            prefer: Vec::new(),
        }
    }

    fn steps(kind: &str, diff: &str, n: usize) -> Vec<Step> {
        (0..n)
            .map(|_| Step {
                kind: kind.to_string(),
                difficulty: diff.to_string(),
            })
            .collect()
    }

    fn counts(out: &Output) -> HashMap<String, usize> {
        let mut m = HashMap::new();
        for a in &out.assignments {
            *m.entry(a.model.clone()).or_insert(0) += 1;
        }
        m
    }

    fn aged(mut r: Reading, age: SignedDuration) -> Reading {
        r.taken_at = now().checked_sub(age).unwrap();
        for w in &mut r.windows {
            w.read_at = r.taken_at;
        }
        r
    }

    #[test]
    fn top_band_splits_evenly_while_under_pace() {
        let cfg = load_cfg();
        let out = plan(&world(&cfg, vec![]), &steps("implementation", "low", 4)).unwrap();
        let got = counts(&out);
        assert_eq!(got.get("sol").copied().unwrap_or(0), 2);
        assert_eq!(got.get("neon").copied().unwrap_or(0), 2);
        assert_eq!(got.get("sonnet").copied().unwrap_or(0), 0);

        let a = &out.assignments[0];
        assert_eq!(a.cli_model_id, "gpt-6.2-sol");
        assert_eq!(a.wrapper, "codex-wrapper");
        assert_eq!(a.effort, "medium");
        assert_eq!(a.provider, "codex");
        assert!(!a.reason.is_empty());
    }

    #[test]
    fn lower_band_used_when_top_band_ahead_of_pace() {
        let cfg = load_cfg();
        let input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 70.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 70.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "sonnet");
        assert!(a.warning.is_empty());
    }

    #[test]
    fn ahead_of_straight_line_is_depleted_until_time_catches_up() {
        let cfg = load_cfg();
        for (elapsed, want) in [(0.40, "neon"), (0.65, "sol")] {
            let input = world(
                &cfg,
                vec![ok_reading("codex", vec![win("weekly", "", 60.0, elapsed)])],
            );
            let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
            assert_eq!(out.assignments[0].model, want);
        }
    }

    #[test]
    fn equal_weights_form_one_band() {
        let cfg = load_cfg();
        let out = plan(&world(&cfg, vec![]), &steps("equal", "medium", 3)).unwrap();
        let got = counts(&out);
        assert_eq!(got.get("sol").copied().unwrap_or(0), 1);
        assert_eq!(got.get("neon").copied().unwrap_or(0), 1);
        assert_eq!(got.get("sonnet").copied().unwrap_or(0), 1);
    }

    #[test]
    fn claude_reserve_depletes_before_quota_runs_out() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![Window {
                quota: "weekly".to_string(),
                account: "1".to_string(),
                used_pct: 89.5,
                resets_at: now().checked_add(SignedDuration::from_hours(2)).unwrap(),
                length: week(),
                read_at: now(),
                ok: true,
                active: false,
            }],
        );
        let out = plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "opus");
        assert!(!a.warning.is_empty());
    }

    #[test]
    fn all_depleted_returns_least_ahead_from_same_cell_with_time() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![win("weekly", "1", 80.0, 0.5), win("fable", "1", 95.0, 0.5)],
        );
        let out = plan(&world(&cfg, vec![claude]), &steps("review", "ultrahard", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "opus");
        assert!(a.warning.contains("2026-"), "warning: {}", a.warning);
    }

    #[test]
    fn pending_from_earlier_plan_counts_against_pace() {
        let cfg = load_cfg();
        let mut input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 46.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 49.9, 0.5)]),
            ],
        );
        let first = plan(&input, &steps("solfirst", "medium", 1)).unwrap();
        assert_eq!(first.assignments[0].model, "sol");

        input.pending = (0..10)
            .map(|_| Use {
                provider: "codex".to_string(),
                quota: "weekly".to_string(),
                pct: 0.5,
                created_at: None,
            })
            .collect();
        let second = plan(&input, &steps("solfirst", "medium", 1)).unwrap();
        assert_eq!(second.assignments[0].model, "opus");
    }

    #[test]
    fn unavailable_provider_is_skipped_and_noted() {
        let cfg = load_cfg();
        let gem = Reading {
            provider: "gemini".to_string(),
            taken_at: now(),
            status: ReadingStatus::Unavailable,
            err: "CLI not installed".to_string(),
            windows: vec![],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
        };
        let out = plan(&world(&cfg, vec![gem]), &steps("implementation", "low", 3)).unwrap();
        assert_eq!(counts(&out).get("sol").copied().unwrap_or(0), 3);
        assert!(
            out.assignments[0]
                .reason
                .contains("gemini unavailable (CLI not installed)"),
            "reason: {}",
            out.assignments[0].reason
        );
    }

    #[test]
    fn pending_tips_model_mid_batch() {
        let mut cfg = load_cfg();
        cfg.cells.insert(
            "solonly".to_string(),
            BTreeMap::from([(
                "default".to_string(),
                vec![
                    Entry {
                        model: "sol".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                    },
                    Entry {
                        model: "neon".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                    },
                    Entry {
                        model: "sonnet".to_string(),
                        weight: 20,
                        effort: "high".to_string(),
                    },
                ],
            )]),
        );
        let input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 49.7, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 70.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("solonly", "low", 3)).unwrap();
        let picked: Vec<&str> = out.assignments.iter().map(|a| a.model.as_str()).collect();
        assert_eq!(picked, vec!["sol", "sol", "sonnet"]);
    }

    #[test]
    fn failed_read_is_paced_from_the_last_known_reading() {
        let cfg = load_cfg();
        let mut codex = aged(
            ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
            SignedDuration::from_hours(26),
        );
        codex.newer_err = "no answer".to_string();
        let mut input = world(
            &cfg,
            vec![
                codex,
                ok_reading("gemini", vec![win("weekly", "", 90.0, 0.5)]),
                ok_reading("claude", vec![win("weekly", "1", 90.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "sol");
        assert!(!a.fallback);
        assert!(a.warning.is_empty());
        assert!(
            a.reason
                .contains("last known reading, 26h00m old; newest read failed: no answer"),
            "reason: {}",
            a.reason
        );
        assert_eq!(out.stale, vec!["codex"]);

        input.pending = vec![Use {
            provider: "codex".to_string(),
            quota: "weekly".to_string(),
            pct: 60.0,
            created_at: Some(now().checked_sub(SignedDuration::from_hours(1)).unwrap()),
        }];
        let out2 = plan(&input, &steps("implementation", "low", 1)).unwrap();
        assert!(!out2.assignments[0].warning.is_empty());
    }

    #[test]
    fn never_measured_provider_is_skipped() {
        let cfg = load_cfg();
        let mut input = world(
            &cfg,
            vec![Reading {
                provider: "codex".to_string(),
                taken_at: now(),
                status: ReadingStatus::Failed,
                err: "no answer".to_string(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
            }],
        );
        let a = &plan(&input, &steps("implementation", "low", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "neon");
        assert!(!a.fallback);
        assert!(a.reason.contains("codex skipped, usage unknown"));

        let provs: Vec<String> = input.readings.keys().cloned().collect();
        for p in provs {
            input.readings.insert(
                p.clone(),
                Reading {
                    provider: p,
                    taken_at: now(),
                    status: ReadingStatus::Failed,
                    err: "no answer".to_string(),
                    windows: vec![],
                    credits: vec![],
                    available_credits: 0,
                    newer_err: String::new(),
                },
            );
        }
        let a2 = &plan(&input, &steps("implementation", "low", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a2.model, "sol");
        assert!(a2.fallback);
    }

    #[test]
    fn old_account_does_not_compete_with_a_fresh_one() {
        let cfg = load_cfg();
        let old = aged(
            ok_reading("claude", vec![win("weekly", "2", 0.0, 0.5)]),
            SignedDuration::from_hours(3),
        );
        let claude = ok_reading(
            "claude",
            vec![win("weekly", "1", 90.0, 0.5), old.windows[0].clone()],
        );
        let a = &plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "opus");
        assert!(!a.warning.is_empty());
    }

    #[test]
    fn fable_depleted_by_scoped_cap_even_when_pool_is_behind() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![win("weekly", "1", 10.0, 0.5), win("fable", "1", 60.0, 0.5)],
        );
        let a1 = &plan(
            &world(&cfg, vec![claude.clone()]),
            &steps("fable", "medium", 1),
        )
        .unwrap()
        .assignments[0];
        assert_eq!(a1.model, "fable");
        assert!(!a1.warning.is_empty());

        let a2 = &plan(&world(&cfg, vec![claude]), &steps("review", "ultrahard", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a2.model, "opus");
        assert!(a2.warning.is_empty());
    }

    #[test]
    fn one_idle_account_keeps_claude_pool_eligible() {
        let cfg = load_cfg();
        let idle_elapsed = 1.0 - ((5 * 24 + 16) as f64) / ((7 * 24) as f64);
        let claude = ok_reading(
            "claude",
            vec![
                Window {
                    quota: "weekly".to_string(),
                    account: "1".to_string(),
                    used_pct: 98.0,
                    resets_at: now().checked_add(SignedDuration::from_hours(29)).unwrap(),
                    length: week(),
                    read_at: now(),
                    ok: true,
                    active: false,
                },
                Window {
                    quota: "weekly".to_string(),
                    account: "3".to_string(),
                    used_pct: 100.0,
                    resets_at: now().checked_add(SignedDuration::from_hours(53)).unwrap(),
                    length: week(),
                    read_at: now(),
                    ok: true,
                    active: false,
                },
                win("weekly", "2", 0.0, idle_elapsed),
            ],
        );
        let a = &plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "opus");
        assert!(a.warning.is_empty());
    }

    #[test]
    fn past_reset_counts_as_zero_used() {
        let cfg = load_cfg();
        let codex = ok_reading(
            "codex",
            vec![Window {
                quota: "weekly".to_string(),
                account: String::new(),
                used_pct: 100.0,
                resets_at: now().checked_sub(SignedDuration::from_hours(1)).unwrap(),
                length: week(),
                read_at: now().checked_sub(SignedDuration::from_mins(30)).unwrap(),
                ok: true,
                active: false,
            }],
        );
        let a = &plan(&world(&cfg, vec![codex]), &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "sol");
        assert!(a.warning.is_empty());
    }

    #[test]
    fn unknown_kind_is_an_error() {
        let cfg = load_cfg();
        let err = plan(&world(&cfg, vec![]), &steps("poetry", "low", 1)).unwrap_err();
        assert!(err.to_string().contains("implementation"), "got {err}");
    }

    #[test]
    fn plan_records_pending_and_cursor() {
        let cfg = load_cfg();
        let out = plan(&world(&cfg, vec![]), &steps("review", "ultrahard", 1)).unwrap();
        assert_eq!(out.new_pending.len(), 2);
        for p in &out.new_pending {
            assert_eq!(p.use_est.pct, 1.5);
            assert_eq!(p.use_est.provider, "claude");
            assert_eq!(p.model, "fable");
            assert_eq!(p.cell, "review/ultrahard");
        }
        assert_eq!(
            out.cursors.get("review/ultrahard").map(String::as_str),
            Some("fable")
        );
    }

    #[test]
    fn unmeasured_account_does_not_make_pool_eligible() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![
                Window {
                    quota: "weekly".to_string(),
                    account: "1".to_string(),
                    used_pct: 98.0,
                    resets_at: now().checked_add(SignedDuration::from_hours(29)).unwrap(),
                    length: week(),
                    read_at: now(),
                    ok: true,
                    active: false,
                },
                Window {
                    quota: "weekly".to_string(),
                    account: "2".to_string(),
                    used_pct: 0.0,
                    resets_at: Timestamp::UNIX_EPOCH,
                    length: week(),
                    read_at: now(),
                    ok: false,
                    active: false,
                },
            ],
        );
        let a = &plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "opus");
        assert!(!a.warning.is_empty());

        let only = ok_reading(
            "claude",
            vec![Window {
                quota: "weekly".to_string(),
                account: "2".to_string(),
                used_pct: 0.0,
                resets_at: Timestamp::UNIX_EPOCH,
                length: week(),
                read_at: now(),
                ok: false,
                active: false,
            }],
        );
        let out = plan(&world(&cfg, vec![only]), &steps("review", "medium", 1)).unwrap();
        assert_eq!(out.stale, vec!["claude"]);
    }

    #[test]
    fn pending_from_before_reset_does_not_count() {
        let cfg = load_cfg();
        let codex = ok_reading(
            "codex",
            vec![Window {
                quota: "weekly".to_string(),
                account: String::new(),
                used_pct: 30.0,
                resets_at: now().checked_sub(SignedDuration::from_mins(5)).unwrap(),
                length: week(),
                read_at: now().checked_sub(SignedDuration::from_mins(20)).unwrap(),
                ok: true,
                active: false,
            }],
        );
        let mut input = world(&cfg, vec![codex]);
        input.pending = vec![Use {
            provider: "codex".to_string(),
            quota: "weekly".to_string(),
            pct: 0.5,
            created_at: Some(now().checked_sub(SignedDuration::from_mins(15)).unwrap()),
        }];
        let a1 = &plan(&input, &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a1.model, "sol");

        input.pending = vec![Use {
            provider: "codex".to_string(),
            quota: "weekly".to_string(),
            pct: 0.5,
            created_at: Some(now().checked_sub(SignedDuration::from_mins(1)).unwrap()),
        }];
        let a2 = &plan(&input, &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a2.model, "opus");
    }

    #[test]
    fn chooser_pick_is_used_only_when_it_is_an_option() {
        let cfg = load_cfg();
        let mut input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 30.0, 0.5)]),
            ],
        );
        input.prefer = vec![
            Choice {
                model: "neon".to_string(),
                reason: "rotate".to_string(),
                by: "ai".to_string(),
                rejected: false,
            },
            Choice {
                model: "sonnet".to_string(),
                reason: "more headroom".to_string(),
                by: "ai".to_string(),
                rejected: false,
            },
            Choice {
                model: "astra".to_string(),
                reason: "strong".to_string(),
                by: "ai".to_string(),
                rejected: false,
            },
        ];
        let out = plan(&input, &steps("implementation", "low", 3)).unwrap();
        assert_eq!(out.assignments[0].model, "neon");
        assert!(out.assignments[0].reason.contains("picked by ai (rotate)"));
        for a in &out.assignments[1..] {
            assert_ne!(a.model, "sonnet");
            assert_ne!(a.model, "astra");
            assert!(a.reason.contains("was not an option"), "got {}", a.reason);
        }
    }

    #[test]
    fn options_are_the_under_pace_models_of_the_band_in_use() {
        let cfg = load_cfg();
        for (name, gemini, want) in [
            ("both top-band models under pace", 30.0, "sol,neon"),
            ("neon ahead: only sol", 70.0, "sol"),
        ] {
            let input = world(
                &cfg,
                vec![
                    ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
                    ok_reading("gemini", vec![win("weekly", "", gemini, 0.5)]),
                ],
            );
            let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
            let got: Vec<&str> = out.options[0].iter().map(|o| o.model.as_str()).collect();
            assert_eq!(got.join(","), want, "{name}");
        }
        let out = plan(
            &world(
                &cfg,
                vec![ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)])],
            ),
            &steps("implementation", "low", 1),
        )
        .unwrap();
        let o = &out.options[0][0];
        assert_eq!(o.provider, "codex");
        assert_eq!(o.band, 50);
        assert_eq!(o.ahead, -40.0);
        assert_eq!(o.effort, "medium");
    }

    #[test]
    fn slack_keeps_a_fresh_week_usable() {
        let mut cfg = load_cfg();
        let codex = ok_reading("codex", vec![win("weekly", "", 2.5, 0.01)]);
        cfg.pace_slack = 2.0;
        let a1 = &plan(
            &world(&cfg, vec![codex.clone()]),
            &steps("solfirst", "medium", 1),
        )
        .unwrap()
        .assignments[0];
        assert_eq!(a1.model, "sol");
        assert!(a1.warning.is_empty());

        cfg.pace_slack = 0.0;
        let a2 = &plan(&world(&cfg, vec![codex]), &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_ne!(a2.model, "sol");
    }

    #[test]
    fn pool_is_judged_by_the_logged_in_account_only() {
        let cfg = load_cfg();
        let mut active = win("weekly", "1", 70.0, 0.5);
        active.active = true;
        let claude = ok_reading(
            "claude",
            vec![
                active,
                win("weekly", "2", 10.0, 0.5),
                win("fable", "1", 5.0, 0.5),
            ],
        );
        let as_state = assess(&world(&cfg, vec![claude]));
        let q = as_state.quota("claude", "weekly").unwrap();
        assert!(q.depleted());
        assert_eq!(q.ahead, 25.0);
        assert!(!q.accounts[0].inactive);
        assert!(q.accounts[1].inactive);

        let claude2 = ok_reading(
            "claude",
            vec![win("weekly", "1", 70.0, 0.5), win("weekly", "2", 10.0, 0.5)],
        );
        let q2 = assess(&world(&cfg, vec![claude2]))
            .quota("claude", "weekly")
            .unwrap()
            .clone();
        assert!(!q2.depleted());
        assert_eq!(q2.ahead, -35.0);
    }
}
