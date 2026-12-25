//! Pure policy for the MSIX-packaged AeroCloud native Cloud Files sync root
//! (lane 1D). Cross-platform and free of `windows`-crate types so the unit
//! tests run on every CI runner; the Windows-only call sites cast these plain
//! values to the WinRT `StorageProvider` and Cloud Filter API types.
//!
//! Unlike the unpackaged badge-only roots of `cloud_filter_policy.rs`, the
//! Store package declares a real sync root through the manifest
//! (`desktop3:CloudFiles`) and registers it with the WinRT
//! `StorageProvider` API. Everything here is a pure decision: the sync root
//! identity format, ownership classification, provider status mapping,
//! startup recovery, placeholder conversion dispositions, the root
//! `desktop.ini` icon marker and the packaged exclude patterns.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// First segment of every sync root id this package registers:
/// `AeroFTP!<user-sid>!<profile-hash>`.
pub const PACKAGED_SYNC_ROOT_ID_PREFIX: &str = "AeroFTP";
/// Display name of the packaged sync root in Explorer.
pub const PACKAGED_DISPLAY_NAME: &str = "AeroCloud";
/// Provider version written into the WinRT registration.
pub const PACKAGED_PROVIDER_VERSION: &str = "2.0";
/// Identity blob stored in the registration context and read back to
/// recognize our own roots. Distinct from the unpackaged legacy blob so the
/// two registrations never classify each other.
pub const PACKAGED_SYNC_ROOT_CONTEXT: &[u8] = b"aeroftp-msix-aerocloud-v1\0";
/// Marker line written into the root `desktop.ini` so the folder icon file
/// is recognizable as ours and is never confused with a user file.
pub const PACKAGED_DESKTOP_INI_MARKER: &str = "; AeroFTP-AeroCloud-Root-Icon";
/// Exclude pattern that keeps the root `desktop.ini` out of the sync tree.
pub const PACKAGED_ROOT_DESKTOP_INI_EXCLUDE: &str = "/desktop.ini";

// WinRT enum numeric values (windows = "0.58", Windows.Storage.Provider).
/// `StorageProviderHydrationPolicy::AlwaysFull`: every placeholder is fully
/// hydrated, the packaged root never dehydrates file contents.
pub const HYDRATION_POLICY_ALWAYS_FULL: i32 = 3;
/// `StorageProviderHydrationPolicyModifier::None`: crucially NO
/// `AutoDehydrationAllowed`, so the platform cannot dehydrate our files.
pub const HYDRATION_POLICY_MODIFIER_NONE: u32 = 0;
/// `StorageProviderPopulationPolicy::AlwaysFull`: the root is fully populated.
pub const POPULATION_POLICY_ALWAYS_FULL: i32 = 2;
/// `StorageProviderInSyncPolicy::Default`.
pub const IN_SYNC_POLICY_DEFAULT: u32 = 0;
/// `StorageProviderHardlinkPolicy::None`.
pub const HARDLINK_POLICY_NONE: u32 = 0;
/// `StorageProviderProtectionMode::Unknown`.
pub const PROTECTION_MODE_UNKNOWN: i32 = 0;
/// Pinning is not offered on the packaged root.
pub const ALLOW_PINNING: bool = false;

// Cloud Filter provider status values (windows = "0.58").
pub const PROVIDER_STATUS_DISCONNECTED: u32 = 0x0000_0000;
pub const PROVIDER_STATUS_IDLE: u32 = 0x0000_0001;
pub const PROVIDER_STATUS_SYNC_INCREMENTAL: u32 = 0x0000_0010;
pub const PROVIDER_STATUS_SYNC_FULL: u32 = 0x0000_0020;
pub const PROVIDER_STATUS_TERMINATED: u32 = 0xC000_0001;
pub const PROVIDER_STATUS_ERROR: u32 = 0xC000_0002;

