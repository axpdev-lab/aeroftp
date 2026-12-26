//! Replace what a SQLite database holds while other connections have it open.
//!
//! A database in WAL mode is three files found by name. Renaming a new file
//! over the first one and then removing the other two leaves a moment in which
//! a connection pairs the new database with the old log and damages it for
//! good, and a connection opened earlier keeps writing to the file that lost
//! its name. Here the new contents go in through SQLite's backup API: one
//! transaction under SQLite's own locks, after which every connection reads
//! them. A copy that is refused or interrupted leaves what was there. For the same
//! reason a database in its place is never removed, only emptied.

use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a copy waits for a connection that is writing.
#[cfg(not(test))]
const BUSY_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const BUSY_WAIT: Duration = Duration::from_millis(500);

/// What a database held before [`publish`], to put back with [`put_back`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Before {
    /// There was no database.
    Missing,
    /// A complete database, the rows of its log included.
    Copy(PathBuf),
    /// The bytes of a database SQLite could not read, its log beside them.
    Damaged(PathBuf),
}

/// Why [`publish`] did not go through.
#[derive(Debug)]
pub(crate) struct PublishError {
    pub text: String,
    /// The database may not hold what it held, which the copy still does.
    pub only_in_copy: bool,
}

impl From<String> for PublishError {
    fn from(text: String) -> Self {
        Self {
            text,
            only_in_copy: false,
        }
    }
}

/// Why a copy did not go through.
#[derive(Debug)]
enum CopyError {
    /// The database being read or written is not one SQLite can use.
    Damaged(String),
    Other(String),
}

impl CopyError {
    fn new(what: &str, error: rusqlite::Error) -> Self {
        let text = format!("{what}: {error}");
        match error.sqlite_error_code() {
            Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt) => Self::Damaged(text),
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                Self::Other(format!("{what}: the database is in use"))
            }
            _ => Self::Other(text),
        }
    }

    fn into_text(self) -> String {
        match self {
            Self::Damaged(text) | Self::Other(text) => text,
        }
    }
}

/// `PRAGMA quick_check` through a connection of its own. It reads every page
/// and leaves out the comparison of indexes with their tables: a backup that
/// has always imported with an index out of step keeps importing.
pub(crate) fn check(db: &Path) -> Result<(), String> {
    let conn = open_existing(db)?;
    let answer: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(|e| format!("Check {}: {e}", db.display()))?;
    if answer == "ok" {
        Ok(())
    } else {
        Err(format!("Check {}: {answer}", db.display()))
    }
}

/// A link is refused: SQLite would follow it and write outside the folder.
fn open_existing(db: &Path) -> Result<Connection, String> {
    let kind = std::fs::symlink_metadata(db).map_err(|e| format!("Open {}: {e}", db.display()))?;
    if kind.is_symlink() {
        return Err(format!("Open {}: it is a link", db.display()));
    }
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Open {}: {e}", db.display()))?;
    conn.busy_timeout(BUSY_WAIT)
        .map_err(|e| format!("Open {}: {e}", db.display()))?;
    Ok(conn)
}

/// Create `path` empty and private when it is not there, and say whether it did.
fn create_private(path: &Path) -> Result<bool, String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("Create {}: {e}", path.display())),
    }
}

/// Copy the whole of `from` into `to` in one transaction of `to`. `reset` first
/// has SQLite take `to` as empty, whatever its bytes are.
fn copy_db(from: &Path, to: &Path, reset: bool) -> Result<(), CopyError> {
    let source = open_existing(from).map_err(CopyError::Other)?;
    let mut target = open_existing(to).map_err(CopyError::Other)?;
    if reset {
        take_as_empty(&target)?;
    }
    copy_pages(&source, &mut target, to, None)
}

fn take_as_empty(target: &Connection) -> Result<(), CopyError> {
    target
        .set_db_config(DbConfig::SQLITE_DBCONFIG_RESET_DATABASE, true)
        .map(|_| ())
        .map_err(|e| CopyError::new("Prepare reset", e))
}

