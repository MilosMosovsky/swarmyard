//! What a lead may ask for: the plan of a swarm, and the checks before anything is spent.

use crate::config::{Cell, Config, ConfigError, ModelChoice};
use crate::pace::Step;
use crate::pace::why::{Scope, Why};
use crate::provider::product_name;
use crate::runner::worker::check_command;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;

const MAX_GOAL: usize = 4 * 1024;
/// Leaves room for the results of other workers in a prompt.
const MAX_PROMPT: usize = 32 * 1024;
const MAX_STEPS: usize = 40;
const MAX_CHECKS: usize = 10;
const MAX_ROUNDS: u32 = 20;
/// For step IDs, variants and item keys.
pub(crate) const MAX_NAME: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReturnType {
    #[default]
    Text,
    List,
    Verdict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatUntil {
    /// A round confirmed no item with a new key.
    NoNew,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepeatSpec {
    /// The last step of a round.
    pub through: String,
    pub until: RepeatUntil,
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u32,
}

fn default_max_rounds() -> u32 {
    3
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStepSpec {
    pub id: String,
    pub kind: String,
    pub difficulty: String,
    /// Only a model that the user named. Empty: Swarmyard chooses.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Only for a one-shot agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<ModelChoice>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effort: String,
    pub prompt: String,
    #[serde(default)]
    pub returns: ReturnType,
    #[serde(default)]
    pub after: Vec<String>,
    /// One worker for each item of that step.
    #[serde(default)]
    pub for_each: Option<String>,
    #[serde(default)]
    pub variants: Option<Vec<String>>,
    #[serde(default)]
    pub repeat: Option<RepeatSpec>,
    /// Its changes go to the branch of the swarm. Others lose theirs.
    #[serde(default)]
    pub edits: bool,
}

impl PlanStepSpec {
    pub fn agent(kind: String, difficulty: String, choice: ModelChoice, effort: String) -> Self {
        Self {
            id: "agent".into(),
            kind,
            difficulty,
            choice: Some(choice),
            effort,
            ..Self::default()
        }
    }

    fn named_model(&self) -> &str {
        match &self.choice {
            Some(choice) => choice.named().unwrap_or_default(),
            None => &self.model,
        }
    }

    pub fn pace_step(&self) -> Step {
        Step {
            kind: self.kind.clone(),
            difficulty: self.difficulty.clone(),
            model: self.named_model().into(),
            effort: self.effort.clone(),
            why: Why {
                scope: match self.choice {
                    Some(ModelChoice::Cheapest) => Scope::Cheapest,
                    _ => Scope::Any,
                },
                ..Why::default()
            },
        }
    }

    /// The same candidates for the budget and for pacing.
    pub fn cell(&self, cfg: &Config) -> Result<Cell, ConfigError> {
        let (kind, difficulty) = (&self.kind, &self.difficulty);
        let model = self.named_model();
        if !model.is_empty() || !self.effort.is_empty() {
            // cell_for also refuses effort without a named model.
            let cell = cfg.cell_for(kind, difficulty, model, &self.effort)?;
            if let Some(entry) = cell.entries.first()
                && let Some(why) = self.edit_problem(&cfg.models[&entry.model].provider)
            {
                return Err(ConfigError::Message(why));
            }
            return cfg.for_access(cell, Some(self.edits));
        }
        let cell = match &self.choice {
            Some(ModelChoice::Cheapest) => cfg.light_cell_for_edits(kind, difficulty, self.edits),
            Some(ModelChoice::Provider(provider)) => {
                crate::eligibility::provider_cell(cfg, kind, difficulty, provider, self.edits)
            }
            _ => cfg.cell_for_edits(kind, difficulty, self.edits),
        }?;
        cfg.for_access(cfg.spare_local(kind, cell), Some(self.edits))
    }

    pub(super) fn edit_problem(&self, provider: &str) -> Option<String> {
        (self.edits && !crate::eligibility::can_edit(provider))
            .then(|| format!("{} cannot edit files", product_name(provider)))
    }

    pub(super) fn may_use_local(&self, cfg: &Config) -> bool {
        cfg.enabled(crate::providers::OPENCODE.name)
            && self
                .cell(cfg)
                .is_ok_and(|cell| cell.entries.iter().any(|e| cfg.local_model(&e.model)))
    }

    /// The steps it needs, each once.
    pub(crate) fn inputs(&self) -> impl Iterator<Item = &str> {
        let each = self.for_each.as_deref();
        let after = self.after.iter().map(String::as_str);
        each.into_iter()
            .chain(after.filter(move |a| Some(*a) != each))
    }

    /// One worker, not one for each variant or item.
    pub(crate) fn is_single(&self) -> bool {
        self.for_each.is_none() && self.variants.is_none()
    }

    /// How many workers one round takes, unless that depends on a list.
    pub(crate) fn fixed_size(&self) -> usize {
        match (&self.for_each, &self.variants) {
            (Some(_), _) => 0,
            (None, Some(variants)) => variants.len(),
            (None, None) => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    pub workspace: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub one_shot: bool,
    /// Shown to the user. Plans stored by earlier versions have none.
    #[serde(default)]
    pub name: String,
    pub goal: String,
    pub steps: Vec<PlanStepSpec>,
    /// Commands a worker may run, such as `cargo test`. After edits they also
    /// run on the merged result.
    #[serde(default)]
    pub checks: Vec<String>,
    /// Only check the plan.
    #[serde(default)]
    pub dry_run: bool,
    /// Steps with edits start from the last commit. Without this, a plan with
    /// such steps is refused while the project has changes that are not in it.
    #[serde(default)]
    pub ignore_uncommitted: bool,
    /// Also give workers the files that git does not know yet. Without this they
    /// are only named: nobody looked at them with others in mind.
    #[serde(default)]
    pub include_untracked: bool,
    /// The most workers the user wants, when that is fewer than a swarm may have.
    #[serde(default)]
    pub max_workers: Option<usize>,
}

/// The steps from `root` to `through`, which run again as long as they find something new.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Loop {
    pub root: String,
    pub through: String,
    pub max_rounds: u32,
    pub body: BTreeSet<String>,
}

/// A plan whose steps fit together, in an order in which they can run.
#[derive(Debug, Clone, Default)]
pub(crate) struct Plan {
    pub request: StartRequest,
    pub loops: Vec<Loop>,
}

impl Plan {
    /// Checks a new plan, also against the configuration.
    pub fn check(
        mut request: StartRequest,
        cfg: &Config,
        max_workers: usize,
    ) -> Result<Self, String> {
        if !request.workspace.is_absolute() || !request.workspace.is_dir() {
            return Err(format!(
                "workspace must be the absolute path of an existing folder, not {:?}",
                request.workspace
            ));
        }
        request.name = crate::live::checked_name("name", &request.name)?;
        for s in &request.steps {
            s.cell(cfg).map_err(|e| format!("step {:?}: {e}", s.id))?;
        }
        let plan = Self::of(request)?;
        let workers = plan.fixed_workers();
        if workers > max_workers {
            return Err(format!(
                "the plan needs {workers} workers, and a swarm may start {max_workers} in total"
            ));
        }
        Ok(plan)
    }

    /// Puts the steps in order. Needs no configuration, so a swarm can always
    /// go on with the plan it was started with.
    pub fn of(mut request: StartRequest) -> Result<Self, String> {
        if request.goal.trim().is_empty() || request.goal.len() > MAX_GOAL {
            return Err(format!("goal must have 1 to {MAX_GOAL} bytes"));
        }
        if request.steps.is_empty() || request.steps.len() > MAX_STEPS {
            return Err(format!("a plan needs 1 to {MAX_STEPS} steps"));
        }
        if request.one_shot {
            let step = &request.steps[0];
            if request.steps.len() != 1
                || !step.is_single()
                || step.returns != ReturnType::Text
                || step.choice.is_none()
                || !step.model.is_empty()
            {
                return Err("a one-shot agent needs one step and one model choice".into());
            }
        } else if request.steps.iter().any(|s| s.choice.is_some()) {
            return Err("only a one-shot agent accepts a model choice".into());
        }
        if request.checks.len() > MAX_CHECKS {
            return Err(format!("a plan has at most {MAX_CHECKS} checks"));
        }
        request.checks.iter().try_for_each(|c| check_command(c))?;
        if request.include_untracked && request.steps.iter().any(|s| s.edits) {
            return Err(
                "include_untracked does not go with steps that edit: they start from the last \
                 commit. Commit the new files first"
                    .into(),
            );
        }
        for (i, s) in request.steps.iter().enumerate() {
            check_step(s, &request.steps)
                .and_then(|()| match request.steps[..i].iter().any(|o| o.id == s.id) {
                    true => Err("this ID is used twice".into()),
                    false => Ok(()),
                })
                .map_err(|e| format!("step {:?}: {e}", s.id))?;
        }
        request.steps = in_order(request.steps)?;
        let mut loops: Vec<Loop> = Vec::new();
        for s in &request.steps {
            if let Some(repeat) = &s.repeat {
                let body = body(&request.steps, &s.id, &repeat.through);
                if !body.contains(&s.id) {
                    return Err(format!(
                        "step {:?}: repeat.through {:?} must be this step or one that depends on it",
                        s.id, repeat.through
                    ));
                }
                if let Some(other) = loops.iter().find(|l| !l.body.is_disjoint(&body)) {
                    return Err(format!(
                        "the repeats of {:?} and {:?} overlap",
                        other.root, s.id
                    ));
                }
                loops.push(Loop {
                    root: s.id.clone(),
                    through: repeat.through.clone(),
                    max_rounds: repeat.max_rounds,
                    body,
                });
            }
        }
        Ok(Self { request, loops })
    }

    pub fn steps(&self) -> &[PlanStepSpec] {
        &self.request.steps
    }

    pub fn step(&self, id: &str) -> &PlanStepSpec {
        (self.steps().iter().find(|s| s.id == id)).expect("tasks are made from the plan's steps")
    }

    pub fn loop_of(&self, step: &str) -> Option<&Loop> {
        self.loops.iter().find(|l| l.body.contains(step))
    }

    /// Workers the plan needs at least, before any list is known.
    pub fn fixed_workers(&self) -> usize {
        self.steps().iter().map(PlanStepSpec::fixed_size).sum()
    }
}

fn check_step(s: &PlanStepSpec, steps: &[PlanStepSpec]) -> Result<(), String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if s.id.len() > 64 || !s.id.chars().all(plain) || s.id.trim_start_matches(['-', '_']) != s.id {
        return Err("an ID has up to 64 letters, digits, - and _, and starts with a letter".into());
    }
    if matches!(s.id.as_str(), "" | "coord" | "all") {
        return Err("this ID is reserved".into());
    }
    if s.prompt.trim().is_empty() || s.prompt.len() > MAX_PROMPT {
        return Err(format!("prompt must have 1 to {MAX_PROMPT} bytes"));
    }
    let find = |id: &str| {
        steps.iter().find(|o| o.id == id).ok_or_else(|| {
            let known: Vec<&str> = steps.iter().map(|o| o.id.as_str()).collect();
            format!("there is no step {id:?}, only {}", known.join(", "))
        })
    };
    s.inputs().try_for_each(|id| find(id).map(|_| ()))?;
    if let Some(variants) = &s.variants {
        if s.for_each.is_some() {
            return Err("use variants or for_each, not both".into());
        }
        let different: BTreeSet<&str> = variants.iter().map(|v| v.trim()).collect();
        if variants.is_empty() || different.len() != variants.len() {
            return Err("variants must be different, and at least one".into());
        }
        variants.iter().try_for_each(|v| check_name(v))?;
    }
    if let Some(id) = &s.for_each {
        let list = find(id)?;
        let has_items = match list.returns {
            ReturnType::List => true,
            ReturnType::Verdict => list.for_each.is_some(),
            ReturnType::Text => false,
        };
        if !has_items {
            return Err(format!(
                "for_each needs a step that returns \"list\", or \"verdict\" for each item of a list; {id:?} does not"
            ));
        }
    }
    if let Some(repeat) = &s.repeat {
        find(&repeat.through)?;
        if s.returns != ReturnType::List || s.for_each.is_some() {
            return Err("repeat needs a step that returns \"list\" and has no for_each".into());
        }
        if !(1..=MAX_ROUNDS).contains(&repeat.max_rounds) {
            return Err(format!("max_rounds must be 1 to {MAX_ROUNDS}"));
        }
    }
    Ok(())
}

/// For text that becomes a name in our own output, whoever wrote it.
pub(crate) fn check_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.len() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(format!(
            "{:?} must be one line of 1 to {MAX_NAME} bytes",
            name.chars().take(40).collect::<String>()
        ));
    }
    Ok(())
}

/// Every step after the ones it needs, otherwise in the given order.
fn in_order(mut left: Vec<PlanStepSpec>) -> Result<Vec<PlanStepSpec>, String> {
    let mut ordered: Vec<PlanStepSpec> = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let ready = |s: &PlanStepSpec| s.inputs().all(|id| ordered.iter().any(|o| o.id == id));
        let Some(next) = left.iter().position(ready) else {
            let ids: Vec<&str> = left.iter().map(|s| s.id.as_str()).collect();
            return Err(format!("steps wait for each other: {}", ids.join(", ")));
        };
        ordered.push(left.remove(next));
    }
    Ok(ordered)
}

