//! Structural guard for the path resolution of Google Drive, Zoho WorkDrive
//! and OneDrive.
//!
//! These providers turn a path into a folder id in many places (25 in Drive,
//! 15 in Zoho). Until 2026-09-25 every site carried its own copy of the rule,
//! and the copies had drifted: a one-segment path went to the current folder
//! even with a leading slash, the Drive downloads sent it to the root, and a
//! longer relative path always went to the root. The rule now lives in one
//! `parent_folder_id` per provider (OneDrive: `parent_of_absolute`). The
//! sites are too many to drive one by one through a double, so this test is
//! what keeps them from diverging again: it reads the production source and
//! fails when a path is resolved outside the functions allowed to do it.
//!
//! It matches what a site has to contain, not how one is usually written:
//! `.resolve_path(` (rustfmt breaks a long call as `self\n    .resolve_path(`),
//! `current_folder_id` in any form (`&self.current_folder_id` borrows it
//! without `.clone()`), and `"root"` in any form (`"root".into()`).
//!
//! Two guards read every provider: a listing does not move the current
//! folder, and the initial folder of a profile is taken as given, spaces
//! included.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/// The production part of a provider source: everything before its test
/// module, which names the patterns on purpose. A checkout with CRLF line
/// endings (Git for Windows' default) is cut at the same place.
fn production(source: &str) -> &str {
    let at = [
        "\n#[cfg(test)]\nmod tests {",
        "\r\n#[cfg(test)]\r\nmod tests {",
    ]
    .iter()
    .find_map(|marker| source.find(marker))
    .expect("the source has a test module to cut at");
    &source[..at]
}

/// The name of the function or struct a line opens, if it opens one: a
/// struct's fields belong to the struct, not to the function above it.
fn opened_fn(line: &str) -> Option<&str> {
    let mut rest = line.trim_start();
    for prefix in ["pub(crate) ", "pub(super) ", "pub ", "async "] {
        rest = rest.strip_prefix(prefix).unwrap_or(rest);
    }
    let rest = rest.strip_prefix("async ").unwrap_or(rest);
    let name = rest
        .strip_prefix("fn ")
        .or_else(|| rest.strip_prefix("struct "))?;
    let end = name.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
    Some(&name[..end])
}

/// Every `(line, function)` of `source` whose code (comments aside)
/// contains `needle`.
fn sites<'a>(source: &'a str, needle: &str) -> Vec<(usize, &'a str)> {
    sites_where(source, |line| line.contains(needle))
}

/// Every `(line, function)` of `source` whose code (comments aside)
/// satisfies `matches`. A struct declared inside a function owns its fields
/// only up to its closing brace; the lines after it belong to the function
/// again (`resume_upload` in OneDrive declares one).
fn sites_where(source: &str, matches: impl Fn(&str) -> bool) -> Vec<(usize, &str)> {
    let mut current = "";
    // The indentation of an open struct's closing brace, and the function
    // to go back to after it.
    let mut open_struct: Option<(String, &str)> = None;
    let mut found = Vec::new();
    for (index, line) in source.lines().enumerate() {
        if open_struct
            .as_ref()
            .is_some_and(|(closing, _)| line == closing)
        {
            if let Some((_, outer)) = open_struct.take() {
                current = outer;
            }
            continue;
        }
        if let Some(name) = opened_fn(line) {
            let indent = &line[..line.len() - line.trim_start().len()];
            if line.contains("struct ") && line.trim_end().ends_with('{') && open_struct.is_none() {
                open_struct = Some((format!("{indent}}}"), current));
            }
            current = name;
        }
        if !line.trim_start().starts_with("//") && matches(line) {
            found.push((index + 1, current));
        }
    }
    found
}

/// Whether `line` uses `field` whole: not joined with a relative path
/// (`field.trim_end_matches('/')` followed by the rest of the path), not
/// assigned (`field =`), not declared (`field:`). A whole current folder in
/// place of a parent is the bug the OneDrive `rename` and `server_side_copy`
/// had.
fn uses_whole(line: &str, field: &str) -> bool {
    line.match_indices(field).any(|(at, _)| {
        let after = &line[at + field.len()..];
        !(after.starts_with(".trim_end_matches('/')")
            || after.starts_with(':')
            || after.starts_with(" ="))
    })
}

/// Fail on any line of `source` that uses `field` whole outside `allowed`,
/// after proving the guard sees such a use where it belongs.
fn assert_whole_uses_confined(file: &str, source: &str, field: &str, allowed: &[&str]) {
    let found = sites_where(production(source), |line| uses_whole(line, field));
    assert!(
        found.iter().any(|(_, function)| allowed.contains(function)),
        "{file}: no whole use of `{field}` found in {allowed:?}; the guard is not reading the real source"
    );
    let stray: Vec<_> = found
        .into_iter()
        .filter(|(_, function)| !allowed.contains(function))
        .collect();
    assert!(
        stray.is_empty(),
        "{file}: `{field}` used whole outside {allowed:?}, take the parent of an absolute path instead: {stray:?}"
    );
}

