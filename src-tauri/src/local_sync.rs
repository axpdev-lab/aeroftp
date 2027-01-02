//! Z.2.3: Tauri command for local-to-local sync.
//!
//! Mirrors what `cmd_sync_local_to_local` does in the CLI (see
//! `src/bin/aeroftp_cli.rs`) but exposed to the frontend so the AeroSync
//! UI can present a "Local → Local" mode that walks a source directory,
//! routes large files through `LocalDeltaTransport`, and falls back to
//! plain copy otherwise. No SSH, no provider plumbing.

#![cfg(feature = "aerorsync")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::aerorsync::local_transport::LocalDeltaTransport;
use crate::delta_transport::DeltaTransport;
use crate::rsync_over_ssh::{RsyncError, DEFAULT_MIN_FILE_SIZE};
use crate::sync::VerifyPolicy;

#[derive(Debug, Clone, Deserialize)]
pub struct LocalSyncRequest {
    pub source: String,
    pub destination: String,
    /// Comma-or-newline separated globs to exclude.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// When true, route everything through plain `fs::copy` (skip delta).
    #[serde(default)]
    pub no_delta: bool,
    /// Preview mode: walk + report, do not write.
    #[serde(default)]
    pub dry_run: bool,
    /// CO-1: AeroSync Plan tab "Speed mode" preset. Carried for
    /// observability today; future slices map it to parallel workers
    /// and per-file compression toggles.
    #[serde(default)]
    pub speed_mode: Option<String>,
    /// CO-1: AeroSync Plan tab "Verify policy". When set, each
    /// successfully transferred file is checked against the policy
    /// (size / size+mtime / size+sha256). Failures increment the
    /// report error count and append a `verify` error message.
    #[serde(default)]
    pub verify_policy: Option<VerifyPolicy>,
    /// CO-3: AeroSync bandwidth caps in KB/s. 0 / None = unlimited.
    /// `local_sync_run` is a single in-process pipeline; both caps
    /// fold into a single effective limit (`max(upload, download)`)
    /// because there is no real "wire" direction in a local-to-
    /// local mirror.
    #[serde(default)]
    pub upload_limit_kbps: Option<u64>,
    #[serde(default)]
    pub download_limit_kbps: Option<u64>,
}

/// CO-2: per-file result row surfaced in the Sync tab table.
///
/// Capped at `MAX_ENTRY_ROWS` to keep the payload bounded on multi-
/// thousand-file runs; the aggregate counters in `LocalSyncReport`
/// keep the full picture.
#[derive(Debug, Clone, Serialize)]
pub struct LocalSyncEntry {
    /// Relative path from the source root.
    pub name: String,
    /// One of: `delta`, `copy`, `skip`, `dry-run`, `error`.
    pub action: String,
    /// Wire bytes for this file (0 on skip / dry-run / error).
    pub bytes: u64,
    /// `ok` on success, `error` on failure, `skipped` on exclude
    /// match, `dry-run` in preview mode.
    pub status: String,
}

const MAX_ENTRY_ROWS: usize = 5000;
/// Keep global-bandwidth reservations small enough to pace the actual copy,
/// rather than charging a completed whole file after it has already burst.
const GLOBAL_COPY_BUFFER_BYTES: usize = 64 * 1024;

/// Process-global cancel flag for the local-to-local sync run.
///
/// The AeroSync dialog runs at most one local sync at a time, so a single
/// flag is sufficient. `local_sync_run` clears it on entry; `local_sync_cancel`
/// raises it, and the walk loop observes it at every file boundary, mirroring
/// the provider-state cancel flag used by the remote sync path (issue #332).
static LOCAL_SYNC_CANCEL: AtomicBool = AtomicBool::new(false);