/// The steps on a way from `root` to `through`; empty when there is none.
fn body(ordered: &[PlanStepSpec], root: &str, through: &str) -> BTreeSet<String> {
    let mut reached = BTreeSet::from([root]);
    for s in ordered {
        if s.inputs().any(|id| reached.contains(id)) {
            reached.insert(&s.id);
        }
    }
    let mut body = BTreeSet::new();
    for s in ordered.iter().rev().filter(|s| reached.contains(&*s.id)) {
        let leads_on = |o: &PlanStepSpec| body.contains(&o.id) && o.inputs().any(|id| id == s.id);
        if s.id == through || ordered.iter().any(leads_on) {
            body.insert(s.id.clone());
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_YAML;
    use serde_json::{Value, json};

    /// A plan from the fields that differ from the simplest step.
    fn check(steps: Value) -> Result<Plan, String> {
        let mut steps = steps;
        for s in steps.as_array_mut().unwrap() {
            for (key, value) in [
                ("kind", "exploration"),
                ("difficulty", "low"),
                ("prompt", "p"),
            ] {
                let s = s.as_object_mut().unwrap();
                s.entry(key).or_insert_with(|| json!(value));
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let request = json!({"workspace": dir.path(), "name": "n", "goal": "g", "steps": steps});
        let request = serde_json::from_value(request).map_err(|e| e.to_string())?;
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        Plan::check(request, &cfg, 20)
    }

    #[test]
    fn a_plan_that_cannot_work_is_refused_with_the_reason() {
        let list = |id: &str| json!({"id": id, "returns": "list"});
        let repeat = |id: &str, through: &str, rounds: u32| {
            json!({"id": id, "returns": "list",
                   "repeat": {"through": through, "until": "no_new", "max_rounds": rounds}})
        };
        let many: Vec<String> = (0..21).map(|i| format!("v{i}")).collect();
        for (steps, reason) in [
            (json!([]), "1 to 40 steps"),
            (json!([{"id": "a", "bogus": 1}]), "unknown field"),
            (json!([{"id": "a", "prompt": " "}]), "prompt must"),
            (
                json!([{"id": "a", "prompt": "x".repeat(40_000)}]),
                "prompt must",
            ),
            (json!([{"id": "a", "kind": "cooking"}]), "unknown task kind"),
            (json!([{"id": "a"}, {"id": "a"}]), "used twice"),
            (json!([{"id": "coord"}]), "reserved"),
            (json!([{"id": ""}]), "reserved"),
            (json!([{"id": "a b"}]), "an ID has"),
            (json!([{"id": "-a"}]), "an ID has"),
            (
                json!([{"id": "a", "after": ["b"]}]),
                "no step \"b\", only a",
            ),
            (
                json!([{"id": "a", "after": ["b"]}, {"id": "b", "after": ["a"]}]),
                "wait for each other: a, b",
            ),
            (json!([{"id": "a", "after": ["a"]}]), "wait for each other"),
            (
                json!([{"id": "a"}, {"id": "b", "for_each": "a"}]),
                "for_each needs",
            ),
            (
                json!([{"id": "a", "returns": "verdict"}, {"id": "b", "for_each": "a"}]),
                "for_each needs",
            ),
            (
                json!([list("a"), {"id": "b", "for_each": "a", "variants": ["x"]}]),
                "not both",
            ),
            (json!([{"id": "a", "variants": []}]), "at least one"),
            (json!([{"id": "a", "variants": ["x", "x "]}]), "different"),
            (json!([{"id": "a", "variants": ["x\ny"]}]), "one line"),
            (json!([{"id": "a", "variants": many}]), "needs 21 workers"),
            (json!([repeat("a", "b", 3)]), "no step \"b\""),
            (json!([repeat("a", "a", 0)]), "max_rounds"),
            (json!([repeat("a", "b", 3), {"id": "b"}]), "depends on it"),
            (
                json!([{"id": "a", "repeat": {"through": "a", "until": "no_new"}}]),
                "returns \"list\"",
            ),
            (
                json!([{"id": "a", "returns": "list",
                        "repeat": {"through": "a", "until": "pass"}}]),
                "unknown variant",
            ),
            (
                json!([repeat("a", "c", 3),
                       {"id": "b", "returns": "list", "after": ["a"],
                        "repeat": {"through": "c", "until": "no_new"}},
                       {"id": "c", "after": ["b"]}]),
                "overlap",
            ),
        ] {
            let error = check(steps.clone()).expect_err(&steps.to_string());
            assert!(error.contains(reason), "{steps}: {error}");
        }
    }

    #[test]
    fn a_named_model_must_be_able_to_edit_even_in_a_later_step() {
        let steps = json!([
            {"id": "look"},
            {"id": "write", "after": ["look"], "model": "neon", "edits": true}
        ]);
        let plan = check(steps);
        if crate::eligibility::can_edit("antigravity") {
            assert!(plan.is_ok(), "{plan:?}");
        } else {
            let err = plan.unwrap_err();
            assert_eq!(err, "step \"write\": Antigravity cannot edit files");
        }
    }

    #[test]
    fn steps_are_put_in_order_and_loops_are_found() {
        let plan = check(json!([
            {"id": "report", "after": ["check"]},
            {"id": "check", "returns": "verdict", "for_each": "find"},
            {"id": "aside", "after": ["find"]},
            {"id": "find", "returns": "list", "variants": ["x", "y"],
             "repeat": {"through": "check", "until": "no_new"}}
        ]))
        .unwrap();
        let order: Vec<&str> = plan.steps().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(order, ["find", "check", "report", "aside"]);
        assert_eq!(plan.fixed_workers(), 4);
        let found = plan.loop_of("check").unwrap();
        assert_eq!((found.root.as_str(), found.max_rounds), ("find", 3));
        assert!(plan.loop_of("report").is_none() && plan.loop_of("aside").is_none());
    }

    #[test]
    fn the_folder_must_exist_and_checks_must_be_plain_commands() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let good = check(json!([{"id": "a"}])).unwrap().request;
        let on = |workspace: PathBuf, check: &str| StartRequest {
            workspace,
            checks: vec![check.into()],
            ..good.clone()
        };
        assert!(Plan::check(on(dir.path().into(), "cargo test"), &cfg, 20).is_ok());
        assert!(Plan::check(on(dir.path().into(), "a\nb"), &cfg, 20).is_err());
        assert!(Plan::check(on("relative".into(), "cargo test"), &cfg, 20).is_err());
        assert!(Plan::check(on(dir.path().join("gone"), "cargo test"), &cfg, 20).is_err());
    }

    #[test]
    fn the_reason_says_what_was_asked_for() {
        use crate::pace::{self, why::Cause};
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let input = pace::Input {
            config: &cfg,
            now: "2026-12-10T12:00:00Z".parse().unwrap(),
            readings: Default::default(),
            pending: Vec::new(),
            cursors: Default::default(),
            prefer: Vec::new(),
            exclude: Default::default(),
        };
        for (asked, scope) in [
            ("best", Scope::Any),
            ("cheapest", Scope::Cheapest),
            ("codex", Scope::Provider),
            ("sol", Scope::Model),
        ] {
            let choice = cfg.model_choice(asked);
            let step = PlanStepSpec::agent("docs".into(), "low".into(), choice, String::new());
            let cell = step.cell(&cfg).unwrap();
            let out = pace::plan_cells(&input, &[step.pace_step()], &[cell]).unwrap();
            let a = &out.assignments[0];
            assert_eq!(a.why.scope, scope, "{asked}");
            if matches!(scope, Scope::Provider | Scope::Model) {
                assert_eq!(a.provider, "codex");
                assert!(a.why.passed_over.is_empty(), "{:?}", a.why);
            }
            if scope == Scope::Model {
                assert_eq!(a.why.cause, Cause::OnlyOption);
            }
        }
    }
}
