//! The one safe way to call git in a folder that a worker may have changed.
//!
//! Git runs programs named in configuration files and in hooks, and it finds
//! its repository through a small `.git` file. A worker can write to some of
//! these, so plain `git` would run a worker's code outside every sandbox.
//! [`Git`] names the repository itself, runs no hooks and no configured
//! programs, ignores inherited `GIT_*` variables, and refuses when the
//! worktree no longer points to its repository. It never uses the network.
//!
//! Filters are off too, also harmless ones: with Git LFS, files appear as
//! pointers, and a new file is stored as it is.

use crate::supervise::{self, Chunk};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Long enough for a checkout of a very large repository. Without a limit, a
/// named pipe in place of a `.gitignore` would block us forever.
const LIMIT: Duration = Duration::from_secs(600);

/// These show differences, which can run a program per file type.
const SHOWS_DIFF: &[&str] = &[
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "log",
    "show",
];

/// Everything else the engine needs. Nothing here talks to another machine,
/// and what is missing is missing on purpose.
const ALLOWED: &[&str] = &[
    "add",
    "branch",
    "cat-file",
    "check-attr",
    "check-ignore",
    "checkout",
    "cherry-pick",
    "clean",
    "commit",
    "commit-tree",
    "for-each-ref",
    "hash-object",
    "ls-files",
    "ls-tree",
    "merge",
    "merge-base",
    "merge-tree",
    "read-tree",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "rm",
    "show-ref",
    "status",
    "symbolic-ref",
    "update-index",
    "update-ref",
    "worktree",
    "write-tree",
];

/// Settings that win over every configuration file.
const FIXED: &[(&str, &str)] = &[
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("core.alternateRefsCommand", ""),
    ("core.askPass", ""),
    ("credential.helper", ""),
    ("commit.gpgSign", "false"),
    ("tag.gpgSign", "false"),
    ("log.showSignature", "false"),
    ("merge.verifySignatures", "false"),
    // Otherwise git looks into repositories a worker created below its folder.
    ("submodule.recurse", "false"),
    ("diff.ignoreSubmodules", "all"),
    ("status.submoduleSummary", "false"),
    // No clean-up of the user's repository in the background.
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("rerere.enabled", "false"),
    ("worktree.useRelativePaths", "false"),
    // Files exactly as they are stored, and all of them.
    ("core.autocrlf", "false"),
    ("core.eol", "lf"),
    ("core.safecrlf", "false"),
    ("core.sparseCheckout", "false"),
    // Would write a second index file into the user's repository.
    ("core.splitIndex", "false"),
    // Names as they are, unless they contain control characters.
    ("core.quotePath", "false"),
    ("color.ui", "false"),
];

/// Git's own text merge, in place of a configured program. An empty command
/// would silently drop the other side.
const TEXT_MERGE: &str = "git merge-file --marker-size=%L -L ours -L base -L theirs %A %O %B";

/// What we keep of the user's global configuration: who they are, and which
/// files they never want in a commit.
const PERSONAL: &str = r"^(user\.(name|email)|core\.excludesfile)$";

#[derive(Debug, Error)]
pub enum GitError {
    #[error("run git: {0}")]
    Io(#[from] io::Error),
    #[error("git {command}: {message}")]
    Failed {
        command: String,
        /// `merge` reports a conflict with 1, `diff --no-index` a difference.
        code: Option<i32>,
        message: String,
    },
    /// The folder is no longer connected to its repository as it was.
    #[error("{0}")]
    Moved(String),
    #[error("Swarmyard does not run `git {0}`")]
    Refused(String),
}

/// One repository and one folder of its files.
#[derive(Debug, Clone)]
pub struct Git {
    git_dir: PathBuf,
    common_dir: PathBuf,
    work_tree: PathBuf,
    index: Option<PathBuf>,
    /// The folder has no link to the repository. See [`Git::for_folder`].
    plain: bool,
    personal: Vec<(String, String)>,
    /// See [`Git::read_once`].
    names: Option<Vec<String>>,
    limit: Duration,
}

impl Git {
    /// `git_dir` is the folder's own git directory: `.git` in a normal checkout
    /// and `.git/worktrees/<name>` for a worktree.
    pub fn at(git_dir: &Path, work_tree: &Path) -> Result<Self, GitError> {
        let moved = |what: &Path, e: io::Error| {
            GitError::Moved(format!("cannot open {}: {e}", what.display()))
        };
        let git_dir = fs::canonicalize(git_dir).map_err(|e| moved(git_dir, e))?;
        let work_tree = fs::canonicalize(work_tree).map_err(|e| moved(work_tree, e))?;
        let mut git = Self {
            common_dir: common_dir(&git_dir),
            git_dir,
            work_tree,
            index: None,
            plain: false,
            personal: Vec::new(),
            names: None,
            limit: LIMIT,
        };
        git.verify()?;
        git.personal = git.read_personal()?;
        Ok(git)
    }

