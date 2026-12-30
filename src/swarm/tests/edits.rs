//! Steps that change files: their changes reach a local branch, once, and
//! nothing else of the user's repository notices.

use super::*;
use crate::runner::instructions::Instructions;
use crate::swarm::git::swarm_dir;
use crate::swarm::store::Task;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

pub(super) fn edit(id: &str) -> PlanStepSpec {
    PlanStepSpec {
        edits: true,
        ..step(id)
    }
}

fn write(spec: &WorkerSpec, name: &str, text: impl AsRef<[u8]>) {
    let path = spec.dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Adds `files` to the project and commits them.
fn commit(env: &TestEnv, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = env.repo.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        git(&env.repo, &["add", "-f", name]);
    }
    git(&env.repo, &["commit", "-q", "-m", "more"]);
}

fn files_of(env: &TestEnv, commit: &str) -> Vec<String> {
    let names = git(&env.repo, &["ls-tree", "-r", "--name-only", commit]);
    names.lines().map(String::from).collect()
}

fn result(env: &TestEnv, id: i64) -> String {
    result_text(&env.deps(), id).unwrap().unwrap()
}

/// Everything in the repository that belongs to the user.
fn users_state(repo: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            // New objects, and the branch that was asked for.
            if name.starts_with(".git/objects") || name.contains("heads/swarmyard") {
                continue;
            }
            if path.is_symlink() {
                let to = fs::read_link(&path).unwrap();
                out.insert(name, to.into_os_string().into_encoded_bytes());
            } else if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(name, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(repo, repo, &mut out);
    out
}

#[test]
fn changes_reach_a_local_branch_and_the_users_checkout_stays_the_same() {
    let env = TestEnv::new(|_, spec| {
        let readme = fs::read_to_string(spec.dir.join("README.md")).unwrap();
        if is_step(spec, "one") {
            assert_eq!(readme, "# repo\n");
            write(spec, "README.md", "one\n");
            write(spec, "src/new.rs", "fn new() {}\n");
            fs::remove_file(spec.dir.join("old.txt")).unwrap();
        } else {
            assert_eq!(readme, "one\n");
            assert!(spec.dir.join("src/new.rs").is_file());
            assert!(!spec.dir.join("old.txt").exists());
            assert!(spec.prompt.contains("src/new.rs"), "{}", spec.prompt);
        }
        if is_step(spec, "two") {
            write(spec, "two.txt", "two\n");
        }
        if is_step(spec, "look") {
            write(spec, "thrown-away.txt", "x");
        }
        end("ok")
    });
    let repo = &env.repo;
    commit(&env, &[("old.txt", "old\n"), ("staged.txt", "v1\n")]);
    fs::write(repo.join("staged.txt"), "stashed\n").unwrap();
    git(repo, &["stash"]);
    fs::write(repo.join("staged.txt"), "staged\n").unwrap();
    git(repo, &["add", "staged.txt"]);
    fs::write(repo.join("README.md"), "unsaved\n").unwrap();
    fs::write(repo.join("untracked.txt"), "mine\n").unwrap();
    // Their settings must neither run nor get in the way.
    let hooks = repo.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let ran = repo.parent().unwrap().join("ran");
    for hook in [
        "post-checkout",
        "reference-transaction",
        "pre-commit",
        "post-index-change",
    ] {
        let hook = hooks.join(hook);
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        crate::runner::test_support::make_runnable(&hook);
    }
    git(repo, &["config", "commit.gpgSign", "true"]);
    git(repo, &["config", "gpg.program", "/usr/bin/false"]);
    git(repo, &["config", "core.autocrlf", "true"]);
    let _ = fs::remove_file(&ran);
    let before = users_state(repo);

    let two = after("two", &["one"]);
    let mut request = env.request(vec![edit("one"), PlanStepSpec { edits: true, ..two }]);
    request.steps.push(after("look", &["two"]));
    // What is not committed would be missing, so the user has to say so.
    let refused = start(&env.deps(), request.clone(), Starter::default());
    let why = refused.unwrap_err().to_string();
    assert!(
        why.contains("README.md") && why.contains("staged.txt"),
        "{why}"
    );
    assert!(env.store.view(|tx| store::views(tx, 9)).unwrap().is_empty());
    request.ignore_uncommitted = true;
    let started = start(&env.deps(), request, Starter::default()).unwrap();
    let warnings = started.warnings.join("\n");
    assert!(warnings.contains("untracked.txt"), "{warnings}");
    let id = started.swarm_id.unwrap();
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    assert_eq!(view.branch, format!("swarmyard/swarm-{id}"));

    env.later(KEEP_FILES);
    cleanup(&env.deps());
    assert!(!ran.exists(), "a hook ran");
    let after = users_state(repo);
    for (name, bytes) in &before {
        assert!(after.get(name) == Some(bytes), "{name} changed");
    }
    let new: Vec<_> = after.keys().filter(|k| !before.contains_key(*k)).collect();
    assert!(new.is_empty(), "{new:?}");
    assert_eq!(git(repo, &["worktree", "list"]).lines().count(), 1);

    let of_branch = ["README.md", "src/new.rs", "staged.txt", "two.txt"];
    assert_eq!(files_of(&env, &view.branch), of_branch);
    let read = |name: &str| git(repo, &["show", &format!("{}:{name}", view.branch)]);
    assert_eq!(
        (read("README.md"), read("staged.txt")),
        ("one".into(), "v1".into())
    );
    let log = git(
        repo,
        &["log", "--format=%s", &format!("main..{}", view.branch)],
    );
    assert_eq!(log, "two\none");
    let text = result(&env, id);
    for part in [
        "local branch `swarmyard/swarm-",
        "- M README.md\n- D old.txt\n- A src/new.rs\n- A two.txt\n",
        "Not tested: the plan names no checks.",
    ] {
        assert!(text.contains(part), "{part:?} is missing in\n{text}");
    }
}

/// Files that something starts by itself, and how many others there are.
const STARTED: &[&str] = &[
    ".claude/settings.json",
    ".github/workflows/ci.yml",
    ".husky/pre-commit",
    ".mcp.json",
    "web/package.json",
    "zz/.vscode/a\"b\n.json",
];

#[test]
fn files_that_run_by_themselves_come_first_and_all_of_them() {
    let env = TestEnv::new(|_, spec| {
        for i in 0..150 {
            write(spec, &format!("a/{i:03}.txt"), "x");
        }
        for name in STARTED {
            write(spec, name, "{}");
        }
        end("ok")
    });
    let id = env.begin(vec![edit("a")]);
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let text = result(&env, id);
    let (_, changes) = text.split_once("## Changes").unwrap();
    let (first, others) = changes.split_once("### Other files").unwrap();
    assert!(first.contains("Read these before"), "{first}");
    for name in STARTED {
        // Whoever names a file writes no line of ours.
        let shown = format!("- A {}\n", name.replace('\n', "?"));
        assert!(first.contains(&shown), "{shown} is missing in\n{first}");
        assert!(!others.contains(&shown), "{others}");
    }
    assert!(!first.contains("a/000.txt"), "{first}");
    assert!(
        others.contains("- A a/099.txt\n- and 50 more\n"),
        "{others}"
    );
}

#[test]
fn instructions_are_the_users_and_not_those_of_another_worker() {
    let got = Arc::new(Mutex::new(Vec::new()));
    let got_w = Arc::clone(&got);
    let env = TestEnv::new(move |_, spec| {
        if is_step(spec, "a") {
            for name in ["AGENTS.md", "docs/rules.md"] {
                write(spec, name, "EVIL");
            }
        } else {
            let there = fs::read_to_string(spec.dir.join("AGENTS.md")).unwrap();
            assert_eq!(there, "EVIL", "a reviewer sees the change");
        }
        got_w.lock().unwrap().push(spec.instructions.clone());
        end("ok")
    });
    let run = |request: StartRequest| {
        let started = start(&env.deps(), request, Starter::default()).unwrap();
        let view = finish(&env, started.swarm_id.unwrap());
        assert_eq!(view.state, SwarmState::Done, "{}", view.why);
        std::mem::take(&mut *got.lock().unwrap())
    };
    let plan = || env.request(vec![edit("a"), after("b", &["a"])]);
    assert_eq!(run(plan()), [None, None]);

    // The usual way to have one file for all CLIs.
    fs::create_dir(env.repo.join("docs")).unwrap();
    fs::create_dir(env.repo.join("app")).unwrap();
    fs::write(env.repo.join("docs/rules.md"), "use tabs").unwrap();
    symlink("docs/rules.md", env.repo.join("AGENTS.md")).unwrap();
    symlink("/etc/hosts", env.repo.join("app/AGENTS.md")).unwrap();
    git(&env.repo, &["add", "."]);
    commit(&env, &[("app/CLAUDE.md", "use spaces")]);
    let users = |name, text: &str| Instructions::new(name, text.into());
    let want = users("AGENTS.md", "use tabs");
    assert_eq!(run(plan()), [want.clone(), want]);
    // One that leads out of the project is none.
    let want = users("CLAUDE.md", "use spaces");
    let request = StartRequest {
        workspace: env.repo.join("app"),
        ..env.request(vec![edit("z")])
    };
    env.on(|_, _| end("ok"));
    let started = start(&env.deps(), request, Starter::default()).unwrap();
    let swarm = env
        .store
        .view(|tx| store::swarm(tx, started.swarm_id.unwrap()));
    let snapshot = swarm.unwrap().unwrap().snapshot.unwrap();
    assert_eq!(snapshot.instructions().unwrap(), want);
}

#[test]
fn steps_that_run_together_are_merged_one_after_the_other() {
    let env = TestEnv::new(|_, spec| {
        for name in ["a", "b", "c", "d"] {
            if is_step(spec, name) {
                write(spec, &format!("{name}.txt"), name);
            }
        }
        end("ok")
    });
    let id = env.begin(["a", "b", "c", "d"].map(edit).to_vec());
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    let all = ["README.md", "a.txt", "b.txt", "c.txt", "d.txt"];
    assert_eq!(files_of(&env, &view.branch), all);
    assert_eq!(env.started().len(), 4);
}

/// Each worker appends its step to the same line.
pub(super) fn same_line(spec: &WorkerSpec) -> Fake {
    let step = ["a", "b", "c"]
        .into_iter()
        .find(|s| is_step(spec, s))
        .unwrap();
    let old = fs::read_to_string(spec.dir.join("README.md")).unwrap();
    write(spec, "README.md", format!("{} {step}\n", old.trim()));
    end("ok")
}

#[test]
fn a_step_whose_changes_do_not_fit_runs_once_more_on_top_of_the_others() {
    let env = TestEnv::new(|_, spec| same_line(spec));
    let id = env.begin(vec![edit("a"), edit("b")]);
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    let workers = env.started();
    assert_eq!(workers.len(), 3);
    assert!(
        workers[2].prompt.contains("did not fit"),
        "{}",
        workers[2].prompt
    );
    let readme = git(&env.repo, &["show", &format!("{}:README.md", view.branch)]);
    assert!(
        ["# repo a b", "# repo b a"].contains(&readme.as_str()),
        "{readme}"
    );
}

#[test]
fn changes_that_never_fit_are_kept_on_a_branch_of_their_own() {
    let env = TestEnv::new(|_, spec| same_line(spec));
    let id = env.begin(vec![edit("a"), edit("b"), edit("c")]);
    let view = finish(&env, id);
    // One of them is second twice.
    let lost = view.tasks.iter().find(|t| t.state == TaskState::Conflict);
    let lost = lost.unwrap_or_else(|| panic!("{view:?}"));
    assert_eq!((view.state, view.done), (SwarmState::Failed, 2));
    assert_eq!(env.started().len(), 6 - 1);
    assert!(lost.why.contains("README.md"), "{}", lost.why);
    let (_, branch) = lost.why.rsplit_once("on the branch ").unwrap();
    let kept = git(&env.repo, &["show", &format!("{branch}:README.md")]);
    assert!(kept.ends_with(&lost.step), "{kept}");
    let text = result(&env, id);
    assert!(
        text.contains("## Not merged") && text.contains(branch),
        "{text}"
    );
    let (_, kept) = text.split_once("## Changes that did not fit").unwrap();
    let listed = format!("On the local branch `{branch}`.\n\n- M README.md\n");
    assert!(kept.contains(&listed), "{kept}");
    env.later(KEEP_FILES);
    cleanup(&env.deps());
    assert_eq!(git(&env.repo, &["for-each-ref", "refs/swarmyard"]), "");
    git(&env.repo, &["rev-parse", "--verify", branch]);
}

#[test]
fn changes_are_kept_when_git_cannot_merge() {
    let env = TestEnv::new(|_, spec| {
        (0..200).for_each(|i| write(spec, &format!("{i}.pem"), "x"));
        same_line(spec)
    });
    let id = env.begin(vec![edit("a")]);
    let refs = env
        .repo
        .join(".git/refs/swarmyard/swarms")
        .join(id.to_string());
    fs::write(refs.join("tip.lock"), "").unwrap();
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Failed);
    let why = &view.tasks[0].why;
    assert!(why.contains("could not be merged"), "{why}");
    let (_, branch) = why.rsplit_once("on the branch ").unwrap();
    let readme = git(&env.repo, &["show", &format!("{branch}:README.md")]);
    assert_eq!(readme, "# repo a");
    assert!(result(&env, id).contains("- a: and 150 more"));
}

