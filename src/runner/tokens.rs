//! Token counts of one worker, by the model that used them.

use crate::runner::worker::Cli;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::ops::AddAssign;

/// No token is in two of these counts, so their sum is what a model used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    /// Without cached input.
    pub input: u64,
    pub cache_read: u64,
    /// Cache writes kept for less than one hour.
    pub cache_write: u64,
    /// Cache writes kept for one hour or more.
    pub cache_write_long: u64,
    /// With reasoning.
    pub output: u64,
}

impl Counts {
    /// All tokens together, of every kind.
    pub fn total(&self) -> u64 {
        [
            self.input,
            self.cache_read,
            self.cache_write,
            self.cache_write_long,
            self.output,
        ]
        .into_iter()
        .fold(0, u64::saturating_add)
    }

    /// Everything that was sent to the model.
    pub fn prompt(&self) -> u64 {
        self.total() - self.output
    }

    fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

impl AddAssign for Counts {
    fn add_assign(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cache_write_long = self.cache_write_long.saturating_add(other.cache_write_long);
        self.output = self.output.saturating_add(other.output);
    }
}

crate::stats::words! {
    /// How much of what a worker used its counts cover.
    #[derive(Default)]
    pub enum Coverage {
        /// Nothing was counted. Never shown as zero.
        #[default]
        Unknown = "unknown",
        /// At least this much.
        Partial = "partial",
        Complete = "complete",
    }
}

/// What a worker used, as far as its CLI said so. The default is unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tokens {
    coverage: Coverage,
    by_model: BTreeMap<String, Counts>,
    /// Only the models for which it is known.
    largest_prompts: BTreeMap<String, u64>,
}

impl Tokens {
    /// Counts of a worker that still runs, or that ended without its totals.
    pub fn partial(by_model: BTreeMap<String, Counts>) -> Self {
        Self::new(Coverage::Partial, by_model)
    }

    /// The totals of the whole run.
    pub fn complete(by_model: BTreeMap<String, Counts>) -> Self {
        Self::new(Coverage::Complete, by_model)
    }

    /// Only zeros mean that the CLI did not count.
    fn new(coverage: Coverage, mut by_model: BTreeMap<String, Counts>) -> Self {
        by_model.retain(|_, counts| !counts.is_zero());
        if by_model.is_empty() {
            return Self::default();
        }
        Self {
            coverage,
            by_model,
            largest_prompts: BTreeMap::new(),
        }
    }

    /// Adds the largest prompt of each model whose requests were reported one by one.
    pub(crate) fn with_largest_prompts(mut self, mut largest: BTreeMap<String, u64>) -> Self {
        largest.retain(|model, _| self.by_model.contains_key(model));
        self.largest_prompts = largest;
        self
    }

    pub fn coverage(&self) -> Coverage {
        self.coverage
    }

    /// By model ID as the CLI names it. Empty only when the coverage is unknown.
    pub fn by_model(&self) -> &BTreeMap<String, Counts> {
        &self.by_model
    }

    /// The most that one request sent to this model, cached tokens included: some
    /// models cost more from a certain length on. `None` when the CLI did not tell.
    pub fn largest_prompt(&self, model: &str) -> Option<u64> {
        self.largest_prompts.get(model).copied()
    }
}

/// The prompts of the requests that a CLI reported one by one.
#[derive(Debug, Clone, Copy, Default)]
struct Prompts {
    sum: u64,
    largest: u64,
}

impl Prompts {
    fn add(&mut self, request: &Counts) {
        self.sum = self.sum.saturating_add(request.prompt());
        self.largest = self.largest.max(request.prompt());
    }

    /// The largest prompt of a run with this total. A total can hold requests that
    /// were not reported; together they must be too small to hide a larger one.
    fn largest_of(&self, total: &Counts) -> Option<u64> {
        let unseen = total.prompt().checked_sub(self.sum)?;
        (self.largest > 0 && unseen <= self.largest).then_some(self.largest)
    }
}

type ByModel = BTreeMap<String, Counts>;

