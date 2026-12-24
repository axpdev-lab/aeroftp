//! What a comparison saw at the place a download is about to fill.
//!
//! A sync decides from a comparison and downloads later, sometimes hours later.
//! A file the user saved in between was replaced by the older copy of the
//! server. A sync states here what it saw, with [`expect`]; the download asks
//! [`check`] when its turn comes and [`may_publish`] right before its file takes
//! the name. When the place holds another file than the one seen, that file stays,
//! the download fails and the next comparison decides.
//!
//! A download the user asked for states nothing and replaces the file as always.
//! The register is one for the process, not a task-local: the last step of a
//! download can run in another task or on the blocking pool.
//!
//! Two gaps stay open: an in-place download, which writes on the file itself, and
//! the instant between [`may_publish`] and the rename.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::UNIX_EPOCH;

/// The text of a refusal. It holds none of the words a retry looks for.
pub const CHANGED: &str =
    "the local file is not the one the comparison saw, so it was kept and nothing replaced it";

/// The state of a destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeenLocal {
    Absent,
    /// `modified_ms` counts from the Unix epoch. `None`: the date is not known,
    /// the size alone decides.
    File {
        size: u64,
        modified_ms: Option<i64>,
    },
}

/// [`SeenLocal`] as the page sends it: no size, no file.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeenLocalParam {
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub modified_ms: Option<i64>,
}

impl From<SeenLocalParam> for SeenLocal {
    fn from(seen: SeenLocalParam) -> Self {
        match seen.size {
            Some(size) => SeenLocal::File {
                size,
                modified_ms: seen.modified_ms,
            },
            None => SeenLocal::Absent,
        }
    }
}

impl SeenLocal {
    /// What a scan recorded: `None` for a path it did not find, or the size and
    /// the date as the scans write it (UTC, whole seconds, no zone).
    pub fn from_scan(entry: Option<(u64, Option<&str>)>) -> Self {
        match entry {
            None => SeenLocal::Absent,
            Some((size, modified)) => SeenLocal::File {
                size,
                modified_ms: modified
                    .and_then(|text| {
                        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()
                    })
                    .map(|date| date.and_utc().timestamp_millis()),
            },
        }
    }

    /// What is at `path` now. A link that leads nowhere is something.
    pub fn now(path: &Path) -> Self {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(_) => match std::fs::symlink_metadata(path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return SeenLocal::Absent
                }
                // Not readable is not absent: no size matches it.
                Err(_) => {
                    return SeenLocal::File {
                        size: u64::MAX,
                        modified_ms: None,
                    }
                }
            },
        };
        SeenLocal::File {
            size: meta.len(),
            modified_ms: meta.modified().ok().map(|time| {
                match time.duration_since(UNIX_EPOCH) {
                    Ok(since) => since.as_millis() as i64,
                    // Rounded down, as a date with whole seconds is.
                    Err(before) => -(before.duration().as_nanos().div_ceil(1_000_000) as i64),
                }
            }),
        }
    }

    /// Whether `now` is still this state, at the precision this one was read
    /// with: a date without a fraction may have lost it in the comparison.
    fn is_still(&self, now: &SeenLocal) -> bool {
        match (self, now) {
            // An empty place holds nothing to lose: the file was deleted, moved
            // to the backup folder, or is spelled in another Unicode form.
            (_, SeenLocal::Absent) => true,
            (
                SeenLocal::File { size, modified_ms },
                SeenLocal::File {
                    size: size_now,
                    modified_ms: modified_now,
                },
            ) => {
                size == size_now
                    && match (modified_ms, modified_now) {
                        (Some(seen), Some(now)) if seen % 1000 == 0 => {
                            seen.div_euclid(1000) == now.div_euclid(1000)
                        }
                        (Some(seen), Some(now)) => seen.abs_diff(*now) <= 1,
                        _ => true,
                    }
            }
            _ => false,
        }
    }
}

