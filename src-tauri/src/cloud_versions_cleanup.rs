// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The cleanup of old versions that AeroCloud runs by itself, and the yes it
//! waits for.
//!
//! Until now only a button deleted versions, so a folder can hold years of them.
//! The first time some are past the rule of its settings, AeroFTP says how many
//! and how large they are, and deletes nothing until the user confirms. From
//! then on the cleanup runs by itself, for that folder and that rule: another
//! one is asked for again. A folder with no versions yet needs no question, for
//! the ones made from then on: others that appear later are asked about.
//!
//! The answer is in a file next to the sync index, not in the settings: those
//! are saved whole by a window that may have read them earlier. A file that
//! cannot be read is no yes.

use crate::cloud_config::CloudConfig;
use crate::sync::{index_filename, sync_index_dir};
use crate::sync_versioning::{CleanupStats, SavedCopy, SyncVersioning, VersioningStrategy};
use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often the cycles of a folder look for versions past their time.
const LOOKED_EVERY: Duration = Duration::from_secs(86400);

const FORMAT: u32 = 1;

/// What the user is asked to delete: the versions past the rule at `as_of`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub count: u64,
    pub bytes: u64,
    /// Another one for other versions, as many and as large as they may be. The
    /// user of the CLI confirms with it.
    pub code: String,
    pub as_of: DateTime<Utc>,
}

impl Waiting {
    /// `None` where there is nothing to ask about.
    fn of(copies: &[SavedCopy], as_of: DateTime<Utc>) -> Option<Self> {
        let mut named: Vec<_> = copies
            .iter()
            .map(|copy| (copy.path().as_os_str().as_encoded_bytes(), copy.size))
            .collect();
        named.sort_unstable();
        let mut code = Sha256::new();
        for (path, size) in named {
            code.update((path.len() as u64).to_le_bytes());
            code.update(path);
            code.update(size.to_le_bytes());
        }
        (!copies.is_empty()).then(|| Self {
            count: copies.len() as u64,
            bytes: copies.iter().map(|copy| copy.size).sum(),
            code: hex::encode(&code.finalize()[..6]),
            as_of,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u32,
    folder: PathBuf,
    rule: VersioningStrategy,
    confirmed: bool,
    /// Confirmed because the folder had no versions at this time, not by the
    /// user: it holds for the versions made since. The folder can have been empty
    /// only because its disk was away.
    since: Option<DateTime<Utc>>,
    /// "Not now": the question stays in the versions window only.
    not_now: bool,
    waiting: Option<Waiting>,
}

/// Where the cleanup of a folder stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CleanupState {
    /// The pair, as the event that ends its cycles names it.
    pub scope: String,
    pub folder: PathBuf,
    pub rule: VersioningStrategy,
    /// The user confirmed, or there was nothing to ask about.
    pub automatic: bool,
    pub not_now: bool,
    pub waiting: Option<Waiting>,
    /// Why the versions could not be counted. What waits is not known then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl CleanupState {
    fn of(config: &CloudConfig, record: Option<&Record>) -> Self {
        Self {
            scope: crate::cloud_service::CloudService::review_scope(config),
            folder: config.local_folder.clone(),
            rule: config.versioning_strategy.clone(),
            automatic: record.is_some_and(|record| record.confirmed),
            not_now: record.is_some_and(|record| record.not_now),
            waiting: record.and_then(|record| record.waiting.clone()),
            error: None,
        }
    }
}

/// What a confirmation did. `deleted` is `None` when what it confirmed is not
/// what is there any more: nothing was deleted, and `state` has the new count.
#[derive(Debug, Serialize)]
pub struct Confirmed {
    pub deleted: Option<CleanupStats>,
    pub state: CleanupState,
}

enum Stored {
    Missing,
    Unreadable,
    Record(Record),
}

impl Stored {
    fn read(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::Missing,
            Err(e) => {
                tracing::warn!("The answer on old versions cannot be read: {e}");
                return Self::Unreadable;
            }
        };
        match serde_json::from_slice::<Record>(&bytes) {
            Ok(record) if record.format == FORMAT => Self::Record(record),
            _ => {
                tracing::warn!("The answer on old versions is damaged, or of another AeroFTP");
                Self::Unreadable
            }
        }
    }

    /// The answer about the folder and the rule of `config`. One about others
    /// says nothing of these.
    fn about(self, config: &CloudConfig) -> Self {
        match self {
            Self::Record(record) if !record.is_about(config) => Self::Missing,
            stored => stored,
        }
    }
}

impl Record {
    fn new(config: &CloudConfig) -> Self {
        Self {
            format: FORMAT,
            folder: config.local_folder.clone(),
            rule: config.versioning_strategy.clone(),
            confirmed: false,
            since: None,
            not_now: false,
            waiting: None,
        }
    }

