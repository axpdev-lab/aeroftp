//! What a comparison saw at the place a download is about to fill.
//!
//! A sync decides from a comparison and downloads later, sometimes hours later.
//! A file the user saved in between was replaced by the older copy of the
//! server. A sync states here what it saw, with [`expect`]; the download asks
//! [`check`] when its turn comes, and [`publish`] asks again as the last thing
//! before its file takes the name. When the place holds another file than the one
//! seen, that file stays, the download fails and the next comparison decides.
//!
//! A two-way sync that takes the copy of the server only because it is the newer
//! one states that too ([`Compared::taken_as_newer`]). An upload that was cut leaves
//! the first part of the file on the server, dated now: the next comparison read
//! it as the newer copy, and it replaced the whole file. With that statement
//! [`Publication`] looks at the finished download as well, and keeps the local
//! file when the download is only its beginning.
//!
//! A statement counts until its owner drops it, and no sooner than the rename that
//! was already asked for by then ([`Publication`]). A rename that failed leaves it
//! as it was, so the retry is asked the same question. After one that ran, every
//! statement on the place is about the file it put there, as read when it was
//! published: a repair, or the other download of two, may replace that file and no
//! later one. Its date is read again right after the writer has closed it: some
//! disks settle it only then ([`Publication::publish_and_close`]).
//!
//! A download the user asked for states nothing and replaces the file as always,
//! except where a run that still goes on has a statement: a file changed since is
//! then kept until the run has ended.
//! The register is one for the process, not a task-local: the last step of a
//! download can run in another task or on the blocking pool.
//!
//! Three gaps stay open: a download that writes on the file itself (in place, or by
//! the `rsync` program of the system) asks only before it starts, nothing is asked
//! in the instant between the question and the rename, and a file of the same size
//! written over the downloaded one in the instant its writer closes it passes for
//! that one. The first kind has no finished file to look at either, so in place
//! (`--inplace`) a cut upload still replaces the file. In a compressed folder the
//! content itself shows the cut, and `compress_overlay_provider` refuses it.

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

/// [`Compared`] as the page sends it: no size, no file.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeenLocalParam {
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub modified_ms: Option<i64>,
    /// See [`Compared`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found_as: Option<String>,
    /// See [`Compared::taken_as_newer`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub server_newer: bool,
}

impl From<SeenLocalParam> for Compared {
    fn from(param: SeenLocalParam) -> Self {
        let seen = match param.size {
            Some(size) => SeenLocal::File {
                size,
                modified_ms: param.modified_ms,
            },
            None => SeenLocal::Absent,
        };
        Compared {
            seen,
            found_as: param.found_as,
            server_newer: param.server_newer,
        }
    }
}

/// What a comparison saw at a destination, and under which name. A file it found
/// spelled in another way (`Foo.txt` for the server's `foo.txt`) is at the
/// destination on Windows and on a Mac; on a disk that tells the two apart nothing
/// was there. Only the disk knows, so it is asked when the statement is made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compared {
    seen: SeenLocal,
    /// The other spelling, relative to the folder that was compared.
    found_as: Option<String>,
    server_newer: bool,
}

impl From<SeenLocal> for Compared {
    fn from(seen: SeenLocal) -> Self {
        Compared {
            seen,
            found_as: None,
            server_newer: false,
        }
    }
}

impl Compared {
    /// `newer`: the server's copy was taken only because it is the newer one, in a
    /// sync that goes both ways. Not when the user said that the server wins.
    pub fn taken_as_newer(mut self, newer: bool) -> Self {
        self.server_newer = newer;
        self
    }

    fn at(&self, path: &Path) -> SeenLocal {
        let elsewhere = self.found_as.as_deref().is_some_and(|name| {
            !respelled(path, name)
                .is_some_and(|other| same_file::is_same_file(path, other).unwrap_or(false))
        });
        if elsewhere {
            SeenLocal::Absent
        } else {
            self.seen
        }
    }
}

/// `path` with its last names replaced by those of `name`, as many as it has.
fn respelled(path: &Path, name: &str) -> Option<PathBuf> {
    let name = Path::new(name);
    let mut root = path;
    for part in name.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return None;
        }
        root = root.parent()?;
    }
    Some(root.join(name))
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
        Self::of(&meta)
    }

    fn of(meta: &std::fs::Metadata) -> Self {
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
    /// By [`same_place`], the name in the scan. `None`: more than one file.
    other_spellings: std::cell::OnceCell<HashMap<String, Option<&'a str>>>,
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
    /// no file of that name it is the one spelled in another way, and says so
    /// ([`Compared`]): "nothing was there" refused the download in every run on
    /// Windows and on a Mac, where they are the same place.
    pub fn at(&self, path: &str) -> Compared {
        if let Some(file) = self.exact.get(path) {
            return SeenLocal::from_scan(Some(*file)).into();
        }
        let other = self
            .other_spellings
            .get_or_init(|| {
                let mut by_place = HashMap::new();
                for path in self.exact.keys() {
                    by_place
                        .entry(same_place(path))
                        .and_modify(|one| *one = None)
                        .or_insert(Some(*path));
                }
                by_place
            })
            .get(&same_place(path))
            .copied()
            .flatten();
        Compared {
            seen: SeenLocal::from_scan(other.and_then(|name| self.exact.get(name).copied())),
            found_as: other.map(str::to_string),
            server_newer: false,
        }
    }
}