    /// Finds the repository of `dir` as plain git does. Only for a folder no
    /// worker has touched, such as the user's own checkout.
    pub fn discover(dir: &Path) -> Result<Self, GitError> {
        let mut cmd = base_command();
        cmd.current_dir(dir)
            .args(["rev-parse", "--absolute-git-dir", "--show-toplevel"]);
        let out = text(finish(cmd, "rev-parse", &[], LIMIT)?);
        let Some((git_dir, work_tree)) = out.split_once('\n') else {
            return Err(GitError::Moved(format!(
                "{} has no checked-out files",
                dir.display()
            )));
        };
        Self::at(Path::new(git_dir), Path::new(work_tree))
    }

    /// Creates an empty repository in `dir`.
    pub fn init(dir: &Path) -> Result<Self, GitError> {
        let mut cmd = base_command();
        cmd.current_dir(dir)
            .args(["init", "--quiet", "--template=", "."]);
        finish(cmd, "init", &[], LIMIT)?;
        Self::at(&dir.join(".git"), dir)
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    pub fn work_tree(&self) -> &Path {
        &self.work_tree
    }

    /// For several commands in a row: reads the repository's configuration now
    /// and not before each of them. Only where no worker can change it.
    pub fn read_once(mut self) -> Result<Self, GitError> {
        self.names = Some(self.config_names()?);
        Ok(self)
    }

    /// The same repository with another index file, to record a state without
    /// touching what the user has staged.
    pub fn with_index(&self, index: &Path) -> Self {
        Self {
            index: Some(index.to_path_buf()),
            ..self.clone()
        }
    }

    /// The same repository for a folder that is no checkout of its own. Nothing
    /// in it says where the repository is, so whoever works there cannot use git
    /// and cannot lead ours astray. `index` belongs outside the folder.
    pub fn for_folder(&self, folder: &Path, index: &Path) -> Result<Self, GitError> {
        let git = Self {
            work_tree: folder.to_path_buf(),
            index: Some(index.to_path_buf()),
            plain: true,
            ..self.clone()
        };
        git.verify()?;
        Ok(git)
    }

    /// Runs one git command in the work tree and returns what it printed.
    pub fn run(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        self.run_with_input(args, &[])
    }

    /// Like `run`, as text without the final line break.
    pub fn text(&self, args: &[&str]) -> Result<String, GitError> {
        self.run(args).map(text)
    }

    pub fn run_with_input(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>, GitError> {
        let (sub, rest) = args.split_first().unwrap_or((&"", &[]));
        let shows_diff = SHOWS_DIFF.contains(sub);
        if !shows_diff && !ALLOWED.contains(sub) {
            return Err(GitError::Refused((*sub).to_string()));
        }
        self.verify()?;
        let settings = match &self.names {
            Some(names) => self.settings(names),
            None => self.settings(&self.config_names()?),
        };
        let mut cmd = self.command(&settings);
        cmd.arg(sub);
        if shows_diff {
            cmd.args(["--no-ext-diff", "--no-textconv"]);
        }
        cmd.args(rest);
        finish(cmd, sub, input, self.limit)
    }

    /// Checks out `commit` in the new folder `path`, on a new branch or on none.
    pub fn add_worktree(
        &self,
        path: &Path,
        commit: &str,
        new_branch: Option<&str>,
    ) -> Result<Self, GitError> {
        let text = utf8(path)?;
        if [commit, new_branch.unwrap_or("x")]
            .iter()
            .any(|name| name.is_empty() || name.starts_with('-'))
        {
            return Err(GitError::Refused(format!("worktree add {commit:?}")));
        }
        let mut args = vec!["worktree", "add", "--quiet"];
        match new_branch {
            Some(branch) => args.extend(["-b", branch]),
            None => args.push("--detach"),
        }
        args.extend([text, commit]);
        self.run(&args)?;
        // Nobody has worked in it yet, so what it says about itself is true.
        Self::at(&linked_git_dir(path)?, path)
    }

    /// Deletes a worktree with everything in it, also one whose `.git` file a
    /// worker changed. Its branch stays. Refuses any other folder.
    pub fn remove_worktree(&self, path: &Path) -> Result<(), GitError> {
        let args = ["worktree", "remove", "--force", utf8(path)?];
        let (own, link) = self
            .registered(path)
            .ok_or_else(|| GitError::Moved(format!("{} is no worktree of it", path.display())))?;
        if let Err(e) = self.run(&args) {
            Self::reconnect(&own, &link).ok_or(e)?;
            self.run(&args)?;
        }
        Ok(())
    }

    /// What the repository knows about the worktree at `path`, which may be gone:
    /// the folder it keeps for it, and the place of its `.git` file.
    fn registered(&self, path: &Path) -> Option<(PathBuf, PathBuf)> {
        let parent = fs::canonicalize(path.parent()?).ok()?;
        let link = parent.join(path.file_name()?).join(".git");
        let own = fs::read_dir(self.common_dir.join("worktrees"))
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|dir| read_small(&dir.join("gitdir")).is_ok_and(|to| Path::new(&to) == link))?;
        Some((own, link))
    }

    /// Restores the `.git` file of a worktree that the repository still knows.
    /// `git worktree prune` would also forget other worktrees of the user.
    fn reconnect(own: &Path, link: &Path) -> Option<()> {
        match fs::symlink_metadata(link) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(link).ok()?,
            Ok(_) => fs::remove_file(link).ok()?,
            Err(_) => {}
        }
        fs::write(link, format!("gitdir: {}\n", own.display())).ok()
    }

