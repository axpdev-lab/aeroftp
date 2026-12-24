//! The AeroAgent approval window.
//!
//! When an AeroAgent tool needs the user's approval outside the chat panel, the
//! request is shown in a dedicated window (`ai-approval.html`) instead of the
//! chat webview. Only that window can answer: `ai_approval_decide` accepts a
//! decision solely from a window whose label this module created and still has
//! pending. Labels are chosen by the backend when the window is built, the
//! webviews have no permission to create windows, and a label cannot be forged
//! from JavaScript, so the chat webview (the page that renders what the agent
//! reads) can ask for an approval but cannot grant one.
//!
//! A window closed without a decision counts as a refusal. So does one still
//! open when its turn is stopped, the account changes or the app is locked:
//! what it shows was asked of the user who was there.

use crate::provider_commands::CONNECTION_CHANGED_MARKER;
use serde::Serialize;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Prefix of every approval window label.
pub(crate) const LABEL_PREFIX: &str = "ai-approval-";

/// What the approval window shows.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalPrompt {
    /// Human label of the action, e.g. "Write Local File".
    pub action: String,
    /// The details lines (paths, command, credentials notice).
    pub message: String,
    /// True when the chat panel already asked for a chat-wide approval.
    pub remember_for_session: bool,
    /// True when this tool may be allowed for the rest of the chat: the
    /// window then offers the choice (never for delete, trash, shell...).
    pub allow_session_grant: bool,
}

/// The user's answer in the approval window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalDecision {
    pub approved: bool,
    /// The "for the rest of this chat" box was ticked.
    pub remember_for_session: bool,
}

const REFUSED: ApprovalDecision = ApprovalDecision {
    approved: false,
    remember_for_session: false,
};

struct Pending {
    prompt: ApprovalPrompt,
    responder: oneshot::Sender<ApprovalDecision>,
}

/// The unlock and the account a request was made under. Every change of
/// account and every lock moves it, so a request that names an older one was
/// asked of somebody who may not be there any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Selection(u64);

/// The requests waiting for an answer, and the selection they are held to.
/// Both under one lock: a request is either refused by the change, or finds
/// the selection moved when it comes to be shown.
struct Board(Mutex<(Selection, BTreeMap<String, Pending>)>);

static BOARD: Board = Board::new();

/// The answer to what was asked under a selection that is over. It starts like
/// the refusal of a changed connection, so the page ends the turn, and does
/// not hand the model a refusal to go on from.
pub(crate) fn selection_is_over() -> String {
    format!("{CONNECTION_CHANGED_MARKER}: the account changed or was locked; nothing was done")
}

/// The selection of now, for a request made now.
pub(crate) fn selection() -> Selection {
    BOARD.selection()
}

/// The account changed or was locked, or the app was: refuse every request
/// that waits, whose window then closes ([`ask`]). Called where the change is
/// made, not by the page, and before and after a change that takes two steps.
pub(crate) fn refuse_all_waiting() {
    BOARD.refuse_all();
}

impl Board {
    const fn new() -> Self {
        Self(Mutex::new((Selection(0), BTreeMap::new())))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Selection, BTreeMap<String, Pending>)> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn selection(&self) -> Selection {
        self.lock().0
    }

    fn refuse_all(&self) {
        let mut board = self.lock();
        board.0 .0 += 1;
        // The askers wake on the dropped responders.
        board.1.clear();
    }

