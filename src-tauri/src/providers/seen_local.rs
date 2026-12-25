//! What a comparison saw at the place a download is about to fill.
//!
//! A sync decides from a comparison and downloads later, sometimes hours later.
//! A file the user saved in between was replaced by the older copy of the
//! server. A sync states here what it saw, with [`expect`]; the download asks
//! [`check`] when its turn comes and [`may_publish`] right before its file takes
//! the name. When the place holds another file than the one seen, that file stays,
//! the download fails and the next comparison decides.
//!
//! A two-way sync that takes the copy of the server only because it is the newer
//! one states that too ([`Compared::server_newer`]). An upload that was cut leaves
//! the first part of the file on the server, dated now: the next comparison read
//! it as the newer copy, and it replaced the whole file. With that statement
//! [`may_publish`] looks at the finished download as well, and keeps the local
//! file when the download is only its beginning.
//!
//! A download the user asked for states nothing and replaces the file as always.
//! The register is one for the process, not a task-local: the last step of a
//! download can run in another task or on the blocking pool.
//!
//! Two gaps stay open: a download that writes on the file itself (in place, or by
//! the `rsync` program of the system) asks only before it starts, and nothing is
//! asked in the instant between [`may_publish`] and the rename. The first kind has
//! no finished file to look at either, so in place (`--inplace`) a cut upload still
//! replaces the file. In a compressed folder the content itself shows the cut, and
//! `compress_overlay_provider` refuses it.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::UNIX_EPOCH;

/// The text of a refusal. It holds none of the words a retry looks for.
pub const CHANGED: &str = "the local file was kept: it is not the one the comparison saw, or the server copy is only its beginning";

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
    /// See [`Compared::server_newer`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub server_newer: bool,
}

/// What a comparison states about a destination.
#[derive(Clone, Copy, Debug)]
pub struct Compared {
    pub seen: SeenLocal,
    /// The server's copy was taken only because it is the newer one, in a sync
    /// that goes both ways. Not when the user said that the server wins.
    pub server_newer: bool,
}

impl From<SeenLocal> for Compared {
    fn from(seen: SeenLocal) -> Self {
        Self {
            seen,
            server_newer: false,
        }
    }
}

