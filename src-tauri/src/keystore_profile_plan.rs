// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Per-profile plan for a keystore import: what the backup would change in
//! the server profile list, and what the list and its secrets become once the
//! user has accepted, rejected or kept both versions of each change (#347).
//!
//! Everything here is pure: the lists and the secret values come in, the final
//! list and the secret writes go out. Reading the vault, the partition
//! database and the backup, and writing the result, stay in `keystore_export`.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

/// Fields that change on every connection. A profile that differs only here
/// is not a change worth a decision, and the local copy (the more recent one
/// on this machine) is kept.
const VOLATILE_FIELDS: &[&str] = &[
    "lastConnected",
    "lastQuota",
    "lastQuotaStatus",
    "lastBucketEncryption",
    "lastConnectionError",
];

/// Fields whose values are shown in the preview. Everything else is listed by
/// name only: icons are large data URLs, and `options` can carry anything a
/// provider stores, so its values never leave the backend.
const SHOWN_FIELDS: &[&str] = &[
    "name",
    "host",
    "port",
    "username",
    "protocol",
    "providerId",
    "initialPath",
    "localInitialPath",
    "color",
    "publicUrlBase",
];

/// Where the backup's profile list comes from.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProfileListSource {
    /// The backup's `user_partitions.db`, which the import restores whole.
    Partition,
    /// The backup's `config_server_profiles` vault blob.
    Vault,
    /// The import does not touch the profile list.
    None,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProfileChangeKind {
    /// Only in the backup.
    Added,
    /// Only on this machine, and the import replaces the list.
    Removed,
    /// On both sides, with different fields or credentials.
    Changed,
}

/// What to do with one change. `Accept` is the backup's side (add, remove,
/// take the backup version); `Reject` keeps this machine's side; `Both` keeps
/// the local profile and adds the backup version as a copy with a new id.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProfileDecision {
    Accept,
    Reject,
    Both,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileFieldChange {
    pub field: String,
    /// Values are filled only for [`SHOWN_FIELDS`]; `hidden` marks the rest.
    pub local: Option<String>,
    pub backup: Option<String>,
    pub hidden: bool,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileChange {
    pub id: String,
    pub kind: ProfileChangeKind,
    pub local_name: Option<String>,
    pub backup_name: Option<String>,
    pub protocol: Option<String>,
    pub host: Option<String>,
    pub fields: Vec<ProfileFieldChange>,
    /// A per-profile secret (password, token, overlay key) differs. Never the
    /// values, only the fact.
    pub credentials_differ: bool,
    /// What the import does today with no decision: the dialog starts here.
    pub default_decision: ProfileDecision,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfilePreview {
    pub source: ProfileListSource,
    /// Where this device's list was read: its partition, or the vault blob
    /// when the partition could not be read. The dialog says so in the second
    /// case, because the comparison is then against a list My Servers may not
    /// show.
    pub local_source: ProfileListSource,
    /// The import replaces the list (a restored partition, or "overwrite"),
    /// so a profile only on this machine is removed unless kept.
    pub replaces_list: bool,
    /// The backup's partition, which the import restores whole, cannot be
    /// read on this device: the comparison uses the list in the backup's
    /// vault, and the dialog says so.
    pub backup_unreadable: bool,
    pub unchanged: u32,
    pub changes: Vec<ProfileChange>,
    /// Identifies the exact state this preview describes (both lists, their
    /// secrets and the options). The import recomputes it and refuses the
    /// decisions when it differs, so a choice made on one version of a
    /// profile never lands on another with the same id.
    pub fingerprint: String,
}

/// One decision from the dialog. `copy_name` is the translated name for the
/// copy made by [`ProfileDecision::Both`].
#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDecisionInput {
    pub id: String,
    pub decision: ProfileDecision,
    #[serde(default)]
    pub copy_name: Option<String>,
}

/// The account an import writes its profile step to, chosen with the plan:
/// the active account of the partition the import restores, or of this
/// device's when it restores none. The legacy owner's private tokens are the
/// vault's too; another account's are its partition row alone
/// (`user_partitions::vault_copy_is_another_accounts`).
///
/// Two databases number their accounts each on their own, so an equal id is
/// not the same account: `identity` is the account's DEK verifier
/// (`user_partitions::account_identity`), the same in every copy of one
/// account's database and different for any other account, and two
/// receivers are equal only when it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receiver {
    pub user_id: i64,
    pub legacy_owner: bool,
    pub identity: [u8; 16],
}