    /// Registers a prompt under a fresh label and returns the label with the
    /// receiver that resolves to the user's decision; `None` when the
    /// selection it was asked under is over.
    fn register(
        &self,
        prompt: ApprovalPrompt,
        asked: Selection,
    ) -> Option<(String, oneshot::Receiver<ApprovalDecision>)> {
        let mut board = self.lock();
        if board.0 != asked {
            return None;
        }
        let label = format!("{LABEL_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let (responder, receiver) = oneshot::channel();
        board.1.insert(label.clone(), Pending { prompt, responder });
        Some((label, receiver))
    }

    /// The prompt for the window with this label, refused for any other window.
    fn prompt_for(&self, label: &str) -> Result<ApprovalPrompt, String> {
        if !label.starts_with(LABEL_PREFIX) {
            return Err("Only the approval window can read an approval request.".to_string());
        }
        self.lock()
            .1
            .get(label)
            .map(|p| p.prompt.clone())
            .ok_or_else(|| "This approval request is no longer pending.".to_string())
    }

    /// Delivers a decision from the window with this label, refused for any
    /// other window. Consumes the request, so a decision is taken at most once.
    fn decide(&self, label: &str, decision: ApprovalDecision) -> Result<(), String> {
        if !label.starts_with(LABEL_PREFIX) {
            return Err("Only the approval window can answer an approval request.".to_string());
        }
        let entry = self
            .lock()
            .1
            .remove(label)
            .ok_or_else(|| "This approval request is no longer pending.".to_string())?;
        // The waiting side may have given up already; nothing else to do then.
        let _ = entry.responder.send(decision);
        Ok(())
    }

    /// Drops the request of a window that went away: its receiver resolves as
    /// a refusal.
    fn forget(&self, label: &str) {
        self.lock().1.remove(label);
    }
}

/// Shows `prompt` in a new approval window and waits for the user's answer.
/// A refusal when the user refuses or closes the window and when the turn is
/// stopped, [`selection_is_over`] when the selection it was asked under is: the
/// window is then closed, or not opened at all. `still_there` says whether the
/// account the request was made under is the one in use: read again while the
/// window is open, for a change made by another process, which refuses nothing
/// here ([`refuse_all_waiting`]).
pub(crate) async fn ask(
    app: &tauri::AppHandle,
    prompt: ApprovalPrompt,
    asked: Selection,
    stop: &CancellationToken,
    still_there: impl Fn() -> Result<bool, String>,
) -> Result<ApprovalDecision, String> {
    let open = |label| open_window(app, label);
    let close = |label: &str| {
        use tauri::Manager;
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.close();
        }
    };
    ask_on(
        &BOARD,
        prompt,
        asked,
        stop,
        account_left(still_there),
        open,
        close,
    )
    .await
}

/// How often an open window asks whether its account is still the one in use.
const ACCOUNT_CHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// Resolves once `still_there` answers no. A read that fails is tried again:
/// the approval itself is held to the account, whatever the window shows.
async fn account_left(still_there: impl Fn() -> Result<bool, String>) {
    loop {
        tokio::time::sleep(ACCOUNT_CHECK).await;
        if let Ok(false) = still_there() {
            return;
        }
    }
}

/// [`ask`] on a given board, with the window in the caller's hands.
async fn ask_on<Opened: Future<Output = Result<(), String>>>(
    board: &Board,
    prompt: ApprovalPrompt,
    asked: Selection,
    stop: &CancellationToken,
    account_left: impl Future<Output = ()>,
    open: impl FnOnce(String) -> Opened,
    close: impl FnOnce(&str),
) -> Result<ApprovalDecision, String> {
    if stop.is_cancelled() {
        return Ok(REFUSED);
    }
    let Some((label, receiver)) = board.register(prompt, asked) else {
        return Err(selection_is_over());
    };
    if let Err(e) = open(label.clone()).await {
        board.forget(&label);
        return Err(e);
    }
    // The request may be over since it was registered: the window that has
    // just come up is closed at once, and cannot read it.
    let mut left = false;
    let answer = tokio::select! {
        biased;
        () = stop.cancelled() => None,
        answer = receiver => answer.ok(),
        () = account_left => {
            left = true;
            None
        }
    };
    if answer.is_none() {
        board.forget(&label);
        close(&label);
    }
    // Given for the user who was there: a change since then voids it.
    if left || board.selection() != asked {
        return Err(selection_is_over());
    }
    Ok(answer.unwrap_or(REFUSED))
}

