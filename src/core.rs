//! Connects the rules and checks with the stored state and the unsent messages. Knows nothing about
//! Telegram or HTTP. The state and the messages are in one file, so an alert cannot get lost between them.

use std::{collections::BTreeMap, fs, io::Write, path::PathBuf, sync::Arc};

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use tracing::error;

use crate::{
    checks::{self, CheckState, Signal},
    config::{Check, Config},
    rules::{self, RuleState},
    views::{escape, value_text},
};

const MAX_API_CHECKS: usize = 200;
const HISTORY_LENGTH: usize = 50;
const MAX_NOTICES: usize = 100; // unsent messages of the API
const MAX_AGE: f64 = 7.0 * 86400.0; // an unsent message older than this is dropped
const MAX_QUEUE: usize = 500;
/// So many readings in a row of "activating" and the like are no longer a normal start or stop.
const PATIENCE: u32 = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: u64,
    pub chat: i64,
    pub text: String,
    pub created: f64,
    /// A message of another program or a report, not an alert.
    #[serde(default)]
    pub notice: bool,
}

/// A check made through the API, with the texts that only the API and the bot show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiCheck {
    pub check: Check,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default)]
    pub desc: String,
}

#[derive(Debug)]
pub enum PutError {
    Invalid(String),
    InConfiguration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub at: f64,
    /// HTML, without the server and the time.
    pub text: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    api_checks: BTreeMap<String, ApiCheck>,
    history: Vec<Entry>,
    next_report: Option<f64>,
    rules: BTreeMap<String, RuleState>,
    checks: BTreeMap<String, CheckState>,
    services: BTreeMap<String, String>,
    boot_time: Option<u64>,
    muted_until: f64,
    outbox: Vec<Message>,
    next_id: u64,
}

pub fn stamp(seconds: f64) -> String {
    match DateTime::from_timestamp(seconds as i64, 0) {
        Some(time) => time.format("%Y-%m-%d %H:%M UTC").to_string(),
        None => "unknown time".into(),
    }
}

pub struct Core {
    pub config: Arc<Config>,
    state: State,
    path: PathBuf,
    saved: Vec<u8>,
    /// Readings in a row in which a service was between two states.
    between: BTreeMap<String, u32>,
}

impl Core {
    pub fn open(config: Arc<Config>, now: f64) -> Result<Self, String> {
        let path = PathBuf::from(&config.state_file);
        let saved = fs::read(&path).unwrap_or_default();
        let mut damaged = false;
        let mut state: State = match serde_json::from_slice(&saved) {
            Ok(state) => state,
            Err(_) if saved.is_empty() => State::default(),
            Err(e) => {
                error!("the state file is damaged and is put aside: {e}");
                let _ = fs::rename(&path, path.with_extension("damaged"));
                damaged = true;
                State::default()
            }
        };
        // Time without measurements must not count towards `for`.
        for rule in state.rules.values_mut().filter(|r| !r.firing) {
            rule.since = None;
        }
        // A check in the file wins over one of the API with the same name.
        state.api_checks.retain(|name, _| !config.checks.iter().any(|c| &c.name == name));
        let mut core = Self { config, state, path, saved: Vec::new(), between: BTreeMap::new() };
        if damaged {
            core.notify("⚠️ The saved state was damaged. Alerts and checks start again.".into(), now);
        }
        core.save();
        if core.saved.is_empty() {
            // Without its state the monitor would forget alerts and pauses at every restart.
            return Err(format!("cannot write the state file {}", core.path.display()));
        }
        Ok(core)
    }

    fn save(&mut self) {
        let Ok(data) = serde_json::to_vec(&self.state) else { return };
        if data == self.saved {
            return;
        }
        let temporary = self.path.with_extension("new");
        let written = fs::File::create(&temporary)
            .and_then(|mut file| file.write_all(&data).and_then(|()| file.sync_all()))
            .and_then(|()| fs::rename(&temporary, &self.path));
        match written {
            Ok(()) => self.saved = data,
            Err(e) => error!("cannot save the state to {}: {e}", self.path.display()),
        }
    }

