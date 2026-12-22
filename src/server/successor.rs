//! Hands the calls of a session to the new version after an update.
//!
//! A session keeps the server it started with, often for days, so an update used to
//! reach only sessions opened after it. Now the old server starts the new program
//! next to it, as the session itself would, and passes every call on.

use crate::outdated::{self, Program};
use rmcp::model::{CallToolRequestParams, CallToolResponse, ClientConfig, ListToolsResult};
use rmcp::service::{RequestContext, RoleClient, RoleServer, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ErrorData as McpError, ServiceError, ServiceExt};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// A new version that does not answer by then is left alone.
const START: Duration = Duration::from_secs(10);
/// How often a waiting server looks for an update.
const LOOK: Duration = Duration::from_secs(20);

type Running = RunningService<RoleClient, ClientConfig>;

#[derive(Clone, Default)]
pub(super) struct Successor(Arc<Mutex<Option<Started>>>);

struct Started {
    program: Program,
    /// `None`: this version did not start, so it is not tried on every call. Calls hold
    /// on to it, so that another update does not cut them off.
    running: Option<Arc<Running>>,
}

impl Successor {
    /// The server of the newest version, or `None` while this one is the newest or
    /// when the new one does not start. This server then answers itself, as before.
    async fn running(&self, context: &RequestContext<RoleServer>) -> Option<Arc<Running>> {
        let path = outdated::replaced_program()?;
        let mut slot = self.0.lock().await;
        if let Some(started) = slot.as_ref().filter(|s| !s.program.replaced()) {
            match &started.running {
                Some(r) if r.is_transport_closed() => {}
                other => return other.clone(),
            }
        }
        let program = Program::at(path.clone())?;
        // The new server has to know which CLI it works for.
        let client = ClientConfig::new(
            context.client_capabilities().unwrap_or_default(),
            context.client_info()?,
        );
        let mut command = tokio::process::Command::new(path);
        command.args(std::env::args_os().skip(1));
        let start = async {
            let (child, _) = TokioChildProcess::builder(command)
                .stderr(Stdio::inherit())
                .spawn()
                .ok()?;
            client.serve(child).await.ok()
        };
        let running = (tokio::time::timeout(START, start).await.ok().flatten()).map(Arc::new);
        *slot = Some(Started {
            program,
            running: running.clone(),
        });
        running
    }

    pub(super) async fn call(
        &self,
        request: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Option<Result<CallToolResponse, McpError>> {
        let running = self.running(context).await?;
        // Without what the client said about itself: this connection has its own.
        let mut params = CallToolRequestParams::new(request.name.clone());
        params.arguments = request.arguments.clone();
        // Dropping the call when the client cancels it cancels it there too.
        let answer = tokio::select! {
            answer = running.call_tool_once(params) => answer,
            () = context.ct.cancelled() => {
                return Some(Err(McpError::internal_error("cancelled", None)));
            }
        };
        // Never done again here: it may have been carried out.
        Some(answer.map_err(passed_on))
    }

    pub(super) async fn tools(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Option<ListToolsResult> {
        let running = self.running(context).await?;
        let tools = running.list_all_tools().await.ok()?;
        Some(ListToolsResult::with_all_items(tools))
    }
}

fn passed_on(err: ServiceError) -> McpError {
    match err {
        ServiceError::McpError(err) => err,
        other => McpError::internal_error(
            format!("Swarmyard was updated, and its new version did not answer: {other}"),
            None,
        ),
    }
}

/// Waits for updates, one after the other.
#[derive(Default)]
pub(crate) struct Updates(Option<Program>);

impl Updates {
    pub(crate) async fn next(&mut self) {
        loop {
            tokio::time::sleep(LOOK).await;
            let now = outdated::replaced_program().and_then(Program::at);
            if now.is_some() && now != self.0 {
                self.0 = now;
                return;
            }
        }
    }
}

/// Tells a client after each update to read the tools again: they may take new
/// arguments. Newer clients ask for this themselves (`listen`).
pub(crate) async fn announce_updates(peer: rmcp::Peer<RoleServer>) {
    let mut updates = Updates::default();
    while peer.peer_info().is_some() && !peer.is_transport_closed() {
        updates.next().await;
        let _ = peer.notify_tool_list_changed().await;
    }
}
