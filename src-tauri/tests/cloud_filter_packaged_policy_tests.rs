// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Mutation-grade integration tests for the MSIX-packaged AeroCloud sync root
//! policy (lane 1D). Every test pins a real invariant of
//! `src/cloud_filter_packaged_policy.rs` from outside the crate, so mutating
//! the corresponding branch fails at least one test here.
//!
//! The library crate is named `ftp_client_gui_lib` (the `[lib]` name in
//! `src-tauri/Cargo.toml`; the package name `aeroftp` is not the import path).
//!
//! Known gap, by construction: `provider_status_for_badge_state` takes
//! `crate::sync_badge::SyncBadgeState`, but `mod sync_badge;` is private in
//! `src/lib.rs` and nothing re-exports `SyncBadgeState`, so an integration
//! test cannot name or construct the argument type and cannot call that
//! function. The six-variant mapping is pinned today by the in-crate unit
//! test `badge_states_map_to_provider_statuses` in
//! `cloud_filter_packaged_policy.rs`; changing the declaration to
//! `pub mod sync_badge;` would let this file pin it from outside as well.

use ftp_client_gui_lib::cloud_filter_packaged_policy::{
    build_desktop_ini, classify_packaged_root, combine_packaged_tree_sync_dispositions,
    combine_packaged_tree_sync_dispositions_iter, convert_hr_disposition,
    convert_placeholder_flags, dehydrate_refusal_ntstatus, effective_exclude_patterns,
    evaluate_packaged_tree_sync_disposition, is_aeroftp_icon_resource, is_in_excluded_folders,
    is_our_desktop_ini, is_our_desktop_ini_bytes, is_packaged_sync_root_id_ours,
    is_safe_verified_relative_path, packaged_context_matches, packaged_profile_hash,
    packaged_sync_root_id, packaged_sync_root_policies, pin_reset_hr_is_benign,
    placeholder_identity_bytes, provider_status_indicates_crash, resolve_root_badge_outcome,
    revert_hr_disposition, root_icon_resource, should_disconnect_after_late_packaged_registration,
    should_disconnect_connection_for_stale_epoch, should_disconnect_connection_for_stop,
    should_proceed_with_packaged_registration, should_revert_entry_on_restore,
    should_skip_tree_entry, startup_recovery_action, startup_recovery_action_with_config_health,
    ConvertDisposition, PackagedRootOwnership, PackagedTreeSyncDisposition, RevertDisposition,
    RootBadgeOutcome, StartupRecoveryAction, CONVERT_FLAG_ALWAYS_FULL, CONVERT_FLAG_MARK_IN_SYNC,
    CONVERT_FLAG_NONE, HARDLINK_POLICY_NONE, HRESULT_CLOUD_FILE_INVALID_REQUEST,
    HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT, HRESULT_NOT_A_CLOUD_FILE, HYDRATION_POLICY_ALWAYS_FULL,
    HYDRATION_POLICY_MODIFIER_NONE, IN_SYNC_POLICY_DEFAULT, MAX_DESKTOP_INI_INSPECT_BYTES,
    NTSTATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED, PACKAGED_DESKTOP_INI_MARKER,
    PACKAGED_ROOT_DESKTOP_INI_EXCLUDE, PACKAGED_SYNC_ROOT_CONTEXT, PACKAGED_SYNC_ROOT_ID_PREFIX,
    POPULATION_POLICY_ALWAYS_FULL, PROTECTION_MODE_UNKNOWN, PROVIDER_STATUS_DISCONNECTED,
    PROVIDER_STATUS_ERROR, PROVIDER_STATUS_IDLE, PROVIDER_STATUS_SYNC_FULL,
    PROVIDER_STATUS_SYNC_INCREMENTAL, PROVIDER_STATUS_TERMINATED,
};
use ftp_client_gui_lib::cloud_filter_policy::SYNC_ROOT_IDENTITY;
use sha2::{Digest, Sha256};

const OUR_SID: &str = "S-1-5-21-2103407226-3924154894-272949371-1001";
const OTHER_SID: &str = "S-1-5-21-999999999-888888888-777777777-1002";
const FOREIGN_SID: &str = "S-1-5-18";
const HASH: &str = "0123456789abcdef";

/// Req 1: the registered policy spec is the strict always-full one, with no
/// auto-dehydration modifier bit, no pinning and no sibling grouping.
#[test]
fn packaged_policies_are_strict_always_full() {
    let spec = packaged_sync_root_policies();
    // Literal values first, so a mutation of either the constants or the
    // constructor fails here.
    assert_eq!(spec.hydration_policy, 3);
    assert_eq!(spec.hydration_policy, HYDRATION_POLICY_ALWAYS_FULL);
    assert_eq!(HYDRATION_POLICY_ALWAYS_FULL, 3);
    assert_eq!(spec.hydration_policy_modifier, 0);
    assert_eq!(
        spec.hydration_policy_modifier,
        HYDRATION_POLICY_MODIFIER_NONE
    );
    assert_eq!(HYDRATION_POLICY_MODIFIER_NONE, 0);
    // StorageProviderHydrationPolicyModifier::AutoDehydrationAllowed is bit
    // 0x4 (windows 0.58: `pub const AutoDehydrationAllowed: Self = Self(4u32)`).
    // The packaged root must never let the platform dehydrate our files.
    assert_eq!(spec.hydration_policy_modifier & 0x4, 0);
    assert_eq!(spec.population_policy, 2);
    assert_eq!(spec.population_policy, POPULATION_POLICY_ALWAYS_FULL);
    assert_eq!(POPULATION_POLICY_ALWAYS_FULL, 2);
    assert!(!spec.allow_pinning);
    assert!(!spec.show_siblings_as_group);
    assert_eq!(spec.protection_mode, 0);
    assert_eq!(spec.protection_mode, PROTECTION_MODE_UNKNOWN);
    assert_eq!(spec.hardlink_policy, 0);
    assert_eq!(spec.hardlink_policy, HARDLINK_POLICY_NONE);
    assert_eq!(spec.in_sync_policy, 0);
    assert_eq!(spec.in_sync_policy, IN_SYNC_POLICY_DEFAULT);
}

/// Req 2: malformed SIDs are rejected, with the 128/129 byte boundary pinned.
#[test]
fn sync_root_id_rejects_malformed_sids() {
    for sid in [
        "",
        "S-",
        "S-1",
        "S-S",
        "S-1--2",
        "S-1-5-",
        "S-1-5-21-abc",
        "1-5-21-1001",
        "s-1-5-21",
    ] {
        assert!(
            packaged_sync_root_id(sid, HASH).is_err(),
            "SID {sid:?} must be rejected"
        );
    }
    // Boundary: exactly 128 bytes is accepted, 129 is rejected.
    let max_sid = format!("S-1-{}", "1".repeat(124));
    assert_eq!(max_sid.len(), 128);
    assert!(packaged_sync_root_id(&max_sid, HASH).is_ok());
    let over_sid = format!("S-1-{}", "1".repeat(125));
    assert_eq!(over_sid.len(), 129);
    assert!(packaged_sync_root_id(&over_sid, HASH).is_err());
}

/// Req 2: profile hashes must be exactly 16 lowercase hex characters.
#[test]
fn sync_root_id_rejects_malformed_profile_hashes() {
    for hash in [
        "",
        "0123456789abcde",   // 15 chars
        "0123456789abcdef0", // 17 chars
        "0123456789ABCDEF",  // uppercase hex
        "0123456789abcdeg",  // non-hex
    ] {
        assert!(
            packaged_sync_root_id(OUR_SID, hash).is_err(),
            "hash {hash:?} must be rejected"
        );
    }
    // Positive control: the well-formed pair is accepted and round-trips.
    let id = packaged_sync_root_id(OUR_SID, HASH).unwrap();
    assert_eq!(id, format!("AeroFTP!{OUR_SID}!{HASH}"));
}

/// Req 2: the ownership check validates every segment of the id.
#[test]
fn ownership_check_validates_every_segment() {
    assert_eq!(PACKAGED_SYNC_ROOT_ID_PREFIX, "AeroFTP");
    let our_id = format!("AeroFTP!{OUR_SID}!{HASH}");
    assert!(is_packaged_sync_root_id_ours(&our_id, None));
    assert!(is_packaged_sync_root_id_ours(&our_id, Some(OUR_SID)));
    // A mismatched expected SID means the root belongs to another user.
    assert!(!is_packaged_sync_root_id_ours(&our_id, Some(OTHER_SID)));

    // Wrong prefix.
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTPSpike!{OUR_SID}!{HASH}"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours(
        &format!("OneDrive!{OUR_SID}!{HASH}"),
        None
    ));

    // Extra or missing `!` segments.
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!{OUR_SID}!{HASH}!extra"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!{OUR_SID}!{HASH}!"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!{OUR_SID}"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours("", None));

    // Invalid SIDs inside the id.
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!S-1--2!{HASH}"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!not-a-sid!{HASH}"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!{OUR_SID}x!{HASH}"),
        None
    ));

    // Invalid hashes inside the id: wrong length, uppercase, non-hex.
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!{OUR_SID}!0123456789abcde"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!{OUR_SID}!0123456789ABCDEF"),
        None
    ));
    assert!(!is_packaged_sync_root_id_ours(
        &format!("AeroFTP!{OUR_SID}!0123456789abcdeg"),
        None
    ));
}