/// Adds up what one CLI says about its use, event by event. Counts that lack an
/// expected field are left out, so a CLI that changed is uncounted, never zero.
#[derive(Debug)]
pub(crate) struct Meter {
    /// Names counts that come without a model.
    model: String,
    seen: Seen,
}

#[derive(Debug)]
enum Seen {
    Claude {
        /// By message ID, because Claude repeats a message with its usage.
        messages: HashMap<String, (String, Counts)>,
        total: Option<ByModel>,
    },
    Codex {
        total: Option<Counts>,
    },
    Agy {
        steps: Counts,
        prompts: Prompts,
        total: Option<Counts>,
    },
    Grok {
        prompts: ByModel,
        /// Every reply so far had the counts of its whole prompt.
        whole: bool,
        /// Grok gets another prompt only after a cancelled one.
        ended: bool,
    },
    /// Each reply counts only its last step.
    OpenCode {
        prompts: Counts,
    },
}

impl Meter {
    /// `model` is the ID that the CLI was started with.
    pub(crate) fn new(cli: Cli, model: &str) -> Self {
        let seen = match cli {
            Cli::Claude => Seen::Claude {
                messages: HashMap::new(),
                total: None,
            },
            Cli::Codex => Seen::Codex { total: None },
            Cli::Agy => Seen::Agy {
                steps: Counts::default(),
                prompts: Prompts::default(),
                total: None,
            },
            Cli::Grok => Seen::Grok {
                prompts: ByModel::new(),
                whole: true,
                ended: false,
            },
            Cli::OpenCode => Seen::OpenCode {
                prompts: Counts::default(),
            },
        };
        Self {
            model: model.into(),
            seen,
        }
    }

    /// Takes one event of the CLI's output. Says whether it held counts.
    pub(crate) fn read(&mut self, event: &Value) -> bool {
        self.counts_in(event).is_some()
    }

    fn counts_in(&mut self, event: &Value) -> Option<()> {
        match &mut self.seen {
            Seen::Claude { messages, total } => match event["type"].as_str()? {
                "assistant" => {
                    let message = &event["message"];
                    let counts = claude_message(&message["usage"])?;
                    let model = message["model"].as_str().unwrap_or(&self.model);
                    messages.insert(message["id"].as_str()?.into(), (model.into(), counts));
                }
                "result" => *total = Some(claude_total(event)?),
                _ => return None,
            },
            Seen::Codex { total } => {
                if event["type"] != "turn.completed" {
                    return None;
                }
                *total = Some(codex_turn(&event["usage"])?);
            }
            Seen::Agy {
                steps,
                prompts,
                total,
            } => match event["event"].as_str()? {
                "init" => {
                    self.model = event["init"]["model"].as_str()?.into();
                    return None;
                }
                "step_update" => {
                    let step = agy_usage(&event["step_update"]["usage"])?;
                    *steps += step;
                    prompts.add(&step);
                }
                // Also a result with an error status covers the whole run.
                "result" => {
                    let counts = agy_usage(&event["result"]["usage"])?;
                    *total = Some(counts).filter(|c| !c.is_zero());
                }
                _ => return None,
            },
            Seen::Grok {
                prompts,
                whole,
                ended,
            } => {
                let (said, last) = match event["result"]["stopReason"].as_str() {
                    Some(why) => (&event["result"]["_meta"], why != "cancelled"),
                    None => (&event.get("error")?["data"], true),
                };
                let (rows, exact) = grok_prompt(said, &self.model);
                *whole &= exact;
                *ended = last;
                for (model, counts) in rows {
                    *prompts.entry(model).or_default() += counts;
                }
            }
            Seen::OpenCode { prompts } => {
                event["result"]["stopReason"].as_str()?;
                *prompts += opencode_step(&event["result"]["usage"])?;
            }
        }
        Some(())
    }

