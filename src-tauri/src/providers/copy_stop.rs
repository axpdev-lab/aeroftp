// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The Stop of the server-side copy the current task is running.
//!
//! A copy waits in places that know nothing of it: the shared retry of a
//! refused request, a renewed login, an id lookup. [`stoppable`] marks the
//! task as running a copy, so those places can see its Stop before they send
//! the next write. Outside a copy every function here is inert, so ordinary
//! transfers behave as before.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::{ProviderError, ServerCopyObserver};

/// How often a waiting copy looks at its Stop.
const STOP_CHECK: Duration = Duration::from_millis(100);

#[derive(Default)]
struct CopyStop {
    requested: AtomicBool,
    /// A refused request was not sent again because of the Stop: the error
    /// the copy ends with is that Stop.
    refusal_kept: AtomicBool,
}

tokio::task_local! {
    static COPY_STOP: Arc<CopyStop>;
}

fn current() -> Option<Arc<CopyStop>> {
    COPY_STOP.try_with(Arc::clone).ok()
}

/// Run `copy`, letting everything it awaits see a Stop asked of `observer`.
/// The Stop does not interrupt `copy`: a request already sent is waited for.
/// It ends as `Cancelled` when a refused request was not repeated for it. A
/// partial copy stays one, as it says what was left at the destination.
pub async fn stoppable<T>(
    observer: &dyn ServerCopyObserver,
    copy: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    let stop = Arc::new(CopyStop::default());
    let mut copy = std::pin::pin!(COPY_STOP.scope(Arc::clone(&stop), copy));
    let mut check = tokio::time::interval(STOP_CHECK);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let outcome = std::future::poll_fn(|cx| {
        // Read at every poll, so code that resumes after a wait sees a Stop
        // pressed during it; the ticks keep the polls coming.
        while check.poll_tick(cx).is_ready() {}
        if observer.should_stop() {
            stop.requested.store(true, Ordering::SeqCst);
        }
        copy.as_mut().poll(cx)
    })
    .await;
    match outcome {
        Err(error)
            if stop.refusal_kept.load(Ordering::SeqCst)
                && !matches!(error, ProviderError::PartialCopy(_)) =>
        {
            Err(ProviderError::Cancelled)
        }
        other => other,
    }
}

/// Whether the copy this task runs was asked to stop.
pub fn stop_requested() -> bool {
    current().is_some_and(|stop| stop.requested.load(Ordering::SeqCst))
}

/// Ends with `Cancelled` when the copy this task runs was asked to stop.
/// Called right before a write that comes after a wait.
pub fn stop_if_requested() -> Result<(), ProviderError> {
    if stop_requested() {
        return Err(ProviderError::Cancelled);
    }
    Ok(())
}

/// Run a step that must complete once the copy wrote something (naming the
/// copy, removing what it left half done): it does not see the Stop.
pub async fn finish_anyway<T>(step: impl Future<Output = T>) -> T {
    COPY_STOP.scope(Arc::default(), step).await
}

/// `part`, to be spawned on another task as a piece of the current copy.
pub fn carried<T>(part: impl Future<Output = T>) -> impl Future<Output = T> {
    carrier().carry(part)
}

/// The Stop of the copy this task runs, to hand to code that makes its pieces
/// on other tasks. Outside a copy it changes nothing.
pub fn carrier() -> Carrier {
    Carrier(current())
}

/// See [`carrier`].
pub struct Carrier(Option<Arc<CopyStop>>);

impl Carrier {
    /// `part` as a piece of the copy this was taken from.
    pub fn carry<T>(&self, part: impl Future<Output = T>) -> impl Future<Output = T> {
        let stop = self.0.clone();
        async move {
            match stop {
                Some(stop) => COPY_STOP.scope(stop, part).await,
                None => part.await,
            }
        }
    }
}