/// The two lists and the secrets the plan works on.
pub struct PlanInputs {
    pub local: Vec<Value>,
    pub local_source: ProfileListSource,
    /// `None` when the import leaves the profile list alone.
    pub backup: Option<Vec<Value>>,
    pub source: ProfileListSource,
    pub replaces_list: bool,
    /// The backup carries a partition the import restores, but it cannot be
    /// read here; `backup` is then the list in the backup's vault (or empty).
    pub backup_unreadable: bool,
    /// "Skip existing": a change starts at this device's version. The name of
    /// the strategy is the user's intent, even where the restored partition
    /// would replace the list without a decision.
    pub keep_local_by_default: bool,
    /// This machine's value for every per-profile key of every id on either
    /// side, read before the import writes anything. `None` = absent.
    pub local_secrets: HashMap<String, Option<Zeroizing<String>>>,
    /// The backup's value for the same keys. Absent keys are not in the map.
    pub backup_secrets: HashMap<String, Zeroizing<String>>,
    /// The account the secrets are read for and written to; `None` on an
    /// install without accounts.
    pub receiver: Option<Receiver>,
    /// The plan is for the backup's partition, which the import restores
    /// whole: its decisions are written only once that partition is the one
    /// this device uses, never into the one it keeps when the restore fails.
    pub targets_restored_partition: bool,
    /// The vault's own value of every private token key the plan read, before
    /// the import wrote anything: what a failed step puts back in the vault
    /// when the receiver's writes leave it alone.
    pub local_vault: HashMap<String, Option<Zeroizing<String>>>,
    /// The recorded digest of each private token key's `vault_blocked_secret:`
    /// record as the plan found it, before the import wrote anything: a
    /// failed step's rollback puts the record back beside the vault value it
    /// hid, since the writes that ran lifted it.
    pub blocked_vault: HashMap<String, String>,
    /// Private token keys whose local vault value belongs to a different
    /// account identity than the receiver, which "Skip existing" leaves in
    /// the vault: once the backup's partition is published its owner has no
    /// row for them and would read that foreign token as its own, so the
    /// import deletes each while it still holds the value read here.
    pub vault_foreign_private: Vec<(String, Zeroizing<String>, Option<Zeroizing<String>>)>,
    /// The partition the import publishes has a legacy owner, the account
    /// whose private tokens fall back to the vault copy: the foreign-token
    /// sweep runs for it even when the plan's receiver, the active account,
    /// reads rows alone.
    pub legacy_owner_reads_vault: bool,
    /// The receiver's row of each key (the row that mirrors a vault value,
    /// or a private token's only copy), as the import leaves it, read when
    /// the plan was made: the restored partition's row when the import
    /// restores one, this device's otherwise. `None` = no row; a key whose row
    /// could not be read is not in the map. A decision replaces the row only
    /// while it still holds this (or the vault section's value), so a token
    /// refreshed while the import runs is kept.
    pub receiver_rows: HashMap<String, Option<Zeroizing<String>>>,
    /// The receiver is this device's own account, by its identity: its
    /// local values are its own.
    pub receiver_is_here: bool,
    /// The private token keys whose local row the receiver's own sign-in
    /// stamped (`receiver_is_here` only): a carried row keeps its stamp.
    pub local_signed_in: HashSet<String>,
    /// What bringing the backup's profiles to their safe state reset: a
    /// restore takes no relaxing option from the backup (CodeRabbit on #1524).
    pub security_reset: Vec<crate::profile_security::ProfileReset>,
}

/// A vault write the plan needs: `Some` stores the value, `None` deletes.
pub type SecretOp = (String, Option<Zeroizing<String>>);

pub fn profile_id(profile: &Value) -> Option<&str> {
    profile.get("id").and_then(Value::as_str)
}

pub fn profile_protocol(profile: &Value) -> Option<&str> {
    profile.get("protocol").and_then(Value::as_str)
}

