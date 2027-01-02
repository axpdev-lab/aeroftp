// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! What a `.aeroftp` profile import does with a profile that already exists.
//!
//! A profile in the file "already exists" when the active user holds a profile
//! of the same stable id, which is what a re-import of one's own backup looks
//! like. The user picks one [`ExistingProfileMode`] for the whole import:
//! - `Skip` keeps the existing profile and its secrets untouched;
//! - `Overwrite` replaces the profile's configuration in place, under the same
//!   id, so favourites and groups (both keyed by id) still hold it, and writes
//!   every secret the file carries over the existing one; a secret the file
//!   does not carry stays as it is;
//! - `Duplicate` imports the profile under a new id beside the existing one,
//!   with its secrets moved to that id; the profile write then gives it the
//!   first free " (1)", " (2)" name suffix.
//!
//! A profile that only shares host:port:username with an existing one is never
//! a conflict: it is added in every mode and flagged as `similar`, since two
//! profiles of one account legitimately differ by protocol, crypt overlay,
//! folder or auth mode. A profile whose id an earlier profile of the same file
//! already used is skipped, or stored under a new id with `Duplicate`, so no
//! import stores two profiles of one id. The GUI (`import_server_profiles`) and the CLI
//! (`profile-import`) both plan through [`plan_import`].

use secrecy::zeroize::Zeroizing;

use std::collections::HashSet;

/// What to do with a profile of the file whose id the active user already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExistingProfileMode {
    /// Keep the existing profile and its secrets (the behaviour before modes).
    #[default]
    Skip,
    /// Replace the existing profile and the secrets the file carries.
    Overwrite,
    /// Import a copy under a new id and a suffixed name.
    Duplicate,
}

/// What the import did, or would do on a dry run, with one profile of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportOutcome {
    /// New id: added.
    Added,
    /// Existing id, `Overwrite`: replaced in place.
    Overwritten,
    /// Existing id, `Duplicate`: added under a new id.
    Duplicated,
    /// Existing id, `Skip`: left alone.
    Skipped,
}

/// The decision for one profile of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedProfile {
    /// Position of the profile in the file.
    pub index: usize,
    /// What the import does with it.
    pub outcome: ImportOutcome,
    /// The id the profile is stored under: the file's id, or a new one for a
    /// duplicate or a profile the file gives no id.
    pub id: String,
    /// Shares host:port:username with a profile of another id.
    pub similar: bool,
}

/// One profile of the file, as far as planning needs it.
pub struct ImportCandidate<'a> {
    /// The stable profile id, the key a conflict is decided on.
    pub id: &'a str,
    /// Host, with port and username the account a `similar` profile shares.
    pub host: &'a str,
    /// Port of that account.
    pub port: u64,
    /// Username of that account.
    pub username: &'a str,
}

/// The (host, port, username) two profiles of one account share. A tuple, not
/// a joined string: a host or username may contain the separator (an IPv6
/// host does), and two accounts must not collide.
fn account_key(host: &str, port: u64, username: &str) -> (String, u64, String) {
    (host.to_string(), port, username.to_string())
}

/// Decide what happens to each profile of the file (`imported`, in file order)
/// against the active user's `current` profiles. `new_id` mints ids for
/// duplicates and for profiles the file gives no id (each is added under its
/// own, so two of them never share a vault key); one already taken by a
/// current profile or an earlier decision is drawn again.
pub fn plan_import(
    imported: &[ImportCandidate<'_>],
    current: &[serde_json::Value],
    mode: ExistingProfileMode,
    mut new_id: impl FnMut() -> String,
) -> Vec<PlannedProfile> {
    let existing_ids: HashSet<&str> = current
        .iter()
        .filter_map(|p| p.get("id").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .collect();
    let existing_accounts: HashSet<(String, u64, String)> = current
        .iter()
        .map(|p| {
            account_key(
                p.get("host").and_then(|v| v.as_str()).unwrap_or(""),
                p.get("port").and_then(|v| v.as_u64()).unwrap_or(0),
                p.get("username").and_then(|v| v.as_str()).unwrap_or(""),
            )
        })
        .collect();
    let mut taken: HashSet<String> = existing_ids.iter().map(|s| s.to_string()).collect();
    taken.extend(imported.iter().map(|p| p.id.to_string()));
    let mut seen_in_file: HashSet<&str> = HashSet::new();
    let mut mint = || {
        let mut id = new_id();
        while !taken.insert(id.clone()) {
            id = new_id();
        }
        id
    };

    imported
        .iter()
        .enumerate()
        .map(|(index, p)| {
            // A second profile of the file under an id the file already used
            // conflicts with that earlier one, not with a stored profile:
            // Overwrite replaces only what the device holds, so it skips the
            // repeat like Skip does, and Duplicate stores it under a new id.
            let repeated = !p.id.is_empty() && !seen_in_file.insert(p.id);
            let exists = !p.id.is_empty() && existing_ids.contains(p.id);
            let (outcome, id) = match (repeated, exists, mode) {
                _ if p.id.is_empty() => (ImportOutcome::Added, mint()),
                (_, _, ExistingProfileMode::Duplicate) if repeated || exists => {
                    (ImportOutcome::Duplicated, mint())
                }
                (true, _, _) | (false, true, ExistingProfileMode::Skip) => {
                    (ImportOutcome::Skipped, p.id.to_string())
                }
                (false, true, _) => (ImportOutcome::Overwritten, p.id.to_string()),
                (false, false, _) => (ImportOutcome::Added, p.id.to_string()),
            };
            // An overwrite replaces the one profile it shares an id with; it is
            // not a second profile of that account.
            let similar = matches!(outcome, ImportOutcome::Added | ImportOutcome::Duplicated)
                && existing_accounts.contains(&account_key(p.host, p.port, p.username));
            PlannedProfile {
                index,
                outcome,
                id,
                similar,
            }
        })
        .collect()
}

/// A stored profile named in a report: its id and the name the file gave it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ImportedProfileRef {
    /// The id the profile is stored under.
    pub id: String,
    /// Its name in the file (see [`display_name`]).
    pub name: String,
}

/// Whether an import may write a provider-wide singleton (an OAuth app's
/// credentials, the legacy Jottacloud chain) that the vault holds as `stored`:
/// when it holds none, or when it holds `own`, the value this import's own
/// profile or app already had there, which the import then refreshes. Another
/// profile's value is never swapped for the file's.
pub fn may_write_shared(stored: Option<&str>, own: Option<&str>) -> bool {
    match stored {
        None => true,
        Some(value) => own == Some(value),
    }
}

/// Whether an import may write a provider's custom OAuth app (client id, secret
/// and region, one unit) when the vault holds `stored_id` and `stored_secret`
/// and the file carries `file_id`: when the slots are empty, or the stored app
/// is this same one, whose secret or region the file then refreshes.
pub fn may_write_oauth_app(
    stored_id: Option<&str>,
    stored_secret: Option<&str>,
    file_id: Option<&str>,
) -> bool {
    match (file_id, stored_id) {
        // The same app: the file refreshes its secret or region.
        (Some(file), Some(stored)) => file == stored,
        // No app stored: a secret left without an id would pair up with the
        // file's id, so the slots must really be empty.
        (Some(_), None) | (None, None) => stored_secret.is_none(),
        (None, Some(_)) => false,
    }
}

/// One per-profile secret an import writes, with the type its partition copy
/// carries (`None` lets the key's prefix decide).
pub struct SecretWrite {
    pub key: String,
    pub kind: Option<&'static str>,
    pub value: Zeroizing<String>,
    pub delete: bool,
}

impl SecretWrite {
    pub fn new(key: String, kind: Option<&'static str>, value: &str) -> Self {
        Self {
            key,
            kind,
            value: Zeroizing::new(value.to_string()),
            delete: false,
        }
    }

    pub fn delete(key: String, kind: Option<&'static str>) -> Self {
        Self {
            key,
            kind,
            value: Zeroizing::new(String::new()),
            delete: true,
        }
    }
}

/// Where an import's per-profile secrets go. A trait so that a failure at any key
/// can be tested without a vault that fails.
pub trait SecretSlots {
    /// What a key holds before its write.
    type Snapshot;
    fn snapshot(&self, write: &SecretWrite) -> Result<Self::Snapshot, String>;
    fn write(&self, write: &SecretWrite) -> Result<(), String>;
    /// Undo `write` as [`rollback_action`] decides.
    fn restore(&self, write: &SecretWrite, before: Self::Snapshot) -> Result<(), String>;
}

/// How to undo a write of one key, in one place that holds it.
#[derive(Debug, PartialEq, Eq)]
pub enum RollbackAction<'a> {
    /// The key no longer holds what the import wrote: someone changed it since,
    /// and that change stays.
    Leave,
    Restore(&'a str),
    Delete,
}

/// Decide [`RollbackAction`] for either a value write or a delete operation.
pub fn rollback_action_for_write<'a>(
    current: Option<&str>,
    write: &SecretWrite,
    before: Option<&'a str>,
) -> RollbackAction<'a> {
    if write.delete {
        if current.is_some() {
            return RollbackAction::Leave;
        }
        return match before {
            Some(value) => RollbackAction::Restore(value),
            None => RollbackAction::Leave,
        };
    }
    rollback_action(current, &write.value, before)
}

/// Decide [`RollbackAction`] from what the key holds now, what the import wrote
/// and what it held before.
pub fn rollback_action<'a>(
    current: Option<&str>,
    written: &str,
    before: Option<&'a str>,
) -> RollbackAction<'a> {
    if current != Some(written) {
        return RollbackAction::Leave;
    }
    match before {
        Some(value) => RollbackAction::Restore(value),
        None => RollbackAction::Delete,
    }
}

/// Write `writes` in order, having first checked that every key can be read, so
/// one that cannot stops the import before anything changes. What a key holds is
/// kept right before its own write, not at the start, so a token refreshed while
/// earlier keys were written is the value a rollback puts back. A failed write
/// puts back every key written so far, itself included, since it may have reached
/// one of its two places. Returns what [`roll_back_secret_writes`] needs. Errors
/// name keys only: the underlying error stays in the log, as it could quote a
/// value.
pub fn apply_secret_writes<S: SecretSlots>(
    slots: &S,
    writes: Vec<SecretWrite>,
) -> Result<Vec<(SecretWrite, S::Snapshot)>, String> {
    let unreadable = |key: &str, e: String| {
        log::warn!("Import: {key} could not be read: {e}");
        format!("the secret stored under {key} could not be read, so nothing was imported")
    };
    for write in &writes {
        slots
            .snapshot(write)
            .map_err(|e| unreadable(&write.key, e))?;
    }
    let mut applied = Vec::with_capacity(writes.len());
    for write in writes {
        let before = match slots.snapshot(&write) {
            Ok(before) => before,
            Err(e) => {
                let cause = unreadable(&write.key, e);
                let left = roll_back_secret_writes(slots, applied);
                return Err(if left.is_empty() {
                    cause
                } else {
                    failed_rollback_message(&cause, &left)
                });
            }
        };
        let is_delete = write.delete;
        let result = slots.write(&write);
        applied.push((write, before));
        if let Err(e) = result {
            let failed = applied
                .last()
                .map(|(w, _)| w.key.clone())
                .unwrap_or_default();
            let verb = if is_delete { "cleared" } else { "stored" };
            log::warn!("Import: {failed} could not be {verb}: {e}");
            let left = roll_back_secret_writes(slots, applied);
            let cause = format!("the secret {failed} could not be {verb}, so nothing was imported");
            return Err(if left.is_empty() {
                format!("{cause}; fix the cause and import the file again")
            } else {
                failed_rollback_message(&cause, &left)
            });
        }
    }
    Ok(applied)
}