/// Ends once the user asked `observer` to stop, for a `select!` against a
/// wait that can be dropped.
pub async fn stop_asked(observer: &dyn ServerCopyObserver) {
    while !observer.should_stop() {
        tokio::time::sleep(STOP_CHECK).await;
    }
}

/// Marks the answer of a refused request that a Stop kept from being sent
/// again.
#[derive(Clone)]
struct RefusalKept;

/// Whether the current task runs a copy, whose refused answers are kept while
/// it waits to repeat them.
pub(crate) fn in_copy() -> bool {
    current().is_some()
}

/// Wait `delay` before a refused request is sent again, or less when the copy
/// is asked to stop: then the answer is true, and it must not be sent.
pub(super) async fn stopped_during(delay: Duration) -> bool {
    if !in_copy() {
        tokio::time::sleep(delay).await;
        return false;
    }
    let asked = async {
        while !stop_requested() {
            tokio::time::sleep(STOP_CHECK).await;
        }
    };
    tokio::select! {
        biased;
        () = asked => true,
        () = tokio::time::sleep(delay) => stop_requested(),
    }
}

/// Hand back the refusal of a request the Stop kept from being repeated.
pub(super) fn keep_refusal(
    mut refusal: Result<reqwest::Response, reqwest::Error>,
) -> Result<reqwest::Response, reqwest::Error> {
    if let Some(stop) = current() {
        stop.refusal_kept.store(true, Ordering::SeqCst);
    }
    if let Ok(response) = &mut refusal {
        response.extensions_mut().insert(RefusalKept);
    }
    refusal
}

/// `Cancelled` when `sent` is a refusal [`keep_refusal`] handed back. Called
/// where a provider that copies object by object maps its answers, so that
/// the walk sees a Stop and not a failed object.
pub(super) fn refusal_kept(
    sent: &Result<reqwest::Response, reqwest::Error>,
) -> Result<(), ProviderError> {
    let kept = match sent {
        Ok(response) => response.extensions().get::<RefusalKept>().is_some(),
        Err(error) => error.is_connect() && stop_requested(),
    };
    if kept {
        return Err(ProviderError::Cancelled);
    }
    Ok(())
}

