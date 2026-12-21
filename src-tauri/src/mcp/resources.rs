//! MCP resource definitions and handlers
//!
//! 5 resources:
//! - `aeroftp://profiles`: catalog of saved profiles (no credentials)
//! - `aeroftp://profiles/status`: vault availability status
//! - `aeroftp://profiles/{id}`: individual profile detail
//! - `aeroftp://capabilities`: supported protocols and transfer capabilities
//! - `aeroftp://connections`: active pooled connections and their state

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::mcp::pool::ConnectionPool;
use crate::providers::ProviderType;
use serde_json::{json, Value};

/// Build the resource list for `resources/list`.
pub fn resource_list(profiles: &[Value], vault_error: &Option<String>) -> Vec<Value> {
    let mut resources = vec![
        json!({
            "uri": "aeroftp://profiles",
            "name": "AeroFTP saved profiles",
            "description": "Safe list of saved AeroFTP profiles without credentials",
            "mimeType": "application/json",
        }),
        json!({
            "uri": "aeroftp://profiles/status",
            "name": "AeroFTP profiles status",
            "description": "Availability status for saved profile resources",
            "mimeType": "application/json",
        }),
        json!({
            "uri": "aeroftp://capabilities",
            "name": "AeroFTP protocol capabilities",
            "description": "Supported protocols with transfer capability limits",
            "mimeType": "application/json",
        }),
        json!({
            "uri": "aeroftp://connections",
            "name": "AeroFTP active connections",
            "description": "Currently pooled server connections and their idle status",
            "mimeType": "application/json",
        }),
    ];

    // Individual profile resources
    for profile in profiles {
        let name = profile
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("unnamed");
        let id = profile.get("id").and_then(|v| v.as_str()).unwrap_or(name);
        resources.push(json!({
            "uri": format!("aeroftp://profiles/{}", id),
            "name": format!("AeroFTP profile: {}", name),
            "description": format!("Saved AeroFTP profile for {}", name),
            "mimeType": "application/json",
        }));
    }

    let _ = vault_error; // used for context, not filtered here
    resources
}

/// Resource templates for `resources/templates/list` (MCP 2024-11-05).
pub fn resource_templates() -> Vec<Value> {
    vec![json!({
        "uriTemplate": "aeroftp://profiles/{profile_id}",
        "name": "AeroFTP profile by ID",
        "description": "Look up a specific saved server profile by its ID",
        "mimeType": "application/json",
    })]
}

/// The saved profiles as the server last read them successfully, shared
/// across requests so a failed live read can still report the last good
/// view (marked stale) instead of falling back to the startup snapshot
/// as if it were current (review on #1712, comments 4893376647 and
/// 4893376634).
pub struct ProfileView {
    last_good: std::sync::Mutex<Option<Vec<Value>>>,
    /// Where the live profiles come from: the vault for the server, an
    /// injected list for a test that must not depend on whichever vault
    /// another test left open (review on #1712).
    loader: ProfileLoader,
}

type ProfileLoader = Box<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;

impl ProfileView {
    pub fn new() -> Self {
        Self::with_loader(super::load_safe_profiles)
    }

    /// A view whose live read is `loader`.
    pub fn with_loader(
        loader: impl Fn() -> Result<Vec<Value>, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            last_good: std::sync::Mutex::new(None),
            loader: Box::new(loader),
        }
    }

    /// The live read of this view.
    pub fn load(&self) -> Result<Vec<Value>, String> {
        (self.loader)()
    }

    /// The saved profiles read now, or the last good ones when they cannot
    /// be read (a vault closed since): the second return is `true` exactly
    /// when the read failed and cached data is being shown, so callers can
    /// mark it stale instead of reporting it as current. A successful read
    /// becomes the new last-good view.
    pub fn current(
        &self,
        snapshot: &[Value],
        read: impl FnOnce() -> Result<Vec<Value>, String>,
    ) -> (Vec<Value>, bool) {
        match read() {
            Ok(fresh) => {
                *self
                    .last_good
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fresh.clone());
                (fresh, false)
            }
            Err(_) => {
                let cached = self
                    .last_good
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .unwrap_or_else(|| snapshot.to_vec());
                (cached, true)
            }
        }
    }
}

