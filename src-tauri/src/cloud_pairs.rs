// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroCloud Pairs Store (Q1 separate from AeroSync)
// cloud_pairs.json + CloudPairsConfig + CloudPathPair
// Never reuses multi_path.json (pairs saved by AeroSync).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use crate::cloud_config::{default_compress_level, CloudConfig, ConflictStrategy};
use crate::sync::CompareDirection;
use crate::sync_versioning::VersioningStrategy;

/// Serializes concurrent writes to the cloud pairs file
static PAIRS_WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// One sync pair for AeroCloud (local <-> remote under one profile).
/// Carries its own credentials profile, direction, excludes, strategies etc.
/// This is AeroCloud's unit (distinct from AeroSync's PathPair).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudPathPair {
    pub id: String,
    pub name: String,
    pub local_path: PathBuf,
    pub remote_path: String,
    pub enabled: bool,

    /// Name of the saved server profile (from vault)
    #[serde(default)]
    pub server_profile: String,

    /// As [`CloudConfig::server_profile_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_profile_id: Option<String>,

    /// As [`CloudConfig::account`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,

    /// "ftp", "sftp", "mega", etc. Resolved at sync time for CLI-created pairs.
    #[serde(default = "default_protocol_type")]
    pub protocol_type: String,

    /// Protocol-specific params (e.g. S3 bucket). Empty for profile-driven.
    #[serde(default)]
    pub connection_params: serde_json::Value,

    #[serde(default)]
    pub sync_direction: CompareDirection,

    #[serde(default = "default_preserve_remote_deletes")]
    pub preserve_remote_deletes: bool,
    /// One-way Update keeps newer destinations; deletion requires a proven Cloud
    /// transfer to this side and unchanged destination metadata. Old indices grant no proof.
    #[serde(default)]
    pub update_only: bool,

    #[serde(default)]
    pub compress_enabled: bool,

    #[serde(default = "default_compress_level")]
    pub compress_level: i32,

    #[serde(default)]
    pub conflict_strategy: ConflictStrategy,

    #[serde(default)]
    pub versioning_strategy: VersioningStrategy,

    /// Remote subfolders to skip (relative to remote_path).
    #[serde(default)]
    pub excluded_folders: Vec<String>,

    /// Local exclude patterns (mirrors CloudConfig exclude_patterns for the pair).
    #[serde(default)]
    pub exclude_patterns: Vec<String>,

    /// Per-pair last successful sync (for future per-pair telemetry / UI).
    pub last_sync: Option<DateTime<Utc>>,

    /// As [`CloudConfig::setup_id`]: new when the pair is added, or moved to
    /// other folders or another profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_id: Option<String>,
}

fn default_protocol_type() -> String {
    "ftp".to_string()
}

fn default_preserve_remote_deletes() -> bool {
    true
}

impl CloudPathPair {
    /// Build from a legacy single CloudConfig (for seeding the first pair
    /// or one-time migration). Does not write the pairs file.
    pub fn from_legacy(legacy: &CloudConfig) -> Self {
        let name = if legacy.cloud_name.trim().is_empty() {
            "Primary".to_string()
        } else {
            legacy.cloud_name.clone()
        };
        CloudPathPair {
            id: "legacy-0".to_string(),
            name,
            local_path: legacy.local_folder.clone(),
            remote_path: legacy.remote_folder.clone(),
            enabled: legacy.enabled,
            server_profile: legacy.server_profile.clone(),
            server_profile_id: legacy.server_profile_id.clone(),
            account: legacy.account.clone(),
            protocol_type: legacy.protocol_type.clone(),
            connection_params: legacy.connection_params.clone(),
            sync_direction: legacy.sync_direction,
            preserve_remote_deletes: legacy.preserve_remote_deletes,
            update_only: legacy.update_only,
            compress_enabled: legacy.compress_enabled,
            compress_level: legacy.compress_level,
            conflict_strategy: legacy.conflict_strategy.clone(),
            versioning_strategy: legacy.versioning_strategy.clone(),
            excluded_folders: legacy.excluded_folders.clone(),
            exclude_patterns: legacy.exclude_patterns.clone(),
            last_sync: legacy.last_sync,
            setup_id: legacy.setup_id.clone(),
        }
    }

    /// Convert this pair into a CloudConfig that the existing sync engine
    /// (CloudService, sync_one_config, providers, index etc) can consume
    /// unchanged. Non-per-pair fields fall back to CloudConfig defaults.
    pub fn to_cloud_config(&self) -> CloudConfig {
        CloudConfig {
            enabled: self.enabled,
            // paused and scheduling flags remain under the global/legacy config
            // for v1 (global schedule + per-pair enable)
            local_folder: self.local_path.clone(),
            remote_folder: self.remote_path.clone(),
            server_profile: self.server_profile.clone(),
            server_profile_id: self.server_profile_id.clone(),
            account: self.account.clone(),
            sync_interval_secs: 86400,
            sync_on_change: true,
            sync_on_startup: false,
            exclude_patterns: if self.exclude_patterns.is_empty() {
                // fall back to the well-known defaults that CloudConfig::default sets
                CloudConfig::default().exclude_patterns
            } else {
                self.exclude_patterns.clone()
            },
            last_sync: self.last_sync,
            setup_id: self.setup_id.clone(),
            pair_id: Some(self.id.clone()),
            conflict_strategy: self.conflict_strategy.clone(),
            public_url_base: None,
            sync_direction: self.sync_direction,
            preserve_remote_deletes: self.preserve_remote_deletes,
            update_only: self.update_only,
            compress_enabled: self.compress_enabled,
            compress_level: self.compress_level,
            protocol_type: self.protocol_type.clone(),
            connection_params: self.connection_params.clone(),
            excluded_folders: self.excluded_folders.clone(),
            versioning_strategy: self.versioning_strategy.clone(),
            // other fields (paused, cloud_name) left at default
            ..CloudConfig::default()
        }
    }
}

