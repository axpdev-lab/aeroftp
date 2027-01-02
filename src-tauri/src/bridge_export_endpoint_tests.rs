// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Cross-exporter tests for the address every profile-bridge exporter writes.
//!
//! The profiles below have the three shapes a saved profile really takes, and
//! that each exporter used to misread by treating `host` as a bare host name:
//! a MinIO profile whose `host` is empty and whose endpoint lives in
//! `options.endpoint`, a Cloudflare R2 profile whose `host` is a full URL, and
//! a WebDAV profile whose `host` is a URL with a path. The FTP profiles store
//! their TLS mode as `options.tlsMode`, the key the GUI writes. Each test
//! reads the file an exporter wrote and checks the address a tool would dial.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

use crate::bridge_shared::{resolve_export_endpoint, BridgeExportOutcome};

fn minio() -> Value {
    json!({
        "id": "srv-minio", "name": "lab minio", "host": "", "port": 443, "username": "AKLAB",
        "protocol": "s3", "providerId": "minio", "initialPath": "/",
        "options": { "endpoint": "https://s3.lab.example.com", "bucket": "tests", "region": "us-east-1" }
    })
}

fn r2() -> Value {
    json!({
        "id": "srv-r2", "name": "r2", "host": "https://acct.r2.cloudflarestorage.com/", "port": 443,
        "username": "AKR2", "protocol": "s3", "providerId": "cloudflare-r2",
        "options": { "bucket": "media", "region": "auto" }
    })
}

fn webdav() -> Value {
    json!({
        "id": "srv-dav", "name": "cloud dav", "host": "https://dav.example.com/remote.php/dav/files/u/",
        "port": 443, "username": "u", "protocol": "webdav", "initialPath": "/"
    })
}

fn ftp(name: &str, protocol: &str, port: u32, tls_mode: Option<&str>) -> Value {
    let mut v = json!({
        "id": format!("srv-{name}"), "name": name, "host": "ftp.example.com", "port": port, "username": "ftpuser",
        "protocol": protocol
    });
    if let Some(m) = tls_mode {
        v["options"] = json!({ "tlsMode": m });
    }
    v
}

fn typed<T: serde::de::DeserializeOwned>(profiles: &[Value]) -> Vec<T> {
    profiles
        .iter()
        .map(|p| serde_json::from_value(p.clone()).expect("export server shape"))
        .collect()
}

/// One password per profile, keyed by id as both export surfaces key it.
fn passwords(profiles: &[Value]) -> HashMap<String, String> {
    profiles
        .iter()
        .map(|p| (p["id"].as_str().unwrap().to_string(), "pw".to_string()))
        .collect()
}

fn tmp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "aeroftp-bridge-ep-{}-{name}",
        crate::bridge_shared::uuid_v4()
    ))
}

fn read(p: &PathBuf) -> String {
    let s = std::fs::read_to_string(p).expect("exported file");
    std::fs::remove_file(p).ok();
    s
}

fn no_skips(o: &BridgeExportOutcome) {
    assert!(o.skipped.is_empty(), "unexpected skips: {:?}", o.skipped);
}

// ---------------------------------------------------------------- resolver

#[test]
fn resolver_reads_the_endpoint_where_each_profile_keeps_it() {
    let ep = |v: Value| {
        resolve_export_endpoint(
            v["protocol"].as_str().unwrap(),
            v["host"].as_str().unwrap(),
            v["port"].as_u64().unwrap() as u32,
            v["username"].as_str().unwrap(),
            v.get("options"),
            v.get("providerId").and_then(|p| p.as_str()),
        )
        .expect("resolves")
        .expect("has an endpoint")
    };

    let m = ep(minio());
    assert_eq!(
        (m.scheme, m.host.as_str(), m.port),
        ("https", "s3.lab.example.com", None)
    );
    assert!(m.s3_path_style, "MinIO answers only path-style");

    let r = ep(r2());
    assert_eq!(r.host, "acct.r2.cloudflarestorage.com");
    assert_eq!(r.path, "");

    let d = ep(webdav());
    assert_eq!(d.url(), "https://dav.example.com/remote.php/dav/files/u");

    // A cleartext MinIO on 9000 keeps scheme and port.
    let mut plain = minio();
    plain["options"]["endpoint"] = json!("http://nas.local:9000");
    let p = ep(plain);
    assert_eq!(p.base_url(), "http://nas.local:9000");

    // AWS: no endpoint of its own.
    let aws = resolve_export_endpoint(
        "s3",
        "",
        443,
        "AK",
        Some(&json!({"bucket": "b"})),
        Some("amazon-s3"),
    )
    .expect("resolves");
    assert!(aws.is_none());
}

// ---------------------------------------------------------------- cyberduck