/// Building a window touches GTK on Linux: marshal it onto the main thread
/// (LT1, the same discipline as the extract window).
async fn open_window(app: &tauri::AppHandle, label: String) -> Result<(), String> {
    let (built_tx, built_rx) = oneshot::channel();
    let app_main = app.clone();
    app.run_on_main_thread(move || {
        let _ = built_tx.send(build_window(&app_main, &label));
    })
    .map_err(|e| format!("Failed to open the approval window: {e}"))?;
    match built_rx.await {
        Ok(built) => built.map_err(|e| format!("Failed to open the approval window: {e}")),
        Err(_) => Err("Failed to open the approval window.".to_string()),
    }
}

fn build_window(app: &tauri::AppHandle, label: &str) -> Result<(), String> {
    use tauri::Manager;

    let mut builder =
        tauri::WebviewWindowBuilder::new(app, label, crate::app_page_url("ai-approval.html"))
            .title("AeroFTP")
            .inner_size(520.0, 380.0)
            .min_inner_size(420.0, 300.0)
            .resizable(true)
            .center()
            .always_on_top(true)
            .focused(true);
    #[cfg(not(target_os = "macos"))]
    {
        builder = builder.decorations(false);
    }
    // Keep the global app menu off this window (GTK stack overflow with
    // appmenu-gtk-module, see `secondary_window_menu`).
    #[cfg(target_os = "linux")]
    if let Some(menu) = crate::secondary_window_menu(app) {
        builder = builder.menu(menu);
    }
    if let Some(main) = app.get_webview_window("main") {
        builder = builder
            .parent(&main)
            .map_err(|e| format!("cannot attach to the main window: {e}"))?;
    }
    if let Some(dir) = crate::portable::webview_data_dir() {
        builder = builder.data_directory(dir);
    }
    let window = builder.build().map_err(|e| e.to_string())?;
    // GTK hands every window the global app menu: not this one.
    let _ = window.remove_menu();
    // A dead web process would leave a grey window that can only refuse; a
    // reload shows the request again, which stays pending until answered.
    #[cfg(target_os = "linux")]
    crate::webview_recovery::install(&window);

    let label_owned = label.to_string();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            BOARD.forget(&label_owned);
        }
    });
    Ok(())
}

/// Read by the approval window to show its request. Async so it does not run
/// on the main thread (see `sync_command_audit`); it only reads a map.
#[tauri::command]
pub async fn ai_approval_prompt(window: tauri::WebviewWindow) -> Result<ApprovalPrompt, String> {
    BOARD.prompt_for(window.label())
}

/// The approval window's answer. Any other window is refused.
#[tauri::command]
pub async fn ai_approval_decide(
    window: tauri::WebviewWindow,
    approved: bool,
    remember_for_session: Option<bool>,
) -> Result<(), String> {
    BOARD.decide(
        window.label(),
        ApprovalDecision {
            approved,
            remember_for_session: approved && remember_for_session.unwrap_or(false),
        },
    )?;
    let _ = window.close();
    Ok(())
}

/// A request on screen, for the tests of what closes it.
#[cfg(test)]
pub(crate) struct Waiting(String, oneshot::Receiver<ApprovalDecision>);

#[cfg(test)]
impl Waiting {
    pub(crate) fn for_test() -> Self {
        let prompt = ApprovalPrompt {
            action: "Save Note".to_string(),
            message: "entry: of the first account".to_string(),
            remember_for_session: false,
            allow_session_grant: true,
        };
        let (label, receiver) = BOARD.register(prompt, selection()).unwrap();
        Self(label, receiver)
    }

