// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The run itself: scratch tree, single-file size sweep, latency probe,
//! many-small-files workload, cleanup, report.
//!
//! The engine prints nothing. What a surface shows while it runs (the CLI's
//! phase lines and progress bars, AeroAgent's tool progress) comes from a
//! [`BenchmarkObserver`], so the measurement is the same code on every
//! surface and only the narration differs.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::{
    benchmark_effective_prefix, benchmark_endpoint_kind, benchmark_flat_root,
    benchmark_mkdir_ladder, benchmark_provider_hint, benchmark_public_ip, benchmark_remote_roots,
    benchmark_remote_roots_from_prefix, benchmark_rounded_hour_utc, benchmark_signal_from,
    benchmark_stats_from, benchmark_tod_bucket, note_trash_purge, trash_kept_note,
    BenchmarkCliMeta, BenchmarkClient, BenchmarkConfig, BenchmarkConsent, BenchmarkEnvironment,
    BenchmarkErrors, BenchmarkLevel, BenchmarkRawRun, BenchmarkReport, BenchmarkResult,
    BenchmarkSummary, ManyFilesConfig, BENCHMARK_IP_CHANGED_WARNING,
};
use crate::providers::{ProviderError, ProviderType, StorageProvider};
use crate::transfer_dag::TransferDirection;
use crate::transfer_dag_single_file::{
    pick_single_file_route, run_single_file_on_route, MultipartFailure, ProgressCallback,
};
use crate::util::size::format_size;

/// Timed round trips of the latency probe, after one untimed request that
/// may open a connection or warm a cache.
pub const BENCHMARK_LATENCY_SAMPLES: u32 = 5;