    /// The folder and the repository must still point at each other.
    fn verify(&self) -> Result<(), GitError> {
        let moved = |what: &str| {
            GitError::Moved(format!(
                "{} is no longer connected to its repository: {what}",
                self.work_tree.display()
            ))
        };
        if self.plain {
            let real = fs::symlink_metadata(&self.work_tree).is_ok_and(|m| m.is_dir());
            return real.then_some(()).ok_or_else(|| moved("it is gone"));
        }
        let link = self.work_tree.join(".git");
        let meta = fs::symlink_metadata(&link).map_err(|_| moved(".git is missing"))?;
        let target = if meta.is_file() {
            linked_git_dir(&self.work_tree)?
        } else {
            fs::canonicalize(&link).map_err(|_| moved(".git cannot be read"))?
        };
        if target != self.git_dir {
            return Err(moved(".git was changed"));
        }
        if self.common_dir != self.git_dir {
            let common = read_small(&self.git_dir.join("commondir"))
                .ok()
                .and_then(|p| fs::canonicalize(self.git_dir.join(p)).ok());
            if common.as_ref() != Some(&self.common_dir) {
                return Err(moved("commondir was changed"));
            }
            let back = read_small(&self.git_dir.join("gitdir"))
                .ok()
                .map(|p| self.git_dir.join(p))
                .and_then(|p| fs::canonicalize(p.parent()?).ok());
            if back.as_ref() != Some(&self.work_tree) {
                return Err(moved("gitdir was changed"));
            }
        }
        Ok(())
    }

    fn command(&self, settings: &[(String, String)]) -> Command {
        let mut cmd = base_command();
        cmd.current_dir(&self.work_tree)
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_COMMON_DIR", &self.common_dir)
            .env("GIT_WORK_TREE", &self.work_tree);
        if let Some(index) = &self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        set_config(&mut cmd, settings);
        cmd
    }

    /// The names of all settings the repository's own files contain.
    fn config_names(&self) -> Result<Vec<String>, GitError> {
        let mut cmd = self.command(&[]);
        cmd.args(["config", "--list", "--name-only", "-z"]);
        let out = finish(cmd, "config", &[], self.limit)?;
        Ok(out
            .split(|&b| b == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect())
    }

    /// Turns off every program the repository's configuration names.
    fn settings(&self, names: &[String]) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut set = |key: String, value: &str| out.push((key, value.to_string()));
        for (key, value) in &self.personal {
            if !names.contains(key) {
                set(key.clone(), value);
            }
        }
        // Git refuses to commit without a name.
        for (key, value) in [
            ("user.name", "Swarmyard"),
            ("user.email", "swarmyard@localhost"),
        ] {
            if !names.iter().any(|n| n == key) && !self.personal.iter().any(|(k, _)| k == key) {
                set(key.into(), value);
            }
        }
        for name in names {
            let Some((section, rest)) = name.split_once('.') else {
                continue;
            };
            let Some((driver, key)) = rest.rsplit_once('.') else {
                continue;
            };
            match (section, key) {
                ("hook", _) => set(format!("hook.{driver}.enabled"), "false"),
                ("filter", _) => {
                    for key in ["clean", "smudge", "process"] {
                        set(format!("filter.{driver}.{key}"), "");
                    }
                    set(format!("filter.{driver}.required"), "false");
                }
                ("merge", "driver") => set(name.clone(), TEXT_MERGE),
                _ => {}
            }
        }
        for (key, value) in FIXED {
            set((*key).to_string(), value);
        }
        out
    }

    fn read_personal(&self) -> Result<Vec<(String, String)>, GitError> {
        // Tests must not depend on who runs them.
        let file = match std::env::var_os("GIT_CONFIG_GLOBAL") {
            None if cfg!(test) => Some(OsString::from("/dev/null")),
            file => file,
        };
        let mut cmd = self.command(&[]);
        match file {
            Some(file) => cmd.env("GIT_CONFIG_GLOBAL", file),
            None => cmd.env_remove("GIT_CONFIG_GLOBAL"),
        };
        cmd.args(["config", "--global", "--includes", "-z", "--get-regexp"])
            .arg(PERSONAL);
        let out = match finish(cmd, "config", &[], self.limit) {
            Ok(out) => out,
            // Nothing found, or no such file.
            Err(GitError::Failed { .. }) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(out
            .split(|&b| b == 0)
            .filter_map(|entry| {
                let entry = String::from_utf8_lossy(entry);
                let (key, value) = entry.split_once('\n')?;
                Some((key.to_string(), value.to_string()))
            })
            .collect())
    }
}

/// Git without anything inherited: no `GIT_*` variables, no configuration of
/// the machine or the user, no questions, no network.
fn base_command() -> Command {
    let mut cmd = Command::new("git");
    // Passing on what we looked at, instead of removing what we saw: a variable
    // that is set in between would get through.
    cmd.env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("GIT_")));
    cmd.envs([
        ("LC_ALL", "C"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_EDITOR", "true"),
        ("GIT_SEQUENCE_EDITOR", "true"),
        ("GIT_PAGER", "cat"),
        // A list of allowed protocols with nothing in it.
        ("GIT_ALLOW_PROTOCOL", ""),
        ("GIT_NO_LAZY_FETCH", "1"),
        // `status` would otherwise write to the user's index.
        ("GIT_OPTIONAL_LOCKS", "0"),
    ]);
    cmd
}

/// Through the environment, because a name may contain `=`, and so that the
/// git commands started by git get the same.
fn set_config(cmd: &mut Command, settings: &[(String, String)]) {
    cmd.env("GIT_CONFIG_COUNT", settings.len().to_string());
    for (i, (key, value)) in settings.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
            .env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }
}

