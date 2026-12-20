// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::engine::{many_files_result, purge_deleted_files_with_identities, scratch_dir_error};
use super::*;

#[test]
fn test_parse_benchmark_size_bare_number_is_mib() {
    // Issue #277: a bare benchmark size is MiB, not bytes.
    assert_eq!(parse_benchmark_size("1").unwrap(), 1024 * 1024);
    assert_eq!(parse_benchmark_size("10").unwrap(), 10 * 1024 * 1024);
    assert_eq!(parse_benchmark_size(" 100 ").unwrap(), 100 * 1024 * 1024);
    // Explicit suffixes keep their 1024-power meaning.
    assert_eq!(parse_benchmark_size("64K").unwrap(), 64 * 1024);
    assert_eq!(parse_benchmark_size("4M").unwrap(), 4 * 1024 * 1024);
    assert_eq!(parse_benchmark_size("1G").unwrap(), 1024 * 1024 * 1024);
    assert!(parse_benchmark_size("").is_err());
    assert!(parse_benchmark_size("abc").is_err());
}

#[test]
fn test_many_files_config_bare_file_size_is_mib() {
    // `--file-count 10 --file-size 1` must be ten 1 MiB files, not 1-byte.
    let mf = resolve_many_files_config(Some(10), "1")
        .expect("valid config")
        .expect("workload requested");
    assert_eq!(mf.file_count, 10);
    assert_eq!(mf.file_size_bytes, 1024 * 1024);
}

#[test]
fn benchmark_percentile_handles_edge_cases() {
    assert_eq!(benchmark_percentile(&[], 50.0), 0.0);
    assert_eq!(benchmark_percentile(&[42.0], 50.0), 42.0);
    assert_eq!(benchmark_percentile(&[42.0], 95.0), 42.0);
    let v = vec![1.0, 2.0, 3.0, 4.0, 5.0];
    assert_eq!(benchmark_percentile(&v, 50.0), 3.0);
    assert!((benchmark_percentile(&v, 95.0) - 4.8).abs() < 1e-9);
    assert_eq!(benchmark_percentile(&v, 0.0), 1.0);
    assert_eq!(benchmark_percentile(&v, 100.0), 5.0);
}

#[test]
fn benchmark_stats_reject_mean_field_only_returns_p50_p95() {
    let v = vec![10.0, 20.0, 30.0, 40.0, 50.0];
    let stats = benchmark_stats_from(&v);
    assert_eq!(stats.min, 10.0);
    assert_eq!(stats.max, 50.0);
    assert_eq!(stats.p50, 30.0);
    // The schema explicitly forbids `mean`; verify Serialize does not
    // emit one and that the only fields are the documented five.
    let json = serde_json::to_value(&stats).unwrap();
    let obj = json.as_object().expect("stats is an object");
    let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
    keys.sort();
    assert_eq!(keys, vec!["max", "min", "p50", "p95", "stddev"]);
}

#[test]
fn benchmark_stats_stddev_is_population() {
    // variance = ((-2)^2 + (-1)^2 + 0 + 1^2 + 2^2) / 5 = 10/5 = 2
    // stddev = sqrt(2) ≈ 1.41421356
    let v = vec![1.0, 2.0, 3.0, 4.0, 5.0];
    let stats = benchmark_stats_from(&v);
    assert!((stats.stddev - 2_f64.sqrt()).abs() < 1e-9);
}

#[test]
fn benchmark_resolve_config_quick_defaults() {
    let cfg = resolve_benchmark_config(BenchmarkLevel::Quick, None, None, None).unwrap();
    assert_eq!(cfg.sizes_bytes, vec![10 * 1024 * 1024]);
    assert_eq!(cfg.runs_per_size, 1);
    assert_eq!(cfg.warmup_runs, 0);
    assert_eq!(cfg.operations, vec!["upload", "download", "latency"]);
}

#[test]
fn a_refused_trash_purge_is_reported() {
    let (mut errors, mut notes) = (Vec::new(), Vec::new());
    assert!(!note_trash_purge(
        "aeroftp-bench",
        Ok(false),
        &mut errors,
        &mut notes
    ));
    assert!(note_trash_purge(
        "aeroftp-bench",
        Ok(true),
        &mut errors,
        &mut notes
    ));
    assert!(errors.is_empty(), "{errors:?}");
    assert!(!note_trash_purge(
        "aeroftp-bench",
        Err(ProviderError::Other("2 items named 'aeroftp-bench'".into())),
        &mut errors,
        &mut notes,
    ));
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].starts_with("trash purge of aeroftp-bench failed")
            && errors[0].ends_with("2 items named 'aeroftp-bench'"),
        "{errors:?}"
    );
}

/// #368 (Ehud's OneDrive): the error of a scratch folder that could not be
/// made names the folder and where it was made, so a report says which
/// folder the provider refused.
#[test]
fn ehud_368_a_refused_scratch_folder_names_where_it_was_made() {
    let error = ProviderError::Other("mkdir failed: itemNotFound".into());
    let relative = scratch_dir_error("aeroftp-bench/run", "", &error);
    assert!(
        relative.starts_with(
            "benchmark cannot create its scratch folder 'aeroftp-bench/run' in the profile's start folder '/': mkdir failed: itemNotFound"
        ),
        "{relative}"
    );
    let absolute = scratch_dir_error("/Docs/aeroftp-bench/run", "/Docs", &error);
    assert!(
        absolute
            .starts_with("benchmark cannot create its scratch folder '/Docs/aeroftp-bench/run': "),
        "{absolute}"
    );
    // The start folder is named as given: `team ` and a name of spaces are
    // folders of their own, not `team` and the root.
    for start in ["team ", "   "] {
        let named = scratch_dir_error("aeroftp-bench/run", start, &error);
        assert!(
            named.contains(&format!("in the profile's start folder '{start}':")),
            "{named}"
        );
    }
}

/// #368 (Ehud): a client that cannot purge its provider's trash by design
/// (pCloud through OAuth) is told as a note: the folder was deleted and stays
/// in the trash. It is not a failed purge.
#[test]
fn a_trash_this_login_cannot_purge_is_a_note_not_a_failure() {
    let (mut errors, mut notes) = (Vec::new(), Vec::new());
    assert!(!note_trash_purge(
        "aeroftp-bench",
        Err(ProviderError::NotSupported(
            "an OAuth login cannot empty it".into()
        )),
        &mut errors,
        &mut notes,
    ));
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        notes,
        ["aeroftp-bench was deleted and stays in the provider's trash: an OAuth login cannot empty it"]
    );
}

#[test]
fn benchmark_overrides_apply_at_a_preset_level() {
    // The MCP tool describes `sizes`, `runs` and `operations` as applying at
    // any level; this is the behaviour that description rests on (#368).
    let cfg = resolve_benchmark_config(
        BenchmarkLevel::Quick,
        Some("1M,4M"),
        Some(2),
        Some("upload"),
    )
    .unwrap();
    assert_eq!(cfg.sizes_bytes, vec![1024 * 1024, 4 * 1024 * 1024]);
    assert_eq!(cfg.runs_per_size, 2);
    assert_eq!(cfg.operations, vec!["upload"]);
}

#[test]
fn benchmark_resolve_config_standard_defaults() {
    let cfg = resolve_benchmark_config(BenchmarkLevel::Standard, None, None, None).unwrap();
    assert_eq!(cfg.sizes_bytes.len(), 3);
    assert_eq!(cfg.runs_per_size, 3);
    assert_eq!(cfg.warmup_runs, 1);
    assert!(cfg.operations.contains(&"upload"));
    assert!(cfg.operations.contains(&"download"));
    assert!(cfg.operations.contains(&"list"));
}

#[test]
fn benchmark_resolve_config_rejects_invalid_operations() {
    let err = resolve_benchmark_config(BenchmarkLevel::Standard, None, None, Some("upload,nope"))
        .unwrap_err();
    assert!(err.contains("unknown operation"));
}

#[test]
fn benchmark_resolve_config_rejects_oversized_payload() {
    // 10 GiB > 5 GiB cap
    let err =
        resolve_benchmark_config(BenchmarkLevel::Custom, Some("10G"), None, None).unwrap_err();
    assert!(err.contains("5 GiB"));
}

#[test]
fn benchmark_resolve_config_rejects_zero_size() {
    let err = resolve_benchmark_config(BenchmarkLevel::Custom, Some("0"), None, None).unwrap_err();
    assert!(err.to_lowercase().contains("zero"));
}

#[test]
fn benchmark_resolve_config_clamps_runs() {
    let cfg = resolve_benchmark_config(BenchmarkLevel::Standard, None, Some(99), None).unwrap();
    assert_eq!(cfg.runs_per_size, 20);
}

#[test]
fn mkdir_ladder_builds_relative_cumulative_paths() {
    assert_eq!(
        benchmark_mkdir_ladder("aeroftp-bench/rid"),
        vec!["aeroftp-bench".to_string(), "aeroftp-bench/rid".to_string()]
    );
}

#[test]
fn mkdir_ladder_preserves_leading_slash() {
    assert_eq!(
        benchmark_mkdir_ladder("/Private/aeroftp-bench/rid"),
        vec![
            "/Private".to_string(),
            "/Private/aeroftp-bench".to_string(),
            "/Private/aeroftp-bench/rid".to_string(),
        ]
    );
}

#[test]
fn mkdir_ladder_empty_for_root_or_blank() {
    assert!(benchmark_mkdir_ladder("").is_empty());
    assert!(benchmark_mkdir_ladder("/").is_empty());
    assert!(benchmark_mkdir_ladder("///").is_empty());
}

#[test]
fn mkdir_ladder_ignores_trailing_and_duplicate_slashes() {
    assert_eq!(
        benchmark_mkdir_ladder("a//b/"),
        vec!["a".to_string(), "a/b".to_string()]
    );
}

#[test]
fn mkdir_ladder_covers_put_recursive_ancestor_chain() {
    // cmd_put_recursive pre-creates this chain before any STOR, so a
    // nested target with no pre-existing parents no longer stalls on
    // FTP/FTPS.
    assert_eq!(
        benchmark_mkdir_ladder("/a/b/src"),
        vec!["/a".to_string(), "/a/b".to_string(), "/a/b/src".to_string(),]
    );
}

#[test]
fn many_files_config_absent_when_not_requested() {
    assert!(resolve_many_files_config(None, "64K").unwrap().is_none());
    assert!(resolve_many_files_config(Some(0), "64K").unwrap().is_none());
}

#[test]
fn many_files_config_resolves_count_and_size() {
    let mf = resolve_many_files_config(Some(100), "64K")
        .unwrap()
        .expect("workload requested");
    assert_eq!(mf.file_count, 100);
    assert_eq!(mf.file_size_bytes, 64 * 1024);
}

#[test]
fn many_files_config_rejects_excessive_count() {
    let err = resolve_many_files_config(Some(BENCHMARK_MAX_FILE_COUNT + 1), "1K").unwrap_err();
    assert!(err.contains("cap"), "got: {}", err);
}

#[test]
fn many_files_config_rejects_zero_size() {
    let err = resolve_many_files_config(Some(10), "0").unwrap_err();
    assert!(err.contains("zero"), "got: {}", err);
}

#[test]
fn many_files_config_rejects_oversized_aggregate() {
    // 100k files x 1 MiB = ~100 GiB, well over the 5 GiB cap.
    let err = resolve_many_files_config(Some(100_000), "1M").unwrap_err();
    assert!(err.contains("5 GiB cap"), "got: {}", err);
}

#[test]
fn many_files_result_carries_files_per_second_and_count() {
    let r = many_files_result(
        "s3",
        false,
        "rid",
        "upload-all",
        64 * 1024,
        3,
        250.0,
        &[3.0, 4.0, 5.0],
        Some(&[120.0, 130.0, 140.0]),
        0,
    );
    assert_eq!(r.operation, "upload-all");
    assert_eq!(r.file_count, Some(3));
    assert_eq!(r.files_per_second, Some(250.0));
    assert_eq!(r.runs, 3);
    assert!(r.throughput_mbps.is_some());
    assert_eq!(r.latency_ms.p50, 4.0);
    assert_eq!(r.raw_runs.len(), 3);
    // Serialized many-files result must still pass the PII sweep.
    let pretty = serde_json::to_string_pretty(&r).unwrap();
    assert!(benchmark_sanitization_sweep(&pretty).is_ok());
    assert!(pretty.contains("files_per_second"));
    assert!(pretty.contains("file_count"));
}

#[test]
fn benchmark_sanitization_sweep_passes_clean_payload() {
    let clean = r#"{"protocol":"s3","provider_hint":"amazon-s3-eu-west-1","level":"standard"}"#;
    assert!(benchmark_sanitization_sweep(clean).is_ok());
}

#[test]
fn benchmark_sanitize_replaces_email() {
    // Provider errors often embed the account email: must be substituted,
    // not rejected.
    let dirty = r#"{"errors":["upload failed for user@example.com"]}"#.to_string();
    let cleaned = benchmark_sanitize(dirty);
    assert!(!cleaned.contains("user@example.com"));
    assert!(cleaned.contains("<redacted>@<redacted>"));
    // After substitution the assertion sweep must pass.
    assert!(benchmark_sanitization_sweep(&cleaned).is_ok());
}

