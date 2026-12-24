// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::*;

fn age(path: &Path, days: u64) {
    let time = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
    filetime::set_file_mtime(path, filetime::FileTime::from_system_time(time)).unwrap();
}

/// Version 4.2.9 on the same folder never takes what is in it for the user's:
/// its watcher and incremental cycle, then its full scan, by the rules copied
/// from it. This version's own rules hide it as well.
#[test]
fn version_4_2_9_skips_the_folder() {
    // v4.2.9, `providers/atomic_write.rs`, `is_download_staging_dir_name`.
    let staging = [
        ".aeroftp-proton-bulk-",
        ".aeroftp-mega-bulk-",
        ".aeroftp-proton-dl-",
        ".aeroftp-name-probe-",
    ];
    assert!(staging.iter().any(|prefix| NAME.starts_with(prefix)));
    // v4.2.9, `sync_exclude.rs`, `VAULT_LOCK_SUFFIX`: excluded by
    // `scan_decision` with any exclude list.
    assert!(NAME.ends_with(".aerolock"));

    assert!(crate::providers::atomic_write::is_download_staging_dir_name(NAME));
    let excludes = crate::sync::compile_excludes(&[]).unwrap();
    assert!(excludes.is_excluded(&format!("docs/{NAME}/big.bin.aerotmp")));
}

/// A finished download takes the place of what was there when it began, and
/// of nothing else: a file edited, replaced, created or deleted meanwhile
/// decides, on a volume that can refuse to replace a file and on one that
/// cannot.
#[test]
fn a_finished_download_replaces_only_what_was_there_before() {
    type Meanwhile = fn(&Path);
    let untouched: Meanwhile = |_| {};
    let edited: Meanwhile = |to| std::fs::write(to, "edited here meanwhile").unwrap();
    let deleted: Meanwhile = |to| std::fs::remove_file(to).unwrap();
    #[allow(unused_mut)]
    let mut cases: Vec<(&str, Option<&str>, Meanwhile, Option<&str>)> = vec![
        ("still absent", None, untouched, Some("downloaded")),
        ("created", None, edited, Some("edited here meanwhile")),
        ("unchanged", Some("old"), untouched, Some("downloaded")),
        ("edited", Some("old"), edited, Some("edited here meanwhile")),
        ("deleted", Some("old"), deleted, None),
    ];
    // Same size and same time: only the file itself tells it from the old one.
    #[cfg(unix)]
    cases.push((
        "replaced",
        Some("old"),
        |to| {
            let time = std::fs::metadata(to).unwrap().modified().unwrap();
            let new = to.with_file_name("new");
            std::fs::write(&new, "new").unwrap();
            filetime::set_file_mtime(&new, filetime::FileTime::from_system_time(time)).unwrap();
            std::fs::rename(&new, to).unwrap();
        },
        Some("new"),
    ));
    for no_replace in [true, false] {
        #[cfg(not(windows))]
        crate::NEITHER_NO_REPLACE_NOR_LINK.with(|flag| flag.set(!no_replace));
        #[cfg(windows)]
        if !no_replace {
            continue;
        }
        for (case, here, meanwhile, after) in &cases {
            let case = format!("{case}, no-replace rename: {no_replace}");
            let dir = tempfile::tempdir().unwrap();
            let to = dir.path().join("note.txt");
            if let Some(here) = here {
                std::fs::write(&to, here).unwrap();
            }
            let before = Destination::read(&to).unwrap();
            let staged = dir.path().join("staged");
            std::fs::write(&staged, "downloaded").unwrap();
            meanwhile(&to);

            let placed = publish(&staged, &to, &before);
            let now = std::fs::read_to_string(&to).ok();
            assert_eq!(now.as_deref(), *after, "{case}: what is there now");
            let expected = *after == Some("downloaded");
            assert_eq!(placed.unwrap(), expected, "{case}: placed");
            assert_eq!(staged.exists(), !expected, "{case}: the staged file");
        }
    }
    #[cfg(not(windows))]
    crate::NEITHER_NO_REPLACE_NOR_LINK.with(|flag| flag.set(false));
}

/// Opened again after a crash or an interruption, the folder keeps the part a
/// resume goes on from and drops the file that was finished. Closed, it goes
/// away once it is empty.
#[test]
fn the_folder_keeps_a_part_and_drops_a_finished_file() {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("big.bin");
    let stage = Stage::open(dir.path()).unwrap();
    let staged = stage.path_for(&to);
    let part = staged.with_file_name("big.bin.aerotmp");
    std::fs::write(&staged, "finished, never placed").unwrap();
    std::fs::write(&part, "half").unwrap();
    age(&part, 30);
    drop(stage);
    assert!(staged.exists(), "setup: closed with files in it");

    let stage = Stage::open(dir.path()).unwrap();
    assert_eq!(stage.path_for(&to), staged, "the resume looks here");
    assert!(!staged.exists(), "the finished file is dropped");
    assert_eq!(std::fs::read(&part).unwrap(), b"half", "the part is kept");
    std::fs::remove_file(&part).unwrap();
    drop(stage);
    assert!(!dir.path().join(NAME).exists(), "closed empty, it goes");
}

/// A link at the folder's name is never written through.
#[cfg(unix)]
#[test]
fn a_link_at_the_folders_name_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let other = elsewhere.path().join("other.txt");
    std::fs::write(&other, "not ours").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.path().join(NAME)).unwrap();
    assert!(Stage::open(dir.path()).is_err());
    assert!(other.exists(), "nothing behind the link is touched");
}

/// The sweep of a cycle removes finished files, and the parts once none is
/// recent.
#[test]
fn a_sweep_removes_what_nobody_comes_back_for() {
    for (days, kept) in [(1, true), (8, false)] {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(NAME);
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("done.txt"), "finished").unwrap();
        for part in ["big.bin.aerotmp", "big.bin.aerosrctmp"] {
            std::fs::write(stage.join(part), "half").unwrap();
            age(&stage.join(part), days);
        }
        sweep(&stage);
        assert!(!stage.join("done.txt").exists(), "{days} days");
        assert_eq!(stage.join("big.bin.aerotmp").exists(), kept, "{days} days");
        assert_eq!(stage.exists(), kept, "{days} days: the folder");
    }
}
