// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The target a sync history belongs to ([`super::SyncIndex::target_identity`]).
//!
//! Up to 4.3.1 the identity held the folder the connection had opened. A tab
//! the user goes back to logs in again in the folder it stands in, so one pair
//! of folders had two identities, and each refused the history of the other.

use crate::providers::ProviderType;
use serde_json::Value;

/// What the folder a connection opens is to the paths it then reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenedFolder {
    /// Where relative paths start: an absolute path names the same file
    /// whatever folder was opened.
    Start,
    /// The same, except that `/` is the folder that was opened.
    StartAndTop,
    /// Every path is under it, or nobody has checked.
    Root,
}

pub(crate) fn opened_folder(_provider: ProviderType) -> OpenedFolder {
    OpenedFolder::Root
}

/// The target of a run, for the histories it may read and the one it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncTarget {
    /// The identity with the folder the connection opened.
    connection: String,
}

/// An identity that holds no opened folder, such as the one of two local folders.
impl From<&str> for SyncTarget {
    fn from(identity: &str) -> Self {
        Self {
            connection: identity.to_owned(),
        }
    }
}

impl SyncTarget {
    /// The target of a connection: `value` is what identifies it, with the
    /// folder it opened as `root`; `starts` are the forms of the profile's
    /// start folder, which its tab may not have opened.
    pub(crate) fn of_connection(
        value: Value,
        _provider: ProviderType,
        _starts: Vec<String>,
    ) -> Self {
        Self {
            connection: target_id(value),
        }
    }

    /// The identity of the connection itself, the folder it opened included:
    /// equal for two connections opened the same way.
    pub(crate) fn connection(&self) -> &str {
        &self.connection
    }

    /// The identity a history of the pair with the remote folder `remote` records.
    pub(crate) fn identity_for(&self, _remote: &str) -> String {
        self.connection.clone()
    }

    /// Whether the history of that pair, recorded with the identity `recorded`,
    /// is of this target.
    pub(crate) fn owns(&self, recorded: &str, _remote: &str) -> bool {
        recorded == self.connection
    }
}

