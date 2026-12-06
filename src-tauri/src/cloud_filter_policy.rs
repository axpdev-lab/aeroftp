//! Pure policy and ownership decisions for the Windows Cloud Filter sync-root
//! integration (tracker #237). Cross-platform and free of `windows`-crate types
//! so the unit tests run on every CI runner; `cloud_filter_badge.rs` casts the
//! plain values to the `windows` API types on Windows.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/// Provider name written into the registration and matched on legacy roots.
pub const PROVIDER_NAME: &str = "AeroCloud";
/// Provider version written into the registration and matched on legacy roots.
pub const PROVIDER_VERSION: &str = "2.0";
/// Fixed provider GUID for new registrations, as `GUID::from_u128` input.
pub const PROVIDER_ID_U128: u128 = 0x9E1F4A2C_7B3D_4E5F_8A6B_1C2D3E4F5A6B;
/// Identity blob stored in the registration and read back through
/// `CF_SYNC_ROOT_INFO_STANDARD` to recognize our own roots.
pub const SYNC_ROOT_IDENTITY: &[u8] = b"aeroftp-aerocloud-sync-root-v1\0";

/// `CF_POPULATION_POLICY_ALWAYS_FULL` (0x3). Population policy for a
/// badge-only root: the platform documents `PARTIAL` (0x0) as unsupported for
/// this case, and `FULL` (0x2) without a connected provider is what produced
/// the inaccessible-folder defect.
pub const POPULATION_POLICY_ALWAYS_FULL: u16 = 0x3;

/// `CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT` (2).
pub const REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION: i32 = 0x2;
/// `CF_REGISTER_FLAG_UPDATE` (1).
pub const REGISTER_FLAG_UPDATE: i32 = 0x1;

/// Population policy for a badge-only root (see [`POPULATION_POLICY_ALWAYS_FULL`]).
pub fn badge_only_population_policy() -> u16 {
    POPULATION_POLICY_ALWAYS_FULL
}

/// Register flags: never populate on demand, and update an existing root.
pub fn badge_only_register_flags(existing: bool) -> i32 {
    let mut flags = REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION;
    if existing {
        flags |= REGISTER_FLAG_UPDATE;
    }
    flags
}

/// Legacy 4.2.x roots are ours when provider name and version both match.
pub fn legacy_owner_matches(provider_name: &str, provider_version: &str) -> bool {
    provider_name == PROVIDER_NAME && provider_version == PROVIDER_VERSION
}

/// New roots are ours when the stored identity matches byte for byte.
pub fn identity_matches(identity: &[u8]) -> bool {
    identity == SYNC_ROOT_IDENTITY
}

/// `CfGetSyncRootInfoByPath` can return an ancestor root: the path is the
/// root itself only when its own file id equals the queried root's file id.
pub fn path_is_the_root_itself(queried_root_file_id: i64, path_file_id: i64) -> bool {
    queried_root_file_id != 0 && queried_root_file_id == path_file_id
}

/// Resolved identity of a directory: (volume serial number, file index).
/// On a case-insensitive volume two spellings of the same directory resolve
/// to the same identity, regardless of path casing.
pub type DirIdentity = (u32, i64);

/// Verdict when a heal candidate is matched against an excluded (live) path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusionVerdict {
    /// Exact path spelling or resolved identity match: never deregister.
    Excluded,
    /// Both identities resolved and differ: a different directory.
    Distinct,
    /// Identity resolution failed on either side: the candidate may be the
    /// live root under a different spelling; keep it for a retry.
    Inconclusive,
}

/// Match a heal candidate against an excluded live path. The exact path
/// comparison stays the fast path; otherwise the resolved identities
/// (volume + file index) decide. Never compare case-folded path strings:
/// on Windows `C:\Cloud` and `c:\Cloud` are the same directory.
pub fn exclusion_verdict(
    exact_match: bool,
    candidate: Option<DirIdentity>,
    excluded: Option<DirIdentity>,
) -> ExclusionVerdict {
    if exact_match {
        return ExclusionVerdict::Excluded;
    }
    match (candidate, excluded) {
        (Some(c), Some(e)) if c == e => ExclusionVerdict::Excluded,
        (Some(_), Some(_)) => ExclusionVerdict::Distinct,
        _ => ExclusionVerdict::Inconclusive,
    }
}

