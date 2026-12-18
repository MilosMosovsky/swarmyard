//! What comes next: which tasks a plan needs, given the tasks there are.
//! Only reads; the engine stores what comes out.

use crate::swarm::answer::{self, Item, Judgement};
use crate::swarm::plan::{Loop, Plan, PlanStepSpec, ReturnType};
use crate::swarm::store::{Task, TaskState};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};

/// How a step went, in one round or altogether.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Something may still come.
    Open,
    /// At least one worker finished.
    Worked,
    /// There was nothing to work on.
    Nothing,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewTask {
    pub step: String,
    pub round: u32,
    /// A variant or the key of an item.
    pub item: String,
    pub item_json: String,
    /// Why it will not run.
    pub skipped: Option<&'static str>,
}

pub(crate) const NO_INPUT: &str = "every step it needs failed";

pub(crate) struct Flow<'a> {
    plan: &'a Plan,
    tasks: &'a [Task],
    known: RefCell<HashMap<(String, Option<u32>), Outcome>>,
}

impl<'a> Flow<'a> {
    pub fn new(plan: &'a Plan, tasks: &'a [Task]) -> Self {
        Self {
            plan,
            tasks,
            known: RefCell::default(),
        }
    }

    /// The tasks that are missing and can be created now.
    pub fn next(&self) -> Vec<NewTask> {
        let mut new = Vec::new();
        for step in self.plan.steps() {
            let round = match self.plan.loop_of(&step.id).map(|l| self.rounds(l)) {
                None => 1,
                Some(Ok(round)) => round,
                Some(Err(_)) => continue,
            };
            new.extend(self.missing(step, round));
        }
        new
    }