    /// `text` is HTML: escape everything that comes from outside.
    fn notify(&mut self, text: String, now: f64) {
        self.state.history.push(Entry { at: now, text: text.clone() });
        let excess = self.state.history.len().saturating_sub(HISTORY_LENGTH);
        self.state.history.drain(..excess);
        let text = format!("{text}\n<i>{} · {}</i>", escape(&self.config.server_name), stamp(now));
        self.queue(&text, false, now);
    }

    pub fn boot(&mut self, booted: u64, now: f64) {
        // The boot time that the kernel reports moves a little when the clock is corrected.
        if self.state.boot_time.is_some_and(|previous| booted > previous + 60) {
            self.notify(format!("🔄 <b>The server was restarted</b> at {}", stamp(booted as f64)), now);
        }
        self.state.boot_time = Some(booted);
        self.save();
    }

    /// `values` has one entry for each threshold, in the order of the configuration.
    pub fn measure(&mut self, values: &[Option<f64>], now: f64) {
        let config = self.config.clone();
        for (rule, &value) in config.thresholds.iter().zip(values) {
            let state = self.state.rules.entry(rule.name.clone()).or_default();
            let Some(event) = rules::evaluate(rule, state, value, now) else { continue };
            let what = match &rule.path {
                Some(path) => format!("<b>{}</b> of {}", escape(&rule.name), escape(path)),
                None => format!("<b>{}</b>", escape(&rule.name)),
            };
            let shown = match value {
                Some(v) => format!("is {} (limit {})", value_text(rule.metric, v), value_text(rule.metric, rule.above)),
                None => "cannot be read".into(),
            };
            let text = match event {
                rules::Event::Alert => format!("🔴 {what} {shown}"),
                rules::Event::Reminder => format!("🔴 Still: {what} {shown}"),
                rules::Event::Recovery => {
                    format!("✅ {what} is back to {}", value_text(rule.metric, value.unwrap_or_default()))
                }
            };
            self.notify(text, now);
        }
        self.save();
    }

    pub fn services(&mut self, states: &[(String, String)], now: f64) {
        for (unit, state) in states {
            // These are normally short steps. A service that restarts for ever stays in them.
            if matches!(state.as_str(), "activating" | "deactivating" | "reloading") {
                let readings = self.between.entry(unit.clone()).or_default();
                *readings = readings.saturating_add(1);
                if *readings < PATIENCE {
                    continue;
                }
            } else {
                self.between.remove(unit);
            }
            let was_active = self.state.services.get(unit).is_none_or(|s| s == "active");
            if state != "active" && was_active {
                self.notify(format!("🔴 Service <b>{}</b> is {}", escape(unit), escape(state)), now);
            } else if state == "active" && !was_active {
                self.notify(format!("✅ Service <b>{}</b> is active again", escape(unit)), now);
            }
            self.state.services.insert(unit.clone(), state.clone());
        }
        self.save();
    }

    /// False for an unknown check.
    pub fn ping(&mut self, name: &str, signal: Signal, detail: &str, now: f64) -> bool {
        let Some(check) = self.find_check(name).cloned() else { return false };
        let state = self.state.checks.entry(name.into()).or_default();
        match checks::ping(&check, state, signal, now) {
            Some(checks::Event::Up) => self.notify(format!("✅ Check <b>{name}</b> is up again"), now),
            Some(checks::Event::Down) => {
                let mut text = format!("🔴 Check <b>{name}</b> reported a failure");
                if !detail.is_empty() {
                    let skip = detail.chars().count().saturating_sub(500);
                    let tail: String = detail.chars().skip(skip).collect();
                    text += &format!("\n<pre>{}</pre>", escape(&tail));
                }
                self.notify(text, now);
            }
            None => {}
        }
        self.save();
        true
    }

