//! A model served on this computer, run by OpenCode. The session itself is in
//! `acp`. Here is what closes OpenCode: its environment, its settings, and the
//! look at the model server, whose end OpenCode does not report.

use super::RunnerError;
use super::acp::SERVER;
use super::worker::{MAILBOX, WorkerSpec};
use reqwest::redirect::Policy;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::ffi::OsStr;
use std::fmt;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

/// The one provider in the worker's settings.
const PROVIDER: &str = "swarmyard-local";
/// OpenCode's own tools that a worker gets.
const TOOLS: [&str; 4] = ["read", "glob", "grep", "list"];
pub(super) const RULES: &str = "You can only read, list and search files in your folder and use \
     the mailbox. Do not try to edit files or run commands. Say in your answer what you could not do.";
/// All that OpenCode gets of our environment, besides `PATH`.
const ENV: [&str; 4] = ["USER", "LANG", "LC_ALL", "LC_CTYPE"];
/// What it would otherwise load from the project or from the internet.
const OFF: [&str; 7] = [
    "OPENCODE_DISABLE_PROJECT_CONFIG",
    "OPENCODE_DISABLE_AUTOUPDATE",
    "OPENCODE_DISABLE_MODELS_FETCH",
    "OPENCODE_DISABLE_LSP_DOWNLOAD",
    "OPENCODE_DISABLE_DEFAULT_PLUGINS",
    "OPENCODE_DISABLE_CLAUDE_CODE",
    "OPENCODE_DISABLE_EXTERNAL_SKILLS",
];

/// How often to look at the model server, and how long it may take to answer.
const EVERY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 3000 });
const LIMIT: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 3000 });
/// A busy server can miss a look. One that misses this many in a row is gone.
const MISSES: u32 = 4;

/// The program that serves the model. Everything that differs between the two by
/// name is here; what their answers mean is in `provider::local`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalApp {
    Ollama,
    LmStudio,
}

impl LocalApp {
    pub const ALL: [Self; 2] = [Self::Ollama, Self::LmStudio];

    /// The word for it in the settings.
    pub fn token(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::LmStudio => "lmstudio",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|app| app.token() == token)
    }

    /// Where it listens unless the user changed it.
    fn port(self) -> u16 {
        match self {
            Self::Ollama => 11434,
            Self::LmStudio => 1234,
        }
    }

    pub fn product(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
        }
    }
}

/// A model server on this computer. No other address can be in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalServer {
    app: LocalApp,
    host: String,
    port: u16,
}

impl fmt::Display for LocalServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}", self.app.product(), self.url())
    }
}

impl LocalServer {
    /// Takes `http://`, a loopback IP or exactly `localhost`, and a port.
    /// Nothing else fits, so there is no user name or path to overlook.
    pub fn new(app: LocalApp, address: &str) -> Result<Self, String> {
        let place = address
            .strip_prefix("http://")
            .map(|rest| rest.strip_suffix('/').unwrap_or(rest))
            .and_then(|rest| match rest.strip_prefix("localhost:") {
                Some(port) => Some(("localhost".to_string(), port.parse().ok()?)),
                None => {
                    let at: SocketAddr = rest.parse().ok()?;
                    (at.ip().is_loopback()).then(|| (at.ip().to_string(), at.port()))
                }
            })
            .filter(|&(_, port)| port != 0);
        match place {
            Some((host, port)) => Ok(Self { app, host, port }),
            // The address may contain a password, so it is not repeated.
            None => Err(format!(
                "{} must run on this computer. Use an address such as http://127.0.0.1:11434 or \
                 http://localhost:1234",
                app.product()
            )),
        }
    }

    /// The usual address of `app`.
    pub fn usual(app: LocalApp) -> Self {
        Self {
            app,
            host: "127.0.0.1".into(),
            port: app.port(),
        }
    }