/// Fail on any `needle` outside `allowed`, after proving the guard sees
/// the needle where it belongs: an empty match must not pass for a clean one.
fn assert_confined(file: &str, source: &str, needle: &str, allowed: &[&str]) {
    let found = sites(production(source), needle);
    assert!(
        found.iter().any(|(_, function)| allowed.contains(function)),
        "{file}: `{needle}` not found in {allowed:?}; the guard is not reading the real source"
    );
    let stray: Vec<_> = found
        .into_iter()
        .filter(|(_, function)| !allowed.contains(function))
        .collect();
    assert!(
        stray.is_empty(),
        "{file}: `{needle}` outside {allowed:?}, resolve through parent_folder_id instead: {stray:?}"
    );
}

/// Checks `resolve`, the path rule of a provider of this type whose session
/// stands in `opened`, against what a sync history takes it to be
/// (`sync::opened_folder`): absolute paths do not depend on `opened`, and
/// neither does `/` unless the type is listed as reading it from there.
pub(super) fn assert_opened_folder(
    provider: super::ProviderType,
    opened: &str,
    resolve: impl Fn(&str) -> String,
) {
    use crate::sync::OpenedFolder;
    let named = |path: &str| resolve(path).trim_matches('/').to_string();
    let opened = opened.trim_matches('/');
    assert_eq!(named("/docs"), "docs", "{provider}");
    assert_eq!(named("/docs/a b"), "docs/a b", "{provider}");
    assert_eq!(named(""), opened, "{provider}: the current folder");
    let top = named("/");
    let found = if top.is_empty() {
        OpenedFolder::Start
    } else {
        assert_eq!(top, opened, "{provider}: the top");
        OpenedFolder::StartAndTop
    };
    assert_eq!(crate::sync::opened_folder(provider), found, "{provider}");
}

/// A Windows checkout with CRLF line endings has no LF-only marker: the cut
/// found none and the guard panicked before reading a line.
#[test]
fn a_crlf_checkout_is_cut_at_its_test_module() {
    assert_eq!(
        production("fn a() {}\r\n#[cfg(test)]\r\nmod tests {\r\n}\r\n"),
        "fn a() {}"
    );
    assert_eq!(
        production("fn a() {}\n#[cfg(test)]\nmod tests {\n}\n"),
        "fn a() {}"
    );
}

#[test]
fn google_drive_resolves_every_path_through_parent_folder_id() {
    let source = include_str!("google_drive.rs");
    assert_confined(
        "google_drive.rs",
        source,
        ".resolve_path(",
        &["parent_folder_id", "cd"],
    );
    assert_confined(
        "google_drive.rs",
        source,
        "current_folder_id",
        &[
            "GoogleDriveProvider",
            "new",
            "connect",
            "parent_folder_id",
            "list",
            "cd",
        ],
    );
    assert_confined(
        "google_drive.rs",
        source,
        "\"root\"",
        &["new", "connect", "resolve_path"],
    );
}

#[test]
fn zoho_workdrive_resolves_every_path_through_parent_folder_id() {
    let source = include_str!("zoho_workdrive.rs");
    assert_confined(
        "zoho_workdrive.rs",
        source,
        ".resolve_path(",
        &["parent_folder_id", "cd"],
    );
    assert_confined(
        "zoho_workdrive.rs",
        source,
        "current_folder_id",
        &[
            "ZohoWorkdriveProvider",
            "new",
            "rclone_root_folder_id_from_discovery",
            "rclone_root_folder_id_for_export",
            "discover_team",
            "discover_privatespace",
            "parent_folder_id",
            // These two helpers own the same resolution rules while also
            // returning an operation-local listing and alias provenance.
            "parent_folder_with_listing",
            "resolve_path",
            "resolve_path_with_listing",
            "list",
            "cd",
            // Clears it at the end of a connection: no path is resolved.
            "forget_connection",
        ],
    );
    assert_confined(
        "zoho_workdrive.rs",
        source,
        ".get(\"/\")",
        &["resolve_path_with_listing"],
    );
}

/// OneDrive resolves at each site, and the parent of a path goes through
/// `parent_of_absolute`: the current folder stands in for a parent only for
/// a relative one-segment path, which `list` and `mkdir` handle and `pwd`
/// reports. Taking it as the parent anywhere else is the bug `rename` had
/// (a move of `/x` into the current folder read as a rename in place) and
/// `server_side_copy` had (a copy to `/x` landed in the current folder).
///
/// Three needles, since the literal `current_path.clone()` missed every other
/// form: any use of `current_path` is confined to the functions that
/// resolve a relative path onto it (so a new function that touches it is
/// read before it passes), a whole use of it (a borrow, a copy, a
/// `.to_string()`, anything but the join of a relative path) to the ones
/// where the current folder really is the answer, and `current_item_id`, its
/// id, to the functions that keep it.
#[test]
fn onedrive_takes_the_current_folder_as_a_parent_only_where_allowed() {
    let source = include_str!("onedrive.rs");
    assert_confined(
        "onedrive.rs",
        source,
        "current_path",
        &[
            "OneDriveProvider",
            "new",
            "connect",
            "list",
            "pwd",
            "cd",
            "mkdir",
            "delete",
            "rmdir",
            "delete_permanent",
            "patch_into_place",
            "stat",
            "create_share_link",
            "start_server_side_copy",
            // Joins a relative file path to the current folder for the
            // downloads, the uploads and the upload sessions.
            "absolute_path",
            "copy_destination",
        ],
    );
    assert_whole_uses_confined(
        "onedrive.rs",
        source,
        "current_path",
        &["list", "pwd", "cd", "mkdir", "start_server_side_copy"],
    );
    assert_confined(
        "onedrive.rs",
        source,
        "current_item_id",
        &["OneDriveProvider", "new", "connect", "list", "cd"],
    );
}