    pub fn expire(&mut self, now: f64) {
        let all: Vec<Check> = self.all_checks().cloned().collect();
        for check in &all {
            let Some(state) = self.state.checks.get_mut(&check.name) else { continue };
            if checks::expire(check, state, now).is_none() {
                continue;
            }
            let why = match (state.started, state.last_success) {
                (Some(started), _) => format!("started {} and did not finish", stamp(started)),
                (None, Some(last)) => format!("no signal since {}", stamp(last)),
                (None, None) => "no signal".into(),
            };
            self.notify(format!("🔴 Check <b>{}</b> is down: {why}", check.name), now);
        }
        self.save();
    }

    /// False for an unknown check.
    pub fn set_paused(&mut self, name: &str, paused: bool) -> bool {
        if self.find_check(name).is_none() {
            return false;
        }
        let state = self.state.checks.entry(name.into()).or_default();
        if paused {
            checks::pause(state)
        } else {
            checks::resume(state)
        }
        self.save();
        true
    }

    pub fn mute(&mut self, until: f64) {
        self.state.muted_until = until;
        self.save();
    }

    /// Unsent messages. While muted they wait.
    pub fn pending(&mut self, now: f64) -> Vec<Message> {
        if self.state.muted_until > now {
            return Vec::new();
        }
        let chats = &self.config.telegram.chat_ids;
        self.state.outbox.retain(|m| now - m.created <= MAX_AGE && chats.contains(&m.chat));
        self.save();
        self.state.outbox.clone()
    }

    pub fn sent(&mut self, id: u64) {
        self.state.outbox.retain(|m| m.id != id);
        self.save();
    }

    /// The checks of the configuration file and those made through the API.
    pub fn all_checks(&self) -> impl Iterator<Item = &Check> {
        self.config.checks.iter().chain(self.state.api_checks.values().map(|c| &c.check))
    }

    pub fn find_check(&self, name: &str) -> Option<&Check> {
        self.all_checks().find(|c| c.name == name)
    }

    pub fn check_state(&self, name: &str) -> CheckState {
        self.state.checks.get(name).cloned().unwrap_or_default()
    }

    pub fn api_check(&self, name: &str) -> Option<&ApiCheck> {
        self.state.api_checks.get(name)
    }

    /// Creates or changes a check of the API. Checks of the configuration file cannot be changed.
    pub fn put_check(&mut self, check: ApiCheck) -> Result<(), PutError> {
        check.check.validate().map_err(PutError::Invalid)?;
        let name = check.check.name.clone();
        if self.config.checks.iter().any(|c| c.name == name) {
            return Err(PutError::InConfiguration);
        }
        if !self.state.api_checks.contains_key(&name) && self.state.api_checks.len() >= MAX_API_CHECKS {
            return Err(PutError::Invalid(format!("there are already {MAX_API_CHECKS} checks")));
        }
        if let Some(state) = self.state.checks.get_mut(&name) {
            checks::reschedule(&check.check, state);
        }
        self.state.api_checks.insert(name, check);
        self.save();
        Ok(())
    }

    /// False: there is no check of the API with this name.
    pub fn delete_check(&mut self, name: &str) -> bool {
        if self.state.api_checks.remove(name).is_none() {
            return false;
        }
        self.state.checks.remove(name);
        self.save();
        true
    }

    pub fn rule_state(&self, name: &str) -> Option<&RuleState> {
        self.state.rules.get(name)
    }

    /// None: not looked at yet.
    pub fn service_state(&self, unit: &str) -> Option<&str> {
        self.state.services.get(unit).map(String::as_str)
    }

    pub fn muted_until(&self, now: f64) -> Option<f64> {
        Some(self.state.muted_until).filter(|&until| until > now)
    }

    /// The newest alerts and recoveries, oldest first.
    pub fn history(&self) -> &[Entry] {
        &self.state.history
    }

