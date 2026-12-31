//! The configuration file (YAML or JSON). Unknown or wrong keys are errors, so a typing mistake cannot disable an alert.

use std::{collections::HashSet, path::Path, str::FromStr};

use chrono_tz::Tz;
use croner::Cron;
use serde::{Deserialize, Deserializer, de::Error};

/// Seconds, written as 90, "30s", "5m", "1h30m", "2d" or "1w".
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Seconds(pub u64);

impl<'de> Deserialize<'de> for Seconds {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(u64),
            Text(String),
        }
        let seconds = match Raw::deserialize(deserializer)? {
            Raw::Number(number) => number,
            Raw::Text(text) => humantime::parse_duration(&text)
                .map_err(|_| D::Error::custom(format!("not a duration: {text:?} (examples: 30s, 5m, 1h30m, 2d)")))?
                .as_secs(),
        };
        // Ten years. Larger values are typing mistakes.
        if seconds > 315_360_000 {
            return Err(D::Error::custom("duration is too long"));
        }
        Ok(Self(seconds))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The name in the messages. Default: the host name, so one file can serve many servers.
    #[serde(default)]
    pub server_name: String,
    #[serde(default = "default_interval")]
    pub interval: Seconds,
    #[serde(default = "default_state_file")]
    pub state_file: String,
    pub telegram: Telegram,
    #[serde(default)]
    pub http: Http,
    #[serde(default)]
    pub thresholds: Vec<Threshold>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub checks: Vec<Check>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    pub chat_ids: Vec<i64>,
    /// Telegram lets only one program read the messages of a bot. Servers that share a bot set this to false.
    #[serde(default = "yes")]
    pub commands: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Http {
    pub listen: std::net::IpAddr,
    pub port: u16,
}

impl Default for Http {
    fn default() -> Self {
        Self { listen: [127, 0, 0, 1].into(), port: 8085 }
    }
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    CpuPercent,
    MemoryPercent,
    SwapPercent,
    LoadPerCpu,
    DiskPercent,
    InodePercent,
}

impl Metric {
    pub fn name(self) -> &'static str {
        match self {
            Self::CpuPercent => "cpu_percent",
            Self::MemoryPercent => "memory_percent",
            Self::SwapPercent => "swap_percent",
            Self::LoadPerCpu => "load_per_cpu",
            Self::DiskPercent => "disk_percent",
            Self::InodePercent => "inode_percent",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Threshold {
    pub name: String,
    pub metric: Metric,
    pub path: Option<String>,
    pub above: f64,
    pub clear_below: Option<f64>,
    #[serde(default, rename = "for")]
    pub for_: Seconds,
    #[serde(default)]
    pub repeat: Seconds,
}

impl Threshold {
    pub fn clear_below(&self) -> f64 {
        self.clear_below.unwrap_or(self.above)
    }
}

/// A job that must report, like a check of healthchecks.io: every `period` or on a `cron` schedule.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub name: String,
    pub period: Option<Seconds>,
    pub cron: Option<String>,
    #[serde(default = "utc")]
    pub timezone: String,
    #[serde(default = "default_grace")]
    pub grace: Seconds,
}

impl Check {
    pub fn schedule(&self) -> Option<(Cron, Tz)> {
        Some((Cron::from_str(self.cron.as_deref()?).ok()?, self.timezone.parse().ok()?))
    }
}

fn yes() -> bool {
    true
}
fn utc() -> String {
    "UTC".into()
}
fn default_interval() -> Seconds {
    Seconds(30)
}
fn default_grace() -> Seconds {
    Seconds(3600)
}
fn default_state_file() -> String {
    "/var/lib/resource-monitor/state.json".into()
}

fn plain_name(kind: &str, name: &str, seen: &mut HashSet<String>) -> Result<(), String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if name.is_empty() || name.len() > 64 || !name.chars().all(allowed) {
        return Err(format!("{kind} name {name:?}: use 1 to 64 letters, digits, '-' or '_'"));
    }
    if !seen.insert(name.into()) {
        return Err(format!("two {kind}s have the name {name}"));
    }
    Ok(())
}