    /// Whether its window can still read it, or the asker still waits.
    pub(crate) fn is_waiting(&mut self) -> bool {
        BOARD.prompt_for(&self.0).is_ok()
            || self.1.try_recv() == Err(oneshot::error::TryRecvError::Empty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    fn prompt() -> ApprovalPrompt {
        ApprovalPrompt {
            action: "Write Local File".to_string(),
            message: "path: /tmp/x".to_string(),
            remember_for_session: false,
            allow_session_grant: true,
        }
    }

    const YES: ApprovalDecision = ApprovalDecision {
        approved: true,
        remember_for_session: false,
    };

    #[test]
    fn approval_windows_count_as_secondary_and_lose_the_app_menu() {
        assert!(crate::is_secondary_window_label(&format!(
            "{LABEL_PREFIX}abc"
        )));
        assert!(crate::is_secondary_window_label("extract-2"));
        assert!(crate::is_secondary_window_label("splashscreen"));
        assert!(!crate::is_secondary_window_label("main"));
    }

    #[test]
    fn the_main_window_cannot_answer_a_pending_request() {
        let board = Board::new();
        let (label, mut receiver) = board.register(prompt(), board.selection()).unwrap();
        assert!(board.decide("main", YES).is_err());
        assert!(board.prompt_for("main").is_err());
        // Still pending, still unanswered.
        assert!(receiver.try_recv().is_err());
        assert!(board.prompt_for(&label).is_ok());
        board.forget(&label);
    }

    #[test]
    fn an_unknown_approval_label_cannot_answer_either() {
        let board = Board::new();
        let (label, mut receiver) = board.register(prompt(), board.selection()).unwrap();
        assert!(board.decide(&format!("{LABEL_PREFIX}forged"), YES).is_err());
        assert!(receiver.try_recv().is_err());
        board.forget(&label);
    }

    #[test]
    fn the_approval_window_answers_once() {
        let board = Board::new();
        let (label, mut receiver) = board.register(prompt(), board.selection()).unwrap();
        assert_eq!(board.prompt_for(&label).unwrap(), prompt());
        board.decide(&label, YES).unwrap();
        assert_eq!(receiver.try_recv(), Ok(YES));
        assert!(
            board.decide(&label, YES).is_err(),
            "a second decision must be refused"
        );
    }

    #[test]
    fn closing_the_window_without_answering_is_a_refusal() {
        let board = Board::new();
        let (label, receiver) = board.register(prompt(), board.selection()).unwrap();
        board.forget(&label);
        let answer = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async { receiver.await.unwrap_or(REFUSED) });
        assert!(!answer.approved);
    }

    /// Asks with a window that opens at once and calls `opened` when it is up.
    /// The answer (`None`: the turn is over, as the page is told), whether a
    /// window was opened, whether it was closed.
    fn ask_and(
        board: &Board,
        asked: Selection,
        stop: &CancellationToken,
        opened: impl FnOnce(&str),
    ) -> (Option<ApprovalDecision>, bool, bool) {
        ask_while(board, asked, stop, std::future::pending(), opened)
    }

    /// [`ask_and`], with the account in use gone when `left` resolves.
    fn ask_while(
        board: &Board,
        asked: Selection,
        stop: &CancellationToken,
        left: impl Future<Output = ()>,
        opened: impl FnOnce(&str),
    ) -> (Option<ApprovalDecision>, bool, bool) {
        let (shown, closed) = (Cell::new(false), Cell::new(false));
        let open = |label: String| {
            shown.set(true);
            opened(&label);
            std::future::ready(Ok(()))
        };
        let answer = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let asking = ask_on(board, prompt(), asked, stop, left, open, |_| {
                    closed.set(true)
                });
                tokio::time::timeout(Duration::from_secs(5), asking)
                    .await
                    .expect("the window still waits for an answer")
            });
        let over = |e: String| assert!(e.starts_with("CONNECTION_CHANGED:"), "{e}");
        (answer.map_err(over).ok(), shown.get(), closed.get())
    }

    #[test]
    fn stop_closes_the_window_of_its_turn_and_no_other() {
        let board = Board::new();
        let (stopped, other) = (CancellationToken::new(), CancellationToken::new());
        let answer = ask_and(&board, board.selection(), &stopped, |_| stopped.cancel());
        assert_eq!(answer, (Some(REFUSED), true, true));
        let answer = ask_and(&board, board.selection(), &other, |label| {
            board.decide(label, YES).unwrap();
        });
        assert_eq!(answer, (Some(YES), true, false));
    }

    #[test]
    fn a_turn_already_stopped_opens_no_window() {
        let board = Board::new();
        let stopped = CancellationToken::new();
        stopped.cancel();
        let answer = ask_and(&board, board.selection(), &stopped, |label| {
            board.forget(label);
        });
        assert_eq!(answer, (Some(REFUSED), false, false));
    }

    #[test]
    fn a_request_from_before_the_change_opens_no_window() {
        let board = Board::new();
        let asked = board.selection();
        board.refuse_all();
        let answer = ask_and(&board, asked, &CancellationToken::new(), |label| {
            board.forget(label);
        });
        assert_eq!(answer, (None, false, false));
    }

    /// The request is registered before its window is up.
    #[test]
    fn a_change_while_the_window_is_built_closes_it_unread() {
        let board = Board::new();
        let read = Cell::new(true);
        let answer = ask_and(
            &board,
            board.selection(),
            &CancellationToken::new(),
            |label| {
                board.refuse_all();
                read.set(board.prompt_for(label).is_ok());
            },
        );
        assert_eq!(answer, (None, true, true));
        assert!(!read.get(), "the window can still read the request");
    }

    /// The window answered, and the account changed before the answer was read.
    #[test]
    fn an_approval_given_just_before_the_change_is_refused() {
        let board = Board::new();
        let answer = ask_and(
            &board,
            board.selection(),
            &CancellationToken::new(),
            |label| {
                board.decide(label, YES).unwrap();
                board.refuse_all();
            },
        );
        assert_eq!(answer.0, None);
    }

    /// Another process selects another account: nothing here refuses the
    /// request, so the open window has to find out by itself. A read that
    /// fails says nothing about the account, and does not close it.
    #[test]
    fn a_window_closes_when_another_process_changes_the_account() {
        let board = Board::new();
        let reads = Cell::new(0);
        let still_there = || {
            reads.set(reads.get() + 1);
            match reads.get() {
                1 => Ok(true),
                2 => Err("the database is busy".to_string()),
                _ => Ok(false),
            }
        };
        let label = std::cell::RefCell::new(String::new());
        let answer = ask_while(
            &board,
            board.selection(),
            &CancellationToken::new(),
            account_left(still_there),
            |opened| *label.borrow_mut() = opened.to_string(),
        );
        assert_eq!(answer, (None, true, true));
        assert_eq!(reads.get(), 3);
        assert!(
            board.prompt_for(&label.borrow()).is_err(),
            "the window can still read the request"
        );
    }

    /// L14 of the 4.2.1 review: Linux release builds load this window from
    /// the local server (`app_page_url`), a remote origin for the ACL, and
    /// the capability named no remote URL, so `start_dragging` from the
    /// custom titlebar was refused and the undecorated window could not be
    /// moved. The capability has to cover that origin as well as the bundled
    /// page, for this window only and with nothing more than dragging.
    #[test]
    fn the_approval_capability_covers_the_page_on_every_build() {
        use tauri::utils::acl::capability::Capability;
        let capability: Capability =
            serde_json::from_str(include_str!("../capabilities/ai-approval.json")).unwrap();
        let linux_release = url::Url::parse("http://127.0.0.1:14321/ai-approval.html").unwrap();
        let remote = capability
            .remote
            .as_ref()
            .map(|r| r.urls.as_slice())
            .unwrap_or(&[]);
        assert!(
            remote.iter().any(|pattern| pattern
                .parse::<tauri::utils::acl::RemoteUrlPattern>()
                .is_ok_and(|p| p.test(&linux_release))),
            "no remote URL of the capability matches {linux_release}: {remote:?}"
        );
        assert!(
            capability.local,
            "the bundled page (dev, macOS, Windows) lost it"
        );
        assert_eq!(
            serde_json::to_value(&capability.windows).unwrap(),
            serde_json::json!(["ai-approval-*"])
        );
        assert_eq!(
            serde_json::to_value(&capability.permissions).unwrap(),
            serde_json::json!(["core:window:allow-start-dragging"])
        );
        assert!(capability.webviews.is_empty() && capability.platforms.is_none());
    }
}
