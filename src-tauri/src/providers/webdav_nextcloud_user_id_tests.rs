// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! A Nextcloud account signs in with its email as well as with its user id,
//! but the DAV collections are named by the id. Nextcloud 32 to 34 and 35 up
//! to 35.0.3 also take the email in a path; 35.0.4, and 31 and earlier, do
//! not. The fixture answers as 35.0.4 does for the account `alice`, whatever
//! name signed in: 404 under `files/` for a name that is no user id, 404
//! under `trashbin/`, `uploads/` and `versions/` too, 405 on a PROPFIND of
//! the bare address, and 403 for a move whose destination is outside
//! `/remote.php/dav/`.

use std::sync::{Arc, Mutex};

use super::*;

type Seen = Arc<Mutex<Vec<String>>>;

const EMAIL: &str = "alice@example.com";

/// Where the server names the account's user id.
#[derive(Clone, Copy, PartialEq)]
enum Names {
    Principal,
    OcsAlone,
    /// The OCS address takes the question and never answers.
    OcsSilent,
    Nowhere,
}

async fn nextcloud(names: Names) -> (String, Seen, tokio::task::JoinHandle<()>) {
    use axum::http::StatusCode as Code;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files = format!("{base}/remote.php/dav/files/alice/");
    let seen: Seen = Default::default();
    let log = seen.clone();
    let app = axum::Router::new().fallback(axum::routing::any(
        move |request: axum::extract::Request| {
            let (log, files) = (log.clone(), files.clone());
            async move {
                let method = request.method().as_str().to_string();
                let path = decode_one_segment(request.uri().path());
                log.lock().unwrap().push(format!("{method} {path}"));
                let answer = |href: &str, prop: &str| {
                    format!(
                        r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>{href}</d:href><d:propstat><d:prop>{prop}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
                    )
                };
                let folder = "<d:resourcetype><d:collection/></d:resourcetype>";
                let file = r#"<oc:fileid xmlns:oc="http://owncloud.org/ns">7</oc:fileid><d:getcontentlength>3</d:getcontentlength><d:resourcetype/>"#;
                let principal = "<d:current-user-principal><d:href>/remote.php/dav/principals/users/alice/</d:href></d:current-user-principal>";
                let own = ["files", "trashbin", "uploads", "versions"]
                    .iter()
                    .any(|home| path.starts_with(&format!("/remote.php/dav/{home}/alice/")));
                if path == "/ocs/v2.php/apps/files_sharing/api/v1/shares" {
                    let form = axum::body::to_bytes(request.into_body(), 4096).await.unwrap();
                    let form = String::from_utf8(form.to_vec()).unwrap();
                    let shared = form.split('&').find_map(|pair| pair.strip_prefix("path="));
                    let shared = decode_one_segment(shared.unwrap());
                    log.lock().unwrap().push(format!("SHARE {shared}"));
                    let link = r#"{"ocs":{"data":{"url":"https://cloud.example.test/s/abc"}}}"#;
                    return (Code::OK, link.to_string());
                }
                match method.as_str() {
                    "GET" if path == "/ocs/v1.php/cloud/user" && names == Names::OcsSilent => {
                        std::future::pending().await
                    }
                    "GET" if path == "/ocs/v1.php/cloud/user" && names == Names::OcsAlone => (
                        Code::OK,
                        format!(
                            r#"{{"ocs":{{"meta":{{"status":"ok","statuscode":100}},"data":{{"id":"alice","email":"{EMAIL}"}}}}}}"#
                        ),
                    ),
                    "PROPFIND" if path == "/" => (Code::METHOD_NOT_ALLOWED, String::new()),
                    "PROPFIND" if path == "/remote.php/dav/" && names == Names::Principal => {
                        (Code::MULTI_STATUS, answer(&path, &format!("{folder}{principal}")))
                    }
                    "PROPFIND" if path == "/remote.php/webdav/a.txt" => {
                        (Code::MULTI_STATUS, answer(&path, file))
                    }
                    "PROPFIND" if own || path.starts_with("/remote.php/webdav/") => {
                        (Code::MULTI_STATUS, answer(&path, folder))
                    }
                    "MKCOL" if own => (Code::CREATED, String::new()),
                    "MOVE" if own => {
                        let to = request.headers()["destination"].to_str().unwrap();
                        if to.starts_with(&files) {
                            (Code::CREATED, String::new())
                        } else {
                            (Code::FORBIDDEN, String::new())
                        }
                    }
                    _ => (Code::NOT_FOUND, String::new()),
                }
            }
        },
    ));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen, server)
}

