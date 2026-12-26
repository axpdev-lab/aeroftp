use super::*;
use std::cell::{Cell, RefCell};

type Hook = Box<dyn FnOnce(&Path)>;
type KeepHook = Box<dyn FnOnce() -> Result<(), String>>;

thread_local! {
    static AFTER_PUBLISH: RefCell<Option<Hook>> = const { RefCell::new(None) };
    static AFTER_KEEP: RefCell<Option<KeepHook>> = const { RefCell::new(None) };
    pub(super) static RAW_COPY_FAILS: Cell<bool> = const { Cell::new(false) };
}

/// Run `hook` on the live path once, after the next publish wrote it and
/// before it is checked: another process that gets there first.
pub(crate) fn after_next_publish(hook: impl FnOnce(&Path) + 'static) {
    AFTER_PUBLISH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

pub(super) fn run_after_publish(live: &Path) {
    if let Some(hook) = AFTER_PUBLISH.with(|slot| slot.borrow_mut().take()) {
        hook(live);
    }
}

/// Run `hook` once, after the next publish kept what the database holds and
/// before it writes there. Its error stops the publish, as a full disk does.
fn after_next_keep(hook: impl FnOnce() -> Result<(), String> + 'static) {
    AFTER_KEEP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

pub(super) fn run_after_keep() -> Result<(), String> {
    match AFTER_KEEP.with(|slot| slot.borrow_mut().take()) {
        Some(hook) => hook(),
        None => Ok(()),
    }
}

/// A copy the test below can stop half way: a few pages at a time, saying so.
pub(super) fn pages_per_step() -> i32 {
    if std::env::var_os("AEROFTP_TEST_SLOW_COPY").is_some() {
        println!("SLOW COPY STEP");
        std::thread::sleep(Duration::from_millis(5));
        20
    } else {
        -1
    }
}

const WAL: &str = "WAL";
const NO_LOG: &str = "DELETE";

fn create(path: &Path, page_size: u32, mode: &str, rows: u32, value: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA page_size = {page_size}; PRAGMA journal_mode = {mode};
         CREATE TABLE t(id INTEGER PRIMARY KEY, value TEXT, filler BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
         INSERT INTO t(value, filler) SELECT '{value}', randomblob(200) FROM n;"
    ))
    .unwrap();
}

fn count(conn: &Connection, value: &str) -> i64 {
    conn.query_row("SELECT count(*) FROM t WHERE value = ?1", [value], |r| {
        r.get(0)
    })
    .unwrap()
}

fn add(conn: &Connection, value: &str) {
    conn.execute("INSERT INTO t(value) VALUES (?1)", [value])
        .unwrap();
}

struct Bench {
    dir: tempfile::TempDir,
    new: PathBuf,
    live: PathBuf,
    copy: PathBuf,
}

/// 300 "new" rows to publish over 300 "old" ones.
fn bench(new_page_size: u32, mode: &str) -> Bench {
    bench_over(new_page_size, 4096, mode)
}

fn bench_over(new_page_size: u32, live_page_size: u32, mode: &str) -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let (new, live, copy) = (path("new"), path("live.db"), path("live.db.before"));
    create(&new, new_page_size, NO_LOG, 300, "new");
    create(&live, live_page_size, mode, 300, "old");
    Bench {
        dir,
        new,
        live,
        copy,
    }
}

/// The connection the app keeps for its whole life reads the new rows, and
/// what it writes afterwards stays.
#[test]
fn an_open_connection_goes_on_in_the_published_database() {
    for mode in [WAL, NO_LOG] {
        let b = bench(4096, mode);
        let app = Connection::open(&b.live).unwrap();
        add(&app, "not yet in the main file");
        assert_eq!(
            publish(&b.new, &b.live, &b.copy).unwrap(),
            Before::Copy(b.copy.clone())
        );
        assert_eq!(count(&app, "new"), 300, "{mode}");
        assert_eq!(count(&app, "old"), 0, "{mode}");
        add(&app, "after");
        drop(app);
        check(&b.live).unwrap();
        assert_eq!(count(&Connection::open(&b.live).unwrap(), "after"), 1);
        let kept = Connection::open(&b.copy).unwrap();
        assert_eq!(count(&kept, "old"), 300);
        assert_eq!(count(&kept, "not yet in the main file"), 1, "{mode}");
    }
}

