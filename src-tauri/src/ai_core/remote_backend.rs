//! RemoteBackend trait: abstracts the active remote connection
//!
//! Tauri implementation wraps ProviderState + AppState mutexes.
//! CLI implementation owns a single StorageProvider directly.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::bulk::{BulkTransferItem, BulkTransferOutcome};
use crate::providers::{
    AbandonedUpload, FileVersion, ProviderError, ProviderType, RemoteEntry, StorageProvider,
    TrashEntry,
};
use crate::transfer_dag::TransferCapabilities;
use async_trait::async_trait;

/// Storage quota information
#[derive(Debug, Clone, serde::Serialize)]
pub struct StorageQuota {
    pub used: u64,
    pub total: u64,
    pub available: u64,
}

/// Abstraction over the active remote connection.
#[async_trait]
pub trait RemoteBackend: Send + Sync {
    /// Whether any remote provider is connected.
    async fn is_connected(&self) -> bool;

    /// The provider this backend talks to, when one is connected or known.
    /// `None` means no provider is available to ask. Callers validating a
    /// new name must fail closed: a later write may reconnect successfully.
    async fn provider_type(&self) -> Option<ProviderType>;

    /// [`Self::provider_type`], with the reason when no provider is
    /// available: a backend that refused to open the server says why (the
    /// saved server changed after the call was approved, say).
    async fn provider_type_or_reason(&self) -> Result<ProviderType, String> {
        self.provider_type()
            .await
            .ok_or_else(|| "remote provider unavailable".to_string())
    }

    /// List entries at a remote path.
    async fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, String>;

    /// Interactive/readable listing; never a completeness or absence proof.
    async fn list_for_display(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        self.list(path).await
    }

    /// [`Self::list`] for a sync, with the flag of
    /// [`crate::providers::StorageProvider::list_with_gaps`].
    async fn list_with_gaps(&self, path: &str) -> Result<(Vec<RemoteEntry>, bool), String> {
        Ok((self.list(path).await?, false))
    }

    /// Whether an unlisted child is definitely absent. Unknown backends must
    /// use a per-path probe before a write rather than trust an incomplete list.
    async fn listing_is_authoritative(&self) -> bool {
        false
    }

    /// Get metadata for a single entry.
    async fn stat(&self, path: &str) -> Result<RemoteEntry, String>;

    /// Download a file to bytes (with 50MB guard).
    async fn download_to_bytes(&self, path: &str) -> Result<Vec<u8>, String>;

