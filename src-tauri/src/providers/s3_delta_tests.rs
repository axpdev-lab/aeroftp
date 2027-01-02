//! Adapter/DAG doors exercised over a local HTTP server, never a live account.
use super::*;
use crate::delta_sync_rsync::{try_delta_transfer, DeltaStop, SyncDirection};
use tokio::io::AsyncReadExt;

const SIZE: u64 = 201 * 1024 * 1024;
const GRID: u64 = 8 * 1024 * 1024;

async fn hash_part_call_guard() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

#[derive(Clone, Default)]
struct Fault {
    head_status: Option<u16>,
    copy_status: Option<u16>,
    copy_code: Option<&'static str>,
    complete_code: Option<&'static str>,
    /// The status of the answer that carries `complete_code`, 200 by default.
    complete_status: Option<u16>,
    stale: bool,
    archived: bool,
    /// Append to the local file while the first plain PUT is in flight, so
    /// the source changes after the plan was built and after the buffer the
    /// client is sending was read.
    mutate_local_on_first_put: bool,
    /// Park the first plain PUT and announce it, so a test can drop the whole
    /// transfer future while a part is genuinely in flight.
    hold_first_put: bool,
    /// Let the object be read. No delta may do that, so a GET is an error
    /// unless the mock is the source of a copy.
    readable: bool,
    /// Write the completed object, then fail the HTTP response.
    lose_complete_response: bool,
    /// A gateway answers Complete with 504, and the object is not replaced.
    late_complete: bool,
    /// Park the first Complete before the object is assembled. Cleared on
    /// use, same as `hold_first_put`, so only that first Complete waits.
    hold_first_complete: bool,
    /// When set, every Complete response uses this ETag instead of `"v{n}"`.
    fixed_complete_etag: Option<&'static str>,
}
#[derive(Default)]
struct Seen {
    wire: AtomicU64,
    creates: AtomicU64,
    completes: AtomicU64,
    aborts: AtomicU64,
    heads: AtomicU64,
    gets: AtomicU64,
    copy_headers: std::sync::Mutex<Vec<String>>,
    mtimes: std::sync::Mutex<Vec<String>>,
    fault: std::sync::Mutex<Fault>,
    /// Signalled once the first parked PUT has reached the server.
    put_started: tokio::sync::Notify,
    /// Signalled once the first parked Complete has reached the server,
    /// before that Complete assembles the object.
    complete_started: tokio::sync::Notify,
    /// Releases a Complete parked by `hold_first_complete`.
    complete_release: tokio::sync::Notify,
}
struct Mock {
    provider: S3Provider,
    dir: tempfile::TempDir,
    seen: Arc<Seen>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn xml_error(status: u16, code: &str) -> axum::response::Response {
    axum::response::Response::builder()
        .status(status)
        .header("retry-after", "0")
        .body(axum::body::Body::from(format!(
            "<Error><Code>{code}</Code><Message>mock failure</Message></Error>"
        )))
        .unwrap()
}

async fn mock() -> Mock {
    let dir = tempfile::tempdir().unwrap();
    let remote_dir = dir.path().to_path_buf();
    let seen = Arc::new(Seen::default());
    let state = seen.clone();
    let app = axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
        let root = remote_dir.clone(); let state = state.clone();
        async move {
            let method = req.method().clone();
            let query = req.uri().query().unwrap_or("").to_string();
            let headers = req.headers().clone();
            let fault = state.fault.lock().unwrap().clone();
            let param = |name:&str| query.split('&').find_map(|p|p.strip_prefix(&format!("{name}="))).unwrap_or("").to_owned();
            let uid = param("uploadId");
            let part = param("partNumber");
            let remote = root.join("remote.bin");
            let current_etag = format!("\"v{}\"",state.completes.load(Ordering::SeqCst));
            if method == Method::HEAD {
                state.heads.fetch_add(1,Ordering::SeqCst);
                if let Some(status) = fault.head_status { return xml_error(status,"AccessDenied"); }
                let Ok(meta) = tokio::fs::metadata(&remote).await else { return xml_error(404,"NoSuchKey"); };
                let mut response = axum::response::Response::builder().header("content-length",meta.len()).header("etag",if fault.stale {"\"theirs\""} else {&current_etag});
                if fault.archived { response = response.header("x-amz-storage-class","DEEP_ARCHIVE"); }
                return response.body(axum::body::Body::empty()).unwrap();
            }
            if method == Method::GET && fault.readable {
                let object = tokio::fs::File::open(&remote).await.unwrap();
                let size = object.metadata().await.unwrap().len();
                let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(object));
                return axum::response::Response::builder().header("content-length",size).header("etag",&current_etag).body(body).unwrap();
            }
            if method == Method::GET { state.gets.fetch_add(1,Ordering::SeqCst); return xml_error(400,"ForbiddenBaselineRead"); }
            if method == Method::POST && query.starts_with("uploads") {
                let id = state.creates.fetch_add(1,Ordering::SeqCst)+1;
                state.mtimes.lock().unwrap().push(headers.get("x-amz-meta-mtime").and_then(|h|h.to_str().ok()).unwrap_or("").to_owned());
                return axum::response::Response::new(axum::body::Body::from(format!("<InitiateMultipartUploadResult><UploadId>u{id}</UploadId></InitiateMultipartUploadResult>")));
            }
            if method == Method::DELETE { state.aborts.fetch_add(1,Ordering::SeqCst); return axum::response::Response::new(axum::body::Body::empty()); }
            let part_path = root.join(format!("{uid}-{part}.part"));
            if method == Method::PUT && headers.contains_key("x-amz-copy-source") {
                let guard = headers.get("x-amz-copy-source-if-match").and_then(|h|h.to_str().ok()).unwrap_or("").to_string();
                state.copy_headers.lock().unwrap().push(guard.clone());
                if let Some(status) = fault.copy_status { return xml_error(status,fault.copy_code.unwrap_or("InternalError")); }
                if guard != current_etag { return xml_error(412,"PreconditionFailed"); }
                let range = headers.get("x-amz-copy-source-range").unwrap().to_str().unwrap().trim_start_matches("bytes=");
                let (start,end) = range.split_once('-').unwrap();
                let start:u64 = start.parse().unwrap(); let end:u64 = end.parse().unwrap();
                let mut source = tokio::fs::File::open(remote).await.unwrap();
                source.seek(std::io::SeekFrom::Start(start)).await.unwrap();
                let mut out = tokio::fs::File::create(part_path).await.unwrap();
                tokio::io::copy(&mut source.take(end-start+1),&mut out).await.unwrap();
                return axum::response::Response::new(axum::body::Body::from("<CopyPartResult><ETag>\"copy\"</ETag></CopyPartResult>"));
            }
            if method == Method::PUT {
                let mut out = tokio::fs::File::create(part_path).await.unwrap();
                let mut stream = req.into_body().into_data_stream();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.unwrap(); out.write_all(&chunk).await.unwrap();
                    state.wire.fetch_add(chunk.len() as u64,Ordering::SeqCst);
                }
                let hold = { let mut f = state.fault.lock().unwrap(); let h = f.hold_first_put; f.hold_first_put = false; h };
                if hold {
                    // notify_one leaves a permit if nobody is waiting yet, so the
                    // test cannot lose the race between registering and the PUT.
                    state.put_started.notify_one();
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                }
                let mutate = { let mut f = state.fault.lock().unwrap(); let m = f.mutate_local_on_first_put; f.mutate_local_on_first_put = false; m };
                if mutate {
                    let mut local = tokio::fs::OpenOptions::new().append(true).open(root.join("local.bin")).await.unwrap();
                    local.write_all(&vec![9u8;1024*1024]).await.unwrap();
                    local.flush().await.unwrap();
                }
                return axum::response::Response::builder().header("etag","\"put\"").body(axum::body::Body::empty()).unwrap();
            }
            if method == Method::POST {
                // The caller's baseline delete has already run. Park before
                // this Complete replaces the object, so another upload of the
                // same key can save its row during the wait.
                let hold = {
                    let mut live = state.fault.lock().unwrap();
                    let hold = live.hold_first_complete;
                    live.hold_first_complete = false;
                    hold
                };
                if hold {
                    let wait = state.complete_release.notified();
                    tokio::pin!(wait);
                    wait.as_mut().enable();
                    state.complete_started.notify_one();
                    wait.await;
                }
                if let Some(code) = fault.complete_code { return xml_error(fault.complete_status.unwrap_or(200),code); }
                if fault.late_complete {
                    return axum::response::Response::builder().status(504)
                        .body(axum::body::Body::from("<html>late</html>")).unwrap();
                }
                let body = axum::body::to_bytes(req.into_body(),1024*1024).await.unwrap();
                let text = String::from_utf8(body.to_vec()).unwrap();
                let next = root.join("next.bin");
                let mut out = tokio::fs::File::create(&next).await.unwrap();
                for rest in text.split("<PartNumber>").skip(1) {
                    let number = rest.split("</PartNumber>").next().unwrap();
                    let mut source = tokio::fs::File::open(root.join(format!("{uid}-{number}.part"))).await.unwrap();
                    tokio::io::copy(&mut source,&mut out).await.unwrap();
                }
                out.flush().await.unwrap(); drop(out);
                tokio::fs::rename(next,remote).await.unwrap();
                if fault.lose_complete_response {
                    return xml_error(500, "InternalError");
                }
                let version = state.completes.fetch_add(1,Ordering::SeqCst)+1;
                let body = match fault.fixed_complete_etag {
                    Some(etag) => format!(
                        "<CompleteMultipartUploadResult><ETag>{etag}</ETag></CompleteMultipartUploadResult>"
                    ),
                    None => format!(
                        "<CompleteMultipartUploadResult><ETag>\"v{version}\"</ETag></CompleteMultipartUploadResult>"
                    ),
                };
                return axum::response::Response::new(axum::body::Body::from(body));
            }
            xml_error(400,"UnexpectedRequest")
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut provider =
        super::tests::make_provider(Some(&format!("http://{}", listener.local_addr().unwrap())));
    provider.connected = true;
    provider.disable_checksum = true;
    provider.baseline_test_path = Some(dir.path().join("baseline.db"));
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Mock {
        provider,
        dir,
        seen,
        task,
    }
}

