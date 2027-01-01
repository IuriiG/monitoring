//! A small resource monitor with alerts by Telegram.

mod api;
mod checks;
mod config;
mod core;
mod http;
mod metrics;
mod rules;
mod telegram;
mod views;

use std::{
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::{Parser, ValueEnum};
use reqwest::Client;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::Notify,
    time::{MissedTickBehavior, interval_at},
};
use tracing::{info, warn};

use crate::{config::Config, core::Core, telegram::Telegram};

#[derive(Parser)]
#[command(version, about)]
struct Arguments {
    command: Task,
    #[arg(short, long, default_value = "/etc/resource-monitor/config.yaml")]
    config: PathBuf,
    /// Read when a secret is not in the environment.
    #[arg(long, default_value = "/etc/resource-monitor/secrets.env")]
    secrets: PathBuf,
}

#[derive(Clone, Copy, ValueEnum)]
enum Task {
    Run,
    CheckConfig,
    Status,
    Urls,
    ChatId,
    CheckToken,
    TestMessage,
}

/// What the tasks of the service share. The lock is never held while waiting for something.
#[derive(Clone)]
pub struct App {
    core: Arc<Mutex<Core>>,
    pub outbox: Arc<Notify>,
    pub ping_key: Arc<str>,
    /// Without it the REST API is closed.
    pub api_key: Option<Arc<str>>,
}

impl App {
    pub fn new(core: Core, ping_key: String) -> Self {
        Self { core: Arc::new(Mutex::new(core)), outbox: Arc::default(), ping_key: ping_key.into(), api_key: None }
    }

    pub fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

fn secret(arguments: &Arguments, name: &str) -> Result<String, String> {
    if let Ok(value) = std::env::var(name)
        && !value.trim().is_empty()
    {
        return Ok(value.trim().into());
    }
    let file = std::fs::read_to_string(&arguments.secrets).unwrap_or_default();
    file.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, value)| key.trim() == name && !value.trim().is_empty())
        .map(|(_, value)| value.trim().into())
        .ok_or_else(|| format!("{name} is not set, neither in the environment nor in {}", arguments.secrets.display()))
}

fn ping_key(arguments: &Arguments) -> Result<String, String> {
    let key = secret(arguments, "PING_KEY")?;
    if key.len() < 16 || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("PING_KEY must be at least 16 letters, digits, '-' or '_'".into());
    }
    Ok(key)
}

fn client() -> Result<Client, String> {
    Client::builder().timeout(Duration::from_secs(15)).build().map_err(|e| e.to_string())
}

fn telegram(arguments: &Arguments) -> Result<Telegram, String> {
    let token = secret(arguments, "TELEGRAM_BOT_TOKEN")?;
    Ok(Telegram::new(client()?, &token))
}

