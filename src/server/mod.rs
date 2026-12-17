//! MCP server (`rmcp`) exposing planning, status, hub, and advisor tools per process mode.

pub mod advisor;
pub mod hub;
pub mod plan;

pub use advisor::{AdviceInput, AdviseInput};
pub use hub::{
    HUB_TOOL_NAMES, InboxInput, InboxResult, JoinResult, PostInput, PostResult, RunCloseInput,
    RunCloseResult, hub_tool_names,
};
pub use plan::{
    AccountStatus, PlanInput, PlanResult, PlanStep, ProviderStatus, QuotaStatus, StatusInput,
    StatusResult, plan, status,
};

use crate::BoxFuture;
use crate::advisor::AdvisorResult;
use crate::chooser::Chooser;
use crate::config::{Config, ConfigError, DIFFICULTIES, WRAPPERS};
use crate::hub::{Hub, JOIN_TOOL, JoinInput, MESSAGE_NOTICE};
use crate::store::{Store, StoreError};
use jiff::Timestamp;
use rmcp::ErrorData as McpError;
use rmcp::ServerHandler;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestMethod, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    Implementation, JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    Pace(#[from] crate::pace::PaceError),
    #[error("{0}")]
    Hub(#[from] crate::hub::HubError),
    #[error("{0}")]
    Advisor(#[from] crate::advisor::AdvisorError),
    #[error("{0}")]
    Message(String),
}

/// Controls which MCP tools this server process exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolMode {
    /// Coordinator session: exposes `plan` + `status` + hub + advisor tools.
    Full,
    /// Worker session (`PACEYARD_TOKEN` set): hides `plan`, exposes `status` + hub + advisor tools.
    Worker,
    /// Advisor/chooser session (`PACEYARD_ADVISOR=1`): exposes no tools at all.
    Empty,
}

#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct Deps {
    pub codex_advisor_available: Option<Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>>,
    pub config: Arc<dyn Fn() -> Result<Arc<Config>, ConfigError> + Send + Sync>,
    pub store: Store,
    pub now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    pub chooser: Option<Arc<dyn Fn(&Config) -> Option<Arc<dyn Chooser>> + Send + Sync>>,
    pub start_advisor: Option<Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>>,
    pub mode: ToolMode,
}

pub fn fixed_config(
    cfg: Config,
) -> Arc<dyn Fn() -> Result<Arc<Config>, ConfigError> + Send + Sync> {
    let shared = Arc::new(cfg);
    Arc::new(move || Ok(Arc::clone(&shared)))
}

#[derive(Clone)]
enum ServerBackend {
    Real(Deps),
    Empty,
    #[cfg(test)]
    Test(Arc<test_support::TestServerEnv>),
}

/// Hand-written `ServerHandler` whose `list_tools` / `call_tool` filter by `ToolMode`.
#[derive(Clone)]
pub struct PaceyardServer {
    backend: ServerBackend,
    mode: ToolMode,
    version: String,
    startup_kinds: String,
}

impl PaceyardServer {
    /// Creates an empty MCP server with no tools (`PACEYARD_ADVISOR=1`).
    pub(crate) fn empty(version: &str) -> Self {
        Self {
            backend: ServerBackend::Empty,
            mode: ToolMode::Empty,
            version: version.to_string(),
            startup_kinds: String::new(),
        }
    }

    pub(crate) async fn serve_on_stdio(self) -> Result<(), ServerError> {
        let running = self
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| ServerError::Message(format!("mcp initialize: {e}")))?;
        running
            .waiting()
            .await
            .map_err(|e| ServerError::Message(format!("mcp serve: {e}")))?;
        Ok(())
    }

    fn tool_definitions(&self) -> Vec<Tool> {
        if self.mode == ToolMode::Empty {
            return Vec::new();
        }
        let mut tools = Vec::with_capacity(8);
        if self.mode == ToolMode::Full {
            let mut wrappers: Vec<&str> = WRAPPERS.to_vec();
            wrappers.sort_unstable();
            let plan_desc = format!(
                "Assign a model, effort and wrapper to every step of a dispatch before starting an ULTRACODE workflow or spawning subagents. \
                 Pass all steps in one call. Kinds: {}. Difficulties: {}. \
                 Each step returns model, cli_model_id, effort, wrapper ({}), provider and reason; \
                 warning means every eligible model is ahead of pace, fallback means pacing was skipped because usage is unknown; stale_providers were paced from their last known reading; \
                 chosen_by names the AI that picked among the under-pace models, or why the rules picked. \
                 Surface any reset_advice to the user; never redeem a credit yourself. \
                 Pass run=true to create a run and receive its run_id, coordinator_token and a token for each step's mailbox. \
                 {}",
                self.startup_kinds,
                DIFFICULTIES.join(", "),
                wrappers.join(" | "),
                MESSAGE_NOTICE
            );
            tools.push(
                Tool::new("plan", plan_desc, JsonObject::new())
                    .with_input_schema::<PlanInput>()
                    .with_output_schema::<PlanResult>(),
            );
        }

        tools.push(
            Tool::new(
                "status",
                "Show each provider's quota usage against its pace line, pending estimates, free reset credits and reset advice. \
                 Reset advice is for the user: show it, never run its command or redeem a credit yourself.",
                JsonObject::new(),
            )
            .with_input_schema::<StatusInput>()
            .with_output_schema::<StatusResult>(),
        );

        tools.push(
            Tool::new(
                JOIN_TOOL,
                format!(
                    "Identify your mailbox in a planned run. Call this first with the token from your dispatch. {MESSAGE_NOTICE}"
                ),
                JsonObject::new(),
            )
            .with_input_schema::<JoinInput>()
            .with_output_schema::<JoinResult>(),
        );

        tools.push(
            Tool::new(
                "post",
                format!(
                    "Send a message to another step, the coordinator, or all other agents in the run. {MESSAGE_NOTICE}"
                ),
                JsonObject::new(),
            )
            .with_input_schema::<PostInput>()
            .with_output_schema::<PostResult>(),
        );

        tools.push(
            Tool::new(
                "inbox",
                format!(
                    "Read messages in ID order, starting after after_id. Use next_after_id to continue or an earlier ID to replay. \
                     When empty, wait up to {} seconds as requested. {MESSAGE_NOTICE}",
                    hub::MAX_WAIT_SECONDS as i64
                ),
                JsonObject::new(),
            )
            .with_input_schema::<InboxInput>()
            .with_output_schema::<InboxResult>(),
        );

        tools.push(
            Tool::new(
                "run_close",
                format!(
                    "Close a run with its coordinator token and return an unread delivery count for each step, including the coordinator. {MESSAGE_NOTICE}"
                ),
                JsonObject::new(),
            )
            .with_input_schema::<RunCloseInput>()
            .with_output_schema::<RunCloseResult>(),
        );

        tools.push(
            Tool::new(
                "advise",
                "Request a tool-less second opinion from a paced frontier model of a different origin. Supply a worker token or caller_model. Evidence files are snapshotted at submission. Keep the returned job_id to retrieve the answer.",
                JsonObject::new(),
            )
            .with_input_schema::<AdviseInput>()
            .with_output_schema::<AdvisorResult>(),
        );

        tools.push(
            Tool::new(
                "advice",
                "Read an advisor job by its private job_id, optionally waiting up to 50 seconds for its answer.",
                JsonObject::new(),
            )
            .with_input_schema::<AdviceInput>()
            .with_output_schema::<AdvisorResult>(),
        );

        tools
    }
}

pub fn build_server(deps: Deps, version: &str) -> PaceyardServer {
    let mode = deps.mode;
    let startup_kinds = if mode == ToolMode::Full {
        match (deps.config)() {
            Ok(cfg) => cfg.kind_names().join(", "),
            Err(_) => "see config.yaml".to_string(),
        }
    } else {
        String::new()
    };
    PaceyardServer {
        backend: ServerBackend::Real(deps),
        mode,
        version: version.to_string(),
        startup_kinds,
    }
}

pub async fn serve_stdio(deps: Deps, version: &str) -> Result<(), ServerError> {
    build_server(deps, version).serve_on_stdio().await
}

fn decode_args<T: DeserializeOwned>(
    args: Option<serde_json::Map<String, Value>>,
) -> Result<T, McpError> {
    let val = Value::Object(args.unwrap_or_default());
    serde_json::from_value(val)
        .map_err(|e| McpError::invalid_params(format!("invalid arguments: {e}"), None))
}

fn tool_outcome<T: Serialize>(res: Result<T, ServerError>) -> Result<CallToolResponse, McpError> {
    match res {
        Ok(val) => {
            let json = serde_json::to_value(val).map_err(|e| {
                McpError::internal_error(format!("serialize tool result: {e}"), None)
            })?;
            Ok(CallToolResult::structured(json).into())
        }
        Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(err.to_string())]).into()),
    }
}