/// `VACUUM` would number the rows of a table without an index anew, and the
/// full-text index over it would point at the wrong ones.
#[test]
fn another_page_size_is_published_with_its_row_ids() {
    for page_size in [1024, 8192] {
        for open in [true, false] {
            let b = bench(page_size, WAL);
            let new = Connection::open(&b.new).unwrap();
            new.execute_batch(
                "CREATE TABLE notes(body TEXT);
                 CREATE VIRTUAL TABLE notes_fts USING fts5(body, content=notes, content_rowid=rowid);
                 INSERT INTO notes(rowid, body) VALUES (1, 'first'), (2, 'second'), (3, 'third');
                 INSERT INTO notes_fts(rowid, body) SELECT rowid, body FROM notes;
                 INSERT INTO notes_fts(notes_fts, rowid, body) VALUES ('delete', 1, 'first');
                 DELETE FROM notes WHERE rowid = 1;",
            )
            .unwrap();
            drop(new);
            let app = open.then(|| Connection::open(&b.live).unwrap());
            publish(&b.new, &b.live, &b.copy).unwrap();
            let conn = app.unwrap_or_else(|| Connection::open(&b.live).unwrap());
            assert_eq!(count(&conn, "new"), 300, "{page_size}");
            let found: String = conn
                .query_row(
                    "SELECT n.body FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid
                     WHERE notes_fts MATCH 'third'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(found, "third", "{page_size}");
        }
    }
}

#[test]
fn a_database_in_use_is_refused_and_keeps_its_rows() {
    for mode in [WAL, NO_LOG] {
        let b = bench(4096, mode);
        let writer = Connection::open(&b.live).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        add(&writer, "half");
        let refused = publish(&b.new, &b.live, &b.copy).unwrap_err();
        assert!(refused.text.contains("in use"), "{}", refused.text);
        assert!(!refused.only_in_copy);
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(count(&writer, "old"), 300);
        assert_eq!(count(&writer, "half"), 1);
        check(&b.live).unwrap();
    }
}

#[test]
fn a_missing_database_is_created_whatever_was_left_beside_it() {
    for left in ["-wal", "-journal", ""] {
        let b = bench(1024, WAL);
        if left == "-wal" {
            let conn = Connection::open(&b.live).unwrap();
            add(&conn, "in the log");
            std::fs::copy(sidecar(&b.live, left), b.dir.path().join("left")).unwrap();
            drop(conn);
        } else if left == "-journal" {
            std::fs::write(b.dir.path().join("left"), [0x5a; 9000]).unwrap();
        }
        std::fs::remove_file(&b.live).unwrap();
        if !left.is_empty() {
            std::fs::rename(b.dir.path().join("left"), sidecar(&b.live, left)).unwrap();
        }
        assert_eq!(
            publish(&b.new, &b.live, &b.copy).unwrap(),
            Before::Missing,
            "{left}"
        );
        assert!(!b.copy.exists(), "a copy of nothing is left, {left}");
        let conn = Connection::open(&b.live).unwrap();
        assert_eq!(count(&conn, "new"), 300, "{left}");
        drop(conn);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&b.live).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        put_back(&Before::Missing, &b.live).unwrap();
        assert_eq!(is_blank(&b.live), Ok(true), "{left}");
    }
}

