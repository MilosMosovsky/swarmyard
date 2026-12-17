//! Asks an AI to pick among under-pace models in the winning band.

use crate::BoxFuture;
use crate::pace::{Choice, ModelOption};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::process::Command;

const SCHEMA: &str = r#"{"type":"object","properties":{"picks":{"type":"array","items":{"type":"object","properties":{"step":{"type":"integer"},"model":{"type":"string"},"reason":{"type":"string"}},"required":["step","model","reason"]}}},"required":["picks"]}"#;

const INSTRUCTIONS: &str = "You route AI coding-agent steps to models across several paid subscriptions so that each subscription's weekly quota is used evenly up to its reset.\n\n\
For each step below, pick exactly one model from that step's options. Every option is already capable enough for the step and within its pace allowance.\n\
- \"ahead\" is percentage points relative to the subscription's pace line: more negative means more unused headroom. Prefer more headroom.\n\
- Spread a batch across different providers and subscriptions when headroom is similar, instead of sending every step to one.\n\
- Use the step's kind: favour models known to be strong at that kind of work when headroom is similar.\n\
- rule_pick is what a fixed rotation would choose; pick it unless you have a reason not to.\n\
Give a reason of at most 15 words per pick.\n\n\
Steps (JSON):\n";

#[derive(Debug, Error)]
pub enum ChooserError {
    #[error("no answer within {0:?}")]
    Timeout(Duration),
    #[error("parse agy answer: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("chooser failed: {0}")]
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChooserStep {
    pub step: usize,
    pub kind: String,
    pub difficulty: String,
    pub rule_pick: String,
    pub options: Vec<ModelOption>,
}

pub trait Chooser: Send + Sync {
    fn name(&self) -> &str;
    fn choose<'a>(
        &'a self,
        steps: &'a [ChooserStep],
    ) -> BoxFuture<'a, Result<HashMap<usize, Choice>, ChooserError>>;
}

pub type AgyRunner =
    Box<dyn Fn(Vec<String>) -> BoxFuture<'static, Result<Vec<u8>, ChooserError>> + Send + Sync>;

/// Runs the chooser prompt through `agy -p` with a JSON schema.
pub struct AgyChooser {
    pub model_id: String,
    pub timeout: Duration,
    pub run: AgyRunner,
}

impl AgyChooser {
    pub fn new(model_id: String, timeout: Duration) -> Self {
        Self::with_runner(model_id, timeout, |args| {
            Box::pin(async move {
                let output = Command::new("agy")
                    .args(&args)
                    .current_dir(std::env::temp_dir())
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .env(crate::ADVISOR_ENV, "1")
                    .kill_on_drop(true)
                    .output()
                    .await
                    .map_err(|e| ChooserError::Failed(e.to_string()))?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(ChooserError::Failed(format!(
                        "{}: {}",
                        output.status,
                        stderr.trim()
                    )));
                }
                Ok(output.stdout)
            })
        })
    }

    pub fn with_runner<F>(model_id: String, timeout: Duration, run: F) -> Self
    where
        F: Fn(Vec<String>) -> BoxFuture<'static, Result<Vec<u8>, ChooserError>>
            + Send
            + Sync
            + 'static,
    {
        Self {
            model_id,
            timeout,
            run: Box::new(run),
        }
    }
}

impl Chooser for AgyChooser {
    fn name(&self) -> &str {
        &self.model_id
    }

    fn choose<'a>(
        &'a self,
        steps: &'a [ChooserStep],
    ) -> BoxFuture<'a, Result<HashMap<usize, Choice>, ChooserError>> {
        Box::pin(async move {
            let body = serde_json::to_string(steps)?;
            let args = vec![
                "-p".to_string(),
                format!("{INSTRUCTIONS}{body}"),
                "--model".to_string(),
                self.model_id.clone(),
                "--output-format".to_string(),
                "json".to_string(),
                "--json-schema".to_string(),
                SCHEMA.to_string(),
                "--disable-slash-commands".to_string(),
                "--sandbox".to_string(),
                "--print-timeout".to_string(),
                format!("{}s", self.timeout.as_secs()),
            ];

            let out = tokio::time::timeout(self.timeout, (self.run)(args))
                .await
                .map_err(|_| ChooserError::Timeout(self.timeout))??;
            parse(&out)
        })
    }
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    status: String,
    structured_output: Option<StructuredOutput>,
}