/// Longest one cleanup step may take. Cleanup runs after the profile timeout
/// too, so it has its own bound: an unreachable server must not hold the run
/// open forever after it has been stopped.
const CLEANUP_STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// What happened during a run, for the surface to narrate.
#[derive(Debug, Clone, Copy)]
pub enum BenchmarkEvent<'a> {
    /// The shared `aeroftp-bench` base could not be created. Not fatal: the
    /// per-run folder is created with its parents right after.
    BaseDirNotCreated { path: &'a str, error: &'a str },
    /// The size sweep moved to a new payload size.
    Payload { size: u64 },
    /// One timed (or warmup) upload or download is about to start.
    Run {
        operation: &'static str,
        size: u64,
        run: u32,
        total: u32,
        warmup: bool,
    },
    /// The latency probe is about to send its round trips.
    LatencyProbe { samples: u32 },
    /// The many-small-files workload is starting.
    ManyFiles { file_count: u32, file_size: u64 },
    /// A many-small-files batch (`upload-all`, `download-all`) is starting.
    BatchStarted { operation: &'static str, total: u64 },
    /// One file of the current batch was transferred.
    BatchItem { operation: &'static str },
    /// The current batch ended.
    BatchFinished { operation: &'static str },
    /// A soft-deleted scratch folder was purged from the provider's trash.
    TrashPurged { path: &'a str },
    /// The run waited for the server to make an upload readable before a
    /// timed download. The wait is not counted as download time.
    WaitedForReadable { waited: std::time::Duration },
}

/// The narration of a run. Every method has a silent default.
pub trait BenchmarkObserver: Send + Sync {
    fn event(&self, _event: BenchmarkEvent<'_>) {}
    /// A byte-progress callback for the timed transfer about to start, if the
    /// observer wants one. Warmup runs and the direct-transfer mode ask too;
    /// the observer decides.
    fn transfer_progress(
        &self,
        _operation: &'static str,
        _size: u64,
        _warmup: bool,
    ) -> Option<ProgressCallback> {
        None
    }
    /// The transfer [`Self::transfer_progress`] was last asked about ended.
    fn transfer_finished(&self) {}
}

/// Everything a run needs besides the connected provider.
pub struct BenchmarkOptions {
    pub level: BenchmarkLevel,
    pub config: BenchmarkConfig,
    pub many_files: Option<ManyFilesConfig>,
    pub consent_publish: bool,
    pub anonymize_extra: bool,
    pub profile_timeout_secs: u64,
    /// A writable sub-path chosen by the user, honored verbatim. The caller
    /// has already refused `..` and null bytes in it.
    pub test_root_prefix: Option<String>,
    /// Delete the previous payload between runs of one size, for providers
    /// that refuse overwrite-on-PUT.
    pub pre_delete: bool,
    /// Call the provider's own `upload` / `download` instead of the routed
    /// transfer (the CLI `--partial` mode).
    pub direct_transfers: bool,
    pub engine_override: crate::transfer_router::Override,
    /// Probe the public IP at the start and the end, and flag a change. Off
    /// when a multi-profile sweep owns one probe across all its profiles.
    pub check_public_ip: bool,
    /// The service identity of the profile, see
    /// [`super::benchmark_service_label`].
    pub service: String,
    /// How long the caller took to open the session (DNS, TCP, TLS and the
    /// login), reported as the `connect` row. `None` when not measured.
    pub connect_ms: Option<f64>,
    /// The profile's host is this machine (see
    /// [`super::benchmark_is_loopback_host`]): its round trip measures a
    /// local bridge, not the service behind it.
    pub local_endpoint: bool,
    /// Raised by the surface to stop the run. The run ends after the current
    /// step, cleans its scratch tree up, and returns what it measured.
    pub cancel: Option<CancellationToken>,
}

/// A finished run.
pub struct BenchmarkOutcome {
    pub report: BenchmarkReport,
    /// The sweep stopped before its end (a fatal transfer, a timeout, a
    /// local temp-file failure, or a cancel).
    pub early_abort: bool,
    /// The run was stopped through [`BenchmarkOptions::cancel`].
    pub cancelled: bool,
    /// The run reached [`BenchmarkOptions::profile_timeout_secs`] and stopped
    /// there, keeping what it had measured.
    pub timed_out: bool,
    /// A measured operation failed: an upload, a timed download, a file of
    /// the many-small-files workload. A failure the report shows as a row
    /// with no runs, not only as a line among the warnings.
    pub failed: bool,
}

const CANCELLED_NOTE: &str =
    "benchmark cancelled before the end; the results cover the runs completed until then";

/// `f`, unless `stop` is raised first (or already is). `None` means stopped:
/// the operation was abandoned where it stood.
async fn until_stopped<F: Future>(stop: &CancellationToken, f: F) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => None,
        out = f => Some(out),
    }
}

/// `f` with the cleanup bound, see [`CLEANUP_STEP_TIMEOUT`].
async fn bounded<F: Future>(f: F) -> Option<F::Output> {
    tokio::time::timeout(CLEANUP_STEP_TIMEOUT, f).await.ok()
}

/// A result row from metadata round trips (connect, latency, list, stat,
/// delete): the latency distribution of `samples_ms`, no payload.
fn probe_result(
    protocol: &str,
    anonymize_extra: bool,
    report_id: &str,
    operation: &str,
    samples_ms: &[f64],
) -> BenchmarkResult {
    let (h, hh) = benchmark_provider_hint(protocol, anonymize_extra, report_id);
    BenchmarkResult {
        protocol: protocol.to_string(),
        provider_hint: h,
        provider_hash: hh,
        operation: operation.into(),
        payload_size_bytes: 0,
        runs: samples_ms.len() as u32,
        warmup_runs_discarded: 0,
        file_count: None,
        files_per_second: None,
        throughput_mbps: None,
        latency_ms: benchmark_stats_from(samples_ms),
        tls_handshake_ms: None,
        errors: BenchmarkErrors {
            transient: 0,
            fatal: 0,
        },
        raw_runs: samples_ms
            .iter()
            .map(|ms| BenchmarkRawRun {
                duration_ms: *ms as u64,
                bytes: 0,
                throughput_mbps: None,
            })
            .collect(),
    }
}

/// The row of an operation that failed before any run of it succeeded:
/// zero runs and the failures counted, so the report says "failed" rather
/// than dropping the operation or showing it as a 0 ms success.
fn failed_result(
    protocol: &str,
    anonymize_extra: bool,
    report_id: &str,
    operation: &str,
    payload_size_bytes: u64,
    warmup_runs_discarded: u32,
    errors: BenchmarkErrors,
) -> BenchmarkResult {
    let (h, hh) = benchmark_provider_hint(protocol, anonymize_extra, report_id);
    BenchmarkResult {
        protocol: protocol.to_string(),
        provider_hint: h,
        provider_hash: hh,
        operation: operation.into(),
        payload_size_bytes,
        runs: 0,
        warmup_runs_discarded,
        file_count: None,
        files_per_second: None,
        throughput_mbps: None,
        latency_ms: benchmark_stats_from(&[]),
        tls_handshake_ms: None,
        errors,
        raw_runs: Vec::new(),
    }
}

/// Wait, before a timed download, until the file this run just uploaded can
/// be read back. A server that writes uploads back after a delay (Filen
/// Desktop's `rclone serve s3`) would otherwise put that delay into the
/// download time: 10 MB measured at 5 Mbps that was 15 s of waiting and well
/// under a second of transfer (#368). An error is left to the download, which
/// reports it.
async fn wait_until_upload_readable(
    provider: &mut Box<dyn StorageProvider>,
    remote_path: &str,
    stop: &CancellationToken,
    observer: &dyn BenchmarkObserver,
) {
    if let Some(Ok(Some(waited))) =
        until_stopped(stop, provider.wait_until_readable(remote_path)).await
    {
        observer.event(BenchmarkEvent::WaitedForReadable { waited });
    }
}

/// One timed transfer, through the router unless the run asked for direct
/// provider calls. Both paths end at `stop`.
#[allow(clippy::too_many_arguments)]
async fn timed_transfer(
    provider: Box<dyn StorageProvider>,
    direction: TransferDirection,
    operation: &'static str,
    remote: &str,
    local: &str,
    size: u64,
    warmup: bool,
    opts: &BenchmarkOptions,
    stop: &CancellationToken,
    observer: &dyn BenchmarkObserver,
) -> (Box<dyn StorageProvider>, Result<(), ProviderError>) {
    if opts.direct_transfers {
        let mut provider = provider;
        let transfer = async {
            match direction {
                TransferDirection::Upload => provider.upload(local, remote, None).await,
                TransferDirection::Download => provider.download(remote, local, None).await,
            }
        };
        let result = until_stopped(stop, transfer)
            .await
            .unwrap_or_else(|| Err(ProviderError::Other("benchmark stopped".into())));
        return (provider, result);
    }
    let decision = pick_single_file_route(
        provider.as_ref(),
        direction,
        local,
        opts.engine_override,
        None,
    );
    let progress = observer.transfer_progress(operation, size, warmup);
    let (provider, result) = run_single_file_on_route(
        provider,
        &decision,
        direction,
        remote,
        local,
        progress,
        Some(stop.clone()),
        // The payload is a temp file: a failed multipart upload will never be
        // resumed, so its provider session is aborted rather than left open.
        MultipartFailure::Abort,
    )
    .await;
    observer.transfer_finished();
    (provider, result)
}

/// Throughput in megabits per second of `size` bytes moved in `ms`.
fn mbps(size: u64, ms: f64) -> f64 {
    (size as f64 * 8.0) / 1_000_000.0 / (ms / 1000.0).max(1e-6)
}

/// Run the benchmark on `provider`, already connected, whose start path is
/// `initial_path`. The provider is disconnected before this returns.
///
/// `Err` means nothing was measured: the scratch folder could not be created.
/// Everything that goes wrong after that point is a line in the report's
/// `summary.errors`, and the report is returned.
pub async fn run(
    mut provider: Box<dyn StorageProvider>,
    initial_path: &str,
    opts: BenchmarkOptions,
    observer: &dyn BenchmarkObserver,
) -> Result<BenchmarkOutcome, String> {
    let cfg = &opts.config;
    let anonymize_extra = opts.anonymize_extra;
    let profile_timeout_secs = opts.profile_timeout_secs;

    // One stop signal for the whole run: the surface's cancel, or the
    // profile timeout. Every provider call below ends at it, so a server that
    // stops answering cannot hold the run past its timeout (#368: a Yandex
    // request that never returned held a whole comparison for ten minutes).
    let stop = opts
        .cancel
        .as_ref()
        .map(CancellationToken::child_token)
        .unwrap_or_default();
    let timed_out = Arc::new(AtomicBool::new(false));
    // The surface's cancel reaches `stop` at once (a child token); the
    // timeout reaches it from this task.
    let stopper = {
        let stop = stop.clone();
        let timed_out = timed_out.clone();
        let limit = Duration::from_secs(profile_timeout_secs);
        tokio::spawn(async move {
            tokio::select! {
                _ = stop.cancelled() => {}
                _ = tokio::time::sleep(limit) => {
                    timed_out.store(true, Ordering::SeqCst);
                    stop.cancel();
                }
            }
        })
    };

    // IP fairness check (issue #368 #1): snapshot the public IP at the start
    // so we can warn if it changes mid-run (a VPN switch makes the numbers
    // incomparable).
    let start_public_ip = if opts.check_public_ip {
        benchmark_public_ip().await
    } else {
        None
    };

    let protocol = provider.provider_type().to_string();
    // The client the factory actually built, behind any crypt overlay: the
    // provider type alone does not tell MEGAcmd from AeroFTP's own MEGA
    // client, or Proton's official CLI from AeroFTP's own Proton client.
    let client = {
        let concrete =
            crate::crypt_overlay_provider::concrete_provider_mut(&mut *provider).as_any_mut();
        if concrete.is::<crate::providers::mega::MegaCmdProvider>() {
            BenchmarkClient::MegaCmd
        } else if concrete.is::<crate::providers::proton::ProtonCliProvider>() {
            BenchmarkClient::ProtonCli
        } else if proton_native(concrete) {
            BenchmarkClient::ProtonNative
        } else if provider.provider_type() == crate::providers::ProviderType::Mega {
            BenchmarkClient::MegaNative
        } else {
            BenchmarkClient::Other
        }
    };
    // Access-method label for the "Protocol" column (issue #277): computed from
    // the live client so it reflects the transport the factory actually built
    // (a Koofr-over-WebDAV profile reports `WebDAV`, the native one `REST API`).
    let provider_access_label = provider.provider_type().access_label();
    let (access, _, _) = benchmark_endpoint_kind(client, provider_access_label, false, false);

    let report_id = uuid::Uuid::new_v4().to_string();
    // A relative prefix on Proton Drive lands where the session starts (see
    // `benchmark_effective_prefix`); without a prefix the roots are under the
    // start path. The folder the session stands in is asked under the stop
    // signal too: a `pwd` that never answers ends at the cancel or the
    // timeout, and the scratch folder below reports the stop.
    let prefix = match opts.test_root_prefix.as_deref() {
        Some(prefix) => {
            let kind = provider.provider_type();
            let start = if kind == ProviderType::Proton {
                until_stopped(&stop, provider.pwd())
                    .await
                    .and_then(Result::ok)
                    .unwrap_or_else(|| "/".to_string())
            } else {
                String::new()
            };
            Some(benchmark_effective_prefix(prefix, kind, &start))
        }
        None => None,
    };
    // Without a prefix, on a backend whose `rmdir` the server does not
    // refuse for a folder that holds anything, the run works in one folder
    // of its own directly in the start path (`flat`): the base and the run
    // folder are that one folder, created by this run or not used at all.
    let flat = prefix.is_none() && !provider.rmdir_is_final_and_empty_only();
    let (bench_base, test_root) = match prefix.as_deref() {
        Some(prefix) => benchmark_remote_roots_from_prefix(prefix, &report_id),
        // A relative start path is the folder the session entered: joined to
        // it again, `team` put the scratch folder in `team/team`.
        None => {
            let entered = until_stopped(
                &stop,
                crate::util::start_folder::as_entered(initial_path, &mut *provider),
            )
            .await
            .unwrap_or_else(|| initial_path.to_string());
            if flat {
                let work = benchmark_flat_root(&entered, &report_id);
                (work.clone(), work)
            } else {
                benchmark_remote_roots(&entered, &report_id)
            }
        }
    };
    // Create the scratch directory tree before any upload. `bench_base` may
    // already exist from a prior run (`AlreadyExists` is fine), but `test_root`
    // is unique per run. In the no-prefix case `bench_base` is always our own
    // `aeroftp-bench` folder and is safe to remove when empty (issue #368: the
    // reporter had to delete it by hand on every drive afterwards).
    //
    // With `--test-root-prefix` the folders of the prefix are the user's
    // unless this run made them, so each one is checked first: a folder that
    // was absent and that this run created is removed at the end once empty;
    // one that existed is never touched.
    let mut created_by_run: Vec<String> = Vec::new();
    let mut start_folder_note: Option<String> = None;
    // A connection failure, a provider timeout or a changed destination on
    // any check or mkdir of the setup: the request that failed, its error,
    // and whether it was a mkdir (which may have made the folder).
    let mut setup_failure: Option<(String, ProviderError, bool)> = None;
    // A mkdir of a folder that was not there, sent before the stop and cut
    // off by it with no answer: the server may have made it. It is named in
    // the report, never removed, since nothing confirms what it holds or
    // that this run made it. (A stop raised just before the call can make it
    // named without the request having gone out: named, never wrongly kept
    // silent.)
    let mut unanswered_mkdir: Option<String> = None;
    // `flat` only: whether this run's own mkdir made the work folder, whether
    // the folder was already there, and the refusal that kept it from being
    // made.
    let (mut work_created, mut work_collision) = (false, false);
    let mut work_refusal: Option<ProviderError> = None;
    if opts.test_root_prefix.is_some() {
        let mut last_error: Option<ProviderError> = None;
        for dir in benchmark_mkdir_ladder(&bench_base) {
            let existed = match until_stopped(&stop, provider.exists(&dir)).await {
                Some(Err(e)) if benchmark_transport_error(&e) => {
                    setup_failure = Some((dir, e, false));
                    break;
                }
                other => other,
            };
            // A folder of the prefix that was there before is the user's:
            // a failed mkdir of it made nothing.
            let absent = matches!(existed, Some(Ok(false)));
            let sent = !stop.is_cancelled();
            match until_stopped(&stop, provider.mkdir(&dir)).await {
                None => {
                    if sent && !matches!(existed, Some(Ok(true))) {
                        unanswered_mkdir = Some(dir);
                    }
                    break;
                }
                Some(Err(e)) if benchmark_transport_error(&e) => {
                    setup_failure = Some((dir, e, absent));
                    break;
                }
                Some(Ok(())) => {
                    last_error = None;
                    if matches!(existed, Some(Ok(false))) {
                        created_by_run.push(dir);
                    }
                }
                Some(Err(ProviderError::AlreadyExists(_))) => last_error = None,
                Some(Err(e)) => last_error = Some(e),
            }
        }
        if let Some(e) = last_error.filter(|_| setup_failure.is_none()) {
            observer.event(BenchmarkEvent::BaseDirNotCreated {
                path: &bench_base,
                error: &e.to_string(),
            });
        }
    } else {
        // The run's own folder is refused when a folder is already at its
        // unique path, also where the provider answers a mkdir of an
        // existing folder with success (Azure Blob, S3, CodeRabbit on #1745).
        // Only a confirmed presence refuses it. A check that failed on the
        // connection, a provider timeout or a changed destination stops the
        // setup before any mkdir; another failed check leaves the answer to
        // the mkdir, as before.
        let already_there = if flat {
            match until_stopped(&stop, folder_already_at(&mut provider, &bench_base)).await {
                Some(Ok(found)) => found,
                Some(Err((at, e))) => {
                    setup_failure = Some((at, e, false));
                    false
                }
                None => false,
            }
        } else {
            false
        };
        if already_there {
            work_collision = true;
        } else if setup_failure.is_none() {
            let sent = !stop.is_cancelled();
            match until_stopped(&stop, provider.mkdir(&bench_base)).await {
                None => {
                    if flat && sent {
                        unanswered_mkdir = Some(bench_base.clone());
                    }
                }
                Some(Ok(())) => work_created = flat,
                Some(Err(ProviderError::AlreadyExists(_))) => work_collision = flat,
                // The connection failed or the destination changed: nothing says
                // where a write would land now, so the run writes nothing more.
                Some(Err(first)) if benchmark_transport_error(&first) => {
                    setup_failure = Some((bench_base.clone(), first, true));
                }
                Some(Err(first)) => {
                    // The folder the base sits in may be missing: a start folder
                    // that does not exist on the server, which Koofr answers by
                    // opening at its root (#368). Only a parent the server says
                    // is absent is created: the mkdir answered "not found" or
                    // "parent missing", and the parent's own check says so too;
                    // never on a refusal or an answer that leaves it uncertain; each
                    // folder the run makes is recorded, so it is removed at the
                    // end once empty instead of staying on the user's drive.
                    let ladder = benchmark_mkdir_ladder(&bench_base);
                    let parents = &ladder[..ladder.len().saturating_sub(1)];
                    let parent_missing = match parents.last() {
                        Some(parent) if benchmark_parent_missing_error(&first) => {
                            match until_stopped(&stop, provider.exists(parent)).await {
                                Some(Ok(false)) => true,
                                Some(Err(e)) if benchmark_transport_error(&e) => {
                                    setup_failure = Some((parent.clone(), e, false));
                                    false
                                }
                                _ => false,
                            }
                        }
                        _ => false,
                    };
                    if parent_missing {
                        for dir in parents {
                            match until_stopped(&stop, provider.exists(dir)).await {
                                Some(Ok(true)) => continue,
                                Some(Ok(false)) => {}
                                Some(Err(e)) if benchmark_transport_error(&e) => {
                                    setup_failure = Some((dir.clone(), e, false));
                                    break;
                                }
                                _ => break,
                            }
                            let sent = !stop.is_cancelled();
                            match until_stopped(&stop, provider.mkdir(dir)).await {
                                Some(Ok(())) => created_by_run.push(dir.clone()),
                                Some(Err(e)) if benchmark_transport_error(&e) => {
                                    setup_failure = Some((dir.clone(), e, true));
                                    break;
                                }
                                None => {
                                    if sent {
                                        unanswered_mkdir = Some(dir.clone());
                                    }
                                    break;
                                }
                                Some(Err(_)) => break,
                            }
                        }
                    }
                    let retry = !created_by_run.is_empty() && setup_failure.is_none();
                    let retry_sent = retry && !stop.is_cancelled();
                    let retried = if retry {
                        until_stopped(&stop, provider.mkdir(&bench_base)).await
                    } else {
                        None
                    };
                    match &retried {
                        Some(Ok(())) => work_created = flat,
                        Some(Err(ProviderError::AlreadyExists(_))) => work_collision = flat,
                        _ => {}
                    }
                    match retried {
                        Some(Ok(())) | Some(Err(ProviderError::AlreadyExists(_))) => {
                            start_folder_note = Some(format!(
                            "the start folder {} did not exist on the server, so the run created it",
                            created_by_run[0]
                        ));
                        }
                        Some(Err(e)) if benchmark_transport_error(&e) => {
                            setup_failure = Some((bench_base.clone(), e, true));
                        }
                        _ if setup_failure.is_some() => {}
                        Some(Err(e)) if flat => work_refusal = Some(e),
                        Some(Err(e)) => observer.event(BenchmarkEvent::BaseDirNotCreated {
                            path: &bench_base,
                            error: &e.to_string(),
                        }),
                        None if flat => {
                            if !stop.is_cancelled() {
                                work_refusal = Some(first);
                            } else if retry_sent {
                                unanswered_mkdir = Some(bench_base.clone());
                            }
                        }
                        None => observer.event(BenchmarkEvent::BaseDirNotCreated {
                            path: &bench_base,
                            error: &first.to_string(),
                        }),
                    }
                }
            }
        }
    }
    // Nothing says where a write or a removal would land now: no request
    // follows on this session, and the folders it may have made are named.
    if let Some((failed, error, was_mkdir)) = setup_failure {
        stopper.abort();
        let mut may_remain = created_by_run.clone();
        if was_mkdir && !may_remain.contains(&failed) {
            may_remain.push(failed.clone());
        }
        let _ = bounded(provider.disconnect()).await;
        return Err(setup_transport_stop(&failed, &error, &may_remain));
    }
    // Create the base, then `test_root` in it. Some WebDAV servers (pCloud,
    // issue #368) refuse a folder whose parent collection does not yet exist,
    // so the base goes first. Nothing above the base is created here: those
    // folders were checked and made, or left alone, above.
    if work_collision {
        // A folder of the run's own unique name was already there: it is
        // not this run's, so it is neither used nor removed.
        stopper.abort();
        let mut message = format!(
            "the benchmark folder {bench_base} already existed on the server, so this run neither used nor removed it; run the benchmark again"
        );
        if !created_by_run.is_empty() {
            message.push(' ');
            message.push_str(&collision_folders_note(&created_by_run));
        }
        let _ = bounded(provider.disconnect()).await;
        return Err(message);
    }
    let scratch_outcome = if flat {
        if work_created {
            Some(Ok(()))
        } else {
            work_refusal
                .take()
                .map(|e| Err((bench_base.clone(), e, true)))
        }
    } else {
        let mut pending = None;
        let outcome = until_stopped(
            &stop,
            mkdir_scratch(
                &mut provider,
                &bench_base,
                &test_root,
                opts.test_root_prefix.is_none(),
                &mut pending,
            ),
        )
        .await;
        if outcome.is_none() {
            unanswered_mkdir = unanswered_mkdir.or(pending);
        }
        outcome
    };
    let scratch_created = match scratch_outcome {
        Some(Ok(())) => true,
        // The run folder of the run's own unique name was already there, under
        // a prefix or in the shared FTP/SFTP base: it is not this run's, so
        // nothing is written to it, and nothing is removed or purged (Onda on
        // #1745). The base and any folder this run made stay: they hold it.
        Some(Err((_, ProviderError::AlreadyExists(_), _))) => {
            stopper.abort();
            let mut message = format!(
                "the benchmark folder {test_root} already existed on the server, so this run neither used nor removed it; run the benchmark again"
            );
            if !created_by_run.is_empty() {
                message.push(' ');
                message.push_str(&collision_folders_note(&created_by_run));
            }
            let _ = bounded(provider.disconnect()).await;
            return Err(message);
        }
        // A connection failure, a provider timeout or a changed destination,
        // unlike the benchmark's own timeout below: no removal is sent on
        // this session, the folders that may exist are named.
        Some(Err((failed, e, sent_mkdir))) if benchmark_transport_error(&e) => {
            stopper.abort();
            let mut may_remain = created_by_run.clone();
            // Without a prefix the base is the run's own folder; with one,
            // a base that is not in `created_by_run` was there before.
            if opts.test_root_prefix.is_none() && !may_remain.contains(&bench_base) {
                may_remain.push(bench_base.clone());
            }
            // Only a mkdir sent can have made the run folder, not its check.
            if sent_mkdir && failed == test_root && !may_remain.contains(&failed) {
                may_remain.push(failed.clone());
            }
            let _ = bounded(provider.disconnect()).await;
            return Err(setup_transport_stop(&failed, &e, &may_remain));
        }
        // Stopped before the run began: nothing to measure, nothing made.
        None if !timed_out.load(Ordering::SeqCst) => false,
        None => {
            stopper.abort();
            // The folders made before the server stopped answering go too.
            // Whether the run folder exists is unknown: a base that holds it
            // lists something and stays, and is said.
            let mut message = format!(
                "benchmark timed out after {}s creating its scratch folder; the server did not answer",
                profile_timeout_secs
            );
            // Without a prefix the base is handled, and said, by the removal
            // below.
            if let Some(dir) = unanswered_mkdir
                .as_ref()
                .filter(|d| !(opts.test_root_prefix.is_none() && **d == bench_base))
            {
                message.push(' ');
                message.push_str(&unanswered_mkdir_note(dir));
            }
            remove_folders_before_run(
                &mut provider,
                opts.test_root_prefix
                    .is_none()
                    .then_some(bench_base.as_str()),
                &created_by_run,
                &mut message,
                observer,
            )
            .await;
            let _ = bounded(provider.disconnect()).await;
            return Err(message);
        }
        Some(Err((_, e, _))) => {
            stopper.abort();
            // The folders this run made before the refusal go too (#368,
            // FileLu left one).
            let mut message = scratch_dir_error(&test_root, initial_path, &e);
            remove_folders_before_run(
                &mut provider,
                (opts.test_root_prefix.is_none() && !flat).then_some(bench_base.as_str()),
                &created_by_run,
                &mut message,
                observer,
            )
            .await;
            let _ = bounded(provider.disconnect()).await;
            return Err(message);
        }
    };
    // The run folder's identity is read as soon as the folder is there, so
    // the cleanup removes and purges that folder and not one another client
    // put at its path during the run (CodeRabbit on #1745). A run that
    // cannot read it, or is stopped while it reads it, writes nothing and
    // removes nothing by path: the folder at that path could be another
    // client's by the time a cleanup came, so it is named instead.
    // A stop (Ctrl+C or the profile timeout) while the identity is read ends
    // the run as a stopped run, with its exit status, writing and removing
    // nothing (CodeRabbit on #1745); a capture that fails stops it as an
    // error.
    let mut identity_stop: Option<String> = None;
    let mut scratch_created = scratch_created;
    let mut run_identity = if scratch_created && !provider.purges_live_path() {
        let read = until_stopped(&stop, setup_identity(&mut provider, &test_root)).await;
        match read {
            Some(Ok(identity)) => Some(Ok(identity)),
            unread => {
                let mut may_remain = created_by_run.clone();
                if opts.test_root_prefix.is_none() && !may_remain.contains(&bench_base) {
                    may_remain.push(bench_base.clone());
                }
                if !may_remain.contains(&test_root) {
                    may_remain.push(test_root.clone());
                }
                match unread {
                    Some(Err(reason)) => {
                        stopper.abort();
                        let _ = bounded(provider.disconnect()).await;
                        return Err(unread_identity_stop(
                            &test_root,
                            Some(reason.as_str()),
                            &may_remain,
                        ));
                    }
                    _ => {
                        identity_stop = Some(unread_identity_stop(&test_root, None, &may_remain));
                        scratch_created = false;
                        None
                    }
                }
            }
        }
    } else {
        None
    };
    // Whether the cleanup below removes the run folder by an identity: a
    // folder at its path after that removal is then another one.
    let removed_by_identity = matches!(run_identity, Some(Ok(Some(_))));

    let total_start = Instant::now();
    let mut results: Vec<BenchmarkResult> = Vec::new();
    let mut total_bytes_transferred: u64 = 0;
    let mut total_runs: u32 = 0;
    let mut errors: Vec<String> = identity_stop.iter().cloned().collect();
    // What cleanup leaves by design (a trash this login cannot empty): told
    // as a note, not as an error.
    let mut trash_notes: Vec<String> = Vec::new();
    let mut early_abort = false;
    let mut stopped = stop.is_cancelled();
    let mut fatal_failures: u32 = 0;
    let mut latency_done = false;

    // The time it took to open the session, measured by the caller.
    if let Some(ms) = opts.connect_ms {
        results.push(probe_result(
            &protocol,
            anonymize_extra,
            &report_id,
            "connect",
            &[ms],
        ));
    }

    'outer: for &size in &cfg.sizes_bytes {
        if stop.is_cancelled() {
            stopped = true;
            early_abort = true;
            break;
        }

        let local_payload = match NamedTempFile::new() {
            Ok(f) => f,
            Err(e) => {
                errors.push(format!("cannot create local temp: {}", e));
                early_abort = true;
                break;
            }
        };
        if let Err(e) = crate::speed_payload::write_random(local_payload.path(), size) {
            errors.push(e);
            early_abort = true;
            break;
        }

        let local_download = match NamedTempFile::new() {
            Ok(f) => f,
            Err(e) => {
                errors.push(format!("cannot create download temp: {}", e));
                early_abort = true;
                break;
            }
        };

        let remote_path = crate::speed_payload::name(&format!("{}/payload-{}", test_root, size));

        observer.event(BenchmarkEvent::Payload { size });

        let mut upload_durations_ms: Vec<f64> = Vec::new();
        let mut download_durations_ms: Vec<f64> = Vec::new();
        let mut upload_throughput_mbps: Vec<f64> = Vec::new();
        let mut download_throughput_mbps: Vec<f64> = Vec::new();
        let upload_transient = 0u32;
        let mut upload_fatal = 0u32;
        let mut download_transient = 0u32;
        let mut download_fatal = 0u32;
        let mut upload_raw: Vec<BenchmarkRawRun> = Vec::new();
        let mut download_raw: Vec<BenchmarkRawRun> = Vec::new();
        let mut upload_failed = false;

        let total_iters = cfg.warmup_runs + cfg.runs_per_size;
        let needs_upload = cfg.operations.contains(&"upload");
        let needs_download = cfg.operations.contains(&"download");

        'runs: for iter in 0..total_iters {
            let is_warmup = iter < cfg.warmup_runs;

            if needs_upload {
                // Progress indication (issue #368 #2): show the current phase
                // and run so a long per-profile benchmark is not a blind wait.
                observer.event(BenchmarkEvent::Run {
                    operation: "upload",
                    size,
                    run: iter + 1,
                    total: total_iters,
                    warmup: is_warmup,
                });
                if stop.is_cancelled() {
                    stopped = true;
                    early_abort = true;
                    break 'runs;
                }
                // Strict providers (4shared, several WebDAV servers) reject
                // overwrite-on-PUT: between successive runs of the same size
                // we delete the previous payload best-effort. Errors are
                // ignored on the first iteration (file does not exist yet)
                // and on transient deletes (the upload itself will reveal
                // any real failure).
                if opts.pre_delete && iter > 0 {
                    let _ = until_stopped(&stop, provider.delete(&remote_path)).await;
                }

                let start = Instant::now();
                let local_payload_path = local_payload.path().to_string_lossy().to_string();
                let (returned, upload_result) = timed_transfer(
                    provider,
                    TransferDirection::Upload,
                    "upload",
                    &remote_path,
                    &local_payload_path,
                    size,
                    is_warmup,
                    &opts,
                    &stop,
                    observer,
                )
                .await;
                provider = returned;
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                match upload_result {
                    Ok(()) => {
                        if !is_warmup {
                            upload_durations_ms.push(elapsed_ms);
                            let rate = mbps(size, elapsed_ms);
                            upload_throughput_mbps.push(rate);
                            upload_raw.push(BenchmarkRawRun {
                                duration_ms: elapsed_ms as u64,
                                bytes: size,
                                throughput_mbps: Some(rate),
                            });
                            total_bytes_transferred += size;
                            total_runs += 1;
                        }
                    }
                    // A transfer the stop cut short is not a failure of the
                    // provider: it is not counted, and the runs of this size
                    // measured before it are still reported.
                    Err(_) if stop.is_cancelled() => {
                        stopped = true;
                        early_abort = true;
                        break 'runs;
                    }
                    Err(e) => {
                        upload_fatal += 1;
                        errors.push(format!("upload of {} failed: {}", format_size(size), e));
                        upload_failed = true;
                        early_abort = true;
                        break 'runs;
                    }
                }
            }

            if needs_download {
                // Progress indication (issue #368 #2): mirror the upload phase.
                observer.event(BenchmarkEvent::Run {
                    operation: "download",
                    size,
                    run: iter + 1,
                    total: total_iters,
                    warmup: is_warmup,
                });
                if stop.is_cancelled() {
                    stopped = true;
                    early_abort = true;
                    break 'runs;
                }
                wait_until_upload_readable(&mut provider, &remote_path, &stop, observer).await;
                let start = Instant::now();
                let local_download_path = local_download.path().to_string_lossy().to_string();
                let (returned, dl_result) = timed_transfer(
                    provider,
                    TransferDirection::Download,
                    "download",
                    &remote_path,
                    &local_download_path,
                    size,
                    is_warmup,
                    &opts,
                    &stop,
                    observer,
                )
                .await;
                provider = returned;
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                match dl_result {
                    Ok(()) => {
                        if !is_warmup {
                            download_durations_ms.push(elapsed_ms);
                            let rate = mbps(size, elapsed_ms);
                            download_throughput_mbps.push(rate);
                            download_raw.push(BenchmarkRawRun {
                                duration_ms: elapsed_ms as u64,
                                bytes: size,
                                throughput_mbps: Some(rate),
                            });
                            total_bytes_transferred += size;
                            total_runs += 1;
                        }
                    }
                    Err(_) if stop.is_cancelled() => {
                        stopped = true;
                        early_abort = true;
                        break 'runs;
                    }
                    Err(e) => {
                        if !is_warmup {
                            download_fatal += 1;
                        } else {
                            download_transient += 1;
                        }
                        errors.push(format!("download of {} failed: {}", format_size(size), e));
                    }
                }
            }
        }

        let (provider_hint_str, provider_hash_str) =
            benchmark_provider_hint(&protocol, anonymize_extra, &report_id);

        if needs_upload && !upload_durations_ms.is_empty() {
            results.push(BenchmarkResult {
                protocol: protocol.clone(),
                provider_hint: provider_hint_str.clone(),
                provider_hash: provider_hash_str.clone(),
                operation: "upload".into(),
                payload_size_bytes: size,
                runs: upload_durations_ms.len() as u32,
                warmup_runs_discarded: cfg.warmup_runs,
                file_count: None,
                files_per_second: None,
                throughput_mbps: Some(benchmark_stats_from(&upload_throughput_mbps)),
                latency_ms: benchmark_stats_from(&upload_durations_ms),
                tls_handshake_ms: None,
                errors: BenchmarkErrors {
                    transient: upload_transient,
                    fatal: upload_fatal,
                },
                raw_runs: upload_raw,
            });
        } else if upload_fatal > 0 {
            results.push(failed_result(
                &protocol,
                anonymize_extra,
                &report_id,
                "upload",
                size,
                cfg.warmup_runs,
                BenchmarkErrors {
                    transient: upload_transient,
                    fatal: upload_fatal,
                },
            ));
        }
        if needs_download && !download_durations_ms.is_empty() {
            results.push(BenchmarkResult {
                protocol: protocol.clone(),
                provider_hint: provider_hint_str.clone(),
                provider_hash: provider_hash_str.clone(),
                operation: "download".into(),
                payload_size_bytes: size,
                runs: download_durations_ms.len() as u32,
                warmup_runs_discarded: cfg.warmup_runs,
                file_count: None,
                files_per_second: None,
                throughput_mbps: Some(benchmark_stats_from(&download_throughput_mbps)),
                latency_ms: benchmark_stats_from(&download_durations_ms),
                tls_handshake_ms: None,
                errors: BenchmarkErrors {
                    transient: download_transient,
                    fatal: download_fatal,
                },
                raw_runs: download_raw,
            });
        } else if download_fatal > 0 {
            results.push(failed_result(
                &protocol,
                anonymize_extra,
                &report_id,
                "download",
                size,
                cfg.warmup_runs,
                BenchmarkErrors {
                    transient: download_transient,
                    fatal: download_fatal,
                },
            ));
        }
        fatal_failures += upload_fatal + download_fatal;

        // A stop keeps the runs of this size measured above and ends here:
        // the remaining probes would be measured after the user said stop.
        // A failed upload ends the sweep too: there is no payload to probe.
        if stopped || upload_failed {
            break 'outer;
        }

        // Latency probe, once per run, on the payload this size uploaded: a
        // metadata round trip is what a sync of many small changes waits on,
        // and what the signal bars show.
        if !latency_done && cfg.operations.contains(&"latency") && !upload_durations_ms.is_empty() {
            latency_done = true;
            observer.event(BenchmarkEvent::LatencyProbe {
                samples: BENCHMARK_LATENCY_SAMPLES,
            });
            // One untimed request first: it may open a connection or warm a
            // cache, which a sync pays once and not on every request.
            let _ = until_stopped(&stop, provider.stat(&remote_path)).await;
            let mut round_trips: Vec<f64> = Vec::new();
            for _ in 0..BENCHMARK_LATENCY_SAMPLES {
                let start = Instant::now();
                match until_stopped(&stop, provider.stat(&remote_path)).await {
                    None => {
                        stopped = true;
                        early_abort = true;
                        break;
                    }
                    Some(Ok(_)) => round_trips.push(start.elapsed().as_secs_f64() * 1000.0),
                    Some(Err(e)) => {
                        errors.push(format!("latency probe failed: {}", e));
                        break;
                    }
                }
            }
            if !round_trips.is_empty() {
                total_runs += round_trips.len() as u32;
                results.push(probe_result(
                    &protocol,
                    anonymize_extra,
                    &report_id,
                    "latency",
                    &round_trips,
                ));
            }
            if stopped {
                break 'outer;
            }
        }

        // list / stat / delete are measured once per size since they do not
        // benefit from multiple runs in the same way as throughput tests.
        for operation in ["list", "stat", "delete"] {
            if !cfg.operations.contains(&operation) {
                continue;
            }
            let start = Instant::now();
            let outcome = match operation {
                "list" => until_stopped(&stop, provider.list(&test_root))
                    .await
                    .map(|r| r.map(|_| ())),
                "stat" => until_stopped(&stop, provider.stat(&remote_path))
                    .await
                    .map(|r| r.map(|_| ())),
                _ => until_stopped(&stop, provider.delete(&remote_path)).await,
            };
            match outcome {
                None => {
                    stopped = true;
                    early_abort = true;
                    break 'outer;
                }
                Some(Ok(())) => {
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    results.push(probe_result(
                        &protocol,
                        anonymize_extra,
                        &report_id,
                        operation,
                        &[ms],
                    ));
                    total_runs += 1;
                }
                Some(Err(e)) => errors.push(format!("{} failed: {}", operation, e)),
            }
        }
    }

    // Many-small-files axis (separate from the size sweep above): only run when
    // requested and when the size sweep did not already abort on a
    // fatal/connection error or a stop.
    if let Some(mf) = opts.many_files {
        if !early_abort && !stop.is_cancelled() && scratch_created {
            let outcome = run_many_files_workload(
                &mut provider,
                mf,
                &test_root,
                &protocol,
                anonymize_extra,
                &report_id,
                &stop,
                observer,
            )
            .await;
            total_bytes_transferred += outcome.bytes_transferred;
            total_runs += outcome.runs;
            fatal_failures += outcome.fatal;
            results.extend(outcome.results);
            errors.extend(outcome.errors);
            trash_notes.extend(outcome.notes);
            if outcome.stopped {
                stopped = true;
                early_abort = true;
            }
        }
    }

    // The measurement is over: the stop signal no longer applies to cleanup,
    // which has its own bound per step.
    stopper.abort();
    let timed_out = timed_out.load(Ordering::SeqCst);
    let cancelled = stopped && !timed_out;
    if timed_out {
        early_abort = true;
        errors.push(format!(
            "benchmark hit profile-timeout cap ({}s), aborting",
            profile_timeout_secs
        ));
    } else if cancelled {
        errors.push(CANCELLED_NOTE.to_string());
    }

    // Final cleanup: remove the test root recursively. Best-effort; any
    // residual is logged as an error but does not invalidate the run. It runs
    // after a stop too: a stopped run leaves nothing behind.
    let rmdir_ok = if scratch_created {
        match remove_and_purge(
            &mut provider,
            &test_root,
            run_identity.take(),
            &mut errors,
            &mut trash_notes,
            observer,
        )
        .await
        {
            Some(Ok(())) => true,
            // A backend that cannot bind the removal to the folder the run
            // made (a WebDAV folder DELETE takes no precondition) leaves it
            // by design: a note, not a failed cleanup.
            Some(Err(ProviderError::NotSupported(why))) => {
                trash_notes.push(format!("{test_root} was left in place: {why}"));
                false
            }
            Some(Err(e)) => {
                errors.push(format!(
                    "cleanup of {} returned error (manual review may be needed): {}",
                    test_root, e
                ));
                false
            }
            None => {
                errors.push(format!(
                    "cleanup of {} did not finish within {} s (manual review may be needed)",
                    test_root,
                    CLEANUP_STEP_TIMEOUT.as_secs()
                ));
                false
            }
        }
    } else {
        false
    };
    // A transfer the stop cut short can still complete on the server after
    // the removal above, and several servers (Koofr) create the folders of an
    // upload's path: the run folder came back, empty, after a Ctrl+C. Look
    // once more after the request has had time to settle.
    if rmdir_ok && stopped {
        tokio::time::sleep(Duration::from_secs(3)).await;
        // Only a confirmed absence closes the cleanup: a check that failed or
        // did not finish proves nothing, and the report says so (L2B-06).
        match bounded(provider.exists(&test_root)).await {
            Some(Ok(false)) => {}
            // The run's own folder went by its identity: a folder at the
            // path now cannot be told to be the run's, and on a backend
            // that records identities an upload cut short does not bring
            // the folder back (its parent went with it), so it stays
            // (CodeRabbit on #1745).
            // A folder at the path again. Its contents are not known to be
            // the run's: a recursive removal by path would take them (Onda
            // on #1745, `theirs.bin`). Where the run removed its own folder
            // by its identity, the new one is not known to be the run's at
            // all and stays, named. Otherwise it stays too, named, empty or
            // not: an empty folder at the path does not prove who made it,
            // so no server gets a removal of it (Onda on #1745).
            Some(Ok(true)) if removed_by_identity => errors.push(format!(
                "after the stop a folder was at {} again; the run removed its own folder by its identity, so this one is not known to be the run's and was left alone: remove it only if it holds nothing but the benchmark's files",
                test_root
            )),
            Some(Ok(true)) => match bounded(provider.list(&test_root)).await {
                // An empty listing does not say who made the folder
                // (CodeRabbit and Onda on #1745): it stays, named.
                Some(Ok(entries)) if entries.is_empty() => errors.push(format!(
                    "after the stop an empty folder was at {} again; the benchmark cannot tell it to be the run's, so it was left alone: remove it if you do not need it",
                    test_root
                )),
                Some(Ok(_)) => errors.push(format!(
                    "after the stop a folder was at {} again and it holds files the run cannot tell to be its own, so it was left alone: remove it only if it holds nothing but the benchmark's files",
                    test_root
                )),
                Some(Err(e)) => errors.push(format!(
                    "after the stop a folder was at {} again and listing it failed ({}), so it was left alone (manual review may be needed)",
                    test_root, e
                )),
                None => errors.push(format!(
                    "after the stop a folder was at {} again and listing it did not finish within {} s, so it was left alone (manual review may be needed)",
                    test_root,
                    CLEANUP_STEP_TIMEOUT.as_secs()
                )),
            },
            Some(Err(e)) => errors.push(format!(
                "cleanup of {} after the stop could not be verified: looking for it again failed: {} (manual review may be needed)",
                test_root, e
            )),
            None => errors.push(format!(
                "cleanup of {} after the stop could not be verified: looking for it again did not finish within {} s (manual review may be needed)",
                test_root,
                CLEANUP_STEP_TIMEOUT.as_secs()
            )),
        }
    }

    if identity_stop.is_some() {
        // Stopped while the run folder's identity was read: nothing is
        // removed, and the folders that may remain are named in the stop
        // message.
    } else if flat {
        // The run's own folder was the only one it made besides missing
        // start folders, which go (or stay and are named) once it is gone.
        // While it stays, so do they, and they are named too (CodeRabbit on
        // #1745).
        if rmdir_ok {
            remove_created_folders(
                &mut provider,
                &created_by_run,
                &mut errors,
                &mut trash_notes,
                observer,
            )
            .await;
        } else if !created_by_run.is_empty() {
            trash_notes.push(start_folders_held_note(&created_by_run));
        }
    } else if opts.test_root_prefix.is_none() {
        // Remove the shared `aeroftp-bench` base dir too (issue #368: the
        // reporter had to delete it by hand on Google Drive, MEGA and
        // kDrive). Here `bench_base` is always OUR `aeroftp-bench` folder, so
        // it is safe to remove when empty, whether this run created it or a
        // previous one did: that is exactly why it accumulated empty on
        // Drive/kDrive/MEGA before. Emptiness-guarded so a folder that
        // unexpectedly still holds data (soft-delete lag) is left in place
        // and reported, never force-deleted.
        let base_gone = remove_empty_folder(
            &mut provider,
            &bench_base,
            true,
            &mut errors,
            &mut trash_notes,
            observer,
        )
        .await;
        // The missing start folders this run created to hold the base, named
        // when the base stays and they stay with it.
        if base_gone {
            remove_created_folders(
                &mut provider,
                &created_by_run,
                &mut errors,
                &mut trash_notes,
                observer,
            )
            .await;
        } else if !created_by_run.is_empty() {
            trash_notes.push(start_folders_held_note(&created_by_run));
        }
    } else {
        // The prefix folders this run created: a folder the user already
        // had is not in the list.
        remove_created_folders(
            &mut provider,
            &created_by_run,
            &mut errors,
            &mut trash_notes,
            observer,
        )
        .await;
    }
    // The shared base is handled, and said, by its removal above.
    if let Some(dir) = unanswered_mkdir
        .as_ref()
        .filter(|d| flat || opts.test_root_prefix.is_some() || **d != bench_base)
    {
        errors.push(format!("note: {}", unanswered_mkdir_note(dir)));
    }
    let mut notes: Vec<String> = provider
        .measurement_note()
        .map(|note| vec![note.to_string()])
        .unwrap_or_default();
    // A measurement note marks a local bridge; the trash notes after it do not.
    let bridge_note = !notes.is_empty();
    notes.extend(start_folder_note);
    notes.extend(trash_notes);
    let _ = bounded(provider.disconnect()).await;

    // Close the IP fairness check (issue #368 #1): if the public IP changed
    // since the start, flag the run as not comparable.
    if let Some(start_ip) = &start_public_ip {
        if let Some(end_ip) = benchmark_public_ip().await {
            if &end_ip != start_ip {
                errors.push(BENCHMARK_IP_CHANGED_WARNING.to_string());
            }
        }
    }

    // Yandex region hint (issue #368 #3): Yandex Disk endpoints are unreachable
    // from some countries and VPN exit nodes and the request hangs until the
    // timeout. If any error references a Yandex host, or a Yandex run timed
    // out, add a one-line hint so the user understands the failure is
    // region/VPN related, not an AeroFTP bug.
    if errors.iter().any(|e| e.to_lowercase().contains("yandex"))
        || (timed_out && opts.service.to_lowercase().contains("yandex"))
    {
        errors.push(
            "hint: Yandex Disk is unreachable from some countries and VPN exit nodes; if it hangs or fails to connect, switch your VPN region and re-run".to_string(),
        );
    }

    let total_duration_ms = total_start.elapsed().as_millis() as u64;

    let environment = BenchmarkEnvironment {
        // ASN/country lookup is server-side responsibility (Phase 2): the
        // aggregator fills these from the submitter's network at submission
        // time, so a run never records them, publish consent or not.
        asn_bucket: None,
        country_bucket: None,
        tod_bucket: benchmark_tod_bucket().into(),
        os_family: super::benchmark_os_family(),
        os_arch: std::env::consts::ARCH.into(),
        cpu_class: super::benchmark_cpu_class(),
    };

    // A round trip that ends on this machine measures the bridge: MEGAcmd
    // (its own local server), a Filen Desktop preset (the note says so), or
    // any profile aimed at a loopback host.
    // A round trip that ends on this machine measures the bridge (MEGAcmd,
    // a Filen Desktop preset, a loopback host). AeroFTP's own MEGA and Proton
    // clients keep the account tree in memory and answer `stat` from it, so
    // theirs is a lookup in this process (measured: 0.002 to 0.04 ms).
    let (_, local_bridge, metadata_cached) = benchmark_endpoint_kind(
        client,
        provider_access_label,
        opts.local_endpoint,
        bridge_note,
    );
    let signal = benchmark_signal_from(&results, local_bridge, metadata_cached);

    let mut private_paths: Vec<(String, &'static str)> = vec![
        (test_root.clone(), "<run-folder>"),
        (bench_base.clone(), "<bench-folder>"),
        (initial_path.to_string(), "<start-path>"),
    ];
    if let Some(prefix) = opts.test_root_prefix.as_deref() {
        private_paths.push((prefix.to_string(), "<bench-folder>"));
    }
    private_paths.extend(created_by_run.iter().map(|d| (d.clone(), "<bench-folder>")));

    let report = BenchmarkReport {
        schema_version: 1,
        report_id,
        generated_at: benchmark_rounded_hour_utc(),
        cli: BenchmarkCliMeta {
            version: env!("CARGO_PKG_VERSION").to_string(),
            build_target: std::env::var("TARGET")
                .unwrap_or_else(|_| std::env::consts::ARCH.to_string()),
            rustc: option_env!("RUSTC_VERSION")
                .unwrap_or("unknown")
                .to_string(),
        },
        level: opts.level,
        access,
        service: opts.service.clone(),
        // Set by the compare sweep for a fan-out run; a standalone run has no mode.
        mode: None,
        environment,
        consent: BenchmarkConsent {
            publish: opts.consent_publish,
            anonymize_extra,
        },
        results,
        summary: BenchmarkSummary {
            total_runs,
            total_bytes_transferred,
            total_duration_ms,
            errors,
        },
        notes,
        signal,
        private_paths,
    };

    Ok(BenchmarkOutcome {
        report,
        early_abort,
        cancelled,
        timed_out,
        failed: fatal_failures > 0,
    })
}