/// A row saved after the copy was made and before the new rows went in was in
/// neither: an import undone afterwards lost it.
#[test]
fn nothing_is_saved_between_the_copy_and_the_import() {
    for mode in [WAL, NO_LOG] {
        for page_size in [4096, 8192] {
            let case = format!("{mode}, page {page_size}");
            let b = bench(page_size, mode);
            let writer = Connection::open(&b.live).unwrap();
            writer.busy_timeout(Duration::ZERO).unwrap();
            let writer = std::rc::Rc::new(writer);
            let (late, seen) = (writer.clone(), std::rc::Rc::new(Cell::new(None)));
            let saved = seen.clone();
            after_next_keep(move || {
                let done = late.execute("INSERT INTO t(value) VALUES ('late')", []);
                saved.set(Some(done.is_ok()));
                Ok(())
            });
            let before =
                publish(&b.new, &b.live, &b.copy).unwrap_or_else(|e| panic!("{case}: {}", e.text));
            let saved = seen.get().expect("setup: the hook ran");
            assert!(!saved, "a row went in after the copy, {case}");
            add(&writer, "after");
            put_back(&before, &b.live).unwrap();
            assert_eq!(count(&writer, "old"), 300, "{case}");
        }
    }
}

/// An app that starts while the import runs has the file open by the time the
/// import is undone. Its file must stay the one the path names, or what it
/// saves from then on is lost.
#[test]
fn putting_back_a_database_that_had_nothing_keeps_its_file() {
    for damaged in [false, true] {
        for truncated in [false, true] {
            let case = format!("damaged {damaged}, log truncated {truncated}");
            let b = bench(8192, WAL);
            if damaged {
                damage(&b.live, "all");
            } else {
                std::fs::remove_file(&b.live).unwrap();
            }
            let bytes = std::fs::read(&b.live).ok();
            let before =
                publish(&b.new, &b.live, &b.copy).unwrap_or_else(|e| panic!("{case}: {}", e.text));
            assert_eq!(
                before,
                if damaged {
                    Before::Damaged(b.copy.clone())
                } else {
                    Before::Missing
                },
                "setup"
            );
            let app = Connection::open(&b.live).unwrap();
            app.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            add(&app, "in the log");
            if truncated {
                app.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                    .unwrap();
            }
            put_back(&before, &b.live).unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(is_blank(&b.live), Ok(true), "the import stays, {case}");
            app.execute_batch("CREATE TABLE later(value); INSERT INTO later VALUES (1);")
                .unwrap();
            let saved: Result<i64, _> = Connection::open(&b.live).unwrap().query_row(
                "SELECT count(*) FROM later",
                [],
                |row| row.get(0),
            );
            assert_eq!(saved, Ok(1), "what the app saved is lost, {case}");
            check(&b.live).unwrap();
            assert_eq!(std::fs::read(&b.copy).ok(), bytes, "{case}");
        }
    }
}

/// The disk fills up while a database that was not there is written. Whoever
/// opened it in the meantime goes on in it, and it reads as a new one.
#[test]
fn a_refused_import_of_a_missing_database_leaves_an_empty_one() {
    let b = bench(4096, WAL);
    std::fs::remove_file(&b.live).unwrap();
    let app = std::rc::Rc::new(RefCell::new(None));
    let (opened, live) = (app.clone(), b.live.clone());
    after_next_keep(move || {
        *opened.borrow_mut() = Some(Connection::open(live).unwrap());
        Err("disk full (test)".to_string())
    });
    let refused = publish(&b.new, &b.live, &b.copy).unwrap_err();
    assert!(refused.text.contains("disk full"), "{}", refused.text);
    assert_eq!(is_blank(&b.live), Ok(true));
    assert!(!b.copy.exists(), "a copy of nothing is left");
    let app = app.take().expect("setup: the hook ran");
    app.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE later(value);")
        .unwrap();
    let tables: i64 = Connection::open(&b.live)
        .unwrap()
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tables, 1, "what the app saved is lost");
}

/// The import is in place when the copy is read: an error there would say that
/// nothing changed.
#[test]
fn a_copy_that_cannot_be_read_does_not_refuse_a_published_database() {
    let b = bench(4096, WAL);
    std::fs::remove_file(&b.live).unwrap();
    let copy = b.copy.clone();
    after_next_keep(move || std::fs::write(copy, [0x5a; 9000]).map_err(|e| e.to_string()));
    let before = publish(&b.new, &b.live, &b.copy)
        .unwrap_or_else(|e| panic!("refused, and written all the same: {}", e.text));
    assert_eq!(before, Before::Copy(b.copy.clone()));
    assert_eq!(count(&Connection::open(&b.live).unwrap(), "new"), 300);
    assert_eq!(std::fs::read(&b.copy).unwrap(), [0x5a; 9000]);
}