async fn file_digest(path: &std::path::Path) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut file = tokio::fs::File::open(path).await.unwrap();
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    hash.finalize().into()
}

async fn seed(mock: &mut Mock) -> PathBuf {
    let local = mock.dir.path().join("local.bin");
    std::fs::File::create(&local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    mock.provider
        .upload(local.to_str().unwrap(), "object", None)
        .await
        .unwrap();
    mock.seen.wire.store(0, Ordering::SeqCst);
    local
}

#[test]
fn pin_source_mtime_stamps_the_file_instead_of_leaving_the_clock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local.bin");
    std::fs::write(&path, b"x").unwrap();
    pin_source_mtime(&path);
}

/// The Windows CI clock moves a freshly written file's mtime between the
/// two samples the delta guard compares, and the transfer then refuses with
/// `source_changed`. Pin the stamp so both samples are this value.
fn pin_source_mtime(path: &std::path::Path) {
    let stamp = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    filetime::set_file_mtime(path, stamp).expect("pin source mtime");
    let modified = std::fs::metadata(path)
        .unwrap()
        .modified()
        .expect("modified");
    assert_eq!(
        filetime::FileTime::from_system_time(modified).unix_seconds(),
        1_700_000_000,
        "the source mtime must be the stamp this test set, not a filesystem clock sample"
    );
}