impl Config {
    pub fn parse(text: &str, json: bool) -> Result<Self, String> {
        let mut config: Self = if json {
            serde_json::from_str(text).map_err(|e| e.to_string())?
        } else {
            serde_saphyr::from_str(text).map_err(|e| e.to_string())?
        };
        config.check()?;
        if config.server_name.is_empty() {
            config.server_name = sysinfo::System::host_name().unwrap_or_else(|_| "server".into());
        }
        Ok(config)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        Self::parse(&text, path.extension().is_some_and(|e| e == "json"))
    }

    fn check(&self) -> Result<(), String> {
        if self.interval.0 < 5 {
            return Err("'interval' must be at least 5s".into());
        }
        if self.telegram.chat_ids.is_empty() {
            return Err("'chat_ids' is empty".into());
        }
        let mut seen = HashSet::new();
        for rule in &self.thresholds {
            plain_name("threshold", &rule.name, &mut seen)?;
            let needs_path = matches!(rule.metric, Metric::DiskPercent | Metric::InodePercent);
            if needs_path != rule.path.is_some() {
                let word = if needs_path { "required" } else { "not allowed" };
                return Err(format!("{}: 'path' is {word} for {}", rule.name, rule.metric.name()));
            }
            if !rule.above.is_finite() || rule.above < 0.0 || !rule.clear_below().is_finite() {
                return Err(format!("{}: 'above' and 'clear_below' must be numbers, 'above' not below 0", rule.name));
            }
            if rule.clear_below() > rule.above {
                return Err(format!("{}: 'clear_below' must not be higher than 'above'", rule.name));
            }
        }
        for unit in &self.services {
            let allowed = |c: char| c.is_ascii_alphanumeric() || "@_.:-\\".contains(c);
            if unit.is_empty() || unit.starts_with('-') || !unit.chars().all(allowed) {
                return Err(format!("not a service name: {unit:?}"));
            }
        }
        let mut seen = HashSet::new();
        for check in &self.checks {
            let name = &check.name;
            plain_name("check", name, &mut seen)?;
            if check.period.is_some() == check.cron.is_some() {
                return Err(format!("{name}: set exactly one of 'period' and 'cron'"));
            }
            if check.period == Some(Seconds(0)) {
                return Err(format!("{name}: 'period' must be longer than 0"));
            }
            if check.timezone.parse::<Tz>().is_err() {
                return Err(format!("{name}: unknown time zone {:?}", check.timezone));
            }
            if let Some(cron) = &check.cron
                && (cron.split_whitespace().count() != 5 || check.schedule().is_none())
            {
                return Err(format!("{name}: not a cron expression with 5 fields: {cron:?}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "telegram: {chat_ids: [1]}\n";

    #[test]
    fn example_is_valid_and_json_works() {
        let example = Config::parse(include_str!("../config.example.yaml"), false).unwrap();
        assert!(!example.checks.is_empty() && !example.thresholds.is_empty());
        let json = r#"{"telegram": {"chat_ids": [1]}, "interval": 60}"#;
        assert_eq!(Config::parse(json, true).unwrap().interval, Seconds(60));
    }

    #[test]
    fn durations() {
        let config = Config::parse(&format!("{BASE}interval: 1h30m"), false).unwrap();
        assert_eq!(config.interval, Seconds(5400));
    }

    #[test]
    fn wrong_files_are_refused() {
        for extra in [
            "thresholds: [{name: a, metric: disk_percent, above: 1}]",
            "thresholds: [{name: a, metric: cpu_percent, above: 1, clear_below: 2}]",
            "thresholds: [{name: a, metric: cpu_percent, above: 1, fore: 5m}]",
            "thresholds: [{name: a, metric: cpu_percent, above: .nan}]",
            "checks: [{name: a}]",
            "checks: [{name: a, period: 1h, cron: '* * * * *'}]",
            "checks: [{name: a, cron: '61 * * * *'}]",
            "checks: [{name: a, cron: '* * * * *', timezone: Mars/Base}]",
            "checks: [{name: a, period: 1h}, {name: a, period: 1h}]",
            "checks: [{name: 'a b', period: 1h}]",
            "checks: [{name: a, period: soon}]",
            "services: ['--help']",
            "interval: 1s",
            "checks: []\nchecks: []",
            "unknown: 1",
        ] {
            assert!(Config::parse(&format!("{BASE}{extra}"), false).is_err(), "accepted: {extra}");
        }
    }
}