/// Whether the concrete client is AeroFTP's own Proton Drive client.
#[cfg(feature = "proton-native")]
fn proton_native(concrete: &dyn std::any::Any) -> bool {
    concrete.is::<crate::providers::proton_native::provider::ProtonNativeProvider>()
}

#[cfg(not(feature = "proton-native"))]
fn proton_native(_concrete: &dyn std::any::Any) -> bool {
    false
}

/// Why the run could not start: the scratch folder, where it was created
/// (a relative one lands in the profile's start folder) and the provider's
/// answer, so a report names the folder that refused (#368, Ehud's OneDrive).
pub(super) fn scratch_dir_error(
    test_root: &str,
    start_folder: &str,
    error: &ProviderError,
) -> String {
    // As given: a start folder `team ` is not `team`. Only an empty one is
    // the root the session starts in.
    let start = if start_folder.is_empty() {
        "/"
    } else {
        start_folder
    };
    let place = if test_root.starts_with('/') {
        String::new()
    } else {
        format!(" in the profile's start folder '{start}'")
    };
    format!(
        "benchmark cannot create its scratch folder '{test_root}'{place}: {error}. The provider refused to create a folder there; check that the start folder exists and is writable, or point the run at a writable folder with --test-root-prefix."
    )
}

/// Purge `path` from the provider's trash after a soft delete, and say so.
/// The identity the backend records for the folder at `dir` before its
/// removal (a Drive folder id), `None` where it records none; `Err` names why
/// it could not be read.
async fn capture_identity(
    provider: &mut Box<dyn StorageProvider>,
    dir: &str,
) -> Result<Option<String>, String> {
    match bounded(provider.capture_dir_trash_identities(&[dir.to_string()])).await {
        Some(mut captured) if captured.len() == 1 => match captured.pop() {
            Some(Ok(identity)) => Ok(identity),
            Some(Err(e)) => Err(e.to_string()),
            None => Err("no identity was returned".into()),
        },
        Some(captured) => Err(format!(
            "{} identities were returned for one folder",
            captured.len()
        )),
        None => Err(format!(
            "the capture did not finish within {} s",
            CLEANUP_STEP_TIMEOUT.as_secs()
        )),
    }
}