    /// A message that another program sends through the API. False: too many are waiting already.
    pub fn message(&mut self, text: &str, now: f64) -> bool {
        let waiting = self.state.outbox.iter().filter(|m| m.notice).count();
        if waiting >= MAX_NOTICES * self.config.telegram.chat_ids.len() {
            return false;
        }
        let text = format!("{text}\n<i>{} · {}</i>", escape(&self.config.server_name), stamp(now));
        self.send(&text, now);
        true
    }

    /// True once at each time of the report schedule.
    pub fn report_due(&mut self, now: f64) -> bool {
        let Some((cron, zone)) = self.config.report_schedule() else { return false };
        let next = |after: f64| {
            let start = DateTime::from_timestamp(after as i64, 0)?.with_timezone(&zone);
            cron.find_next_occurrence(&start, false).ok().map(|t| t.timestamp() as f64)
        };
        let due = self.state.next_report.is_some_and(|at| now >= at);
        // Also if the schedule in the file was changed to an earlier time.
        let coming = next(now);
        if due || self.state.next_report.is_none_or(|at| coming.is_some_and(|c| c < at)) {
            self.state.next_report = coming;
            self.save();
        }
        due
    }

    /// Queues a message that is not an alert, such as the daily report.
    pub fn send(&mut self, text: &str, now: f64) {
        self.queue(text, true, now);
        self.save();
    }