// HRESULT / NTSTATUS values as i32 bit patterns (windows = "0.58", spike v2).
/// `HRESULT_FROM_WIN32(ERROR_NOT_A_CLOUD_FILE)`.
pub const HRESULT_NOT_A_CLOUD_FILE: i32 = 0x8007_0178_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_CLOUD_FILE_INVALID_REQUEST)`.
pub const HRESULT_CLOUD_FILE_INVALID_REQUEST: i32 = 0x8007_017C_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT)`.
pub const HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT: i32 = 0x8007_0186_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_CLOUD_FILE_ACCESS_DENIED)`.
pub const HRESULT_CLOUD_FILE_ACCESS_DENIED: i32 = 0x8007_018B_u32 as i32;
/// `STATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED`, returned when a dehydration
/// is refused because the policy forbids it.
pub const NTSTATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED: i32 = 0xC000_CF20_u32 as i32;

/// The strict always-hydrated policy spec registered for the packaged root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackagedSyncRootPolicySpec {
    pub hydration_policy: i32,
    pub hydration_policy_modifier: u32,
    pub population_policy: i32,
    pub in_sync_policy: u32,
    pub hardlink_policy: u32,
    pub protection_mode: i32,
    pub allow_pinning: bool,
    pub show_siblings_as_group: bool,
}

/// The strict always-hydrated spec: full hydration with no auto-dehydration
/// modifier, full population, no pinning and no sibling grouping.
pub fn packaged_sync_root_policies() -> PackagedSyncRootPolicySpec {
    PackagedSyncRootPolicySpec {
        hydration_policy: HYDRATION_POLICY_ALWAYS_FULL,
        hydration_policy_modifier: HYDRATION_POLICY_MODIFIER_NONE,
        population_policy: POPULATION_POLICY_ALWAYS_FULL,
        in_sync_policy: IN_SYNC_POLICY_DEFAULT,
        hardlink_policy: HARDLINK_POLICY_NONE,
        protection_mode: PROTECTION_MODE_UNKNOWN,
        allow_pinning: ALLOW_PINNING,
        show_siblings_as_group: false,
    }
}

/// Ownership classification of an existing sync root found on the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackagedRootOwnership {
    /// The root is ours and may be updated, rescanned or unregistered.
    Ours,
    /// The root belongs to someone else: never touch it.
    Foreign,
    /// The evidence is inconclusive: never assume ownership.
    Ambiguous,
}

/// What startup does about a previously registered packaged root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupRecoveryAction {
    /// Nothing to do.
    None,
    /// The provider crashed while registered; clear the stale terminated
    /// status without rescanning.
    ClearStaleTerminatedStatus,
    /// The provider crashed; reconnect and rescan the tree.
    ReconnectAndRescan,
    /// AeroCloud is disabled; unregister the orphaned root.
    UnregisterOrphan,
}

/// Outcome of converting a plain file into a cloud file placeholder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertDisposition {
    Converted,
    AlreadyPlaceholder,
    Failed,
}

/// Outcome of reverting a placeholder back into a plain file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevertDisposition {
    Reverted,
    AlreadyPlain,
    Failed,
}

/// True when the SID string has the shape of a valid Windows SID:
/// `S-<rev>-<authority>(-<subauthority>)*`, at most 128 bytes, with at least
/// two non-empty ASCII-digit segments after `S-`. Shared by generation and
/// classification so an id we generate always classifies as ours.
fn is_valid_user_sid(sid: &str) -> bool {
    if sid.len() > 128 {
        return false;
    }
    let Some(rest) = sid.strip_prefix("S-") else {
        return false;
    };
    let mut segment_count = 0usize;
    for segment in rest.split('-') {
        if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        segment_count += 1;
    }
    segment_count >= 2
}

/// True when the hash string is exactly 16 lowercase ASCII hex characters.
fn is_valid_profile_hash(hash: &str) -> bool {
    hash.len() == 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Deterministic 64-bit profile identifier: the first 16 lowercase hex chars
/// of the SHA-256 of the best available identifier. Prefers a trimmed
/// non-empty `profile_id` (`id:` prefix), then a trimmed non-empty
/// `profile_name` (`name:` prefix), then the trimmed `local_folder`
/// lowercased (ASCII), with `/` normalized to `\` and trailing `\` stripped
/// (`path:` prefix).
pub fn packaged_profile_hash(
    profile_id: Option<&str>,
    profile_name: &str,
    local_folder: &str,
) -> String {
    let identifier = match profile_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("id:{id}"),
        None => {
            let name = profile_name.trim();
            if !name.is_empty() {
                format!("name:{name}")
            } else {
                let folder = local_folder.trim().to_ascii_lowercase().replace('/', "\\");
                let folder = folder.trim_end_matches('\\');
                format!("path:{folder}")
            }
        }
    };
    let digest = Sha256::digest(identifier.as_bytes());
    hex::encode(&digest[..8])
}

/// Builds the sync root id `AeroFTP!<user-sid>!<profile-hash>` after
/// validating both segments.
pub fn packaged_sync_root_id(user_sid: &str, profile_hash: &str) -> Result<String, String> {
    if !is_valid_user_sid(user_sid) || user_sid.len() > 128 {
        return Err(format!(
            "invalid user SID for packaged sync root: {user_sid:?}"
        ));
    }
    if !is_valid_profile_hash(profile_hash) {
        return Err(format!(
            "invalid profile hash for packaged sync root: {profile_hash:?}"
        ));
    }
    Ok(format!(
        "{PACKAGED_SYNC_ROOT_ID_PREFIX}!{user_sid}!{profile_hash}"
    ))
}

/// True when `id` is a well-formed sync root id with our prefix, a valid SID
/// segment and a 16-char lowercase hex hash, optionally bound to
/// `expected_user_sid`.
pub fn is_packaged_sync_root_id_ours(id: &str, expected_user_sid: Option<&str>) -> bool {
    let parts: Vec<&str> = id.split('!').collect();
    if parts.len() != 3 {
        return false;
    }
    let (prefix, sid, hash) = (parts[0], parts[1], parts[2]);
    if prefix != PACKAGED_SYNC_ROOT_ID_PREFIX {
        return false;
    }
    if !is_valid_user_sid(sid) {
        return false;
    }
    if let Some(expected) = expected_user_sid {
        if sid != expected {
            return false;
        }
    }
    is_valid_profile_hash(hash)
}

/// True when the context blob is exactly our packaged identity blob.
pub fn packaged_context_matches(context: &[u8]) -> bool {
    context == PACKAGED_SYNC_ROOT_CONTEXT
}

/// Classifies an existing sync root from its id and context blob. Ownership
/// is only ever assumed on a matching context blob, or on a matching blob
/// with no id returned (`CfGetSyncRootInfoByPath` style queries); an id
/// prefix alone with an empty context stays ambiguous, and anything foreign
/// is never touched.
pub fn classify_packaged_root(
    id: Option<&str>,
    context: &[u8],
    expected_user_sid: Option<&str>,
) -> PackagedRootOwnership {
    if context.is_empty() && id.is_none() {
        return PackagedRootOwnership::Ambiguous;
    }
    if packaged_context_matches(context) {
        return match id {
            Some(id_str) => {
                if is_packaged_sync_root_id_ours(id_str, expected_user_sid) {
                    PackagedRootOwnership::Ours
                } else {
                    // Context matched but the id belongs to another SID or
                    // prefix, or is malformed: never touch.
                    PackagedRootOwnership::Foreign
                }
            }
            None => PackagedRootOwnership::Ours,
        };
    }
    match id {
        Some(id_str) => {
            if is_packaged_sync_root_id_ours(id_str, expected_user_sid) {
                if context.is_empty() {
                    // Never assume ownership on the id prefix alone without
                    // the matching context blob.
                    PackagedRootOwnership::Ambiguous
                } else {
                    PackagedRootOwnership::Foreign
                }
            } else {
                PackagedRootOwnership::Foreign
            }
        }
        None => {
            if !context.is_empty() {
                PackagedRootOwnership::Foreign
            } else {
                PackagedRootOwnership::Ambiguous
            }
        }
    }
}

/// True when the string is empty or contains characters that must never
/// appear in a generated file or resource string.
fn is_empty_or_has_control_chars(value: &str) -> bool {
    value.is_empty() || value.contains(['\r', '\n', '\0'])
}

/// The icon resource string for the root folder: `<exe path>,0`.
pub fn root_icon_resource(exe_path: &str) -> Result<String, String> {
    if is_empty_or_has_control_chars(exe_path) {
        return Err("invalid exe path for the root icon resource".to_string());
    }
    Ok(format!("{exe_path},0"))
}

/// Builds the root `desktop.ini` content that pins the folder icon and
/// carries our marker line.
pub fn build_desktop_ini(icon_resource: &str) -> Result<String, String> {
    if is_empty_or_has_control_chars(icon_resource) {
        return Err("invalid icon resource for the root desktop.ini".to_string());
    }
    Ok(format!(
        "[.ShellClassInfo]\r\nIconResource={icon_resource}\r\n{PACKAGED_DESKTOP_INI_MARKER}\r\n"
    ))
}

/// `CF_CONVERT_FLAG_NONE`.
pub const CONVERT_FLAG_NONE: i32 = 0x0;
/// `CF_CONVERT_FLAG_MARK_IN_SYNC`.
pub const CONVERT_FLAG_MARK_IN_SYNC: i32 = 0x1;
/// `CF_CONVERT_FLAG_ALWAYS_FULL`.
pub const CONVERT_FLAG_ALWAYS_FULL: i32 = 0x8;

/// Maximum byte size read when inspecting an existing root `desktop.ini`.
/// Any larger file is treated as foreign without risking unbounded allocation.
pub const MAX_DESKTOP_INI_INSPECT_BYTES: usize = 64 * 1024;

/// Placeholder conversion flags for one entry.
///
/// Registration (`mark_in_sync == false`) converts new items without claiming
/// they are already in sync with the remote server; only a completed sync cycle
/// (`mark_in_sync == true`) sets `CF_CONVERT_FLAG_MARK_IN_SYNC`. Files always
/// carry `CF_CONVERT_FLAG_ALWAYS_FULL` so dehydration is disallowed.
pub fn convert_placeholder_flags(is_dir: bool, mark_in_sync: bool) -> i32 {
    let mut flags = if is_dir {
        CONVERT_FLAG_NONE
    } else {
        CONVERT_FLAG_ALWAYS_FULL
    };
    if mark_in_sync {
        flags |= CONVERT_FLAG_MARK_IN_SYNC;
    }
    flags
}

/// True when `CfSetPinState(UNSPECIFIED)` returned a benign outcome during
/// restore: success or already-plain / not-under-sync-root. Any other HRESULT
/// (such as access denied or sharing violation) must abort unregister so the
/// root does not leave permanent Pinned attributes behind.
pub fn pin_reset_hr_is_benign(hr: i32) -> bool {
    matches!(
        hr,
        0 | HRESULT_NOT_A_CLOUD_FILE | HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT
    )
}

/// True when an `IconResource=` value points to AeroFTP's own executable icon
/// (`<path>\AeroFTP.exe,0` or `<path>/AeroFTP.exe,0`, case-insensitive) with
/// no control characters. Any user-chosen icon (such as `C:\Personal\mare.ico,0`
/// or a different resource index) returns `false` so customized `desktop.ini`
/// files are never overwritten or deleted.
pub fn is_aeroftp_icon_resource(value: &str) -> bool {
    let trimmed = value.trim();
    if is_empty_or_has_control_chars(trimmed) {
        return false;
    }
    let Some(exe_path) = trimmed.strip_suffix(",0") else {
        return false;
    };
    if exe_path.is_empty() || !exe_path.contains(['\\', '/']) {
        return false;
    }
    let file_name = exe_path.rsplit(['\\', '/']).next().unwrap_or("");
    file_name.eq_ignore_ascii_case("AeroFTP.exe")
}

/// True ONLY when the content contains exclusively AeroFTP's own three
/// non-empty lines (ignoring blank lines and an optional UTF-8 BOM):
/// `[.ShellClassInfo]`, `IconResource=<AeroFTP.exe path>,0`, and
/// [`PACKAGED_DESKTOP_INI_MARKER`], each exactly once and with ZERO extra
/// non-empty lines. Any user customization (such as `InfoTip=` or a custom
/// `IconResource=`) or foreign content returns `false` so it is never
/// overwritten or deleted.
pub fn is_our_desktop_ini(content: &str) -> bool {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut marker_count = 0usize;
    let mut section_count = 0usize;
    let mut icon_count = 0usize;
    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line == PACKAGED_DESKTOP_INI_MARKER {
            marker_count += 1;
        } else if trimmed.eq_ignore_ascii_case("[.ShellClassInfo]") {
            section_count += 1;
        } else if trimmed
            .get(..13)
            .is_some_and(|p| p.eq_ignore_ascii_case("IconResource="))
            && is_aeroftp_icon_resource(&trimmed[13..])
        {
            icon_count += 1;
        } else {
            // Any additional property, section, custom icon, or comment means
            // user or third-party customization: never classify as ours.
            return false;
        }
    }
    marker_count == 1 && section_count == 1 && icon_count == 1
}

/// Inspect raw bytes from an existing `desktop.ini`. Non-UTF-8 files (such as
/// Windows Explorer's UTF-16 LE BOM `desktop.ini`) and oversized files return
/// `false` (foreign) instead of raising a decode error that could abort
/// sync-root activation.
pub fn is_our_desktop_ini_bytes(bytes: &[u8]) -> bool {
    if bytes.len() > MAX_DESKTOP_INI_INSPECT_BYTES {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => is_our_desktop_ini(text),
        Err(_) => false,
    }
}

/// True when the provider status means the sync provider process crashed.
pub fn provider_status_indicates_crash(status: u32) -> bool {
    status == PROVIDER_STATUS_TERMINATED
}

/// Maps an in-app badge state to the Cloud Filter provider status published
/// for the packaged root. Work in progress is told by the marks of the items,
/// not by the provider: a status that says "syncing" stays on the root of a
/// provider that is only waiting.
#[cfg(any(windows, test))]
pub(crate) fn provider_status_for_badge_state(state: crate::sync_badge::SyncBadgeState) -> u32 {
    use crate::sync_badge::SyncBadgeState;
    match state {
        SyncBadgeState::Synced
        | SyncBadgeState::Ignored
        | SyncBadgeState::Syncing
        | SyncBadgeState::New => PROVIDER_STATUS_IDLE,
        SyncBadgeState::Error | SyncBadgeState::Conflict => PROVIDER_STATUS_ERROR,
    }
}

/// Decides what startup does about a previously registered packaged root.
pub fn startup_recovery_action(
    enabled: bool,
    paused: bool,
    sync_on_startup: bool,
    root_provider_status: Option<u32>,
) -> StartupRecoveryAction {
    if !enabled {
        return StartupRecoveryAction::UnregisterOrphan;
    }
    if root_provider_status.is_some_and(provider_status_indicates_crash) {
        if paused || !sync_on_startup {
            return StartupRecoveryAction::ClearStaleTerminatedStatus;
        }
        return StartupRecoveryAction::ReconnectAndRescan;
    }
    StartupRecoveryAction::None
}

/// Startup recovery when `cloud_config.json` could not be read or parsed
/// (`config_readable == false`): NEVER unregister an existing packaged root,
/// because a transient read/parse failure must never be mistaken for an
/// intentional disable. If the provider previously crashed (`0xC0000001`),
/// still clear the stale terminated status without removing the registration.
pub fn startup_recovery_action_with_config_health(
    config_readable: bool,
    enabled: bool,
    paused: bool,
    sync_on_startup: bool,
    root_provider_status: Option<u32>,
) -> StartupRecoveryAction {
    if !config_readable {
        if root_provider_status.is_some_and(provider_status_indicates_crash) {
            return StartupRecoveryAction::ClearStaleTerminatedStatus;
        }
        return StartupRecoveryAction::None;
    }
    startup_recovery_action(enabled, paused, sync_on_startup, root_provider_status)
}

/// Guard before packaged sync-root registration inside an admitted background
/// sync start: proceed only while the admitted epoch is still current and the
/// background worker is running.
pub fn should_proceed_with_packaged_registration(
    admitted_epoch: u64,
    current_stop_epoch: u64,
    worker_running: bool,
) -> bool {
    current_stop_epoch == admitted_epoch && worker_running
}

/// Guard after packaged sync-root registration completes: if Stop/Pause ran
/// concurrently and no newer worker is running, disconnect the late-connected
/// provider so it cannot outlive a stopped worker. If a newer worker has
/// already started (`worker_running == true`), do NOT disconnect its root.
pub fn should_disconnect_after_late_packaged_registration(
    admitted_epoch: u64,
    current_stop_epoch: u64,
    worker_running: bool,
) -> bool {
    current_stop_epoch != admitted_epoch && !worker_running
}

/// Lock-scoped connection filter for stale-epoch cleanup: under
/// `PACKAGED_OPS_LOCK`, disconnect an active connection ONLY if its recorded
/// registration epoch matches `stale_epoch` AND the background worker is still
/// stopped for a newer epoch. A connection registered by a newer Start epoch
/// is never disconnected.
pub fn should_disconnect_connection_for_stale_epoch(
    connection_epoch: Option<u64>,
    stale_epoch: u64,
    current_stop_epoch: u64,
    worker_running: bool,
) -> bool {
    connection_epoch == Some(stale_epoch)
        && should_disconnect_after_late_packaged_registration(
            stale_epoch,
            current_stop_epoch,
            worker_running,
        )
}

/// Lock-scoped connection filter for ordinary `stop_background_sync` cleanup:
/// under `PACKAGED_OPS_LOCK`, never disconnect while a worker is currently
/// running, and never disconnect a connection registered by a newer Start
/// (`epoch >= stop_epoch`). Untagged (`None`) connections are disconnected
/// only when no later stop has superseded `stop_epoch`.
pub fn should_disconnect_connection_for_stop(
    connection_epoch: Option<u64>,
    stop_epoch: u64,
    current_stop_epoch: u64,
    worker_running: bool,
) -> bool {
    if worker_running {
        return false;
    }
    match connection_epoch {
        Some(epoch) => epoch < stop_epoch,
        None => current_stop_epoch == stop_epoch,
    }
}

/// Only entries verified as cloud placeholders belonging to our root require
/// `CfRevertPlaceholder` (which opens with `GENERIC_WRITE`). Ordinary plain
/// files (such as excluded files held open without write-share by another app)
/// must be skipped so they never block Disable.
pub fn should_revert_entry_on_restore(is_placeholder: bool) -> bool {
    is_placeholder
}

/// Explicit root-level badge outcome computed from the cycle result for the
/// packaged sync root, independent of how many local file paths were verified
/// (a clean delete-only cycle verifies 0 local files yet still yields `Synced`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootBadgeOutcome {
    Synced,
    Pending,
    Conflict,
    Error,
    Unchanged,
}

/// Compute the packaged root badge outcome from explicit cycle signals for the
/// packaged root.
pub fn resolve_root_badge_outcome(
    root_participated: bool,
    has_errors: bool,
    has_conflicts: bool,
    has_pending_work: bool,
) -> RootBadgeOutcome {
    if !root_participated {
        return RootBadgeOutcome::Unchanged;
    }
    if has_errors {
        return RootBadgeOutcome::Error;
    }
    if has_conflicts {
        return RootBadgeOutcome::Conflict;
    }
    if has_pending_work {
        return RootBadgeOutcome::Pending;
    }
    RootBadgeOutcome::Synced
}

/// Local file identity and version evidence captured at the exact moment the
/// sync engine verified or landed an entry under the sync root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedLocalProof {
    pub size: u64,
    /// Local modification timestamp in nanoseconds since UNIX epoch.
    pub modified_nanos: Option<i128>,
    /// Windows volume serial number captured from the verified file handle.
    pub volume_serial: Option<u32>,
    /// Windows 64-bit file index (`nFileIndexHigh << 32 | nFileIndexLow`)
    /// captured from the verified file handle.
    pub file_index: Option<u64>,
    /// NTFS USN observed on the verified file handle. `None` or `Some(0)` is
    /// never treated as an authoritative USN match: zero names no record.
    pub usn: Option<i64>,
    /// SHA-256 content digest captured under a protected handle when no NTFS
    /// USN is available (exFAT, FAT32, SMB shares, Unix tests) and for
    /// post-close staged-install verification.
    pub content_sha256: Option<[u8; 32]>,
    /// When anything last changed on the file, in the ticks of the disk: read
    /// only where there is no NTFS USN, and kept only where it is not the
    /// modification time again. It moves on a save that puts the date back,
    /// and also when only the attributes change. FAT32 and exFAT have none.
    pub change_time: Option<i64>,
}

/// How near its date a file is looked at for a later save to be able to leave
/// that date as it is: FAT keeps it in steps of 2 s, and one more second covers
/// the time the look takes.
const DATE_STEP_NANOS: i128 = 3_000_000_000;

impl VerifiedLocalProof {
    /// True when this proof carries a usable, non-zero NTFS USN together with
    /// file identity, so the certification can compare it on its own handle.
    pub fn has_authoritative_windows_proof(&self) -> bool {
        self.volume_serial.is_some() && self.file_index.is_some() && self.usn.is_some_and(|u| u > 0)
    }

    /// True when `current` still represents the exact same file identity and
    /// byte/timestamp version as `self`. When both proofs carry a SHA-256
    /// digest, content equality is also enforced.
    pub fn matches_identity_and_version(&self, current: &VerifiedLocalProof) -> bool {
        if self.size != current.size || self.modified_nanos != current.modified_nanos {
            return false;
        }
        if let (Some(a), Some(b)) = (self.volume_serial, current.volume_serial) {
            if a != b {
                return false;
            }
        } else if self.volume_serial.is_some() != current.volume_serial.is_some() {
            return false;
        }
        if let (Some(a), Some(b)) = (self.file_index, current.file_index) {
            if a != b {
                return false;
            }
        } else if self.file_index.is_some() != current.file_index.is_some() {
            return false;
        }
        if let (Some(a), Some(b)) = (self.content_sha256, current.content_sha256) {
            if a != b {
                return false;
            }
        }
        true
    }

    /// Whether `now`, a later look, finds the file as this one left it, as far
    /// as the disk says it: a digest that only one of the two has is no change.
    pub fn is_unchanged_in(&self, now: &VerifiedLocalProof) -> bool {
        self.matches_identity_and_version(now)
            && self.usn == now.usn
            && self.change_time == now.change_time
    }

    /// Whether a save made after this look, taken at `looked_at_nanos`, could
    /// leave everything it read as it is, without anybody putting the date
    /// back: the disk has nothing but the date, and the file was saved so
    /// recently, or by a clock so little ahead, that the next save may get the
    /// same one. The content of such a file has to be read.
    pub fn may_hide_a_later_save(&self, looked_at_nanos: i128) -> bool {
        !self.can_authorize_a_replacement()
            && self.change_time.is_none()
            && self
                .modified_nanos
                .is_none_or(|date| (date - looked_at_nanos).abs() <= DATE_STEP_NANOS)
    }

    /// Whether [`Self::matches_for_download_replace`] can say yes at all.
    pub fn can_authorize_a_replacement(&self) -> bool {
        self.has_authoritative_windows_proof() || self.content_sha256.is_some()
    }

    /// Strict verification before replacing an existing destination file:
    /// - When an authoritative NTFS USN is present, requires exact USN equality.
    /// - When no NTFS USN is available (exFAT / FAT32 / network share / Unix),
    ///   requires a matching SHA-256 content digest captured at planning/scan
    ///   time and re-verified under the exclusive handle (same size + same
    ///   mtime with different bytes is rejected).
    pub fn matches_for_download_replace(&self, current: &VerifiedLocalProof) -> bool {
        if !self.matches_identity_and_version(current) {
            return false;
        }
        if self.has_authoritative_windows_proof() {
            current.has_authoritative_windows_proof() && current.usn == self.usn
        } else {
            self.content_sha256.is_some() && current.content_sha256 == self.content_sha256
        }
    }

    /// Strict verification after rolling a protected backup handle back to the
    /// destination path (accounting for NTFS rename USN advances while still
    /// requiring exact content equality whenever no NTFS USN is present).
    pub fn matches_for_rollback_restore(&self, restored: &VerifiedLocalProof) -> bool {
        if !self.matches_identity_and_version(restored) {
            return false;
        }
        if self.has_authoritative_windows_proof() {
            restored.has_authoritative_windows_proof()
                && match (self.usn, restored.usn) {
                    (Some(pre), Some(post)) => post >= pre,
                    _ => false,
                }
        } else {
            self.content_sha256.is_some() && restored.content_sha256 == self.content_sha256
        }
    }

    /// Strict verification after closing the staged promotion handle and
    /// reopening the installed destination under a read-shared handle: ALWAYS
    /// requires exact SHA-256 content equality against the staged file so a
    /// concurrent same-size, same-mtime overwrite between handle close and
    /// reopen can never be accepted as verified.
    pub fn matches_post_close_install(&self, post_close: &VerifiedLocalProof) -> bool {
        if !self.matches_identity_and_version(post_close) {
            return false;
        }
        if self.content_sha256.is_none() || post_close.content_sha256 != self.content_sha256 {
            return false;
        }
        if let (Some(pre), Some(post)) = (self.usn, post_close.usn) {
            if post < pre {
                return false;
            }
        }
        true
    }
    /// True when two proofs captured by different pairs in the same cycle
    /// represent the same verified local version:
    /// - Always requires matching identity, size, and mtime (`matches_identity_and_version`,
    ///   which also checks `content_sha256` whenever both proofs carry one).
    /// - When BOTH proofs carry an authoritative NTFS USN, identical USN means
    ///   the same version even if only one side hashed the file (e.g. a download
    ///   proof vs an NTFS scan proof).
    /// - Without authoritative NTFS USNs, requires matching non-empty SHA-256
    ///   content hashes.
    pub fn same_verified_version(&self, other: &VerifiedLocalProof) -> bool {
        if !self.matches_identity_and_version(other) {
            return false;
        }
        if self.has_authoritative_windows_proof() && other.has_authoritative_windows_proof() {
            self.usn == other.usn
        } else {
            self.usn == other.usn
                && self.content_sha256.is_some()
                && self.content_sha256 == other.content_sha256
        }
    }
}

/// Accumulates verified local entries across multiple enabled pairs that share
/// the same canonical sync root during one background cycle.
///
/// Whenever two pairs report conflicting versions for the same `relative_path`,
/// that path is removed from the certified set and recorded permanently in
/// `diverged_paths` for the rest of the cycle so a third pair can NEVER
/// re-insert it, the root stays `Pending`, and EVERY prior pair that certified
/// the superseded version on that root is queued for reconciliation.
#[derive(Debug, Default)]
pub struct PackagedRootVerifiedEntryAccumulator {
    order: Vec<String>,
    entries: std::collections::HashMap<String, (VerifiedLocalEntry, Vec<String>)>,
    diverged_paths: std::collections::HashSet<String>,
    superseded_pair_keys: std::collections::HashSet<String>,
}

impl PackagedRootVerifiedEntryAccumulator {
    pub fn merge_pair_entries(
        &mut self,
        pair_key: &str,
        pair_entries: Vec<VerifiedLocalEntry>,
    ) -> bool {
        let mut saw_divergence = false;
        for entry in pair_entries {
            if self.diverged_paths.contains(&entry.relative_path) {
                saw_divergence = true;
                continue;
            }
            if let Some((existing, certifying_pairs)) = self.entries.get_mut(&entry.relative_path) {
                let same_version = existing.is_dir == entry.is_dir
                    && existing.proof.same_verified_version(&entry.proof);
                if !same_version {
                    let prior_pairs = std::mem::take(certifying_pairs);
                    self.entries.remove(&entry.relative_path);
                    self.diverged_paths.insert(entry.relative_path);
                    self.superseded_pair_keys.extend(prior_pairs);
                    saw_divergence = true;
                } else if !certifying_pairs.iter().any(|k| k == pair_key) {
                    certifying_pairs.push(pair_key.to_string());
                }
            } else {
                let key = entry.relative_path.clone();
                self.order.push(key.clone());
                self.entries
                    .insert(key, (entry, vec![pair_key.to_string()]));
            }
        }
        saw_divergence
    }

    pub fn has_diverged_paths(&self) -> bool {
        !self.diverged_paths.is_empty()
    }

    pub fn superseded_pair_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.superseded_pair_keys.iter().cloned().collect();
        keys.sort();
        keys
    }

    pub fn into_verified_entries(mut self) -> Vec<VerifiedLocalEntry> {
        let mut out = Vec::with_capacity(self.entries.len());
        for path in self.order {
            if let Some((entry, _)) = self.entries.remove(&path) {
                out.push(entry);
            }
        }
        out
    }
}

/// One root-relative entry whose local state was verified during the cycle,
/// carrying its real local spelling and version proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLocalEntry {
    pub relative_path: String,
    pub is_dir: bool,
    pub proof: VerifiedLocalProof,
}

/// One active exclusion rule set (one enabled pair from `cloud_pairs.json`, or
/// the legacy `CloudConfig` when `cloud_pairs.json` has no entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagedExclusionRuleSet {
    pub excluded_folders: Vec<String>,
    pub exclude_patterns: Vec<String>,
}

/// Resolution of on-disk AeroCloud exclusion configuration for a sync root,
/// matching the background worker's precedence (`enabled_cloud_configs()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackagedRootExclusionResolution {
    /// One or more active configs govern this root; each rule set is evaluated
    /// independently and combined conservatively (`Skip > WalkOnly > Include`).
    RuleSets(Vec<PackagedExclusionRuleSet>),
    /// No active config governs this root (for example, `cloud_pairs.json` is
    /// non-empty and every pair is disabled or targets another folder). Fails
    /// closed: zero conversion, pinning, or `IN_SYNC` certification.
    NoActiveRules,
}

