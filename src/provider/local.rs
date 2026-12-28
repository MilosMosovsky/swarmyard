//! Which models Ollama and LM Studio serve on this computer. The two apps and
//! their addresses are in `runner::opencode`. Here is what their lists mean.
//!
//! The questions are short and change nothing: they start no server, load no
//! model and download nothing. A model that cannot chat, one that runs on another
//! computer, and one whose place cannot be told are left out.

use crate::BoxFuture;
use crate::config::Config;
use crate::installed::{find_command, path_dirs};
use crate::provider::{ProviderReader, Reading, ReadingStatus};
use crate::providers;
use crate::runner::opencode::{LocalApp, LocalServer, refuse_model};
use crate::store::{Store, StoreError};
use crate::usage_turn::{self, Need};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

const NAME: &str = providers::OPENCODE.name;
/// For one answer of a server.
const ANSWER: Duration = Duration::from_millis(1500);
/// For one answer of LM Studio's own tool, which first has to start.
const TOOL: Duration = Duration::from_secs(4);

/// A model that the user can choose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Served {
    pub app: LocalApp,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Survey {
    pub models: Vec<Served>,
    /// Why there is none. Empty when there is one.
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// It can chat and runs on this computer.
    Usable,
    Embedding,
    Cloud,
    /// On another computer of the user.
    Linked,
    /// Its place or its use cannot be told.
    Unclear,
}

impl Kind {
    fn why(self) -> &'static str {
        match self {
            Self::Usable => "",
            Self::Embedding => "this model cannot chat",
            Self::Cloud => "this model runs in the cloud, not on this computer",
            Self::Linked => "this model may run on another computer",
            Self::Unclear => "Swarmyard cannot tell whether this model runs on this computer",
        }
    }
}

type Models = Vec<(String, Kind)>;

/// What both apps serve now, for the user to choose from. Blocks for a few
/// seconds at most.
pub fn survey() -> Survey {
    let servers = LocalApp::ALL.map(LocalServer::usual).to_vec();
    block(async move { survey_of(&servers, lms().as_deref()).await }).unwrap_or_else(|note| {
        Survey {
            models: Vec::new(),
            note,
        }
    })
}

async fn survey_of(servers: &[LocalServer], lms: Option<&Path>) -> Survey {
    let mut models = Vec::new();
    let mut left_out = Vec::new();
    let mut answered = false;
    for server in servers {
        let Ok(list) = list(server, lms).await else {
            continue;
        };
        answered = true;
        for (id, kind) in list {
            match kind {
                Kind::Usable => models.push(Served {
                    app: server.app(),
                    id,
                }),
                other => left_out.push(other),
            }
        }
    }
    let note = match left_out.iter().min() {
        _ if !models.is_empty() => String::new(),
        Some(kind) => format!("No local model can be used: {}", kind.why()),
        None if answered => "No local model is installed".into(),
        None => format!(
            "{} are not running",
            LocalApp::ALL.map(LocalApp::product).join(" and ")
        ),
    };
    Survey { models, note }
}

/// The server for a worker with `model`, asked right before the worker starts.
/// Blocks for a few seconds at most.
pub fn server_for(cfg: &Config, model: &str) -> Result<LocalServer, String> {
    let app = cfg.local_app().ok_or(NO_APP)?;
    let (server, model) = (LocalServer::usual(app), model.to_string());
    block(async move {
        serves(&server, lms().as_deref(), std::slice::from_ref(&model)).await?;
        Ok(server)
    })?
}

const NO_APP: &str = "the settings do not say which app serves the local model";

/// Whether `server` has at least one of `wanted` ready for work.
async fn serves(server: &LocalServer, lms: Option<&Path>, wanted: &[String]) -> Result<(), String> {
    if let Some(why) = wanted.iter().find_map(|id| refuse_model(id)) {
        return Err(why.into());
    }
    let first = wanted.first().ok_or("no local model is chosen")?;
    let list = list(server, lms).await?;
    let kind = |id: &String| list.iter().find(|(it, _)| it == id).map(|(_, kind)| *kind);
    if wanted.iter().any(|id| kind(id) == Some(Kind::Usable)) {
        return Ok(());
    }
    Err(match kind(first) {
        Some(kind) => format!("{first}: {}", kind.why()),
        None => format!("{server} does not have {first}"),
    })
}

