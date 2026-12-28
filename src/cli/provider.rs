//! `swarmyard provider add <name>`: adds a provider to the settings from a terminal.

use crate::cli::swarm::var_of_worker;
use crate::cli::{CliEnv, parse_common_flags};
use crate::config::Config;
use crate::config_edit::{ConfigEdit, apply};
use crate::providers::{PROVIDERS, get, is_local};
use std::ffi::OsString;
use std::io::Write;

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    run_with(env, args, &|name| std::env::var_os(name))
}

fn run_with(env: &mut CliEnv, args: &[String], var: &dyn Fn(&str) -> Option<OsString>) -> i32 {
    // Who gets the user's prompts and files is the user's choice.
    if let Some(name) = var_of_worker(var) {
        let _ = writeln!(
            env.stderr,
            "a worker or an advisor cannot add a provider ({name} is set)"
        );
        return 1;
    }
    if args.first().map(String::as_str) != Some("add") {
        return usage(env);
    }
    let provider = match parse_common_flags(env, &args[1..], true) {
        Ok(mut pos) if pos.len() == 1 => pos.remove(0),
        Ok(_) => return usage(env),
        Err(code) => return code,
    };

    let path = env.config_file();
    let had = Config::load_or_builtin(&path).is_ok_and(|c| c.providers.contains_key(&provider));
    let before = std::fs::read(&path).ok();
    let edit = ConfigEdit::AddProvider {
        provider: provider.clone(),
        server: None,
        model: None,
    };
    if let Err(why) = apply(&path, &edit) {
        let _ = writeln!(env.stderr, "{why}");
        return 1;
    }

    let known = get(&provider);
    let product = known.map_or(provider.as_str(), |p| p.product);
    let said = if std::fs::read(&path).ok() == before {
        format!(
            "{product} is already on, so {} is unchanged.",
            path.display()
        )
    } else if had {
        format!("Switched {product} on in {}.", path.display())
    } else {
        format!("Added {product} to {}.", path.display())
    };
    let _ = writeln!(env.stdout, "{said}");
    if let Some(p) = known {
        let _ = writeln!(
            env.stdout,
            "Prompts and project files sent to {} go to {}.",
            p.product, p.company
        );
    }
    0
}

fn usage(env: &mut CliEnv) -> i32 {
    let names: Vec<&str> = (PROVIDERS.iter())
        // A local model needs its server and model, which the app asks for.
        .filter(|p| p.supported && !is_local(p.name))
        .map(|p| p.name)
        .collect();
    let _ = writeln!(
        env.stderr,
        "usage: {} provider add [--config FILE] <{}>",
        crate::APP_NAME,
        names.join("|")
    );
    2
}

#[cfg(test)]
mod tests {
    use crate::cli::test_support::test_cli_env;
    use crate::config::{Config, DEFAULT_YAML};
    use std::path::Path;

    /// Runs `swarmyard provider` with the settings in `file`, never the user's own.
    fn provider(file: &Path, args: &[&str]) -> (i32, String, String) {
        let (mut env, out, err) = test_cli_env("");
        env.config_path = file.to_path_buf();
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        let code = super::run_with(&mut env, &args, &|_| None);
        (code, out.to_string_lossy(), err.to_string_lossy())
    }

    #[test]
    fn adding_grok_says_where_the_data_goes_and_changes_nothing_twice() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        let other = dir.path().join("other.yaml");
        std::fs::write(&file, DEFAULT_YAML).unwrap();
        std::fs::write(&other, DEFAULT_YAML).unwrap();
        let notice = "Prompts and project files sent to Grok go to xAI.\n";

        // The flag wins over the file of the environment.
        let flag = format!("--config={}", file.display());
        let (code, out, err) = provider(&other, &["add", &flag, "grok"]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, format!("Added Grok to {}.\n{notice}", file.display()));
        assert!(Config::load(&file).unwrap().enabled("grok"));
        assert_eq!(std::fs::read_to_string(&other).unwrap(), DEFAULT_YAML);

        let added = std::fs::read_to_string(&file).unwrap();
        let (code, out, err) = provider(&file, &["add", "grok"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.starts_with("Grok is already on"), "{out}");
        assert!(out.ends_with(notice), "{out}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), added);

        let off = added.replace("  codex: {}\n", "  codex: {enabled: false}\n");
        assert_ne!(off, added);
        std::fs::write(&file, off).unwrap();
        let (code, out, err) = provider(&file, &["add", "codex"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.starts_with("Switched Codex on in "), "{out}");
        assert!(Config::load(&file).unwrap().enabled("codex"));
    }

    #[test]
    fn a_worker_adds_no_provider() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        let (mut env, _, err) = test_cli_env("");
        env.config_path = file.clone();
        let var = |name: &str| (name == crate::TOKEN_ENV).then(|| "secret".into());
        let args = ["add".to_string(), "grok".to_string()];
        assert_eq!(super::run_with(&mut env, &args, &var), 1);
        let err = err.to_string_lossy();
        assert!(err.contains("a worker") && !err.contains("secret"), "{err}");
        assert!(!file.exists());
    }

    #[test]
    fn a_provider_that_cannot_be_added_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        for (name, why) in [
            ("opencode", "Choose a local server"),
            ("nobody", "knows no provider"),
        ] {
            let (code, out, err) = provider(&file, &["add", name]);
            assert_eq!((code, out.as_str()), (1, ""), "{err}");
            assert!(err.contains(why), "{err}");
            assert!(!file.exists());
        }
        for args in [
            &[][..],
            &["add"],
            &["remove", "grok"],
            &["add", "grok", "x"],
        ] {
            let (code, out, err) = provider(&file, args);
            assert_eq!((code, out.as_str()), (2, ""), "{args:?}");
            assert!(err.contains("provider add"), "{err}");
            assert!(!file.exists());
        }
    }
}