/// The forms that slipped past the literal needles the guard searched for
/// until 2026-09-26: a call rustfmt breaks after `self`, the field borrowed
/// instead of cloned, the root id built with `.into()`. The needles now in
/// use see each of them, in the function that holds it, and a comment or a
/// struct field is not a site.
#[test]
fn the_guard_sees_the_forms_the_literal_needles_missed() {
    let source = "fn allowed() {\n    self.resolve_path(path)\n}\n\
                  struct Provider {\n    current_folder_id: String,\n}\n\
                  fn stray() {\n    let id = self\n        .resolve_path(&a_long_path)\n        .await?;\n\
                  \x20   let here = &self.current_folder_id;\n\
                  \x20   let root: String = \"root\".into();\n\
                  \x20   // self.resolve_path( in a comment\n}\n\
                  fn outer() {\n    struct Inner {\n        a: u8,\n    }\n\
                  \x20   let parent = self.current_path.to_string();\n\
                  \x20   let joined = format!(\"{}/x\", self.current_path.trim_end_matches('/'));\n}\n\
                  \n#[cfg(test)]\nmod tests {\n}\n";
    let found_in = |needle: &str| -> Vec<&str> {
        sites(production(source), needle)
            .into_iter()
            .map(|(_, function)| function)
            .collect()
    };
    assert_eq!(found_in(".resolve_path("), ["allowed", "stray"]);
    assert_eq!(found_in("current_folder_id"), ["Provider", "stray"]);
    assert_eq!(found_in("\"root\""), ["stray"]);
    // After a struct declared inside a function, the lines are the
    // function's again; only the `.to_string()` is a whole use.
    assert_eq!(found_in("current_path"), ["outer", "outer"]);
    let whole: Vec<&str> = sites_where(production(source), |line| uses_whole(line, "current_path"))
        .into_iter()
        .map(|(_, function)| function)
        .collect();
    assert_eq!(whole, ["outer"]);
    for missed in [
        "self.resolve_path(",
        "self.current_folder_id.clone()",
        "\"root\".to_string()",
    ] {
        assert!(
            !found_in(missed).contains(&"stray"),
            "{missed} was expected to miss the stray forms"
        );
    }
}

fn entry_names(entries: Vec<super::RemoteEntry>) -> Vec<String> {
    entries.into_iter().map(|entry| entry.name).collect()
}

fn failed(step: &'static str) -> impl Fn(super::ProviderError) -> String {
    move |e| format!("{step}: {e}")
}

/// After `cd /t/sub`: `/x` lands at the root and `x` in `/t/sub`, for mkdir
/// and for rename.
async fn cd_then_one_segment_paths(
    p: &mut dyn super::StorageProvider,
    t: &str,
) -> Result<(), String> {
    let sub = format!("/{t}/sub");
    p.mkdir(&format!("/{t}"))
        .await
        .map_err(failed("mkdir /t"))?;
    p.mkdir(&sub).await.map_err(failed("mkdir /t/sub"))?;
    p.cd(&sub).await.map_err(failed("cd /t/sub"))?;
    p.mkdir(&format!("/{t}-abs"))
        .await
        .map_err(failed("mkdir /t-abs"))?;
    p.mkdir("rel").await.map_err(failed("mkdir rel"))?;
    let in_sub = entry_names(p.list(&sub).await.map_err(failed("list /t/sub"))?);
    if !in_sub.contains(&"rel".to_string()) || in_sub.contains(&format!("{t}-abs")) {
        return Err(format!(
            "after cd, mkdir resolved wrongly: /t/sub holds {in_sub:?}"
        ));
    }
    p.rename("rel", &format!("/{t}-moved"))
        .await
        .map_err(failed("rename rel -> /t-moved"))?;
    let in_sub = entry_names(p.list(&sub).await.map_err(failed("list /t/sub"))?);
    let at_root = entry_names(p.list("/").await.map_err(failed("list /"))?);
    for name in [format!("{t}-abs"), format!("{t}-moved")] {
        if !at_root.contains(&name) {
            return Err(format!(
                "{name} is not at the root; /t/sub holds {in_sub:?}"
            ));
        }
    }
    if !in_sub.is_empty() {
        return Err(format!(
            "/t/sub should be empty after the move, holds {in_sub:?}"
        ));
    }
    Ok(())
}

/// Connect `p`, run the scenario under `/aeroftp-live-cd-<ms>`, and remove
/// every folder it created, pass or fail.
async fn run_live(mut p: Box<dyn super::StorageProvider>, label: &str) {
    p.connect()
        .await
        .unwrap_or_else(|e| panic!("{label}: connect: {e}"));
    let t = format!("aeroftp-live-cd-{}", chrono::Utc::now().timestamp_millis());
    let outcome = cd_then_one_segment_paths(p.as_mut(), &t).await;
    let _ = p.cd("/").await;
    for dir in [format!("/{t}"), format!("/{t}-abs"), format!("/{t}-moved")] {
        let _ = p.rmdir_recursive(&dir).await;
    }
    outcome.unwrap_or_else(|e| panic!("{label}: {e}"));
    eprintln!("LIVE {label}: after cd, /x lands at the root and x in the current folder");
}