/// Request cancellation of the in-progress `local_sync_run`. Idempotent and
/// safe to call when no sync is running: the next run clears the flag on entry.
#[tauri::command]
pub fn local_sync_cancel() {
    LOCAL_SYNC_CANCEL.store(true, Ordering::Relaxed);
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LocalSyncReport {
    pub status: String,
    pub uploaded: u32,
    pub skipped: u32,
    pub errors: u32,
    pub elapsed_ms: u128,
    pub total_payload_bytes: u64,
    pub bytes_on_wire: u64,
    pub savings_ratio: f64,
    pub error_messages: Vec<String>,
    /// CO-2: per-file rows for the Sync tab results table. Capped
    /// at `MAX_ENTRY_ROWS` to keep the payload bounded on multi-
    /// thousand-file runs.
    #[serde(default)]
    pub entries: Vec<LocalSyncEntry>,
    /// CO-2: true when the run captured more files than
    /// `MAX_ENTRY_ROWS` and the table is therefore truncated.
    #[serde(default)]
    pub entries_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalSyncProgress {
    pub processed: u32,
    pub total: u32,
    pub current_path: String,
    pub bytes_on_wire: u64,
    pub used_delta: bool,
}

/// CO-2: bounded push helper for per-file rows. Once the report has
/// reached `MAX_ENTRY_ROWS` we stop appending and just flag the
/// truncation so the UI can surface it.
fn push_entry(report: &mut LocalSyncReport, entry: LocalSyncEntry) {
    if report.entries.len() >= MAX_ENTRY_ROWS {
        report.entries_truncated = true;
        return;
    }
    report.entries.push(entry);
}

/// The folders of saved versions come first in the table and inside its bound:
/// nobody asked to leave them out, so on a long run an ordinary row gives way.
fn put_saved_versions_first(report: &mut LocalSyncReport, mut folders: Vec<LocalSyncEntry>) {
    report.entries_truncated |= folders.len() + report.entries.len() > MAX_ENTRY_ROWS;
    folders.truncate(MAX_ENTRY_ROWS);
    report.entries.truncate(MAX_ENTRY_ROWS - folders.len());
    folders.append(&mut report.entries);
    report.entries = folders;
}

/// Copy to the caller-selected temporary path while taking process-global
/// bandwidth credits before each write. The rename remains the caller's final,
/// atomic commit step, preserving the interrupted-copy safety contract.
async fn copy_file_with_global_bandwidth(src: &Path, temp: &Path) -> std::io::Result<u64> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let src_meta = tokio::fs::metadata(src).await?;
    let permissions = src_meta.permissions();
    let modified = src_meta.modified().ok();
    let mut input = tokio::fs::File::open(src).await?;
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .await?;
    let bandwidth = crate::transfer_dag::governor::global().bandwidth();
    let mut buffer = vec![0u8; GLOBAL_COPY_BUFFER_BYTES];
    let mut copied = 0u64;

    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        // Reserve before writing so concurrent local-copy jobs cannot move a
        // full file before the shared process cap observes them.
        bandwidth.acquire(read as u64).await;
        output.write_all(&buffer[..read]).await?;
        copied = copied.saturating_add(read as u64);
    }
    output.flush().await?;
    drop(output);
    // Restore source mtime before applying permissions (so read-only source
    // modes do not block utimensat) and before rename so SizeAndMtime / Full
    // verification passes when delta falls back to classic copy.
    if let Some(modified) = modified {
        filetime::set_file_mtime(temp, filetime::FileTime::from_system_time(modified))?;
    }
    tokio::fs::set_permissions(temp, permissions).await?;
    Ok(copied)
}

/// Copy `src` to a temporary next to `dst`, then rename it onto `dst`, so an
/// interrupted copy (app killed / power loss) cannot leave a truncated file
/// where the previous good mirror copy was (CLAUDE-AV-B3-10). The temporary has
/// a name of its own: `<dst>.aerotmp` can be a file of the mirror, or a link.
async fn copy_into_place(src: &Path, dst: &Path) -> std::io::Result<u64> {
    let tmp = crate::util::temp_name::unshared_beside(dst)?;
    let copied = copy_file_with_global_bandwidth(src, &tmp).await?;
    tokio::fs::rename(&tmp, dst).await?;
    Ok(copied)
}

