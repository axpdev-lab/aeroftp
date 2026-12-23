// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! What a server-side copy reports while it runs.
//!
//! A server-side copy moves no bytes through this host, so it has no transfer
//! progress of its own: the GUI awaited one call and spoke only at the end
//! (#1633). A provider whose folder copy is a loop in our code (S3 copies
//! each key under the prefix) tells a [`ServerCopyObserver`] how many objects
//! it will copy, each one it has copied, and asks before each one whether the
//! user pressed Stop. A provider whose copy is one opaque server request
//! reports nothing, which the GUI shows as a copy in progress without a count.

/// Receives the progress of one server-side copy.
///
/// Called from the provider's copy loop, so every method must return quickly
/// and must not block on the provider.
pub trait ServerCopyObserver: Send + Sync {
    /// The copy will write `objects` objects, `bytes` in all when the listing
    /// gave sizes without an extra request. Called once per copy, before the
    /// first object.
    fn planned(&self, objects: u64, bytes: Option<u64>);

    /// The server confirmed the copy of `key`, of `bytes` when known. `key`
    /// is the object as a message may show it: a listed name can repeat a
    /// value this session sent (a session token), which the provider has
    /// already withheld.
    fn object_done(&self, key: &str, bytes: Option<u64>);

    /// Whether the copy must stop before its next object. An object already
    /// sent to the server is not interrupted.
    fn should_stop(&self) -> bool;

    /// The server refused to finish the copy, and it goes on another way (a
    /// download and upload, or file by file) whose objects are not counted:
    /// what was planned and done so far no longer describes the copy.
    fn count_abandoned(&self) {}

    /// The server accepted the copy as a job of its own, and the wait for it
    /// is ending before the job did (a Stop): the job may still complete it,
    /// so the end of the copy must not say the writes stopped.
    fn server_job_continues(&self) {}

    /// The server accepted the whole copy as a job of its own, and only the
    /// wait for it is left: nothing more of this copy uses the connection, so
    /// whoever keeps it for the copy may give it back.
    fn server_job_accepted(&self) {}

    /// The server refused to copy one object, which went through this
    /// computer (a download and an upload) and was then counted done: the end
    /// of the copy must not say it all happened on the server.
    fn object_relayed(&self) {}

    /// The copy ended with an upload of its own the server did not confirm as
    /// aborted: parts of it may stay in the bucket, unseen in a listing, and
    /// the end of the copy must say so.
    fn unfinished_upload_remains(&self) {}
}

/// A copy the server accepted as a job of its own and still has to finish.
///
/// It holds what the wait needs and nothing of the provider, so the caller
/// gives the provider back before waiting: a copy that runs for minutes does
/// not keep listings, other transfers or a disconnect waiting.
#[async_trait::async_trait]
pub trait ServerCopyJob: Send {
    /// Wait for the job to end. A Stop ends the wait, not the job, which is
    /// told to `observer`. The job may have written the destination, so a
    /// failure is a [`PartialCopy`](super::ProviderError::PartialCopy), which
    /// is never retried another way.
    async fn wait(
        self: Box<Self>,
        observer: &dyn ServerCopyObserver,
    ) -> Result<(), super::ProviderError>;
}

/// Ends with `Cancelled` when the user asked to stop. Called after every wait
/// that comes between the last look at the Stop and a write.
pub fn stop_before_write(observer: &dyn ServerCopyObserver) -> Result<(), super::ProviderError> {
    if observer.should_stop() {
        return Err(super::ProviderError::Cancelled);
    }
    Ok(())
}

/// Shown in place of a text that holds a sign-in value of this session.
pub const WITHHELD: &str = "[withheld: it contains a sign-in value of this session]";

/// [`WITHHELD`] for a partial copy, which still says what to do.
pub const WITHHELD_PARTIAL_COPY: &str = "The copy stopped partway, and the source is unchanged. The details are withheld, because they contain a sign-in value of this session: check the destination before removing anything or copying again";

