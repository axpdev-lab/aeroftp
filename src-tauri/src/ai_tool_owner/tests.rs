use super::*;
use crate::ai_core::runner::worker_credentials::{
    VaultWorkerCredentialSource, WorkerCredentialSource,
};
use crate::credential_store::CredentialStore;
use crate::provider_commands::isolated_account_fixture::in_isolated_child;
use crate::provider_commands::owner_after_unlock_tests::{
    connected, epoch, open_first_account, root, unlock_account, MASTER,
};
use crate::user_partitions as partitions;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn block_on<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(work)
}

/// One agent call; the error when it is refused, and whether the tool ran.
fn call(
    state: &ProviderState,
    tool: &str,
    args: Value,
    target: Option<u64>,
) -> (Result<(), String>, bool) {
    let ran = Cell::new(false);
    let result = block_on(run_on_turn_target(state, tool, &args, target, async {
        ran.set(true);
        Ok(())
    }));
    (result, ran.get())
}

#[track_caller]
fn refused(outcome: (Result<(), String>, bool)) {
    let (result, ran) = outcome;
    assert!(!ran, "the tool ran on the connection");
    let error = result.expect_err("the call was not refused");
    assert!(error.contains(CONNECTION_CHANGED_MARKER), "{error}");
}

#[track_caller]
fn runs(outcome: (Result<(), String>, bool)) {
    assert_eq!(outcome, (Ok(()), true));
}

fn second_account(conn: &mut rusqlite::Connection, first: i64) -> i64 {
    let second = partitions::create_user(conn, &root(), "Second", None, None, None)
        .unwrap()
        .id;
    partitions::set_active_user(conn, first).unwrap();
    second
}