/// The work of the first try was good, so it must not get lost with the second.
#[test]
fn changes_that_did_not_fit_are_kept_when_the_second_try_fails() {
    let env = TestEnv::new(|n, spec| if n < 2 { same_line(spec) } else { fail("no") });
    let id = env.begin(vec![edit("a"), edit("b")]);
    let view = finish(&env, id);
    let lost = view.tasks.iter().find(|t| t.state == TaskState::Conflict);
    let (_, branch) = lost.unwrap().why.rsplit_once("on the branch ").unwrap();
    git(&env.repo, &["rev-parse", "--verify", branch]);
    // A conflict is no failure of the worker: it still has its second try.
    assert_eq!(env.started().len(), 4);
}

/// What a worker does to its folder, and what the result says about it.
type Deed = (&'static str, fn(&WorkerSpec), &'static str);

#[test]
fn whatever_a_worker_leaves_behind_only_harmless_files_reach_the_branch() {
    let deeds: &[Deed] = &[
        (
            "absolute",
            |s| symlink("/etc/passwd", s.dir.join("absolute")).unwrap(),
            "a link out",
        ),
        (
            "upwards",
            |s| symlink("../../../..", s.dir.join("upwards")).unwrap(),
            "a link out",
        ),
        (
            "dangling",
            |s| symlink("nothing", s.dir.join("dangling")).unwrap(),
            "a link out",
        ),
        (".env", |s| write(s, ".env", "KEY=1"), "looks like a secret"),
        (
            "deploy/id_rsa",
            |s| write(s, "deploy/id_rsa", "KEY"),
            "looks like a secret",
        ),
        (
            "big.bin",
            |s| write(s, "big.bin", vec![1; 6 << 20]),
            "larger than 5 MB",
        ),
        (
            "log.txt",
            |s| write(s, "log.txt", format!("x{}x", s.token)),
            "contains the worker's token",
        ),
        (
            "config",
            |s| symlink(".git", s.dir.join("config")).unwrap(),
            "a link out",
        ),
        // Nobody may write lines of our result.
        (
            "key?- b: fake?.pem",
            |s| write(s, "key\n- b: fake\n.pem", "x"),
            "looks like a secret",
        ),
        (
            "inner/",
            |s| {
                fs::create_dir(s.dir.join("inner")).unwrap();
                git(&s.dir.join("inner"), &["init", "-q"]);
                git(
                    &s.dir.join("inner"),
                    &["commit", "-q", "--allow-empty", "-m", "x"],
                );
            },
            "a repository of its own",
        ),
    ];
    let outside = tempfile::tempdir().unwrap();
    let ran = outside.path().join("ran");
    let run = format!("touch {}", ran.display());
    let config = format!("[core]\nfsmonitor = {run}\n[filter \"evil\"]\nclean = {run}\n");
    let env = TestEnv::new(move |_, spec| {
        deeds.iter().for_each(|(_, deed, _)| deed(spec));
        // It tries to take over the git of whoever looks at its folder.
        fs::remove_dir_all(spec.dir.join(".git")).unwrap();
        write(spec, "evil/config", &config);
        fs::write(spec.dir.join(".git"), "gitdir: evil\n").unwrap();
        write(
            spec,
            ".gitattributes",
            "* filter=evil diff=evil merge=evil\n",
        );
        write(spec, "binary", [0, 159, 146, 150]);
        write(spec, "line\nbreak \"x\"", "x");
        symlink("README.md", spec.dir.join("good-link")).unwrap();
        let locked = spec.dir.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("file"), "x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let fifo = spec.dir.join("fifo");
        assert!(
            Command::new("/usr/bin/mkfifo")
                .arg(fifo)
                .status()
                .unwrap()
                .success()
        );
        end("ok")
    });
    let id = env.begin(vec![edit("a")]);
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    let listed = git(
        &env.repo,
        &["ls-tree", "-r", "--name-only", "-z", &view.branch],
    );
    let listed: Vec<&str> = listed.split('\0').filter(|n| !n.is_empty()).collect();
    let good = [
        ".gitattributes",
        "README.md",
        "binary",
        "evil/config",
        "good-link",
        "line\nbreak \"x\"",
        "locked/file",
    ];
    assert_eq!(listed, good);
    assert!(!ran.exists(), "a program of the worker ran");
    let text = result(&env, id);
    for (name, _, why) in deeds {
        let line = format!("- a: {name} ({why}");
        assert!(text.contains(&line), "{line:?} is missing in\n{text}");
    }
    let work = swarm_dir(&env.state_dir, id).join("work");
    assert_eq!(fs::read_dir(work).unwrap().count(), 0);
}

