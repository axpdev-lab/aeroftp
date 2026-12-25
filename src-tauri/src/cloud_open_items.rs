// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! What the cycles of an AeroCloud pair left open: the conflicts nobody
//! settled and the files in error. The panel knows them from the event that
//! ends a cycle, which a restart of the app forgets, and until the next full
//! scan, up to a day later, it showed the pair as synced.
//!
//! One file per setup of a pair, next to its sync index and apart from it: the
//! index decides what is copied and deleted, this only what the panel says. A
//! file that is missing or cannot be read is a pair with nothing open.

use crate::cloud_config::CloudConfig;
use crate::cloud_service::SyncOperationResult;
use crate::sync::{classify_sync_error, index_filename, sync_index_dir, SyncErrorKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenItems {
    pub conflicts: BTreeSet<String>,
    /// By file, or by what failed for an error of the whole cycle. Only the
    /// kind: the message of a server stays out of the file.
    pub errors: BTreeMap<String, SyncErrorKind>,
}

impl OpenItems {
    /// What is open after a cycle, by the rules of the panel (`cloud_sync_complete`
    /// in `CloudPanel.tsx`): a file that moved, or is in `settled`, has nothing
    /// open any more, and only a cycle that looked at the whole pair says so of
    /// one it does not name. `paths` are the files the cycle was about: a name
    /// can hold the `: ` that ends it in an error.
    fn after_cycle(
        mut self,
        result: &SyncOperationResult,
        paths: &HashSet<&str>,
        settled: &[String],
        conflicts: Vec<String>,
        complete: bool,
        all_compared: bool,
    ) -> Self {
        let moved = result.file_details.iter().map(|f| &f.path);
        let done: HashSet<&String> = moved.chain(settled).collect();
        self.conflicts
            .retain(|path| !all_compared && !done.contains(path));
        self.errors
            .retain(|path, _| !complete && !done.contains(path));
        self.conflicts.extend(conflicts);
        for error in &result.errors {
            let names = error.match_indices(": ").map(|(end, _)| &error[..end]);
            let first = names.clone().next().unwrap_or(error);
            let path = names
                .filter(|name| paths.contains(name))
                .last()
                .unwrap_or(first);
            let kind = classify_sync_error(error, Some(path)).kind;
            self.errors.insert(path.to_string(), kind);
        }
        self
    }
}

/// The file of the setup `config` is in: another setup on the same folders has
/// another file, and never reads this one.
pub(crate) fn file_of(config: &CloudConfig) -> Result<PathBuf, String> {
    // The quick-pass tests run cycles without a data root of their own.
    #[cfg(test)]
    crate::portable::test_data_root_override().ok_or("a test without its own data root")?;
    let setup = config.setup_id.as_deref().unwrap_or_default();
    let name = index_filename(
        &config.local_folder.to_string_lossy(),
        &format!("{}|{setup}", config.remote_folder),
    );
    Ok(sync_index_dir()?.join(name).with_extension("open"))
}

fn read(path: &Path) -> OpenItems {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// What the pair of `config` still has open.
pub(crate) fn load(config: &CloudConfig) -> OpenItems {
    file_of(config).map_or_else(|_| OpenItems::default(), |path| read(&path))
}

/// The files the pairs of `configs` still have in conflict or in error, where
/// they are on this computer. An error of a whole cycle is under a name that is
/// no file: the caller finds nothing there.
#[cfg(any(windows, test))]
pub(crate) fn open_paths(configs: &[CloudConfig]) -> Vec<PathBuf> {
    use crate::cloud_filter_packaged_policy::is_safe_verified_relative_path;
    let mut paths = Vec::new();
    for config in configs {
        let OpenItems { conflicts, errors } = load(config);
        let names = conflicts.into_iter().chain(errors.into_keys());
        paths.extend(
            names
                .filter(|name| is_safe_verified_relative_path(name))
                .map(|name| config.local_folder.join(name)),
        );
    }
    paths
}

/// Record how a cycle of the pair of `config` ended. A failure is logged and
/// changes nothing of the cycle.
pub(crate) fn record(
    config: &CloudConfig,
    result: &SyncOperationResult,
    paths: &HashSet<&str>,
    settled: &[String],
    conflicts: Vec<String>,
    complete: bool,
    all_compared: bool,
) {
    let written = file_of(config).and_then(|path| {
        let before = read(&path);
        let after =
            before
                .clone()
                .after_cycle(result, paths, settled, conflicts, complete, all_compared);
        if after == OpenItems::default() {
            remove(&path)
        } else if after == before {
            Ok(())
        } else {
            let bytes = serde_json::to_vec(&after).map_err(|e| e.to_string())?;
            crate::sync::atomic_write(&path, &bytes)
        }
    });
    if let Err(e) = written {
        tracing::warn!("Failed to record what AeroCloud left open: {e}");
    }
}

/// Remove the file of each setup of `before` that is not in `after`: the pair
/// was removed, turned on again, or given another folder.
pub(crate) fn forget_ended(before: &[CloudConfig], after: &[CloudConfig]) {
    let kept: Vec<_> = after.iter().map(file_of).collect();
    for path in before
        .iter()
        .map(file_of)
        .filter(|path| !kept.contains(path))
    {
        if let Err(e) = path.and_then(|path| remove(&path)) {
            tracing::warn!("Failed to remove what an AeroCloud pair left open: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_pairs::{with_cloud_pairs_mut, CloudPathPair};
    use crate::cloud_service::{baseline_tests::with_isolated_index, SyncedFileDetail};

    fn cycle(errors: &[&str], moved: &[&str]) -> SyncOperationResult {
        SyncOperationResult {
            uploaded: moved.len() as u32,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            skipped_details: Vec::new(),
            conflicts: 0,
            errors: errors.iter().map(|e| e.to_string()).collect(),
            duration_secs: 0,
            file_details: moved
                .iter()
                .map(|path| SyncedFileDetail {
                    path: path.to_string(),
                    direction: "upload".to_string(),
                    size: 1,
                })
                .collect(),
        }
    }

    fn setup(folder: &str, setup_id: &str) -> CloudConfig {
        CloudConfig {
            enabled: true,
            local_folder: folder.into(),
            remote_folder: "/remote".to_string(),
            setup_id: Some(setup_id.to_string()),
            ..CloudConfig::default()
        }
    }

    fn conflict(config: &CloudConfig, path: &str) {
        let result = cycle(&[], &[]);
        record(
            config,
            &result,
            &HashSet::new(),
            &[],
            vec![path.to_string()],
            false,
            false,
        );
    }

    #[test]
    fn a_quick_pass_settles_what_it_moved_and_a_full_scan_the_rest() {
        let paths = HashSet::from(["a.txt", "Part 1: intro.pdf", "Part 1: notes.pdf"]);
        let after = |items: OpenItems, errors: &[&str], moved: &[&str], full: bool| {
            items.after_cycle(&cycle(errors, moved), &paths, &[], Vec::new(), full, full)
        };
        let open = OpenItems {
            conflicts: ["a.txt", "b.txt"].map(String::from).into(),
            errors: BTreeMap::new(),
        };
        let errors = [
            "Part 1: intro.pdf: connection timed out: secret.example",
            "Part 1: notes.pdf: permission denied",
            "Sync aborted: re-authorization required",
        ];
        let open = after(open, &errors, &["b.txt"], false);
        assert_eq!(open.conflicts, BTreeSet::from(["a.txt".to_string()]));
        let names: Vec<_> = open.errors.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["Part 1: intro.pdf", "Part 1: notes.pdf", "Sync aborted"]
        );
        let stored = serde_json::to_string(&open).unwrap();
        assert!(!stored.contains("secret.example"), "{stored}");

        let open = after(open, &[], &["Part 1: intro.pdf"], false);
        assert_eq!(open.errors.len(), 2);
        assert_eq!(after(open, &[], &[], true), OpenItems::default());
    }

    #[test]
    fn a_file_that_cannot_be_read_or_is_of_another_setup_is_nothing_open() {
        with_isolated_index(async {
            let one = setup("/local", "one");
            assert_eq!(load(&one), OpenItems::default());
            conflict(&one, "a.txt");
            assert_eq!(load(&one).conflicts.len(), 1);
            assert_eq!(load(&setup("/local", "two")), OpenItems::default());

            std::fs::write(file_of(&one).unwrap(), b"{ cut").unwrap();
            assert_eq!(load(&one), OpenItems::default());
            conflict(&one, "b.txt");
            assert_eq!(load(&one).conflicts.len(), 1);
        });
    }

    /// Two pairs of one folder: each names its own open files, and a scan of one
    /// that settles its files leaves those of the other.
    #[test]
    fn the_open_files_of_every_pair_are_found_until_its_own_scan_closes_them() {
        with_isolated_index(async {
            let (one, two) = (setup("/local", "one"), setup("/local", "two"));
            let both = [one.clone(), two.clone()];
            assert_eq!(open_paths(&both), Vec::<PathBuf>::new());

            conflict(&one, "album/a.txt");
            conflict(&two, "b.txt");
            let failed = cycle(
                &["deep/c.txt: permission denied", "../out.txt: refused"],
                &[],
            );
            record(
                &two,
                &failed,
                &HashSet::from(["deep/c.txt"]),
                &[],
                Vec::new(),
                false,
                false,
            );
            let paths = |names: &[&str]| -> Vec<PathBuf> {
                names
                    .iter()
                    .map(|name| Path::new("/local").join(name))
                    .collect()
            };
            assert_eq!(
                open_paths(&both),
                paths(&["album/a.txt", "b.txt", "deep/c.txt"])
            );

            let scan = cycle(&[], &[]);
            record(&two, &scan, &HashSet::new(), &[], Vec::new(), true, true);
            assert_eq!(open_paths(&both), paths(&["album/a.txt"]));
            assert_eq!(open_paths(&[two]), Vec::<PathBuf>::new());
        });
    }

    /// The synced marks a cycle may give next to what is open: not to the file,
    /// nor to a folder around it, until the pair closes it.
    #[test]
    fn a_folder_around_an_open_file_is_certified_only_once_it_is_closed() {
        use crate::cloud_filter_packaged_policy::{
            certifiable_entries, with_the_folders_around, VerifiedLocalEntry, VerifiedLocalProof,
        };
        with_isolated_index(async {
            let config = setup("/local", "one");
            let names = [
                "album",
                "album/deep",
                "album/deep/a.txt",
                "album/ok.txt",
                "z",
            ];
            let verified = names.map(|name| VerifiedLocalEntry {
                relative_path: name.to_string(),
                is_dir: !name.contains('.'),
                proof: VerifiedLocalProof {
                    size: 1,
                    modified_nanos: None,
                    volume_serial: None,
                    file_index: None,
                    usn: None,
                    content_sha256: None,
                    change_time: None,
                },
            });
            let certified = || -> Vec<String> {
                let root = &config.local_folder;
                let open = open_paths(std::slice::from_ref(&config));
                let left_out = with_the_folders_around(root, &open);
                let entries = certifiable_entries(root, &verified, &left_out);
                entries.into_iter().map(|e| e.relative_path).collect()
            };
            let quick_pass = |errors: &[&str], settled: &[String], conflicts| {
                let paths = HashSet::from(["album/deep/a.txt"]);
                let result = cycle(errors, &[]);
                record(&config, &result, &paths, settled, conflicts, false, false);
            };
            let a = || vec!["album/deep/a.txt".to_string()];
            assert_eq!(certified(), names);

            quick_pass(&[], &[], a());
            assert_eq!(certified(), ["album/ok.txt", "z"], "a conflict");
            quick_pass(&[], &a(), Vec::new());
            assert_eq!(certified(), names, "the conflict is closed");

            let refused = ["album/deep/a.txt: permission denied"];
            quick_pass(&refused, &[], Vec::new());
            assert_eq!(certified(), ["album/ok.txt", "z"], "an error");
            quick_pass(&[], &a(), Vec::new());
            assert_eq!(certified(), names, "the error is gone");
        });
    }

    #[test]
    fn removing_a_pair_removes_its_file_and_no_other() {
        with_isolated_index(async {
            let (gone, kept) = (setup("/gone", "one"), setup("/kept", "two"));
            let pair = |id: &str, config: &CloudConfig| CloudPathPair {
                id: id.to_string(),
                ..CloudPathPair::from_legacy(config)
            };
            let pairs = vec![pair("gone", &gone), pair("kept", &kept)];
            with_cloud_pairs_mut(|list| {
                list.pairs = pairs;
                Ok(())
            })
            .unwrap();
            conflict(&gone, "a.txt");
            conflict(&kept, "a.txt");
            with_cloud_pairs_mut(|list| {
                list.pairs.retain(|pair| pair.id == "kept");
                Ok(())
            })
            .unwrap();
            assert!(!file_of(&gone).unwrap().exists());
            assert!(file_of(&kept).unwrap().exists());
        });
    }
}
