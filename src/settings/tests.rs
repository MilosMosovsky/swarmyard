use super::*;
use crate::config::DEFAULT_YAML;
use crate::config_edit::ConfigEdit;
use std::collections::BTreeSet;

fn default_config() -> Config {
    Config::from_yaml(DEFAULT_YAML, "default").unwrap()
}

fn value_of(settings: &[Setting], what: &str) -> String {
    settings
        .iter()
        .find(|s| s.what == what)
        .unwrap_or_else(|| panic!("no setting {what:?} in {settings:#?}"))
        .value
        .clone()
}

#[test]
fn settings_are_said_in_plain_words() {
    let settings = describe(&default_config());
    assert_eq!(
        value_of(&settings, "Claude: weekly quota kept for you"),
        "10%"
    );
    assert_eq!(value_of(&settings, "Codex: used for work"), "yes");
    assert!(
        value_of(&settings, "Model opus (Claude)").contains("for tasks"),
        "{settings:#?}"
    );
    assert!(
        value_of(&settings, "Model fable (Claude)").contains("on request only"),
        "{settings:#?}"
    );
    assert!(value_of(&settings, "Level frontier: models").contains("opus"));
    assert_eq!(value_of(&settings, "Task docs: lowest level"), "standard");
    assert_eq!(value_of(&settings, "Swarm: agents at once"), "4");
    assert_eq!(value_of(&settings, "Swarm: agents in total"), "20");
    assert_eq!(value_of(&settings, "Swarm: hours awake"), "2");
    assert_eq!(
        value_of(&settings, "Swarm: share of each weekly quota"),
        "10%"
    );
    assert_eq!(
        value_of(&settings, "Swarm: built-in trigger words switched off"),
        "none"
    );
    assert_eq!(value_of(&settings, "Swarm: custom trigger words"), "none");
    assert_eq!(value_of(&settings, "Advisor"), "on");
    assert!(value_of(&settings, "Advisor: who may advise").contains("other_company"));
    assert!(value_of(&settings, "Advisor: selection").starts_with("automatic"));
    assert!(value_of(&settings, "Advisor: normal models").contains("opus"));
    assert!(value_of(&settings, "Advisor: last-resort models").contains("fable"));
    assert_eq!(value_of(&settings, "Usage records"), "on");
}

#[test]
fn a_long_description_is_cut_in_the_answer_only() {
    let mut cfg = default_config();
    cfg.descriptions.insert("docs".into(), "word ".repeat(60));
    let said = value_of(&describe(&cfg), "Task docs: description");
    assert!(said.chars().count() <= SHORT_TEXT, "{said}");
    assert!(said.ends_with('…'));
    assert!(
        cfg.descriptions["docs"].len() > 200,
        "the config keeps it all"
    );
}

#[test]
fn differences_say_what_was_and_what_is() {
    let before = default_config();
    let mut after = before.clone();
    after.providers.get_mut("claude").unwrap().reserve = Some(20.0);
    after.advisor.who = AdvisorWho::AnyOtherModel;
    after.swarm.keywords.add.push("fan out".into());
    after.kinds.remove("docs");
    after.kinds.insert("slides".into(), "light".into());
    let changes = differences(&before, &after);
    let find = |what: &str| changes.iter().find(|c| c.what == what).cloned();
    assert_eq!(
        find("Claude: weekly quota kept for you"),
        Some(Difference {
            what: "Claude: weekly quota kept for you".into(),
            old: "10%".into(),
            new: "20%".into()
        })
    );
    let who = find("Advisor: who may advise").unwrap();
    assert!(who.old.contains("other_company") && who.new.contains("any_other_model"));
    let kw = find("Swarm: custom trigger words").unwrap();
    assert_eq!((kw.old.as_str(), kw.new.as_str()), ("none", "fan out"));
    let slides = find("Task slides: lowest level").unwrap();
    assert_eq!(
        (slides.old.as_str(), slides.new.as_str()),
        ("not set", "light")
    );
    let docs = find("Task docs: lowest level").unwrap();
    assert_eq!(
        (docs.old.as_str(), docs.new.as_str()),
        ("standard", "not set")
    );
    assert!(differences(&before, &before).is_empty());
}

