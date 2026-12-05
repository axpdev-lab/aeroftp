//! Windows Cloud Filter API integration for Explorer sync badges.
//!
//! Uses `CfSetInSyncState` to show native sync status icons in Explorer
//! (green checkmark for synced, sync arrows for pending) without requiring
//! a COM Shell Icon Overlay DLL.
//!
//! Badge-only policy and ownership rules live in `cloud_filter_policy.rs`
//! (tracker row 237 on tracker issue 1626): population `ALWAYS_FULL` with
//! on-demand population disabled, a fixed provider GUID plus a stored
//! `SyncRootIdentity`, and an ownership + exact-root check before any
//! unregister, so foreign or ancestor roots are never touched.
//!
//! Query, guard and mutation sequences are serialized through `OPS_LOCK`,
//! because startup heal, Disable and a root change can race.
//!
//! All functions in this module are Windows-only (`#[cfg(windows)]` module).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, RwLock};
use tracing::{info, warn};
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::CloudFilters::{
    CfGetSyncRootInfoByPath, CfRegisterSyncRoot, CfSetInSyncState, CfUnregisterSyncRoot,
    CF_HYDRATION_POLICY, CF_HYDRATION_POLICY_MODIFIER, CF_HYDRATION_POLICY_PRIMARY,
    CF_INSYNC_POLICY, CF_IN_SYNC_STATE_IN_SYNC, CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_POPULATION_POLICY,
    CF_POPULATION_POLICY_MODIFIER, CF_POPULATION_POLICY_PRIMARY, CF_REGISTER_FLAGS,
    CF_SET_IN_SYNC_FLAGS, CF_SYNC_POLICIES, CF_SYNC_REGISTRATION, CF_SYNC_ROOT_INFO_STANDARD,
    CF_SYNC_ROOT_STANDARD_INFO,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use crate::cloud_config::SyncRootEntry;
use crate::cloud_filter_policy::{
    badge_only_population_policy, badge_only_register_flags, classify_root, exclusion_verdict,
    heal_entry_action, path_is_the_root_itself, retain_after_api, DirIdentity, ExclusionVerdict,
    HealAction, RootOwnership, PROVIDER_ID_U128, PROVIDER_VERSION, SYNC_ROOT_IDENTITY,
};
use crate::sync_badge::SyncBadgeState;

/// Track registered roots so we can clean up on exit
static REGISTERED_ROOTS: LazyLock<RwLock<Vec<PathBuf>>> = LazyLock::new(|| RwLock::new(Vec::new()));

/// Serializes query/guard/mutation sequences against startup heal, Disable
/// and root changes.
static OPS_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Documented maximum size of a sync-root identity blob.
const MAX_SYNC_ROOT_IDENTITY: u32 = 64 * 1024;

/// Register a directory as a Cloud Filter sync root.
/// This enables Explorer to show native sync status badges for files under this path.
///
/// Idempotent and ownership-guarded: a verified new AeroFTP root at the exact
/// path is updated in place; a verified legacy root (name+version, empty
/// identity) is unregistered and re-registered fresh so the new policy and
/// attributes apply; a foreign or ambiguous root is never touched.
pub fn register_cloud_sync_root(path: &Path, display_name: &str) -> Result<(), String> {
    let _guard = OPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    // Persist the candidate before the API call, in the same serialized
    // boundary: if the sidecar write fails, the root is not registered.
    // Record the volume GUID too, so a later heal can tell a deleted folder
    // on the same volume apart from a drive letter reused by another volume.
    let volume_guid = volume_guid_of_dir(path);
    crate::cloud_config::note_registered_sync_root_locked(path, volume_guid)?;

    let existing = query_sync_root_by_path(path)?;
    let (existing_owned, existing_legacy, existing_exact) = match &existing {
        None => (false, false, false),
        Some(info) => {
            let ownership = classify_root(
                Some(info.provider_name.as_str()),
                Some(info.provider_version.as_str()),
                &info.identity,
            );
            let exact = path_file_id(path)
                .map(|id| path_is_the_root_itself(info.root_file_id, id))
                .unwrap_or(false);
            let legacy = ownership == RootOwnership::Ours && info.identity.is_empty();
            (ownership == RootOwnership::Ours, legacy, exact)
        }
    };

    if let Some(info) = &existing {
        match classify_root(
            Some(info.provider_name.as_str()),
            Some(info.provider_version.as_str()),
            &info.identity,
        ) {
            RootOwnership::Foreign => {
                return Err(format!(
                    "a sync root at {:?} belongs to another provider: not registering over it",
                    path
                ));
            }
            RootOwnership::Ambiguous => {
                return Err(format!(
                    "a sync root at {:?} has ambiguous ownership: not registering over it",
                    path
                ));
            }
            RootOwnership::Ours => {
                if existing_legacy && existing_exact {
                    // Legacy FULL-policy root: unregister then register fresh,
                    // so the new policy applies and the placeholder attributes
                    // are cleared (tracker row 237).
                    unregister_cloud_sync_root_inner(path)?;
                } else if !existing_exact {
                    return Err(format!(
                        "path lookup for {:?} returned an ancestor root: not registering",
                        path
                    ));
                }
            }
        }
    }

    let path_str = path.to_str().ok_or("Invalid UTF-8 in path")?;
    let h_path = HSTRING::from(path_str);
    let h_name = HSTRING::from(display_name);
    let h_version = HSTRING::from(PROVIDER_VERSION);

    // UPDATE is allowed only on a verified new AeroFTP root at the exact path.
    let flags = if existing_owned && !existing_legacy && existing_exact {
        CF_REGISTER_FLAGS(badge_only_register_flags(true))
    } else {
        CF_REGISTER_FLAGS(badge_only_register_flags(false))
    };

    let registration = CF_SYNC_REGISTRATION {
        StructSize: std::mem::size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: PCWSTR(h_name.as_wide().as_ptr()),
        ProviderVersion: PCWSTR(h_version.as_wide().as_ptr()),
        SyncRootIdentity: SYNC_ROOT_IDENTITY.as_ptr() as *const core::ffi::c_void,
        SyncRootIdentityLength: SYNC_ROOT_IDENTITY.len() as u32,
        ProviderId: GUID::from_u128(PROVIDER_ID_U128),
        ..Default::default()
    };

    let policies = CF_SYNC_POLICIES {
        StructSize: std::mem::size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY {
            Primary: CF_HYDRATION_POLICY_PRIMARY(0x0002), // FULL: content is local, synced by the app
            Modifier: CF_HYDRATION_POLICY_MODIFIER(0),
        },
        Population: CF_POPULATION_POLICY {
            Primary: CF_POPULATION_POLICY_PRIMARY(badge_only_population_policy()),
            Modifier: CF_POPULATION_POLICY_MODIFIER(0),
        },
        InSync: CF_INSYNC_POLICY(0x0001), // CF_INSYNC_POLICY_TRACK_FILE_CREATION_TIME
        ..Default::default()
    };

    unsafe {
        CfRegisterSyncRoot(&h_path, &registration, &policies, flags)
            .map_err(|e| format!("CfRegisterSyncRoot failed: {}", e))?;
    }

    // Track this root (recover from poisoned lock: audit fix GB2-012)
    {
        let mut roots = REGISTERED_ROOTS.write().unwrap_or_else(|p| p.into_inner());
        if !roots.contains(&path.to_path_buf()) {
            roots.push(path.to_path_buf());
        }
    }

    info!("Registered Cloud Filter sync root: {:?}", path);
    Ok(())
}

/// Unregister a Cloud Filter sync root (no ownership check: internal use).
fn unregister_cloud_sync_root_inner(path: &Path) -> Result<(), String> {
    let path_str = path.to_str().ok_or("Invalid UTF-8 in path")?;
    let h_path = HSTRING::from(path_str);

    unsafe {
        CfUnregisterSyncRoot(&h_path).map_err(|e| format!("CfUnregisterSyncRoot failed: {}", e))?;
    }

    {
        let mut roots = REGISTERED_ROOTS.write().unwrap_or_else(|p| p.into_inner());
        roots.retain(|r| r != path);
    }

    info!("Unregistered Cloud Filter sync root: {:?}", path);
    Ok(())
}

/// Set the in-sync state for a file in Explorer.
///
/// Maps `SyncBadgeState` to Cloud Filter states:
/// - `Synced` → green checkmark (CF_IN_SYNC_STATE_IN_SYNC)
/// - Everything else → sync arrows (CF_IN_SYNC_STATE_NOT_IN_SYNC)
pub fn set_cloud_sync_state(path: &Path, state: SyncBadgeState) -> Result<(), String> {
    let path_str = path.to_str().ok_or("Invalid UTF-8 in path")?;
    let h_path = HSTRING::from(path_str);

    let cf_state = match state {
        SyncBadgeState::Synced => CF_IN_SYNC_STATE_IN_SYNC,
        _ => CF_IN_SYNC_STATE_NOT_IN_SYNC,
    };

    unsafe {
        // CfSetInSyncState requires a file HANDLE (windows 0.58 API change).
        // FILE_WRITE_ATTRIBUTES (0x100) is needed for sync state updates.
        // FILE_FLAG_BACKUP_SEMANTICS allows opening directories.
        let handle = CreateFileW(
            &h_path,
            0x100, // FILE_WRITE_ATTRIBUTES
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .map_err(|e| format!("CreateFileW failed for {:?}: {}", path, e))?;

        let result = CfSetInSyncState(handle, cf_state, CF_SET_IN_SYNC_FLAGS(0), None);

        // Always close the handle regardless of CfSetInSyncState result
        let _ = CloseHandle(handle);

        result.map_err(|e| format!("CfSetInSyncState failed for {:?}: {}", path, e))?;
    }

    Ok(())
}

/// Deregister all tracked Cloud Filter sync roots, each through the ownership
/// and exact-root guard. Called on app exit or when the user uninstalls badge
/// support.
pub fn cleanup_all_roots() -> Result<(), String> {
    let roots: Vec<PathBuf> = {
        let guard = REGISTERED_ROOTS.read().unwrap_or_else(|p| p.into_inner());
        guard.clone()
    };

    let mut errors = Vec::new();
    let mut removed = 0usize;
    for root in &roots {
        match unregister_if_owned(root) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(e) => {
                warn!("Failed to deregister sync root {:?}: {}", root, e);
                errors.push(e);
            }
        }
    }

    info!("Cloud Filter cleanup: {} root(s) removed", removed);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("{} root(s) failed to deregister", errors.len()))
    }
}

