// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The consent a saved profile holds to connect over plain HTTP to another
//! machine: the Swift sign-in, or the S3 endpoint. It belongs to the server it
//! was given for: the scheme, host and port of the address. Another path keeps
//! it, another server drops it.
//! Twin for the connection form: `src/utils/cleartextConsent.ts`.

use crate::profile_export::{cleartext_consent_address, endpoint_needs_cleartext_consent};
use crate::profile_loader::{
    canonicalize_profile_option_key, insert_profile_option, profile_connection_extra,
    profile_server_address,
};
use crate::providers::types::{is_wrappers_only, s3_cleartext_allowed, s3_endpoint_and_path_style};
use crate::providers::{s3, swift, ProviderConfig, ProviderType};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;

/// By protocol: the option that holds the consent, and how the refusal of a
/// connect without it begins.
const OPTIONS: &[(&str, &str, &str)] = &[
    (
        "swift",
        swift::CLEARTEXT_AUTH_OPTION,
        swift::CLEARTEXT_SIGN_IN_REFUSAL,
    ),
    (
        "s3",
        s3::CLEARTEXT_ENDPOINT_OPTION,
        s3::CLEARTEXT_ENDPOINT_REFUSAL,
    ),
];

/// Where an S3 connection goes when its profile names no endpoint.
const AWS: &str = "https://s3.amazonaws.com";

/// Whether `key` is the option of a consent, as a saved profile spells it.
pub fn is_consent_option(key: &str) -> bool {
    OPTIONS.iter().any(|(_, option, _)| *option == key)
}

/// Whether an error text is the refusal of a connect over plain HTTP that
/// nobody accepted, alone or behind wrappers. It is final: the same connect is
/// refused until the profile accepts the address.
/// Twin: `refusedCleartextHost` in `src/utils/cleartextConsent.ts`.
pub fn is_cleartext_refusal(raw: &str) -> bool {
    OPTIONS.iter().any(|(_, option, refusal)| {
        raw.find(refusal)
            .is_some_and(|at| is_wrappers_only(&raw[..at]) && raw[at..].contains(option))
    })
}

fn option_of(profile: &Value) -> Option<&'static str> {
    let protocol = profile.get("protocol").and_then(Value::as_str)?;
    let token = &crate::connection_manifest::connection_spec(protocol)?.token;
    OPTIONS
        .iter()
        .find(|(name, _, _)| name == token)
        .map(|(_, option, _)| *option)
}

/// The address the connection of `profile` signs in to.
fn address(profile: &Value) -> Option<Cow<'_, str>> {
    if option_of(profile) == Some(s3::CLEARTEXT_ENDPOINT_OPTION) {
        return Some(s3_address(profile).map_or(Cow::Borrowed(AWS), Cow::Owned));
    }
    cleartext_consent_address(
        profile.get("protocol").and_then(Value::as_str),
        profile_server_address(profile),
        profile.get("options"),
    )
    .map(Cow::Borrowed)
}

/// The endpoint an S3 profile connects to, `None` for the AWS default. Built
/// by the connection's own rules: a host without a scheme is dialed over
/// plain HTTP on some ports, and the port field can complete the endpoint.
fn s3_address(profile: &Value) -> Option<String> {
    let (extra, host) =
        profile_connection_extra(profile, ProviderType::S3, profile_server_address(profile));
    let port = profile.get("port").and_then(Value::as_u64);
    s3_endpoint_and_path_style(&ProviderConfig {
        name: String::new(),
        provider_type: ProviderType::S3,
        host,
        port: port
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0),
        username: None,
        password: None,
        initial_path: None,
        extra,
    })
    .0
}

/// Scheme, host and port; an address without a scheme is dialed over HTTPS.
fn origin(address: &str) -> Option<String> {
    let address = address.trim();
    let url = if address.contains("://") {
        reqwest::Url::parse(address)
    } else {
        reqwest::Url::parse(&format!("https://{address}"))
    };
    url.ok()
        .filter(|url| url.has_host())
        .map(|url| url.origin().ascii_serialization())
}

/// One option of a saved profile as the connection loads it, under every
/// spelling it can be saved with.
pub fn loaded_option(options: Option<&Value>, canonical: &str) -> HashMap<String, String> {
    let mut extra = HashMap::new();
    if let Some(fields) = options.and_then(Value::as_object) {
        for (key, value) in fields {
            if canonicalize_profile_option_key(key) == canonical {
                insert_profile_option(&mut extra, key, value);
            }
        }
    }
    extra
}

