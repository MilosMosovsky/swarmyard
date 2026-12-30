//! MCP `advise` and `advice` tool implementations.

use crate::advisor::request::AdvisorPlan;
use crate::advisor::{AdvisorError, AdvisorResult, Jobs, Request, prepare};
use crate::config::Config;
use crate::hub::Hub;
use crate::pace::PaceError;
use crate::server::hub::{poll, validate_wait};
use crate::server::plan::assign;
use crate::server::{Deps, ServerError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::future::Future;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct AdviseInput {
    #[serde(flatten)]
    pub request: Request,
    #[serde(default)]
    pub wait_seconds: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct AdviceInput {
    pub job_id: String,
    #[serde(default)]
    pub wait_seconds: f64,
}

pub(crate) async fn handle_advise<C: Future<Output = ()>>(
    deps: &Deps,
    hub: &Hub,
    input: AdviseInput,
    cancelled: C,
) -> Result<AdvisorResult, ServerError> {
    validate_wait(input.wait_seconds)?;
    let cfg = (deps.config)()?;
    let mut prepared = prepare(
        hub,
        &cfg,
        input.request,
        deps.codex_advisor_available.as_ref(),
    )
    .await?;
    let Some(start_advisor) = deps.start_advisor.as_ref() else {
        return Err(ServerError::Message(
            "advisor worker launcher is unavailable".to_string(),
        ));
    };

    let receipt = request(deps, &cfg, &mut prepared).await?;
    let jobs = Jobs::new(deps.store.clone(), deps.now.clone());
    jobs.launch(&receipt.job_id, |id| start_advisor(id))?;

    let job_id = receipt.job_id.clone();
    let result = poll(
        input.wait_seconds,
        || Ok(jobs.lookup(&job_id)?),
        AdvisorResult::is_terminal,
        cancelled,
    )
    .await?;
    if result.is_terminal() {
        Ok(result)
    } else {
        Ok(receipt)
    }
}

/// Records a job for the first route that has a free model, the caller's own
/// company last.
async fn request(
    deps: &Deps,
    cfg: &Config,
    prepared: &mut AdvisorPlan,
) -> Result<AdvisorResult, ServerError> {
    let mut receipt = AdvisorResult::default();
    loop {
        let result = assign(
            deps,
            cfg,
            std::slice::from_ref(&prepared.step),
            std::slice::from_ref(&prepared.cell),
            |tx, in_p, out, _| {
                receipt = prepared.enqueue(tx, in_p.now, &out.assignments[0])?;
                Ok(())
            },
        )
        .await;
        match result {
            Ok(()) => return Ok(receipt),
            Err(ServerError::Pace(
                PaceError::AtLimit { passed_over, .. } | PaceError::NoneLeft { passed_over, .. },
            )) if prepared.use_fallback(&passed_over) => {
                continue;
            }
            Err(ServerError::Pace(PaceError::NoneLeft { .. })) => {
                return Err(AdvisorError::NoAdvisor.into());
            }
            Err(e) => return Err(ServerError::Message(format!("request advisor: {e}"))),
        }
    }
}

pub(crate) async fn handle_advice<C: Future<Output = ()>>(
    deps: &Deps,
    input: AdviceInput,
    cancelled: C,
) -> Result<AdvisorResult, ServerError> {
    let jobs = Jobs::new(deps.store.clone(), deps.now.clone());
    let job_id = input.job_id;
    poll(
        input.wait_seconds,
        || Ok(jobs.lookup(&job_id)?),
        AdvisorResult::is_terminal,
        cancelled,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_YAML;
    use crate::hub::Participant;
    use crate::pace::why::{Reason, Scope, Why};
    use crate::provider::ReadingStatus;
    use crate::server::test_support::{dec7_now, dec7_readings, shipped_config};
    use crate::server::{ToolMode, fixed_config};
    use crate::store::Store;
    use std::future::pending;
    use std::sync::Arc;

    fn setup(cfg: Config, caller: &str) -> (Deps, Hub, AdviseInput) {
        let deps = Deps {
            config: fixed_config(cfg),
            store: Store::open_memory().unwrap(),
            now: Arc::new(dec7_now),
            chooser: None,
            codex_advisor_available: None,
            start_advisor: Some(Arc::new(|_| Ok(()))),
            mode: ToolMode::Full,
            state_dir: None,
        };
        let hub = Hub::new(deps.store.clone(), deps.now.clone());
        let run = hub
            .create_run(
                &Participant::default(),
                &[Participant {
                    model: caller.into(),
                    ..Participant::default()
                }],
            )
            .unwrap();
        let input = AdviseInput {
            request: Request {
                token: run.step_tokens[0].clone(),
                question: "Which option?".into(),
                rationale: "Compare costs.".into(),
                difficulty: "medium".into(),
                ..Request::default()
            },
            wait_seconds: 0.0,
        };
        (deps, hub, input)
    }

    fn two_providers() -> Config {
        shipped_config().with_missing(["antigravity".into()].into())
    }

    #[tokio::test]
    async fn live_fallback_labels_the_receipt_result_and_mailbox_once() {
        for status in [ReadingStatus::Ok, ReadingStatus::Unavailable] {
            let (deps, hub, input) = setup(two_providers(), "opus");
            let token = input.request.token.clone();
            for mut reading in dec7_readings() {
                if reading.provider == "codex" {
                    assert_eq!(reading.windows[0].used_pct, 100.0);
                    reading.status = status;
                }
                deps.store.save_reading(&reading).unwrap();
            }
            let receipt = handle_advise(&deps, &hub, input, pending()).await.unwrap();
            let note = "Same-company second opinion (Anthropic): no other company's advisor was available.";
            assert_eq!(receipt.model, "sonnet");
            assert_eq!(receipt.note, note);
            let uses = deps.store.view(|tx| tx.pending()).unwrap();
            assert_eq!(uses.len(), 1);
            assert_eq!(uses[0].model, "sonnet");

            Jobs::new(deps.store.clone(), deps.now.clone())
                .run(&receipt.job_id, |_, _| {
                    Box::pin(async { Ok("Option B".into()) })
                })
                .await
                .unwrap();
            let answer = handle_advice(
                &deps,
                AdviceInput {
                    job_id: receipt.job_id,
                    wait_seconds: 0.0,
                },
                pending(),
            )
            .await
            .unwrap();
            assert_eq!(answer.note, note);
            assert_eq!(answer.answer, "Option B");
            let mail = hub.inbox(&token, 0, 10).unwrap();
            assert_eq!(mail.len(), 1);
            assert_eq!(mail[0].body, format!("{note}\n\nOption B"));
        }
    }

    #[tokio::test]
    async fn no_available_advisor_returns_no_advisor_without_starting_or_charging() {
        for strict in [false, true] {
            let mut cfg = two_providers();
            cfg.advisor_who_explicit = strict;
            let (mut deps, hub, input) = setup(cfg, "opus");
            deps.start_advisor = Some(Arc::new(|_| panic!("started unavailable advisor")));
            for mut reading in dec7_readings() {
                if !strict || reading.provider == "codex" {
                    reading.status = ReadingStatus::Unavailable;
                }
                deps.store.save_reading(&reading).unwrap();
            }
            let err = handle_advise(&deps, &hub, input, pending())
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "no_advisor");
            assert!(deps.store.view(|tx| tx.pending()).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn strict_company_rule_preserves_the_quota_error() {
        let mut cfg = two_providers();
        cfg.advisor_who_explicit = true;
        let (deps, hub, input) = setup(cfg, "opus");
        for reading in dec7_readings() {
            deps.store.save_reading(&reading).unwrap();
        }
        let err = handle_advise(&deps, &hub, input, pending())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at its limit"), "{err}");
    }

    #[tokio::test]
    async fn codex_check_filters_both_routes() {
        for (caller, want) in [("opus", "sonnet"), ("astra", "opus")] {
            let (mut deps, hub, input) = setup(two_providers(), caller);
            deps.codex_advisor_available = Some(Arc::new(|| Box::pin(async { false })));
            let receipt = handle_advise(&deps, &hub, input, pending()).await.unwrap();
            assert_eq!(receipt.model, want);
            assert_eq!(receipt.note.contains("Anthropic"), caller == "opus");
        }

        let mut cfg = two_providers();
        cfg.providers.get_mut("claude").unwrap().enabled = Some(false);
        let (mut deps, hub, input) = setup(cfg, "astra");
        deps.codex_advisor_available = Some(Arc::new(|| Box::pin(async { false })));
        let err = handle_advise(&deps, &hub, input, pending())
            .await
            .unwrap_err();
        assert!(matches!(err, ServerError::Advisor(AdvisorError::NoAdvisor)));
    }

    #[tokio::test]
    async fn one_company_advises_with_a_label_and_grok_can_only_ask() {
        for (provider, caller, model, company) in [
            ("claude", "opus", "sonnet", "Anthropic"),
            ("claude", "sonnet", "opus", "Anthropic"),
            ("codex", "astra", "sol", "OpenAI"),
            ("codex", "sol", "astra", "OpenAI"),
            ("antigravity", "neon", "helium", "Google"),
            ("antigravity", "helium", "neon", "Google"),
            ("claude", "grok-4.7", "opus", ""),
        ] {
            let mut cfg = crate::providers::test_support::added(DEFAULT_YAML, "grok");
            for (name, p) in &mut cfg.providers {
                p.enabled = Some(name == provider || name == "grok");
            }
            let (deps, hub, input) = setup(cfg, caller);
            let receipt = handle_advise(&deps, &hub, input, pending()).await.unwrap();
            assert_eq!(receipt.model, model, "{caller}");
            if company.is_empty() {
                assert!(receipt.note.is_empty());
            } else {
                assert_eq!(
                    receipt.note,
                    format!(
                        "Same-company second opinion ({company}): no other company's advisor was available."
                    )
                );
            }
        }
    }

    /// The reason of the route that [`request`] settled on.
    async fn why_of(deps: &Deps, hub: &Hub, input: AdviseInput) -> Why {
        let cfg = (deps.config)().unwrap();
        let check = deps.codex_advisor_available.as_ref();
        let mut prepared = prepare(hub, &cfg, input.request, check).await.unwrap();
        request(deps, &cfg, &mut prepared).await.unwrap();
        let (step, cell) = (prepared.step.clone(), prepared.cell.clone());
        let mut why = Why::default();
        assign(deps, &cfg, &[step], &[cell], |_, _, out, _| {
            why.clone_from(&out.assignments[0].why);
            Ok(())
        })
        .await
        .unwrap();
        why
    }

    #[tokio::test]
    async fn the_reason_names_the_skipped_company_and_after_the_fallback_the_others() {
        let reasons = |why: &Why| -> Vec<(String, Reason)> {
            (why.passed_over.iter())
                .map(|p| (p.provider.clone(), p.reason))
                .collect()
        };
        let (mut deps, hub, input) = setup(two_providers(), "opus");
        let why = why_of(&deps, &hub, input.clone()).await;
        assert_eq!(why.scope, Scope::OtherCompany);
        let claude = ("claude".to_string(), Reason::AskersCompany);
        assert!(reasons(&why).contains(&claude), "{why:?}");

        for reading in dec7_readings() {
            deps.store.save_reading(&reading).unwrap();
        }
        let why = why_of(&deps, &hub, input.clone()).await;
        assert_eq!(why.scope, Scope::SameCompany);
        let [missing, codex] = &reasons(&why)[..] else {
            panic!("{why:?}");
        };
        assert_eq!(*missing, ("antigravity".into(), Reason::NotInstalled));
        assert_eq!(codex.0, "codex");
        assert!(matches!(codex.1, Reason::AtLimit { until: Some(_) }));

        deps.codex_advisor_available = Some(Arc::new(|| Box::pin(async { false })));
        let why = why_of(&deps, &hub, input).await;
        assert_eq!(why.scope, Scope::SameCompany);
        assert_eq!(reasons(&why)[1], ("codex".into(), Reason::CannotAdvise));
    }
}
