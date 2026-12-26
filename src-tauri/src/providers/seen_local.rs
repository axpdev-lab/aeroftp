//! What a comparison saw at the place a download is about to fill.
//!
//! A sync decides from a comparison and downloads later, sometimes hours later.
//! A file the user saved in between was replaced by the older copy of the
//! server. A sync states here what it saw, with [`expect`]; the download asks
//! [`check`] when its turn comes, and [`publish`] asks again as the last thing
//! before its file takes the name. When the place holds another file than the one
//! seen, that file stays, the download fails and the next comparison decides.
//!
//! A statement counts until a file has landed or its owner drops it: a rename that
//! failed leaves it as it was, so the retry is asked the same question. Two
//! statements on one place both count, and each ends alone: when the download of
//! one has landed and is over, the other may replace that file and no later one.
//!
//! A download the user asked for states nothing and replaces the file as always.
//! The register is one for the process, not a task-local: the last step of a
//! download can run in another task or on the blocking pool.
//!
//! Two gaps stay open: a download that writes on the file itself (in place, or by
//! the `rsync` program of the system) asks only before it starts, and nothing is
//! asked in the instant between the question and the rename.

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

/// The files a scan of this computer found, looked up by a path of the other
/// side.
pub struct ScannedLocals<'a> {
    exact: HashMap<&'a str, ScannedFile<'a>>,
    /// By [`same_place`]. `None`: more than one file.
    other_spellings: std::cell::OnceCell<HashMap<String, Option<ScannedFile<'a>>>>,
}

/// The size and the date, as [`SeenLocal::from_scan`] takes them.
type ScannedFile<'a> = (u64, Option<&'a str>);

/// Two paths with the same answer are one file on a disk that ignores case, or
/// the Unicode form of a name.
fn same_place(path: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    path.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

impl<'a> ScannedLocals<'a> {
    pub fn new(files: impl IntoIterator<Item = (&'a str, ScannedFile<'a>)>) -> Self {
        Self {
            exact: files.into_iter().collect(),
            other_spellings: std::cell::OnceCell::new(),
        }
    }

    /// What the scan saw at the place a file named `path` is about to fill. With
    /// no file of that name it is the one spelled in another way (`Foo.txt` here,
    /// `foo.txt` on the server): on Windows and on a Mac they are the same place,
    /// and "nothing was there" refused the download in every run. Where they are
    /// two places this one is empty, so nothing is asked, and a file created there
    /// since is not the one stated.
    pub fn at(&self, path: &str) -> SeenLocal {
        let found = self.exact.get(path).copied().or_else(|| {
            self.other_spellings
                .get_or_init(|| {
                    let mut by_place = HashMap::new();
                    for (path, file) in &self.exact {
                        by_place
                            .entry(same_place(path))
                            .and_modify(|one| *one = None)
                            .or_insert(Some(*file));
                    }
                    by_place
                })
                .get(&same_place(path))
                .copied()
                .flatten()
        });
        SeenLocal::from_scan(found)
    }
}

struct Entry {
    owner: u64,
    seen: SeenLocal,
    refused: bool,
    /// A download has opened the file itself to write in it.
    written: bool,
    /// A download has landed: its own repair may replace what is there.
    landed: bool,
}

static EXPECTED: LazyLock<Mutex<HashMap<PathBuf, Vec<Entry>>>> = LazyLock::new(Mutex::default);
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

fn register() -> MutexGuard<'static, HashMap<PathBuf, Vec<Entry>>> {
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
        let others_wait = {
            let mut register = register();
            let Some(entries) = register.get_mut(&self.path) else {
                return;
            };
            entries.retain(|entry| entry.owner != self.owner);
            if entries.is_empty() {
                register.remove(&self.path);
                return;
            }
            entries.iter().any(|entry| entry.landed)
        };
        // This download is over. What it left is what the others may replace.
        if others_wait {
            let now = SeenLocal::now(&self.path);
            for entry in register().get_mut(&self.path).into_iter().flatten() {
                if std::mem::take(&mut entry.landed) {
                    entry.seen = now;
                }
            }
        }
    }
}

