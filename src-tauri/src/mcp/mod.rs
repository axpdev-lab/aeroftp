//! MCP Server module: Model Context Protocol for AeroFTP
//!
//! Exposes AeroFTP's 27 storage providers via JSON-RPC 2.0 over stdio,
//! compatible with Claude Desktop, Cursor, VS Code, and any MCP client.
//!
//! Architecture:
//! ```text
//! MCP Client (Claude Desktop, Cursor, etc.)
//!       |  JSON-RPC 2.0 (async stdio)
//!       v
//!   McpServer::run()
//!       |
//!   server.rs : request routing, capability negotiation
//!   tools.rs  : 16 curated tools (12 core + 4 extended)
//!   resources.rs: profiles, status, capabilities, connections
//!   prompts.rs: 4 prompt templates
//!   pool.rs   : connection pooling (HashMap<String, Mutex<Box<dyn StorageProvider>>>)
//!   security.rs: path validation, rate limiting, audit logging
//!   transport.rs: async stdio framing
//! ```

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

pub mod notifier;
pub mod pool;
pub mod prompts;
pub mod resources;
pub mod security;
pub mod server;
pub mod tools;
pub mod transport;

use crate::credential_store::CredentialStore;

/// Configuration for the MCP server.
pub struct McpConfig {
    /// Maximum concurrent pooled connections (default: 10).
    pub max_connections: usize,
    /// Idle timeout for pooled connections in seconds (default: 300).
    pub idle_timeout_secs: u64,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            max_connections: 10,
            idle_timeout_secs: 300,
        }
    }
}

/// Top-level MCP server entry point.
///
/// Call `McpServer::new(config).run().await` from the CLI binary.
pub struct McpServer {
    config: McpConfig,
}

impl McpServer {
    pub fn new(config: McpConfig) -> Self {
        Self { config }
    }

    /// Run the MCP server, reading JSON-RPC from stdin and writing to stdout.
    /// Blocks until stdin is closed (EOF) or a fatal error occurs.
    /// Returns exit code (0 = clean shutdown).
    pub async fn run(self) -> i32 {
        // Prime the credential-store cache. Without this step the cache is
        // empty for a freshly-spawned MCP subprocess and every tool call that
        // needs vault credentials returns "Vault not open": even when the
        // user is in auto-unlock keyring mode. If a master password is
        // required and no AEROFTP_MASTER_PASSWORD is set, we fall through
        // with a descriptive vault_error so tools can still report the right
        // reason to the AI client.
        let init_error = match CredentialStore::init() {
            Ok(status) if status == "OK" => None,
            Ok(status) if status == "MASTER_PASSWORD_REQUIRED" => {
                if let Ok(master) = std::env::var("AEROFTP_MASTER_PASSWORD") {
                    // If the vault has 2FA, a TOTP code from AEROFTP_TOTP_CODE is
                    // required (fail-closed). Trimmed; empty is treated as absent.
                    let totp = std::env::var("AEROFTP_TOTP_CODE").ok();
                    let totp = totp.as_deref().map(str::trim).filter(|c| !c.is_empty());
                    match CredentialStore::unlock_with_master(&master, totp) {
                        Ok(()) => None,
                        Err(e) => Some(format!(
                            "Failed to unlock vault with AEROFTP_MASTER_PASSWORD: {}",
                            e
                        )),
                    }
                } else {
                    Some(
                        "Vault requires master password but AEROFTP_MASTER_PASSWORD env var \
                         is not set. MCP tool calls that need credentials will fail."
                            .to_string(),
                    )
                }
            }
            Ok(status) if status == "2FA_REQUIRED" => {
                let totp = std::env::var("AEROFTP_TOTP_CODE").ok();
                let totp = totp.as_deref().map(str::trim).filter(|c| !c.is_empty());
                match CredentialStore::unlock_auto_keyring_with_totp(totp) {
                    Ok(()) => None,
                    Err(e) => Some(format!(
                        "Vault requires AutoKeyring 2FA; set AEROFTP_TOTP_CODE: {}",
                        e
                    )),
                }
            }
            Ok(other) => Some(format!("Unexpected vault init status: {}", other)),
            Err(e) => Some(format!("Vault init failed: {}", e)),
        };

        // Load vault profiles once at startup
        let (profiles, vault_error) = match load_safe_profiles() {
            Ok(p) => (p, init_error),
            Err(e) => {
                // If init itself failed, surface that reason instead of the
                // generic "vault not open" message.
                let combined = match init_error {
                    Some(reason) => reason,
                    None => e,
                };
                (vec![], Some(combined))
            }
        };

        let pool = pool::ConnectionPool::new(
            self.config.max_connections,
            std::time::Duration::from_secs(self.config.idle_timeout_secs),
        );

        let rate_limiter = security::RateLimiter::new();

        let mut srv = server::McpServerCore::new(profiles, vault_error, pool, rate_limiter);
        srv.run().await
    }
}