/// Config file holding 0..N AeroCloud pairs.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CloudPairsConfig {
    #[serde(default)]
    pub pairs: Vec<CloudPathPair>,
    /// Hint for future parallel execution (default serial for v1).
    #[serde(default)]
    pub parallel_pairs: bool,
}

/// Path to cloud_pairs.json (sibling to cloud_config.json)
pub(crate) fn get_pairs_path() -> PathBuf {
    crate::portable::aeroftp_data_root()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("cloud_pairs.json")
}

/// Load pairs config (absent file => empty pairs, back-compat path).
pub fn load_cloud_pairs_config() -> CloudPairsConfig {
    load_cloud_pairs_config_unlocked()
}

fn load_cloud_pairs_config_unlocked() -> CloudPairsConfig {
    let path = get_pairs_path();
    if path.exists() {
        match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str(&content) {
                Ok(cfg) => return cfg,
                Err(e) => {
                    tracing::warn!(
                        "Failed to parse cloud pairs: {}",
                        crate::util::describe_json_error(&e)
                    );
                }
            },
            Err(e) => {
                tracing::warn!("Failed to read cloud pairs: {}", e);
            }
        }
    }
    CloudPairsConfig::default()
}

/// Strict load for the write path at an explicit location: a missing file
/// is the default, a file that exists but cannot be read or parsed is an
/// error, so a mutator never treats it as empty and overwrites what it
/// could not read. `exists()` is deliberately not used: it reports false on
/// metadata errors too, which would pick the default and lose the file.
fn load_cloud_pairs_config_strict_at(path: &Path) -> Result<CloudPairsConfig, String> {
    read_cloud_pairs_config_at(path).map_err(|e| match e {
        PairsFileError::Unreadable(e) | PairsFileError::Damaged(e) => e,
    })
}

/// Why the pairs file could not be loaded.
enum PairsFileError {
    /// It could not be read now. A later read may find its pairs.
    Unreadable(String),
    /// It was read, and its content is no pair list.
    Damaged(String),
}

fn read_cloud_pairs_config_at(path: &Path) -> Result<CloudPairsConfig, PairsFileError> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CloudPairsConfig::default());
        }
        Err(e) => {
            let text = format!("Failed to read cloud pairs '{}': {}", path.display(), e);
            // Bytes that were read and are not text.
            return Err(if e.kind() == std::io::ErrorKind::InvalidData {
                PairsFileError::Damaged(text)
            } else {
                PairsFileError::Unreadable(text)
            });
        }
    };
    serde_json::from_str(&content).map_err(|e| {
        PairsFileError::Damaged(format!(
            "Failed to parse cloud pairs '{}': {}",
            path.display(),
            crate::util::describe_json_error(&e)
        ))
    })
}

/// Whether the pairs file holds no pair list at all: no sync can run from it
/// as it is. False for a file that cannot be read now.
pub(crate) fn pairs_file_is_damaged() -> bool {
    matches!(
        read_cloud_pairs_config_at(&get_pairs_path()),
        Err(PairsFileError::Damaged(_))
    )
}

/// Strict load at the real pairs path: callers that read-then-save outside
/// [`with_cloud_pairs_mut`] (CLI commands, one-shot tools) use this so an
/// unreadable file is an error instead of an empty config that a later save
/// would write over the user's data.
pub fn load_cloud_pairs_config_strict() -> Result<CloudPairsConfig, String> {
    load_cloud_pairs_config_strict_at(&get_pairs_path())
}

/// Load → mutate → save under one write lock (see `cloud_config::with_cloud_config_mut`),
/// at an explicit path. Every writer of the pairs comes through here, so this is
/// where a pair turned on again becomes a new setup.
pub fn with_cloud_pairs_mut_at<F, T>(path: &Path, f: F) -> Result<T, String>
where
    F: FnOnce(&mut CloudPairsConfig) -> Result<T, String>,
{
    mutate_pairs_at(path, true, f).map(|(out, _)| out)
}

/// [`with_cloud_pairs_mut_at`], with the list as it was saved.
fn mutate_pairs_at<F, T>(path: &Path, forget: bool, f: F) -> Result<(T, CloudPairsConfig), String>
where
    F: FnOnce(&mut CloudPairsConfig) -> Result<T, String>,
{
    let _lock = crate::cloud_config::SettingsFileLock::acquire_with(&PAIRS_WRITE_LOCK, path)?;
    let mut config = load_cloud_pairs_config_strict_at(path)?;
    let before = serde_json::to_value(&config).ok();
    let setups = |list: &CloudPairsConfig| -> Vec<_> {
        list.pairs
            .iter()
            .map(CloudPathPair::to_cloud_config)
            .collect()
    };
    let stored = setups(&config);
    let off: Vec<_> = config
        .pairs
        .iter()
        .filter(|pair| !pair.enabled)
        .map(|pair| (pair.id.clone(), pair.setup_id.clone()))
        .collect();
    let out = f(&mut config)?;
    renew_pairs_turned_on(&mut config, &off);
    // A mutation that changed nothing writes nothing: the file keeps its
    // bytes, and a save that would fail cannot fail a no-op.
    if before.is_none() || serde_json::to_value(&config).ok() != before {
        let saved = setups(&config);
        // Before the new list holds: if it is not saved, the user is asked again.
        crate::cloud_versions_cleanup::forget_changed(&stored, &saved)?;
        save_cloud_pairs_config_unlocked_at(&config, path)?;
        if forget {
            crate::cloud_open_items::forget_ended(&stored, &saved);
        }
    }
    Ok((out, config))
}

/// A pair in `off`, the pairs stored as turned off with the setup they had, that
/// is on now starts a new setup ([`CloudPathPair::setup_id`]): its index is from
/// before it was turned off, and a file deleted on one side since is not a
/// deletion it was asked to carry over.
fn renew_pairs_turned_on(config: &mut CloudPairsConfig, off: &[(String, Option<String>)]) {
    for pair in config.pairs.iter_mut().filter(|pair| pair.enabled) {
        // One the change already made a new setup needs no second one.
        if off
            .iter()
            .any(|(id, setup)| *id == pair.id && *setup == pair.setup_id)
        {
            pair.setup_id = Some(crate::cloud_config::new_setup_id());
        }
    }
}

