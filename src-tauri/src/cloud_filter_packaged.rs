//! Packaged Windows Cloud Filter provider support.
//!
//! This module registers MSIX sync roots through `StorageProviderSyncRootManager`,
//! connects them to the Cloud Filter API, and keeps Explorer placeholder state in
//! sync with the application badge state. Ownership and exact-root checks guard
//! every unregister and restore operation.
//!
//! Data safety is deliberate: user files are only converted to always-full,
//! pinned placeholders, dehydration is always refused, and the only file removal
//! is an AeroFTP-owned root `desktop.ini` after its contents are verified.

#![cfg(windows)]

use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use tracing::{debug, info, warn};
use windows::core::{s, w, Interface, GUID, HRESULT, HSTRING, PCWSTR, PWSTR};
use windows::Storage::Provider::{
    StorageProviderHardlinkPolicy, StorageProviderHydrationPolicy,
    StorageProviderHydrationPolicyModifier, StorageProviderInSyncPolicy,
    StorageProviderPopulationPolicy, StorageProviderProtectionMode, StorageProviderSyncRootInfo,
    StorageProviderSyncRootManager,
};
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};
use windows::Storage::{IStorageFolder, StorageFolder};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, BOOLEAN, ERROR_ACCESS_DENIED, ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT,
    ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_PATH_NOT_FOUND,
    GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, NTSTATUS, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::Storage::CloudFilters::{
    CfConnectSyncRoot, CfConvertToPlaceholder, CfDisconnectSyncRoot, CfExecute,
    CfGetPlaceholderStateFromAttributeTag, CfGetSyncRootInfoByPath, CfQuerySyncProviderStatus,
    CfRevertPlaceholder, CfSetInSyncState, CfSetPinState, CfUnregisterSyncRoot,
    CfUpdateSyncProviderStatus, CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_CALLBACK_REGISTRATION,
    CF_CALLBACK_TYPE_NONE, CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, CF_CONNECTION_KEY,
    CF_CONNECT_FLAG_NONE, CF_CONVERT_FLAGS, CF_IN_SYNC_STATE, CF_IN_SYNC_STATE_IN_SYNC,
    CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_OPERATION_ACK_DEHYDRATE_FLAGS, CF_OPERATION_INFO,
    CF_OPERATION_PARAMETERS, CF_OPERATION_PARAMETERS_0, CF_OPERATION_PARAMETERS_0_1,
    CF_OPERATION_TYPE_ACK_DEHYDRATE, CF_PIN_STATE, CF_PIN_STATE_EXCLUDED, CF_PIN_STATE_PINNED,
    CF_PIN_STATE_UNSPECIFIED, CF_PLACEHOLDER_STATE_IN_SYNC, CF_REVERT_FLAG_NONE,
    CF_SET_IN_SYNC_FLAGS, CF_SET_PIN_FLAGS, CF_SET_PIN_FLAG_NONE, CF_SET_PIN_FLAG_RECURSE,
    CF_SYNC_PROVIDER_STATUS, CF_SYNC_ROOT_INFO_STANDARD, CF_SYNC_ROOT_STANDARD_INFO,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileAttributeTagInfo, FileBasicInfo, FileDispositionInfo, FileRenameInfo,
    GetFileAttributesW, GetFileInformationByHandle, GetFileInformationByHandleEx, ReadFile,
    SetEndOfFile, SetFileAttributesW, SetFileInformationByHandle, SetFilePointerEx, WriteFile,
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_PINNED, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_ATTRIBUTE_TAG_INFO,
    FILE_ATTRIBUTE_UNPINNED, FILE_BASIC_INFO, FILE_BEGIN, FILE_DISPOSITION_INFO,
    FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_MODE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, SYNCHRONIZE, WRITE_DAC,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Ioctl::{
    FSCTL_READ_FILE_USN_DATA, FSCTL_WRITE_USN_CLOSE_RECORD, USN_RECORD_COMMON_HEADER,
    USN_RECORD_V2, USN_RECORD_V3,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_UPDATEITEM, SHCNF_PATHW};

use crate::cloud_filter_packaged_policy::{
    build_desktop_ini, canonical_packaged_root_key, certifiable_entries, classify_packaged_root,
    combine_packaged_tree_sync_dispositions_iter, convert_hr_disposition,
    convert_placeholder_flags, decide_packaged_unregister_candidate, dehydrate_refusal_ntstatus,
    desktop_ini_handle_metadata_is_safe, effective_exclude_patterns, filetime_ticks_to_unix_nanos,
    is_cloud_files_reparse_tag, is_our_desktop_ini_bytes, is_safe_verified_relative_path,
    load_packaged_root_exclusions_strict, normalize_windows_file_attributes, packaged_profile_hash,
    packaged_sync_root_id, packaged_sync_root_policies, packaged_tree_path_disposition,
    packaged_tree_sync_disposition, pin_reset_hr_is_benign, placeholder_identity_bytes,
    provider_status_indicates_crash, relative_path_under_root, revert_hr_disposition,
    root_icon_resource, run_transactional_replace, should_disconnect_connection_for_stale_epoch,
    should_disconnect_connection_for_stop, should_revert_entry_on_restore,
    should_skip_tree_entry_for_restore, should_skip_tree_entry_for_sync,
    startup_recovery_action_with_config_health, visit_items_with_exclusion,
    with_the_folders_around, ConvertDisposition, PackagedExclusionRuleSet,
    PackagedRootExclusionResolution, PackagedRootOwnership, PackagedSyncScopeSnapshot,
    PackagedTreeSyncDisposition, PackagedUnregisterCandidateDecision, RevertDisposition,
    RootBadgeOutcome, StartupRecoveryAction, TransactionalReplaceError, TransactionalReplaceOps,
    VerifiedLocalEntry, VerifiedLocalProof, MAX_DESKTOP_INI_INSPECT_BYTES, PACKAGED_DISPLAY_NAME,
    PACKAGED_PROVIDER_VERSION, PACKAGED_SYNC_ROOT_CONTEXT, PROVIDER_STATUS_DISCONNECTED,
    PROVIDER_STATUS_IDLE, PROVIDER_STATUS_TERMINATED, WINDOWS_TICK_EPOCH_OFFSET_SECS,
};
use crate::cloud_filter_policy::{
    classify_root, parse_sync_root_identity, path_is_the_root_itself, DirIdentity, RootOwnership,
    PROVIDER_ID_U128,
};
use crate::sync_badge::{PackagedBadgeCommitOutcome, PackagedBadgePublication, SyncBadgeState};

const MAX_SYNC_ROOT_IDENTITY: u32 = 64 * 1024;

/// Serializes every query/guard/mutation sequence in this module.
static PACKAGED_OPS_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Connections owned by this process. Registration itself survives disconnects.
static ACTIVE_CONNECTIONS: LazyLock<Mutex<Vec<ActivePackagedConnection>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

#[derive(Clone)]
struct ActivePackagedConnection {
    root_path: PathBuf,
    sync_root_id: String,
    connection_key: CF_CONNECTION_KEY,
    root_identity: Option<DirIdentity>,
    epoch: Option<u64>,
}

/// Active sync exclusions (excluded_folders, exclude_patterns, .aeroignore)
/// for one active rule set so excluded entries are never converted or marked
/// IN_SYNC.
struct SyncTreeFilter {
    excluded_folders: Vec<String>,
    excludes: crate::sync_exclude::ExcludeMatcher,
    aeroignore: Option<crate::sync_ignore::AeroIgnore>,
}

impl SyncTreeFilter {
    fn from_rule_set_with_aeroignore(
        rules: &PackagedExclusionRuleSet,
        aeroignore: Option<crate::sync_ignore::AeroIgnore>,
    ) -> Result<Self, String> {
        let patterns = effective_exclude_patterns(&rules.exclude_patterns, true);
        let excludes =
            crate::sync::compile_excludes(&patterns)?.with_packaged_root_desktop_ini_reserved(true);
        Ok(Self {
            excluded_folders: rules.excluded_folders.clone(),
            excludes,
            aeroignore,
        })
    }

    fn disposition(&self, root: &Path, path: &Path, is_dir: bool) -> PackagedTreeSyncDisposition {
        let Some(rel) = relative_path_under_root(root, path) else {
            return PackagedTreeSyncDisposition::Skip;
        };
        packaged_tree_sync_disposition(
            &rel,
            is_dir,
            &self.excluded_folders,
            &self.excludes,
            self.aeroignore.as_ref(),
        )
    }

    fn path_disposition(
        &self,
        root: &Path,
        path: &Path,
        is_dir: bool,
    ) -> PackagedTreeSyncDisposition {
        let Some(rel) = relative_path_under_root(root, path) else {
            return PackagedTreeSyncDisposition::Skip;
        };
        packaged_tree_path_disposition(
            &rel,
            is_dir,
            &self.excluded_folders,
            &self.excludes,
            self.aeroignore.as_ref(),
        )
    }
}

/// Combines every exclusion rule set active on `root` (strictly resolved from
/// `cloud_pairs.json` first, falling back to `cloud_config.json` ONLY when
/// `cloud_pairs.json` is empty) with every `.aeroignore` snapshot observed
/// during the cycle and on disk. Each rule set is evaluated independently and
/// combined with conservative precedence (`Skip > WalkOnly > Include`).
///
/// When zero active configs match `root` (`NoActiveRules`), fails closed to
/// `Skip` for every path so nothing is converted, pinned, or certified.
struct CombinedSyncTreeFilter {
    filters: Vec<SyncTreeFilter>,
    fail_closed: bool,
}

impl CombinedSyncTreeFilter {
    fn load(root: &Path, pre_snapshot: Option<&PackagedSyncScopeSnapshot>) -> Result<Self, String> {
        let mut filters = Vec::new();
        let disk_resolution = load_packaged_root_exclusions_strict(root)?;
        let disk_rule_sets = match disk_resolution {
            PackagedRootExclusionResolution::RuleSets(sets) => sets,
            PackagedRootExclusionResolution::NoActiveRules => {
                return Ok(Self {
                    filters,
                    fail_closed: true,
                });
            }
        };

        if let Some(snapshot) = pre_snapshot {
            if snapshot.rule_sets.is_empty() {
                return Ok(Self {
                    filters,
                    fail_closed: true,
                });
            }
            let snapshots: Vec<Option<&str>> = if snapshot.aeroignore_snapshots.is_empty() {
                vec![None]
            } else {
                snapshot
                    .aeroignore_snapshots
                    .iter()
                    .map(|raw| raw.as_deref())
                    .collect()
            };
            for rules in &snapshot.rule_sets {
                for raw in &snapshots {
                    let aeroignore = raw.and_then(crate::sync_ignore::AeroIgnore::parse);
                    filters.push(SyncTreeFilter::from_rule_set_with_aeroignore(
                        rules, aeroignore,
                    )?);
                }
            }
        }

        for rules in &disk_rule_sets {
            let disk_aeroignore = crate::sync_ignore::AeroIgnore::load(root);
            filters.push(SyncTreeFilter::from_rule_set_with_aeroignore(
                rules,
                disk_aeroignore,
            )?);
        }

        Ok(Self {
            fail_closed: filters.is_empty(),
            filters,
        })
    }

    fn disposition(&self, root: &Path, path: &Path, is_dir: bool) -> PackagedTreeSyncDisposition {
        if self.fail_closed {
            return PackagedTreeSyncDisposition::Skip;
        }
        combine_packaged_tree_sync_dispositions_iter(
            self.filters
                .iter()
                .map(|filter| filter.disposition(root, path, is_dir)),
        )
    }

    /// Whether no active rule set syncs `path`. A pair that shares the root and
    /// does sync it keeps its status visible.
    fn excluded_by_all(&self, root: &Path, path: &Path, is_dir: bool) -> bool {
        !self.fail_closed
            && !self.filters.is_empty()
            && self.filters.iter().all(|filter| {
                filter.disposition(root, path, is_dir) == PackagedTreeSyncDisposition::Skip
            })
    }

    /// Evaluates every ancestor directory and then `path` across all retained
    /// rule sets, snapshots, and current disk rules.
    fn path_disposition(
        &self,
        root: &Path,
        path: &Path,
        is_dir: bool,
    ) -> PackagedTreeSyncDisposition {
        if self.fail_closed {
            return PackagedTreeSyncDisposition::Skip;
        }
        combine_packaged_tree_sync_dispositions_iter(
            self.filters
                .iter()
                .map(|filter| filter.path_disposition(root, path, is_dir)),
        )
    }
}

#[derive(Clone)]
struct RegisteredPackagedRoot {
    id: String,
    path: PathBuf,
    context: Vec<u8>,
}

struct SyncRootStandardInfo {
    root_file_id: i64,
    provider_name: String,
    provider_version: String,
    identity: Vec<u8>,
    provider_status: u32,
}

struct TreeEntry {
    path: PathBuf,
    is_dir: bool,
    is_placeholder: bool,
}

enum DesktopIniDisposition {
    Written,
    AlreadyOurs,
    Foreign,
}

/// Owns a CreateFileW handle and closes it on every return path.
struct SafeHandle(HANDLE);

impl Drop for SafeHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this handle came from CreateFileW, passed the validity check,
            // and is closed exactly once here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Owns the process token handle used for SID discovery.
struct TokenHandle(HANDLE);

impl Drop for TokenHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this handle came from OpenProcessToken, passed the validity
            // check, and is closed exactly once here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Owns the LocalAlloc string returned by ConvertSidToStringSidW.
struct LocalSidString(PWSTR);

impl Drop for LocalSidString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from ConvertSidToStringSidW and is freed
            // exactly once with LocalFree after the UTF-16 copy has been made.
            unsafe {
                let _ = LocalFree(HLOCAL(self.0 .0 as *mut core::ffi::c_void));
            }
        }
    }
}

/// Balances COM initialization only when this guard performed it.
struct ComApartmentGuard {
    uninitialize: bool,
}

impl ComApartmentGuard {
    fn new() -> Result<Self, String> {
        // SAFETY: None is a valid null outer unknown and COINIT_MULTITHREADED is
        // a valid apartment model. The returned HRESULT is checked below.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self { uninitialize: true })
        } else if hr == RPC_E_CHANGED_MODE {
            // The thread already has an STA. WinRT remains usable and this guard
            // must not balance an initialization it did not perform.
            Ok(Self {
                uninitialize: false,
            })
        } else {
            Err(format!("CoInitializeEx failed: {hr}"))
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.uninitialize {
            // SAFETY: this guard recorded S_OK or S_FALSE from its own
            // CoInitializeEx call, so exactly one CoUninitialize is balanced here.
            unsafe { CoUninitialize() };
        }
    }
}

fn path_hstring(path: &Path) -> Result<HSTRING, String> {
    let value = path
        .to_str()
        .ok_or_else(|| format!("path is not valid UTF-8: {path:?}"))?;
    if value.contains('\0') {
        return Err(format!("path contains a null character: {path:?}"));
    }
    Ok(HSTRING::from(value))
}

fn filetime_to_unix_nanos(low: u32, high: u32) -> Option<i128> {
    let ticks = (i64::from(high) << 32) | i64::from(low);
    (ticks != 0).then(|| filetime_ticks_to_unix_nanos(ticks))
}

fn datetime_to_filetime_i64(dt: chrono::DateTime<chrono::Utc>) -> Option<i64> {
    let secs = dt.timestamp().checked_add(WINDOWS_TICK_EPOCH_OFFSET_SECS)?;
    let ticks = secs.checked_mul(10_000_000)?;
    ticks.checked_add(i64::from(dt.timestamp_subsec_nanos() / 100))
}

fn read_handle_usn(handle: HANDLE) -> Option<i64> {
    #[repr(C, align(8))]
    struct UsnBuffer([u8; 4096]);
    let mut buf = UsnBuffer([0u8; 4096]);
    let mut bytes_returned: u32 = 0;
    // SAFETY: handle is a live open file/directory handle, buf.0 is 8-byte
    // aligned and writable for buf.0.len() bytes, and bytes_returned is a valid
    // out-parameter.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_READ_FILE_USN_DATA,
            None,
            0,
            Some(buf.0.as_mut_ptr() as *mut core::ffi::c_void),
            buf.0.len() as u32,
            Some(&mut bytes_returned),
            None,
        )
    };
    if ok.is_err() || (bytes_returned as usize) < core::mem::size_of::<USN_RECORD_COMMON_HEADER>() {
        return None;
    }
    // SAFETY: buf.0 is 8-byte aligned and bytes_returned covers the header.
    let header = unsafe { &*(buf.0.as_ptr() as *const USN_RECORD_COMMON_HEADER) };
    let usn = match header.MajorVersion {
        2 if (bytes_returned as usize) >= core::mem::size_of::<USN_RECORD_V2>() => {
            // SAFETY: bytes_returned covers USN_RECORD_V2 and buf.0 is 8-byte aligned.
            let rec = unsafe { &*(buf.0.as_ptr() as *const USN_RECORD_V2) };
            rec.Usn
        }
        3 if (bytes_returned as usize) >= core::mem::size_of::<USN_RECORD_V3>() => {
            // SAFETY: bytes_returned covers USN_RECORD_V3 and buf.0 is 8-byte aligned.
            let rec = unsafe { &*(buf.0.as_ptr() as *const USN_RECORD_V3) };
            rec.Usn
        }
        _ => return None,
    };
    // Zero or negative names no journal record: never treat it as a valid
    // authoritative USN proof.
    (usn > 0).then_some(usn)
}

/// What `GetProcAddress` returns before it is cast.
type ProcAddress = unsafe extern "system" fn() -> isize;
type SetThreadPlaceholderMode = unsafe extern "system" fn(i8) -> i8;
type QueryPlaceholderMode = unsafe extern "system" fn() -> i8;

/// The placeholder compatibility calls of `ntdll`. Looked up at run time: a
/// system without them must not keep the program from starting.
#[derive(Clone, Copy)]
struct PlaceholderModeCalls {
    set_thread: SetThreadPlaceholderMode,
    query_thread: QueryPlaceholderMode,
    query_process: QueryPlaceholderMode,
}

/// The calls, or the name of the one this Windows does not have.
static PLACEHOLDER_MODE_CALLS: LazyLock<Result<PlaceholderModeCalls, &str>> = LazyLock::new(|| {
    // SAFETY: ntdll is loaded in every process and never unloaded, the names
    // are NUL-terminated literals, and each pointer is cast to the signature
    // ntifs.h declares for that export (`CHAR` is i8).
    unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).map_err(|_| "ntdll.dll")?;
        let set_thread = GetProcAddress(ntdll, s!("RtlSetThreadPlaceholderCompatibilityMode"))
            .ok_or("RtlSetThreadPlaceholderCompatibilityMode")?;
        let query_thread = GetProcAddress(ntdll, s!("RtlQueryThreadPlaceholderCompatibilityMode"))
            .ok_or("RtlQueryThreadPlaceholderCompatibilityMode")?;
        let query_process =
            GetProcAddress(ntdll, s!("RtlQueryProcessPlaceholderCompatibilityMode"))
                .ok_or("RtlQueryProcessPlaceholderCompatibilityMode")?;
        Ok(PlaceholderModeCalls {
            set_thread: core::mem::transmute::<ProcAddress, SetThreadPlaceholderMode>(set_thread),
            query_thread: core::mem::transmute::<ProcAddress, QueryPlaceholderMode>(query_thread),
            query_process: core::mem::transmute::<ProcAddress, QueryPlaceholderMode>(query_process),
        })
    }
});

/// `PHCM_EXPOSE_PLACEHOLDERS` of `ntifs.h`.
const PHCM_EXPOSE_PLACEHOLDERS: i8 = 2;

/// While it lives, attribute queries of this thread see cloud placeholders.
///
/// Windows may hide them from a program: the reparse attribute and the cloud
/// tag read as absent, so another provider's folder looks like a plain one.
/// Windows 10 19045 does so for an ordinary executable. The answer depends on
/// the mode of the thread that asks, not on how the handle was opened. The
/// mode is changed for the query alone: the rest of the program keeps seeing
/// what Windows chose for it.
///
/// Without it "no cloud tag" means "not known", never "not a placeholder". It
/// is not `Send`, so it cannot be held across an `await` of a spawned task.
struct ExposedPlaceholders {
    set_thread: SetThreadPlaceholderMode,
    previous: i8,
    _not_send: core::marker::PhantomData<*const ()>,
}

impl ExposedPlaceholders {
    fn on_this_thread() -> Result<Self, String> {
        #[cfg(test)]
        if tests_hide_placeholder_calls() {
            return Self::with_calls(Err("RtlSetThreadPlaceholderCompatibilityMode"));
        }
        Self::with_calls(*PLACEHOLDER_MODE_CALLS)
    }

    fn with_calls(calls: Result<PlaceholderModeCalls, &str>) -> Result<Self, String> {
        let calls = calls.map_err(|missing| format!("{missing} is missing"))?;
        // SAFETY: the call takes a plain value and changes only this thread.
        let previous = unsafe { (calls.set_thread)(PHCM_EXPOSE_PLACEHOLDERS) };
        if previous < 0 {
            return Err(format!(
                "RtlSetThreadPlaceholderCompatibilityMode returned {previous}"
            ));
        }
        let exposed = Self {
            set_thread: calls.set_thread,
            previous,
            _not_send: core::marker::PhantomData,
        };
        // SAFETY: the call takes nothing and only reads this thread's mode.
        let mode = unsafe { (calls.query_thread)() };
        if mode != PHCM_EXPOSE_PLACEHOLDERS {
            return Err(format!(
                "RtlSetThreadPlaceholderCompatibilityMode left mode {mode}"
            ));
        }
        Ok(exposed)
    }
}

impl Drop for ExposedPlaceholders {
    fn drop(&mut self) {
        // SAFETY: as when it was set, with the mode this thread had.
        unsafe { (self.set_thread)(self.previous) };
    }
}

#[cfg(test)]
thread_local! {
    static HIDE_PLACEHOLDER_CALLS: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// A test asks for a Windows that cannot expose placeholders.
#[cfg(test)]
fn tests_hide_placeholder_calls() -> bool {
    HIDE_PLACEHOLDER_CALLS.with(core::cell::Cell::get)
}

/// Inspect an open no-follow handle, rejecting foreign reparse points, and
/// return `(proof, is_dir, is_placeholder)`, the last `None` when Windows may be
/// hiding placeholders from us.
fn read_handle_proof(handle: HANDLE) -> Option<(VerifiedLocalProof, bool, Option<bool>)> {
    read_handle_proof_with(handle, read_handle_usn)
}

/// [`read_handle_proof`] with the USN read by `read_usn`.
fn read_handle_proof_with(
    handle: HANDLE,
    read_usn: impl Fn(HANDLE) -> Option<i64>,
) -> Option<(VerifiedLocalProof, bool, Option<bool>)> {
    // Without it a cloud placeholder may read as a plain file: that is reported
    // as not known below, and everything else here reads the same.
    let exposed = ExposedPlaceholders::on_this_thread();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle is a live no-follow handle and info is a valid out-param.
    unsafe {
        GetFileInformationByHandle(handle, &mut info).ok()?;
    }
    let attrs = info.dwFileAttributes;
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
    let mut is_placeholder = exposed.is_ok().then_some(false);
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        let mut tag_info = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: handle is a live no-follow handle and tag_info matches FileAttributeTagInfo.
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                &mut tag_info as *mut _ as *mut core::ffi::c_void,
                core::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
            .ok()?;
        }
        if !is_cloud_files_reparse_tag(tag_info.ReparseTag) {
            // Foreign reparse point (symlink, junction, mount point): refuse.
            return None;
        }
        is_placeholder = Some(true);
    }
    let size = if is_dir {
        0
    } else {
        (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow)
    };
    let modified_nanos = filetime_to_unix_nanos(
        info.ftLastWriteTime.dwLowDateTime,
        info.ftLastWriteTime.dwHighDateTime,
    );
    let file_index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    let usn = read_usn(handle);
    let date = info.ftLastWriteTime;
    let date = (i64::from(date.dwHighDateTime) << 32) | i64::from(date.dwLowDateTime);
    let change_time = match usn {
        Some(_) => None,
        None => handle_change_time(handle).filter(|&changed| changed != 0 && changed != date),
    };
    Some((
        VerifiedLocalProof {
            size,
            modified_nanos,
            volume_serial: Some(info.dwVolumeSerialNumber),
            file_index: Some(file_index),
            usn,
            content_sha256: None,
            change_time,
        },
        is_dir,
        is_placeholder,
    ))
}

/// Hash the full byte stream of an open `FILE_READ_DATA` handle with SHA-256,
/// rewinding to offset 0 first so repeated calls on the same handle are exact.
fn hash_handle_sha256(handle: HANDLE) -> Result<[u8; 32], String> {
    // SAFETY: handle is open with FILE_READ_DATA; seeking to 0 before reading
    // ensures deterministic hashing even if the handle was previously read.
    unsafe {
        SetFilePointerEx(handle, 0, None, FILE_BEGIN)
            .map_err(|e| format!("SetFilePointerEx failed while hashing file handle: {e}"))?;
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let mut bytes_read = 0u32;
        // SAFETY: handle has FILE_READ_DATA, buf is valid writable memory, and
        // bytes_read is a valid out-parameter.
        unsafe {
            ReadFile(handle, Some(&mut buf), Some(&mut bytes_read), None)
                .map_err(|e| format!("ReadFile failed while hashing file handle: {e}"))?;
        }
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buf[..bytes_read as usize]);
    }
    Ok(hasher.finalize().into())
}

/// Identity, version and USN, read by `read_usn`, of `path`, without opening
/// its content.
fn read_path_proof(
    path: &Path,
    read_usn: impl Fn(HANDLE) -> Option<i64>,
) -> Option<(VerifiedLocalProof, bool)> {
    let handle =
        open_existing_handle(path, FILE_READ_ATTRIBUTES.0, FILE_FLAG_OPEN_REPARSE_POINT).ok()?;
    let (proof, is_dir, _) = read_handle_proof_with(handle.0, read_usn)?;
    Some((proof, is_dir))
}

/// [`capture_local_proof`] for a scan, which meets every file of the pair at
/// every cycle: no content is read, except where a save made right after could
/// not be told from this look. Where there is no USN the download that
/// replaces a file reads that one file.
pub(crate) fn capture_scan_proof(path: &Path) -> Option<VerifiedLocalProof> {
    capture_scan_proof_with(path, read_handle_usn)
}

/// [`capture_scan_proof`] with the USN read by `read_usn`.
fn capture_scan_proof_with(
    path: &Path,
    read_usn: impl Fn(HANDLE) -> Option<i64> + Copy,
) -> Option<VerifiedLocalProof> {
    let looked_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let (proof, is_dir) = read_path_proof(path, read_usn)?;
    if !is_dir && proof.may_hide_a_later_save(looked_at.as_nanos() as i128) {
        return capture_local_proof_with(path, read_usn);
    }
    Some(proof)
}

/// Capture local file/directory identity and NTFS USN through a no-follow
/// handle for sync verification proofs (Contract A). On volumes without an
/// authoritative NTFS USN (e.g. exFAT, FAT32, SMB shares), also captures a
/// SHA-256 content digest under a no-follow read handle so non-destructive
/// download replacement can verify original contents rather than relying only
/// on size and mtime.
pub(crate) fn capture_local_proof(path: &Path) -> Option<VerifiedLocalProof> {
    capture_local_proof_with(path, read_handle_usn)
}

