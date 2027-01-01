//! What a sync changed, remembered for uninstall.
//!
//! Dispatch decisions are tied to the exact section and bundled default.
//! Uninstall reads the manifest to know what was created
//! rather than found, which earlier value a setting had, and which backup holds
//! a file's content from before Swarmyard touched it.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const MANIFEST_FILE: &str = "install.json";

/// Claude's keyword setting: missing, or `true`, or `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SwitchValue {
    Absent,
    On,
    Off,
}

/// Where a recorded path is rooted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Area {
    Home,
    State,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileRecord {
    pub(crate) area: Area,
    pub(crate) path: String,
    /// The file was there before Swarmyard wrote it.
    pub(crate) existed: bool,
    /// Hash of the content before the first change, and the backup that holds it.
    pub(crate) before_sha: Option<String>,
    pub(crate) backup: Option<String>,
    /// Hash of what Swarmyard last wrote.
    pub(crate) after_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LinkRecord {
    pub(crate) path: String,
    pub(crate) target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SwitchRecord {
    /// What the setting was before Swarmyard changed it.
    pub(crate) previous: SwitchValue,
    /// What Swarmyard set it to.
    pub(crate) set: SwitchValue,
}

/// Only bundled text and hashes. Never store the user's version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DispatchRecord {
    pub(crate) section_sha: String,
    pub(crate) bundled: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) version: u32,
    pub(crate) binary: String,
    pub(crate) files: Vec<FileRecord>,
    #[serde(default)]
    pub(crate) dispatch: std::collections::BTreeMap<String, DispatchRecord>,
    pub(crate) links: Vec<LinkRecord>,
    /// Folders that did not exist before the first sync (absolute), removed when empty.
    #[serde(default)]
    pub(crate) dirs: Vec<String>,
    /// Swarmyard added Claude's MCP entry (and so removes it).
    pub(crate) claude_mcp: bool,
    pub(crate) ultracode: Option<SwitchRecord>,
    /// The user asked for Claude Code to keep its own "ultracode"; later syncs leave it be.
    #[serde(default)]
    pub(crate) claude_keeps_ultracode: bool,
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Manifest {
    pub(crate) fn parse(data: &[u8]) -> Option<Manifest> {
        serde_json::from_slice::<Manifest>(data)
            .ok()
            .filter(|m| m.version == 1)
    }

    pub(crate) fn render(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec_pretty(self).expect("manifest serializes");
        out.push(b'\n');
        out
    }

    pub(crate) fn file(&self, area: Area, path: &str) -> Option<&FileRecord> {
        self.files.iter().find(|f| f.area == area && f.path == path)
    }

    /// Notes one file written by a sync. The earliest "before" is kept, so the
    /// record always points at the content from before Swarmyard.
    pub(crate) fn record_file(
        &mut self,
        area: Area,
        path: &str,
        before: Option<&[u8]>,
        backup: Option<String>,
        after: &[u8],
    ) {
        let after_sha = sha256_hex(after);
        if let Some(existing) = self
            .files
            .iter_mut()
            .find(|f| f.area == area && f.path == path)
        {
            // Still what the last sync wrote: the old backup is still the original.
            // Anything else was changed by somebody since, and is the new baseline.
            if before.map(sha256_hex).as_deref() == Some(existing.after_sha.as_str()) {
                existing.after_sha = after_sha;
                return;
            }
            self.files.retain(|f| !(f.area == area && f.path == path));
        }
        self.files.push(FileRecord {
            area,
            path: path.to_string(),
            existed: before.is_some(),
            before_sha: before.map(sha256_hex),
            backup,
            after_sha,
        });
    }

    pub(crate) fn record_link(&mut self, path: &str, target: &str) {
        if !self.links.iter().any(|l| l.path == path) {
            self.links.push(LinkRecord {
                path: path.to_string(),
                target: target.to_string(),
            });
        }
    }

    /// The first change of the setting is the one to undo; later ones keep it.
    pub(crate) fn record_switch(&mut self, previous: SwitchValue, set: SwitchValue) {
        match &mut self.ultracode {
            Some(rec) => rec.set = set,
            None => self.ultracode = Some(SwitchRecord { previous, set }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_earliest_before_is_kept() {
        let mut m = Manifest {
            version: 1,
            ..Manifest::default()
        };
        m.record_file(Area::Home, "a", Some(b"v0"), Some("a.bak".into()), b"v1");
        m.record_file(Area::Home, "a", Some(b"v1"), Some("a.2.bak".into()), b"v2");
        let f = m.file(Area::Home, "a").unwrap();
        assert_eq!(f.before_sha.as_deref(), Some(sha256_hex(b"v0").as_str()));
        assert_eq!(f.backup.as_deref(), Some("a.bak"));
        assert_eq!(f.after_sha, sha256_hex(b"v2"));
        // Another tool changed it in between: its version is the new original.
        m.record_file(
            Area::Home,
            "a",
            Some(b"v2 plus theirs"),
            Some("a.3.bak".into()),
            b"v3",
        );
        let f = m.file(Area::Home, "a").unwrap();
        assert_eq!(
            f.before_sha.as_deref(),
            Some(sha256_hex(b"v2 plus theirs").as_str())
        );
        assert_eq!(f.backup.as_deref(), Some("a.3.bak"));
        assert_eq!(m.files.len(), 1);
        m.record_switch(SwitchValue::Absent, SwitchValue::Off);
        m.record_switch(SwitchValue::Off, SwitchValue::On);
        assert_eq!(m.ultracode.as_ref().unwrap().previous, SwitchValue::Absent);
        assert_eq!(Manifest::parse(&m.render()), Some(m));
        assert_eq!(Manifest::parse(b"{\"version\":2}"), None);
        assert_eq!(Manifest::parse(b"nope"), None);
    }
}