    /// What it has counted so far.
    pub(crate) fn tokens(&self) -> Tokens {
        let one = |counts: Counts| ByModel::from([(self.model.clone(), counts)]);
        match &self.seen {
            Seen::Claude { messages, total } => {
                let mut sum = ByModel::new();
                let mut prompts: HashMap<&str, Prompts> = HashMap::new();
                for (model, counts) in messages.values() {
                    *sum.entry(model.clone()).or_default() += *counts;
                    prompts.entry(plain(model)).or_default().add(counts);
                }
                let tokens = match total {
                    Some(total) => Tokens::complete(total.clone()),
                    None => Tokens::partial(sum),
                };
                let largest = (tokens.by_model.iter())
                    .filter_map(|(model, counts)| {
                        let largest = prompts.get(plain(model))?.largest_of(counts)?;
                        Some((model.clone(), largest))
                    })
                    .collect();
                tokens.with_largest_prompts(largest)
            }
            Seen::Codex { total } => total.map(one).map(Tokens::complete).unwrap_or_default(),
            Seen::Agy {
                steps,
                prompts,
                total,
            } => {
                let tokens = match total {
                    Some(total) => Tokens::complete(one(*total)),
                    None => Tokens::partial(one(*steps)),
                };
                let largest = prompts.largest_of(&total.unwrap_or(*steps));
                tokens.with_largest_prompts(
                    largest
                        .map(|n| (self.model.clone(), n))
                        .into_iter()
                        .collect(),
                )
            }
            Seen::Grok {
                prompts,
                whole: true,
                ended: true,
            } => Tokens::complete(prompts.clone()),
            Seen::Grok { prompts, .. } => Tokens::partial(prompts.clone()),
            Seen::OpenCode { prompts } => Tokens::partial(one(*prompts)),
        }
    }
}

/// Claude's result can mark a model that takes long prompts, as in `opus[1m]`, where
/// its messages do not.
fn plain(model: &str) -> &str {
    model.strip_suffix("[1m]").unwrap_or(model)
}

fn count(usage: &Value, field: &str) -> Option<u64> {
    usage[field].as_u64()
}

/// Claude reports input without the cache, and output with thinking.
fn claude_message(usage: &Value) -> Option<Counts> {
    let written = count(usage, "cache_creation_input_tokens")?;
    let long = claude_long_writes(usage).min(written);
    Some(Counts {
        input: count(usage, "input_tokens")?,
        cache_read: count(usage, "cache_read_input_tokens")?,
        cache_write: written - long,
        cache_write_long: long,
        output: count(usage, "output_tokens")?,
    })
}

fn claude_long_writes(usage: &Value) -> u64 {
    count(&usage["cache_creation"], "ephemeral_1h_input_tokens").unwrap_or_default()
}

/// `None` when the result has no counts to replace those of the messages.
fn claude_total(result: &Value) -> Option<ByModel> {
    let models = result["modelUsage"].as_object()?;
    // The long writes of the whole result cannot be split between models.
    let of_all = match models.len() {
        1 => claude_long_writes(&result["usage"]),
        _ => 0,
    };
    let row = |usage: &Value| {
        let written = count(usage, "cacheCreationInputTokens")?;
        let long = count(usage, "cacheCreationEphemeral1hInputTokens")
            .unwrap_or(of_all)
            .min(written);
        Some(Counts {
            input: count(usage, "inputTokens")?,
            cache_read: count(usage, "cacheReadInputTokens")?,
            cache_write: written - long,
            cache_write_long: long,
            output: count(usage, "outputTokens")?,
        })
    };
    let rows: ByModel = (models.iter())
        .map(|(model, usage)| Some((model.clone(), row(usage)?)))
        .collect::<Option<_>>()?;
    rows.values().any(|c| !c.is_zero()).then_some(rows)
}

/// Codex reports input with the cache, and output with reasoning.
fn codex_turn(usage: &Value) -> Option<Counts> {
    let cache_read = count(usage, "cached_input_tokens")?;
    // Older versions do not report writes.
    let cache_write = count(usage, "cache_write_input_tokens").unwrap_or_default();
    Some(Counts {
        input: without(count(usage, "input_tokens")?, cache_read, cache_write),
        cache_read,
        cache_write,
        cache_write_long: 0,
        output: count(usage, "output_tokens")?,
    })
}

