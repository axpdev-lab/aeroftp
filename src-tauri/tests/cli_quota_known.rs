// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! `df` and `about` against a WebDAV server that sends a whole quota, one
//! without a limit, or none. The JSON kept `total: 0` for the last two, which
//! a script could read as a full disk: `quota_known` says which it is. The
//! text said "unmetered", which no server had said.

#[path = "support/isolated_cli.rs"]
mod isolated_cli;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;

fn answer(mut stream: TcpStream, quota: &str) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut method = String::new();
    reader.read_line(&mut method)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut question = vec![0; length];
    reader.read_exact(&mut question)?;
    let about_quota = String::from_utf8_lossy(&question).contains("quota-used-bytes");
    let (status, body) = if quota == DOWN && about_quota {
        ("503 Service Unavailable", String::new())
    } else if method.starts_with("PROPFIND") {
        let body = format!(
            "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href>\
             <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype>{quota}</d:prop>\
             <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"
        );
        ("207 Multi-Status", body)
    } else {
        ("200 OK", String::new())
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nDAV: 1\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Run the CLI against a server that adds `quota` to every answer.
fn run(quota: &'static str, args: &[&str]) -> (Option<i32>, String, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "webdav://u@127.0.0.1:{}/",
        listener.local_addr().unwrap().port()
    );
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = answer(stream, quota);
        }
    });
    let root = isolated_cli::root();
    let out = isolated_cli::command(Path::new(env!("CARGO_BIN_EXE_aeroftp-cli")), root.path())
        .args(["--timeout", "60"])
        .args([args[0], url.as_str()])
        .args(&args[1..])
        .output()
        .expect("run aeroftp-cli");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A server that lists its files and answers the quota question with a 503.
const DOWN: &str = "<!-- down -->";
const LIMITED: &str = "<d:quota-used-bytes>25</d:quota-used-bytes><d:quota-available-bytes>75</d:quota-available-bytes>";
const UNLIMITED: &str = "<d:quota-used-bytes>25</d:quota-used-bytes><d:quota-available-bytes>-3</d:quota-available-bytes>";

#[test]
fn the_json_says_whether_the_total_is_a_limit() {
    for command in ["df", "about"] {
        for (quota, known, total) in [(LIMITED, true, 100), (UNLIMITED, false, 0)] {
            let (code, stdout, stderr) = run(quota, &[command, "--json"]);
            let json: serde_json::Value = serde_json::from_str(&stdout)
                .unwrap_or_else(|e| panic!("{command}: {e}\n{stdout}\n{stderr}"));
            assert_eq!(code, Some(0), "{command}: {stdout}\n{stderr}");
            assert_eq!(json["quota_known"], known, "{command}: {json}");
            // The fields a script already reads are the ones they were.
            assert_eq!(json["used"], 25, "{command}: {json}");
            assert_eq!(json["total"], total, "{command}: {json}");
            assert!(json["used_percent"].is_number(), "{command}: {json}");
            assert!(json["free"].is_number(), "{command}: {json}");
        }
    }
}

#[test]
fn the_text_claims_no_unlimited_space() {
    for command in ["df", "about"] {
        let (_, stdout, stderr) = run(UNLIMITED, &[command]);
        let text = format!("{stdout}{stderr}").to_lowercase();
        assert!(text.contains("not reported"), "{command}: {text}");
        for claim in ["unmetered", "unlimited"] {
            assert!(!text.contains(claim), "{command}: {text}");
        }
    }
}

/// No quota at all: `df` says so, `about` leaves the figures out.
#[test]
fn a_server_without_a_quota_gives_no_figures() {
    let (code, stdout, stderr) = run("", &["df", "--json"]);
    assert_eq!(code, Some(7), "not supported: {stdout}\n{stderr}");
    let (code, stdout, stderr) = run("", &["about", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    for field in ["used", "total", "free", "used_percent", "quota_known"] {
        assert!(json.get(field).is_none(), "{field}: {json}");
    }
}

/// The app remembers "not supported" as "this server has no quota", so a
/// server out of service must not be told that way.
#[test]
fn a_server_out_of_service_is_not_one_without_a_quota() {
    let (code, stdout, stderr) = run(DOWN, &["ls", "--json"]);
    assert_eq!(code, Some(0), "the server lists: {stdout}\n{stderr}");
    let (code, stdout, stderr) = run(DOWN, &["df", "--json"]);
    assert_eq!(code, Some(10), "a server error: {stdout}\n{stderr}");
}
