//! The REST API. `/api/v3/checks/` works like the management API of healthchecks.io, so a program made for
//! it needs another address and key only. `/api/v1/` gives the state of the server and sends messages.
//! Every request needs the header `X-Api-Key`.

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, SecondsFormat};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::{
    App,
    checks::{self, Status},
    config::{Check, Seconds, valid_name},
    core::{ApiCheck, Core, PutError},
    metrics, now,
    views::{escape, plain},
};

type Failure = (StatusCode, Json<Value>);

fn failure(status: StatusCode, text: impl Into<String>) -> Failure {
    (status, Json(json!({"error": text.into()})))
}

fn not_found() -> Failure {
    failure(StatusCode::NOT_FOUND, "there is no such check")
}

fn date(seconds: Option<f64>) -> Option<String> {
    DateTime::from_timestamp(seconds? as i64, 0).map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// One check in the form that healthchecks.io uses. Its identifier is the slug.
fn describe(core: &Core, ping_key: &str, check: &Check, now: f64) -> Value {
    let name = &check.name;
    let state = core.check_state(name);
    let api = core.api_check(name);
    let status = match checks::describe(&state, now) {
        "late" => "grace",
        "running" if state.status == Status::New => "new",
        "running" => "up",
        other => other,
    };
    let base = core.config.base_url();
    let url = format!("{base}/api/v3/checks/{name}");
    let mut value = json!({
        "name": api.map(|a| a.title.as_str()).filter(|t| !t.is_empty()).unwrap_or(name),
        "slug": name,
        "tags": api.map_or("", |a| &a.tags),
        "desc": api.map_or("", |a| &a.desc),
        "grace": check.grace.0,
        "expect_first": check.expect_first,
        "n_pings": state.n_pings,
        "status": status,
        "started": state.started.is_some(),
        "last_ping": date(state.last_ping),
        "next_ping": date(state.due),
        "ping_url": format!("{base}/ping/{ping_key}/{name}"),
        "update_url": url,
        "pause_url": format!("{url}/pause"),
        "resume_url": format!("{url}/resume"),
        "source": if api.is_some() { "api" } else { "config" },
    });
    match &check.cron {
        Some(cron) => {
            value["schedule"] = json!(cron);
            value["tz"] = json!(check.timezone);
        }
        None => value["timeout"] = json!(check.period.unwrap_or_default().0),
    }
    value
}

/// The fields of healthchecks.io that have a meaning here. Others, such as `channels`, are accepted
/// and ignored.
#[derive(Debug, Default, Deserialize)]
struct Fields {
    name: Option<String>,
    slug: Option<String>,
    tags: Option<String>,
    desc: Option<String>,
    timeout: Option<u64>,
    grace: Option<u64>,
    schedule: Option<String>,
    tz: Option<String>,
    /// Not in healthchecks.io: the first signal must come in time as well.
    expect_first: Option<bool>,
    #[serde(default)]
    unique: Vec<String>,
}

fn slug_of(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let words: Vec<&str> = slug.split('-').filter(|w| !w.is_empty()).collect();
    words.join("-").chars().take(64).collect()
}

/// Takes over the given fields. A check without `schedule` runs every `timeout` seconds.
fn apply(target: &mut ApiCheck, fields: &Fields) -> Result<(), Failure> {
    let invalid = |text: &str| failure(StatusCode::BAD_REQUEST, text);
    for (given, limit) in [(&fields.name, 100), (&fields.tags, 500), (&fields.desc, 1000)] {
        if given.as_ref().is_some_and(|t| t.len() > limit) {
            return Err(invalid("name, tags or desc is too long"));
        }
    }
    // The limits of healthchecks.io: one minute to one year.
    if [fields.timeout, fields.grace].iter().flatten().any(|s| !(60..=31_536_000).contains(s)) {
        return Err(invalid("timeout and grace must be between 60 and 31536000 seconds"));
    }
    if let Some(name) = &fields.name {
        target.title.clone_from(name);
    }
    if let Some(tags) = &fields.tags {
        target.tags.clone_from(tags);
    }
    if let Some(desc) = &fields.desc {
        target.desc.clone_from(desc);
    }
    if let Some(grace) = fields.grace {
        target.check.grace = Seconds(grace);
    }
    if let Some(expect_first) = fields.expect_first {
        target.check.expect_first = expect_first;
    }
    if let Some(tz) = &fields.tz {
        target.check.timezone.clone_from(tz);
    }
    if let Some(timeout) = fields.timeout {
        target.check.period = Some(Seconds(timeout));
        target.check.cron = None;
    }
    if let Some(schedule) = &fields.schedule {
        target.check.cron = Some(schedule.clone());
        target.check.period = None;
    }
    Ok(())
}

fn store(core: &mut Core, check: ApiCheck) -> Result<(), Failure> {
    core.put_check(check, now()).map_err(|e| match e {
        PutError::Invalid(text) => failure(StatusCode::BAD_REQUEST, text),
        PutError::InConfiguration => {
            failure(StatusCode::FORBIDDEN, "this check is in the configuration file: change it there")
        }
    })
}

/// Creates a check. With `unique`, a check with the same slug is changed instead (status 200, not 201).
async fn create(State(app): State<App>, Json(fields): Json<Fields>) -> Result<Response, Failure> {
    let slug = match (&fields.slug, &fields.name) {
        (Some(slug), _) => slug.clone(),
        (None, Some(name)) => slug_of(name),
        (None, None) => return Err(failure(StatusCode::BAD_REQUEST, "give a slug or a name")),
    };
    if !valid_name(&slug) {
        return Err(failure(StatusCode::BAD_REQUEST, "slug: use 1 to 64 letters, digits, '-' or '_'"));
    }
    let mut core = app.core();
    let exists = core.find_check(&slug).is_some();
    if exists && fields.unique.is_empty() {
        return Err(failure(StatusCode::CONFLICT, "a check with this slug exists: send \"unique\": [\"slug\"]"));
    }
    let in_file = core.config.checks.iter().any(|c| c.name == slug);
    if !in_file {
        let mut check = core.api_check(&slug).cloned().unwrap_or_else(|| ApiCheck {
            check: Check {
                name: slug.clone(),
                period: Some(Seconds(86400)),
                cron: None,
                timezone: "UTC".into(),
                grace: Seconds(3600),
                expect_first: false,
            },
            title: String::new(),
            tags: String::new(),
            desc: String::new(),
        });
        apply(&mut check, &fields)?;
        store(&mut core, check)?;
    }
    // A check of the file is returned as it is, so that a program still gets its ping address.
    let check = core.find_check(&slug).ok_or_else(not_found)?;
    let status = if exists { StatusCode::OK } else { StatusCode::CREATED };
    Ok((status, Json(describe(&core, &app.ping_key, check, now()))).into_response())
}

async fn update(
    State(app): State<App>,
    Path(slug): Path<String>,
    Json(fields): Json<Fields>,
) -> Result<Json<Value>, Failure> {
    let mut core = app.core();
    let Some(mut check) = core.api_check(&slug).cloned() else {
        return Err(match core.find_check(&slug) {
            Some(_) => failure(StatusCode::FORBIDDEN, "this check is in the configuration file: change it there"),
            None => not_found(),
        });
    };
    apply(&mut check, &fields)?;
    store(&mut core, check)?;
    let check = core.find_check(&slug).ok_or_else(not_found)?;
    Ok(Json(describe(&core, &app.ping_key, check, now())))
}

async fn list(State(app): State<App>) -> Json<Value> {
    let core = app.core();
    let all: Vec<Value> = core.all_checks().map(|c| describe(&core, &app.ping_key, c, now())).collect();
    Json(json!({"checks": all}))
}

async fn one(State(app): State<App>, Path(slug): Path<String>) -> Result<Json<Value>, Failure> {
    let core = app.core();
    let check = core.find_check(&slug).ok_or_else(not_found)?;
    Ok(Json(describe(&core, &app.ping_key, check, now())))
}

async fn delete(State(app): State<App>, Path(slug): Path<String>) -> Result<Json<Value>, Failure> {
    let mut core = app.core();
    let check = core.find_check(&slug).ok_or_else(not_found)?;
    let value = describe(&core, &app.ping_key, check, now());
    if !core.delete_check(&slug) {
        return Err(failure(StatusCode::FORBIDDEN, "this check is in the configuration file: remove it there"));
    }
    Ok(Json(value))
}

fn set_paused(app: &App, slug: &str, paused: bool) -> Result<Json<Value>, Failure> {
    let mut core = app.core();
    if !core.set_paused(slug, paused, now()) {
        return Err(not_found());
    }
    let check = core.find_check(slug).ok_or_else(not_found)?;
    Ok(Json(describe(&core, &app.ping_key, check, now())))
}

async fn pause(State(app): State<App>, Path(slug): Path<String>) -> Result<Json<Value>, Failure> {
    set_paused(&app, &slug, true)
}

async fn resume(State(app): State<App>, Path(slug): Path<String>) -> Result<Json<Value>, Failure> {
    set_paused(&app, &slug, false)
}

async fn pings(State(app): State<App>, Path(slug): Path<String>) -> Result<Json<Value>, Failure> {
    let core = app.core();
    core.find_check(&slug).ok_or_else(not_found)?;
    let state = core.check_state(&slug);
    let first = state.n_pings - state.log.len() as u64;
    let pings: Vec<Value> = state
        .log
        .iter()
        .enumerate()
        .rev()
        .map(|(i, p)| json!({"type": p.signal, "date": date(Some(p.at)), "n": first + i as u64 + 1}))
        .collect();
    Ok(Json(json!({"pings": pings})))
}

/// The resources, the active alerts and the newest events.
async fn status(State(app): State<App>) -> Json<Value> {
    let config = app.core().config.clone();
    let snapshot = metrics::snapshot(&config).await;
    let core = app.core();
    let now = now();
    let alerts: Vec<String> = crate::views::active_alerts(&core, now).iter().map(|a| plain(a)).collect();
    let services: Vec<Value> =
        config.services.iter().map(|u| json!({"name": u, "state": core.service_state(u)})).collect();
    let events: Vec<Value> =
        core.history().iter().rev().map(|e| json!({"date": date(Some(e.at)), "text": plain(&e.text)})).collect();
    Json(json!({
        "server": config.server_name,
        "time": date(Some(now)),
        "resources": snapshot,
        "services": services,
        "alerts": alerts,
        "events": events,
        "muted_until": date(core.muted_until(now)),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Notice {
    title: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    level: Level,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Level {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

/// Sends a message of another program to the chats.
async fn notify(State(app): State<App>, Json(notice): Json<Notice>) -> Result<Json<Value>, Failure> {
    if notice.title.trim().is_empty() || notice.title.len() > 200 || notice.message.len() > 3000 {
        return Err(failure(StatusCode::BAD_REQUEST, "title: 1 to 200 bytes, message: at most 3000"));
    }
    let icon = match notice.level {
        Level::Info => "ℹ️",
        Level::Success => "✅",
        Level::Warning => "⚠️",
        Level::Error => "🔴",
    };
    // One line, so that the bold text is never cut.
    let title = notice.title.trim().replace(char::is_control, " ");
    let mut text = format!("{icon} <b>{}</b>", escape(&title));
    if !notice.message.is_empty() {
        text += &format!("\n{}", escape(&notice.message));
    }
    if !app.core().message(&text, now()) {
        return Err(failure(StatusCode::TOO_MANY_REQUESTS, "too many messages are waiting to be sent"));
    }
    app.outbox.notify_one();
    Ok(Json(json!({"queued": true})))
}

async fn authorize(State(app): State<App>, request: Request, next: Next) -> Response {
    let given = request.headers().get("x-api-key").map(|v| v.as_bytes());
    let right = match (given, &app.api_key) {
        (Some(given), Some(key)) => bool::from(given.ct_eq(key.as_bytes())),
        _ => false,
    };
    if !right {
        return failure(StatusCode::UNAUTHORIZED, "wrong or missing X-Api-Key").into_response();
    }
    let response = next.run(request).await;
    app.outbox.notify_one(); // a change may have caused a message
    response
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/api/v3/checks/", get(list).post(create))
        .route("/api/v3/checks/{slug}", get(one).post(update).delete(delete))
        .route("/api/v3/checks/{slug}/pause", post(pause))
        .route("/api/v3/checks/{slug}/resume", post(resume))
        .route("/api/v3/checks/{slug}/pings/", get(pings))
        .route("/api/v1/status", get(status))
        .route("/api/v1/notify", post(notify))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    use super::*;

    async fn call(app: &App, method: &str, uri: &str, key: &str, body: &str) -> (u16, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-api-key", key)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = crate::http::router(app.clone()).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn create_ping_read_and_delete_like_healthchecks() {
        let mut app = App::new(crate::core::tests::core("api"), "ping-key".into());
        app.api_key = Some("api-key".into());
        // The request that a healthchecks.io client sends.
        let body = r#"{"name": "tracker-load", "slug": "tracker-load", "timeout": 86400, "grace": 21600,
                       "channels": "*", "unique": ["slug"]}"#;
        let (status, check) = call(&app, "POST", "/api/v3/checks/", "api-key", body).await;
        assert_eq!((status, &check["status"]), (201, &json!("new")), "{check}");
        assert_eq!(check["next_ping"], Value::Null);
        assert_eq!(check["ping_url"], "http://127.0.0.1:8085/ping/ping-key/tracker-load");
        assert_eq!(call(&app, "POST", "/api/v3/checks/", "api-key", body).await.0, 200);
        let again = r#"{"slug": "tracker-load"}"#;
        assert_eq!(call(&app, "POST", "/api/v3/checks/", "api-key", again).await.0, 409);

        assert_eq!(call(&app, "GET", "/ping/ping-key/tracker-load", "", "").await.0, 200);
        let (_, check) = call(&app, "GET", "/api/v3/checks/tracker-load", "api-key", "").await;
        assert_eq!((&check["status"], &check["n_pings"], &check["timeout"]), (&json!("up"), &json!(1), &json!(86400)));
        let (_, pings) = call(&app, "GET", "/api/v3/checks/tracker-load/pings/", "api-key", "").await;
        assert_eq!(pings["pings"][0]["type"], "success");

        let first = r#"{"slug": "import", "timeout": 86400, "expect_first": true}"#;
        let (_, check) = call(&app, "POST", "/api/v3/checks/", "api-key", first).await;
        assert!(check["expect_first"] == true && check["next_ping"].is_string(), "{check}");

        let cron = r#"{"schedule": "0 3 * * *", "tz": "Europe/Nicosia"}"#;
        let (_, check) = call(&app, "POST", "/api/v3/checks/tracker-load", "api-key", cron).await;
        assert_eq!((&check["schedule"], &check["timeout"]), (&json!("0 3 * * *"), &Value::Null));
        let (_, check) = call(&app, "POST", "/api/v3/checks/tracker-load/pause", "api-key", "").await;
        assert_eq!(check["status"], "paused");
        let (_, all) = call(&app, "GET", "/api/v3/checks/", "api-key", "").await;
        assert_eq!(all["checks"].as_array().unwrap().len(), 3);
        assert_eq!(call(&app, "DELETE", "/api/v3/checks/tracker-load", "api-key", "").await.0, 200);
        assert_eq!(call(&app, "DELETE", "/api/v3/checks/job", "api-key", "").await.0, 403);
    }

    #[tokio::test]
    async fn status_notify_and_refusals() {
        let mut app = App::new(crate::core::tests::core("apistatus"), "ping-key".into());
        assert_eq!(call(&app, "GET", "/api/v1/status", "", "").await.0, 401); // no key set: closed
        app.api_key = Some("api-key".into());
        assert_eq!(call(&app, "GET", "/api/v1/status", "ping-key", "").await.0, 401);
        let (status, value) = call(&app, "GET", "/api/v1/status", "api-key", "").await;
        assert_eq!(status, 200);
        assert!(value["resources"]["memory"]["total_bytes"].as_u64().unwrap() > 0, "{value}");
        let notice = r#"{"title": "New\n<list>", "message": "3 rows", "level": "warning"}"#;
        assert_eq!(call(&app, "POST", "/api/v1/notify", "api-key", notice).await.0, 200);
        assert!(app.core().pending(now())[0].text.contains("⚠️ <b>New &lt;list&gt;</b>\n3 rows"));
        for bad in [r#"{"title": ""}"#, r#"{"title": "a", "level": "loud"}"#, "not json"] {
            assert!(call(&app, "POST", "/api/v1/notify", "api-key", bad).await.0 >= 400, "{bad}");
        }
        let long = format!(r#"{{"slug": "a", "schedule": "{}* * * * *"}}"#, "1,".repeat(100));
        assert_eq!(call(&app, "POST", "/api/v3/checks/", "api-key", &long).await.0, 400);
        let short = r#"{"slug": "a", "timeout": 1}"#;
        assert_eq!(call(&app, "POST", "/api/v3/checks/", "api-key", short).await.0, 400);
    }
}