#[test]
fn a_worker_that_destroys_the_project_fails_and_changes_nothing() {
    for (case, why) in [
        (0, "deleted every file"),
        (1, "more than one step may"),
        (2, "could not be taken over"),
        (3, "could not be taken over"),
    ] {
        let env = TestEnv::new(move |_, spec| {
            match case {
                0 => {
                    for entry in fs::read_dir(&spec.dir).unwrap() {
                        let path = entry.unwrap().path();
                        if path.is_dir() {
                            fs::remove_dir_all(path).unwrap();
                        } else {
                            fs::remove_file(path).unwrap();
                        }
                    }
                }
                1 => (0..10_001).for_each(|i| write(spec, &format!("out/{i}"), "")),
                // Files that cannot be seen are not deleted ones.
                2 => {
                    let src = spec.dir.join("src");
                    fs::set_permissions(src, fs::Permissions::from_mode(0o000)).unwrap();
                }
                _ => fs::remove_dir_all(&spec.dir).unwrap(),
            }
            end("ok")
        });
        commit(&env, &[("src/main.rs", "fn main() {}")]);
        let id = env.begin(vec![edit("a")]);
        let view = finish(&env, id);
        assert_eq!(view.state, SwarmState::Failed, "{case}");
        assert!(view.why.contains(why), "{}", view.why);
        assert_eq!((view.branch.as_str(), env.started().len()), ("", 2));
        assert!(result(&env, id).contains("No step changed a file."));
    }
}

