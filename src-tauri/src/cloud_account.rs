// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Which account an AeroCloud entry (the configuration or a folder pair)
//! belongs to.
//!
//! The files are one per computer while saved profiles are one list per
//! account, so an entry names a profile that another account may not have, or
//! may have as another server under the same name. An entry records its
//! account, and syncs only while that account is the active one. An entry
//! saved before accounts were recorded takes its account only where there is
//! one answer; otherwise it waits until the user resumes it.

use std::collections::HashSet;

use rusqlite::Connection;
use sha2::Digest;
use zeroize::Zeroizing;

use crate::cloud_config::{self, CloudConfig};
use crate::cloud_pairs::{self, CloudPairsConfig, CloudPathPair};
use crate::cloud_service::CloudService;
use crate::credential_store::{off_async_worker, CredentialStore};
use crate::user_partitions::{self, ACCOUNT_CHANGED, LEGACY_ONLY_ACCOUNT};

/// Refusal of a sync, or of a resume, by an account the entry is not of.
pub const ANOTHER_ACCOUNT: &str =
    "This sync belongs to another account. Switch to that account to run it.";

/// Refusal of a sync, a resume or a pair turned on, whose account cannot be
/// told. The CLI names its own commands instead ([`cli_text`]).
pub const UNCONFIRMED: &str = "AeroCloud could not confirm which account this pair belongs to. \
     Turn the pair off and on again, or choose its server again, from the account that owns it.";

/// Refusal of a mount saved by an account that is not the active one.
pub const MOUNT_OF_ANOTHER_ACCOUNT: &str = "This mount belongs to another account. \
     Switch to that account to start it, or create the mount again in this one.";

/// Refusal of a delete of a mount saved by an account that is not the active
/// one.
pub const DELETE_OF_ANOTHER_ACCOUNT: &str =
    "This mount belongs to another account. Switch to that account to delete it.";

/// Refusal of a pair turned on that is not the one whose account was
/// confirmed any more.
const PAIR_CHANGED: &str =
    "This pair changed while its account was being confirmed. Turn it on again.";

/// `error` with the way out of [`UNCONFIRMED`] as the CLI offers it.
pub fn cli_text(error: &str) -> String {
    error.replace(
        UNCONFIRMED,
        "AeroCloud could not confirm which account this pair belongs to. Run \
         `aeroftp aerocloud pair disable <id>` and then `aeroftp aerocloud pair enable <id>`, or \
         `aeroftp aerocloud set --profile <name>` when there are no pairs, from the account that \
         owns it.",
    )
}

/// The account an entry belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    /// The computer has no accounts: there is one profile list.
    NoAccounts,
    Account(String),
    /// Not one answer, or an account that no longer exists.
    Unknown,
}

/// What the active account may do with an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    Active,
    AnotherAccount,
    Unknown,
}

/// What the files record of account `user`: a digest of its identity, which
/// is the same in every copy of its database, unlike the row id, and is read
/// without unlocking anything.
fn account_key(conn: &Connection, user: i64) -> Result<String, String> {
    let mut digest = sha2::Sha256::new();
    digest.update(b"aerocloud-account");
    digest.update(user_partitions::account_identity(conn, user)?);
    Ok(format!("{:x}", digest.finalize()))
}

/// The key of the account a connection for `user` reads from (`None`: no
/// account is active, the legacy owner); `None` while there are no accounts.
fn active_key(conn: &Connection, user: Option<i64>) -> Result<Option<String>, String> {
    match user_partitions::captured_list_owner(user.unwrap_or(LEGACY_ONLY_ACCOUNT))? {
        LEGACY_ONLY_ACCOUNT => Ok(None),
        id => account_key(conn, id).map(Some),
    }
}

fn active_user(conn: &Connection) -> Result<Option<i64>, String> {
    user_partitions::active_user_id(conn)
}

fn profile_reference(config: &CloudConfig) -> Option<&str> {
    config
        .server_profile_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// The account `config` belongs to: the one it records, else the only
/// possible one. Which accounts hold a profile id is read for locked accounts
/// too; the names of a locked account are not, so a name is one answer only
/// when every account that has profiles could be read.
fn owner_of(
    conn: &Connection,
    store: Option<&CredentialStore>,
    config: &CloudConfig,
) -> Result<Owner, String> {
    let accounts: Vec<i64> = user_partitions::list_users(conn)?
        .into_iter()
        .map(|user| user.id)
        .collect();
    if accounts.is_empty() {
        return Ok(Owner::NoAccounts);
    }
    if let Some(recorded) = &config.account {
        for id in &accounts {
            if account_key(conn, *id)? == *recorded {
                return Ok(Owner::Account(recorded.clone()));
            }
        }
        return Ok(Owner::Unknown);
    }
    let only = |ids: &[i64]| match ids {
        [id] => account_key(conn, *id).map(Owner::Account),
        _ => Ok(Owner::Unknown),
    };
    if accounts.len() == 1 {
        return only(&accounts);
    }
    let Some(store) = store else {
        return Ok(Owner::Unknown);
    };
    let root_key = Zeroizing::new(store.derive_user_partition_wrapping_key());
    if let Some(id) = profile_reference(config) {
        return only(&user_partitions::accounts_with_profile(
            conn, &root_key, id,
        )?);
    }
    // The name may be an id stored without the vault (`select_aerocloud_profile`).
    let mut holders =
        user_partitions::accounts_with_profile(conn, &root_key, &config.server_profile)?;
    for id in accounts {
        match user_partitions::list_server_profiles_for(conn, &root_key, id) {
            Ok(profiles) => {
                let named = crate::crypt_overlay_provider::select_aerocloud_profile(
                    &profiles,
                    None,
                    &config.server_profile,
                )
                .is_some();
                if named && !holders.contains(&id) {
                    holders.push(id);
                }
            }
            Err(_) if user_partitions::has_server_profiles(conn, id)? => {
                return Ok(Owner::Unknown);
            }
            Err(_) => {}
        }
    }
    if holders.is_empty() {
        // No saved profile: the entry can only connect with the shared
        // credentials of that name, which only the legacy owner reads.
        let shared = store.get(&format!("server_{}", config.server_profile));
        return Ok(match active_key(conn, None)? {
            Some(key) if shared.is_ok() => Owner::Account(key),
            _ => Owner::Unknown,
        });
    }
    only(&holders)
}

/// What the account `user` (`None`: no account is active) may do with `config`.
pub(crate) fn standing(
    store: Option<&CredentialStore>,
    config: &CloudConfig,
    user: Option<i64>,
) -> Result<Standing, String> {
    standing_in(&user_partitions::open_or_init_cli()?, store, config, user)
}

fn standing_in(
    conn: &Connection,
    store: Option<&CredentialStore>,
    config: &CloudConfig,
    user: Option<i64>,
) -> Result<Standing, String> {
    Ok(match owner_of(conn, store, config)? {
        Owner::NoAccounts => Standing::Active,
        Owner::Unknown => Standing::Unknown,
        Owner::Account(owner) if active_key(conn, user)? == Some(owner.clone()) => Standing::Active,
        Owner::Account(_) => Standing::AnotherAccount,
    })
}

/// Refuse `config` unless it belongs to the account `user`.
pub(crate) fn refuse_another_account(
    store: Option<&CredentialStore>,
    config: &CloudConfig,
    user: Option<i64>,
) -> Result<(), String> {
    match standing(store, config, user)? {
        Standing::Active => Ok(()),
        Standing::AnotherAccount => Err(ANOTHER_ACCOUNT.to_string()),
        Standing::Unknown => Err(UNCONFIRMED.to_string()),
    }
}

/// Why `config` is not of the active account, in the words of the CLI, as far
/// as it can be told with the vault closed: of an entry that records its account
/// always. `None` if it is of that account; an error where the accounts cannot
/// be read, which says nothing of whose it is.
pub fn why_inactive(config: &CloudConfig) -> Result<Option<String>, String> {
    let user = active_user(&user_partitions::open_or_init_cli()?)?;
    Ok(match standing(None, config, user)? {
        Standing::Active => None,
        Standing::AnotherAccount => Some(ANOTHER_ACCOUNT.to_string()),
        Standing::Unknown => Some(cli_text(UNCONFIRMED)),
    })
}

/// Whether `config`, which names a server of the account `user`, is of that
/// account. One of no account that can be told is refused, not answered.
pub(crate) fn is_of(
    store: &CredentialStore,
    config: &CloudConfig,
    user: Option<i64>,
) -> Result<bool, String> {
    if config.account.is_some() {
        return reads_for(config.account.as_deref(), user);
    }
    match standing(Some(store), config, user)? {
        Standing::Active => Ok(true),
        Standing::AnotherAccount => Ok(false),
        Standing::Unknown => Err(UNCONFIRMED.to_string()),
    }
}

/// Whether a list read for `reads` (`None`: the active account) may resolve
/// an entry that records `recorded`. An entry that records none is not
/// answered for here: the connection is ([`refuse_another_account`]).
pub(crate) fn reads_for(recorded: Option<&str>, reads: Option<i64>) -> Result<bool, String> {
    let Some(recorded) = recorded else {
        return Ok(true);
    };
    let conn = user_partitions::open_or_init_cli()?;
    let reads = match reads {
        Some(user) => Some(user),
        None => active_user(&conn)?,
    };
    Ok(active_key(&conn, reads)?.is_none_or(|key| key == recorded))
}

/// What a mount records as its account: the active one; `None` while the
/// computer has no accounts.
pub(crate) fn active_account() -> Result<Option<String>, String> {
    let conn = user_partitions::open_or_init_cli()?;
    active_key(&conn, active_user(&conn)?)
}

/// Refuse a mount that records an account which is not `reads` (`None`: the
/// active one), whose list its profile is looked up in: the name is another
/// server there, or none.
pub fn refuse_mount_of_another_account(
    recorded: Option<&str>,
    reads: Option<i64>,
) -> Result<(), String> {
    if reads_for(recorded, reads)? {
        Ok(())
    } else {
        Err(MOUNT_OF_ANOTHER_ACCOUNT.to_string())
    }
}

/// Refuse the delete of a mount that records another account, unless that
/// account no longer exists: no one else could delete it.
pub(crate) fn refuse_delete_of_another_account(recorded: Option<&str>) -> Result<(), String> {
    if reads_for(recorded, None)? {
        return Ok(());
    }
    let conn = user_partitions::open_or_init_cli()?;
    for user in user_partitions::list_users(&conn)? {
        if recorded == Some(account_key(&conn, user.id)?.as_str()) {
            return Err(DELETE_OF_ANOTHER_ACCOUNT.to_string());
        }
    }
    Ok(())
}

/// Whether two entries record different accounts.
pub(crate) fn differ(one: Option<&str>, other: Option<&str>) -> bool {
    matches!((one, other), (Some(one), Some(other)) if one != other)
}

/// Whether `config` waits for an account: it belongs to one that is not
/// active, or to none that can be told. An account state that cannot be read
/// waits too.
pub(crate) fn waits(store: &CredentialStore, config: &CloudConfig) -> bool {
    waits_as(store, config) != Standing::Active
}

fn waits_as(store: &CredentialStore, config: &CloudConfig) -> Standing {
    user_partitions::open_or_init_cli()
        .and_then(|conn| standing_in(&conn, Some(store), config, active_user(&conn)?))
        .unwrap_or_else(|e| {
            tracing::warn!("AeroCloud: the account of a folder could not be read: {e}");
            Standing::Unknown
        })
}

/// Whether the computer has more than one account, so an entry may start or
/// stop waiting at any time.
pub(crate) fn several_accounts() -> bool {
    user_partitions::open_or_init_cli()
        .and_then(|conn| user_partitions::list_users(&conn))
        .is_ok_and(|users| users.len() > 1)
}

/// The account an event about `config` is for, as the window names accounts
/// (`null` for none). `-1`, which no account has, once the account that
/// `config` belongs to is no longer the active one, or cannot be told.
pub(crate) fn told_to(config: &CloudConfig) -> serde_json::Value {
    let account = user_partitions::open_or_init_cli().and_then(|conn| {
        let user = active_user(&conn)?;
        let store = CredentialStore::from_cache();
        Ok((standing_in(&conn, store.as_ref(), config, user)? == Standing::Active).then_some(user))
    });
    match account {
        Ok(Some(user)) => serde_json::json!(user),
        _ => serde_json::json!(-1),
    }
}

/// [`told_to`] for the report of a cycle over several folders: `-1` unless all
/// of them are the active account's.
pub(crate) fn told_to_all<'a>(
    configs: impl IntoIterator<Item = &'a CloudConfig>,
) -> serde_json::Value {
    let nobody = serde_json::json!(-1);
    let mut told = configs.into_iter().map(told_to);
    let first = told.next().unwrap_or_else(|| nobody.clone());
    if told.all(|account| account == first) {
        first
    } else {
        nobody
    }
}