/// Live, opt-in companion of the guard: the case the Google Drive, Zoho
/// WorkDrive and OneDrive fixes are about, in one connected session, on
/// saved OAuth profiles of the development vault. The providers are built as
/// the CLI builds them for an OAuth profile: the client config from the vault
/// and the tokens stored under the profile id, which is what
/// `AEROFTP_LIVE_CD_{GDRIVE,ZOHO,ONEDRIVE}_PROFILE_ID` name.
#[tokio::test]
#[ignore = "live: needs OAuth profiles in the development vault"]
async fn live_cd_then_one_segment_paths_resolve_like_every_provider() {
    use super::google_drive::{GoogleDriveConfig, GoogleDriveProvider};
    use super::onedrive::{OneDriveConfig, OneDriveProvider};
    use super::zoho_workdrive::{ZohoWorkdriveConfig, ZohoWorkdriveProvider};
    use crate::bridge_commands::resolve_oauth_client_config;
    use crate::credential_store::CredentialStore;

    assert_eq!(CredentialStore::init().expect("open the vault"), "OK");
    let store = CredentialStore::from_cache().expect("the vault is open");
    let mut ran = 0;
    if let Ok(pid) = std::env::var("AEROFTP_LIVE_CD_GDRIVE_PROFILE_ID") {
        let (id, secret) = resolve_oauth_client_config(&store, "googledrive");
        let config = GoogleDriveConfig::new(&id, &secret);
        run_live(
            Box::new(GoogleDriveProvider::new(config).with_profile_id(pid)),
            "Google Drive",
        )
        .await;
        ran += 1;
    }
    if let Ok(pid) = std::env::var("AEROFTP_LIVE_CD_ZOHO_PROFILE_ID") {
        let (id, secret) = resolve_oauth_client_config(&store, "zohoworkdrive");
        let region = store
            .get("oauth_zohoworkdrive_region")
            .unwrap_or_else(|_| "us".to_string());
        let config = ZohoWorkdriveConfig::new(&id, &secret, &region);
        run_live(
            Box::new(ZohoWorkdriveProvider::new(config).with_profile_id(pid)),
            "Zoho WorkDrive",
        )
        .await;
        ran += 1;
    }
    if let Ok(pid) = std::env::var("AEROFTP_LIVE_CD_ONEDRIVE_PROFILE_ID") {
        let (id, secret) = resolve_oauth_client_config(&store, "onedrive");
        let config = OneDriveConfig::new(&id, &secret);
        run_live(
            Box::new(OneDriveProvider::new(config).with_profile_id(pid)),
            "OneDrive",
        )
        .await;
        ran += 1;
    }
    assert!(ran > 0, "set at least one AEROFTP_LIVE_CD_*_PROFILE_ID");
}

/// Every provider source but this guard (which names the patterns), as
/// `(file name, source)`.
fn provider_sources() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
    let mut sources: Vec<(String, String)> = std::fs::read_dir(&dir)
        .expect("the providers folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .filter(|path| !path.ends_with("path_resolution_guard.rs"))
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (
                name,
                std::fs::read_to_string(&path).expect("a provider source"),
            )
        })
        .collect();
    sources.sort();
    assert!(sources.len() > 40, "{} sources", sources.len());
    sources
}

/// Every Rust source of the backend, the CLI and the TUI, by its path under
/// `src`, this guard excepted.
fn backend_sources() -> Vec<(String, String)> {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut pending = vec![src.clone()];
    let mut sources = Vec::new();
    while let Some(dir) = pending.pop() {
        for path in std::fs::read_dir(&dir)
            .expect("a source folder")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
        {
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && !path.ends_with("path_resolution_guard.rs")
            {
                let name = path
                    .strip_prefix(&src)
                    .expect("under src")
                    .to_string_lossy()
                    .replace('\\', "/");
                sources.push((name, std::fs::read_to_string(&path).expect("a source")));
            }
        }
    }
    sources.sort();
    assert!(
        sources.iter().any(|(name, _)| name == "bin/aeroftp_cli.rs")
            && sources.iter().any(|(name, _)| name == "cli_tui/app.rs")
            && sources
                .iter()
                .any(|(name, _)| name == "providers/webdav.rs")
            && sources.len() > 300,
        "{} sources",
        sources.len()
    );
    sources
}

/// [`production`] for a source that may have no test module.
fn production_part(source: &str) -> &str {
    [
        "\n#[cfg(test)]\nmod tests {",
        "\r\n#[cfg(test)]\r\nmod tests {",
    ]
    .iter()
    .find_map(|marker| source.find(marker))
    .map_or(source, |at| &source[..at])
}

