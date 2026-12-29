//! Provider facts in display order. Detection also needs the tools without a runner.

use crate::provider::{QUOTA_WEEKLY, antigravity::QUOTA_GEMINI, claude::QUOTA_FIVE_HOUR};

pub const KNOWN_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const AGY_DEFAULT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
pub const CLAUDE_DEFAULT_RESERVE: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Rank {
    Main,
    Backup,
    Local,
}

#[derive(Debug, Clone, Copy)]
pub struct Provider {
    pub name: &'static str,
    pub product: &'static str,
    pub company: &'static str,
    /// Stable company ID used in saved runs and by the advisor.
    pub origin: &'static str,
    pub program: &'static str,
    /// The oldest version that works with Swarmyard, when there is a known one.
    pub min_version: Option<&'static str>,
    /// The first version that does not work with it yet.
    pub unsupported_from: Option<&'static str>,
    pub rank: Rank,
    pub default_quota: Option<&'static str>,
    pub extra_quotas: &'static [&'static str],
    pub reserve: f64,
    pub efforts: &'static [&'static str],
    pub wrapper: &'static str,
    pub supported: bool,
    pub can_edit: bool,
}

pub(crate) const CLAUDE: Provider = Provider {
    name: "claude",
    product: "Claude",
    company: "Anthropic",
    origin: "anthropic",
    program: "claude",
    min_version: None,
    unsupported_from: None,
    rank: Rank::Main,
    default_quota: Some(QUOTA_WEEKLY),
    extra_quotas: &[QUOTA_FIVE_HOUR],
    reserve: CLAUDE_DEFAULT_RESERVE,
    efforts: KNOWN_EFFORTS,
    wrapper: "claude-agent",
    supported: true,
    can_edit: true,
};

pub(crate) const CODEX: Provider = Provider {
    name: "codex",
    product: "Codex",
    company: "OpenAI",
    origin: "openai",
    program: "codex",
    min_version: None,
    unsupported_from: None,
    rank: Rank::Main,
    default_quota: Some(QUOTA_WEEKLY),
    extra_quotas: &[],
    reserve: 0.0,
    efforts: KNOWN_EFFORTS,
    wrapper: "codex-wrapper",
    supported: true,
    can_edit: true,
};

pub(crate) const ANTIGRAVITY: Provider = Provider {
    name: "antigravity",
    product: "Antigravity",
    company: "Google",
    origin: "google",
    program: "agy",
    min_version: None,
    unsupported_from: None,
    rank: Rank::Main,
    default_quota: Some(QUOTA_GEMINI),
    extra_quotas: &[],
    reserve: 0.0,
    efforts: AGY_DEFAULT_EFFORTS,
    wrapper: "agy-wrapper",
    supported: true,
    can_edit: true,
};

pub(crate) const GROK: Provider = Provider {
    name: "grok",
    product: "Grok",
    company: "xAI",
    origin: "xai",
    program: "grok",
    min_version: Some("1.0.116"),
    unsupported_from: None,
    rank: Rank::Backup,
    default_quota: Some(QUOTA_WEEKLY),
    extra_quotas: &[],
    reserve: 0.0,
    efforts: &["low", "medium", "high", "xhigh"],
    wrapper: "grok-wrapper",
    supported: true,
    can_edit: true,
};

pub(crate) const OPENCODE: Provider = Provider {
    name: "opencode",
    product: "OpenCode",
    company: "Anomaly",
    origin: "local",
    program: "opencode",
    min_version: Some("1.19.3"),
    unsupported_from: Some("2.0"),
    rank: Rank::Local,
    default_quota: None,
    extra_quotas: &[],
    reserve: 0.0,
    efforts: &[],
    wrapper: "opencode-wrapper",
    supported: true,
    can_edit: false,
};

pub const PROVIDERS: &[Provider] = &[
    CLAUDE,
    CODEX,
    ANTIGRAVITY,
    GROK,
    OPENCODE,
    Provider {
        name: "cursor",
        product: "Cursor",
        company: "Anysphere",
        origin: "anysphere",
        program: "cursor-agent",
        min_version: None,
        unsupported_from: None,
        rank: Rank::Backup,
        default_quota: None,
        extra_quotas: &[],
        reserve: 0.0,
        efforts: &[],
        wrapper: "",
        supported: false,
        can_edit: false,
    },
    Provider {
        name: "copilot",
        product: "Copilot",
        company: "GitHub",
        origin: "github",
        program: "copilot",
        min_version: None,
        unsupported_from: None,
        rank: Rank::Backup,
        default_quota: None,
        extra_quotas: &[],
        reserve: 0.0,
        efforts: &[],
        wrapper: "",
        supported: false,
        can_edit: false,
    },
    Provider {
        name: "kimi",
        product: "Kimi",
        company: "Moonshot AI",
        origin: "moonshot",
        program: "kimi",
        min_version: None,
        unsupported_from: None,
        rank: Rank::Backup,
        default_quota: None,
        extra_quotas: &[],
        reserve: 0.0,
        efforts: &[],
        wrapper: "",
        supported: false,
        can_edit: false,
    },
];