pub fn with_cloud_pairs_mut<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce(&mut CloudPairsConfig) -> Result<T, String>,
{
    with_cloud_pairs_mut_at(&get_pairs_path(), f)
}

/// [`with_cloud_pairs_mut`] for an editor: returns the list as it was saved,
/// which it goes on from. The setup of a pair turned on is written after `f`,
/// so a list `f` returned would carry the one before.
pub(crate) fn edit_cloud_pairs<F>(f: F) -> Result<CloudPairsConfig, String>
where
    F: FnOnce(&mut CloudPairsConfig) -> Result<(), String>,
{
    mutate_pairs_at(&get_pairs_path(), true, f).map(|((), saved)| saved)
}

/// Whether the main configuration is still on, in the setup `running` was read
/// from. One that cannot be read does not say so.
pub fn main_setup_is_on(running: &CloudConfig) -> bool {
    crate::cloud_config::load_cloud_config_strict().is_ok_and(|now| {
        now.enabled && now.setup_id == running.setup_id && now.local_folder == running.local_folder
    })
}

/// [`main_setup_is_on`] for a configuration the sync worker runs: the folder
/// pair it is, when there are pairs. Turning one off stops no worker, so a
/// cycle that runs asks here.
pub(crate) fn pair_setup_is_on(running: &CloudConfig) -> bool {
    match load_cloud_pairs_config_strict() {
        Ok(list) if list.pairs.is_empty() => main_setup_is_on(running),
        Ok(list) => list
            .pairs
            .iter()
            .any(|now| now.enabled && is_setup_of(now, running)),
        Err(_) => false,
    }
}

/// Whether `running` was read from `pair` as it is set up now. The id tells
/// apart two pairs of one local folder from before pairs had a setup. The remote
/// folder says nothing: a cycle writes there the place of a `~` it opened.
fn is_setup_of(pair: &CloudPathPair, running: &CloudConfig) -> bool {
    running.pair_id.as_ref().is_none_or(|id| *id == pair.id)
        && pair.setup_id == running.setup_id
        && pair.local_path == running.local_folder
}

/// Date the last sync of the pair `running` was read from, while it is still
/// set up as it was. The main configuration is no pair: nothing is written.
pub(crate) fn record_last_sync(running: &CloudConfig, at: DateTime<Utc>) -> Result<(), String> {
    if running.pair_id.is_none() {
        return Ok(());
    }
    with_cloud_pairs_mut(|list| {
        for pair in &mut list.pairs {
            if is_setup_of(pair, running) {
                pair.last_sync = Some(at);
            }
        }
        Ok(())
    })
}

/// The pair `id` as it is on file now, for a run that takes several one after
/// the other: `None` when it is gone, or off and not `asked_for` by its id.
pub fn pair_to_sync(id: &str, asked_for: bool) -> Result<Option<CloudPathPair>, String> {
    Ok(load_cloud_pairs_config_strict()?
        .pairs
        .into_iter()
        .find(|pair| pair.id == id && (pair.enabled || asked_for)))
}

/// Whether `started`, a pair a command synced by its id, may still go on: it is
/// on file in the setup it was started in, and on if it was on then. One that
/// was off runs because it was asked for, and nobody can turn it off.
pub fn started_pair_goes_on(started: &CloudPathPair) -> bool {
    let running = started.to_cloud_config();
    load_cloud_pairs_config_strict().is_ok_and(|list| {
        list.pairs
            .iter()
            .any(|now| is_setup_of(now, &running) && (now.enabled || !started.enabled))
    })
}

/// The pauses of AeroCloud when a command started: the one it was in
/// ([`CloudConfig::pause`]), and the last one, whose id a Resume leaves.
#[derive(Debug, Clone, Default)]
pub struct PauseAtStart {
    current: Option<String>,
    last_id: Option<String>,
}

impl PauseAtStart {
    fn of(config: &CloudConfig) -> Self {
        PauseAtStart {
            current: config.pause(),
            last_id: config.pause_id.clone(),
        }
    }
}

/// [`PauseAtStart`] for a command to read when it starts. A configuration that
/// cannot be read has none.
pub fn current_pause() -> PauseAtStart {
    crate::cloud_config::load_cloud_config_strict()
        .map(|now| PauseAtStart::of(&now))
        .unwrap_or_default()
}

/// Whether AeroCloud was paused after a command started, also when a Resume
/// has already ended that pause. One started during a pause was asked for all
/// the same, and goes on under that one and after its Resume: only another
/// pause stops it.
fn paused_since(at_start: &PauseAtStart) -> bool {
    crate::cloud_config::load_cloud_config_strict().is_ok_and(|now| {
        now.pause()
            .is_some_and(|pause| at_start.current.as_ref() != Some(&pause))
            || (now.pause_id.is_some() && now.pause_id != at_start.last_id)
    })
}

/// The stop of a command that syncs AeroCloud: the app can pause it, turn it
/// off, or set it up on other folders, meanwhile ([`main_setup_is_on`]).
pub fn stop_with_main_setup(running: CloudConfig) -> crate::cloud_service::StopSignal {
    let pause = PauseAtStart::of(&running);
    std::sync::Arc::new(move || !main_setup_is_on(&running) || paused_since(&pause))
}

/// The stop of a command that syncs the pair `started`
/// ([`started_pair_goes_on`]). `pause` is [`current_pause`] when the command
/// started, which can be many pairs before this one.
pub fn stop_with_pair(
    started: CloudPathPair,
    pause: PauseAtStart,
) -> crate::cloud_service::StopSignal {
    std::sync::Arc::new(move || !started_pair_goes_on(&started) || paused_since(&pause))
}

