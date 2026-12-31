//! Heartbeat checks that behave like those of healthchecks.io. No input or output here.

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use crate::config::Check;

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Never reported: no alert.
    #[default]
    New,
    Up,
    Down,
    Paused,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckState {
    pub status: Status,
    pub last_success: Option<f64>,
    pub started: Option<f64>,
    /// When the next success is expected.
    pub due: Option<f64>,
    pub n_pings: u64,
    pub last_ping: Option<f64>,
    /// The newest signals, oldest first.
    pub log: Vec<Ping>,
}

pub const LOG_LENGTH: usize = 10;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ping {
    pub at: f64,
    pub signal: Signal,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    Success,
    Start,
    Fail,
    Log,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Down,
    Up,
}

pub fn next_due(check: &Check, after: f64) -> Option<f64> {
    if let Some(period) = check.period {
        return Some(after + period.0 as f64);
    }
    let (cron, zone) = check.schedule()?;
    let start = DateTime::from_timestamp(after as i64, 0)?.with_timezone(&zone);
    // None for a date that never comes, for example 30 February.
    cron.find_next_occurrence(&start, false).ok().map(|next| next.timestamp() as f64)
}

pub fn ping(check: &Check, state: &mut CheckState, signal: Signal, now: f64) -> Option<Event> {
    state.n_pings += 1;
    state.last_ping = Some(now);
    state.log.push(Ping { at: now, signal });
    let excess = state.log.len().saturating_sub(LOG_LENGTH);
    state.log.drain(..excess);
    if signal == Signal::Log {
        return None;
    }
    if state.status == Status::Paused {
        state.status = Status::New; // a signal ends a pause
    }
    let was = state.status;
    match signal {
        Signal::Start => {
            // Without a schedule yet, the first unfinished start counts: a job that dies and starts again
            // must not move its own deadline for ever.
            if state.due.is_some() {
                state.started = Some(now);
            } else {
                state.started.get_or_insert(now);
            }
            None
        }
        Signal::Success => {
            state.started = None;
            state.status = Status::Up;
            state.last_success = Some(now);
            state.due = next_due(check, now);
            (was == Status::Down).then_some(Event::Up)
        }
        _ => {
            state.started = None;
            state.status = Status::Down;
            state.due = None;
            (was != Status::Down).then_some(Event::Down)
        }
    }
}

/// Marks a check as down when its time is over.
pub fn expire(check: &Check, state: &mut CheckState, now: f64) -> Option<Event> {
    if matches!(state.status, Status::Paused | Status::Down) {
        return None;
    }
    // The next success is due, and a running job has `grace` to finish. The earlier limit counts, as in
    // healthchecks.io, so new starts cannot hide that no run succeeds.
    let limit = state.started.into_iter().chain(state.due).reduce(f64::min)? + check.grace.0 as f64;
    if now <= limit {
        return None;
    }
    state.status = Status::Down;
    Some(Event::Down)
}

/// The status as shown to a person, also "late" and "running".
pub fn describe(state: &CheckState, now: f64) -> &'static str {
    match state.status {
        Status::Paused => "paused",
        Status::Down => "down",
        _ if state.started.is_some() => "running",
        _ if state.due.is_some_and(|due| now > due) => "late",
        Status::Up => "up",
        Status::New => "new",
    }
}

pub fn pause(state: &mut CheckState) {
    state.status = Status::Paused;
    state.started = None;
    state.due = None;
}

/// Sets the expected time again after the schedule of a check has changed.
pub fn reschedule(check: &Check, state: &mut CheckState) {
    if state.status == Status::Up {
        state.due = state.last_success.and_then(|last| next_due(check, last));
    }
}

/// After a pause the check waits for its next signal.
pub fn resume(state: &mut CheckState) {
    if state.status == Status::Paused {
        state.status = Status::New;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Seconds;

    fn check(period: Option<u64>, cron: Option<&str>, timezone: &str) -> Check {
        Check {
            name: "job".into(),
            period: period.map(Seconds),
            cron: cron.map(Into::into),
            timezone: timezone.into(),
            grace: Seconds(600),
        }
    }

    #[test]
    fn late_then_down_then_up() {
        let (check, mut state) = (check(Some(3600), None, "UTC"), CheckState::default());
        assert_eq!(expire(&check, &mut state, 1e9), None); // never reported
        assert_eq!(ping(&check, &mut state, Signal::Success, 0.0), None);
        assert_eq!(expire(&check, &mut state, 3660.0), None);
        assert_eq!(describe(&state, 3660.0), "late");
        assert_eq!(expire(&check, &mut state, 4201.0), Some(Event::Down));
        assert_eq!(expire(&check, &mut state, 4300.0), None);
        assert_eq!(ping(&check, &mut state, Signal::Success, 4400.0), Some(Event::Up));
    }

    #[test]
    fn started_job_has_grace_to_finish() {
        let (check, mut state) = (check(Some(3600), None, "UTC"), CheckState::default());
        ping(&check, &mut state, Signal::Success, 0.0);
        ping(&check, &mut state, Signal::Start, 1000.0);
        assert_eq!(expire(&check, &mut state, 1600.0), None);
        assert_eq!(expire(&check, &mut state, 1601.0), Some(Event::Down));
    }

    #[test]
    fn repeated_starts_cannot_hide_that_nothing_succeeds() {
        for succeeded_once in [false, true] {
            let (check, mut state) = (check(Some(3600), None, "UTC"), CheckState::default());
            if succeeded_once {
                ping(&check, &mut state, Signal::Success, 0.0);
            }
            let down = (1..100).any(|run| {
                let now = f64::from(run) * 300.0;
                ping(&check, &mut state, Signal::Start, now);
                expire(&check, &mut state, now + 299.0) == Some(Event::Down)
            });
            assert!(down, "succeeded once: {succeeded_once}");
        }
    }

    #[test]
    fn first_start_without_end_is_down_and_failure_reports_once() {
        let (check, mut state) = (check(Some(3600), None, "UTC"), CheckState::default());
        ping(&check, &mut state, Signal::Start, 0.0);
        assert_eq!(expire(&check, &mut state, 601.0), Some(Event::Down));
        let mut state = CheckState::default();
        assert_eq!(ping(&check, &mut state, Signal::Fail, 0.0), Some(Event::Down));
        assert_eq!(ping(&check, &mut state, Signal::Fail, 1.0), None);
    }

    #[test]
    fn cron_uses_the_time_zone() {
        let check = check(None, Some("0 3 * * *"), "Europe/Nicosia");
        let after = 1_798_718_400.0; // 2026-12-31 12:00 UTC
        assert_eq!(next_due(&check, after), Some(1_798_765_200.0)); // 2027-01-01 01:00 UTC
    }

    #[test]
    fn pause_and_resume() {
        let (check, mut state) = (check(Some(60), None, "UTC"), CheckState::default());
        ping(&check, &mut state, Signal::Success, 0.0);
        pause(&mut state);
        assert_eq!(expire(&check, &mut state, 1e9), None);
        resume(&mut state);
        assert_eq!(state.status, Status::New);
    }
}