async fn seed_zero_signature(mock: &Mock) {
    let mut hash = BaselineHasher::new(SIZE).unwrap();
    let buf = vec![0u8; 1024 * 1024];
    for _ in 0..201 {
        hash.update(&buf);
    }
    mock.provider
        .baseline_store()
        .unwrap()
        .record_completed(
            mock.provider.delta_baseline_key("object"),
            hash,
            "\"v1\"".into(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn s3_adapter_middle_append_and_successive_delta_have_independent_wire_ratios() {
    let mut mock = mock().await;
    let local = seed(&mut mock).await;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&local)
        .await
        .unwrap();
    file.seek(std::io::SeekFrom::Start(10 * GRID + 123))
        .await
        .unwrap();
    file.write_all(b"edit").await.unwrap();
    // Before the stamp, as on the append leg below: a write still in flight
    // when the file is dropped could land after `pin_source_mtime`.
    file.sync_all().await.unwrap();
    drop(file);
    pin_source_mtime(&local);
    let seeded_len = std::fs::metadata(&local).unwrap().len();
    for (index, expected_wire) in [GRID, 9 * 1024 * 1024, 0].into_iter().enumerate() {
        if index == 1 {
            let mut file = tokio::fs::OpenOptions::new()
                .append(true)
                .open(&local)
                .await
                .unwrap();
            for _ in 0..9 {
                file.write_all(&vec![7u8; 1024 * 1024]).await.unwrap();
            }
            // Land the append before the transfer plans over it. Without this
            // the buffered handle stays open and the file is still growing,
            // which the source guard correctly reports as source_changed: the
            // middle edit above already drops its handle for the same reason.
            // `sync_all` and not `flush`: flush completes the write tokio has in
            // flight, `sync_all` also waits for the filesystem. The distinction
            // costs nothing here and removes one of the two candidate causes
            // below from the picture.
            file.sync_all().await.unwrap();
            drop(file);

            // The precondition this loop has always depended on, stated out
            // loud so that when it is not met the test says WHICH thing was
            // not ready instead of failing later with `source_changed`, which
            // is the guard doing its job on a file that really is still
            // growing. Two candidate causes produce that same refusal on a CI
            // runner and nowhere else: the append not having landed, and the
            // recorded modification time settling between the two reads the
            // guard compares. This assertion separates them: if it fires, it
            // was the append; if it holds and the transfer still refuses, it
            // was not.
            let landed = tokio::fs::metadata(&local).await.unwrap().len();
            assert_eq!(
                landed,
                seeded_len + 9 * 1024 * 1024,
                "the 9 MiB append had not landed before the transfer planned over it"
            );
            // The append just moved the mtime. Pin it again before the guard
            // samples it twice, or a Windows clock tick between those samples
            // is reported as source_changed.
            pin_source_mtime(&local);
        }
        mock.seen.wire.store(0, Ordering::SeqCst);
        mock.seen.copy_headers.lock().unwrap().clear();
        let result = try_delta_transfer(
            &mut mock.provider,
            SyncDirection::Upload,
            &local,
            "object",
            DeltaStop::OnDrop,
        )
        .await
        .unwrap();
        assert!(result.used_delta, "{result:?}");
        let size = std::fs::metadata(&local).unwrap().len();
        let received = mock.seen.wire.load(Ordering::SeqCst);
        assert_eq!(received, expected_wire); // independent fixture oracle
        let stats = result.stats.unwrap();
        assert_eq!(stats.bytes_sent, received);
        assert_eq!(stats.bytes_received, 0);
        assert_eq!(stats.total_size, size);
        assert!(stats.speedup.is_finite());
        let copies = mock.seen.copy_headers.lock().unwrap().clone();
        assert!(!copies.is_empty());
        assert_eq!(stats.copy_blocks, copies.len() as u64);
        assert!(copies.iter().all(|h| h == &format!("\"v{}\"", index + 1)));
        assert_eq!(
            file_digest(&local).await,
            file_digest(&mock.dir.path().join("remote.bin")).await
        );
        assert!(mock
            .seen
            .mtimes
            .lock()
            .unwrap()
            .iter()
            .all(|s| !s.is_empty()));
        println!(
            "S3 adapter door {index}: received={received} local={size} wire_ratio={:.8}",
            received as f64 / size as f64
        );
    }
    assert_eq!(mock.seen.gets.load(Ordering::SeqCst), 0);
}

/// The end of a delta gets no usable answer: the object may be made, so the
/// upload is left alone, and a copy between profiles is not sent again.
#[tokio::test]
async fn s3_adapter_an_unconfirmed_delta_stays_unconfirmed_between_profiles() {
    let mut mock = mock().await;
    let local = seed(&mut mock).await;
    seed_zero_signature(&mock).await;
    mock.seen.fault.lock().unwrap().late_complete = true;
    let creates = mock.seen.creates.load(Ordering::SeqCst);
    let aborts = mock.seen.aborts.load(Ordering::SeqCst);
    let result = try_delta_transfer(
        &mut mock.provider,
        SyncDirection::Upload,
        &local,
        "object",
        DeltaStop::OnDrop,
    )
    .await
    .unwrap();
    assert_eq!(
        mock.seen.creates.load(Ordering::SeqCst),
        creates + 1,
        "setup: no delta was sent: {result:?}"
    );
    let refused = result.hard_error.expect("an unconfirmed end is hard");
    let error = crate::cross_profile_transfer::delta_refusal(&refused);
    assert!(
        crate::providers::was_applied(&error),
        "{refused} -> {error}"
    );
    assert_eq!(mock.seen.aborts.load(Ordering::SeqCst), aborts);
}

#[tokio::test]
async fn s3_adapter_http_failures_fallback_except_auth_and_never_poison_412_capability() {
    let mut mock = mock().await;
    let local = seed(&mut mock).await;
    let cases = [
        (
            Fault {
                copy_status: Some(412),
                copy_code: Some("PreconditionFailed"),
                ..Fault::default()
            },
            false,
            "etag_mismatch",
        ),
        (
            Fault {
                copy_status: Some(412),
                copy_code: Some("PreconditionFailed"),
                ..Fault::default()
            },
            false,
            "etag_mismatch",
        ),
        (
            Fault {
                copy_status: Some(500),
                copy_code: Some("InternalError"),
                ..Fault::default()
            },
            false,
            "s3_delta_failed",
        ),
        (
            Fault {
                copy_status: Some(403),
                copy_code: Some("AccessDenied"),
                ..Fault::default()
            },
            true,
            "",
        ),
        (
            Fault {
                head_status: Some(403),
                ..Fault::default()
            },
            true,
            "",
        ),
        (
            Fault {
                complete_code: Some("InternalError"),
                ..Fault::default()
            },
            false,
            "s3_delta_failed",
        ),
        (
            Fault {
                complete_code: Some("AccessDenied"),
                ..Fault::default()
            },
            true,
            "",
        ),
        (
            Fault {
                copy_status: Some(400),
                copy_code: Some("XNotImplemented"),
                ..Fault::default()
            },
            false,
            "backend_rejected_range_copy",
        ),
    ];
    for (fault, hard, reason) in cases {
        seed_zero_signature(&mock).await;
        let head_failed = fault.head_status.is_some();
        *mock.seen.fault.lock().unwrap() = fault;
        let before = mock.seen.creates.load(Ordering::SeqCst);
        let aborts = mock.seen.aborts.load(Ordering::SeqCst);
        let result = try_delta_transfer(
            &mut mock.provider,
            SyncDirection::Upload,
            &local,
            "object",
            DeltaStop::OnDrop,
        )
        .await
        .unwrap();
        assert!(!result.used_delta);
        assert_eq!(result.hard_error.is_some(), hard, "{result:?}");
        if !hard {
            assert_eq!(result.fallback_reason.as_deref(), Some(reason));
        }
        assert_eq!(
            mock.seen.creates.load(Ordering::SeqCst),
            before + u64::from(!head_failed)
        );
        assert_eq!(
            mock.seen.aborts.load(Ordering::SeqCst),
            aborts + u64::from(!head_failed)
        );
        assert_eq!(mock.seen.completes.load(Ordering::SeqCst), 1);
        // The end was refused: a copy between profiles may be tried again.
        if let Some(refused) = result.hard_error {
            let error = crate::cross_profile_transfer::delta_refusal(&refused);
            assert!(!crate::providers::was_applied(&error), "{error}");
        }
    }
    *mock.seen.fault.lock().unwrap() = Fault::default();
    let heads = mock.seen.heads.load(Ordering::SeqCst);
    let creates = mock.seen.creates.load(Ordering::SeqCst);
    let result = try_delta_transfer(
        &mut mock.provider,
        SyncDirection::Upload,
        &local,
        "other-file",
        DeltaStop::OnDrop,
    )
    .await
    .unwrap();
    assert_eq!(
        result.fallback_reason.as_deref(),
        Some("backend_rejected_range_copy")
    );
    assert_eq!(mock.seen.heads.load(Ordering::SeqCst), heads);
    assert_eq!(mock.seen.creates.load(Ordering::SeqCst), creates);
}

#[tokio::test]
async fn s3_adapter_refusal_doors_never_create_multipart() {
    let mut mock = mock().await;
    let local = seed(&mut mock).await;
    for (fault, reason) in [
        (
            Fault {
                stale: true,
                ..Fault::default()
            },
            "etag_mismatch",
        ),
        (Fault::default(), "no_baseline"),
        (
            Fault {
                archived: true,
                ..Fault::default()
            },
            "baseline_archived",
        ),
    ] {
        *mock.seen.fault.lock().unwrap() = fault;
        let result = try_delta_transfer(
            &mut mock.provider,
            SyncDirection::Upload,
            &local,
            "object",
            DeltaStop::OnDrop,
        )
        .await
        .unwrap();
        assert_eq!(result.fallback_reason.as_deref(), Some(reason));
        assert!(!result.used_delta);
        assert!(result.hard_error.is_none());
        assert_eq!(mock.seen.creates.load(Ordering::SeqCst), 1);
    }
    let heads = mock.seen.heads.load(Ordering::SeqCst);
    assert!(try_delta_transfer(
        &mut mock.provider,
        SyncDirection::Download,
        &local,
        "object",
        DeltaStop::OnDrop
    )
    .await
    .is_none());
    std::fs::File::create(&local).unwrap().set_len(1).unwrap();
    let result = try_delta_transfer(
        &mut mock.provider,
        SyncDirection::Upload,
        &local,
        "object",
        DeltaStop::OnDrop,
    )
    .await
    .unwrap();
    assert_eq!(result.fallback_reason.as_deref(), Some("file_too_small"));
    assert_eq!(mock.seen.heads.load(Ordering::SeqCst), heads);
}

#[tokio::test]
async fn s3_adapter_batch_dag_full_put_does_not_seed_the_delta_baseline() {
    let _hash_calls = hash_part_call_guard().await;
    use crate::provider_transfer_executor::{ProviderExecutorSessionModel, ProviderUploadExecutor};
    use crate::transfer_dag::{Capability, TransferCapabilities};
    use crate::transfer_domain::{TransferBatchConfig, TransferDirection, TransferEntry};
    let mock = mock().await;
    let local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let shared = Arc::new(tokio::sync::Mutex::new(Some(
        Box::new(mock.provider.clone()) as Box<dyn StorageProvider>,
    )));
    let sink: Arc<dyn crate::transfer_event_sink::TransferEventSink> =
        Arc::new(crate::transfer_event_sink::NoopTransferSink);
    let caps = TransferCapabilities {
        multipart_upload: Capability::Supported,
        preferred_chunk_size: Some(16 * 1024 * 1024),
        multipart_threshold: 200 * 1024 * 1024,
        max_chunk_slots: Some(4),
        ..TransferCapabilities::default()
    };
    let settings = crate::transfer_settings::ResolvedTransferSettings {
        requested_max_concurrent: 1,
        max_concurrent: 1,
        retry_count: 0,
        timeout_seconds: 300,
        download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
        sftp_download_preset: None,
    };
    let executor = Arc::new(ProviderUploadExecutor::new(
        sink.clone(),
        shared,
        settings,
        None,
        tokio_util::sync::CancellationToken::new(),
        ProviderExecutorSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 4,
        },
        caps,
    ));
    let batch = crate::transfer_orchestrator::TransferBatch {
        id: "s3-baseline-dag".into(),
        display_name: "S3 baseline DAG door".into(),
        direction: TransferDirection::Upload,
        config: TransferBatchConfig {
            timeout_ms: 300_000,
            ..TransferBatchConfig::default()
        },
        entries: vec![TransferEntry {
            id: "object".into(),
            display_name: "object".into(),
            remote_path: "object".into(),
            local_path: local.to_string_lossy().into_owned(),
            size: SIZE,
            modified: None,
        }],
    };
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let result = crate::transfer_dag_batch::execute_batch_dag(
        sink,
        batch,
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    )
    .await;
    assert_eq!(result.completed, 1, "{result:?}");
    assert_eq!(result.failed, 0);
    assert_eq!(mock.seen.creates.load(Ordering::SeqCst), 1);
    assert_eq!(mock.seen.completes.load(Ordering::SeqCst), 1);
    assert_eq!(mock.seen.wire.load(Ordering::SeqCst), SIZE);
    let outcome = mock
        .provider
        .baseline_store()
        .unwrap()
        .match_file(
            mock.provider.delta_baseline_key("object"),
            "\"v1\"".into(),
            SIZE,
            &local,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        super::super::s3_delta_baseline::MatchOutcome::Refused(
            super::super::s3_delta_baseline::MatchRefusal::NoBaseline
        )
    );
    assert_eq!(
        super::super::s3_delta_baseline::hash_multipart_part_calls(),
        0
    );
    assert_eq!(
        file_digest(&local).await,
        file_digest(&mock.dir.path().join("remote.bin")).await
    );
}

#[tokio::test]
async fn s3_adapter_batch_dag_full_put_drops_a_stale_same_etag_baseline() {
    let _hash_calls = hash_part_call_guard().await;
    use crate::provider_transfer_executor::{ProviderExecutorSessionModel, ProviderUploadExecutor};
    use crate::transfer_dag::{Capability, TransferCapabilities};
    use crate::transfer_domain::{TransferBatchConfig, TransferDirection, TransferEntry};
    let mock = mock().await;
    let local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let mut hash = BaselineHasher::new(SIZE).unwrap();
    let different = vec![1u8; 1024 * 1024];
    for _ in 0..(SIZE / different.len() as u64) {
        hash.update(&different);
    }
    mock.provider
        .baseline_store()
        .unwrap()
        .record_completed(
            mock.provider.delta_baseline_key("object"),
            hash,
            "\"v1\"".into(),
        )
        .await
        .unwrap();
    let shared = Arc::new(tokio::sync::Mutex::new(Some(
        Box::new(mock.provider.clone()) as Box<dyn StorageProvider>,
    )));
    let sink: Arc<dyn crate::transfer_event_sink::TransferEventSink> =
        Arc::new(crate::transfer_event_sink::NoopTransferSink);
    let caps = TransferCapabilities {
        multipart_upload: Capability::Supported,
        preferred_chunk_size: Some(16 * 1024 * 1024),
        multipart_threshold: 200 * 1024 * 1024,
        max_chunk_slots: Some(4),
        ..TransferCapabilities::default()
    };
    let settings = crate::transfer_settings::ResolvedTransferSettings {
        requested_max_concurrent: 1,
        max_concurrent: 1,
        retry_count: 0,
        timeout_seconds: 300,
        download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
        sftp_download_preset: None,
    };
    let executor = Arc::new(ProviderUploadExecutor::new(
        sink.clone(),
        shared,
        settings,
        None,
        tokio_util::sync::CancellationToken::new(),
        ProviderExecutorSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 4,
        },
        caps,
    ));
    let batch = crate::transfer_orchestrator::TransferBatch {
        id: "s3-baseline-stale".into(),
        display_name: "S3 stale baseline".into(),
        direction: TransferDirection::Upload,
        config: TransferBatchConfig {
            timeout_ms: 300_000,
            ..TransferBatchConfig::default()
        },
        entries: vec![TransferEntry {
            id: "object".into(),
            display_name: "object".into(),
            remote_path: "object".into(),
            local_path: local.to_string_lossy().into_owned(),
            size: SIZE,
            modified: None,
        }],
    };
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let result = crate::transfer_dag_batch::execute_batch_dag(
        sink,
        batch,
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    )
    .await;
    assert_eq!(result.completed, 1, "{result:?}");
    assert_eq!(result.failed, 0);
    assert_eq!(mock.seen.creates.load(Ordering::SeqCst), 1);
    assert_eq!(mock.seen.completes.load(Ordering::SeqCst), 1);
    assert_eq!(mock.seen.wire.load(Ordering::SeqCst), SIZE);
    assert_eq!(
        super::super::s3_delta_baseline::hash_multipart_part_calls(),
        0
    );
    let outcome = mock
        .provider
        .baseline_store()
        .unwrap()
        .match_file(
            mock.provider.delta_baseline_key("object"),
            "\"v1\"".into(),
            SIZE,
            &local,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        super::super::s3_delta_baseline::MatchOutcome::Refused(
            super::super::s3_delta_baseline::MatchRefusal::NoBaseline
        )
    );
    assert_eq!(
        file_digest(&local).await,
        file_digest(&mock.dir.path().join("remote.bin")).await
    );
}