fn target_id(value: Value) -> String {
    format!(
        "target-v1:{}",
        crate::cloud_provider_factory::identity_digest(value)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What a connection of `provider` that opened `root` is made of.
    fn value(provider: ProviderType, root: Option<&str>) -> Value {
        json!({
            "surface": "gui-v1", "protocol": provider.to_string(), "host": "files.example",
            "port": 22, "principal": "alice", "account": null, "root": root,
            "options": {"bucket": "b"}, "overlay": null,
        })
    }

    fn opened(provider: ProviderType, root: Option<&str>, start: &str) -> SyncTarget {
        SyncTarget::of_connection(value(provider, root), provider, vec![start.to_owned()])
    }

    /// The identity 4.3.0 and 4.3.1 recorded for a connection that opened `root`.
    fn old(provider: ProviderType, root: Option<&str>) -> String {
        opened(provider, root, "").connection().to_owned()
    }

    const SFTP: ProviderType = ProviderType::Sftp;

    #[test]
    fn one_profile_has_one_identity_wherever_its_tab_reopens() {
        for start in ["", "/srv"] {
            let first = opened(SFTP, (!start.is_empty()).then_some(start), start);
            for folder in ["/", "/srv/docs", "/elsewhere"] {
                let reopened = opened(SFTP, Some(folder), start);
                assert_eq!(
                    reopened.identity_for("/srv/docs"),
                    first.identity_for("/srv/docs"),
                    "{start:?} {folder}"
                );
                assert_ne!(reopened.connection(), first.connection());
            }
        }
    }

    /// Every profile with no start folder keeps the identity it already has.
    #[test]
    fn a_profile_opened_at_its_top_keeps_its_recorded_identity() {
        let target = opened(SFTP, None, "");
        assert_eq!(target.identity_for("/docs"), old(SFTP, None));
    }

    #[test]
    fn a_changed_start_folder_keeps_the_history() {
        let before = opened(SFTP, Some("/srv"), "/srv");
        let after = opened(SFTP, Some("/home"), "/home");
        let recorded = before.identity_for("/data/docs");
        assert_eq!(after.identity_for("/data/docs"), recorded);
        assert!(after.owns(&recorded, "/data/docs"));
    }

    /// Two profiles of one login with different start folders name the same
    /// file by the same absolute path, so they share the history of a pair.
    #[test]
    fn two_start_folders_of_one_login_share_the_history_of_a_pair() {
        let one = opened(SFTP, Some("/srv"), "/srv");
        let two = opened(SFTP, Some("/home"), "/home");
        assert_eq!(one.identity_for("/data"), two.identity_for("/data"));
        assert!(two.owns(&one.identity_for("/data"), "/data"));
        // Where the start folder is the root of every path, they do not.
        let dav = ProviderType::WebDav;
        let one = opened(dav, Some("/srv"), "/srv");
        let two = opened(dav, Some("/home"), "/home");
        assert_ne!(one.identity_for("/data"), two.identity_for("/data"));
        assert!(!two.owns(&one.identity_for("/data"), "/data"));
    }

    #[test]
    fn an_old_history_is_owned_only_from_a_folder_it_can_have_been_made_in() {
        let target = opened(SFTP, Some("/tab"), "/srv/");
        for folder in [
            None,
            Some(""),
            Some("/"),
            Some("/tab"),
            Some("/srv/"),
            Some("/data/docs/2026"),
            Some("/data/docs"),
            Some("/data"),
        ] {
            assert!(
                target.owns(&old(SFTP, folder), "/data/docs/2026"),
                "{folder:?}"
            );
        }
        assert!(target.owns(&old(SFTP, Some("/data")), "/data/"));
        for folder in ["/other", "/data/doc", "/data/docs/2026/may", "data", "~"] {
            assert!(
                !target.owns(&old(SFTP, Some(folder)), "/data/docs/2026"),
                "{folder}"
            );
        }
    }

    #[test]
    fn nothing_else_may_differ() {
        let target = opened(SFTP, None, "");
        for (key, other) in [
            ("protocol", json!("FTP")),
            ("host", json!("other.example")),
            ("port", json!(2222)),
            ("principal", json!("bob")),
            ("account", json!("bob@example")),
            ("options", json!({"bucket": "c"})),
            ("overlay", json!({"kind": "aerocrypt", "scope": "/docs"})),
            ("endpoint", json!("https://other.example/")),
        ] {
            let mut value = value(SFTP, Some("/docs"));
            value[key] = other;
            let other = SyncTarget::of_connection(value, SFTP, Vec::new());
            assert!(!target.owns(other.connection(), "/docs"), "{key}");
            assert!(!target.owns(&other.identity_for("/docs"), "/docs"), "{key}");
        }
    }

    /// `/photos` of a WebDAV connection is another folder for each folder opened.
    #[test]
    fn a_provider_rooted_at_the_folder_it_opens_is_compared_exactly() {
        for provider in [ProviderType::WebDav, ProviderType::AeroCloud] {
            let target = opened(provider, Some("/photos"), "");
            assert_eq!(target.identity_for("/photos"), target.connection());
            assert!(target.owns(target.connection(), "/photos"));
            for folder in [None, Some("/"), Some("/photos/2026")] {
                assert!(
                    !target.owns(&old(provider, folder), "/photos"),
                    "{folder:?}"
                );
            }
        }
    }

    /// The S3 provider reads `/` as the folder it opened, and any other path
    /// from the top of the bucket.
    #[test]
    fn the_top_of_an_s3_connection_is_the_folder_it_opened() {
        let s3 = ProviderType::S3;
        let target = opened(s3, Some("/photos"), "");
        assert!(target.owns(&old(s3, None), "/docs"));
        for top in ["/", "//"] {
            assert_eq!(target.identity_for(top), target.connection());
            assert!(!target.owns(&old(s3, None), top));
        }
        assert!(opened(SFTP, Some("/photos"), "").owns(&old(SFTP, None), "/"));
    }

    #[test]
    fn a_remote_folder_that_is_not_absolute_is_compared_exactly() {
        let target = opened(SFTP, Some("/photos"), "");
        for remote in ["", ".", "docs", "~/docs"] {
            assert_eq!(target.identity_for(remote), target.connection(), "{remote}");
            assert!(target.owns(target.connection(), remote));
            assert!(!target.owns(&old(SFTP, None), remote), "{remote}");
        }
    }

    /// An encrypted folder that is not named by an absolute path is the one
    /// the connection opened.
    #[test]
    fn an_encrypted_folder_left_to_the_opened_one_is_compared_exactly() {
        let with = |provider, root: &str, scope: Value| {
            let mut value = value(provider, Some(root));
            value["overlay"] = json!({"kind": "aerocrypt", "scope": scope, "naming": "n"});
            SyncTarget::of_connection(value, provider, Vec::new())
        };
        for (provider, scope, shared) in [
            (SFTP, json!("/vault"), true),
            (SFTP, json!("/"), true),
            (SFTP, json!(""), false),
            (SFTP, json!("vault"), false),
            (SFTP, json!("~/vault"), false),
            (SFTP, Value::Null, false),
            (ProviderType::S3, json!("/vault"), true),
            (ProviderType::S3, json!("/"), false),
        ] {
            let here = with(provider, "/here", scope.clone());
            let there = with(provider, "/", scope.clone());
            assert_eq!(
                here.owns(there.connection(), "/docs"),
                shared,
                "{provider} {scope}"
            );
            assert_eq!(
                here.identity_for("/docs") == there.identity_for("/docs"),
                shared,
                "{provider} {scope}"
            );
        }
    }

    #[test]
    fn an_identity_with_no_folder_owns_only_itself() {
        let target = SyncTarget::from("target-v1:local-pair");
        assert_eq!(target.identity_for("/docs"), "target-v1:local-pair");
        assert!(target.owns("target-v1:local-pair", "/docs"));
        assert!(!target.owns(&old(SFTP, None), "/docs"));
    }
}
