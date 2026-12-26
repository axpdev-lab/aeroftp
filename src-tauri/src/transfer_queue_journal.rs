// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Transfer-queue journal (TQ-7a): atomic persistence + restart detection.
//!
//! One file per account in `aeroftp_data_root()/transfer-queue/`. Stores
//! re-executable descriptors only; no byte-range resume and no auto-reconnect
//! on startup. Up to 4.2.9 there was one `queue.json` for every account, whose
//! rows did not say whose they were. It is renamed before its rows are handed
//! out ([`hand_out_old_rows`]) and never written: an older version opened later
//! finds none of them, so no transfer is resumed there and again here.
//!
//! A row that nobody can be shown is set aside in a file of its own, and a
//! journal that cannot be read is neither written nor removed.

use crate::credential_store::CredentialStore;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Held while the journals are read or written. It guards the directories whose
/// last load was of an account: the queue of a window without accounts passed on
/// there, and a save of it that comes later would bring its rows back.
static QUEUE_JOURNAL_WRITE_LOCK: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueueItemDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueueItemStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

/// Re-executable transfer descriptor for restart recovery.
///
/// `profile_id` is the stable saved-server id (no secrets). `None` means
/// a quick connect with no saved profile, which resumes only on `server`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransferQueueJournalEntry {
    pub id: String,
    pub direction: QueueItemDirection,
    pub local_path: String,
    pub remote_path: String,
    /// Which saved server/profile this transfer belongs to. Stable id, not secrets.
    pub profile_id: Option<String>,
    pub filename: String,
    pub size: u64,
    pub is_folder: bool,
    pub status: QueueItemStatus,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// The server of a quick connect, when it can be told apart from another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<QuickConnectServer>,
}

/// The server a quick connect row was queued for. No secret: `target` is the
/// SHA-256 of what the page compares two connections by.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuickConnectServer {
    /// Shown to say which server to open: protocol, host and port.
    pub label: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransferQueueJournal {
    pub updated_at: DateTime<Utc>,
    pub entries: Vec<TransferQueueJournalEntry>,
}

/// What the queue of the active account restores.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RestoredQueue {
    /// The account these rows belong to, `None` when there are no accounts.
    pub account: Option<i64>,
    /// When that account was created: a save names it back ([`Owner`]).
    pub created: Option<i64>,
    pub entries: Vec<TransferQueueJournalEntry>,
    /// How many of `entries`, the last ones, were queued before there was an
    /// account: a window that was open then already shows them.
    pub local: usize,
    /// Rows of an older version that do not say whose they are or where they
    /// go: set aside, and the user is told how many.
    pub refused: usize,
    /// Why the journal was not read. `entries` is then empty and says nothing,
    /// and nothing may be saved over it.
    pub problem: Option<String>,
}

/// An account as its journal knows it. An import can bring in another person's
/// accounts, with ids that were in use here: the creation time tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    id: i64,
    created: i64,
}

impl Owner {
    /// The account `id` as it is now, `None` when it is gone.
    fn of(conn: &Connection, id: i64) -> Result<Option<Self>, String> {
        conn.query_row(
            "SELECT created_at FROM users WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map(|created| created.map(|created| Self { id, created }))
        .map_err(|e| format!("Read the account of the transfer queue: {e}"))
    }
}

/// Directory that holds the queue journals.
fn queue_journal_dir() -> Result<PathBuf, String> {
    let dir = crate::portable::aeroftp_data_root()
        .ok_or_else(|| "Cannot determine AeroFTP data root".to_string())?
        .join("transfer-queue");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create transfer-queue journal directory: {}", e))?;
    Ok(dir)
}

fn old_shared_file(dir: &Path) -> PathBuf {
    dir.join("queue.json")
}

fn lock_writes() -> std::sync::MutexGuard<'static, BTreeSet<PathBuf>> {
    QUEUE_JOURNAL_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The journal of `owner`, or of a window without accounts.
fn own_file(dir: &Path, owner: Option<Owner>) -> PathBuf {
    dir.join(match owner {
        Some(Owner { id, created }) => format!("queue-{id}-{created}.json"),
        None => "queue-local.json".to_string(),
    })
}

fn write_journal(path: &Path, entries: Vec<TransferQueueJournalEntry>) -> Result<(), String> {
    if entries.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("Failed to delete transfer-queue journal: {e}"))
            }
            _ => Ok(()),
        };
    }
    let journal = TransferQueueJournal {
        updated_at: Utc::now(),
        entries,
    };
    let data = serde_json::to_vec_pretty(&journal)
        .map_err(|e| format!("Failed to serialize transfer-queue journal: {}", e))?;
    // A temporary file of its own for each writer, renamed over the journal:
    // two processes that save together leave the whole queue of one of them.
    crate::bridge_shared::atomic_write_600(path, &data)
}

