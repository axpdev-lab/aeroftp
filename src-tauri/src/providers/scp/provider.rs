//! SCP as a storage provider: the explicit SCP protocol, and the mode an SFTP
//! connection continues in when its server has no SFTP.
//!
//! Both run on a connection made by [`crate::providers::sftp::ssh_login_pinned`], so
//! host-key trust and the order of the authentication methods are exactly
//! those of SFTP. The operations are [`ScpSession`]'s.
//!
//! A download that stopped goes on from its partial, read from that offset
//! by `dd` and `cat`; an interrupted upload is sent whole. Separate exec
//! commands cannot bind an append to a previously verified file descriptor.
//! A replace is `mv -f`, the server's `rename(2)`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Mutex as TokioMutex;

use super::listing::{Entry, Kind, Meta};
use super::session::ScpSession;
use crate::providers::sftp::{
    format_permissions, resolve_remote_path, resolve_start_dir, ssh_login_pinned, SharedSshHandle,
    SshHandler,
};
use crate::providers::shell_quote::shell_quote;
use crate::providers::{
    checksum_matrix, ChecksumCapability, ProviderError, ProviderTransferExecutorKind, ProviderType,
    RemoteEntry, SftpConfig, StorageProvider,
};

/// The most entries a search returns, as over SFTP.
const FIND_LIMIT: usize = 500;

/// Parallel transfers one job may run: the workers share the connection, so
/// as many as it runs commands at once.
const POOL_MAX_SESSIONS: u16 = super::session::CHANNELS_PER_CONNECTION as u16;

/// The largest range one read returns, as over SFTP.
const MAX_READ_RANGE: u64 = 100 * 1024 * 1024;

/// `--multi-thread-streams` for one file: at most as many windows as the
/// connection runs commands at once, from the same smallest cutoff as SFTP.
const MULTI_THREAD_MAX_STREAMS: usize = super::session::CHANNELS_PER_CONNECTION;
const MULTI_THREAD_CUTOFF_FLOOR: u64 = 1024 * 1024;
const MULTI_THREAD_CUTOFF_DEFAULT: u64 = 250 * 1024 * 1024;

/// The digests the server computes: algorithm, tool, hex length.
const DIGESTS: &[(&str, &str, usize)] = &[("sha256", "sha256sum", 64), ("md5", "md5sum", 32)];

/// A time in seconds as the listings show it.
fn mtime_string(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.format("%Y-%m-%d %H:%M:%SZ").to_string())
}

/// SCP over one authenticated SSH connection.
pub struct ScpProvider {
    /// The SFTP profile's settings: SCP profiles store exactly what SFTP
    /// profiles store.
    config: SftpConfig,
    handle: Option<SharedSshHandle>,
    session: Option<ScpSession<SshHandler>>,
    /// False when the connection belongs to an `SftpProvider` that went on in
    /// SCP mode: that provider dials, reconnects and disconnects it.
    owns_connection: bool,
    private_key: Arc<std::sync::OnceLock<Arc<russh::keys::PrivateKey>>>,
    auth_method: Arc<std::sync::OnceLock<super::super::sftp::SshAuthMethod>>,
    home_dir: String,
    current_dir: String,
    /// The accepted host key's SHA-256, filled during the handshake.
    host_key_sha256_hex: Arc<std::sync::OnceLock<String>>,
    /// Transfer rates in bytes per second, 0 for no limit; kept here so a
    /// reconnect starts its session with them.
    upload_limit_bps: u64,
    download_limit_bps: u64,
    /// Windows one file is read in, 1 for one stream, and the size from
    /// which it is: set by `set_multi_thread_download`.
    multi_thread_streams: usize,
    multi_thread_cutoff: u64,
    /// The time of what the last download read, for a caller that saw the
    /// object move (see `take_download_time`).
    download_time: crate::providers::multi_thread::DownloadTime,
}

impl ScpProvider {
    pub fn new(config: SftpConfig) -> Self {
        Self {
            config,
            handle: None,
            session: None,
            owns_connection: true,
            private_key: Arc::default(),
            auth_method: Arc::default(),
            home_dir: "/".to_string(),
            current_dir: "/".to_string(),
            host_key_sha256_hex: Arc::new(std::sync::OnceLock::new()),
            upload_limit_bps: 0,
            download_limit_bps: 0,
            multi_thread_streams: 1,
            multi_thread_cutoff: MULTI_THREAD_CUTOFF_DEFAULT,
            download_time: Default::default(),
        }
    }