    pub fn app(&self) -> LocalApp {
        self.app
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// One question, answered within `limit` or not at all.
    pub(crate) async fn get(&self, path: &str, limit: Duration) -> Result<String, Miss> {
        let client = client(limit).map_err(|_| Miss::Silent)?;
        let answer = (client.get(format!("{}{path}", self.url())).send().await).map_err(miss)?;
        if answer.status().is_redirection() {
            return Err(Miss::Redirect);
        }
        if !answer.status().is_success() {
            return Err(Miss::Refused);
        }
        answer.text().await.map_err(miss)
    }

    /// Built from the checked parts, never the text that was given.
    fn url(&self) -> String {
        let Self { host, port, .. } = self;
        match host.contains(':') {
            true => format!("http://[{host}]:{port}"),
            false => format!("http://{host}:{port}"),
        }
    }

    /// Both apps have the OpenAI-compatible API here.
    fn api(&self) -> String {
        format!("{}/v1", self.url())
    }

    async fn look(&self, client: &reqwest::Client) -> Result<(), Miss> {
        match client.get(format!("{}/models", self.api())).send().await {
            Ok(answer) if answer.status().is_redirection() => Err(Miss::Redirect),
            // Also an error is an answer. OpenCode reports those itself.
            Ok(_) => Ok(()),
            Err(e) => Err(miss(e)),
        }
    }

    /// What to tell the user about it.
    pub(crate) fn says(&self, miss: Miss) -> String {
        match miss {
            Miss::Stopped | Miss::Silent => {
                format!("{self} does not answer. Start it and try again")
            }
            Miss::Redirect => format!("{self} sends requests to another address"),
            Miss::Refused => format!("{self} does not list its models"),
        }
    }
}

fn miss(e: reqwest::Error) -> Miss {
    if e.is_connect() {
        Miss::Stopped
    } else {
        Miss::Silent
    }
}

/// Why no worker can run a model with this name.
pub(crate) fn refuse_model(name: &str) -> Option<&'static str> {
    // Ollama's names for models that run on its own servers.
    let cloud = |mark: &str| name.to_ascii_lowercase().ends_with(mark);
    if name.is_empty() || name.contains(char::is_whitespace) {
        Some("a local model needs a name without spaces")
    } else if name.contains(['{', '}']) || name.contains(char::is_control) {
        // OpenCode replaces `{env:...}` and `{file:...}` in its settings.
        Some("a model name cannot contain braces or control characters")
    } else if cloud(":cloud") || cloud("-cloud") {
        Some("this model runs in the cloud, not on this computer")
    } else {
        None
    }
}

/// For our own requests: they cannot leave this computer through a redirect or a proxy.
fn client(limit: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        // Each look needs a connection of its own to prove anything.
        .pool_max_idle_per_host(0)
        .timeout(limit)
        .build()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Miss {
    Stopped,
    Silent,
    Redirect,
    /// It answered with an error.
    Refused,
}

/// Looks at the model server until it is dropped. On a thread of its own, so that
/// a slow answer cannot stop the worker's clock.
pub(super) struct Pulse {
    server: LocalServer,
    gone: Arc<AtomicBool>,
    _worker: Sender<()>,
}

impl Pulse {
    /// Returns after the first look, with an error when nobody answers.
    pub(super) fn start(server: &LocalServer) -> Result<Self, RunnerError> {
        let gone = Arc::new(AtomicBool::new(false));
        let (first, found) = mpsc::channel();
        let (worker, ended) = mpsc::channel::<()>();
        let (flag, at) = (Arc::clone(&gone), server.clone());
        thread::spawn(move || {
            let tools = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| Ok((rt, client(LIMIT).map_err(|e| e.to_string())?)));
            let (rt, client) = match tools {
                Ok(tools) => tools,
                Err(e) => {
                    let _ = first.send(Err(format!("could not look at {at}: {e}")));
                    return;
                }
            };
            let look = || rt.block_on(at.look(&client));
            let mut answer = look();
            for _ in 1..MISSES {
                if answer != Err(Miss::Silent) {
                    break;
                }
                answer = look();
            }
            let answer = answer.map_err(|miss| at.says(miss));
            let up = answer.is_ok();
            if first.send(answer).is_err() || !up {
                return;
            }
            let mut missed = 0;
            while missed < MISSES {
                if ended.recv_timeout(EVERY) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                missed = if look().is_ok() { 0 } else { missed + 1 };
            }
            flag.store(true, Ordering::Relaxed);
        });
        found
            .recv()
            .unwrap_or_else(|_| Err(format!("could not look at {server}")))
            .map_err(|why| RunnerError::Invalid(format!("OpenCode: {why}")))?;
        Ok(Self {
            server: server.clone(),
            gone,
            _worker: worker,
        })
    }

    /// Why the worker cannot go on, once the server is gone.
    pub(super) fn gone(&self) -> Option<String> {
        (self.gone.load(Ordering::Relaxed)).then(|| {
            format!(
                "OpenCode: {} stopped answering during the work",
                self.server
            )
        })
    }
}