struct Entry {
    owner: u64,
    seen: SeenLocal,
    /// See [`Compared::taken_as_newer`]. It is about the file that was compared,
    /// so it ends when a download replaces that one or writes on it.
    server_newer: bool,
    refused: bool,
    /// A download has opened the file itself to write in it.
    written: bool,
    /// `seen` is the file a download has put there, no longer the compared one.
    arrived: bool,
    /// How many [`Publication`]s rely on this.
    publications: usize,
    /// Its owner has dropped it: it counts only for those publications.
    over: bool,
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
        end(&self.path, |entry| entry.over |= entry.owner == self.owner);
    }
}

/// Applies `change` to the statements on `key`, and removes those that nobody
/// needs any longer.
fn end(key: &Path, change: impl FnMut(&mut Entry)) {
    let mut register = register();
    let Some(entries) = register.get_mut(key) else {
        return;
    };
    entries.iter_mut().for_each(change);
    entries.retain(|entry| !entry.over || entry.publications > 0);
    if entries.is_empty() {
        register.remove(key);
    }
}

/// The download that fills `path` may replace `seen` and nothing else.
pub fn expect(path: &Path, seen: impl Into<Compared>) -> Expectation {
    #[cfg(feature = "aerorsync")]
    crate::aerorsync::streaming_writer::set_publish_gate(gate);
    let path = key(path);
    let compared = seen.into();
    let (seen, server_newer) = (compared.at(&path), compared.server_newer);
    let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
    register().entry(path.clone()).or_default().push(Entry {
        owner,
        seen,
        server_newer,
        refused: false,
        written: false,
        arrived: false,
        publications: 0,
        over: false,
    });
    Expectation { path, owner }
}