/// A listing does not move the current folder: `cd` does. Koofr, kDrive and
/// 4shared moved it in `list`, so a relative path listed twice (the CLI's
/// sync doctor lists the root it was given, then walks it) reached
/// `docs/docs`, and a listing of another folder (the overwrite check's
/// destination) left the session there.
#[test]
fn no_provider_listing_moves_the_current_folder() {
    let moves = |line: &str| {
        [
            "self.current_path =",
            "self.current_dir =",
            "self.current_folder_id =",
            "self.current_file_id =",
            "self.current_fld_id =",
        ]
        .iter()
        .any(|needle| line.contains(needle))
    };
    let (mut in_cd, mut in_list) = (0, Vec::new());
    for (file, source) in provider_sources() {
        for (line, function) in sites_where(production_part(&source), moves) {
            // A Zoho cwd entered through a legacy root keeps its logical
            // path, but that path may now name a real folder. Only this
            // guarded identity refresh is allowed; ordinary cwd identity
            // and every provider's path must still remain unchanged.
            let alias_identity_refresh =
                file == "zoho_workdrive.rs"
                    && source.lines().nth(line.saturating_sub(2)).is_some_and(|s| {
                        s.trim() == "if is_current && self.current_is_legacy_alias {"
                    })
                    && source.lines().nth(line - 1).is_some_and(|s| {
                        s.trim() == "self.current_folder_id = resolved.id.clone();"
                    })
                    && source.lines().nth(line).is_some_and(|s| {
                        s.trim() == "self.current_is_legacy_alias = resolved.alias_derived;"
                    });
            match function {
                "cd" => in_cd += 1,
                "list" if !alias_identity_refresh => in_list.push(format!("{file}:{line}")),
                _ => {}
            }
        }
    }
    // The guard sees the current folder moved where it belongs.
    assert!(in_cd > 10, "{in_cd} moves in cd");
    assert!(
        in_list.is_empty(),
        "a listing moves the current folder: {in_list:?}"
    );
}

/// A whitespace trim: `.trim()`, `.trim_start()`, `.trim_end()`, or the
/// function itself handed to a `map` (`str::trim`). `trim_matches` and the
/// other trims that take a pattern are not one: `trim_end_matches('/')` keeps
/// the spaces.
fn trims_whitespace(text: &str) -> bool {
    ["trim", "trim_start", "trim_end"].iter().any(|name| {
        text.match_indices(name).any(|(at, _)| {
            let rest = &text[at + name.len()..];
            match text[..at].chars().next_back() {
                Some('.') => rest.starts_with("()"),
                Some(':') => !rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_'),
                _ => false,
            }
        })
    })
}

/// The statements of a source, each with the line it starts on. A chain
/// written over several lines (`.initial_path` / `.as_deref()` /
/// `.map(str::trim)`) is one statement, which a check line by line misses,
/// and so is a call whose arguments run over several lines (`pick(initial,` /
/// `other).trim()`): a comma ends a statement only outside brackets, where it
/// ends a field or an argument of its own. Comments are not part of a
/// statement (a `.trim()` named in one trims nothing), and a literal is read
/// whole: a bracket inside one (`")"`, `')'`) counts for nothing, and `//`
/// inside one (a URL) is not a comment.
fn statements(source: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    let mut open: Option<(usize, String)> = None;
    let mut depth = 0usize;
    let mut scan = Scan::Code;
    for (index, line) in source.lines().enumerate() {
        let code = code_of(line, &mut scan, &mut depth);
        let code = code.trim();
        if code.is_empty() {
            continue;
        }
        let (_, text) = open.get_or_insert_with(|| (index + 1, String::new()));
        text.push_str(code);
        text.push(' ');
        // A line that ends inside a literal or a comment ends no statement.
        let ends = code.ends_with([';', '{', '}']) || (code.ends_with(',') && depth == 0);
        if scan == Scan::Code && ends {
            found.extend(open.take());
            depth = 0;
        }
    }
    found.extend(open);
    found
}

/// Where the end of a line leaves the scan: in code, or inside a string, a
/// raw string (with its `#`s) or a block comment (with its depth) that runs
/// on to the next line.
#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Code,
    Str,
    RawStr(usize),
    Comment(usize),
}

/// The code of one line: its comments taken out, its string and char
/// literals kept whole. Only a bracket outside a literal changes `depth`.
fn code_of(line: &str, scan: &mut Scan, depth: &mut usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    let starts_word =
        |at: usize| at == 0 || !(chars[at - 1].is_alphanumeric() || chars[at - 1] == '_');
    let mut code = String::new();
    let mut i = 0;
    while i < chars.len() {
        let (c, next) = (chars[i], chars.get(i + 1).copied());
        match *scan {
            Scan::Comment(open) => {
                if (c, next) == ('*', Some('/')) {
                    *scan = if open == 1 {
                        Scan::Code
                    } else {
                        Scan::Comment(open - 1)
                    };
                    i += 2;
                } else if (c, next) == ('/', Some('*')) {
                    *scan = Scan::Comment(open + 1);
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            Scan::Str => {
                code.push(c);
                if c == '\\' {
                    code.extend(next);
                    i += 2;
                    continue;
                }
                if c == '"' {
                    *scan = Scan::Code;
                }
                i += 1;
                continue;
            }
            Scan::RawStr(hashes) => {
                code.push(c);
                i += 1;
                let closing = chars[i..].iter().take(hashes).filter(|&&h| h == '#');
                if c == '"' && closing.count() == hashes {
                    code.extend(&chars[i..i + hashes]);
                    i += hashes;
                    *scan = Scan::Code;
                }
                continue;
            }
            Scan::Code => {}
        }
        match (c, next) {
            ('/', Some('/')) => break,
            ('/', Some('*')) => {
                *scan = Scan::Comment(1);
                i += 2;
                continue;
            }
            ('"', _) => *scan = Scan::Str,
            // `r"..."`, `r#"..."#`, `br"..."`; not a raw identifier (`r#type`).
            ('r', _)
                if starts_word(i)
                    || (i > 0 && matches!(chars[i - 1], 'b' | 'c') && starts_word(i - 1)) =>
            {
                let hashes = chars[i + 1..].iter().take_while(|&&h| h == '#').count();
                if chars.get(i + 1 + hashes) == Some(&'"') {
                    code.extend(&chars[i..i + 2 + hashes]);
                    i += 2 + hashes;
                    *scan = Scan::RawStr(hashes);
                    continue;
                }
            }
            // A char literal (`')'`, `'\''`, `'\u{29}'`); a lifetime (`'a`) is
            // not one and is code.
            ('\'', _) => {
                let end = if next == Some('\\') {
                    chars
                        .get(i + 3..)
                        .and_then(|rest| rest.iter().position(|&q| q == '\''))
                        .map(|at| i + 3 + at)
                } else if chars.get(i + 2) == Some(&'\'') {
                    Some(i + 2)
                } else {
                    None
                };
                if let Some(end) = end {
                    code.extend(&chars[i..=end]);
                    i = end + 1;
                    continue;
                }
            }
            ('(' | '[', _) => *depth += 1,
            (')' | ']', _) => *depth = depth.saturating_sub(1),
            _ => {}
        }
        code.push(c);
        i += 1;
    }
    code
}

#[test]
fn a_call_over_several_lines_is_one_statement() {
    let source = "let a = pick(initial_path,\n    other)\n    .trim();\n\
                  let b = Form {\n    x: one(a,\n        b),\n    y: 2,\n};\n";
    let found: Vec<(usize, String)> = statements(source);
    let texts: Vec<&str> = found.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "let a = pick(initial_path, other) .trim(); ",
            "let b = Form { ",
            "x: one(a, b), ",
            "y: 2, ",
            "}; ",
        ]
    );
    assert_eq!(
        found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [1, 4, 5, 7, 8]
    );
}