fn profile(url: &str, username: &str, provider_id: Option<&str>) -> WebDavProvider {
    WebDavProvider::new(WebDavConfig {
        url: url.to_string(),
        username: username.to_string(),
        password: secrecy::SecretString::from("fixture-password".to_string()),
        initial_path: None,
        provider_id: provider_id.map(str::to_string),
        verify_cert: true,
        anonymous: false,
    })
    .unwrap()
}

const BIG: u64 = 300 * 1024 * 1024;

fn asked(seen: &Seen) -> usize {
    let seen = seen.lock().unwrap();
    seen.iter()
        .filter(|request| {
            request.as_str() == "PROPFIND /remote.php/dav/" || request.contains("/ocs/")
        })
        .count()
}

/// The trash, a chunked upload up to its assembly, and the versions root all
/// speak of `alice`.
async fn account_is_reached(provider: &mut WebDavProvider, case: &str) {
    account_is_reached_at(provider, "/big.bin", case).await;
}

/// The same, for an address where a file of the account is `big`.
async fn account_is_reached_at(provider: &mut WebDavProvider, big: &str, case: &str) {
    let trash = provider.nextcloud_list_trash().await;
    assert!(trash.is_ok(), "{case}: trash: {:?}", trash.err());
    assert!(provider.transfer_optimization_hints().supports_multipart);
    let handle = provider
        .begin_multipart_upload(big, BIG, None, None)
        .await
        .unwrap_or_else(|e| panic!("{case}: begin: {e}"));
    provider
        .complete_multipart_upload(handle, Vec::new())
        .await
        .unwrap_or_else(|e| panic!("{case}: assembly: {e}"));
    assert!(
        provider
            .nextcloud_versions_root()
            .unwrap()
            .ends_with("/remote.php/dav/versions/alice/"),
        "{case}"
    );
}

#[tokio::test]
async fn an_email_login_on_the_bare_address_reaches_the_account_by_its_id() {
    // A custom WebDAV profile and a hosted preset open the same server.
    for (provider_id, ways) in [
        (Some("nextcloud"), 2),
        (Some("owncloud"), 2),
        (Some("tabdigital"), 1),
        (None, 1),
    ] {
        for (names, requests) in [(Names::Principal, 1), (Names::OcsAlone, 2)]
            .into_iter()
            .take(ways)
        {
            let (base, seen, server) = nextcloud(names).await;
            let mut provider = profile(&base, EMAIL, provider_id);
            provider.connect().await.unwrap();
            account_is_reached(&mut provider, &format!("{provider_id:?}")).await;
            assert_eq!(asked(&seen), requests, "once per connection");
            // The paths the profile browses and syncs are the ones it had.
            assert_eq!(provider.server_root.as_deref(), Some("/remote.php/webdav/"));
            assert_eq!(provider.config.username, EMAIL);
            assert_eq!(provider.config.url, base);
            server.abort();
        }
    }
}

/// The legacy root typed in the address is the same case.
#[tokio::test]
async fn an_email_login_on_the_legacy_address_reaches_the_account_by_its_id() {
    let (base, _, server) = nextcloud(Names::Principal).await;
    let url = format!("{base}/remote.php/webdav/");
    let mut provider = profile(&url, EMAIL, Some("nextcloud"));
    provider.connect().await.unwrap();
    account_is_reached(&mut provider, "legacy address").await;
    server.abort();
}