/// agy reports input without the cache, and output with thinking.
fn agy_usage(usage: &Value) -> Option<Counts> {
    Some(Counts {
        input: count(usage, "input_tokens")?,
        cache_read: count(usage, "cache_read_tokens")?,
        output: count(usage, "output_tokens")?,
        ..Counts::default()
    })
}

/// The counts in a reply's `_meta` or an error's `data`, and whether they cover
/// the whole prompt. Versions that send no usage of the prompt put a few counts
/// directly in `_meta`.
fn grok_prompt(said: &Value, model: &str) -> (ByModel, bool) {
    let usage = ["usage", "promptUsage"]
        .iter()
        .find_map(|field| said.get(field).filter(|usage| usage.is_object()));
    let exact = usage.is_some_and(|usage| {
        count(usage, "cachedReadTokens").is_some()
            && [usage, said].iter().all(|v| v["usageIsIncomplete"] != true)
    });
    let usage = usage.unwrap_or(said);
    let by_model = usage["modelUsage"].as_object().and_then(|rows| {
        rows.iter()
            .map(|(model, usage)| Some((model.clone(), grok_counts(usage)?)))
            .collect::<Option<ByModel>>()
    });
    if let Some(rows) = by_model.filter(|rows| !rows.is_empty()) {
        return (rows, exact);
    }
    match grok_counts(usage) {
        Some(counts) => {
            let model = said["modelId"].as_str().unwrap_or(model);
            (ByModel::from([(model.into(), counts)]), exact)
        }
        None => (ByModel::new(), false),
    }
}

/// Grok reports input with the cache, and output with reasoning.
fn grok_counts(usage: &Value) -> Option<Counts> {
    let cache_read = count(usage, "cachedReadTokens").unwrap_or_default();
    let cache_write = count(usage, "cacheCreationTokens").unwrap_or_default();
    Some(Counts {
        input: without(count(usage, "inputTokens")?, cache_read, cache_write),
        cache_read,
        cache_write,
        cache_write_long: 0,
        output: count(usage, "outputTokens")?,
    })
}

/// OpenCode reports input without the cache, and output without reasoning. It
/// leaves out the other counts when they are zero.
fn opencode_step(usage: &Value) -> Option<Counts> {
    let extra = |field| count(usage, field).unwrap_or_default();
    Some(Counts {
        input: count(usage, "inputTokens")?,
        cache_read: extra("cachedReadTokens"),
        cache_write: extra("cachedWriteTokens"),
        cache_write_long: 0,
        output: count(usage, "outputTokens")?.saturating_add(extra("thoughtTokens")),
    })
}

fn without(input: u64, cache_read: u64, cache_write: u64) -> u64 {
    input.saturating_sub(cache_read).saturating_sub(cache_write)
}