/// The identity of the run folder `dir`, read right after the run made it.
/// `Ok(None)` only from a backend that records no identity: one that does
/// answers `None` for a folder it does not find, which a run cannot tell
/// from a folder another client puts at the path later, so that is an `Err`
/// naming why (CodeRabbit on #1745).
async fn setup_identity(
    provider: &mut Box<dyn StorageProvider>,
    dir: &str,
) -> Result<Option<String>, String> {
    match capture_identity(provider, dir).await? {
        None if provider.records_dir_identities() => {
            Err("the folder was not found right after the run made it".to_string())
        }
        identity => Ok(identity),
    }
}

/// Why a run stopped after it made its folder `test_root` and before it
/// wrote anything: its identity could not be read (`reason`), or the run was
/// stopped while it was read (`None`). The folders that may remain are named,
/// none was removed.
fn unread_identity_stop(test_root: &str, reason: Option<&str>, may_remain: &[String]) -> String {
    let why = match reason {
        Some(reason) => {
            format!("the identity of its scratch folder {test_root} could not be read ({reason})")
        }
        None => {
            format!("it was stopped while it read the identity of its scratch folder {test_root}")
        }
    };
    format!(
        "benchmark stopped before writing anything: {why}, so it cannot tell that folder from one another client may put at its path and removed nothing; these folders may remain: {}. Remove them only if they hold nothing but the benchmark's files",
        may_remain.join(", ")
    )
}