async fn list(server: &LocalServer, lms: Option<&Path>) -> Result<Models, String> {
    let path = match server.app() {
        LocalApp::Ollama => "/api/tags",
        LocalApp::LmStudio => "/api/v1/models",
    };
    let text = (server.get(path, ANSWER).await).map_err(|miss| server.says(miss))?;
    let answer: Value = serde_json::from_str(&text).unwrap_or_default();
    let Some(rows) = answer["models"].as_array() else {
        return Err(format!("{server} does not list its models"));
    };
    let one = match server.app() {
        LocalApp::Ollama => ollama_model,
        LocalApp::LmStudio => lm_studio_model,
    };
    let mut models: Models = rows.iter().filter_map(one).collect();
    if server.app() == LocalApp::LmStudio && models.iter().any(|(_, kind)| *kind == Kind::Usable) {
        let places = match lms {
            Some(lms) => Places::ask(lms, server).await,
            None => None,
        };
        for (id, kind) in &mut models {
            if *kind == Kind::Usable {
                *kind = places.as_ref().map_or(Kind::Unclear, |at| at.of(id));
            }
        }
    }
    Ok(models)
}

fn ollama_model(row: &Value) -> Option<(String, Kind)> {
    let id = row["name"].as_str().filter(|id| !id.is_empty())?;
    let far = ["remote_host", "remote_model"]
        .iter()
        .any(|key| !matches!(&row[key], Value::Null) && row[key] != "");
    let named_far = [id, row["model"].as_str().unwrap_or(id)]
        .iter()
        .any(|name| refuse_model(name).is_some());
    let can = |what: &str| {
        (row["capabilities"].as_array()).is_some_and(|all| all.iter().any(|it| it == what))
    };
    let kind = if far || named_far {
        Kind::Cloud
    } else if can("completion") {
        Kind::Usable
    } else if can("embedding") {
        Kind::Embedding
    } else {
        Kind::Unclear
    };
    Some((id.into(), kind))
}

/// Whether it is on this computer is not in the answer: see `Places`.
fn lm_studio_model(row: &Value) -> Option<(String, Kind)> {
    let id = row["key"].as_str().filter(|id| !id.is_empty())?;
    let kind = match row["type"].as_str() {
        _ if refuse_model(id).is_some() => Kind::Unclear,
        Some("llm") => Kind::Usable,
        Some("embedding") => Kind::Embedding,
        _ => Kind::Unclear,
    };
    Some((id.into(), kind))
}

/// Where LM Studio runs its models. Its web API lists those of linked computers
/// like its own, and can answer from either. Only its own tool tells them apart.
enum Places {
    /// No other computer is linked.
    AllHere,
    /// Each model, and whether every copy of it is on this computer.
    Some(BTreeMap<String, bool>),
}

impl Places {
    async fn ask(lms: &Path, server: &LocalServer) -> Option<Self> {
        let link = ask_lms(lms, &["link", "status"], server).await?;
        if link["peers"].as_array()?.is_empty() {
            return Some(Self::AllHere);
        }
        let mut here = BTreeMap::new();
        for copy in ask_lms(lms, &["ls"], server).await?.as_array()? {
            let device = copy.get("deviceIdentifier")?;
            let ours = device.is_null()
                || device.as_str().is_some() && *device == link["deviceIdentifier"];
            *here
                .entry(copy["modelKey"].as_str()?.into())
                .or_insert(true) &= ours;
        }
        Some(Self::Some(here))
    }

    fn of(&self, id: &str) -> Kind {
        match self {
            Self::AllHere => Kind::Usable,
            Self::Some(here) => match here.get(id) {
                Some(true) => Kind::Usable,
                Some(false) => Kind::Linked,
                None => Kind::Unclear,
            },
        }
    }
}

async fn ask_lms(lms: &Path, question: &[&str], server: &LocalServer) -> Option<Value> {
    let mut command = tokio::process::Command::new(lms);
    command
        .args(question)
        // Without a port it would start LM Studio when that is not running.
        .args(["--json", "--port", &server.port().to_string()])
        .env_clear()
        .envs(["HOME", "PATH"].map(|key| (key, std::env::var_os(key).unwrap_or_default())))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(TOOL, command.output())
        .await
        .ok()?
        .ok()?;
    (output.status.success()).then(|| serde_json::from_slice(&output.stdout).ok())?
}

/// LM Studio's own tool, also when its folder is not on the search path.
fn lms() -> Option<PathBuf> {
    let mut dirs = path_dirs();
    dirs.extend(std::env::home_dir().map(|home| home.join(".lmstudio/bin")));
    find_command(&dirs, "lms")
}

/// Waits for `work` on a thread of its own, so that the caller may be in an async
/// runtime. Everything in here has a time limit.
fn block<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Result<T, String> {
    let thread = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|runtime| runtime.block_on(work))
            .map_err(|e| e.to_string())
    });
    (thread.join()).unwrap_or_else(|_| Err("the look at the local models failed".into()))
}

