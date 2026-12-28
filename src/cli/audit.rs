//! `swarmyard runs` and `swarmyard show <run>` JSON audit commands.

use crate::advisor::{JobAudit, Jobs};
use crate::cli::{CliEnv, parse_common_flags};
use crate::hub::{Hub, RunAudit, RunSummary};
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuditReport {
    #[serde(flatten)]
    pub run: RunAudit,
    #[serde(rename = "advisor_jobs")]
    pub jobs: Vec<JobAudit>,
}

pub(crate) trait AuditReader {
    fn runs(&self) -> Result<Vec<RunSummary>, String>;
    fn show(&self, id: i64) -> Result<AuditReport, String>;
}

struct RealAuditReader {
    store: Store,
    now: Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>,
}

impl AuditReader for RealAuditReader {
    fn runs(&self) -> Result<Vec<RunSummary>, String> {
        Hub::new(self.store.clone(), Arc::clone(&self.now))
            .runs()
            .map_err(|e| e.to_string())
    }

    fn show(&self, id: i64) -> Result<AuditReport, String> {
        let run = Hub::new(self.store.clone(), Arc::clone(&self.now))
            .show(id)
            .map_err(|e| e.to_string())?;
        let jobs = Jobs::new(self.store.clone(), Arc::clone(&self.now))
            .for_run(id)
            .map_err(|e| e.to_string())?;
        Ok(AuditReport { run, jobs })
    }
}

pub fn run_runs(env: &mut CliEnv, args: &[String]) -> i32 {
    let now = Arc::clone(&env.now);
    run_audit_with(env, "runs", args, move |db_path| {
        let store = Store::open_read_only(db_path).map_err(|e| e.to_string())?;
        Ok(RealAuditReader {
            store,
            now: Arc::clone(&now),
        })
    })
}

pub fn run_show(env: &mut CliEnv, args: &[String]) -> i32 {
    let now = Arc::clone(&env.now);
    run_audit_with(env, "show", args, move |db_path| {
        let store = Store::open_read_only(db_path).map_err(|e| e.to_string())?;
        Ok(RealAuditReader {
            store,
            now: Arc::clone(&now),
        })
    })
}