impl ServerHandler for PaceyardServer {
    fn get_info(&self) -> ServerConfig {
        let caps = if self.mode == ToolMode::Empty {
            ServerCapabilities::default()
        } else {
            ServerCapabilities::builder().enable_tools().build()
        };
        ServerConfig::new(caps)
            .with_server_info(Implementation::new(crate::APP_NAME, self.version.clone()))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tool_definitions()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if self.mode == ToolMode::Empty {
            return Err(McpError::method_not_found::<CallToolRequestMethod>());
        }
        let name = request.name.as_ref();
        if name == "plan" && self.mode != ToolMode::Full {
            return Err(McpError::invalid_params(
                format!("unknown tool {name:?}"),
                None,
            ));
        }

        match &self.backend {
            ServerBackend::Empty => Err(McpError::method_not_found::<CallToolRequestMethod>()),
            ServerBackend::Real(deps) => {
                let h = Hub::new(deps.store.clone(), deps.now.clone());
                let cancelled = context.ct.cancelled();
                match name {
                    "plan" => {
                        let input: PlanInput = decode_args(request.arguments)?;
                        tool_outcome(plan::plan(deps, input).await)
                    }
                    "status" => {
                        let _input: StatusInput = decode_args(request.arguments)?;
                        tool_outcome(plan::status(deps))
                    }
                    JOIN_TOOL => {
                        let input: JoinInput = decode_args(request.arguments)?;
                        tool_outcome(hub::handle_join(&h, input))
                    }
                    "post" => {
                        let input: PostInput = decode_args(request.arguments)?;
                        tool_outcome(hub::handle_post(&h, input))
                    }
                    "inbox" => {
                        let input: InboxInput = decode_args(request.arguments)?;
                        tool_outcome(hub::handle_inbox(&h, input, cancelled).await)
                    }
                    "run_close" => {
                        let input: RunCloseInput = decode_args(request.arguments)?;
                        tool_outcome(hub::handle_run_close(&h, input))
                    }
                    "advise" => {
                        let input: AdviseInput = decode_args(request.arguments)?;
                        tool_outcome(advisor::handle_advise(deps, &h, input, cancelled).await)
                    }
                    "advice" => {
                        let input: AdviceInput = decode_args(request.arguments)?;
                        tool_outcome(advisor::handle_advice(deps, input, cancelled).await)
                    }
                    _ => Err(McpError::invalid_params(
                        format!("unknown tool {name:?}"),
                        None,
                    )),
                }
            }
            #[cfg(test)]
            ServerBackend::Test(env) => {
                env.call_tool(name, request.arguments, context.ct.cancelled())
                    .await
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::advice::{Advice, AdviceKind};
    use crate::advisor::jobs::test_support::TestJobs;
    use crate::advisor::request::test_support::{
        FakeConfigOps, fake_load_default_config, fake_provider_origin,
    };
    use crate::advisor::request::{CodexAdvisorCheck, prepare_with};
    use crate::chooser::ChooserStep;
    use crate::config::{Cell, DEFAULT_DIFFICULTY, Entry, TIERS, ULTRAHARD_TIER};
    use crate::hub::test_support::TestDb;
    use crate::pace::{Assignment, Choice, ModelOption, Output, Planned, Step, Use};
    use crate::provider::{CREDIT_AVAILABLE, Credit, Reading, ReadingStatus, Window};
    use crate::store::{Pending, Tx};
    use jiff::SignedDuration;
    use rusqlite::{OptionalExtension, params};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;

    pub(crate) type TestChooserFactory =
        Arc<dyn Fn(&Config) -> Option<Arc<dyn Chooser>> + Send + Sync>;
    pub(crate) type TestAdvisorStarter = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

    /// In-memory test server backend backed by real SQLite (`SCHEMA_SQL`) and
    /// self-contained pacing/config/advice fakes so U3 tests run without calling
    /// any unimplemented functions in U1/U2/U5.
    pub(crate) struct TestServerEnv {
        pub(crate) db: Arc<TestDb>,
        pub(crate) config: Arc<Mutex<Config>>,
        pub(crate) now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
        pub(crate) chooser: Option<TestChooserFactory>,
        pub(crate) start_advisor: Option<TestAdvisorStarter>,
        pub(crate) codex_advisor_available: Option<CodexAdvisorCheck>,
        pub(crate) env_advisor: Arc<Mutex<Option<String>>>,
        pub(crate) env_token: Arc<Mutex<Option<String>>>,
        pub(crate) workspace_dir: Arc<Mutex<String>>,
        pub(crate) workspace_identity: Arc<Mutex<String>>,
    }

    impl TestServerEnv {
        pub(crate) fn new(db: Arc<TestDb>, cfg: Config, now: Timestamp) -> Arc<Self> {
            Arc::new(Self {
                db,
                config: Arc::new(Mutex::new(cfg)),
                now: Arc::new(move || now),
                chooser: None,
                start_advisor: Some(Arc::new(|_| Ok(()))),
                codex_advisor_available: None,
                env_advisor: Arc::new(Mutex::new(None)),
                env_token: Arc::new(Mutex::new(None)),
                workspace_dir: Arc::new(Mutex::new(".".to_string())),
                workspace_identity: Arc::new(Mutex::new(String::new())),
            })
        }

        pub(crate) fn hub(&self) -> Hub {
            Hub::new_test(Arc::clone(&self.db), Arc::clone(&self.now))
        }

        pub(crate) fn jobs(&self) -> TestJobs {
            TestJobs {
                db: Arc::clone(&self.db),
                now: Arc::clone(&self.now),
            }
        }

        pub(crate) fn server(self: &Arc<Self>, mode: ToolMode) -> PaceyardServer {
            let startup_kinds = if mode == ToolMode::Full {
                let cfg = self.config.lock().unwrap();
                fake_kind_names(&cfg).join(", ")
            } else {
                String::new()
            };
            PaceyardServer {
                backend: ServerBackend::Test(Arc::clone(self)),
                mode,
                version: "test".to_string(),
                startup_kinds,
            }
        }

        pub(crate) fn save_reading(&self, r: &Reading) {
            self.db
                .write_tx::<_, _, StoreError>(|tx| {
                    let id: i64 = tx.conn().query_row(
                        "INSERT INTO readings(provider, taken_at, status, err, available_credits) \
                         VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
                        params![
                            r.provider,
                            r.taken_at.as_millisecond(),
                            r.status.as_str(),
                            r.err,
                            r.available_credits,
                        ],
                        |row| row.get(0),
                    )?;
                    for w in &r.windows {
                        tx.conn().execute(
                            "INSERT INTO windows(reading_id, quota, account, used_pct, resets_at, length_ms, read_at, ok, active) \
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                            params![
                                id,
                                w.quota,
                                w.account,
                                w.used_pct,
                                w.resets_at.as_millisecond(),
                                w.length.as_millis() as i64,
                                w.read_at.as_millisecond(),
                                i32::from(w.ok),
                                i32::from(w.active),
                            ],
                        )?;
                    }
                    for c in &r.credits {
                        tx.conn().execute(
                            "INSERT INTO credits(reading_id, credit_id, status, expires_at) \
                             VALUES (?1, ?2, ?3, ?4)",
                            params![id, c.id, c.status, c.expires_at.as_millisecond()],
                        )?;
                    }
                    Ok(())
                })
                .expect("save reading");
        }

        pub(crate) async fn call_tool<C: std::future::Future<Output = ()>>(
            &self,
            name: &str,
            arguments: Option<serde_json::Map<String, Value>>,
            cancelled: C,
        ) -> Result<CallToolResponse, McpError> {
            let h = self.hub();
            match name {
                "plan" => {
                    let input: PlanInput = decode_args(arguments)?;
                    tool_outcome(self.handle_plan(input).await)
                }
                "status" => {
                    let _input: StatusInput = decode_args(arguments)?;
                    tool_outcome(self.handle_status())
                }
                JOIN_TOOL => {
                    let input: JoinInput = decode_args(arguments)?;
                    tool_outcome(hub::handle_join(&h, input))
                }
                "post" => {
                    let input: PostInput = decode_args(arguments)?;
                    tool_outcome(hub::handle_post(&h, input))
                }
                "inbox" => {
                    let input: InboxInput = decode_args(arguments)?;
                    tool_outcome(hub::handle_inbox(&h, input, cancelled).await)
                }
                "run_close" => {
                    let input: RunCloseInput = decode_args(arguments)?;
                    tool_outcome(hub::handle_run_close(&h, input))
                }
                "advise" => {
                    let input: AdviseInput = decode_args(arguments)?;
                    tool_outcome(self.handle_advise(input, cancelled).await)
                }
                "advice" => {
                    let input: AdviceInput = decode_args(arguments)?;
                    tool_outcome(self.handle_advice(input, cancelled).await)
                }
                _ => Err(McpError::invalid_params(
                    format!("unknown tool {name:?}"),
                    None,
                )),
            }
        }

        async fn handle_plan(&self, input: PlanInput) -> Result<PlanResult, ServerError> {
            if input.steps.is_empty() {
                return Err(ServerError::Message(
                    "plan needs at least one step".to_string(),
                ));
            }
            let cfg = self.config.lock().unwrap().clone();
            let cells = fake_cells(&cfg, &input.steps)?;
            let mut res = PlanResult {
                steps: Vec::new(),
                reset_advice: Vec::new(),
                stale_providers: Vec::new(),
                run_id: 0,
                coordinator_token: String::new(),
                chosen_by: String::new(),
            };
            self.assign(
                &cfg,
                &input.steps,
                &cells,
                |tx, readings, now, out, chosen_by| {
                    res.steps = out
                        .assignments
                        .into_iter()
                        .map(|assignment| PlanStep {
                            assignment,
                            token: String::new(),
                        })
                        .collect();
                    res.chosen_by = chosen_by;
                    res.stale_providers = out.stale;
                    res.reset_advice = fake_advice_for(&cfg, readings, now);
                    if input.run {
                        plan::create_plan_run(tx, now, &mut res, fake_provider_origin)?;
                    }
                    Ok(())
                },
            )
            .await
            .map_err(|e| ServerError::Message(format!("record plan: {e}")))?;
            Ok(res)
        }

        fn handle_status(&self) -> Result<StatusResult, ServerError> {
            let cfg = self.config.lock().unwrap().clone();
            let now = (self.now)();
            self.db.view(|tx| {
                let readings = test_latest_readings(tx)?;
                let pending = test_pending(tx)?;
                let reset_advice = fake_advice_for(&cfg, &readings, now);
                let mut providers = Vec::new();
                for name in cfg.providers.keys() {
                    let mut ps = ProviderStatus {
                        provider: name.clone(),
                        state: "unknown".to_string(),
                        reason: String::new(),
                        reading_taken_at: None,
                        quotas: Vec::new(),
                        credits: Vec::new(),
                        available_credits: 0,
                    };
                    if let Some(r) = readings.get(name) {
                        ps.reading_taken_at = Some(r.taken_at);
                        ps.available_credits = r.available_credits;
                        ps.credits = r.credits.clone();
                        ps.state = match r.status {
                            ReadingStatus::Ok => "fresh".to_string(),
                            ReadingStatus::Unavailable => "unavailable".to_string(),
                            ReadingStatus::Failed => "unknown".to_string(),
                        };
                        let target = 100.0
                            - cfg
                                .providers
                                .get(name)
                                .and_then(|p| p.reserve)
                                .unwrap_or(0.0);
                        let mut by_quota: BTreeMap<String, Vec<&Window>> = BTreeMap::new();
                        for w in &r.windows {
                            by_quota.entry(w.quota.clone()).or_default().push(w);
                        }
                        for (qname, wins) in by_quota {
                            let pend: f64 = pending
                                .iter()
                                .filter(|p| p.provider == *name && p.quota == qname)
                                .map(|p| p.pct)
                                .sum();
                            let mut accounts = Vec::new();
                            let mut best_ahead = f64::INFINITY;
                            let mut depleted = false;
                            for w in wins {
                                let line = fake_line_pct(w, now, target);
                                let ahead = w.used_pct - line;
                                if ahead < best_ahead {
                                    best_ahead = ahead;
                                }
                                if w.used_pct >= target {
                                    depleted = true;
                                }
                                accounts.push(AccountStatus {
                                    account: w.account.clone(),
                                    used_pct: w.used_pct,
                                    line_pct: line,
                                    ahead,
                                    resets_at: w.resets_at,
                                    stale: false,
                                    inactive: false,
                                });
                            }
                            ps.quotas.push(QuotaStatus {
                                quota: qname,
                                target_pct: target,
                                ahead: Some(best_ahead + pend),
                                pending_pct: pend,
                                depleted,
                                free_at: None,
                                accounts,
                            });
                        }
                    }
                    providers.push(ps);
                }
                Ok(StatusResult {
                    now,
                    providers,
                    reset_advice,
                })
            })
        }

        async fn handle_advise<C: std::future::Future<Output = ()>>(
            &self,
            input: AdviseInput,
            cancelled: C,
        ) -> Result<AdvisorResult, ServerError> {
            hub::validate_wait(input.wait_seconds)?;
            let cfg = self.config.lock().unwrap().clone();
            let h = self.hub();
            let env_adv = self.env_advisor.lock().unwrap().clone();
            let env_tok = self.env_token.lock().unwrap().clone();
            let ws = self.workspace_dir.lock().unwrap().clone();
            let ws_id = self.workspace_identity.lock().unwrap().clone();
            let prepared = prepare_with(
                &h,
                &cfg,
                input.request,
                self.codex_advisor_available.as_ref(),
                &FakeConfigOps,
                env_adv.as_deref(),
                env_tok.as_deref(),
                &ws,
                &ws_id,
            )
            .await?;

            let Some(start_advisor) = self.start_advisor.as_ref() else {
                return Err(ServerError::Message(
                    "advisor worker launcher is unavailable".to_string(),
                ));
            };

            let mut receipt = AdvisorResult::default();
            let step = prepared.step.clone();
            let cell = prepared.cell.clone();
            self.assign(&cfg, &[step], &[cell], |tx, _, now, out, _| {
                receipt = prepared.enqueue(tx, now, &out.assignments[0])?;
                Ok(())
            })
            .await
            .map_err(|e| ServerError::Message(format!("request advisor: {e}")))?;

            let jobs = self.jobs();
            jobs.launch(&receipt.job_id, |id| start_advisor(id))?;

            let job_id = receipt.job_id.clone();
            let result = hub::poll(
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

        async fn handle_advice<C: std::future::Future<Output = ()>>(
            &self,
            input: AdviceInput,
            cancelled: C,
        ) -> Result<AdvisorResult, ServerError> {
            let jobs = self.jobs();
            let job_id = input.job_id;
            hub::poll(
                input.wait_seconds,
                || Ok(jobs.lookup(&job_id)?),
                AdvisorResult::is_terminal,
                cancelled,
            )
            .await
        }

        async fn assign<F>(
            &self,
            cfg: &Config,
            steps: &[Step],
            cells: &[Cell],
            record: F,
        ) -> Result<(), ServerError>
        where
            F: FnOnce(
                &Tx<'_>,
                &BTreeMap<String, Reading>,
                Timestamp,
                Output,
                String,
            ) -> Result<(), ServerError>,
        {
            let (prefer, chosen_by) = self.choose(cfg, cells, steps, (self.now)()).await;
            self.db.write_tx(|tx| {
                let now = (self.now)();
                let readings = test_latest_readings(tx)?;
                let pending = test_pending(tx)?;
                let mut cursors = HashMap::new();
                for c in cells {
                    if let Some(m) = test_cursor(tx, &c.key)? {
                        cursors.insert(c.key.clone(), m);
                    }
                }
                let out = fake_plan_cells(
                    cfg, now, &readings, &pending, &cursors, &prefer, steps, cells,
                );
                for p in &out.new_pending {
                    test_add_pending(
                        tx,
                        &Pending {
                            provider: p.use_est.provider.clone(),
                            quota: p.use_est.quota.clone(),
                            pct: p.use_est.pct,
                            created_at: now,
                            model: p.model.clone(),
                            cell: p.cell.clone(),
                        },
                    )?;
                }
                for (cell, model) in &out.cursors {
                    test_set_cursor(tx, cell, model)?;
                }
                record(tx, &readings, now, out, chosen_by)
            })
        }

        async fn choose(
            &self,
            cfg: &Config,
            cells: &[Cell],
            steps: &[Step],
            now: Timestamp,
        ) -> (Vec<Choice>, String) {
            let Some(build_chooser) = self.chooser.as_ref() else {
                return (Vec::new(), "rules: no chooser".to_string());
            };
            let Some(chooser) = build_chooser(cfg) else {
                return (Vec::new(), "rules: chooser disabled in config".to_string());
            };
            let dry = match self.db.view(|tx| {
                let readings = test_latest_readings(tx)?;
                let pending = test_pending(tx)?;
                let mut cursors = HashMap::new();
                for c in cells {
                    if let Some(m) = test_cursor(tx, &c.key)? {
                        cursors.insert(c.key.clone(), m);
                    }
                }
                Ok::<Output, ServerError>(fake_plan_cells(
                    cfg,
                    now,
                    &readings,
                    &pending,
                    &cursors,
                    &[],
                    steps,
                    cells,
                ))
            }) {
                Ok(out) => out,
                Err(err) => return (Vec::new(), format!("rules: {err}")),
            };
            let mut ask = Vec::new();
            for (i, s) in steps.iter().enumerate() {
                if let Some(opts) = dry.options.get(i)
                    && opts.len() > 1
                {
                    ask.push(ChooserStep {
                        step: i + 1,
                        kind: s.kind.clone(),
                        difficulty: s.difficulty.clone(),
                        rule_pick: dry.assignments[i].model.clone(),
                        options: opts.clone(),
                    });
                }
            }
            if ask.is_empty() {
                return (
                    Vec::new(),
                    "rules: no step had more than one model under pace".to_string(),
                );
            }
            match chooser.choose(&ask).await {
                Err(err) => (
                    Vec::new(),
                    format!("rules: chooser {} failed ({err})", chooser.name()),
                ),
                Ok(mut picks) => {
                    let mut prefer = vec![Choice::default(); steps.len()];
                    for (i, slot) in prefer.iter_mut().enumerate() {
                        if let Some(mut p) = picks.remove(&(i + 1)) {
                            p.by = chooser.name().to_string();
                            *slot = p;
                        }
                    }
                    (prefer, chooser.name().to_string())
                }
            }
        }
    }

    // Minimal test-local SQLite helpers mirroring Store's pending/cursors/readings tables.
    pub(crate) fn test_latest_readings(
        tx: &Tx<'_>,
    ) -> Result<BTreeMap<String, Reading>, StoreError> {
        let mut stmt = tx.conn().prepare(
            "SELECT r.id, r.provider, r.taken_at, r.status, r.err, r.available_credits \
             FROM readings r \
             WHERE r.id = (SELECT MAX(r2.id) FROM readings r2 WHERE r2.provider = r.provider)",
        )?;
        let rows = stmt.query_map([], |row| {
            let status_str: String = row.get(3)?;
            let taken_ms: i64 = row.get(2)?;
            Ok((
                row.get::<_, i64>(0)?,
                Reading {
                    provider: row.get(1)?,
                    taken_at: Timestamp::from_millisecond(taken_ms).unwrap(),
                    status: status_str.parse().unwrap_or(ReadingStatus::Failed),
                    err: row.get(4)?,
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits: row.get(5)?,
                    newer_err: String::new(),
                },
            ))
        })?;
        let mut out = BTreeMap::new();
        for item in rows {
            let (rid, mut r) = item?;
            let mut wstmt = tx.conn().prepare(
                "SELECT quota, account, used_pct, resets_at, length_ms, read_at, ok, active \
                 FROM windows WHERE reading_id = ?1",
            )?;
            let wrows = wstmt.query_map(params![rid], |row| {
                Ok(Window {
                    quota: row.get(0)?,
                    account: row.get(1)?,
                    used_pct: row.get(2)?,
                    resets_at: Timestamp::from_millisecond(row.get::<_, i64>(3)?).unwrap(),
                    length: SignedDuration::from_millis(row.get::<_, i64>(4)?),
                    read_at: Timestamp::from_millisecond(row.get::<_, i64>(5)?).unwrap(),
                    ok: row.get::<_, i32>(6)? != 0,
                    active: row.get::<_, i32>(7)? != 0,
                })
            })?;
            for w in wrows {
                r.windows.push(w?);
            }
            let mut cstmt = tx.conn().prepare(
                "SELECT credit_id, status, expires_at FROM credits WHERE reading_id = ?1",
            )?;
            let crows = cstmt.query_map(params![rid], |row| {
                Ok(Credit {
                    id: row.get(0)?,
                    status: row.get(1)?,
                    expires_at: Timestamp::from_millisecond(row.get::<_, i64>(2)?).unwrap(),
                })
            })?;
            for c in crows {
                r.credits.push(c?);
            }
            out.insert(r.provider.clone(), r);
        }
        Ok(out)
    }

    pub(crate) fn test_pending(tx: &Tx<'_>) -> Result<Vec<Pending>, StoreError> {
        let mut stmt = tx.conn().prepare(
            "SELECT provider, quota, pct, created_at, model, cell FROM pending ORDER BY id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Pending {
                provider: row.get(0)?,
                quota: row.get(1)?,
                pct: row.get(2)?,
                created_at: Timestamp::from_millisecond(row.get::<_, i64>(3)?).unwrap(),
                model: row.get(4)?,
                cell: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub(crate) fn test_add_pending(tx: &Tx<'_>, p: &Pending) -> Result<(), StoreError> {
        tx.conn().execute(
            "INSERT INTO pending(provider, quota, pct, created_at, model, cell) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                p.provider,
                p.quota,
                p.pct,
                p.created_at.as_millisecond(),
                p.model,
                p.cell
            ],
        )?;
        Ok(())
    }

    pub(crate) fn test_cursor(tx: &Tx<'_>, cell: &str) -> Result<Option<String>, StoreError> {
        Ok(tx
            .conn()
            .query_row(
                "SELECT model FROM cursors WHERE cell = ?1",
                params![cell],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn test_set_cursor(tx: &Tx<'_>, cell: &str, model: &str) -> Result<(), StoreError> {
        tx.conn().execute(
            "INSERT INTO cursors(cell, model) VALUES (?1, ?2) \
             ON CONFLICT(cell) DO UPDATE SET model = excluded.model",
            params![cell, model],
        )?;
        Ok(())
    }

    pub(crate) fn fake_kind_names(cfg: &Config) -> Vec<String> {
        let mut set: std::collections::BTreeSet<String> = cfg.kinds.keys().cloned().collect();
        set.extend(cfg.cells.keys().cloned());
        set.into_iter().collect()
    }

    fn fake_cells(cfg: &Config, steps: &[Step]) -> Result<Vec<Cell>, ServerError> {
        let mut out = Vec::with_capacity(steps.len());
        for (i, s) in steps.iter().enumerate() {
            if !DIFFICULTIES.contains(&s.difficulty.as_str()) {
                return Err(ServerError::Message(format!(
                    "step {}: unknown difficulty {:?}",
                    i + 1,
                    s.difficulty
                )));
            }
            if let Some(by_diff) = cfg.cells.get(&s.kind) {
                if let Some(entries) = by_diff.get(&s.difficulty) {
                    out.push(Cell {
                        key: format!("{}/{}", s.kind, s.difficulty),
                        entries: entries.clone(),
                    });
                    continue;
                }
                if let Some(entries) = by_diff.get(DEFAULT_DIFFICULTY) {
                    out.push(Cell {
                        key: format!("{}/{}", s.kind, DEFAULT_DIFFICULTY),
                        entries: entries.clone(),
                    });
                    continue;
                }
            }
            if let Some(min_tier) = cfg.kinds.get(&s.kind) {
                let effective_tier = if s.difficulty == "ultrahard" {
                    ULTRAHARD_TIER
                } else {
                    min_tier.as_str()
                };
                let min_idx = TIERS.iter().position(|&t| t == effective_tier).unwrap_or(0);
                let weights = [50, 30, 10];
                let diff_effort = match s.difficulty.as_str() {
                    "low" => "medium",
                    "medium" => "high",
                    _ => "xhigh",
                };
                let mut entries = Vec::new();
                for (name, m) in &cfg.models {
                    if m.premium {
                        continue;
                    }
                    let idx = TIERS.iter().position(|&t| t == m.tier).unwrap_or(0);
                    if idx >= min_idx {
                        let effort = if m.effort.is_empty() {
                            diff_effort.to_string()
                        } else {
                            m.effort.clone()
                        };
                        entries.push(Entry {
                            model: name.clone(),
                            weight: weights[idx - min_idx],
                            effort,
                        });
                    }
                }
                out.push(Cell {
                    key: format!("{}/{}", s.kind, s.difficulty),
                    entries,
                });
                continue;
            }
            let valid = fake_kind_names(cfg).join(", ");
            return Err(ServerError::Message(format!(
                "step {}: unknown kind {:?} (valid: {valid})",
                i + 1,
                s.kind
            )));
        }
        Ok(out)
    }

    fn fake_line_pct(w: &Window, now: Timestamp, target: f64) -> f64 {
        let len_ms = w.length.as_millis() as f64;
        if len_ms <= 0.0 {
            return target;
        }
        let rem_ms = (w.resets_at.as_millisecond() - now.as_millisecond()) as f64;
        let elapsed = (len_ms - rem_ms).clamp(0.0, len_ms);
        target * (elapsed / len_ms)
    }

    #[allow(clippy::too_many_arguments)]
    fn fake_plan_cells(
        cfg: &Config,
        now: Timestamp,
        readings: &BTreeMap<String, Reading>,
        pending: &[Pending],
        cursors: &HashMap<String, String>,
        prefer: &[Choice],
        steps: &[Step],
        cells: &[Cell],
    ) -> Output {
        let mut cur_cursors = cursors.clone();
        let mut new_pending = Vec::new();
        let mut assignments = Vec::new();
        let mut options_all = Vec::new();

        for (idx, (step, cell)) in steps.iter().zip(cells.iter()).enumerate() {
            let mut entries = cell.entries.clone();
            entries.sort_by(|a, b| b.weight.cmp(&a.weight).then_with(|| a.model.cmp(&b.model)));

            let mut available_entries = Vec::new();
            for e in &entries {
                let m = &cfg.models[&e.model];
                let enabled = cfg
                    .providers
                    .get(&m.provider)
                    .and_then(|p| p.enabled)
                    .unwrap_or(false);
                if !enabled {
                    continue;
                }
                if let Some(r) = readings.get(&m.provider)
                    && r.status == ReadingStatus::Unavailable
                {
                    continue;
                }
                available_entries.push(e.clone());
            }

            if available_entries.is_empty() {
                assignments.push(Assignment {
                    kind: step.kind.clone(),
                    difficulty: step.difficulty.clone(),
                    cell: cell.key.clone(),
                    model: String::new(),
                    cli_model_id: String::new(),
                    effort: String::new(),
                    wrapper: String::new(),
                    provider: String::new(),
                    reason: "unavailable".to_string(),
                    warning: String::new(),
                    fallback: false,
                    unavailable: true,
                });
                options_all.push(Vec::new());
                continue;
            }

            let ahead_for = |model_name: &str| -> f64 {
                let m = &cfg.models[model_name];
                let Some(r) = readings.get(&m.provider) else {
                    return 0.0;
                };
                if r.status != ReadingStatus::Ok {
                    return 0.0;
                }
                let target = 100.0
                    - cfg
                        .providers
                        .get(&m.provider)
                        .and_then(|p| p.reserve)
                        .unwrap_or(0.0);
                let mut worst = f64::NEG_INFINITY;
                for q in &m.quotas {
                    let pend: f64 = pending
                        .iter()
                        .filter(|p| p.provider == m.provider && p.quota == *q)
                        .map(|p| p.pct)
                        .sum::<f64>()
                        + new_pending
                            .iter()
                            .filter(|p: &&Planned| {
                                p.use_est.provider == m.provider && p.use_est.quota == *q
                            })
                            .map(|p| p.use_est.pct)
                            .sum::<f64>();
                    let w_ahead = r
                        .windows
                        .iter()
                        .filter(|w| w.quota == *q && w.ok)
                        .map(|w| w.used_pct - fake_line_pct(w, now, target))
                        .fold(f64::INFINITY, f64::min);
                    let total = if w_ahead.is_finite() {
                        w_ahead + pend
                    } else {
                        0.0
                    };
                    if total > worst {
                        worst = total;
                    }
                }
                if worst.is_finite() { worst } else { 0.0 }
            };

            let mut under_pace: Vec<(Entry, f64)> = Vec::new();
            let mut best_weight: Option<i32> = None;
            for e in &available_entries {
                let ah = ahead_for(&e.model);
                if ah <= cfg.pace_slack {
                    match best_weight {
                        None => {
                            best_weight = Some(e.weight);
                            under_pace.push((e.clone(), ah));
                        }
                        Some(w) if e.weight == w => under_pace.push((e.clone(), ah)),
                        _ => {}
                    }
                }
            }

            let opts: Vec<ModelOption> = under_pace
                .iter()
                .map(|(e, ah)| {
                    let m = &cfg.models[&e.model];
                    ModelOption {
                        model: e.model.clone(),
                        provider: m.provider.clone(),
                        tier: m.tier.clone(),
                        effort: e.effort.clone(),
                        band: 0,
                        ahead: *ah,
                    }
                })
                .collect();

            let pool: Vec<Entry> = if !under_pace.is_empty() {
                under_pace.into_iter().map(|(e, _)| e).collect()
            } else {
                vec![available_entries[0].clone()]
            };

            let mut chosen: Option<(Entry, String)> = None;
            if let Some(pref) = prefer.get(idx)
                && !pref.model.is_empty()
                && let Some(e) = pool.iter().find(|e| e.model == pref.model)
            {
                let reason = format!("picked by {} ({})", pref.by, pref.reason);
                chosen = Some((e.clone(), reason));
            }
            let (pick, reason) = chosen.unwrap_or_else(|| {
                let last = cur_cursors.get(&cell.key).map(String::as_str);
                let next_idx = match last.and_then(|l| pool.iter().position(|e| e.model == l)) {
                    Some(pos) => (pos + 1) % pool.len(),
                    None => 0,
                };
                (pool[next_idx].clone(), "rules".to_string())
            });

            cur_cursors.insert(cell.key.clone(), pick.model.clone());
            let m = &cfg.models[&pick.model];
            let est = *cfg.pending_estimates.get(&step.difficulty).unwrap_or(&0.5);
            for q in &m.quotas {
                new_pending.push(Planned {
                    use_est: Use {
                        provider: m.provider.clone(),
                        quota: q.clone(),
                        pct: est,
                        created_at: Some(now),
                    },
                    model: pick.model.clone(),
                    cell: cell.key.clone(),
                });
            }

            assignments.push(Assignment {
                kind: step.kind.clone(),
                difficulty: step.difficulty.clone(),
                cell: cell.key.clone(),
                model: pick.model.clone(),
                cli_model_id: m.cli_model_id.clone(),
                effort: pick.effort.clone(),
                wrapper: m.wrapper.clone(),
                provider: m.provider.clone(),
                reason,
                warning: String::new(),
                fallback: false,
                unavailable: false,
            });
            options_all.push(opts);
        }

        Output {
            assignments,
            cursors: cur_cursors,
            new_pending,
            stale: Vec::new(),
            options: options_all,
        }
    }

    fn fake_advice_for(
        cfg: &Config,
        readings: &BTreeMap<String, Reading>,
        now: Timestamp,
    ) -> Vec<Advice> {
        let mut out = Vec::new();
        for (name, r) in readings {
            let enabled = cfg
                .providers
                .get(name)
                .and_then(|p| p.enabled)
                .unwrap_or(false);
            if !enabled || !r.newer_err.is_empty() {
                continue;
            }
            if r.status != ReadingStatus::Ok {
                continue;
            }
            let Some(w) = r.windows.iter().find(|w| w.quota == "weekly" && w.ok) else {
                continue;
            };
            let hours_to_reset =
                (w.resets_at.as_millisecond() - now.as_millisecond()) as f64 / 3_600_000.0;
            if w.used_pct >= cfg.reset_advice.usage_threshold
                && hours_to_reset > cfg.reset_advice.min_hours_to_reset
            {
                let mut avail: Vec<&Credit> = r
                    .credits
                    .iter()
                    .filter(|c| c.status == CREDIT_AVAILABLE && c.expires_at > now)
                    .collect();
                avail.sort_by_key(|c| c.expires_at);
                if let Some(c) = avail.first() {
                    out.push(Advice {
                        provider: name.clone(),
                        kind: AdviceKind::Redeem,
                        credit_id: c.id.clone(),
                        credit_expires_at: Some(c.expires_at),
                        used_pct: w.used_pct,
                        resets_at: w.resets_at,
                        command: format!("paceyard redeem {name} --credit {}", c.id),
                        message: format!("Redeem credit {}", c.id),
                        key: format!("{name}:{}:redeem", c.id),
                    });
                }
            }
        }
        out
    }

    pub(crate) fn dec7_now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
    }

    pub(crate) fn dec7_readings() -> Vec<Reading> {
        let now = dec7_now();
        let week = SignedDuration::from_hours(7 * 24);
        vec![
            Reading {
                provider: "codex".to_string(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err: String::new(),
                available_credits: 2,
                windows: vec![Window {
                    quota: "weekly".to_string(),
                    account: String::new(),
                    used_pct: 100.0,
                    resets_at: Timestamp::from_millisecond(now.as_millisecond() + 62 * 3_600_000)
                        .unwrap(),
                    length: week,
                    read_at: now,
                    ok: true,
                    active: true,
                }],
                credits: vec![
                    Credit {
                        id: "credit-dec26".to_string(),
                        status: "available".to_string(),
                        expires_at: "2026-12-26T07:24:00Z".parse().unwrap(),
                    },
                    Credit {
                        id: "credit-dec12".to_string(),
                        status: "available".to_string(),
                        expires_at: "2026-12-12T23:51:00Z".parse().unwrap(),
                    },
                ],
                newer_err: String::new(),
            },
            Reading {
                provider: "claude".to_string(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err: String::new(),
                available_credits: 0,
                windows: vec![
                    Window {
                        quota: "weekly".to_string(),
                        account: "2".to_string(),
                        used_pct: 0.0,
                        resets_at: Timestamp::from_millisecond(
                            now.as_millisecond() + 136 * 3_600_000,
                        )
                        .unwrap(),
                        length: week,
                        read_at: now,
                        ok: true,
                        active: true,
                    },
                    Window {
                        quota: "fable".to_string(),
                        account: "2".to_string(),
                        used_pct: 0.0,
                        resets_at: Timestamp::from_millisecond(
                            now.as_millisecond() + 136 * 3_600_000,
                        )
                        .unwrap(),
                        length: week,
                        read_at: now,
                        ok: true,
                        active: true,
                    },
                ],
                credits: Vec::new(),
                newer_err: String::new(),
            },
            Reading {
                provider: "antigravity".to_string(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err: String::new(),
                available_credits: 0,
                windows: vec![
                    Window {
                        quota: "gemini".to_string(),
                        account: String::new(),
                        used_pct: 1.0,
                        resets_at: Timestamp::from_millisecond(
                            now.as_millisecond() + 7 * 24 * 3_600_000,
                        )
                        .unwrap(),
                        length: week,
                        read_at: now,
                        ok: true,
                        active: true,
                    },
                    Window {
                        quota: "claude-gpt".to_string(),
                        account: String::new(),
                        used_pct: 0.0,
                        resets_at: Timestamp::from_millisecond(
                            now.as_millisecond() + 7 * 24 * 3_600_000,
                        )
                        .unwrap(),
                        length: week,
                        read_at: now,
                        ok: true,
                        active: true,
                    },
                ],
                credits: Vec::new(),
                newer_err: String::new(),
            },
        ]
    }

    pub(crate) fn shipped_config() -> Config {
        fake_load_default_config()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::advice::AdviceKind;
    use crate::advisor::Request;
    use crate::chooser::{ChooserError, ChooserStep};
    use crate::config::{DEFAULT_DIFFICULTY, Entry};
    use crate::hub::test_support::TestDb;
    use crate::hub::{COORDINATOR, Participant, directory_identity};
    use crate::pace::{Choice, Step};
    use crate::provider::{Reading, ReadingStatus, Window};
    use jiff::SignedDuration;
    use rmcp::model::{CallToolRequestParams, CallToolResult};
    use rmcp::service::{RoleClient, RunningService};
    use rusqlite::params;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    async fn connect(server: PaceyardServer) -> RunningService<RoleClient, ()> {
        let (client_io, server_io) = tokio::io::duplex(65536);
        tokio::spawn(async move {
            if let Ok(running) = server.serve(server_io).await {
                let _ = running.waiting().await;
            }
        });
        ().serve(client_io).await.expect("connect mcp client")
    }

    async fn call_raw(
        client: &RunningService<RoleClient, ()>,
        name: &str,
        args: Value,
    ) -> CallToolResult {
        let obj = args.as_object().cloned();
        let params =
            CallToolRequestParams::new(name.to_string()).with_arguments(obj.unwrap_or_default());
        client
            .call_tool(params)
            .await
            .expect("mcp call_tool protocol ok")
    }

    async fn call_ok<T: DeserializeOwned>(
        client: &RunningService<RoleClient, ()>,
        name: &str,
        args: Value,
    ) -> T {
        let res = call_raw(client, name, args).await;
        assert!(
            res.is_error != Some(true),
            "{name} returned tool error: {:?}",
            res.content
        );
        let structured = res.structured_content.expect("structured_content present");
        serde_json::from_value(structured).expect("decode structured result")
    }

    async fn require_tool_error(
        client: &RunningService<RoleClient, ()>,
        name: &str,
        args: Value,
        want: &str,
    ) {
        let res = call_raw(client, name, args).await;
        assert_eq!(
            res.is_error,
            Some(true),
            "{name} expected error, got {res:?}"
        );
        let text = res
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(
            text.contains(want),
            "{name} error = {text:?}, want substring {want:?}"
        );
    }

    type PickFn = Arc<dyn Fn(&[ChooserStep]) -> HashMap<usize, Choice> + Send + Sync>;

    struct FakeChooser {
        pick: PickFn,
        err: Option<String>,
        asked: Arc<Mutex<Vec<ChooserStep>>>,
    }

    impl Chooser for FakeChooser {
        fn name(&self) -> &str {
            "fake-ai"
        }

        fn choose<'a>(
            &'a self,
            steps: &'a [ChooserStep],
        ) -> BoxFuture<'a, Result<HashMap<usize, Choice>, ChooserError>> {
            let steps_vec = steps.to_vec();
            Box::pin(async move {
                *self.asked.lock().unwrap() = steps_vec.clone();
                if let Some(err) = &self.err {
                    return Err(ChooserError::Failed(err.clone()));
                }
                Ok((self.pick)(&steps_vec))
            })
        }
    }

    fn dec7_env(cfg: Config, readings: Vec<Reading>) -> Arc<TestServerEnv> {
        let db = TestDb::open_memory();
        let now_plus_1m =
            Timestamp::from_millisecond(dec7_now().as_millisecond() + 60_000).unwrap();
        let env = TestServerEnv::new(db, cfg, now_plus_1m);
        for r in &readings {
            env.save_reading(r);
        }
        env
    }

    // --- Per-process ToolMode & tool description safety tests ---

    #[tokio::test]
    async fn per_process_tool_sets_and_safety_descriptions() {
        let env = dec7_env(shipped_config(), dec7_readings());

        // 1. Full mode: all 8 tools
        let full_client = connect(env.server(ToolMode::Full)).await;
        let full_info = full_client.peer_info().expect("server info");
        assert_eq!(
            full_info.server_info.as_ref().unwrap().name,
            crate::APP_NAME
        );
        assert!(full_info.capabilities.tools.is_some());

        let full_tools = full_client.list_all_tools().await.unwrap();
        let full_names: BTreeSet<String> = full_tools.iter().map(|t| t.name.to_string()).collect();
        let want_full: BTreeSet<String> = [
            "plan",
            "status",
            "join",
            "post",
            "inbox",
            "run_close",
            "advise",
            "advice",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(full_names, want_full);

        // Verify safety text in descriptions
        let desc_map: HashMap<String, String> = full_tools
            .iter()
            .map(|t| {
                (
                    t.name.to_string(),
                    t.description.as_deref().unwrap_or("").to_string(),
                )
            })
            .collect();
        assert!(desc_map["plan"].contains("never redeem a credit yourself"));
        assert!(desc_map["plan"].contains(MESSAGE_NOTICE));
        assert!(desc_map["plan"].contains("implementation"));
        assert!(desc_map["status"].contains("never run its command or redeem a credit yourself"));
        for hub_tool in ["join", "post", "inbox", "run_close"] {
            assert!(
                desc_map[hub_tool].contains(MESSAGE_NOTICE),
                "{hub_tool} missing MESSAGE_NOTICE"
            );
        }
        assert!(desc_map["advise"].contains("second opinion"));
        assert!(desc_map["advice"].contains("private job_id"));
        let _ = full_client.cancel().await;

        // 2. Worker mode: everything except plan; calling plan is rejected
        let worker_client = connect(env.server(ToolMode::Worker)).await;
        assert!(
            worker_client
                .peer_info()
                .unwrap()
                .capabilities
                .tools
                .is_some()
        );
        let worker_tools = worker_client.list_all_tools().await.unwrap();
        let worker_names: BTreeSet<String> =
            worker_tools.iter().map(|t| t.name.to_string()).collect();
        let mut want_worker = want_full.clone();
        want_worker.remove("plan");
        assert_eq!(worker_names, want_worker);

        let plan_err = worker_client
            .call_tool(
                CallToolRequestParams::new("plan").with_arguments(
                    json!({"steps": [{"kind": "implementation", "difficulty": "low"}]})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .expect_err("Worker mode must reject plan");
        assert!(plan_err.to_string().contains("unknown tool"));
        let _ = worker_client.cancel().await;

        // 3. Empty mode: omits tools capability, lists 0 tools, rejects all tool calls
        let empty_client = connect(PaceyardServer::empty("test")).await;
        let empty_info = empty_client.peer_info().unwrap();
        assert!(
            empty_info.capabilities.tools.is_none(),
            "Empty mode must omit tools capability"
        );
        let empty_tools = empty_client.list_all_tools().await.unwrap();
        assert!(empty_tools.is_empty());

        let status_err = empty_client
            .call_tool(CallToolRequestParams::new("status"))
            .await
            .expect_err("Empty mode must reject all calls");
        assert!(
            status_err.to_string().contains("Method not found")
                || status_err.to_string().contains("-32601")
                || status_err.to_string().contains("tools/call"),
            "unexpected empty error: {status_err}"
        );
        let _ = empty_client.cancel().await;
    }

    // --- Ported server_test.go tests ---

    #[tokio::test]
    async fn plan_assigns_every_step_and_records_pending() {
        let env = dec7_env(shipped_config(), dec7_readings());
        let cs = connect(env.server(ToolMode::Full)).await;
        let out: PlanResult = call_ok(
            &cs,
            "plan",
            json!({
                "steps": [
                    {"kind": "implementation", "difficulty": "medium"},
                    {"kind": "review", "difficulty": "medium"}
                ]
            }),
        )
        .await;
        assert_eq!(out.steps.len(), 2);
        let cfg = shipped_config();
        for (i, want_tier) in ["standard", "frontier"].iter().enumerate() {
            let a = &out.steps[i].assignment;
            let m = cfg.models.get(&a.model).expect("known model");
            assert_eq!(m.tier, *want_tier);
            assert_ne!(a.provider, "codex");
            assert_eq!(a.cli_model_id, m.cli_model_id);
            assert_eq!(a.wrapper, m.wrapper);
        }
        assert_eq!(out.chosen_by, "rules: no chooser");
        assert_eq!(out.reset_advice.len(), 1);
        assert_eq!(out.reset_advice[0].credit_id, "credit-dec12");

        let pending = env.db.view(test_pending).unwrap();
        for s in &out.steps {
            assert!(pending.iter().any(|p| p.model == s.assignment.model));
        }
    }

    #[tokio::test]
    async fn plan_unknown_kind_is_tool_error_listing_kinds() {
        let env = dec7_env(shipped_config(), dec7_readings());
        let cs = connect(env.server(ToolMode::Full)).await;
        let res = call_raw(
            &cs,
            "plan",
            json!({"steps": [{"kind": "poetry", "difficulty": "low"}]}),
        )
        .await;
        assert_eq!(res.is_error, Some(true));
        let text = res.content[0].as_text().unwrap().text.as_str();
        assert!(text.contains("review"));
        assert!(text.contains("implementation"));
    }

    #[tokio::test]
    async fn status_shows_codex_reset_advice() {
        let env = dec7_env(shipped_config(), dec7_readings());
        let cs = connect(env.server(ToolMode::Full)).await;
        let out: StatusResult = call_ok(&cs, "status", json!({})).await;
        assert_eq!(out.reset_advice.len(), 1);
        assert_eq!(out.reset_advice[0].kind, AdviceKind::Redeem);
        assert_eq!(out.reset_advice[0].credit_id, "credit-dec12");
        let codex = out
            .providers
            .iter()
            .find(|p| p.provider == "codex")
            .expect("codex provider");
        assert_eq!(codex.state, "fresh");
        assert_eq!(codex.quotas.len(), 1);
        assert!(codex.quotas[0].depleted);
        assert_eq!(codex.credits.len(), 2);
    }

    #[tokio::test]
    async fn rotation_cursor_persists_across_plan_calls() {
        let mut cfg = shipped_config();
        cfg.cells.insert(
            "pair".to_string(),
            BTreeMap::from([(
                DEFAULT_DIFFICULTY.to_string(),
                vec![
                    Entry {
                        model: "sonnet".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                    },
                    Entry {
                        model: "opus".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                    },
                ],
            )]),
        );
        let env = dec7_env(cfg, dec7_readings());
        let cs = connect(env.server(ToolMode::Full)).await;
        let first: PlanResult = call_ok(
            &cs,
            "plan",
            json!({"steps": [{"kind": "pair", "difficulty": "medium"}]}),
        )
        .await;
        let second: PlanResult = call_ok(
            &cs,
            "plan",
            json!({"steps": [{"kind": "pair", "difficulty": "medium"}]}),
        )
        .await;
        assert_ne!(
            first.steps[0].assignment.model,
            second.steps[0].assignment.model
        );
    }

    #[tokio::test]
    async fn stored_pending_counts_in_the_next_plan_call() {
        let mut cfg = shipped_config();
        let mut readings = dec7_readings();
        let now = dec7_now();
        let week = SignedDuration::from_hours(7 * 24);
        readings[0].windows[0] = Window {
            quota: "weekly".to_string(),
            account: String::new(),
            used_pct: 50.0 + cfg.pace_slack - 0.2,
            resets_at: Timestamp::from_millisecond(now.as_millisecond() + 84 * 3_600_000).unwrap(),
            length: week,
            read_at: now,
            ok: true,
            active: true,
        };
        cfg.cells.insert(
            "solfirst".to_string(),
            BTreeMap::from([(
                DEFAULT_DIFFICULTY.to_string(),
                vec![
                    Entry {
                        model: "sol".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                    },
                    Entry {
                        model: "opus".to_string(),
                        weight: 20,
                        effort: "high".to_string(),
                    },
                ],
            )]),
        );
        let env = dec7_env(cfg, readings);
        let cs = connect(env.server(ToolMode::Full)).await;
        let first: PlanResult = call_ok(
            &cs,
            "plan",
            json!({"steps": [{"kind": "solfirst", "difficulty": "medium"}]}),
        )
        .await;
        assert_eq!(first.steps[0].assignment.model, "sol");
        let second: PlanResult = call_ok(
            &cs,
            "plan",
            json!({"steps": [{"kind": "solfirst", "difficulty": "medium"}]}),
        )
        .await;
        assert_eq!(second.steps[0].assignment.model, "opus");
    }

    #[tokio::test]
    async fn chooser_picks_among_under_pace_options() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let fc = Arc::new(FakeChooser {
            pick: Arc::new(|steps| {
                let mut out = HashMap::new();
                for s in steps {
                    out.insert(
                        s.step,
                        Choice {
                            model: s.options.last().unwrap().model.clone(),
                            reason: "test".to_string(),
                            by: String::new(),
                            rejected: false,
                        },
                    );
                }
                out
            }),
            err: None,
            asked: Arc::clone(&asked),
        });
        let db = TestDb::open_memory();
        let now_plus_1m =
            Timestamp::from_millisecond(dec7_now().as_millisecond() + 60_000).unwrap();
        let fc_clone = Arc::clone(&fc);
        let env = Arc::new(TestServerEnv {
            db,
            config: Arc::new(Mutex::new(shipped_config())),
            now: Arc::new(move || now_plus_1m),
            chooser: Some(Arc::new(move |_| {
                Some(Arc::clone(&fc_clone) as Arc<dyn Chooser>)
            })),
            start_advisor: Some(Arc::new(|_| Ok(()))),
            codex_advisor_available: None,
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });
        for r in &dec7_readings() {
            env.save_reading(r);
        }

        let cs = connect(env.server(ToolMode::Full)).await;
        let out: PlanResult = call_ok(
            &cs,
            "plan",
            json!({"steps": [{"kind": "review", "difficulty": "medium"}]}),
        )
        .await;
        let asked_steps = asked.lock().unwrap().clone();
        assert_eq!(asked_steps.len(), 1);
        for o in &asked_steps[0].options {
            assert_ne!(o.provider, "codex");
            assert_eq!(o.tier, "frontier");
        }
        let want = asked_steps[0].options.last().unwrap().model.clone();
        assert_eq!(out.steps[0].assignment.model, want);
        assert!(
            out.steps[0]
                .assignment
                .reason
                .contains("picked by fake-ai (test)")
        );
        assert_eq!(out.chosen_by, "fake-ai");
    }

    #[tokio::test]
    async fn failed_chooser_leaves_the_rules_to_pick() {
        let fc = Arc::new(FakeChooser {
            pick: Arc::new(|_| HashMap::new()),
            err: Some("no answer within 45s".to_string()),
            asked: Arc::new(Mutex::new(Vec::new())),
        });
        let db = TestDb::open_memory();
        let now_plus_1m =
            Timestamp::from_millisecond(dec7_now().as_millisecond() + 60_000).unwrap();
        let env = Arc::new(TestServerEnv {
            db,
            config: Arc::new(Mutex::new(shipped_config())),
            now: Arc::new(move || now_plus_1m),
            chooser: Some(Arc::new(move |_| Some(Arc::clone(&fc) as Arc<dyn Chooser>))),
            start_advisor: Some(Arc::new(|_| Ok(()))),
            codex_advisor_available: None,
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });
        for r in &dec7_readings() {
            env.save_reading(r);
        }

        let cs = connect(env.server(ToolMode::Full)).await;
        let out: PlanResult = call_ok(
            &cs,
            "plan",
            json!({"steps": [{"kind": "review", "difficulty": "medium"}]}),
        )
        .await;
        assert_eq!(out.steps.len(), 1);
        assert!(!out.steps[0].assignment.model.is_empty());
        assert!(
            out.chosen_by
                .contains("rules: chooser fake-ai failed (chooser failed: no answer within 45s)")
                || out.chosen_by.contains("no answer within 45s"),
            "chosen_by = {}",
            out.chosen_by
        );
    }

    // --- Ported hub_test.go tests ---

    #[tokio::test]
    async fn hub_tools_across_sessions() {
        let mut cfg = shipped_config();
        let models = [
            ("sonnet", "anthropic"),
            ("sol", "openai"),
            ("neon-high", "google"),
        ];
        let mut steps = Vec::new();
        for (id, _) in models {
            cfg.cells.insert(
                id.to_string(),
                BTreeMap::from([(
                    DEFAULT_DIFFICULTY.to_string(),
                    vec![Entry {
                        model: id.to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                    }],
                )]),
            );
            steps.push(Step {
                kind: id.to_string(),
                difficulty: "medium".to_string(),
            });
        }

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paceyard.db");
        let env1 = TestServerEnv::new(TestDb::open_file(&path), cfg.clone(), dec7_now());
        let env2 = TestServerEnv::new(TestDb::open_file(&path), cfg, dec7_now());
        let first = connect(env1.server(ToolMode::Full)).await;
        let second = connect(env2.server(ToolMode::Full)).await;

        let run: PlanResult = call_ok(&first, "plan", json!({"steps": steps, "run": true})).await;
        assert!(run.run_id != 0 && !run.coordinator_token.is_empty());
        assert_eq!(run.steps.len(), models.len());

        let h = env1.hub();
        let mut agents = Vec::new();
        for (i, (id, origin)) in models.iter().enumerate() {
            let assigned = &run.steps[i];
            let client = if i == 1 { &second } else { &first };
            let a: JoinResult = call_ok(client, "join", json!({"token": assigned.token})).await;
            assert_eq!(a.run_id, run.run_id);
            assert_eq!(a.step, (i + 1).to_string());
            assert_ne!(a.agent, 0);

            let stored = h.resolve(&assigned.token).unwrap();
            assert_eq!(assigned.assignment.model, *id);
            assert_eq!(stored.id(), a.agent);
            assert_eq!(stored.model(), *id);
            assert_eq!(stored.origin(), *origin);
            agents.push(a);
        }

        let sent: PostResult = call_ok(
            &first,
            "post",
            json!({
                "token": run.steps[0].token,
                "to": agents[1].step,
                "topic": "review",
                "body": "Ready for review."
            }),
        )
        .await;
        let received: InboxResult =
            call_ok(&second, "inbox", json!({"token": run.steps[1].token})).await;
        assert_ne!(sent.message_id, 0);
        assert_eq!(received.next_after_id, sent.message_id);
        assert_eq!(received.messages.len(), 1);
        let m = &received.messages[0];
        assert_eq!(m.id, sent.message_id);
        assert_eq!(m.run_id, run.run_id);
        assert_eq!(m.from_agent, agents[0].agent);
        assert_eq!(m.from_step, agents[0].step);
        assert_eq!(m.to_agent, Some(agents[1].agent));
        assert_eq!(m.topic, "review");
        assert_eq!(m.body, "Ready for review.");

        let reply: PostResult = call_ok(
            &second,
            "post",
            json!({
                "token": run.steps[1].token,
                "to": agents[0].step,
                "topic": "review",
                "body": "Reviewed.",
                "reply_to": sent.message_id
            }),
        )
        .await;
        let back: InboxResult =
            call_ok(&first, "inbox", json!({"token": run.steps[0].token})).await;
        assert_eq!(back.messages.len(), 1);
        assert_eq!(back.messages[0].id, reply.message_id);
        assert_eq!(back.messages[0].reply_to, Some(sent.message_id));

        let other: InboxResult =
            call_ok(&first, "inbox", json!({"token": run.steps[2].token})).await;
        assert!(other.messages.is_empty());
        assert_eq!(other.next_after_id, 0);

        require_tool_error(
            &second,
            "run_close",
            json!({"coordinator_token": run.steps[1].token}),
            "coordinator token required",
        )
        .await;
        let closed: RunCloseResult = call_ok(
            &first,
            "run_close",
            json!({"coordinator_token": run.coordinator_token}),
        )
        .await;
        let want = BTreeMap::from([
            (COORDINATOR.to_string(), 0),
            ("1".to_string(), 1),
            ("2".to_string(), 1),
            ("3".to_string(), 0),
        ]);
        assert_eq!(closed.unread, want);

        require_tool_error(
            &second,
            "post",
            json!({
                "token": run.steps[1].token,
                "to": "1",
                "topic": "late",
                "body": "Too late."
            }),
            "run is closed",
        )
        .await;
    }

    #[tokio::test]
    async fn inbox_long_poll_returns_new_message_and_times_out_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paceyard.db");
        let env1 = TestServerEnv::new(TestDb::open_file(&path), shipped_config(), dec7_now());
        let env2 = TestServerEnv::new(TestDb::open_file(&path), shipped_config(), dec7_now());
        let sender = connect(env1.server(ToolMode::Full)).await;
        let receiver = Arc::new(connect(env2.server(ToolMode::Full)).await);

        let run: PlanResult = call_ok(
            &sender,
            "plan",
            json!({"run": true, "steps": [{"kind": "implementation", "difficulty": "medium"}]}),
        )
        .await;
        let token = run.steps[0].token.clone();

        let rec_clone = Arc::clone(&receiver);
        let tok_clone = token.clone();
        let handle = tokio::spawn(async move {
            call_ok::<InboxResult>(
                &rec_clone,
                "inbox",
                json!({"token": tok_clone, "wait_seconds": 2.0}),
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!handle.is_finished(), "inbox returned before post");

        let sent: PostResult = call_ok(
            &sender,
            "post",
            json!({
                "token": run.coordinator_token,
                "to": "1",
                "topic": "status",
                "body": "An update during the wait."
            }),
        )
        .await;

        let inbox = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("inbox woke up")
            .unwrap();
        assert_eq!(inbox.messages.len(), 1);
        assert_eq!(inbox.messages[0].id, sent.message_id);
        assert_eq!(inbox.next_after_id, sent.message_id);

        let wait = Duration::from_millis(125);
        let start = Instant::now();
        let empty: InboxResult = call_ok(
            &receiver,
            "inbox",
            json!({
                "token": token,
                "after_id": sent.message_id,
                "wait_seconds": wait.as_secs_f64()
            }),
        )
        .await;
        assert!(empty.messages.is_empty());
        assert_eq!(empty.next_after_id, sent.message_id);
        assert!(start.elapsed() >= wait);
    }

    #[tokio::test]
    async fn inbox_long_poll_respects_cancellation() {
        let db = TestDb::open_memory();
        let h = Hub::new_test(db, Arc::new(dec7_now));
        let run = h.create_run(&Participant::default(), &[]).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = tx.send(());
        });
        let err = hub::handle_inbox(
            &h,
            InboxInput {
                token: run.coordinator_token,
                after_id: 0,
                wait_seconds: 2.0,
            },
            async move {
                let _ = rx.await;
            },
        )
        .await
        .expect_err("cancelled poll should error");
        assert!(err.to_string().contains("cancelled"));
    }

    #[tokio::test]
    async fn hub_tools_reject_bad_tokens_and_invalid_waits() {
        let env = dec7_env(shipped_config(), dec7_readings());
        let cs = connect(env.server(ToolMode::Full)).await;
        let bad = "invalid-test-token";

        require_tool_error(&cs, "join", json!({"token": bad}), "invalid agent token").await;
        require_tool_error(
            &cs,
            "post",
            json!({"token": bad, "to": "1", "topic": "test", "body": "body"}),
            "invalid agent token",
        )
        .await;
        require_tool_error(
            &cs,
            "inbox",
            json!({"token": bad, "wait_seconds": 0.125}),
            "invalid agent token",
        )
        .await;
        require_tool_error(
            &cs,
            "run_close",
            json!({"coordinator_token": bad}),
            "invalid agent token",
        )
        .await;
        require_tool_error(
            &cs,
            "inbox",
            json!({"token": bad, "wait_seconds": -1.0}),
            "wait_seconds must be between 0 and 50",
        )
        .await;
        require_tool_error(
            &cs,
            "inbox",
            json!({"token": bad, "wait_seconds": 51.0}),
            "wait_seconds must be between 0 and 50",
        )
        .await;
    }

    #[tokio::test]
    async fn plan_without_run_omits_credentials_and_creates_no_run() {
        let env = dec7_env(shipped_config(), dec7_readings());
        let cs = connect(env.server(ToolMode::Full)).await;

        for args in [
            json!({"steps": [{"kind": "implementation", "difficulty": "medium"}]}),
            json!({"steps": [{"kind": "implementation", "difficulty": "medium"}], "run": false}),
        ] {
            let out: serde_json::Map<String, Value> = call_ok(&cs, "plan", args).await;
            for key in ["steps", "chosen_by", "stale_providers", "reset_advice"] {
                assert!(out.contains_key(key), "missing {key}");
            }
            assert_eq!(out.len(), 4, "unexpected keys: {out:?}");
            let step = out["steps"][0].as_object().unwrap();
            assert!(!step.contains_key("token"));
        }

        let count: i64 = env
            .db
            .view(|tx| {
                tx.conn()
                    .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
                    .map_err(StoreError::from)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn plan_run_rolls_back_pacing_when_mailbox_creation_fails() {
        let env = dec7_env(shipped_config(), dec7_readings());
        env.db
            .write_tx::<_, _, StoreError>(|tx| {
                tx.conn().execute_batch(
                    "CREATE TRIGGER reject_test_worker BEFORE INSERT ON agents WHEN NEW.step = '1' \
                     BEGIN SELECT RAISE(ABORT, 'test mailbox failure'); END;",
                )?;
                Ok(())
            })
            .unwrap();

        let cs = connect(env.server(ToolMode::Full)).await;
        require_tool_error(
            &cs,
            "plan",
            json!({"steps": [{"kind": "implementation", "difficulty": "medium"}], "run": true}),
            "add step 1: ",
        )
        .await;

        let (run_count, pending, cursor): (i64, Vec<crate::store::Pending>, Option<String>) = env
            .db
            .view(|tx| {
                let rc: i64 = tx
                    .conn()
                    .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))?;
                let pend = test_pending(tx)?;
                let cur = test_cursor(tx, "implementation/medium")?;
                Ok::<_, StoreError>((rc, pend, cur))
            })
            .unwrap();
        assert_eq!(run_count, 0);
        assert!(pending.is_empty());
        assert!(cursor.is_none());
    }

    // --- Ported advisor_test.go tests ---

    fn advisor_req() -> AdviseInput {
        AdviseInput {
            request: Request {
                token: String::new(),
                caller_model: "astra".to_string(),
                question: "Which option?".to_string(),
                rationale: "Review the tradeoff.".to_string(),
                paths: vec![],
                cwd: String::new(),
                difficulty: "medium".to_string(),
            },
            wait_seconds: 0.0,
        }
    }

    #[tokio::test]
    async fn advisor_chooser_and_snapshot_across_sessions() {
        let db = TestDb::open_memory();
        let db_for_chooser = Arc::clone(&db);
        let launched = Arc::new(Mutex::new(String::new()));
        let launched_clone = Arc::clone(&launched);

        let fc = Arc::new(FakeChooser {
            pick: Arc::new(move |steps| {
                assert_eq!(steps.len(), 1);
                assert_eq!(steps[0].kind, "advise");
                assert_eq!(steps[0].difficulty, "medium");
                for opt in &steps[0].options {
                    assert_ne!(opt.provider, "codex");
                    assert_eq!(opt.tier, "frontier");
                }
                // Competing writer commits while chooser is active
                db_for_chooser
                    .write_tx::<_, _, StoreError>(|tx| test_set_cursor(tx, "test", "other"))
                    .unwrap();
                HashMap::from([(
                    1,
                    Choice {
                        model: "opus".to_string(),
                        reason: "fake chooser".to_string(),
                        by: String::new(),
                        rejected: false,
                    },
                )])
            }),
            err: None,
            asked: Arc::new(Mutex::new(Vec::new())),
        });

        let env = Arc::new(TestServerEnv {
            db: Arc::clone(&db),
            config: Arc::new(Mutex::new(shipped_config())),
            now: Arc::new(dec7_now),
            chooser: Some(Arc::new(move |_| Some(Arc::clone(&fc) as Arc<dyn Chooser>))),
            start_advisor: Some(Arc::new(move |id| {
                *launched_clone.lock().unwrap() = id.to_string();
                Ok(())
            })),
            codex_advisor_available: None,
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });
        for r in &dec7_readings() {
            env.save_reading(r);
        }

        let folder = tempfile::tempdir().unwrap();
        let folder_canon = std::fs::canonicalize(folder.path()).unwrap();
        let folder_id = directory_identity(&std::fs::metadata(&folder_canon).unwrap());
        let evidence_path = folder_canon.join("note.txt");
        std::fs::write(&evidence_path, "original snapshot").unwrap();

        let h = env.hub();
        let run = h
            .create_run(
                &Participant::default(),
                &[Participant {
                    cli_model_id: String::new(),
                    model: "astra".to_string(),
                    origin: "openai".to_string(),
                }],
            )
            .unwrap();
        // Record the isolated temp workspace on the run row without changing process cwd.
        env.db
            .write_tx::<_, _, StoreError>(|tx| {
                tx.conn().execute(
                    "UPDATE runs SET workspace_root = ?1, workspace_identity = ?2 WHERE id = ?3",
                    params![folder_canon.to_str().unwrap(), folder_id, run.run_id],
                )?;
                Ok(())
            })
            .unwrap();

        let mut req = advisor_req();
        req.request.token = run.step_tokens[0].clone();
        req.request.caller_model = "opus".to_string(); // token's assigned model takes precedence
        let other_dir = tempfile::tempdir().unwrap();
        req.request.cwd = other_dir.path().to_string_lossy().into_owned();
        req.request.paths = vec!["note.txt".to_string()];

        let cs = connect(env.server(ToolMode::Full)).await;
        let receipt: serde_json::Map<String, Value> =
            call_ok(&cs, "advise", serde_json::to_value(&req).unwrap()).await;
        let job_id = launched.lock().unwrap().clone();
        assert_eq!(receipt.len(), 2);
        assert_eq!(receipt["job_id"], job_id);
        assert!(!job_id.is_empty());
        assert_eq!(receipt["model"], "opus");

        let watcher = connect(env.server(ToolMode::Full)).await;
        let queued: AdvisorResult = call_ok(&watcher, "advice", json!({"job_id": job_id})).await;
        assert_eq!(queued.state, "queued");

        let pending = env.db.view(test_pending).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].cell, "advise/openai/medium");
        assert_eq!(pending[0].model, "opus");
        assert_eq!(
            env.db
                .view(|tx| test_cursor(tx, &pending[0].cell))
                .unwrap()
                .as_deref(),
            Some("opus")
        );

        // Remove evidence and mutate config: worker still sees original snapshot & model
        std::fs::remove_file(&evidence_path).unwrap();
        env.config
            .lock()
            .unwrap()
            .models
            .get_mut("opus")
            .unwrap()
            .cli_model_id = "changed".to_string();

        let jobs = env.jobs();
        let (running_tx, running_rx) = tokio::sync::oneshot::channel::<()>();
        let job_id_clone = job_id.clone();
        let q_text = req.request.question.clone();
        let r_text = req.request.rationale.clone();
        let worker = tokio::spawn(async move {
            jobs.run_with_timeout(&job_id_clone, Duration::from_secs(10), move |a, prompt| {
                Box::pin(async move {
                    let _ = running_tx.send(());
                    assert_eq!(a.cli_model_id, "opus");
                    assert!(prompt.contains("--- file: \"note.txt\" ---"));
                    assert!(prompt.contains("original snapshot"));
                    assert!(prompt.contains(&q_text));
                    assert!(prompt.contains(&r_text));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok("Check option B.".to_string())
                })
            })
            .await
        });

        running_rx.await.unwrap();
        let res: AdvisorResult = call_ok(
            &watcher,
            "advice",
            json!({"job_id": job_id, "wait_seconds": 1.0}),
        )
        .await;
        worker.await.unwrap().unwrap();
        assert_eq!(res.state, "done");
        assert_eq!(res.answer, "Check option B.");

        let mail = h.inbox(&req.request.token, 0, 0).unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0].body, res.answer);
        assert_eq!(mail[0].topic, "advice");
    }

    #[tokio::test]
    async fn advise_wait_returns_answer_and_respects_bound() {
        let db = TestDb::open_memory();
        let jobs_for_start = crate::advisor::jobs::test_support::TestJobs {
            db: Arc::clone(&db),
            now: Arc::new(dec7_now),
        };
        let env = Arc::new(TestServerEnv {
            db,
            config: Arc::new(Mutex::new(shipped_config())),
            now: Arc::new(dec7_now),
            chooser: None,
            start_advisor: Some(Arc::new(move |id| {
                let j = jobs_for_start.clone();
                let id = id.to_string();
                tokio::spawn(async move {
                    let _ = j
                        .run_with_timeout(&id, Duration::from_secs(5), |_, _| {
                            Box::pin(async { Ok("ready".to_string()) })
                        })
                        .await;
                });
                Ok(())
            })),
            codex_advisor_available: None,
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });

        let cs = connect(env.server(ToolMode::Full)).await;
        let mut req = advisor_req();
        req.wait_seconds = 1.0;
        let got: AdvisorResult = call_ok(&cs, "advise", serde_json::to_value(&req).unwrap()).await;
        assert_eq!(got.state, "done");
        assert_eq!(got.answer, "ready");

        for v in [-1.0, 50.1] {
            req.wait_seconds = v;
            require_tool_error(
                &cs,
                "advise",
                serde_json::to_value(&req).unwrap(),
                "wait_seconds",
            )
            .await;
            require_tool_error(
                &cs,
                "advice",
                json!({"job_id": "missing", "wait_seconds": v}),
                "wait_seconds",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn advisor_revalidates_unavailable_chooser_pick() {
        let db = TestDb::open_memory();
        let env_holder: Arc<Mutex<Option<Arc<TestServerEnv>>>> = Arc::new(Mutex::new(None));
        let holder_clone = Arc::clone(&env_holder);
        let fc = Arc::new(FakeChooser {
            pick: Arc::new(move |_| {
                let env_ref = holder_clone.lock().unwrap().as_ref().unwrap().clone();
                env_ref.save_reading(&Reading {
                    provider: "claude".to_string(),
                    status: ReadingStatus::Unavailable,
                    taken_at: Timestamp::from_millisecond(dec7_now().as_millisecond() + 1000)
                        .unwrap(),
                    err: String::new(),
                    windows: Vec::new(),
                    credits: Vec::new(),
                    available_credits: 0,
                    newer_err: String::new(),
                });
                HashMap::from([(
                    1,
                    Choice {
                        model: "opus".to_string(),
                        reason: String::new(),
                        by: String::new(),
                        rejected: false,
                    },
                )])
            }),
            err: None,
            asked: Arc::new(Mutex::new(Vec::new())),
        });

        let env = Arc::new(TestServerEnv {
            db,
            config: Arc::new(Mutex::new(shipped_config())),
            now: Arc::new(dec7_now),
            chooser: Some(Arc::new(move |_| Some(Arc::clone(&fc) as Arc<dyn Chooser>))),
            start_advisor: Some(Arc::new(|_| Ok(()))),
            codex_advisor_available: None,
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });
        *env_holder.lock().unwrap() = Some(Arc::clone(&env));
        for r in &dec7_readings() {
            env.save_reading(r);
        }

        let cs = connect(env.server(ToolMode::Full)).await;
        let got: AdvisorResult =
            call_ok(&cs, "advise", serde_json::to_value(advisor_req()).unwrap()).await;
        assert!(
            got.model == "carbon-high" || got.model == "hydrogen-xhigh",
            "chose {:?} after Claude became unavailable",
            got.model
        );
    }

    #[tokio::test]
    async fn no_advisor_is_synchronous() {
        for reason in ["disabled", "unavailable"] {
            let mut cfg = shipped_config();
            let db = TestDb::open_memory();
            if reason == "disabled" {
                for p in ["claude", "antigravity"] {
                    cfg.providers.get_mut(p).unwrap().enabled = Some(false);
                }
            }
            let env = Arc::new(TestServerEnv {
                db,
                config: Arc::new(Mutex::new(cfg)),
                now: Arc::new(dec7_now),
                chooser: None,
                start_advisor: Some(Arc::new(|_| panic!("spawned without advisor"))),
                codex_advisor_available: None,
                env_advisor: Arc::new(Mutex::new(None)),
                env_token: Arc::new(Mutex::new(None)),
                workspace_dir: Arc::new(Mutex::new(".".to_string())),
                workspace_identity: Arc::new(Mutex::new(String::new())),
            });
            if reason == "unavailable" {
                for p in ["claude", "antigravity"] {
                    env.save_reading(&Reading {
                        provider: p.to_string(),
                        status: ReadingStatus::Unavailable,
                        taken_at: dec7_now(),
                        err: String::new(),
                        windows: Vec::new(),
                        credits: Vec::new(),
                        available_credits: 0,
                        newer_err: String::new(),
                    });
                }
            }
            let cs = connect(env.server(ToolMode::Full)).await;
            require_tool_error(
                &cs,
                "advise",
                serde_json::to_value(advisor_req()).unwrap(),
                "no_advisor",
            )
            .await;
            let (count, pend): (i64, Vec<crate::store::Pending>) = env
                .db
                .view(|tx| {
                    let c: i64 =
                        tx.conn()
                            .query_row("SELECT count(*) FROM advise_jobs", [], |row| row.get(0))?;
                    Ok::<_, StoreError>((c, test_pending(tx)?))
                })
                .unwrap();
            assert_eq!(count, 0);
            assert!(pend.is_empty());
        }
    }

    #[tokio::test]
    async fn advisor_rejects_recursion() {
        let env = Arc::new(TestServerEnv {
            db: TestDb::open_memory(),
            config: Arc::new(Mutex::new(shipped_config())),
            now: Arc::new(dec7_now),
            chooser: None,
            start_advisor: Some(Arc::new(|_| panic!("recursive spawn"))),
            codex_advisor_available: None,
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });
        let h = env.hub();
        let run = h
            .create_run(
                &Participant::default(),
                &[Participant {
                    cli_model_id: String::new(),
                    model: "astra".to_string(),
                    origin: "openai".to_string(),
                }],
            )
            .unwrap();
        env.db
            .write_tx::<_, _, StoreError>(|tx| {
                tx.conn().execute(
                    "UPDATE agents SET role = 'advisor' WHERE run_id = ?1 AND step = '1'",
                    params![run.run_id],
                )?;
                Ok(())
            })
            .unwrap();

        let cs = connect(env.server(ToolMode::Full)).await;
        let mut req = advisor_req();
        req.request.token = run.step_tokens[0].clone();
        require_tool_error(
            &cs,
            "advise",
            serde_json::to_value(&req).unwrap(),
            "recursion",
        )
        .await;

        req.request.token.clear();
        *env.env_token.lock().unwrap() = Some(run.step_tokens[0].clone());
        require_tool_error(
            &cs,
            "advise",
            serde_json::to_value(&req).unwrap(),
            "recursion",
        )
        .await;

        *env.env_token.lock().unwrap() = None;
        *env.env_advisor.lock().unwrap() = Some("1".to_string());
        require_tool_error(
            &cs,
            "advise",
            serde_json::to_value(&req).unwrap(),
            "recursion",
        )
        .await;
    }

    #[tokio::test]
    async fn advisor_job_limits_across_clients() {
        let clock = Arc::new(Mutex::new(dec7_now()));
        let now_fn = {
            let c = Arc::clone(&clock);
            Arc::new(move || *c.lock().unwrap())
        };
        let env = Arc::new(TestServerEnv {
            db: TestDb::open_memory(),
            config: Arc::new(Mutex::new(shipped_config())),
            now: now_fn,
            chooser: None,
            start_advisor: Some(Arc::new(|_| Ok(()))),
            codex_advisor_available: None,
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });
        let h = env.hub();
        let run = h
            .create_run(
                &Participant::default(),
                &[
                    Participant {
                        cli_model_id: String::new(),
                        model: "opus".to_string(),
                        origin: "anthropic".to_string(),
                    },
                    Participant {
                        cli_model_id: String::new(),
                        model: "astra".to_string(),
                        origin: "openai".to_string(),
                    },
                ],
            )
            .unwrap();

        let c0 = Arc::new(connect(env.server(ToolMode::Full)).await);
        let c1 = Arc::new(connect(env.server(ToolMode::Full)).await);

        let mut handles = Vec::new();
        for i in 0..8 {
            let client = if i % 2 == 0 {
                Arc::clone(&c0)
            } else {
                Arc::clone(&c1)
            };
            let tok = run.step_tokens[i % 2].clone();
            handles.push(tokio::spawn(async move {
                let mut req = advisor_req();
                req.request.token = tok;
                call_raw(&client, "advise", serde_json::to_value(&req).unwrap()).await
            }));
        }
        let mut admitted = 0;
        for h in handles {
            let res = h.await.unwrap();
            if res.is_error != Some(true) {
                admitted += 1;
            } else {
                let text = res.content[0].as_text().unwrap().text.as_str();
                assert!(text.contains("4 jobs per run"), "unexpected error: {text}");
            }
        }
        assert_eq!(admitted, 4);

        let req = advisor_req();
        for i in 0..10 {
            let client = if i % 2 == 0 { &c0 } else { &c1 };
            let _: AdvisorResult =
                call_ok(client, "advise", serde_json::to_value(&req).unwrap()).await;
        }
        require_tool_error(
            &c0,
            "advise",
            serde_json::to_value(&req).unwrap(),
            "10 jobs per hour",
        )
        .await;

        // Advance 1 hour -> standalone slot opens, run limit still enforced
        *clock.lock().unwrap() =
            Timestamp::from_millisecond(dec7_now().as_millisecond() + 3_600_000).unwrap();
        let _: AdvisorResult = call_ok(&c1, "advise", serde_json::to_value(&req).unwrap()).await;

        let mut run_req = advisor_req();
        run_req.request.token = run.step_tokens[1].clone();
        require_tool_error(
            &c1,
            "advise",
            serde_json::to_value(&run_req).unwrap(),
            "4 jobs per run",
        )
        .await;
    }

    #[tokio::test]
    async fn standalone_evidence_confined_to_server_workspace() {
        let base_dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base_dir.path()).unwrap();
        let sub = base.join("sub");
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = std::fs::canonicalize(outside_dir.path()).unwrap();

        std::fs::create_dir(&sub).unwrap();
        for dir in [&sub, &outside] {
            std::fs::write(dir.join("note"), "notes").unwrap();
        }
        std::os::unix::fs::symlink(&outside, base.join("alias")).unwrap();

        let env = TestServerEnv::new(TestDb::open_memory(), shipped_config(), dec7_now());
        *env.workspace_dir.lock().unwrap() = base.to_string_lossy().into_owned();
        *env.workspace_identity.lock().unwrap() =
            directory_identity(&std::fs::metadata(&base).unwrap());
        let cs = connect(env.server(ToolMode::Full)).await;
        let mut req = advisor_req();
        req.request.paths = vec!["note".to_string()];
        for bad_cwd in [outside.to_string_lossy().into_owned(), "alias".to_string()] {
            req.request.cwd = bad_cwd;
            require_tool_error(
                &cs,
                "advise",
                serde_json::to_value(&req).unwrap(),
                "outside workspace",
            )
            .await;
        }
        req.request.cwd = sub.to_string_lossy().into_owned();
        let _: AdvisorResult = call_ok(&cs, "advise", serde_json::to_value(&req).unwrap()).await;
    }

    #[tokio::test]
    async fn coordinator_advice_uses_validated_caller_model() {
        let env = TestServerEnv::new(TestDb::open_memory(), shipped_config(), dec7_now());
        let h = env.hub();
        let run = h.create_run(&Participant::default(), &[]).unwrap();

        let cs = connect(env.server(ToolMode::Full)).await;
        let mut req = advisor_req();
        req.request.token = run.coordinator_token;
        req.request.caller_model = "unknown".to_string();
        require_tool_error(
            &cs,
            "advise",
            serde_json::to_value(&req).unwrap(),
            "unknown caller model",
        )
        .await;

        req.request.caller_model = "astra".to_string();
        let got: AdvisorResult = call_ok(&cs, "advise", serde_json::to_value(&req).unwrap()).await;
        assert_ne!(got.model, "astra");
    }

    #[tokio::test]
    async fn no_advisor_when_only_codex_lacks_allowlist() {
        let mut cfg = shipped_config();
        cfg.providers.get_mut("antigravity").unwrap().enabled = Some(false);
        let env = Arc::new(TestServerEnv {
            db: TestDb::open_memory(),
            config: Arc::new(Mutex::new(cfg)),
            now: Arc::new(dec7_now),
            chooser: None,
            start_advisor: Some(Arc::new(|_| panic!("started advisor"))),
            codex_advisor_available: Some(Arc::new(|| Box::pin(async { false }))),
            env_advisor: Arc::new(Mutex::new(None)),
            env_token: Arc::new(Mutex::new(None)),
            workspace_dir: Arc::new(Mutex::new(".".to_string())),
            workspace_identity: Arc::new(Mutex::new(String::new())),
        });
        let cs = connect(env.server(ToolMode::Full)).await;
        let mut req = advisor_req();
        req.request.caller_model = "opus".to_string();
        require_tool_error(
            &cs,
            "advise",
            serde_json::to_value(&req).unwrap(),
            "no_advisor",
        )
        .await;
    }
}