/// Recorded output of the CLIs, with only its counts.
#[cfg(test)]
pub(crate) mod samples {
    macro_rules! sample {
        ($name:literal) => {
            include_str!(concat!(
                "../../tests/fixtures/runner/usage/",
                $name,
                ".jsonl"
            ))
        };
    }
    pub(crate) const CLAUDE_FINISHED: &str = sample!("claude-finished");
    pub(crate) const CLAUDE_STOPPED: &str = sample!("claude-stopped");
    pub(crate) const CODEX_FINISHED: &str = sample!("codex-finished");
    pub(crate) const CODEX_STOPPED: &str = sample!("codex-stopped");
    pub(crate) const AGY_FINISHED: &str = sample!("agy-finished");
    pub(crate) const AGY_STOPPED: &str = sample!("agy-stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HAIKU: &str = "claude-haiku-5-5";

    fn meter(cli: Cli, events: &[Value]) -> Meter {
        let mut meter = Meter::new(cli, "asked");
        for event in events {
            meter.read(event);
        }
        meter
    }

    fn sample(cli: Cli, lines: &str) -> Tokens {
        let events: Vec<Value> = (lines.lines())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        meter(cli, &events).tokens()
    }

    /// Input, cache read, cache write, long cache write, output.
    fn counts([input, cache_read, cache_write, cache_write_long, output]: [u64; 5]) -> Counts {
        Counts {
            input,
            cache_read,
            cache_write,
            cache_write_long,
            output,
        }
    }

    fn rows(list: &[(&str, [u64; 5])]) -> ByModel {
        (list.iter().map(|(id, c)| (id.to_string(), counts(*c)))).collect()
    }

    /// `tokens` of one model, whose largest prompt is known.
    fn largest(tokens: Tokens, prompt: u64) -> Tokens {
        let models: Vec<String> = tokens.by_model().keys().cloned().collect();
        tokens.with_largest_prompts(models.into_iter().map(|m| (m, prompt)).collect())
    }

    #[test]
    fn each_recorded_run_gives_its_counts() {
        let agy = "gemini-helium-medium";
        for (cli, lines, want) in [
            (
                Cli::Claude,
                samples::CLAUDE_FINISHED,
                largest(
                    Tokens::complete(rows(&[(HAIKU, [10, 387_985, 0, 97_601, 901])])),
                    97_603,
                ),
            ),
            (
                Cli::Claude,
                samples::CLAUDE_STOPPED,
                largest(
                    Tokens::partial(rows(&[(HAIKU, [14, 590_435, 0, 102_273, 70])])),
                    102_275,
                ),
            ),
            (
                Cli::Codex,
                samples::CODEX_FINISHED,
                Tokens::complete(rows(&[("asked", [14_077, 61_326, 0, 0, 129])])),
            ),
            (Cli::Codex, samples::CODEX_STOPPED, Tokens::default()),
            (
                Cli::Agy,
                samples::AGY_FINISHED,
                largest(
                    Tokens::complete(rows(&[(agy, [37_143, 83_805, 0, 0, 569])])),
                    30_488,
                ),
            ),
            (
                Cli::Agy,
                samples::AGY_STOPPED,
                largest(
                    Tokens::complete(rows(&[(agy, [52_727, 268_165, 0, 0, 4_835])])),
                    34_703,
                ),
            ),
        ] {
            assert_eq!(sample(cli, lines), want, "{cli:?}");
        }
    }

    #[test]
    fn agy_steps_are_partial_and_add_up_to_the_result() {
        for lines in [samples::AGY_FINISHED, samples::AGY_STOPPED] {
            let (steps, _) = lines.trim_end().rsplit_once('\n').unwrap();
            let steps = sample(Cli::Agy, steps);
            assert_eq!(steps.coverage(), Coverage::Partial);
            assert_eq!(steps.by_model(), sample(Cli::Agy, lines).by_model());
        }
    }

    fn message(id: &str, output: u64) -> Value {
        json!({"type":"assistant","message":{"id":id,"model":HAIKU,"usage":{
            "input_tokens":2,"cache_read_input_tokens":30,"cache_creation_input_tokens":50,
            "cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":40},
            "output_tokens":output}}})
    }

    #[test]
    fn a_repeated_claude_message_counts_once_with_its_last_usage() {
        let events = ["a", "a", "a", "b"].map(|id| message(id, 5));
        let tokens = meter(Cli::Claude, &events).tokens();
        assert_eq!(
            tokens,
            largest(Tokens::partial(rows(&[(HAIKU, [4, 60, 20, 80, 10])])), 82)
        );
        let tokens = meter(Cli::Claude, &[message("a", 1), message("a", 9)]).tokens();
        assert_eq!(
            tokens,
            largest(Tokens::partial(rows(&[(HAIKU, [2, 30, 10, 40, 9])])), 82)
        );
    }

