// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Generic GUI bridge commands for every bridge source.
//!
//! Originally only the 12 expansion sources were dispatched here while
//! rclone / WinSCP / FileZilla kept their own dedicated `*_config` Tauri
//! commands. APPENDIX-BRIDGE-CONVERGENCE folds those three onto this same
//! generic path: WinSCP/FileZilla dispatch like any other source, and
//! rclone is handled natively in `import_bridge_config`/`export_bridge_config`
//! because it carries per-profile OAuth/Jotta tokens (#214) that the generic
//! `Value` cannot transport. The design still mirrors the CLI's
//! `cmd_import_bridge` / `cmd_export_bridge` so GUI and CLI never diverge.
//! Per-source protocol filtering, the export file format and the secret
//! policy all come from `bridge_shared` (single source of truth).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

use crate::bridge_import_scan;
use crate::bridge_shared::{
    bridge_export_format, bridge_import_filter, bridge_secret_policy, bridge_supported_protocols,
};
use crate::credential_store::CredentialStore;
use crate::{
    aws_credentials_import, cyberduck_import, dreamweaver_import, duplicacy_import,
    filezilla_import, kopia_import, lftp_import, mc_import, mobaxterm_import, putty_import,
    rclone_import, restic_import, s3cmd_import, ssh_config_import, winscp_import,
};

// Test fixture for `inject_rclone_crypt_export_options`: while armed, every
// vault read inside it first moves the active account to this id, so a read
// that followed the active account instead of the captured one picks up
// that account's secrets.
#[cfg(test)]
thread_local! {
    static CRYPT_EXPORT_ACTIVE_SWITCH: std::cell::Cell<Option<i64>> =
        const { std::cell::Cell::new(None) };
}

/// Arm the crypt-export fixture: vault reads switch the active account to
/// `user_id` first. The returned guard disarms it on drop, so a panicking
/// assert cannot leave it armed for the next test on the same thread.
#[cfg(test)]
pub(crate) fn arm_crypt_export_active_switch(user_id: i64) -> CryptExportSwitchGuard {
    CRYPT_EXPORT_ACTIVE_SWITCH.with(|c| c.set(Some(user_id)));
    CryptExportSwitchGuard
}

#[cfg(test)]
pub(crate) struct CryptExportSwitchGuard;

#[cfg(test)]
impl Drop for CryptExportSwitchGuard {
    fn drop(&mut self) {
        CRYPT_EXPORT_ACTIVE_SWITCH.with(|c| c.set(None));
    }
}

fn known(source: &str) -> Result<(), String> {
    if bridge_supported_protocols(source).is_empty() {
        return Err(format!("unknown bridge source: {source}"));
    }
    Ok(())
}

/// Default config path for a generic bridge source (mirrors the CLI's
/// `default_*_config_path` dispatch). `Ok(None)` means "no conventional
/// path on this OS, ask the user to browse".
#[tauri::command]
pub async fn detect_bridge_config(source: String) -> Result<Option<String>, String> {
    known(&source)?;
    let p = match source.as_str() {
        "aws" => aws_credentials_import::default_aws_credentials_config_path(),
        "ssh" => ssh_config_import::default_ssh_config_path(),
        "mc" => mc_import::default_mc_config_path(),
        "cyberduck" => cyberduck_import::default_cyberduck_config_path(),
        "s3cmd" => s3cmd_import::default_s3cmd_config_path(),
        "lftp" => lftp_import::default_lftp_config_path(),
        "putty" => putty_import::default_putty_config_path(),
        "mobaxterm" => mobaxterm_import::default_mobaxterm_config_path(),
        "dreamweaver" => dreamweaver_import::default_dreamweaver_config_path(),
        "kopia" => kopia_import::default_kopia_config_path(),
        "duplicacy" => duplicacy_import::default_duplicacy_config_path(),
        "restic" => restic_import::default_restic_config_path(),
        "rclone" => rclone_import::default_rclone_config_path(),
        "winscp" => winscp_import::default_winscp_config_path(),
        "filezilla" => filezilla_import::default_filezilla_config_path(),
        other => return Err(format!("unknown bridge source: {other}")),
    };
    Ok(p.map(|p| p.display().to_string()))
}

/// UI metadata for a generic bridge source: protocol filter, file
/// picker hints and the secret-recovery policy class.
#[tauri::command]
pub async fn bridge_source_meta(source: String) -> Result<Value, String> {
    known(&source)?;
    let (filter_name, exts) = bridge_import_filter(&source);
    let (export_ext, export_label) = bridge_export_format(&source).unwrap_or(("txt", ""));
    Ok(json!({
        "source": source,
        "supportedProtocols": bridge_supported_protocols(&source),
        "importFilterName": filter_name,
        "importExtensions": exts,
        "exportExt": export_ext,
        "exportLabel": export_label,
        "secretPolicy": bridge_secret_policy(&source),
        // Why a profile this source cannot carry is left out, for the
        // protocols where "not supported" would mislead.
        "exportRefusals": crate::bridge_shared::bridge_export_refusals(&source)
            .iter()
            .map(|(protocol, reason)| (protocol.to_string(), Value::from(*reason)))
            .collect::<serde_json::Map<String, Value>>(),
    }))
}

/// Content + filename sniffer for a dropped profile file. Returns the
/// candidate bridge source ids, most-specific first. Pure and cheap: it
/// only looks at the lowercased file name and a bounded text head, never
/// the secrets. Legacy ids (filezilla / rclone / winscp) are included so
/// the frontend can route them to their dedicated panels; the frontend
/// owns the id -> descriptor mapping (bridgeSources.ts), so this stays a
/// thin classifier and does not duplicate metadata.
fn identify_sources(file_name: &str, head: &str) -> Vec<&'static str> {
    let name = file_name.to_ascii_lowercase();
    let h = head; // case-sensitive markers kept where the format is
    let hl = head.to_ascii_lowercase();
    let mut hits: Vec<&'static str> = Vec::new();
    let push = |id: &'static str, hits: &mut Vec<&'static str>| {
        if !hits.contains(&id) {
            hits.push(id);
        }
    };

    // Strong, format-unique markers first.
    if h.contains("<FileZilla3") || (hl.contains("<servers") && name.contains("sitemanager")) {
        push("filezilla", &mut hits);
    }
    if name.ends_with(".ste") || (hl.contains("<site") && hl.contains("<remoteinfo")) {
        push("dreamweaver", &mut hits);
    }
    if name.ends_with(".duck")
        || (hl.contains("<plist") && hl.contains("protocol") && hl.contains("hostname"))
    {
        push("cyberduck", &mut hits);
    }
    if name.ends_with(".reg") && h.contains("SimonTatham\\PuTTY\\Sessions") {
        push("putty", &mut hits);
    }
    if hl.contains("restic_repository") {
        push("restic", &mut hits);
    }
    if (name == "rclone.conf" || name.ends_with("rclone.conf"))
        || (hl.contains("type = ") && hl.contains('[') && hl.contains(']'))
    {
        push("rclone", &mut hits);
    }
    if name.contains("winscp") || hl.contains("[sessions\\") || hl.contains("[configuration]") {
        push("winscp", &mut hits);
    }
    // INI credential families. aws and s3cmd both use [default] + a key;
    // disambiguate on their unique keys but keep both when ambiguous.
    if hl.contains("aws_access_key_id") {
        push("aws", &mut hits);
    }
    if name.contains("s3cfg")
        || (hl.contains("access_key") && hl.contains("secret_key") && hl.contains("host_base"))
    {
        push("s3cmd", &mut hits);
    }
    if (name == "config" && hl.contains("host ") && hl.contains("hostname"))
        || (hl.contains("\nhost ") && hl.contains("hostname "))
    {
        push("ssh", &mut hits);
    }
    if hl.contains("[bookmarks") && hl.contains("mobaxterm") {
        push("mobaxterm", &mut hits);
    }
    if name.ends_with(".rc") || (hl.contains("bookmark ") && hl.contains("set ")) {
        push("lftp", &mut hits);
    }
    // JSON families: mc / kopia / duplicacy.
    if hl.contains("\"aliases\"") || (hl.contains("\"url\"") && hl.contains("\"accesskey\"")) {
        push("mc", &mut hits);
    }
    if hl.contains("\"storage\"") && hl.contains("\"type\"") && hl.contains("\"hostname\"") {
        push("kopia", &mut hits);
    }
    if hl.contains("\"storage_backend\"") || hl.contains("\"snapshot_id\"") {
        push("duplicacy", &mut hits);
    }
    hits
}

/// Identify which bridge source a dropped profile file belongs to so the
/// UI can route a drag-and-drop straight to that source's import form
/// without the user picking from the list. Same path validation as
/// `import_bridge_config` (traversal reject + canonicalize + regular
/// file + 10 MB cap). Never returns file contents: profile files carry
/// credentials, so only the file name and the candidate ids are exposed;
/// the redacted preview happens later in `import_bridge_config`.
#[tauri::command]
pub async fn bridge_identify(file_path: String) -> Result<Value, String> {
    let path = Path::new(&file_path);
    if path.to_string_lossy().contains("..") {
        return Err("Invalid path: directory traversal not allowed".to_string());
    }
    let canonical = path
        .canonicalize()
        .map_err(|_| "File not found or inaccessible".to_string())?;
    let metadata =
        std::fs::metadata(&canonical).map_err(|_| "Cannot read file metadata".to_string())?;
    if !metadata.is_file() {
        return Err("Not a regular file".to_string());
    }
    if metadata.len() > 10 * 1024 * 1024 {
        return Err("File too large (max 10 MB)".to_string());
    }

    let file_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    // Read a bounded head only; enough for every format's markers and
    // cheap. Binary/garbled files just yield zero candidates.
    let bytes = std::fs::read(&canonical).map_err(|_| "Cannot read file".to_string())?;
    let head_len = bytes.len().min(64 * 1024);
    let head = String::from_utf8_lossy(&bytes[..head_len]);

    let candidates = identify_sources(&file_name, &head);
    Ok(json!({
        "fileName": file_name,
        "candidates": candidates,
    }))
}

/// Dispatch the typed `import_<src>` and collapse the result to the
/// shared camelCase JSON shape (servers / skipped / sourcePath /
/// totalRemotes), identical to the CLI's `cmd_import_bridge`.
fn to_v<T: serde::Serialize>(r: Result<T, String>) -> Result<Value, String> {
    r.and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
}

fn dispatch_import(source: &str, path: &Path) -> Result<Value, String> {
    match source {
        "aws" => to_v(aws_credentials_import::import_aws_credentials(path)),
        "ssh" => to_v(ssh_config_import::import_ssh_config(path)),
        "mc" => to_v(mc_import::import_mc(path)),
        "cyberduck" => to_v(cyberduck_import::import_cyberduck(path)),
        "s3cmd" => to_v(s3cmd_import::import_s3cmd(path)),
        "lftp" => to_v(lftp_import::import_lftp(path)),
        "putty" => to_v(putty_import::import_putty(path)),
        "mobaxterm" => to_v(mobaxterm_import::import_mobaxterm(path)),
        "dreamweaver" => to_v(dreamweaver_import::import_dreamweaver(path)),
        "kopia" => to_v(kopia_import::import_kopia(path)),
        "duplicacy" => to_v(duplicacy_import::import_duplicacy(path)),
        "restic" => to_v(restic_import::import_restic(path)),
        "winscp" => to_v(winscp_import::import_winscp(path)),
        "filezilla" => to_v(filezilla_import::import_filezilla(path)),
        // rclone is intercepted in import_bridge_config (it needs the
        // CredentialStore for its #214 per-profile OAuth/Jotta tokens) and
        // never reaches this pure dispatcher.
        other => Err(format!("unknown import source: {other}")),
    }
}

/// Persist rclone's per-profile OAuth/Jotta tokens (#214) into the vault with
/// the same keys the saved-server reconnect path expects
/// (`oauth_<slug>_<id>`, `jottacloud_refresh_<id>`), for `user`, the account
/// the import began in (see [`import_bridge_config`]). No-op when the vault is
/// locked; the server-credential loop in `import_bridge_config` already
/// surfaces that case to the caller. Each write is recorded in `scan` before
/// it happens ([`bridge_import_scan`]), so a scan never confirmed takes it
/// back; a write that cannot be recorded is not made. Returns what to tell of
/// each profile: a secret not stored, or the note of a Proton session stored,
/// said only once it is.
fn store_rclone_provider_secrets(
    store: Option<&CredentialStore>,
    result: &rclone_import::RcloneImportResult,
    user: Option<i64>,
    scan: Option<&bridge_import_scan::Scan>,
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    // Recorded for the profile the write is for: its key may not end with
    // the id as it is (an OAuth token's lowercases it).
    let record = |profile: &str, key: &str, kind: bridge_import_scan::Kind, value: &str| match scan
    {
        Some(scan) => scan.record_for(profile, key, kind, value),
        None => Ok(()),
    };
    // Writes go to the account captured before the scan, never to whichever
    // account is active when the write runs. With no account captured, the
    // legacy-only sentinel writes the shared vault only.
    let write_user = user.unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT);
    // Use the store the caller captured at scan start, never a fresh
    // from_cache(): a vault that unlocks mid-parse must not receive writes
    // from a scan that started while it was locked.
    let store = match store {
        Some(s) => s,
        None => {
            return result
                .secrets_in_server_order()
                .into_iter()
                .map(|(id, _)| {
                    (
                        id.clone(),
                        "the vault is locked, so its sign-in was not stored".to_string(),
                    )
                })
                .collect();
        }
    };
    let protocol_by_id: HashMap<&str, String> = result
        .servers
        .iter()
        .map(|s| {
            (
                s.id.as_str(),
                s.protocol.clone().unwrap_or_default().to_lowercase(),
            )
        })
        .collect();
    for (profile_id, secrets) in result.secrets_in_server_order() {
        let protocol = match protocol_by_id.get(profile_id.as_str()) {
            Some(p) => p,
            None => continue,
        };
        if let Some(ref oauth_json) = secrets.oauth {
            if let Some(slug) = crate::oauth_vault_slug_for_protocol(protocol) {
                // MUV-4: dual-write into vault + the importing account's partition.
                let key = crate::providers::oauth2::oauth_token_key(slug, profile_id);
                if let Err(e) = record(
                    profile_id,
                    &key,
                    bridge_import_scan::Kind::Secret,
                    oauth_json,
                )
                .and_then(|()| {
                    crate::user_partitions::store_credential_for_user_typed_dual(
                        store, write_user, &key, "oauth", oauth_json,
                    )
                }) {
                    log::warn!("rclone bridge: oauth token store failed for {profile_id}: {e}");
                    failures.push((
                        profile_id.clone(),
                        format!("its OAuth token was not stored: {e}"),
                    ));
                }
            }
        }
        if let Some(ref jotta_json) = secrets.jotta_refresh {
            if protocol == "jottacloud" {
                let key = format!("jottacloud_refresh_{}", profile_id);
                if let Err(e) = record(
                    profile_id,
                    &key,
                    bridge_import_scan::Kind::Secret,
                    jotta_json,
                )
                .and_then(|()| {
                    crate::user_partitions::store_credential_for_user_typed_dual(
                        store,
                        write_user,
                        &key,
                        "jottacloud_refresh",
                        jotta_json,
                    )
                }) {
                    log::warn!("rclone bridge: jotta token store failed for {profile_id}: {e}");
                    failures.push((
                        profile_id.clone(),
                        format!("its Jottacloud token was not stored: {e}"),
                    ));
                }
            }
        }
        // The cached session of an rclone `protondrive` remote, restored for
        // the importing account as an `.aeroftp` import restores one: never
        // into an account while another on this device may hold it, since a
        // sign-out here would revoke it there. Said to be shared with rclone
        // only once it is stored.
        #[cfg(feature = "proton-native")]
        if let Some(ref session_json) = secrets.proton_native_session {
            if protocol == "proton" {
                use crate::providers::proton_native::vault;
                match vault::session_uid(session_json).and_then(|uid| {
                    if let Some(scan) = scan {
                        scan.record_for(
                            profile_id,
                            &vault::session_key(Some(profile_id)),
                            bridge_import_scan::Kind::ProtonSession,
                            &uid,
                        )
                        .map_err(crate::providers::ProviderError::Other)?;
                    }
                    vault::import_session_blocking(
                        vault::SessionOwner::for_user(user),
                        profile_id,
                        session_json,
                    )
                }) {
                    Ok(true) => failures.push((
                        profile_id.clone(),
                        rclone_import::RCLONE_SESSION_SHARED.into(),
                    )),
                    Ok(false) => failures.push((profile_id.clone(), vault::IMPORT_WITHHELD.into())),
                    Err(e) => {
                        log::warn!(
                            "rclone bridge: proton session store failed for {profile_id}: {e}"
                        );
                        failures.push((
                            profile_id.clone(),
                            format!("its Proton session was not stored: {e}"),
                        ));
                    }
                }
            }
        }
        // #128-D: recover the BYO OAuth app client_id/secret into the
        // per-provider vault singletons so a fresh device can refresh the
        // imported token. Store only when the singleton is not already set, so
        // importing a config never clobbers an app the user already configured.
        if let Some(cred_key) = rclone_oauth_client_cred_key(protocol) {
            // The app is shared by every profile of the provider: what this
            // scan fills is taken back only when none of its profiles of the
            // provider is saved.
            let mut holders: Vec<String> = protocol_by_id
                .iter()
                .filter(|(_, other)| rclone_oauth_client_cred_key(other) == Some(cred_key))
                .map(|(id, _)| id.to_string())
                .collect();
            holders.sort();
            match crate::fill_oauth_app_recorded(
                store,
                cred_key,
                secrets.oauth_client_id.as_deref(),
                secrets.oauth_client_secret.as_deref(),
                |key, value, fills| match scan {
                    Some(scan) if fills => scan.record_app(&holders, key, value),
                    Some(scan) => scan.share_app(&holders, key, value),
                    None => Ok(()),
                },
            ) {
                Ok(false) => {}
                Ok(true) => failures.push((
                    profile_id.clone(),
                    "another OAuth app of this provider stays stored, so it may need a new sign-in"
                        .to_string(),
                )),
                Err(e) => {
                    log::warn!("rclone bridge: OAuth app for {cred_key} not stored: {e}");
                    failures.push((
                        profile_id.clone(),
                        format!("its OAuth app was not stored: {e}"),
                    ));
                }
            }
        }
    }
    failures
}

/// Moves the rclone-crypt secrets an older import left in a profile's
/// `options` (`rcloneCryptPassword` / `rcloneCryptPassword2`, in clear: written
/// there by `aeroftp-cli import rclone --apply`, which never created a binding)
/// into the vault and an `aeroCryptOverlay` binding that records them as clear.
///
/// Nothing is lost on the way: the work happens on a copy, every secret is
/// written and read back, and only when all of them read back does the copy,
/// without the secrets in its options, replace the profile. On any failure the
/// profile is left exactly as it was and the error says so. `Ok(false)` when
/// there is nothing to move, so a second run does nothing; a profile that
/// already has a binding is left alone. An empty password is refused, not
/// moved: a binding without a password would stop the CLI from opening a
/// profile it opened before, and the overlay cannot open without one anyway.
pub fn migrate_legacy_rclone_crypt_options(
    profile: &mut Value,
    mut store_secret: impl FnMut(&str, &str) -> Result<(), String>,
    read_secret: impl Fn(&str) -> Option<String>,
) -> Result<bool, String> {
    let password = profile
        .pointer("/options/rcloneCryptPassword")
        .and_then(Value::as_str);
    let legacy = profile
        .pointer("/options/rcloneCryptEnabled")
        .and_then(Value::as_bool)
        == Some(true)
        && password.is_some();
    let bound = profile
        .get("aeroCryptOverlay")
        .map(|b| !b.is_null())
        .unwrap_or(false);
    if !legacy || bound {
        return Ok(false);
    }
    if password == Some("") {
        return Err(
            "its rclone-crypt password is empty, so no overlay was bound and the \
                    profile keeps its options; enter the password in the profile's crypt \
                    settings"
                .to_string(),
        );
    }
    let mut migrated = profile.clone();
    materialize_imported_crypt_overlay(&mut migrated, |key, secret| {
        store_secret(key, secret)?;
        match read_secret(key) {
            Some(back) if back == secret => Ok(()),
            _ => Err(format!(
                "{key} did not read back as written; the profile keeps its rclone-crypt options"
            )),
        }
    })?;
    *profile = migrated;
    Ok(true)
}

/// Runs [`migrate_legacy_rclone_crypt_options`] over a list of profiles and
/// returns the ones it moved, plus a note for each it could not move. The list
/// itself is not changed: the caller re-reads it and applies the moves with
/// [`merge_migrated_crypt_profiles`], so a save made by another writer while
/// the vault writes ran is not lost.
pub fn migrate_legacy_rclone_crypt_profiles(
    profiles: &[Value],
    mut store_secret: impl FnMut(&str, &str) -> Result<(), String>,
    read_secret: impl Fn(&str) -> Option<String>,
) -> (Vec<Value>, Vec<String>) {
    let mut moved = Vec::new();
    let mut failed = Vec::new();
    for profile in profiles {
        let mut candidate = profile.clone();
        match migrate_legacy_rclone_crypt_options(&mut candidate, &mut store_secret, &read_secret) {
            Ok(true) => moved.push(candidate),
            Ok(false) => {}
            Err(e) => {
                let name = profile.get("name").and_then(Value::as_str).unwrap_or("?");
                failed.push(format!(
                    "rclone-crypt options of profile '{name}' not moved: {e}"
                ));
            }
        }
    }
    (moved, failed)
}

/// Applies the moves [`migrate_legacy_rclone_crypt_profiles`] made to a fresh
/// read of the list: for each moved profile still there by id and still
/// without a binding, it takes the binding and the stored-secret flags and
/// drops the secrets from the options, leaving every other field as it is
/// now. Returns how many it applied.
pub fn merge_migrated_crypt_profiles(current: &mut [Value], moved: &[Value]) -> usize {
    let mut applied = 0;
    for migrated in moved {
        let Some(id) = migrated.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(profile) = current
            .iter_mut()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
        else {
            continue;
        };
        if profile
            .get("aeroCryptOverlay")
            .map(|b| !b.is_null())
            .unwrap_or(false)
        {
            continue; // bound meanwhile: leave that choice alone
        }
        for field in [
            "aeroCryptOverlay",
            "hasStoredAeroCryptPassword",
            "hasStoredAeroCryptSalt",
        ] {
            if let Some(value) = migrated.get(field) {
                profile[field] = value.clone();
            }
        }
        if let Some(options) = profile.get_mut("options").and_then(Value::as_object_mut) {
            options.remove("rcloneCryptPassword");
            options.remove("rcloneCryptPassword2");
        }
        applied += 1;
    }
    applied
}

/// The load-time move of the rclone-crypt secrets an older import left in
/// profile options, for the GUI and the CLI loader alike. The secrets go to the
/// vault from `profiles`, the snapshot the loader read; then `update_stored`
/// re-reads the stored list, applies the moves ([`merge_migrated_crypt_profiles`])
/// and writes it only when one applied, in one step (the loaders pass
/// `update_server_profiles_for`, one transaction), returning the stored list
/// and whether it wrote. `profiles` becomes that stored list, written or not:
/// when nothing applied (bound or removed meanwhile) the snapshot is stale,
/// and a later save from it would undo the other writer's change. Returns a
/// note for each profile not moved and for a save that failed.
pub fn migrate_legacy_rclone_crypt_on_load(
    profiles: &mut Vec<Value>,
    store_secret: impl FnMut(&str, &str) -> Result<(), String>,
    read_secret: impl Fn(&str) -> Option<String>,
    update_stored: impl FnOnce(&dyn Fn(&mut Vec<Value>) -> bool) -> Result<(Vec<Value>, bool), String>,
) -> Vec<String> {
    let (moved, mut notes) =
        migrate_legacy_rclone_crypt_profiles(profiles, store_secret, read_secret);
    if moved.is_empty() {
        return notes;
    }
    let apply = |current: &mut Vec<Value>| merge_migrated_crypt_profiles(current, &moved) > 0;
    match update_stored(&apply) {
        Ok((stored, _written)) => *profiles = stored,
        Err(e) => notes.push(format!(
            "the profiles whose rclone-crypt options moved to the vault were not saved, so \
             they keep their options and the move runs again on the next load: {e}"
        )),
    }
    notes
}

/// Issue #230: an imported Filen CLI API key lives in the vault under
/// `filen_api_key_<id>`, never in the saved profile's options, which reach the
/// renderer and the profile store; the one-time startup migration does not run
/// again, so the import moves it. The key leaves the options either way, and
/// `hasStoredFilenApiKey` is set only once `store_secret` succeeded. The GUI
/// import and `import rclone --apply` both call this, so neither can keep it.
pub fn move_imported_filen_api_key(
    server: &mut Value,
    mut store_secret: impl FnMut(&str, &str) -> Result<(), String>,
) -> Result<(), String> {
    let Some(key) = server
        .get_mut("options")
        .and_then(|o| o.as_object_mut())
        .and_then(|o| o.remove("filen_api_key"))
    else {
        return Ok(());
    };
    let key = zeroize::Zeroizing::new(key.as_str().map(str::trim).unwrap_or("").to_string());
    let id = server
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if key.is_empty() {
        return Ok(());
    }
    // Already out of the options: dropped without a word, it was lost.
    if id.is_empty() {
        return Err("the imported profile has no id to store it under".to_string());
    }
    store_secret(&format!("filen_api_key_{id}"), &key)?;
    server["hasStoredFilenApiKey"] = Value::Bool(true);
    Ok(())
}

fn take_imported_aws_session_token(server: &mut Value) -> Option<zeroize::Zeroizing<String>> {
    let token = server
        .get_mut("options")
        .and_then(|o| o.as_object_mut())
        .and_then(|o| o.remove("sessionToken"))?;
    let token = zeroize::Zeroizing::new(token.as_str().map(str::trim).unwrap_or("").to_string());
    (!token.is_empty()).then_some(token)
}

/// Turn the legacy import options into the binding used by Quick Connect and
/// My Servers. Secrets leave the options before the preview crosses IPC.
pub fn materialize_imported_crypt_overlay(
    server: &mut Value,
    mut store_secret: impl FnMut(&str, &str) -> Result<(), String>,
) -> Result<(), String> {
    if server
        .pointer("/options/rcloneCryptEnabled")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Ok(());
    }
    let id = server
        .get("id")
        .and_then(Value::as_str)
        .ok_or("Imported Crypt profile has no id")?
        .to_string();
    let scope = server
        .get("initialPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let opts = server
        .get_mut("options")
        .and_then(Value::as_object_mut)
        .ok_or("Imported Crypt profile has no options")?;
    let password = zeroize::Zeroizing::new(
        opts.remove("rcloneCryptPassword")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
    );
    let salt = zeroize::Zeroizing::new(
        opts.remove("rcloneCryptPassword2")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
    );
    // No password2 is meaningful: it selects rclone's built-in default salt.
    //
    // The importer hands over values it has already revealed, so they are
    // stored as they are and the binding records them as clear. Without that
    // record every reader guessed from the value's shape, and a salt rclone
    // generated (22 URL-safe base64 characters) was revealed a second time at
    // unlock, came back empty, and the overlay derived its key from rclone's
    // default salt: every name and file read as noise, with no error.
    if !password.is_empty() {
        store_secret(&format!("aerocrypt_overlay_pw_{id}"), &password)?;
    }
    if !salt.is_empty() {
        store_secret(&format!("aerocrypt_overlay_salt_{id}"), &salt)?;
    }
    let binding = json!({
        "enabled": true, "kind": "rclone-crypt", "remoteScope": scope,
        "filenameEncryption": opts.get("rcloneCryptFilenameEncryption").and_then(Value::as_str).unwrap_or("standard"),
        "directoryNameEncryption": opts.get("rcloneCryptDirectoryNameEncryption").and_then(Value::as_bool).unwrap_or(true),
        "withHeader": false,
        "passwordForm": crate::rclone_crypt::CryptSecretForm::Clear.as_str(),
        "saltForm": crate::rclone_crypt::CryptSecretForm::Clear.as_str()
    });
    server["aeroCryptOverlay"] = binding;
    server["hasStoredAeroCryptPassword"] = Value::Bool(!password.is_empty());
    server["hasStoredAeroCryptSalt"] = Value::Bool(!salt.is_empty());
    Ok(())
}

/// `entry` with its start folder (`initialPath`, `options.initial_path`) and,
/// when its overlay is exported, its rclone-crypt scope filled with the
/// profile's user name, as the connect opens them
/// (`bridge_shared::export_start_folder`). Done here, once, for every source:
/// a writer that copied the stored path wrote a literal `{username}` folder
/// into its file. An `Err` is the reason the profile is skipped. The CLI
/// export fills its profiles with it too (`collect_export_scaffold`).
pub fn with_filled_start_folders(entry: &Value) -> Result<Value, String> {
    let username = entry
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let fill = |value: &mut Value| -> Result<(), String> {
        if let Some(path) = value.as_str() {
            *value = Value::String(crate::bridge_shared::export_start_folder(path, &username)?);
        }
        Ok(())
    };
    let mut entry = entry.clone();
    if let Some(path) = entry.get_mut("initialPath") {
        fill(path)?;
    }
    if let Some(options) = entry.get_mut("options").filter(|o| o.is_object()) {
        let crypt_enabled =
            options.get("rcloneCryptEnabled").and_then(|v| v.as_bool()) == Some(true);
        if let Some(path) = options.get_mut("initial_path") {
            fill(path)?;
        }
        if crypt_enabled {
            if let Some(scope) = options.get_mut("rcloneCryptOverlayScope") {
                fill(scope)?;
            }
        }
    }
    // An enabled rclone-crypt overlay's scope becomes the exported crypt
    // remote's folder (`inject_rclone_crypt_export_options`).
    if let Some(overlay) = entry.get_mut("aeroCryptOverlay").filter(|o| {
        o.get("enabled").and_then(|v| v.as_bool()) == Some(true)
            && o.get("kind").and_then(|v| v.as_str()) == Some("rclone-crypt")
    }) {
        if let Some(scope) = overlay.get_mut("remoteScope") {
            fill(scope)?;
        }
    }
    Ok(entry)
}

/// `entry` without the private `__aeroftp_*` options. Only the backend writes
/// them, from the vault, when credentials are exported (`inject_rclone_*`): a
/// caller that sends them would otherwise get its own token and app keys
/// written into a file that reports no credentials (Codex review, 2026-11-06).
fn without_private_export_options(entry: &Value) -> Value {
    let mut entry = entry.clone();
    if let Some(options) = entry.get_mut("options").and_then(|o| o.as_object_mut()) {
        options.retain(|key, _| !key.starts_with("__aeroftp_"));
    }
    entry
}