/// Action for one heal candidate entry, decided from facts only (never from a
/// case-folded path string).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealAction {
    /// Confirmed absent on its recorded volume (or never persisted): no sync
    /// root can exist at the path and it cannot be the live root. Drop it
    /// from the sidecar, no API call.
    Drop,
    /// Volume mismatch (drive letter reused by another volume) or volume
    /// unverifiable while absent: keep the entry in the sidecar, no API call,
    /// no cleanup on the currently mounted volume.
    Keep,
    /// The path exists (and the recorded volume verified when present): the
    /// normal exclusion + Cloud Filter API path with the ownership guard.
    Api,
}

/// Volume GUID to persist for a keep path (e.g. the live root):
/// 1. the currently mounted volume when resolvable;
/// 2. else the GUID resolved for that path during the heal pass (the entry
///    that went Api with a verified volume);
/// 3. else the recorded GUID, only when every persisted record of that path
///    carries the same one; with differing records each one is already kept
///    by its own retry path, and `None` is safe.
///
/// A known GUID is never overwritten with `None` by a failed lookup, and a
/// GUID from a different-volume record of the same path is never copied over.
pub fn keep_volume_guid(
    current: Option<&str>,
    resolved_in_pass: Option<&str>,
    recorded_for_path: &[Option<&str>],
) -> Option<String> {
    if let Some(c) = current {
        return Some(c.to_string());
    }
    if let Some(r) = resolved_in_pass {
        return Some(r.to_string());
    }
    let mut iter = recorded_for_path.iter().flatten();
    match iter.next() {
        Some(g) if iter.all(|other| other == g) => Some(g.to_string()),
        _ => None,
    }
}

/// Whether a heal candidate that reached the exclusion/API stage stays in the
/// sidecar for a retry. A persisted entry with an unknown volume is NEVER
/// dropped by the heal, whatever the API answered: a removal of an owned root
/// on the volume mounted now, an API miss, and an exclusion all say nothing
/// about the original volume, which can never be verified. Synthetic
/// candidates (never persisted) and entries with a recorded volume keep the
/// previous behavior and can leave the sidecar.
pub fn retain_after_api(recorded: Option<&str>, persisted: bool) -> bool {
    persisted && recorded.is_none()
}

/// Decide the heal action for one candidate:
/// - `exists`: the path's own metadata resolved (a metadata check that does
///   not follow reparse points; an uncertain metadata error counts as
///   exists, so the candidate still reaches the API);
/// - `parent_ok`: the parent is an accessible directory (meaningful when
///   absent);
/// - `recorded`: the volume GUID persisted with the entry, if any (the GUID
///   is independent of the drive letter);
/// - `current`: the volume GUID currently mounted at the path (exists) or at
///   its parent (absent);
/// - `persisted`: whether the entry comes from the sidecar.
pub fn heal_entry_action(
    exists: bool,
    parent_ok: bool,
    recorded: Option<&str>,
    current: Option<&str>,
    persisted: bool,
) -> HealAction {
    match (recorded, current) {
        // Same volume as at registration.
        (Some(r), Some(c)) if r == c => {
            if exists {
                HealAction::Api
            } else if parent_ok {
                HealAction::Drop
            } else {
                HealAction::Keep
            }
        }
        // Both volumes known but different: the drive letter was reused by
        // another volume. Never clean up on the mounted volume; keep the
        // record so the orphan is healed when the original volume returns.
        (Some(_), Some(_)) => HealAction::Keep,
        // A recorded volume that cannot be verified right now (SUBST or
        // network-mapped letter, resolution error): keep the record, never
        // probe or drop on an unverified volume.
        (Some(_), None) => HealAction::Keep,
        // Volume unknown (no record, or resolution failed).
        _ => {
            if !persisted {
                // Synthetic candidate (config/default folder, never
                // registered): absent with an accessible parent drops
                // silently, so a never-created default folder does not warn
                // at every bootstrap.
                if !exists && parent_ok {
                    HealAction::Drop
                } else if !exists {
                    HealAction::Keep
                } else {
                    HealAction::Api
                }
            } else if exists {
                // Legacy sidecar entry without a recorded volume: the path
                // exists, probe it through the API with the ownership guard.
                HealAction::Api
            } else {
                // Absent, volume unknown: keep for a retry.
                HealAction::Keep
            }
        }
    }
}