fn vault_unavailable() -> String {
    let present = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let missing_session = cfg!(target_os = "linux")
        && !present("DBUS_SESSION_BUS_ADDRESS")
        && !present("XDG_RUNTIME_DIR");
    vault_hint(CredentialStore::is_master_mode(), missing_session).to_owned()
}

fn vault_hint(master_mode: bool, missing_linux_session: bool) -> &'static str {
    if master_mode {
        "This MCP process cannot access the vault. Check AEROFTP_MASTER_PASSWORD and restart the MCP server."
    } else if missing_linux_session {
        "This MCP process cannot access the vault. For Linux keyring access, pass DBUS_SESSION_BUS_ADDRESS or XDG_RUNTIME_DIR from the desktop session to the MCP server and restart it."
    } else {
        "This MCP process cannot access the vault. Check the system keyring and vault unlock settings, then restart the MCP server."
    }
}

/// Load safe (no-password) profiles from the cached vault.
pub(crate) fn load_safe_profiles() -> Result<Vec<serde_json::Value>, String> {
    let store = CredentialStore::from_cache().ok_or_else(vault_unavailable)?;
    // MUV-5: list the active user's profiles (env-passphrase unlock supported),
    // keeping the MCP `list_servers` surface consistent with the connect pool;
    // falls back to the legacy blob during the rollout.
    let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)?;

    Ok(profiles.iter().map(safe_profile_record).collect())
}