#[test]
fn cyberduck_bookmarks_carry_a_bare_host_and_path_style() {
    let profiles = [minio(), r2(), webdav()];
    let dir = tmp("duck");
    let out = crate::cyberduck_import::export_cyberduck(&typed(&profiles), &HashMap::new(), &dir)
        .expect("export");
    no_skips(&out);
    assert_eq!(out.exported, 3);

    let minio_duck = read(&dir.join("lab-minio.duck"));
    assert!(
        minio_duck.contains("<string>s3.lab.example.com</string>"),
        "{minio_duck}"
    );
    assert!(
        minio_duck.contains("<key>s3.bucket.virtualhost.disable</key>"),
        "{minio_duck}"
    );

    let r2_duck = read(&dir.join("r2.duck"));
    assert!(
        r2_duck.contains("<string>acct.r2.cloudflarestorage.com</string>"),
        "{r2_duck}"
    );
    assert!(!r2_duck.contains("https://"), "{r2_duck}");

    let dav_duck = read(&dir.join("cloud-dav.duck"));
    assert!(
        dav_duck.contains("<string>dav.example.com</string>"),
        "{dav_duck}"
    );
    assert!(
        dav_duck.contains("<string>/remote.php/dav/files/u/</string>"),
        "{dav_duck}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn cyberduck_round_trip_keeps_port_and_path_style() {
    let mut p = minio();
    p["options"]["endpoint"] = json!("https://s3.lab.example.com:8443");
    let dir = tmp("duck-rt");
    crate::cyberduck_import::export_cyberduck(&typed(&[p]), &HashMap::new(), &dir).expect("export");
    let back = crate::cyberduck_import::import_cyberduck(&dir).expect("import");
    std::fs::remove_dir_all(&dir).ok();
    let s = &back.servers[0];
    assert_eq!(s.host, "s3.lab.example.com");
    assert_eq!(s.port, 8443);
    assert_eq!(s.options.as_ref().unwrap()["pathStyle"], json!(true));
}

// ---------------------------------------------------------------- mc

#[test]
fn mc_alias_url_is_one_scheme_and_the_real_endpoint() {
    let profiles = [minio(), r2()];
    let f = tmp("mc.json");
    let out =
        crate::mc_import::export_mc(&typed(&profiles), &passwords(&profiles), &f).expect("export");
    no_skips(&out);
    let doc: Value = serde_json::from_str(&read(&f)).unwrap();
    assert_eq!(
        doc["aliases"]["lab minio"]["url"],
        "https://s3.lab.example.com"
    );
    assert_eq!(doc["aliases"]["lab minio"]["path"], "on");
    assert_eq!(
        doc["aliases"]["r2"]["url"],
        "https://acct.r2.cloudflarestorage.com"
    );
}

// ---------------------------------------------------------------- aws

#[test]
fn aws_config_has_the_minio_endpoint_and_path_addressing() {
    let _env = crate::test_env::lock();
    let profiles = [minio()];
    let dir = tmp("aws");
    std::fs::create_dir_all(&dir).unwrap();
    let cred = dir.join("credentials");
    crate::aws_credentials_import::export_aws_credentials(
        &typed(&profiles),
        &passwords(&profiles),
        &cred,
    )
    .expect("export");
    let config = read(&dir.join("config"));
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        config.contains("endpoint_url = https://s3.lab.example.com\n"),
        "{config}"
    );
    assert!(config.contains("addressing_style = path"), "{config}");
}

// ---------------------------------------------------------------- s3cmd

#[test]
fn s3cmd_host_base_is_bare_and_other_profiles_are_reported() {
    let profiles = [minio(), r2()];
    let f = tmp("s3cfg");
    let out = crate::s3cmd_import::export_s3cmd(&typed(&profiles), &passwords(&profiles), &f)
        .expect("export");
    let body = read(&f);
    assert!(body.contains("host_base = s3.lab.example.com\n"), "{body}");
    assert!(
        body.contains("host_bucket = s3.lab.example.com\n"),
        "{body}"
    );
    assert_eq!(out.exported, 1);
    assert_eq!(out.skipped.len(), 1);
    assert_eq!(out.skipped[0].name, "r2");
}

// ---------------------------------------------------------------- kopia

#[test]
fn kopia_endpoint_has_no_scheme_and_webdav_keeps_its_path() {
    let f = tmp("kopia-s3");
    let out = crate::kopia_import::export_kopia(&typed(&[r2(), minio()]), &HashMap::new(), &f)
        .expect("export");
    let doc: Value = serde_json::from_str(&read(&f)).unwrap();
    assert_eq!(
        doc["storage"]["config"]["endpoint"],
        "acct.r2.cloudflarestorage.com"
    );
    assert_eq!(
        out.skipped.len(),
        1,
        "the second profile must be reported, not dropped"
    );

    let f = tmp("kopia-dav");
    crate::kopia_import::export_kopia(&typed(&[webdav()]), &HashMap::new(), &f).expect("export");
    let doc: Value = serde_json::from_str(&read(&f)).unwrap();
    assert_eq!(
        doc["storage"]["config"]["url"],
        "https://dav.example.com/remote.php/dav/files/u"
    );
}

// ---------------------------------------------------------------- duplicacy

#[test]
fn duplicacy_storage_urls_are_duplicacy_forms() {
    let profiles = [minio(), r2(), webdav()];
    let f = tmp("duplicacy");
    let out =
        crate::duplicacy_import::export_duplicacy(&typed(&profiles), &passwords(&profiles), &f)
            .expect("export");
    no_skips(&out);
    let doc: Vec<Value> = serde_json::from_str(&read(&f)).unwrap();
    let storage: Vec<&str> = doc.iter().map(|e| e["storage"].as_str().unwrap()).collect();
    assert_eq!(storage[0], "minios://us-east-1@s3.lab.example.com/tests");
    // The R2 preset connects path-style, so Duplicacy gets its path-style form.
    assert_eq!(
        storage[1],
        "minios://auto@acct.r2.cloudflarestorage.com/media"
    );
    assert_eq!(
        storage[2],
        "webdav://u@dav.example.com/remote.php/dav/files/u"
    );
    let names: Vec<&str> = doc.iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names[0], "default");
    assert_eq!(
        names.iter().collect::<std::collections::HashSet<_>>().len(),
        3,
        "{names:?}"
    );
}

#[test]
fn duplicacy_import_reads_region_scheme_and_webdav_path() {
    let fixture = r#"[
      { "name":"a", "id":"x", "repository":"", "encrypted":true,
        "storage":"minio://us-east-1@nas.local:9000/tests/sub", "keys":{ "s3_id":"A", "s3_secret":"S" } },
      { "name":"b", "id":"y", "repository":"", "encrypted":true,
        "storage":"webdav-http://u@nas.local:8080/dav/backup", "keys":{ "password":"p" } }
    ]"#;
    let f = tmp("dup-in");
    std::fs::write(&f, fixture).unwrap();
    let r = crate::duplicacy_import::import_duplicacy_with_env(&f, &|_| None).expect("import");
    std::fs::remove_file(&f).ok();
    let s3 = &r.servers[0];
    assert_eq!(s3.host, "nas.local:9000");
    let o = s3.options.as_ref().unwrap();
    assert_eq!(o["endpoint"], "http://nas.local:9000");
    assert_eq!(o["pathStyle"], true);
    assert_eq!(o["region"], "us-east-1");
    assert_eq!(o["bucket"], "tests");
    let dav = &r.servers[1];
    assert_eq!(dav.host, "http://nas.local:8080/dav/backup");
    assert_eq!(dav.username, "u");
}