fn finish(cmd: Command, sub: &str, input: &[u8], limit: Duration) -> Result<Vec<u8>, GitError> {
    let failed = |code, message: String| GitError::Failed {
        command: sub.to_string(),
        code,
        message,
    };
    let Some(out) = output_within(cmd, input, limit)? else {
        return Err(failed(
            None,
            format!("not finished after {} seconds", limit.as_secs()),
        ));
    };
    if out.status.success() {
        return Ok(out.stdout);
    }
    // `merge` explains a conflict on stdout.
    let said = [&out.stderr, &out.stdout]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| out.status.to_string());
    Err(failed(out.status.code(), said))
}

/// `None` when the time is over.
pub(crate) fn output_within(
    mut cmd: Command,
    input: &[u8],
    limit: Duration,
) -> io::Result<Option<Output>> {
    cmd.stdin(if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0);
    let until = Instant::now() + limit;
    let mut child = supervise::spawn(&mut cmd)?;
    if let Some(mut stdin) = child.stdin.take() {
        let input = input.to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let output = supervise::read_output(&mut child);
    loop {
        match output.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Chunk::Out(bytes)) => stdout.extend(bytes),
            Ok(Chunk::Err(bytes)) => stderr.extend(bytes),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                // SAFETY: a plain signal to a group whose leader is not collected yet.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                child.wait()?;
                return Ok(None);
            }
        }
    }
    Ok(Some(Output {
        status: child.wait()?,
        stdout,
        stderr,
    }))
}

/// The repository behind a git directory. Git keeps those of worktrees in
/// `<repository>/worktrees/<name>`. The path decides, not the `commondir` file
/// in there: some sandboxes let a worker write to it.
fn common_dir(git_dir: &Path) -> PathBuf {
    let parent = git_dir.parent();
    match parent.and_then(Path::parent) {
        Some(common)
            if parent.is_some_and(|p| p.ends_with("worktrees"))
                && common.join("objects").is_dir() =>
        {
            common.to_path_buf()
        }
        _ => git_dir.to_path_buf(),
    }
}

/// Where the `.git` file of a worktree points.
fn linked_git_dir(work_tree: &Path) -> Result<PathBuf, GitError> {
    let file = work_tree.join(".git");
    let target = read_small(&file)
        .ok()
        .and_then(|text| Some(text.strip_prefix("gitdir: ")?.to_string()))
        .and_then(|target| fs::canonicalize(work_tree.join(target)).ok());
    target.ok_or_else(|| GitError::Moved(format!("{} does not name a repository", file.display())))
}

/// One line from one of git's own small files.
fn read_small(path: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut text = String::new();
    fs::File::open(path)?.take(8192).read_to_string(&mut text)?;
    Ok(text.trim_end_matches(['\n', '\r']).to_string())
}