/// Undo what [`apply_secret_writes`] wrote, last first, and return the keys that
/// could not be put back.
pub fn roll_back_secret_writes<S: SecretSlots>(
    slots: &S,
    applied: Vec<(SecretWrite, S::Snapshot)>,
) -> Vec<String> {
    let mut left = Vec::new();
    for (write, before) in applied.into_iter().rev() {
        if let Err(e) = slots.restore(&write, before) {
            log::warn!("Import: {} could not be put back: {e}", write.key);
            left.push(write.key.clone());
        }
    }
    left
}

/// What became of [`write_secrets_and_commit`].
#[derive(Debug)]
pub enum SecretCommit<T> {
    /// The list is stored, with the secrets written.
    Done(T),
    /// The list changed since it was read: the secrets are back, plan again.
    Replan,
}

/// Write `writes`, then run `commit`, the list write. If that fails the secrets go
/// back, and a list another writer changed asks for one more plan while
/// `may_replan` holds. Any other failure, or a change on the last plan, is the
/// error, joined by the keys that could not be put back.
pub fn write_secrets_and_commit<S: SecretSlots, T>(
    slots: &S,
    writes: Vec<SecretWrite>,
    may_replan: bool,
    commit: impl FnOnce() -> Result<T, String>,
) -> Result<SecretCommit<T>, String> {
    let applied = apply_secret_writes(slots, writes)?;
    match commit() {
        Ok(done) => Ok(SecretCommit::Done(done)),
        Err(e) => {
            let left = roll_back_secret_writes(slots, applied);
            if !left.is_empty() {
                Err(failed_rollback_message(&e, &left))
            } else if may_replan && e == crate::user_partitions::PROFILES_CHANGED {
                Ok(SecretCommit::Replan)
            } else {
                Err(e)
            }
        }
    }
}

/// The error for a failed import that also left secrets it could not put back,
/// named by key and never by value.
pub fn failed_rollback_message(cause: &str, left: &[String]) -> String {
    format!(
        "{cause}; these keys could not be put back and keep the file's value: {}. Check the profiles they belong to, or import the file again",
        left.join(", ")
    )
}

/// Lay an import's stored profiles (`servers`, each with its `importOutcome`)
/// over `list`, the list the plan was made on: an overwritten profile over the
/// stored one of its id, where it stands, so a field only this device has
/// survives and the list keeps its order ([`overwrite_profile`]); every other one
/// appended, without its outcome.
pub fn lay_import_over(list: &mut Vec<serde_json::Value>, servers: &[serde_json::Value]) {
    for profile in servers {
        let mut profile = profile.clone();
        let outcome = profile
            .get("importOutcome")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if let Some(fields) = profile.as_object_mut() {
            fields.remove("importOutcome");
        }
        let slot = list
            .iter()
            .position(|p| p.get("id").is_some() && p.get("id") == profile.get("id"));
        match (outcome.as_deref(), slot) {
            (Some("overwritten"), Some(i)) => list[i] = overwrite_profile(&list[i], &profile),
            (Some("replaced_target"), Some(i)) => {
                list[i] = replace_profile_for_new_target(&list[i], &profile)
            }
            _ => list.push(profile),
        }
    }
}

/// How a report names a profile: its name, or `(host)` when it has none.
pub fn display_name(name: &str, host: &str) -> String {
    if name.is_empty() {
        format!("({host})")
    } else {
        name.to_string()
    }
}

/// The result of an import, or of its dry run.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileImportReport {
    /// The profiles the import stored or, on a preview, would store, redacted,
    /// each with its `importOutcome`.
    pub servers: Vec<serde_json::Value>,
    /// Names (see [`display_name`]) of the profiles skipped because the active
    /// user already has them, or the file already gave their id.
    pub skipped: Vec<String>,
    /// Stored profiles that share host:port:username with a profile of another id.
    pub similar: usize,
    /// The stored Jottacloud profiles whose refresh chain came with the file.
    /// Jottacloud rotates that chain on every connection, so the device or
    /// profile that connects first with it signs the other copies out. The id
    /// finds the name the profile write gave it.
    pub jotta_chains: Vec<ImportedProfileRef>,
    /// The whole list as stored for the account (on a preview, the list given).
    pub stored: Vec<serde_json::Value>,
    /// The profiles the write stored under another name than they were sent with.
    pub renamed: Vec<crate::util::profile_name::RenamedProfile>,
    /// Names of the stored profiles whose custom OAuth app differs from the one
    /// this device already has for the provider. The stored app is kept, because
    /// other profiles refresh their tokens with it, so these may need a new
    /// sign-in.
    pub oauth_apps_kept: Vec<String>,
    /// Names of the stored profiles a shared secret or native session of the file
    /// could not reach after the list was stored: they ask for a new sign-in.
    pub shared_secrets_failed: Vec<String>,
    /// Names of the profiles an Overwrite refused because the file points them at
    /// another server ([`same_target`]): they keep their configuration and
    /// secrets, and are also listed in `skipped`. Duplicate adds the file's copy.
    pub target_changed: Vec<String>,
    /// How many profiles the file holds, whatever their outcome.
    pub total_in_file: usize,
    /// The file's public envelope metadata.
    pub metadata: serde_json::Value,
    /// The stored (or, on a preview, to be stored) profiles that carried a
    /// security-relaxing option ([`crate::profile_security`]): which ones came
    /// in their safe state and which were kept because the caller asked.
    pub security: Vec<ImportedSecurity>,
    /// SHA-256 of the file a preview read, so the import the user then
    /// confirms can refuse a file changed since its review (CodeRabbit on
    /// #1524). `None` outside a preview.
    pub file_digest: Option<String>,
}

/// The security-relaxing options of one imported profile.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedSecurity {
    /// The profile's place in the file, the key a kept option is given by.
    pub file_index: usize,
    /// Its name (see [`display_name`]).
    pub name: String,
    /// Options removed, so the check they turned off is on again.
    pub reset: Vec<crate::profile_security::Relaxation>,
    /// Options kept on purpose.
    pub kept: Vec<crate::profile_security::Relaxation>,
}

/// A new profile id in the frontend's `srv_<millis>_<9 chars>` shape.
pub fn new_profile_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("srv_{millis}_{}", &random[..9])
}

/// The secret-presence flags of a profile. On an overwrite a secret the file
/// does not carry stays in the vault, so its flag stays set too.
pub(crate) const STORED_SECRET_FLAGS: [&str; 7] = [
    "hasStoredCredential",
    "hasStoredFilenApiKey",
    "hasStoredSessionToken",
    "hasStoredAeroCryptPassword",
    "hasStoredAeroCryptSalt",
    "hasStoredAeroCryptKeyfilePath",
    "hasStoredAeroCryptConfig",
];

/// Profile fields the export format omits when empty (`skip_serializing_if` on
/// `ServerProfileExport`), and an older file lacks altogether: a null here says
/// nothing about the backup. An overwrite keeps the stored value, which for
/// `aeroCryptOverlay` is also the safe side: turning an overlay off by accident
/// would upload plaintext into an encrypted folder.
const OMITTED_WHEN_EMPTY: [&str; 7] = [
    "publicUrlBase",
    "customIconUrl",
    "faviconUrl",
    "skipDeltaEligibilityPrompt",
    "aeroCryptOverlay",
    "persistModeCredentials",
    // The Jianguoyun `dav` probe answer: a file that never asked the server
    // carries it as null, which must not erase a stored "present"/"absent".
    "jianguoyunDavFolder",
];

/// Whether a stored SAS token can still open what `imported` points at. A service
/// SAS (it carries `sr`) is signed for one container. An account SAS (no `sr`)
/// reaches all of them, and a file that names no container changes nothing.
fn stored_sas_applies(
    token: &serde_json::Value,
    existing: &serde_json::Value,
    imported: &serde_json::Value,
) -> bool {
    let is_service_sas = token.as_str().is_some_and(|token| {
        token
            .trim_start_matches('?')
            .split('&')
            .any(|pair| pair.split('=').next() == Some("sr"))
    });
    let container = |profile: &serde_json::Value| -> Option<String> {
        let options = profile.get("options")?;
        ["container", "bucket"]
            .iter()
            .find_map(|key| options.get(*key)?.as_str())
            .filter(|name| !name.is_empty())
            .map(str::to_string)
    };
    !is_service_sas
        || match container(imported) {
            Some(name) => container(existing).as_deref() == Some(name.as_str()),
            None => true,
        }
}

/// The options that decide where a stored secret travels and how: which server
/// a connection reaches, and whether it is protected on the way (a backup that
/// turns TLS or certificate checks off must not take a saved password with it).
/// A bucket or a container is not here: it is a place on the same server, for
/// the same account, over the same connection ([`stored_sas_applies`] is the one
/// secret bound to it).
const OPTIONS_THAT_GUARD_THE_SECRET: [&str; 16] = [
    "endpoint",
    "region",
    "accountId",
    "accountName",
    "jurisdiction",
    "pcloudRegion",
    "infinicloudNode",
    "tlsMode",
    "ftpsMode",
    "webdavScheme",
    "verifyCert",
    "allowCleartextEndpoint",
    "allowCleartextStorage",
    "allowCleartextAuth",
    "trustPasvAddress",
    "trustUnknownHosts",
];

/// Guarded options whose default, when left out, is off: a stored `false`
/// reads as the absence it means.
const OPTIONS_OFF_WHEN_ABSENT: [&str; 5] = [
    "allowCleartextEndpoint",
    "allowCleartextStorage",
    "allowCleartextAuth",
    "trustPasvAddress",
    "trustUnknownHosts",
];