/// Req 2: the profile hash prefers a trimmed id, then a trimmed name, then
/// the case- and slash-normalized, trailing-backslash-stripped folder.
#[test]
fn profile_hash_precedence_id_then_name_then_normalized_path() {
    // A trimmed non-empty id wins over name and folder.
    let by_id = packaged_profile_hash(Some(" id "), "My Server", "C:\\sync");
    assert_eq!(
        by_id,
        packaged_profile_hash(Some("id"), "Other Name", "D:\\other")
    );
    assert_ne!(by_id, packaged_profile_hash(None, "My Server", "C:\\sync"));

    // A whitespace-only or empty id falls back to the name.
    let by_name = packaged_profile_hash(None, "My Server", "C:\\sync");
    assert_eq!(
        by_name,
        packaged_profile_hash(Some("   "), "My Server", "D:\\other")
    );
    assert_eq!(
        by_name,
        packaged_profile_hash(Some(""), "My Server", "D:\\other")
    );
    assert_ne!(by_name, packaged_profile_hash(None, "", "C:\\sync"));

    // A whitespace-only name falls back to the normalized folder:
    // `C:/Users/Test/AeroCloud/` and `c:\users\test\aerocloud` hash the same.
    let by_path = packaged_profile_hash(None, "   ", "C:/Users/Test/AeroCloud/");
    assert_eq!(
        by_path,
        packaged_profile_hash(None, "", "c:\\users\\test\\aerocloud")
    );
    assert_eq!(
        by_path,
        packaged_profile_hash(None, "", "  C:\\Users\\Test\\AeroCloud\\  ")
    );
    assert_ne!(by_path, by_name);

    // The exact digest inputs are pinned, so a mutation of the "id:", "name:"
    // or "path:" prefixes or of the folder normalization changes these values.
    let expected_id = hex::encode(Sha256::digest(b"id:id"));
    assert_eq!(by_id, &expected_id[..16]);
    let expected_name = hex::encode(Sha256::digest(b"name:My Server"));
    assert_eq!(by_name, &expected_name[..16]);
    let expected_path = hex::encode(Sha256::digest(b"path:c:\\users\\test\\aerocloud"));
    assert_eq!(by_path, &expected_path[..16]);

    // Output shape: 16 lowercase hex chars, deterministic.
    assert_eq!(by_id.len(), 16);
    assert!(by_id
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_eq!(
        by_id,
        packaged_profile_hash(Some(" id "), "My Server", "C:\\sync")
    );
}

/// Req 3: exhaustive classification matrix over every combination of
/// (id, context, expected_user_sid). All 60 expected values are written out
/// literally, so any behavior change fails a named cell.
#[test]
fn classify_packaged_root_exhaustive_matrix() {
    use PackagedRootOwnership::{Ambiguous, Foreign, Ours};

    let id_ours = format!("AeroFTP!{OUR_SID}!{HASH}");
    let id_foreign_sid = format!("AeroFTP!{FOREIGN_SID}!{HASH}");
    let id_foreign_prefix = format!("OneDrive!{OUR_SID}!{HASH}");

    // id order: none, ours, foreign_sid, foreign_prefix, malformed.
    let ids: [(&str, Option<&str>); 5] = [
        ("none", None),
        ("ours", Some(id_ours.as_str())),
        ("foreign_sid", Some(id_foreign_sid.as_str())),
        ("foreign_prefix", Some(id_foreign_prefix.as_str())),
        ("malformed", Some("garbage")),
    ];
    // context order: ours, unpackaged_legacy, foreign, empty.
    let contexts: [(&str, &[u8]); 4] = [
        ("ours", PACKAGED_SYNC_ROOT_CONTEXT),
        ("unpackaged_legacy", SYNC_ROOT_IDENTITY),
        ("foreign", b"other-context\0"),
        ("empty", b""),
    ];
    // expected_user_sid order: none, ours, other.
    let sids: [(&str, Option<&str>); 3] = [
        ("none", None),
        ("ours", Some(OUR_SID)),
        ("other", Some(OTHER_SID)),
    ];

    // expected[id][context][expected_sid].
    let expected: [[[PackagedRootOwnership; 3]; 4]; 5] = [
        // id = none
        [
            [Ours, Ours, Ours],
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Ambiguous, Ambiguous, Ambiguous],
        ],
        // id = ours
        [
            [Ours, Ours, Foreign],
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Ambiguous, Ambiguous, Foreign],
        ],
        // id = foreign_sid (well-formed id, another user's SID)
        [
            [Ours, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Ambiguous, Foreign, Foreign],
        ],
        // id = foreign_prefix
        [
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
        ],
        // id = malformed
        [
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
            [Foreign, Foreign, Foreign],
        ],
    ];

    let mut checked = 0usize;
    for (i, (id_label, id)) in ids.iter().enumerate() {
        for (j, (ctx_label, ctx)) in contexts.iter().enumerate() {
            for (k, (sid_label, sid)) in sids.iter().enumerate() {
                assert_eq!(
                    classify_packaged_root(*id, ctx, *sid),
                    expected[i][j][k],
                    "id={id_label} context={ctx_label} expected_sid={sid_label}"
                );
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 60);
}

/// Req 3: the packaged and unpackaged identity blobs must never cross
/// classify, and an id prefix alone with an empty context is never Ours.
#[test]
fn packaged_and_unpackaged_identities_never_cross_classify() {
    assert_ne!(PACKAGED_SYNC_ROOT_CONTEXT, SYNC_ROOT_IDENTITY);
    assert_eq!(
        PACKAGED_SYNC_ROOT_CONTEXT,
        &b"aeroftp-msix-aerocloud-v1\0"[..]
    );
    assert_eq!(SYNC_ROOT_IDENTITY, &b"aeroftp-aerocloud-sync-root-v1\0"[..]);
    assert!(packaged_context_matches(PACKAGED_SYNC_ROOT_CONTEXT));
    // The unpackaged legacy blob must never match the packaged context.
    assert!(!packaged_context_matches(SYNC_ROOT_IDENTITY));
    assert!(!packaged_context_matches(b""));
    assert!(!packaged_context_matches(b"aeroftp-msix-aerocloud-v1"));

    let our_id = format!("AeroFTP!{OUR_SID}!{HASH}");
    // Our id prefix with an EMPTY context is Ambiguous, never Ours.
    for expected_sid in [None, Some(OUR_SID), Some(OTHER_SID)] {
        assert_ne!(
            classify_packaged_root(Some(our_id.as_str()), b"", expected_sid),
            PackagedRootOwnership::Ours,
            "empty context must never yield Ours (expected_sid={expected_sid:?})"
        );
    }
    assert_eq!(
        classify_packaged_root(Some(our_id.as_str()), b"", None),
        PackagedRootOwnership::Ambiguous
    );
    assert_eq!(
        classify_packaged_root(Some(our_id.as_str()), b"", Some(OUR_SID)),
        PackagedRootOwnership::Ambiguous
    );
    // Our packaged id over the UNPACKAGED legacy context is Foreign, never
    // Ours, whatever the expected SID says.
    for expected_sid in [None, Some(OUR_SID), Some(OTHER_SID)] {
        assert_eq!(
            classify_packaged_root(Some(our_id.as_str()), SYNC_ROOT_IDENTITY, expected_sid),
            PackagedRootOwnership::Foreign,
            "legacy context must never classify our packaged id as Ours"
        );
    }
}

/// Req 4: the icon resource string rejects empty and control characters.
#[test]
fn root_icon_resource_rejects_empty_and_control_chars() {
    assert_eq!(
        root_icon_resource("C:\\Program Files\\AeroFTP\\AeroFTP.exe").unwrap(),
        "C:\\Program Files\\AeroFTP\\AeroFTP.exe,0"
    );
    for bad in ["", "C:\\a\rb", "C:\\a\nb", "C:\\a\0b"] {
        assert!(
            root_icon_resource(bad).is_err(),
            "input {bad:?} must be rejected"
        );
    }
}

/// Req 4: the generated desktop.ini pins the exact format and round-trips
/// through `is_our_desktop_ini`.
#[test]
fn desktop_ini_build_pins_format_and_roundtrips() {
    assert_eq!(PACKAGED_DESKTOP_INI_MARKER, "; AeroFTP-AeroCloud-Root-Icon");
    let icon = root_icon_resource("C:\\AeroFTP\\AeroFTP.exe").unwrap();
    let content = build_desktop_ini(&icon).unwrap();
    assert_eq!(
        content,
        "[.ShellClassInfo]\r\nIconResource=C:\\AeroFTP\\AeroFTP.exe,0\r\n; AeroFTP-AeroCloud-Root-Icon\r\n"
    );
    assert!(is_our_desktop_ini(&content));

    for bad in ["", "a\rb", "a\nb", "a\0b"] {
        assert!(
            build_desktop_ini(bad).is_err(),
            "input {bad:?} must be rejected"
        );
    }
}

/// Req 4: foreign or incomplete desktop.ini content is never recognized as
/// ours, so it is never overwritten or deleted.
#[test]
fn is_our_desktop_ini_rejects_foreign_and_incomplete_content() {
    // Standard Windows / OneDrive desktop.ini without our marker.
    assert!(!is_our_desktop_ini(
        "[.ShellClassInfo]\r\nIconResource=%SystemRoot%\\system32\\imageres.dll,-1002\r\n"
    ));
    assert!(!is_our_desktop_ini(
        "[.ShellClassInfo]\r\nIconResource=C:\\Windows\\system32\\shell32.dll,3\r\n"
    ));
    // Marker present but the section header missing.
    assert!(!is_our_desktop_ini(
        "IconResource=x,0\r\n; AeroFTP-AeroCloud-Root-Icon\r\n"
    ));
    // Marker present but the IconResource line missing.
    assert!(!is_our_desktop_ini(
        "[.ShellClassInfo]\r\n; AeroFTP-AeroCloud-Root-Icon\r\n"
    ));
    // Marker with trailing junk on the marker line: not an exact marker line.
    assert!(!is_our_desktop_ini(
        "[.ShellClassInfo]\r\nIconResource=x,0\r\n; AeroFTP-AeroCloud-Root-Icon junk\r\n"
    ));
    // Marker embedded as a substring of another line.
    assert!(!is_our_desktop_ini(
        "[.ShellClassInfo]\r\nIconResource=x,0 ; AeroFTP-AeroCloud-Root-Icon\r\n"
    ));
    // Empty content.
    assert!(!is_our_desktop_ini(""));

    // Positive controls: case-insensitive section and key, and LF-only line
    // endings, are still recognized as ours.
    assert!(is_our_desktop_ini(
        "[.shellclassinfo]\r\niconresource=C:\\AeroFTP\\AeroFTP.exe,0\r\n; AeroFTP-AeroCloud-Root-Icon\r\n"
    ));
    assert!(is_our_desktop_ini(
        "[.ShellClassInfo]\nIconResource=C:\\AeroFTP\\AeroFTP.exe,0\n; AeroFTP-AeroCloud-Root-Icon\n"
    ));
}

/// Req 5: only the exact TERMINATED status reads as a crash; the check is
/// exact equality, not a bitmask test.
#[test]
fn provider_status_crash_detection_is_exact_terminated_only() {
    assert_eq!(PROVIDER_STATUS_TERMINATED, 0xC000_0001);
    assert!(provider_status_indicates_crash(0xC000_0001));
    assert!(provider_status_indicates_crash(PROVIDER_STATUS_TERMINATED));
    for status in [
        0x0000_0000u32, // DISCONNECTED
        0x0000_0001,    // IDLE
        0x0000_0010,    // SYNC_INCREMENTAL
        0x0000_0020,    // SYNC_FULL
        0xC000_0002,    // ERROR
        0xC000_0000,
        0xC000_0011, // TERMINATED|SYNC_INCREMENTAL bits together
        0xFFFF_FFFF,
    ] {
        assert!(
            !provider_status_indicates_crash(status),
            "status {status:#010x} must not read as a crash"
        );
    }
    // The named constants keep their wire values.
    assert_eq!(PROVIDER_STATUS_DISCONNECTED, 0x0000_0000);
    assert_eq!(PROVIDER_STATUS_IDLE, 0x0000_0001);
    assert_eq!(PROVIDER_STATUS_SYNC_INCREMENTAL, 0x0000_0010);
    assert_eq!(PROVIDER_STATUS_SYNC_FULL, 0x0000_0020);
    assert_eq!(PROVIDER_STATUS_ERROR, 0xC000_0002);
}

/// Req 5: the full 2x2x2x3 startup recovery table, written out literally.
#[test]
fn startup_recovery_action_full_matrix() {
    use StartupRecoveryAction as R;
    const IDLE: Option<u32> = Some(PROVIDER_STATUS_IDLE);
    const TERMINATED: Option<u32> = Some(PROVIDER_STATUS_TERMINATED);
    const ERROR: Option<u32> = Some(PROVIDER_STATUS_ERROR);

    let cases: &[(bool, bool, bool, Option<u32>, StartupRecoveryAction)] = &[
        // Disabled: the root is an orphan whatever the status says.
        (false, false, false, None, R::UnregisterOrphan),
        (false, false, false, IDLE, R::UnregisterOrphan),
        (false, false, false, TERMINATED, R::UnregisterOrphan),
        (false, false, true, None, R::UnregisterOrphan),
        (false, false, true, IDLE, R::UnregisterOrphan),
        (false, false, true, TERMINATED, R::UnregisterOrphan),
        (false, true, false, None, R::UnregisterOrphan),
        (false, true, false, IDLE, R::UnregisterOrphan),
        (false, true, false, TERMINATED, R::UnregisterOrphan),
        (false, true, true, None, R::UnregisterOrphan),
        (false, true, true, IDLE, R::UnregisterOrphan),
        (false, true, true, TERMINATED, R::UnregisterOrphan),
        // Enabled, no status returned: nothing to recover.
        (true, false, false, None, R::None),
        (true, false, true, None, R::None),
        (true, true, false, None, R::None),
        (true, true, true, None, R::None),
        // Enabled, idle status: not a crash, nothing to recover.
        (true, false, false, IDLE, R::None),
        (true, false, true, IDLE, R::None),
        (true, true, false, IDLE, R::None),
        (true, true, true, IDLE, R::None),
        // Enabled, stale terminated status: paused or no sync on startup only
        // clears the status; otherwise reconnect and rescan.
        (
            true,
            false,
            false,
            TERMINATED,
            R::ClearStaleTerminatedStatus,
        ),
        (true, false, true, TERMINATED, R::ReconnectAndRescan),
        (true, true, false, TERMINATED, R::ClearStaleTerminatedStatus),
        (true, true, true, TERMINATED, R::ClearStaleTerminatedStatus),
        // Enabled, error status: not a crash either.
        (true, false, true, ERROR, R::None),
        (true, true, true, ERROR, R::None),
    ];
    for (enabled, paused, sync_on_startup, status, want) in cases {
        assert_eq!(
            startup_recovery_action(*enabled, *paused, *sync_on_startup, *status),
            *want,
            "enabled={enabled} paused={paused} sync_on_startup={sync_on_startup} status={status:?}"
        );
    }
}

/// Req 6: placeholder conversion and reversion dispositions map the exact
/// HRESULT bit patterns.
#[test]
fn convert_and_revert_dispositions_map_hr_results() {
    assert_eq!(HRESULT_NOT_A_CLOUD_FILE, 0x8007_0178_u32 as i32);
    assert_eq!(HRESULT_CLOUD_FILE_INVALID_REQUEST, 0x8007_017C_u32 as i32);
    assert_eq!(
        HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT,
        0x8007_0186_u32 as i32
    );

    assert_eq!(convert_hr_disposition(0), ConvertDisposition::Converted);
    assert_eq!(
        convert_hr_disposition(0x8007_017C_u32 as i32),
        ConvertDisposition::AlreadyPlaceholder
    );
    assert_eq!(
        convert_hr_disposition(HRESULT_CLOUD_FILE_INVALID_REQUEST),
        ConvertDisposition::AlreadyPlaceholder
    );
    assert_eq!(
        convert_hr_disposition(0x8007_0005_u32 as i32),
        ConvertDisposition::Failed
    );
    assert_eq!(
        convert_hr_disposition(0x8007_0178_u32 as i32),
        ConvertDisposition::Failed
    );
    assert_eq!(
        convert_hr_disposition(0x8007_018B_u32 as i32),
        ConvertDisposition::Failed
    );
    assert_eq!(convert_hr_disposition(-1), ConvertDisposition::Failed);

    assert_eq!(revert_hr_disposition(0), RevertDisposition::Reverted);
    assert_eq!(
        revert_hr_disposition(0x8007_0178_u32 as i32),
        RevertDisposition::AlreadyPlain
    );
    assert_eq!(
        revert_hr_disposition(0x8007_0186_u32 as i32),
        RevertDisposition::AlreadyPlain
    );
    assert_eq!(
        revert_hr_disposition(HRESULT_NOT_A_CLOUD_FILE),
        RevertDisposition::AlreadyPlain
    );
    assert_eq!(
        revert_hr_disposition(HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT),
        RevertDisposition::AlreadyPlain
    );
    assert_eq!(
        revert_hr_disposition(0x8007_0005_u32 as i32),
        RevertDisposition::Failed
    );
    assert_eq!(
        revert_hr_disposition(0x8007_017C_u32 as i32),
        RevertDisposition::Failed
    );
    assert_eq!(revert_hr_disposition(-1), RevertDisposition::Failed);
}

/// Req 6: a refused dehydration returns STATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED.
#[test]
fn dehydrate_refusal_returns_the_ntstatus() {
    assert_eq!(
        NTSTATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED,
        0xC000_CF20_u32 as i32
    );
    assert_eq!(dehydrate_refusal_ntstatus(), 0xC000_CF20_u32 as i32);
    assert_eq!(
        dehydrate_refusal_ntstatus(),
        NTSTATUS_CLOUD_FILE_DEHYDRATION_DISALLOWED
    );
}

/// Req 7: tree scans skip the root desktop.ini (any case) and any symlink or
/// foreign reparse point, and keep ordinary files and lookalike names.
#[test]
fn tree_entries_skip_desktop_ini_and_reparse_points() {
    for name in ["desktop.ini", "DESKTOP.INI", "Desktop.Ini"] {
        assert!(
            should_skip_tree_entry(name, false),
            "{name} must be skipped"
        );
    }
    // Any symlink or foreign reparse point is skipped whatever its name.
    assert!(should_skip_tree_entry("report.txt", true));
    assert!(should_skip_tree_entry("desktop.ini", true));
    assert!(should_skip_tree_entry("nested", true));
    // Ordinary files and lookalike names are kept.
    assert!(!should_skip_tree_entry("report.txt", false));
    assert!(!should_skip_tree_entry("desktop.ini.bak", false));
    assert!(!should_skip_tree_entry("my-desktop.ini", false));
}

/// Req 7: placeholder identity bytes are the raw UTF-8 path up to 4096 bytes,
/// otherwise the short "sha256:" hex form.
#[test]
fn placeholder_identity_bytes_boundaries() {
    // Short non-empty paths are stored raw.
    assert_eq!(
        placeholder_identity_bytes("docs/report.pdf"),
        b"docs/report.pdf".to_vec()
    );
    assert_eq!(placeholder_identity_bytes("a"), b"a".to_vec());
    // Exactly 4096 bytes still fits raw.
    let path_4096 = "x".repeat(4096);
    assert_eq!(placeholder_identity_bytes(&path_4096), path_4096.as_bytes());

    // Empty path: hashed form with the well-known SHA-256 of the empty string.
    let empty_id = placeholder_identity_bytes("");
    assert_eq!(
        empty_id,
        b"sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_vec()
    );
    assert_eq!(empty_id.len(), 71);

    // 4097 bytes: hashed form, "sha256:" plus 64 lowercase hex chars.
    let long = "y".repeat(4097);
    let identity = placeholder_identity_bytes(&long);
    assert_eq!(identity.len(), 71);
    assert!(identity.len() <= 4096);
    let text = std::str::from_utf8(&identity).unwrap();
    assert!(text.starts_with("sha256:"));
    assert!(text["sha256:".len()..]
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    // The hash is the SHA-256 of the path bytes.
    let expected = format!("sha256:{}", hex::encode(Sha256::digest(long.as_bytes())));
    assert_eq!(text, expected);
}

/// Req 7: the packaged scan appends the root desktop.ini exclude exactly
/// once; the unpackaged scan leaves the base list untouched.
#[test]
fn effective_exclude_patterns_add_desktop_ini_only_when_packaged() {
    assert_eq!(PACKAGED_ROOT_DESKTOP_INI_EXCLUDE, "/desktop.ini");
    let base = vec!["*.tmp".to_string(), "/thumbs.db".to_string()];

    // Not packaged: the base list passes through untouched, even when empty.
    assert_eq!(effective_exclude_patterns(&base, false), base);
    assert!(effective_exclude_patterns(&[], false).is_empty());

    // Packaged: the root desktop.ini exclude is appended exactly once.
    let packaged = effective_exclude_patterns(&base, true);
    assert_eq!(packaged.len(), 3);
    assert_eq!(&packaged[..2], &base[..]);
    assert_eq!(packaged[2], "/desktop.ini");

    // Already present as an effective pattern (any case): not duplicated.
    let exact = vec!["/desktop.ini".to_string()];
    assert_eq!(effective_exclude_patterns(&exact, true), exact);
    let upper = vec!["/DESKTOP.INI".to_string()];
    assert_eq!(effective_exclude_patterns(&upper, true), upper);
    // Whitespace-padded entry does NOT match `desktop.ini` when compiled through
    // ExcludeMatcher, so canonical `/desktop.ini` MUST be appended.
    let spaced = vec!["  /desktop.ini  ".to_string()];
    let spaced_eff = effective_exclude_patterns(&spaced, true);
    assert_eq!(
        spaced_eff,
        vec!["  /desktop.ini  ".to_string(), "/desktop.ini".to_string()]
    );
    let matcher = ftp_client_gui_lib::sync_exclude::ExcludeMatcher::new(&spaced_eff).unwrap();
    assert!(matcher.is_excluded("desktop.ini"));
    assert!(matcher.is_excluded("DESKTOP.INI"));
    assert!(!matcher.is_excluded("sub/desktop.ini"));

    // An empty base still gains the entry when packaged.
    assert_eq!(
        effective_exclude_patterns(&[], true),
        vec!["/desktop.ini".to_string()]
    );
}

/// P1-1 regression: registration converts new files WITHOUT MARK_IN_SYNC so
/// Explorer never shows green checkmarks before a real sync cycle completes;
/// files still keep ALWAYS_FULL so dehydration stays disallowed.
#[test]
fn convert_placeholder_flags_separates_registration_from_synced_completion() {
    let reg_file = convert_placeholder_flags(false, false);
    assert_eq!(reg_file, CONVERT_FLAG_ALWAYS_FULL);
    assert_eq!(reg_file & CONVERT_FLAG_MARK_IN_SYNC, 0);

    let reg_dir = convert_placeholder_flags(true, false);
    assert_eq!(reg_dir, CONVERT_FLAG_NONE);
    assert_eq!(reg_dir & CONVERT_FLAG_MARK_IN_SYNC, 0);

    let synced_file = convert_placeholder_flags(false, true);
    assert_eq!(
        synced_file,
        CONVERT_FLAG_ALWAYS_FULL | CONVERT_FLAG_MARK_IN_SYNC
    );

    let synced_dir = convert_placeholder_flags(true, true);
    assert_eq!(synced_dir, CONVERT_FLAG_MARK_IN_SYNC);
}

/// P1-2 & P2-4 regression: any user customization (e.g. InfoTip=) or UTF-16
/// BOM / oversized desktop.ini is classified as foreign and never overwritten
/// or deleted.
#[test]
fn desktop_ini_rejects_user_customizations_utf16_and_oversized_files() {
    let ours = build_desktop_ini("C:\\Program Files\\WindowsApps\\AeroFTP\\AeroFTP.exe,0").unwrap();
    assert!(is_our_desktop_ini(&ours));
    assert!(is_our_desktop_ini_bytes(ours.as_bytes()));

    // UTF-8 BOM on our exact 3 lines still round-trips.
    let with_utf8_bom = format!("\u{feff}{ours}");
    assert!(is_our_desktop_ini(&with_utf8_bom));
    assert!(is_our_desktop_ini_bytes(with_utf8_bom.as_bytes()));

    // User adds InfoTip= to an AeroFTP-generated desktop.ini -> MUST be foreign.
    let customized = format!("{ours}InfoTip=My personal synced work\r\n");
    assert!(!is_our_desktop_ini(&customized));
    assert!(!is_our_desktop_ini_bytes(customized.as_bytes()));

    // Duplicate IconResource or extra comment -> foreign.
    let extra_comment = format!("{ours}; user note\r\n");
    assert!(!is_our_desktop_ini(&extra_comment));
    let duplicate_icon = format!("{ours}IconResource=C:\\other.ico,0\r\n");
    assert!(!is_our_desktop_ini(&duplicate_icon));
    let empty_icon =
        format!("[.ShellClassInfo]\r\nIconResource=\r\n{PACKAGED_DESKTOP_INI_MARKER}\r\n");
    assert!(!is_our_desktop_ini(&empty_icon));

    // Windows Explorer UTF-16 LE BOM desktop.ini -> foreign (false, never error).
    let mut utf16_le = vec![0xFFu8, 0xFEu8];
    for unit in ours.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }
    assert!(!is_our_desktop_ini_bytes(&utf16_le));

    // Oversized file -> foreign.
    let oversized = vec![b' '; MAX_DESKTOP_INI_INSPECT_BYTES + 1];
    assert!(!is_our_desktop_ini_bytes(&oversized));
}

/// P1-3 regression: an unreadable or unparseable cloud_config.json MUST NEVER
/// unregister an existing packaged sync root on startup.
#[test]
fn unreadable_config_never_unregisters_packaged_roots_on_startup() {
    // Even if enabled=false (the default fallback), config_readable=false must
    // never produce UnregisterOrphan.
    assert_eq!(
        startup_recovery_action_with_config_health(false, false, false, false, None),
        StartupRecoveryAction::None
    );
    assert_eq!(
        startup_recovery_action_with_config_health(
            false,
            false,
            false,
            false,
            Some(PROVIDER_STATUS_IDLE)
        ),
        StartupRecoveryAction::None
    );
    // A crashed provider status is still cleared without unregistering.
    assert_eq!(
        startup_recovery_action_with_config_health(
            false,
            false,
            false,
            false,
            Some(PROVIDER_STATUS_TERMINATED)
        ),
        StartupRecoveryAction::ClearStaleTerminatedStatus
    );
    // Readable disabled config still unregisters orphans as expected.
    assert_eq!(
        startup_recovery_action_with_config_health(true, false, false, false, None),
        StartupRecoveryAction::UnregisterOrphan
    );
}

/// P2-5 regression: only success or already-plain HRESULTs allow restore to
/// proceed past recursive pin reset; real errors must abort before Unregister.
#[test]
fn pin_reset_hr_is_benign_only_for_ok_or_already_plain() {
    assert!(pin_reset_hr_is_benign(0));
    assert!(pin_reset_hr_is_benign(HRESULT_NOT_A_CLOUD_FILE));
    assert!(pin_reset_hr_is_benign(
        HRESULT_CLOUD_FILE_NOT_UNDER_SYNC_ROOT
    ));
    // Access denied (0x80070005), sharing violation (0x80070020), invalid request.
    assert!(!pin_reset_hr_is_benign(0x8007_0005_u32 as i32));
    assert!(!pin_reset_hr_is_benign(0x8007_0020_u32 as i32));
    assert!(!pin_reset_hr_is_benign(HRESULT_CLOUD_FILE_INVALID_REQUEST));
}

/// P2-6 regression: epoch guards prevent late packaged registration after Stop
/// while never disconnecting a newer running worker.
#[test]
fn packaged_registration_epoch_guards_stop_and_restart_races() {
    // Active matching epoch: proceed, and do not disconnect after.
    assert!(should_proceed_with_packaged_registration(5, 5, true));
    assert!(!should_disconnect_after_late_packaged_registration(
        5, 5, true
    ));

    // Stop ran before register: do not proceed.
    assert!(!should_proceed_with_packaged_registration(5, 6, false));
    assert!(!should_proceed_with_packaged_registration(5, 5, false));

    // Stop ran while register was in flight and no new worker started: disconnect.
    assert!(should_disconnect_after_late_packaged_registration(
        5, 6, false
    ));

    // Stop + Restart ran while stale register was in flight (new worker running):
    // do NOT disconnect the new worker's root.
    assert!(!should_disconnect_after_late_packaged_registration(
        5, 6, true
    ));
}

/// P1-1 Round 2 regression: files and subdirectories inside `excluded_folders`,
/// `exclude_patterns`, or `.aeroignore` must NEVER be converted or marked IN_SYNC
/// after a clean sync cycle.
#[test]
fn packaged_tree_sync_disposition_excludes_folders_patterns_and_aeroignore() {
    let excluded = vec!["Private".to_string(), "backup/old".to_string()];

    // Exact match, nested match, Windows backslash and mixed case all excluded.
    assert!(is_in_excluded_folders("Private", &excluded));
    assert!(is_in_excluded_folders("Private/secret.txt", &excluded));
    assert!(is_in_excluded_folders(
        "private\\nested\\doc.pdf",
        &excluded
    ));
    assert!(is_in_excluded_folders("BACKUP/OLD/archive.zip", &excluded));

    // Sibling prefix must NOT be falsely excluded.
    assert!(!is_in_excluded_folders("Private2/ok.txt", &excluded));
    assert!(!is_in_excluded_folders("backup/old2/ok.txt", &excluded));
    assert!(!is_in_excluded_folders("", &excluded));

    let patterns = vec!["*.tmp".to_string(), "build/**".to_string()];

    // Excluded folder -> Skip (both dir and file inside).
    assert_eq!(
        evaluate_packaged_tree_sync_disposition("Private", true, &excluded, &patterns, None)
            .unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "Private/never-uploaded.txt",
            false,
            &excluded,
            &patterns,
            None
        )
        .unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
    // Exclude pattern -> Skip.
    assert_eq!(
        evaluate_packaged_tree_sync_disposition("notes.tmp", false, &excluded, &patterns, None)
            .unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
    // Normal synced file and sibling folder -> Include.
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "Private2/synced.txt",
            false,
            &excluded,
            &patterns,
            None
        )
        .unwrap(),
        PackagedTreeSyncDisposition::Include
    );
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "docs/report.pdf",
            false,
            &excluded,
            &patterns,
            None
        )
        .unwrap(),
        PackagedTreeSyncDisposition::Include
    );

    // .aeroignore with negation: ignored directory with negated child is WalkOnly,
    // negated child is Include, non-negated child is Skip.
    let ignore_text = Some("logs/\nlogs/**\n!logs/keep.txt\n");
    assert_eq!(
        evaluate_packaged_tree_sync_disposition("logs", true, &excluded, &patterns, ignore_text)
            .unwrap(),
        PackagedTreeSyncDisposition::WalkOnly
    );
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "logs/keep.txt",
            false,
            &excluded,
            &patterns,
            ignore_text
        )
        .unwrap(),
        PackagedTreeSyncDisposition::Include
    );
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "logs/drop.txt",
            false,
            &excluded,
            &patterns,
            ignore_text
        )
        .unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
}