fn string_field(profile: &Value, field: &str) -> Option<String> {
    match profile.get(field)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// Every per-profile vault key of `profile`, as `per_profile_vault_keys` lists
/// them for its protocol.
pub fn secret_keys(profile: &Value) -> Vec<String> {
    profile_id(profile)
        .map(|id| crate::per_profile_vault_keys(id, profile_protocol(profile)))
        .unwrap_or_default()
}

/// Keys of both versions of one id (a profile may have changed provider).
fn keys_for(local: Option<&Value>, backup: Option<&Value>) -> Vec<String> {
    let mut seen = HashSet::new();
    local
        .into_iter()
        .chain(backup)
        .flat_map(secret_keys)
        .filter(|k| seen.insert(k.clone()))
        .collect()
}

fn index_by_id(list: &[Value]) -> HashMap<&str, &Value> {
    list.iter()
        .filter_map(|p| profile_id(p).map(|id| (id, p)))
        .collect()
}

fn field_changes(local: &Value, backup: &Value) -> Vec<ProfileFieldChange> {
    let empty = serde_json::Map::new();
    let l = local.as_object().unwrap_or(&empty);
    let b = backup.as_object().unwrap_or(&empty);
    let mut names: Vec<&String> = l.keys().chain(b.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|f| !VOLATILE_FIELDS.contains(&f.as_str()))
        .filter(|f| l.get(*f) != b.get(*f))
        .map(|f| {
            let shown = SHOWN_FIELDS.contains(&f.as_str());
            ProfileFieldChange {
                field: f.clone(),
                local: shown.then(|| string_field(local, f)).flatten(),
                backup: shown.then(|| string_field(backup, f)).flatten(),
                hidden: !shown,
            }
        })
        .collect()
}

fn credentials_differ(inputs: &PlanInputs, keys: &[String]) -> bool {
    keys.iter().any(|k| {
        let local = inputs
            .local_secrets
            .get(k)
            .and_then(|v| v.as_ref())
            .map(|v| v.as_str());
        let backup = inputs.backup_secrets.get(k).map(|v| v.as_str());
        // A key the backup does not carry is left alone by the import.
        backup.is_some() && local != backup
    })
}

/// The per-profile diff between this machine and the backup.
pub fn preview(inputs: &PlanInputs) -> ProfilePreview {
    let Some(backup) = inputs.backup.as_deref() else {
        return ProfilePreview {
            source: ProfileListSource::None,
            local_source: inputs.local_source,
            replaces_list: false,
            backup_unreadable: inputs.backup_unreadable,
            unchanged: inputs.local.len() as u32,
            changes: Vec::new(),
            fingerprint: fingerprint(inputs),
        };
    };
    let local_by_id = index_by_id(&inputs.local);
    let backup_by_id = index_by_id(backup);
    let mut changes = Vec::new();
    let mut unchanged = 0u32;

    for b in backup {
        let Some(id) = profile_id(b) else { continue };
        let keys = keys_for(local_by_id.get(id).copied(), Some(b));
        let creds = credentials_differ(inputs, &keys);
        match local_by_id.get(id) {
            None => changes.push(ProfileChange {
                id: id.to_string(),
                kind: ProfileChangeKind::Added,
                local_name: None,
                backup_name: string_field(b, "name"),
                protocol: profile_protocol(b).map(str::to_owned),
                host: string_field(b, "host"),
                fields: Vec::new(),
                credentials_differ: creds,
                default_decision: ProfileDecision::Accept,
            }),
            Some(l) => {
                let fields = field_changes(l, b);
                if fields.is_empty() && !creds {
                    unchanged += 1;
                    continue;
                }
                changes.push(ProfileChange {
                    id: id.to_string(),
                    kind: ProfileChangeKind::Changed,
                    local_name: string_field(l, "name"),
                    backup_name: string_field(b, "name"),
                    protocol: profile_protocol(b).map(str::to_owned),
                    host: string_field(b, "host"),
                    fields,
                    credentials_differ: creds,
                    default_decision: if inputs.keep_local_by_default {
                        ProfileDecision::Reject
                    } else {
                        ProfileDecision::Accept
                    },
                });
            }
        }
    }

    for l in &inputs.local {
        let Some(id) = profile_id(l) else { continue };
        if backup_by_id.contains_key(id) {
            continue;
        }
        if !inputs.replaces_list {
            // A union keeps it, so there is nothing to decide.
            unchanged += 1;
            continue;
        }
        changes.push(ProfileChange {
            id: id.to_string(),
            kind: ProfileChangeKind::Removed,
            local_name: string_field(l, "name"),
            backup_name: None,
            protocol: profile_protocol(l).map(str::to_owned),
            host: string_field(l, "host"),
            fields: Vec::new(),
            credentials_differ: false,
            default_decision: if inputs.keep_local_by_default {
                ProfileDecision::Reject
            } else {
                ProfileDecision::Accept
            },
        });
    }

    ProfilePreview {
        source: inputs.source,
        local_source: inputs.local_source,
        replaces_list: inputs.replaces_list,
        backup_unreadable: inputs.backup_unreadable,
        unchanged,
        changes,
        fingerprint: fingerprint(inputs),
    }
}

/// The final profile list, and the secret writes that go with it.
pub struct PlanOutcome {
    pub profiles: Vec<Value>,
    pub secret_ops: Vec<SecretOp>,
}

/// Put back this machine's pre-import value of every key in `keys`.
fn restore_local(inputs: &PlanInputs, keys: &[String], ops: &mut Vec<SecretOp>) {
    for k in keys {
        let value = inputs.local_secrets.get(k).and_then(|v| v.clone());
        ops.push((k.clone(), value));
    }
}

/// Write the backup's value of every key it carries. A key it does not carry
/// gets no write: the import left it as it was, and on a restored partition a
/// write of this machine's value would replace the credential the backup
/// brought with it.
fn take_backup(inputs: &PlanInputs, keys: &[String], ops: &mut Vec<SecretOp>) {
    for k in keys {
        if let Some(v) = inputs.backup_secrets.get(k) {
            ops.push((k.clone(), Some(v.clone())));
        }
    }
}

/// The backup profile under a new id, with its secrets copied to the new
/// id's keys. `per_profile_vault_keys` lists keys in a fixed order for a given
/// protocol, so the two lists pair up index by index.
fn copy_of(
    inputs: &PlanInputs,
    backup: &Value,
    new_id: &str,
    name: String,
    ops: &mut Vec<SecretOp>,
) -> Value {
    let mut copy = backup.clone();
    if let Some(obj) = copy.as_object_mut() {
        obj.insert("id".into(), Value::String(new_id.to_string()));
        obj.insert("name".into(), Value::String(name));
    }
    let protocol = profile_protocol(backup);
    let old_id = profile_id(backup).unwrap_or_default();
    let old_keys = crate::per_profile_vault_keys(old_id, protocol);
    let new_keys = crate::per_profile_vault_keys(new_id, protocol);
    for (old, new) in old_keys.iter().zip(&new_keys) {
        if let Some(v) = inputs.backup_secrets.get(old) {
            ops.push((new.clone(), Some(v.clone())));
        }
    }
    copy
}

/// "Skip existing" over a partition the import restores whole, for this
/// device's own account other than the legacy owner: a private token it
/// signed in to after the backup lives in its row alone, which the restored
/// partition does not have, so the key the backup does not carry would be
/// lost with it. Every profile the final list keeps gets this device's value
/// of such a key back, unless a write of the key is already planned. The keys
/// are those of the version kept: a profile whose provider changed keeps no
/// token of the provider it left.
fn carry_local_private_tokens(
    inputs: &PlanInputs,
    profiles: &[Value],
    local_ids: &HashSet<String>,
    ops: &mut Vec<SecretOp>,
) {
    if !(inputs.targets_restored_partition
        && inputs.keep_local_by_default
        && inputs.receiver_is_here
        && inputs.receiver.is_some_and(|r| !r.legacy_owner))
    {
        return;
    }
    let mut planned: HashSet<String> = ops.iter().map(|(k, _)| k.clone()).collect();
    for profile in profiles {
        // Only a profile this device's version was kept for: a backup-accepted
        // profile that shares the id must not pick up this device's private
        // token, which is not the version the user chose.
        if !profile_id(profile).is_some_and(|id| local_ids.contains(id)) {
            continue;
        }
        for key in secret_keys(profile) {
            if crate::user_partitions::private_token_type(&key).is_none()
                || inputs.backup_secrets.contains_key(&key)
                || planned.contains(&key)
            {
                continue;
            }
            if let Some(Some(local)) = inputs.local_secrets.get(&key) {
                planned.insert(key.clone());
                ops.push((key, Some(local.clone())));
            }
        }
    }
}

/// Build the list the user chose, and the secret writes that make each
/// profile's credentials match the version kept.
///
/// An id with no decision gets its preview default, so a partial answer from
/// the dialog behaves like the import without decisions for the rest. The
/// order follows the list the import would have produced: the backup's when
/// it replaces the list, this machine's (with additions at the end) when it
/// merges.
/// HMAC-SHA256 over everything a decision depends on: the options, both
/// lists as serialized, and every per-profile secret on both sides. Keyed with
/// a random key that lives only in this process, so the value handed to the
/// dialog reveals nothing about the secrets, and it is only meaningful to the
/// process that produced it (a preview and its import run in the same one).
pub fn fingerprint(inputs: &PlanInputs) -> String {
    use hmac::{Hmac, Mac};
    static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    let key = KEY.get_or_init(rand::random::<[u8; 32]>);
    let mut mac =
        <Hmac<sha2::Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    // Every field is length-prefixed, so no two different states can
    // concatenate to the same bytes.
    let mut field = |bytes: &[u8]| {
        mac.update(&(bytes.len() as u64).to_le_bytes());
        mac.update(bytes);
    };
    field(
        format!(
            "{:?}|{:?}|{}|{}|{}|{:?}|{}",
            inputs.source,
            inputs.local_source,
            inputs.replaces_list,
            inputs.keep_local_by_default,
            inputs.backup_unreadable,
            inputs.receiver,
            inputs.receiver_is_here
        )
        .as_bytes(),
    );
    // Without the volatile fields: the preview ignores them, and a
    // connection made between "Review changes" and "Import" rewrites them.
    field(
        serde_json::to_string(&without_volatile(&inputs.local))
            .unwrap_or_default()
            .as_bytes(),
    );
    field(
        serde_json::to_string(&inputs.backup.as_deref().map(without_volatile))
            .unwrap_or_default()
            .as_bytes(),
    );
    let mut keys: Vec<&String> = inputs
        .local_secrets
        .keys()
        .chain(inputs.backup_secrets.keys())
        .collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        field(key.as_bytes());
        match inputs.local_secrets.get(key).and_then(|v| v.as_ref()) {
            Some(v) => field(v.as_bytes()),
            None => field(b"\0absent"),
        }
        match inputs.backup_secrets.get(key) {
            Some(v) => field(v.as_bytes()),
            None => field(b"\0absent"),
        }
    }
    hex::encode(mac.finalize().into_bytes())
}

