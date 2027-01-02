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

use crate::cloud_config::{with_cloud_config_mut, CloudConfig};
use crate::cloud_pairs::with_cloud_pairs_mut;
use crate::sync::{index_filename, sync_index_dir};
use crate::sync_versioning::{CleanupStats, SavedCopy, SyncVersioning, VersioningStrategy};
use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How often the cycles of a folder look for versions past their time.
const LOOKED_EVERY: Duration = Duration::from_secs(86400);

/// When they look again after a cleanup that failed. Not at each cycle: what is
/// wrong with the folder can last, and it is read whole every time.
const TRIED_AGAIN_AFTER: Duration = Duration::from_secs(3600);

const FORMAT: u32 = 1;

/// Why a confirmation deleted less than what it was given for, or nothing.
const SETTINGS_CHANGED: &str = "the settings of this folder changed meanwhile";

const ANOTHER_RULE: &str = "Another AeroCloud pair keeps old versions in this local folder by a \
    different rule, so none was deleted. Give the pairs the same rule, or remove one of them.";

/// What the user is asked to delete: the versions past the rule at `as_of`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub count: u64,
    pub bytes: u64,
    /// Another one for other versions, as many and as large as they may be, and for
    /// the same ones under another rule or in another pair: the yes is to what the
    /// rule deletes later too. The user of the CLI confirms with it.
    pub code: String,
    pub as_of: DateTime<Utc>,
}