/// A comment is not code: `.trim()` named in a trailing comment trimmed
/// nothing and failed the check, and a statement whose line ended in a
/// comment ran on into the next one. `//` in a string (a URL) is not a
/// comment, and a bracket in a literal does not end an argument list early.
#[test]
fn comments_are_left_out_and_literals_read_whole() {
    let texts = |source: &str| -> Vec<String> {
        statements(source)
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    };
    assert_eq!(
        texts("let base = initial_path.trim_end_matches('/'); // was .trim()\nlet b = 2;\n"),
        [
            "let base = initial_path.trim_end_matches('/'); ",
            "let b = 2; "
        ]
    );
    assert_eq!(
        texts("let u = format!(\"https://h/{initial}\"); // .trim()\n"),
        ["let u = format!(\"https://h/{initial}\"); "]
    );
    assert_eq!(
        texts("let a = /* .trim() */ initial;\n/* one\n.trim() */\nlet b = 2;\n"),
        ["let a =  initial; ", "let b = 2; "]
    );
    for (open, literal) in [
        ("pick(", "\")\","),
        ("pick(", "')',"),
        ("pick(", "\"\\\")\","),
        ("pick(", "'\\'',"),
        ("pick(", "r#\"a \")\" b\"#,"),
        ("pick(", "b')',"),
    ] {
        let source = format!("let a = {open}{literal}\n    initial)\n    .trim();\n");
        assert_eq!(
            texts(&source),
            [format!("let a = {open}{literal} initial) .trim(); ")],
            "{literal}"
        );
    }
    // A lifetime is not a char literal; the argument list still closes.
    assert_eq!(
        texts("fn f<'a>(x: &'a str,\n    y: u8) {\nlet z = 1;\n"),
        ["fn f<'a>(x: &'a str, y: u8) { ", "let z = 1; "]
    );
    // A raw string ends at its first quote: its backslash escapes nothing.
    assert_eq!(
        texts("let a = pick(r\"C:\\\",\n    initial);\nlet b = 2;\n"),
        ["let a = pick(r\"C:\\\", initial); ", "let b = 2; "]
    );
    // A string over several lines ends no statement inside it.
    assert_eq!(
        texts("let s = \"a;\nb {\";\nlet t = 1;\n"),
        ["let s = \"a; b {\"; ", "let t = 1; "]
    );
}

/// A path is the name as typed, spaces included, and so is the initial
/// folder of a profile: `/reports ` and `/reports` are two folders. kDrive,
/// Drime, Internxt, Jottacloud and Twake trimmed it on connect, and the
/// session started in the other one; WebDAV did on the root it found under
/// Nextcloud, in a chain over several lines; the CLI did on the profile
/// base, and the TUI on its folder and on the profile it saves. The rclone
/// export, the Zoho folder id, the benchmark's scratch folder and the AI
/// worker's S3 root read it trimmed too.
///
/// Two statements read a trimmed value on purpose, each named here with the
/// text that finds it: an import reads another application's file by that
/// file's rules. Literal crypt anchors are not an exception: their spaces
/// are preserved by both the frontend and the provider.
const TRIMS_ON_PURPOSE: [(&str, &str); 2] = [
    // Dreamweaver's `remoteroot` attribute, read from its site file.
    ("dreamweaver_import.rs", "remoteroot"),
    // rclone's own `remote = base:subpath`, read from its config: the name
    // of the remote, beside the folder it returns.
    (
        "rclone_import.rs",
        "(base.trim().to_string(), initial_path)",
    ),
];