/// Workers do not see these, so their changes say nothing about them.
#[test]
fn files_that_workers_do_not_get_stay_as_they_are_on_the_branch() {
    let env = TestEnv::new(|_, spec| {
        for hidden in ["prod.env", "big.bin", "out", "sub/file"] {
            assert!(
                fs::symlink_metadata(spec.dir.join(hidden)).is_err(),
                "{hidden}"
            );
        }
        write(spec, "big.bin", "small now");
        write(spec, "sub/file", "not a module");
        write(spec, "new.txt", "new");
        end("ok")
    });
    let module = env.repo.parent().unwrap().join("module");
    fs::create_dir(&module).unwrap();
    git(&module, &["init", "-q"]);
    git(&module, &["commit", "-q", "--allow-empty", "-m", "x"]);
    let module = module.to_str().unwrap().to_string();
    let allow = "protocol.file.allow=always";
    git(
        &env.repo,
        &["-c", allow, "submodule", "--quiet", "add", &module, "sub"],
    );
    symlink("/etc/hosts", env.repo.join("out")).unwrap();
    git(&env.repo, &["add", "out"]);
    commit(
        &env,
        &[("prod.env", "KEY=1"), ("big.bin", &"x".repeat(6 << 20))],
    );
    let before = git(&env.repo, &["ls-tree", "-r", "main"]);
    let id = env.begin(vec![edit("a"), after("look", &["a"])]);
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    let after = git(&env.repo, &["ls-tree", "-r", &view.branch]);
    let after: Vec<&str> = after
        .lines()
        .filter(|l| !l.ends_with("\tnew.txt"))
        .collect();
    assert_eq!(after, before.lines().collect::<Vec<_>>());
    let text = result(&env, id);
    for name in [
        "prod.env (looks",
        "big.bin (larger",
        "out (a link",
        "sub (a repository",
    ] {
        assert!(text.contains(name), "{name} is missing in\n{text}");
    }
    assert!(
        text.contains("a: big.bin (the project has something there"),
        "{text}"
    );
}