/// The entries at `path`, none when it is not there. One that cannot be read
/// is an error, never an empty queue: it may not be written over.
fn read_journal(path: &Path) -> Result<Vec<TransferQueueJournalEntry>, String> {
    let shown = path.display();
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice::<TransferQueueJournal>(&data)
            .map(|journal| journal.entries)
            .map_err(|e| format!("Cannot parse the transfer queue {shown}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("Cannot read the transfer queue {shown}: {e}")),
    }
}

/// The entries at `path`, which is not the queue of the account that is loaded:
/// one that cannot be read stays where it is and does not hold that queue back.
fn read_other_journal(path: &Path) -> Option<Vec<TransferQueueJournalEntry>> {
    read_journal(path)
        .inspect_err(|e| tracing::warn!("{e}"))
        .ok()
}

/// Entries that are not terminal: neither completed nor cancelled.
fn is_interrupted(entry: &TransferQueueJournalEntry) -> bool {
    !matches!(
        entry.status,
        QueueItemStatus::Completed | QueueItemStatus::Cancelled
    )
}

/// The accounts that hold a saved profile, by the id the page knows it by.
type ProfileOwners<'a> = &'a dyn Fn(&str) -> Result<Vec<i64>, String>;

/// The database holds a keyed tag of that id, not the id.
fn owners_in(store: &CredentialStore, profile: &str) -> Result<Vec<i64>, String> {
    crate::user_partitions::profile_credential_owner_ids(
        store,
        profile,
        &format!("server_{profile}"),
    )
}

/// Take the file an older version reads away from it. The rename comes before
/// any copy: from there on, stopped at any point, only this version finds the
/// rows. Unreadable, it stays with the version that wrote it.
fn rename_old_file(dir: &Path) -> Result<(), String> {
    let (old, renamed) = (old_shared_file(dir), renamed_old_file(dir));
    if !old.exists() || renamed.exists() || read_other_journal(&old).is_none() {
        return Ok(());
    }
    std::fs::rename(&old, &renamed).map_err(|e| format!("Take over the old transfer queue: {e}"))
}

fn renamed_old_file(dir: &Path) -> PathBuf {
    dir.join("queue-old-since.json")
}

/// The rows of older versions still to hand out, with the file that holds them.
/// An older version can be opened again while rows wait for their account: what
/// it left is added to them.
fn take_old_file(dir: &Path) -> Result<(PathBuf, Vec<TransferQueueJournalEntry>), String> {
    let (waiting, renamed) = (dir.join("queue-old.json"), renamed_old_file(dir));
    let Some(mut rows) = read_other_journal(&waiting) else {
        return Ok((waiting, Vec::new()));
    };
    // Twice: a load that was stopped can have left a renamed one.
    for _ in 0..2 {
        rename_old_file(dir)?;
        if !renamed.exists() {
            break;
        }
        let Some(more) = read_other_journal(&renamed) else {
            break;
        };
        add_missing(&mut rows, more);
        write_journal(&waiting, rows.clone())?;
        write_journal(&renamed, Vec::new())?;
    }
    Ok((waiting, rows))
}

fn add_missing(
    rows: &mut Vec<TransferQueueJournalEntry>,
    more: impl IntoIterator<Item = TransferQueueJournalEntry>,
) {
    for row in more {
        if !rows.contains(&row) {
            rows.push(row);
        }
    }
}

/// Whether two rows are one transfer, whatever became of it in between. The id
/// alone does not say it: the window counts from 1 again at every start.
fn same_transfer(a: &TransferQueueJournalEntry, b: &TransferQueueJournalEntry) -> bool {
    a.id == b.id
        && a.direction == b.direction
        && a.local_path == b.local_path
        && a.remote_path == b.remote_path
        && a.profile_id == b.profile_id
}

/// Give the rows of the file every account shared up to 4.2.9 to who they
/// belong to, and add those of `owner` to `mine`. A saved profile that one
/// account alone holds names it. One of another account waits for that account,
/// unseen. The others are set aside and counted: a quick connect does not say
/// its server, a profile nobody has is gone, and one that several accounts hold
/// does not say which of them queued the row.
///
/// Returns how many were set aside, and how many of `mine`, its last ones, were
/// queued before the first account was created.
fn hand_out_old_rows(
    conn: &Connection,
    owners_of: ProfileOwners,
    dir: &Path,
    owner: Option<Owner>,
    mine: &mut Vec<TransferQueueJournalEntry>,
) -> Result<(usize, usize), String> {
    let before = mine.clone();
    let (taken, rows) = take_old_file(dir)?;
    let (mut others, mut unclear) = (Vec::new(), Vec::new());
    for row in rows.iter().filter(|row| is_interrupted(row)).cloned() {
        let holders: Vec<i64> = match (&row.profile_id, owner) {
            (None, _) => Vec::new(),
            // Without accounts there is one list of profiles, and the page
            // looks the row's profile up in it before it resumes.
            (Some(_), None) => vec![0],
            (Some(profile), Some(_)) => owners_of(profile)?,
        };
        match holders[..] {
            [holder] if holder == owner.map_or(0, |owner| owner.id) => add_missing(mine, [row]),
            [_] => others.push(row),
            _ => unclear.push(row),
        }
    }
    // The rows of a window without accounts pass to the one account there is.
    let without = own_file(dir, None);
    let mut local = match owner {
        Some(_) => read_other_journal(&without).unwrap_or_default(),
        None => Vec::new(),
    };
    let had_local = !local.is_empty();
    if had_local {
        let accounts: i64 = conn
            .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))
            .map_err(|e| format!("Count the accounts of the transfer queue: {e}"))?;
        if accounts != 1 {
            unclear.append(&mut local);
        }
    }
    let (refused, passed) = (unclear.len(), local.len());
    // Passed by a load that was stopped, one can have gone on since: the file of
    // the window says how it is now.
    mine.retain(|row| !local.iter().any(|now| same_transfer(row, now)));
    mine.append(&mut local);

    // Where the rows go first, and the files they come from last: stopped in
    // between, the next load finds them in both and takes them once.
    if refused > 0 {
        let aside = dir.join("queue-set-aside.json");
        let mut kept = read_journal(&aside)?;
        add_missing(&mut kept, unclear);
        write_journal(&aside, kept)?;
    }
    if *mine != before {
        write_journal(&own_file(dir, owner), mine.clone())?;
    }
    if others != rows {
        write_journal(&taken, others)?;
    }
    if had_local {
        write_journal(&without, Vec::new())?;
    }
    Ok((refused, passed))
}