/// Make every pair a new setup ([`CloudPathPair::setup_id`]), at an explicit
/// path. The list outlives the setup of the single config, and the sync runs on
/// it when it is not empty: with the setup it had, a pair would delete on the
/// word of an index from before AeroCloud was turned off. Never called inside
/// the mutation of the config, whose lock admits no second one. Returns what
/// [`restore_setups_at`] needs when the config then cannot be saved.
pub(crate) fn start_new_setups_at(path: &Path) -> Result<RenewedSetups, String> {
    mutate_pairs_at(path, false, |stored| {
        Ok(stored
            .pairs
            .iter_mut()
            .map(|pair| {
                let before = pair.to_cloud_config();
                let new = crate::cloud_config::new_setup_id();
                pair.setup_id = Some(new.clone());
                (before, new)
            })
            .collect())
    })
    .map(|(renewed, _)| renewed)
}

/// Keep the old setup and its open items until the global write commits.
pub(crate) type RenewedSetups = Vec<(CloudConfig, String)>;

pub(crate) fn commit_setups(renewed: &RenewedSetups) {
    for (before, _) in renewed {
        crate::cloud_open_items::forget_ended(std::slice::from_ref(before), &[]);
    }
}

/// Give the pairs back the setup they had: the config whose setup they were
/// renewed for was not saved, so theirs goes on. Only where the new one is
/// still in place: a pair renewed again since is somebody else's. When this
/// fails too the pairs stay new setups, which costs them one more takeover and
/// no file, so it is logged and the caller reports its own error.
pub(crate) fn restore_setups_at(path: &Path, renewed: &RenewedSetups) {
    if renewed.is_empty() {
        return;
    }
    let restored = with_cloud_pairs_mut_at(path, |stored| {
        for pair in &mut stored.pairs {
            let had = renewed
                .iter()
                .find(|(_, new)| pair.setup_id.as_ref() == Some(new));
            if let Some((before, _)) = had {
                pair.setup_id = before.setup_id.clone();
            }
        }
        Ok(())
    });
    if let Err(e) = restored {
        tracing::warn!("AeroCloud pairs stay new setups after a save that failed: {e}");
    }
}

/// [`start_new_setups_at`] on the real pairs file.
pub(crate) fn start_new_setups() -> Result<RenewedSetups, String> {
    start_new_setups_at(&get_pairs_path())
}

/// [`restore_setups_at`] on the real pairs file.
pub(crate) fn restore_setups(renewed: &RenewedSetups) {
    restore_setups_at(&get_pairs_path(), renewed)
}

/// The list a whole-list save writes over `stored`, the file as it is now,
/// from `draft`, the list edited after it was read as `read_as`. What a pair
/// gained in the file since that read and the edit did not change stays as
/// stored, field by field: the remote folder a sync placed under the login
/// folder (`docs` saved as `/home/u/docs`), the time of the last sync, a
/// toggle made from the CLI. A field the edit changed is the edit's, the
/// remote folder included: a folder the user wrote replaces the placed one.
/// The folder a sync placed and the time of its last sync belong to the
/// target they were written for: an edit that moves a pair to another target
/// (profile, local folder, protocol or connection parameters) inherits
/// neither, so its folder is placed again on the new connection and it has
/// not synced there yet.
/// Pairs added or removed by the edit are added or removed. When the list
/// itself moved since the read (a pair added or removed elsewhere, or a
/// pair's profile, local folder, protocol or connection parameters changed),
/// the draft belongs to a list that was replaced, and the save is refused.
pub fn pairs_save(
    stored: &CloudPairsConfig,
    read_as: &CloudPairsConfig,
    mut draft: CloudPairsConfig,
) -> Result<CloudPairsConfig, String> {
    let target = |pair: &CloudPathPair| {
        (
            pair.id.clone(),
            pair.server_profile.clone(),
            pair.local_path.clone(),
            pair.protocol_type.clone(),
            pair.connection_params.to_string(),
        )
    };
    let setup = |config: &CloudPairsConfig| {
        let mut pairs: Vec<_> = config.pairs.iter().map(target).collect();
        pairs.sort();
        pairs
    };
    if setup(stored) != setup(read_as) {
        return Err(LIST_CHANGED.to_string());
    }
    for pair in &mut draft.pairs {
        let (Some(read), Some(now)) = (
            read_as.pairs.iter().find(|read| read.id == pair.id),
            stored.pairs.iter().find(|now| now.id == pair.id),
        ) else {
            continue;
        };
        let moved = target(read) != target(pair)
            || crate::cloud_account::differ(
                read.server_profile_id.as_deref(),
                pair.server_profile_id.as_deref(),
            );
        if moved {
            pair.last_sync = None;
        }
        // The account and the id recorded since the read stay with the
        // profile they are of; an edit that chose another, or that turned on a
        // pair whose account was not known, brings its own: for the server and
        // the folder it was read with.
        if read.server_profile == pair.server_profile {
            let chosen = pair.server_profile_id.is_some()
                && pair.server_profile_id != read.server_profile_id;
            if pair.account == read.account && !chosen {
                pair.server_profile_id = now.server_profile_id.clone();
                pair.account = now.account.clone();
            } else if now.account != read.account
                || now.server_profile_id != read.server_profile_id
                || (!moved && now.remote_path != read.remote_path)
            {
                return Err(LIST_CHANGED.to_string());
            }
        }
        let (Ok(read), Ok(now), Ok(mut edited)) = (
            serde_json::to_value(read),
            serde_json::to_value(now),
            serde_json::to_value(&*pair),
        ) else {
            return Err("The AeroCloud folder pairs could not be compared".to_string());
        };
        if let Some(fields) = edited.as_object_mut() {
            for (name, value) in fields.iter_mut() {
                if moved && TARGET_BOUND.contains(&name.as_str()) {
                    continue;
                }
                if read.get(name) == Some(value) {
                    if let Some(kept) = now.get(name) {
                        *value = kept.clone();
                    }
                }
            }
        }
        *pair = serde_json::from_value(edited).map_err(|e| e.to_string())?;
    }
    for pair in &mut draft.pairs {
        pair.setup_id = match stored.pairs.iter().find(|now| now.id == pair.id) {
            Some(now) => crate::cloud_config::setup_id_after_edit(
                &now.to_cloud_config(),
                &pair.to_cloud_config(),
            ),
            None => Some(crate::cloud_config::new_setup_id()),
        };
    }
    Ok(draft)
}

