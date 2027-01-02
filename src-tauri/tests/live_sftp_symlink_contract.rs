//! Live characterisation of what `list()` produces for a symlink to a directory.
//!
//! This is NOT the premise of a fix: the `find` walk reads `read_dir`
//! attributes and never sees `is_dir == true` for a link. `list()` is the one
//! path that resolves the target and sets `is_symlink` separately, and it is
//! therefore the only place where `is_walkable_dir()` differs from `is_dir` on
//! any provider in this tree. That is the fact worth pinning.
//!
//! `#[ignore]` by default: it needs the sftp-rsync Docker fixture up, so it is
//! NOT part of the gate. It is run by hand and its output reported, because what
//! it measures is not our behaviour but what the SFTP provider produces against
//! a real server, and that is a question to ask when writing the code rather
//! than on every push.
//!
//!   cd src-tauri/tests/fixtures/sftp-rsync && ./setup.sh
//!   DOCKER_BUILDKIT=0 docker build -t aeroftp-sftp-probe .
//!   docker run -d --name aeroftp-sftp-probe -p 127.0.0.1:2225:22 \
//!       -v "$PWD/ssh_key.pub:/mnt/authorized_keys:ro" aeroftp-sftp-probe
//!   docker exec aeroftp-sftp-probe sh -c 'mkdir -p /workdir/probe/realdir && \
//!       ln -sfn realdir /workdir/probe/linkdir && chown -R testuser /workdir/probe'
//!   cargo test --test live_sftp_symlink_contract -- --ignored --nocapture
//!
//! The delta test creates and removes its own directory in that container.
use ftp_client_gui_lib::providers::{
    ProviderConfig, ProviderFactory, ProviderType, StorageProvider,
};

/// The fixture, connected.
async fn fixture() -> Box<dyn StorageProvider> {
    let key = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/sftp-rsync/ssh_key"
    );
    let mut extra = std::collections::HashMap::new();
    extra.insert("private_key_path".to_string(), key.to_string());
    extra.insert("trust_host_key".to_string(), "true".to_string());
    let cfg = ProviderConfig {
        name: "prd-symlink-probe".to_string(),
        provider_type: ProviderType::Sftp,
        host: "127.0.0.1".to_string(),
        port: Some(2225),
        username: Some("testuser".to_string()),
        password: None,
        initial_path: Some("/".to_string()),
        extra,
    };
    let mut provider = ProviderFactory::create(&cfg).expect("provider");
    provider.connect().await.expect("connect to the fixture");
    provider
}

struct DeltaFixture(String);

impl DeltaFixture {
    fn docker(&self, args: &[&str]) -> bool {
        std::process::Command::new("docker")
            .args([
                "exec",
                "-u",
                "testuser",
                "-w",
                &self.0,
                "aeroftp-sftp-probe",
            ])
            .args(args)
            .status()
            .is_ok_and(|status| status.success())
    }

    fn create() -> Self {
        let path = format!("/workdir/probe/delta-{}", uuid::Uuid::new_v4().simple());
        assert!(std::process::Command::new("docker")
            .args([
                "exec",
                "-u",
                "testuser",
                "aeroftp-sftp-probe",
                "mkdir",
                &path
            ])
            .status()
            .unwrap()
            .success());
        let dir = Self(path);
        assert!(dir.docker(&["touch", "delta-target.bin", "delta-file.bin"]));
        assert!(dir.docker(&["ln", "-s", "delta-target.bin", "delta-link.bin"]));
        dir
    }
}

impl Drop for DeltaFixture {
    fn drop(&mut self) {
        if !self.docker(&[
            "rm",
            "-f",
            "delta-link.bin",
            "delta-target.bin",
            "delta-file.bin",
        ]) || !std::process::Command::new("docker")
            .args([
                "exec",
                "-u",
                "testuser",
                "aeroftp-sftp-probe",
                "rmdir",
                &self.0,
            ])
            .status()
            .is_ok_and(|status| status.success())
        {
            eprintln!("Could not clean up {}", self.0);
        }
    }
}

/// An upload over a link writes into the file it leads to and leaves the link,
/// while one over a file still goes by delta: the single upload and the batch.
#[tokio::test]
#[ignore = "live: needs the sftp-rsync fixture on :2225 in aeroftp-sftp-probe"]
async fn a_delta_upload_leaves_a_link_in_its_place() {
    use ftp_client_gui_lib::delta_sync_rsync::{
        open_delta_batch, try_delta_transfer, try_delta_upload_with_batch, DeltaStop, SyncDirection,
    };

    let mut p = fixture().await;
    let probe = DeltaFixture::create();
    let target = format!("{}/delta-target.bin", probe.0);
    let dir = tempfile::tempdir().expect("tempdir");
    let local = dir.path().join("local.bin");
    let local_text = local.to_string_lossy().into_owned();
    for (name, goes_by_delta) in [("delta-link.bin", false), ("delta-file.bin", true)] {
        let remote = format!("{}/{name}", probe.0);
        assert_eq!(
            p.stat(&remote).await.unwrap().is_symlink,
            !goes_by_delta,
            "initial {name}"
        );
        for (round, batched) in [(1u8, false), (2, true)] {
            std::fs::write(&local, vec![round; 2 * 1024 * 1024]).expect("local file");
            let result = if batched {
                let batch = open_delta_batch(p.as_mut()).await.expect("batch login");
                let mut batch = batch.expect("a session reusing batch");
                let result = try_delta_upload_with_batch(
                    p.as_mut(),
                    batch.as_mut(),
                    &local,
                    &remote,
                    DeltaStop::OnDrop,
                )
                .await;
                batch.finalize().await.expect("finalize");
                result
            } else {
                try_delta_transfer(
                    p.as_mut(),
                    SyncDirection::Upload,
                    &local,
                    &remote,
                    DeltaStop::OnDrop,
                )
                .await
                .expect("delta is available")
            };
            let label = format!("{name} batched={batched}: {:?}", result.fallback_reason);
            assert_eq!(result.used_delta, goes_by_delta, "{label}");
            if !result.used_delta {
                p.upload(&local_text, &remote, None).await.expect("upload");
            }
            let entry = p.stat(&remote).await.expect("stat");
            assert_eq!(entry.is_symlink, !goes_by_delta, "{label}");
            let written = if goes_by_delta {
                remote.as_str()
            } else {
                target.as_str()
            };
            let bytes = p.download_to_bytes(written).await.expect("read back");
            assert_eq!(bytes.len(), 2 * 1024 * 1024, "{label}");
            assert!(bytes.iter().all(|byte| *byte == round), "{label}");
        }
    }
}

#[tokio::test]
#[ignore = "live: needs the sftp-rsync fixture on :2225 with /workdir/probe/linkdir -> realdir"]
async fn a_symlink_to_a_directory_reports_both_is_dir_and_is_symlink() {
    let mut p = fixture().await;
    let entries = p.list("/workdir/probe").await.expect("list");

    let link = entries
        .iter()
        .find(|e| e.name == "linkdir")
        .expect("linkdir present");
    println!(
        "MEASURED linkdir: is_dir={} is_symlink={} link_target={:?} perms={:?}",
        link.is_dir, link.is_symlink, link.link_target, link.permissions
    );

    // The defect: the walk sees a directory.
    assert!(
        link.is_dir,
        "SFTP resolves the target, so a link to a dir reports is_dir"
    );
    // The fix: the contract has something to refuse it on.
    assert!(
        link.is_symlink,
        "and it must also report is_symlink, or is_walkable_dir cannot help"
    );
    assert!(
        !link.is_walkable_dir(),
        "so the contract refuses the descent"
    );
}
