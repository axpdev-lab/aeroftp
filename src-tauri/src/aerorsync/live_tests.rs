// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

#![cfg(all(test, feature = "aerorsync"))]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::aerorsync::delta_transport_impl::AerorsyncDeltaTransport;

/// The speedup these logs used to print came from the application
/// statistics; the module reports the numbers it measured and the
/// application computes the ratio. Same formula, so the log line keeps
/// saying the same thing.
fn speedup_of(report: &crate::aerorsync::types::TransferReport) -> f64 {
    if report.session.bytes_sent > 0 {
        report.total_size as f64 / report.session.bytes_sent as f64
    } else {
        1.0
    }
}
use crate::aerorsync::native_driver::test_checksum_override::ChecksumAlgosOverride;
use crate::aerorsync::remote_command::RemoteCommandSpec;
use crate::aerorsync::ssh_transport::{SshHostKeyPolicy, SshTransportConfig};
use crate::aerorsync::transport::RemoteExecRequest;

/// The transfer tests below share fixture files in the harness workspace
/// (`upload/target.bin`, `download/target.bin` and their local twins), so each
/// takes this lock first and they run one at a time whatever
/// `--test-threads` says. The forced checksum algorithms need no lock: they are
/// scoped to the test's own thread by `ChecksumAlgosOverride`.
static FIXTURE_FILES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Puts fixture files back as they were when dropped, also when the test
/// fails. A test that reseeds a fixture other tests read (the shared download
/// target, its expected twin, the local basis) must not leave its own payload
/// for whichever test takes `FIXTURE_FILES` next. Declare it after the lock
/// guard so it is dropped, and the files restored, while the lock is held.
struct RestoreFixtures(Vec<(PathBuf, Option<Vec<u8>>)>);

impl RestoreFixtures {
    /// Reads every fixture before the test touches any. Only a file that does
    /// not exist is recorded as absent (and removed again on drop); any other
    /// read error fails the capture, so an existing fixture that cannot be
    /// read is never mistaken for a missing one and deleted.
    fn capture(paths: &[&Path]) -> std::io::Result<Self> {
        let mut saved = Vec::with_capacity(paths.len());
        for path in paths {
            let bytes = match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            saved.push((path.to_path_buf(), bytes));
        }
        Ok(Self(saved))
    }
}

impl Drop for RestoreFixtures {
    fn drop(&mut self) {
        for (path, saved) in &self.0 {
            let _ = match saved {
                Some(bytes) => fs::write(path, bytes),
                None => fs::remove_file(path),
            };
        }
    }
}

#[test]
fn restore_fixtures_puts_files_back_even_when_the_test_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let shared = dir.path().join("target.bin");
    let created = dir.path().join("created.bin");
    fs::write(&shared, b"fixture").unwrap();
    let outcome = std::panic::catch_unwind(|| {
        let _restore = RestoreFixtures::capture(&[&shared, &created]).expect("capture");
        fs::write(&shared, b"payload of a failing test").unwrap();
        fs::write(&created, b"left behind").unwrap();
        panic!("the transfer failed");
    });
    assert!(outcome.is_err());
    assert_eq!(fs::read(&shared).unwrap(), b"fixture");
    assert!(
        !created.exists(),
        "a file that did not exist is removed again"
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_fixture_fails_the_capture_and_is_kept() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let locked = dir.path().join("target.bin");
    fs::write(&locked, b"fixture").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&locked).is_ok() {
        // Running as root: permissions do not stop the read, nothing to pin.
        return;
    }
    assert!(RestoreFixtures::capture(&[&locked]).is_err());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        fs::read(&locked).unwrap(),
        b"fixture",
        "the fixture is still there"
    );
}

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(env::var(name).unwrap_or_else(|_| panic!("missing env var {name}")))
}

