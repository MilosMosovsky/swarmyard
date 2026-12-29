//! Token counts of one worker, by the model that used them.

use serde::Serialize;
use std::collections::BTreeMap;
use std::ops::AddAssign;

/// No token is in two of these counts, so their sum is what a model used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    /// Without cached input.
    pub input: u64,
    pub cache_read: u64,
    /// Cache writes kept for less than one hour.
    pub cache_write: u64,
    /// Cache writes kept for one hour or more.
    pub cache_write_long: u64,
    /// With reasoning.
    pub output: u64,
}

impl Counts {
    /// All tokens together, of every kind.
    pub fn total(&self) -> u64 {
        [
            self.input,
            self.cache_read,
            self.cache_write,
            self.cache_write_long,
            self.output,
        ]
        .into_iter()
        .fold(0, u64::saturating_add)
    }

    fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

impl AddAssign for Counts {
    fn add_assign(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cache_write_long = self.cache_write_long.saturating_add(other.cache_write_long);
        self.output = self.output.saturating_add(other.output);
    }
}

crate::stats::words! {
    /// How much of what a worker used its counts cover.
    #[derive(Default)]
    pub enum Coverage {
        /// Nothing was counted. Never shown as zero.
        #[default]
        Unknown = "unknown",
        /// At least this much.
        Partial = "partial",
        Complete = "complete",
    }
}

/// What a worker used, as far as its CLI said so. The default is unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tokens {
    coverage: Coverage,
    by_model: BTreeMap<String, Counts>,
}

impl Tokens {
    /// Counts of a worker that still runs, or that ended without its totals.
    pub fn partial(by_model: BTreeMap<String, Counts>) -> Self {
        Self::new(Coverage::Partial, by_model)
    }

    /// The totals of the whole run.
    pub fn complete(by_model: BTreeMap<String, Counts>) -> Self {
        Self::new(Coverage::Complete, by_model)
    }

    /// Only zeros mean that the CLI did not count.
    fn new(coverage: Coverage, mut by_model: BTreeMap<String, Counts>) -> Self {
        by_model.retain(|_, counts| !counts.is_zero());
        if by_model.is_empty() {
            return Self::default();
        }
        Self { coverage, by_model }
    }

    pub fn coverage(&self) -> Coverage {
        self.coverage
    }

    /// By model ID as the CLI names it. Empty only when the coverage is unknown.
    pub fn by_model(&self) -> &BTreeMap<String, Counts> {
        &self.by_model
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zeros_are_unknown_and_a_zero_model_is_left_out() {
        let used = Counts {
            input: 1,
            ..Counts::default()
        };
        let models = |list: &[(&str, Counts)]| {
            (list.iter().map(|(id, c)| (id.to_string(), *c))).collect::<BTreeMap<_, _>>()
        };
        let none = Tokens::complete(models(&[("a", Counts::default())]));
        assert_eq!(none, Tokens::default());
        assert_eq!(none.coverage(), Coverage::Unknown);
        let some = Tokens::partial(models(&[("a", Counts::default()), ("b", used)]));
        assert_eq!(some.coverage(), Coverage::Partial);
        assert_eq!(some.by_model(), &models(&[("b", used)]));
    }
}
