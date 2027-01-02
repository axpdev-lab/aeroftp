// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The target a sync history belongs to ([`super::SyncIndex::target_identity`]).
//!
//! Up to 4.3.1 the identity held the folder the connection had opened. A tab
//! the user goes back to logs in again in the folder it stands in, so one pair
//! of folders had two identities, and each refused the history of the other.

use crate::providers::ProviderType;
use serde_json::Value;
use std::collections::HashSet;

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

/// `Start` and `StartAndTop` are read in each provider's path rule, and checked
/// there by a test (`path_resolution_guard::assert_opened_folder`). No arm takes
/// the types not named: a new one is to be read before it is listed, and `Root`
/// is never wrong, it only keeps a history to the folder it was made in.
pub(crate) fn opened_folder(provider: ProviderType) -> OpenedFolder {
    match provider {
        ProviderType::Ftp
        | ProviderType::Ftps
        | ProviderType::Sftp
        | ProviderType::Scp
        | ProviderType::Mega
        | ProviderType::Proton
        | ProviderType::Azure
        | ProviderType::Filen
        | ProviderType::Internxt
        | ProviderType::KDrive
        | ProviderType::Jottacloud
        | ProviderType::FileLu
        | ProviderType::Koofr
        | ProviderType::OpenDrive
        | ProviderType::YandexDisk
        | ProviderType::GitHub
        | ProviderType::GitLab
        | ProviderType::Swift
        | ProviderType::Immich
        | ProviderType::Twake
        | ProviderType::ImageKit
        | ProviderType::Uploadcare
        | ProviderType::Backblaze
        | ProviderType::Cloudinary
        | ProviderType::Dosya
        | ProviderType::Peer => OpenedFolder::Start,
        ProviderType::S3 => OpenedFolder::StartAndTop,
        ProviderType::WebDav => OpenedFolder::Root,
        // Nothing it reports or is configured with tells two accounts apart.
        ProviderType::DrimeCloud => OpenedFolder::Root,
        // Connected with no start folder, or never the target of a GUI sync.
        ProviderType::GoogleDrive
        | ProviderType::GooglePhotos
        | ProviderType::Dropbox
        | ProviderType::OneDrive
        | ProviderType::Box
        | ProviderType::PCloud
        | ProviderType::FourShared
        | ProviderType::ZohoWorkdrive
        | ProviderType::AeroCloud
        | ProviderType::AeroVaultMount
        | ProviderType::Mtp
        | ProviderType::Local => OpenedFolder::Root,
    }
}

/// The target of a run, for the histories it may read and the one it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncTarget {
    /// The identity with the folder the connection opened.
    connection: String,
    /// `None` when that folder is part of the target.
    any_folder: Option<AnyFolder>,
}

/// A target whose absolute paths do not depend on the folder opened.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AnyFolder {
    /// What identifies it, with no folder as `root`.
    value: Value,
    /// The profile's start folder, in each form 4.3.1 can have recorded.
    starts: Vec<String>,
    /// `/` is the folder that was opened.
    top_is_opened: bool,
}

/// An identity that holds no opened folder, such as the one of two local folders.
impl From<&str> for SyncTarget {
    fn from(identity: &str) -> Self {
        Self {
            connection: identity.to_owned(),
            any_folder: None,
        }
    }
}

impl SyncTarget {
    /// The target of a connection: `value` is what identifies it, with the
    /// folder it opened as `root`; `starts` are the forms of the profile's
    /// start folder, which its tab may not have opened.
    pub(crate) fn of_connection(
        mut value: Value,
        provider: ProviderType,
        starts: Vec<String>,
    ) -> Self {
        let connection = target_id(value.clone());
        let top_is_opened = match opened_folder(provider) {
            OpenedFolder::Start => false,
            OpenedFolder::StartAndTop => true,
            OpenedFolder::Root => return connection.as_str().into(),
        };
        // Without the folder, two accounts that nothing names would be one.
        if !names_an_account(&value) {
            return connection.as_str().into();
        }
        let Some(root) = value.get_mut("root") else {
            return connection.as_str().into();
        };
        *root = Value::Null;
        // An encrypted folder that no absolute path names is in the one opened.
        let overlay = &value["overlay"];
        let overlay_moves = !overlay.is_null()
            && !overlay["scope"]
                .as_str()
                .is_some_and(|scope| names_one_folder(scope, top_is_opened));
        if overlay_moves {
            return connection.as_str().into();
        }
        Self {
            connection,
            any_folder: Some(AnyFolder {
                value,
                starts,
                top_is_opened,
            }),
        }
    }