/// The server of a worker that may start.
pub(super) fn server(spec: &WorkerSpec) -> Result<&LocalServer, RunnerError> {
    let refuse = |why: &str| Err(RunnerError::Invalid(format!("OpenCode: {why}")));
    if let Some(why) = refuse_model(&spec.cli_model_id) {
        return refuse(why);
    }
    match &spec.server {
        Some(server) => Ok(server),
        None => refuse("a local model needs the address of its server"),
    }
}

/// OpenCode shows a tool with one underscore after the name of its server.
pub(super) fn tool(tool: &str) -> String {
    format!("{SERVER}_{tool}")
}

pub(super) fn args() -> Vec<String> {
    ["acp", "--pure"].map(String::from).to_vec()
}

/// A project's settings would win over ours, and the user's own could add
/// providers. So OpenCode starts with an empty home and nothing inherited.
pub(super) fn command(
    program: &Path,
    path: &OsStr,
    home: &Path,
    spec: &WorkerSpec,
) -> Result<Command, RunnerError> {
    let server = server(spec)?;
    let direct = format!("localhost,127.0.0.1,::1,{}", server.host);
    let mut cmd = Command::new(program);
    cmd.current_dir(&spec.dir)
        .env_clear()
        .envs(
            ENV.iter()
                .filter_map(|key| Some((key, std::env::var_os(key)?))),
        )
        .env("PATH", path)
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("NO_PROXY", &direct)
        .env("no_proxy", &direct)
        .envs(OFF.iter().map(|key| (key, "1")))
        .env(
            "OPENCODE_CONFIG_CONTENT",
            settings(server, &spec.cli_model_id).to_string(),
        );
    Ok(cmd)
}

fn settings(server: &LocalServer, model: &str) -> Value {
    // The last rule that matches wins, so the one for everything comes first.
    let mut permission = Map::new();
    permission.insert("*".into(), json!("deny"));
    for name in (TOOLS.map(String::from).into_iter()).chain(MAILBOX.map(tool)) {
        permission.insert(name, json!("allow"));
    }
    json!({
        "enabled_providers": [PROVIDER],
        "model": format!("{PROVIDER}/{model}"),
        "provider": {
            PROVIDER: {
                "npm": "@ai-sdk/openai-compatible",
                "name": server.app.product(),
                "options": {"baseURL": server.api()},
                "models": {model: {"name": model}}
            }
        },
        "permission": permission
    })
}

