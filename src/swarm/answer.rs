//! What workers may answer. Anything else counts as a failed attempt.

use crate::foreign;
use crate::swarm::plan::{ReturnType, check_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One entry of a list. Items with the same key are the same finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub key: String,
    pub title: String,
    pub detail: String,
    pub location: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    items: Vec<Item>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Judgement {
    Confirmed,
    Rejected,
    Unsure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub verdict: Judgement,
    pub evidence: String,
}

/// The JSON schema for the worker's command line; none for plain text.
pub fn schema(returns: ReturnType) -> Option<Value> {
    let text = json!({"type": "string"});
    let object = |properties: Value| {
        let required: Vec<&String> = properties
            .as_object()
            .into_iter()
            .flatten()
            .map(|p| p.0)
            .collect();
        json!({
            "type": "object",
            "required": required,
            "properties": properties,
            "additionalProperties": false,
        })
    };
    match returns {
        ReturnType::Text => None,
        ReturnType::List => {
            let item =
                object(json!({"key": text, "title": text, "detail": text, "location": text}));
            Some(object(json!({"items": {"type": "array", "items": item}})))
        }
        ReturnType::Verdict => Some(object(json!({
            "verdict": {"type": "string", "enum": ["confirmed", "rejected", "unsure"]},
            "evidence": text,
        }))),
    }
}

/// The same for the prompt, because not every command line takes a schema.
pub(crate) fn instructions(returns: ReturnType) -> &'static str {
    match returns {
        ReturnType::Text => "Answer with the finished result itself, as Markdown.",
        ReturnType::List => {
            "Answer with JSON only, and no other fields:\n\
             {\"items\": [{\"key\": \"...\", \"title\": \"...\", \"detail\": \"...\", \"location\": \"...\"}]}\n\
             An empty list is a good answer when there is nothing. `key` is a short name on one line \
             that anyone who finds the same thing would choose too, such as `src/login.rs: missing check`."
        }
        ReturnType::Verdict => {
            "Answer with JSON only, and no other fields:\n\
             {\"verdict\": \"confirmed\" | \"rejected\" | \"unsure\", \"evidence\": \"...\"}\n\
             `evidence` says what you looked at and what it shows. Say `unsure` when you could not check it."
        }
    }
}

/// Checks an answer and returns the text to store, without hidden characters.
pub fn check(
    returns: ReturnType,
    text: &str,
    structured: Option<&Value>,
) -> Result<String, String> {
    let json = || match structured {
        Some(value) => Ok(value.clone()),
        None => serde_json::from_str(text.trim()).map_err(|_| "it is not JSON".to_string()),
    };
    match returns {
        ReturnType::Text => match (foreign::visible(text).trim(), structured) {
            ("", None) => Err("it is empty".into()),
            ("", Some(value)) => Ok(foreign::visible(&value.to_string())),
            (text, _) => Ok(text.to_string()),
        },
        ReturnType::List => {
            let mut list: List = object(json()?)?;
            for item in &mut list.items {
                for text in [&mut item.title, &mut item.detail, &mut item.location] {
                    *text = foreign::visible(text);
                }
                let key = foreign::visible(&item.key);
                check_name(key.trim()).map_err(|e| format!("key {e}"))?;
                // It becomes a name in our own lines.
                item.key = foreign::line(&key);
            }
            Ok(json!(list).to_string())
        }
        ReturnType::Verdict => {
            let mut verdict: Verdict = object(json()?)?;
            verdict.evidence = foreign::visible(&verdict.evidence);
            if verdict.evidence.trim().is_empty() {
                return Err("a verdict needs evidence".into());
            }
            Ok(json!(verdict).to_string())
        }
    }
}

/// serde also reads a list of values as a struct; only an object is meant here.
fn object<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    if !value.is_object() {
        return Err("it is not a JSON object".into());
    }
    serde_json::from_value(value).map_err(|_| "a field is missing, unknown or wrong".into())
}

/// The items of a stored list answer.
pub(crate) fn items(stored: &str) -> Vec<Item> {
    serde_json::from_str::<List>(stored).map_or_else(|_| Vec::new(), |l| l.items)
}

pub(crate) fn verdict(stored: &str) -> Option<Verdict> {
    serde_json::from_str(stored).ok()
}
