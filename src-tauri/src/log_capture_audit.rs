#![cfg(test)]
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Class-level pin: every test that captures `tracing` output goes through
//! `tests/support/log_capture.rs`.
//!
//! A subscriber installed straight through `tracing` can miss a line a
//! parallel test reached first (that file says why). The loss is rare and
//! shows up in whichever test is unlucky, so a new capture that goes around
//! the helper would look fine for months: this test reads the sources and
//! names it at once.
//!
//! `set_global_default` is not listed: a process-wide subscriber is every
//! thread's default, so it is asked whichever thread comes first.

use crate::mtime_parse_audit::rust_files;
use std::path::Path;

/// Ways to install a thread's subscriber, and the cache rebuild that looks
/// like a fix and is not one.
const AROUND_THE_HELPER: &[&str] = &[
    "subscriber::set_default",
    "subscriber::with_default",
    "dispatcher::set_default",
    "dispatcher::with_default",
    "use tracing::subscriber",
    "use tracing::dispatcher",
    ".set_default()",
    "rebuild_interest_cache",
];

#[test]
fn every_log_capture_goes_through_the_shared_helper() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["src", "tests"] {
        rust_files(&root.join(dir), &mut files);
    }
    let own = [
        root.join("src/log_capture_audit.rs"),
        root.join("tests/support/log_capture.rs"),
    ];
    let (mut around, mut through) = (Vec::new(), 0);
    for file in files.iter().filter(|file| !own.contains(file)) {
        let source = std::fs::read_to_string(file).expect("read a source file");
        for (index, line) in source.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            if AROUND_THE_HELPER.iter().any(|way| line.contains(way)) {
                around.push(format!("{}:{}: {}", file.display(), index + 1, line.trim()));
            }
            through += usize::from(line.contains("log_capture::"));
        }
    }
    assert!(
        around.is_empty(),
        "call `log_capture::set_default` or `log_capture::with_default` instead:\n{}",
        around.join("\n")
    );
    assert!(through > 0, "the scan found no capture at all");
}