impl Default for ProfileView {
    fn default() -> Self {
        Self::new()
    }
}

/// What a profile resource says about its own freshness: the live read
/// outcome is the source of the status, and a failed live read is `stale`
/// with a fixed sentence that claims only what the code can establish,
/// never the raw vault error (which can carry paths and key names).
fn profile_freshness(stale: bool) -> (&'static str, Value) {
    if stale {
        (
            "stale",
            json!("Profiles could not be read now; showing the last ones read."),
        )
    } else {
        ("ok", Value::Null)
    }
}

/// Read a resource by URI. Returns `Some((mime, text))` or `None` if not found.
/// The profile resources read the saved profiles as they are now
/// ([`ProfileView::current`]), so a value a connect changed since the server
/// started (the start folder a Jianguoyun `dav` answer chooses) is the one
/// reported, never the startup snapshot `profiles`.
pub async fn read_resource(
    uri: &str,
    view: &ProfileView,
    profiles: &[Value],
    _vault_error: &Option<String>,
    pool: &ConnectionPool,
) -> Option<(String, String)> {
    read_resource_with_loader(uri, view, profiles, pool, &|| view.load()).await
}

/// [`read_resource`] with the profile loader injected, for tests that need
/// the live read to fail and then succeed again (comment 4893376647).
pub(crate) async fn read_resource_with_loader(
    uri: &str,
    view: &ProfileView,
    profiles: &[Value],
    pool: &ConnectionPool,
    loader: &(dyn Fn() -> Result<Vec<Value>, String> + Sync),
) -> Option<(String, String)> {
    let mime = "application/json".to_string();
    let (current, stale) = if uri.starts_with("aeroftp://profiles") {
        view.current(profiles, loader)
    } else {
        (profiles.to_vec(), false)
    };
    let profiles = current.as_slice();
    let (status, error) = profile_freshness(stale);

    if uri == "aeroftp://profiles" {
        let text = serde_json::to_string_pretty(&json!({
            "status": status,
            "stale": stale,
            "error": error,
            "profiles": profiles
                .iter()
                .map(profile_with_transfer_capabilities)
                .collect::<Vec<_>>(),
        }))
        .unwrap_or_default();
        return Some((mime, text));
    }

    if uri == "aeroftp://profiles/status" {
        let text = serde_json::to_string_pretty(&json!({
            "status": status,
            "stale": stale,
            "error": error,
            "count": profiles.len(),
        }))
        .unwrap_or_default();
        return Some((mime, text));
    }

    if uri == "aeroftp://capabilities" {
        let text = serde_json::to_string_pretty(&capabilities()).unwrap_or_default();
        return Some((mime, text));
    }

    if uri == "aeroftp://connections" {
        let conns = pool.status().await;
        let text = serde_json::to_string_pretty(&json!({
            "connections": conns,
            "count": conns.len(),
            "max_pool_size": pool.max_size(),
            "idle_timeout_secs": pool.idle_timeout().as_secs(),
        }))
        .unwrap_or_default();
        return Some((mime, text));
    }

    if let Some(profile_id) = uri.strip_prefix("aeroftp://profiles/") {
        let profile = profiles
            .iter()
            .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(profile_id));
        return profile.map(|p| {
            let mut detail = profile_with_transfer_capabilities(p);
            if stale {
                detail["stale"] = json!(true);
                detail["status"] = json!(status);
                detail["error"] = error;
            }
            (
                mime,
                serde_json::to_string_pretty(&detail).unwrap_or_default(),
            )
        });
    }

    None
}

