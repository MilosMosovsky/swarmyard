use super::*;
use crate::config::ConfigReloader;
use crate::config::PRIORITY_WEIGHT;
use std::sync::Arc;

/// Hand-written, block style, with comments, a null provider, a block-style model.
const BLOCK: &str = "# my routing
providers:
  claude:
    reserve: 10   # keep some
    enabled: true
  codex:
  antigravity: {}

models:
  haiku:
    provider: claude
    cli_model_id: haiku
    wrapper: claude-agent
    tier: light   # cheap
  sonnet: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
  neon: {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-neon-high, wrapper: agy-wrapper, tier: standard, effort: high}
advisors:
  fable: {provider: claude, cli_model_id: fable, wrapper: claude-agent, tier: frontier}

kinds:
  review: frontier   # careful
  docs: standard
  ui: standard
cells:
  ui:
    medium:
    - model: opus
      weight: 50   # first
      effort: high
    - {model: sonnet, weight: 20, effort: high}
    low:
      - {model: sonnet, weight: 50, effort: medium}
# trailing comment
";

const FLOW: &str = "providers: {claude: {reserve: 10}, codex: {}}
models: {sonnet: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}, opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}, sol: {provider: codex, cli_model_id: gpt-6.2-sol, wrapper: codex-wrapper, tier: standard}}
kinds: {review: frontier, docs: standard}
cells: {ui: {medium: [{model: opus, weight: 50, effort: high}]}}
";

/// No cells, no chooser, providers as `codex: {}`.
const MINIMAL: &str = "providers:
  codex: {}
models:
  sol: {provider: codex, cli_model_id: gpt-6.2-sol, wrapper: codex-wrapper, tier: standard}
kinds:
  docs: standard
";

fn json(s: &str) -> ConfigEdit {
    serde_json::from_str(s).unwrap()
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn fixture(text: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, text).unwrap();
    Fixture { _dir: dir, path }
}

impl Fixture {
    fn text(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap()
    }

    fn edit(&self, e: &str) -> Result<String, String> {
        apply(&self.path, &json(e))?;
        Ok(self.text())
    }

    fn cfg(&self) -> Config {
        Config::load(&self.path).unwrap()
    }
}

/// Lines of `old` that are not (any longer) in `new`.
fn removed_lines(old: &str, new: &str) -> Vec<String> {
    let mut pool: Vec<&str> = new.lines().collect();
    let mut gone = Vec::new();
    for l in old.lines() {
        match pool.iter().position(|n| *n == l) {
            Some(i) => {
                pool.swap_remove(i);
            }
            None => gone.push(l.to_string()),
        }
    }
    gone
}

/// Every comment-only line survives, and at most `max` lines changed.
fn assert_untouched_but(old: &str, new: &str, max: usize) {
    let gone = removed_lines(old, new);
    assert!(
        gone.len() <= max,
        "{} lines changed, expected at most {max}: {gone:?}\n---\n{new}",
        gone.len()
    );
    for l in &gone {
        assert!(!l.trim_start().starts_with('#'), "comment line lost: {l:?}");
    }
    // Same order for the lines both texts share.
    let new_lines: Vec<&str> = new.lines().collect();
    let mut at = 0;
    for l in old.lines().filter(|l| !gone.contains(&l.to_string())) {
        let Some(i) = new_lines[at..].iter().position(|n| *n == l) else {
            panic!("order or line lost: {l:?}");
        };
        at += i + 1;
    }
}

fn pins(cfg: &Config, kind: &str, diff: &str) -> Vec<(String, i32, String)> {
    cfg.cell(kind, diff)
        .unwrap()
        .entries
        .iter()
        .map(|e| (e.model.clone(), e.weight, e.effort.clone()))
        .collect()
}

#[test]
fn json_shape_is_strict() {
    assert!(matches!(
        json(r#"{"op":"set_reserve","provider":"claude","reserve":5}"#),
        ConfigEdit::SetReserve { .. }
    ));
    for bad in [
        r#"{"op":"set_reserve","provider":"claude","reserve":5,"extra":1}"#,
        r#"{"op":"drop_table"}"#,
        r#"{"provider":"claude"}"#,
        r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"a","effort":"low","x":1}]}"#,
    ] {
        assert!(serde_json::from_str::<ConfigEdit>(bad).is_err(), "{bad}");
    }
}

#[test]
fn scalar_ops_on_the_default_text_change_one_line() {
    let cases: [(&str, &str, &str); 6] = [
        (
            r#"{"op":"set_kind_tier","kind":"review","tier":"standard"}"#,
            "  review: frontier",
            "  review: standard",
        ),
        (
            r#"{"op":"set_reserve","provider":"claude","reserve":25}"#,
            "reserve: 10  ",
            "reserve: 25  ",
        ),
        (
            r#"{"op":"set_reserve","provider":"codex","reserve":7.5}"#,
            "  codex: {}",
            "  codex: {reserve: 7.5}",
        ),
        (
            r#"{"op":"set_provider_enabled","provider":"antigravity","enabled":false}"#,
            "  antigravity: {} ",
            "  antigravity: {enabled: false} ",
        ),
        (
            r#"{"op":"set_provider_enabled","provider":"claude","enabled":false}"#,
            "    accounts: []",
            "    enabled: false",
        ),
        (
            r#"{"op":"set_chooser_enabled","enabled":false}"#,
            "  enabled: true",
            "  enabled: false",
        ),
    ];
    for (edit, from, to) in cases {
        let f = fixture(DEFAULT_YAML);
        let new = f.edit(edit).unwrap();
        assert_untouched_but(DEFAULT_YAML, &new, 1);
        assert!(new.contains(to), "{edit}: missing {to:?}\n{new}");
        assert!(DEFAULT_YAML.contains(from), "{edit}: bad fixture {from:?}");
        assert_ne!(new, DEFAULT_YAML);
    }
    // The values really changed.
    let f = fixture(DEFAULT_YAML);
    f.edit(r#"{"op":"set_reserve","provider":"codex","reserve":7.5}"#)
        .unwrap();
    assert_eq!(f.cfg().providers["codex"].reserve, Some(7.5));
    f.edit(r#"{"op":"set_kind_tier","kind":"review","tier":"light"}"#)
        .unwrap();
    assert_eq!(f.cfg().kinds["review"], "light");
}

#[test]
fn scalar_ops_on_block_flow_and_minimal_styles() {
    // Block style.
    let f = fixture(BLOCK);
    let new = f
        .edit(r#"{"op":"set_reserve","provider":"claude","reserve":30}"#)
        .unwrap();
    assert!(new.contains("    reserve: 30   # keep some\n"));
    assert_untouched_but(BLOCK, &new, 1);
    let new = f
        .edit(r#"{"op":"set_kind_tier","kind":"review","tier":"standard"}"#)
        .unwrap();
    assert!(new.contains("  review: standard   # careful\n"));
    // `codex:` with no value gains a child line.
    let new = f
        .edit(r#"{"op":"set_reserve","provider":"codex","reserve":5}"#)
        .unwrap();
    assert!(
        new.contains("  codex:\n    reserve: 5\n  antigravity: {}\n"),
        "{new}"
    );
    // `antigravity: {}` becomes a flow map.
    let new = f
        .edit(r#"{"op":"set_provider_enabled","provider":"antigravity","enabled":false}"#)
        .unwrap();
    assert!(new.contains("  antigravity: {enabled: false}\n"));
    // Editing a model name in a flow map adds `name:` cleanly.
    let new = f
        .edit(r#"{"op":"edit_model","model":"opus","name":"OpusMax"}"#)
        .unwrap();
    assert!(new.contains("name: OpusMax}\n  neon"), "{new}");
    assert_eq!(f.cfg().models["opus"].name, "OpusMax");
    assert_eq!(f.cfg().providers["claude"].reserve, Some(30.0));

    // Flow style everywhere.
    let f = fixture(FLOW);
    let new = f
        .edit(r#"{"op":"set_reserve","provider":"claude","reserve":20}"#)
        .unwrap();
    assert!(new.contains("providers: {claude: {reserve: 20}, codex: {}}"));
    let new = f
        .edit(r#"{"op":"set_reserve","provider":"codex","reserve":3}"#)
        .unwrap();
    assert!(new.contains("codex: {reserve: 3}}"));
    let new = f
        .edit(r#"{"op":"set_provider_enabled","provider":"claude","enabled":false}"#)
        .unwrap();
    assert!(new.contains("claude: {reserve: 20, enabled: false}"));
    let new = f
        .edit(r#"{"op":"set_kind_tier","kind":"ui","tier":"light"}"#)
        .unwrap();
    assert!(
        new.contains("kinds: {review: frontier, docs: standard, ui: light}"),
        "{new}"
    );

    // Minimal: no cells, no chooser.
    let f = fixture(MINIMAL);
    let new = f
        .edit(r#"{"op":"set_reserve","provider":"codex","reserve":4}"#)
        .unwrap();
    assert!(new.contains("  codex: {reserve: 4}\n"));
    // Disabling a chooser that is not there writes an explicit `enabled: false`.
    let new = f
        .edit(r#"{"op":"set_chooser_enabled","enabled":false}"#)
        .unwrap();
    assert!(
        new.ends_with("kinds:\n  docs: standard\nchooser:\n  enabled: false\n"),
        "{new}"
    );
}

#[test]
fn pins_add_remove_reorder_on_pinned_and_default_text() {
    let f = fixture(DEFAULT_YAML);
    // Neutral default has no `cells:` block; `set_pins` adds one cleanly and removes it again.
    let added = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"default","models":[{"model":"neon","effort":"auto"},{"model":"sol","effort":"medium"}]}"#)
        .unwrap();
    assert_untouched_but(DEFAULT_YAML, &added, 0);
    assert_eq!(
        pins(&f.cfg(), "docs", "low"),
        [
            ("neon".into(), 50, "medium".into()),
            ("sol".into(), 20, "medium".into())
        ]
    );
    let cleared = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"default","models":[]}"#)
        .unwrap();
    assert_eq!(cleared, DEFAULT_YAML);

    let legacy_pinned = "\
providers: {claude: {reserve: 10}, codex: {}, antigravity: {}}
models:
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
  sol: {provider: codex, cli_model_id: gpt-6.2-sol, wrapper: codex-wrapper, tier: standard}
  astra: {provider: codex, cli_model_id: gpt-6.3-astra, wrapper: codex-wrapper, tier: frontier}
kinds:
  docs: standard
  ui: standard
cells:
  ui:
    medium:
      - {model: astra, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: high}
    ultrahard:
      - {model: astra, weight: 50, effort: xhigh}
      - {model: opus,  weight: 20, effort: xhigh}
  animation:
    default:
      - {model: astra, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: high}
  critique:
    default:
      - {model: astra, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: high}
";
    let f = fixture(legacy_pinned);
    // Remove one pin: the kept line is byte-identical.
    let new = f
        .edit(r#"{"op":"set_pins","kind":"critique","difficulty":"default","models":[{"model":"astra","effort":"high"}]}"#)
        .unwrap();
    assert_untouched_but(legacy_pinned, &new, 1);
    assert_eq!(
        removed_lines(legacy_pinned, &new),
        ["      - {model: opus,  weight: 20, effort: high}"]
    );
    // Add a pin at the end: weights fall strictly.
    let new = f
        .edit(r#"{"op":"set_pins","kind":"critique","difficulty":"default","models":[{"model":"astra","effort":"high"},{"model":"opus","effort":"xhigh"},{"model":"sol","effort":"medium"}]}"#)
        .unwrap();
    assert!(new.contains("      - {model: opus, weight: 20, effort: xhigh}\n"));
    assert!(new.contains("      - {model: sol, weight: 18, effort: medium}\n"));
    assert_eq!(
        pins(&f.cfg(), "critique", "medium"),
        [
            ("astra".into(), 50, "high".into()),
            ("opus".into(), 20, "xhigh".into()),
            ("sol".into(), 18, "medium".into())
        ]
    );
    // Reorder.
    f.edit(r#"{"op":"set_pins","kind":"ui","difficulty":"medium","models":[{"model":"opus","effort":"high"},{"model":"astra","effort":"high"}]}"#)
        .unwrap();
    assert_eq!(
        f.cfg().cell("ui", "medium").unwrap().entries[0].model,
        "opus"
    );
    // Add a difficulty.
    let before = f.text();
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"sol","effort":"low"}]}"#)
        .unwrap();
    assert_untouched_but(&before, &new, 0);
    assert_eq!(
        pins(&f.cfg(), "ui", "low"),
        [("sol".into(), 50, "low".into())]
    );
    // Remove a difficulty: whole key and its lines go, the rest stays.
    let before = f.text();
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[]}"#)
        .unwrap();
    assert_eq!(removed_lines(&before, &new).len(), 2);
    assert_eq!(f.cfg().cells["ui"].len(), 2);
    // Removing the last pin of a kind with no tier is refused; with a tier it works.
    let before = f.text();
    let err = f
        .edit(r#"{"op":"set_pins","kind":"animation","difficulty":"default","models":[]}"#)
        .unwrap_err();
    assert!(err.contains("no tier and no pins"), "{err}");
    assert_eq!(f.text(), before);
    f.edit(r#"{"op":"set_kind_tier","kind":"animation","tier":"standard"}"#)
        .unwrap();
    let new = f
        .edit(r#"{"op":"set_pins","kind":"animation","difficulty":"default","models":[]}"#)
        .unwrap();
    assert!(!new.contains("animation:\n    default"));
    assert!(!f.cfg().cells.contains_key("animation"));
    assert_eq!(f.cfg().kinds["animation"], "standard");
}

#[test]
fn pins_on_block_flow_and_missing_sections() {
    // Block style: the first entry is a multi-line block map with a comment.
    let f = fixture(BLOCK);
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"medium","models":[{"model":"opus","effort":"high"},{"model":"sonnet","effort":"high"},{"model":"haiku","effort":"low"}]}"#)
        .unwrap();
    assert_untouched_but(BLOCK, &new, 0);
    assert!(new.contains("      weight: 50   # first\n"));
    assert!(
        new.contains("    - {model: haiku, weight: 18, effort: low}\n    low:"),
        "{new}"
    );
    // Dropping the first pin deletes its three lines and its comment.
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"medium","models":[{"model":"sonnet","effort":"high"}]}"#)
        .unwrap();
    assert!(!new.contains("# first"));
    assert_eq!(
        pins(&f.cfg(), "ui", "medium")[0],
        ("sonnet".into(), 50, "high".into())
    );
    assert!(new.ends_with("# trailing comment\n"));
    // A new kind under existing cells, in block style.
    let new = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"default","models":[{"model":"sonnet","effort":"low"}]}"#)
        .unwrap();
    assert!(
        new.contains("  docs:\n    default:\n      - {model: sonnet, weight: 50, effort: low}\n"),
        "{new}"
    );

    // Flow style: the seq is rendered again, the rest untouched.
    let f = fixture(FLOW);
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"medium","models":[{"model":"sol","effort":"low"},{"model":"opus","effort":"high"}]}"#)
        .unwrap();
    assert!(new.contains("cells: {ui: {medium: [{model: sol, weight: 50, effort: low}, {model: opus, weight: 20, effort: high}]}}"), "{new}");
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"sol","effort":"low"}]}"#)
        .unwrap();
    assert!(
        new.contains("}], low: [{model: sol, weight: 50, effort: low}]}}"),
        "{new}"
    );
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[]}"#)
        .unwrap();
    assert!(new.contains("effort: high}]}}"), "{new}");
    // `ui` has no tier: its last pin cannot go.
    let err = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"medium","models":[]}"#)
        .unwrap_err();
    assert!(err.contains("no tier and no pins"));
    f.edit(r#"{"op":"set_pins","kind":"review","difficulty":"low","models":[{"model":"opus","effort":"high"}]}"#).unwrap();
    f.edit(r#"{"op":"set_pins","kind":"review","difficulty":"low","models":[]}"#)
        .unwrap();
    assert!(!f.cfg().cells.contains_key("review"));

    // No cells section at all: it is created at the end.
    let f = fixture(MINIMAL);
    let new = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"medium","models":[{"model":"sol","effort":"high"}]}"#)
        .unwrap();
    assert_eq!(
        new,
        format!(
            "{MINIMAL}cells:\n  docs:\n    medium:\n      - {{model: sol, weight: 50, effort: high}}\n"
        )
    );
    let new = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"medium","models":[]}"#)
        .unwrap();
    assert_eq!(new, MINIMAL);
}

#[test]
fn rejected_edits_leave_the_bytes_alone() {
    let f = fixture(DEFAULT_YAML);
    let bad = [
        (
            r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"fable","effort":"high"}]}"#,
            "on-request",
        ),
        (
            r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"nope","effort":"high"}]}"#,
            "no model",
        ),
        (
            r#"{"op":"set_pins","kind":"nope","difficulty":"low","models":[]}"#,
            "no task kind",
        ),
        (
            r#"{"op":"set_pins","kind":"ui","difficulty":"extreme","models":[]}"#,
            "not a difficulty",
        ),
        (
            r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"sol","effort":"turbo"}]}"#,
            "effort",
        ),
        (
            r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"sol","effort":""}]}"#,
            "effort",
        ),
        (
            r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"sol","effort":"low"},{"model":"sol","effort":"low"}]}"#,
            "twice",
        ),
        (
            r#"{"op":"set_kind_tier","kind":"ui","tier":"ultra"}"#,
            "not a tier",
        ),
        (
            r#"{"op":"set_kind_tier","kind":"nope","tier":"light"}"#,
            "no task kind",
        ),
        (
            r#"{"op":"set_level","level":"light","entries":[{"model":"nope","effort":"auto"}]}"#,
            "no model",
        ),
        (
            r#"{"op":"set_level","level":"light","entries":[{"model":"fable","effort":"auto"}]}"#,
            "on-request",
        ),
        (
            r#"{"op":"set_level","level":"gold","entries":[]}"#,
            "not a tier",
        ),
        (
            r#"{"op":"set_reserve","provider":"nope","reserve":5}"#,
            "no provider",
        ),
        (
            r#"{"op":"set_reserve","provider":"claude","reserve":91}"#,
            "0 to 90",
        ),
        (
            r#"{"op":"set_reserve","provider":"claude","reserve":-1}"#,
            "0 to 90",
        ),
        (
            r#"{"op":"set_provider_enabled","provider":"nope","enabled":true}"#,
            "no provider",
        ),
    ];
    for (edit, needle) in bad {
        let err = f.edit(edit).unwrap_err();
        assert!(err.contains(needle), "{edit}: {err}");
        assert_eq!(f.text(), DEFAULT_YAML, "{edit}");
        assert!(!can_undo(&f.path));
        assert!(!err.contains('\n'), "one sentence: {err}");
    }
    for r in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 90.5] {
        let e = ConfigEdit::SetReserve {
            provider: "claude".into(),
            reserve: r,
        };
        assert!(apply(&f.path, &e).is_err());
        assert_eq!(f.text(), DEFAULT_YAML);
    }
    // 0 and 90 are allowed.
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":0}"#)
        .unwrap();
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":90}"#)
        .unwrap();
    // A file the config loader rejects, or YAML the editor cannot follow, is not touched.
    for text in [
        "providers: {}\n".to_string(),
        format!("{DEFAULT_YAML}common: &c {{a: 1}}\n"),
        format!("---\n{DEFAULT_YAML}"),
        format!("{DEFAULT_YAML}notes: |\n  hello\n"),
    ] {
        let f = fixture(&text);
        let err = f
            .edit(r#"{"op":"set_reserve","provider":"claude","reserve":5}"#)
            .unwrap_err();
        assert!(!err.is_empty() && !err.contains('\n'), "{err}");
        assert_eq!(f.text(), text);
    }
}

