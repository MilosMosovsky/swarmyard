//! What the runs of a period would have used on one model of the user's choice.
//!
//! The unit is input tokens of that model, so what one run adds never depends on
//! the others. It is an estimate at base prices: totals of a run do not show which
//! of its requests passed the prompt length from which some models cost more.

use super::Outcome;
use super::prices::{Model, Prices};
use crate::runner::tokens::{Counts, Coverage};
use serde::Serialize;
use std::collections::BTreeSet;

/// What one run used, as far as it is known.
#[derive(Debug, Clone, Copy)]
pub struct Used<'a> {
    /// `None` while it works, and when nobody saw how it ended.
    pub outcome: Option<Outcome>,
    pub coverage: Coverage,
    /// Each model once.
    pub models: &'a [ModelUse<'a>],
}

#[derive(Debug, Clone, Copy)]
pub struct ModelUse<'a> {
    /// As the CLI reported it.
    pub cli_model_id: &'a str,
    /// It runs on this computer, so nobody charges for it.
    pub local: bool,
    pub counts: Counts,
}

/// Tokens of the comparison model. One run can save with one of its models and
/// use extra with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Estimate {
    pub saved: i64,
    pub extra: i64,
    /// `saved` minus `extra`.
    pub net: i64,
    /// How many runs it covers.
    pub runs: usize,
}

/// The runs that the estimate does not cover.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    pub runs: usize,
    /// Those of their tokens that are known, of all kinds together.
    pub tokens: u64,
    /// Models that have no known price, in runs that could be compared otherwise.
    pub unknown_models: BTreeSet<String>,
}

/// Compares each run that was accepted, whose counts are complete and whose every
/// model has a price. Any other run is left out as a whole. The estimate is `None`
/// when no run can be compared, which is not the same as no difference.
pub fn compare<'a>(
    runs: impl IntoIterator<Item = Used<'a>>,
    with: &Model,
    prices: &Prices,
) -> (Option<Estimate>, LeftOut) {
    let (mut saved, mut extra, mut compared) = (0_i128, 0_i128, 0);
    let mut left_out = LeftOut::default();
    for run in runs {
        let price = |m: &ModelUse<'a>| {
            (!m.local)
                .then(|| prices.of_cli_model(m.cli_model_id))
                .flatten()
        };
        let finished = run.outcome == Some(Outcome::Done) && run.coverage == Coverage::Complete;
        if finished && run.models.iter().all(|m| price(m).is_some()) {
            compared += 1;
            for used in run.models {
                let Some(ran) = price(used) else { continue };
                let difference = with.worth(&used.counts) - ran.worth(&used.counts);
                saved += difference.max(0);
                extra += (-difference).max(0);
            }
            continue;
        }
        left_out.runs += 1;
        for used in run.models {
            left_out.tokens = left_out.tokens.saturating_add(used.counts.total());
            if finished && price(used).is_none() {
                let id = super::prices::without_effort(used.cli_model_id);
                left_out.unknown_models.insert(id.to_string());
            }
        }
    }
    let (saved, extra) = (with.input_tokens(saved), with.input_tokens(extra));
    let estimate = (compared > 0).then_some(Estimate {
        saved,
        extra,
        net: saved - extra,
        runs: compared,
    });
    (estimate, left_out)
}

#[cfg(test)]
mod tests {
    use super::super::prices;
    use super::*;

    fn counts(input: u64, cache_read: u64, output: u64) -> Counts {
        Counts {
            input,
            cache_read,
            output,
            ..Counts::default()
        }
    }