/// The download that fills `path` may replace `seen` and nothing else.
pub fn expect(path: &Path, seen: SeenLocal) -> Expectation {
    #[cfg(feature = "aerorsync")]
    crate::aerorsync::streaming_writer::set_publish_gate(check, landed);
    let path = key(path);
    let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
    register().entry(path.clone()).or_default().push(Entry {
        owner,
        seen,
        refused: false,
        written: false,
        landed: false,
    });
    Expectation { path, owner }
}

/// For a download that goes on from a part and that no comparison preceded: it
/// may replace what is there now. `None` when a sync already said what it saw.
pub fn expect_as_it_is(path: &Path) -> Option<Expectation> {
    let known = register()
        .get(&key(path))
        .is_some_and(|entries| entries.iter().any(|entry| !entry.landed));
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

/// Whether `path` still holds what every statement on it saw. Asked when the turn
/// of the file comes, so that nothing is downloaded over a file saved while it
/// waited, and by [`replace`]. A second attempt does not ask before it starts: in
/// place, the first has changed the file.
pub fn check(path: &Path) -> std::io::Result<()> {
    let key = key(path);
    if !register().contains_key(&key) {
        return Ok(());
    }
    // Read outside the lock: a slow disk must not hold the other downloads.
    let now = SeenLocal::now(path);
    let mut changed = false;
    for entry in register().get_mut(&key).into_iter().flatten() {
        if !entry.landed && !entry.seen.is_still(&now) {
            entry.refused = true;
            changed = true;
        }
    }
    if changed {
        return Err(refuse(path));
    }
    Ok(())
}

/// For a step that takes away the file at `path` (a delete, a move to the backup
/// folder) and knows itself what the comparison `seen` there: nothing is stated.
pub(crate) fn unchanged(path: &Path, seen: SeenLocal) -> std::io::Result<()> {
    if seen.is_still(&SeenLocal::now(path)) {
        return Ok(());
    }
    Err(refuse(path))
}

/// [`check`], then `act`, which puts the download's own file at `path`. The
/// statements end only when it did: what is written there afterwards (a repair of
/// the file just downloaded) finds that file, not the one that was seen.
pub fn replace<T>(path: &Path, act: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    check(path)?;
    let done = act()?;
    landed(path);
    Ok(done)
}

/// The last step of a download: the finished file at `written` takes the name
/// `path`, if what is there may be replaced.
pub fn publish(written: &Path, path: &Path) -> std::io::Result<()> {
    replace(path, || std::fs::rename(written, path))
}

/// [`publish`] for async callers. It ends as a whole also when its await is
/// dropped, so a rename that ran is never without its [`landed`].
pub async fn publish_off_runtime(written: &Path, path: &Path) -> std::io::Result<()> {
    let (written, path) = (written.to_path_buf(), path.to_path_buf());
    tokio::task::spawn_blocking(move || publish(&written, &path))
        .await
        .map_err(std::io::Error::other)?
}

/// The download to `path` has ended: what is there is its own file, which a
/// repair may replace. For the writers that never ask [`replace`].
pub fn landed(path: &Path) {
    for entry in register().get_mut(&key(path)).into_iter().flatten() {
        entry.landed = true;
        entry.refused = false;
        entry.written = false;
    }
}

/// A download has opened `path` itself (in place) and emptied it: what is there
/// from now on is its own.
pub fn written_in_place(path: &Path) {
    for entry in register().get_mut(&key(path)).into_iter().flatten() {
        entry.written = !entry.landed;
    }
}

/// A download to `path` failed. A part it wrote on the file itself is what the
/// next one may replace, not the file that was seen before it. A download that
/// opened nothing changes nothing: a file saved meanwhile is still the user's.
pub async fn left_in_part(path: &Path) {
    let key = key(path);
    if !register().contains_key(&key) {
        return;
    }
    super::atomic_write::settle_inplace_opens(path).await;
    let written = register()
        .get(&key)
        .is_some_and(|entries| entries.iter().any(|entry| entry.written));
    if !written {
        return;
    }
    // The last write can still be landing when the download has given up. Not
    // waited for longer than two seconds: something else may keep writing there.
    let mut now = SeenLocal::now(path);
    for _ in 0..200 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let again = SeenLocal::now(path);
        if again == now {
            break;
        }
        now = again;
    }
    for entry in register().get_mut(&key).into_iter().flatten() {
        if std::mem::take(&mut entry.written) {
            entry.seen = now;
        }
    }
}

