//! The Telegram side: delivers the queued messages and answers the commands of the allowed chats.
//! The address of a request contains the bot token, so errors are never logged with their address.

use std::{collections::HashSet, time::Duration};

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tracing::{error, warn};

use crate::{App, config::Seconds, core::stamp, metrics, now};

const HELP: &str = "/status - resources and active alerts
/checks - jobs that report to the monitor
/alerts - active alerts
/mute 2h - hold alerts for a time
/unmute - send held alerts now
/pause NAME - stop expecting a job
/resume NAME - expect it again";

#[derive(Debug, Deserialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Incoming>,
}

#[derive(Debug, Deserialize)]
pub struct Incoming {
    pub chat: Chat,
    pub text: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub username: Option<String>,
    pub title: Option<String>,
}

#[derive(Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    result: Value,
    description: Option<String>,
}

#[derive(Clone)]
pub struct Telegram {
    client: Client,
    base: String,
}

impl Telegram {
    pub fn new(client: Client, token: &str) -> Self {
        Self { client, base: format!("https://api.telegram.org/bot{token}") }
    }

    async fn call(&self, method: &str, body: Value, wait: u64) -> Result<Value, String> {
        let request = self.client.post(format!("{}/{method}", self.base)).json(&body);
        let response = request.timeout(Duration::from_secs(wait)).send().await;
        let reply: Reply = match response {
            Ok(response) => response.json().await.map_err(|e| e.without_url().to_string())?,
            Err(e) if e.is_timeout() => return Err("no answer in time".into()),
            Err(e) if e.is_connect() => return Err("cannot connect".into()),
            Err(e) => return Err(e.without_url().to_string()),
        };
        if reply.ok { Ok(reply.result) } else { Err(reply.description.unwrap_or_else(|| "refused".into())) }
    }

    pub async fn check_token(&self) -> Result<(), String> {
        self.call("getMe", json!({}), 20).await.map(drop)
    }

    pub async fn send(&self, chat: i64, text: &str) -> Result<(), String> {
        let text: String = text.chars().take(4000).collect();
        self.call("sendMessage", json!({"chat_id": chat, "text": text}), 20).await.map(drop)
    }

    pub async fn updates(&self, offset: i64, wait: u64) -> Result<Vec<Update>, String> {
        let body = json!({"offset": offset, "timeout": wait, "allowed_updates": ["message"]});
        let result = self.call("getUpdates", body, wait + 10).await?;
        serde_json::from_value(result).map_err(|e| e.to_string())
    }
}

/// Sends what is queued. A message that fails stays queued and keeps its place.
pub async fn deliver(app: App, telegram: Telegram) {
    loop {
        let _ = timeout(Duration::from_secs(30), app.outbox.notified()).await;
        let pending = app.core().pending(now());
        let mut failed = HashSet::new();
        for message in pending {
            if failed.contains(&message.chat) {
                continue;
            }
            match telegram.send(message.chat, &message.text).await {
                Ok(()) => app.core().sent(message.id),
                Err(e) => {
                    error!("cannot send to chat {}: {e}", message.chat);
                    failed.insert(message.chat);
                }
            }
        }
    }
}

/// The reply to a command. `resources` is only used by /status.
fn answer(app: &App, command: &str, argument: Option<&str>, resources: &[String], now: f64) -> String {
    let mut core = app.core();
    match (command, argument) {
        ("status", _) => core.status_text(resources, now),
        ("checks", _) => core.checks_text(now),
        ("alerts", _) => core.alerts_text(),
        ("mute", Some(duration)) => {
            let seconds = serde_json::from_value::<Seconds>(Value::String(duration.into())).map_or(0, |s| s.0);
            if seconds == 0 || seconds > 7 * 86400 {
                return "Use for example /mute 30m or /mute 2h (at most 7d).".into();
            }
            let until = now + seconds as f64;
            core.mute(until);
            format!("🔕 Alerts are held until {}. /status still works.", stamp(until))
        }
        ("unmute", _) => {
            core.mute(0.0);
            app.outbox.notify_one();
            "🔔 Alerts are on.".into()
        }
        ("pause" | "resume", Some(name)) => {
            if core.set_paused(name, command == "pause") {
                format!("Check {name}: {command}d.")
            } else {
                format!("There is no check named {name}. See /checks.")
            }
        }
        _ => HELP.into(),
    }
}

/// "/Status@my_bot x" -> ("status", Some("x"))
fn parse_command(text: &str) -> Option<(String, Option<&str>)> {
    let mut words = text.strip_prefix('/')?.split_whitespace();
    let command = words.next()?.split('@').next()?.to_lowercase();
    Some((command, words.next()))
}

/// Keeps asking for messages. Monitoring goes on while Telegram cannot be reached.
pub async fn listen(app: App, telegram: Telegram) {
    let mut offset = -1; // commands sent while the monitor was off are not run late
    let mut first = true;
    loop {
        let updates = match telegram.updates(offset, if first { 0 } else { 50 }).await {
            Ok(updates) => updates,
            Err(e) => {
                warn!("cannot read commands: {e}");
                sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        for update in updates {
            offset = update.update_id + 1;
            let Some(message) = update.message else { continue };
            let chat = message.chat.id;
            if first || !app.core().config.telegram.chat_ids.contains(&chat) {
                continue;
            }
            let Some((command, argument)) = message.text.as_deref().and_then(parse_command) else { continue };
            let resources = if command == "status" {
                let config = app.core().config.clone();
                metrics::overview(&config).await
            } else {
                Vec::new()
            };
            let reply = answer(&app, &command, argument, &resources, now());
            if let Err(e) = telegram.send(chat, &reply).await {
                error!("cannot answer chat {chat}: {e}");
            }
        }
        if first && offset < 0 {
            offset = 0;
        }
        first = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        assert_eq!(parse_command("/Status@my_bot"), Some(("status".into(), None)));
        assert_eq!(parse_command("/pause  job now"), Some(("pause".into(), Some("job"))));
        assert_eq!(parse_command("hello"), None);
    }

    #[test]
    fn answers() {
        let app = App::new(crate::core::tests::core("answers"), "key".into());
        let ask = |command, argument| answer(&app, command, argument, &[], 0.0);
        assert!(ask("mute", Some("2h")).contains("1970-01-01 02:00"));
        assert!(ask("mute", Some("99d")).starts_with("Use for example"));
        assert!(ask("pause", Some("job")).contains("paused"));
        assert!(ask("checks", None).contains("job: paused"));
        assert!(ask("resume", Some("nothing")).contains("no check"));
        assert!(ask("mute", None).contains("/status"));
    }
}
