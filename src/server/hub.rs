//! MCP `join`, `post`, `inbox`, and `run_close` tool implementations.

use crate::hub::{Hub, JoinInput, Message, StartedBy};
use crate::server::ServerError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

/// What a worker of a swarm gives as its token.
pub(crate) const SELF: &str = "self";

pub const MAX_WAIT_SECONDS: f64 = 50.0;
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub const HUB_TOOL_NAMES: &[&str] = &["join", "post", "inbox", "run_close", "advise", "advice"];

pub fn hub_tool_names() -> Vec<String> {
    HUB_TOOL_NAMES.iter().map(|s| (*s).to_string()).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JoinResult {
    pub run_id: i64,
    pub step: String,
    pub agent: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct PostInput {
    #[schemars(description = "the sender's agent token")]
    pub token: String,
    #[schemars(description = "recipient step as a string, coord, or all")]
    pub to: String,
    pub topic: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(description = "message ID to reply to")]
    pub reply_to: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PostResult {
    pub message_id: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct InboxInput {
    #[schemars(description = "the receiving agent's token")]
    pub token: String,
    #[serde(default)]
    #[schemars(description = "return messages after this ID (default 0)")]
    pub after_id: i64,
    #[serde(default)]
    #[schemars(description = "how long to wait when the inbox is empty (default 0)")]
    pub wait_seconds: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InboxResult {
    pub messages: Vec<Message>,
    pub next_after_id: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct RunCloseInput {
    #[schemars(description = "the coordinator token returned by plan")]
    pub coordinator_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunCloseResult {
    pub unread: BTreeMap<String, i64>,
}

pub(crate) fn validate_wait(seconds: f64) -> Result<(), ServerError> {
    if !seconds.is_finite() || !(0.0..=MAX_WAIT_SECONDS).contains(&seconds) {
        return Err(ServerError::Message(format!(
            "wait_seconds must be between 0 and {}",
            MAX_WAIT_SECONDS as i64
        )));
    }
    Ok(())
}

pub(crate) async fn poll<T, F, R, C>(
    seconds: f64,
    mut read: F,
    ready: R,
    cancelled: C,
) -> Result<T, ServerError>
where
    F: FnMut() -> Result<T, ServerError>,
    R: Fn(&T) -> bool,
    C: Future<Output = ()>,
{
    validate_wait(seconds)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(seconds);
    let initial = read()?;
    if ready(&initial) || seconds == 0.0 {
        return Ok(initial);
    }

    tokio::pin!(cancelled);
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick fires immediately; consume it since we already did the initial read.
    interval.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = &mut cancelled => {
                return Err(ServerError::Message("request cancelled".to_string()));
            }
            _ = &mut sleep => {
                return read();
            }
            _ = interval.tick() => {
                let current = read()?;
                if ready(&current) {
                    return Ok(current);
                }
            }
        }
    }
}

pub(crate) fn handle_join(hub: &Hub, input: JoinInput) -> Result<JoinResult, ServerError> {
    let a = hub.resolve(&input.token)?;
    // A worker's CLI starts this server with the worker's own environment.
    let token = std::env::var(crate::TOKEN_ENV).unwrap_or_default();
    hub.mark_joined(&a, StartedBy::of(&token))?;
    Ok(JoinResult {
        run_id: a.run_id(),
        step: a.step().to_string(),
        agent: a.id(),
    })
}

pub(crate) fn handle_post(hub: &Hub, input: PostInput) -> Result<PostResult, ServerError> {
    let id = hub.post(
        &input.token,
        &input.to,
        &input.topic,
        &input.body,
        input.reply_to,
    )?;
    Ok(PostResult { message_id: id })
}

pub(crate) async fn handle_inbox<C: Future<Output = ()>>(
    hub: &Hub,
    input: InboxInput,
    cancelled: C,
) -> Result<InboxResult, ServerError> {
    let token = input.token;
    let after_id = input.after_id;
    let messages = poll(
        input.wait_seconds,
        || Ok(hub.inbox(&token, after_id, 0)?),
        |m: &Vec<Message>| !m.is_empty(),
        cancelled,
    )
    .await?;
    let next_after_id = messages.last().map_or(after_id, |m| m.id);
    Ok(InboxResult {
        messages,
        next_after_id,
    })
}

pub(crate) fn handle_run_close(
    hub: &Hub,
    input: RunCloseInput,
) -> Result<RunCloseResult, ServerError> {
    let unread = hub.close(&input.coordinator_token)?;
    Ok(RunCloseResult { unread })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::Participant;
    use crate::hub::test_support::{add_attempt, attempts};
    use crate::runner::test_support::ProcessGuard;
    use crate::stats::record::Owner;
    use crate::store::{Store, StoreError};

    #[test]
    fn a_join_starts_the_row_of_a_session_s_own_agent_and_never_that_of_a_worker() {
        let mut guard = ProcessGuard::acquire();
        let store = Store::open_memory().unwrap();
        let hub = Hub::with_system_clock(store.clone());
        let nobody = Participant::default();
        let run = hub
            .create_run(&nobody, std::slice::from_ref(&nobody))
            .unwrap();
        let token = run.step_tokens[0].clone();
        let agent = hub.resolve(&token).unwrap();
        store
            .write_tx(|tx| {
                let (run, agent) = (agent.run_id(), agent.id());
                add_attempt(tx, Owner::Plan { run, agent });
                Ok::<_, StoreError>(())
            })
            .unwrap();
        let join = || {
            let token = token.clone();
            handle_join(&hub, JoinInput { token }).unwrap();
            store.view(attempts).unwrap()
        };

        guard.set_env(crate::TOKEN_ENV, &token);
        let planned = join();
        assert_eq!(
            (planned[0].source.as_str(), planned[0].started),
            ("plan", None)
        );

        guard.remove_env(crate::TOKEN_ENV);
        let native = join();
        assert_eq!((native.len(), native[0].source.as_str()), (1, "native"));
        assert!(native[0].started.is_some());
        assert_eq!(join(), native, "joining twice starts once");
    }
}