/// Normalize a path for case-insensitive packaged sync-root identity
/// matching (stripping `\\?\` / `\\?\UNC\` prefixes, normalizing separators to
/// `/`, dropping standalone `.` segments, collapsing redundant `/`, and
/// trimming trailing slashes except drive or POSIX roots).
pub fn canonical_packaged_root_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut norm = raw.replace('\\', "/");
    if let Some(rest) = norm.strip_prefix("//?/UNC/") {
        norm = format!("//{rest}");
    } else if let Some(rest) = norm.strip_prefix("//?/") {
        norm = rest.to_string();
    }
    let (prefix, rest) = if let Some(after_unc) = norm.strip_prefix("//") {
        ("//", after_unc)
    } else if norm.len() >= 2
        && norm.as_bytes()[0].is_ascii_alphabetic()
        && norm.as_bytes()[1] == b':'
    {
        if norm.as_bytes().get(2) == Some(&b'/') {
            (&norm[..3], &norm[3..])
        } else {
            (&norm[..2], &norm[2..])
        }
    } else if let Some(after_slash) = norm.strip_prefix('/') {
        ("/", after_slash)
    } else {
        ("", norm.as_str())
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    let mut out = String::from(prefix);
    out.push_str(&parts.join("/"));
    while out.len() > 1 && out.ends_with('/') {
        if out.len() == 3 && out.as_bytes()[1] == b':' {
            break;
        }
        if out == "//" {
            break;
        }
        out.pop();
    }
    out.to_ascii_lowercase()
}

/// True when two paths refer to the same packaged sync root.
pub fn packaged_paths_equal(a: &Path, b: &Path) -> bool {
    let ka = canonical_packaged_root_key(a);
    let kb = canonical_packaged_root_key(b);
    !ka.is_empty() && ka == kb
}

/// Resolve the active exclusion rule sets for `root` using the exact same
/// precedence as `enabled_cloud_configs()`:
/// - When `pairs.pairs` is non-empty, ONLY enabled pairs matching `root` apply
///   (never falling back to `legacy`).
/// - When `pairs.pairs` is empty, `legacy` applies ONLY when `enabled` and
///   matching `root`.
pub fn resolve_packaged_root_exclusions(
    root: &Path,
    pairs: &crate::cloud_pairs::CloudPairsConfig,
    legacy: Option<&crate::cloud_config::CloudConfig>,
) -> PackagedRootExclusionResolution {
    if !pairs.pairs.is_empty() {
        let mut rule_sets = Vec::new();
        for pair in &pairs.pairs {
            if pair.enabled && packaged_paths_equal(&pair.local_path, root) {
                let cfg = pair.to_cloud_config();
                rule_sets.push(PackagedExclusionRuleSet {
                    excluded_folders: cfg.excluded_folders,
                    exclude_patterns: cfg.exclude_patterns,
                });
            }
        }
        return if rule_sets.is_empty() {
            PackagedRootExclusionResolution::NoActiveRules
        } else {
            PackagedRootExclusionResolution::RuleSets(rule_sets)
        };
    }

    if let Some(cfg) = legacy {
        if cfg.enabled && packaged_paths_equal(&cfg.local_folder, root) {
            return PackagedRootExclusionResolution::RuleSets(vec![PackagedExclusionRuleSet {
                excluded_folders: cfg.excluded_folders.clone(),
                exclude_patterns: cfg.exclude_patterns.clone(),
            }]);
        }
    }
    PackagedRootExclusionResolution::NoActiveRules
}