/// What `CfGetSyncRootInfoByPath` returned for a path, if a root exists there.
struct SyncRootInfo {
    root_file_id: i64,
    provider_name: String,
    provider_version: String,
    identity: Vec<u8>,
}

/// Query the sync root containing `path` (may be an ancestor root).
///
/// `Ok(None)` only for the documented no-root error; any other failure,
/// truncated header or oversized/truncated identity is an `Err`, never an
/// empty identity.
fn query_sync_root_by_path(path: &Path) -> Result<Option<SyncRootInfo>, String> {
    use windows::core::HRESULT;
    use windows::Win32::Foundation::ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT;

    let path_str = path.to_str().ok_or("Invalid UTF-8 in path")?;
    let h_path = HSTRING::from(path_str);

    unsafe {
        let header = std::mem::size_of::<CF_SYNC_ROOT_STANDARD_INFO>();
        let capacity = header + MAX_SYNC_ROOT_IDENTITY as usize;
        // u64-backed buffer so the CF_SYNC_ROOT_STANDARD_INFO cast is aligned.
        let mut buf = vec![0u64; capacity.div_ceil(8)];
        let mut returned: u32 = 0;
        match CfGetSyncRootInfoByPath(
            &h_path,
            CF_SYNC_ROOT_INFO_STANDARD,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            capacity as u32,
            Some(&mut returned),
        ) {
            Ok(()) => {}
            Err(e) if e.code() == HRESULT::from_win32(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT.0) => {
                return Ok(None);
            }
            Err(e) => {
                // A failed read is not "no root" and not "empty legacy identity".
                return Err(format!(
                    "CfGetSyncRootInfoByPath failed for {:?}: {}",
                    path, e
                ));
            }
        }
        let bytes: &[u8] = std::slice::from_raw_parts(
            buf.as_ptr() as *const u8,
            buf.len() * std::mem::size_of::<u64>(),
        );
        let len_off = std::mem::offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentityLength);
        let id_off = std::mem::offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentity);
        let identity = crate::cloud_filter_policy::parse_sync_root_identity(
            bytes,
            returned,
            len_off,
            id_off,
            MAX_SYNC_ROOT_IDENTITY,
        )?;
        let standard = &*(buf.as_ptr() as *const CF_SYNC_ROOT_STANDARD_INFO);
        Ok(Some(SyncRootInfo {
            root_file_id: standard.SyncRootFileId,
            provider_name: wide_to_string(&standard.ProviderName),
            provider_version: wide_to_string(&standard.ProviderVersion),
            identity,
        }))
    }
}