#[tokio::test]
async fn s3_adapter_batch_dag_full_put_drops_baseline_before_a_lost_complete() {
    let _hash_calls = hash_part_call_guard().await;
    use crate::provider_transfer_executor::{ProviderExecutorSessionModel, ProviderUploadExecutor};
    use crate::transfer_dag::{Capability, TransferCapabilities};
    use crate::transfer_domain::{TransferBatchConfig, TransferDirection, TransferEntry};
    let mock = mock().await;
    let local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let mut hash = BaselineHasher::new(SIZE).unwrap();
    let different = vec![1u8; 1024 * 1024];
    for _ in 0..(SIZE / different.len() as u64) {
        hash.update(&different);
    }
    mock.provider
        .baseline_store()
        .unwrap()
        .record_completed(
            mock.provider.delta_baseline_key("object"),
            hash,
            "\"v1\"".into(),
        )
        .await
        .unwrap();
    mock.seen.fault.lock().unwrap().lose_complete_response = true;
    let shared = Arc::new(tokio::sync::Mutex::new(Some(
        Box::new(mock.provider.clone()) as Box<dyn StorageProvider>,
    )));
    let sink: Arc<dyn crate::transfer_event_sink::TransferEventSink> =
        Arc::new(crate::transfer_event_sink::NoopTransferSink);
    let caps = TransferCapabilities {
        multipart_upload: Capability::Supported,
        preferred_chunk_size: Some(16 * 1024 * 1024),
        multipart_threshold: 200 * 1024 * 1024,
        max_chunk_slots: Some(4),
        ..TransferCapabilities::default()
    };
    let settings = crate::transfer_settings::ResolvedTransferSettings {
        requested_max_concurrent: 1,
        max_concurrent: 1,
        retry_count: 0,
        timeout_seconds: 300,
        download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
        sftp_download_preset: None,
    };
    let executor = Arc::new(ProviderUploadExecutor::new(
        sink.clone(),
        shared,
        settings,
        None,
        tokio_util::sync::CancellationToken::new(),
        ProviderExecutorSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 4,
        },
        caps,
    ));
    let batch = crate::transfer_orchestrator::TransferBatch {
        id: "s3-baseline-lost".into(),
        display_name: "S3 lost complete".into(),
        direction: TransferDirection::Upload,
        config: TransferBatchConfig {
            timeout_ms: 300_000,
            ..TransferBatchConfig::default()
        },
        entries: vec![TransferEntry {
            id: "object".into(),
            display_name: "object".into(),
            remote_path: "object".into(),
            local_path: local.to_string_lossy().into_owned(),
            size: SIZE,
            modified: None,
        }],
    };
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let result = crate::transfer_dag_batch::execute_batch_dag(
        sink,
        batch,
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    )
    .await;
    assert_eq!(result.completed, 0, "{result:?}");
    assert_eq!(result.failed, 1, "{result:?}");
    assert_eq!(mock.seen.creates.load(Ordering::SeqCst), 1);
    assert_eq!(mock.seen.wire.load(Ordering::SeqCst), SIZE);
    assert_eq!(
        super::super::s3_delta_baseline::hash_multipart_part_calls(),
        0
    );
    let outcome = mock
        .provider
        .baseline_store()
        .unwrap()
        .match_file(
            mock.provider.delta_baseline_key("object"),
            "\"v1\"".into(),
            SIZE,
            &local,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        super::super::s3_delta_baseline::MatchOutcome::Refused(
            super::super::s3_delta_baseline::MatchRefusal::NoBaseline
        )
    );
    assert_eq!(
        file_digest(&local).await,
        file_digest(&mock.dir.path().join("remote.bin")).await
    );
}