/// Protocol capabilities matrix.
fn capabilities() -> Value {
    let protocols = vec![
        proto_cap("FTP", ProviderType::Ftp),
        proto_cap("FTPS", ProviderType::Ftps),
        proto_cap("SFTP", ProviderType::Sftp),
        proto_cap("SCP", ProviderType::Scp),
        proto_cap("WebDAV", ProviderType::WebDav),
        proto_cap("S3", ProviderType::S3),
        proto_cap("Google Drive", ProviderType::GoogleDrive),
        proto_cap("Dropbox", ProviderType::Dropbox),
        proto_cap("OneDrive", ProviderType::OneDrive),
        proto_cap("MEGA", ProviderType::Mega),
        proto_cap("Proton Drive", ProviderType::Proton),
        proto_cap("Box", ProviderType::Box),
        proto_cap("pCloud", ProviderType::PCloud),
        proto_cap("Azure Blob", ProviderType::Azure),
        proto_cap("Filen", ProviderType::Filen),
        proto_cap("Internxt", ProviderType::Internxt),
        proto_cap("kDrive", ProviderType::KDrive),
        proto_cap("Jottacloud", ProviderType::Jottacloud),
        proto_cap("DrimeCloud", ProviderType::DrimeCloud),
        proto_cap("FileLu", ProviderType::FileLu),
        proto_cap("Koofr", ProviderType::Koofr),
        proto_cap("OpenDrive", ProviderType::OpenDrive),
        proto_cap("Yandex Disk", ProviderType::YandexDisk),
        proto_cap("GitHub", ProviderType::GitHub),
        proto_cap("GitLab", ProviderType::GitLab),
        proto_cap("Swift", ProviderType::Swift),
        proto_cap("Zoho WorkDrive", ProviderType::ZohoWorkdrive),
        proto_cap("4shared", ProviderType::FourShared),
        proto_cap("Google Photos", ProviderType::GooglePhotos),
        proto_cap("Immich", ProviderType::Immich),
        proto_cap("Twake Drive", ProviderType::Twake),
        proto_cap("ImageKit", ProviderType::ImageKit),
        proto_cap("Uploadcare", ProviderType::Uploadcare),
        proto_cap("Backblaze B2", ProviderType::Backblaze),
        proto_cap("Cloudinary", ProviderType::Cloudinary),
        proto_cap("Dosya", ProviderType::Dosya),
    ];

    json!({
        "total_protocols": protocols.len(),
        "protocols": protocols,
    })
}

fn proto_cap(name: &str, pt: ProviderType) -> Value {
    let feature_key = protocol_feature_key(pt);
    json!({
        "name": name,
        "requires_oauth2": pt.requires_oauth2(),
        "encrypted": pt.uses_encryption(),
        "transfer_capabilities": {
            "status": "ok",
            "source": "protocol_defaults",
            "capabilities": crate::agent_session::transfer_capabilities_for_provider_type(
                pt,
                feature_key,
            ),
        },
    })
}

fn protocol_feature_key(pt: ProviderType) -> &'static str {
    match pt {
        ProviderType::Ftp => "ftp",
        ProviderType::Ftps => "ftps",
        ProviderType::Sftp => "sftp",
        ProviderType::Scp => "scp",
        ProviderType::WebDav => "webdav",
        ProviderType::S3 => "s3",
        ProviderType::AeroCloud => "aerocloud",
        ProviderType::GoogleDrive => "googledrive",
        ProviderType::Dropbox => "dropbox",
        ProviderType::OneDrive => "onedrive",
        ProviderType::Mega => "mega",
        ProviderType::Proton => "proton",
        ProviderType::Box => "box",
        ProviderType::PCloud => "pcloud",
        ProviderType::Azure => "azure",
        ProviderType::Filen => "filen",
        ProviderType::FourShared => "fourshared",
        ProviderType::ZohoWorkdrive => "zohoworkdrive",
        ProviderType::Internxt => "internxt",
        ProviderType::KDrive => "kdrive",
        ProviderType::Jottacloud => "jottacloud",
        ProviderType::DrimeCloud => "drime",
        ProviderType::FileLu => "filelu",
        ProviderType::Koofr => "koofr",
        ProviderType::OpenDrive => "opendrive",
        ProviderType::YandexDisk => "yandexdisk",
        ProviderType::GitHub => "github",
        ProviderType::GitLab => "gitlab",
        ProviderType::Swift => "swift",
        ProviderType::GooglePhotos => "googlephotos",
        ProviderType::Immich => "immich",
        ProviderType::Twake => "twake",
        ProviderType::ImageKit => "imagekit",
        ProviderType::Uploadcare => "uploadcare",
        ProviderType::Backblaze => "backblaze",
        ProviderType::Cloudinary => "cloudinary",
        ProviderType::Dosya => "dosya",
        // Synthetic local mount provider; never reaches the MCP protocol table.
        ProviderType::AeroVaultMount => "aerovaultmount",
        ProviderType::Peer => "peer",
        ProviderType::Mtp => "mtp",
        ProviderType::Local => "local",
    }
}