    /// Whether what confirms the cleanup, if anything does, holds for `copies`.
    fn covers(&self, copies: &[SavedCopy]) -> bool {
        // The name of a copy has the time in whole seconds.
        self.since
            .is_none_or(|since| copies.iter().all(|c| c.made_at() >= since.trunc_subsecs(0)))
    }

    fn is_about(&self, config: &CloudConfig) -> bool {
        self.folder == config.local_folder && self.rule == config.versioning_strategy
    }

    /// Whether the answer in the file is this yes. The settings can change, and
    /// it be forgotten, while the versions are counted or deleted.
    fn still_holds(&self, path: &Path) -> bool {
        self.confirmed && matches!(Stored::read(path), Stored::Record(now) if now == *self)
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        crate::sync::atomic_write(path, &bytes)
    }
}

#[cfg(test)]
thread_local! {
    /// Run once by [`confirm`], after what it checks and before the yes.
    static BEFORE_YES: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// The file with the answer for the folders of `config`. A pair turned off and
/// on again keeps it.
fn file_of(config: &CloudConfig) -> Result<PathBuf, String> {
    // The quick-pass tests run cycles without a data root of their own.
    #[cfg(test)]
    crate::portable::test_data_root_override().ok_or("a test without its own data root")?;
    let name = index_filename(
        &config.local_folder.to_string_lossy(),
        &config.remote_folder,
    );
    Ok(sync_index_dir()?.join(name).with_extension("versions"))
}

/// Held while the versions of a folder are counted or deleted, so that the app
/// and the CLI do it one at a time. Two pairs can share the folder.
fn lock_file(config: &CloudConfig) -> Result<std::fs::File, String> {
    let name = index_filename(&config.local_folder.to_string_lossy(), "");
    std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(sync_index_dir()?.join(name).with_extension("versions.lock"))
        .map_err(|e| e.to_string())
}

fn lock(config: &CloudConfig) -> Result<std::fs::File, String> {
    let file = lock_file(config)?;
    file.lock().map_err(|e| e.to_string())?;
    Ok(file)
}

/// The same without waiting: `None` while another one holds it.
fn try_lock(config: &CloudConfig) -> Result<Option<std::fs::File>, String> {
    let file = lock_file(config)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.to_string()),
    }
}

/// Held for the moment in which a yes is written or an answer is forgotten, and
/// never while the versions folder is read: the settings are saved meanwhile,
/// and its disk can be slow. Who holds it takes no other lock.
fn lock_answers() -> Result<std::fs::File, String> {
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(sync_index_dir()?.join("versions-answers.lock"))
        .map_err(|e| e.to_string())?;
    file.lock().map_err(|e| e.to_string())?;
    Ok(file)
}

fn versioning_of(config: &CloudConfig) -> SyncVersioning {
    SyncVersioning::new(&config.local_folder, config.versioning_strategy.clone())
}

/// What [`look`] found.
struct Found {
    record: Record,
    /// The versions past the rule. `None` if they were not counted: the user
    /// confirmed the cleanup, whatever it finds.
    expired: Option<Vec<SavedCopy>>,
}

/// Count what is past the rule, and record it unless the cleanup is already
/// confirmed. Deletes nothing. To call with the lock held.
fn look(config: &CloudConfig, path: &Path, now: DateTime<Utc>) -> Result<Option<Found>, String> {
    if config.versioning_strategy == VersioningStrategy::Disabled {
        remove(path)?;
        return Ok(None);
    }
    let before = Stored::read(path).about(config);
    if let Stored::Record(record) = &before {
        if record.confirmed && record.since.is_none() {
            return Ok(Some(Found {
                record: record.clone(),
                expired: None,
            }));
        }
    }
    let (expired, any) = versioning_of(config).expired(now)?;
    let mut record = match &before {
        // Versions from before have appeared: nobody confirmed those.
        Stored::Record(record) if !record.covers(&expired) => Record::new(config),
        Stored::Record(record) => record.clone(),
        Stored::Missing => Record {
            // Nothing was saved before: every version made from now on is made
            // under this rule, so there is nothing to ask about.
            confirmed: !any,
            since: (!any).then_some(now),
            ..Record::new(config)
        },
        // Nobody knows what it said.
        Stored::Unreadable => Record::new(config),
    };
    let found = match record.confirmed {
        true => None,
        false => Waiting::of(&expired, now),
    };
    // The same versions are the same question, with the time it was asked.
    let code = |waiting: &Option<Waiting>| waiting.as_ref().map(|w| w.code.clone());
    if code(&record.waiting) != code(&found) {
        record.waiting = found;
    }
    match &before {
        Stored::Record(before) if *before == record => {}
        // With nothing to ask, the file that cannot be read stays as it is.
        Stored::Unreadable if record.waiting.is_none() => {}
        _ => record.save(path)?,
    }
    Ok(Some(Found {
        record,
        expired: Some(expired),
    }))
}