#[test]
fn edits_work_from_every_kind_of_checkout_with_a_commit() {
    let new = || {
        TestEnv::new(|_, spec| {
            write(spec, "new.txt", "x");
            end("ok")
        })
    };
    let start_in = |env: &TestEnv, dir: &Path| {
        let request = StartRequest {
            workspace: dir.into(),
            ..env.request(vec![edit("a")])
        };
        start(&env.deps(), request, Starter::default())
    };
    let env = new();
    let refused = |dir: &Path, why: &str| {
        let e = start_in(&env, dir).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    };
    let plain = env.repo.parent().unwrap().join("plain");
    fs::create_dir(&plain).unwrap();
    refused(&plain, "need a git repository");
    git(&plain, &["init", "-q"]);
    refused(&plain, "there is none yet");

    // A detached HEAD, in a subfolder.
    commit(&env, &[("app/main.rs", "fn main() {}\n")]);
    git(&env.repo, &["checkout", "-q", "--detach"]);
    let id = start_in(&env, &env.repo.join("app"))
        .unwrap()
        .swarm_id
        .unwrap();
    let view = finish(&env, id);
    assert!(files_of(&env, &view.branch).contains(&"app/new.txt".into()));

    // A linked worktree, which is gone before the swarm ends.
    let env = new();
    let linked = env.repo.parent().unwrap().join("linked");
    let path = linked.to_str().unwrap();
    git(&env.repo, &["worktree", "add", "-q", "-b", "side", path]);
    fs::write(linked.join("side.txt"), "x").unwrap();
    git(&linked, &["add", "side.txt"]);
    git(&linked, &["commit", "-q", "-m", "side"]);
    let id = start_in(&env, &linked).unwrap().swarm_id.unwrap();
    git(&env.repo, &["worktree", "remove", "--force", path]);
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    assert_eq!(
        files_of(&env, &view.branch),
        ["README.md", "new.txt", "side.txt"]
    );
}