    /// SCP mode on a connection another provider made and keeps. `config`
    /// names the server for messages and gives the initial path; it is never
    /// used to dial, so the caller passes it without secrets.
    pub(crate) async fn on_connection(
        config: SftpConfig,
        handle: SharedSshHandle,
    ) -> Result<Self, ProviderError> {
        let mut provider = Self::new(config);
        provider.owns_connection = false;
        provider.start(handle).await?;
        Ok(provider)
    }

    pub(crate) fn home_dir(&self) -> &str {
        &self.home_dir
    }

    pub(crate) fn current_dir(&self) -> &str {
        &self.current_dir
    }

    fn io_timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.max(1))
    }

    /// Probe the server on `handle` and take the login directory as home.
    async fn start(&mut self, handle: SharedSshHandle) -> Result<(), ProviderError> {
        let session = ScpSession::open(handle.clone(), self.io_timeout()).await?;
        session.set_speed_limits(self.upload_limit_bps, self.download_limit_bps);
        let home = session.probe().home.clone();
        self.home_dir = if home.starts_with('/') {
            home
        } else {
            "/".to_string()
        };
        self.current_dir = resolve_start_dir(&self.home_dir, self.config.initial_path.as_deref());
        tracing::info!(
            "SCP: {} ({}) ready, home {}",
            self.config.host,
            session.probe().system,
            self.home_dir
        );
        self.handle = Some(handle);
        self.session = Some(session);
        Ok(())
    }

    fn session(&self) -> Result<&ScpSession<SshHandler>, ProviderError> {
        self.session.as_ref().ok_or(ProviderError::NotConnected)
    }

    fn normalize_path(&self, path: &str) -> String {
        resolve_remote_path(&self.current_dir, &self.home_dir, path)
    }

    /// Whether the server has `tool` (always false before connecting).
    fn has(&self, tool: &str) -> bool {
        self.session.as_ref().is_some_and(|s| s.probe().has(tool))
    }

    /// What each of the symlinks `names` in `dir` points to, read through
    /// the link. A link whose target cannot be read (dangling, looping, out
    /// of the user's reach) is absent.
    async fn link_targets(
        &self,
        dir: &str,
        names: &[&[u8]],
    ) -> Result<std::collections::HashMap<Vec<u8>, Meta>, ProviderError> {
        let names: Vec<Vec<u8>> = names.iter().map(|n| n.to_vec()).collect();
        let resolved = self
            .session()?
            .resolve("list", dir, dir.as_bytes(), &names, true)
            .await?;
        Ok(resolved.into_iter().map(|e| (e.name, e.meta)).collect())
    }

    /// Whether `path` is a directory once a symlink is followed.
    async fn is_directory(&self, path: &str) -> Result<bool, ProviderError> {
        let cmd = format!("[ -d {} ]", shell_quote(path)?);
        Ok(self.session()?.run(cmd.as_bytes()).await?.status == 0)
    }

    /// Whether the server has what going on from an offset takes: `dd` to
    /// skip to it and `cat` for the rest of a download.
    fn can_resume(&self) -> bool {
        ["dd", "cat"].iter().all(|t| self.has(t))
    }

    /// Whether the server has what a bounded range read takes: what resume
    /// takes, and `head` to stop at the range's end.
    fn can_read_range(&self) -> bool {
        self.can_resume() && self.has("head")
    }

    /// A download into the partial SFTP keeps too (`.aerotmp`, or the file
    /// itself in place), going on from it when it was started from the
    /// version the server has now, by its record.
    async fn download_resumable(
        &mut self,
        remote_path: &str,
        local_path: &str,
        explicit_resume: bool,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use crate::providers::atomic_write::{ResumableFile, ResumeSource};
        use crate::providers::multi_thread::RangeSourceFingerprint;

        let full = self.normalize_path(remote_path);
        tracing::info!("SCP: Downloading {} to {}", full, local_path);
        self.download_time.begin();
        let meta = self.session()?.stat_followed(&full).await?;
        if meta.kind == Kind::Dir {
            return Err(ProviderError::InvalidPath(format!("{full} is a directory")));
        }
        let total = meta.size;
        let version =
            RangeSourceFingerprint::of(&remote_entry(String::new(), full.clone(), &meta, false));
        let source = ResumeSource::new(
            "scp",
            &format!("{}:{}", self.config.host, self.config.port),
            &self.config.username,
            &full,
        );
        let local_error = |e: std::io::Error| {
            ProviderError::TransferFailed(format!("Failed to create local file: {e}"))
        };
        let mut part =
            ResumableFile::open_for_source(local_path, &version, &source, explicit_resume)
                .await
                .map_err(local_error)?;
        let mut offset = part.offset();
        // A partial longer than the file is not a part of it.
        if offset > total || (offset > 0 && !self.can_resume()) {
            part.discard().await.ok();
            part = ResumableFile::open_fresh(local_path)
                .await
                .map_err(local_error)?;
            offset = 0;
        }
        // A whole file at or above `--multi-thread-cutoff` is read in windows,
        // each on its own exec channel of this connection, by the engine the
        // parallel transfers use. Anything it turns down is read below on one
        // stream: a file that moved, a window refused, a failed channel.
        let mut on_progress = on_progress;
        // After a refusal the object is moving: one stream reads one view of
        // it, with the time that goes with it.
        let moving = self.download_time.is_refused();
        let segments = if offset == 0 && !explicit_resume && !moving && self.can_read_range() {
            self.planned_download_segments(total)
        } else {
            0
        };
        if segments >= 2 {
            part.discard().await.ok();
            let (attempt, fallback) =
                crate::providers::multi_thread::share_progress(on_progress.take());
            match crate::provider_transfer_executor::run_provider_segmented_download(
                self,
                remote_path,
                local_path,
                total,
                segments,
                attempt,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            {
                Ok(()) => return Ok(()),
                Err(e) if e.is_cancelled() => return Err(ProviderError::Cancelled),
                Err(e) => {
                    tracing::warn!("SCP: {e}; downloading on one stream");
                    if e.refused_by_the_source() {
                        self.download_time.refused();
                    }
                    e.report_fallback();
                    on_progress = fallback;
                    part = ResumableFile::open_fresh(local_path)
                        .await
                        .map_err(local_error)?;
                }
            }
        }
        let progress = move |done: u64, total: u64| {
            if let Some(p) = &on_progress {
                p(done, total);
            }
        };
        // The time of what carried the bytes: the one `scp -p` sends with
        // them, else the reading above.
        let read = if offset == total && total > 0 {
            progress(total, total);
            Ok(meta.mtime)
        } else if offset == 0 {
            let mut progress = progress;
            self.session()?
                .download(&full, part.file_mut(), &mut progress)
                .await
                .map(|(_, sent)| {
                    sent.and_then(|t| i64::try_from(t).ok())
                        .unwrap_or(meta.mtime)
                })
        } else {
            tracing::info!("SCP: going on from byte {} of {}", offset, total);
            let mut on_bytes = move |done: u64| progress(offset + done, total);
            let session = self.session()?;
            match session
                .read_at(&full, offset, None, part.file_mut(), &mut on_bytes)
                .await
            {
                Ok(n) if offset + n == total => Ok(meta.mtime),
                Ok(n) => Err(ProviderError::TransferFailed(format!(
                    "{full}: {} bytes after the partial's {offset}, expected {}; the file \
                     changed during the download",
                    n,
                    total - offset
                ))),
                Err(e) => Err(e),
            }
        };
        match read {
            Ok(time) => {
                part.commit().await.map_err(|e| {
                    ProviderError::TransferFailed(format!("Failed to finish download: {e}"))
                })?;
                self.download_time.read(mtime_string(time));
                Ok(())
            }
            Err(e) => {
                // Kept for the next attempt to go on from, as SFTP keeps it.
                if let Err(local) = part.keep_for_resume().await {
                    return Err(ProviderError::TransferFailed(format!(
                        "Failed to write the download: {local}"
                    )));
                }
                Err(e)
            }
        }
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn last_component(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// The entry callers see, in the shape SFTP gives it.
fn remote_entry(name: String, path: String, meta: &Meta, is_dir: bool) -> RemoteEntry {
    let modified = mtime_string(meta.mtime);
    let mut entry = RemoteEntry {
        name,
        path,
        is_dir,
        size: meta.size,
        modified,
        permissions: Some(format_permissions(meta.mode, is_dir)),
        owner: Some(meta.uid.clone()),
        group: Some(meta.gid.clone()),
        is_symlink: meta.kind == Kind::Symlink,
        link_target: None,
        mime_type: None,
        metadata: Default::default(),
    };
    // A FIFO, socket or device is neither a directory nor a link, and not a
    // regular file either: say so, as SFTP does for its modes.
    if !matches!(meta.kind, Kind::File | Kind::Dir | Kind::Symlink) {
        crate::providers::ftp_listing::mark_entry_type_unconfirmed(&mut entry);
    }
    entry
}

fn entry_name(entry: &Entry) -> String {
    String::from_utf8_lossy(&entry.name).into_owned()
}

#[async_trait]
impl StorageProvider for ScpProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Scp
    }

    fn display_name(&self) -> String {
        format!("{}@{}", self.config.username, self.config.host)
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        crate::transfer_dag::EndpointIdentity::new("scp", &self.config.host, &self.config.username)
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        if !self.owns_connection {
            // The SFTP provider that holds the connection reconnects it.
            return if self.session.is_some() {
                Ok(())
            } else {
                Err(ProviderError::NotConnected)
            };
        }
        let _ = self.disconnect().await;
        tracing::info!(
            "SCP: Connecting to {}:{}",
            self.config.host,
            self.config.port
        );
        let handle = ssh_login_pinned(
            &self.config,
            false,
            self.host_key_sha256_hex.clone(),
            self.private_key.clone(),
            self.auth_method.clone(),
        )
        .await?;
        self.start(Arc::new(TokioMutex::new(handle))).await
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.session = None;
        if let Some(handle) = self.handle.take() {
            if self.owns_connection {
                let _ = tokio::time::timeout(Duration::from_secs(2), async move {
                    let guard = handle.lock().await;
                    let _ = guard
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await;
                })
                .await;
            }
        }
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.session.is_some()
            && self
                .handle
                .as_ref()
                .is_some_and(|h| h.try_lock().map_or(true, |h| !h.is_closed()))
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let dir = self.normalize_path(path);
        let entries = self.session()?.list(&dir).await?;
        let links: Vec<&[u8]> = entries
            .iter()
            .filter(|e| e.meta.kind == Kind::Symlink)
            .map(|e| e.name.as_slice())
            .collect();
        let targets = if links.is_empty() {
            Default::default()
        } else {
            self.link_targets(&dir, &links).await?
        };
        Ok(entries
            .iter()
            .map(|e| {
                let name = entry_name(e);
                // A symlink lists as what it points to, as SFTP lists it: a
                // folder, or a file of the target's size and date, so what is
                // compared with a local file is what a read would get, and
                // what `stat` says of the same path.
                let target = targets.get(&e.name);
                let is_dir =
                    e.meta.kind == Kind::Dir || target.is_some_and(|t| t.kind == Kind::Dir);
                let mut entry = remote_entry(name.clone(), join(&dir, &name), &e.meta, is_dir);
                if let Some(target) = target {
                    entry.size = target.size;
                    entry.modified = mtime_string(target.mtime);
                }
                entry.link_target = e
                    .link_target
                    .as_ref()
                    .map(|t| String::from_utf8_lossy(t).into_owned());
                entry
            })
            .collect())
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_dir.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let full = self.normalize_path(path);
        // `stat` first, so a missing path reads as not found rather than as
        // not a directory.
        self.session()?.stat(&full).await?;
        if !self.is_directory(&full).await? {
            return Err(ProviderError::InvalidPath(format!(
                "{full} is not a directory"
            )));
        }
        self.current_dir = full;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.cd("..").await
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.download_resumable(remote_path, local_path, false, on_progress)
            .await
    }

    /// As over SFTP, the offset is read off the partial itself, which the
    /// caller measured: one source of truth.
    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.download_resumable(remote_path, local_path, true, on_progress)
            .await
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        self.download_to_bytes_capped(remote_path, crate::providers::MAX_DOWNLOAD_TO_BYTES)
            .await
    }

    /// As SFTP: a file the server says is larger than `max_bytes` is refused
    /// before anything is read, and a server that says less than it sends is
    /// stopped by the buffer, which refuses the write that would cross the cap.
    async fn download_to_bytes_capped(
        &mut self,
        remote_path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        let full = self.normalize_path(remote_path);
        let size = self.session()?.stat_followed(&full).await?.size;
        if size > max_bytes {
            return Err(too_large_for_memory(size, max_bytes));
        }
        let mut sink = CappedBuffer::new(max_bytes);
        let read = self
            .session()?
            .download(&full, &mut sink, &mut |_, _| {})
            .await;
        if sink.refused {
            return Err(too_large_for_memory(sink.wanted, max_bytes));
        }
        read?;
        Ok(sink.data)
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let full = self.normalize_path(remote_path);
        tracing::info!("SCP: Uploading {} to {}", local_path, full);
        let mut file = tokio::fs::File::open(local_path).await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to open local file: {e}"))
        })?;
        let meta = file.metadata().await.map_err(ProviderError::IoError)?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        let session = self.session()?;
        // SCP stamps the mode it is given; a file being replaced keeps its own,
        // as it does over SFTP.
        let mode = match session.stat(&full).await {
            Ok(existing) if existing.kind == Kind::File => existing.mode & 0o7777,
            _ => 0o644,
        };
        let mut progress = move |done: u64, total: u64| {
            if let Some(p) = &on_progress {
                p(done, total);
            }
        };
        session
            .upload(&full, &mut file, meta.len(), mode, mtime, &mut progress)
            .await
    }

    fn supports_resume(&self) -> bool {
        self.can_resume()
    }

    /// Separate SCP exec commands cannot retain the verified remote file's
    /// descriptor for an append. Do not advertise upload append as safe.
    fn supports_resume_upload_append(&self) -> bool {
        false
    }

    /// Restart an interrupted upload through the ordinary whole-file SCP
    /// path. A prefix read followed by `cat >> path` can append to a different
    /// writer's replacement, and checking afterwards cannot undo that write.
    /// Without a descriptor spanning verification and append, never send just
    /// the tail, and never try to restore a possibly foreign file on failure.
    async fn resume_upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.upload(local_path, remote_path, on_progress).await
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let full = self.normalize_path(path);
        self.session()?.mkdir(&full).await
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let full = self.normalize_path(path);
        self.session()?.remove_file(&full).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let full = self.normalize_path(path);
        self.session()?.remove_dir(&full).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        let full = self.normalize_path(path);
        self.session()?.remove_dir_recursive(&full).await
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let (from, to) = (self.normalize_path(from), self.normalize_path(to));
        self.session()?.rename(&from, &to).await
    }

    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let (from, to) = (self.normalize_path(from), self.normalize_path(to));
        tracing::info!("SCP: Replacing {} with {}", to, from);
        self.session()?.replace(&from, &to).await
    }

    /// `mv -f` over a file is the server's `rename(2)`, which leaves no
    /// moment without a file at the target when both are in one file
    /// system; callers stage the file in the target's own folder.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(self.has("mv"))
    }

    fn atomic_replace_capability(&self) -> crate::transfer_dag::Capability {
        use crate::transfer_dag::Capability;
        match &self.session {
            None => Capability::SupportedAfterProbe,
            Some(_) if self.has("mv") => Capability::Supported,
            Some(_) => Capability::Unsupported,
        }
    }

    async fn storage_info(&mut self) -> Result<crate::providers::StorageInfo, ProviderError> {
        if !self.has("df") {
            return Err(ProviderError::NotSupported(
                "this server has no df, which reports the free space over SCP".to_string(),
            ));
        }
        let dir = self.current_dir.clone();
        let (total, used, free) = self.session()?.disk_space(&dir).await?;
        Ok(crate::providers::StorageInfo {
            used,
            total,
            free,
            versioning_bytes: None,
        })
    }

    /// `find` is one of the tools SCP mode needs, so a connected session
    /// can always search.
    fn supports_find(&self) -> bool {
        self.session.is_some()
    }

    /// The entries below `path` whose name matches `pattern`, at most 500,
    /// as SFTP's search returns them. `find` does not follow symlinks: a
    /// link to a folder is reported, not walked.
    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let root = self.normalize_path(path);
        let session = self.session()?;
        let mut keep = |name: &[u8]| {
            crate::providers::matches_find_pattern(&String::from_utf8_lossy(name), pattern)
        };
        let paths = session.find_paths(&root, &mut keep, FIND_LIMIT).await?;
        let entries = session.stat_many(&paths).await?;
        Ok(entries
            .iter()
            .map(|e| {
                let path = String::from_utf8_lossy(&e.name).into_owned();
                remote_entry(
                    last_component(&path).to_string(),
                    path.clone(),
                    &e.meta,
                    e.meta.kind == Kind::Dir,
                )
            })
            .collect())
    }

    async fn set_speed_limit(
        &mut self,
        upload_kb: u64,
        download_kb: u64,
    ) -> Result<(), ProviderError> {
        self.upload_limit_bps = upload_kb * 1024;
        self.download_limit_bps = download_kb * 1024;
        if let Some(session) = &self.session {
            session.set_speed_limits(self.upload_limit_bps, self.download_limit_bps);
        }
        tracing::info!(
            "SCP: Speed limits set: download={}KB/s upload={}KB/s",
            download_kb,
            upload_kb
        );
        Ok(())
    }

    async fn get_speed_limit(&mut self) -> Result<(u64, u64), ProviderError> {
        Ok((self.upload_limit_bps / 1024, self.download_limit_bps / 1024))
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let full = self.normalize_path(path);
        let meta = self.session()?.stat(&full).await?;
        let followed = if meta.kind == Kind::Symlink {
            match self.session()?.stat_followed(&full).await {
                Ok(attrs) => Some(attrs),
                // Retain the link itself when its target is gone: the edit
                // guard must still refuse to replace a dangling symlink.
                Err(ProviderError::NotFound(_)) => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let attrs = followed.as_ref().unwrap_or(&meta);
        let mut entry = remote_entry(
            last_component(&full).to_string(),
            full.clone(),
            attrs,
            attrs.kind == Kind::Dir,
        );
        entry.is_symlink = meta.kind == Kind::Symlink;
        if entry.is_symlink && self.has("readlink") {
            // A target refines the display/refusal message. Any failure of
            // this optional read must retain the known symlink entry, so
            // the edit guard still refuses it based on is_symlink.
            entry.link_target = self.session()?.read_link(&full).await.ok();
        }
        Ok(entry)
    }

    /// The size of what the path names: a symlink is followed, as SFTP's
    /// `stat` does, so a link to a file reports the file and not the link.
    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        let full = self.normalize_path(path);
        Ok(self.session()?.stat_followed(&full).await?.size)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        let full = self.normalize_path(path);
        match self.session()?.stat(&full).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        self.session()?.keep_alive().await.map_err(|e| match e {
            ProviderError::NotConnected => e,
            ProviderError::ConnectionLost(why) => {
                ProviderError::ConnectionLost(format!("SCP keepalive failed: {why}"))
            }
            other => ProviderError::ConnectionLost(format!("SCP keepalive failed: {other}")),
        })
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        let system = self
            .session
            .as_ref()
            .map(|s| s.probe().system.clone())
            .unwrap_or_default();
        Ok(format!(
            "SCP over SSH: {}:{} (user: {}, system: {}, home: {})",
            self.config.host, self.config.port, self.config.username, system, self.home_dir
        ))
    }

    fn supports_chmod(&self) -> bool {
        self.has("chmod")
    }

    async fn chmod(&mut self, path: &str, mode: u32) -> Result<(), ProviderError> {
        let full = self.normalize_path(path);
        self.session()?.chmod(&full, mode).await
    }

    fn supports_checksum(&self) -> bool {
        DIGESTS.iter().any(|(_, tool, _)| self.has(tool))
    }

    /// The matrix's algorithms the server has a tool for.
    fn checksum_capability(&self, _path: &str) -> ChecksumCapability {
        let mut capability = checksum_matrix::capability(ProviderType::Scp);
        capability.algorithms.retain(|algorithm| {
            DIGESTS
                .iter()
                .any(|(name, tool, _)| name == algorithm && self.has(tool))
        });
        if capability.algorithms.is_empty() {
            return ChecksumCapability::default();
        }
        capability
    }

    /// SHA-256 and MD5 computed on the server by `sha256sum` and `md5sum`,
    /// each when the server has it; a digest that does not come is left out
    /// of the map, so callers omit it, as over SFTP.
    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let mut out = HashMap::new();
        let full = self.normalize_path(path);
        let quoted = shell_quote(&full)?;
        for (name, tool, hex_len) in DIGESTS {
            if !self.has(tool) {
                continue;
            }
            let cmd = format!("{tool} -- {quoted}");
            let Ok(result) = self.session()?.run(cmd.as_bytes()).await else {
                continue;
            };
            if result.status != 0 {
                continue;
            }
            if let Some(token) = String::from_utf8_lossy(&result.stdout)
                .split_whitespace()
                .next()
            {
                let digest = token.to_ascii_lowercase();
                if digest.len() == *hex_len && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                    out.insert(name.to_string(), digest);
                }
            }
        }
        Ok(out)
    }

    /// Parallel transfers and segmented downloads need ranged reads, which
    /// need `dd`, `cat` and `head` on the server; without them the job runs
    /// one transfer at a time on the session itself.
    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        if self.session.is_some() && self.can_read_range() {
            ProviderTransferExecutorKind::SftpConnectionPool
        } else {
            ProviderTransferExecutorKind::LockedSingle
        }
    }

    fn transfer_executor_max_sessions(&self) -> u16 {
        POOL_MAX_SESSIONS
    }

    /// `streams <= 1` keeps one stream; the windows need the ranged reads of
    /// `dd`, `cat` and `head`, which `download` checks before it plans them.
    fn set_multi_thread_download(&mut self, streams: usize, cutoff_bytes: u64) {
        self.multi_thread_streams = streams.clamp(1, MULTI_THREAD_MAX_STREAMS);
        self.multi_thread_cutoff = cutoff_bytes.max(MULTI_THREAD_CUTOFF_FLOOR);
    }

    fn multi_thread_cutoff_floor(&self) -> u64 {
        MULTI_THREAD_CUTOFF_FLOOR
    }

    fn download_was_refused(&self) -> bool {
        self.download_time.is_refused()
    }

    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        self.download_time.take(source_refused)
    }

    fn expect_moved_source(&mut self) {
        self.download_time.expect_moved();
    }

    fn planned_download_segments(&self, file_size: u64) -> usize {
        crate::provider_transfer_executor::plan_segment_count(
            file_size,
            self.multi_thread_streams,
            MULTI_THREAD_MAX_STREAMS,
            crate::provider_transfer_executor::SegmentCutoff::Explicit(self.multi_thread_cutoff),
            MULTI_THREAD_CUTOFF_FLOOR,
        )
    }

    /// A worker on the same connection: no second login, no secrets copied.
    /// It never dials, reconnects or closes the connection, which stays with
    /// this provider (or with the SFTP provider that went on over SCP).
    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        let (Some(handle), Some(session)) = (&self.handle, &self.session) else {
            return Err(ProviderError::NotConnected);
        };
        let mut config = self.config.clone();
        config.password = None;
        config.key_passphrase = None;
        Ok(Box::new(Self {
            config,
            handle: Some(handle.clone()),
            session: Some(session.worker()),
            owns_connection: false,
            private_key: self.private_key.clone(),
            auth_method: self.auth_method.clone(),
            home_dir: self.home_dir.clone(),
            current_dir: self.current_dir.clone(),
            host_key_sha256_hex: self.host_key_sha256_hex.clone(),
            upload_limit_bps: self.upload_limit_bps,
            download_limit_bps: self.download_limit_bps,
            // A worker reads the windows it is given, never plans its own.
            multi_thread_streams: 1,
            multi_thread_cutoff: self.multi_thread_cutoff,
            download_time: Default::default(),
        }))
    }

    /// `len` bytes from `offset`, fewer at the end of the file, as over SFTP.
    async fn read_range(
        &mut self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        if len > MAX_READ_RANGE {
            return Err(ProviderError::Other(format!(
                "Read range size {len} exceeds maximum {MAX_READ_RANGE} bytes"
            )));
        }
        if !self.can_read_range() {
            return Err(ProviderError::NotSupported(format!(
                "{} has no dd, cat and head, which a ranged read over SCP needs",
                self.config.host
            )));
        }
        let full = self.normalize_path(path);
        let mut data = Vec::with_capacity(len as usize);
        if len > 0 {
            self.session()?
                .read_at(&full, offset, Some(len), &mut data, &mut |_| {})
                .await?;
        }
        Ok(data)
    }

    fn transfer_optimization_hints(&self) -> crate::providers::TransferOptimizationHints {
        crate::providers::TransferOptimizationHints {
            // Resume goes through `supports_resume` and its methods, as SFTP.
            supports_resume_download: false,
            supports_resume_upload: false,
            supports_range_download: self.can_read_range(),
            supports_compression: false,
            supports_delta_sync: false,
            ..Default::default()
        }
    }
}