// ---------------------------------------------------------------- restic

#[test]
fn restic_s3_repository_uses_the_endpoint_and_webdav_is_refused() {
    let f = tmp("restic");
    let out = crate::restic_import::export_restic(
        &typed(&[webdav(), minio(), r2()]),
        &passwords(&[minio()]),
        &f,
    )
    .expect("export");
    let body = read(&f);
    assert!(
        body.contains("RESTIC_REPOSITORY='s3:https://s3.lab.example.com/tests'"),
        "{body}"
    );
    assert_eq!(out.exported, 1);
    let reasons: Vec<&str> = out.skipped.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(reasons, ["cloud dav", "r2"]);
    assert!(out.skipped[0].reason.contains("no WebDAV backend"));
}

// ---------------------------------------------------------------- lftp

#[test]
fn lftp_webdav_url_is_not_nested_and_ftps_follows_the_tls_mode() {
    let profiles = [
        webdav(),
        ftp("implicit", "ftps", 990, Some("implicit")),
        ftp("explicit", "ftps", 21, Some("explicit")),
    ];
    let f = tmp("lftp");
    let out = crate::lftp_import::export_lftp(&typed(&profiles), &passwords(&profiles), &f)
        .expect("export");
    no_skips(&out);
    let body = read(&f);
    assert!(
        body.contains("cloud_dav https://u:pw@dav.example.com/remote.php/dav/files/u/\n"),
        "{body}"
    );
    assert!(
        body.contains("implicit ftps://ftpuser:pw@ftp.example.com\n"),
        "{body}"
    );
    // lftp's ftps:// is implicit TLS: an explicit-TLS server is an ftp:// entry.
    assert!(
        body.contains("explicit ftp://ftpuser:pw@ftp.example.com\n"),
        "{body}"
    );
}

// ---------------------------------------------------------------- FTP TLS mode

#[test]
fn winscp_and_filezilla_read_the_tls_mode_the_gui_stores() {
    let profiles = [
        ftp("implicit", "ftps", 990, Some("implicit")),
        ftp("gui-explicit", "ftp", 21, Some("explicit")),
        ftp("ftps-default", "ftps", 990, None),
    ];

    let f = tmp("winscp.ini");
    crate::winscp_import::export_winscp(&typed(&profiles), &HashMap::new(), &f).expect("export");
    let ini = read(&f);
    let ftps_of = |session: &str| {
        let i = ini.find(&format!("[Sessions\\{session}]")).expect(session);
        let tail = &ini[i..];
        let line = tail.lines().find(|l| l.starts_with("Ftps=")).unwrap();
        line.trim_start_matches("Ftps=").to_string()
    };
    assert_eq!(ftps_of("implicit"), "1");
    // An FTP profile the GUI connects with explicit TLS must not become cleartext.
    assert_eq!(ftps_of("gui-explicit"), "3");
    // Same default as the connection: an ftps profile without a mode is implicit.
    assert_eq!(ftps_of("ftps-default"), "1");

    let f = tmp("sitemanager.xml");
    crate::filezilla_import::export_filezilla(&typed(&profiles), &HashMap::new(), &f)
        .expect("export");
    let xml = read(&f);
    let protos: Vec<&str> = xml
        .lines()
        .filter_map(|l| l.trim().strip_prefix("<Protocol>"))
        .map(|l| l.trim_end_matches("</Protocol>"))
        .collect();
    assert_eq!(protos, ["3", "4", "3"]);
}

#[test]
fn mobaxterm_refuses_ftps_instead_of_writing_a_plain_ftp_bookmark() {
    let profiles = [
        ftp("secure", "ftps", 21, Some("explicit")),
        ftp("gui-explicit", "ftp", 21, Some("explicit")),
        ftp("plain", "ftp", 21, Some("none")),
    ];
    let f = tmp("moba.ini");
    let out = crate::mobaxterm_import::export_mobaxterm(&typed(&profiles), &HashMap::new(), &f)
        .expect("export");
    let ini = read(&f);
    assert_eq!(out.exported, 1);
    let skipped: Vec<&str> = out.skipped.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(skipped, ["secure", "gui-explicit"]);
    assert!(!ini.contains("secure="), "{ini}");
}

#[test]
fn dreamweaver_reports_the_sites_it_had_no_room_for() {
    let profiles = [webdav(), ftp("plain", "ftp", 21, None)];
    let f = tmp("site.ste");
    let out =
        crate::dreamweaver_import::export_dreamweaver(&typed(&profiles), &passwords(&profiles), &f)
            .expect("export");
    let xml = read(&f);
    assert!(
        xml.contains("host=\"https://dav.example.com/remote.php/dav/files/u\""),
        "{xml}"
    );
    assert_eq!(out.skipped.len(), 1);
    assert_eq!(out.skipped[0].name, "plain");
}