#[test]
fn safety_net_rejects_a_wrong_result() {
    let plan = Plan {
        path: vec!["providers".into(), "claude".into(), "reserve".into()],
        leaf: Leaf::Scalar("25".into()),
    };
    let right = DEFAULT_YAML.replace("reserve: 10 ", "reserve: 25 ");
    verify(DEFAULT_YAML, &right, &plan).unwrap();
    // Something else changed too.
    let extra = right.replace("pace_slack: 2", "pace_slack: 3");
    assert!(verify(DEFAULT_YAML, &extra, &plan).is_err());
    // The intended value is not what was written.
    let wrong = DEFAULT_YAML.replace("reserve: 10 ", "reserve: 26 ");
    assert!(verify(DEFAULT_YAML, &wrong, &plan).is_err());
    // Overlapping splices never apply.
    assert!(
        apply_splices(
            "abcdef",
            vec![
                Splice {
                    start: 0,
                    end: 4,
                    text: "x".into()
                },
                Splice {
                    start: 2,
                    end: 5,
                    text: "y".into()
                }
            ]
        )
        .is_err()
    );
}

#[test]
fn crlf_and_missing_final_newline() {
    let crlf = DEFAULT_YAML.replace('\n', "\r\n");
    let f = fixture(&crlf);
    for e in [
        r#"{"op":"set_reserve","provider":"codex","reserve":5}"#,
        r#"{"op":"set_provider_enabled","provider":"claude","enabled":false}"#,
        r#"{"op":"set_pins","kind":"review","difficulty":"low","models":[{"model":"opus","effort":"high"}]}"#,
        r#"{"op":"set_pins","kind":"critique","difficulty":"default","models":[{"model":"astra","effort":"high"}]}"#,
        r#"{"op":"set_kind_tier","kind":"review","tier":"standard"}"#,
    ] {
        let new = f.edit(e).unwrap();
        assert_eq!(
            new.matches('\n').count(),
            new.matches("\r\n").count(),
            "{e}"
        );
    }
    assert_eq!(pins(&f.cfg(), "critique", "low").len(), 1);
    assert!(f.text().contains("  review: standard\r\n"));

    // No newline at the end, edit in the last section and append a section.
    let f = fixture(BLOCK.trim_end_matches('\n'));
    let new = f
        .edit(r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"sonnet","effort":"medium"},{"model":"opus","effort":"low"}]}"#)
        .unwrap();
    assert!(!new.ends_with('\n') && new.ends_with("# trailing comment"));
    assert!(
        new.contains("      - {model: opus, weight: 20, effort: low}\n# trailing"),
        "{new}"
    );
    let f = fixture(
        "providers:\n  codex: {}\nmodels:\n  sol: {provider: codex, cli_model_id: gpt-6.2-sol, wrapper: codex-wrapper, tier: standard}\nkinds:\n  docs: standard\ncells:\n  docs:\n    low:\n      - {model: sol, weight: 50, effort: low}",
    );
    let new = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"low","models":[{"model":"sol","effort":"low"},{"model":"sol","effort":"high"}]}"#);
    assert!(new.is_err());
    let new = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"medium","models":[{"model":"sol","effort":"low"}]}"#)
        .unwrap();
    assert!(
        !new.ends_with('\n') && new.ends_with("effort: low}"),
        "{new}"
    );
    let new = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"low","models":[]}"#)
        .unwrap();
    assert!(!new.ends_with('\n') && !new.contains("low:"), "{new}");
    f.cfg();
    // Appending a section to a text with no final newline.
    let f = fixture(MINIMAL.trim_end());
    let new = f
        .edit(r#"{"op":"set_pins","kind":"docs","difficulty":"low","models":[{"model":"sol","effort":"low"}]}"#)
        .unwrap();
    assert!(
        new.starts_with("providers:") && !new.ends_with('\n') && new.contains("standard\ncells:"),
        "{new}"
    );
}

