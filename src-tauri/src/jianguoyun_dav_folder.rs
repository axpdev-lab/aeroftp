//! Whether a Jianguoyun account has a real top-level folder named `dav`.
//! See `profile_loader::is_legacy_jianguoyun_dav`: an old-preset profile and
//! a current one that starts in a real `dav` folder are identical in the saved
//! data, so the connect asks the server and saves the answer in the profile.

use serde_json::Value;
use std::time::Duration;

use crate::credential_store::CredentialStore;
use crate::providers::webdav::{CONFIRMED_COLLECTION, CONFIRMED_FILE, RESOURCETYPE_CONFIRMED};
use crate::providers::{ProviderConfig, ProviderError, ProviderFactory, StorageProvider};
use crate::user_partitions as users;

/// The derived profile key: "present" or "absent"; missing means unknown.
pub const FIELD: &str = "jianguoyunDavFolder";

/// The order of the stored answers: a counter every recorded answer moves
/// one step on ([`record`]), and every other write that changes the answer
/// moves too ([`forget_moved_answers`]). A probe records only when the
/// counter still holds the value it read with its profile, so an answer
/// recorded after that read (by a probe that answered later, or by another
/// writer) is never overwritten by this one, and a probe that read the
/// profile after it wins over it: the order does not depend on any clock.
pub const GENERATION: &str = "jianguoyunDavFolderGeneration";

/// How long a connect waits for its answer's write ([`record`]) before it
/// goes on: the write waits for another writer of the same list (up to the
/// profile-list lock's own minute) and keeps going on its own thread past
/// this, so a held lock never holds the connect.
pub const RECORD_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};

/// How long each phase of the pre-connect probe may take (its connect, then
/// its `stat`): best effort only, it must never delay a connect noticeably.
/// A timeout writes nothing and the current rule (the stored answer, or the
/// old-preset fallback) decides the start folder.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// Whether a saved profile keeps its written start folder: an encrypted
/// folder is bound, or the server said the account has a real `dav` folder.
pub fn keeps_written_start(profile: &Value) -> bool {
    crate::profile_loader::profile_overlay_bound(profile)
        || profile.get(FIELD).and_then(|v| v.as_str()) == Some("present")
}

/// Whether the connect must ask the server: the profile matches the narrow
/// old-preset rule with no encrypted folder bound (whatever the field says,
/// so a folder created or removed since is seen at the next connect).
pub fn needs_probe(profile: &Value) -> bool {
    crate::profile_loader::profile_needs_jianguoyun_dav_probe(profile)
}

/// The server's certain answer, or None when there is none: `stat` on `/dav`
/// tells a real folder from a regular file of the same name (a certain "no
/// folder") only by the type the server confirmed in a 2xx propstat
/// ([`RESOURCETYPE_CONFIRMED`]): a `resourcetype` in a failed propstat leaves
/// the type unread, whatever it holds. A `NotFound` of `/dav` itself is a
/// certain "no folder"; a 404 after a redirect and any other error leave the
/// stored value as it was.
pub async fn probe(provider: &mut dyn StorageProvider) -> Option<bool> {
    // A WebDAV provider tells a 404 that answered `/dav` itself from one
    // that answered the target of a redirect (unknown); `stat` itself reads
    // both as `NotFound`, as its other callers need.
    let answer = match provider
        .as_any_mut()
        .downcast_mut::<crate::providers::webdav::WebDavProvider>()
    {
        Some(dav) => dav.stat_where_404_answered("/dav").await,
        None => provider.stat("/dav").await,
    };
    match answer {
        Ok(entry) => match entry
            .metadata
            .get(RESOURCETYPE_CONFIRMED)
            .map(String::as_str)
        {
            Some(CONFIRMED_COLLECTION) => Some(true),
            Some(CONFIRMED_FILE) => Some(false),
            _ => None,
        },
        Err(ProviderError::NotFound(_)) => Some(false),
        Err(_) => None,
    }
}

/// The endpoint an answer is about: the URL the connection opens
/// ([`endpoint_url`], from the server URL, the port and the WebDAV scheme
/// the connect reads from the profile's options) and the user name. Every
/// check that ties an answer to an endpoint compares this one value:
/// [`forget_moved_answers`], [`record`] and the GUI settle
/// (`user_partitions::SettleEndpoint`).
pub fn endpoint_of(profile: &Value) -> (Option<String>, Option<&str>) {
    let mut options = std::collections::HashMap::new();
    crate::profile_loader::apply_profile_options(&mut options, profile);
    (
        endpoint_url(
            profile.get("host").and_then(Value::as_str),
            profile.get("port").and_then(Value::as_u64),
            options.get("tls_mode").map(String::as_str),
        ),
        profile.get("username").and_then(Value::as_str),
    )
}

/// The URL a WebDAV connection opens, in one canonical spelling, as
/// `WebDavConfig::from_provider_config` composes it: a server URL with a
/// scheme names its own scheme (`webdav`/`dav` read as `http`,
/// `webdavs`/`davs` as `https`) and port, and the separate fields are
/// ignored; a URL without one takes the scheme `scheme` names (`http` or
/// `https`, else the default for the port: `https` for 443, `http` for 80,
/// `auto` for any other, which the connect resolves from the host) and the
/// port field, a missing or zero field being the default 443 the Jianguoyun
/// preset uses. The scheme and the host name are case-insensitive and are
/// folded; a user name, path or query around them can be case-sensitive and
/// stays as written (`profile_import_plan::same_target` reads a host the
/// same way). So an edit of the scheme, the port or the server names
/// another endpoint, and a change of case in the host name does not.
/// `connectEndpoint` in `src/utils/legacyStartFolder.ts` is its GUI twin.
pub fn endpoint_url(host: Option<&str>, port: Option<u64>, scheme: Option<&str>) -> Option<String> {
    let host = host?.trim();
    // `[scheme://]authority[/path...]`, the authority folded only in its
    // host name (after any `user@`).
    let split = |rest: &str| -> (String, String) {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let name_start = authority.rfind('@').map_or(0, |at| at + 1);
        (
            format!(
                "{}{}",
                &authority[..name_start],
                authority[name_start..].to_ascii_lowercase()
            ),
            rest[end..].to_string(),
        )
    };
    if let Some((written, rest)) = host.split_once("://") {
        let scheme = match written.to_ascii_lowercase().as_str() {
            "http" | "webdav" | "dav" => "http".to_string(),
            "https" | "webdavs" | "davs" => "https".to_string(),
            other => other.to_string(),
        };
        let (authority, path) = split(rest);
        return Some(format!("{scheme}://{authority}{path}"));
    }
    let port = port.filter(|p| *p != 0).unwrap_or(443);
    let scheme = match scheme.map(str::to_ascii_lowercase).as_deref() {
        Some("http") => "http",
        Some("https") => "https",
        _ if port == 443 => "https",
        _ if port == 80 => "http",
        _ => "auto",
    };
    let (authority, path) = split(host);
    Some(format!("{scheme}://{authority}:{port}{path}"))
}