/// A dump of no bytes passes the check of a whole database, and published it
/// would empty the one in place.
#[test]
fn an_empty_backup_is_never_published() {
    let b = bench(4096, WAL);
    std::fs::write(&b.new, b"").unwrap();
    check(&b.new).expect("setup: SQLite finds nothing wrong with it");
    let refused = publish(&b.new, &b.live, &b.copy).expect_err("an empty backup was published");
    assert!(refused.text.contains("it is empty"), "{}", refused.text);
    assert_eq!(count(&Connection::open(&b.live).unwrap(), "old"), 300);
    assert!(!b.copy.exists());
}

/// The copy an earlier import left is all there is of what it replaced.
#[test]
fn a_copy_that_is_there_is_never_written_over() {
    let b = bench(4096, WAL);
    std::fs::write(&b.copy, b"first").unwrap();
    let refused = publish(&b.new, &b.live, &b.copy);
    assert_eq!(std::fs::read(&b.copy).ok().as_deref(), Some(&b"first"[..]));
    assert!(refused.is_err());
    assert_eq!(count(&Connection::open(&b.live).unwrap(), "old"), 300);
}

#[cfg(unix)]
#[test]
fn a_linked_database_is_refused_and_its_target_stays() {
    for what in ["whole", "damaged", "missing"] {
        let b = bench(4096, WAL);
        let outside = b.dir.path().join("outside.db");
        std::fs::rename(&b.live, &outside).unwrap();
        match what {
            "damaged" => damage(&outside, "all"),
            "missing" => std::fs::remove_file(&outside).unwrap(),
            _ => {}
        }
        std::os::unix::fs::symlink(&outside, &b.live).unwrap();
        let bytes = std::fs::read(&outside).ok();
        let refused = publish(&b.new, &b.live, &b.copy).map_err(|e| e.text);
        assert_eq!(std::fs::read(&outside).ok(), bytes, "written over, {what}");
        let text = refused.expect_err(what);
        assert!(text.contains("it is a link"), "{what}: {text}");
        assert!(b.live.is_symlink(), "{what}");
        assert!(!b.copy.exists(), "{what}");
    }
}

/// The bytes of a damaged database can hold chats and accounts: the copy is
/// for its owner, whatever mode the database had.
#[cfg(unix)]
#[test]
fn the_copy_of_a_damaged_database_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let b = bench(4096, WAL);
    std::fs::set_permissions(&b.live, std::fs::Permissions::from_mode(0o644)).unwrap();
    let app = Connection::open(&b.live).unwrap();
    add(&app, "in the log");
    damage(&b.live, "all");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let log = sidecar(&b.live, "-wal");
    assert_eq!((mode(&b.live), mode(&log)), (0o644, 0o644), "setup");
    let before = publish(&b.new, &b.live, &b.copy).unwrap();
    assert_eq!(before, Before::Damaged(b.copy.clone()), "setup");
    assert_eq!(mode(&b.copy), 0o600);
    assert_eq!(mode(&sidecar(&b.copy, "-wal")), 0o600, "its log");
}

/// Overwrite part of the file in place, as a bad disk or an older import did.
fn damage(live: &Path, what: &str) {
    let mut bytes = std::fs::read(live).unwrap();
    match what {
        "header" => bytes[..100].fill(0x5a),
        "all" => bytes.fill(0x5a),
        "body" => bytes[4096..].fill(0x5a),
        "cut" => bytes.truncate(5000),
        _ => unreachable!(),
    }
    let file = std::fs::OpenOptions::new().write(true).open(live).unwrap();
    std::io::Write::write_all(&mut &file, &bytes).unwrap();
    file.set_len(bytes.len() as u64).unwrap();
}

