//! What ran, why it went to its provider and what it used.

pub mod compare;
pub mod prices;
pub mod record;
pub mod report;
pub mod so_far;

/// An enum that the database holds as one word each. A word of a later version
/// reads as `None`.
macro_rules! words {
    ($(#[$meta:meta])* pub enum $name:ident {
        $($(#[$doc:meta])* $variant:ident = $word:literal,)+
    }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
        pub enum $name {
            $($(#[$doc])* #[serde(rename = $word)] $variant,)+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $word,)+
                }
            }

            pub fn from_word(word: &str) -> Option<Self> {
                match word {
                    $($word => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}
pub(crate) use words;

/// The time in SQL that puts a row of `attempts` into a period, also for how long
/// it is kept: neither column changes once it is set. It has an index.
pub(crate) const PERIOD_TIME: &str = "COALESCE(started_at, chosen_at)";

words! {
    /// How an attempt was started.
    pub enum Source {
        /// Planned, and nothing has started it. Not a run.
        Plan = "plan",
        Swarm = "swarm",
        /// `swarmyard exec`.
        Exec = "exec",
        /// A subagent of the CLI that asked for the plan.
        Native = "native",
        Advice = "advice",
    }
}

words! {
    /// How an attempt ended.
    pub enum Outcome {
        /// The worker did not start, and that cost no try. Not a run.
        Refused = "refused",
        /// Answer and changes were accepted.
        Done = "done",
        /// An error, a wrong form or a conflict. Without a start, it failed before that.
        Failed = "failed",
        TimedOut = "timed_out",
        Stopped = "stopped",
        /// Whoever watched it died.
        Interrupted = "interrupted",
    }
}
