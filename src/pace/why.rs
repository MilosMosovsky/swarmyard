//! Why a run went to its provider, as closed enums, numbers and times. Never a
//! sentence: what a user, a model or a provider said stays out. A word that a
//! later version wrote reads as `Unknown`, and the rest of the reason stays.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// The reason that an [`Assignment`](crate::pace::Assignment) carries to the record.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Why {
    /// Which models were candidates at all.
    pub scope: Scope,
    /// What decided between them.
    pub cause: Cause,
    /// The mode that was on, if it was not the user's own settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// The chosen model's use, where it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace: Option<Pace>,
    /// Each provider once, in the order in which they were ruled out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed_over: Vec<PassedOver>,
}

impl Why {
    /// Notes why a provider did not get the run. Its first reason stays.
    pub fn pass_over(&mut self, provider: &str, reason: Reason) {
        if !self.passed_over.iter().any(|p| p.provider == provider) {
            self.passed_over.push(PassedOver {
                provider: provider.to_string(),
                reason,
            });
        }
    }
}

/// Which models a choice was made from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// All that the settings allow for this work.
    #[default]
    Any,
    /// The lightest level was asked for.
    Cheapest,
    /// This provider was asked for.
    Provider,
    /// This model was asked for.
    Model,
    /// Advice: any company but that of the model that asks.
    OtherCompany,
    /// Advice: any model but the one that asks.
    OtherModel,
    /// Advice: the company of the model that asks, because no other one could answer.
    SameCompany,
    #[serde(other)]
    Unknown,
}

/// What decided between the candidates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// Nobody noted it.
    #[default]
    Unrecorded,
    /// The user put this provider first until they switch that off.
    Priority,
    /// The settings name no model before this one for this work, and those level
    /// with it, if any, could not take it.
    FirstChoice,
    /// No other candidate could run.
    OnlyOption,
    /// Those that the settings put before it could not take the work.
    NextChoice,
    /// It has the most unused quota for the time until its reset.
    MostUnused,
    /// Several have about as much unused quota, and it was this one's turn.
    Rotation,
    /// The chooser model picked it from equal candidates.
    Chooser,
    /// All are ahead of pace, and this one has the most unused quota for the time
    /// until its reset.
    AllAheadOfPace,
    /// No usage could be read, so the first in the list was taken.
    UsageUnknown,
    #[serde(other)]
    Unknown,
}

/// A mode that can be on over the user's own settings; see [`crate::modes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Occasional,
    Power,
    Ultra,
    Burn,
    #[serde(other)]
    Unknown,
}

impl Mode {
    /// `id` as in [`crate::modes::all`].
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "occasional" => Some(Self::Occasional),
            "power" => Some(Self::Power),
            "ultra" => Some(Self::Ultra),
            crate::modes::BURN => Some(Self::Burn),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pace {
    /// How fast the rest must be used until the reset; 1 is steady.
    speed: f64,
    /// Percentage points ahead of the pace line; negative is under it.
    ahead: f64,
}

impl Pace {
    /// `None` unless both are numbers that JSON can hold.
    pub fn new(speed: f64, ahead: f64) -> Option<Self> {
        (speed.is_finite() && ahead.is_finite()).then_some(Self { speed, ahead })
    }

    pub fn speed(self) -> f64 {
        self.speed
    }

    pub fn ahead(self) -> f64 {
        self.ahead
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PassedOver {
    /// Its name in the settings.
    pub provider: String,
    pub reason: Reason,
}

/// Why a provider did not get a run. Shares and points are percent of a quota.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Reason {
    // By the settings and by what it can do.
    NotInSettings,
    NotInstalled,
    SwitchedOff,
    CannotEdit,
    /// Swarmyard starts no workers of it.
    NoWorkers,
    NoModelForStep,

    // By its state.
    /// Not set up, signed out or, for a local model, its server is off.
    Unavailable,
    /// Nobody could confirm that it is signed in.
    SignInUnconfirmed,
    /// Its usage, or one of its windows, could not be read.
    UsageUnread,
    AtLimit {
        until: Option<Timestamp>,
    },
    OnlyReserveLeft {
        until: Option<Timestamp>,
    },
    /// Its 5-hour window is left to the user from `limit` percent on.
    FiveHourWindow {
        limit: f64,
        until: Option<Timestamp>,
    },
    AheadOfPace {
        points: f64,
    },

    // By what the swarm may use of a week.
    SwarmShareUsed {
        share: f64,
    },
    /// This step alone would need more than the share.
    StepAboveShare {
        share: f64,
    },
    /// Its use rose by more than the swarm accounts for.
    UseRoseTooMuch {
        points: f64,
        share: f64,
    },

    // By comparison with the one that got it.
    /// It stands behind in the settings, and a better one was free.
    LowerChoice,
    /// It was free, but the user put another one first.
    NotPrioritized,
    /// It has less unused quota for the time until its reset.
    LessUnused {
        speed: f64,
    },
    NotItsTurn,
    /// The chooser model picked another one.
    ChooserPickedOther,

    // By what happened in the swarm.
    /// It found what this step checks.
    FoundIt,
    /// It failed the try before.
    FailedBefore,
    /// It had the try before, which was cut off or whose end is not known.
    UsedLastTime,
    DidNotStart,

    // For advice.
    /// Of the same company as the model that asks.
    AskersCompany,
    /// It has only the model that asks.
    AskersModel,
    /// The settings leave it out as an advisor.
    NoAdvisor,
    /// It cannot answer without tools here.
    CannotAdvise,

    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_has_its_word() {
        for mode in crate::modes::all() {
            let word = serde_json::to_value(Mode::from_id(&mode.id)).unwrap();
            assert_eq!(word, mode.id.as_str());
        }
    }

    #[test]
    fn a_reason_reads_back_as_it_was_and_each_provider_is_named_once() {
        let mut why = Why {
            scope: Scope::Provider,
            cause: Cause::Rotation,
            mode: Some(Mode::Burn),
            pace: Pace::new(1.25, -3.5),
            ..Why::default()
        };
        let until = Some(Timestamp::from_second(1_800_000_000).unwrap());
        why.pass_over("claude", Reason::FoundIt);
        why.pass_over("claude", Reason::AtLimit { until });
        why.pass_over("codex", Reason::FiveHourWindow { limit: 70.0, until });
        assert_eq!(why.passed_over.len(), 2);
        assert_eq!(why.passed_over[0].reason, Reason::FoundIt);
        let json = serde_json::to_string(&why).unwrap();
        assert_eq!(serde_json::from_str::<Why>(&json).unwrap(), why);
        let bare = serde_json::to_string(&Why::default()).unwrap();
        assert_eq!(bare, r#"{"scope":"any","cause":"unrecorded"}"#);
        assert_eq!(Pace::new(f64::INFINITY, 0.0), None);
    }

    #[test]
    fn a_word_of_a_later_version_costs_only_itself() {
        let later = r#"{"scope":"new","cause":"new","mode":"new","extra":1,"passed_over":[
            {"provider":"claude","reason":{"is":"new","points":3}},
            {"provider":"codex","reason":{"is":"cannot_edit"}}]}"#;
        let why: Why = serde_json::from_str(later).unwrap();
        assert_eq!((why.scope, why.cause), (Scope::Unknown, Cause::Unknown));
        assert_eq!(why.mode, Some(Mode::Unknown));
        assert_eq!(why.passed_over[0].reason, Reason::Unknown);
        assert_eq!(why.passed_over[1].reason, Reason::CannotEdit);
    }
}