/// A full DAG put must not send CompleteMultipartUpload when the previous
/// baseline row cannot be deleted. The parts may already be on the server.
/// Assembling them would publish an object whose old cells stay eligible
/// for a reused ETag once the cache can be opened again.
#[tokio::test]
async fn s3_adapter_batch_dag_full_put_does_not_complete_when_baseline_delete_fails() {
    let _hash_calls = hash_part_call_guard().await;
    use crate::provider_transfer_executor::{ProviderExecutorSessionModel, ProviderUploadExecutor};
    use crate::transfer_dag::{Capability, TransferCapabilities};
    use crate::transfer_domain::{TransferBatchConfig, TransferDirection, TransferEntry};
    let mock = mock().await;
    let local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let mut hash = BaselineHasher::new(SIZE).unwrap();
    let different = vec![1u8; 1024 * 1024];
    for _ in 0..(SIZE / different.len() as u64) {
        hash.update(&different);
    }
    mock.provider
        .baseline_store()
        .unwrap()
        .record_completed(
            mock.provider.delta_baseline_key("object"),
            hash,
            "\"v1\"".into(),
        )
        .await
        .unwrap();
    let db = mock.provider.baseline_test_path.clone().unwrap();
    let _ = std::fs::remove_file(format!("{}-wal", db.display()));
    let _ = std::fs::remove_file(format!("{}-shm", db.display()));
    std::fs::write(&db, b"not a database").unwrap();
    let shared = Arc::new(tokio::sync::Mutex::new(Some(
        Box::new(mock.provider.clone()) as Box<dyn StorageProvider>,
    )));
    let sink: Arc<dyn crate::transfer_event_sink::TransferEventSink> =
        Arc::new(crate::transfer_event_sink::NoopTransferSink);
    let caps = TransferCapabilities {
        multipart_upload: Capability::Supported,
        preferred_chunk_size: Some(16 * 1024 * 1024),
        multipart_threshold: 200 * 1024 * 1024,
        max_chunk_slots: Some(4),
        ..TransferCapabilities::default()
    };
    let settings = crate::transfer_settings::ResolvedTransferSettings {
        requested_max_concurrent: 1,
        max_concurrent: 1,
        retry_count: 0,
        timeout_seconds: 300,
        download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
        sftp_download_preset: None,
    };
    let executor = Arc::new(ProviderUploadExecutor::new(
        sink.clone(),
        shared,
        settings,
        None,
        tokio_util::sync::CancellationToken::new(),
        ProviderExecutorSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 4,
        },
        caps,
    ));
    let batch = crate::transfer_orchestrator::TransferBatch {
        id: "s3-baseline-delete-fails".into(),
        display_name: "S3 baseline delete fails".into(),
        direction: TransferDirection::Upload,
        config: TransferBatchConfig {
            timeout_ms: 300_000,
            ..TransferBatchConfig::default()
        },
        entries: vec![TransferEntry {
            id: "object".into(),
            display_name: "object".into(),
            remote_path: "object".into(),
            local_path: local.to_string_lossy().into_owned(),
            size: SIZE,
            modified: None,
        }],
    };
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let result = crate::transfer_dag_batch::execute_batch_dag(
        sink,
        batch,
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    )
    .await;
    assert_eq!(result.completed, 0, "{result:?}");
    assert_eq!(result.failed, 1, "{result:?}");
    assert_eq!(mock.seen.creates.load(Ordering::SeqCst), 1);
    assert_eq!(mock.seen.completes.load(Ordering::SeqCst), 0);
    assert_eq!(mock.seen.wire.load(Ordering::SeqCst), SIZE);
    assert!(
        !mock.dir.path().join("remote.bin").exists(),
        "CompleteMultipartUpload must not assemble the object when the baseline delete fails"
    );
    assert_eq!(
        super::super::s3_delta_baseline::hash_multipart_part_calls(),
        0
    );
}

/// A streaming upload that finishes while a full DAG Complete is in flight
/// must not leave its row describing an object the DAG then replaced.
///
/// `SIZE` is above the multipart threshold, so `upload` goes through
/// `upload_multipart_streaming` and saves the row after that Complete.
#[tokio::test]
async fn s3_adapter_full_dag_complete_drops_a_row_saved_during_its_complete() {
    let _hash_calls = hash_part_call_guard().await;
    use crate::provider_transfer_executor::{ProviderExecutorSessionModel, ProviderUploadExecutor};
    use crate::transfer_dag::{Capability, TransferCapabilities};
    use crate::transfer_domain::{TransferBatchConfig, TransferDirection, TransferEntry};
    let mock = mock().await;
    {
        let mut fault = mock.seen.fault.lock().unwrap();
        fault.hold_first_complete = true;
        fault.fixed_complete_etag = Some("\"same\"");
    }
    let dag_local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&dag_local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let stream_local = mock.dir.path().join("stream.bin");
    {
        let mut file = tokio::fs::File::create(&stream_local).await.unwrap();
        let chunk = vec![1u8; 1024 * 1024];
        for _ in 0..(SIZE / chunk.len() as u64) {
            file.write_all(&chunk).await.unwrap();
        }
        file.sync_all().await.unwrap();
    }
    let shared = Arc::new(tokio::sync::Mutex::new(Some(
        Box::new(mock.provider.clone()) as Box<dyn StorageProvider>,
    )));
    let sink: Arc<dyn crate::transfer_event_sink::TransferEventSink> =
        Arc::new(crate::transfer_event_sink::NoopTransferSink);
    let caps = TransferCapabilities {
        multipart_upload: Capability::Supported,
        preferred_chunk_size: Some(16 * 1024 * 1024),
        multipart_threshold: 200 * 1024 * 1024,
        max_chunk_slots: Some(4),
        ..TransferCapabilities::default()
    };
    let settings = crate::transfer_settings::ResolvedTransferSettings {
        requested_max_concurrent: 1,
        max_concurrent: 1,
        retry_count: 0,
        timeout_seconds: 300,
        download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
        sftp_download_preset: None,
    };
    let executor = Arc::new(ProviderUploadExecutor::new(
        sink.clone(),
        shared,
        settings,
        None,
        tokio_util::sync::CancellationToken::new(),
        ProviderExecutorSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 4,
        },
        caps,
    ));
    let batch = crate::transfer_orchestrator::TransferBatch {
        id: "s3-baseline-during-complete".into(),
        display_name: "S3 baseline during complete".into(),
        direction: TransferDirection::Upload,
        config: TransferBatchConfig {
            timeout_ms: 300_000,
            ..TransferBatchConfig::default()
        },
        entries: vec![TransferEntry {
            id: "object".into(),
            display_name: "object".into(),
            remote_path: "object".into(),
            local_path: dag_local.to_string_lossy().into_owned(),
            size: SIZE,
            modified: None,
        }],
    };
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let dag = tokio::spawn(crate::transfer_dag_batch::execute_batch_dag(
        sink,
        batch,
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    ));
    let started = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        mock.seen.complete_started.notified(),
    )
    .await;
    assert!(
        started.is_ok(),
        "the full DAG Complete did not reach the server"
    );
    let uploaded = tokio::time::timeout(std::time::Duration::from_secs(180), async {
        mock.provider
            .clone()
            .upload(stream_local.to_str().unwrap(), "object", None)
            .await
    })
    .await;
    let uploaded =
        uploaded.expect("the streaming upload did not finish while the DAG Complete was held");
    uploaded.expect("the streaming upload failed");
    let rows_during_complete = baseline_rows(&mock);
    assert!(
        rows_during_complete
            .iter()
            .any(|row| row.0 == "\"same\""),
        "the streaming row must exist before the DAG Complete is released, rows={rows_during_complete:?}"
    );
    mock.seen.complete_release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), dag)
        .await
        .expect("the DAG upload did not finish after the Complete was released")
        .expect("the DAG task panicked");
    assert_eq!(result.completed, 1, "{result:?}");
    assert_eq!(
        file_digest(&dag_local).await,
        file_digest(&mock.dir.path().join("remote.bin")).await,
        "the object left by the DAG Complete must be the DAG bytes"
    );
    let outcome = mock
        .provider
        .baseline_store()
        .unwrap()
        .match_file(
            mock.provider.delta_baseline_key("object"),
            "\"same\"".into(),
            SIZE,
            &stream_local,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        super::super::s3_delta_baseline::MatchOutcome::Refused(
            super::super::s3_delta_baseline::MatchRefusal::NoBaseline
        ),
        "rows={:?}",
        baseline_rows(&mock)
    );
}

