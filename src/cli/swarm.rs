//! `swarmyard swarm` for people, and the hidden `swarmyard swarm-run`, the process
//! of one swarm.

use crate::cli::{CliEnv, CliError, Flag, abs_path, executable_path, parse_common_flags};
use crate::cli::{ConfigSource, parse_flags};
use crate::provider::product_name;
use crate::runner::worker::{CliWorkers, end_leftover};
use crate::store::Store;
use crate::supervise::start_detached;
use crate::swarm::saved;
use crate::swarm::{
    self, Action, StartRequest, Started, Starter, SwarmDeps, SwarmState, SwarmView,
};
use crate::{APP_NAME, chooser};
use serde::Serialize;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Set for the workers and advisors of a run, which never start work of their own.
const WORKER_ENV: &[&str] = &[crate::TOKEN_ENV, crate::ADVISOR_ENV];

const USAGE: &str = "swarm <command> [--json]
  start        start a swarm; the plan comes as JSON on stdin
  list         list the last swarms
  show <id>    show a swarm and its result
  wait <id>    wait for its end [--after-change N] [--wait-seconds S]
  stop <id>    stop it at once
  pause <id>   let its running workers finish and start nothing new
  resume <id>  let a paused or stopped swarm go on
  message <id> <all|coord|step> <text>
               write to its workers, or to the session that started it
  save <id> <name> [--replace]
               keep its plan under a name
  saved        list the saved swarms
  run <name> [--project DIR]
               start a saved swarm, by default in this folder";

/// The outside world of a swarm, for every command and server that has one.
pub(crate) fn deps(
    env: &CliEnv,
    config: ConfigSource,
    store: Store,
) -> Result<SwarmDeps, CliError> {
    deps_with_binary(env, config, store, Some(executable_path()?))
}

/// Builds `SwarmDeps` for the desktop app using a resolved `swarmyard` CLI binary.
pub fn deps_for_binary(
    env: &CliEnv,
    store: Store,
    binary: Option<PathBuf>,
) -> Result<SwarmDeps, CliError> {
    deps_with_binary(env, env.config_source(), store, binary)
}

fn deps_with_binary(
    env: &CliEnv,
    config: ConfigSource,
    store: Store,
    binary: Option<PathBuf>,
) -> Result<SwarmDeps, CliError> {
    let db_path = abs_path(store.path())?;
    let config_path = abs_path(&env.config_file())?;
    let state_dir = db_path.parent().unwrap_or(Path::new("/")).to_path_buf();
    let workers = CliWorkers {
        binary: binary.clone().unwrap_or_else(|| PathBuf::from(APP_NAME)),
        db_path: db_path.clone(),
        config_path: config_path.clone(),
        search_path: std::env::var_os("PATH"),
    };
    let (engine_store, engine_dir) = (store.clone(), state_dir.clone());
    let launch = move |id: i64| {
        let Some(ref bin) = binary else {
            return Err(
                "the swarmyard command-line program could not be found in PATH".to_string(),
            );
        };
        let path = swarm::search_path(&engine_store, id).map_err(|e| e.to_string())?;
        let dir = swarm::git::swarm_dir(&engine_dir, id);
        let mut env = vec![
            (crate::DB_ENV, db_path.as_os_str()),
            (crate::CONFIG_ENV, config_path.as_os_str()),
        ];
        if !path.is_empty() {
            env.push(("PATH", OsStr::new(&path)));
        }
        let input = id.to_string();
        start_detached(
            bin,
            &["swarm-run"],
            input.as_bytes(),
            &env,
            &dir.join("engine.log"),
        )
        .map(drop)
    };
    let clock = Instant::now();
    Ok(SwarmDeps {
        store,
        state_dir,
        config,
        readers: env.readers.clone(),
        notifier: Arc::clone(&env.notifier),
        now: Arc::clone(&env.now),
        // On macOS an `Instant` does not count the time asleep.
        awake_ms: Arc::new(move || clock.elapsed().as_millis() as i64),
        chooser: Some(Arc::new(chooser::from_config)),
        workers: Arc::new(workers),
        end_leftover: Arc::new(end_leftover),
        launch_engine: Arc::new(launch),
        keep_awake: cfg!(target_os = "macos"),
    })
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    run_in(env, args, &|name| std::env::var_os(name))
}