/// Whether `config` is of the account `user`, whichever is active.
pub(crate) fn belongs_to(
    conn: &Connection,
    store: &CredentialStore,
    config: &CloudConfig,
    user: Option<i64>,
) -> Result<bool, String> {
    Ok(standing_in(conn, Some(store), config, user)? == Standing::Active)
}

/// [`all_entries`] for a caller that must not take a file it cannot read for
/// one without entries.
pub(crate) fn all_entries_strict() -> Result<Vec<CloudConfig>, String> {
    let pairs = cloud_pairs::load_cloud_pairs_config_strict()?.pairs;
    if pairs.is_empty() {
        return Ok(vec![cloud_config::load_cloud_config_strict()?]);
    }
    Ok(pairs.iter().map(CloudPathPair::to_cloud_config).collect())
}

/// Every entry AeroCloud knows, turned off or not: the pairs, or the
/// configuration when there are none.
pub(crate) fn all_entries() -> Vec<CloudConfig> {
    let pairs = cloud_pairs::load_cloud_pairs_config().pairs;
    if pairs.is_empty() {
        return vec![cloud_config::load_cloud_config()];
    }
    pairs.iter().map(CloudPathPair::to_cloud_config).collect()
}

/// The enabled entries, those the worker syncs.
fn enabled_entries() -> Vec<CloudConfig> {
    let mut entries = all_entries();
    entries.retain(|config| config.enabled);
    entries
}

/// Whether anything AeroCloud syncs belongs to the active account.
pub(crate) fn syncs_for_active() -> bool {
    CredentialStore::from_cache().is_some_and(|store| {
        enabled_entries()
            .iter()
            .any(|entry| waits_as(&store, entry) == Standing::Active)
    })
}

/// Whether AeroCloud shows as paused for want of its account: nothing it
/// syncs belongs to the active account, or the account of something is not
/// known and Resume settles it. Nothing is said while the vault is locked.
pub(crate) fn shows_as_paused() -> bool {
    let Some(store) = CredentialStore::from_cache() else {
        return false;
    };
    let standings: Vec<Standing> = enabled_entries()
        .iter()
        .map(|entry| waits_as(&store, entry))
        .collect();
    standings.contains(&Standing::Unknown)
        || (!standings.is_empty() && !standings.contains(&Standing::Active))
}