/// Drops an answer a profile carried over from another endpoint. A write that
/// moves a saved profile to another server URL, scheme, port or user (a GUI or
/// CLI edit)
/// keeps every field it does not touch, this one included, so an answer about
/// the old endpoint would be read for the new one when the next probe gives
/// none. A profile whose endpoint changed keeps only an answer that differs
/// from the one it had (an imported backup's own answer); the same answer is
/// the old one carried over, and the next connect asks again.
pub fn forget_moved_answers(previous: &[Value], profiles: &mut [Value]) {
    for profile in profiles.iter_mut() {
        let Some(id) = profile.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(before) = previous
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
        else {
            continue;
        };
        if endpoint_of(before) == endpoint_of(profile) {
            continue;
        }
        let carried = profile
            .get(FIELD)
            .is_some_and(|answer| before.get(FIELD) == Some(answer));
        if carried {
            if let Some(object) = profile.as_object_mut() {
                object.remove(FIELD);
            }
        }
    }
    keep_generations(previous, profiles);
}

/// The [`GENERATION`] every written profile stores: the stored counter, not
/// the one a writer sent (a GUI list read earlier, an imported file), moved
/// one step on when the write changes the answer. [`record`]'s own step is
/// kept, so a write never moves the counter back.
fn keep_generations(previous: &[Value], profiles: &mut [Value]) {
    for profile in profiles.iter_mut() {
        let before = profile.get("id").and_then(Value::as_str).and_then(|id| {
            previous
                .iter()
                .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
        });
        let stored = before
            .and_then(|p| p.get(GENERATION))
            .and_then(Value::as_u64);
        let written = profile.get(GENERATION).and_then(Value::as_u64);
        // A profile new to the list has no earlier reading a probe could
        // hold: it starts with no counter.
        let changed = before.is_some_and(|p| p.get(FIELD) != profile.get(FIELD));
        let generation = match (stored, written) {
            (Some(stored), Some(written)) if written > stored => Some(written),
            (stored, _) if changed => Some(stored.unwrap_or(0) + 1),
            (stored, _) => stored,
        };
        if let Some(object) = profile.as_object_mut() {
            match generation {
                Some(generation) => {
                    object.insert(GENERATION.to_string(), Value::from(generation));
                }
                None => {
                    object.remove(GENERATION);
                }
            }
        }
    }
}

/// The stored form of an answer, for a value read from outside (an imported
/// backup): `present` and `absent` are the only values the probe writes, and
/// anything else is no answer.
pub fn answer_value(value: &str) -> Option<&'static str> {
    match value {
        "present" => Some("present"),
        "absent" => Some("absent"),
        _ => None,
    }
}

/// Set the field on an in-memory profile.
pub fn apply(profile: &mut Value, present: bool) {
    profile[FIELD] = Value::from(if present { "present" } else { "absent" });
}

/// Whether two readings of a saved profile name one probe target: the same
/// endpoint ([`endpoint_of`]), provider and start folder as written. An
/// answer is stored, and a probed connection handed over, only while the
/// saved profile still names the target it was probed for.
pub fn same_target(a: &Value, b: &Value) -> bool {
    endpoint_of(a) == endpoint_of(b)
        && ["providerId", "initialPath"]
            .iter()
            .all(|key| a.get(key).and_then(|v| v.as_str()) == b.get(key).and_then(|v| v.as_str()))
}

/// What [`record`] did with an answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Recorded {
    /// Stored in the saved profile.
    Written,
    /// Not stored: an answer was recorded (or the answer changed) after the
    /// probe read its profile ([`GENERATION`]); the stored one, which won,
    /// is given (None for no stored answer).
    Superseded(Option<bool>),
    /// Not stored: the saved profile is gone or names another endpoint
    /// (an edit landed during the probe), so the answer is about a target
    /// the profile no longer opens.
    Moved,
}