/// Write one bridge-import secret scoped to `user_id` when captured. Private
/// tokens (`private_token_type`, including `aws_session_token_*` and
/// `filen_api_key_*`) use the explicitly typed private-token writer so a
/// secondary account writes strictly into its own partition row without ever
/// touching the legacy owner's shared vault fallback. Verified imported Filen
/// API keys are stamped as explicit account-owned writes so alignment on a
/// shared profile id never drops them as legacy copies.
pub(crate) fn store_bridge_import_secret_for_user(
    store: &CredentialStore,
    user_id: Option<i64>,
    key: &str,
    secret: &str,
) -> Result<(), String> {
    // Snapshot every slot BEFORE writing anything. A dual write can fail
    // HALFWAY (vault written, partition mirror refused, or vice versa), and a
    // snapshot READ that fails must abort the write entirely: treating an
    // unreadable prior value as absent would let the rollback delete a shared
    // vault entry that belongs to the legacy owner.
    match user_id {
        Some(uid) => {
            let prior = crate::user_partitions::snapshot_credential_for_user(store, uid, key)?;
            let result = store_bridge_import_secret_for_user_inner(store, user_id, key, secret);
            match result {
                Ok(()) => Ok(()),
                Err(write_err) => {
                    // Restore each slot to its exact prior value, or delete only
                    // the slot that was previously absent; a slot changed by
                    // someone else in between is left alone. A recovery that
                    // itself fails is reported alongside the write error, not
                    // discarded: a silently skipped rollback leaves the new
                    // secret in the shared vault.
                    let kind = crate::user_partitions::private_token_type(key);
                    match crate::user_partitions::restore_credential_for_user(
                        store, uid, key, kind, secret, &prior,
                    ) {
                        Ok(()) => Err(write_err),
                        Err(recovery_err) => {
                            Err(format!("{write_err}; recovery also failed: {recovery_err}"))
                        }
                    }
                }
            }
        }
        None => {
            // Confirmed legacy-only caller: if an account has become active
            // since the scan confirmed legacy-only, refuse instead of writing
            // into that account (the inner write must never re-resolve the
            // active account on its own). Read without running the legacy
            // migration: a scan that began before any account existed must
            // not have one created underneath it mid-write.
            let active = crate::user_partitions::open_or_init_cli()
                .and_then(|conn| crate::user_partitions::get_active_user(&conn))?;
            if active.is_some() {
                return Err(crate::user_partitions::ACCOUNT_CHANGED.to_string());
            }
            // Legacy-only caller: the shared vault is the only slot. A read
            // error other than "absent" aborts before any write.
            let prior = match store.get(key) {
                Ok(v) if !v.is_empty() => Some(v),
                Ok(_) => None,
                Err(crate::credential_store::CredentialError::NotFound(_)) => None,
                Err(e) => {
                    return Err(format!("Read prior bridge import secret from vault: {e}"));
                }
            };
            let result = store_bridge_import_secret_for_user_inner(store, user_id, key, secret);
            if result.is_err() {
                // Restore only if the vault still holds the value this call
                // wrote: a value written by someone else in between stays.
                let now = store.get(key).ok().filter(|v| !v.is_empty());
                if now.as_deref() == Some(secret) {
                    match prior {
                        Some(prev) => {
                            let _ = store.store(key, &prev);
                        }
                        None => {
                            let _ = store.delete(key);
                        }
                    }
                }
            }
            result
        }
    }
}

fn store_bridge_import_secret_for_user_inner(
    store: &CredentialStore,
    user_id: Option<i64>,
    key: &str,
    secret: &str,
) -> Result<(), String> {
    if let Some(kind) = crate::user_partitions::private_token_type(key) {
        return match user_id {
            Some(uid) if kind == "filen_api_key" => {
                crate::user_partitions::store_signed_in_credential_for_user_typed_dual(
                    store, uid, key, kind, secret,
                )
            }
            Some(uid) => crate::user_partitions::store_credential_for_user_typed_dual(
                store, uid, key, kind, secret,
            ),
            // Confirmed legacy-only (the wrapper refused an active account):
            // the shared vault is the token's only home, never a re-resolved
            // active account's partition.
            None => crate::user_partitions::store_vault_without_account(store, key, secret),
        };
    }
    match user_id {
        Some(uid) => {
            crate::user_partitions::store_credential_for_user_dual(store, uid, key, secret)
        }
        // Same legacy-only rule as the token branch above.
        None => crate::user_partitions::store_vault_without_account(store, key, secret),
    }
}

/// The delete mirror of [`store_bridge_import_secret_for_user`]: removes the
/// entry from the same place(s) the write put it, so a rolled-back half of a
/// credential pair never lingers in the vault. Per-profile STS tokens are
/// partition-private, everything else deletes vault + partition mirror.
pub(crate) fn delete_bridge_import_secret_for_user(
    store: &CredentialStore,
    user_id: Option<i64>,
    key: &str,
) -> Result<(), String> {
    match user_id {
        Some(uid) if crate::user_partitions::private_token_type(key).is_some() => {
            crate::user_partitions::delete_imported_credential_for_user(store, uid, key)
        }
        _ => crate::user_partitions::delete_credential_dual_as(store, user_id, key),
    }
}

/// Import profiles from a third-party config file. Validates the path
/// (traversal reject + canonicalize + regular-file + 10 MB cap),
/// upgrades any recovered secret into the AES-256-GCM vault and returns
/// credential-redacted profiles, exactly like `import_rclone_config`.
#[tauri::command]
pub async fn import_bridge_config(
    source: String,
    file_path: String,
    keep_relaxed: Option<Vec<crate::profile_security::KeptRelaxation>>,
) -> Result<Value, String> {
    known(&source)?;

    let path = Path::new(&file_path);
    if path.to_string_lossy().contains("..") {
        return Err("Invalid path: directory traversal not allowed".to_string());
    }
    let canonical = path
        .canonicalize()
        .map_err(|_| "File not found or inaccessible".to_string())?;
    let metadata =
        std::fs::metadata(&canonical).map_err(|_| "Cannot read file metadata".to_string())?;
    if !metadata.is_file() {
        return Err("Not a regular file".to_string());
    }
    if metadata.len() > 10 * 1024 * 1024 {
        return Err("File too large (max 10 MB)".to_string());
    }

    // rclone carries per-profile OAuth/Jotta tokens (#214) in a
    // `#[serde(skip)]` field that a generic `Value` cannot transport, so we
    // import it natively here and persist those tokens before serialising the
    // server list back into the shared post-processing below.
    // One account for every secret of the scan, read once before the first
    // write: a write may wait for a vault or a session lock, and an account
    // switched to meanwhile (in this window or another process) must receive
    // none of them. The response names it, for the window to refuse a confirm
    // in another account. An account that cannot be read refuses the scan: a
    // preview naming no account would be confirmed in whichever is active
    // then, its profiles without the secrets the scan could not store.
    let user = crate::user_partitions::active_user_for_save()
        .map_err(|e| format!("Active account lookup failed: {e}"))?;
    let store = CredentialStore::from_cache();
    // What an earlier scan wrote and no window confirmed (one closed by a
    // crash or a quit) goes before this one begins.
    if let Some(store) = &store {
        bridge_import_scan::settle_abandoned(store);
    }
    let rclone = if source == "rclone" {
        Some(rclone_import::import_rclone(&canonical).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let value = match &rclone {
        Some(result) => serde_json::to_value(result).map_err(|e| e.to_string())?,
        None => dispatch_import(&source, &canonical)?,
    };
    // Every secret the scan stores is recorded first, so the profiles it was
    // stored for take it back if the window never saves them.
    let scan = match &store {
        Some(store) => Some(bridge_import_scan::Scan::begin(
            store,
            user,
            imported_profile_ids(&value),
        )?),
        None => None,
    };
    let mut secret_failures: Vec<(String, String)> = Vec::new();
    if let Some(result) = &rclone {
        secret_failures =
            store_rclone_provider_secrets(store.as_ref(), result, user, scan.as_ref());
    }
    let mut write = |key: &str, secret: &str| -> Result<(), String> {
        let store = store.as_ref().ok_or("the credential vault is locked")?;
        if let Some(scan) = &scan {
            scan.record(key, bridge_import_scan::Kind::Secret, secret)?;
        }
        store_bridge_import_secret_for_user(store, user, key, secret)
    };
    let mut delete = |key: &str| -> Result<(), String> {
        let store = store.as_ref().ok_or("the credential vault is locked")?;
        delete_bridge_import_secret_for_user(store, user, key)
    };
    let vault: Option<VaultWrite<'_>> = if store.is_some() {
        Some(&mut write)
    } else {
        None
    };
    let vault_delete: Option<VaultDelete<'_>> = if store.is_some() {
        Some(&mut delete)
    } else {
        None
    };
    let policy = match keep_relaxed {
        Some(keep) => crate::profile_security::RelaxationPolicy::Keep(keep),
        None => crate::profile_security::RelaxationPolicy::ResetAll,
    };
    let finished = finish_bridge_import_with_policy_and_cap(
        &source,
        &value,
        secret_failures,
        vault,
        vault_delete,
        &policy,
        MAX_IMPORTED_CREDENTIALS,
    );
    settle_unless_confirmable(store.as_ref(), scan.as_ref(), finished, user)
}

/// The ids of the profiles an import parsed.
fn imported_profile_ids(value: &Value) -> Vec<String> {
    value
        .get("servers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|server| server.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// Runs when a scan that ends refused is about to be settled (test only):
/// what it stored is still there to look at.
#[cfg(test)]
pub(crate) static BEFORE_A_REFUSED_SCAN_SETTLES: std::sync::Mutex<Option<Box<dyn FnMut() + Send>>> =
    std::sync::Mutex::new(None);

/// The end of a scan: its response, which names the account and the scan for
/// the window to confirm or settle, or, when the scan failed or the active
/// account is no longer the one it stored in (176 point 4), its refusal, the
/// scan settled first so nothing it wrote stays.
fn settle_unless_confirmable(
    store: Option<&CredentialStore>,
    scan: Option<&bridge_import_scan::Scan>,
    finished: Result<Value, String>,
    user: Option<i64>,
) -> Result<Value, String> {
    let settle = || {
        #[cfg(test)]
        if let Some(observe) = BEFORE_A_REFUSED_SCAN_SETTLES.lock().unwrap().as_mut() {
            observe();
        }
        if let (Some(store), Some(scan)) = (store, scan) {
            if let Err(error) = bridge_import_scan::settle(store, scan.id()) {
                log::warn!("Bridge import: {error}");
            }
        }
    };
    let mut response = match finished {
        Ok(response) => response,
        Err(error) => {
            settle();
            return Err(error);
        }
    };
    if scan.is_some() && crate::user_partitions::active_user_for_save() != Ok(user) {
        settle();
        return Err(bridge_import_scan::SCAN_ACCOUNT_CHANGED.to_string());
    }
    response["importedUserId"] = json!(user);
    if let Some(scan) = scan {
        response["scanId"] = json!(scan.id());
    }
    // The account the scan wrote its secrets into, for the commit to compare
    // against the account active at commit time: a CONFIRMED legacy scan
    // (vault open, no account) reports null; a vault that is locked reports
    // NOTHING, because "no account could be read" is not the same as "the
    // legacy store is confirmed".
    if store.is_some() {
        response["scanUserId"] = match user {
            Some(uid) => json!(uid),
            None => Value::Null,
        };
    }
    Ok(response)
}

/// Settles a bridge scan the window is done with (confirmed, closed or
/// scanned again), and every scan no live window holds: what each wrote for
/// a profile its account does not list goes ([`bridge_import_scan`]). Nothing
/// to do while the vault is locked; the next scan or opening settles it.
#[tauri::command]
pub async fn settle_bridge_import(scan_id: Option<String>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let Some(store) = CredentialStore::from_cache() else {
            // Locked: the window is done with the scan all the same, so it
            // is no longer held, and the next scan or opening settles it.
            if let Some(id) = scan_id.as_deref() {
                bridge_import_scan::give_up(id);
            }
            return Ok(());
        };
        let settled = match scan_id.as_deref() {
            Some(id) => bridge_import_scan::settle(&store, id),
            None => Ok(()),
        };
        bridge_import_scan::settle_abandoned(&store);
        settled
    })
    .await
    .map_err(|e| format!("Settle the import: {e}"))?
}

/// One vault write: the entry's key and its secret.
type VaultWrite<'a> = &'a mut dyn FnMut(&str, &str) -> Result<(), String>;

/// One vault delete: the entry's key. Used to roll back the stored half of a
/// credential pair when the other half failed.
type VaultDelete<'a> = &'a mut dyn FnMut(&str) -> Result<(), String>;

/// What an import does once the file is parsed: the rclone crypt and Filen
/// secrets move into the vault, the recovered passwords are stored, and the
/// profiles go back to the window redacted and with security-relaxing options
/// reset (`RelaxationPolicy::ResetAll`), with every secret that was not
/// stored named in the warnings. `vault` writes one vault entry; `None` is a
/// locked vault. Split from [`import_bridge_config`] so a test reads the
/// response the window commits, not only the helpers.
#[cfg(test)]
pub(crate) fn finish_bridge_import(
    source: &str,
    value: &Value,
    secret_failures: Vec<(String, String)>,
    vault: Option<VaultWrite<'_>>,
) -> Result<Value, String> {
    finish_bridge_import_with_policy_and_cap(
        source,
        value,
        secret_failures,
        vault,
        None,
        &crate::profile_security::RelaxationPolicy::ResetAll,
        MAX_IMPORTED_CREDENTIALS,
    )
}

/// Hard cap on the number of vault writes one import may trigger: each
/// `store_active_credential_dual` is a read-modify-rewrite of the whole vault,
/// so an import of N credentials costs O(N^2) bytes written. Shared across
/// passwords and per-profile tokens (`aws_session_token_<id>`) so an STS
/// import cannot bypass the budget.
const MAX_IMPORTED_CREDENTIALS: usize = 10_000;

#[cfg(test)]
pub(crate) fn finish_bridge_import_with_policy(
    source: &str,
    value: &Value,
    secret_failures: Vec<(String, String)>,
    vault: Option<VaultWrite<'_>>,
    policy: &crate::profile_security::RelaxationPolicy,
) -> Result<Value, String> {
    finish_bridge_import_with_policy_and_cap(
        source,
        value,
        secret_failures,
        vault,
        None,
        policy,
        MAX_IMPORTED_CREDENTIALS,
    )
}

pub(crate) fn finish_bridge_import_with_policy_and_cap(
    source: &str,
    value: &Value,
    mut secret_failures: Vec<(String, String)>,
    mut vault: Option<VaultWrite<'_>>,
    mut vault_delete: Option<VaultDelete<'_>>,
    policy: &crate::profile_security::RelaxationPolicy,
    max_vault_writes: usize,
) -> Result<Value, String> {
    // Carry each server's original file index through prepass filtering so
    // omitting a capped rclone-crypt profile never shifts indices seen by
    // `policy.kept_keys` or `ImportedSecurity`.
    let mut indexed_servers: Vec<(usize, Value)> = value
        .get("servers")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .collect();

    let mut vault_write_attempts = 0usize;
    let mut cap_hit = false;
    let mut cred_errors: Vec<String> = Vec::new();
    let mut skipped_crypt: Vec<Value> = Vec::new();
    if source == "rclone" {
        let mut kept_servers = Vec::with_capacity(indexed_servers.len());
        for (orig_idx, mut server) in indexed_servers {
            let crypt_enabled = server
                .pointer("/options/rcloneCryptEnabled")
                .and_then(Value::as_bool)
                == Some(true);
            if crypt_enabled && vault.is_some() {
                let needed_crypt = ["rcloneCryptPassword", "rcloneCryptPassword2"]
                    .iter()
                    .filter(|k| {
                        server
                            .pointer(&format!("/options/{k}"))
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                    })
                    .count();
                if needed_crypt > 0
                    && (cap_hit || vault_write_attempts + needed_crypt > max_vault_writes)
                {
                    if !cap_hit {
                        cap_hit = true;
                        cred_errors.push(format!(
                            "stopped after {max_vault_writes} credentials (import too large)"
                        ));
                    }
                    // Fail closed: omit the capped crypt profile from `servers`
                    // and record it in `skipped` instead of emitting an unbound
                    // backing-folder profile that could open without encryption.
                    let name = server
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| server.get("id").and_then(Value::as_str))
                        .unwrap_or("crypt")
                        .to_string();
                    skipped_crypt.push(json!({
                        "name": name,
                        "kind": "crypt",
                        "reason": "its rclone-crypt secrets were not stored: the import is too large",
                    }));
                    continue;
                }
            }
            materialize_imported_crypt_overlay(&mut server, |key, secret| match vault.as_mut() {
                Some(write) => {
                    vault_write_attempts += 1;
                    write(key, secret)
                }
                None => Err("Unlock the credential vault before importing Crypt profiles".into()),
            })?;
            kept_servers.push((orig_idx, server));
        }
        indexed_servers = kept_servers;
        for (_, server) in &mut indexed_servers {
            let id = server
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let moved = move_imported_filen_api_key(server, |key, secret| match vault.as_mut() {
                Some(write) => {
                    if cap_hit || vault_write_attempts >= max_vault_writes {
                        if !cap_hit {
                            cap_hit = true;
                            cred_errors.push(format!(
                                "stopped after {max_vault_writes} credentials (import too large)"
                            ));
                        }
                        return Err("the import is too large".into());
                    }
                    vault_write_attempts += 1;
                    write(key, secret)
                }
                None => Err("the credential vault is locked".into()),
            });
            // The error names the vault failure, never the key, which is
            // only ever passed as the value.
            if let Err(e) = moved {
                secret_failures.push((
                    id,
                    format!("its Filen API key was not stored: {e} (unlock the vault and import again, or add the key in the profile)"),
                ));
            }
        }
    }

    // Telnyx: the source tool keeps the account API key as its access key id.
    // The saved profile keeps it as its secret, stored below as `server_<id>`,
    // and a label as `username`, which the preview and the lists show.
    for (_, server) in &mut indexed_servers {
        crate::bridge_shared::normalize_telnyx_import_json(server);
    }

    // Upgrade recovered secrets (server_<id> passwords and AWS-11 STS
    // aws_session_token_<id> tokens) into the vault under ONE shared write
    // budget. Every `options.sessionToken` is stripped unconditionally before
    // `relaxed_before_reset` captures raw options and before the redacted
    // preview crosses into the renderer.
    let mut unsaved_credentials: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    // Profiles whose credential pair (password + AWS session token) was only
    // half stored: they are omitted from the offered `servers` and listed in
    // `skipped`, never offered with a lying hasStored* flag.
    let mut partial_pairs: std::collections::HashSet<String> = std::collections::HashSet::new();

    match vault.as_mut() {
        Some(write) => {
            for (_, server) in &mut indexed_servers {
                let token = take_imported_aws_session_token(server);
                let id = server
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let cred = server
                    .get("credential")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let has_cred = !id.is_empty() && !cred.is_empty();
                if token.is_some() && id.is_empty() {
                    secret_failures.push((
                        id.clone(),
                        "its AWS session token was not stored: the imported profile has no id to store it under (unlock the vault and import again, or add the token in the profile)".to_string(),
                    ));
                }
                let has_token = token.is_some() && !id.is_empty();
                let needed = usize::from(has_token) + usize::from(has_cred);
                if needed == 0 {
                    continue;
                }

                // Enforce the unified write cap atomically per profile so an
                // STS profile never stores only half of its credential pair.
                if cap_hit || vault_write_attempts + needed > max_vault_writes {
                    if !cap_hit {
                        cap_hit = true;
                        cred_errors.push(format!(
                            "stopped after {max_vault_writes} credentials (import too large)"
                        ));
                    }
                    if has_token {
                        secret_failures.push((
                            id.clone(),
                            "its AWS session token was not stored: the import is too large"
                                .to_string(),
                        ));
                    }
                    if has_cred {
                        unsaved_credentials.insert(id.clone());
                        secret_failures.push((
                            id,
                            "its password was not stored: the import is too large".to_string(),
                        ));
                    }
                    continue;
                }

                let mut token_stored = false;
                let mut cred_stored = false;
                if let Some(tok) = token {
                    if !id.is_empty() {
                        vault_write_attempts += 1;
                        let key = crate::profile_loader::aws_session_token_vault_key(&id);
                        match write(&key, &tok) {
                            Ok(()) => {
                                server["hasStoredSessionToken"] = Value::Bool(true);
                                token_stored = true;
                            }
                            Err(e) => {
                                secret_failures.push((
                                    id.clone(),
                                    format!("its AWS session token was not stored: {e} (unlock the vault and import again, or add the token in the profile)"),
                                ));
                            }
                        }
                    }
                }
                if has_cred {
                    vault_write_attempts += 1;
                    // MUV-3: dual-write into vault + active user's partition.
                    match write(&format!("server_{id}"), &cred) {
                        Ok(()) => cred_stored = true,
                        Err(e) => {
                            cred_errors.push(format!("{id}: {e}"));
                            unsaved_credentials.insert(id.clone());
                            secret_failures
                                .push((id.clone(), format!("its password was not stored: {e}")));
                        }
                    }
                }
                // An STS pair is atomic: when exactly one side was stored, undo
                // that write and never offer the profile as saved. The warnings
                // stay so the operator knows to retry.
                if has_token && has_cred && token_stored != cred_stored {
                    if token_stored {
                        let key = crate::profile_loader::aws_session_token_vault_key(&id);
                        let removed = match vault_delete.as_mut() {
                            Some(delete) => delete(&key).is_ok(),
                            None => false,
                        };
                        if !removed {
                            // Name only the key left behind, never the secret
                            // value: this string reaches the renderer.
                            secret_failures.push((
                                id.clone(),
                                format!("could not remove the stored session token ({key}) left behind by the half-stored pair"),
                            ));
                        }
                        server["hasStoredSessionToken"] = Value::Bool(false);
                    }
                    if cred_stored {
                        let key = format!("server_{id}");
                        let removed = match vault_delete.as_mut() {
                            Some(delete) => delete(&key).is_ok(),
                            None => false,
                        };
                        if !removed {
                            secret_failures.push((
                                id.clone(),
                                format!("could not remove the stored password ({key}) left behind by the half-stored pair"),
                            ));
                        }
                        unsaved_credentials.insert(id.clone());
                    }
                    partial_pairs.insert(id.clone());
                    secret_failures.push((
                        id,
                        "its credential pair was only half stored, so the profile was not offered (unlock the vault and import again)".to_string(),
                    ));
                }
            }
        }
        None => {
            let mut missing_cred_count = 0usize;
            for (_, server) in &mut indexed_servers {
                let token = take_imported_aws_session_token(server);
                let id = server
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if token.is_some() {
                    secret_failures.push((
                        id.clone(),
                        "its AWS session token was not stored: the credential vault is locked (unlock the vault and import again, or add the token in the profile)".to_string(),
                    ));
                }
                let has = server
                    .get("credential")
                    .and_then(|v| v.as_str())
                    .is_some_and(|c| !c.is_empty());
                if has {
                    missing_cred_count += 1;
                    if !id.is_empty() {
                        unsaved_credentials.insert(id.clone());
                        secret_failures.push((
                            id,
                            "the vault is locked, so its password was not stored".to_string(),
                        ));
                    }
                }
            }
            if missing_cred_count > 0 {
                cred_errors.push(format!(
                    "Vault not ready, {missing_cred_count} credentials not stored"
                ));
            }
        }
    }
    if !cred_errors.is_empty() {
        log::warn!("{} import credential issues: {:?}", source, cred_errors);
    }

    // A profile whose STS pair was only half stored is omitted from the
    // offered list (like a capped crypt profile) and recorded in `skipped`;
    // the secret_failures warning above already names it.
    if !partial_pairs.is_empty() {
        for (_, server) in indexed_servers.iter().filter(|(_, s)| {
            partial_pairs.contains(s.get("id").and_then(|v| v.as_str()).unwrap_or(""))
        }) {
            let name = server
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| server.get("id").and_then(|v| v.as_str()))
                .unwrap_or("profile")
                .to_string();
            skipped_crypt.push(json!({
                "name": name,
                "kind": "partial-credentials",
                "reason": "its credential pair was only half stored, so the profile was not offered",
            }));
        }
        indexed_servers.retain(|(_, s)| {
            !partial_pairs.contains(s.get("id").and_then(|v| v.as_str()).unwrap_or(""))
        });
    }

    // A Telnyx profile signs in with one value, the API key, and the import
    // moved it out of `username`: with the key not stored, what is left holds
    // no credential at all, so it is not offered either.
    let keyless = |server: &Value| {
        let id = server.get("id").and_then(Value::as_str).unwrap_or("");
        unsaved_credentials.contains(id) && crate::bridge_shared::is_telnyx_s3_record(server)
    };
    for (_, server) in indexed_servers.iter().filter(|(_, s)| keyless(s)) {
        let text = |key: &str| {
            server
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        skipped_crypt.push(json!({
            "name": text("name").or_else(|| text("id")).unwrap_or("profile"),
            "kind": "partial-credentials",
            "reason": "its Telnyx API key was not stored, so the profile was not offered (unlock the vault and import again)",
        }));
    }
    indexed_servers.retain(|(_, s)| !keyless(s));

    // A third-party config is untrusted input: any option that turns a
    // security check off (`webdavScheme=http`, `verifyCert=false`,
    // `allowCleartextEndpoint`, `allowCleartextStorage`, `trustPasvAddress`,
    // `trustUnknownHosts`) comes back in its safe state unless kept by
    // `policy`, and `security` lists what was reset or kept so the GUI bridge
    // panel can offer the same per-option review as `.aeroftp` imports (#1506
    // Requested 198). The pre-reset host and options travel beside a reset
    // profile so ticking an option in the review restores only what was asked.
    let mut security: Vec<crate::profile_import_plan::ImportedSecurity> = Vec::new();
    let mut relaxed_before_reset: HashMap<usize, (Value, Value)> = HashMap::new();
    for (file_index, server) in &mut indexed_servers {
        let file_index = *file_index;
        let relaxations = crate::profile_security::security_relaxations(server);
        if relaxations.is_empty() {
            continue;
        }
        let raw_host = server.get("host").cloned().unwrap_or(Value::Null);
        let raw_options = server.get("options").cloned().unwrap_or(Value::Null);
        let name = crate::profile_import_plan::display_name(
            server.get("name").and_then(Value::as_str).unwrap_or(""),
            server.get("host").and_then(Value::as_str).unwrap_or(""),
        );
        let keep = policy.kept_keys(file_index, &relaxations);
        let removed = crate::profile_security::make_profile_safe(server, &keep);
        if !removed.is_empty() {
            relaxed_before_reset.insert(file_index, (raw_host, raw_options));
        }
        let (reset, kept) = relaxations
            .into_iter()
            .partition(|relaxation| removed.contains(&relaxation.key));
        security.push(crate::profile_import_plan::ImportedSecurity {
            file_index,
            name,
            reset,
            kept,
        });
    }

    // Redact credentials before crossing back to the renderer.
    let redacted: Vec<Value> = indexed_servers
        .iter()
        .map(|(file_index, s)| {
            let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let has_cred = !unsaved_credentials.contains(id)
                && s.get("credential")
                    .map(|c| !c.is_null() && c.as_str().map(|x| !x.is_empty()).unwrap_or(true))
                    .unwrap_or(false);
            let mut item = json!({
                "id": s.get("id").cloned().unwrap_or(Value::Null),
                "fileIndex": *file_index,
                "name": s.get("name").cloned().unwrap_or(Value::Null),
                "host": s.get("host").cloned().unwrap_or(Value::Null),
                "port": s.get("port").cloned().unwrap_or(Value::Null),
                "username": s.get("username").cloned().unwrap_or(Value::Null),
                "protocol": s.get("protocol").cloned().unwrap_or(Value::Null),
                "initialPath": s.get("initialPath").cloned().unwrap_or(Value::Null),
                "options": s.get("options").cloned().unwrap_or(Value::Null),
                "providerId": s.get("providerId").cloned().unwrap_or(Value::Null),
                "aeroCryptOverlay": s.get("aeroCryptOverlay").cloned().unwrap_or(Value::Null),
                "hasStoredAeroCryptPassword": s.get("hasStoredAeroCryptPassword").cloned().unwrap_or(Value::Bool(false)),
                "hasStoredAeroCryptSalt": s.get("hasStoredAeroCryptSalt").cloned().unwrap_or(Value::Bool(false)),
                "hasStoredFilenApiKey": s.get("hasStoredFilenApiKey").cloned().unwrap_or(Value::Bool(false)),
                "hasStoredSessionToken": s.get("hasStoredSessionToken").cloned().unwrap_or(Value::Bool(false)),
                "hasStoredCredential": has_cred,
            });
            if let Some((raw_host, raw_options)) = relaxed_before_reset.get(file_index) {
                item["relaxedHost"] = raw_host.clone();
                item["relaxedOptions"] = raw_options.clone();
            }
            item
        })
        .collect();

    // Names come from the parsed input, not the offered list: a profile
    // omitted from `servers` (capped crypt, half-stored pair) must still be
    // named in its warning.
    let names: HashMap<&str, &str> = value
        .get("servers")
        .and_then(|s| s.as_array())
        .map(|servers| {
            servers
                .iter()
                .filter_map(|s| {
                    Some((
                        s.get("id").and_then(|v| v.as_str())?,
                        s.get("name").and_then(|v| v.as_str())?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let secret_warnings: Vec<Value> = secret_failures
        .iter()
        .map(|(id, reason)| {
            let name = names.get(id.as_str()).copied().unwrap_or(id.as_str());
            json!({ "name": name, "reason": reason })
        })
        .collect();
    let mut resp = bridge_import_response(
        value,
        redacted,
        indexed_servers.len(),
        secret_warnings,
        security,
    );
    if !skipped_crypt.is_empty() {
        if let Some(arr) = resp.get_mut("skipped").and_then(Value::as_array_mut) {
            arr.extend(skipped_crypt);
        }
    }
    Ok(resp)
}

/// What an import hands back to the renderer: the redacted profiles, what the
/// parser skipped, and what it imported without a credential, each with the
/// reason. A profile in `warnings` arrives with no stored secret, and without
/// the reason the operator could not tell why it will not sign in.
fn bridge_import_response(
    parsed: &Value,
    redacted: Vec<Value>,
    imported: usize,
    secret_warnings: Vec<Value>,
    security: Vec<crate::profile_import_plan::ImportedSecurity>,
) -> Value {
    let mut warnings = parsed
        .get("warnings")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    warnings.extend(secret_warnings);
    json!({
        "servers": redacted,
        "skipped": parsed.get("skipped").cloned().unwrap_or_else(|| json!([])),
        // Remotes that imported without everything they carried (rclone: a
        // password that does not reveal), and any profile whose secret could not be
        // stored here: it is listed as imported, and will not sign in.
        "warnings": warnings,
        "security": security,
        "sourcePath": parsed.get("sourcePath").cloned().unwrap_or(Value::Null),
        "totalRemotes": parsed
            .get("totalRemotes")
            .and_then(|v| v.as_u64())
            .unwrap_or(imported as u64),
    })
}

/// The vault singleton key prefix that holds a provider's BYO OAuth app
/// `client_id`/`client_secret`. The GUI stores them under the raw protocol
/// (`oauth_googledrive_client_id`, ...) with Google Photos aliased onto Google
/// Drive's app, distinct from the per-profile token slug used by
/// `oauth_vault_slug_for_protocol`. `None` for non-OAuth protocols and for
/// Jottacloud, which has no OAuth app at all (it authenticates with a personal
/// login token).
///
/// This is the rclone-facing view: it answers "can this profile become an
/// rclone remote that refreshes on its own?", so it stays limited to the
/// backends rclone actually has. Use [`oauth_client_cred_key`] for the native
/// `.aeroftp` export, which is about the vault and not about rclone.
pub fn rclone_oauth_client_cred_key(protocol: &str) -> Option<&'static str> {
    match protocol.to_lowercase().as_str() {
        // rclone has had a `zoho` backend for Zoho WorkDrive for years
        // (`region`, `token`, `root_folder_id`). 4shared still has no rclone
        // backend, so it stays gated even though it does have app credentials.
        "fourshared" => None,
        other => oauth_client_cred_key(other),
    }
}

/// Every provider whose BYO OAuth app credentials live in the vault under
/// `oauth_<slug>_client_id` / `_client_secret`, rclone-exportable or not.
///
/// Zoho WorkDrive belongs here and was missing: its app credentials are a vault
/// singleton exactly like the others (read at connect time through
/// `resolve_oauth_client_config`), so a `.aeroftp` profile export carried the
/// Zoho token but not the app that can refresh it, and an imported profile failed
/// its first refresh with an unparseable Zoho error instead of connecting.
///
/// 4shared belongs here for the same reason, one layer worse: it is OAuth1, so
/// what the connect path reads is the *consumer* key/secret, and they live under
/// the very same `oauth_fourshared_client_id` / `_client_secret` singletons. With
/// 4shared out of this map a `.aeroftp` export of a 4shared profile carried
/// nothing at all and reconnected nowhere.
pub fn oauth_client_cred_key(protocol: &str) -> Option<&'static str> {
    match protocol.to_lowercase().as_str() {
        "googledrive" | "googlephotos" => Some("googledrive"),
        "dropbox" => Some("dropbox"),
        "onedrive" => Some("onedrive"),
        "zohoworkdrive" => Some("zohoworkdrive"),
        "box" => Some("box"),
        "pcloud" => Some("pcloud"),
        "yandexdisk" => Some("yandexdisk"),
        "fourshared" => Some("fourshared"),
        _ => None,
    }
}

/// Read a profile's OAuth token blob: the per-profile key first, then the legacy
/// per-provider singleton. Mirrors what `collect_provider_secrets_for_server`
/// does on the export side, so a connect and an export of the same profile can
/// never resolve to different vault entries.
///
/// The singleton fallback is what keeps an install that authorised before the
/// per-profile layout existed connecting without re-authorising. It is taken
/// only when the profile's own key is absent: a key that cannot be read is an
/// error, not a missing token, and the singleton may be another profile's
/// account.
pub fn resolve_profile_oauth_token(
    store: &CredentialStore,
    slug: &str,
    profile_id: &str,
) -> Result<Option<String>, String> {
    resolve_profile_oauth_token_for(store, slug, profile_id, None)
}

/// [`resolve_profile_oauth_token`] for the account `user` whichever is active
/// (a connection bound to the account it began with); `None` the active one.
pub fn resolve_profile_oauth_token_for(
    store: &CredentialStore,
    slug: &str,
    profile_id: &str,
    user: Option<i64>,
) -> Result<Option<String>, String> {
    // Owner-aware: only the legacy owner falls back to the shared vault, so a
    // profile id or singleton shared with another user never lends its token.
    let read = |key: String| -> Result<Option<String>, String> {
        Ok(match user {
            Some(user) => {
                crate::user_partitions::resolve_credential_for_user_owner_aware(store, user, &key)?
            }
            None => crate::user_partitions::resolve_active_credential_owner_aware(store, &key)?,
        }
        .map(|value| value.to_string())
        .filter(|value| !value.is_empty()))
    };
    if !profile_id.is_empty() {
        if let Some(value) = read(crate::providers::oauth2::oauth_token_key(slug, profile_id))? {
            return Ok(Some(value));
        }
    }
    read(format!("oauth_{}", slug))
}

/// Resolve a provider's BYO OAuth app credentials the way the connect paths do:
/// the modern per-provider singletons first, then the two legacy JSON blobs a
/// never-migrated install may still be holding them in.
///
/// This exists as one function because it used to be two. The CLI connect path
/// resolved all three shapes while the `.aeroftp` export read only the modern
/// pair, so an install whose credentials had never left `config_oauth_clients`
/// exported a profile with no app behind its token, silently: nothing fails at
/// export time, and the import only discovers it on the first refresh. Export
/// and connect now ask the same question of the same vault.
pub fn resolve_oauth_client_config(store: &CredentialStore, slug: &str) -> (String, String) {
    // Shape 1: individual vault keys, what the settings panel writes today.
    if let Ok(client_id) = store.get(&format!("oauth_{}_client_id", slug)) {
        if !client_id.is_empty() {
            let secret = store
                .get(&format!("oauth_{}_client_secret", slug))
                .unwrap_or_default();
            return (client_id, secret);
        }
    }

    // Shape 2: the legacy structured blobs, keyed by provider slug.
    for key in ["config_oauth_clients", "config_aeroftp_oauth_settings"] {
        let Ok(json) = store.get(key) else { continue };
        let Ok(settings) = serde_json::from_str::<Value>(&json) else {
            continue;
        };
        let Some(entry) = settings.get(slug) else {
            continue;
        };
        let client_id = entry
            .get("clientId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if client_id.is_empty() {
            continue;
        }
        let secret = entry
            .get("clientSecret")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        return (client_id, secret);
    }

    (String::new(), String::new())
}

/// #128-D: for an rclone OAuth-token export, gather the per-profile OAuth token
/// (`oauth_<slug>_<id>`, legacy `oauth_<slug>` fallback) and the BYO
/// `client_id`/`client_secret` singletons from the vault and inject them into
/// the profile `options` under private `__aeroftp_oauth_*` keys that
/// `rclone_import::export_rclone` consumes. All three travel together because
/// rclone refreshes an AeroFTP-minted token only with the same OAuth app; the
/// export arm emits a `rclone config reconnect` comment instead of a broken
/// remote when any piece is missing. Shared by the GUI bridge export and the
/// CLI `cmd_export_rclone` so the two paths never diverge.
///
/// `Err` when the profile's token cannot be read: the caller skips the
/// profile rather than export it with another profile's token.
///
/// `user` is the account the exported list belongs to, captured before the
/// export ran: the token is read for that account whichever is active by
/// the time the profile is reached, like every other secret of the step.
/// `None` resolves the active account, for a vault with no accounts.
pub fn inject_rclone_oauth_export_options(
    options: &mut Option<Value>,
    store: &CredentialStore,
    user: Option<i64>,
    protocol: &str,
    id: &str,
) -> Result<(), String> {
    let slug = match crate::oauth_vault_slug_for_protocol(protocol) {
        Some(s) => s,
        None => return Ok(()),
    };
    // Only the providers we actually export to rclone get the client-cred keys.
    let cred_key = match rclone_oauth_client_cred_key(protocol) {
        Some(k) => k,
        None => return Ok(()),
    };

    let token = resolve_profile_oauth_token_for(store, slug, id, user)?;

    let client_id = store
        .get(&format!("oauth_{}_client_id", cred_key))
        .ok()
        .filter(|s| !s.is_empty());
    let client_secret = store
        .get(&format!("oauth_{}_client_secret", cred_key))
        .ok()
        .filter(|s| !s.is_empty());

    if token.is_none() && client_id.is_none() && client_secret.is_none() {
        return Ok(());
    }

    // Ensure options is an object we can write the private keys into.
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    let opts = options
        .as_mut()
        .and_then(|o| o.as_object_mut())
        .expect("options object");
    let token_region = token
        .as_deref()
        .and_then(crate::providers::oauth2::token_json_region);
    if let Some(t) = token {
        opts.insert("__aeroftp_oauth_token".into(), Value::String(t));
    }
    if let Some(c) = client_id {
        opts.insert("__aeroftp_oauth_client_id".into(), Value::String(c));
    }
    if let Some(c) = client_secret {
        opts.insert("__aeroftp_oauth_client_secret".into(), Value::String(c));
    }
    // #128-D: pCloud is region-split (US -> api.pcloud.com, EU -> eapi.pcloud.com)
    // and the OAuth token only validates against the host it was minted for. The
    // region recorded with the token decides, over the profile options; a token
    // stored before it was recorded falls back to the options, then to the vault
    // singleton `oauth_pcloud_region` (the export arm reads `options.region` to
    // decide the rclone `hostname`). Inject it so an EU remote exports with
    // `hostname = eapi.pcloud.com` instead of silently defaulting to US and
    // failing at use with pcloud error 2094 "Invalid 'access_token'".
    if let Some(region) = token_region.filter(|_| protocol == "pcloud") {
        opts.insert("region".into(), Value::String(region));
    } else if protocol == "pcloud" && !opts.contains_key("region") {
        if let Some(region) = store
            .get("oauth_pcloud_region")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            opts.insert("region".into(), Value::String(region));
        }
    }
    // Zoho WorkDrive is region-split the same way: the OAuth token only
    // validates against the data centre it was minted for, and rclone's
    // `zoho` backend needs `region` (`com` / `eu` / `in` / …) on the remote.
    // AeroFTP keeps it as the vault singleton `oauth_zohoworkdrive_region`.
    if protocol == "zohoworkdrive" && !opts.contains_key("region") {
        if let Some(region) = store
            .get("oauth_zohoworkdrive_region")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            opts.insert("region".into(), Value::String(region));
        }
    }
    Ok(())
}

/// #128-D: for an rclone `filen` export, pull the per-profile Filen CLI API key
/// out of the vault (`filen_api_key_<id>`, issue #230) and inject it into the
/// profile `options` under `filen_api_key`, which `rclone_import::export_rclone`
/// already obscures into the remote. rclone's `filen` backend marks `api_key`
/// Required and obtains it via the Filen CLI `export-api-key` command: it does
/// NOT derive it from email + password, so without this an exported remote fails
/// at use with "failed to reveal api key: input too short". Shared by the GUI
/// bridge export and the CLI `cmd_export_rclone` so the two paths never diverge.
/// Whether the export injection added or changed a secret-bearing option
/// (the keys `options_without_secrets` strips, plus OAuth tokens and app
/// credentials), so the export result can say the file carries credentials.
fn options_gained_a_secret(before: Option<&Value>, after: Option<&Value>) -> bool {
    let value = |options: Option<&Value>, key: &str| options.and_then(|o| o.get(key)).cloned();
    let after_keys: Vec<String> = after
        .and_then(|o| o.as_object())
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    after_keys.iter().any(|key| {
        let secret = crate::rclone_import::IMPORT_SECRET_OPTION_KEYS.contains(&key.as_str())
            || crate::profile_export::OPTIONS_SECRET_KEYS.contains(&key.as_str())
            || key.contains("token")
            || key.contains("secret");
        secret && value(before, key) != value(after, key)
    })
}

/// rclone export of a native Proton Drive profile: puts its saved session
/// (`proton_native_session_<id>`) into a copy of the options, where the
/// `protondrive` writer turns it into rclone's cached login. A CLI profile
/// (no `proton_mode = native`) has no such session and gets nothing.
///
/// `user` is the account the exported list belongs to, captured before the
/// export ran: the session is read for that account whichever is active by
/// the time the profile is reached, like the OAuth token of the same export.
pub fn inject_rclone_proton_export_options(
    options: &mut Option<Value>,
    store: &CredentialStore,
    user: Option<i64>,
    protocol: &str,
    id: &str,
) {
    if protocol != "proton" || id.is_empty() {
        return;
    }
    let native = options
        .as_ref()
        .and_then(|o| o.get("proton_mode"))
        .and_then(|v| v.as_str())
        == Some("native");
    if !native {
        return;
    }
    let Some(session) =
        resolve_export_secret(store, user, &format!("proton_native_session_{}", id))
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
    else {
        return;
    };
    if let Some(map) = options.as_mut().and_then(|o| o.as_object_mut()) {
        map.insert(
            crate::rclone_import::PROTON_SESSION_OPTION.into(),
            Value::String(session.to_string()),
        );
    }
}

/// `user` is the account the exported list belongs to, captured before the
/// export ran: the key is read for that account whichever is active by the
/// time the profile is reached, like the OAuth token of the same export.
pub fn inject_rclone_filen_export_options(
    options: &mut Option<Value>,
    store: &CredentialStore,
    user: Option<i64>,
    protocol: &str,
    id: &str,
) {
    if protocol != "filen" || id.is_empty() {
        return;
    }
    // An api_key already present on the profile options (a caller-injected or
    // pre-#230 inline key) wins; never overwrite it from the vault.
    if options
        .as_ref()
        .and_then(|o| o.as_object())
        .and_then(|o| o.get("filen_api_key"))
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return;
    }
    let api_key = resolve_export_secret(store, user, &format!("filen_api_key_{}", id))
        .ok()
        .flatten()
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty());
    let api_key = match api_key {
        Some(k) => k,
        None => return,
    };
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    let opts = options
        .as_mut()
        .and_then(|o| o.as_object_mut())
        .expect("options object");
    opts.insert("filen_api_key".into(), Value::String(api_key));
}