#[tokio::test]
async fn an_email_login_on_the_files_address_finds_its_trash() {
    let (base, seen, server) = nextcloud(Names::Principal).await;
    let url = format!("{base}/remote.php/dav/files/alice/");
    let mut provider = profile(&url, EMAIL, Some("nextcloud"));
    provider.connect().await.unwrap();
    account_is_reached(&mut provider, "files address").await;
    assert_eq!(asked(&seen), 0, "the address names the id");
    server.abort();
}

/// A custom profile with a DAV address typed by hand and no preset: the
/// address says which server it is, so the id is asked there too. The trash
/// was reached at that address by a sign-in with the id before the id was
/// looked up.
#[tokio::test]
async fn a_typed_dav_address_without_a_preset_reaches_the_account_by_its_id() {
    for (root, files) in [
        ("/remote.php/webdav/", "/"),
        ("/remote.php/dav/", "/files/alice/"),
    ] {
        for login in ["alice", EMAIL] {
            let case = format!("{root} as {login}");
            let (base, seen, server) = nextcloud(Names::Principal).await;
            let mut provider = profile(&format!("{base}{root}"), login, None);
            provider.connect().await.unwrap();
            account_is_reached_at(&mut provider, &format!("{files}big.bin"), &case).await;
            assert!(provider.supports_versions(), "{case}");
            // The purge looks in the trash of the same account.
            seen.lock().unwrap().clear();
            let purged = provider.delete_permanent(&format!("{files}a.txt")).await;
            assert!(!purged.unwrap(), "{case}: the trash is empty");
            assert_eq!(
                *seen.lock().unwrap(),
                ["PROPFIND /remote.php/dav/trashbin/alice/trash/"],
                "{case}"
            );
            server.abort();
        }
    }
}

/// ownCloud Infinite Scale answers on the same addresses, names the account in
/// the OCS answer alone, and has no `uploads/`: without a preset that says
/// Nextcloud or ownCloud, a big file keeps going up in one request. Its
/// `/remote.php/dav/` answers 404, so no profile opens there.
#[tokio::test]
async fn a_server_that_only_answers_ocs_is_not_taken_for_nextcloud() {
    for root in ["", "/remote.php/webdav/"] {
        let (base, _, server) = nextcloud(Names::OcsAlone).await;
        let mut provider = profile(&format!("{base}{root}"), EMAIL, None);
        provider.connect().await.unwrap();
        assert!(
            !provider.transfer_optimization_hints().supports_multipart,
            "{root}"
        );
        assert!(!provider.supports_versions(), "{root}");
        server.abort();
    }
}

/// A public link names the file from the account's files root, wherever the
/// profile's address starts: with a folder in it, the bare path would share
/// the file of the same name at the root.
#[tokio::test]
async fn a_public_link_is_for_the_file_the_profile_shows() {
    for (root, path, shared) in [
        ("", "/a b.txt", "/a b.txt"),
        ("/remote.php/webdav/", "/a b.txt", "/a b.txt"),
        ("/remote.php/webdav/Docs/", "/a b.txt", "/Docs/a b.txt"),
        ("/remote.php/dav/", "/files/alice/a b.txt", "/a b.txt"),
        (
            "/remote.php/dav/files/alice/Docs/",
            "/a b.txt",
            "/Docs/a b.txt",
        ),
    ] {
        let (base, seen, server) = nextcloud(Names::Principal).await;
        let mut provider = profile(&format!("{base}{root}"), EMAIL, None);
        provider.connect().await.unwrap();
        provider
            .nextcloud_create_share(path, ShareLinkOptions::default())
            .await
            .unwrap();
        assert_eq!(
            seen.lock().unwrap().last().unwrap(),
            &format!("SHARE {shared}"),
            "{root}"
        );
        server.abort();
    }
}