fn too_large_for_memory(size: u64, max_bytes: u64) -> ProviderError {
    ProviderError::TransferFailed(format!(
        "File too large for in-memory download ({:.1} MB). Cap is {:.0} MB.",
        size as f64 / 1_048_576.0,
        max_bytes as f64 / 1_048_576.0,
    ))
}

/// An in-memory sink that refuses the write that would take it past `cap`,
/// so a body larger than the server announced is never held whole.
struct CappedBuffer {
    data: Vec<u8>,
    cap: u64,
    refused: bool,
    wanted: u64,
}

impl CappedBuffer {
    fn new(cap: u64) -> Self {
        Self {
            data: Vec::new(),
            cap,
            refused: false,
            wanted: 0,
        }
    }
}

impl tokio::io::AsyncWrite for CappedBuffer {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let wanted = self.data.len() as u64 + buf.len() as u64;
        if wanted > self.cap {
            self.refused = true;
            self.wanted = wanted;
            return std::task::Poll::Ready(Err(std::io::Error::other(
                "in-memory download cap reached",
            )));
        }
        self.data.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = ScpProvider::new(SftpConfig {
            host: "example.com".to_string(),
            port: 22,
            username: "u".to_string(),
            password: None,
            private_key_path: None,
            key_passphrase: None,
            initial_path: None,
            timeout_secs: 30,
            trust_unknown_hosts: false,
        });
        provider.current_dir = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Scp,
            "/opened",
            |path| resolve_remote_path(&provider.current_dir, &provider.home_dir, path),
        );
    }

    #[test]
    fn joined_paths_and_last_components() {
        assert_eq!(join("/", "a b"), "/a b");
        assert_eq!(join("/srv", "x"), "/srv/x");
        assert_eq!(last_component("/srv/x/"), "x");
        assert_eq!(last_component("/"), "/");
    }

    #[test]
    fn an_entry_reads_like_an_sftp_one() {
        let meta = Meta {
            kind: Kind::Symlink,
            mode: 0o777,
            size: 7,
            mtime: 1_700_000_000,
            uid: "0".to_string(),
            gid: "0".to_string(),
        };
        let entry = remote_entry("l".into(), "/l".into(), &meta, true);
        assert!(entry.is_dir && entry.is_symlink);
        assert_eq!(entry.modified.as_deref(), Some("2023-11-14 22:13:20Z"));
        assert_eq!(entry.permissions.as_deref(), Some("drwxrwxrwx"));
    }

    /// Only a regular file, a directory or a link has a confirmed type; a
    /// receipt (`sync_backup::provider_receipt_is_file`) refuses the rest.
    #[test]
    fn a_special_file_is_not_a_confirmed_file() {
        let entry_of = |kind| {
            let meta = Meta {
                kind,
                mode: 0o644,
                size: 0,
                mtime: 1_700_000_000,
                uid: "0".to_string(),
                gid: "0".to_string(),
            };
            remote_entry("x".into(), "/x".into(), &meta, kind == Kind::Dir)
        };
        for kind in [
            Kind::Fifo,
            Kind::Socket,
            Kind::CharDevice,
            Kind::BlockDevice,
        ] {
            let entry = entry_of(kind);
            assert!(!entry.is_dir && !entry.is_symlink, "{kind:?}");
            assert!(
                crate::providers::ftp_listing::type_is_unconfirmed(&entry),
                "{kind:?}"
            );
        }
        for kind in [Kind::File, Kind::Dir, Kind::Symlink] {
            assert!(
                !crate::providers::ftp_listing::type_is_unconfirmed(&entry_of(kind)),
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_in_memory_buffer_refuses_the_write_that_crosses_its_cap() {
        use tokio::io::AsyncWriteExt;
        let mut sink = CappedBuffer::new(10);
        sink.write_all(b"12345678").await.expect("under the cap");
        sink.write_all(b"90").await.expect("up to the cap");
        assert!(sink.write_all(b"x").await.is_err());
        assert!(sink.refused);
        assert_eq!(sink.wanted, 11);
        assert_eq!(sink.data, b"1234567890", "nothing past the cap is kept");
    }
}