#[test]
fn nothing_trims_the_initial_folder() {
    let trims = |statement: &str| statement.contains("initial") && trims_whitespace(statement);
    for statement in [
        "let initial = initial.trim().to_string();",
        r#"if !initial.trim().is_empty() && initial.trim() != "/" {"#,
        "let user_initial = self .config .initial_path .as_deref() .map(str::trim) .filter(|p| !p.is_empty());",
        "initial_path: form.initial_path.trim_start().to_string(),",
    ] {
        assert!(trims(statement), "{statement}");
    }
    for statement in [
        "let base = initial_path.trim_end_matches('/');",
        "let shown = label.trim();",
        "let initial = initial.to_string();",
    ] {
        assert!(!trims(statement), "{statement}");
    }
    let on_purpose = |file: &str, statement: &str| {
        TRIMS_ON_PURPOSE
            .iter()
            .any(|(name, text)| file.ends_with(name) && statement.contains(text))
    };
    let mut excused = Vec::new();
    let mut found = Vec::new();
    for (file, source) in backend_sources() {
        // A test module of its own: what it trims is a fixture.
        if file.ends_with("tests.rs") {
            continue;
        }
        for (line, statement) in statements(production_part(&source)) {
            if !trims(&statement) {
                continue;
            }
            if on_purpose(&file, &statement) {
                excused.push(file.clone());
            } else {
                found.push(format!("{file}:{line}"));
            }
        }
    }
    assert!(found.is_empty(), "the initial folder is trimmed: {found:?}");
    // Each exception still finds its statement, and only that one.
    excused.sort();
    let mut expected: Vec<String> = TRIMS_ON_PURPOSE
        .iter()
        .map(|(name, _)| name.to_string())
        .collect();
    expected.sort();
    assert_eq!(excused, expected);
}

/// What marks a provider line as reading a URL out of a server's answer: a
/// page link (`@odata.nextLink`, `next_link`, `links.next`, a `next` URL
/// field), a redirect (`Location`), or an upload or download URL or `href`
/// an answer names.
const SERVER_URL_MARKERS: &[&str] = &[
    "@odata.nextLink",
    "next_link",
    "next_url",
    "nextUrl",
    "next: Option<String>",
    "links.next",
    "\"location\"",
    "\"Location\"",
    "header::LOCATION",
    ".href",
    "upload_url",
    "download_url",
    "upload_link",
    "download_link",
];

/// The same scan by pattern, ignoring case, for the spellings a fixed marker
/// misses (`nextPage`, `next_page_url`, `odata.nextLink` without `@`, a
/// `"next"` key): each match is listed by its lowercased text.
const NEXT_PAGE_PATTERN: &str = r#"(?i)next.?(page|link|url|href)|"next""#;

