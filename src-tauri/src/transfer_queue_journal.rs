// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Transfer-queue journal (TQ-7a): atomic persistence + restart detection.
//!
//! One file per account in `aeroftp_data_root()/transfer-queue/`. Stores
//! re-executable descriptors only; no byte-range resume and no auto-reconnect
//! on startup. Up to 4.2.9 there was one `queue.json` for every account, whose
//! rows did not say whose they were: it is read once to hand its rows out
//! ([`hand_out_old_rows`]) and never written with new ones, so that an older
//! version opened later finds nothing of this one in it.

use crate::credential_store::CredentialStore;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// Mutex to prevent concurrent journal writes from corrupting the file.
static QUEUE_JOURNAL_WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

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
    pub entries: Vec<TransferQueueJournalEntry>,
    /// Rows of an older version that say neither their account nor a server
    /// that is known here: dropped, and the user is told how many.
    pub refused: usize,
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

fn lock_writes() -> std::sync::MutexGuard<'static, ()> {
    QUEUE_JOURNAL_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The file of `account`, `None` when that account is gone. The creation time
/// is in the name: an import can bring in another person's accounts, with ids
/// that were in use here.
fn account_file(
    conn: &Connection,
    dir: &Path,
    account: Option<i64>,
) -> Result<Option<PathBuf>, String> {
    let Some(id) = account else {
        return Ok(Some(dir.join("queue-local.json")));
    };
    let created: Option<i64> = conn
        .query_row(
            "SELECT created_at FROM users WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("Read the account of the transfer queue: {e}"))?;
    Ok(created.map(|created| dir.join(format!("queue-{id}-{created}.json"))))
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
/// is logged and left where it is.
fn read_journal(path: &Path) -> Vec<TransferQueueJournalEntry> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::warn!("Cannot read the transfer queue {}: {e}", path.display());
            return Vec::new();
        }
    };
    match serde_json::from_slice::<TransferQueueJournal>(&data) {
        Ok(journal) => journal.entries,
        Err(e) => {
            tracing::warn!("Cannot parse the transfer queue {}: {e}", path.display());
            Vec::new()
        }
    }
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

/// Give the rows of the file every account shared up to 4.2.9 to who they
/// belong to. A saved profile of `account` names it. One of another account
/// waits in the file for that account, unseen. A quick connect does not say
/// its server, and a profile nobody has is gone: those are dropped and counted.
fn hand_out_old_rows(
    owners_of: ProfileOwners,
    dir: &Path,
    account: Option<i64>,
    own: &Path,
) -> Result<usize, String> {
    let old = old_shared_file(dir);
    let rows = read_journal(&old);
    if rows.is_empty() {
        return Ok(0);
    }
    let mut mine = read_journal(own);
    let (mut others, mut refused, before) = (Vec::new(), 0, mine.len());
    for row in rows.into_iter().filter(is_interrupted) {
        let owners: Vec<i64> = match (&row.profile_id, account) {
            (None, _) => Vec::new(),
            // Without accounts there is one list of profiles, and the page
            // looks the row's profile up in it before it resumes.
            (Some(_), None) => vec![0],
            (Some(profile), Some(_)) => owners_of(profile)?,
        };
        if owners.is_empty() {
            refused += 1;
        } else if !owners.contains(&account.unwrap_or(0)) {
            others.push(row);
        } else if !mine.contains(&row) {
            mine.push(row);
        }
    }
    // The account's file first: stopped here, the next load finds the rows in
    // both and takes them once.
    if mine.len() > before {
        write_journal(own, mine)?;
    }
    write_journal(&old, others)?;
    Ok(refused)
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
        if account_file(conn, dir, Some(id))?.as_deref() != Some(&file.path()) {
            let _ = std::fs::remove_file(file.path());
        }
    }
    Ok(())
}

