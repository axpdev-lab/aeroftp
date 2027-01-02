// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The consent a saved profile holds to sign in over plain HTTP to another
//! machine. It belongs to the server it was given for: the scheme, host and
//! port of the address. Another path keeps it, another server drops it.
//! Twin for the connection form: `src/utils/cleartextConsent.ts`.

use crate::profile_export::{cleartext_consent_address, endpoint_needs_cleartext_consent};
use crate::profile_loader::{
    canonicalize_profile_option_key, insert_profile_option, profile_server_address,
};
use serde_json::Value;
use std::collections::HashMap;

/// The option that holds the consent, by protocol.
const OPTIONS: &[(&str, &str)] = &[("swift", crate::providers::swift::CLEARTEXT_AUTH_OPTION)];

fn option_of(profile: &Value) -> Option<&'static str> {
    let protocol = profile.get("protocol").and_then(Value::as_str)?;
    let token = &crate::connection_manifest::connection_spec(protocol)?.token;
    OPTIONS
        .iter()
        .find(|(name, _)| name == token)
        .map(|(_, option)| *option)
}

fn address(profile: &Value) -> Option<&str> {
    cleartext_consent_address(
        profile.get("protocol").and_then(Value::as_str),
        profile_server_address(profile),
        profile.get("options"),
    )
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
    loaded_option(options, &canonical)
        .get(&canonical)
        .is_some_and(|value| value == "true")
}

/// A profile whose credentials cross the network in clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleartextServer {
    /// `host[:port]`, as a refusal names it.
    pub host: String,
    pub accepted: bool,
}

/// The server `profile` signs in to over plain HTTP, or `None` when its
/// address needs no consent.
pub fn cleartext_server(profile: &Value) -> Option<CleartextServer> {
    let option = option_of(profile)?;
    let address = address(profile)?;
    endpoint_needs_cleartext_consent(Some(address)).then(|| CleartextServer {
        host: crate::profile_export::endpoint_authority(address),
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

/// Whether `a` and `b` sign in to the same server, as the consent counts it.
pub fn same_cleartext_server(a: &Value, b: &Value) -> bool {
    option_of(a) == option_of(b)
        && match (address(a).and_then(origin), address(b).and_then(origin)) {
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
}
