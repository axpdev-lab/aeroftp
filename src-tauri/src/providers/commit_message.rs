//! The commit message a user typed for a write that goes through
//! [`StorageProvider`](super::StorageProvider), whose methods have no place
//! for one.
//!
//! GitHub and GitLab turn every write into a commit. A write under an open
//! overlay, and every write on GitLab, takes the trait's `upload`, `mkdir` or
//! `delete`: the caller puts the message around the call, and the provider
//! asks here before it writes one of its own.
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::future::Future;

tokio::task_local! {
    /// A task the write spawns does not have it, and commits with the
    /// provider's own message.
    static MESSAGE: Option<String>;
}

/// Run `write` with `message` as the message of the commits it makes. `None`
/// and a blank one leave the provider's own.
pub(crate) async fn with<F: Future>(message: Option<&str>, write: F) -> F::Output {
    let message = message
        .filter(|message| !message.trim().is_empty())
        .map(str::to_string);
    MESSAGE.scope(message, write).await
}

/// The message of the write in progress, else `own`.
pub(crate) fn or_else(own: impl FnOnce() -> String) -> String {
    MESSAGE
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .unwrap_or_else(own)
}