/// `text` of a copy diagnostic without the values in `secrets`, for the
/// Activity Log and the webview: a remote name can hold any bytes, a reflected
/// token included. A value shorter than eight bytes cannot be cut out of the
/// word it touches, so text that holds one is withheld whole.
pub fn diagnostic_without(text: &str, secrets: &[String]) -> String {
    super::without_sent_values(text, secrets).unwrap_or_else(|| WITHHELD.to_string())
}

/// The log line of a rename, its paths without the values in `secrets` (the
/// provider's `session_values`; `None` when one of them is no longer known).
pub fn rename_log_line(from: &str, to: &str, secrets: Option<&[String]>) -> String {
    let shown = |path: &str| match secrets {
        Some(secrets) => diagnostic_without(path, secrets),
        None => WITHHELD.to_string(),
    };
    format!("Renaming: {} -> {}", shown(from), shown(to))
}

/// [`diagnostic_without`] for the message of a partial copy, which still says
/// what to do when its details are withheld.
pub fn partial_copy_without(text: &str, secrets: &[String]) -> String {
    super::without_sent_values(text, secrets).unwrap_or_else(|| WITHHELD_PARTIAL_COPY.to_string())
}

/// Whether an HTTP `status` that answered a write proves nothing was written.
/// A 5xx can come after the write was applied (a proxy that timed out on it),
/// and so can a 408; only 501 and 505 say the server cannot do the request.
pub fn write_was_refused(status: u16) -> bool {
    match status {
        501 | 505 => true,
        408 | 500..=599 => false,
        _ => true,
    }
}

/// The observer of a copy nobody watches: the CLI, MCP, the WebDAV bridge and
/// the tests that do not look at progress.
pub struct NoopServerCopyObserver;

impl ServerCopyObserver for NoopServerCopyObserver {
    fn planned(&self, _objects: u64, _bytes: Option<u64>) {}

    fn object_done(&self, _key: &str, _bytes: Option<u64>) {}

    fn should_stop(&self) -> bool {
        false
    }
}

/// The end of a copy whose wait was stopped after the server accepted it as
/// a job of its own: the job may still write `to`. Starts like every stop
/// message, which is how the GUI tells a stop from a failure.
pub fn stopped_waiting_message(from: &str, to: &str) -> String {
    format!(
        "Copy of {from} stopped being watched: the server had already accepted it and may still \
         complete it at {to}. {from} is unchanged; check {to} before removing it or copying again"
    )
}

/// [`stopped_copy_message`] for a counted copy stopped while the server was
/// still copying one of its objects.
pub fn stopped_mid_object_message(copied: u64, total: u64, from: &str, to: &str) -> String {
    format!(
        "Copy of {from} stopped after {copied} of {total} objects, while the server was still \
         copying the next one, which it may still complete: {from} is unchanged, and the copies \
         stay under {to}, possibly beside objects others wrote there: check {to} before removing \
         anything or copying again"
    )
}

