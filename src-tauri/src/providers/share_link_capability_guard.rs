//! Structural guard: what a provider advertises in `share_link_capabilities`
//! is what it implements.
//!
//! The Share Link modal draws its options from `share_link_capabilities` of
//! the connected provider, so a flag here is a button there. Two flags had
//! drifted from the code next to them: Yandex Disk implemented
//! `list_share_links` but said it could not list, which hid the Manage tab,
//! and Zoho WorkDrive said it could revoke without implementing
//! `remove_share_link`, so its Revoke button could only fail on the trait
//! default. This test reads every provider source and fails when a flag and
//! the method it stands for disagree:
//!
//! - `supports_list_links` is true exactly when the file defines
//!   `list_share_links`;
//! - `supports_revoke` (revoking a listed link) needs `remove_share_link`
//!   or `remove_share_link_by_id`;
//! - any advanced option (`supports_expiration`, `supports_password`,
//!   `supports_permissions`) needs `create_share_link`.
//!
//! A provider without its own `share_link_capabilities` advertises the
//! default, which is all false. The walk reads the directory at test time, so
//! a new provider file is covered without being listed here.
//!
//! A second test reads the log lines of every share-link method: a share link
//! opens the file for whoever holds it, so none may name the link, its id or
//! password, a request URL or a raw answer. Drime logged each new link whole.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::path::{Path, PathBuf};