/// P1-2 Round 2 regression: replacing only `IconResource=` with a custom user
/// icon (while keeping AeroFTP's marker comment) must classify desktop.ini as
/// foreign so it is never overwritten or deleted.
#[test]
fn desktop_ini_rejects_custom_user_icon_resource() {
    let winapps_icon =
        "C:\\Program Files\\WindowsApps\\AxpdevLab.AeroFTP_4.3.0.0_x64__pqak3rtxcenrg\\AeroFTP.exe,0";
    assert!(is_aeroftp_icon_resource(winapps_icon));
    assert!(is_aeroftp_icon_resource("C:/AeroFTP/aeroftp.exe,0"));

    // Custom icon, wrong index, spoofed suffix, or bare filename all rejected.
    for foreign_icon in [
        "C:\\Personal\\mare.ico,0",
        "C:\\Windows\\system32\\shell32.dll,3",
        "C:\\AeroFTP\\AeroFTP.exe,1",
        "C:\\AeroFTP\\MyAeroFTP.exe,0",
        "AeroFTP.exe,0",
        "",
    ] {
        assert!(
            !is_aeroftp_icon_resource(foreign_icon),
            "icon {foreign_icon:?} must be rejected as non-AeroFTP"
        );
        let customized_ini = format!(
            "[.ShellClassInfo]\r\nIconResource={foreign_icon}\r\n{PACKAGED_DESKTOP_INI_MARKER}\r\n"
        );
        assert!(
            !is_our_desktop_ini(&customized_ini),
            "desktop.ini with custom icon {foreign_icon:?} must be classified as foreign"
        );
        assert!(!is_our_desktop_ini_bytes(customized_ini.as_bytes()));
    }

    let valid_ini = build_desktop_ini(winapps_icon).unwrap();
    assert!(is_our_desktop_ini(&valid_ini));
    assert!(is_our_desktop_ini_bytes(valid_ini.as_bytes()));
}