/// Whether the mirror walk enters or reports `entry`: an excluded directory is
/// not entered (its subtree is excluded); an excluded file is still walked so
/// the report lists it as skipped. A download's private stage folder is
/// neither entered nor reported: it is not content yet.
fn mirror_walk_keeps(
    source: &Path,
    entry: &walkdir::DirEntry,
    excludes: &crate::sync_exclude::ExcludeMatcher,
) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    if entry.file_type().is_dir()
        && crate::providers::atomic_write::is_download_staging_name(entry.file_name())
    {
        return false;
    }
    !entry.file_type().is_dir()
        || !entry
            .path()
            .strip_prefix(source)
            .is_ok_and(|rel| excludes.is_excluded(&rel.to_string_lossy()))
}

/// The relative path of a folder of saved versions the walk does not enter: the
/// user did not exclude it, so the report names it as skipped.
fn saved_versions_row(
    source: &Path,
    entry: &walkdir::DirEntry,
    excludes: &crate::sync_exclude::ExcludeMatcher,
) -> Option<String> {
    let relative = entry.path().strip_prefix(source).ok()?.to_string_lossy();
    excludes
        .saved_versions_folder(&relative, entry.file_type().is_dir())
        .map(str::to_string)
}

/// Rows the mirror walk reports, the progress denominator. Excluded files are
/// counted (they are reported as skipped), and so is a folder of saved versions;
/// files under an excluded directory are not.
fn count_mirror_files(source: &Path, excludes: &crate::sync_exclude::ExcludeMatcher) -> u32 {
    let mut total = 0;
    let mut walk = walkdir::WalkDir::new(source)
        .follow_links(false)
        .into_iter();
    while let Some(entry) = walk.next() {
        let Ok(entry) = entry else { continue };
        if !mirror_walk_keeps(source, &entry, excludes) {
            walk.skip_current_dir();
            total += u32::from(saved_versions_row(source, &entry, excludes).is_some());
        } else {
            total += u32::from(entry.file_type().is_file());
        }
    }
    total
}