/// An anonymous connection has no account to ask about: what needs an id is
/// not offered, so a big file goes up in one request. An address that names
/// the id keeps what it offers.
#[tokio::test]
async fn an_anonymous_connection_is_offered_no_chunked_upload_it_cannot_begin() {
    for (root, chunked) in [("", false), ("/remote.php/dav/files/alice/", true)] {
        let (base, seen, server) = nextcloud(Names::Principal).await;
        let mut provider = profile(&format!("{base}{root}"), "", Some("nextcloud"));
        provider.config.anonymous = true;
        provider.connect().await.unwrap();
        assert_eq!(asked(&seen), 0, "{root}");
        let hints = provider.transfer_optimization_hints();
        assert_eq!(hints.supports_multipart, chunked, "{root}");
        let begun = provider.begin_multipart_upload("/big.bin", BIG, None, None);
        assert_eq!(begun.await.is_ok(), chunked, "{root}");
        server.abort();
    }
}

/// MCP and the CLI cut an error at 200 characters: the address to use stays.
#[test]
fn the_unknown_user_id_error_survives_the_cut_whole() {
    let provider = profile("https://cloud.example.com", EMAIL, Some("nextcloud"));
    let error = provider.nextcloud_user_segment().unwrap_err().to_string();
    assert!(error.len() < 200, "{}: {error}", error.len());
    assert_eq!(crate::providers::sanitize_plain_error(&error), error);
    assert!(
        error.contains("https://<server>/remote.php/dav/files/<user id>/"),
        "{error}"
    );
}

/// The control: signing in with the id works, and asks the server nothing more.
#[tokio::test]
async fn a_login_with_the_user_id_needs_no_lookup() {
    let (base, seen, server) = nextcloud(Names::Principal).await;
    let mut provider = profile(&base, "alice", Some("nextcloud"));
    provider.connect().await.unwrap();
    account_is_reached(&mut provider, "user id").await;
    assert_eq!(asked(&seen), 0);
    server.abort();
}

/// The question is part of the connect, so a server that leaves it without an
/// answer does not hold the connect up for as long as a download may take.
#[tokio::test]
async fn a_silent_account_lookup_does_not_hold_up_the_connect() {
    let (base, seen, server) = nextcloud(Names::OcsSilent).await;
    let mut provider = profile(&base, EMAIL, Some("nextcloud"));
    provider.metadata_timeout = std::time::Duration::from_secs(1);
    tokio::time::timeout(std::time::Duration::from_secs(20), provider.connect())
        .await
        .expect("the lookup has a limit")
        .unwrap();
    assert_eq!(asked(&seen), 2);
    assert!(!provider.transfer_optimization_hints().supports_multipart);
    server.abort();
}

/// A server that names no id: files still open and upload in one request, and
/// what needs the id is refused before any request is sent.
#[tokio::test]
async fn an_unknown_user_id_is_never_guessed() {
    let (base, seen, server) = nextcloud(Names::Nowhere).await;
    let mut provider = profile(&base, EMAIL, Some("nextcloud"));
    provider.connect().await.unwrap();
    assert!(!provider.transfer_optimization_hints().supports_multipart);
    seen.lock().unwrap().clear();
    let refusals = [
        provider.nextcloud_list_trash().await.err(),
        provider.nextcloud_restore_trash("a.d1").await.err(),
        provider.nextcloud_delete_trash_item("a.d1").await.err(),
        provider.nextcloud_empty_trash().await.err(),
        provider.nextcloud_versions_root().err(),
    ];
    for refusal in refusals {
        let refusal = refusal.expect("refused").to_string();
        assert!(refusal.contains("user id"), "{refusal}");
        assert!(!refusal.contains(EMAIL), "{refusal}");
    }
    assert!(provider
        .begin_multipart_upload("/big.bin", BIG, None, None)
        .await
        .is_err());
    assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());
    server.abort();
}