/// [`capture_local_proof`] with the USN read by `read_usn`.
fn capture_local_proof_with(
    path: &Path,
    read_usn: impl Fn(HANDLE) -> Option<i64> + Copy,
) -> Option<VerifiedLocalProof> {
    let (mut proof, is_dir) = read_path_proof(path, read_usn)?;
    if !is_dir && !proof.has_authoritative_windows_proof() {
        let read_handle = open_existing_handle(
            path,
            FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .ok()?;
        let (before, before_dir, _) = read_handle_proof_with(read_handle.0, read_usn)?;
        if before_dir || !before.matches_identity_and_version(&proof) {
            return None;
        }
        let digest = hash_handle_sha256(read_handle.0).ok()?;
        let (after, _, _) = read_handle_proof_with(read_handle.0, read_usn)?;
        if !after.matches_identity_and_version(&before) {
            return None;
        }
        proof = after;
        proof.content_sha256 = Some(digest);
    }
    Some(proof)
}

/// What [`stamp_mtime_and_verify_proof`] left on an uploaded file.
#[derive(Debug)]
pub(crate) enum UploadStampOutcome {
    /// The file is the version that was sent: `proof` names it as it stays on
    /// disk once every handle of ours is closed.
    Verified {
        proof: VerifiedLocalProof,
        stamped: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// The file was the version that was sent and `stamped` says which time
    /// was written on it, but no proof could be obtained: another program
    /// holds it open for writing, the volume keeps no USN (exFAT, FAT32, a
    /// network share), or the close record could not be written. The caller
    /// records the time, never a certification.
    Unproven {
        stamped: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// The file is no longer the version that was sent, or could not be read.
    /// Nothing was written on it.
    Diverged,
    /// Another program wrote to the file just before the time was put on it,
    /// and no time could be put back that shows the edit. The file may look
    /// like the version that was sent: the caller must not record it as such.
    Unsettled,
}

/// Open an uploaded file, no-follow, to stamp and prove it. The second value
/// says whether the handle keeps writers, renames and deletes out: Windows
/// checks share modes only for handles that ask for data or delete access, so
/// `FILE_SHARE_READ` protects nothing unless `FILE_READ_DATA` is requested too.
/// When another program already writes to the file that handle is refused, and
/// an attribute-only one is returned instead.
fn open_uploaded_file(path: &Path, stamps: bool) -> Option<(SafeHandle, bool)> {
    let h_path = path_hstring(path).ok()?;
    let attributes = if stamps {
        FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0
    } else {
        FILE_READ_ATTRIBUTES.0
    };
    let open = |access: u32| {
        // SAFETY: h_path is alive for the call, OPEN_EXISTING neither creates
        // nor truncates, and the handle is moved into SafeHandle at once.
        unsafe {
            CreateFileW(
                &h_path,
                access,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .ok()
        .map(SafeHandle)
    };
    match open(attributes | FILE_READ_DATA.0 | SYNCHRONIZE.0) {
        Some(handle) => Some((handle, true)),
        None => open(attributes).map(|handle| (handle, false)),
    }
}

/// Have NTFS write now the USN close record it would otherwise write when
/// `handle` closes. A handle that changed a file leaves one more record at
/// close, so a USN read before it is already old once the handle is gone.
/// False when the volume keeps no USN journal.
fn write_usn_close_record(handle: HANDLE) -> bool {
    let mut usn: i64 = 0;
    let mut bytes_returned: u32 = 0;
    // SAFETY: handle is a live file handle, usn is a writable, aligned i64
    // whose size is passed, and bytes_returned is a valid out-parameter.
    unsafe {
        DeviceIoControl(
            handle,
            FSCTL_WRITE_USN_CLOSE_RECORD,
            None,
            0,
            Some(&mut usn as *mut _ as *mut core::ffi::c_void),
            core::mem::size_of::<i64>() as u32,
            Some(&mut bytes_returned),
            None,
        )
    }
    .is_ok()
}

/// When anything last changed on the file, as a FILETIME. Unlike the
/// modification time it is not replaced by a stamp that asks to leave it alone.
fn handle_change_time(handle: HANDLE) -> Option<i64> {
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: handle is a live file handle and basic matches FileBasicInfo.
    unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            &mut basic as *mut _ as *mut core::ffi::c_void,
            core::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .ok()?;
    Some(basic.ChangeTime)
}

/// `ChangeTime` of a [`FILE_BASIC_INFO`] that keeps the file's own value while
/// `handle` changes the rest.
const KEEP_CHANGE_TIME: i64 = -1;

/// Set the modification time, and the change time unless it is 0 (NTFS then
/// sets it to now) or [`KEEP_CHANGE_TIME`]. Other attributes stay.
fn set_handle_times(handle: HANDLE, last_write: i64, change: i64) -> bool {
    let basic = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: last_write,
        ChangeTime: change,
        FileAttributes: 0,
    };
    // SAFETY: handle has FILE_WRITE_ATTRIBUTES and basic matches FileBasicInfo.
    unsafe {
        SetFileInformationByHandle(
            handle,
            FileBasicInfo,
            &basic as *const _ as *const core::ffi::c_void,
            core::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .is_ok()
}

/// The modification time for a file edited at `edited` (a FILETIME, if known)
/// under a stamp of `server_time`: the edit's own, but always later than
/// `server_time` by more than the next cycle tolerates between two local times
/// ([`crate::sync::local_changed_since`]), or the edit would read as identical.
fn time_that_shows_the_edit(
    server_time: chrono::DateTime<chrono::Utc>,
    edited: Option<i64>,
) -> Option<i64> {
    use crate::sync_core::mtime::ModifyWindow;
    let ModifyWindow::Seconds { secs } = ModifyWindow::LOCAL else {
        return None;
    };
    let past_the_window = chrono::TimeDelta::try_seconds(i64::try_from(secs).ok()? + 1)?;
    let earliest = datetime_to_filetime_i64(server_time.checked_add_signed(past_the_window)?)?;
    Some(edited.map_or(earliest, |edited| edited.max(earliest)))
}

/// Verify that `path` is still the `expected` version, optionally apply
/// `new_mtime` via `FileBasicInfo`, and prove the result, all on one no-follow
/// handle that keeps writers out (see [`open_uploaded_file`]). The close record
/// is written before the USN is read, so the proof still names the file after
/// the handle closes.
///
/// A file another program holds open for writing is still checked and stamped,
/// so the baseline agrees with the remote's time, but it gets no proof. Nor
/// does a file on a volume without USNs: there its content is compared with the
/// digest taken when it was sent, which only a handle that keeps writers out
/// can do, so one that is being written counts as changed.
///
/// Another program that holds the file open can also write between the check and
/// the stamp, which would then hide the edit: NTFS dates a write when it is
/// made, not when the file is closed. The stamp leaves the change time alone,
/// so a change time that moved tells of that write, and the file gets a time
/// that reads as edited (see [`time_that_shows_the_edit`]). The baseline still
/// names the server's time, so the next cycle sends the file again.
///
/// Known limits: a write through a memory map moves neither time, and nothing
/// that reads metadata sees it. A write of the same size after the stamp, but
/// within the tolerance of the server's time, reads as identical, like any edit
/// that close to a sync.
pub(crate) fn stamp_mtime_and_verify_proof(
    path: &Path,
    expected: &VerifiedLocalProof,
    new_mtime: Option<chrono::DateTime<chrono::Utc>>,
) -> UploadStampOutcome {
    #[cfg(test)]
    if let Some((edit, restores)) = EDIT_UNDER_STAMP.take() {
        return stamp_while_edited(path, expected, new_mtime, edit, restores);
    }
    stamp_and_prove_with(path, expected, new_mtime, &StampCalls::real())
}

/// The calls of [`stamp_and_prove_with`] that depend on the volume or on what
/// other programs do meanwhile.
struct StampCalls<'a> {
    read_usn: &'a dyn Fn(HANDLE) -> Option<i64>,
    write_close_record: &'a dyn Fn(HANDLE) -> bool,
    change_time: &'a dyn Fn(HANDLE) -> Option<i64>,
    set_times: &'a dyn Fn(HANDLE, i64, i64) -> bool,
}

impl StampCalls<'_> {
    fn real() -> Self {
        Self {
            read_usn: &read_handle_usn,
            write_close_record: &write_usn_close_record,
            change_time: &handle_change_time,
            set_times: &set_handle_times,
        }
    }
}

#[cfg(test)]
type EditUnderStamp = (Box<dyn FnOnce()>, bool);

#[cfg(test)]
thread_local! {
    /// Taken by the next stamp on this thread: see [`stamp_while_edited`].
    pub(crate) static EDIT_UNDER_STAMP: core::cell::Cell<Option<EditUnderStamp>> =
        const { core::cell::Cell::new(None) };
}

/// Stamp `path` while `edit` runs between the check and the stamp. Without
/// `restores`, no other time can be set after the stamp.
#[cfg(test)]
fn stamp_while_edited(
    path: &Path,
    expected: &VerifiedLocalProof,
    new_mtime: Option<chrono::DateTime<chrono::Utc>>,
    edit: Box<dyn FnOnce()>,
    restores: bool,
) -> UploadStampOutcome {
    let edit = core::cell::Cell::new(Some(edit));
    let stamped = core::cell::Cell::new(false);
    let calls = StampCalls {
        read_usn: &|handle| {
            let usn = read_handle_usn(handle);
            if let Some(edit) = edit.take() {
                edit();
            }
            usn
        },
        set_times: &|handle, last_write, change| {
            (!stamped.replace(true) || restores) && set_handle_times(handle, last_write, change)
        },
        ..StampCalls::real()
    };
    stamp_and_prove_with(path, expected, new_mtime, &calls)
}

/// [`stamp_mtime_and_verify_proof`] with its `calls` passed in.
fn stamp_and_prove_with(
    path: &Path,
    expected: &VerifiedLocalProof,
    new_mtime: Option<chrono::DateTime<chrono::Utc>>,
    calls: &StampCalls,
) -> UploadStampOutcome {
    let Some((handle, writers_kept_out)) = open_uploaded_file(path, new_mtime.is_some()) else {
        return UploadStampOutcome::Diverged;
    };
    // Read before the checks: a write they miss is a change after this. The
    // change time moves in steps, and the quiet window before each send keeps
    // the file's last change out of the current one.
    let changed_before = (calls.change_time)(handle.0);
    if !writers_kept_out && changed_before.is_none() {
        return UploadStampOutcome::Diverged;
    }
    let Some((mut current, is_dir, _)) = read_handle_proof_with(handle.0, calls.read_usn) else {
        return UploadStampOutcome::Diverged;
    };
    if is_dir || current.usn != expected.usn {
        return UploadStampOutcome::Diverged;
    }
    if current.usn.is_none() {
        current.content_sha256 = writers_kept_out
            .then(|| hash_handle_sha256(handle.0).ok())
            .flatten();
        if current.content_sha256.is_none() || current.content_sha256 != expected.content_sha256 {
            return UploadStampOutcome::Diverged;
        }
    }
    if !expected.matches_identity_and_version(&current) {
        return UploadStampOutcome::Diverged;
    }
    let change = if writers_kept_out {
        0
    } else {
        KEEP_CHANGE_TIME
    };
    let stamped = new_mtime.filter(|dt| {
        datetime_to_filetime_i64(*dt).is_some_and(|ft| (calls.set_times)(handle.0, ft, change))
    });
    if let Some(server_time) = stamped.filter(|_| !writers_kept_out) {
        let changed_now = (calls.change_time)(handle.0);
        if changed_now != changed_before {
            let shown = time_that_shows_the_edit(server_time, changed_now)
                .is_some_and(|ft| (calls.set_times)(handle.0, ft, 0));
            return if shown {
                UploadStampOutcome::Unproven { stamped }
            } else {
                UploadStampOutcome::Unsettled
            };
        }
    }
    if !writers_kept_out || (stamped.is_some() && !(calls.write_close_record)(handle.0)) {
        return UploadStampOutcome::Unproven { stamped };
    }
    match read_handle_proof_with(handle.0, calls.read_usn) {
        Some((proof, _, _))
            if proof.size == expected.size
                && proof.volume_serial == expected.volume_serial
                && proof.file_index == expected.file_index
                && proof.has_authoritative_windows_proof() =>
        {
            UploadStampOutcome::Verified { proof, stamped }
        }
        _ => UploadStampOutcome::Unproven { stamped },
    }
}

/// Rename an already-open handle with `SetFileInformationByHandle(FileRenameInfo)`
/// and `ReplaceIfExists = FALSE`, never overwriting any existing target.
fn rename_handle_no_replace(handle: HANDLE, target: &Path) -> Result<(), String> {
    let abs_target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Cannot resolve target path {target:?}: {e}"))?
            .join(target)
    };
    let h_target = path_hstring(&abs_target)?;
    let wide = h_target.as_wide();
    if wide.is_empty() {
        return Err("Target path for handle rename is empty".to_string());
    }
    let name_bytes = wide
        .len()
        .checked_mul(core::mem::size_of::<u16>())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "Target path length overflows FILE_RENAME_INFO".to_string())?;
    let name_offset = core::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let total_bytes = name_offset
        .checked_add((wide.len() + 1) * core::mem::size_of::<u16>())
        .ok_or_else(|| "FILE_RENAME_INFO buffer size overflow".to_string())?;
    let total_bytes_u32 = u32::try_from(total_bytes)
        .map_err(|_| "FILE_RENAME_INFO buffer exceeds u32".to_string())?;
    let qwords = total_bytes.div_ceil(core::mem::size_of::<u64>());
    let mut buf = vec![0u64; qwords];
    let info_ptr = buf.as_mut_ptr() as *mut FILE_RENAME_INFO;
    // SAFETY: `buf` is 8-byte aligned (>= align_of::<FILE_RENAME_INFO>()),
    // zero-initialized, and large enough for header + UTF-16 name + NUL.
    unsafe {
        (*info_ptr).Anonymous.ReplaceIfExists = BOOLEAN(0);
        (*info_ptr).RootDirectory = HANDLE::default();
        (*info_ptr).FileNameLength = name_bytes;
        let dst_name = (buf.as_mut_ptr() as *mut u8).add(name_offset) as *mut u16;
        core::ptr::copy_nonoverlapping(wide.as_ptr(), dst_name, wide.len());
        *dst_name.add(wide.len()) = 0;
        SetFileInformationByHandle(
            handle,
            FileRenameInfo,
            buf.as_ptr() as *const core::ffi::c_void,
            total_bytes_u32,
        )
        .map_err(|e| {
            format!("SetFileInformationByHandle(FileRenameInfo) failed for {abs_target:?}: {e}")
        })
    }
}

fn unique_sibling_backup_path(dest_path: &Path) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dest_path.with_file_name(format!(".aeroftp_bak_{pid}_{nanos}_{seq}.aerotmp"))
}

fn discard_backup_handle(handle: SafeHandle, backup_path: &Path) {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle.0 is valid with FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | DELETE.
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) }.is_ok()
        && (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) != 0
    {
        let cleared =
            normalize_windows_file_attributes(info.dwFileAttributes & !FILE_ATTRIBUTE_READONLY.0);
        let basic = FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: cleared,
        };
        // SAFETY: handle.0 has FILE_WRITE_ATTRIBUTES and basic matches FileBasicInfo.
        let _ = unsafe {
            SetFileInformationByHandle(
                handle.0,
                FileBasicInfo,
                &basic as *const _ as *const core::ffi::c_void,
                core::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
    }
    let disp = FILE_DISPOSITION_INFO {
        DeleteFile: BOOLEAN(1),
    };
    // SAFETY: handle.0 has DELETE access; FileDispositionInfo deletes backup on close.
    let marked = unsafe {
        SetFileInformationByHandle(
            handle.0,
            FileDispositionInfo,
            &disp as *const _ as *const core::ffi::c_void,
            core::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    drop(handle);
    if marked.is_err() {
        let _ = std::fs::remove_file(backup_path);
    }
}

/// Open `staging_path` with a write/delete-exclusive (`FILE_SHARE_READ` only)
/// no-follow handle, optionally stamp `remote_mtime` on that same handle,
/// hash its exact bytes with SHA-256, and return `(handle, staged_proof)`.
/// Keeping this handle open through `FileRenameInfo` promotion prevents any
/// concurrent write or swap during promotion, and does NOT require an NTFS USN
/// so downloads on exFAT / FAT32 / network shares continue to succeed safely.
fn open_and_prepare_staging_exclusive(
    staging_path: &Path,
    remote_mtime: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(SafeHandle, VerifiedLocalProof), String> {
    let h_src = path_hstring(staging_path)?;
    // SAFETY: h_src is alive; FILE_SHARE_READ blocks concurrent writers and
    // delete/rename swaps from preparation through promotion and verification.
    let raw = unsafe {
        CreateFileW(
            &h_src,
            FILE_READ_DATA.0
                | FILE_READ_ATTRIBUTES.0
                | FILE_WRITE_ATTRIBUTES.0
                | DELETE.0
                | SYNCHRONIZE.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|e| {
        format!(
            "Cannot lock staged download {}: {e}",
            staging_path.display()
        )
    })?;
    let handle = SafeHandle(raw);
    if let Some(dt) = remote_mtime {
        if let Some(ft) = datetime_to_filetime_i64(dt) {
            let basic = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: ft,
                ChangeTime: 0,
                FileAttributes: 0,
            };
            // SAFETY: handle.0 has FILE_WRITE_ATTRIBUTES and basic matches FileBasicInfo.
            let _ = unsafe {
                SetFileInformationByHandle(
                    handle.0,
                    FileBasicInfo,
                    &basic as *const _ as *const core::ffi::c_void,
                    core::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            };
        }
    }
    let Some((mut staged_proof, is_dir, _)) = read_handle_proof(handle.0) else {
        return Err("Failed to capture staged download proof on exclusive handle".to_string());
    };
    if is_dir {
        return Err(
            "Staged download resolved to a directory; original destination preserved".to_string(),
        );
    }
    let digest = hash_handle_sha256(handle.0)?;
    staged_proof.content_sha256 = Some(digest);
    Ok((handle, staged_proof))
}

/// Verify the promoted staging handle, close it so NTFS flushes any
/// `USN_REASON_CLOSE` record from `FileBasicInfo` / `FileRenameInfo`, then
/// immediately reopen `dest_path` under a read-shared (`FILE_SHARE_READ` only,
/// no-follow) handle to capture the final post-close USN AND re-verify the
/// full SHA-256 content hash against `staged_proof`.
///
/// Closing the read-only verification handle does not emit `USN_REASON_CLOSE`,
/// so the returned USN matches what the certification will later observe.
fn verify_promoted_staging_handle(
    staging_handle: SafeHandle,
    dest_path: &Path,
    staged_proof: &VerifiedLocalProof,
) -> Result<VerifiedLocalProof, String> {
    let Some((pre_close, is_dir, _)) = read_handle_proof(staging_handle.0) else {
        return Err("Failed to verify installed download proof on protected handle".to_string());
    };
    if is_dir || !pre_close.matches_identity_and_version(staged_proof) {
        return Err(
            "Download destination diverged before handle close; certification withheld".to_string(),
        );
    }
    // Release the promotion handle so NTFS commits its final USN_REASON_CLOSE
    // record before we capture the authoritative post-close proof.
    drop(staging_handle);

    let h_dest = path_hstring(dest_path)?;
    // SAFETY: h_dest is alive; FILE_SHARE_READ blocks concurrent writers and
    // renames while we capture the final post-close USN and re-verify SHA-256.
    // Opening with read-only access avoids emitting another USN_REASON_CLOSE.
    let post_raw = unsafe {
        CreateFileW(
            &h_dest,
            FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|e| {
        format!(
            "Failed to reopen installed download {} for post-close verification: {e}",
            dest_path.display()
        )
    })?;
    let post_handle = SafeHandle(post_raw);
    let Some((mut post_close, post_is_dir, _)) = read_handle_proof(post_handle.0) else {
        return Err("Failed to capture post-close installed download proof".to_string());
    };
    let post_digest = hash_handle_sha256(post_handle.0)?;
    post_close.content_sha256 = Some(post_digest);
    drop(post_handle);

    if post_is_dir
        || !post_close.matches_identity_and_version(&pre_close)
        || !staged_proof.matches_post_close_install(&post_close)
    {
        return Err(
            "Download destination diverged after install; certification withheld".to_string(),
        );
    }
    if let (Some(pre_usn), Some(post_usn)) = (pre_close.usn, post_close.usn) {
        if post_usn < pre_usn {
            return Err(
                "Download destination USN regressed after handle close; certification withheld"
                    .to_string(),
            );
        }
    }
    Ok(post_close)
}

struct WindowsTransactionalReplace<'a> {
    staging_path: &'a Path,
    dest_path: &'a Path,
    backup_path: PathBuf,
    remote_mtime: Option<chrono::DateTime<chrono::Utc>>,
    staging_handle: Option<SafeHandle>,
}

struct WindowsBackupToken {
    handle: SafeHandle,
    backup_path: PathBuf,
}

impl TransactionalReplaceOps for WindowsTransactionalReplace<'_> {
    type BackupToken = WindowsBackupToken;

    fn prepare_staging(&mut self) -> Result<VerifiedLocalProof, String> {
        let (handle, staged_proof) =
            open_and_prepare_staging_exclusive(self.staging_path, self.remote_mtime)?;
        self.staging_handle = Some(handle);
        Ok(staged_proof)
    }

    fn verify_and_backup_destination(
        &mut self,
        expected: &VerifiedLocalProof,
    ) -> Result<Self::BackupToken, String> {
        if !expected.has_authoritative_windows_proof() && expected.content_sha256.is_none() {
            return Err(
                "Original destination proof lacks both NTFS USN and content hash; destination preserved"
                    .to_string(),
            );
        }
        let h_dst = path_hstring(self.dest_path)?;
        // SAFETY: FILE_SHARE_READ ONLY (no FILE_WRITE_DATA, no FILE_SHARE_WRITE,
        // no FILE_SHARE_DELETE) prevents concurrent writes, renames, or deletes
        // while we verify identity/USN (or SHA-256 content hash when no USN
        // exists) and move this exact handle to the pre-recorded backup path.
        let raw = unsafe {
            CreateFileW(
                &h_dst,
                FILE_READ_DATA.0
                    | FILE_READ_ATTRIBUTES.0
                    | FILE_WRITE_ATTRIBUTES.0
                    | DELETE.0
                    | SYNCHRONIZE.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| {
            format!(
                "Cannot lock download destination {} for transactional replace: {e}",
                self.dest_path.display()
            )
        })?;
        let handle = SafeHandle(raw);
        let Some((mut current, is_dir, _)) = read_handle_proof(handle.0) else {
            return Err(
                "Download destination could not be verified on handle; local file preserved"
                    .to_string(),
            );
        };
        if !is_dir && !expected.has_authoritative_windows_proof() {
            current.content_sha256 = Some(hash_handle_sha256(handle.0)?);
        }
        if is_dir || !expected.matches_for_download_replace(&current) {
            return Err(
                "Download destination changed concurrently during download; local edit preserved"
                    .to_string(),
            );
        }
        let backup_path = self.backup_path.clone();
        rename_handle_no_replace(handle.0, &backup_path).map_err(|e| {
            format!(
                "Cannot move verified destination to recoverable backup; original untouched: {e}"
            )
        })?;
        Ok(WindowsBackupToken {
            handle,
            backup_path,
        })
    }

    fn promote_staging_to_destination(&mut self) -> Result<(), String> {
        let Some(handle) = self.staging_handle.as_ref() else {
            return Err("Staged download handle missing before promotion".to_string());
        };
        // Rename the STILL-OPEN exclusive handle so no writer can open dest_path
        // for writing between promotion and installed-proof verification.
        rename_handle_no_replace(handle.0, self.dest_path)
            .map_err(|e| format!("FileRenameInfo promotion failed (ReplaceIfExists=FALSE): {e}"))
    }

    fn rollback_backup_to_destination(
        &mut self,
        backup: &mut Self::BackupToken,
    ) -> Result<(), String> {
        rename_handle_no_replace(backup.handle.0, self.dest_path)
    }

    fn verify_installed_destination(
        &mut self,
        staged_proof: &VerifiedLocalProof,
    ) -> Result<VerifiedLocalProof, String> {
        let Some(handle) = self.staging_handle.take() else {
            return Err("Staged download handle missing after promotion".to_string());
        };
        verify_promoted_staging_handle(handle, self.dest_path, staged_proof)
    }

    fn destination_still_matches(&mut self, expected: &VerifiedLocalProof) -> bool {
        capture_local_proof(self.dest_path)
            .is_some_and(|current| expected.matches_for_download_replace(&current))
    }

    fn verify_restored_backup(
        &mut self,
        backup: &Self::BackupToken,
        expected: &VerifiedLocalProof,
    ) -> bool {
        // `backup.handle` kept FILE_SHARE_READ (exclusive against all external
        // writers/deletes) across both our backup rename and rollback rename.
        // NTFS renames advance USN, so verify identity + size + mtime +
        // post-rename USN (or exact SHA-256 content hash when no USN exists) on
        // the protected handle AND confirm `dest_path` resolves to that exact
        // handle identity.
        let Some((mut restored, is_dir, _)) = read_handle_proof(backup.handle.0) else {
            return false;
        };
        if is_dir {
            return false;
        }
        if !expected.has_authoritative_windows_proof() {
            let Ok(digest) = hash_handle_sha256(backup.handle.0) else {
                return false;
            };
            restored.content_sha256 = Some(digest);
        }
        if !expected.matches_for_rollback_restore(&restored) {
            return false;
        }
        capture_local_proof(self.dest_path).is_some_and(|dest_proof| {
            dest_proof.volume_serial == restored.volume_serial
                && dest_proof.file_index == restored.file_index
                && (!expected.has_authoritative_windows_proof() || dest_proof.usn == restored.usn)
        })
    }

    fn backup_location(&self, backup: &Self::BackupToken) -> String {
        backup.backup_path.display().to_string()
    }

    fn discard_backup(&mut self, backup: Self::BackupToken) {
        discard_backup_handle(backup.handle, &backup.backup_path);
    }

    fn preserve_backup(&mut self, backup: Self::BackupToken) {
        drop(backup.handle);
    }

    fn cleanup_staging(&mut self) {
        // Release the exclusive handle before removing the staging file.
        self.staging_handle.take();
        let _ = std::fs::remove_file(self.staging_path);
    }
}

/// Install a staged download file onto `dest_path` transactionally while
/// preserving any concurrently created or modified local file and NEVER writing
/// destructively in place onto an existing original:
/// - Both `expected_pre = None` and `expected_pre = Some(pre)` hold a
///   write/delete-exclusive (`FILE_SHARE_READ` only) handle on `staging_path`
///   from mtime-stamping through `FileRenameInfo` (`ReplaceIfExists = FALSE`)
///   promotion and installed-proof USN capture, preventing any concurrent
///   metadata-preserving edit between promotion and verification.
/// - When `expected_pre` is `Some(pre)`, `dest_path` is locked exclusively with
///   `FILE_SHARE_READ` (no `FILE_WRITE_DATA`), verified against `pre`, moved to
///   a recoverable sibling backup via `FileRenameInfo`, rolled back and verified
///   while the backup handle still guards it on any failure, and discarded only
///   after post-install verification succeeds.
pub(crate) fn install_staged_download_preserving_concurrent_changes(
    staging_path: &Path,
    dest_path: &Path,
    expected_pre: Option<&VerifiedLocalProof>,
    remote_mtime: Option<chrono::DateTime<chrono::Utc>>,
    backup_path: Option<&Path>,
) -> Result<VerifiedLocalProof, TransactionalReplaceError> {
    let cleanup = |p: &Path| {
        let _ = std::fs::remove_file(p);
    };
    let unrecovered_pre = |message: String| TransactionalReplaceError::Unrecovered {
        message,
        backup_path: None,
        destination_mutated: false,
    };
    let unrecovered_mutated = |message: String| TransactionalReplaceError::Unrecovered {
        message,
        backup_path: None,
        destination_mutated: true,
    };
    match expected_pre {
        None => {
            let (staging_handle, staged_proof) =
                open_and_prepare_staging_exclusive(staging_path, remote_mtime)
                    .inspect_err(|_| cleanup(staging_path))
                    .map_err(unrecovered_pre)?;
            if let Err(e) = rename_handle_no_replace(staging_handle.0, dest_path) {
                drop(staging_handle);
                cleanup(staging_path);
                if dest_path.exists() {
                    return Err(unrecovered_pre(
                        "Download destination was created concurrently; local file preserved"
                            .to_string(),
                    ));
                }
                return Err(unrecovered_pre(format!("Download install failed: {e}")));
            }
            verify_promoted_staging_handle(staging_handle, dest_path, &staged_proof)
                .map_err(unrecovered_mutated)
        }
        Some(expected) => {
            let mut ops = WindowsTransactionalReplace {
                staging_path,
                dest_path,
                backup_path: backup_path
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| unique_sibling_backup_path(dest_path)),
                remote_mtime,
                staging_handle: None,
            };
            run_transactional_replace(&mut ops, expected)
        }
    }
}

fn open_existing_handle(
    path: &Path,
    desired_access: u32,
    extra_flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> Result<SafeHandle, String> {
    let h_path = path_hstring(path)?;
    // SAFETY: h_path remains alive for the call, all share modes are explicit,
    // OPEN_EXISTING cannot create or truncate a file, and the returned handle is
    // immediately moved into SafeHandle. BACKUP_SEMANTICS permits directories.
    let handle = unsafe {
        CreateFileW(
            &h_path,
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | extra_flags,
            None,
        )
        .map_err(|e| format!("CreateFileW failed for {path:?}: {e}"))?
    };
    Ok(SafeHandle(handle))
}

/// Opens an existing item, never through a link, to change its cloud state.
///
/// Windows refuses write access to the data of a read-only file, and the Cloud
/// Filter calls accept `WRITE_DAC` in its place. That is asked for only after a
/// refusal, so every other item is opened as before, and the read-only
/// attribute is never lifted: a stop halfway would leave the file changed.
fn open_for_cloud_change(
    path: &Path,
    extra_access: u32,
    share_mode: FILE_SHARE_MODE,
    flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> Result<SafeHandle, String> {
    let h_path = path_hstring(path)?;
    let open = |access: u32| {
        // SAFETY: h_path outlives the call, OPEN_EXISTING cannot create or
        // truncate, and the handle is moved into SafeHandle at once.
        unsafe {
            CreateFileW(
                &h_path,
                access | extra_access,
                share_mode,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | flags,
                None,
            )
        }
        .map(SafeHandle)
    };
    match open(GENERIC_READ.0 | GENERIC_WRITE.0) {
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            open(GENERIC_READ.0 | WRITE_DAC.0)
        }
        opened => opened,
    }
    .map_err(|e| format!("CreateFileW failed for {path:?}: {e}"))
}

/// [`open_for_cloud_change`] for the calls that let others use the item.
fn open_shared_for_cloud_change(path: &Path) -> Result<SafeHandle, String> {
    open_for_cloud_change(
        path,
        0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_FLAG_BACKUP_SEMANTICS,
    )
}

fn path_dir_identity(path: &Path) -> Result<DirIdentity, String> {
    let handle = open_existing_handle(path, FILE_READ_ATTRIBUTES.0, FILE_FLAG_OPEN_REPARSE_POINT)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle.0 is a live no-follow handle and info is a writable,
    // properly aligned BY_HANDLE_FILE_INFORMATION out-parameter.
    unsafe {
        GetFileInformationByHandle(handle.0, &mut info)
            .map_err(|e| format!("GetFileInformationByHandle failed for {path:?}: {e}"))?;
    }
    Ok((
        info.dwVolumeSerialNumber,
        ((info.nFileIndexHigh as i64) << 32) | info.nFileIndexLow as i64,
    ))
}

fn paths_match(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (path_dir_identity(left), path_dir_identity(right)) {
        (Ok(left_id), Ok(right_id)) => left_id == right_id,
        _ => false,
    }
}

fn file_attributes(path: &Path) -> Result<u32, String> {
    let h_path = path_hstring(path)?;
    // SAFETY: h_path is a live NUL-terminated path for the duration of the call.
    let attributes = unsafe { GetFileAttributesW(&h_path) };
    if attributes == INVALID_FILE_ATTRIBUTES {
        return Err(format!(
            "GetFileAttributesW failed for {path:?}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(attributes)
}

fn set_file_attributes(path: &Path, attributes: u32) -> Result<(), String> {
    let h_path = path_hstring(path)?;
    // SAFETY: h_path remains alive for the call and attributes is a plain flags
    // value derived from the existing attributes with only the requested bits changed.
    unsafe {
        SetFileAttributesW(&h_path, FILE_FLAGS_AND_ATTRIBUTES(attributes))
            .map_err(|e| format!("SetFileAttributesW failed for {path:?}: {e}"))?;
    }
    Ok(())
}

/// The user this process runs as, as the text of a SID.
pub(crate) fn current_user_sid() -> Result<String, String> {
    // SAFETY: raw is a live out-parameter and GetCurrentProcess returns the
    // current process pseudo-handle, which is valid for OpenProcessToken.
    let token = unsafe {
        let mut raw = HANDLE(core::ptr::null_mut());
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw)
            .map_err(|e| format!("OpenProcessToken failed: {e}"))?;
        TokenHandle(raw)
    };

    let mut needed: u32 = 0;
    // SAFETY: the first GetTokenInformation call only sizes the buffer. None and
    // zero are the documented sizing inputs, and needed is a live out-parameter.
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut needed);
    }
    if (needed as usize) < core::mem::size_of::<TOKEN_USER>() {
        return Err(format!(
            "GetTokenInformation reported an implausible TOKEN_USER size ({needed})"
        ));
    }

    let words = (needed as usize).div_ceil(core::mem::size_of::<u64>());
    let mut buffer = vec![0u64; words];
    // SAFETY: buffer is 8-byte aligned, writable for needed bytes, and large
    // enough for TOKEN_USER plus its SID. needed remains a live out-parameter.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
            needed,
            &mut needed,
        )
        .map_err(|e| format!("GetTokenInformation(TokenUser) failed: {e}"))?;
    }

    // SAFETY: buffer has alignment at least that of TOKEN_USER and was filled by
    // GetTokenInformation(TokenUser). The SID pointer remains owned by buffer.
    let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
    if user.User.Sid.is_invalid() {
        return Err("GetTokenInformation returned a null user SID".to_string());
    }

    let mut wide = PWSTR::null();
    // SAFETY: user.User.Sid is a valid SID owned by buffer and wide is a live
    // out-parameter. The returned string is immediately wrapped for LocalFree.
    unsafe {
        ConvertSidToStringSidW(user.User.Sid, &mut wide)
            .map_err(|e| format!("ConvertSidToStringSidW failed: {e}"))?;
    }
    let wide = LocalSidString(wide);
    if wide.0.is_null() {
        return Err("ConvertSidToStringSidW returned a null string".to_string());
    }
    // SAFETY: wide.0 is a NUL-terminated UTF-16 string allocated by
    // ConvertSidToStringSidW and remains alive until after this copy completes.
    unsafe { wide.0.to_string() }.map_err(|e| format!("invalid UTF-16 user SID: {e}"))
}

fn buffer_from_bytes(bytes: &[u8]) -> Result<IBuffer, String> {
    let writer = DataWriter::new().map_err(|e| format!("DataWriter::new failed: {e}"))?;
    writer
        .WriteBytes(bytes)
        .map_err(|e| format!("DataWriter::WriteBytes failed: {e}"))?;
    writer
        .DetachBuffer()
        .map_err(|e| format!("DataWriter::DetachBuffer failed: {e}"))
}

fn bytes_from_buffer(buffer: &IBuffer) -> Result<Vec<u8>, String> {
    let len = buffer
        .Length()
        .map_err(|e| format!("IBuffer::Length failed: {e}"))? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    let reader = DataReader::FromBuffer(buffer)
        .map_err(|e| format!("DataReader::FromBuffer failed: {e}"))?;
    let mut bytes = vec![0u8; len];
    reader
        .ReadBytes(&mut bytes)
        .map_err(|e| format!("DataReader::ReadBytes failed: {e}"))?;
    Ok(bytes)
}

/// Enumerates WinRT registrations. The caller must hold a ComApartmentGuard.
fn registered_packaged_roots() -> Result<Vec<RegisteredPackagedRoot>, String> {
    let roots = StorageProviderSyncRootManager::GetCurrentSyncRoots()
        .map_err(|e| format!("GetCurrentSyncRoots failed: {e}"))?;
    let count = roots
        .Size()
        .map_err(|e| format!("GetCurrentSyncRoots Size failed: {e}"))?;
    let mut result = Vec::new();
    for index in 0..count {
        let root = roots
            .GetAt(index)
            .map_err(|e| format!("GetCurrentSyncRoots GetAt({index}) failed: {e}"))?;
        let id = match root.Id() {
            Ok(id) => id.to_string(),
            Err(e) => {
                warn!("Skipping sync root with unreadable id at index {index}: {e}");
                continue;
            }
        };
        let path = match root.Path().and_then(|folder| folder.Path()) {
            Ok(path) => PathBuf::from(path.to_string()),
            Err(e) => {
                warn!("Skipping sync root {id:?} with unreadable path: {e}");
                continue;
            }
        };
        // A foreign provider is allowed to have no context. Empty context must
        // never abort iteration or become evidence of ownership.
        let context = match root.Context() {
            Ok(buffer) => match bytes_from_buffer(&buffer) {
                Ok(bytes) => bytes,
                Err(e) => {
                    warn!("Treating unreadable context for sync root {id:?} as empty: {e}");
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        result.push(RegisteredPackagedRoot { id, path, context });
    }
    Ok(result)
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

/// Whether `code`, from a failed `CfGetSyncRootInfoByPath`, says that `path` is
/// in no sync root.
///
/// Windows attaches its cloud filter to a disk when the first root is registered
/// there. Until then nothing answers the question and it fails as an invalid
/// function, on every folder of the disk: that is a computer where no cloud
/// program is set up. A folder that is, or is inside, a cloud placeholder has or
/// had a root, so there the same answer stays unknown.
pub(crate) fn says_no_sync_root(path: &Path, code: HRESULT) -> bool {
    code == HRESULT::from_win32(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT.0)
        || (code == HRESULT::from_win32(ERROR_INVALID_FUNCTION.0)
            && matches!(is_in_a_placeholder(path), Ok(false)))
}

/// Whether `path` or a folder above it has a cloud tag.
fn is_in_a_placeholder(path: &Path) -> Result<bool, String> {
    let _exposed = ExposedPlaceholders::on_this_thread()?;
    for folder in path.ancestors() {
        if file_attributes(folder)? & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            && is_cloud_files_reparse_tag(reparse_tag(folder)?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The disk of `folder` is one where no program registered a cloud folder since
/// Windows started: there the question of `query_sync_root_by_path` has no answer.
#[cfg(test)]
pub(crate) fn assert_no_cloud_program_on_the_disk_of(folder: &Path) {
    let mut buffer = [0u64; 1024];
    let mut returned = 0u32;
    // SAFETY: buffer is writable for the length given, returned is a live
    // out-parameter, and the path outlives the call.
    let answer = unsafe {
        CfGetSyncRootInfoByPath(
            &path_hstring(folder).unwrap(),
            CF_SYNC_ROOT_INFO_STANDARD,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            core::mem::size_of_val(&buffer) as u32,
            Some(&mut returned),
        )
    };
    assert_eq!(
        answer.map_err(|e| e.code()),
        Err(HRESULT::from_win32(ERROR_INVALID_FUNCTION.0)),
        "setup: no cloud program on the disk of {folder:?}"
    );
}

/// Queries the root containing path, which can be an ancestor root.
fn query_sync_root_by_path(path: &Path) -> Result<Option<SyncRootStandardInfo>, String> {
    let h_path = path_hstring(path)?;
    let header = core::mem::size_of::<CF_SYNC_ROOT_STANDARD_INFO>();
    let capacity = header + MAX_SYNC_ROOT_IDENTITY as usize;
    // u64 storage supplies the alignment required by CF_SYNC_ROOT_STANDARD_INFO.
    let mut buffer = vec![0u64; capacity.div_ceil(core::mem::size_of::<u64>())];
    let mut returned: u32 = 0;

    // SAFETY: buffer is writable for capacity bytes and aligned for the standard
    // info header. returned is a live out-parameter and h_path outlives the call.
    let query = unsafe {
        CfGetSyncRootInfoByPath(
            &h_path,
            CF_SYNC_ROOT_INFO_STANDARD,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            capacity as u32,
            Some(&mut returned),
        )
    };
    if let Err(e) = query {
        if says_no_sync_root(path, e.code()) {
            return Ok(None);
        }
        return Err(format!("CfGetSyncRootInfoByPath failed for {path:?}: {e}"));
    }

    // SAFETY: buffer contains capacity initialized bytes. Only the prefix reported
    // by the API is parsed, and parse_sync_root_identity validates all bounds.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            buffer.as_ptr() as *const u8,
            buffer.len() * core::mem::size_of::<u64>(),
        )
    };
    let len_offset = core::mem::offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentityLength);
    let identity_offset = core::mem::offset_of!(CF_SYNC_ROOT_STANDARD_INFO, SyncRootIdentity);
    let identity = parse_sync_root_identity(
        bytes,
        returned,
        len_offset,
        identity_offset,
        MAX_SYNC_ROOT_IDENTITY,
    )?;

    // SAFETY: buffer is u64-aligned and large enough for the complete header.
    // parse_sync_root_identity accepted the returned header and identity bounds.
    let standard = unsafe { &*(buffer.as_ptr() as *const CF_SYNC_ROOT_STANDARD_INFO) };
    Ok(Some(SyncRootStandardInfo {
        root_file_id: standard.SyncRootFileId,
        provider_name: wide_to_string(&standard.ProviderName),
        provider_version: wide_to_string(&standard.ProviderVersion),
        identity,
        provider_status: standard.ProviderStatus.0,
    }))
}

fn exact_root(path: &Path, info: &SyncRootStandardInfo) -> Result<bool, String> {
    let own_identity = path_dir_identity(path)?;
    Ok(path_is_the_root_itself(info.root_file_id, own_identity.1))
}

/// Verifies both WinRT ownership and the standard-info identity at the exact root.
fn verify_registered_root(root: &RegisteredPackagedRoot, user_sid: &str) -> Result<bool, String> {
    if !matches!(
        classify_packaged_root(Some(&root.id), &root.context, Some(user_sid)),
        PackagedRootOwnership::Ours
    ) {
        return Ok(false);
    }
    let Some(info) = query_sync_root_by_path(&root.path)? else {
        return Ok(false);
    };
    if !exact_root(&root.path, &info)? {
        return Ok(false);
    }
    if info.identity != root.context {
        return Ok(false);
    }
    Ok(matches!(
        classify_packaged_root(Some(&root.id), &info.identity, Some(user_sid)),
        PackagedRootOwnership::Ours
    ))
}

/// Refuses every dehydration request. This static table never frees callback
/// state while a connection is active.
unsafe extern "system" fn on_notify_dehydrate(
    callback_info: *const CF_CALLBACK_INFO,
    _callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    if callback_info.is_null() {
        return;
    }
    // SAFETY: callback_info is supplied by cldapi for the duration of this callback.
    let info = unsafe { &*callback_info };
    let op_info = CF_OPERATION_INFO {
        StructSize: core::mem::size_of::<CF_OPERATION_INFO>() as u32,
        Type: CF_OPERATION_TYPE_ACK_DEHYDRATE,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        CorrelationVector: info.CorrelationVector,
        SyncStatus: core::ptr::null(),
        RequestKey: info.RequestKey,
    };
    let mut op_params = CF_OPERATION_PARAMETERS {
        ParamSize: core::mem::size_of::<CF_OPERATION_PARAMETERS>() as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            AckDehydrate: CF_OPERATION_PARAMETERS_0_1 {
                Flags: CF_OPERATION_ACK_DEHYDRATE_FLAGS(0),
                CompletionStatus: NTSTATUS(dehydrate_refusal_ntstatus()),
                FileIdentity: info.FileIdentity,
                FileIdentityLength: info.FileIdentityLength,
            },
        },
    };
    // SAFETY: op_info and op_params are initialized stack values for
    // CF_OPERATION_TYPE_ACK_DEHYDRATE. Identity pointers remain owned by cldapi
    // for this callback and are used only for the duration of CfExecute.
    let _ = unsafe { CfExecute(&op_info, &mut op_params) };
}

static CALLBACK_TABLE: [CF_CALLBACK_REGISTRATION; 2] = [
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE,
        Callback: Some(on_notify_dehydrate),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NONE,
        Callback: None,
    },
];

fn connect_root(path: &Path) -> Result<CF_CONNECTION_KEY, String> {
    let h_path = path_hstring(path)?;
    // SAFETY: h_path and the static callback table outlive the call. The table's
    // terminator is valid and no callback context pointer is supplied.
    unsafe {
        CfConnectSyncRoot(&h_path, CALLBACK_TABLE.as_ptr(), None, CF_CONNECT_FLAG_NONE)
            .map_err(|e| format!("CfConnectSyncRoot failed for {path:?}: {e}"))
    }
}

fn disconnect_key(key: CF_CONNECTION_KEY, path: &Path) -> Result<(), String> {
    // SAFETY: key is a connection key returned by CfConnectSyncRoot and is
    // disconnected at most once by the serialized connection-state transitions.
    unsafe {
        CfDisconnectSyncRoot(key)
            .map_err(|e| format!("CfDisconnectSyncRoot failed for {path:?}: {e}"))
    }
}

fn query_provider_status(key: CF_CONNECTION_KEY) -> Result<u32, String> {
    // SAFETY: key is a live connection key owned by ACTIVE_CONNECTIONS or a
    // temporary clear-status connection in this module.
    unsafe {
        CfQuerySyncProviderStatus(key)
            .map(|status| status.0)
            .map_err(|e| format!("CfQuerySyncProviderStatus failed: {e}"))
    }
}

fn update_provider_status(key: CF_CONNECTION_KEY, status: u32) -> Result<(), String> {
    // SAFETY: key is live and status is a plain CF_SYNC_PROVIDER_STATUS value.
    unsafe {
        CfUpdateSyncProviderStatus(key, CF_SYNC_PROVIDER_STATUS(status))
            .map_err(|e| format!("CfUpdateSyncProviderStatus failed: {e}"))
    }
}

/// The only writer of a root's provider status. Called last, after the marks of
/// the items, it reads the status back through the connection and through the
/// folder, writes once more if either still disagrees, and logs every change.
fn publish_root_status(key: CF_CONNECTION_KEY, root: &Path, desired: u32) -> Result<(), String> {
    let read = || -> Result<(u32, Option<u32>), String> {
        let by_folder = query_sync_root_by_path(root)?.map(|info| info.provider_status);
        Ok((query_provider_status(key)?, by_folder))
    };
    let holds = |(by_key, by_folder): (u32, Option<u32>)| {
        by_key == desired && by_folder.is_none_or(|status| status == desired)
    };
    let before = read();
    if matches!(before, Ok(now) if holds(now)) {
        return Ok(());
    }
    update_provider_status(key, desired)?;
    let mut after = read();
    if !matches!(after, Ok(now) if holds(now)) {
        update_provider_status(key, desired)?;
        after = read();
    }
    if matches!(after, Ok(now) if holds(now)) {
        info!("Packaged root {root:?} status {before:x?} -> 0x{desired:x}");
    } else {
        warn!(
            "Packaged root {root:?} status 0x{desired:x} not confirmed: {before:x?} -> {after:x?}"
        );
    }
    Ok(())
}

fn reparse_tag(path: &Path) -> Result<u32, String> {
    let handle = open_existing_handle(path, FILE_READ_ATTRIBUTES.0, FILE_FLAG_OPEN_REPARSE_POINT)?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: handle.0 is open with FILE_FLAG_OPEN_REPARSE_POINT, so this query
    // cannot follow a link. info is writable and its exact size is supplied.
    unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileAttributeTagInfo,
            &mut info as *mut FILE_ATTRIBUTE_TAG_INFO as *mut core::ffi::c_void,
            core::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
        .map_err(|e| format!("GetFileInformationByHandleEx failed for {path:?}: {e}"))?;
    }
    Ok(info.ReparseTag)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeWalkMode {
    Sync,
    Restore,
}

/// Classifies one entry of `root` without following it. Cloud placeholders are
/// accepted only when their containing root file id is the root being processed.
fn classify_tree_entry(
    root: &Path,
    path: &Path,
    root_file_id: i64,
    mode: TreeWalkMode,
) -> Result<Option<TreeEntry>, String> {
    // Not being able to see a foreign cloud folder is an error, not a plain
    // folder: nothing is converted, marked or restored on a guess.
    let _exposed = ExposedPlaceholders::on_this_thread()?;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| format!("symlink_metadata failed for {path:?}: {e}"))?;
    let relative = relative_identity_path(root, path);
    let attributes = file_attributes(path)?;
    let is_reparse = attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    let mut is_symlink_or_foreign = metadata.file_type().is_symlink();
    let mut is_placeholder = false;

    if is_reparse {
        let tag = reparse_tag(path)?;
        if is_cloud_files_reparse_tag(tag) {
            match query_sync_root_by_path(path)? {
                Some(info) if path_is_the_root_itself(info.root_file_id, root_file_id) => {
                    is_placeholder = true;
                }
                _ => is_symlink_or_foreign = true,
            }
        } else {
            is_symlink_or_foreign = true;
        }
    }

    let skip = match mode {
        TreeWalkMode::Sync => should_skip_tree_entry_for_sync(&relative, is_symlink_or_foreign),
        TreeWalkMode::Restore => {
            should_skip_tree_entry_for_restore(&relative, is_symlink_or_foreign)
        }
    };
    if skip {
        return Ok(None);
    }

    Ok(Some(TreeEntry {
        path: path.to_path_buf(),
        is_dir: metadata.is_dir(),
        is_placeholder,
    }))
}

/// Collects descendants before any conversion so a scan failure cannot leave a
/// partially planned walk. Reparse classification never follows its target.
/// When `filter` is `Some`, entries excluded by `excluded_folders`,
/// `exclude_patterns`, or `.aeroignore` are skipped (and `WalkOnly` directories
/// are traversed without adding the directory itself to the convert/in-sync set).
fn collect_tree_entries(
    walk_base: &Path,
    sync_root: &Path,
    root_file_id: i64,
    filter: Option<&CombinedSyncTreeFilter>,
    mode: TreeWalkMode,
) -> Result<Vec<TreeEntry>, String> {
    let mut entries = Vec::new();
    let mut pending = vec![walk_base.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let read_dir = std::fs::read_dir(&directory)
            .map_err(|e| format!("read_dir failed for {directory:?}: {e}"))?;
        for item in read_dir {
            let item = item.map_err(|e| format!("read_dir entry failed for {directory:?}: {e}"))?;
            let path = item.path();
            if let Some(entry) = classify_tree_entry(sync_root, &path, root_file_id, mode)? {
                let disposition = match filter {
                    Some(f) => f.disposition(sync_root, &entry.path, entry.is_dir),
                    None => PackagedTreeSyncDisposition::Include,
                };
                match disposition {
                    PackagedTreeSyncDisposition::Skip => continue,
                    PackagedTreeSyncDisposition::WalkOnly => {
                        if entry.is_dir {
                            pending.push(entry.path);
                        }
                    }
                    PackagedTreeSyncDisposition::Include => {
                        if entry.is_dir {
                            pending.push(entry.path.clone());
                        }
                        entries.push(entry);
                    }
                }
            }
        }
    }
    Ok(entries)
}

fn relative_identity_path(root: &Path, path: &Path) -> String {
    relative_path_under_root(root, path).unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn convert_to_placeholder(
    root: &Path,
    path: &Path,
    is_dir: bool,
    mark_in_sync: bool,
) -> Result<ConvertDisposition, String> {
    let identity = placeholder_identity_bytes(&relative_identity_path(root, path));
    let identity_len = u32::try_from(identity.len())
        .map_err(|_| format!("placeholder identity is too long for {path:?}"))?;
    let handle = open_shared_for_cloud_change(path)?;
    let flags = CF_CONVERT_FLAGS(convert_placeholder_flags(is_dir, mark_in_sync));
    let mut usn: i64 = 0;
    // SAFETY: handle.0 is a live OPEN_EXISTING no-follow handle opened for this
    // change. identity is live for the call, usn is writable, and no overlapped
    // operation or delete-on-close behavior is requested.
    let result = unsafe {
        CfConvertToPlaceholder(
            handle.0,
            Some(identity.as_ptr() as *const core::ffi::c_void),
            identity_len,
            flags,
            Some(&mut usn),
            None,
        )
    };
    match result {
        Ok(()) => Ok(ConvertDisposition::Converted),
        Err(e) => match convert_hr_disposition(e.code().0) {
            ConvertDisposition::AlreadyPlaceholder => Ok(ConvertDisposition::AlreadyPlaceholder),
            ConvertDisposition::Converted => Ok(ConvertDisposition::Converted),
            ConvertDisposition::Failed => {
                Err(format!("CfConvertToPlaceholder failed for {path:?}: {e}"))
            }
        },
    }
}

/// Whether `path` itself, never what a link names, is a placeholder marked as
/// in sync. Not being able to see the mark is an error, not "not marked".
fn is_marked_in_sync(path: &Path) -> Result<bool, String> {
    let _exposed = ExposedPlaceholders::on_this_thread()?;
    let attributes = file_attributes(path)?;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return Ok(false);
    }
    let tag = reparse_tag(path)?;
    // SAFETY: a pure computation on two values.
    let state = unsafe { CfGetPlaceholderStateFromAttributeTag(attributes, tag) };
    Ok(state.0 & CF_PLACEHOLDER_STATE_IN_SYNC.0 != 0)
}

fn set_in_sync_state(path: &Path, state: CF_IN_SYNC_STATE) -> Result<(), String> {
    let handle = open_existing_handle(path, FILE_WRITE_ATTRIBUTES.0, FILE_FLAG_OPEN_REPARSE_POINT)?;
    // SAFETY: handle.0 is a live no-follow handle opened for FILE_WRITE_ATTRIBUTES.
    // The flags and optional USN pointer follow the synchronous CfSetInSyncState contract.
    unsafe {
        CfSetInSyncState(handle.0, state, CF_SET_IN_SYNC_FLAGS(0), None)
            .map_err(|e| format!("CfSetInSyncState failed for {path:?}: {e}"))?;
    }
    Ok(())
}

fn set_pin_state(path: &Path, state: CF_PIN_STATE, flags: CF_SET_PIN_FLAGS) -> Result<(), String> {
    let handle = open_shared_for_cloud_change(path)?;
    // SAFETY: handle.0 is a live no-follow handle opened for this change. The
    // synchronous call receives no overlapped pointer and the handle closes on drop.
    unsafe {
        CfSetPinState(handle.0, state, flags, None)
            .map_err(|e| format!("CfSetPinState failed for {path:?}: {e}"))?;
    }
    Ok(())
}

/// Pins the collected in-scope entries without recursing into excluded folders.
fn pin_entries_non_recursive(entries: &[TreeEntry]) -> Result<(), String> {
    let mut errors = Vec::new();
    for entry in entries {
        if let Err(e) = set_pin_state(&entry.path, CF_PIN_STATE_PINNED, CF_SET_PIN_FLAG_NONE) {
            errors.push(e);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Clears recursive pin state before unregistering a root. Only success or an
/// already-plain HRESULT is accepted; any real failure aborts unregister so
/// Pinned attributes are never stranded permanently.
fn clear_pin_state_for_restore(path: &Path) -> Result<(), String> {
    let handle = open_shared_for_cloud_change(path)?;
    // SAFETY: handle.0 is a live no-follow handle opened for this change.
    let result = unsafe {
        CfSetPinState(
            handle.0,
            CF_PIN_STATE_UNSPECIFIED,
            CF_SET_PIN_FLAG_RECURSE,
            None,
        )
    };
    match result {
        Ok(()) => Ok(()),
        Err(e) if pin_reset_hr_is_benign(e.code().0) => Ok(()),
        Err(e) => Err(format!(
            "CfSetPinState(UNSPECIFIED, RECURSE) failed for {path:?}: {e}"
        )),
    }
}

fn revert_placeholder(path: &Path) -> Result<RevertDisposition, String> {
    let handle = open_shared_for_cloud_change(path)?;
    // SAFETY: handle.0 is a live OPEN_EXISTING no-follow handle opened for this
    // change. CfRevertPlaceholder does not receive a delete or truncate disposition.
    let result = unsafe { CfRevertPlaceholder(handle.0, CF_REVERT_FLAG_NONE, None) };
    match result {
        Ok(()) => Ok(RevertDisposition::Reverted),
        Err(e) => match revert_hr_disposition(e.code().0) {
            RevertDisposition::AlreadyPlain => Ok(RevertDisposition::AlreadyPlain),
            RevertDisposition::Reverted => Ok(RevertDisposition::Reverted),
            RevertDisposition::Failed => {
                Err(format!("CfRevertPlaceholder failed for {path:?}: {e}"))
            }
        },
    }
}

/// Converts only items that are not yet placeholders (e.g. files created while
/// the provider was offline) WITHOUT marking them in sync, and flags newly
/// converted items as NOT_IN_SYNC. Existing placeholders preserve whatever
/// in-sync or not-in-sync state Windows already tracks, so offline edits never
/// receive false green checkmarks before a real sync cycle completes.
fn convert_unconverted_for_registration(
    root: &Path,
    entries: &mut [TreeEntry],
) -> Result<usize, String> {
    entries.sort_by_key(|entry| entry.path.components().count());
    let mut errors = Vec::new();
    let mut newly_converted = 0usize;
    for entry in entries {
        if entry.is_placeholder {
            continue;
        }
        match convert_to_placeholder(root, &entry.path, entry.is_dir, false) {
            Ok(ConvertDisposition::Converted) => {
                newly_converted += 1;
                if let Err(e) = set_in_sync_state(&entry.path, CF_IN_SYNC_STATE_NOT_IN_SYNC) {
                    errors.push(e);
                }
            }
            Ok(ConvertDisposition::AlreadyPlaceholder) => {}
            Ok(ConvertDisposition::Failed) => {
                errors.push(format!(
                    "CfConvertToPlaceholder reported failure for {:?}",
                    entry.path
                ));
            }
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        Ok(newly_converted)
    } else {
        Err(errors.join("; "))
    }
}

/// Converts a verified candidate (if needed) without `MARK_IN_SYNC` and marks
/// it `IN_SYNC` ONLY after its identity, version and NTFS USN were compared
/// with the proof on the same handle.
///
/// The comparison is ours, and `CfSetInSyncState` gets no USN: given one,
/// Windows 10 (19045) answers 0x80070179 even when it is the current one, and
/// `CfConvertToPlaceholder` reports 0 there. For a file nothing is lost: its
/// handle asks for data access and shares only reads, so no writer, rename or
/// delete fits between the comparison and the mark. A folder has to be shared
/// in full, so a change can slip in there: its mark says that the folder was
/// synced, and is never read as a proof of the files inside it, each of which
/// needs its own.
///
/// Returns `Ok(Some(path))` if certified, `Ok(None)` if excluded, and `Err`
/// when the proof was missing or no longer names the file (the candidate stays
/// uncertified; the current USN is never substituted).
fn certify_single_verified_entry(
    root: &Path,
    root_file_id: i64,
    entry: &VerifiedLocalEntry,
    filter: &CombinedSyncTreeFilter,
) -> Result<Option<PathBuf>, String> {
    if !is_safe_verified_relative_path(&entry.relative_path) {
        return Ok(None);
    }
    let mut item_path = root.to_path_buf();
    for segment in entry
        .relative_path
        .replace('\\', "/")
        .trim_end_matches('/')
        .split('/')
    {
        item_path.push(segment);
    }
    if !ancestors_within_sync_root_are_safe(root, &item_path, root_file_id)? {
        return Ok(None);
    }
    if !matches!(
        filter.path_disposition(root, &item_path, entry.is_dir),
        PackagedTreeSyncDisposition::Include
    ) {
        return Ok(None);
    }

    if !entry.proof.has_authoritative_windows_proof() {
        return Err("missing or zero authoritative USN/identity proof".to_string());
    }
    let expected_usn = entry
        .proof
        .usn
        .expect("checked by has_authoritative_windows_proof");

    let (share_mode, flags) = if entry.is_dir {
        (
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_FLAG_BACKUP_SEMANTICS,
        )
    } else {
        // Exclusive write/delete protection prevents any edit or replacement
        // between proof check, placeholder conversion, and CfSetInSyncState. It
        // comes from the share mode, so a read-only file has it too.
        (FILE_SHARE_READ, FILE_FLAGS_AND_ATTRIBUTES(0))
    };
    let handle = open_for_cloud_change(&item_path, FILE_WRITE_ATTRIBUTES.0, share_mode, flags)?;

    let Some((current_proof, actual_is_dir, is_placeholder)) = read_handle_proof(handle.0) else {
        return Err(format!(
            "handle proof/reparse check failed for {item_path:?}"
        ));
    };
    if actual_is_dir != entry.is_dir {
        return Err(format!("file kind changed for {item_path:?}"));
    }
    let Some(is_placeholder) = is_placeholder else {
        return Err(format!(
            "cannot tell whether {item_path:?} is a cloud placeholder"
        ));
    };
    if !entry.proof.matches_identity_and_version(&current_proof)
        || current_proof.usn != Some(expected_usn)
    {
        return Err(format!(
            "version or USN diverged before IN_SYNC commit for {item_path:?}"
        ));
    }

    if !is_placeholder {
        let identity = placeholder_identity_bytes(&relative_identity_path(root, &item_path));
        let identity_len = u32::try_from(identity.len())
            .map_err(|_| format!("placeholder identity is too long for {item_path:?}"))?;
        // Convert WITHOUT MARK_IN_SYNC, on the handle the proof was checked on.
        let convert_flags = CF_CONVERT_FLAGS(convert_placeholder_flags(entry.is_dir, false));
        // SAFETY: handle.0 is live and opened for this change, and identity outlives
        // the synchronous call with the length taken from the same slice.
        let converted = unsafe {
            CfConvertToPlaceholder(
                handle.0,
                Some(identity.as_ptr() as *const core::ffi::c_void),
                identity_len,
                convert_flags,
                None,
                None,
            )
        };
        if let Err(e) = converted {
            if convert_hr_disposition(e.code().0) == ConvertDisposition::Failed {
                return Err(format!(
                    "CfConvertToPlaceholder failed for {item_path:?}: {e}"
                ));
            }
        }
        // The conversion moves the USN by itself, so what is compared again
        // right before the mark is what it leaves alone: identity, size, time.
        if !read_handle_proof(handle.0)
            .is_some_and(|(now, _, _)| entry.proof.matches_identity_and_version(&now))
        {
            return Err(format!(
                "version diverged during placeholder conversion for {item_path:?}"
            ));
        }
    }

    // SAFETY: handle.0 is a live no-follow handle opened for this change; no USN and
    // no overlapped pointer are passed to these synchronous calls.
    unsafe {
        CfSetInSyncState(
            handle.0,
            CF_IN_SYNC_STATE_IN_SYNC,
            CF_SET_IN_SYNC_FLAGS(0),
            None,
        )
        .map_err(|e| format!("CfSetInSyncState failed for {item_path:?}: {e}"))?;
        CfSetPinState(handle.0, CF_PIN_STATE_PINNED, CF_SET_PIN_FLAG_NONE, None)
            .map_err(|e| format!("CfSetPinState failed for {item_path:?}: {e}"))?;
    }
    Ok(Some(item_path))
}

/// Explorer shows the whole root as pending while it holds anything that is not
/// a placeholder in sync, down to the last subfolder, and what the user or
/// AeroFTP keeps out of the sync never becomes one. Windows has a mark for it,
/// "excluded", which changes nothing in the file and which a folder passes on
/// to what is created in it. A file that is renamed or replaced loses it, as
/// many editors do when they save, so this runs at every publication of a
/// synced root. An item the rules no longer leave out loses the mark, and what
/// syncs it pins it again. The mark goes on a link itself, never on its target.
/// A failure only costs the icon: it is counted and logged.
fn mark_excluded_items(root: &Path, filter: &CombinedSyncTreeFilter, stopped: impl Fn() -> bool) {
    const EXCLUDED: u32 = FILE_ATTRIBUTE_PINNED.0 | FILE_ATTRIBUTE_UNPINNED.0;
    let rules_known = !filter.fail_closed && !filter.filters.is_empty();
    let mut failed = 0usize;
    let outcome = visit_items_with_exclusion(
        root,
        |relative, meta| {
            should_skip_tree_entry_for_sync(relative, meta.file_type().is_symlink())
                || filter.excluded_by_all(root, &root.join(relative), meta.is_dir())
        },
        stopped,
        |path, meta, is_excluded| {
            let is_marked = meta.file_attributes() & EXCLUDED == EXCLUDED;
            let state = match (is_excluded, is_marked) {
                (true, false) => CF_PIN_STATE_EXCLUDED,
                (false, true) if rules_known => CF_PIN_STATE_UNSPECIFIED,
                _ => return,
            };
            if let Err(e) = set_pin_state(path, state, CF_SET_PIN_FLAG_NONE) {
                if failed < 5 {
                    warn!("Could not change the excluded mark of an item: {e}");
                }
                failed += 1;
            }
        },
    );
    if let Err(e) = outcome {
        warn!("Could not look for the excluded items of {root:?}: {e}");
    }
    if failed > 0 {
        warn!("{failed} item(s) of {root:?} keep the wrong excluded mark");
    }
}

fn read_handle_bounded_bytes(handle: HANDLE, path: &Path) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let limit = MAX_DESKTOP_INI_INSPECT_BYTES + 1;
    let mut chunk = [0u8; 4096];
    while out.len() < limit {
        let to_read = (limit - out.len()).min(chunk.len()) as u32;
        let mut read = 0u32;
        // SAFETY: handle is a live readable file handle and chunk has at least
        // `to_read` writable bytes.
        unsafe {
            ReadFile(
                handle,
                Some(&mut chunk[..to_read as usize]),
                Some(&mut read),
                None,
            )
            .map_err(|e| format!("ReadFile failed for {path:?}: {e}"))?;
        }
        if read == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..read as usize]);
    }
    Ok(out)
}

fn set_handle_file_attributes(handle: HANDLE, attrs: u32, path: &Path) -> Result<(), String> {
    let basic = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        FileAttributes: normalize_windows_file_attributes(attrs),
    };
    // SAFETY: handle is open with FILE_WRITE_ATTRIBUTES and basic matches FileBasicInfo.
    unsafe {
        SetFileInformationByHandle(
            handle,
            FileBasicInfo,
            &basic as *const _ as *const core::ffi::c_void,
            core::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
        .map_err(|e| format!("SetFileInformationByHandle(FileBasicInfo) failed for {path:?}: {e}"))
    }
}

fn write_all_on_handle(handle: HANDLE, data: &[u8], path: &Path) -> Result<(), String> {
    let mut written_total = 0usize;
    while written_total < data.len() {
        let mut written = 0u32;
        // SAFETY: handle is open with FILE_WRITE_DATA and slice is live.
        unsafe {
            WriteFile(
                handle,
                Some(&data[written_total..]),
                Some(&mut written),
                None,
            )
            .map_err(|e| format!("WriteFile failed for {path:?}: {e}"))?;
        }
        if written == 0 {
            return Err(format!("WriteFile wrote 0 bytes for {path:?}"));
        }
        written_total += written as usize;
    }
    Ok(())
}

fn open_desktop_ini_exclusive(
    path: &Path,
    desired_access: u32,
) -> Result<Option<SafeHandle>, windows::core::Error> {
    let h_path = match path_hstring(path) {
        Ok(h) => h,
        Err(_) => return Err(windows::core::Error::from(ERROR_PATH_NOT_FOUND)),
    };
    // SAFETY: h_path is alive, FILE_SHARE_READ blocks concurrent writers and
    // delete/rename swaps, OPEN_EXISTING never creates/truncates, and
    // FILE_FLAG_OPEN_REPARSE_POINT refuses symlink/junction redirection.
    let res = unsafe {
        CreateFileW(
            &h_path,
            desired_access,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    };
    match res {
        Ok(handle) => Ok(Some(SafeHandle(handle))),
        Err(e)
            if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || e.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Validates and, only if verified as an unmodified AeroFTP-generated
/// `desktop.ini` (plain file, no reparse point, single link `nNumberOfLinks == 1`),
/// updates its bytes and attributes through the SAME exclusive handle.
fn update_existing_desktop_ini_single_handle(
    path: &Path,
    desired: &str,
) -> Result<DesktopIniDisposition, String> {
    // First attempt direct read+write+attributes handle with FILE_SHARE_READ.
    // On Windows OPEN_EXISTING succeeds on HIDDEN|SYSTEM files; it only fails
    // with ACCESS_DENIED if READONLY is also set.
    let handle = match open_desktop_ini_exclusive(
        path,
        FILE_READ_DATA.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
    ) {
        Ok(Some(handle)) => handle,
        Ok(None) => return Err(format!("desktop.ini disappeared at {path:?}")),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            // Possibly READONLY: open read+attributes ONLY with FILE_SHARE_READ,
            // verify ownership BEFORE clearing READONLY, and never touch foreign files.
            let Some(ro_handle) =
                open_desktop_ini_exclusive(path, FILE_READ_DATA.0 | FILE_WRITE_ATTRIBUTES.0)
                    .map_err(|err| format!("failed to open {path:?}: {err}"))?
            else {
                return Err(format!("desktop.ini disappeared at {path:?}"));
            };
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: ro_handle.0 is a live no-follow handle.
            unsafe {
                GetFileInformationByHandle(ro_handle.0, &mut info).map_err(|err| {
                    format!("GetFileInformationByHandle failed for {path:?}: {err}")
                })?;
            }
            if !desktop_ini_handle_metadata_is_safe(
                info.dwFileAttributes,
                info.nNumberOfLinks,
                FILE_ATTRIBUTE_DIRECTORY.0,
                FILE_ATTRIBUTE_REPARSE_POINT.0,
            ) {
                return Ok(DesktopIniDisposition::Foreign);
            }
            let bytes = read_handle_bounded_bytes(ro_handle.0, path)?;
            if !is_our_desktop_ini_bytes(&bytes) {
                return Ok(DesktopIniDisposition::Foreign);
            }
            if bytes == desired.as_bytes() {
                let target_attrs =
                    info.dwFileAttributes | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
                if target_attrs != info.dwFileAttributes {
                    set_handle_file_attributes(ro_handle.0, target_attrs, path)?;
                }
                return Ok(DesktopIniDisposition::AlreadyOurs);
            }
            let cleared_ro = info.dwFileAttributes & !FILE_ATTRIBUTE_READONLY.0;
            if cleared_ro != info.dwFileAttributes {
                set_handle_file_attributes(ro_handle.0, cleared_ro, path)?;
            }
            drop(ro_handle);
            // Reopen with write access and RE-VERIFY metadata and content on
            // the new handle before truncating or writing anything.
            match open_desktop_ini_exclusive(
                path,
                FILE_READ_DATA.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
            ) {
                Ok(Some(h)) => h,
                Ok(None) => return Err(format!("desktop.ini disappeared at {path:?}")),
                Err(err) => return Err(format!("failed to reopen {path:?} for write: {err}")),
            }
        }
        Err(e) => return Err(format!("failed to open {path:?}: {e}")),
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle.0 is a live no-follow handle with FILE_SHARE_READ.
    unsafe {
        GetFileInformationByHandle(handle.0, &mut info)
            .map_err(|e| format!("GetFileInformationByHandle failed for {path:?}: {e}"))?;
    }
    if !desktop_ini_handle_metadata_is_safe(
        info.dwFileAttributes,
        info.nNumberOfLinks,
        FILE_ATTRIBUTE_DIRECTORY.0,
        FILE_ATTRIBUTE_REPARSE_POINT.0,
    ) {
        return Ok(DesktopIniDisposition::Foreign);
    }
    let bytes = read_handle_bounded_bytes(handle.0, path)?;
    if !is_our_desktop_ini_bytes(&bytes) {
        return Ok(DesktopIniDisposition::Foreign);
    }
    if bytes == desired.as_bytes() {
        let target_attrs =
            info.dwFileAttributes | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
        if target_attrs != info.dwFileAttributes {
            set_handle_file_attributes(handle.0, target_attrs, path)?;
        }
        return Ok(DesktopIniDisposition::AlreadyOurs);
    }

    // Verified on this exact exclusive handle: rewind, write, truncate tail,
    // and ensure HIDDEN|SYSTEM attributes through the SAME handle.
    // SAFETY: handle.0 is open with FILE_WRITE_DATA and exclusive write/delete.
    unsafe {
        SetFilePointerEx(handle.0, 0, None, FILE_BEGIN)
            .map_err(|e| format!("SetFilePointerEx failed for {path:?}: {e}"))?;
    }
    write_all_on_handle(handle.0, desired.as_bytes(), path)?;
    // SAFETY: handle.0 is open with FILE_WRITE_DATA; truncates only any extra
    // tail of our already-verified desktop.ini.
    unsafe {
        SetEndOfFile(handle.0).map_err(|e| format!("SetEndOfFile failed for {path:?}: {e}"))?;
    }
    let target_attrs = (info.dwFileAttributes & !FILE_ATTRIBUTE_READONLY.0)
        | FILE_ATTRIBUTE_HIDDEN.0
        | FILE_ATTRIBUTE_SYSTEM.0;
    set_handle_file_attributes(handle.0, target_attrs, path)?;
    Ok(DesktopIniDisposition::Written)
}

fn ensure_desktop_ini(root: &Path, icon_resource: &str) -> Result<DesktopIniDisposition, String> {
    let path = root.join("desktop.ini");
    let desired = build_desktop_ini(icon_resource)?;
    let h_path = path_hstring(&path)?;
    // Create ONLY with CREATE_NEW and FILE_SHARE_READ so an existing foreign or
    // customized desktop.ini is never truncated or overwritten.
    // SAFETY: h_path is alive, CREATE_NEW fails with ERROR_FILE_EXISTS if any
    // entry already exists, and FILE_FLAG_OPEN_REPARSE_POINT refuses redirects.
    let create_res = unsafe {
        CreateFileW(
            &h_path,
            FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
            FILE_SHARE_READ,
            None,
            CREATE_NEW,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    };
    match create_res {
        Ok(raw) => {
            let handle = SafeHandle(raw);
            write_all_on_handle(handle.0, desired.as_bytes(), &path)?;
            set_handle_file_attributes(
                handle.0,
                FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0,
                &path,
            )?;
            Ok(DesktopIniDisposition::Written)
        }
        Err(e) if e.code() == ERROR_FILE_EXISTS.to_hresult() => {
            update_existing_desktop_ini_single_handle(&path, &desired)
        }
        Err(e) => Err(format!("failed to create {path:?}: {e}")),
    }
}

fn ensure_root_attributes(root: &Path, icon_resource: &str) -> Result<(), String> {
    let desktop_ini = root.join("desktop.ini");
    let disposition = ensure_desktop_ini(root, icon_resource)?;
    if !matches!(disposition, DesktopIniDisposition::Foreign) {
        let root_attrs = file_attributes(root)?;
        set_file_attributes(root, root_attrs | FILE_ATTRIBUTE_READONLY.0)?;
    } else {
        warn!(
            "Leaving foreign desktop.ini and root folder attributes untouched at {desktop_ini:?}"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopIniRemoval {
    RemovedOurs,
    Absent,
    LeftForeign,
}

/// Removes ONLY `<root>\desktop.ini` through a SINGLE `FILE_SHARE_READ`-only,
/// no-follow handle: verifies type, link count (`nNumberOfLinks == 1`), and
/// AeroFTP-generated bytes, then clears attributes and marks deletion on that
/// exact handle (`FileBasicInfo` + `FileDispositionInfo`). Zero TOCTOU window.
fn remove_our_desktop_ini(root: &Path) -> Result<DesktopIniRemoval, String> {
    let path = root.join("desktop.ini");
    let Some(handle) =
        open_desktop_ini_exclusive(&path, FILE_READ_DATA.0 | FILE_WRITE_ATTRIBUTES.0 | DELETE.0)
            .map_err(|e| format!("failed to open {path:?} for verified cleanup: {e}"))?
    else {
        return Ok(DesktopIniRemoval::Absent);
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle.0 is a live no-follow handle with FILE_SHARE_READ.
    unsafe {
        GetFileInformationByHandle(handle.0, &mut info)
            .map_err(|e| format!("GetFileInformationByHandle failed for {path:?}: {e}"))?;
    }
    if !desktop_ini_handle_metadata_is_safe(
        info.dwFileAttributes,
        info.nNumberOfLinks,
        FILE_ATTRIBUTE_DIRECTORY.0,
        FILE_ATTRIBUTE_REPARSE_POINT.0,
    ) {
        return Ok(DesktopIniRemoval::LeftForeign);
    }
    let bytes = read_handle_bounded_bytes(handle.0, &path)?;
    if !is_our_desktop_ini_bytes(&bytes) {
        return Ok(DesktopIniRemoval::LeftForeign);
    }

    // Verified as our unmodified desktop.ini on this exclusive handle: clear
    // R/H/S attributes and mark delete disposition on the SAME handle.
    let cleared = info.dwFileAttributes
        & !(FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0 | FILE_ATTRIBUTE_READONLY.0);
    if cleared != info.dwFileAttributes {
        set_handle_file_attributes(handle.0, cleared, &path)?;
    }
    let dispose = FILE_DISPOSITION_INFO {
        DeleteFile: BOOLEAN(1),
    };
    // SAFETY: handle.0 was opened with DELETE access and exclusive write/delete
    // sharing, and its contents were just verified on this same handle.
    unsafe {
        SetFileInformationByHandle(
            handle.0,
            FileDispositionInfo,
            &dispose as *const _ as *const core::ffi::c_void,
            core::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
        .map_err(|e| format!("failed to delete our desktop.ini {path:?} via handle: {e}"))?;
    }
    Ok(DesktopIniRemoval::RemovedOurs)
}

fn clear_root_readonly(root: &Path) -> Result<(), String> {
    let attributes = file_attributes(root)?;
    set_file_attributes(root, attributes & !FILE_ATTRIBUTE_READONLY.0)
}

fn notify_explorer(path: &Path) {
    let Ok(h_path) = path_hstring(path) else {
        return;
    };
    let pointer = PCWSTR(h_path.as_wide().as_ptr());
    // SAFETY: pointer references h_path's live NUL-terminated UTF-16 buffer and
    // remains valid for SHChangeNotify. SHCNF_PATHW declares the pointer type.
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM,
            SHCNF_PATHW,
            Some(pointer.0 as *const core::ffi::c_void),
            None,
        );
    }
}

fn notify_explorer_item_and_parents(path: &Path, root: &Path) {
    let mut current = Some(path);
    while let Some(item) = current {
        notify_explorer(item);
        if item == root || !item.starts_with(root) {
            break;
        }
        let parent = item.parent();
        if parent == Some(item) {
            break;
        }
        current = parent;
    }
}

fn notify_root_and_children(root: &Path) {
    notify_explorer(root);
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            notify_explorer(&entry.path());
        }
    }
}

fn active_connection_for_root(path: &Path, sync_root_id: &str) -> Option<ActivePackagedConnection> {
    let connections = ACTIVE_CONNECTIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    connections
        .iter()
        .find(|connection| connection.root_path == path || connection.sync_root_id == sync_root_id)
        .cloned()
}

fn active_connection_for_path(path: &Path) -> Option<ActivePackagedConnection> {
    let connections = {
        let guard = ACTIVE_CONNECTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()
    };
    if connections.is_empty() {
        return None;
    }
    // Fast path: exact prefix match (no filesystem calls).
    if let Some(matched) = connections
        .iter()
        .filter(|connection| {
            connection.root_path == path || path.starts_with(&connection.root_path)
        })
        .max_by_key(|connection| connection.root_path.components().count())
    {
        return Some(matched.clone());
    }
    // Fallback for case-insensitive Windows paths (e.g. c:\aerocloud vs C:\AeroCloud):
    // match any ancestor's resolved directory identity against tracked root identities.
    let ancestor_ids: Vec<DirIdentity> = path
        .ancestors()
        .filter_map(|ancestor| path_dir_identity(ancestor).ok())
        .collect();
    connections
        .into_iter()
        .filter(|connection| {
            connection
                .root_identity
                .is_some_and(|root_id| ancestor_ids.contains(&root_id))
        })
        .max_by_key(|connection| connection.root_path.components().count())
}

fn disconnect_tracked_root(path: &Path, sync_root_id: Option<&str>) -> Result<(), String> {
    let removed = {
        let mut connections = ACTIVE_CONNECTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed = Vec::new();
        let mut index = 0;
        while index < connections.len() {
            let matches = connections[index].root_path == path
                || sync_root_id == Some(connections[index].sync_root_id.as_str());
            if matches {
                removed.push(connections.remove(index));
            } else {
                index += 1;
            }
        }
        removed
    };
    let mut errors = Vec::new();
    for connection in removed {
        if let Err(e) = disconnect_key(connection.connection_key, &connection.root_path) {
            errors.push(e);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn replace_connection(
    connection: ActivePackagedConnection,
) -> Result<ActivePackagedConnection, String> {
    if let Err(e) = disconnect_key(connection.connection_key, &connection.root_path) {
        warn!("Failed to disconnect stale packaged connection: {e}");
    }
    let key = connect_root(&connection.root_path)?;
    let replacement = ActivePackagedConnection {
        root_path: connection.root_path.clone(),
        sync_root_id: connection.sync_root_id.clone(),
        connection_key: key,
        root_identity: connection.root_identity,
        epoch: connection.epoch,
    };
    let mut connections = ACTIVE_CONNECTIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    connections.retain(|candidate| {
        candidate.root_path != replacement.root_path
            && candidate.sync_root_id != replacement.sync_root_id
    });
    connections.push(replacement.clone());
    Ok(replacement)
}

fn ensure_connection_healthy(
    connection: ActivePackagedConnection,
) -> Result<ActivePackagedConnection, String> {
    match query_provider_status(connection.connection_key) {
        Ok(status)
            if status != PROVIDER_STATUS_DISCONNECTED && status != PROVIDER_STATUS_TERMINATED =>
        {
            Ok(connection)
        }
        Ok(status) => {
            warn!(
                "Packaged provider at {:?} is not healthy (status 0x{status:08X}); reconnecting",
                connection.root_path
            );
            replace_connection(connection)
        }
        Err(e) => {
            warn!(
                "Packaged provider status query failed at {:?} ({e}); reconnecting",
                connection.root_path
            );
            replace_connection(connection)
        }
    }
}

fn connect_and_track(
    path: &Path,
    sync_root_id: &str,
    root_identity: DirIdentity,
    epoch: Option<u64>,
) -> Result<(), String> {
    if let Some(mut existing) = active_connection_for_root(path, sync_root_id) {
        existing.epoch = epoch;
        match query_provider_status(existing.connection_key) {
            Ok(status)
                if status != PROVIDER_STATUS_DISCONNECTED
                    && status != PROVIDER_STATUS_TERMINATED =>
            {
                let mut connections = ACTIVE_CONNECTIONS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for conn in connections.iter_mut() {
                    if conn.root_path == path || conn.sync_root_id == sync_root_id {
                        conn.epoch = epoch;
                    }
                }
                return Ok(());
            }
            Ok(status) => {
                warn!("Reconnecting packaged provider at {path:?} after status 0x{status:08X}");
                replace_connection(existing)?;
                return Ok(());
            }
            Err(e) => {
                warn!("Reconnecting packaged provider at {path:?} after status query error ({e})");
                replace_connection(existing)?;
                return Ok(());
            }
        }
    }

    // A different tracked id at this exact path must not retain a stale key.
    disconnect_tracked_root(path, None)?;
    let key = connect_root(path)?;
    ACTIVE_CONNECTIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(ActivePackagedConnection {
            root_path: path.to_path_buf(),
            sync_root_id: sync_root_id.to_string(),
            connection_key: key,
            root_identity: Some(root_identity),
            epoch,
        });
    Ok(())
}

fn unregister_legacy_root(path: &Path) -> Result<(), String> {
    disconnect_tracked_root(path, None)?;
    let h_path = path_hstring(path)?;
    // SAFETY: h_path is live and this is called only after legacy ownership and
    // exact-root verification. No file contents are removed by this API call.
    unsafe {
        CfUnregisterSyncRoot(&h_path)
            .map_err(|e| format!("CfUnregisterSyncRoot failed for {path:?}: {e}"))?;
    }
    Ok(())
}

/// Handles existing registrations before a new WinRT Register call.
/// The caller holds PACKAGED_OPS_LOCK and a ComApartmentGuard.
fn prepare_registration(
    path: &Path,
    sync_root_id: &str,
    user_sid: &str,
    root_identity: DirIdentity,
) -> Result<(), String> {
    let existing = query_sync_root_by_path(path)?;
    let registrations = registered_packaged_roots()?;
    let target_registrations: Vec<RegisteredPackagedRoot> = registrations
        .iter()
        .filter(|root| paths_match(&root.path, path))
        .cloned()
        .collect();

    if let Some(info) = &existing {
        if !path_is_the_root_itself(info.root_file_id, root_identity.1) {
            return Err(format!(
                "path lookup for {path:?} returned an ancestor root: not registering"
            ));
        }

        let mut owned = matches!(
            classify_packaged_root(None, &info.identity, Some(user_sid)),
            PackagedRootOwnership::Ours
        ) || matches!(
            classify_root(
                Some(&info.provider_name),
                Some(&info.provider_version),
                &info.identity,
            ),
            RootOwnership::Ours
        );
        if !owned {
            for root in &target_registrations {
                if verify_registered_root(root, user_sid)? {
                    owned = true;
                    break;
                }
            }
        }
        if !owned {
            return Err(format!(
                "sync root at {path:?} is foreign or ambiguous: not registering over it"
            ));
        }
        if provider_status_indicates_crash(info.provider_status) {
            warn!(
                "Recovering packaged root {path:?} from prior provider status 0x{:08X}",
                info.provider_status
            );
        }

        if info.identity == PACKAGED_SYNC_ROOT_CONTEXT {
            if target_registrations.is_empty() {
                return Err(format!(
                    "packaged root at {path:?} has no verifiable WinRT registration"
                ));
            }
            for root in &target_registrations {
                if !verify_registered_root(root, user_sid)? {
                    return Err(format!(
                        "packaged registration {:?} at {path:?} failed ownership or exact-root verification",
                        root.id
                    ));
                }
                if root.id != sync_root_id {
                    restore_and_unregister_packaged_root_inner(&root.path, &root.id)?;
                }
            }
        } else {
            if !target_registrations.is_empty() {
                return Err(format!(
                    "registration context at {path:?} is inconsistent: not replacing it"
                ));
            }
            // This is an old unpackaged AeroFTP root. It is removed through the
            // Win32 API only after the ownership and exact-root checks above.
            unregister_legacy_root(path)?;
        }
    } else if !target_registrations.is_empty() {
        return Err(format!(
            "WinRT registration at {path:?} could not be verified as the exact root"
        ));
    }

    let mut handled: HashSet<String> = target_registrations
        .iter()
        .map(|root| root.id.clone())
        .collect();
    for root in &registrations {
        if handled.contains(&root.id) {
            continue;
        }
        if root.id == sync_root_id && !paths_match(&root.path, path) {
            if !verify_registered_root(root, user_sid)? {
                return Err(format!(
                    "stale packaged registration {:?} at {:?} failed ownership or exact-root verification",
                    root.id, root.path
                ));
            }
            info!(
                "Restoring stale packaged registration {:?} at {:?} before registering {path:?}",
                root.id, root.path
            );
            restore_and_unregister_packaged_root_inner(&root.path, &root.id)?;
            handled.insert(root.id.clone());
        }
    }
    Ok(())
}

/// Restores and unregisters one root. Every caller must first verify packaged
/// ownership and that path is the exact root, never an ancestor or foreign root.
/// The caller holds PACKAGED_OPS_LOCK and a ComApartmentGuard.
fn restore_and_unregister_packaged_root_inner(
    path: &Path,
    sync_root_id: &str,
) -> Result<(), String> {
    if path.is_dir() {
        // The walk below needs it. Asked before the first change, so a refused
        // Disable leaves the root as it was and can be tried again.
        ExposedPlaceholders::on_this_thread().map_err(|e| {
            format!("cannot tell cloud placeholders from plain files in {path:?}: {e}")
        })?;
    }
    if let Err(e) = disconnect_tracked_root(path, Some(sync_root_id)) {
        warn!("Failed to disconnect packaged root {path:?} during restore: {e}");
    }

    if !path.is_dir() {
        // Folder was already removed externally; still unregister the stale
        // WinRT root so Explorer does not keep a dead navigation pane entry.
        StorageProviderSyncRootManager::Unregister(&HSTRING::from(sync_root_id)).map_err(|e| {
            format!("StorageProviderSyncRootManager::Unregister({sync_root_id}) failed: {e}")
        })?;
        if let Some(parent) = path.parent() {
            notify_explorer(parent);
        }
        return Ok(());
    }

    // Capture the reversible set while the containing root is still registered.
    // Unfiltered on purpose: even previously converted placeholders in folders
    // later added to excluded_folders must revert cleanly on Disable.
    let root_identity = path_dir_identity(path)?;
    let revert_entries =
        collect_tree_entries(path, path, root_identity.1, None, TreeWalkMode::Restore)?;

    // Abort BEFORE Unregister if clearing recursive pin state, reverting any
    // child placeholder, removing our desktop.ini, or clearing +R fails:
    // keeping the WinRT registration in place ensures a subsequent Disable
    // retry runs the full restore again instead of succeeding with residues.
    clear_pin_state_for_restore(path)?;

    let mut revert_errors = Vec::new();
    let mut revert_paths: Vec<PathBuf> = revert_entries
        .iter()
        .filter(|entry| should_revert_entry_on_restore(entry.is_placeholder))
        .map(|entry| entry.path.clone())
        .collect();
    revert_paths.sort_by_key(|p| core::cmp::Reverse(p.components().count()));
    for revert_path in revert_paths {
        match revert_placeholder(&revert_path) {
            Ok(RevertDisposition::Reverted | RevertDisposition::AlreadyPlain) => {}
            Ok(RevertDisposition::Failed) => {
                let msg = format!("CfRevertPlaceholder reported failure for {revert_path:?}");
                warn!("{msg}");
                revert_errors.push(msg);
            }
            Err(e) => {
                warn!("Failed to revert packaged placeholder {revert_path:?}: {e}");
                revert_errors.push(e);
            }
        }
    }
    if !revert_errors.is_empty() {
        return Err(format!(
            "packaged placeholder revert failed for {path:?} before unregister: {}",
            revert_errors.join("; ")
        ));
    }

    match remove_our_desktop_ini(path)? {
        DesktopIniRemoval::RemovedOurs => {
            info!("Removed AeroFTP desktop.ini from {path:?}");
            clear_root_readonly(path)?;
        }
        DesktopIniRemoval::Absent => {
            clear_root_readonly(path)?;
        }
        DesktopIniRemoval::LeftForeign => {
            warn!("Leaving foreign desktop.ini and root +R attribute untouched on {path:?}");
        }
    }

    StorageProviderSyncRootManager::Unregister(&HSTRING::from(sync_root_id)).map_err(|e| {
        format!("StorageProviderSyncRootManager::Unregister({sync_root_id}) failed: {e}")
    })?;

    // Unregister clears the root reparse point on Windows 11 (verified in spike
    // S3f), so revert_placeholder(path) normally returns AlreadyPlain here.
    let root_revert = match revert_placeholder(path) {
        Ok(RevertDisposition::Reverted | RevertDisposition::AlreadyPlain) => Ok(()),
        Ok(RevertDisposition::Failed) => Err(format!(
            "CfRevertPlaceholder reported failure for root {path:?}"
        )),
        Err(e) => Err(e),
    };

    notify_explorer(path);
    if let Some(parent) = path.parent() {
        notify_explorer(parent);
    }
    root_revert
}

fn unregister_packaged_if_owned_inner(path: &Path) -> Result<bool, String> {
    let user_sid = current_user_sid()?;
    for root in registered_packaged_roots()? {
        if !paths_match(&root.path, path) {
            continue;
        }
        let ownership = classify_packaged_root(Some(&root.id), &root.context, Some(&user_sid));
        let exact_verified = match ownership {
            PackagedRootOwnership::Ours => verify_registered_root(&root, &user_sid)?,
            _ => false,
        };
        match decide_packaged_unregister_candidate(ownership, exact_verified) {
            PackagedUnregisterCandidateDecision::IgnoreForeign => continue,
            PackagedUnregisterCandidateDecision::RefuseUnverifiedOurs => {
                warn!(
                    "Packaged root {:?} at {:?} failed exact-root verification: left untouched",
                    root.id, root.path
                );
                return Err(format!(
                    "Existing AeroFTP sync root {:?} at {:?} could not be verified for safe unregister",
                    root.id, root.path
                ));
            }
            PackagedUnregisterCandidateDecision::Unregister => {
                restore_and_unregister_packaged_root_inner(&root.path, &root.id)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Registers or updates the packaged root, connects it, and converts any
/// unconverted synced-scope entries without marking them in sync prematurely.
pub fn register_and_connect_root(
    path: &Path,
    profile_id: Option<&str>,
    profile_name: &str,
) -> Result<(), String> {
    register_and_connect_root_for_epoch(path, profile_id, profile_name, None, || true)
}

/// Epoch-guarded registration used by `start_background_sync`: re-checks
/// `should_proceed` under `PACKAGED_OPS_LOCK` before connecting so a late
/// Start racing with Stop never leaves a connected provider behind.
pub fn register_and_connect_root_for_epoch(
    path: &Path,
    profile_id: Option<&str>,
    profile_name: &str,
    admitted_epoch: Option<u64>,
    should_proceed: impl Fn() -> bool,
) -> Result<(), String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !should_proceed() {
        return Ok(());
    }
    let _com = ComApartmentGuard::new()?;

    if !StorageProviderSyncRootManager::IsSupported()
        .map_err(|e| format!("StorageProviderSyncRootManager::IsSupported failed: {e}"))?
    {
        return Err("packaged Cloud Filter sync roots are not supported".to_string());
    }
    // SAFETY: the call takes nothing and only reads the mode of the process.
    let mode = PLACEHOLDER_MODE_CALLS.map(|calls| unsafe { (calls.query_process)() });
    debug!("Cloud placeholder mode of this process: {mode:?} (1 hidden, 2 exposed)");
    if !path.is_dir() {
        return Err(format!("packaged sync root is not a directory: {path:?}"));
    }
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("path is not valid UTF-8: {path:?}"))?;
    if path_str.contains('\0') {
        return Err("packaged sync root path contains a null character".to_string());
    }

    let user_sid = current_user_sid()?;
    let profile_hash = packaged_profile_hash(profile_id, profile_name, path_str);
    let sync_root_id = packaged_sync_root_id(&user_sid, &profile_hash)?;
    let root_identity = path_dir_identity(path)?;
    prepare_registration(path, &sync_root_id, &user_sid, root_identity)?;

    let exe_path = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let exe_str = exe_path
        .to_str()
        .ok_or_else(|| format!("executable path is not valid UTF-8: {exe_path:?}"))?;
    let icon_resource = root_icon_resource(exe_str)?;
    let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(path_str))
        .map_err(|e| format!("GetFolderFromPathAsync failed for {path:?}: {e}"))?
        .get()
        .map_err(|e| format!("GetFolderFromPathAsync get failed for {path:?}: {e}"))?;
    let info = StorageProviderSyncRootInfo::new()
        .map_err(|e| format!("StorageProviderSyncRootInfo::new failed: {e}"))?;
    let spec = packaged_sync_root_policies();
    let context = buffer_from_bytes(PACKAGED_SYNC_ROOT_CONTEXT)?;

    let folder_iface: IStorageFolder = folder
        .cast()
        .map_err(|e| format!("StorageFolder cast to IStorageFolder failed: {e}"))?;
    info.SetId(&HSTRING::from(sync_root_id.as_str()))
        .map_err(|e| format!("SetId failed: {e}"))?;
    info.SetPath(&folder_iface)
        .map_err(|e| format!("SetPath failed: {e}"))?;
    info.SetDisplayNameResource(&HSTRING::from(PACKAGED_DISPLAY_NAME))
        .map_err(|e| format!("SetDisplayNameResource failed: {e}"))?;
    info.SetIconResource(&HSTRING::from(icon_resource.as_str()))
        .map_err(|e| format!("SetIconResource failed: {e}"))?;
    info.SetVersion(&HSTRING::from(PACKAGED_PROVIDER_VERSION))
        .map_err(|e| format!("SetVersion failed: {e}"))?;
    info.SetHydrationPolicy(StorageProviderHydrationPolicy(spec.hydration_policy))
        .map_err(|e| format!("SetHydrationPolicy failed: {e}"))?;
    info.SetHydrationPolicyModifier(StorageProviderHydrationPolicyModifier(
        spec.hydration_policy_modifier,
    ))
    .map_err(|e| format!("SetHydrationPolicyModifier failed: {e}"))?;
    info.SetPopulationPolicy(StorageProviderPopulationPolicy(spec.population_policy))
        .map_err(|e| format!("SetPopulationPolicy failed: {e}"))?;
    info.SetInSyncPolicy(StorageProviderInSyncPolicy(spec.in_sync_policy))
        .map_err(|e| format!("SetInSyncPolicy failed: {e}"))?;
    info.SetHardlinkPolicy(StorageProviderHardlinkPolicy(spec.hardlink_policy))
        .map_err(|e| format!("SetHardlinkPolicy failed: {e}"))?;
    info.SetShowSiblingsAsGroup(spec.show_siblings_as_group)
        .map_err(|e| format!("SetShowSiblingsAsGroup failed: {e}"))?;
    info.SetProtectionMode(StorageProviderProtectionMode(spec.protection_mode))
        .map_err(|e| format!("SetProtectionMode failed: {e}"))?;
    info.SetAllowPinning(spec.allow_pinning)
        .map_err(|e| format!("SetAllowPinning failed: {e}"))?;
    info.SetProviderId(GUID::from_u128(PROVIDER_ID_U128))
        .map_err(|e| format!("SetProviderId failed: {e}"))?;
    info.SetContext(&context)
        .map_err(|e| format!("SetContext failed: {e}"))?;
    StorageProviderSyncRootManager::Register(&info)
        .map_err(|e| format!("StorageProviderSyncRootManager::Register failed: {e}"))?;
    // A registration that Windows does not show back gives no icon.
    let registered = RegisteredPackagedRoot {
        id: sync_root_id.clone(),
        path: path.to_path_buf(),
        context: PACKAGED_SYNC_ROOT_CONTEXT.to_vec(),
    };
    if !verify_registered_root(&registered, &user_sid)? {
        return Err(format!(
            "Windows does not show the packaged root just registered at {path:?}"
        ));
    }

    // Cosmetic folder icon setup must not abort provider connection and leave
    // a registered root disconnected.
    if let Err(e) = ensure_root_attributes(path, &icon_resource) {
        warn!("Failed to update packaged root desktop.ini/attributes for {path:?}: {e}");
    }
    if !should_proceed() {
        return Ok(());
    }
    connect_and_track(path, &sync_root_id, root_identity, admitted_epoch)?;

    // Convert only unconverted items inside the sync scope WITHOUT marking
    // them in sync. Excluded folders/patterns are never converted or marked.
    let filter = CombinedSyncTreeFilter::load(path, None)?;
    let mut entries = collect_tree_entries(
        path,
        path,
        root_identity.1,
        Some(&filter),
        TreeWalkMode::Sync,
    )?;
    let newly_converted = match convert_unconverted_for_registration(path, &mut entries) {
        Ok(count) => count,
        Err(e) => {
            if let Some(connection) = active_connection_for_root(path, &sync_root_id) {
                let _ = set_in_sync_state(path, CF_IN_SYNC_STATE_NOT_IN_SYNC);
                let _ = publish_root_status(connection.connection_key, path, PROVIDER_STATUS_IDLE);
            }
            return Err(format!("packaged placeholder conversion incomplete: {e}"));
        }
    };

    if newly_converted > 0 {
        set_in_sync_state(path, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
    }
    set_pin_state(path, CF_PIN_STATE_PINNED, CF_SET_PIN_FLAG_NONE)?;
    pin_entries_non_recursive(&entries)?;
    mark_excluded_items(path, &filter, || !should_proceed());
    let connection = active_connection_for_root(path, &sync_root_id)
        .ok_or_else(|| "packaged connection disappeared after connect".to_string())?;
    publish_root_status(connection.connection_key, path, PROVIDER_STATUS_IDLE)?;
    notify_root_and_children(path);
    if let Some(parent) = path.parent() {
        notify_explorer(parent);
    }
    info!(
        "Registered and connected packaged Cloud Filter root {path:?} ({newly_converted} new item(s) pending sync)"
    );
    Ok(())
}

/// Verifies every intermediate ancestor directory strictly between `root` and
/// `path` is a real directory inside our sync root (never a symlink, junction,
/// or foreign reparse point) before operating on `path`.
fn ancestors_within_sync_root_are_safe(
    root: &Path,
    path: &Path,
    root_file_id: i64,
) -> Result<bool, String> {
    let Some(rel) = relative_path_under_root(root, path) else {
        return Ok(false);
    };
    let norm = rel.replace('\\', "/");
    let trimmed = norm.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(true);
    }
    let mut current = root.to_path_buf();
    let mut segments = trimmed.split('/').peekable();
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() {
            break;
        }
        current.push(segment);
        match classify_tree_entry(root, &current, root_file_id, TreeWalkMode::Sync)? {
            Some(entry) if entry.is_dir => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Converts, pins, and marks `IN_SYNC` ONLY entries carrying valid version
/// proofs (identity, version and NTFS USN compared on the handle that marks).
/// Returns `(certified_paths, had_divergence)`; a stop leaves the rest undone,
/// which is a divergence too.
fn apply_verified_entries(
    root: &Path,
    root_file_id: i64,
    verified_entries: &[VerifiedLocalEntry],
    filter: &CombinedSyncTreeFilter,
    stopped: impl Fn() -> bool,
) -> (Vec<PathBuf>, bool) {
    let mut ordered: Vec<&VerifiedLocalEntry> = verified_entries.iter().collect();
    ordered.sort_by_key(|entry| entry.relative_path.matches('/').count());
    let mut certified = Vec::new();
    let mut had_divergence = false;
    for entry in ordered {
        if stopped() {
            had_divergence = true;
            break;
        }
        match certify_single_verified_entry(root, root_file_id, entry, filter) {
            Ok(Some(path)) => certified.push(path),
            Ok(None) => {}
            Err(reason) => {
                warn!(
                    "Packaged Cloud Filter skipped unverified entry {:?}: {}",
                    entry.relative_path, reason
                );
                had_divergence = true;
            }
        }
    }
    for path in &certified {
        notify_explorer_item_and_parents(path, root);
    }
    (certified, had_divergence)
}

/// Marks `item` as not in sync when it is part of the sync scope of `root`.
/// `Ok(false)` leaves an excluded, foreign or skipped item alone.
fn mark_item_pending(root: &Path, item: &Path, root_file_id: i64) -> Result<bool, String> {
    let filter = CombinedSyncTreeFilter::load(root, None)?;
    mark_item_pending_in(root, item, root_file_id, &filter)
}

/// [`mark_item_pending`] with the rules of the sync scope already read.
fn mark_item_pending_in(
    root: &Path,
    item: &Path,
    root_file_id: i64,
    filter: &CombinedSyncTreeFilter,
) -> Result<bool, String> {
    if !ancestors_within_sync_root_are_safe(root, item, root_file_id)? {
        return Ok(false);
    }
    let Some(entry) = classify_tree_entry(root, item, root_file_id, TreeWalkMode::Sync)? else {
        return Ok(false);
    };
    if !matches!(
        filter.path_disposition(root, item, entry.is_dir),
        PackagedTreeSyncDisposition::Include
    ) {
        return Ok(false);
    }
    set_in_sync_state(item, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
    Ok(true)
}

/// Takes the synced mark off each item a scan of `root` left out and off every
/// folder around it, below the root: a scan before it may have certified them.
/// What is not on this disk is passed over, and so is what carries no synced
/// mark: this runs at every publication, and a mark written again could be a
/// change the watcher answers with another cycle. A failure only costs the
/// icon: it is counted and logged. Returns how many marks it took off.
fn mark_left_out_pending(
    root: &Path,
    root_file_id: i64,
    items: &BTreeSet<PathBuf>,
    filter: &CombinedSyncTreeFilter,
    stopped: impl Fn() -> bool,
) -> usize {
    let (mut marked, mut failed) = (0usize, 0usize);
    for item in items {
        if stopped() {
            break;
        }
        // A name Windows does not accept is not on this disk either.
        let gone = std::fs::symlink_metadata(item).is_err_and(|e| {
            use std::io::ErrorKind::{InvalidFilename, NotFound};
            matches!(e.kind(), NotFound | InvalidFilename)
        });
        if gone {
            continue;
        }
        let unmarked = is_marked_in_sync(item).and_then(|in_sync| {
            let in_sync = in_sync || std::env::var_os("TRIAL_WRITE_AGAIN").is_some();
            Ok(in_sync && mark_item_pending_in(root, item, root_file_id, filter)?)
        });
        match unmarked {
            Ok(true) => {
                marked += 1;
                notify_explorer(item);
            }
            Ok(false) => {}
            Err(e) => {
                if failed < 5 {
                    warn!("Could not mark an item left out as pending: {e}");
                }
                failed += 1;
            }
        }
    }
    if failed > 0 {
        warn!("{failed} item(s) left out of {root:?} may keep the synced mark");
    }
    marked
}

/// Marks a synced directory and its root as not in sync.
fn mark_directory_pending(root: &Path, dir: &Path, root_file_id: i64) -> Result<bool, String> {
    if root != dir {
        if !ancestors_within_sync_root_are_safe(root, dir, root_file_id)? {
            return Ok(false);
        }
        let filter = CombinedSyncTreeFilter::load(root, None)?;
        if !matches!(
            filter.path_disposition(root, dir, true),
            PackagedTreeSyncDisposition::Include
        ) {
            return Ok(false);
        }
    }
    set_in_sync_state(dir, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
    if root != dir {
        set_in_sync_state(root, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
    }
    Ok(true)
}

/// Applies a packaged badge publication under `PACKAGED_OPS_LOCK`, enforcing:
/// - monotonic sequence and epoch gate (`PACKAGED_BADGE_GATE` vs live connection)
/// - strict multi-pair + `.aeroignore` snapshot exclusions
/// - zero post-scan directory re-walks (Contract A)
/// - identity, version and USN verified per candidate on the handle that marks
///   it, before root green.
pub fn update_packaged_directory_state_for_publication(
    dir: &Path,
    publication: &PackagedBadgePublication,
) -> Result<PackagedBadgeCommitOutcome, String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(tracked) = active_connection_for_path(dir) else {
        return Ok(PackagedBadgeCommitOutcome::SkippedStale);
    };
    let tracked_canonical_root = canonical_packaged_root_key(&tracked.root_path);
    if !publication.canonical_root.is_empty()
        && publication.canonical_root != tracked_canonical_root
    {
        return Ok(PackagedBadgeCommitOutcome::SkippedStale);
    }
    let canonical_root = if publication.canonical_root.is_empty() {
        tracked_canonical_root
    } else {
        publication.canonical_root.clone()
    };
    match crate::sync_badge::run_serialized_packaged_badge_commit(
        &canonical_root,
        publication.seq,
        publication.epoch,
        tracked.epoch,
        |_| true,
        || {
            if publication.scope.as_ref().map(|scope| scope.root_outcome)
                == Some(RootBadgeOutcome::Unchanged)
            {
                return Ok(PackagedBadgeCommitOutcome::Applied);
            }

            let stopped = || crate::sync_badge::packaged_commit_is_stopped(publication.epoch);
            let connection = ensure_connection_healthy(tracked)?;
            let root = connection.root_path.clone();
            let root_identity = match connection.root_identity {
                Some(identity) => identity,
                None => path_dir_identity(&root)?,
            };

            if let Some(scope) = publication.scope.as_ref() {
                return match scope.root_outcome {
                    RootBadgeOutcome::Synced => {
                        let filter = match CombinedSyncTreeFilter::load(&root, Some(scope)) {
                            Ok(filter) => filter,
                            Err(e) => {
                                if std::env::var_os("TRIAL_SYNCED_KEPT").is_none() {
                                    let _ = set_in_sync_state(&root, CF_IN_SYNC_STATE_NOT_IN_SYNC);
                                }
                                notify_explorer(&root);
                                return Err(e);
                            }
                        };
                        if filter.fail_closed {
                            set_in_sync_state(&root, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
                            publish_root_status(
                                connection.connection_key,
                                &root,
                                PROVIDER_STATUS_IDLE,
                            )?;
                            notify_explorer(&root);
                            return Ok(PackagedBadgeCommitOutcome::NeedsReconciliation);
                        }

                        // Certify ONLY entries carrying valid version/USN proofs;
                        // NEVER re-walk the filesystem to discover new files.
                        let (_certified, had_divergence) = apply_verified_entries(
                            &root,
                            root_identity.1,
                            &scope.verified_entries,
                            &filter,
                            stopped,
                        );
                        if had_divergence {
                            set_in_sync_state(&root, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
                            publish_root_status(
                                connection.connection_key,
                                &root,
                                PROVIDER_STATUS_IDLE,
                            )?;
                            notify_explorer(&root);
                            return Ok(PackagedBadgeCommitOutcome::NeedsReconciliation);
                        }

                        mark_excluded_items(&root, &filter, stopped);
                        // Decide root green ONLY AFTER all verified candidates committed.
                        set_pin_state(&root, CF_PIN_STATE_PINNED, CF_SET_PIN_FLAG_NONE)?;
                        set_in_sync_state(&root, CF_IN_SYNC_STATE_IN_SYNC)?;
                        publish_root_status(
                            connection.connection_key,
                            &root,
                            PROVIDER_STATUS_IDLE,
                        )?;
                        notify_explorer_item_and_parents(dir, &root);
                        if root != dir {
                            notify_explorer(&root);
                        }
                        Ok(PackagedBadgeCommitOutcome::Applied)
                    }
                    RootBadgeOutcome::Pending
                    | RootBadgeOutcome::Conflict
                    | RootBadgeOutcome::Error => {
                        if std::env::var_os("TRIAL_RULES_FIRST").is_some() {
                            CombinedSyncTreeFilter::load(&root, Some(scope))?;
                        }
                        // The root first: it is not synced also when the rules
                        // for what is in it cannot be read.
                        set_in_sync_state(&root, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
                        publish_root_status(
                            connection.connection_key,
                            &root,
                            PROVIDER_STATUS_IDLE,
                        )?;
                        notify_explorer(&root);

                        // What the scans left out, and what a pair still has in
                        // conflict or in error.
                        let mut left_out = crate::sync_badge::left_out_but_links();
                        if std::env::var_os("TRIAL_OPEN_IGNORED").is_none() {
                            left_out.extend(crate::cloud_open_items::open_paths(
                                &crate::saved_enabled_cloud_configs(),
                            ));
                        }
                        let left_out = with_the_folders_around(&root, &left_out);
                        let verified =
                            certifiable_entries(&root, &scope.verified_entries, &left_out);
                        let root_only = std::env::var_os("TRIAL_ROOT_ONLY").is_some()
                            && scope.root_outcome != RootBadgeOutcome::Pending;
                        if root_only || (verified.is_empty() && left_out.is_empty()) {
                            return Ok(PackagedBadgeCommitOutcome::Applied);
                        }
                        let filter = match CombinedSyncTreeFilter::load(&root, Some(scope)) {
                            Ok(filter) => filter,
                            Err(e) if verified.is_empty() => {
                                warn!("What was left out of {root:?} keeps its mark: {e}");
                                return Ok(PackagedBadgeCommitOutcome::Applied);
                            }
                            Err(e) => return Err(e),
                        };
                        if !filter.fail_closed {
                            let id = root_identity.1;
                            let _ = apply_verified_entries(&root, id, &verified, &filter, stopped);
                            mark_left_out_pending(&root, id, &left_out, &filter, stopped);
                        }
                        Ok(PackagedBadgeCommitOutcome::Applied)
                    }
                    RootBadgeOutcome::Unchanged => Ok(PackagedBadgeCommitOutcome::Applied),
                };
            }

            // Without an explicit cycle scope carrying version proofs, NEVER promote
            // any file or root to IN_SYNC (Contract A).
            match publication.state {
                SyncBadgeState::Synced => {
                    warn!(
                        "Refusing unscoped packaged Synced update without version proof for {:?}",
                        dir
                    );
                    set_in_sync_state(&root, CF_IN_SYNC_STATE_NOT_IN_SYNC)?;
                    publish_root_status(connection.connection_key, &root, PROVIDER_STATUS_IDLE)?;
                    notify_explorer(&root);
                    Ok(PackagedBadgeCommitOutcome::NeedsReconciliation)
                }
                SyncBadgeState::Syncing
                | SyncBadgeState::Error
                | SyncBadgeState::Conflict
                | SyncBadgeState::New => {
                    let marked = mark_directory_pending(&root, dir, root_identity.1);
                    publish_root_status(connection.connection_key, &root, PROVIDER_STATUS_IDLE)?;
                    if marked? {
                        notify_explorer_item_and_parents(dir, &root);
                    }
                    Ok(PackagedBadgeCommitOutcome::Applied)
                }
                SyncBadgeState::Ignored => {
                    notify_explorer_item_and_parents(dir, &root);
                    Ok(PackagedBadgeCommitOutcome::Applied)
                }
            }
        },
    )? {
        crate::sync_badge::PackagedBadgeSerializedCommit::Committed(outcome) => Ok(outcome),
        crate::sync_badge::PackagedBadgeSerializedCommit::Skipped(_) => {
            Ok(PackagedBadgeCommitOutcome::SkippedStale)
        }
    }
}

/// Updates one file or directory for non-Synced states and refreshes its
/// Explorer parent chain. Single-file `Synced` notifications without a
/// verified version/USN proof are refused (Contract A).
pub fn set_packaged_file_state(
    path: &Path,
    state: crate::sync_badge::SyncBadgeState,
) -> Result<(), String> {
    if state == SyncBadgeState::Synced {
        // Never promote a single file to IN_SYNC without a verified version/USN
        // proof from a completed sync comparison or transfer.
        return Ok(());
    }
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(tracked) = active_connection_for_path(path) else {
        return Ok(());
    };
    let connection = ensure_connection_healthy(tracked)?;
    let root = connection.root_path.clone();
    let root_identity = match connection.root_identity {
        Some(identity) => identity,
        None => path_dir_identity(&root)?,
    };
    let marked = mark_item_pending(&root, path, root_identity.1);
    publish_root_status(connection.connection_key, &root, PROVIDER_STATUS_IDLE)?;
    if marked? {
        notify_explorer_item_and_parents(path, &root);
    }
    Ok(())
}

/// Disconnects only connections registered by `stale_epoch`, re-checking the
/// atomic stop epoch and running flag UNDER `PACKAGED_OPS_LOCK` so a late
/// Start can never disconnect a connection owned by a newer running worker.
pub fn disconnect_packaged_roots_for_stale_epoch(
    stale_epoch: u64,
    read_worker_state: impl FnOnce() -> (u64, bool),
) -> Result<(), String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (current_stop_epoch, worker_running) = read_worker_state();
    let removed = {
        let mut active = ACTIVE_CONNECTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed = Vec::new();
        let mut index = 0;
        while index < active.len() {
            if should_disconnect_connection_for_stale_epoch(
                active[index].epoch,
                stale_epoch,
                current_stop_epoch,
                worker_running,
            ) {
                removed.push(active.remove(index));
            } else {
                index += 1;
            }
        }
        removed
    };
    let mut errors = Vec::new();
    for connection in removed {
        if let Err(e) = disconnect_key(connection.connection_key, &connection.root_path) {
            errors.push(e);
        }
        notify_explorer(&connection.root_path);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Disconnects only connections registered before `stop_epoch` (and untagged
/// connections for that exact stop epoch), re-checking worker state UNDER
/// `PACKAGED_OPS_LOCK` so an ordinary Stop finishing after a newer Start has
/// already been admitted can never disconnect the newer worker's connection.
pub fn disconnect_packaged_roots_for_stop(
    stop_epoch: u64,
    read_worker_state: impl FnOnce() -> (u64, bool),
) -> Result<(), String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (current_stop_epoch, worker_running) = read_worker_state();
    let removed = {
        let mut active = ACTIVE_CONNECTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed = Vec::new();
        let mut index = 0;
        while index < active.len() {
            if should_disconnect_connection_for_stop(
                active[index].epoch,
                stop_epoch,
                current_stop_epoch,
                worker_running,
            ) {
                removed.push(active.remove(index));
            } else {
                index += 1;
            }
        }
        removed
    };
    let mut errors = Vec::new();
    for connection in removed {
        if let Err(e) = disconnect_key(connection.connection_key, &connection.root_path) {
            errors.push(e);
        }
        notify_explorer(&connection.root_path);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Disconnects every tracked root without unregistering it or removing files.
pub fn disconnect_all_packaged_roots() -> Result<(), String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let connections = {
        let mut active = ACTIVE_CONNECTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *active)
    };
    let mut errors = Vec::new();
    for connection in connections {
        if let Err(e) = disconnect_key(connection.connection_key, &connection.root_path) {
            errors.push(e);
        }
        notify_explorer(&connection.root_path);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Clears the Pinned or excluded mark of one item on a no-follow handle, so what is checked
/// is what is written. `Ok(None)` for a reparse point, left as it is: a link's
/// target is not ours, and a cloud tag belongs to whoever registered its root.
/// Otherwise says whether the item was pinned, and whether it is a folder.
fn clear_leftover_pin(path: &Path) -> Result<Option<(bool, bool)>, String> {
    let handle = open_existing_handle(
        path,
        FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0,
        FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let _exposed = ExposedPlaceholders::on_this_thread()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle.0 is a live no-follow handle and info a valid out-parameter.
    unsafe { GetFileInformationByHandle(handle.0, &mut info) }
        .map_err(|e| format!("GetFileInformationByHandle failed for {path:?}: {e}"))?;
    let attributes = info.dwFileAttributes;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Ok(None);
    }
    let pinned = attributes & FILE_ATTRIBUTE_PINNED.0 != 0;
    if pinned {
        // With both bits an item is marked as excluded, see `mark_excluded_items`.
        let ours = FILE_ATTRIBUTE_PINNED.0 | FILE_ATTRIBUTE_UNPINNED.0;
        set_handle_file_attributes(handle.0, attributes & !ours, path)?;
    }
    Ok(Some((pinned, attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0)))
}

/// Why a folder that is no root of ours keeps all it has: it is in a root of
/// another program, or Windows could not say whether it is.
fn why_to_leave(root: Result<Option<SyncRootStandardInfo>, String>) -> Option<String> {
    match root {
        Ok(None) => None,
        Ok(Some(info)) => Some(format!(
            "it belongs to a sync root of {:?}",
            info.provider_name
        )),
        Err(_) if std::env::var_os("TRIAL_NO_ANSWER").is_some() => None,
        Err(e) => Some(e),
    }
}

/// Clears the Pinned bits a former AeroFTP root left on `folder` when its
/// registration went away without a restore (an uninstall while paused): with
/// no root, `CfSetPinState` answers that these are no cloud files. Only that
/// bit changes. A folder that belongs to a registered root, or for which
/// Windows cannot tell, is not touched; nor is anything when cloud items cannot
/// be told from plain ones. Leftover pins do no harm on a plain
/// folder, so an item that fails is counted and logged and never fails the
/// caller.
fn clear_leftover_pins(folder: &Path) {
    if let Some(reason) = why_to_leave(query_sync_root_by_path(folder)) {
        warn!("Leaving Pinned attributes in {folder:?}: {reason}");
        return;
    }
    if let Err(e) = ExposedPlaceholders::on_this_thread() {
        warn!("Leaving Pinned attributes in {folder:?}: {e}");
        return;
    }
    let (mut cleared, mut failed) = (0usize, 0usize);
    let mut pending = vec![folder.to_path_buf()];
    while let Some(path) = pending.pop() {
        let mut note_failure = |e: String| {
            // The count says how many; the first ones say why.
            if failed < 5 {
                warn!("Could not clear a leftover Pinned attribute: {e}");
            }
            failed += 1;
        };
        let is_dir = match clear_leftover_pin(&path) {
            Ok(Some((pinned, is_dir))) => {
                cleared += usize::from(pinned);
                is_dir
            }
            Ok(None) => false,
            Err(e) => {
                note_failure(e);
                false
            }
        };
        if !is_dir {
            continue;
        }
        match std::fs::read_dir(&path) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => pending.push(entry.path()),
                        Err(e) => note_failure(format!("read_dir failed in {path:?}: {e}")),
                    }
                }
            }
            Err(e) => note_failure(format!("read_dir failed for {path:?}: {e}")),
        }
    }
    if failed > 0 {
        warn!(
            "Cleared {cleared} leftover Pinned attribute(s) in {folder:?}; {failed} item(s) failed"
        );
    } else if cleared > 0 {
        info!("Cleared {cleared} leftover Pinned attribute(s) in {folder:?}");
    }
}

/// Disables and restores a packaged root when it is verifiably ours.
/// Even if the WinRT registration was already removed by a previous partial
/// attempt, the Pinned attributes it left are cleared and any leftover
/// AeroFTP-owned `desktop.ini` is still cleaned up, with its errors propagated
/// so a retry cannot silently leave residues behind. A folder that is now in a
/// sync root of another program, or for which Windows cannot tell, keeps all it
/// has, our icon file too.
pub fn disable_and_unregister_packaged_root(path: &Path) -> Result<(), String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _com = ComApartmentGuard::new()?;
    if !StorageProviderSyncRootManager::IsSupported().unwrap_or(false) {
        return Ok(());
    }
    let removed_root = unregister_packaged_if_owned_inner(path)?;
    if !removed_root && path.is_dir() {
        if let Some(reason) = why_to_leave(query_sync_root_by_path(path)) {
            warn!("Leaving {path:?} as it is: {reason}");
            return Ok(());
        }
        clear_leftover_pins(path);
        match remove_our_desktop_ini(path)? {
            DesktopIniRemoval::RemovedOurs => {
                info!("Removed leftover AeroFTP desktop.ini from {path:?}");
                clear_root_readonly(path)?;
                notify_explorer(path);
            }
            DesktopIniRemoval::Absent | DesktopIniRemoval::LeftForeign => {}
        }
    }
    Ok(())
}

/// Restores and unregisters every packaged root owned by the current user.
pub fn unregister_all_packaged_roots() -> Result<(), String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _com = ComApartmentGuard::new()?;
    if !StorageProviderSyncRootManager::IsSupported().unwrap_or(false) {
        return Ok(());
    }
    let user_sid = current_user_sid()?;
    let mut errors = Vec::new();
    for root in registered_packaged_roots()? {
        if !matches!(
            classify_packaged_root(Some(&root.id), &root.context, Some(&user_sid)),
            PackagedRootOwnership::Ours
        ) {
            continue;
        }
        match verify_registered_root(&root, &user_sid) {
            Ok(true) => {
                if let Err(e) = restore_and_unregister_packaged_root_inner(&root.path, &root.id) {
                    errors.push(e);
                }
            }
            Ok(false) => {
                warn!(
                    "Packaged root {:?} at {:?} failed exact-root verification: left untouched",
                    root.id, root.path
                );
            }
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Briefly connects a terminated root so its stale provider status and Explorer
/// checkmarks are cleared, then disconnects without changing registration.
fn clear_terminated_provider_status(root: &Path) -> Result<(), String> {
    if let Err(e) = disconnect_tracked_root(root, None) {
        warn!("Failed to clear an old tracked connection at {root:?}: {e}");
    }
    let key = connect_root(root)?;
    let update_result = publish_root_status(key, root, PROVIDER_STATUS_DISCONNECTED);
    if let Err(ref e) = update_result {
        warn!("Failed to clear terminated provider status at {root:?}: {e}");
    }
    let disconnect_result = disconnect_key(key, root);
    notify_root_and_children(root);
    match (update_result, disconnect_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(u), Ok(())) => Err(u),
        (Ok(()), Err(d)) => Err(d),
        (Err(u), Err(d)) => Err(format!("{u}; {d}")),
    }
}

/// Applies the policy startup action to each packaged root owned by this user.
///
/// When `config` is `None` (cloud_config.json could not be read or parsed),
/// existing packaged roots are NEVER unregistered; only a crashed provider
/// status (`0xC0000001`) is cleared so stale checkmarks do not persist.
pub fn heal_and_check_crash_on_startup(
    config: Option<&crate::cloud_config::CloudConfig>,
) -> Result<(), String> {
    let _ops = PACKAGED_OPS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _com = ComApartmentGuard::new()?;
    if !StorageProviderSyncRootManager::IsSupported().unwrap_or(false) {
        return Ok(());
    }

    let user_sid = current_user_sid()?;
    let mut errors = Vec::new();
    for root in registered_packaged_roots()? {
        if !matches!(
            classify_packaged_root(Some(&root.id), &root.context, Some(&user_sid)),
            PackagedRootOwnership::Ours
        ) {
            continue;
        }
        let info = match query_sync_root_by_path(&root.path) {
            Ok(info) => info,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        let provider_status = info.as_ref().map(|info| info.provider_status);
        let action = match config {
            Some(cfg) => {
                let configured_root = paths_match(&root.path, &cfg.local_folder);
                startup_recovery_action_with_config_health(
                    true,
                    cfg.enabled && configured_root,
                    cfg.paused,
                    cfg.sync_on_startup,
                    provider_status,
                )
            }
            None => startup_recovery_action_with_config_health(
                false,
                false,
                false,
                false,
                provider_status,
            ),
        };
        if matches!(&action, StartupRecoveryAction::None) {
            continue;
        }

        let verified = match info.as_ref() {
            Some(info) => match exact_root(&root.path, info) {
                Ok(exact) => {
                    exact
                        && info.identity == root.context
                        && matches!(
                            classify_packaged_root(Some(&root.id), &info.identity, Some(&user_sid),),
                            PackagedRootOwnership::Ours
                        )
                }
                Err(e) => {
                    errors.push(e);
                    false
                }
            },
            None => false,
        };
        if !verified {
            // If the folder is confirmed absent on disk (with an accessible parent)
            // and the WinRT registration is already verified as ours for this user,
            // unregister only the dead WinRT entry on UnregisterOrphan so a deleted
            // folder does not leave a permanent ghost entry in Explorer's nav pane.
            let confirmed_absent = matches!(action, StartupRecoveryAction::UnregisterOrphan)
                && matches!(
                    std::fs::symlink_metadata(&root.path),
                    Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
                )
                && root
                    .path
                    .parent()
                    .and_then(|p| std::fs::symlink_metadata(p).ok())
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
            if confirmed_absent {
                info!(
                    "Unregistering dead WinRT sync root {:?} for absent folder {:?}",
                    root.id, root.path
                );
                if let Err(e) = disconnect_tracked_root(&root.path, Some(&root.id)) {
                    warn!(
                        "Failed to disconnect absent packaged root {:?}: {e}",
                        root.path
                    );
                }
                if let Err(e) =
                    StorageProviderSyncRootManager::Unregister(&HSTRING::from(root.id.as_str()))
                {
                    errors.push(format!(
                        "StorageProviderSyncRootManager::Unregister({}) failed: {e}",
                        root.id
                    ));
                }
                continue;
            }
            warn!(
                "Startup action for packaged root {:?} at {:?} was not applied because exact-root ownership was not verified",
                root.id, root.path
            );
            continue;
        }

        match action {
            StartupRecoveryAction::UnregisterOrphan => {
                if let Err(e) = restore_and_unregister_packaged_root_inner(&root.path, &root.id) {
                    errors.push(e);
                }
            }
            StartupRecoveryAction::ClearStaleTerminatedStatus => {
                warn!(
                    "Clearing stale terminated status 0xC0000001 for packaged root {:?}",
                    root.path
                );
                if let Err(e) = clear_terminated_provider_status(&root.path) {
                    errors.push(e);
                }
            }
            StartupRecoveryAction::ReconnectAndRescan => {
                info!(
                    "Prior packaged provider crash detected at {:?}; background sync will reconnect and rescan",
                    root.path
                );
                if provider_status
                    .map(provider_status_indicates_crash)
                    .unwrap_or(false)
                {
                    if let Err(e) = clear_terminated_provider_status(&root.path) {
                        errors.push(e);
                    }
                }
            }
            StartupRecoveryAction::None => {}
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(test)]
mod windows_tests {
    use super::*;
    use windows::Win32::Storage::CloudFilters::{
        CfRegisterSyncRoot, CF_HYDRATION_POLICY, CF_HYDRATION_POLICY_FULL,
        CF_HYDRATION_POLICY_MODIFIER_NONE, CF_POPULATION_POLICY, CF_POPULATION_POLICY_ALWAYS_FULL,
        CF_POPULATION_POLICY_MODIFIER_NONE, CF_REGISTER_FLAG_NONE, CF_SYNC_POLICIES,
        CF_SYNC_REGISTRATION,
    };
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_ARCHIVE;

    /// The icon file and the read-only mark went away from a folder whose owner
    /// Windows had not told.
    #[test]
    fn a_folder_windows_cannot_tell_about_keeps_what_it_has() {
        let theirs = SyncRootStandardInfo {
            root_file_id: 1,
            provider_name: "Theirs".into(),
            provider_version: String::new(),
            identity: Vec::new(),
            provider_status: 0,
        };
        assert!(why_to_leave(Ok(Some(theirs))).is_some_and(|reason| reason.contains("Theirs")));
        assert_eq!(
            why_to_leave(Err("no answer".into())),
            Some("no answer".into())
        );
        assert_eq!(why_to_leave(Ok(None)), None);
    }

    /// N1 Windows regression: clearing `READONLY | HIDDEN | SYSTEM` when the
    /// `ARCHIVE` bit is NOT set must normalize `0` to `FILE_ATTRIBUTE_NORMAL`
    /// so `desktop.ini` cleanup and `discard_backup_handle` both succeed.
    #[test]
    fn desktop_ini_cleanup_and_backup_discard_clear_readonly_without_archive_bit() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join("AeroFTP.exe");
        let icon = root_icon_resource(exe_path.to_str().unwrap()).unwrap();
        let ini_content = build_desktop_ini(&icon).unwrap();
        let ini_path = dir.path().join("desktop.ini");
        std::fs::write(&ini_path, &ini_content).unwrap();
        let h_ini = path_hstring(&ini_path).unwrap();
        let ro_no_archive =
            FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
        // SAFETY: h_ini is alive and points to our temp desktop.ini.
        unsafe {
            SetFileAttributesW(&h_ini, FILE_FLAGS_AND_ATTRIBUTES(ro_no_archive)).unwrap();
        }
        assert_eq!(
            remove_our_desktop_ini(dir.path()).unwrap(),
            DesktopIniRemoval::RemovedOurs
        );
        assert!(
            !ini_path.exists(),
            "desktop.ini without ARCHIVE bit must be deleted cleanly"
        );

        let bak_path = dir.path().join(".aeroftp_bak_ro.aerotmp");
        std::fs::write(&bak_path, b"backup-bytes").unwrap();
        let h_bak = path_hstring(&bak_path).unwrap();
        // SAFETY: h_bak is alive and points to our temp backup file.
        unsafe {
            SetFileAttributesW(&h_bak, FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_READONLY.0))
                .unwrap();
        }
        // SAFETY: h_bak is alive and points to our temp backup file opened with
        // exclusive FILE_SHARE_READ for attribute clearing and delete-on-close.
        let raw = unsafe {
            CreateFileW(
                &h_bak,
                FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0 | DELETE.0 | SYNCHRONIZE.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .unwrap()
        };
        discard_backup_handle(SafeHandle(raw), &bak_path);
        assert!(
            !bak_path.exists(),
            "readonly backup without ARCHIVE bit must be deleted cleanly"
        );
    }

    /// N3 + R3-3 Windows regression: holding the exclusive `FILE_SHARE_READ`
    /// staging handle across `FileRenameInfo` promotion blocks any concurrent
    /// writer until handle close, and post-close verification returns the final
    /// post-close USN + SHA-256 matching what `capture_local_proof` observes.
    #[test]
    fn staged_promotion_blocks_concurrent_metadata_preserving_edit_until_verified() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join(".aeroftp_dl_lock.aerotmp");
        let dest = dir.path().join("protected.bin");
        std::fs::write(&staging, b"AAAA").unwrap();

        let (handle, staged_proof) = open_and_prepare_staging_exclusive(&staging, None).unwrap();
        rename_handle_no_replace(handle.0, &dest).unwrap();

        // While `handle` is still open before verification, a concurrent writer
        // attempting a same-size/same-mtime substitution MUST be blocked.
        let write_attempt = std::fs::OpenOptions::new().write(true).open(&dest);
        assert!(
            write_attempt.is_err(),
            "promoted file must reject concurrent writers before installed-proof capture"
        );

        let installed = verify_promoted_staging_handle(handle, &dest, &staged_proof).unwrap();
        assert!(installed.content_sha256.is_some());
        assert_eq!(std::fs::read(&dest).unwrap(), b"AAAA");
        // R3-3: returned USN must match the final post-close USN on disk so
        // the certification does not trip on the handle's USN_REASON_CLOSE.
        let disk_after = capture_local_proof(&dest).unwrap();
        assert_eq!(installed.usn, disk_after.usn);
    }

    /// The proof of a stamped upload names the USN the file keeps once every
    /// handle is closed: the same one `capture_local_proof` reads next.
    #[test]
    fn a_stamped_upload_proof_still_names_the_file_after_the_handle_closes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sent.bin");
        std::fs::write(&file, b"payload").unwrap();
        let sent = capture_local_proof(&file).unwrap();
        let server_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();

        for new_mtime in [Some(server_time), None] {
            let expected = capture_local_proof(&file).unwrap();
            let UploadStampOutcome::Verified { proof, stamped } =
                stamp_mtime_and_verify_proof(&file, &expected, new_mtime)
            else {
                panic!("a file nobody else has open must be proven");
            };
            assert_eq!(stamped, new_mtime);
            let on_disk = capture_local_proof(&file).unwrap();
            assert_eq!(proof.usn, on_disk.usn, "stamp {new_mtime:?}");
            assert_eq!(on_disk.modified_nanos, Some(1_700_000_000_000_000_000));
            assert!(proof.matches_identity_and_version(&on_disk));
        }

        // `sent` is now an old version: nothing is written over the file.
        let other_time = chrono::DateTime::from_timestamp(1_600_000_000, 0).unwrap();
        let before = capture_local_proof(&file).unwrap();
        assert!(matches!(
            stamp_mtime_and_verify_proof(&file, &sent, Some(other_time)),
            UploadStampOutcome::Diverged
        ));
        assert_eq!(capture_local_proof(&file).unwrap(), before);
    }

    /// `FILE_SHARE_READ` keeps writers out only on a handle that asks for data.
    #[test]
    fn the_upload_stamp_handle_keeps_writers_and_renames_out() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sent.bin");
        std::fs::write(&file, b"payload").unwrap();
        let write = || std::fs::OpenOptions::new().write(true).open(&file);

        let (handle, writers_kept_out) = open_uploaded_file(&file, true).unwrap();
        assert!(writers_kept_out);
        assert!(write().is_err(), "a writer opened the file being stamped");
        assert!(std::fs::rename(&file, dir.path().join("moved.bin")).is_err());
        drop(handle);
        assert!(write().is_ok());
    }

    /// A file another program holds open for writing keeps the stamp, so the
    /// baseline agrees with the remote, and gets no proof. A changed one gets
    /// neither.
    #[test]
    fn an_upload_held_open_by_a_writer_is_stamped_but_not_proven() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sent.bin");
        std::fs::write(&file, b"payload").unwrap();
        let mut writer = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        let expected = capture_local_proof(&file).unwrap();
        let server_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();

        let outcome = stamp_mtime_and_verify_proof(&file, &expected, Some(server_time));
        assert!(
            matches!(outcome, UploadStampOutcome::Unproven { stamped } if stamped == Some(server_time)),
            "{outcome:?}"
        );
        let stamped = capture_local_proof(&file).unwrap();
        assert_eq!(stamped.modified_nanos, Some(1_700_000_000_000_000_000));

        writer.write_all(b"EDITED!").unwrap();
        writer.sync_all().unwrap();
        let edited = capture_local_proof(&file).unwrap();
        let outcome = stamp_mtime_and_verify_proof(&file, &stamped, Some(server_time));
        assert!(
            matches!(outcome, UploadStampOutcome::Diverged),
            "{outcome:?}"
        );
        assert_eq!(capture_local_proof(&file).unwrap(), edited);
    }

    /// A file sent long before `edit`: the change time moves in steps.
    fn sent_and_held_open(file: &Path) -> (VerifiedLocalProof, std::fs::File) {
        std::fs::write(file, b"payload").unwrap();
        filetime::set_file_mtime(file, filetime::FileTime::from_unix_time(1_600_000_000, 0))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let writer = std::fs::OpenOptions::new().write(true).open(file).unwrap();
        (capture_local_proof(file).unwrap(), writer)
    }

    /// Whether the next cycle reads the file as changed since a baseline that
    /// names `baseline`.
    fn reads_as_edited(file: &Path, baseline: chrono::DateTime<chrono::Utc>) -> bool {
        let on_disk = std::fs::metadata(file).unwrap().modified().unwrap();
        !crate::sync::timestamps_equal(
            Some(on_disk.into()),
            Some(baseline),
            crate::sync_core::mtime::ModifyWindow::LOCAL,
        )
    }

    /// A write that ends just before the stamp still reads as a local edit,
    /// whether its program closes the file, flushes it or keeps it open, and
    /// also when the server dates the upload at the same moment.
    #[test]
    fn an_edit_under_the_stamp_still_reads_as_edited() {
        use std::io::Write;
        let long_ago = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        for (case, closes, flushes) in [
            ("closed before the stamp", true, false),
            ("closed after the stamp", false, false),
            ("flushed, closed after the stamp", false, true),
        ] {
            for dated_now in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("sent.bin");
                let (expected, mut writer) = sent_and_held_open(&file);
                let now = chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0);
                let server_time = if dated_now { now.unwrap() } else { long_ago };
                let kept = std::rc::Rc::new(core::cell::Cell::new(None));
                let keep = kept.clone();
                let edit = Box::new(move || {
                    writer.write_all(b"EDITED!").unwrap();
                    if flushes {
                        writer.sync_all().unwrap();
                    }
                    if !closes {
                        keep.set(Some(writer));
                    }
                });

                let outcome = stamp_while_edited(&file, &expected, Some(server_time), edit, true);
                assert!(
                    matches!(outcome, UploadStampOutcome::Unproven { stamped } if stamped == Some(server_time)),
                    "{case}: {outcome:?}"
                );
                assert_eq!(kept.take().is_some(), !closes);
                assert!(
                    reads_as_edited(&file, server_time),
                    "{case}, server's time is now: {dated_now}"
                );
            }
        }
    }

    /// When the time that shows the edit cannot be set, the file looks like the
    /// one that was sent: the outcome says so.
    #[test]
    fn an_edit_that_cannot_be_shown_leaves_the_upload_unsettled() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sent.bin");
        let (expected, mut writer) = sent_and_held_open(&file);
        let server_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let edit = Box::new(move || writer.write_all(b"EDITED!").unwrap());
        let outcome = stamp_while_edited(&file, &expected, Some(server_time), edit, false);
        assert!(!reads_as_edited(&file, server_time));
        assert!(
            matches!(outcome, UploadStampOutcome::Unsettled),
            "{outcome:?}"
        );
    }

    /// When the server's time is not written, no other time is either. Without
    /// a change time to compare, nothing is written on a file held open.
    #[test]
    fn a_file_held_open_that_gets_no_stamp_keeps_its_own_time() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sent.bin");
        let (expected, _writer) = sent_and_held_open(&file);
        let server_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();

        let refused = core::cell::Cell::new(0);
        let calls = StampCalls {
            set_times: &|_, _, _| {
                refused.set(refused.get() + 1);
                false
            },
            ..StampCalls::real()
        };
        let outcome = stamp_and_prove_with(&file, &expected, Some(server_time), &calls);
        assert!(
            matches!(outcome, UploadStampOutcome::Unproven { stamped: None }),
            "{outcome:?}"
        );
        assert_eq!(refused.get(), 1);

        let calls = StampCalls {
            change_time: &|_| None,
            ..StampCalls::real()
        };
        let outcome = stamp_and_prove_with(&file, &expected, Some(server_time), &calls);
        assert!(
            matches!(outcome, UploadStampOutcome::Diverged),
            "{outcome:?}"
        );
        assert_eq!(capture_local_proof(&file).unwrap(), expected);
    }

    /// When the close record cannot be written, the USN would be old as soon as
    /// the handle closes: the time stays on the file, without a proof.
    #[test]
    fn an_upload_whose_close_record_fails_is_stamped_but_not_proven() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sent.bin");
        std::fs::write(&file, b"payload").unwrap();
        let expected = capture_local_proof(&file).unwrap();
        let server_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();

        let outcome = stamp_and_prove_with(
            &file,
            &expected,
            Some(server_time),
            &StampCalls {
                write_close_record: &|_| false,
                ..StampCalls::real()
            },
        );
        assert!(
            matches!(outcome, UploadStampOutcome::Unproven { stamped } if stamped == Some(server_time)),
            "{outcome:?}"
        );
        assert_eq!(
            capture_local_proof(&file).unwrap().modified_nanos,
            Some(1_700_000_000_000_000_000)
        );
    }

    /// On a volume without USNs (exFAT, FAT32, a network share) an unchanged
    /// upload keeps the server's time, or every upload would be downloaded
    /// again, and gets no proof. One whose bytes changed behind the same size
    /// and time, one being written, and one with a USN on a single side are
    /// changed files: nothing is written on them.
    #[test]
    fn an_upload_on_a_volume_without_usns_is_stamped_but_not_proven() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sent.bin");
        std::fs::write(&file, b"payload").unwrap();
        let sent_time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        filetime::set_file_mtime(&file, sent_time).unwrap();
        let with_usn = capture_local_proof(&file).unwrap();
        let handle = open_existing_handle(
            &file,
            FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .unwrap();
        let expected = VerifiedLocalProof {
            usn: None,
            content_sha256: Some(hash_handle_sha256(handle.0).unwrap()),
            ..with_usn
        };
        let without_digest = VerifiedLocalProof {
            content_sha256: None,
            ..expected
        };
        drop(handle);
        let server_time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let stamp = |expected: &VerifiedLocalProof, read_usn: fn(HANDLE) -> Option<i64>| {
            stamp_and_prove_with(
                &file,
                expected,
                Some(server_time),
                &StampCalls {
                    read_usn: &read_usn,
                    write_close_record: &|_| false,
                    ..StampCalls::real()
                },
            )
        };
        let time = || capture_local_proof(&file).unwrap().modified_nanos;
        let unstamped = Some(1_600_000_000_000_000_000);

        for (outcome, case) in [
            (stamp(&with_usn, |_| None), "USN only when sent"),
            (stamp(&expected, read_handle_usn), "USN only now"),
            (stamp(&without_digest, |_| None), "no digest when sent"),
        ] {
            assert!(matches!(outcome, UploadStampOutcome::Diverged), "{case}");
        }
        let writer = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        let outcome = stamp(&expected, |_| None);
        assert!(
            matches!(outcome, UploadStampOutcome::Diverged),
            "being written"
        );
        drop(writer);
        std::fs::write(&file, b"EDITED!").unwrap();
        filetime::set_file_mtime(&file, sent_time).unwrap();
        let outcome = stamp(&expected, |_| None);
        assert!(matches!(outcome, UploadStampOutcome::Diverged), "edited");
        assert_eq!(time(), unstamped);

        std::fs::write(&file, b"payload").unwrap();
        filetime::set_file_mtime(&file, sent_time).unwrap();
        let outcome = stamp(&expected, |_| None);
        assert!(
            matches!(outcome, UploadStampOutcome::Unproven { stamped } if stamped == Some(server_time)),
            "{outcome:?}"
        );
        assert_eq!(time(), Some(1_700_000_000_000_000_000));
    }

    /// 13 September 2020, as a FILETIME.
    const OLD_DATE: i64 = 132_444_736_000_000_000;

    /// Give `file` [`OLD_DATE`], and `change` as its change time.
    fn put_times_back(file: &Path, change: i64) {
        let handle =
            open_existing_handle(file, FILE_WRITE_ATTRIBUTES.0, FILE_FLAG_OPEN_REPARSE_POINT)
                .unwrap();
        assert!(set_handle_times(handle.0, OLD_DATE, change), "setup");
    }

    /// With the change journal of the volume off, a save after the scan that
    /// puts the date back shows by the change time. A file nobody saved lately
    /// is not read for it, and reading it does not look like a save.
    #[test]
    fn a_save_with_the_date_put_back_shows_without_a_usn() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("saved.bin");
        std::fs::write(&file, b"before").unwrap();
        put_times_back(&file, KEEP_CHANGE_TIME);
        let look = || capture_scan_proof_with(&file, |_| None).unwrap();
        let written = look().change_time.expect("setup: a change time");
        let a_minute_before = written - 600_000_000;
        put_times_back(&file, a_minute_before);
        let scanned = look();
        assert_eq!(scanned.change_time, Some(a_minute_before), "setup");
        assert!(scanned.content_sha256.is_none(), "its content was read");
        assert_eq!(std::fs::read(&file).unwrap(), b"before");
        assert!(scanned.is_unchanged_in(&look()), "setup: only read");

        std::fs::write(&file, b"edited").unwrap();
        put_times_back(&file, KEEP_CHANGE_TIME);
        let now = look();
        assert!(
            scanned.matches_identity_and_version(&now),
            "setup: size and date say nothing"
        );
        assert!(!scanned.is_unchanged_in(&now), "the save shows");
    }

    /// The change time moves in steps of the system clock: a save in the step
    /// of the look leaves it as it is, which is set here by hand. The content,
    /// read because the file had just changed, tells the two apart.
    #[test]
    fn a_save_in_the_clock_step_of_the_look_shows_without_a_usn() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("saved.bin");
        std::fs::write(&file, b"before").unwrap();
        put_times_back(&file, KEEP_CHANGE_TIME);
        let look = || capture_scan_proof_with(&file, |_| None).unwrap();
        let scanned = look();
        let changed = scanned.change_time.expect("setup: a change time");
        assert!(scanned.is_unchanged_in(&look()), "setup: only read");

        std::fs::write(&file, b"edited").unwrap();
        put_times_back(&file, changed);
        let now = look();
        let without_content = |proof: VerifiedLocalProof| VerifiedLocalProof {
            content_sha256: None,
            ..proof
        };
        assert_eq!(
            without_content(now),
            without_content(scanned),
            "setup: the disk says nothing"
        );
        assert!(!scanned.is_unchanged_in(&now), "the save shows");
    }

    /// R3-1 + R3-3 Windows regression: a packaged download without a usable
    /// NTFS USN (`usn: None`, e.g. exFAT / SMB) succeeds for both absent and
    /// existing destinations when SHA-256 matches, and REJECTS a concurrent
    /// edit with different bytes, identical size, and identical mtime.
    #[test]
    fn packaged_download_without_usn_uses_content_hash_and_rejects_same_size_same_mtime_edit() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("nousn.bin");
        let staging_ok = dir.path().join(".aeroftp_dl_ok.aerotmp");
        std::fs::write(&dest, b"OLD!").unwrap();
        std::fs::write(&staging_ok, b"NEW!").unwrap();

        let mut expected_no_usn = capture_local_proof(&dest).unwrap();
        expected_no_usn.usn = None;
        expected_no_usn.content_sha256 = Some(Sha256::digest(b"OLD!").into());

        // 1. Clean replacement without USN succeeds and preserves content hash.
        let installed = install_staged_download_preserving_concurrent_changes(
            &staging_ok,
            &dest,
            Some(&expected_no_usn),
            None,
            None,
        )
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"NEW!");
        assert_eq!(
            installed.content_sha256,
            Some(Sha256::digest(b"NEW!").into())
        );

        // 2. Concurrent edit with DIFFERENT content, SAME size, SAME mtime MUST
        //    be rejected when USN is absent.
        let mut expected_before_edit = capture_local_proof(&dest).unwrap();
        let orig_mtime = std::fs::metadata(&dest).unwrap().modified().unwrap();
        expected_before_edit.usn = None;
        expected_before_edit.content_sha256 = Some(Sha256::digest(b"NEW!").into());

        std::fs::write(&dest, b"EDIT").unwrap();
        filetime::set_file_mtime(&dest, filetime::FileTime::from_system_time(orig_mtime)).unwrap();

        let staging_blocked = dir.path().join(".aeroftp_dl_blocked.aerotmp");
        std::fs::write(&staging_blocked, b"REM!").unwrap();
        let err = install_staged_download_preserving_concurrent_changes(
            &staging_blocked,
            &dest,
            Some(&expected_before_edit),
            None,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, TransactionalReplaceError::Unrecovered { .. }),
            "same-size same-mtime edit without USN must be rejected: {err:?}"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"EDIT",
            "concurrent user edit must be preserved untouched"
        );
        assert!(!staging_blocked.exists());
    }

    /// Folder the live Cloud Files tests create their own root in. They write
    /// a sync root registration for the current user, so they never run by
    /// accident: `--ignored` alone is refused.
    fn live_cloud_files_dir() -> tempfile::TempDir {
        let base = std::env::var_os("AEROFTP_CLOUD_FILES_LIVE_DIR").expect(
            "set AEROFTP_CLOUD_FILES_LIVE_DIR to an NTFS folder, in a test account or in CI only",
        );
        tempfile::Builder::new()
            .prefix("aeroftp-cloud-files-")
            .tempdir_in(base)
            .unwrap()
    }

    /// A sync root of this test, registered under a provider of its own. The
    /// drop restores the tree and unregisters it, after a failure too.
    struct LiveSyncRoot(PathBuf);

    impl LiveSyncRoot {
        fn register(path: &Path) -> Self {
            let name = HSTRING::from("AeroFTP test provider");
            let version = HSTRING::from("1.0");
            let identity = b"aeroftp-live-test";
            let registration = CF_SYNC_REGISTRATION {
                StructSize: core::mem::size_of::<CF_SYNC_REGISTRATION>() as u32,
                ProviderName: PCWSTR(name.as_ptr()),
                ProviderVersion: PCWSTR(version.as_ptr()),
                SyncRootIdentity: identity.as_ptr() as *const core::ffi::c_void,
                SyncRootIdentityLength: identity.len() as u32,
                ProviderId: GUID::from_u128(0x6a1f0c52_9f0e_4a7b_8d55_2f4d3c1b7e90),
                ..Default::default()
            };
            let policies = CF_SYNC_POLICIES {
                StructSize: core::mem::size_of::<CF_SYNC_POLICIES>() as u32,
                Hydration: CF_HYDRATION_POLICY {
                    Primary: CF_HYDRATION_POLICY_FULL,
                    Modifier: CF_HYDRATION_POLICY_MODIFIER_NONE,
                },
                Population: CF_POPULATION_POLICY {
                    Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
                    Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
                },
                ..Default::default()
            };
            // SAFETY: the path, the registration, the policies and every string
            // and slice they point to outlive the synchronous call.
            unsafe {
                CfRegisterSyncRoot(
                    &path_hstring(path).unwrap(),
                    &registration,
                    &policies,
                    CF_REGISTER_FLAG_NONE,
                )
            }
            .expect("register the test sync root");
            Self(path.to_path_buf())
        }
    }

    impl Drop for LiveSyncRoot {
        fn drop(&mut self) {
            let mut paths = vec![self.0.clone()];
            let mut next = 0;
            while let Some(dir) = paths.get(next).cloned() {
                next += 1;
                paths.extend(
                    std::fs::read_dir(&dir)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|entry| entry.path()),
                );
            }
            for path in paths.iter().skip(1).rev() {
                if let Err(e) = revert_placeholder(path) {
                    eprintln!("cleanup: {e}");
                }
            }
            // SAFETY: the path outlives the synchronous call.
            let unregistered = unsafe { CfUnregisterSyncRoot(&path_hstring(&self.0).unwrap()) };
            if let Err(e) = unregistered {
                eprintln!("cleanup: CfUnregisterSyncRoot failed for {:?}: {e}", self.0);
            }
        }
    }

    /// What the tests themselves read, whatever the code under test does.
    fn exposed() -> ExposedPlaceholders {
        ExposedPlaceholders::with_calls(*PLACEHOLDER_MODE_CALLS).unwrap()
    }

    /// The mode is what it was once the guard is gone, nested guards and a
    /// panic included.
    #[test]
    fn placeholders_are_exposed_only_while_the_guard_lives() {
        let calls = PLACEHOLDER_MODE_CALLS.unwrap();
        // SAFETY: the calls take a plain value or nothing, on this thread only.
        let (set, mode) = (
            |mode: i8| unsafe { (calls.set_thread)(mode) },
            || unsafe { (calls.query_thread)() },
        );
        let hidden = 1;
        let before = set(hidden);
        {
            let _outer = exposed();
            drop(exposed());
            assert_eq!(mode(), PHCM_EXPOSE_PLACEHOLDERS, "the outer guard lives");
        }
        assert_eq!(mode(), hidden);
        let panicked = std::panic::catch_unwind(|| {
            let _exposed = exposed();
            panic!("while exposed");
        });
        assert!(panicked.is_err());
        assert_eq!(mode(), hidden);
        set(before);
    }

    /// Calls that are missing, that fail or that change nothing give no guard.
    #[test]
    fn placeholders_that_stay_hidden_give_no_guard() {
        unsafe extern "system" fn refuses(_mode: i8) -> i8 {
            -1
        }
        unsafe extern "system" fn ignores(_mode: i8) -> i8 {
            1
        }
        unsafe extern "system" fn hidden() -> i8 {
            1
        }
        assert!(ExposedPlaceholders::with_calls(Err("gone")).is_err());
        for set_thread in [refuses as SetThreadPlaceholderMode, ignores] {
            let calls = PlaceholderModeCalls {
                set_thread,
                query_thread: hidden,
                query_process: hidden,
            };
            assert!(ExposedPlaceholders::with_calls(Ok(calls)).is_err());
        }
    }

    /// When placeholders cannot be exposed, a plain-looking item is not taken
    /// for a plain one: no walk accepts it and no proof says what it is.
    #[test]
    fn an_item_that_may_be_a_hidden_placeholder_is_not_taken_for_a_plain_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, b"mine").unwrap();
        let root_id = path_dir_identity(dir.path()).unwrap().1;
        let handle =
            open_existing_handle(&file, FILE_READ_ATTRIBUTES.0, FILE_FLAG_OPEN_REPARSE_POINT)
                .unwrap();
        let read = || {
            let walked = classify_tree_entry(dir.path(), &file, root_id, TreeWalkMode::Restore);
            let (_, _, is_placeholder) = read_handle_proof(handle.0).unwrap();
            (walked.is_ok(), is_placeholder)
        };
        assert_eq!(read(), (true, Some(false)));
        HIDE_PLACEHOLDER_CALLS.with(|hide| hide.set(true));
        let without_calls = read();
        HIDE_PLACEHOLDER_CALLS.with(|hide| hide.set(false));
        assert_eq!(without_calls, (false, None));
    }

    /// A restore that cannot tell placeholders from plain files says which call
    /// is missing and changes nothing, so it can be tried again.
    #[test]
    fn a_restore_without_the_placeholder_calls_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file.txt"), b"mine").unwrap();
        let exe = std::env::current_exe().unwrap();
        let icon = root_icon_resource(exe.to_str().unwrap()).unwrap();
        ensure_desktop_ini(&root, &icon).unwrap();
        let root_attributes = file_attributes(&root).unwrap() | FILE_ATTRIBUTE_READONLY.0;
        set_file_attributes(&root, root_attributes).unwrap();
        let ini = root.join("desktop.ini");
        let ini_before = (std::fs::read(&ini).unwrap(), file_attributes(&ini).unwrap());

        HIDE_PLACEHOLDER_CALLS.with(|hide| hide.set(true));
        let restored = restore_and_unregister_packaged_root_inner(&root, "AeroFTP-test!none!none");
        HIDE_PLACEHOLDER_CALLS.with(|hide| hide.set(false));

        assert_eq!(file_attributes(&root).unwrap(), root_attributes);
        let ini_now = std::fs::read(&ini).map(|bytes| (bytes, file_attributes(&ini).unwrap()));
        assert_eq!(ini_now.ok(), Some(ini_before));
        let reason = restored.unwrap_err();
        assert!(
            reason.contains("RtlSetThreadPlaceholderCompatibilityMode is missing"),
            "{reason}"
        );
        set_file_attributes(&root, root_attributes & !FILE_ATTRIBUTE_READONLY.0).unwrap();
    }

    /// Disables the root a test registered, after a failure too.
    struct Disable<'a>(&'a Path);

    impl Drop for Disable<'_> {
        fn drop(&mut self) {
            if let Err(e) = disable_and_unregister_packaged_root(self.0) {
                eprintln!("cleanup: {e}");
            }
        }
    }

    /// No saved setup names the folder of a test, so a registration leaves its
    /// files alone: they are marked here with what it marks them with. The icon
    /// named after this test program is not known as AeroFTP's, so it is
    /// replaced with one that is.
    fn finish_registration(root: &Path) {
        let id = path_dir_identity(root).unwrap().1;
        let mut files = collect_tree_entries(root, root, id, None, TreeWalkMode::Sync).unwrap();
        convert_unconverted_for_registration(root, &mut files).unwrap();
        pin_entries_non_recursive(&files).unwrap();
        let ini = root.join("desktop.ini");
        std::fs::remove_file(&ini).unwrap();
        let icon = root_icon_resource(r"C:\AeroFTP\AeroFTP.exe").unwrap();
        ensure_root_attributes(root, &icon).unwrap();
        assert!(ini.exists(), "setup: the icon of the folder");
    }

    /// The icons of the Store package start on a disk where no cloud program was
    /// ever set up, and Disable leaves the folder as it was. In CI the disk of
    /// the live tests is one, until this test registers its root there.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn first_activation_in_the_store_package() {
        let dir = live_cloud_files_dir();
        let root = dir.path();
        let file = root.join("mine.txt");
        std::fs::write(&file, b"mine").unwrap();
        let attributes = |path: &Path| {
            let _exposed = exposed();
            file_attributes(path).unwrap()
        };
        let before = [root, &file].map(attributes);
        assert_no_cloud_program_on_the_disk_of(root);

        let _cleanup = Disable(root);
        register_and_connect_root(root, None, "first activation").unwrap();
        let info = query_sync_root_by_path(root).unwrap().expect("a root");
        assert_eq!(exact_root(root, &info), Ok(true));
        assert_eq!(info.identity, PACKAGED_SYNC_ROOT_CONTEXT);
        assert_ne!(attributes(root) & PINNED, 0, "the root is pinned");
        finish_registration(root);
        assert_ne!(attributes(&file) & PINNED, 0, "setup: pinned");

        disable_and_unregister_packaged_root(root).unwrap();
        assert!(query_sync_root_by_path(root).unwrap().is_none());
        assert!(
            !root.join("desktop.ini").exists(),
            "the icon of the folder is gone"
        );
        // Windows sets the archive bit when it reverts a placeholder.
        let but_archive = |now: [u32; 2]| now.map(|bits| bits & !FILE_ATTRIBUTE_ARCHIVE.0);
        assert_eq!(
            but_archive([root, &file].map(attributes)),
            but_archive(before)
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
    }

    /// Another program's cloud folder inside ours is recognised as foreign, so
    /// no walk converts or restores what is in it.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_a_cloud_folder_of_another_root_is_foreign() {
        let dir = live_cloud_files_dir();
        let theirs = dir.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::write(theirs.join("file.txt"), b"theirs").unwrap();
        std::fs::write(dir.path().join("ours.txt"), b"ours").unwrap();
        let _registered = LiveSyncRoot::register(&theirs);
        {
            let _exposed = exposed();
            assert!(is_cloud_files_reparse_tag(reparse_tag(&theirs).unwrap()));
        }

        let ours = path_dir_identity(dir.path()).unwrap().1;
        for mode in [TreeWalkMode::Sync, TreeWalkMode::Restore] {
            let walked = collect_tree_entries(dir.path(), dir.path(), ours, None, mode).unwrap();
            let paths: Vec<_> = walked.into_iter().map(|entry| entry.path).collect();
            assert_eq!(paths, [dir.path().join("ours.txt")]);
        }

        // A disk whose cloud filter does not answer: their folder, and what is
        // in it, is never taken for one in no root.
        let unanswered = HRESULT::from_win32(ERROR_INVALID_FUNCTION.0);
        for (path, none) in [
            (dir.path().to_path_buf(), true),
            (dir.path().join("ours.txt"), true),
            (theirs.clone(), false),
            (theirs.join("file.txt"), false),
        ] {
            assert_eq!(says_no_sync_root(&path, unanswered), none, "{path:?}");
        }
    }

    fn is_marked_in_sync(path: &Path) -> bool {
        super::is_marked_in_sync(path).unwrap()
    }

    /// On a real sync root, a verified file and a verified folder end up in
    /// sync, first when they are converted and then as placeholders; a file
    /// changed after its proof does not, and a folder's mark says nothing of
    /// the files inside it.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_certification_marks_only_what_was_verified() {
        let dir = live_cloud_files_dir();
        let root = dir.path();
        std::fs::create_dir(root.join("folder")).unwrap();
        for name in ["file.txt", "edited.txt", "folder/inner.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let _registered = LiveSyncRoot::register(root);
        let root_id = path_dir_identity(root).unwrap().1;
        let rules = PackagedExclusionRuleSet {
            excluded_folders: Vec::new(),
            exclude_patterns: Vec::new(),
        };
        let filter = CombinedSyncTreeFilter {
            filters: vec![SyncTreeFilter::from_rule_set_with_aeroignore(&rules, None).unwrap()],
            fail_closed: false,
        };
        let verified = |name: &str| VerifiedLocalEntry {
            relative_path: name.to_string(),
            is_dir: name == "folder",
            proof: capture_local_proof(&root.join(name)).unwrap(),
        };
        let certify = |entry: &VerifiedLocalEntry| {
            certify_single_verified_entry(root, root_id, entry, &filter)
        };

        let stale = verified("edited.txt");
        std::fs::write(root.join("edited.txt"), "EDITED.txt").unwrap();
        for pass in ["converted now", "already a placeholder"] {
            for name in ["file.txt", "folder"] {
                let certified = certify(&verified(name));
                assert_eq!(certified, Ok(Some(root.join(name))), "{pass}");
                assert!(is_marked_in_sync(&root.join(name)), "{name}, {pass}");
            }
            assert!(certify(&stale).is_err(), "{pass}");
            assert!(!is_marked_in_sync(&root.join("edited.txt")), "{pass}");
            assert!(!is_marked_in_sync(&root.join("folder/inner.txt")), "{pass}");
        }
        assert_eq!(std::fs::read(root.join("file.txt")).unwrap(), b"file.txt");
        assert_eq!(
            std::fs::read(root.join("edited.txt")).unwrap(),
            b"EDITED.txt"
        );
    }

    /// On a real sync root, a folder that was in sync is no longer so once an
    /// item in it is left out, at any depth, and neither is the item; what is
    /// next to them stays in sync, and an item that is not on this disk holds
    /// nothing up.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_a_folder_around_an_item_left_out_is_no_longer_in_sync() {
        let dir = live_cloud_files_dir();
        let root = dir.path();
        std::fs::create_dir_all(root.join("album/deep")).unwrap();
        std::fs::create_dir(root.join("other")).unwrap();
        let files = ["album/deep/twice.txt", "album/deep/one.txt"];
        for name in files {
            std::fs::write(root.join(name), name).unwrap();
        }
        let _registered = LiveSyncRoot::register(root);
        let root_id = path_dir_identity(root).unwrap().1;
        let rules = PackagedExclusionRuleSet {
            excluded_folders: Vec::new(),
            exclude_patterns: Vec::new(),
        };
        let filter = CombinedSyncTreeFilter {
            filters: vec![SyncTreeFilter::from_rule_set_with_aeroignore(&rules, None).unwrap()],
            fail_closed: false,
        };
        let folders = ["album", "album/deep", "other"];
        for name in folders.into_iter().chain(files) {
            let entry = VerifiedLocalEntry {
                relative_path: name.to_string(),
                is_dir: folders.contains(&name),
                proof: capture_local_proof(&root.join(name)).unwrap(),
            };
            let certified = certify_single_verified_entry(root, root_id, &entry, &filter);
            assert_eq!(certified, Ok(Some(root.join(name))));
        }
        for name in folders.into_iter().chain(files) {
            assert!(is_marked_in_sync(&root.join(name)), "setup: {name}");
        }

        let left_out = [
            root.join("album/deep/twice.txt"),
            root.join("other-gone/only-on-the-server.txt"),
            root.join("Sync aborted?"),
            PathBuf::from(r"C:\elsewhere\twice.txt"),
        ];
        let left_out = with_the_folders_around(root, &left_out);
        // The second time there is no mark left to take off: nothing is written.
        for taken_off in [3, 0] {
            let marked = mark_left_out_pending(root, root_id, &left_out, &filter, || false);
            assert_eq!(marked, taken_off);
            for (name, in_sync) in [
                ("album", false),
                ("album/deep", false),
                ("album/deep/twice.txt", false),
                ("album/deep/one.txt", true),
                ("other", true),
            ] {
                assert_eq!(is_marked_in_sync(&root.join(name)), in_sync, "{name}");
            }
        }
    }

    /// On a connected root, a cycle that ended with a conflict or an error
    /// still marks the files it verified and takes the mark off what was left
    /// out, as one with work left does. A folder that holds a file in conflict
    /// or in error gets no mark, though it was verified, until the file is
    /// closed. When the rules cannot be read, only the root is told: it is not
    /// synced.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_a_conflict_or_an_error_does_not_hold_back_the_other_marks() {
        use crate::cloud_service::baseline_tests::{aerocloud_config, with_isolated_index};
        struct Cleanup<'a>(&'a Path);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                crate::sync_badge::set_left_out(None, self.0, std::iter::empty());
                if let Err(e) = disable_and_unregister_packaged_root(self.0) {
                    eprintln!("cleanup: {e}");
                }
            }
        }
        with_isolated_index(async {
            let dir = live_cloud_files_dir();
            let root = dir.path();
            for folder in ["album", "both", "refused"] {
                std::fs::create_dir(root.join(folder)).unwrap();
            }
            for name in [
                "verified.txt",
                "album/twice.txt",
                "both/c.txt",
                "refused/e.txt",
            ] {
                std::fs::write(root.join(name), name).unwrap();
            }
            let config = aerocloud_config(root, "/r", "live");
            crate::cloud_config::save_cloud_config(&config).unwrap();
            let ended_with = |errors: &[&str], conflicts: &[&str]| {
                let result = crate::cloud_service::SyncOperationResult {
                    uploaded: 0,
                    downloaded: 0,
                    deleted: 0,
                    skipped: 0,
                    skipped_details: Vec::new(),
                    conflicts: conflicts.len() as u32,
                    errors: errors.iter().map(|e| e.to_string()).collect(),
                    duration_secs: 0,
                    file_details: Vec::new(),
                };
                let conflicts = conflicts.iter().map(|c| c.to_string()).collect();
                let paths = HashSet::from(["refused/e.txt"]);
                crate::cloud_open_items::record(
                    &config,
                    &result,
                    &paths,
                    &[],
                    conflicts,
                    true,
                    true,
                );
            };
            ended_with(&["refused/e.txt: permission denied"], &["both/c.txt"]);
            let epoch = Some(crate::sync_badge::current_packaged_stop_epoch_barrier() + 1);
            let _cleanup = Cleanup(root);
            register_and_connect_root_for_epoch(root, None, "live marks", epoch, || true).unwrap();
            crate::sync_badge::set_left_out(None, root, ["album/twice.txt"].into_iter());

            let publish = |root_outcome, state| {
                let verified = ["verified.txt", "both", "refused"].map(|name| {
                    let path = root.join(name);
                    VerifiedLocalEntry {
                        relative_path: name.to_string(),
                        is_dir: path.is_dir(),
                        proof: capture_local_proof(&path).unwrap(),
                    }
                });
                let scope = PackagedSyncScopeSnapshot {
                    rule_sets: vec![PackagedExclusionRuleSet {
                        excluded_folders: Vec::new(),
                        exclude_patterns: Vec::new(),
                    }],
                    aeroignore_snapshots: Vec::new(),
                    verified_entries: verified.to_vec(),
                    root_outcome,
                };
                let publication =
                    crate::sync_badge::store_packaged_publication(root, state, epoch, Some(scope))
                        .expect("setup: published");
                update_packaged_directory_state_for_publication(root, &publication)
            };
            let marks = || {
                ["verified.txt", "album", "album/twice.txt"]
                    .map(|name| is_marked_in_sync(&root.join(name)))
            };
            // The mark of the root, which is what Explorer shows of it.
            let root_in_sync = || is_marked_in_sync(root);
            // The folder and the file in conflict, the folder and the file in error.
            let open = || {
                ["both", "both/c.txt", "refused", "refused/e.txt"]
                    .map(|name| is_marked_in_sync(&root.join(name)))
            };
            let before = |marks: [(&str, CF_IN_SYNC_STATE); 5]| {
                for (name, state) in marks {
                    set_in_sync_state(&root.join(name), state).unwrap();
                }
            };
            for (outcome, state) in [
                (RootBadgeOutcome::Pending, SyncBadgeState::New),
                (RootBadgeOutcome::Conflict, SyncBadgeState::Conflict),
                (RootBadgeOutcome::Error, SyncBadgeState::Error),
            ] {
                before([
                    ("verified.txt", CF_IN_SYNC_STATE_NOT_IN_SYNC),
                    ("album", CF_IN_SYNC_STATE_IN_SYNC),
                    ("album/twice.txt", CF_IN_SYNC_STATE_IN_SYNC),
                    ("both/c.txt", CF_IN_SYNC_STATE_IN_SYNC),
                    ("refused", CF_IN_SYNC_STATE_IN_SYNC),
                ]);
                assert_eq!(marks(), [false, true, true], "setup: {outcome:?}");
                set_in_sync_state(root, CF_IN_SYNC_STATE_IN_SYNC).unwrap();
                assert!(root_in_sync(), "setup: {outcome:?}: the root");
                let published = publish(outcome, state);
                assert_eq!(published, Ok(PackagedBadgeCommitOutcome::Applied));
                assert_eq!(marks(), [true, false, false], "{outcome:?}");
                assert_eq!(open(), [false; 4], "{outcome:?}");
                assert!(!root_in_sync(), "{outcome:?}: the root");
            }

            // Closed by a full cycle: the folders get the mark again.
            ended_with(&[], &[]);
            publish(RootBadgeOutcome::Error, SyncBadgeState::Error).unwrap();
            assert_eq!(open(), [true, false, true, false], "closed");

            // The rules cannot be read, also at the end of a cycle that synced all.
            let pairs = crate::cloud_pairs::get_pairs_path();
            std::fs::write(&pairs, b"{ cut").unwrap();
            for (outcome, state) in [
                (RootBadgeOutcome::Pending, SyncBadgeState::New),
                (RootBadgeOutcome::Conflict, SyncBadgeState::Conflict),
                (RootBadgeOutcome::Synced, SyncBadgeState::Synced),
            ] {
                set_in_sync_state(root, CF_IN_SYNC_STATE_IN_SYNC).unwrap();
                assert!(root_in_sync(), "setup: {outcome:?}: no rules");
                assert!(publish(outcome, state).is_err(), "{outcome:?}: no rules");
                assert!(!root_in_sync(), "{outcome:?}: no rules");
            }
            std::fs::remove_file(&pairs).unwrap();
        });
    }

    /// On a real sync root, what the rules leave out carries Windows' excluded
    /// mark, keeps its content, and gets the mark again after an editor put a
    /// new file in its place; the restore takes it away.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_excluded_items_are_marked_and_restored() {
        let dir = live_cloud_files_dir();
        let root = dir.path();
        std::fs::create_dir(root.join("cache")).unwrap();
        for name in ["kept.txt", ".aeroignore", "desktop.ini", "cache/inner.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("theirs.txt"), b"theirs").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([&root.join("link"), &outside.path().to_path_buf()])
            .output()
            .unwrap();
        assert!(made.status.success(), "setup: {made:?}");
        let outside_before = [
            outside.path().to_path_buf(),
            outside.path().join("theirs.txt"),
        ]
        .map(|path| (file_attributes(&path).unwrap(), path));
        let _registered = LiveSyncRoot::register(root);
        let filter_with = |folders: &[&str]| {
            let rules = PackagedExclusionRuleSet {
                excluded_folders: folders.iter().map(|name| name.to_string()).collect(),
                exclude_patterns: vec![".aeroignore".to_string()],
            };
            CombinedSyncTreeFilter {
                filters: vec![SyncTreeFilter::from_rule_set_with_aeroignore(&rules, None).unwrap()],
                fail_closed: false,
            }
        };
        let filter = filter_with(&["cache"]);
        let both = FILE_ATTRIBUTE_PINNED.0 | FILE_ATTRIBUTE_UNPINNED.0;
        let marked = |name: &str| file_attributes(&root.join(name)).unwrap() & both == both;
        let excluded = [".aeroignore", "desktop.ini", "cache", "link"];

        mark_excluded_items(root, &filter, || false);
        for name in excluded {
            assert!(marked(name), "{name}");
        }
        assert!(
            !marked("kept.txt"),
            "a synced file is left to its own state"
        );

        std::fs::write(root.join("new"), b"*.bak").unwrap();
        std::fs::rename(root.join("new"), root.join(".aeroignore")).unwrap();
        assert!(!marked(".aeroignore"), "setup: the new file has no mark");
        mark_excluded_items(root, &filter, || false);
        assert!(marked(".aeroignore"), "marked again at the next cycle");

        // The folder is no longer left out: it, and a file put in it while it
        // was, lose the mark, and the file is certified like any other.
        std::fs::write(root.join("cache/later.txt"), b"later").unwrap();
        mark_excluded_items(root, &filter_with(&[]), || false);
        for name in ["cache", "cache/inner.txt", "cache/later.txt"] {
            assert!(!marked(name), "{name}, synced again");
        }
        certify_now(root, "cache/later.txt").unwrap();
        assert!(!marked("cache/later.txt"));
        mark_excluded_items(root, &filter, || false);
        assert!(marked("cache"), "setup: left out again");

        for (before, path) in &outside_before {
            assert_eq!(file_attributes(path).unwrap(), *before, "{path:?}");
        }

        clear_pin_state_for_restore(root).unwrap();
        for name in excluded {
            assert!(!marked(name), "{name}, restored");
        }
        assert_eq!(std::fs::read(root.join(".aeroignore")).unwrap(), b"*.bak");
        assert_eq!(
            std::fs::read(root.join("cache/inner.txt")).unwrap(),
            b"cache/inner.txt"
        );
        // Removed here, not by the tempdir: a junction.
        std::fs::remove_dir(root.join("link")).unwrap();
    }

    /// What an uninstall leaves behind, the mark with no root registered, does
    /// not keep a file from being read, edited, copied or deleted.
    #[test]
    fn an_excluded_mark_left_behind_does_not_lock_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mine.txt");
        std::fs::write(&file, b"mine").unwrap();
        let both = FILE_ATTRIBUTE_PINNED.0 | FILE_ATTRIBUTE_UNPINNED.0;
        set_file_attributes(&file, both).unwrap();
        assert_eq!(file_attributes(&file).unwrap() & both, both, "setup");

        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        std::fs::write(&file, b"edited").unwrap();
        let copy = dir.path().join("copy.txt");
        std::fs::copy(&file, &copy).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"edited");
        std::fs::remove_file(&file).unwrap();

        set_file_attributes(&copy, both).unwrap();
        assert_in_no_sync_root(dir.path());
        clear_leftover_pins(dir.path());
        assert_eq!(
            file_attributes(&copy).unwrap() & both,
            0,
            "Disable clears it"
        );
    }

    /// The rules of a folder that leaves nothing out.
    fn nothing_left_out() -> CombinedSyncTreeFilter {
        let rules = PackagedExclusionRuleSet {
            excluded_folders: Vec::new(),
            exclude_patterns: Vec::new(),
        };
        CombinedSyncTreeFilter {
            filters: vec![SyncTreeFilter::from_rule_set_with_aeroignore(&rules, None).unwrap()],
            fail_closed: false,
        }
    }

    /// The certification of `name` under `root`, with the proof it has now.
    fn certify_now(root: &Path, name: &str) -> Result<Option<PathBuf>, String> {
        let entry = VerifiedLocalEntry {
            relative_path: name.to_string(),
            is_dir: false,
            proof: capture_local_proof(&root.join(name)).unwrap(),
        };
        let root_id = path_dir_identity(root).unwrap().1;
        certify_single_verified_entry(root, root_id, &entry, &nothing_left_out())
    }

    /// Read-only files made by a test, writable again at its end so that its
    /// folder can go.
    struct ReadOnlyFiles(Vec<PathBuf>);

    impl ReadOnlyFiles {
        const TIME: filetime::FileTime = filetime::FileTime::from_unix_time(1_700_000_000, 0);

        fn create(root: &Path, names: &[&str]) -> Self {
            let files = Self(names.iter().map(|name| root.join(name)).collect());
            for file in &files.0 {
                std::fs::write(file, b"mine").unwrap();
                filetime::set_file_mtime(file, Self::TIME).unwrap();
                // The archive bit of a new file stays: Windows sets it anyway
                // when it reverts a placeholder, a writable one too.
                let read_only = file_attributes(file).unwrap() | FILE_ATTRIBUTE_READONLY.0;
                set_file_attributes(file, read_only).unwrap();
            }
            files
        }

        /// Content and time are as created, and the file is still read-only.
        fn assert_kept(&self, when: &str) {
            for file in &self.0 {
                let attributes = file_attributes(file).unwrap();
                let read_only = attributes & FILE_ATTRIBUTE_READONLY.0 != 0;
                assert!(read_only, "{when}: {file:?}");
                assert_eq!(std::fs::read(file).unwrap(), b"mine", "{when}: {file:?}");
                let meta = std::fs::metadata(file).unwrap();
                let time = filetime::FileTime::from_last_modification_time(&meta);
                assert_eq!(time, Self::TIME, "{when}: {file:?}");
            }
        }
    }

    impl Drop for ReadOnlyFiles {
        fn drop(&mut self) {
            for file in &self.0 {
                let writable = file_attributes(file)
                    .and_then(|now| set_file_attributes(file, now & !FILE_ATTRIBUTE_READONLY.0));
                if let Err(e) = writable {
                    eprintln!("cleanup: {e}");
                }
            }
        }
    }

    /// Windows gives no write access to a read-only file: each cloud change
    /// opens it all the same and leaves it as it was. Without a sync root the
    /// calls themselves have nothing to change.
    #[test]
    fn a_read_only_file_is_opened_for_every_cloud_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files = ReadOnlyFiles::create(root, &["file.txt"]);
        let file = &files.0[0];
        let outcomes = [
            convert_to_placeholder(root, file, false, false).map(|_| ()),
            set_pin_state(file, CF_PIN_STATE_PINNED, CF_SET_PIN_FLAG_NONE),
            clear_pin_state_for_restore(file),
            revert_placeholder(file).map(|_| ()),
            certify_now(root, "file.txt").map(|_| ()),
        ];
        println!("{outcomes:#?}");
        for (call, outcome) in outcomes.iter().enumerate() {
            let refused = matches!(outcome, Err(e) if e.contains("CreateFileW"));
            assert!(!refused, "call {call}: {outcome:?}");
        }
        files.assert_kept("after every call");
    }

    /// A writer that opened the file before it became read-only still keeps it
    /// from being certified.
    #[test]
    fn a_read_only_file_with_a_writer_is_not_certified() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, b"mine").unwrap();
        let writer = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        set_file_attributes(&file, FILE_ATTRIBUTE_READONLY.0).unwrap();
        let _files = ReadOnlyFiles(vec![file.clone()]);

        let refused = certify_now(dir.path(), "file.txt").unwrap_err();
        assert!(refused.contains("0x80070020"), "{refused}");
        drop(writer);
    }

    /// On a real sync root, read-only files are registered, certified, pinned
    /// and restored, one of them made read-only only once it is a placeholder.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_read_only_files_are_registered_and_restored() {
        let dir = live_cloud_files_dir();
        let root = dir.path();
        // Registered first, so that it goes last: the files are writable by then.
        let _registered = LiveSyncRoot::register(root);
        std::fs::write(root.join("later.txt"), b"mine").unwrap();
        filetime::set_file_mtime(root.join("later.txt"), ReadOnlyFiles::TIME).unwrap();
        let mut files = ReadOnlyFiles::create(root, &["file.txt"]);
        let before = file_attributes(&files.0[0]).unwrap();
        let root_id = path_dir_identity(root).unwrap().1;
        let walk = || {
            let _exposed = exposed();
            collect_tree_entries(root, root, root_id, None, TreeWalkMode::Restore).unwrap()
        };

        assert_eq!(
            convert_unconverted_for_registration(root, &mut walk()),
            Ok(2)
        );
        let later = root.join("later.txt");
        let now = {
            let _exposed = exposed();
            file_attributes(&later).unwrap()
        };
        set_file_attributes(&later, now | FILE_ATTRIBUTE_READONLY.0).unwrap();
        files.0.push(later);
        files.assert_kept("registered");
        assert!(walk().iter().all(|entry| entry.is_placeholder));

        assert_eq!(pin_entries_non_recursive(&walk()), Ok(()));
        for file in &files.0 {
            let name = file.file_name().unwrap().to_str().unwrap();
            assert_eq!(certify_now(root, name), Ok(Some(file.clone())));
            assert!(is_marked_in_sync(file), "{name}");
        }
        files.assert_kept("pinned and certified");

        assert_eq!(clear_pin_state_for_restore(root), Ok(()));
        for file in &files.0 {
            assert!(matches!(
                revert_placeholder(file),
                Ok(RevertDisposition::Reverted)
            ));
        }
        files.assert_kept("restored");
        assert!(walk().iter().all(|entry| !entry.is_placeholder));
        for file in &files.0 {
            assert_eq!(file_attributes(file).unwrap(), before, "{file:?}");
        }
    }

    const PINNED: u32 = FILE_ATTRIBUTE_PINNED.0;

    /// Windows answers whether `folder` is in a sync root, and it is in none.
    fn assert_in_no_sync_root(folder: &Path) {
        let answer = query_sync_root_by_path(folder).map(|info| info.is_some());
        assert_eq!(answer, Ok(false), "setup: in no sync root");
    }

    /// With no root registered, Disable clears the Pinned bit alone, on the
    /// folder and everything in it, and does not follow a junction out of it.
    #[test]
    fn leftover_pins_are_cleared_without_a_registered_root() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("synced");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let junction = folder.join("junction");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([&junction, &outside])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");

        let only_pinned = folder.join("only-pinned.txt");
        let read_only = folder.join("read-only.txt");
        let nested = folder.join("sub").join("nested.txt");
        let elsewhere = outside.join("elsewhere.txt");
        let time = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        for file in [&only_pinned, &read_only, &nested, &elsewhere] {
            std::fs::write(file, b"mine").unwrap();
            filetime::set_file_mtime(file, time).unwrap();
        }
        set_file_attributes(&only_pinned, PINNED).unwrap();
        set_file_attributes(&read_only, PINNED | FILE_ATTRIBUTE_READONLY.0).unwrap();
        for path in [&folder, &folder.join("sub"), &nested, &elsewhere] {
            set_file_attributes(path, file_attributes(path).unwrap() | PINNED).unwrap();
        }

        assert_in_no_sync_root(&folder);
        clear_leftover_pins(&folder);

        for path in [&folder, &folder.join("sub"), &only_pinned, &nested] {
            assert_eq!(file_attributes(path).unwrap() & PINNED, 0, "{path:?}");
        }
        assert_eq!(
            file_attributes(&read_only).unwrap(),
            FILE_ATTRIBUTE_READONLY.0
        );
        assert_ne!(file_attributes(&elsewhere).unwrap() & PINNED, 0);
        for file in [&only_pinned, &read_only, &nested, &elsewhere] {
            assert_eq!(std::fs::read(file).unwrap(), b"mine");
            let meta = std::fs::metadata(file).unwrap();
            assert_eq!(filetime::FileTime::from_last_modification_time(&meta), time);
        }
        // Removed here, not by the tempdir: a read-only file, and a junction.
        set_file_attributes(&read_only, 0x80).unwrap();
        std::fs::remove_dir(&junction).unwrap();
    }

    /// Another program's root keeps its pins: asked on a folder inside it, and
    /// on a plain folder that holds it. Disable leaves the icon file a setup of
    /// ours left there, and the read-only mark that shows it.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_leftover_pins_of_another_root_are_not_touched() {
        let dir = live_cloud_files_dir();
        let plain = dir.path().join("plain.txt");
        let theirs = dir.path().join("theirs");
        let untagged = theirs.join("untagged");
        let kept = untagged.join("kept.txt");
        std::fs::create_dir_all(&untagged).unwrap();
        for file in [&plain, &kept] {
            std::fs::write(file, b"mine").unwrap();
        }
        // The icon named after this test program is not known as AeroFTP's.
        let icon = root_icon_resource(r"C:\AeroFTP\AeroFTP.exe").unwrap();
        let ini = theirs.join("desktop.ini");
        std::fs::write(&ini, build_desktop_ini(&icon).unwrap()).unwrap();
        let _registered = LiveSyncRoot::register(&theirs);
        let attributes = |path: &Path| {
            let _exposed = exposed();
            file_attributes(path).unwrap()
        };
        for path in [&plain, &untagged, &kept] {
            set_file_attributes(path, attributes(path) | PINNED).unwrap();
        }
        let theirs_now = || [&theirs, &untagged, &kept].map(|path| attributes(path));
        let before = theirs_now();
        println!("theirs, untagged, kept: {before:#010x?}");
        assert_ne!(before[0] & FILE_ATTRIBUTE_REPARSE_POINT.0, 0);
        assert!(before[1] & before[2] & PINNED != 0);

        clear_leftover_pins(&untagged);
        assert_eq!(theirs_now(), before, "asked inside their root");
        clear_leftover_pins(dir.path());
        assert_eq!(theirs_now(), before, "asked on a folder that holds it");
        assert_eq!(attributes(&plain) & PINNED, 0);

        let marked = attributes(&theirs) | FILE_ATTRIBUTE_READONLY.0;
        set_file_attributes(&theirs, marked).unwrap();
        assert!(
            is_our_desktop_ini_bytes(&std::fs::read(&ini).unwrap()),
            "setup: the icon file is ours"
        );
        assert_eq!(disable_and_unregister_packaged_root(&theirs), Ok(()));
        assert!(ini.exists(), "the icon file stays in their folder");
        assert_eq!(attributes(&theirs), marked, "their folder is not changed");
        set_file_attributes(&theirs, marked & !FILE_ATTRIBUTE_READONLY.0).unwrap();
    }

    /// When cloud items cannot be told from plain ones, no pin is cleared.
    #[test]
    fn leftover_pins_stay_when_placeholders_cannot_be_exposed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pinned.txt");
        std::fs::write(&file, b"mine").unwrap();
        set_file_attributes(&file, PINNED).unwrap();
        HIDE_PLACEHOLDER_CALLS.with(|hide| hide.set(true));
        clear_leftover_pins(dir.path());
        HIDE_PLACEHOLDER_CALLS.with(|hide| hide.set(false));
        assert_eq!(file_attributes(&file).unwrap(), PINNED);
    }

    /// R3-2 Windows regression: sync tree walks skip `.aeroftp_bak_*.aerotmp`,
    /// whereas restore walks (Disable / root move) include preserved backups so
    /// any placeholder tags on recovery copies are reverted before unregister.
    #[test]
    fn restore_tree_walk_includes_preserved_backup_while_sync_walk_skips_it() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join(".aeroftp_bak_recovery.aerotmp");
        let regular = dir.path().join("doc.txt");
        std::fs::write(&backup, b"recovered-copy").unwrap();
        std::fs::write(&regular, b"doc").unwrap();
        let root_id = path_dir_identity(dir.path()).unwrap();

        let sync_entries =
            collect_tree_entries(dir.path(), dir.path(), root_id.1, None, TreeWalkMode::Sync)
                .unwrap();
        assert!(
            !sync_entries.iter().any(|e| e.path == backup),
            "sync walk must skip preserved backup artifacts"
        );
        assert!(sync_entries.iter().any(|e| e.path == regular));

        let restore_entries = collect_tree_entries(
            dir.path(),
            dir.path(),
            root_id.1,
            None,
            TreeWalkMode::Restore,
        )
        .unwrap();
        assert!(
            restore_entries.iter().any(|e| e.path == backup),
            "restore walk must include preserved backup artifacts so placeholder tags revert"
        );
    }

    /// The app stopped while it was replacing a synced file: the user's version
    /// is left under its internal name, still a cloud item, and the next cycle
    /// marks it as left out. Disable gives it back as a plain file, unchanged.
    /// This checks what the user gets, not our restore: on Windows Server 2022
    /// it passes without it too, for a copy that nobody has open.
    #[test]
    #[ignore = "registers a Cloud Files root: test account or CI only"]
    fn live_a_recovery_copy_is_a_plain_file_after_disable() {
        let dir = live_cloud_files_dir();
        let root = dir.path();
        std::fs::create_dir(root.join("docs")).unwrap();
        let file = root.join("docs").join("mine.txt");
        std::fs::write(&file, b"mine").unwrap();
        let time = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(&file, time).unwrap();
        // Windows sets the archive bit when it reverts a placeholder.
        let state = |path: &Path| {
            let _exposed = exposed();
            let attributes = file_attributes(path).unwrap() & !FILE_ATTRIBUTE_ARCHIVE.0;
            (attributes, reparse_tag(path).unwrap())
        };
        let before = state(&file);

        let _cleanup = Disable(root);
        register_and_connect_root(root, None, "recovery copy").unwrap();
        finish_registration(root);
        certify_now(root, "docs/mine.txt").unwrap();
        assert!(is_marked_in_sync(&file), "setup: a synced file");

        let staging = root.join("docs").join(".aeroftp_dl_never.aerotmp");
        let copy = unique_sibling_backup_path(&file);
        let mut replace = WindowsTransactionalReplace {
            staging_path: &staging,
            dest_path: &file,
            backup_path: copy.clone(),
            remote_mtime: None,
            staging_handle: None,
        };
        let proof = capture_local_proof(&file).unwrap();
        let moved = replace.verify_and_backup_destination(&proof).unwrap();
        replace.preserve_backup(moved);
        assert!(!file.exists(), "setup: stopped before the new version");
        mark_excluded_items(root, &nothing_left_out(), || false);
        let (attributes, tag) = state(&copy);
        assert!(
            is_cloud_files_reparse_tag(tag),
            "setup: the copy is a cloud item, tag {tag:#010x}"
        );
        let left_out = PINNED | FILE_ATTRIBUTE_UNPINNED.0;
        assert_eq!(attributes & left_out, left_out, "setup: marked as left out");

        disable_and_unregister_packaged_root(root).unwrap();
        assert!(query_sync_root_by_path(root).unwrap().is_none());
        assert_eq!(state(&copy), before, "the copy is a plain file again");
        assert_eq!(std::fs::read(&copy).unwrap(), b"mine");
        let meta = std::fs::metadata(&copy).unwrap();
        assert_eq!(filetime::FileTime::from_last_modification_time(&meta), time);
    }

    /// N4 Windows regression: promotion failure followed by clean rollback via
    /// `FileRenameInfo` updates NTFS USN on both renames, yet `verify_restored_backup`
    /// validates the protected backup handle and returns `RolledBackVerified`.
    #[test]
    fn windows_transactional_replace_clean_rollback_returns_rolled_back_verified() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("rollback.bin");
        let staging = dir.path().join(".aeroftp_dl_rb.aerotmp");
        std::fs::write(&dest, b"ORIGINAL-DATA").unwrap();
        std::fs::write(&staging, b"NEW-REMOTE-DATA").unwrap();

        let Some(expected) = capture_local_proof(&dest) else {
            return;
        };

        struct FailPromoteWrapper<'a> {
            inner: WindowsTransactionalReplace<'a>,
        }

        impl TransactionalReplaceOps for FailPromoteWrapper<'_> {
            type BackupToken = WindowsBackupToken;

            fn prepare_staging(&mut self) -> Result<VerifiedLocalProof, String> {
                self.inner.prepare_staging()
            }
            fn verify_and_backup_destination(
                &mut self,
                expected: &VerifiedLocalProof,
            ) -> Result<Self::BackupToken, String> {
                self.inner.verify_and_backup_destination(expected)
            }
            fn promote_staging_to_destination(&mut self) -> Result<(), String> {
                Err("injected Windows promotion failure".to_string())
            }
            fn rollback_backup_to_destination(
                &mut self,
                backup: &mut Self::BackupToken,
            ) -> Result<(), String> {
                self.inner.rollback_backup_to_destination(backup)
            }
            fn verify_installed_destination(
                &mut self,
                staged_proof: &VerifiedLocalProof,
            ) -> Result<VerifiedLocalProof, String> {
                self.inner.verify_installed_destination(staged_proof)
            }
            fn destination_still_matches(&mut self, expected: &VerifiedLocalProof) -> bool {
                self.inner.destination_still_matches(expected)
            }
            fn verify_restored_backup(
                &mut self,
                backup: &Self::BackupToken,
                expected: &VerifiedLocalProof,
            ) -> bool {
                self.inner.verify_restored_backup(backup, expected)
            }
            fn backup_location(&self, backup: &Self::BackupToken) -> String {
                self.inner.backup_location(backup)
            }
            fn discard_backup(&mut self, backup: Self::BackupToken) {
                self.inner.discard_backup(backup);
            }
            fn preserve_backup(&mut self, backup: Self::BackupToken) {
                self.inner.preserve_backup(backup);
            }
            fn cleanup_staging(&mut self) {
                self.inner.cleanup_staging();
            }
        }

        let mut ops = FailPromoteWrapper {
            inner: WindowsTransactionalReplace {
                staging_path: &staging,
                dest_path: &dest,
                backup_path: unique_sibling_backup_path(&dest),
                remote_mtime: None,
                staging_handle: None,
            },
        };
        let err = run_transactional_replace(&mut ops, &expected).unwrap_err();
        assert!(
            matches!(err, TransactionalReplaceError::RolledBackVerified { .. }),
            "clean rollback must return RolledBackVerified: {err:?}"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"ORIGINAL-DATA");
        assert!(!staging.exists());
    }
}