/// Every file directly under `src/providers/` that reads a server-given
/// URL, by marker, and why the token or key it holds cannot go to a host
/// the answer names. The scan reads those files only ([`provider_sources`]):
/// a provider in a folder of its own (`filen/`, `github/`, `gitlab/`,
/// `mega/`, `proton_native/` and the like) is not scanned here. A page
/// URL followed with the account's credential must stay on the configured
/// API's origin ([`super::next_page_on_api_origin`]); every other kind is
/// said here.
const SERVER_URL_SITES: &[(&str, &str, &str)] = &[
    ("b2.rs", "download_url", "returned by b2_authorize_account at the fixed auth endpoint: it is the configured download origin"),
    ("b2.rs", "upload_url", "b2_get_upload_url hands each upload its URL with an upload token valid for that URL only, not the account token"),
    ("cloudinary.rs", "download_url", "built from the configured cloud, checked by validate_download_url, fetched without the API secret"),
    ("cloudinary.rs", "upload_url", "built from the configured API base, never read from an answer"),
    ("dosya.rs", "header::LOCATION", "the presigned storage URL of a download grant: https only (http on loopback for the test double), fetched with no Authorization and no workspace hint, by a client that follows no redirect"),
    ("filelu.rs", "upload_url", "the upload server FileLu names, sent the upload session id the same answer issued, never the API key"),
    ("google_drive.rs", "nextpage", "nextPageToken is asked for in fields: a token sent back to the configured API as pageToken, never a URL"),
    ("google_drive.rs", "next_page", "next_page_token is sent back to the configured API as pageToken, never a URL"),
    ("google_drive.rs", "\"location\"", "the resumable session URI is its own credential: the chunks go to it without the bearer token"),
    ("google_photos.rs", "download_url", "a media baseUrl, fetched without the bearer token"),
    ("google_photos.rs", "next_page", "next_page_token is sent back to PHOTOS_API_BASE as pageToken, never a URL"),
    ("google_photos.rs", "upload_url", "built from PHOTOS_API_BASE, never read from an answer"),
    ("imagekit.rs", "download_url", "checked by validate_download_url, fetched without the private key"),
    ("imagekit.rs", "upload_url", "a fixed endpoint, never read from an answer"),
    ("immich.rs", "next_page", "a page number, parsed as an integer and sent to the configured server"),
    ("immich.rs", "upload_url", "built from the configured server, never read from an answer"),
    ("internxt.rs", "next: Option<String>", "a page cursor, sent to the configured API, never a URL"),
    ("internxt.rs", "upload_url", "a presigned part URL, sent without the account token"),
    ("jottacloud.rs", "upload_url", "built from the configured API base, never read from an answer"),
    ("kdrive.rs", "upload_url", "named by the session start answer and accepted only by chunk_host_allowed: HTTPS, no userinfo, host infomaniak.com or a subdomain; the API token is sent only there"),
    ("mod.rs", "next page", "the refusal message of next_page_on_api_origin"),
    ("mod.rs", "next_page", "next_page_on_api_origin itself, the origin check"),
    ("mega_native.rs", "download_url", "a MEGA storage URL, fetched without credentials (the content is encrypted)"),
    ("mega_native.rs", "upload_url", "a MEGA storage URL, sent without credentials (the content is encrypted)"),
    ("onedrive.rs", "\"Location\"", "a pre-authenticated download URL, fetched without the bearer token"),
    ("onedrive.rs", "header::LOCATION", "the copy monitor's redirect: only checked to name the copied drive item, never fetched"),
    ("onedrive.rs", "@odata.nextLink", "followed with the bearer token: next_page_on_api_origin keeps it on Graph"),
    ("onedrive.rs", "download_url", "@microsoft.graph.downloadUrl is pre-authenticated, fetched without the bearer token"),
    ("onedrive.rs", "nextlink", "the serde rename of @odata.nextLink, followed only through next_page_on_api_origin"),
    ("onedrive.rs", "next_page", "the calls of next_page_on_api_origin that keep nextLink on Graph"),
    ("onedrive.rs", "next_link", "followed with the bearer token: next_page_on_api_origin keeps it on Graph"),
    ("onedrive.rs", "next: Option<String>", "the @odata.nextLink of link_permission_ids, only checked for presence: a listing in part is refused, the link is never requested"),
    ("onedrive.rs", "upload_url", "an upload session URL is pre-authenticated, sent without the bearer token"),
    ("opendrive.rs", "download_link", "kept as metadata or returned as a share link, never requested"),
    ("pcloud.rs", "download_url", "built from the getfilelink host and path, fetched without the auth token"),
    ("redirect_policy.rs", "header::LOCATION", "the redirect policy's own test double"),
    ("s3.rs", "next: Option<String>", "a continuation token, sent to the configured endpoint, never a URL"),
    ("swift.rs", "\"location\"", "a Keystone redirect, followed only on its origin (keystone_redirect_target)"),
    ("twake.rs", "links.next", "followed with the bearer token only as a path on the instance (next_page_path)"),
    ("twake.rs", "next page", "the refusal message of next_page_path"),
    ("twake.rs", "next_page", "next_page_path, which keeps a link to a path on the instance"),
    ("twake.rs", "next: Option<String>", "followed with the bearer token only as a path on the instance (next_page_path)"),
    ("url_text_guard.rs", "\"location\"", "the error-text guard's own table of reviewed log lines: text, never a request"),
    ("uploadcare.rs", "next_page", "the call of next_page_on_api_origin in validate_uploadcare_api_url"),
    ("uploadcare.rs", "next: Option<String>", "followed with the secret key: validate_uploadcare_api_url keeps it on the API origin"),
    ("webdav.rs", ".href", "only the path of an href is used, joined to the configured base; its authority is dropped"),
    ("yandex_disk.rs", ".href", "operation URLs are followed with the OAuth token only on cloud-api.yandex.net (yandex_operation_url); upload and download hrefs are presigned, sent without it, host-checked by validate_yd_url"),
    ("zoho_workdrive.rs", "download_url", "built from the configured download base, never read from an answer"),
    ("zoho_workdrive.rs", "next_page", "next_page_cursor reads only the page[next] cursor of a link, sent to the configured API base"),
    ("zoho_workdrive.rs", "next: Option<String>", "only its page[next] cursor is read and sent to the configured API base"),
    ("zoho_workdrive.rs", "upload_url", "built from the configured upload host, never read from an answer"),
];

/// The scan behind the F9 review: every (file, marker) pair of a top-level
/// provider file that reads a URL out of an answer is in
/// [`SERVER_URL_SITES`] with its
/// reason. The granularity is the pair, not the line: a provider that starts
/// following a server-given URL under a new marker fails here until it says
/// why its credential stays on the configured API, a second use of a marker
/// already listed in that file is covered by the reason given for it, and a
/// listed pair that no longer exists fails too, so the list stays the code's.
#[test]
fn every_server_url_marker_of_a_file_is_listed_with_why_its_credential_stays_home() {
    let pattern = regex::Regex::new(NEXT_PAGE_PATTERN).expect("the pattern");
    let mut found = std::collections::BTreeSet::new();
    for (file, source) in provider_sources() {
        for line in production_part(&source).lines() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for hit in pattern.find_iter(line) {
                found.insert((file.clone(), hit.as_str().to_ascii_lowercase()));
            }
            for marker in SERVER_URL_MARKERS {
                if line.contains(marker) {
                    found.insert((file.clone(), marker.to_string()));
                }
            }
        }
    }
    let listed: std::collections::BTreeSet<(String, String)> = SERVER_URL_SITES
        .iter()
        .map(|(file, marker, _)| (file.to_string(), marker.to_string()))
        .collect();
    assert_eq!(
        listed.len(),
        SERVER_URL_SITES.len(),
        "a site is listed twice"
    );
    assert!(
        SERVER_URL_SITES.iter().all(|(_, _, why)| !why.is_empty()),
        "every site says why"
    );
    let unlisted: Vec<_> = found.difference(&listed).collect();
    let gone: Vec<_> = listed.difference(&found).collect();
    assert!(
        unlisted.is_empty() && gone.is_empty(),
        "server-given URL sites not listed with a reason: {unlisted:?}; listed but no longer in the code: {gone:?}"
    );
}