#[test]
fn a_damaged_database_is_replaced_and_kept() {
    const SIZES: [u32; 3] = [1024, 4096, 8192];
    for what in ["header", "all", "body", "cut"] {
        for (page_size, live_size) in SIZES.iter().flat_map(|new| SIZES.map(|live| (*new, live))) {
            for open in [false, true] {
                let case = format!("{what}, page {page_size} over {live_size}, open {open}");
                let b = bench_over(page_size, live_size, WAL);
                let app = open.then(|| {
                    let conn = Connection::open(&b.live).unwrap();
                    add(&conn, "in the log");
                    conn
                });
                damage(&b.live, what);
                let bytes = std::fs::read(&b.live).unwrap();
                let log = std::fs::read(sidecar(&b.live, "-wal")).ok();
                assert_eq!(log.is_some(), open, "setup: {case}");
                let before = publish(&b.new, &b.live, &b.copy)
                    .unwrap_or_else(|e| panic!("{case}: {}", e.text));
                drop(app);
                check(&b.live).unwrap();
                assert_eq!(
                    count(&Connection::open(&b.live).unwrap(), "new"),
                    300,
                    "{case}"
                );
                if let Before::Damaged(copy) = before {
                    assert_eq!(std::fs::read(&copy).unwrap(), bytes, "{case}");
                    let kept = std::fs::read(sidecar(&copy, "-wal")).ok();
                    assert!(kept == log, "the log is not the one kept, {case}");
                } else {
                    assert!(open || what == "body", "{case}: {before:?}");
                }
            }
        }
    }
}

/// The damage an import could leave before: a new database read with the log
/// of the one it replaced.
#[test]
fn a_database_paired_with_a_foreign_log_is_repaired() {
    let b = bench(4096, WAL);
    let other = Connection::open(&b.live).unwrap();
    other
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0; UPDATE t SET filler = randomblob(300) WHERE id > 200;",
        )
        .unwrap();
    let log = std::fs::read(sidecar(&b.live, "-wal")).unwrap();
    drop(other);
    create(&b.dir.path().join("third"), 4096, WAL, 40, "third");
    std::fs::rename(b.dir.path().join("third"), &b.live).unwrap();
    std::fs::write(sidecar(&b.live, "-wal"), log).unwrap();
    assert!(check(&b.live).is_err(), "the log damages it");
    publish(&b.new, &b.live, &b.copy).unwrap();
    assert_eq!(count(&Connection::open(&b.live).unwrap(), "new"), 300);
}

#[test]
fn a_damaged_database_that_cannot_be_kept_is_not_reset() {
    let b = bench(4096, WAL);
    damage(&b.live, "header");
    assert!(check(&b.live).is_err(), "setup: the damage took");
    let bytes = std::fs::read(&b.live).unwrap();
    RAW_COPY_FAILS.with(|fails| fails.set(true));
    let refused = publish(&b.new, &b.live, &b.copy);
    RAW_COPY_FAILS.with(|fails| fails.set(false));
    assert!(refused.is_err(), "reset without a copy");
    assert_eq!(std::fs::read(&b.live).unwrap(), bytes);
    assert!(!b.copy.exists(), "half a copy is left");
}

#[test]
fn a_damaged_backup_is_never_published() {
    for what in ["header", "body", "cut"] {
        let b = bench(4096, WAL);
        damage(&b.new, what);
        assert!(check(&b.new).is_err(), "setup: the damage took, {what}");
        assert!(publish(&b.new, &b.live, &b.copy).is_err(), "{what}");
        assert_eq!(count(&Connection::open(&b.live).unwrap(), "old"), 300);
        assert!(!b.copy.exists(), "{what}: the import began");
    }
}

#[test]
fn a_database_that_fails_the_check_goes_back() {
    let b = bench(4096, WAL);
    let app = Connection::open(&b.live).unwrap();
    add(&app, "in the log");
    drop(app);
    after_next_publish(|live| damage(live, "all"));
    let refused = publish(&b.new, &b.live, &b.copy).unwrap_err();
    assert!(refused.text.contains("put back"), "{}", refused.text);
    assert!(!refused.only_in_copy, "{}", refused.text);
    let conn = Connection::open(&b.live).unwrap();
    assert_eq!(count(&conn, "old"), 300);
    assert_eq!(count(&conn, "in the log"), 1);
}