    #[test]
    fn a_largest_prompt_is_known_only_when_no_unseen_request_can_be_larger() {
        let result = |model: &str, input: u64| {
            json!({"type":"result","modelUsage":{model:{"inputTokens":input,"outputTokens":7,
                "cacheReadInputTokens":0,"cacheCreationInputTokens":0}}})
        };
        let found = |events: &[Value], model: &str| {
            let tokens = meter(Cli::Claude, events).tokens();
            assert_eq!(tokens.coverage(), Coverage::Complete);
            tokens.largest_prompt(model)
        };
        // Two requests of 82 tokens each.
        let of_two = |model: &str, input| {
            let events = [message("a", 1), message("b", 1), result(model, input)];
            found(&events, model)
        };
        assert_eq!(of_two(HAIKU, 164), Some(82));
        assert_eq!(of_two(HAIKU, 246), Some(82));
        assert_eq!(of_two(HAIKU, 247), None);
        assert_eq!(of_two(HAIKU, 100), None);
        assert_eq!(of_two("claude-haiku-5-5[1m]", 164), Some(82));
        assert_eq!(of_two("claude-opus-5-6", 164), None);
        assert_eq!(found(&[result(HAIKU, 50)], HAIKU), None);
        let codex = sample(Cli::Codex, samples::CODEX_FINISHED);
        assert_eq!(codex.largest_prompt("asked"), None);
    }

    #[test]
    fn a_claude_result_gives_a_row_for_each_model_also_after_an_error() {
        let row = |input: u64, long: Option<u64>| {
            let mut row = json!({"inputTokens":input,"outputTokens":7,
                "cacheReadInputTokens":3,"cacheCreationInputTokens":20});
            if let Some(long) = long {
                row["cacheCreationEphemeral1hInputTokens"] = json!(long);
            }
            row
        };
        let result = |a: Value, b: Value| {
            json!({"type":"result","subtype":"error_max_turns","is_error":true,
                "usage":{"cache_creation":{"ephemeral_1h_input_tokens":12}},
                "modelUsage":{"opus":a,"haiku":b}})
        };
        let events = [message("a", 5), result(row(1, Some(20)), row(2, Some(5)))];
        assert_eq!(
            meter(Cli::Claude, &events).tokens(),
            Tokens::complete(rows(&[
                ("opus", [1, 3, 0, 20, 7]),
                ("haiku", [2, 3, 15, 5, 7])
            ]))
        );
        // Without long writes per model, those of the whole result fit only one.
        let mut old = result(row(1, None), row(2, None));
        let two = meter(Cli::Claude, &[old.clone()]).tokens();
        assert_eq!(two.by_model()["opus"], counts([1, 3, 20, 0, 7]));
        old["modelUsage"] = json!({"opus":row(1, None)});
        let one = meter(Cli::Claude, &[old]).tokens();
        assert_eq!(one.by_model()["opus"], counts([1, 3, 8, 12, 7]));
    }

    #[test]
    fn a_total_without_counts_keeps_those_of_the_steps() {
        let zeros = json!({"inputTokens":0,"outputTokens":0,"cacheReadInputTokens":0,
            "cacheCreationInputTokens":0});
        let renamed = json!({"inputTokens":9,"output":9});
        for models in [
            json!({}),
            json!({"m":zeros}),
            json!({"m":renamed}),
            Value::Null,
        ] {
            let result = json!({"type":"result","modelUsage":models});
            let tokens = meter(Cli::Claude, &[message("a", 5), result.clone()]).tokens();
            assert_eq!(tokens.coverage(), Coverage::Partial, "{result}");
            assert_eq!(meter(Cli::Claude, &[result]).tokens(), Tokens::default());
        }
        let step = json!({"event":"step_update","step_update":{"usage":{
            "input_tokens":4,"cache_read_tokens":0,"output_tokens":1}}});
        for usage in [
            json!({"input_tokens":0,"cache_read_tokens":0,"output_tokens":0}),
            json!({"input_tokens":4}),
            Value::Null,
        ] {
            let result = json!({"event":"result","result":{"usage":usage}});
            let tokens = meter(Cli::Agy, &[step.clone(), result]).tokens();
            assert_eq!(
                tokens,
                largest(Tokens::partial(rows(&[("asked", [4, 0, 0, 0, 1])])), 4)
            );
        }
        for usage in [json!({"input_tokens":4,"output_tokens":1}), Value::Null] {
            let turn = json!({"type":"turn.completed","usage":usage});
            assert_eq!(meter(Cli::Codex, &[turn]).tokens(), Tokens::default());
        }
    }