/// Parse the variable-length `SyncRootIdentity` out of a raw
/// `CF_SYNC_ROOT_STANDARD_INFO` buffer. `len_offset`/`identity_offset` come
/// from `offset_of!` on the Windows side; the layout is fixed by the C API.
///
/// A truncated header, a returned length past the buffer, or an identity
/// longer than `max_identity` are all errors: a malformed blob must never
/// become an empty (legacy) identity that could authorize an unregister.
pub fn parse_sync_root_identity(
    buf: &[u8],
    returned: u32,
    len_offset: usize,
    identity_offset: usize,
    max_identity: u32,
) -> Result<Vec<u8>, String> {
    let returned = returned as usize;
    if returned > buf.len() {
        return Err(format!(
            "returned length {} exceeds buffer {}",
            returned,
            buf.len()
        ));
    }
    if returned < len_offset + 4 || returned < identity_offset {
        return Err("truncated CF_SYNC_ROOT_STANDARD_INFO header".to_string());
    }
    let identity_len = u32::from_le_bytes(buf[len_offset..len_offset + 4].try_into().unwrap());
    if identity_len > max_identity {
        return Err(format!(
            "identity length {} exceeds max {}",
            identity_len, max_identity
        ));
    }
    if returned < identity_offset + identity_len as usize {
        return Err("truncated sync root identity".to_string());
    }
    Ok(buf[identity_offset..identity_offset + identity_len as usize].to_vec())
}

/// Whether `disable_aerocloud` may reset the config after a heal attempt.
/// Only `Ok(_)` allows the reset: on `Err` the sidecar may not have been
/// written, and resetting would lose the last persisted reference to a root
/// whose deregistration failed, making a retry impossible. `Ok(failed)` with
/// a non-empty list is fine: the failed roots were persisted for a retry.
pub fn disable_may_reset_after_heal(heal: &Result<Vec<std::path::PathBuf>, String>) -> bool {
    heal.is_ok()
}

/// Who owns the sync root found at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootOwnership {
    /// Identity or legacy name+version match: ours.
    Ours,
    /// The root exists but belongs to another provider: never touch.
    Foreign,
    /// The lookup failed or the data is ambiguous: never touch.
    Ambiguous,
}

