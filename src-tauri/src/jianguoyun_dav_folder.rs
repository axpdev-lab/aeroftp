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

/// When the stored answer was observed (milliseconds since the Unix epoch,
/// the moment its `stat` answered), so a probe that answered earlier never
/// overwrites one that answered later ([`record`]). Written only by
/// `record`: an export does not carry it and an import never writes it, so
/// an answer without one is older than any observation.
pub const OBSERVED_AT: &str = "jianguoyunDavFolderObservedAt";

/// Now, as an [`OBSERVED_AT`] value.
fn observed_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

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
/// the type unread, whatever it holds. A `NotFound` is a certain "no folder",
/// and any other error leaves the stored value as it was.
pub async fn probe(provider: &mut dyn StorageProvider) -> Option<bool> {
    match provider.stat("/dav").await {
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

/// The endpoint an answer is about: the server URL, the port the connection
/// uses ([`endpoint_port`]) and the user name. Every check that ties an
/// answer to an endpoint compares this one value: [`forget_moved_answers`],
/// [`record`] and the GUI settle (`user_partitions::SettleEndpoint`).
pub fn endpoint_of(profile: &Value) -> (Option<&str>, Option<u64>, Option<&str>) {
    let host = profile.get("host").and_then(Value::as_str);
    (
        host,
        endpoint_port(host, profile.get("port").and_then(Value::as_u64)),
        profile.get("username").and_then(Value::as_str),
    )
}

/// The port part of an endpoint, as `WebDavConfig::from_provider_config`
/// uses the separate port field: a server URL with a scheme names its own
/// port and the field is ignored (`None` here); a URL without one is joined
/// to the field, a missing or zero field being the default 443 the
/// Jianguoyun preset uses. So a profile saved without a port and the connect
/// parameters that fill in 443 name one endpoint. `connectEndpoint` in
/// `src/utils/legacyStartFolder.ts` is its GUI twin.
pub fn endpoint_port(host: Option<&str>, port: Option<u64>) -> Option<u64> {
    match host {
        Some(host) if !host.contains("://") => Some(port.filter(|p| *p != 0).unwrap_or(443)),
        _ => None,
    }
}

/// Drops an answer a profile carried over from another endpoint. A write that
/// moves a saved profile to another server URL, port or user (a GUI or CLI edit)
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
                object.remove(OBSERVED_AT);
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

/// Store the answer in the saved profile `probed` names, in the list it was
/// read from: `users::cli_update_server_profiles_for_user` for a user account
/// (the legacy owner's for a connection that began with no account, once
/// accounts exist), else the legacy `config_server_profiles` list under
/// `users::ProfileListLock`. An answer observed before the one stored
/// ([`OBSERVED_AT`]) is not written. The write happens only while the stored profile
/// still names the endpoint the probe ran against ([`endpoint_of`] plus
/// `providerId` and `initialPath`): an edit that landed during the probe makes
/// the answer about another endpoint, so nothing is written.
pub fn record(
    store: &CredentialStore,
    user_id: Option<i64>,
    probed: &Value,
    present: bool,
    observed_at: u64,
) -> Result<(), String> {
    let profile_id = probed.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let same_endpoint = |profile: &Value| {
        endpoint_of(profile) == endpoint_of(probed)
            && ["providerId", "initialPath"].iter().all(|key| {
                profile.get(key).and_then(|v| v.as_str())
                    == probed.get(key).and_then(|v| v.as_str())
            })
    };
    let write = |profiles: &mut Vec<Value>| {
        let Some(profile) = profiles
            .iter_mut()
            .find(|profile| profile.get("id").and_then(|v| v.as_str()) == Some(profile_id))
        else {
            return false;
        };
        if !same_endpoint(profile) {
            tracing::debug!(
                "jianguoyun dav probe: profile {profile_id} changed endpoint during the probe; answer not recorded"
            );
            return false;
        }
        // A probe that answered later already recorded (the same answer
        // or another): this one is older news.
        if profile
            .get(OBSERVED_AT)
            .and_then(Value::as_u64)
            .is_some_and(|stored| stored > observed_at)
        {
            tracing::debug!(
                "jianguoyun dav probe: profile {profile_id} holds a later answer; answer not recorded"
            );
            return false;
        }
        apply(profile, present);
        profile[OBSERVED_AT] = Value::from(observed_at);
        true
    };
    // A connection that began with no account (`None`, or
    // `LEGACY_ONLY_ACCOUNT` from a capture that names it) read its profile
    // from the legacy list; once accounts exist that list is the legacy
    // owner's (`users::captured_list_owner`), so the answer goes there, never
    // to the legacy blob, which then mirrors whichever account is active.
    let target = users::captured_list_owner(user_id.unwrap_or(users::LEGACY_ONLY_ACCOUNT))?;
    if target != users::LEGACY_ONLY_ACCOUNT {
        users::cli_update_server_profiles_for_user(store, target, write)?;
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
    Ok(())
}

/// The single entry point every connect calls before it reads the start
/// folder. Returns the answer (and has already recorded it) or None (nothing
/// written). The in-memory profile gets the field either way the answer is
/// certain, so the rest of this connect reads it too; a failed record still
/// leaves this connect correct and the next one probes again.
pub async fn settle(
    provider: &mut dyn StorageProvider,
    store: &CredentialStore,
    user_id: Option<i64>,
    profile: &mut Value,
) -> Option<bool> {
    if !needs_probe(profile) {
        return None;
    }
    // The probe is best effort: past the deadline it answers "unknown",
    // which writes nothing and leaves the stored value (or the old-preset
    // fallback) to decide the start folder.
    let answer = tokio::time::timeout(PROBE_DEADLINE, probe(provider))
        .await
        .ok()??;
    let observed_at = observed_now();
    if let Err(e) = record(store, user_id, profile, answer, observed_at) {
        tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
    }
    apply(profile, answer);
    Some(answer)
}

/// Ask the server, on a short-lived connection at the account root, whether
/// the account has a real top-level `dav` folder, before the real provider
/// is built, so the real provider opens the right root from the start. Only
/// for profiles that need it (`needs_probe`); the connection and its `stat`
/// share one [`PROBE_DEADLINE`] ([`discover`]). The caller recomputes the
/// start folder from the (possibly updated) profile afterwards.
pub async fn settle_before_connect(
    config: &ProviderConfig,
    store: &CredentialStore,
    user_id: Option<i64>,
    profile: &mut Value,
) -> Option<bool> {
    if !needs_probe(profile) {
        return None;
    }
    let mut probe_config = config.clone();
    probe_config.initial_path = Some("/".to_string());
    let Ok(mut provider) = ProviderFactory::create(&probe_config) else {
        return None;
    };
    let answer = discover(provider.as_mut()).await;
    let observed_at = observed_now();
    let _ = provider.disconnect().await;
    let answer = answer?;
    // A certain answer is recorded after the discovery budget: the write is
    // not part of it (it waits only for another writer of the same list).
    if let Err(e) = record(store, user_id, profile, answer, observed_at) {
        tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
    }
    apply(profile, answer);
    Some(answer)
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
            settle(&mut provider, &store, None, &mut profile).await,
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
                    let answer = settle(&mut provider, &settle_store, None, &mut settled).await;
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
        });
        let raw = store.get("config_server_profiles").unwrap();
        let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(profiles[0][FIELD], Value::from("absent"));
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

        record(&store, Some(users::LEGACY_ONLY_ACCOUNT), &profile, false, 1).unwrap();

        let owners = users::cli_list_server_profiles_for_user(&store, owner.id).unwrap();
        assert_eq!(owners[0][FIELD], Value::from("absent"));
        // A capture of no account at all (`None`, the MCP factory before any
        // account existed) lands in the same list once accounts exist.
        record(&store, None, &profile, true, 2).unwrap();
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

    /// Two probes answer in the reverse order of their observations: the
    /// later observation stays, even when it recorded the value that was
    /// already stored (the earlier probe's "present" must not come back over
    /// a later "absent"). Equal or later observations are written.
    #[test]
    fn an_earlier_observation_never_overwrites_a_later_one() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::an_earlier_observation_never_overwrites_a_later_one",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav order fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav order fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        // No account: the legacy list is the only list.
        let profile = candidate(serde_json::json!({ FIELD: "absent" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let stored = || {
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            (profiles[0][FIELD].clone(), profiles[0][OBSERVED_AT].clone())
        };
        // The later probe (observed at 2000) records the same "absent" first.
        record(&store, None, &profile, false, 2000).unwrap();
        assert_eq!(stored(), (Value::from("absent"), Value::from(2000)));
        // The earlier one (observed at 1000) finishes after it: not written.
        record(&store, None, &profile, true, 1000).unwrap();
        assert_eq!(stored(), (Value::from("absent"), Value::from(2000)));
        // A later observation is.
        record(&store, None, &profile, true, 3000).unwrap();
        assert_eq!(stored(), (Value::from("present"), Value::from(3000)));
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
                let got = settle(&mut provider, store, None, &mut profile).await;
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
                let got = settle(&mut provider, &store, None, &mut probed).await;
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
            assert_eq!(settle(&mut provider, &store, None, &mut other).await, None);
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            assert!(profiles[0].get(FIELD).is_none());
            assert!(other.get(FIELD).is_none());
        });
    }
}
