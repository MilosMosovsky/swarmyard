//! Antigravity (`agy`) stream-json stdin/stdout protocol encoding and result extraction.

use crate::runner::RunnerError;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::io::Read;

/// `agy` print mode takes its prompt only as the `-p` argument or as stream-json on stdin.
/// Prompts carry tokens and evidence, so they always travel on stdin.
pub(crate) const AGY_STREAM_ARGS: &[&str] = &[
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "-p=",
];

#[derive(Serialize)]
struct UserMessage<'a> {
    content: &'a str,
}

#[derive(Serialize)]
struct UserEvent<'a> {
    event: &'static str,
    message: UserMessage<'a>,
}

pub(crate) fn agy_input(prompt: &[u8]) -> Result<Vec<u8>, RunnerError> {
    let content = String::from_utf8_lossy(prompt);
    let mut line = serde_json::to_vec(&UserEvent {
        event: "user",
        message: UserMessage {
            content: content.as_ref(),
        },
    })
    .map_err(|e| RunnerError::Invalid(format!("encode agy input: {e}")))?;
    line.push(b'\n');
    Ok(line)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AgyOutcome {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub response: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    denied_actions: Vec<Denied>,
}

#[derive(Debug, Deserialize)]
struct Denied {
    #[serde(default)]
    action: String,
}

impl AgyOutcome {
    pub(crate) fn was_refused(&self) -> bool {
        !self.denied_actions.is_empty()
    }

    /// Why there is no answer. agy calls it a success when it gave up because it
    /// was refused a tool. Its own explanation recommends to switch off all
    /// protection.
    pub(crate) fn no_answer(&self) -> Option<String> {
        if !self.response.trim().is_empty() {
            return None;
        }
        let refused: Vec<&str> = self.denied_actions.iter().map(|d| &*d.action).collect();
        Some(if refused.is_empty() {
            "gave no answer".into()
        } else {
            format!(
                "gave no answer after it was refused: {}",
                refused.join(", ")
            )
        })
    }
}

#[derive(Deserialize)]
struct StreamEvent<'a> {
    #[serde(default)]
    event: String,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
}

/// Extracts the final `result` event from an `agy --output-format stream-json` stream.
/// Returns `(raw_result, outcome, status_err)` so callers can still emit the final
/// result JSON object even when `status != "SUCCESS"`.
pub(crate) fn agy_result(stream: &[u8]) -> (Option<Vec<u8>>, AgyOutcome, Result<(), RunnerError>) {
    let mut last: Option<Vec<u8>> = None;
    for raw_line in stream.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_slice::<StreamEvent<'_>>(line)
            && ev.event == "result"
            && let Some(res) = ev.result
            && !res.get().is_empty()
        {
            last = Some(res.get().as_bytes().to_vec());
        }
    }
    let Some(last) = last else {
        return (
            None,
            AgyOutcome::default(),
            Err(RunnerError::Invalid("agy printed no result event".into())),
        );
    };
    let out: AgyOutcome = match serde_json::from_slice(&last) {
        Ok(out) => out,
        Err(e) => {
            return (
                None,
                AgyOutcome::default(),
                Err(RunnerError::Invalid(format!("parse agy result: {e}"))),
            );
        }
    };
    if out.status != "SUCCESS" {
        let err = RunnerError::Invalid(format!("agy status {}: {}", out.status, out.error));
        return (Some(last), out, Err(err));
    }
    (Some(last), out, Ok(()))
}

/// Reads the full prompt from `reader` and returns the stream-json line for `agy`'s stdin.
pub(crate) fn agy_prompt(reader: &mut dyn Read) -> Result<Vec<u8>, RunnerError> {
    let mut prompt = Vec::new();
    reader.read_to_end(&mut prompt)?;
    if prompt.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(RunnerError::Invalid("empty agy prompt".into()));
    }
    agy_input(&prompt)
}