/// Whether a stored secret may go where `b` connects, having been saved for
/// where `a` connects: the same protocol, provider, host, port and account, and
/// the same value for [`OPTIONS_THAT_GUARD_THE_SECRET`]. This answers a narrower
/// question than the frontend's `isSameConnection`, which also tells two buckets
/// apart: a backup that only changes a bucket, or any other setting, stays an
/// overwrite. Absent, null and empty values are the same absence, an absent
/// `protocol` is FTP and an absent `verifyCert` is true, as when connecting.
/// A Telnyx API key kept as the user name and the label an import or an export
/// writes for that key are one account.
pub fn same_target(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    let present = |value: Option<&serde_json::Value>| -> serde_json::Value {
        match value {
            None | Some(serde_json::Value::Null) => serde_json::Value::Null,
            Some(serde_json::Value::String(s)) if s.is_empty() => serde_json::Value::Null,
            Some(value) => value.clone(),
        }
    };
    // `host:2222` with port 2222 reads as `host`, as in `isSameConnection`. A
    // scheme and a host name are case-insensitive, and only those are folded: a
    // user name, path or query around them can be case-sensitive.
    let host = |p: &serde_json::Value| -> String {
        let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
        let port = p.get("port").and_then(|v| v.as_u64()).unwrap_or(0);
        let scheme_end = host.find("://").map_or(0, |at| at + 3);
        let end = host[scheme_end..]
            .find(['/', '?', '#'])
            .map_or(host.len(), |at| scheme_end + at);
        let name_start = host[scheme_end..end]
            .rfind('@')
            .map_or(scheme_end, |at| scheme_end + at + 1);
        let name = &host[name_start..end];
        // An unbracketed IPv6 address ends in what only looks like a port.
        let name = match name.strip_suffix(&format!(":{port}")) {
            Some(bare) if !bare.contains(':') || bare.starts_with('[') => bare,
            _ => name,
        };
        format!(
            "{}{}{}{}",
            host[..scheme_end].to_ascii_lowercase(),
            &host[scheme_end..name_start],
            name.to_ascii_lowercase(),
            &host[end..]
        )
    };
    let account = |p: &serde_json::Value| match present(p.get("username")) {
        serde_json::Value::String(_) => {
            serde_json::Value::String(crate::bridge_shared::shown_profile_username(p))
        }
        other => other,
    };
    // The value a connection would use when a field is left out.
    let protocol = |p: &serde_json::Value| match present(p.get("protocol")) {
        serde_json::Value::Null => serde_json::json!("ftp"),
        value => value,
    };
    // A guarded option is compared on the value the connection loader ends
    // up with (`apply_profile_options`): under every spelling it reads, and
    // with the one that wins when a profile carries two
    // (`trustUnknownHosts: false` beside `trust_unknown_hosts: true` loads
    // as true), or a backup could weaken a connection under the other
    // spelling and keep the saved secret (CodeRabbit on #1524).
    let effective = |p: &serde_json::Value| {
        // An absent protocol is FTP here, as `protocol` below reads it, so it
        // gets the same FTP defaults as one that says "ftp".
        let mut p = p.clone();
        if p.is_object()
            && (matches!(p.get("protocol"), None | Some(serde_json::Value::Null))
                || p.get("protocol").and_then(|v| v.as_str()) == Some(""))
        {
            p["protocol"] = serde_json::json!("ftp");
        }
        let mut extra = std::collections::HashMap::new();
        crate::profile_loader::apply_profile_options(&mut extra, &p);
        extra
    };
    let (loaded_a, loaded_b) = (effective(a), effective(b));
    // The values are compared exactly as the loader hands them to the
    // providers, which read them as they are: `FtpConfig` takes
    // `"explicit "` for no TLS at all, so a trimmed comparison would let such a
    // backup keep a password saved for an explicit-TLS connection (Greptile on
    // #1524). Only the spellings every reader takes for the default equal an
    // absent option: `verifyCert` "true", and "false" for an option that is off
    // when absent. Any other difference drops the saved secret.
    let option = |loaded: &std::collections::HashMap<String, String>, key: &str| {
        let canonical = crate::profile_loader::canonicalize_profile_option_key(key);
        match loaded.get(&canonical).map(String::as_str) {
            None | Some("") => serde_json::Value::Null,
            Some("true") if key == "verifyCert" => serde_json::Value::Null,
            Some("false") if OPTIONS_OFF_WHEN_ABSENT.contains(&key) => serde_json::Value::Null,
            Some(v) => serde_json::Value::String(v.to_string()),
        }
    };
    host(a) == host(b)
        && protocol(a) == protocol(b)
        && account(a) == account(b)
        && ["port", "providerId"]
            .iter()
            .all(|key| present(a.get(key)) == present(b.get(key)))
        && OPTIONS_THAT_GUARD_THE_SECRET
            .iter()
            .all(|key| option(&loaded_a, key) == option(&loaded_b, key))
}