/// Strict on-disk resolution of active exclusion rules for `root`. Any read or
/// JSON parse error in `cloud_pairs.json` (or `cloud_config.json` when pairs
/// are empty) fails closed with `Err`.
pub fn load_packaged_root_exclusions_strict(
    root: &Path,
) -> Result<PackagedRootExclusionResolution, String> {
    let pairs = crate::cloud_pairs::load_cloud_pairs_config_strict()?;
    if !pairs.pairs.is_empty() {
        return Ok(resolve_packaged_root_exclusions(root, &pairs, None));
    }
    let legacy = crate::cloud_config::load_cloud_config_strict()?;
    Ok(resolve_packaged_root_exclusions(
        root,
        &pairs,
        Some(&legacy),
    ))
}

/// Decision for applying a queued packaged badge update under
/// `PACKAGED_OPS_LOCK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackagedBadgeUpdateDecision {
    /// Proceed with applying this update to Windows Cloud Filter.
    Apply,
    /// Skip because the epoch does not match the active worker connection.
    StaleEpoch,
    /// Skip because a newer sequence was already published for this root/epoch.
    SupersededByNewerPublication,
    /// Skip because this exact sequence already succeeded previously.
    AlreadyApplied,
}

/// Decide under lock whether a packaged badge publication `(published_seq,
/// published_epoch)` may mutate CFAPI state given the live connection epoch,
/// the latest sequence published for that root/epoch, and the last sequence
/// that succeeded.
///
/// Checking against `latest_published_seq` (not only `last_applied_seq`) stops
/// an older `Synced` task from transiently writing green while a newer
/// `Pending` task is already queued. Checking `published_seq > last_applied_seq`
/// lets a failed event retry while rejecting duplicates of completed events.
pub fn decide_packaged_badge_update(
    published_seq: u64,
    published_epoch: Option<u64>,
    active_connection_epoch: Option<u64>,
    latest_published_seq: u64,
    last_applied_seq: u64,
) -> PackagedBadgeUpdateDecision {
    match (published_epoch, active_connection_epoch) {
        (Some(pub_ep), Some(active_ep)) if pub_ep == active_ep => {}
        _ => return PackagedBadgeUpdateDecision::StaleEpoch,
    }
    if published_seq == 0 || published_seq < latest_published_seq {
        return PackagedBadgeUpdateDecision::SupersededByNewerPublication;
    }
    if published_seq <= last_applied_seq {
        return PackagedBadgeUpdateDecision::AlreadyApplied;
    }
    PackagedBadgeUpdateDecision::Apply
}

/// Decision for validating a `desktop.ini` file handle before mutating or
/// deleting it: reject directories, reparse points, and hard links
/// (`n_links != 1`).
pub fn desktop_ini_handle_metadata_is_safe(
    attrs: u32,
    n_links: u32,
    dir_flag: u32,
    reparse_flag: u32,
) -> bool {
    (attrs & (dir_flag | reparse_flag)) == 0 && n_links == 1
}

/// Snapshot of the exclusion scope that governed a sync cycle, carrying every
/// active rule set for the root, every raw `.aeroignore` observation (`None` =
/// absent/unreadable, `Some("")` = empty file, `Some(text)` = read content),
/// the exact verified entries with version proofs, and the autonomous root
/// badge outcome.
///
/// An empty `verified_entries` list NEVER authorizes a tree walk: only entries
/// explicitly listed with valid version proofs may be certified `IN_SYNC`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagedSyncScopeSnapshot {
    pub rule_sets: Vec<PackagedExclusionRuleSet>,
    pub aeroignore_snapshots: Vec<Option<String>>,
    pub verified_entries: Vec<VerifiedLocalEntry>,
    pub root_outcome: RootBadgeOutcome,
}

/// Validates a root-relative path reported by an incremental cycle before
/// joining it under the sync root: must be non-empty, non-absolute, contain no
/// null bytes, and contain no `.` or `..` traversal components.
pub fn is_safe_verified_relative_path(rel_path: &str) -> bool {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return false;
    }
    let norm = rel_path.replace('\\', "/");
    if norm.starts_with('/') || norm.contains(':') {
        return false;
    }
    let trimmed = norm.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    !trimmed
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

/// `path` relative to `root`, read as Windows does, whatever the case of the
/// root; `None` when it is not under it.
pub fn relative_path_under_root(root: &Path, path: &Path) -> Option<String> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel.to_string_lossy().into_owned());
    }
    let root_comps: Vec<String> = root
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    let path_comps: Vec<_> = path.components().collect();
    if path_comps.len() < root_comps.len() {
        return None;
    }
    for (r, p) in root_comps.iter().zip(path_comps.iter()) {
        if p.as_os_str().to_string_lossy().to_ascii_lowercase() != *r {
            return None;
        }
    }
    let mut rel = PathBuf::new();
    for p in &path_comps[root_comps.len()..] {
        rel.push(p.as_os_str());
    }
    Some(rel.to_string_lossy().into_owned())
}

/// `paths` that are under `root` and every folder between it and them, once
/// each. The root itself is not one of them.
pub fn with_the_folders_around(root: &Path, paths: &[PathBuf]) -> BTreeSet<PathBuf> {
    let mut items = BTreeSet::new();
    for path in paths {
        let Some(relative) = relative_path_under_root(root, path) else {
            continue;
        };
        let mut item = root.to_path_buf();
        for part in Path::new(&relative).components() {
            item.push(part);
            items.insert(item.clone());
        }
    }
    items
}

/// The `verified` entries that can be marked as synced while `left_out` (see
/// [`with_the_folders_around`]) is not. A folder compares equal also when it
/// holds an item left out: it gets no mark, rather than one taken off again
/// at every cycle.
pub fn certifiable_entries(
    root: &Path,
    verified: &[VerifiedLocalEntry],
    left_out: &BTreeSet<PathBuf>,
) -> Vec<VerifiedLocalEntry> {
    verified
        .iter()
        .filter(|entry| !left_out.contains(&root.join(&entry.relative_path)))
        .cloned()
        .collect()
}

/// Win32 `FILE_ATTRIBUTE_NORMAL` constant (`0x80`).
///
/// For `SetFileInformationByHandle(FileBasicInfo)`, passing `FileAttributes = 0`
/// means "leave file attributes unchanged". Whenever clearing bits (such as
/// `READONLY | HIDDEN | SYSTEM` without `ARCHIVE`) yields `0`, callers MUST
/// substitute `WINDOWS_FILE_ATTRIBUTE_NORMAL` so Windows actually clears them.
pub const WINDOWS_FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// Normalize a computed Win32 `FILE_BASIC_INFO.FileAttributes` mask so an empty
/// mask (`0`) becomes `FILE_ATTRIBUTE_NORMAL` (`0x80`) instead of a Win32 no-op.
pub const fn normalize_windows_file_attributes(attrs: u32) -> u32 {
    if attrs == 0 {
        WINDOWS_FILE_ATTRIBUTE_NORMAL
    } else {
        attrs
    }
}

/// Decision for a candidate packaged sync root at the target path during
/// disable / root-move unregister.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackagedUnregisterCandidateDecision {
    /// Registration does not belong to AeroFTP for this user: ignore it.
    IgnoreForeign,
    /// Registration is ours and exact CFAPI root verification passed: unregister.
    Unregister,
    /// Registration is classified as AeroFTP's for this user, but exact CFAPI
    /// root/context verification failed: refuse to unregister AND return an
    /// error so Settings does NOT treat the old root as cleanly retired.
    RefuseUnverifiedOurs,
}

pub fn decide_packaged_unregister_candidate(
    ownership: PackagedRootOwnership,
    exact_verified: bool,
) -> PackagedUnregisterCandidateDecision {
    match ownership {
        PackagedRootOwnership::Ours if exact_verified => {
            PackagedUnregisterCandidateDecision::Unregister
        }
        PackagedRootOwnership::Ours => PackagedUnregisterCandidateDecision::RefuseUnverifiedOurs,
        _ => PackagedUnregisterCandidateDecision::IgnoreForeign,
    }
}

/// True for AeroFTP's internal packaged download staging and transactional
/// backup sibling artifacts (`.aeroftp_dl_*.aerotmp`, `.aeroftp_bak_*.aerotmp`),
/// which scans, watchers, and Explorer placeholder passes must never treat as
/// user content or delete.
pub fn is_internal_download_artifact_name(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    (lower.starts_with(".aeroftp_dl_") || lower.starts_with(".aeroftp_bak_"))
        && lower.ends_with(".aerotmp")
}

/// Structured failure outcome from a transactional download replacement so
/// callers know whether the original verified destination is confirmed intact
/// at `dest_path` (safe to retire a pre-rename recovery fence when the root is
/// unchanged) or whether recovery protection must remain active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionalReplaceError {
    /// Original destination is confirmed untouched or atomically restored with
    /// its exact expected identity/version proof.
    RolledBackVerified { message: String },
    /// Destination diverged concurrently, rollback could not reclaim an
    /// occupied destination, or post-install verification failed (backup
    /// preserved on disk when replacing an existing file). Caller MUST keep
    /// recovery protection active; `destination_mutated` explicitly indicates
    /// whether the local destination was modified on disk (including a newly
    /// promoted file whose post-install verification failed without a backup).
    Unrecovered {
        message: String,
        backup_path: Option<String>,
        destination_mutated: bool,
    },
}

impl TransactionalReplaceError {
    pub fn message(&self) -> &str {
        match self {
            Self::RolledBackVerified { message } | Self::Unrecovered { message, .. } => message,
        }
    }

    /// True when the local destination on disk was modified (for example,
    /// promotion succeeded before post-install verification failed, or
    /// rollback failed to restore the destination), independent of whether a
    /// sibling backup file exists.
    pub fn destination_mutated(&self) -> bool {
        match self {
            Self::RolledBackVerified { .. } => false,
            Self::Unrecovered {
                destination_mutated,
                ..
            } => *destination_mutated,
        }
    }
}

/// Operations required for a transactional, non-destructive replacement of a
/// verified existing destination file.
///
/// The original file is never written to in place:
/// 1. The staged file is prepared and proofed completely outside the destination.
/// 2. The destination is exclusively locked, verified against `expected`, and
///    moved to a recoverable sibling backup without altering its contents.
/// 3. The staged file is atomically promoted to the vacant destination using
///    strict no-overwrite semantics.
/// 4. If promotion fails, the backup is rolled back into the destination using
///    strict no-overwrite semantics (so a concurrently created file is never
///    overwritten, and the backup remains recoverable on disk).
/// 5. Only after post-install verification SUCCEEDS is the obsolete backup
///    removed. If post-install verification fails, the backup is preserved on
///    disk and its path is returned in the error without overwriting the
///    destination.
pub trait TransactionalReplaceOps {
    type BackupToken;

    fn prepare_staging(&mut self) -> Result<VerifiedLocalProof, String>;

    fn verify_and_backup_destination(
        &mut self,
        expected: &VerifiedLocalProof,
    ) -> Result<Self::BackupToken, String>;

    fn promote_staging_to_destination(&mut self) -> Result<(), String>;

    fn rollback_backup_to_destination(
        &mut self,
        backup: &mut Self::BackupToken,
    ) -> Result<(), String>;

    fn verify_installed_destination(
        &mut self,
        staged_proof: &VerifiedLocalProof,
    ) -> Result<VerifiedLocalProof, String>;

    fn destination_still_matches(&mut self, expected: &VerifiedLocalProof) -> bool;