pub(crate) fn run_audit_with<R, F>(env: &mut CliEnv, name: &str, args: &[String], open: F) -> i32
where
    R: AuditReader,
    F: FnOnce(&Path) -> Result<R, String>,
{
    let pos = match parse_common_flags(env, args, true) {
        Ok(pos) => pos,
        Err(code) => return code,
    };

    let run_id = if name == "show" {
        let parsed = pos.first().and_then(|s| s.parse::<i64>().ok());
        match parsed {
            Some(id) if pos.len() == 1 && id > 0 => id,
            _ => {
                let _ = writeln!(env.stderr, "usage: {} show <run>", crate::APP_NAME);
                return 2;
            }
        }
    } else {
        if !pos.is_empty() {
            let _ = writeln!(env.stderr, "usage: {} runs", crate::APP_NAME);
            return 2;
        }
        0
    };

    let reader = match open(&env.db_path) {
        Ok(r) => r,
        Err(err) => {
            let _ = writeln!(env.stderr, "open audit database: {err}");
            return 1;
        }
    };

    let json_res = if name == "show" {
        reader
            .show(run_id)
            .and_then(|report| serde_json::to_string_pretty(&report).map_err(|e| e.to_string()))
    } else {
        reader
            .runs()
            .and_then(|runs| serde_json::to_string_pretty(&runs).map_err(|e| e.to_string()))
    };

    match json_res {
        Ok(mut text) => {
            text.push('\n');
            if let Err(err) = env.stdout.write_all(text.as_bytes()) {
                let _ = writeln!(env.stderr, "{err}");
                return 1;
            }
            0
        }
        Err(err) => {
            let _ = writeln!(env.stderr, "{err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::advisor::AdvisorResult;
    use crate::cli::test_support::test_cli_env;
    use crate::hub::{AgentSummary, Message};
    use jiff::Timestamp;
    use std::collections::HashMap;
    use std::sync::Arc;

    struct FakeAudit {
        runs: Vec<RunSummary>,
        details: HashMap<i64, AuditReport>,
    }

    impl AuditReader for FakeAudit {
        fn runs(&self) -> Result<Vec<RunSummary>, String> {
            Ok(self.runs.clone())
        }
        fn show(&self, id: i64) -> Result<AuditReport, String> {
            self.details
                .get(&id)
                .cloned()
                .ok_or_else(|| format!("run {id} not found"))
        }
    }

    impl AuditReader for Arc<FakeAudit> {
        fn runs(&self) -> Result<Vec<RunSummary>, String> {
            (**self).runs()
        }
        fn show(&self, id: i64) -> Result<AuditReport, String> {
            (**self).show(id)
        }
    }

    #[test]
    fn test_audit_open_and_closed_runs() {
        let first_summary = RunSummary {
            id: 1,
            created: 1000,
            closed: Some(2000),
        };
        let second_summary = RunSummary {
            id: 2,
            created: 3000,
            closed: None,
        };

        let mut details = HashMap::new();
        details.insert(
            1,
            AuditReport {
                run: RunAudit {
                    summary: first_summary.clone(),
                    agents: vec![
                        AgentSummary {
                            step: "coord".into(),
                            model: String::new(),
                            role: "coordinator".into(),
                            unread: 0,
                        },
                        AgentSummary {
                            step: "1".into(),
                            model: "sol".into(),
                            role: "worker".into(),
                            unread: 1,
                        },
                    ],
                    messages: vec![Message {
                        id: 1,
                        run_id: 1,
                        from_agent: 1,
                        from_step: "coord".into(),
                        to_agent: Some(2),
                        topic: "status".into(),
                        body: "audit body".into(),
                        reply_to: None,
                        created_at: Timestamp::UNIX_EPOCH,
                    }],
                },
                jobs: vec![JobAudit {
                    result: AdvisorResult {
                        job_id: String::new(),
                        model: "opus".into(),
                        state: "done".into(),
                        answer: "answer".into(),
                        error: String::new(),
                        note: String::new(),
                    },
                    id: 1,
                    requester: "coord".into(),
                    question: "question".into(),
                    rationale: String::new(),
                    evidence: "notes".into(),
                }],
            },
        );
        details.insert(
            2,
            AuditReport {
                run: RunAudit {
                    summary: second_summary.clone(),
                    agents: vec![],
                    messages: vec![],
                },
                jobs: vec![],
            },
        );

        let fake = Arc::new(FakeAudit {
            runs: vec![second_summary.clone(), first_summary.clone()],
            details,
        });

        let (mut env, out, diag) = test_cli_env("");
        let f = Arc::clone(&fake);
        let code = run_audit_with(
            &mut env,
            "runs",
            &["--db".into(), "/tmp/fake.db".into()],
            move |_| Ok(f),
        );
        assert_eq!(code, 0, "stderr = {:?}", diag.to_string_lossy());
        let runs: Vec<RunSummary> = serde_json::from_slice(&out.bytes()).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].id, 2);
        assert!(runs[0].closed.is_none());
        assert_eq!(runs[1].id, 1);
        assert!(runs[1].closed.is_some());

        for id in [1i64, 2] {
            let (mut env, out, diag) = test_cli_env("");
            let f = Arc::clone(&fake);
            let code = run_audit_with(
                &mut env,
                "show",
                &["--db".into(), "/tmp/fake.db".into(), id.to_string()],
                move |_| Ok(f),
            );
            assert_eq!(code, 0, "stderr = {:?}", diag.to_string_lossy());
            let raw = out.to_string_lossy();
            assert!(!raw.contains("job_key") && !raw.contains("private-poll-key"));
            let got: AuditReport = serde_json::from_str(&raw).unwrap();
            assert_eq!(got.run.summary.id, id);
            if id == 1 {
                assert_eq!(got.jobs.len(), 1);
                assert_eq!(got.jobs[0].result.answer, "answer");
                assert_eq!(got.run.messages.len(), 1);
                assert_eq!(got.run.messages[0].body, "audit body");
                assert_eq!(got.run.agents.len(), 2);
                assert_eq!(got.run.agents[1].unread, 1);
            }
        }

        // Absent DB returns 1 and never creates a file.
        let tmp = tempfile::tempdir().unwrap();
        let absent = tmp.path().join("missing.db");
        let (mut env, _out, _diag) = test_cli_env("");
        let code = run_audit_with(
            &mut env,
            "runs",
            &["--db".into(), absent.to_string_lossy().into_owned()],
            |p| {
                if !p.exists() {
                    Err::<Arc<FakeAudit>, _>("no such file".into())
                } else {
                    Ok(Arc::clone(&fake))
                }
            },
        );
        assert_eq!(code, 1);
        assert!(!absent.exists(), "audit created a DB");

        // Usage errors return 2.
        for (cmd, args) in [
            ("runs", vec!["extra".into()]),
            ("show", vec![]),
            ("show", vec!["0".into()]),
            ("show", vec!["abc".into()]),
        ] {
            let (mut env, _out, _diag) = test_cli_env("");
            let f = Arc::clone(&fake);
            assert_eq!(run_audit_with(&mut env, cmd, &args, move |_| Ok(f)), 2);
        }
    }
}