    fn queue(&mut self, text: &str, notice: bool, now: f64) {
        for &chat in &self.config.telegram.chat_ids {
            self.state.next_id += 1;
            let message = Message { id: self.state.next_id, chat, text: text.into(), created: now, notice };
            self.state.outbox.push(message);
        }
        while self.state.outbox.len() > MAX_QUEUE {
            // Alerts stay longest.
            let oldest = self.state.outbox.iter().position(|m| m.notice).unwrap_or(0);
            self.state.outbox.remove(oldest);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::checks::Status;

    /// A core with its own state file.
    pub fn core(name: &str) -> Core {
        let state = std::env::temp_dir().join(format!("resource-monitor-{}-{name}.json", std::process::id()));
        let _ = fs::remove_file(&state);
        let yaml = format!(
            "server_name: test\nstate_file: {}\ntelegram: {{chat_ids: [1]}}\nservices: [x]\n\
             checks: [{{name: job, period: 1h, grace: 10m}}]\n\
             thresholds: [{{name: mem, metric: memory_percent, above: 90, for: 1m}}]",
            state.display()
        );
        Core::open(Arc::new(Config::parse(&yaml, false).unwrap()), 0.0).unwrap()
    }

    fn texts(core: &mut Core, now: f64) -> Vec<String> {
        core.pending(now).into_iter().map(|m| m.text).collect()
    }

    #[test]
    fn messages_for_checks_services_and_thresholds() {
        let mut core = core("messages");
        core.ping("job", Signal::Fail, "disk broke", 0.0);
        core.ping("job", Signal::Success, "", 1.0);
        core.services(&[("x".into(), "failed".into())], 2.0);
        core.services(&[("x".into(), "failed".into())], 3.0);
        core.services(&[("x".into(), "activating".into())], 4.0);
        core.services(&[("x".into(), "active".into())], 5.0);
        core.measure(&[Some(99.0)], 10.0);
        core.measure(&[Some(99.0)], 70.0);
        let sent = texts(&mut core, 80.0);
        let expected = ["disk broke", "up again", "is failed", "active again", "<b>mem</b> is 99%"];
        assert_eq!(sent.len(), expected.len(), "{sent:?}");
        assert!(sent.iter().zip(expected).all(|(text, part)| text.contains(part)), "{sent:?}");
        assert!(core.rule_state("mem").is_some_and(|r| r.firing));
        assert_eq!(core.history().len(), 5);
        assert!(!core.ping("nothing", Signal::Success, "", 0.0));
    }

    #[test]
    fn state_and_queue_survive_a_restart() {
        let mut core = core("restart");
        core.boot(1000, 1000.0);
        core.ping("job", Signal::Fail, "", 1000.0);
        let mut again = Core::open(core.config.clone(), 6000.0).unwrap();
        again.boot(1001, 6000.0); // clock correction, not a restart
        again.boot(5000, 6000.0);
        assert_eq!(again.check_state("job").status, Status::Down);
        assert_eq!(texts(&mut again, 6000.0).len(), 2);
    }

    #[test]
    fn muted_messages_wait_and_sent_messages_go() {
        let mut core = core("mute");
        core.mute(3600.0);
        core.ping("job", Signal::Fail, "", 0.0);
        assert!(core.pending(10.0).is_empty());
        let message = core.pending(3601.0).remove(0);
        core.sent(message.id);
        assert!(core.pending(3601.0).is_empty());
    }

    #[test]
    fn service_that_restarts_for_ever_is_reported_once() {
        let mut core = core("crashloop");
        let activating = [("x".to_owned(), "activating".to_owned())];
        core.services(&activating, 0.0);
        core.services(&activating, 1.0);
        assert!(core.pending(1.0).is_empty());
        for now in 2..10 {
            core.services(&activating, f64::from(now));
        }
        let sent = texts(&mut core, 10.0);
        assert!(sent.len() == 1 && sent[0].contains("activating"), "{sent:?}");
    }

    #[test]
    fn unwritable_state_file_stops_the_start() {
        let yaml = "state_file: /does/not/exist/state.json\ntelegram: {chat_ids: [1]}";
        assert!(Core::open(Arc::new(Config::parse(yaml, false).unwrap()), 0.0).is_err());
    }

    #[test]
    fn checks_of_the_api_are_kept_and_cannot_replace_those_of_the_file() {
        let mut core = core("apichecks");
        let new = |name: &str| ApiCheck {
            check: Check {
                name: name.into(),
                period: Some(crate::config::Seconds(60)),
                cron: None,
                timezone: "UTC".into(),
                grace: crate::config::Seconds(60),
            },
            title: String::new(),
            tags: String::new(),
            desc: String::new(),
        };
        assert!(matches!(core.put_check(new("job")), Err(PutError::InConfiguration)));
        assert!(matches!(core.put_check(new("a b")), Err(PutError::Invalid(_))));
        core.put_check(new("extra")).unwrap();
        core.ping("extra", Signal::Success, "", 0.0);
        let mut again = Core::open(core.config.clone(), 0.0).unwrap();
        again.expire(121.0);
        assert_eq!(again.check_state("extra").status, Status::Down);
        assert!(again.delete_check("extra") && !again.delete_check("job"));
        assert!(!again.ping("extra", Signal::Success, "", 0.0));
    }

    #[test]
    fn report_comes_once_at_each_time() {
        let mut core = core("report");
        assert!(!core.report_due(0.0));
        let mut config = (*core.config).clone();
        config.report = Some("0 8 * * *".into());
        core.config = Arc::new(config);
        assert!(!core.report_due(0.0)); // only plans the first one
        assert!(!core.report_due(28_799.0));
        assert!(core.report_due(28_800.0));
        assert!(!core.report_due(28_801.0));
        assert!(core.report_due(28_800.0 + 86_400.0));
    }

    #[test]
    fn messages_of_other_programs_cannot_push_out_alerts() {
        let mut core = core("notices");
        core.ping("job", Signal::Fail, "", 0.0);
        let accepted = (0..1000).filter(|_| core.message("x", 1.0)).count();
        assert_eq!(accepted, MAX_NOTICES);
        for _ in 0..MAX_QUEUE {
            core.send("report", 1.0);
        }
        let sent = texts(&mut core, 1.0);
        assert!(sent.len() == MAX_QUEUE && sent[0].contains("reported a failure"));
        assert_eq!(core.history().len(), 1);
    }

    #[test]
    fn damaged_state_file_is_reported() {
        let core = core("damaged");
        fs::write(&core.config.state_file, "{not json").unwrap();
        let mut again = Core::open(core.config.clone(), 0.0).unwrap();
        assert!(texts(&mut again, 0.0)[0].contains("damaged"));
    }
}