    /// Verify that a rolled-back backup now occupies `dest_path` with intact
    /// original identity/content while the backup handle (if any) still guards
    /// the file against external writers, accounting for the installer's own
    /// renames updating NTFS USN.
    fn verify_restored_backup(
        &mut self,
        backup: &Self::BackupToken,
        expected: &VerifiedLocalProof,
    ) -> bool;

    fn backup_location(&self, backup: &Self::BackupToken) -> String;

    fn discard_backup(&mut self, backup: Self::BackupToken);

    fn preserve_backup(&mut self, backup: Self::BackupToken);

    fn cleanup_staging(&mut self);
}

/// Execute a transactional replacement of an existing verified destination file.
pub fn run_transactional_replace<O: TransactionalReplaceOps>(
    ops: &mut O,
    expected: &VerifiedLocalProof,
) -> Result<VerifiedLocalProof, TransactionalReplaceError> {
    let staged_proof = match ops.prepare_staging() {
        Ok(proof) => proof,
        Err(e) => {
            ops.cleanup_staging();
            return if ops.destination_still_matches(expected) {
                Err(TransactionalReplaceError::RolledBackVerified { message: e })
            } else {
                Err(TransactionalReplaceError::Unrecovered {
                    message: e,
                    backup_path: None,
                    destination_mutated: false,
                })
            };
        }
    };
    let mut backup = match ops.verify_and_backup_destination(expected) {
        Ok(token) => token,
        Err(e) => {
            ops.cleanup_staging();
            return Err(TransactionalReplaceError::Unrecovered {
                message: e,
                backup_path: None,
                destination_mutated: false,
            });
        }
    };
    if let Err(promote_err) = ops.promote_staging_to_destination() {
        ops.cleanup_staging();
        let backup_loc = ops.backup_location(&backup);
        return match ops.rollback_backup_to_destination(&mut backup) {
            Ok(()) => {
                // Verify restoration BEFORE releasing the backup token so the
                // exclusive backup handle still protects the file on Windows
                // while accounting for our own rename USN changes.
                let restored_ok = ops.verify_restored_backup(&backup, expected);
                // Backup is restored at destination; release handle without deleting.
                ops.preserve_backup(backup);
                if restored_ok {
                    Err(TransactionalReplaceError::RolledBackVerified {
                        message: format!(
                            "Download install failed ({promote_err}); original file restored intact"
                        ),
                    })
                } else {
                    Err(TransactionalReplaceError::Unrecovered {
                        message: format!(
                            "Download install failed ({promote_err}); restored destination could not be re-verified"
                        ),
                        backup_path: None,
                        destination_mutated: true,
                    })
                }
            }
            Err(rollback_err) => {
                // Destination became occupied; preserve both destination and backup.
                ops.preserve_backup(backup);
                Err(TransactionalReplaceError::Unrecovered {
                    message: format!(
                        "Download install failed ({promote_err}) and original backup preserved at {backup_loc} ({rollback_err})"
                    ),
                    backup_path: Some(backup_loc),
                    destination_mutated: true,
                })
            }
        };
    }
    match ops.verify_installed_destination(&staged_proof) {
        Ok(installed_proof) => {
            // Discard obsolete backup ONLY after post-install verification succeeds.
            ops.discard_backup(backup);
            Ok(installed_proof)
        }
        Err(verify_err) => {
            // Preserve backup on disk without overwriting any concurrent change at
            // destination, and report the exact recovery path.
            let backup_loc = ops.backup_location(&backup);
            ops.preserve_backup(backup);
            Err(TransactionalReplaceError::Unrecovered {
                message: format!(
                    "{verify_err}; recoverable original backup preserved at {backup_loc}"
                ),
                backup_path: Some(backup_loc),
                destination_mutated: true,
            })
        }
    }
}

/// Combine pre-cycle and post-cycle sync dispositions conservatively: an entry
/// is `Include` ONLY when BOTH the pre-cycle snapshot and current disk config
/// include it. Any `Skip` on either side yields `Skip`; `WalkOnly` combined
/// with `Include` or `WalkOnly` yields `WalkOnly`.
pub fn combine_packaged_tree_sync_dispositions(
    pre: PackagedTreeSyncDisposition,
    post: PackagedTreeSyncDisposition,
) -> PackagedTreeSyncDisposition {
    match (pre, post) {
        (PackagedTreeSyncDisposition::Skip, _) | (_, PackagedTreeSyncDisposition::Skip) => {
            PackagedTreeSyncDisposition::Skip
        }
        (PackagedTreeSyncDisposition::WalkOnly, _) | (_, PackagedTreeSyncDisposition::WalkOnly) => {
            PackagedTreeSyncDisposition::WalkOnly
        }
        (PackagedTreeSyncDisposition::Include, PackagedTreeSyncDisposition::Include) => {
            PackagedTreeSyncDisposition::Include
        }
    }
}

/// Conservatively combine an arbitrary sequence of sync dispositions (for
/// example across every `.aeroignore` snapshot observed during incremental
/// planning, execution, full scan, and current disk state).
pub fn combine_packaged_tree_sync_dispositions_iter(
    dispositions: impl IntoIterator<Item = PackagedTreeSyncDisposition>,
) -> PackagedTreeSyncDisposition {
    dispositions.into_iter().fold(
        PackagedTreeSyncDisposition::Include,
        combine_packaged_tree_sync_dispositions,
    )
}

/// Disposition of a relative path inside the sync root when applying Explorer
/// placeholder conversion and in-sync states, mirroring `cloud_service.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackagedTreeSyncDisposition {
    /// Entry participates in sync and may be converted / marked IN_SYNC.
    Include,
    /// Directory is ignored itself (e.g. `.aeroignore` negation rule below it):
    /// descend into children, do NOT convert or mark the directory itself IN_SYNC.
    WalkOnly,
    /// Entry is excluded by `excluded_folders`, `exclude_patterns`, or `.aeroignore`:
    /// do NOT descend, do NOT convert, and NEVER mark IN_SYNC.
    Skip,
}

/// Normalize a sync-root-relative path to `/`-separated form with no leading
/// or trailing `/`.
fn normalize_rel_sync_path(path: &str) -> String {
    path.replace('\\', "/").trim_matches('/').to_string()
}

/// True when `rel_path` equals or lies inside any folder listed in
/// `excluded_folders` (case-insensitive on Windows path segments).
pub fn is_in_excluded_folders(rel_path: &str, excluded_folders: &[String]) -> bool {
    let norm = normalize_rel_sync_path(rel_path);
    if norm.is_empty() {
        return false;
    }
    let norm_lower = norm.to_ascii_lowercase();
    excluded_folders.iter().any(|ef| {
        let ef_norm = normalize_rel_sync_path(ef).to_ascii_lowercase();
        if ef_norm.is_empty() {
            return false;
        }
        norm_lower == ef_norm
            || (norm_lower.len() > ef_norm.len()
                && norm_lower.starts_with(&ef_norm)
                && norm_lower.as_bytes()[ef_norm.len()] == b'/')
    })
}

/// Decide whether a sync-root-relative entry should be included, walked only,
/// or skipped for placeholder conversion and `IN_SYNC` marking.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn packaged_tree_sync_disposition(
    rel_path: &str,
    is_dir: bool,
    excluded_folders: &[String],
    excludes: &crate::sync_exclude::ExcludeMatcher,
    aeroignore: Option<&crate::sync_ignore::AeroIgnore>,
) -> PackagedTreeSyncDisposition {
    let norm = normalize_rel_sync_path(rel_path);
    if norm.is_empty() {
        return PackagedTreeSyncDisposition::Include;
    }
    if crate::sync_exclude::is_packaged_reserved_path(&norm) {
        return PackagedTreeSyncDisposition::Skip;
    }
    if is_in_excluded_folders(&norm, excluded_folders) {
        return PackagedTreeSyncDisposition::Skip;
    }
    match crate::sync_ignore::scan_decision(aeroignore, &norm, is_dir, excludes) {
        crate::sync_ignore::ScanDecision::Keep => PackagedTreeSyncDisposition::Include,
        crate::sync_ignore::ScanDecision::WalkOnly => PackagedTreeSyncDisposition::WalkOnly,
        crate::sync_ignore::ScanDecision::Skip => PackagedTreeSyncDisposition::Skip,
    }
}

/// Evaluate a single relative path against `excluded_folders`,
/// `exclude_patterns`, and `.aeroignore` INCLUDING EVERY ANCESTOR DIRECTORY,
/// replicating `ScanScope::reaches()` + `ScanScope::lists()`:
/// - Any ancestor directory evaluating to `Skip` immediately returns `Skip`.
/// - An ancestor evaluating to `WalkOnly` permits descent for `!` negations.
/// - The target path itself is then evaluated with `is_dir`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn packaged_tree_path_disposition(
    rel_path: &str,
    is_dir: bool,
    excluded_folders: &[String],
    excludes: &crate::sync_exclude::ExcludeMatcher,
    aeroignore: Option<&crate::sync_ignore::AeroIgnore>,
) -> PackagedTreeSyncDisposition {
    let norm = normalize_rel_sync_path(rel_path);
    if norm.is_empty() {
        return PackagedTreeSyncDisposition::Include;
    }
    for (end, _) in norm.match_indices('/') {
        let ancestor = &norm[..end];
        if packaged_tree_sync_disposition(ancestor, true, excluded_folders, excludes, aeroignore)
            == PackagedTreeSyncDisposition::Skip
        {
            return PackagedTreeSyncDisposition::Skip;
        }
    }
    packaged_tree_sync_disposition(&norm, is_dir, excluded_folders, excludes, aeroignore)
}

/// Evaluate [`packaged_tree_path_disposition`] from raw configuration lists and
/// optional `.aeroignore` text so integration tests can pin the full exclusion
/// pipeline (including ancestor hierarchy) without widening module visibility.
pub fn evaluate_packaged_tree_sync_disposition(
    rel_path: &str,
    is_dir: bool,
    excluded_folders: &[String],
    exclude_patterns: &[String],
    aeroignore_content: Option<&str>,
) -> Result<PackagedTreeSyncDisposition, String> {
    let patterns = effective_exclude_patterns(exclude_patterns, true);
    let excludes =
        crate::sync::compile_excludes(&patterns)?.with_packaged_root_desktop_ini_reserved(true);
    let aeroignore = aeroignore_content.and_then(crate::sync_ignore::AeroIgnore::parse);
    Ok(packaged_tree_path_disposition(
        rel_path,
        is_dir,
        excluded_folders,
        &excludes,
        aeroignore.as_ref(),
    ))
}

/// Evaluate a relative path across every active rule set and every observed
/// `.aeroignore` snapshot independently, combining results with conservative
/// precedence (`Skip > WalkOnly > Include`). Empty `rule_sets` fails closed to
/// `Skip`.
pub fn evaluate_combined_packaged_tree_disposition(
    rel_path: &str,
    is_dir: bool,
    rule_sets: &[PackagedExclusionRuleSet],
    aeroignore_snapshots: &[Option<&str>],
) -> Result<PackagedTreeSyncDisposition, String> {
    if rule_sets.is_empty() {
        return Ok(PackagedTreeSyncDisposition::Skip);
    }
    let snapshots: Vec<Option<&str>> = if aeroignore_snapshots.is_empty() {
        vec![None]
    } else {
        aeroignore_snapshots.to_vec()
    };
    let mut dispositions = Vec::with_capacity(rule_sets.len() * snapshots.len());
    for rules in rule_sets {
        for raw in &snapshots {
            dispositions.push(evaluate_packaged_tree_sync_disposition(
                rel_path,
                is_dir,
                &rules.excluded_folders,
                &rules.exclude_patterns,
                *raw,
            )?);
        }
    }
    Ok(combine_packaged_tree_sync_dispositions_iter(dispositions))
}

/// Disposition of a placeholder conversion from its HRESULT.
pub fn convert_hr_disposition(hr: i32) -> ConvertDisposition {
    match hr {
        0 => ConvertDisposition::Converted,
        HRESULT_CLOUD_FILE_INVALID_REQUEST => ConvertDisposition::AlreadyPlaceholder,
        _ => ConvertDisposition::Failed,
    }
}

