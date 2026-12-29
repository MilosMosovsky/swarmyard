//! The files of a swarm: what its workers see of the project, and the way their
//! changes take to a branch. All of it is done by us; workers have no git.
//!
//! A swarm that only reads works on a commit of the project as it is, which no
//! branch has. One that edits starts from the user's last commit. Each finished
//! change is merged into a reference of ours, without any checkout, and the
//! branch is made from that at the end. So nothing here writes to the user's
//! files, index, stash or branches.

use crate::foreign;
use crate::git::{Git, GitError};
use crate::runner::instructions::{self, Instructions};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) type Failure = Box<dyn std::error::Error>;

const MAX_FILE: u64 = 5 * 1024 * 1024;
/// What one step may change. More is a build folder that git does not ignore.
const MAX_CHANGED_FILES: usize = 10_000;
const MAX_CHANGED_BYTES: u64 = 100 * 1024 * 1024;
/// Of the files of one worker that were not taken over.
const MAX_LISTED: usize = 50;
/// The folder in a worker's copy for what we tell it about the history. Not in
/// `.git`, which Antigravity does not read.
pub(crate) const NOTES: &str = ".swarmyard";
/// Of one difference between two commits.
const MAX_DIFF: usize = 1024 * 1024;
/// Where the user's branch may have started, the likeliest first.
const MAIN_BRANCHES: &[&str] = &[
    "refs/remotes/origin/HEAD",
    "refs/remotes/origin/main",
    "refs/remotes/origin/master",
    "refs/heads/main",
    "refs/heads/master",
];
/// Names ignored files the user wants copied into new worktrees.
const INCLUDE: &str = ".worktreeinclude";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    git_dir: PathBuf,
    root: PathBuf,
    /// What the workers see, or the user's last commit when the swarm edits.
    pub commit: String,
    /// The workspace inside the repository.
    folder: PathBuf,
    /// Files the workers do not get, with the reason.
    pub left_out: Vec<String>,
    /// Not a repository: the workers start in an empty folder.
    pub empty: bool,
    /// Only for a swarm that edits.
    pub edits: Option<Copies>,
}

/// Ignored files that are copied for the checks, such as `node_modules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Copies {
    /// The user's checkout.
    from: PathBuf,
    pub names: Vec<String>,
}

/// A file in [`NOTES`] and what it says.
pub(crate) type Note = (&'static str, &'static str);

/// The files of one worker.
pub(crate) struct Place {
    /// Where it works.
    pub dir: PathBuf,
    /// The whole checkout, above `dir` when the swarm works in a subfolder.
    pub top: PathBuf,
    /// What its changes are based on, and the part of that which it got.
    base: String,
    given: String,
    /// The names in `base` that it did not get.
    hidden: Vec<String>,
    /// For a worker that only reads, in place of git.
    pub notes: Vec<Note>,
}

/// What a worker changed.
#[derive(Default)]
pub(crate) struct Change {
    /// None when nothing is left to commit.
    pub commit: Option<String>,
    /// Files it wrote that are not in the commit, with the reason.
    pub left_out: Vec<String>,
}

pub(crate) enum Merge {
    Done,
    /// In these files.
    Conflict(Vec<String>),
}

/// Files of a swarm live in `<state>/swarms/<id>`.
pub(crate) fn swarm_dir(state_dir: &Path, id: i64) -> PathBuf {
    state_dir.join("swarms").join(id.to_string())
}

/// Creates a folder only the user can read.
pub(crate) fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Our references of swarm `id`. `tip` is what its workers start from.
fn reference(id: i64, name: &str) -> String {
    format!("refs/swarmyard/swarms/{id}/{name}")
}

