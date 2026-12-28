//! Which models Ollama and LM Studio are serving on this computer.
//!
//! The questions are short and read-only. Nothing here starts a server, loads a
//! model, or downloads one. A model that runs in the cloud, an embedding model,
//! and a model whose place cannot be told are left out.

use crate::BoxFuture;
use crate::config::Config;
use crate::provider::{ProviderReader, Reading, ReadingStatus};
use crate::store::{Store, StoreError};
use crate::usage_turn::{self, Need};
use jiff::Timestamp;
use serde_json::Value;
use std::time::Duration;

pub const OLLAMA: &str = "ollama";
pub const LMSTUDIO: &str = "lmstudio";
const OLLAMA_PORT: u16 = 11434;
const LMSTUDIO_PORT: u16 = 1234;
const ASK: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub server: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Survey {
    pub models: Vec<Served>,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Here,
    Cloud,
    Embedding,
    Remote,
    Untellable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    id: String,
    place: Place,
}

#[derive(Clone, Default)]
struct Choice {
    server: String,
    model: String,
}

enum Hit {
    Down,
    Redirect,
    Missing,
    Bad,
    Text(String),
}

enum List {
    Down,
    Redirect,
    Bad,
    Rows(Vec<Found>),
}

/// `ollama` or `lmstudio`, or nothing when the token is not one of those.
pub fn base_url(token: &str) -> Option<String> {
    let port = match token {
        OLLAMA => port_of(OLLAMA, OLLAMA_PORT),
        LMSTUDIO => port_of(LMSTUDIO, LMSTUDIO_PORT),
        _ => return None,
    };
    Some(format!("http://127.0.0.1:{port}"))
}

/// A name Ollama uses for a model that runs on ollama.com.
pub fn cloud_name(id: &str) -> bool {
    let id = id.trim();
    let suffix = |mark: &str| {
        id.len() > mark.len()
            && id[id.len() - mark.len()..].eq_ignore_ascii_case(mark)
    };
    suffix(":cloud") || suffix("-cloud")
}

/// Why this id cannot be saved or run. `None` when the shape itself is fine.
pub fn refuse_id(id: &str) -> Option<String> {
    if id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Some(
            "a local model name cannot be empty or contain spaces or control characters".into(),
        );
    }
    if id.contains(['{', '}']) {
        return Some("a model name cannot contain braces or control characters".into());
    }
    if cloud_name(id) {
        return Some("this model runs in the cloud, not on this computer".into());
    }
    None
}

/// Both servers, just before setup or the popup draws. The list is not stored.
pub fn survey() -> Survey {
    let ollama = ask_ollama(&base_url(OLLAMA).unwrap_or_default());
    let studio = ask_lm(&base_url(LMSTUDIO).unwrap_or_default());
    let mut models = Vec::new();
    let mut saw_cloud = false;
    let mut saw_embedding = false;
    let mut saw_other = false;
    for (token, list) in [(OLLAMA, ollama), (LMSTUDIO, studio)] {
        let List::Rows(rows) = list else {
            continue;
        };
        for row in rows {
            match row.place {
                Place::Here => models.push(Served {
                    server: token.to_string(),
                    id: row.id,
                }),
                Place::Cloud => saw_cloud = true,
                Place::Embedding => saw_embedding = true,
                Place::Remote | Place::Untellable => saw_other = true,
            }
        }
    }
    Survey {
        note: note_for(&models, saw_cloud, saw_embedding, saw_other),
        models,
    }
}

fn note_for(models: &[Served], cloud: bool, embedding: bool, other: bool) -> String {
    if !models.is_empty() {
        String::new()
    } else if cloud && !embedding {
        "Only a cloud model is being served".into()
    } else if embedding {
        "Only an embedding model is being served".into()
    } else if other {
        "No local chat model is being served".into()
    } else {
        "Ollama and LM Studio are not answering".into()
    }
}