/// The defect: the first account's connection stays open when the second one
/// comes in, and the agent of the second one could read, write and delete on it.
#[test]
fn another_account_cannot_use_the_open_connection() {
    if !in_isolated_child("ai_tool_owner::tests::another_account_cannot_use_the_open_connection") {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let state = connected();
    let old_turn = epoch(&state);
    runs(call(
        &state,
        "remote_delete",
        json!({"path": "/a"}),
        Some(old_turn),
    ));

    assert!(!unlock_account(&state, &conn, second, None));
    // A turn the second account starts now, and one the first had started.
    for target in [epoch(&state), old_turn] {
        refused(call(
            &state,
            "remote_list",
            json!({"path": "/"}),
            Some(target),
        ));
        refused(call(
            &state,
            "remote_delete",
            json!({"path": "/a"}),
            Some(target),
        ));
        refused(call(
            &state,
            "upload_files",
            json!({"paths": ["/x"]}),
            Some(target),
        ));
    }
    // What does not touch that connection is still the second account's to use.
    runs(call(&state, "local_list", json!({"path": "/"}), None));
    runs(call(
        &state,
        "remote_list",
        json!({"server": "mine", "path": "/"}),
        None,
    ));

    // Back on the first account: the connection crossed another one.
    assert!(!unlock_account(&state, &conn, first, None));
    refused(call(
        &state,
        "remote_list",
        json!({"path": "/"}),
        Some(epoch(&state)),
    ));
}

#[test]
fn a_turn_does_not_go_on_during_a_lock_nor_after_its_unlock() {
    if !in_isolated_child(
        "ai_tool_owner::tests::a_turn_does_not_go_on_during_a_lock_nor_after_its_unlock",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (_conn, _) = open_first_account();
    let state = connected();
    let before = epoch(&state);
    CredentialStore::lock();
    refused(call(&state, "remote_list", json!({}), Some(before)));
    refused(call(&state, "remote_edit", json!({}), Some(epoch(&state))));

    CredentialStore::unlock_with_master(MASTER, None).unwrap();
    assert!(state.renew_gui_owner_after_unlock());
    refused(call(&state, "remote_list", json!({}), Some(before)));
    // A message sent after the unlock.
    runs(call(&state, "remote_list", json!({}), Some(epoch(&state))));
}

/// The approval is awaited before the target is pinned, so an account that
/// changes while the window is open is seen after it.
#[test]
fn an_account_changed_while_the_approval_waited_is_refused() {
    if !in_isolated_child(
        "ai_tool_owner::tests::an_account_changed_while_the_approval_waited_is_refused",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let state = connected();
    let target = Some(epoch(&state));
    let chat = Some("chat");
    let asked = approval_session(chat).unwrap();
    let request = |session: String| async move {
        crate::ai_tools::prepare_backend_approval_request(
            Some(&session),
            "remote_mkdir",
            "call".into(),
            "chat-scope".into(),
            true,
            "m".into(),
        )
        .await
        .approval_required
    };
    assert!(block_on(request(asked.clone())));

    partitions::unlock_user(&conn, &root(), second, None).unwrap();
    // Given for the first account, presented under the second.
    let grant = block_on(crate::ai_tools::insert_grant_for_test(
        &asked,
        "remote_mkdir",
        "chat-scope",
    ));
    let now = approval_session(chat).unwrap();
    assert!(block_on(crate::ai_tools::ensure_ai_tool_approval(
        Some(&now),
        "remote_mkdir",
        "call",
        "chat-scope",
        Some(&grant),
    ))
    .is_err());
    // And without any approval, the target alone refuses it.
    refused(call(&state, "remote_mkdir", json!({"path": "/n"}), target));
}

#[test]
fn what_an_account_allowed_for_the_chat_ends_with_it() {
    if !in_isolated_child("ai_tool_owner::tests::what_an_account_allowed_for_the_chat_ends_with_it")
    {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let chat = Some("chat");
    let allowed = || {
        let session = approval_session(chat).unwrap();
        block_on(crate::ai_tools::ensure_ai_tool_approval(
            Some(&session),
            "local_write",
            "call",
            "chat-scope",
            None,
        ))
        .is_ok()
    };
    block_on(crate::ai_tools::insert_grant_for_test(
        &approval_session(chat).unwrap(),
        "local_write",
        "chat-scope",
    ));
    assert!(allowed());
    // A lock and unlock of the same account keeps it.
    CredentialStore::lock();
    CredentialStore::unlock_with_master(MASTER, None).unwrap();
    assert!(allowed());

    partitions::unlock_user(&conn, &root(), second, None).unwrap();
    assert!(!allowed(), "the second account inherited it");
    partitions::unlock_user(&conn, &root(), first, None).unwrap();
    assert!(!allowed(), "it came back with the first account");
}

/// Every way the account in use changes or is locked refuses the approval
/// windows that wait, and leaves the requests made before without one.
#[test]
fn a_change_of_account_or_a_lock_refuses_the_waiting_approvals() {
    if !in_isolated_child(
        "ai_tool_owner::tests::a_change_of_account_or_a_lock_refuses_the_waiting_approvals",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let mut survived = Vec::new();
    let mut after = |what: &str, change: &mut dyn FnMut()| {
        let asked = crate::ai_approval_window::selection();
        let mut waiting = crate::ai_approval_window::Waiting::for_test();
        change();
        if waiting.is_waiting() {
            survived.push(format!("{what}: the window"));
        }
        if asked == crate::ai_approval_window::selection() {
            survived.push(format!("{what}: the request"));
        }
    };
    after("the lock of the app", &mut CredentialStore::lock);
    CredentialStore::unlock_with_master(MASTER, None).unwrap();
    let store = CredentialStore::from_cache().unwrap();
    after("the lock of the account", &mut || {
        block_on(partitions::user_partitions_lock_session()).unwrap();
    });
    after("another account from the menu", &mut || {
        partitions::unlock_user_and_renew(&store, &conn, second, None, None).unwrap();
    });
    after("another account made the active one", &mut || {
        partitions::set_active_user(&conn, first).unwrap();
    });
    partitions::set_active_user(&conn, second).unwrap();
    after("the deletion of the account in use", &mut || {
        partitions::delete_user(&mut conn, second).unwrap();
    });
    assert!(survived.is_empty(), "left after {survived:#?}");
}

/// A request comes back to be shown under the account it was made for, or not
/// at all: not while that account is locked, nor after another one, which
/// another process may have selected without this one hearing of it.
#[test]
fn a_request_is_put_only_to_the_account_it_was_made_under() {
    if !in_isolated_child(
        "ai_tool_owner::tests::a_request_is_put_only_to_the_account_it_was_made_under",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = partitions::create_user(&mut conn, &root(), "Second", None, None, Some("pass"))
        .unwrap()
        .id;
    partitions::set_active_user(&conn, first).unwrap();
    let asked = approval_session(Some("chat")).unwrap();
    assert!(approval_can_be_asked(&asked).unwrap());
    assert!(
        !approval_can_be_asked("chat").unwrap(),
        "it names no account"
    );

    // As the CLI selects it: only the row.
    conn.execute(
        "UPDATE global_state SET value = ?1, updated_at = updated_at + 1 WHERE key = 'active_user_id'",
        [second.to_string()],
    )
    .unwrap();
    assert!(!approval_can_be_asked(&asked).unwrap());

    partitions::unlock_user(&conn, &root(), second, Some("pass")).unwrap();
    let asked = approval_session(Some("chat")).unwrap();
    assert!(approval_can_be_asked(&asked).unwrap());
    partitions::clear_user_session();
    assert!(!approval_can_be_asked(&asked).unwrap(), "it is locked");
}

/// Approved once, a moment before the account changed: the call that comes
/// after is another account's, and coming back does not bring it back.
#[test]
fn an_approval_given_once_does_not_outlive_its_account() {
    if !in_isolated_child(
        "ai_tool_owner::tests::an_approval_given_once_does_not_outlive_its_account",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let given = || {
        let session = approval_session(Some("chat")).unwrap();
        block_on(crate::ai_tools::insert_grant_once_for_test(
            &session,
            "local_write",
            "call",
        ))
    };
    let used = |grant: &str| {
        let session = approval_session(Some("chat")).unwrap();
        block_on(crate::ai_tools::ensure_ai_tool_approval(
            Some(&session),
            "local_write",
            "call",
            "chat-scope",
            Some(grant),
        ))
        .is_ok()
    };
    assert!(used(&given()));
    let (grant, kept) = (given(), given());
    partitions::unlock_user(&conn, &root(), second, None).unwrap();
    assert!(!used(&grant), "the second account used it");
    partitions::unlock_user(&conn, &root(), first, None).unwrap();
    assert!(!used(&kept), "it came back with the first account");

    // The same account after a lock: a plugin call names no turn, so nothing
    // else would stop it.
    let given_before_the_lock = given();
    CredentialStore::lock();
    CredentialStore::unlock_with_master(MASTER, None).unwrap();
    assert!(!used(&given_before_the_lock), "it outlived the lock");
}

/// A delegated worker reads the key again before each step. Without a check of
/// its own it stopped at the lock and went on after the unlock.
#[test]
fn a_delegated_worker_ends_with_the_lock_of_its_account() {
    if !in_isolated_child(
        "ai_tool_owner::tests::a_delegated_worker_ends_with_the_lock_of_its_account",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    CredentialStore::from_cache()
        .unwrap()
        .store(
            "config_ai_settings",
            &json!({"providers": [{
                "id": "local", "type": "ollama", "isEnabled": true,
                "baseUrl": "http://127.0.0.1:11434",
            }]})
            .to_string(),
        )
        .unwrap();
    let source = VaultWorkerCredentialSource::for_the_account_of_now().unwrap();
    assert!(source.model_pin("local").is_ok());
    CredentialStore::lock();
    assert!(source.model_pin("local").is_err());
    CredentialStore::unlock_with_master(MASTER, None).unwrap();
    assert!(
        source.model_pin("local").is_err(),
        "it went on after the unlock"
    );
    assert!(source.model_key("local").is_err());

    let source = VaultWorkerCredentialSource::for_the_account_of_now().unwrap();
    assert!(source.model_pin("local").is_ok());
    partitions::unlock_user(&conn, &root(), second, None).unwrap();
    assert!(
        source.model_pin("local").is_err(),
        "it went on for another account"
    );
}

#[test]
fn a_call_that_does_not_name_its_target_is_refused() {
    let state = ProviderState::new();
    refused(call(&state, "remote_list", json!({}), None));
    refused(call(&state, "remote_list", json!({"server": "  "}), None));
    refused(call(&state, "remote_edit", json!({"server": "s"}), None));
    refused(call(&state, "preview_edit", json!({"remote": true}), None));
    refused(call(&state, "a_tool_nobody_classified", json!({}), None));
    runs(call(&state, "remote_list", json!({"server": "s"}), None));
    runs(call(&state, "preview_edit", json!({}), None));
    runs(call(&state, "gui_run", json!({"intent": "connect"}), None));
}

/// What `gui_run` asks of the page on the open connection.
const GUI_RUN_ON_THE_CONNECTION: [&str; 4] = [
    r#"{"intent":"navigate","panel":"remote","path":"/a"}"#,
    r#"{"intent":"refresh","panel":"remote"}"#,
    r#"{"intent":"select","panel":"remote","mode":"all"}"#,
    r#"{"intent":"disconnect"}"#,
];

#[track_caller]
fn gui_run_refused(state: &ProviderState, target: Option<u64>) {
    for args in GUI_RUN_ON_THE_CONNECTION {
        let error = block_on(gui_run_target(
            state,
            &serde_json::from_str(args).unwrap(),
            target,
        ))
        .expect_err(args);
        assert!(error.contains(CONNECTION_CHANGED_MARKER), "{error}");
        // Before the approval too: the user is not asked about it.
        let error = block_on(ensure_turn_target(
            state,
            "gui_run",
            &serde_json::from_str(args).unwrap(),
            target,
        ))
        .expect_err(args);
        assert!(error.contains(CONNECTION_CHANGED_MARKER), "{error}");
    }
}

/// The page checks a target only when it is told one: a `gui_run` could move
/// and list the window on the connection every other tool was refused.
#[test]
fn a_gui_run_on_the_connection_is_held_to_the_target_of_the_turn() {
    let state = ProviderState::new();
    let turn = Some(epoch(&state));
    for args in GUI_RUN_ON_THE_CONNECTION {
        let args = serde_json::from_str(args).unwrap();
        assert_eq!(block_on(gui_run_target(&state, &args, turn)), Ok(turn));
    }
    gui_run_refused(&state, None);
    // What works on the page, or replaces the connection, names none.
    for args in [
        json!({"intent": "connect", "profile_id": "p"}),
        json!({"intent": "navigate", "panel": "local", "path": "/a"}),
        json!({"intent": "refresh", "panel": "local2"}),
        json!({"intent": "select", "panel": "local", "mode": "all"}),
        json!({"intent": "stop"}),
    ] {
        assert_eq!(block_on(gui_run_target(&state, &args, None)), Ok(None));
    }
    state.advance_gui_target();
    gui_run_refused(&state, turn);
}

/// Navigation Sync moves the remote panel along with a local folder, and only
/// the page knows whether it is on: it gets the target of the turn, also one
/// that is gone, and the local folder opens all the same.
#[test]
fn a_local_folder_goes_to_the_page_with_the_target_of_the_turn() {
    let state = ProviderState::new();
    let turn = Some(epoch(&state));
    let local = json!({"intent": "navigate", "panel": "local", "path": "/a"});
    assert_eq!(block_on(gui_run_target(&state, &local, turn)), Ok(turn));
    state.advance_gui_target();
    assert_eq!(block_on(gui_run_target(&state, &local, turn)), Ok(turn));
}

/// A Compare of two local folders needs no connection, and only the page knows
/// the sides: it gets the target of the turn also when that one was closed.
#[test]
fn a_compare_goes_to_the_page_with_the_target_of_the_turn() {
    let state = ProviderState::new();
    let turn = Some(epoch(&state));
    let compare = json!({"intent": "aerosync_compare"});
    assert_eq!(block_on(gui_run_target(&state, &compare, turn)), Ok(turn));
    state.advance_gui_target();
    assert_eq!(block_on(gui_run_target(&state, &compare, turn)), Ok(turn));
    // Without one the page runs it on two local folders and refuses a remote
    // side ("a Compare of the turn", guiRunTarget.wiring.test.ts).
    assert_eq!(block_on(gui_run_target(&state, &compare, None)), Ok(None));
    assert!(block_on(ensure_turn_target(&state, "gui_run", &compare, None)).is_ok());
}

/// What the text of a message and the answers of `gui_run` go by.
#[test]
fn the_open_connection_is_the_one_of_the_account_that_opened_it() {
    if !in_isolated_child(
        "ai_tool_owner::tests::the_open_connection_is_the_one_of_the_account_that_opened_it",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let nobody = ProviderState::new().gui_connection_owner();
    assert_eq!((nobody.owner, nobody.holds), (None, false));

    let state = connected();
    let key = || partitions::gui_account_snapshot().unwrap().selection_key();
    let opened = state.gui_connection_owner();
    assert_eq!(opened.owner, Some(key()));
    assert!(opened.holds);
    assert_eq!(opened.target, epoch(&state));

    assert!(!unlock_account(&state, &conn, second, None));
    let seen_by_second = state.gui_connection_owner();
    assert!(!seen_by_second.holds);
    assert_eq!(seen_by_second.owner, opened.owner, "still the first one's");
    assert_ne!(seen_by_second.owner, Some(key()));
}

#[test]
fn another_account_cannot_drive_the_window_on_the_open_connection() {
    if !in_isolated_child(
        "ai_tool_owner::tests::another_account_cannot_drive_the_window_on_the_open_connection",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let state = connected();
    let old_turn = epoch(&state);
    assert!(!unlock_account(&state, &conn, second, None));
    gui_run_refused(&state, Some(epoch(&state)));
    gui_run_refused(&state, Some(old_turn));
}

#[test]
fn a_connection_replaced_during_the_turn_is_refused() {
    let state = ProviderState::new();
    let turn = Some(epoch(&state));
    runs(call(&state, "remote_list", json!({}), turn));
    state.advance_gui_target();
    refused(call(&state, "remote_list", json!({}), turn));
}

/// As the CLI selects it: only the row, and the window hears of nothing.
fn select_as_another_program(conn: &rusqlite::Connection, user: i64) {
    conn.execute(
        "UPDATE global_state SET value = ?1, updated_at = updated_at + 1 WHERE key = 'active_user_id'",
        [user.to_string()],
    )
    .unwrap();
}

/// The saved profiles are those of the account in use when a tool reads them,
/// and the tools that read them hold no connection: a turn of the first
/// account listed the servers of the second.
#[test]
fn a_turn_does_not_read_the_saved_servers_of_another_account() {
    if !in_isolated_child(
        "ai_tool_owner::tests::a_turn_does_not_read_the_saved_servers_of_another_account",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);
    let turn = ProviderState::new().gui_connection_owner().account.unwrap();
    let list = |account: Option<&str>, during: &dyn Fn()| {
        block_on(run_for_turn_account(
            "server_list_saved",
            &json!({}),
            account,
            async {
                during();
                Ok("SERVERS")
            },
        ))
    };
    assert_eq!(list(Some(&turn), &|| {}), Ok("SERVERS"));
    assert!(list(None, &|| {}).is_err(), "it names no account");

    // Changed while the tool runs: what it read is not given back.
    let error = list(Some(&turn), &|| select_as_another_program(&conn, second)).unwrap_err();
    assert!(error.contains(CONNECTION_CHANGED_MARKER), "{error}");
    // And before it starts: it does not run.
    for args in [json!({"server": "s"}), json!({"server": "s", "path": "/"})] {
        let error = ensure_turn_account("remote_read", &args, Some(&turn)).unwrap_err();
        assert!(error.contains(CONNECTION_CHANGED_MARKER), "{error}");
    }
    assert!(ensure_turn_account("remote_read", &json!({"server": "s"}), None).is_err());
    // What reads no profile needs no account, but keeps the one it names.
    assert!(ensure_turn_account("local_read", &json!({}), None).is_ok());
    assert!(ensure_turn_account("local_read", &json!({}), Some(&turn)).is_err());
}

/// A tool opens its saved servers one after the other, each read from the
/// account in use then. With another one selected in between, the next opening
/// reached the server that account keeps under the same id, and wrote there.
#[test]
fn a_tool_opens_no_saved_server_of_an_account_selected_while_it_runs() {
    if !in_isolated_child(
        "ai_tool_owner::tests::a_tool_opens_no_saved_server_of_an_account_selected_while_it_runs",
    ) {
        return;
    }
    let _session = partitions::test_lock();
    let (mut conn, first) = open_first_account();
    let second = second_account(&mut conn, first);

    // It counts who reaches it and hangs up: no opening gets further.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let reached = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&reached);
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            count.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    let store = CredentialStore::from_cache().unwrap();
    for user in [first, second] {
        let profile = json!({
            "id": "server", "name": format!("Of {user}"), "protocol": "ftp",
            "host": "127.0.0.1", "port": port, "username": "u"
        });
        partitions::cli_replace_server_profiles_for_user(&store, user, &[profile]).unwrap();
    }

    let turn = ProviderState::new().gui_connection_owner().account.unwrap();
    let seen = RefCell::new(None);
    let answer: Result<(), String> = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_for_turn_account(
            "cross_profile_transfer",
            &json!({}),
            Some(&turn),
            async {
                let server = crate::ai_tools::load_saved_servers()?.remove(0);
                let _ = crate::ai_tools::create_temp_provider(&server).await;
                let before = reached.load(Ordering::SeqCst);
                select_as_another_program(&conn, second);
                let opened = crate::ai_tools::create_temp_provider(&server).await.err();
                let after = reached.load(Ordering::SeqCst);
                let listed = crate::ai_tools::load_saved_servers().err();
                *seen.borrow_mut() = Some((before, after, opened, listed));
                Ok(())
            },
        ));
    let (before, after, opened, listed) = seen.into_inner().expect("setup: the tool did not run");
    assert!(before > 0, "setup: the first opening reached no server");
    assert_eq!(after, before, "it opened the server of the second account");
    let opened = opened.expect("the second opening was not refused");
    assert!(opened.contains(CONNECTION_CHANGED_MARKER), "{opened}");
    let listed = listed.expect("it listed the servers of the second account");
    assert!(listed.contains(CONNECTION_CHANGED_MARKER), "{listed}");
    assert!(answer.is_err());

    // Outside a turn the account in use is the one asked for.
    let of_second = crate::ai_tools::load_saved_servers().unwrap();
    assert_eq!(of_second[0].name, format!("Of {second}"));
}

/// A tool keeps its target to the end, `gui_run` never holds it, and Stop
/// (which drops the call) gives it back at once.
#[tokio::test]
async fn a_disconnect_waits_for_the_tool_and_not_for_gui_run() {
    let state = ProviderState::new();
    let target = Some(epoch(&state));
    let brief = Duration::from_millis(50);
    let none = json!({});
    let mut upload = Box::pin(run_on_turn_target(
        &state,
        "upload_files",
        &none,
        target,
        std::future::pending::<Result<(), String>>(),
    ));
    assert!(tokio::time::timeout(brief, &mut upload).await.is_err());
    assert!(state.transfer_owner_write(brief).await.is_err());
    drop(upload);
    assert!(state.transfer_owner_write(brief).await.is_ok());

    run_on_turn_target(&state, "gui_run", &none, target, async {
        state.transfer_owner_write(brief).await.map(|_| ())
    })
    .await
    .expect("gui_run held the gate the page needs to connect");
}

#[test]
fn every_allowed_tool_says_how_it_uses_the_connection() {
    let missing: Vec<_> = crate::ai_tools::ALLOWED_TOOLS
        .iter()
        .filter(|tool| connection_use(tool).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "say in `connection_use` how these use the open connection: {missing:?}"
    );
}