/// The answer to `session/new` must offer our model and no other.
pub(super) fn check_model(session: &Value, model: &str) -> Result<(), &'static str> {
    let ours = format!("{PROVIDER}/{model}");
    let mut choices = (session["configOptions"].as_array().into_iter().flatten())
        .filter(|option| option["id"] == "model");
    match (choices.next(), choices.next()) {
        (Some(choice), None)
            if choice["currentValue"] == ours
                && (choice["options"].as_array())
                    .is_some_and(|all| all.len() == 1 && all[0]["value"] == ours) =>
        {
            Ok(())
        }
        _ => Err("it does not offer exactly the local model asked for, so it got no task"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::runner::test_support::ProcessGuard;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::thread::JoinHandle;
    use std::time::Instant;

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";

    /// Stands in for Ollama or LM Studio. Dropping it closes its port.
    pub(crate) struct ModelServer {
        pub address: String,
        asked: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl ModelServer {
        pub fn new() -> Self {
            Self::answering(|_| Some(OK.into()))
        }

        /// `answer` gets the number of the request. `None` keeps the client waiting.
        pub fn answering(answer: impl Fn(usize) -> Option<String> + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let asked = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let (count, end) = (Arc::clone(&asked), Arc::clone(&stop));
            let thread = thread::spawn(move || {
                let mut waiting = Vec::new();
                while !end.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    let _ = stream.read(&mut [0; 4096]);
                    match answer(count.fetch_add(1, Ordering::Relaxed)) {
                        Some(text) => drop(stream.write_all(text.as_bytes())),
                        None => waiting.push(stream),
                    }
                }
            });
            Self {
                address,
                asked,
                stop,
                thread: Some(thread),
            }
        }

        pub fn local(&self) -> LocalServer {
            LocalServer::new(LocalApp::Ollama, &self.address).unwrap()
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::Relaxed)
        }

        fn wait_for(&self, requests: usize) {
            let until = Instant::now() + Duration::from_secs(20);
            while self.asked() < requests {
                assert!(Instant::now() < until, "only {} requests", self.asked());
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for ModelServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.thread.take().unwrap().join();
        }
    }

    fn why(server: &LocalServer) -> String {
        match Pulse::start(server) {
            Ok(_) => panic!("{server} was accepted"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn only_an_address_on_this_computer_is_a_server() {
        for (given, url) in [
            ("http://127.0.0.1:11434", "http://127.0.0.1:11434"),
            ("http://127.0.0.1:11434/", "http://127.0.0.1:11434"),
            ("http://127.8.0.1:80", "http://127.8.0.1:80"),
            ("http://localhost:1234", "http://localhost:1234"),
            ("http://[::1]:1234", "http://[::1]:1234"),
        ] {
            let server = LocalServer::new(LocalApp::LmStudio, given).unwrap();
            assert_eq!(server.url(), url);
            assert_eq!(server.app(), LocalApp::LmStudio);
            assert_eq!(server.to_string(), format!("LM Studio at {url}"));
        }
        for bad in [
            "",
            "127.0.0.1:11434",
            "https://127.0.0.1:11434",
            "http://127.0.0.1",
            "http://localhost",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1.example.com:11434",
            "http://localhost.example.com:1234",
            "http://localhost:1234@example.com",
            "http://localhost:1234@example.com:80",
            "http://user:secret@127.0.0.1:11434",
            "http://127.0.0.1:11434/v1",
            "http://127.0.0.1:11434?x=1",
            "http://127.0.0.1:11434//",
            "http://192.168.1.5:11434",
            "http://0.0.0.0:11434",
            "http://[::]:11434",
            "http://[::ffff:10.0.0.1]:11434",
            "http://example.com:11434",
            " http://127.0.0.1:11434",
        ] {
            let why = LocalServer::new(LocalApp::Ollama, bad).unwrap_err();
            assert!(why.starts_with("Ollama must run on this computer"), "{bad}");
            assert!(!why.contains("secret"));
        }
    }

    #[test]
    fn the_settings_name_one_model_and_deny_everything_but_reading_and_the_mailbox() {
        let server = LocalServer::new(LocalApp::LmStudio, "http://127.0.0.1:1234").unwrap();
        let settings = settings(&server, "maker/toy:7b");
        assert_eq!(settings["enabled_providers"], json!(["swarmyard-local"]));
        assert_eq!(settings["model"], "swarmyard-local/maker/toy:7b");
        let providers = settings["provider"].as_object().unwrap();
        assert_eq!(providers.len(), 1);
        let ours = &providers["swarmyard-local"];
        assert_eq!(ours["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(ours["options"]["baseURL"], "http://127.0.0.1:1234/v1");
        let models = ours["models"].as_object().unwrap();
        assert_eq!(models.keys().collect::<Vec<_>>(), ["maker/toy:7b"]);

        let rules = settings["permission"].as_object().unwrap();
        // The order counts, so look at what is really sent.
        let text = settings["permission"].to_string();
        assert!(text.starts_with(r#"{"*":"deny","#), "{text}");
        let mut allowed: Vec<_> = rules.keys().skip(1).map(String::as_str).collect();
        allowed.sort_unstable();
        assert_eq!(
            allowed,
            [
                "glob",
                "grep",
                "list",
                "read",
                "swarmyard_worker_advice",
                "swarmyard_worker_advise",
                "swarmyard_worker_inbox",
                "swarmyard_worker_join",
                "swarmyard_worker_post",
            ]
        );
        assert!(rules.values().skip(1).all(|rule| rule == "allow"));
    }

    #[test]
    fn a_session_must_offer_exactly_our_model() {
        let ours = json!({"value": "swarmyard-local/toy"});
        let model = |current: &str, options: Value| json!({"id": "model", "currentValue": current, "options": options});
        let check = |options: Value| check_model(&json!({"configOptions": options}), "toy").is_ok();
        let good = model("swarmyard-local/toy", json!([ours]));
        assert!(check(json!([good, {"id": "mode", "options": []}])));
        for bad in [
            json!([]),
            json!(null),
            json!([good, good]),
            json!([model("swarmyard-local/toy", json!([]))]),
            json!([model(
                "swarmyard-local/toy",
                json!([ours, {"value": "cloud/big"}])
            )]),
            json!([model("cloud/big", json!([ours]))]),
            json!([model("cloud/toy", json!([{"value": "cloud/toy"}]))]),
            json!([model(
                "swarmyard-local/toy2",
                json!([{"value": "swarmyard-local/toy2"}])
            )]),
        ] {
            assert!(!check(bad.clone()), "{bad}");
        }
    }

    #[test]
    fn a_name_that_leaves_this_computer_or_changes_the_settings_is_refused() {
        for (name, why) in [
            ("toy:cloud", "cloud"),
            ("maker/toy:7b-Cloud", "cloud"),
            ("{env:HOME}", "braces"),
            ("to\u{7}y", "control"),
            ("", "needs a name"),
            ("toy 7b", "without spaces"),
        ] {
            let said = refuse_model(name).unwrap();
            assert!(said.contains(why), "{name}: {said}");
        }
        for name in ["toy", "maker/toy:7b", "cloudy:latest", "cloud"] {
            assert_eq!(refuse_model(name), None);
        }
    }

    #[test]
    fn each_app_has_one_word_and_its_usual_address() {
        for (app, token, url) in [
            (LocalApp::Ollama, "ollama", "http://127.0.0.1:11434"),
            (LocalApp::LmStudio, "lmstudio", "http://127.0.0.1:1234"),
        ] {
            assert_eq!(LocalApp::from_token(token), Some(app));
            assert_eq!(serde_json::to_value(app).unwrap(), token);
            assert_eq!(LocalServer::usual(app), LocalServer::new(app, url).unwrap());
        }
        assert_eq!(LocalApp::from_token("Ollama"), None);
    }

    #[test]
    fn a_stopped_or_silent_server_is_named_before_the_start() {
        let server = ModelServer::new();
        let stopped = server.local();
        drop(server);
        let silent = ModelServer::answering(|_| None);
        for server in [stopped, silent.local()] {
            let why = why(&server);
            assert!(why.contains("OpenCode: Ollama at http://127.0.0.1:"));
            assert!(why.contains("does not answer"), "{why}");
        }
        assert_eq!(silent.asked(), MISSES as usize);
    }

    #[test]
    fn our_requests_follow_no_redirect_and_use_no_proxy() {
        let mut guard = ProcessGuard::acquire();
        let elsewhere = ModelServer::new();
        for key in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            guard.set_env(key, &elsewhere.address);
        }
        for key in ["NO_PROXY", "no_proxy"] {
            guard.set_env(key, "");
        }
        let to = elsewhere.address.clone();
        let server = ModelServer::answering(move |_| {
            Some(format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: {to}/v1/models\r\n\
                 content-length: 0\r\nconnection: close\r\n\r\n"
            ))
        });
        let why = why(&server.local());
        assert!(why.contains("another address"), "{why}");
        assert_eq!((server.asked(), elsewhere.asked()), (1, 0));
    }

    #[test]
    fn a_busy_server_is_not_gone_but_a_stopped_one_is() {
        // Answers every fourth look only, and once with an error.
        let server = ModelServer::answering(|n| match n % 4 {
            0 if n == 4 => Some(OK.replace("200 OK", "503 Busy")),
            0 => Some(OK.into()),
            _ => None,
        });
        let pulse = Pulse::start(&server.local()).unwrap();
        server.wait_for(10);
        assert_eq!(pulse.gone(), None);
        drop(server);
        let until = Instant::now() + Duration::from_secs(20);
        let why = loop {
            if let Some(why) = pulse.gone() {
                break why;
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        };
        assert!(why.starts_with("OpenCode: Ollama at http://127.0.0.1:"));
        assert!(why.ends_with("stopped answering during the work"), "{why}");
    }
}
