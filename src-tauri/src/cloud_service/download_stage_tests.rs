// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::*;
use crate::file_identity::{VolumeIs, NEW_FILE_ID_HERE, NO_FILE_ID_HERE};

/// The folder `Stage::open` gives when nobody else uses it.
fn open(parent: &Path) -> Stage {
    Stage::open(parent)
        .unwrap()
        .expect("setup: nobody uses the folder")
}

/// Another process with the folder of `parent` open: a lock taken through a
/// handle of its own is refused to this one all the same.
fn in_use_elsewhere(parent: &Path) -> File {
    let lock = File::create(parent.join(NAME).join(LOCK)).unwrap();
    lock.try_lock().expect("setup: the other process locks it");
    lock
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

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
    // Same size and same time: only its change time tells it from the old one.
    #[cfg(unix)]
    cases.push((
        "replaced",
        Some("old"),
        |to| {
            let time = std::fs::metadata(to).unwrap().modified().unwrap();
            // Past the clock tick of the old one's own change.
            std::thread::sleep(Duration::from_millis(50));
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

/// FAT, exFAT and some network disks give a file another number when it comes
/// back into memory, and exFAT its modification time as its change time: that
/// is no save, neither for a download that takes its place nor for an upload.
/// On a disk that keeps the numbers it is another file. A folder renamed over
/// another shows both: the same path, another number, and not one time of the
/// file moves.
#[cfg(target_os = "linux")]
#[test]
fn a_file_with_another_number_is_another_one_where_the_disk_keeps_numbers() {
    use std::os::unix::fs::MetadataExt;
    for (case, order, kept_numbers, same) in [
        (
            "the same change time",
            std::cmp::Ordering::Equal,
            false,
            true,
        ),
        (
            "an earlier change time",
            std::cmp::Ordering::Less,
            false,
            true,
        ),
        (
            "a later change time",
            std::cmp::Ordering::Greater,
            false,
            false,
        ),
        (
            "kept, the same change time",
            std::cmp::Ordering::Equal,
            true,
            false,
        ),
        (
            "kept, an earlier change time",
            std::cmp::Ordering::Less,
            true,
            false,
        ),
    ] {
        let _volume = (!kept_numbers).then(|| VolumeIs::new(&NEW_FILE_ID_HERE));
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        let (to, other) = (docs.join("note.txt"), dir.path().join("other"));
        let time = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        let write = |folder: &Path| {
            let _ = std::fs::remove_dir_all(folder);
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("note.txt"), "old").unwrap();
        };
        let change = |folder: &Path| filetime::set_file_mtime(folder.join("note.txt"), time);
        let changed = |path: &Path| {
            let meta = std::fs::metadata(path).unwrap();
            (meta.ctime(), meta.ctime_nsec())
        };
        // The last changes of the two follow one another with nothing between
        // them, or a pause: on a busy machine a clock tick can end while a whole
        // file is written. Each attempt takes new files, as Linux may give a
        // finer time to one whose time was read.
        let as_wanted = (0..200).any(|_| {
            write(&docs);
            write(&other);
            let (first, second) = match order {
                std::cmp::Ordering::Less => (&other, &docs),
                _ => (&docs, &other),
            };
            change(first).unwrap();
            if order != std::cmp::Ordering::Equal {
                std::thread::sleep(Duration::from_millis(50));
            }
            change(second).unwrap();
            changed(&other.join("note.txt")).cmp(&changed(&to)) == order
        });
        assert!(as_wanted, "setup, {case}");

        let number = std::fs::metadata(&to).unwrap().ino();
        let before = Destination::read(&to).unwrap();
        let sent = super::super::CloudService::local_file_state(&to).unwrap();
        std::fs::rename(&docs, dir.path().join("away")).unwrap();
        std::fs::rename(&other, &docs).unwrap();
        assert_ne!(std::fs::metadata(&to).unwrap().ino(), number, "setup");

        let still = super::super::CloudService::local_file_is_still(&to, &sent);
        assert_eq!(still, same, "{case}: an upload");
        let staged = dir.path().join("staged");
        std::fs::write(&staged, "downloaded").unwrap();
        let placed = publish(&staged, &to, &before).unwrap();
        assert_eq!(placed, same, "{case}: a download");
    }
}

/// Opened again after a crash or an interruption, the folder keeps the part a
/// resume goes on from and drops the file that was finished. Closed, it goes
/// away once it is empty.
#[test]
fn the_folder_keeps_a_part_and_drops_a_finished_file() {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("big.bin");
    let stage = open(dir.path());
    let staged = stage.path_for(&to);
    let part = staged.with_file_name("big.bin.aerotmp");
    std::fs::write(&staged, "finished, never placed").unwrap();
    std::fs::write(&part, "half").unwrap();
    age(&part, 30);
    drop(stage);
    assert!(staged.exists(), "setup: closed with files in it");

    let stage = open(dir.path());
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

/// While another process downloads into the folder, nothing in it is touched:
/// not by a download that asks for it, which gets none, and not by a sweep.
/// Once that process is gone, whatever way it ended, the folder is free.
#[test]
fn a_folder_in_use_by_another_process_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let stage = dir.path().join(NAME);
    std::fs::create_dir(&stage).unwrap();
    let other = in_use_elsewhere(dir.path());
    let files = [LOCK, "done.txt", "old.bin.aerotmp"];
    for name in &files[1..] {
        std::fs::write(stage.join(name), "theirs").unwrap();
        age(&stage.join(name), 30);
    }

    assert!(Stage::open(dir.path()).unwrap().is_none(), "given away");
    assert_eq!(names_in(&stage), files, "after a download asked for it");
    sweep(&stage);
    assert_eq!(names_in(&stage), files, "after a sweep");

    drop(other);
    drop(open(dir.path()));
    assert_eq!(names_in(&stage), [LOCK, "old.bin.aerotmp"], "free again");
    sweep(&stage);
    assert!(!stage.exists(), "nothing of it is left");
}

/// The folder a download holds is refused to every other one until it ends.
#[test]
fn a_folder_is_given_to_one_download_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let first = open(dir.path());
    let part = first.path_for(Path::new("big.bin.aerotmp"));
    std::fs::write(&part, "half").unwrap();
    assert!(Stage::open(dir.path()).unwrap().is_none(), "while it runs");
    drop(first);
    assert!(part.exists(), "setup: closed with a part in it");
    let second = open(dir.path());
    assert!(part.exists(), "kept for the resume");
    drop(second);
}

/// A folder of that name without AeroCloud's lock file is the user's, or
/// another program's: no download uses it and nothing in it is removed. An
/// empty one is what a crash right after its creation leaves, and is used.
#[test]
fn a_folder_without_the_lock_file_is_not_aeroclouds() {
    let dir = tempfile::tempdir().unwrap();
    let stage = dir.path().join(NAME);
    std::fs::create_dir(&stage).unwrap();
    let theirs = ["old.bin.aerotmp", "report.txt"];
    for name in theirs {
        std::fs::write(stage.join(name), "the user's").unwrap();
        age(&stage.join(name), 30);
    }
    let refused = Stage::open(dir.path()).err().expect("opened");
    assert_eq!(refused.kind(), ErrorKind::AlreadyExists);
    assert_eq!(names_in(&stage), theirs, "after a download asked for it");
    sweep(&stage);
    assert_eq!(names_in(&stage), theirs, "after a sweep");

    for name in theirs {
        std::fs::remove_file(stage.join(name)).unwrap();
    }
    sweep(&stage);
    assert!(stage.exists(), "an empty one may be about to be used");
    drop(open(dir.path()));
    assert!(!stage.exists());
}

/// The disks of these tests where nobody knows of the other computers: one
/// with no lock to ask without waiting, one that does not identify its files,
/// and one that gives them another number at every look. The folder is not "in
/// use" for that, or it would be at every cycle.
const UNKNOWN: [&std::thread::LocalKey<std::cell::Cell<bool>>; 3] =
    [&NO_LOCK_HERE, &NO_FILE_ID_HERE, &NEW_FILE_ID_HERE];

/// There a download goes in this computer's own folder, whose leftovers are
/// removed as elsewhere. What is around it can be another computer's and stays.
#[test]
fn where_the_lock_proves_nothing_a_computer_uses_its_own_folder() {
    for volume in UNKNOWN {
        let _volume = VolumeIs::new(volume);
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(NAME);
        let own = stage.join(this_computer());
        std::fs::create_dir_all(&own).unwrap();
        let files = [LOCK, "done.txt", "old.bin.aerotmp"];
        for name in files {
            std::fs::write(stage.join(name), "").unwrap();
            age(&stage.join(name), 30);
        }
        for name in &files[1..] {
            std::fs::write(own.join(name), "").unwrap();
            age(&own.join(name), 30);
        }
        let theirs = || {
            let mut names = names_in(&stage);
            names.retain(|name| *name != this_computer());
            names
        };

        let held = open(dir.path());
        assert_eq!(held.path_for(Path::new("a/new.txt")), own.join("new.txt"));
        assert_eq!(names_in(&own), ["old.bin.aerotmp"], "the part is kept");
        assert_eq!(theirs(), files, "after a download asked for it");
        drop(held);
        sweep(&stage);
        assert!(!own.exists(), "the old part and its folder stay");
        assert_eq!(theirs(), files, "after a sweep");
    }
}

/// The architecture finding of the review of 6113944d4 on #1789: a download
/// refuses a link in the place of this computer's own folder, and a sweep went
/// through it and removed the files on the other side.
#[cfg(unix)]
#[test]
fn a_sweep_does_not_go_through_a_link() {
    for volume in UNKNOWN {
        let _volume = VolumeIs::new(volume);
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(NAME);
        let elsewhere = dir.path().join("elsewhere");
        for folder in [&stage, &elsewhere] {
            std::fs::create_dir(folder).unwrap();
        }
        std::fs::write(stage.join(LOCK), "").unwrap();
        let files = ["mine.txt", "old.bin.aerotmp"];
        for name in files {
            std::fs::write(elsewhere.join(name), "").unwrap();
            age(&elsewhere.join(name), 30);
        }
        std::os::unix::fs::symlink(&elsewhere, stage.join(this_computer())).unwrap();
        sweep(&stage);
        assert_eq!(names_in(&elsewhere), files);
    }
}

/// Two computers with one name, and two that share a home folder, have folders
/// of their own; the app and the CLI of one computer have the same.
#[test]
fn a_computer_keeps_a_folder_of_its_own() {
    let [one, two] = [(); 2].map(|()| tempfile::tempdir().unwrap());
    // The folder of the app's data can be missing.
    let missing = one.path().join("data");
    let id = computer_id_in(&missing).unwrap();
    assert_eq!(computer_id_in(&missing).unwrap(), id, "read again");
    let other = computer_id_in(two.path()).unwrap();
    let name = folder_name(&id, b"1", b"localhost");
    assert_ne!(name, folder_name(&other, b"1", b"localhost"), "one name");
    assert_ne!(name, folder_name(&id, b"1", b"other"), "one home");
    // CodeRabbit 5052569086 on #1789.
    let both = folder_name(&id, b"2", b"localhost");
    assert_ne!(name, both, "one home and one name");
    // An image of a container can have none, or an empty one.
    #[cfg(target_os = "linux")]
    let known = std::fs::metadata("/etc/machine-id").is_ok_and(|meta| meta.len() > 0);
    #[cfg(not(target_os = "linux"))]
    let known = cfg!(any(target_os = "macos", windows));
    assert!(!known || !machine_id().is_empty(), "the system knows it");
    assert_eq!(machine_id(), machine_id(), "asked again");
}

/// A name that refuses to be read for a moment, as one being removed does on
/// Windows, is asked again and not given up.
#[cfg(unix)]
#[test]
fn an_identifier_that_is_refused_for_a_moment_is_asked_again() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let made = computer_id_in(dir.path()).unwrap();
    let path = dir.path().join("computer-id");
    let mode = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
    mode(0).unwrap();
    // Root reads it all the same.
    let waited = std::cell::Cell::new(std::fs::read(&path).is_ok());
    let found = computer_id_waiting(dir.path(), || {
        waited.set(true);
        mode(0o600).unwrap();
    });
    assert_eq!(found.unwrap(), made);
    assert!(waited.get());
}

/// Processes that all find no identifier, or a file that holds none, agree on
/// the one that is made.
#[test]
fn an_identifier_is_made_once() {
    for before in [
        None,
        Some(&b""[..]),
        Some(&b"no id"[..]),
        Some(&b"\xff"[..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        if let Some(damaged) = before {
            std::fs::write(dir.path().join("computer-id"), damaged).unwrap();
        }
        let ids: Vec<String> = std::thread::scope(|scope| {
            let asked = [(); 8].map(|()| scope.spawn(|| computer_id_in(dir.path()).unwrap()));
            asked.map(|id| id.join().unwrap()).to_vec()
        });
        assert!(
            uuid::Uuid::try_parse(&ids[0]).is_ok(),
            "{before:?}: {ids:?}"
        );
        assert!(ids.iter().all(|id| *id == ids[0]), "{before:?}: {ids:?}");
        assert_eq!(computer_id_in(dir.path()).unwrap(), ids[0], "{before:?}");
        assert_eq!(names_in(dir.path()), ["computer-id"], "what is left");
    }
}

/// CodeRabbit 5052569089 on #1789: two processes that found the same damaged
/// file each made an identifier, and one went on with the one that did not
/// stay. The second waits for the first, and reads what it saved.
#[test]
fn a_damaged_identifier_is_repaired_by_one_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("computer-id");
    std::fs::write(&path, "").unwrap();
    let elsewhere = temp_reservation::hold_as_another_process(&path);
    std::thread::scope(|scope| {
        let (waits, waited) = std::sync::mpsc::channel();
        let folder = dir.path();
        let second = scope.spawn(move || {
            computer_id_waiting(folder, || {
                let _ = waits.send(());
                std::thread::sleep(Duration::from_millis(10));
            })
            .unwrap()
        });
        // One that does not wait ends, and its end of the channel with it.
        waited.recv().expect("it waits for the first");
        let saved = new_id();
        std::fs::write(&path, &saved).unwrap();
        drop(elsewhere);
        assert_eq!(second.join().unwrap(), saved, "it has one of its own");
    });
}

/// CodeRabbit 5051091364 on #1789: with nothing but the lock file in it the
/// folder was removed there too, under a computer that may just have made it.
#[test]
fn where_the_lock_proves_nothing_the_folder_itself_stays() {
    for volume in UNKNOWN {
        let _volume = VolumeIs::new(volume);
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(NAME);
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join(LOCK), "").unwrap();
        sweep(&stage);
        assert_eq!(names_in(&stage), [LOCK], "after a sweep");
        drop(open(dir.path()));
        assert_eq!(names_in(&stage), [LOCK], "after a download");
    }
}

/// The architecture finding of the same review: two syncs into one folder, the
/// app and the CLI, wrote the same staged file where the disk has no lock, and
/// one could publish the other's. The second waits, on any disk.
#[test]
fn two_downloads_of_one_computer_exclude_each_other_on_any_disk() {
    for volume in UNKNOWN {
        let _volume = VolumeIs::new(volume);
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(NAME);
        let first = open(dir.path());
        assert!(
            Stage::open(dir.path()).unwrap().is_none(),
            "in this process"
        );
        drop(first);
        let elsewhere = temp_reservation::hold_as_another_process(&stage);
        assert!(Stage::open(dir.path()).unwrap().is_none(), "in another one");
        drop(elsewhere);
        drop(open(dir.path()));
    }
}

/// Where the disk locks a file and does not identify it, another computer that
/// holds the lock is still seen.
#[test]
fn without_file_ids_a_lock_of_another_computer_is_seen() {
    for volume in [&NO_FILE_ID_HERE, &NEW_FILE_ID_HERE] {
        let _volume = VolumeIs::new(volume);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(NAME)).unwrap();
        let _other = in_use_elsewhere(dir.path());
        assert!(Stage::open(dir.path()).unwrap().is_none(), "given away");
    }
}

