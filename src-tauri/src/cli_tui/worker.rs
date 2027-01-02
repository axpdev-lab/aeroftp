use crate::cli_tui::session::TuiSessionIdentity;
use ftp_client_gui_lib::util::scratch::PrivateTemp;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use zeroize::Zeroize;

/// The remote file an edit opens in `$EDITOR`. It goes with its last holder, so
/// an editor that did not start and a message nobody received leave nothing.
/// Once the editor has started it is the user's only copy of what they write:
/// it then stays, however the edit ends, unless it was [`Self::saved`].
#[derive(Debug, Clone)]
pub struct StagedEdit(Arc<Staged>);

#[derive(Debug)]
struct Staged {
    /// Taken only when this is dropped.
    temp: Option<PrivateTemp>,
    path: PathBuf,
    unsaved: AtomicBool,
}

/// The edits that stayed on the disk, for the line printed once the screen is
/// gone.
static KEPT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.unsaved.load(Ordering::Relaxed) {
            return;
        }
        if let Some(temp) = self.temp.take() {
            let path = temp.keep();
            KEPT.lock().unwrap_or_else(|e| e.into_inner()).push(path);
        }
    }
}

/// The edits kept since the last call.
pub fn take_kept_edits() -> Vec<PathBuf> {
    std::mem::take(&mut *KEPT.lock().unwrap_or_else(|e| e.into_inner()))
}

impl StagedEdit {
    /// Where the remote file `name` is to be downloaded; not created yet. The
    /// name is the server's: what Windows reads as a path, or refuses in a file
    /// name, becomes `_`. The extension stays, for the editor to go by.
    pub fn new(name: &str) -> std::io::Result<Self> {
        let name: String = name
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();
        let temp = PrivateTemp::new(&format!("edit-{name}"))?;
        Ok(Self(Arc::new(Staged {
            path: temp.path().to_path_buf(),
            temp: Some(temp),
            unsaved: AtomicBool::new(false),
        })))
    }

    pub fn path(&self) -> String {
        self.0.path.to_string_lossy().into_owned()
    }

    /// The editor has started.
    pub fn opened(&self) {
        self.0.unsaved.store(true, Ordering::Relaxed);
    }

    /// The server has the edit.
    pub fn saved(&self) {
        self.0.unsaved.store(false, Ordering::Relaxed);
    }

    /// `reason`, after where the user's text is when it stays: the status line
    /// cuts a long message at its end.
    pub fn failure(&self, reason: &str) -> String {
        if self.0.unsaved.load(Ordering::Relaxed) {
            format!("your edit is kept in {} ({reason})", self.path())
        } else {
            reason.to_string()
        }
    }
}

impl PartialEq for StagedEdit {
    fn eq(&self, other: &Self) -> bool {
        self.0.path == other.0.path
    }
}

impl Eq for StagedEdit {}

/// A profile credential (password / token) carried from the DiscoveryHub form
/// (B4) to the worker. The inner secret is zeroized on drop and redacted in
/// `Debug`, so it never lands in a log line, a status string, or a panic
/// payload. `Eq`/`PartialEq` compare the inner value so `WorkerCommand` stays
/// `Eq`-clean. The vault write happens in the worker; the TUI only holds it long
/// enough to send it across the channel.
#[derive(Clone, Default)]
pub struct TuiSecret(String);

impl TuiSecret {
    /// Expose the raw secret. Call sites are limited to the worker's vault write
    /// and the form's masked-length render; never log the result.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.chars().count()
    }

    pub fn push(&mut self, c: char) {
        self.0.push(c);
    }

    pub fn pop(&mut self) {
        self.0.pop();
    }
}

impl fmt::Debug for TuiSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never render the secret; only whether one is present and its length.
        write!(f, "TuiSecret(len={})", self.0.chars().count())
    }
}