fn run_in(env: &mut CliEnv, args: &[String], var: &dyn Fn(&str) -> Option<OsString>) -> i32 {
    let (command, rest) = match args.split_first() {
        Some((command, rest)) => (command.as_str(), rest),
        None => ("", args),
    };
    let wait_flags = [Flag::Value("after-change"), Flag::Value("wait-seconds")];
    let mut flags = vec![Flag::Bool("json")];
    let needs_id = match command {
        "message" | "save" | "saved" | "run" => {
            return named(env, command, rest, var);
        }
        "start" | "list" => false,
        "wait" => {
            flags.extend(wait_flags);
            true
        }
        "show" | "stop" | "pause" | "resume" => true,
        _ => return usage(env, ""),
    };
    let (pos, flags) = match parse(env, rest, &flags) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let id = match pos.as_slice() {
        [] if !needs_id => 0,
        [id] if needs_id => match id.parse::<i64>() {
            Ok(id) if id > 0 => id,
            _ => return usage(env, &format!("{id:?} is not the number of a swarm")),
        },
        _ => return usage(env, ""),
    };
    let json = flags.contains_key("json");
    let result = match command {
        "start" => match var_of_worker(var) {
            Some(name) => Err(format!(
                "a worker or an advisor cannot start a swarm ({name} is set)"
            )),
            None => {
                let mut plan = String::new();
                let read = env
                    .stdin
                    .read_to_string(&mut plan)
                    .map_err(|e| e.to_string());
                let parsed = read.and_then(|_| {
                    serde_json::from_str::<StartRequest>(&plan).map_err(|e| e.to_string())
                });
                match parsed {
                    Ok(request) => with_deps(env, |env, deps| {
                        let started = swarm::start(deps, request, Starter::default())?;
                        print(env, json, &started, print_started);
                        Ok(())
                    }),
                    Err(e) => return usage(env, &format!("the plan on stdin is not valid: {e}")),
                }
            }
        },
        "list" => with_deps(env, |env, deps| {
            let views = swarm::list(deps, 50)?;
            print(env, json, &views, |w, views| {
                if views.is_empty() {
                    return writeln!(w, "no swarms");
                }
                views.iter().try_for_each(|v| print_line(w, v))
            });
            Ok(())
        }),
        "wait" => {
            let after = number(&flags, "after-change").unwrap_or(Ok(0.0));
            let seconds = number(&flags, "wait-seconds").transpose();
            let (after, seconds) = match (after, seconds) {
                (Ok(after), Ok(seconds)) => (after as i64, seconds),
                (Err(e), _) | (_, Err(e)) => return usage(env, &e),
            };
            with_deps(env, |env, deps| {
                let step = Duration::from_secs_f64(seconds.unwrap_or(30.0));
                let mut view = swarm::wait(deps, id, after, step)?;
                while seconds.is_none() && view.state == SwarmState::Running {
                    view = swarm::wait(deps, id, view.change, step)?;
                }
                show(env, json, deps, &view)
            })
        }
        "resume" => match var_of_worker(var) {
            Some(name) => Err(format!(
                "a worker or an advisor cannot resume a swarm ({name} is set)"
            )),
            None => with_deps(env, |env, deps| {
                let view = swarm::control(deps, id, Action::Resume)?;
                show(env, json, deps, &view)
            }),
        },
        _ => with_deps(env, |env, deps| {
            let view = match command {
                "stop" => swarm::control(deps, id, Action::Stop)?,
                "pause" => swarm::control(deps, id, Action::Pause)?,
                _ => swarm::show(deps, id)?,
            };
            show(env, json, deps, &view)
        }),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(env.stderr, "{e}");
            1
        }
    }
}