/// Asks again, right before a worker starts. `server` is `ollama` or `lmstudio`.
pub fn accept(server: &str, base: &str, model: &str) -> Result<(), String> {
    if let Some(why) = refuse_id(model) {
        return Err(why);
    }
    let product = product(server);
    let list = match server {
        OLLAMA => ask_ollama(base),
        LMSTUDIO => ask_lm(base),
        _ => return Err("OpenCode has no local server".into()),
    };
    match list {
        List::Down => Err(format!(
            "{product} at {base} does not answer. Start it and try again"
        )),
        List::Redirect => Err(format!("{product} sends requests to another address")),
        List::Bad => Err(format!(
            "Swarmyard cannot tell which models {product} is serving"
        )),
        List::Rows(rows) => match rows.iter().find(|row| row.id == model) {
            Some(row) if row.place == Place::Here => Ok(()),
            Some(row) => Err(place_reason(row.place)),
            None => Err("the chosen model is not being served on this computer".into()),
        },
    }
}

fn place_reason(place: Place) -> String {
    match place {
        Place::Here => String::new(),
        Place::Cloud => "this model runs in the cloud, not on this computer".into(),
        Place::Embedding => "this model is an embedding model".into(),
        Place::Remote => "this model is not on this computer".into(),
        Place::Untellable => {
            "Swarmyard cannot tell whether this model runs on this computer".into()
        }
    }
}

fn product(server: &str) -> &'static str {
    match server {
        OLLAMA => "Ollama",
        LMSTUDIO => "LM Studio",
        _ => "The model server",
    }
}

/// The shared reading, when it is time for a new one. Skipped when OpenCode is off.
pub fn refresh(store: &Store, cfg: &Config, now: Timestamp) -> Result<(), StoreError> {
    if !cfg.enabled(OPENCODE) {
        return Ok(());
    }
    let names = vec![OPENCODE.to_string()];
    if usage_turn::take(store, &names, Need::Collect, now)?.is_empty() {
        return Ok(());
    }
    let mut reader = LocalReader::new();
    reader.configure(cfg);
    let reading = reader.snapshot();
    store.save_reading(&reading)?;
    usage_turn::finish(store, &reading, None, now)
}

const OPENCODE: &str = "opencode";

pub struct LocalReader {
    choice: std::sync::Mutex<Choice>,
}

impl LocalReader {
    pub fn new() -> Self {
        Self {
            choice: std::sync::Mutex::new(Choice::default()),
        }
    }

    fn snapshot(&self) -> Reading {
        let choice = self
            .choice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        reading_for(&choice)
    }
}

impl Default for LocalReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderReader for LocalReader {
    fn name(&self) -> &str {
        OPENCODE
    }

    fn configure(&self, cfg: &Config) {
        let mut choice = self.choice.lock().unwrap_or_else(|e| e.into_inner());
        *choice = choice_from(cfg);
    }

    fn read(&self) -> BoxFuture<'_, Reading> {
        let reading = self.snapshot();
        Box::pin(async move { reading })
    }
}

fn choice_from(cfg: &Config) -> Choice {
    let server = cfg
        .providers
        .get(OPENCODE)
        .map(|p| p.server.clone())
        .unwrap_or_default();
    let model = cfg
        .models
        .iter()
        .filter(|(_, m)| m.provider == OPENCODE && m.model_use == crate::config::ModelUse::Tasks)
        .map(|(_, m)| m.cli_model_id.clone())
        .next()
        .or_else(|| {
            cfg.models
                .values()
                .find(|m| m.provider == OPENCODE)
                .map(|m| m.cli_model_id.clone())
        })
        .unwrap_or_default();
    Choice { server, model }
}

fn reading_for(choice: &Choice) -> Reading {
    let mut reading = Reading {
        provider: OPENCODE.to_string(),
        taken_at: Timestamp::now(),
        status: ReadingStatus::Unavailable,
        err: String::new(),
        windows: Vec::new(),
        credits: Vec::new(),
        available_credits: 0,
        plan: String::new(),
        newer_err: String::new(),
    };
    let err = match ready(choice) {
        Ok(()) => {
            reading.status = ReadingStatus::Ok;
            String::new()
        }
        Err(why) => why,
    };
    reading.err = err;
    reading
}