impl PartialEq for TuiSecret {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for TuiSecret {}

impl Drop for TuiSecret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// A profile draft built by the DiscoveryHub form (B4) and persisted by the
/// worker. Typed (not `serde_json::Value`) so `WorkerCommand` stays `Eq`-clean;
/// the worker turns it into the GUI `ServerProfile` JSON shape. An empty `id`
/// means "create" (the worker mints one); a non-empty `id` means "edit".
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct TuiProfileDraft {
    pub id: String,
    pub name: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub initial_path: String,
    pub local_initial_path: String,
}

pub type WorkerCommandSender = mpsc::UnboundedSender<WorkerCommand>;
pub type WorkerCommandReceiver = mpsc::UnboundedReceiver<WorkerCommand>;
pub type WorkerEventSender = mpsc::UnboundedSender<WorkerEvent>;
pub type WorkerEventReceiver = mpsc::UnboundedReceiver<WorkerEvent>;

pub struct TuiWorkerClient {
    pub commands: WorkerCommandSender,
    pub events: WorkerEventReceiver,
}

pub fn worker_channels() -> (TuiWorkerClient, WorkerCommandReceiver, WorkerEventSender) {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();

    (
        TuiWorkerClient {
            commands: command_tx,
            events: event_rx,
        },
        command_rx,
        event_tx,
    )
}

/// Direction of a queued transfer.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TransferDirection {
    Download,
    Upload,
}