/// Remove the queues of accounts that are gone.
fn drop_orphans(conn: &Connection, dir: &Path) -> Result<(), String> {
    let Ok(files) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for file in files.flatten() {
        let name = file.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix("queue-")?.strip_suffix(".json"))
            .and_then(|key| key.split_once('-')?.0.parse::<i64>().ok())
        else {
            continue;
        };
        let owner = Owner::of(conn, id)?;
        if owner.is_none() || own_file(dir, owner) != file.path() {
            let _ = std::fs::remove_file(file.path());
        }
    }
    Ok(())
}

fn load_for(
    conn: &Connection,
    owners_of: ProfileOwners,
    dir: &Path,
    owner: Option<Owner>,
) -> Result<RestoredQueue, String> {
    let mut passed_on = lock_writes();
    let mut entries = read_journal(&own_file(dir, owner))?;
    drop_orphans(conn, dir)?;
    let (refused, local) = hand_out_old_rows(conn, owners_of, dir, owner, &mut entries)?;
    if owner.is_some() {
        passed_on.insert(dir.to_path_buf());
    } else {
        passed_on.remove(dir);
    }
    Ok(RestoredQueue {
        account: owner.map(|owner| owner.id),
        created: owner.map(|owner| owner.created),
        entries,
        local,
        refused,
        problem: None,
    })
}

