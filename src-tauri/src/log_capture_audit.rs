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
//! It looks for the names, not for the paths that lead to them. An alias, a
//! grouped or glob import, a method call or a path split over two lines can
//! hide where a function comes from, but each has to write its name once.
//!
//! `set_global_default` is another name and stays allowed: a process-wide
//! subscriber is every thread's default, so it is asked whichever thread
//! comes first.

use crate::mtime_parse_audit::rust_files;
use crate::xml_entity_audit::code_only;
use std::path::Path;

/// Install a thread's subscriber: written only as `log_capture::<name>`.
const INSTALLS: &[&str] = &["set_default", "with_default"];

/// Never written: the first two install a subscriber around each poll of a
/// future, the third looks like a fix for a lost line and is not one.
const NEVER: &[&str] = &[
    "with_subscriber",
    "with_current_subscriber",
    "rebuild_interest_cache",
];

/// (file, whole line, why it installs no subscriber). A line and not a file,
/// so a capture added next to it is still named.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "src/bin/aeroftp_cli.rs",
        "tracing_subscriber::filter::Targets::new().with_default(level),",
        "the level of the targets a filter does not name",
    ),
    (
        "src/url_handlers.rs",
        "set_default: impl FnOnce(&str, &str) -> Result<(), String>,",
        "a parameter: sets the desktop's default application",
    ),
    (
        "src/url_handlers.rs",
        "set_default(&desktop_id, scheme)",
        "calls that parameter",
    ),
    (
        "src/url_handlers.rs",
        "set_default(desktop_id, scheme)",
        "calls that parameter",
    ),
];

/// Is the name that follows `before` written as `log_capture::<name>`?
fn through_the_helper(before: &str) -> bool {
    before
        .trim_end()
        .strip_suffix("::")
        .and_then(|path| path.trim_end().strip_suffix("log_capture"))
        .is_some_and(|rest| !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_'))
}

/// The line indexes of `source` that go around the helper, and how many times
/// it is called. Comments, strings and char literals do not count.
fn captures(source: &str) -> (Vec<usize>, usize) {
    let code = code_only(source);
    let (mut around, mut through) = (Vec::new(), 0);
    let mut at = 0;
    for word in code.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        let before = &code[..at];
        at += word.len();
        at += code[at..].chars().next().map_or(0, char::len_utf8);
        if INSTALLS.contains(&word) && through_the_helper(before) {
            through += 1;
        } else if INSTALLS.contains(&word) || NEVER.contains(&word) {
            around.push(before.matches('\n').count());
        }
    }
    around.dedup();
    (around, through)
}

#[test]
fn every_log_capture_goes_through_the_shared_helper() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["src", "tests"] {
        rust_files(&root.join(dir), &mut files);
    }
    let helper = root.join("tests/support/log_capture.rs");
    let (mut named, mut through) = (Vec::new(), 0);
    let mut unused: Vec<_> = ALLOWED.iter().collect();
    for file in files.iter().filter(|file| **file != helper) {
        let source = std::fs::read_to_string(file).expect("read a source file");
        let (around, calls) = captures(&source);
        through += calls;
        for index in around {
            let line = source.lines().nth(index).expect("a line").trim();
            let excused =
                |entry: &(&str, &str, &str)| *file == root.join(entry.0) && line == entry.1;
            unused.retain(|entry| !excused(entry));
            if !ALLOWED.iter().any(excused) {
                named.push(format!("{}:{}: {line}", file.display(), index + 1));
            }
        }
    }
    assert!(
        named.is_empty(),
        "call `log_capture::set_default` or `log_capture::with_default` instead:\n{}",
        named.join("\n")
    );
    assert!(
        unused.is_empty(),
        "no line matches these exceptions, remove them: {unused:?}"
    );
    assert!(through > 0, "the scan found no capture at all");
}

#[test]
fn a_capture_around_the_helper_is_named_however_it_is_written() {
    let around = [
        "let _g = tracing::subscriber::set_default(s);",
        "tracing::dispatcher::with_default(&d, || ());",
        "use tracing::{subscriber as capture_api, Subscriber};\nlet _guard = capture_api::set_default(subscriber);",
        "use tracing::{subscriber::{set_default as install}, Level};\nlet _g = install(s);",
        "use tracing::subscriber::with_default;",
        "use tracing::dispatcher::*;\nlet _g = set_default(&d);",
        "use tracing as t;\nlet _g = t::subscriber::set_default(s);",
        "let _g = tracing::subscriber\n    ::set_default(s);",
        "let _g = registry().with(layer).set_default();",
        "let _g = SubscriberInitExt::set_default(s);",
        "use crate::log_capture::{set_default as install};",
        "let _g = my_log_capture::set_default(s);",
        "future.with_subscriber(s).await;",
        "future.with_current_subscriber().await;",
        "tracing::callsite::rebuild_interest_cache();",
    ];
    let missed: Vec<_> = around
        .iter()
        .filter(|source| captures(source).0.is_empty())
        .collect();
    assert!(missed.is_empty(), "not named: {missed:#?}");

    let fine = [
        "let _g = crate::log_capture::set_default(s);",
        "log_capture::with_default(s, || ());",
        "let _g = crate::log_capture\n    ::set_default(s);",
        "tracing::subscriber::set_global_default(s);",
        "use tracing::{subscriber::{self, set_global_default}, Level};\nsubscriber::set_global_default(s);",
        "use tracing::subscriber::{DefaultGuard, NoSubscriber};",
        "registry().with(layer).init();",
        "xdg_mime_set_default(id, scheme);",
        "// tracing::subscriber::set_default(s)\n/* with_subscriber */",
        "let text = \"tracing::subscriber::set_default(s)\";",
    ];
    let refused: Vec<_> = fine
        .iter()
        .filter(|source| !captures(source).0.is_empty())
        .collect();
    assert!(refused.is_empty(), "named by mistake: {refused:#?}");
}