/// AWS-11: for an AWS or Kopia export with credentials enabled, pull an S3
/// profile's vaulted `aws_session_token_<id>` and inject it into a transient
/// copy of `options.sessionToken` so the exported credentials file carries
/// `aws_session_token`. An inline `options.sessionToken` already present wins.
/// Owner-aware: scoped to an explicit `user_id` (e.g. CLI `--user`), or the
/// active user when `None`. Fails closed if reading the vault fails or if
/// `requires_stored_token` is `true` and no token is stored.
pub fn inject_aws_session_token_export_option_for_user(
    options: &mut Option<Value>,
    store: &CredentialStore,
    user_id: Option<i64>,
    protocol: &str,
    id: &str,
    requires_stored_token: bool,
) -> Result<(), String> {
    if protocol != "s3" {
        return Ok(());
    }
    // An inline token under EITHER spelling already counts: resolve the pair
    // through the shared selector (camelCase wins, snake_case is the fallback)
    // and write it under the canonical `sessionToken` key so the AWS writer
    // sees it, instead of only checking `sessionToken`.
    if let Some(token) = crate::profile_loader::inline_s3_session_token(options.as_ref()) {
        if let Some(opts) = options.as_mut().and_then(|o| o.as_object_mut()) {
            opts.insert("sessionToken".into(), Value::String(token));
        }
        return Ok(());
    }
    if id.is_empty() {
        return if requires_stored_token {
            Err(
                "its saved AWS session token cannot be read because the profile has no id"
                    .to_string(),
            )
        } else {
            Ok(())
        };
    }
    let key = crate::profile_loader::aws_session_token_vault_key(id);
    let token =
        crate::profile_loader::resolve_vault_s3_session_token_owner_aware(store, user_id, &key)?;
    let Some(token) = token else {
        return if requires_stored_token {
            Err(
                "its saved AWS session token is missing from the vault; re-import or update the profile before exporting"
                    .to_string(),
            )
        } else {
            Ok(())
        };
    };
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    if let Some(opts) = options.as_mut().and_then(|o| o.as_object_mut()) {
        opts.insert("sessionToken".into(), Value::String(token));
    }
    Ok(())
}

/// #128-D: for an rclone `onedrive` export, pull the per-profile Graph drive id
/// and driveType out of the vault (`onedrive_drive_id_<id>` /
/// `onedrive_drive_type_<id>`, captured at connect time) and inject them into
/// the profile `options` under `drive_id`/`drive_type`, which the export arm
/// already emits. rclone's `onedrive` backend needs both (it fails at use with
/// "unable to get drive_id and drive_type"); AeroFTP runs on the `/me/drive`
/// shortcut and never put them on the profile. Shared by the GUI bridge export
/// and the CLI `cmd_export_rclone` so the two paths never diverge.
/// `user` is the account the exported list belongs to, captured before the
/// export ran: the selectors are read for that account whichever is active
/// by the time the profile is reached, so they cannot be paired with
/// another account's OAuth token.
pub fn inject_rclone_onedrive_export_options(
    options: &mut Option<Value>,
    store: &CredentialStore,
    user: Option<i64>,
    protocol: &str,
    id: &str,
) {
    if protocol != "onedrive" || id.is_empty() {
        return;
    }
    let read = |key: &str| {
        resolve_export_secret(store, user, key)
            .ok()
            .flatten()
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
    };
    let drive_id = read(&format!("onedrive_drive_id_{}", id));
    let drive_type = read(&format!("onedrive_drive_type_{}", id));
    if drive_id.is_none() && drive_type.is_none() {
        return;
    }
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    let opts = options
        .as_mut()
        .and_then(|o| o.as_object_mut())
        .expect("options object");
    if let Some(v) = drive_id {
        if !opts.contains_key("drive_id") {
            opts.insert("drive_id".into(), Value::String(v));
        }
    }
    if let Some(v) = drive_type {
        if !opts.contains_key("drive_type") {
            opts.insert("drive_type".into(), Value::String(v));
        }
    }
}

/// A Zoho folder/workspace id stored as `initialPath`. AeroFTP persists
/// those with a leading slash (`/fmip…`); rclone's `root_folder_id` does
/// not. One leading slash is stripped, then any remaining `/`, or a space,
/// means this is a real path, not an id: `/fmip… ` is a folder of that name.
fn zoho_folder_id_from_initial_path(initial_path: Option<&str>) -> Option<String> {
    let s = initial_path?;
    if s.is_empty() || s == "/" {
        return None;
    }
    let s = s.strip_prefix('/').unwrap_or(s);
    if s.is_empty() || s.contains('/') || s.contains(char::is_whitespace) {
        None
    } else {
        Some(s.to_string())
    }
}

/// Inject Zoho WorkDrive fields rclone's `zoho` backend needs that do not
/// travel with the OAuth token: `root_folder_id` (the workspace /
/// privatespace the profile is pinned to). The region is injected next to
/// the token by [`inject_rclone_oauth_export_options`].
///
/// Sources, first non-empty wins: `options.root_folder_id` /
/// `privatespace_id` / `workspace_id` (camel or snake), then `initial_path`
/// when it is a Zoho id rather than a slash-path. Team ids are not folder
/// ids: rclone lists `GET /files/{root}/files`, and a team id reproduces
/// F6016, so they are never copied here.
/// Carry a path-rooted profile's starting folder into the rclone export.
///
/// rclone's sftp, ftp and webdav backends have no "start here" key: the remote
/// always opens at the account root, so a profile pinned to a sub-folder
/// exported to `remote:` and the user landed one or more levels above where
/// AeroFTP lands them. The exporter turns this option into an `alias` remote
/// (`<name>-path`, `remote = <name>:<path>`), the same shape it already uses
/// for a pinned S3 bucket. Only path-rooted protocols qualify; a root of `/`
/// or an empty value means "the remote itself" and carries nothing.
/// kDrive uses an explicit `root_folder_id` and the start path is carried by
/// the alias. Dosya's start path is under the workspace root and also travels
/// in the alias (`remote = <name>:<folder>`, relative to that root).
pub fn inject_rclone_path_export_options(
    options: &mut Option<Value>,
    protocol: &str,
    initial_path: Option<&str>,
) {
    if !matches!(
        protocol,
        "sftp" | "ftp" | "ftps" | "webdav" | "kdrive" | "dosya"
    ) {
        return;
    }
    let Some(path) = initial_path.filter(|p| !p.is_empty() && *p != "/") else {
        return;
    };
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    let opts = options
        .as_mut()
        .and_then(|o| o.as_object_mut())
        .expect("options object");
    opts.insert("initial_path".to_string(), Value::String(path.to_string()));
}