/// The record `load_safe_profiles` hands on for one saved profile: no secret,
/// and the derived answers in place of the options they were read from.
fn safe_profile_record(p: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": p.get("id").and_then(|v| v.as_str()).unwrap_or(""),
        "name": p.get("name").and_then(|v| v.as_str()).unwrap_or("unnamed"),
        "protocol": p.get("protocol").and_then(|v| v.as_str()).unwrap_or(""),
        // Effective address (`host` or `server` fallback), matching
        // `ServerProfile::from_profile_json` so the record roundtrips the identity.
        "host": crate::profile_loader::profile_server_address(p),
        "port": p.get("port").and_then(|v| v.as_u64()).unwrap_or(0),
        // The name to show, read while the options that tell a Telnyx profile
        // are still here: its API key can be saved as the user name.
        "username": crate::bridge_shared::shown_profile_username(p),
        "initialPath": p.get("initialPath").and_then(|v| v.as_str()).unwrap_or("/"),
        "providerId": p.get("providerId").and_then(|v| v.as_str()).unwrap_or(""),
        // G27: the two DERIVED values, not the raw `aeroCryptOverlay`
        // object. The binding carries `remoteScope`/`localScope`, which
        // describe where a user's encrypted data lives; this record is
        // the safe projection handed to an MCP client, so it gets the
        // answers and not the material they were derived from.
        "cryptOverlay": crate::crypt_overlay_provider::profile_crypt_overlay_kind(p),
        "protocolClass": crate::crypt_overlay_provider::profile_protocol_class(p),
        // Where the sign-in lives, derived from the options this
        // record drops (`profile_auth_state::profile_auth_source`).
        "authSource": crate::profile_auth_state::profile_auth_source(p).as_str(),
        // The options choose the destination too: their digest, so the
        // connection identity of a rebuilt profile is the full one's.
        "destination": crate::ai_core::credential_provider::profile_destination(p),
        // Where the connection opens, from fields this record drops (the
        // Jianguoyun `dav` answer, the crypt binding).
        "startFolder": crate::profile_loader::profile_start_folder(p),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn vault_hint_matches_unlock_mode_and_session() {
        let missing = super::vault_hint(false, true);
        assert!(missing.contains("DBUS_SESSION_BUS_ADDRESS or XDG_RUNTIME_DIR"));
        assert!(!missing.contains("MASTER_PASSWORD"));
        let normal = super::vault_hint(false, false);
        assert!(!normal.contains("DBUS_SESSION_BUS_ADDRESS"));
        assert!(!normal.contains("MASTER_PASSWORD"));
        for missing_session in [true, false] {
            let master = super::vault_hint(true, missing_session);
            assert!(master.contains("AEROFTP_MASTER_PASSWORD"));
            assert!(!master.contains("DBUS_SESSION_BUS_ADDRESS"));
        }
    }

    /// The safe record drops the options, so every answer derived from them
    /// must travel in it: an MCP client reads `auth_state` from a profile
    /// rebuilt from this record, and must get what the full profile says.
    #[test]
    fn the_safe_record_keeps_where_each_sign_in_lives() {
        for profile in [
            json!({"id": "a", "protocol": "proton", "options": {"proton_mode": "native"}}),
            json!({"id": "b", "protocol": "proton"}),
            json!({"id": "c", "protocol": "mega", "options": {"mega_mode": "megacmd"}}),
            json!({"id": "d", "protocol": "sftp", "options": {"private_key_path": "/k"}}),
            json!({"id": "e", "protocol": "webdav", "options": {"anonymous": true}}),
            json!({"id": "f", "protocol": "ftp", "username": "alice"}),
        ] {
            let rebuilt = crate::ai_core::credential_provider::ServerProfile::from_profile_json(
                &super::safe_profile_record(&profile),
            )
            .expect("profile");
            assert_eq!(
                rebuilt.auth_source,
                crate::profile_auth_state::profile_auth_source(&profile),
                "{profile}"
            );
        }
    }

    /// The safe record drops the options but keeps where they point: a
    /// profile rebuilt from it has the full profile's destination, so a
    /// bucket or region edit changes its identity as it does the full one's,
    /// and no option value travels in the record.
    #[test]
    fn the_safe_record_keeps_the_destination_without_the_options() {
        let profile = json!({"id": "s", "name": "lab", "protocol": "s3", "host": "s3.example.com",
            "options": {"bucket": "sentinel-bucket", "region": "eu-west-1"}});
        let record = super::safe_profile_record(&profile);
        let full = crate::ai_core::credential_provider::ServerProfile::from_profile_json(&profile)
            .expect("profile");
        let rebuilt =
            crate::ai_core::credential_provider::ServerProfile::from_profile_json(&record)
                .expect("profile");
        assert!(!full.destination.is_empty());
        assert_eq!(rebuilt.destination, full.destination);
        assert!(!record.to_string().contains("sentinel-bucket"), "{record}");
    }

    /// The safe record drops the Jianguoyun `dav` answer but keeps the start
    /// folder it chooses: an approval computed from the record names the
    /// folder the pool opens, so an answer that moves it is seen as a change.
    #[test]
    fn the_safe_record_keeps_the_start_folder_the_dav_answer_chooses() {
        let profile = |answer: &str| {
            json!({"id": "j", "name": "jg", "protocol": "webdav", "providerId": "jianguoyun",
                "host": "https://dav.jianguoyun.com/dav", "username": "a@b.c",
                "initialPath": "/dav/", crate::jianguoyun_dav_folder::FIELD: answer})
        };
        let identity = |answer: &str| {
            let full = profile(answer);
            let rebuilt = crate::ai_core::credential_provider::ServerProfile::from_safe_record(
                &super::safe_profile_record(&full),
            )
            .expect("profile");
            assert_eq!(
                rebuilt.connection_identity(),
                crate::ai_core::credential_provider::profile_identity(&full).unwrap()
            );
            rebuilt.connection_identity()
        };
        assert_ne!(identity("present"), identity("absent"));
        // A saved or imported profile that carries a `startFolder` of its own
        // does not choose the identity's start folder: it is derived.
        let mut forged = profile("present");
        forged["startFolder"] = json!("/");
        let raw = crate::ai_core::credential_provider::ServerProfile::from_profile_json(&forged)
            .expect("profile");
        assert_eq!(raw.start_folder, "/dav/");
        assert_eq!(
            crate::ai_core::credential_provider::profile_identity(&forged),
            crate::ai_core::credential_provider::profile_identity(&profile("present"))
        );
    }

    /// The record writes a default for a field the saved profile leaves out,
    /// so a call approved from the list was refused as changed. The profile
    /// is the same one; a start folder or a preset set since is not.
    #[test]
    fn the_safe_record_of_a_profile_with_fields_left_out_keeps_its_identity() {
        use crate::ai_core::credential_provider::{profile_identity, ServerProfile};
        let saved = json!({"id": "p", "name": "plain", "host": "h.example.com"});
        let approved = ServerProfile::from_safe_record(&super::safe_profile_record(&saved))
            .expect("profile")
            .connection_identity();
        assert_eq!(Some(&approved), profile_identity(&saved).as_ref());
        for (field, value) in [
            ("initialPath", "/other"),
            ("providerId", "aruba-ftp"),
            ("protocol", "sftp"),
        ] {
            let mut edited = saved.clone();
            edited[field] = json!(value);
            assert_ne!(
                Some(&approved),
                profile_identity(&edited).as_ref(),
                "{field}"
            );
        }
    }

    /// The safe record is what `aeroftp://profiles` hands an MCP client. A
    /// Telnyx profile saved with its API key as the user name, its address
    /// only in the endpoint option, travels with the key's label. The profile
    /// rebuilt from the record keeps the identity of the saved one, so a call
    /// approved for it still runs, and another key is another identity.
    #[test]
    fn the_safe_record_never_carries_a_telnyx_key() {
        use crate::ai_core::credential_provider::{
            approved_target_unchanged, profile_identity, ServerProfile,
        };
        let profile = |key: &str| {
            json!({"id": "t", "name": "telnyx", "protocol": "s3", "host": "",
                "providerId": "custom-s3", "username": key,
                "options": {"endpoint": "https://us-central-1.telnyxcloudstorage.com"}})
        };
        let saved = profile("KEY123");
        let record = super::safe_profile_record(&saved);
        assert_eq!(
            record["username"],
            json!(crate::bridge_shared::telnyx_profile_label("KEY123"))
        );
        assert!(!record.to_string().contains("KEY123"), "{record}");
        let approved = ServerProfile::from_safe_record(&record)
            .expect("profile")
            .connection_identity();
        assert!(!approved.contains("KEY123"), "{approved}");
        assert!(approved_target_unchanged(
            "telnyx",
            Some(&approved),
            profile_identity(&saved).as_deref()
        )
        .is_ok());
        assert!(approved_target_unchanged(
            "telnyx",
            Some(&approved),
            profile_identity(&profile("KEY124")).as_deref()
        )
        .is_err());
    }

    /// A profile with its address only in `server` rebuilds from the safe
    /// record with the same identity, and a `server` edit changes it.
    #[test]
    fn the_safe_record_keeps_a_server_field_only_identity() {
        use crate::ai_core::credential_provider::{profile_identity, ServerProfile};
        let saved = serde_json::json!({"id": "srv-only", "name": "srv", "protocol": "swift",
            "host": "", "server": "https://swift-a.example/auth", "username": "u", "port": 0});
        let record = super::safe_profile_record(&saved);
        assert_eq!(
            record["host"],
            serde_json::json!("https://swift-a.example/auth")
        );
        let rebuilt = ServerProfile::from_safe_record(&record)
            .expect("record rebuilds")
            .connection_identity();
        assert_eq!(Some(&rebuilt), profile_identity(&saved).as_ref());

        let mut moved = saved.clone();
        moved["server"] = serde_json::json!("https://swift-b.example/auth");
        assert_ne!(
            profile_identity(&moved).as_ref(),
            Some(&rebuilt),
            "server edit changes the identity"
        );
    }
}
