//! Order-preserving JSON object editor that leaves unrelated keys and HTML chars untouched.

use crate::install::InstallError;
use serde::Serialize;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::fmt;

#[derive(Debug, Clone)]
struct Member {
    key: String,
    raw: Box<RawValue>,
}

/// Ordered JSON object preserving key order and raw values of untouched entries.
#[derive(Debug, Clone, Default)]
pub(crate) struct JsonObject(Vec<Member>);

impl<'de> serde::Deserialize<'de> for JsonObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ObjectVisitor;

        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = JsonObject;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut members = Vec::new();
                while let Some((key, raw)) = map.next_entry::<String, Box<RawValue>>()? {
                    if members.iter().any(|m: &Member| m.key == key) {
                        return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
                    }
                    members.push(Member { key, raw });
                }
                Ok(JsonObject(members))
            }
        }

        deserializer.deserialize_map(ObjectVisitor)
    }
}

pub(crate) fn parse_object(data: &[u8]) -> Result<JsonObject, InstallError> {
    if data.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(JsonObject::default());
    }
    serde_json::from_slice::<JsonObject>(data).map_err(|e| InstallError::Message(e.to_string()))
}

pub(crate) fn marshal_plain<T: Serialize>(value: &T) -> Result<Box<RawValue>, InstallError> {
    let json = serde_json::to_string(value).map_err(|e| InstallError::Message(e.to_string()))?;
    RawValue::from_string(json).map_err(|e| InstallError::Message(e.to_string()))
}

impl JsonObject {
    pub(crate) fn get(&self, key: &str) -> Option<&RawValue> {
        self.0.iter().find(|m| m.key == key).map(|m| m.raw.as_ref())
    }

    pub(crate) fn set(&mut self, key: &str, raw: Box<RawValue>) {
        if let Some(m) = self.0.iter_mut().find(|m| m.key == key) {
            m.raw = raw;
        } else {
            self.0.push(Member {
                key: key.to_string(),
                raw,
            });
        }
    }

    pub(crate) fn remove(&mut self, key: &str) -> bool {
        let before = self.0.len();
        self.0.retain(|m| m.key != key);
        self.0.len() != before
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|m| m.key.as_str())
    }

    /// Renders the object as compact JSON without re-encoding untouched values.
    pub(crate) fn to_raw_value(&self) -> Result<Box<RawValue>, InstallError> {
        let mut s = String::from("{");
        for (i, m) in self.0.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            let key =
                serde_json::to_string(&m.key).map_err(|e| InstallError::Message(e.to_string()))?;
            s.push_str(&key);
            s.push(':');
            s.push_str(m.raw.get());
        }
        s.push('}');
        RawValue::from_string(s).map_err(|e| InstallError::Message(e.to_string()))
    }

    pub(crate) fn child(&self, key: &str) -> Result<JsonObject, InstallError> {
        let Some(raw) = self.get(key) else {
            return Ok(JsonObject::default());
        };
        parse_object(raw.get().as_bytes())
            .map_err(|e| InstallError::Message(format!("parse {key}: {e}")))
    }

    pub(crate) fn array(&self, key: &str) -> Result<Vec<Box<RawValue>>, InstallError> {
        let Some(raw) = self.get(key) else {
            return Ok(Vec::new());
        };
        serde_json::from_str::<Vec<Box<RawValue>>>(raw.get())
            .map_err(|_| InstallError::Message(format!("{key} must be an array")))
    }

    pub(crate) fn render(&self) -> Result<Vec<u8>, InstallError> {
        let compact = self.to_raw_value()?;
        let mut out = indent_json(compact.get());
        out.push(b'\n');
        Ok(out)
    }
}

/// Formats valid JSON with 2-space indentation while keeping `{}` and `[]` inline
/// and leaving string contents (including `<`, `>`, `&`) untouched.
fn indent_json(src: &str) -> Vec<u8> {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 2);
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            out.push(b);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => {}
            b'"' => {
                in_string = true;
                out.push(b'"');
            }
            b'{' | b'[' => {
                out.push(b);
                let closer = if b == b'{' { b'}' } else { b']' };
                let next_non_ws = bytes[i + 1..]
                    .iter()
                    .copied()
                    .find(|c| !c.is_ascii_whitespace());
                if next_non_ws != Some(closer) {
                    depth += 1;
                    out.push(b'\n');
                    push_indent(&mut out, depth);
                }
            }
            b'}' | b']' => {
                let empty_pair = (b == b'}' && out.last() == Some(&b'{'))
                    || (b == b']' && out.last() == Some(&b'['));
                if !empty_pair {
                    depth = depth.saturating_sub(1);
                    out.push(b'\n');
                    push_indent(&mut out, depth);
                }
                out.push(b);
            }
            b':' => {
                out.extend_from_slice(b": ");
            }
            b',' => {
                out.extend_from_slice(b",\n");
                push_indent(&mut out, depth);
            }
            _ => out.push(b),
        }
    }
    out
}

fn push_indent(out: &mut Vec<u8>, depth: usize) {
    for _ in 0..depth {
        out.extend_from_slice(b"  ");
    }
}