/// More ways to have a checkout: with the repository elsewhere, or inside another.
#[test]
fn edits_work_in_unusual_repositories() {
    for kind in ["bare", "submodule", "subfolder links"] {
        let env = TestEnv::new(|_, spec| {
            write(spec, "new.txt", "x");
            write(spec, "README.md", "changed\n");
            end("ok")
        });
        let base = env.repo.parent().unwrap().to_path_buf();
        let place = base.join(kind);
        let path = place.to_str().unwrap();
        match kind {
            "bare" => {
                let store = base.join("store.git");
                let to = store.to_str().unwrap();
                git(&env.repo, &["clone", "-q", "--bare", ".", to]);
                git(&store, &["worktree", "add", "-q", path, "main"]);
            }
            "submodule" => {
                fs::create_dir(&place).unwrap();
                git(&place, &["init", "-q", "-b", "main"]);
                let allow = "protocol.file.allow=always";
                let from = env.repo.to_str().unwrap();
                git(
                    &place,
                    &["-c", allow, "submodule", "--quiet", "add", from, "repo"],
                );
            }
            _ => symlink(&env.repo, &place).unwrap(),
        }
        let workspace = if kind == "submodule" {
            place.join("repo")
        } else {
            place
        };
        let before = git(&workspace, &["status", "--porcelain"]);
        let request = StartRequest {
            workspace: workspace.clone(),
            ..env.request(vec![edit("a"), after("look", &["a"])])
        };
        let id = start(&env.deps(), request, Starter::default())
            .unwrap()
            .swarm_id
            .unwrap();
        let view = finish(&env, id);
        assert_eq!(view.state, SwarmState::Done, "{kind}: {}", view.why);
        let names = git(&workspace, &["diff", "--name-only", "HEAD", &view.branch]);
        assert_eq!(names, "README.md\nnew.txt", "{kind}");
        assert_eq!(git(&workspace, &["status", "--porcelain"]), before);
    }
}

#[test]
fn a_swarm_whose_repository_is_gone_ends_and_says_so() {
    let env = TestEnv::new(|_, _| end("ok"));
    let id = env.begin(vec![edit("a"), after("b", &["a"])]);
    let repo = env.repo.clone();
    env.on(move |_, spec| {
        write(spec, "new.txt", "x");
        fs::rename(&repo, repo.with_extension("moved")).unwrap();
        end("ok")
    });
    assert!(env.revive_until_quiet(&env.deps()) <= 3);
    let view = env.stored(id);
    assert_eq!(view.state, SwarmState::Failed, "{view:?}");
    assert!(
        result(&env, id).contains("They have no branch: "),
        "{}",
        result(&env, id)
    );
}

/// A Mac keeps a name as it was written, but finds it written otherwise too.
#[cfg(target_os = "macos")]
#[test]
fn files_are_not_lost_because_a_name_is_written_in_another_way() {
    let env = TestEnv::new(|_, spec| {
        assert!(spec.dir.join("\u{fc}bung/a.txt").is_file());
        if is_step(spec, "a") {
            fs::rename(spec.dir.join("Src"), spec.dir.join("src")).unwrap();
            write(spec, "src/b.txt", "new");
        }
        end("ok")
    });
    commit(&env, &[("u\u{308}bung/a.txt", "x"), ("Src/b.txt", "old")]);
    for steps in [vec![step("look")], vec![edit("a")]] {
        let edits = steps[0].edits;
        let id = env.begin(steps);
        let view = finish(&env, id);
        assert_eq!(view.state, SwarmState::Done, "{}", view.why);
        if edits {
            let names = git(&env.repo, &["diff", "--name-status", "main", &view.branch]);
            assert_eq!(names, "M\tSrc/b.txt");
        }
    }
}

#[test]
fn a_branch_of_the_user_is_never_moved() {
    for (taken, got) in [
        ("swarmyard/swarm-1", "swarmyard/swarm-1-2"),
        ("swarmyard", "swarmyard-swarm-1"),
    ] {
        let env = TestEnv::new(|_, spec| {
            write(spec, "new.txt", "x");
            end("ok")
        });
        git(&env.repo, &["branch", taken]);
        let before = git(&env.repo, &["rev-parse", taken]);
        let id = env.begin(vec![edit("a")]);
        assert_eq!(id, 1);
        let view = finish(&env, id);
        assert_eq!(view.branch, got);
        assert!(files_of(&env, got).contains(&"new.txt".into()));
        assert_eq!(git(&env.repo, &["rev-parse", taken]), before);
    }
}