fn profile_with_transfer_capabilities(profile: &Value) -> Value {
    let mut enriched = profile.clone();
    let protocol = profile
        .get("protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    enriched["transfer_capabilities"] =
        crate::agent_session::transfer_capabilities_block(protocol, None, "profile_defaults");
    enriched
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile resource reports the start folder the saved profile opens
    /// at now: read before a Jianguoyun `dav` answer is saved it is the
    /// account root, read after it the real `dav` folder, though the server
    /// started (and took its snapshot) before the answer (review on #1712).
    #[tokio::test]
    async fn a_profile_resource_reports_the_start_folder_saved_since_startup() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::resources::tests::a_profile_resource_reports_the_start_folder_saved_since_startup",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        let _guard = crate::user_partitions::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic mcp resource fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic mcp resource fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = json!({
            "id": "srv_dav", "name": "dav", "protocol": "webdav", "providerId": "jianguoyun",
            "host": "https://dav.jianguoyun.com/dav", "username": "a@b.c", "initialPath": "/dav/",
        });
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let snapshot = super::super::load_safe_profiles().unwrap();
        let view = ProfileView::new();
        let pool = ConnectionPool::new(1, std::time::Duration::from_secs(60));
        let start_folder =
            |text: String| serde_json::from_str::<Value>(&text).unwrap()["startFolder"].clone();
        let read = || async {
            read_resource("aeroftp://profiles/srv_dav", &view, &snapshot, &None, &pool)
                .await
                .unwrap()
                .1
        };
        assert_eq!(start_folder(read().await), json!("/"));
        assert_eq!(
            crate::jianguoyun_dav_folder::record(&store, None, &profile, true),
            Ok(crate::jianguoyun_dav_folder::Recorded::Written)
        );
        assert_eq!(start_folder(read().await), json!("/dav/"));
        let list = read_resource("aeroftp://profiles", &view, &snapshot, &None, &pool)
            .await
            .unwrap()
            .1;
        assert_eq!(
            serde_json::from_str::<Value>(&list).unwrap()["profiles"][0]["startFolder"],
            json!("/dav/")
        );
        // A vault that cannot be read now leaves the last good view (the
        // `/dav/` one just read), marked stale, not the startup snapshot.
        let (stale_view, stale) = view.current(&snapshot, || Err("closed".to_string()));
        assert!(stale);
        assert_eq!(stale_view[0]["startFolder"], json!("/dav/"));
        CredentialStore::clear_cache();
    }

    /// A failed live read after a successful refresh is reported stale, not
    /// `status: ok` from the startup result, and leaks no raw vault error;
    /// the next successful read is current again (review on #1712, comment
    /// 4893376647).
    #[tokio::test]
    async fn a_failed_live_read_is_stale_not_ok_and_recovers() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::resources::tests::a_failed_live_read_is_stale_not_ok_and_recovers",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        let _guard = crate::user_partitions::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic mcp resource fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic mcp resource fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = json!({
            "id": "srv_dav", "name": "dav", "protocol": "webdav", "providerId": "jianguoyun",
            "host": "https://dav.jianguoyun.com/dav", "username": "a@b.c", "initialPath": "/dav/",
        });
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let snapshot = super::super::load_safe_profiles().unwrap();
        assert_eq!(snapshot[0]["startFolder"], json!("/"));
        crate::jianguoyun_dav_folder::record(&store, None, &profile, true).unwrap();
        let view = ProfileView::new();
        let pool = ConnectionPool::new(1, std::time::Duration::from_secs(60));
        // One loader whose answer the test switches: fresh, failing, fresh.
        let mode = std::sync::atomic::AtomicU8::new(0);
        macro_rules! read_with_mode {
            ($uri:literal) => {{
                let loader = || match mode.load(std::sync::atomic::Ordering::SeqCst) {
                    1 => Err(
                        "vault exploded at /home/someone/secret-vault.db key aerocrypt_overlay_pw_x"
                            .to_string(),
                    ),
                    _ => super::super::load_safe_profiles(),
                };
                read_resource_with_loader($uri, &view, &snapshot, &pool, &loader)
                    .await
                    .unwrap()
                    .1
            }};
        }

        // Successful refresh to `/dav/`: current and ok.
        let fresh = serde_json::from_str::<Value>(&read_with_mode!("aeroftp://profiles")).unwrap();
        assert_eq!(fresh["status"], json!("ok"), "{fresh}");
        assert_eq!(fresh["stale"], json!(false), "{fresh}");
        assert_eq!(
            fresh["profiles"][0]["startFolder"],
            json!("/dav/"),
            "{fresh}"
        );

        // Failed live read: stale, last good view, no raw vault error text.
        mode.store(1, std::sync::atomic::Ordering::SeqCst);
        let stale_text = read_with_mode!("aeroftp://profiles");
        let stale = serde_json::from_str::<Value>(&stale_text).unwrap();
        assert_eq!(stale["status"], json!("stale"), "{stale}");
        assert_eq!(stale["stale"], json!(true), "{stale}");
        assert_eq!(
            stale["error"],
            json!("Profiles could not be read now; showing the last ones read."),
            "{stale}"
        );
        assert_eq!(
            stale["profiles"][0]["startFolder"],
            json!("/dav/"),
            "{stale}"
        );
        assert!(!stale_text.contains("vault exploded"), "{stale_text}");
        assert!(!stale_text.contains("secret-vault"), "{stale_text}");
        assert!(!stale_text.contains("aerocrypt_overlay_pw"), "{stale_text}");
        let stale_status =
            serde_json::from_str::<Value>(&read_with_mode!("aeroftp://profiles/status")).unwrap();
        assert_eq!(stale_status["status"], json!("stale"), "{stale_status}");
        assert_eq!(stale_status["stale"], json!(true), "{stale_status}");
        assert_eq!(stale_status["count"], json!(1), "{stale_status}");

        let detail =
            serde_json::from_str::<Value>(&read_with_mode!("aeroftp://profiles/srv_dav")).unwrap();
        assert_eq!(detail["stale"], true, "{detail}");
        assert_eq!(detail["startFolder"], "/dav/");
        assert!(!detail.to_string().contains("secret-vault"));

        // Recovery: a successful read is ok and current again.
        mode.store(2, std::sync::atomic::Ordering::SeqCst);
        let recovered =
            serde_json::from_str::<Value>(&read_with_mode!("aeroftp://profiles")).unwrap();
        assert_eq!(recovered["status"], json!("ok"), "{recovered}");
        assert_eq!(recovered["stale"], json!(false), "{recovered}");
        assert_eq!(recovered["error"], Value::Null, "{recovered}");
        assert_eq!(
            recovered["profiles"][0]["startFolder"],
            json!("/dav/"),
            "{recovered}"
        );
        let recovered_detail =
            serde_json::from_str::<Value>(&read_with_mode!("aeroftp://profiles/srv_dav")).unwrap();
        assert!(recovered_detail.get("stale").is_none());
        assert_eq!(recovered_detail["startFolder"], "/dav/");
        CredentialStore::clear_cache();
    }

    #[test]
    fn capabilities_resource_includes_transfer_limits() {
        let caps = capabilities();
        let protocols = caps["protocols"].as_array().expect("protocols array");
        let b2 = protocols
            .iter()
            .find(|p| p["name"] == "Backblaze B2")
            .expect("Backblaze B2 protocol entry");
        assert_eq!(b2["transfer_capabilities"]["status"], "ok");
        assert_eq!(
            b2["transfer_capabilities"]["capabilities"]["multipart_upload"],
            "supported"
        );
        assert_eq!(
            b2["transfer_capabilities"]["capabilities"]["max_chunk_slots"],
            4
        );
    }

    #[test]
    fn profile_resource_includes_profile_default_transfer_capabilities() {
        let profile = json!({
            "id": "srv_1",
            "name": "Example",
            "protocol": "sftp",
        });
        let enriched = profile_with_transfer_capabilities(&profile);
        assert_eq!(enriched["transfer_capabilities"]["status"], "ok");
        assert_eq!(
            enriched["transfer_capabilities"]["source"],
            "profile_defaults"
        );
        assert_eq!(
            enriched["transfer_capabilities"]["capabilities"]["strict_concurrent_range_download"],
            "unsupported"
        );
    }
}
