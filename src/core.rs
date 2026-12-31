//! Connects the rules and checks with the stored state and the unsent messages. Knows nothing about
//! Telegram or HTTP. The state and the messages are in one file, so an alert cannot get lost between them.

use std::{collections::BTreeMap, fs, io::Write, path::PathBuf, sync::Arc};

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use tracing::error;

use crate::{
    checks::{self, CheckState, Signal, Status},
    config::Config,
    rules::{self, RuleState},
};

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
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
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

    fn notify(&mut self, text: String, now: f64) {
        let text = format!("{text}\n{}, {}", self.config.server_name, stamp(now));
        for &chat in &self.config.telegram.chat_ids {
            self.state.next_id += 1;
            self.state.outbox.push(Message { id: self.state.next_id, chat, text: text.clone(), created: now });
        }
        let excess = self.state.outbox.len().saturating_sub(MAX_QUEUE);
        self.state.outbox.drain(..excess);
    }

    pub fn boot(&mut self, booted: u64, now: f64) {
        // The boot time that the kernel reports moves a little when the clock is corrected.
        if self.state.boot_time.is_some_and(|previous| booted > previous + 60) {
            self.notify(format!("🔄 The server was restarted at {}", stamp(booted as f64)), now);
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
            let path = rule.path.as_ref().map(|p| format!(" of {p}")).unwrap_or_default();
            let what = format!("{}: {}{path}", rule.name, rule.metric.name());
            let shown = match value {
                Some(v) => format!("is {v:.1} (limit {})", rule.above),
                None => "cannot be read".into(),
            };
            let text = match event {
                rules::Event::Alert => format!("🔴 {what} {shown}"),
                rules::Event::Reminder => format!("🔴 Still: {what} {shown}"),
                rules::Event::Recovery => format!("✅ {what} is back to {:.1}", value.unwrap_or_default()),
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
                self.notify(format!("🔴 Service {unit} is {state}"), now);
            } else if state == "active" && !was_active {
                self.notify(format!("✅ Service {unit} is active again"), now);
            }
            self.state.services.insert(unit.clone(), state.clone());
        }
        self.save();
    }

    /// False for an unknown check.
    pub fn ping(&mut self, name: &str, signal: Signal, detail: &str, now: f64) -> bool {
        let config = self.config.clone();
        let Some(check) = config.checks.iter().find(|c| c.name == name) else { return false };
        let state = self.state.checks.entry(name.into()).or_default();
        match checks::ping(check, state, signal, now) {
            Some(checks::Event::Up) => self.notify(format!("✅ Check {name} is up again"), now),
            Some(checks::Event::Down) => {
                let mut text = format!("🔴 Check {name} reported a failure");
                if !detail.is_empty() {
                    let skip = detail.chars().count().saturating_sub(500);
                    text.push('\n');
                    text.extend(detail.chars().skip(skip));
                }
                self.notify(text, now);
            }
            None => {}
        }
        self.save();
        true
    }

    pub fn expire(&mut self, now: f64) {
        let config = self.config.clone();
        for check in &config.checks {
            let Some(state) = self.state.checks.get_mut(&check.name) else { continue };
            if checks::expire(check, state, now).is_none() {
                continue;
            }
            let why = match (state.started, state.last_success) {
                (Some(started), _) => format!("started {} and did not finish", stamp(started)),
                (None, Some(last)) => format!("no signal since {}", stamp(last)),
                (None, None) => "no signal".into(),
            };
            self.notify(format!("🔴 Check {} is down: {why}", check.name), now);
        }
        self.save();
    }

    /// False for an unknown check.
    pub fn set_paused(&mut self, name: &str, paused: bool) -> bool {
        if !self.config.checks.iter().any(|c| c.name == name) {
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

    pub fn checks_text(&self, now: f64) -> String {
        if self.config.checks.is_empty() {
            return "No checks are configured.".into();
        }
        let lines = self.config.checks.iter().map(|check| {
            let state = self.state.checks.get(&check.name).cloned().unwrap_or_default();
            let status = checks::describe(&state, now);
            let icon = match status {
                "up" => "✅",
                "down" => "🔴",
                "late" => "🟡",
                "running" => "▶️",
                "paused" => "⏸",
                _ => "⚪",
            };
            let mut line = format!("{icon} {}: {status}", check.name);
            if let Some(last) = state.last_success {
                line += &format!(", last success {}", stamp(last));
            }
            if let (Some(due), "up" | "late") = (state.due, status) {
                line += &format!(", expected {}", stamp(due));
            }
            line
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    pub fn alerts_text(&self) -> String {
        let mut lines = Vec::new();
        for rule in &self.config.thresholds {
            if let Some(state) = self.state.rules.get(&rule.name).filter(|s| s.firing) {
                let since = stamp(state.since.unwrap_or_default());
                lines.push(format!("🔴 {}: above {} since {since}", rule.name, rule.above));
            }
        }
        for unit in &self.config.services {
            if let Some(state) = self.state.services.get(unit).filter(|s| *s != "active") {
                lines.push(format!("🔴 service {unit}: {state}"));
            }
        }
        for check in &self.config.checks {
            if self.state.checks.get(&check.name).is_some_and(|s| s.status == Status::Down) {
                lines.push(format!("🔴 check {}: down", check.name));
            }
        }
        if lines.is_empty() { "✅ No active alerts.".into() } else { lines.join("\n") }
    }

    /// `resources` are the lines that the metrics module made.
    pub fn status_text(&self, resources: &[String], now: f64) -> String {
        let mut lines = vec![format!("📊 {}, {}", self.config.server_name, stamp(now))];
        lines.extend_from_slice(resources);
        for unit in &self.config.services {
            let state = self.state.services.get(unit).map_or("not checked yet", String::as_str);
            lines.push(format!("Service {unit}: {state}"));
        }
        lines.push(String::new());
        lines.push(self.alerts_text());
        if self.state.muted_until > now {
            lines.push(format!("🔕 Alerts are muted until {}", stamp(self.state.muted_until)));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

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
        let expected = ["disk broke", "up again", "is failed", "active again", "mem: memory_percent is 99.0"];
        assert_eq!(sent.len(), expected.len(), "{sent:?}");
        assert!(sent.iter().zip(expected).all(|(text, part)| text.contains(part)), "{sent:?}");
        assert!(core.alerts_text().contains("mem"));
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
        assert!(again.checks_text(6000.0).contains("down"));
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
    fn damaged_state_file_is_reported() {
        let core = core("damaged");
        fs::write(&core.config.state_file, "{not json").unwrap();
        let mut again = Core::open(core.config.clone(), 0.0).unwrap();
        assert!(texts(&mut again, 0.0)[0].contains("damaged"));
    }
}
