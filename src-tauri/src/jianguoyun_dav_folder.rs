//! Whether a Jianguoyun account has a real top-level folder named `dav`.
//! See `profile_loader::is_legacy_jianguoyun_dav`: an old-preset profile and
//! a current one that starts in a real `dav` folder are identical in the saved
//! data, so the connect asks the server and saves the answer in the profile.

use serde_json::Value;

use crate::credential_store::CredentialStore;
use crate::providers::StorageProvider;
use crate::user_partitions as users;

/// The derived profile key: "present" or "absent"; missing means unknown.
pub const FIELD: &str = "jianguoyunDavFolder";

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

/// The server's certain answer, or None when there is none: only a `true`
/// or a `false` (a 404 the provider maps to `Ok(false)`) is an answer; any
/// error leaves the stored value as it was.
pub async fn probe(provider: &mut dyn StorageProvider) -> Option<bool> {
    provider.exists("/dav").await.ok()
}

/// Set the field on an in-memory profile.
pub fn apply(profile: &mut Value, present: bool) {
    profile[FIELD] = Value::from(if present { "present" } else { "absent" });
}

/// Store the answer in the saved profile `profile_id`: the same list writer
/// and lock as `profile_auth::materialize_github_metadata`
/// (`src-tauri/src/profile_auth.rs`): `users::cli_update_server_profiles_for_user`
/// for a user account, else the legacy `config_server_profiles` list under
/// `users::ProfileListLock`.
pub fn record(
    store: &CredentialStore,
    user_id: Option<i64>,
    profile_id: &str,
    present: bool,
) -> Result<(), String> {
    let write = |profiles: &mut Vec<Value>| {
        let Some(profile) = profiles
            .iter_mut()
            .find(|profile| profile.get("id").and_then(|v| v.as_str()) == Some(profile_id))
        else {
            return false;
        };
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
    let answer = probe(provider).await?;
    let profile_id = profile.get("id").and_then(|v| v.as_str()).unwrap_or("");
    if let Err(e) = record(store, user_id, profile_id, answer) {
        tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
    }
    apply(profile, answer);
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{ProviderError, ProviderType, RemoteEntry};
    use async_trait::async_trait;

    /// The smallest provider the probe needs: `exists` answers what the test
    /// scripts, everything else is unreachable.
    struct ProbeProvider {
        answer: Result<bool, ProviderError>,
        cds: Vec<String>,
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
        async fn stat(&mut self, _p: &str) -> Result<RemoteEntry, ProviderError> {
            Err(ProviderError::NotFound(_p.to_string()))
        }
        async fn size(&mut self, _p: &str) -> Result<u64, ProviderError> {
            Err(ProviderError::NotFound(_p.to_string()))
        }
        async fn exists(&mut self, _p: &str) -> Result<bool, ProviderError> {
            match &self.answer {
                Ok(v) => Ok(*v),
                Err(e) => Err(match e {
                    ProviderError::NotFound(p) => ProviderError::NotFound(p.clone()),
                    ProviderError::ConnectionFailed(m) => {
                        ProviderError::ConnectionFailed(m.clone())
                    }
                    ProviderError::AuthenticationFailed(m) => {
                        ProviderError::AuthenticationFailed(m.clone())
                    }
                    _ => ProviderError::ServerError("scripted".into()),
                }),
            }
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
        let mut yes = ProbeProvider {
            answer: Ok(true),
            cds: vec![],
        };
        assert_eq!(probe(&mut yes).await, Some(true));
        let mut no = ProbeProvider {
            answer: Ok(false),
            cds: vec![],
        };
        assert_eq!(probe(&mut no).await, Some(false));
        for answer in [
            Err(ProviderError::ConnectionFailed("down".into())),
            Err(ProviderError::AuthenticationFailed("denied".into())),
            Err(ProviderError::ServerError("500".into())),
            Err(ProviderError::Timeout),
        ] {
            let mut provider = ProbeProvider {
                answer,
                cds: vec![],
            };
            assert_eq!(probe(&mut provider).await, None);
        }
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
                answer: Result<bool, ProviderError>,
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
                let mut provider = ProbeProvider {
                    answer,
                    cds: vec![],
                };
                let got = settle(&mut provider, store, None, &mut profile).await;
                let raw = store.get("config_server_profiles").unwrap();
                let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                let stored = profiles[0]
                    .get(FIELD)
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (got, profile, stored)
            }

            // Certain answers: recorded and applied.
            let (got, profile, stored) = run(&store, Ok(true), None).await;
            assert_eq!(got, Some(true));
            assert_eq!(profile[FIELD], Value::from("present"));
            assert_eq!(stored.as_deref(), Some("present"));
            let (got, profile, stored) = run(&store, Ok(false), Some("present")).await;
            assert_eq!(got, Some(false));
            assert_eq!(profile[FIELD], Value::from("absent"));
            assert_eq!(stored.as_deref(), Some("absent"));

            // An error answer: nothing recorded, nothing applied, a stored
            // "present" stays "present".
            for answer in [
                Err(ProviderError::ConnectionFailed("down".into())),
                Err(ProviderError::AuthenticationFailed("denied".into())),
            ] {
                let (got, profile, stored) = run(&store, answer, Some("present")).await;
                assert_eq!(got, None);
                assert_eq!(profile[FIELD], Value::from("present"));
                assert_eq!(stored.as_deref(), Some("present"));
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
            let mut provider = ProbeProvider {
                answer: Ok(true),
                cds: vec![],
            };
            assert_eq!(settle(&mut provider, &store, None, &mut other).await, None);
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            assert!(profiles[0].get(FIELD).is_none());
            assert!(other.get(FIELD).is_none());
        });
    }
}