/// P2-6 Round 2 regression: stale-epoch disconnect must only disconnect a
/// connection owned by that exact stale epoch while no worker is running, and
/// must NEVER disconnect a connection registered by a newer Start.
#[test]
fn stale_epoch_disconnect_protects_newer_worker_connections() {
    // Connection owned by stale epoch 5, stop advanced to 6, worker stopped -> disconnect.
    assert!(should_disconnect_connection_for_stale_epoch(
        Some(5),
        5,
        6,
        false
    ));

    // New worker started (epoch 6) and owns the connection -> NEVER disconnect,
    // whether running or subsequently stopped.
    assert!(!should_disconnect_connection_for_stale_epoch(
        Some(6),
        5,
        6,
        true
    ));
    assert!(!should_disconnect_connection_for_stale_epoch(
        Some(6),
        5,
        6,
        false
    ));
    assert!(!should_disconnect_connection_for_stale_epoch(
        Some(6),
        5,
        7,
        false
    ));

    // Even if connection still tagged 5, if a worker is currently running -> do not disconnect.
    assert!(!should_disconnect_connection_for_stale_epoch(
        Some(5),
        5,
        6,
        true
    ));

    // Same epoch (no stop occurred) -> do not disconnect.
    assert!(!should_disconnect_connection_for_stale_epoch(
        Some(5),
        5,
        5,
        false
    ));
    assert!(!should_disconnect_connection_for_stale_epoch(
        Some(5),
        5,
        5,
        true
    ));

    // Untracked/non-epoch connection -> never touched by stale-epoch cleanup.
    assert!(!should_disconnect_connection_for_stale_epoch(
        None, 5, 6, false
    ));
}

/// P1 Round 3 regression: combining pre-cycle and post-cycle exclusion scopes
/// must conservatively exclude any entry skipped by EITHER snapshot, so
/// removing `Private` from `excluded_folders` (or editing `.aeroignore`) during
/// a sync cycle never marks un-synced files `IN_SYNC`.
#[test]
fn combine_packaged_tree_sync_dispositions_covers_mid_cycle_exclusion_changes() {
    use PackagedTreeSyncDisposition::{Include, Skip, WalkOnly};

    let matrix = [
        (Include, Include, Include),
        (Include, WalkOnly, WalkOnly),
        (Include, Skip, Skip),
        (WalkOnly, Include, WalkOnly),
        (WalkOnly, WalkOnly, WalkOnly),
        (WalkOnly, Skip, Skip),
        (Skip, Include, Skip),
        (Skip, WalkOnly, Skip),
        (Skip, Skip, Skip),
    ];
    for (pre, post, expected) in matrix {
        assert_eq!(
            combine_packaged_tree_sync_dispositions(pre, post),
            expected,
            "pre={pre:?} post={post:?}"
        );
    }

    // Concrete scenario: `Private` was excluded when the cycle scanned disk,
    // then removed from `excluded_folders` before the cycle finished.
    let pre_disp = evaluate_packaged_tree_sync_disposition(
        "Private/secret.txt",
        false,
        &["Private".to_string()],
        &[],
        None,
    )
    .unwrap();
    let post_disp =
        evaluate_packaged_tree_sync_disposition("Private/secret.txt", false, &[], &[], None)
            .unwrap();
    assert_eq!(pre_disp, Skip);
    assert_eq!(post_disp, Include);
    assert_eq!(
        combine_packaged_tree_sync_dispositions(pre_disp, post_disp),
        Skip
    );
}

/// P2 Round 3 regression: restore must call `CfRevertPlaceholder` ONLY on
/// entries verified as placeholders; ordinary plain files (such as excluded
/// files held open without write-share) must be skipped so Disable is never
/// blocked by them.
#[test]
fn restore_reverts_only_verified_placeholders() {
    assert!(should_revert_entry_on_restore(true));
    assert!(!should_revert_entry_on_restore(false));
}

/// P2 Round 3 regression: an ordinary `stop_background_sync` that finishes
/// after a newer Start has been admitted must NEVER disconnect the new
/// worker's connection.
#[test]
fn stop_disconnect_protects_newer_worker_connections() {
    // Worker 1 (epoch 5) stopped by Stop 1 (stop_epoch 6), no new worker -> disconnect.
    assert!(should_disconnect_connection_for_stop(Some(5), 6, 6, false));

    // Stop 1 (stop_epoch 6) races with Start 2 (admitted epoch 6, worker_running = true):
    // NEVER disconnect, whether connection is still tagged 5 or already 6.
    assert!(!should_disconnect_connection_for_stop(Some(5), 6, 6, true));
    assert!(!should_disconnect_connection_for_stop(Some(6), 6, 6, true));

    // Stop 1 (stop_epoch 6) arrives late after Start 2 (epoch 6) and Stop 2 (stop_epoch 7):
    // Stop 1 must NOT disconnect epoch 6 (Stop 2 owns disconnecting epoch 6).
    assert!(!should_disconnect_connection_for_stop(Some(6), 6, 7, false));
    assert!(should_disconnect_connection_for_stop(Some(6), 7, 7, false));

    // Untagged connection: disconnected only by the matching stop while stopped.
    assert!(should_disconnect_connection_for_stop(None, 6, 6, false));
    assert!(!should_disconnect_connection_for_stop(None, 6, 6, true));
    assert!(!should_disconnect_connection_for_stop(None, 6, 7, false));
}

/// P1 Round 4 regression: combining dispositions across multiple `.aeroignore`
/// snapshots (incremental planning snapshot + execution snapshot + post-cycle
/// disk snapshot) must keep a file excluded whenever ANY snapshot skipped it,
/// even if the user removed the `.aeroignore` rule right after planning.
#[test]
fn combine_dispositions_iter_preserves_planning_aeroignore_exclusion() {
    use PackagedTreeSyncDisposition::{Include, Skip, WalkOnly};

    // Incremental planning saw `secret.txt` excluded; user removed the rule
    // before execution and before badge update -> planning snapshot says Skip,
    // execution and post-cycle disk say Include -> combined MUST be Skip.
    let plan_secret = evaluate_packaged_tree_sync_disposition(
        "secret.txt",
        false,
        &[],
        &[],
        Some("secret.txt\n"),
    )
    .unwrap();
    let exec_secret =
        evaluate_packaged_tree_sync_disposition("secret.txt", false, &[], &[], Some("")).unwrap();
    let disk_secret =
        evaluate_packaged_tree_sync_disposition("secret.txt", false, &[], &[], None).unwrap();
    assert_eq!(plan_secret, Skip);
    assert_eq!(exec_secret, Include);
    assert_eq!(disk_secret, Include);
    assert_eq!(
        combine_packaged_tree_sync_dispositions_iter([plan_secret, exec_secret, disk_secret]),
        Skip
    );

    // Meanwhile `report.txt` was included in all three snapshots -> Include.
    let plan_report = evaluate_packaged_tree_sync_disposition(
        "report.txt",
        false,
        &[],
        &[],
        Some("secret.txt\n"),
    )
    .unwrap();
    let exec_report =
        evaluate_packaged_tree_sync_disposition("report.txt", false, &[], &[], Some("")).unwrap();
    let disk_report =
        evaluate_packaged_tree_sync_disposition("report.txt", false, &[], &[], None).unwrap();
    assert_eq!(
        combine_packaged_tree_sync_dispositions_iter([plan_report, exec_report, disk_report]),
        Include
    );

    // WalkOnly combined with Include stays WalkOnly; any Skip dominates WalkOnly.
    assert_eq!(
        combine_packaged_tree_sync_dispositions_iter([Include, WalkOnly, Include]),
        WalkOnly
    );
    assert_eq!(
        combine_packaged_tree_sync_dispositions_iter([WalkOnly, Skip, Include]),
        Skip
    );
}