/// Record the account of every entry saved before accounts were recorded,
/// where there is one answer. Only the account is written: the entry is the
/// same setup, and keeps its sync index.
pub fn record_known_accounts(store: &CredentialStore) -> Result<(), String> {
    // One set up before profiles were named has its connection instead.
    let set_up = |config: &CloudConfig| {
        let params = config.connection_params.as_object();
        !config.server_profile.is_empty() || params.is_some_and(|params| !params.is_empty())
    };
    let missing = |config: &CloudConfig| config.account.is_none() && set_up(config);
    let config = cloud_config::load_cloud_config_strict()?;
    let pairs = cloud_pairs::load_cloud_pairs_config_strict()?;
    if !missing(&config) && !pairs.pairs.iter().any(|p| missing(&p.to_cloud_config())) {
        return Ok(());
    }
    let conn = user_partitions::open_or_init_cli()?;
    let known = |config: &CloudConfig| -> Result<Option<String>, String> {
        if !missing(config) {
            return Ok(None);
        }
        Ok(match owner_of(&conn, Some(store), config)? {
            Owner::Account(key) => Some(key),
            Owner::NoAccounts | Owner::Unknown => None,
        })
    };
    if known(&config)?.is_some() {
        cloud_config::with_cloud_config_mut(|stored| {
            if let Some(key) = known(stored)? {
                stored.account = Some(key);
            }
            Ok(())
        })?;
    }
    let mut any = false;
    for pair in &pairs.pairs {
        any |= known(&pair.to_cloud_config())?.is_some();
    }
    if any {
        cloud_pairs::with_cloud_pairs_mut(|stored| {
            for pair in &mut stored.pairs {
                if let Some(key) = known(&pair.to_cloud_config())? {
                    pair.account = Some(key);
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Bind `config`, whose profile the user has just chosen, to the active
/// account, with the id of that profile where the vault can tell it. A
/// profile id only other accounts hold was chosen before a switch: refused.
pub fn bind_to_active(
    store: Option<&CredentialStore>,
    config: &mut CloudConfig,
) -> Result<(), String> {
    let conn = user_partitions::open_or_init_cli()?;
    let user = active_user(&conn)?;
    config.account = active_key(&conn, user)?;
    let Some(store) = store else {
        return Ok(());
    };
    match profile_reference(config) {
        Some(id) if config.account.is_some() => {
            let root_key = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let holders = user_partitions::accounts_with_profile(&conn, &root_key, id)?;
            let mut held = holders.is_empty();
            for holder in holders {
                held |= Some(account_key(&conn, holder)?) == config.account;
            }
            if !held {
                return Err(ACCOUNT_CHANGED.to_string());
            }
        }
        Some(_) => {}
        None => {
            config.server_profile_id =
                crate::cloud_provider_factory::aerocloud_profile_id(store, config)
                    .ok()
                    .flatten();
        }
    }
    Ok(())
}

/// Whether the edit of `pair`, read as `read`, chose its server. The page
/// sends the id with the name, which other servers may have too. An id left
/// under another name is of the server before, and goes.
pub(crate) fn server_chosen(read: &CloudPathPair, pair: &mut CloudPathPair) -> bool {
    if pair.server_profile_id.is_some() && pair.server_profile_id != read.server_profile_id {
        return true;
    }
    let renamed = pair.server_profile != read.server_profile;
    if renamed {
        pair.server_profile_id = None;
    }
    renamed
}

/// [`bind_to_active`] for a pair whose profile was just chosen: by the id it
/// carries, else by name.
pub fn bind_pair_to_active(
    store: Option<&CredentialStore>,
    pair: &mut CloudPathPair,
) -> Result<(), String> {
    let mut config = pair.to_cloud_config();
    bind_to_active(store, &mut config)?;
    pair.account = config.account;
    pair.server_profile_id = config.server_profile_id;
    Ok(())
}

/// Bind a pair added to the list. The page offers the configuration as the
/// first pair: such a copy keeps the account and the server of the
/// configuration, and waits as it does when they are not the active account's.
/// A pair of any other server was given one of the active account's list.
pub(crate) fn bind_added_pair(
    store: Option<&CredentialStore>,
    pair: &mut CloudPathPair,
) -> Result<(), String> {
    // The page sends no parameters as an empty object.
    let params = |given: &serde_json::Value| given.as_object().cloned().unwrap_or_default();
    let copied = cloud_config::load_cloud_config_strict()
        .ok()
        .filter(|main| {
            main.enabled
                && main.server_profile == pair.server_profile
                && main.server_profile_id == pair.server_profile_id
                && params(&main.connection_params) == params(&pair.connection_params)
        });
    match copied {
        Some(main) => {
            pair.account = main.account;
            Ok(())
        }
        None => bind_pair_to_active(store, pair),
    }
}

/// The marks the receipts of `entry` carry: digests of the folders and of the
/// server the files were transferred with.
fn receipt_marks(entry: &CloudConfig) -> Result<HashSet<String>, String> {
    let local = entry.local_folder.to_string_lossy();
    let index = crate::sync::load_sync_index(&local, &entry.remote_folder)?;
    Ok(index
        .map(|index| {
            index
                .cloud_receipts
                .into_values()
                .map(|r| r.scope)
                .collect()
        })
        .unwrap_or_default())
}

/// Whether every receipt of `entry` was made with the server that `account`
/// (the active one) has under its name. A receipt holds a digest, not the
/// server, so it is computed again from a connection: login only, no file is
/// read or written. A server that cannot be reached proves nothing.
async fn receipts_are_of_our_server(
    store: &CredentialStore,
    entry: &CloudConfig,
    account: Option<String>,
    marks: &HashSet<String>,
) -> bool {
    let mut probe = entry.clone();
    probe.account = account;
    off_async_worker(|| {
        crate::cloud_provider_factory::apply_saved_profile_protocol(store, &mut probe)
    });
    let mut opened = match crate::cloud_provider_factory::create_cloud_connection(&probe).await {
        Ok(opened) => opened,
        Err(e) => {
            tracing::warn!("AeroCloud: no login to confirm the account of a folder: {e}");
            return false;
        }
    };
    let ours = CloudService::receipt_mark(&probe, opened.identity.take());
    let _ = opened.provider.disconnect().await;
    ours.is_some_and(|ours| marks.iter().all(|mark| *mark == ours))
}

/// `entry`, whose account is not known, as the active account's own: with its
/// id there, and a new setup, because the index it had may be of another
/// server. `None` when the active account has no such profile, and the entry
/// does not connect without one, or when the receipts of the entry are not all
/// of the server the active account reaches with it. An entry
/// without receipts is taken only with `chosen`: the user pointed at it.
async fn claim(
    store: &CredentialStore,
    entry: &CloudConfig,
    chosen: bool,
) -> Result<Option<CloudConfig>, String> {
    let bound = off_async_worker(|| {
        let mut bound = entry.clone();
        bound.account = None;
        if crate::cloud_provider_factory::aerocloud_profile_id(store, &bound)?.is_none()
            && !crate::cloud_provider_factory::carries_its_own_app(&bound)
        {
            return Ok(None);
        }
        bind_to_active(Some(store), &mut bound)?;
        bound.setup_id = Some(cloud_config::new_setup_id());
        Ok::<_, String>(Some(bound))
    })?;
    let Some(bound) = bound else {
        return Ok(None);
    };
    let marks = off_async_worker(|| receipt_marks(entry))?;
    let ours = if marks.is_empty() {
        chosen
    } else {
        receipts_are_of_our_server(store, entry, bound.account.clone(), &marks).await
    };
    Ok(ours.then_some(bound))
}

/// Refuse unless the account `bound` was given to is still the active one.
fn still_active(bound: &CloudConfig) -> Result<(), String> {
    let conn = user_partitions::open_or_init_cli()?;
    if active_key(&conn, active_user(&conn)?)? == bound.account {
        Ok(())
    } else {
        Err(ANOTHER_ACCOUNT.to_string())
    }
}

/// Whether `stored` is still the entry `read` whose account was confirmed:
/// the same setup, account, server and folders.
fn same_entry(stored: &CloudConfig, read: &CloudConfig) -> bool {
    stored.setup_id == read.setup_id
        && stored.account == read.account
        && stored.server_profile == read.server_profile
        && stored.server_profile_id == read.server_profile_id
        && stored.connection_params == read.connection_params
        && stored.local_folder == read.local_folder
        && stored.remote_folder == read.remote_folder
}

/// Save `bound` over `entry`, unless the entry changed since it was read.
fn save_claim(entry: &CloudConfig, bound: &CloudConfig) -> Result<bool, String> {
    if cloud_pairs::load_cloud_pairs_config_strict()?
        .pairs
        .is_empty()
    {
        return cloud_config::with_cloud_config_mut(|stored| {
            still_active(bound)?;
            let same = same_entry(stored, entry);
            if same {
                stored.account = bound.account.clone();
                stored.server_profile_id = bound.server_profile_id.clone();
                stored.setup_id = bound.setup_id.clone();
            }
            Ok(same)
        });
    }
    cloud_pairs::with_cloud_pairs_mut(|stored| {
        still_active(bound)?;
        let found = stored
            .pairs
            .iter_mut()
            .find(|pair| same_entry(&pair.to_cloud_config(), entry));
        Ok(found.map(|pair| take_claim(pair, bound)).is_some())
    })
}

fn take_claim(pair: &mut CloudPathPair, bound: &CloudConfig) {
    pair.account = bound.account.clone();
    pair.server_profile_id = bound.server_profile_id.clone();
    pair.setup_id = bound.setup_id.clone();
}

/// The user resumed AeroCloud while it waited for an account. An entry whose
/// account is not known becomes the active account's only when its receipts
/// are all of that account's server: Resume names no entry, so one without
/// receipts is left to the user ([`claim_pair_turned_on`]). False when nothing
/// waited; an error when something still waits.
pub(crate) async fn resume_for_active() -> Result<bool, String> {
    let waiting = off_async_worker(|| {
        if !shows_as_paused() {
            return Ok(None);
        }
        let store =
            CredentialStore::from_cache().ok_or_else(|| "Credential vault not open".to_string())?;
        let entries: Vec<CloudConfig> = enabled_entries()
            .into_iter()
            .filter(|entry| waits_as(&store, entry) == Standing::Unknown)
            .collect();
        Ok::<_, String>(Some((store, entries)))
    })?;
    let Some((store, entries)) = waiting else {
        return Ok(false);
    };
    if entries.is_empty() {
        return Err(ANOTHER_ACCOUNT.to_string());
    }
    let mut left = false;
    for entry in &entries {
        let taken = match claim(&store, entry, false).await {
            Ok(Some(bound)) => off_async_worker(|| save_claim(entry, &bound))?,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("AeroCloud: a folder keeps waiting for its account: {e}");
                false
            }
        };
        left |= !taken;
    }
    if left {
        Err(UNCONFIRMED.to_string())
    } else {
        Ok(true)
    }
}

/// Whether the account of `pair` cannot be told without the vault: it records
/// none, or one that no longer exists, and there is more than one account.
pub fn needs_vault_to_tell(pair: &CloudPathPair) -> bool {
    user_partitions::open_or_init_cli()
        .and_then(|conn| standing_in(&conn, None, &pair.to_cloud_config(), active_user(&conn)?))
        .is_ok_and(|standing| standing == Standing::Unknown)
}

/// The user turned `pair` (as stored, off) on, from the active account. When
/// its account is not known, the values that make it the active account's:
/// nothing when they need not change, refused when its receipts are of another
/// server.
pub async fn claim_pair_turned_on(
    store: &CredentialStore,
    pair: &CloudPathPair,
) -> Result<Option<CloudConfig>, String> {
    let entry = pair.to_cloud_config();
    if off_async_worker(|| waits_as(store, &entry)) != Standing::Unknown {
        return Ok(None);
    }
    match claim(store, &entry, true).await {
        Ok(Some(bound)) => Ok(Some(bound)),
        Ok(None) => Err(UNCONFIRMED.to_string()),
        Err(e) => {
            tracing::warn!("AeroCloud: a pair turned on has no account: {e}");
            Err(UNCONFIRMED.to_string())
        }
    }
}

/// Turn `id` on or off in the saved list, with the pair given to
/// [`claim_pair_turned_on`] and what it gave: a pair that changed meanwhile
/// is not the one that was confirmed, and is refused. False when there is no
/// such pair.
pub fn set_pair_enabled(
    id: &str,
    enabled: bool,
    claimed: Option<(&CloudPathPair, &CloudConfig)>,
) -> Result<bool, String> {
    cloud_pairs::with_cloud_pairs_mut(|stored| {
        let Some(pair) = stored.pairs.iter_mut().find(|pair| pair.id == id) else {
            return Ok(false);
        };
        if let Some((read, bound)) = claimed {
            still_active(bound)?;
            if !same_entry(&pair.to_cloud_config(), &read.to_cloud_config()) {
                return Err(PAIR_CHANGED.to_string());
            }
            take_claim(pair, bound);
        }
        pair.enabled = enabled;
        Ok(true)
    })
}

/// [`claim_pair_turned_on`] for every pair the edited list `draft` turns on.
pub(crate) async fn claim_pairs_turned_on(
    mut draft: CloudPairsConfig,
) -> Result<CloudPairsConfig, String> {
    let Some(store) = CredentialStore::from_cache() else {
        return Ok(draft);
    };
    let stored = off_async_worker(cloud_pairs::load_cloud_pairs_config_strict)?;
    for pair in draft.pairs.iter_mut().filter(|pair| pair.enabled) {
        // One given another server by the same edit is bound to that one.
        let was = stored.pairs.iter().find(|was| {
            was.id == pair.id && !was.enabled && !server_chosen(was, &mut pair.clone())
        });
        if let Some(was) = was {
            if let Some(bound) = claim_pair_turned_on(&store, was).await? {
                take_claim(pair, &bound);
            }
        }
    }
    Ok(draft)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cloud_service::baseline_tests::{
        open_test_vault, scripted_ftp_server, with_isolated_index, ScriptedFtp,
    };
    use crate::cloud_service::sync_one_config;

    /// Two accounts without a passphrase, the first active, each with a saved
    /// FTP server named `nas` on a server of its own that records what it is
    /// sent. The data root and the vault are temporary.
    pub(crate) struct Bench {
        pub(crate) store: CredentialStore,
        pub(crate) conn: Connection,
        pub(crate) first: i64,
        pub(crate) second: i64,
        pub(crate) first_server: ScriptedFtp,
        pub(crate) second_server: ScriptedFtp,
        pub(crate) folder: tempfile::TempDir,
        _kept: Box<dyn std::any::Any>,
    }

    impl Bench {
        pub(crate) async fn new() -> Self {
            let session = user_partitions::test_lock();
            let (dir, store, vault) = open_test_vault();
            user_partitions::init_or_migrate_cli(&store).unwrap();
            let mut conn = user_partitions::open_or_init_cli().unwrap();
            let root_key = store.derive_user_partition_wrapping_key();
            let first = user_partitions::get_active_user(&conn)
                .unwrap()
                .expect("setup: the first account")
                .id;
            let second =
                user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                    .expect("setup: the second account")
                    .id;
            let folder = tempfile::tempdir().unwrap();
            std::fs::write(folder.path().join("private.txt"), b"of the first account").unwrap();
            let mut bench = Bench {
                store,
                conn,
                first,
                second,
                first_server: scripted_ftp_server("/").await,
                second_server: scripted_ftp_server("/").await,
                folder,
                _kept: Box::new((session, vault, dir)),
            };
            bench.saves(first, &[("srv_a", "nas", bench.first_server.port)]);
            bench.saves(second, &[("srv_b", "nas", bench.second_server.port)]);
            bench.activate(first);
            bench
        }

        /// The saved servers (id, name, port) of `user`, with their passwords.
        pub(crate) fn saves(&mut self, user: i64, servers: &[(&str, &str, u16)]) {
            let list: Vec<serde_json::Value> = servers
                .iter()
                .map(|(id, name, port)| {
                    serde_json::json!({
                        "id": id, "name": name, "protocol": "ftp", "host": "127.0.0.1",
                        "port": port, "username": "u", "options": {"tlsMode": "none"},
                    })
                })
                .collect();
            let root_key = self.store.derive_user_partition_wrapping_key();
            user_partitions::replace_server_profiles_for(&mut self.conn, &root_key, user, &list)
                .expect("setup: the saved servers");
            for (id, _, _) in servers {
                user_partitions::store_credential_for_user(
                    &self.store,
                    user,
                    &format!("server_{id}"),
                    "server",
                    "pw",
                )
                .expect("setup: the password");
            }
        }

        pub(crate) fn activate(&self, user: i64) {
            user_partitions::set_active_user(&self.conn, user).unwrap();
        }

        pub(crate) fn key(&self, user: i64) -> Option<String> {
            Some(account_key(&self.conn, user).unwrap())
        }

        /// The folder of the first account on `nas`, named as a release before
        /// accounts were recorded saved it.
        pub(crate) fn old_config(&self, id: Option<&str>) -> CloudConfig {
            CloudConfig {
                enabled: true,
                server_profile: "nas".to_string(),
                server_profile_id: id.map(str::to_string),
                local_folder: self.folder.path().to_path_buf(),
                remote_folder: "/docs".to_string(),
                exclude_patterns: Vec::new(),
                sync_direction: crate::sync::CompareDirection::LocalToRemote,
                setup_id: Some("setup-1".to_string()),
                ..CloudConfig::default()
            }
        }

        fn standing(&self, config: &CloudConfig) -> Standing {
            let user = active_user(&self.conn).unwrap();
            standing(Some(&self.store), config, user).unwrap()
        }
    }

    pub(crate) fn save(config: &CloudConfig) {
        cloud_config::with_cloud_config_mut(|stored| {
            *stored = config.clone();
            Ok(())
        })
        .unwrap();
    }

    fn save_pairs(pairs: Vec<CloudPathPair>) {
        cloud_pairs::with_cloud_pairs_mut(|stored| {
            stored.pairs = pairs;
            Ok(())
        })
        .unwrap();
    }

    fn stored_pair() -> CloudPathPair {
        cloud_pairs::load_cloud_pairs_config().pairs.remove(0)
    }

    /// The files a server was sent.
    pub(crate) fn sent(server: &ScriptedFtp) -> Vec<String> {
        let received = server.control.received.lock().unwrap();
        received
            .iter()
            .map(|(command, _)| command.clone())
            .collect()
    }

    fn contacted(server: &ScriptedFtp) -> bool {
        !server.log.lock().unwrap().is_empty()
    }

    /// The first account set AeroCloud up, then the second, whose own server
    /// has the same name, is the active one: nothing of the folder reaches
    /// that server, for the configuration and for a pair. Back on the first
    /// account the file goes to its server.
    #[test]
    fn nothing_of_one_account_reaches_the_server_of_another() {
        for as_pair in [false, true] {
            with_isolated_index(async {
                let bench = Bench::new().await;
                let mut config = bench.old_config(None);
                if as_pair {
                    let mut pair = CloudPathPair::from_legacy(&config);
                    pair.id = "p1".to_string();
                    crate::add_cloud_pair_blocking(pair).expect("setup: the pair is added");
                    config = stored_pair().to_cloud_config();
                } else {
                    bind_to_active(Some(&bench.store), &mut config).unwrap();
                    // By name alone, as the pairs of a locked vault.
                    config.server_profile_id = None;
                }
                bench.activate(bench.second);
                let refused =
                    sync_one_config(config.clone(), Some(&bench.store), None, false, None).await;
                assert_eq!(
                    sent(&bench.second_server),
                    Vec::<String>::new(),
                    "pair {as_pair}: a file of the first account on the second's server"
                );
                assert!(!contacted(&bench.second_server), "pair {as_pair}");
                let refused = refused.expect_err("the cycle is refused");
                assert!(refused.contains(ANOTHER_ACCOUNT), "{refused}");
                assert!(bench.folder.path().join("private.txt").exists());

                bench.activate(bench.first);
                let result = sync_one_config(config, Some(&bench.store), None, false, None)
                    .await
                    .expect("the first account syncs");
                assert_eq!(result.errors, Vec::<String>::new());
                assert_eq!(sent(&bench.first_server).len(), 1, "pair {as_pair}");
                assert!(sent(&bench.second_server).is_empty());
            });
        }
    }

    /// The receipt of one file `config` uploaded to the server that `user` has
    /// under its name: the mark a cycle gives it, from a real connection.
    async fn mark_of(bench: &Bench, user: i64, config: &CloudConfig) -> String {
        bench.activate(user);
        let mut config = config.clone();
        config.account = bench.key(user);
        let mut opened = crate::cloud_provider_factory::create_cloud_connection(&config)
            .await
            .expect("setup: the server answers");
        let mark = CloudService::receipt_mark(&config, opened.identity.take());
        let _ = opened.provider.disconnect().await;
        mark.expect("setup: the connection has an identity")
    }

    fn save_receipts(config: &CloudConfig, marks: &[&String]) {
        let state = crate::sync::SyncIndexEntry {
            size: 4,
            modified: chrono::DateTime::from_timestamp(1_700_000_000, 0),
            is_dir: false,
            uploaded_at: None,
        };
        let mut index = crate::sync::SyncIndex::new(
            config.local_folder.to_string_lossy().into_owned(),
            config.remote_folder.clone(),
        );
        for (at, mark) in marks.iter().enumerate() {
            let key = format!("file{at}");
            index.files.insert(key.clone(), state.clone());
            index.cloud_receipts.insert(
                key.clone(),
                crate::sync::CloudTransferReceipt {
                    scope: mark.to_string(),
                    remote_key: key,
                    destination_side: config.sync_direction,
                    utc_remote_time: true,
                    destination: state.clone(),
                },
            );
        }
        crate::sync::save_sync_index(&index).expect("setup: the index is saved");
    }

    /// An old entry (no account) as a pair, on its own remote folder.
    fn old_pair(bench: &Bench, id: &str) -> CloudPathPair {
        let mut config = bench.old_config(None);
        config.remote_folder = format!("/{id}");
        let mut pair = CloudPathPair::from_legacy(&config);
        pair.id = id.to_string();
        pair
    }

    /// The saved pairs as text, to compare a file before and after.
    fn pairs_file() -> String {
        serde_json::to_string(&cloud_pairs::load_cloud_pairs_config()).unwrap()
    }

    fn unconfirmed<T>() -> Result<T, String> {
        Err(UNCONFIRMED.to_string())
    }

    /// The main red of Resume. A pair of the first account, whose server name
    /// the second has too: Resume in the second logs in to the second's own
    /// server, sees that the receipts are of another one, sends nothing and
    /// leaves the pair as it is. Resume in the first takes it, as a new setup,
    /// and it syncs there.
    #[test]
    fn resume_gives_a_pair_only_to_the_account_of_its_receipts() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            let pair = old_pair(&bench, "p1");
            save_pairs(vec![pair.clone()]);
            let of_first = mark_of(&bench, bench.first, &pair.to_cloud_config()).await;
            save_receipts(&pair.to_cloud_config(), &[&of_first]);
            let before = pairs_file();

            bench.activate(bench.second);
            assert!(shows_as_paused(), "setup: the pair waits");
            let resumed = resume_for_active().await;
            let config = stored_pair().to_cloud_config();
            let synced = sync_one_config(config, Some(&bench.store), None, false, None).await;
            assert_eq!(
                sent(&bench.second_server),
                Vec::<String>::new(),
                "a file of the first account on the second's server"
            );
            assert_eq!(pairs_file(), before, "the pair is as it was");
            assert_eq!(resumed, unconfirmed());
            assert!(synced.unwrap_err().contains(UNCONFIRMED));

            bench.activate(bench.first);
            assert_eq!(resume_for_active().await, Ok(true));
            let taken = stored_pair();
            assert_eq!(taken.account, bench.key(bench.first));
            assert_eq!(taken.server_profile_id.as_deref(), Some("srv_a"));
            assert_ne!(taken.setup_id.as_deref(), Some("setup-1"));
            assert!(!shows_as_paused());
            sync_one_config(
                taken.to_cloud_config(),
                Some(&bench.store),
                None,
                false,
                None,
            )
            .await
            .expect("it syncs again");
            assert_eq!(sent(&bench.first_server).len(), 1);
            assert!(sent(&bench.second_server).is_empty());
        });
    }

    /// Receipts of two servers say nothing about whose the pair is: Resume
    /// gives it to neither account. Nor does it when the login fails.
    #[test]
    fn receipts_of_two_servers_or_no_login_confirm_nobody() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            let pair = old_pair(&bench, "p1");
            save_pairs(vec![pair.clone()]);
            let config = pair.to_cloud_config();
            let of_first = mark_of(&bench, bench.first, &config).await;
            let of_second = mark_of(&bench, bench.second, &config).await;
            assert_ne!(of_first, of_second, "setup: two servers, two marks");
            let before = pairs_file();

            save_receipts(&config, &[&of_first, &of_second]);
            for user in [bench.first, bench.second] {
                bench.activate(user);
                assert_eq!(resume_for_active().await, unconfirmed(), "two servers");
            }
            assert!(!syncs_for_active(), "nothing goes on without it");
            save_receipts(&config, &[&of_first]);
            bench.activate(bench.first);
            let mut known = old_pair(&bench, "p2");
            known.account = bench.key(bench.first);
            save_pairs(vec![pair.clone(), known]);
            assert!(syncs_for_active(), "the other pair goes on");
            save_pairs(vec![pair.clone()]);
            let refuse = &bench.first_server.control.reject_connections;
            refuse.store(true, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(resume_for_active().await, unconfirmed(), "no login");
            assert_eq!(pairs_file(), before);
        });
    }

    /// Without receipts Resume gives nothing away, one entry or two, a pair or
    /// the configuration, and contacts nobody.
    #[test]
    fn resume_gives_nothing_without_receipts() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            save(&bench.old_config(None));
            assert_eq!(
                resume_for_active().await,
                unconfirmed(),
                "the configuration"
            );
            let config = cloud_config::load_cloud_config();
            assert_eq!(config.account, None);
            assert_eq!(config.setup_id.as_deref(), Some("setup-1"));

            for ids in [&["p1"][..], &["p1", "p2"]] {
                save_pairs(ids.iter().map(|id| old_pair(&bench, id)).collect());
                let before = pairs_file();
                for user in [bench.second, bench.first] {
                    bench.activate(user);
                    record_known_accounts(&bench.store).unwrap();
                    assert_eq!(resume_for_active().await, unconfirmed(), "{ids:?}");
                    assert_eq!(pairs_file(), before, "{ids:?}: never a guess");
                }
            }
            assert!(!contacted(&bench.first_server) && !contacted(&bench.second_server));
        });
    }

    /// Turning one pair off and on again gives it, and no other, to the
    /// account that does it. When its receipts are of another server it stays
    /// off, as it was. The page saves the list, the CLI the one field.
    #[test]
    fn a_pair_turned_on_again_is_of_the_account_that_does_it() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            let of_first = {
                let pair = old_pair(&bench, "p2").to_cloud_config();
                let mark = mark_of(&bench, bench.first, &pair).await;
                save_receipts(&pair, &[&mark]);
                mark
            };
            assert!(!of_first.is_empty());
            for by_the_page in [true, false] {
                save_pairs(vec![old_pair(&bench, "p1"), old_pair(&bench, "p2")]);
                for id in ["p1", "p2"] {
                    assert_eq!(set_pair_enabled(id, false, None), Ok(true));
                }
                bench.activate(bench.second);
                let store = &bench.store;
                let turn_on = |at: usize| async move {
                    let read_as = cloud_pairs::load_cloud_pairs_config();
                    if by_the_page {
                        let mut draft = read_as.clone();
                        draft.pairs[at].enabled = true;
                        let draft = claim_pairs_turned_on(draft).await?;
                        crate::save_cloud_pairs_config_cmd_blocking(draft, read_as).map(|_| ())
                    } else {
                        let pair = &read_as.pairs[at];
                        assert!(needs_vault_to_tell(pair));
                        let bound = claim_pair_turned_on(store, pair).await?;
                        let claimed = bound.as_ref().map(|bound| (pair, bound));
                        set_pair_enabled(&pair.id, true, claimed).map(|_| ())
                    }
                };

                let before = pairs_file();
                assert_eq!(turn_on(1).await, unconfirmed(), "page {by_the_page}");
                assert_eq!(pairs_file(), before, "page {by_the_page}: another's server");

                assert_eq!(turn_on(0).await, Ok(()), "page {by_the_page}");
                let pairs = cloud_pairs::load_cloud_pairs_config().pairs;
                assert!(pairs[0].enabled);
                assert_eq!(pairs[0].account, bench.key(bench.second));
                assert_eq!(pairs[0].server_profile_id.as_deref(), Some("srv_b"));
                assert_ne!(pairs[0].setup_id.as_deref(), Some("setup-1"), "a new setup");
                assert_eq!(pairs[1].account, None, "the pair nobody turned on");
            }
            assert!(sent(&bench.first_server).is_empty() && sent(&bench.second_server).is_empty());
        });
    }

    /// The login that confirms the account of a pair turned on takes a while. A
    /// pair that got another folder or server meanwhile is not the one that was
    /// confirmed: it is refused, and stays off as it is now. The page saves the
    /// list, the CLI the one field.
    #[test]
    fn a_pair_changed_while_it_is_confirmed_stays_off() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            let changes: [fn(&mut CloudPathPair); 2] = [
                |pair| pair.remote_path = "/elsewhere".to_string(),
                |pair| pair.server_profile_id = Some("srv_other".to_string()),
            ];
            for (at, change) in changes.iter().enumerate() {
                for by_the_page in [true, false] {
                    let mut pair = old_pair(&bench, "p1");
                    pair.enabled = false;
                    save_pairs(vec![pair]);
                    let read_as = cloud_pairs::load_cloud_pairs_config();
                    let pair = &read_as.pairs[0];
                    let mut draft = read_as.clone();
                    draft.pairs[0].enabled = true;
                    let (draft, bound) = if by_the_page {
                        (claim_pairs_turned_on(draft).await.unwrap(), None)
                    } else {
                        let bound = claim_pair_turned_on(&bench.store, pair).await.unwrap();
                        (draft, Some(bound.expect("setup: the pair is claimed")))
                    };
                    cloud_pairs::with_cloud_pairs_mut(|stored| {
                        change(&mut stored.pairs[0]);
                        Ok(())
                    })
                    .unwrap();
                    let before = pairs_file();
                    let refused = match &bound {
                        Some(bound) => set_pair_enabled("p1", true, Some((pair, bound))).is_err(),
                        None => crate::save_cloud_pairs_config_cmd_blocking(draft, read_as.clone())
                            .is_err(),
                    };
                    assert_eq!(pairs_file(), before, "change {at}, page {by_the_page}");
                    assert!(refused, "change {at}, page {by_the_page}");
                }
            }
        });
    }

    /// Entries saved before accounts were recorded take the only account that
    /// has their server, by id or by name, also while the other account is
    /// active. They are the same setup, so they keep their sync index.
    #[test]
    fn an_old_entry_takes_the_only_account_that_has_its_server() {
        with_isolated_index(async {
            let mut bench = Bench::new().await;
            for (id, second_has) in [(Some("srv_a"), "nas"), (None, "another name")] {
                let port = bench.second_server.port;
                bench.saves(bench.second, &[("srv_b", second_has, port)]);
                let old = bench.old_config(id);
                save(&old);
                let mut pair = CloudPathPair::from_legacy(&old);
                pair.id = "p1".to_string();
                save_pairs(vec![pair]);
                bench.activate(bench.second);

                record_known_accounts(&bench.store).unwrap();

                let config = cloud_config::load_cloud_config();
                assert_eq!(config.account, bench.key(bench.first), "by {id:?}");
                assert_eq!(config.server_profile_id.as_deref(), id);
                assert_eq!(
                    config.setup_id.as_deref(),
                    Some("setup-1"),
                    "the same setup"
                );
                let pair = stored_pair();
                assert_eq!(pair.account, bench.key(bench.first), "by {id:?}");
                assert_eq!(pair.setup_id.as_deref(), Some("setup-1"), "the same setup");
                assert_eq!(bench.standing(&config), Standing::AnotherAccount);
                assert!(shows_as_paused(), "it waits for the first account");
                bench.activate(bench.first);
                assert_eq!(bench.standing(&config), Standing::Active);
                assert!(!shows_as_paused());
            }
        });
    }

    /// The old setup wizard saved the OAuth app in the entry and named no
    /// profile, or one that is not saved. Such an entry is recorded while the
    /// computer has one account. With two nobody takes it by itself, and the
    /// account that turns it off and on again has it.
    #[test]
    fn an_entry_with_its_own_app_has_an_account_too() {
        with_isolated_index(async {
            let mut bench = Bench::new().await;
            let of_the_wizard = |name: &str| {
                let mut pair = old_pair(&bench, "p1");
                pair.server_profile = name.to_string();
                pair.protocol_type = "googledrive".to_string();
                pair.connection_params =
                    serde_json::json!({"client_id": "app", "client_secret": "of the user"});
                pair
            };
            let pairs = ["", "My Drive"].map(of_the_wizard);
            for pair in &pairs {
                let name = &pair.server_profile;
                save_pairs(vec![pair.clone()]);
                let before = pairs_file();
                record_known_accounts(&bench.store).unwrap();
                assert_eq!(resume_for_active().await, unconfirmed(), "'{name}'");
                assert_eq!(pairs_file(), before, "'{name}': never a guess");

                set_pair_enabled("p1", false, None).unwrap();
                let off = stored_pair();
                let bound = claim_pair_turned_on(&bench.store, &off).await;
                let bound = bound.unwrap_or_else(|e| panic!("'{name}': {e}"));
                let claimed = bound.as_ref().map(|bound| (&off, bound));
                assert_eq!(set_pair_enabled("p1", true, claimed), Ok(true));
                let on = stored_pair();
                assert_eq!(on.account, bench.key(bench.first), "'{name}'");
                assert_ne!(on.setup_id.as_deref(), Some("setup-1"), "a new setup");
                assert_eq!(bench.standing(&on.to_cloud_config()), Standing::Active);
            }

            user_partitions::delete_user(&mut bench.conn, bench.second)
                .expect("setup: one account is left");
            for pair in pairs {
                save(&pair.to_cloud_config());
                save_pairs(vec![pair]);
                record_known_accounts(&bench.store).unwrap();
                let only = bench.key(bench.first);
                assert_eq!(cloud_config::load_cloud_config().account, only);
                assert_eq!(stored_pair().account, only);
                assert_eq!(stored_pair().setup_id.as_deref(), Some("setup-1"));
            }
            save(&CloudConfig::default());
            record_known_accounts(&bench.store).unwrap();
            let none = cloud_config::load_cloud_config();
            assert_eq!(none.account, None, "AeroCloud was never set up");
        });
    }

    /// The names of a locked account cannot be read, so a name found in the
    /// active account alone is no answer; the id is, and so is a name when
    /// the locked account has no server at all.
    #[test]
    fn a_locked_account_leaves_a_name_in_doubt_and_not_an_id() {
        with_isolated_index(async {
            let mut bench = Bench::new().await;
            let root_key = bench.store.derive_user_partition_wrapping_key();
            let locked = user_partitions::create_user(
                &mut bench.conn,
                &root_key,
                "Locked",
                None,
                None,
                Some("a passphrase"),
            )
            .unwrap()
            .id;
            let port = bench.second_server.port;
            bench.saves(bench.second, &[("srv_b", "another name", port)]);
            bench.activate(bench.first);
            user_partitions::clear_user_session();
            assert_eq!(bench.standing(&bench.old_config(None)), Standing::Active);

            user_partitions::unlock_user(&bench.conn, &root_key, locked, Some("a passphrase"))
                .expect("setup: unlock");
            bench.saves(locked, &[("srv_c", "nas", port)]);
            user_partitions::clear_user_session();
            bench.activate(bench.first);
            assert!(
                user_partitions::list_server_profiles_for(&bench.conn, &root_key, locked).is_err(),
                "setup: the account is locked"
            );
            assert_eq!(bench.standing(&bench.old_config(None)), Standing::Unknown);
            assert_eq!(
                bench.standing(&bench.old_config(Some("srv_a"))),
                Standing::Active
            );
            assert_eq!(
                bench.standing(&bench.old_config(Some("srv_c"))),
                Standing::AnotherAccount
            );
        });
    }

    /// The settings of a configuration that waits for its account can be saved,
    /// and the view that gets the reply goes on showing that it waits. The file
    /// records no pause: none was made.
    #[test]
    fn a_settings_save_goes_on_showing_what_waits() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            let mut config = bench.old_config(None);
            config.account = bench.key(bench.first);
            save(&config);
            for (user, waits) in [(bench.second, true), (bench.first, false)] {
                bench.activate(user);
                let read_as = crate::get_cloud_config_blocking().unwrap();
                assert_eq!((read_as.paused, read_as.waits_for_account), (waits, waits));
                let mut draft = read_as.clone();
                draft.sync_interval_secs += 60;
                let edited = draft.sync_interval_secs;
                let shown = crate::save_cloud_config_cmd_blocking(draft, read_as).unwrap();
                assert_eq!(shown.sync_interval_secs, edited);
                assert_eq!((shown.paused, shown.waits_for_account), (waits, waits));
                let stored = cloud_config::load_cloud_config();
                assert_eq!(stored.sync_interval_secs, edited);
                assert!(!stored.paused && !stored.waits_for_account);
            }
        });
    }

    /// What waits for a known account is that account's: another one cannot
    /// resume it, and the file stays as it was. An account that no longer
    /// exists leaves an entry that nobody takes by itself.
    #[test]
    fn another_account_cannot_resume_what_is_not_its_own() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            let mut config = bench.old_config(None);
            config.account = bench.key(bench.first);
            save(&config);
            bench.activate(bench.second);
            assert_eq!(resume_for_active().await, Err(ANOTHER_ACCOUNT.to_string()));
            let stored = cloud_config::load_cloud_config();
            assert_eq!(stored.account, config.account);
            assert_eq!(stored.setup_id, config.setup_id);
            assert_eq!(why_inactive(&config), Ok(Some(ANOTHER_ACCOUNT.to_string())));
            bench.activate(bench.first);
            assert_eq!(why_inactive(&config), Ok(None));
            bench.activate(bench.second);

            config.account = Some("an account that is gone".to_string());
            save(&config);
            record_known_accounts(&bench.store).unwrap();
            assert_eq!(cloud_config::load_cloud_config().account, config.account);
            assert_eq!(bench.standing(&config), Standing::Unknown);
        });
    }

    /// Moved to another account, an entry is another setup even under the same
    /// server name and folders: the index of the first account's server must
    /// decide no deletion on the second's. The same account is the same setup.
    #[test]
    fn another_account_is_another_setup() {
        let of = |account: Option<&str>| CloudConfig {
            server_profile: "nas".to_string(),
            account: account.map(str::to_string),
            setup_id: Some("setup-1".to_string()),
            ..CloudConfig::default()
        };
        let after = |before, now| cloud_config::setup_id_after_edit(&of(before), &of(now));
        assert_eq!(after(Some("a"), Some("a")).as_deref(), Some("setup-1"));
        assert_eq!(after(None, None).as_deref(), Some("setup-1"));
        assert_ne!(after(Some("a"), Some("b")).as_deref(), Some("setup-1"));
        assert_ne!(after(None, Some("b")).as_deref(), Some("setup-1"));

        // Recorded while the settings were open: the save keeps it.
        let edited = CloudConfig {
            sync_interval_secs: 60,
            ..of(None)
        };
        let saved = cloud_config::settings_save(&of(Some("a")), &of(None), edited).unwrap();
        assert_eq!(saved.account.as_deref(), Some("a"));
        assert_eq!(saved.setup_id.as_deref(), Some("setup-1"));
        assert_eq!(saved.sync_interval_secs, 60);
    }

    /// A pair is saved with its account and the id of its server, when it is
    /// added and when it gets another server. Another account that saves the
    /// list changes neither them nor the protocol of a pair that is not its
    /// own, although its server of that name speaks another one.
    #[test]
    fn a_pair_carries_its_account_and_the_id_of_its_server() {
        with_isolated_index(async {
            let mut bench = Bench::new().await;
            let mut pair = CloudPathPair::from_legacy(&bench.old_config(None));
            pair.id = "p1".to_string();
            crate::add_cloud_pair_blocking(pair).unwrap();
            let added = stored_pair();
            assert_eq!(added.account, bench.key(bench.first));
            assert_eq!(added.server_profile_id.as_deref(), Some("srv_a"));

            let root_key = bench.store.derive_user_partition_wrapping_key();
            let list = ["nas", "mine"].map(|name| {
                serde_json::json!({
                    "id": format!("srv_{name}"), "name": name, "protocol": "sftp",
                    "host": "127.0.0.1", "port": 22, "username": "u",
                })
            });
            user_partitions::replace_server_profiles_for(
                &mut bench.conn,
                &root_key,
                bench.second,
                &list,
            )
            .unwrap();
            bench.activate(bench.second);
            // The page read the list before the account was recorded.
            let mut read_as = cloud_pairs::load_cloud_pairs_config();
            read_as.pairs[0].account = None;
            read_as.pairs[0].server_profile_id = None;
            let mut draft = read_as.clone();
            draft.pairs[0].name = "renamed".to_string();
            crate::save_cloud_pairs_config_cmd_blocking(draft, read_as).unwrap();
            let kept = stored_pair();
            assert_eq!(kept.name, "renamed");
            assert_eq!(kept.protocol_type, "ftp", "the first account's server");
            assert_eq!(kept.account, added.account);
            assert_eq!(kept.server_profile_id, added.server_profile_id);
            assert_eq!(kept.setup_id, added.setup_id);

            let read_as = cloud_pairs::load_cloud_pairs_config();
            let mut draft = read_as.clone();
            draft.pairs[0].server_profile = "mine".to_string();
            crate::save_cloud_pairs_config_cmd_blocking(draft, read_as).unwrap();
            let moved = stored_pair();
            assert_eq!(moved.account, bench.key(bench.second));
            assert_eq!(moved.server_profile_id.as_deref(), Some("srv_mine"));
            assert_eq!(moved.protocol_type, "sftp");
            assert_ne!(moved.setup_id, added.setup_id);
        });
    }

    /// The page offers the configuration as the first pair. In another account
    /// than its own, or when its account is not known, the pair is what the
    /// configuration is, whether it is added at once or saved with the list,
    /// and nothing of it reaches the active account's server of that name.
    /// Given another server first, it is the active account's.
    #[test]
    fn a_pair_copied_from_the_configuration_keeps_its_account() {
        with_isolated_index(async {
            let bench = Bench::new().await;
            for account in [bench.key(bench.first), None] {
                let mut main = bench.old_config(account.as_ref().map(|_| "srv_a"));
                main.account = account.clone();
                save(&main);
                bench.activate(bench.second);
                for saved_with_the_list in [false, true] {
                    save_pairs(vec![]);
                    let mut pair = CloudPathPair::from_legacy(&main);
                    pair.id = "p1".to_string();
                    pair.account = None;
                    if saved_with_the_list {
                        let read_as = cloud_pairs::load_cloud_pairs_config();
                        let mut draft = read_as.clone();
                        draft.pairs.push(pair.clone());
                        crate::save_cloud_pairs_config_cmd_blocking(draft, read_as).unwrap();
                    } else {
                        crate::add_cloud_pair_blocking(pair.clone()).unwrap();
                    }
                    let added = stored_pair();
                    let case = format!("{account:?}, with the list: {saved_with_the_list}");
                    assert_eq!(added.account, account, "{case}");
                    assert_eq!(added.server_profile_id, main.server_profile_id, "{case}");
                    let config = added.to_cloud_config();
                    assert_ne!(bench.standing(&config), Standing::Active, "{case}");
                    let synced = sync_one_config(config, Some(&bench.store), None, false, None);
                    assert!(synced.await.is_err(), "{case}");
                    assert!(!contacted(&bench.second_server), "{case}");

                    save_pairs(vec![]);
                    pair.server_profile_id = Some("srv_b".to_string());
                    crate::add_cloud_pair_blocking(pair).unwrap();
                    assert_eq!(stored_pair().account, bench.key(bench.second), "{case}");
                }
            }
        });
    }

    /// Two servers of one account, and one of another, have the same name: a
    /// pair is of the one that was chosen, when it is added, when it gets
    /// another, and when the same edit turns it on. A draft that chose none
    /// keeps the server recorded since it was read.
    #[test]
    fn a_pair_is_of_the_server_chosen_among_servers_of_one_name() {
        with_isolated_index(async {
            let mut bench = Bench::new().await;
            let ports = (bench.first_server.port, bench.second_server.port);
            let two = [("srv_a", "nas", ports.0), ("srv_c", "nas", ports.1)];
            bench.saves(bench.first, &two);
            let mut pair = CloudPathPair::from_legacy(&bench.old_config(Some("srv_c")));
            pair.id = "p1".to_string();
            crate::add_cloud_pair_blocking(pair).unwrap();
            assert_eq!(stored_pair().server_profile_id.as_deref(), Some("srv_c"));

            for (user, id) in [(bench.first, "srv_a"), (bench.second, "srv_b")] {
                bench.activate(user);
                let before = stored_pair();
                let read_as = cloud_pairs::load_cloud_pairs_config();
                let mut draft = read_as.clone();
                draft.pairs[0].server_profile_id = Some(id.to_string());
                crate::save_cloud_pairs_config_cmd_blocking(draft, read_as).unwrap();
                let moved = stored_pair();
                assert_eq!(moved.server_profile_id.as_deref(), Some(id));
                assert_eq!(moved.account, bench.key(user), "{id}");
                assert_ne!(moved.setup_id, before.setup_id, "{id}: a new setup");
            }

            bench.activate(bench.first);
            let mut off = old_pair(&bench, "p1");
            off.enabled = false;
            save_pairs(vec![off]);
            let read_as = cloud_pairs::load_cloud_pairs_config();
            let mut draft = read_as.clone();
            draft.pairs[0].enabled = true;
            draft.pairs[0].server_profile_id = Some("srv_c".to_string());
            let draft = claim_pairs_turned_on(draft).await.unwrap();
            crate::save_cloud_pairs_config_cmd_blocking(draft, read_as.clone()).unwrap();
            let on = stored_pair();
            assert!(on.enabled);
            assert_eq!(on.server_profile_id.as_deref(), Some("srv_c"));

            let mut stale = read_as.clone();
            stale.pairs[0].name = "renamed".to_string();
            crate::save_cloud_pairs_config_cmd_blocking(stale, read_as).unwrap();
            let kept = stored_pair();
            assert_eq!(kept.name, "renamed");
            assert_eq!(kept.server_profile_id, on.server_profile_id);
            assert_eq!(kept.account, on.account);
        });
    }

    /// The login entry of a mount names the account and the server it had: it
    /// goes when the mount is given to another account, before a new one is
    /// written, and stays when the mount is only edited.
    #[test]
    fn a_mount_given_to_another_account_loses_its_login_entry() {
        use crate::mount_manager::{upsert_config_revoking, MountConfig};
        with_isolated_index(async {
            let bench = Bench::new().await;
            let mountpoint = if cfg!(windows) { "Z:" } else { "/mnt/nas" };
            let revoked = std::cell::RefCell::new(Vec::new());
            let removal = std::cell::RefCell::new(Ok::<(), String>(()));
            let try_save = |name: &str, auto_start: bool, server_chosen: bool| {
                let draft: MountConfig = serde_json::from_value(serde_json::json!({
                    "id": "m1", "name": name, "profile": "nas", "mountpoint": mountpoint,
                    "auto_start": auto_start,
                }))
                .unwrap();
                upsert_config_revoking(draft, server_chosen, |id| {
                    revoked.borrow_mut().push(id.to_string());
                    removal.borrow().clone()
                })
            };
            let save = |name: &str, auto_start: bool, server_chosen: bool| {
                try_save(name, auto_start, server_chosen).unwrap()
            };
            save("docs", true, true);
            save("edited", true, true);
            bench.activate(bench.second);
            let renamed = save("renamed", true, false);
            assert_eq!(renamed.account, bench.key(bench.first));
            assert!(revoked.borrow().is_empty(), "the owner did not change");

            // An entry that stays: the mount stays as it was, and the save can
            // be tried again.
            *removal.borrow_mut() = Err("not removed".to_string());
            assert_eq!(try_save("mine", true, true).unwrap_err(), "not removed");
            let kept = crate::mount_manager::load_registry().mounts.remove(0);
            assert_eq!(kept.name, "renamed");
            assert_eq!(kept.account, bench.key(bench.first));
            *removal.borrow_mut() = Ok(());

            let taken = save("mine", true, true);
            assert_eq!(taken.account, bench.key(bench.second));
            assert_eq!(*revoked.borrow(), ["m1", "m1"]);

            save("mine", false, false);
            bench.activate(bench.first);
            save("back", false, true);
            assert_eq!(revoked.borrow().len(), 2, "it had no login entry");
        });
    }

    /// A mount names a saved server, and another account may have another
    /// server under that name: it starts only in the account that saved it.
    /// Renaming it from another account does not take it; giving it another
    /// server does. A mount saved before accounts were recorded starts in any.
    #[test]
    fn a_mount_starts_only_in_the_account_that_saved_it() {
        use crate::mount_manager::{config_to_start, start_mount, upsert_config, MountConfig};
        with_isolated_index(async {
            let bench = Bench::new().await;
            // A file, so that no start gets as far as a mount process.
            let mountpoint = if cfg!(windows) {
                "Z:".to_string()
            } else {
                let file = bench.folder.path().join("private.txt");
                file.to_string_lossy().into_owned()
            };
            let draft: MountConfig = serde_json::from_value(serde_json::json!({
                "id": "m1", "name": "docs", "profile": "nas", "mountpoint": mountpoint,
            }))
            .unwrap();
            assert_eq!(
                refuse_mount_of_another_account(None, None),
                Ok(()),
                "an old one"
            );

            let saved = upsert_config(draft, false).expect("setup: the mount is saved");
            assert_eq!(saved.account, bench.key(bench.first));
            assert_eq!(config_to_start("m1").map(|_| ()), Ok(()));

            bench.activate(bench.second);
            let refused = Err(MOUNT_OF_ANOTHER_ACCOUNT.to_string());
            assert_eq!(config_to_start("m1").map(|_| ()), refused);
            if cfg!(target_os = "linux") {
                assert_eq!(start_mount("m1").await.map(|_| ()), refused, "a start");
            }
            let delete_refused = Err(DELETE_OF_ANOTHER_ACCOUNT.to_string());
            let kept = || {
                let mounts = crate::mount_manager::load_registry().mounts;
                mounts.iter().any(|mount| mount.id == "m1")
            };
            let deleted = crate::mount_manager::stop_and_delete_config("m1").await;
            assert_eq!(deleted, delete_refused, "a delete");
            assert!(kept(), "the mount of the first account is still saved");
            for deletable in [None, Some("an account that is gone")] {
                assert_eq!(refuse_delete_of_another_account(deletable), Ok(()));
            }
            let rename = |server_chosen| {
                let renamed = MountConfig {
                    name: "renamed".to_string(),
                    account: None,
                    ..saved.clone()
                };
                upsert_config(renamed, server_chosen).unwrap()
            };
            let renamed = rename(false);
            assert_eq!(renamed.name, "renamed");
            assert_eq!(renamed.account, saved.account, "a new name, the same owner");
            let chosen = rename(true);
            assert_eq!(chosen.profile, saved.profile);
            assert_eq!(chosen.account, bench.key(bench.second), "its own `nas`");
            assert_eq!(config_to_start("m1").map(|_| ()), Ok(()));

            bench.activate(bench.first);
            let another = MountConfig {
                profile: "another server".to_string(),
                ..chosen
            };
            let moved = upsert_config(another, false).unwrap();
            assert_eq!(moved.account, bench.key(bench.first));
            assert_eq!(config_to_start("m1").map(|_| ()), Ok(()));
            let deleted = crate::mount_manager::stop_and_delete_config("m1").await;
            assert_eq!(deleted, Ok(()), "by the account it is of");
            assert!(!kept());
        });
    }
}