    fn grok_usage(input: u64) -> Value {
        json!({"inputTokens":input,"outputTokens":50,"cachedReadTokens":60,
            "cacheCreationTokens":10,"reasoningTokens":20,"totalTokens":input + 50})
    }

    fn reply(why: &str, meta: Value) -> Value {
        json!({"jsonrpc":"2.0","id":6,"result":{"stopReason":why,"_meta":meta}})
    }

    #[test]
    fn a_grok_session_adds_its_prompts_and_is_complete_after_the_last() {
        let first = reply(
            "cancelled",
            json!({"modelId":"grok","usage":grok_usage(100)}),
        );
        let mut usage = grok_usage(270);
        usage["modelUsage"] = json!({"grok":grok_usage(200),"fast":grok_usage(70)});
        let second = reply("end_turn", json!({"modelId":"grok","usage":usage}));

        let mut meter = meter(Cli::Grok, &[first]);
        // Another prompt follows, and nothing is known of it.
        assert_eq!(
            meter.tokens(),
            Tokens::partial(rows(&[("grok", [30, 60, 10, 0, 50])]))
        );
        assert!(meter.read(&second));
        assert_eq!(
            meter.tokens(),
            Tokens::complete(rows(&[
                ("grok", [160, 120, 20, 0, 100]),
                ("fast", [0, 60, 10, 0, 50])
            ]))
        );
    }

    #[test]
    fn grok_counts_are_partial_when_they_do_not_cover_a_prompt() {
        let whole = reply("cancelled", json!({"usage":grok_usage(100)}));
        let flat = json!({"modelId":"grok","inputTokens":40,"outputTokens":5});
        let mut cut = grok_usage(100);
        cut["usageIsIncomplete"] = json!(true);
        for last in [flat.clone(), json!({"usage":cut}), json!({}), Value::Null] {
            let tokens = meter(Cli::Grok, &[whole.clone(), reply("end_turn", last)]).tokens();
            assert_eq!(tokens.coverage(), Coverage::Partial);
        }
        assert_eq!(
            meter(Cli::Grok, &[reply("end_turn", flat)]).tokens(),
            Tokens::partial(rows(&[("grok", [40, 0, 0, 0, 5])]))
        );
        let failed = |data: Value| json!({"jsonrpc":"2.0","id":6,"error":{"code":1,"data":data}});
        assert_eq!(
            meter(Cli::Grok, &[failed(json!({"promptUsage":grok_usage(100)}))]).tokens(),
            Tokens::complete(rows(&[("asked", [30, 60, 10, 0, 50])]))
        );
        assert_eq!(
            meter(Cli::Grok, &[failed(json!("no access"))]).tokens(),
            Tokens::default()
        );
    }

    #[test]
    fn opencode_is_always_partial_and_its_zeros_are_unknown() {
        let reply = |usage: Value| json!({"result":{"stopReason":"end_turn","usage":usage}});
        let zeros = reply(json!({"inputTokens":0,"outputTokens":0,"totalTokens":0}));
        assert_eq!(meter(Cli::OpenCode, &[zeros]).tokens(), Tokens::default());
        let used = reply(json!({"inputTokens":9,"outputTokens":4,"thoughtTokens":3,
            "cachedReadTokens":2,"totalTokens":18}));
        assert_eq!(
            meter(Cli::OpenCode, &[used]).tokens(),
            Tokens::partial(rows(&[("asked", [9, 2, 0, 0, 7])]))
        );
    }

    #[test]
    fn only_zeros_are_unknown_and_a_zero_model_is_left_out() {
        let used = Counts {
            input: 1,
            ..Counts::default()
        };
        let models = |list: &[(&str, Counts)]| -> ByModel {
            (list.iter().map(|(id, c)| (id.to_string(), *c))).collect()
        };
        let none = Tokens::complete(models(&[("a", Counts::default())]));
        assert_eq!(none, Tokens::default());
        assert_eq!(none.coverage(), Coverage::Unknown);
        let some = Tokens::partial(models(&[("a", Counts::default()), ("b", used)]));
        assert_eq!(some.coverage(), Coverage::Partial);
        assert_eq!(some.by_model(), &models(&[("b", used)]));
    }
}
