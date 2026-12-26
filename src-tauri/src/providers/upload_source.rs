//! The local file a chunked upload reads, checked before the upload commits.
//!
//! A chunked upload reads the file part by part and publishes the remote object
//! only at its commit (Azure `Put Block List`, the Box and Dropbox session
//! commit, the Drime multipart completion). A file rewritten while it is being
//! read is uploaded as a mixture: the first parts come from one version, the
//! last from the other, every length matches, and the commit publishes a file
//! that never existed on disk. Reading the parts in parallel is not what causes
//! it; a single sequential read of a file being rewritten mixes the same way.
//!
//! [`UploadSource`] takes the file's size and modification time before the first
//! byte is read and compares them once the last byte has been read, before the
//! commit. When they differ the upload is refused and nothing is committed, so
//! the remote keeps its previous content. The transfer engine's single-file
//! multipart path has its own check of the same facts before its commit
//! (`DurableMultipartCheckpoint::verify_against_source`); its batch multipart
//! path, which reads each file's parts at their offsets concurrently, and the
//! uploads a provider runs by itself use this one.
//!
//! A rewrite that keeps the size and the modification time is still refused
//! when the file's identity (device and inode, or volume and file index)
//! changed. The transfer engine's part readers also check that identity on
//! every open handle, so a path swapped to another file and back between two
//! parts is refused even though both ends match. A rewrite of the same file
//! that restores both facts and keeps the same identity is not detected. A disk
//! that gives the file another number by itself is told from a replacement by
//! the change time, where it keeps one (`transfer_dag::file_mark`).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::time::SystemTime;

use super::ProviderError;
use crate::transfer_dag::FileMark;

/// The phrase every refusal of this kind carries, so a reader of a log or an
/// error can tell "the local file moved under us" from a transport failure.
pub const UPLOAD_SOURCE_CHANGED_MARKER: &str = "changed while it was being uploaded";

/// The size and modification time of a local file, taken before an upload
/// reads it.
#[derive(Debug)]
pub struct UploadSource {
    path: String,
    size: u64,
    modified: Option<SystemTime>,
    mark: Option<FileMark>,
}

impl UploadSource {
    /// Take the facts of `local_path` before its first byte is read.
    pub async fn observe(local_path: &str) -> Result<Self, ProviderError> {
        Ok(Self::observe_open(local_path).await?.0)
    }