/// For a download that goes on from a part and that no comparison preceded: it
/// may replace what is there now. `None` when a sync already said what it saw.
pub fn expect_as_it_is(path: &Path) -> Option<Expectation> {
    let known = register()
        .get(&key(path))
        .is_some_and(|entries| entries.iter().any(|entry| !entry.over));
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
/// waited, and by [`Publication::replace`]. A second attempt does not ask before it
/// starts: in place, the first has changed the file.
pub fn check(path: &Path) -> std::io::Result<()> {
    check_for(path, &[])
}

/// [`check`], where the statements of `owners` count also after their end.
fn check_for(path: &Path, owners: &[u64]) -> std::io::Result<()> {
    let key = key(path);
    if !register().contains_key(&key) {
        return Ok(());
    }
    // Read outside the lock: a slow disk must not hold the other downloads.
    let now = SeenLocal::now(path);
    let mut changed = false;
    for entry in register().get_mut(&key).into_iter().flatten() {
        let counts = !entry.over || owners.contains(&entry.owner);
        if counts && !entry.seen.is_still(&now) {
            entry.refused = true;
            changed = true;
        }
    }
    if changed {
        return Err(refuse(path));
    }
    Ok(())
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

/// For a step that takes away the file at `path` (a delete, a move to the backup
/// folder) and knows itself what the comparison `seen` there: nothing is stated.
pub(crate) fn unchanged(path: &Path, seen: Compared) -> std::io::Result<()> {
    if seen.at(path).is_still(&SeenLocal::now(path)) {
        return Ok(());
    }
    Err(refuse(path))
}

/// The last step of a download, from the moment it can no longer be called back.
/// The rename runs on the blocking pool, and it runs also when the download that
/// asked for it is dropped, with its [`Expectation`], while it waits for its turn:
/// the statements that stood when this was made count until this ends. Made
/// before the first await that the drop does not stop.
#[must_use = "dropped at once, it keeps nothing"]
pub struct Publication {
    path: PathBuf,
    owners: Vec<u64>,
}

impl Publication {
    pub fn of(path: &Path) -> Self {
        let mut owners = Vec::new();
        for entry in register().get_mut(&key(path)).into_iter().flatten() {
            if !entry.over {
                entry.publications += 1;
                owners.push(entry.owner);
            }
        }
        Self {
            path: path.to_path_buf(),
            owners,
        }
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The finished file at `written` takes the name, if what is there may be
    /// replaced.
    pub fn publish(&self, written: &Path) -> std::io::Result<()> {
        self.publish_and_close(written, || {})
    }

    /// [`Self::publish`] for a writer that holds the file until it has its name:
    /// `close` ends that hold, and runs only when the file has taken the name. A
    /// disk can give a written file its date only then (the SMB client of Linux, FAT
    /// on Windows), and with the one read at the rename the file would pass for one
    /// the user saved since.
    pub fn publish_and_close(&self, written: &Path, close: impl FnOnce()) -> std::io::Result<()> {
        self.replace(written, || std::fs::rename(written, &self.path), close)
    }

    /// Refuses the finished download at `written` when a statement took it for the
    /// newer copy and it is only the beginning of the file it would replace.
    fn not_a_cut_copy(&self, written: &Path, key: &Path) -> std::io::Result<()> {
        let asks = |entry: &Entry| {
            entry.server_newer && (!entry.over || self.owners.contains(&entry.owner))
        };
        let asked = register()
            .get(key)
            .is_some_and(|entries| entries.iter().any(asks));
        if !asked || !is_only_its_beginning(written, &self.path) {
            return Ok(());
        }
        for entry in register().get_mut(key).into_iter().flatten() {
            entry.refused |= asks(entry);
        }
        Err(refuse(&self.path))
    }

    /// The question, then `act`, which moves `written` to the name. From then on
    /// every statement there is about that file. It is read here, not where a
    /// later step finds it: by then the user may have saved another. Then `close`:
    /// what it changes in the file is not the user's, what was changed before it is.
    fn replace(
        &self,
        written: &Path,
        act: impl FnOnce() -> std::io::Result<()>,
        close: impl FnOnce(),
    ) -> std::io::Result<()> {
        let key = key(&self.path);
        self.not_a_cut_copy(written, &key)?;
        // Asked last: the reading above leaves time to save the file.
        check_for(&self.path, &self.owners)?;
        if !register().contains_key(&key) {
            act()?;
            close();
            return Ok(());
        }
        let finished = Finished::open(written);
        check_for(&self.path, &self.owners)?;
        act()?;
        let published = finished.state();
        for entry in register().get_mut(&key).into_iter().flatten() {
            entry.arrives(published);
        }
        #[cfg(test)]
        published_hook::run(published_hook::At::Published, &self.path);
        let untouched = finished.read() == Some(published);
        close();
        #[cfg(test)]
        published_hook::run(published_hook::At::Closing, &self.path);
        if let Some(closed) = finished.read().filter(|_| untouched) {
            for entry in register().get_mut(&key).into_iter().flatten() {
                if entry.arrived && entry.seen == published {
                    entry.seen = closed;
                }
            }
        }
        Ok(())
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        if !self.owners.is_empty() {
            end(&key(&self.path), |entry| {
                if self.owners.contains(&entry.owner) {
                    entry.publications -= 1;
                }
            });
        }
    }
}

impl Entry {
    fn arrives(&mut self, seen: SeenLocal) {
        self.seen = seen;
        self.server_newer = false;
        self.arrived = true;
        self.refused = false;
        self.written = false;
    }
}

/// A finished download that is about to take its name.
struct Finished {
    state: SeenLocal,
    file: Option<std::fs::File>,
}

impl Finished {
    fn open(written: &Path) -> Self {
        #[cfg(test)]
        published_hook::run(published_hook::At::Opening, written);
        // Not a link: it can lead to something that does not open.
        let is_file = std::fs::symlink_metadata(written).is_ok_and(|meta| meta.is_file());
        Self {
            state: SeenLocal::now(written),
            file: is_file.then(|| std::fs::File::open(written).ok()).flatten(),
        }
    }

    /// The file itself, whatever has its name by now. Its date is read again: a
    /// network disk can answer with the date of this computer until the rename, and
    /// with its own from then on.
    fn state(&self) -> SeenLocal {
        self.read().unwrap_or(self.state)
    }

    /// `None`: the file could not be opened or read, or has another size.
    fn read(&self) -> Option<SeenLocal> {
        let meta = self.file.as_ref()?.metadata().ok()?;
        matches!(self.state, SeenLocal::File { size, .. } if meta.len() == size)
            .then(|| SeenLocal::of(&meta))
    }
}

/// The last step of a download: the finished file at `written` takes the name
/// `path`, if what is there may be replaced.
pub fn publish(written: &Path, path: &Path) -> std::io::Result<()> {
    Publication::of(path).publish(written)
}

/// [`publish`] for async callers. It ends as a whole also when its await is
/// dropped, and with it the statement of whoever awaited it.
pub async fn publish_off_runtime(written: &Path, path: &Path) -> std::io::Result<()> {
    let (written, publication) = (written.to_path_buf(), Publication::of(path));
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        super::atomic_write::hold_in_tests(publication.path());
        publication.publish(&written)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Where a test acts around the close of a published file by its writer.
#[cfg(test)]
pub(crate) mod published_hook {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// `Published`: the file has its name and its writer still holds it. `Closing`:
    /// as a part of the close.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(crate) enum At {
        Opening,
        Published,
        Closing,
    }

    type Act = Box<dyn FnOnce() + Send>;
    static ACTS: Mutex<Vec<(At, PathBuf, Act)>> = Mutex::new(Vec::new());

    /// `act` runs once, for the next file that takes the name `path`.
    pub(crate) fn set(at: At, path: &Path, act: impl FnOnce() + Send + 'static) {
        let act: Act = Box::new(act);
        ACTS.lock().unwrap().push((at, path.to_path_buf(), act));
    }

    pub(super) fn run(now: At, path: &Path) {
        let act = {
            let mut acts = ACTS.lock().unwrap();
            let set = |(at, held, _): &(At, PathBuf, Act)| *at == now && held == path;
            let first = acts.iter().position(set);
            first.map(|first| acts.remove(first).2)
        };
        if let Some(act) = act {
            act();
        }
    }
}

/// [`Publication`] for the delta writers, which name no type of this module. It
/// also asks the [`Recall`] of the download, just before the rename.
#[cfg(feature = "aerorsync")]
fn gate(written: &Path, path: &Path) -> crate::aerorsync::streaming_writer::Publish {
    let (written, publication) = (written.to_path_buf(), Publication::of(path));
    let recall = RECALL.try_with(Recall::clone).ok();
    Box::new(move |rename, close| {
        let rename = || match &recall {
            Some(recall) => recall.publish(rename),
            None => rename(),
        };
        publication.replace(&written, rename, close)
    })
}

tokio::task_local! {
    static RECALL: Recall;
}

/// Decides between the rename that ends a delta download and the Stop of the user.
/// The rename runs on the blocking pool, also when its download is dropped: without
/// this, a download reported as stopped could replace the file all the same.
#[derive(Clone, Default)]
pub(crate) struct Recall(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl Recall {
    const OPEN: u8 = 0;
    #[cfg(feature = "aerorsync")]
    const PUBLISHED: u8 = 1;
    const CALLED_BACK: u8 = 2;

    /// Run `download`, which then publishes its file only while it is not called
    /// back.
    pub(crate) async fn scope<T>(&self, download: impl std::future::Future<Output = T>) -> T {
        #[cfg(feature = "aerorsync")]
        crate::aerorsync::streaming_writer::set_publish_gate(gate);
        RECALL.scope(self.clone(), download).await
    }

    /// Whether the download can still be dropped: nothing is renamed from now on.
    /// `false` when its rename has begun: its result counts.
    pub(crate) fn call_back(&self) -> bool {
        self.moves(Self::OPEN, Self::CALLED_BACK)
    }

    fn moves(&self, from: u8, to: u8) -> bool {
        self.0
            .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// `rename`, unless the download was called back. One that failed leaves the
    /// download as it was: what it does next can be stopped.
    #[cfg(feature = "aerorsync")]
    fn publish(&self, rename: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
        if !self.moves(Self::OPEN, Self::PUBLISHED) {
            return Err(std::io::Error::other("the download was stopped"));
        }
        let renamed = rename();
        if renamed.is_err() {
            self.moves(Self::PUBLISHED, Self::OPEN);
        }
        renamed
    }
}

/// Whether a statement on `path` still counts, for a [`Publication`] too.
#[cfg(test)]
pub(super) fn is_expected(path: &Path) -> bool {
    register().contains_key(&key(path))
}

/// Whether an error is the refusal of this module.
pub(crate) fn is_refusal(error: &std::io::Error) -> bool {
    error.to_string() == CHANGED
}

/// The download to `path` has ended. One that was published has said which file
/// that is; for a writer that never asks (in place, the `rsync` program) it is the
/// file there now.
pub fn landed(path: &Path) {
    let key = key(path);
    let unsaid = |entries: &Vec<Entry>| entries.iter().all(|entry| !entry.arrived);
    if !register().get(&key).is_some_and(unsaid) {
        return;
    }
    let now = SeenLocal::now(path);
    if let Some(entries) = register().get_mut(&key).filter(|entries| unsaid(entries)) {
        entries.iter_mut().for_each(|entry| entry.arrives(now));
    }
}

/// Gives the file a download has just put at `path` its date, in seconds from the
/// Unix epoch. Where a statement stands, a file the user saved since keeps its own
/// date: with the server's it would pass for the downloaded one.
pub(crate) fn date(path: &Path, seconds: i64) {
    let set = || filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(seconds, 0));
    let key = key(path);
    if !register().contains_key(&key) {
        let _ = set();
        return;
    }
    landed(path);
    let before = SeenLocal::now(path);
    let ours = |entry: &Entry| entry.arrived && entry.seen.is_still(&before);
    let is_ours = register()
        .get(&key)
        .is_some_and(|entries| entries.iter().any(ours));
    let SeenLocal::File { size, .. } = before else {
        return;
    };
    if !is_ours || set().is_err() {
        return;
    }
    // As the disk keeps it: some round a date to two seconds. Anything else read
    // there is not the date just given.
    let given = seconds.saturating_mul(1000);
    let dated = match SeenLocal::now(path) {
        SeenLocal::File {
            size: size_now,
            modified_ms: Some(kept),
        } if size_now == size && kept.abs_diff(given) <= 2000 => Some(kept),
        _ => Some(given),
    };
    for entry in register().get_mut(&key).into_iter().flatten() {
        if ours(entry) {
            entry.seen = SeenLocal::File {
                size,
                modified_ms: dated,
            };
        }
    }
}

/// A download has opened `path` itself (in place) and emptied it: what is there
/// from now on is its own.
pub fn written_in_place(path: &Path) {
    for entry in register().get_mut(&key(path)).into_iter().flatten() {
        entry.written = true;
        entry.arrived = false;
        entry.server_newer = false;
    }
}

/// A repair, asked with [`check`] first, has mended the downloaded file where it
/// is: that is the downloaded one from now on.
pub(crate) fn repaired(path: &Path) {
    written_in_place(path);
    landed(path);
}

/// The file at `path` itself, emptied for a download that writes it in one go,
/// if what is there may be replaced. What it holds when this is dropped, a part
/// too, is what the next attempt may replace.
pub(crate) struct InPlace {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl InPlace {
    pub(crate) fn create(path: &Path) -> std::io::Result<Self> {
        check(path)?;
        let file = std::fs::File::create(path)?;
        written_in_place(path);
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
        })
    }

    fn file(&mut self) -> &mut std::fs::File {
        self.file.as_mut().expect("open until it is dropped")
    }
}

impl std::io::Write for InPlace {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.file().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file().flush()
    }
}

impl Drop for InPlace {
    fn drop(&mut self) {
        drop(self.file.take());
        landed(&self.path);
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
        .is_some_and(|entries| entries.iter().any(|entry| entry.refused && !entry.over))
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

    /// Every rename that ends a download goes through [`Publication`], which asks as
    /// the step before it. A new one that does not is a place where a saved file
    /// is lost again.
    #[test]
    fn every_rename_of_a_download_asks_first() {
        const ASKS: [&str; 7] = [
            "seen_local::publish(",
            "seen_local::publish_off_runtime(",
            "seen_local::InPlace::create(",
            "publication.publish(",
            "publication.publish_and_close(",
            "publish_through_gate(",
            "publish_through_gate_and_close(",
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
                "self.replace(written, || std::fs::rename(written, &self.path), close)",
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
                let call = lines[at.saturating_sub(3)..=at].join("\n");
                if !call.contains("publish_through_gate(")
                    && !call.contains("publish_through_gate_and_close(")
                {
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

    /// Some disks give a written file its date when its writer closes it, which is
    /// after the rename: it is still the downloaded one, takes the date of the
    /// server and may be repaired. A file of the same size saved before the close,
    /// with a rename or over the downloaded one, is the user's, and so is one that
    /// takes the name during the close.
    #[tokio::test]
    async fn a_file_dated_when_its_writer_closes_it_is_still_the_downloaded_one() {
        use crate::providers::atomic_write::{AtomicFile, ResumableFile};
        use published_hook::At;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Act {
            Dated,
            SavedOver,
            SavedBeside,
        }
        let acts = [
            (At::Closing, Act::Dated),
            (At::Published, Act::SavedOver),
            (At::Published, Act::SavedBeside),
            (At::Closing, Act::SavedBeside),
        ];
        for (way, (at, act)) in (0..5).flat_map(|way| acts.map(|act| (way, act))) {
            let saved = act != Act::Dated;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.txt");
            write_dated(&path, b"compared", DAY_MS);
            let _held = expect(&path, file(8, DAY_MS));
            let to = path.clone();
            published_hook::set(at, &path, move || match act {
                Act::Dated => {
                    #[cfg(target_os = "linux")]
                    assert_eq!(open_to_write(&to), 0, "its writer still holds it");
                    let later = filetime::FileTime::from_unix_time(DAY_MS / 1000 + 9, 0);
                    filetime::set_file_mtime(&to, later).unwrap();
                }
                Act::SavedOver => write_dated(&to, b"by a user!", DAY_MS + 9000),
                Act::SavedBeside => {
                    let beside = to.with_extension("saved");
                    write_dated(&beside, b"by a user!", DAY_MS + 9000);
                    std::fs::rename(&beside, &to).unwrap();
                }
            });
            match way {
                0 => {
                    let mut writer = AtomicFile::new_in(path.to_str().unwrap(), false)
                        .await
                        .unwrap();
                    writer.write_all(b"downloaded").await.unwrap();
                    writer.commit().await.unwrap();
                }
                1 => {
                    let mut writer = ResumableFile::open_fresh(path.to_str().unwrap())
                        .await
                        .unwrap();
                    writer.write_all(b"downloaded").await.unwrap();
                    writer.commit().await.unwrap();
                }
                2 => {
                    crate::providers::multi_thread::temp_for_tests(&path, b"downloaded")
                        .publish(&path)
                        .await
                        .unwrap();
                }
                _ => {
                    #[cfg(feature = "aerorsync")]
                    {
                        use crate::aerorsync::streaming_writer::StreamingAtomicWriter;
                        use tokio::io::AsyncWriteExt;
                        let mut writer = if way == 3 {
                            StreamingAtomicWriter::new(&path).await.unwrap()
                        } else {
                            let folder = cap_std::fs::Dir::open_ambient_dir(
                                dir.path(),
                                cap_std::ambient_authority(),
                            );
                            let folder = std::sync::Arc::new(folder.unwrap());
                            StreamingAtomicWriter::create_exclusive_in(folder, &path)
                                .await
                                .unwrap()
                        };
                        writer.write_all(b"downloaded").await.unwrap();
                        writer
                            .finalize(None, None, None, None, false)
                            .await
                            .unwrap();
                    }
                    #[cfg(not(feature = "aerorsync"))]
                    continue;
                }
            }
            let what = format!("way {way}, {at:?}: {act:?}");
            let server = DAY_MS / 1000 - 3600;
            assert_eq!(check(&path).is_err(), saved, "{what}: the repair");
            date(&path, server);
            let (bytes, dated): (&[u8], _) = if saved {
                (b"by a user!", DAY_MS + 9000)
            } else {
                (b"downloaded", server * 1000)
            };
            assert_eq!(SeenLocal::now(&path), file(10, dated), "{what}: the date");
            assert_eq!(check(&path).is_err(), saved, "{what}: the next attempt");
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{what}");
        }
    }

    /// How many handles of this process can write the file at `path`.
    #[cfg(target_os = "linux")]
    fn open_to_write(path: &Path) -> usize {
        let path = path.canonicalize().unwrap();
        let handles = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
        let ours = handles.filter(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to == path));
        let info = |fd: std::fs::DirEntry| Path::new("/proc/self/fdinfo").join(fd.file_name());
        let writes = |text: &String| {
            let flags = text.lines().find_map(|line| line.strip_prefix("flags:"));
            flags.is_some_and(|flags| !flags.ends_with('0'))
        };
        ours.filter_map(|fd| std::fs::read_to_string(info(fd)).ok())
            .filter(writes)
            .count()
    }

    /// The writer is closed in the step of the rename, before its commit returns,
    /// and while the statements it relies on still count. One that did not take the
    /// name is not: its temporary is removed by the one who holds it.
    #[test]
    fn a_writer_is_closed_only_with_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let (path, arrived) = (dir.path().join("a.txt"), dir.path().join("arrived"));
        let owner = expect(&path, SeenLocal::Absent);
        let publication = Publication::of(&path);
        std::fs::write(&path, b"saved by the user").unwrap();
        std::fs::write(&arrived, b"downloaded").unwrap();
        let mut closed = false;
        assert!(publication
            .publish_and_close(&arrived, || closed = true)
            .is_err());
        assert!(!closed && arrived.exists(), "closed without the name");
        std::fs::remove_file(&path).unwrap();
        // The download that asked is dropped, and its statement with it.
        drop(owner);
        let close = || {
            closed = true;
            assert_eq!(std::fs::read(&path).unwrap(), b"downloaded");
            let stands = register().contains_key(&key(&path));
            assert!(stands, "the statement ended before the close");
        };
        publication.publish_and_close(&arrived, close).unwrap();
        assert!(closed, "still open");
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
        let seen = |size, found_as: Option<&str>| Compared {
            seen: SeenLocal::from_scan(Some((size, date))),
            found_as: found_as.map(str::to_string),
            server_newer: false,
        };
        for (path, expected) in [
            ("Docs/Foo.txt", seen(1, None)),
            ("docs/foo.txt", seen(1, Some("Docs/Foo.txt"))),
            ("caffe\u{300}.txt", seen(2, Some("caff\u{e8}.txt"))),
            ("CAFFE\u{300}.TXT", seen(2, Some("caff\u{e8}.txt"))),
            ("Two.txt", seen(4, None)),
            // Two files differ only in case: the disk tells them apart, and
            // neither is at this name.
            ("TWO.txt", SeenLocal::Absent.into()),
            ("other.txt", SeenLocal::Absent.into()),
        ] {
            assert_eq!(scanned.at(path), expected, "{path}");
        }

        // On a disk that ignores case both names open one file. On one that does
        // not a second link stands in for that.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.txt");
        write_dated(&path, b"abc", DAY_MS);
        let scanned_name = dir.path().join("Foo.txt");
        if !scanned_name.exists() {
            std::fs::hard_link(&path, &scanned_name).unwrap();
        }
        let day = chrono::DateTime::from_timestamp_millis(DAY_MS).unwrap();
        let day = day.format("%Y-%m-%dT%H:%M:%S").to_string();
        let scanned = ScannedLocals::new([("Foo.txt", (3, Some(day.as_str())))]);
        let _held = expect(&path, scanned.at("foo.txt"));
        assert!(check(&path).is_ok(), "refused in every run");
        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        assert!(check(&path).is_err(), "a saved file is kept there too");
    }

    /// CodeRabbit 5059047258 on #1795: where `Foo.txt` and `foo.txt` are two files,
    /// a copy of the first made after the comparison (`cp -p Foo.txt foo.txt`) has
    /// its size and date, and is not what the comparison saw: nothing was there.
    #[test]
    fn a_name_spelled_in_another_way_that_is_another_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("Docs");
        std::fs::create_dir(&docs).unwrap();
        write_dated(&docs.join("Foo.txt"), b"abc", DAY_MS);
        let path = docs.join("foo.txt");
        if path.exists() {
            return; // One place here: the test above.
        }
        let day = chrono::DateTime::from_timestamp_millis(DAY_MS).unwrap();
        let day = day.format("%Y-%m-%dT%H:%M:%S").to_string();
        let scanned = ScannedLocals::new([("Docs/Foo.txt", (3, Some(day.as_str())))]);
        let from_the_page: Compared = SeenLocalParam {
            size: Some(3),
            modified_ms: Some(DAY_MS),
            found_as: Some("Docs/Foo.txt".to_string()),
            server_newer: false,
        }
        .into();
        assert_eq!(scanned.at("Docs/foo.txt"), from_the_page);

        let held = expect(&path, scanned.at("Docs/foo.txt"));
        assert!(check(&path).is_ok(), "still absent");
        write_dated(&path, b"abc", DAY_MS);
        assert!(check(&path).is_err(), "created while the download waited");
        drop(held);
        let _held = expect(&path, scanned.at("Docs/foo.txt"));
        assert!(check(&path).is_err(), "created before its turn was stated");
        assert!(
            unchanged(&path, from_the_page).is_err(),
            "moved to the backup"
        );
        for odd in [
            "../Docs/Foo.txt",
            "/Docs/Foo.txt",
            "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s",
        ] {
            let compared = Compared {
                seen: file(3, DAY_MS),
                found_as: Some(odd.to_string()),
                server_newer: false,
            };
            assert_eq!(
                compared.at(Path::new("/x/foo.txt")),
                SeenLocal::Absent,
                "{odd}"
            );
        }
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
        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        assert!(publish_new().is_err(), "the repair replaced a saved file");
        landed(&path);
        assert!(publish_new().is_err(), "taken for the downloaded one");
        assert_eq!(std::fs::read(&path).unwrap(), b"saved by the user");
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

    #[test]
    fn a_save_while_opening_the_finished_download_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        let temp = dir.path().join("part");
        std::fs::write(&temp, b"download").unwrap();
        let _held = expect(&path, SeenLocal::Absent);
        let saved = path.clone();
        published_hook::set(published_hook::At::Opening, &temp, move || {
            std::fs::write(saved, b"my edit").unwrap();
        });
        let result = publish(&temp, &path);
        assert_eq!(std::fs::read(&path).unwrap(), b"my edit");
        assert!(result.as_ref().is_err_and(is_refusal));
        std::fs::remove_file(&path).unwrap();
        publish(&temp, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"download");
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

    /// Two downloads fill one path. When the first has landed, the second may
    /// replace its file, and not one the user saved after it: neither while the
    /// first goes on (CodeRabbit 5059047266 on #1795) nor when it is over.
    #[test]
    fn a_file_saved_after_another_download_landed_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (path, arrived) = (dir.path().join("a.txt"), dir.path().join("arrived"));
        let publish_new = |bytes: &[u8]| {
            std::fs::write(&arrived, bytes).unwrap();
            publish(&arrived, &path)
        };
        #[derive(Debug, PartialEq)]
        enum Saved {
            Never,
            WhileTheFirstGoesOn,
            AndTheFirstIsOver,
            AfterTheFirst,
        }
        for when in [
            Saved::Never,
            Saved::WhileTheFirstGoesOn,
            Saved::AndTheFirstIsOver,
            Saved::AfterTheFirst,
        ] {
            write_dated(&path, b"abc", DAY_MS);
            let first = expect(&path, file(3, DAY_MS));
            let _second = expect(&path, file(3, DAY_MS));
            publish_new(b"from the first").unwrap();
            // Its own last steps: a repair, and the date of the server.
            publish_new(b"repaired").unwrap();
            date(&path, DAY_MS / 1000 + 5);
            assert_eq!(SeenLocal::now(&path), file(8, DAY_MS + 5000));
            let save = || write_dated(&path, b"saved by the user", DAY_MS + 9000);
            let mut first = Some(first);
            match when {
                Saved::Never => drop(first.take()),
                Saved::WhileTheFirstGoesOn => save(),
                Saved::AndTheFirstIsOver => {
                    save();
                    drop(first.take());
                }
                Saved::AfterTheFirst => {
                    drop(first.take());
                    save();
                }
            }
            let saved = when != Saved::Never;
            assert_eq!(publish_new(b"from the second").is_err(), saved, "{when:?}");
            let kept: &[u8] = if saved {
                b"saved by the user"
            } else {
                b"from the second"
            };
            assert_eq!(std::fs::read(&path).unwrap(), kept, "{when:?}");
        }
    }

    /// The date of the server goes to the downloaded file only: on one saved since
    /// it would hide the user's change from the next comparison. Where nothing was
    /// stated it is given as always.
    #[test]
    fn a_file_saved_after_its_download_keeps_its_own_date() {
        let dir = tempfile::tempdir().unwrap();
        let (path, arrived) = (dir.path().join("a.txt"), dir.path().join("arrived"));
        let server = DAY_MS / 1000 - 3600;
        write_dated(&path, b"abc", DAY_MS);
        let held = expect(&path, file(3, DAY_MS));
        std::fs::write(&arrived, b"new").unwrap();
        publish(&arrived, &path).unwrap();
        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        date(&path, server);
        assert_eq!(SeenLocal::now(&path), file(17, DAY_MS + 5000));
        drop(held);
        date(&path, server);
        assert_eq!(SeenLocal::now(&path), file(17, server * 1000));

        // Written on the file itself, which nothing published.
        let _held = expect(&path, file(17, server * 1000));
        std::fs::write(&path, b"in place").unwrap();
        written_in_place(&path);
        date(&path, server + 60);
        assert_eq!(SeenLocal::now(&path), file(8, (server + 60) * 1000));
        assert!(check(&path).is_ok(), "the next one was refused");
        // Mended where it is, it is still the downloaded one.
        std::fs::write(&path, b"mended there").unwrap();
        repaired(&path);
        date(&path, server + 60);
        assert_eq!(SeenLocal::now(&path), file(12, (server + 60) * 1000));
    }

    /// CodeRabbit 5059047253 on #1795: the last step of a download that was
    /// dropped while that step waited for its turn is asked the same question. Its
    /// statement ends with that step, and holds back no other download meanwhile.
    #[test]
    fn a_statement_lasts_until_the_publication_that_relies_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let (path, arrived) = (dir.path().join("a.txt"), dir.path().join("arrived"));
        write_dated(&path, b"abc", DAY_MS);
        std::fs::write(&arrived, b"new").unwrap();
        for saved in [true, false] {
            let held = expect(&path, SeenLocal::now(&path));
            let queued = Publication::of(&path);
            drop(held);
            if saved {
                write_dated(&path, b"saved by the user", DAY_MS + 5000);
            }
            assert!(check(&path).is_ok(), "another download is held back");
            assert!(expect_as_it_is(&path).is_some(), "nobody speaks for it");
            let published = queued.publish(&arrived);
            assert_eq!(published.as_ref().is_err_and(is_refusal), saved);
            assert!(!was_refused(&path), "of a download that is over");
            drop(queued);
            assert!(!register().contains_key(&key(&path)), "it was left behind");
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    /// The same for the delta writers, whose gate is asked before they queue.
    #[cfg(feature = "aerorsync")]
    #[test]
    fn the_gate_of_the_delta_writers_keeps_the_statement() {
        let dir = tempfile::tempdir().unwrap();
        let (path, arrived) = (dir.path().join("a.txt"), dir.path().join("arrived"));
        write_dated(&path, b"abc", DAY_MS);
        std::fs::write(&arrived, b"new").unwrap();
        let held = expect(&path, file(3, DAY_MS));
        let queued = gate(&arrived, &path);
        drop(held);
        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        let (from, to) = (arrived.clone(), path.clone());
        let kept = queued(Box::new(move || std::fs::rename(from, to)), &mut || {}).unwrap_err();
        assert!(is_refusal(&kept), "{kept}");
        assert_eq!(std::fs::read(&path).unwrap(), b"saved by the user");
    }

    /// A download that writes on the file itself in one go asks first, and leaves
    /// what the next attempt may replace, a part too.
    #[test]
    fn a_file_written_in_one_go_is_the_downloads_own_when_it_ends() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"abc", DAY_MS);
        let _held = expect(&path, file(3, DAY_MS));
        InPlace::create(&path)
            .unwrap()
            .write_all(b"a part")
            .unwrap();
        InPlace::create(&path)
            .unwrap()
            .write_all(b"the whole")
            .unwrap();
        write_dated(&path, b"saved by the user", DAY_MS + 5000);
        assert!(InPlace::create(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"saved by the user");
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
        assert!(
            unchanged(&path, file(3, DAY_MS).into()).is_ok(),
            "untouched"
        );
        assert!(
            unchanged(&path, file(3, DAY_MS - 5000).into()).is_err(),
            "saved"
        );
        assert!(
            unchanged(&path, SeenLocal::Absent.into()).is_err(),
            "created"
        );
        assert!(check(&path).is_ok(), "nothing is stated for a download");
        std::fs::remove_file(&path).unwrap();
        assert!(
            unchanged(&path, file(3, DAY_MS).into()).is_ok(),
            "already gone"
        );
    }

    /// A download taken only because the server's copy is the newer one.
    fn newer(seen: SeenLocal) -> Compared {
        Compared::from(seen).taken_as_newer(true)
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
            publish(&new, &path).expect("asked for");
            assert_eq!(std::fs::read(&path).unwrap().len(), cut, "asked for");
            write_dated(&path, &whole, DAY_MS);
        }

        let mut other = whole[..400_000].to_vec();
        other[399_999] ^= 1;
        let mut longer = whole.clone();
        longer.push(0);
        for (case, bytes) in [("shorter", &other), ("same", &whole), ("longer", &longer)] {
            std::fs::write(&new, bytes).unwrap();
            let _held = expect(&path, newer(seen));
            assert!(publish(&new, &path).is_ok(), "{case}: not a cut upload");
            // What a repair writes over the download is not asked about again.
            std::fs::write(&new, &bytes[..1]).unwrap();
            assert!(publish(&new, &path).is_ok(), "{case}: its repair");
            write_dated(&path, &whole, DAY_MS);
        }
        let _held = expect(&path, newer(seen));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&new, b"").unwrap();
        assert!(publish(&new, &path).is_ok(), "nothing to lose");
    }

    #[test]
    fn a_download_that_cannot_be_compared_does_not_replace_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_dated(&path, b"abc", DAY_MS);
        let _held = expect(&path, newer(file(3, DAY_MS)));
        let refused = publish(&dir.path().join("missing"), &path).unwrap_err();
        assert_eq!(refused.to_string(), CHANGED);
        assert!(was_refused(&path));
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