    /// The identity of the connection itself, the folder it opened included:
    /// equal for two connections opened the same way.
    pub(crate) fn connection(&self) -> &str {
        &self.connection
    }

    /// The identity a history of the pair with the remote folder `remote`
    /// records. Where the folder opened does not matter it holds none, as that
    /// of a profile with no start folder always did.
    pub(crate) fn identity_for(&self, remote: &str) -> String {
        match self.any_folder_for(remote) {
            Some(any) => target_id(any.value.clone()),
            None => self.connection.clone(),
        }
    }

    /// Whether the history of that pair, recorded with the identity `recorded`,
    /// is of this target: recorded as the next save will, or as 4.3.1 did from
    /// a folder this profile's tab can have stood in. A tab stands in `remote`
    /// or above it when it syncs, so those are tried too, each on its own.
    pub(crate) fn owns(&self, recorded: &str, remote: &str) -> bool {
        if recorded == self.connection {
            return true;
        }
        let Some(any) = self.any_folder_for(remote) else {
            return false;
        };
        // The first of them is the empty folder, which was recorded too.
        let parents = remote.match_indices('/').map(|(at, _)| &remote[..at]);
        any.made_in(Value::Null, recorded)
            || any
                .starts
                .iter()
                // As saved, and as a session that stood in it names it.
                .flat_map(|start| [start, start.trim_end_matches('/')])
                .chain(["/", remote])
                .chain(parents)
                .any(|folder| any.made_in(folder.into(), recorded))
    }

    /// [`Self::owns`] for a history 4.3.1 made from a folder inside `remote`: a
    /// tab can have reopened there and gone up before it synced. `entries` are
    /// the history's own paths under `remote`, each with whether it is a
    /// folder: no folder they do not name is tried.
    pub(crate) fn owns_from_inside<'a>(
        &self,
        recorded: &str,
        remote: &str,
        entries: impl Iterator<Item = (&'a str, bool)>,
    ) -> bool {
        let Some(any) = self.any_folder_for(remote) else {
            return false;
        };
        let parent = |path: &'a str| path.rsplit_once('/').map(|(parent, _)| parent);
        let remote = remote.trim_end_matches('/');
        let mut tried = HashSet::new();
        for (path, is_dir) in entries {
            let mut folder = if is_dir { Some(path) } else { parent(path) };
            // A folder already tried had those above it tried too.
            while let Some(inside) = folder.filter(|inside| tried.insert(*inside)) {
                if any.made_in(format!("{remote}/{inside}").into(), recorded) {
                    return true;
                }
                folder = parent(inside);
            }
        }
        false
    }

    fn any_folder_for(&self, remote: &str) -> Option<&AnyFolder> {
        self.any_folder
            .as_ref()
            .filter(|any| names_one_folder(remote, any.top_is_opened))
    }
}

impl AnyFolder {
    /// Whether `recorded` is this target as 4.3.1 recorded it from `folder`.
    fn made_in(&self, folder: Value, recorded: &str) -> bool {
        let mut value = self.value.clone();
        value["root"] = folder;
        target_id(value) == recorded
    }
}

/// Whether a connection says whose files it reads: by its login, by the account
/// its provider reports, which can be missing on one connection, or by the
/// setting that stands for one (Azure's storage account, AeroShare's drive).
fn names_an_account(value: &Value) -> bool {
    let options = &value["options"];
    [
        &value["principal"],
        &value["account"],
        &options["account_name"],
        &options["peer_namespace"],
    ]
    .into_iter()
    .any(|name| name.as_str().is_some_and(|name| !name.trim().is_empty()))
}