#[derive(Deserialize)]
struct StructuredOutput {
    #[serde(default)]
    picks: Vec<Pick>,
}

#[derive(Deserialize)]
struct Pick {
    step: usize,
    model: String,
    #[serde(default)]
    reason: String,
}

fn parse(out: &[u8]) -> Result<HashMap<usize, Choice>, ChooserError> {
    let ans: Answer = serde_json::from_slice(out)?;
    if ans.status != "SUCCESS" {
        return Err(ChooserError::Failed(format!(
            "agy answered with status {:?} and no structured output",
            ans.status
        )));
    }
    let Some(structured) = ans.structured_output else {
        return Err(ChooserError::Failed(format!(
            "agy answered with status {:?} and no structured output",
            ans.status
        )));
    };
    let mut picks = HashMap::new();
    for p in structured.picks {
        picks.insert(
            p.step,
            Choice {
                model: p.model,
                reason: p.reason.trim().to_string(),
                by: String::new(),
                rejected: false,
            },
        );
    }
    Ok(picks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const RECORDED: &str = r#"{"conversation_id":"x","status":"SUCCESS","response":"{...}","duration_seconds":11.2,"num_turns":1,
"structured_output":{"picks":[{"model":"neon-high","reason":"Furthest under pace.","step":1},{"model":"haiku","reason":"Rotates subscription.","step":2}]}}"#;

    #[tokio::test]
    async fn choose_sends_steps_and_reads_structured_picks() {
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_ref = Arc::clone(&captured);

        let chooser = AgyChooser::with_runner(
            "gemini-4-neon-low".to_string(),
            Duration::from_secs(1),
            move |args| {
                let captured_ref = Arc::clone(&captured_ref);
                Box::pin(async move {
                    *captured_ref.lock().unwrap() = args;
                    Ok(RECORDED.as_bytes().to_vec())
                })
            },
        );

        assert_eq!(chooser.name(), "gemini-4-neon-low");

        let picks = chooser
            .choose(&[ChooserStep {
                step: 1,
                kind: "review".to_string(),
                difficulty: "medium".to_string(),
                rule_pick: "opus".to_string(),
                options: vec![
                    ModelOption {
                        model: "opus".to_string(),
                        provider: "claude".to_string(),
                        tier: "frontier".to_string(),
                        effort: "high".to_string(),
                        band: 50,
                        ahead: -10.0,
                    },
                    ModelOption {
                        model: "neon-high".to_string(),
                        provider: "antigravity".to_string(),
                        tier: "standard".to_string(),
                        effort: "high".to_string(),
                        band: 50,
                        ahead: -20.0,
                    },
                ],
            }])
            .await
            .unwrap();

        assert_eq!(picks[&1].model, "neon-high");
        assert_eq!(picks[&1].reason, "Furthest under pace.");
        assert_eq!(picks[&2].model, "haiku");

        let args = captured.lock().unwrap();
        assert!(args.iter().any(|a| a == "gemini-4-neon-low"));
        assert!(args.iter().any(|a| a == "--json-schema"));
        assert!(args[1].contains("\"neon-high\""), "prompt args: {args:?}");
    }

    #[tokio::test]
    async fn choose_reports_failures() {
        let step = [ChooserStep {
            step: 1,
            kind: "review".to_string(),
            difficulty: "medium".to_string(),
            rule_pick: String::new(),
            options: vec![],
        }];

        // exec error
        let c1 = AgyChooser::with_runner("m".to_string(), Duration::from_millis(20), |_| {
            Box::pin(async { Err(ChooserError::Failed("exit 1".to_string())) })
        });
        assert!(c1.choose(&step).await.is_err());

        // no structured output
        let c2 = AgyChooser::with_runner("m".to_string(), Duration::from_millis(20), |_| {
            Box::pin(async { Ok(br#"{"status":"ERROR"}"#.to_vec()) })
        });
        assert!(c2.choose(&step).await.is_err());

        // not json
        let c3 = AgyChooser::with_runner("m".to_string(), Duration::from_millis(20), |_| {
            Box::pin(async { Ok(b"oops".to_vec()) })
        });
        assert!(matches!(
            c3.choose(&step).await,
            Err(ChooserError::Parse(_))
        ));

        // timeout
        let c4 = AgyChooser::with_runner("m".to_string(), Duration::from_millis(20), |_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(Vec::new())
            })
        });
        assert!(matches!(
            c4.choose(&step).await,
            Err(ChooserError::Timeout(_))
        ));
    }
}