/// Purge the run's own folder `path` from the trash after its removal: only
/// the item `identity` names where the backend recorded one before the
/// removal, so a file or an older folder of its name in the trash is never
/// taken; no purge at all when that identity could not be read.
async fn purge_from_trash(
    provider: &mut Box<dyn StorageProvider>,
    path: &str,
    identity: Option<String>,
    errors: &mut Vec<String>,
    notes: &mut Vec<String>,
    observer: &dyn BenchmarkObserver,
) {
    // A provider that keeps a trash it cannot purge (pCloud through OAuth,
    // Koofr): the folder stays there by design, which is a note, not a
    // failed purge (#368, Ehud).
    if let Some(reason) = provider.trash_left_unpurged() {
        notes.push(trash_kept_note(path, reason));
        return;
    }
    match bounded(provider.delete_permanent_dir_with_identity(path, identity.as_deref())).await {
        Some(outcome) => {
            if note_trash_purge(path, outcome, errors, notes) {
                observer.event(BenchmarkEvent::TrashPurged { path });
            }
        }
        None => errors.push(format!(
            "trash purge of {} did not finish within {} s, check the provider's trash",
            path,
            CLEANUP_STEP_TIMEOUT.as_secs()
        )),
    }
}

/// The note for a folder whose removal found the path no longer holding the
/// folder the run recorded: whatever is there now is someone else's.
fn replaced_folder_note(dir: &str) -> String {
    format!(
        "the folder the benchmark made at {dir} was no longer there when it came to remove it; whatever is at that path now was left alone"
    )
}