/// Walk `source` and mirror every file into `destination`. Files at or above
/// `DEFAULT_MIN_FILE_SIZE` (1 MiB) go through `LocalDeltaTransport` unless
/// `no_delta` is set; smaller files fall back to plain copy.
#[tauri::command]
pub async fn local_sync_run<R: tauri::Runtime>(
    app: AppHandle<R>,
    request: LocalSyncRequest,
) -> Result<LocalSyncReport, String> {
    let source = PathBuf::from(&request.source);
    let destination = PathBuf::from(&request.destination);

    if !source.exists() {
        return Err(format!("Source path not found: {}", source.display()));
    }
    if !source.is_dir() {
        return Err(format!("Source must be a directory: {}", source.display()));
    }
    if !request.dry_run {
        std::fs::create_dir_all(&destination)
            .map_err(|e| format!("create destination {}: {}", destination.display(), e))?;
    }

    // Clear any stale cancel request left over from a previous run before we
    // start walking; the dialog's Stop button / guarded-close raises it again.
    LOCAL_SYNC_CANCEL.store(false, Ordering::Relaxed);

    // The matcher every sync surface shares: an invalid pattern is an error for
    // the dialog to show, never dropped.
    let excludes = crate::sync::compile_excludes(&request.exclude)?;

    // Pre-walk to count total files (for accurate progress denominator).
    let total_files = count_mirror_files(&source, &excludes);

    let start = Instant::now();
    let mut report = LocalSyncReport {
        status: "ok".to_string(),
        ..Default::default()
    };

    let transport = if request.no_delta {
        None
    } else {
        Some(LocalDeltaTransport::new(DEFAULT_MIN_FILE_SIZE))
    };

    // CO-3: fold both caps into a single effective bytes/s limit.
    // Zero / None disables the throttle.
    let throttle_bps: u64 = {
        let up = request.upload_limit_kbps.unwrap_or(0);
        let down = request.download_limit_kbps.unwrap_or(0);
        let max_kbps = up.max(down);
        max_kbps.saturating_mul(1024)
    };

    let mut processed: u32 = 0;
    let mut cancelled = false;
    let mut saved_versions = Vec::new();
    let mut walk = walkdir::WalkDir::new(&source)
        .follow_links(false)
        .into_iter();
    while let Some(entry) = walk.next() {
        // Honour a cancel request at the file boundary: the bytes already
        // written stay on disk (a partial mirror), and the report status
        // flips to "cancelled" so the UI can distinguish it from a clean run.
        if LOCAL_SYNC_CANCEL.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                report.errors += 1;
                report.error_messages.push(format!("walk: {}", e));
                continue;
            }
        };
        if !mirror_walk_keeps(&source, &entry, &excludes) {
            walk.skip_current_dir();
            if let Some(folder) = saved_versions_row(&source, &entry, &excludes) {
                report.skipped += 1;
                processed += 1;
                saved_versions.push(LocalSyncEntry {
                    name: folder,
                    action: "skip".to_string(),
                    bytes: 0,
                    status: "skipped".to_string(),
                });
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = match entry.path().strip_prefix(&source) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        let rel_str = relative.to_string_lossy().to_string();
        if rel_str.is_empty() {
            continue;
        }
        if excludes.is_excluded(&rel_str) {
            report.skipped += 1;
            push_entry(
                &mut report,
                LocalSyncEntry {
                    name: rel_str.clone(),
                    action: "skip".to_string(),
                    bytes: 0,
                    status: "skipped".to_string(),
                },
            );
            processed += 1;
            continue;
        }

        let src = entry.path().to_path_buf();
        let dst = destination.join(&relative);

        if request.dry_run {
            report.uploaded += 1;
            push_entry(
                &mut report,
                LocalSyncEntry {
                    name: rel_str.clone(),
                    action: "dry-run".to_string(),
                    bytes: 0,
                    status: "dry-run".to_string(),
                },
            );
            processed += 1;
            let _ = app.emit(
                "local-sync-progress",
                LocalSyncProgress {
                    processed,
                    total: total_files,
                    current_path: rel_str,
                    bytes_on_wire: 0,
                    used_delta: false,
                },
            );
            continue;
        }

        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                report.errors += 1;
                report
                    .error_messages
                    .push(format!("mkdir {}: {}", parent.display(), e));
                push_entry(
                    &mut report,
                    LocalSyncEntry {
                        name: rel_str.clone(),
                        action: "error".to_string(),
                        bytes: 0,
                        status: "error".to_string(),
                    },
                );
                processed += 1;
                continue;
            }
        }

        let src_size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        report.total_payload_bytes = report.total_payload_bytes.saturating_add(src_size);

        let mut used_delta = false;
        let mut wire_bytes: u64 = 0;

        if let Some(t) = transport.as_ref() {
            match t.upload(&src, dst.to_string_lossy().as_ref()).await {
                Ok(s) => {
                    used_delta = true;
                    wire_bytes = s.bytes_sent;
                }
                Err(RsyncError::TooSmall { .. } | RsyncError::TransferFailed { .. }) => {
                    // Fallback to plain copy below.
                }
                Err(e) => {
                    report.errors += 1;
                    report.error_messages.push(format!(
                        "delta {}: {}; falling back to plain copy",
                        rel_str, e
                    ));
                }
            }
        }

        if !used_delta {
            // The delta path already uses kill-safe rename-last writes.
            match copy_into_place(&src, &dst).await {
                Ok(n) => wire_bytes = n,
                Err(e) => {
                    report.errors += 1;
                    report
                        .error_messages
                        .push(format!("copy {}: {}", rel_str, e));
                    push_entry(
                        &mut report,
                        LocalSyncEntry {
                            name: rel_str.clone(),
                            action: "error".to_string(),
                            bytes: 0,
                            status: "error".to_string(),
                        },
                    );
                    processed += 1;
                    continue;
                }
            }
        }

        report.uploaded += 1;
        report.bytes_on_wire = report.bytes_on_wire.saturating_add(wire_bytes);
        let mut entry_status: &str = "ok";
        let entry_action: &str = if used_delta { "delta" } else { "copy" };

        // CO-1: post-copy verification. Skipped when the policy is
        // `None`, when the request did not include one (legacy
        // callers), or when the destination file is missing because
        // an earlier branch already accounted the error.
        if let Some(policy) = request.verify_policy.as_ref() {
            if *policy != VerifyPolicy::None {
                let expected_mtime = std::fs::metadata(&src)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(<chrono::DateTime<chrono::Utc>>::from);
                let dst_str = dst.to_string_lossy().to_string();
                let verify = crate::sync::verify_local_file(
                    dst_str.as_str(),
                    src_size,
                    expected_mtime,
                    policy,
                    None,
                );
                if !verify.passed {
                    report.errors += 1;
                    report.error_messages.push(format!(
                        "verify {}: {}",
                        rel_str,
                        verify
                            .message
                            .unwrap_or_else(|| "policy not satisfied".to_string()),
                    ));
                    entry_status = "error";
                }
            }
        }

        push_entry(
            &mut report,
            LocalSyncEntry {
                name: rel_str.clone(),
                action: entry_action.to_string(),
                bytes: wire_bytes,
                status: entry_status.to_string(),
            },
        );

        // CO-3: post-file throttle. Sleeps for the time the configured
        // cap implies for the bytes we just produced. Skipped when no
        // cap is set or the file did not move bytes.
        if throttle_bps > 0 && wire_bytes > 0 {
            let secs = wire_bytes as f64 / throttle_bps as f64;
            // Hard cap the per-file delay at 30s to avoid pathological
            // pauses if someone sets a 1 KB/s limit on a 30 MB file.
            let secs = secs.min(30.0);
            if secs > 0.001 {
                tokio::time::sleep(std::time::Duration::from_secs_f64(secs)).await;
            }
        }

        processed += 1;

        let _ = app.emit(
            "local-sync-progress",
            LocalSyncProgress {
                processed,
                total: total_files,
                current_path: rel_str,
                bytes_on_wire: wire_bytes,
                used_delta,
            },
        );
    }

    put_saved_versions_first(&mut report, saved_versions);
    report.elapsed_ms = start.elapsed().as_millis();
    report.savings_ratio = if report.total_payload_bytes > 0 {
        report.bytes_on_wire as f64 / report.total_payload_bytes as f64
    } else {
        0.0
    };
    if cancelled {
        report.status = "cancelled".to_string();
    } else if report.errors > 0 {
        report.status = "partial".to_string();
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mirror_walk_prunes_an_excluded_directory_and_keeps_excluded_files_countable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("web/Node_Modules/pkg")).unwrap();
        std::fs::write(root.join("web/Node_Modules/pkg/i.js"), b"x").unwrap();
        std::fs::write(root.join("web/app.js"), b"x").unwrap();
        std::fs::write(root.join("notes.tmp"), b"x").unwrap();
        let excludes =
            crate::sync::compile_excludes(&["node_modules".to_string(), "*.tmp".to_string()])
                .unwrap();
        // app.js and notes.tmp (reported as skipped); nothing under Node_Modules.
        assert_eq!(count_mirror_files(root, &excludes), 2);
    }

    /// Codex L2 3536: with no exclude, the mirror walk neither enters nor
    /// reports a download's private stage folder.
    #[test]
    fn the_mirror_walk_skips_a_download_stage_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let stage = root.join("web/.aeroftp-fallback-dl-Ab12");
        std::fs::create_dir_all(stage.join("nested")).unwrap();
        std::fs::write(stage.join("app.js"), b"x").unwrap();
        std::fs::write(stage.join("nested/i.js"), b"x").unwrap();
        std::fs::write(root.join("web/app.js"), b"x").unwrap();
        let excludes = crate::sync::compile_excludes(&[]).unwrap();
        assert_eq!(count_mirror_files(root, &excludes), 1);
    }

    #[tokio::test]
    async fn a_local_mirror_neither_copies_nor_replaces_saved_versions() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        // The copy of an earlier version, or one made by hand: under the name
        // the source has, and under one it does not have.
        let held = [
            ".aeroversions/a~20270101-100000.txt",
            ".aeroversions/only-here.txt",
        ];
        std::fs::create_dir(destination.path().join(".aeroversions")).unwrap();
        for name in held {
            std::fs::write(destination.path().join(name), "already here").unwrap();
        }
        for (name, bytes) in [
            (".aeroversions/a~20270101-100000.txt", &b"root"[..]),
            (
                "cloud/.aeroversions/docs/b~20270101-100000.txt",
                &b"nested"[..],
            ),
            ("ordinary.txt", &b"ordinary"[..]),
        ] {
            let path = source.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let app = tauri::test::mock_app();

        let report = local_sync_run(
            app.handle().clone(),
            LocalSyncRequest {
                source: source.path().to_string_lossy().into_owned(),
                destination: destination.path().to_string_lossy().into_owned(),
                exclude: Vec::new(),
                no_delta: true,
                dry_run: false,
                speed_mode: None,
                verify_policy: None,
                upload_limit_kbps: None,
                download_limit_kbps: None,
            },
        )
        .await
        .unwrap();

        assert_eq!((report.uploaded, report.errors), (1, 0));
        // Nobody excluded them, so the report names them, and the total counts
        // the rows the run goes through.
        let mut skipped: Vec<(&str, &str)> = report
            .entries
            .iter()
            .filter(|row| row.status == "skipped")
            .map(|row| (row.name.as_str(), row.action.as_str()))
            .collect();
        skipped.sort();
        let nested = Path::new("cloud").join(".aeroversions");
        assert_eq!(
            skipped,
            [
                (".aeroversions", "skip"),
                (nested.to_str().unwrap(), "skip")
            ]
        );
        assert_eq!(report.skipped, 2);
        let none = crate::sync::compile_excludes(&[]).unwrap();
        assert_eq!(count_mirror_files(source.path(), &none), 3);
        // Excluded by the user, they stay out without a word, as any folder is.
        let chosen = crate::sync::compile_excludes(&[".aeroversions".to_string()]).unwrap();
        assert_eq!(count_mirror_files(source.path(), &chosen), 1);
        assert_eq!(
            std::fs::read(destination.path().join("ordinary.txt")).unwrap(),
            b"ordinary"
        );
        for name in held {
            let there = std::fs::read_to_string(destination.path().join(name));
            assert_eq!(there.unwrap(), "already here", "{name}");
        }
        assert!(!destination.path().join("cloud/.aeroversions").exists());
    }

    /// The table of a run stays within its bound, a cut one says so, and the
    /// folders of saved versions are not what the cut drops.
    #[tokio::test]
    async fn saved_versions_rows_stay_within_the_table() {
        let over = MAX_ENTRY_ROWS + 1;
        for (files, folders) in [(over, 1), (1, over)] {
            let source = tempfile::tempdir().unwrap();
            for n in 0..files {
                std::fs::write(source.path().join(format!("{n}.txt")), b"x").unwrap();
            }
            for n in 0..folders {
                let folder = source.path().join(format!("{n}/.aeroversions"));
                std::fs::create_dir_all(folder).unwrap();
            }
            let app = tauri::test::mock_app();

            let report = local_sync_run(
                app.handle().clone(),
                LocalSyncRequest {
                    source: source.path().to_string_lossy().into_owned(),
                    destination: source.path().join("unused").to_string_lossy().into_owned(),
                    exclude: Vec::new(),
                    no_delta: true,
                    dry_run: true,
                    speed_mode: None,
                    verify_policy: None,
                    upload_limit_kbps: None,
                    download_limit_kbps: None,
                },
            )
            .await
            .unwrap();

            assert_eq!(report.entries.len(), MAX_ENTRY_ROWS);
            assert!(report.entries_truncated);
            assert_eq!(report.skipped as usize, folders, "every folder is counted");
            let named = folders.min(MAX_ENTRY_ROWS);
            let (first, rest) = report.entries.split_at(named);
            assert!(first.iter().all(|row| row.name.ends_with(".aeroversions")));
            assert!(rest.iter().all(|row| row.name.ends_with(".txt")));
        }
    }

    /// The mirror's temporary was `<dst>.aerotmp`: a file of the user with that
    /// name was overwritten and renamed away, and the run said it was fine.
    #[tokio::test]
    async fn a_copy_keeps_a_file_with_a_staging_name_in_the_mirror() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for name in ["report.aerotmp", "report"] {
            std::fs::write(from.path().join(name), name).unwrap();
        }
        for name in ["report.aerotmp", "report"] {
            let copied = copy_into_place(&from.path().join(name), &to.path().join(name)).await;
            assert_eq!(copied.unwrap(), name.len() as u64);
        }
        for name in ["report.aerotmp", "report"] {
            let mirrored = std::fs::read_to_string(to.path().join(name));
            assert_eq!(mirrored.ok().as_deref(), Some(name), "{name} in the mirror");
        }
        assert_eq!(std::fs::read_dir(to.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_copy_never_writes_through_a_link_with_a_staging_name() {
        let dir = tempfile::tempdir().unwrap();
        let [src, victim, dst, link] =
            ["src", "victim", "report", "report.aerotmp"].map(|name| dir.path().join(name));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&victim, b"precious").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        copy_into_place(&src, &dst).await.unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert!(link.is_symlink(), "the link is not a leftover of ours");
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        assert!(!dst.is_symlink());
    }

    /// As before: the copy replaces what was there, with the permissions of
    /// the source, and one that fails leaves the old file and no temporary.
    #[tokio::test]
    async fn a_copy_replaces_the_destination_or_leaves_it_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let [src, dst, folder] = ["src", "dst", "folder"].map(|name| dir.path().join(name));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old and longer").unwrap();
        std::fs::create_dir(&folder).unwrap();
        copy_into_place(&dir.path().join("missing"), &dst)
            .await
            .unwrap_err();
        assert_eq!(std::fs::read(&dst).unwrap(), b"old and longer");
        copy_into_place(&src, &folder).await.unwrap_err();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        copy_into_place(&src, &dst).await.unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(&dst).unwrap().permissions(),
            std::fs::metadata(&src).unwrap().permissions()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn an_invalid_exclude_is_an_error_for_the_dialog() {
        let err = crate::sync::compile_excludes(&["a[b".to_string()]).unwrap_err();
        assert!(err.contains("invalid exclude pattern 'a[b'"), "{err}");
    }

    #[tokio::test]
    async fn a_copy_preserves_source_mtime_for_size_and_mtime_verification() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        std::fs::write(&src, b"older payload").unwrap();
        std::fs::write(&dst, b"previous destination").unwrap();

        // Give the source a timestamp two hours in the past (well outside
        // ModifyWindow::default()), then copy through the classic fallback
        // and run the exact post-copy SizeAndMtime verifier used by
        // `local_sync_run`.
        let old_mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        filetime::set_file_mtime(&src, filetime::FileTime::from_system_time(old_mtime)).unwrap();
        let expected_mtime = std::fs::metadata(&src)
            .unwrap()
            .modified()
            .ok()
            .map(<chrono::DateTime<chrono::Utc>>::from);

        copy_into_place(&src, &dst).await.unwrap();
        let verify = crate::sync::verify_local_file(
            dst.to_string_lossy().as_ref(),
            b"older payload".len() as u64,
            expected_mtime,
            &VerifyPolicy::SizeAndMtime,
            None,
        );
        assert!(
            verify.passed,
            "classic copy fallback must preserve source mtime for SizeAndMtime verification: {:?}",
            verify.message
        );
    }
}