#[test]
fn cyberduck_ftp_protocol_follows_the_tls_mode() {
    let profiles = [
        ftp("gui-explicit", "ftp", 21, Some("explicit")),
        ftp("implicit", "ftps", 990, Some("implicit")),
        ftp("plain", "ftp", 21, Some("none")),
    ];
    let dir = tmp("duck-ftp");
    let out = crate::cyberduck_import::export_cyberduck(&typed(&profiles), &HashMap::new(), &dir)
        .expect("export");
    assert_eq!(out.exported, 2);
    assert_eq!(out.skipped.len(), 1);
    assert_eq!(out.skipped[0].name, "implicit");
    let explicit = read(&dir.join("gui-explicit.duck"));
    assert!(explicit.contains("<string>ftps</string>"), "{explicit}");
    let plain = read(&dir.join("plain.duck"));
    assert!(plain.contains("<string>ftp</string>"), "{plain}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dreamweaver_marks_an_ftp_profile_with_tls_as_ssl() {
    let profiles = [ftp("gui-explicit", "ftp", 21, Some("explicit"))];
    let f = tmp("tls.ste");
    crate::dreamweaver_import::export_dreamweaver(&typed(&profiles), &passwords(&profiles), &f)
        .expect("export");
    let xml = read(&f);
    assert!(xml.contains("useSSL=\"TRUE\""), "{xml}");
}

#[test]
fn cyberduck_ftps_bookmark_imports_as_explicit_tls() {
    let dir = tmp("duck-ftps-in");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("f.duck"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Protocol</key><string>ftps</string>
<key>Nickname</key><string>f</string>
<key>Hostname</key><string>ftp.example.com</string>
<key>Username</key><string>u</string>
</dict></plist>"#,
    )
    .unwrap();
    let r = crate::cyberduck_import::import_cyberduck(&dir).expect("import");
    std::fs::remove_dir_all(&dir).ok();
    let s = &r.servers[0];
    // Cyberduck's `ftps` is explicit AUTH TLS on 21, not AeroFTP's implicit default.
    assert_eq!(s.port, 21);
    assert_eq!(s.options.as_ref().unwrap()["tlsMode"], "explicit");
}

#[test]
fn legacy_ftps_mode_key_reaches_the_connection() {
    let mut extra = HashMap::new();
    crate::profile_loader::apply_profile_options(
        &mut extra,
        &json!({ "options": { "ftpsMode": "explicit" } }),
    );
    assert_eq!(extra.get("tls_mode").map(String::as_str), Some("explicit"));
}

#[test]
fn importers_leave_aws_without_an_explicit_endpoint() {
    // An explicit endpoint turns path-style on in the S3 connection; AWS
    // refuses path-style for newer buckets, so an AWS alias must not get one.
    let f = tmp("mc-aws.json");
    std::fs::write(
        &f,
        r#"{"version":"10","aliases":{"s3":{"url":"https://s3.amazonaws.com","accessKey":"A","secretKey":"S","api":"S3v4","path":"auto"},
            "nas":{"url":"http://nas.local:8080","accessKey":"A","secretKey":"S","api":"S3v4","path":"on"}}}"#,
    )
    .unwrap();
    let r = crate::mc_import::import_mc(&f).expect("import");
    std::fs::remove_file(&f).ok();
    let by = |n: &str| {
        r.servers
            .iter()
            .find(|s| s.name == n)
            .unwrap()
            .options
            .clone()
            .unwrap()
    };
    assert!(by("s3").get("endpoint").is_none());
    assert_eq!(by("nas")["endpoint"], "http://nas.local:8080");
    assert_eq!(by("nas")["pathStyle"], true);
}

#[test]
fn kopia_and_duplicacy_imports_leave_aws_implicit() {
    let f = tmp("kopia-aws");
    std::fs::write(
        &f,
        r#"{"storage":{"type":"s3","config":{"bucket":"b","endpoint":"s3.amazonaws.com","accessKeyID":"A","secretAccessKey":"S"}}}"#,
    )
    .unwrap();
    let r = crate::kopia_import::import_kopia(&f).expect("import");
    std::fs::remove_file(&f).ok();
    assert!(r.servers[0]
        .options
        .as_ref()
        .unwrap()
        .get("endpoint")
        .is_none());

    let f = tmp("dup-aws");
    std::fs::write(
        &f,
        r#"[{"name":"a","id":"x","repository":"","encrypted":true,"storage":"s3://us-east-1@s3.amazonaws.com/b","keys":{"s3_id":"A","s3_secret":"S"}}]"#,
    )
    .unwrap();
    let r = crate::duplicacy_import::import_duplicacy_with_env(&f, &|_| None).expect("import");
    std::fs::remove_file(&f).ok();
    assert!(r.servers[0]
        .options
        .as_ref()
        .unwrap()
        .get("endpoint")
        .is_none());
}

#[test]
fn tls_mode_wins_over_a_stale_ftps_mode_in_any_order() {
    use crate::profile_loader::insert_profile_option;
    // Both iteration orders a serde_json map can produce.
    for order in [["tlsMode", "ftpsMode"], ["ftpsMode", "tlsMode"]] {
        let mut extra = HashMap::new();
        for key in order {
            let value = if key == "tlsMode" {
                "implicit"
            } else {
                "explicit"
            };
            insert_profile_option(&mut extra, key, &json!(value));
        }
        assert_eq!(
            extra.get("tls_mode").map(String::as_str),
            Some("implicit"),
            "order {order:?}"
        );
    }
    // And through the loader every connect path uses.
    let mut extra = HashMap::new();
    crate::profile_loader::apply_profile_options(
        &mut extra,
        &json!({ "options": { "ftpsMode": "explicit", "tlsMode": "implicit" } }),
    );
    assert_eq!(extra.get("tls_mode").map(String::as_str), Some("implicit"));
}

#[test]
fn kopia_webdav_url_keeps_the_start_folder() {
    let mut p = webdav();
    p["initialPath"] = json!("/backups/kopia");
    let f = tmp("kopia-dav-start");
    crate::kopia_import::export_kopia(&typed(&[p]), &HashMap::new(), &f).expect("export");
    let doc: Value = serde_json::from_str(&read(&f)).unwrap();
    assert_eq!(
        doc["storage"]["config"]["url"],
        "https://dav.example.com/remote.php/dav/files/u/backups/kopia"
    );
}

#[test]
fn duplicacy_path_style_is_a_boolean() {
    // `provider_connect` takes `path_style: Option<bool>`: the string "true"
    // would fail the GUI connection of the imported profile.
    let f = tmp("dup-ps");
    std::fs::write(
        &f,
        r#"[{"name":"a","id":"x","repository":"","encrypted":true,"storage":"minios://nas.example.com/b","keys":{"s3_id":"A","s3_secret":"S"}}]"#,
    )
    .unwrap();
    let r = crate::duplicacy_import::import_duplicacy_with_env(&f, &|_| None).expect("import");
    std::fs::remove_file(&f).ok();
    assert_eq!(
        r.servers[0].options.as_ref().unwrap()["pathStyle"],
        json!(true)
    );
}