/// The commands that take more than the number of a swarm. They write or start
/// something, so a worker may use none but the list.
fn named(
    env: &mut CliEnv,
    command: &str,
    args: &[String],
    var: &dyn Fn(&str) -> Option<OsString>,
) -> i32 {
    let flags = [
        Flag::Bool("json"),
        Flag::Bool("replace"),
        Flag::Value("project"),
    ];
    let (pos, flags) = match parse(env, args, &flags) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let pos: Vec<&str> = pos.iter().map(String::as_str).collect();
    let number = |id: &str| id.parse::<i64>().ok().filter(|id| *id > 0);
    if command != "saved"
        && let Some(name) = var_of_worker(var)
    {
        let _ = writeln!(
            env.stderr,
            "a worker or an advisor cannot do this ({name} is set)"
        );
        return 1;
    }
    let json = flags.contains_key("json");
    let folder = saved::folder(&env.config_file());
    let result = match (command, pos.as_slice()) {
        ("message", [id, to, text @ ..]) if number(id).is_some() && !text.is_empty() => {
            let (id, text) = (number(id).unwrap_or_default(), text.join(" "));
            with_deps(env, |env, deps| {
                let hub = crate::hub::Hub::new(deps.store.clone(), Arc::clone(&deps.now));
                let sent = hub.post_from_session(id, to, &text)?;
                print(env, json, &sent, |w, _| writeln!(w, "sent"));
                Ok(())
            })
        }
        ("save", [id, name @ ..]) if number(id).is_some() && !name.is_empty() => {
            let (id, name) = (number(id).unwrap_or_default(), name.join(" "));
            let replace = flags.contains_key("replace");
            with_deps(env, |env, deps| {
                let kept = swarm::save(deps, &folder, id, &name, replace)?;
                print(env, json, &kept, |w, k| writeln!(w, "saved in {}", k.path));
                Ok(())
            })
        }
        ("saved", []) => {
            let all = saved::list(&folder);
            print(env, json, &all, |w, all| {
                if all.is_empty() {
                    return writeln!(w, "no saved swarms");
                }
                (all.iter()).try_for_each(|s| writeln!(w, "{}: {}", s.name, s.goal))
            });
            Ok(())
        }
        ("run", name) if !name.is_empty() => {
            let name = name.join(" ");
            let project = match flags.get("project") {
                Some(dir) => abs_path(Path::new(dir)).map_err(|e| e.to_string()),
                None => std::env::current_dir().map_err(|e| e.to_string()),
            };
            project.and_then(|project| {
                with_deps(env, |env, deps| {
                    let request = saved::load(&folder, &name, &project)?;
                    let started = swarm::start(deps, request, Starter::default())?;
                    print(env, json, &started, print_started);
                    Ok(())
                })
            })
        }
        _ => return usage(env, ""),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(env.stderr, "{e}");
            1
        }
    }
}

fn usage(env: &mut CliEnv, why: &str) -> i32 {
    if !why.is_empty() {
        let _ = writeln!(env.stderr, "{why}");
    }
    let _ = writeln!(env.stderr, "usage: {APP_NAME} {USAGE}");
    2
}

type Parsed = (Vec<String>, HashMap<&'static str, String>);

/// Flags may also come after the number of the swarm.
fn parse(env: &mut CliEnv, args: &[String], extra: &[Flag]) -> Result<Parsed, i32> {
    let (mut pos, mut flags) = parse_flags(env, args, true, extra)?;
    if pos.len() > 1 {
        let (more, after) = parse_flags(env, &pos.split_off(1), true, extra)?;
        pos.extend(more);
        flags.extend(after);
    }
    Ok((pos, flags))
}

fn number(flags: &HashMap<&str, String>, name: &str) -> Option<Result<f64, String>> {
    let text = flags.get(name)?;
    let valid = |n: &f64| (0.0..=1e9).contains(n);
    Some(
        text.parse()
            .ok()
            .filter(valid)
            .ok_or_else(|| format!("--{name} {text:?} is not valid")),
    )
}

fn var_of_worker(var: &dyn Fn(&str) -> Option<OsString>) -> Option<&'static str> {
    (WORKER_ENV.iter().copied()).find(|name| match var(name) {
        Some(value) if *name == crate::ADVISOR_ENV => value == "1",
        value => value.is_some_and(|v| !v.is_empty()),
    })
}

fn with_deps(
    env: &mut CliEnv,
    work: impl FnOnce(&mut CliEnv, &SwarmDeps) -> Result<(), swarm::SwarmError>,
) -> Result<(), String> {
    let (_, store) = env.open().map_err(|e| e.to_string())?;
    let deps = deps(env, env.config_source(), store).map_err(|e| e.to_string())?;
    work(env, &deps).map_err(|e| e.to_string())
}

fn print<T: Serialize>(
    env: &mut CliEnv,
    json: bool,
    value: &T,
    text: impl FnOnce(&mut dyn Write, &T) -> io::Result<()>,
) {
    let _ = match json {
        true => serde_json::to_writer_pretty(&mut env.stdout, value)
            .map_err(io::Error::from)
            .and_then(|()| writeln!(env.stdout)),
        false => text(&mut env.stdout, value),
    };
}

fn print_started(w: &mut dyn Write, started: &Started) -> io::Result<()> {
    let workers = started.workers_planned;
    match started.swarm_id {
        None => {
            let (max, share) = (
                started.limits.max_total_workers,
                started.limits.weekly_share,
            );
            writeln!(
                w,
                "the plan is good: {workers} workers or more, at most {max}, and {share}% of a week"
            )?;
        }
        Some(id) => writeln!(
            w,
            "swarm {id} started with {workers} workers or more; wait with `{APP_NAME} swarm wait {id}`"
        )?,
    }
    started
        .warnings
        .iter()
        .try_for_each(|warning| writeln!(w, "warning: {warning}"))
}