fn full_upload_executor(
    provider: S3Provider,
    token: tokio_util::sync::CancellationToken,
) -> (
    Arc<dyn crate::transfer_event_sink::TransferEventSink>,
    Arc<crate::provider_transfer_executor::ProviderUploadExecutor>,
) {
    use crate::provider_transfer_executor::{ProviderExecutorSessionModel, ProviderUploadExecutor};
    use crate::transfer_dag::{Capability, TransferCapabilities};
    let shared = Arc::new(tokio::sync::Mutex::new(Some(
        Box::new(provider) as Box<dyn StorageProvider>
    )));
    let sink: Arc<dyn crate::transfer_event_sink::TransferEventSink> =
        Arc::new(crate::transfer_event_sink::NoopTransferSink);
    let caps = TransferCapabilities {
        multipart_upload: Capability::Supported,
        preferred_chunk_size: Some(16 * 1024 * 1024),
        multipart_threshold: 200 * 1024 * 1024,
        max_chunk_slots: Some(4),
        ..TransferCapabilities::default()
    };
    let settings = crate::transfer_settings::ResolvedTransferSettings {
        requested_max_concurrent: 1,
        max_concurrent: 1,
        retry_count: 0,
        timeout_seconds: 300,
        download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
        sftp_download_preset: None,
    };
    let executor = Arc::new(ProviderUploadExecutor::new(
        sink.clone(),
        shared,
        settings,
        None,
        token,
        ProviderExecutorSessionModel::HttpClonePool {
            provider_type: ProviderType::S3,
            max_leases: 4,
        },
        caps,
    ));
    (sink, executor)
}

fn dag_object_batch(
    local: &std::path::Path,
    id: &str,
) -> crate::transfer_orchestrator::TransferBatch {
    use crate::transfer_domain::{TransferBatchConfig, TransferDirection, TransferEntry};
    crate::transfer_orchestrator::TransferBatch {
        id: id.into(),
        display_name: id.into(),
        direction: TransferDirection::Upload,
        config: TransferBatchConfig {
            timeout_ms: 300_000,
            ..TransferBatchConfig::default()
        },
        entries: vec![TransferEntry {
            id: "object".into(),
            display_name: "object".into(),
            remote_path: "object".into(),
            local_path: local.to_string_lossy().into_owned(),
            size: SIZE,
            modified: None,
        }],
    }
}

async fn write_pattern(path: &std::path::Path, byte: u8) {
    let mut file = tokio::fs::File::create(path).await.unwrap();
    let chunk = vec![byte; 1024 * 1024];
    for _ in 0..(SIZE / chunk.len() as u64) {
        file.write_all(&chunk).await.unwrap();
    }
    file.sync_all().await.unwrap();
}

async fn assert_delta_refuses_the_saved_row(
    provider: &mut S3Provider,
    seen: &Seen,
    local: &std::path::Path,
) {
    let outcome = provider
        .baseline_store()
        .unwrap()
        .match_file(
            provider.delta_baseline_key("object"),
            "\"same\"".into(),
            SIZE,
            local,
        )
        .await
        .unwrap();
    assert!(
        matches!(
            &outcome,
            super::super::s3_delta_baseline::MatchOutcome::Matches { .. }
        ),
        "the saved row is still a match, outcome={outcome:?}"
    );
    let copies_before = seen.copy_headers.lock().unwrap().len();
    let creates_before = seen.creates.load(Ordering::SeqCst);
    let heads_before = seen.heads.load(Ordering::SeqCst);
    let delta = try_delta_transfer(
        provider,
        SyncDirection::Upload,
        local,
        "object",
        DeltaStop::OnDrop,
    )
    .await
    .expect("the S3 delta door did not run");
    assert!(!delta.used_delta);
    assert_eq!(delta.fallback_reason.as_deref(), Some("no_baseline"));
    assert!(delta.hard_error.is_none());
    assert_eq!(seen.copy_headers.lock().unwrap().len(), copies_before);
    assert_eq!(seen.creates.load(Ordering::SeqCst), creates_before);
    assert_eq!(
        seen.heads.load(Ordering::SeqCst),
        heads_before,
        "a marked key is refused before HEAD"
    );
}

/// The server refuses the end of a queued upload for good while another
/// process holds the baseline store, so the delete of the row waits. The queue
/// and the session know of the refusal during that wait, not after it: a Stop
/// there is a cancellation.
#[tokio::test]
async fn s3_adapter_a_refused_end_is_known_while_the_baseline_delete_waits() {
    let mock = mock().await;
    {
        let mut fault = mock.seen.fault.lock().unwrap();
        fault.hold_first_complete = true;
        fault.complete_code = Some("InvalidPart");
        fault.complete_status = Some(400);
    }
    let mut provider = mock.provider.clone();
    let store = provider.baseline_test_path.clone().unwrap();
    let queue = Arc::new(AtomicBool::new(false));
    provider.set_finish_dispatch_signal(Some(Arc::clone(&queue)));
    let mark = Arc::clone(&provider.finish_in_flight);
    let handle = provider
        .begin_multipart_upload("/object", 4, None, None)
        .await
        .unwrap();
    let part = provider
        .upload_part(&handle, 1, b"data".to_vec())
        .await
        .unwrap();
    let mut end = std::pin::pin!(provider.complete_multipart_upload(handle, vec![part]));
    tokio::select! {
        biased;
        _ = mock.seen.complete_started.notified() => {}
        ended = &mut end => panic!("over before the end was asked: {ended:?}"),
    }
    assert!(queue.load(Ordering::SeqCst) && mark.load(Ordering::SeqCst));
    // The delete before the end is done. The one after it finds this writer.
    let writer = rusqlite::Connection::open(store).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    mock.seen.complete_release.notify_one();
    let known = async {
        while queue.load(Ordering::SeqCst) || mark.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        biased;
        _ = known => {}
        ended = &mut end => panic!("known only after the baseline delete: {ended:?}"),
    }
    writer.execute_batch("ROLLBACK").unwrap();
    let ended = end.await.unwrap_err();
    assert!(!crate::providers::was_applied(&ended), "{ended}");
}

/// The second delete can fail after a streaming upload has saved its row.
/// The DAG upload still succeeds. This process then refuses a delta of that
/// key, and does not copy, until a later invalidate or save clears the mark.
/// Every provider that opens the same baseline file shares the mark.
/// Another process does not.
#[tokio::test]
async fn s3_adapter_second_delete_failure_blocks_a_later_delta() {
    let _hash_calls = hash_part_call_guard().await;
    let mock = mock().await;
    super::super::s3_delta_baseline::fail_next_invalidates(
        mock.provider.baseline_test_path.as_ref().unwrap(),
        0,
    );
    {
        let mut fault = mock.seen.fault.lock().unwrap();
        fault.hold_first_complete = true;
        fault.fixed_complete_etag = Some("\"same\"");
    }
    let dag_local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&dag_local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let stream_local = mock.dir.path().join("stream.bin");
    write_pattern(&stream_local, 1).await;
    let (sink, executor) = full_upload_executor(
        mock.provider.clone(),
        tokio_util::sync::CancellationToken::new(),
    );
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let dag = tokio::spawn(crate::transfer_dag_batch::execute_batch_dag(
        sink,
        dag_object_batch(&dag_local, "s3-second-delete-fails"),
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    ));
    let started = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        mock.seen.complete_started.notified(),
    )
    .await;
    assert!(
        started.is_ok(),
        "the full DAG Complete did not reach the server"
    );
    tokio::time::timeout(std::time::Duration::from_secs(180), async {
        mock.provider
            .clone()
            .upload(stream_local.to_str().unwrap(), "object", None)
            .await
    })
    .await
    .expect("the streaming upload did not finish while the DAG Complete was held")
    .expect("the streaming upload failed");
    super::super::s3_delta_baseline::fail_next_invalidates(
        mock.provider.baseline_test_path.as_ref().unwrap(),
        2,
    );
    mock.seen.complete_release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), dag)
        .await
        .expect("the DAG upload did not finish after the Complete was released")
        .expect("the DAG task panicked");
    assert_eq!(result.completed, 1, "{result:?}");
    assert_eq!(
        file_digest(&dag_local).await,
        file_digest(&mock.dir.path().join("remote.bin")).await,
        "the object left by the DAG Complete must be the DAG bytes"
    );
    let mut mock = mock;
    assert_delta_refuses_the_saved_row(&mut mock.provider, &mock.seen, &stream_local).await;
}