/// The versions of a file name the missing id as the reason. The server's 404
/// for a name that is no id reads as its answer with the Versions app off.
#[tokio::test]
async fn versions_without_a_user_id_do_not_blame_the_versions_app() {
    let (base, _, server) = nextcloud(Names::Nowhere).await;
    let mut provider = profile(&base, EMAIL, Some("nextcloud"));
    provider.connect().await.unwrap();
    let refusal = provider.list_versions("/a.txt").await.unwrap_err();
    let refusal = refusal.to_string();
    assert!(!refusal.contains("app is off"), "{refusal}");
    assert!(refusal.contains("user id"), "{refusal}");
    server.abort();
}

#[test]
fn a_principal_answer_names_one_user_id_or_none() {
    let answer = |prop: &str| {
        format!(
            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:x="urn:x"><d:response><d:href>/remote.php/dav/</d:href><d:propstat><d:prop>{prop}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
        )
    };
    let principal = |href: &str| {
        nextcloud_principal_id(&answer(&format!(
            "<d:current-user-principal><d:href>{href}</d:href></d:current-user-principal>"
        )))
    };
    for (href, id) in [
        ("/remote.php/dav/principals/users/alice/", Some("alice")),
        (
            "/cloud/remote.php/dav/principals/users/a%20b%40c.it/",
            Some("a b@c.it"),
        ),
        (
            "https://c.test/remote.php/dav/principals/users/o&apos;hara",
            Some("o'hara"),
        ),
        ("/remote.php/dav/principals/users/a%2Fb/", None),
        ("/remote.php/dav/principals/users/%2E%2E/", None),
        ("/remote.php/dav/principals/users/a%5Cb/", None),
        ("/remote.php/dav/principals/users/a%0Ab/", None),
        ("/remote.php/dav/principals/users/", None),
        ("/remote.php/dav/principals/users/alice/extra/", None),
        ("/remote.php/dav/principals/groups/alice/", None),
    ] {
        assert_eq!(principal(href).as_deref(), id, "{href}");
    }
    for prop in [
        "<d:current-user-principal><d:unauthenticated/></d:current-user-principal>",
        "<x:current-user-principal><d:href>/principals/users/alice/</d:href></x:current-user-principal>",
        "<d:owner><d:href>/principals/users/alice/</d:href></d:owner>",
        "<d:current-user-principal><d:href>/principals/users/alice/</d:href><d:href>/principals/users/bob/</d:href></d:current-user-principal>",
    ] {
        assert_eq!(nextcloud_principal_id(&answer(prop)), None, "{prop}");
    }
    // The status of a propstat is that of its properties: an id under a
    // refusal is not one, and does not stand in the way of one that is.
    let named = |user: &str, status: &str| {
        format!("<d:propstat><d:prop><d:current-user-principal><d:href>/principals/users/{user}/</d:href></d:current-user-principal></d:prop>{status}</d:propstat>")
    };
    let id = |propstats: &str| {
        nextcloud_principal_id(&format!(
            r#"<d:multistatus xmlns:d="DAV:"><d:response>{propstats}</d:response></d:multistatus>"#
        ))
    };
    let ok = "<d:status>HTTP/1.1 200 OK</d:status>";
    for refused in [
        "<d:status>HTTP/1.1 403 Forbidden</d:status>",
        "<d:status>HTTP/1.1 500 Internal Server Error</d:status>",
        "<d:status>HTTP/1.1 200 OK</d:status><d:status>HTTP/1.1 403 Forbidden</d:status>",
        "",
    ] {
        let bob = named("bob", refused);
        let alice = named("alice", ok);
        assert_eq!(id(&bob), None, "{refused}");
        for both in [format!("{alice}{bob}"), format!("{bob}{alice}")] {
            assert_eq!(id(&both).as_deref(), Some("alice"), "{refused}");
        }
    }
    assert_eq!(nextcloud_ocs_id(r#"{"ocs":{"data":{"id":".."}}}"#), None);
    assert_eq!(nextcloud_ocs_id(r#"{"ocs":{"data":[]}}"#), None);
}
