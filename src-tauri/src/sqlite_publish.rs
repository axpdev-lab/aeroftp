//! Replace what a SQLite database holds while other connections have it open.
//!
//! A database in WAL mode is three files found by name. Renaming a new file
//! over the first one and then removing the other two leaves a moment in which
//! a connection pairs the new database with the old log and damages it for
//! good, and a connection opened earlier keeps writing to the file that lost
//! its name. Here the new contents go in through SQLite's backup API: one
//! transaction under SQLite's own locks, after which every connection reads
//! them. A copy that is refused or interrupted leaves what was there.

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
    /// The database could not be put back: what it held is only in the copy.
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

fn open_existing(db: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Open {}: {e}", db.display()))?;
    conn.busy_timeout(BUSY_WAIT)
        .map_err(|e| format!("Open {}: {e}", db.display()))?;
    Ok(conn)
}

/// Create `path` empty and private when it is not there.
fn create_private(path: &Path) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("Create {}: {e}", path.display())),
    }
}

/// Copy the whole of `from` into `to` in one transaction of `to`. `reset` first
/// has SQLite take `to` as empty, whatever its bytes are.
fn copy_db(from: &Path, to: &Path, reset: bool) -> Result<(), CopyError> {
    let source = open_existing(from).map_err(CopyError::Other)?;
    let mut target = open_existing(to).map_err(CopyError::Other)?;
    // The loop below waits, for the locks of either database.
    source
        .busy_timeout(Duration::ZERO)
        .and_then(|()| target.busy_timeout(Duration::ZERO))
        .map_err(|e| CopyError::new("Prepare copy", e))?;
    if reset {
        target
            .set_db_config(DbConfig::SQLITE_DBCONFIG_RESET_DATABASE, true)
            .map_err(|e| CopyError::new("Prepare reset", e))?;
    }
    let what = format!("Copy into {}", to.display());
    let backup = Backup::new(&source, &mut target).map_err(|e| CopyError::new(&what, e))?;
    let deadline = Instant::now() + BUSY_WAIT;
    loop {
        #[cfg(not(test))]
        let pages = -1;
        #[cfg(test)]
        let pages = tests::pages_per_step();
        match backup.step(pages).map_err(|e| CopyError::new(&what, e))? {
            StepResult::Done => return Ok(()),
            // Only a copy in steps, which the tests make, says More.
            StepResult::More => {}
            _ if Instant::now() >= deadline => {
                return Err(CopyError::Other(format!("{what}: the database is in use")))
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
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

/// Keep what `live` holds as `copy`. A database SQLite cannot read, confirmed
/// through a second connection, is kept as its bytes instead.
fn keep_before(live: &Path, copy: &Path) -> Result<Before, String> {
    if !live
        .try_exists()
        .map_err(|e| format!("Read {}: {e}", live.display()))?
    {
        return Ok(Before::Missing);
    }
    create_private(copy)?;
    let kept = match copy_db(live, copy, false) {
        Ok(()) => Ok(Before::Copy(copy.to_path_buf())),
        Err(CopyError::Other(e)) => Err(e),
        Err(CopyError::Damaged(e)) => keep_damaged(live, copy, &e),
    };
    if kept.is_err() {
        // Nothing was written over `live`: half a copy would only mislead.
        let _ = remove_db(copy);
    }
    kept
}

/// Keep the bytes of a damaged `live` and of its log, on disk before anything
/// else is written.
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

fn copy_bytes(from: &Path, to: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("Keep {}: {e}", from.display());
    #[cfg(test)]
    if tests::RAW_COPY_FAILS.with(|fails| fails.get()) {
        return Err(failed(std::io::Error::other("refused (test)")));
    }
    std::fs::copy(from, to).map_err(failed)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(to)
        .and_then(|file| file.sync_all())
        .map_err(failed)
}

/// `db` with `suffix` after its whole name, as SQLite names its own files.
pub(crate) fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Make the database at `live` hold what `new` holds, and return what it held,
/// kept at `copy`. `new` must be a private file: a change of page size rewrites
/// it beside itself. On an error `live` holds what it held before, unless the
/// error says otherwise.
pub(crate) fn publish(new: &Path, live: &Path, copy: &Path) -> Result<Before, PublishError> {
    check(new)?;
    let mut before = keep_before(live, copy)?;
    create_private(live)?;
    if matches!(before, Before::Damaged(_)) {
        copy_over_damaged(new, live)?;
    } else {
        // A database in WAL mode refuses pages of another size.
        let resized = match page_size(live)? {
            Some(size) if page_size(new)? != Some(size) => Some(with_page_size(new, size)?),
            _ => None,
        };
        let new = resized.as_deref().unwrap_or(new);
        match copy_db(new, live, false) {
            Ok(()) => {}
            Err(CopyError::Other(e)) => return Err(e.into()),
            Err(CopyError::Damaged(e)) => {
                before = keep_damaged(live, copy, &e)?;
                copy_over_damaged(new, live)?;
            }
        }
    }
    #[cfg(test)]
    tests::run_after_publish(live);
    if let Err(e) = check(live) {
        return Err(match put_back(&before, live) {
            Ok(()) => format!("{e}; the previous database was put back").into(),
            Err(back) => PublishError {
                text: format!("{e}; the previous database was not put back: {back}"),
                only_in_copy: true,
            },
        });
    }
    Ok(before)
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

/// Put back what [`publish`] found. Rows another connection wrote since then
/// are replaced with the rest.
pub(crate) fn put_back(before: &Before, live: &Path) -> Result<(), String> {
    match before {
        Before::Copy(copy) => match copy_db(copy, live, false) {
            Err(CopyError::Damaged(_)) => copy_over_damaged(copy, live),
            other => other.map_err(CopyError::into_text),
        },
        Before::Missing => remove_db(live),
        // Nothing could read it: its bytes go back for whoever recovers them.
        Before::Damaged(copy) => {
            remove_db(live)?;
            let log = sidecar(copy, "-wal");
            if log.is_file() {
                copy_bytes(&log, &sidecar(live, "-wal"))?;
            }
            copy_bytes(copy, live)
        }
    }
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