fn show(
    env: &mut CliEnv,
    json: bool,
    deps: &SwarmDeps,
    view: &SwarmView,
) -> Result<(), swarm::SwarmError> {
    let result = swarm::result_text(deps, view.id)?;
    print(env, json, view, |w, view| {
        print_line(w, view)?;
        writeln!(w, "  project: {}", view.project)?;
        if let Some(at) = view.resume_at {
            writeln!(w, "  goes on at: {at}")?;
        }
        if !view.branch.is_empty() {
            writeln!(w, "  branch: {}", view.branch)?;
        }
        for t in &view.tasks {
            write!(w, "  - {}: {}", t.label(), swarm::name_of(t.state))?;
            if !t.model.is_empty() {
                write!(w, " [{} ({})]", t.model, product_name(&t.provider))?;
            }
            writeln!(w, "{}", why(&t.why))?;
        }
        match &result {
            Some(text) => writeln!(w, "\n{text}\n{}", view.result_path),
            None => Ok(()),
        }
    });
    Ok(())
}

fn print_line(w: &mut dyn Write, v: &SwarmView) -> io::Result<()> {
    let (state, why) = (swarm::name_of(v.state), why(&v.why));
    writeln!(
        w,
        "swarm {}: {state}, {} of {} done: {}{why}",
        v.id, v.done, v.total, v.goal
    )
}

fn why(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!(" ({text})")
    }
}