/// Where the cleanup stands after a [`look`].
fn state_after(
    config: &CloudConfig,
    path: &Path,
    now: DateTime<Utc>,
) -> Result<CleanupState, String> {
    let found = look(config, path, now)?;
    Ok(CleanupState::of(config, found.as_ref().map(|f| &f.record)))
}

/// Where the cleanup of the folder of `config` stands now.
pub fn state(config: &CloudConfig) -> Result<CleanupState, String> {
    state_at(config, Utc::now())
}

/// Where the cleanup of each folder stands now. One that cannot be counted, as
/// when its disk is away, says why and does not hide the others.
pub fn states(configs: &[CloudConfig]) -> Vec<CleanupState> {
    let of = |config: &CloudConfig| {
        state(config).unwrap_or_else(|e| {
            tracing::warn!("Old versions were not counted: {e}");
            CleanupState {
                error: Some(e),
                ..CleanupState::of(config, None)
            }
        })
    };
    configs.iter().map(of).collect()
}

fn state_at(config: &CloudConfig, now: DateTime<Utc>) -> Result<CleanupState, String> {
    let path = file_of(config)?;
    let _lock = lock(config)?;
    state_after(config, &path, now)
}

/// Delete what is past the rule now, as the button of the versions window asks.
/// Waits for another cleanup of the folder, here or in the CLI.
pub fn clean_now(config: &CloudConfig) -> Result<CleanupStats, String> {
    let _lock = lock(config)?;
    versioning_of(config).cleanup()
}

/// Delete what the user was shown, `shown`, and let the cleanup run by itself
/// from now on. If it is not what is there any more, nothing is deleted.
pub fn confirm(config: &CloudConfig, shown: &Waiting) -> Result<Confirmed, String> {
    let path = file_of(config)?;
    let _lock = lock(config)?;
    let changed = || {
        Ok(Confirmed {
            deleted: None,
            state: state_after(config, &path, Utc::now())?,
        })
    };
    let record = match Stored::read(&path).about(config) {
        Stored::Record(record) if record.waiting.as_ref() == Some(shown) => record,
        _ => return changed(),
    };
    let versioning = versioning_of(config);
    let (expired, _) = versioning.expired(shown.as_of)?;
    if Waiting::of(&expired, shown.as_of).as_ref() != Some(shown) {
        return changed();
    }
    #[cfg(test)]
    if let Some(run) = BEFORE_YES.take() {
        run();
    }
    let answers = lock_answers()?;
    // The settings can have been changed since, and the question forgotten.
    if !matches!(Stored::read(&path), Stored::Record(now) if now == record) {
        drop(answers);
        return changed();
    }
    // The yes first: a yes that cannot be kept deletes nothing.
    let record = Record {
        confirmed: true,
        since: None,
        not_now: false,
        waiting: None,
        ..record
    };
    record.save(&path)?;
    drop(answers);
    Ok(Confirmed {
        deleted: Some(versioning.delete(expired, || record.still_holds(&path))?),
        state: CleanupState::of(config, Some(&record)),
    })
}

/// "Not now": nothing is deleted, and only the versions window goes on asking.
pub fn not_now(config: &CloudConfig) -> Result<CleanupState, String> {
    let path = file_of(config)?;
    let _lock = lock(config)?;
    let mut record = look(config, &path, Utc::now())?.map(|found| found.record);
    if let Some(record) = record
        .as_mut()
        .filter(|r| r.waiting.is_some() && !r.not_now)
    {
        record.not_now = true;
        record.save(&path)?;
    }
    Ok(CleanupState::of(config, record.as_ref()))
}