fn holds(options: Option<&Value>, option: &str) -> bool {
    let canonical = canonicalize_profile_option_key(option);
    let extra = loaded_option(options, &canonical);
    if option == s3::CLEARTEXT_ENDPOINT_OPTION {
        return s3_cleartext_allowed(&extra);
    }
    extra.get(&canonical).is_some_and(|value| value == "true")
}

/// A profile whose credentials cross the network in clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleartextServer {
    /// `host[:port]`, as a refusal names it.
    pub host: String,
    pub accepted: bool,
}

/// The server `profile` connects to over plain HTTP, or `None` when its
/// address needs no consent.
pub fn cleartext_server(profile: &Value) -> Option<CleartextServer> {
    let option = option_of(profile)?;
    let address = address(profile)?;
    endpoint_needs_cleartext_consent(Some(&address)).then(|| CleartextServer {
        host: crate::profile_export::endpoint_authority(&address),
        accepted: holds(profile.get("options"), option),
    })
}

/// Saves or removes the consent, under every spelling the loader reads.
/// Returns whether the profile changed.
pub fn set_consent(profile: &mut Value, granted: bool) -> bool {
    let Some(option) = option_of(profile) else {
        return false;
    };
    let before = profile.get("options").cloned();
    let Some(map) = profile.as_object_mut() else {
        return false;
    };
    let mut options = match before.clone() {
        Some(Value::Object(options)) => options,
        _ => serde_json::Map::new(),
    };
    let canonical = canonicalize_profile_option_key(option);
    options.retain(|key, _| canonicalize_profile_option_key(key) != canonical);
    if granted {
        options.insert(option.to_string(), Value::Bool(true));
    }
    let after = Value::Object(options);
    if before.as_ref() == Some(&after) || (before.is_none() && !granted) {
        return false;
    }
    map.insert("options".to_string(), after);
    true
}