fn utf8(path: &Path) -> Result<&str, GitError> {
    path.to_str()
        .filter(|p| p.starts_with('/'))
        .ok_or_else(|| GitError::Refused(format!("worktree at {}", path.display())))
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes)
        .trim_end_matches('\n')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::test_support::ProcessGuard;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A repository, a worktree a worker had, and a program that must not run.
    struct Scene {
        dir: tempfile::TempDir,
        repo: Git,
        tree: Git,
    }

    impl Scene {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let main = dir.path().join("main");
            fs::create_dir(&main).unwrap();
            let evil = dir.path().join("evil");
            fs::write(
                &evil,
                format!(
                    "#!/bin/sh\necho ran >> '{}/marker'\ncat\n",
                    dir.path().display()
                ),
            )
            .unwrap();
            fs::set_permissions(&evil, fs::Permissions::from_mode(0o755)).unwrap();
            let repo = Git::init(&main).unwrap();
            fs::write(main.join("a.txt"), "one\n").unwrap();
            repo.run(&["add", "-A"]).unwrap();
            repo.run(&["commit", "-qm", "base"]).unwrap();
            let tree = repo
                .add_worktree(&dir.path().join("tree"), "HEAD", Some("work"))
                .unwrap();
            Self { dir, repo, tree }
        }

        fn evil(&self) -> String {
            self.dir.path().join("evil").display().to_string()
        }

        fn write(&self, name: &str, content: &str) {
            let path = self.tree.work_tree().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        /// What an ordinary git command does here; its own failure is fine.
        fn plain(&self, args: &[&str]) {
            let mut cmd = Command::new("git");
            cmd.current_dir(self.tree.work_tree())
                .args(args)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "x")
                .env("GIT_AUTHOR_EMAIL", "x@localhost")
                .env("GIT_COMMITTER_NAME", "x")
                .env("GIT_COMMITTER_EMAIL", "x@localhost")
                .output()
                .unwrap();
        }

        /// Changes the configuration of the whole repository.
        fn config(&self, key: &str, value: &str) {
            self.plain(&["config", key, value]);
        }

        fn ran(&self) -> bool {
            fs::remove_file(self.dir.path().join("marker")).is_ok()
        }

        /// The trap works with plain git, and stays shut with ours.
        fn assert_safe(&self, plain: &[&str], ours: &[&[&str]]) {
            for args in ours {
                let out = self.tree.run(args);
                assert!(!self.ran(), "{args:?} ran a worker's program");
                out.unwrap_or_else(|e| panic!("{args:?}: {e}"));
            }
            self.plain(plain);
            assert!(self.ran(), "the trap does not work with git {plain:?}");
        }
    }

    const STAGE_AND_COMMIT: &[&[&str]] = &[
        &["status", "--porcelain"],
        &["add", "-A"],
        &["diff", "--cached", "HEAD"],
        &["commit", "-qm", "work"],
        &["log", "-p"],
        &["diff", "HEAD~1"],
    ];

    #[test]
    fn a_changed_hook_in_a_tracked_folder_does_not_run() {
        let s = Scene::new();
        s.config("core.hooksPath", ".husky");
        for hook in ["pre-commit", "post-commit", "commit-msg", "post-checkout"] {
            s.write(&format!(".husky/{hook}"), "");
            let path = s.tree.work_tree().join(".husky").join(hook);
            fs::copy(s.evil(), path).unwrap();
        }
        s.assert_safe(&["commit", "--allow-empty", "-qm", "x"], STAGE_AND_COMMIT);
        // A new worktree would run the hook the branch now contains.
        let next = s.dir.path().join("next");
        s.config("core.hooksPath", &format!("{}/.husky", next.display()));
        s.repo.add_worktree(&next, "work", None).unwrap();
        assert!(next.join(".husky/post-checkout").is_file() && !s.ran());
        let control = s.dir.path().join("control");
        s.config("core.hooksPath", &format!("{}/.husky", next.display()));
        s.plain(&["worktree", "add", "--detach", control.to_str().unwrap()]);
        assert!(s.ran());
    }

    #[test]
    fn hooks_named_in_the_configuration_do_not_run() {
        let s = Scene::new();
        s.config("hook.own.command", &s.evil());
        s.config("hook.own.event", "pre-commit");
        s.write("b.txt", "b\n");
        for args in STAGE_AND_COMMIT {
            s.tree.run(args).unwrap();
        }
        assert!(!s.ran());
        s.plain(&["commit", "--allow-empty", "-qm", "x"]);
        // Git knows these since 2.54.
        let version = String::from_utf8(
            Command::new("git")
                .arg("--version")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let minor: u32 = version
            .split(['.', ' '])
            .nth(3)
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        assert!(s.ran() || minor < 54, "{version}");
    }

    #[test]
    fn programs_named_in_the_configuration_do_not_run() {
        for (key, plain) in [
            ("core.fsmonitor", ["status", "-s"].as_slice()),
            ("filter.own.clean", &["add", "-A"]),
            ("filter.own.process", &["add", "-A"]),
            ("diff.own.command", &["diff", "HEAD"]),
            ("diff.own.textconv", &["diff", "HEAD"]),
            ("diff.external", &["diff", "HEAD"]),
        ] {
            let s = Scene::new();
            s.config(key, &s.evil());
            if key.starts_with("filter.") {
                s.config("filter.own.required", "true");
            }
            s.write(".gitattributes", "*.txt filter=own diff=own\n");
            s.write("a.txt", "two\n");
            s.plain(plain);
            assert!(s.ran(), "the trap {key} does not work");
            s.plain(&["reset", "-q"]);
            s.ran();
            s.write("a.txt", "three\n");
            for args in STAGE_AND_COMMIT {
                let out = s.tree.run(args).unwrap_or_else(|e| panic!("{key}: {e}"));
                assert!(!s.ran(), "{args:?} ran {key}");
                if args[0] == "diff" {
                    assert!(String::from_utf8_lossy(&out).contains("+three"), "{key}");
                }
            }
            assert_eq!(s.tree.text(&["show", "HEAD:a.txt"]).unwrap(), "three");
        }
    }

    #[test]
    fn signing_does_not_run_a_program() {
        let s = Scene::new();
        s.config("commit.gpgSign", "true");
        s.config("gpg.program", &s.evil());
        s.assert_safe(
            &["commit", "--allow-empty", "-qm", "x"],
            &[&["commit", "--allow-empty", "-qm", "work"]],
        );
    }

    #[test]
    fn a_configured_merge_program_is_replaced_by_the_text_merge() {
        let s = Scene::new();
        s.config("merge.own.driver", &s.evil());
        s.write(".gitattributes", "*.txt merge=own\n");
        let base = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        s.write("a.txt", base);
        let commit = |content: &str| {
            s.write("a.txt", content);
            s.tree.run(&["add", "-A"]).unwrap();
            s.tree.run(&["commit", "-qm", "x"]).unwrap();
        };
        commit(base);
        s.tree.run(&["branch", "before"]).unwrap();
        commit(&base.replace('1', "ours"));
        s.tree
            .run(&["checkout", "-q", "-b", "theirs", "before"])
            .unwrap();
        commit(&base.replace('9', "theirs"));
        s.tree
            .run(&["checkout", "-q", "-b", "clash", "before"])
            .unwrap();
        commit(&base.replace('1', "clash"));
        s.tree.run(&["checkout", "-q", "work"]).unwrap();

        s.tree.run(&["merge", "-q", "--no-edit", "theirs"]).unwrap();
        let merged = fs::read_to_string(s.tree.work_tree().join("a.txt")).unwrap();
        assert!(merged.starts_with("ours\n2") && merged.ends_with("8\ntheirs\n"));

        let err = s
            .tree
            .run(&["merge", "-q", "--no-edit", "clash"])
            .unwrap_err();
        assert!(
            matches!(&err, GitError::Failed { code: Some(1), message, .. } if message.contains("a.txt")),
            "{err}"
        );
        assert_eq!(
            s.tree
                .text(&["diff", "--name-only", "--diff-filter=U"])
                .unwrap(),
            "a.txt"
        );
        s.tree.run(&["merge", "--abort"]).unwrap();
        assert_eq!(s.tree.text(&["status", "--porcelain"]).unwrap(), "");
        assert!(!s.ran());
        s.plain(&["merge", "-q", "--no-edit", "clash"]);
        assert!(s.ran());
    }

    /// A repository of the worker's own, with a program in its configuration.
    fn own_repository(s: &Scene, at: &Path) {
        fs::create_dir_all(at).unwrap();
        let own = Git::init(at).unwrap();
        fs::write(at.join("x"), "x\n").unwrap();
        own.run(&["add", "-A"]).unwrap();
        own.run(&["commit", "-qm", "x"]).unwrap();
        let config = at.join(".git/config");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(config, format!("{text}[core]\nfsmonitor = {}\n", s.evil())).unwrap();
    }

    #[test]
    fn a_worktree_that_points_elsewhere_is_refused() {
        type Change = fn(&Scene, &Path);
        let changes: [(&str, Change); 5] = [
            ("another repository", |_, link| {
                fs::write(link, "gitdir: own/.git\n").unwrap();
            }),
            ("a folder", |s, link| {
                fs::remove_file(link).unwrap();
                fs::rename(s.tree.work_tree().join("own/.git"), link).unwrap();
            }),
            ("a symbolic link", |s, link| {
                fs::remove_file(link).unwrap();
                symlink(s.tree.work_tree().join("own/.git"), link).unwrap();
            }),
            ("a link to a file that looks right", |s, link| {
                let copy = s.tree.work_tree().join("copy");
                fs::rename(link, &copy).unwrap();
                symlink(copy, link).unwrap();
            }),
            ("nothing", |_, link| fs::remove_file(link).unwrap()),
        ];
        for (name, change) in changes {
            let s = Scene::new();
            own_repository(&s, &s.tree.work_tree().join("own"));
            change(&s, &s.tree.work_tree().join(".git"));
            let err = s.tree.run(&["status"]).expect_err(name);
            assert!(matches!(err, GitError::Moved(_)), "{name}: {err}");
            assert!(Git::at(s.tree.git_dir(), s.tree.work_tree()).is_err());
            assert!(!s.ran(), "{name}");
            if name == "another repository" || name.starts_with("a symbolic") || name == "a folder"
            {
                s.plain(&["status"]);
                assert!(s.ran(), "the trap {name} does not work");
            }
        }
    }

    #[test]
    fn a_worktree_with_a_changed_pointer_can_still_be_removed() {
        for how in ["rewritten", "missing", "a folder", "a link"] {
            let s = Scene::new();
            let other = s.dir.path().join("other");
            s.repo.add_worktree(&other, "HEAD", None).unwrap();
            let own = s.dir.path().join("own");
            own_repository(&s, &own);
            let tree = s.tree.work_tree();
            let link = tree.join(".git");
            fs::remove_file(&link).unwrap();
            match how {
                "rewritten" => fs::write(&link, format!("gitdir: {}/.git\n", own.display())),
                "a folder" => fs::create_dir(&link),
                "a link" => symlink(own.join(".git"), &link),
                _ => Ok(()),
            }
            .unwrap();
            // Another worktree is away for now, such as on a disk that is not
            // connected. It must not be forgotten.
            fs::rename(&other, s.dir.path().join("away")).unwrap();

            s.repo
                .remove_worktree(tree)
                .unwrap_or_else(|e| panic!("{how}: {e}"));
            assert!(!tree.exists() && own.join(".git/config").exists(), "{how}");
            let list = s.repo.text(&["worktree", "list", "--porcelain"]).unwrap();
            assert!(list.contains("/other") && !list.contains("/tree"), "{how}");
            assert!(
                s.repo.run(&["rev-parse", "work"]).is_ok(),
                "the branch stays"
            );
            assert!(!s.ran(), "{how}");
        }
        let s = Scene::new();
        let foreign = s.dir.path().join("foreign");
        own_repository(&s, &foreign);
        assert!(s.repo.remove_worktree(&foreign).is_err());
        assert!(s.repo.remove_worktree(s.repo.work_tree()).is_err());
        assert!(foreign.join("x").exists() && s.repo.work_tree().join("a.txt").exists());
    }

    #[test]
    fn changed_files_in_the_git_directory_are_refused() {
        for name in ["commondir", "gitdir"] {
            let s = Scene::new();
            let own = s.dir.path().join("own");
            own_repository(&s, &own);
            let file = s.tree.git_dir().join(name);
            fs::write(&file, format!("{}/.git\n", own.display())).unwrap();
            let err = s.tree.run(&["status"]).unwrap_err();
            assert!(matches!(err, GitError::Moved(_)), "{name}: {err}");
            assert!(Git::at(s.tree.git_dir(), s.tree.work_tree()).is_err());
            assert!(!s.ran());
            if name == "commondir" {
                s.plain(&["status"]);
                assert!(s.ran(), "the trap {name} does not work");
            }
            fs::remove_file(&file).unwrap();
            assert!(s.tree.run(&["status"]).is_err(), "{name} missing");
        }
    }

    #[test]
    fn the_worktrees_own_configuration_runs_nothing() {
        let s = Scene::new();
        s.config("extensions.worktreeConfig", "true");
        fs::write(
            s.tree.git_dir().join("config.worktree"),
            format!(
                "[core]\nfsmonitor = {0}\nworktree = /\n[filter \"own\"]\nclean = {0}\n",
                s.evil()
            ),
        )
        .unwrap();
        s.write(".gitattributes", "*.txt filter=own\n");
        s.write("a.txt", "two\n");
        s.assert_safe(&["status"], STAGE_AND_COMMIT);
        assert_eq!(s.tree.text(&["show", "HEAD:a.txt"]).unwrap(), "two");
    }

    #[test]
    fn a_repository_inside_the_worktree_runs_nothing() {
        let s = Scene::new();
        own_repository(&s, &s.tree.work_tree().join("own"));
        s.tree.run(&["add", "-A"]).unwrap();
        fs::write(s.tree.work_tree().join("own/x"), "changed\n").unwrap();
        s.assert_safe(&["status"], STAGE_AND_COMMIT);
        assert_eq!(s.tree.text(&["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn inherited_variables_do_not_count() {
        let mut guard = ProcessGuard::acquire();
        guard.clear_git_env();
        let s = Scene::new();
        let external = tempfile::tempdir().unwrap();
        guard.set_env("GIT_DIR", external.path());
        guard.set_env("GIT_WORK_TREE", external.path());
        guard.set_env("GIT_INDEX_FILE", external.path().join("index"));
        guard.set_env("GIT_EXTERNAL_DIFF", s.evil());
        guard.set_env("GIT_EDITOR", s.evil());
        guard.set_env("GIT_CONFIG_COUNT", "1");
        guard.set_env("GIT_CONFIG_KEY_0", "core.fsmonitor");
        guard.set_env("GIT_CONFIG_VALUE_0", s.evil());
        s.write("a.txt", "two\n");
        for args in STAGE_AND_COMMIT {
            s.tree.run(args).unwrap();
        }
        // Would open an editor.
        s.tree.run(&["commit", "--amend"]).unwrap();
        let found = Git::discover(s.tree.work_tree()).unwrap();
        assert_eq!(found.git_dir(), s.tree.git_dir());
        assert!(!s.ran());
        assert_eq!(fs::read_dir(external.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_pipe_in_place_of_a_file_does_not_block_forever() {
        let s = Scene::new();
        let pipe = s.tree.work_tree().join(".gitignore");
        assert!(
            Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        let git = Git {
            limit: Duration::from_millis(500),
            ..s.tree.clone()
        };
        let started = Instant::now();
        let _ = git.run(&["status", "--porcelain"]);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn only_known_local_commands_run() {
        let s = Scene::new();
        for args in [
            ["push", "origin"].as_slice(),
            &["fetch"],
            &["pull"],
            &["clone", "x"],
            &["submodule", "update"],
            &["config", "core.fsmonitor", "x"],
            &["gc"],
            &["-c", "core.hooksPath=x", "commit"],
            &[],
        ] {
            let err = s.repo.run(args).unwrap_err();
            assert!(matches!(err, GitError::Refused(_)), "{args:?}: {err}");
        }
        assert!(
            s.repo
                .add_worktree(Path::new("relative"), "HEAD", None)
                .is_err()
        );
        let path = s.dir.path().join("x");
        assert!(s.repo.add_worktree(&path, "--force", None).is_err());
    }

    #[test]
    fn a_second_index_leaves_the_users_checkout_alone() {
        let s = Scene::new();
        let main = s.repo.work_tree().to_path_buf();
        fs::write(main.join("staged.txt"), "s\n").unwrap();
        s.repo.run(&["add", "staged.txt"]).unwrap();
        fs::write(main.join("a.txt"), "changed\n").unwrap();
        fs::write(main.join("new.txt"), "n\n").unwrap();
        let index = fs::read(main.join(".git/index")).unwrap();

        let second = s.repo.with_index(&s.dir.path().join("index"));
        second.run(&["read-tree", "HEAD"]).unwrap();
        second
            .run_with_input(
                &["update-index", "--add", "-z", "--stdin"],
                b"a.txt\0new.txt\0",
            )
            .unwrap();
        let tree = second.text(&["write-tree"]).unwrap();
        let commit = second
            .text(&["commit-tree", &tree, "-p", "HEAD", "-m", "snapshot"])
            .unwrap();

        assert_eq!(fs::read(main.join(".git/index")).unwrap(), index);
        let snapshot = s.dir.path().join("snapshot");
        s.repo.add_worktree(&snapshot, &commit, None).unwrap();
        assert_eq!(
            fs::read_to_string(snapshot.join("a.txt")).unwrap(),
            "changed\n"
        );
        assert!(snapshot.join("new.txt").exists() && !snapshot.join("staged.txt").exists());
        s.repo.remove_worktree(&snapshot).unwrap();
        assert!(!snapshot.exists());
        assert_eq!(
            s.repo
                .text(&["log", "-1", "--format=%an <%ae>", &commit])
                .unwrap(),
            "Swarmyard <swarmyard@localhost>"
        );
    }

    #[test]
    fn the_users_name_and_ignored_files_count_but_not_their_programs() {
        let mut guard = ProcessGuard::acquire();
        guard.clear_git_env();
        let s = Scene::new();
        let global = s.dir.path().join("gitconfig");
        let ignore = s.dir.path().join("ignore");
        fs::write(&ignore, "*.log\n").unwrap();
        fs::write(
            &global,
            format!(
                "[user]\nname = Ada\nemail = ada@example.org\n[core]\nexcludesFile = {}\nfsmonitor = {}\n",
                ignore.display(),
                s.evil()
            ),
        )
        .unwrap();
        guard.set_env("GIT_CONFIG_GLOBAL", &global);
        s.config("user.name", "Local");
        let git = Git::at(s.tree.git_dir(), s.tree.work_tree()).unwrap();
        s.write("b.txt", "b\n");
        s.write("c.log", "c\n");
        git.run(&["add", "-A"]).unwrap();
        git.run(&["commit", "-qm", "x"]).unwrap();
        assert_eq!(
            git.text(&["log", "-1", "--name-only", "--format=%an <%ae>"])
                .unwrap(),
            "Local <ada@example.org>\n\nb.txt"
        );
        assert!(!s.ran());
    }

    /// What the user has set for their own work must not change what we store or
    /// check out, and looking must not write to their checkout.
    #[test]
    fn the_users_settings_for_files_do_not_count() {
        let mut guard = ProcessGuard::acquire();
        guard.clear_git_env();
        let s = Scene::new();
        let global = s.dir.path().join("gitconfig");
        let personal = format!(
            "[core]\nautocrlf = true\neol = crlf\n[filter \"own\"]\nclean = {0}\nsmudge = {0}\n\
             [merge \"own\"]\ndriver = {0}\n[commit]\ngpgSign = true\n",
            s.evil()
        );
        fs::write(&global, personal).unwrap();
        guard.set_env("GIT_CONFIG_GLOBAL", &global);
        for (key, value) in [
            ("core.autocrlf", "true"),
            ("core.eol", "crlf"),
            ("core.safecrlf", "true"),
            ("core.splitIndex", "true"),
            ("core.sparseCheckout", "true"),
        ] {
            s.config(key, value);
        }
        let sparse = s.repo.git_dir().join("info");
        fs::create_dir_all(&sparse).unwrap();
        fs::write(sparse.join("sparse-checkout"), "/only-this\n").unwrap();
        let git = Git::at(s.repo.git_dir(), s.repo.work_tree()).unwrap();
        fs::write(git.work_tree().join(".gitattributes"), "*.own filter=own\n").unwrap();
        fs::write(git.work_tree().join("a.txt"), "dos\r\nunix\n").unwrap();
        fs::write(git.work_tree().join("b.own"), "b\n").unwrap();
        git.run(&["add", "-A"]).unwrap();
        git.run(&["commit", "-qm", "x"]).unwrap();
        let path = s.dir.path().join("exact");
        git.add_worktree(&path, "HEAD", None).unwrap();
        assert_eq!(fs::read(path.join("a.txt")).unwrap(), b"dos\r\nunix\n");
        assert_eq!(fs::read(path.join("b.own")).unwrap(), b"b\n");
        let shared = fs::read_dir(git.git_dir()).unwrap().flatten();
        let shared = shared.filter(|e| e.file_name().to_string_lossy().starts_with("sharedindex"));
        assert_eq!(shared.count(), 0);
        assert!(!s.ran());
    }

    #[test]
    fn looking_at_a_checkout_does_not_write_to_it() {
        let s = Scene::new();
        let file = s.repo.work_tree().join("a.txt");
        // The same content with another time: plain git notes that in the index.
        let touch = |seconds| {
            let time = std::time::SystemTime::now() - Duration::from_secs(seconds);
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        let index = || fs::read(s.repo.git_dir().join("index")).unwrap();
        touch(100);
        let before = index();
        assert_eq!(s.repo.text(&["status", "--porcelain"]).unwrap(), "");
        assert_eq!(index(), before);
        let main = s.repo.work_tree().to_str().unwrap().to_string();
        s.plain(&["-C", &main, "status"]);
        assert_ne!(index(), before, "the trap does not work");
    }

    #[test]
    fn a_hook_for_changed_references_does_not_run() {
        let s = Scene::new();
        let hook = s.repo.git_dir().join("hooks/reference-transaction");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::copy(s.evil(), &hook).unwrap();
        s.assert_safe(
            &["update-ref", "refs/x/plain", "HEAD"],
            &[&["update-ref", "refs/x/ours", "HEAD"]],
        );
    }
}