/// Brings the shared reading of the local server up to date and asks nobody else.
/// For whoever is about to pick a model. Does nothing for a user without a local
/// model. Blocks for a few seconds at most.
pub fn refresh(store: &Store, cfg: &Config, now: Timestamp) -> Result<(), StoreError> {
    if !cfg.enabled(NAME) {
        return Ok(());
    }
    let reader = LocalReader::default();
    reader.configure(cfg);
    refresh_from(store, &reader, now)
}

fn refresh_from(store: &Store, reader: &LocalReader, now: Timestamp) -> Result<(), StoreError> {
    let names = [NAME.to_string()];
    if usage_turn::take(store, &names, Need::Collect, now)?.is_empty() {
        return usage_turn::wait_for_others(store, &names, now, 2 * TOOL);
    }
    let choice = reader.choice();
    let reading = block(choice.read()).unwrap_or_else(|why| reading(Err(why)));
    store.save_reading(&reading)?;
    usage_turn::finish(store, &reading, None, now)
}

/// What the user chose.
#[derive(Debug, Clone, Default)]
struct Choice {
    server: Option<LocalServer>,
    models: Vec<String>,
    lms: Option<PathBuf>,
}

impl Choice {
    async fn read(self) -> Reading {
        reading(match &self.server {
            Some(server) => serves(server, self.lms.as_deref(), &self.models).await,
            None => Err(NO_APP.into()),
        })
    }
}

/// It only says whether the server is there. One that is off is no failure.
fn reading(there: Result<(), String>) -> Reading {
    Reading {
        provider: NAME.into(),
        taken_at: Timestamp::now(),
        status: match there {
            Ok(()) => ReadingStatus::Ok,
            Err(_) => ReadingStatus::Unavailable,
        },
        err: there.err().unwrap_or_default(),
        windows: Vec::new(),
        credits: Vec::new(),
        available_credits: 0,
        plan: String::new(),
        newer_err: String::new(),
    }
}

#[derive(Default)]
pub struct LocalReader(Mutex<Choice>);

impl LocalReader {
    fn choice(&self) -> Choice {
        (self.0.lock().unwrap_or_else(PoisonError::into_inner)).clone()
    }
}

impl ProviderReader for LocalReader {
    fn name(&self) -> &str {
        NAME
    }