fn save_for(
    conn: &Connection,
    dir: &Path,
    owner: Option<Owner>,
    entries: Vec<TransferQueueJournalEntry>,
) -> Result<(), String> {
    let passed_on = lock_writes();
    if let Some(owner) = owner {
        // Deleted, or replaced by an import, with its transfers still in the
        // window: nobody can have them, least of all who has its id now.
        if Owner::of(conn, owner.id)? != Some(owner) {
            return Err("USER_NOT_FOUND".to_string());
        }
    } else if passed_on.contains(dir) {
        // Sent before the window knew of its account. The window has the rows,
        // and saves them for that account.
        return Err("The transfer queue passed to an account".to_string());
    }
    let path = own_file(dir, owner);
    read_journal(&path)?;
    write_journal(&path, entries)
}

/// Keep `entries` as the queue of `account`, whichever account is active: a
/// transfer can end after another one was selected. `created` is the one its
/// load answered with.
pub fn save_transfer_queue_journal(
    account: Option<i64>,
    created: Option<i64>,
    entries: Vec<TransferQueueJournalEntry>,
) -> Result<(), String> {
    let owner = match (account, created) {
        (None, _) => None,
        (Some(id), Some(created)) => Some(Owner { id, created }),
        (Some(_), None) => return Err("USER_NOT_FOUND".to_string()),
    };
    let conn = crate::user_partitions::open_or_init_cli()?;
    save_for(&conn, &queue_journal_dir()?, owner, entries)
}

