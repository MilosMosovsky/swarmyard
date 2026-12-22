//! Notices that Swarmyard was updated while this process runs.
//!
//! A session keeps the MCP server it started with. After an update that server passes
//! its calls on to the new version (`server::successor`). Where that fails it can meet a config with settings it does not know. The file is fine then, and
//! an agent that "repairs" it takes the user's settings away.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::SystemTime;

pub(crate) const RESTART: &str = "Swarmyard was updated after this session started, so this session cannot read its config any more. Do not edit the config file: it is meant for the new version. Ask the user to restart this session, or to reconnect the swarmyard MCP server in it, and try again";

/// A program file as it was when this process started from it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Program {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    /// An update puts a new file in place, so this changes even for equal sizes.
    inode: u64,
}

impl Program {
    pub(crate) fn at(path: PathBuf) -> Option<Self> {
        let meta = std::fs::metadata(&path).ok()?;
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&meta);
        #[cfg(not(unix))]
        let inode = 0;
        Some(Program {
            modified: meta.modified().ok()?,
            len: meta.len(),
            inode,
            path,
        })
    }

    /// Also when the file is gone: some installers remove the old version.
    pub(crate) fn replaced(&self) -> bool {
        Self::at(self.path.clone()).as_ref() != Some(self)
    }
}

static STARTED: OnceLock<Option<Program>> = OnceLock::new();

/// Remembers the program file. For processes that stay; others never need it.
pub(crate) fn watch() {
    STARTED.get_or_init(|| std::env::current_exe().ok().and_then(Program::at));
}

/// Whether the program was updated since `watch`.
pub(crate) fn is_outdated() -> bool {
    (STARTED.get()).is_some_and(|p| p.as_ref().is_some_and(Program::replaced))
}

/// Where the program of this process is, once another version is there.
pub(crate) fn replaced_program() -> Option<PathBuf> {
    let started = STARTED.get()?.as_ref()?;
    started.replaced().then(|| started.path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_in_its_place_or_none_is_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("swarmyard");
        std::fs::write(&path, "one").unwrap();
        let started = Program::at(path.clone()).unwrap();
        assert!(!started.replaced());

        let new = dir.path().join("new");
        std::fs::write(&new, "two").unwrap();
        std::fs::rename(&new, &path).unwrap();
        assert!(started.replaced());

        let started = Program::at(path.clone()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(started.replaced());
    }
}