#[test]
fn undo_restores_and_refuses_after_outside_changes() {
    let f = fixture(DEFAULT_YAML);
    assert!(!can_undo(&f.path));
    assert!(undo(&f.path).unwrap_err().contains("nothing to undo"));

    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":40}"#)
        .unwrap();
    assert!(can_undo(&f.path));
    assert_eq!(
        std::fs::read_to_string(backup_path(&f.path)).unwrap(),
        DEFAULT_YAML
    );
    undo(&f.path).unwrap();
    assert_eq!(f.text(), DEFAULT_YAML);
    assert!(!can_undo(&f.path), "one level only");
    assert!(!backup_path(&f.path).exists());

    // Only the last edit is undone.
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":41}"#)
        .unwrap();
    let mid = f.text();
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":42}"#)
        .unwrap();
    undo(&f.path).unwrap();
    assert_eq!(f.text(), mid);

    // Someone else changed the file after the app's edit.
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":43}"#)
        .unwrap();
    let mine = f.text();
    let theirs = mine.replace("pace_slack: 2", "pace_slack: 5");
    std::fs::write(&f.path, &theirs).unwrap();
    assert!(!can_undo(&f.path));
    let err = undo(&f.path).unwrap_err();
    assert!(err.contains("changed outside the app"), "{err}");
    assert_eq!(f.text(), theirs);
    // A later app edit makes undo available again.
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":44}"#)
        .unwrap();
    assert!(can_undo(&f.path));
    undo(&f.path).unwrap();
    assert_eq!(f.text(), theirs);

    // A change between the check and the rename is detected too.
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":45}"#)
        .unwrap();
    let p = f.path.clone();
    let err = undo_with(&f.path, &|| std::fs::write(&p, "x: 1\n").unwrap()).unwrap_err();
    assert!(err.contains("changed by something else"), "{err}");
    assert_eq!(f.text(), "x: 1\n");
}

#[test]
fn file_without_a_config_starts_from_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub/config.yaml");
    apply(
        &path,
        &json(r#"{"op":"set_reserve","provider":"codex","reserve":6}"#),
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_untouched_but(DEFAULT_YAML, &text, 1);
    assert_eq!(
        Config::load(&path).unwrap().providers["codex"].reserve,
        Some(6.0)
    );
    undo(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_YAML);
    // A no-op on a missing file writes nothing.
    let other = dir.path().join("none.yaml");
    apply(
        &other,
        &json(r#"{"op":"set_reserve","provider":"claude","reserve":10}"#),
    )
    .unwrap();
    assert!(!other.exists());
}

#[cfg(unix)]
#[test]
fn symlink_is_followed_and_kept_and_permissions_survive() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let real_dir = dir.path().join("real");
    std::fs::create_dir(&real_dir).unwrap();
    let real = real_dir.join("swarmyard.yaml");
    std::fs::write(&real, DEFAULT_YAML).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
    let link = dir.path().join("config.yaml");
    symlink(&real, &link).unwrap();

    apply(
        &link,
        &json(r#"{"op":"set_reserve","provider":"claude","reserve":12}"#),
    )
    .unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), real);
    assert!(
        std::fs::read_to_string(&real)
            .unwrap()
            .contains("reserve: 12 ")
    );
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&real), 0o640);
    assert_eq!(mode(&backup_path(&real)), 0o640);
    assert!(
        !dir.path().join(".config.yaml.swarmyard-undo").exists(),
        "backup sits next to the target"
    );
    assert!(can_undo(&link));
    undo(&link).unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(&real).unwrap(), DEFAULT_YAML);
    assert_eq!(mode(&real), 0o640);
    // No stray temp files.
    let names: Vec<String> = std::fs::read_dir(&real_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
}

