// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! A saved Swift profile whose sign-in address is `http://` is refused until a
//! person accepts it, and the CLI alone can take that answer. Nothing leaves
//! this machine: the address is under `.invalid`, which no resolver answers.

#[path = "support/isolated_cli.rs"]
mod isolated_cli;

use serde_json::Value;
use std::path::Path;
use std::process::{Output, Stdio};

fn describe(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The CLI on the isolated vault in `root`, stdin closed (never a terminal).
fn cli(root: &Path, args: &[&str]) -> Output {
    isolated_cli::command(Path::new(env!("CARGO_BIN_EXE_aeroftp-cli")), root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run aeroftp-cli")
}

fn json(out: &Output) -> Value {
    assert_eq!(out.status.code(), Some(0), "{}", describe(out));
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", describe(out)))
}

/// A profile as one saved before the consent existed: nothing about it says
/// the sign-in is accepted.
fn add_swift(root: &Path, name: &str, host: &str) {
    let out = cli(
        root,
        &[
            "--json",
            "profile-add",
            "--name",
            name,
            "--protocol",
            "swift",
            "--host",
            host,
            "--username",
            "user",
            "--credential-json",
            r#"{"password":"synthetic"}"#,
        ],
    );
    json(&out);
}

fn refused_for_consent(out: &Output) -> bool {
    let text = describe(out);
    text.contains("The Swift sign-in address") && text.contains("profile-accept-cleartext")
}

#[test]
fn a_saved_profile_connects_over_http_only_while_it_is_accepted() {
    let root = isolated_cli::root();
    let root = root.path();
    add_swift(root, "Lab", "http://keystone.invalid:5000/v2.0");
    let connect = || cli(root, &["ls", "--profile", "Lab", "/"]);

    let refused = connect();
    assert_ne!(refused.status.code(), Some(0), "{}", describe(&refused));
    assert!(refused_for_consent(&refused), "{}", describe(&refused));

    // Without a terminal nobody answered: an explicit --yes is needed.
    let unasked = cli(root, &["profile-accept-cleartext", "Lab"]);
    assert_eq!(unasked.status.code(), Some(5), "{}", describe(&unasked));
    assert!(
        describe(&unasked).contains("--yes"),
        "{}",
        describe(&unasked)
    );
    assert!(refused_for_consent(&connect()));

    let accept = ["--json", "profile-accept-cleartext", "Lab", "--yes"];
    let accepted = json(&cli(root, &accept));
    assert_eq!(accepted["host"], "keystone.invalid:5000");
    assert_eq!(accepted["accepted"], true);
    assert_eq!(accepted["changed"], true);
    assert_eq!(json(&cli(root, &accept))["changed"], false);
    // It goes on to the network now, and fails there.
    let tried = connect();
    assert_ne!(tried.status.code(), Some(0), "{}", describe(&tried));
    assert!(!refused_for_consent(&tried), "{}", describe(&tried));

    let revoked = json(&cli(
        root,
        &["--json", "profile-accept-cleartext", "Lab", "--revoke"],
    ));
    assert_eq!(revoked["accepted"], false);
    assert_eq!(revoked["changed"], true);
    assert!(refused_for_consent(&connect()));
}

#[test]
fn there_is_nothing_to_accept_on_an_https_profile() {
    let root = isolated_cli::root();
    let root = root.path();
    add_swift(root, "Safe", "https://keystone.invalid/v3");
    let out = cli(root, &["profile-accept-cleartext", "Safe", "--yes"]);
    assert_eq!(out.status.code(), Some(5), "{}", describe(&out));
    let out = cli(root, &["profile-accept-cleartext", "Absent", "--yes"]);
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
}