#[test]
fn rclone_ftp_tls_mode_survives_a_round_trip() {
    // rclone -> AeroFTP -> rclone: an explicit-TLS remote must not come back
    // implicit (an `ftps` profile without a mode is implicit).
    let conf = "[exp]\ntype = ftp\nhost = ftp.example.com\nuser = u\nexplicit_tls = true\n\n\
                [imp]\ntype = ftp\nhost = ftp.example.com\nuser = u\ntls = true\n";
    let f = tmp("rclone-in.conf");
    std::fs::write(&f, conf).unwrap();
    let r = crate::rclone_import::import_rclone(&f).expect("import");
    std::fs::remove_file(&f).ok();
    let by = |n: &str| r.servers.iter().find(|s| s.name == n).unwrap();
    assert_eq!(by("exp").options.as_ref().unwrap()["tlsMode"], "explicit");
    assert_eq!(by("exp").port, 21);
    assert_eq!(by("imp").options.as_ref().unwrap()["tlsMode"], "implicit");
    assert_eq!(by("imp").port, 990);

    let back: Vec<crate::rclone_import::RcloneExportServer> = r
        .servers
        .iter()
        .map(|s| crate::rclone_import::RcloneExportServer {
            id: s.id.clone(),
            name: s.name.clone(),
            host: s.host.clone(),
            port: s.port,
            username: s.username.clone(),
            protocol: s.protocol.clone(),
            options: s.options.clone(),
            provider_id: s.provider_id.clone(),
        })
        .collect();
    let out = tmp("rclone-out.conf");
    crate::rclone_import::export_rclone(&back, &HashMap::new(), &out).expect("export");
    let text = read(&out);
    let section = |n: &str| {
        let start = text.find(&format!("[{n}]")).expect(n);
        let rest = &text[start + 1..];
        let end = rest
            .find("\n[")
            .map(|e| start + 1 + e)
            .unwrap_or(text.len());
        text[start..end].to_string()
    };
    assert!(section("exp").contains("explicit_tls = true"), "{text}");
    assert!(!section("exp").contains("\ntls = true"), "{text}");
    assert!(section("imp").contains("\ntls = true"), "{text}");
}

/// An export with nothing to write leaves the destination as it was: the
/// exporters wrote a file holding only the format's header, which replaced
/// one the user already had (a `WinSCP.ini`, an `~/.ssh/config` with hosts of
/// its own) while the export reported nothing exported. Each exporter runs
/// with no profile against a file that is already there. PuTTY writes the
/// Windows registry, adds sessions only, and is left out.
#[test]
fn an_export_with_nothing_to_write_leaves_the_destination_as_it_was() {
    use crate::*;
    const MINE: &[u8] = b"the user's own file\n";
    macro_rules! keeps {
        ($f:path, $ty:ty, $file:expr) => {{
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join($file);
            std::fs::write(&dest, MINE).unwrap();
            // The AWS export writes `config` next to `credentials`.
            let sibling = dir.path().join("config");
            if $file != "config" {
                std::fs::write(&sibling, MINE).unwrap();
            }
            let none: Vec<$ty> = Vec::new();
            // Kopia, Dreamweaver and restic refuse an empty export with an
            // error; the others report nothing exported. Neither may write.
            let _ = $f(&none, &HashMap::new(), &dest);
            assert_eq!(std::fs::read(&dest).unwrap(), MINE, "{}", stringify!($f));
            assert_eq!(std::fs::read(&sibling).unwrap(), MINE, "{}", stringify!($f));
        }};
    }
    keeps!(
        aws_credentials_import::export_aws_credentials,
        aws_credentials_import::AwsExportServer,
        "credentials"
    );
    keeps!(
        ssh_config_import::export_ssh_config,
        ssh_config_import::SshExportServer,
        "ssh_config"
    );
    keeps!(
        mc_import::export_mc,
        mc_import::McExportServer,
        "config.json"
    );
    keeps!(
        s3cmd_import::export_s3cmd,
        s3cmd_import::S3cmdExportServer,
        ".s3cfg"
    );
    keeps!(
        lftp_import::export_lftp,
        lftp_import::LftpExportServer,
        "bookmarks.rc"
    );
    keeps!(
        mobaxterm_import::export_mobaxterm,
        mobaxterm_import::MobaxtermExportServer,
        "MobaXterm.ini"
    );
    keeps!(
        dreamweaver_import::export_dreamweaver,
        dreamweaver_import::DreamweaverExportServer,
        "site.ste"
    );
    keeps!(
        kopia_import::export_kopia,
        kopia_import::KopiaExportServer,
        "repository.config"
    );
    keeps!(
        duplicacy_import::export_duplicacy,
        duplicacy_import::DuplicacyExportServer,
        "preferences"
    );
    keeps!(
        restic_import::export_restic,
        restic_import::ResticExportServer,
        "restic.sh"
    );
    keeps!(
        rclone_import::export_rclone,
        rclone_import::RcloneExportServer,
        "rclone.conf"
    );
    keeps!(
        winscp_import::export_winscp,
        winscp_import::WinScpExportServer,
        "WinSCP.ini"
    );
    keeps!(
        filezilla_import::export_filezilla,
        filezilla_import::FileZillaExportServer,
        "sitemanager.xml"
    );

    // Cyberduck writes one file per bookmark into a folder, and created the
    // folder before it knew whether any bookmark would go in it.
    let dir = tempfile::tempdir().unwrap();
    let bookmarks = dir.path().join("Bookmarks");
    let none: Vec<cyberduck_import::CyberduckExportServer> = Vec::new();
    let outcome = cyberduck_import::export_cyberduck(&none, &HashMap::new(), &bookmarks).unwrap();
    assert_eq!(outcome.exported, 0);
    assert!(!bookmarks.exists());
}