/// What a copy stopped by the user leaves behind: a copy never touches its
/// source, and the objects already copied stay at the destination, which a
/// new copy then finds occupied. `total` is 0 when the provider did not count
/// the objects, and then neither number is stated.
pub fn stopped_copy_message(copied: u64, total: u64, from: &str, to: &str) -> String {
    if total == 0 {
        format!(
            "Copy of {from} stopped: {from} is unchanged, and what was already copied \
             stays under {to}, possibly beside objects others wrote there: check {to} before \
             removing anything or copying again"
        )
    } else if copied == 0 {
        format!("Copy of {from} stopped before any object was copied: {from} is unchanged")
    } else {
        format!(
            "Copy of {from} stopped after {copied} of {total} objects: {from} is unchanged, \
             and the {copied} copies stay under {to}, possibly beside objects others wrote \
             there: check {to} before removing anything or copying again"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderError;

    #[test]
    fn only_a_definite_refusal_proves_nothing_was_written() {
        for status in [304, 400, 403, 404, 409, 412, 429, 501, 505] {
            assert!(write_was_refused(status), "{status}");
        }
        for status in [408, 500, 502, 503, 504, 507] {
            assert!(!write_was_refused(status), "{status}");
        }
    }

    #[test]
    fn a_rename_log_line_never_shows_a_session_value() {
        let sent = ["s3cr3t-t0ken".to_string()];
        assert_eq!(
            rename_log_line("/d/s3cr3t-t0ken.txt", "/d/b.txt", Some(&sent)),
            "Renaming: /d/[REDACTED].txt -> /d/b.txt"
        );
        let unknown = rename_log_line("/d/a.txt", "/d/b.txt", None);
        assert!(!unknown.contains("/d/"), "{unknown}");
    }

    #[test]
    fn the_noop_observer_never_stops_a_copy() {
        let observer = NoopServerCopyObserver;
        observer.planned(3, Some(10));
        observer.object_done("a", Some(1));
        assert!(!observer.should_stop());
    }

    #[test]
    fn the_stop_message_says_what_was_copied_and_that_the_source_is_intact() {
        let none = stopped_copy_message(0, 5, "/docs", "/dest/docs");
        assert!(none.contains("before any object was copied"), "{none}");
        assert!(none.contains("/docs is unchanged"), "{none}");

        let uncounted = stopped_copy_message(0, 0, "/docs", "/dest/docs");
        assert!(!uncounted.contains("before any object"), "{uncounted}");
        assert!(!uncounted.contains(" of 0"), "{uncounted}");
        assert!(uncounted.contains("/docs is unchanged"), "{uncounted}");
        assert!(uncounted.contains("stays under /dest/docs"), "{uncounted}");

        let some = stopped_copy_message(2, 5, "/docs", "/dest/docs");
        assert!(some.contains("after 2 of 5 objects"), "{some}");
        assert!(some.contains("/docs is unchanged"), "{some}");
        assert!(
            some.contains("the 2 copies stay under /dest/docs"),
            "{some}"
        );
    }

    /// A provider whose copy is one opaque request, counting the requests.
    struct OneRequest(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait::async_trait]
    impl crate::providers::StorageProvider for OneRequest {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::WebDav
        }
        fn display_name(&self) -> String {
            "one request".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(
            &mut self,
            _: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            Ok(Vec::new())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _: &str,
            _: &str,
            _: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download_to_bytes(&mut self, _: &str) -> Result<Vec<u8>, ProviderError> {
            Ok(Vec::new())
        }
        async fn upload(
            &mut self,
            _: &str,
            _: &str,
            _: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn mkdir(&mut self, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _: &str, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(
            &mut self,
            path: &str,
        ) -> Result<crate::providers::RemoteEntry, ProviderError> {
            Err(ProviderError::NotFound(path.into()))
        }
        async fn size(&mut self, _: &str) -> Result<u64, ProviderError> {
            Ok(0)
        }
        async fn exists(&mut self, _: &str) -> Result<bool, ProviderError> {
            Ok(false)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok(String::new())
        }
        async fn server_side_copy(&mut self, _: &str, _: &str) -> Result<(), ProviderError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    struct Stopped(bool);

    impl ServerCopyObserver for Stopped {
        fn planned(&self, _: u64, _: Option<u64>) {}
        fn object_done(&self, _: &str, _: Option<u64>) {}
        fn should_stop(&self) -> bool {
            self.0
        }
    }

    /// CodeRabbit on #1752: a Stop raised while the copy waited (its
    /// preflight, a job slot, the provider lock) ends an opaque copy before
    /// its one request is sent; without a Stop the request goes out.
    #[tokio::test]
    async fn a_stop_raised_before_an_opaque_copy_sends_no_request() {
        use crate::providers::StorageProvider;
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut provider = OneRequest(std::sync::Arc::clone(&sent));
        let stopped = provider
            .server_side_copy_observed("/a", "/b", &Stopped(true))
            .await;
        assert!(
            matches!(stopped, Err(ProviderError::Cancelled)),
            "{stopped:?}"
        );
        assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 0);
        provider
            .server_side_copy_observed("/a", "/b", &Stopped(false))
            .await
            .expect("an unstopped copy runs");
        assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