/// An HTTP double of a provider under a copy, which presses Stop by itself.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use axum::response::{IntoResponse, Response};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct Seen {
        requests: Mutex<Vec<String>>,
        stop_on: Mutex<Option<&'static str>>,
        stop: AtomicBool,
        pub(crate) continues: AtomicUsize,
    }

    impl ServerCopyObserver for Seen {
        fn planned(&self, _: u64, _: Option<u64>) {}
        fn object_done(&self, _: &str, _: Option<u64>) {}
        fn should_stop(&self) -> bool {
            self.stop.load(Ordering::SeqCst)
        }
        fn server_job_continues(&self) {
            self.continues.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Seen {
        /// Press Stop now.
        pub(crate) fn press_stop(&self) {
            self.stop.store(true, Ordering::SeqCst);
        }

        /// Press Stop while the server answers a request containing `part`,
        /// or never. Forgets an earlier Stop and the requests so far.
        pub(crate) fn stop_on(&self, part: Option<&'static str>) {
            *self.stop_on.lock().unwrap() = part;
            self.stop.store(false, Ordering::SeqCst);
            self.requests.lock().unwrap().clear();
        }

        /// How many requests contained `part`.
        pub(crate) fn count(&self, part: &str) -> usize {
            let requests = self.requests.lock().unwrap();
            requests.iter().filter(|r| r.contains(part)).count()
        }
    }

    pub(crate) fn reply(status: u16, body: impl Into<String>) -> Response {
        let status = axum::http::StatusCode::from_u16(status).unwrap();
        (status, body.into()).into_response()
    }

    /// Serve `answer(request, nth)`, where `request` is
    /// "METHOD /path?query body" and `nth` counts the equal ones from 1.
    pub(crate) async fn serve(
        answer: impl Fn(&str, usize) -> Response + Send + Sync + 'static,
    ) -> (String, Arc<Seen>) {
        let seen = Arc::new(Seen::default());
        let (log, answer) = (Arc::clone(&seen), Arc::new(answer));
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (log, answer) = (Arc::clone(&log), Arc::clone(&answer));
                async move {
                    let (method, uri) = (req.method().clone(), req.uri().clone());
                    let body = axum::body::to_bytes(req.into_body(), 1 << 24)
                        .await
                        .unwrap();
                    let line = format!("{method} {uri} {}", String::from_utf8_lossy(&body));
                    let nth = {
                        let mut requests = log.requests.lock().unwrap();
                        requests.push(line.clone());
                        requests.iter().filter(|r| **r == line).count()
                    };
                    if log
                        .stop_on
                        .lock()
                        .unwrap()
                        .is_some_and(|part| line.contains(part))
                    {
                        log.press_stop();
                    }
                    answer(&line, nth)
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        (base, seen)
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{reply, serve};
    use super::*;
    use crate::providers::http_retry::{send_with_retry_replayable, HttpRetryConfig};
    use std::sync::atomic::AtomicU32;

    async fn post(url: &str) -> Result<u16, ProviderError> {
        let client = reqwest::Client::new();
        let sent =
            send_with_retry_replayable(&client, || client.post(url), &HttpRetryConfig::default())
                .await;
        refusal_kept(&sent)?;
        sent.map(|r| r.status().as_u16())
            .map_err(|e| ProviderError::NetworkError(e.to_string()))
    }

    /// A write refused with 429 is not sent again once Stop is pressed, and
    /// the Stop does not wait for the delay the server asked for.
    #[tokio::test]
    async fn a_stop_ends_the_wait_of_a_refused_write() {
        let (base, seen) = serve(|_, nth| {
            let mut answer = reply(if nth == 1 { 429 } else { 200 }, "");
            answer
                .headers_mut()
                .insert("retry-after", axum::http::HeaderValue::from_static("20"));
            answer
        })
        .await;
        seen.stop_on(Some("POST"));
        let started = std::time::Instant::now();
        let outcome = stoppable(seen.as_ref(), post(&base)).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(seen.count("POST"), 1);
    }

    /// Without a Stop, and in a step that must complete, a refused write is
    /// still repeated.
    #[tokio::test]
    async fn a_refused_write_is_repeated_without_a_stop_or_in_a_final_step() {
        let (base, seen) = serve(|_, nth| reply(if nth == 1 { 429 } else { 200 }, "")).await;
        seen.stop_on(None);
        assert_eq!(stoppable(seen.as_ref(), post(&base)).await.unwrap(), 200);
        assert_eq!(seen.count("POST"), 2);
        seen.stop_on(Some("POST"));
        assert_eq!(
            stoppable(seen.as_ref(), finish_anyway(post(&base)))
                .await
                .unwrap(),
            200
        );
        assert_eq!(seen.count("POST"), 2);
    }

    /// Outside a copy nothing here applies: an ordinary transfer waits and
    /// repeats as before.
    #[tokio::test]
    async fn outside_a_copy_a_refused_write_is_repeated() {
        let (base, seen) = serve(|_, nth| reply(if nth == 1 { 429 } else { 200 }, "")).await;
        seen.stop_on(Some("POST"));
        assert_eq!(post(&base).await.unwrap(), 200);
        assert_eq!(seen.count("POST"), 2);
        assert!(!stop_requested());
    }

    /// A piece of the copy on a task of its own sees the same Stop.
    #[tokio::test]
    async fn a_spawned_piece_sees_the_stop() {
        let (_, seen) = serve(|_, _| reply(200, "")).await;
        seen.press_stop();
        let copy = async {
            let bare = tokio::spawn(async { stop_requested() }).await.unwrap();
            let piece = tokio::spawn(carried(async { stop_requested() }))
                .await
                .unwrap();
            Ok::<_, ProviderError>((bare, piece))
        };
        assert_eq!(stoppable(seen.as_ref(), copy).await.unwrap(), (false, true));
    }

    /// A partial copy says what was left behind: the Stop does not hide it.
    #[tokio::test]
    async fn a_partial_copy_stays_one_after_a_stop() {
        let (base, seen) = serve(|_, _| reply(429, "")).await;
        seen.stop_on(Some("POST"));
        let copy = async {
            let _ = post(&base).await;
            Err::<(), _>(ProviderError::PartialCopy("left".into()))
        };
        let outcome = stoppable(seen.as_ref(), copy).await;
        assert!(
            matches!(outcome, Err(ProviderError::PartialCopy(_))),
            "{outcome:?}"
        );
    }

    /// An upload built again for every attempt is not sent again after a
    /// Stop either: neither one refused with 429, nor one whose connection
    /// was refused.
    #[tokio::test]
    async fn a_stop_ends_the_wait_of_a_rebuilt_upload() {
        use crate::providers::http_retry::{refusal, send_rebuilt_on_connect_failure};
        let (base, seen) = serve(|_, _| reply(429, "")).await;
        let closed = refusal::BoundRefusal::bind();
        for url in [base, format!("http://{}", closed.addr())] {
            seen.stop_on(None);
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let config = HttpRetryConfig::default();
            let mut attempts = 0;
            let upload = send_rebuilt_on_connect_failure(
                || {
                    attempts += 1;
                    seen.press_stop();
                    Ok(client.post(&url).body("contents"))
                },
                &config,
                |error| ProviderError::NetworkError(error.to_string()),
            );
            // The answer goes back to the provider, which makes an error of it.
            let upload = async {
                match upload.await?.status().as_u16() {
                    200 => Ok(()),
                    status => Err(ProviderError::ServerError(status.to_string())),
                }
            };
            let outcome = stoppable(seen.as_ref(), upload).await;
            assert!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                "{url}: {outcome:?}"
            );
            assert_eq!(attempts, 1, "{url}");
        }
    }

    /// CodeRabbit on #1752: a Stop pressed while the next attempt is being
    /// built, after the wait, does not let that attempt be sent.
    #[tokio::test]
    async fn a_stop_while_an_upload_is_rebuilt_does_not_send_it() {
        use crate::providers::http_retry::{refusal, send_rebuilt_async};
        let (base, seen) = serve(|_, _| {
            let mut answer = reply(429, "");
            answer
                .headers_mut()
                .insert("retry-after", axum::http::HeaderValue::from_static("0"));
            answer
        })
        .await;
        let closed = refusal::BoundRefusal::bind();
        let refused = format!("http://{}", closed.addr());
        for (url, sent) in [(&base, 1), (&refused, 0)] {
            seen.stop_on(None);
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let builds = AtomicU32::new(0);
            let config = HttpRetryConfig::default();
            let upload = async {
                let answer = send_rebuilt_async(
                    || async {
                        if builds.fetch_add(1, Ordering::SeqCst) == 0 {
                            return Ok(client.post(url).body("contents"));
                        }
                        seen.press_stop();
                        tokio::time::sleep(STOP_CHECK * 3).await;
                        // This one answers: sent, it would be counted.
                        Ok(client.post(&base).body("contents"))
                    },
                    &config,
                    |error| ProviderError::NetworkError(error.to_string()),
                    true,
                )
                .await?;
                Err::<(), _>(ProviderError::ServerError(answer.status().to_string()))
            };
            let outcome = stoppable(seen.as_ref(), upload).await;
            assert!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                "{url}: {outcome:?}"
            );
            assert_eq!(builds.load(Ordering::SeqCst), 2, "{url}");
            assert_eq!(seen.count("POST"), sent, "{url}");
        }
    }
}