#[test]
fn advisor_view_matches_contract_i_automatic_and_explicit_lists() {
    let mut cfg = default_config();
    let view = advisor_view(&cfg);
    assert!(view.enabled);
    assert!(view.automatic);
    assert_eq!(view.who, AdvisorWho::OtherCompany);
    assert!(view.normal.iter().any(|e| e.model == "opus"));
    assert!(view.normal.iter().any(|e| e.model == "astra"));
    assert_eq!(
        view.last_resort
            .iter()
            .map(|e| e.model.as_str())
            .collect::<Vec<_>>(),
        ["fable"]
    );

    cfg.advisor.automatic = false;
    cfg.advisor.who = AdvisorWho::AnyOtherModel;
    cfg.advisor.normal = vec![ModelEntry {
        prioritize: false,
        model: "sonnet".into(),
        effort: "high".into(),
    }];
    cfg.advisor.last_resort.clear();
    let view = advisor_view(&cfg);
    assert!(!view.automatic);
    assert_eq!(view.who, AdvisorWho::AnyOtherModel);
    assert_eq!(view.normal.len(), 1);
    assert_eq!(view.normal[0].model, "sonnet");
    assert!(view.last_resort.is_empty());
}

#[test]
fn a_written_other_company_rule_reads_as_strict() {
    let yaml = format!("{DEFAULT_YAML}\nadvisor: {{who: other_company}}\n");
    let written = Config::from_yaml(&yaml, "written").unwrap();
    for (cfg, explicit) in [(default_config(), false), (written, true)] {
        // The app reads the field by this name.
        let view = serde_json::to_value(advisor_view(&cfg)).unwrap();
        assert_eq!(view["who"], "other_company");
        assert_eq!(view["who_explicit"], explicit);
        let said = value_of(&describe(&cfg), "Advisor: who may advise");
        assert_eq!(said.starts_with("only"), explicit, "{said}");
    }
}

#[test]
fn every_change_is_listed_once_and_its_example_decodes() {
    let schema = serde_json::to_value(schemars::schema_for!(ConfigEdit)).unwrap();
    let mut ops: BTreeSet<String> = BTreeSet::new();
    for variant in schema["oneOf"]
        .as_array()
        .expect("one schema per operation")
    {
        ops.insert(
            variant["properties"]["op"]["const"]
                .as_str()
                .expect("a named operation")
                .to_string(),
        );
    }
    let listed: Vec<&str> = CHANGES.iter().map(|c| c.op).collect();
    let unique: BTreeSet<&str> = listed.iter().copied().collect();
    assert_eq!(unique.len(), listed.len(), "an operation is listed twice");
    assert_eq!(
        unique,
        ops.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        "CHANGES and ConfigEdit must name the same operations"
    );
    for change in CHANGES {
        let edit: ConfigEdit =
            serde_json::from_str(change.example).unwrap_or_else(|e| panic!("{}: {e}", change.op));
        let again = serde_json::to_value(change.example.parse::<serde_json::Value>().unwrap());
        assert_eq!(again.unwrap()["op"], change.op, "{edit:?}");
    }
}

#[test]
fn valid_values_separate_task_models_from_on_request_models() {
    let values = valid_values(&default_config());
    assert!(values.models.contains(&"opus".to_string()));
    assert!(!values.models.contains(&"fable".to_string()));
    assert!(values.on_request_models.contains(&"fable".to_string()));
    assert_eq!(values.levels, ["light", "standard", "frontier"]);
    assert_eq!(
        values.difficulties,
        ["default", "low", "medium", "ultrahard"]
    );
    assert!(values.efforts.contains(&"auto".to_string()));
    assert_eq!(values.model_uses, ["tasks", "on_request"]);
    assert_eq!(values.advisor_who, ["other_company", "any_other_model"]);
    assert!(values.tasks.contains(&"docs".to_string()));
    assert!(values.built_in_keywords.contains(&"swarm".to_string()));
}

#[test]
fn what_cannot_be_done_names_the_app_and_the_file() {
    let said = not_possible_here("/home/me/.config/swarmyard/config.yaml");
    assert!(
        said.contains("paid usage") && said.contains("on-request") && said.contains("config.yaml")
    );
}