fn load_for(
    conn: &Connection,
    owners_of: ProfileOwners,
    dir: &Path,
    account: Option<i64>,
) -> Result<RestoredQueue, String> {
    let _lock = lock_writes();
    let own = account_file(conn, dir, account)?.ok_or_else(|| "USER_NOT_FOUND".to_string())?;
    drop_orphans(conn, dir)?;
    let refused = hand_out_old_rows(owners_of, dir, account, &own)?;
    Ok(RestoredQueue {
        account,
        entries: read_journal(&own),
        refused,
    })
}

fn save_for(
    conn: &Connection,
    dir: &Path,
    account: Option<i64>,
    entries: Vec<TransferQueueJournalEntry>,
) -> Result<(), String> {
    let _lock = lock_writes();
    match account_file(conn, dir, account)? {
        Some(path) => write_journal(&path, entries),
        // Deleted with its transfers still in the window: nobody can have them.
        None => Ok(()),
    }
}

/// Keep `entries` as the queue of `account`, whichever account is active: a
/// transfer can end after another one was selected.
pub fn save_transfer_queue_journal(
    account: Option<i64>,
    entries: Vec<TransferQueueJournalEntry>,
) -> Result<(), String> {
    let conn = crate::user_partitions::open_or_init_cli()?;
    save_for(&conn, &queue_journal_dir()?, account, entries)
}

/// The queue of the active account, which must be unlocked.
pub fn load_transfer_queue_journal() -> Result<RestoredQueue, String> {
    let conn = crate::user_partitions::open_or_init_cli()?;
    let account = crate::user_partitions::active_user_id(&conn)?;
    if let Some(user) = account {
        crate::user_partitions::ensure_credential_user_unlocked(user)?;
    }
    let owners_of = |profile: &str| {
        let store = CredentialStore::from_cache().ok_or_else(|| "STORE_NOT_READY".to_string())?;
        owners_in(&store, profile)
    };
    load_for(&conn, &owners_of, &queue_journal_dir()?, account)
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

        fn save(&self, account: Option<i64>, entries: Vec<TransferQueueJournalEntry>) {
            save_for(&self.conn, self.dir.path(), account, entries).unwrap();
        }

        fn restore(&self, account: i64) -> RestoredQueue {
            let owners_of = |profile: &str| {
                Ok(match profile {
                    "p1" => vec![1],
                    "p2" => vec![2],
                    _ => vec![],
                })
            };
            load_for(&self.conn, &owners_of, self.dir.path(), Some(account)).unwrap()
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
        assert_eq!(bench.files(), ["queue-1-100.json", "queue-2-200.json"]);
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
        let queue = load_for(&conn, &owners_of, queues.path(), account).unwrap();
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

    /// Red if the account id alone names the file: an import replaces the
    /// accounts, and gives id 1 to somebody else.
    #[test]
    fn the_queue_of_an_account_that_is_gone_goes_with_it() {
        let bench = Bench::new();
        bench.save(Some(1), vec![entry("first", Pending, Some("p1"))]);
        bench
            .conn
            .execute("UPDATE users SET created_at = 101 WHERE id = 1", [])
            .unwrap();
        assert_eq!(bench.load(1), (vec![], 0));
        assert_eq!(bench.files(), Vec::<String>::new());

        bench.save(Some(2), vec![entry("second", Pending, Some("p2"))]);
        bench
            .conn
            .execute("DELETE FROM users WHERE id = 2", [])
            .unwrap();
        bench.save(Some(2), vec![entry("late", Pending, Some("p2"))]);
        bench.load(1);
        assert_eq!(bench.files(), Vec::<String>::new());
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
                        let seen = read_journal(path).len();
                        assert!(seen == 2 || seen == 400, "half a queue: {seen}");
                    }
                });
            }
        });
        assert_eq!(bench.files(), ["queue-1-100.json"]);
    }

    #[test]
    fn a_queue_that_cannot_be_read_is_left_alone() {
        let bench = Bench::new();
        std::fs::write(old_shared_file(bench.dir.path()), b"{").unwrap();
        assert_eq!(bench.load(1), (vec![], 0));
        assert_eq!(bench.files(), ["queue.json"]);
    }
}