/// `swarmyard swarm-run`, with the number of the swarm on stdin.
pub fn run_swarm_run(env: &mut CliEnv, args: &[String]) -> i32 {
    let mut input = String::new();
    let read = (&mut env.stdin).take(32).read_to_string(&mut input);
    let (Ok([]), Ok(_), Ok(id)) = (
        parse_common_flags(env, args, false).as_deref(),
        read,
        input.trim().parse(),
    ) else {
        let _ = writeln!(env.stderr, "the number of the swarm comes on stdin");
        return 2;
    };
    // The engine reads the settings: when they are broken it has to count that.
    let run = Store::open(&env.db_path)
        .map_err(CliError::from)
        .and_then(|store| {
            let deps = deps(env, env.config_source(), store)?;
            swarm::run_engine(&deps, id).map_err(|e| CliError::Message(e.to_string()))
        });
    match run {
        Ok(_) => 0,
        Err(e) => {
            let _ = writeln!(env.stderr, "swarm {id}: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;
    use crate::runner::test_support::SharedBuf;
    use serde_json::{Value, json};
    use std::path::PathBuf;

    struct World {
        dir: tempfile::TempDir,
    }

    impl World {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("project")).unwrap();
            std::fs::write(dir.path().join("config.yaml"), crate::config::DEFAULT_YAML).unwrap();
            Self { dir }
        }

        fn db(&self) -> PathBuf {
            self.dir.path().join("swarmyard.db")
        }

        fn env(&self, stdin: &str) -> (CliEnv, SharedBuf, SharedBuf) {
            let (mut env, out, err) = test_cli_env(stdin);
            env.db_path = self.db();
            env.config_path = self.dir.path().join("config.yaml");
            for name in ["claude", "codex", "antigravity"] {
                let reader = crate::provider::antigravity::AntigravityReader::new();
                env.readers.insert(name.into(), Arc::new(reader));
            }
            (env, out, err)
        }

        /// The exit code, stdout and stderr of `swarmyard swarm <args>`.
        fn swarm(&self, args: &str, stdin: &str) -> (i32, String, String) {
            let (mut env, out, err) = self.env(stdin);
            let args: Vec<String> = args.split_whitespace().map(String::from).collect();
            let code = run_in(&mut env, &args, &|_| None);
            (code, out.to_string_lossy(), err.to_string_lossy())
        }

        fn plan(&self, dry_run: bool) -> String {
            let step =
                json!({"id": "a", "kind": "exploration", "difficulty": "low", "prompt": "p"});
            let project = self.dir.path().join("project");
            json!({"workspace": project, "name": "Look", "goal": "Look", "steps": [step], "dry_run": dry_run})
                .to_string()
        }

        /// Starts a swarm whose engine is never launched.
        fn seed(&self) -> i64 {
            let (env, ..) = self.env("");
            let store = Store::open(self.db()).unwrap();
            let mut deps = deps(&env, env.config_source(), store).unwrap();
            deps.launch_engine = Arc::new(|_| Ok(()));
            let request = serde_json::from_str(&self.plan(false)).unwrap();
            swarm::start(&deps, request, Starter::default())
                .unwrap()
                .swarm_id
                .unwrap()
        }
    }

    #[test]
    fn workers_and_advisors_start_no_swarm() {
        assert_eq!(var_of_worker(&|_| None), None);
        let set = |name: &'static str, value: &'static str| {
            var_of_worker(&move |n| (n == name).then(|| value.into()))
        };
        assert_eq!(set(crate::ADVISOR_ENV, "0"), None);
        for name in WORKER_ENV {
            assert_eq!(set(name, "1"), Some(*name));
        }
        let world = World::new();
        let (mut env, _, err) = world.env(&world.plan(false));
        let agent = |n: &str| (n == crate::TOKEN_ENV).then(|| "1".into());
        assert_eq!(run_in(&mut env, &["start".into()], &agent), 1);
        assert!(err.to_string_lossy().contains("cannot start a swarm"));
        let (mut env2, _, err2) = world.env("");
        assert_eq!(run_in(&mut env2, &["resume".into(), "1".into()], &agent), 1);
        assert!(err2.to_string_lossy().contains("cannot resume a swarm"));
        assert!(!world.db().exists());
    }

    #[test]
    fn a_dry_run_checks_the_plan_and_starts_nothing() {
        let world = World::new();
        let (code, out, err) = world.swarm("start --json", &world.plan(true));
        assert_eq!(code, 0, "{err}");
        let started: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(started["workers_planned"], 1);
        assert!(started["swarm_id"].is_null());
        assert_eq!(world.swarm("list --json", "").1.trim(), "[]");
        assert!(world.swarm("list", "").1.contains("no swarms"));

        let unknown = world.plan(true).replace("\"goal\"", "\"aim\":1,\"goal\"");
        let (code, _, err) = world.swarm("start", &unknown);
        assert!(code == 2 && err.contains("aim"), "{err}");
        let edits = world.plan(true).replace("\"id\"", "\"edits\":true,\"id\"");
        let (code, _, err) = world.swarm("start", &edits);
        assert!(code == 1 && err.contains("edits"), "{err}");
    }

    #[test]
    fn people_look_at_a_swarm_and_stop_it() {
        let world = World::new();
        let id = world.seed();
        // The engine of the seeded swarm lives, as far as others can see.
        let dir = swarm::git::swarm_dir(world.dir.path(), id);
        let engine = std::fs::File::open(dir.join("engine.lock")).unwrap();
        engine.lock().unwrap();
        assert!(world.swarm("list", "").1.contains("Look"));
        let (code, out, err) = world.swarm(&format!("show {id} --json"), "");
        assert_eq!(code, 0, "{err}");
        assert_eq!(serde_json::from_str::<SwarmView>(&out).unwrap().id, id);
        let wait = format!("wait --wait-seconds 0 {id} --json");
        let view: SwarmView = serde_json::from_str(&world.swarm(&wait, "").1).unwrap();
        assert_eq!(view.state, SwarmState::Running);
        engine.unlock().unwrap();

        let (code, out, _) = world.swarm(&format!("stop {id}"), "");
        assert!(code == 0 && out.contains("stopped"), "{out}");
        assert!(out.contains("result.md"), "{out}");
        // It could go on, but not beside another one.
        let other = world.seed();
        let (code, _, err) = world.swarm(&format!("resume {id}"), "");
        assert!(code == 1 && err.contains(&format!("{other}")), "{err}");

        for bad in [
            "resume x",
            "resume",
            "list 1",
            "wait 1 --wait-seconds soon",
            "what",
            "",
        ] {
            assert_eq!(world.swarm(bad, "").0, 2, "{bad}");
        }
        assert_eq!(world.swarm("show 999", "").0, 1);
    }

    #[test]
    fn an_engine_gets_its_swarm_on_stdin_and_needs_no_settings_to_open() {
        let world = World::new();
        let id = world.seed();
        let run = |stdin: &str, args: &[String]| {
            let (mut env, _, err) = world.env(stdin);
            (
                run_swarm_run(&mut env, args),
                err.to_string_lossy().to_string(),
            )
        };
        assert_eq!(run(&id.to_string(), &["extra".into()]).0, 2);
        assert_eq!(run("x", &[]).0, 2);
        std::fs::write(world.dir.path().join("config.yaml"), "broken: [").unwrap();
        for _ in 0..3 {
            assert_eq!(run(&id.to_string(), &[]).0, 1);
        }
        // The fourth ends the swarm instead.
        assert_eq!(run(&id.to_string(), &[]), (0, String::new()));
    }
}
