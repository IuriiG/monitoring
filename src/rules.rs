//! Threshold alerts. No input or output here.

use serde::{Deserialize, Serialize};

use crate::config::Threshold;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleState {
    /// Since when the value has been above the limit.
    pub since: Option<f64>,
    pub firing: bool,
    pub notified: f64,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Alert,
    Reminder,
    Recovery,
}

/// An alert needs the value to be above the limit for the whole time `for`. It ends only at or below
/// `clear_below`, so a value that moves around the limit does not cause a message every minute.
/// A value that cannot be read counts as too high.
pub fn evaluate(rule: &Threshold, state: &mut RuleState, value: Option<f64>, now: f64) -> Option<Event> {
    if state.firing {
        if value.is_some_and(|v| v <= rule.clear_below()) {
            *state = RuleState::default();
            return Some(Event::Recovery);
        }
        if rule.repeat.0 > 0 && now - state.notified >= rule.repeat.0 as f64 {
            state.notified = now;
            return Some(Event::Reminder);
        }
        return None;
    }
    if value.is_some_and(|v| v <= rule.above) {
        state.since = None;
        return None;
    }
    let since = *state.since.get_or_insert(now);
    if now - since < rule.for_.0 as f64 {
        return None;
    }
    state.firing = true;
    state.notified = now;
    Some(Event::Alert)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Metric, Seconds};

    fn rule() -> Threshold {
        Threshold {
            name: "c".into(),
            metric: Metric::CpuPercent,
            path: None,
            above: 90.0,
            clear_below: Some(80.0),
            for_: Seconds(60),
            repeat: Seconds(3600),
        }
    }

    #[test]
    fn waits_alerts_reminds_and_recovers() {
        let (rule, mut state) = (rule(), RuleState::default());
        assert_eq!(evaluate(&rule, &mut state, Some(95.0), 0.0), None);
        assert_eq!(evaluate(&rule, &mut state, Some(95.0), 60.0), Some(Event::Alert));
        assert_eq!(evaluate(&rule, &mut state, Some(85.0), 120.0), None); // between the limits
        assert_eq!(evaluate(&rule, &mut state, Some(95.0), 3660.0), Some(Event::Reminder));
        assert_eq!(evaluate(&rule, &mut state, Some(80.0), 3700.0), Some(Event::Recovery));
        assert_eq!(state, RuleState::default());
    }

    #[test]
    fn short_peak_is_ignored_and_unreadable_value_alerts() {
        let (rule, mut state) = (rule(), RuleState::default());
        evaluate(&rule, &mut state, Some(95.0), 0.0);
        evaluate(&rule, &mut state, Some(10.0), 30.0);
        assert_eq!(evaluate(&rule, &mut state, Some(95.0), 60.0), None);
        let mut state = RuleState::default();
        evaluate(&rule, &mut state, None, 0.0);
        assert_eq!(evaluate(&rule, &mut state, None, 60.0), Some(Event::Alert));
    }
}