    /// [`Self::observe`], keeping the handle the facts were read from. Size,
    /// modification time and identity all come from that one open file, so
    /// they describe one file even if the path is swapped meanwhile, and a
    /// caller that reads through the handle reads that same file.
    pub async fn observe_open(local_path: &str) -> Result<(Self, tokio::fs::File), ProviderError> {
        let (file, meta) = Self::open_regular_file(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let mark = crate::transfer_dag::open_file_mark(&file)
            .await
            .map_err(ProviderError::IoError)?;
        #[cfg(any(unix, windows))]
        if mark.is_none() {
            return Err(ProviderError::IoError(std::io::Error::other(format!(
                "Cannot establish local file identity for '{local_path}'"
            ))));
        }
        let source = Self {
            path: local_path.to_string(),
            size: meta.len(),
            modified: meta.modified().ok(),
            mark,
        };
        Ok((source, file))
    }

    async fn open_regular_file(
        local_path: &str,
    ) -> std::io::Result<(tokio::fs::File, std::fs::Metadata)> {
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        let file = options.open(local_path).await?;
        let meta = file.metadata().await?;
        if !meta.is_file() {
            return Err(std::io::Error::other(format!(
                "Local upload source '{local_path}' is not a regular file"
            )));
        }
        Ok((file, meta))
    }

    /// The size the file had when it was observed. An upload either plans
    /// from it or refuses a plan made from a size read earlier, which may
    /// describe another version of the file.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The identity the file had when it was observed. Part readers pin every
    /// open to it ([`crate::transfer_multipart::DiskSlicePart::pinned_to`]).
    pub fn mark(&self) -> Option<FileMark> {
        self.mark
    }

    /// Refuse an upload planned for another size: a file that grew before this
    /// observation would otherwise go up cut short, and pass the later check.
    pub fn ensure_size(&self, planned: u64, scope: &str) -> Result<(), ProviderError> {
        if self.size == planned {
            return Ok(());
        }
        Err(self.changed(scope, &format!("size {planned} became {}", self.size)))
    }

    /// The modification time the file had when it was observed.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    /// The observed modification time as an upload sends it: the date of the
    /// bytes checked by [`Self::ensure_unchanged`]. Read again at the commit, a
    /// rewrite in between would put the new file's date on the old bytes.
    pub fn modified_rfc3339(&self) -> Option<String> {
        use chrono::Timelike;
        chrono::DateTime::<chrono::Utc>::from(self.modified?)
            .with_nanosecond(0)
            .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    }

    /// Refuse the commit when the open handle's facts no longer match what was
    /// observed before reading began.
    pub async fn ensure_handle_unchanged(
        &self,
        file: &tokio::fs::File,
        scope: &str,
    ) -> Result<(), ProviderError> {
        let (now, seen) = match (
            file.metadata().await,
            crate::transfer_dag::open_file_mark(file).await,
        ) {
            (Ok(meta), Ok(mark)) => (meta, mark),
            (Err(e), _) | (_, Err(e)) => {
                return Err(self.changed(scope, &format!("it can no longer be read: {e}")))
            }
        };
        self.verify_metadata_and_id(scope, &now, seen)
    }

    /// Refuse the commit when the file no longer has the facts it had before
    /// the upload read it. `scope` names the upload in the message.
    pub async fn ensure_unchanged(&self, scope: &str) -> Result<(), ProviderError> {
        // One handle for all three facts, as in `observe_open`.
        let (file, now) = match Self::open_regular_file(&self.path).await {
            Ok(opened) => opened,
            Err(e) => return Err(self.changed(scope, &format!("it can no longer be read: {e}"))),
        };
        let seen = match crate::transfer_dag::open_file_mark(&file).await {
            Ok(mark) => mark,
            Err(e) => return Err(self.changed(scope, &format!("it can no longer be read: {e}"))),
        };
        self.verify_metadata_and_id(scope, &now, seen)
    }

    fn verify_metadata_and_id(
        &self,
        scope: &str,
        now: &std::fs::Metadata,
        seen: Option<FileMark>,
    ) -> Result<(), ProviderError> {
        if now.len() != self.size {
            return Err(self.changed(scope, &format!("size {} became {}", self.size, now.len())));
        }
        if now.modified().ok() != self.modified {
            return Err(self.changed(scope, "its modification time moved"));
        }
        match (self.mark, seen) {
            (Some(recorded), Some(seen)) if !recorded.is_still(&seen, self.path.as_ref()) => {
                return Err(self.changed(scope, "it was replaced by another file"));
            }
            (Some(_), None) => {
                return Err(self.changed(scope, "its file identity could not be verified"));
            }
            (None, _) => {
                #[cfg(any(unix, windows))]
                return Err(self.changed(scope, "its file identity could not be established"));
            }
            _ => {}
        }
        Ok(())
    }

    /// Read the whole file into memory for an upload that sends it from there,
    /// and refuse it when it changed while it was being read: the bytes are
    /// coherent only if the file kept its facts from before the read to after.
    pub async fn read_whole(local_path: &str, scope: &str) -> Result<Vec<u8>, ProviderError> {
        // Read through the handle the facts came from: reading the path again
        // could read another file swapped in and back out before the check.
        let (source, mut file) = Self::observe_open(local_path).await?;
        let mut data = Vec::with_capacity(usize::try_from(source.size).unwrap_or(0));
        tokio::io::AsyncReadExt::read_to_end(&mut file, &mut data)
            .await
            .map_err(ProviderError::IoError)?;
        drop(file);
        #[cfg(test)]
        tests::run_after_read_hook();
        source.ensure_unchanged(scope).await?;
        Ok(data)
    }

    fn changed(&self, scope: &str, what: &str) -> ProviderError {
        ProviderError::TransferFailed(format!(
            "{scope}: {} {UPLOAD_SOURCE_CHANGED_MARKER} ({what}); nothing was committed",
            self.path
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    thread_local! {
        /// Run by [`UploadSource::read_whole`] between its read and its check,
        /// on the test's own thread (`#[tokio::test]` is single-threaded).
        static AFTER_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_after_read_hook() {
        if let Some(hook) = AFTER_READ.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    fn rewrite_keeping_size(path: &std::path::Path, data: &[u8], modified: SystemTime) {
        std::fs::write(path, data).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }

    #[tokio::test]
    async fn an_upload_planned_for_another_size_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, b"12345").unwrap();
        let source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        assert!(source.ensure_size(5, "test").is_ok());
        let refused = source.ensure_size(4, "test").unwrap_err();
        assert!(
            matches!(&refused, ProviderError::TransferFailed(_)),
            "{refused:?}"
        );
        assert!(refused.to_string().contains("size 4 became 5"), "{refused}");
    }

    #[tokio::test]
    async fn the_date_sent_is_the_observed_one_after_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"a").unwrap();
        let at = |secs: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        rewrite_keeping_size(&path, b"a", at(1_614_834_367));
        let source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        rewrite_keeping_size(&path, b"b", at(1_700_000_000));
        assert_eq!(
            source.modified_rfc3339().as_deref(),
            Some("2021-03-04T05:06:07Z")
        );
    }

    #[tokio::test]
    async fn an_untouched_file_passes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        assert_eq!(source.size(), 10);
        source.ensure_unchanged("test upload").await.unwrap();
    }

    #[tokio::test]
    async fn a_size_change_is_refused_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        std::fs::write(&path, b"0123456789AB").unwrap();
        let err = source.ensure_unchanged("test upload").await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(UPLOAD_SOURCE_CHANGED_MARKER), "{msg}");
        assert!(msg.contains("size 10 became 12"), "{msg}");
        assert!(msg.contains("nothing was committed"), "{msg}");
    }

    #[tokio::test]
    async fn a_same_size_rewrite_is_refused_by_its_modification_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        let before = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        rewrite_keeping_size(&path, b"AAAAAAAAAA", before);
        let source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        rewrite_keeping_size(&path, b"BBBBBBBBBB", before + Duration::from_secs(1));
        let err = source.ensure_unchanged("test upload").await.unwrap_err();
        assert!(err.to_string().contains("modification time moved"), "{err}");
    }

    #[tokio::test]
    async fn a_whole_read_returns_the_file_when_it_did_not_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let data = UploadSource::read_whole(path.to_str().unwrap(), "test upload")
            .await
            .unwrap();
        assert_eq!(data, b"0123456789");
    }

    #[tokio::test]
    async fn a_whole_read_of_a_file_rewritten_during_the_read_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        let before = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        rewrite_keeping_size(&path, b"AAAAAAAAAA", before);
        let rewrite = path.clone();
        AFTER_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                rewrite_keeping_size(&rewrite, b"BBBBBBBBBB", before + Duration::from_secs(1));
            }));
        });
        let err = UploadSource::read_whole(path.to_str().unwrap(), "test upload")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(UPLOAD_SOURCE_CHANGED_MARKER),
            "{err}"
        );
    }

    /// Another file at the same path, with the same size and time, is
    /// refused by its identity: those two facts alone would pass it.
    #[tokio::test]
    async fn a_replacement_keeping_size_and_time_is_refused_by_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        rewrite_keeping_size(&path, b"AAAAAAAAAA", when);
        let source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        assert!(source.mark().is_some() || cfg!(not(any(unix, windows))));
        let other = dir.path().join("b.bin");
        rewrite_keeping_size(&other, b"BBBBBBBBBB", when);
        #[cfg(windows)]
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&other, &path).unwrap();
        let err = source.ensure_unchanged("test upload").await.unwrap_err();
        assert!(
            err.to_string().contains("replaced by another file"),
            "{err}"
        );
        assert!(
            err.to_string().contains(UPLOAD_SOURCE_CHANGED_MARKER),
            "{err}"
        );
    }

    /// The commit is not refused for a number the disk changed by itself.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_file_its_disk_renumbered_passes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        // A change this recent proves nothing yet.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        source.mark = source.mark.map(FileMark::renumbered);
        source
            .ensure_unchanged("test upload")
            .await
            .expect("taken for another file");
    }

    #[tokio::test]
    async fn a_removed_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let source = UploadSource::observe(path.to_str().unwrap()).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let err = source.ensure_unchanged("test upload").await.unwrap_err();
        assert!(err.to_string().contains("can no longer be read"), "{err}");
    }
}