    fn uses<'a>(models: &[(&'a str, Counts)]) -> Vec<ModelUse<'a>> {
        let model = |&(cli_model_id, counts)| ModelUse {
            cli_model_id,
            local: false,
            counts,
        };
        models.iter().map(model).collect()
    }

    fn done<'a>(models: &'a [ModelUse<'a>]) -> Used<'a> {
        Used {
            outcome: Some(Outcome::Done),
            coverage: Coverage::Complete,
            models,
        }
    }

    fn against_opus(runs: &[Used<'_>]) -> (Option<Estimate>, LeftOut) {
        let prices = prices::all();
        compare(runs.iter().copied(), prices.comparison(None), prices)
    }

    fn estimate(saved: i64, extra: i64, runs: usize) -> Option<Estimate> {
        Some(Estimate {
            saved,
            extra,
            net: saved - extra,
            runs,
        })
    }

    #[test]
    fn sol_saves_what_astra_uses_twice_and_more_opus_changes_nothing() {
        let used = counts(100_000, 900_000, 20_000);
        let [sol, opus, astra] =
            ["gpt-6.2-sol", "claude-opus-5-6", "gpt-6.3-astra"].map(|id| uses(&[(id, used)]));
        let mut runs = vec![done(&sol), done(&opus), done(&astra)];
        let (found, left_out) = against_opus(&runs);
        assert_eq!(found, estimate(122_500, 245_000, 3));
        assert_eq!(found.unwrap().net, -122_500);
        assert_eq!(left_out, LeftOut::default());

        let more = uses(&[("claude-opus-5-6", counts(7, 1_234_567, 89))]);
        runs.extend([done(&more); 5]);
        assert_eq!(against_opus(&runs).0, estimate(122_500, 245_000, 8));
    }

    #[test]
    fn the_net_has_the_sign_of_the_real_difference() {
        let haiku = uses(&[("claude-haiku-5-5", counts(1_000, 5_000_000, 1_000))]);
        let astra = uses(&[("gpt-6.3-astra", counts(1_000, 0, 60_000))]);
        // In dollars: Opus 1.024 instead of 0.0506, and 1.204 instead of 2.408.
        let (found, _) = against_opus(&[done(&haiku), done(&astra)]);
        assert_eq!(found, estimate(243_350, 301_000, 2));
        // A little less output, and the saving is the larger one.
        let astra = uses(&[("gpt-6.3-astra", counts(1_000, 0, 40_000))]);
        let (found, _) = against_opus(&[done(&haiku), done(&astra)]);
        assert_eq!(found, estimate(243_350, 201_000, 2));
    }

    #[test]
    fn one_unpriced_model_leaves_out_the_whole_run_once() {
        let mixed = uses(&[
            ("claude-haiku-5-5", counts(10, 20, 30)),
            ("claude-opus-5-6-20261201", counts(1, 2, 3)),
        ]);
        let (found, left_out) = against_opus(&[done(&mixed)]);
        assert_eq!(found, None);
        assert_eq!((left_out.runs, left_out.tokens), (1, 66));
        assert_eq!(
            left_out.unknown_models,
            BTreeSet::from(["claude-opus-5-6-20261201".to_string()])
        );
    }

    #[test]
    fn only_the_comparison_model_makes_no_difference_and_no_run_no_result() {
        let opus = uses(&[("claude-opus-5-6", counts(10, 20, 30))]);
        assert_eq!(against_opus(&[done(&opus)]).0, estimate(0, 0, 1));
        assert_eq!(against_opus(&[]), (None, LeftOut::default()));
    }

    #[test]
    fn a_run_that_was_not_accepted_or_not_counted_is_left_out() {
        let sol = uses(&[("gpt-6.2-sol", counts(10, 20, 30))]);
        let full = done(&sol);
        let rejected = Used {
            outcome: Some(Outcome::Failed),
            ..full
        };
        let working = Used {
            outcome: None,
            ..full
        };
        let partial = Used {
            coverage: Coverage::Partial,
            ..full
        };
        let uncounted = Used {
            coverage: Coverage::Unknown,
            models: &[],
            ..full
        };
        let (found, left_out) = against_opus(&[rejected, working, partial, uncounted]);
        assert_eq!(found, None);
        // Their price is known, so no model is to blame.
        let all = LeftOut {
            runs: 4,
            tokens: 180,
            unknown_models: BTreeSet::new(),
        };
        assert_eq!(left_out, all);
    }

    #[test]
    fn a_local_model_has_no_price_whatever_it_is_called() {
        let mut local = uses(&[("opus", counts(10, 20, 30))]);
        local[0].local = true;
        let (found, left_out) = against_opus(&[done(&local)]);
        assert_eq!(found, None);
        assert_eq!(
            left_out.unknown_models,
            BTreeSet::from(["opus".to_string()])
        );
    }
}
