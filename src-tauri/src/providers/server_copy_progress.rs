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

/// What a copy stopped by the user leaves behind: a copy never touches its
/// source, and the objects already copied stay at the destination, which a
/// new copy then finds occupied. `total` is 0 when the provider did not count
/// the objects, and then neither number is stated.
/// The end of a copy whose wait was stopped after the server accepted it as
/// a job of its own: the job may still write `to`. Starts like every stop
/// message, which is how the GUI tells a stop from a failure.
pub fn stopped_waiting_message(from: &str, to: &str) -> String {
    format!(
        "Copy of {from} stopped being watched: the server had already accepted it and may still \
         complete it at {to}. {from} is unchanged; check {to} before removing it or copying again"
    )
}

pub fn stopped_copy_message(copied: u64, total: u64, from: &str, to: &str) -> String {
    if total == 0 {
        format!(
            "Copy of {from} stopped: {from} is unchanged, and what was already copied \
             stays under {to}, so remove {to} before copying again"
        )
    } else if copied == 0 {
        format!("Copy of {from} stopped before any object was copied: {from} is unchanged")
    } else {
        format!(
            "Copy of {from} stopped after {copied} of {total} objects: {from} is unchanged, \
             and the {copied} copies stay under {to}, so remove {to} before copying again"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