impl TransferDirection {
    pub fn label(self) -> &'static str {
        match self {
            TransferDirection::Download => "download",
            TransferDirection::Upload => "upload",
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum WorkerCommand {
    OpenSession {
        identity: TuiSessionIdentity,
        initial_cwd: String,
    },
    List {
        path: String,
    },
    Stat {
        path: String,
    },
    Mkdir {
        path: String,
    },
    Remove {
        path: String,
        recursive: bool,
    },
    Rename {
        from: String,
        to: String,
    },
    Download {
        id: u64,
        remote_path: String,
        local_path: String,
    },
    Upload {
        id: u64,
        local_path: String,
        remote_path: String,
    },
    Cancel,
    /// Disconnect the live session and drop it (Esc -> back to the IntroHub).
    /// The TUI has already reset its session state optimistically; the worker
    /// closes the provider so the connection is not leaked.
    Disconnect,
    /// Remove the `.aerotmp` partial for a transfer dropped from the queue, so
    /// clearing a cancelled transfer also discards its resumable leftover.
    DiscardPartial {
        local_path: String,
    },
    // Phase 3 dual-pane: local filesystem operations (independent of remote session).
    LocalList {
        path: String,
    },
    LocalStat {
        path: String,
    },
    /// Create a directory on the LOCAL filesystem (dual-pane mkdir on the Local
    /// side). Distinct from `Mkdir`, which targets the remote provider.
    LocalMkdir {
        path: String,
    },
    /// Delete an entry on the LOCAL filesystem (dual-pane delete on the Local
    /// side). `recursive` removes a directory and its contents.
    LocalRemove {
        path: String,
        recursive: bool,
    },
    /// Rename/move an entry on the LOCAL filesystem (dual-pane rename on the
    /// Local side). Distinct from `Rename`, which targets the remote provider.
    LocalRename {
        from: String,
        to: String,
    },
    /// Persist the favorite flag for a saved profile (vault
    /// `config_favorite_servers`). Fire-and-forget: the IntroHub flips its own
    /// display state optimistically and asks the worker to persist.
    ToggleFavorite {
        profile_id: String,
    },
    /// Add/remove a saved profile to/from a named group (vault
    /// `config_server_groups`), creating the group when the name is new. The
    /// named generalisation of `ToggleFavorite` (#320); fire-and-forget, the
    /// IntroHub already updated its in-memory group state.
    ToggleGroupMembership {
        profile_id: String,
        group_name: String,
    },
    /// Rename a group across `config_server_groups`. Fire-and-forget.
    RenameGroup {
        old_name: String,
        new_name: String,
    },
    /// Delete a group (members untouched, only the grouping is removed) from
    /// `config_server_groups`. Fire-and-forget.
    DeleteGroup {
        name: String,
    },
    /// Delete a saved profile from the named user's partition (B4
    /// DiscoveryHub): drop the row by id, then prune the id from
    /// `config_server_groups` and `config_favorite_servers`, and best-effort
    /// delete its `server_<id>` credential. Optimistic: the IntroHub already
    /// removed the row. Fire-and-forget like the favourite/group flips.
    DeleteProfile {
        user_name: String,
        profile_id: String,
    },
    /// Create (empty `draft.id`) or edit (non-empty `draft.id`) a saved profile
    /// in the named user's partition (B4). When `secret` is `Some`, the password
    /// is dual-written under `server_<id>` (vault + user partition). Optimistic;
    /// fire-and-forget. The worker mints the id on create and echoes it back so
    /// the IntroHub can adopt it.
    SaveProfile {
        user_name: String,
        draft: TuiProfileDraft,
        secret: Option<TuiSecret>,
    },
    /// Probe reachability of a saved profile (DNS/TCP/TLS/HTTP) via the shared
    /// `server_health_check`, without opening a provider session. Reports back a
    /// `HealthReady` event the IntroHub renders as a status dot.
    HealthCheck {
        profile_id: String,
        host: String,
        port: u16,
        protocol: String,
        endpoint: Option<String>,
    },
    /// Refresh storage quota for a saved profile via a transient provider
    /// connection (the same `storage_info` path as `df`). Reports a
    /// `QuotaReady` event and persists the result to the bookmark `lastQuota`.
    RefreshQuota {
        identity: TuiSessionIdentity,
        profile_id: String,
    },
    /// Read a file for the read-only viewer (`v`): the worker reads a capped
    /// prefix, decodes it (or flags it binary), and replies with `FileContent`.
    /// `local` selects the local filesystem instead of the remote provider.
    ViewFile {
        path: String,
        local: bool,
    },
    /// Compute the recursive size of a directory (`Ctrl+S`): total bytes and file
    /// count under `path`. `local` selects the local filesystem.
    SizeRecursive {
        path: String,
        local: bool,
    },
    /// Create an empty file (`N`). `local` selects the local filesystem instead
    /// of the remote provider. Reports a `PathReady`/`Failed` like the other
    /// mutations so the listing refreshes.
    Touch {
        path: String,
        local: bool,
    },
    /// Edit step 1 (`o`): download a remote file to a temp path so the run loop
    /// can open it in `$EDITOR`. Replies with `EditReady` (carrying the
    /// staged file) or `Failed`.
    EditFetch {
        remote_path: String,
    },
    /// Edit step 2: re-upload the edited temp file to the remote path, then
    /// delete the temp. Replies with `EditDone` (a listing refresh follows) or
    /// `Failed`.
    EditCommit {
        remote_path: String,
        staged: StagedEdit,
    },
    /// Send a `SITE` command on the live FTP/FTPS session (palette `site`).
    /// The line was validated when the palette submitted it; its `Debug`
    /// shows the verb only, never the arguments. Replies with `SiteReply`.
    Site {
        args: ftp_client_gui_lib::providers::ftp_site::SiteArgs,
    },
}

impl WorkerCommand {
    #[allow(dead_code)]
    pub fn operation(&self) -> TuiWorkerOperation {
        match self {
            WorkerCommand::OpenSession { .. } => TuiWorkerOperation::Connect,
            WorkerCommand::List { .. } => TuiWorkerOperation::List,
            WorkerCommand::Stat { .. } => TuiWorkerOperation::Stat,
            WorkerCommand::Mkdir { .. } => TuiWorkerOperation::Mkdir,
            WorkerCommand::Remove { .. } => TuiWorkerOperation::Remove,
            WorkerCommand::Rename { .. } => TuiWorkerOperation::Rename,
            WorkerCommand::Download { .. } | WorkerCommand::Upload { .. } => {
                TuiWorkerOperation::Transfer
            }
            WorkerCommand::Cancel => TuiWorkerOperation::Cancel,
            WorkerCommand::Disconnect => TuiWorkerOperation::Connect,
            WorkerCommand::DiscardPartial { .. } => TuiWorkerOperation::Discard,
            WorkerCommand::LocalList { .. } | WorkerCommand::LocalStat { .. } => {
                TuiWorkerOperation::List
            }
            WorkerCommand::LocalMkdir { .. } => TuiWorkerOperation::Mkdir,
            WorkerCommand::LocalRemove { .. } => TuiWorkerOperation::Remove,
            WorkerCommand::LocalRename { .. } => TuiWorkerOperation::Rename,
            WorkerCommand::ToggleFavorite { .. } => TuiWorkerOperation::Favorite,
            WorkerCommand::ToggleGroupMembership { .. }
            | WorkerCommand::RenameGroup { .. }
            | WorkerCommand::DeleteGroup { .. } => TuiWorkerOperation::Group,
            WorkerCommand::DeleteProfile { .. } | WorkerCommand::SaveProfile { .. } => {
                TuiWorkerOperation::Profile
            }
            WorkerCommand::HealthCheck { .. } => TuiWorkerOperation::Health,
            WorkerCommand::RefreshQuota { .. } => TuiWorkerOperation::Quota,
            WorkerCommand::ViewFile { .. } => TuiWorkerOperation::View,
            WorkerCommand::SizeRecursive { .. } => TuiWorkerOperation::Size,
            WorkerCommand::Touch { .. } => TuiWorkerOperation::Touch,
            WorkerCommand::EditFetch { .. } | WorkerCommand::EditCommit { .. } => {
                TuiWorkerOperation::Edit
            }
            WorkerCommand::Site { .. } => TuiWorkerOperation::Site,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TuiWorkerOperation {
    Connect,
    List,
    Stat,
    Mkdir,
    Remove,
    Rename,
    Transfer,
    Cancel,
    Discard,
    Favorite,
    Group,
    Profile,
    Health,
    Quota,
    View,
    Size,
    Touch,
    Edit,
    Site,
}

impl TuiWorkerOperation {
    pub fn label(self) -> &'static str {
        match self {
            TuiWorkerOperation::Connect => "connect",
            TuiWorkerOperation::List => "list",
            TuiWorkerOperation::Stat => "stat",
            TuiWorkerOperation::Mkdir => "mkdir",
            TuiWorkerOperation::Remove => "remove",
            TuiWorkerOperation::Rename => "rename",
            TuiWorkerOperation::Transfer => "transfer",
            TuiWorkerOperation::Cancel => "cancel",
            TuiWorkerOperation::Discard => "discard",
            TuiWorkerOperation::Favorite => "favorite",
            TuiWorkerOperation::Group => "group",
            TuiWorkerOperation::Profile => "profile",
            TuiWorkerOperation::Health => "health",
            TuiWorkerOperation::Quota => "quota",
            TuiWorkerOperation::View => "view",
            TuiWorkerOperation::Size => "size",
            TuiWorkerOperation::Touch => "touch",
            TuiWorkerOperation::Edit => "edit",
            TuiWorkerOperation::Site => "site",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum WorkerEvent {
    Idle,
    Busy {
        operation: TuiWorkerOperation,
        identity: Option<TuiSessionIdentity>,
    },
    SessionReady {
        identity: Option<TuiSessionIdentity>,
        cwd: String,
    },
    PathReady {
        operation: TuiWorkerOperation,
        path: String,
    },
    TransferProgress {
        id: u64,
        transferred: u64,
        total: u64,
    },
    TransferDone {
        id: u64,
        message: String,
    },
    TransferFailed {
        id: u64,
        message: String,
    },
    /// A transfer was aborted by the user. The partial `.aerotmp` is kept on
    /// disk by the provider so a later re-download resumes from the offset.
    TransferCancelled {
        id: u64,
    },
    ListReady {
        identity: Option<TuiSessionIdentity>,
        path: String,
        result: TuiListResult,
    },
    StatReady {
        identity: Option<TuiSessionIdentity>,
        path: String,
        result: TuiStatResult,
    },
    Failed {
        operation: TuiWorkerOperation,
        identity: Option<TuiSessionIdentity>,
        message: String,
    },
    Cancelled {
        operation: TuiWorkerOperation,
    },
    /// Result of a [`WorkerCommand::HealthCheck`] probe for a saved profile.
    HealthReady {
        profile_id: String,
        status: String,
        score: u8,
        latency_ms: Option<u32>,
    },
    /// Result of a [`WorkerCommand::RefreshQuota`] probe for a saved profile.
    QuotaReady {
        profile_id: String,
        used: u64,
        total: u64,
    },
    /// A [`WorkerCommand::RefreshQuota`] that could not reach the provider.
    QuotaFailed {
        profile_id: String,
        message: String,
    },
    /// The names a [`WorkerCommand::SaveProfile`] or
    /// [`WorkerCommand::DeleteProfile`] stored for `user_name`'s profiles, as
    /// (id, name). A profile saved onto a name another one holds is stored
    /// with the first free " (1)", " (2)", ..., and a write numbers an older
    /// list's two of one name (`util::profile_name`): the optimistic update
    /// cannot know either. `saved_id` is the profile a save wrote.
    ProfileNamesStored {
        user_name: String,
        saved_id: Option<String>,
        names: Vec<(String, String)>,
    },
    /// Decoded content of a file requested with [`WorkerCommand::ViewFile`].
    /// `binary` flags a non-text file (then `content` is a short notice);
    /// `truncated` marks that only a capped prefix was read.
    FileContent {
        path: String,
        content: String,
        truncated: bool,
        binary: bool,
    },
    /// Recursive size result for [`WorkerCommand::SizeRecursive`].
    DirSize {
        path: String,
        bytes: u64,
        files: u64,
        /// Why the figure is a lower bound (a folder that could not be read, a
        /// cap); `None` when it is the folder's size.
        lower_bound: Option<String>,
    },
    /// Edit step 1 done ([`WorkerCommand::EditFetch`]): the remote file is staged
    /// as `staged` and the run loop should open `$EDITOR` on it.
    EditReady {
        remote_path: String,
        staged: StagedEdit,
    },
    /// Edit step 2 done ([`WorkerCommand::EditCommit`]): the edited file was
    /// re-uploaded. A remote listing refresh follows.
    EditDone {
        remote_path: String,
        message: String,
    },
    /// The outcome of a [`WorkerCommand::Site`]: `title` names the verb and
    /// the reply code (never the arguments), `lines` the reply as received,
    /// or what is known when no reply came.
    SiteReply {
        /// The session the command was sent on: a reply that arrives after
        /// a disconnect or a switch is dropped by the identity guard.
        identity: Option<TuiSessionIdentity>,
        title: String,
        lines: Vec<String>,
    },
}

impl WorkerEvent {
    pub fn label(&self) -> String {
        match self {
            WorkerEvent::Idle => "idle".to_string(),
            WorkerEvent::Busy { operation, .. } => format!("{} busy", operation.label()),
            WorkerEvent::SessionReady { cwd, .. } => format!("session ready {}", cwd),
            WorkerEvent::PathReady { operation, path } => {
                format!("{} ready {}", operation.label(), path)
            }
            WorkerEvent::ListReady { path, result, .. } => {
                format!("list ready {} ({} items)", path, result.summary.total)
            }
            WorkerEvent::StatReady { path, .. } => format!("stat ready {}", path),
            WorkerEvent::TransferProgress {
                id,
                transferred,
                total,
            } => format!("transfer #{} {}/{}", id, transferred, total),
            WorkerEvent::TransferDone { id, .. } => format!("transfer #{} done", id),
            WorkerEvent::TransferFailed { id, .. } => format!("transfer #{} failed", id),
            WorkerEvent::TransferCancelled { id } => format!("transfer #{} cancelled", id),
            WorkerEvent::Failed { operation, .. } => format!("{} failed", operation.label()),
            WorkerEvent::Cancelled { operation } => format!("{} cancelled", operation.label()),
            WorkerEvent::HealthReady {
                profile_id, status, ..
            } => format!("health {} {}", profile_id, status),
            WorkerEvent::QuotaReady {
                profile_id,
                used,
                total,
            } => format!("quota {} {}/{}", profile_id, used, total),
            WorkerEvent::QuotaFailed { profile_id, .. } => format!("quota {} failed", profile_id),
            WorkerEvent::ProfileNamesStored { names, .. } => {
                format!("profile names stored ({} profiles)", names.len())
            }
            WorkerEvent::FileContent { path, binary, .. } => {
                format!(
                    "view ready {} ({})",
                    path,
                    if *binary { "binary" } else { "text" }
                )
            }
            WorkerEvent::DirSize {
                path,
                bytes,
                files,
                lower_bound,
            } => match lower_bound {
                Some(why) => format!("size {} {} bytes {} files ({})", path, bytes, files, why),
                None => format!("size {} {} bytes {} files", path, bytes, files),
            },
            WorkerEvent::EditReady { remote_path, .. } => format!("edit ready {}", remote_path),
            WorkerEvent::EditDone { remote_path, .. } => format!("edit done {}", remote_path),
            WorkerEvent::SiteReply { title, .. } => format!("site reply {}", title),
        }
    }
}

/// Terminal outcome of driving a transfer future via [`drive_tui_transfer`].
#[derive(Debug, Eq, PartialEq)]
pub enum TransferDrive {
    /// The transfer future resolved successfully.
    Completed,
    /// The transfer future resolved with an error message.
    Failed(String),
    /// A `Cancel` command arrived; the future is dropped (aborted) on return.
    Cancelled,
    /// The command channel closed (the UI went away) while transferring.
    ChannelClosed,
}

/// Drive a transfer future while keeping the worker responsive to `Cancel`.
///
/// The transfer borrows the live session mutably, so on a single connection no
/// other provider call can run concurrently. Instead, non-cancel commands that
/// arrive mid-transfer are buffered onto `pending` and replayed by the worker
/// loop, in arrival order, once the transfer settles. A `Cancel` returns
/// [`TransferDrive::Cancelled`]; dropping the awaited future on return is the
/// idiomatic async abort and propagates to the in-flight provider read/write at
/// its next await point. A closed channel (UI gone) aborts the same way.
pub async fn drive_tui_transfer<F>(
    transfer: F,
    command_rx: &mut WorkerCommandReceiver,
    pending: &mut std::collections::VecDeque<WorkerCommand>,
) -> TransferDrive
where
    F: std::future::Future<Output = Result<(), String>>,
{
    tokio::pin!(transfer);
    loop {
        tokio::select! {
            result = &mut transfer => {
                return match result {
                    Ok(()) => TransferDrive::Completed,
                    Err(message) => TransferDrive::Failed(message),
                };
            }
            maybe_command = command_rx.recv() => {
                match maybe_command {
                    Some(WorkerCommand::Cancel) => return TransferDrive::Cancelled,
                    Some(other) => pending.push_back(other),
                    None => return TransferDrive::ChannelClosed,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TuiListResult {
    pub entries: Vec<TuiListEntry>,
    pub summary: TuiListSummary,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TuiListEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TuiListSummary {
    pub total: usize,
    pub files: usize,
    pub dirs: usize,
    pub total_bytes: u64,
    pub truncated: bool,
    pub total_before_limit: usize,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TuiStatResult {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<String>,
    pub permissions: Option<String>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub is_symlink: bool,
    pub link_target: Option<String>,
    pub mime_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command the worker never received took the edit it carried with it.
    #[test]
    fn an_edit_stays_once_the_editor_has_started_unless_it_was_saved() {
        for (opened, saved) in [(false, false), (true, true), (true, false)] {
            let staged = StagedEdit::new("f.txt").unwrap();
            let path = PathBuf::from(staged.path());
            std::fs::write(&path, b"what the user wrote").unwrap();
            if opened {
                staged.opened();
            }
            if saved {
                staged.saved();
            }
            let (client, commands, _events) = worker_channels();
            let commit = WorkerCommand::EditCommit {
                remote_path: "/f.txt".to_string(),
                staged,
            };
            client.commands.send(commit).unwrap();
            drop(commands);
            let stays = path.exists();
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
            assert_eq!(stays, opened && !saved, "opened {opened}, saved {saved}");
        }
    }

    /// The name is the server's, and a backslash is a separator on Windows.
    #[test]
    fn a_staged_edit_is_one_file_in_its_folder_and_keeps_its_extension() {
        for (name, leaf) in [
            ("notes.txt", "edit-notes.txt"),
            ("..\\..\\x.toml", "edit-.._.._x.toml"),
            ("C:a*b?.md", "edit-C_a_b_.md"),
            ("à la carte.txt", "edit-à la carte.txt"),
        ] {
            let staged = StagedEdit::new(name).unwrap();
            let path = PathBuf::from(staged.path());
            assert_eq!(path.file_name().unwrap(), leaf, "{name}");
        }
    }

    fn identity() -> TuiSessionIdentity {
        TuiSessionIdentity {
            user_name: "default".to_string(),
            profile_selector: "1".to_string(),
            profile_name: "Production".to_string(),
            protocol: "sftp".to_string(),
            host: "example.com".to_string(),
        }
    }

    #[test]
    fn worker_commands_map_to_single_operation_names() {
        let cases = [
            (
                WorkerCommand::OpenSession {
                    identity: identity(),
                    initial_cwd: "/".to_string(),
                },
                TuiWorkerOperation::Connect,
            ),
            (
                WorkerCommand::List {
                    path: "/".to_string(),
                },
                TuiWorkerOperation::List,
            ),
            (
                WorkerCommand::Stat {
                    path: "/file.txt".to_string(),
                },
                TuiWorkerOperation::Stat,
            ),
            (
                WorkerCommand::Mkdir {
                    path: "/new".to_string(),
                },
                TuiWorkerOperation::Mkdir,
            ),
            (
                WorkerCommand::Remove {
                    path: "/old".to_string(),
                    recursive: false,
                },
                TuiWorkerOperation::Remove,
            ),
            (
                WorkerCommand::Rename {
                    from: "/old".to_string(),
                    to: "/new".to_string(),
                },
                TuiWorkerOperation::Rename,
            ),
            (WorkerCommand::Cancel, TuiWorkerOperation::Cancel),
        ];

        for (command, expected) in cases {
            assert_eq!(command.operation(), expected);
        }
    }

    #[test]
    fn group_commands_share_the_group_operation() {
        let cases = [
            WorkerCommand::ToggleGroupMembership {
                profile_id: "srv-1".to_string(),
                group_name: "Production".to_string(),
            },
            WorkerCommand::RenameGroup {
                old_name: "Production".to_string(),
                new_name: "Prod".to_string(),
            },
            WorkerCommand::DeleteGroup {
                name: "Production".to_string(),
            },
        ];
        for command in cases {
            assert_eq!(command.operation(), TuiWorkerOperation::Group);
            assert_eq!(command.operation().label(), "group");
        }
    }

    #[test]
    fn worker_event_labels_are_short_status_strings() {
        assert_eq!(WorkerEvent::Idle.label(), "idle");
        assert_eq!(
            WorkerEvent::Busy {
                operation: TuiWorkerOperation::List,
                identity: Some(identity()),
            }
            .label(),
            "list busy"
        );
        assert_eq!(
            WorkerEvent::PathReady {
                operation: TuiWorkerOperation::Stat,
                path: "/file.txt".to_string()
            }
            .label(),
            "stat ready /file.txt"
        );
        assert_eq!(
            WorkerEvent::ListReady {
                identity: Some(identity()),
                path: "/".to_string(),
                result: TuiListResult {
                    entries: Vec::new(),
                    summary: TuiListSummary {
                        total: 0,
                        files: 0,
                        dirs: 0,
                        total_bytes: 0,
                        truncated: false,
                        total_before_limit: 0,
                    },
                },
            }
            .label(),
            "list ready / (0 items)"
        );
        assert_eq!(
            WorkerEvent::StatReady {
                identity: Some(identity()),
                path: "/file.txt".to_string(),
                result: TuiStatResult {
                    name: "file.txt".to_string(),
                    path: "/file.txt".to_string(),
                    is_dir: false,
                    size: 42,
                    modified: None,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                },
            }
            .label(),
            "stat ready /file.txt"
        );
    }

    #[tokio::test]
    async fn drive_transfer_reports_completion() {
        let (_tx, mut rx) = mpsc::unbounded_channel::<WorkerCommand>();
        let mut pending = std::collections::VecDeque::new();
        let outcome = drive_tui_transfer(async { Ok(()) }, &mut rx, &mut pending).await;
        assert_eq!(outcome, TransferDrive::Completed);
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn drive_transfer_reports_failure_message() {
        let (_tx, mut rx) = mpsc::unbounded_channel::<WorkerCommand>();
        let mut pending = std::collections::VecDeque::new();
        let outcome =
            drive_tui_transfer(async { Err("boom".to_string()) }, &mut rx, &mut pending).await;
        assert_eq!(outcome, TransferDrive::Failed("boom".to_string()));
    }

    #[tokio::test]
    async fn drive_transfer_aborts_on_cancel_and_buffers_other_commands() {
        // A command that lands mid-transfer must be buffered (not lost), and a
        // Cancel must abort. The transfer future never resolves on its own, so
        // the only way out is the command channel.
        let (tx, mut rx) = mpsc::unbounded_channel::<WorkerCommand>();
        tx.send(WorkerCommand::List {
            path: "/srv".to_string(),
        })
        .unwrap();
        tx.send(WorkerCommand::Cancel).unwrap();
        let mut pending = std::collections::VecDeque::new();
        let never = std::future::pending::<Result<(), String>>();
        let outcome = drive_tui_transfer(never, &mut rx, &mut pending).await;
        assert_eq!(outcome, TransferDrive::Cancelled);
        assert_eq!(
            pending.pop_front(),
            Some(WorkerCommand::List {
                path: "/srv".to_string()
            })
        );
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn drive_transfer_aborts_when_channel_closes() {
        let (tx, mut rx) = mpsc::unbounded_channel::<WorkerCommand>();
        drop(tx);
        let mut pending = std::collections::VecDeque::new();
        let never = std::future::pending::<Result<(), String>>();
        let outcome = drive_tui_transfer(never, &mut rx, &mut pending).await;
        assert_eq!(outcome, TransferDrive::ChannelClosed);
    }
}