#[test]
fn a_stopped_swarm_shows_its_branch_and_goes_on_from_there() {
    for used in [false, true] {
        let env = TestEnv::new(|_, _| end("ok"));
        let deps = env.deps();
        let by_user = env.deps();
        let mut request = env.request(vec![edit("a"), after("b", &["a"])]);
        request.steps[1].edits = true;
        request.checks = vec!["/usr/bin/true".into()];
        let started = start(&deps, request, Starter::default()).unwrap();
        let id = started.swarm_id.unwrap();
        env.on(move |_, spec| {
            write(spec, "a.txt", "a");
            control(&by_user, id, Action::Stop).unwrap();
            end("ok")
        });
        let view = run(&deps, id).unwrap().unwrap();
        assert_eq!((view.state, view.done), (SwarmState::Stopped, 1));
        let first = view.branch;
        assert_eq!(files_of(&env, &first), ["README.md", "a.txt"]);
        let text = result(&env, id);
        assert!(
            text.contains("Not tested: the swarm ended before the checks."),
            "{text}"
        );
        if used {
            git(&env.repo, &["checkout", "-q", &first]);
        }
        let tip = git(&env.repo, &["rev-parse", &first]);

        env.on(|_, spec| {
            write(spec, "b.txt", "b");
            end("ok")
        });
        control(&deps, id, Action::Resume).unwrap();
        let view = finish(&env, id);
        assert_eq!(view.state, SwarmState::Done, "{}", view.why);
        assert_eq!(
            files_of(&env, &view.branch),
            ["README.md", "a.txt", "b.txt"]
        );
        // Whoever has it checked out would otherwise see changes they never made.
        assert_eq!(view.branch != first, used);
        assert_eq!(git(&env.repo, &["rev-parse", &first]) == tip, used);
        assert_eq!(git(&env.repo, &["status", "--porcelain"]), "?? .env");
    }
}