pub fn inject_rclone_zoho_export_options(
    options: &mut Option<Value>,
    protocol: &str,
    initial_path: Option<&str>,
) {
    if protocol != "zohoworkdrive" {
        return;
    }
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    let opts = options
        .as_mut()
        .and_then(|o| o.as_object_mut())
        .expect("options object");
    if opts
        .get("root_folder_id")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return;
    }
    let from_opts = [
        "root_folder_id",
        "rootFolderId",
        "privatespace_id",
        "privatespaceId",
        "workspace_id",
        "workspaceId",
    ]
    .iter()
    .find_map(|k| {
        opts.get(*k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    if let Some(id) = from_opts.or_else(|| zoho_folder_id_from_initial_path(initial_path)) {
        opts.insert("root_folder_id".into(), Value::String(id));
    }
}

/// Live-discover Zoho's privatespace id when the profile does not already
/// carry `root_folder_id`. rclone cannot list a zoho remote without it.
pub async fn ensure_zoho_rclone_root_folder(
    options: &mut Option<Value>,
    profile_id: &str,
    user: Option<i64>,
) {
    let needs = !options
        .as_ref()
        .and_then(|o| o.get("root_folder_id"))
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !needs || profile_id.is_empty() {
        return;
    }
    let region = options
        .as_ref()
        .and_then(|o| o.get("region"))
        .and_then(|v| v.as_str())
        .unwrap_or("us")
        .to_string();
    let client_id = options
        .as_ref()
        .and_then(|o| o.get("__aeroftp_oauth_client_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let client_secret = options
        .as_ref()
        .and_then(|o| o.get("__aeroftp_oauth_client_secret"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if client_id.is_empty() {
        return;
    }
    // The provider client used for file transfer allows a 1800s read
    // timeout. Discovery is a handful of JSON calls; without a bound, a
    // stuck Zoho API stalls the entire export (CLI and GUI share this
    // helper) for every Zoho profile. 45s covers four sequential round
    // trips on a slow link without approaching transfer-scale waits.
    let discovery =
        crate::providers::zoho_workdrive::ZohoWorkdriveProvider::rclone_root_folder_id_for_export(
            profile_id,
            &client_id,
            &client_secret,
            &region,
            user,
        );
    let root = match tokio::time::timeout(std::time::Duration::from_secs(45), discovery).await {
        Ok(Some(root)) => root,
        Ok(None) => return,
        Err(_) => {
            log::warn!(
                "rclone export: Zoho root_folder_id discovery timed out for profile {profile_id}"
            );
            return;
        }
    };
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    if let Some(opts) = options.as_mut().and_then(|o| o.as_object_mut()) {
        opts.insert("root_folder_id".into(), Value::String(root));
    }
}

/// Inject rclone-crypt overlay material so `export_rclone` can emit the
/// second `[name]` `type = crypt` section. Two sources, same destination
/// keys:
///
/// 1. An imported remote already carries `rcloneCryptEnabled` + password on
///    `options` (set by `map_crypt_remote`). Leave those alone.
/// 2. A GUI/CLI profile binds rclone-crypt via `aeroCryptOverlay` (kind +
///    remoteScope + name-encryption flags) and stores the password/salt in
///    the vault under `aerocrypt_overlay_pw_<id>` / `_salt_<id>`. Copy those
///    onto `options` so the export arm stays options-only.
///
/// AeroCrypt (`kind != rclone-crypt`) is not an rclone `crypt` remote and is
/// not exported here.
pub fn inject_rclone_crypt_export_options(
    options: &mut Option<Value>,
    store: &CredentialStore,
    user: Option<i64>,
    id: &str,
    overlay: Option<&Value>,
) {
    let already = options
        .as_ref()
        .and_then(|o| o.get("rcloneCryptEnabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let overlay_is_rclone = overlay
        .and_then(|o| o.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && overlay.and_then(|o| o.get("kind")).and_then(|v| v.as_str()) == Some("rclone-crypt");
    if !already && !overlay_is_rclone {
        return;
    }
    if !matches!(options, Some(Value::Object(_))) {
        *options = Some(Value::Object(serde_json::Map::new()));
    }
    let opts = options
        .as_mut()
        .and_then(|o| o.as_object_mut())
        .expect("options object");
    if !already {
        opts.insert("rcloneCryptEnabled".into(), Value::Bool(true));
        if let Some(ov) = overlay {
            if let Some(scope) = ov.get("remoteScope").and_then(|v| v.as_str()) {
                opts.insert(
                    "rcloneCryptOverlayScope".into(),
                    Value::String(scope.to_string()),
                );
            }
            if let Some(mode) = ov.get("filenameEncryption").and_then(|v| v.as_str()) {
                opts.insert(
                    "rcloneCryptFilenameEncryption".into(),
                    Value::String(mode.to_string()),
                );
            }
            if let Some(dir) = ov.get("directoryNameEncryption").and_then(|v| v.as_bool()) {
                opts.insert(
                    "rcloneCryptDirectoryNameEncryption".into(),
                    Value::Bool(dir),
                );
            }
        }
    }
    // A profile with no id has nothing in the vault; it still goes through
    // `put_stored_crypt_secrets`, which clears a stale problem note.
    let stored = |key: String| {
        if id.is_empty() {
            return None;
        }
        let user = user?;
        #[cfg(test)]
        if let Some(active) = CRYPT_EXPORT_ACTIVE_SWITCH.with(|c| c.get()) {
            // The export may have captured its account before this read;
            // the active one may have moved. The fixture re-points it so a
            // read that followed the active account instead of `user`
            // picks up the wrong secrets.
            let _ = crate::user_partitions::cli_set_active_user(store, active);
        }
        resolve_export_secret(store, Some(user), &key)
            .ok()
            .flatten()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    };
    let password = stored(format!("aerocrypt_overlay_pw_{}", id));
    let salt = stored(format!("aerocrypt_overlay_salt_{}", id));
    // The forms the vault holds them in: the binding's record, or the rule for
    // a binding the rclone importer wrote before forms were recorded.
    let profile = json!({
        "aeroCryptOverlay": overlay.cloned().unwrap_or(Value::Null),
        "options": Value::Object(opts.clone()),
    });
    let forms = crate::rclone_crypt::crypt_secret_forms(&profile);
    put_stored_crypt_secrets(opts, password, salt, forms);
}

/// Puts the overlay password and salt read from the vault on `opts`, where the
/// rclone export obscures them, unless the options already carry their own.
/// They are read in the form the vault holds them in (`forms`, the same reading
/// the key derivation uses): exported as stored, a value held obscured was
/// obscured a second time and rclone derived a different key from AeroFTP's.
/// A secret that cannot be read safely is not exported; the reason goes in
/// `rcloneCryptSecretProblem`, which makes the export refuse the crypt remote.
fn put_stored_crypt_secrets(
    opts: &mut serde_json::Map<String, Value>,
    password: Option<String>,
    salt: Option<String>,
    forms: (
        Option<crate::rclone_crypt::CryptSecretForm>,
        Option<crate::rclone_crypt::CryptSecretForm>,
    ),
) {
    // Only this call decides whether the stored secrets can be exported: a
    // note an earlier run left in the options is not this run's answer.
    opts.remove("rcloneCryptSecretProblem");
    // The same test the rclone writer applies (`append_crypt_remote_section`):
    // an option it writes (any non-empty value, spaces included) is the
    // secret; one it would leave out must not hide the vault's.
    let has = |opts: &serde_json::Map<String, Value>, key: &str| {
        opts.get(key)
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    };
    if !has(opts, "rcloneCryptPassword") {
        match password.map(|pw| crate::rclone_crypt::resolve_crypt_password(&pw, forms.0)) {
            Some(Ok(pw)) if !pw.is_empty() => {
                opts.insert("rcloneCryptPassword".into(), Value::String(pw));
            }
            Some(Err(why)) => {
                opts.insert("rcloneCryptSecretProblem".into(), Value::String(why));
            }
            _ => {}
        }
    }
    if !has(opts, "rcloneCryptPassword2") {
        // An empty reveal is rclone's omitted salt: leave `password2` out.
        match salt.map(|salt| crate::rclone_crypt::resolve_crypt_salt(&salt, forms.1)) {
            Some(Ok(salt)) if !salt.is_empty() => {
                opts.insert("rcloneCryptPassword2".into(), Value::String(salt));
            }
            Some(Err(why)) => {
                opts.insert("rcloneCryptSecretProblem".into(), Value::String(why));
            }
            _ => {}
        }
    }
}

/// Export the GUI's selected profiles to a third-party config file.
/// Profiles whose protocol the target tool cannot carry are filtered
/// out and reported in `skipped` (the "filter by support" contract);
/// secrets are pulled from the vault only when `include_credentials`.
#[tauri::command]
pub async fn export_bridge_config(
    source: String,
    servers_json: String,
    include_credentials: bool,
    file_path: String,
    account_id: Option<i64>,
) -> Result<Value, String> {
    let store = CredentialStore::from_cache();
    // Bind the export to the account the caller read the list under, for BOTH
    // a captured id and `None`: with the vault open, any mismatch between the
    // caller's capture and the account active NOW refuses the export
    // (ACCOUNT_CHANGED) BEFORE any file is written, so one account's profile
    // selection can never be paired with another account's secrets. In
    // particular `None` while an account is active is refused: the caller read
    // a legacy list, and the export must not pair it with the newly active
    // account's secrets. The validated owner is passed down, so every vault
    // read in this export uses that exact owner and never re-captures the
    // active user.
    let validated_owner: Option<i64> = if let Some(st) = store.as_ref() {
        let active = crate::user_partitions::cli_get_active_user(st)?.map(|u| u.id);
        if active != account_id {
            return Err(crate::user_partitions::ACCOUNT_CHANGED.to_string());
        }
        account_id
    } else {
        account_id
    };
    export_bridge_profiles_for_owner(
        &source,
        &servers_json,
        include_credentials,
        &file_path,
        store.as_ref(),
        validated_owner,
        |user, id| {
            store
                .as_ref()
                .and_then(|st| vault_export_password_for_user(st, user, id))
        },
    )
    .await
}

/// Resolve one bridge-export secret through the account captured for this
/// export run: the captured account's own partition (owner-aware, like the
/// session-token path), or the legacy vault keys only when the run started
/// with no account, failing closed if an account has appeared since. Every
/// vault read in one export goes through here, so a mid-export account switch
/// cannot pair one account's secrets with another account's profile.
fn resolve_export_secret(
    store: &CredentialStore,
    user: Option<i64>,
    key: &str,
) -> Result<Option<zeroize::Zeroizing<String>>, String> {
    match user {
        Some(uid) => {
            crate::user_partitions::resolve_credential_for_user_owner_aware(store, uid, key)
        }
        None => crate::user_partitions::resolve_legacy_only_credential_checked(store, key),
    }
}

/// The password the vault holds for the profile with id `id`, read through the
/// account captured for this export run (`user`), stored as a JSON credential
/// blob (`{"password": "..."}`) or a bare string. MUV-3: per-user store with
/// vault fallback, owner-aware.
fn vault_export_password_for_user(
    store: &CredentialStore,
    user: Option<i64>,
    id: &str,
) -> Option<String> {
    let stored = resolve_export_secret(store, user, &format!("server_{}", id))
        .ok()
        .flatten()
        .map(|s| s.to_string())?;
    // A structured record carries its password under a credential key; a
    // bare stored password is the password itself, quotes included, read
    // through the same parser every other reader of this entry uses.
    let pw = crate::profile_loader::parse_server_credential(&stored, "").1;
    Some(pw).filter(|pw| !pw.is_empty())
}

/// [`export_bridge_config`] with the vault passed in: `store` for what the
/// rclone export injects into options, `secret_for` for each profile's
/// password by id. Captures the account once per export run, like the
/// production caller used to; only the tests call this directly now, since
/// `export_bridge_config` passes its validated owner to
/// [`export_bridge_profiles_for_owner`] instead.
#[cfg(test)]
async fn export_bridge_profiles(
    source: &str,
    servers_json: &str,
    include_credentials: bool,
    file_path: &str,
    store: Option<&CredentialStore>,
    secret_for: impl Fn(Option<i64>, &str) -> Option<String> + Send + Sync,
) -> Result<Value, String> {
    // Capture the account ONCE per export run and read every secret through
    // it: the token injection and the password below used to re-resolve the
    // active account each, so a switch mid-export could pair one account's
    // session token with another account's password for the same profile id.
    // With no account at capture the legacy keys only are read, and an
    // account appearing before the reads refuses the export.
    let read_user: Option<i64> = match store.and_then(|st| {
        crate::user_partitions::cli_get_active_user(st)
            .ok()
            .flatten()
            .map(|u| u.id)
    }) {
        Some(uid) => Some(uid),
        None => {
            if let Some(st) = store {
                if crate::user_partitions::cli_get_active_user(st)?.is_some() {
                    return Err(crate::user_partitions::ACCOUNT_CHANGED.to_string());
                }
                Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT)
            } else {
                None
            }
        }
    };
    export_bridge_profiles_for_owner(
        source,
        servers_json,
        include_credentials,
        file_path,
        store,
        read_user,
        secret_for,
    )
    .await
}

/// [`export_bridge_profiles`] with the account owner already validated by the
/// caller (`export_bridge_config` checks it against the active account before
/// any file is written): every vault read in the export uses exactly this
/// `owner` and NEVER re-captures the active user, so an account switch
/// mid-export cannot pair one account's secrets with another account's list.
/// A vault-open run with `owner == None` is a confirmed legacy run.
async fn export_bridge_profiles_for_owner(
    source: &str,
    servers_json: &str,
    include_credentials: bool,
    file_path: &str,
    store: Option<&CredentialStore>,
    owner: Option<i64>,
    secret_for: impl Fn(Option<i64>, &str) -> Option<String> + Send + Sync,
) -> Result<Value, String> {
    known(source)?;
    let read_user: Option<i64> = match (store.is_some(), owner) {
        (true, Some(uid)) => Some(uid),
        (true, None) => Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT),
        (false, _) => None,
    };
    let supported = bridge_supported_protocols(source);
    let (ext, _) = bridge_export_format(source).unwrap_or(("txt", ""));

    let path = Path::new(file_path);
    if path.to_string_lossy().contains("..") {
        return Err("Invalid path: directory traversal not allowed".to_string());
    }
    let got_ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if got_ext != ext {
        return Err(format!("Invalid file extension. Expected .{ext}"));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            return Err("Destination directory does not exist".to_string());
        }
    }

    let raw: Vec<Value> =
        serde_json::from_str(servers_json).map_err(|e| format!("Invalid server data: {e}"))?;

    // What an exporter reports back: the count it wrote and, for the ones
    // that can refuse a profile, the profiles it refused, so the caller shows
    // them beside the ones the protocol filter dropped instead of counting a
    // remote that was never written. Shared with the CLI.
    use crate::bridge_shared::ExportReport;

    // Each arm builds the typed Vec for that source, filtering by the
    // supported-protocol set and resolving `server_<id>` secrets.
    macro_rules! run_export {
        ($ty:path, $f:path) => {{
            let mut typed: Vec<$ty> = Vec::new();
            let mut passwords: HashMap<String, String> = HashMap::new();
            let mut skipped: Vec<Value> = Vec::new();
            // A secret the rclone export injects into the options (an OAuth
            // token, the native Proton Drive session) is a credential in the
            // written file as much as a password is.
            let mut injected_secret = false;
            for entry in &raw {
                let name = entry
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let id = entry
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    // Every format names its entries after the profile, so
                    // there is nothing to write it under: say so, as the CLI
                    // does, rather than drop it.
                    let label = if id.is_empty() { "(unnamed)" } else { id.as_str() };
                    skipped.push(json!({ "name": label, "reason": "profile has no name" }));
                    continue;
                }
                let proto = entry
                    .get("protocol")
                    .and_then(|v| v.as_str())
                    .unwrap_or("ftp")
                    .to_string();
                if !supported.contains(&proto.as_str()) {
                    let reason = crate::bridge_shared::bridge_export_refusal(source, &proto)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!("protocol {} not exportable to {}", proto, source)
                        });
                    skipped.push(json!({ "name": name, "reason": reason }));
                    continue;
                }
                // The start folder as the profile opens it, for every source.
                let mut filled_entry = match with_filled_start_folders(entry) {
                    Ok(filled) => filled,
                    Err(reason) => {
                        skipped.push(json!({ "name": name, "reason": reason }));
                        continue;
                    }
                };
                // rclone opens it through an alias written from this option,
                // for the protocols the shared function names (the CLI export
                // calls the same one). A folder is no secret: it goes out
                // without credentials and with the vault locked too.
                if source == "rclone" {
                    let mut opts = filled_entry.get("options").cloned();
                    let start = filled_entry.get("initialPath").and_then(|v| v.as_str());
                    inject_rclone_path_export_options(&mut opts, &proto, start);
                    if let Some(o) = opts {
                        filled_entry["options"] = o;
                    }
                }
                let entry = &filled_entry;
                // #128-D: rclone OAuth-token exports need the vaulted token plus
                // the BYO client_id/secret injected into `options` before the
                // entry is deserialized, so `export_rclone` can emit a usable,
                // refreshable remote. Other sources are untouched.
                let injected_entry;
                let entry: &Value = if source == "rclone" && include_credentials {
                    let mut e = without_private_export_options(entry);
                    if let Some(st) = store {
                        let id = e
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let mut opts = e.get("options").cloned();
                        let before = opts.clone();
                        if let Err(reason) =
                            inject_rclone_oauth_export_options(&mut opts, st, read_user, &proto, &id)
                        {
                            skipped.push(json!({ "name": name, "reason": reason }));
                            continue;
                        }
                        inject_rclone_filen_export_options(&mut opts, st, read_user, &proto, &id);
                        inject_rclone_proton_export_options(&mut opts, st, read_user, &proto, &id);
                        inject_rclone_onedrive_export_options(&mut opts, st, read_user, &proto, &id);
                        let initial_path = e.get("initialPath").and_then(|v| v.as_str());
                        inject_rclone_zoho_export_options(&mut opts, &proto, initial_path);
                        if proto == "zohoworkdrive" {
                            ensure_zoho_rclone_root_folder(&mut opts, &id, read_user).await;
                        }
                        inject_rclone_crypt_export_options(
                            &mut opts,
                            st,
                            read_user,
                            &id,
                            e.get("aeroCryptOverlay"),
                        );
                        injected_secret |= options_gained_a_secret(before.as_ref(), opts.as_ref());
                        if let Some(o) = opts {
                            e["options"] = o;
                        }
                    }
                    injected_entry = e;
                    &injected_entry
                } else if include_credentials {
                    let mut e = without_private_export_options(entry);
                    if source == "aws" || source == "kopia" {
                        let requires_stored_token = e
                            .get("hasStoredSessionToken")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let mut opts = e.get("options").cloned();
                        let before = opts.clone();
                        let has_inline_token = opts
                            .as_ref()
                            .and_then(|o| o.as_object())
                            .and_then(|o| o.get("sessionToken"))
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.trim().is_empty());
                        if let Some(st) = store {
                            if let Err(reason) = inject_aws_session_token_export_option_for_user(
                                &mut opts,
                                st,
                                read_user,
                                &proto,
                                &id,
                                requires_stored_token,
                            ) {
                                skipped.push(json!({ "name": name, "reason": reason }));
                                continue;
                            }
                            injected_secret |=
                                options_gained_a_secret(before.as_ref(), opts.as_ref());
                            if let Some(o) = opts {
                                e["options"] = o;
                            }
                        } else if proto == "s3" && requires_stored_token && !has_inline_token {
                            skipped.push(json!({
                                "name": name,
                                "reason": "the credential vault is locked, so its saved AWS session token cannot be read"
                            }));
                            continue;
                        }
                    }
                    injected_entry = e;
                    &injected_entry
                } else {
                    // Review L10: a secret an older import left in `options`
                    // (the load-time crypt migration refuses a profile whose
                    // crypt password is empty, and keeps its salt there) is
                    // still a credential, and this export has none.
                    let mut e = without_private_export_options(entry);
                    if let Some(o) =
                        crate::rclone_import::options_without_secrets(e.get("options"))
                    {
                        e["options"] = o;
                    }
                    injected_entry = e;
                    &injected_entry
                };
                // By id, the key the secret is read under: by name, two
                // profiles of one name both went out with the second one's.
                let secret = if include_credentials && !id.is_empty() {
                    secret_for(read_user, &id)
                } else {
                    None
                };
                // Telnyx: the vault secret is the API key, which the target
                // tool takes as its access key id. Without credentials the
                // access key goes out empty, never the label nor the key.
                let mut entry = entry.clone();
                let secret = match crate::bridge_shared::telnyx_export_credentials(
                    &entry,
                    include_credentials,
                    secret.as_deref(),
                ) {
                    Some((access_key, _)) if include_credentials && access_key.is_empty() => {
                        skipped.push(json!({
                            "name": name,
                            "reason": crate::bridge_shared::TELNYX_KEY_MISSING,
                        }));
                        continue;
                    }
                    Some((access_key, telnyx_secret)) => {
                        entry["username"] = Value::String(access_key);
                        telnyx_secret
                    }
                    None => secret,
                };
                let one: $ty = serde_json::from_value(entry)
                    .map_err(|e| format!("Invalid server data: {e}"))?;
                if include_credentials && matches!(source, "aws" | "kopia") {
                    // The AWS and Kopia formats reject a section without its
                    // secret (the AWS importer skips key-only sections), so a
                    // credential-enabled row is accepted only with a nonempty
                    // profile id AND a resolved password; anything else is
                    // skipped, never written and counted as exported.
                    match secret {
                        Some(pw) => {
                            passwords.insert(id, pw);
                        }
                        None => {
                            skipped.push(json!({
                                "name": name,
                                "reason": "no secret in the vault for this profile; the target format cannot carry a section without one"
                            }));
                            continue;
                        }
                    }
                } else if let Some(pw) = secret {
                    passwords.insert(id, pw);
                }
                typed.push(one);
            }
            if typed.is_empty() {
                return Ok(json!({
                    "exported": 0,
                    "total": 0,
                    "skipped": skipped,
                    "warnings": [],
                    "filePath": file_path,
                    "includesCredentials": false,
                }));
            }
            let total = typed.len();
            // Two kinds of "skipped" reach the same list: the protocol filter
            // above, and the exporter itself refusing a profile it cannot write
            // (an unaddressable Zoho region, a crypt name already taken). The
            // second used to be invisible here and counted as exported.
            let (exported, refused, warnings, written_path) = $f(&typed, &passwords, path)
                .map_err(|e| e.to_string())?
                .into_export_parts();
            let reported_path = written_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| file_path.to_string());
            skipped.extend(
                refused
                    .into_iter()
                    .map(|(name, reason)| json!({ "name": name, "reason": reason })),
            );
            let warnings: Vec<Value> = warnings
                .into_iter()
                .map(|(name, reason)| json!({ "name": name, "reason": reason }))
                .collect();
            json!({
                "exported": exported,
                "total": total,
                "skipped": skipped,
                "warnings": warnings,
                "filePath": reported_path,
                "includesCredentials": !passwords.is_empty() || injected_secret,
            })
        }};
    }

    let out = match source {
        "aws" => run_export!(
            aws_credentials_import::AwsExportServer,
            aws_credentials_import::export_aws_credentials
        ),
        "ssh" => run_export!(
            ssh_config_import::SshExportServer,
            ssh_config_import::export_ssh_config
        ),
        "mc" => run_export!(mc_import::McExportServer, mc_import::export_mc),
        "cyberduck" => run_export!(
            cyberduck_import::CyberduckExportServer,
            cyberduck_import::export_cyberduck
        ),
        "s3cmd" => run_export!(s3cmd_import::S3cmdExportServer, s3cmd_import::export_s3cmd),
        "lftp" => run_export!(lftp_import::LftpExportServer, lftp_import::export_lftp),
        "putty" => run_export!(putty_import::PuttyExportServer, putty_import::export_putty),
        "mobaxterm" => run_export!(
            mobaxterm_import::MobaxtermExportServer,
            mobaxterm_import::export_mobaxterm
        ),
        "dreamweaver" => run_export!(
            dreamweaver_import::DreamweaverExportServer,
            dreamweaver_import::export_dreamweaver
        ),
        "kopia" => run_export!(kopia_import::KopiaExportServer, kopia_import::export_kopia),
        "duplicacy" => run_export!(
            duplicacy_import::DuplicacyExportServer,
            duplicacy_import::export_duplicacy
        ),
        "restic" => run_export!(
            restic_import::ResticExportServer,
            restic_import::export_restic
        ),
        "rclone" => run_export!(
            rclone_import::RcloneExportServer,
            rclone_import::export_rclone
        ),
        "winscp" => run_export!(
            winscp_import::WinScpExportServer,
            winscp_import::export_winscp
        ),
        "filezilla" => run_export!(
            filezilla_import::FileZillaExportServer,
            filezilla_import::export_filezilla
        ),
        other => return Err(format!("unknown export source: {other}")),
    };
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_imported_filen_key_moves_to_the_vault_and_leaves_the_options() {
        // Issue #230, through the rclone import itself: the window and the
        // saved profile never carry the key.
        let obscured = crate::rclone_import::obscure_password("FILEN-KEY-1").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("rclone.conf");
        std::fs::write(
            &conf,
            format!("[f]\ntype = filen\nemail = a@example.test\napi_key = {obscured}\n"),
        )
        .unwrap();
        let result = crate::rclone_import::import_rclone(&conf).unwrap();
        let value = serde_json::to_value(&result).unwrap();
        let mut server = value["servers"][0].clone();
        assert_eq!(
            server
                .pointer("/options/filen_api_key")
                .and_then(|v| v.as_str()),
            Some("FILEN-KEY-1")
        );
        let id = server["id"].as_str().unwrap().to_string();

        let mut vault = HashMap::new();
        move_imported_filen_api_key(&mut server, |k, v| {
            vault.insert(k.to_string(), v.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(vault[&format!("filen_api_key_{id}")], "FILEN-KEY-1");
        assert!(server.pointer("/options/filen_api_key").is_none());
        assert_eq!(server["hasStoredFilenApiKey"], true);
        assert!(!server.to_string().contains("FILEN-KEY-1"));

        // A failed write still takes the key out of the options, and does not
        // claim it was stored.
        let mut server = value["servers"][0].clone();
        let err = move_imported_filen_api_key(&mut server, |_, _| Err("locked".into()));
        assert!(err.is_err());
        assert!(server.pointer("/options/filen_api_key").is_none());
        assert!(server.get("hasStoredFilenApiKey").is_none());
        assert!(!server.to_string().contains("FILEN-KEY-1"));

        // A profile with no id has nowhere to keep it: said, not dropped.
        let mut server = value["servers"][0].clone();
        server.as_object_mut().unwrap().remove("id");
        let err = move_imported_filen_api_key(&mut server, |_, _| Ok(())).unwrap_err();
        assert!(err.contains("no id"), "{err}");
        assert!(server.pointer("/options/filen_api_key").is_none());
        assert!(server.get("hasStoredFilenApiKey").is_none());

        // Through the import the window commits: the response it builds the
        // saved profiles from carries the flag only after a stored key, and
        // never the key itself.
        let mut vault = HashMap::new();
        let mut write = |k: &str, v: &str| -> Result<(), String> {
            vault.insert(k.to_string(), v.to_string());
            Ok(())
        };
        let response =
            finish_bridge_import("rclone", &value, Vec::new(), Some(&mut write)).unwrap();
        let committed = &response["servers"][0];
        assert_eq!(committed["id"].as_str(), Some(id.as_str()));
        assert_eq!(committed["hasStoredFilenApiKey"], true);
        assert!(committed.pointer("/options/filen_api_key").is_none());
        assert!(!response.to_string().contains("FILEN-KEY-1"));
        assert_eq!(vault[&format!("filen_api_key_{id}")], "FILEN-KEY-1");
        assert_eq!(response["warnings"], json!([]));

        // A failed write and a locked vault: no flag, no key, and a warning
        // that names the profile and what the vault answered.
        let mut refuse = |k: &str, _: &str| -> Result<(), String> {
            if k.starts_with("filen_api_key_") {
                Err("disk full".into())
            } else {
                Ok(())
            }
        };
        let failed = finish_bridge_import("rclone", &value, Vec::new(), Some(&mut refuse)).unwrap();
        let locked = finish_bridge_import("rclone", &value, Vec::new(), None).unwrap();
        for (response, reason) in [
            (&failed, "disk full"),
            (&locked, "the credential vault is locked"),
        ] {
            let committed = &response["servers"][0];
            assert_eq!(committed["hasStoredFilenApiKey"], false, "{reason}");
            assert!(
                committed.pointer("/options/filen_api_key").is_none(),
                "{reason}"
            );
            assert!(!response.to_string().contains("FILEN-KEY-1"), "{reason}");
            let warning = &response["warnings"][0];
            assert_eq!(warning["name"], committed["name"], "{reason}");
            let text = warning["reason"].as_str().unwrap_or_default();
            assert!(
                text.contains("its Filen API key was not stored") && text.contains(reason),
                "{text}"
            );
        }
    }

    #[test]
    fn private_export_options_never_come_from_the_caller() {
        let entry = json!({
            "id": "x",
            "options": {
                "__aeroftp_oauth_token": "{}",
                "__aeroftp_oauth_client_id": "app",
                "__aeroftp_oauth_client_secret": "secret",
                "region": "eu"
            }
        });
        let cleaned = without_private_export_options(&entry);
        assert_eq!(cleaned["options"], json!({ "region": "eu" }));
    }

    /// The GUI Export greys out a profile whose protocol is not in
    /// `supportedProtocols` and, for FileLu, used to say the tool does not
    /// support it: rclone does, with a secret the vault lacks. The reason has
    /// to reach the panel, which filters before any export runs. Proton Drive
    /// is no longer refused as a protocol: the exporter skips a CLI profile
    /// with its own reason.
    /// The export result says the file carries credentials when the rclone
    /// injection wrote one (an OAuth token, the native Proton session), not
    /// only when a password was resolved: a Proton export reported
    /// `includesCredentials: false` with the session in the file (found live
    /// by L2 Debby).
    #[test]
    fn an_injected_token_or_session_counts_as_a_credential() {
        let plain = json!({ "proton_mode": "native" });
        let with_session = json!({ "proton_mode": "native", "proton_native_session": "{}" });
        assert!(options_gained_a_secret(Some(&plain), Some(&with_session)));
        let with_token = json!({ "__aeroftp_oauth_token": "{}" });
        assert!(options_gained_a_secret(None, Some(&with_token)));
        let with_drive = json!({ "onedrive_drive_id": "b!x" });
        assert!(!options_gained_a_secret(None, Some(&with_drive)));
        assert!(!options_gained_a_secret(Some(&plain), Some(&plain)));
        assert!(!options_gained_a_secret(None, None));
    }

    #[tokio::test]
    async fn rclone_source_meta_carries_the_export_refusal_reasons() {
        let meta = bridge_source_meta("rclone".to_string()).await.unwrap();
        let refusals = meta["exportRefusals"].as_object().expect("exportRefusals");
        let reason = refusals["filelu"].as_str().unwrap_or_default();
        assert_eq!(
            Some(reason),
            crate::bridge_shared::bridge_export_refusal("rclone", "filelu")
        );
        assert!(refusals.get("proton").is_none());
        let winscp = bridge_source_meta("winscp".to_string()).await.unwrap();
        assert_eq!(winscp["exportRefusals"], json!({}));
    }

    /// The rclone importer reports a password it left out in `warnings`. The
    /// GUI import rebuilds its response from the parsed result, and once kept
    /// only the servers, the skipped remotes, the path and the count: the
    /// profile reached the panel with no secret and no reason.
    #[test]
    fn a_secret_that_could_not_be_stored_reaches_the_warnings() {
        let parsed = json!({ "warnings": [{ "name": "parsed", "reason": "from the parser" }] });
        let response = bridge_import_response(
            &parsed,
            Vec::new(),
            1,
            vec![json!({ "name": "box1", "reason": "its password was not stored: test" })],
            Vec::new(),
        );
        let warnings = response["warnings"].as_array().expect("warnings list");
        assert_eq!(warnings.len(), 2, "{response}");
        assert_eq!(warnings[0]["name"], "parsed");
        assert_eq!(warnings[1]["name"], "box1");
        assert_eq!(warnings[1]["reason"], "its password was not stored: test");
    }

    #[test]
    fn bridge_import_response_carries_the_rclone_import_warnings() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("rclone.conf");
        std::fs::write(
            &config,
            "[box1]\ntype = ftp\nhost = ftp.example.com\nuser = demo\npass = S3cr3tPass!\n",
        )
        .unwrap();
        let result = crate::rclone_import::import_rclone(&config).unwrap();
        let parsed = serde_json::to_value(&result).unwrap();

        let response = bridge_import_response(
            &parsed,
            Vec::new(),
            result.servers.len(),
            Vec::new(),
            Vec::new(),
        );

        let warnings = response["warnings"].as_array().expect("warnings list");
        assert_eq!(warnings.len(), 1, "{response}");
        assert_eq!(warnings[0]["name"], "box1");
        assert!(
            warnings[0]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("imported without")),
            "{response}"
        );
    }

    #[test]
    fn imported_koofr_crypt_becomes_a_bound_profile_with_optional_salt() {
        for salt in ["", "test salt"] {
            let root = tempfile::tempdir().unwrap();
            let config = root.path().join("rclone.conf");
            let password = crate::rclone_import::obscure_password("test password").unwrap();
            let salt_line = if salt.is_empty() {
                String::new()
            } else {
                format!(
                    "password2 = {}\n",
                    crate::rclone_import::obscure_password(salt).unwrap()
                )
            };
            std::fs::write(&config, format!("[base]\ntype = koofr\nuser = test@example.com\n[encrypted]\ntype = crypt\nremote = base:encrypted\npassword = {password}\n{salt_line}")).unwrap();
            let result = crate::rclone_import::import_rclone(&config).unwrap();
            assert_eq!(result.servers.len(), 2);
            let profile = result
                .servers
                .iter()
                .find(|s| s.name == "encrypted")
                .unwrap();
            let mut value = serde_json::to_value(profile).unwrap();
            let mut secrets = std::collections::HashMap::new();
            materialize_imported_crypt_overlay(&mut value, |key, secret| {
                secrets.insert(key.to_string(), secret.to_string());
                Ok(())
            })
            .unwrap();
            assert_eq!(value["aeroCryptOverlay"]["kind"], "rclone-crypt");
            assert_eq!(value["aeroCryptOverlay"]["remoteScope"], "/encrypted");
            assert_eq!(value["hasStoredAeroCryptPassword"], true);
            assert_eq!(value["hasStoredAeroCryptSalt"], !salt.is_empty());
            assert!(value.pointer("/options/rcloneCryptPassword").is_none());
            assert!(value.pointer("/options/rcloneCryptPassword2").is_none());
            // Stored as the importer revealed it, and recorded as clear.
            assert_eq!(
                secrets[&format!("aerocrypt_overlay_pw_{}", profile.id)],
                "test password"
            );
            assert_eq!(value["aeroCryptOverlay"]["passwordForm"], "clear");
            assert_eq!(value["aeroCryptOverlay"]["saltForm"], "clear");
            assert_eq!(secrets.len(), if salt.is_empty() { 1 } else { 2 });
        }
    }

    /// The vault used to receive the password and salt the importer had
    /// already revealed, and unlock revealed them again. A salt of the shape
    /// rclone generates (128 bits, 22 URL-safe base64 characters) revealed to
    /// nothing the second time, so the overlay used rclone's default salt.
    ///
    /// Reference from rclone v1.75.1: `rclone config create vault crypt
    /// remote=base:/x password=crypt-pass-954 password2=hD1lB5uyIChoDFqhaHOsUg
    /// --obscure` wrote the two values below, and `rclone cryptdecode
    /// --reverse vault: folder` answered `bu0kfp899vj96b47st9mvbn5dc` (with the
    /// default salt, `j754ec0khao27qjaq7dr6huegc`).
    #[test]
    fn an_imported_crypt_remote_derives_the_key_rclone_derives() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("rclone.conf");
        std::fs::write(
            &config,
            "[base]\ntype = sftp\nhost = sftp.example.com\nuser = demo\n\n\
             [vault]\ntype = crypt\nremote = base:/x\n\
             password = vptfkxjKpq_BxYvbKzDYAORTe1RvJGAE8kGhWi4a\n\
             password2 = iQwG532z5OxQIsKkylhPJz9CJqbo_Adnj8GM3CmWmp-rQBcBNnI\n",
        )
        .unwrap();
        let result = crate::rclone_import::import_rclone(&config).unwrap();
        let profile = result.servers.iter().find(|s| s.name == "vault").unwrap();
        let mut value = serde_json::to_value(profile).unwrap();
        let mut secrets = std::collections::HashMap::new();
        materialize_imported_crypt_overlay(&mut value, |key, secret| {
            secrets.insert(key.to_string(), secret.to_string());
            Ok(())
        })
        .unwrap();

        // As every reader does: the forms from the binding, then the key.
        let (password_form, salt_form) = crate::rclone_crypt::crypt_secret_forms(&value);
        let (name_key, _, name_tweak) = crate::rclone_crypt::derive_keys_with_forms(
            &secrets[&format!("aerocrypt_overlay_pw_{}", profile.id)],
            password_form,
            &secrets[&format!("aerocrypt_overlay_salt_{}", profile.id)],
            salt_form,
        )
        .unwrap();
        assert_eq!(
            crate::rclone_crypt::encrypt_name(&name_key, &name_tweak, "folder").unwrap(),
            "bu0kfp899vj96b47st9mvbn5dc"
        );
    }

    /// Profiles `aeroftp-cli import rclone --apply` wrote kept the crypt
    /// password and salt in clear in their options, with no binding. They move
    /// to the vault and a binding once, and only when every secret reads back:
    /// a failed or unverified write leaves the profile exactly as it was.
    #[test]
    fn legacy_rclone_crypt_options_move_once_and_only_when_verified() {
        use std::cell::RefCell;
        use std::collections::HashMap;
        let legacy = || {
            json!({
                "id": "srv_legacy", "name": "legacy", "initialPath": "/enc",
                "options": {
                    "rcloneCryptEnabled": true,
                    "rcloneCryptPassword": "crypt-pass-954",
                    "rcloneCryptPassword2": "hD1lB5uyIChoDFqhaHOsUg",
                    "rcloneCryptRemote": "base:/enc",
                    "rcloneCryptOverlayName": "vault"
                }
            })
        };

        let vault = RefCell::new(HashMap::<String, String>::new());
        let writes = RefCell::new(0usize);
        let store = |k: &str, v: &str| {
            *writes.borrow_mut() += 1;
            vault.borrow_mut().insert(k.to_string(), v.to_string());
            Ok(())
        };
        let read = |k: &str| vault.borrow().get(k).cloned();

        let mut profile = legacy();
        assert_eq!(
            migrate_legacy_rclone_crypt_options(&mut profile, store, read),
            Ok(true)
        );
        assert!(profile.pointer("/options/rcloneCryptPassword").is_none());
        assert!(profile.pointer("/options/rcloneCryptPassword2").is_none());
        assert_eq!(profile["aeroCryptOverlay"]["passwordForm"], "clear");
        assert_eq!(profile["aeroCryptOverlay"]["saltForm"], "clear");
        assert_eq!(
            vault.borrow()["aerocrypt_overlay_pw_srv_legacy"],
            "crypt-pass-954"
        );
        assert_eq!(
            vault.borrow()["aerocrypt_overlay_salt_srv_legacy"],
            "hD1lB5uyIChoDFqhaHOsUg"
        );

        // A second run finds nothing to move and writes nothing.
        let before = *writes.borrow();
        assert_eq!(
            migrate_legacy_rclone_crypt_options(&mut profile, store, read),
            Ok(false)
        );
        assert_eq!(*writes.borrow(), before);

        // The salt write fails after the password went in: nothing changes.
        let mut profile = legacy();
        let failing = |k: &str, _: &str| {
            if k.contains("salt") {
                Err("disk full".to_string())
            } else {
                Ok(())
            }
        };
        assert!(migrate_legacy_rclone_crypt_options(&mut profile, failing, read).is_err());
        assert_eq!(profile, legacy());

        // A write that does not read back is a failure too.
        let mut profile = legacy();
        let wrong = |_: &str| Some("something else".to_string());
        let err =
            migrate_legacy_rclone_crypt_options(&mut profile, |_, _| Ok(()), wrong).unwrap_err();
        assert!(err.contains("did not read back"), "{err}");
        assert_eq!(profile, legacy());

        // An empty password is refused with the reason, nothing written.
        let empty = || {
            let mut p = legacy();
            p["options"]["rcloneCryptPassword"] = json!("");
            p
        };
        let mut profile = empty();
        let before = *writes.borrow();
        let err = migrate_legacy_rclone_crypt_options(&mut profile, store, read).unwrap_err();
        assert!(err.contains("password is empty"), "{err}");
        assert_eq!(profile, empty());
        assert_eq!(*writes.borrow(), before);
    }

    /// The load hook both loaders share: nothing to move writes nothing; a move
    /// that applies to the stored list replaces the loader's copy with it; one
    /// that no longer applies (bound meanwhile) writes nothing, reports nothing
    /// and still hands the loader the stored list; a failed save is reported
    /// and the loader keeps what it read.
    #[test]
    fn crypt_migration_on_load_writes_only_what_applied() {
        use std::cell::RefCell;
        use std::collections::HashMap;
        let legacy = json!({
            "id": "a", "name": "alpha",
            "options": {
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": "crypt-pass-954",
                "rcloneCryptOverlayName": "vault"
            }
        });
        let plain = json!({"id": "c", "name": "plain"});
        let vault = RefCell::new(HashMap::<String, String>::new());
        let store = |k: &str, v: &str| {
            vault.borrow_mut().insert(k.to_string(), v.to_string());
            Ok(())
        };
        let read = |k: &str| vault.borrow().get(k).cloned();

        let mut profiles = vec![plain.clone()];
        let notes = migrate_legacy_rclone_crypt_on_load(&mut profiles, store, read, |_| {
            panic!("nothing to move, nothing to write")
        });
        assert!(notes.is_empty());

        let stored = RefCell::new(vec![legacy.clone(), plain.clone()]);
        let mut profiles = vec![legacy.clone(), plain.clone()];
        let notes = migrate_legacy_rclone_crypt_on_load(&mut profiles, store, read, |apply| {
            let mut current = stored.borrow().clone();
            if !apply(&mut current) {
                return Ok((stored.borrow().clone(), false));
            }
            *stored.borrow_mut() = current.clone();
            Ok((current, true))
        });
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(profiles, *stored.borrow());
        assert_eq!(profiles[0]["aeroCryptOverlay"]["passwordForm"], "clear");
        assert!(profiles[0]
            .pointer("/options/rcloneCryptPassword")
            .is_none());

        let mut bound = legacy.clone();
        bound["aeroCryptOverlay"] = json!({"enabled": true, "kind": "aerocrypt"});
        let mut profiles = vec![legacy.clone()];
        let notes = migrate_legacy_rclone_crypt_on_load(&mut profiles, store, read, |apply| {
            let stored = vec![bound.clone()];
            let mut current = stored.clone();
            assert!(
                !apply(&mut current),
                "a profile bound meanwhile is not merged"
            );
            Ok((stored, false))
        });
        assert!(notes.is_empty(), "{notes:?}");
        // The loader takes the stored list, not its stale snapshot: saving the
        // snapshot later would undo the binding made meanwhile.
        assert_eq!(profiles, vec![bound.clone()]);

        let mut profiles = vec![legacy.clone()];
        let notes = migrate_legacy_rclone_crypt_on_load(&mut profiles, store, read, |_| {
            Err("disk full".to_string())
        });
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("not saved") && notes[0].contains("disk full"),
            "{notes:?}"
        );
        assert_eq!(profiles, vec![legacy.clone()]);
    }

    /// The load-time migration re-reads the list before saving and applies
    /// only its own change: a rename saved meanwhile survives, and a profile
    /// bound meanwhile is left alone.
    #[test]
    fn migrated_crypt_profiles_merge_into_a_fresh_read_of_the_list() {
        use std::cell::RefCell;
        use std::collections::HashMap;
        let legacy = |id: &str, name: &str| {
            json!({
                "id": id, "name": name, "initialPath": "/enc",
                "options": {
                    "rcloneCryptEnabled": true,
                    "rcloneCryptPassword": "crypt-pass-954",
                    "rcloneCryptOverlayName": "vault"
                }
            })
        };
        let snapshot = vec![
            legacy("a", "alpha"),
            legacy("b", "beta"),
            json!({"id": "c", "name": "plain"}),
        ];
        let vault = RefCell::new(HashMap::<String, String>::new());
        let (moved, failed) = migrate_legacy_rclone_crypt_profiles(
            &snapshot,
            |k, v| {
                vault.borrow_mut().insert(k.to_string(), v.to_string());
                Ok(())
            },
            |k| vault.borrow().get(k).cloned(),
        );
        assert_eq!(moved.len(), 2);
        assert!(failed.is_empty());

        // Meanwhile: "a" renamed, "b" bound by the user.
        let mut current = snapshot.clone();
        current[0]["name"] = json!("alpha renamed");
        current[1]["aeroCryptOverlay"] = json!({ "enabled": true, "kind": "aerocrypt" });
        assert_eq!(merge_migrated_crypt_profiles(&mut current, &moved), 1);
        assert_eq!(current[0]["name"], "alpha renamed");
        assert_eq!(current[0]["aeroCryptOverlay"]["passwordForm"], "clear");
        assert!(current[0].pointer("/options/rcloneCryptPassword").is_none());
        assert_eq!(current[1]["aeroCryptOverlay"]["kind"], "aerocrypt");
        assert_eq!(current[2], json!({"id": "c", "name": "plain"}));
    }

    /// A crypt remote imported by 4.2.0: the vault holds the revealed values,
    /// the binding records no form, and the options keep the importer's
    /// `rcloneCryptOverlayName`. Read as clear, it gives rclone's key; guessed,
    /// the generated salt revealed to nothing.
    #[test]
    fn a_4_2_0_imported_crypt_binding_reads_as_clear() {
        let profile = json!({
            "id": "srv_420",
            "aeroCryptOverlay": {
                "enabled": true, "kind": "rclone-crypt", "remoteScope": "/x",
                "filenameEncryption": "standard", "directoryNameEncryption": true,
                "withHeader": false
            },
            "options": { "rcloneCryptEnabled": true, "rcloneCryptRemote": "base:/x",
                         "rcloneCryptOverlayName": "vault" }
        });
        let (password_form, salt_form) = crate::rclone_crypt::crypt_secret_forms(&profile);
        let (name_key, _, name_tweak) = crate::rclone_crypt::derive_keys_with_forms(
            "crypt-pass-954",
            password_form,
            "hD1lB5uyIChoDFqhaHOsUg",
            salt_form,
        )
        .unwrap();
        assert_eq!(
            crate::rclone_crypt::encrypt_name(&name_key, &name_tweak, "folder").unwrap(),
            "bu0kfp899vj96b47st9mvbn5dc"
        );
    }

    /// The rclone export reads a stored crypt secret in the form the binding
    /// records, as the key derivation does. Exported as stored, a value held
    /// obscured was obscured a second time, and a clear salt of the shape rclone
    /// generates was revealed to nothing; rclone then derived a different key
    /// from the one AeroFTP used. A secret recorded in no form that reads two
    /// ways is not exported at all.
    #[test]
    fn stored_crypt_secrets_are_exported_in_the_form_the_binding_records() {
        use crate::rclone_crypt::CryptSecretForm::{Clear, Obscured};
        let obscure = |s: &str| crate::rclone_import::obscure_password(s).unwrap();
        let generated_salt = "hD1lB5uyIChoDFqhaHOsUg";

        let mut opts = serde_json::Map::new();
        put_stored_crypt_secrets(
            &mut opts,
            Some(obscure("crypt-pass-954")),
            Some(obscure(generated_salt)),
            (Some(Obscured), Some(Obscured)),
        );
        assert_eq!(opts["rcloneCryptPassword"], "crypt-pass-954");
        assert_eq!(opts["rcloneCryptPassword2"], generated_salt);

        let mut opts = serde_json::Map::new();
        put_stored_crypt_secrets(
            &mut opts,
            Some("crypt-pass-954".to_string()),
            Some(generated_salt.to_string()),
            (Some(Clear), Some(Clear)),
        );
        assert_eq!(opts["rcloneCryptPassword"], "crypt-pass-954");
        assert_eq!(opts["rcloneCryptPassword2"], generated_salt);

        // No recorded form and a salt that reads two ways: nothing exported,
        // and the reason travels to the export, which refuses the remote.
        let mut opts = serde_json::Map::new();
        put_stored_crypt_secrets(
            &mut opts,
            Some("crypt-pass-954".to_string()),
            Some(generated_salt.to_string()),
            (None, None),
        );
        assert!(opts.get("rcloneCryptPassword2").is_none());
        assert!(opts["rcloneCryptSecretProblem"]
            .as_str()
            .unwrap()
            .contains("salt reads two ways"));

        // The options and the rclone writer agree on what a secret is: an
        // empty option leaves the vault's secret in, one of spaces only is
        // the secret itself, which the writer exports as it is.
        let mut opts = serde_json::Map::new();
        opts.insert("rcloneCryptPassword".into(), json!(""));
        put_stored_crypt_secrets(
            &mut opts,
            Some("crypt-pass-954".to_string()),
            None,
            (Some(Clear), Some(Clear)),
        );
        assert_eq!(opts["rcloneCryptPassword"], "crypt-pass-954");
        let mut opts = serde_json::Map::new();
        opts.insert("rcloneCryptPassword".into(), json!("   "));
        put_stored_crypt_secrets(
            &mut opts,
            Some("crypt-pass-954".to_string()),
            None,
            (Some(Clear), Some(Clear)),
        );
        assert_eq!(opts["rcloneCryptPassword"], "   ");

        // A problem note an earlier export left in the stored options is not
        // this export's answer: readable secrets clear it.
        let mut opts = serde_json::Map::new();
        opts.insert("rcloneCryptSecretProblem".into(), json!("stale"));
        put_stored_crypt_secrets(
            &mut opts,
            Some("crypt-pass-954".to_string()),
            Some(generated_salt.to_string()),
            (Some(Clear), Some(Clear)),
        );
        assert!(opts.get("rcloneCryptSecretProblem").is_none());
        assert_eq!(opts["rcloneCryptPassword2"], generated_salt);
    }

    #[test]
    fn imported_crypt_does_not_claim_a_stored_password_when_the_vault_write_fails() {
        let mut profile = json!({"id":"test", "options":{"rcloneCryptEnabled":true,"rcloneCryptPassword":"secret"}});
        assert!(materialize_imported_crypt_overlay(
            &mut profile,
            |_, _| Err("vault locked".into())
        )
        .is_err());
        assert!(profile.get("hasStoredAeroCryptPassword").is_none());
    }

    fn write_temp(name: &str, contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "aeroftp_bridge_test_{}_{}",
            std::process::id(),
            name
        ));
        std::fs::write(&path, contents).expect("write temp fixture");
        path
    }

    #[test]
    fn zoho_has_app_credentials_and_is_an_rclone_remote() {
        // The vault-facing map must carry Zoho: its app credentials are a
        // singleton the connect path reads, and leaving them behind made an
        // imported profile fail its first token refresh.
        assert_eq!(
            oauth_client_cred_key("zohoworkdrive"),
            Some("zohoworkdrive")
        );
        // rclone has a `zoho` backend, so the rclone-facing map must agree:
        // this predicate also gates "export this profile as a remote".
        assert_eq!(
            rclone_oauth_client_cred_key("zohoworkdrive"),
            Some("zohoworkdrive")
        );
        // Every other rclone-exportable OAuth provider answers the same on
        // both maps. 4shared is the remaining vault-only exception.
        for p in [
            "googledrive",
            "googlephotos",
            "dropbox",
            "onedrive",
            "box",
            "pcloud",
            "yandexdisk",
            "zohoworkdrive",
        ] {
            assert_eq!(
                oauth_client_cred_key(p),
                rclone_oauth_client_cred_key(p),
                "{p} must not diverge between the two maps"
            );
        }
        // 4shared still has no rclone backend: vault-facing yes, rclone-facing no.
        assert_eq!(oauth_client_cred_key("fourshared"), Some("fourshared"));
        assert_eq!(rclone_oauth_client_cred_key("fourshared"), None);
        // Jottacloud has no OAuth app at all (personal login token).
        assert_eq!(oauth_client_cred_key("jottacloud"), None);
        assert_eq!(oauth_client_cred_key("ftp"), None);
    }

    #[test]
    fn zoho_folder_id_from_initial_path_strips_one_leading_slash() {
        assert_eq!(
            zoho_folder_id_from_initial_path(Some("/fmip966f979e195e64ec78e6846976861eed5"))
                .as_deref(),
            Some("fmip966f979e195e64ec78e6846976861eed5")
        );
        assert_eq!(
            zoho_folder_id_from_initial_path(Some("fmip966f979e195e64ec78e6846976861eed5"))
                .as_deref(),
            Some("fmip966f979e195e64ec78e6846976861eed5")
        );
        assert_eq!(zoho_folder_id_from_initial_path(Some("/")), None);
        assert_eq!(zoho_folder_id_from_initial_path(Some("")), None);
        assert_eq!(zoho_folder_id_from_initial_path(None), None);
        // A real path, not a folder id.
        assert_eq!(
            zoho_folder_id_from_initial_path(Some("/My Folders/docs")),
            None
        );
        assert_eq!(
            zoho_folder_id_from_initial_path(Some("My Folders/docs")),
            None
        );
        // A folder whose name ends in a space, not an id.
        assert_eq!(
            zoho_folder_id_from_initial_path(Some("/fmip966f979e195e64ec78e6846976861eed5 ")),
            None
        );
    }

    #[test]
    fn inject_zoho_export_uses_slash_prefixed_path_and_ignores_team_id() {
        let mut opts = Some(serde_json::json!({
            "team_id": "team-not-a-folder",
            "teamId": "team-camel-not-a-folder",
        }));
        inject_rclone_zoho_export_options(
            &mut opts,
            "zohoworkdrive",
            Some("/fmip966f979e195e64ec78e6846976861eed5"),
        );
        assert_eq!(
            opts.as_ref()
                .and_then(|o| o.get("root_folder_id"))
                .and_then(|v| v.as_str()),
            Some("fmip966f979e195e64ec78e6846976861eed5"),
            "leading-slash initialPath is the pinned folder id: {opts:?}"
        );

        let mut opts = Some(serde_json::json!({
            "team_id": "team-not-a-folder",
            "workspace_id": "ws-is-a-folder",
        }));
        inject_rclone_zoho_export_options(&mut opts, "zohoworkdrive", None);
        assert_eq!(
            opts.as_ref()
                .and_then(|o| o.get("root_folder_id"))
                .and_then(|v| v.as_str()),
            Some("ws-is-a-folder"),
            "workspace id is a valid rclone root, team id is not: {opts:?}"
        );

        let mut opts = Some(serde_json::json!({ "team_id": "team-only" }));
        inject_rclone_zoho_export_options(&mut opts, "zohoworkdrive", None);
        assert!(
            opts.as_ref()
                .and_then(|o| o.get("root_folder_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim().is_empty())
                .unwrap_or(true),
            "team id must not become root_folder_id: {opts:?}"
        );
    }

    #[test]
    fn inject_kdrive_export_preserves_drive_id_and_adds_initial_path() {
        let mut opts = Some(json!({ "drive_id": "12345" }));
        inject_rclone_path_export_options(&mut opts, "kdrive", Some("/Private/Documents"));
        assert_eq!(
            opts.as_ref()
                .and_then(|o| o.get("drive_id"))
                .and_then(|v| v.as_str()),
            Some("12345")
        );
        assert_eq!(
            opts.as_ref()
                .and_then(|o| o.get("initial_path"))
                .and_then(|v| v.as_str()),
            Some("/Private/Documents")
        );
    }

    #[test]
    fn inject_dosya_export_adds_only_a_real_start_folder() {
        let mut opts = Some(json!({ "bucket": "ws_team" }));
        inject_rclone_path_export_options(&mut opts, "dosya", Some("/docs"));
        assert_eq!(opts.as_ref().unwrap()["initial_path"], json!("/docs"));
        assert_eq!(opts.as_ref().unwrap()["bucket"], json!("ws_team"));

        for root in [None, Some("/"), Some("")] {
            let mut opts = Some(json!({ "bucket": "ws_team" }));
            inject_rclone_path_export_options(&mut opts, "dosya", root);
            assert!(opts.as_ref().unwrap().get("initial_path").is_none());
        }
    }

    /// The start folder of a Dosya or kDrive profile is no secret: the file
    /// holds it whether credentials were asked for or not, and whether the
    /// vault is open or locked. rclone's kDrive remote cannot be written
    /// without its token, so that one is exported with credentials only.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // the test locks serialize the environment
    async fn a_start_folder_is_exported_without_credentials_or_vault() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_start_folder_is_exported_without_credentials_or_vault",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("start-folder-export").unwrap();
        CredentialStore::unlock_with_master("start-folder-export", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let profile = |id: &str, options: Value| {
            json!([{
                "id": id, "name": id, "host": "", "port": 443, "username": "api-key",
                "protocol": id, "providerId": id, "initialPath": "/docs", "options": options
            }])
            .to_string()
        };
        let dosya = profile("dosya", json!({ "bucket": "ws_1" }));
        let kdrive = profile("kdrive", json!({ "drive_id": "12345" }));
        for (id, servers, credentials, vault) in [
            ("dosya", &dosya, false, None),
            ("dosya", &dosya, false, Some(&store)),
            ("dosya", &dosya, true, None),
            ("dosya", &dosya, true, Some(&store)),
            ("kdrive", &kdrive, true, None),
            ("kdrive", &kdrive, true, Some(&store)),
        ] {
            let case = format!("{id}, credentials {credentials}, vault {}", vault.is_some());
            let path = dir.path().join(format!("{case}.conf"));
            let out = export_bridge_profiles(
                "rclone",
                servers,
                credentials,
                &path.to_string_lossy(),
                vault,
                |_, _| Some("fixture-token".to_string()),
            )
            .await
            .unwrap();
            assert_eq!(out["exported"], 1, "{case}: {out}");
            let conf = std::fs::read_to_string(&path).unwrap();
            assert!(
                conf.contains(&format!("type = alias\nremote = {id}:docs\n")),
                "the start folder is missing: {case}: {conf}"
            );
            assert_eq!(conf.contains("fixture-token"), credentials, "{case}");
        }
    }

    /// Every path-rooted protocol carries its start folder, not only the
    /// native drives: an SFTP, FTP, FTPS or WebDAV profile used to be exported
    /// as a remote that opens at its root.
    #[tokio::test]
    async fn a_server_start_folder_is_exported_for_every_path_rooted_protocol() {
        let dir = tempfile::tempdir().unwrap();
        for (proto, remote) in [
            ("sftp", "sftp:/docs"),
            ("ftp", "ftp:docs"),
            ("ftps", "ftps:docs"),
            ("webdav", "webdav:docs"),
        ] {
            let servers = json!([{
                "id": proto, "name": proto, "host": "nas.example.test", "port": 443,
                "username": "u", "protocol": proto, "initialPath": "/docs"
            }])
            .to_string();
            for credentials in [false, true] {
                let path = dir.path().join(format!("{proto}-{credentials}.conf"));
                let out = export_bridge_profiles(
                    "rclone",
                    &servers,
                    credentials,
                    &path.to_string_lossy(),
                    None,
                    |_, _| Some("fixture-password".to_string()),
                )
                .await
                .unwrap();
                assert_eq!(out["exported"], 1, "{proto}: {out}");
                let conf = std::fs::read_to_string(&path).unwrap();
                assert!(
                    conf.contains(&format!("type = alias\nremote = {remote}\n")),
                    "the start folder is missing: {proto}, credentials {credentials}: {conf}"
                );
            }
        }
    }

    fn server_count(v: &Value) -> usize {
        v.get("servers")
            .and_then(|s| s.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    }

    #[test]
    fn dispatch_import_handles_winscp() {
        let ini = "[Sessions\\My%20Server]\nHostName=example.com\nPortNumber=22\nUserName=admin\nFSProtocol=2\nFtps=0\n";
        let path = write_temp("winscp.ini", ini);
        let v = dispatch_import("winscp", &path).expect("winscp dispatch");
        assert_eq!(server_count(&v), 1, "winscp server parsed");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_import_handles_filezilla() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<FileZilla3>
  <Servers>
    <Server>
      <Host>ftp.example.com</Host>
      <Port>21</Port>
      <Protocol>0</Protocol>
      <User>admin</User>
      <Name>My FTP Server</Name>
    </Server>
  </Servers>
</FileZilla3>"#;
        let path = write_temp("sitemanager.xml", xml);
        let v = dispatch_import("filezilla", &path).expect("filezilla dispatch");
        assert_eq!(server_count(&v), 1, "filezilla server parsed");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_import_rejects_unknown() {
        let path = write_temp("x.txt", "nothing");
        assert!(dispatch_import("totalcommander", &path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn identify_sources_recognizes_common_configs() {
        // The AeroFile bridge-config badge + "Import to AeroFTP" menu entry
        // route through `bridge_identify` -> identify_sources, so the realistic
        // config shapes it must recognize are pinned here.
        assert!(
            identify_sources("rclone.conf", "[remote]\ntype = sftp\nhost = h\n")
                .contains(&"rclone"),
            "rclone.conf by name",
        );
        assert!(
            identify_sources(
                "WinSCP.ini",
                "[Configuration\\Interface]\n[Sessions\\Demo]\nHostName=h\n"
            )
            .contains(&"winscp"),
            "winscp by session markers",
        );
        assert!(
            identify_sources(
                "sitemanager.xml",
                "<?xml version=\"1.0\"?>\n<FileZilla3 version=\"3.66\"><Servers/></FileZilla3>",
            )
            .contains(&"filezilla"),
            "filezilla by root element",
        );
        assert!(
            identify_sources(
                "credentials",
                "[default]\naws_access_key_id = AKIAEXAMPLE\n"
            )
            .contains(&"aws"),
            "aws by key marker",
        );
    }

    #[test]
    fn identify_sources_ignores_non_configs() {
        // Negatives: ordinary files must yield zero candidates so the badge
        // never appears on them (the frontend pre-filter already skips most,
        // but a content probe must also stay quiet).
        assert!(identify_sources("notes.txt", "just some notes, not a config\n").is_empty());
        assert!(identify_sources(
            "random.json",
            "{\"hello\":\"world\",\"not\":\"a bridge config\"}"
        )
        .is_empty());
    }

    #[tokio::test]
    async fn aws_export_warning_reaches_the_gui_as_a_named_object() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("credentials.ini");
        let original = b"[profile user]\nregion = us-east-1\n";
        std::fs::write(dir.path().join("config"), original).unwrap();
        let servers = json!([{
            "id": "static", "name": "static", "host": "", "port": 443,
            "username": "NEWKEY", "protocol": "s3", "providerId": "amazon-s3",
            "options": {"region": "eu-west-1"}
        }])
        .to_string();

        let result = export_bridge_profiles(
            "aws",
            &servers,
            true,
            &output.to_string_lossy(),
            None,
            |_, _| Some("newsecret".to_string()),
        )
        .await
        .unwrap();
        assert_eq!(result["exported"], 1);
        assert_eq!(result["warnings"][0]["name"], "AWS config");
        let reason = result["warnings"][0]["reason"].as_str().unwrap();
        assert!(reason.contains("config.aeroftp"), "{result}");
        assert!(reason.contains("Merge that file manually"), "{result}");
        assert_eq!(std::fs::read(dir.path().join("config")).unwrap(), original);
    }

    #[tokio::test]
    async fn aws_export_without_credentials_strips_every_options_secret_key() {
        // Every key in OPTIONS_SECRET_KEYS must be stripped by options_without_secrets.
        let mut all_secrets = serde_json::Map::new();
        all_secrets.insert("region".into(), json!("eu-west-1"));
        for key in crate::profile_export::OPTIONS_SECRET_KEYS {
            all_secrets.insert((*key).to_string(), json!(format!("SECRET-{key}")));
        }
        let cleaned =
            crate::rclone_import::options_without_secrets(Some(&Value::Object(all_secrets)))
                .unwrap();
        let cleaned_map = cleaned.as_object().unwrap();
        assert_eq!(cleaned_map.get("region"), Some(&json!("eu-west-1")));
        for key in crate::profile_export::OPTIONS_SECRET_KEYS {
            assert!(
                !cleaned_map.contains_key(*key),
                "options_without_secrets kept secret key {key}"
            );
        }

        // End-to-end GUI AWS export with include_credentials=false writes no sessionToken.
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("credentials.ini");
        let servers = json!([{
            "id": "sts", "name": "sts", "host": "", "port": 443,
            "username": "ASIAEXAMPLE", "protocol": "s3", "providerId": "amazon-s3",
            "options": {"region": "eu-west-1", "sessionToken": "SESSION-TOKEN-SECRET"}
        }])
        .to_string();

        let result = export_bridge_profiles(
            "aws",
            &servers,
            false,
            &output.to_string_lossy(),
            None,
            |_, _| Some("newsecret".to_string()),
        )
        .await
        .unwrap();
        assert_eq!(result["exported"], 1);
        assert_eq!(result["includesCredentials"], false);
        let written = std::fs::read_to_string(&output).unwrap();
        assert!(!written.contains("SESSION-TOKEN-SECRET"), "{written}");
        assert!(!written.contains("newsecret"), "{written}");
        let config = std::fs::read_to_string(dir.path().join("config")).unwrap();
        assert!(config.contains("region = eu-west-1"), "{config}");
    }

    /// R2 pin: with credentials requested, a profile whose vault secret is
    /// missing (locked vault or no entry) is SKIPPED with a reason, never
    /// written and counted as exported: the AWS/Kopia formats reject a section
    /// without its secret. A complete static profile still exports.
    #[tokio::test]
    async fn an_aws_profile_without_a_vault_secret_is_skipped_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("credentials.ini");
        let servers = json!([
            {
                "id": "have", "name": "have", "host": "", "port": 443,
                "username": "AKHAVE", "protocol": "s3", "providerId": "amazon-s3",
                "options": {"region": "eu-west-1"}
            },
            {
                "id": "missing", "name": "missing", "host": "", "port": 443,
                "username": "AKMISSING", "protocol": "s3", "providerId": "amazon-s3",
                "options": {"region": "us-east-1"}
            }
        ])
        .to_string();

        let out = export_bridge_profiles(
            "aws",
            &servers,
            true,
            &output.to_string_lossy(),
            None,
            |_, id| (id == "have").then(|| "sec-have".to_string()),
        )
        .await
        .unwrap();
        assert_eq!(out["exported"], 1, "{out}");
        assert!(
            out["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "missing"
                    && s["reason"]
                        .as_str()
                        .unwrap_or("")
                        .contains("no secret in the vault")),
            "the secretless profile must be skipped with a reason: {out}"
        );
        let written = std::fs::read_to_string(&output).unwrap();
        assert!(written.contains("aws_access_key_id = AKHAVE"), "{written}");
        assert!(
            !written.contains("AKMISSING"),
            "a partial key-only section must never be written: {written}"
        );
    }

    #[test]
    fn aws_import_moves_session_token_to_vault_and_redacts_options() {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("credentials");
        std::fs::write(
            &cred,
            "[sts]\naws_access_key_id = ASIAEXAMPLE\naws_secret_access_key = secret1\naws_session_token = STS-SECRET-TOKEN\n",
        )
        .unwrap();
        let parsed =
            crate::aws_credentials_import::import_aws_credentials_with_config(&cred, None).unwrap();
        let id = parsed.servers[0].id.clone();
        let value = serde_json::to_value(&parsed).unwrap();

        let mut vault: HashMap<String, String> = HashMap::new();
        let result = finish_bridge_import(
            "aws",
            &value,
            Vec::new(),
            Some(&mut |k: &str, v: &str| {
                vault.insert(k.to_string(), v.to_string());
                Ok(())
            }),
        )
        .unwrap();

        let committed = &result["servers"][0];
        assert!(
            committed.pointer("/options/sessionToken").is_none(),
            "sessionToken leaked to webview options: {committed}"
        );
        assert_eq!(
            vault
                .get(&format!("aws_session_token_{id}"))
                .map(String::as_str),
            Some("STS-SECRET-TOKEN"),
            "vault did not receive aws_session_token_<id>: {vault:?}"
        );
        assert_eq!(committed["hasStoredSessionToken"], true);

        // Even when the vault is locked, sessionToken must never leak into webview options.
        let locked = finish_bridge_import("aws", &value, Vec::new(), None).unwrap();
        let locked_srv = &locked["servers"][0];
        assert!(
            locked_srv.pointer("/options/sessionToken").is_none(),
            "sessionToken leaked when vault was locked: {locked_srv}"
        );
        assert_eq!(locked_srv["hasStoredSessionToken"], false);
        assert!(
            locked["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("AWS session token"))),
            "expected vault-locked session token warning: {locked}"
        );

        // Legacy `aws_security_token` alias also moves strictly into the vault
        // and never survives GUI redaction or CLI `options_without_secrets`.
        let alias_cred = dir.path().join("credentials_alias");
        std::fs::write(
            &alias_cred,
            "[legacy]\naws_access_key_id = ASIALEGACY\naws_secret_access_key = secret2\naws_security_token = LEGACY-STS-ALIAS-TOKEN\n",
        )
        .unwrap();
        let alias_parsed =
            crate::aws_credentials_import::import_aws_credentials_with_config(&alias_cred, None)
                .unwrap();
        let alias_id = alias_parsed.servers[0].id.clone();
        let alias_value = serde_json::to_value(&alias_parsed).unwrap();
        let mut alias_vault: HashMap<String, String> = HashMap::new();
        let alias_res = finish_bridge_import(
            "aws",
            &alias_value,
            Vec::new(),
            Some(&mut |k: &str, v: &str| {
                alias_vault.insert(k.to_string(), v.to_string());
                Ok(())
            }),
        )
        .unwrap();
        assert!(
            !alias_res.to_string().contains("LEGACY-STS-ALIAS-TOKEN"),
            "aws_security_token leaked to GUI payload: {alias_res}"
        );
        assert_eq!(
            alias_vault
                .get(&format!("aws_session_token_{alias_id}"))
                .map(String::as_str),
            Some("LEGACY-STS-ALIAS-TOKEN")
        );
        let cli_opts =
            crate::rclone_import::options_without_secrets(alias_parsed.servers[0].options.as_ref())
                .unwrap_or(Value::Null);
        assert!(
            !cli_opts.to_string().contains("LEGACY-STS-ALIAS-TOKEN"),
            "aws_security_token leaked through CLI options_without_secrets: {cli_opts}"
        );
    }

    /// The GUI export keys each password by profile id. By name, two profiles
    /// of one name (a list saved before names were unique) both went out with
    /// the second one's; and a profile with no name was dropped without a
    /// word, where the CLI reports it.
    #[tokio::test]
    async fn gui_export_writes_each_profile_with_its_own_password() {
        let profile = |id: &str, name: &str, host: &str| {
            json!({
                "id": id, "name": name, "host": host, "port": 22,
                "username": "u", "protocol": "sftp",
            })
        };
        let servers = json!([
            profile("id-a", "Lab", "a.example.com"),
            profile("id-b", "Lab", "b.example.com"),
            profile("id-c", "", "c.example.com"),
        ])
        .to_string();
        let secret_for =
            |_user: Option<i64>, id: &str| Some(format!("secret-{}", id.trim_start_matches("id-")));
        type ReadBack = fn(&Path) -> Vec<crate::profile_export::ServerProfileExport>;
        let read_back: [(&str, &str, ReadBack); 4] = [
            ("rclone", "rclone.conf", |p| {
                rclone_import::import_rclone(p).unwrap().servers
            }),
            ("winscp", "WinSCP.ini", |p| {
                winscp_import::import_winscp(p).unwrap().servers
            }),
            ("filezilla", "sitemanager.xml", |p| {
                filezilla_import::import_filezilla(p).unwrap().servers
            }),
            ("lftp", "bookmarks.rc", |p| {
                lftp_import::import_lftp(p).unwrap().servers
            }),
        ];
        for (source, file, import) in read_back {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(file);
            let out = export_bridge_profiles(
                source,
                &servers,
                true,
                &path.to_string_lossy(),
                None,
                secret_for,
            )
            .await
            .unwrap();
            assert_eq!(
                out["skipped"],
                json!([{ "name": "id-c", "reason": "profile has no name" }]),
                "{source}: {out}"
            );
            assert_eq!(
                crate::bridge_shared::names_hosts_secrets(&import(&path)),
                crate::bridge_shared::owned3(&[
                    ("Lab", "a.example.com", "secret-a"),
                    ("Lab-2", "b.example.com", "secret-b"),
                ]),
                "{source}"
            );
        }
    }

    /// A GUI export whose every profile the exporter refuses keeps the file
    /// already at the destination: it reports nothing exported, and used to
    /// replace that file with one holding only the format's header.
    #[tokio::test]
    async fn a_gui_export_that_writes_no_profile_keeps_the_destination() {
        const MINE: &[u8] = b"the user's own file\n";
        let servers = json!([{
            "id": "id-a", "name": "Lab", "host": "a.example.com\nProxyCommand x",
            "port": 22, "username": "u", "protocol": "sftp",
        }])
        .to_string();
        for (source, file) in [
            ("ssh", "ssh_config.conf"),
            ("winscp", "WinSCP.ini"),
            ("lftp", "bookmarks.rc"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(file);
            std::fs::write(&path, MINE).unwrap();
            let out = export_bridge_profiles(
                source,
                &servers,
                false,
                &path.to_string_lossy(),
                None,
                |_, _| None,
            )
            .await
            .unwrap();
            assert_eq!(out["exported"], 0, "{source}: {out}");
            assert_eq!(std::fs::read(&path).unwrap(), MINE, "{source}");
        }
    }

    /// Every bridge writes the start folder as the profile opens it: a
    /// `{username}` template is filled before any writer sees the entry, and a
    /// profile whose user name cannot fill it is skipped with the reason. The
    /// writers copied the stored path, so a literal `{username}` folder went
    /// into lftp, WinSCP, FileZilla and the rest.
    #[tokio::test]
    async fn every_source_exports_the_start_folder_the_profile_opens() {
        for source in crate::bridge_shared::BRIDGE_GENERIC_SOURCES {
            // PuTTY writes its sessions into the Windows registry of the user
            // who runs it, never into the chosen file, and a session holds no
            // folder (HostName, PortNumber, Protocol, UserName, PublicKeyFile):
            // a test must not touch it. The fill it would get is the one
            // below (`with_filled_start_folders_fills_every_folder_it_exports`).
            if *source == "putty" {
                continue;
            }
            let proto = crate::bridge_shared::bridge_supported_protocols(source)[0];
            let (ext, _) = crate::bridge_shared::bridge_export_format(source).unwrap();
            let profile = |id: &str, user: &str| {
                json!({
                    "id": id, "name": id, "host": "nas.example.test", "port": 22,
                    "username": user, "protocol": proto,
                    "initialPath": "/home/{username}/backup",
                    "options": { "initial_path": "/home/{username}/backup", "bucket": "media" }
                })
            };
            let servers = json!([profile("filled", "alice"), profile("unfilled", "")]).to_string();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("export.{ext}"));
            let out = export_bridge_profiles(
                source,
                &servers,
                false,
                &path.to_string_lossy(),
                None,
                |_, _| None,
            )
            .await
            .unwrap_or_else(|e| panic!("{source}: {e}"));
            assert!(
                out["skipped"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|skip| skip["name"] == "unfilled"
                        && skip["reason"] == crate::connection_manifest::USERNAME_TEMPLATE_MISSING),
                "{source}: {out}"
            );
            let mut written = String::new();
            for file in walkdir(dir.path()) {
                // Some formats are UTF-16 (a PuTTY .reg): read as bytes, NULs dropped.
                let bytes = std::fs::read(file).unwrap_or_default();
                written.push_str(&String::from_utf8_lossy(&bytes).replace('\0', ""));
            }
            if matches!(*source, "mc" | "s3cmd" | "kopia") {
                assert!(out["skipped"].as_array().unwrap().iter().any(|skip| {
                    skip["name"] == "filled"
                        && skip["reason"].as_str().is_some_and(|reason| {
                            reason.contains("initial directory") || reason.contains("initial path")
                        })
                }));
                assert!(
                    written.is_empty(),
                    "{source} wrote an unrepresentable start folder"
                );
                assert!(!path.exists(), "{source} created a destination on refusal");
                std::fs::write(&path, b"existing destination").unwrap();
                let refused = export_bridge_profiles(
                    source,
                    &servers,
                    false,
                    &path.to_string_lossy(),
                    None,
                    |_, _| None,
                )
                .await
                .unwrap();
                assert_eq!(refused["exported"], 0, "{source}: {refused}");
                assert_eq!(std::fs::read(&path).unwrap(), b"existing destination");
                continue;
            }
            assert!(!written.is_empty(), "{source}: nothing written");
            assert!(
                !written.contains("{username}"),
                "{source} wrote the template:\n{written}"
            );
        }
    }

    /// The fill every source's entry goes through, on any platform and with
    /// no writer at all: the start folder in both spellings, a crypt scope
    /// only when its overlay is exported, and the reason for a template the
    /// user name cannot fill.
    #[test]
    fn with_filled_start_folders_fills_every_folder_it_exports() {
        let entry = |user: &str, crypt: bool| {
            json!({
                "username": user,
                "initialPath": "/home/{username}/backup",
                "options": {
                    "initial_path": "/home/{username}/backup",
                    "rcloneCryptEnabled": crypt,
                    "rcloneCryptOverlayScope": "/vault/{username}",
                }
            })
        };
        let filled = with_filled_start_folders(&entry("alice", true)).unwrap();
        assert_eq!(filled["initialPath"], "/home/alice/backup");
        assert_eq!(filled["options"]["initial_path"], "/home/alice/backup");
        assert_eq!(filled["options"]["rcloneCryptOverlayScope"], "/vault/alice");
        // A disabled overlay's scope is not exported, so it stays as stored.
        let plain = with_filled_start_folders(&entry("alice", false)).unwrap();
        assert_eq!(
            plain["options"]["rcloneCryptOverlayScope"],
            "/vault/{username}"
        );
        assert_eq!(
            with_filled_start_folders(&entry("", false)).unwrap_err(),
            crate::connection_manifest::USERNAME_TEMPLATE_MISSING
        );
        assert!(with_filled_start_folders(&entry("a/b", false)).is_err());
    }

    /// CodeRabbit (CLI deep, #1574): an enabled rclone-crypt overlay's
    /// `remoteScope` becomes the exported crypt remote's folder
    /// (`inject_rclone_crypt_export_options`), so it is filled as the profile
    /// opens it; a disabled overlay and an AeroCrypt one are not exported
    /// from it and stay as stored.
    #[test]
    fn with_filled_start_folders_fills_an_exported_overlay_scope() {
        let entry = |enabled: bool, kind: &str| {
            json!({
                "username": "alice",
                "aeroCryptOverlay": { "enabled": enabled, "kind": kind, "remoteScope": "/vault/{username}" }
            })
        };
        let filled = with_filled_start_folders(&entry(true, "rclone-crypt")).unwrap();
        assert_eq!(filled["aeroCryptOverlay"]["remoteScope"], "/vault/alice");
        for (enabled, kind) in [(false, "rclone-crypt"), (true, "aerocrypt")] {
            let kept = with_filled_start_folders(&entry(enabled, kind)).unwrap();
            assert_eq!(kept["aeroCryptOverlay"]["remoteScope"], "/vault/{username}");
        }
        // A user name that cannot fill it refuses the profile.
        let mut bad = entry(true, "rclone-crypt");
        bad["username"] = json!("a/b");
        assert!(with_filled_start_folders(&bad).is_err());
    }

    fn walkdir(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(walkdir(&path));
            } else {
                files.push(path);
            }
        }
        files
    }

    #[tokio::test]
    async fn caller_supplied_private_options_never_reach_the_exported_file() {
        // Only the backend writes `__aeroftp_*`, from the vault. Sent by the
        // window, a token and app keys went into a file that reports no
        // credentials. Both credential settings, with no vault to inject from.
        let servers = json!([{
            "id": "gd-id", "name": "gd", "host": "www.googleapis.com", "port": 443,
            "username": "u", "protocol": "googledrive",
            "options": {
                "__aeroftp_oauth_token": "{\"access_token\":\"CALLER-TOKEN\"}",
                "__aeroftp_oauth_client_id": "CALLER-APP",
                "__aeroftp_oauth_client_secret": "CALLER-SECRET"
            }
        }])
        .to_string();
        for include_credentials in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            export_bridge_profiles(
                "rclone",
                &servers,
                include_credentials,
                &path.to_string_lossy(),
                None,
                |_, _| None,
            )
            .await
            .unwrap();
            let conf = std::fs::read_to_string(&path).unwrap();
            assert!(conf.contains("type = drive"), "{conf}");
            for secret in ["CALLER-TOKEN", "CALLER-APP", "CALLER-SECRET"] {
                assert!(
                    !conf.contains(secret),
                    "include_credentials={include_credentials}: {secret} in\n{conf}"
                );
            }
        }
    }

    /// A vault with two accounts, the second active, for the export-binding
    /// pins: `captured` is the account an export binds to, `active` the one
    /// a stray active-account read would pick.
    fn with_two_export_accounts(test: impl FnOnce(&CredentialStore, i64, i64)) {
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("bridge-export-bind").unwrap();
        CredentialStore::unlock_with_master("bridge-export-bind", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let captured =
            crate::user_partitions::cli_create_user(&store, "Export captured", None, None, None)
                .unwrap();
        let active =
            crate::user_partitions::cli_create_user(&store, "Export active", None, None, None)
                .unwrap();
        crate::user_partitions::cli_set_active_user(&store, active.id).unwrap();
        test(&store, captured.id, active.id);
        CredentialStore::clear_cache();
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Some(value) = previous_passphrase {
            std::env::set_var("AEROFTP_USER_PASSPHRASE", value);
        }
    }

    /// The crypt overlay secrets are read for the account the export
    /// captured: the fixture moves the active account to B inside the read,
    /// and the exported password and salt must still be A's.
    #[test]
    fn crypt_export_secrets_stay_with_the_captured_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::crypt_export_secrets_stay_with_the_captured_account",
        ) {
            return;
        }
        with_two_export_accounts(|store, captured, active| {
            for (user, pw, salt) in [
                (captured, "pw-of-A", "salt-of-A"),
                (active, "pw-of-B", "salt-of-B"),
            ] {
                crate::user_partitions::store_credential_for_user_dual(
                    store,
                    user,
                    "aerocrypt_overlay_pw_crypt1",
                    pw,
                )
                .unwrap();
                crate::user_partitions::store_credential_for_user_dual(
                    store,
                    user,
                    "aerocrypt_overlay_salt_crypt1",
                    salt,
                )
                .unwrap();
            }
            let fixture = arm_crypt_export_active_switch(active);
            let overlay = json!({
                "enabled": true,
                "kind": "rclone-crypt",
                "passwordForm": "clear",
                "saltForm": "clear",
            });
            let mut options = Some(json!({}));
            inject_rclone_crypt_export_options(
                &mut options,
                store,
                Some(captured),
                "crypt1",
                Some(&overlay),
            );
            drop(fixture);
            let opts = options.unwrap();
            assert_eq!(opts["rcloneCryptPassword"], json!("pw-of-A"));
            assert_eq!(opts["rcloneCryptPassword2"], json!("salt-of-A"));
        });
    }

    /// The GUI bridge password is read for the account the export captured:
    /// with B active, `Some(A)` still answers A's password, and `None`
    /// answers nothing rather than whichever account is active.
    #[test]
    fn vault_export_password_reads_the_captured_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::vault_export_password_reads_the_captured_account",
        ) {
            return;
        }
        with_two_export_accounts(|store, captured, active| {
            for (user, password) in [(captured, "pw-of-A"), (active, "pw-of-B")] {
                crate::user_partitions::store_credential_for_user_dual(
                    store,
                    user,
                    "server_sharedpw",
                    &format!(r#"{{"password":"{password}"}}"#),
                )
                .unwrap();
            }
            assert_eq!(
                vault_export_password_for_user(store, Some(captured), "sharedpw"),
                Some("pw-of-A".to_string())
            );
            assert_eq!(
                vault_export_password_for_user(store, None, "sharedpw"),
                None
            );
        });
    }

    /// An export on an install with no account reads the legacy stores: the
    /// vault's server password and the overlay secrets still reach the file.
    /// `active_user_for_save` answering `Ok(None)` used to collapse into the
    /// same `None` a failed lookup produced, and `None` reads no secret.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn an_export_with_no_account_reads_the_legacy_stores() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::an_export_with_no_account_reads_the_legacy_stores",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let temporary = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        crate::credential_store::CredentialStore::clear_cache();
        crate::credential_store::CredentialStore::bootstrap_master_password("export-noacct-pass")
            .unwrap();
        crate::credential_store::CredentialStore::unlock_with_master("export-noacct-pass", None)
            .unwrap();
        let store = crate::credential_store::CredentialStore::from_cache().unwrap();
        assert_eq!(
            crate::user_partitions::active_user_for_save(),
            Ok(None),
            "no account"
        );
        // The export's own account capture runs the legacy migration, which
        // creates the default account and makes it active: the export must be
        // bound to that account, the one the migrated list belongs to.
        let migrated_account = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .map(|u| u.id);
        store
            .store("server_crypt1", r#"{"password":"server-secret"}"#)
            .unwrap();
        store
            .store("aerocrypt_overlay_pw_crypt1", "overlay-pw")
            .unwrap();
        store
            .store("aerocrypt_overlay_salt_crypt1", "overlay-salt")
            .unwrap();
        store
            .store("filen_api_key_fil1", "FILEN-KEY-LEGACY")
            .unwrap();
        store
            .store("onedrive_drive_id_od1", "drive-legacy-id")
            .unwrap();
        store.store("onedrive_drive_type_od1", "business").unwrap();
        store
            .store(
                "oauth_onedrive_od1",
                r#"{"access_token":"od-access-legacy","refresh_token":"od-ref","token_type":"Bearer","expires_at":null}"#,
            )
            .unwrap();
        store.store("oauth_onedrive_client_id", "od-cid").unwrap();
        store
            .store("oauth_onedrive_client_secret", "od-csec")
            .unwrap();
        store
            .store(
                "proton_native_session_pr1",
                r#"{"uid":"puid-1","access_token":"proton-access-legacy","refresh_token":"proton-ref","key_password":"proton-kp"}"#,
            )
            .unwrap();
        store
            .store(
                "oauth_dropbox_dbx1",
                r#"{"access_token":"dbx-access-legacy","refresh_token":"dbx-ref","token_type":"Bearer","expires_at":null}"#,
            )
            .unwrap();
        store.store("oauth_dropbox_client_id", "dbx-cid").unwrap();
        store
            .store("oauth_dropbox_client_secret", "dbx-csec")
            .unwrap();
        drop(store);

        let servers = json!([
            {
                "id": "crypt1", "name": "Crypt", "host": "sftp.example.test", "port": 22,
                "username": "u", "protocol": "sftp",
                "aeroCryptOverlay": {"enabled": true, "kind": "rclone-crypt",
                    "passwordForm": "clear", "saltForm": "clear"},
                "options": {}
            },
            {
                "id": "fil1", "name": "Filen", "host": "filen.example.test", "port": 443,
                "username": "u@example.test", "protocol": "filen", "options": {}
            },
            {
                "id": "od1", "name": "OneDrive", "host": "graph.microsoft.com", "port": 443,
                "username": "u", "protocol": "onedrive", "options": {}
            },
            {
                "id": "pr1", "name": "Proton", "host": "drive.proton.me", "port": 443,
                "username": "u", "protocol": "proton",
                "options": {"proton_mode": "native"}
            },
            {
                "id": "dbx1", "name": "Dropbox", "host": "www.dropbox.com", "port": 443,
                "username": "u", "protocol": "dropbox", "options": {}
            }
        ])
        .to_string();
        let out_path = temporary.path().join("export.conf");
        export_bridge_config(
            "rclone".into(),
            servers,
            true,
            out_path.to_string_lossy().into_owned(),
            migrated_account,
        )
        .await
        .expect("the unscoped export succeeds");
        let conf = std::fs::read_to_string(&out_path).unwrap();
        assert!(conf.contains("type = crypt"), "crypt section:\n{conf}");
        assert!(conf.contains("password = "), "overlay password:\n{conf}");
        assert!(conf.contains("password2 = "), "overlay salt:\n{conf}");
        assert!(
            !conf.contains("password required but unavailable"),
            "the overlay secrets reached the file:\n{conf}"
        );
        assert!(
            conf.contains("type = filen") && conf.contains("api_key = "),
            "the filen api key was exported:\n{conf}"
        );
        assert!(
            !conf.contains("api_key required but unavailable"),
            "the filen api key reached the file:\n{conf}"
        );
        assert!(
            conf.contains("drive_id = drive-legacy-id") && conf.contains("drive_type = business"),
            "the onedrive selectors reached the file:\n{conf}"
        );
        assert!(
            conf.contains("client_access_token = proton-access-legacy"),
            "the proton session reached the file:\n{conf}"
        );
        assert!(
            conf.contains("od-access-legacy") && conf.contains("dbx-access-legacy"),
            "the OAuth tokens reached the file:\n{conf}"
        );
        let read = crate::rclone_import::import_rclone(&out_path).unwrap();
        assert!(
            crate::bridge_shared::names_hosts_secrets(&read.servers)
                .iter()
                .any(|(name, host, secret)| {
                    name == "Crypt" && host == "sftp.example.test" && secret == "server-secret"
                }),
            "the server password is in the file:\n{conf}"
        );
        assert!(
            read.servers.iter().any(|s| {
                s.name == "Filen"
                    && s.options
                        .as_ref()
                        .and_then(|o| o.pointer("/filen_api_key"))
                        .and_then(|v| v.as_str())
                        == Some("FILEN-KEY-LEGACY")
            }),
            "the filen api key round-trips as the legacy one:\n{conf}"
        );
    }

    /// A failed account lookup fails the export before it writes anything:
    /// the destination keeps its bytes and no vault token reaches it. The
    /// old `.ok().flatten()` turned the error into `None`, the same scope a
    /// no-account export has, and the vault's OAuth token was written.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_failed_account_lookup_fails_the_export_before_it_writes() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_failed_account_lookup_fails_the_export_before_it_writes",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let temporary = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        crate::credential_store::CredentialStore::clear_cache();
        crate::credential_store::CredentialStore::bootstrap_master_password("export-lookup-pass")
            .unwrap();
        crate::credential_store::CredentialStore::unlock_with_master("export-lookup-pass", None)
            .unwrap();
        let store = crate::credential_store::CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        store.store("oauth_dropbox_client_id", "cid").unwrap();
        store
            .store("oauth_dropbox_client_secret", "csecret")
            .unwrap();
        store
            .store(
                "oauth_dropbox_dbx1",
                r#"{"access_token":"token-of-vault","refresh_token":"rv","token_type":"Bearer","expires_at":null}"#,
            )
            .unwrap();
        store
            .store("filen_api_key_fil1", "FILEN-KEY-VAULT")
            .unwrap();
        store
            .store("onedrive_drive_id_od1", "drive-vault-id")
            .unwrap();
        store.store("onedrive_drive_type_od1", "personal").unwrap();
        store
            .store(
                "oauth_onedrive_od1",
                r#"{"access_token":"od-token-of-vault","refresh_token":"od-ref","token_type":"Bearer","expires_at":null}"#,
            )
            .unwrap();
        store.store("oauth_onedrive_client_id", "od-cid").unwrap();
        store
            .store("oauth_onedrive_client_secret", "od-csec")
            .unwrap();
        store
            .store(
                "proton_native_session_pr1",
                r#"{"uid":"puid-1","access_token":"proton-token-of-vault","refresh_token":"proton-ref","key_password":"proton-kp"}"#,
            )
            .unwrap();
        drop(store);

        let servers = json!([
            {
                "id": "dbx1", "name": "Dropbox", "host": "www.dropbox.com", "port": 443,
                "username": "u", "protocol": "dropbox", "options": {}
            },
            {
                "id": "fil1", "name": "Filen", "host": "filen.example.test", "port": 443,
                "username": "u@example.test", "protocol": "filen", "options": {}
            },
            {
                "id": "od1", "name": "OneDrive", "host": "graph.microsoft.com", "port": 443,
                "username": "u", "protocol": "onedrive", "options": {}
            },
            {
                "id": "pr1", "name": "Proton", "host": "drive.proton.me", "port": 443,
                "username": "u", "protocol": "proton",
                "options": {"proton_mode": "native"}
            }
        ])
        .to_string();
        let out_path = temporary.path().join("export.conf");
        std::fs::write(&out_path, b"the user's own file\n").unwrap();
        crate::user_partitions::ACCOUNT_LOOKUP_FAILS
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let refused = export_bridge_config(
            "rclone".into(),
            servers,
            true,
            out_path.to_string_lossy().into_owned(),
            None,
        )
        .await;
        crate::user_partitions::ACCOUNT_LOOKUP_FAILS
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(
            refused.is_err(),
            "a failed lookup fails the export: {refused:?}"
        );
        assert_eq!(
            std::fs::read(&out_path).unwrap(),
            b"the user's own file\n",
            "nothing is written over the destination"
        );
    }

    #[test]
    fn legacy_export_servers_deserialize_from_profile_json() {
        // The run_export! macro deserializes each profile entry into the
        // source's *ExportServer type; verify the three migrated sources
        // accept the standard saved-server JSON shape.
        let entry = json!({
            "id": "abc", "name": "S", "host": "h.example.com", "port": 21,
            "username": "u", "protocol": "ftp", "options": {}
        });
        // The id comes with it: it is the key of the profile's password.
        macro_rules! id_of {
            ($ty:path) => {
                serde_json::from_value::<$ty>(entry.clone()).unwrap().id
            };
        }
        for id in [
            id_of!(rclone_import::RcloneExportServer),
            id_of!(winscp_import::WinScpExportServer),
            id_of!(filezilla_import::FileZillaExportServer),
            id_of!(aws_credentials_import::AwsExportServer),
            id_of!(ssh_config_import::SshExportServer),
            id_of!(mc_import::McExportServer),
            id_of!(cyberduck_import::CyberduckExportServer),
            id_of!(s3cmd_import::S3cmdExportServer),
            id_of!(lftp_import::LftpExportServer),
            id_of!(putty_import::PuttyExportServer),
            id_of!(mobaxterm_import::MobaxtermExportServer),
            id_of!(dreamweaver_import::DreamweaverExportServer),
            id_of!(kopia_import::KopiaExportServer),
            id_of!(duplicacy_import::DuplicacyExportServer),
            id_of!(restic_import::ResticExportServer),
        ] {
            assert_eq!(id, "abc");
        }
    }

    /// L10 (4.2.1 review): an rclone-crypt salt the load-time migration left
    /// in `options` (it refuses a profile whose crypt password is empty) must
    /// not reach a file exported without credentials.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_export_without_credentials_leaves_out_secrets_left_in_options() {
        // The list was read with no vault open: another test's vault would
        // make this an export of another account.
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        CredentialStore::clear_cache();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rclone.conf");
        let servers = json!([{
            "id": "srv_nas",
            "name": "My NAS",
            "host": "192.168.1.10",
            "port": 22,
            "username": "admin",
            "protocol": "sftp",
            "options": {
                "rcloneCryptEnabled": true,
                "rcloneCryptRemote": "mynas:/encrypted",
                "rcloneCryptOverlayName": "vault",
                "rcloneCryptPassword": "",
                "rcloneCryptPassword2": "saltsecret",
                "private_key_path": "/home/admin/.ssh/id_ed25519",
                "key_passphrase": "keysecret",
            },
        }]);
        export_bridge_config(
            "rclone".to_string(),
            servers.to_string(),
            false,
            out.to_string_lossy().into_owned(),
            None,
        )
        .await
        .unwrap();
        let conf = std::fs::read_to_string(&out).unwrap();
        assert!(conf.contains("type = crypt"), "crypt section:\n{conf}");
        assert!(
            !conf.contains("password2"),
            "a crypt salt was exported without credentials:\n{conf}"
        );
        // The SFTP key passphrase is a credential too (review of #980); the
        // key file path is not, and still goes out.
        assert!(
            !conf.contains("key_file_pass"),
            "an SFTP key passphrase was exported without credentials:\n{conf}"
        );
        assert!(
            conf.contains("key_file = /home/admin/.ssh/id_ed25519"),
            "{conf}"
        );
    }

    #[test]
    fn dispatch_import_and_finish_bridge_import_reset_winscp_webdav_http_unless_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("winscp_webdav_plain_http.ini");
        std::fs::write(
            &path,
            "[Sessions\\Remote%20WebDAV]\r\nHostName=dav.example.com\r\nPortNumber=8080\r\nUserName=alice\r\nFSProtocol=6\r\nFtps=0\r\n",
        )
        .unwrap();
        let parsed = dispatch_import("winscp", &path).expect("winscp import");

        let safe = finish_bridge_import("winscp", &parsed, Vec::new(), None).expect("safe import");
        assert_eq!(safe["servers"][0]["options"]["webdavScheme"], "https");
        assert_eq!(safe["servers"][0]["relaxedOptions"]["webdavScheme"], "http");
        assert_eq!(
            safe["security"],
            json!([{
                "fileIndex": 0,
                "name": "Remote WebDAV",
                "reset": [{ "key": "webdavScheme", "value": "http" }],
                "kept": [],
            }])
        );

        let kept = finish_bridge_import_with_policy(
            "winscp",
            &parsed,
            Vec::new(),
            None,
            &crate::profile_security::RelaxationPolicy::Keep(vec![
                crate::profile_security::KeptRelaxation {
                    file_index: 0,
                    key: "webdavScheme".into(),
                },
            ]),
        )
        .expect("kept import");
        assert_eq!(kept["servers"][0]["options"]["webdavScheme"], "http");
        assert!(kept["servers"][0].get("relaxedOptions").is_none());
        assert_eq!(
            kept["security"],
            json!([{
                "fileIndex": 0,
                "name": "Remote WebDAV",
                "reset": [],
                "kept": [{ "key": "webdavScheme", "value": "http" }],
            }])
        );
    }

    /// A scan records each OAuth token it writes for the profile it is for,
    /// and reads a key's profile by the keys the profiles compose: a profile
    /// id with capitals (`Team`) names `oauth_dropbox_team`, which ends with
    /// another profile's id (`team`) as it is. Once the window confirms
    /// `Team` alone, the settle keeps `Team`'s token, whether its write was
    /// recorded for its profile or read from its key.
    #[test]
    fn a_confirmed_mixed_case_profile_keeps_its_scanned_token() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_confirmed_mixed_case_profile_keeps_its_scanned_token",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("scan-case-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("scan-case-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let user = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let profile =
            |id: &str| json!({"id": id, "name": id, "host": "", "port": 0, "protocol": "dropbox"});
        let key = crate::providers::oauth2::oauth_token_key("dropbox", "Team");
        assert_eq!(key, "oauth_dropbox_team");
        let token = r#"{"access_token":"team-access","refresh_token":"team-refresh"}"#;
        let stored = |what: &str| {
            assert_eq!(
                store.get(&key).ok().as_deref(),
                Some(token),
                "{what}: vault"
            );
            assert_eq!(
                partitions::resolve_credential_for_user(&store, user, &key)
                    .unwrap()
                    .as_deref()
                    .map(|value| value.as_str()),
                Some(token),
                "{what}: row"
            );
        };

        // The bridge's own write: `Team` and `team` scanned, `Team` alone
        // with a token and confirmed.
        let result = crate::rclone_import::RcloneImportResult {
            servers: ["Team", "team"]
                .iter()
                .map(|id| serde_json::from_value(profile(id)).unwrap())
                .collect(),
            skipped: Vec::new(),
            warnings: Vec::new(),
            source_path: String::new(),
            total_remotes: 2,
            provider_secrets: HashMap::from([(
                "Team".to_string(),
                crate::profile_export::ProviderSecrets {
                    oauth: Some(token.to_string()),
                    ..Default::default()
                },
            )]),
        };
        let scan = bridge_import_scan::Scan::begin(
            &store,
            Some(user),
            vec!["Team".to_string(), "team".to_string()],
        )
        .unwrap();
        let failures =
            store_rclone_provider_secrets(Some(&store), &result, Some(user), Some(&scan));
        assert!(failures.is_empty(), "{failures:?}");
        stored("written");
        partitions::replace_server_profiles_for(&mut conn, &root_key, user, &[profile("Team")])
            .unwrap();
        bridge_import_scan::settle(&store, scan.id()).unwrap();
        stored("a write recorded for its profile");

        // A write whose profile is read from its key.
        partitions::replace_server_profiles_for(&mut conn, &root_key, user, &[]).unwrap();
        partitions::delete_credential_for_user_dual(&store, user, &key).unwrap();
        let scan =
            bridge_import_scan::Scan::begin(&store, Some(user), vec!["Team".to_string()]).unwrap();
        scan.record(&key, bridge_import_scan::Kind::Secret, token)
            .unwrap();
        partitions::store_typed_credential_dual_as(&store, Some(user), &key, "oauth", token)
            .unwrap();
        partitions::replace_server_profiles_for(&mut conn, &root_key, user, &[profile("Team")])
            .unwrap();
        bridge_import_scan::settle(&store, scan.id()).unwrap();
        stored("a write read by its key");
    }

    /// MAY-02 regression: cancelling a bridge import scan for a non-owner
    /// account B whose imported Filen API key shares both profile id AND
    /// secret value with legacy owner A must remove only B's partition row and
    /// leave A's shared vault copy untouched.
    #[test]
    fn cancelling_non_owner_bridge_import_filen_key_preserves_owners_identical_vault_copy() {
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_pass = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        crate::credential_store::CredentialStore::clear_cache();
        crate::credential_store::CredentialStore::bootstrap_master_password("may02-master")
            .unwrap();
        crate::credential_store::CredentialStore::unlock_with_master("may02-master", None).unwrap();
        let store = crate::credential_store::CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();

        let owner_id = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("owner")
            .id;
        let other_id = crate::user_partitions::cli_create_user(&store, "bob", None, None, None)
            .unwrap()
            .id;
        let key = "filen_api_key_srv_shared";
        let shared_secret = "IDENTICAL-FILEN-KEY";
        // Legacy owner A holds the key in the shared vault.
        store.store(key, shared_secret).unwrap();

        // Non-owner B starts a bridge import scan with the same id and value.
        let scan =
            bridge_import_scan::Scan::begin(&store, Some(other_id), vec!["srv_shared".to_string()])
                .unwrap();
        scan.record(key, bridge_import_scan::Kind::Secret, shared_secret)
            .unwrap();
        store_bridge_import_secret_for_user(&store, Some(other_id), key, shared_secret).unwrap();
        assert_eq!(
            crate::user_partitions::resolve_credential_for_user_owner_aware(&store, other_id, key)
                .unwrap()
                .map(|v| v.to_string()),
            Some(shared_secret.to_string())
        );

        // User cancels the import (profile never persisted for B): settle discards.
        bridge_import_scan::settle(&store, scan.id()).unwrap();

        // B's partition row is gone, and legacy owner A's vault copy is intact.
        assert_eq!(
            crate::user_partitions::resolve_credential_for_user_owner_aware(&store, other_id, key)
                .unwrap(),
            None,
            "cancelled non-owner import must clear B's partition row"
        );
        assert_eq!(
            store.get(key).ok().as_deref(),
            Some(shared_secret),
            "cancelling B's import must not delete legacy owner A's shared vault key"
        );
        assert_eq!(
            crate::user_partitions::resolve_credential_for_user_owner_aware(&store, owner_id, key)
                .unwrap()
                .map(|v| v.to_string()),
            Some(shared_secret.to_string())
        );

        crate::credential_store::CredentialStore::clear_cache();
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_pass {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
    }

    /// A vault and partition database of its own, unlocked, with the first
    /// account (the legacy owner) and a second admin, so either can be
    /// deleted. Restores the environment when dropped.
    struct DeletedScanAccountFixture {
        store: crate::credential_store::CredentialStore,
        owner: i64,
        other: i64,
        prev_xdg: Option<std::ffi::OsString>,
        prev_pass: Option<std::ffi::OsString>,
        _dir: tempfile::TempDir,
    }

    impl DeletedScanAccountFixture {
        fn new(master: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
            let prev_pass = std::env::var_os("AEROFTP_USER_PASSPHRASE");
            std::env::set_var("XDG_CONFIG_HOME", dir.path());
            std::env::remove_var("AEROFTP_USER_PASSPHRASE");
            crate::credential_store::CredentialStore::clear_cache();
            crate::credential_store::CredentialStore::bootstrap_master_password(master).unwrap();
            crate::credential_store::CredentialStore::unlock_with_master(master, None).unwrap();
            let store = crate::credential_store::CredentialStore::from_cache().unwrap();
            crate::user_partitions::init_or_migrate_cli(&store).unwrap();
            let owner = crate::user_partitions::cli_get_active_user(&store)
                .unwrap()
                .expect("owner")
                .id;
            let other = crate::user_partitions::cli_create_user(&store, "bob", None, None, None)
                .unwrap()
                .id;
            crate::user_partitions::open_or_init_cli()
                .unwrap()
                .execute(
                    "UPDATE users SET is_admin = 1 WHERE id = ?1",
                    rusqlite::params![other],
                )
                .unwrap();
            Self {
                store,
                owner,
                other,
                prev_xdg,
                prev_pass,
                _dir: dir,
            }
        }
    }

    impl Drop for DeletedScanAccountFixture {
        fn drop(&mut self) {
            crate::credential_store::CredentialStore::clear_cache();
            match self.prev_xdg.take() {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            match self.prev_pass.take() {
                Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
                None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
            }
        }
    }

    /// MAY-09 regression: the legacy owner's import scan writes its Filen key
    /// to the shared vault; the owner's account is deleted before the scan
    /// settles. The settle still knows the scan wrote as the legacy owner and
    /// discards the vault copy, both from the record the scan made and, for a
    /// ledger an older build wrote without it, from the legacy owner id the
    /// database keeps after the account's row is gone.
    #[test]
    fn a_deleted_legacy_owners_import_scan_discards_its_shared_vault_write() {
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let fixture = DeletedScanAccountFixture::new("may09-owner-master");
        let store = &fixture.store;
        let scans: Vec<_> = ["srv_recorded", "srv_older_ledger"]
            .into_iter()
            .map(|profile| {
                let key = format!("filen_api_key_{profile}");
                let secret = format!("OWNER-KEY-{profile}");
                let scan = bridge_import_scan::Scan::begin(
                    store,
                    Some(fixture.owner),
                    vec![profile.to_string()],
                )
                .unwrap();
                scan.record(&key, bridge_import_scan::Kind::Secret, &secret)
                    .unwrap();
                store_bridge_import_secret_for_user(store, Some(fixture.owner), &key, &secret)
                    .unwrap();
                assert_eq!(
                    store.get(&key).ok().as_deref(),
                    Some(secret.as_str()),
                    "the legacy owner's private token reaches the shared vault"
                );
                (scan, key)
            })
            .collect();
        // The second ledger as an older build wrote it: no owner record.
        crate::user_partitions::open_or_init_cli()
            .unwrap()
            .execute(
                "UPDATE global_state SET value = ?1 WHERE key = ?2",
                rusqlite::params![
                    serde_json::json!({ "user": fixture.owner }).to_string(),
                    format!("bridge_import_scan_{}", scans[1].0.id()),
                ],
            )
            .map(|changed| assert_eq!(changed, 1, "the older ledger's header is rewritten"))
            .unwrap();

        crate::user_partitions::cli_delete_user(store, fixture.owner).unwrap();
        for (scan, key) in &scans {
            bridge_import_scan::settle(store, scan.id()).unwrap();
            assert!(
                store.get(key).is_err(),
                "the deleted legacy owner's cancelled write stays in the shared vault: {key}"
            );
        }
    }

    /// MAY-09 counterpart: a non-owner's import scan keeps its private Filen
    /// key in its partition alone; that account is deleted before the scan
    /// settles. The legacy owner's own shared vault copy, under the same key
    /// and with the same value, is left alone.
    #[test]
    fn a_deleted_non_owners_import_scan_leaves_the_owners_vault_copy() {
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let fixture = DeletedScanAccountFixture::new("may09-other-master");
        let store = &fixture.store;
        let key = "filen_api_key_srv_shared";
        let secret = "IDENTICAL-FILEN-KEY";
        store.store(key, secret).unwrap();
        let scan = bridge_import_scan::Scan::begin(
            store,
            Some(fixture.other),
            vec!["srv_shared".to_string()],
        )
        .unwrap();
        scan.record(key, bridge_import_scan::Kind::Secret, secret)
            .unwrap();
        store_bridge_import_secret_for_user(store, Some(fixture.other), key, secret).unwrap();

        crate::user_partitions::cli_delete_user(store, fixture.other).unwrap();
        bridge_import_scan::settle(store, scan.id()).unwrap();
        assert_eq!(
            store.get(key).ok().as_deref(),
            Some(secret),
            "a deleted non-owner's settle must not take the legacy owner's vault copy"
        );
        assert_eq!(
            crate::user_partitions::resolve_credential_for_user_owner_aware(
                store,
                fixture.owner,
                key
            )
            .unwrap()
            .map(|v| v.to_string()),
            Some(secret.to_string())
        );
    }

    /// CodeRabbit r4931246057: a build before 4.2.9 wrote a non-owner's
    /// imported Filen key to the shared vault as well as its partition, and
    /// its ledger has no `legacy_owner` record. Settling such a ledger after
    /// the upgrade still removes the cancelled import's shared vault copy,
    /// with the account present and with it deleted. Red if the settle
    /// applies the new partition-only rule to the older write.
    #[test]
    fn an_older_non_owner_ledger_discards_its_shared_filen_vault_write() {
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let fixture = DeletedScanAccountFixture::new("cr-older-ledger-master");
        let store = &fixture.store;
        let scans: Vec<_> = ["srv_older_present", "srv_older_deleted"]
            .into_iter()
            .map(|profile| {
                let key = format!("filen_api_key_{profile}");
                let secret = format!("BOB-OLDER-KEY-{profile}");
                let scan = bridge_import_scan::Scan::begin(
                    store,
                    Some(fixture.other),
                    vec![profile.to_string()],
                )
                .unwrap();
                scan.record(&key, bridge_import_scan::Kind::Secret, &secret)
                    .unwrap();
                // The older build's write: the partition row and the shared
                // vault key.
                store_bridge_import_secret_for_user(store, Some(fixture.other), &key, &secret)
                    .unwrap();
                store.store(&key, &secret).unwrap();
                crate::user_partitions::open_or_init_cli()
                    .unwrap()
                    .execute(
                        "UPDATE global_state SET value = ?1 WHERE key = ?2",
                        rusqlite::params![
                            serde_json::json!({ "user": fixture.other }).to_string(),
                            format!("bridge_import_scan_{}", scan.id()),
                        ],
                    )
                    .map(|changed| assert_eq!(changed, 1, "the older ledger's header"))
                    .unwrap();
                (scan, key)
            })
            .collect();

        // The account still exists.
        bridge_import_scan::settle(store, scans[0].0.id()).unwrap();
        assert!(
            store.get(&scans[0].1).is_err(),
            "the older non-owner write stays in the shared vault"
        );
        assert_eq!(
            crate::user_partitions::resolve_credential_for_user_owner_aware(
                store,
                fixture.other,
                &scans[0].1
            )
            .unwrap(),
            None,
            "the cancelled import's partition row is removed"
        );

        // The account was deleted since.
        crate::user_partitions::cli_delete_user(store, fixture.other).unwrap();
        bridge_import_scan::settle(store, scans[1].0.id()).unwrap();
        assert!(
            store.get(&scans[1].1).is_err(),
            "the deleted non-owner's older write stays in the shared vault"
        );
    }

    /// CodeRabbit r4668518983: an rclone export captured under account A
    /// reads A's OAuth token and A's OneDrive drive selectors even while
    /// account B is the active one, the selectors can no longer be paired
    /// with another account's token.
    #[test]
    fn rclone_onedrive_selectors_follow_the_captured_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::rclone_onedrive_selectors_follow_the_captured_account",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        use crate::providers::oauth2::{OAuth2Manager, OAuthProvider, StoredTokens};
        use crate::user_partitions as partitions;
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::tempdir().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("export-selectors-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("export-selectors-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account")
            .id;
        for (user, tag) in [(first, "first"), (second, "second")] {
            OAuth2Manager::new()
                .with_credential_user(Some(user))
                .store_tokens(
                    OAuthProvider::OneDrive,
                    "shared",
                    &StoredTokens {
                        access_token: format!("{tag}-access"),
                        refresh_token: Some(format!("{tag}-refresh")),
                        expires_at: None,
                        token_type: "Bearer".into(),
                        scopes: vec![],
                    },
                )
                .expect("store the account's token");
            for (key, value) in [
                (
                    "onedrive_drive_id_shared".to_string(),
                    format!("drive-{tag}"),
                ),
                (
                    "onedrive_drive_type_shared".to_string(),
                    format!("type-{tag}"),
                ),
            ] {
                partitions::store_credential_for_user(
                    &store,
                    user,
                    &key,
                    "onedrive_drive_id",
                    &value,
                )
                .expect("store the account's selector");
            }
        }
        // The export was captured under `first`; `second` is active now.
        partitions::set_active_user(&conn, second).expect("switch active account");

        let mut options = None;
        inject_rclone_oauth_export_options(&mut options, &store, Some(first), "onedrive", "shared")
            .expect("the captured account's token is read");
        inject_rclone_onedrive_export_options(
            &mut options,
            &store,
            Some(first),
            "onedrive",
            "shared",
        );
        let options = options.expect("options object");
        let token = options
            .get("__aeroftp_oauth_token")
            .and_then(|v| v.as_str())
            .expect("oauth token injected");
        assert!(
            token.contains("first-access"),
            "the token is the captured account's: {token}"
        );
        assert_eq!(
            options.get("drive_id").and_then(|v| v.as_str()),
            Some("drive-first"),
            "the drive id is the captured account's"
        );
        assert_eq!(
            options.get("drive_type").and_then(|v| v.as_str()),
            Some("type-first"),
            "the drive type is the captured account's"
        );
    }

    #[test]
    fn finish_bridge_import_enforces_shared_vault_write_cap_across_sts_tokens_and_passwords() {
        let parsed = json!({
            "servers": [
                {
                    "id": "sts-1",
                    "name": "First STS",
                    "host": "",
                    "port": 443,
                    "username": "ASIA1",
                    "protocol": "s3",
                    "credential": "secret-1",
                    "options": { "region": "us-east-1", "sessionToken": "TOK-1" }
                },
                {
                    "id": "sts-2",
                    "name": "Second STS",
                    "host": "",
                    "port": 443,
                    "username": "ASIA2",
                    "protocol": "s3",
                    "credential": "secret-2",
                    "options": { "region": "us-east-1", "sessionToken": "TOK-2" }
                },
                {
                    "id": "static-3",
                    "name": "Third Static",
                    "host": "",
                    "port": 443,
                    "username": "AKIA3",
                    "protocol": "s3",
                    "credential": "secret-3",
                    "options": { "region": "us-east-1" }
                }
            ],
            "skipped": [],
            "warnings": [],
            "sourcePath": "/tmp/credentials",
            "totalRemotes": 3
        });

        // Cap of 3 writes: First STS takes 2 (token + password); Second STS
        // needs 2 (would be 4 > 3), so neither half is written and Third Static
        // stays unstored after the cap triggers. Every sessionToken is still
        // stripped from the redacted response.
        let mut writes: Vec<(String, String)> = Vec::new();
        let mut write = |k: &str, v: &str| -> Result<(), String> {
            writes.push((k.to_string(), v.to_string()));
            Ok(())
        };
        let out = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut write),
            None,
            &crate::profile_security::RelaxationPolicy::ResetAll,
            3,
        )
        .unwrap();

        assert_eq!(
            writes,
            vec![
                ("aws_session_token_sts-1".to_string(), "TOK-1".to_string()),
                ("server_sts-1".to_string(), "secret-1".to_string()),
            ],
            "cap must prevent writing either half of an over-budget STS pair"
        );
        let servers = out["servers"].as_array().unwrap();
        assert_eq!(servers[0]["hasStoredSessionToken"], true);
        assert_eq!(servers[0]["hasStoredCredential"], true);
        assert_eq!(servers[1]["hasStoredSessionToken"], false);
        assert_eq!(servers[1]["hasStoredCredential"], false);
        assert_eq!(servers[2]["hasStoredCredential"], false);
        for s in servers {
            assert!(
                s["options"].get("sessionToken").is_none(),
                "sessionToken must always be stripped from options even past the write cap: {s}"
            );
        }
        let serialized = out.to_string();
        assert!(!serialized.contains("TOK-1"));
        assert!(!serialized.contains("TOK-2"));
        let warnings = out["warnings"].as_array().unwrap();
        assert!(
            warnings.iter().any(|w| w["name"] == "Second STS"
                && w["reason"]
                    .as_str()
                    .unwrap_or("")
                    .contains("import is too large")),
            "over-cap STS profile must emit import-too-large warnings: {warnings:?}"
        );

        // Failed vault writes also consume budget so a failing vault cannot
        // trigger unbounded retries past the cap.
        let mut attempts = 0usize;
        let mut fail_write = |_: &str, _: &str| -> Result<(), String> {
            attempts += 1;
            Err("disk full".to_string())
        };
        let failed = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut fail_write),
            None,
            &crate::profile_security::RelaxationPolicy::ResetAll,
            2,
        )
        .unwrap();
        assert_eq!(
            attempts, 2,
            "failed write attempts must count against the cap"
        );
        assert_eq!(failed["servers"][0]["hasStoredSessionToken"], false);
        assert_eq!(failed["servers"][0]["hasStoredCredential"], false);
    }

    /// An STS profile is offered for import only when BOTH halves of its
    /// credential pair (password + session token) were stored. If exactly one
    /// write succeeds, the stored half is deleted again, the profile is omitted
    /// from `servers`, listed in `skipped`, and the warning stays. Both
    /// mixed-success orders and the successful two-write case are pinned.
    #[test]
    fn an_sts_profile_is_offered_only_when_both_secrets_store() {
        let parsed = json!({
            "servers": [
                {
                    "id": "sts-9",
                    "name": "Ninth STS",
                    "host": "",
                    "port": 443,
                    "username": "ASIA9",
                    "protocol": "s3",
                    "credential": "secret-9",
                    "options": { "region": "us-east-1", "sessionToken": "TOK-9" }
                }
            ],
            "skipped": [],
            "warnings": [],
            "sourcePath": "/tmp/credentials",
            "totalRemotes": 1
        });
        let policy = crate::profile_security::RelaxationPolicy::ResetAll;
        // The write and delete closures share the fake vault through a RefCell.
        let vault = std::cell::RefCell::new(HashMap::<String, String>::new());
        let deletes = std::cell::RefCell::new(Vec::<String>::new());
        let write_all = |k: &str, v: &str| -> Result<(), String> {
            vault.borrow_mut().insert(k.to_string(), v.to_string());
            Ok(())
        };
        let delete_key = |k: &str| -> Result<(), String> {
            deletes.borrow_mut().push(k.to_string());
            vault.borrow_mut().remove(k);
            Ok(())
        };

        // Both writes succeed: offered with both flags true, nothing skipped.
        let out = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut |k: &str, v: &str| write_all(k, v)),
            Some(&mut |k: &str| delete_key(k)),
            &policy,
            MAX_IMPORTED_CREDENTIALS,
        )
        .unwrap();
        assert_eq!(out["servers"].as_array().unwrap().len(), 1);
        assert_eq!(out["servers"][0]["hasStoredSessionToken"], true);
        assert_eq!(out["servers"][0]["hasStoredCredential"], true);
        assert_eq!(out["skipped"].as_array().unwrap().len(), 0);
        assert!(deletes.borrow().is_empty());

        // Token write fails, password write succeeds: the password half is
        // deleted again and the profile is NOT offered.
        vault.borrow_mut().clear();
        deletes.borrow_mut().clear();
        let out = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut |k: &str, v: &str| {
                if k.starts_with("aws_session_token_") {
                    return Err("disk full".to_string());
                }
                write_all(k, v)
            }),
            Some(&mut |k: &str| delete_key(k)),
            &policy,
            MAX_IMPORTED_CREDENTIALS,
        )
        .unwrap();
        assert_eq!(
            out["servers"].as_array().unwrap().len(),
            0,
            "a profile with only its password stored must not be offered: {out}"
        );
        assert_eq!(deletes.borrow().as_slice(), ["server_sts-9".to_string()]);
        assert!(
            vault.borrow().is_empty(),
            "the stored half must be cleaned up, vault left: {:?}",
            vault.borrow()
        );
        let skipped = out["skipped"].as_array().unwrap();
        assert!(
            skipped
                .iter()
                .any(|s| s["kind"] == "partial-credentials" && s["name"] == "Ninth STS"),
            "the omitted profile must be listed in skipped: {skipped:?}"
        );
        assert!(
            out["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["name"] == "Ninth STS"
                    && w["reason"]
                        .as_str()
                        .unwrap_or("")
                        .contains("only half stored")),
            "the warning must stay so the operator knows to retry: {out}"
        );
        assert!(!out.to_string().contains("TOK-9"));
        assert!(!out.to_string().contains("secret-9"));

        // Password write fails, token write succeeds: the token half is
        // deleted again and the profile is NOT offered.
        vault.borrow_mut().clear();
        deletes.borrow_mut().clear();
        let out = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut |k: &str, v: &str| {
                if k.starts_with("server_") {
                    return Err("disk full".to_string());
                }
                write_all(k, v)
            }),
            Some(&mut |k: &str| delete_key(k)),
            &policy,
            MAX_IMPORTED_CREDENTIALS,
        )
        .unwrap();
        assert_eq!(
            out["servers"].as_array().unwrap().len(),
            0,
            "a profile with only its session token stored must not be offered: {out}"
        );
        assert_eq!(
            deletes.borrow().as_slice(),
            ["aws_session_token_sts-9".to_string()]
        );
        assert!(vault.borrow().is_empty());
        assert!(
            out["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["kind"] == "partial-credentials"),
            "{out}"
        );
    }

    /// When the rollback delete of a half-stored STS pair FAILS, the failure
    /// must surface as a warning that names only the key left behind and which
    /// half it is (never the secret value), and the profile must stay omitted.
    /// Both rollback directions are pinned.
    #[test]
    fn a_failed_pair_rollback_delete_is_reported_and_the_profile_stays_omitted() {
        let parsed = json!({
            "servers": [
                {
                    "id": "sts-9",
                    "name": "Ninth STS",
                    "host": "",
                    "port": 443,
                    "username": "ASIA9",
                    "protocol": "s3",
                    "credential": "secret-9",
                    "options": { "region": "us-east-1", "sessionToken": "TOK-9" }
                }
            ],
            "skipped": [],
            "warnings": [],
            "sourcePath": "/tmp/credentials",
            "totalRemotes": 1
        });
        let policy = crate::profile_security::RelaxationPolicy::ResetAll;
        let fail_delete = |_k: &str| -> Result<(), String> { Err("vault locked".to_string()) };

        // Direction 1: token stored, password write failed, token delete
        // fails -> the leftover session-token key is named, profile omitted.
        let out = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut |k: &str, v: &str| -> Result<(), String> {
                if k.starts_with("server_") {
                    return Err("disk full".to_string());
                }
                let _ = v;
                Ok(())
            }),
            Some(&mut |k: &str| fail_delete(k)),
            &policy,
            MAX_IMPORTED_CREDENTIALS,
        )
        .unwrap();
        assert_eq!(
            out["servers"].as_array().unwrap().len(),
            0,
            "the profile must stay omitted when the rollback delete fails: {out}"
        );
        assert!(
            out["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["name"] == "Ninth STS"
                    && w["reason"].as_str().unwrap_or("").contains(
                        "could not remove the stored session token (aws_session_token_sts-9)"
                    )),
            "the leftover session-token key must be named: {out}"
        );
        assert!(
            out["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["kind"] == "partial-credentials"),
            "{out}"
        );
        assert!(!out.to_string().contains("TOK-9"));

        // Direction 2: password stored, token write failed, password delete
        // fails -> the leftover password key is named, profile omitted.
        let out = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut |k: &str, _v: &str| -> Result<(), String> {
                if k.starts_with("aws_session_token_") {
                    return Err("disk full".to_string());
                }
                Ok(())
            }),
            Some(&mut |k: &str| fail_delete(k)),
            &policy,
            MAX_IMPORTED_CREDENTIALS,
        )
        .unwrap();
        assert_eq!(
            out["servers"].as_array().unwrap().len(),
            0,
            "the profile must stay omitted when the rollback delete fails: {out}"
        );
        assert!(
            out["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["name"] == "Ninth STS"
                    && w["reason"]
                        .as_str()
                        .unwrap_or("")
                        .contains("could not remove the stored password (server_sts-9)")),
            "the leftover password key must be named: {out}"
        );
        assert!(!out.to_string().contains("secret-9"));
    }

    /// A bridge scan reports the account it wrote its secrets into
    /// (`scanUserId`), so the commit can refuse when the active account changed
    /// between scan and commit. The secrets themselves must land in that same
    /// account's partition and nowhere else.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_scan_reports_and_targets_the_active_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_scan_reports_and_targets_the_active_account",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic scan user master").unwrap();
        CredentialStore::unlock_with_master("synthetic scan user master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::set_active_user(&conn, first).unwrap();
        drop(conn);

        let cred_file = dir.path().join("credentials");
        std::fs::write(
            &cred_file,
            "[scan-sts]\naws_access_key_id = AKIASCAN\naws_secret_access_key = scan-secret\naws_session_token = SCAN-TOKEN\n",
        )
        .unwrap();
        let scan = import_bridge_config(
            "aws".to_string(),
            cred_file.to_string_lossy().to_string(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            scan["scanUserId"].as_i64(),
            Some(first),
            "the scan must report the account it wrote into: {scan}"
        );
        let id = scan["servers"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(scan["servers"][0]["hasStoredSessionToken"], true);
        let key = crate::profile_loader::aws_session_token_vault_key(&id);
        assert_eq!(
            crate::profile_loader::resolve_vault_s3_session_token_owner_aware(
                &store,
                Some(first),
                &key
            )
            .unwrap()
            .as_deref(),
            Some("SCAN-TOKEN"),
            "the scanned token must land in the scan account's partition"
        );
        assert_eq!(
            crate::profile_loader::resolve_vault_s3_session_token_owner_aware(
                &store,
                Some(second),
                &key
            )
            .unwrap(),
            None,
            "the other account must never see the scanned token"
        );

        // After a switch the next scan reports the new active account.
        let conn = crate::user_partitions::open_or_init_cli().unwrap();
        crate::user_partitions::set_active_user(&conn, second).unwrap();
        drop(conn);
        let cred_file2 = dir.path().join("credentials2");
        std::fs::write(
            &cred_file2,
            "[scan-sts-2]\naws_access_key_id = AKIASCAN2\naws_secret_access_key = scan-secret-2\n",
        )
        .unwrap();
        let scan2 = import_bridge_config(
            "aws".to_string(),
            cred_file2.to_string_lossy().to_string(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(scan2["scanUserId"].as_i64(), Some(second), "{scan2}");

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// With the vault open but the active-account lookup FAILING, a bridge scan
    /// must fail closed before the prepass or any secret storage: it must not
    /// write secrets into the legacy store, and it must not report
    /// `scanUserId: null`, which would falsely claim a confirmed legacy scan.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_failed_active_account_lookup_fails_the_scan_closed() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_failed_active_account_lookup_fails_the_scan_closed",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic lookup fail master").unwrap();
        CredentialStore::unlock_with_master("synthetic lookup fail master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        // Corrupt the persisted active-account id: the lookup then fails.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO global_state (key, value, updated_at) VALUES ('active_user_id', 'not-a-number', 0)",
                [],
            )
            .unwrap();
        }
        let before = store.list_accounts().unwrap();

        let cred_file = dir.path().join("credentials");
        std::fs::write(
            &cred_file,
            "[scan-sts]\naws_access_key_id = AKIASCAN\naws_secret_access_key = scan-secret\naws_session_token = SCAN-TOKEN\n",
        )
        .unwrap();
        let err = import_bridge_config(
            "aws".to_string(),
            cred_file.to_string_lossy().to_string(),
            None,
        )
        .await
        .expect_err("a failed active-account lookup with the vault open must fail the scan");
        assert!(
            err.contains("Active account lookup failed"),
            "the scan must report the lookup failure: {err}"
        );
        let after = store.list_accounts().unwrap();
        assert_eq!(
            before, after,
            "no secret may be written to the legacy store when the lookup failed"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// An inline session token under EITHER spelling short-circuits the vault
    /// read and is rewritten under the canonical `sessionToken` key so the AWS
    /// writer sees it: a `session_token`-only profile, and a blank
    /// `sessionToken` with a usable `session_token`, both carry the token; a
    /// usable inline token also wins over the vaulted one.
    #[test]
    fn inject_aws_session_token_export_option_canonicalizes_both_inline_spellings() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::inject_aws_session_token_export_option_canonicalizes_both_inline_spellings",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic inline token master").unwrap();
        CredentialStore::unlock_with_master("synthetic inline token master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        drop(conn);
        // A vaulted token exists for this profile id: inline tokens must win.
        store
            .store(
                &crate::profile_loader::aws_session_token_vault_key("srv-x"),
                "VAULT-TOK",
            )
            .unwrap();

        // snake_case only: canonicalized up to sessionToken.
        let mut opts = Some(json!({"region": "us-east-1", "session_token": "SNAKE-TOK"}));
        inject_aws_session_token_export_option_for_user(
            &mut opts,
            &store,
            Some(first),
            "s3",
            "srv-x",
            true,
        )
        .unwrap();
        assert_eq!(
            opts.as_ref().unwrap()["sessionToken"].as_str(),
            Some("SNAKE-TOK"),
            "a session_token-only profile must be exported under sessionToken: {opts:?}"
        );

        // Blank camelCase + usable snake_case: the fallback wins.
        let mut opts = Some(json!({"sessionToken": "   ", "session_token": "FALLBACK-TOK"}));
        inject_aws_session_token_export_option_for_user(
            &mut opts,
            &store,
            Some(first),
            "s3",
            "srv-x",
            true,
        )
        .unwrap();
        assert_eq!(
            opts.as_ref().unwrap()["sessionToken"].as_str(),
            Some("FALLBACK-TOK"),
            "a blank sessionToken must fall back to the usable session_token: {opts:?}"
        );

        // Usable camelCase inline token wins over the vaulted one.
        let mut opts = Some(json!({"sessionToken": "INLINE-TOK"}));
        inject_aws_session_token_export_option_for_user(
            &mut opts,
            &store,
            Some(first),
            "s3",
            "srv-x",
            true,
        )
        .unwrap();
        assert_eq!(
            opts.as_ref().unwrap()["sessionToken"].as_str(),
            Some("INLINE-TOK"),
            "an inline token must win over the vault token: {opts:?}"
        );

        // No inline token at all: the vault token is injected as before.
        let mut opts = Some(json!({"region": "us-east-1"}));
        inject_aws_session_token_export_option_for_user(
            &mut opts,
            &store,
            Some(first),
            "s3",
            "srv-x",
            true,
        )
        .unwrap();
        assert_eq!(
            opts.as_ref().unwrap()["sessionToken"].as_str(),
            Some("VAULT-TOK")
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// R13 pin: the rclone provider-secret prepass writes into the account
    /// captured BEFORE the scan, not into whichever account is active when a
    /// write runs. With the active account switched to the second account, a
    /// prepass captured for the first still lands the OAuth token in the first
    /// account's partition only.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_rclone_prepass_writes_into_the_captured_account_not_the_active_one() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::the_rclone_prepass_writes_into_the_captured_account_not_the_active_one",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic prepass master").unwrap();
        CredentialStore::unlock_with_master("synthetic prepass master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::set_active_user(&conn, first).unwrap();
        drop(conn);

        let conf = dir.path().join("rclone.conf");
        std::fs::write(
            &conf,
            "[gdrive]\ntype = drive\nclient_id = app\nclient_secret = s\n\
             token = {\"access_token\":\"PREPASS-TOKEN\",\"refresh_token\":\"r\"}\n",
        )
        .unwrap();
        let result = crate::rclone_import::import_rclone(&conf).unwrap();
        let (profile_id, _) = result.secrets_in_server_order()[0];
        let profile_id = profile_id.clone();

        // The active account switches to the second account BEFORE the prepass
        // writes: the captured id must still win.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_active_user(&conn, second).unwrap();
        }
        let failures = store_rclone_provider_secrets(Some(&store), &result, Some(first), None);
        assert!(
            failures.is_empty(),
            "prepass must store cleanly: {failures:?}"
        );
        let key = format!(
            "oauth_{}_{}",
            crate::oauth_vault_slug_for_protocol("googledrive").unwrap(),
            profile_id
        );
        assert_eq!(
            crate::user_partitions::resolve_credential_for_user_owner_aware(&store, first, &key)
                .unwrap()
                .map(|v| v.to_string())
                .as_deref()
                .and_then(|v| v.contains("PREPASS-TOKEN").then_some(v)),
            Some(
                result.secrets_in_server_order()[0]
                    .1
                    .oauth
                    .as_deref()
                    .unwrap()
            ),
            "the token must land in the captured (first) account's partition"
        );
        assert!(
            crate::user_partitions::resolve_credential_for_user_owner_aware(&store, second, &key)
                .unwrap()
                .is_none(),
            "the account active at write time must not receive the captured account's token"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// A locked-vault scan must write nothing even when the vault unlocks
    /// before the prepass runs: `store_rclone_provider_secrets(None, ...)`
    /// uses the store captured at scan start (None = locked) and reports every
    /// secret as a locked-vault failure instead of writing into the vault that
    /// unlocked mid-parse.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_locked_vault_prepass_writes_nothing_even_if_the_vault_unlocks_before_it() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_locked_vault_prepass_writes_nothing_even_if_the_vault_unlocks_before_it",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        // The scan starts with a locked vault.
        assert!(CredentialStore::from_cache().is_none());
        let conf = dir.path().join("rclone.conf");
        std::fs::write(
            &conf,
            "[gdrive]\ntype = drive\nclient_id = app\nclient_secret = s\n\
             token = {\"access_token\":\"LATE-UNLOCK-TOKEN\",\"refresh_token\":\"r\"}\n",
        )
        .unwrap();
        let result = crate::rclone_import::import_rclone(&conf).unwrap();
        let (profile_id, _) = result.secrets_in_server_order()[0];
        let profile_id = profile_id.clone();
        // The vault unlocks mid-parse, before the prepass would run.
        CredentialStore::bootstrap_master_password("synthetic late unlock master").unwrap();
        CredentialStore::unlock_with_master("synthetic late unlock master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();

        let failures = store_rclone_provider_secrets(None, &result, None, None);
        assert_eq!(
            failures.len(),
            1,
            "every secret must be reported as a locked-vault failure: {failures:?}"
        );
        assert_eq!(failures[0].0, profile_id);
        assert!(
            failures[0].1.contains("vault is locked"),
            "unexpected failure text: {:?}",
            failures[0].1
        );
        let key = format!(
            "oauth_{}_{}",
            crate::oauth_vault_slug_for_protocol("googledrive").unwrap(),
            profile_id
        );
        assert!(
            store.get(&key).is_err(),
            "the vault that unlocked mid-parse must not receive the locked scan's secrets"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// R10 pin: one account per export run. The session token and the password
    /// of one exported S3 profile come from the SAME captured account even
    /// when the active account switches between the capture and the password
    /// read: the written credentials file carries the first account's token
    /// and password, never a mix.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_aws_export_reads_token_and_password_from_one_captured_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::an_aws_export_reads_token_and_password_from_one_captured_account",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic export capture master").unwrap();
        CredentialStore::unlock_with_master("synthetic export capture master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::set_active_user(&conn, first).unwrap();
        drop(conn);

        // Distinct per-account secrets for one profile id, so a mix is visible.
        let token_key = crate::profile_loader::aws_session_token_vault_key("sts-x");
        crate::user_partitions::store_credential_for_user(
            &store,
            first,
            &token_key,
            "aws_session_token",
            "TOKEN-OF-FIRST",
        )
        .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            second,
            &token_key,
            "aws_session_token",
            "TOKEN-OF-SECOND",
        )
        .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            first,
            "server_sts-x",
            "password",
            "PW-OF-FIRST",
        )
        .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            second,
            "server_sts-x",
            "password",
            "PW-OF-SECOND",
        )
        .unwrap();

        let servers = json!([{
            "id": "sts-x",
            "name": "sts",
            "host": "",
            "port": 443,
            "username": "ASIAX",
            "protocol": "s3",
            "providerId": "amazon-s3",
            "hasStoredSessionToken": true,
            "options": { "region": "us-east-1" }
        }])
        .to_string();
        let target = dir.path().join("credentials.ini");

        // The password read lands after an account switch: the closure flips
        // the active account to the second one, then resolves through the user
        // id the export captured. The read must still return the first
        // account's password.
        let seen_pw = std::sync::Mutex::new(String::new());
        let out = export_bridge_profiles(
            "aws",
            &servers,
            true,
            &target.to_string_lossy(),
            Some(&store),
            |user, id| {
                let conn = crate::user_partitions::open_or_init_cli().unwrap();
                crate::user_partitions::set_active_user(&conn, second).unwrap();
                drop(conn);
                let pw = vault_export_password_for_user(&store, user, id);
                if let Some(pw) = &pw {
                    seen_pw.lock().unwrap().push_str(pw);
                }
                pw
            },
        )
        .await
        .expect("the export must succeed");
        assert_eq!(out["exported"], 1, "{out}");
        assert_eq!(
            seen_pw.lock().unwrap().as_str(),
            "PW-OF-FIRST",
            "the password must come from the captured account even after a switch"
        );
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(
            written.contains("aws_session_token = TOKEN-OF-FIRST"),
            "the exported session token must be the captured account's: {written}"
        );
        assert!(
            written.contains("aws_secret_access_key = PW-OF-FIRST"),
            "the exported password must be the captured account's: {written}"
        );
        assert!(
            !written.contains("SECOND"),
            "no second-account secret may leak in: {written}"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// A credential-enabled AWS/Kopia export accepts a row only with a
    /// nonempty profile id AND a resolved password: a row failing either is
    /// skipped, never written, and not counted as exported. A credential-free
    /// export writes every row.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_aws_credential_row_without_id_or_secret_is_skipped_never_written() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::an_aws_credential_row_without_id_or_secret_is_skipped_never_written",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic aws row skip master").unwrap();
        CredentialStore::unlock_with_master("synthetic aws row skip master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();

        let row = |id: &str, name: &str| {
            json!({
                "id": id, "name": name, "host": "", "port": 443,
                "username": "ASIAX", "protocol": "s3", "providerId": "amazon-s3",
                "options": { "region": "us-east-1" }
            })
        };
        let servers = json!([
            row("sts-ok", "ok"),
            row("sts-missing", "missing"),
            row("", "noid")
        ])
        .to_string();

        // Credential-enabled: only sts-ok has both a nonempty id and a
        // resolved password (the empty-id row resolves a secret too, but its
        // id is empty).
        let target = dir.path().join("credentials.ini");
        let out = export_bridge_profiles(
            "aws",
            &servers,
            true,
            &target.to_string_lossy(),
            Some(&store),
            |_user, id| match id {
                "sts-ok" => Some("PW-OK".to_string()),
                "" => Some("PW-NOID".to_string()),
                _ => None,
            },
        )
        .await
        .expect("the export must succeed");
        assert_eq!(
            out["exported"], 1,
            "only the fully-resolved row is exported: {out}"
        );
        let skipped = out["skipped"].as_array().unwrap();
        assert!(
            skipped.iter().any(|s| s["name"] == "missing"),
            "the row without a vault secret must be skipped: {skipped:?}"
        );
        assert!(
            skipped.iter().any(|s| s["name"] == "noid"),
            "the empty-id row must be skipped even when a secret resolves: {skipped:?}"
        );
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(
            written.contains("PW-OK"),
            "the resolved row is written: {written}"
        );
        assert!(
            !written.contains("missing") && !written.contains("noid"),
            "skipped rows must not reach the file: {written}"
        );

        // Control: a credential-free export writes every row.
        let target2 = dir.path().join("credentials2.ini");
        let out2 = export_bridge_profiles(
            "aws",
            &servers,
            false,
            &target2.to_string_lossy(),
            Some(&store),
            |_user, _id| None,
        )
        .await
        .expect("the credential-free export must succeed");
        assert_eq!(
            out2["exported"], 3,
            "every row exports without credentials: {out2}"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// The bridge export is bound to the account the caller read the list
    /// under: with the active account switched after the selection (the same
    /// profile id in both accounts), the export is refused BEFORE any file is
    /// written; with the account unchanged the export works; `None` is refused
    /// while an account is active (the caller read a legacy list), and only a
    /// CONFIRMED legacy run (no active account) exports with `None`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_bridge_export_is_refused_when_the_account_switched_after_the_list_read() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_bridge_export_is_refused_when_the_account_switched_after_the_list_read",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic bridge export bind master").unwrap();
        CredentialStore::unlock_with_master("synthetic bridge export bind master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::set_active_user(&conn, first).unwrap();
        drop(conn);

        // Both accounts hold a secret for the SAME profile id, so a mix-up is
        // visible in the written file.
        crate::user_partitions::store_credential_for_user(
            &store,
            first,
            "server_sts-x",
            "password",
            "PW-FIRST",
        )
        .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            second,
            "server_sts-x",
            "password",
            "PW-SECOND",
        )
        .unwrap();
        let servers = json!([{
            "id": "sts-x", "name": "sts", "host": "", "port": 443,
            "username": "ASIAX", "protocol": "s3", "providerId": "amazon-s3",
            "options": { "region": "us-east-1" }
        }])
        .to_string();

        // Same account as the list read: the export works and carries the
        // first account's secret. Each export gets its own directory: the AWS
        // format writes a credentials/config PAIR, and a shared directory
        // would make the second export's config collide with the first's.
        let ok_dir = dir.path().join("ok");
        std::fs::create_dir(&ok_dir).unwrap();
        let ok_file = ok_dir.join("credentials.ini");
        let out = export_bridge_config(
            "aws".to_string(),
            servers.clone(),
            true,
            ok_file.to_string_lossy().into_owned(),
            Some(first),
        )
        .await
        .expect("the same-account export must succeed");
        assert_eq!(out["exported"], 1, "{out}");
        let written = std::fs::read_to_string(&ok_file).unwrap();
        assert!(written.contains("PW-FIRST"), "{written}");

        // The active account switched to the second one after the selection,
        // while the export still carries the captured list account: refused,
        // and NO file is written.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_active_user(&conn, second).unwrap();
        }
        let switched_dir = dir.path().join("switched");
        std::fs::create_dir(&switched_dir).unwrap();
        let switched_file = switched_dir.join("credentials.ini");
        let err = export_bridge_config(
            "aws".to_string(),
            servers.clone(),
            true,
            switched_file.to_string_lossy().into_owned(),
            Some(first),
        )
        .await
        .expect_err("an export whose list was read under another account must be refused");
        assert_eq!(err, crate::user_partitions::ACCOUNT_CHANGED);
        assert!(
            !switched_file.exists(),
            "a refused export must not write a file"
        );

        // `None` while an account IS active is refused: the caller read a
        // legacy list, and the export must not pair it with the now-active
        // account's secrets. No file is written.
        let none_dir = dir.path().join("none");
        std::fs::create_dir(&none_dir).unwrap();
        let none_file = none_dir.join("credentials.ini");
        let err = export_bridge_config(
            "aws".to_string(),
            servers.clone(),
            true,
            none_file.to_string_lossy().into_owned(),
            None,
        )
        .await
        .expect_err("a None-account export under an active account must be refused");
        assert_eq!(err, crate::user_partitions::ACCOUNT_CHANGED);
        assert!(
            !none_file.exists(),
            "a refused export must not write a file"
        );

        // A CONFIRMED legacy run (no active account) exports with `None` and
        // reads the legacy vault keys only. A stale captured id is refused in
        // that state too.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute(
                "UPDATE global_state SET value = '' WHERE key = 'active_user_id'",
                [],
            )
            .unwrap();
        }
        store.store("server_sts-x", "PW-LEGACY").unwrap();
        let stale_dir = dir.path().join("stale");
        std::fs::create_dir(&stale_dir).unwrap();
        let stale_file = stale_dir.join("credentials.ini");
        let err = export_bridge_config(
            "aws".to_string(),
            servers.clone(),
            true,
            stale_file.to_string_lossy().into_owned(),
            Some(first),
        )
        .await
        .expect_err("a captured id with no active account must be refused");
        assert_eq!(err, crate::user_partitions::ACCOUNT_CHANGED);
        assert!(!stale_file.exists());
        let legacy_dir = dir.path().join("legacy");
        std::fs::create_dir(&legacy_dir).unwrap();
        let legacy_file = legacy_dir.join("credentials.ini");
        let out = export_bridge_config(
            "aws".to_string(),
            servers,
            true,
            legacy_file.to_string_lossy().into_owned(),
            None,
        )
        .await
        .expect("a confirmed legacy run exports with None");
        assert_eq!(out["exported"], 1, "{out}");
        let written = std::fs::read_to_string(&legacy_file).unwrap();
        // A confirmed legacy run reads the legacy owner's copy: its
        // partition row wins over the raw vault key, and no other account's
        // row is ever read.
        assert!(written.contains("PW-FIRST"), "{written}");
        assert!(!written.contains("PW-LEGACY"), "{written}");
        assert!(!written.contains("PW-SECOND"), "{written}");

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// A bridge-import secret write that fails HALFWAY (vault written, active
    /// partition mirror refused because the active account is locked) rolls
    /// back: the prior value is restored when it existed, and the newly
    /// written entry is deleted when it did not.
    #[test]
    fn a_half_failed_bridge_secret_write_rolls_back_to_prior_or_deletes_the_new_entry() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_half_failed_bridge_secret_write_rolls_back_to_prior_or_deletes_the_new_entry",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic bridge rollback master").unwrap();
        CredentialStore::unlock_with_master("synthetic bridge rollback master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        // A passphrase-protected secondary account, active but NOT unlocked
        // (no AEROFTP_USER_PASSPHRASE): its partition mirror refuses the write.
        let locked = crate::user_partitions::create_user(
            &mut conn,
            &root_key,
            "Locked Second",
            None,
            None,
            Some("synthetic user passphrase"),
        )
        .unwrap()
        .id;
        crate::user_partitions::set_active_user(&conn, locked).unwrap();
        drop(conn);

        // Case 1: a prior value exists -> the half-failed write restores it.
        store.store("server_rb16", "PRIOR-VALUE").unwrap();
        store_bridge_import_secret_for_user(&store, None, "server_rb16", "NEW-VALUE")
            .expect_err("the dual write must fail on the locked active partition");
        assert_eq!(
            store.get("server_rb16").unwrap(),
            "PRIOR-VALUE",
            "the prior value must be restored after the half-failed write"
        );

        // Case 2: no prior value -> the newly written vault entry is deleted.
        assert!(store.get("server_rb16new").is_err());
        store_bridge_import_secret_for_user(&store, None, "server_rb16new", "NEW-VALUE")
            .expect_err("the dual write must fail on the locked active partition");
        assert!(
            store.get("server_rb16new").is_err(),
            "the half-written new entry must be deleted, not left behind"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// A confirmed legacy-only capture (`user_id = None`, no account active at
    /// capture) must refuse with ACCOUNT_CHANGED when an account has become
    /// active by the time the write runs, and the shared vault must be left
    /// untouched: the None branch never re-resolves the active account, neither
    /// for a plain secret nor for an `aws_session_token_*` key.
    #[test]
    fn a_legacy_capture_refuses_the_write_when_an_account_activates_before_it() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_legacy_capture_refuses_the_write_when_an_account_activates_before_it",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic legacy capture master").unwrap();
        CredentialStore::unlock_with_master("synthetic legacy capture master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        // The migrated CLI activates a default account; clear the active row
        // to get the confirmed legacy-only capture (no account active).
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                .unwrap();
        }
        assert!(
            crate::user_partitions::cli_get_active_user(&store)
                .unwrap()
                .is_none(),
            "cleared active row must confirm the legacy-only capture"
        );
        store.store("server_rb20", "LEGACY-PRIOR").unwrap();
        store
            .store("aws_session_token_rb20", "LEGACY-TOKEN")
            .unwrap();

        // An account activates between the confirmed-legacy capture and the write.
        {
            let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
            let root_key = store.derive_user_partition_wrapping_key();
            let first = crate::user_partitions::create_user(
                &mut conn, &root_key, "First", None, None, None,
            )
            .unwrap()
            .id;
            crate::user_partitions::set_active_user(&conn, first).unwrap();
        }

        for key in ["server_rb20", "aws_session_token_rb20"] {
            let err = store_bridge_import_secret_for_user(&store, None, key, "NEW-VALUE")
                .expect_err("a legacy capture must refuse once an account is active");
            assert_eq!(
                err,
                crate::user_partitions::ACCOUNT_CHANGED,
                "key {key}: {err}"
            );
        }
        assert_eq!(
            store.get("server_rb20").unwrap(),
            "LEGACY-PRIOR",
            "the vault must be untouched by the refused write"
        );
        assert_eq!(
            store.get("aws_session_token_rb20").unwrap(),
            "LEGACY-TOKEN",
            "the vault token must be untouched by the refused write"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// A snapshot READ failure (a locked secondary account's partition cannot
    /// be read while the shared vault holds the legacy owner's entry) must
    /// abort the bridge-import write BEFORE anything is written: the old code
    /// swallowed the read error into `None`, proceeded with the dual write, and
    /// the rollback then DELETED the shared vault entry.
    #[test]
    fn a_snapshot_read_failure_aborts_the_bridge_secret_write_before_any_write() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_snapshot_read_failure_aborts_the_bridge_secret_write_before_any_write",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic bridge snapshot master").unwrap();
        CredentialStore::unlock_with_master("synthetic bridge snapshot master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        // A passphrase-protected secondary account, NOT unlocked in this session.
        let locked = crate::user_partitions::create_user(
            &mut conn,
            &root_key,
            "Locked Second",
            None,
            None,
            Some("synthetic user passphrase"),
        )
        .unwrap()
        .id;
        drop(conn);

        // The shared vault holds the legacy owner's entry for this key.
        store.store("server_rb19", "LEGACY-VALUE").unwrap();
        let err = store_bridge_import_secret_for_user(&store, Some(locked), "server_rb19", "NEW")
            .expect_err("the snapshot read of the locked partition must abort the write");
        assert!(
            err.contains("USER_LOCKED"),
            "the abort must come from the locked partition read, before any write: {err}"
        );
        assert_eq!(
            store.get("server_rb19").unwrap(),
            "LEGACY-VALUE",
            "the shared vault entry of the legacy owner must be intact"
        );
        let conn = crate::user_partitions::open_or_init_cli().unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM user_credentials WHERE user_id = ?1 AND credential_id = ?2",
                rusqlite::params![locked, "server_rb19"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            rows, 0,
            "no partition row may be created by the aborted write"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// A dual write that fails HALFWAY (vault written, partition mirror
    /// refused) rolls back each slot independently: the vault slot goes back to
    /// its exact prior value (or is deleted when it had none) while the
    /// partition slot, which never received the new value, keeps its own prior
    /// value untouched.
    #[test]
    fn a_partial_dual_write_restores_the_vault_and_partition_slots_independently() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "bridge_commands::tests::a_partial_dual_write_restores_the_vault_and_partition_slots_independently",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic bridge partial master").unwrap();
        CredentialStore::unlock_with_master("synthetic bridge partial master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        // An unlocked secondary account: its partition is readable, so the
        // snapshot succeeds and only the mirror is refused below.
        let uid = crate::user_partitions::create_user(
            &mut conn,
            &root_key,
            "Plain Second",
            None,
            None,
            None,
        )
        .unwrap()
        .id;
        drop(conn);

        // Case 1: both slots hold DIFFERENT prior values; the vault write lands,
        // the partition mirror is refused, and each slot must come back to its
        // own prior value.
        store.store("server_rb18", "OLD-VAULT").unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            uid,
            "server_rb18",
            "server",
            "OLD-PART",
        )
        .unwrap();
        crate::user_partitions::PARTITION_WRITE_REFUSED_THREAD_LOCAL.with(|c| c.set(true));
        let err = store_bridge_import_secret_for_user(&store, Some(uid), "server_rb18", "NEW")
            .expect_err("the refused partition mirror must fail the dual write");
        crate::user_partitions::PARTITION_WRITE_REFUSED_THREAD_LOCAL.with(|c| c.set(false));
        assert!(
            err.contains("refused"),
            "the failure must be the refused mirror: {err}"
        );
        assert_eq!(
            store.get("server_rb18").unwrap(),
            "OLD-VAULT",
            "the vault slot must be restored to its own prior value"
        );
        assert_eq!(
            crate::user_partitions::resolve_credential_for_user(&store, uid, "server_rb18")
                .unwrap()
                .map(|z| z.to_string()),
            Some("OLD-PART".to_string()),
            "the partition slot never received the new value and must be untouched"
        );

        // Case 2: no prior value anywhere; the landed vault copy of the new
        // secret must be deleted, and no partition row may appear.
        crate::user_partitions::PARTITION_WRITE_REFUSED_THREAD_LOCAL.with(|c| c.set(true));
        let _ = store_bridge_import_secret_for_user(&store, Some(uid), "server_rb20", "NEW");
        crate::user_partitions::PARTITION_WRITE_REFUSED_THREAD_LOCAL.with(|c| c.set(false));
        assert!(
            matches!(
                store.get("server_rb20"),
                Err(crate::credential_store::CredentialError::NotFound(_))
            ),
            "the half-written vault entry must be deleted when no prior value existed"
        );
        assert!(
            crate::user_partitions::resolve_credential_for_user(&store, uid, "server_rb20")
                .unwrap()
                .is_none(),
            "no partition row may linger for the rolled-back key"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    #[test]
    fn finish_bridge_import_enforces_vault_write_cap_in_rclone_crypt_and_filen_prepasses() {
        let parsed = json!({
            "servers": [
                {
                    "id": "crypt-1",
                    "name": "Crypt 1",
                    "host": "s3.example.com",
                    "port": 443,
                    "username": "u",
                    "protocol": "s3",
                    "initialPath": "/enc",
                    "options": {
                        "rcloneCryptEnabled": true,
                        "rcloneCryptPassword": "pw1",
                        "rcloneCryptPassword2": "salt1"
                    }
                },
                {
                    "id": "filen-1",
                    "name": "Filen 1",
                    "host": "filen.io",
                    "port": 443,
                    "username": "f@example.com",
                    "protocol": "filen",
                    "credential": "fpass",
                    "options": {
                        "filen_api_key": "FILEN-KEY-1"
                    }
                }
            ],
            "skipped": [],
            "warnings": [],
            "sourcePath": "/tmp/rclone.conf",
            "totalRemotes": 2
        });

        let mut writes: Vec<String> = Vec::new();
        let mut write = |k: &str, _: &str| -> Result<(), String> {
            writes.push(k.to_string());
            Ok(())
        };
        let out = finish_bridge_import_with_policy_and_cap(
            "rclone",
            &parsed,
            Vec::new(),
            Some(&mut write),
            None,
            &crate::profile_security::RelaxationPolicy::ResetAll,
            1,
        )
        .unwrap();
        assert!(
            writes.is_empty(),
            "cap of 1 must stop a 2-write crypt prepass before writing: {writes:?}"
        );
        let serialized = out.to_string();
        assert!(!serialized.contains("pw1"));
        assert!(!serialized.contains("salt1"));
        assert!(!serialized.contains("FILEN-KEY-1"));
        // CR-CLI #16: capped crypt profile must be omitted from `servers` (never
        // emitted as an unbound plaintext backing-folder profile) and listed in `skipped`.
        let out_servers = out["servers"].as_array().unwrap();
        assert_eq!(out_servers.len(), 1);
        assert_eq!(out_servers[0]["id"], "filen-1");
        assert_eq!(out_servers[0]["hasStoredFilenApiKey"], false);
        assert_eq!(out_servers[0]["hasStoredCredential"], false);
        let out_skipped = out["skipped"].as_array().unwrap();
        assert!(
            out_skipped
                .iter()
                .any(|s| s["name"] == "Crypt 1" && s["kind"] == "crypt"),
            "capped crypt profile must move to skipped: {out_skipped:?}"
        );

        // CR-CLI #15 Case A: exact-fit 2-write crypt pair followed by a Filen
        // API key under cap=2 stores ONLY the crypt pair and rejects the Filen key.
        let mut writes_a: Vec<String> = Vec::new();
        let mut write_a = |key: &str, _val: &str| -> Result<(), String> {
            writes_a.push(key.to_string());
            Ok(())
        };
        let out_a = finish_bridge_import_with_policy_and_cap(
            "rclone",
            &parsed,
            Vec::new(),
            Some(&mut write_a),
            None,
            &crate::profile_security::RelaxationPolicy::ResetAll,
            2,
        )
        .unwrap();
        assert_eq!(
            writes_a.len(),
            2,
            "cap=2 must store exact-fit 2-write crypt pair only: {writes_a:?}"
        );
        assert!(writes_a.iter().all(|k| k.starts_with("aerocrypt_overlay_")));
        assert_eq!(out_a["servers"][0]["hasStoredAeroCryptPassword"], true);
        assert_eq!(out_a["servers"][1]["hasStoredFilenApiKey"], false);

        // CR-CLI #15 Case B: two Filen API keys under cap=1 stores ONLY the
        // first key and warns on the second.
        let two_filen = json!({
            "servers": [
                {
                    "id": "filen-a",
                    "name": "Filen A",
                    "host": "filen.io",
                    "port": 443,
                    "username": "a@example.com",
                    "protocol": "filen",
                    "options": { "filen_api_key": "KEY-A" }
                },
                {
                    "id": "filen-b",
                    "name": "Filen B",
                    "host": "filen.io",
                    "port": 443,
                    "username": "b@example.com",
                    "protocol": "filen",
                    "options": { "filen_api_key": "KEY-B" }
                }
            ],
            "skipped": [],
            "warnings": [],
            "totalRemotes": 2
        });
        let mut writes_b: Vec<String> = Vec::new();
        let mut write_b = |key: &str, _val: &str| -> Result<(), String> {
            writes_b.push(key.to_string());
            Ok(())
        };
        let out_b = finish_bridge_import_with_policy_and_cap(
            "rclone",
            &two_filen,
            Vec::new(),
            Some(&mut write_b),
            None,
            &crate::profile_security::RelaxationPolicy::ResetAll,
            1,
        )
        .unwrap();
        assert_eq!(writes_b, vec!["filen_api_key_filen-a"]);
        assert_eq!(out_b["servers"][0]["hasStoredFilenApiKey"], true);
        assert_eq!(out_b["servers"][1]["hasStoredFilenApiKey"], false);
        assert!(
            out_b["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["name"] == "Filen B"
                    && w["reason"].as_str().unwrap_or("").contains("too large")),
            "second Filen profile must warn when cap=1 is exhausted: {}",
            out_b["warnings"]
        );
    }

    /// CR-CLI #8: `aws_security_token` (selected over `aws_session_token`) is
    /// stripped from `options.sessionToken` in BOTH preview and commit IPC
    /// responses and vaulted ONLY under `aws_session_token_<id>`.
    #[test]
    fn aws_security_token_is_redacted_from_preview_and_commit_and_vaulted() {
        let dir = tempfile::tempdir().unwrap();
        let cred_path = dir.path().join("credentials");
        std::fs::write(
            &cred_path,
            "[sts]\naws_access_key_id = ASIASEC1\naws_secret_access_key = SECRET-KEY-99\n\
             aws_security_token = SENTINEL-SEC-TOKEN-77\naws_session_token = SENTINEL-SESS-TOKEN-88\n",
        )
        .unwrap();

        let imported =
            crate::aws_credentials_import::import_aws_credentials_with_config(&cred_path, None)
                .unwrap();
        let parsed = serde_json::to_value(&imported).unwrap();

        // Preview path (vault = None): neither sentinel nor secret key reaches the webview.
        let preview = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            None,
            None,
            &crate::profile_security::RelaxationPolicy::ResetAll,
            MAX_IMPORTED_CREDENTIALS,
        )
        .unwrap();
        let preview_json = preview.to_string();
        for secret in [
            "SENTINEL-SEC-TOKEN-77",
            "SENTINEL-SESS-TOKEN-88",
            "SECRET-KEY-99",
        ] {
            assert!(
                !preview_json.contains(secret),
                "preview leaked {secret}: {preview_json}"
            );
        }
        assert!(preview["servers"][0]["options"]
            .get("sessionToken")
            .is_none());

        // Commit path (vault = Some): aws_security_token is vaulted under
        // `aws_session_token_<id>`, and neither sentinel leaks in the IPC response.
        let mut stored: Vec<(String, String)> = Vec::new();
        let mut write = |k: &str, v: &str| -> Result<(), String> {
            stored.push((k.to_string(), v.to_string()));
            Ok(())
        };
        let commit = finish_bridge_import_with_policy_and_cap(
            "aws",
            &parsed,
            Vec::new(),
            Some(&mut write),
            None,
            &crate::profile_security::RelaxationPolicy::ResetAll,
            MAX_IMPORTED_CREDENTIALS,
        )
        .unwrap();
        let commit_json = commit.to_string();
        for secret in [
            "SENTINEL-SEC-TOKEN-77",
            "SENTINEL-SESS-TOKEN-88",
            "SECRET-KEY-99",
        ] {
            assert!(
                !commit_json.contains(secret),
                "commit leaked {secret}: {commit_json}"
            );
        }
        let id = commit["servers"][0]["id"].as_str().unwrap();
        assert_eq!(commit["servers"][0]["hasStoredSessionToken"], true);
        assert!(
            stored.iter().any(|(k, v)| k
                == &crate::profile_loader::aws_session_token_vault_key(id)
                && v == "SENTINEL-SEC-TOKEN-77"),
            "expected vaulted aws_security_token under owner key, got: {stored:?}"
        );
    }

    /// CR-CLI C2 #15: omitting a capped Crypt profile at index 0 must preserve
    /// the original file index (1) for the subsequent profile so a `Keep`
    /// policy granting `verifyCert` on index 0 is never inherited by index 1.
    #[test]
    fn capped_crypt_profile_omission_preserves_original_file_index_for_security_policy() {
        let parsed = json!({
            "servers": [
                {
                    "id": "crypt-0",
                    "name": "Crypt 0",
                    "host": "s3.lab.example.com",
                    "port": 443,
                    "username": "AK0",
                    "protocol": "s3",
                    "options": {
                        "rcloneCryptEnabled": true,
                        "rcloneCryptPassword": "pw0",
                        "rcloneCryptPassword2": "salt0",
                        "verifyCert": false
                    }
                },
                {
                    "id": "s3-1",
                    "name": "Plain S3",
                    "host": "s3.other.example.com",
                    "port": 443,
                    "username": "AK1",
                    "protocol": "s3",
                    "options": {
                        "verifyCert": false
                    }
                }
            ],
            "skipped": [],
            "warnings": [],
            "totalRemotes": 2
        });

        let mut writes: Vec<String> = Vec::new();
        let mut write = |k: &str, _v: &str| -> Result<(), String> {
            writes.push(k.to_string());
            Ok(())
        };
        let policy = crate::profile_security::RelaxationPolicy::Keep(vec![
            crate::profile_security::KeptRelaxation {
                file_index: 0,
                key: "verifyCert".to_string(),
            },
        ]);

        let out = finish_bridge_import_with_policy_and_cap(
            "rclone",
            &parsed,
            Vec::new(),
            Some(&mut write),
            None,
            &policy,
            1,
        )
        .unwrap();

        let servers = out["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["id"], "s3-1");
        assert_eq!(servers[0]["fileIndex"], 1);
        assert_ne!(
            servers[0]["options"]["verifyCert"],
            Value::Bool(false),
            "profile at original index 1 must NOT inherit index 0's verifyCert=false consent: {}",
            servers[0]
        );
        let security = out["security"].as_array().unwrap();
        assert_eq!(security.len(), 1);
        assert_eq!(security[0]["fileIndex"], 1);
        assert!(security[0]["kept"].as_array().unwrap().is_empty());
        assert_eq!(security[0]["reset"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn export_bridge_profiles_reports_written_side_path_and_skips_sts_when_vault_locked() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("credentials.ini");
        std::fs::write(
            &target,
            "[existing]\naws_access_key_id = AKIAUSER\naws_secret_access_key = usersecret\n",
        )
        .unwrap();

        let servers = json!([
            {
                "id": "srv-static",
                "name": "Static S3",
                "host": "s3.lab.example.com",
                "port": 443,
                "username": "AKIASTATIC",
                "protocol": "s3",
                "options": { "region": "us-east-1" }
            },
            {
                "id": "srv-sts",
                "name": "Temp STS",
                "host": "s3.lab.example.com",
                "port": 443,
                "username": "ASIASTS",
                "protocol": "s3",
                "hasStoredSessionToken": true,
                "options": { "region": "us-east-1" }
            }
        ]);

        // Vault is None (locked): Temp STS must be skipped instead of exported
        // without its session token, and Static S3 writes to the protected
        // `credentials.ini.aeroftp` side file which must be reported in `filePath`.
        let out = export_bridge_profiles(
            "aws",
            &servers.to_string(),
            true,
            &target.to_string_lossy(),
            None,
            |_, id| (id == "srv-static").then(|| "static-secret".to_string()),
        )
        .await
        .unwrap();

        assert_eq!(out["exported"], 1);
        let expected_side = dir.path().join("credentials.ini.aeroftp");
        assert_eq!(
            out["filePath"].as_str(),
            Some(expected_side.to_string_lossy().as_ref()),
            "GUI export must report the actual written side file path: {out}"
        );
        let skipped = out["skipped"].as_array().unwrap();
        assert!(
            skipped.iter().any(|s| s["name"] == "Temp STS"
                && s["reason"]
                    .as_str()
                    .unwrap_or("")
                    .contains("vault is locked")),
            "STS profile without readable vault token must be skipped: {skipped:?}"
        );
    }
}

#[cfg(test)]
mod telnyx_bridge_tests {
    use super::*;

    fn telnyx_import_value() -> Value {
        json!({ "servers": [{
            "id": "t1", "name": "telnyx", "host": "", "port": 443,
            "username": "KEY123", "credential": "telnyx",
            "protocol": "s3", "providerId": "telnyx",
            "options": { "bucket": "photos", "region": "us-central-1" }
        }, {
            "id": "w1", "name": "wasabi", "host": "", "port": 443,
            "username": "AKID", "credential": "secret",
            "protocol": "s3", "providerId": "wasabi",
            "options": { "bucket": "photos" }
        }]})
    }

    /// The GUI import stores the Telnyx API key as the profile secret and
    /// hands the window (preview and saved list) the label, never the key.
    #[test]
    fn a_bridge_import_stores_the_telnyx_key_as_the_secret() {
        let mut vault = HashMap::new();
        let mut write = |k: &str, v: &str| -> Result<(), String> {
            vault.insert(k.to_string(), v.to_string());
            Ok(())
        };
        let response = finish_bridge_import(
            "s3cmd",
            &telnyx_import_value(),
            Vec::new(),
            Some(&mut write),
        )
        .unwrap();
        assert_eq!(vault["server_t1"], "KEY123");
        assert_eq!(vault["server_w1"], "secret");
        let telnyx = &response["servers"][0];
        assert_eq!(
            telnyx["username"],
            crate::bridge_shared::telnyx_profile_label("KEY123")
        );
        assert_eq!(telnyx["hasStoredCredential"], true);
        assert!(!response.to_string().contains("KEY123"), "{response}");
        assert_eq!(response["servers"][1]["username"], "AKID");
    }

    /// Without its key a Telnyx profile holds nothing to sign in with: with the
    /// vault locked, full or failing it is reported and not offered, and the
    /// other profiles still are.
    #[test]
    fn a_telnyx_profile_whose_key_was_not_stored_is_not_offered() {
        let policy = crate::profile_security::RelaxationPolicy::ResetAll;
        let mut failing = |_: &str, _: &str| -> Result<(), String> { Err("disk full".into()) };
        let mut storing = |_: &str, _: &str| -> Result<(), String> { Ok(()) };
        for (state, vault, cap) in [
            ("locked", None, MAX_IMPORTED_CREDENTIALS),
            (
                "failing",
                Some(&mut failing as &mut dyn FnMut(&str, &str) -> Result<(), String>),
                MAX_IMPORTED_CREDENTIALS,
            ),
            (
                "full",
                Some(&mut storing as &mut dyn FnMut(&str, &str) -> Result<(), String>),
                0,
            ),
        ] {
            let out = finish_bridge_import_with_policy_and_cap(
                "s3cmd",
                &telnyx_import_value(),
                Vec::new(),
                vault,
                None,
                &policy,
                cap,
            )
            .unwrap();
            let offered: Vec<&str> = out["servers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].as_str().unwrap())
                .collect();
            assert_eq!(offered, ["wasabi"], "{state}: {out}");
            let skipped = out["skipped"].as_array().unwrap();
            assert!(
                skipped.iter().any(|s| s["name"] == "telnyx"
                    && s["reason"]
                        .as_str()
                        .unwrap()
                        .contains("API key was not stored")),
                "{state}: {out}"
            );
            assert!(!out.to_string().contains("KEY123"), "{state}: {out}");
        }
    }

    /// An rclone `telnyx` remote keeps the key as `access_key_id`; through
    /// the sink the saved profile has it as its secret only.
    #[test]
    fn an_rclone_telnyx_remote_reaches_the_vault_as_the_secret() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("rclone.conf");
        std::fs::write(
            &conf,
            "[telnyx]\ntype = s3\nprovider = Other\naccess_key_id = KEY123\nsecret_access_key = telnyx\nendpoint = https://us-central-1.telnyxcloudstorage.com\n",
        )
        .unwrap();
        let result = crate::rclone_import::import_rclone(&conf).unwrap();
        assert_eq!(result.servers[0].provider_id.as_deref(), Some("telnyx"));
        let value = serde_json::to_value(&result).unwrap();
        let mut vault = HashMap::new();
        let mut write = |k: &str, v: &str| -> Result<(), String> {
            vault.insert(k.to_string(), v.to_string());
            Ok(())
        };
        let response =
            finish_bridge_import("rclone", &value, Vec::new(), Some(&mut write)).unwrap();
        let id = result.servers[0].id.clone();
        assert_eq!(vault[&format!("server_{id}")], "KEY123");
        assert!(!response.to_string().contains("KEY123"), "{response}");
    }

    fn telnyx_saved_profiles() -> String {
        json!([{
            "id": "t1", "name": "telnyx", "host": "", "port": 443,
            "username": crate::bridge_shared::telnyx_profile_label("KEY123"),
            "protocol": "s3", "providerId": "telnyx",
            "options": { "bucket": "photos", "region": "us-central-1" }
        }])
        .to_string()
    }

    /// With credentials, the rclone export writes the vault secret as the
    /// access key id and the placeholder as the secret; without them the
    /// access key is empty, never the label nor the key.
    #[tokio::test]
    async fn a_bridge_export_writes_the_telnyx_key_only_as_the_access_key() {
        let dir = tempfile::tempdir().unwrap();
        let label = crate::bridge_shared::telnyx_profile_label("KEY123");

        let with = dir.path().join("with.conf");
        let out = export_bridge_profiles(
            "rclone",
            &telnyx_saved_profiles(),
            true,
            &with.to_string_lossy(),
            None,
            |_, id| (id == "t1").then(|| "KEY123".to_string()),
        )
        .await
        .unwrap();
        assert_eq!(out["exported"], 1, "{out}");
        let conf = std::fs::read_to_string(&with).unwrap();
        assert!(conf.contains("access_key_id = KEY123\n"), "{conf}");
        assert!(conf.contains("secret_access_key = telnyx\n"), "{conf}");
        assert!(!conf.contains(&label), "{conf}");

        let without = dir.path().join("without.conf");
        export_bridge_profiles(
            "rclone",
            &telnyx_saved_profiles(),
            false,
            &without.to_string_lossy(),
            None,
            |_, _| Some("KEY123".to_string()),
        )
        .await
        .unwrap();
        let conf = std::fs::read_to_string(&without).unwrap();
        assert!(conf.contains("access_key_id = \n"), "{conf}");
        assert!(!conf.contains("KEY123"), "{conf}");
        assert!(!conf.contains(&label), "{conf}");
        assert!(!conf.contains("secret_access_key"), "{conf}");
    }

    /// The preset's address is built from the stored region: one that moves the
    /// host out of Telnyx gets no key, and the profile is reported.
    #[tokio::test]
    async fn a_region_that_moves_the_host_never_gets_the_telnyx_key() {
        for region in [
            "evil.example/",
            "evil.example#",
            "evil.example?",
            "x@evil.example/",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            let mut saved: Value = serde_json::from_str(&telnyx_saved_profiles()).unwrap();
            saved[0]["options"]["region"] = json!(region);
            let out = export_bridge_profiles(
                "rclone",
                &saved.to_string(),
                true,
                &path.to_string_lossy(),
                None,
                |_, _| Some("KEY123".to_string()),
            )
            .await
            .unwrap();
            assert_eq!(out["exported"], 0, "{region}: {out}");
            assert_eq!(
                out["skipped"],
                json!([{ "name": "telnyx", "reason": crate::bridge_shared::TELNYX_KEY_MISSING }]),
                "{region}: {out}"
            );
            let conf = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(!conf.contains("KEY123"), "{region}: {conf}");
        }
    }

    /// With credentials asked for and no key to write, the profile is reported
    /// and not counted: its remote could never sign in.
    #[tokio::test]
    async fn a_telnyx_profile_without_its_key_is_not_counted_as_exported() {
        for secret in [None, Some(crate::providers::TELNYX_PLACEHOLDER_SECRET)] {
            let dir = tempfile::tempdir().unwrap();
            let out = export_bridge_profiles(
                "rclone",
                &telnyx_saved_profiles(),
                true,
                &dir.path().join("rclone.conf").to_string_lossy(),
                None,
                |_, _| secret.map(str::to_string),
            )
            .await
            .unwrap();
            assert_eq!(out["exported"], 0, "{out}");
            assert_eq!(
                out["skipped"],
                json!([{ "name": "telnyx", "reason": crate::bridge_shared::TELNYX_KEY_MISSING }]),
                "{out}"
            );
        }
    }
}
