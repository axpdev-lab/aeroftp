// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Readable names for the S3 destinations in the resume store.
//!
//! An S3 record is bound to the SHA-256 of its endpoint and of its account
//! (`S3Provider::endpoint_identity`), so two servers can never be taken for
//! one. A person cannot tell which server such a row belongs to, and the
//! resume list exists to let them choose one. The name is worked out when the
//! list is shown, from the saved profiles: each S3 profile is built into the
//! provider the connection would use and asked for its identity. Nothing new is
//! stored, and records written before this module are named too.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{CheckpointDestinationIdentity, EndpointIdentity};
use crate::providers::{ProviderConfig, ProviderType, S3Config, S3Provider, StorageProvider};

/// `(host, account)` of a record, as `endpoint_identity` writes them.
type IdentityPair = (String, String);

/// The saved profiles that connect to an S3 destination, by its identity.
/// Several profiles can share one: same endpoint and key, another bucket.
#[derive(Debug, Default)]
pub struct S3EndpointNames(HashMap<IdentityPair, Vec<String>>);

impl S3EndpointNames {
    /// Names for the `wanted` destinations found in `profiles`. No request is
    /// sent: a provider is only built, never connected.
    pub fn resolve<'a>(
        wanted: impl IntoIterator<Item = &'a CheckpointDestinationIdentity>,
        profiles: &[Value],
    ) -> Self {
        let wanted: HashSet<IdentityPair> = wanted
            .into_iter()
            .filter(|id| is_hashed_s3(id))
            .map(|id| (id.host.clone(), id.account.clone()))
            .collect();
        let mut names: HashMap<IdentityPair, Vec<String>> = HashMap::new();
        if wanted.is_empty() {
            return Self(names);
        }
        for profile in profiles {
            let Some(name) = profile
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            for identity in profile_identities(profile) {
                let pair = (identity.host, identity.account);
                if wanted.contains(&pair) {
                    let known = names.entry(pair).or_default();
                    if !known.iter().any(|other| other == name) {
                        known.push(name.to_string());
                    }
                }
            }
        }
        Self(names)
    }

    /// The profiles that connect to `id`, empty when none of them does. The
    /// store is shared by every account of this computer and `profiles` are one
    /// account's, so empty does not mean that nobody uses the destination.
    pub fn of(&self, id: &CheckpointDestinationIdentity) -> &[String] {
        self.0
            .get(&(id.host.clone(), id.account.clone()))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

/// Whether a record names its S3 destination only by the two hashes. Records
/// from before the hashes hold a readable label (`s3://bucket (custom)`).
pub fn is_hashed_s3(id: &CheckpointDestinationIdentity) -> bool {
    let hashed = |value: &str| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit());
    id.protocol == "s3" && hashed(&id.host) && hashed(&id.account)
}

