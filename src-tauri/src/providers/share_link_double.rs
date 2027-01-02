//! The server double of the share link tests: what a service answers for a
//! link is a closure over the shapes measured live on 2027-01-01, and every
//! call is recorded, so a test can say which link was removed and which was
//! left alone.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::ShareLinkOptions;
use axum::response::IntoResponse;
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub(super) const PASSWORD: &str = "share-pass-4711";

/// An answer that breaks off after its first byte.
pub(super) const CUT: &str = "cut";

/// Each call as `METHOD path`, without its query.
pub(super) type Calls = Arc<Mutex<Vec<String>>>;

/// A week, a password and the access given.
pub(super) fn restricted(permissions: Option<&str>) -> ShareLinkOptions {
    ShareLinkOptions {
        expires_in_secs: Some(7 * 86_400),
        password: Some(PASSWORD.to_string()),
        permissions: permissions.map(str::to_string),
    }
}

/// The base URL of a server that answers `answer(method, path and query,
/// body sent)`.
pub(super) async fn serve(
    answer: impl FnMut(&str, &str, &Value) -> (u16, String) + Send + 'static,
) -> (String, Calls) {
    let calls = Calls::default();
    let state = Arc::new((Mutex::new(answer), Arc::clone(&calls)));
    let app =
        axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
            let state = Arc::clone(&state);
            async move {
                let method = req.method().as_str().to_string();
                let uri = req.uri().clone();
                let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                    .await
                    .unwrap();
                let sent = serde_json::from_slice(&body).unwrap_or_default();
                let (answer, calls) = &*state;
                calls
                    .lock()
                    .unwrap()
                    .push(format!("{method} {}", uri.path()));
                let asked = uri.path_and_query().map_or("", |asked| asked.as_str());
                let (status, text) = (answer.lock().unwrap())(&method, asked, &sent);
                let status = axum::http::StatusCode::from_u16(status).unwrap();
                if text == CUT {
                    let start = futures_util::stream::iter([Ok("{")]);
                    let end = futures_util::stream::once(async {
                        // After the client has read the status.
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        Err(std::io::Error::other("cut"))
                    });
                    let body = futures_util::StreamExt::chain(start, end);
                    return (status, axum::body::Body::from_stream(body)).into_response();
                }
                (status, text).into_response()
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    (format!("http://{addr}"), calls)
}

/// How often `call` was made.
pub(super) fn count(calls: &Calls, call: &str) -> usize {
    let calls = calls.lock().unwrap();
    calls.iter().filter(|made| *made == call).count()
}

/// An error that says what the link lacks and never what opens it.
#[track_caller]
pub(super) fn refused_for<T: std::fmt::Debug>(
    outcome: Result<T, super::ProviderError>,
    lacking: &str,
) -> String {
    let refused = outcome.expect_err(lacking).to_string();
    assert!(refused.contains(lacking), "{lacking}: {refused}");
    for secret in [PASSWORD, "SecretKey"] {
        assert!(!refused.contains(secret), "{refused}");
    }
    refused
}