/// Host-side root of the real-rsync harness bind mount.
///
/// `docker-compose.real-rsync.yml` maps `capture/workspace` to `/workspace` in
/// the container, so a file written here appears to the remote `rsync
/// --server` at the mirrored path. That is why the tests below write "remote"
/// fixtures with plain `fs::write` instead of copying them over SSH.
///
/// It used to be hardcoded to the in-repo directory. That made the whole lane
/// unrunnable for anyone whose checkout does not own that tree - on a machine
/// where the workspace had been created by a different account, three tests
/// died on `PermissionDenied` inside `write_bytes` before reaching a single
/// wire byte. `RSNP_TEST_REAL_WORKSPACE` lets a runner point both the mount
/// and the tests at a directory it can actually write, and the old path stays
/// the default so existing setups are unaffected.
fn real_workspace() -> PathBuf {
    match env::var("RSNP_TEST_REAL_WORKSPACE") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/aerorsync/capture/workspace/real"),
    }
}

/// Whether the real-rsync lane is configured, with a loud failure when the
/// caller declared it mandatory.
///
/// Every test in this file opens with an early return when the lane is not
/// set up. That is right for a developer sweeping `cargo test live_tests`
/// across lanes, and wrong for CI: libtest has no "skipped" state, so the
/// early return prints one line to stderr and reports **ok**. Eight tests
/// that never ran are indistinguishable, in a result list, from eight that
/// passed - which is exactly how this lane stayed silently inactive.
///
/// Setting `RSNP_TEST_REAL_REQUIRED=1` turns the missing configuration into a
/// panic, so a job that means to exercise the lane cannot pass by skipping it.
fn real_lane_active() -> bool {
    if env::var("RSNP_TEST_REAL_SSH_KEY").is_ok() {
        return true;
    }
    let required = env::var("RSNP_TEST_REAL_REQUIRED")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    assert!(
        !required,
        "RSNP_TEST_REAL_REQUIRED is set but RSNP_TEST_REAL_SSH_KEY is not: \
         the real-rsync lane was declared mandatory and is not configured. \
         Refusing to report a skipped test as a pass."
    );
    eprintln!("skipping: RSNP_TEST_REAL_SSH_KEY not set (real-rsync lane inactive)");
    false
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn make_incompressible_payload(size: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    (0..size)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn base_config_with_prefix(prefix: &str) -> SshTransportConfig {
    let var = |name: &str| format!("{prefix}_{name}");
    let key_path = env_path(&var("SSH_KEY"));
    let max_frame_size = env::var(var("MAX_FRAME_SIZE"))
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(32 * 1024 * 1024);
    let host = env::var(var("HOST")).unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = env::var(var("PORT"))
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(2222);
    let username = env::var(var("USER")).unwrap_or_else(|_| "testuser".to_string());
    let mut config = SshTransportConfig::localhost_test(key_path, max_frame_size);
    config.host = host;
    config.port = port;
    config.username = username;
    if let Ok(fingerprint) = env::var(var("HOST_FINGERPRINT")) {
        if !fingerprint.is_empty() {
            config.host_key_policy = SshHostKeyPolicy::pinned_hex(fingerprint);
        }
    }
    // `<PREFIX>_AUTH_AGENT=1` authenticates through the running ssh-agent,
    // which routes the session over the russh leg (`prefers_russh_leg`)
    // instead of libssh2, so the same live tests cover both SSH stacks.
    if env::var(var("AUTH_AGENT")).is_ok_and(|v| v == "1") {
        config.auth_agent = true;
        assert!(
            config.prefers_russh_leg(),
            "{prefix}_AUTH_AGENT=1 must select the russh leg"
        );
    }
    config
}
/// S8a byte-oracle lane. The real rsync server is invoked via sshd's
/// `ForceCommand` tee wrapper, so every byte it emits is captured under
/// `/workspace/real_capture/<ts>/capture_out.bin` and available to later
/// sinergie as a parity oracle.
///
/// This test does not parse the real rsync wire. It proves:
///   1. The real-rsync lane is reachable on the configured port.
///   2. `RemoteCommandFlavor::WrapperParity::upload(..)` produces an
///      invocation the real server accepts (it does not exit with an
///      argument-parse error before emitting anything).
///   3. The server emits a non-empty greeting payload, consistent with
///      rsync protocol 31's initial version exchange.
///
/// Once S8b lands the multiplex demux, the captured bytes from this lane
/// become the fixture the demux is validated against.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture"]
async fn live_real_rsync_lane_emits_protocol_31_greeting() {
    use std::io::Read;
    use std::net::TcpStream as StdTcpStream;
    use std::time::Duration as StdDuration;

    // Conditional skip: this test shares the `cargo test live_tests`
    // selector with the native-lane tests (which use RSNP_TEST_*
    // env vars). When only the native harness is running, the real-rsync
    // env is not set: skip rather than fail so a `live_tests` sweep
    // across lanes works without bespoke filters. `RSNP_TEST_REAL_REQUIRED=1`
    // makes that skip a hard failure for callers that mean to run the lane.
    if !real_lane_active() {
        return;
    }

    let config = base_config_with_prefix("RSNP_TEST_REAL");
    let remote_target = env::var("RSNP_TEST_REAL_REMOTE_UPLOAD_TARGET")
        .expect("RSNP_TEST_REAL_REMOTE_UPLOAD_TARGET must point at the remote target path");

    // Bypass our RSNP codec entirely: we are the client here and we are not
    // supposed to know how to talk real rsync yet. Open a raw exec channel
    // and read whatever the server puts on stdout within a small window.
    let tcp = StdTcpStream::connect((config.host.as_str(), config.port))
        .expect("tcp connect to real-rsync lane");
    tcp.set_read_timeout(Some(StdDuration::from_secs(5)))
        .unwrap();
    tcp.set_write_timeout(Some(StdDuration::from_secs(5)))
        .unwrap();
    let mut sess = ssh2::Session::new().unwrap();
    sess.set_tcp_stream(tcp);
    sess.handshake()
        .expect("ssh handshake against real-rsync lane");

    // Verify the Ed25519 fingerprint if one was pinned, so we fail fast if
    // the harness did not extract it for some reason.
    if let SshHostKeyPolicy::PinnedFingerprintSha256 { sha256_hex } = &config.host_key_policy {
        use sha2::{Digest, Sha256};
        let (host_key, _) = sess
            .host_key()
            .expect("remote host key available after handshake");
        let digest = Sha256::digest(host_key);
        let actual = digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        assert_eq!(
            actual,
            sha256_hex.to_lowercase(),
            "pinned fingerprint does not match real-rsync lane's Ed25519 host key"
        );
    }

    sess.userauth_pubkey_file(&config.username, None, &config.private_key_path, None)
        .expect("pubkey auth against real-rsync lane");
    assert!(sess.authenticated());

    let command = RemoteCommandSpec::upload(remote_target).to_command_line();
    let mut channel = sess.channel_session().unwrap();
    channel.exec(&command).expect("exec real rsync --server");

    let mut greeting = Vec::with_capacity(64);
    let mut tmp = [0u8; 64];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && greeting.is_empty() {
        match channel.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                greeting.extend_from_slice(&tmp[..n]);
                break;
            }
            Err(err) => {
                // libssh2 WOULD_BLOCK is the common case here; loop until
                // either the deadline fires or the server speaks.
                if err.raw_os_error() == Some(11) || err.kind() == std::io::ErrorKind::WouldBlock {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
                panic!("unexpected read error from real rsync greeting: {err}");
            }
        }
    }

    // We deliberately close the channel without responding: the rsync server
    // on the other side will EPIPE and tear down, which is fine: the tee
    // wrapper has already persisted the greeting bytes under
    // /workspace/real_capture/<ts>/capture_out.bin for S8b.
    let _ = channel.close();
    let _ = channel.wait_close();

    assert!(
        !greeting.is_empty(),
        "real rsync server produced no greeting bytes within the deadline"
    );
    // rsync protocol 31 opens the exec channel with a 4-byte LE protocol
    // version (0x1f, 0x00, 0x00, 0x00). We do not assert the exact shape
    // yet (sub-protocol negotiation can add extra preamble bytes on some
    // builds), but the first byte should be the low byte of the version.
    assert!(
        greeting[0] == 0x1f || greeting[0] == 0x20,
        "unexpected first greeting byte {:#04x}: expected 0x1f (protocol 31) or 0x20 (32)",
        greeting[0]
    );
}

/// Shared setup for the production wire-path live tests against stock rsync.
/// Returns `(transport, remote, local, expected)`. Each test MUST pass its
/// own local path env var so parallel cargo tests do not race on the same
/// `<target>.aerotmp` / rename.
fn real_rsync_delta_download_inputs(
    local_env: &str,
) -> (AerorsyncDeltaTransport, String, PathBuf, Vec<u8>) {
    let mut ssh = base_config_with_prefix("RSNP_TEST_REAL");
    // Probe stock rsync --version (not aerorsync_serve).
    ssh.probe_request = RemoteExecRequest {
        program: "rsync".to_string(),
        args: vec!["--version".to_string()],
        environment: Vec::new(),
    };
    // 256 KiB fixture is below the production min_file_size; download has no
    // size gate, but keep min at 0 so a future upload twin stays usable.
    let transport = AerorsyncDeltaTransport::new(ssh, 0);
    let remote = env::var("RSNP_TEST_REAL_REMOTE_DOWNLOAD_TARGET")
        .expect("RSNP_TEST_REAL_REMOTE_DOWNLOAD_TARGET must point at the remote file");
    let local = env_path(local_env);
    let expected = fs::read(env_path("RSNP_TEST_REAL_EXPECT_DOWNLOAD_FILE"))
        .expect("read expected download fixture");
    (transport, remote, local, expected)
}

fn real_rsync_delta_upload_inputs() -> (AerorsyncDeltaTransport, String, PathBuf, PathBuf) {
    let mut ssh = base_config_with_prefix("RSNP_TEST_REAL");
    ssh.probe_request = RemoteExecRequest {
        program: "rsync".to_string(),
        args: vec!["--version".to_string()],
        environment: Vec::new(),
    };
    let transport = AerorsyncDeltaTransport::new(ssh, 0);
    let remote = env::var("RSNP_TEST_REAL_REMOTE_UPLOAD_TARGET")
        .expect("RSNP_TEST_REAL_REMOTE_UPLOAD_TARGET must point at the remote file");
    let workspace = real_workspace();
    (
        transport,
        remote,
        workspace.join("local/upload.bin"),
        workspace.join("upload/target.bin"),
    )
}

/// Production wire path against stock rsync (B3-12 / B3-15 xxh128 path).
///
/// Drives
/// [`AerorsyncDeltaTransport`] / `do_download` against a real `rsync --server
/// --sender` peer. That is the path that negotiates xxh128 by default,
/// confirms rolling hits with truncated block-strong (B3-15), and verifies
/// the sender's whole-file trailer before commit (B3-12).
///
/// Env (same `RSNP_TEST_REAL_*` namespace as the greeting test, plus paths):
/// - `RSNP_TEST_REAL_SSH_KEY`, `HOST`, `PORT`, `USER`, optional `HOST_FINGERPRINT`
/// - `RSNP_TEST_REAL_REMOTE_DOWNLOAD_TARGET` (absolute path on the fixture)
/// - `RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE` (host-side baseline / target)
/// - `RSNP_TEST_REAL_EXPECT_DOWNLOAD_FILE` (expected final bytes)
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture + AerorsyncDeltaTransport"]
async fn live_real_rsync_native_delta_download_verifies_whole_file() {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;

    let (transport, remote, local, expected) =
        real_rsync_delta_download_inputs("RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE");

    // Baseline is already the older basis on disk (harness seeds it). A
    // successful delta reconstructs `expected` and commits atomically.
    let report = transport
        .download_inner(&remote, &local, None)
        .await
        .unwrap_or_else(|e| panic!("native delta download against real rsync failed: {e:?}"));

    let got = fs::read(&local).expect("read reconstructed local target");
    assert_eq!(
        got, expected,
        "reconstructed local bytes must match the remote source"
    );
    assert_eq!(
        report.total_size,
        expected.len() as u64,
        "report.total_size must equal reconstructed length"
    );
    eprintln!(
        "live real-rsync native delta download (default profile): total_size={} bytes_sent={} bytes_received={} speedup={:.2} duration_ms={}",
        report.total_size,
        report.session.bytes_sent,
        report.session.bytes_received,
        speedup_of(&report),
        report.duration_ms
    );
    assert!(
        report.session.bytes_received < report.total_size || report.total_size < 4096,
        "expected a real delta (bytes_received < total_size) for the 256 KiB near-identical basis; got bytes_received={} total={}",
        report.session.bytes_received,
        report.total_size
    );
}

/// Same production wire path with checksum negotiation forced to md5
/// (`AEROFTP_RSYNC_CSUM_ALGOS=md5`), exercising B3-14 whole-file trailer
/// verify and B3-17 block-strong confirm against a stock rsync 3.2.7 peer.
///
/// Uses `RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE_MD5` so it can run in parallel
/// with the xxh128 twin without racing on the same `.aerotmp`.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture + md5 preamble override"]
async fn live_real_rsync_native_delta_download_md5_peer() {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;

    // Force md5 as the only advertised client algo so negotiation cannot
    // prefer xxh128. ChecksumAlgosOverride scopes it to this test's thread.
    let csum_override = ChecksumAlgosOverride::set("md5");

    let (transport, remote, local, expected) =
        real_rsync_delta_download_inputs("RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE_MD5");

    let result = transport.download_inner(&remote, &local, None).await;
    csum_override.expect_consumed();

    let report = result.unwrap_or_else(|e| {
        panic!("native delta download (md5 peer) against real rsync failed: {e:?}")
    });
    let got = fs::read(&local).expect("read reconstructed local target");
    assert_eq!(got, expected, "md5-peer reconstruction must match remote");
    eprintln!(
        "live real-rsync native delta download (md5): total_size={} bytes_sent={} bytes_received={} speedup={:.2}",
        report.total_size, report.session.bytes_sent, report.session.bytes_received, speedup_of(&report)
    );
    assert!(
        report.session.bytes_received < report.total_size || report.total_size < 4096,
        "expected a real delta under md5 block-strong; got bytes_received={} total={}",
        report.session.bytes_received,
        report.total_size
    );
}

/// Y-RSC.3: same production wire path with checksum negotiation forced
/// to the legacy md4 (`AEROFTP_RSYNC_CSUM_ALGOS=md4`), proving a delta
/// transfer with a REAL whole-file verify: before Y-RSC.3 the md4
/// branch was a deliberate no-op. A passing run pins live, against the
/// stock peer, both md4 decisions taken from the rsync 3.2.7 sources:
/// the UNSEEDED trailer (a seeded recompute would mismatch and abort)
/// and the data-then-seed per-block order (a wrong order would confirm
/// no rolling hit and zero the delta, tripping the bytes_received
/// assertion).
///
/// Uses `RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE_MD4` so it can run in
/// parallel with the other twins without racing on the same `.aerotmp`.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture + md4 preamble override"]
async fn live_real_rsync_native_delta_download_md4_peer() {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;

    let csum_override = ChecksumAlgosOverride::set("md4");

    let (transport, remote, local, expected) =
        real_rsync_delta_download_inputs("RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE_MD4");

    let result = transport.download_inner(&remote, &local, None).await;
    csum_override.expect_consumed();

    let report = result.unwrap_or_else(|e| {
        panic!("native delta download (md4 peer) against real rsync failed: {e:?}")
    });
    let got = fs::read(&local).expect("read reconstructed local target");
    assert_eq!(got, expected, "md4-peer reconstruction must match remote");
    eprintln!(
        "live real-rsync native delta download (md4): total_size={} bytes_sent={} bytes_received={} speedup={:.2}",
        report.total_size, report.session.bytes_sent, report.session.bytes_received, speedup_of(&report)
    );
    assert!(
        report.session.bytes_received < report.total_size || report.total_size < 4096,
        "expected a real delta under md4 block-strong; got bytes_received={} total={}",
        report.session.bytes_received,
        report.total_size
    );
}

/// Y-RSC.3: sha1 twin of the md4 test above. sha1 is NOT in our
/// byte-pinned default advertisement; forcing
/// `AEROFTP_RSYNC_CSUM_ALGOS=sha1` makes it the winner against a stock
/// OpenSSL-built rsync (the harness advertises `... md5 md4 sha1 none`).
/// Pins the 20-byte unseeded trailer and the seed-first per-block order
/// of the EVP branch, live.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture + sha1 preamble override"]
async fn live_real_rsync_native_delta_download_sha1_peer() {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;

    let csum_override = ChecksumAlgosOverride::set("sha1");

    let (transport, remote, local, expected) =
        real_rsync_delta_download_inputs("RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE_SHA1");

    let result = transport.download_inner(&remote, &local, None).await;
    csum_override.expect_consumed();

    let report = result.unwrap_or_else(|e| {
        panic!("native delta download (sha1 peer) against real rsync failed: {e:?}")
    });
    let got = fs::read(&local).expect("read reconstructed local target");
    assert_eq!(got, expected, "sha1-peer reconstruction must match remote");
    eprintln!(
        "live real-rsync native delta download (sha1): total_size={} bytes_sent={} bytes_received={} speedup={:.2}",
        report.total_size, report.session.bytes_sent, report.session.bytes_received, speedup_of(&report)
    );
    assert!(
        report.session.bytes_received < report.total_size || report.total_size < 4096,
        "expected a real delta under sha1 block-strong; got bytes_received={} total={}",
        report.session.bytes_received,
        report.total_size
    );
}

/// CLAUDE-AV-B3-18: production download path against stock rsync 3.2.7
/// with each 8-byte checksum winner forced in turn. Before the fix both
/// cases decoded the complete file-list frame as truncated and timed out
/// waiting for a second frame that the server would never send.
///
/// The checksum advertisement is forced through `ChecksumAlgosOverride`,
/// scoped to this test's thread; `FIXTURE_FILES` orders it with the other
/// transfer tests that share the workspace files.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture + xxh64/xxh3 overrides"]
async fn live_real_rsync_native_download_completes_for_xxh64_and_xxh3_peers() {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;

    let workspace = real_workspace();
    let remote_bind = workspace.join("download/target.bin");
    let expected_path = env_path("RSNP_TEST_REAL_EXPECT_DOWNLOAD_FILE");
    // This test swaps in a 1 MiB payload; the delta download tests read the
    // same three files, so they are put back when it ends, pass or fail.
    let _restore = RestoreFixtures::capture(&[
        &remote_bind,
        &expected_path,
        &env_path("RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE"),
    ])
    .expect("read the shared download fixtures before replacing them");
    let baseline = make_incompressible_payload(1024 * 1024, 0xA11C_E55A_55E5_1A11);
    let mut expected_bytes = baseline.clone();
    for byte in &mut expected_bytes[512 * 1024..512 * 1024 + 4096] {
        *byte ^= 0x5A;
    }
    write_bytes(&remote_bind, &expected_bytes);
    write_bytes(&expected_path, &expected_bytes);

    for algorithm in ["xxh64", "xxh3"] {
        let (transport, remote, local, expected) =
            real_rsync_delta_download_inputs("RSNP_TEST_REAL_LOCAL_DOWNLOAD_FILE");
        assert!(
            !expected.is_empty(),
            "the real-rsync fixture must contain a non-empty download target"
        );

        // Each successful download replaces the baseline with the remote
        // bytes. Reintroduce one deterministic difference before every run
        // so both algorithms exercise the transfer path independently.
        fs::write(&local, &baseline).expect("reseed local baseline");

        let csum_override = ChecksumAlgosOverride::set(algorithm);
        let result = transport.download_inner(&remote, &local, None).await;
        csum_override.expect_consumed();

        let report = result.unwrap_or_else(|e| {
            panic!("native download ({algorithm} peer) against real rsync failed: {e:?}")
        });
        let got = fs::read(&local).expect("read reconstructed local target");
        assert_eq!(
            got, expected,
            "{algorithm}-peer reconstruction must match remote"
        );
        assert_eq!(report.total_size, expected.len() as u64);
        eprintln!(
            "live real-rsync native download ({algorithm}): total_size={} bytes_sent={} bytes_received={} copy_blocks={} speedup={:.2} duration_ms={}",
            report.total_size,
            report.session.bytes_sent,
            report.session.bytes_received,
            report.session.copy_blocks,
            speedup_of(&report),
            report.duration_ms
        );
        assert!(
            report.session.copy_blocks > 0,
            "{algorithm} download must decode at least one CopyRun block"
        );
    }
}

/// Production upload path against stock rsync 3.2.7 with each 8-byte
/// checksum winner forced in turn. The baseline is deterministic
/// pseudo-random data with one localised edit, so compressed literals
/// cannot masquerade as delta reuse.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture + xxh64/xxh3 overrides"]
async fn live_real_rsync_native_upload_completes_for_xxh64_and_xxh3_peers() {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;

    let algorithms = env::var("RSNP_TEST_ONLY_CSUM_ALGO")
        .map(|value| vec![value])
        .unwrap_or_else(|_| vec!["xxh64".to_string(), "xxh3".to_string()]);
    for algorithm in algorithms {
        let (transport, remote, local, remote_bind) = real_rsync_delta_upload_inputs();
        let baseline = make_incompressible_payload(1024 * 1024, 0xC0FF_EE11_2233_4455);
        let mut expected = baseline.clone();
        for byte in &mut expected[512 * 1024..512 * 1024 + 4096] {
            *byte ^= 0xA5;
        }
        write_bytes(&remote_bind, &baseline);
        write_bytes(&local, &expected);

        let csum_override = ChecksumAlgosOverride::set(&algorithm);
        let result = transport.upload_inner(&local, &remote, None).await;
        csum_override.expect_consumed();

        let report = result.unwrap_or_else(|e| {
            panic!("native upload ({algorithm} peer) against real rsync failed: {e:?}")
        });
        let got = fs::read(&remote_bind).expect("read reconstructed remote target");
        assert_eq!(
            got, expected,
            "{algorithm}-peer reconstruction must match local source"
        );
        assert_eq!(report.total_size, expected.len() as u64);
        eprintln!(
            "live real-rsync native upload ({algorithm}): total_size={} bytes_sent={} bytes_received={} copy_blocks={} speedup={:.2} duration_ms={}",
            report.total_size,
            report.session.bytes_sent,
            report.session.bytes_received,
            report.session.copy_blocks,
            speedup_of(&report),
            report.duration_ms
        );
        assert!(
            report.session.copy_blocks > 0,
            "{algorithm} upload must emit at least one CopyRun block"
        );
    }
}

/// Upload twin of [`live_real_rsync_native_delta_download_verifies_whole_file`]:
/// the product advertisement, no override. Against a negotiating peer it
/// exercises the negotiated winner; against rsync 3.1.x, which negotiates
/// nothing, it is the MD5 path with classic flag bytes and zlibx. The
/// remote bytes must match the local source and the transfer must be a
/// real delta (`copy_blocks > 0`), not a full resend.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture"]
async fn live_real_rsync_native_upload_verifies_whole_file() {
    let baseline = make_incompressible_payload(1024 * 1024, 0xC0FF_EE11_2233_4455);
    let mut expected = baseline.clone();
    for byte in &mut expected[512 * 1024..512 * 1024 + 4096] {
        *byte ^= 0xA5;
    }
    native_upload_verifies_whole_file(&baseline, &expected).await;
}

/// New data longer than what the sender reads at a time (4 MiB), with what the
/// server has after it: one run of literals made of several records. They are
/// one compressed stream, and a server that reads zlib (rsync 3.1.x) needs each
/// record to go on from the one before.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture"]
async fn live_real_rsync_native_upload_of_a_long_run_verifies_whole_file() {
    let baseline = make_incompressible_payload(1024 * 1024, 0xC0FF_EE11_2233_4455);
    let mut expected = make_incompressible_payload(5 * 1024 * 1024, 0x1099_0000_5A5A_0001);
    expected.extend_from_slice(&baseline);
    native_upload_verifies_whole_file(&baseline, &expected).await;
}

/// Upload `expected` natively over `baseline`.
async fn native_upload_verifies_whole_file(baseline: &[u8], expected: &[u8]) {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;
    let (transport, remote, local, remote_bind) = real_rsync_delta_upload_inputs();
    write_bytes(&remote_bind, baseline);
    write_bytes(&local, expected);

    let report = transport
        .upload_inner(&local, &remote, None)
        .await
        .unwrap_or_else(|e| panic!("native upload against real rsync failed: {e:?}"));
    let got = fs::read(&remote_bind).expect("read reconstructed remote target");
    assert_eq!(got, expected, "reconstruction must match local source");
    assert_eq!(report.total_size, expected.len() as u64);
    eprintln!(
        "live real-rsync native upload (default profile): total_size={} bytes_sent={} bytes_received={} copy_blocks={} speedup={:.2} duration_ms={}",
        report.total_size,
        report.session.bytes_sent,
        report.session.bytes_received,
        report.session.copy_blocks,
        speedup_of(&report),
        report.duration_ms
    );
    assert!(
        report.session.copy_blocks > 0,
        "upload must emit at least one CopyRun block"
    );
}

/// Y-RSC.3: upload twin for the two last-resort compatibility winners.
/// Same harness and assertions as the xxh64/xxh3 loop above: remote
/// bytes byte-identical to the local source AND `copy_blocks > 0`. The
/// latter is the live pin of the per-block seeding order (md4
/// data-then-seed via the builtin branch, sha1 seed-first via EVP): a
/// wrong order would leave the stock generator's signatures
/// unconfirmable and zero the delta. The stock receiver also recomputes
/// our whole-file trailer (`receiver.c` compares `file_sum1/2`), so a
/// seeded trailer would fail the transfer outright.
///
/// The checksum advertisement is forced through `ChecksumAlgosOverride`,
/// scoped to this test's thread; `FIXTURE_FILES` orders it with the other
/// transfer tests that share the workspace files.
#[tokio::test]
#[ignore = "requires the Docker real-rsync SSH fixture + md4/sha1 overrides"]
async fn live_real_rsync_native_upload_completes_for_md4_and_sha1_peers() {
    if !real_lane_active() {
        return;
    }
    let _fixture_files = FIXTURE_FILES.lock().await;

    let algorithms = env::var("RSNP_TEST_ONLY_CSUM_ALGO")
        .map(|value| vec![value])
        .unwrap_or_else(|_| vec!["md4".to_string(), "sha1".to_string()]);
    for algorithm in algorithms {
        let (transport, remote, local, remote_bind) = real_rsync_delta_upload_inputs();
        let baseline = make_incompressible_payload(1024 * 1024, 0x1E9A_C15E_ED00_0001);
        let mut expected = baseline.clone();
        for byte in &mut expected[512 * 1024..512 * 1024 + 4096] {
            *byte ^= 0x3C;
        }
        write_bytes(&remote_bind, &baseline);
        write_bytes(&local, &expected);

        let csum_override = ChecksumAlgosOverride::set(&algorithm);
        let result = transport.upload_inner(&local, &remote, None).await;
        csum_override.expect_consumed();

        let report = result.unwrap_or_else(|e| {
            panic!("native upload ({algorithm} peer) against real rsync failed: {e:?}")
        });
        let got = fs::read(&remote_bind).expect("read reconstructed remote target");
        assert_eq!(
            got, expected,
            "{algorithm}-peer reconstruction must match local source"
        );
        assert_eq!(report.total_size, expected.len() as u64);
        eprintln!(
            "live real-rsync native upload ({algorithm}): total_size={} bytes_sent={} bytes_received={} copy_blocks={} speedup={:.2} duration_ms={}",
            report.total_size,
            report.session.bytes_sent,
            report.session.bytes_received,
            report.session.copy_blocks,
            speedup_of(&report),
            report.duration_ms
        );
        assert!(
            report.session.copy_blocks > 0,
            "{algorithm} upload must emit at least one CopyRun block"
        );
    }
}