/// Resolve the identity of a directory: (volume serial number, file index).
/// On a case-insensitive volume, two spellings of the same directory (e.g.
/// `C:\Cloud` and `c:\Cloud`) resolve to the same identity. Opens with
/// FILE_READ_ATTRIBUTES + FILE_FLAG_OPEN_REPARSE_POINT so a placeholder root
/// (provider not running) opens without a recall.
fn path_dir_identity(path: &Path) -> Result<DirIdentity, String> {
    let path_str = path.to_str().ok_or("Invalid UTF-8 in path")?;
    let h_path = HSTRING::from(path_str);
    unsafe {
        let handle = CreateFileW(
            &h_path,
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
        .map_err(|e| format!("CreateFileW failed for {:?}: {}", path, e))?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let result = GetFileInformationByHandle(handle, &mut info);
        let _ = CloseHandle(handle);
        result.map_err(|e| format!("GetFileInformationByHandle failed for {:?}: {}", path, e))?;
        Ok((
            info.dwVolumeSerialNumber,
            ((info.nFileIndexHigh as i64) << 32) | info.nFileIndexLow as i64,
        ))
    }
}

/// The file id of `path` itself, used to tell a root apart from a child path.
fn path_file_id(path: &Path) -> Result<i64, String> {
    path_dir_identity(path).map(|(_, file_id)| file_id)
}

/// Resolve the volume GUID path (`\\?\Volume{...}\`) of the volume containing
/// `dir`, through its mount point. The GUID is unique per volume and
/// independent of the drive letter, so a letter reused by another volume is
/// detected as a different GUID. Returns `None` when resolution fails.
fn volume_guid_of_dir(dir: &Path) -> Option<String> {
    let dir_str = dir.to_str()?;
    let h_dir = HSTRING::from(dir_str);
    // MAX_PATH + 1: a volume can be mounted on a folder whose path is longer
    // than 64 chars. The GUID-path buffer below stays at 64: a volume GUID
    // path is 49 chars.
    let mut mount = [0u16; 260];
    unsafe { GetVolumePathNameW(&h_dir, &mut mount).ok()? };
    let mount_len = mount.iter().position(|&c| c == 0).unwrap_or(mount.len());
    let h_mount = HSTRING::from_wide(&mount[..mount_len]).ok()?;
    let mut name = [0u16; 64];
    unsafe { GetVolumeNameForVolumeMountPointW(&h_mount, &mut name).ok()? };
    let name_len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..name_len]))
}