async fn serve(config: Arc<Config>, arguments: &Arguments) -> Result<(), String> {
    let telegram = telegram(arguments)?;
    let key = ping_key(arguments)?;
    let watchdog = client()?;
    let watchdog_url = secret(arguments, "WATCHDOG_URL").ok();
    let address = (config.http.listen, config.http.port);
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|e| format!("cannot listen on {}:{}: {e}", address.0, address.1))?;
    info!("listening on {}:{}", address.0, address.1);

    let mut core = Core::open(config.clone(), now())?;
    if let Ok(booted) = sysinfo::System::boot_time() {
        core.boot(booted, now());
    }
    let mut app = App::new(core, key);
    match secret(arguments, "API_KEY") {
        Ok(api_key) if api_key.len() >= 16 => app.api_key = Some(api_key.into()),
        Ok(_) => return Err("API_KEY must be at least 16 characters".into()),
        Err(_) => info!("the REST API is closed: no API_KEY"),
    }

    tokio::spawn(telegram::deliver(app.clone(), telegram.clone()));
    if config.telegram.commands {
        tokio::spawn(telegram::listen(app.clone(), telegram));
    }
    let server = axum::serve(listener, http::router(app.clone()));
    tokio::spawn(async move { server.await });

    let mut terminate = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    let mut sampler = metrics::Sampler::new()?;
    let period = Duration::from_secs(config.interval.0);
    let mut ticks = interval_at(tokio::time::Instant::now() + period, period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            _ = terminate.recv() => return Ok(()),
            _ = interrupt.recv() => return Ok(()),
        }
        let values = sampler.sample(&config.thresholds);
        let services = metrics::service_states(&config.services).await;
        {
            let mut core = app.core();
            core.measure(&values, now());
            core.services(&services, now());
            core.expire(now());
        }
        if app.core().report_due(now()) {
            let snapshot = metrics::snapshot(&config).await;
            let mut core = app.core();
            let report = views::status(&core, &snapshot, now());
            core.send(&report, now());
        }
        app.outbox.notify_one();
        // Tells an outside service that the monitor is alive, because it cannot report its own death.
        // If alerts reach nobody, this signal stops too, and the outside service says so.
        if app.core().is_stuck(now()) {
            warn!("no signal to the watchdog: messages have been waiting for more than 10 minutes");
        } else if let Some(url) = &watchdog_url {
            let answer = watchdog.get(url).send().await.and_then(|r| r.error_for_status());
            if let Err(e) = answer {
                warn!("watchdog signal failed: {}", e.without_url()); // the address is a secret
            }
        }
    }
}

async fn run(arguments: Arguments) -> Result<(), String> {
    if let Task::CheckToken = arguments.command {
        return telegram(&arguments)?.check_token().await.map_err(|e| format!("Telegram refuses the token: {e}"));
    }
    if let Task::ChatId = arguments.command {
        // Needed before there is a configuration.
        let updates = telegram(&arguments)?.updates(0, 0).await?;
        let mut seen = std::collections::HashSet::new();
        for chat in updates.into_iter().filter_map(|u| u.message).map(|m| m.chat) {
            if seen.insert(chat.id) {
                println!("{} {} {}", chat.id, chat.kind, chat.username.or(chat.title).unwrap_or_default());
            }
        }
        if seen.is_empty() {
            println!("No messages found. Send /start to your bot in Telegram, then run this again.");
        }
        return Ok(());
    }
    let path = &arguments.config;
    let config = Arc::new(Config::load(path).map_err(|e| format!("{}: {e}", path.display()))?);
    match arguments.command {
        Task::CheckConfig => {
            for rule in &config.thresholds {
                if let Some(p) = &rule.path
                    && !std::path::Path::new(p).exists()
                {
                    return Err(format!("{}: {}: there is no {p}", path.display(), rule.name));
                }
            }
            println!(
                "OK: {} thresholds, {} services, {} checks",
                config.thresholds.len(),
                config.services.len(),
                config.checks.len()
            );
        }
        Task::Status => {
            let snapshot = metrics::snapshot(&config).await;
            println!("{}", serde_json::to_string_pretty(&snapshot).map_err(|e| e.to_string())?);
        }
        Task::Urls => {
            let key = ping_key(&arguments)?;
            for check in &config.checks {
                println!("{}: {}/ping/{key}/{}", check.name, config.base_url(), check.name);
            }
        }
        Task::TestMessage => {
            let telegram = telegram(&arguments)?;
            for &chat in &config.telegram.chat_ids {
                telegram.send(chat, &format!("Test message from {}", config.server_name)).await?;
                println!("sent to {chat}");
            }
        }
        Task::Run => serve(config, &arguments).await?,
        Task::ChatId | Task::CheckToken => unreachable!(),
    }
    Ok(())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt().with_target(false).without_time().with_ansi(false).init();
    let arguments = Arguments::parse();
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
        .and_then(|runtime| runtime.block_on(run(arguments)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ERROR: {e}");
            ExitCode::FAILURE
        }
    }
}