/// Store the answer in the saved profile `probed` names, in the list it was
/// read from: `users::cli_update_server_profiles_for_user` for a user account
/// (the legacy owner's for a connection that began with no account, once
/// accounts exist), else the legacy `config_server_profiles` list under
/// `users::ProfileListLock`. Written only while the stored profile still
/// names the endpoint the probe ran against ([`endpoint_of`] plus
/// `providerId` and `initialPath`) and its [`GENERATION`] is still the one
/// `probed` was read with; the write moves the counter one step on.
pub fn record(
    store: &CredentialStore,
    user_id: Option<i64>,
    probed: &Value,
    present: bool,
) -> Result<Recorded, String> {
    let profile_id = probed.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let read_with = probed.get(GENERATION).and_then(Value::as_u64);
    let same_endpoint = |profile: &Value| same_target(profile, probed);
    let mut outcome = Recorded::Moved;
    let mut write = |profiles: &mut Vec<Value>| {
        let Some(profile) = profiles
            .iter_mut()
            .find(|profile| profile.get("id").and_then(|v| v.as_str()) == Some(profile_id))
        else {
            outcome = Recorded::Moved;
            return false;
        };
        if !same_endpoint(profile) {
            tracing::debug!(
                "jianguoyun dav probe: profile {profile_id} changed endpoint during the probe; answer not recorded"
            );
            outcome = Recorded::Moved;
            return false;
        }
        let stored = profile.get(GENERATION).and_then(Value::as_u64);
        if stored != read_with {
            tracing::debug!(
                "jianguoyun dav probe: profile {profile_id} holds a later answer; answer not recorded"
            );
            outcome = Recorded::Superseded(match profile.get(FIELD).and_then(Value::as_str) {
                Some("present") => Some(true),
                Some("absent") => Some(false),
                _ => None,
            });
            return false;
        }
        apply(profile, present);
        profile[GENERATION] = Value::from(stored.unwrap_or(0) + 1);
        outcome = Recorded::Written;
        true
    };
    // A connection that began with no account (`None`, or
    // `LEGACY_ONLY_ACCOUNT` from a capture that names it) read its profile
    // from the legacy list; once accounts exist that list is the legacy
    // owner's (`users::captured_list_owner`), so the answer goes there, never
    // to the legacy blob, which then mirrors whichever account is active.
    let target = users::captured_list_owner(user_id.unwrap_or(users::LEGACY_ONLY_ACCOUNT))?;
    if target != users::LEGACY_ONLY_ACCOUNT {
        users::cli_update_server_profiles_for_user(store, target, &mut write)?;
    } else {
        // Read and written under the lock of the list it stands in for.
        let _lock = users::ProfileListLock::acquire_for_path(&users::cli_db_path()?)?;
        if let Ok(raw) = store.get("config_server_profiles") {
            let mut profiles: Vec<Value> =
                serde_json::from_str(&raw).map_err(|_| "Invalid saved profiles")?;
            if write(&mut profiles) {
                store
                    .store(
                        "config_server_profiles",
                        &serde_json::to_string(&profiles).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(outcome)
}

/// What a connect's settle decided ([`settle_before_connect`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Settled {
    /// The answer applied to the in-memory profile: the probe's, or the
    /// stored one when that one won ([`Recorded::Superseded`]); None when
    /// the profile was not probed or the probe gave no answer.
    pub answer: Option<bool>,
    /// Whether the probe ran at all (the profile matched [`needs_probe`]).
    pub probed: bool,
    /// The saved profile was gone or named another endpoint when the
    /// answer was to be stored ([`Recorded::Moved`]).
    pub moved: bool,
    /// The applied answer is not (yet) the saved one: its write failed, or
    /// was still waiting at [`RECORD_WAIT`]: it goes on on its own thread and
    /// lands only if the list lock frees while the process still runs; if
    /// not, the answer is not saved and the next connect asks again
    /// ([`needs_probe`] does not read the stored answer).
    /// The reason, for a caller that must tell it apart.
    pub unsaved: Option<String>,
}

/// Ask the server, on a short-lived connection at the account root, whether
/// the account has a real top-level `dav` folder, before the real provider
/// is built, so the real provider opens the right root from the start. Only
/// for profiles that need it (`needs_probe`); the connection and its `stat`
/// share one [`PROBE_DEADLINE`] ([`discover`]). A certain answer is
/// recorded ([`record`]) on a blocking thread of its own, and the connect
/// waits for that write at most [`RECORD_WAIT`]: past it the connect goes on
/// with its answer, and the write goes on on its own thread, landing only
/// if the process still runs when the list lock frees; the wait is a
/// plain await, so a caller's timeout ends it. The profile gets the answer
/// [`Settled::answer`] names. The caller recomputes the start folder from the
/// (possibly updated) profile afterwards.
pub async fn settle_before_connect(
    config: &ProviderConfig,
    store: &CredentialStore,
    user_id: Option<i64>,
    profile: &mut Value,
) -> Settled {
    if !needs_probe(profile) || !probes_the_profiles_user(config, profile) {
        return Settled::default();
    }
    let mut probe_config = config.clone();
    probe_config.initial_path = Some("/".to_string());
    let Ok(mut provider) = ProviderFactory::create(&probe_config) else {
        return Settled {
            probed: true,
            ..Settled::default()
        };
    };
    settle_on(provider.as_mut(), store, user_id, profile).await
}

/// Whether `config` connects as the user `profile` names. A stored
/// credential can carry a user name of its own (a JSON credential from
/// `--credential-json`, a mode duplicate given another `--username`, an
/// imported backup, a user name edited with the password left blank), and the
/// connection logs in as that user: an answer about that account would be
/// stored on, and read for, a profile that names another one (review on
/// #1712). Such a profile is not probed, so the current rule decides its start
/// folder.
fn probes_the_profiles_user(config: &ProviderConfig, profile: &Value) -> bool {
    let named = profile
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("");
    let probed = config.username.as_deref().unwrap_or("");
    if probed == named {
        return true;
    }
    tracing::debug!(
        "jianguoyun dav probe: the stored credential names another user than the profile; not probed"
    );
    false
}

/// [`settle_before_connect`] on a provider already built at the account
/// root: connect it and ask ([`discover`]), disconnect it, then record a
/// certain answer and apply the one [`Settled::answer`] names.
pub(crate) async fn settle_on(
    provider: &mut dyn StorageProvider,
    store: &CredentialStore,
    user_id: Option<i64>,
    profile: &mut Value,
) -> Settled {
    if !needs_probe(profile) {
        return Settled::default();
    }
    let mut settled = Settled {
        probed: true,
        ..Settled::default()
    };
    let answer = discover(provider).await;
    let _ = provider.disconnect().await;
    let Some(answer) = answer else {
        return settled;
    };
    // The write is not part of the discovery budget: it waits only for
    // another writer of the same list, on its own thread.
    let write_store = store.reopen();
    let probed = profile.clone();
    let write = tokio::task::spawn_blocking(move || record(&write_store, user_id, &probed, answer));
    settled.answer = Some(answer);
    match tokio::time::timeout(RECORD_WAIT, write).await {
        Ok(Ok(Ok(Recorded::Written))) => {}
        // A later answer won: it is the one this connect opens with.
        Ok(Ok(Ok(Recorded::Superseded(winner)))) => settled.answer = winner,
        // The answer is about the endpoint this connect opens, which the
        // saved profile no longer names: applied here, never stored.
        Ok(Ok(Ok(Recorded::Moved))) => settled.moved = true,
        Ok(Ok(Err(e))) => {
            tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
            settled.unsaved = Some(e);
        }
        Ok(Err(e)) => {
            let e = format!("the answer's write stopped: {e}");
            tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
            settled.unsaved = Some(e);
        }
        Err(_) => {
            settled.unsaved =
                Some("the answer's write is still waiting for the profile list".to_string());
        }
    }
    match settled.answer {
        Some(answer) => apply(profile, answer),
        None => {
            if let Some(object) = profile.as_object_mut() {
                object.remove(FIELD);
            }
        }
    }
    settled
}

/// The short-lived connection and its `stat`, within ONE [`PROBE_DEADLINE`]
/// together: a slow connect leaves the `stat` only what is left of it, so
/// the real connection never waits for the probe longer than that budget.
/// `None` (unknown) past it or on any failure.
async fn discover(provider: &mut dyn StorageProvider) -> Option<bool> {
    tokio::time::timeout(PROBE_DEADLINE, async {
        provider.connect().await.ok()?;
        probe(provider).await
    })
    .await
    .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::providers::{ProviderError, ProviderType, RemoteEntry};
    use async_trait::async_trait;

    /// What `stat` answers the probe, scripted per test.
    enum StatScript {
        /// A directory named `dav`: a certain "present".
        Dir,
        /// A regular file named `dav`, its `resourcetype` confirmed by a
        /// 2xx propstat: a certain "absent".
        File,
        /// Not a collection, but `resourcetype` came back in a failed
        /// propstat: unknown.
        TypeUnread,
        /// A collection read from a failed `resourcetype` propstat: unknown.
        DirTypeUnread,
        /// `NotFound`: a certain "absent".
        Missing,
        /// A connect failure: unknown.
        ConnectFails,
        /// An auth failure: unknown.
        AuthFails,
        /// A server error: unknown.
        ServerFails,
        /// A timeout: unknown.
        TimesOut,
        /// A `stat` that never answers inside the deadline.
        Stalls,
    }

    /// The smallest provider the probe needs: `stat` answers what the test
    /// scripts, everything else is unreachable.
    struct ProbeProvider {
        stat: StatScript,
        cds: Vec<String>,
        /// How long `connect` takes.
        connect_takes: Duration,
    }

    impl ProbeProvider {
        fn scripted(stat: StatScript) -> Self {
            Self {
                stat,
                cds: vec![],
                connect_takes: Duration::ZERO,
            }
        }
    }

    #[async_trait]
    impl StorageProvider for ProbeProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::WebDav
        }
        fn display_name(&self) -> String {
            "probe".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            tokio::time::sleep(self.connect_takes).await;
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, _p: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            Ok(vec![])
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, p: &str) -> Result<(), ProviderError> {
            self.cds.push(p.to_string());
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _r: &str,
            _l: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("download".into()))
        }
        async fn download_to_bytes(&mut self, _r: &str) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::NotSupported("download".into()))
        }
        async fn upload(
            &mut self,
            _l: &str,
            _r: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("upload".into()))
        }
        async fn mkdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("mkdir".into()))
        }
        async fn delete(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("delete".into()))
        }
        async fn rmdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir".into()))
        }
        async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir".into()))
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".into()))
        }
        async fn prepare_file_move(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("move".into()))
        }
        async fn stat(&mut self, p: &str) -> Result<RemoteEntry, ProviderError> {
            match self.stat {
                StatScript::Dir => {
                    let mut entry = RemoteEntry::directory("dav".into(), p.into());
                    entry.metadata.insert(
                        RESOURCETYPE_CONFIRMED.to_string(),
                        CONFIRMED_COLLECTION.to_string(),
                    );
                    Ok(entry)
                }
                StatScript::DirTypeUnread => Ok(RemoteEntry::directory("dav".into(), p.into())),
                StatScript::File => {
                    let mut entry = RemoteEntry::file("dav".into(), p.into(), 3);
                    entry.metadata.insert(
                        RESOURCETYPE_CONFIRMED.to_string(),
                        CONFIRMED_FILE.to_string(),
                    );
                    Ok(entry)
                }
                StatScript::TypeUnread => Ok(RemoteEntry::file("dav".into(), p.into(), 0)),
                StatScript::Missing => Err(ProviderError::NotFound(p.into())),
                StatScript::ConnectFails => Err(ProviderError::ConnectionFailed("down".into())),
                StatScript::AuthFails => Err(ProviderError::AuthenticationFailed("denied".into())),
                StatScript::ServerFails => Err(ProviderError::ServerError("500".into())),
                StatScript::TimesOut => Err(ProviderError::Timeout),
                StatScript::Stalls => {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Ok(RemoteEntry::directory("dav".into(), p.into()))
                }
            }
        }
        async fn size(&mut self, _p: &str) -> Result<u64, ProviderError> {
            Err(ProviderError::NotFound(_p.to_string()))
        }
        async fn exists(&mut self, _p: &str) -> Result<bool, ProviderError> {
            Err(ProviderError::NotSupported("exists".into()))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("probe".into())
        }
    }

    /// The old-preset profile shape: `/dav` start folder under a `/dav`
    /// server URL, no overlay bound, no field yet.
    fn candidate(extra: Value) -> Value {
        let mut profile = serde_json::json!({
            "id": "srv_probe",
            "providerId": "jianguoyun",
            "host": "https://dav.jianguoyun.com/dav",
            "username": "a@b.c",
            "initialPath": "/dav/",
        });
        if let (Some(dst), Some(src)) = (profile.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        profile
    }

    /// An edit that moves a profile to another server URL or user drops the
    /// answer it carried, an edit of anything else keeps it, and an import's
    /// own different answer for the new endpoint stays.
    #[test]
    fn an_endpoint_edit_forgets_the_answer_about_the_old_endpoint() {
        let before = vec![serde_json::json!({
            "id": "srv", "host": "https://files.example.test/one/dav",
            "username": "a@b.c", "name": "Dav", FIELD: "present",
        })];
        let edit = |host: &str, username: &str, answer: Option<&str>| {
            let mut p = serde_json::json!({
                "id": "srv", "host": host, "username": username, "name": "Renamed",
            });
            if let Some(a) = answer {
                p[FIELD] = serde_json::json!(a);
            }
            let mut list = vec![p];
            forget_moved_answers(&before, &mut list);
            list.remove(0)
        };
        let one = "https://files.example.test/one/dav";
        let two = "https://files.example.test/two/dav";
        assert!(edit(two, "a@b.c", Some("present")).get(FIELD).is_none());
        assert!(edit(one, "x@y.z", Some("present")).get(FIELD).is_none());
        assert_eq!(edit(one, "a@b.c", Some("present"))[FIELD], "present");
        assert_eq!(edit(two, "a@b.c", Some("absent"))[FIELD], "absent");
        // A server URL with a scheme names its own port: a port field edit
        // leaves the endpoint as it was (the connection ignores the field).
        let mut port_field = vec![serde_json::json!({
            "id": "srv", "host": one, "port": 8443, "username": "a@b.c", FIELD: "present",
        })];
        forget_moved_answers(&before, &mut port_field);
        assert_eq!(port_field[0][FIELD], "present");
        // Without a scheme the port field chooses the service: a port-only
        // edit names another one, and no port is the default 443.
        let bare = |port: Option<u64>| {
            let mut p = serde_json::json!({
                "id": "srv", "host": "files.example.test/one/dav", "username": "a@b.c",
                FIELD: "present",
            });
            if let Some(port) = port {
                p["port"] = serde_json::json!(port);
            }
            p
        };
        let mut moved_port = vec![bare(Some(8443))];
        forget_moved_answers(&[bare(None)], &mut moved_port);
        assert!(moved_port[0].get(FIELD).is_none());
        let mut default_port = vec![bare(Some(443))];
        forget_moved_answers(&[bare(None)], &mut default_port);
        assert_eq!(default_port[0][FIELD], "present");
        // The WebDAV scheme of a bare host chooses the service too: a
        // scheme-only edit names another one (review on #1712), and an
        // explicit https on 443 is the default it already had.
        let with_scheme = |scheme: &str| {
            let mut p = bare(None);
            p["options"] = serde_json::json!({ "webdavScheme": scheme });
            p
        };
        let mut to_http = vec![with_scheme("http")];
        forget_moved_answers(&[bare(None)], &mut to_http);
        assert!(to_http[0].get(FIELD).is_none());
        let mut to_https = vec![with_scheme("https")];
        forget_moved_answers(&[bare(None)], &mut to_https);
        assert_eq!(to_https[0][FIELD], "present");
        // The case of the scheme and the host name is not another endpoint
        // (an import that respells it is the same target), the path's is.
        let mut respelled = vec![serde_json::json!({
            "id": "srv", "host": "HTTPS://Files.Example.TEST/one/dav",
            "username": "a@b.c", FIELD: "present",
        })];
        forget_moved_answers(&before, &mut respelled);
        assert_eq!(respelled[0][FIELD], "present");
        let mut path_case = vec![serde_json::json!({
            "id": "srv", "host": "https://files.example.test/ONE/dav",
            "username": "a@b.c", FIELD: "present",
        })];
        forget_moved_answers(&before, &mut path_case);
        assert!(path_case[0].get(FIELD).is_none());
        // A new profile, absent from the previous list, keeps what it has.
        let mut fresh = vec![serde_json::json!({"id": "new", "host": two, FIELD: "present"})];
        forget_moved_answers(&before, &mut fresh);
        assert_eq!(fresh[0][FIELD], "present");
    }

    #[test]
    fn keeps_written_start_reads_the_field() {
        assert!(!keeps_written_start(&candidate(serde_json::json!({}))));
        assert!(keeps_written_start(&candidate(serde_json::json!({
            FIELD: "present"
        }))));
        assert!(!keeps_written_start(&candidate(serde_json::json!({
            FIELD: "absent"
        }))));
        // An encrypted folder bound keeps the folder whatever the field says.
        let bound = candidate(serde_json::json!({
            "aeroCryptOverlay": {"enabled": true},
            FIELD: "absent"
        }));
        assert!(keeps_written_start(&bound));
    }

    #[test]
    fn needs_probe_matches_only_the_old_preset_shape() {
        assert!(needs_probe(&candidate(serde_json::json!({}))));
        // Whatever the field says, the probe runs again next connect.
        assert!(needs_probe(&candidate(
            serde_json::json!({ FIELD: "present" })
        )));
        assert!(needs_probe(&candidate(
            serde_json::json!({ FIELD: "absent" })
        )));
        // A subfolder of /dav, a bound overlay, a host without /dav and
        // another provider never probe.
        assert!(!needs_probe(&candidate(serde_json::json!({
            "initialPath": "/dav/projects"
        }))));
        assert!(!needs_probe(&candidate(serde_json::json!({
            "aeroCryptOverlay": {"enabled": true}
        }))));
        assert!(!needs_probe(&candidate(serde_json::json!({
            "host": "https://dav.jianguoyun.com"
        }))));
        assert!(!needs_probe(&candidate(serde_json::json!({
            "providerId": "webdav"
        }))));
    }

    #[tokio::test]
    async fn probe_returns_only_certain_answers() {
        // A directory is "present"; a regular file of the same name and a
        // NotFound are both a certain "absent".
        let mut dir = ProbeProvider::scripted(StatScript::Dir);
        assert_eq!(probe(&mut dir).await, Some(true));
        let mut file = ProbeProvider::scripted(StatScript::File);
        assert_eq!(probe(&mut file).await, Some(false));
        let mut missing = ProbeProvider::scripted(StatScript::Missing);
        assert_eq!(probe(&mut missing).await, Some(false));
        // A failed `resourcetype` propstat says nothing about the type.
        for stat in [
            StatScript::TypeUnread,
            StatScript::DirTypeUnread,
            StatScript::ConnectFails,
            StatScript::AuthFails,
            StatScript::ServerFails,
            StatScript::TimesOut,
        ] {
            let mut provider = ProbeProvider::scripted(stat);
            assert_eq!(probe(&mut provider).await, None);
        }
    }

    /// A `stat` that outlives the deadline is an unknown answer: `settle`
    /// returns None and writes nothing, so the stored value stays as it was.
    #[tokio::test(start_paused = true)]
    async fn settle_gives_up_when_the_probe_outlives_the_deadline() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::settle_gives_up_when_the_probe_outlives_the_deadline",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav deadline fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav deadline fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let mut provider = ProbeProvider::scripted(StatScript::Stalls);
        let mut profile = profile;
        assert_eq!(
            settle_on(&mut provider, &store, None, &mut profile)
                .await
                .answer,
            None
        );
        assert_eq!(profile[FIELD], Value::from("present"));
        let raw = store.get("config_server_profiles").unwrap();
        let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(profiles[0][FIELD], Value::from("present"));
        CredentialStore::clear_cache();
    }

    /// Escape during the answer's write, on the real settle and record path:
    /// another writer holds the profile-list lock, `stat` has answered and
    /// the write found the lock held and waits for it
    /// (`users::PROFILE_LIST_LOCK_BLOCKED` says so), and the
    /// GUI's settle wait (`settle_detached`) ends at the cancel instead of at
    /// the lock. Once the lock is free the certain answer still lands, in the
    /// background (review on #1712). The test lock wait is 300 ms, so a
    /// cancel that waited for the write would take at least that.
    #[test]
    fn escape_during_the_answers_lock_wait_ends_the_settle_and_the_write_still_lands() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::escape_during_the_answers_lock_wait_ends_the_settle_and_the_write_still_lands",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav lock fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav lock fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        // No account: the legacy list is the only list (`record` with no
        // captured account writes the legacy owner's list once one exists).
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let registry = crate::provider_commands::ConnectionCancelRegistry::default();
            // Another writer holds the list: the answer's write must wait.
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            // Told when the answer's write finds the lock held and starts to
            // wait. `record` runs only after `stat` answered, so this one
            // signal says both.
            let (blocked_tx, blocked_rx) = tokio::sync::oneshot::channel();
            *users::PROFILE_LIST_LOCK_BLOCKED.lock().unwrap() = Some(Box::new(move || {
                let _ = blocked_tx.send(());
            }));
            let (wrote_tx, wrote_rx) = tokio::sync::oneshot::channel();
            let mut provider = ProbeProvider::scripted(StatScript::Missing);
            let settle_store = CredentialStore::from_cache().unwrap();
            let mut settled = profile.clone();
            let detached = crate::user_partitions::settle_detached(
                &registry,
                Some("dav-token"),
                crate::user_partitions::SETTLE_WAIT,
                async move {
                    let answer = settle_on(&mut provider, &settle_store, None, &mut settled)
                        .await
                        .answer;
                    let _ = wrote_tx.send(answer);
                    Ok(answer)
                },
            );
            let cancel = async {
                // `stat` answered and the write is blocked on the held lock.
                tokio::time::timeout(Duration::from_secs(5), blocked_rx)
                    .await
                    .expect("the answer's write never blocked on the held lock")
                    .unwrap();
                registry.cancel("dav-token");
                std::time::Instant::now()
            };
            let (outcome, cancelled_at) = tokio::join!(detached, cancel);
            assert_eq!(
                outcome,
                Err(crate::provider_commands::CONNECT_CANCELLED.to_string())
            );
            assert!(
                cancelled_at.elapsed() < Duration::from_millis(200),
                "the cancel waited for the write: {:?}",
                cancelled_at.elapsed()
            );
            // The other writer finishes; the certain answer still lands.
            drop(held);
            let wrote = tokio::time::timeout(Duration::from_secs(5), wrote_rx)
                .await
                .expect("the answer's write never finished after the lock was free");
            assert_eq!(wrote.unwrap(), Some(false));
            // The write goes on on its own thread past the settle's wait
            // (`RECORD_WAIT`) and lands once the lock is free.
            let landed = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let raw = store.get("config_server_profiles").unwrap();
                    let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                    if profiles[0][FIELD] == "absent" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert!(landed.is_ok(), "the certain answer never landed");
        });
        CredentialStore::clear_cache();
    }

    /// A connection that began with no account (either capture form) read
    /// its profile from the legacy owner's list: its answer lands there, and
    /// the legacy blob,
    /// which mirrors the other account now active, is left as it was
    /// (review on #1712).
    #[test]
    fn a_legacy_only_answer_lands_in_the_legacy_owners_list() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_legacy_only_answer_lands_in_the_legacy_owners_list",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav owner fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav owner fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let mut conn = users::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        let owner = users::get_active_user(&conn)
            .unwrap()
            .expect("first account");
        let second = users::create_user(&mut conn, &root_key, "Second", None, None, None).unwrap();
        assert_eq!(
            users::nonprofile_secret_owner_unpersisted(&conn).unwrap(),
            Some(owner.id)
        );
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        users::cli_replace_server_profiles_for_user(
            &store,
            owner.id,
            std::slice::from_ref(&profile),
        )
        .unwrap();
        users::cli_replace_server_profiles_for_user(
            &store,
            second.id,
            std::slice::from_ref(&profile),
        )
        .unwrap();
        users::set_active_user(&conn, second.id).unwrap();
        let mirror = serde_json::to_string(&vec![profile.clone()]).unwrap();
        store.store("config_server_profiles", &mirror).unwrap();

        assert_eq!(
            record(&store, Some(users::LEGACY_ONLY_ACCOUNT), &profile, false),
            Ok(Recorded::Written)
        );

        let owners = users::cli_list_server_profiles_for_user(&store, owner.id).unwrap();
        assert_eq!(owners[0][FIELD], Value::from("absent"));
        // A capture of no account at all (`None`, the MCP factory before any
        // account existed) lands in the same list once accounts exist.
        assert_eq!(
            record(&store, None, &owners[0], true),
            Ok(Recorded::Written)
        );
        let owners = users::cli_list_server_profiles_for_user(&store, owner.id).unwrap();
        assert_eq!(owners[0][FIELD], Value::from("present"));
        let seconds = users::cli_list_server_profiles_for_user(&store, second.id).unwrap();
        assert_eq!(seconds[0][FIELD], Value::from("present"));
        assert_eq!(store.get("config_server_profiles").unwrap(), mirror);
        CredentialStore::clear_cache();
    }

    /// The connection and the `stat` share one budget: a connect that takes
    /// 9 of its 10 seconds leaves a stalled `stat` one second, so the real
    /// connection starts 10 seconds after the probe began, not 19. A prompt
    /// answer after the same slow connect still counts.
    #[tokio::test(start_paused = true)]
    async fn the_probe_connect_and_stat_share_one_deadline() {
        let slow = |stat| {
            let mut provider = ProbeProvider::scripted(stat);
            provider.connect_takes = PROBE_DEADLINE - Duration::from_secs(1);
            provider
        };
        let started = tokio::time::Instant::now();
        assert_eq!(discover(&mut slow(StatScript::Stalls)).await, None);
        assert_eq!(started.elapsed(), PROBE_DEADLINE);
        assert_eq!(discover(&mut slow(StatScript::Dir)).await, Some(true));
    }

    /// The stored answers are ordered by the counter the probe read with its
    /// profile, never by a clock: of two probes that read the same profile,
    /// the one that records first stays and the other, whatever it saw and
    /// however late it finishes, is not written; a probe that reads the
    /// profile after a record wins over it. A writer that sends an older or
    /// no counter (a GUI list read earlier) never moves it back, and one that
    /// changes the answer moves it on, so a probe that read before that
    /// write does not overwrite it either.
    #[test]
    fn an_answer_recorded_after_the_probe_read_is_never_overwritten() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::an_answer_recorded_after_the_probe_read_is_never_overwritten",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav order fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav order fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        // No account: the legacy list is the only list.
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let stored = || {
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            profiles[0].clone()
        };
        let answer = |p: &Value| (p[FIELD].clone(), p[GENERATION].clone());
        // Two probes read the same profile. The one that records first (the
        // folder is gone) stays; the other finishes late with the "present"
        // it saw earlier and is not written: the stored answer won.
        assert_eq!(record(&store, None, &profile, false), Ok(Recorded::Written));
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(1)));
        assert_eq!(
            record(&store, None, &profile, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(1)));
        // A probe that read the profile after that record wins over it.
        let read_later = stored();
        assert_eq!(
            record(&store, None, &read_later, true),
            Ok(Recorded::Written)
        );
        assert_eq!(answer(&stored()), (Value::from("present"), Value::from(2)));
        // A writer that sends an older counter, or none, with the same
        // answer leaves it where it is.
        let before = vec![stored()];
        for sent in [Some(1), None] {
            let mut written = vec![stored()];
            match sent {
                Some(n) => written[0][GENERATION] = Value::from(n),
                None => {
                    written[0].as_object_mut().unwrap().remove(GENERATION);
                }
            }
            forget_moved_answers(&before, &mut written);
            assert_eq!(
                answer(&written[0]),
                (Value::from("present"), Value::from(2))
            );
        }
        // One that changes the answer moves it on: a probe that read before
        // that write is not written over it.
        let mut changed = vec![stored()];
        changed[0][FIELD] = Value::from("absent");
        changed[0].as_object_mut().unwrap().remove(GENERATION);
        forget_moved_answers(&before, &mut changed);
        assert_eq!(answer(&changed[0]), (Value::from("absent"), Value::from(3)));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&changed).unwrap(),
            )
            .unwrap();
        assert_eq!(
            record(&store, None, &read_later, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        // A probe that confirms the stored answer moves the counter on too:
        // two probes read "absent"; the first sees it again and records it,
        // the second finishes late with the "present" it saw before that, and
        // the newer confirmation stays.
        let confirmed = stored();
        assert_eq!(
            record(&store, None, &confirmed, false),
            Ok(Recorded::Written)
        );
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(4)));
        assert_eq!(
            record(&store, None, &confirmed, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(4)));
        CredentialStore::clear_cache();
    }

    /// A prompt, certain answer while another writer holds the profile list:
    /// the connect (the CLI's and the MCP pool's foreground settle) waits for
    /// the write at most [`RECORD_WAIT`], goes on with its answer marked
    /// unsaved, and the write lands once the list is free (review on #1712).
    #[test]
    fn a_held_profile_list_delays_the_connect_at_most_the_record_wait() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_held_profile_list_delays_the_connect_at_most_the_record_wait",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav wait fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav wait fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Missing);
            let mut mine = profile.clone();
            let started = std::time::Instant::now();
            let settled = settle_on(&mut provider, &store, None, &mut mine).await;
            let waited = started.elapsed();
            // The test lock wait is 300 ms; the connect waited the record
            // wait only.
            assert!(
                waited >= RECORD_WAIT && waited < Duration::from_millis(250),
                "{waited:?}"
            );
            assert_eq!(settled.answer, Some(false));
            assert_eq!(mine[FIELD], Value::from("absent"));
            assert!(settled.unsaved.is_some(), "{settled:?}");
            drop(held);
            let landed = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let raw = store.get("config_server_profiles").unwrap();
                    let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                    if profiles[0][FIELD] == "absent" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert!(landed.is_ok(), "the certain answer never landed");
        });
        CredentialStore::clear_cache();
    }

    /// A probe whose answer lost to one recorded after it read its profile
    /// opens with the winning answer, not its own (review on #1712): the
    /// approval check and the start folder read the stored answer.
    #[tokio::test]
    async fn a_probe_that_lost_opens_with_the_winning_answer() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_probe_that_lost_opens_with_the_winning_answer",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav winner fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav winner fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({}));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        // Another connection records "present" while this probe (which read
        // the profile before it) still runs and then sees no folder.
        assert_eq!(record(&store, None, &profile, true), Ok(Recorded::Written));
        let mut mine = profile.clone();
        let mut provider = ProbeProvider::scripted(StatScript::Missing);
        let settled = settle_on(&mut provider, &store, None, &mut mine).await;
        assert_eq!(settled.answer, Some(true));
        assert_eq!(mine[FIELD], Value::from("present"));
        assert!(!settled.moved && settled.unsaved.is_none());
        CredentialStore::clear_cache();
    }

    /// In an account's list, where every write passes through
    /// [`keep_generations`], a probe that confirms the stored answer moves the
    /// counter on: a probe that read the profile before that confirmation
    /// and saw the opposite is not written over it (review on #1712).
    #[test]
    fn a_confirmed_answer_in_an_account_outranks_an_older_probe() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_confirmed_answer_in_an_account_outranks_an_older_probe",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav confirm fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav confirm fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let conn = users::open_or_init_cli().unwrap();
        let owner = users::get_active_user(&conn)
            .unwrap()
            .expect("first account");
        let profile = candidate(serde_json::json!({}));
        users::cli_replace_server_profiles_for_user(
            &store,
            owner.id,
            std::slice::from_ref(&profile),
        )
        .unwrap();
        let stored = || {
            let profiles = users::mcp_list_server_profiles(&store, Some(owner.id)).unwrap();
            let p = profiles
                .into_iter()
                .find(|p| p["id"] == "srv_probe")
                .unwrap();
            (p[FIELD].clone(), p[GENERATION].clone())
        };
        assert_eq!(
            record(&store, Some(owner.id), &profile, false),
            Ok(Recorded::Written)
        );
        assert_eq!(stored(), (Value::from("absent"), Value::from(1)));
        // Two probes read "absent" at counter 1; the first sees it again.
        let read = users::mcp_list_server_profiles(&store, Some(owner.id))
            .unwrap()
            .into_iter()
            .find(|p| p["id"] == "srv_probe")
            .unwrap();
        assert_eq!(
            record(&store, Some(owner.id), &read, false),
            Ok(Recorded::Written)
        );
        assert_eq!(stored(), (Value::from("absent"), Value::from(2)));
        // The second finishes late with the "present" it saw before.
        assert_eq!(
            record(&store, Some(owner.id), &read, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        assert_eq!(stored(), (Value::from("absent"), Value::from(2)));
        CredentialStore::clear_cache();
    }

    /// A stored credential that names another user than the profile is not
    /// probed: the connection would log in as that user, and its answer would
    /// be stored on a profile that names another account (review on #1712).
    /// The same profile with a credential for its own user is probed.
    #[tokio::test]
    async fn a_credential_for_another_user_is_not_probed() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_credential_for_another_user_is_not_probed",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav user fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav user fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({ "host": "http://127.0.0.1:9/dav" }));
        let config_as = |user: &str| ProviderConfig {
            name: "dav".into(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: "http://127.0.0.1:9/dav".into(),
            port: Some(9),
            username: Some(user.into()),
            password: Some("pw".into()),
            initial_path: Some("/".into()),
            extra: Default::default(),
        };
        let mut other = profile.clone();
        let settled = settle_before_connect(&config_as("b@c.d"), &store, None, &mut other).await;
        assert_eq!(settled, Settled::default());
        assert_eq!(other, profile);
        // Control: the profile's own user is probed (the closed port gives
        // no answer, so nothing is applied).
        let mut own = profile.clone();
        let settled = settle_before_connect(&config_as("a@b.c"), &store, None, &mut own).await;
        assert!(settled.probed, "{settled:?}");
        assert_eq!(settled.answer, None);
        CredentialStore::clear_cache();
    }

    /// A probe whose saved profile moved to another endpoint while it ran
    /// reports the move: its answer is applied to the connection that opened
    /// the old endpoint and is never stored on the profile that now names
    /// another one (review on #1712).
    #[tokio::test]
    async fn a_probe_whose_profile_moved_reports_the_move() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_probe_whose_profile_moved_reports_the_move",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav moved fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav moved fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({}));
        // The profile now names another server URL.
        let edited = candidate(serde_json::json!({ "host": "https://dav.example.test/dav" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![edited.clone()]).unwrap(),
            )
            .unwrap();
        let mut mine = profile.clone();
        let mut provider = ProbeProvider::scripted(StatScript::Dir);
        let settled = settle_on(&mut provider, &store, None, &mut mine).await;
        assert!(settled.moved, "{settled:?}");
        assert_eq!(settled.answer, Some(true));
        assert!(settled.unsaved.is_none(), "{settled:?}");
        let raw = store.get("config_server_profiles").unwrap();
        let stored: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored, vec![edited]);
        CredentialStore::clear_cache();
    }

    /// `settle` on a real store in the isolated fixture child: the certain
    /// answers land in the saved profile and the in-memory one; an error
    /// answer writes nothing and a stored "present" stays "present".
    #[test]
    fn settle_records_only_certain_answers() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::settle_records_only_certain_answers",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav folder fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav folder fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        // No account: the legacy list is the only list (`record` with no
        // captured account writes the legacy owner's list once one exists).
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            async fn run(
                store: &CredentialStore,
                stat: StatScript,
                field: Option<&str>,
            ) -> (Option<bool>, Value, Option<String>) {
                let mut profile = candidate(serde_json::json!({}));
                if let Some(field) = field {
                    profile[FIELD] = Value::from(field);
                }
                store
                    .store(
                        "config_server_profiles",
                        &serde_json::to_string(&vec![profile.clone()]).unwrap(),
                    )
                    .unwrap();
                let mut provider = ProbeProvider::scripted(stat);
                let got = settle_on(&mut provider, store, None, &mut profile)
                    .await
                    .answer;
                let raw = store.get("config_server_profiles").unwrap();
                let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                let stored = profiles[0]
                    .get(FIELD)
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (got, profile, stored)
            }

            // Certain answers: recorded and applied. A directory is "present";
            // a regular file named `dav` and a NotFound are both "absent".
            let (got, profile, stored) = run(&store, StatScript::Dir, None).await;
            assert_eq!(got, Some(true));
            assert_eq!(profile[FIELD], Value::from("present"));
            assert_eq!(stored.as_deref(), Some("present"));
            for stat in [StatScript::File, StatScript::Missing] {
                let (got, profile, stored) = run(&store, stat, Some("present")).await;
                assert_eq!(got, Some(false));
                assert_eq!(profile[FIELD], Value::from("absent"));
                assert_eq!(stored.as_deref(), Some("absent"));
            }

            // An error answer: nothing recorded, nothing applied, a stored
            // "present" stays "present".
            for stat in [
                StatScript::ConnectFails,
                StatScript::AuthFails,
                StatScript::ServerFails,
                StatScript::TimesOut,
            ] {
                let (got, profile, stored) = run(&store, stat, Some("present")).await;
                assert_eq!(got, None);
                assert_eq!(profile[FIELD], Value::from("present"));
                assert_eq!(stored.as_deref(), Some("present"));
            }

            // The endpoint moved while the probe ran: the stored profile
            // names another host, so the answer is not recorded (the
            // in-memory profile still gets it for this connect).
            {
                let mut probed = candidate(serde_json::json!({}));
                probed["host"] = Value::from("https://elsewhere.example/dav");
                store
                    .store(
                        "config_server_profiles",
                        &serde_json::to_string(&vec![candidate(serde_json::json!({}))]).unwrap(),
                    )
                    .unwrap();
                let mut provider = ProbeProvider::scripted(StatScript::Dir);
                let got = settle_on(&mut provider, &store, None, &mut probed)
                    .await
                    .answer;
                assert_eq!(got, Some(true));
                assert_eq!(probed[FIELD], Value::from("present"));
                let raw = store.get("config_server_profiles").unwrap();
                let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                assert!(profiles[0].get(FIELD).is_none());
            }

            // A profile that does not match the old-preset rule is never
            // probed: even a server that would answer "yes" records nothing.
            let mut other = candidate(serde_json::json!({ "initialPath": "/dav/projects" }));
            other["id"] = Value::from("srv_other");
            store
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![other.clone()]).unwrap(),
                )
                .unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Dir);
            assert_eq!(
                settle_on(&mut provider, &store, None, &mut other)
                    .await
                    .answer,
                None
            );
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            assert!(profiles[0].get(FIELD).is_none());
            assert!(other.get(FIELD).is_none());
        });
    }
}