/// The copy itself, into the database at `to`. `once_locked` runs with the
/// write lock of `target` held and nothing written yet; its error leaves
/// `target` as it is.
fn copy_pages(
    source: &Connection,
    target: &mut Connection,
    to: &Path,
    mut once_locked: Option<&mut dyn FnMut() -> Result<(), CopyError>>,
) -> Result<(), CopyError> {
    // The loop below waits, for the locks of either database.
    source
        .busy_timeout(Duration::ZERO)
        .and_then(|()| target.busy_timeout(Duration::ZERO))
        .map_err(|e| CopyError::new("Prepare copy", e))?;
    let what = format!("Copy into {}", to.display());
    let backup = Backup::new(source, target).map_err(|e| CopyError::new(&what, e))?;
    let mut deadline = Instant::now() + BUSY_WAIT;
    loop {
        #[cfg(not(test))]
        let pages = -1;
        #[cfg(test)]
        let pages = tests::pages_per_step();
        // A step of no pages takes the write lock and copies nothing.
        let pages = if once_locked.is_some() { 0 } else { pages };
        match backup.step(pages).map_err(|e| CopyError::new(&what, e))? {
            StepResult::Done => return Ok(()),
            // Only that step, and a copy in steps, which the tests make, say More.
            StepResult::More => {
                if let Some(once_locked) = once_locked.take() {
                    once_locked()?;
                    deadline = Instant::now() + BUSY_WAIT;
                }
            }
            _ if Instant::now() >= deadline => {
                return Err(CopyError::Other(format!("{what}: the database is in use")))
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Keep `live` as `copy` and write `new` over it under one write lock: a row
/// saved between the two would be in neither, and lost if the copy goes back.
fn keep_and_copy(new: &Path, live: &Path, copy: &Path) -> Result<(), CopyError> {
    let source = open_existing(new).map_err(CopyError::Other)?;
    let mut target = open_existing(live).map_err(CopyError::Other)?;
    let what = format!("Keep {}", live.display());
    let mode: String = target
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(|e| CopyError::new(&what, e))?;
    if mode == "wal" {
        // Its readers go on beside the writer: another connection copies.
        let mut keep = || kept_whole(copy, copy_db(live, copy, false));
        return copy_pages(&source, &mut target, live, Some(&mut keep));
    }
    // Nobody reads beside this writer: it copies, and in this locking mode it
    // holds the lock from the first transaction until it is closed.
    target
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
        .map_err(|e| CopyError::new(&what, e))?;
    let kept = open_existing(copy)
        .map_err(CopyError::Other)
        .and_then(|mut kept| copy_pages(&target, &mut kept, copy, None));
    kept_whole(copy, kept)?;
    copy_pages(&source, &mut target, live, None)
}

/// Nothing was written yet when the copy fails: half of one would mislead.
fn kept_whole(copy: &Path, kept: Result<(), CopyError>) -> Result<(), CopyError> {
    #[cfg(test)]
    let kept = kept.and_then(|()| tests::run_after_keep().map_err(CopyError::Other));
    if kept.is_err() {
        let _ = remove_db(copy);
    }
    kept
}

/// The page size of the database at `db`, `None` for an empty one, which takes
/// any.
fn page_size(db: &Path) -> Result<Option<i64>, String> {
    if std::fs::metadata(db)
        .map_err(|e| format!("Read {}: {e}", db.display()))?
        .len()
        == 0
    {
        return Ok(None);
    }
    open_existing(db)?
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map(Some)
        .map_err(|e| format!("Read the page size of {}: {e}", db.display()))
}

/// Keep the bytes of a `live` SQLite cannot read, confirmed through a second
/// connection, and of its log, on disk before anything else is written.
fn keep_damaged(live: &Path, copy: &Path, seen: &str) -> Result<Before, String> {
    if check(live).is_ok() {
        return Err(format!(
            "{seen}, and it reads well now: nothing was written"
        ));
    }
    copy_bytes(live, copy)?;
    let log = sidecar(live, "-wal");
    if log.is_file() {
        copy_bytes(&log, &sidecar(copy, "-wal"))?;
    }
    tracing::warn!("{} is damaged ({seen}), kept as it is", live.display());
    Ok(Before::Damaged(copy.to_path_buf()))
}

/// The bytes of `from` in a private `to`, which `std::fs::copy` would give the
/// mode of `from`.
fn copy_bytes(from: &Path, to: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("Keep {}: {e}", from.display());
    #[cfg(test)]
    if tests::RAW_COPY_FAILS.with(|fails| fails.get()) {
        return Err(failed(std::io::Error::other("refused (test)")));
    }
    create_private(to)?;
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(to)
        .map_err(failed)?;
    std::fs::File::open(from)
        .and_then(|mut source| std::io::copy(&mut source, &mut target))
        .and_then(|_| target.sync_all())
        .map_err(failed)
}

/// `db` with `suffix` after its whole name, as SQLite names its own files.
pub(crate) fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Make the database at `live` hold what `new` holds, and return what it held,
/// kept at `copy`, a name not in use. `new` must be a private file: a change of
/// page size rewrites it beside itself. On an error `live` holds what it held
/// before, unless the error says otherwise; one that was missing stays empty,
/// which every opener reads as new.
pub(crate) fn publish(new: &Path, live: &Path, copy: &Path) -> Result<Before, PublishError> {
    check(new)?;
    if page_size(new)?.is_none() {
        return Err(format!("Check {}: it is empty", new.display()).into());
    }
    if !create_private(copy)? {
        return Err(format!("Keep {}: {} exists", live.display(), copy.display()).into());
    }
    let replaced = replace(new, live, copy);
    // Never a copy kept as its bytes: opened, SQLite would write its log into it
    // and remove the log.
    let may_be_blank = match &replaced {
        Ok(before) => *before == Before::Missing,
        Err(e) => !e.only_in_copy,
    };
    if may_be_blank && is_blank(copy).unwrap_or(false) {
        let _ = remove_db(copy);
    }
    let before = replaced?;
    #[cfg(test)]
    tests::run_after_publish(live);
    if let Err(e) = check(live) {
        let (back, only_in_copy) = match put_back(&before, live) {
            Ok(()) if matches!(before, Before::Damaged(_)) => {
                ("the previous database, damaged, is kept".to_string(), true)
            }
            Ok(()) => ("the previous database was put back".to_string(), false),
            Err(back) => (
                format!("the previous database was not put back: {back}"),
                true,
            ),
        };
        return Err(PublishError {
            text: format!("{e}; {back}"),
            only_in_copy,
        });
    }
    Ok(before)
}

/// [`publish`] up to the check of the result.
fn replace(new: &Path, live: &Path, copy: &Path) -> Result<Before, PublishError> {
    let created = create_private(live)?;
    // A database in WAL mode refuses pages of another size.
    let resized = match page_size(live) {
        Ok(Some(size)) if page_size(new)? != Some(size) => Some(with_page_size(new, size)?),
        _ => None,
    };
    match keep_and_copy(resized.as_deref().unwrap_or(new), live, copy) {
        // Unless another process filled it before the lock. The import is in
        // place by now: a copy that cannot be read is kept, not an error.
        Ok(()) if created && is_blank(copy).unwrap_or(false) => Ok(Before::Missing),
        Ok(()) => Ok(Before::Copy(copy.to_path_buf())),
        Err(CopyError::Other(e)) => Err(e.into()),
        Err(CopyError::Damaged(e)) => {
            let before = keep_damaged(live, copy, &e).inspect_err(|_| {
                let _ = remove_db(copy);
            })?;
            #[cfg(test)]
            let ready = tests::run_after_keep();
            #[cfg(not(test))]
            let ready: Result<(), String> = Ok(());
            ready
                .and_then(|()| copy_over_damaged(new, live))
                .map_err(|text| PublishError {
                    text,
                    only_in_copy: true,
                })?;
            Ok(before)
        }
    }
}

/// Whether the database at `db` has no table, as one nobody has used yet.
fn is_blank(db: &Path) -> Result<bool, String> {
    open_existing(db)?
        .query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM sqlite_master)",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("Read {}: {e}", db.display()))
}

/// [`copy_db`] into a database SQLite cannot read. A connection that has it
/// open keeps its log in use, and the log takes pages of its own size alone.
fn copy_over_damaged(from: &Path, live: &Path) -> Result<(), String> {
    let resized = match log_page_size(live)? {
        Some(size) if page_size(from)? != Some(size) => Some(with_page_size(from, size)?),
        _ => None,
    };
    let copied = copy_db(resized.as_deref().unwrap_or(from), live, true);
    // `from` can be the copy that stays in the user's folder.
    if let Some(resized) = &resized {
        let _ = remove_db(resized);
    }
    copied.map_err(CopyError::into_text)
}

/// The page size in the header of the log of `db`, `None` without a log.
fn log_page_size(db: &Path) -> Result<Option<i64>, String> {
    let log = sidecar(db, "-wal");
    let mut header = [0; 12];
    let read = std::fs::File::open(&log)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut header));
    match read {
        Ok(()) if matches!(header[..4], [0x37, 0x7f, 0x06, 0x82 | 0x83]) => {
            let size = [header[8], header[9], header[10], header[11]];
            Ok(Some(u32::from_be_bytes(size).into()))
        }
        // SQLite does not use a log without its header either.
        Ok(()) => Ok(None),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(format!("Read {}: {e}", log.display())),
    }
}

/// `db` written again with pages of `size` bytes. `VACUUM INTO` keeps the row
/// ids, which a full-text index over a table without an integer key points to;
/// a plain `VACUUM` numbers them anew.
fn with_page_size(db: &Path, size: i64) -> Result<PathBuf, String> {
    let resized = sidecar(db, "-resized");
    let failed = |e: rusqlite::Error| format!("Change the page size of {}: {e}", db.display());
    // `VACUUM INTO` takes an empty file, and leaves its mode as it is.
    remove_db(&resized)?;
    create_private(&resized)?;
    let conn = open_existing(db)?;
    conn.pragma_update(None, "page_size", size)
        .map_err(failed)?;
    conn.execute(
        "VACUUM main INTO ?1",
        rusqlite::params![resized.to_string_lossy()],
    )
    .map_err(failed)?;
    check(&resized)?;
    Ok(resized)
}

/// Take what [`publish`] wrote away and put back what it found. Rows another
/// connection wrote since then are replaced with the rest. The database goes on
/// in the same file, for the connections opened since: one that was missing is
/// left empty, and so is a damaged one, whose bytes stay in the copy.
pub(crate) fn put_back(before: &Before, live: &Path) -> Result<(), String> {
    match before {
        Before::Copy(copy) => match copy_db(copy, live, false) {
            Err(CopyError::Damaged(_)) => copy_over_damaged(copy, live),
            other => other.map_err(CopyError::into_text),
        },
        Before::Missing | Before::Damaged(_) => empty(live),
    }
}

/// Leave the database at `live` without a table, whatever its bytes are.
fn empty(live: &Path) -> Result<(), String> {
    let blank = |size: Option<i64>| {
        // Writing the version makes the page that carries the size.
        let pragmas = format!(
            "PRAGMA page_size = {}; PRAGMA user_version = 0;",
            size.unwrap_or(4096)
        );
        Connection::open_in_memory()
            .and_then(|conn| conn.execute_batch(&pragmas).map(|()| conn))
            .map_err(|e| CopyError::new("Prepare an empty database", e))
    };
    let mut target = open_existing(live)?;
    let read = target
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(|e| CopyError::new("Read the page size", e));
    let emptied = read.and_then(|size| copy_pages(&blank(Some(size))?, &mut target, live, None));
    match emptied {
        Err(CopyError::Damaged(_)) => take_as_empty(&target).and_then(|()| {
            let size = log_page_size(live).map_err(CopyError::Other)?;
            copy_pages(&blank(size)?, &mut target, live, None)
        }),
        other => other,
    }
    .map_err(CopyError::into_text)
}

fn remove_db(live: &Path) -> Result<(), String> {
    for path in [
        live.to_path_buf(),
        sidecar(live, "-wal"),
        sidecar(live, "-shm"),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Remove {}: {e}", path.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "sqlite_publish_tests.rs"]
pub(crate) mod tests;