/// Disposition of a placeholder reversion from its HRESULT.
pub fn revert_hr_disposition(hr: i32) -> RevertDisposition {
    match hr {
        0 => RevertDisposition::Reverted,
        HRESULT_NOT_A_CLOUD_FILE | HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT => {
            RevertDisposition::AlreadyPlain
        }
        _ => RevertDisposition::Failed,
    }
}

/// The NTSTATUS returned when a dehydration is refused by policy.
pub fn dehydrate_refusal_ntstatus() -> i32 {
    NTSTATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED
}

/// True for the reparse tags of the Cloud Files filter: `IO_REPARSE_TAG_CLOUD`
/// and its fifteen variants, which differ only in the bits of
/// `IO_REPARSE_TAG_CLOUD_MASK`. The tags of other filters are neighbours in
/// number (ProjFS is `0x9000001C`), so every other bit must match.
pub fn is_cloud_files_reparse_tag(tag: u32) -> bool {
    const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
    const IO_REPARSE_TAG_CLOUD_MASK: u32 = 0x0000_F000;
    tag & !IO_REPARSE_TAG_CLOUD_MASK == IO_REPARSE_TAG_CLOUD
}

/// True for the `desktop.ini` of the root itself, which carries the icon of the
/// root and is never synced. One in a subfolder is a file of the user, synced
/// like any other.
fn is_root_desktop_ini(relative_path: &str) -> bool {
    relative_path.eq_ignore_ascii_case("desktop.ini")
}

/// True when the entry at `relative_path`, from the root, must be skipped
/// during registration/sync walks: symlinks and foreign reparse points, the
/// `desktop.ini` of the root, and internal download staging/backup sibling
/// artifacts.
pub fn should_skip_tree_entry_for_sync(
    relative_path: &str,
    is_symlink_or_foreign_reparse: bool,
) -> bool {
    let file_name = relative_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(relative_path);
    is_symlink_or_foreign_reparse
        || is_root_desktop_ini(relative_path)
        || is_internal_download_artifact_name(file_name)
}

/// True when the entry at `relative_path`, from the root, must be skipped
/// during Disable / root-move restore walks: symlinks, foreign reparse points,
/// and the `desktop.ini` of the root (handled separately by content-verified
/// removal). Preserved `.aeroftp_bak_*.aerotmp`
/// and `.aeroftp_dl_*.aerotmp` files are intentionally NOT skipped so any
/// cloud placeholder tags on recovery copies are reverted cleanly to plain
/// files before `Unregister`.
pub fn should_skip_tree_entry_for_restore(
    relative_path: &str,
    is_symlink_or_foreign_reparse: bool,
) -> bool {
    is_symlink_or_foreign_reparse || is_root_desktop_ini(relative_path)
}

/// Alias for [`should_skip_tree_entry_for_sync`].
pub fn should_skip_tree_entry(relative_path: &str, is_symlink_or_foreign_reparse: bool) -> bool {
    should_skip_tree_entry_for_sync(relative_path, is_symlink_or_foreign_reparse)
}

/// Calls `visit` for each item under `root`, saying whether `excluded` names it
/// by its path from the root; does not look inside one that it names. Links are
/// never followed. An entry that goes away meanwhile is left out.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn visit_items_with_exclusion(
    root: &Path,
    excluded: impl Fn(&str, &std::fs::Metadata) -> bool,
    stopped: impl Fn() -> bool,
    mut visit: impl FnMut(&Path, &std::fs::Metadata, bool),
) -> std::io::Result<()> {
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if prefix.is_empty() => return Err(e),
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if stopped() {
                return Ok(());
            }
            // The listing's own metadata: nothing is opened, no link followed.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let relative = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let is_excluded = excluded(&relative, &meta);
            visit(&entry.path(), &meta, is_excluded);
            if !is_excluded && meta.is_dir() {
                pending.push((entry.path(), format!("{relative}/")));
            }
        }
    }
    Ok(())
}

/// Identity bytes stored on a placeholder: the normalized relative path as
/// UTF-8 bytes when non-empty and at most 4096 bytes, otherwise
/// `"sha256:"` plus the full 64-char hex SHA-256 of the path (always short
/// and non-empty).
pub fn placeholder_identity_bytes(relative_path: &str) -> Vec<u8> {
    let bytes = relative_path.as_bytes();
    if !bytes.is_empty() && bytes.len() <= 4096 {
        return bytes.to_vec();
    }
    let digest = Sha256::digest(bytes);
    format!("sha256:{}", hex::encode(digest)).into_bytes()
}