/// A second `S3Provider::new` on the same baseline file is another connection
/// in this process. It sees the mark the first connection left, and it does
/// not plan a delta. A successful invalidate removes the mark. A later save
/// of the key lets the second connection plan a delta.
#[tokio::test]
async fn s3_adapter_second_provider_sees_a_blocked_key_until_a_later_save() {
    let _hash_calls = hash_part_call_guard().await;
    let mock = mock().await;
    super::super::s3_delta_baseline::fail_next_invalidates(
        mock.provider.baseline_test_path.as_ref().unwrap(),
        0,
    );
    {
        let mut fault = mock.seen.fault.lock().unwrap();
        fault.hold_first_complete = true;
        fault.fixed_complete_etag = Some("\"same\"");
    }
    let dag_local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&dag_local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let stream_local = mock.dir.path().join("stream.bin");
    write_pattern(&stream_local, 3).await;
    let (sink, executor) = full_upload_executor(
        mock.provider.clone(),
        tokio_util::sync::CancellationToken::new(),
    );
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let dag = tokio::spawn(crate::transfer_dag_batch::execute_batch_dag(
        sink,
        dag_object_batch(&dag_local, "s3-second-provider-mark"),
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    ));
    let started = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        mock.seen.complete_started.notified(),
    )
    .await;
    assert!(
        started.is_ok(),
        "the full DAG Complete did not reach the server"
    );
    tokio::time::timeout(std::time::Duration::from_secs(180), async {
        mock.provider
            .clone()
            .upload(stream_local.to_str().unwrap(), "object", None)
            .await
    })
    .await
    .expect("the streaming upload did not finish while the DAG Complete was held")
    .expect("the streaming upload failed");
    super::super::s3_delta_baseline::fail_next_invalidates(
        mock.provider.baseline_test_path.as_ref().unwrap(),
        2,
    );
    mock.seen.complete_release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), dag)
        .await
        .expect("the DAG upload did not finish after the Complete was released")
        .expect("the DAG task panicked");
    assert_eq!(result.completed, 1, "{result:?}");

    let mut other = S3Provider::new(mock.provider.config.clone()).expect("second S3 provider");
    other.connected = true;
    other.disable_checksum = true;
    other.baseline_test_path = mock.provider.baseline_test_path.clone();
    assert_delta_refuses_the_saved_row(&mut other, &mock.seen, &stream_local).await;

    let key = other.delta_baseline_key("object");
    other
        .baseline_store()
        .unwrap()
        .invalidate(key.clone())
        .await
        .expect("the later invalidate failed");
    other.note_delta_baseline_settled(&key);
    let heads_before = mock.seen.heads.load(Ordering::SeqCst);
    let opened = try_delta_transfer(
        &mut other,
        SyncDirection::Upload,
        &stream_local,
        "object",
        DeltaStop::OnDrop,
    )
    .await
    .expect("the second provider did not reach the delta door after invalidate");
    assert!(!opened.used_delta, "{opened:?}");
    assert!(opened.hard_error.is_none(), "{opened:?}");
    assert!(
        mock.seen.heads.load(Ordering::SeqCst) > heads_before,
        "a successful invalidate must let the second provider plan again"
    );

    {
        let mut fault = mock.seen.fault.lock().unwrap();
        fault.fixed_complete_etag = None;
    }
    let mut mock = mock;
    mock.provider
        .upload(stream_local.to_str().unwrap(), "object", None)
        .await
        .expect("the later upload that clears the mark failed");
    pin_source_mtime(&stream_local);
    let delta = try_delta_transfer(
        &mut other,
        SyncDirection::Upload,
        &stream_local,
        "object",
        DeltaStop::OnDrop,
    )
    .await
    .expect("the second provider did not reach the delta door");
    assert!(
        delta.used_delta,
        "a later save must make the delta possible again, {delta:?}"
    );
    assert!(delta.hard_error.is_none(), "{delta:?}");
    assert!(!mock.seen.copy_headers.lock().unwrap().is_empty());
}

/// Cancelling the executor while Complete is in flight drops the provider
/// future before the second delete. The key stays ineligible in this process.
#[tokio::test]
async fn s3_adapter_cancel_during_complete_blocks_a_later_delta() {
    let _hash_calls = hash_part_call_guard().await;
    let mock = mock().await;
    {
        let mut fault = mock.seen.fault.lock().unwrap();
        fault.hold_first_complete = true;
        fault.fixed_complete_etag = Some("\"same\"");
    }
    let dag_local = mock.dir.path().join("dag.bin");
    std::fs::File::create(&dag_local)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    let stream_local = mock.dir.path().join("stream.bin");
    write_pattern(&stream_local, 2).await;
    let token = tokio_util::sync::CancellationToken::new();
    let (sink, executor) = full_upload_executor(mock.provider.clone(), token.clone());
    super::super::s3_delta_baseline::reset_hash_multipart_part_calls();
    let dag = tokio::spawn(crate::transfer_dag_batch::execute_batch_dag(
        sink,
        dag_object_batch(&dag_local, "s3-cancel-during-complete"),
        executor,
        Arc::new(AtomicBool::new(false)),
        None,
    ));
    let started = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        mock.seen.complete_started.notified(),
    )
    .await;
    assert!(
        started.is_ok(),
        "the full DAG Complete did not reach the server"
    );
    tokio::time::timeout(std::time::Duration::from_secs(180), async {
        mock.provider
            .clone()
            .upload(stream_local.to_str().unwrap(), "object", None)
            .await
    })
    .await
    .expect("the streaming upload did not finish while the DAG Complete was held")
    .expect("the streaming upload failed");
    token.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), dag)
        .await
        .expect("the DAG upload did not finish after cancel")
        .expect("the DAG task panicked");
    assert_eq!(result.completed, 0, "{result:?}");
    assert!(result.cancelled, "{result:?}");
    let mut mock = mock;
    assert_delta_refuses_the_saved_row(&mut mock.provider, &mock.seen, &stream_local).await;
}