/// Metadata facts about a heal candidate path, using `symlink_metadata` so
/// reparse points are not followed. Returns `None` when the path exists or
/// the metadata error is uncertain (access denied, sharing violation, a
/// provider error on a placeholder root): the candidate falls through to the
/// normal exclusion + Cloud Filter API path. Returns
/// `Some((not_found_confirmed, parent_accessible_dir))` when NotFound is
/// confirmed; the parent may still be missing (absent volume).
fn absence_facts(path: &Path) -> Option<(bool, bool)> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent_ok = path
                .parent()
                .and_then(|p| std::fs::symlink_metadata(p).ok())
                .map(|m| m.is_dir())
                .unwrap_or(false);
            Some((true, parent_ok))
        }
        Err(_) => None,
    }
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

/// Unregister `path` only when it is a sync root owned by AeroFTP and the
/// queried root is the path itself (a path lookup can return an ancestor
/// root). Returns `Ok(true)` when a root was removed. Never touches foreign
/// or ambiguous roots.
pub fn unregister_if_owned(path: &Path) -> Result<bool, String> {
    let _guard = OPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    unregister_if_owned_inner(path)
}

fn unregister_if_owned_inner(path: &Path) -> Result<bool, String> {
    let info = match query_sync_root_by_path(path)? {
        Some(info) => info,
        None => return Ok(false),
    };
    let ownership = classify_root(
        Some(info.provider_name.as_str()),
        Some(info.provider_version.as_str()),
        &info.identity,
    );
    if ownership != RootOwnership::Ours {
        if ownership == RootOwnership::Foreign {
            info!(
                "Sync root at {:?} belongs to another provider: left untouched",
                path
            );
        } else {
            warn!(
                "Sync root at {:?} has ambiguous ownership: left untouched",
                path
            );
        }
        return Ok(false);
    }
    if info.root_file_id == 0 {
        warn!(
            "Sync root at {:?} reported file id 0: treating as ambiguous, left untouched",
            path
        );
        return Ok(false);
    }
    let own_id = path_file_id(path)?;
    if !path_is_the_root_itself(info.root_file_id, own_id) {
        warn!(
            "Path lookup for {:?} returned an ancestor root: not unregistering",
            path
        );
        return Ok(false);
    }
    unregister_cloud_sync_root_inner(path)?;
    Ok(true)
}

