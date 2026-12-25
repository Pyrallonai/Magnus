//! A person's rolling background execution capacity limits (Revision 2 §3.1):
//! - Rolling aggregate windows (`rolling_hour_starts = 10`, `rolling_day_starts = 50`)
//! - Protected owed reserve floors (`owed_hour_reserve = 4`, `owed_day_reserve = 20`) —
//!   floors, never ceilings: owed work can consume any remaining background start.
//! - Per-class caps for ambient (`5/hr`, `24/day`) and initiative (`1/hr`, `6/day`),
//!   each required to satisfy its own cap, aggregate windows, and remaining protected
//!   owed reserve.
//! - Wakes are replayed from the event log (`Ev::ReviewWoken`), surviving restarts.

use crate::config::ProactiveCapacity;
use crate::state::State;
use chrono::{DateTime, Duration, Utc};

/// Default reviews a person may have woken in any hour.
pub const MAX_WAKES_PER_HOUR: usize = 10;
/// Default reviews a person may have woken in any day.
pub const MAX_WAKES_PER_DAY: usize = 50;
/// The hour they count in.
pub const HOUR_SECS: i64 = 3_600;
/// The day they count in, and how long the log's wakes are kept for it.
pub const DAY_SECS: i64 = 86_400;

/// Operational class of a background wake for capacity accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeClass {
    /// Registered reply/due wait, ended task follow-up, or explicit owed work.
    Owed,
    /// Unmatched ambient arrival from a connected source.
    Ambient,
    /// Independent discovery / cadence initiative window.
    Initiative,
}

/// Derive the operational [`WakeClass`] of a persisted `Ev::ReviewWoken` reason.
pub fn classify_reason(reason: &str) -> WakeClass {
    if reason.contains(" new in ") {
        WakeClass::Ambient
    } else if reason.starts_with("open ") || reason.starts_with("task ") || reason.starts_with("approval ") || reason.starts_with("schedule ") || reason.starts_with("commitment ")
    {
        WakeClass::Owed
    } else {
        WakeClass::Initiative
    }
}

/// Whether a background wake of `class` for `person` at `now` is refused under
/// `cap`. Owed reserves are protected floors (never ceilings); ambient and
/// initiative must satisfy their own caps, aggregate limits, and preserve the
/// unspent owed reserve.
pub fn refused_for_class(s: &State, person: &str, class: WakeClass, cap: &ProactiveCapacity, now: DateTime<Utc>) -> Option<String> {
    let counts = |secs: i64| {
        let cutoff = now - Duration::seconds(secs);
        let mut owed = s.open_work.turn_starts(person).filter(|t| **t > cutoff).count();
        let mut ambient = 0usize;
        let mut initiative = 0usize;
        for (at, cls) in s.inbox.classified_wakes_of(person) {
            if *at > cutoff {
                match cls {
                    WakeClass::Owed => owed += 1,
                    WakeClass::Ambient => ambient += 1,
                    WakeClass::Initiative => initiative += 1,
                }
            }
        }
        (owed + ambient + initiative, owed, ambient, initiative)
    };
    let (day_total, day_owed, day_ambient, day_init) = counts(DAY_SECS);
    let (hour_total, hour_owed, hour_ambient, hour_init) = counts(HOUR_SECS);

    if day_total >= cap.rolling_day_starts {
        return Some(format!("{} reviews woke in the last day, the most a day allows", cap.rolling_day_starts));
    }
    if hour_total >= cap.rolling_hour_starts {
        return Some(format!("{} reviews woke in the last hour, the most an hour allows", cap.rolling_hour_starts));
    }
    match class {
        WakeClass::Owed => None,
        WakeClass::Ambient => {
            if day_ambient >= cap.ambient_day_max {
                return Some(format!("{} ambient reviews woke in the last day, the most a day allows", cap.ambient_day_max));
            }
            if hour_ambient >= cap.ambient_hour_max {
                return Some(format!("{} ambient reviews woke in the last hour, the most an hour allows", cap.ambient_hour_max));
            }
            let day_owed_left = cap.owed_day_reserve.saturating_sub(day_owed);
            if cap.rolling_day_starts.saturating_sub(day_total + 1) < day_owed_left {
                return Some("remaining daily background capacity is reserved for owed work".into());
            }
            let hour_owed_left = cap.owed_hour_reserve.saturating_sub(hour_owed);
            if cap.rolling_hour_starts.saturating_sub(hour_total + 1) < hour_owed_left {
                return Some("remaining hourly background capacity is reserved for owed work".into());
            }
            None
        }
        WakeClass::Initiative => {
            if day_init >= cap.initiative_day_max {
                return Some(format!("{} initiative windows ran in the last day, the most a day allows", cap.initiative_day_max));
            }
            if hour_init >= cap.initiative_hour_max {
                return Some(format!("{} initiative windows ran in the last hour, the most an hour allows", cap.initiative_hour_max));
            }
            let day_owed_left = cap.owed_day_reserve.saturating_sub(day_owed);
            if cap.rolling_day_starts.saturating_sub(day_total + 1) < day_owed_left {
                return Some("remaining daily background capacity is reserved for owed work".into());
            }
            let hour_owed_left = cap.owed_hour_reserve.saturating_sub(hour_owed);
            if cap.rolling_hour_starts.saturating_sub(hour_total + 1) < hour_owed_left {
                return Some("remaining hourly background capacity is reserved for owed work".into());
            }
            None
        }
    }
}

/// Backward-compatible aggregate capacity check (treats caller as `Owed` against
/// default transitional limits).
pub fn refused(s: &State, person: &str, now: DateTime<Utc>) -> Option<String> {
    refused_for_class(s, person, WakeClass::Owed, &ProactiveCapacity::default(), now)
}

/// Default ambient arrival gathering interval in minutes (0 disables gathering).
pub const ARRIVAL_GATHER_MINUTES: u32 = 10;

/// Whether ambient arrivals for `person` are still gathering at `now`:
/// `minutes == 0` disables gathering; otherwise checks both the first-pending
/// ambient anchor (`s.attention`) and the latest ambient review timestamp so
/// sustained arrivals never reset the gathering deadline.
pub fn gathering(s: &State, person: &str, now: DateTime<Utc>, minutes: u32) -> bool {
    if minutes == 0 {
        return false;
    }
    if s.attention.first_pending_ambient_at(person).is_some() {
        return s.attention.ambient_gathering(person, now, minutes);
    }
    s.inbox.arrival_review_of(person).is_some_and(|at| now < at + Duration::minutes(i64::from(minutes)))
}

#[cfg(test)]
#[path = "wake_budget_tests.rs"]
mod tests;