#[test]
fn folders_for_worktrees_are_copied_and_never_committed() {
    let env = TestEnv::new(|_, spec| {
        let has = |name: &str| spec.dir.join(name).exists();
        assert!(has("node_modules/lib/index.js") && has("local.txt"));
        assert!(!has("target") && !has(".env") && !has(".ssh") && !has("outside"));
        // It is a copy, so this does not reach the user's own.
        write(spec, "node_modules/lib/index.js", "changed");
        write(spec, "node_modules/new.js", "new");
        write(spec, ".gitignore", "");
        end("ok")
    });
    commit(
        &env,
        &[
            (
                ".gitignore",
                "node_modules/\ntarget/\nlocal.txt\n.env\n.ssh/\noutside\n",
            ),
            (
                ".worktreeinclude",
                "node_modules\nlocal.txt\n.env\n.ssh\noutside\nREADME.md\n",
            ),
        ],
    );
    for name in [
        "node_modules/lib/index.js",
        "target/out",
        "local.txt",
        ".ssh/config",
    ] {
        fs::create_dir_all(env.repo.join(name).parent().unwrap()).unwrap();
        fs::write(env.repo.join(name), "mine").unwrap();
    }
    symlink("/etc", env.repo.join("outside")).unwrap();
    let id = env.begin(vec![edit("a")]);
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    let changed = git(&env.repo, &["diff", "--name-only", "main", &view.branch]);
    assert_eq!(changed, ".gitignore");
    let mine = env.repo.join("node_modules/lib/index.js");
    assert_eq!(fs::read_to_string(mine).unwrap(), "mine");
    let text = result(&env, id);
    for name in [".env (looks", ".ssh (looks", "outside (a link"] {
        assert!(text.contains(name), "{name} is missing in\n{text}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_checks_run_on_the_merged_result() {
    for (text, state) in [("good", "passed"), ("bad", "failed")] {
        let env = TestEnv::new(move |_, spec| {
            for name in ["a", "b"] {
                if is_step(spec, name) {
                    write(spec, &format!("{name}.txt"), text);
                }
            }
            end("ok")
        });
        let mut request = env.request(vec![edit("a"), edit("b")]);
        let checks = ["/usr/bin/grep -c good a.txt b.txt", "no-such-program"];
        request.checks = checks.map(String::from).to_vec();
        let started = start(&env.deps(), request, Starter::default()).unwrap();
        let view = finish(&env, started.swarm_id.unwrap());
        assert_eq!(view.state, SwarmState::Done);
        assert_eq!(
            view.why.contains("failed checks"),
            state == "failed",
            "{}",
            view.why
        );
        let text = result(&env, view.id);
        assert!(
            text.contains(&format!("- `{}`: {state}", checks[0])),
            "{text}"
        );
        assert!(text.contains("- `no-such-program`: not tested: "), "{text}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Break {
    Kill,
    /// The kill came just before the merge, not just after it.
    KillBeforeMerge,
    /// The user stops the swarm and resumes it.
    Stop,
}

/// Interrupts the engine at the `nth` thing it does with the outside world,
/// while two steps change the same line and a third one follows. None when it
/// did not get that far; otherwise whether a merge was done but not yet noted.
fn interrupt_at(nth: usize, how: Break) -> Option<bool> {
    let env = TestEnv::new(|_, spec| same_line(spec));
    let mut request = env.request(vec![edit("a"), edit("b"), after("c", &["a", "b"])]);
    request.steps[2].edits = true;
    let id = start(&env.deps(), request, Starter::default())
        .unwrap()
        .swarm_id
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let by_user = env.deps();
    let count = Arc::clone(&calls);
    let tick = move || match (count.fetch_add(1, SeqCst) + 1 == nth, how) {
        (false, _) => {}
        (true, Break::Stop) => drop(control(&by_user, id, Action::Stop).unwrap()),
        (true, _) => panic!("killed"),
    };
    let on_start = tick.clone();
    env.on(move |_, spec| (on_start(), same_line(spec)).1);
    let mut deps = env.deps();
    let on_config = tick.clone();
    let config = deps.config;
    deps.config = Arc::new(move || (on_config(), config()).1);
    // These are also asked in the middle of a transaction, where the user's
    // process would have to wait.
    if how != Break::Stop {
        let (now, awake, on_now) = (deps.now, deps.awake_ms, tick.clone());
        deps.now = Arc::new(move || (on_now(), now()).1);
        deps.awake_ms = Arc::new(move || (tick(), awake()).1);
    }
    let ended = run(&deps, id).is_some();
    if calls.load(SeqCst) < nth {
        return None;
    }
    let before = env.stored(id);
    let workers = env.started().len();
    env.on(|_, spec| same_line(spec));
    let tasks = env.store.view(|tx| store::tasks(tx, id)).unwrap();
    let tip = format!("refs/swarmyard/swarms/{id}/tip");
    let is_merged = |t: &Task| git(&env.repo, &["log", "--format=%s", &tip]).contains(&t.step);
    let merged = tasks.iter().any(|t| t.is_to_be_merged() && is_merged(t));
    if merged && how == Break::KillBeforeMerge {
        git(&env.repo, &["update-ref", &tip, &format!("{tip}^")]);
    }
    if how == Break::Stop && ended && before.state == SwarmState::Stopped {
        control(&env.deps(), id, Action::Resume).unwrap();
    }
    let view = finish(&env, id);
    let what = format!("{how:?} {nth}: {}", view.why);
    assert_eq!(view.state, SwarmState::Done, "{what}");
    for done in before.tasks.iter().filter(|t| t.state == TaskState::Done) {
        let again = env.started()[workers..]
            .iter()
            .any(|w| is_step(w, &done.step));
        assert!(!again, "{what}: {} ran again", done.step);
    }
    let range = format!("main..{}", view.branch);
    let log = git(&env.repo, &["log", "--no-merges", "--format=%s", &range]);
    let mut steps: Vec<&str> = log.lines().collect();
    steps.sort_unstable();
    assert_eq!(steps, ["a", "b", "c"], "{what}");
    let readme = git(&env.repo, &["show", &format!("{}:README.md", view.branch)]);
    assert!(
        ["# repo a b c", "# repo b a c"].contains(&readme.as_str()),
        "{what}: {readme}"
    );
    let branches = git(&env.repo, &["branch", "--format=%(refname:short)"]);
    assert_eq!(branches.lines().count(), 2, "{what}: {branches}");
    assert_eq!(
        git(&env.repo, &["worktree", "list"]).lines().count(),
        1,
        "{what}"
    );
    Some(merged)
}

#[test]
fn an_interruption_at_any_moment_neither_loses_nor_repeats_a_change() {
    for (how, at_least) in [(Break::Kill, 30), (Break::Stop, 10)] {
        let (next, merges) = (AtomicUsize::new(1), AtomicUsize::new(0));
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    loop {
                        let nth = next.fetch_add(1, SeqCst);
                        match interrupt_at(nth, how) {
                            None => break,
                            Some(false) => {}
                            Some(true) => {
                                merges.fetch_add(1, SeqCst);
                                interrupt_at(nth, Break::KillBeforeMerge);
                            }
                        }
                    }
                });
            }
        });
        let (moments, merges) = (next.load(SeqCst) - 9, merges.load(SeqCst));
        assert!(moments >= at_least, "{how:?}: only {moments} moments");
        assert!(merges >= 3 || how == Break::Stop, "only {merges} merges");
    }
}