struct Entry {
    owner: u64,
    seen: SeenLocal,
    refused: bool,
}

static EXPECTED: LazyLock<Mutex<HashMap<PathBuf, Entry>>> = LazyLock::new(Mutex::default);
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

fn register() -> MutexGuard<'static, HashMap<PathBuf, Entry>> {
    EXPECTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn key(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Holds a statement of [`expect`] until the download it is about has ended.
#[must_use = "dropped at once, it protects nothing"]
#[derive(Debug)]
pub struct Expectation {
    path: PathBuf,
    owner: u64,
}

impl Drop for Expectation {
    fn drop(&mut self) {
        let mut register = register();
        if register
            .get(&self.path)
            .is_some_and(|entry| entry.owner == self.owner)
        {
            register.remove(&self.path);
        }
    }
}

/// The download that fills `path` may replace `seen` and nothing else.
pub fn expect(path: &Path, seen: SeenLocal) -> Expectation {
    let path = key(path);
    let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
    register().insert(
        path.clone(),
        Entry {
            owner,
            seen,
            refused: false,
        },
    );
    Expectation { path, owner }
}

/// For a download that goes on from a part and that no comparison preceded: it
/// may replace what is there now. `None` when a sync already said what it saw.
pub fn expect_as_it_is(path: &Path) -> Option<Expectation> {
    let known = register().contains_key(&key(path));
    (!known).then(|| expect(path, SeenLocal::now(path)))
}

/// Marks the refusal in an error the page reads.
pub(crate) const MARKER: &str = "LOCAL_CHANGED";

/// The error a command answers with: the marker the page branches on when the
/// download to `path` was refused here, the error as it is otherwise.
pub(crate) fn ipc_error(path: &Path, error: crate::sync::IpcError) -> crate::sync::IpcError {
    if was_refused(path) {
        crate::sync::IpcError::Marker(MARKER)
    } else {
        error
    }
}

fn refuse(path: &Path) -> std::io::Error {
    log::warn!("[seen-local] {}: {CHANGED}", path.display());
    std::io::Error::other(CHANGED)
}

/// Asked once, when the turn of the file comes: nothing is downloaded over a
/// file saved while it waited. Not for a second attempt: a provider that writes
/// on the name itself has changed the file with its first.
pub fn check(path: &Path) -> std::io::Result<()> {
    let key = key(path);
    let Some(seen) = register().get(&key).map(|entry| entry.seen) else {
        return Ok(());
    };
    // Read outside the lock: a slow disk must not hold the other downloads.
    if seen.is_still(&SeenLocal::now(path)) {
        return Ok(());
    }
    if let Some(entry) = register().get_mut(&key) {
        entry.refused = true;
    }
    Err(refuse(path))
}

/// Asked by every writer right before its finished file takes the name `path`.
/// A yes is given once: what is written there afterwards (a repair of the file
/// just downloaded) finds the download's own file, not the one that was seen.
pub fn may_publish(path: &Path) -> std::io::Result<()> {
    check(path)?;
    register().remove(&key(path));
    Ok(())
}

/// The download to `path` has ended: what is there is its own file, which a
/// repair may replace. For the writers that never ask [`may_publish`].
pub fn landed(path: &Path) {
    register().remove(&key(path));
}

/// Whether the download to `path` was refused here: another attempt would read
/// the whole file again for the same answer.
pub fn was_refused(path: &Path) -> bool {
    register()
        .get(&key(path))
        .is_some_and(|entry| entry.refused)
}

/// For a download that takes over from one refused here (one stream after the
/// segments): it ends before a byte is read.
pub(crate) fn ensure_not_refused(path: &str) -> Result<(), super::ProviderError> {
    if was_refused(Path::new(path)) {
        return Err(super::ProviderError::TransferFailed(CHANGED.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: i64 = 1_780_000_000_000;

    fn file(size: u64, modified_ms: i64) -> SeenLocal {
        SeenLocal::File {
            size,
            modified_ms: Some(modified_ms),
        }
    }

    fn write_dated(path: &Path, bytes: &[u8], modified_ms: i64) {
        std::fs::write(path, bytes).unwrap();
        let time = UNIX_EPOCH + std::time::Duration::from_millis(modified_ms as u64);
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(time)).unwrap();
    }

    #[test]
    fn a_date_is_compared_at_the_precision_it_was_read_with() {
        let seconds = file(3, DAY_MS);
        assert!(seconds.is_still(&file(3, DAY_MS + 999)), "same second");
        assert!(!seconds.is_still(&file(3, DAY_MS + 1000)), "next second");
        assert!(!seconds.is_still(&file(3, DAY_MS - 1)), "second before");
        let millis = file(3, DAY_MS + 250);
        assert!(millis.is_still(&file(3, DAY_MS + 251)), "rounded up");
        assert!(!millis.is_still(&file(3, DAY_MS + 400)), "same second only");
        assert!(!seconds.is_still(&file(4, DAY_MS)), "another size");
        let undated = SeenLocal::File {
            size: 3,
            modified_ms: None,
        };
        assert!(undated.is_still(&file(3, DAY_MS)), "the size decides");
        assert!(!SeenLocal::Absent.is_still(&file(0, DAY_MS)), "created");
        assert!(seconds.is_still(&SeenLocal::Absent), "nothing to lose");
    }

    #[test]
    fn a_scan_and_the_disk_agree_on_a_file_nobody_touched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"abc", DAY_MS + 789);
        let meta = std::fs::metadata(&path).unwrap();
        let date: chrono::DateTime<chrono::Utc> = meta.modified().unwrap().into();
        let text = date.format("%Y-%m-%dT%H:%M:%S").to_string();
        let seen = SeenLocal::from_scan(Some((3, Some(&text))));
        assert_eq!(seen, file(3, DAY_MS), "the date of the scan was not read");
        assert!(seen.is_still(&SeenLocal::now(&path)), "taken for a change");
        assert_eq!(SeenLocal::from_scan(None), SeenLocal::Absent);
    }

    #[test]
    fn only_the_file_the_comparison_saw_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        assert!(may_publish(&path).is_ok(), "nobody stated anything");

        write_dated(&path, b"abc", DAY_MS);
        let held = expect(&path, file(3, DAY_MS));
        assert!(check(&path).is_ok(), "untouched");
        write_dated(&path, b"abd", DAY_MS + 5000);
        assert!(!was_refused(&path), "setup: not asked yet");
        assert!(may_publish(&path).is_err(), "the saved file was replaced");
        assert!(was_refused(&path), "another attempt would run");
        write_dated(&path, b"abc", DAY_MS);
        assert!(may_publish(&path).is_ok(), "untouched again");
        write_dated(&path, b"repaired", DAY_MS + 9000);
        assert!(may_publish(&path).is_ok(), "a yes is given once");
        drop(held);

        let held = expect(&path, file(3, DAY_MS));
        landed(&path);
        assert!(may_publish(&path).is_ok(), "the repair was refused");
        drop(held);

        let missing = dir.path().join("b.txt");
        let _held = expect(&missing, SeenLocal::Absent);
        assert!(check(&missing).is_ok(), "still absent");
        std::fs::write(&missing, b"new").unwrap();
        assert!(check(&missing).is_err(), "the created file was replaced");
    }

    #[test]
    fn a_statement_ends_with_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"abc").unwrap();
        let first = expect(&path, SeenLocal::Absent);
        let second = expect(&path, SeenLocal::Absent);
        assert!(expect_as_it_is(&path).is_none(), "the sync was overruled");
        drop(first);
        assert!(check(&path).is_err(), "the second statement was dropped");
        drop(second);
        assert!(check(&path).is_ok(), "the statement outlived its owner");
        let resumed = expect_as_it_is(&path);
        assert!(resumed.is_some() && check(&path).is_ok(), "as it is");
    }
}