/// The queue of the active account, which must be unlocked. A journal that
/// cannot be read is a [`RestoredQueue::problem`] and not an error: the window
/// still learns whose queue it shows, and new transfers go to that account.
pub fn load_transfer_queue_journal() -> Result<RestoredQueue, String> {
    let conn = crate::user_partitions::open_or_init_cli()?;
    let owner = match crate::user_partitions::active_user_id(&conn)? {
        Some(user) => {
            crate::user_partitions::ensure_credential_user_unlocked(user)?;
            Some(Owner::of(&conn, user)?.ok_or_else(|| "USER_NOT_FOUND".to_string())?)
        }
        None => None,
    };
    let owners_of = |profile: &str| {
        let store = CredentialStore::from_cache().ok_or_else(|| "STORE_NOT_READY".to_string())?;
        owners_in(&store, profile)
    };
    let read = queue_journal_dir().and_then(|dir| load_for(&conn, &owners_of, &dir, owner));
    Ok(read.unwrap_or_else(|problem| {
        tracing::warn!("The transfer queue was not restored: {problem}");
        RestoredQueue {
            account: owner.map(|owner| owner.id),
            created: owner.map(|owner| owner.created),
            entries: Vec::new(),
            local: 0,
            refused: 0,
            problem: Some(problem),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two accounts, 1 and 2, with one saved profile each: `p1` and `p2`.
    struct Bench {
        dir: tempfile::TempDir,
        conn: Connection,
    }

    impl Bench {
        fn new() -> Self {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(
                "CREATE TABLE users(id INTEGER PRIMARY KEY, created_at INTEGER NOT NULL);
                 INSERT INTO users VALUES (1, 100), (2, 200);",
            )
            .unwrap();
            Self {
                dir: tempfile::tempdir().unwrap(),
                conn,
            }
        }

        fn owner(&self, id: i64) -> Owner {
            Owner::of(&self.conn, id).unwrap().unwrap()
        }

        fn save(&self, account: Option<i64>, entries: Vec<TransferQueueJournalEntry>) {
            let owner = account.map(|id| self.owner(id));
            save_for(&self.conn, self.dir.path(), owner, entries).unwrap();
        }

        fn try_load(&self, account: Option<i64>) -> Result<RestoredQueue, String> {
            let owners_of = |profile: &str| {
                Ok(match profile {
                    "p1" => vec![1],
                    "p2" => vec![2],
                    "both" => vec![1, 2],
                    _ => vec![],
                })
            };
            let owner = account.map(|id| self.owner(id));
            load_for(&self.conn, &owners_of, self.dir.path(), owner)
        }

        fn restore(&self, account: i64) -> RestoredQueue {
            self.try_load(Some(account)).unwrap()
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn ids_in(&self, name: &str) -> Vec<String> {
            let rows = read_journal(&self.path(name)).unwrap();
            rows.into_iter().map(|row| row.id).collect()
        }

        fn sql(&self, change: &str) {
            assert_eq!(self.conn.execute(change, []).unwrap(), 1);
        }

        fn load(&self, account: i64) -> (Vec<String>, usize) {
            let queue = self.restore(account);
            assert_eq!(queue.account, Some(account));
            let ids = queue.entries.into_iter().map(|entry| entry.id).collect();
            (ids, queue.refused)
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(self.dir.path())
                .unwrap()
                .map(|file| file.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    fn entry(
        id: &str,
        status: QueueItemStatus,
        profile_id: Option<&str>,
    ) -> TransferQueueJournalEntry {
        TransferQueueJournalEntry {
            id: id.to_string(),
            direction: QueueItemDirection::Upload,
            local_path: format!("/tmp/{}", id),
            remote_path: format!("/remote/{}", id),
            profile_id: profile_id.map(|s| s.to_string()),
            filename: format!("{}.bin", id),
            size: 1024,
            is_folder: false,
            status,
            attempts: 0,
            last_error: None,
            server: None,
        }
    }

    use QueueItemStatus::{Cancelled, Completed, Failed, InProgress, Pending};

    #[test]
    fn an_account_neither_reads_nor_drops_the_queue_of_another() {
        let bench = Bench::new();
        let mut quick = entry("quick", Failed, None);
        quick.server = Some(QuickConnectServer {
            label: "sftp://one.example:22".into(),
            target: "ab".into(),
        });
        bench.save(
            Some(1),
            vec![entry("first", Pending, Some("p1")), quick.clone()],
        );
        assert_eq!(bench.load(2), (vec![], 0));
        bench.save(Some(2), vec![entry("second", Pending, Some("p2"))]);
        bench.save(Some(2), vec![]);
        let queue = bench.restore(1);
        assert_eq!(queue.entries.len(), 2);
        assert_eq!(queue.entries[1], quick);
        assert_eq!(bench.files(), ["queue-1-100.json"]);
    }

    #[test]
    fn old_rows_go_to_the_account_of_their_profile() {
        let bench = Bench::new();
        let old = vec![
            entry("mine", Failed, Some("p1")),
            entry("running", InProgress, Some("p1")),
            entry("done", Completed, Some("p1")),
            entry("stopped", Cancelled, Some("p1")),
            entry("theirs", Pending, Some("p2")),
            entry("quick", Pending, None),
            entry("gone", Pending, Some("p3")),
        ];
        write_journal(&old_shared_file(bench.dir.path()), old).unwrap();
        assert_eq!(bench.load(1), (vec!["mine".into(), "running".into()], 2));
        assert_eq!(bench.load(1).1, 0, "told once");
        assert_eq!(bench.load(2), (vec!["theirs".into()], 0));
        assert_eq!(bench.load(1).0.len(), 2);
        assert_eq!(
            bench.files(),
            [
                "queue-1-100.json",
                "queue-2-200.json",
                "queue-set-aside.json"
            ]
        );
        assert_eq!(bench.ids_in("queue-set-aside.json"), ["quick", "gone"]);
    }

    /// Two sign-ins can hold one profile id. Which of them queued the row is
    /// not written anywhere: whoever looked first would have sent it.
    #[test]
    fn a_row_two_accounts_could_have_queued_goes_to_neither() {
        let bench = Bench::new();
        let old = vec![
            entry("shared", Pending, Some("both")),
            entry("mine", Pending, Some("p1")),
        ];
        write_journal(&old_shared_file(bench.dir.path()), old).unwrap();
        assert_eq!(bench.load(1), (vec!["mine".into()], 1));
        assert_eq!(bench.load(2), (vec![], 0));
        assert_eq!(bench.ids_in("queue-set-aside.json"), ["shared"]);
    }

    /// Seen at the first start of an update: the queue is asked for a moment
    /// before the account that takes over the profiles is created.
    #[test]
    fn the_queue_from_before_the_first_account_passes_to_it() {
        let bench = Bench::new();
        bench.sql("DELETE FROM users WHERE id = 2");
        let rows = vec![
            entry("saved", Pending, Some("p1")),
            entry("quick", Failed, None),
        ];
        bench.save(None, rows.clone());
        bench.save(Some(1), vec![entry("own", Pending, Some("p1"))]);
        for stopped in [false, true] {
            if stopped {
                // The account's journal was written, the other one not removed.
                write_journal(&bench.path("queue-local.json"), rows.clone()).unwrap();
                let mut own = rows.clone();
                own.push(entry("own", Pending, Some("p1")));
                bench.save(Some(1), own);
            }
            let queue = bench.restore(1);
            let ids: Vec<_> = queue.entries.iter().map(|row| row.id.as_str()).collect();
            assert_eq!(ids, ["own", "saved", "quick"]);
            assert_eq!((queue.local, queue.refused), (2, 0));
            assert_eq!(bench.files(), ["queue-1-100.json"]);
        }
        assert_eq!(bench.restore(1).local, 0);
    }

    /// Stopped halfway, and a transfer that passed ended meanwhile: it came back
    /// as one to resume. A row of an earlier start can have the same id.
    #[test]
    fn a_transfer_that_ended_during_a_stopped_handover_is_not_offered_again() {
        let bench = Bench::new();
        bench.sql("DELETE FROM users WHERE id = 2");
        let mut earlier = entry("transfer-1", Failed, Some("p1"));
        earlier.local_path = "/tmp/of an earlier start".into();
        let runs = entry("transfer-1", InProgress, Some("p1"));
        bench.save(Some(1), vec![earlier.clone(), runs.clone()]);
        let mut ended = runs;
        ended.status = Completed;
        bench.save(None, vec![ended.clone()]);
        let queue = bench.restore(1);
        assert_eq!(queue.entries, [earlier, ended]);
        assert_eq!(queue.local, 1);
    }

    /// Nothing passes while the rows to set aside cannot be: what the window
    /// clears meanwhile would come back from the account's journal.
    #[test]
    fn a_handover_that_cannot_set_rows_aside_passes_none() {
        let bench = Bench::new();
        bench.sql("DELETE FROM users WHERE id = 2");
        bench.save(None, vec![entry("early", Pending, Some("p1"))]);
        let old = vec![entry("quick", Pending, None)];
        write_journal(&old_shared_file(bench.dir.path()), old).unwrap();
        std::fs::write(bench.path("queue-set-aside.json"), b"{").unwrap();
        bench.try_load(Some(1)).unwrap_err();
        assert!(!bench.path("queue-1-100.json").exists());

        // Its rows are still of nobody, and so is what the window saves.
        bench.save(None, vec![]);
        std::fs::remove_file(bench.path("queue-set-aside.json")).unwrap();
        assert_eq!(bench.load(1), (vec![], 1));
    }

    /// The window sends its saves without waiting: one from before the account
    /// can arrive after its queue passed, and would be passed again.
    #[test]
    fn a_late_save_without_account_does_not_bring_its_rows_back() {
        let bench = Bench::new();
        bench.sql("DELETE FROM users WHERE id = 2");
        let early = vec![entry("early", Pending, Some("p1"))];
        // An account nobody loaded yet does not stop a window without one.
        bench.save(None, early.clone());
        assert_eq!(bench.load(1), (vec!["early".into()], 0));
        bench.save(Some(1), vec![]);
        save_for(&bench.conn, bench.dir.path(), None, early.clone()).unwrap_err();
        assert_eq!(bench.load(1), (vec![], 0));
        assert_eq!(bench.files(), Vec::<String>::new());

        // Without accounts again, the window has a queue of its own again.
        bench.sql("DELETE FROM users WHERE id = 1");
        bench.try_load(None).unwrap();
        bench.save(None, early);
        assert_eq!(bench.ids_in("queue-local.json"), ["early"]);
    }

    #[test]
    fn a_queue_without_account_is_set_aside_when_two_could_have_it() {
        let bench = Bench::new();
        bench.save(None, vec![entry("whose", Pending, Some("p1"))]);
        assert_eq!(bench.load(2), (vec![], 1));
        assert_eq!(bench.load(1), (vec![], 0));
        assert_eq!(bench.files(), ["queue-set-aside.json"]);
    }

    /// Seen live: the id of the page was looked up as it is, no row had an
    /// owner, and an update lost the queue of every saved server.
    #[test]
    fn the_owner_of_a_saved_profile_is_found_by_the_id_of_the_page() {
        struct Root(Option<PathBuf>);
        impl Drop for Root {
            fn drop(&mut self) {
                crate::portable::set_test_data_root(self.0.take());
            }
        }
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _root = Root(crate::portable::set_test_data_root(Some(
            dir.path().to_path_buf(),
        )));
        let vault = dir.path().join("vault.db");
        CredentialStore::write_test_vault(&vault, &[7; 32]);
        let store = CredentialStore::from_verified_key(&vault, &[7; 32]);
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        crate::user_partitions::migrate_legacy_payloads(
            &mut conn,
            Some(r#"[{"id":"srv_1","name":"One","protocol":"sftp","host":"one.example","port":22,"username":"anna"}]"#),
            None,
            &store.derive_user_partition_wrapping_key(),
        )
        .unwrap();
        let account = crate::user_partitions::active_user_id(&conn).unwrap();
        assert!(account.is_some(), "setup: the account was created");

        let queues = tempfile::tempdir().unwrap();
        let old = vec![
            entry("saved", Failed, Some("srv_1")),
            entry("gone", Failed, Some("srv_2")),
        ];
        write_journal(&old_shared_file(queues.path()), old).unwrap();
        let owners_of = |profile: &str| owners_in(&store, profile);
        let owner = Owner::of(&conn, account.unwrap()).unwrap();
        let queue = load_for(&conn, &owners_of, queues.path(), owner).unwrap();
        let ids: Vec<_> = queue.entries.iter().map(|row| row.id.as_str()).collect();
        assert_eq!((ids, queue.refused), (vec!["saved"], 1));
    }

    /// What 4.2.9 reads is `queue.json` alone, and it resumes a quick connect
    /// row on any server.
    #[test]
    fn an_older_version_finds_no_row_of_this_one() {
        let bench = Bench::new();
        for account in [Some(1), Some(2), None] {
            bench.save(account, vec![entry("quick", Pending, None)]);
        }
        assert_eq!(bench.files().len(), 3, "setup: all three were saved");
        assert!(!old_shared_file(bench.dir.path()).exists());
    }

    /// Nor a row that still waits for its account, or whose move was stopped:
    /// it would finish there, and be offered here again.
    #[test]
    fn an_older_version_finds_no_row_that_was_being_handed_out() {
        let bench = Bench::new();
        let old = old_shared_file(bench.dir.path());
        let waits = entry("waits", Pending, Some("p2"));
        write_journal(&old, vec![waits.clone()]).unwrap();
        let fails = |_: &str| Err("STORE_NOT_READY".to_string());
        let owner = Some(bench.owner(1));
        load_for(&bench.conn, &fails, bench.dir.path(), owner).unwrap_err();
        assert!(!old.exists(), "stopped before the first row");
        assert_eq!(bench.load(1), (vec![], 0));
        assert!(!old.exists(), "waiting for the other account");

        // The older version was opened meanwhile and left a row of its own.
        write_journal(&old, vec![waits, entry("since", Pending, Some("p2"))]).unwrap();
        assert_eq!(bench.load(2), (vec!["waits".into(), "since".into()], 0));
        assert_eq!(bench.files(), ["queue-2-200.json"]);
    }

    /// Opened again while rows wait, it leaves a second file. Its rows were
    /// copied before it went, and a load stopped in between left them to both.
    #[test]
    fn an_older_version_opened_again_finds_no_row_of_a_stopped_move() {
        let bench = Bench::new();
        let row = |id: &str| entry(id, Pending, Some("p2"));
        let old = old_shared_file(bench.dir.path());
        write_journal(&old, vec![row("waits")]).unwrap();
        assert_eq!(bench.load(1), (vec![], 0));

        write_journal(&old, vec![row("since")]).unwrap();
        rename_old_file(bench.dir.path()).unwrap();
        assert!(!old.exists(), "stopped before the copy");
        assert_eq!(bench.ids_in("queue-old.json"), ["waits"]);
        assert_eq!(bench.load(1), (vec![], 0));
        assert_eq!(bench.ids_in("queue-old.json"), ["waits", "since"]);

        // Stopped after the copy, and the older version was opened once more.
        write_journal(&renamed_old_file(bench.dir.path()), vec![row("since")]).unwrap();
        write_journal(&old, vec![row("third")]).unwrap();
        let all = ["waits", "since", "third"].map(String::from).to_vec();
        assert_eq!(bench.load(2), (all, 0));
        assert_eq!(bench.files(), ["queue-2-200.json"]);
    }

    /// Red if the account id alone names the file: an import replaces the
    /// accounts, and gives id 1 to somebody else.
    #[test]
    fn the_queue_of_an_account_that_is_gone_goes_with_it() {
        let bench = Bench::new();
        bench.save(Some(1), vec![entry("first", Pending, Some("p1"))]);
        bench.sql("UPDATE users SET created_at = 101 WHERE id = 1");
        assert_eq!(bench.load(1), (vec![], 0));
        assert_eq!(bench.files(), Vec::<String>::new());

        bench.save(Some(2), vec![entry("second", Pending, Some("p2"))]);
        bench.sql("DELETE FROM users WHERE id = 2");
        bench.load(1);
        assert_eq!(bench.files(), Vec::<String>::new());
    }

    /// The window goes on after an import, and what it had still to save, or to
    /// clear, reaches the journal of whoever has that id now.
    #[test]
    fn a_late_save_of_a_replaced_account_is_refused() {
        let bench = Bench::new();
        let before = bench.owner(1);
        bench.sql("UPDATE users SET created_at = 101 WHERE id = 1");
        let late = |rows| save_for(&bench.conn, bench.dir.path(), Some(before), rows);
        late(vec![entry("late", Pending, Some("p1"))]).unwrap_err();
        assert_eq!(bench.files(), Vec::<String>::new());

        bench.save(Some(1), vec![entry("theirs", Pending, Some("p1"))]);
        late(vec![entry("late", Pending, Some("p1"))]).unwrap_err();
        late(vec![]).unwrap_err();
        assert_eq!(bench.load(1), (vec!["theirs".into()], 0));

        bench.sql("DELETE FROM users WHERE id = 1");
        late(vec![]).unwrap_err();
    }

    /// Two writers without a common lock, as two processes are. On Windows a
    /// rename over a file somebody reads can be refused, which would fail here
    /// for another reason.
    #[cfg(unix)]
    #[test]
    fn two_writers_leave_the_whole_queue_of_one() {
        let bench = Bench::new();
        let path = bench.dir.path().join("queue-1-100.json");
        let queue = |name: &str, rows: usize| -> Vec<_> {
            (0..rows)
                .map(|n| entry(&format!("{name}-{n}"), Pending, Some("p1")))
                .collect()
        };
        let (few, many) = (queue("few", 2), queue("many", 400));
        std::thread::scope(|scope| {
            for rows in [&few, &many] {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..50 {
                        write_journal(path, rows.clone()).unwrap();
                        let seen = read_journal(path).unwrap().len();
                        assert!(seen == 2 || seen == 400, "half a queue: {seen}");
                    }
                });
            }
        });
        assert_eq!(bench.files(), ["queue-1-100.json"]);
    }

    /// Read as empty, it was written over by the next change of the queue, or
    /// by the rows an older version left for that account.
    #[test]
    fn a_queue_that_cannot_be_read_is_not_written_over() {
        let bench = Bench::new();
        let own = bench.path("queue-1-100.json");
        std::fs::write(&own, b"{").unwrap();
        let old = vec![entry("mine", Pending, Some("p1"))];
        write_journal(&old_shared_file(bench.dir.path()), old).unwrap();
        assert!(bench.try_load(Some(1)).unwrap_err().contains("queue-1-100"));
        for rows in [vec![entry("new", Pending, Some("p1"))], vec![]] {
            save_for(&bench.conn, bench.dir.path(), Some(bench.owner(1)), rows).unwrap_err();
        }
        assert_eq!(std::fs::read(&own).unwrap(), b"{");
        assert_eq!(bench.load(2), (vec![], 0), "the other account has its own");

        std::fs::remove_file(&own).unwrap();
        assert_eq!(bench.load(1), (vec!["mine".into()], 0));
    }

    /// The files of nobody in particular do not hold an account's queue back.
    #[test]
    fn an_old_queue_that_cannot_be_read_is_left_alone() {
        for name in [
            "queue.json",
            "queue-old.json",
            "queue-old-since.json",
            "queue-local.json",
        ] {
            let bench = Bench::new();
            bench.save(Some(1), vec![entry("own", Pending, Some("p1"))]);
            std::fs::write(bench.path(name), b"{").unwrap();
            assert_eq!(bench.load(1), (vec!["own".into()], 0));
            assert_eq!(std::fs::read(bench.path(name)).unwrap(), b"{", "{name}");
        }
    }
}