/// The identities a saved S3 profile can connect under. One, except for a
/// local bridge, whose scheme and loopback address are settled at connect time
/// (`reconcile_bridge_endpoint`): the saved address and all it can become.
/// Empty for another protocol and for a profile that cannot connect.
fn profile_identities(profile: &Value) -> Vec<EndpointIdentity> {
    let text = |key: &str| {
        profile
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
    };
    if !text("protocol").eq_ignore_ascii_case("s3") {
        return Vec::new();
    }
    let provider_id = Some(text("providerId")).filter(|id| !id.is_empty());
    let mut extra = HashMap::new();
    crate::profile_loader::apply_profile_options(&mut extra, profile);
    let mut host = text("host").to_string();
    if let Some(resolved) =
        crate::profile_loader::apply_s3_profile_defaults(&mut extra, provider_id, &host)
    {
        if host.is_empty() {
            host = resolved;
        }
    }
    // The identity covers the access key id, never the secret, so the secret
    // is not read from the vault for this.
    let mut username = text("username").to_string();
    let mut no_password = String::new();
    crate::profile_loader::apply_local_bridge_credential_defaults(
        provider_id,
        &mut username,
        &mut no_password,
    );
    let port = profile
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0);
    let Ok(config) = S3Config::from_provider_config(&ProviderConfig {
        name: String::new(),
        provider_type: ProviderType::S3,
        host,
        port,
        username: Some(username),
        password: None,
        initial_path: None,
        extra,
    }) else {
        return Vec::new();
    };
    let bridge = config
        .endpoint
        .as_deref()
        .map(crate::local_bridge::possible_bridge_urls)
        .unwrap_or_default();
    let mut configs = vec![config.clone()];
    configs.extend(bridge.into_iter().map(|endpoint| S3Config {
        endpoint: Some(endpoint),
        ..config.clone()
    }));
    configs
        .into_iter()
        .filter_map(|config| S3Provider::new(config).ok())
        .map(|provider| provider.endpoint_identity())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(identity: EndpointIdentity) -> CheckpointDestinationIdentity {
        CheckpointDestinationIdentity {
            provider: "S3".into(),
            protocol: identity.protocol,
            host: identity.host,
            account: identity.account,
            remote_path: String::new(),
        }
    }

    /// The identity a connection with these settings writes in its records.
    fn connected(endpoint: Option<&str>, region: &str, key: &str) -> CheckpointDestinationIdentity {
        let mut extra = HashMap::from([
            ("bucket".to_string(), "any-bucket".to_string()),
            ("region".to_string(), region.to_string()),
        ]);
        if let Some(endpoint) = endpoint {
            extra.insert("endpoint".into(), endpoint.into());
        }
        let config = S3Config::from_provider_config(&ProviderConfig {
            name: String::new(),
            provider_type: ProviderType::S3,
            host: String::new(),
            port: None,
            username: Some(key.into()),
            password: Some("a-secret".into()),
            initial_path: Some("/somewhere".into()),
            extra,
        })
        .unwrap();
        record(S3Provider::new(config).unwrap().endpoint_identity())
    }

    #[test]
    fn a_hashed_record_gets_the_names_of_the_profiles_that_connect_there() {
        let minio = connected(Some("https://minio.example.com:9000"), "us-east-1", "KEY-A");
        let aws = connected(None, "eu-west-1", "KEY-A");
        let profiles = [
            json!({"name": "Photos", "protocol": "s3", "username": "KEY-A",
                "options": {"endpoint": "https://minio.example.com:9000/", "bucket": "one"}}),
            json!({"name": "Backups", "protocol": "s3", "username": "KEY-A",
                "options": {"endpoint": "https://minio.example.com:9000", "bucket": "two"}}),
            json!({"name": "Other key", "protocol": "s3", "username": "KEY-B",
                "options": {"endpoint": "https://minio.example.com:9000", "bucket": "one"}}),
            json!({"name": "Amazon", "protocol": "s3", "username": "KEY-A",
                "options": {"region": "eu-west-1", "bucket": "one"}}),
        ];
        assert!(is_hashed_s3(&minio));
        let names = S3EndpointNames::resolve([&minio, &aws], &profiles);
        assert_eq!(names.of(&minio), ["Photos", "Backups"]);
        assert_eq!(names.of(&aws), ["Amazon"]);
    }

    #[test]
    fn a_record_no_profile_connects_to_has_no_name() {
        let gone = connected(Some("https://gone.example.com"), "us-east-1", "KEY-A");
        let profiles = [
            json!({"name": "Same key", "protocol": "s3", "username": "KEY-A",
                "options": {"endpoint": "https://here.example.com", "bucket": "one"}}),
            json!({"name": "No bucket", "protocol": "s3", "username": "KEY-A"}),
            json!({"name": "Not S3", "protocol": "sftp", "host": "gone.example.com",
                "username": "KEY-A"}),
        ];
        let names = S3EndpointNames::resolve([&gone], &profiles);
        assert!(names.of(&gone).is_empty());
    }

    #[test]
    fn a_local_bridge_is_named_under_either_scheme() {
        let profiles = [
            json!({"name": "Bridge", "protocol": "s3", "username": "admin",
            "options": {"endpoint": "http://127.0.0.1:1800", "bucket": "filen"}}),
        ];
        for endpoint in ["http://127.0.0.1:1800", "https://127.0.0.1:1800"] {
            let id = connected(Some(endpoint), "us-east-1", "admin");
            let names = S3EndpointNames::resolve([&id], &profiles);
            assert_eq!(names.of(&id), ["Bridge"], "{endpoint}");
        }
    }

    /// The connection replaces the preset's hostname, and `localhost`, with
    /// the loopback address before it writes its records.
    #[test]
    fn a_bridge_saved_by_hostname_is_named_under_its_loopback_address() {
        for (saved, reached) in [
            ("https://local.s3.filen.io:1800", "127.0.0.1"),
            ("http://localhost:1800", "127.0.0.1"),
            ("http://[::1]:1800", "[::1]"),
        ] {
            let profiles = [
                json!({"name": "Filen", "protocol": "s3", "username": "admin",
                "providerId": "filen-desktop-s3",
                "options": {"endpoint": saved, "bucket": "filen"}}),
            ];
            for endpoint in [
                saved.to_string(),
                format!("http://{reached}:1800"),
                format!("https://{reached}:1800"),
            ] {
                let id = connected(Some(&endpoint), "us-east-1", "admin");
                let names = S3EndpointNames::resolve([&id], &profiles);
                assert_eq!(names.of(&id), ["Filen"], "{saved} reached at {endpoint}");
            }
        }
        // The two loopback families can be two different services.
        let profiles = [json!({"name": "V6", "protocol": "s3", "username": "admin",
            "options": {"endpoint": "http://[::1]:1800", "bucket": "filen"}})];
        let v4 = connected(Some("http://127.0.0.1:1800"), "us-east-1", "admin");
        assert!(S3EndpointNames::resolve([&v4], &profiles)
            .of(&v4)
            .is_empty());
    }

    #[test]
    fn a_readable_record_is_left_as_it_is() {
        let old = CheckpointDestinationIdentity {
            provider: "S3".into(),
            protocol: "s3".into(),
            host: "s3://bucket (custom)".into(),
            account: String::new(),
            remote_path: String::new(),
        };
        assert!(!is_hashed_s3(&old));
        assert!(S3EndpointNames::resolve([&old], &[]).of(&old).is_empty());
    }
}