impl Waiting {
    /// `None` where there is nothing to ask about.
    fn of(config: &CloudConfig, copies: &[SavedCopy], as_of: DateTime<Utc>) -> Option<Self> {
        let rule = serde_json::to_vec(&config.versioning_strategy).unwrap_or_default();
        let mut named: Vec<_> = copies
            .iter()
            .map(|copy| {
                let path = copy.path().as_os_str().as_encoded_bytes();
                (path, copy.size, copy.modified())
            })
            .collect();
        named.sort_unstable();
        let mut code = Sha256::new();
        let mut add = |bytes: &[u8]| {
            code.update((bytes.len() as u64).to_le_bytes());
            code.update(bytes);
        };
        add(config.local_folder.as_os_str().as_encoded_bytes());
        add(config.remote_folder.as_bytes());
        add(&rule);
        for (path, size, modified) in named {
            add(path);
            add(&size.to_le_bytes());
            add(&modified.map_or_else(Vec::new, |nanos| nanos.to_le_bytes().to_vec()));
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
    /// What the last cleanup after a cycle could not delete, and why. Known to
    /// the app that ran it, until one succeeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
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
            failed: None,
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

    /// If the answer in the file is still this yes, the lock that keeps it so, to
    /// hold while one version is deleted. The settings can change, and it be
    /// forgotten, while the versions are counted or deleted.
    fn hold(&self, path: &Path) -> Result<Option<std::fs::File>, String> {
        let answers = lock_answers()?;
        let holds =
            self.confirmed && matches!(Stored::read(path), Stored::Record(now) if now == *self);
        Ok(holds.then_some(answers))
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        crate::sync::atomic_write(path, &bytes)
    }
}

#[cfg(test)]
thread_local! {
    /// Run once, before a yes is written: by [`confirm`] after what it checks, by
    /// [`look`] after the count.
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
///
/// A pair can be saved before its folder is chosen. Its versions would be those
/// of the folder AeroFTP runs in, so there is no lock for it, and without one
/// nothing is counted or deleted.
fn lock_file(config: &CloudConfig) -> Result<std::fs::File, String> {
    if !config.local_folder.is_absolute() {
        return Err("The local folder is not set, or is not a full path".to_string());
    }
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

/// Held for the moment in which a yes is written, an answer is forgotten or one
/// version is deleted, and never while the versions folder is read: the settings
/// are saved meanwhile, and its disk can be slow. Who holds it takes no other
/// lock.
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
        false => Waiting::of(config, &expired, now),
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
        _ => {
            #[cfg(test)]
            if record.confirmed {
                BEFORE_YES.take().into_iter().for_each(|run| run());
            }
            record.save(path)?;
        }
    }
    // Settings changed during the count found no answer to forget, and this yes
    // would be there when the earlier ones come back. A change made from here on
    // finds it.
    if record.confirmed && !matches!(before, Stored::Record(_)) && !yes_is_of_the_settings(config) {
        forget(path)?;
        return Ok(None);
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
        let state = state(config).unwrap_or_else(|e| {
            tracing::warn!("Old versions were not counted: {e}");
            CleanupState {
                error: Some(e),
                ..CleanupState::of(config, None)
            }
        });
        let tried = Setting::of(config).and_then(|setting| tried().get(&setting).cloned());
        CleanupState {
            failed: tried.and_then(|tried| tried.failed),
            ..state
        }
    };
    configs.iter().map(of).collect()
}

fn state_at(config: &CloudConfig, now: DateTime<Utc>) -> Result<CleanupState, String> {
    let path = file_of(config)?;
    let _lock = lock(config)?;
    state_after(config, &path, now)
}

/// Delete what is past the rule now, as the button of the versions window asks.
/// Waits for another cleanup of the folder, here or in the CLI, and deletes
/// nothing more once the settings `config` was read from have changed.
pub fn clean_now(config: &CloudConfig) -> Result<CleanupStats, String> {
    clean_now_if(config, is_saved)
}

fn clean_now_if(
    config: &CloudConfig,
    is_saved: impl Fn(&CloudConfig) -> Result<bool, String>,
) -> Result<CleanupStats, String> {
    let _lock = lock(config)?;
    if !is_saved(config)? {
        return Err(format!("{SETTINGS_CHANGED}, so nothing was deleted"));
    }
    let versioning = versioning_of(config);
    let (expired, _) = versioning.expired(Utc::now())?;
    let mut stats = versioning.delete(expired, || Ok(is_saved(config)?.then_some(())))?;
    count_what_a_change_left(&mut stats);
    if stats.failed_count == 0 {
        worked(config);
    }
    Ok(stats)
}

/// A deletion the user asked for that changed settings ended: what it left was
/// not deleted, and why.
fn count_what_a_change_left(stats: &mut CleanupStats) {
    if stats.stopped {
        stats.failed_count += stats.left;
        stats
            .error
            .get_or_insert_with(|| SETTINGS_CHANGED.to_string());
    }
}

/// Whether the saved settings still have the folders and the rule of `config`.
/// An error where another pair keeps its versions in the same folder by another
/// rule.
fn is_saved(config: &CloudConfig) -> Result<bool, String> {
    let saved = saved_setups()?;
    refuse_another_rule(config, &saved)?;
    Ok(saved.iter().any(|now| same_setup(config, now)))
}

/// Whether an automatic yes can stay. Settings that cannot be read do not say so.
fn yes_is_of_the_settings(config: &CloudConfig) -> bool {
    saved_setups().is_ok_and(|saved| {
        // Most tests save no settings.
        #[cfg(test)]
        if saved.iter().all(|now| !now.enabled) {
            return true;
        }
        saved.iter().any(|now| same_setup(config, now))
    })
}

/// The versions of a local folder are in one place, whatever server each of its
/// pairs syncs with. Nobody can tell which pair saved one, so none is deleted
/// where another pair, on or off, keeps them by another rule.
fn refuse_another_rule(config: &CloudConfig, saved: &[CloudConfig]) -> Result<(), String> {
    let another = saved.iter().any(|now| {
        now.local_folder == config.local_folder
            && now.versioning_strategy != config.versioning_strategy
            && now.versioning_strategy != VersioningStrategy::Disabled
    });
    match another {
        true => Err(ANOTHER_RULE.to_string()),
        false => Ok(()),
    }
}

/// The setups as they are saved, on or off. Read under the lock of the settings:
/// a save forgets the answer and then writes, and between the two the file still
/// has the earlier rule.
fn saved_setups() -> Result<Vec<CloudConfig>, String> {
    let mut saved: Vec<CloudConfig> = with_cloud_pairs_mut(|list| {
        Ok(list
            .pairs
            .iter()
            .map(|pair| pair.to_cloud_config())
            .collect())
    })?;
    if saved.is_empty() {
        saved.push(with_cloud_config_mut(|config| Ok(config.clone()))?);
    }
    Ok(saved)
}

/// Delete what the user was shown, `shown`, and let the cleanup run by itself
/// from now on. If it is not what is there any more, nothing is deleted, and
/// neither is it if the settings `config` was read from have changed.
pub fn confirm(config: &CloudConfig, shown: &Waiting) -> Result<Confirmed, String> {
    confirm_if(config, shown, is_saved)
}

fn confirm_if(
    config: &CloudConfig,
    shown: &Waiting,
    is_saved: impl FnOnce(&CloudConfig) -> Result<bool, String>,
) -> Result<Confirmed, String> {
    let path = file_of(config)?;
    let _lock = lock(config)?;
    // Whoever counted the versions with settings read before a change has asked
    // the question again after it was forgotten. Nobody does from here on: that
    // takes the lock, and a change made later forgets this question.
    if !is_saved(config)? {
        return Err(format!("{SETTINGS_CHANGED}, so nothing was deleted"));
    }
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
    if Waiting::of(config, &expired, shown.as_of).as_ref() != Some(shown) {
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
    let done = versioning.delete(expired, || record.hold(&path));
    let failed = match &done {
        Ok(stats) => failure(stats),
        Err(e) => Some(e.clone()),
    };
    match (failed, Setting::of(config)) {
        // The cycle that found the question has had its look of the day.
        (Some(e), Some(setting)) => {
            let (at, failed) = (Instant::now(), Some(e));
            tried().insert(setting, Tried { at, failed });
        }
        _ => worked(config),
    }
    let mut stats = done?;
    count_what_a_change_left(&mut stats);
    Ok(Confirmed {
        deleted: Some(stats),
        // The settings can have been changed since the yes, and it be forgotten.
        state: match Stored::read(&path).about(config) {
            Stored::Record(now) => CleanupState::of(config, Some(&now)),
            _ => CleanupState::of(config, None),
        },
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

/// A folder with its answer and its rule, which the cycles clean up.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Setting(PathBuf, String);

impl Setting {
    fn of(config: &CloudConfig) -> Option<Self> {
        let rule = serde_json::to_string(&config.versioning_strategy).ok()?;
        Some(Self(file_of(config).ok()?, rule))
    }
}

/// The last cleanup of a setting after a cycle.
#[derive(Clone)]
struct Tried {
    at: Instant,
    failed: Option<String>,
}

fn tried() -> std::sync::MutexGuard<'static, HashMap<Setting, Tried>> {
    static TRIED: LazyLock<Mutex<HashMap<Setting, Tried>>> = LazyLock::new(Mutex::default);
    TRIED.lock().unwrap_or_else(|e| e.into_inner())
}

/// How many versions a cleanup could not delete, and why.
fn failure(stats: &CleanupStats) -> Option<String> {
    let error = stats.error.as_ref()?;
    Some(format!("{} ({error})", stats.failed_count))
}

/// A cleanup the user asked for deleted all it had to: what an earlier one could
/// not do is done.
fn worked(config: &CloudConfig) {
    let Some(setting) = Setting::of(config) else {
        return;
    };
    if let Some(last) = tried().get_mut(&setting) {
        last.failed = None;
    }
}

/// At the end of a full cycle, at the first one since the app started and then
/// once a day. Never stops a cycle: what fails is logged, shown with the old
/// versions of the folder, and tried again by a cycle an hour later. Nothing is
/// deleted once `go_on` says no: AeroCloud was stopped, or the folder is not the
/// one of the cycle any more. A cleanup that this ended, or that found another
/// one at work, is left to the next cycle. Says whether it looked, so whether
/// what was read of the versions before it can be out of date.
pub(crate) fn after_cycle(config: &CloudConfig, go_on: impl Fn() -> bool) -> bool {
    after_cycle_at(config, Instant::now(), go_on)
}

fn after_cycle_at(config: &CloudConfig, now: Instant, go_on: impl Fn() -> bool) -> bool {
    if !go_on() {
        return false;
    }
    let Some(setting) = Setting::of(config) else {
        return false;
    };
    let too_early = |last: &Tried| {
        let wait = match last.failed {
            Some(_) => TRIED_AGAIN_AFTER,
            None => LOOKED_EVERY,
        };
        now.saturating_duration_since(last.at) < wait
    };
    if tried().get(&setting).is_some_and(too_early) {
        return false;
    }
    let lock = match try_lock(config) {
        Ok(None) => return false,
        Ok(Some(lock)) => Ok(lock),
        Err(e) => Err(e),
    };
    let mut stopped = false;
    let cleaned = lock.and_then(|_lock| clean(config, Utc::now(), go_on));
    let failed = match cleaned {
        Ok(stats) => {
            let stats = stats.unwrap_or_default();
            stopped = stats.stopped;
            if stats.deleted_count > 0 {
                let (count, bytes) = (stats.deleted_count, stats.freed_bytes);
                tracing::info!("Deleted {count} old versions, {bytes} bytes");
            }
            failure(&stats)
        }
        Err(e) => Some(e),
    };
    if let Some(e) = &failed {
        tracing::warn!("The old versions were not all deleted: {e}");
    }
    if !stopped {
        tried().insert(setting, Tried { at: now, failed });
    }
    true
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
            refuse_another_rule(config, &saved_setups()?)?;
            let versioning = versioning_of(config);
            let expired = match found.expired {
                // These and no others: the answer was checked against them.
                Some(expired) => expired,
                None => versioning.expired(now)?.0,
            };
            let go_on = || match go_on() {
                true => found.record.hold(&path),
                false => Ok(None),
            };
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
    // A confirmation writes its yes only over the question it answers.
    if path.try_exists().is_ok_and(|there| !there) {
        return Ok(());
    }
    // Without the lock, a confirmation that runs now could write it again.
    let _answers = lock_answers()?;
    // An empty answer is a damaged one, which is no yes.
    remove(path).or_else(|e| std::fs::write(path, b"").map_err(|_| e))
}

fn same_setup(a: &CloudConfig, b: &CloudConfig) -> bool {
    a.local_folder == b.local_folder
        && a.remote_folder == b.remote_folder
        && a.versioning_strategy == b.versioning_strategy
}

/// Forget the answer for each setup of `before` that `after` does not have with
/// the same folders and rule: versions turned off and on again are asked about
/// again, and so is a folder that was removed and comes back. To call before
/// `after` is saved, and not to save it on an error: a yes would outlive the
/// settings it was given for.
pub(crate) fn forget_changed(before: &[CloudConfig], after: &[CloudConfig]) -> Result<(), String> {
    // As in `file_of`.
    #[cfg(test)]
    if crate::portable::test_data_root_override().is_none() {
        return Ok(());
    }
    for config in before {
        if after.iter().any(|now| same_setup(config, now)) {
            continue;
        }
        file_of(config)
            .and_then(|path| forget(&path))
            .map_err(|e| format!("The answer on old versions was not forgotten: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_service::baseline_tests::with_isolated_index;
    use chrono::TimeDelta;
    use std::cell::Cell;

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

    /// The configs of these tests are not saved in the settings.
    fn confirm(config: &CloudConfig, shown: &Waiting) -> Result<Confirmed, String> {
        confirm_if(config, shown, |_| Ok(true))
    }

    fn clean_now(config: &CloudConfig) -> Result<CleanupStats, String> {
        clean_now_if(config, |_| Ok(true))
    }

    fn save_pairs(configs: &[&CloudConfig]) {
        with_cloud_pairs_mut(|list| {
            let pairs = configs.iter().enumerate().map(|(n, config)| {
                let mut pair = crate::cloud_pairs::CloudPathPair::from_legacy(config);
                pair.id = format!("pair-{n}");
                pair.versioning_strategy = config.versioning_strategy.clone();
                pair
            });
            list.pairs = pairs.collect();
            Ok(())
        })
        .unwrap();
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
            BEFORE_YES.set(Some(Box::new(move || {
                forget_changed(&[setting], &[off]).unwrap()
            })));
            assert!(confirm(&config, &shown).unwrap().deleted.is_none());
            assert!(old.exists() && !state(&config).unwrap().automatic);
        });
    }

    /// The CLI read the settings, then another rule was saved and the question
    /// forgotten. Counted with what it read, the question is there again, with
    /// the same code: it is not one of the saved rule, and nothing is deleted.
    /// The button, which can have waited for another cleanup, is the same.
    #[test]
    fn a_yes_with_settings_read_before_a_change_deletes_nothing() {
        with_isolated_index(async {
            for (changed, button) in [(true, false), (true, true), (false, false), (false, true)] {
                let (_local, config) = setup();
                let save = |rule: VersioningStrategy| {
                    with_cloud_pairs_mut(|list| {
                        let mut pair = crate::cloud_pairs::CloudPathPair::from_legacy(&config);
                        pair.versioning_strategy = rule;
                        list.pairs = vec![pair];
                        Ok(())
                    })
                    .unwrap();
                };
                save(config.versioning_strategy.clone());
                let old = version(&config, 40);
                let shown = state(&config).unwrap().waiting.unwrap();
                if changed {
                    save(VersioningStrategy::Disabled);
                    assert!(!file_of(&config).unwrap().exists());
                }
                let again = state(&config).unwrap().waiting.unwrap();
                assert_eq!(again.code, shown.code);
                let refused = match button {
                    true => super::clean_now(&config).is_err(),
                    false => super::confirm(&config, &again).is_err(),
                };
                let case = format!("changed: {changed}, button: {button}");
                assert_eq!((refused, old.exists()), (changed, changed), "{case}");
            }
        });
    }

    /// The button too ends where the settings change, and says what it left.
    #[test]
    fn the_button_deletes_nothing_more_after_a_change() {
        with_isolated_index(async {
            let (_local, config) = setup();
            save_pairs(&[&config]);
            let old = [40, 50].map(|days| version(&config, days));
            let off = CloudConfig {
                versioning_strategy: VersioningStrategy::Disabled,
                ..config.clone()
            };
            let change = move || save_pairs(&[&off]);
            crate::sync_versioning::BEFORE_REMOVE.set(Some(Box::new(change)));
            let stats = super::clean_now(&config).unwrap();
            assert_eq!((stats.deleted_count, stats.failed_count), (1, 1));
            assert_eq!(stats.error.as_deref(), Some(SETTINGS_CHANGED));
            assert_eq!(old.iter().filter(|old| old.exists()).count(), 1);
        });
    }

    /// Another rule is saved while an empty folder is being counted: the yes that
    /// needed no question is not there when the earlier rule comes back.
    #[test]
    fn an_automatic_yes_does_not_outlive_its_settings() {
        with_isolated_index(async {
            for changed in [false, true] {
                let (_local, config) = setup();
                save_pairs(&[&config]);
                let off = CloudConfig {
                    versioning_strategy: VersioningStrategy::Disabled,
                    ..config.clone()
                };
                if changed {
                    BEFORE_YES.set(Some(Box::new(move || save_pairs(&[&off]))));
                }
                assert_eq!(state(&config).unwrap().automatic, !changed);
                save_pairs(&[&config]);
                let made_since = version(&config, -1);
                let cleaned = cleaned_at(&config, in_days(40));
                assert_eq!(cleaned, (!changed).then_some(1), "changed: {changed}");
                assert_eq!(made_since.exists(), changed);
            }
        });
    }

    /// One local folder synced with two servers has one place for its versions:
    /// the shorter rule does not delete what the other pair keeps.
    #[test]
    fn versions_another_pair_keeps_are_not_deleted() {
        with_isolated_index(async {
            let longer = VersioningStrategy::TrashCan { max_age_days: 90 };
            for (on, rule, kept) in [
                (true, longer.clone(), true),
                (false, longer, true),
                (true, VersioningStrategy::Disabled, false),
                (true, setup().1.versioning_strategy, false),
            ] {
                let (_local, config) = setup();
                save_pairs(&[&config]);
                version(&config, 40);
                let shown = state(&config).unwrap().waiting.unwrap();
                super::confirm(&config, &shown).unwrap();
                let other = CloudConfig {
                    enabled: on,
                    remote_folder: "/elsewhere".to_string(),
                    versioning_strategy: rule,
                    ..config.clone()
                };
                save_pairs(&[&config, &other]);
                let case = format!("{other:?}");
                let why = |refused: Option<String>| {
                    assert_eq!(refused.as_deref(), kept.then_some(ANOTHER_RULE), "{case}");
                };

                let old = version(&config, 40);
                why(clean(&config, Utc::now(), || true).err());
                assert_eq!(old.exists(), kept, "{case}");
                let old = version(&config, 40);
                why(super::clean_now(&config).err());
                assert_eq!(old.exists(), kept, "{case}");
                // Asked again, as after a change of the rule.
                std::fs::remove_file(file_of(&config).unwrap()).unwrap();
                let old = version(&config, 40);
                let shown = state(&config).unwrap().waiting.unwrap();
                why(super::confirm(&config, &shown).err());
                assert_eq!(old.exists(), kept, "{case}");
            }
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
                        forget_changed(&[config], &[]).unwrap();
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
                        forget_changed(std::slice::from_ref(&config), &[]).unwrap();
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
            drop(lock_answers().unwrap());
            allow(0o500);
            if std::fs::write(index.join("probe"), b"").is_ok() {
                allow(0o700);
                return; // root writes anywhere
            }
            // Neither removed nor emptied: what is said stops the save.
            let answer = file_of(&config).unwrap();
            let writable = std::fs::metadata(&answer).unwrap().permissions();
            std::fs::set_permissions(&answer, std::fs::Permissions::from_mode(0o400)).unwrap();
            assert!(forget_changed(std::slice::from_ref(&config), &[]).is_err());
            std::fs::set_permissions(&answer, writable).unwrap();

            forget_changed(std::slice::from_ref(&config), &[]).unwrap();
            allow(0o700);
            assert_eq!(cleaned_at(&config, in_days(40)), None);
            assert!(made_since.exists());
        });
    }

    /// Where the answer cannot be forgotten safely, the new settings are not saved:
    /// the yes would be there when the old ones come back.
    #[test]
    fn settings_are_not_saved_when_the_answer_cannot_be_forgotten() {
        with_isolated_index(async {
            let (_local, config) = setup();
            crate::cloud_config::save_cloud_config(&config).unwrap();
            let save_pair = |rule: &VersioningStrategy| {
                with_cloud_pairs_mut(|stored| {
                    let mut pair = crate::cloud_pairs::CloudPathPair::from_legacy(&config);
                    pair.versioning_strategy = rule.clone();
                    stored.pairs = vec![pair];
                    Ok(())
                })
            };
            save_pair(&config.versioning_strategy).unwrap();
            assert_eq!(cleaned(&config), Some(0));
            // Nobody can take this lock.
            let lock = sync_index_dir().unwrap().join("versions-answers.lock");
            let _ = std::fs::remove_file(&lock);
            std::fs::create_dir(&lock).unwrap();

            let off = CloudConfig {
                versioning_strategy: VersioningStrategy::Disabled,
                ..config.clone()
            };
            assert!(crate::cloud_config::save_cloud_config(&off).is_err());
            assert!(save_pair(&VersioningStrategy::Disabled).is_err());
            let rule = &config.versioning_strategy;
            let main = crate::cloud_config::load_cloud_config();
            let pairs = crate::cloud_pairs::load_cloud_pairs_config().pairs;
            assert_eq!(&main.versioning_strategy, rule);
            assert_eq!(&pairs[0].versioning_strategy, rule);

            // What has no answer to forget is saved.
            let (_elsewhere, other) = setup();
            forget_changed(&[other], &[]).unwrap();
        });
    }

    /// A change of the settings waits for the version that is being deleted, and
    /// the next one is not: none is deleted after its yes is gone.
    #[test]
    fn a_version_is_deleted_while_its_yes_is_held() {
        with_isolated_index(async {
            for by_the_user in [true, false] {
                let (_local, config) = setup();
                let old = version(&config, 40);
                let shown = state(&config).unwrap().waiting.unwrap();
                let held = std::rc::Rc::new(Cell::new(None));
                let seen = held.clone();
                let look = move || {
                    let file = std::fs::File::options()
                        .write(true)
                        .open(sync_index_dir().unwrap().join("versions-answers.lock"))
                        .unwrap();
                    seen.set(Some(matches!(
                        file.try_lock(),
                        Err(std::fs::TryLockError::WouldBlock)
                    )));
                };
                if by_the_user {
                    crate::sync_versioning::BEFORE_REMOVE.set(Some(Box::new(look)));
                    confirm(&config, &shown).unwrap();
                } else {
                    confirm(&config, &shown).unwrap();
                    version(&config, 40);
                    crate::sync_versioning::BEFORE_REMOVE.set(Some(Box::new(look)));
                    assert_eq!(cleaned(&config), Some(1));
                }
                assert!(!old.exists());
                assert_eq!(held.get(), Some(true), "by the user: {by_the_user}");
            }
        });
    }

    /// A file put in the place of a version, as large as it was, is not what the
    /// user was asked about.
    #[test]
    fn a_file_in_the_place_of_a_version_is_not_deleted() {
        with_isolated_index(async {
            // Before 1970 too, where a file can have a date.
            for (was, is) in [(1_700_000_000, 1_800_000_000), (-300_000_000, -200_000_000)] {
                let (_local, config) = setup();
                let old = version(&config, 40);
                let dated = |seconds| {
                    let time = filetime::FileTime::from_unix_time(seconds, 0);
                    filetime::set_file_mtime(&old, time).unwrap();
                };
                dated(was);
                let shown = state(&config).unwrap().waiting.unwrap();
                std::fs::write(&old, b"new").unwrap();
                dated(is);
                let asked = confirm(&config, &shown).unwrap();
                assert!(asked.deleted.is_none() && old.exists(), "{was} to {is}");
            }
        });
    }

    /// Settings changed while the versions are deleted take the yes back: the
    /// reply says so, and the cleanup is not taken for the one of the day.
    #[test]
    fn a_yes_taken_back_halfway_is_not_reported_as_given() {
        with_isolated_index(async {
            let (_local, config) = setup();
            let take_back = |answer: &Path| {
                let answer = answer.to_path_buf();
                let run = move || std::fs::remove_file(answer).unwrap();
                crate::sync_versioning::BEFORE_REMOVE.set(Some(Box::new(run)));
            };
            let left = || {
                versioning_of(&config)
                    .list_versions("note.txt")
                    .unwrap()
                    .len()
            };
            version(&config, 40);
            version(&config, 50);
            let shown = state(&config).unwrap().waiting.unwrap();
            let answer = file_of(&config).unwrap();
            take_back(&answer);
            let done = confirm(&config, &shown).unwrap();
            let stats = done.deleted.unwrap();
            assert_eq!((stats.deleted_count, stats.failed_count), (1, 1));
            assert_eq!(stats.error.as_deref(), Some(SETTINGS_CHANGED));
            assert!(!done.state.automatic && left() == 1);

            let shown = state(&config).unwrap().waiting.unwrap();
            confirm(&config, &shown).unwrap();
            let yes = std::fs::read(&answer).unwrap();
            version(&config, 40);
            version(&config, 50);
            let now = Instant::now();
            take_back(&answer);
            after_cycle_at(&config, now, || true);
            assert_eq!(left(), 1);
            std::fs::write(&answer, yes).unwrap();
            after_cycle_at(&config, now, || true);
            assert_eq!(left(), 0);
        });
    }

    /// The same versions past another rule, or in another pair, are another
    /// question: the yes is also to what that rule deletes later.
    #[test]
    fn the_code_is_of_one_rule_and_one_pair() {
        with_isolated_index(async {
            let (_local, config) = setup();
            version(&config, 40);
            (1..=5).for_each(|days| drop(version(&config, days)));
            let shown = state(&config).unwrap().waiting.unwrap();
            let mut rule = config.clone();
            rule.versioning_strategy = VersioningStrategy::Simple { max_copies: 5 };
            let mut pair = config.clone();
            pair.remote_folder = "/elsewhere".to_string();
            for other in [rule, pair] {
                let asked = state(&other).unwrap().waiting.unwrap();
                assert_eq!((asked.count, asked.bytes), (shown.count, shown.bytes));
                assert_ne!(asked.code, shown.code);
            }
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

    /// A pair can be saved before its folder is chosen. Its versions are not those
    /// of the folder AeroFTP runs in.
    #[test]
    fn without_a_full_path_nothing_is_counted_or_deleted() {
        with_isolated_index(async {
            for folder in ["", "docs"] {
                let (_local, mut config) = setup();
                config.local_folder = folder.into();
                let shown = Waiting {
                    count: 1,
                    bytes: 3,
                    code: String::new(),
                    as_of: Utc::now(),
                };
                for refused in [
                    state(&config).err(),
                    confirm(&config, &shown).err(),
                    not_now(&config).err(),
                    clean_now(&config).err(),
                ] {
                    assert!(
                        refused.is_some_and(|e| e.contains("local folder")),
                        "{folder:?}"
                    );
                }
            }
        });
    }

    /// What a cycle could not clean up is said with the folder, and tried again
    /// an hour later, not at each cycle and not a day later.
    #[test]
    fn a_cleanup_that_failed_is_shown_and_tried_again() {
        with_isolated_index(async {
            for fixed_by_the_button in [false, true] {
                let (local, config) = setup();
                version(&config, 40);
                let shown = state(&config).unwrap().waiting.unwrap();
                confirm(&config, &shown).unwrap();
                let failed = || states(std::slice::from_ref(&config)).remove(0).failed;

                let versions = local.path().join(".aeroversions");
                let _ = std::fs::remove_dir_all(&versions);
                std::fs::write(&versions, b"no folder").unwrap();
                let start = Instant::now();
                assert!(after_cycle_at(&config, start, || true));
                assert!(failed().is_some());

                std::fs::remove_file(&versions).unwrap();
                let old = version(&config, 40);
                let minutes = |m: u64| start + Duration::from_secs(60 * m);
                assert!(!after_cycle_at(&config, minutes(59), || true));
                assert!(old.exists() && failed().is_some());
                if fixed_by_the_button {
                    clean_now(&config).unwrap();
                } else {
                    assert!(after_cycle_at(&config, minutes(60), || true));
                }
                assert!(!old.exists() && failed().is_none());

                let old = version(&config, 40);
                after_cycle_at(&config, minutes(60 * 24), || true);
                assert_eq!(old.exists(), !fixed_by_the_button);
                after_cycle_at(&config, minutes(60 * 25), || true);
                assert!(!old.exists());
            }
        });
    }

    /// The same for versions that are found and cannot be deleted.
    #[cfg(unix)]
    #[test]
    fn versions_that_cannot_be_deleted_are_tried_again() {
        use std::os::unix::fs::PermissionsExt;
        with_isolated_index(async {
            let (_local, config) = setup();
            version(&config, 40);
            let shown = state(&config).unwrap().waiting.unwrap();
            confirm(&config, &shown).unwrap();
            let old = version(&config, 40);
            let folder = old.parent().unwrap();
            let allow = |mode| {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            let failed = || states(std::slice::from_ref(&config)).remove(0).failed;
            allow(0o500);
            if std::fs::write(folder.join("probe"), b"").is_ok() {
                allow(0o700);
                return; // root writes anywhere
            }
            let start = Instant::now();
            after_cycle_at(&config, start, || true);
            allow(0o700);
            assert!(failed().is_some_and(|e| e.starts_with("1 (")) && old.exists());
            after_cycle_at(&config, start + TRIED_AGAIN_AFTER, || true);
            assert!(failed().is_none() && !old.exists());
        });
    }

    /// The cycle that found the question has looked already: what the yes could
    /// not delete is tried again an hour later, not at the look of the next day.
    #[cfg(unix)]
    #[test]
    fn what_a_yes_could_not_delete_is_tried_again_an_hour_later() {
        use std::os::unix::fs::PermissionsExt;
        with_isolated_index(async {
            let (_local, config) = setup();
            let old = version(&config, 40);
            assert!(after_cycle_at(&config, Instant::now(), || true));
            let shown = state(&config).unwrap().waiting.unwrap();
            let folder = old.parent().unwrap();
            let allow = |mode| {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            allow(0o500);
            if std::fs::write(folder.join("probe"), b"").is_ok() {
                allow(0o700);
                return; // root writes anywhere
            }
            let before = Instant::now();
            confirm(&config, &shown).unwrap();
            allow(0o700);
            let failed = || states(std::slice::from_ref(&config)).remove(0).failed;
            assert!(failed().is_some_and(|e| e.starts_with("1 (")));
            let almost = before + TRIED_AGAIN_AFTER - Duration::from_secs(60);
            assert!(!after_cycle_at(&config, almost, || true) && old.exists());
            after_cycle_at(&config, Instant::now() + TRIED_AGAIN_AFTER, || true);
            assert!(failed().is_none() && !old.exists());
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