    /// The tasks of a step, in one round or in all.
    pub fn tasks(&self, step: &str, round: Option<u32>) -> impl Iterator<Item = &'a Task> {
        (self.tasks.iter()).filter(move |t| t.step == step && round.is_none_or(|r| t.round == r))
    }

    pub fn outcome(&self, step: &PlanStepSpec, round: Option<u32>) -> Outcome {
        let key = (step.id.clone(), round);
        if let Some(known) = self.known.borrow().get(&key) {
            return *known;
        }
        let settled = match (round, self.plan.loop_of(&step.id)) {
            (None, Some(l)) => self.rounds(l).is_err(),
            _ => {
                let round = round.unwrap_or(1);
                step.inputs()
                    .all(|i| self.input(step, i, round) != Outcome::Open)
                    && self.missing(step, round).is_empty()
            }
        };
        let states: Vec<TaskState> = self.tasks(&step.id, round).map(|t| t.state).collect();
        let outcome = if !settled || states.iter().any(|s| !s.is_final()) {
            Outcome::Open
        } else if states.is_empty() {
            Outcome::Nothing
        } else if states.contains(&TaskState::Done) {
            Outcome::Worked
        } else {
            Outcome::Failed
        };
        self.known.borrow_mut().insert(key, outcome);
        outcome
    }

    /// The results a task gets from a step it needs. In a loop these are the
    /// ones of its own round, otherwise all.
    pub fn round_seen(&self, reader: &str, input: &str, round: u32) -> Option<u32> {
        let together = (self.plan.loop_of(reader)).is_some_and(|l| l.body.contains(input));
        together.then_some(round)
    }

    fn input(&self, step: &PlanStepSpec, input: &str, round: u32) -> Outcome {
        let seen = self.round_seen(&step.id, input, round);
        self.outcome(self.plan.step(input), seen)
    }

    fn missing(&self, step: &PlanStepSpec, round: u32) -> Vec<NewTask> {
        let new = |item: &str, item_json: String, skipped| NewTask {
            step: step.id.clone(),
            round,
            item: item.to_string(),
            item_json,
            skipped,
        };
        let started = self.tasks(&step.id, Some(round)).next().is_some();
        let Some(list) = &step.for_each else {
            if started {
                return Vec::new();
            }
            let inputs: Vec<Outcome> =
                (step.inputs().map(|i| self.input(step, i, round))).collect();
            if inputs.contains(&Outcome::Open) {
                return Vec::new();
            }
            if !inputs.is_empty() && inputs.iter().all(|o| *o == Outcome::Failed) {
                return vec![new("", String::new(), Some(NO_INPUT))];
            }
            return match &step.variants {
                Some(variants) => variants
                    .iter()
                    .map(|v| new(v, String::new(), None))
                    .collect(),
                None => vec![new("", String::new(), None)],
            };
        };
        let mut others = step.inputs().filter(|i| i != list);
        if others.any(|i| self.input(step, i, round) == Outcome::Open) {
            return Vec::new();
        }
        // Does not wait for the whole list: each item gets its worker at once.
        let from = self.round_seen(&step.id, list, round);
        // An item found again in a later round was looked at already. A list from
        // outside the loop is worked through in every round.
        let in_loop = self.plan.loop_of(&step.id).is_some();
        let looked_at = if in_loop && from.is_none() {
            Some(round)
        } else {
            None
        };
        let mut seen: BTreeSet<String> =
            (self.tasks(&step.id, looked_at).map(|t| t.item.clone())).collect();
        let missing: Vec<NewTask> = (self.items(list, from).into_iter())
            .filter(|item| seen.insert(item.key.clone()))
            .map(|item| new(&item.key, serde_json::json!(item).to_string(), None))
            .collect();
        if missing.is_empty() && !started && self.input(step, list, round) == Outcome::Failed {
            return vec![new("", String::new(), Some(NO_INPUT))];
        }
        missing
    }

    /// The items of a list, or the ones a verdict step confirmed.
    fn items(&self, step: &str, round: Option<u32>) -> Vec<Item> {
        let returns = self.plan.step(step).returns;
        let done = (self.tasks(step, round)).filter(|t| t.state == TaskState::Done);
        match returns {
            ReturnType::Text => Vec::new(),
            ReturnType::List => done.flat_map(|t| answer::items(&t.output)).collect(),
            ReturnType::Verdict => done
                .filter(|t| {
                    answer::verdict(&t.output).is_some_and(|v| v.verdict == Judgement::Confirmed)
                })
                .filter_map(|t| serde_json::from_str(&t.item_json).ok())
                .collect(),
        }
    }

    /// The round a loop is in, or why there is no further one.
    pub fn rounds(&self, l: &Loop) -> Result<u32, String> {
        let through = self.plan.step(&l.through);
        let has_items = match through.returns {
            ReturnType::List => true,
            ReturnType::Verdict => through.for_each.is_some(),
            ReturnType::Text => false,
        };
        let finds = if has_items { &l.through } else { &l.root };
        let mut found = BTreeSet::new();
        for round in 1..=l.max_rounds {
            let outcomes: Vec<Outcome> = (l.body.iter())
                .map(|s| self.outcome(self.plan.step(s), Some(round)))
                .collect();
            if outcomes.contains(&Outcome::Open) {
                return Ok(round);
            }
            let before = found.len();
            found.extend(self.items(finds, Some(round)).into_iter().map(|i| i.key));
            if found.len() == before {
                return Err(match outcomes.contains(&Outcome::Failed) {
                    true => format!("ended because round {round} failed"),
                    false => format!("ended because round {round} found nothing new"),
                });
            }
        }
        Err(format!(
            "ended after {} rounds, the most the plan allows",
            l.max_rounds
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::plan::StartRequest;
    use serde_json::{Value, json};

    fn plan(steps: Value) -> Plan {
        let mut steps = steps;
        for s in steps.as_array_mut().unwrap() {
            for key in ["kind", "difficulty", "prompt"] {
                s[key] = json!("x");
            }
        }
        let request = json!({"workspace": "/", "name": "n", "goal": "g", "steps": steps});
        Plan::of(serde_json::from_value::<StartRequest>(request).unwrap()).unwrap()
    }

    /// Runs a plan: `work` gives the answer of each task, or none for a failure.
    /// Returns `step round item` in the order in which the tasks came up.
    fn run(plan: &Plan, work: impl Fn(&Task) -> Option<Value>) -> (Vec<String>, Vec<Task>) {
        let mut tasks: Vec<Task> = Vec::new();
        for _ in 0..200 {
            let new = Flow::new(plan, &tasks).next();
            let open = tasks.iter_mut().find(|t| t.state == TaskState::Waiting);
            if new.is_empty() && open.is_none() {
                let order = tasks
                    .iter()
                    .map(|t| format!("{} {} {}", t.step, t.round, t.item));
                return (order.collect(), tasks);
            }
            if let Some(task) = open {
                (task.state, task.output) = match work(task) {
                    Some(value) => (TaskState::Done, value.to_string()),
                    None => (TaskState::Failed, String::new()),
                };
            }
            for n in new {
                tasks.push(Task {
                    id: tasks.len() as i64,
                    state: n.skipped.map_or(TaskState::Waiting, |_| TaskState::Skipped),
                    step: n.step,
                    round: n.round,
                    item: n.item,
                    item_json: n.item_json,
                    ..Task::default()
                });
            }
        }
        panic!("the plan never ends: {tasks:?}");
    }

    fn list(keys: &[&str]) -> Option<Value> {
        let items: Vec<Value> = (keys.iter())
            .map(|k| json!({"key": k, "title": "t", "detail": "d", "location": "l"}))
            .collect();
        Some(json!({ "items": items }))
    }

    fn verdict(v: &str) -> Option<Value> {
        Some(json!({"verdict": v, "evidence": "e"}))
    }

    fn hunt(extra: Value) -> Plan {
        let mut steps = json!([
            {"id": "find", "returns": "list", "variants": ["x", "y"],
             "repeat": {"through": "check", "until": "no_new", "max_rounds": 4}},
            {"id": "check", "returns": "verdict", "for_each": "find"}
        ]);
        steps.as_array_mut().unwrap().push(extra);
        plan(steps)
    }

    #[test]
    fn rounds_go_on_while_something_new_is_confirmed() {
        let plan = hunt(json!({"id": "report", "after": ["check"]}));
        let (order, tasks) = run(&plan, |t| {
            match (t.step.as_str(), t.round, t.item.as_str()) {
                ("find", 1, "x") => list(&["a", "b", "a"]),
                ("find", 1, _) => list(&["b", "c"]),
                ("find", 2, "x") => list(&["c", "d"]),
                ("find", ..) => list(&["a", "e"]),
                ("check", _, "a" | "d") => verdict("confirmed"),
                ("check", _, "b") => verdict("unsure"),
                ("check", ..) => verdict("rejected"),
                _ => Some(json!("report")),
            }
        });
        // a is confirmed in round 1, d in round 2, nothing in round 3.
        assert_eq!(
            order,
            [
                "find 1 x",
                "find 1 y",
                "check 1 a",
                "check 1 b",
                "check 1 c",
                "find 2 x",
                "find 2 y",
                "check 2 d",
                "check 2 e",
                "find 3 x",
                "find 3 y",
                "report 1 "
            ]
        );
        let flow = Flow::new(&plan, &tasks);
        let why = flow.rounds(&plan.loops[0]).unwrap_err();
        assert!(why.contains("round 3 found nothing new"), "{why}");
    }

    #[test]
    fn rounds_stop_at_the_limit_or_when_a_round_fails() {
        let plan = hunt(json!({"id": "each", "for_each": "check"}));
        let (order, tasks) = run(&plan, |t| match t.step.as_str() {
            "find" => list(&[&format!("k{}", t.round)]),
            "check" => verdict("confirmed"),
            _ => Some(json!("ok")),
        });
        assert_eq!(order.iter().filter(|t| t.starts_with("find")).count(), 8);
        assert_eq!(order.iter().filter(|t| t.starts_with("each")).count(), 4);
        let flow = Flow::new(&plan, &tasks);
        assert!(flow.rounds(&plan.loops[0]).unwrap_err().contains("after 4"));

        let (order, tasks) = run(&plan, |t| match (t.step.as_str(), t.round) {
            ("find", 1) => list(&["a"]),
            ("find", _) => None,
            ("check", _) => verdict("confirmed"),
            _ => Some(json!("ok")),
        });
        assert!(!order.iter().any(|t| t.starts_with("find 3")), "{order:?}");
        let flow = Flow::new(&plan, &tasks);
        assert!(
            flow.rounds(&plan.loops[0])
                .unwrap_err()
                .contains("round 2 failed")
        );
        assert_eq!(flow.outcome(plan.step("find"), None), Outcome::Worked);
    }

    #[test]
    fn a_step_runs_with_the_inputs_there_are_and_not_without_any() {
        let plan = plan(json!([
            {"id": "a", "returns": "list"}, {"id": "b"},
            {"id": "each", "for_each": "a"},
            {"id": "some", "after": ["a", "b"]},
            {"id": "none", "after": ["a", "each"]}
        ]));
        let (order, tasks) = run(&plan, |t| (t.step != "a").then(|| json!("ok")));
        assert_eq!(order, ["a 1 ", "b 1 ", "each 1 ", "some 1 ", "none 1 "]);
        let state = |id: &str| tasks.iter().find(|t| t.step == id).unwrap().state;
        assert_eq!(state("some"), TaskState::Done);
        assert_eq!(
            (state("each"), state("none")),
            (TaskState::Skipped, TaskState::Skipped)
        );

        // Nothing to do is not a failure.
        let (order, tasks) = run(&plan, |t| {
            if t.step == "a" {
                list(&[])
            } else {
                Some(json!("ok"))
            }
        });
        assert_eq!(order, ["a 1 ", "b 1 ", "none 1 ", "some 1 "]);
        let flow = Flow::new(&plan, &tasks);
        assert_eq!(flow.outcome(plan.step("each"), None), Outcome::Nothing);
    }

    #[test]
    fn items_do_not_wait_for_the_whole_list() {
        let plan = hunt(json!({"id": "report", "after": ["check"]}));
        let mut tasks: Vec<Task> = ["x", "y"]
            .map(|v| Task {
                step: "find".into(),
                round: 1,
                item: v.into(),
                state: TaskState::Running,
                ..Task::default()
            })
            .into();
        assert!(Flow::new(&plan, &tasks).next().is_empty());
        tasks[1].state = TaskState::Done;
        tasks[1].output = list(&["k"]).unwrap().to_string();
        let new = Flow::new(&plan, &tasks).next();
        assert_eq!(
            (new.len(), new[0].step.as_str(), new[0].item.as_str()),
            (1, "check", "k")
        );
    }

    #[test]
    fn a_list_from_outside_a_loop_is_worked_through_in_each_round() {
        let plan = plan(json!([
            {"id": "files", "returns": "list"},
            {"id": "find", "returns": "list", "after": ["files"],
             "repeat": {"through": "check", "until": "no_new"}},
            {"id": "check", "returns": "verdict", "for_each": "files", "after": ["find"]},
            {"id": "report", "after": ["check"]}
        ]));
        let (order, _) = run(&plan, |t| match t.step.as_str() {
            "files" => list(&["f", "g"]),
            "find" => list(&["n"]),
            "check" => verdict("confirmed"),
            _ => Some(json!("ok")),
        });
        assert_eq!(
            order,
            [
                "files 1 ",
                "find 1 ",
                "check 1 f",
                "check 1 g",
                "find 2 ",
                "check 2 f",
                "check 2 g",
                "report 1 "
            ]
        );
    }

    #[test]
    fn a_long_chain_is_quick() {
        let steps: Vec<Value> = (0..40)
            .map(|i| match i {
                0 => json!({"id": "s0"}),
                1 => json!({"id": "s1", "after": ["s0"]}),
                _ => json!({"id": format!("s{i}"), "after": [format!("s{}", i - 1), format!("s{}", i - 2)]}),
            })
            .collect();
        assert_eq!(run(&plan(json!(steps)), |_| Some(json!("ok"))).0.len(), 40);
    }
}
