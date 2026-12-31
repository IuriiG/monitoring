//! The Telegram side: delivers the queued messages and answers the commands of the allowed chats.
//! The address of a request contains the bot token, so errors are never logged with their address.

use std::{collections::HashSet, time::Duration};

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tracing::{error, warn};

use crate::{App, config::Seconds, core::stamp, metrics, now, views};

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

    /// Sends HTML, in several messages if it is long.
    pub async fn send(&self, chat: i64, html: &str) -> Result<(), String> {
        for page in views::pages(html, 4000) {
            let body = json!({"chat_id": chat, "text": page, "parse_mode": "HTML"});
            match self.call("sendMessage", body, 20).await {
                // A message must arrive even if its formatting is wrong.
                Err(e) if e.contains("parse") => {
                    let text: String = views::plain(&page).chars().take(4000).collect();
                    self.call("sendMessage", json!({"chat_id": chat, "text": text}), 20).await?;
                }
                other => {
                    other?;
                }
            }
        }
        Ok(())
    }

    async fn set_commands(&self) -> Result<(), String> {
        let commands = [
            ("status", "Resources, alerts and services"),
            ("alerts", "What is wrong now, and the limits"),
            ("checks", "All jobs"),
            ("check", "One job: /check NAME"),
            ("history", "Newest alerts and recoveries"),
            ("top", "Processes with the most memory and CPU"),
            ("mute", "Hold alerts: /mute 2h"),
            ("unmute", "Send alerts again"),
            ("pause", "Stop expecting a job: /pause NAME"),
            ("resume", "Expect it again: /resume NAME"),
            ("help", "What this bot can do"),
        ];
        let commands: Vec<Value> = commands.iter().map(|(c, d)| json!({"command": c, "description": d})).collect();
        self.call("setMyCommands", json!({ "commands": commands }), 20).await.map(drop)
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

/// The reply to a command that needs no new reading of the server.
fn answer(app: &App, command: &str, argument: Option<&str>, now: f64) -> String {
    let mut core = app.core();
    match (command, argument) {
        ("checks" | "jobs", filter) => views::checks(&core, filter, now),
        ("check", Some(name)) => views::check(&core, name, now),
        ("alerts", _) => views::alerts(&core, now),
        ("history", _) => views::history(&core, now),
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
                format!("Job <b>{}</b>: {command}d.", views::escape(name))
            } else {
                format!("There is no job named {}. See /checks.", views::escape(name))
            }
        }
        _ => views::help(&core),
    }
}

/// The reply to any command.
async fn reply(app: &App, command: &str, argument: Option<&str>) -> String {
    match command {
        "status" => {
            let config = app.core().config.clone();
            let snapshot = metrics::snapshot(&config).await;
            views::status(&app.core(), &snapshot, now())
        }
        "top" => views::top(&mut metrics::processes().await),
        _ => answer(app, command, argument, now()),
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
    // The list that Telegram shows when a person types "/".
    if let Err(e) = telegram.set_commands().await {
        warn!("cannot set the list of commands: {e}");
    }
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
            let reply = reply(&app, &command, argument).await;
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

    #[tokio::test]
    async fn answers() {
        let app = App::new(crate::core::tests::core("answers"), "key".into());
        let ask = |command, argument| answer(&app, command, argument, 0.0);
        assert!(ask("mute", Some("2h")).contains("1970-01-01 02:00"));
        assert!(ask("mute", Some("99d")).starts_with("Use for example"));
        assert!(ask("pause", Some("job")).contains("paused"));
        assert!(ask("checks", None).contains("⏸ Paused"));
        assert!(ask("check", Some("job")).contains("Every 1h 0m"));
        assert!(ask("resume", Some("<x>")).contains("&lt;x&gt;"));
        assert!(ask("check", None).contains("/status"));
        assert!(reply(&app, "status", None).await.contains("Memory"));
        assert!(reply(&app, "top", None).await.contains("Most memory"));
    }
}