#[test]
fn benchmark_sanitize_replaces_aws_key() {
    let dirty = r#"{"note":"AKIAIOSFODNN7EXAMPLE oops"}"#.to_string();
    let cleaned = benchmark_sanitize(dirty);
    assert!(!cleaned.contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(cleaned.contains("AKIA<redacted>"));
    assert!(benchmark_sanitization_sweep(&cleaned).is_ok());
}

#[test]
fn benchmark_sanitize_replaces_ipv4() {
    let dirty = r#"{"host":"192.168.1.1"}"#.to_string();
    let cleaned = benchmark_sanitize(dirty);
    assert!(!cleaned.contains("192.168.1.1"));
    assert!(cleaned.contains("<redacted-ip>"));
    assert!(benchmark_sanitization_sweep(&cleaned).is_ok());
}

#[test]
fn benchmark_sanitization_sweep_blocks_unsanitized_email() {
    // Belt-and-suspenders: if benchmark_sanitize is bypassed and PII
    // slips through, the assertion sweep must still flag it.
    let dirty = r#"{"submitter":"user@example.com"}"#;
    let err = benchmark_sanitization_sweep(dirty).unwrap_err();
    assert!(err.to_lowercase().contains("email"));
}

#[test]
fn benchmark_sanitization_sweep_blocks_linux_home_path() {
    let dirty = r#"{"path":"/home/alice/secret"}"#;
    let err = benchmark_sanitization_sweep(dirty).unwrap_err();
    assert!(err.contains("Linux"));
}

#[test]
fn benchmark_provider_hint_anonymize_extra_emits_hash_only() {
    let (hint, hash) = benchmark_provider_hint("s3", true, "report-id-123");
    assert!(hint.is_none());
    let h = hash.expect("hash present");
    assert_eq!(h.len(), 16, "hash truncated to 16 hex chars");
    assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn benchmark_provider_hint_normal_emits_hint_only() {
    let (hint, hash) = benchmark_provider_hint("webdav", false, "rid");
    assert_eq!(hint.as_deref(), Some("webdav"));
    assert!(hash.is_none());
}

#[test]
fn benchmark_remote_roots_respect_profile_initial_path() {
    let (base, root) = benchmark_remote_roots("/workdir", "rid");
    assert_eq!(base, "/workdir/aeroftp-bench");
    assert_eq!(root, "/workdir/aeroftp-bench/rid");
}

#[test]
fn benchmark_remote_roots_stay_relative_without_initial_path() {
    let (base, root) = benchmark_remote_roots("", "rid");
    assert_eq!(base, "aeroftp-bench");
    assert_eq!(root, "aeroftp-bench/rid");
}

/// Requested 79: on Proton Drive a relative or empty `--test-root-prefix`
/// lands where the session starts (My Files in CLI mode), not between the
/// account's sections; an absolute prefix, and any prefix on another
/// provider, is taken as given, as before.
#[test]
fn a_relative_prefix_lands_in_the_proton_start_folder() {
    use crate::providers::ProviderType::{Proton, Sftp};
    let prefix = benchmark_effective_prefix("AeroFTP-live-tests/r83", Proton, "/my-files");
    assert_eq!(prefix, "/my-files/AeroFTP-live-tests/r83");
    assert_eq!(
        benchmark_remote_roots_from_prefix(&prefix, "id"),
        (
            "/my-files/AeroFTP-live-tests/r83".to_string(),
            "/my-files/AeroFTP-live-tests/r83/id".to_string()
        )
    );
    assert_eq!(
        benchmark_effective_prefix("", Proton, "/my-files"),
        "/my-files"
    );
    assert_eq!(
        benchmark_effective_prefix("/my-files/x", Proton, "/my-files"),
        "/my-files/x"
    );
    // Native mode starts at its root, My Files.
    assert_eq!(benchmark_effective_prefix("x", Proton, "/"), "/x");
    // Another provider: unchanged.
    assert_eq!(benchmark_effective_prefix("x", Sftp, ""), "x");
    assert_eq!(benchmark_effective_prefix("", Sftp, ""), "");
}

#[test]
fn benchmark_remote_roots_from_prefix_keeps_user_subpath() {
    let (base, root) = benchmark_remote_roots_from_prefix("/Drive/aeroftp-bench", "rid");
    assert_eq!(base, "/Drive/aeroftp-bench");
    assert_eq!(root, "/Drive/aeroftp-bench/rid");
}

#[test]
fn benchmark_remote_roots_from_prefix_normalizes_trailing_slash() {
    let (base, root) = benchmark_remote_roots_from_prefix("/Drive/bench/", "rid");
    assert_eq!(base, "/Drive/bench");
    assert_eq!(root, "/Drive/bench/rid");
}

#[test]
fn benchmark_remote_roots_from_prefix_prepends_leading_slash() {
    let (base, root) = benchmark_remote_roots_from_prefix("home/aeroftp", "rid");
    assert_eq!(base, "/home/aeroftp");
    assert_eq!(root, "/home/aeroftp/rid");
}

/// `--test-root-prefix` is taken as given, spaces included: it was trimmed,
/// so a run asked for ` /data ` scratched in `/data`, another folder, and a
/// prefix of spaces in the root.
#[test]
fn a_test_root_prefix_keeps_its_spaces() {
    use crate::providers::ProviderType::{Proton, Sftp};
    for (prefix, base) in [
        ("/data ", "/data "),
        ("/data /", "/data "),
        (" data", "/ data"),
        (" /data", "/ /data"),
        ("   ", "/   "),
    ] {
        assert_eq!(
            benchmark_remote_roots_from_prefix(prefix, "rid"),
            (base.to_string(), format!("{base}/rid")),
            "{prefix:?}"
        );
    }
    assert_eq!(
        benchmark_effective_prefix(" x ", Proton, "/my-files"),
        "/my-files/ x "
    );
    assert_eq!(
        benchmark_effective_prefix(" /x", Proton, "/my-files"),
        "/my-files/ /x"
    );
    assert_eq!(
        benchmark_effective_prefix("   ", Proton, "/my-files"),
        "/my-files/   "
    );
    assert_eq!(benchmark_effective_prefix(" /x ", Sftp, ""), " /x ");
}

#[test]
fn benchmark_remote_roots_from_prefix_falls_back_to_root() {
    let (base, root) = benchmark_remote_roots_from_prefix("/", "rid");
    assert_eq!(base, "/");
    assert_eq!(root, "/rid");
}

#[test]
fn benchmark_rounded_hour_utc_omits_subhour_precision() {
    let stamp = benchmark_rounded_hour_utc();
    assert!(stamp.ends_with(":00:00Z"), "got {}", stamp);
    assert_eq!(stamp.len(), 20);
}

#[test]
fn benchmark_tod_bucket_returns_known_label() {
    let label = benchmark_tod_bucket();
    assert!(matches!(
        label,
        "night" | "morning" | "afternoon" | "evening"
    ));
}

#[test]
fn benchmark_report_serializes_to_schema_v1() {
    let report = BenchmarkReport {
        schema_version: 1,
        report_id: "11111111-2222-3333-4444-555555555555".into(),
        generated_at: "2026-05-06T15:00:00Z".into(),
        cli: BenchmarkCliMeta {
            version: "3.8.0".into(),
            build_target: "x86_64-unknown-linux-gnu".into(),
            rustc: "1.75.0".into(),
        },
        level: BenchmarkLevel::Quick,
        access: "SFTP".into(),
        service: "Custom".into(),
        mode: None,
        environment: BenchmarkEnvironment {
            asn_bucket: None,
            country_bucket: None,
            tod_bucket: "afternoon".into(),
            os_family: "linux".into(),
            os_arch: "x86_64".into(),
            cpu_class: "x64-modern".into(),
        },
        consent: BenchmarkConsent {
            publish: false,
            anonymize_extra: false,
        },
        results: vec![],
        summary: BenchmarkSummary {
            total_runs: 0,
            total_bytes_transferred: 0,
            total_duration_ms: 0,
            errors: vec![],
        },
        notes: vec![],
        signal: None,
        private_paths: vec![],
    };
    let v: serde_json::Value = serde_json::to_value(&report).unwrap();
    assert!(
        v.get("notes").is_none(),
        "an ordinary run must not carry an empty notes array"
    );
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["level"], "quick");
    assert!(v["environment"].get("asn_bucket").is_none());
    assert_eq!(v["consent"]["publish"], false);
    // Pass through sanitization sweep on a real serialized payload.
    let pretty = serde_json::to_string_pretty(&report).unwrap();
    assert!(benchmark_sanitization_sweep(&pretty).is_ok());
}

#[test]
fn a_tool_argument_names_a_level() {
    assert_eq!(BenchmarkLevel::parse("quick"), Some(BenchmarkLevel::Quick));
    assert_eq!(BenchmarkLevel::parse(" Deep "), Some(BenchmarkLevel::Deep));
    assert_eq!(BenchmarkLevel::parse("fast"), None);
}

#[test]
fn the_scratch_base_joins_the_start_path_on_a_folder_boundary() {
    let (base, root) = benchmark_remote_roots("/", "rid");
    assert_eq!(
        (base.as_str(), root.as_str()),
        ("aeroftp-bench", "aeroftp-bench/rid")
    );
    // A start path that is a prefix of `aeroftp-bench` is still a folder of
    // its own: the CLI resolver it replaces matched the prefix as a string
    // and dropped it.
    let (base, _) = benchmark_remote_roots("aero", "rid");
    assert_eq!(base, "aero/aeroftp-bench");
    // A start path whose name ends in a space is that folder, not another.
    let (base, _) = benchmark_remote_roots("/srv/data ", "rid");
    assert_eq!(base, "/srv/data /aeroftp-bench");
}

#[test]
fn the_service_column_names_a_preset_and_hides_a_custom_host() {
    assert_eq!(
        benchmark_service_label(ProviderType::WebDav, Some("koofr")),
        "Koofr"
    );
    assert_eq!(benchmark_service_label(ProviderType::Sftp, None), "Custom");
    assert_eq!(
        benchmark_service_label(ProviderType::PCloud, None),
        "pCloud Drive"
    );
}

#[test]
fn a_report_leaves_with_its_pii_substituted() {
    let report = test_report(vec!["upload failed for user@example.com at 10.1.2.3".into()]);
    let json = sanitized_report_json(&report).unwrap();
    assert!(!json.contains("user@example.com"), "{json}");
    assert!(!json.contains("10.1.2.3"), "{json}");
    assert!(json.contains("<redacted>@<redacted>"));
    // The raw serialization carries both: this is what `--format json`
    // printed before it went through this function.
    let raw = serde_json::to_string_pretty(&report).unwrap();
    assert!(raw.contains("user@example.com"));
}

fn test_report(errors: Vec<String>) -> BenchmarkReport {
    BenchmarkReport {
        schema_version: 1,
        report_id: "rid".into(),
        generated_at: "2026-10-08T15:00:00Z".into(),
        cli: BenchmarkCliMeta {
            version: "0".into(),
            build_target: "x".into(),
            rustc: "x".into(),
        },
        level: BenchmarkLevel::Quick,
        access: "SFTP".into(),
        service: "Custom".into(),
        mode: None,
        environment: BenchmarkEnvironment {
            asn_bucket: None,
            country_bucket: None,
            tod_bucket: "afternoon".into(),
            os_family: "linux".into(),
            os_arch: "x86_64".into(),
            cpu_class: "x64-modern".into(),
        },
        consent: BenchmarkConsent {
            publish: false,
            anonymize_extra: false,
        },
        results: vec![],
        summary: BenchmarkSummary {
            total_runs: 0,
            total_bytes_transferred: 0,
            total_duration_ms: 0,
            errors,
        },
        notes: vec![],
        signal: None,
        private_paths: vec![],
    }
}

// ── The engine on an in-memory remote ────────────────────────────────

mod engine_runs {
    use super::*;
    use crate::providers::{RemoteEntry, StorageProvider};
    use async_trait::async_trait;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct Remote {
        files: BTreeMap<String, Vec<u8>>,
        dirs: BTreeSet<String>,
        uploads: u32,
        /// Every upload is refused, as by a server out of quota.
        refuse_uploads: bool,
        /// Every download waits forever, as from an unreachable server.
        hang_downloads: bool,
        /// Every existence check after the first upload fails, as on a
        /// connection that dropped during the run.
        fail_exists: bool,
        /// A folder three levels deep is refused, as FileLu refused the run
        /// folder under a prefix folder it had just created.
        refuse_deep_mkdir: bool,
        /// Every folder is refused, as OneDrive refused the scratch folder
        /// (#368).
        refuse_mkdir: bool,
        /// The folder `pwd` reports, `/` when unset.
        cwd: Option<String>,
        /// `pwd` never answers, as an FTP server that stopped.
        hang_pwd: bool,
        /// The provider it passes for, SFTP when unset.
        kind: Option<ProviderType>,
        /// Every folder asked for, in order.
        mkdirs: Vec<String>,
        /// A folder whose parent does not exist is refused, as Koofr and
        /// most WebDAV servers do (#368).
        require_parent: bool,
        /// This folder is refused as forbidden (403).
        deny_mkdir: Option<String>,
        /// Every existence check waits forever.
        hang_exists: bool,
        /// A file that lands right after its folder is listed, as one
        /// written by someone else between the check and the removal.
        arrive_after_list: Option<String>,
        /// This folder is refused with a server error, as a base Koofr
        /// would not create.
        fail_mkdir_of: Option<String>,
        /// Creating a folder inside this one never answers.
        hang_mkdir_under: Option<String>,
        /// A mkdir of a path starting with this finds a folder already there.
        collide_mkdir_prefix: Option<String>,
        /// The mkdir of this folder makes it on the server and then never
        /// answers, as a reply lost after the server acted.
        commit_then_hang_mkdir: Option<String>,
        /// The same for the mkdir of any folder directly in this one.
        commit_then_hang_mkdir_in: Option<String>,
        /// The first request about a path starting with this (its existence
        /// check or its mkdir) finds a folder another client made there,
        /// holding `theirs.bin`.
        foreign_dir_prefix: Option<String>,
        /// A mkdir of a folder that is already there answers success, as
        /// Azure Blob does for its marker.
        mkdir_ok_if_exists: bool,
        /// `exists` answers false for a folder, as an object store's HEAD of
        /// the key without its trailing slash does (Azure Blob, S3).
        exists_misses_dirs: bool,
        /// The first existence check of a path starting with this, the
        /// prefix itself aside, fails on the connection.
        exists_transport_prefix: Option<String>,
        /// The first listing of this folder fails on the connection.
        list_transport_of: Option<String>,
        /// A removal bound to an identity is refused as not supported, as
        /// WebDAV refuses it: a folder DELETE takes no precondition.
        identity_removal_unsupported: bool,
        /// Listing a folder that does not exist is an error, not an empty
        /// list.
        list_missing_not_found: bool,
        /// Every trash identity capture fails.
        fail_capture: bool,
        /// A removed folder goes to `trash`, as on a cloud with a bin.
        has_trash: bool,
        /// What the trash holds, by the path each item had.
        trash: BTreeSet<String>,
        /// Identities are captured (`id:<path>`) and a purge with one
        /// takes only the item it names.
        with_ids: bool,
        /// After its first identity capture this folder is replaced by
        /// another of the name holding `theirs.bin`, as another client may
        /// do; its later captures name the replacement. Ending in `-`, it
        /// names the first folder captured whose name starts with it, in
        /// the folder it is in (the run folder `aeroftp-bench-<id>`).
        swap_after_capture: Option<String>,
        /// Whether `swap_after_capture` has happened.
        swapped: bool,
        /// A folder made whose name starts with this is moved away by
        /// another client as soon as it is made; with `with_ids`, a capture
        /// of a path that holds nothing then finds no identity.
        moved_away_after_mkdir: Option<String>,
        /// Every identity capture waits forever.
        hang_capture: bool,
        /// Every recursive removal is refused, as by a server that denies it.
        refuse_recursive_removal: bool,
        /// The first upload of each run waits at this barrier, so two runs
        /// both have their folder before either goes on; the second run then
        /// holds after its first upload until `upload_hold` gets a permit.
        upload_gate: Option<Arc<tokio::sync::Barrier>>,
        upload_hold: Option<Arc<tokio::sync::Semaphore>>,
        /// The folders whose first upload went through the gate, in order.
        gated: Vec<String>,
        /// The first removal of a folder whose name starts with this is
        /// followed by another folder of the name holding `theirs.bin`, or
        /// empty with `reappear_empty`.
        reappear_after_removal: Option<String>,
        reappear_empty: bool,
        /// Every path a purge was asked for, in order.
        purges: Vec<String>,
        /// Items of these paths were in the trash before the run, not put
        /// there by it. A purge that looks the trash up by path takes one of
        /// them first, as a search by name may.
        older_trash: BTreeSet<String>,
        /// The first mkdir of this folder fails with a transport error
        /// (`network` or `timeout`), as a connection that dropped.
        transport_error_once: Option<(String, &'static str)>,
        /// Matching mkdirs let through before `transport_error_once` fires.
        transport_skip: usize,
        /// The first existence check of this path fails with a transport
        /// error (`network`, `timeout` or `target`).
        transport_on_exists: Option<(String, &'static str)>,
        /// `rmdir` works as on WebDAV: a listing refuses a folder that holds
        /// anything, then a DELETE takes the folder with whatever it holds by
        /// then (recorded in `recursive_removals`).
        rmdir_lists_first: bool,
        /// A file that lands in its folder between the listing and the DELETE
        /// of a `rmdir_lists_first` removal.
        arrive_during_rmdir: Option<String>,
        /// Every request the run sent (`op path`), reads included, in order;
        /// `disconnect` is not one.
        ops: Vec<String>,
        /// Every folder removed without its content, in order.
        rmdirs: Vec<String>,
        /// Every folder removed with its content, in order.
        recursive_removals: Vec<String>,
    }

    impl Remote {
        /// [`Remote::foreign_dir_prefix`]: the folder another client made at
        /// `p`, once.
        fn plant_foreign_dir(&mut self, p: &str) {
            if self
                .foreign_dir_prefix
                .as_deref()
                .is_some_and(|prefix| p.starts_with(prefix) && p != prefix.trim_end_matches('/'))
            {
                self.foreign_dir_prefix = None;
                self.dirs.insert(p.into());
                self.files
                    .insert(format!("{p}/theirs.bin"), b"theirs".to_vec());
            }
        }
    }

    struct MemRemote(Arc<Mutex<Remote>>);

    impl MemRemote {
        fn log(&self, op: &str, p: &str) {
            self.0.lock().unwrap().ops.push(format!("{op} {p}"));
        }
    }

    fn under(path: &str, dir: &str) -> bool {
        path.starts_with(&format!("{}/", dir.trim_end_matches('/')))
    }

    #[async_trait]
    impl StorageProvider for MemRemote {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            self.0.lock().unwrap().kind.unwrap_or(ProviderType::Sftp)
        }
        fn display_name(&self) -> String {
            "mem".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, p: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            self.log("list", p);
            let mut r = self.0.lock().unwrap();
            if r.list_transport_of.as_deref() == Some(p) {
                r.list_transport_of = None;
                return Err(ProviderError::NetworkError("connection reset".into()));
            }
            let p = p.trim_end_matches('/');
            if r.list_missing_not_found && !r.dirs.contains(p) {
                return Err(ProviderError::NotFound(p.into()));
            }
            let child = |q: &String| under(q, p) && !q[p.len() + 1..].contains('/');
            let name = |q: &String| q.rsplit('/').next().unwrap_or(q).to_string();
            let mut out: Vec<RemoteEntry> = r
                .files
                .iter()
                .filter(|(q, _)| child(q))
                .map(|(q, b)| RemoteEntry::file(name(q), q.clone(), b.len() as u64))
                .collect();
            out.extend(
                r.dirs
                    .iter()
                    .filter(|q| child(q))
                    .map(|q| RemoteEntry::directory(name(q), q.clone())),
            );
            if let Some(file) = r.arrive_after_list.clone() {
                if child(&file) {
                    r.arrive_after_list = None;
                    r.files.insert(file, b"someone else's".to_vec());
                }
            }
            Ok(out)
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            self.log("pwd", "");
            if self.0.lock().unwrap().hang_pwd {
                std::future::pending::<()>().await;
            }
            Ok(self
                .0
                .lock()
                .unwrap()
                .cwd
                .clone()
                .unwrap_or_else(|| "/".into()))
        }
        async fn cd(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            r: &str,
            l: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.log("download", r);
            if self.0.lock().unwrap().hang_downloads {
                std::future::pending::<()>().await;
            }
            let bytes = self
                .0
                .lock()
                .unwrap()
                .files
                .get(r)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(r.into()))?;
            std::fs::write(l, bytes).map_err(|e| ProviderError::Other(e.to_string()))
        }
        async fn download_to_bytes(&mut self, r: &str) -> Result<Vec<u8>, ProviderError> {
            self.log("download", r);
            self.0
                .lock()
                .unwrap()
                .files
                .get(r)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(r.into()))
        }
        async fn upload(
            &mut self,
            l: &str,
            r: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.log("upload", r);
            if self.0.lock().unwrap().refuse_uploads {
                return Err(ProviderError::Other("quota exceeded".into()));
            }
            let folder = r.rsplit_once('/').map_or("", |(dir, _)| dir).to_string();
            let gate = {
                let mut remote = self.0.lock().unwrap();
                match remote.upload_gate.clone() {
                    Some(gate) if !remote.gated.contains(&folder) => {
                        remote.gated.push(folder.clone());
                        let hold = (remote.gated.len() == 2)
                            .then(|| remote.upload_hold.clone())
                            .flatten();
                        Some((gate, hold))
                    }
                    _ => None,
                }
            };
            if let Some((gate, _)) = &gate {
                gate.wait().await;
            }
            let bytes = std::fs::read(l).map_err(|e| ProviderError::Other(e.to_string()))?;
            {
                let mut remote = self.0.lock().unwrap();
                remote.uploads += 1;
                remote.files.insert(r.into(), bytes);
            }
            if let Some((_, Some(hold))) = gate {
                let _ = hold.acquire().await.expect("hold").forget();
            }
            Ok(())
        }
        async fn mkdir(&mut self, p: &str) -> Result<(), ProviderError> {
            self.log("mkdir", p);
            self.0.lock().unwrap().mkdirs.push(p.into());
            if self.0.lock().unwrap().deny_mkdir.as_deref() == Some(p) {
                return Err(ProviderError::PermissionDenied("403 Forbidden".into()));
            }
            if self.0.lock().unwrap().fail_mkdir_of.as_deref() == Some(p) {
                return Err(ProviderError::NotFound("Folder not found".into()));
            }
            let transport = {
                let mut r = self.0.lock().unwrap();
                match r.transport_error_once.take() {
                    Some((dir, kind)) if dir == p && r.transport_skip > 0 => {
                        r.transport_skip -= 1;
                        r.transport_error_once = Some((dir, kind));
                        None
                    }
                    Some((dir, kind)) if dir == p => Some(kind),
                    other => {
                        r.transport_error_once = other;
                        None
                    }
                }
            };
            if transport == Some("created-then-lost") {
                self.0.lock().unwrap().dirs.insert(p.into());
                return Err(ProviderError::NetworkError("response lost".into()));
            }
            match transport {
                Some("timeout") => return Err(ProviderError::Timeout),
                Some("target") => return Err(ProviderError::TargetChanged),
                Some(_) => return Err(ProviderError::NetworkError("connection reset".into())),
                None => {}
            }
            if self
                .0
                .lock()
                .unwrap()
                .collide_mkdir_prefix
                .as_deref()
                .is_some_and(|prefix| p.starts_with(prefix))
            {
                return Err(ProviderError::AlreadyExists(p.into()));
            }
            {
                let mut r = self.0.lock().unwrap();
                r.plant_foreign_dir(p);
                if r.mkdir_ok_if_exists && r.dirs.contains(p) {
                    return Ok(());
                }
            }
            let committed = {
                let mut r = self.0.lock().unwrap();
                let hit = r.commit_then_hang_mkdir.as_deref() == Some(p)
                    || r.commit_then_hang_mkdir_in
                        .as_deref()
                        .is_some_and(|dir| under(p, dir) && !p[dir.len() + 1..].contains('/'));
                if hit {
                    r.dirs.insert(p.into());
                }
                hit
            };
            if committed {
                std::future::pending::<()>().await;
            }
            let hang = self
                .0
                .lock()
                .unwrap()
                .hang_mkdir_under
                .as_deref()
                .is_some_and(|dir| under(p, dir));
            if hang {
                std::future::pending::<()>().await;
            }
            if self.0.lock().unwrap().refuse_mkdir {
                return Err(ProviderError::ServerError("Folder not found".into()));
            }
            if self.0.lock().unwrap().refuse_deep_mkdir && p.matches('/').count() >= 3 {
                return Err(ProviderError::ServerError("Folder not found".into()));
            }
            if self.0.lock().unwrap().require_parent {
                let parent = p
                    .trim_end_matches('/')
                    .rsplit_once('/')
                    .map(|(parent, _)| parent);
                if let Some(parent) = parent.filter(|parent| !parent.is_empty()) {
                    if !self.0.lock().unwrap().dirs.contains(parent) {
                        return Err(ProviderError::NotFound(
                            "Parent directory does not exist".into(),
                        ));
                    }
                }
            }
            if !self.0.lock().unwrap().dirs.insert(p.into()) {
                return Err(ProviderError::AlreadyExists(p.into()));
            }
            let mut r = self.0.lock().unwrap();
            if r.moved_away_after_mkdir
                .as_deref()
                .is_some_and(|prefix| p.starts_with(prefix))
            {
                r.dirs.remove(p);
            }
            Ok(())
        }
        async fn delete(&mut self, p: &str) -> Result<(), ProviderError> {
            self.log("delete", p);
            self.0
                .lock()
                .unwrap()
                .files
                .remove(p)
                .map(|_| ())
                .ok_or_else(|| ProviderError::NotFound(p.into()))
        }
        async fn rmdir(&mut self, p: &str) -> Result<(), ProviderError> {
            self.log("rmdir", p);
            let mut r = self.0.lock().unwrap();
            if r.files.keys().chain(r.dirs.iter()).any(|q| under(q, p)) {
                return Err(ProviderError::DirectoryNotEmpty(p.into()));
            }
            if r.rmdir_lists_first {
                if let Some(file) = r.arrive_during_rmdir.take() {
                    if under(&file, p) {
                        r.files.insert(file, b"someone else's".to_vec());
                    } else {
                        r.arrive_during_rmdir = Some(file);
                    }
                }
                r.recursive_removals.push(p.into());
                r.files.retain(|q, _| !under(q, p));
                r.dirs.retain(|q| q != p && !under(q, p));
                if r.has_trash {
                    r.trash.insert(p.into());
                }
                return Ok(());
            }
            r.rmdirs.push(p.into());
            r.dirs.remove(p);
            if r.has_trash {
                r.trash.insert(p.into());
            }
            Ok(())
        }
        async fn rmdir_with_identity(
            &mut self,
            p: &str,
            recursive: bool,
            identity: Option<&str>,
        ) -> Result<(), ProviderError> {
            if let Some(identity) = identity {
                if self.0.lock().unwrap().identity_removal_unsupported {
                    return Err(ProviderError::NotSupported("no precondition".into()));
                }
                let now = self.capture_dir_trash_identities(&[p.to_string()]).await;
                crate::providers::still_the_captured_folder(now, p, identity)?;
            }
            if recursive {
                self.rmdir_recursive(p).await
            } else {
                self.rmdir(p).await
            }
        }
        async fn rmdir_recursive(&mut self, p: &str) -> Result<(), ProviderError> {
            self.log("rmdir_recursive", p);
            let mut r = self.0.lock().unwrap();
            if r.refuse_recursive_removal {
                return Err(ProviderError::PermissionDenied("403 Forbidden".into()));
            }
            r.recursive_removals.push(p.into());
            if r.has_trash {
                r.trash.insert(p.into());
            }
            r.files.retain(|q, _| !under(q, p));
            r.dirs.retain(|q| q != p && !under(q, p));
            if r.reappear_after_removal
                .as_deref()
                .is_some_and(|prefix| p.starts_with(prefix))
            {
                r.reappear_after_removal = None;
                r.dirs.insert(p.into());
                if !r.reappear_empty {
                    r.files
                        .insert(format!("{p}/theirs.bin"), b"theirs".to_vec());
                }
            }
            Ok(())
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".into()))
        }
        async fn stat(&mut self, p: &str) -> Result<RemoteEntry, ProviderError> {
            self.log("stat", p);
            let r = self.0.lock().unwrap();
            r.files
                .get(p)
                .map(|b| RemoteEntry::file(p.into(), p.into(), b.len() as u64))
                .ok_or_else(|| ProviderError::NotFound(p.into()))
        }
        async fn size(&mut self, p: &str) -> Result<u64, ProviderError> {
            self.log("size", p);
            Ok(self
                .0
                .lock()
                .unwrap()
                .files
                .get(p)
                .map_or(0, |b| b.len() as u64))
        }
        async fn exists(&mut self, p: &str) -> Result<bool, ProviderError> {
            self.log("exists", p);
            if self.0.lock().unwrap().hang_exists {
                std::future::pending::<()>().await;
            }
            let mut r = self.0.lock().unwrap();
            if r.transport_on_exists
                .as_ref()
                .is_some_and(|(dir, _)| dir == p)
            {
                let (_, kind) = r.transport_on_exists.take().unwrap();
                return Err(match kind {
                    "timeout" => ProviderError::Timeout,
                    "target" => ProviderError::TargetChanged,
                    _ => ProviderError::NetworkError("connection reset".into()),
                });
            }
            if r.fail_exists && r.uploads > 0 {
                return Err(ProviderError::ConnectionFailed("connection reset".into()));
            }
            if r.exists_transport_prefix
                .as_deref()
                .is_some_and(|prefix| p.starts_with(prefix) && p != prefix.trim_end_matches('/'))
            {
                r.exists_transport_prefix = None;
                return Err(ProviderError::NetworkError("connection reset".into()));
            }
            r.plant_foreign_dir(p);
            Ok(r.files.contains_key(p) || (r.dirs.contains(p) && !r.exists_misses_dirs))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("mem".into())
        }
        async fn capture_trash_identities(
            &mut self,
            paths: &[String],
        ) -> Vec<Result<Option<String>, ProviderError>> {
            for p in paths {
                self.log("capture", p);
            }
            if self.0.lock().unwrap().hang_capture {
                std::future::pending::<()>().await;
            }
            let mut r = self.0.lock().unwrap();
            let (fail, ids) = (r.fail_capture, r.with_ids);
            paths
                .iter()
                .map(|p| {
                    let absent = !r.dirs.contains(p) && !r.files.contains_key(p);
                    if fail {
                        Err(ProviderError::ConnectionFailed("connection reset".into()))
                    } else if ids && absent && r.moved_away_after_mkdir.is_some() {
                        Ok(None)
                    } else if ids {
                        if r.swap_after_capture.as_deref().is_some_and(|swap| {
                            swap == p
                                || (swap.ends_with('-')
                                    && p.strip_prefix(swap).is_some_and(|rest| !rest.contains('/')))
                        }) {
                            r.swap_after_capture = Some(p.clone());
                            if r.swapped {
                                return Ok(Some(format!("id:{p}#replacement")));
                            }
                            r.swapped = true;
                            r.files
                                .insert(format!("{p}/theirs.bin"), b"theirs".to_vec());
                        }
                        Ok(Some(format!("id:{p}")))
                    } else {
                        Ok(None)
                    }
                })
                .collect()
        }
        fn rmdir_is_final_and_empty_only(&self) -> bool {
            let r = self.0.lock().unwrap();
            !r.rmdir_lists_first && !r.has_trash
        }
        fn records_dir_identities(&self) -> bool {
            self.0.lock().unwrap().with_ids
        }
        async fn delete_permanent(&mut self, p: &str) -> Result<bool, ProviderError> {
            self.log("purge", p);
            let mut r = self.0.lock().unwrap();
            r.purges.push(p.into());
            if r.older_trash.remove(p) {
                return Ok(true);
            }
            Ok(r.trash.remove(p))
        }
        async fn delete_permanent_with_identity(
            &mut self,
            p: &str,
            identity: Option<&str>,
        ) -> Result<bool, ProviderError> {
            self.log("purge", p);
            let mut r = self.0.lock().unwrap();
            r.purges.push(p.into());
            if r.with_ids && identity != Some(format!("id:{p}").as_str()) {
                return Ok(false);
            }
            if !r.with_ids && r.older_trash.remove(p) {
                return Ok(true);
            }
            Ok(r.trash.remove(p))
        }
    }

    fn options(
        level: BenchmarkLevel,
        sizes: &str,
        cancel: Option<CancellationToken>,
    ) -> BenchmarkOptions {
        BenchmarkOptions {
            level,
            config: resolve_benchmark_config(level, Some(sizes), None, None).unwrap(),
            many_files: None,
            consent_publish: false,
            anonymize_extra: false,
            profile_timeout_secs: BENCHMARK_TOTAL_TIMEOUT_SECS,
            test_root_prefix: None,
            pre_delete: false,
            // The routed path would journal into the real per-user checkpoint
            // store; the provider's own transfers measure the same bytes here.
            direct_transfers: true,
            engine_override: crate::transfer_router::Override::None,
            check_public_ip: false,
            service: "Custom".into(),
            connect_ms: None,
            local_endpoint: false,
            cancel,
        }
    }

    /// Audit L2B-06: after a stop the engine looks again for the run folder,
    /// which a transfer cut short can bring back. A look that fails proves
    /// nothing: the report says the cleanup could not be verified instead of
    /// passing for a clean one.
    #[tokio::test]
    async fn a_post_stop_check_that_fails_is_reported_as_unverified() {
        let (state, provider) = remote();
        state.lock().unwrap().fail_exists = true;
        let token = CancellationToken::new();
        let observer = CancelOn {
            operation: "download",
            token: token.clone(),
        };
        let outcome = run(
            provider,
            "/data",
            options(BenchmarkLevel::Quick, "1K", Some(token)),
            &observer,
        )
        .await
        .unwrap();
        assert!(outcome.cancelled);
        assert!(
            outcome
                .report
                .summary
                .errors
                .iter()
                .any(|e| e.contains("could not be verified") && e.contains("connection reset")),
            "{:?}",
            outcome.report.summary.errors
        );
    }

    /// Live run (#368, FileLu): a run whose scratch folder is refused after
    /// it created the prefix folders removes those folders before it gives
    /// up, instead of leaving them on the server.
    #[tokio::test]
    async fn a_refused_scratch_folder_leaves_no_prefix_folder_behind() {
        let (state, provider) = remote();
        state.lock().unwrap().refuse_deep_mkdir = true;
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.test_root_prefix = Some("/data/live-tests".into());
        let error = match run(provider, "/data", opts, &Silent).await {
            Err(error) => error,
            Ok(_) => panic!("the scratch folder was refused"),
        };
        assert!(error.contains("Folder not found"), "{error}");
        let r = state.lock().unwrap();
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    /// CodeRabbit and Onda on #1745: on a backend whose folder removal
    /// lists and then deletes, a run without a prefix works in one folder of
    /// its own directly in the start folder and removes only that: an older
    /// `aeroftp-bench` with a file in it is never listed, removed or purged.
    /// Where the server refuses a folder that is not empty, the shared base
    /// stays the layout, and an empty one goes at the end.
    #[tokio::test]
    async fn a_run_where_removal_lists_first_works_in_a_folder_of_its_own() {
        for lists_first in [true, false] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.rmdir_lists_first = lists_first;
                if lists_first {
                    r.dirs.insert("/data/aeroftp-bench".into());
                    r.files
                        .insert("/data/aeroftp-bench/theirs.txt".into(), b"keep".to_vec());
                }
            }
            let opts = options(BenchmarkLevel::Quick, "1K", None);
            let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
            assert!(
                outcome.report.summary.errors.is_empty(),
                "{lists_first}: {:?}",
                outcome.report.summary.errors
            );
            let r = state.lock().unwrap();
            if lists_first {
                let made: Vec<&String> = r.mkdirs.iter().collect();
                assert!(
                    made.len() == 1 && made[0].starts_with("/data/aeroftp-bench-"),
                    "{made:?}"
                );
                assert!(!r.dirs.contains(made[0].as_str()), "{:?}", r.dirs);
                // The folder's identity is read before its removal, for the
                // purge to take that folder only.
                let at = |op: String| r.ops.iter().position(|o| *o == op);
                assert!(
                    matches!(
                        (at(format!("capture {}", made[0])), at(format!("rmdir_recursive {}", made[0]))),
                        (Some(c), Some(d)) if c < d
                    ),
                    "{:?}",
                    r.ops
                );
                assert!(r.dirs.contains("/data/aeroftp-bench"));
                assert!(r.files.contains_key("/data/aeroftp-bench/theirs.txt"));
                assert!(
                    !r.ops.iter().any(|op| op.ends_with(" /data/aeroftp-bench")
                        || op.contains(" /data/aeroftp-bench/")),
                    "{:?}",
                    r.ops
                );
                assert!(!r.purges.iter().any(|p| p == "/data/aeroftp-bench"));
            } else {
                assert!(
                    r.mkdirs.iter().any(|d| d == "/data/aeroftp-bench"),
                    "{:?}",
                    r.mkdirs
                );
                assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
            }
        }
    }

    /// Two runs at once on a backend whose removal lists first: each works
    /// in its own folder, and neither removes the other's. Both runs have
    /// their folder before either goes on; the second then holds after its
    /// first upload while the first runs to its end, and its folder and file
    /// are checked still there before it is let go (CodeRabbit on #1745: the
    /// overlap is pinned, not left to the scheduler).
    #[tokio::test]
    async fn two_concurrent_runs_never_remove_each_others_folder() {
        let (state, first) = remote();
        let hold = Arc::new(tokio::sync::Semaphore::new(0));
        {
            let mut r = state.lock().unwrap();
            r.rmdir_lists_first = true;
            r.upload_gate = Some(Arc::new(tokio::sync::Barrier::new(2)));
            r.upload_hold = Some(hold.clone());
        }
        let second: Box<dyn StorageProvider> = Box::new(MemRemote(state.clone()));
        let a = tokio::spawn(run(
            first,
            "/data",
            options(BenchmarkLevel::Quick, "1K", None),
            &Silent,
        ));
        let b = tokio::spawn(run(
            second,
            "/data",
            options(BenchmarkLevel::Quick, "1K", None),
            &Silent,
        ));
        // Whichever run went through the gate first finishes while the
        // other is held.
        // A short bound: a gate that never opens fails the test, it does
        // not hang the suite.
        let limit = std::time::Duration::from_secs(20);
        let (mut a, mut b) = (a, b);
        let (done, held) = tokio::time::timeout(limit, async {
            tokio::select! {
                outcome = &mut a => (outcome, b),
                outcome = &mut b => (outcome, a),
            }
        })
        .await
        .expect("no run finished: the gate held both");
        let done = done.expect("run").unwrap();
        assert!(
            done.report.summary.errors.is_empty(),
            "{:?}",
            done.report.summary.errors
        );
        {
            let r = state.lock().unwrap();
            assert_eq!(r.gated.len(), 2, "{:?}", r.gated);
            let other = &r.gated[1];
            assert!(r.dirs.contains(other), "{other} {:?}", r.dirs);
            assert!(
                r.files.keys().any(|f| f.starts_with(&format!("{other}/"))),
                "{other} {:?}",
                r.files.keys().collect::<Vec<_>>()
            );
            assert!(
                !r.recursive_removals.contains(other),
                "{:?}",
                r.recursive_removals
            );
        }
        hold.add_permits(1);
        let other = tokio::time::timeout(limit, held)
            .await
            .expect("the held run did not finish once let go")
            .expect("run")
            .unwrap();
        assert!(
            other.report.summary.errors.is_empty(),
            "{:?}",
            other.report.summary.errors
        );
        let r = state.lock().unwrap();
        let made: BTreeSet<&String> = r.mkdirs.iter().collect();
        assert_eq!(made.len(), 2, "{made:?}");
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
        assert!(
            r.recursive_removals.iter().all(|d| made.contains(d)),
            "{:?}",
            r.recursive_removals
        );
    }

    /// A folder of the run's own unique name that is already there is not
    /// this run's: the run stops, and neither uses nor removes it.
    #[tokio::test]
    async fn a_work_folder_already_there_is_neither_used_nor_removed() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.rmdir_lists_first = true;
            r.collide_mkdir_prefix = Some("/data/aeroftp-bench-".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let error = match run(provider, "/data", opts, &Silent).await {
            Err(error) => error,
            Ok(_) => panic!("the run used a folder it did not make"),
        };
        assert!(error.contains("already existed on the server"), "{error}");
        let r = state.lock().unwrap();
        assert!(
            !r.ops.iter().any(|op| op.starts_with("rmdir")
                || op.starts_with("delete")
                || op.starts_with("purge")
                || op.starts_with("upload")),
            "{:?}",
            r.ops
        );
    }

    /// Onda on #1745: a run folder already at the run's own unique path is
    /// refused also under a prefix and in the shared FTP/SFTP base: no
    /// upload, no removal, no purge, and the error names it.
    #[tokio::test]
    async fn a_run_folder_already_there_is_refused_under_a_prefix_and_in_the_shared_base() {
        for (prefix, collide) in [
            (None, "/data/aeroftp-bench/"),
            (Some("/data/mine"), "/data/mine/"),
            (Some("/data/new/mine"), "/data/new/mine/"),
        ] {
            let (state, provider) = remote();
            state.lock().unwrap().collide_mkdir_prefix = Some(collide.into());
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.test_root_prefix = prefix.map(str::to_string);
            let error = match run(provider, "/data", opts, &Silent).await {
                Err(error) => error,
                Ok(_) => panic!("{prefix:?}: the run used a folder it did not make"),
            };
            assert!(
                error.starts_with(&format!("the benchmark folder {collide}"))
                    && error.contains(
                        "already existed on the server, so this run neither used nor removed it"
                    ),
                "{prefix:?}: {error}"
            );
            if prefix == Some("/data/new/mine") {
                assert!(
                    error.contains("these folders created by the run stay on the server, since the folder found already there is in them: /data/new, /data/new/mine"),
                    "{error}"
                );
            }
            let r = state.lock().unwrap();
            assert!(
                !r.ops.iter().any(|op| op.starts_with("rmdir")
                    || op.starts_with("delete")
                    || op.starts_with("purge")
                    || op.starts_with("upload")),
                "{prefix:?}: {:?}",
                r.ops
            );
        }
    }

    /// CodeRabbit on #1745: a provider that answers a mkdir of an existing
    /// folder with success (Azure Blob, S3) cannot prove the run made its
    /// folder that way: a folder already at the run's unique path is refused
    /// as on any backend, in its own folder, under a prefix and in the shared
    /// base, and what it holds stays. Also where `exists` misses a folder, as
    /// the HEAD of an object store's key does: the parent's listing shows it.
    #[tokio::test]
    async fn a_folder_already_at_the_run_path_is_refused_where_mkdir_answers_success() {
        for (has_trash, prefix, planted, exists_misses_dirs) in [
            (true, None, "/data/aeroftp-bench-", false),
            (true, Some("/data/mine"), "/data/mine/", false),
            (false, None, "/data/aeroftp-bench/", false),
            (true, None, "/data/aeroftp-bench-", true),
            (true, Some("/data/mine"), "/data/mine/", true),
            (false, None, "/data/aeroftp-bench/", true),
        ] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.has_trash = has_trash;
                r.mkdir_ok_if_exists = true;
                r.exists_misses_dirs = exists_misses_dirs;
                r.dirs.insert("/data/mine".into());
                r.foreign_dir_prefix = Some(planted.into());
            }
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.test_root_prefix = prefix.map(str::to_string);
            let case = format!("{planted}, exists misses folders {exists_misses_dirs}");
            let error = match run(provider, "/data", opts, &Silent).await {
                Err(error) => error,
                Ok(_) => panic!("{case}: the run used a folder it did not make"),
            };
            assert!(
                error.contains(
                    "already existed on the server, so this run neither used nor removed it"
                ),
                "{case}: {error}"
            );
            let r = state.lock().unwrap();
            assert!(
                r.files
                    .keys()
                    .any(|f| f.starts_with(planted) && f.ends_with("/theirs.bin")),
                "{case}: {:?}",
                r.files.keys().collect::<Vec<_>>()
            );
            assert!(
                !r.ops.iter().any(|op| op.starts_with("rmdir")
                    || op.starts_with("delete")
                    || op.starts_with("purge")
                    || op.starts_with("upload")),
                "{case}: {:?}",
                r.ops
            );
        }
    }

    /// Onda on #1745: a check of the run's unique folder that fails on the
    /// connection, its existence check or its parent's listing, stops the
    /// setup there: no mkdir of the run folder and no write follows, and the
    /// folder is not named as one the run may have made.
    #[tokio::test]
    async fn a_run_folder_check_that_fails_on_the_connection_stops_before_its_mkdir() {
        for (prefix, planted, parent, on_list) in [
            (None, "/data/aeroftp-bench-", "/data", false),
            (None, "/data/aeroftp-bench-", "/data", true),
            (Some("/data/mine"), "/data/mine/", "/data/mine", false),
            (Some("/data/mine"), "/data/mine/", "/data/mine", true),
            (None, "/data/aeroftp-bench/", "/data/aeroftp-bench", false),
            (None, "/data/aeroftp-bench/", "/data/aeroftp-bench", true),
        ] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.has_trash = prefix.is_none() && planted.ends_with('-');
                r.dirs.insert("/data/mine".into());
                if on_list {
                    r.list_transport_of = Some(parent.into());
                } else {
                    r.exists_transport_prefix = Some(planted.into());
                }
            }
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.test_root_prefix = prefix.map(str::to_string);
            let case = format!("{planted}, on the listing {on_list}");
            let error = match run(provider, "/data", opts, &Silent).await {
                Err(error) => error,
                Ok(_) => panic!("{case}: the run went on after a failed check"),
            };
            assert!(
                error.contains("failed (") && error.contains("connection reset"),
                "{case}: {error}"
            );
            let named = error
                .split("may have been created by this run:")
                .nth(1)
                .unwrap_or("");
            assert!(!named.contains(planted), "{case}: {error}");
            let r = state.lock().unwrap();
            assert!(
                !r.mkdirs.iter().any(|d| d.starts_with(planted)),
                "{case}: {:?}",
                r.mkdirs
            );
            assert!(
                !r.ops.iter().any(|op| op.starts_with("upload")
                    || op.starts_with("rmdir")
                    || op.starts_with("delete")
                    || op.starts_with("purge")),
                "{case}: {:?}",
                r.ops
            );
        }
    }

    /// CodeRabbit on #1745: the run folder's mkdir in its base (under a
    /// prefix, or in the shared base of an FTP-like server) commits and then
    /// never answers. The stop, by the deadline or by Ctrl+C, names that
    /// folder as one that may exist and never removes it.
    #[tokio::test]
    async fn an_unanswered_mkdir_of_the_run_folder_in_its_base_is_named() {
        for (prefix, base, by_timeout) in [
            (Some("/data/live-tests"), "/data/live-tests", true),
            (Some("/data/live-tests"), "/data/live-tests", false),
            (None, "/data/aeroftp-bench", true),
            (None, "/data/aeroftp-bench", false),
        ] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.has_trash = false;
                r.commit_then_hang_mkdir_in = Some(base.into());
            }
            let token = CancellationToken::new();
            let mut opts = options(BenchmarkLevel::Quick, "1K", Some(token.clone()));
            opts.test_root_prefix = prefix.map(str::to_string);
            if by_timeout {
                opts.profile_timeout_secs = 1;
            } else {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    token.cancel();
                });
            }
            let case = format!("{base}, timeout {by_timeout}");
            let said = match tokio::time::timeout(
                std::time::Duration::from_secs(20),
                run(provider, "/data", opts, &Silent),
            )
            .await
            .expect("the stop ends the run")
            {
                Err(error) => error,
                Ok(outcome) => outcome.report.summary.errors.join("\n"),
            };
            let r = state.lock().unwrap();
            let folder = r
                .mkdirs
                .iter()
                .find(|d| under(d, base))
                .cloned()
                .expect("run folder");
            assert!(
                said.contains(&format!("the request creating '{folder}' was cut off")),
                "{case}: {said}"
            );
            assert!(r.dirs.contains(&folder), "{case}: {:?}", r.dirs);
            assert!(
                !r.ops.iter().any(|op| op.contains(&folder)
                    && (op.starts_with("rmdir") || op.starts_with("purge"))),
                "{case}: {:?}",
                r.ops
            );
        }
    }

    /// The shared base's own mkdir commits and never answers. The removal
    /// of the base handles it and says what it did, so the stop does not also
    /// name it as a folder to check, which would contradict that.
    #[tokio::test]
    async fn an_unanswered_mkdir_of_the_shared_base_is_said_once() {
        let base = "/data/aeroftp-bench";
        for by_timeout in [true, false] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.has_trash = false;
                r.commit_then_hang_mkdir = Some(base.into());
            }
            let token = CancellationToken::new();
            let mut opts = options(BenchmarkLevel::Quick, "1K", Some(token.clone()));
            if by_timeout {
                opts.profile_timeout_secs = 1;
            } else {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    token.cancel();
                });
            }
            let said = match tokio::time::timeout(
                std::time::Duration::from_secs(20),
                run(provider, "/data", opts, &Silent),
            )
            .await
            .expect("the stop ends the run")
            {
                Err(error) => error,
                Ok(outcome) => outcome.report.summary.errors.join("\n"),
            };
            assert!(
                !said.contains(&format!("the request creating '{base}' was cut off")),
                "timeout {by_timeout}: {said}"
            );
            let r = state.lock().unwrap();
            assert!(
                !r.dirs.contains(base) || said.contains(base),
                "timeout {by_timeout}: the base stays unnamed: {said}"
            );
        }
    }

    /// CodeRabbit on #1745: a run that reaches the benchmark's deadline while
    /// creating its folder in an existing start folder, on a backend whose
    /// removal lists first, names the folder that may have been left and
    /// sends no removal or purge.
    #[tokio::test]
    async fn a_deadline_before_the_run_names_the_folder_that_may_remain() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.rmdir_lists_first = true;
            r.hang_mkdir_under = Some("/data".into());
        }
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.profile_timeout_secs = 1;
        let error = match run(provider, "/data", opts, &Silent).await {
            Err(error) => error,
            Ok(_) => panic!("the mkdir never answered"),
        };
        assert!(
            error.contains("the benchmark folder /data/aeroftp-bench-")
                && error.contains("may have been left on the server"),
            "{error}"
        );
        let r = state.lock().unwrap();
        assert!(
            !r.ops.iter().any(|op| op.starts_with("rmdir")
                || op.starts_with("delete")
                || op.starts_with("purge")),
            "{:?}",
            r.ops
        );
    }

    /// A refused scratch folder under a relative start folder names that
    /// folder as the profile has it: `team ` and a name of spaces are folders
    /// of their own, not `team` and the root.
    #[tokio::test]
    async fn a_refused_scratch_folder_names_the_start_folder_as_given() {
        for start in ["team ", "   "] {
            let (state, provider) = remote();
            state.lock().unwrap().refuse_mkdir = true;
            let opts = options(BenchmarkLevel::Quick, "1K", None);
            let error = match run(provider, start, opts, &Silent).await {
                Err(error) => error,
                Ok(_) => panic!("the scratch folder was refused"),
            };
            assert!(
                error.contains(&format!("scratch folder '{start}/aeroftp-bench/"))
                    && error.contains(&format!("in the profile's start folder '{start}':")),
                "{start:?}: {error}"
            );
        }
    }

    /// `--test-root-prefix` reaches the remote as given. The folders the run
    /// made are gone by its end, so what it asked for is the evidence: with
    /// `/data ` trimmed, the run worked in `/data`.
    #[tokio::test]
    async fn a_test_root_prefix_with_edge_spaces_reaches_the_remote_as_given() {
        let (state, provider) = remote();
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.test_root_prefix = Some("/data ".into());
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
        let r = state.lock().unwrap();
        // The prefix folder, then the scratch folder below it.
        assert_eq!(
            r.mkdirs.first().map(String::as_str),
            Some("/data "),
            "{:?}",
            r.mkdirs
        );
        assert!(
            r.mkdirs
                .iter()
                .all(|dir| dir == "/data " || dir.starts_with("/data /")),
            "{:?}",
            r.mkdirs
        );
        assert!(
            r.mkdirs.iter().any(|dir| dir.starts_with("/data /")),
            "{:?}",
            r.mkdirs
        );
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    struct Silent;
    impl BenchmarkObserver for Silent {}

    /// Raises the token when the first run of `operation` is announced.
    struct CancelOn {
        operation: &'static str,
        token: CancellationToken,
    }
    impl BenchmarkObserver for CancelOn {
        fn event(&self, event: BenchmarkEvent<'_>) {
            if let BenchmarkEvent::Run { operation, .. } = event {
                if operation == self.operation {
                    self.token.cancel();
                }
            }
        }
    }

    /// A remote whose start path `/data` already exists, as a profile's does.
    fn remote() -> (Arc<Mutex<Remote>>, Box<dyn StorageProvider>) {
        let mut remote = Remote::default();
        remote.dirs.insert("/data".into());
        let state = Arc::new(Mutex::new(remote));
        (state.clone(), Box::new(MemRemote(state)))
    }

    /// A relative start path is the folder connect entered, which the
    /// session stands in: the scratch folder joined to it again was created
    /// in `team /team /aeroftp-bench`, or not at all. A `..` in it is taken
    /// with the folder before it: `docs/../team ` stood in `/home/u/team `
    /// unseen, and the scratch folder went to `docs/../team /aeroftp-bench`
    /// under it, which a provider that keeps `..` as a name cannot create.
    #[tokio::test]
    async fn a_relative_start_path_is_applied_once() {
        for start in ["team ", "docs/../team ", "./docs/../team /"] {
            let (state, provider) = remote();
            let home = ["/data", "/home", "/home/u", "/home/u/team "].map(String::from);
            {
                let mut r = state.lock().unwrap();
                r.cwd = Some("/home/u/team ".into());
                r.dirs.extend(home.clone());
            }
            let opts = options(BenchmarkLevel::Quick, "1K", None);
            let outcome = run(provider, start, opts, &Silent).await.unwrap();
            assert!(
                outcome.report.summary.errors.is_empty(),
                "{start:?}: {:?}",
                outcome.report.summary.errors
            );
            let r = state.lock().unwrap();
            // Every folder asked for is where the session stands, none
            // relative.
            assert_eq!(r.mkdirs[0], "/home/u/team /aeroftp-bench", "{start:?}");
            assert!(
                r.mkdirs
                    .iter()
                    .all(|dir| dir.starts_with('/') && !dir.contains("team /team ")),
                "{start:?}: {:?}",
                r.mkdirs
            );
            assert!(
                r.mkdirs
                    .iter()
                    .any(|dir| dir.starts_with("/home/u/team /aeroftp-bench/")),
                "{start:?}: {:?}",
                r.mkdirs
            );
            assert!(r.files.is_empty(), "{start:?}: {:?}", r.files.keys());
            assert_eq!(r.dirs, BTreeSet::from(home), "{start:?}");
        }
    }

    /// The run asks where the session stands before its scratch folder: for
    /// a relative start path, and on Proton Drive for a relative prefix. A
    /// `pwd` that never answers, as from an FTP server that stopped, held the
    /// run past its profile timeout and its cancel; it ends at the timeout.
    #[tokio::test]
    async fn a_pwd_that_never_answers_ends_at_the_profile_timeout() {
        for (kind, prefix) in [
            (ProviderType::Sftp, None),
            (ProviderType::Proton, Some("live-tests")),
        ] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.hang_pwd = true;
                r.kind = Some(kind);
            }
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.profile_timeout_secs = 1;
            opts.test_root_prefix = prefix.map(str::to_string);
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                run(provider, "team", opts, &Silent),
            )
            .await
            .unwrap_or_else(|_| panic!("{kind:?}: the run waited on pwd past its timeout"));
            let error = match outcome {
                Err(error) => error,
                Ok(_) => panic!("{kind:?}: the run stopped before its scratch folder"),
            };
            assert!(error.contains("timed out"), "{kind:?}: {error}");
            let r = state.lock().unwrap();
            assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]), "{kind:?}");
        }
    }

    /// #368, Koofr: a start folder missing on the server (Koofr then opens at
    /// its root) made the plain mkdir of the base fail with a warning, and the
    /// run folder's mkdir -p created the start folder, which then stayed on
    /// the drive. The run now creates it knowingly, says so, and removes it.
    #[tokio::test]
    async fn a_missing_start_folder_is_created_for_the_run_and_removed() {
        let (state, provider) = remote();
        state.lock().unwrap().require_parent = true;
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "Enc", opts, &Silent).await.unwrap();
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
        assert!(
            outcome
                .report
                .notes
                .iter()
                .any(|n| n.contains("start folder Enc did not exist")),
            "{:?}",
            outcome.report.notes
        );
        let r = state.lock().unwrap();
        assert_eq!(r.mkdirs[0], "Enc/aeroftp-bench");
        assert!(r.files.is_empty(), "{:?}", r.files.keys());
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]), "left behind");
    }

    /// Onda R2 on #1745: a folder above the base is created only when the
    /// server says its parent is absent. A refusal (403) is no such answer,
    /// and neither is a check that never comes back: then nothing above the
    /// base is created, and nothing is left.
    #[tokio::test]
    async fn a_refused_or_unanswered_base_never_creates_the_start_folder() {
        for case in ["403", "hang"] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.require_parent = true;
                match case {
                    "403" => r.deny_mkdir = Some("Enc/aeroftp-bench".into()),
                    _ => r.hang_exists = true,
                }
            }
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.profile_timeout_secs = 1;
            let error = match run(provider, "Enc", opts, &Silent).await {
                Err(error) => error,
                Ok(outcome) => panic!("{case}: ran: {:?}", outcome.report.summary.errors),
            };
            let r = state.lock().unwrap();
            assert!(
                !r.mkdirs.iter().any(|dir| dir == "Enc"),
                "{case}: {:?} ({error})",
                r.mkdirs
            );
            assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]), "{case}");
        }
    }

    /// Onda R2 on #1745: the run folder refused after the run made the base
    /// and the start folder above it. Both go, the base first, each without
    /// its content; the order matters, a parent still holding the base would
    /// be refused.
    #[tokio::test]
    async fn a_refused_run_folder_removes_the_base_then_the_start_folder() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.refuse_deep_mkdir = true;
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let error = match run(provider, "/Enc", opts, &Silent).await {
            Err(error) => error,
            Ok(_) => panic!("the run folder was refused"),
        };
        assert!(error.contains("Folder not found"), "{error}");
        assert!(!error.contains("left in place"), "{error}");
        let r = state.lock().unwrap();
        assert_eq!(r.rmdirs, vec!["/Enc/aeroftp-bench", "/Enc"]);
        assert!(
            r.recursive_removals.is_empty(),
            "{:?}",
            r.recursive_removals
        );
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    /// CodeRabbit on #1745: when a folder the run made cannot be removed,
    /// the folders it made above it are not attempted, and they are named:
    /// the base before the run began, and a start folder midway up the walk.
    #[tokio::test]
    async fn the_created_folders_above_one_that_stays_are_named() {
        // The run folder is refused and the base cannot go: a file lands in
        // it once it is listed. The start folder above it stays, named.
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.refuse_deep_mkdir = true;
            r.arrive_after_list = Some("/Enc/aeroftp-bench/theirs.txt".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let error = match run(provider, "/Enc", opts, &Silent).await {
            Err(error) => error,
            Ok(_) => panic!("the run folder was refused"),
        };
        assert!(
            error.contains("this folder created by the run stays on the server: /Enc.")
                && error.contains("/Enc/aeroftp-bench in it could not be removed"),
            "{error}"
        );
        {
            let r = state.lock().unwrap();
            assert!(r.dirs.contains("/Enc"), "{:?}", r.dirs);
            assert!(!r.rmdirs.contains(&"/Enc".to_string()), "{:?}", r.ops);
        }

        // Two start folders made, the deeper one cannot go after the run:
        // the walk stops there and names the one above it.
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.arrive_after_list = Some("Enc/Sub/theirs.txt".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "Enc/Sub", opts, &Silent).await.unwrap();
        let notes = outcome.report.notes.join("\n");
        assert!(
            notes.contains("this folder created by the run stays on the server: Enc.")
                && notes.contains("Enc/Sub in it could not be removed"),
            "{notes}"
        );
        let r = state.lock().unwrap();
        assert!(
            r.dirs.contains("Enc") && r.dirs.contains("Enc/Sub"),
            "{:?}",
            r.dirs
        );
        assert!(!r.rmdirs.contains(&"Enc".to_string()), "{:?}", r.ops);
    }

    /// CodeRabbit CLI on #1745: the server stops answering while the run
    /// folder is created, after the run made the start folder and the base.
    /// Both go before the error is returned, as on a refusal.
    #[tokio::test]
    async fn a_run_folder_that_never_answers_still_removes_the_folders_made() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.hang_mkdir_under = Some("/Enc/aeroftp-bench".into());
        }
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.profile_timeout_secs = 1;
        let error = match run(provider, "/Enc", opts, &Silent).await {
            Err(error) => error,
            Ok(_) => panic!("the run folder never answered"),
        };
        assert!(error.contains("timed out"), "{error}");
        let r = state.lock().unwrap();
        assert_eq!(r.rmdirs, vec!["/Enc/aeroftp-bench", "/Enc"]);
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    /// CodeRabbit on #1745: the server makes a missing start folder, or a
    /// folder of an explicit prefix, and its answer never comes before the
    /// profile deadline. That folder was named nowhere: neither confirmed
    /// nor failed. The error names it as one that may exist, and it is not
    /// removed, since nothing confirms what it holds.
    #[tokio::test]
    async fn a_mkdir_cut_off_by_the_deadline_is_named_and_kept() {
        for (start, prefix, folder) in [
            ("/Enc", None, "/Enc"),
            ("/data", Some("/data/live-tests"), "/data/live-tests"),
        ] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.require_parent = prefix.is_none();
                r.commit_then_hang_mkdir = Some(folder.into());
            }
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.profile_timeout_secs = 1;
            opts.test_root_prefix = prefix.map(str::to_string);
            let error = match run(provider, start, opts, &Silent).await {
                Err(error) => error,
                Ok(_) => panic!("{folder}: the mkdir never answered"),
            };
            assert!(
                error.contains("timed out")
                    && error.contains(&format!(
                        "the request creating '{folder}' was cut off before the server answered, so that folder may exist"
                    )),
                "{folder}: {error}"
            );
            let r = state.lock().unwrap();
            assert!(r.dirs.contains(folder), "{folder}: {:?}", r.dirs);
            assert!(
                !r.rmdirs.iter().any(|dir| dir == folder),
                "{folder}: {:?}",
                r.rmdirs
            );
        }
    }

    /// CodeRabbit CLI on #1745: the run made the start folder, but the base
    /// was refused both times. A base the server says is not there is
    /// already gone, so the start folder above it is still removed.
    #[tokio::test]
    async fn a_base_never_created_does_not_keep_the_start_folder() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.list_missing_not_found = true;
            r.fail_mkdir_of = Some("/Enc/aeroftp-bench".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let error = match run(provider, "/Enc", opts, &Silent).await {
            Err(error) => error,
            Ok(_) => panic!("the base was refused"),
        };
        assert!(!error.contains("left in place"), "{error}");
        let r = state.lock().unwrap();
        assert_eq!(r.rmdirs, vec!["/Enc"]);
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    /// CodeRabbit CLI on #1745: a trash identity capture that fails is not
    /// a provider without identities. The benchmark's own base is removed,
    /// and the purge it could not do is reported, not skipped in silence.
    #[tokio::test]
    async fn a_failed_identity_capture_is_reported_when_it_skips_a_purge() {
        let (state, mut provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.fail_capture = true;
            r.dirs.insert("/data/aeroftp-bench".into());
        }
        let (mut errors, mut notes) = (Vec::new(), Vec::new());
        let gone = super::super::engine::remove_empty_folder(
            &mut provider,
            "/data/aeroftp-bench",
            true,
            &mut errors,
            &mut notes,
            &Silent,
        )
        .await;
        assert!(gone);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("identity could not be captured")
                    && e.contains("connection reset")),
            "{errors:?} {notes:?}"
        );
        assert!(!state.lock().unwrap().dirs.contains("/data/aeroftp-bench"));
    }

    /// rclone-crypt keys in `off` mode with a `.bin` suffix: a folder keeps
    /// its name on the wire and a file gets `.bin`.
    fn off_mode_overlay(state: &Arc<Mutex<Remote>>) -> Box<dyn StorageProvider> {
        off_mode_overlay_over(Box::new(MemRemote(state.clone())))
    }

    /// The same keys over `inner`.
    fn off_mode_overlay_over(inner: Box<dyn StorageProvider>) -> Box<dyn StorageProvider> {
        use crate::crypt_overlay_provider::{CryptOverlayProvider, OverlayKeys};
        use crate::rclone_crypt::{self, FilenameEncryption, RcloneCryptKeys};
        let (name_key, data_key, name_tweak) =
            rclone_crypt::derive_keys_with_tweak("overlay-pass", "overlay-salt").unwrap();
        let keys = OverlayKeys::Rclone(RcloneCryptKeys {
            name_key,
            data_key,
            name_tweak,
            filename_encryption: FilenameEncryption::Off,
            off_suffix: ".bin".into(),
            directory_name_encryption: false,
        });
        Box::new(CryptOverlayProvider::new(inner, keys, "/"))
    }

    /// CodeRabbit on #1745: the folder removed is the one whose identity was
    /// captured. Another client replaces it after the capture; its
    /// replacement and what it holds stay, with and without the content
    /// (the base and the run folder), and the run says so.
    #[tokio::test]
    async fn a_folder_replaced_after_its_capture_is_left_alone() {
        // Directly, then behind rclone-crypt (`off` mode keeps the folder
        // name on the wire), whose removal must pass the identity on.
        for (recursive, crypt) in [(false, false), (true, false), (false, true), (true, true)] {
            let state = Arc::new(Mutex::new(Remote::default()));
            {
                let mut r = state.lock().unwrap();
                r.has_trash = true;
                r.with_ids = true;
                r.dirs
                    .extend(["/data".to_string(), "/data/aeroftp-bench".to_string()]);
                r.swap_after_capture = Some("/data/aeroftp-bench".into());
            }
            let mut provider: Box<dyn StorageProvider> = if crypt {
                off_mode_overlay(&state)
            } else {
                Box::new(MemRemote(state.clone()))
            };
            let (mut errors, mut notes) = (Vec::new(), Vec::new());
            if recursive {
                let removed = super::super::engine::remove_and_purge(
                    &mut provider,
                    "/data/aeroftp-bench",
                    None,
                    &mut errors,
                    &mut notes,
                    &Silent,
                )
                .await;
                assert!(
                    matches!(removed, Some(Err(ProviderError::NotFound(_)))),
                    "{removed:?}"
                );
            } else {
                super::super::engine::remove_empty_folder(
                    &mut provider,
                    "/data/aeroftp-bench",
                    true,
                    &mut errors,
                    &mut notes,
                    &Silent,
                )
                .await;
            }
            let r = state.lock().unwrap();
            assert!(
                r.files.contains_key("/data/aeroftp-bench/theirs.bin")
                    && r.dirs.contains("/data/aeroftp-bench"),
                "recursive {recursive}, crypt {crypt}: the replacement was touched"
            );
            assert!(
                r.rmdirs.is_empty() && r.recursive_removals.is_empty() && r.purges.is_empty(),
                "recursive {recursive}, crypt {crypt}: {:?} {:?} {:?}",
                r.rmdirs,
                r.recursive_removals,
                r.purges
            );
            assert!(
                notes.iter().any(|n| n.contains("left alone")),
                "recursive {recursive}, crypt {crypt}: {notes:?} {errors:?}"
            );
        }
    }

    /// Onda on #1745: a backend that cannot bind the removal of the run's
    /// folder to its identity (a WebDAV folder DELETE takes no
    /// precondition) refuses it. The folder stays with what it holds, is
    /// named in a note with the reason, and nothing is removed or purged by
    /// path instead.
    #[tokio::test]
    async fn a_removal_the_backend_cannot_bind_to_the_identity_leaves_the_folder() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.has_trash = true;
            r.with_ids = true;
            r.identity_removal_unsupported = true;
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        let r = state.lock().unwrap();
        let folder = r
            .mkdirs
            .iter()
            .find(|d| d.starts_with("/data/aeroftp-bench-"))
            .cloned()
            .expect("run folder");
        assert!(r.dirs.contains(&folder), "{:?}", r.dirs);
        assert!(
            !r.ops
                .iter()
                .any(|op| op.contains(&folder)
                    && (op.starts_with("rmdir") || op.starts_with("purge"))),
            "{:?}",
            r.ops
        );
        assert!(
            outcome
                .report
                .notes
                .iter()
                .any(|n| n.contains(&folder) && n.contains("left in place: no precondition")),
            "{:?}",
            outcome.report.notes
        );
        assert!(
            !outcome
                .report
                .summary
                .errors
                .iter()
                .any(|e| e.contains("returned error")),
            "{:?}",
            outcome.report.summary.errors
        );
    }

    /// CodeRabbit CLI on #1745: the run folder's identity is read when the
    /// run makes it, not when the cleanup starts. Another client replaces
    /// the folder during the run; the cleanup leaves the replacement and
    /// what it holds, purges nothing, and says so.
    #[tokio::test]
    async fn a_run_folder_replaced_during_the_run_is_left_alone() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.has_trash = true;
            r.with_ids = true;
            r.swap_after_capture = Some("/data/aeroftp-bench-".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        let r = state.lock().unwrap();
        let folder = r.swap_after_capture.clone().expect("swap");
        assert!(folder.starts_with("/data/aeroftp-bench-"), "{folder}");
        let at = |op: String| r.ops.iter().position(|o| *o == op);
        assert!(
            matches!(
                (
                    at(format!("capture {folder}")),
                    r.ops.iter().position(|o| o.starts_with(&format!("upload {folder}/")))
                ),
                (Some(c), Some(u)) if c < u
            ),
            "the identity is read before the run uses its folder: {:?}",
            r.ops
        );
        assert!(
            r.files.contains_key(&format!("{folder}/theirs.bin")) && r.dirs.contains(&folder),
            "{:?} {:?}",
            r.dirs,
            r.files.keys().collect::<Vec<_>>()
        );
        assert!(
            !r.recursive_removals.contains(&folder)
                && !r.rmdirs.contains(&folder)
                && !r.purges.contains(&folder),
            "{:?}",
            r.ops
        );
        let said = outcome
            .report
            .summary
            .errors
            .iter()
            .chain(outcome.report.notes.iter())
            .any(|n| n.contains("left alone"));
        assert!(said, "{:?}", outcome.report.summary.errors);
    }

    /// CodeRabbit CLI on #1745: a backend that records identities but could
    /// not read the run folder's is never asked to remove that folder by
    /// path, since a folder another client put there could not be told
    /// apart; the folder stays and is named.
    #[tokio::test]
    async fn a_run_folder_whose_identity_could_not_be_read_is_not_removed_by_path() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.has_trash = true;
            r.with_ids = true;
            r.fail_capture = true;
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let refused = run(provider, "/data", opts, &Silent)
            .await
            .err()
            .expect("stop");
        let r = state.lock().unwrap();
        let folder = r
            .mkdirs
            .iter()
            .find(|d| d.starts_with("/data/aeroftp-bench-"))
            .cloned()
            .expect("run folder");
        assert!(r.dirs.contains(&folder), "{:?}", r.dirs);
        // CodeRabbit on #1745: the run stops before it writes anything.
        assert_eq!(r.uploads, 0, "{:?}", r.ops);
        assert!(
            r.recursive_removals.is_empty() && r.rmdirs.is_empty() && r.purges.is_empty(),
            "{:?}",
            r.ops
        );
        assert!(
            refused.contains(&folder)
                && refused.contains("removed nothing")
                && refused.contains("connection reset"),
            "{refused}"
        );
    }

    /// CodeRabbit on #1745: a backend that records identities and finds no
    /// folder at the run's path right after the run made it (another client
    /// moved it away) cannot tell that path from one a replacement takes
    /// later, so the run writes nothing and removes nothing by path.
    #[tokio::test]
    async fn a_run_folder_gone_before_its_identity_is_read_is_not_used_or_removed() {
        // Directly, then behind rclone-crypt and behind compression over it,
        // which must both say that the backend records identities.
        for overlay in ["none", "crypt", "compress"] {
            let (state, plain) = remote();
            {
                let mut r = state.lock().unwrap();
                r.has_trash = true;
                r.with_ids = true;
                r.moved_away_after_mkdir = Some("/data/aeroftp-bench-".into());
            }
            let provider: Box<dyn StorageProvider> = match overlay {
                "none" => plain,
                "crypt" => off_mode_overlay(&state),
                _ => Box::new(
                    crate::compress_overlay_provider::CompressOverlayProvider::new(
                        off_mode_overlay(&state),
                        3,
                    ),
                ),
            };
            let opts = options(BenchmarkLevel::Quick, "1K", None);
            let refused = run(provider, "/data", opts, &Silent)
                .await
                .err()
                .unwrap_or_else(|| panic!("{overlay}: the run must stop"));
            let r = state.lock().unwrap();
            let folder = r
                .mkdirs
                .iter()
                .find(|d| d.starts_with("/data/aeroftp-bench-"))
                .cloned()
                .expect("run folder");
            assert_eq!(r.uploads, 0, "{overlay}: {:?}", r.ops);
            assert!(
                !r.ops
                    .iter()
                    .any(|op| op.starts_with("rmdir") || op.starts_with("purge")),
                "{overlay}: {:?}",
                r.ops
            );
            assert!(
                refused.contains(&folder) && refused.contains("not found right after"),
                "{overlay}: {refused}"
            );
        }
    }

    /// CodeRabbit on #1745: the stop ends a run whose identity read hangs
    /// after its folder was made; nothing is written or removed, and the
    /// folder is named as one that may remain. The run ends as a stopped
    /// run, so the CLI keeps its status: cancelled (130) for Ctrl+C, timed
    /// out (8) for the profile timeout, never the failure status 4.
    #[tokio::test]
    async fn a_stop_during_the_setup_identity_read_ends_the_run_and_names_the_folder() {
        for by_timeout in [false, true] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.has_trash = true;
                r.with_ids = true;
                r.hang_capture = true;
            }
            let token = CancellationToken::new();
            let mut opts = options(BenchmarkLevel::Quick, "1K", Some(token.clone()));
            if by_timeout {
                opts.profile_timeout_secs = 1;
            } else {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    token.cancel();
                });
            }
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                run(provider, "/data", opts, &Silent),
            )
            .await
            .expect("the stop ends the identity read")
            .expect("a stopped run, not a failed one");
            assert_eq!(
                (outcome.cancelled, outcome.timed_out, outcome.failed),
                (!by_timeout, by_timeout, false),
                "timeout {by_timeout}"
            );
            let r = state.lock().unwrap();
            let folder = r
                .mkdirs
                .iter()
                .find(|d| d.starts_with("/data/aeroftp-bench-"))
                .cloned()
                .expect("run folder");
            assert!(r.dirs.contains(&folder), "{:?}", r.dirs);
            assert_eq!(r.uploads, 0, "{:?}", r.ops);
            assert!(
                !r.ops
                    .iter()
                    .any(|op| op.starts_with("rmdir") || op.starts_with("purge")),
                "{:?}",
                r.ops
            );
            let errors = outcome.report.summary.errors.join("\n");
            assert!(
                errors.contains(&folder) && errors.contains("stopped while it read the identity"),
                "{errors}"
            );
        }
    }

    /// CodeRabbit and Onda on #1745: after a stop the run folder is looked
    /// for again, and a folder found at the path is never removed with its
    /// contents, nor removed at all: an empty one (Koofr: an upload cut
    /// short brings the run folder back) does not prove who made it either,
    /// also on a server that refuses to remove a folder holding anything
    /// (FTP, SFTP). It stays, named, and no second removal is sent.
    #[tokio::test]
    async fn a_folder_back_at_the_run_path_after_a_stop_never_loses_its_files() {
        for (with_ids, empty, has_trash) in [
            (true, false, true),
            (true, true, true),
            (false, false, true),
            (false, true, true),
            (false, false, false),
            (false, true, false),
        ] {
            // A server with a trash runs in a folder of its own; an
            // empty-only one in the shared base.
            let runs_in = if has_trash {
                "/data/aeroftp-bench-"
            } else {
                "/data/aeroftp-bench/"
            };
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.has_trash = has_trash;
                r.with_ids = with_ids;
                r.reappear_after_removal = Some(runs_in.into());
                r.reappear_empty = empty;
            }
            let token = CancellationToken::new();
            let observer = CancelOn {
                operation: "download",
                token: token.clone(),
            };
            let outcome = run(
                provider,
                "/data",
                options(BenchmarkLevel::Quick, "1K", Some(token)),
                &observer,
            )
            .await
            .unwrap();
            assert!(outcome.cancelled);
            let case = format!("ids {with_ids}, empty {empty}, trash {has_trash}");
            let r = state.lock().unwrap();
            let folder = r
                .mkdirs
                .iter()
                .find(|d| d.starts_with(runs_in))
                .cloned()
                .expect("run folder");
            let removals = r
                .recursive_removals
                .iter()
                .filter(|d| **d == folder)
                .count();
            let errors = &outcome.report.summary.errors;
            let left_alone = errors
                .iter()
                .any(|e| e.contains(&folder) && e.contains("left alone"));
            // Only the run's own folder ever goes recursively.
            assert_eq!(removals, 1, "{case}: {:?}", r.ops);
            if !empty {
                assert!(
                    r.files.contains_key(&format!("{folder}/theirs.bin")),
                    "{case}: {:?}",
                    r.files.keys().collect::<Vec<_>>()
                );
            }
            assert!(r.dirs.contains(&folder), "{case}: {:?}", r.dirs);
            assert!(!r.rmdirs.contains(&folder), "{case}: {:?}", r.ops);
            assert!(left_alone, "{case}: {errors:?}");
        }
    }

    /// Onda R3 on #1745: behind rclone-crypt `off` with a `.bin` suffix the
    /// base `aeroftp-bench` and a file `aeroftp-bench.bin` are two names on
    /// the wire, and the generic purge tries the file first. An old
    /// `aeroftp-bench.bin` in the trash stays; only the folder is purged,
    /// with and without a captured identity.
    #[tokio::test]
    async fn a_folder_purge_behind_an_overlay_never_takes_a_file_of_its_name() {
        // Crypt alone, then compression outside it, which must forward the
        // folder calls instead of the generic ones.
        for (with_ids, compressed) in [(false, false), (true, false), (false, true), (true, true)] {
            let state = Arc::new(Mutex::new(Remote::default()));
            {
                let mut r = state.lock().unwrap();
                r.has_trash = true;
                r.with_ids = with_ids;
                r.dirs
                    .extend(["/data".to_string(), "/data/aeroftp-bench".to_string()]);
                r.trash.insert("/data/aeroftp-bench.bin".into());
            }
            let mut overlay = off_mode_overlay(&state);
            if compressed {
                overlay = Box::new(
                    crate::compress_overlay_provider::CompressOverlayProvider::new(overlay, 3),
                );
            }
            let (mut errors, mut notes) = (Vec::new(), Vec::new());
            let gone = super::super::engine::remove_empty_folder(
                &mut overlay,
                "/data/aeroftp-bench",
                true,
                &mut errors,
                &mut notes,
                &Silent,
            )
            .await;
            assert!(gone, "{with_ids} {compressed}: {errors:?}");
            let r = state.lock().unwrap();
            assert_eq!(
                r.purges,
                vec!["/data/aeroftp-bench"],
                "ids {with_ids}, compressed {compressed}"
            );
            assert_eq!(
                r.trash,
                BTreeSet::from(["/data/aeroftp-bench.bin".to_string()]),
                "ids {with_ids}, compressed {compressed}"
            );
        }
    }

    /// Onda R3 on #1745: the run folder too is purged in its folder form
    /// behind an `off`-mode overlay, never as `<run folder>.bin`.
    #[tokio::test]
    async fn a_run_behind_an_overlay_purges_its_run_folder_as_a_folder() {
        let state = Arc::new(Mutex::new(Remote::default()));
        {
            let mut r = state.lock().unwrap();
            r.has_trash = true;
            r.dirs.insert("/data".into());
        }
        let provider = off_mode_overlay(&state);
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
        let r = state.lock().unwrap();
        let run_folder = r
            .mkdirs
            .iter()
            .find(|dir| dir.starts_with("/data/aeroftp-bench-"))
            .expect("the run made its folder")
            .clone();
        assert!(r.purges.contains(&run_folder), "{:?}", r.purges);
        assert!(
            !r.purges
                .iter()
                .any(|p| *p == format!("{run_folder}.bin") || p == "/data/aeroftp-bench.bin"),
            "{:?}",
            r.purges
        );
    }

    /// Onda R3 on #1745: a first mkdir of the base that fails on the
    /// connection, or times out, says nothing about the folder above it. The
    /// run creates no folder above the base and writes nothing more, even
    /// when the existence checks answer afterwards.
    #[tokio::test]
    async fn a_transport_error_on_the_base_creates_nothing_and_stops() {
        for kind in ["network", "timeout", "created-then-lost"] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.require_parent = true;
                r.transport_error_once = Some(("Enc/aeroftp-bench".into(), kind));
            }
            let opts = options(BenchmarkLevel::Quick, "1K", None);
            let error = match run(provider, "Enc", opts, &Silent).await {
                Err(error) => error,
                Ok(_) => panic!("{kind}: the run went on"),
            };
            // The server may have made the folder before the answer was
            // lost: the message does not say nothing was written.
            assert!(
                error.contains("cannot create its base folder")
                    && error.contains("could not be confirmed")
                    && !error.contains("Nothing was written"),
                "{kind}: {error}"
            );
            let r = state.lock().unwrap();
            assert_eq!(r.mkdirs, vec!["Enc/aeroftp-bench"], "{kind}");
            assert!(!r.dirs.contains("Enc"), "{kind}: {:?}", r.dirs);
            // Nothing follows the failed request, a read included.
            assert_eq!(
                r.ops.last().map(String::as_str),
                Some("mkdir Enc/aeroftp-bench"),
                "{kind}: {:?}",
                r.ops
            );
        }
    }

    /// One setup step of the transport-error matrix: where the run starts,
    /// the explicit prefix if any, the path whose request fails, how many
    /// earlier matching mkdirs are let through, the mkdirs expected in the
    /// log, and the folders the error must name as possibly left.
    struct SetupCase {
        step: &'static str,
        start: &'static str,
        prefix: Option<&'static str>,
        path: &'static str,
        skip: usize,
        mkdirs: Vec<&'static str>,
        named: Vec<&'static str>,
    }

    /// Onda R4 on #1745: a connection failure, a provider timeout or a
    /// changed destination on any later step of the setup stops it too: the
    /// mkdir of the start folder, the retry of the base, the base mkdir
    /// before the run folder, a check of the start folder, and a folder of
    /// an explicit prefix. The last request sent is the one that failed, no
    /// removal follows, and the error keeps its cause and names what may
    /// exist.
    #[tokio::test]
    async fn a_transport_error_anywhere_in_the_setup_stops_every_later_request() {
        let base = "Enc/aeroftp-bench";
        for kind in ["network", "timeout", "target"] {
            let cause = match kind {
                "network" => ProviderError::NetworkError("connection reset".into()),
                "timeout" => ProviderError::Timeout,
                _ => ProviderError::TargetChanged,
            }
            .to_string();
            let cases = [
                SetupCase {
                    step: "start folder",
                    start: "Enc",
                    prefix: None,
                    path: "Enc",
                    skip: 0,
                    mkdirs: vec![base, "Enc"],
                    named: vec!["Enc"],
                },
                SetupCase {
                    step: "base retry",
                    start: "Enc",
                    prefix: None,
                    path: base,
                    skip: 1,
                    mkdirs: vec![base, "Enc", base],
                    named: vec!["Enc", base],
                },
                SetupCase {
                    step: "scratch base",
                    start: "Enc",
                    prefix: None,
                    path: base,
                    skip: 2,
                    mkdirs: vec![base, "Enc", base, base],
                    named: vec!["Enc", base],
                },
                SetupCase {
                    step: "check",
                    start: "Enc",
                    prefix: None,
                    path: "Enc",
                    skip: 0,
                    mkdirs: vec![base],
                    named: vec![],
                },
                SetupCase {
                    step: "prefix",
                    start: "/data",
                    prefix: Some("/data/live-tests"),
                    path: "/data/live-tests",
                    skip: 0,
                    mkdirs: vec!["/data", "/data/live-tests"],
                    named: vec!["/data/live-tests"],
                },
                // `/data` was there before: a failed mkdir of it made
                // nothing, and it is never offered for removal.
                SetupCase {
                    step: "existing prefix",
                    start: "/data",
                    prefix: Some("/data/live-tests"),
                    path: "/data",
                    skip: 0,
                    mkdirs: vec!["/data"],
                    named: vec![],
                },
            ];
            for SetupCase {
                step,
                start,
                prefix,
                path,
                skip,
                mkdirs,
                named,
            } in cases
            {
                let (state, provider) = remote();
                {
                    let mut r = state.lock().unwrap();
                    r.require_parent = prefix.is_none();
                    if step == "check" {
                        r.transport_on_exists = Some((path.into(), kind));
                    } else {
                        r.transport_error_once = Some((path.into(), kind));
                        r.transport_skip = skip;
                    }
                }
                let mut opts = options(BenchmarkLevel::Quick, "1K", None);
                opts.test_root_prefix = prefix.map(str::to_string);
                let error = match run(provider, start, opts, &Silent).await {
                    Err(error) => error,
                    Ok(_) => panic!("{kind} on {step}: the run went on"),
                };
                assert!(
                    error.contains(&format!("'{path}' failed ({cause})"))
                        && error.contains("could not be confirmed"),
                    "{kind} on {step}: {error}"
                );
                // The clause is there exactly when folders are expected, and
                // names those folders and no other.
                let clause = "; these folders may have been created by this run: ";
                let listed = error.split_once(clause).map(|(_, rest)| {
                    rest.split_once(". Check them")
                        .map_or(rest, |(list, _)| list)
                        .to_string()
                });
                if named.is_empty() {
                    assert_eq!(listed, None, "{kind} on {step}: {error}");
                } else {
                    assert_eq!(
                        listed.as_deref(),
                        Some(named.join(", ").as_str()),
                        "{kind} on {step}: {error}"
                    );
                }
                assert_eq!(
                    error.contains("check that the profile still points"),
                    kind == "target",
                    "{kind} on {step}: {error}"
                );
                let r = state.lock().unwrap();
                assert_eq!(r.mkdirs, mkdirs, "{kind} on {step}");
                // The failed request is the last one sent, reads included:
                // no check is retried after it.
                let failed = if step == "check" {
                    format!("exists {path}")
                } else {
                    format!("mkdir {path}")
                };
                assert_eq!(r.ops.last(), Some(&failed), "{kind} on {step}: {:?}", r.ops);
                assert!(
                    r.rmdirs.is_empty() && r.recursive_removals.is_empty() && r.purges.is_empty(),
                    "{kind} on {step}: {:?} {:?} {:?}",
                    r.rmdirs,
                    r.recursive_removals,
                    r.purges
                );
            }
        }
    }

    /// Onda R2 on #1745: a file that lands in the created start folder after
    /// the run checked it is empty stays, with its folder: the folder goes
    /// through the provider's non-recursive removal, which refuses it, and
    /// the report says the folder was left.
    #[tokio::test]
    async fn a_file_landing_in_the_created_start_folder_is_never_removed() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.arrive_after_list = Some("Enc/theirs.txt".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "Enc", opts, &Silent).await.unwrap();
        assert!(
            outcome
                .report
                .summary
                .errors
                .iter()
                .any(|e| e.contains("'Enc' left in place")),
            "{:?}",
            outcome.report.summary.errors
        );
        let r = state.lock().unwrap();
        assert!(
            r.files.contains_key("Enc/theirs.txt"),
            "{:?}",
            r.files.keys()
        );
        assert!(r.dirs.contains("Enc"));
        assert!(
            r.recursive_removals
                .iter()
                .all(|dir| dir.starts_with("Enc/aeroftp-bench/")),
            "{:?}",
            r.recursive_removals
        );
    }

    /// CodeRabbit on #1745: on WebDAV `rmdir` lists the folder and then
    /// sends a DELETE that takes whatever it holds by then, so a file written
    /// in the created start folder after that listing went with it. Where
    /// the server cannot refuse a folder that is not empty at removal time,
    /// the start folders the run created stay and are named; the run's own
    /// base still goes.
    #[tokio::test]
    async fn a_created_start_folder_stays_where_removal_lists_then_deletes() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.rmdir_lists_first = true;
            r.arrive_during_rmdir = Some("Enc/theirs.txt".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "Enc", opts, &Silent).await.unwrap();
        assert!(
            outcome.report.notes.iter().any(|n| n.starts_with(
                "this folder created by the run stays on the server: Enc. The benchmark cannot confirm that this provider removes a folder only while it is empty"
            )),
            "{:?}",
            outcome.report.notes
        );
        let r = state.lock().unwrap();
        assert!(r.dirs.contains("Enc"), "{:?}", r.dirs);
        // The run folder of its own, `Enc/aeroftp-bench-<id>`, is the one
        // the cleanup removed.
        let folder = r
            .mkdirs
            .iter()
            .rev()
            .find(|d| d.starts_with("Enc/aeroftp-bench-"))
            .cloned()
            .expect("run folder");
        assert!(!r.dirs.contains(&folder), "{:?}", r.dirs);
        assert!(
            r.recursive_removals.contains(&folder),
            "{:?}",
            r.recursive_removals
        );
        assert!(
            !r.recursive_removals.iter().any(|dir| dir == "Enc"),
            "{:?}",
            r.recursive_removals
        );
        assert!(r.rmdirs.is_empty(), "{:?}", r.rmdirs);
        // Nothing arrived: no removal of the start folder ever ran.
        assert_eq!(
            r.arrive_during_rmdir.as_deref(),
            Some("Enc/theirs.txt"),
            "a removal of the start folder ran"
        );
    }

    /// CodeRabbit on #1745: a run that created a missing start folder and
    /// could not remove its own folder still names the start folder it
    /// leaves, beside the cleanup error, and removes nothing else.
    #[tokio::test]
    async fn a_created_start_folder_is_named_when_the_run_folder_cannot_be_removed() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.rmdir_lists_first = true;
            r.refuse_recursive_removal = true;
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "Enc", opts, &Silent).await.unwrap();
        assert!(
            outcome
                .report
                .summary
                .errors
                .iter()
                .any(|e| e.starts_with("cleanup of Enc/aeroftp-bench-") && e.contains("403")),
            "{:?}",
            outcome.report.summary.errors
        );
        assert!(
            outcome
                .report
                .notes
                .iter()
                .any(|n| n.starts_with("this folder created by the run stays on the server: Enc.")),
            "{:?}",
            outcome.report.notes
        );
        let r = state.lock().unwrap();
        assert!(r.dirs.contains("Enc"), "{:?}", r.dirs);
        assert!(r.rmdirs.is_empty(), "{:?}", r.rmdirs);
    }

    /// Onda R2 on #1745: through a real rclone-crypt overlay, a created
    /// folder that holds a name the overlay cannot decrypt lists empty, and
    /// a recursive delete would have taken that file. The removal goes
    /// through the overlay's own `rmdir`, which sees the hidden name and
    /// refuses: the file and its folder stay.
    #[tokio::test]
    async fn a_hidden_file_under_an_overlay_keeps_its_folder() {
        use crate::crypt_overlay_provider::{CryptOverlayProvider, OverlayKeys};
        use crate::rclone_crypt::{self, FilenameEncryption, RcloneCryptKeys};
        let (name_key, data_key, name_tweak) =
            rclone_crypt::derive_keys_with_tweak("overlay-pass", "overlay-salt").unwrap();
        let keys = OverlayKeys::Rclone(RcloneCryptKeys {
            name_key,
            data_key,
            name_tweak,
            filename_encryption: FilenameEncryption::Standard,
            off_suffix: String::new(),
            directory_name_encryption: true,
        });
        let state = Arc::new(Mutex::new(Remote::default()));
        let mut overlay: Box<dyn StorageProvider> = Box::new(CryptOverlayProvider::new(
            Box::new(MemRemote(state.clone())),
            keys,
            "/",
        ));
        overlay.mkdir("/Enc").await.unwrap();
        let wire = state.lock().unwrap().dirs.iter().next().unwrap().clone();
        let foreign = format!("{wire}/not-an-encrypted-name");
        state
            .lock()
            .unwrap()
            .files
            .insert(foreign.clone(), b"x".to_vec());
        assert!(overlay.list("/Enc").await.unwrap().is_empty(), "premise");
        let (mut errors, mut notes) = (Vec::new(), Vec::new());
        let gone = super::super::engine::remove_empty_folder(
            &mut overlay,
            "/Enc",
            false,
            &mut errors,
            &mut notes,
            &Silent,
        )
        .await;
        assert!(!gone, "{errors:?}");
        let r = state.lock().unwrap();
        assert!(
            r.files.contains_key(&foreign),
            "the hidden file was removed"
        );
        assert!(r.dirs.contains(&wire));
        assert!(
            r.recursive_removals.is_empty(),
            "{:?}",
            r.recursive_removals
        );
        assert!(
            errors.iter().any(|e| e.contains("left in place")),
            "{errors:?}"
        );
    }

    /// A start folder that exists is the user's: it is never removed.
    #[tokio::test]
    async fn an_existing_start_folder_stays_after_the_run() {
        let (state, provider) = remote();
        {
            let mut r = state.lock().unwrap();
            r.require_parent = true;
            r.dirs.insert("Enc".into());
        }
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "Enc", opts, &Silent).await.unwrap();
        assert!(outcome.report.summary.errors.is_empty());
        assert!(!outcome
            .report
            .notes
            .iter()
            .any(|n| n.contains("start folder")));
        assert_eq!(
            state.lock().unwrap().dirs,
            BTreeSet::from(["/data".to_string(), "Enc".to_string()])
        );
    }

    #[tokio::test]
    async fn a_run_measures_and_leaves_nothing_behind() {
        let (state, provider) = remote();
        let opts = options(BenchmarkLevel::Quick, "1K", None);
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        let ops: Vec<&str> = outcome
            .report
            .results
            .iter()
            .map(|r| r.operation.as_str())
            .collect();
        assert_eq!(ops, vec!["upload", "download", "latency"]);
        assert!(!outcome.early_abort && !outcome.cancelled);
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
        assert_eq!(outcome.report.summary.total_bytes_transferred, 2048);
        assert_eq!(outcome.report.access, "SFTP");
        let r = state.lock().unwrap();
        assert!(r.files.is_empty(), "{:?}", r.files.keys());
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    #[tokio::test]
    async fn a_run_cancelled_before_it_starts_uploads_nothing_and_cleans_up() {
        let (state, provider) = remote();
        let token = CancellationToken::new();
        token.cancel();
        let outcome = run(
            provider,
            "/data",
            options(BenchmarkLevel::Quick, "1K", Some(token)),
            &Silent,
        )
        .await
        .unwrap();
        assert!(outcome.cancelled && outcome.early_abort);
        assert!(outcome.report.results.is_empty());
        assert!(outcome
            .report
            .summary
            .errors
            .iter()
            .any(|e| e.starts_with("benchmark cancelled")));
        let r = state.lock().unwrap();
        assert_eq!(r.uploads, 0);
        assert!(r.files.is_empty(), "{:?}", r.files.keys());
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    #[tokio::test]
    async fn a_run_cancelled_midway_keeps_what_it_measured_and_cleans_up() {
        let (state, provider) = remote();
        let token = CancellationToken::new();
        let observer = CancelOn {
            operation: "download",
            token: token.clone(),
        };
        let outcome = run(
            provider,
            "/data",
            options(BenchmarkLevel::Quick, "1K", Some(token)),
            &observer,
        )
        .await
        .unwrap();
        assert!(outcome.cancelled);
        let ops: Vec<&str> = outcome
            .report
            .results
            .iter()
            .map(|r| r.operation.as_str())
            .collect();
        // The cancel lands after the upload, which stays measured, and before
        // the download, which is not counted as a failure.
        assert_eq!(ops, vec!["upload"]);
        assert!(!results_have_fatal(&outcome.report.results));
        let r = state.lock().unwrap();
        assert!(r.files.is_empty(), "{:?}", r.files.keys());
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    /// A remote with a trash. `Unpurgeable`: deletes go to a trash this
    /// client cannot purge (Koofr). `LivePath`: a recursive delete purges a
    /// live folder, while many-files uses identities captured before deletion
    /// (Proton's CLI).
    #[derive(Clone, Copy, PartialEq)]
    enum TrashKind {
        Unpurgeable,
        LivePath,
        /// Deletes go to the trash and the purge finds an item there by the
        /// path it had (Google Drive, Dropbox, MEGA and most consumer clouds).
        OriginalPath,
    }

    struct TrashKeepingRemote {
        inner: MemRemote,
        kind: TrashKind,
        trash: Arc<Mutex<Vec<String>>>,
        /// Every path `delete_permanent` was called with, in call order.
        purge_calls: Arc<Mutex<Vec<String>>>,
        /// `delete_permanent` never answers, as a server that stopped.
        hang_purge: bool,
        /// `delete_permanent` raises this token, as a Ctrl+C during the purge.
        cancel_on_purge: Option<CancellationToken>,
        /// A live purge moves the item to the trash and then fails to purge
        /// it there, as Proton's CLI can.
        fail_live_purge: bool,
        /// Capture of this many-files index fails. The others stay `Ok(None)`
        /// or a live-path id, so one `Err` is not the whole batch.
        fail_capture_index: Option<u32>,
    }

    #[async_trait]
    impl StorageProvider for TrashKeepingRemote {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            self.inner.provider_type()
        }
        fn display_name(&self) -> String {
            self.inner.display_name()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            self.inner.connect().await
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            self.inner.disconnect().await
        }
        fn is_connected(&self) -> bool {
            self.inner.is_connected()
        }
        async fn list(&mut self, p: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            self.inner.list(p).await
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            self.inner.pwd().await
        }
        async fn cd(&mut self, p: &str) -> Result<(), ProviderError> {
            self.inner.cd(p).await
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            self.inner.cd_up().await
        }
        async fn download(
            &mut self,
            r: &str,
            l: &str,
            cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.inner.download(r, l, cb).await
        }
        async fn download_to_bytes(&mut self, r: &str) -> Result<Vec<u8>, ProviderError> {
            self.inner.download_to_bytes(r).await
        }
        async fn upload(
            &mut self,
            l: &str,
            r: &str,
            cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.inner.upload(l, r, cb).await
        }
        async fn mkdir(&mut self, p: &str) -> Result<(), ProviderError> {
            self.inner.mkdir(p).await
        }
        async fn delete(&mut self, p: &str) -> Result<(), ProviderError> {
            self.inner.delete(p).await?;
            self.trash.lock().unwrap().push(p.to_string());
            Ok(())
        }
        async fn rmdir(&mut self, p: &str) -> Result<(), ProviderError> {
            self.inner.rmdir(p).await
        }
        async fn rmdir_recursive(&mut self, p: &str) -> Result<(), ProviderError> {
            // A real provider answers for a path that is not there.
            if !self.inner.exists(p).await? {
                return Err(ProviderError::NotFound(p.to_string()));
            }
            self.trash.lock().unwrap().push(p.to_string());
            self.inner.rmdir_recursive(p).await
        }
        async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.inner.rename(from, to).await
        }
        async fn stat(&mut self, p: &str) -> Result<RemoteEntry, ProviderError> {
            self.inner.stat(p).await
        }
        async fn size(&mut self, p: &str) -> Result<u64, ProviderError> {
            self.inner.size(p).await
        }
        async fn exists(&mut self, p: &str) -> Result<bool, ProviderError> {
            self.inner.exists(p).await
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            self.inner.keep_alive().await
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            self.inner.server_info().await
        }
        fn trash_left_unpurged(&self) -> Option<&'static str> {
            (self.kind == TrashKind::Unpurgeable)
                .then_some("this provider keeps deleted items in its trash")
        }
        fn purges_live_path(&self) -> bool {
            self.kind == TrashKind::LivePath
        }
        async fn capture_trash_identities(
            &mut self,
            paths: &[String],
        ) -> Vec<Result<Option<String>, ProviderError>> {
            paths
                .iter()
                .enumerate()
                .map(|(index, path)| {
                    if self.fail_capture_index == Some(index as u32) {
                        return Err(ProviderError::Other("capture failed".into()));
                    }
                    if self.kind == TrashKind::LivePath {
                        Ok(Some(format!("uid:{path}")))
                    } else {
                        Ok(None)
                    }
                })
                .collect()
        }
        async fn delete_permanent_with_identity(
            &mut self,
            p: &str,
            identity: Option<&str>,
        ) -> Result<bool, ProviderError> {
            if self.kind == TrashKind::LivePath && identity == Some(format!("uid:{p}").as_str()) {
                let mut trash = self.trash.lock().unwrap();
                let before = trash.len();
                trash.retain(|item| item != p);
                return Ok(trash.len() < before);
            }
            self.delete_permanent(p).await
        }
        async fn delete_permanent(&mut self, p: &str) -> Result<bool, ProviderError> {
            self.purge_calls.lock().unwrap().push(p.to_string());
            if self.hang_purge {
                std::future::pending::<()>().await;
            }
            if let Some(token) = &self.cancel_on_purge {
                token.cancel();
            }
            if self.kind == TrashKind::OriginalPath {
                let mut trash = self.trash.lock().unwrap();
                let before = trash.len();
                trash.retain(|t| t != p);
                return Ok(trash.len() < before);
            }
            if self.kind != TrashKind::LivePath || !self.inner.exists(p).await? {
                // Gone already, as after a recursive delete: nothing found.
                return Ok(false);
            }
            // Trashed and purged in one step: nothing stays in the trash.
            self.inner.rmdir_recursive(p).await?;
            if self.fail_live_purge {
                self.trash.lock().unwrap().push(p.to_string());
                return Err(ProviderError::Other("purge refused".into()));
            }
            Ok(true)
        }
    }

    /// The remote's state, its trash, and the provider to run against.
    type TrashRemote = (
        Arc<Mutex<Remote>>,
        Arc<Mutex<Vec<String>>>,
        Box<dyn StorageProvider>,
    );

    fn trash_remote(kind: TrashKind) -> TrashRemote {
        let (state, _) = remote();
        let trash = Arc::new(Mutex::new(Vec::new()));
        let provider = Box::new(TrashKeepingRemote {
            inner: MemRemote(state.clone()),
            kind,
            trash: trash.clone(),
            purge_calls: Arc::default(),
            hang_purge: false,
            cancel_on_purge: None,
            fail_live_purge: false,
            fail_capture_index: None,
        });
        (state, trash, provider)
    }

    #[tokio::test]
    async fn a_trash_the_run_cannot_purge_is_a_note_not_passed_over() {
        let (_state, _trash, provider) = trash_remote(TrashKind::Unpurgeable);
        let outcome = run(
            provider,
            "/data",
            options(BenchmarkLevel::Quick, "1K", None),
            &Silent,
        )
        .await
        .unwrap();
        // #368 (Ehud): told, as a note: the folder was deleted and stays in
        // the trash by design, which is not a failed purge.
        assert!(
            outcome.report.notes.iter().any(|n| n
                .contains("was deleted and stays in the provider's trash")
                && n.contains("keeps deleted items in its trash")),
            "{:?}",
            outcome.report.notes
        );
        assert!(
            !outcome
                .report
                .summary
                .errors
                .iter()
                .any(|e| e.contains("trash")),
            "{:?}",
            outcome.report.summary.errors
        );
        // Live run (#368): a trash note is not a measurement note, so the
        // round trip still reads as the service's, never as a local bridge.
        let signal = outcome.report.signal.as_ref().expect("latency measured");
        assert!(signal.bars.is_some(), "{signal:?}");
    }

    #[tokio::test]
    async fn a_client_that_purges_a_live_path_leaves_nothing_in_the_trash() {
        let (state, trash, provider) = trash_remote(TrashKind::LivePath);
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.test_root_prefix = Some("/tests/run".into());
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        // The run folder was purged where it stood, never moved to the trash
        // by a plain delete. The two prefix folders the run created stay and
        // are named: this backend's removal is not refused by the server for
        // a folder that is not empty (CodeRabbit on #1745).
        {
            let seen_trash = trash.lock().unwrap().clone();
            assert!(seen_trash.is_empty(), "{:?}", seen_trash);
        }
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
        assert!(
            outcome.report.notes.iter().any(|n| n.starts_with(
                "these folders created by the run stay on the server: /tests, /tests/run."
            )),
            "{:?}",
            outcome.report.notes
        );
        let r = state.lock().unwrap();
        assert_eq!(
            r.dirs,
            BTreeSet::from(["/data", "/tests", "/tests/run"].map(String::from))
        );
    }

    #[tokio::test]
    async fn a_live_purge_that_fails_after_the_trash_is_one_error_not_three() {
        let (state, _) = remote();
        let trash = Arc::new(Mutex::new(Vec::new()));
        let provider = Box::new(TrashKeepingRemote {
            inner: MemRemote(state.clone()),
            kind: TrashKind::LivePath,
            trash: trash.clone(),
            purge_calls: Arc::default(),
            hang_purge: false,
            cancel_on_purge: None,
            fail_live_purge: true,
            fail_capture_index: None,
        });
        let outcome = run(
            provider,
            "/data",
            options(BenchmarkLevel::Quick, "1K", None),
            &Silent,
        )
        .await
        .unwrap();
        let errors = &outcome.report.summary.errors;
        // The folders left the drive and sit in the trash, which the purge
        // error says; the plain removal after it found nothing to remove.
        assert!(
            errors.iter().any(|e| e.starts_with("trash purge of")),
            "{errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| e.starts_with("cleanup of") || e.contains("could not be removed")),
            "{errors:?}"
        );
        assert_eq!(
            state.lock().unwrap().dirs,
            BTreeSet::from(["/data".to_string()])
        );
    }

    fn many_files_options() -> BenchmarkOptions {
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.config.sizes_bytes.clear();
        opts.many_files = resolve_many_files_config(Some(3), "1K").unwrap();
        opts
    }

    #[tokio::test]
    async fn the_many_files_workload_purges_every_file_it_deleted() {
        let (state, trash, provider) = trash_remote(TrashKind::OriginalPath);
        let outcome = run(provider, "/data", many_files_options(), &Silent)
            .await
            .unwrap();
        let ops: Vec<&str> = outcome
            .report
            .results
            .iter()
            .map(|r| r.operation.as_str())
            .collect();
        assert!(ops.contains(&"delete-all"), "{ops:?}");
        // Each file delete-all sent to the trash is purged after it, and so is
        // the run folder: nothing of the run is left in the trash.
        {
            let seen_trash = trash.lock().unwrap().clone();
            assert!(seen_trash.is_empty(), "{:?}", seen_trash);
        }
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
        assert_eq!(
            state.lock().unwrap().dirs,
            BTreeSet::from(["/data".to_string()])
        );
    }

    #[tokio::test]
    async fn the_many_files_workload_purges_a_live_path_clients_files_by_identity() {
        let (_state, trash, provider) = trash_remote(TrashKind::LivePath);
        let outcome = run(provider, "/data", many_files_options(), &Silent)
            .await
            .unwrap();
        assert!(trash.lock().unwrap().is_empty(), "{trash:?}");
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
    }

    /// File 1's capture fails. The other two are `Ok(None)` and still purge by
    /// path. The failed file must not be purged as if its identity were missing.
    #[tokio::test]
    async fn a_failed_capture_does_not_purge_that_file_by_path() {
        let (state, _) = remote();
        let trash = Arc::new(Mutex::new(Vec::new()));
        let purge_calls = Arc::new(Mutex::new(Vec::new()));
        let provider = Box::new(TrashKeepingRemote {
            inner: MemRemote(state),
            kind: TrashKind::OriginalPath,
            trash: trash.clone(),
            purge_calls: purge_calls.clone(),
            hang_purge: false,
            cancel_on_purge: None,
            fail_live_purge: false,
            fail_capture_index: Some(1),
        });
        let outcome = run(provider, "/data", many_files_options(), &Silent)
            .await
            .unwrap();
        let calls = purge_calls.lock().unwrap().clone();
        assert!(
            calls.iter().any(|path| path.contains("f000000-")),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|path| path.contains("f000002-")),
            "{calls:?}"
        );
        assert!(
            calls.iter().all(|path| !path.contains("f000001-")),
            "{calls:?}"
        );
        let left: Vec<String> = trash
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.contains("f000001-"))
            .cloned()
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        let errors = &outcome.report.summary.errors;
        assert!(
            errors
                .iter()
                .any(|error| error.contains("identity capture of file 1 failed")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("trash purge of")),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn the_many_files_workload_says_when_its_files_stay_in_the_trash() {
        let (_state, _trash, provider) = trash_remote(TrashKind::Unpurgeable);
        let outcome = run(provider, "/data", many_files_options(), &Silent)
            .await
            .unwrap();
        assert!(
            outcome
                .report
                .notes
                .iter()
                .any(|n| n.contains("3 files the many-files workload deleted")),
            "{:?}",
            outcome.report.notes
        );
        assert!(
            !outcome
                .report
                .summary
                .errors
                .iter()
                .any(|e| e.contains("trash")),
            "{:?}",
            outcome.report.summary.errors
        );
    }

    #[tokio::test]
    async fn two_many_files_runs_never_reuse_a_trash_file_name() {
        let (state, trash, provider) = trash_remote(TrashKind::Unpurgeable);
        let first = run(provider, "/data", many_files_options(), &Silent)
            .await
            .unwrap();
        let provider = Box::new(TrashKeepingRemote {
            inner: MemRemote(state),
            kind: TrashKind::Unpurgeable,
            trash: trash.clone(),
            purge_calls: Arc::default(),
            hang_purge: false,
            cancel_on_purge: None,
            fail_live_purge: false,
            fail_capture_index: None,
        });
        let second = run(provider, "/data", many_files_options(), &Silent)
            .await
            .unwrap();
        let names: Vec<String> = trash
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with(".dat"))
            .map(|path| path.rsplit('/').next().unwrap().to_string())
            .collect();
        assert_eq!(names.len(), 6, "{names:?}");
        assert_eq!(names.iter().collect::<BTreeSet<_>>().len(), 6, "{names:?}");
        for report in [first.report, second.report] {
            let run_id = &report.report_id[..8];
            assert_eq!(
                names.iter().filter(|name| name.contains(run_id)).count(),
                3,
                "run {run_id}: {names:?}"
            );
        }
    }

    /// A remote with the many-files workload's three files in its trash, the
    /// paths its purge was asked for, and the provider.
    fn purging_remote(
        hang_purge: bool,
        cancel_on_purge: Option<CancellationToken>,
    ) -> (Arc<Mutex<Vec<String>>>, Box<dyn StorageProvider>) {
        let (state, _) = remote();
        let purge_calls = Arc::new(Mutex::new(Vec::new()));
        let provider = Box::new(TrashKeepingRemote {
            inner: MemRemote(state),
            kind: TrashKind::OriginalPath,
            trash: Arc::new(Mutex::new((0..3).map(|i| format!("/data/f{i}")).collect())),
            purge_calls: purge_calls.clone(),
            hang_purge,
            cancel_on_purge,
            fail_live_purge: false,
            fail_capture_index: None,
        });
        (purge_calls, provider)
    }

    #[tokio::test]
    async fn the_many_files_purge_ends_at_its_budget_not_one_bound_per_file() {
        let (calls, mut provider) = purging_remote(true, None);
        let mut errors = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            purge_deleted_files_with_identities(
                &mut provider,
                &[0, 1, 2],
                &|i| format!("/data/f{i}"),
                &mut vec![Ok(None); 3],
                &CancellationToken::new(),
                std::time::Duration::from_millis(200),
                &mut errors,
                &mut Vec::new(),
            ),
        )
        .await
        .expect("the purge ends at its budget");
        // The first purge never answered: the pass gave up there instead of
        // waiting the same bound on each file after it.
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(
            errors
                .iter()
                .any(|e| e
                    .contains("3 of the 3 files the many-files workload deleted were not purged")),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn the_many_files_purge_ends_at_a_stop() {
        let stop = CancellationToken::new();
        let (calls, mut provider) = purging_remote(false, Some(stop.clone()));
        let mut errors = Vec::new();
        purge_deleted_files_with_identities(
            &mut provider,
            &[0, 1, 2],
            &|i| format!("/data/f{i}"),
            &mut vec![Ok(None); 3],
            &stop,
            std::time::Duration::from_secs(120),
            &mut errors,
            &mut Vec::new(),
        )
        .await;
        // The stop came during the first purge, which finished; the other
        // two were not started.
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(
            errors.iter().any(|e| e
                .contains("2 of the 3 files the many-files workload deleted were not purged")
                && e.contains("stopped")),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn a_run_probes_latency_and_reports_a_signal() {
        let (_state, provider) = remote();
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.connect_ms = Some(42.0);
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        let report = &outcome.report;
        assert_eq!(report.results[0].operation, "connect");
        assert_eq!(report.results[0].latency_ms.p50, 42.0);
        let latency = report
            .results
            .iter()
            .find(|r| r.operation == "latency")
            .expect("a latency row");
        assert_eq!(
            latency.runs,
            crate::community_benchmark::engine::BENCHMARK_LATENCY_SAMPLES
        );
        let signal = report.signal.as_ref().expect("a signal");
        // An in-memory round trip is well under 80 ms: four bars.
        assert_eq!(signal.bars, Some(4));
        assert!(!signal.local_bridge);
        assert_eq!(signal.samples, latency.runs);
    }

    #[tokio::test]
    async fn a_local_endpoint_gets_no_bars() {
        let (_state, provider) = remote();
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.local_endpoint = true;
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        let signal = outcome.report.signal.expect("a signal");
        assert!(signal.local_bridge && !signal.metadata_cached);
        assert_eq!(signal.bars, None);
    }

    #[tokio::test]
    async fn a_prefix_folder_the_run_created_is_removed_and_one_it_found_is_kept() {
        let (state, provider) = remote();
        state.lock().unwrap().dirs.insert("/keep".into());
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.test_root_prefix = Some("/keep/new/deeper".into());
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        assert!(
            outcome.report.summary.errors.is_empty(),
            "{:?}",
            outcome.report.summary.errors
        );
        let r = state.lock().unwrap();
        assert_eq!(
            r.dirs,
            BTreeSet::from(["/data".to_string(), "/keep".to_string()])
        );
        assert!(r.files.is_empty(), "{:?}", r.files.keys());
    }

    /// CodeRabbit on #1745: MEGAcmd's `rmdir` lists the folder and then
    /// moves it to the bin, and its purge goes by a handle read before a
    /// move addressed by path, so neither proves which folder went or that
    /// it was still empty. A prefix folder the run created on such a
    /// backend stays and is named, as a start folder does, whether or not a
    /// file lands in it: nothing of it reaches the trash, nothing is purged,
    /// and an older item of its name in the trash stays. On a server that
    /// refuses a folder that is not empty, it is removed.
    #[tokio::test]
    async fn a_created_prefix_stays_where_removal_lists_then_deletes() {
        for arrival in [None, Some("/keep/new/theirs.txt")] {
            let (state, provider) = remote();
            {
                let mut r = state.lock().unwrap();
                r.dirs.insert("/keep".into());
                r.has_trash = true;
                r.rmdir_lists_first = true;
                r.arrive_during_rmdir = arrival.map(str::to_string);
                r.older_trash.insert("/keep/new".into());
            }
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.test_root_prefix = Some("/keep/new/deeper".into());
            let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
            let r = state.lock().unwrap();
            assert!(r.dirs.contains("/keep/new"), "{arrival:?}: {:?}", r.dirs);
            assert!(
                !r.recursive_removals.iter().any(|d| d == "/keep/new"),
                "{arrival:?}: {:?}",
                r.recursive_removals
            );
            assert!(
                !r.purges.iter().any(|d| d == "/keep/new"),
                "{arrival:?}: {:?}",
                r.purges
            );
            assert!(r.older_trash.contains("/keep/new"), "{arrival:?}");
            assert!(
                outcome
                    .report
                    .notes
                    .iter()
                    .any(|n| n.contains(
                        "created by the run stay on the server: /keep/new, /keep/new/deeper"
                    ) || n.contains("created by the run stays on the server: /keep/new")),
                "{arrival:?}: {:?}",
                outcome.report.notes
            );
        }
    }

    #[tokio::test]
    async fn a_refused_upload_is_a_failed_row_and_a_failed_run() {
        let (state, provider) = remote();
        state.lock().unwrap().refuse_uploads = true;
        let outcome = run(
            provider,
            "/data",
            options(BenchmarkLevel::Quick, "1K", None),
            &Silent,
        )
        .await
        .unwrap();
        assert!(outcome.failed && outcome.early_abort);
        let upload = outcome
            .report
            .results
            .iter()
            .find(|r| r.operation == "upload")
            .expect("the failed upload is reported");
        assert_eq!(upload.runs, 0);
        assert_eq!(upload.errors.fatal, 1);
        assert!(outcome.report.signal.is_none());
        let r = state.lock().unwrap();
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    #[tokio::test]
    async fn a_server_that_stops_answering_ends_at_the_profile_timeout_and_cleans_up() {
        let (state, provider) = remote();
        state.lock().unwrap().hang_downloads = true;
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.profile_timeout_secs = 1;
        let started = std::time::Instant::now();
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        assert!(outcome.timed_out && !outcome.cancelled && !outcome.failed);
        assert!(outcome
            .report
            .summary
            .errors
            .iter()
            .any(|e| e.contains("profile-timeout")));
        // The upload measured before the hang is kept.
        assert!(outcome
            .report
            .results
            .iter()
            .any(|r| r.operation == "upload" && r.runs == 1));
        let r = state.lock().unwrap();
        assert!(r.files.is_empty(), "{:?}", r.files.keys());
        assert_eq!(r.dirs, BTreeSet::from(["/data".to_string()]));
    }

    /// Onda R2 on #1745: a URL that runs through the run folder lost only
    /// its head, because the run folder became `<run-folder>` first and the
    /// URL match stopped at its `<`; the file name and the signed query
    /// stayed in the report. Single run and comparison, as the CLI writes
    /// them to the file, the JSON output and the publish block.
    #[tokio::test]
    async fn a_url_through_the_run_folder_leaves_nothing_of_it_in_the_json() {
        let mut reports = Vec::new();
        for _ in 0..2 {
            let (state, provider) = remote();
            state.lock().unwrap().dirs.insert("Enc".into());
            let opts = options(BenchmarkLevel::Quick, "1K", None);
            let mut report = run(provider, "Enc", opts, &Silent).await.unwrap().report;
            let run_folder = report
                .private_paths
                .iter()
                .map(|(path, _)| path.clone())
                .max_by_key(String::len)
                .expect("the run records its folders");
            report.summary.errors.push(format!(
                "download failed for url (https://example.test/{run_folder}/FILE42?sig=SYNTH77)"
            ));
            reports.push(report);
        }
        let single = sanitized_reports_json(&reports[0], &[&reports[0]]).unwrap();
        let all: Vec<&BenchmarkReport> = reports.iter().collect();
        let compare = sanitized_reports_json(&all, &all).unwrap();
        for json in [single, compare] {
            serde_json::from_str::<serde_json::Value>(&json).unwrap();
            assert!(json.contains("<redacted-url>"), "{json}");
            for leak in ["FILE42", "SYNTH77", "example.test", "Enc/"] {
                assert!(!json.contains(leak), "{leak}: {json}");
            }
        }
    }

    #[tokio::test]
    async fn the_json_of_a_run_names_none_of_its_remote_paths() {
        let (_state, provider) = remote();
        let mut opts = options(BenchmarkLevel::Quick, "1K", None);
        opts.test_root_prefix = Some("/Private Stuff/bench".into());
        let outcome = run(provider, "/data", opts, &Silent).await.unwrap();
        let mut report = outcome.report;
        report
            .summary
            .errors
            .push("delete of /Private Stuff/bench failed".into());
        let json = sanitized_reports_json(&report, &[&report]).unwrap();
        assert!(!json.contains("Private Stuff"), "{json}");
        assert!(json.contains("<bench-folder>"), "{json}");
    }

    /// Onda on #1745: a remote path is replaced only in free text and only
    /// whole. A prefix named like a figure, a word of the report or the start
    /// of a token leaves the report's numbers, ids and fixed fields as they
    /// were and does not hide a token from its pattern, in the JSON of one
    /// run and in the comparison of several.
    #[tokio::test]
    async fn a_remote_path_named_like_a_figure_or_a_field_keeps_the_report_schema() {
        let mut reports = Vec::new();
        for prefix in ["1024", "id", "ghp", "quick", "upload"] {
            let (_state, provider) = remote();
            let mut opts = options(BenchmarkLevel::Quick, "1K", None);
            opts.test_root_prefix = Some(prefix.into());
            let mut report = run(provider, "/data", opts, &Silent).await.unwrap().report;
            report.summary.errors.push(format!(
                "delete of {prefix} failed, token ghp_{} refused",
                "A".repeat(36)
            ));
            reports.push(report);
        }
        let single = sanitized_reports_json(&reports[0], &[&reports[0]]).unwrap();
        let all: Vec<&BenchmarkReport> = reports.iter().collect();
        let compare = sanitized_reports_json(&all, &all).unwrap();
        let plain = |r: &BenchmarkReport| serde_json::to_value(r).unwrap();
        let check = |got: &serde_json::Value, report: &BenchmarkReport| {
            let want = plain(report);
            for key in ["report_id", "level", "access", "service", "schema_version"] {
                assert_eq!(got[key], want[key], "{key}");
            }
            assert_eq!(
                got["summary"]["total_bytes_transferred"],
                want["summary"]["total_bytes_transferred"]
            );
            assert_eq!(
                got["results"].as_array().map(Vec::len),
                want["results"].as_array().map(Vec::len)
            );
            for (g, w) in got["results"]
                .as_array()
                .unwrap()
                .iter()
                .zip(want["results"].as_array().unwrap())
            {
                for key in [
                    "payload_size_bytes",
                    "operation",
                    "protocol",
                    "runs",
                    "file_count",
                ] {
                    assert_eq!(g[key], w[key], "{key}");
                }
            }
            let errors = got["summary"]["errors"].to_string();
            assert!(
                errors.contains("delete of <bench-folder> failed"),
                "{errors}"
            );
            assert!(errors.contains("ghp_<redacted>"), "{errors}");
            assert!(!errors.contains("AAAA"), "{errors}");
        };
        check(&serde_json::from_str(&single).unwrap(), &reports[0]);
        let compared: serde_json::Value = serde_json::from_str(&compare).unwrap();
        for (got, report) in compared.as_array().unwrap().iter().zip(&reports) {
            check(got, report);
        }
    }
}

#[test]
fn a_file_count_alone_replaces_the_size_sweep_and_with_sizes_runs_both() {
    let (config, many) =
        resolve_benchmark_plan(BenchmarkLevel::Quick, None, None, None, Some(10), "64K").unwrap();
    assert!(config.sizes_bytes.is_empty());
    assert_eq!(many.map(|m| m.file_count), Some(10));
    let (config, many) = resolve_benchmark_plan(
        BenchmarkLevel::Quick,
        Some("1M"),
        None,
        None,
        Some(10),
        "64K",
    )
    .unwrap();
    assert_eq!(config.sizes_bytes, vec![1024 * 1024]);
    assert!(many.is_some());
    let (config, many) =
        resolve_benchmark_plan(BenchmarkLevel::Quick, None, None, None, None, "64K").unwrap();
    assert_eq!(config.sizes_bytes, vec![10 * 1024 * 1024]);
    assert!(many.is_none());
}

#[test]
fn signal_bars_follow_the_thresholds_and_lose_one_when_unsteady() {
    assert_eq!(benchmark_signal_bars(40.0, 50.0), 4);
    assert_eq!(benchmark_signal_bars(80.0, 90.0), 4);
    assert_eq!(benchmark_signal_bars(150.0, 160.0), 3);
    assert_eq!(benchmark_signal_bars(400.0, 450.0), 2);
    assert_eq!(benchmark_signal_bars(1200.0, 1300.0), 1);
    assert_eq!(benchmark_signal_bars(2000.0, 2100.0), 0);
    // p95 more than twice the median: one bar less.
    assert_eq!(benchmark_signal_bars(40.0, 120.0), 3);
    assert_eq!(benchmark_signal_bars(2000.0, 9000.0), 0);
}

#[test]
fn loopback_hosts_are_local_bridges_and_others_are_not() {
    for host in [
        "127.0.0.1",
        "http://127.0.0.1:4443/",
        "localhost",
        "http://localhost:8080/dav",
        "[::1]:4443",
        "::1",
        "127.0.0.2",
        "bridge.localhost",
    ] {
        assert!(benchmark_is_loopback_host(host), "{host}");
    }
    for host in [
        "jfs.jottacloud.com",
        "https://webdav.yandex.ru",
        "192.168.1.10",
        "10.0.0.1:22",
        "localhost.example.com",
    ] {
        assert!(!benchmark_is_loopback_host(host), "{host}");
    }
}

#[test]
fn urls_ipv6_and_spaced_user_folders_leave_no_trace_and_clock_times_stay() {
    let report = test_report(vec![
        "upload failed: error sending request for url (https://nas.example.org:8443/remote.php/dav/files/alice/x)".into(),
        "connect to 2001:db8:85a3::8a2e:370:7334 refused".into(),
        "connect to fe80:0:0:0:200:f8ff:fe21:67cf refused".into(),
        "local temp C:\\Users\\John Smith\\AppData failed".into(),
        "local temp /home/John Smith/tmp failed".into(),
        "retry at 12:00:00".into(),
    ]);
    let json = sanitized_report_json(&report).unwrap();
    for gone in [
        "nas.example.org",
        "alice",
        "2001:db8",
        "fe80:0",
        "John",
        "Smith",
    ] {
        assert!(!json.contains(gone), "{gone} in {json}");
    }
    assert!(json.contains("<redacted-url>"), "{json}");
    assert!(json.contains("12:00:00"), "{json}");
    assert!(json.contains("2026-10-08T15:00:00Z"), "{json}");
}

#[test]
fn private_paths_are_replaced_longest_first_and_the_root_is_left_alone() {
    let paths = vec![
        ("/Work/bench".to_string(), "<bench-folder>"),
        ("/Work/bench/run-1".to_string(), "<run-folder>"),
        ("/".to_string(), "<start-path>"),
    ];
    let out = scrub_private_paths(
        "cleanup of /Work/bench/run-1 and /Work/bench at /".to_string(),
        &paths,
    );
    assert_eq!(out, "cleanup of <run-folder> and <bench-folder> at /");
}

#[test]
fn a_private_path_is_replaced_only_where_it_stands_whole() {
    let paths = vec![
        ("/data".to_string(), "<start-path>"),
        ("bench".to_string(), "<bench-folder>"),
    ];
    let out = scrub_private_paths(
        "kept /database, bench.txt and benches; removed /data/x, bench. and (bench)".to_string(),
        &paths,
    );
    assert_eq!(
        out,
        "kept /database, bench.txt and benches; removed <start-path>/x, <bench-folder>. and (<bench-folder>)"
    );
}

/// CodeRabbit on #1745: a configured folder named like a marker never turns
/// the marker into a folder: an unrelated URL still reads `<redacted-url>`,
/// and only a real reference to the folder reads `<bench-folder>`.
#[test]
fn a_folder_named_like_a_marker_never_rewrites_the_marker() {
    let paths = vec![
        ("redacted-url".to_string(), "<bench-folder>"),
        ("bench-folder".to_string(), "<run-folder>"),
    ];
    let report = test_report(vec![
        "request to https://host.example/x failed; cleanup of redacted-url and bench-folder done"
            .into(),
    ]);
    let json = sanitized_report_json_scrubbing(&report, &paths).unwrap();
    assert!(
        json.contains(
            "request to <redacted-url> failed; cleanup of <bench-folder> and <run-folder> done"
        ),
        "{json}"
    );
    assert!(!json.contains("<<"), "{json}");
}

#[test]
fn compressed_ipv6_addresses_are_redacted_whole() {
    let report = test_report(vec![
        "connect to 2001:db8:85a3::8a2e:370:7334 refused".into(),
        "link-local fe80::200:f8ff:fe21:67cf unreachable".into(),
        "route 2001:db8:: has no gateway".into(),
        "loopback ::1 and fe80::1 refused".into(),
        "mapped ::ffff:192.0.2.1 refused".into(),
        "failed to connect to 2001:db9::1: Connection refused".into(),
        "2001:db9:85a3::8a2e:370:7335: timed out".into(),
        "host foo.2001:dba::1 is down".into(),
        "reset by 2001:dbb::1.Retrying".into(),
        "resolved fe80::201:f8ff:fe21:67ce.local".into(),
        "mapped ::ffff:192.0.2.9.extra".into(),
        "retry at 12:00:00, see std::fmt and lib::providers".into(),
    ]);
    let json = sanitized_report_json(&report).unwrap();
    for gone in [
        "370:7334",
        "8a2e",
        "f8ff:fe21:67cf",
        "fe21",
        "2001:db8",
        "::1",
        "fe80",
        "::ffff",
        "192.0.2.1",
        "2001:db9",
        "370:7335",
        "2001:dba",
        "dba::1",
        "2001:dbb",
        "67ce",
        "fe21",
        "192.0.2.9",
    ] {
        assert!(!json.contains(gone), "{gone} in {json}");
    }
    assert!(
        json.contains("failed to connect to <redacted-ip>: Connection refused"),
        "{json}"
    );
    assert!(json.contains("host foo.<redacted-ip> is down"), "{json}");
    assert!(json.contains("reset by <redacted-ip>.Retrying"), "{json}");
    assert!(json.contains("resolved <redacted-ip>.local"), "{json}");
    assert!(json.contains("mapped <redacted-ip>.extra"), "{json}");
    for kept in [
        "12:00:00",
        "std::fmt",
        "lib::providers",
        "2026-10-08T15:00:00Z",
    ] {
        assert!(json.contains(kept), "{kept} lost in {json}");
    }
    assert!(
        json.contains("route <redacted-ip> has no gateway"),
        "{json}"
    );
}

#[test]
fn the_sweep_refuses_a_compressed_ipv6_left_in_place() {
    assert!(benchmark_sanitization_sweep("at fe80::200:f8ff:fe21:67cf").is_err());
    assert!(benchmark_sanitization_sweep("at 2001:db8::").is_err());
    assert!(benchmark_sanitization_sweep("to 2001:db8::1: Connection refused").is_err());
    assert!(benchmark_sanitization_sweep("by 2001:db8::1.Retrying").is_err());
    assert!(benchmark_sanitization_sweep("at 11:18:10.123 and 23T11:18:10Z").is_ok());
    assert!(benchmark_sanitization_sweep("at 12:00:00 in std::fmt").is_ok());
}

#[test]
fn a_long_run_from_a_remote_error_is_redacted_quickly_and_whole() {
    // A provider error can carry a hex dump: one run of thousands of
    // characters made of hex digits and colons. Eight `ab` groups are already
    // an IPv6 address, so every one of them goes, and the address after the
    // dump is redacted too.
    let dump = "ab:".repeat(7000);
    let report = test_report(vec![format!("body {dump} from fe80::1 refused")]);
    let json = sanitized_report_json(&report).unwrap();
    // The scan takes as long on the dump whole as on ten tenths of it.
    crate::linear_time::assert_linear(
        "a hex dump",
        7000,
        |n| format!("body {} from fe80::1 refused", "ab:".repeat(n)),
        redact_ipv6,
    );
    assert!(!json.contains("ab:ab"), "a piece of the dump is left");
    assert!(!json.contains("fe80"), "the address after the dump is left");
    assert!(json.contains("from <redacted-ip> refused"));
}

#[test]
fn a_long_run_with_no_address_in_it_is_scanned_quickly() {
    // No start of this run parses: the worst case for the candidate scan,
    // which must stay bounded by the length of an address, not of the run.
    let dump = "xy:".repeat(7000);
    let json = sanitized_report_json(&test_report(vec![format!("body {dump} end")])).unwrap();
    // The scan takes as long on the run whole as on ten tenths of it.
    crate::linear_time::assert_linear(
        "a run with no address",
        7000,
        |n| format!("body {} end", "xy:".repeat(n)),
        redact_ipv6,
    );
    assert!(json.contains("xy:xy:xy"));
}

#[test]
fn each_client_gets_its_own_protocol_label_and_signal_kind() {
    use BenchmarkClient::*;
    // (client, provider type label) -> (Protocol, local bridge, metadata cache)
    let cases = [
        // MEGAcmd answers from its server on this machine.
        (MegaCmd, "REST API", false, false, ("CLI", true, false)),
        // Native MEGA answers stat from the tree it keeps in memory.
        (
            MegaNative,
            "REST API",
            false,
            false,
            ("REST API", false, true),
        ),
        // AeroFTP's own Proton client: Proton's API, answered from its cache.
        (ProtonNative, "CLI", false, false, ("REST API", false, true)),
        // Proton's official CLI reaches the service on every call: bars.
        (ProtonCli, "CLI", false, false, ("CLI", false, false)),
        // A loopback host or a Filen Desktop note is a local bridge.
        (Other, "WebDAV", true, false, ("WebDAV", true, false)),
        (Other, "S3", false, true, ("S3", true, false)),
        (Other, "REST API", false, false, ("REST API", false, false)),
    ];
    for (client, label, local, note, (access, bridge, cached)) in cases {
        assert_eq!(
            benchmark_endpoint_kind(client, label, local, note),
            (access.to_string(), bridge, cached),
            "{client:?}"
        );
    }
}

/// The five provider values Ehud masked by hand in his #368 report, with
/// synthetic stand-ins: the text a benchmark prints must not carry them.
#[test]
fn benchmark_redact_text_masks_the_values_of_the_368_report() {
    let cases = [
        (
            "upload of 10.0 MB failed: Transfer failed: error sending request for url (https://dev.opendrive.com/api/v1/upload/upload_file_chunk2.json/SYNTHFILEID42?temp_location=SYNTHTEMP77&chunk_offset=0)",
            &["SYNTHFILEID42", "SYNTHTEMP77", "dev.opendrive.com"][..],
        ),
        (
            "upload of 10.0 MB failed: Network error: error sending request for url (https://webdav.opendrive.com/SYNTHDIR/aeroftp-bench/payload.bin): connection error",
            &["SYNTHDIR", "webdav.opendrive.com"][..],
        ),
        (
            "upload of 10.0 MB failed: Transfer failed: error sending request for url (https://uploader793synth.disk.yandex.net/upload-target/20261031T132456.789.utd.SYNTHSIGNATURE)",
            &["SYNTHSIGNATURE", "uploader793synth"][..],
        ),
        (
            "trash purge of aeroftp-bench failed: Error in call to API function \"files/permanently_delete\": Your app (ID: 9876543) is not permitted to access this endpoint",
            &["9876543"][..],
        ),
    ];
    for (text, secrets) in cases {
        let out = benchmark_redact_text(text);
        for secret in secrets {
            assert!(!out.contains(secret), "{secret} survived in {out}");
        }
        // What failed and why stays readable.
        assert!(out.contains("failed"), "{out}");
    }
    assert!(benchmark_redact_text(cases[0].0).ends_with("for url (<redacted-url>)"));
    assert!(benchmark_redact_text(cases[3].0).contains("app (ID: <redacted>)"));
    // CodeRabbit on #1745: the bracket and the punctuation of the sentence
    // around a URL stay; a bracket of the URL itself goes with it.
    assert!(
        benchmark_redact_text(cases[1].0).ends_with("for url (<redacted-url>): connection error"),
        "{}",
        benchmark_redact_text(cases[1].0)
    );
    for (text, expected) in [
        ("see https://host.example/a(b)", "see <redacted-url>"),
        ("see (https://host.example/a(b)).", "see (<redacted-url>)."),
        ("visit https://host.example/x?k=v.", "visit <redacted-url>."),
        (
            "no opener https://host.example/x)",
            "no opener <redacted-url>",
        ),
    ] {
        assert_eq!(benchmark_redact_text(text), expected, "{text}");
    }
}

/// CodeRabbit on #1745: the folders the operator configured stay as written
/// in the printed notes and errors, an address or a user folder in them
/// included; what the provider put in the text around them is redacted.
#[test]
fn printed_report_text_keeps_the_configured_folders_whole() {
    let paths = vec![
        (
            "/mirror/192.0.2.7/aeroftp-bench-1".to_string(),
            "<run-folder>",
        ),
        ("/mirror/192.0.2.7".to_string(), "<bench-folder>"),
        ("/home/alice/aeroftp-bench".to_string(), "<bench-folder>"),
    ];
    for (text, expected) in [
        (
            "cleanup of /mirror/192.0.2.7/aeroftp-bench-1 failed: connect to 198.51.100.4 refused",
            "cleanup of /mirror/192.0.2.7/aeroftp-bench-1 failed: connect to <redacted-ip> refused",
        ),
        (
            "folder /home/alice/aeroftp-bench left; the server named /home/bob/x and https://host.example/home/alice/aeroftp-bench/x",
            "folder /home/alice/aeroftp-bench left; the server named /home/<redacted>/x and <redacted-url>",
        ),
        (
            "the server named /srv/home/alice/aeroftp-bench/y",
            "the server named /srv/home/<redacted>/aeroftp-bench/y",
        ),
    ] {
        assert_eq!(benchmark_redact_report_text(text, &paths), expected);
    }
    assert_eq!(
        benchmark_redact_report_text("connect to 192.0.2.7 refused", &paths),
        "connect to <redacted-ip> refused"
    );
}

#[test]
fn benchmark_redact_text_keeps_user_paths_and_plain_text() {
    // A note names the folder the user configured: it is the remedy, and stays.
    let note = "EncryptedRemotePath/aeroftp-bench/04169503-dcb2-43fd-9b65-cbe8d924a41a was deleted and stays in the provider's trash: empty it from Koofr";
    assert_eq!(benchmark_redact_text(note), note);
    // Quotes, backslashes and non-ASCII come back as they went in.
    let plain = "could not create 'a\\b \"c\"' (Ünïcode): Path not found";
    assert_eq!(benchmark_redact_text(plain), plain);
    // A Windows user folder is redacted in plain text too, not only in JSON.
    let win = r"cannot read C:\Users\Synth Person\AppData\x.bin";
    assert!(!benchmark_redact_text(win).contains("Synth Person"));
}

/// A URL whose host is an address, or whose path carries a token, went
/// partly in clear: the address or token placeholder stopped the URL match at
/// its `<` and the path, id and signed query stayed (#368, Onda review).
/// A URL in single quotes loses the URL, not the quotes nor the text after
/// them; plain quoted words are left as they are.
#[test]
fn benchmark_redaction_keeps_the_quotes_around_a_url() {
    assert_eq!(
        benchmark_redact_text(
            "GET 'https://example.test/a?sig=SYNTH77' failed, scope 'files.read'"
        ),
        "GET '<redacted-url>' failed, scope 'files.read'"
    );
}

#[test]
fn benchmark_redaction_takes_urls_whole_whatever_they_carry() {
    let urls = [
        "https://192.0.2.1/FILE42?sig=SYNTH77",
        "https://example.test/192.0.2.1/FILE42?sig=SYNTH77",
        "https://[2001:db8::1]:8443/FILE42?sig=SYNTH77",
        "https://example.test/ghp_abcdefghijklmnopqrstuvwxyz0123456789/FILE42?sig=SYNTH77",
        "https://example.test/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SYNTHSIG/FILE42?sig=SYNTH77",
        "webdavs://user@example.test/FILE42?sig=SYNTH77",
        // An apostrophe is valid in a path; the signed query after it went
        // in clear (CodeRabbit CLI on #1745).
        "https://example.test/it's/FILE42?sig=SYNTH77",
        "'https://example.test/it's/FILE42?sig=SYNTH77'",
        "'https://example.test/it's/FILE42?sig=SYNTH77",
    ];
    for url in urls {
        let text = format!("upload failed: error sending request for url ({url}): closed");
        // Plain text, as the console gets it.
        let out = benchmark_redact_text(&text);
        for fragment in [
            "FILE42",
            "SYNTH77",
            "192.0.2.1",
            "2001:db8",
            "ghp_",
            "SYNTHSIG",
        ] {
            assert!(!out.contains(fragment), "{fragment} survived in {out}");
        }
        assert!(out.contains("<redacted-url>"), "{out}");
        // A JSON report, serialized, redacted, swept and parsed back.
        let json = sanitized_report_json(&serde_json::json!({ "errors": [text] }))
            .expect("the redacted report passes the sweep");
        let back: serde_json::Value = serde_json::from_str(&json).expect("still JSON");
        let error = back["errors"][0].as_str().unwrap();
        for fragment in [
            "FILE42",
            "SYNTH77",
            "192.0.2.1",
            "2001:db8",
            "ghp_",
            "SYNTHSIG",
        ] {
            assert!(!error.contains(fragment), "{fragment} survived in {error}");
        }
    }
}

/// CodeRabbit on #1745: a URL right after a newline or a tab goes whole and
/// the separator stays, in the text output and in the report, which stays
/// valid JSON. Redacted over the encoded text, the URL match took the `n` of
/// `\n` and left a lone backslash before the placeholder.
#[test]
fn a_url_after_a_newline_or_a_tab_is_redacted_whole_in_valid_json() {
    let text = "failed:\nhttps://host.example/x?sig=SYNTHSIG1\tsftp://u@host.example/y end";
    let expected = "failed:\n<redacted-url>\t<redacted-url> end";
    assert_eq!(benchmark_redact_text(text), expected);

    let report = serde_json::json!({ "error": text, "notes": [text] });
    let serialized = sanitized_report_json_scrubbing(&report, &[]).expect("report");
    let parsed: serde_json::Value = serde_json::from_str(&serialized).expect("valid JSON");
    assert_eq!(parsed["error"], expected);
    assert_eq!(parsed["notes"][0], expected);
    assert!(!serialized.contains("SYNTHSIG1"), "{serialized}");
}

/// CodeRabbit on #1745: the URL pattern never runs over an encoded string,
/// where it took the letter of an escape as a scheme: `x\nh://host` was
/// matched as `nh://host` and `\n://host` could lose its `n`, leaving a lone
/// backslash and an invalid report. A URL after an escape still goes whole,
/// a URL outside any string (a text that is not JSON) too, and the sweep,
/// which reads decoded strings, still refuses one left in a string.
#[test]
fn the_url_pattern_never_takes_the_letter_of_an_escape() {
    for (text, expected) in [
        ("x\nh://host", "x\nh://host"),
        ("\n://host", "\n://host"),
        ("x\nab://host/p?sig=SYNTHSIG2", "x\n<redacted-url>"),
    ] {
        let report = serde_json::json!({ "error": text });
        let serialized = sanitized_report_json_scrubbing(&report, &[]).expect("report");
        let parsed: serde_json::Value = serde_json::from_str(&serialized).expect("valid JSON");
        assert_eq!(parsed["error"], expected, "{serialized}");
        assert!(!serialized.contains("SYNTHSIG2"), "{serialized}");
    }
    assert_eq!(
        benchmark_sanitize("plain text https://host.example/x end".to_string()),
        "plain text <redacted-url> end"
    );
    assert!(benchmark_sanitization_sweep(r#"{"e":"x\nab://host/p"}"#).is_err());
    assert!(benchmark_sanitization_sweep(r#"{"e":"x\nh://host"}"#).is_ok());
}

/// Every sanitization pattern reads decoded strings, never encoded ones
/// (the class of the URL finding, seen reviewing it): after `\n` or `\t` an
/// IPv4 address and a Dropbox app id were not redacted nor swept, an email
/// lost the escape letter to the placeholder (invalid JSON), and a Windows
/// user folder is matched in its decoded form.
#[test]
fn no_sanitization_pattern_takes_or_misses_text_after_an_escape() {
    let text =
        "a\n192.0.2.7 b\tuser@example.com c\napp (ID: 1234567) d\nC:\\Users\\Synth Person\\x";
    let report = serde_json::json!({ "error": text, "notes": [text] });
    let serialized = sanitized_report_json_scrubbing(&report, &[]).expect("report");
    let parsed: serde_json::Value = serde_json::from_str(&serialized).expect("valid JSON");
    let expected = "a\n<redacted-ip> b\t<redacted>@<redacted> c\napp (ID: <redacted>) d\nC:\\Users\\<redacted>\\x";
    assert_eq!(parsed["error"], expected, "{serialized}");
    assert_eq!(parsed["notes"][0], expected, "{serialized}");
    assert_eq!(benchmark_redact_text(text), expected);
    for leaked in [
        r#"{"e":"a\n192.0.2.7"}"#,
        r#"{"e":"c\napp (ID: 1234567)"}"#,
        r#"{"e":"b\tuser@example.com"}"#,
    ] {
        assert!(benchmark_sanitization_sweep(leaked).is_err(), "{leaked}");
    }
}