/// The exclude patterns actually applied to a scan: the base list unchanged
/// when not packaged, or the base list plus the canonical root `desktop.ini`
/// exclude when packaged unless an existing pattern actually matches root
/// `desktop.ini` when compiled through `ExcludeMatcher`.
pub fn effective_exclude_patterns(base: &[String], packaged: bool) -> Vec<String> {
    let mut patterns = base.to_vec();
    if packaged {
        let already_matches_root_desktop_ini = patterns.iter().any(|p| {
            crate::sync_exclude::ExcludeMatcher::new(&[p.as_str()])
                .is_ok_and(|matcher| matcher.is_excluded("desktop.ini"))
        });
        if !already_matches_root_desktop_ini {
            patterns.push(PACKAGED_ROOT_DESKTOP_INI_EXCLUDE.to_string());
        }
    }
    patterns
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_badge::SyncBadgeState;
    use sha2::{Digest, Sha256};

    const SID: &str = "S-1-5-21-2103407226-3924154894-272949371-1001";
    const HASH: &str = "0123456789abcdef";

    #[test]
    fn constants_match_the_windows_contract() {
        assert_eq!(PACKAGED_SYNC_ROOT_ID_PREFIX, "AeroFTP");
        assert_eq!(PACKAGED_DISPLAY_NAME, "AeroCloud");
        assert_eq!(PACKAGED_PROVIDER_VERSION, "2.0");
        assert_eq!(
            PACKAGED_SYNC_ROOT_CONTEXT,
            &b"aeroftp-msix-aerocloud-v1\0"[..]
        );
        assert_eq!(PACKAGED_DESKTOP_INI_MARKER, "; AeroFTP-AeroCloud-Root-Icon");
        assert_eq!(PACKAGED_ROOT_DESKTOP_INI_EXCLUDE, "/desktop.ini");
        // WinRT enum numeric values (windows = "0.58").
        assert_eq!(HYDRATION_POLICY_ALWAYS_FULL, 3);
        assert_eq!(HYDRATION_POLICY_MODIFIER_NONE, 0);
        assert_eq!(POPULATION_POLICY_ALWAYS_FULL, 2);
        assert_eq!(IN_SYNC_POLICY_DEFAULT, 0);
        assert_eq!(HARDLINK_POLICY_NONE, 0);
        assert_eq!(PROTECTION_MODE_UNKNOWN, 0);
        const { assert!(!ALLOW_PINNING) };
        // Cloud Filter provider status values.
        assert_eq!(PROVIDER_STATUS_DISCONNECTED, 0x0000_0000);
        assert_eq!(PROVIDER_STATUS_IDLE, 0x0000_0001);
        assert_eq!(PROVIDER_STATUS_SYNC_INCREMENTAL, 0x0000_0010);
        assert_eq!(PROVIDER_STATUS_SYNC_FULL, 0x0000_0020);
        assert_eq!(PROVIDER_STATUS_TERMINATED, 0xC000_0001);
        assert_eq!(PROVIDER_STATUS_ERROR, 0xC000_0002);
        // HRESULT / NTSTATUS bit patterns.
        assert_eq!(HRESULT_NOT_A_CLOUD_FILE, 0x8007_0178_u32 as i32);
        assert_eq!(HRESULT_CLOUD_FILE_INVALID_REQUEST, 0x8007_017C_u32 as i32);
        assert_eq!(
            HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT,
            0x8007_0186_u32 as i32
        );
        assert_eq!(HRESULT_CLOUD_FILE_ACCESS_DENIED, 0x8007_018B_u32 as i32);
        assert_eq!(
            NTSTATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED,
            0xC000_CF20_u32 as i32
        );
    }

    #[test]
    fn packaged_policies_are_strict_always_full() {
        let spec = packaged_sync_root_policies();
        assert_eq!(
            spec,
            PackagedSyncRootPolicySpec {
                hydration_policy: HYDRATION_POLICY_ALWAYS_FULL,
                hydration_policy_modifier: HYDRATION_POLICY_MODIFIER_NONE,
                population_policy: POPULATION_POLICY_ALWAYS_FULL,
                in_sync_policy: IN_SYNC_POLICY_DEFAULT,
                hardlink_policy: HARDLINK_POLICY_NONE,
                protection_mode: PROTECTION_MODE_UNKNOWN,
                allow_pinning: false,
                show_siblings_as_group: false,
            }
        );
        // Crucially no auto-dehydration and no pinning.
        assert_eq!(spec.hydration_policy_modifier, 0);
        assert!(!spec.allow_pinning);
        assert!(!spec.show_siblings_as_group);
    }

    #[test]
    fn profile_hash_prefers_id_then_name_then_path() {
        let by_id = packaged_profile_hash(Some("srv_123"), "My Server", "C:\\sync");
        let by_name = packaged_profile_hash(None, "My Server", "C:\\sync");
        let by_path = packaged_profile_hash(None, "", "C:\\sync");
        assert_ne!(by_id, by_name);
        assert_ne!(by_name, by_path);
        assert_ne!(by_id, by_path);

        // The id wins even when a name and a folder are present.
        assert_eq!(
            by_id,
            packaged_profile_hash(Some("srv_123"), "Other Name", "D:\\other")
        );
        // Blank or whitespace-only ids fall through to the name.
        assert_eq!(
            by_name,
            packaged_profile_hash(Some("   "), "My Server", "D:\\other")
        );
        assert_eq!(
            by_name,
            packaged_profile_hash(Some(""), "My Server", "D:\\other")
        );
        // A blank name falls through to the folder.
        assert_eq!(by_path, packaged_profile_hash(None, "   ", "C:\\sync"));
    }

    #[test]
    fn profile_hash_is_16_lowercase_hex_of_the_prefixed_identifier() {
        let expected_id = hex::encode(Sha256::digest(b"id:srv_123"));
        assert_eq!(
            packaged_profile_hash(Some("srv_123"), "", ""),
            &expected_id[..16]
        );
        let expected_name = hex::encode(Sha256::digest(b"name:My Server"));
        assert_eq!(
            packaged_profile_hash(None, "My Server", ""),
            &expected_name[..16]
        );

        // Id and name are trimmed before hashing.
        assert_eq!(
            packaged_profile_hash(Some("  srv_123  "), "", ""),
            packaged_profile_hash(Some("srv_123"), "", "")
        );
        assert_eq!(
            packaged_profile_hash(None, "  My Server  ", ""),
            packaged_profile_hash(None, "My Server", "")
        );

        // The output is 16 lowercase hex chars and deterministic.
        let hash = packaged_profile_hash(Some("srv_123"), "", "");
        assert_eq!(hash.len(), 16);
        assert!(hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(hash, packaged_profile_hash(Some("srv_123"), "", ""));
    }

    #[test]
    fn profile_hash_normalizes_the_folder_fallback() {
        // ASCII lowercase, forward slashes become backslashes, trailing
        // backslash stripped, all under the "path:" prefix.
        let expected = hex::encode(Sha256::digest(b"path:c:\\users\\demo\\aerocloud"));
        assert_eq!(
            packaged_profile_hash(None, "", "C:/Users/Demo/AeroCloud/"),
            &expected[..16]
        );
        assert_eq!(
            packaged_profile_hash(None, "", "c:\\users\\demo\\aerocloud"),
            &expected[..16]
        );
        assert_eq!(
            packaged_profile_hash(None, "", "  C:\\Users\\Demo\\AeroCloud\\  "),
            &expected[..16]
        );
    }

    #[test]
    fn sync_root_id_roundtrips_valid_input() {
        let id = packaged_sync_root_id(SID, HASH).unwrap();
        assert_eq!(id, format!("AeroFTP!{SID}!{HASH}"));
        assert!(is_packaged_sync_root_id_ours(&id, None));
        assert!(is_packaged_sync_root_id_ours(&id, Some(SID)));
    }

    #[test]
    fn sync_root_id_rejects_invalid_sids() {
        assert!(packaged_sync_root_id("", HASH).is_err());
        assert!(packaged_sync_root_id("1-5-21", HASH).is_err());
        assert!(packaged_sync_root_id("s-1-5-21", HASH).is_err());
        assert!(packaged_sync_root_id("S-1-5-AB", HASH).is_err());
        assert!(packaged_sync_root_id("S-1-5-21 ", HASH).is_err());
        assert!(packaged_sync_root_id("S-1-5-21\t", HASH).is_err());
        let too_long = format!("S-1-{}", "1".repeat(125));
        assert_eq!(too_long.len(), 129);
        assert!(packaged_sync_root_id(&too_long, HASH).is_err());
        // Exactly 128 chars with valid S-<rev>-<authority> shape is accepted.
        let max_len = format!("S-1-{}", "1".repeat(124));
        assert_eq!(max_len.len(), 128);
        assert!(packaged_sync_root_id(&max_len, HASH).is_ok());
        // Malformed SIDs are rejected.
        assert!(packaged_sync_root_id("S-", HASH).is_err());
        assert!(packaged_sync_root_id("S-1", HASH).is_err());
        assert!(packaged_sync_root_id("S-1-S-5", HASH).is_err());
        assert!(packaged_sync_root_id("S-1--5", HASH).is_err());
        assert!(packaged_sync_root_id("S-1-5-", HASH).is_err());
    }

    #[test]
    fn sync_root_id_rejects_invalid_hashes() {
        assert!(packaged_sync_root_id(SID, "").is_err());
        assert!(packaged_sync_root_id(SID, "0123456789abcde").is_err());
        assert!(packaged_sync_root_id(SID, "0123456789abcdef0").is_err());
        assert!(packaged_sync_root_id(SID, "0123456789ABCDEF").is_err());
        assert!(packaged_sync_root_id(SID, "0123456789abcdeg").is_err());
        assert!(packaged_sync_root_id(SID, "0123456789abcde ").is_err());
    }

    #[test]
    fn ownership_check_validates_every_segment() {
        let id = format!("AeroFTP!{SID}!{HASH}");
        assert!(is_packaged_sync_root_id_ours(&id, None));
        assert!(is_packaged_sync_root_id_ours(&id, Some(SID)));
        // A different expected SID means the root belongs to another user.
        assert!(!is_packaged_sync_root_id_ours(&id, Some("S-1-5-18")));

        // Wrong prefix.
        assert!(!is_packaged_sync_root_id_ours(
            &format!("Other!{SID}!{HASH}"),
            None
        ));
        // Not exactly three segments.
        assert!(!is_packaged_sync_root_id_ours(
            &format!("AeroFTP!{SID}"),
            None
        ));
        assert!(!is_packaged_sync_root_id_ours(
            &format!("AeroFTP!{SID}!{HASH}!extra"),
            None
        ));
        assert!(!is_packaged_sync_root_id_ours("", None));
        // Invalid SID segment.
        assert!(!is_packaged_sync_root_id_ours(
            &format!("AeroFTP!not-a-sid!{HASH}"),
            None
        ));
        assert!(!is_packaged_sync_root_id_ours(
            &format!("AeroFTP!S-1-5-21x!{HASH}"),
            None
        ));
        // Invalid hash segment: wrong length, uppercase, non-hex.
        assert!(!is_packaged_sync_root_id_ours(
            &format!("AeroFTP!{SID}!short"),
            None
        ));
        assert!(!is_packaged_sync_root_id_ours(
            &format!("AeroFTP!{SID}!0123456789ABCDEF"),
            None
        ));
        assert!(!is_packaged_sync_root_id_ours(
            &format!("AeroFTP!{SID}!0123456789abcdeg"),
            None
        ));
    }

    #[test]
    fn context_match_requires_the_exact_blob() {
        assert!(packaged_context_matches(PACKAGED_SYNC_ROOT_CONTEXT));
        assert!(packaged_context_matches(b"aeroftp-msix-aerocloud-v1\0"));
        assert!(!packaged_context_matches(b""));
        assert!(!packaged_context_matches(b"aeroftp-msix-aerocloud-v1"));
        assert!(!packaged_context_matches(b"aeroftp-msix-aerocloud-v2\0"));
        // The unpackaged legacy blob must never match.
        assert!(!packaged_context_matches(
            b"aeroftp-aerocloud-sync-root-v1\0"
        ));
    }

    #[test]
    fn classification_never_touches_foreign_or_ambiguous_roots() {
        let id = format!("AeroFTP!{SID}!{HASH}");
        let foreign_id = format!("AeroFTP!S-1-5-18!{HASH}");
        let ctx = PACKAGED_SYNC_ROOT_CONTEXT;

        // Matching context blob with our id.
        assert_eq!(
            classify_packaged_root(Some(&id), ctx, Some(SID)),
            PackagedRootOwnership::Ours
        );
        assert_eq!(
            classify_packaged_root(Some(&id), ctx, None),
            PackagedRootOwnership::Ours
        );
        // Context matches but the id belongs to another SID: never touch.
        assert_eq!(
            classify_packaged_root(Some(&foreign_id), ctx, Some(SID)),
            PackagedRootOwnership::Foreign
        );
        assert_eq!(
            classify_packaged_root(Some("garbage"), ctx, None),
            PackagedRootOwnership::Foreign
        );
        // Context matches and no id was returned (queried by path): the
        // context blob alone identifies our root.
        assert_eq!(
            classify_packaged_root(None, ctx, Some(SID)),
            PackagedRootOwnership::Ours
        );

        // No matching context blob.
        // Our id with an empty context stays ambiguous: never assume
        // ownership on the id prefix alone.
        assert_eq!(
            classify_packaged_root(Some(&id), b"", Some(SID)),
            PackagedRootOwnership::Ambiguous
        );
        // Our id with a foreign context blob is foreign.
        assert_eq!(
            classify_packaged_root(Some(&id), b"other-context\0", Some(SID)),
            PackagedRootOwnership::Foreign
        );
        // A foreign id is foreign regardless of the context.
        assert_eq!(
            classify_packaged_root(Some(&foreign_id), b"", Some(SID)),
            PackagedRootOwnership::Foreign
        );
        assert_eq!(
            classify_packaged_root(Some(&foreign_id), b"other-context\0", Some(SID)),
            PackagedRootOwnership::Foreign
        );
        // No id at all: a non-empty foreign context is foreign, an empty
        // context with no id is ambiguous.
        assert_eq!(
            classify_packaged_root(None, b"other-context\0", Some(SID)),
            PackagedRootOwnership::Foreign
        );
        assert_eq!(
            classify_packaged_root(None, b"", Some(SID)),
            PackagedRootOwnership::Ambiguous
        );
    }

    #[test]
    fn icon_resource_rejects_empty_and_control_chars() {
        assert_eq!(
            root_icon_resource("C:\\Program Files\\AeroFTP\\AeroFTP.exe").unwrap(),
            "C:\\Program Files\\AeroFTP\\AeroFTP.exe,0"
        );
        assert!(root_icon_resource("").is_err());
        assert!(root_icon_resource("C:\\a\rb").is_err());
        assert!(root_icon_resource("C:\\a\nb").is_err());
        assert!(root_icon_resource("C:\\a\0b").is_err());
    }

    #[test]
    fn desktop_ini_roundtrips_through_our_marker() {
        let icon = root_icon_resource("C:\\AeroFTP\\AeroFTP.exe").unwrap();
        let content = build_desktop_ini(&icon).unwrap();
        assert_eq!(
            content,
            "[.ShellClassInfo]\r\nIconResource=C:\\AeroFTP\\AeroFTP.exe,0\r\n; AeroFTP-AeroCloud-Root-Icon\r\n"
        );
        assert!(is_our_desktop_ini(&content));

        assert!(build_desktop_ini("").is_err());
        assert!(build_desktop_ini("a\rb").is_err());
        assert!(build_desktop_ini("a\nb").is_err());
        assert!(build_desktop_ini("a\0b").is_err());
    }

    #[test]
    fn desktop_ini_detection_requires_all_three_markers() {
        let ours =
            build_desktop_ini(&root_icon_resource("C:\\AeroFTP\\AeroFTP.exe").unwrap()).unwrap();
        assert!(is_our_desktop_ini(&ours));

        // Case variations of the section and the key are still ours.
        let mixed = "[.shellclassinfo]\r\niconresource=C:\\AeroFTP\\AeroFTP.exe,0\r\n; AeroFTP-AeroCloud-Root-Icon\r\n";
        assert!(is_our_desktop_ini(mixed));
        // LF-only line endings are recognized too.
        let lf = "[.ShellClassInfo]\nIconResource=C:\\AeroFTP\\AeroFTP.exe,0\n; AeroFTP-AeroCloud-Root-Icon\n";
        assert!(is_our_desktop_ini(lf));

        // Missing the marker line: not ours, never touch.
        let no_marker = "[.ShellClassInfo]\r\nIconResource=C:\\Other\\app.exe,0\r\n";
        assert!(!is_our_desktop_ini(no_marker));
        // Missing the section header.
        let no_section =
            "IconResource=C:\\AeroFTP\\AeroFTP.exe,0\r\n; AeroFTP-AeroCloud-Root-Icon\r\n";
        assert!(!is_our_desktop_ini(no_section));
        // Missing the IconResource line.
        let no_icon = "[.ShellClassInfo]\r\n; AeroFTP-AeroCloud-Root-Icon\r\n";
        assert!(!is_our_desktop_ini(no_icon));
        // An arbitrary user desktop.ini is never ours.
        let user = "[.ShellClassInfo]\r\nIconResource=C:\\Windows\\system32\\shell32.dll,3\r\n";
        assert!(!is_our_desktop_ini(user));
        assert!(!is_our_desktop_ini(""));
        // The marker must be its own line, not a substring of another line.
        let embedded = "[.ShellClassInfo]\r\nIconResource=x,0 ; AeroFTP-AeroCloud-Root-Icon\r\n";
        assert!(!is_our_desktop_ini(embedded));
    }

    #[test]
    fn provider_status_crash_detection_is_terminated_only() {
        assert!(provider_status_indicates_crash(PROVIDER_STATUS_TERMINATED));
        assert!(!provider_status_indicates_crash(PROVIDER_STATUS_IDLE));
        assert!(!provider_status_indicates_crash(PROVIDER_STATUS_ERROR));
        assert!(!provider_status_indicates_crash(
            PROVIDER_STATUS_DISCONNECTED
        ));
        assert!(!provider_status_indicates_crash(PROVIDER_STATUS_SYNC_FULL));
        assert!(!provider_status_indicates_crash(
            PROVIDER_STATUS_SYNC_INCREMENTAL
        ));
        assert!(!provider_status_indicates_crash(0xC000_0001 | 0x0000_0010));
    }

    /// The topmost excluded items are named and nothing inside them; what is
    /// synced is walked through and named as such.
    #[test]
    fn excluded_items_are_found_at_any_depth_and_not_entered() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["docs/cache/deep", ".aeroversions/docs"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in [
            ".aeroignore",
            "desktop.ini",
            "kept.txt",
            "docs/kept.txt",
            "docs/draft.tmp",
            "docs/desktop.ini",
            "docs/cache/deep/a.tmp",
            ".aeroversions/docs/kept.txt",
        ] {
            std::fs::write(root.join(file), b"x").unwrap();
        }
        let patterns = [".aeroignore", ".aeroversions", "*.tmp", "cache"].map(String::from);
        let excludes = crate::sync::compile_excludes(&patterns).unwrap();
        let found = |stop_after: usize| {
            let asked = std::cell::Cell::new(0);
            let (mut found, mut synced) = (Vec::new(), Vec::new());
            visit_items_with_exclusion(
                root,
                |relative, meta| {
                    should_skip_tree_entry_for_sync(relative, false)
                        || packaged_tree_sync_disposition(
                            relative,
                            meta.is_dir(),
                            &[],
                            &excludes,
                            None,
                        ) == PackagedTreeSyncDisposition::Skip
                },
                || asked.replace(asked.get() + 1) == stop_after,
                |path, _, is_excluded| {
                    let path = path.strip_prefix(root).unwrap().to_path_buf();
                    if is_excluded {
                        found.push(path);
                    } else {
                        synced.push(path);
                    }
                },
            )
            .unwrap();
            found.sort();
            synced.sort();
            (found, synced)
        };
        let (excluded, synced) = found(usize::MAX);
        assert_eq!(
            excluded,
            [
                ".aeroignore",
                ".aeroversions",
                "desktop.ini",
                "docs/cache",
                "docs/draft.tmp"
            ]
            .map(std::path::PathBuf::from)
        );
        assert_eq!(
            synced,
            ["docs", "docs/desktop.ini", "docs/kept.txt", "kept.txt"].map(std::path::PathBuf::from)
        );
        assert_eq!(found(0), (vec![], vec![]), "a stop ends the walk");
    }

    #[test]
    fn badge_states_map_to_provider_statuses() {
        assert_eq!(
            provider_status_for_badge_state(SyncBadgeState::Synced),
            PROVIDER_STATUS_IDLE
        );
        assert_eq!(
            provider_status_for_badge_state(SyncBadgeState::Ignored),
            PROVIDER_STATUS_IDLE
        );
        assert_eq!(
            provider_status_for_badge_state(SyncBadgeState::Syncing),
            PROVIDER_STATUS_IDLE
        );
        assert_eq!(
            provider_status_for_badge_state(SyncBadgeState::New),
            PROVIDER_STATUS_IDLE
        );
        assert_eq!(
            provider_status_for_badge_state(SyncBadgeState::Error),
            PROVIDER_STATUS_ERROR
        );
        assert_eq!(
            provider_status_for_badge_state(SyncBadgeState::Conflict),
            PROVIDER_STATUS_ERROR
        );
    }

    #[test]
    fn startup_recovery_actions_follow_the_policy_table() {
        use StartupRecoveryAction as Recovery;
        // Disabled: the root is an orphan and must be unregistered, whatever
        // the provider status says.
        assert_eq!(
            startup_recovery_action(false, false, true, None),
            Recovery::UnregisterOrphan
        );
        assert_eq!(
            startup_recovery_action(false, false, true, Some(PROVIDER_STATUS_TERMINATED)),
            Recovery::UnregisterOrphan
        );
        assert_eq!(
            startup_recovery_action(false, true, false, Some(PROVIDER_STATUS_IDLE)),
            Recovery::UnregisterOrphan
        );
        // Enabled with a stale terminated status: paused or not syncing on
        // startup only clears the status, otherwise reconnect and rescan.
        assert_eq!(
            startup_recovery_action(true, true, true, Some(PROVIDER_STATUS_TERMINATED)),
            Recovery::ClearStaleTerminatedStatus
        );
        assert_eq!(
            startup_recovery_action(true, false, false, Some(PROVIDER_STATUS_TERMINATED)),
            Recovery::ClearStaleTerminatedStatus
        );
        assert_eq!(
            startup_recovery_action(true, true, false, Some(PROVIDER_STATUS_TERMINATED)),
            Recovery::ClearStaleTerminatedStatus
        );
        assert_eq!(
            startup_recovery_action(true, false, true, Some(PROVIDER_STATUS_TERMINATED)),
            Recovery::ReconnectAndRescan
        );
        // Enabled without a crash status: nothing to recover.
        assert_eq!(
            startup_recovery_action(true, false, true, None),
            Recovery::None
        );
        assert_eq!(
            startup_recovery_action(true, false, true, Some(PROVIDER_STATUS_IDLE)),
            Recovery::None
        );
        assert_eq!(
            startup_recovery_action(true, false, true, Some(PROVIDER_STATUS_ERROR)),
            Recovery::None
        );
        assert_eq!(
            startup_recovery_action(true, true, false, None),
            Recovery::None
        );
    }

    #[test]
    fn convert_and_revert_dispositions_map_hr_results() {
        assert_eq!(convert_hr_disposition(0), ConvertDisposition::Converted);
        assert_eq!(
            convert_hr_disposition(HRESULT_CLOUD_FILE_INVALID_REQUEST),
            ConvertDisposition::AlreadyPlaceholder
        );
        assert_eq!(
            convert_hr_disposition(HRESULT_NOT_A_CLOUD_FILE),
            ConvertDisposition::Failed
        );
        assert_eq!(
            convert_hr_disposition(HRESULT_CLOUD_FILE_ACCESS_DENIED),
            ConvertDisposition::Failed
        );
        assert_eq!(convert_hr_disposition(-1), ConvertDisposition::Failed);

        assert_eq!(revert_hr_disposition(0), RevertDisposition::Reverted);
        assert_eq!(
            revert_hr_disposition(HRESULT_NOT_A_CLOUD_FILE),
            RevertDisposition::AlreadyPlain
        );
        assert_eq!(
            revert_hr_disposition(HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT),
            RevertDisposition::AlreadyPlain
        );
        assert_eq!(
            revert_hr_disposition(HRESULT_CLOUD_FILE_INVALID_REQUEST),
            RevertDisposition::Failed
        );
        assert_eq!(revert_hr_disposition(-1), RevertDisposition::Failed);
    }

    #[test]
    fn dehydrate_refusal_returns_the_ntstatus() {
        assert_eq!(
            dehydrate_refusal_ntstatus(),
            NTSTATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED
        );
        assert_eq!(dehydrate_refusal_ntstatus(), 0xC000_CF20_u32 as i32);
    }

    /// A `desktop.ini` in a subfolder is synced, so both walks must see it: the
    /// first to mark it, the second to give it back as a plain file.
    #[test]
    fn only_the_desktop_ini_of_the_root_is_skipped() {
        for nested in [
            "photos/desktop.ini",
            "photos\\Desktop.ini",
            "a/b/DESKTOP.INI",
        ] {
            assert!(!should_skip_tree_entry_for_sync(nested, false), "{nested}");
            assert!(
                !should_skip_tree_entry_for_restore(nested, false),
                "{nested}"
            );
        }
        assert!(should_skip_tree_entry_for_sync("desktop.ini", false));
        assert!(should_skip_tree_entry_for_restore("Desktop.ini", false));
        for artifact in ["photos/.aeroftp_dl_1.aerotmp", "a\\.aeroftp_bak_1.aerotmp"] {
            assert!(
                should_skip_tree_entry_for_sync(artifact, false),
                "{artifact}"
            );
        }
    }

    #[test]
    fn only_cloud_files_tags_are_cloud_placeholders() {
        for variant in 0..16u32 {
            assert!(is_cloud_files_reparse_tag(0x9000_001A | variant << 12));
        }
        for (other, tag) in [
            ("projfs", 0x9000_001C_u32),
            ("projfs tombstone", 0xA000_0022),
            ("wci", 0x8000_0018),
            ("wci 1", 0x9000_1018),
            ("wci link", 0xA000_0027),
            ("onedrive", 0x8000_0021),
            ("symlink", 0xA000_000C),
            ("mount point", 0xA000_0003),
        ] {
            assert!(!is_cloud_files_reparse_tag(tag), "{other}");
        }
    }

    #[test]
    fn tree_entries_skip_symlinks_and_desktop_ini() {
        assert!(should_skip_tree_entry("file.txt", true));
        assert!(should_skip_tree_entry("desktop.ini", false));
        assert!(should_skip_tree_entry("Desktop.INI", false));
        assert!(should_skip_tree_entry("DESKTOP.INI", false));
        assert!(!should_skip_tree_entry("file.txt", false));
        assert!(!should_skip_tree_entry("desktop.ini.bak", false));
        assert!(!should_skip_tree_entry("my-desktop.ini", false));
    }

    #[test]
    fn placeholder_identity_uses_raw_bytes_when_short() {
        assert_eq!(
            placeholder_identity_bytes("docs/report.pdf"),
            b"docs/report.pdf".to_vec()
        );
        assert_eq!(placeholder_identity_bytes("a"), b"a".to_vec());
        // Exactly 4096 bytes still fits raw.
        let path_4096 = "x".repeat(4096);
        assert_eq!(placeholder_identity_bytes(&path_4096), path_4096.as_bytes());
    }

    #[test]
    fn placeholder_identity_hashes_empty_and_long_paths() {
        // Empty path: SHA-256 of the empty string, a well-known vector.
        assert_eq!(
            placeholder_identity_bytes(""),
            b"sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_vec()
        );
        // Over 4096 bytes: hashed form, always short and non-empty.
        let long = "y".repeat(4097);
        let identity = placeholder_identity_bytes(&long);
        assert!(!identity.is_empty());
        assert!(identity.len() <= 4096);
        let text = std::str::from_utf8(&identity).unwrap();
        assert!(text.starts_with("sha256:"));
        assert_eq!(text.len(), "sha256:".len() + 64);
        assert!(text["sha256:".len()..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        // The hash is the SHA-256 of the path bytes.
        let expected = format!("sha256:{}", hex::encode(Sha256::digest(long.as_bytes())));
        assert_eq!(text, expected);
    }

    #[test]
    fn exclude_patterns_gain_the_desktop_ini_entry_only_when_packaged() {
        let base = vec!["*.tmp".to_string(), "/thumbs.db".to_string()];
        // Not packaged: the base list passes through untouched.
        assert_eq!(effective_exclude_patterns(&base, false), base);
        assert!(effective_exclude_patterns(&[], false).is_empty());

        // Packaged: the root desktop.ini exclude is appended once.
        let packaged = effective_exclude_patterns(&base, true);
        assert_eq!(packaged.len(), 3);
        assert_eq!(&packaged[..2], &base[..]);
        assert_eq!(packaged[2], PACKAGED_ROOT_DESKTOP_INI_EXCLUDE);

        // Already present as an effective pattern (any case): not duplicated.
        let with_entry = vec!["/Desktop.ini".to_string()];
        assert_eq!(effective_exclude_patterns(&with_entry, true), with_entry);
        // Whitespace-padded entry does NOT match `desktop.ini` in ExcludeMatcher,
        // so canonical `/desktop.ini` MUST be appended and compiled matcher must
        // exclude root `desktop.ini` while keeping `sub/desktop.ini`.
        let with_spaces = vec!["  /desktop.ini  ".to_string()];
        let effective_spaced = effective_exclude_patterns(&with_spaces, true);
        assert_eq!(
            effective_spaced,
            vec![
                "  /desktop.ini  ".to_string(),
                PACKAGED_ROOT_DESKTOP_INI_EXCLUDE.to_string()
            ]
        );
        let matcher = crate::sync_exclude::ExcludeMatcher::new(&effective_spaced).unwrap();
        assert!(matcher.is_excluded("desktop.ini"));
        assert!(matcher.is_excluded("DESKTOP.INI"));
        assert!(!matcher.is_excluded("sub/desktop.ini"));

        // An empty base still gains the entry when packaged.
        assert_eq!(
            effective_exclude_patterns(&[], true),
            vec![PACKAGED_ROOT_DESKTOP_INI_EXCLUDE.to_string()]
        );
    }

    #[test]
    fn scan_decision_reserves_packaged_root_desktop_ini_before_aeroignore_negations() {
        use crate::sync_exclude::ExcludeMatcher;
        use crate::sync_ignore::{scan_decision, AeroIgnore, ScanDecision};

        let packaged = ExcludeMatcher::new(&effective_exclude_patterns(&[], true))
            .unwrap()
            .with_packaged_root_desktop_ini_reserved(true);
        let unpackaged = ExcludeMatcher::new(&effective_exclude_patterns(&[], false)).unwrap();

        for neg in ["!*\n", "!desktop.ini\n", "!DESKTOP.INI\n", "*\n!*\n"] {
            let rules = AeroIgnore::parse(neg).unwrap();
            assert_eq!(
                scan_decision(Some(&rules), "desktop.ini", false, &packaged),
                ScanDecision::Skip
            );
            assert_eq!(
                scan_decision(Some(&rules), "DESKTOP.INI", false, &packaged),
                ScanDecision::Skip
            );
            assert_eq!(
                scan_decision(Some(&rules), "sub/desktop.ini", false, &packaged),
                ScanDecision::Keep
            );
            assert_eq!(
                scan_decision(Some(&rules), "desktop.ini", false, &unpackaged),
                ScanDecision::Keep
            );
        }
    }
}