/// Whether `a` and `b` connect to the same server, as the consent counts it.
pub fn same_cleartext_server(a: &Value, b: &Value) -> bool {
    option_of(a) == option_of(b)
        && match (
            address(a).and_then(|address| origin(&address)),
            address(b).and_then(|address| origin(&address)),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
}

/// Drops from `profile` the consent `saved` held, when an edit gave it
/// another server.
pub fn drop_consent_for_another_server(saved: &Value, profile: &mut Value) {
    let Some(option) = option_of(saved) else {
        return;
    };
    if holds(saved.get("options"), option) && !same_cleartext_server(saved, profile) {
        set_consent(profile, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn swift(host: &str, options: Value) -> Value {
        json!({"id": "s", "name": "s", "protocol": "swift", "host": host, "port": 443,
            "username": "u", "options": options})
    }

    #[test]
    fn a_profile_saved_before_the_consent_is_asked_and_keeps_its_answer() {
        let mut saved = swift(
            "http://keystone.lan:5000/v2.0",
            json!({"allowCleartextStorage": true, "tenant": "t"}),
        );
        let asked = |accepted| {
            Some(CleartextServer {
                host: "keystone.lan:5000".to_string(),
                accepted,
            })
        };
        assert_eq!(cleartext_server(&saved), asked(false));
        assert!(set_consent(&mut saved, true));
        assert!(!set_consent(&mut saved, true), "already there");
        assert_eq!(cleartext_server(&saved), asked(true));
        assert_eq!(
            saved["options"],
            json!({"allowCleartextStorage": true, "tenant": "t", "allowCleartextAuth": true})
        );
        // The loader's spelling goes too, or the consent would outlive it.
        saved["options"]["allow_cleartext_auth"] = json!("true");
        assert!(set_consent(&mut saved, false));
        assert_eq!(cleartext_server(&saved), asked(false));
        assert_eq!(
            saved["options"],
            json!({"allowCleartextStorage": true, "tenant": "t"})
        );
    }

    #[test]
    fn no_consent_is_asked_where_nothing_crosses_the_network_in_clear() {
        for host in ["https://k.lan", "k.lan", "http://127.0.0.1:5000", ""] {
            assert_eq!(cleartext_server(&swift(host, json!({}))), None, "{host}");
        }
        // The address the loader dials: an endpoint URL beside a bare host.
        let endpoint = swift("k.lan", json!({"endpoint": "http://k.lan:5000"}));
        assert_eq!(
            cleartext_server(&endpoint).map(|server| server.host),
            Some("k.lan:5000".to_string())
        );
        let dav = json!({"protocol": "webdav", "host": "http://dav.lan", "options": {}});
        assert_eq!(cleartext_server(&dav), None);
    }

    #[test]
    fn the_consent_stays_on_the_server_it_was_given_for() {
        let saved = swift(
            "http://k.lan:5000/v2.0",
            json!({"allowCleartextAuth": true}),
        );
        for (host, keeps) in [
            ("http://k.lan:5000/v3", true),
            ("http://K.LAN:5000", true),
            ("http://k.lan:5001/v2.0", false),
            ("http://other.lan:5000/v2.0", false),
            // Plain HTTP again later must be asked again.
            ("https://k.lan:5000/v2.0", false),
            ("", false),
        ] {
            let mut edited = saved.clone();
            edited["host"] = json!(host);
            drop_consent_for_another_server(&saved, &mut edited);
            assert_eq!(
                edited["options"].get("allowCleartextAuth").is_some(),
                keeps,
                "{host}"
            );
        }
        // An answer the saved profile did not hold belongs to the new address.
        let unanswered = swift("http://k.lan", json!({}));
        let mut answered = swift("http://other.lan", json!({"allowCleartextAuth": true}));
        drop_consent_for_another_server(&unanswered, &mut answered);
        assert_eq!(answered["options"]["allowCleartextAuth"], json!(true));
    }

    fn s3_profile(host: &str, port: u16, options: Value) -> Value {
        json!({"id": "m", "name": "m", "protocol": "s3", "host": host, "port": port,
            "username": "AKIA", "options": options})
    }

    /// Requested 321, S3: the consent outlived the endpoint it was given for.
    #[test]
    fn an_s3_consent_stays_on_the_endpoint_it_was_given_for() {
        let saved = s3_profile(
            "",
            0,
            json!({"endpoint": "http://minio.lan:9000/base", "bucket": "b", "allowCleartextEndpoint": true}),
        );
        for (endpoint, keeps) in [
            ("http://minio.lan:9000/other", true),
            ("http://MINIO.lan:9000", true),
            // The connection reads a bare host on this port as plain HTTP.
            ("minio.lan:9000", true),
            ("http://minio.lan:9001", false),
            ("http://other.lan:9000", false),
            ("https://minio.lan:9000", false),
            ("", false),
        ] {
            let mut edited = saved.clone();
            edited["options"]["endpoint"] = json!(endpoint);
            drop_consent_for_another_server(&saved, &mut edited);
            let kept = edited["options"].get("allowCleartextEndpoint").is_some();
            assert_eq!(kept, keeps, "{endpoint}");
            assert_eq!(edited["options"]["bucket"], json!("b"));
        }
        // The endpoint can live in the host, and its port in the port field.
        let saved = s3_profile(
            "minio.lan",
            9000,
            json!({"allow_cleartext_endpoint": "TRUE"}),
        );
        let mut moved = saved.clone();
        moved["port"] = json!(9001);
        drop_consent_for_another_server(&saved, &mut moved);
        assert_eq!(moved["options"], json!({}));
        let mut renamed = saved.clone();
        renamed["name"] = json!("other");
        let before = renamed.clone();
        drop_consent_for_another_server(&saved, &mut renamed);
        assert_eq!(renamed, before);
    }

    #[test]
    fn an_s3_profile_is_asked_where_its_connection_would_refuse() {
        let asked = |host: &str, port: u16, options: Value| {
            cleartext_server(&s3_profile(host, port, options)).map(|s| (s.host, s.accepted))
        };
        let refused = |host: &str| Some((host.to_string(), false));
        let endpoint = |url: &str| json!({"endpoint": url});
        assert_eq!(
            asked("", 0, endpoint("http://minio.lan:9000")),
            refused("minio.lan:9000")
        );
        assert_eq!(
            asked("minio.lan", 9000, json!({})),
            refused("minio.lan:9000")
        );
        for (host, port, options) in [
            ("", 0, json!({})),
            ("s3.amazonaws.com", 443, json!({})),
            ("minio.lan", 443, json!({})),
            ("127.0.0.1", 9000, json!({})),
            ("", 0, endpoint("https://minio.lan:9000")),
        ] {
            assert_eq!(asked(host, port, options.clone()), None, "{host} {options}");
        }
        let mut saved = s3_profile("minio.lan", 9000, json!({"bucket": "b"}));
        assert!(set_consent(&mut saved, true));
        assert_eq!(
            saved["options"],
            json!({"bucket": "b", "allowCleartextEndpoint": true})
        );
        assert!(cleartext_server(&saved).is_some_and(|server| server.accepted));
    }
}