/// Moves the API key a stored Telnyx profile keeps as its user name into that
/// profile's secret, for each of `profiles` an import lays over one of
/// `current` without a secret of its own: the key joins `writes`, and the label
/// takes its place in the profile. The key then signs in from the vault, and
/// neither the stored list nor the report made from it carries it.
pub(crate) fn vault_overwritten_telnyx_keys(
    current: &[serde_json::Value],
    profiles: &mut [serde_json::Value],
    writes: &mut Vec<SecretWrite>,
) {
    let text = |p: &serde_json::Value, key: &str| {
        p.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    for profile in profiles {
        let id = text(&*profile, "id");
        let slot = format!("server_{id}");
        if text(&*profile, "importOutcome") != "overwritten" || writes.iter().any(|w| w.key == slot)
        {
            continue;
        }
        let Some(existing) = current.iter().find(|p| text(p, "id") == id) else {
            continue;
        };
        let (name, label) = (
            text(existing, "username"),
            crate::bridge_shared::shown_profile_username(existing),
        );
        if name != label {
            writes.push(SecretWrite::new(slot, None, name.trim()));
            profile["username"] = serde_json::json!(label);
            profile["hasStoredCredential"] = serde_json::json!(true);
        }
    }
}

/// The profile an overwrite stores: `existing` with the fields of `imported`
/// laid over it. A field the format always writes follows the file, null
/// included, and so does `options` as a whole, except that an options-borne
/// secret the file does not carry (it was exported without credentials) stays.
/// A field of [`OMITTED_WHEN_EMPTY`] left null keeps the stored value, as does
/// a field outside the format, one only this device knows. Each
/// [`STORED_SECRET_FLAGS`] flag is set when either side has it. An import that
/// would point the profile at another server never gets here ([`same_target`]).
pub fn overwrite_profile(
    existing: &serde_json::Value,
    imported: &serde_json::Value,
) -> serde_json::Value {
    let mut merged = existing.clone();
    if let (Some(target), Some(source)) = (merged.as_object_mut(), imported.as_object()) {
        for (key, value) in source {
            if value.is_null() && OMITTED_WHEN_EMPTY.contains(&key.as_str()) {
                continue;
            }
            target.insert(key.clone(), value.clone());
        }
        // A stored Telnyx profile can hold its API key as the user name, and
        // the file only that key's label (an export without credentials): the
        // same account, but the label signs nothing, so the key stays.
        let stored_name = existing.get("username").and_then(|v| v.as_str());
        if source.get("hasStoredCredential").and_then(|v| v.as_bool()) != Some(true)
            && stored_name.is_some_and(|name| {
                let shown = crate::bridge_shared::shown_profile_username(existing);
                shown != name
                    && source.get("username").and_then(|v| v.as_str()) == Some(shown.as_str())
            })
        {
            target.insert("username".to_string(), existing["username"].clone());
        }
        // When the import replaces credentials OR restores a vaulted session
        // token, the token state is owned by the import (the vault write plus
        // the hasStoredSessionToken flag below): an inline sessionToken left
        // in the stored options would win at connect time over the vaulted
        // token, leaving a stale token beside the new state. A credential-free
        // import that restores no token keeps it.
        let import_replaces_credentials =
            source.get("hasStoredCredential").and_then(|v| v.as_bool()) == Some(true);
        let import_restores_token = source
            .get("hasStoredSessionToken")
            .and_then(|v| v.as_bool())
            == Some(true);
        let kept: serde_json::Map<String, serde_json::Value> = existing
            .get("options")
            .and_then(|v| v.as_object())
            .into_iter()
            .flatten()
            .filter(|(key, _)| crate::profile_export::OPTIONS_SECRET_KEYS.contains(&key.as_str()))
            .filter(|(key, _)| {
                source
                    .get("options")
                    .and_then(|v| v.get(key.as_str()))
                    .is_none()
            })
            .filter(|(key, _)| {
                !((import_replaces_credentials || import_restores_token)
                    && (key.as_str() == "sessionToken" || key.as_str() == "session_token"))
            })
            .filter(|(key, value)| {
                key.as_str() != "sasToken" || stored_sas_applies(value, existing, imported)
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !kept.is_empty() {
            let mut options = target
                .get("options")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            options.extend(kept);
            target.insert("options".to_string(), serde_json::Value::Object(options));
        }
        // An import that replaces credentials or restores a vaulted token owns
        // the token state even when it has NO options object at all: the merged
        // options would otherwise still carry the existing inline
        // sessionToken/session_token beside the new state. Strip both
        // spellings; other existing options stay.
        if import_replaces_credentials || import_restores_token {
            if let Some(opts) = target.get_mut("options").and_then(|v| v.as_object_mut()) {
                opts.remove("sessionToken");
                opts.remove("session_token");
            }
        }
        // When a credential-enabled S3 overwrite replaces credentials without a
        // session token, `import_secret_writes` deletes `aws_session_token_<id>`,
        // so `hasStoredSessionToken` must be cleared to `false` rather than
        // OR-merged with the previous `true`. A credential-free overwrite
        // (`hasStoredCredential != true`) leaves the stored token and flag intact.
        let cleared_session_token = source.get("hasStoredCredential").and_then(|v| v.as_bool())
            == Some(true)
            && source
                .get("hasStoredSessionToken")
                .and_then(|v| v.as_bool())
                == Some(false);
        for flag in STORED_SECRET_FLAGS {
            if flag == "hasStoredSessionToken" && cleared_session_token {
                target.insert(flag.to_string(), serde_json::Value::Bool(false));
                continue;
            }
            let set = |p: &serde_json::Value| p.get(flag).and_then(|v| v.as_bool()) == Some(true);
            if set(existing) || set(imported) {
                target.insert(flag.to_string(), serde_json::Value::Bool(true));
            }
        }
    }
    keep_current_dav_answer(existing, imported, &mut merged);
    merged
}

/// The Jianguoyun `dav` answer an overwrite stores (review on #1712, I4365
/// and M08). A backup's answer has no proven place in time against the one
/// stored now: while the merged profile still names the probe target and
/// authentication mode the stored answer was recorded for
/// (`jianguoyun_dav_folder::same_target`), the stored answer and its counter
/// stay, whatever the file says. Once the merge moved the target or the mode
/// (an `options.anonymous` edit, say), the stored answer describes another
/// connection: the file's own answer is kept, and with none the stored one is
/// dropped. A profile with no stored answer takes the file's.
fn keep_current_dav_answer(
    existing: &serde_json::Value,
    imported: &serde_json::Value,
    merged: &mut serde_json::Value,
) {
    use crate::jianguoyun_dav_folder::{same_target, FIELD, GENERATION, STATED_FIELD};
    let Some(current) = existing.get(FIELD).filter(|v| !v.is_null()).cloned() else {
        return;
    };
    let same = same_target(existing, merged);
    let Some(fields) = merged.as_object_mut() else {
        return;
    };
    if same {
        fields.insert(FIELD.to_string(), current);
        match existing.get(GENERATION) {
            Some(generation) => {
                fields.insert(GENERATION.to_string(), generation.clone());
            }
            None => {
                fields.remove(GENERATION);
            }
        }
    } else if imported.get(FIELD).is_none_or(serde_json::Value::is_null) {
        fields.remove(FIELD);
    } else {
        // The target or the mode moved and the file states its own answer:
        // mark it as the file's, so the persistence write keeps it instead
        // of reading it as the stored profile's carried answer, which a moved
        // endpoint drops (`jianguoyun_dav_folder::forget_moved_answers`).
        fields.insert(STATED_FIELD.to_string(), serde_json::Value::Bool(true));
    }
}

/// User-side profile preferences preserved when replacing a profile slot onto a
/// different target. Target-bound caches and metadata (`lastQuota`,
/// `lastBucketEncryption`, `lastCompression`, `lastConnectionError`,
/// `deviceFingerprint`, `faviconUrl`, `publicUrlBase`,
/// `skipDeltaEligibilityPrompt`, `lastConnected`, secret flags, `options`, and
/// future additions) are intentionally dropped by starting from `imported`.
const USER_FIELDS_KEPT_ON_NEW_TARGET: [&str; 4] = [
    "color",
    "localInitialPath",
    "siteTemplates",
    "customIconUrl",
];

/// Replace `existing` when a template replacement points the profile id at a
/// different target (`!same_target`): build from `imported` and carry over from
/// `existing` only the slot `id` plus user-side preferences in
/// [`USER_FIELDS_KEPT_ON_NEW_TARGET`], dropping every target-bound field by default.
pub fn replace_profile_for_new_target(
    existing: &serde_json::Value,
    imported: &serde_json::Value,
) -> serde_json::Value {
    let mut merged = imported.clone();
    if let Some(target) = merged.as_object_mut() {
        if let Some(existing_obj) = existing.as_object() {
            if let Some(id) = existing_obj.get("id").filter(|v| !v.is_null()) {
                target.insert("id".to_string(), id.clone());
            }
            for key in USER_FIELDS_KEPT_ON_NEW_TARGET {
                if target.get(key).is_none_or(serde_json::Value::is_null) {
                    if let Some(val) = existing_obj.get(key).filter(|v| !v.is_null()) {
                        target.insert(key.to_string(), val.clone());
                    }
                }
            }
        }
        for key in OMITTED_WHEN_EMPTY {
            if target.get(key).is_some_and(serde_json::Value::is_null) {
                target.remove(key);
            }
        }
        for flag in STORED_SECRET_FLAGS {
            let set = target.get(flag).and_then(|v| v.as_bool()) == Some(true);
            if set {
                target.insert(flag.to_string(), serde_json::Value::Bool(true));
            } else if flag == "hasStoredCredential" {
                target.insert(flag.to_string(), serde_json::Value::Bool(false));
            } else {
                target.remove(flag);
            }
        }
        // The whole profile is the file's, so its dav answer is the file's
        // too: mark it as stated, so the persistence write keeps it across the
        // moved target instead of reading it as the old profile's carried
        // answer (`jianguoyun_dav_folder::forget_moved_answers`).
        if target
            .get(crate::jianguoyun_dav_folder::FIELD)
            .is_some_and(|v| !v.is_null())
        {
            target.insert(
                crate::jianguoyun_dav_folder::STATED_FIELD.to_string(),
                serde_json::Value::Bool(true),
            );
        }
    }
    merged
}

/// Shared vector table exercised against both [`same_target`] directly and
/// template overwrite credential retention in `template_import`.
#[cfg(test)]
pub(crate) fn same_target_shared_vectors(
) -> Vec<(&'static str, serde_json::Value, serde_json::Value, bool)> {
    use serde_json::json;
    let base = json!({
        "id": "srv_1",
        "name": "Target",
        "protocol": "sftp",
        "host": "files.example.test",
        "port": 22,
        "username": "alice",
        "options": {}
    });
    let telnyx = |username: &str| {
        json!({
            "protocol": "s3",
            "host": "",
            "port": 443,
            "username": username,
            "providerId": "telnyx",
            "options": { "region": "us-central-1" }
        })
    };
    vec![
        (
            "same target keeps existing credential",
            base.clone(),
            base.clone(),
            true,
        ),
        (
            "changed port clears credential",
            base.clone(),
            json!({
                "protocol": "sftp",
                "host": "files.example.test",
                "port": 2222,
                "username": "alice",
                "options": {}
            }),
            false,
        ),
        (
            "changed username clears credential",
            base.clone(),
            json!({
                "protocol": "sftp",
                "host": "files.example.test",
                "port": 22,
                "username": "bob",
                "options": {}
            }),
            false,
        ),
        (
            "changed providerId clears credential",
            json!({
                "protocol": "webdav",
                "host": "dav.example.test",
                "port": 443,
                "username": "alice",
                "providerId": "nextcloud",
                "options": {}
            }),
            json!({
                "protocol": "webdav",
                "host": "dav.example.test",
                "port": 443,
                "username": "alice",
                "providerId": "owncloud",
                "options": {}
            }),
            false,
        ),
        (
            "kept verifyCert=false clears credential",
            json!({
                "protocol": "webdav",
                "host": "dav.example.test",
                "port": 443,
                "username": "alice",
                "options": {}
            }),
            json!({
                "protocol": "webdav",
                "host": "dav.example.test",
                "port": 443,
                "username": "alice",
                "options": { "verifyCert": false }
            }),
            false,
        ),
        (
            "a Telnyx key as the user name and its label are one account",
            telnyx("KEY123"),
            telnyx("telnyx-b80026d579eb"),
            true,
        ),
        (
            "the label of another Telnyx key clears credential",
            telnyx("KEY124"),
            telnyx("telnyx-b80026d579eb"),
            false,
        ),
        (
            "kept trustUnknownHosts=true clears credential",
            base,
            json!({
                "protocol": "sftp",
                "host": "files.example.test",
                "port": 22,
                "username": "alice",
                "options": { "trustUnknownHosts": true }
            }),
            false,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// A profile of the file on port 21 as user `u`.
    fn candidate<'a>(id: &'a str, host: &'a str) -> ImportCandidate<'a> {
        ImportCandidate {
            id,
            host,
            port: 21,
            username: "u",
        }
    }

    /// The device's profiles: `srv_a` and `srv_b`.
    fn current() -> Vec<serde_json::Value> {
        vec![
            json!({"id": "srv_a", "host": "a.example", "port": 21, "username": "u"}),
            json!({"id": "srv_b", "host": "b.example", "port": 21, "username": "u"}),
        ]
    }

    /// The outcomes of `plan`, in file order.
    fn outcomes(plan: &[PlannedProfile]) -> Vec<ImportOutcome> {
        plan.iter().map(|p| p.outcome).collect()
    }

    /// Skip, Overwrite and Duplicate act only on a profile whose id the device
    /// has; the others are added, and only an added copy of an account is similar.
    #[test]
    fn each_mode_decides_only_the_profiles_whose_id_exists() {
        let file = [
            candidate("srv_a", "a.example"),
            candidate("srv_new", "b.example"),
            candidate("srv_other", "c.example"),
        ];
        let mut n = 0;
        let mut mint = || {
            n += 1;
            format!("srv_minted_{n}")
        };
        let skip = plan_import(&file, &current(), ExistingProfileMode::Skip, &mut mint);
        assert_eq!(
            outcomes(&skip),
            [
                ImportOutcome::Skipped,
                ImportOutcome::Added,
                ImportOutcome::Added
            ]
        );
        let overwrite = plan_import(&file, &current(), ExistingProfileMode::Overwrite, &mut mint);
        assert_eq!(overwrite[0].outcome, ImportOutcome::Overwritten);
        assert_eq!(overwrite[0].id, "srv_a");
        let duplicate = plan_import(&file, &current(), ExistingProfileMode::Duplicate, &mut mint);
        assert_eq!(duplicate[0].outcome, ImportOutcome::Duplicated);
        assert_ne!(duplicate[0].id, "srv_a");
        assert_eq!(duplicate[1].id, "srv_new");
        // Only a new profile on an existing account is similar; the overwrite
        // and a profile on a new account are not.
        assert_eq!(
            overwrite.iter().map(|p| p.similar).collect::<Vec<_>>(),
            [false, true, false]
        );
        assert!(duplicate[0].similar);
    }

    /// A minted id already held by the device or the file is drawn again.
    #[test]
    fn duplicate_ids_avoid_every_id_in_use() {
        let file = [
            candidate("srv_a", "a.example"),
            candidate("srv_b", "b.example"),
        ];
        // The minter first returns ids already held by a current profile and by
        // another profile of the file, then the same fresh id twice.
        let mut queue = vec!["srv_a", "srv_b", "srv_fresh", "srv_fresh", "srv_fresh2"].into_iter();
        let plan = plan_import(&file, &current(), ExistingProfileMode::Duplicate, || {
            queue.next().unwrap().to_string()
        });
        assert_eq!(plan[0].id, "srv_fresh");
        assert_eq!(plan[1].id, "srv_fresh2");
    }

    /// A repeat of an id within the file is skipped, or duplicated with
    /// Duplicate, so no id is stored twice.
    #[test]
    fn an_id_the_file_repeats_is_skipped_or_duplicated_never_stored_twice() {
        // srv_dup is new to the device and appears twice; srv_a exists and
        // appears twice too.
        let file = [
            candidate("srv_dup", "d.example"),
            candidate("srv_dup", "d.example"),
            candidate("srv_a", "a.example"),
            candidate("srv_a", "a.example"),
        ];
        let mut n = 0;
        let mut mint = || {
            n += 1;
            format!("srv_minted_{n}")
        };
        let skip = plan_import(&file, &current(), ExistingProfileMode::Skip, &mut mint);
        assert_eq!(
            outcomes(&skip),
            [
                ImportOutcome::Added,
                ImportOutcome::Skipped,
                ImportOutcome::Skipped,
                ImportOutcome::Skipped
            ]
        );
        let overwrite = plan_import(&file, &current(), ExistingProfileMode::Overwrite, &mut mint);
        assert_eq!(
            outcomes(&overwrite),
            [
                ImportOutcome::Added,
                ImportOutcome::Skipped,
                ImportOutcome::Overwritten,
                ImportOutcome::Skipped
            ]
        );
        let duplicate = plan_import(&file, &current(), ExistingProfileMode::Duplicate, &mut mint);
        assert_eq!(
            outcomes(&duplicate),
            [
                ImportOutcome::Added,
                ImportOutcome::Duplicated,
                ImportOutcome::Duplicated,
                ImportOutcome::Duplicated
            ]
        );
        let ids: HashSet<&str> = duplicate.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids.len(), 4, "every stored profile has its own id");
    }

    /// Profiles the file gives no id each get their own new one, in every mode.
    #[test]
    fn profiles_without_an_id_get_their_own() {
        let file = [candidate("", "x.example"), candidate("", "y.example")];
        for mode in [
            ExistingProfileMode::Skip,
            ExistingProfileMode::Overwrite,
            ExistingProfileMode::Duplicate,
        ] {
            let mut n = 0;
            let plan = plan_import(&file, &current(), mode, || {
                n += 1;
                format!("srv_minted_{n}")
            });
            assert_eq!(
                outcomes(&plan),
                [ImportOutcome::Added, ImportOutcome::Added]
            );
            assert_eq!(plan[0].id, "srv_minted_1");
            assert_eq!(plan[1].id, "srv_minted_2");
        }
    }

    /// Accounts are compared field by field: a colon in the host or username
    /// (an IPv6 host) never makes two accounts look like one.
    #[test]
    fn accounts_with_colons_do_not_collide() {
        let device = vec![json!({"id": "srv_v6", "host": "fe80::1", "port": 21, "username": "u"})];
        let file = [ImportCandidate {
            id: "srv_other",
            host: "fe80:",
            port: 1,
            username: "21:u",
        }];
        let plan = plan_import(&file, &device, ExistingProfileMode::Skip, || unreachable!());
        assert!(!plan[0].similar);
    }

    /// New ids look like the frontend's `srv_<millis>_<9 chars>` and differ.
    #[test]
    fn new_ids_have_the_frontend_shape() {
        let id = new_profile_id();
        let parts: Vec<&str> = id.split('_').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "srv");
        assert!(parts[1].chars().all(|c| c.is_ascii_digit()));
        assert_eq!(parts[2].len(), 9);
        assert_ne!(new_profile_id(), id);
    }

    /// The file's fields win, nulls and options included, except what the file
    /// cannot speak to: a field the format omits when empty, an options-borne
    /// secret it does not carry, a field only the device has. A stored secret
    /// flag stays set.
    #[test]
    fn overwrite_lays_the_file_over_the_profile_and_keeps_its_stored_flags() {
        let existing = json!({
            "id": "srv_a", "name": "Old", "host": "old.example", "localOnly": "kept",
            "color": "#f00", "initialPath": "/old",
            "aeroCryptOverlay": {"enabled": true, "kind": "rclone-crypt"},
            "hasStoredCredential": true, "hasStoredAeroCryptPassword": false,
            "options": {"verifyCert": false, "timeout": 30, "totp_secret": "stored-seed",
                "sasToken": "stored-sas"}
        });
        let imported = json!({
            "id": "srv_a", "name": "New", "host": "new.example",
            "color": null, "initialPath": null,
            "aeroCryptOverlay": null, "hasStoredCredential": false,
            "hasStoredAeroCryptPassword": true,
            "options": {"timeout": 60, "sasToken": "file-sas"}
        });
        let merged = overwrite_profile(&existing, &imported);
        assert_eq!(merged["name"], "New");
        assert_eq!(merged["host"], "new.example");
        // A field the format always writes follows the file, null included.
        assert_eq!(merged["color"], serde_json::Value::Null);
        assert_eq!(merged["initialPath"], serde_json::Value::Null);
        // A field the format omits when empty says nothing when null: an
        // overlay is never turned off by a file that does not mention it.
        assert_eq!(merged["aeroCryptOverlay"]["kind"], "rclone-crypt");
        // The file's options are the profile's, plus a stored secret the file
        // does not carry; a local non-secret option does not survive.
        assert_eq!(
            merged["options"],
            json!({"timeout": 60, "sasToken": "file-sas", "totp_secret": "stored-seed"})
        );

        // A backup exported without credentials (its options stripped to
        // nothing) still leaves the stored secret in place.
        let stripped = json!({"id": "srv_a", "options": null});
        let merged = overwrite_profile(&existing, &stripped);
        assert_eq!(
            merged["options"],
            json!({"totp_secret": "stored-seed", "sasToken": "stored-sas"})
        );

        // A service SAS is signed for one container and stays behind when the file
        // moves to another. An account SAS opens them all.
        let azure = |sas: &str, bucket: &str| json!({"id": "srv_a", "options": {"bucket": bucket, "sasToken": sas}});
        let moved = json!({"id": "srv_a", "options": {"bucket": "other"}});
        let unmoved = json!({"id": "srv_a", "options": {"bucket": "mine"}});
        let service = "sv=2024&sr=c&sig=x";
        let kept = |existing: &serde_json::Value, imported: &serde_json::Value| {
            overwrite_profile(existing, imported)["options"]["sasToken"].clone()
        };
        assert_eq!(
            kept(&azure(service, "mine"), &moved),
            serde_json::Value::Null
        );
        assert_eq!(kept(&azure(service, "mine"), &unmoved), service);
        assert_eq!(
            kept(&azure("sv=2024&ss=b&sig=x", "mine"), &moved),
            "sv=2024&ss=b&sig=x"
        );

        let merged = overwrite_profile(&existing, &imported);
        assert_eq!(merged["localOnly"], "kept");
        assert_eq!(merged["hasStoredCredential"], true);
        assert_eq!(merged["hasStoredAeroCryptPassword"], true);

        // A flag stored here survives a file that says otherwise, for each flag.
        for flag in STORED_SECRET_FLAGS {
            let merged = overwrite_profile(
                &json!({"id": "srv_a", flag: true}),
                &json!({"id": "srv_a", flag: false}),
            );
            assert_eq!(merged[flag], true, "{flag}");
        }
    }

    /// The Jianguoyun `dav` probe answer is a fact the export omits when the
    /// server was never asked: a null in the file keeps the stored answer.
    /// A backup's own answer does not replace the stored one either while the
    /// target and mode are the same (review on #1712, I4365); a profile with
    /// no stored answer takes the file's.
    #[test]
    fn overwrite_keeps_the_stored_jianguoyun_dav_answer_when_the_file_is_silent() {
        let existing = json!({"id": "srv_a", "jianguoyunDavFolder": "present"});
        let silent = json!({"id": "srv_a", "jianguoyunDavFolder": null});
        assert_eq!(
            overwrite_profile(&existing, &silent)["jianguoyunDavFolder"],
            "present"
        );
        let absent = json!({"id": "srv_a", "jianguoyunDavFolder": "absent"});
        assert_eq!(
            overwrite_profile(&existing, &absent)["jianguoyunDavFolder"],
            "present"
        );
        let unanswered = json!({"id": "srv_a"});
        assert_eq!(
            overwrite_profile(&unanswered, &absent)["jianguoyunDavFolder"],
            "absent"
        );
    }

    /// I4365 and M08 (review on #1712), on a probe-eligible Jianguoyun
    /// profile: an old backup's "absent" never replaces the stored
    /// "present" (nor its counter) on the same target and mode, also the
    /// other way round; an overwrite that changes only `options.anonymous`
    /// with a null answer drops the stored one, and one that changes the
    /// server keeps the file's own answer and drops a carried one.
    #[test]
    fn overwrite_keeps_the_current_dav_answer_only_for_its_target_and_mode() {
        let field = crate::jianguoyun_dav_folder::FIELD;
        let generation = crate::jianguoyun_dav_folder::GENERATION;
        let base = json!({
            "id": "srv_jg", "name": "jg", "providerId": "jianguoyun", "protocol": "webdav",
            "host": "https://dav.jianguoyun.com/dav", "username": "a@b.c", "initialPath": "/dav/",
        });
        let with = |answer: serde_json::Value, extra: serde_json::Value| {
            let mut p = base.clone();
            p[field] = answer;
            for (k, v) in extra.as_object().unwrap() {
                p[k] = v.clone();
            }
            p
        };
        let mut current = with(json!("present"), json!({}));
        current[generation] = json!(3);
        let merged = overwrite_profile(&current, &with(json!("absent"), json!({})));
        assert_eq!(merged[field], "present");
        assert_eq!(merged[generation], 3);
        let merged = overwrite_profile(
            &with(json!("absent"), json!({})),
            &with(json!("present"), json!({})),
        );
        assert_eq!(merged[field], "absent");
        // Only the authentication mode changes, the file says nothing.
        let anonymous = with(json!(null), json!({"options": {"anonymous": true}}));
        let merged = overwrite_profile(&current, &anonymous);
        assert!(merged.get(field).is_none(), "{merged}");
        // The mode unchanged keeps it.
        let same_mode = with(json!(null), json!({"options": {"anonymous": false}}));
        assert_eq!(overwrite_profile(&current, &same_mode)[field], "present");
        // Another server: the file's answer, or none.
        let moved = with(
            json!("absent"),
            json!({"host": "https://other.example.test/dav"}),
        );
        assert_eq!(overwrite_profile(&current, &moved)[field], "absent");
        let moved_silent = with(
            json!(null),
            json!({"host": "https://other.example.test/dav"}),
        );
        assert!(overwrite_profile(&current, &moved_silent)
            .get(field)
            .is_none());
        // `/dav` and `/dav/` are one start folder: an old backup in the
        // other spelling never replaces the stored answer, in either
        // direction, through the import that saves the list.
        for (stored_path, backup_path) in [("/dav/", "/dav"), ("/dav", "/dav/")] {
            let mut stored = vec![with(json!("present"), json!({"initialPath": stored_path}))];
            let mut backup = with(json!("absent"), json!({"initialPath": backup_path}));
            backup["importOutcome"] = json!("overwritten");
            lay_import_over(&mut stored, std::slice::from_ref(&backup));
            assert_eq!(
                stored[0][field], "present",
                "{stored_path} <- {backup_path}"
            );
        }
        // D3: for user `dav`, `/{username}/` is the folder `/dav/` the
        // loader opens. A backup in the other spelling, either way round,
        // never replaces the stored answer and its counter, and the profile
        // still opens the folder of that answer with no probe to settle it.
        for (stored_path, backup_path) in [("/dav/", "/{username}/"), ("/{username}/", "/dav/")] {
            let mut current = with(
                json!("present"),
                json!({"initialPath": stored_path, "username": "dav"}),
            );
            current[generation] = json!(3);
            let mut stored = vec![current];
            let mut backup = with(
                json!("absent"),
                json!({"initialPath": backup_path, "username": "dav"}),
            );
            backup["importOutcome"] = json!("overwritten");
            lay_import_over(&mut stored, std::slice::from_ref(&backup));
            let case = format!("{stored_path} <- {backup_path}");
            assert_eq!(stored[0][field], "present", "{case}");
            assert_eq!(stored[0][generation], 3, "{case}");
            assert_eq!(
                crate::profile_loader::profile_start_folder(&stored[0]).trim_end_matches('/'),
                "/dav",
                "{case}"
            );
        }
        // Control: another folder is another target, whose file answer wins.
        let mut stored = vec![with(
            json!("present"),
            json!({"initialPath": "/dav/", "username": "dav"}),
        )];
        let mut backup = with(
            json!("absent"),
            json!({"initialPath": "/photos", "username": "dav"}),
        );
        backup["importOutcome"] = json!("overwritten");
        lay_import_over(&mut stored, std::slice::from_ref(&backup));
        assert_eq!(stored[0][field], "absent");
    }

    /// An overwrite import whose file states its own `dav` answer keeps it
    /// across an authentication-mode change, through the persistence write
    /// (`settle_written_profiles`); an answer a plain edit carries over
    /// is still dropped (round 7 review on #1712).
    #[test]
    fn an_explicit_imported_answer_survives_a_mode_change_through_the_write() {
        let field = crate::jianguoyun_dav_folder::FIELD;
        let generation = crate::jianguoyun_dav_folder::GENERATION;
        let stated = crate::jianguoyun_dav_folder::STATED_FIELD;
        let base = json!({
            "id": "srv_jg", "name": "jg", "providerId": "jianguoyun", "protocol": "webdav",
            "host": "https://dav.jianguoyun.com/dav", "username": "a@b.c", "initialPath": "/dav/",
        });
        let with = |answer: serde_json::Value, extra: serde_json::Value| {
            let mut p = base.clone();
            p[field] = answer;
            for (k, v) in extra.as_object().unwrap() {
                p[k] = v.clone();
            }
            p
        };
        // Stored: "present" at counter 3, authenticated.
        let mut held = with(json!("present"), json!({}));
        held[generation] = json!(3);
        let held = vec![held];
        // The file: its own explicit "present", with `anonymous=true`.
        let mut backup = with(json!("present"), json!({"options": {"anonymous": true}}));
        backup["importOutcome"] = json!("overwritten");
        let mut stored = held.clone();
        lay_import_over(&mut stored, std::slice::from_ref(&backup));
        assert_eq!(stored[0][field], "present");
        // The persistence write keeps the file's stated answer across the
        // mode change, and the marker does not persist.
        let (settled, _) = crate::user_partitions::settle_written_profiles(&held, &stored);
        assert_eq!(settled[0][field], "present", "{}", settled[0]);
        assert!(settled[0].get(stated).is_none(), "{}", settled[0]);
        // Control: the same write without the import (a GUI edit that flips
        // `anonymous` and carries the answer over) still drops it.
        let mut gui_edit = with(json!("present"), json!({"options": {"anonymous": true}}));
        gui_edit[generation] = json!(3);
        let (settled, _) = crate::user_partitions::settle_written_profiles(&held, &[gui_edit]);
        assert!(settled[0].get(field).is_none(), "{}", settled[0]);
    }

    /// An S3 overwrite that replaces credentials must not keep the old
    /// profile's inline `options.sessionToken`/`session_token` beside the
    /// replacement credentials: at connect time the inline token wins over the
    /// vaulted one, so a stale token would ride along while the
    /// `hasStoredSessionToken` flag says where the real token lives. A
    /// credential-free overwrite keeps it.
    #[test]
    fn a_credential_replacing_overwrite_drops_the_old_inline_session_token() {
        let existing = json!({
            "id": "srv_s3", "name": "S3", "protocol": "s3",
            "hasStoredCredential": true, "hasStoredSessionToken": true,
            "options": {"region": "us-east-1", "sessionToken": "OLD-INLINE-TOKEN",
                "session_token": "OLD-INLINE-TOKEN-2", "totp_secret": "seed"}
        });
        // Replacement credentials with a fresh vaulted token: the file never
        // carries the inline key (prepare_import strips it), the vault write
        // and the flag own the token state.
        let imported_with_token = json!({
            "id": "srv_s3", "protocol": "s3", "hasStoredCredential": true,
            "hasStoredSessionToken": true, "options": {"region": "eu-west-1"}
        });
        let merged = overwrite_profile(&existing, &imported_with_token);
        let opts = merged["options"].as_object().unwrap();
        assert!(
            opts.get("sessionToken").is_none() && opts.get("session_token").is_none(),
            "the old inline token must be dropped when credentials are replaced: {merged}"
        );
        assert_eq!(
            opts.get("totp_secret").and_then(|v| v.as_str()),
            Some("seed")
        );
        assert_eq!(merged["hasStoredSessionToken"], true);

        // Replacement credentials WITHOUT a token (the vault delete + flag
        // clear path): the inline token must go too, or it would be used beside
        // the new static credentials while the flag says false.
        let imported_without_token = json!({
            "id": "srv_s3", "protocol": "s3", "hasStoredCredential": true,
            "hasStoredSessionToken": false, "options": {"region": "eu-west-1"}
        });
        let merged = overwrite_profile(&existing, &imported_without_token);
        let opts = merged["options"].as_object().unwrap();
        assert!(
            opts.get("sessionToken").is_none() && opts.get("session_token").is_none(),
            "the old inline token must be dropped when the token is cleared: {merged}"
        );
        assert_eq!(merged["hasStoredSessionToken"], false);

        // A credential-free overwrite keeps the stored inline token.
        let imported_credential_free = json!({
            "id": "srv_s3", "protocol": "s3", "hasStoredCredential": false,
            "options": {"region": "eu-west-1"}
        });
        let merged = overwrite_profile(&existing, &imported_credential_free);
        assert_eq!(
            merged["options"]["sessionToken"].as_str(),
            Some("OLD-INLINE-TOKEN"),
            "a credential-free overwrite must keep the stored inline token: {merged}"
        );
    }

    /// A credential-replacing import that carries NO options object at all
    /// still owns the token state: the merged options keep every other
    /// existing option but lose both `sessionToken` spellings, so no stale
    /// inline token survives beside the replacement credentials. A
    /// credential-free import without options keeps them.
    #[test]
    fn a_credential_replacing_overwrite_without_options_still_drops_the_inline_token() {
        let existing = json!({
            "id": "srv_s3", "name": "S3", "protocol": "s3",
            "hasStoredCredential": true, "hasStoredSessionToken": true,
            "options": {"region": "us-east-1", "sessionToken": "OLD-INLINE-TOKEN",
                "session_token": "OLD-INLINE-TOKEN-2", "totp_secret": "seed"}
        });
        // No "options" key at all in the import.
        let imported = json!({
            "id": "srv_s3", "protocol": "s3", "hasStoredCredential": true,
            "hasStoredSessionToken": false
        });
        let merged = overwrite_profile(&existing, &imported);
        let opts = merged["options"].as_object().unwrap();
        assert!(
            opts.get("sessionToken").is_none() && opts.get("session_token").is_none(),
            "both inline token spellings must be stripped when the import has no options: {merged}"
        );
        assert_eq!(
            opts.get("region").and_then(|v| v.as_str()),
            Some("us-east-1"),
            "other existing options stay"
        );
        assert_eq!(
            opts.get("totp_secret").and_then(|v| v.as_str()),
            Some("seed"),
            "other existing options stay"
        );
        assert_eq!(merged["hasStoredSessionToken"], false);

        // Credential-free import without options: the inline tokens stay.
        let imported_free = json!({
            "id": "srv_s3", "protocol": "s3", "hasStoredCredential": false
        });
        let merged = overwrite_profile(&existing, &imported_free);
        assert_eq!(
            merged["options"]["sessionToken"].as_str(),
            Some("OLD-INLINE-TOKEN"),
            "a credential-free overwrite without options must keep the stored inline token: {merged}"
        );
        assert_eq!(merged["hasStoredSessionToken"], true);
    }

    /// A native backup overwrite can carry `hasStoredSessionToken: true`
    /// WITHOUT replacing the password (`hasStoredCredential != true`). The
    /// restored vault token then owns the token state, so the old inline
    /// `sessionToken`/`session_token` must still be stripped (both spellings)
    /// while unrelated options stay; when the import supplies neither flag,
    /// the inline token is preserved.
    #[test]
    fn a_token_restoring_overwrite_without_new_credentials_drops_the_old_inline_token() {
        let existing = json!({
            "id": "srv_s3", "name": "S3", "protocol": "s3",
            "hasStoredCredential": true, "hasStoredSessionToken": false,
            "options": {"region": "us-east-1", "sessionToken": "OLD-INLINE-TOKEN",
                "session_token": "OLD-INLINE-TOKEN-2", "totp_secret": "seed"}
        });
        // Token-only restore: vault token written, password untouched.
        let imported = json!({
            "id": "srv_s3", "protocol": "s3", "hasStoredSessionToken": true,
            "options": {"region": "eu-west-1"}
        });
        let merged = overwrite_profile(&existing, &imported);
        let opts = merged["options"].as_object().unwrap();
        assert!(
            opts.get("sessionToken").is_none() && opts.get("session_token").is_none(),
            "a token-restoring import owns the token state: both inline spellings must go: {merged}"
        );
        assert_eq!(
            opts.get("totp_secret").and_then(|v| v.as_str()),
            Some("seed"),
            "unrelated options stay"
        );
        assert_eq!(merged["hasStoredSessionToken"], true);

        // Neither flag set: the stored inline token is kept.
        let imported_free = json!({
            "id": "srv_s3", "protocol": "s3", "hasStoredSessionToken": false,
            "options": {"region": "eu-west-1"}
        });
        let merged = overwrite_profile(&existing, &imported_free);
        assert_eq!(
            merged["options"]["sessionToken"].as_str(),
            Some("OLD-INLINE-TOKEN"),
            "an import with neither credential nor token change must keep the inline token: {merged}"
        );
        assert_eq!(
            merged["options"]["session_token"].as_str(),
            Some("OLD-INLINE-TOKEN-2")
        );
    }

    /// A shared singleton is written when empty or when it is this import's
    /// own value, never over another profile's.
    #[test]
    fn shared_singletons_are_written_only_when_empty_or_own() {
        assert!(may_write_shared(None, None));
        assert!(may_write_shared(None, Some("app-a")));
        assert!(may_write_shared(Some("app-a"), Some("app-a")));
        assert!(!may_write_shared(Some("app-a"), Some("app-b")));
        assert!(!may_write_shared(Some("app-a"), None));
    }

    /// The OAuth app unit: a new or the same app is written, another app is
    /// not, and a secret without an id only goes into empty slots.
    #[test]
    fn an_oauth_app_is_written_only_when_free_or_the_same() {
        assert!(may_write_oauth_app(None, None, Some("a")));
        assert!(!may_write_oauth_app(None, Some("orphan"), Some("a")));
        assert!(may_write_oauth_app(Some("a"), Some("s"), Some("a")));
        assert!(!may_write_oauth_app(Some("a"), Some("s"), Some("b")));
        assert!(may_write_oauth_app(None, None, None));
        assert!(!may_write_oauth_app(None, Some("s"), None));
        assert!(!may_write_oauth_app(Some("a"), None, None));
    }

    /// What decides a move to another server or a weaker connection, and what
    /// does not.
    #[test]
    fn same_target_tells_ipv6_addresses_apart_from_a_port() {
        // Another address that only ends like a port: a password must not follow.
        let moved = json!({"host": "2001:db8::1:443", "port": 443, "username": "u"});
        let stored = json!({"host": "2001:db8::1", "port": 443, "username": "u"});
        assert!(!same_target(&moved, &stored));
        assert!(!same_target(&stored, &moved));
        // The same address in its two spellings.
        let bracketed = json!({"host": "[2001:db8::1]:443", "port": 443, "username": "u"});
        let bare = json!({"host": "[2001:db8::1]", "port": 443, "username": "u"});
        assert!(same_target(&bracketed, &bare));
        assert!(same_target(&bracketed, &bracketed));
        // A name and a port are still one host.
        let named = json!({"host": "ftp.example:443", "port": 443, "username": "u"});
        let plain = json!({"host": "ftp.example", "port": 443, "username": "u"});
        assert!(same_target(&named, &plain));
    }

    /// A guarded option under the loader's snake_case spelling still guards
    /// the stored secret (CodeRabbit on #1524).
    #[test]
    fn same_target_reads_a_guarded_option_under_any_loader_spelling() {
        let stored = json!({"host": "sftp.example.com", "protocol": "sftp", "options": {}});
        for (key, value) in [
            ("trust_unknown_hosts", json!(true)),
            ("verify_cert", json!(false)),
            ("trust_pasv_address", json!(true)),
            ("allow_cleartext_endpoint", json!(true)),
        ] {
            let mut imported = stored.clone();
            imported["options"][key] = value;
            assert!(!same_target(&stored, &imported), "{key}");
        }
        let mut same = stored.clone();
        same["options"]["trust_unknown_hosts"] = json!(false);
        assert!(same_target(&stored, &same));
        // Two spellings of one option: the one the loader applies last wins,
        // so the safe-looking first one cannot hide a weaker connection.
        let mut both = stored.clone();
        both["options"]["trustUnknownHosts"] = json!(false);
        both["options"]["trust_unknown_hosts"] = json!(true);
        assert!(!same_target(&stored, &both));
    }

    #[test]
    fn an_overwrite_with_a_null_alias_matches_the_gui_pasv_value() {
        let existing = json!({
            "host": "ftp.example.com", "protocol": "ftp",
            "options": {"trustPasvAddress": true, "trust_pasv_address": null}
        });
        let mut incoming = existing.clone();
        incoming["options"]["trust_pasv_address"] = json!(true);
        assert!(same_target(&existing, &incoming));
    }

    /// Greptile on #1524: a guarded value is compared as the provider reads
    /// it, untrimmed and case-sensitive. `"explicit "` is no TLS for
    /// `FtpConfig`, so it is another connection than `"explicit"`.
    #[test]
    fn same_target_compares_a_guarded_value_as_the_provider_reads_it() {
        let ftp = |tls: &str| {
            json!({"host": "ftp.example.com", "port": 21, "username": "u",
                "protocol": "ftp", "options": {"tlsMode": tls}})
        };
        assert!(same_target(&ftp("explicit"), &ftp("explicit")));
        for variant in ["explicit ", " explicit", "Explicit", "EXPLICIT"] {
            assert!(!same_target(&ftp("explicit"), &ftp(variant)), "{variant:?}");
        }
        // Only the exact default spellings equal an absent option.
        let sftp = |options: serde_json::Value| json!({"host": "sftp.example.com", "protocol": "sftp", "options": options});
        assert!(same_target(
            &sftp(json!({})),
            &sftp(json!({"verifyCert": "true"}))
        ));
        assert!(same_target(
            &sftp(json!({})),
            &sftp(json!({"trustUnknownHosts": "false"}))
        ));
        for options in [
            json!({"verifyCert": "TRUE"}),
            json!({"verifyCert": "true "}),
            json!({"trustUnknownHosts": "False"}),
            json!({"trustUnknownHosts": " false"}),
        ] {
            assert!(
                !same_target(&sftp(json!({})), &sftp(options.clone())),
                "{options}"
            );
        }
    }

    #[test]
    fn same_target_strips_the_port_before_a_path() {
        let with_port =
            json!({"host": "https://dav.example:443/files", "port": 443, "username": "u"});
        let without = json!({"host": "https://dav.example/files", "port": 443, "username": "u"});
        assert!(same_target(&with_port, &without));
        let other_port =
            json!({"host": "https://dav.example:8443/files", "port": 443, "username": "u"});
        assert!(!same_target(&other_port, &without));
    }

    #[test]
    fn same_target_tells_another_server_from_another_setting() {
        let stored = json!({
            "host": "old.example", "port": 21, "username": "u", "protocol": "s3",
            "options": {"endpoint": "https://a.example", "bucket": "one", "timeout": 30}
        });
        // A bucket, a path or any other setting stays on the same server.
        let same = [
            json!({"host": "old.example", "port": 21, "username": "u", "protocol": "s3",
                "initialPath": "/x", "options": {"endpoint": "https://a.example", "bucket": "two"}}),
            json!({"host": "old.example:21", "port": 21, "username": "u", "protocol": "s3",
                "providerId": "", "options": {"endpoint": "https://a.example"}}),
        ];
        for target in same {
            assert!(same_target(&stored, &target), "{target}");
        }
        for key in ["host", "port", "username", "protocol", "providerId"] {
            let mut moved = stored.clone();
            moved[key] = json!(if key == "port" {
                json!(22)
            } else {
                json!("other")
            });
            assert!(!same_target(&stored, &moved), "{key}");
        }
        for key in OPTIONS_THAT_GUARD_THE_SECRET {
            let mut moved = stored.clone();
            moved["options"][key] = json!("other");
            assert!(!same_target(&stored, &moved), "{key}");
        }
        // A host name is case-insensitive; a user name, path or query is not.
        let name = |host: &str| json!({"host": host, "port": 21, "username": "u"});
        assert!(!same_target(&name("Alice@host"), &name("alice@host")));
        assert!(same_target(&name("alice@HOST"), &name("alice@host")));
        assert!(!same_target(
            &name("https://h?Token=A"),
            &name("https://h?token=a")
        ));
        assert!(same_target(
            &name("FTP.Example.com"),
            &name("ftp.example.com")
        ));
        assert!(same_target(
            &name("HTTPS://DAV.Example.com/Files"),
            &name("https://dav.example.com/Files")
        ));
        assert!(!same_target(
            &name("https://dav.example.com/Files"),
            &name("https://dav.example.com/files")
        ));
        // A backup that weakens the connection takes no saved password with it.
        for (key, value) in [
            ("tlsMode", json!("none")),
            ("webdavScheme", json!("http")),
            ("verifyCert", json!(false)),
        ] {
            let mut weaker = stored.clone();
            weaker["options"][key] = value;
            assert!(!same_target(&stored, &weaker), "{key}");
        }
        // The defaults a connection would use read as the same target.
        let mut explicit = stored.clone();
        explicit["options"]["verifyCert"] = json!(true);
        assert!(same_target(&stored, &explicit));
        let no_protocol = json!({"host": "h", "port": 21, "username": "u"});
        let ftp = json!({"host": "h", "port": 21, "username": "u", "protocol": "ftp"});
        assert!(same_target(&no_protocol, &ftp));
    }

    /// A fake store: its keys, and the keys whose write or restore fails, with an
    /// error text that quotes the value as a real one could.
    #[derive(Default)]
    struct FakeSlots {
        values: RefCell<HashMap<String, String>>,
        fail_write: Option<&'static str>,
        fail_restore: Option<&'static str>,
        /// Another writer storing `.1` under `.2` just after `.0` is written.
        refresh_after: Option<(&'static str, &'static str, &'static str)>,
    }

    impl SecretSlots for FakeSlots {
        type Snapshot = Option<String>;
        fn snapshot(&self, write: &SecretWrite) -> Result<Self::Snapshot, String> {
            Ok(self.values.borrow().get(&write.key).cloned())
        }
        fn write(&self, write: &SecretWrite) -> Result<(), String> {
            if self.fail_write == Some(write.key.as_str()) {
                return Err(format!("rejected value {}", write.value.as_str()));
            }
            if write.delete {
                self.values.borrow_mut().remove(&write.key);
            } else {
                self.values
                    .borrow_mut()
                    .insert(write.key.clone(), write.value.to_string());
            }
            if let Some((after, key, value)) = self.refresh_after {
                if after == write.key {
                    self.values
                        .borrow_mut()
                        .insert(key.to_string(), value.to_string());
                }
            }
            Ok(())
        }
        fn restore(&self, write: &SecretWrite, before: Self::Snapshot) -> Result<(), String> {
            if self.fail_restore == Some(write.key.as_str()) {
                return Err(format!("rejected value {}", write.value.as_str()));
            }
            let mut values = self.values.borrow_mut();
            let current = values.get(&write.key).cloned();
            match rollback_action_for_write(current.as_deref(), write, before.as_deref()) {
                RollbackAction::Leave => {}
                RollbackAction::Restore(value) => {
                    values.insert(write.key.clone(), value.to_string());
                }
                RollbackAction::Delete => {
                    values.remove(&write.key);
                }
            }
            Ok(())
        }
    }

    fn secret_writes() -> Vec<SecretWrite> {
        vec![
            SecretWrite::new("server_a".into(), None, "file-a"),
            SecretWrite::new("server_b".into(), None, "file-b"),
            SecretWrite::new("server_c".into(), None, "file-c"),
        ]
    }

    #[test]
    fn rollback_touches_a_key_only_while_it_holds_what_the_import_wrote() {
        assert_eq!(
            rollback_action(Some("file"), "file", Some("old")),
            RollbackAction::Restore("old")
        );
        assert_eq!(
            rollback_action(Some("file"), "file", None),
            RollbackAction::Delete
        );
        // Another writer stored its value since: it stays.
        assert_eq!(
            rollback_action(Some("newer"), "file", Some("old")),
            RollbackAction::Leave
        );
        assert_eq!(
            rollback_action(None, "file", Some("old")),
            RollbackAction::Leave
        );
    }

    /// A write failing at any key leaves every key as it was before the import,
    /// and the error names that key, not a value.
    #[test]
    fn a_failed_write_puts_back_every_key_and_names_only_the_key() {
        for failing in ["server_a", "server_b", "server_c"] {
            let slots = FakeSlots {
                fail_write: Some(failing),
                ..Default::default()
            };
            slots
                .values
                .borrow_mut()
                .insert("server_a".into(), "stored-a".into());
            let message = match apply_secret_writes(&slots, secret_writes()) {
                Ok(_) => panic!("the write of {failing} must fail"),
                Err(message) => message,
            };
            let values = slots.values.borrow();
            assert_eq!(values.get("server_a").map(String::as_str), Some("stored-a"));
            assert!(!values.contains_key("server_b"));
            assert!(!values.contains_key("server_c"));
            assert!(message.contains(failing), "{message}");
            assert!(message.contains("nothing was imported"), "{message}");
            assert!(!message.contains("file-"), "{message}");
        }
    }

    /// A key that cannot be put back is named in the error, without its value,
    /// and the others are still put back.
    #[test]
    fn a_failed_rollback_names_the_key_and_never_its_value() {
        let slots = FakeSlots {
            fail_write: Some("server_c"),
            fail_restore: Some("server_b"),
            ..Default::default()
        };
        let message = match apply_secret_writes(&slots, secret_writes()) {
            Ok(_) => panic!("the write of server_c must fail"),
            Err(message) => message,
        };
        assert!(message.contains("server_b"), "{message}");
        assert!(message.contains("keep the file's value"), "{message}");
        assert!(!message.contains("file-b"), "{message}");
        let values = slots.values.borrow();
        assert!(!values.contains_key("server_a"));
        assert_eq!(values.get("server_b").map(String::as_str), Some("file-b"));
    }

    /// A token refreshed while earlier keys were written is what a rollback puts
    /// back, not the value from before the import began.
    #[test]
    fn a_rollback_restores_a_value_refreshed_before_its_key_was_written() {
        let slots = FakeSlots {
            refresh_after: Some(("server_a", "server_b", "refreshed")),
            ..Default::default()
        };
        slots
            .values
            .borrow_mut()
            .insert("server_b".into(), "before-import".into());
        let result = write_secrets_and_commit(&slots, secret_writes(), true, || {
            Err::<(), _>("disk full".to_string())
        });
        assert!(result.is_err());
        let values = slots.values.borrow();
        assert_eq!(
            values.get("server_b").map(String::as_str),
            Some("refreshed")
        );
    }

    /// A list write that fails takes the secrets back, except a value another
    /// writer stored since, and the import fails with that write's error.
    #[test]
    fn a_failed_list_write_puts_the_secrets_back_and_keeps_a_newer_value() {
        let slots = FakeSlots::default();
        let result = write_secrets_and_commit(&slots, secret_writes(), true, || {
            slots
                .values
                .borrow_mut()
                .insert("server_b".into(), "newer".into());
            Err::<(), _>("disk full".to_string())
        });
        assert_eq!(result.err().as_deref(), Some("disk full"));
        let values = slots.values.borrow();
        assert!(!values.contains_key("server_a"));
        assert_eq!(values.get("server_b").map(String::as_str), Some("newer"));
        assert!(!values.contains_key("server_c"));
    }

    /// A list changed under the import asks for one more plan, with the secrets
    /// back; changed again on the last plan, it is the error.
    #[test]
    fn a_changed_list_is_planned_once_more_and_then_refused() {
        use crate::user_partitions::PROFILES_CHANGED;
        let slots = FakeSlots::default();
        let replan = write_secrets_and_commit(&slots, secret_writes(), true, || {
            Err::<(), _>(PROFILES_CHANGED.to_string())
        });
        assert!(matches!(replan, Ok(SecretCommit::Replan)));
        assert!(slots.values.borrow().is_empty());
        let last = write_secrets_and_commit(&slots, secret_writes(), false, || {
            Err::<(), _>(PROFILES_CHANGED.to_string())
        });
        assert_eq!(last.err().as_deref(), Some(PROFILES_CHANGED));
        assert!(slots.values.borrow().is_empty());
    }

    #[test]
    fn a_stored_list_keeps_the_secrets_and_a_key_left_behind_is_named() {
        let slots = FakeSlots::default();
        let done = write_secrets_and_commit(&slots, secret_writes(), true, || Ok(7));
        assert!(matches!(done, Ok(SecretCommit::Done(7))));
        assert_eq!(slots.values.borrow().len(), 3);

        let slots = FakeSlots {
            fail_restore: Some("server_a"),
            ..Default::default()
        };
        let message = write_secrets_and_commit(&slots, secret_writes(), true, || {
            Err::<(), _>("disk full".to_string())
        })
        .expect_err("the list write failed");
        assert!(message.starts_with("disk full"), "{message}");
        assert!(message.contains("server_a"), "{message}");
        assert!(!message.contains("file-a"), "{message}");
    }

    #[test]
    fn an_import_lays_overwrites_in_place_and_appends_the_rest() {
        let mut list = vec![
            json!({"id": "a", "name": "kept", "deviceOnly": 1}),
            json!({"id": "b", "name": "other"}),
        ];
        lay_import_over(
            &mut list,
            &[
                json!({"id": "a", "name": "file", "importOutcome": "overwritten"}),
                json!({"id": "c", "name": "new", "importOutcome": "added"}),
            ],
        );
        assert_eq!(list[0]["name"], "file");
        assert_eq!(list[0]["deviceOnly"], 1);
        assert_eq!(list[1]["name"], "other");
        assert_eq!(list[2], json!({"id": "c", "name": "new"}));
    }

    /// The GUI sends the mode as a lowercase string.
    #[test]
    fn modes_parse_from_lowercase() {
        for (text, mode) in [
            ("\"skip\"", ExistingProfileMode::Skip),
            ("\"overwrite\"", ExistingProfileMode::Overwrite),
            ("\"duplicate\"", ExistingProfileMode::Duplicate),
        ] {
            assert_eq!(
                serde_json::from_str::<ExistingProfileMode>(text).unwrap(),
                mode
            );
        }
    }

    #[test]
    fn delete_writes_roll_back_previous_secrets_on_commit_failure() {
        let slots = FakeSlots {
            values: RefCell::new(HashMap::from([
                ("server_keep".into(), "old-secret".into()),
                ("server_modes_keep".into(), "old-modes".into()),
            ])),
            ..Default::default()
        };
        let err = write_secrets_and_commit(
            &slots,
            vec![
                SecretWrite::delete("server_keep".into(), None),
                SecretWrite::delete("server_modes_keep".into(), None),
            ],
            false,
            || Err::<(), String>("commit failed".into()),
        )
        .unwrap_err();
        assert_eq!(err, "commit failed");
        assert_eq!(
            slots.values.borrow().get("server_keep").map(String::as_str),
            Some("old-secret")
        );
        assert_eq!(
            slots
                .values
                .borrow()
                .get("server_modes_keep")
                .map(String::as_str),
            Some("old-modes")
        );
    }

    /// A profile that keeps its Telnyx key as the user name keeps signing in
    /// after an export without credentials of itself is laid over it: the file
    /// holds only the label. A file that brings the key as its secret brings
    /// the label too.
    #[test]
    fn a_telnyx_label_never_replaces_the_stored_key() {
        let stored = json!({"id": "t", "name": "t", "host": "", "port": 443, "protocol": "s3",
            "providerId": "telnyx", "username": "KEY123", "options": {"bucket": "old"}});
        let label = "telnyx-b80026d579eb";
        let mut file = stored.clone();
        file["username"] = json!(label);
        file["options"]["bucket"] = json!("new");
        file["hasStoredCredential"] = json!(false);
        let merged = overwrite_profile(&stored, &file);
        assert_eq!(merged["username"], "KEY123");
        assert_eq!(merged["options"]["bucket"], "new");

        file["hasStoredCredential"] = json!(true);
        assert_eq!(overwrite_profile(&stored, &file)["username"], label);
    }

    #[test]
    fn same_target_shared_vectors_hold() {
        for (label, existing, incoming, expected) in same_target_shared_vectors() {
            assert_eq!(same_target(&existing, &incoming), expected, "{label}");
        }
    }

    #[test]
    fn replaced_target_drops_cached_state_while_same_target_overwrite_keeps_it() {
        use serde_json::json;
        let existing = json!({
            "id": "srv_42",
            "name": "Existing",
            "protocol": "s3",
            "host": "old.example.test",
            "port": 443,
            "username": "alice",
            "color": "#112233",
            "localInitialPath": "/home/alice/work",
            "siteTemplates": [{ "id": "st1", "name": "Ping", "line": "NOOP" }],
            "customIconUrl": "data:image/png;base64,iVBORw0KGgo=",
            "faviconUrl": "https://old.example.test/favicon.ico",
            "publicUrlBase": "https://old.example.test/share/",
            "skipDeltaEligibilityPrompt": true,
            "lastConnected": "2026-11-14T00:00:00Z",
            "lastQuota": { "used": 1024, "total": 2048, "fetched_at": "2026-11-14T00:00:00Z" },
            "lastBucketEncryption": { "enabled": true, "algorithm": "AES256" },
            "lastCompression": { "ratio": 0.5 },
            "lastConnectionError": "timeout on old endpoint",
            "deviceFingerprint": { "serial": "ABC-123" },
            "futureTargetState": "must-not-leak-to-new-target",
            "aeroCryptOverlay": { "enabled": true },
            "persistModeCredentials": true,
            "hasStoredFilenApiKey": true,
            "hasStoredCredential": true,
            "options": { "bucket": "old-bucket", "sasToken": "?sr=c&sig=old" }
        });
        let imported = json!({
            "id": "srv_42",
            "name": "Existing",
            "protocol": "webdav",
            "host": "new.example.test",
            "port": 443,
            "username": "bob",
            "hasStoredCredential": false,
            "options": { "basePath": "/dav/" }
        });

        let replaced = replace_profile_for_new_target(&existing, &imported);
        for dropped in [
            "lastQuota",
            "lastBucketEncryption",
            "lastCompression",
            "lastConnectionError",
            "deviceFingerprint",
            "faviconUrl",
            "publicUrlBase",
            "skipDeltaEligibilityPrompt",
            "lastConnected",
            "futureTargetState",
            "aeroCryptOverlay",
            "persistModeCredentials",
            "hasStoredFilenApiKey",
        ] {
            assert!(
                replaced.get(dropped).is_none(),
                "changed-target replace must drop {dropped}: {replaced}"
            );
        }
        assert_eq!(replaced["hasStoredCredential"], json!(false));
        assert_eq!(replaced["color"], json!("#112233"));
        assert_eq!(replaced["localInitialPath"], json!("/home/alice/work"));
        assert_eq!(
            replaced["siteTemplates"],
            json!([{ "id": "st1", "name": "Ping", "line": "NOOP" }])
        );
        assert_eq!(
            replaced["customIconUrl"],
            json!("data:image/png;base64,iVBORw0KGgo=")
        );
        assert_eq!(replaced["options"], json!({ "basePath": "/dav/" }));

        let same_target_imported = json!({
            "id": "srv_42",
            "name": "Existing",
            "protocol": "s3",
            "host": "old.example.test",
            "port": 443,
            "username": "alice",
            "options": {}
        });
        let kept = overwrite_profile(&existing, &same_target_imported);
        for field in [
            "lastQuota",
            "lastBucketEncryption",
            "lastCompression",
            "lastConnectionError",
            "deviceFingerprint",
            "faviconUrl",
            "publicUrlBase",
            "skipDeltaEligibilityPrompt",
            "lastConnected",
            "customIconUrl",
        ] {
            assert_eq!(
                kept.get(field),
                existing.get(field),
                "same-target overwrite must keep {field}"
            );
        }
    }
}