fn ready(choice: &Choice) -> Result<(), String> {
    if choice.model.is_empty() {
        return Err("OpenCode has no local model".into());
    }
    let Some(base) = base_url(&choice.server) else {
        return Err("OpenCode has no local server".into());
    };
    accept(&choice.server, &base, &choice.model)
}

fn ask_ollama(base: &str) -> List {
    listed(fetch(&format!("{base}/api/tags")), ollama_rows)
}

fn ask_lm(base: &str) -> List {
    match fetch(&format!("{base}/api/v0/models")) {
        Hit::Down => List::Down,
        Hit::Redirect => List::Redirect,
        Hit::Text(body) => match lm_rows(&body) {
            Some(rows) => List::Rows(rows),
            None => listed(fetch(&format!("{base}/api/v1/models")), lm_rows_owned),
        },
        Hit::Missing | Hit::Bad => listed(fetch(&format!("{base}/api/v1/models")), lm_rows_owned),
    }
}

fn listed(hit: Hit, parse: impl Fn(&str) -> Option<Vec<Found>>) -> List {
    match hit {
        Hit::Down => List::Down,
        Hit::Redirect => List::Redirect,
        Hit::Missing | Hit::Bad => List::Bad,
        Hit::Text(body) => match parse(&body) {
            Some(rows) => List::Rows(rows),
            None => List::Bad,
        },
    }
}

fn lm_rows_owned(body: &str) -> Option<Vec<Found>> {
    lm_rows(body)
}

fn fetch(url: &str) -> Hit {
    let url = url.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(fetch_on(url));
    });
    rx.recv_timeout(ASK + Duration::from_millis(400))
        .unwrap_or(Hit::Down)
}

fn fetch_on(url: String) -> Hit {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Hit::Down;
    };
    runtime.block_on(async {
        let Ok(client) = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(ASK)
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
        else {
            return Hit::Down;
        };
        match client.get(&url).send().await {
            Err(_) => Hit::Down,
            Ok(resp) if resp.status().is_redirection() => Hit::Redirect,
            Ok(resp) if resp.status().as_u16() == 404 => Hit::Missing,
            Ok(resp) if !resp.status().is_success() => Hit::Bad,
            Ok(resp) => match resp.text().await {
                Ok(text) => Hit::Text(text),
                Err(_) => Hit::Bad,
            },
        }
    })
}

fn ollama_rows(body: &str) -> Option<Vec<Found>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let models = value.get("models")?.as_array()?;
    Some(models.iter().filter_map(ollama_one).collect())
}

fn ollama_one(value: &Value) -> Option<Found> {
    let name = text(value, "name");
    let model = text(value, "model");
    let id = if !name.is_empty() { name } else { model };
    if id.is_empty() {
        return None;
    }
    if cloud_name(name) || cloud_name(model) || filled(value, "remote_host") || filled(value, "remote_model")
    {
        return Some(Found {
            id: id.to_string(),
            place: Place::Cloud,
        });
    }
    let size = value.get("size").and_then(Value::as_u64).unwrap_or(0);
    let digest = text(value, "digest");
    if size == 0 && digest.is_empty() {
        return Some(Found {
            id: id.to_string(),
            place: Place::Untellable,
        });
    }
    let Some(caps) = value.get("capabilities").and_then(Value::as_array) else {
        return Some(Found {
            id: id.to_string(),
            place: Place::Untellable,
        });
    };
    let words: Vec<&str> = caps.iter().filter_map(Value::as_str).collect();
    let chat = words
        .iter()
        .any(|word| matches!(*word, "completion" | "tools" | "thinking" | "vision"));
    let embed = words
        .iter()
        .any(|word| *word == "embedding" || *word == "embeddings");
    let place = if chat {
        Place::Here
    } else if embed {
        Place::Embedding
    } else {
        Place::Untellable
    };
    Some(Found {
        id: id.to_string(),
        place,
    })
}