    /// Download a file to bytes, refusing before the buffer would exceed
    /// `max_bytes`. The `edit` tool uses this with a 10 MB cap so an oversized
    /// (or size-lying) file is rejected mid-stream, not after a full in-memory
    /// download through the general 500 MB path. The default is a safe fallback
    /// (full read, then cap-check); the real backends override it to route
    /// through the provider's streaming-capped download.
    async fn download_to_bytes_capped(
        &self,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, String> {
        let data = self.download_to_bytes(path).await?;
        if data.len() as u64 > max_bytes {
            return Err(format!(
                "Download exceeded the {:.0} MB cap.",
                max_bytes as f64 / 1_048_576.0,
            ));
        }
        Ok(data)
    }

    /// Upload bytes to remote path.
    async fn upload_from_bytes(&self, data: &[u8], path: &str) -> Result<(), String>;

    async fn supports_upload_if_absent(&self) -> bool {
        false
    }
    async fn upload_if_absent(&self, _local: &str, _remote: &str) -> Result<bool, String> {
        Err("Conditional create-only upload is unavailable".into())
    }

    /// Download a file to local path.
    async fn download(&self, remote: &str, local: &str) -> Result<(), String>;

    /// Upload a local file to remote path.
    async fn upload(&self, local: &str, remote: &str) -> Result<(), String>;

    /// Upload several local files through the provider's native bulk.
    /// `None` when this backend has no native bulk: the caller keeps its
    /// per-file uploads. `Some(Err)` when the bulk was refused before any
    /// item reached the wire. Otherwise one positional outcome per item; an
    /// uncertain one may already be on the server and is never retried. An
    /// empty `items` only asks the question and reaches no wire.
    async fn upload_bulk(
        &self,
        _items: &[BulkTransferItem],
    ) -> Option<Result<Vec<BulkTransferOutcome>, String>> {
        None
    }

    /// Delete a remote file, or an EMPTY directory. A non-empty directory
    /// must fail here: recursion is opt-in through `delete_recursive`.
    async fn delete(&self, path: &str) -> Result<(), String>;

    /// Delete a directory and everything under it. The default refuses, so a
    /// backend that cannot recurse says so instead of silently deleting one
    /// entry and reporting success.
    async fn delete_recursive(&self, _path: &str) -> Result<(), String> {
        Err("recursive delete is not supported by this backend".to_string())
    }

    /// Create a remote directory.
    async fn mkdir(&self, path: &str) -> Result<(), String>;

    /// Rename/move a remote file.
    ///
    /// Does NOT promise to replace an existing destination: see
    /// [`replace`](RemoteBackend::replace) for that, and
    /// `StorageProvider::rename` for why the two are kept apart.
    async fn rename(&self, from: &str, to: &str) -> Result<(), String>;

    /// Put `from` in place of `to`, atomically where the backend can, whether
    /// or not `to` already exists.
    ///
    /// The default forwards to `rename`, which is what this trait did before
    /// the method existed; the real backends forward to the provider's own
    /// `replace` so the agent surface gets the same fix as the CLI (G119).
    async fn replace(&self, from: &str, to: &str) -> Result<(), String> {
        self.rename(from, to).await
    }

    /// Whether [`replace`](RemoteBackend::replace) can put one file in place
    /// of another without a moment in which neither is there. Ask BEFORE
    /// staging a temporary, never after.
    async fn supports_atomic_replace(&self) -> Result<bool, String> {
        Ok(true)
    }

    /// Whether [`replace`](RemoteBackend::replace) sets the previous file
    /// aside when it cannot replace atomically, which is what an edit's
    /// `allow_non_atomic` opt-in needs: see
    /// `StorageProvider::replace_sets_aside`. Ask BEFORE staging.
    async fn replace_sets_aside(&self) -> Result<bool, String> {
        Ok(false)
    }

    /// Whether [`chmod`](RemoteBackend::chmod) can set a file's Unix mode:
    /// `StorageProvider::supports_chmod`. The edit asks it to carry the
    /// mode of the file it replaces over to the new one.
    async fn supports_chmod(&self) -> Result<bool, String> {
        Ok(false)
    }

    /// Set the Unix mode of `path`: `StorageProvider::chmod`.
    async fn chmod(&self, _path: &str, _mode: u32) -> Result<(), String> {
        Err("chmod is not supported by this backend".to_string())
    }

    /// Search for files matching a pattern.
    async fn search(&self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, String>;

    /// Get storage quota information.
    async fn storage_info(&self) -> Result<StorageQuota, String>;

    /// Transfer scheduler capabilities for the live provider, when the
    /// backend can expose them without credentials leaving the surface.
    async fn transfer_capabilities(&self) -> Result<Option<TransferCapabilities>, String> {
        Ok(None)
    }

    /// List previous versions of a file, newest first (empty when the provider
    /// has no version history). Defaults to unsupported for backends without a
    /// live provider.
    async fn list_versions(&self, _path: &str) -> Result<Vec<FileVersion>, String> {
        Err("version operations are not available on this backend".to_string())
    }

    /// Restore a file to a previous version (copy-forward, keeping history).
    async fn restore_version(&self, _path: &str, _version_id: &str) -> Result<(), String> {
        Err("version operations are not available on this backend".to_string())
    }

    /// Permanently delete (purge) one version or delete marker of a file.
    /// Irreversible.
    async fn delete_version(&self, _path: &str, _version_id: &str) -> Result<(), String> {
        Err("version operations are not available on this backend".to_string())
    }

    /// Browse the soft-delete trash: every version and delete marker under a
    /// prefix. With `include_noncurrent` false, only delete markers and each
    /// key's current version. S3-family only.
    async fn list_object_versions(
        &self,
        _prefix: &str,
        _include_noncurrent: bool,
    ) -> Result<Vec<TrashEntry>, String> {
        Err("trash operations are not available on this backend".to_string())
    }

    /// Empty the trash under a prefix, returning `(count, bytes)` of what was
    /// (or, with `dry_run`, would be) purged. Irreversible when executed.
    async fn empty_object_versions(
        &self,
        _prefix: &str,
        _include_noncurrent: bool,
        _dry_run: bool,
    ) -> Result<(u64, u64), String> {
        Err("trash operations are not available on this backend".to_string())
    }

    /// Upload sessions the provider started but never finished, still
    /// billing storage until cancelled. `Ok(None)` means the provider has
    /// no such concept; `path` scopes the result to that folder and below.
    async fn list_abandoned_uploads(
        &self,
        _path: &str,
    ) -> Result<Option<Vec<AbandonedUpload>>, String> {
        Ok(None)
    }

    /// Cancel one abandoned upload by the `id`
    /// [`Self::list_abandoned_uploads`] reported.
    async fn cancel_abandoned_upload(&self, _id: &str) -> Result<(), String> {
        Err("not supported".to_string())
    }
}

/// The provider side of [`RemoteBackend::upload_bulk`] for a backend that
/// holds a `StorageProvider`: `Ok(None)` when the provider has no native
/// bulk, and an empty probe answers without calling it.
pub(crate) async fn provider_upload_bulk(
    provider: &mut dyn StorageProvider,
    items: &[BulkTransferItem],
) -> Result<Option<Vec<BulkTransferOutcome>>, ProviderError> {
    if !provider.supports_bulk_upload() {
        return Ok(None);
    }
    if items.is_empty() {
        return Ok(Some(Vec::new()));
    }
    provider.upload_bulk(items, None).await.map(Some)
}