    fn configure(&self, cfg: &Config) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Choice {
            server: cfg.local_app().map(LocalServer::usual),
            models: (cfg.models.values())
                .filter(|m| m.provider == NAME)
                .map(|m| m.cli_model_id.clone())
                .collect(),
            lms: lms(),
        };
    }

    fn read(&self) -> BoxFuture<'_, Reading> {
        Box::pin(self.choice().read())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runner::opencode::tests::ModelServer;
    use jiff::SignedDuration;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn serving(models: Value) -> ModelServer {
        let body = json!({ "models": models }).to_string();
        ModelServer::answering(move |_| {
            Some(format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            ))
        })
    }

    fn at(app: LocalApp, server: &ModelServer) -> LocalServer {
        LocalServer::new(app, &server.address).unwrap()
    }

    fn chat(name: &str) -> Value {
        json!({"name": name, "model": name, "size": 4, "capabilities": ["completion", "tools"]})
    }

    fn survey_now(server: LocalServer, lms: Option<PathBuf>) -> (Vec<String>, String) {
        let found = block(async move { survey_of(&[server], lms.as_deref()).await }).unwrap();
        (found.models.into_iter().map(|m| m.id).collect(), found.note)
    }

    fn serves_now(server: &LocalServer, model: &str) -> Result<(), String> {
        let (server, model) = (server.clone(), model.to_string());
        block(async move { serves(&server, None, &[model]).await }).unwrap()
    }

    #[test]
    fn ollama_offers_only_chat_models_on_this_computer() {
        let mut host = chat("host");
        host["remote_host"] = json!("https://ollama.com:443");
        let mut far = chat("far");
        far["remote_model"] = json!("toy");
        let mut renamed = chat("renamed");
        renamed["model"] = json!("toy:cloud");
        // An answer as Ollama 0.40.17 gives it.
        let vectors = json!({"name": "vectors:latest", "model": "vectors:latest", "size": 621875917,
            "digest": "85462619", "details": {"format": "gguf"}, "capabilities": ["embedding"]});
        let quiet = json!({"name": "quiet", "model": "quiet", "size": 4});
        let server = serving(json!([
            chat("one:7b"),
            chat("a:cloud"),
            chat("b-cloud"),
            host,
            far,
            renamed,
            vectors,
            quiet,
            chat("two")
        ]));
        let ollama = at(LocalApp::Ollama, &server);
        let (models, note) = survey_now(ollama.clone(), None);
        assert_eq!(models, ["one:7b", "two"]);
        assert_eq!(note, "");

        assert_eq!(serves_now(&ollama, "two"), Ok(()));
        for (model, why) in [
            ("host", "cloud"),
            ("a:cloud", "cloud"),
            ("vectors:latest", "cannot chat"),
            ("quiet", "cannot tell"),
            ("gone", "does not have gone"),
        ] {
            let said = serves_now(&ollama, model).unwrap_err();
            assert!(said.contains(why), "{model}: {said}");
        }
    }

    #[test]
    fn only_an_embedding_model_means_no_offer() {
        let row = json!([{"type": "embedding", "key": "vectors", "size_bytes": 4}]);
        let server = serving(row);
        let (models, note) = survey_now(at(LocalApp::LmStudio, &server), None);
        assert!(models.is_empty());
        assert!(note.contains("cannot chat"), "{note}");
    }

    /// Stands in for LM Studio's own tool.
    fn tool(dir: &Path, link: Value, copies: Value) -> PathBuf {
        let path = dir.join("lms");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n'link status --json --port '*) echo '{link}';;\n\
             'ls --json --port '*) echo '{copies}';;\n*) exit 1;;\nesac\n"
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn lm_studio_offers_no_model_that_a_linked_computer_could_run() {
        let dir = tempfile::tempdir().unwrap();
        let llm = |key: &str| json!({"type": "llm", "key": key});
        let server = serving(json!([
            llm("own"), llm("null"), llm("both"), llm("peer"), llm("unlisted"),
            {"type": "decision", "key": "judge"}
        ]));
        let studio = at(LocalApp::LmStudio, &server);
        let look = |lms| survey_now(studio.clone(), lms);

        let alone = json!({"deviceIdentifier": "me", "peers": []});
        let (models, _) = look(Some(tool(dir.path(), alone, json!([]))));
        assert_eq!(models, ["own", "null", "both", "peer", "unlisted"]);

        let link = json!({"deviceIdentifier": "me", "peers": [{"deviceIdentifier": "you"}]});
        let copy = |key: &str, on: Value| json!({"modelKey": key, "deviceIdentifier": on});
        let copies = json!([
            copy("own", json!("me")),
            copy("null", json!(null)),
            copy("peer", json!("you")),
            copy("both", json!("me")),
            copy("both", json!("you"))
        ]);
        let (models, _) = look(Some(tool(dir.path(), link.clone(), copies)));
        assert_eq!(models, ["own", "null"]);

        // A tool that is missing, fails, or does not say where a model is.
        let silent = tool(dir.path(), link, json!([{"modelKey": "own"}]));
        assert!(look(Some(silent)).0.is_empty());
        assert!(
            look(Some(tool(dir.path(), json!({}), json!([]))))
                .0
                .is_empty()
        );
        let (models, note) = look(None);
        assert!(models.is_empty());
        assert!(note.contains("cannot tell"), "{note}");
    }

    #[test]
    fn a_reading_says_there_or_not_there_also_inside_a_runtime() {
        let server = serving(json!([chat("toy")]));
        let reader = LocalReader(Mutex::new(Choice {
            server: Some(at(LocalApp::Ollama, &server)),
            models: vec!["toy".into()],
            lms: None,
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let there = runtime.block_on(reader.read());
        assert_eq!((there.status, there.err.as_str()), (ReadingStatus::Ok, ""));
        assert!(there.windows.is_empty());
        drop(server);
        let off = runtime.block_on(async { block(reader.choice().read()).unwrap() });
        assert_eq!(off.status, ReadingStatus::Unavailable);
        assert!(off.err.contains("does not answer"), "{}", off.err);
        assert!(off.windows.is_empty());
    }

    #[test]
    fn a_refresh_asks_the_local_server_alone_and_not_all_the_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let server = serving(json!([chat("toy")]));
        let reader = LocalReader(Mutex::new(Choice {
            server: Some(at(LocalApp::Ollama, &server)),
            models: vec!["toy".into()],
            lms: None,
        }));
        let now = Timestamp::now();
        let status = || {
            let readings = store.view(|tx| tx.latest_readings()).unwrap();
            assert_eq!(readings.len(), 1);
            readings[NAME].status
        };
        refresh_from(&store, &reader, now).unwrap();
        assert_eq!(status(), ReadingStatus::Ok);
        drop(server);
        refresh_from(&store, &reader, now + SignedDuration::from_secs(14)).unwrap();
        assert_eq!(status(), ReadingStatus::Ok);
        refresh_from(&store, &reader, now + SignedDuration::from_secs(15)).unwrap();
        assert_eq!(status(), ReadingStatus::Unavailable);
    }
}
