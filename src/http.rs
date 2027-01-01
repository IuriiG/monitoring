//! Receives the signals of jobs. The addresses work like those of healthchecks.io:
//!
//! /ping/KEY/CHECK            success
//! /ping/KEY/CHECK/start      the job has started
//! /ping/KEY/CHECK/fail       the job failed
//! /ping/KEY/CHECK/log        only a note
//! /ping/KEY/CHECK/STATUS     exit status: 0 is success, 1-255 a failure
//!
//! A failure with ?notify=always is also reported if the check is down already. healthchecks.io ignores this.

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, RawQuery, State},
    http::StatusCode,
    routing::get,
};
use subtle::ConstantTimeEq;

use crate::{App, checks::Signal, now};

fn parse_signal(text: &str) -> Option<Signal> {
    match text {
        "" => Some(Signal::Success),
        "start" => Some(Signal::Start),
        "fail" => Some(Signal::Fail),
        "log" => Some(Signal::Log),
        _ if text.bytes().all(|b| b.is_ascii_digit()) => {
            let status: u8 = text.parse().ok()?;
            Some(if status == 0 { Signal::Success } else { Signal::Fail })
        }
        _ => None,
    }
}

fn receive(app: &App, key: &str, name: &str, signal: &str, always: bool, body: &[u8]) -> (StatusCode, &'static str) {
    let right_key = bool::from(key.as_bytes().ct_eq(app.ping_key.as_bytes()));
    let detail = String::from_utf8_lossy(body);
    match parse_signal(signal) {
        Some(signal) if right_key && app.core().ping(name, signal, detail.trim(), always, now()) => {
            app.outbox.notify_one();
            (StatusCode::OK, "OK")
        }
        _ => (StatusCode::NOT_FOUND, "not found"),
    }
}

/// GET also serves HEAD.
pub fn router(app: App) -> Router {
    let plain = |State(app): State<App>, Path((key, name)): Path<(String, String)>, body: Bytes| async move {
        receive(&app, &key, &name, "", false, &body)
    };
    let signalled = |State(app): State<App>,
                     Path((key, name, signal)): Path<(String, String, String)>,
                     RawQuery(query): RawQuery,
                     body: Bytes| async move {
        let always = query.is_some_and(|q| q.split('&').any(|part| part == "notify=always"));
        receive(&app, &key, &name, &signal, always, &body)
    };
    Router::new()
        .route("/ping/{key}/{name}", get(plain).post(plain))
        .route("/ping/{key}/{name}/{signal}", get(signalled).post(signalled))
        .with_state(app.clone())
        .merge(crate::api::router(app))
        .layer(DefaultBodyLimit::max(1024 * 1024))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn signals() {
        for (text, signal) in [("", Signal::Success), ("0", Signal::Success), ("255", Signal::Fail)] {
            assert_eq!(parse_signal(text), Some(signal));
        }
        for text in ["256", "-1", "+1", "x"] {
            assert_eq!(parse_signal(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn requests() {
        let app = App::new(crate::core::tests::core("http"), "secret-key".into());
        let call = async |method: &str, uri: &str, body: &str| {
            let request = Request::builder().method(method).uri(uri).body(Body::from(body.to_owned())).unwrap();
            router(app.clone()).oneshot(request).await.unwrap().status()
        };
        assert_eq!(call("GET", "/ping/secret-key/job", "").await, 200);
        assert_eq!(call("HEAD", "/ping/secret-key/job/start", "").await, 200);
        assert_eq!(call("POST", "/ping/secret-key/job/2", "boom").await, 200);
        assert_eq!(call("GET", "/ping/wrong/job", "").await, 404);
        assert_eq!(call("GET", "/ping/secret-key/other", "").await, 404);
        assert_eq!(call("GET", "/ping/secret-key/job/nonsense", "").await, 404);
        assert_eq!(call("POST", "/ping/secret-key/job/fail", "the same").await, 200);
        assert_eq!(call("POST", "/ping/secret-key/job/fail?x=1&notify=always", "news").await, 200);
        let sent = app.core().pending(now());
        assert!(sent.len() == 2 && sent[0].text.contains("boom") && sent[1].text.contains("news"), "{sent:?}");
    }
}