/// Neither the import nor what was there: the copy is all that is left, and the
/// caller must be told so before it deletes it.
#[test]
fn a_database_that_cannot_go_back_stays_in_the_copy() {
    let b = bench(4096, WAL);
    let app = Connection::open(&b.live).unwrap();
    add(&app, "in the log");
    drop(app);
    after_next_publish(|live| {
        std::fs::remove_file(live).unwrap();
        std::fs::create_dir(live).unwrap();
    });
    let refused = publish(&b.new, &b.live, &b.copy).unwrap_err();
    assert!(
        refused.text.contains("was not put back"),
        "{}",
        refused.text
    );
    assert!(refused.only_in_copy, "{}", refused.text);
    check(&b.copy).unwrap();
    let kept = Connection::open(&b.copy).unwrap();
    assert_eq!(count(&kept, "old"), 300);
    assert_eq!(count(&kept, "in the log"), 1);
}

/// The disk fills up while a damaged database is written over.
#[test]
fn a_damaged_database_half_replaced_stays_in_the_copy() {
    let b = bench(4096, WAL);
    damage(&b.live, "all");
    let bytes = std::fs::read(&b.live).unwrap();
    after_next_keep(|| Err("disk full (test)".to_string()));
    let refused = publish(&b.new, &b.live, &b.copy).unwrap_err();
    assert!(refused.text.contains("disk full"), "{}", refused.text);
    assert!(refused.only_in_copy, "{}", refused.text);
    assert_eq!(std::fs::read(&b.copy).unwrap(), bytes);
}

#[test]
fn putting_back_returns_the_rows_still_in_the_log() {
    let b = bench(1024, WAL);
    let app = Connection::open(&b.live).unwrap();
    app.execute_batch("PRAGMA wal_autocheckpoint = 0").unwrap();
    add(&app, "in the log");
    let before = publish(&b.new, &b.live, &b.copy).unwrap();
    assert_eq!(count(&app, "in the log"), 0);
    put_back(&before, &b.live).unwrap();
    assert_eq!(count(&app, "in the log"), 1);
    assert_eq!(count(&app, "old"), 300);
    assert_eq!(count(&app, "new"), 0);
}

/// The database is damaged again after the import, with the app still on it:
/// the copy goes back whatever its pages are, and nothing stays beside it.
#[test]
fn putting_back_over_a_damaged_database_leaves_nothing_beside_the_copy() {
    let b = bench_over(1024, 8192, WAL);
    let before = publish(&b.new, &b.live, &b.copy).unwrap();
    let app = Connection::open(&b.live).unwrap();
    add(&app, "in the log");
    damage(&b.live, "all");
    put_back(&before, &b.live).unwrap();
    drop(app);
    check(&b.live).unwrap();
    assert_eq!(count(&Connection::open(&b.live).unwrap(), "old"), 300);
    assert!(!sidecar(&b.copy, "-resized").exists());
}

/// The process that copies, killed by the test after its first steps.
#[test]
fn the_copy_that_gets_killed() {
    let Some(dir) = std::env::var_os("AEROFTP_TEST_SLOW_COPY") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let _ = copy_db(&dir.join("new"), &dir.join("live.db"), false);
}

#[test]
fn a_copy_killed_half_way_leaves_the_previous_rows() {
    use std::io::BufRead;
    for mode in [WAL, NO_LOG] {
        let b = bench(4096, mode);
        create(&b.dir.path().join("big"), 4096, NO_LOG, 20_000, "new");
        std::fs::rename(b.dir.path().join("big"), &b.new).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sqlite_publish::tests::the_copy_that_gets_killed",
                "--nocapture",
            ])
            .env("AEROFTP_TEST_SLOW_COPY", b.dir.path())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let steps = std::io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .filter(|line| line.contains("SLOW COPY STEP"))
            .take(10)
            .count();
        assert_eq!(steps, 10);
        assert!(child.try_wait().unwrap().is_none(), "still copying");
        child.kill().unwrap();
        child.wait().unwrap();
        check(&b.live).unwrap();
        let conn = Connection::open(&b.live).unwrap();
        assert_eq!(
            (count(&conn, "old"), count(&conn, "new")),
            (300, 0),
            "{mode}"
        );
    }
}