/// `list` without the [`VOLATILE_FIELDS`], as [`fingerprint`] hashes it.
fn without_volatile(list: &[Value]) -> Vec<Value> {
    list.iter()
        .map(|p| {
            let mut p = p.clone();
            if let Some(obj) = p.as_object_mut() {
                for f in VOLATILE_FIELDS {
                    obj.remove(*f);
                }
            }
            p
        })
        .collect()
}

/// Refuse decisions that do not belong to this plan, before anything is
/// written: an id the plan does not list means the backup or this device
/// changed since the preview the user answered, and "keep both" exists only
/// for a changed profile. Either way the dialog is out of date, and applying
/// the rest would quietly do something the user did not choose.
pub fn validate(
    inputs: &PlanInputs,
    decisions: &[ProfileDecisionInput],
    previewed: &str,
) -> Result<(), String> {
    let plan = preview(inputs);
    if plan.fingerprint != previewed {
        return Err(
            "The backup or this device changed since the preview; review the changes again"
                .to_string(),
        );
    }
    let kinds: HashMap<&str, ProfileChangeKind> = plan
        .changes
        .iter()
        .map(|c| (c.id.as_str(), c.kind))
        .collect();
    for d in decisions {
        match kinds.get(d.id.as_str()) {
            None => {
                return Err(format!(
                    "Server profile {} is not among the changes this import makes; review the changes again",
                    d.id
                ))
            }
            Some(kind) if d.decision == ProfileDecision::Both && *kind != ProfileChangeKind::Changed => {
                return Err(format!(
                    "\"Keep both\" applies only to a changed profile, not to {}",
                    d.id
                ))
            }
            Some(_) => {}
        }
    }
    Ok(())
}