const LIST_CHANGED: &str = "The AeroCloud folder pairs changed since this list was opened: \
     open it again to edit them as they are now";

/// The fields of a pair a sync writes for its target: [`pairs_save`] never
/// carries them over to another target.
const TARGET_BOUND: [&str; 2] = ["remote_path", "last_sync"];

/// Save pairs config (atomic + lock protected). For tests only, as
/// [`crate::cloud_config`]'s whole-file save: every other write merges
/// ([`with_cloud_pairs_mut`]).
// Only the Linux save tests in `lib.rs` call it.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn save_cloud_pairs_config(config: &CloudPairsConfig) -> Result<(), String> {
    let _lock =
        crate::cloud_config::SettingsFileLock::acquire_with(&PAIRS_WRITE_LOCK, &get_pairs_path())?;
    save_cloud_pairs_config_unlocked(config)
}

// Only the Linux save tests in `lib.rs` call it.
#[cfg(all(test, target_os = "linux"))]
fn save_cloud_pairs_config_unlocked(config: &CloudPairsConfig) -> Result<(), String> {
    save_cloud_pairs_config_unlocked_at(config, &get_pairs_path())
}

fn save_cloud_pairs_config_unlocked_at(
    config: &CloudPairsConfig,
    path: &Path,
) -> Result<(), String> {
    // A full-file save built on a default config must never destroy a file
    // that exists but cannot be read or parsed (same rule as the strict
    // loaders: NotFound is the only "absent" that may be overwritten).
    match fs::read_to_string(path) {
        Ok(content) => {
            if serde_json::from_str::<CloudPairsConfig>(&content).is_err() {
                return Err(format!(
                    "Refusing to overwrite unreadable cloud pairs '{}'",
                    path.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Cannot read existing cloud pairs '{}': {}",
                path.display(),
                e
            ));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create pairs dir: {}", e))?;
    }

    let content = serde_json::to_string_pretty(config)
        .map_err(|e| format!("Failed to serialize pairs: {}", e))?;

    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content).map_err(|e| format!("Failed to write temp pairs: {}", e))?;
    fs::rename(&tmp, path).map_err(|e| format!("Failed to rename temp pairs: {}", e))?;

    tracing::info!("Cloud pairs saved to {:?}", path);
    Ok(())
}

/// Return true if a (local,remote) pair already exists in the list.
/// Used as guard on add to avoid index collision (same pair twice shares baseline).
pub fn pair_exists(local: &std::path::Path, remote: &str, pairs: &[CloudPathPair]) -> bool {
    pairs
        .iter()
        .any(|p| p.local_path == local && p.remote_path == remote)
}

/// Create a new pair entry (no persist). id is caller-provided or simple.
pub fn new_cloud_path_pair(
    id: String,
    name: String,
    local: PathBuf,
    remote: String,
    profile: String,
) -> CloudPathPair {
    CloudPathPair {
        id,
        name,
        local_path: local,
        remote_path: remote,
        enabled: true,
        server_profile: profile,
        server_profile_id: None,
        account: None,
        protocol_type: default_protocol_type(),
        connection_params: serde_json::Value::Null,
        sync_direction: CompareDirection::Bidirectional,
        preserve_remote_deletes: default_preserve_remote_deletes(),
        update_only: false,
        compress_enabled: false,
        compress_level: default_compress_level(),
        conflict_strategy: ConflictStrategy::default(),
        versioning_strategy: VersioningStrategy::default(),
        excluded_folders: Vec::new(),
        exclude_patterns: Vec::new(),
        last_sync: None,
        setup_id: Some(crate::cloud_config::new_setup_id()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that reads the pause between two steps can miss it whole: a
    /// pause that a Resume ended meanwhile stops it too. The pause it started
    /// under, or one that ended before it started, does not.
    #[test]
    fn a_pause_that_ended_meanwhile_stops_a_command() {
        crate::cloud_service::baseline_tests::with_isolated_index(async {
            let set = |edit: fn(&mut CloudConfig)| {
                crate::cloud_config::with_cloud_config_mut(|stored| {
                    edit(stored);
                    Ok(stored.clone())
                })
                .unwrap()
            };
            let pause: fn(&mut CloudConfig) = CloudConfig::start_pause;
            let resume: fn(&mut CloudConfig) = |stored| stored.paused = false;
            let main = set(|stored| {
                stored.enabled = true;
                stored.setup_id = Some("one".to_string());
            });
            let pair = CloudPathPair::from_legacy(&main);
            with_cloud_pairs_mut(|stored| {
                stored.pairs = vec![pair.clone()];
                Ok(())
            })
            .unwrap();
            let started = |main: CloudConfig| {
                [
                    stop_with_main_setup(main),
                    stop_with_pair(pair.clone(), current_pause()),
                ]
            };
            let stops =
                |signals: &[crate::cloud_service::StopSignal; 2]| [signals[0](), signals[1]()];

            let never_paused = started(main);
            assert_eq!(stops(&never_paused), [false; 2]);
            set(pause);
            let during = started(crate::cloud_config::load_cloud_config());
            assert_eq!(stops(&during), [false; 2], "it was asked for all the same");
            let after = started(set(resume));
            assert_eq!(stops(&never_paused), [true; 2], "a pause already ended");
            assert_eq!(stops(&during), [false; 2], "its own pause ended");
            assert_eq!(stops(&after), [false; 2], "paused before it started");

            set(pause);
            set(resume);
            assert_eq!(stops(&during), [true; 2], "another pause already ended");
            assert_eq!(stops(&after), [true; 2]);
        });
    }

    /// A `cloud_pairs.json` that exists but does not parse is an error on
    /// the write path: the mutator reports it and the file bytes stay
    /// untouched, never overwritten by an empty config.
    #[test]
    fn an_unparseable_pairs_file_is_never_overwritten() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        let bytes = b"{ not json".as_slice();
        std::fs::write(&path, bytes).unwrap();
        let err = with_cloud_pairs_mut_at(&path, |_| Ok(())).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// Pairs renewed for a config that was then not saved get back the setup
    /// they had, none included. One renewed again since keeps the newer one,
    /// and a list that cannot be read is left as it is.
    #[test]
    fn restored_pairs_get_back_the_setup_they_had() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        let pair = |id: &str, setup: Option<&str>| CloudPathPair {
            id: id.to_string(),
            setup_id: setup.map(str::to_string),
            ..CloudPathPair::from_legacy(&CloudConfig::default())
        };
        let pairs = vec![
            pair("a", Some("one")),
            pair("b", None),
            pair("c", Some("one")),
        ];
        with_cloud_pairs_mut_at(&path, |stored| {
            stored.pairs = pairs;
            Ok(())
        })
        .unwrap();
        let setups = || -> Vec<Option<String>> {
            let stored = load_cloud_pairs_config_strict_at(&path).unwrap();
            stored.pairs.into_iter().map(|pair| pair.setup_id).collect()
        };
        let renewed = start_new_setups_at(&path).unwrap();
        with_cloud_pairs_mut_at(&path, |stored| {
            stored.pairs[2].setup_id = Some("newer".to_string());
            Ok(())
        })
        .unwrap();
        assert!(setups()[1].is_some(), "the premise: renewed");
        restore_setups_at(&path, &renewed);
        let expected = [Some("one"), None, Some("newer")];
        assert_eq!(setups(), expected.map(|id| id.map(str::to_string)));

        std::fs::write(&path, b"{").unwrap();
        restore_setups_at(&path, &renewed);
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
    }

    /// The date of a sync goes to its pair alone, an editor opened before it
    /// saves over the rest, and a pair set up again since keeps its own.
    #[test]
    fn the_date_of_a_sync_goes_to_its_pair_alone() {
        crate::cloud_service::baseline_tests::with_isolated_index(async {
            let pair = |id: &str| CloudPathPair {
                id: id.to_string(),
                local_path: format!("/{id}").into(),
                setup_id: Some("one".to_string()),
                ..CloudPathPair::from_legacy(&CloudConfig::default())
            };
            let load = || load_cloud_pairs_config_strict().unwrap();
            let dates = || load().pairs.iter().map(|p| p.last_sync).collect::<Vec<_>>();
            with_cloud_pairs_mut(|list| {
                list.pairs = vec![pair("a"), pair("b")];
                Ok(())
            })
            .unwrap();
            let (read_as, running) = (load(), pair("a").to_cloud_config());
            let at = Utc::now();
            record_last_sync(&running, at).unwrap();
            assert_eq!(dates(), [Some(at), None]);

            let mut draft = read_as.clone();
            draft.pairs[0].name = "renamed".to_string();
            with_cloud_pairs_mut(|list| {
                *list = pairs_save(list, &read_as, draft)?;
                list.pairs[0].setup_id = Some("two".to_string());
                Ok(())
            })
            .unwrap();
            assert_eq!(load().pairs[0].name, "renamed");
            assert_eq!(dates(), [Some(at), None], "the editor kept it");
            record_last_sync(&running, at + chrono::Duration::hours(1)).unwrap();
            assert_eq!(dates(), [Some(at), None], "another setup");
        });
    }

    /// A pair turned off and on again is a new setup, whoever writes it: the
    /// CLI, which sets the field, or the editor, which saves a whole list, also
    /// one opened before the pair was turned off elsewhere. Turning it off, or
    /// leaving it as it is, is not.
    #[test]
    fn a_pair_turned_on_again_is_a_new_setup() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        let pair = |id: &str| CloudPathPair {
            id: id.to_string(),
            setup_id: Some("one".to_string()),
            ..CloudPathPair::from_legacy(&CloudConfig::default())
        };
        let load = || load_cloud_pairs_config_strict_at(&path).unwrap();
        let setup = |at: usize| load().pairs[at].setup_id.clone().unwrap();
        let turn = |enabled: bool| {
            with_cloud_pairs_mut_at(&path, |stored| {
                stored.pairs[0].enabled = enabled;
                Ok(())
            })
            .unwrap();
        };
        with_cloud_pairs_mut_at(&path, |stored| {
            stored.pairs = vec![pair("a"), pair("b")];
            stored.pairs[0].enabled = true;
            stored.pairs[1].enabled = true;
            Ok(())
        })
        .unwrap();

        turn(true);
        assert_eq!(setup(0), "one", "on, and still on");
        turn(false);
        turn(false);
        assert_eq!(setup(0), "one", "turned off, and still off");
        turn(true);
        let by_the_cli = setup(0);
        assert_ne!(by_the_cli, "one");

        // The editor reads the list with the pair off, then saves it on.
        turn(false);
        let read_as = load();
        let mut draft = read_as.clone();
        draft.pairs[0].enabled = true;
        with_cloud_pairs_mut_at(&path, |stored| {
            *stored = pairs_save(stored, &read_as, draft)?;
            Ok(())
        })
        .unwrap();
        assert!(load().pairs[0].enabled);
        assert_ne!(setup(0), by_the_cli);
        assert_eq!(setup(1), "one", "the pair nobody turned off");
    }

    /// A mutation that changes nothing writes nothing: the file keeps its
    /// exact bytes (a save would rewrite them in its own layout). A change
    /// is still saved.
    #[test]
    fn a_mutation_that_changes_nothing_leaves_the_pairs_file_alone() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        let bytes = br#"{"pairs":[],"parallel_pairs":false}"#.as_slice();
        std::fs::write(&path, bytes).unwrap();
        with_cloud_pairs_mut_at(&path, |_| Ok(())).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        with_cloud_pairs_mut_at(&path, |config| {
            config.parallel_pairs = true;
            Ok(())
        })
        .unwrap();
        assert!(
            load_cloud_pairs_config_strict_at(&path)
                .unwrap()
                .parallel_pairs
        );
    }

    /// A parse error names the kind and position, never the value: a
    /// credential in a mistyped field must not reach the log or the webview.
    #[test]
    fn a_parse_error_does_not_quote_the_pairs_values() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        std::fs::write(
            &path,
            r#"{"pairs": [], "parallel_pairs": "SENTINEL-SECRET"}"#,
        )
        .unwrap();
        let err = load_cloud_pairs_config_strict_at(&path).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert!(!err.contains("SENTINEL-SECRET"), "{err}");
    }

    /// A full-file save must refuse to overwrite pairs that exist but do
    /// not parse.
    #[test]
    fn a_save_refuses_to_overwrite_unparseable_pairs() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        let bytes = b"{ not json".as_slice();
        std::fs::write(&path, bytes).unwrap();
        let err =
            save_cloud_pairs_config_unlocked_at(&CloudPairsConfig::default(), &path).unwrap_err();
        assert!(err.contains("Refusing to overwrite"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// Same guard on a metadata error: an unreadable FILE (permissions
    /// removed from the file itself, directory still writable) makes the
    /// save fail instead of overwriting it through tmp+rename.
    #[cfg(unix)]
    #[test]
    fn a_save_refuses_when_the_pairs_file_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the write, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the write, skipping");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        // A file that parses: only the read can make the save refuse it.
        let bytes = serde_json::to_vec(&CloudPairsConfig {
            parallel_pairs: true,
            ..Default::default()
        })
        .unwrap();
        let bytes = bytes.as_slice();
        assert!(serde_json::from_slice::<CloudPairsConfig>(bytes).is_ok());
        std::fs::write(&path, bytes).unwrap();
        struct PermGuard(std::path::PathBuf);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            }
        }
        let _guard = PermGuard(path.clone());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err =
            save_cloud_pairs_config_unlocked_at(&CloudPairsConfig::default(), &path).unwrap_err();
        assert!(
            err.contains("Cannot read"),
            "not refused for the read: {err}"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// An absent `cloud_pairs.json` still takes the default-plus-save path.
    #[test]
    fn an_absent_pairs_file_still_saves() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("cloud_pairs.json");
        with_cloud_pairs_mut_at(&path, |config| {
            config.parallel_pairs = true;
            Ok(())
        })
        .unwrap();
        let saved: CloudPairsConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.parallel_pairs);
    }

    /// A metadata error on the pairs file (unreadable parent directory) is
    /// an error, not a missing file: the closure never runs.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_pairs_dir_is_an_error_not_a_default() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the read, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the read, skipping");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("cfg");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("cloud_pairs.json");
        // A file that parses: only the read can make the save refuse it.
        let bytes = serde_json::to_vec(&CloudPairsConfig {
            parallel_pairs: true,
            ..Default::default()
        })
        .unwrap();
        let bytes = bytes.as_slice();
        assert!(serde_json::from_slice::<CloudPairsConfig>(bytes).is_ok());
        std::fs::write(&path, bytes).unwrap();
        struct PermGuard(std::path::PathBuf);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _guard = PermGuard(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut ran = false;
        let err = with_cloud_pairs_mut_at(&path, |_| {
            ran = true;
            Ok(())
        })
        .unwrap_err();
        assert!(
            !ran,
            "closure must not run on an unreadable pairs file: {err}"
        );
        // The lock beside the file is the first to meet the closed folder:
        // the refusal says so, with the system's cause.
        assert!(
            err.contains("Permission denied"),
            "not refused for the folder: {err}"
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn test_pair_exists_guard() {
        let p1 = CloudPathPair {
            id: "1".into(),
            name: "a".into(),
            local_path: "/tmp/l1".into(),
            remote_path: "/r1".into(),
            enabled: true,
            server_profile: "p".into(),
            server_profile_id: None,
            account: None,
            protocol_type: "ftp".into(),
            connection_params: serde_json::Value::Null,
            sync_direction: CompareDirection::Bidirectional,
            preserve_remote_deletes: true,
            update_only: false,
            compress_enabled: false,
            compress_level: default_compress_level(),
            conflict_strategy: ConflictStrategy::default(),
            versioning_strategy: VersioningStrategy::default(),
            excluded_folders: vec![],
            exclude_patterns: vec![],
            last_sync: None,
            setup_id: None,
        };
        let mut cfg = CloudPairsConfig {
            pairs: vec![p1.clone()],
            parallel_pairs: false,
        };
        assert!(pair_exists(&p1.local_path, &p1.remote_path, &cfg.pairs));
        cfg.pairs.clear();
        assert!(!pair_exists(&p1.local_path, &p1.remote_path, &cfg.pairs));
    }

    #[test]
    fn test_from_legacy_and_to_cloud_config_roundtrip() {
        let leg = CloudConfig {
            enabled: true,
            local_folder: "/tmp/leg".into(),
            remote_folder: "/rleg".into(),
            server_profile: "legprof".into(),
            protocol_type: "sftp".into(),
            sync_direction: CompareDirection::LocalToRemote,
            preserve_remote_deletes: false,
            update_only: true,
            compress_enabled: true,
            compress_level: 9,
            exclude_patterns: vec!["*.tmp".into()],
            ..CloudConfig::default()
        };
        let pair = CloudPathPair::from_legacy(&leg);
        assert_eq!(pair.server_profile, "legprof");
        assert_eq!(pair.protocol_type, "sftp");
        assert_eq!(pair.sync_direction, CompareDirection::LocalToRemote);
        assert!(!pair.preserve_remote_deletes);
        assert!(pair.update_only);
        assert!(pair.to_cloud_config().update_only);
        assert!(pair.compress_enabled);
        assert_eq!(pair.compress_level, 9);
        assert_eq!(pair.exclude_patterns, vec!["*.tmp".to_string()]);

        let back = pair.to_cloud_config();
        assert!(back.enabled);
        assert_eq!(back.server_profile, "legprof");
        assert_eq!(back.protocol_type, "sftp");
        assert!(back.compress_enabled);
        assert_eq!(back.compress_level, 9);
        // exclude fallback exercised
        assert!(!back.exclude_patterns.is_empty());
    }

    #[test]
    fn test_new_cloud_path_pair_defaults() {
        let p = new_cloud_path_pair(
            "id1".into(),
            "n".into(),
            "/l".into(),
            "/r".into(),
            "prof".into(),
        );
        assert_eq!(p.protocol_type, "ftp");
        assert!(p.enabled);
        assert_eq!(p.sync_direction, CompareDirection::Bidirectional);
        assert!(!p.compress_enabled);
        assert_eq!(p.compress_level, 3);
    }

    #[test]
    fn test_to_cloud_config_exclude_fallback() {
        let mut p =
            new_cloud_path_pair("x".into(), "x".into(), "/l".into(), "/r".into(), "p".into());
        p.exclude_patterns.clear();
        let c = p.to_cloud_config();
        // should have fallen back to CloudConfig default excludes (non empty)
        assert!(!c.exclude_patterns.is_empty());
    }

    #[test]
    fn test_to_cloud_config_carries_compress_overlay_fields() {
        let mut p =
            new_cloud_path_pair("x".into(), "x".into(), "/l".into(), "/r".into(), "p".into());
        p.compress_enabled = true;
        p.compress_level = 11;

        let c = p.to_cloud_config();
        assert!(c.compress_enabled);
        assert_eq!(c.compress_level, 11);
    }

    /// A pair keeps its setup while it syncs the same folders with the same
    /// profile. Added, or moved away and back, it is a new one each time: the
    /// index of the first time never decides a deletion again.
    #[test]
    fn a_pair_added_or_moved_is_a_new_setup_and_an_edited_one_is_not() {
        let list = |pairs: Vec<CloudPathPair>| CloudPairsConfig {
            pairs,
            ..Default::default()
        };
        let new = |id: &str| {
            new_cloud_path_pair(id.into(), "n".into(), "/l".into(), "/r".into(), "p".into())
        };
        let first = new("a");
        assert!(first.setup_id.is_some());
        assert_ne!(first.setup_id, new("a").setup_id);
        assert_eq!(first.to_cloud_config().setup_id, first.setup_id);

        let stored = list(vec![first.clone()]);
        let save = |stored: &CloudPairsConfig, edit: &dyn Fn(&mut CloudPairsConfig)| {
            let mut draft = stored.clone();
            edit(&mut draft);
            pairs_save(stored, stored, draft).unwrap()
        };
        let edited = save(&stored, &|list| {
            list.pairs[0].enabled = false;
            list.pairs[0].setup_id = None;
        });
        assert_eq!(edited.pairs[0].setup_id, first.setup_id);

        let away = save(&stored, &|list| list.pairs[0].remote_path = "/other".into());
        assert_ne!(away.pairs[0].setup_id, first.setup_id);
        let back = save(&away, &|list| list.pairs[0].remote_path = "/r".into());
        assert_ne!(back.pairs[0].setup_id, first.setup_id);
        assert_ne!(back.pairs[0].setup_id, away.pairs[0].setup_id);

        let added = save(&stored, &|list| {
            list.pairs[0].id = "b".into();
        });
        assert!(added.pairs[0].setup_id.is_some());
        assert_ne!(added.pairs[0].setup_id, first.setup_id);
    }

    /// A sync placed pair `a`'s `docs` as `/home/a/docs` on profile `nas`
    /// after the editor read it. A draft that moves `a` to another target
    /// without touching its folder keeps `docs`, to be placed again on the
    /// new connection, and has not synced there; a draft on the same target
    /// keeps the placed folder and the last sync.
    #[test]
    fn a_pair_moved_to_another_target_inherits_nothing_its_old_target_wrote() {
        let synced = Utc::now();
        // The read already carries a sync of the old target, so a draft that
        // moves keeps it unless the save clears it.
        let read = CloudPathPair {
            id: "a".to_string(),
            remote_path: "docs".to_string(),
            local_path: "/sync/a".into(),
            last_sync: Some(synced - chrono::Duration::hours(1)),
            ..CloudPathPair::from_legacy(&crate::cloud_config::CloudConfig {
                server_profile: "nas".to_string(),
                protocol_type: "sftp".to_string(),
                ..Default::default()
            })
        };
        let list = |pair: CloudPathPair| CloudPairsConfig {
            pairs: vec![pair],
            ..Default::default()
        };
        let read_as = list(read.clone());
        let stored = list(CloudPathPair {
            remote_path: "/home/a/docs".to_string(),
            last_sync: Some(synced),
            ..read.clone()
        });
        let moves: [fn(&mut CloudPathPair); 4] = [
            |pair| pair.server_profile = "other".to_string(),
            |pair| pair.local_path = "/sync/elsewhere".into(),
            |pair| pair.protocol_type = "ftp".to_string(),
            |pair| pair.connection_params = serde_json::json!({ "port": 2222 }),
        ];
        for (at, moved) in moves.iter().enumerate() {
            let mut draft = read.clone();
            moved(&mut draft);
            let saved = pairs_save(&stored, &read_as, list(draft)).unwrap();
            assert_eq!(saved.pairs[0].remote_path, "docs", "move {at}");
            assert_eq!(saved.pairs[0].last_sync, None, "move {at}");
        }
        let mut same = read.clone();
        same.update_only = !same.update_only;
        let saved = pairs_save(&stored, &read_as, list(same.clone())).unwrap();
        assert_eq!(saved.pairs[0].remote_path, "/home/a/docs");
        assert_eq!(saved.pairs[0].last_sync, Some(synced));
        assert_eq!(saved.pairs[0].update_only, same.update_only);
    }
}