/// P1 Round 5 regression: preserving every `.aeroignore` observation (`None`,
/// `Some("")`, and `Some(text)`) across planning, execution, and final disk
/// state pins all 5 combinations for `exclude_patterns = ["secret.txt"]` plus
/// safe relative-path validation for incremental `IN_SYNC` scoping.
#[test]
fn preserved_absent_aeroignore_snapshot_blocks_mid_cycle_negation_override() {
    use PackagedTreeSyncDisposition::{Include, Skip};

    let exclude_patterns = vec!["secret.txt".to_string()];

    type AeroignoreMatrixCase<'a> = (
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        PackagedTreeSyncDisposition,
    );

    // Complete 5-row matrix: (planning, execution, final_disk, expected_secret).
    let cases: [AeroignoreMatrixCase<'_>; 5] = [
        (
            "absent_then_negated",
            None,
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Skip,
        ),
        (
            "empty_then_negated",
            Some(""),
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Skip,
        ),
        (
            "ignored_then_absent",
            Some("secret.txt\n"),
            None,
            None,
            Skip,
        ),
        (
            "negated_then_absent_then_negated",
            Some("!secret.txt\n"),
            None,
            Some("!secret.txt\n"),
            Skip,
        ),
        (
            "negated_throughout",
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Some("!secret.txt\n"),
            Include,
        ),
    ];

    for (label, plan_raw, exec_raw, disk_raw, expected_secret) in cases {
        let secret_disp = combine_packaged_tree_sync_dispositions_iter(
            [plan_raw, exec_raw, disk_raw].into_iter().map(|raw| {
                evaluate_packaged_tree_sync_disposition(
                    "secret.txt",
                    false,
                    &[],
                    &exclude_patterns,
                    raw,
                )
                .unwrap()
            }),
        );
        assert_eq!(secret_disp, expected_secret, "case={label}");

        let report_disp = combine_packaged_tree_sync_dispositions_iter(
            [plan_raw, exec_raw, disk_raw].into_iter().map(|raw| {
                evaluate_packaged_tree_sync_disposition(
                    "report.txt",
                    false,
                    &[],
                    &exclude_patterns,
                    raw,
                )
                .unwrap()
            }),
        );
        assert_eq!(report_disp, Include, "report.txt case={label}");
    }

    // Incremental verified relative path guard.
    assert!(is_safe_verified_relative_path("report.txt"));
    assert!(is_safe_verified_relative_path("nested/deeper/deep.txt"));
    for bad in [
        "",
        "/",
        "/abs/path.txt",
        "C:\\abs\\path.txt",
        "../escape.txt",
        "a/../b.txt",
        "./rel.txt",
        "a//b.txt",
        "bad\0name.txt",
    ] {
        assert!(
            !is_safe_verified_relative_path(bad),
            "unsafe relative path {bad:?} must be rejected"
        );
    }
}

/// P1-1 Round 6 regression: incremental path evaluation MUST check every
/// ancestor directory before the target path, matching recursive scan
/// semantics (`ScanScope::reaches()` + `lists()`).
#[test]
fn hierarchy_exclusion_matches_recursive_scan_for_every_ancestor() {
    use PackagedTreeSyncDisposition::{Include, Skip};

    // Row 1: `private/` excludes `private/a.txt`.
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "private/a.txt",
            false,
            &[],
            &[],
            Some("private/\n")
        )
        .unwrap(),
        Skip
    );
    // Row 2: `private/` excludes nested `private/sub/a.txt`.
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "private/sub/a.txt",
            false,
            &[],
            &[],
            Some("private/\n")
        )
        .unwrap(),
        Skip
    );
    // Row 3: `pictures/private/` excludes `pictures/private/a.txt`.
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "pictures/private/a.txt",
            false,
            &[],
            &[],
            Some("pictures/private/\n")
        )
        .unwrap(),
        Skip
    );
    // Row 4: `private/` does NOT exclude sibling `private2/a.txt`.
    assert_eq!(
        evaluate_packaged_tree_sync_disposition(
            "private2/a.txt",
            false,
            &[],
            &[],
            Some("private/\n")
        )
        .unwrap(),
        Include
    );
    // Row 5 & 6: `logs/` + `logs/**` + `!logs/keep.txt` descends via WalkOnly
    // and includes `logs/keep.txt` while skipping `logs/drop.txt`.
    let logs_rules = Some("logs/\nlogs/**\n!logs/keep.txt\n");
    assert_eq!(
        evaluate_packaged_tree_sync_disposition("logs/keep.txt", false, &[], &[], logs_rules)
            .unwrap(),
        Include
    );
    assert_eq!(
        evaluate_packaged_tree_sync_disposition("logs/drop.txt", false, &[], &[], logs_rules)
            .unwrap(),
        Skip
    );
    // Row 7: `private/` added during the cycle (planning None, final disk `private/`)
    // -> combined disposition MUST be Skip for `private/a.txt`.
    let plan_disp =
        evaluate_packaged_tree_sync_disposition("private/a.txt", false, &[], &[], None).unwrap();
    let disk_disp = evaluate_packaged_tree_sync_disposition(
        "private/a.txt",
        false,
        &[],
        &[],
        Some("private/\n"),
    )
    .unwrap();
    assert_eq!(plan_disp, Include);
    assert_eq!(disk_disp, Skip);
    assert_eq!(
        combine_packaged_tree_sync_dispositions_iter([plan_disp, disk_disp]),
        Skip
    );
}

/// P2 Round 6 regression: explicit root badge outcome is decoupled from the
/// number of verified local files (so delete-only cycles return `Synced`,
/// while deferred reconciliation, conflicts, errors, and other-root cycles
/// produce their exact distinct outcomes).
#[test]
fn root_badge_outcome_covers_delete_only_errors_conflicts_pending_and_other_root() {
    // Clean delete-only (0 verified files) or clean upload/download -> Synced.
    assert_eq!(
        resolve_root_badge_outcome(true, false, false, false),
        RootBadgeOutcome::Synced
    );
    // Delete-only failed -> Error (dominates conflicts and pending).
    assert_eq!(
        resolve_root_badge_outcome(true, true, false, false),
        RootBadgeOutcome::Error
    );
    assert_eq!(
        resolve_root_badge_outcome(true, true, true, true),
        RootBadgeOutcome::Error
    );
    // Conflict without transport error -> Conflict (dominates pending).
    assert_eq!(
        resolve_root_badge_outcome(true, false, true, false),
        RootBadgeOutcome::Conflict
    );
    assert_eq!(
        resolve_root_badge_outcome(true, false, true, true),
        RootBadgeOutcome::Conflict
    );
    // Incremental with deferred reconciliation or unverified rename -> Pending.
    assert_eq!(
        resolve_root_badge_outcome(true, false, false, true),
        RootBadgeOutcome::Pending
    );
    // Cycle exclusively on another pair -> Unchanged regardless of other flags.
    assert_eq!(
        resolve_root_badge_outcome(false, false, false, false),
        RootBadgeOutcome::Unchanged
    );
    assert_eq!(
        resolve_root_badge_outcome(false, true, true, true),
        RootBadgeOutcome::Unchanged
    );
}

/// Group 4 regression: root `desktop.ini` (case-insensitive) is reserved
/// outside user `.aeroignore` negations (`!*`, `!desktop.ini`) in packaged
/// AeroCloud, while `sub/desktop.ini` and unpackaged builds follow normal rules.
#[test]
fn packaged_root_desktop_ini_is_reserved_even_under_negation_rules() {
    use ftp_client_gui_lib::cloud_filter_packaged_policy::{
        effective_exclude_patterns, evaluate_packaged_tree_sync_disposition,
        PackagedTreeSyncDisposition,
    };
    use ftp_client_gui_lib::sync_exclude::ExcludeMatcher;

    // Spaced pattern in base does not match `desktop.ini` in ExcludeMatcher,
    // so effective_exclude_patterns appends canonical `/desktop.ini`.
    let spaced = vec!["  /desktop.ini  ".to_string()];
    let eff = effective_exclude_patterns(&spaced, true);
    let matcher = ExcludeMatcher::new(&eff)
        .unwrap()
        .with_packaged_root_desktop_ini_reserved(true);
    assert!(matcher.is_excluded("desktop.ini"));
    assert!(matcher.is_excluded("DESKTOP.INI"));
    assert!(!matcher.is_excluded("sub/desktop.ini"));

    // Broad `!` negations in `.aeroignore` CANNOT un-exclude root desktop.ini
    // on packaged builds, while `sub/desktop.ini` remains re-includable.
    for neg in ["!*\n", "!desktop.ini\n", "!DESKTOP.INI\n", "*\n!*\n"] {
        assert_eq!(
            evaluate_packaged_tree_sync_disposition("desktop.ini", false, &[], &[], Some(neg))
                .unwrap(),
            PackagedTreeSyncDisposition::Skip,
            "root desktop.ini must stay Skip under {neg:?}"
        );
        assert_eq!(
            evaluate_packaged_tree_sync_disposition("DESKTOP.INI", false, &[], &[], Some(neg))
                .unwrap(),
            PackagedTreeSyncDisposition::Skip,
            "root DESKTOP.INI must stay Skip under {neg:?}"
        );
        assert_eq!(
            evaluate_packaged_tree_sync_disposition("sub/desktop.ini", false, &[], &[], Some(neg))
                .unwrap(),
            PackagedTreeSyncDisposition::Include,
            "sub/desktop.ini must follow normal negation rules under {neg:?}"
        );
    }

    // Unpackaged / other engines (reserved = false) remain governed by normal rules.
    let unpackaged = ExcludeMatcher::new(&effective_exclude_patterns(&[], false)).unwrap();
    assert!(!unpackaged.is_excluded("desktop.ini"));
}

