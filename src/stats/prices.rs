//! What the providers charge for tokens, from `config/prices.json`: US dollars per
//! million tokens at the base rate, as read from their pages on one day.
//!
//! Only the comparison uses them, and only against each other. No price leaves this
//! module in anything the app receives, so none of its types can be serialized.

use crate::config::split_agy_effort_suffix;
use crate::runner::tokens::Counts;
use jiff::civil::Date;
use serde::{Deserialize, Deserializer, de::Error};
use std::sync::LazyLock;

/// The model that Stats compares with until the user picks another.
const FIRST_COMPARISON: &str = "opus";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    /// The day on which all of them were read.
    pub read_on: Date,
    models: Vec<Model>,
}

/// A model with a known price.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// What the user's pick is saved as. It stays when a new version of the model comes.
    pub id: String,
    /// What people call it.
    pub name: String,
    /// Every ID that a CLI reports for it. No other ID gets its price.
    cli_model_ids: Vec<String>,
    input: Rate,
    cache_read: Rate,
    /// Without one, a write counts as ordinary input.
    cache_write: Option<Rate>,
    cache_write_long: Option<Rate>,
    output: Rate,
}

/// Thousandths of a dollar per million tokens. Every listed price is a whole number
/// of them, so sums and differences are exact.
#[derive(Debug, Clone, Copy)]
struct Rate(u32);

impl<'de> Deserialize<'de> for Rate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dollars = f64::deserialize(deserializer)?;
        let thousandths = (dollars * 1000.0).round();
        let exact = (dollars * 1000.0 - thousandths).abs() < 1e-6;
        if !exact || !(1.0..=1e9).contains(&thousandths) {
            return Err(D::Error::custom(format!("{dollars} is not a usable price")));
        }
        Ok(Self(thousandths as u32))
    }
}

impl Model {
    /// What `counts` are worth at its prices, in units of a [`Rate`].
    pub(super) fn worth(&self, counts: &Counts) -> i128 {
        [
            (counts.input, self.input),
            (counts.cache_read, self.cache_read),
            (counts.cache_write, self.cache_write.unwrap_or(self.input)),
            (
                counts.cache_write_long,
                self.cache_write_long.unwrap_or(self.input),
            ),
            (counts.output, self.output),
        ]
        .into_iter()
        .map(|(tokens, rate)| i128::from(tokens) * i128::from(rate.0))
        .sum()
    }

    /// How many of its input tokens are worth `worth`.
    pub(super) fn input_tokens(&self, worth: i128) -> i64 {
        let rate = i128::from(self.input.0);
        i64::try_from((worth + rate / 2) / rate).unwrap_or(i64::MAX)
    }
}

impl Prices {
    /// In the order in which the user picks from them.
    pub fn models(&self) -> &[Model] {
        &self.models
    }

    /// The model behind an ID that a CLI reported. A dated or newer ID that is not
    /// listed has no price, however similar it is.
    pub fn of_cli_model(&self, cli_model_id: &str) -> Option<&Model> {
        let id = without_effort(cli_model_id);
        self.models
            .iter()
            .find(|m| m.cli_model_ids.iter().any(|known| known == id))
    }

    /// The model to compare with: the user's pick, or Opus without one that is known.
    pub fn comparison(&self, picked: Option<&str>) -> &Model {
        let find = |id: &str| self.models.iter().find(|m| m.id == id);
        picked
            .and_then(find)
            .or_else(|| find(FIRST_COMPARISON))
            .expect("the first comparison model has a price")
    }
}

/// An `agy` model ID ends with its effort, which changes neither model nor price.
pub(super) fn without_effort(cli_model_id: &str) -> &str {
    split_agy_effort_suffix(cli_model_id).map_or(cli_model_id, |(base, _)| base)
}

pub fn all() -> &'static Prices {
    static PRICES: LazyLock<Prices> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../../config/prices.json")).expect("valid prices")
    });
    &PRICES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DEFAULT_YAML};
    use std::collections::BTreeSet;

    #[test]
    fn every_default_model_has_a_price_under_its_own_name() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        for (id, model) in &cfg.models {
            let found = all().of_cli_model(&model.cli_model_id);
            let found = found.unwrap_or_else(|| panic!("config/prices.json lacks {id}"));
            assert_eq!((&found.id, &found.name), (id, &model.name));
        }
        assert_eq!(all().of_cli_model("grok-4.7").unwrap().name, "Grok 4.7");
    }

    #[test]
    fn no_id_belongs_to_two_models() {
        let ids = || all().models.iter().flat_map(|m| &m.cli_model_ids);
        assert_eq!(ids().collect::<BTreeSet<_>>().len(), ids().count());
    }

    #[test]
    fn only_a_listed_id_has_a_price() {
        let found = |id: &str| all().of_cli_model(id).map(|m| m.id.as_str());
        assert_eq!(found("claude-opus-5-6"), Some("opus"));
        assert_eq!(found("claude-opus-5-6[1m]"), Some("opus"));
        assert_eq!(found("gemini-helium-medium"), Some("helium"));
        assert_eq!(found("gemini-4-neon-xhigh"), Some("neon"));
        for other in [
            "claude-opus-5-6-20261201",
            "claude-opus-5-5",
            "gpt-6.2-sol-high",
            "gemini-helium-lite",
            "",
        ] {
            assert_eq!(found(other), None, "{other}");
        }
    }

    #[test]
    fn an_unknown_pick_falls_back_to_opus() {
        for picked in [None, Some("retired"), Some("")] {
            assert_eq!(all().comparison(picked).id, "opus");
        }
        assert_eq!(all().comparison(Some("sol")).id, "sol");
    }

    /// The totals that Claude Code gave for a captured run, and its own cost of it.
    #[test]
    fn a_captured_run_costs_what_claude_reported() {
        let output = include_str!("../../tests/fixtures/runner/usage/claude-finished.jsonl");
        let result: serde_json::Value =
            serde_json::from_str(output.lines().last().unwrap()).unwrap();
        let (id, used) = (result["modelUsage"].as_object().unwrap().iter())
            .next()
            .unwrap();
        let count = |key: &str| used[key].as_u64().unwrap();
        let counts = Counts {
            input: count("inputTokens"),
            cache_read: count("cacheReadInputTokens"),
            cache_write: count("cacheCreationEphemeral5mInputTokens"),
            cache_write_long: count("cacheCreationEphemeral1hInputTokens"),
            output: count("outputTokens"),
        };
        let worth = all().of_cli_model(id).unwrap().worth(&counts);
        let dollars = worth as f64 / 1000.0 / 1e6;
        let reported = result["total_cost_usd"].as_f64().unwrap();
        assert!((dollars - reported).abs() < 1e-12, "{dollars} {reported}");
    }

    #[test]
    fn a_cache_write_without_a_price_counts_as_input() {
        let neon = all().of_cli_model("gemini-4-neon").unwrap();
        let input = Counts {
            input: 300,
            ..Counts::default()
        };
        let writes = Counts {
            cache_write: 100,
            cache_write_long: 200,
            ..Counts::default()
        };
        assert_eq!(neon.worth(&writes), neon.worth(&input));
    }
}