pub fn get(name: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.name == name)
}

pub fn is_main(name: &str) -> bool {
    rank(name) == Rank::Main
}

pub fn is_local(name: &str) -> bool {
    rank(name) == Rank::Local
}

/// Whether every good reading names its login. Codex can only name one that it keeps
/// in `auth.json`.
pub fn reports_login(name: &str) -> bool {
    name == CLAUDE.name
}

pub fn rank(name: &str) -> Rank {
    get(name).map_or(Rank::Main, |p| p.rank)
}

#[cfg(test)]
pub(crate) mod test_support {
    use crate::config::Config;
    use crate::config_edit::{ConfigEdit, apply};

    pub(crate) const LOCAL: &str = r#"
providers: {opencode: {server: ollama}}
models:
  toy: {provider: opencode, cli_model_id: toy:7b}
levels:
  light: [{model: toy}]
kinds: {triage: light, mechanical: light, research: standard, review: frontier, image: light}
descriptions: {triage: "Summarize edits"}
"#;

    pub(crate) fn with_local_server() -> (Config, crate::runner::opencode::tests::ModelServer) {
        use crate::runner::opencode::tests::ModelServer;
        let server = ModelServer::answering(|_| {
            let body = r#"{"models":[{"name":"toy:7b","capabilities":["completion"]}]}"#;
            Some(format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            ))
        });
        let mut cfg = Config::from_yaml(LOCAL, "local").unwrap();
        cfg.test_server = Some(server.local());
        (cfg, server)
    }

    /// Local models have tests of their own: they take light work only.
    pub(crate) fn remote_providers() -> impl Iterator<Item = &'static str> {
        (super::PROVIDER_ORDER.iter().copied()).filter(|p| !super::is_local(p))
    }

    pub(crate) fn added(yaml: &str, provider: &str) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, yaml).unwrap();
        let provider = provider.to_string();
        apply(
            &file,
            &ConfigEdit::AddProvider {
                provider,
                server: None,
                model: None,
            },
        )
        .unwrap();
        Config::load(&file).unwrap()
    }
}