/// The production part of a source: everything before its test module.
fn production(source: &str) -> &str {
    [
        "\n#[cfg(test)]\nmod tests {",
        "\r\n#[cfg(test)]\r\nmod tests {",
    ]
    .iter()
    .find_map(|marker| source.find(marker))
    .map_or(source, |at| &source[..at])
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("providers directory is readable") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The body of `fn share_link_capabilities` in `source`, up to the closing
/// brace of a method at impl indentation.
fn capabilities_body(source: &str) -> Option<&str> {
    let start = source.find("fn share_link_capabilities(")?;
    let rest = &source[start..];
    let end = rest
        .find("\n    }\n")
        .or_else(|| rest.find("\r\n    }\r\n"))?;
    Some(&rest[..end])
}

fn flag(body: Option<&str>, name: &str) -> bool {
    body.is_some_and(|b| b.contains(&format!("{name}: true")))
}

#[test]
fn share_link_flags_match_the_methods_each_provider_defines() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();

    let mut with_capabilities = 0;
    let mut mismatches = Vec::new();
    for path in &files {
        // The trait itself, whose defaults are the all-false baseline, and
        // this file, which names the patterns it looks for.
        if path == &root.join("mod.rs") || path == &root.join("share_link_capability_guard.rs") {
            continue;
        }
        let source = std::fs::read_to_string(path).expect("provider source is readable");
        let code = production(&source);
        let body = capabilities_body(code);
        if body.is_some() {
            with_capabilities += 1;
        }
        let name = path.strip_prefix(&root).unwrap_or(path).display();
        let defines = |method: &str| code.contains(&format!("fn {method}("));

        let lists = flag(body, "supports_list_links");
        if lists != defines("list_share_links") {
            mismatches.push(format!(
                "{name}: supports_list_links is {lists}, list_share_links is {}",
                if defines("list_share_links") {
                    "defined"
                } else {
                    "not defined"
                }
            ));
        }
        if flag(body, "supports_revoke")
            && !defines("remove_share_link")
            && !defines("remove_share_link_by_id")
        {
            mismatches.push(format!(
                "{name}: supports_revoke is true but neither remove_share_link nor remove_share_link_by_id is defined"
            ));
        }
        for option in [
            "supports_expiration",
            "supports_password",
            "supports_permissions",
        ] {
            if flag(body, option) && !defines("create_share_link") {
                mismatches.push(format!(
                    "{name}: {option} is true but create_share_link is not defined"
                ));
            }
        }
    }

    // A walk that found nothing would pass every assertion above.
    assert!(
        files.len() > 40,
        "only {} provider sources found",
        files.len()
    );
    assert!(
        with_capabilities >= 15,
        "only {with_capabilities} share_link_capabilities found"
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// Names whose value is a share link or can hold one.
const LINK_VALUES: [&str; 19] = [
    "url",
    "share_url",
    "link_url",
    "delete_url",
    "link",
    "link_id",
    "hash",
    "key",
    "password",
    "pw",
    "output",
    "text",
    "body",
    "resp_body",
    "resp_text",
    "answer",
    "shared",
    "parsed",
    "result",
];

/// The share-link functions of `code`, in an impl or at the top level, from
/// their signature to the closing brace at their own indentation.
fn share_link_methods(code: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for (at, _) in code.match_indices("fn ") {
        let rest = &code[at..];
        let name = rest[3..].split(['(', '<']).next().unwrap_or("");
        if !["share_link", "shared_link", "sharelink"]
            .iter()
            .any(|part| name.contains(part))
        {
            continue;
        }
        let line = code[..at].rfind('\n').map_or(0, |newline| newline + 1);
        let line = &code[line..];
        let indent = &line[..line.len() - line.trim_start_matches(' ').len()];
        let end = rest
            .find(&format!("\n{indent}}}\n"))
            .or_else(|| rest.find(&format!("\r\n{indent}}}\r\n")));
        found.push(&rest[..end.unwrap_or(rest.len())]);
    }
    found
}

/// The log statements of `body` (a tracing or log macro, or a provider's
/// `*_log` helper), up to their `;`.
fn log_statements(body: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for call in [
        "trace!(",
        "debug!(",
        "info!(",
        "warn!(",
        "error!(",
        "_log(",
        "log_debug(",
    ] {
        for (at, _) in body.match_indices(call) {
            let rest = &body[at..];
            // Not one inside a string of the statement.
            let (mut quoted, mut escaped) = (false, false);
            let end = rest.char_indices().find(|&(i, c)| {
                quoted ^= c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                !quoted && rest[i..].starts_with(");")
            });
            found.push(&rest[..end.map_or(rest.len(), |(i, _)| i)]);
        }
    }
    found
}

/// The [`LINK_VALUES`] a log statement names, as an argument or inside the
/// braces of its format string. A value's `.len()` is its size, not the value.
fn link_values_named(statement: &str) -> Vec<&str> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut named = Vec::new();
    for (i, part) in statement.split('"').enumerate() {
        let spans: Vec<&str> = if i % 2 == 0 {
            vec![part]
        } else {
            part.split('{')
                .skip(1)
                .filter_map(|hole| hole.split(['}', ':']).next())
                .collect()
        };
        for span in spans {
            for word in span.split(|c| !is_name(c)).filter(|w| !w.is_empty()) {
                let after = &span[word.as_ptr() as usize - span.as_ptr() as usize + word.len()..];
                let size = after.starts_with(".len()") || after.starts_with(".data.len()");
                if LINK_VALUES.contains(&word) && !size {
                    named.push(word);
                }
            }
        }
    }
    named
}

#[test]
fn no_share_link_method_logs_the_link() {
    // The reader itself: the line Drime had, an inline hole, a size.
    for (line, named) in [
        (
            r#"drime_log(&format!("Share link created: {}", share_url)"#,
            vec!["share_url"],
        ),
        (r#"info!("made {url} for {path}""#, vec!["url"]),
        (r#"info!("link of {} ({} bytes)", path, body.len()"#, vec![]),
    ] {
        assert_eq!(link_values_named(line), named, "{line}");
    }

    let quoted = r#"info!("made \"it\" (ready); {}", share_url); done(url);"#;
    assert_eq!(link_values_named(log_statements(quoted)[0]), ["share_url"]);

    // A command at the top level is read past the brace of its first check.
    let command = "pub async fn create_share_link() {\n    if off {\n        return;\n    }\n    info!(\"made {}\", result.url);\n}\n";
    let methods = share_link_methods(command);
    assert_eq!(log_statements(methods[0]).len(), 1, "{methods:?}");

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root.join("providers"), &mut files);
    files.retain(|path| !path.ends_with("share_link_capability_guard.rs"));
    files.push(root.join("provider_commands.rs"));
    files.sort();
    let (mut statements, mut leaks) = (0, Vec::new());
    for path in &files {
        let source = std::fs::read_to_string(path).expect("source is readable");
        for method in share_link_methods(production(&source)) {
            for statement in log_statements(method) {
                statements += 1;
                let named = link_values_named(statement);
                if !named.is_empty() {
                    leaks.push(format!("{}: {named:?} in {statement}", path.display()));
                }
            }
        }
    }
    assert!(statements >= 15, "only {statements} log lines found");
    assert!(leaks.is_empty(), "{}", leaks.join("\n"));
}