/// A process started during a download holds a copy of its lock for an instant.
/// The folder is free when the download ends, not when that copy goes.
#[test]
fn a_folder_given_back_is_free_whoever_else_has_its_lock_open() {
    let dir = tempfile::tempdir().unwrap();
    let held = open(dir.path());
    std::fs::write(held.path_for(Path::new("f.bin.aerotmp")), "").unwrap();
    let _copy = held.lock.as_ref().unwrap().try_clone().unwrap();
    drop(held);
    assert!(
        dir.path().join(NAME).join(LOCK).exists(),
        "setup: it stays, for the part in it"
    );
    drop(open(dir.path()));
}

/// Each interrupted download expires on its own, its part together with the
/// record that resumes it: a recent one keeps no other, and the newer of the
/// two files gives the age.
#[test]
fn each_interrupted_download_expires_on_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let stage = dir.path().join(NAME);
    std::fs::create_dir(&stage).unwrap();
    for (name, days) in [
        (LOCK, 30),
        ("old.bin.aerotmp", 8),
        ("old.bin.aerosrctmp", 9),
        ("recent.bin.aerotmp", 1),
        ("recent.bin.aerosrctmp", 1),
        // Started long ago, and still growing yesterday.
        ("slow.bin.aerotmp", 1),
        ("slow.bin.aerosrctmp", 20),
    ] {
        std::fs::write(stage.join(name), "half").unwrap();
        age(&stage.join(name), days);
    }
    sweep(&stage);
    assert_eq!(
        names_in(&stage),
        [
            LOCK,
            "recent.bin.aerosrctmp",
            "recent.bin.aerotmp",
            "slow.bin.aerosrctmp",
            "slow.bin.aerotmp",
        ]
    );
}

/// The sweep of a cycle removes finished files, and the parts once none is
/// recent.
#[test]
fn a_sweep_removes_what_nobody_comes_back_for() {
    for (days, kept) in [(1, true), (8, false)] {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join(NAME);
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join(LOCK), "").unwrap();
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