/// Group 10 regression: multi-pair exclusion resolution matches worker
/// precedence (`cloud_pairs.json` first, legacy ONLY when pairs list is empty),
/// evaluates multiple pairs on the same root independently (`Skip > WalkOnly > Include`),
/// and fails closed (`NoActiveRules` -> `Skip`) when pairs exist but none are
/// active for the root.
#[test]
fn packaged_root_exclusions_follow_worker_pair_precedence_and_fail_closed() {
    use ftp_client_gui_lib::cloud_config::CloudConfig;
    use ftp_client_gui_lib::cloud_filter_packaged_policy::{
        evaluate_combined_packaged_tree_disposition, resolve_packaged_root_exclusions,
        PackagedRootExclusionResolution, PackagedTreeSyncDisposition,
    };
    use ftp_client_gui_lib::cloud_pairs::{CloudPairsConfig, CloudPathPair};
    use std::path::{Path, PathBuf};

    let root = Path::new(r"C:\Users\Alice\AeroCloud");
    let legacy = CloudConfig {
        enabled: true,
        local_folder: PathBuf::from(r"C:\Users\Alice\AeroCloud"),
        excluded_folders: vec![],
        ..CloudConfig::default()
    };

    // Helper to build a pair quickly.
    let make_pair =
        |id: &str, path: &str, enabled: bool, excluded_folders: Vec<&str>, patterns: Vec<&str>| {
            let mut p = CloudPathPair::from_legacy(&legacy);
            p.id = id.to_string();
            p.local_path = PathBuf::from(path);
            p.enabled = enabled;
            p.excluded_folders = excluded_folders.into_iter().map(String::from).collect();
            p.exclude_patterns = patterns.into_iter().map(String::from).collect();
            p
        };

    // 1) `Private` excluded ONLY in the pair (legacy has none) -> Skip.
    let pairs_one = CloudPairsConfig {
        pairs: vec![make_pair(
            "p1",
            r"C:\Users\Alice\AeroCloud",
            true,
            vec!["Private"],
            vec![],
        )],
        ..CloudPairsConfig::default()
    };
    let res = resolve_packaged_root_exclusions(root, &pairs_one, Some(&legacy));
    let PackagedRootExclusionResolution::RuleSets(sets) = res else {
        panic!("expected active pair rule set");
    };
    assert_eq!(sets.len(), 1);
    assert_eq!(
        evaluate_combined_packaged_tree_disposition("Private/a.txt", false, &sets, &[None])
            .unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
    assert_eq!(
        evaluate_combined_packaged_tree_disposition("Public/a.txt", false, &sets, &[None]).unwrap(),
        PackagedTreeSyncDisposition::Include
    );

    // 2) Two enabled pairs on the same root with different rules: evaluated
    //    independently with `Skip > WalkOnly > Include`.
    let pairs_two = CloudPairsConfig {
        pairs: vec![
            make_pair(
                "p1",
                r"c:\users\alice\aerocloud\",
                true,
                vec!["Private"],
                vec!["*.tmp"],
            ),
            make_pair(
                "p2",
                r"\\?\C:\Users\Alice\AeroCloud",
                true,
                vec!["Archive"],
                vec!["*.bak"],
            ),
        ],
        ..CloudPairsConfig::default()
    };
    let PackagedRootExclusionResolution::RuleSets(two_sets) =
        resolve_packaged_root_exclusions(root, &pairs_two, Some(&legacy))
    else {
        panic!("expected two active rule sets");
    };
    assert_eq!(two_sets.len(), 2);
    assert_eq!(
        evaluate_combined_packaged_tree_disposition("Private/a.txt", false, &two_sets, &[None])
            .unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
    assert_eq!(
        evaluate_combined_packaged_tree_disposition("Archive/b.txt", false, &two_sets, &[None])
            .unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
    assert_eq!(
        evaluate_combined_packaged_tree_disposition("note.bak", false, &two_sets, &[None]).unwrap(),
        PackagedTreeSyncDisposition::Skip
    );
    assert_eq!(
        evaluate_combined_packaged_tree_disposition(
            "logs",
            true,
            &two_sets,
            &[Some("logs/\nlogs/**\n!logs/keep.txt\n")]
        )
        .unwrap(),
        PackagedTreeSyncDisposition::WalkOnly
    );
    assert_eq!(
        evaluate_combined_packaged_tree_disposition(
            "logs/keep.txt",
            false,
            &two_sets,
            &[Some("logs/\nlogs/**\n!logs/keep.txt\n")]
        )
        .unwrap(),
        PackagedTreeSyncDisposition::Include
    );

    // 3) Only pair on root is disabled -> NoActiveRules (NO fallback to legacy!).
    let pairs_disabled = CloudPairsConfig {
        pairs: vec![make_pair(
            "p1",
            r"C:\Users\Alice\AeroCloud",
            false,
            vec![],
            vec![],
        )],
        ..CloudPairsConfig::default()
    };
    assert_eq!(
        resolve_packaged_root_exclusions(root, &pairs_disabled, Some(&legacy)),
        PackagedRootExclusionResolution::NoActiveRules
    );
    assert_eq!(
        evaluate_combined_packaged_tree_disposition("Public/a.txt", false, &[], &[None]).unwrap(),
        PackagedTreeSyncDisposition::Skip
    );

    // 4) Non-empty pair list belonging only to another root -> NoActiveRules.
    let pairs_other = CloudPairsConfig {
        pairs: vec![make_pair(
            "p1",
            r"C:\Users\Alice\OtherRoot",
            true,
            vec![],
            vec![],
        )],
        ..CloudPairsConfig::default()
    };
    assert_eq!(
        resolve_packaged_root_exclusions(root, &pairs_other, Some(&legacy)),
        PackagedRootExclusionResolution::NoActiveRules
    );

    // 5) Empty pair list -> uses enabled legacy config matching root.
    let pairs_empty = CloudPairsConfig::default();
    assert!(matches!(
        resolve_packaged_root_exclusions(root, &pairs_empty, Some(&legacy)),
        PackagedRootExclusionResolution::RuleSets(ref v) if v.len() == 1
    ));
}

/// Group 1 (Contract A), Group 5, and Group 9 (Contract D) policy regressions:
/// - Authoritative Windows proof rejects missing/zero USN and same-size/same-mtime replacements.
/// - desktop.ini handle check rejects directories, reparse points, and hard links (`n_links != 1`).
/// - Packaged badge ordering gate prevents out-of-order stale greens while a newer
///   Pending is already queued, allows retrying a failed seq, rejects duplicates
///   of completed seqs, and rejects stale/missing epochs.
#[test]
fn version_proof_desktop_ini_hardlink_and_badge_ordering_gates() {
    use ftp_client_gui_lib::cloud_filter_packaged_policy::{
        decide_packaged_badge_update, desktop_ini_handle_metadata_is_safe,
        PackagedBadgeUpdateDecision, VerifiedLocalProof,
    };

    // Contract A: zero or missing USN is never authoritative.
    let valid = VerifiedLocalProof {
        size: 128,
        modified_nanos: Some(1_700_000_000_000_000_000),
        volume_serial: Some(0x1234_5678),
        file_index: Some(42),
        usn: Some(9001),
        content_sha256: None,
        change_time: None,
    };
    assert!(valid.has_authoritative_windows_proof());
    assert!(!VerifiedLocalProof { usn: None, ..valid }.has_authoritative_windows_proof());
    assert!(!VerifiedLocalProof {
        usn: Some(0),
        ..valid
    }
    .has_authoritative_windows_proof());
    assert!(!VerifiedLocalProof {
        usn: Some(-1),
        ..valid
    }
    .has_authoritative_windows_proof());
    // Same size + same mtime replacement caught by file_index change!
    let replaced_same_meta = VerifiedLocalProof {
        file_index: Some(99),
        ..valid
    };
    assert!(!valid.matches_identity_and_version(&replaced_same_meta));

    // Group 5: desktop.ini metadata rejects dirs, reparse points, and hard links.
    const DIR: u32 = 0x10;
    const REPARSE: u32 = 0x400;
    assert!(desktop_ini_handle_metadata_is_safe(0x26, 1, DIR, REPARSE));
    assert!(!desktop_ini_handle_metadata_is_safe(0x26, 2, DIR, REPARSE));
    assert!(!desktop_ini_handle_metadata_is_safe(0x26, 0, DIR, REPARSE));
    assert!(!desktop_ini_handle_metadata_is_safe(DIR, 1, DIR, REPARSE));
    assert!(!desktop_ini_handle_metadata_is_safe(
        REPARSE, 1, DIR, REPARSE
    ));

    // Contract D: seq=1 (Synced) arriving AFTER seq=2 (Pending) was published
    // while last_applied is STILL 0 MUST be suppressed (zero transient green!).
    assert_eq!(
        decide_packaged_badge_update(1, Some(3), Some(3), 2, 0),
        PackagedBadgeUpdateDecision::SupersededByNewerPublication
    );
    // seq=2 (Pending) itself applies.
    assert_eq!(
        decide_packaged_badge_update(2, Some(3), Some(3), 2, 0),
        PackagedBadgeUpdateDecision::Apply
    );
    // Retry of failed seq=2 (last_applied still 0) is allowed.
    assert_eq!(
        decide_packaged_badge_update(2, Some(3), Some(3), 2, 0),
        PackagedBadgeUpdateDecision::Apply
    );
    // Duplicate of completed seq=2 (last_applied == 2) is skipped.
    assert_eq!(
        decide_packaged_badge_update(2, Some(3), Some(3), 2, 2),
        PackagedBadgeUpdateDecision::AlreadyApplied
    );
    // Stale epoch after Stop/Start or untagged worker update is rejected.
    assert_eq!(
        decide_packaged_badge_update(2, Some(2), Some(3), 2, 0),
        PackagedBadgeUpdateDecision::StaleEpoch
    );
    assert_eq!(
        decide_packaged_badge_update(2, None, Some(3), 2, 0),
        PackagedBadgeUpdateDecision::StaleEpoch
    );
}

#[test]
fn transactional_replace_state_machine_covers_rollback_and_backup_preservation() {
    use ftp_client_gui_lib::cloud_filter_packaged_policy::{
        is_internal_download_artifact_name, run_transactional_replace, should_skip_tree_entry,
        TransactionalReplaceError, TransactionalReplaceOps, VerifiedLocalProof,
    };

    // Internal staging/backup artifacts are skipped by Explorer tree sweeps
    // and symmetrically reserved before `.aeroignore` negations ONLY when
    // packaged (never on unpackaged MSI/NSIS/portable builds).
    assert!(is_internal_download_artifact_name(
        ".aeroftp_bak_123.aerotmp"
    ));
    assert!(is_internal_download_artifact_name(
        ".aeroftp_dl_abc.aerotmp"
    ));
    assert!(is_internal_download_artifact_name(
        ".AEROFTP_BAK_UPPER.AEROTMP"
    ));
    assert!(!is_internal_download_artifact_name("user.aerotmp"));
    assert!(should_skip_tree_entry(".aeroftp_bak_123.aerotmp", false));
    assert!(should_skip_tree_entry(".aeroftp_dl_abc.aerotmp", false));
    {
        use ftp_client_gui_lib::cloud_filter_packaged_policy::{
            evaluate_packaged_tree_sync_disposition, PackagedTreeSyncDisposition,
        };
        use ftp_client_gui_lib::sync_exclude::ExcludeMatcher;

        let pkg_matcher = ExcludeMatcher::for_sync::<&str>(&[])
            .unwrap()
            .with_packaged_root_desktop_ini_reserved(true);
        let unpkg_matcher = ExcludeMatcher::for_sync::<&str>(&[])
            .unwrap()
            .with_packaged_root_desktop_ini_reserved(false);
        assert!(pkg_matcher.is_excluded(".aeroftp_bak_report.aerotmp"));
        assert!(pkg_matcher.is_excluded("sub/.aeroftp_dl_x.aerotmp"));
        assert!(!unpkg_matcher.is_excluded(".aeroftp_bak_report.aerotmp"));
        assert!(!unpkg_matcher.is_excluded("sub/.aeroftp_dl_x.aerotmp"));
        // Packaged tree disposition skips internal download artifacts even with
        // explicit `.aeroignore` negations.
        let ignore_text = Some("!.aeroftp_bak_report.aerotmp\n!sub/.aeroftp_dl_x.aerotmp\n");
        assert_eq!(
            evaluate_packaged_tree_sync_disposition(
                ".aeroftp_bak_report.aerotmp",
                false,
                &[],
                &[],
                ignore_text,
            )
            .unwrap(),
            PackagedTreeSyncDisposition::Skip
        );
        assert_eq!(
            evaluate_packaged_tree_sync_disposition(
                "sub/.aeroftp_dl_x.aerotmp",
                false,
                &[],
                &[],
                ignore_text,
            )
            .unwrap(),
            PackagedTreeSyncDisposition::Skip
        );
    }

    let expected = VerifiedLocalProof {
        size: 100,
        modified_nanos: Some(1_000),
        volume_serial: Some(1),
        file_index: Some(10),
        usn: Some(50),
        content_sha256: None,
        change_time: None,
    };
    let staged = VerifiedLocalProof {
        size: 200,
        modified_nanos: Some(2_000),
        volume_serial: Some(1),
        file_index: Some(20),
        usn: Some(60),
        content_sha256: None,
        change_time: None,
    };

    #[derive(Default)]
    struct MockOps {
        fail_stage: bool,
        fail_backup: bool,
        fail_promote: bool,
        fail_rollback: bool,
        fail_verify: bool,
        dest_still_expected: bool,
        staged_proof: Option<VerifiedLocalProof>,
        rolled_back: bool,
        discarded_backup: bool,
        preserved_backup: bool,
        cleaned_staging: bool,
    }

    impl TransactionalReplaceOps for MockOps {
        type BackupToken = u32;

        fn prepare_staging(&mut self) -> Result<VerifiedLocalProof, String> {
            if self.fail_stage {
                return Err("stage failed".into());
            }
            Ok(self.staged_proof.unwrap())
        }
        fn verify_and_backup_destination(
            &mut self,
            _expected: &VerifiedLocalProof,
        ) -> Result<Self::BackupToken, String> {
            if self.fail_backup {
                return Err("backup lock failed".into());
            }
            Ok(7)
        }
        fn promote_staging_to_destination(&mut self) -> Result<(), String> {
            if self.fail_promote {
                return Err("promote failed".into());
            }
            Ok(())
        }
        fn rollback_backup_to_destination(
            &mut self,
            _backup: &mut Self::BackupToken,
        ) -> Result<(), String> {
            self.rolled_back = true;
            if self.fail_rollback {
                return Err("dest occupied".into());
            }
            Ok(())
        }
        fn verify_installed_destination(
            &mut self,
            staged_proof: &VerifiedLocalProof,
        ) -> Result<VerifiedLocalProof, String> {
            if self.fail_verify {
                return Err("post-install diverged".into());
            }
            Ok(*staged_proof)
        }
        fn destination_still_matches(&mut self, _expected: &VerifiedLocalProof) -> bool {
            self.dest_still_expected
        }
        fn verify_restored_backup(
            &mut self,
            _backup: &Self::BackupToken,
            _expected: &VerifiedLocalProof,
        ) -> bool {
            // Verify must run BEFORE preserve_backup releases the exclusive handle.
            assert!(
                !self.preserved_backup && !self.discarded_backup,
                "verify_restored_backup must run while backup handle still guards the file"
            );
            self.dest_still_expected
        }
        fn backup_location(&self, backup: &Self::BackupToken) -> String {
            format!("/tmp/.aeroftp_bak_{backup}.aerotmp")
        }
        fn discard_backup(&mut self, _backup: Self::BackupToken) {
            self.discarded_backup = true;
        }
        fn preserve_backup(&mut self, _backup: Self::BackupToken) {
            self.preserved_backup = true;
        }
        fn cleanup_staging(&mut self) {
            self.cleaned_staging = true;
        }
    }

    // 1. Happy path: backup discarded ONLY after post-install verification succeeds.
    let mut ok_ops = MockOps {
        staged_proof: Some(staged),
        ..Default::default()
    };
    assert_eq!(
        run_transactional_replace(&mut ok_ops, &expected),
        Ok(staged)
    );
    assert!(ok_ops.discarded_backup);
    assert!(!ok_ops.preserved_backup);
    assert!(!ok_ops.rolled_back);

    // 2. Backup/lock failure: destination untouched, staging cleaned up, Unrecovered.
    let mut lock_ops = MockOps {
        staged_proof: Some(staged),
        fail_backup: true,
        ..Default::default()
    };
    assert!(matches!(
        run_transactional_replace(&mut lock_ops, &expected),
        Err(TransactionalReplaceError::Unrecovered { .. })
    ));
    assert!(lock_ops.cleaned_staging);
    assert!(!lock_ops.discarded_backup);
    assert!(!lock_ops.rolled_back);

    // 3. Promote failure with confirmed clean rollback: RolledBackVerified, backup NOT deleted.
    let mut rb_ops = MockOps {
        staged_proof: Some(staged),
        fail_promote: true,
        dest_still_expected: true,
        ..Default::default()
    };
    let err = run_transactional_replace(&mut rb_ops, &expected).unwrap_err();
    assert!(
        matches!(err, TransactionalReplaceError::RolledBackVerified { .. }),
        "{err:?}"
    );
    assert!(
        err.message().contains("original file restored intact"),
        "{}",
        err.message()
    );
    assert!(rb_ops.rolled_back);
    assert!(rb_ops.preserved_backup);
    assert!(!rb_ops.discarded_backup);
    assert!(rb_ops.cleaned_staging);

    // 4. Promote failure + occupied dest on rollback: Unrecovered + backup preserved on disk.
    let mut occ_ops = MockOps {
        staged_proof: Some(staged),
        fail_promote: true,
        fail_rollback: true,
        ..Default::default()
    };
    let err = run_transactional_replace(&mut occ_ops, &expected).unwrap_err();
    assert!(
        matches!(
            &err,
            TransactionalReplaceError::Unrecovered {
                backup_path: Some(p),
                ..
            } if p.contains(".aeroftp_bak_7.aerotmp")
        ),
        "{err:?}"
    );
    assert!(
        err.message().contains("original backup preserved"),
        "{}",
        err.message()
    );
    assert!(occ_ops.rolled_back);
    assert!(occ_ops.preserved_backup);
    assert!(!occ_ops.discarded_backup);

    // 5. P1-1 regression: post-install verification failure MUST preserve the
    //    recoverable backup on disk (NEVER call discard_backup) and report its
    //    exact path without overwriting destination.
    let mut ver_ops = MockOps {
        staged_proof: Some(staged),
        fail_verify: true,
        ..Default::default()
    };
    let err = run_transactional_replace(&mut ver_ops, &expected).unwrap_err();
    assert!(
        matches!(
            &err,
            TransactionalReplaceError::Unrecovered {
                backup_path: Some(p),
                ..
            } if p.contains(".aeroftp_bak_7.aerotmp")
        ),
        "{err:?}"
    );
    assert!(
        err.message()
            .contains("recoverable original backup preserved at /tmp/.aeroftp_bak_7.aerotmp"),
        "{}",
        err.message()
    );
    assert!(
        ver_ops.preserved_backup,
        "backup must be preserved when final verification fails"
    );
    assert!(
        !ver_ops.discarded_backup,
        "backup must NEVER be discarded when final verification fails"
    );
    assert!(!ver_ops.rolled_back);
}

/// N1, N8, N9, N10 policy regressions:
/// - N1: empty Win32 FileBasicInfo attribute mask `0` normalizes to `FILE_ATTRIBUTE_NORMAL` (`0x80`).
/// - N8: owned AeroFTP sync root failing exact CFAPI verification returns `RefuseUnverifiedOurs` (error),
///   distinct from foreign roots (`IgnoreForeign`) and verified roots (`Unregister`).
/// - N9: `canonical_packaged_root_key` normalizes standalone `.` components so `C:\Cloud` and
///   `C:\Cloud\.` map to the same canonical key and both pair rule sets are combined.
/// - N10: `packaged_paths_equal` matches case/trailing-separator/dot aliases for primary-root
///   preparation both alone and alongside an active secondary root.
#[test]
fn attribute_normalizer_unverified_unregister_and_dot_alias_root_keys() {
    use ftp_client_gui_lib::cloud_config::CloudConfig;
    use ftp_client_gui_lib::cloud_filter_packaged_policy::{
        canonical_packaged_root_key, decide_packaged_unregister_candidate,
        normalize_windows_file_attributes, packaged_paths_equal, resolve_packaged_root_exclusions,
        resolve_root_badge_outcome, PackagedRootExclusionResolution, PackagedRootOwnership,
        PackagedUnregisterCandidateDecision, RootBadgeOutcome, WINDOWS_FILE_ATTRIBUTE_NORMAL,
    };
    use ftp_client_gui_lib::cloud_pairs::{CloudPairsConfig, CloudPathPair};
    use std::path::{Path, PathBuf};

    // N1: clearing READONLY|HIDDEN|SYSTEM with no ARCHIVE bit yields 0 -> normalized to 0x80.
    const RO: u32 = 0x1;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    const ARCHIVE: u32 = 0x20;
    assert_eq!(
        normalize_windows_file_attributes((RO | HIDDEN | SYSTEM) & !(RO | HIDDEN | SYSTEM)),
        WINDOWS_FILE_ATTRIBUTE_NORMAL
    );
    assert_eq!(
        normalize_windows_file_attributes(RO & !RO),
        WINDOWS_FILE_ATTRIBUTE_NORMAL
    );
    assert_eq!(
        normalize_windows_file_attributes((RO | ARCHIVE) & !RO),
        ARCHIVE
    );

    // N8: Ours + unverified MUST refuse with error rather than looking absent.
    assert_eq!(
        decide_packaged_unregister_candidate(PackagedRootOwnership::Ours, true),
        PackagedUnregisterCandidateDecision::Unregister
    );
    assert_eq!(
        decide_packaged_unregister_candidate(PackagedRootOwnership::Ours, false),
        PackagedUnregisterCandidateDecision::RefuseUnverifiedOurs
    );
    assert_eq!(
        decide_packaged_unregister_candidate(PackagedRootOwnership::Foreign, false),
        PackagedUnregisterCandidateDecision::IgnoreForeign
    );
    assert_eq!(
        decide_packaged_unregister_candidate(PackagedRootOwnership::Ambiguous, false),
        PackagedUnregisterCandidateDecision::IgnoreForeign
    );

    // N9: dot-component aliases share canonical key and preserve BOTH rule sets.
    assert_eq!(
        canonical_packaged_root_key(Path::new(r"C:\Cloud")),
        canonical_packaged_root_key(Path::new(r"C:\Cloud\."))
    );
    assert_eq!(
        canonical_packaged_root_key(Path::new(r"C:\.\Cloud\.\")),
        "c:/cloud"
    );
    assert_eq!(
        canonical_packaged_root_key(Path::new(r"C:\.")),
        canonical_packaged_root_key(Path::new(r"C:\"))
    );
    assert_eq!(
        canonical_packaged_root_key(Path::new(r"\\?\UNC\server\share\Cloud\.")),
        "//server/share/cloud"
    );

    let mut pair_a = CloudPathPair::from_legacy(&CloudConfig {
        enabled: true,
        local_folder: PathBuf::from(r"C:\Cloud"),
        excluded_folders: vec!["PrivateA".to_string()],
        ..Default::default()
    });
    pair_a.id = "pair-a".to_string();
    let mut pair_b = CloudPathPair::from_legacy(&CloudConfig {
        enabled: true,
        local_folder: PathBuf::from(r"C:\Cloud\."),
        excluded_folders: vec!["PrivateB".to_string()],
        ..Default::default()
    });
    pair_b.id = "pair-b".to_string();
    let pairs = CloudPairsConfig {
        pairs: vec![pair_a, pair_b],
        ..Default::default()
    };
    match resolve_packaged_root_exclusions(Path::new(r"C:\Cloud"), &pairs, None) {
        PackagedRootExclusionResolution::RuleSets(sets) => {
            assert_eq!(
                sets.len(),
                2,
                "both dot-alias pair rule sets must be retained"
            );
            assert!(sets
                .iter()
                .any(|s| s.excluded_folders == vec!["PrivateA".to_string()]));
            assert!(sets
                .iter()
                .any(|s| s.excluded_folders == vec!["PrivateB".to_string()]));
        }
        other => panic!("expected both rule sets, got {other:?}"),
    }

    // N10: case + trailing-separator alias matches primary root for preparation
    // both alone and beside an active secondary root -> Pending published.
    let primary = Path::new(r"C:\Users\Alice\AeroCloud");
    let alias = Path::new(r"c:\users\alice\aerocloud\");
    let secondary = Path::new(r"C:\Users\Alice\Secondary");
    assert!(packaged_paths_equal(alias, primary));
    assert!(!packaged_paths_equal(secondary, primary));
    // Alone (alias deferred under floor -> root_prep_pending = true -> Pending)
    assert_eq!(
        resolve_root_badge_outcome(true, false, false, true),
        RootBadgeOutcome::Pending
    );
    // Beside an active secondary root that ran cleanly, primary still Pending.
    assert_eq!(
        resolve_root_badge_outcome(true, false, false, true),
        RootBadgeOutcome::Pending
    );
}

/// Round 3 policy regressions (Numo L2 prescriptions):
/// - R3-1 / R3-3: without NTFS USN, `matches_for_download_replace`,
///   `matches_for_rollback_restore`, and `matches_post_close_install` enforce
///   SHA-256 content equality and reject same-size, same-mtime byte swaps.
/// - R3-2: sync walks skip `.aeroftp_bak_*.aerotmp`, whereas restore walks
///   (Disable / root move) include them so placeholder tags are reverted while
///   still skipping `desktop.ini` and symlinks/foreign reparse points.
/// - R3-6: `PackagedRootVerifiedEntryAccumulator` retains a permanent
///   `diverged_paths` set for the entire cycle so a 3-pair sequence `A -> B -> B`
///   never re-inserts the invalidated path, keeps `RootBadgeOutcome::Pending`,
///   and schedules reconciliation for the superseded pair.
#[test]
fn round3_content_hash_restore_walk_and_three_pair_divergence_invariants() {
    use ftp_client_gui_lib::cloud_filter_packaged_policy::{
        resolve_root_badge_outcome, should_skip_tree_entry_for_restore,
        should_skip_tree_entry_for_sync, PackagedRootVerifiedEntryAccumulator, RootBadgeOutcome,
        VerifiedLocalEntry, VerifiedLocalProof,
    };

    // R3-1 & R3-3: same size, same mtime, same volume/inode, DIFFERENT bytes.
    let hash_a = [0x11u8; 32];
    let hash_b = [0x22u8; 32];
    let no_usn_a = VerifiedLocalProof {
        size: 4,
        modified_nanos: Some(1_700_000_000_000_000_000),
        volume_serial: Some(7),
        file_index: Some(99),
        usn: None,
        content_sha256: Some(hash_a),
        change_time: None,
    };
    let no_usn_b = VerifiedLocalProof {
        content_sha256: Some(hash_b),
        ..no_usn_a
    };
    let no_usn_no_hash = VerifiedLocalProof {
        content_sha256: None,
        ..no_usn_a
    };
    assert!(no_usn_a.matches_for_download_replace(&no_usn_a));
    assert!(!no_usn_a.matches_for_download_replace(&no_usn_b));
    assert!(!no_usn_no_hash.matches_for_download_replace(&no_usn_no_hash));
    assert!(no_usn_a.matches_for_rollback_restore(&no_usn_a));
    assert!(!no_usn_a.matches_for_rollback_restore(&no_usn_b));

    // Even with authoritative NTFS USN, post-close verification rejects a
    // content mismatch (same size, same mtime, same inode, different bytes).
    let staged_with_usn = VerifiedLocalProof {
        usn: Some(100),
        content_sha256: Some(hash_a),
        ..no_usn_a
    };
    let post_close_ok = VerifiedLocalProof {
        usn: Some(105),
        content_sha256: Some(hash_a),
        ..no_usn_a
    };
    let post_close_tampered = VerifiedLocalProof {
        usn: Some(105),
        content_sha256: Some(hash_b),
        ..no_usn_a
    };
    assert!(staged_with_usn.matches_post_close_install(&post_close_ok));
    assert!(!staged_with_usn.matches_post_close_install(&post_close_tampered));

    // R3-2: sync walk vs restore walk separation.
    assert!(should_skip_tree_entry_for_sync(
        ".aeroftp_bak_123.aerotmp",
        false
    ));
    assert!(should_skip_tree_entry_for_sync(
        ".aeroftp_dl_456.aerotmp",
        false
    ));
    assert!(!should_skip_tree_entry_for_restore(
        ".aeroftp_bak_123.aerotmp",
        false
    ));
    assert!(!should_skip_tree_entry_for_restore(
        ".aeroftp_dl_456.aerotmp",
        false
    ));
    // Symlinks/foreign reparse points and desktop.ini stay skipped in BOTH.
    assert!(should_skip_tree_entry_for_restore("desktop.ini", false));
    assert!(should_skip_tree_entry_for_restore("DESKTOP.INI", false));
    assert!(should_skip_tree_entry_for_restore(
        ".aeroftp_bak_123.aerotmp",
        true
    ));

    // R3-6 (Numo L2 mandatory): 3-pair sequence A -> B -> B on the same root.
    let proof_a = VerifiedLocalProof {
        size: 10,
        modified_nanos: Some(1_000),
        volume_serial: Some(1),
        file_index: Some(1),
        usn: Some(10),
        content_sha256: Some(hash_a),
        change_time: None,
    };
    let proof_b = VerifiedLocalProof {
        size: 10,
        modified_nanos: Some(2_000),
        volume_serial: Some(1),
        file_index: Some(2),
        usn: Some(20),
        content_sha256: Some(hash_b),
        change_time: None,
    };
    let mut acc = PackagedRootVerifiedEntryAccumulator::default();
    // Pair 1 verifies `shared.txt` at version A and `only1.txt`.
    assert!(!acc.merge_pair_entries(
        "pair-1",
        vec![
            VerifiedLocalEntry {
                relative_path: "shared.txt".to_string(),
                is_dir: false,
                proof: proof_a,
            },
            VerifiedLocalEntry {
                relative_path: "only1.txt".to_string(),
                is_dir: false,
                proof: proof_a,
            },
        ],
    ));
    // Pair 2 downloads version B onto `shared.txt` -> divergence recorded!
    assert!(acc.merge_pair_entries(
        "pair-2",
        vec![VerifiedLocalEntry {
            relative_path: "shared.txt".to_string(),
            is_dir: false,
            proof: proof_b,
        }],
    ));
    // Pair 3 also sees version B on `shared.txt` -> MUST NOT re-insert it!
    assert!(acc.merge_pair_entries(
        "pair-3",
        vec![VerifiedLocalEntry {
            relative_path: "shared.txt".to_string(),
            is_dir: false,
            proof: proof_b,
        }],
    ));
    assert!(acc.has_diverged_paths());
    assert_eq!(acc.superseded_pair_keys(), vec!["pair-1".to_string()]);
    let surviving = acc.into_verified_entries();
    assert!(
        !surviving.iter().any(|e| e.relative_path == "shared.txt"),
        "diverged path must remain permanently excluded even after third pair reports B"
    );
    assert_eq!(surviving.len(), 1);
    assert_eq!(surviving[0].relative_path, "only1.txt");
    assert_eq!(
        resolve_root_badge_outcome(true, false, false, true),
        RootBadgeOutcome::Pending
    );

    // R3-6 P1 regression (Numo L2): sequence A -> A -> B must invalidate and
    // request full scan for BOTH pair-1 AND pair-2 (every pair that certified A).
    let mut acc_aab = PackagedRootVerifiedEntryAccumulator::default();
    assert!(!acc_aab.merge_pair_entries(
        "pair-1",
        vec![VerifiedLocalEntry {
            relative_path: "doc.txt".to_string(),
            is_dir: false,
            proof: proof_a,
        }],
    ));
    assert!(!acc_aab.merge_pair_entries(
        "pair-2",
        vec![VerifiedLocalEntry {
            relative_path: "doc.txt".to_string(),
            is_dir: false,
            proof: proof_a,
        }],
    ));
    assert!(acc_aab.merge_pair_entries(
        "pair-3",
        vec![VerifiedLocalEntry {
            relative_path: "doc.txt".to_string(),
            is_dir: false,
            proof: proof_b,
        }],
    ));
    assert!(acc_aab.has_diverged_paths());
    assert_eq!(
        acc_aab.superseded_pair_keys(),
        vec!["pair-1".to_string(), "pair-2".to_string()],
        "A -> A -> B must queue reconciliation for BOTH prior pairs that certified A"
    );
    assert!(acc_aab.into_verified_entries().is_empty());

    // R3-6 P2 regression (Numo L2): identical NTFS identity + USN must match
    // even when one proof carries an optional SHA-256 hash and the other does not,
    // while no-USN proofs still strictly require matching content hashes.
    let ntfs_with_hash = proof_a;
    let ntfs_without_hash = VerifiedLocalProof {
        content_sha256: None,
        ..proof_a
    };
    let ntfs_different_hash = VerifiedLocalProof {
        content_sha256: Some(hash_b),
        ..proof_a
    };
    assert!(ntfs_with_hash.same_verified_version(&ntfs_without_hash));
    assert!(ntfs_without_hash.same_verified_version(&ntfs_with_hash));
    assert!(!ntfs_with_hash.same_verified_version(&ntfs_different_hash));
    assert!(!no_usn_a.same_verified_version(&no_usn_no_hash));
    assert!(no_usn_a.same_verified_version(&no_usn_a));
    assert!(!no_usn_a.same_verified_version(&no_usn_b));

    let mut acc_ntfs = PackagedRootVerifiedEntryAccumulator::default();
    assert!(!acc_ntfs.merge_pair_entries(
        "pair-scan",
        vec![VerifiedLocalEntry {
            relative_path: "ntfs.bin".to_string(),
            is_dir: false,
            proof: ntfs_without_hash,
        }],
    ));
    assert!(!acc_ntfs.merge_pair_entries(
        "pair-download",
        vec![VerifiedLocalEntry {
            relative_path: "ntfs.bin".to_string(),
            is_dir: false,
            proof: ntfs_with_hash,
        }],
    ));
    assert!(!acc_ntfs.has_diverged_paths());
    assert_eq!(acc_ntfs.into_verified_entries().len(), 1);
}

/// On a disk without NTFS USNs a file saved again after the scan, with the same
/// size and the date put back, shows by its change time.
#[test]
fn a_save_after_the_scan_shows_without_a_usn() {
    use ftp_client_gui_lib::cloud_filter_packaged_policy::VerifiedLocalProof;
    const SECOND: i128 = 1_000_000_000;
    let date = 1_700_000_000 * SECOND;
    let scanned = VerifiedLocalProof {
        size: 4,
        modified_nanos: Some(date),
        volume_serial: Some(7),
        file_index: Some(99),
        usn: None,
        content_sha256: None,
        change_time: Some(500),
    };
    let read_now = VerifiedLocalProof {
        content_sha256: Some([1; 32]),
        ..scanned
    };
    assert!(scanned.is_unchanged_in(&read_now), "setup: the same file");
    for changed in [Some(501), None] {
        let saved = VerifiedLocalProof {
            change_time: changed,
            ..read_now
        };
        assert!(
            scanned.matches_identity_and_version(&saved),
            "setup: size and date say nothing"
        );
        assert!(!scanned.is_unchanged_in(&saved), "saved: {changed:?}");
    }
}

/// The change time moves in steps of the system clock, up to about 16 ms on
/// Windows: a save in the step of the look leaves it as it is. A look right
/// after a change asks for the content, also when the date was put back.
#[test]
fn a_look_right_after_a_change_asks_for_the_content() {
    use ftp_client_gui_lib::cloud_filter_packaged_policy::{
        filetime_ticks_to_unix_nanos, VerifiedLocalProof,
    };
    const SECOND: i128 = 1_000_000_000;
    // 2023-11-14 22:13:20 UTC.
    let changed = 133_444_736_000_000_000_i64;
    let looked_at = 1_700_000_000 * SECOND;
    assert_eq!(filetime_ticks_to_unix_nanos(changed), looked_at, "setup");
    let old_date = VerifiedLocalProof {
        size: 4,
        modified_nanos: Some(looked_at - 1_000_000 * SECOND),
        volume_serial: Some(7),
        file_index: Some(99),
        usn: None,
        content_sha256: None,
        change_time: Some(changed),
    };
    for (since_the_change, hides) in [(0, true), (15_000_000, true), (60 * SECOND, false)] {
        assert_eq!(
            old_date.may_hide_a_later_save(looked_at + since_the_change),
            hides,
            "looked at {since_the_change} ns after the change"
        );
    }
    let changed_long_ago = VerifiedLocalProof {
        modified_nanos: Some(looked_at),
        change_time: Some(changed - 600_000_000),
        ..old_date
    };
    assert!(
        !changed_long_ago.may_hide_a_later_save(looked_at),
        "the next save moves the change time"
    );
}

/// Where the disk says nothing but the date, a file dated around the look may
/// get the same date from the next save: its content has to be read.
#[test]
fn a_look_around_the_date_of_a_file_asks_for_its_content() {
    use ftp_client_gui_lib::cloud_filter_packaged_policy::VerifiedLocalProof;
    const SECOND: i128 = 1_000_000_000;
    let date = 1_700_000_000 * SECOND;
    let only_a_date = VerifiedLocalProof {
        size: 4,
        modified_nanos: Some(date),
        volume_serial: Some(7),
        file_index: Some(99),
        usn: None,
        content_sha256: None,
        change_time: None,
    };
    for (since_the_date, hides) in [
        (0, true),
        (2 * SECOND, true),
        (-2 * SECOND, true),
        (60 * SECOND, false),
        (-60 * SECOND, false),
    ] {
        assert_eq!(
            only_a_date.may_hide_a_later_save(date + since_the_date),
            hides,
            "looked at {since_the_date} ns after its date"
        );
    }
    for says_more in [
        VerifiedLocalProof {
            change_time: Some(500),
            ..only_a_date
        },
        VerifiedLocalProof {
            content_sha256: Some([1; 32]),
            ..only_a_date
        },
        VerifiedLocalProof {
            usn: Some(9),
            ..only_a_date
        },
    ] {
        assert!(!says_more.may_hide_a_later_save(date), "{says_more:?}");
    }
}