fn lm_rows(body: &str) -> Option<Vec<Found>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let rows = value
        .get("data")
        .or_else(|| value.get("models"))?
        .as_array()?;
    Some(rows.iter().filter_map(lm_one).collect())
}

fn lm_one(value: &Value) -> Option<Found> {
    let id = text(value, "id");
    let id = if id.is_empty() { text(value, "key") } else { id };
    if id.is_empty() {
        return None;
    }
    if cloud_name(id) || marked_away(value) {
        return Some(Found {
            id: id.to_string(),
            place: if cloud_name(id) {
                Place::Cloud
            } else {
                Place::Remote
            },
        });
    }
    let place = match text(value, "type") {
        "llm" | "vlm" => Place::Here,
        "embedding" | "embeddings" => Place::Embedding,
        _ => Place::Untellable,
    };
    Some(Found {
        id: id.to_string(),
        place,
    })
}

fn marked_away(value: &Value) -> bool {
    if value.get("remote").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    for key in ["source", "origin"] {
        let word = text(value, key);
        if !word.is_empty() && !word.eq_ignore_ascii_case("local") {
            return true;
        }
    }
    for key in ["host", "remote_host", "device"] {
        let word = text(value, key);
        if !word.is_empty() && !on_this_computer(word) {
            return true;
        }
    }
    false
}

fn on_this_computer(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "local" | "localhost" | "127.0.0.1" | "::1" | "this"
    )
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn filled(value: &Value, key: &str) -> bool {
    !text(value, key).is_empty()
}

fn port_of(token: &str, usual: u16) -> u16 {
    #[cfg(test)]
    if let Some(port) = PORTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(token)
        .copied()
    {
        return port;
    }
    let _ = token;
    usual
}