impl From<SeenLocalParam> for Compared {
    fn from(param: SeenLocalParam) -> Self {
        Self {
            seen: param.into(),
            server_newer: param.server_newer,
        }
    }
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
    compared: Compared,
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

/// The download that fills `path` may replace what was `compared` and nothing else.
pub fn expect(path: &Path, compared: impl Into<Compared>) -> Expectation {
    #[cfg(feature = "aerorsync")]
    crate::aerorsync::publish_gate::set(may_publish);
    let path = key(path);
    let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
    register().insert(
        path.clone(),
        Entry {
            owner,
            compared: compared.into(),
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

/// The refusal of the download to `path`, marked in the register under `key`.
fn refuse(path: &Path, key: &Path) -> std::io::Error {
    if let Some(entry) = register().get_mut(key) {
        entry.refused = true;
    }
    log::warn!("[seen-local] {}: {CHANGED}", path.display());
    std::io::Error::other(CHANGED)
}

/// Asked once, when the turn of the file comes: nothing is downloaded over a
/// file saved while it waited. Not for a second attempt: a provider that writes
/// on the name itself has changed the file with its first.
pub fn check(path: &Path) -> std::io::Result<()> {
    let key = key(path);
    let Some(seen) = register().get(&key).map(|entry| entry.compared.seen) else {
        return Ok(());
    };
    // Read outside the lock: a slow disk must not hold the other downloads.
    if seen.is_still(&SeenLocal::now(path)) {
        return Ok(());
    }
    Err(refuse(path, &key))
}

/// Whether the file at `written` is shorter than the one at `path` and equal to
/// its first bytes, none included: what a cut upload of `path` leaves. A file
/// that cannot be read counts as one, since nothing shows that it is not. An
/// empty place, or something that is not a file, has nothing to compare.
pub(crate) fn is_only_its_beginning(written: &Path, path: &Path) -> bool {
    let compared = || -> std::io::Result<bool> {
        let whole = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        // A link the server sent is not the content of a file.
        let part = std::fs::symlink_metadata(written)?;
        if !whole.is_file() || !part.is_file() || part.len() >= whole.len() {
            return Ok(false);
        }
        let mut part = std::fs::File::open(written)?;
        let mut whole = std::fs::File::open(path)?;
        let (mut left, mut right) = (vec![0u8; 256 * 1024], vec![0u8; 256 * 1024]);
        loop {
            let read = match part.read(&mut left) {
                Ok(0) => return Ok(true),
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            whole.read_exact(&mut right[..read])?;
            if left[..read] != right[..read] {
                return Ok(false);
            }
        }
    };
    compared().unwrap_or_else(|error| {
        log::warn!(
            "[seen-local] {}: not compared with its download: {error}",
            path.display()
        );
        true
    })
}

/// Asked by every writer right before its finished file at `written` takes the
/// name `path`. A yes is given once: what is written there afterwards (a repair
/// of the file just downloaded) finds the download's own file, not the one that
/// was seen.
pub fn may_publish(written: &Path, path: &Path) -> std::io::Result<()> {
    answer(
        path,
        is_server_newer(path) && is_only_its_beginning(written, path),
    )
}

/// [`may_publish`] that reads the two files off the runtime. Only the reading:
/// it goes on when whoever awaits this gives up, and an answer given then would
/// use up the statement that the next attempt is asked about.
pub(crate) async fn may_publish_off_runtime(written: &Path, path: &Path) -> std::io::Result<()> {
    let only_its_beginning = is_server_newer(path) && {
        let (written, path) = (written.to_path_buf(), path.to_path_buf());
        tokio::task::spawn_blocking(move || is_only_its_beginning(&written, &path))
            .await
            .map_err(std::io::Error::other)?
    };
    answer(path, only_its_beginning)
}

fn is_server_newer(path: &Path) -> bool {
    register()
        .get(&key(path))
        .is_some_and(|entry| entry.compared.server_newer)
}

fn answer(path: &Path, only_its_beginning: bool) -> std::io::Result<()> {
    let key = key(path);
    if only_its_beginning {
        return Err(refuse(path, &key));
    }
    // Asked last: the reading above leaves time to save the file.
    check(path)?;
    register().remove(&key);
    Ok(())
}

/// [`may_publish`], then the rename of the finished file at `written`.
pub fn publish(written: &Path, path: &Path) -> std::io::Result<()> {
    may_publish(written, path)?;
    std::fs::rename(written, path)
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

    /// Every rename that ends a download asks first. A new one that does not is
    /// a place where a saved file is lost again.
    #[test]
    fn every_rename_of_a_download_asks_first() {
        const ASKS: [&str; 6] = [
            "may_publish(",
            "seen_local::publish(",
            "before_publish(",
            "check_content(",
            "publish_gate::ask(",
            "publish_without_replacing(",
        ];
        /// File, text of the line, and why it replaces no compared file.
        const NOT_A_DOWNLOAD: [(&str, &str, &str); 9] = [
            (
                "providers/directory.rs",
                "rename(&src, &dest)",
                "the remote side of a folder",
            ),
            (
                "providers/directory.rs",
                "staged.persist(&dest)",
                "the remote side of a folder",
            ),
            (
                "providers/oauth2.rs",
                "rename(original, &path)",
                "a token file",
            ),
            (
                "providers/mega.rs",
                "rename(&temp.0, local_path)",
                "a version the user picked",
            ),
            (
                "providers/mega_df.rs",
                "rename(&temp.0, local_path)",
                "a version the user picked",
            ),
            (
                "providers/atomic_write.rs",
                "rename(&other, &temp)",
                "the act of a test",
            ),
            (
                "aerorsync/tree_driver.rs",
                "dir.rename(&temp, dir, name)",
                "a whole folder, no comparison precedes it",
            ),
            (
                "providers/upload_cursor.rs",
                "rename(aside, source)",
                "a test server",
            ),
            (
                "providers/s3.rs",
                "rename(unnamed, dir.path().join(COPY_STAGING_LOCK))",
                "the lock of a temporary folder",
            ),
        ];
        fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_files(&path, found);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    found.push(path);
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![
            root.join("delta_sync_rsync.rs"),
            root.join("crypt_overlay_provider.rs"),
            root.join("compress_overlay_provider.rs"),
        ];
        rust_files(&root.join("providers"), &mut files);
        rust_files(&root.join("aerorsync"), &mut files);
        let (mut asked, mut missing) = (0, Vec::new());
        for file in files {
            let name = file.strip_prefix(&root).unwrap().to_string_lossy();
            let name = name.replace('\\', "/");
            if name.ends_with("tests.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&file).unwrap();
            let lines: Vec<&str> = source.lines().collect();
            let end = lines
                .windows(2)
                .position(|pair| pair[0] == "#[cfg(test)]" && pair[1].contains("mod tests"))
                .unwrap_or(lines.len());
            for (at, line) in lines[..end].iter().enumerate() {
                let renames = line.contains("fs::rename(")
                    || line.contains(".persist(")
                    || line.contains("dir.rename(");
                if !renames
                    || NOT_A_DOWNLOAD
                        .iter()
                        .any(|(of, text, _)| *of == name && line.contains(text))
                {
                    continue;
                }
                let before = lines[at.saturating_sub(24)..=at].join("\n");
                if ASKS.iter().any(|ask| before.contains(ask)) {
                    asked += 1;
                } else {
                    missing.push(format!("{name}:{}: {}", at + 1, line.trim()));
                }
            }
        }
        assert!(asked >= 12, "setup: only {asked} renames were found");
        assert!(missing.is_empty(), "no question before: {missing:#?}");
    }

    /// The writers of the delta downloads ask through the gate, and a refusal
    /// leaves the saved file and no temporary beside it.
    #[cfg(feature = "aerorsync")]
    #[tokio::test]
    async fn the_delta_writers_keep_a_saved_file() {
        use crate::aerorsync::streaming_writer::{write_atomic_chunked, StreamingAtomicWriter};
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"saved by the user").unwrap();
        let held = expect(&path, file(3, DAY_MS));
        for streaming in [true, false] {
            let error = if streaming {
                let mut writer = StreamingAtomicWriter::new(&path).await.unwrap();
                writer.write_all(b"new").await.unwrap();
                let ended = writer.finalize(None, None, None, None, false).await;
                ended.expect_err("the saved file was replaced")
            } else {
                write_atomic_chunked(&path, b"new", 1024, None, None, None)
                    .await
                    .expect_err("the saved file was replaced")
            };
            assert!(format!("{error:?}").contains(CHANGED), "{error:?}");
            assert_eq!(std::fs::read(&path).unwrap(), b"saved by the user");
            let left = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(left, 1, "a temporary was left (streaming: {streaming})");
        }
        drop(held);
        write_atomic_chunked(&path, b"new", 1024, None, None, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new", "nothing was stated");
    }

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
        let new = dir.path().join("a.txt.part");
        std::fs::write(&new, b"ab").unwrap();
        assert!(may_publish(&new, &path).is_ok(), "nobody stated anything");

        write_dated(&path, b"abc", DAY_MS);
        let held = expect(&path, file(3, DAY_MS));
        assert!(check(&path).is_ok(), "untouched");
        write_dated(&path, b"abd", DAY_MS + 5000);
        assert!(!was_refused(&path), "setup: not asked yet");
        assert!(
            may_publish(&new, &path).is_err(),
            "the saved file was replaced"
        );
        assert!(was_refused(&path), "another attempt would run");
        write_dated(&path, b"abc", DAY_MS);
        assert!(may_publish(&new, &path).is_ok(), "untouched again");
        write_dated(&path, b"repaired", DAY_MS + 9000);
        assert!(may_publish(&new, &path).is_ok(), "a yes is given once");
        drop(held);

        let held = expect(&path, file(3, DAY_MS));
        landed(&path);
        assert!(may_publish(&new, &path).is_ok(), "the repair was refused");
        drop(held);

        let missing = dir.path().join("b.txt");
        let _held = expect(&missing, SeenLocal::Absent);
        assert!(check(&missing).is_ok(), "still absent");
        std::fs::write(&missing, b"new").unwrap();
        assert!(check(&missing).is_err(), "the created file was replaced");
    }

    /// A download taken only because the server's copy is the newer one.
    fn newer(seen: SeenLocal) -> Compared {
        Compared {
            seen,
            server_newer: true,
        }
    }

    /// A cut upload leaves the first part of the file on the server, dated now.
    /// Taken as the newer copy it is refused every time it comes down, empty or
    /// not; a shorter file with other content is a change made there.
    #[test]
    fn the_beginning_of_the_local_file_never_replaces_it_as_the_newer_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        let new = dir.path().join("a.bin.part");
        // More than one block of the comparison.
        let whole: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        write_dated(&path, &whole, DAY_MS);
        let seen = file(whole.len() as u64, DAY_MS);
        for cut in [0, 1, 256 * 1024, 400_000, whole.len() - 1] {
            std::fs::write(&new, &whole[..cut]).unwrap();
            let held = expect(&path, newer(seen));
            for time in ["first", "next"] {
                let refused = publish(&new, &path).expect_err("the partial took its place");
                assert_eq!(refused.to_string(), CHANGED, "{cut} bytes, {time} time");
            }
            assert!(was_refused(&path), "{cut} bytes: another attempt would run");
            assert!(std::fs::read(&path).unwrap() == whole, "{cut} bytes");
            drop(held);
            let _held = expect(&path, seen);
            assert!(may_publish(&new, &path).is_ok(), "{cut} bytes, asked for");
        }

        let mut other = whole[..400_000].to_vec();
        other[399_999] ^= 1;
        let mut longer = whole.clone();
        longer.push(0);
        for (case, bytes) in [("shorter", &other), ("same", &whole), ("longer", &longer)] {
            std::fs::write(&new, bytes).unwrap();
            let _held = expect(&path, newer(seen));
            assert!(may_publish(&new, &path).is_ok(), "{case}: not a cut upload");
        }
        let _held = expect(&path, newer(seen));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&new, b"").unwrap();
        assert!(may_publish(&new, &path).is_ok(), "nothing to lose");
    }

    #[test]
    fn a_download_that_cannot_be_compared_does_not_replace_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"abc", DAY_MS);
        let _held = expect(&path, newer(file(3, DAY_MS)));
        assert!(may_publish(&dir.path().join("missing"), &path).is_err());
        assert!(was_refused(&path));
    }

    /// A download stopped while its finished file is compared gives no answer:
    /// the next attempt is still asked about the file the comparison saw.
    #[test]
    fn a_check_that_was_given_up_leaves_the_statement_to_the_next_attempt() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.txt");
            let new = dir.path().join("a.txt.part");
            write_dated(&path, b"abc", DAY_MS);
            std::fs::write(&new, b"the newer copy").unwrap();
            let _held = expect(&path, newer(file(3, DAY_MS)));

            // The only blocking thread is taken: the reading waits behind it.
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let parked = tokio::task::spawn_blocking(move || wait.recv());
            let mut check = Box::pin(crate::providers::content_check::before_publish(&new, &path));
            assert!(futures_util::poll!(check.as_mut()).is_pending(), "setup");
            drop(check);
            drop(release);
            let _ = parked.await.unwrap();
            // Queued behind the reading, so that has ended.
            tokio::task::spawn_blocking(|| ()).await.unwrap();

            write_dated(&path, b"saved by the user", DAY_MS + 5000);
            assert!(
                may_publish(&new, &path).is_err(),
                "the saved file was replaced"
            );
        });
    }

    /// The writers of the downloads, each through its own end.
    #[tokio::test]
    async fn the_writers_keep_the_file_their_download_only_begins() {
        use crate::providers::atomic_write::AtomicFile;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"the whole file", DAY_MS);
        let _held = expect(&path, newer(file(14, DAY_MS)));
        let mut writer = AtomicFile::new(path.to_str().unwrap()).await.unwrap();
        writer.write_all(b"the whole").await.unwrap();
        let kept = writer.commit().await.unwrap_err();
        assert_eq!(kept.to_string(), CHANGED);
        #[cfg(feature = "aerorsync")]
        {
            use crate::aerorsync::streaming_writer::{write_atomic_chunked, StreamingAtomicWriter};
            use tokio::io::AsyncWriteExt;
            let mut writer = StreamingAtomicWriter::new(&path).await.unwrap();
            writer.write_all(b"the whole").await.unwrap();
            let kept = writer.finalize(None, None, None, None, false).await;
            assert!(format!("{:?}", kept.unwrap_err()).contains(CHANGED));
            let kept = write_atomic_chunked(&path, b"the whole", 1024, None, None, None).await;
            assert!(format!("{:?}", kept.unwrap_err()).contains(CHANGED));
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"the whole file");
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 1, "a temporary was left");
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
