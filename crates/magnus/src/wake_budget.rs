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
    } else if reason.starts_with("open ")
        || reason.starts_with("attention ")
        || reason.starts_with("task ")
        || reason.starts_with("approval ")
        || reason.starts_with("schedule ")
        || reason.starts_with("commitment ")
    {
        WakeClass::Owed
    } else {
        WakeClass::Initiative
    }
}

/// Rolling 24-hour background token and USD spend accumulated by operational class.
#[derive(Default, Clone, Copy, Debug)]
struct ClassUsage {
    input_tokens: u64,
    output_tokens: u64,
    usd: f64,
}

fn classify_run_id(s: &State, run_id: &str) -> Option<WakeClass> {
    let r = s.runs.get(run_id)?;
    if s.open_work.turn(&r.id).is_some() {
        Some(WakeClass::Owed)
    } else if let Some(reason) = s.inbox.review_reason_of(&r.id) {
        Some(classify_reason(reason))
    } else if s.tasks.get(&r.task).is_some_and(|t| t.review) {
        Some(WakeClass::Initiative)
    } else {
        None
    }
}

/// Sum provider-reported tokens and USD across background wake runs in the
/// rolling `DAY_SECS` window, plus active in-flight `spend_holds` for `person`,
/// excluding interactive chats and explicit schedules (Revision 2 §3.1–§3.2).
fn rolling_background_usage(s: &State, person: &str, now: DateTime<Utc>, held: &[crate::spend::holds::Hold]) -> (ClassUsage, ClassUsage, ClassUsage, f64) {
    let cutoff = now - Duration::seconds(DAY_SECS);
    let mut owed = ClassUsage::default();
    let mut ambient = ClassUsage::default();
    let mut initiative = ClassUsage::default();
    for r in s.runs.values().filter(|r| r.person == person && r.created_at > cutoff) {
        let Some(cls) = classify_run_id(s, &r.id) else { continue };
        let bucket = match cls {
            WakeClass::Owed => &mut owed,
            WakeClass::Ambient => &mut ambient,
            WakeClass::Initiative => &mut initiative,
        };
        bucket.input_tokens = bucket.input_tokens.saturating_add(r.tokens.input);
        bucket.output_tokens = bucket.output_tokens.saturating_add(r.tokens.output);
        bucket.usd += r.spent_usd();
    }
    let mut extra_held_usd = 0.0;
    for h in held {
        if h.usd <= 0.0 {
            continue;
        }
        let for_person = h.person.as_deref() == Some(person) || h.runs.iter().any(|rid| s.runs.get(rid).is_some_and(|r| r.person == person));
        if !for_person {
            continue;
        }
        if let Some(cls) = h.runs.iter().find_map(|rid| classify_run_id(s, rid)) {
            match cls {
                WakeClass::Owed => owed.usd += h.usd,
                WakeClass::Ambient => ambient.usd += h.usd,
                WakeClass::Initiative => initiative.usd += h.usd,
            }
        } else if h.runs.is_empty() {
            extra_held_usd += h.usd;
        }
    }
    let total_usd = owed.usd + ambient.usd + initiative.usd + extra_held_usd;
    (owed, ambient, initiative, total_usd)
}

fn check_class_usage(label: &str, used: ClassUsage, max_in: Option<u64>, max_out: Option<u64>, max_usd: Option<f64>) -> Option<String> {
    if let Some(lim) = max_in {
        if used.input_tokens >= lim {
            return Some(format!("{label} daily input tokens reached {}/{lim}", used.input_tokens));
        }
    }
    if let Some(lim) = max_out {
        if used.output_tokens >= lim {
            return Some(format!("{label} daily output tokens reached {}/{lim}", used.output_tokens));
        }
    }
    if let Some(lim) = max_usd {
        if used.usd >= lim {
            return Some(format!("{label} daily spend reached ${:.2}/${lim:.2}", used.usd));
        }
    }
    None
}

/// Whether a background wake of `class` for `person` at `now` is refused under
/// `cap` (with no active in-flight holds; production callers pass `spend_holds`
/// via [`refused_for_class_with_holds`]).
pub fn refused_for_class(s: &State, person: &str, class: WakeClass, cap: &ProactiveCapacity, now: DateTime<Utc>) -> Option<String> {
    refused_for_class_with_holds(s, person, class, cap, now, &[])
}

/// Whether a background wake of `class` for `person` at `now` is refused under
/// `cap`, accounting for active in-flight `spend_holds` USD reservations.
pub fn refused_for_class_with_holds(s: &State, person: &str, class: WakeClass, cap: &ProactiveCapacity, now: DateTime<Utc>, held: &[crate::spend::holds::Hold]) -> Option<String> {
    // Protect foreground interactive work and pending owed deliveries from background saturation.
    if class != WakeClass::Owed {
        let foreground_active = s.runs.values().any(|r| {
            r.person == person
                && r.status == crate::state::Status::Running
                && s.open_work.turn(&r.id).is_none()
                && s.inbox.review_reason_of(&r.id).is_none()
                && s.tasks.get(&r.task).is_some_and(|t| !t.review && !t.poll)
        });
        if foreground_active {
            return Some("deferring non-owed background work while a foreground run is active".into());
        }
        let owed_waiting = s.attention.pending_for_owner(person).into_iter().any(|i| !i.is_ambient() && i.eligible_at <= now);
        if owed_waiting {
            return Some("reserving next free background slot for eligible owed work".into());
        }
    }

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

    let (owed_usage, ambient_usage, initiative_usage, total_usd) = rolling_background_usage(s, person, now, held);
    if let Some(lim) = cap.total_day_max_usd {
        if total_usd >= lim {
            return Some(format!("total background daily spend reached ${total_usd:.2}/${lim:.2}"));
        }
    }

    match class {
        WakeClass::Owed => check_class_usage("owed", owed_usage, cap.owed_day_max_input_tokens, cap.owed_day_max_output_tokens, cap.owed_day_max_usd),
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
            check_class_usage("ambient", ambient_usage, cap.ambient_day_max_input_tokens, cap.ambient_day_max_output_tokens, cap.ambient_day_max_usd)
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
            check_class_usage("initiative", initiative_usage, cap.initiative_day_max_input_tokens, cap.initiative_day_max_output_tokens, cap.initiative_day_max_usd)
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