pub fn classify_root(
    provider_name: Option<&str>,
    provider_version: Option<&str>,
    identity: &[u8],
) -> RootOwnership {
    if identity_matches(identity) {
        return RootOwnership::Ours;
    }
    match (provider_name, provider_version) {
        (Some(name), Some(version))
            if legacy_owner_matches(name, version) && identity.is_empty() =>
        {
            RootOwnership::Ours
        }
        (Some(_), Some(_)) => RootOwnership::Foreign,
        _ => RootOwnership::Ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_only_population_is_always_full() {
        assert_eq!(badge_only_population_policy(), 0x3);
    }

    #[test]
    fn register_flags_disable_on_demand_and_update_only_when_existing() {
        let fresh = badge_only_register_flags(false);
        assert!(fresh & REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION != 0);
        assert!(fresh & REGISTER_FLAG_UPDATE == 0);
        let existing = badge_only_register_flags(true);
        assert!(existing & REGISTER_FLAG_UPDATE != 0);
    }

    #[test]
    fn legacy_roots_match_name_and_version_only() {
        assert!(legacy_owner_matches("AeroCloud", "2.0"));
        assert!(!legacy_owner_matches("AeroCloud", "2.1"));
        assert!(!legacy_owner_matches("OneDrive", "2.0"));
    }

    #[test]
    fn identity_match_marks_our_roots() {
        assert!(identity_matches(SYNC_ROOT_IDENTITY));
        assert!(!identity_matches(b"other\0"));
        assert!(!identity_matches(b""));
    }

    #[test]
    fn classify_prefers_identity_then_legacy_then_foreign() {
        assert_eq!(
            classify_root(Some("AeroCloud"), Some("2.0"), SYNC_ROOT_IDENTITY),
            RootOwnership::Ours
        );
        assert_eq!(
            classify_root(Some("AeroCloud"), Some("2.0"), b""),
            RootOwnership::Ours
        );
        assert_eq!(
            classify_root(Some("OneDrive"), Some("2.0"), b""),
            RootOwnership::Foreign
        );
        assert_eq!(
            classify_root(Some("AeroCloud"), Some("2.0"), b"foreign-identity\0"),
            RootOwnership::Foreign
        );
        assert_eq!(classify_root(None, None, b""), RootOwnership::Ambiguous);
    }

    #[test]
    fn path_is_root_only_when_file_ids_match() {
        assert!(path_is_the_root_itself(42, 42));
        assert!(!path_is_the_root_itself(42, 43));
        assert!(!path_is_the_root_itself(0, 0));
    }

    #[test]
    fn exclusion_exact_path_is_the_fast_path() {
        // Exact spelling matches even when identities could not be resolved.
        assert_eq!(
            exclusion_verdict(true, None, None),
            ExclusionVerdict::Excluded
        );
    }

    #[test]
    fn exclusion_same_directory_different_spelling_is_excluded() {
        // C:\Cloud vs c:\Cloud: exact match fails, but the resolved identity
        // (volume + file index) is the same, so the live root stays excluded.
        assert_eq!(
            exclusion_verdict(false, Some((7, 42)), Some((7, 42))),
            ExclusionVerdict::Excluded
        );
    }

    #[test]
    fn exclusion_distinct_directory_stays_eligible() {
        assert_eq!(
            exclusion_verdict(false, Some((7, 43)), Some((7, 42))),
            ExclusionVerdict::Distinct
        );
        // Same file index on another volume is a different directory.
        assert_eq!(
            exclusion_verdict(false, Some((8, 42)), Some((7, 42))),
            ExclusionVerdict::Distinct
        );
    }

    #[test]
    fn exclusion_inconclusive_when_identity_unresolved_keeps_candidate() {
        assert_eq!(
            exclusion_verdict(false, None, Some((7, 42))),
            ExclusionVerdict::Inconclusive
        );
        assert_eq!(
            exclusion_verdict(false, Some((7, 42)), None),
            ExclusionVerdict::Inconclusive
        );
        assert_eq!(
            exclusion_verdict(false, None, None),
            ExclusionVerdict::Inconclusive
        );
    }

    #[test]
    fn heal_action_table_covers_absence_and_drive_letter_reuse() {
        let vol_a = "\\\\?\\Volume{A}\\";
        let vol_b = "\\\\?\\Volume{B}\\";
        // Absent on the recorded volume, parent accessible -> Drop.
        assert_eq!(
            heal_entry_action(false, true, Some(vol_a), Some(vol_a), true),
            HealAction::Drop
        );
        // Absent, drive letter reused by another volume -> Keep, no cleanup
        // on the mounted volume.
        assert_eq!(
            heal_entry_action(false, true, Some(vol_a), Some(vol_b), true),
            HealAction::Keep
        );
        // Absent, volume unknown (legacy entry) -> Keep for a retry.
        assert_eq!(
            heal_entry_action(false, true, None, Some(vol_b), true),
            HealAction::Keep
        );
        // Absent, missing parent (unmounted volume) -> Keep.
        assert_eq!(
            heal_entry_action(false, false, Some(vol_a), Some(vol_a), true),
            HealAction::Keep
        );
        // Exists on the reused letter -> Keep (never probe the wrong volume).
        assert_eq!(
            heal_entry_action(true, true, Some(vol_a), Some(vol_b), true),
            HealAction::Keep
        );
        // Recorded volume but the current one cannot be resolved (SUBST or
        // mapped letter, resolution error) -> Keep, exists or not.
        assert_eq!(
            heal_entry_action(true, true, Some(vol_a), None, true),
            HealAction::Keep
        );
        assert_eq!(
            heal_entry_action(false, true, Some(vol_a), None, true),
            HealAction::Keep
        );
        // Exists on the recorded volume -> normal API path.
        assert_eq!(
            heal_entry_action(true, true, Some(vol_a), Some(vol_a), true),
            HealAction::Api
        );
        // Exists, no recorded volume (legacy entry) -> API path.
        assert_eq!(
            heal_entry_action(true, true, None, None, true),
            HealAction::Api
        );
        // Synthetic (not persisted): absent with accessible parent -> Drop
        // silently; absent with missing parent -> Keep; exists -> API.
        assert_eq!(
            heal_entry_action(false, true, None, None, false),
            HealAction::Drop
        );
        assert_eq!(
            heal_entry_action(false, false, None, None, false),
            HealAction::Keep
        );
        assert_eq!(
            heal_entry_action(true, true, None, None, false),
            HealAction::Api
        );
    }

    #[test]
    fn keep_entry_keeps_the_recorded_volume_when_current_resolution_fails() {
        let vol_a = "\\\\?\\Volume{A}\\";
        let vol_b = "\\\\?\\Volume{B}\\";
        let vol_c = "\\\\?\\Volume{C}\\";
        // wLUR sequence: the persisted entry resolved to A during the pass,
        // the keep-path lookup now fails (None), and the saved sidecar must
        // still carry A even with a differing B record for the same path.
        assert_eq!(
            keep_volume_guid(None, Some(vol_a), &[Some(vol_b), Some(vol_a)]).as_deref(),
            Some(vol_a)
        );
        // Differing records, no pass resolution: None (each record is kept
        // by its own retry path).
        assert_eq!(
            keep_volume_guid(None, None, &[Some(vol_a), Some(vol_b)]),
            None
        );
        // All records agree on the GUID: that GUID.
        assert_eq!(
            keep_volume_guid(None, None, &[Some(vol_a), Some(vol_a)]).as_deref(),
            Some(vol_a)
        );
        assert_eq!(
            keep_volume_guid(None, None, &[Some(vol_a)]).as_deref(),
            Some(vol_a)
        );
        // A current resolution always wins.
        assert_eq!(
            keep_volume_guid(Some(vol_c), None, &[]).as_deref(),
            Some(vol_c)
        );
        assert_eq!(keep_volume_guid(None, None, &[]), None);
    }

    #[test]
    fn unknown_volume_entry_survives_an_api_miss() {
        let vol_a = "\\\\?\\Volume{A}\\";
        // CodeRabbit case: persisted entry with unknown volume, path exists
        // on the volume mounted now -> API path, and an API miss retains it.
        assert_eq!(
            heal_entry_action(true, true, None, Some("\\\\?\\Volume{B}\\"), true),
            HealAction::Api
        );
        // API miss and exclusion both retain a persisted unknown-volume
        // entry: the volume mounted now says nothing about the original one.
        assert!(retain_after_api(None, true));
        // Synthetic candidate (never persisted): no sidecar growth at every
        // bootstrap.
        assert!(!retain_after_api(None, false));
        // Verified volume: unchanged behavior, the record can go.
        assert!(!retain_after_api(Some(vol_a), true));
    }

    #[test]
    fn unknown_volume_entry_survives_a_removal_on_another_volume() {
        // rnlC follow-up: the drive letter is reused by another volume and
        // the API removal of its owned root succeeds. The persisted
        // unknown-volume record is still retained: an action on the mounted
        // volume cannot establish that a root on the original volume is
        // absent, and the original volume can never be verified.
        assert!(retain_after_api(None, true));
        // An entry with a recorded GUID is dropped as today.
        assert!(!retain_after_api(Some("\\\\?\\Volume{A}\\"), true));
    }

    // Synthetic layout: u32 length at offset 0, identity bytes at offset 8.
    const LEN_OFF: usize = 0;
    const ID_OFF: usize = 8;

    fn standard_buf(returned: usize, identity: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; returned.max(ID_OFF + identity.len())];
        buf[LEN_OFF..LEN_OFF + 4].copy_from_slice(&(identity.len() as u32).to_le_bytes());
        buf[ID_OFF..ID_OFF + identity.len()].copy_from_slice(identity);
        buf
    }

    #[test]
    fn parse_identity_valid_with_empty_identity_is_legacy_ok() {
        // A valid read with a zero-length identity is a legacy root: it must
        // parse as an empty identity, which classify_root treats as legacy.
        let buf = standard_buf(ID_OFF, b"");
        let identity =
            parse_sync_root_identity(&buf, ID_OFF as u32, LEN_OFF, ID_OFF, 64 * 1024).unwrap();
        assert!(identity.is_empty());
        assert_eq!(
            classify_root(Some("AeroCloud"), Some("2.0"), &identity),
            RootOwnership::Ours
        );
    }

    #[test]
    fn parse_identity_valid_blob_round_trips() {
        let buf = standard_buf(ID_OFF + SYNC_ROOT_IDENTITY.len(), SYNC_ROOT_IDENTITY);
        let identity = parse_sync_root_identity(
            &buf,
            (ID_OFF + SYNC_ROOT_IDENTITY.len()) as u32,
            LEN_OFF,
            ID_OFF,
            64 * 1024,
        )
        .unwrap();
        assert_eq!(identity, SYNC_ROOT_IDENTITY);
    }

    #[test]
    fn disable_resets_only_when_heal_did_not_fail() {
        // Ok with nothing failed: reset allowed.
        assert!(disable_may_reset_after_heal(&Ok(Vec::new())));
        // Ok with failed roots: they were persisted, reset allowed.
        assert!(disable_may_reset_after_heal(&Ok(vec![
            std::path::PathBuf::from("C:\\Failed")
        ])));
        // Err: sidecar maybe not written, the root reference could be lost:
        // the reset must not happen.
        assert!(!disable_may_reset_after_heal(&Err(
            "write failed".to_string()
        )));
    }

    #[test]
    fn parse_identity_truncated_cannot_authorize_unregister() {
        // Declared length runs past the returned bytes: hard error, never an
        // empty identity.
        let mut buf = standard_buf(ID_OFF + 4, b"abcd");
        buf[LEN_OFF..LEN_OFF + 4].copy_from_slice(&16u32.to_le_bytes());
        let err = parse_sync_root_identity(&buf, (ID_OFF + 4) as u32, LEN_OFF, ID_OFF, 64 * 1024)
            .unwrap_err();
        assert!(err.contains("truncated"), "{err}");
        // Returned length past the buffer is an error too.
        assert!(
            parse_sync_root_identity(&buf, (buf.len() + 1) as u32, LEN_OFF, ID_OFF, 64 * 1024)
                .is_err()
        );
        // Oversized identity is an error.
        let mut buf2 = standard_buf(ID_OFF + 4, b"abcd");
        buf2[LEN_OFF..LEN_OFF + 4].copy_from_slice(&(128 * 1024u32).to_le_bytes());
        assert!(
            parse_sync_root_identity(&buf2, (ID_OFF + 4) as u32, LEN_OFF, ID_OFF, 64 * 1024)
                .is_err()
        );
    }
}