/// Whether the download to `path` was refused here: another attempt would read
/// the whole file again for the same answer.
pub fn was_refused(path: &Path) -> bool {
    register()
        .get(&key(path))
        .is_some_and(|entries| entries.iter().any(|entry| entry.refused))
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

    /// Every rename that ends a download goes through [`replace`], which asks as
    /// the step before it. A new one that does not is a place where a saved file
    /// is lost again.
    #[test]
    fn every_rename_of_a_download_asks_first() {
        const ASKS: [&str; 4] = [
            "seen_local::publish(",
            "seen_local::publish_off_runtime(",
            "seen_local::replace(",
            "publish_through_gate(",
        ];
        /// File, text of the line, and why it replaces no compared file.
        const NOT_A_DOWNLOAD: [(&str, &str, &str); 10] = [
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
            (
                "providers/seen_local.rs",
                "replace(path, || std::fs::rename(written, path))",
                "the one that asks",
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
                if line.trim_start().starts_with("//") {
                    continue;
                }
                asked += usize::from(ASKS.iter().any(|ask| line.contains(ask)));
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
                // The question is the call the rename is handed to.
                let call = lines[at.saturating_sub(2)..=at].join("\n");
                if !call.contains("publish_through_gate(") {
                    missing.push(format!("{name}:{}: {}", at + 1, line.trim()));
                }
            }
        }
        assert!(asked >= 17, "setup: only {asked} questions were found");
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

    /// `Foo.txt` here and `foo.txt` on the server are one place on Windows and on a
    /// Mac. The scan is asked for the server's name and answers with the file there.
    #[test]
    fn a_name_spelled_in_another_way_is_the_file_the_scan_saw() {
        let date = Some("2026-01-02T03:04:05");
        let scanned = ScannedLocals::new([
            ("Docs/Foo.txt", (1, date)),
            ("caff\u{e8}.txt", (2, date)),
            ("two.txt", (3, date)),
            ("Two.txt", (4, date)),
        ]);
        let seen = |size| SeenLocal::from_scan(Some((size, date)));
        for (path, expected) in [
            ("Docs/Foo.txt", seen(1)),
            ("docs/foo.txt", seen(1)),
            ("caffe\u{300}.txt", seen(2)),
            ("CAFFE\u{300}.TXT", seen(2)),
            ("Two.txt", seen(4)),
            // Two files differ only in case: the disk tells them apart, and
            // neither is at this name.
            ("TWO.txt", SeenLocal::Absent),
            ("other.txt", SeenLocal::Absent),
        ] {
            assert_eq!(scanned.at(path), expected, "{path}");
        }

        // What `foo.txt` opens on a disk that ignores case is `Foo.txt`: here the
        // same file under the server's name.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.txt");
        write_dated(&path, b"abc", DAY_MS);
        let day = chrono::DateTime::from_timestamp_millis(DAY_MS).unwrap();
        let day = day.format("%Y-%m-%dT%H:%M:%S").to_string();
        let scanned = ScannedLocals::new([("Foo.txt", (3, Some(day.as_str())))]);
        let _held = expect(&path, scanned.at("foo.txt"));
        assert!(check(&path).is_ok(), "refused in every run");
        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        assert!(check(&path).is_err(), "a saved file is kept there too");
    }

    #[test]
    fn only_the_file_the_comparison_saw_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let arrived = dir.path().join("arrived");
        let publish_new = || {
            std::fs::write(&arrived, b"new").unwrap();
            publish(&arrived, &path)
        };
        assert!(publish_new().is_ok(), "nobody stated anything");

        write_dated(&path, b"abc", DAY_MS);
        let held = expect(&path, file(3, DAY_MS));
        assert!(check(&path).is_ok(), "untouched");
        write_dated(&path, b"abd", DAY_MS + 5000);
        assert!(!was_refused(&path), "setup: not asked yet");
        assert!(publish_new().is_err(), "the saved file was replaced");
        assert_eq!(std::fs::read(&path).unwrap(), b"abd");
        assert!(was_refused(&path), "another attempt would run");
        write_dated(&path, b"abc", DAY_MS);
        assert!(publish_new().is_ok(), "untouched again");
        assert!(publish_new().is_ok(), "the repair was refused");
        drop(held);

        write_dated(&path, b"abc", DAY_MS + 5000);
        let held = expect(&path, file(3, DAY_MS));
        landed(&path);
        assert!(publish_new().is_ok(), "the repair was refused");
        drop(held);

        let missing = dir.path().join("b.txt");
        let _held = expect(&missing, SeenLocal::Absent);
        assert!(check(&missing).is_ok(), "still absent");
        std::fs::write(&missing, b"new").unwrap();
        assert!(check(&missing).is_err(), "the created file was replaced");
    }

    /// A rename that failed has replaced nothing: the retry is asked about the
    /// same file, and one saved meanwhile stays.
    #[test]
    fn a_failed_publication_keeps_the_statement_for_the_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (path, arrived) = (dir.path().join("a.txt"), dir.path().join("arrived"));
        write_dated(&path, b"abc", DAY_MS);
        let _held = expect(&path, file(3, DAY_MS));
        let failed = publish(&arrived, &path).unwrap_err();
        assert_eq!(failed.kind(), std::io::ErrorKind::NotFound, "setup");
        assert!(!was_refused(&path), "a retry may help");
        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        std::fs::write(&arrived, b"new").unwrap();
        let kept = publish(&arrived, &path).unwrap_err();
        assert!(kept.to_string().contains(CHANGED), "{kept}");
        assert_eq!(std::fs::read(&path).unwrap(), b"saved by the user");
        assert!(arrived.exists(), "the caller's to remove");
    }

    /// A request on a path another one is filling does not take over what that
    /// one said: refused or dropped, it leaves the first protected, and a newer
    /// state it saw does not let the first replace it.
    #[test]
    fn a_second_statement_does_not_replace_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"abc", DAY_MS);
        let _first = expect(&path, file(3, DAY_MS));

        let refused = expect(&path, SeenLocal::Absent);
        assert!(check(&path).is_err(), "setup: the second is refused");
        drop(refused);
        assert!(!was_refused(&path), "the first was not");
        assert!(check(&path).is_ok(), "the first goes on");

        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        assert!(check(&path).is_err(), "the first lost its statement");
        let newer = expect(&path, SeenLocal::now(&path));
        assert!(check(&path).is_err(), "the first may not replace it");
        drop(newer);
    }

    /// Two downloads fill one path. When the first has landed and is over, the
    /// second may replace its file, and not one the user saved after it.
    #[test]
    fn a_file_saved_after_another_download_landed_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (path, arrived) = (dir.path().join("a.txt"), dir.path().join("arrived"));
        let publish_new = |bytes: &[u8]| {
            std::fs::write(&arrived, bytes).unwrap();
            publish(&arrived, &path)
        };
        for saved in [false, true] {
            write_dated(&path, b"abc", DAY_MS);
            let first = expect(&path, file(3, DAY_MS));
            let _second = expect(&path, file(3, DAY_MS));
            publish_new(b"from the first").unwrap();
            // Its own last steps: a repair, and the date of the server.
            publish_new(b"repaired").unwrap();
            write_dated(&path, b"repaired", DAY_MS + 5000);
            drop(first);
            if saved {
                write_dated(&path, b"saved by the user", DAY_MS + 9000);
            }
            assert_eq!(publish_new(b"from the second").is_err(), saved);
            let kept: &[u8] = if saved {
                b"saved by the user"
            } else {
                b"from the second"
            };
            assert_eq!(std::fs::read(&path).unwrap(), kept);
        }
    }

    /// What a failed download wrote on the file itself is replaced by the next
    /// one, and nothing else is: not a file the user saved over that part, nor one
    /// saved while a download failed that had opened nothing.
    #[tokio::test]
    async fn a_part_left_in_place_is_replaced_and_a_saved_file_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"arrived", DAY_MS);
        let _held = expect(&path, file(7, DAY_MS));

        let writer =
            crate::providers::atomic_write::AtomicFile::new_in(path.to_str().unwrap(), true)
                .await
                .unwrap();
        std::fs::write(&path, b"arr").unwrap();
        drop(writer);
        assert!(
            check(&path).is_err(),
            "setup: another file than the one seen"
        );
        left_in_part(&path).await;
        assert!(check(&path).is_ok(), "the next attempt was refused");

        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        left_in_part(&path).await;
        assert!(check(&path).is_err(), "the saved file was replaced");
    }

    /// The folder providers read a file of this computer or of the network. One
    /// that breaks off half way leaves the file that was there, so the attempt that
    /// follows, asked about the same file, goes through.
    #[tokio::test]
    async fn a_folder_download_that_breaks_off_leaves_the_file_for_the_next_attempt() {
        use crate::providers::directory::DirectoryProvider;
        use crate::providers::peer::{PeerProvider, PeerProviderConfig};
        use crate::providers::StorageProvider;
        use futures_util::FutureExt;

        let served = tempfile::tempdir().unwrap();
        let body: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
        std::fs::write(served.path().join("a.bin"), &body).unwrap();
        let providers: [(&str, Box<dyn StorageProvider>); 2] = [
            (
                "directory",
                Box::new(DirectoryProvider::local(served.path().to_path_buf())),
            ),
            (
                "peer",
                Box::new(PeerProvider::new(PeerProviderConfig {
                    friend_afid: "AFID1testtesttesttesttesttesttest".to_string(),
                    friend_alias: "Carol".to_string(),
                    namespace_id: "8ce68153".to_string(),
                    replica_root: served.path().to_path_buf(),
                    role: "replicator".to_string(),
                })),
            ),
        ];
        for (name, mut provider) in providers {
            provider.connect().await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.bin");
            let to = path.to_str().unwrap();
            write_dated(&path, b"compared", DAY_MS);
            let _held = expect(&path, file(8, DAY_MS));

            // Ends at the first piece written, as a dropped connection does.
            let breaks: Box<dyn Fn(u64, u64) + Send> =
                Box::new(|done, total| panic!("setup: broken off at {done} of {total}"));
            let broken =
                std::panic::AssertUnwindSafe(provider.download("/a.bin", to, Some(breaks)))
                    .catch_unwind()
                    .await;
            assert!(broken.is_err(), "{name}: setup: it did not break off");
            assert!(
                std::fs::read(&path).unwrap() == b"compared",
                "{name}: the file that was there is gone"
            );

            check(&path).unwrap_or_else(|e| panic!("{name}: the next attempt: {e}"));
            provider.download("/a.bin", to, None).await.unwrap();
            assert!(std::fs::read(&path).unwrap() == body, "{name}: not whole");
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                1,
                "{name}: a temporary was left"
            );
        }
    }

    #[test]
    fn a_file_is_taken_away_only_as_it_was_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"abc", DAY_MS);
        assert!(unchanged(&path, file(3, DAY_MS)).is_ok(), "untouched");
        assert!(unchanged(&path, file(3, DAY_MS - 5000)).is_err(), "saved");
        assert!(unchanged(&path, SeenLocal::Absent).is_err(), "created");
        assert!(check(&path).is_ok(), "nothing is stated for a download");
        std::fs::remove_file(&path).unwrap();
        assert!(unchanged(&path, file(3, DAY_MS)).is_ok(), "already gone");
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