/// Heal orphan sync roots owned by AeroFTP (startup, Disable). The sidecar is
/// read strictly at the start of this call, under `OPS_LOCK`, in the same
/// serialized boundary as the rewrite at the end: a candidate persisted by a
/// concurrent register cannot be lost. `extra` adds paths on top of the
/// sidecar (e.g. the configured local folder), `exclude` removes paths from
/// the heal candidates (e.g. the live root re-registered by the worker),
/// `keep` holds roots to keep in the sidecar besides the failures. Foreign or
/// ambiguous roots are never touched. Returns the failed paths; a sidecar
/// read or write error is propagated without overwriting the file.
///
/// `exclude` matches by exact path (fast path) or by resolved directory
/// identity (volume + file index): on a case-insensitive volume a different
/// casing of the live root still excludes it. A candidate whose identity
/// cannot be resolved against an excluded path may be the live root under a
/// different spelling: it is never deregistered and stays in the sidecar
/// for a retry. Each candidate's action comes from `heal_entry_action`: a path
/// on a different volume than the recorded one (a reused drive letter) is
/// kept without any API call, even when the path exists; a confirmed absent
/// path (NotFound without following reparse points) is dropped only when the
/// recorded volume GUID still matches, or the entry was never persisted (the
/// synthetic default folder), so a never-created default does not warn at
/// every start; anything else goes to the exclusion + Cloud Filter API path
/// with the ownership guard. Invariant: a persisted entry with an unknown
/// volume is never dropped by the heal, whatever the exclusion or the API
/// answered: the original volume can never be verified.
pub fn heal_orphan_roots(
    extra: &[PathBuf],
    keep: &[PathBuf],
    exclude: &[PathBuf],
) -> Result<Vec<PathBuf>, String> {
    let _guard = OPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let persisted = crate::cloud_config::read_registered_sync_roots_locked()?;
    // Persisted entries carry the volume GUID recorded at registration;
    // `extra` candidates are not persisted (current config folder or the
    // synthetic default): a persisted entry with the same path wins.
    let mut all: Vec<(SyncRootEntry, bool)> = persisted.iter().map(|e| (e.clone(), true)).collect();
    for p in extra.iter() {
        if !persisted.iter().any(|e| &e.path == p) {
            all.push((
                SyncRootEntry {
                    path: p.clone(),
                    volume_guid: None,
                },
                false,
            ));
        }
    }
    let mut candidates: Vec<(SyncRootEntry, bool)> = Vec::new();
    // Candidates that may be the live root under a different path spelling,
    // on a reused drive letter, or on an unverifiable/absent volume: never
    // deregistered here, kept in the sidecar for a retry.
    let mut retry: Vec<SyncRootEntry> = Vec::new();
    // Dedup by the full entry: two records of the same path on different
    // volumes are separate candidates and must both survive the heal.
    let mut seen: Vec<SyncRootEntry> = Vec::new();
    // Volume GUID resolved in this pass per path, for entries that went to
    // the API path with a resolvable volume (used as keep fallback). The
    // Excluded arm also aliases the candidate's volume under each excluded
    // spelling, so a keep path with different casing still finds it.
    let mut pass_guid: Vec<(PathBuf, String)> = Vec::new();
    // (excluded spelling, candidate volume GUID) pairs learned in the
    // Excluded arm, used as keep fallback records for the excluded path.
    let mut excluded_records: Vec<(PathBuf, Option<String>)> = Vec::new();
    for (entry, is_persisted) in all {
        if seen.contains(&entry) {
            continue;
        }
        seen.push(entry.clone());
        let p = entry.path.clone();
        // NotFound confirmed (no reparse follow) -> absent; anything else
        // (exists or an uncertain metadata error) counts as exists, so the
        // candidate still reaches the Cloud Filter API by path.
        let (exists, parent_ok) = match absence_facts(&p) {
            Some((_not_found, parent_ok)) => (false, parent_ok),
            None => (true, true),
        };
        let current = if exists {
            volume_guid_of_dir(&p)
        } else {
            p.parent().and_then(volume_guid_of_dir)
        };
        match heal_entry_action(
            exists,
            parent_ok,
            entry.volume_guid.as_deref(),
            current.as_deref(),
            is_persisted,
        ) {
            HealAction::Drop => {
                info!(
                    "Heal candidate {:?} is absent on its recorded volume (or never persisted): dropped from the sidecar",
                    p
                );
                continue;
            }
            HealAction::Keep => {
                warn!(
                    "Heal candidate {:?} is on a reused or unverifiable volume: kept for retry, no cleanup on the mounted volume",
                    p
                );
                retry.push(entry);
                continue;
            }
            HealAction::Api => {
                if let Some(g) = &current {
                    pass_guid.push((p.clone(), g.clone()));
                }
            }
        }
        let candidate_id = path_dir_identity(&p).ok();
        let mut verdict = ExclusionVerdict::Distinct;
        let mut excluded_by: Vec<PathBuf> = Vec::new();
        for ex in exclude.iter() {
            match exclusion_verdict(ex == &p, candidate_id, path_dir_identity(ex).ok()) {
                ExclusionVerdict::Excluded => {
                    verdict = ExclusionVerdict::Excluded;
                    excluded_by.push(ex.clone());
                }
                ExclusionVerdict::Inconclusive => {
                    if verdict != ExclusionVerdict::Excluded {
                        verdict = ExclusionVerdict::Inconclusive;
                    }
                }
                ExclusionVerdict::Distinct => {}
            }
        }
        match verdict {
            ExclusionVerdict::Excluded => {
                // Carry what exclusion learned into the keep fallback first:
                // alias the candidate's volume under each excluded spelling,
                // before `entry` is possibly moved into `retry` below.
                for ex in &excluded_by {
                    excluded_records.push((ex.clone(), entry.volume_guid.clone()));
                    if let Some(g) = &current {
                        pass_guid.push((ex.clone(), g.clone()));
                    }
                }
                // A persisted entry with an unknown volume is retained here:
                // exclusion says nothing about the original volume.
                if retain_after_api(entry.volume_guid.as_deref(), is_persisted) {
                    info!(
                        "Heal candidate {:?} is excluded but has no recorded volume: kept for retry",
                        p
                    );
                    retry.push(entry);
                }
            }
            ExclusionVerdict::Inconclusive => {
                warn!(
                    "Heal candidate {:?} may be the live root under a different spelling: kept for retry",
                    p
                );
                retry.push(entry);
            }
            ExclusionVerdict::Distinct => candidates.push((entry, is_persisted)),
        }
    }

    let mut removed = 0usize;
    let mut failed: Vec<SyncRootEntry> = Vec::new();
    for (entry, is_persisted) in &candidates {
        match unregister_if_owned_inner(&entry.path) {
            Ok(true) => {
                removed += 1;
                // A persisted entry with an unknown volume is never dropped:
                // a removal on the volume mounted now says nothing about the
                // original volume.
                if retain_after_api(entry.volume_guid.as_deref(), *is_persisted) {
                    info!(
                        "Heal candidate {:?}: removed the owned root on the mounted volume, but no recorded volume: kept for retry",
                        entry.path
                    );
                    retry.push(entry.clone());
                }
            }
            Ok(false) => {
                // A persisted entry with an unknown volume is retained on an
                // API miss: a miss on the volume mounted now says nothing
                // about the original volume. Info level: this repeats at
                // every startup.
                if retain_after_api(entry.volume_guid.as_deref(), *is_persisted) {
                    info!(
                        "Heal candidate {:?} has no recorded volume and no owned root here: kept for retry",
                        entry.path
                    );
                    retry.push(entry.clone());
                }
            }
            Err(e) => {
                warn!("Failed to heal sync root {:?}: {}", entry.path, e);
                failed.push(entry.clone());
            }
        }
    }
    info!(
        "Cloud Filter heal: {} owned orphan root(s) removed",
        removed
    );
    // Failed and inconclusive candidates stay persisted for a retry, together
    // with the explicit keep list.
    // Keep paths (e.g. the live root) are re-tagged with the volume GUID
    // mounted right now; on resolution failure the GUID resolved in this
    // pass is used (including the excluded-spelling aliases), and only when
    // all records of the path agree on one GUID is that recorded GUID kept.
    // A known GUID is never overwritten with None, and a GUID from another
    // volume's record is never copied.
    let keep_entries: Vec<SyncRootEntry> = crate::cloud_config::keep_entries_for(
        keep,
        &persisted,
        &excluded_records,
        &pass_guid,
        volume_guid_of_dir,
    );
    let sidecar = crate::cloud_config::merge_sidecar_roots(&failed, &keep_entries);
    let sidecar = crate::cloud_config::merge_sidecar_roots(&sidecar, &retry);
    // Propagate a writer error: Disable must not lose the only persisted copy
    // of a root whose deregistration failed when the retry was not saved.
    crate::cloud_config::save_registered_sync_roots_locked(&sidecar)?;
    Ok(failed.into_iter().map(|e| e.path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The live root must be excluded by resolved directory identity, not by
    /// path spelling: on a case-insensitive volume `C:\...` and `c:\...` are
    /// the same directory, while a distinct directory stays eligible.
    #[test]
    fn exclude_matches_same_directory_with_different_casing() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("aeroftp-wbxw-{}-{}", std::process::id(), stamp));
        std::fs::create_dir_all(&base).unwrap();
        // Same directory with the opposite casing of the whole path.
        let spelling = base.to_string_lossy().to_string();
        let alt_spelling = if spelling.chars().any(|c| c.is_ascii_lowercase()) {
            spelling.to_uppercase()
        } else {
            spelling.to_lowercase()
        };
        let alt = PathBuf::from(alt_spelling);
        assert_ne!(base, alt, "the test needs two different spellings");
        // A distinct directory that must remain eligible for the heal.
        let other = base.with_file_name(format!(
            "{}-other",
            base.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&other).unwrap();

        let live_id = path_dir_identity(&base).unwrap();
        let alt_id = path_dir_identity(&alt).unwrap();
        let other_id = path_dir_identity(&other).unwrap();

        // Exact spelling is the fast path (literal true: `base == base`
        // would trip clippy::eq_op on the Windows clippy job).
        assert_eq!(
            exclusion_verdict(true, Some(live_id), Some(live_id)),
            ExclusionVerdict::Excluded
        );
        // Different casing, same resolved identity: still the live root.
        assert_eq!(
            exclusion_verdict(base == alt, Some(live_id), Some(alt_id)),
            ExclusionVerdict::Excluded
        );
        // A distinct directory remains eligible.
        assert_eq!(
            exclusion_verdict(base == other, Some(other_id), Some(live_id)),
            ExclusionVerdict::Distinct
        );

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&other);
    }

    /// The metadata classification that decides Drop in production: existing
    /// path -> None (normal heal path), missing path with an accessible
    /// parent -> Drop, missing path with a missing parent (absent volume) ->
    /// Retry.
    #[test]
    fn absence_facts_classifies_missing_paths() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("aeroftp-absence-{}-{}", std::process::id(), stamp));
        std::fs::create_dir_all(&base).unwrap();
        let missing = base.join("missing");
        let missing_no_parent = base.join("no-parent").join("missing");

        // Existing directory: fall through to the normal heal path.
        assert!(absence_facts(&base).is_none());
        // NotFound with an accessible parent.
        assert_eq!(absence_facts(&missing), Some((true, true)));
        // NotFound with a missing parent (same branch as an absent volume).
        assert_eq!(absence_facts(&missing_no_parent), Some((true, false)));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Drive-letter reuse: a candidate recorded on volume A, with the letter
    /// now mounted on volume B, must be kept (never probed or cleaned on the
    /// mounted volume), whether the path is absent or exists; only a verified
    /// same-volume record drops an absent candidate.
    #[test]
    fn reused_drive_letter_keeps_the_candidate() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("aeroftp-volguid-{}-{}", std::process::id(), stamp));
        std::fs::create_dir_all(&base).unwrap();
        let missing = base.join("missing");
        assert_eq!(absence_facts(&missing), Some((true, true)));

        let current_guid = volume_guid_of_dir(&base).expect("temp dir has a volume GUID");
        assert!(current_guid.starts_with("\\\\?\\Volume{"));
        // Recorded GUID of the original volume; the letter is now on another
        // volume.
        let recorded_other = "\\\\?\\Volume{00000000-0000-0000-0000-000000000000}\\";
        // Absent on the reused letter -> Keep.
        assert_eq!(
            heal_entry_action(false, true, Some(recorded_other), Some(&current_guid), true),
            HealAction::Keep
        );
        // Exists on the reused letter -> Keep (no API call on the wrong volume).
        assert_eq!(
            heal_entry_action(true, true, Some(recorded_other), Some(&current_guid), true),
            HealAction::Keep
        );
        // Same recorded volume, absent -> Drop.
        assert_eq!(
            heal_entry_action(false, true, Some(&current_guid), Some(&current_guid), true),
            HealAction::Drop
        );
        // Same recorded volume, exists -> API path.
        assert_eq!(
            heal_entry_action(true, true, Some(&current_guid), Some(&current_guid), true),
            HealAction::Api
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