pub fn apply(
    inputs: &PlanInputs,
    decisions: &[ProfileDecisionInput],
    previewed: &str,
    new_id: &mut dyn FnMut() -> String,
) -> Result<PlanOutcome, String> {
    validate(inputs, decisions, previewed)?;
    let Some(backup) = inputs.backup.as_deref() else {
        return Ok(PlanOutcome {
            profiles: inputs.local.clone(),
            secret_ops: Vec::new(),
        });
    };
    let plan = preview(inputs);
    let chosen: HashMap<&str, &ProfileDecisionInput> =
        decisions.iter().map(|d| (d.id.as_str(), d)).collect();
    let change_by_id: HashMap<&str, &ProfileChange> =
        plan.changes.iter().map(|c| (c.id.as_str(), c)).collect();
    let local_by_id = index_by_id(&inputs.local);
    let backup_by_id = index_by_id(backup);

    let mut ops = Vec::new();
    // The ids whose kept version is this device's: only those may carry its
    // private tokens back into the restored partition.
    let mut local_ids = HashSet::new();
    // Resolve each id to the profiles it contributes, in place.
    let mut resolve =
        |id: &str, ops: &mut Vec<SecretOp>, local_ids: &mut HashSet<String>| -> Vec<Value> {
            let local = local_by_id.get(id).copied();
            let bak = backup_by_id.get(id).copied();
            let keys = keys_for(local, bak);
            let Some(change) = change_by_id.get(id) else {
                // Unchanged, or local-only under a merge: this machine's copy.
                if local.is_some() {
                    local_ids.insert(id.to_string());
                }
                return local.or(bak).cloned().into_iter().collect();
            };
            let input = chosen.get(id);
            let decision = input.map_or(change.default_decision, |d| d.decision);
            match (change.kind, decision) {
                (ProfileChangeKind::Added, ProfileDecision::Accept) => {
                    take_backup(inputs, &keys, ops);
                    bak.cloned().into_iter().collect()
                }
                (ProfileChangeKind::Added, _) => {
                    restore_local(inputs, &keys, ops);
                    Vec::new()
                }
                (ProfileChangeKind::Removed, ProfileDecision::Accept) => {
                    // Removing a profile in the GUI purges its secrets; an
                    // accepted removal must not leave them behind (CWE-459).
                    for k in &keys {
                        ops.push((k.clone(), None));
                    }
                    Vec::new()
                }
                (ProfileChangeKind::Removed, _) => {
                    restore_local(inputs, &keys, ops);
                    local_ids.insert(id.to_string());
                    local.cloned().into_iter().collect()
                }
                (ProfileChangeKind::Changed, ProfileDecision::Accept) => {
                    take_backup(inputs, &keys, ops);
                    bak.cloned().into_iter().collect()
                }
                (ProfileChangeKind::Changed, ProfileDecision::Reject) => {
                    restore_local(inputs, &keys, ops);
                    local_ids.insert(id.to_string());
                    local.cloned().into_iter().collect()
                }
                (ProfileChangeKind::Changed, ProfileDecision::Both) => {
                    restore_local(inputs, &keys, ops);
                    let (Some(l), Some(b)) = (local, bak) else {
                        return Vec::new();
                    };
                    local_ids.insert(id.to_string());
                    let name = input
                        .and_then(|d| d.copy_name.clone())
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| {
                            format!("{} (imported)", string_field(b, "name").unwrap_or_default())
                        });
                    let copy = copy_of(inputs, b, &new_id(), name, ops);
                    vec![l.clone(), copy]
                }
            }
        };

    let mut profiles = Vec::new();
    let mut placed = HashSet::new();
    let (first, second): (&[Value], &[Value]) = if inputs.replaces_list {
        (backup, &inputs.local)
    } else {
        (&inputs.local, backup)
    };
    for p in first.iter().chain(second) {
        let Some(id) = profile_id(p) else { continue };
        if placed.insert(id.to_string()) {
            profiles.extend(resolve(id, &mut ops, &mut local_ids));
        }
    }
    // A profile the backup adds, renames or copies onto a name this
    // machine's list holds gets the first free " (1)", " (2)", ...; this
    // machine's own profiles keep their names. The rule every profile write
    // applies (`util::profile_name`), against the list the plan was read
    // from: the partition the write lands in may already be the backup's.
    let (profiles, _) = crate::util::profile_name::unique_profile_names(&inputs.local, &profiles);
    carry_local_private_tokens(inputs, &profiles, &local_ids, &mut ops);

    Ok(PlanOutcome {
        profiles,
        secret_ops: ops,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn secrets(pairs: &[(&str, &str)]) -> HashMap<String, Zeroizing<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), Zeroizing::new(v.to_string())))
            .collect()
    }

    fn local_secrets(pairs: &[(&str, &str)]) -> HashMap<String, Option<Zeroizing<String>>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), Some(Zeroizing::new(v.to_string()))))
            .collect()
    }

    /// This machine: A (unchanged), B (renamed in the backup, other password),
    /// C (only here). Backup: A, B', D (only in the backup).
    fn inputs(replaces_list: bool) -> PlanInputs {
        PlanInputs {
            local: vec![
                json!({"id": "srv_a", "name": "Alpha", "host": "a.example", "protocol": "sftp", "lastConnected": "2026-09-20"}),
                json!({"id": "srv_b", "name": "Beta", "host": "b.example", "protocol": "sftp", "color": "#f00"}),
                json!({"id": "srv_c", "name": "Gamma", "host": "c.example", "protocol": "ftp"}),
            ],
            backup: Some(vec![
                json!({"id": "srv_a", "name": "Alpha", "host": "a.example", "protocol": "sftp", "lastConnected": "2026-01-01"}),
                json!({"id": "srv_b", "name": "Beta NAS", "host": "b.example", "protocol": "sftp", "options": {"x": 1}}),
                json!({"id": "srv_d", "name": "Delta", "host": "d.example", "protocol": "sftp"}),
            ]),
            local_source: ProfileListSource::Partition,
            source: if replaces_list {
                ProfileListSource::Partition
            } else {
                ProfileListSource::Vault
            },
            replaces_list,
            backup_unreadable: false,
            // Overwrite over a partition, "skip existing" over a vault blob:
            // the two combinations the import had before the preview.
            keep_local_by_default: !replaces_list,
            local_secrets: local_secrets(&[
                ("server_srv_a", "pw-a"),
                ("server_srv_b", "pw-b-local"),
                ("server_srv_c", "pw-c"),
            ]),
            backup_secrets: secrets(&[
                ("server_srv_a", "pw-a"),
                ("server_srv_b", "pw-b-backup"),
                ("server_srv_d", "pw-d"),
            ]),
            receiver: None,
            targets_restored_partition: false,
            local_vault: HashMap::new(),
            blocked_vault: HashMap::new(),
            vault_foreign_private: Vec::new(),
            legacy_owner_reads_vault: false,
            receiver_rows: HashMap::new(),
            receiver_is_here: false,
            local_signed_in: HashSet::new(),
            security_reset: Vec::new(),
        }
    }

    fn fp(inputs: &PlanInputs) -> String {
        preview(inputs).fingerprint
    }

    /// A decision is bound to the state the user reviewed: the same id and
    /// kind with different content, or a different secret, is refused.
    #[test]
    fn decisions_are_bound_to_the_previewed_state() {
        let reviewed = fp(&inputs(true));
        let keep = [ProfileDecisionInput {
            id: "srv_b".into(),
            decision: ProfileDecision::Reject,
            copy_name: None,
        }];
        assert!(validate(&inputs(true), &keep, &reviewed).is_ok());

        let mut renamed = inputs(true);
        renamed.backup.as_mut().unwrap()[1]["name"] = serde_json::json!("Beta NAS 2");
        let err = validate(&renamed, &keep, &reviewed).unwrap_err();
        assert!(err.contains("changed since the preview"), "{err}");

        let mut new_password = inputs(true);
        new_password
            .backup_secrets
            .insert("server_srv_b".into(), Zeroizing::new("pw-b-other".into()));
        assert!(validate(&new_password, &keep, &reviewed).is_err());
        // The value handed out is not a plain hash of the inputs.
        assert!(!reviewed.contains("pw-b"));
        assert_eq!(reviewed.len(), 64);
    }

    /// L11 (4.2.1 review): a connection made between "Review changes" and
    /// "Import" rewrites only the fields the preview ignores; the decisions
    /// still apply, and the list keeps the newer values.
    #[test]
    fn a_connection_after_the_preview_keeps_the_decisions_valid() {
        let reviewed = fp(&inputs(true));
        let keep = [ProfileDecisionInput {
            id: "srv_b".into(),
            decision: ProfileDecision::Reject,
            copy_name: None,
        }];
        let mut connected = inputs(true);
        connected.local[0]["lastConnected"] = json!("2026-09-29T10:00:00Z");
        connected.local[1]["lastQuota"] = json!({"used": 10, "total": 100});
        assert!(
            validate(&connected, &keep, &reviewed).is_ok(),
            "a background connect invalidated the reviewed decisions"
        );
        let out = apply(&connected, &keep, &reviewed, &mut || unreachable!()).unwrap();
        assert_eq!(out.profiles[0]["lastConnected"], "2026-09-29T10:00:00Z");
        assert_eq!(out.profiles[1]["lastQuota"]["used"], 10);
    }

    /// A connection in the background writes `field` between the preview and
    /// the import: the reviewed decisions still apply, the newer value stays,
    /// and the field alone is no change to review.
    fn a_background_write_keeps_the_decisions_valid(field: &str, value: Value) {
        let reviewed = fp(&inputs(true));
        let keep = [ProfileDecisionInput {
            id: "srv_b".into(),
            decision: ProfileDecision::Reject,
            copy_name: None,
        }];
        let mut connected = inputs(true);
        connected.local[1][field] = value.clone();
        assert!(
            validate(&connected, &keep, &reviewed).is_ok(),
            "{field}: a background connect invalidated the reviewed decisions"
        );
        let out = apply(&connected, &keep, &reviewed, &mut || unreachable!()).unwrap();
        assert_eq!(out.profiles[1][field], value);
        let before = json!({"id": "srv_x"});
        let after = json!({"id": "srv_x", field: value});
        assert!(field_changes(&after, &before).is_empty(), "{field}");
    }

    #[test]
    fn a_quota_answer_after_the_preview_keeps_the_decisions_valid() {
        a_background_write_keeps_the_decisions_valid(
            "lastQuotaStatus",
            json!({"state": "unsupported"}),
        );
    }

    #[test]
    fn a_bucket_encryption_read_after_the_preview_keeps_the_decisions_valid() {
        a_background_write_keeps_the_decisions_valid(
            "lastBucketEncryption",
            json!({"state": "on"}),
        );
    }

    #[test]
    fn a_failed_connect_after_the_preview_keeps_the_decisions_valid() {
        a_background_write_keeps_the_decisions_valid(
            "lastConnectionError",
            json!({"message": "timeout"}),
        );
    }

    fn ids(list: &[Value]) -> Vec<&str> {
        list.iter().filter_map(profile_id).collect()
    }

    fn op<'a>(ops: &'a [SecretOp], key: &str) -> Option<Option<&'a str>> {
        ops.iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_ref().map(|v| v.as_str()))
    }

    #[test]
    fn preview_lists_added_changed_and_removed_with_their_fields() {
        let plan = preview(&inputs(true));
        assert_eq!(plan.unchanged, 1, "srv_a differs only in lastConnected");
        let kinds: Vec<(&str, ProfileChangeKind)> = plan
            .changes
            .iter()
            .map(|c| (c.id.as_str(), c.kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("srv_b", ProfileChangeKind::Changed),
                ("srv_d", ProfileChangeKind::Added),
                ("srv_c", ProfileChangeKind::Removed),
            ]
        );
        let b = &plan.changes[0];
        assert!(b.credentials_differ);
        let fields: Vec<&str> = b.fields.iter().map(|f| f.field.as_str()).collect();
        assert_eq!(fields, vec!["color", "name", "options"]);
        let name = b.fields.iter().find(|f| f.field == "name").unwrap();
        assert_eq!(name.local.as_deref(), Some("Beta"));
        assert_eq!(name.backup.as_deref(), Some("Beta NAS"));
        let options = b.fields.iter().find(|f| f.field == "options").unwrap();
        assert!(options.hidden && options.local.is_none() && options.backup.is_none());
    }

    #[test]
    fn a_merge_keeps_local_only_profiles_out_of_the_decisions() {
        let plan = preview(&inputs(false));
        assert!(plan
            .changes
            .iter()
            .all(|c| c.kind != ProfileChangeKind::Removed));
        let b = plan.changes.iter().find(|c| c.id == "srv_b").unwrap();
        assert_eq!(b.default_decision, ProfileDecision::Reject);
    }

    /// With no decisions the outcome is the list the import makes today: the
    /// backup's when it replaces, the union when it merges.
    #[test]
    fn defaults_reproduce_the_import_without_decisions() {
        let mut next = || "srv_new".to_string();
        let replaced = apply(&inputs(true), &[], &fp(&inputs(true)), &mut next).unwrap();
        assert_eq!(ids(&replaced.profiles), vec!["srv_a", "srv_b", "srv_d"]);
        assert_eq!(replaced.profiles[1]["name"], "Beta NAS");
        assert_eq!(
            op(&replaced.secret_ops, "server_srv_b"),
            Some(Some("pw-b-backup"))
        );

        let merged = apply(&inputs(false), &[], &fp(&inputs(false)), &mut next).unwrap();
        assert_eq!(
            ids(&merged.profiles),
            vec!["srv_a", "srv_b", "srv_c", "srv_d"]
        );
        assert_eq!(merged.profiles[1]["name"], "Beta");
        assert_eq!(
            op(&merged.secret_ops, "server_srv_b"),
            Some(Some("pw-b-local"))
        );
    }

    #[test]
    fn an_accepted_removal_purges_the_profile_secrets() {
        let out = apply(&inputs(true), &[], &fp(&inputs(true)), &mut || {
            "srv_new".to_string()
        })
        .unwrap();
        assert!(!ids(&out.profiles).contains(&"srv_c"));
        assert_eq!(op(&out.secret_ops, "server_srv_c"), Some(None));
    }

    #[test]
    fn rejecting_restores_this_machine_and_drops_additions() {
        let decisions = [
            ProfileDecisionInput {
                id: "srv_b".into(),
                decision: ProfileDecision::Reject,
                copy_name: None,
            },
            ProfileDecisionInput {
                id: "srv_c".into(),
                decision: ProfileDecision::Reject,
                copy_name: None,
            },
            ProfileDecisionInput {
                id: "srv_d".into(),
                decision: ProfileDecision::Reject,
                copy_name: None,
            },
        ];
        let out = apply(&inputs(true), &decisions, &fp(&inputs(true)), &mut || {
            "srv_new".to_string()
        })
        .unwrap();
        assert_eq!(ids(&out.profiles), vec!["srv_a", "srv_b", "srv_c"]);
        assert_eq!(out.profiles[1]["name"], "Beta");
        assert_eq!(out.profiles[1]["color"], "#f00");
        assert_eq!(
            op(&out.secret_ops, "server_srv_b"),
            Some(Some("pw-b-local"))
        );
        assert_eq!(op(&out.secret_ops, "server_srv_c"), Some(Some("pw-c")));
        // The rejected addition leaves nothing behind in the vault.
        assert_eq!(op(&out.secret_ops, "server_srv_d"), Some(None));
    }

    /// A profile named by the backup (added, or kept as a copy) whose name a
    /// profile of this machine has gets the first free " (1)", as every import
    /// does; this machine's profiles keep theirs.
    #[test]
    fn a_backup_profile_with_a_taken_name_gets_the_next_free_number() {
        let mut taken = inputs(false);
        taken.backup.as_mut().unwrap()[2]["name"] = json!("gamma");
        let decisions = [ProfileDecisionInput {
            id: "srv_b".into(),
            decision: ProfileDecision::Both,
            copy_name: Some("Beta".into()),
        }];
        let out = apply(&taken, &decisions, &fp(&taken), &mut || {
            "srv_copy".to_string()
        })
        .unwrap();
        assert_eq!(
            ids(&out.profiles),
            vec!["srv_a", "srv_b", "srv_copy", "srv_c", "srv_d"]
        );
        let name = |id: &str| {
            out.profiles
                .iter()
                .find(|p| profile_id(p) == Some(id))
                .map(|p| p["name"].clone())
        };
        assert_eq!(name("srv_b"), Some(json!("Beta")));
        assert_eq!(name("srv_copy"), Some(json!("Beta (1)")));
        assert_eq!(name("srv_c"), Some(json!("Gamma")));
        assert_eq!(name("srv_d"), Some(json!("gamma (1)")));
    }

    #[test]
    fn keeping_both_adds_the_backup_as_a_copy_with_its_own_secrets() {
        let decisions = [ProfileDecisionInput {
            id: "srv_b".into(),
            decision: ProfileDecision::Both,
            copy_name: Some("Beta NAS (backup)".into()),
        }];
        let out = apply(&inputs(true), &decisions, &fp(&inputs(true)), &mut || {
            "srv_copy".to_string()
        })
        .unwrap();
        assert_eq!(
            ids(&out.profiles),
            vec!["srv_a", "srv_b", "srv_copy", "srv_d"]
        );
        assert_eq!(out.profiles[1]["name"], "Beta");
        assert_eq!(out.profiles[2]["name"], "Beta NAS (backup)");
        assert_eq!(out.profiles[2]["options"], json!({"x": 1}));
        assert_eq!(
            op(&out.secret_ops, "server_srv_b"),
            Some(Some("pw-b-local"))
        );
        assert_eq!(
            op(&out.secret_ops, "server_srv_copy"),
            Some(Some("pw-b-backup"))
        );
    }

    /// A decision the plan cannot honour is refused, never downgraded.
    #[test]
    fn decisions_outside_the_plan_are_refused() {
        let both_on_added = [ProfileDecisionInput {
            id: "srv_d".into(),
            decision: ProfileDecision::Both,
            copy_name: None,
        }];
        let err = apply(
            &inputs(true),
            &both_on_added,
            &fp(&inputs(true)),
            &mut || "srv_copy".to_string(),
        )
        .err()
        .expect("keep both on an added profile");
        assert!(err.contains("Keep both"), "{err}");

        let unknown = [ProfileDecisionInput {
            id: "srv_gone".into(),
            decision: ProfileDecision::Accept,
            copy_name: None,
        }];
        let err = validate(&inputs(true), &unknown, &fp(&inputs(true))).unwrap_err();
        assert!(err.contains("srv_gone"), "{err}");
        // An unchanged profile is not a change either.
        let unchanged = [ProfileDecisionInput {
            id: "srv_a".into(),
            decision: ProfileDecision::Accept,
            copy_name: None,
        }];
        assert!(validate(&inputs(true), &unchanged, &fp(&inputs(true))).is_err());
    }

    /// "Skip existing" keeps this device's side by default even where the
    /// restored partition replaces the list.
    #[test]
    fn skip_existing_defaults_to_this_device_over_a_partition() {
        let mut i = inputs(true);
        i.keep_local_by_default = true;
        let plan = preview(&i);
        for c in &plan.changes {
            let expected = match c.kind {
                ProfileChangeKind::Added => ProfileDecision::Accept,
                _ => ProfileDecision::Reject,
            };
            assert_eq!(c.default_decision, expected, "{}", c.id);
        }
        let out = apply(&i, &[], &fp(&i), &mut || unreachable!()).unwrap();
        assert_eq!(ids(&out.profiles), vec!["srv_a", "srv_b", "srv_d", "srv_c"]);
        assert_eq!(out.profiles[1]["name"], "Beta");
    }

    /// "Skip existing" over a restored partition, a profile that moved from
    /// Dropbox to SFTP, the change accepted: the carry of this device's
    /// private tokens follows the version kept, so the Dropbox token the SFTP
    /// profile no longer uses is not written into the restored partition.
    /// Kept from this device instead, the Dropbox profile gets it back.
    #[test]
    fn a_carry_takes_only_the_keys_of_the_version_kept() {
        let carried = |decision: ProfileDecision| {
            let mut i = inputs(true);
            i.local = vec![
                json!({"id": "srv_box", "name": "Box", "protocol": "dropbox", "host": "", "port": 0}),
            ];
            i.backup = Some(vec![
                json!({"id": "srv_box", "name": "Box", "protocol": "sftp", "host": "b.example", "port": 22}),
            ]);
            i.keep_local_by_default = true;
            i.targets_restored_partition = true;
            i.receiver_is_here = true;
            i.receiver = Some(Receiver {
                user_id: 2,
                legacy_owner: false,
                identity: [7; 16],
            });
            i.local_secrets = local_secrets(&[("oauth_dropbox_srv_box", "local-dropbox-token")]);
            i.backup_secrets = secrets(&[("server_srv_box", "pw-sftp")]);
            let decisions = [ProfileDecisionInput {
                id: "srv_box".into(),
                decision,
                copy_name: None,
            }];
            let out = apply(&i, &decisions, &fp(&i), &mut || unreachable!()).unwrap();
            op(&out.secret_ops, "oauth_dropbox_srv_box").map(|v| v.map(str::to_string))
        };
        assert_eq!(
            carried(ProfileDecision::Accept),
            None,
            "the SFTP version kept gets no Dropbox token"
        );
        assert_eq!(
            carried(ProfileDecision::Reject),
            Some(Some("local-dropbox-token".to_string()))
        );
    }

    /// CodeRabbit 4661188761: a backup profile accepted over this device's
    /// own, same id and same provider but another account, is not this
    /// device's version: the carry must not hand it this device's private
    /// token, which would sign the kept profile in to the previous account.
    /// Rejecting the replacement keeps this device's profile and its token.
    /// An accepted backup-only addition carries nothing either.
    #[test]
    fn an_accepted_replacement_of_the_same_id_carries_no_local_token() {
        let dropbox = |id: &str, user: &str| json!({"id": id, "name": "Box", "protocol": "dropbox", "host": "", "port": 0, "username": user});
        let carried = |decision: ProfileDecision, added_decision: ProfileDecision| {
            let mut i = inputs(true);
            i.local = vec![dropbox("srv_box", "alice")];
            i.backup = Some(vec![dropbox("srv_box", "bob"), dropbox("srv_new", "carol")]);
            i.keep_local_by_default = true;
            i.targets_restored_partition = true;
            i.receiver_is_here = true;
            i.receiver = Some(Receiver {
                user_id: 2,
                legacy_owner: false,
                identity: [7; 16],
            });
            i.local_secrets = local_secrets(&[
                ("oauth_dropbox_srv_box", "alice-token"),
                ("oauth_dropbox_srv_new", "carol-token"),
            ]);
            i.backup_secrets = secrets(&[]);
            let decisions = [
                ProfileDecisionInput {
                    id: "srv_box".into(),
                    decision,
                    copy_name: None,
                },
                ProfileDecisionInput {
                    id: "srv_new".into(),
                    decision: added_decision,
                    copy_name: None,
                },
            ];
            let out = apply(&i, &decisions, &fp(&i), &mut || unreachable!()).unwrap();
            (
                op(&out.secret_ops, "oauth_dropbox_srv_box").map(|v| v.map(str::to_string)),
                op(&out.secret_ops, "oauth_dropbox_srv_new").map(|v| v.map(str::to_string)),
                ids(&out.profiles)
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            )
        };
        let (box_op, new_op, profiles) = carried(ProfileDecision::Accept, ProfileDecision::Accept);
        assert_eq!(
            box_op, None,
            "the accepted backup profile gets no local Dropbox token"
        );
        assert_eq!(
            new_op, None,
            "the accepted backup-only addition gets no local token either"
        );
        assert!(
            profiles.iter().any(|id| id == "srv_new"),
            "the accepted addition stays in the output list"
        );
        let (box_op, new_op, profiles) = carried(ProfileDecision::Reject, ProfileDecision::Reject);
        assert_eq!(
            box_op,
            Some(Some("alice-token".to_string())),
            "the kept local profile keeps its token"
        );
        assert_eq!(
            new_op,
            Some(Some("carol-token".to_string())),
            "the rejected addition restores this device's orphaned secret"
        );
        assert!(
            !profiles.iter().any(|id| id == "srv_new"),
            "the rejected addition leaves the output list"
        );
    }

    #[test]
    fn nothing_to_plan_when_the_import_leaves_the_list_alone() {
        let mut i = inputs(true);
        i.backup = None;
        assert_eq!(preview(&i).source, ProfileListSource::None);
        let out = apply(&i, &[], &fp(&i), &mut || unreachable!()).unwrap();
        assert_eq!(ids(&out.profiles), vec!["srv_a", "srv_b", "srv_c"]);
        assert!(out.secret_ops.is_empty());
    }
}
