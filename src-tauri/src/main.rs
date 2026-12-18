// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;

/// Malformed `--url-handler <url>` / `--desktop-open <target>...` forms exit before startup.
fn bad_handler_args(args: &[OsString]) -> bool {
    let is_flag = |arg: &OsString| {
        arg.to_str().is_some_and(|s| {
            ["--url-handler", "--desktop-open"]
                .iter()
                .any(|f| s == *f || s.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
        })
    };
    if !args.iter().any(is_flag) {
        return false;
    }
    match args[0].to_str() {
        Some("--url-handler") => !(args.len() == 2 && valid_handler_url(&args[1])),
        Some("--desktop-open") => args[1..].iter().any(|a| {
            a.to_str()
                .is_none_or(|s| s.is_empty() || s.starts_with('-'))
        }),
        _ => true,
    }
}

fn valid_handler_url(arg: &OsString) -> bool {
    let Some(url) = arg.to_str() else {
        return false;
    };
    if url.is_empty() || url.starts_with('-') || url.chars().any(|c| c == '"' || c.is_control()) {
        return false;
    }
    let Some((scheme, _)) = url.split_once("://") else {
        return false;
    };
    let schemes = serde_json::from_str::<Vec<&str>>(include_str!("../installer/url-schemes.json"))
        .unwrap_or_default();
    schemes.iter().any(|s| s.eq_ignore_ascii_case(scheme))
}

fn main() {
    // Malformed OS handler forms exit before the Windows updater flags.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if bad_handler_args(&args) {
        return;
    }

    // Same allocator tuning as the CLI: the transfer engine, and so the
    // part-sized buffers it owns, are shared with the desktop app.
    ftp_client_gui_lib::alloc_tuning::tune_for_transfer_buffers();

    // Windows portable auto-updater: a failed swap delegates batch cleanup
    // back to this exe (`--discard-pending-docs <token>`) so the check and
    // removal run under the same batch mutex. Exits immediately without UI.
    #[cfg(windows)]
    if ftp_client_gui_lib::windows_update_helper::try_handle_discard_pending_docs_arg() {
        return;
    }

    // Windows portable auto-updater: when the previous AeroFTP swapped its
    // .exe in place, it relaunches the new build with
    // `--post-update-cleanup <path-to-old-exe>`. Pick that up before Tauri
    // boots and run the cleanup in a detached thread so the UI starts
    // immediately. The arg is ignored on non-Windows builds.
    #[cfg(windows)]
    ftp_client_gui_lib::windows_update_helper::try_handle_post_update_cleanup_arg();
    // The marker, README, LICENSE and notices a portable update staged
    // beside the exes are installed before the window opens; one an editor
    // holds is retried in the background.
    #[cfg(windows)]
    ftp_client_gui_lib::windows_update_helper::install_pending_docs_at_start();

    ftp_client_gui_lib::run();
}

#[cfg(test)]
mod tests {
    use super::*;
    fn v(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }
    #[test]
    fn handler_forms() {
        let cases: &[(&[&str], bool)] = &[
            (&[], false),
            (&["--autostart"], false),
            (&["--url-handler", "ftp://host/it's.txt"], false),
            (&["--url-handler", "S3://bucket/p"], false),
            (&["--desktop-open"], false),
            (&["--desktop-open", "ftp://host/p", "/tmp/a b.txt"], false),
            (&["--url-handler"], true),
            (&["--url-handler", "ftp://h/p", "extra"], true),
            (&["--url-handler", "ftp://h/p", "--desktop-open"], true),
            (&["--url-handler", "--url-handler", "ftp://h/p"], true),
            (&["--url-handler=ftp://h/p"], true),
            (&["--url-handler", "gopher://h/p"], true),
            (&["--url-handler", "ftp://h/\"q\""], true),
            (&["--url-handler", "ftp://h/a\u{7f}b"], true),
            (&["x", "--url-handler", "ftp://h/p"], true),
            (&["--desktop-open=ftp://h/p"], true),
            (&["--desktop-open", "--autostart"], true),
            (&["x", "--desktop-open"], true),
        ];
        for (args, bad) in cases {
            assert_eq!(bad_handler_args(&v(args)), *bad, "{args:?}");
        }
        for s in [
            "ftp", "ftps", "ftpes", "sftp", "scp", "webdav", "webdavs", "dav", "davs", "s3",
        ] {
            assert!(
                !bad_handler_args(&v(&["--url-handler", &format!("{s}://h/p")])),
                "{s}"
            );
        }
    }
    #[cfg(unix)]
    #[test]
    fn non_utf8_targets_fail_closed() {
        use std::os::unix::ffi::OsStringExt;
        let mk =
            |flag: &str, target: Vec<u8>| vec![OsString::from(flag), OsString::from_vec(target)];
        assert!(bad_handler_args(&mk(
            "--url-handler",
            b"ftp://h/\xff".to_vec()
        )));
        assert!(bad_handler_args(&mk(
            "--desktop-open",
            b"/tmp/\xff".to_vec()
        )));
        assert!(!bad_handler_args(&[OsString::from_vec(
            b"/tmp/\xff".to_vec()
        )]));
    }
}