#[test]
fn change_between_read_and_rename_is_detected() {
    let f = fixture(DEFAULT_YAML);
    let p = f.path.clone();
    let theirs = DEFAULT_YAML.replace("pace_slack: 2", "pace_slack: 9");
    let t2 = theirs.clone();
    let err = apply_with(
        &f.path,
        &json(r#"{"op":"set_reserve","provider":"claude","reserve":20}"#),
        &move || std::fs::write(&p, &t2).unwrap(),
    )
    .unwrap_err();
    assert!(err.contains("changed by something else"), "{err}");
    assert_eq!(f.text(), theirs);
    assert!(!backup_path(&f.path).exists());
}

#[test]
fn concurrent_edits_lose_nothing() {
    let f = Arc::new(fixture(DEFAULT_YAML));
    let edits = [
        r#"{"op":"set_reserve","provider":"claude","reserve":21}"#,
        r#"{"op":"set_reserve","provider":"codex","reserve":22}"#,
        r#"{"op":"set_reserve","provider":"antigravity","reserve":23}"#,
        r#"{"op":"set_kind_tier","kind":"review","tier":"standard"}"#,
        r#"{"op":"set_kind_tier","kind":"docs","tier":"frontier"}"#,
        r#"{"op":"set_advisor_who","who":"any_other_model"}"#,
        r#"{"op":"set_provider_enabled","provider":"codex","enabled":false}"#,
        r#"{"op":"set_chooser_enabled","enabled":false}"#,
        r#"{"op":"set_pins","kind":"ui","difficulty":"low","models":[{"model":"sol","effort":"low"}]}"#,
        r#"{"op":"set_pins","kind":"critique","difficulty":"default","models":[{"model":"astra","effort":"high"}]}"#,
    ];
    let handles: Vec<_> = edits
        .iter()
        .map(|e| {
            let f = Arc::clone(&f);
            let e = json(e);
            std::thread::spawn(move || apply(&f.path, &e))
        })
        .collect();
    for h in handles {
        h.join().unwrap().unwrap();
    }
    let cfg = f.cfg();
    assert_eq!(cfg.providers["claude"].reserve, Some(21.0));
    assert_eq!(cfg.providers["codex"].reserve, Some(22.0));
    assert_eq!(cfg.providers["antigravity"].reserve, Some(23.0));
    assert_eq!(cfg.kinds["review"], "standard");
    assert_eq!(cfg.kinds["docs"], "frontier");
    assert_eq!(cfg.advisor.who, AdvisorWho::AnyOtherModel);
    assert_eq!(cfg.providers["codex"].enabled, Some(false));
    assert!(!cfg.chooser.enabled);
    // As written: with Codex off, other models stand in for both lists.
    assert_eq!(cfg.cells["ui"]["low"].len(), 1);
    assert_eq!(cfg.cells["critique"]["default"].len(), 1);
    assert!(can_undo(&f.path));
}

#[test]
fn reloader_notices_a_same_length_edit_with_an_unchanged_timestamp() {
    let f = fixture(DEFAULT_YAML);
    let p = f.path.clone();
    let reloader = ConfigReloader::new(f.path.clone(), move || Config::load(&p));
    assert_eq!(
        reloader.get().unwrap().providers["claude"].reserve,
        Some(10.0)
    );
    let before = std::fs::metadata(&f.path).unwrap();
    f.edit(r#"{"op":"set_reserve","provider":"claude","reserve":20}"#)
        .unwrap();
    assert_eq!(std::fs::metadata(&f.path).unwrap().len(), before.len());
    // Worst case: the clock did not move.
    let file = OpenOptions::new().write(true).open(&f.path).unwrap();
    file.set_modified(before.modified().unwrap()).unwrap();
    drop(file);
    assert_eq!(
        reloader.get().unwrap().providers["claude"].reserve,
        Some(20.0)
    );
    // Undo is a same-length edit as well.
    undo(&f.path).unwrap();
    assert_eq!(
        reloader.get().unwrap().providers["claude"].reserve,
        Some(10.0)
    );
}

#[test]
fn new_ops_on_default_block_flow_and_minimal_keep_comments_and_undo() {
    // 1. DEFAULT_YAML: add_kind (tier + description), set_kind_description, remove_kind, set_chooser_model.
    let f = fixture(DEFAULT_YAML);
    let new = f
        .edit(r#"{"op":"add_kind","kind":"  Write   Launch  Tweets  ","description":"Draft launch tweets","tier":"standard","models":[]}"#)
        .unwrap();
    assert!(new.contains("  write-launch-tweets: standard\n"));
    assert!(new.contains("  write-launch-tweets: \"Draft launch tweets\"\n"));
    assert_untouched_but(DEFAULT_YAML, &new, 0);
    assert_eq!(
        f.cfg().descriptions["write-launch-tweets"],
        "Draft launch tweets"
    );
    undo(&f.path).unwrap();
    assert_eq!(f.text(), DEFAULT_YAML);

    // Pinned-only new kind (tier: null, models non-empty) + Unicode key normalization.
    let new = f
        .edit(r#"{"op":"add_kind","kind":"  Café  Tâche_1  ","description":"","tier":null,"models":[{"model":"astra","effort":"high"}]}"#)
        .unwrap();
    assert!(!f.cfg().kinds.contains_key("café-tâche_1"));
    assert_eq!(pins(&f.cfg(), "café-tâche_1", "medium")[0].0, "astra");
    assert!(!f.cfg().descriptions.contains_key("café-tâche_1"));
    assert_untouched_but(DEFAULT_YAML, &new, 0);

    // set_kind_description updates and clears with "".
    let before = f.text();
    let new = f
        .edit(r#"{"op":"set_kind_description","kind":"café-tâche_1","description":"French task"}"#)
        .unwrap();
    assert_untouched_but(&before, &new, 0);
    assert_eq!(f.cfg().descriptions["café-tâche_1"], "French task");
    f.edit(r#"{"op":"set_kind_description","kind":"café-tâche_1","description":""}"#)
        .unwrap();
    assert!(!f.cfg().descriptions.contains_key("café-tâche_1"));

    // remove_kind removes tier, cells, and description, and undo restores them.
    f.edit(r#"{"op":"add_kind","kind":"temp-task","description":"Temporary","tier":"light","models":[{"model":"haiku","effort":"low"}]}"#)
        .unwrap();
    let before_remove = f.text();
    f.edit(r#"{"op":"remove_kind","kind":"temp-task"}"#)
        .unwrap();
    assert!(!f.cfg().kind_names().contains(&"temp-task".to_string()));
    assert!(!f.cfg().descriptions.contains_key("temp-task"));
    assert!(!f.cfg().cells.contains_key("temp-task"));
    undo(&f.path).unwrap();
    assert_eq!(f.text(), before_remove);

    // set_chooser_model across providers + undo.
    let before_chooser = f.text();
    let new = f
        .edit(r#"{"op":"set_chooser_model","provider":"claude","cli_model_id":"haiku"}"#)
        .unwrap();
    assert_untouched_but(&before_chooser, &new, 2);
    assert_eq!(f.cfg().chooser.provider, "claude");
    assert_eq!(f.cfg().chooser.cli_model_id, "haiku");
    undo(&f.path).unwrap();
    assert_eq!(f.text(), before_chooser);

    // 2. BLOCK style with comments.
    let f = fixture(BLOCK);
    let new = f
        .edit(r#"{"op":"add_kind","kind":"smoke-test","description":"Run smoke tests","tier":"light","models":[]}"#)
        .unwrap();
    assert_untouched_but(BLOCK, &new, 0);
    assert!(new.ends_with("descriptions:\n  smoke-test: \"Run smoke tests\"\n"));
    let new = f
        .edit(r#"{"op":"set_chooser_model","provider":"codex","cli_model_id":"gpt-6-luna"}"#)
        .unwrap();
    assert_untouched_but(BLOCK, &new, 0);
    assert_eq!(f.cfg().chooser.provider, "codex");
    assert_eq!(f.cfg().chooser.cli_model_id, "gpt-6-luna");
    f.edit(r#"{"op":"remove_kind","kind":"ui"}"#).unwrap();
    assert!(!f.cfg().kind_names().contains(&"ui".to_string()));
    assert!(!new.contains("# careful") || f.text().contains("# careful"));

    // 3. FLOW style.
    let f = fixture(FLOW);
    let new = f
        .edit(r#"{"op":"add_kind","kind":"write-launch-tweets","description":"Tweet copy","tier":"standard","models":[{"model":"sol","effort":"medium"}]}"#)
        .unwrap();
    assert!(new.contains("write-launch-tweets: standard}"));
    assert!(
        new.contains("write-launch-tweets: {default: [{model: sol, weight: 50, effort: medium}]}")
    );
    assert!(new.contains("descriptions:\n  write-launch-tweets: \"Tweet copy\"\n"));
    f.edit(r#"{"op":"set_kind_description","kind":"write-launch-tweets","description":""}"#)
        .unwrap();
    assert!(!f.text().contains("descriptions:"));
    f.edit(r#"{"op":"remove_kind","kind":"write-launch-tweets"}"#)
        .unwrap();
    assert!(
        !f.cfg()
            .kind_names()
            .contains(&"write-launch-tweets".to_string())
    );
    f.edit(r#"{"op":"set_chooser_model","provider":"claude","cli_model_id":"haiku"}"#)
        .unwrap();
    assert_eq!(f.cfg().chooser.provider, "claude");
    assert_eq!(f.cfg().chooser.cli_model_id, "haiku");

    // 4. MINIMAL (no cells, no descriptions, no chooser).
    let f = fixture(MINIMAL);
    f.edit(r#"{"op":"set_kind_description","kind":"docs","description":"Write docs"}"#)
        .unwrap();
    assert_eq!(f.cfg().descriptions["docs"], "Write docs");
    f.edit(
        r#"{"op":"set_chooser_model","provider":"antigravity","cli_model_id":"gemini-4-neon-low"}"#,
    )
    .unwrap();
    assert_eq!(f.cfg().chooser.provider, "antigravity");
    assert_eq!(f.cfg().chooser.cli_model_id, "gemini-4-neon-low");
    f.edit(r#"{"op":"add_kind","kind":"pinned-one","description":"","tier":null,"models":[{"model":"sol","effort":"medium"}]}"#)
        .unwrap();
    f.edit(r#"{"op":"remove_kind","kind":"docs"}"#).unwrap();
    assert_eq!(f.cfg().kind_names(), vec!["pinned-one"]);
    assert!(!f.cfg().descriptions.contains_key("docs"));
    undo(&f.path).unwrap();
    assert_eq!(f.cfg().kind_names(), vec!["docs", "pinned-one"]);
}

#[test]
fn injection_like_names_and_descriptions_round_trip_or_reject() {
    let f = fixture(DEFAULT_YAML);
    let tricky = [
        r#"Say "hello" and 'bye'"#,
        "key: value, nested: true",
        "hash # not a comment",
        "line 1\nline 2\r\nline 3",
        "🚀 Launch tweets 🎉",
        "---",
        "before\n---\nafter",
    ];
    for desc in tricky {
        let edit = serde_json::json!({
            "op": "set_kind_description",
            "kind": "review",
            "description": desc,
        })
        .to_string();
        let new = f.edit(&edit).unwrap();
        assert_eq!(f.cfg().descriptions["review"], desc, "round trip: {desc:?}");
        // Multi-line descriptions must be written on one physical line as a double-quoted scalar.
        let review_line = new
            .lines()
            .find(|l| l.trim_start().starts_with("review:"))
            .unwrap();
        assert!(
            !review_line.contains('\n'),
            "expected single-line scalar for {desc:?}"
        );
    }

    // "---" and 60-char keys round-trip safely.
    let sixty = "a".repeat(60);
    for key in ["---", sixty.as_str()] {
        let edit = serde_json::json!({
            "op": "add_kind",
            "kind": key,
            "description": "first\n---\nsecond",
            "tier": "light",
            "models": [],
        })
        .to_string();
        f.edit(&edit).unwrap();
        assert!(f.cfg().kinds.contains_key(key), "missing {key}");
        assert_eq!(f.cfg().descriptions[key], "first\n---\nsecond");
        // Subsequent edits still parse and succeed cleanly.
        let remove = serde_json::json!({"op": "remove_kind", "kind": key}).to_string();
        f.edit(&remove).unwrap();
        assert!(!f.cfg().kind_names().contains(&key.to_string()));
    }
}

#[test]
fn rejected_new_ops_leave_bytes_identical() {
    let f = fixture(DEFAULT_YAML);
    let sixty_one = "a".repeat(61);
    let five_zero_one = "🚀".repeat(501);
    let cases = [
        r#"{"op":"add_kind","kind":"","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"   ","description":"","tier":"light","models":[]}"#.to_string(),
        serde_json::json!({"op":"add_kind","kind":sixty_one,"description":"","tier":"light","models":[]}).to_string(),
        r#"{"op":"add_kind","kind":"a/b","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"a\nb","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"a\tb","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"a:b","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"a#b","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"a\"b","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"launch🚀","description":"","tier":"light","models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"UI","description":"","tier":"light","models":[]}"#.to_string(),
        serde_json::json!({"op":"add_kind","kind":"new-task","description":five_zero_one,"tier":"light","models":[]}).to_string(),
        r#"{"op":"add_kind","kind":"new-task","description":"","tier":null,"models":[]}"#.to_string(),
        r#"{"op":"add_kind","kind":"new-task","description":"","tier":null,"models":[{"model":"fable","effort":"high"}]}"#.to_string(),
        serde_json::json!({"op":"set_kind_description","kind":"review","description":five_zero_one}).to_string(),
        r#"{"op":"set_kind_description","kind":"nope","description":"ok"}"#.to_string(),
        r#"{"op":"remove_kind","kind":"nope"}"#.to_string(),
        r#"{"op":"set_chooser_model","provider":"grok","cli_model_id":"x"}"#.to_string(),
        r#"{"op":"set_chooser_model","provider":"antigravity","cli_model_id":"opus"}"#.to_string(),
        r#"{"op":"set_chooser_model","provider":"antigravity","cli_model_id":"gpt-6-luna"}"#.to_string(),
        r#"{"op":"set_chooser_model","provider":"claude","cli_model_id":"fable"}"#.to_string(),
        r#"{"op":"set_chooser_model","provider":"claude","cli_model_id":""}"#.to_string(),
        r#"{"op":"set_chooser_model","provider":"claude","cli_model_id":"-bad"}"#.to_string(),
    ];
    for edit in cases {
        let err = f.edit(&edit).unwrap_err();
        assert!(!err.contains('\n'), "one sentence: {err}");
        assert_eq!(f.text(), DEFAULT_YAML, "{edit}");
        assert!(!can_undo(&f.path));
    }

    // remove_kind refuses to remove the last remaining task.
    let m = fixture(MINIMAL);
    let err = m.edit(r#"{"op":"remove_kind","kind":"docs"}"#).unwrap_err();
    assert!(err.contains("at least one"), "{err}");
    assert_eq!(m.text(), MINIMAL);
}

const PINNED: &str = "\
providers: {claude: {}, codex: {}}
models:
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
  astra: {provider: codex, cli_model_id: gpt-6.3-astra, wrapper: codex-wrapper, tier: frontier}
kinds: {docs: frontier}
cells:
  docs:
    default:
";

fn pin_edit(models: &[(&str, &str)]) -> ConfigEdit {
    ConfigEdit::SetPins {
        kind: "docs".into(),
        difficulty: "default".into(),
        models: models
            .iter()
            .map(|(m, e)| PinModel {
                prioritize: false,
                model: m.to_string(),
                effort: e.to_string(),
            })
            .collect(),
    }
}

#[test]
fn changing_an_effort_keeps_weights_order_and_comments() {
    for (a, b) in [(20, 50), (50, 50)] {
        let before = format!(
            "{PINNED}      - {{model: opus, weight: {a}, effort: high}}  # one\n      - {{model: astra, weight: {b}, effort: high}}  # two\n"
        );
        // The app lists the preferred model first.
        let models = if a < b {
            [("astra", "high"), ("opus", "low")]
        } else {
            [("opus", "low"), ("astra", "high")]
        };
        let after = edit_text(&before, &pin_edit(&models)).unwrap().unwrap();
        assert_eq!(
            after,
            before.replace(
                &format!("opus, weight: {a}, effort: high"),
                &format!("opus, weight: {a}, effort: low")
            )
        );
    }
}

#[test]
fn a_flow_list_keeps_its_comments_when_an_effort_changes() {
    let before = PINNED.replace("default:\n", "default: [\n")
        + "      {model: opus, weight: 50, effort: high}, # why opus\n      {model: astra, weight: 20, effort: high} # why astra\n    ]\n";
    let after = edit_text(&before, &pin_edit(&[("opus", "high"), ("astra", "low")]))
        .unwrap()
        .unwrap();
    assert_eq!(
        after,
        before.replace("weight: 20, effort: high", "weight: 20, effort: low")
    );
}

#[test]
fn pins_at_the_end_of_a_file_without_a_final_newline_can_be_swapped() {
    let before = format!(
        "{PINNED}      - {{model: opus, weight: 50, effort: high}}\n      - {{model: astra, weight: 20, effort: high}}"
    );
    let after = edit_text(&before, &pin_edit(&[("astra", "high"), ("opus", "high")]))
        .unwrap()
        .unwrap();
    let cfg = Config::from_yaml(&after, "t").unwrap();
    let got: Vec<_> = crate::config::by_preference(&cfg.cells["docs"]["default"])
        .iter()
        .map(|e| e.model.clone())
        .collect();
    assert_eq!(got, ["astra", "opus"]);
}

#[test]
fn a_users_own_backup_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let own = dir.path().join("config.yaml.bak");
    std::fs::write(&path, DEFAULT_YAML).unwrap();
    std::fs::write(&own, "mine").unwrap();
    apply(&path, &ConfigEdit::SetChooserEnabled { enabled: false }).unwrap();
    undo(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "mine");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_YAML);
}

#[test]
fn a_switched_off_chooser_does_not_block_the_config() {
    let text = format!(
        "{PINNED}      - {{model: opus, weight: 50, effort: high}}\nchooser: {{enabled: false, cli_model_id: haiku}}\n"
    );
    assert!(Config::from_yaml(&text, "t").is_ok());
}

#[test]
fn an_on_request_model_is_refused_in_any_spelling() {
    let cfg = Config::from_yaml(DEFAULT_YAML, "t").unwrap();
    for id in ["fable", "Fable", "claude-fable-5-2"] {
        assert!(cfg.is_on_request_cli_model("claude", id), "{id}");
    }
    assert!(!cfg.is_on_request_cli_model("claude", "haiku"));
}

#[test]
fn set_swarm_weekly_share_edits_and_rejects_bad_values() {
    let after = edit_text(
        DEFAULT_YAML,
        &ConfigEdit::SetSwarmWeeklyShare { weekly_share: 25.0 },
    )
    .unwrap()
    .unwrap();
    let cfg = Config::from_yaml(&after, "inserted").unwrap();
    assert_eq!(cfg.swarm.weekly_share, 25.0);

    let with_swarm = format!("{DEFAULT_YAML}\nswarm:\n  weekly_share: 15 # weekly cap\n");
    let updated = edit_text(
        &with_swarm,
        &ConfigEdit::SetSwarmWeeklyShare { weekly_share: 12.5 },
    )
    .unwrap()
    .unwrap();
    assert!(updated.contains("# weekly cap"), "{updated}");
    let cfg2 = Config::from_yaml(&updated, "updated").unwrap();
    assert_eq!(cfg2.swarm.weekly_share, 12.5);

    // No-op returns None.
    assert!(
        edit_text(
            &updated,
            &ConfigEdit::SetSwarmWeeklyShare { weekly_share: 12.5 }
        )
        .unwrap()
        .is_none()
    );

    for bad in [0.0, -1.0, 100.5, f64::NAN] {
        assert!(
            edit_text(
                DEFAULT_YAML,
                &ConfigEdit::SetSwarmWeeklyShare { weekly_share: bad }
            )
            .is_err(),
            "{bad}"
        );
    }
}

#[test]
fn the_advisor_and_usage_switches_edit_cleanly_and_keep_comments() {
    let f = fixture(DEFAULT_YAML);
    assert!(f.cfg().advisor.enabled && f.cfg().advisor.automatic && f.cfg().usage.enabled);

    let after = f
        .edit(r#"{"op":"set_advisor_enabled","enabled":false}"#)
        .unwrap();
    assert!(after.contains("advisor:\n  enabled: false"), "{after}");
    assert!(!f.cfg().advisor.enabled);
    assert_untouched_but(DEFAULT_YAML, &after, 2);

    f.edit(r#"{"op":"set_advisor_who","who":"any_other_model"}"#)
        .unwrap();
    f.edit(r#"{"op":"set_usage_enabled","enabled":false}"#)
        .unwrap();
    let cfg = f.cfg();
    assert_eq!(cfg.advisor.who, AdvisorWho::AnyOtherModel);
    assert!(!cfg.usage.enabled);
    assert!(
        f.text().contains("# Swarmyard routing table."),
        "comments stay"
    );
}

#[test]
fn the_log_keeps_texts_and_days_as_told() {
    let f = fixture(DEFAULT_YAML);
    f.edit(r#"{"op":"set_usage_text","enabled":false}"#)
        .unwrap();
    f.edit(r#"{"op":"set_usage_keep_days","days":30}"#).unwrap();
    let cfg = f.cfg();
    assert!(cfg.usage.enabled && !cfg.usage.text && !cfg.usage.keeps_text());
    assert_eq!(cfg.usage.days(), 30);
    for days in ["0", "3651"] {
        let said = f
            .edit(&format!(r#"{{"op":"set_usage_keep_days","days":{days}}}"#))
            .unwrap_err();
        assert!(said.contains("1 to 3650"), "{said}");
    }
    assert_eq!(f.cfg().usage.days(), 30, "a refused change changes nothing");
}

#[test]
fn set_advisors_ends_automatic_and_set_advisors_automatic_restores_it() {
    let f = fixture(DEFAULT_YAML);
    f.edit(
        r#"{"op":"set_advisors","normal":[{"model":"opus","effort":"auto"}],"last_resort":[{"model":"fable","effort":"auto"}]}"#,
    )
    .unwrap();
    let cfg = f.cfg();
    assert!(!cfg.advisor.automatic);
    assert_eq!(cfg.advisor.normal.len(), 1);
    assert_eq!(cfg.advisor.normal[0].model, "opus");
    assert_eq!(cfg.advisor.last_resort.len(), 1);
    assert_eq!(cfg.advisor.last_resort[0].model, "fable");

    // Duplicate model across normal and last_resort is refused.
    let dup = f
        .edit(
            r#"{"op":"set_advisors","normal":[{"model":"opus","effort":"auto"}],"last_resort":[{"model":"opus","effort":"high"}]}"#,
        )
        .unwrap_err();
    assert!(dup.contains("more than once"), "{dup}");

    // Unknown model names valid models.
    let unknown = f
        .edit(
            r#"{"op":"set_advisors","normal":[{"model":"nope","effort":"auto"}],"last_resort":[]}"#,
        )
        .unwrap_err();
    assert!(
        unknown.contains("opus") && unknown.contains("fable"),
        "{unknown}"
    );

    // Return to automatic removes explicit lists.
    f.edit(r#"{"op":"set_advisors_automatic"}"#).unwrap();
    assert!(f.cfg().advisor.automatic);
}

#[test]
fn an_advisor_edit_can_be_undone_like_the_rest() {
    let f = fixture(DEFAULT_YAML);
    f.edit(r#"{"op":"set_advisor_enabled","enabled":false}"#)
        .unwrap();
    assert!(can_undo(&f.path));
    undo(&f.path).unwrap();
    assert_eq!(f.text(), DEFAULT_YAML);
}

#[test]
fn model_lifecycle_add_edit_levels_keywords_and_remove_work_and_undo() {
    let f = fixture(BLOCK);
    // First level edit on a legacy `tier:`/`effort:`/`advisors:` file migrates cleanly.
    f.edit(
        r#"{"op":"set_level","level":"standard","entries":[{"model":"sonnet","effort":"auto"},{"model":"sonnet","effort":"high"},{"model":"neon","effort":"high"}]}"#,
    )
    .unwrap();
    let migrated = f.cfg();
    assert_eq!(migrated.levels["standard"].len(), 3);
    assert_eq!(migrated.models["neon"].cli_model_id, "gemini-4-neon");
    assert_eq!(migrated.models["fable"].model_use, ModelUse::OnRequest);
    assert!(f.text().contains("# my routing") && f.text().contains("# trailing comment"));
    undo(&f.path).unwrap();
    assert_eq!(f.text(), BLOCK);

    // Add a new model, enforcing Gemini-only on Antigravity.
    let agy_err = f
        .edit(
            r#"{"op":"add_model","name":"Bad","provider":"antigravity","cli_model_id":"claude-bad","efforts":["low"]}"#,
        )
        .unwrap_err();
    assert!(agy_err.contains("Gemini models only"), "{agy_err}");

    f.edit(
        r#"{"op":"add_model","name":"Swift Flash","provider":"antigravity","cli_model_id":"gemini-5-swift","efforts":["low","high"],"quotas":null,"use":"tasks","levels":[{"level":"light","effort":"auto"}]}"#,
    )
    .unwrap();
    let cfg = f.cfg();
    assert_eq!(cfg.models["swift-flash"].name, "Swift Flash");
    assert_eq!(cfg.models["swift-flash"].quotas, ["gemini"]);
    assert!(cfg.levels["light"].iter().any(|e| e.model == "swift-flash"));

    // Switching a tasks model to on_request removes it from levels and pins.
    f.edit(r#"{"op":"edit_model","model":"sonnet","use":"on_request"}"#)
        .unwrap();
    let cfg = f.cfg();
    assert_eq!(cfg.models["sonnet"].model_use, ModelUse::OnRequest);
    assert!(cfg.levels.values().flatten().all(|e| e.model != "sonnet"));
    assert!(
        cfg.cells["ui"]["medium"]
            .iter()
            .all(|e| e.model != "sonnet")
    );
    assert!(!cfg.cells["ui"].contains_key("low"));

    // App writer (`config_edit::apply`) MAY turn an `on_request` model back into `tasks`.
    f.edit(r#"{"op":"edit_model","model":"fable","use":"tasks"}"#)
        .unwrap();
    assert_eq!(f.cfg().models["fable"].model_use, ModelUse::Tasks);

    // Remove model refuses if a pinned-only task would be left with no models.
    f.edit(
        r#"{"op":"add_kind","kind":"solo","description":"pinned only","tier":null,"models":[{"model":"opus","effort":"high"}]}"#,
    )
    .unwrap();
    let stranded = f
        .edit(r#"{"op":"remove_model","model":"opus"}"#)
        .unwrap_err();
    assert!(stranded.contains("solo"), "{stranded}");

    // Removing another model cleans up levels, advisor lists, and chooser.
    f.edit(
        r#"{"op":"set_advisors","normal":[{"model":"swift-flash","effort":"low"},{"model":"opus","effort":"high"}],"last_resort":[]}"#,
    )
    .unwrap();
    f.edit(r#"{"op":"remove_model","model":"swift-flash"}"#)
        .unwrap();
    let cfg = f.cfg();
    assert!(!cfg.models.contains_key("swift-flash"));
    assert_eq!(cfg.advisor.normal.len(), 1);

    // Keywords: built-in off/on and custom add/remove.
    f.edit(r#"{"op":"set_keyword","word":"swarm","on":false}"#)
        .unwrap();
    f.edit(r#"{"op":"set_keyword","word":"Fan Out","on":true}"#)
        .unwrap();
    let cfg = f.cfg();
    assert_eq!(cfg.swarm.keywords.off, ["swarm"]);
    assert_eq!(cfg.swarm.keywords.add, ["fan out"]);
    f.edit(r#"{"op":"set_keyword","word":"swarm","on":true}"#)
        .unwrap();
    f.edit(r#"{"op":"set_keyword","word":"fan out","on":false}"#)
        .unwrap();
    let cfg = f.cfg();
    assert!(cfg.swarm.keywords.off.is_empty() && cfg.swarm.keywords.add.is_empty());
}

#[test]
fn names_that_do_not_exist_are_refused_with_the_valid_ones() {
    let f = fixture(DEFAULT_YAML);
    for (edit, valid) in [
        (
            r#"{"op":"set_reserve","provider":"grok","reserve":5}"#,
            "claude, codex",
        ),
        (
            r#"{"op":"set_provider_enabled","provider":"grok","enabled":false}"#,
            "antigravity",
        ),
        (
            r#"{"op":"set_kind_tier","kind":"nope","tier":"light"}"#,
            "implementation",
        ),
        (
            r#"{"op":"set_level","level":"light","entries":[{"model":"nope","effort":"auto"}]}"#,
            "opus",
        ),
        (
            r#"{"op":"set_kind_tier","kind":"docs","tier":"huge"}"#,
            "light, standard or frontier",
        ),
        (
            r#"{"op":"set_pins","kind":"docs","difficulty":"hard","models":[]}"#,
            "default, low, medium or ultrahard",
        ),
    ] {
        let err = f.edit(edit).unwrap_err();
        assert!(err.contains(valid), "{edit}: {err}");
        assert!(!err.contains('\n'));
    }
    assert_eq!(f.text(), DEFAULT_YAML);
}

#[test]
fn nothing_here_can_allow_paid_usage_or_place_an_on_request_model_in_a_level() {
    // No operation has a name or a field for paid usage: the decoder refuses before any code runs.
    for bad in [
        r#"{"op":"set_allow_paid_usage","provider":"claude","allow":true}"#,
        r#"{"op":"set_provider_enabled","provider":"claude","enabled":true,"allow_paid_usage":true}"#,
        r#"{"op":"set_reserve","provider":"claude","reserve":5,"allow_paid_usage":true}"#,
        r#"{"op":"set_model_tier","model":"fable","tier":"frontier"}"#,
        r#"{"op":"set_advisor_model","model":"opus","on":false}"#,
        r#"{"op":"set_premium_advisor","on":false}"#,
    ] {
        assert!(serde_json::from_str::<ConfigEdit>(bad).is_err(), "{bad}");
    }

    // Whatever a valid operation does, paid usage stays off and on-request models stay out of levels/pins.
    let f = fixture(DEFAULT_YAML);
    let before = f.cfg();
    assert!(before.providers.values().all(|p| !p.allow_paid_usage));
    for change in crate::settings::CHANGES {
        let _ = apply(&f.path, &json(change.example));
    }
    let after = f.cfg();
    assert!(after.providers.values().all(|p| !p.allow_paid_usage));
    let on_request: Vec<&String> = after
        .models
        .iter()
        .filter(|(_, m)| m.model_use == ModelUse::OnRequest)
        .map(|(id, _)| id)
        .collect();
    assert_eq!(on_request, ["fable"]);
    assert!(after.levels.values().flatten().all(|e| e.model != "fable"));
    assert!(
        after
            .cells
            .values()
            .flatten()
            .flat_map(|(_, entries)| entries)
            .all(|e| e.model != "fable")
    );

    // Operations that assign work refuse an on-request model outright.
    for edit in [
        r#"{"op":"set_level","level":"light","entries":[{"model":"fable","effort":"auto"}]}"#,
        r#"{"op":"set_pins","kind":"docs","difficulty":"default","models":[{"model":"fable","effort":"high"}]}"#,
        r#"{"op":"add_kind","kind":"new-task","description":"","tier":null,"models":[{"model":"fable","effort":"high"}]}"#,
    ] {
        let g = fixture(DEFAULT_YAML);
        assert!(g.edit(edit).is_err(), "{edit}");
        assert_eq!(g.text(), DEFAULT_YAML, "{edit}");
    }
}

#[test]
fn the_new_ops_work_in_block_and_flow_files() {
    for (text, before_text) in [(BLOCK, BLOCK), (FLOW, FLOW), (MINIMAL, MINIMAL)] {
        let f = fixture(text);
        f.edit(r#"{"op":"set_advisor_enabled","enabled":false}"#)
            .unwrap();
        f.edit(r#"{"op":"set_usage_enabled","enabled":false}"#)
            .unwrap();
        let cfg = f.cfg();
        assert!(!cfg.advisor.enabled && !cfg.usage.enabled);
        f.edit(r#"{"op":"set_advisor_enabled","enabled":true}"#)
            .unwrap();
        f.edit(r#"{"op":"set_usage_enabled","enabled":true}"#)
            .unwrap();
        assert!(f.cfg().advisor.enabled && f.cfg().usage.enabled);
        assert!(f.text().starts_with(&before_text[..8]));
    }
    let f = fixture(BLOCK);
    f.edit(r#"{"op":"set_advisors","normal":[{"model":"opus","effort":"auto"}],"last_resort":[]}"#)
        .unwrap();
    assert_eq!(f.cfg().advisor.normal.len(), 1);
}

/// One model per effort in the file is shown as one model, so every edit must
/// save it as one, keep the pins that named it, and keep everything else.
#[test]
fn a_file_with_one_model_per_effort_is_saved_with_one_model() {
    let old = r#"# mine
providers: {antigravity: {}, claude: {}}
models:
  c: {provider: claude, cli_model_id: c, tier: light}  # cheap
  # Gemini only
  g-medium: {provider: antigravity, quotas: [gemini], cli_model_id: gemini-x-medium, tier: light}
  g-high:   {provider: antigravity, quotas: [gemini], cli_model_id: gemini-x-high, tier: standard}
kinds: {docs: light}
cells:
  ui:
    default:
      - {model: g-high, weight: 50, effort: high}
      - {model: c, weight: 20, effort: high}
"#;
    for edit in [
        r#"{"op":"set_level","level":"light","entries":[{"model":"g","effort":"high"}]}"#,
        r#"{"op":"edit_model","model":"g","name":"Gee"}"#,
        r#"{"op":"edit_model","model":"c","efforts":["high"]}"#,
        r#"{"op":"edit_model","model":"g","efforts":["medium","high"],"cli_model_id":"gemini-y"}"#,
        r#"{"op":"add_model","name":"New","provider":"claude","cli_model_id":"n","efforts":["low"],"levels":[]}"#,
        r#"{"op":"remove_model","model":"g"}"#,
    ] {
        let edit: ConfigEdit = serde_json::from_str(edit).unwrap();
        let new = edit_text(old, &edit).unwrap().expect("a change");
        assert!(
            !new.contains("g-high") && !new.contains("g-medium"),
            "{new}"
        );
        assert!(
            new.starts_with("# mine\n") && new.contains("# cheap"),
            "{new}"
        );
        let cfg = Config::from_yaml(&new, "new").unwrap();
        let pins = &cfg.cells["ui"]["default"];
        if matches!(edit, ConfigEdit::RemoveModel { .. }) {
            assert_eq!(pins.len(), 1, "{new}");
            assert!(!cfg.models.contains_key("g"), "{new}");
        } else {
            assert_eq!(
                (pins[0].model.as_str(), pins[0].effort.as_str()),
                ("g", "high")
            );
            assert_eq!(cfg.models["g"].efforts, ["medium", "high"]);
            assert_eq!(cfg.levels["standard"][0].effort, "high");
        }
    }
}

#[test]
fn an_advisor_of_an_older_file_can_be_allowed_for_tasks() {
    let old = "providers: {claude: {}}\nmodels:\n  c: {provider: claude, cli_model_id: c, tier: light}\nadvisors:\n  f: {provider: claude, cli_model_id: f, tier: frontier}\nkinds: {docs: light}\n";
    let edit = serde_json::from_str(r#"{"op":"edit_model","model":"f","use":"tasks"}"#).unwrap();
    let new = edit_text(old, &edit).unwrap().expect("a change");
    let cfg = Config::from_yaml(&new, "new").unwrap();
    assert_eq!(cfg.models["f"].model_use, ModelUse::Tasks);
    assert!(
        cfg.levels.values().flatten().all(|e| e.model != "f"),
        "{new}"
    );
}

#[test]
fn the_old_default_chooser_becomes_automatic_once() {
    let store = crate::store::Store::open_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    // As files were before there was a `provider`.
    let old = DEFAULT_YAML.replace(
        "  provider: auto\n",
        "  cli_model_id: gemini-4-neon-low\n  timeout_seconds: 45\n",
    );
    let old = old.replacen(
        "  timeout_seconds: 45\n  timeout_seconds: 45\n",
        "  timeout_seconds: 45\n",
        1,
    );
    std::fs::write(&path, &old).unwrap();
    let chooser = || Config::load(&path).unwrap().chooser;
    assert_eq!(chooser().provider, "antigravity");
    let start = Timestamp::UNIX_EPOCH;
    let week = start + OLD_SESSIONS_END;
    adopt_automatic_chooser(&path, &store, start);
    adopt_automatic_chooser(&path, &store, week - SignedDuration::from_secs(1));
    assert_eq!(
        chooser().provider,
        "antigravity",
        "old sessions still read it"
    );
    adopt_automatic_chooser(&path, &store, week);
    assert_eq!(chooser().provider, AUTO_CHOOSER);
    assert!(chooser().cli_model_id.is_empty() && chooser().enabled);

    // Chosen again, it stays.
    std::fs::write(&path, &old).unwrap();
    adopt_automatic_chooser(&path, &store, week);
    assert_eq!(chooser().cli_model_id, "gemini-4-neon-low");

    // Another choice is never touched.
    let other = crate::store::Store::open_memory().unwrap();
    std::fs::write(&path, old.replace("neon-low", "carbon-low")).unwrap();
    adopt_automatic_chooser(&path, &other, start);
    adopt_automatic_chooser(&path, &other, week);
    assert_eq!(chooser().cli_model_id, "gemini-4-carbon-low");
}

#[test]
fn swarm_limits_can_be_edited_independently() {
    let source =
        format!("{DEFAULT_YAML}\nswarm:\n  limits: {{at_once: 4, agents: 20, hours: 2}} # cap\n");
    let f = fixture(&source);
    let after = f.edit(r#"{"op":"set_swarm_limits","hours":0.5}"#).unwrap();
    assert!(after.contains("# cap"));
    assert_eq!(
        f.cfg().swarm.limits,
        crate::config::SwarmLimitConfig {
            hours: 0.5,
            ..Default::default()
        }
    );
    let bad = f.edit(r#"{"op":"set_swarm_limits","at_once":0,"hours":1}"#);
    assert!(bad.is_err());
    assert_eq!(f.text(), after);
    undo(&f.path).unwrap();
    assert_eq!(f.text(), source);
    f.edit(r#"{"op":"set_swarm_limits","at_once":16}"#).unwrap();
    assert_eq!(f.cfg().swarm.limits.at_once, 16);
}

#[test]
fn a_profile_preserves_custom_settings_and_has_one_undo() {
    let source = BLOCK.replace(
        "  docs: standard",
        "  docs: standard # docs\n  custom: frontier",
    );
    let f = fixture(&source);
    let before = f.cfg();
    let after = f.edit(r#"{"op":"apply_profile","profile":"occasional","limits":{"at_once":3,"agents":7,"hours":1.5,"weekly_share":6},"kinds":{"docs":"standard","architecture":"frontier","custom":"light"}}"#).unwrap();
    let cfg = f.cfg();
    assert_eq!(
        cfg.swarm.limits,
        crate::config::SwarmLimitConfig {
            at_once: 3,
            agents: 7,
            hours: 1.5,
        }
    );
    assert_eq!(cfg.swarm.weekly_share, 6.0);
    assert_eq!(cfg.kinds["review"], "standard");
    assert_eq!(cfg.kinds["docs"], "standard");
    assert_eq!(cfg.kinds["custom"], "frontier");
    assert!(!cfg.kinds.contains_key("architecture"));
    assert!(cfg.chooser.enabled);
    assert_eq!(cfg.chooser.provider, AUTO_CHOOSER);
    assert_eq!(cfg.models, before.models);
    assert_eq!(cfg.providers, before.providers);
    assert_eq!(cfg.cells, before.cells);
    assert!(after.contains("# docs") && after.contains("# careful"));
    let bad = f.edit(r#"{"op":"apply_profile","profile":"power","kinds":{"docs":"invalid"}}"#);
    assert!(bad.is_err());
    assert_eq!(f.text(), after);
    undo(&f.path).unwrap();
    assert_eq!(f.text(), source);
    assert!(!can_undo(&f.path));
}

#[test]
fn a_priority_is_written_kept_and_taken_back() {
    let on = |cfg: &Config, level: &str| -> Vec<String> {
        (cfg.levels[level].iter())
            .filter(|e| e.prioritize)
            .map(|e| e.model.clone())
            .collect()
    };
    let level = |extra: &str| {
        format!(
            r#"{{"op":"set_level","level":"light","entries":[{{"model":"haiku","effort":"auto"}},{{"model":"luna","effort":"auto"{extra}}},{{"model":"neon","effort":"medium"}}]}}"#
        )
    };
    let f = fixture(DEFAULT_YAML);
    f.edit(&level(r#","prioritize":true"#)).unwrap();
    assert!(
        f.text()
            .contains("- {model: luna, effort: auto, prioritize: true}")
    );
    assert_eq!(on(&f.cfg(), "light"), ["luna"]);
    // Other edits leave it, on a line of any style.
    let odd = f.text().replace(
        "- {model: luna, effort: auto, prioritize: true}",
        "- model: luna  # mine\n      effort: auto\n      prioritize: true",
    );
    let g = fixture(&odd);
    g.edit(r#"{"op":"apply_profile","profile":"power"}"#)
        .unwrap();
    g.edit(r#"{"op":"set_level","level":"light","entries":[{"model":"haiku","effort":"low"},{"model":"luna","effort":"auto","prioritize":true},{"model":"neon","effort":"medium"}]}"#).unwrap();
    assert!(g.text().contains("# mine") && on(&g.cfg(), "light") == ["luna"]);
    g.edit(&level("")).unwrap();
    assert!(on(&g.cfg(), "light").is_empty());
    f.edit(&level("")).unwrap();
    assert!(on(&f.cfg(), "light").is_empty());

    // In a job's own list, which keeps its order.
    f.edit(r#"{"op":"set_pins","kind":"critique","difficulty":"default","models":[{"model":"astra","effort":"auto"},{"model":"opus","effort":"auto","prioritize":true}]}"#).unwrap();
    let list = &f.cfg().cells["critique"]["default"];
    assert_eq!(
        (list[0].model.as_str(), list[0].prioritize),
        ("astra", false)
    );
    assert_eq!((list[1].model.as_str(), list[1].prioritize), ("opus", true));
    assert_eq!(pins(&f.cfg(), "critique", "low")[1].1, PRIORITY_WEIGHT);
}

#[test]
fn a_profile_gives_design_and_images_their_models() {
    let names = |cfg: &Config, kind: &str| {
        (pins(cfg, kind, "medium").iter())
            .map(|p| p.0.clone())
            .collect::<Vec<_>>()
    };
    let apply = r#"{"op":"apply_profile","profile":"power"}"#;
    // A config from before these lists and the image job.
    let start = DEFAULT_YAML.find("\ncells:\n").unwrap();
    let end = start + DEFAULT_YAML[start..].find("\nchooser:\n").unwrap();
    let old = format!("{}{}", &DEFAULT_YAML[..start], &DEFAULT_YAML[end..])
        .lines()
        .filter(|line| !line.starts_with("  image:"))
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    let f = fixture(&old);
    assert!(f.cfg().cells.is_empty() && !f.cfg().kinds.contains_key("image"));
    f.edit(apply).unwrap();
    for kind in ["ui", "animation", "critique"] {
        assert_eq!(names(&f.cfg(), kind), ["astra", "opus", "neon"], "{kind}");
        // Pace decides between equal weights, so they must survive.
        let weights = f.cfg().cells[kind]["default"]
            .iter()
            .map(|e| e.weight)
            .collect::<Vec<_>>();
        let judges = kind == "critique";
        assert_eq!(
            weights,
            if judges { [50, 50, 50] } else { [50, 20, 20] },
            "{kind}"
        );
    }
    assert_eq!(names(&f.cfg(), "image"), ["sol", "helium"]);
    assert_eq!(f.cfg().kinds["image"], "standard");
    assert!(crate::profiles::missing_own_models(&f.cfg()).is_empty());
    let once = f.text();
    f.edit(apply).unwrap();
    assert_eq!(f.text(), once);
    // Without Astra design follows its level; images go to who can make them.
    let f = fixture(FLOW);
    f.edit(apply).unwrap();
    assert_eq!(names(&f.cfg(), "image"), ["sol"]);
    assert_eq!(f.cfg().cells.len(), 2);
}

#[test]
#[ignore = "a check by hand: SWARMYARD_TRY=<a copy of a config>"]
fn try_a_profile_on_a_copy() {
    let text = std::fs::read_to_string(std::env::var("SWARMYARD_TRY").unwrap()).unwrap();
    let f = fixture(&text);
    f.edit(r#"{"op":"apply_profile","profile":"ultra"}"#)
        .unwrap();
    println!("{:#?}", f.cfg().cells);
    println!("{}", f.text());
}

#[test]
fn chat_tools_cannot_raise_swarm_limits_through_a_profile() {
    let f = fixture(DEFAULT_YAML);
    for edit in [
        r#"{"op":"set_swarm_limits","at_once":5}"#,
        r#"{"op":"set_swarm_limits","agents":21}"#,
        r#"{"op":"set_swarm_limits","hours":3}"#,
        r#"{"op":"apply_profile","profile":"ultra"}"#,
    ] {
        assert!(
            apply_from_chat(&f.path, &json(edit))
                .unwrap_err()
                .contains("cannot be done with chat tools")
        );
        assert_eq!(f.text(), DEFAULT_YAML);
    }
    apply_from_chat(
        &f.path,
        &json(r#"{"op":"apply_profile","profile":"occasional"}"#),
    )
    .unwrap();
    assert_eq!(f.cfg().swarm.limits.agents, 6);
}

const FIRST_RELEASE: &str = include_str!("../../tests/fixtures/configs/v0.1.0.yaml");

#[test]
fn an_older_form_is_rewritten_once_and_means_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, FIRST_RELEASE).unwrap();
    let before = Config::load(&path).unwrap();

    let old = try_upgrade_form(&path).unwrap().expect("an older form");
    assert_eq!(std::fs::read_to_string(&old).unwrap(), FIRST_RELEASE);
    let text = std::fs::read_to_string(&path).unwrap();
    let raw: Value = serde_yaml_ng::from_str(&text).unwrap();
    assert!(raw.get("levels").is_some());
    assert!(raw["models"]["opus"].get("tier").is_none());
    let after = Config::load(&path).unwrap();
    assert_eq!(before.models, after.models);
    assert_eq!(before.levels, after.levels);
    assert_eq!(before.cells, after.cells);

    assert_eq!(try_upgrade_form(&path).unwrap(), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn todays_form_and_a_missing_file_are_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    assert_eq!(try_upgrade_form(&path).unwrap(), None);
    assert!(!path.exists());
    std::fs::write(&path, DEFAULT_YAML).unwrap();
    assert_eq!(try_upgrade_form(&path).unwrap(), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_YAML);
}

#[test]
fn an_edit_keeps_settings_of_a_newer_version_or_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let newer = format!("{DEFAULT_YAML}\nshiny: {{new: true}}\n");
    std::fs::write(&path, &newer).unwrap();
    let off = ConfigEdit::SetAdvisorEnabled { enabled: false };
    apply(&path, &off).unwrap();
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("shiny: {new: true}")
    );

    let model = DEFAULT_YAML.replacen("cli_model_id: haiku,", "cli_model_id: haiku, shiny: 1,", 1);
    assert_ne!(model, DEFAULT_YAML);
    std::fs::write(&path, &model).unwrap();
    let gone = ConfigEdit::RemoveModel {
        model: "haiku".into(),
    };
    let err = apply(&path, &gone).unwrap_err();
    assert!(err.contains("models.haiku.shiny"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), model);
}

#[test]
fn an_older_form_waits_until_old_sessions_ended() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, FIRST_RELEASE).unwrap();
    let store = Store::open_memory().unwrap();
    let start: Timestamp = "2026-12-20T10:00:00Z".parse().unwrap();
    let unchanged = || std::fs::read_to_string(&path).unwrap() == FIRST_RELEASE;
    upgrade_form(&path, &store, start);
    upgrade_form(&path, &store, start + SignedDuration::from_hours(6 * 24));
    assert!(unchanged());
    upgrade_form(&path, &store, start + SignedDuration::from_hours(7 * 24));
    assert!(!unchanged());
}

#[test]
fn grok_monitor_is_independent_of_routing() {
    let f = fixture(BLOCK);
    let original = f.cfg();
    assert!(original.app.monitor_grok);
    f.edit(r#"{"op":"set_monitor_grok","enabled":false}"#)
        .unwrap();
    assert!(!f.cfg().app.monitor_grok);
    assert_eq!(f.cfg().providers, original.providers);
    undo(&f.path).unwrap();
    assert_eq!(f.cfg(), original);
}

#[test]
fn existing_installs_open_in_plum_and_can_keep_classic_blue() {
    use crate::config::AppTheme;
    for text in [
        BLOCK.to_string(),
        format!("{BLOCK}app:\n  live_card: false # quiet\n  auto_update: false\n"),
    ] {
        let f = fixture(&text);
        let before = f.cfg().app;
        assert_eq!(before.theme, AppTheme::Plum);
        assert_eq!(f.text(), text);
        f.edit(r#"{"op":"set_theme","theme":"blue"}"#).unwrap();
        let mut blue = f.cfg().app;
        assert_eq!(blue.theme, AppTheme::Blue);
        blue.theme = AppTheme::Plum;
        assert_eq!(blue, before);
        undo(&f.path).unwrap();
        assert_eq!(f.text(), text);
        f.edit(r#"{"op":"set_theme","theme":"blue"}"#).unwrap();
        f.edit(r#"{"op":"apply_profile","profile":"power"}"#)
            .unwrap();
        assert_eq!(f.cfg().app.theme, AppTheme::Blue);
        f.edit(r#"{"op":"set_theme","theme":"plum"}"#).unwrap();
        assert_eq!(f.cfg().app.theme, AppTheme::Plum);
    }
}

#[test]
fn dock_preferences_preserve_the_old_switch_and_undo_together() {
    use crate::config::{CardPreferences, CardStyle};
    let text = format!("{BLOCK}app:\n  live_card: false # quiet\n  auto_update: false\n");
    let f = fixture(&text);
    let initial = f.cfg().app;
    assert!(!initial.live_card);
    assert_eq!(initial.card_style, CardStyle::Bubble);
    assert!(!initial.dock_hover);
    let changed = f.edit(r#"{"op":"set_card_style","card":{"live_card":true,"card_style":"dock_left","dock_hover":true}}"#).unwrap();
    assert!(changed.contains("# quiet"));
    let cfg = f.cfg();
    assert!(!cfg.app.auto_update);
    assert_eq!(
        cfg.app.card(),
        CardPreferences {
            live_card: true,
            card_style: CardStyle::DockLeft,
            dock_hover: true
        }
    );
    undo(&f.path).unwrap();
    assert_eq!(f.text(), text);
}

#[test]
fn setup_saves_the_dock_with_the_profile_and_later_profile_changes_keep_it() {
    use crate::config::CardStyle;
    let f = fixture(BLOCK);
    f.edit(r#"{"op":"apply_profile","profile":"power","card":{"live_card":true,"card_style":"dock_right","dock_hover":false}}"#).unwrap();
    assert_eq!(f.cfg().app.card().card_style, CardStyle::DockRight);
    f.edit(r#"{"op":"set_live_card","enabled":false}"#).unwrap();
    f.edit(r#"{"op":"apply_profile","profile":"occasional"}"#)
        .unwrap();
    assert!(!f.cfg().app.card().live_card);
    assert_eq!(f.cfg().app.card().card_style, CardStyle::DockRight);
}

/// Today's form, with comments, own levels, a pinned list and an advisor list.
const OWN_LEVELS: &str = "# mine
providers:
  claude: {reserve: 25} # keep a lot
  codex: {}

models:
  opus: {name: My Opus, provider: claude, cli_model_id: opus, efforts: [medium, high, xhigh], quotas: [weekly]}
  sol: {name: Sol, provider: codex, cli_model_id: gpt-6.2-sol, efforts: [medium, high], quotas: [weekly]} # fast

levels:
  light: [{model: sol, effort: medium}] # cheap
  # only these two
  standard:
    - {model: sol, effort: high, prioritize: true} # first
    - {model: opus, effort: high}
  frontier:
    - {model: opus, effort: xhigh}
kinds: {docs: standard, review: frontier}
cells:
  docs:
    default: # my order
      - {model: opus, weight: 30, effort: high}
      - {model: sol, weight: 10, effort: medium}
advisor:
  normal: [{model: opus, effort: high}] # only this
# the end
";

const ADD_GROK: &str = r#"{"op":"add_provider","provider":"grok"}"#;

#[test]
fn adding_a_provider_keeps_what_the_user_wrote_and_one_undo_takes_it_back() {
    let f = fixture(OWN_LEVELS);
    let before = f.cfg();
    let text = f.edit(ADD_GROK).unwrap();
    // The light level is a list in one line, so its new model changes that line.
    assert_untouched_but(OWN_LEVELS, &text, 1);
    assert!(text.contains("# cheap"));
    let mut cfg = f.cfg();
    assert!(cfg.enabled("grok"));
    let added = cfg.models.remove("grok-4-7").unwrap();
    assert_eq!(&added, &more_providers().models["grok-4-7"]);
    assert_eq!(cfg.models, before.models);
    for (level, effort) in [
        ("light", Some("low")),
        ("standard", Some("auto")),
        ("frontier", Some("xhigh")),
    ] {
        let list = cfg.levels.get_mut(level).unwrap();
        let last = list.pop_if(|e| e.model == "grok-4-7");
        assert_eq!(last.map(|e| e.effort).as_deref(), effort, "{level}");
    }
    assert_eq!(cfg.levels, before.levels);
    assert_eq!(cfg.cells, before.cells);
    assert_eq!(cfg.advisor, before.advisor);

    // A second time there is nothing to do, and the undo is still for the first.
    assert_eq!(f.edit(ADD_GROK).unwrap(), text);
    undo(&f.path).unwrap();
    assert_eq!(f.text(), OWN_LEVELS);
    assert!(!can_undo(&f.path));
}

#[test]
fn a_provider_is_added_to_a_file_of_any_form() {
    for text in [BLOCK, FLOW, MINIMAL, DEFAULT_YAML] {
        let f = fixture(text);
        let new = f.edit(ADD_GROK).unwrap();
        for comment in text.lines().filter(|l| l.trim_start().starts_with('#')) {
            assert!(new.contains(comment), "{comment}");
        }
        let cfg = f.cfg();
        let has = |level: &str| cfg.levels[level].iter().any(|e| e.model == "grok-4-7");
        assert!(has("light") && has("standard") && has("frontier"));
        // Last in the lists of the default; no list is made or changed in the others.
        for kind in ["ui", "animation", "critique"] {
            let list = cfg.cells.get(kind).and_then(|by| by.get("default"));
            let last = list.and_then(|l| l.last()).map(|e| (&*e.model, e.weight));
            let weight = if kind == "critique" { 49 } else { 19 };
            let expected = (text == DEFAULT_YAML).then_some(("grok-4-7", weight));
            assert_eq!(last, expected, "{kind}");
            if text == DEFAULT_YAML {
                let shipped = Config::from_yaml(text, "default").unwrap();
                let own = &cfg.cells[kind]["default"][..3];
                assert_eq!(own, shipped.cells[kind]["default"], "{kind}");
                assert_eq!(own[0].model, "astra");
            }
        }
        undo(&f.path).unwrap();
        assert_eq!(f.text(), text);
    }

    // Without a file the default settings become one.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    apply(&path, &json(ADD_GROK)).unwrap();
    assert!(Config::load(&path).unwrap().enabled("grok"));
    undo(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_YAML);
}

#[test]
fn an_added_backup_goes_last_in_the_users_own_lists() {
    // Equal weights, a star and a comment of the user stay.
    let list = "      - {model: opus, weight: 30, effort: high} # look
      - {model: sol, weight: 30, effort: medium, prioritize: true}
";
    let text = OWN_LEVELS.replace("cells:\n", &format!("cells:\n  ui:\n    default:\n{list}"));
    let f = fixture(&text);
    let new = f.edit(ADD_GROK).unwrap();
    assert_untouched_but(&text, &new, 1); // the light level, a list in one line
    assert!(new.contains("# cheap") && new.contains("# look"));
    let ui = f.cfg().cells["ui"]["default"].clone();
    let got: Vec<_> = (ui.iter())
        .map(|e| (&*e.model, e.weight, e.prioritize))
        .collect();
    assert_eq!(
        got,
        [
            ("opus", 30, false),
            ("sol", 30, true),
            ("grok-4-7", 29, false)
        ]
    );
    undo(&f.path).unwrap();
    assert_eq!(f.text(), text);

    // A list that would lose a setting of a newer version stays; the provider is added.
    let newer = text.replace(
        &format!("\n{list}"),
        " [{model: opus, effort: high, shiny: 1}, {model: sol, effort: medium}]\n",
    );
    assert_ne!(newer, text);
    let f = fixture(&newer);
    let new = f.edit(ADD_GROK).unwrap();
    assert!(new.contains("shiny: 1") && f.cfg().enabled("grok"));
}

/// The lists of the last release leave Antigravity out: without Claude and Codex its
/// models stand in, and an added backup must not come before them.
#[test]
fn an_added_backup_does_not_take_the_place_of_a_main_provider() {
    let saved = include_str!("../../tests/fixtures/configs/v0.4.3.yaml");
    let f = fixture(saved);
    let before = f.cfg();
    f.edit(ADD_GROK).unwrap();
    assert_eq!(f.cfg().cells, before.cells);
    let gone = |names: &[&str]| {
        let missing = names.iter().map(|n| n.to_string()).collect();
        f.cfg().with_missing(missing).cell("ui", "medium").unwrap()
    };
    let cell = gone(&["claude", "codex"]);
    let best = cell.entries.iter().max_by_key(|e| e.weight).unwrap();
    assert!(cell.stand_in && ["neon", "helium"].contains(&&*best.model));
    let cell = gone(&["claude", "codex", "antigravity"]);
    assert!(cell.stand_in && cell.entries.iter().all(|e| e.model == "grok-4-7"));

    // One that is switched off when Grok is added may come back.
    let mut off = Config::from_yaml(saved, "saved").unwrap();
    off.providers.get_mut("antigravity").unwrap().enabled = Some(false);
    let more = crate::providers::test_support::added(saved, "grok");
    assert!(super::plan_added_pins(&off, &more, "grok").is_empty());
}

#[test]
fn a_backup_can_be_added_to_the_config_of_every_release() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/configs");
    for file in std::fs::read_dir(dir).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        let f = fixture(&text);
        f.edit(ADD_GROK).unwrap();
        assert!(f.cfg().enabled("grok"));
        undo(&f.path).unwrap();
        assert_eq!(f.text(), text);
    }
}

#[test]
fn adding_a_provider_that_is_off_only_switches_it_on() {
    let f = fixture(OWN_LEVELS);
    f.edit(ADD_GROK).unwrap();
    f.edit(r#"{"op":"remove_model","model":"grok-4-7"}"#)
        .unwrap();
    f.edit(r#"{"op":"set_provider_enabled","provider":"grok","enabled":false}"#)
        .unwrap();
    f.edit(ADD_GROK).unwrap();
    assert!(f.cfg().enabled("grok"));
    assert!(
        !f.cfg().models.contains_key("grok-4-7"),
        "the user removed it"
    );
}

#[test]
fn only_a_supported_provider_can_be_added() {
    let f = fixture(OWN_LEVELS);
    let add = |name: &str| f.edit(&format!(r#"{{"op":"add_provider","provider":"{name}"}}"#));
    for p in providers::PROVIDERS.iter().filter(|p| !p.supported) {
        let err = add(p.name).unwrap_err();
        assert!(
            err.contains("cannot run") && err.contains(p.product),
            "{err}"
        );
    }
    assert!(add("gork").unwrap_err().contains("knows no provider"));
    assert!(
        add("antigravity")
            .unwrap_err()
            .contains("no list of models")
    );
    assert_eq!(f.text(), OWN_LEVELS);
    assert!(!can_undo(&f.path));

    // A file from a newer version has it already, and this one still cannot run it.
    let newer = OWN_LEVELS.replace("  codex: {}\n", "  codex: {}\n  copilot: {}\n");
    let f = fixture(&newer);
    assert!(
        f.edit(r#"{"op":"add_provider","provider":"copilot"}"#)
            .unwrap_err()
            .contains("cannot run Copilot yet")
    );
    assert_eq!(f.text(), newer);

    // Its model has a name that the user gave to another one: nothing is half done.
    let taken = OWN_LEVELS
        .replace("  sol: {name", "  grok-4-7: {name")
        .replace("model: sol,", "model: grok-4-7,");
    let f = fixture(&taken);
    assert!(f.edit(ADD_GROK).unwrap_err().contains("already a model"));
    assert_eq!(f.text(), taken);
}

#[test]
fn an_added_provider_is_refused_as_advisor_and_chooser() {
    let f = fixture(OWN_LEVELS);
    let text = f.edit(ADD_GROK).unwrap();
    for (edit, says) in [
        (
            r#"{"op":"set_advisors","normal":[{"model":"grok-4-7","effort":"auto"}],"last_resort":[]}"#,
            "cannot advise yet",
        ),
        (
            r#"{"op":"set_chooser_model","provider":"grok","cli_model_id":"grok-4.7"}"#,
            "not a supported chooser",
        ),
    ] {
        let err = f.edit(edit).unwrap_err();
        assert!(err.contains(says), "{err}");
    }
    assert_eq!(f.text(), text);
}

#[test]
fn local_provider_add_switch_and_remove_each_take_one_undo() {
    let add = json(
        r#"{"op":"add_provider","provider":"opencode","server":"ollama","model":"lab/toy:7b"}"#,
    );
    let change = json(
        r#"{"op":"add_provider","provider":"opencode","server":"lmstudio","model":"lab/other"}"#,
    );
    let remove = json(r#"{"op":"remove_provider","provider":"opencode"}"#);
    for text in [DEFAULT_YAML, OWN_LEVELS, BLOCK, FLOW, MINIMAL] {
        let f = fixture(text);
        let before = f.cfg();
        let save = |edit| apply_from_chat(&f.path, edit).unwrap();
        save(&add);
        let added = f.text();
        let cfg = f.cfg();
        assert_eq!(cfg.local_app(), Some(LocalApp::Ollama));
        let id = local_entry(&cfg, "opencode").unwrap().unwrap();
        assert_eq!(cfg.models[id].cli_model_id, "lab/toy:7b");
        assert_eq!(cfg.models[id].name, "lab/toy:7b");
        assert!(cfg.models[id].quotas.is_empty());
        assert_eq!(cfg.levels["light"].last().unwrap().model, id);
        assert_eq!(cfg.levels["standard"], before.levels["standard"]);
        assert_eq!(cfg.levels["frontier"], before.levels["frontier"]);
        assert_eq!(cfg.advisor, before.advisor);
        assert_eq!(cfg.cells, before.cells);
        save(&add);
        assert_eq!(f.text(), added);
        undo(&f.path).unwrap();
        assert_eq!(f.text(), text);

        save(&add);
        save(&change);
        let changed = f.cfg();
        assert_eq!(changed.local_app(), Some(LocalApp::LmStudio));
        assert_eq!(changed.models[id].cli_model_id, "lab/other");
        assert_eq!(changed.models.len(), cfg.models.len());
        assert_eq!(changed.levels, cfg.levels);
        undo(&f.path).unwrap();
        assert_eq!(f.text(), added);
        save(&remove);
        let removed = f.cfg();
        assert_eq!(removed.providers, before.providers);
        assert_eq!(removed.models, before.models);
        assert_eq!(removed.levels, before.levels);
        undo(&f.path).unwrap();
        assert_eq!(f.text(), added);
    }
}

#[test]
fn a_local_model_is_refused_above_the_light_level() {
    let f = fixture(DEFAULT_YAML);
    let add = json(
        r#"{"op":"add_provider","provider":"opencode","server":"ollama","model":"lab/toy:7b"}"#,
    );
    apply_from_chat(&f.path, &add).unwrap();
    let cfg = f.cfg();
    let id = local_entry(&cfg, "opencode").unwrap().unwrap();
    let before = f.text();
    for level in ["standard", "frontier"] {
        let edit = json(&format!(
            r#"{{"op":"set_level","level":"{level}","entries":[{{"model":"{id}"}}]}}"#
        ));
        let why = apply_from_chat(&f.path, &edit).unwrap_err().to_string();
        assert!(why.contains("light, read-only"), "{level}: {why}");
    }
    assert_eq!(f.text(), before);
}

#[test]
fn local_provider_needs_a_server_and_a_safe_model_id() {
    let f = fixture(DEFAULT_YAML);
    for edit in [
        r#"{"op":"add_provider","provider":"opencode"}"#,
        r#"{"op":"add_provider","provider":"opencode","model":"test"}"#,
        r#"{"op":"add_provider","provider":"opencode","server":"ollama"}"#,
        r#"{"op":"add_provider","provider":"opencode","server":"https://example.com","model":"test"}"#,
        r#"{"op":"add_provider","provider":"opencode","server":"lmstudio","model":"{file:bad}"}"#,
        r#"{"op":"add_provider","provider":"opencode","server":"ollama","model":"test:cloud"}"#,
        r#"{"op":"add_provider","provider":"grok","server":"ollama","model":"test"}"#,
        r#"{"op":"remove_provider","provider":"codex"}"#,
    ] {
        assert!(f.edit(edit).is_err(), "{edit}");
        assert_eq!(f.text(), DEFAULT_YAML);
        assert!(!can_undo(&f.path));
    }
}

#[test]
fn local_provider_chat_reports_the_server_and_keeps_pins_when_switching() {
    use crate::server::settings;
    use serde_json::json;
    let f = fixture(DEFAULT_YAML);
    let path = &f.path;
    let change = |edit| settings::change(path, json!({"edit":edit}).as_object().cloned()).unwrap();
    let add = change(
        json!({"op":"add_provider","provider":"opencode","server":"ollama","model":"lab/toy:7b"}),
    );
    assert!(add.applied && add.can_undo);
    assert!(add.message.contains("Ollama") && add.message.contains("lab/toy:7b"));
    assert!(add.message.contains("no quota") && !add.message.contains('%'));
    let cfg = f.cfg();
    let id = local_entry(&cfg, "opencode").unwrap().unwrap();
    change(
        json!({"op":"set_pins", "kind":"triage", "difficulty":"default","models":[{"model":id,"effort":"auto"}]}),
    );
    let before = f.cfg();
    let switched = change(
        json!({"op":"add_provider","provider":"opencode","server":"lmstudio","model":"lab/other"}),
    );
    assert!(switched.message.contains("LM Studio") && switched.message.contains("lab/other"));
    assert_eq!(f.cfg().cells, before.cells);
    let removed = change(json!({"op":"remove_provider","provider":"opencode"}));
    assert!(removed.applied && removed.can_undo);
    assert_eq!(f.cfg().cells, cfg.cells);
    settings::undo(path).unwrap();
    let restored = f.cfg();
    assert_eq!(restored.local_app(), Some(LocalApp::LmStudio));
    assert_eq!(restored.cells, before.cells);
}

#[test]
fn a_local_model_is_pinned_only_to_light_tasks() {
    let f = fixture(DEFAULT_YAML);
    f.edit(r#"{"op":"add_provider","provider":"opencode","server":"ollama","model":"lab/toy:7b"}"#)
        .unwrap();
    let cfg = f.cfg();
    let id = local_entry(&cfg, "opencode").unwrap().unwrap();
    let pin = |kind: &str, difficulty: &str| {
        f.edit(&format!(
            r#"{{"op":"set_pins","kind":"{kind}","difficulty":"{difficulty}","models":[{{"model":"{id}","effort":"auto"}}]}}"#
        ))
    };
    for (kind, difficulty) in [
        ("research", "default"),
        ("image", "default"),
        ("triage", "ultrahard"),
    ] {
        assert!(pin(kind, difficulty).is_err(), "{kind}/{difficulty}");
    }
    pin("triage", "low").unwrap();
    pin("triage", "default").unwrap();
    let add = |tier: &str| {
        f.edit(&format!(
            r#"{{"op":"add_kind","kind":"k{}","description":"","tier":{tier},"models":[{{"model":"{id}","effort":"auto"}}]}}"#,
            tier.len()
        ))
    };
    assert!(add("null").is_err() && add(r#""standard""#).is_err());
    add(r#""light""#).unwrap();
}