/// The same when the exporter itself refuses every profile it is handed,
/// the case a protocol filter in front of it cannot catch: a host whose line
/// break would add a line of its own.
#[test]
fn an_export_that_refuses_every_profile_leaves_the_destination_as_it_was() {
    use crate::*;
    const MINE: &[u8] = b"the user's own file\n";
    let hostile = json!([{
        "id": "id-1", "name": "Lab", "host": "lab.example.com\nProxyCommand x",
        "port": 22, "username": "u", "protocol": "sftp",
    }]);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("WinSCP.ini");
    std::fs::write(&dest, MINE).unwrap();
    let servers: Vec<winscp_import::WinScpExportServer> =
        serde_json::from_value(hostile.clone()).unwrap();
    let outcome = winscp_import::export_winscp(&servers, &HashMap::new(), &dest).unwrap();
    assert_eq!((outcome.exported, outcome.skipped.len()), (0, 1));
    assert_eq!(std::fs::read(&dest).unwrap(), MINE);

    let dest = dir.path().join("ssh_config");
    std::fs::write(&dest, MINE).unwrap();
    let servers: Vec<ssh_config_import::SshExportServer> = serde_json::from_value(hostile).unwrap();
    let outcome = ssh_config_import::export_ssh_config(&servers, &HashMap::new(), &dest).unwrap();
    assert_eq!((outcome.exported, outcome.skipped.len()), (0, 1));
    assert_eq!(std::fs::read(&dest).unwrap(), MINE);
}