/// At the end of a full cycle, at the first one since the app started and then
/// once a day. Never stops a cycle: what fails is logged and done next time.
/// Nothing is deleted once `go_on` says no: AeroCloud was stopped, or the folder
/// is not the one of the cycle any more. A cleanup that this ended, or that found
/// another one at work, is left to the next cycle.
pub(crate) fn after_cycle(config: &CloudConfig, go_on: impl Fn() -> bool) {
    type Setting = (PathBuf, String);
    static LOOKED: Mutex<Option<HashMap<Setting, Instant>>> = Mutex::new(None);

    if !go_on() {
        return;
    }
    let Ok(path) = file_of(config) else { return };
    let rule = serde_json::to_string(&config.versioning_strategy).unwrap_or_default();
    let setting = (path, rule);
    let looked = || LOOKED.lock().unwrap_or_else(|e| e.into_inner());
    let recent = |at: &Instant| at.elapsed() < LOOKED_EVERY;
    if looked()
        .get_or_insert_default()
        .get(&setting)
        .is_some_and(recent)
    {
        return;
    }
    let lock = match try_lock(config) {
        Ok(None) => return,
        Ok(Some(lock)) => Ok(lock),
        Err(e) => Err(e),
    };
    let ended = Cell::new(false);
    let go_on = || {
        let yes = go_on();
        ended.set(ended.get() || !yes);
        yes
    };
    let cleaned = lock.and_then(|_lock| clean(config, Utc::now(), go_on));
    if !ended.get() {
        looked()
            .get_or_insert_default()
            .insert(setting, Instant::now());
    }
    match cleaned {
        Ok(Some(stats)) => {
            if stats.deleted_count > 0 {
                let (count, bytes) = (stats.deleted_count, stats.freed_bytes);
                tracing::info!("Deleted {count} old versions, {bytes} bytes");
            }
            if let Some(e) = stats.error {
                let count = stats.failed_count;
                tracing::warn!("{count} old versions could not be deleted: {e}");
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("Old versions were not cleaned up: {e}"),
    }
}

/// Delete what is past the rule if the user confirmed it, or record that it
/// waits. `None` where nothing may be deleted. To call with the lock held.
fn clean(
    config: &CloudConfig,
    now: DateTime<Utc>,
    go_on: impl Fn() -> bool,
) -> Result<Option<CleanupStats>, String> {
    let path = file_of(config)?;
    // A cycle can end with the rule it began with, changed meanwhile. What the
    // user answered about the new one stays: only [`state`], with the settings
    // just read, replaces an answer about others.
    if matches!(Stored::read(&path), Stored::Record(record) if !record.is_about(config)) {
        return Ok(None);
    }
    // Read under the lock, right before anything is deleted.
    match look(config, &path, now)? {
        Some(found) if found.record.confirmed => {
            let versioning = versioning_of(config);
            let expired = match found.expired {
                // These and no others: the answer was checked against them.
                Some(expired) => expired,
                None => versioning.expired(now)?.0,
            };
            let go_on = || go_on() && found.record.still_holds(&path);
            versioning.delete(expired, go_on).map(Some)
        }
        _ => Ok(None),
    }
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

fn forget(path: &Path) -> Result<(), String> {
    let _answers = lock_answers().inspect_err(|e| tracing::warn!("Not locked: {e}"));
    // An empty answer is a damaged one, which is no yes.
    remove(path).or_else(|e| std::fs::write(path, b"").map_err(|_| e))
}

/// Forget the answer for each setup of `before` that `after` does not have with
/// the same folders and rule: versions turned off and on again are asked about
/// again, and so is a folder that was removed and comes back.
pub(crate) fn forget_changed(before: &[CloudConfig], after: &[CloudConfig]) {
    let same = |a: &CloudConfig, b: &CloudConfig| {
        a.local_folder == b.local_folder
            && a.remote_folder == b.remote_folder
            && a.versioning_strategy == b.versioning_strategy
    };
    for config in before {
        if after.iter().any(|now| same(config, now)) {
            continue;
        }
        if let Err(e) = file_of(config).and_then(|path| forget(&path)) {
            tracing::warn!("The answer on old versions was not forgotten: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_pairs::with_cloud_pairs_mut;
    use crate::cloud_service::baseline_tests::with_isolated_index;
    use chrono::TimeDelta;

    /// A sync folder whose versions older than 30 days are to be deleted.
    fn setup() -> (tempfile::TempDir, CloudConfig) {
        let local = tempfile::tempdir().unwrap();
        let config = CloudConfig {
            enabled: true,
            local_folder: local.path().into(),
            remote_folder: "/remote".to_string(),
            versioning_strategy: VersioningStrategy::TrashCan { max_age_days: 30 },
            ..CloudConfig::default()
        };
        (local, config)
    }

    /// A version of `note.txt` made `days` ago, or one to come if negative.
    fn version(config: &CloudConfig, days: i64) -> PathBuf {
        version_of(config, in_days(-days))
    }

    fn version_of(config: &CloudConfig, made: DateTime<Utc>) -> PathBuf {
        let folder = config.local_folder.join(".aeroversions");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("note~{}.txt", made.format("%Y%m%d-%H%M%S")));
        std::fs::write(&path, b"old").unwrap();
        path
    }

    fn in_days(days: i64) -> DateTime<Utc> {
        Utc::now() + TimeDelta::days(days)
    }

    fn cleaned(config: &CloudConfig) -> Option<u32> {
        cleaned_at(config, Utc::now())
    }

    fn cleaned_at(config: &CloudConfig, now: DateTime<Utc>) -> Option<u32> {
        let stats = clean(config, now, || true).unwrap();
        stats.map(|stats| stats.deleted_count)
    }

    /// How many versions wait, and whether the cleanup runs by itself.
    fn stands(config: &CloudConfig) -> (Option<u64>, bool) {
        stands_at(config, Utc::now())
    }

    fn stands_at(config: &CloudConfig, now: DateTime<Utc>) -> (Option<u64>, bool) {
        let state = state_at(config, now).unwrap();
        (state.waiting.map(|waiting| waiting.count), state.automatic)
    }

    #[test]
    fn versions_from_before_are_deleted_only_after_a_yes() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let (old, older, recent) = (
                version(&config, 40),
                version(&config, 400),
                version(&config, 3),
            );
            assert_eq!(cleaned(&config), None);
            assert!(old.exists() && older.exists());
            let shown = state(&config).unwrap().waiting.unwrap();
            assert_eq!((shown.count, shown.bytes), (2, 6));
            assert_eq!(cleaned(&config), None, "asking is no yes");
            assert!(old.exists() && older.exists());

            let done = confirm(&config, &shown).unwrap();
            assert_eq!(done.deleted.unwrap().deleted_count, 2);
            assert!(!old.exists() && !older.exists() && recent.exists());
            assert_eq!(stands(&config), (None, true));

            // From now on by itself.
            version(&config, 50);
            assert_eq!(cleaned(&config), Some(1));
            assert!(recent.exists());
        });
    }

    #[test]
    fn a_folder_without_versions_needs_no_question() {
        with_isolated_index(async {
            let (_local, config) = setup();
            // At the end of a second, in which a version can still be made.
            let now = Utc::now().trunc_subsecs(0) + TimeDelta::milliseconds(900);
            assert_eq!(cleaned_at(&config, now), Some(0));
            let made_since = version_of(&config, now);
            assert_eq!(stands(&config), (None, true));
            // Past the rule, and not cleaned up yet: nothing to ask either.
            assert_eq!(stands_at(&config, in_days(40)), (None, true));
            assert!(made_since.exists());
            assert_eq!(cleaned_at(&config, in_days(40)), Some(1));
            assert!(!made_since.exists());
        });
    }

    /// A folder is also empty while its disk is away and only the place where it
    /// is mounted is left. The versions that come back with the disk, or that the
    /// user copies there, are asked about.
    #[test]
    fn versions_from_before_that_appear_later_are_asked_about() {
        with_isolated_index(async {
            for seen_by_a_cycle in [false, true] {
                let look_at = |config: &CloudConfig| {
                    if seen_by_a_cycle {
                        assert_eq!(cleaned(config), Some(0));
                    } else {
                        assert_eq!(stands(config), (None, true));
                    }
                };
                let (_local, config) = setup();
                look_at(&config);
                let old = version(&config, 40);
                assert_eq!(cleaned(&config), None, "by a cycle: {seen_by_a_cycle}");
                assert!(old.exists());
                assert_eq!(stands(&config), (Some(1), false));

                // Not past the rule when they appear: nothing to ask until one is.
                let (_local, config) = setup();
                look_at(&config);
                let (kept, made_since) = (version(&config, 3), version(&config, -1));
                assert_eq!(cleaned(&config), Some(0));
                assert_eq!(cleaned_at(&config, in_days(40)), None);
                assert!(kept.exists() && made_since.exists());
                assert_eq!(stands_at(&config, in_days(40)), (Some(2), false));
            }
        });
    }

    /// Versions from before that are not past the rule yet: nothing to ask now,
    /// and no yes either. The question comes with the first one that is.
    #[test]
    fn versions_from_before_are_asked_about_when_they_expire() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let kept = version(&config, 3);
            assert_eq!(cleaned(&config), None);
            assert_eq!(stands(&config), (None, false));
            assert_eq!(cleaned_at(&config, in_days(60)), None);
            assert!(kept.exists());
            assert_eq!(stands_at(&config, in_days(60)), (Some(1), false));
        });
    }

    #[test]
    fn a_yes_deletes_only_what_was_shown() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let old = version(&config, 40);
            let shown = state(&config).unwrap().waiting.unwrap();
            let another = version(&config, 50);

            let done = confirm(&config, &shown).unwrap();
            assert!(done.deleted.is_none());
            assert!(old.exists() && another.exists());
            assert!(!done.state.automatic);
            let shown = done.state.waiting.unwrap();
            assert_eq!(shown.count, 2);

            // One that expires after the count waits for the next cleanup.
            let soon = version(&config, 29);
            let later = Waiting {
                as_of: shown.as_of,
                ..shown
            };
            let done = confirm(&config, &later).unwrap();
            assert_eq!(done.deleted.unwrap().deleted_count, 2);
            assert!(soon.exists());
        });
    }

    /// A confirmation of a count AeroFTP never made, here one of a day to come,
    /// deletes nothing.
    #[test]
    fn a_yes_to_something_never_shown_deletes_nothing() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let (old, recent) = (version(&config, 40), version(&config, 3));
            let shown = state(&config).unwrap().waiting.unwrap();
            let made_up = Waiting {
                count: 2,
                bytes: 6,
                code: shown.code,
                as_of: shown.as_of + TimeDelta::days(60),
            };
            assert!(confirm(&config, &made_up).unwrap().deleted.is_none());
            assert!(old.exists() && recent.exists());
            assert!(!state(&config).unwrap().automatic);
        });
    }

    #[test]
    fn another_folder_or_rule_is_asked_about_again() {
        with_isolated_index(async {
            let (_local, config) = setup();
            assert_eq!(cleaned(&config), Some(0));
            let made_since = version(&config, -1);

            let mut other = config.clone();
            other.versioning_strategy = VersioningStrategy::TrashCan { max_age_days: 90 };
            assert_eq!(cleaned_at(&other, in_days(400)), None);
            assert_eq!(stands_at(&other, in_days(400)), (Some(1), false));
            assert!(made_since.exists());

            let (_elsewhere, other) = setup();
            let there = version(&other, 400);
            assert_eq!(cleaned(&other), None);
            assert!(there.exists());
        });
    }

    /// Off and on again between two cycles, in the settings of the folder and in
    /// those of a pair: the yes from before does not hold.
    #[test]
    fn versions_turned_off_and_on_again_are_asked_about_again() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let save = |rule: &VersioningStrategy| {
                let config = CloudConfig {
                    versioning_strategy: rule.clone(),
                    ..config.clone()
                };
                crate::cloud_config::save_cloud_config(&config).unwrap();
            };
            save(&config.versioning_strategy);
            assert_eq!(cleaned(&config), Some(0));
            let made_since = version(&config, -1);
            save(&VersioningStrategy::Disabled);
            save(&config.versioning_strategy);
            assert_eq!(cleaned_at(&config, in_days(40)), None);
            assert!(made_since.exists());

            let (_local, config) = setup();
            let save = |rule: &VersioningStrategy| {
                with_cloud_pairs_mut(|stored| {
                    let mut pair = crate::cloud_pairs::CloudPathPair::from_legacy(&config);
                    pair.versioning_strategy = rule.clone();
                    stored.pairs = vec![pair];
                    Ok(())
                })
                .unwrap();
            };
            save(&config.versioning_strategy);
            assert_eq!(cleaned(&config), Some(0));
            let made_since = version(&config, -1);
            save(&VersioningStrategy::Disabled);
            save(&config.versioning_strategy);
            assert_eq!(cleaned_at(&config, in_days(40)), None);
            assert!(made_since.exists());
        });
    }

    /// The same while a confirmation runs: what it read is forgotten meanwhile.
    #[test]
    fn a_yes_to_a_question_forgotten_meanwhile_deletes_nothing() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let old = version(&config, 40);
            let shown = state(&config).unwrap().waiting.unwrap();
            let off = CloudConfig {
                versioning_strategy: VersioningStrategy::Disabled,
                ..config.clone()
            };
            let setting = config.clone();
            BEFORE_YES.set(Some(Box::new(move || forget_changed(&[setting], &[off]))));
            assert!(confirm(&config, &shown).unwrap().deleted.is_none());
            assert!(old.exists() && !state(&config).unwrap().automatic);
        });
    }

    /// Nobody forgets an answer between the check and the yes, nor the reverse.
    #[test]
    fn an_answer_is_confirmed_or_forgotten_one_at_a_time() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let old = version(&config, 40);
            let shown = state(&config).unwrap().waiting.unwrap();
            let (done, ended) = std::sync::mpsc::channel();
            for forget in [false, true] {
                let other = lock_answers().unwrap();
                let (config, shown, done) = (config.clone(), shown.clone(), done.clone());
                let at_it = std::thread::spawn(move || {
                    if forget {
                        forget_changed(&[config], &[]);
                    } else {
                        confirm(&config, &shown).unwrap();
                    }
                    done.send(()).unwrap();
                });
                let early = ended.recv_timeout(Duration::from_millis(300));
                assert!(early.is_err(), "did not wait, forget: {forget}");
                assert_eq!(old.exists(), !forget);
                drop(other);
                at_it.join().unwrap();
                ended.recv().unwrap();
            }
            version(&config, 40);
            assert!(!state(&config).unwrap().automatic);
        });
    }

    /// The settings change, or AeroCloud is stopped, while the versions are being
    /// counted or deleted: the ones not deleted yet stay.
    #[test]
    fn a_cleanup_ends_where_the_yes_does() {
        with_isolated_index(async {
            for (stopped, at) in [(true, 1), (true, 2), (true, 3), (false, 1), (false, 3)] {
                let (_local, config) = setup();
                let shown = {
                    version(&config, 40);
                    state(&config).unwrap().waiting.unwrap()
                };
                confirm(&config, &shown).unwrap();
                let old = [40, 50, 60].map(|days| version(&config, days));
                let asked = Cell::new(0);
                let go_on = || {
                    asked.set(asked.get() + 1);
                    if asked.get() == at && !stopped {
                        forget_changed(std::slice::from_ref(&config), &[]);
                    }
                    asked.get() < at || !stopped
                };
                let stats = clean(&config, Utc::now(), go_on).unwrap().unwrap();
                let left = old.iter().filter(|old| old.exists()).count();
                let case = format!("stopped: {stopped}, at {at}");
                // Asked once before anything, then before each version.
                let deleted = at.max(2) - 2;
                assert_eq!(
                    (stats.deleted_count, left),
                    (deleted, 3 - deleted as usize),
                    "{case}"
                );
            }
        });
    }

    /// An answer that cannot be removed is emptied, and an empty one is no yes.
    #[cfg(unix)]
    #[test]
    fn an_answer_that_cannot_be_removed_does_not_hold() {
        use std::os::unix::fs::PermissionsExt;
        with_isolated_index(async {
            let (_local, config) = setup();
            assert_eq!(cleaned(&config), Some(0));
            let made_since = version(&config, -1);
            let index = sync_index_dir().unwrap();
            let allow = |mode| {
                std::fs::set_permissions(&index, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            allow(0o500);
            if std::fs::write(index.join("probe"), b"").is_ok() {
                allow(0o700);
                return; // root writes anywhere
            }
            forget_changed(std::slice::from_ref(&config), &[]);
            allow(0o700);
            assert_eq!(cleaned_at(&config, in_days(40)), None);
            assert!(made_since.exists());
        });
    }

    /// A cycle can end with the rule it began with, changed meanwhile: what the
    /// user answered about the new one stays.
    #[test]
    fn a_cycle_with_an_earlier_rule_leaves_the_answer_about_the_new_one() {
        with_isolated_index(async {
            let (_local, earlier) = setup();
            let mut config = earlier.clone();
            config.versioning_strategy = VersioningStrategy::TrashCan { max_age_days: 90 };
            let old = version(&config, 100);
            let shown = state(&config).unwrap().waiting.unwrap();
            assert!(confirm(&config, &shown).unwrap().deleted.is_some());
            assert!(!old.exists());

            let kept = version(&config, 40);
            assert_eq!(cleaned(&earlier), None);
            assert!(kept.exists());
            assert_eq!(stands(&config), (None, true));
        });
    }

    /// The versions that were counted are gone, and there are as many others of
    /// the same size: the question is about these, whether they have expired
    /// since or are older.
    #[test]
    fn a_question_about_versions_that_are_gone_is_asked_anew() {
        with_isolated_index(async {
            for age in [32, 400] {
                let (_local, config) = setup();
                let gone = version(&config, 50);
                let shown = state_at(&config, in_days(-3)).unwrap().waiting.unwrap();
                std::fs::remove_file(gone).unwrap();
                let other = version(&config, age);

                let done = confirm(&config, &shown).unwrap();
                assert!(done.deleted.is_none() && other.exists(), "{age}");
                let asked = done.state.waiting.unwrap();
                assert_eq!((asked.count, asked.bytes), (shown.count, shown.bytes));
                // Counted again, it is the same question.
                assert_eq!(state(&config).unwrap().waiting.as_ref(), Some(&asked));
                let done = confirm(&config, &asked).unwrap();
                assert_eq!(done.deleted.unwrap().deleted_count, 1, "{age}");
                assert!(!other.exists(), "{age}");
            }
        });
    }

    #[test]
    fn not_now_deletes_nothing_and_lasts() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let old = version(&config, 40);
            assert!(not_now(&config).unwrap().not_now);
            version(&config, 50);
            assert_eq!(cleaned(&config), None);
            let state = state(&config).unwrap();
            assert!(state.not_now && !state.automatic);
            let shown = state.waiting.unwrap();
            assert_eq!(shown.count, 2);
            assert!(old.exists());
            // It can still be confirmed later.
            let done = confirm(&config, &shown).unwrap();
            assert_eq!(done.deleted.unwrap().deleted_count, 2);
        });
    }

    #[test]
    fn an_answer_that_cannot_be_read_is_no_yes() {
        with_isolated_index(async {
            for broken in ["", "{\"format\":1,\"confirmed\":true", "of the future"] {
                let (_local, config) = setup();
                assert_eq!(cleaned(&config), Some(0));
                let path = file_of(&config).unwrap();
                let bytes = match broken {
                    "of the future" => std::fs::read_to_string(&path)
                        .unwrap()
                        .replace("\"format\":1", "\"format\":2"),
                    broken => broken.to_string(),
                };
                std::fs::write(&path, &bytes).unwrap();
                // Not even with nothing in the folder.
                assert_eq!(cleaned(&config), None, "{broken}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
                let made_since = version(&config, -1);
                let later = in_days(40);
                assert_eq!(cleaned_at(&config, later), None, "{broken}");
                assert!(made_since.exists(), "{broken}");
                assert_eq!(stands_at(&config, later), (Some(1), false), "{broken}");
            }
        });
    }

    #[test]
    fn a_versions_folder_that_cannot_be_read_is_not_an_empty_one() {
        with_isolated_index(async {
            let (local, config) = setup();
            let versions = local.path().join(".aeroversions");
            std::fs::write(&versions, b"no folder").unwrap();
            assert!(clean(&config, Utc::now(), || true).is_err());
            std::fs::remove_file(&versions).unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(local.path().join("unplugged"), &versions).unwrap();
                assert!(clean(&config, Utc::now(), || true).is_err());
                std::fs::remove_file(&versions).unwrap();
            }
            let old = version(&config, 40);
            assert_eq!(cleaned(&config), None);
            assert!(old.exists());

            let (gone, config) = setup();
            drop(gone);
            assert!(
                clean(&config, Utc::now(), || true).is_err(),
                "the folder is away"
            );
        });
    }

    /// A cycle does not wait for another cleanup of the folder. What was skipped
    /// or stopped is done by the next cycle, what was done not before a day.
    #[test]
    fn a_cleanup_that_was_skipped_or_stopped_is_done_by_the_next_cycle() {
        with_isolated_index(async {
            for case in ["skipped", "stopped"] {
                let (_local, config) = setup();
                version(&config, 40);
                let shown = state(&config).unwrap().waiting.unwrap();
                confirm(&config, &shown).unwrap();

                let old = version(&config, 40);
                let other = (case == "skipped").then(|| lock(&config).unwrap());
                let asked = Cell::new(0);
                after_cycle(&config, || {
                    asked.set(asked.get() + 1);
                    case == "skipped" || asked.get() < 3
                });
                assert!(old.exists(), "{case}");
                drop(other);
                after_cycle(&config, || true);
                assert!(!old.exists(), "{case}");

                let old = version(&config, 40);
                after_cycle(&config, || true);
                assert!(old.exists(), "{case}");
            }
        });
    }

    #[test]
    fn a_folder_that_cannot_be_counted_says_why_and_hides_no_other() {
        with_isolated_index(async {
            let ((gone, away), (_local, here)) = (setup(), setup());
            drop(gone);
            version(&here, 40);
            let states = states(&[away.clone(), here]);
            assert_eq!(states[0].folder, away.local_folder);
            assert!(states[0].error.is_some() && states[0].waiting.is_none());
            assert!(states[1].error.is_none() && states[1].waiting.is_some());
        });
    }

    /// The button waits for the other one, and deletes without a question: who
    /// presses it has the versions in front.
    #[test]
    fn the_button_waits_for_another_cleanup() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let old = version(&config, 40);
            let other = lock(&config).unwrap();
            let (done, ended) = std::sync::mpsc::channel();
            let button = std::thread::spawn({
                let config = config.clone();
                move || done.send(clean_now(&config)).unwrap()
            });
            let early = ended.recv_timeout(Duration::from_millis(300));
            assert!(early.is_err() && old.exists(), "it did not wait");
            drop(other);
            assert_eq!(ended.recv().unwrap().unwrap().deleted_count, 1);
            button.join().unwrap();
            assert!(!old.exists());
        });
    }

    /// The user is told that versions are still there, and the yes holds: the
    /// next cleanup tries again.
    #[cfg(unix)]
    #[test]
    fn versions_that_cannot_be_deleted_are_counted() {
        use std::os::unix::fs::PermissionsExt;
        with_isolated_index(async {
            let (local, config) = setup();
            let old = version(&config, 40);
            let shown = state(&config).unwrap().waiting.unwrap();
            let versions = local.path().join(".aeroversions");
            let allow = |mode| {
                std::fs::set_permissions(&versions, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            allow(0o500);
            if std::fs::write(versions.join("probe"), b"").is_ok() {
                allow(0o700);
                return; // root writes anywhere
            }
            let done = confirm(&config, &shown).unwrap();
            let stats = done.deleted.unwrap();
            allow(0o700);
            assert_eq!((stats.deleted_count, stats.failed_count), (0, 1));
            assert!(stats.error.is_some_and(|e| e.contains("denied")));
            assert!(old.exists() && done.state.automatic);
            assert_eq!(cleaned(&config), Some(1));
        });
    }
}