/// The stored baseline, as the columns that must not move when an upload is
/// abandoned. `seed` already planted a row, so the assertion is "unchanged",
/// not "absent": a test asserting zero rows here would be measuring the wrong
/// thing and would fail for a reason that has nothing to do with the guard.
fn baseline_rows(mock: &Mock) -> Vec<(String, i64, i64, i64)> {
    let conn =
        rusqlite::Connection::open(mock.provider.baseline_test_path.as_ref().unwrap()).unwrap();
    let mut stmt = conn
        .prepare("SELECT etag, size, grid, length(digests) FROM baselines ORDER BY object_key")
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// F3's door. Every layer that certifies "only bytes that travelled" is
/// present in the source, but nothing exercised it: no test changed the file
/// between the plan and the completion, so a mutation that removed the
/// pre-Complete guard, or made `verify_put` always return true, stayed green
/// by construction. This changes the source while the first plain PUT is in
/// flight and pins what must happen: no completion, an abort, the object left
/// byte for byte as it was, and a soft fallback rather than a hard error,
/// because a plain upload is still the right next move.
#[tokio::test]
async fn s3_adapter_refuses_to_complete_when_the_source_changes_mid_upload() {
    let mut mock = mock().await;
    let local = seed(&mut mock).await;
    // A middle edit, so the plan contains at least one plain PUT part.
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&local)
        .await
        .unwrap();
    file.seek(std::io::SeekFrom::Start(10 * GRID + 123))
        .await
        .unwrap();
    file.write_all(b"edit").await.unwrap();
    drop(file);

    let completes = mock.seen.completes.load(Ordering::SeqCst);
    let aborts = mock.seen.aborts.load(Ordering::SeqCst);
    let remote_before = file_digest(&mock.dir.path().join("remote.bin")).await;
    let baseline_before = baseline_rows(&mock);
    assert!(
        !baseline_before.is_empty(),
        "seed must have planted a baseline, or this test proves nothing"
    );
    mock.seen.fault.lock().unwrap().mutate_local_on_first_put = true;

    let result = try_delta_transfer(
        &mut mock.provider,
        SyncDirection::Upload,
        &local,
        "object",
        DeltaStop::OnDrop,
    )
    .await
    .unwrap();

    assert!(!result.used_delta, "{result:?}");
    assert_eq!(
        result.fallback_reason.as_deref(),
        Some("source_changed"),
        "{result:?}"
    );
    assert!(
        result.hard_error.is_none(),
        "a changed source must not suppress the plain upload path: {result:?}"
    );
    assert_eq!(
        mock.seen.completes.load(Ordering::SeqCst),
        completes,
        "a delta built from bytes that no longer exist must never complete"
    );
    assert_eq!(
        mock.seen.aborts.load(Ordering::SeqCst),
        aborts + 1,
        "the abandoned multipart upload must be aborted"
    );
    assert_eq!(
        file_digest(&mock.dir.path().join("remote.bin")).await,
        remote_before,
        "the object must be left byte for byte as it was"
    );
    // The row is invalidated before the executor runs, so it is legitimately
    // gone here and a fallback upload reseeds it. What must never happen is a
    // row certifying the changed bytes, which completed nowhere.
    let after = baseline_rows(&mock);
    let mutated = std::fs::metadata(&local).unwrap().len() as i64;
    assert!(
        mutated > SIZE as i64,
        "the injected fault must have grown the source, or this test proves nothing"
    );
    assert!(
        !after.iter().any(|(_, size, _, _)| *size == mutated),
        "no baseline may certify bytes that never completed: {after:?}"
    );
    assert!(
        after.is_empty() || after == baseline_before,
        "the row may be dropped, never rewritten: before {baseline_before:?}, after {after:?}"
    );
}

/// A middle edit, so the plan carries a plain PUT the mock can park on.
async fn edit_the_middle(local: &std::path::Path) {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(local)
        .await
        .unwrap();
    file.seek(std::io::SeekFrom::Start(10 * GRID + 123))
        .await
        .unwrap();
    file.write_all(b"edit").await.unwrap();
    file.flush().await.unwrap();
}

/// A copy between two profiles stopped while its upload by delta is on the
/// way: it ends as stopped, and the object is not sent whole in its place.
#[tokio::test]
async fn a_stopped_copy_drops_its_delta_upload_and_sends_nothing_else() {
    use crate::cross_profile_transfer::{copy_one_file_with_options, CrossProfileCopyOptions};
    let mut dest = mock().await;
    let local = seed(&mut dest).await;
    edit_the_middle(&local).await;
    let mut source = mock().await;
    tokio::fs::copy(&local, source.dir.path().join("remote.bin"))
        .await
        .unwrap();
    source.seen.fault.lock().unwrap().readable = true;
    let before = file_digest(&dest.dir.path().join("remote.bin")).await;
    let seen = Arc::clone(&dest.seen);
    let completes = seen.completes.load(Ordering::SeqCst);
    let creates = seen.creates.load(Ordering::SeqCst);
    let aborts = seen.aborts.load(Ordering::SeqCst);
    seen.fault.lock().unwrap().hold_first_put = true;

    let options = CrossProfileCopyOptions::default();
    let token = options.cancel_token.clone();
    let copy = copy_one_file_with_options(
        &mut source.provider,
        &mut dest.provider,
        "object",
        "object",
        None,
        options,
    );
    tokio::pin!(copy);
    tokio::select! {
        ended = &mut copy => panic!("the copy ended before its delta upload: {ended:?}"),
        () = seen.put_started.notified() => token.cancel(),
    }
    // Less than the server holds the part for.
    let error = tokio::time::timeout(std::time::Duration::from_secs(20), copy)
        .await
        .expect("the copy went on after Stop")
        .expect_err("a stopped copy is not a copy")
        .to_string();
    assert!(error.contains("cancelled by user"), "{error}");
    assert_eq!(seen.completes.load(Ordering::SeqCst), completes);
    assert_eq!(seen.creates.load(Ordering::SeqCst), creates + 1, "setup");
    // The abort leaves by itself after the copy has ended.
    let aborted = async {
        while seen.aborts.load(Ordering::SeqCst) == aborts {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), aborted)
        .await
        .expect("the parts of the stopped upload stay in the bucket");
    assert_eq!(seen.aborts.load(Ordering::SeqCst), aborts + 1);
    assert_eq!(
        file_digest(&dest.dir.path().join("remote.bin")).await,
        before,
        "the object must be left as it was"
    );
}

/// The cancellation door. Cancelling from the GUI drops the transfer future
/// (`delta_sync_rsync` races it against the cancel token), and dropping a
/// future runs no error branch at all, so every explicit abort in the executor
/// was unreachable from the one path users actually take. The parts already
/// uploaded then sat under the upload id until the bucket lifecycle rule
/// removed them, if the bucket had one. This drops the future while a part is
/// genuinely in flight and pins what must follow: the multipart is aborted, no
/// completion happens, the object is untouched, and no baseline row appears.
///
/// The abort is scheduled by the guard's `Drop`, which is sync and cannot
/// await, so it is polled for rather than read once.
#[tokio::test]
async fn s3_adapter_dropping_a_delta_upload_aborts_the_multipart() {
    let mut mock = mock().await;
    let local = seed(&mut mock).await;
    edit_the_middle(&local).await;

    let seen = Arc::clone(&mock.seen);
    let completes = seen.completes.load(Ordering::SeqCst);
    let aborts = seen.aborts.load(Ordering::SeqCst);
    let creates_before = seen.creates.load(Ordering::SeqCst);
    let remote_before = file_digest(&mock.dir.path().join("remote.bin")).await;
    let baseline_before = baseline_rows(&mock);
    seen.fault.lock().unwrap().hold_first_put = true;

    {
        let transfer = try_delta_transfer(
            &mut mock.provider,
            SyncDirection::Upload,
            &local,
            "object",
            DeltaStop::OnDrop,
        );
        tokio::pin!(transfer);
        tokio::select! {
            biased;
            _ = seen.put_started.notified() => {}
            _ = &mut transfer => panic!("the upload must still be in flight when it is dropped"),
        }
        // Leaving this scope drops `transfer`, which is exactly what the GUI
        // cancel arm does. No error branch of the executor runs.
    }

    let mut aborted = false;
    for _ in 0..200 {
        if seen.aborts.load(Ordering::SeqCst) == aborts + 1 {
            aborted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        aborted,
        "no AbortMultipartUpload arrived within 5 s (200 polls of 25 ms) after the \
         transfer future was dropped: the parts stay until the bucket lifecycle rule"
    );
    assert!(
        seen.creates.load(Ordering::SeqCst) > creates_before,
        "the fixture must have opened a multipart upload, or this proves nothing"
    );
    assert_eq!(
        seen.completes.load(Ordering::SeqCst),
        completes,
        "a cancelled upload must never complete"
    );
    assert_eq!(
        file_digest(&mock.dir.path().join("remote.bin")).await,
        remote_before,
        "the object must be left exactly as it was"
    );
    // The row is invalidated before the executor runs, so a cancelled attempt
    // legitimately leaves none and the next upload reseeds it. What must never
    // appear is a row rewritten to certify a completion that never happened.
    let after = baseline_rows(&mock);
    assert!(
        after.is_empty() || after == baseline_before,
        "a cancelled upload may leave the row invalidated, never rewritten: \
         before {baseline_before:?}, after {after:?}"
    );
}