/// Remove the folder `path` with everything in it, and purge it from the
/// trash where the client can. A recursive delete on consumer clouds (Google
/// Drive, Dropbox, OneDrive, Box, MEGA, Yandex, FileLu, Internxt, kDrive,
/// Zoho, pCloud, Jottacloud, OpenDrive) is a soft delete, so the folder is
/// purged after it, or quotas fill up across repeated runs. A client whose
/// purge works on a live path (Proton's CLI) is asked to remove and purge in
/// one step instead: after a plain delete its purge finds nothing, and the
/// folder stayed in the trash without a word. `None` when the removal did not
/// finish within the cleanup bound; purge outcomes go to `errors`. The
/// identity `captured` when the run made the folder is the one removed and
/// purged; without one it is read now.
pub(super) async fn remove_and_purge(
    provider: &mut Box<dyn StorageProvider>,
    path: &str,
    captured: Option<Result<Option<String>, String>>,
    errors: &mut Vec<String>,
    notes: &mut Vec<String>,
    observer: &dyn BenchmarkObserver,
) -> Option<Result<(), ProviderError>> {
    let live = provider.purges_live_path();
    let mut live_purge_failed = false;
    if live {
        match bounded(provider.delete_permanent_dir_with_identity(path, None)).await {
            Some(Ok(true)) => {
                observer.event(BenchmarkEvent::TrashPurged { path });
                return Some(Ok(()));
            }
            // Nothing at that path any more: nothing to remove.
            Some(Ok(false)) => return Some(Ok(())),
            // The purge failed: remove it plainly, so the folder at least
            // leaves the drive, and say where it went.
            Some(Err(e)) => {
                live_purge_failed = true;
                errors.push(format!(
                    "trash purge of {} failed, check the provider's trash: {}",
                    path, e
                ));
            }
            None => return None,
        }
    }
    let identity = if live {
        None
    } else {
        let read = match captured {
            Some(captured) => captured,
            None => capture_identity(provider, path).await,
        };
        // Without its identity the folder cannot be told from one another
        // client put at the path, so it is not removed by path (CodeRabbit
        // CLI on #1745).
        match read {
            Ok(identity) => identity,
            Err(reason) => {
                return Some(Err(ProviderError::Other(format!(
                    "its identity could not be read ({reason}), so the benchmark cannot tell it is still the folder it made and did not remove it; remove it only if it holds nothing but the benchmark's files"
                ))));
            }
        }
    };
    // The folder captured is the one removed: a folder another client put
    // at the path after the capture is left alone (CodeRabbit on #1745).
    let removed = match &identity {
        Some(id) => {
            let removed =
                bounded(provider.rmdir_with_identity(path, true, Some(id.as_str()))).await;
            if matches!(removed, Some(Err(ProviderError::NotFound(_)))) {
                notes.push(replaced_folder_note(path));
            }
            removed
        }
        None => bounded(provider.rmdir_recursive(path)).await,
    };
    // A live purge can fail after it moved the folder to the trash: then the
    // path is gone, which the purge error above already reports.
    if live_purge_failed && matches!(removed, Some(Err(ProviderError::NotFound(_)))) {
        return Some(Ok(()));
    }
    if !live && matches!(removed, Some(Ok(()))) {
        purge_from_trash(provider, path, identity, errors, notes, observer).await;
    }
    removed
}

/// Remove the folder `dir`, which must be empty, and purge it from the trash
/// where that is safe. `true` when it is gone.
///
/// Only the scratch folder of the run is removed with its content
/// ([`remove_and_purge`]). The base and the folders the run made above it go
/// through the provider's non-recursive `rmdir`, whose own guards refuse a
/// folder that holds anything, what an encrypted overlay hides included, and
/// never through a recursive delete or a purge of the live path. The trashed
/// folder is purged only by the identity captured before the delete, or, for
/// a folder named by the benchmark itself (`owned_name`), by its path. A
/// folder that still holds something, or whose removal cannot be confirmed,
/// is left in place and said.
pub(super) async fn remove_empty_folder(
    provider: &mut Box<dyn StorageProvider>,
    dir: &str,
    owned_name: bool,
    errors: &mut Vec<String>,
    notes: &mut Vec<String>,
    observer: &dyn BenchmarkObserver,
) -> bool {
    let empty = match bounded(provider.list(dir)).await {
        Some(Ok(entries)) => entries.is_empty(),
        // A folder that is not there (a base both creations failed to make)
        // is gone already, once the server confirms it.
        Some(Err(_)) if matches!(bounded(provider.exists(dir)).await, Some(Ok(false))) => {
            return true;
        }
        // If we cannot confirm emptiness, leave the folder in place rather
        // than risk deleting non-benchmark data.
        _ => false,
    };
    if !empty {
        errors.push(format!(
            "note: scratch folder '{}' left in place (not empty after cleanup)",
            dir
        ));
        return false;
    }
    // `Err` is a capture that failed, timed out or answered for another
    // number of paths: it must not pass for a provider with no identity.
    let identity = capture_identity(provider, dir).await;
    let removal = match &identity {
        Ok(Some(id)) => provider.rmdir_with_identity(dir, false, Some(id.as_str())),
        _ => provider.rmdir(dir),
    };
    match bounded(removal).await {
        Some(Ok(())) => {}
        Some(Err(ProviderError::NotFound(_))) => {
            if matches!(identity, Ok(Some(_))) {
                notes.push(replaced_folder_note(dir));
            }
            return true;
        }
        Some(Err(ProviderError::DirectoryNotEmpty(_))) => {
            errors.push(format!(
                "note: scratch folder '{}' left in place (not empty after cleanup)",
                dir
            ));
            return false;
        }
        _ => {
            errors.push(format!(
                "note: empty scratch folder '{}' could not be removed automatically; delete it manually",
                dir
            ));
            return false;
        }
    }
    if let Some(reason) = provider.trash_left_unpurged() {
        notes.push(trash_kept_note(dir, reason));
        return true;
    }
    let outcome = match identity {
        Ok(Some(id)) => bounded(provider.delete_permanent_dir_with_identity(dir, Some(&id))).await,
        Ok(None) if owned_name && !provider.purges_live_path() => {
            bounded(provider.delete_permanent_dir_with_identity(dir, None)).await
        }
        // No identity to tell this folder from another of the same name in
        // the trash: a purge by path could take the wrong one.
        Ok(None) => {
            notes.push(format!(
                "{} was removed; where the provider keeps a trash it stays there, since the run purges only a folder it can tell apart from others of the same name",
                dir
            ));
            return true;
        }
        Err(reason) => {
            errors.push(format!(
                "trash purge of {} skipped, check the provider's trash: its identity could not be captured: {}",
                dir, reason
            ));
            return true;
        }
    };
    match outcome {
        Some(outcome) => {
            if note_trash_purge(dir, outcome, errors, notes) {
                observer.event(BenchmarkEvent::TrashPurged { path: dir });
            }
        }
        None => errors.push(format!(
            "trash purge of {} did not finish within {} s, check the provider's trash",
            dir,
            CLEANUP_STEP_TIMEOUT.as_secs()
        )),
    }
    true
}

/// Remove what a run made before it gave up without running: its `base`
/// (the `aeroftp-bench` folder, `None` under `--test-root-prefix`) first,
/// then the folders it `created` above, deepest first, each only when empty.
/// What stays, and why, is appended to `message`.
async fn remove_folders_before_run(
    provider: &mut Box<dyn StorageProvider>,
    base: Option<&str>,
    created: &[String],
    message: &mut String,
    observer: &dyn BenchmarkObserver,
) {
    let (mut left, mut kept) = (Vec::new(), Vec::new());
    match base {
        // The shared base may predate this run and the run never started in
        // it, so it goes only where the server itself refuses a folder that
        // is not empty; elsewhere it stays, and the folders above it too
        // (CodeRabbit on #1745).
        Some(base) if provider.rmdir_is_final_and_empty_only() => {
            if remove_empty_folder(provider, base, true, &mut left, &mut kept, observer).await {
                remove_created_folders(provider, created, &mut left, &mut kept, observer).await;
            } else if !created.is_empty() {
                kept.push(created_folders_held_note(created, base));
            }
        }
        Some(base) => {
            kept.push(kept_base_note(base));
            if !created.is_empty() {
                kept.push(start_folders_left_note(created));
            }
        }
        None => remove_created_folders(provider, created, &mut left, &mut kept, observer).await,
    }
    for line in left.iter().chain(&kept) {
        message.push(' ');
        message.push_str(line);
    }
}

/// Remove the folders this run `created` (missing start folders, or folders
/// of an explicit prefix), deepest first, each only when empty, on a backend
/// whose `rmdir` the server itself refuses for a folder that holds anything
/// and that keeps no trash; the first one still holding something stops the
/// walk up. Elsewhere they stay and are named in `notes`: a removal that
/// lists and then deletes could take a file another client wrote there after
/// the listing, and a trashed folder could not be told apart from another of
/// its name (CodeRabbit on #1745).
async fn remove_created_folders(
    provider: &mut Box<dyn StorageProvider>,
    created: &[String],
    errors: &mut Vec<String>,
    notes: &mut Vec<String>,
    observer: &dyn BenchmarkObserver,
) {
    if created.is_empty() {
        return;
    }
    if !provider.rmdir_is_final_and_empty_only() {
        notes.push(start_folders_left_note(created));
        return;
    }
    for (at, dir) in created.iter().enumerate().rev() {
        if !remove_empty_folder(provider, dir, false, errors, notes, observer).await {
            // The folders above it hold it, so they stay too, named.
            if at > 0 {
                notes.push(created_folders_held_note(&created[..at], dir));
            }
            break;
        }
    }
}

/// The sentence for a mkdir the stop cut off before the server answered.
fn unanswered_mkdir_note(dir: &str) -> String {
    format!(
        "the request creating '{dir}' was cut off before the server answered, so that folder may exist: check it, and remove it only if it is empty and this benchmark made it"
    )
}

/// The note for the benchmark folder a run that stopped before it began
/// leaves alone: whether it is there depends on a request whose outcome the
/// run may not know.
fn kept_base_note(base: &str) -> String {
    format!(
        "the benchmark folder {base} may have been left on the server: the benchmark cannot confirm that this provider removes a folder only while it is empty, so it does not remove it; check it, and remove it only if it is empty"
    )
}

/// The note for start folders the run created and does not remove.
/// The note for the folders a run created to hold a run folder that turned out
/// to be there already: they hold that folder, so they stay.
fn collision_folders_note(created: &[String]) -> String {
    let (what, them) = if created.len() == 1 {
        ("this folder created by the run stays", "it")
    } else {
        ("these folders created by the run stay", "them")
    };
    format!(
        "{what} on the server, since the folder found already there is in {them}: {}",
        created.join(", ")
    )
}

/// The note for the start folders a run created when the folder it made in
/// them stays (its removal failed or found it not empty): they stay with it.
fn start_folders_held_note(created: &[String]) -> String {
    let (what, them) = if created.len() == 1 {
        ("this folder created by the run stays", "it")
    } else {
        ("these folders created by the run stay", "them")
    };
    format!(
        "{what} on the server: {}. The benchmark folder in {them} could not be removed, see the warnings; once that folder is gone, remove {them} if nothing else is in {them}",
        created.join(", ")
    )
}