// Keep the existing slice API without maintaining separate lists of names.
const fn names(main_only: bool, wrappers: bool) -> ([&'static str; PROVIDERS.len()], usize) {
    let mut list = [""; PROVIDERS.len()];
    let (mut i, mut len) = (0, 0);
    while i < PROVIDERS.len() {
        let p = PROVIDERS[i];
        if p.supported && (!main_only || matches!(p.rank, Rank::Main)) {
            list[len] = if wrappers { p.wrapper } else { p.name };
            len += 1;
        }
        i += 1;
    }
    (list, len)
}

pub const PROVIDER_ORDER: &[&str] = names(false, false).0.split_at(names(false, false).1).0;
pub const CHOOSER_PROVIDERS: &[&str] = names(true, false).0.split_at(names(true, false).1).0;
pub const WRAPPERS: &[&str] = names(false, true).0.split_at(names(false, true).1).0;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Config};
    use crate::pace::{self, Step};
    use crate::runner::worker::Cli;

    #[test]
    fn main_provider_defaults_are_unchanged() {
        let all = ["low", "medium", "high", "xhigh", "max"];
        assert_eq!(
            PROVIDER_ORDER,
            ["claude", "codex", "antigravity", "grok", "opencode"]
        );
        assert_eq!(CHOOSER_PROVIDERS, ["claude", "codex", "antigravity"]);
        assert_eq!(Cli::from_provider("opencode"), Some(Cli::OpenCode));
        assert_eq!(config::default_wrapper("opencode"), "opencode-wrapper");
        assert!(config::default_quotas_for_provider("opencode").is_empty());
        assert_eq!(GROK.min_version, Some("1.0.116"));
        assert_eq!(Cli::from_provider("grok"), Some(Cli::Grok));
        assert_eq!(config::default_wrapper("grok"), "grok-wrapper");
        assert_eq!(config::provider_origin("grok"), Some("xai"));
        for (index, (name, product, origin, program, quota, efforts, wrapper, edits)) in [
            (
                "claude",
                "Claude",
                "anthropic",
                "claude",
                "weekly",
                &all[..],
                "claude-agent",
                true,
            ),
            (
                "codex",
                "Codex",
                "openai",
                "codex",
                "weekly",
                &all[..],
                "codex-wrapper",
                true,
            ),
            (
                "antigravity",
                "Antigravity",
                "google",
                "agy",
                "gemini",
                &all[..4],
                "agy-wrapper",
                true,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let p = get(name).unwrap();
            assert!(p.supported);
            assert_eq!(p.rank, Rank::Main);
            assert_eq!(p.can_edit, edits);
            assert_eq!(config::provider_rank(name), index);
            assert_eq!(crate::provider::product_name(name), product);
            assert_eq!(config::provider_origin(name), Some(origin));
            assert_eq!(config::origin_provider(origin), Some(name));
            assert_eq!(crate::installed::command_of(name), Some(program));
            assert_eq!(Cli::from_provider(name).unwrap().name(), program);
            assert_eq!(config::default_quotas_for_provider(name), [quota]);
            assert_eq!(config::default_efforts_for_provider(name), efforts);
            assert_eq!(config::default_wrapper(name), wrapper);
            assert_eq!(WRAPPERS[index], wrapper);
        }
    }

    #[test]
    fn a_tool_can_be_detected_without_a_runner() {
        for (name, program) in [
            ("cursor", "cursor-agent"),
            ("copilot", "copilot"),
            ("kimi", "kimi"),
        ] {
            let p = get(name).unwrap();
            assert!(!p.supported);
            assert!(!PROVIDER_ORDER.contains(&name));
            assert!(!WRAPPERS.contains(&p.wrapper));
            assert_eq!(crate::installed::command_of(name), Some(program));
            assert!(Cli::from_provider(name).is_none());
        }
    }

    const MIXED: &str = r#"
providers: {claude: {}, cursor: {}, copilot: {}}
models:
  here: {provider: claude, cli_model_id: here-id}
  next: {provider: cursor, cli_model_id: next-id, wrapper: cursor-wrapper}
  later: {provider: copilot, cli_model_id: later-id, wrapper: future-wrapper}
levels:
  standard: [{model: next, prioritize: true}, {model: later}, {model: here}]
  frontier: [{model: next}, {model: later}]
kinds: {docs: standard, review: standard, ui: standard}
cells:
  review:
    default: [{model: later, effort: auto}, {model: next, effort: auto}, {model: here, effort: auto}]
  ui:
    default: [{model: next, effort: auto}]
advisor:
  normal: [{model: next}, {model: here}]
  last_resort: [{model: later}]
chooser: {provider: cursor, cli_model_id: next-id}
"#;

    #[test]
    fn future_providers_are_skipped_in_every_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, MIXED).unwrap();
        let cfg = Config::load(&file).unwrap();
        let note = cfg.unknown_note().unwrap();
        for word in ["cursor", "copilot", "next", "later"] {
            assert!(note.contains(word), "{note}");
        }
        assert_eq!(cfg.providers.len(), 1);
        assert_eq!(cfg.models.len(), 1);
        assert_eq!(cfg.levels["standard"].len(), 1);
        assert!(cfg.levels["frontier"].is_empty());
        assert_eq!(cfg.cells["review"]["default"].len(), 1);
        assert_eq!(cfg.advisor.normal.len(), 1);
        assert!(cfg.advisor.last_resort.is_empty());
        assert_eq!(cfg.advisor_entries("ultrahard")[0].model, "here");
        assert!(cfg.chooser.cli_model_id.is_empty());
        assert!(crate::chooser::from_config(&cfg).is_none());
        assert!(cfg.provider_cell("docs", "medium", "cursor").is_err());
        assert!(cfg.cell_for("docs", "medium", "later", "").is_err());
        assert!(
            crate::priority::applied(&cfg, "cursor")
                .prioritized()
                .is_none()
        );

        let input = pace::Input {
            config: &cfg,
            now: jiff::Timestamp::now(),
            readings: Default::default(),
            pending: vec![],
            cursors: Default::default(),
            prefer: vec![],
            exclude: Default::default(),
        };
        let steps = ["docs", "review", "ui"].map(|kind| Step {
            kind: kind.into(),
            difficulty: "medium".into(),
            ..Default::default()
        });
        let result = pace::plan(&input, &steps).unwrap();
        assert_eq!(result.assignments.len(), steps.len());
        assert!(result.assignments.iter().all(|a| a.model == "here"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), MIXED);
    }

    #[test]
    fn a_file_with_only_unsupported_models_loads_but_cannot_assign_work() {
        let yaml = r#"
providers: {cursor: {}, kimi: {}, copilot: {}}
models:
  one: {provider: cursor, cli_model_id: one, tier: frontier}
  two: {provider: kimi, cli_model_id: two, tier: light}
advisors:
  three: {provider: copilot, cli_model_id: three}
cells: {review: {default: [{model: one}]}}
kinds: {docs: light}
advisor: {models: {three: false}}
"#;
        let cfg = Config::from_yaml(yaml, "future").unwrap();
        assert!(cfg.models.is_empty());
        assert!(cfg.providers.is_empty());
        assert!(cfg.cell("docs", "medium").unwrap().entries.is_empty());
        assert!(cfg.cell("review", "medium").is_err());
        assert!(cfg.advisor_entries("ultrahard").is_empty());
        assert!(!crate::chooser::resolved(&cfg, &Default::default(), |_| true).enabled);
    }

    #[test]
    fn a_typo_in_a_provider_or_a_switch_is_still_an_error() {
        for (from, to, wrong) in [
            ("cursor: {}", "gork: {}", "gork"),
            ("provider: cursor,", "provider: gork,", "gork"),
            ("cursor: {}", "cursor: {enabld: false}", "enabld"),
            ("claude: {}", "claude: {resrve: 25}", "resrve"),
        ] {
            let err = Config::from_yaml(&MIXED.replace(from, to), "typo").unwrap_err();
            assert!(err.to_string().contains(wrong), "{err}");
        }
    }
}