/// Whether `path` names the same folder whatever folder was opened. Not a path
/// with a drive (`C:/docs`) on FTP: only a Windows server reads it so, any other
/// one looks for a folder named `C:` in the folder opened.
fn names_one_folder(path: &str, top_is_opened: bool) -> bool {
    path.starts_with('/') && !(top_is_opened && path.trim_matches('/').is_empty())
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
            Some("/srv"),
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

    /// A tab reopened in `/docs/2026` and taken up to `/docs` made the history
    /// of `/docs` from a folder that history names.
    #[test]
    fn an_old_history_made_inside_the_pair_is_owned_if_it_names_the_folder() {
        let entries = [
            ("a.txt", false),
            ("2026/may/b.txt", false),
            ("2026/june/c.txt", false),
            ("empty", true),
        ];
        let owned = |target: &SyncTarget, recorded: &str, remote| {
            target.owns_from_inside(recorded, remote, entries.into_iter())
        };
        let target = opened(SFTP, None, "");
        for (remote, top) in [("/docs", "/docs"), ("/docs/", "/docs"), ("/", "")] {
            for folder in ["2026", "2026/may", "2026/june", "empty"] {
                let recorded = old(SFTP, Some(&format!("{top}/{folder}")));
                assert!(!target.owns(&recorded, remote), "{remote} {folder}");
                assert!(owned(&target, &recorded, remote), "{remote} {folder}");
            }
            for folder in ["2025", "may", "a.txt", "2026/may/b.txt", "2026/", ""] {
                let recorded = old(SFTP, Some(&format!("{top}/{folder}")));
                assert!(!owned(&target, &recorded, remote), "{remote} {folder}");
            }
        }
        let mut bob = value(SFTP, Some("/docs/2026"));
        bob["principal"] = json!("bob");
        let bob = SyncTarget::of_connection(bob, SFTP, Vec::new());
        assert!(!owned(&target, bob.connection(), "/docs"));
        // Where the folder opened decides what a path names, none is tried.
        for (provider, remote) in [(ProviderType::WebDav, "/docs"), (ProviderType::S3, "/")] {
            let inside = format!("{}/2026", remote.trim_end_matches('/'));
            let recorded = old(provider, Some(&inside));
            assert!(!owned(&opened(provider, None, ""), &recorded, remote));
        }
    }

    /// Two accounts used one after the other in a profile are told apart by
    /// nothing but their start folders when no account is named.
    #[test]
    fn a_connection_that_names_no_account_is_compared_exactly() {
        let with = |key: &str, name: Value, root: &str| {
            let mut value = value(SFTP, Some(root));
            value["principal"] = Value::Null;
            match key {
                "principal" | "account" => value[key] = name,
                option => value["options"][option] = name,
            }
            SyncTarget::of_connection(value, SFTP, vec!["/one".to_owned()])
        };
        for key in ["principal", "account", "account_name", "peer_namespace"] {
            for name in [Value::Null, json!(""), json!(" ")] {
                let one = with(key, name.clone(), "/one");
                let two = with(key, name, "/two");
                assert_eq!(two.identity_for("/docs"), two.connection(), "{key}");
                assert!(!two.owns(&one.identity_for("/docs"), "/docs"), "{key}");
                let inside = with(key, Value::Null, "/docs/2026");
                let entries = [("2026", true)].into_iter();
                assert!(!two.owns_from_inside(inside.connection(), "/docs", entries));
            }
            let one = with(key, json!("alice"), "/one");
            let two = with(key, json!("alice"), "/two");
            assert!(two.owns(&one.identity_for("/docs"), "/docs"), "{key}");
        }
        // Another option names a place in the account, not the account.
        let one = with("bucket", json!("b"), "/one");
        let two = with("bucket", json!("b"), "/two");
        assert!(!two.owns(&one.identity_for("/docs"), "/docs"));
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
        let ftp = ProviderType::Ftp;
        let target = opened(ftp, Some("/photos"), "");
        assert_eq!(target.identity_for("C:/docs"), target.connection());
        assert!(!target.owns(&old(ftp, None), "C:/docs"));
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