/// The note for the folders a run created above `held_by`, a folder it could
/// not remove: they hold it, so the walk up stops there and they stay.
fn created_folders_held_note(created: &[String], held_by: &str) -> String {
    let (what, them) = if created.len() == 1 {
        ("this folder created by the run stays", "it")
    } else {
        ("these folders created by the run stay", "them")
    };
    format!(
        "{what} on the server: {}. {held_by} in {them} could not be removed, see the warnings; once it is gone, remove {them} if nothing else is in {them}",
        created.join(", ")
    )
}

fn start_folders_left_note(created: &[String]) -> String {
    let (what, them) = if created.len() == 1 {
        ("this folder created by the run stays", "it")
    } else {
        ("these folders created by the run stay", "them")
    };
    format!(
        "{what} on the server: {}. The benchmark cannot confirm that this provider removes a folder only while it is empty, because it may keep a trash or list before it deletes; remove {them} if you do not need {them}",
        created.join(", ")
    )
}

/// Whether a folder is already at `path`, the run's unique folder, before
/// the run creates it. `exists` alone misses a folder of an object store,
/// where it is a HEAD of the key without its trailing slash (Azure Blob,
/// S3): the folder shows in its parent's listing instead, from its marker
/// or from what it holds. Only a confirmed presence counts; a check that
/// fails is no answer. A folder made between this check and the mkdir is
/// not seen: the path holds the run's random report id, so only a client
/// that knows that id could make it. A check that failed on the connection,
/// a provider timeout or a changed destination is returned with the path it
/// asked about: nothing says where a mkdir would land then.
async fn folder_already_at(
    provider: &mut Box<dyn StorageProvider>,
    path: &str,
) -> Result<bool, (String, ProviderError)> {
    match provider.exists(path).await {
        Ok(true) => return Ok(true),
        Err(e) if benchmark_transport_error(&e) => return Err((path.to_string(), e)),
        _ => {}
    }
    let (parent, name) = match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some(split) => split,
        None => (".", path),
    };
    match provider.list(parent).await {
        Ok(entries) => Ok(entries.iter().any(|e| e.name == name)),
        Err(e) if benchmark_transport_error(&e) => Err((parent.to_string(), e)),
        Err(_) => Ok(false),
    }
}

/// Create the run's base folder, unless it is the root, then `test_root` in
/// it. The base may exist from an earlier run; the answer is the one for
/// `test_root`. A folder already at `test_root`, which the run's unique name
/// makes another client's, is `AlreadyExists` also where the provider answers
/// a mkdir of an existing folder with success (Azure Blob). `pending` holds
/// the path of the mkdir sent and not yet answered, so a stop that cuts it
/// off can name it (`base_owned`: the base is the run's own, not a prefix
/// the user configured). An error names the path it is about and whether a
/// mkdir of that path was sent, which alone can have made it.
async fn mkdir_scratch(
    provider: &mut Box<dyn StorageProvider>,
    bench_base: &str,
    test_root: &str,
    base_owned: bool,
    pending: &mut Option<String>,
) -> Result<(), (String, ProviderError, bool)> {
    // A refused base is answered by the run folder's own mkdir; a transport
    // error is not, and stops here with the path it failed on.
    if bench_base != "/" {
        if base_owned {
            *pending = Some(bench_base.to_string());
        }
        let made = provider.mkdir(bench_base).await;
        *pending = None;
        if let Err(e) = made {
            if benchmark_transport_error(&e) {
                return Err((bench_base.to_string(), e, true));
            }
        }
    }
    // Only a confirmed presence refuses it; a check that failed on the
    // connection stops here, before the mkdir, and any other failed check
    // leaves the answer to the mkdir.
    match folder_already_at(provider, test_root).await {
        Ok(true) => {
            return Err((
                test_root.to_string(),
                ProviderError::AlreadyExists(test_root.to_string()),
                false,
            ))
        }
        Err((at, e)) => return Err((at, e, false)),
        Ok(false) => {}
    }
    *pending = Some(test_root.to_string());
    let made = provider.mkdir(test_root).await;
    *pending = None;
    made.map_err(|e| (test_root.to_string(), e, true))
}

/// The error for a setup stopped by a connection failure, a provider timeout
/// or a changed destination. No request follows on that session, not even a
/// removal, so the folders the run may have made are named instead: only
/// folders that were absent before the run, never one of the user's.
fn setup_transport_stop(failed: &str, error: &ProviderError, may_remain: &[String]) -> String {
    let mut message = format!(
        "benchmark cannot create its base folder: the request on '{failed}' failed ({error}) and its result could not be confirmed. Nothing else was attempted, not even a cleanup"
    );
    if !may_remain.is_empty() {
        message.push_str(&format!(
            "; these folders may have been created by this run: {}. Check them after reconnecting and remove only empty folders you can confirm this benchmark created",
            may_remain.join(", ")
        ));
    }
    if matches!(error, ProviderError::TargetChanged) {
        message.push_str(
            "; the destination changed during the run, so check that the profile still points where you expect before running it again.",
        );
    } else {
        message.push_str("; run it again once the server answers.");
    }
    message
}

/// Whether a refused mkdir can mean "the parent is missing": a not-found
/// answer (Koofr's API) or an invalid path (WebDAV's 409, normalized). Only
/// then are the folders above the base checked and created.
fn benchmark_parent_missing_error(error: &ProviderError) -> bool {
    matches!(
        error,
        ProviderError::NotFound(_) | ProviderError::InvalidPath(_)
    )
}

/// Whether a refused mkdir is a connection failure or a changed
/// destination rather than an answer about the folder.
fn benchmark_transport_error(error: &ProviderError) -> bool {
    matches!(
        error,
        ProviderError::ConnectionFailed(_)
            | ProviderError::ConnectionLost(_)
            | ProviderError::NetworkError(_)
            | ProviderError::Timeout
            | ProviderError::NotConnected
            | ProviderError::TargetChanged
    )
}

/// Accumulated output of the many-small-files workload, merged back into the
/// main benchmark report by the caller.
struct ManyFilesOutcome {
    results: Vec<BenchmarkResult>,
    bytes_transferred: u64,
    runs: u32,
    errors: Vec<String>,
    /// What the run left by design, as the trash a client cannot empty.
    notes: Vec<String>,
    /// Files of a batch that failed.
    fatal: u32,
    stopped: bool,
}

/// Files per second of a batch, from the time spent in the provider calls
/// alone: preparing each file's content and waiting for a written-back upload
/// to become readable are not part of what the batch measures.
fn files_per_second(per_file_ms: &[f64]) -> f64 {
    let secs = per_file_ms.iter().sum::<f64>() / 1000.0;
    per_file_ms.len() as f64 / secs.max(1e-6)
}

/// Build a single batch-operation result for the many-small-files axis.
/// `per_file_ms` carries the per-file latency distribution (its p50 is the
/// median per-file time); `files_per_second` is the headline rate over the
/// whole batch.
#[allow(clippy::too_many_arguments)]
pub(super) fn many_files_result(
    protocol: &str,
    anonymize_extra: bool,
    report_id: &str,
    operation: &str,
    payload_size_bytes: u64,
    files: u32,
    files_per_second: f64,
    per_file_ms: &[f64],
    throughput_mbps: Option<&[f64]>,
    fatal: u32,
) -> BenchmarkResult {
    let (hint, hash) = benchmark_provider_hint(protocol, anonymize_extra, report_id);
    let raw_runs = per_file_ms
        .iter()
        .map(|ms| BenchmarkRawRun {
            duration_ms: *ms as u64,
            bytes: payload_size_bytes,
            throughput_mbps: None,
        })
        .collect();
    BenchmarkResult {
        protocol: protocol.to_string(),
        provider_hint: hint,
        provider_hash: hash,
        operation: operation.to_string(),
        payload_size_bytes,
        // `runs` is the number of timed measurements (one list-dir call vs. one
        // per file for the batch ops); `file_count` is how many files the op
        // touched (the N entries listed, the N files uploaded, etc.).
        runs: per_file_ms.len() as u32,
        warmup_runs_discarded: 0,
        file_count: Some(files),
        files_per_second: Some(files_per_second),
        throughput_mbps: throughput_mbps.map(benchmark_stats_from),
        latency_ms: benchmark_stats_from(per_file_ms),
        tls_handshake_ms: None,
        errors: BenchmarkErrors {
            transient: 0,
            fatal,
        },
        raw_runs,
    }
}