/// A service preset with no endpoint is a profile the connection refuses.
/// Written out, it became an AWS entry holding that service's keys, and the
/// single-repository formats picked it over the profiles after it. Every
/// exporter that writes S3 reports it instead.
#[test]
fn no_exporter_turns_a_service_preset_without_an_endpoint_into_an_aws_entry() {
    use crate::*;
    let _env = crate::test_env::lock();
    let bare = |provider: &str, host: &str| {
        json!({
            "id": "srv-bare", "name": "bare", "host": host, "port": 443, "username": "AKBARE",
            "protocol": "s3", "providerId": provider, "options": { "bucket": "tests", "region": "us-east-1" }
        })
    };
    let dir = tempfile::tempdir().unwrap();
    // Every exporter that gets it wrong is named, not only the first.
    let mut wrong: Vec<String> = Vec::new();

    macro_rules! refuses {
        ($export:path, $file:literal) => {
            for (n, (provider, host, field)) in [
                ("minio", "", "Endpoint"),
                ("neon-s3", "", "Endpoint"),
                ("minio", "s3.amazonaws.com", "Endpoint"),
                ("cloudflare-r2", "", "Account ID"),
                // Read as the connection reads it, spaces around the id aside.
                (" minio ", "", "Endpoint"),
            ]
            .into_iter()
            .enumerate()
            {
                let what = format!("{} {provider} {host:?}", stringify!($export));
                let profiles = [bare(provider, host)];
                let dest = dir.path().join(format!("{n}-{}", $file));
                let out = $export(&typed(&profiles), &passwords(&profiles), &dest).expect(&what);
                let reasons: Vec<&str> = out.skipped.iter().map(|s| s.reason.as_str()).collect();
                let refused = matches!(reasons.as_slice(), [reason]
                    if reason.contains("S3 endpoint required")
                        && reason.contains(&format!("the {field} field")));
                if out.exported != 0 || !refused || dest.is_file() {
                    wrong.push(format!("{what}: exported {}, {reasons:?}", out.exported));
                }
            }
        };
    }
    refuses!(
        aws_credentials_import::export_aws_credentials,
        "credentials"
    );
    refuses!(mc_import::export_mc, "config.json");
    refuses!(s3cmd_import::export_s3cmd, "s3cfg");
    refuses!(restic_import::export_restic, "restic.env");
    refuses!(kopia_import::export_kopia, "repository.config");
    refuses!(duplicacy_import::export_duplicacy, "preferences");
    refuses!(winscp_import::export_winscp, "WinSCP.ini");
    refuses!(filezilla_import::export_filezilla, "sitemanager.xml");
    refuses!(cyberduck_import::export_cyberduck, "Bookmarks");
    refuses!(rclone_import::export_rclone, "rclone.conf");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A 4.3.1 import saved Akamai profiles with `us-east-1` next to the endpoint
/// of another region. The profile signs with the endpoint's region, so that is
/// the one every format with a region of its own is given.
#[test]
fn every_exporter_writes_the_region_of_an_akamai_endpoint() {
    use crate::*;
    let _env = crate::test_env::lock();
    let profiles = [json!({
        "id": "srv-akamai", "name": "akamai", "host": "", "port": 443, "username": "AKAMAI",
        "protocol": "s3", "providerId": "linode-object-storage",
        "options": {
            "bucket": "tests", "region": "us-east-1",
            "endpoint": "https://de-fra-1.linodeobjects.com", "pathStyle": true
        }
    })];
    // Every exporter that gets it wrong is named, not only the first.
    let mut wrong: Vec<String> = Vec::new();
    macro_rules! writes {
        ($export:path, $file:literal, $written:literal, $region:literal) => {{
            let dir = tempfile::tempdir().unwrap();
            let out = $export(
                &typed(&profiles),
                &passwords(&profiles),
                &dir.path().join($file),
            )
            .unwrap();
            assert!(
                out.skipped.is_empty(),
                "unexpected skips: {:?}",
                out.skipped
            );
            let body = std::fs::read_to_string(dir.path().join($written)).unwrap();
            let squeezed: String = body.split_whitespace().collect();
            if !squeezed.contains($region) || body.contains("us-east-1") {
                wrong.push(format!("{}: {body}", stringify!($export)));
            }
        }};
    }
    writes!(
        rclone_import::export_rclone,
        "rclone.conf",
        "rclone.conf",
        "region=de-fra-1"
    );
    writes!(
        aws_credentials_import::export_aws_credentials,
        "credentials",
        "config",
        "region=de-fra-1"
    );
    writes!(
        cyberduck_import::export_cyberduck,
        "",
        "akamai.duck",
        "<key>Region</key><string>de-fra-1</string>"
    );
    writes!(
        s3cmd_import::export_s3cmd,
        "s3cfg",
        "s3cfg",
        "bucket_location=de-fra-1"
    );
    writes!(
        kopia_import::export_kopia,
        "repository.config",
        "repository.config",
        "\"region\":\"de-fra-1\""
    );
    writes!(
        duplicacy_import::export_duplicacy,
        "preferences",
        "preferences",
        "minios://de-fra-1@de-fra-1.linodeobjects.com/tests"
    );
    writes!(
        winscp_import::export_winscp,
        "WinSCP.ini",
        "WinSCP.ini",
        "S3DefaultRegion=de-fra-1"
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An S3 endpoint can have a path of its own (Dosya). The formats
/// that name only a host, or read the first path segment as the bucket, report
/// the profile: dropping the path sends its keys to another address. rclone and
/// the AWS config keep it.
#[test]
fn no_exporter_drops_the_path_of_an_s3_endpoint() {
    use crate::*;
    let _env = crate::test_env::lock();
    let profile = |provider: &str, options: serde_json::Value| {
        [json!({
            "id": "srv-path", "name": "path", "host": "", "port": 443, "username": "AKPATH",
            "protocol": "s3", "providerId": provider, "options": options
        })]
    };
    let cases = [
        (
            profile("dosya-s3", json!({ "bucket": "tests" })),
            "https://api.dosya.dev/s3",
        ),
        (
            profile(
                "custom-s3",
                json!({ "bucket": "tests", "endpoint": "https://s3.example.test/gateway/v1/" }),
            ),
            "https://s3.example.test/gateway/v1",
        ),
    ];
    // Every exporter that gets it wrong is named, not only the first.
    let mut wrong: Vec<String> = Vec::new();
    macro_rules! refuses {
        ($export:path, $file:literal) => {
            for (profiles, endpoint) in &cases {
                let dir = tempfile::tempdir().unwrap();
                let dest = dir.path().join($file);
                let out = $export(&typed(profiles), &passwords(profiles), &dest).unwrap();
                let reasons: Vec<&str> = out.skipped.iter().map(|s| s.reason.as_str()).collect();
                let refused =
                    matches!(reasons.as_slice(), [reason] if reason.contains("base path"));
                if out.exported != 0 || !refused {
                    wrong.push(format!(
                        "{} {endpoint}: exported {}, {reasons:?}",
                        stringify!($export),
                        out.exported
                    ));
                }
            }
        };
    }
    refuses!(mc_import::export_mc, "config.json");
    refuses!(s3cmd_import::export_s3cmd, "s3cfg");
    refuses!(restic_import::export_restic, "restic.env");
    refuses!(kopia_import::export_kopia, "repository.config");
    refuses!(duplicacy_import::export_duplicacy, "preferences");
    refuses!(winscp_import::export_winscp, "WinSCP.ini");
    refuses!(filezilla_import::export_filezilla, "sitemanager.xml");
    refuses!(cyberduck_import::export_cyberduck, "Bookmarks");
    macro_rules! keeps {
        ($export:path, $file:literal, $written:literal) => {
            for (profiles, endpoint) in &cases {
                let dir = tempfile::tempdir().unwrap();
                let dest = dir.path().join($file);
                $export(&typed(profiles), &passwords(profiles), &dest).unwrap();
                let body = std::fs::read_to_string(dir.path().join($written)).unwrap_or_default();
                if !body.contains(endpoint) {
                    wrong.push(format!("{} {endpoint}: {body}", stringify!($export)));
                }
            }
        };
    }
    keeps!(rclone_import::export_rclone, "rclone.conf", "rclone.conf");
    keeps!(
        aws_credentials_import::export_aws_credentials,
        "credentials",
        "config"
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The same profile without a path exports as before: a final `/` is no path.
#[test]
fn restic_and_duplicacy_still_export_an_s3_endpoint_without_a_path() {
    use crate::*;
    for endpoint in [
        "https://s3.example.test:9000",
        "https://s3.example.test:9000/",
    ] {
        let profiles = [json!({
            "id": "srv-plain", "name": "plain", "host": "", "port": 443, "username": "AKPLAIN",
            "protocol": "s3", "providerId": "custom-s3",
            "options": { "bucket": "tests", "endpoint": endpoint, "pathStyle": true }
        })];
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("restic.env");
        let out =
            restic_import::export_restic(&typed(&profiles), &passwords(&profiles), &dest).unwrap();
        no_skips(&out);
        let body = read(&dest);
        assert!(
            body.contains("s3:https://s3.example.test:9000/tests"),
            "{endpoint}: {body}"
        );
        let dest = dir.path().join("preferences");
        let out =
            duplicacy_import::export_duplicacy(&typed(&profiles), &passwords(&profiles), &dest)
                .unwrap();
        no_skips(&out);
        let body = read(&dest);
        assert!(
            body.contains("minios://s3.example.test:9000/tests"),
            "{endpoint}: {body}"
        );
    }
}

/// s3cmd sends its requests under the path of the host it connects to, so the
/// import keeps it: without it the profile sends the keys to another address.
/// For a bucket that is `host_bucket` when it names the bucket.
#[test]
fn s3cmd_import_keeps_the_path_the_requests_go_under() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s3cfg");
    for (host_base, host_bucket, use_https, endpoint) in [
        (
            "api.dosya.dev/s3",
            "api.dosya.dev/s3",
            "True",
            "https://api.dosya.dev/s3",
        ),
        ("api.dosya.dev/s3/", "", "True", "https://api.dosya.dev/s3"),
        (
            "s3.example.test/gateway",
            "%(bucket)s.s3.example.test",
            "True",
            "https://s3.example.test",
        ),
        (
            "s3.example.test",
            "%(bucket)s.s3.example.test/gateway/",
            "True",
            "https://s3.example.test/gateway",
        ),
        (
            "s3.example.test",
            "s3.example.test/gateway/%(bucket)s",
            "True",
            "https://s3.example.test/gateway",
        ),
        (
            "https://u:p@s3.example.test:9000/gateway/v1?token=t#f",
            "s3.example.test:9000",
            "False",
            "http://s3.example.test:9000/gateway/v1",
        ),
        ("s3.example.test/", "", "True", "https://s3.example.test"),
    ] {
        std::fs::write(
            &path,
            format!(
                "[default]\naccess_key = AK\nsecret_key = SK\nhost_base = {host_base}\nhost_bucket = {host_bucket}\nuse_https = {use_https}\n"
            ),
        )
        .unwrap();
        let imported = crate::s3cmd_import::import_s3cmd(&path).unwrap();
        let server = &imported.servers[0];
        assert!(!server.host.contains('/'), "{host_base}: {}", server.host);
        assert_eq!(
            server.options.as_ref().unwrap()["endpoint"],
            endpoint,
            "{host_base} {host_bucket}"
        );
    }
}

/// Native B2 imported from another tool is stored as S3 with the
/// `backblaze-b2` preset and no server. The formats with a B2 form of their
/// own need none, so the endpoint rule must not take those profiles away.
#[test]
fn native_b2_without_a_server_still_reaches_the_formats_that_have_it() {
    use crate::*;
    let dir = tempfile::tempdir().unwrap();
    macro_rules! writes {
        ($profiles:ident, $export:path, $file:literal, $written:literal, $marker:literal) => {
            let dest = dir.path().join($file);
            let out = $export(&typed(&$profiles), &passwords(&$profiles), &dest).unwrap();
            no_skips(&out);
            assert_eq!(out.exported, 1, "{}", stringify!($export));
            let body = std::fs::read_to_string(dir.path().join($written)).unwrap();
            assert!(body.contains($marker), "{}: {body}", stringify!($export));
        };
    }
    for id in ["backblaze-b2", " backblaze-b2 "] {
        let profiles = [json!({
            "id": "srv-b2", "name": "b2", "host": "", "port": 443, "username": "KEYID",
            "protocol": "s3", "providerId": id, "options": { "bucket": "tests" }
        })];
        writes!(
            profiles,
            restic_import::export_restic,
            "restic.env",
            "restic.env",
            "b2:tests"
        );
        writes!(
            profiles,
            kopia_import::export_kopia,
            "repo.config",
            "repo.config",
            "\"b2\""
        );
        writes!(
            profiles,
            duplicacy_import::export_duplicacy,
            "preferences",
            "preferences",
            "b2://tests"
        );
        writes!(
            profiles,
            cyberduck_import::export_cyberduck,
            "Bookmarks",
            "Bookmarks/b2.duck",
            "api.backblazeb2.com"
        );
    }
}

/// The refused profile does not take the one place a restic env has, and AWS
/// itself, which needs no endpoint, is still written.
#[test]
fn restic_goes_past_a_preset_without_an_endpoint_to_the_next_profile() {
    let mut bare = minio();
    bare["options"].as_object_mut().unwrap().remove("endpoint");
    let aws = json!({
        "id": "srv-aws", "name": "aws", "host": "", "port": 443, "username": "AKAWS",
        "protocol": "s3", "providerId": "amazon-s3", "options": { "bucket": "mine", "region": "eu-west-1" }
    });
    let profiles = [bare, aws];
    let f = tmp("restic-next");
    let out = crate::restic_import::export_restic(&typed(&profiles), &passwords(&profiles), &f)
        .expect("export");
    let body = read(&f);
    assert_eq!((out.exported, out.skipped.len()), (1, 1));
    assert_eq!(out.skipped[0].name, "lab minio");
    assert!(body.contains("AKAWS") && !body.contains("AKLAB"), "{body}");
}

/// FileZilla got no preset, so a profile whose endpoint comes from it (Wasabi)
/// was written as a site on Amazon.
#[test]
fn filezilla_reads_the_endpoint_a_preset_gives() {
    let profiles = [json!({
        "id": "srv-w", "name": "wasabi", "host": "", "port": 443, "username": "AKW",
        "protocol": "s3", "providerId": "wasabi", "options": { "bucket": "b", "region": "eu-west-1" }
    })];
    let f = tmp("fz-wasabi");
    let out =
        crate::filezilla_import::export_filezilla(&typed(&profiles), &passwords(&profiles), &f)
            .expect("export");
    assert_eq!((out.exported, out.skipped.len()), (0, 1), "{out:?}");
    assert!(
        out.skipped[0].reason.contains("custom S3 endpoint"),
        "{out:?}"
    );
}

/// A profile rclone cannot hold gives its remote name back, so it does not
/// push the next profile of that name onto a suffix.
#[test]
fn a_skipped_rclone_profile_leaves_its_name_to_the_next_one() {
    let mut bare = minio();
    bare["name"] = json!("Lab");
    bare["options"].as_object_mut().unwrap().remove("endpoint");
    let puter = json!({
        "id": "srv-puter", "name": "Lab", "host": "https://dav.puter.com", "port": 443,
        "username": "me@example.com", "protocol": "webdav", "providerId": "puter-webdav"
    });
    for skipped in [bare, puter] {
        let mut good = ftp("Lab", "ftp", 21, None);
        good["id"] = json!("srv-good");
        let profiles = [skipped, good];
        let f = tmp("rclone-name");
        let out = crate::rclone_import::export_rclone(&typed(&profiles), &passwords(&profiles), &f)
            .expect("export");
        let conf = read(&f);
        assert_eq!((out.profiles, out.skipped.len()), (1, 1), "{conf}");
        assert!(
            conf.contains("[Lab]\n") && !conf.contains("[Lab-2]"),
            "{conf}"
        );
    }
}