#[cfg(test)]
static PORTS: std::sync::Mutex<std::collections::BTreeMap<String, u16>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Points discovery at a stand-in. Only tests call it, and only one at a time.
#[cfg(test)]
pub fn set_port(token: &str, port: Option<u16>) {
    let mut ports = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    match port {
        Some(port) => {
            ports.insert(token.to_string(), port);
        }
        None => {
            ports.remove(token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    fn chat(id: &str) -> String {
        format!(
            r#"{{"name":"{id}","model":"{id}","size":4,"digest":"abc","capabilities":["completion"]}}"#
        )
    }

    fn tags(rows: &str) -> String {
        format!(r#"{{"models":[{rows}]}}"#)
    }

    #[test]
    fn one_local_chat_model_is_kept_and_the_rest_are_not() {
        let body = tags(&format!(
            "{},{},{},{},{}",
            chat("kept"),
            r#"{"name":"far:cloud","model":"far:cloud","size":4,"digest":"abc","capabilities":["completion"]}"#,
            r#"{"name":"linked","model":"linked","size":4,"digest":"abc","remote_host":"ollama.com","capabilities":["completion"]}"#,
            r#"{"name":"other","model":"other","size":4,"digest":"abc","remote_model":"elsewhere","capabilities":["completion"]}"#,
            r#"{"name":"blank","model":"blank","size":0,"digest":"","capabilities":["completion"]}"#,
        ));
        let rows = ollama_rows(&body).unwrap();
        assert_eq!(rows.iter().filter(|r| r.place == Place::Here).count(), 1);
        assert_eq!(rows[0].id, "kept");
        assert!(rows.iter().any(|r| r.id == "far:cloud" && r.place == Place::Cloud));
        assert!(rows.iter().any(|r| r.id == "linked" && r.place == Place::Cloud));
        assert!(rows.iter().any(|r| r.id == "other" && r.place == Place::Cloud));
        assert!(rows.iter().any(|r| r.place == Place::Untellable));
    }

    #[test]
    fn a_name_ending_in_cloud_is_refused_before_anyone_runs_it() {
        assert!(cloud_name("Kept-Cloud"));
        assert!(cloud_name("kept:cloud"));
        assert!(!cloud_name("cloud"));
        assert!(!cloud_name("kept"));
        assert!(refuse_id("kept:cloud").unwrap().contains("cloud"));
        assert!(refuse_id("{file:x}").unwrap().contains("braces"));
    }

    #[test]
    fn an_embedding_model_and_a_model_without_capabilities_are_left_out() {
        let body = tags(&format!(
            "{},{}",
            r#"{"name":"vec","model":"vec","size":4,"digest":"abc","capabilities":["embedding"]}"#,
            r#"{"name":"quiet","model":"quiet","size":4,"digest":"abc"}"#,
        ));
        let rows = ollama_rows(&body).unwrap();
        assert!(rows.iter().all(|r| r.place != Place::Here));
        assert!(rows.iter().any(|r| r.place == Place::Embedding));
        assert!(rows.iter().any(|r| r.place == Place::Untellable));
    }

    #[test]
    fn several_chat_models_are_all_offered() {
        let body = tags(&format!("{},{}", chat("one"), chat("two")));
        let rows = ollama_rows(&body).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["one", "two"]
        );
    }

    #[test]
    fn lm_studio_keeps_a_model_on_this_computer_and_drops_the_ones_it_marks() {
        let body = r#"{"data":[
            {"id":"here","type":"llm"},
            {"id":"seen","type":"vlm"},
            {"id":"vec","type":"embeddings"},
            {"id":"away","type":"llm","remote":true},
            {"id":"peer","type":"llm","source":"link"},
            {"id":"far:cloud","type":"llm"}
        ]}"#;
        let rows = lm_rows(body).unwrap();
        let here: Vec<_> = rows
            .iter()
            .filter(|r| r.place == Place::Here)
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(here, ["here", "seen"]);
        assert!(rows.iter().any(|r| r.id == "vec" && r.place == Place::Embedding));
        assert!(rows.iter().any(|r| r.id == "away" && r.place == Place::Remote));
        assert!(rows.iter().any(|r| r.id == "peer" && r.place == Place::Remote));
        assert!(rows.iter().any(|r| r.place == Place::Cloud));
    }

    #[test]
    fn lm_studio_v1_shape_uses_the_key() {
        let body = r#"{"models":[{"key":"here","type":"llm"},{"key":"pick","type":"decision"}]}"#;
        let rows = lm_rows(body).unwrap();
        assert_eq!(rows[0].place, Place::Here);
        assert_eq!(rows[1].place, Place::Untellable);
    }

    struct StandIn {
        base: String,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl StandIn {
        fn new(body: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let end = std::sync::Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                while !end.load(std::sync::atomic::Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0; 1024];
                    let _ = stream.read(&mut buf);
                    let bytes = body.as_bytes();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(bytes);
                }
            });
            Self {
                base,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            self.stop
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = self.thread.take().unwrap().join();
        }
    }

    #[test]
    fn a_server_that_is_off_is_not_a_list_of_models() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        assert!(matches!(ask_ollama(&base), List::Down));
        let err = accept(OLLAMA, &base, "kept").unwrap_err();
        assert!(err.contains("Ollama at http://127.0.0.1:"), "{err}");
        assert!(err.contains("does not answer"), "{err}");
    }

    #[test]
    fn the_chosen_model_is_checked_on_the_server_before_a_worker_starts() {
        let up = StandIn::new(&tags(&chat("kept")));
        assert!(accept(OLLAMA, &up.base, "kept").is_ok());
        let missing = accept(OLLAMA, &up.base, "other").unwrap_err();
        assert!(missing.contains("not being served"), "{missing}");
    }

    #[test]
    fn only_an_embedding_model_is_named_as_such() {
        let body = tags(
            r#"{"name":"vec","model":"vec","size":4,"digest":"abc","capabilities":["embedding"]}"#,
        );
        let up = StandIn::new(Box::leak(body.into_boxed_str()));
        let err = accept(OLLAMA, &up.base, "vec").unwrap_err();
        assert!(err.contains("embedding"), "{err}");
        let survey_note = note_for(&[], false, true, false);
        assert!(survey_note.contains("embedding"));
    }
}