/// Finds the repository for a swarm that edits. Also returns what will not be
/// part of it, for a warning.
pub(crate) fn editable(
    workspace: &Path,
    ignore_uncommitted: bool,
) -> Result<(Git, Vec<String>), Failure> {
    let git = match Git::discover(workspace) {
        Err(e) if no_repository(&e) => {
            return Err("steps with edits need a git repository, and the project has none".into());
        }
        found => found?,
    };
    if git
        .run(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .is_err()
    {
        return Err("steps with edits start from the last commit, and there is none yet".into());
    }
    let (new, changed) = status(&git)?;
    if !changed.is_empty() && !ignore_uncommitted {
        return Err(format!(
            "steps with edits start from the last commit, and these files have changes that are \
             not committed: {}. Commit them, or set ignore_uncommitted to leave them out",
            few(&changed)
        )
        .into());
    }
    let mut missing = Vec::new();
    for (what, lines) in [
        ("changes that are not committed", changed),
        ("new files", new),
    ] {
        if !lines.is_empty() {
            missing.push(format!("the swarm does not see {what}: {}", few(&lines)));
        }
    }
    Ok((git, missing))
}

/// Names of files that git does not know yet, and of those that differ from the
/// last commit. A folder with only new files is one name.
fn status(git: &Git) -> Result<(Vec<String>, Vec<String>), GitError> {
    let status = git.text(&[
        "status",
        "--porcelain",
        "--no-renames",
        "--untracked-files=normal",
    ])?;
    let (new, changed): (Vec<&str>, Vec<&str>) =
        status.lines().partition(|line| line.starts_with("??"));
    let names = |lines: Vec<&str>| {
        let names = lines.iter().map(|l| l.get(3..).unwrap_or(l).to_string());
        names.collect()
    };
    Ok((names(new), names(changed)))
}

/// For a swarm that does not edit: what to tell the user about new files.
pub(crate) fn new_files(workspace: &Path) -> Result<Option<String>, Failure> {
    let git = match Git::discover(workspace) {
        Err(e) if no_repository(&e) => return Ok(None),
        found => found?,
    };
    let mut new = status(&git)?.0;
    new.retain(|name| !is_secret(name));
    Ok((!new.is_empty()).then(|| {
        format!(
            "the swarm does not see files that are not in git yet: {}. If the user wants them \
             in, set include_untracked",
            few(&new)
        )
    }))
}

/// A file in a list for people. Whoever names a file writes no line of ours.
fn entry(path: &str, why: &str) -> String {
    format!("{} ({why})", foreign::name(path))
}

/// The first names of a list that may be long.
pub(crate) fn few(names: &[impl AsRef<str>]) -> String {
    let first = names.iter().take(5).map(|n| foreign::name(n.as_ref()));
    let first: Vec<String> = first.collect();
    match names.len() - first.len() {
        0 => first.join(", "),
        more => format!("{} and {more} more", first.join(", ")),
    }
}

fn no_repository(e: &GitError) -> bool {
    e.to_string().contains("not a git repository")
}

impl Snapshot {
    /// Records the files of `workspace` as they are, uncommitted changes too,
    /// without touching the user's index, branches or files.
    pub fn take(
        workspace: &Path,
        dir: &Path,
        id: i64,
        include_untracked: bool,
    ) -> Result<Self, Failure> {
        let workspace = real(workspace)?;
        let found = Git::discover(&workspace);
        let empty = matches!(&found, Err(e) if no_repository(e));
        let git = if empty {
            let scratch = dir.join("scratch");
            // From a swarm with this ID in an older database.
            let _ = fs::remove_dir_all(&scratch);
            private_dir(&scratch).map_err(|e| format!("create {}: {e}", scratch.display()))?;
            Git::init(&scratch)?
        } else {
            found?
        };
        let which = ["--cached", "--others"];
        let which = &which[..if include_untracked { 2 } else { 1 }];
        let mut found = files(&git, which, &|_, _| None)?;
        if !include_untracked {
            let new = status(&git)?.0;
            found.left_out.extend(new.iter().map(|name| {
                let what = What::Link { inside: true };
                entry(name, withheld(name, &what).unwrap_or("not in git yet"))
            }));
        }
        let index = dir.join("snapshot.index");
        let commit = commit(&git.with_index(&index), &found.keep);
        let _ = fs::remove_file(&index);
        Self {
            empty,
            left_out: found.left_out,
            ..Self::at(&git, commit?, &workspace)?
        }
        .keep(id)
    }

    /// For a swarm that edits: the user's last commit.
    pub fn take_to_edit(
        workspace: &Path,
        dir: &Path,
        id: i64,
        ignore_uncommitted: bool,
    ) -> Result<Self, Failure> {
        let workspace = real(workspace)?;
        let (git, _) = editable(&workspace, ignore_uncommitted)?;
        let head = git.text(&["rev-parse", "--verify", "HEAD^{commit}"])?;
        let mut snapshot = Self::at(&git, head, &workspace)?;
        let hidden = visible(&git, &snapshot.commit, &dir.join("snapshot.index"))?.1;
        snapshot.left_out = hidden.iter().map(|(path, why)| entry(path, why)).collect();
        snapshot.edits = Some(Copies {
            from: git.work_tree().into(),
            names: copies(&git, &mut snapshot.left_out)?,
        });
        snapshot.keep(id)
    }

    fn at(git: &Git, commit: String, workspace: &Path) -> Result<Self, Failure> {
        let folder = workspace
            .strip_prefix(git.work_tree())
            .unwrap_or(Path::new(""));
        // The user may delete a linked worktree at any time, so the rest goes
        // through the main one, which git lists first.
        let list = git.text(&["worktree", "list", "--porcelain"])?;
        let main = (list.lines().next())
            .and_then(|l| l.strip_prefix("worktree "))
            .and_then(|path| Git::discover(Path::new(path)).ok());
        let home = main.as_ref().unwrap_or(git);
        Ok(Self {
            git_dir: home.git_dir().into(),
            root: home.work_tree().into(),
            commit,
            folder: folder.into(),
            left_out: Vec::new(),
            empty: false,
            edits: None,
        })
    }

    /// So that git does not clean up the commit.
    fn keep(self, id: i64) -> Result<Self, Failure> {
        self.git()?
            .run(&["update-ref", &reference(id, "tip"), &self.commit])?;
        Ok(self)
    }

    fn git(&self) -> Result<Git, GitError> {
        Git::at(&self.git_dir, &self.root)?.read_once()
    }

    fn tip(&self, git: &Git, id: i64) -> Result<String, GitError> {
        git.text(&["rev-parse", "--verify", &reference(id, "tip")])
    }

    /// The files of one worker, in the new folder `top`. It gets no connection
    /// to the repository: in there is every file that was ever committed.
    pub fn check_out(&self, id: i64, top: &Path, to_edit: bool) -> Result<Place, Failure> {
        if fs::symlink_metadata(top).is_ok() {
            remove(top);
        }
        if let Some(parent) = top.parent() {
            private_dir(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let git = self.git()?;
        let (base, (given, hidden)) = match &self.edits {
            None => (self.commit.clone(), (self.commit.clone(), Vec::new())),
            Some(_) => {
                let tip = self.tip(&git, id)?;
                let seen = visible(&git, &tip, &index_of(top))?;
                (tip, seen)
            }
        };
        // Empty, so that git finds nothing and search tools still respect
        // `.gitignore`.
        private_dir(&top.join(".git"))?;
        let folder = git.for_folder(top, &index_of(top))?;
        folder.run(&["read-tree", "--reset", "-u", &given])?;
        let notes = if to_edit || self.empty {
            Vec::new()
        } else {
            self.write_notes(&git, top, &given)?
        };
        for (from, name) in self
            .edits
            .iter()
            .flat_map(|c| c.names.iter().map(|n| (&c.from, n)))
        {
            copy(&from.join(name), top, name).map_err(|e| format!("copy {name}: {e}"))?;
        }
        let dir = top.join(&self.folder);
        Ok(Place {
            dir: if dir.is_dir() { dir } else { top.into() },
            top: top.into(),
            base,
            given,
            hidden: hidden.into_iter().map(|(path, _)| path).collect(),
            notes,
        })
    }

    /// Writes down what a reader would ask git for. Like its files, this says
    /// nothing of those that workers do not get.
    fn write_notes(&self, git: &Git, top: &Path, given: &str) -> Result<Vec<Note>, Failure> {
        let dir = top.join(NOTES);
        // The project may have something there.
        if fs::remove_dir_all(&dir).is_err() {
            let _ = fs::remove_file(&dir);
        }
        private_dir(&dir)?;
        let mut notes = Vec::new();
        let mut note = |name, what, text: &[u8]| -> Result<(), Failure> {
            if !text.is_empty() {
                fs::write(dir.join(name), text)?;
                notes.push((name, what));
            }
            Ok(())
        };
        note(
            "files.txt",
            "the names of all files",
            &git.run(&["ls-tree", "-r", "--name-only", given])?,
        )?;
        let commit = |name: &str| {
            let name = format!("{name}^{{commit}}");
            git.text(&["rev-parse", "--verify", "--quiet", &name]).ok()
        };
        // Our commit is on top of the user's last one when nobody edits.
        let head = match &self.edits {
            Some(_) => Some(self.commit.clone()),
            None => commit(&format!("{}^", self.commit)),
        };
        let Some(head) = head else {
            return Ok(notes);
        };
        let log = ["log", "-n", "200", "--date=short", "--format=%h %ad %s"];
        let log = git.run(&[&log[..], &[&head]].concat())?;
        note("log.txt", "the last commits", &log)?;

        let seen = |commit: &str| Ok::<_, Failure>(visible(git, commit, &index_of(top))?.0);
        let diff = |old: &str, new: &str| -> Result<Vec<u8>, Failure> {
            let mut text = git.run(&["diff", "--no-renames", old, new])?;
            if text.len() > MAX_DIFF {
                text.truncate(MAX_DIFF);
                text.extend_from_slice(b"\n[cut here: the difference is larger]\n");
            }
            Ok(text)
        };
        let seen_head = seen(&head)?;
        let (name, what) = match &self.edits {
            Some(_) => ("steps.diff", "what other steps have changed so far"),
            None => ("uncommitted.diff", "changes that are not committed"),
        };
        note(name, what, &diff(&seen_head, given)?)?;
        let base = (MAIN_BRANCHES.iter().find_map(|b| commit(b)))
            .and_then(|main| git.text(&["merge-base", &main, &head]).ok());
        if let Some(base) = base.filter(|base| *base != head) {
            note(
                "branch.diff",
                "what the user's branch changes compared to the main branch",
                &diff(&seen(&base)?, &seen_head)?,
            )?;
        }
        Ok(notes)
    }

    /// Commits what the worker changed in `place`, and keeps the commit as
    /// `name`. Looks at nothing the worker could have told git. A file with
    /// `token` in it is left out.
    pub fn collect(
        &self,
        id: i64,
        place: &Place,
        name: &str,
        message: &str,
        token: &str,
    ) -> Result<Change, Failure> {
        let git = self.git()?;
        // A new one: a worker that may write outside its folder could have changed
        // the old one, and git would believe it about what the worker did.
        let index = index_of(&place.top);
        match fs::remove_file(&index) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("remove {}: {e}", index.display()).into());
            }
            _ => {}
        }
        let folder = git.for_folder(&place.top, &index)?;
        folder.run(&["read-tree", "--reset", &place.given])?;
        // Git calls it a failure when a file has changed, which is why we are here.
        let _ = folder.run(&["update-index", "-q", "--refresh"]);
        let copied = self.edits.as_ref().map_or(&[][..], |c| &c.names);
        let found = files(&folder, &["--modified", "--others"], &|path, full| {
            let (path, within) = (Path::new(path), |a: &Path, b: &String| a.starts_with(b));
            if copied.iter().any(|c| within(path, c)) {
                Some("") // Ours.
            } else if (place.hidden.iter())
                .any(|h| within(path, h) || Path::new(h).starts_with(path))
            {
                Some("the project has something there that workers do not get")
            } else if contains(full, token) {
                Some("contains the worker's token")
            } else {
                None
            }
        })?;
        let mut left_out = found.left_out;
        if let Some(more @ 1..) = left_out.len().checked_sub(MAX_LISTED) {
            left_out.truncate(MAX_LISTED);
            left_out.push(format!("and {more} more"));
        }
        if found.count > MAX_CHANGED_FILES || found.bytes > MAX_CHANGED_BYTES {
            return Err(format!(
                "it changed or created {} files with {} MB, more than one step may; perhaps \
                 .gitignore does not name a build folder",
                found.count,
                found.bytes >> 20
            )
            .into());
        }
        let changed = |commit| Change { commit, left_out };
        if found.gone.is_empty() && found.keep.is_empty() {
            return Ok(changed(None));
        }
        if !found.gone.is_empty() {
            let remove = ["update-index", "--force-remove", "-z", "--stdin"];
            folder.run_with_input(&remove, &found.gone)?;
        }
        let add = ["update-index", "--add", "--remove", "-z", "--stdin"];
        folder.run_with_input(&add, &found.keep)?;
        if folder.run(&["ls-files", "-z"])?.is_empty() {
            return Err("it deleted every file it was given".into());
        }
        let mut tree = folder.text(&["write-tree"])?;
        let diff = [
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            &place.given,
            &tree,
        ];
        let diff = git.run(&diff)?;
        if diff.is_empty() {
            return Ok(changed(None));
        }
        if place.given != place.base {
            // On top of the whole base, so what the worker did not get stays.
            let whole = git.with_index(&index);
            whole.run(&["read-tree", "--reset", &place.base])?;
            whole.run_with_input(&["update-index", "-z", "--index-info"], &entries(&diff)?)?;
            tree = whole.text(&["write-tree"])?;
        }
        let commit = git.text(&["commit-tree", &tree, "-p", &place.base, "-m", message])?;
        git.run(&["update-ref", &reference(id, name), &commit])?;
        Ok(changed(Some(commit)))
    }

    /// Merges `commit` into the tip. Doing it twice changes nothing.
    pub fn merge(&self, id: i64, commit: &str, message: &str) -> Result<Merge, Failure> {
        let git = self.git()?;
        let mut tries = 0;
        loop {
            let tip = self.tip(&git, id)?;
            let base = git.text(&["merge-base", &tip, commit])?;
            let new = if base == commit {
                return Ok(Merge::Done);
            } else if base == tip {
                commit.to_string()
            } else {
                match merged(&git, &tip, commit, message)? {
                    Ok(new) => new,
                    Err(files) => return Ok(Merge::Conflict(files)),
                }
            };
            match git.run(&["update-ref", &reference(id, "tip"), &new, &tip]) {
                Ok(_) => return Ok(Merge::Done),
                // The git of an engine that was just killed may still be at it.
                Err(_) if tries < 5 => std::thread::sleep(Duration::from_millis(200)),
                Err(e) => return Err(e.into()),
            }
            tries += 1;
        }
    }

    pub fn has_changes(&self, id: i64) -> Result<bool, Failure> {
        Ok(self.edits.is_some() && self.tip(&self.git()?, id)? != self.commit)
    }

    /// Gives the merged result a branch. `ours` is the branch it already has.
    /// None when there are no changes.
    pub fn publish(&self, id: i64, ours: &str) -> Result<Option<Published>, Failure> {
        let git = self.git()?;
        let tip = self.tip(&git, id)?;
        if tip == self.commit {
            return Ok(None);
        }
        let range = format!("{}..{tip}", self.commit);
        Ok(Some(Published {
            branch: branch(&git, &format!("swarmyard/swarm-{id}"), ours, &tip)?,
            commits: git.text(&["rev-list", "--count", "--no-merges", &range])?,
            files: changes(&git, &self.commit, &tip)?,
        }))
    }

    /// Gives a change that could not be merged a branch of its own.
    pub fn publish_kept(&self, id: i64, name: &str, commit: &str) -> Result<Published, Failure> {
        let git = self.git()?;
        Ok(Published {
            branch: branch(&git, &format!("swarmyard/swarm-{id}-{name}"), "", commit)?,
            commits: "1".into(),
            files: changes(&git, &format!("{commit}^"), commit)?,
        })
    }

    /// The instruction file of the project as the user had it at the start. A
    /// worker may have written another one since.
    pub fn instructions(&self) -> Result<Option<Instructions>, Failure> {
        let git = self.git()?;
        for name in instructions::NAMES {
            let path = self.folder.join(name);
            let path = path.to_str().filter(|p| !p.contains('\n'));
            let path = path.ok_or("the name of the project's folder is unusual")?;
            let ask = format!("{}:{path}\n", self.commit);
            // Follows links inside the project: often one file is for all CLIs.
            let cat = ["cat-file", "--batch", "--follow-symlinks"];
            let mut found = git.run_with_input(&cat, ask.as_bytes())?;
            // `<object> blob <size>`, or a line that says what is in the way.
            let end = found.iter().position(|b| *b == b'\n').unwrap_or(0);
            let head = String::from_utf8_lossy(&found[..end]).into_owned();
            let fields: Vec<&str> = head.split(' ').collect();
            if let [_, "blob", size] = fields[..] {
                let text = found.split_off(end + 1);
                let text = text[..text.len().min(size.parse()?)].to_vec();
                if let Some(found) = Instructions::new(name, text) {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    /// Files that other steps had changed when `place` was made.
    pub fn changed(&self, place: &Place) -> Result<Vec<String>, Failure> {
        if place.base == self.commit {
            return Ok(Vec::new());
        }
        let changes = changes(&self.git()?, &self.commit, &place.base)?;
        Ok(changes.into_iter().map(|(_, name)| name).collect())
    }

    /// Lets go of the commits and of everything in `dir` that only workers
    /// needed. Branches stay.
    pub fn forget(&self, dir: &Path, id: i64) {
        let work = fs::read_dir(dir.join("work"))
            .into_iter()
            .flatten()
            .flatten();
        work.for_each(|entry| remove(&entry.path()));
        if let Ok(git) = self.git() {
            let ours = reference(id, "");
            let refs = git.text(&["for-each-ref", "--format=%(refname)", &ours]);
            for name in refs.unwrap_or_default().lines() {
                let _ = git.run(&["update-ref", "-d", name]);
            }
        }
        for name in ["work", "scratch"] {
            let _ = fs::remove_dir_all(dir.join(name));
        }
    }
}

/// Removes the files of a worker, also half of them.
pub(crate) fn remove(top: &Path) {
    if fs::remove_dir_all(top).is_err() && top.exists() {
        // A worker may take away its own right to delete.
        let mut cmd = std::process::Command::new("/bin/chmod");
        let _ = cmd.args(["-R", "u+rwX"]).arg(top).output();
        let _ = fs::remove_dir_all(top);
    }
    let _ = fs::remove_file(index_of(top));
}

/// A branch with changes, for the user.
pub(crate) struct Published {
    pub branch: String,
    pub commits: String,
    /// A letter that says what happened to it, as git has them, and the name.
    pub files: Vec<(String, String)>,
}

fn real(workspace: &Path) -> Result<PathBuf, Failure> {
    fs::canonicalize(workspace).map_err(|e| format!("open {}: {e}", workspace.display()).into())
}

/// Beside the folder, not in it. A worker may still be able to write there.
fn index_of(top: &Path) -> PathBuf {
    top.with_extension("index")
}

/// The files that differ between two commits, each with git's letter for how.
fn changes(git: &Git, old: &str, new: &str) -> Result<Vec<(String, String)>, GitError> {
    let how = ["diff-tree", "-r", "-z", "--name-status", "--no-renames"];
    let listed = git.run(&[&how[..], &[old, new]].concat())?;
    let listed = String::from_utf8_lossy(&listed);
    let mut parts = listed.split('\0').map(String::from);
    let mut out = Vec::new();
    while let (Some(letter), Some(name)) = (parts.next(), parts.next()) {
        out.push((letter, name));
    }
    Ok(out)
}

fn is_ancestor(git: &Git, old: &str, new: &str) -> Result<bool, GitError> {
    match git.run(&["merge-base", "--is-ancestor", old, new]) {
        Ok(_) => Ok(true),
        Err(GitError::Failed { code: Some(1), .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The commit that merges `commit` into `tip`, or the files in which they conflict.
fn merged(
    git: &Git,
    tip: &str,
    commit: &str,
    message: &str,
) -> Result<Result<String, Vec<String>>, GitError> {
    let merge = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        tip,
        commit,
    ];
    let tree = match git.text(&merge) {
        Ok(tree) => tree,
        Err(GitError::Failed {
            code: Some(1),
            message,
            ..
        }) => {
            let files = message.split('\0').skip(1).filter(|f| !f.is_empty());
            let files: BTreeSet<String> = files.map(String::from).collect();
            return Ok(Err(files.into_iter().collect()));
        }
        Err(e) => return Err(e),
    };
    let tree = tree.trim_end_matches('\0');
    git.text(&["commit-tree", tree, "-p", tip, "-p", commit, "-m", message])
        .map(Ok)
}

/// Creates a branch at `commit` and returns its name, which is another one when
/// `name` is taken. Only `ours` is moved, only forward, and not while somebody
/// has it checked out: their files would no longer fit.
fn branch(git: &Git, name: &str, ours: &str, commit: &str) -> Result<String, Failure> {
    // With a branch `swarmyard`, git allows none that starts with `swarmyard/`.
    let flat = name.replace('/', "-");
    let more = |n: &str| (2..10).map(|i| format!("{n}-{i}")).collect::<Vec<_>>();
    let names = [
        vec![name.into()],
        more(name),
        vec![flat.clone()],
        more(&flat),
    ]
    .concat();
    let mut last = String::new();
    for name in names {
        let full = format!("refs/heads/{name}");
        let old = match git.text(&["rev-parse", "--verify", "--quiet", &full]) {
            Ok(now) if now == commit => return Ok(name),
            Ok(now) if name == ours && is_ancestor(git, &now, commit)? => {
                let place = git.text(&["for-each-ref", "--format=%(worktreepath)", &full])?;
                if !place.is_empty() {
                    continue;
                }
                now
            }
            Ok(_) => continue,
            Err(_) => String::new(), // Must not exist.
        };
        match git.run(&["update-ref", &full, commit, &old]) {
            Ok(_) => return Ok(name),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("no branch could be made for commit {commit}: {last}").into())
}

/// Turns `diff-tree --raw -z` into input for `update-index --index-info`.
/// Deletions come first, because a file may have made place for a folder.
fn entries(diff: &[u8]) -> Result<Vec<u8>, Failure> {
    let (mut deleted, mut written) = (Vec::new(), Vec::new());
    let mut parts = diff.split(|b| *b == 0).filter(|p| !p.is_empty());
    while let (Some(head), Some(path)) = (parts.next(), parts.next()) {
        // `:100644 100755 <old> <new> M`
        let head = std::str::from_utf8(head)?;
        let fields: Vec<&str> = head.split(' ').collect();
        let [_, mode, _, object, _] = fields[..] else {
            return Err(format!("cannot read {head:?}").into());
        };
        let (to, mode) = match mode {
            "000000" => (&mut deleted, "0"),
            mode => (&mut written, mode),
        };
        to.extend_from_slice(format!("{mode} {object}\t").as_bytes());
        to.extend_from_slice(path);
        to.push(0);
    }
    deleted.extend(written);
    Ok(deleted)
}

#[derive(Default)]
struct Files {
    /// Names, each with a NUL after it.
    keep: Vec<u8>,
    gone: Vec<u8>,
    left_out: Vec<String>,
    count: usize,
    bytes: u64,
}

/// Sorts the files of a checkout that git lists for `which`. `refuse` gives a
/// further reason to leave one out, or an empty one to say nothing about it.
fn files(
    git: &Git,
    which: &[&str],
    refuse: &dyn Fn(&str, &Path) -> Option<&'static str>,
) -> Result<Files, GitError> {
    let listed = git.run(&[&["ls-files", "-z", "--exclude-standard"], which].concat())?;
    let root = git.work_tree();
    let real_root = fs::canonicalize(root)?;
    let mut out = Files::default();
    let mut real_folders = BTreeSet::new();
    for name in listed
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .collect::<BTreeSet<_>>()
    {
        let Ok(path) = std::str::from_utf8(name) else {
            let name = String::from_utf8_lossy(name);
            out.left_out.push(entry(&name, "unreadable name"));
            continue;
        };
        let full = root.join(path);
        // A tracked folder that was replaced by a link leads elsewhere.
        let folders = Path::new(path).ancestors().skip(1);
        let unknown: Vec<&Path> = folders.take_while(|f| !real_folders.contains(f)).collect();
        let mut in_place = true;
        for folder in &unknown {
            in_place &= look(&root.join(folder))?.is_some_and(|m| m.is_dir());
        }
        let meta = if in_place { look(&full)? } else { None };
        if in_place {
            real_folders.extend(unknown);
        }
        let what = match &meta {
            // A folder in place of a file; what is in it comes by itself.
            Some(m) if m.is_dir() && which.contains(&"--modified") && !path.ends_with('/') => None,
            Some(m) if m.is_dir() => Some(What::Repository),
            Some(m) if m.is_symlink() => Some(What::Link {
                inside: stays_inside(&full, &real_root),
            }),
            Some(m) if m.is_file() => Some(What::File(m.len())),
            _ => None,
        };
        let Some(what) = what else {
            out.gone.extend_from_slice(name);
            out.gone.push(0);
            continue;
        };
        match withheld(path, &what).or_else(|| refuse(path, &full)) {
            Some("") => {}
            Some(reason) => out.left_out.push(entry(path, reason)),
            None => {
                out.keep.extend_from_slice(name);
                out.keep.push(0);
                out.count += 1;
                if let What::File(bytes) = what {
                    out.bytes += bytes;
                }
            }
        }
    }
    Ok(out)
}

/// None for a file that is not there. One that cannot be seen is an error, or
/// it would count as deleted.
fn look(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match fs::symlink_metadata(path) {
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Ok(None),
        found => found.map(Some),
    }
}

enum What {
    Repository,
    Link { inside: bool },
    File(u64),
}

/// The one rule for files that neither go to a worker nor come from one.
fn withheld(path: &str, what: &What) -> Option<&'static str> {
    if path.split('/').any(is_git) {
        return Some("part of a git repository");
    }
    match what {
        What::Repository => Some("a repository of its own"),
        _ if is_secret(path) => Some("looks like a secret"),
        What::Link { inside: false } => Some("a link out of the project"),
        What::File(bytes) if *bytes > MAX_FILE => Some("larger than 5 MB"),
        _ => None,
    }
}

fn is_git(part: &str) -> bool {
    part.eq_ignore_ascii_case(".git")
}

/// An absolute link would lead from the copy back into the user's own files. One
/// into `.git` would be harmless here and not in the user's checkout.
fn stays_inside(link: &Path, root: &Path) -> bool {
    let inside = |to: PathBuf| {
        to.strip_prefix(root)
            .is_ok_and(|to| !to.iter().any(|p| is_git(&p.to_string_lossy())))
    };
    fs::read_link(link).is_ok_and(|to| to.is_relative()) && fs::canonicalize(link).is_ok_and(inside)
}

/// The same for a link that is only in a commit. Git keeps no file below a link,
/// so `..` at the start leads up from real folders; further on it may not.
fn points_inside(link: &str, to: &str) -> bool {
    let parts: Vec<&str> = to.split('/').filter(|p| *p != ".").collect();
    let up = parts.iter().take_while(|p| **p == "..").count();
    let leaves = |p: &&str| *p == ".." || is_git(p);
    !to.starts_with('/') && up <= link.matches('/').count() && !parts[up..].iter().any(leaves)
}

/// Whether the name, the text or the target of `file` has `token` in it.
fn contains(file: &Path, token: &str) -> bool {
    let in_path = |p: &Path| p.to_string_lossy().contains(token);
    match fs::read_link(file) {
        Ok(to) => in_path(&to) || in_path(file),
        Err(_) => {
            let token = token.as_bytes();
            in_path(file)
                || fs::read(file).is_ok_and(|t| t.windows(token.len()).any(|w| w == token))
        }
    }
}

/// Names, each with the reason why workers do not get it.
type Hidden = Vec<(String, &'static str)>;

/// A commit of `commit` without the files that workers do not get, and those.
fn visible(git: &Git, commit: &str, index: &Path) -> Result<(String, Hidden), Failure> {
    let listed = git.run(&["ls-tree", "-r", "-l", "-z", commit])?;
    let (mut names, mut hidden) = (Vec::new(), Vec::new());
    for entry in listed.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        // `100644 blob <object>    1234<tab>path`
        let at = entry.iter().position(|b| *b == b'\t').unwrap_or(0);
        let (head, name) = (String::from_utf8_lossy(&entry[..at]), &entry[at + 1..]);
        let path = String::from_utf8_lossy(name).into_owned();
        let fields: Vec<&str> = head.split_whitespace().collect();
        let [mode, _, object, size] = fields[..] else {
            return Err(format!("cannot read {head:?}").into());
        };
        let what = match mode {
            "160000" => What::Repository,
            "120000" => What::Link {
                inside: points_inside(&path, &git.text(&["cat-file", "blob", object])?),
            },
            _ => What::File(size.parse().unwrap_or(u64::MAX)),
        };
        let readable = std::str::from_utf8(name).is_ok();
        let reason = if readable {
            withheld(&path, &what)
        } else {
            Some("unreadable name")
        };
        if let Some(reason) = reason {
            hidden.push((path, reason));
            names.extend_from_slice(name);
            names.push(0);
        }
    }
    if hidden.is_empty() {
        return Ok((commit.into(), hidden));
    }
    let git = git.with_index(index);
    git.run(&["read-tree", "--reset", commit])?;
    git.run_with_input(&["update-index", "--force-remove", "-z", "--stdin"], &names)?;
    let tree = git.text(&["write-tree"])?;
    let _ = fs::remove_file(index);
    let message = "Swarmyard swarm: what its workers see";
    let seen = git.text(&["commit-tree", &tree, "-p", commit, "-m", message])?;
    Ok((seen, hidden))
}

fn commit(git: &Git, files: &[u8]) -> Result<String, GitError> {
    git.run(&["read-tree", "--empty"])?;
    // `--remove`: a file may be deleted while we look.
    git.run_with_input(
        &["update-index", "--add", "--remove", "-z", "--stdin"],
        files,
    )?;
    let tree = git.text(&["write-tree"])?;
    let mut args = vec![
        "commit-tree",
        &tree,
        "-m",
        "Swarmyard swarm: state of the project",
    ];
    let head = git.text(&["rev-parse", "--verify", "--quiet", "HEAD"]);
    if let Ok(head) = &head {
        args.extend(["-p", head]);
    }
    git.text(&args)
}

/// What `.worktreeinclude` names: files and folders that git ignores and the
/// user wants in every worktree. It is read from the user's checkout, never from
/// one a worker had.
fn copies(git: &Git, left_out: &mut Vec<String>) -> Result<Vec<String>, Failure> {
    let list = git.work_tree().join(INCLUDE);
    if !fs::symlink_metadata(&list).is_ok_and(|m| m.is_file()) {
        return Ok(Vec::new());
    }
    let from = format!("--exclude-from={}", list.display());
    let named = [
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--directory",
        &from,
    ];
    let named = git.run(&named)?;
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let ignored = match git.run_with_input(&["check-ignore", "-z", "--stdin"], &named) {
        Err(GitError::Failed { code: Some(1), .. }) => Vec::new(), // None of them.
        ignored => ignored?,
    };
    let mut names = Vec::new();
    for name in ignored.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let listed = String::from_utf8_lossy(name);
        let name = listed.trim_end_matches('/');
        let is_link = git.work_tree().join(name).is_symlink();
        // `.ssh/` is a secret because of what is in it.
        let path = if listed == name {
            name.into()
        } else {
            format!("{name}/x")
        };
        match withheld(&path, &What::Link { inside: !is_link }) {
            Some(reason) => left_out.push(entry(name, reason)),
            None => names.push(name.to_string()),
        }
    }
    Ok(names)
}

/// Copies `from` to `name` in the folder `top`. On APFS this takes no space
/// until one side changes.
fn copy(from: &Path, top: &Path, name: &str) -> std::io::Result<()> {
    let to = top.join(name);
    let parent = to.parent().unwrap_or(top);
    fs::create_dir_all(parent)?;
    // A link in the commit must not lead the copy out of the folder.
    let inside = fs::canonicalize(parent)?.starts_with(fs::canonicalize(top)?);
    if !inside || fs::symlink_metadata(&to).is_ok() || !from.exists() {
        return Ok(()); // The user may have deleted it since the start.
    }
    if clone(from, &to) {
        return Ok(());
    }
    copy_each(from, &to)
}

#[cfg(target_os = "macos")]
fn clone(from: &Path, to: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    /// From `sys/clonefile.h`: a link is copied, not followed.
    const CLONE_NOFOLLOW: u32 = 1;
    let path = |p: &Path| CString::new(p.as_os_str().as_bytes());
    let (Ok(from), Ok(to)) = (path(from), path(to)) else {
        return false;
    };
    // SAFETY: both are C strings that live until the call returns.
    unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) == 0 }
}

#[cfg(not(target_os = "macos"))]
fn clone(_: &Path, _: &Path) -> bool {
    false
}

fn copy_each(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_each(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if meta.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    } else if meta.is_file() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Files that usually hold credentials. Better one too many: the result names them.
fn is_secret(path: &str) -> bool {
    const FOLDERS: &[&str] = &[
        ".ssh",
        ".aws",
        ".gnupg",
        ".azure",
        ".gcloud",
        ".kube",
        ".docker",
        ".password-store",
        ".secret",
        ".secrets",
        "secret",
        "secrets",
    ];
    const NAMES: &[&str] = &[
        ".env",
        ".envrc",
        ".dev.vars",
        ".npmrc",
        ".pypirc",
        ".netrc",
        "_netrc",
        ".pgpass",
        ".my.cnf",
        ".htpasswd",
        ".git-credentials",
        ".vault-token",
        ".terraformrc",
        ".dockercfg",
        ".s3cfg",
        ".boto",
        ".sentryclirc",
        "auth.json",
        "local.settings.json",
        "wp-config.php",
    ];
    const STARTS: &[&str] = &[
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "secret.",
        "secrets.",
        ".env.",
        ".env-",
        ".env_",
        ".dev.vars.",
    ];
    const ENDINGS: &[&str] = &[
        "env", "pem", "key", "p8", "p12", "pfx", "ppk", "jks", "keystore", "keytab", "kdbx",
        "secret", "secrets", "tfstate", "tfvars", "ovpn",
    ];
    const PARTS: &[&str] = &[
        "credentials",
        "kubeconfig",
        "service-account",
        "service_account",
        "client_secret",
        "client-secret",
        "firebase-adminsdk",
        ".tfstate",
    ];
    // Code may be named after these, so only a file of data counts.
    const WORDS: &[&str] = &[
        "secret",
        "secrets",
        "password",
        "passwords",
        "passwd",
        "token",
        "apikey",
        "api_key",
        "api-key",
        "access_key",
        "access-key",
        "private_key",
        "private-key",
    ];
    const DATA: &[&str] = &[
        "",
        "txt",
        "json",
        "yaml",
        "yml",
        "toml",
        "ini",
        "cfg",
        "conf",
        "properties",
        "xml",
        "bak",
    ];
    const EXAMPLES: &[&str] = &["example", "sample", "template", "dist"];

    let path = path.to_lowercase();
    let mut folders: Vec<&str> = path.split('/').collect();
    let name = folders.pop().unwrap_or_default();
    if folders.iter().any(|f| FOLDERS.contains(f)) {
        return true;
    }
    let (stem, ending) = match name.rsplit_once('.') {
        Some(("", hidden)) => (hidden, ""),
        Some(parts) => parts,
        None => (name, ""),
    };
    if EXAMPLES.contains(&ending) {
        return false;
    }
    // `db-password` ends with a word of its own, `mytoken` does not.
    let is_word = |word: &&str| {
        (stem.strip_suffix(word))
            .is_some_and(|before| !before.ends_with(|c: char| c.is_alphanumeric()))
    };
    NAMES.contains(&name)
        || ENDINGS.contains(&name.rsplit_once('.').map_or("", |(_, e)| e))
        || PARTS.iter().any(|p| name.contains(p))
        || STARTS.iter().any(|s| name.starts_with(s))
        || DATA.contains(&ending) && WORDS.iter().any(is_word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_that_look_like_secrets_are_known_by_name() {
        for secret in [
            ".env",
            "a/.env.local",
            "prod.ENV",
            ".envrc",
            "x/.ssh/known_hosts",
            "id_rsa.pub",
            "gcp-credentials.json",
            "deploy/terraform.tfstate.backup",
            "cert.pem",
            "secrets.yml",
            "Secrets/readme",
            "AuthKey.p8",
            ".dev.vars",
            "worker/.dev.vars.production",
            "auth.json",
            "secret/token.txt",
            ".secrets",
            ".token",
            "db-password.txt",
            "client_secret_123.apps.json",
            "stripe_api_key",
            "http.keytab",
        ] {
            assert!(is_secret(secret), "{secret}");
        }
        for harmless in [
            ".env.example",
            "prod.env.sample",
            "src/environment.rs",
            "src/key.rs",
            "keys.md",
            "secretary.txt",
            "docs/secrets.example",
            "design-tokens.json",
            "src/token.rs",
            "src/password.ts",
            "auth.ts",
            ".dev.vars.example",
        ] {
            assert!(!is_secret(harmless), "{harmless}");
        }
    }

    #[test]
    fn a_folder_without_a_repository_gives_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let state = dir.path().join("state");
        private_dir(&project).unwrap();
        private_dir(&state).unwrap();
        fs::write(project.join("notes.txt"), "x").unwrap();
        let snapshot = Snapshot::take(&project, &state, 1, false).unwrap();
        assert!(snapshot.empty);
        let work = snapshot
            .check_out(1, &state.join("work/1-1"), false)
            .unwrap()
            .dir;
        assert!(work.join(".git").exists() && !work.join("notes.txt").exists());
        assert!(!project.join(".git").exists());
        snapshot.forget(&state, 1);
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    }

    #[test]
    fn a_worker_cannot_change_what_is_collected_through_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let (root, state) = (dir.path().join("repo"), dir.path().join("state"));
        private_dir(&root).unwrap();
        private_dir(&state).unwrap();
        let git = Git::init(&root).unwrap();
        fs::write(root.join(".gitignore"), "kept.log\n").unwrap();
        fs::write(root.join("kept.log"), "tracked all the same").unwrap();
        fs::write(root.join("a.txt"), "old").unwrap();
        git.run(&["add", "-f", ".gitignore", "kept.log", "a.txt"])
            .unwrap();
        git.run(&["commit", "-q", "-m", "x"]).unwrap();
        let snapshot = Snapshot::take(&root, &state, 1, true).unwrap();

        let collect = |name: &str, tamper: &dyn Fn(&Place, &Path)| {
            let top = state.join("work").join(name);
            let place = snapshot.check_out(1, &top, true).unwrap();
            fs::write(top.join("a.txt"), "new").unwrap();
            tamper(&place, &index_of(&top));
            let change = snapshot.collect(1, &place, name, "m", "TOKEN").unwrap();
            let commit = change.commit.unwrap();
            let changed = changes(&git, &place.base, &commit).unwrap();
            (changed, change.left_out.len())
        };
        let only_a = vec![("M".to_string(), "a.txt".to_string())];
        assert_eq!(collect("1-1", &|_, _| {}), (only_a.clone(), 0));
        // Without the index, the ignored file would look deleted.
        let gone = collect("2-1", &|_, index| fs::remove_file(index).unwrap());
        assert_eq!(gone, (only_a.clone(), 0));
        // A file already in the index would look unchanged, and nobody would check it.
        let staged = collect("3-1", &|place, index| {
            fs::write(place.top.join("b.txt"), "TOKEN").unwrap();
            let folder = git.for_folder(&place.top, index).unwrap();
            folder.run(&["update-index", "--add", "b.txt"]).unwrap();
        });
        assert_eq!(staged, (only_a, 1));
    }

    #[test]
    fn a_reader_gets_notes_about_the_history_and_not_the_history() {
        let dir = tempfile::tempdir().unwrap();
        let (root, state) = (dir.path().join("repo"), dir.path().join("state"));
        private_dir(&root).unwrap();
        private_dir(&state).unwrap();
        let git = Git::init(&root).unwrap();
        git.run(&["symbolic-ref", "HEAD", "refs/heads/main"])
            .unwrap();
        let commit = |message: &str| {
            git.run(&["add", "-A"]).unwrap();
            git.run(&["commit", "-q", "-m", message]).unwrap();
        };
        fs::write(root.join(".env"), "KEY=planted").unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        commit("with a secret");
        git.run(&["checkout", "-q", "-b", "feature"]).unwrap();
        fs::remove_file(root.join(".env")).unwrap();
        fs::write(root.join("a.txt"), "two\n").unwrap();
        // The project's own file must not pass for one of ours.
        private_dir(&root.join(NOTES)).unwrap();
        fs::write(root.join(NOTES).join("log.txt"), "forged").unwrap();
        commit("without it");
        fs::write(root.join("a.txt"), "three\n").unwrap();

        let snapshot = Snapshot::take(&root, &state, 3, false).unwrap();
        let top = state.join("work/1-1");
        let place = snapshot.check_out(3, &top, false).unwrap();
        // Nothing in the copy leads to the repository.
        assert_eq!(fs::read_dir(top.join(".git")).unwrap().count(), 0);
        assert_eq!(git.text(&["worktree", "list"]).unwrap().lines().count(), 1);
        let names: Vec<&str> = place.notes.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["files.txt", "log.txt", "uncommitted.diff", "branch.diff"]
        );
        let note = |name: &str| fs::read_to_string(top.join(NOTES).join(name)).unwrap();
        let log = note("log.txt");
        assert!(log.contains("without it") && log.contains("with a secret"));
        assert!(note("uncommitted.diff").contains("-two\n+three"));
        assert!(note("branch.diff").contains("-one\n+two"));
        for name in names {
            assert!(!note(name).contains("planted"), "{name}");
        }

        // Who edits gets none, or they would be in its commit.
        let place = snapshot.check_out(3, &top, true).unwrap();
        assert!(place.notes.is_empty());
    }

    #[test]
    fn a_copy_of_a_folder_is_that_folder_and_goes_without_a_trace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let state = dir.path().join("state");
        private_dir(&root.join("app/src")).unwrap();
        private_dir(&root.join("old/deep")).unwrap();
        private_dir(&root.join("app/deep")).unwrap();
        private_dir(&state).unwrap();
        let git = Git::init(&root).unwrap();
        for file in ["old/deep/a", "old/deep/b", "app/deep/a", "app/deep/b"] {
            fs::write(root.join(file), "x").unwrap();
        }
        fs::write(root.join("app/src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("old/file"), "x").unwrap();
        fs::write(root.join("big"), vec![0; MAX_FILE as usize + 1]).unwrap();
        git.run(&["add", "old"]).unwrap();
        // The tracked folder is now a link, and there is a repository inside.
        fs::remove_dir_all(root.join("old")).unwrap();
        std::os::unix::fs::symlink("app", root.join("old")).unwrap();
        private_dir(&root.join("inner")).unwrap();
        let inner = Git::init(&root.join("inner")).unwrap();
        inner
            .run(&["commit", "--allow-empty", "-q", "-m", "x"])
            .unwrap();

        let snapshot = Snapshot::take(&root.join("app"), &state, 7, true).unwrap();
        assert_eq!(
            snapshot.left_out,
            ["big (larger than 5 MB)", "inner/ (a repository of its own)"]
        );
        let path = state.join("work/1-1");
        let work = snapshot.check_out(7, &path, false).unwrap().dir;
        assert!(work.ends_with("app") && work.join("src/main.rs").is_file());
        assert!(path.join("old").is_symlink());
        // A second try in the same place starts from scratch.
        fs::write(work.join("left-over"), "x").unwrap();
        assert!(
            !snapshot
                .check_out(7, &path, false)
                .unwrap()
                .dir
                .join("left-over")
                .exists()
        );

        snapshot.forget(&state, 7);
        assert!(!path.exists());
        assert_eq!(git.text(&["worktree", "list"]).unwrap().lines().count(), 1);
        assert_eq!(git.text(&["for-each-ref"]).unwrap(), "");
    }
}