/// Run the many-small-files axis: create N files of a fixed small size and
/// measure upload-all / list-dir / stat-all / download-all / delete-all,
/// reporting files/sec and per-file latency. This is the workload where
/// per-file overhead (handshake, signing, metadata round-trips) dominates and
/// S3 typically beats WebDAV/FTP.
///
/// Unlike the single-file size sweep (which goes through the transfer DAG to
/// mirror a real transfer), these ops call the provider directly so the numbers
/// isolate the protocol's raw per-file cost, the dimension being compared.
///
/// A stop ends the upload, stat and download loops after the current file;
/// delete-all still runs over every file that landed, each call bounded, so
/// the scratch tree is left empty for the final cleanup.
#[allow(clippy::too_many_arguments)]
async fn run_many_files_workload(
    provider: &mut Box<dyn StorageProvider>,
    mf: ManyFilesConfig,
    test_root: &str,
    protocol: &str,
    anonymize_extra: bool,
    report_id: &str,
    stop: &CancellationToken,
    observer: &dyn BenchmarkObserver,
) -> ManyFilesOutcome {
    let mut out = ManyFilesOutcome {
        results: Vec::new(),
        bytes_transferred: 0,
        runs: 0,
        errors: Vec::new(),
        notes: Vec::new(),
        fatal: 0,
        stopped: false,
    };

    let many_dir = format!("{}/manyfiles", test_root);
    match until_stopped(stop, provider.mkdir(&many_dir)).await {
        None => {
            out.stopped = true;
            return out;
        }
        Some(Ok(())) | Some(Err(ProviderError::AlreadyExists(_))) => {}
        Some(Err(e)) => {
            out.errors.push(format!(
                "many-files: cannot create scratch dir '{}': {}",
                many_dir, e
            ));
            return out;
        }
    }

    let size = mf.file_size_bytes;
    let run_id = report_id.get(..8).unwrap_or(report_id);
    let remote_name =
        |i: u32| crate::speed_payload::name(&format!("{}/f{:06}-{}", many_dir, i, run_id));

    observer.event(BenchmarkEvent::ManyFiles {
        file_count: mf.file_count,
        file_size: size,
    });

    // ── upload-all ──────────────────────────────────────────────────
    let local_up = match NamedTempFile::new() {
        Ok(f) => f,
        Err(e) => {
            out.errors
                .push(format!("many-files: cannot create local temp: {}", e));
            return out;
        }
    };
    let local_up_path = local_up.path().to_string_lossy().to_string();
    let mut up_ms: Vec<f64> = Vec::new();
    let mut up_mbps: Vec<f64> = Vec::new();
    let mut up_fatal = 0u32;
    let mut uploaded = 0u32;
    observer.event(BenchmarkEvent::BatchStarted {
        operation: "upload-all",
        total: mf.file_count as u64,
    });
    for i in 0..mf.file_count {
        if stop.is_cancelled() {
            out.stopped = true;
            break;
        }
        // Fresh random content per file (untimed) so content-dedup backends
        // cannot short-circuit the upload and inflate files/sec.
        if let Err(e) = crate::speed_payload::write_random(local_up.path(), size) {
            out.errors.push(format!("many-files: {}", e));
            break;
        }
        let remote = remote_name(i);
        let start = Instant::now();
        match until_stopped(stop, provider.upload(&local_up_path, &remote, None)).await {
            None => {
                out.stopped = true;
                break;
            }
            Some(Ok(())) => {
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                up_ms.push(ms);
                up_mbps.push(mbps(size, ms));
                uploaded += 1;
                out.bytes_transferred += size;
                out.runs += 1;
                observer.event(BenchmarkEvent::BatchItem {
                    operation: "upload-all",
                });
            }
            Some(Err(e)) => {
                up_fatal += 1;
                out.errors
                    .push(format!("many-files: upload of file {} failed: {}", i, e));
                break;
            }
        }
    }
    observer.event(BenchmarkEvent::BatchFinished {
        operation: "upload-all",
    });
    out.fatal += up_fatal;
    if uploaded > 0 || up_fatal > 0 {
        out.results.push(many_files_result(
            protocol,
            anonymize_extra,
            report_id,
            "upload-all",
            size,
            uploaded,
            if uploaded > 0 {
                files_per_second(&up_ms)
            } else {
                0.0
            },
            &up_ms,
            (uploaded > 0).then_some(up_mbps.as_slice()),
            up_fatal,
        ));
    }
    if uploaded == 0 {
        // Nothing landed remotely: the remaining ops have no payload to act on.
        return out;
    }

    // ── list-dir (one call, returns N entries) ──────────────────────
    if !out.stopped {
        let list_start = Instant::now();
        match until_stopped(stop, provider.list(&many_dir)).await {
            None => out.stopped = true,
            Some(Ok(entries)) => {
                let ms = list_start.elapsed().as_secs_f64() * 1000.0;
                let listed = entries.iter().filter(|e| !e.is_dir).count() as u32;
                let fps = listed as f64 / (ms / 1000.0).max(1e-6);
                out.results.push(many_files_result(
                    protocol,
                    anonymize_extra,
                    report_id,
                    "list-dir",
                    0,
                    listed,
                    fps,
                    &[ms],
                    None,
                    0,
                ));
                out.runs += 1;
            }
            Some(Err(e)) => out
                .errors
                .push(format!("many-files: list-dir failed: {}", e)),
        }
    }

    // ── stat-all ────────────────────────────────────────────────────
    let mut stat_ms: Vec<f64> = Vec::new();
    let mut stat_fatal = 0u32;
    for i in 0..uploaded {
        if out.stopped || stop.is_cancelled() {
            out.stopped = true;
            break;
        }
        let start = Instant::now();
        match until_stopped(stop, provider.stat(&remote_name(i))).await {
            None => {
                out.stopped = true;
                break;
            }
            Some(Ok(_)) => stat_ms.push(start.elapsed().as_secs_f64() * 1000.0),
            Some(Err(e)) => {
                stat_fatal += 1;
                out.errors
                    .push(format!("many-files: stat of file {} failed: {}", i, e));
            }
        }
    }
    out.fatal += stat_fatal;
    if !stat_ms.is_empty() {
        out.results.push(many_files_result(
            protocol,
            anonymize_extra,
            report_id,
            "stat-all",
            0,
            stat_ms.len() as u32,
            files_per_second(&stat_ms),
            &stat_ms,
            None,
            stat_fatal,
        ));
        out.runs += stat_ms.len() as u32;
    }

    // ── download-all ────────────────────────────────────────────────
    let local_dn = if out.stopped {
        None
    } else {
        match NamedTempFile::new() {
            Ok(f) => Some(f),
            Err(e) => {
                out.errors
                    .push(format!("many-files: cannot create download temp: {}", e));
                None
            }
        }
    };
    if let Some(local_dn) = local_dn {
        let local_dn_path = local_dn.path().to_string_lossy().to_string();
        let mut dn_ms: Vec<f64> = Vec::new();
        let mut dn_mbps: Vec<f64> = Vec::new();
        let mut dn_fatal = 0u32;
        observer.event(BenchmarkEvent::BatchStarted {
            operation: "download-all",
            total: uploaded as u64,
        });
        for i in 0..uploaded {
            if stop.is_cancelled() {
                out.stopped = true;
                break;
            }
            wait_until_upload_readable(provider, &remote_name(i), stop, observer).await;
            let start = Instant::now();
            match until_stopped(
                stop,
                provider.download(&remote_name(i), &local_dn_path, None),
            )
            .await
            {
                None => {
                    out.stopped = true;
                    break;
                }
                Some(Ok(())) => {
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    dn_ms.push(ms);
                    dn_mbps.push(mbps(size, ms));
                    out.bytes_transferred += size;
                    out.runs += 1;
                    observer.event(BenchmarkEvent::BatchItem {
                        operation: "download-all",
                    });
                }
                Some(Err(e)) => {
                    dn_fatal += 1;
                    out.errors
                        .push(format!("many-files: download of file {} failed: {}", i, e));
                }
            }
        }
        observer.event(BenchmarkEvent::BatchFinished {
            operation: "download-all",
        });
        out.fatal += dn_fatal;
        if !dn_ms.is_empty() {
            out.results.push(many_files_result(
                protocol,
                anonymize_extra,
                report_id,
                "download-all",
                size,
                dn_ms.len() as u32,
                files_per_second(&dn_ms),
                &dn_ms,
                Some(&dn_mbps),
                dn_fatal,
            ));
        }
    }

    // Capture stable identities in one provider batch, outside every measured
    // phase. `Ok(None)` is a provider with no per-file identity and still
    // purges by path. An `Err` is a failed capture: it must not become that
    // path-only purge, which on Nextcloud can delete another generation.
    let live_paths: Vec<String> = (0..uploaded).map(&remote_name).collect();
    let mut identities = match bounded(provider.capture_trash_identities(&live_paths)).await {
        Some(captured) if captured.len() == uploaded as usize => captured,
        Some(captured) => {
            out.errors.push(format!(
                "many-files: identity capture returned {} results for {} files",
                captured.len(),
                uploaded
            ));
            Vec::new()
        }
        None => {
            out.errors
                .push("many-files: identity capture exceeded its cleanup bound".into());
            Vec::new()
        }
    };
    identities.resize_with(uploaded as usize, || {
        Err(ProviderError::Other("identity was not captured".into()))
    });
    let mut identities: Vec<Result<Option<String>, String>> = identities
        .into_iter()
        .enumerate()
        .map(|(i, captured)| match captured {
            Ok(identity) => Ok(identity),
            Err(error) => {
                let message = error.to_string();
                out.errors.push(format!(
                    "many-files: identity capture of file {i} failed: {message}"
                ));
                Err(message)
            }
        })
        .collect();

    // ── delete-all (also clears the scratch files) ──────────────────
    // Runs after a stop too, each call bounded: it is the cleanup of what
    // landed, and the final recursive removal is the fallback.
    let mut del_ms: Vec<f64> = Vec::new();
    let mut del_fatal = 0u32;
    let mut deleted: Vec<u32> = Vec::new();
    for i in 0..uploaded {
        let start = Instant::now();
        match bounded(provider.delete(&remote_name(i))).await {
            Some(Ok(())) => {
                del_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                deleted.push(i);
            }
            Some(Err(e)) => {
                del_fatal += 1;
                out.errors
                    .push(format!("many-files: delete of file {} failed: {}", i, e));
            }
            None => {
                out.errors.push(format!(
                    "many-files: delete of file {} did not finish within {} s",
                    i,
                    CLEANUP_STEP_TIMEOUT.as_secs()
                ));
                break;
            }
        }
    }
    if !del_ms.is_empty() {
        out.results.push(many_files_result(
            protocol,
            anonymize_extra,
            report_id,
            "delete-all",
            0,
            del_ms.len() as u32,
            files_per_second(&del_ms),
            &del_ms,
            None,
            del_fatal,
        ));
        out.runs += del_ms.len() as u32;
    }

    // The purge costs about what a delete does: as long as delete-all took,
    // plus one step bound for a slow start.
    let budget =
        CLEANUP_STEP_TIMEOUT + Duration::from_secs_f64(del_ms.iter().sum::<f64>() / 1000.0);
    purge_deleted_files_with_identities(
        provider,
        &deleted,
        &remote_name,
        &mut identities,
        stop,
        budget,
        &mut out.errors,
        &mut out.notes,
    )
    .await;

    out
}

/// After the measured delete-all pass, purge from the trash each file it
/// deleted: on a soft-delete provider every one is a separate trash item, up
/// to 5 GiB per run, and purging the run folder later does not take them.
/// The purge stays outside the timing, so delete-all keeps measuring plain
/// deletes. `Ok(Some)` purges that identity. `Ok(None)` keeps the path-only
/// purge. `Err` skips the purge for that file and counts it as not purged:
/// a failed capture must not fall through to a path match. The folder
/// cleanup remains the fallback. Anything not verifiably purged is counted
/// in the report.
///
/// The whole pass ends at `budget` and at `stop`, a cancel or the profile
/// timeout: a server that stops answering must not hold the report one
/// cleanup bound per file. What was not purged is counted in the report.
#[allow(clippy::too_many_arguments)]
pub(super) async fn purge_deleted_files_with_identities(
    provider: &mut Box<dyn StorageProvider>,
    deleted: &[u32],
    remote_name: &(dyn Fn(u32) -> String + Sync),
    identities: &mut [Result<Option<String>, String>],
    stop: &CancellationToken,
    budget: Duration,
    errors: &mut Vec<String>,
    notes: &mut Vec<String>,
) {
    if deleted.is_empty() {
        return;
    }
    if let Some(reason) = provider.trash_left_unpurged() {
        notes.push(format!(
            "the {} files the many-files workload deleted went to the provider's trash and stay there: {}",
            deleted.len(),
            reason
        ));
        return;
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut failed = 0usize;
    let mut first_error: Option<String> = None;
    let mut not_purged: Option<(usize, String)> = None;
    for (n, &i) in deleted.iter().enumerate() {
        let left = deleted.len() - n;
        if stop.is_cancelled() {
            not_purged = Some((left, "the run was stopped".into()));
            break;
        }
        let path = remote_name(i);
        let identity = match identities.get(i as usize) {
            Some(Ok(identity)) => identity.as_deref(),
            Some(Err(reason)) => {
                failed += 1;
                first_error.get_or_insert_with(|| reason.clone());
                continue;
            }
            None => {
                failed += 1;
                first_error.get_or_insert_with(|| "identity was not captured".into());
                continue;
            }
        };
        let purge = until_stopped(
            stop,
            provider.delete_permanent_with_identity(&path, identity),
        );
        match tokio::time::timeout_at(deadline, purge).await {
            Ok(Some(Ok(true))) => {}
            Ok(Some(Ok(false))) if provider.purges_live_path() => {
                failed += 1;
                first_error.get_or_insert_with(|| {
                    "the live-path client found no captured identity to purge".into()
                });
            }
            Ok(Some(Ok(false))) => {}
            // The client cannot purge here by design: every file would
            // answer the same, and that is a note, not a failure.
            Ok(Some(Err(ProviderError::NotSupported(why)))) if failed == 0 => {
                notes.push(format!(
                    "the {} files the many-files workload deleted went to the provider's trash and stay there: {}",
                    deleted.len(),
                    why
                ));
                return;
            }
            Ok(Some(Err(e))) => {
                failed += 1;
                first_error.get_or_insert_with(|| e.to_string());
            }
            Ok(None) => {
                not_purged = Some((left, "the run was stopped".into()));
                break;
            }
            Err(_) => {
                not_purged = Some((
                    left,
                    format!(
                        "the purge took longer than its {} s limit",
                        budget.as_secs()
                    ),
                ));
                break;
            }
        }
    }
    if let Some(first) = first_error {
        errors.push(format!(
            "trash purge of {} of the {} files the many-files workload deleted failed, check the provider's trash: {}",
            failed,
            deleted.len(),
            first
        ));
    }
    if let Some((left, why)) = not_purged {
        errors.push(format!(
            "{} of the {} files the many-files workload deleted were not purged and stay in the provider's trash: {}",
            left,
            deleted.len(),
            why
        ));
    }
}
