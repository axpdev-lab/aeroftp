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

/// Store the answer in the saved profile `probed` names: the same list
/// writer and lock as `profile_auth::materialize_github_metadata`
/// (`src-tauri/src/profile_auth.rs`): `users::cli_update_server_profiles_for_user`
/// for a user account, else the legacy `config_server_profiles` list under
/// `users::ProfileListLock`. The write happens only while the stored profile
/// still names the endpoint the probe ran against (`providerId`, `host`,
/// `username`, `initialPath`): an edit that landed during the probe makes
/// the answer about another endpoint, so nothing is written.
pub fn record(
    store: &CredentialStore,
    user_id: Option<i64>,
    probed: &Value,
    present: bool,
) -> Result<(), String> {
    let profile_id = probed.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let same_endpoint = |profile: &Value| {
        ["providerId", "host", "username", "initialPath"]
            .iter()
            .all(|key| {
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
        apply(profile, present);
        true
    };
    if let Some(user) = user_id.filter(|id| *id != users::LEGACY_ONLY_ACCOUNT) {
        users::cli_update_server_profiles_for_user(store, user, write)?;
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
    if let Err(e) = record(store, user_id, profile, answer) {
        tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
    }
    apply(profile, answer);
    Some(answer)
}

/// Ask the server, on a short-lived connection at the account root, whether
/// the account has a real top-level `dav` folder, before the real provider
/// is built, so the real provider opens the right root from the start. Only
/// for profiles that need it (`needs_probe`); each phase is bounded by
/// [`PROBE_DEADLINE`]. The caller recomputes the start folder from the
/// (possibly updated) profile afterwards.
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
    let connected = tokio::time::timeout(PROBE_DEADLINE, provider.connect()).await;
    if !matches!(connected, Ok(Ok(()))) {
        return None;
    }
    let answer = settle(provider.as_mut(), store, user_id, profile).await;
    let _ = provider.disconnect().await;
    answer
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
    }

    impl ProbeProvider {
        fn scripted(stat: StatScript) -> Self {
            Self { stat, cds: vec![] }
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
        users::init_or_migrate_cli(&store).unwrap();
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
