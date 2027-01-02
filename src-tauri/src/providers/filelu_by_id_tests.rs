//! What each operation does to the other folder when two differ only in case,
//! and to a file whose name the upload changes.
//!
//! The double keeps an account and answers as FileLu did on 2027-01-02: the
//! `/apiv2` calls look a folder up by its path without regard to case, the
//! `/api` ones take a folder id or a file code, `file/list` answers files of
//! the whole account for an id it does not know (and for the root), a trashed
//! folder still answers by its id, and the upload alone changes names and
//! turns a file with a name already there into a new version of it.

use super::super::atomic_write::{ResumableFile, ResumeSource};
use super::super::multi_thread::RangeSourceFingerprint;
use super::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct Folder {
    id: u64,
    name: String,
    parent: u64,
    trashed: bool,
}

struct File {
    code: String,
    name: String,
    folder: u64,
    content: String,
    /// The earlier contents, oldest first.
    versions: Vec<String>,
    trashed: bool,
}

#[derive(Default)]
struct Account {
    folders: Vec<Folder>,
    files: Vec<File>,
    made: u64,
    /// Every call but the lookups, as `path?query`, and the range of every
    /// download as `/dl <range>`.
    calls: Vec<String>,
    /// `file/list` no longer knows any folder id.
    file_list_lost_its_ids: bool,
    /// What `folder/list` says the files of a folder are, when not its own.
    misstated_files: Option<(u64, Value)>,
    /// Done once, right after `folder/list` answered for this folder id.
    after_listing: Option<(u64, AfterListing)>,
    /// `file/remove` does its work and answers an error.
    remove_loses_its_answer: bool,
}

type AfterListing = Box<dyn FnOnce(&mut Account) + Send>;

type Shared = Arc<Mutex<Account>>;

impl Account {
    fn next(&mut self) -> u64 {
        self.made += 1;
        100 + self.made
    }

    /// The live folder at `path`, by its exact name or, as `/apiv2` does, the
    /// first that matches without regard to case.
    fn folder(&self, path: &str, exact: bool) -> Option<u64> {
        let mut at = 0;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            at = self
                .folders
                .iter()
                .find(|f| {
                    let same = if exact {
                        f.name == name
                    } else {
                        f.name.to_lowercase() == name.to_lowercase()
                    };
                    f.parent == at && !f.trashed && same
                })?
                .id;
        }
        Some(at)
    }

    fn add_folder(&mut self, parent: u64, name: &str) -> u64 {
        let id = self.next();
        self.folders.push(Folder {
            id,
            name: name.into(),
            parent,
            trashed: false,
        });
        id
    }

    fn add_file(&mut self, folder: u64, name: &str, content: &str) -> String {
        let code = format!("code{}", self.next());
        self.files.push(File {
            code: code.clone(),
            name: name.into(),
            folder,
            content: content.into(),
            versions: Vec::new(),
            trashed: false,
        });
        code
    }

    fn file(&mut self, code: &str) -> Option<&mut File> {
        self.files.iter_mut().find(|f| f.code == code)
    }

    fn code(&self, path: &str) -> String {
        let (folder, name) = path.rsplit_once('/').unwrap();
        let folder = self.folder(folder, true).unwrap();
        let file = self
            .files
            .iter()
            .find(|f| f.folder == folder && f.name == name && !f.trashed);
        file.unwrap().code.clone()
    }

    /// Every live folder and file with its content, sorted.
    fn tree(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut open = vec![(0, String::new())];
        while let Some((id, path)) = open.pop() {
            for folder in self.folders.iter().filter(|f| f.parent == id && !f.trashed) {
                out.push(format!("{path}/{}/", folder.name));
                open.push((folder.id, format!("{path}/{}", folder.name)));
            }
            for file in self.files.iter().filter(|f| f.folder == id && !f.trashed) {
                out.push(format!("{path}/{}={}", file.name, file.content));
            }
        }
        out.sort();
        out
    }

    fn rows(&self, folder: Option<u64>, sizes: bool) -> Vec<Value> {
        self.files
            .iter()
            .filter(|f| !f.trashed && folder.is_none_or(|id| f.folder == id))
            .map(|f| {
                let mut row = json!({"name": f.name, "file_code": f.code,
                    "fld_id": f.folder.to_string(), "uploaded": "2027-01-02 01:18:20"});
                if sizes {
                    row["size"] = json!(f.content.len().to_string());
                }
                row
            })
            .collect()
    }

    fn folder_rows(&self, parent: u64) -> Vec<Value> {
        self.folders
            .iter()
            .filter(|f| f.parent == parent && !f.trashed)
            .map(|f| json!({"name": f.name, "fld_id": f.id}))
            .collect()
    }

    /// The file a `/apiv2` call names by path.
    fn file_by_path(&self, path: &str) -> Option<String> {
        let (folder, name) = path.rsplit_once('/')?;
        let folder = self.folder(folder, false)?;
        self.files
            .iter()
            .find(|f| f.folder == folder && f.name == name && !f.trashed)
            .map(|f| f.code.clone())
    }

    fn upload(&mut self, body: &str) -> Value {
        let part = |name: &str| {
            let start = body.find(&format!("name=\"{name}\"")).unwrap();
            let data = start + body[start..].find("\r\n\r\n").unwrap() + 4;
            let end = data + body[data..].find("\r\n--").unwrap();
            (body[start..data].to_string(), body[data..end].to_string())
        };
        let folder = part("to_folder").1.parse().unwrap();
        let (head, content) = part("file_0");
        let sent = if let Some((_, rest)) = head.split_once("filename*=utf-8''") {
            let encoded = rest.split(['\r', ';']).next().unwrap();
            let url = reqwest::Url::parse(&format!("http://x/?n={encoded}")).unwrap();
            let name = url.query_pairs().next().unwrap().1.into_owned();
            name
        } else {
            let rest = head.split_once("filename=\"").unwrap().1;
            rest.split('"').next().unwrap().to_string()
        };
        // NFC as FileLu, and a change nobody has measured.
        use unicode_normalization::UnicodeNormalization;
        let stored = sent.nfc().collect::<String>().replace('~', "-");
        let code = self.add_file(folder, &stored, &content);
        let twin = self
            .files
            .iter()
            .position(|f| f.folder == folder && f.name == stored && !f.trashed && f.code != code);
        if let Some(at) = twin {
            let old = self.files.remove(at);
            let new = self.file(&code).unwrap();
            new.versions = old.versions;
            new.versions.push(old.content);
        }
        json!([{"file_code": code, "file_status": "OK"}])
    }

    fn answer(
        &mut self,
        origin: &str,
        path: &str,
        q: &HashMap<String, String>,
        body: &str,
    ) -> Value {
        let ok = json!({"status": 200, "msg": "OK"});
        let gone = json!({"status": 404, "msg": "No file found in specified folder"});
        let result = |value: Value| json!({"status": 200, "msg": "OK", "result": value});
        let number = |key: &str| q.get(key).and_then(|v| v.parse::<u64>().ok());
        let code = q.get("file_code").cloned().unwrap_or_default();
        match path {
            "/apiv2/folder/list" => match self.folder(&q["folder_path"], false) {
                Some(id) => result(json!({"files": self.rows(Some(id), true),
                    "folders": self.folder_rows(id)})),
                None => json!({"status": 404, "msg": "Folder not found"}),
            },
            "/apiv2/file/direct_link" => match self.file_by_path(&q["file_path"]) {
                Some(code) => result(json!({"url": format!("{origin}/dl/{code}")})),
                None => gone,
            },
            "/apiv2/file/set_folder" => {
                let to = self.folder(&q["destination_folder_path"], false);
                match (self.file_by_path(&q["file_path"]), to) {
                    (Some(code), Some(to)) => {
                        self.file(&code).unwrap().folder = to;
                        ok
                    }
                    _ => gone,
                }
            }
            "/api/folder/list" => {
                let id = number("fld_id").unwrap();
                if id != 0 && !self.folders.iter().any(|f| f.id == id) {
                    return json!({"status": 403, "msg": "Folder not exist or not yours"});
                }
                let mut files = json!(self.rows(Some(id), false));
                let total = files.as_array().unwrap().len();
                if let Some((_, other)) = self.misstated_files.as_ref().filter(|m| m.0 == id) {
                    files = other.clone();
                }
                let folders = self.folder_rows(id);
                if self.after_listing.as_ref().is_some_and(|then| then.0 == id) {
                    (self.after_listing.take().unwrap().1)(self);
                }
                result(json!({"files": files, "folders": folders, "total_files": total}))
            }
            "/api/file/list" => {
                let id = number("fld_id").filter(|id| {
                    !self.file_list_lost_its_ids && self.folders.iter().any(|f| f.id == *id)
                });
                result(json!({"files": self.rows(id, true), "results_total": 723}))
            }
            "/api/file/info" => {
                let rows: Vec<_> = code
                    .split(',')
                    .map(|code| match self.files.iter().find(|f| f.code == code) {
                        Some(f) => json!({"filecode": code, "status": 200,
                            "size": f.content.len().to_string()}),
                        None => json!({"filecode": code, "status": 404}),
                    })
                    .collect();
                result(json!(rows))
            }
            "/api/file/direct_link" => match self.file(&code) {
                Some(f) => result(json!({"url": format!("{origin}/dl/{}", f.code)})),
                None => gone,
            },
            "/api/file/clone" => {
                let source = self.file(&code).unwrap();
                let (folder, name) = (source.folder, source.name.clone());
                let content = source.content.clone();
                let clone = self.add_file(folder, &name, &content);
                result(json!({"filecode": clone}))
            }
            "/api/file/versions" => match self.file(&code) {
                Some(f) if !f.trashed => {
                    let versions: Vec<_> = f
                        .versions
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            json!({"code": format!("v{i}"), "version": i + 1,
                            "size": v.len(), "uploaded": "2027-01-01 23:42:59"})
                        })
                        .collect();
                    result(json!({"versions": versions}))
                }
                _ => gone,
            },
            "/api/upload/server" => json!({"status": 200, "sess_id": "s", "result":
                format!("{origin}/up")}),
            "/up" => self.upload(body),
            "/api/folder/create" => {
                let id = self.add_folder(number("parent_id").unwrap(), &q["name"]);
                result(json!({"fld_id": id}))
            }
            _ if path.starts_with("/api/folder/") => {
                let id = number("fld_id").unwrap();
                let folder = self.folders.iter_mut().find(|f| f.id == id).unwrap();
                match path {
                    "/api/folder/rename" => folder.name = q["name"].clone(),
                    "/api/folder/move" => folder.parent = number("dest_fld_id").unwrap(),
                    "/api/folder/delete" => folder.trashed = true,
                    _ => panic!("{path}"),
                }
                ok
            }
            _ => {
                let Some(file) = self.file(&code) else {
                    return gone;
                };
                match path {
                    "/api/file/remove" => file.trashed = true,
                    "/api/file/rename" => file.name = q["name"].clone(),
                    "/api/file/set_folder" => file.folder = number("fld_id").unwrap(),
                    "/api/file/only_me" | "/api/file/set_password" => (),
                    _ => panic!("{path}"),
                }
                if self.remove_loses_its_answer && path == "/api/file/remove" {
                    return json!({"status": 500});
                }
                ok
            }
        }
    }
}

/// A connected provider on a double of `account`, and the double's address.
async fn provider_on(account: Account) -> (FileLuProvider, Shared, String) {
    let account: Shared = Arc::new(Mutex::new(account));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (shared, base) = (Arc::clone(&account), origin.clone());
    let app = axum::Router::new().fallback(axum::routing::any(
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: axum::body::Bytes| {
            let mut account = shared.lock().unwrap();
            let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
            let pairs = url
                .query_pairs()
                .into_owned()
                .filter(|(key, _)| key != "key");
            let query: HashMap<String, String> = pairs.collect();
            let path = url.path().to_string();
            let mut answer = axum::http::Response::builder().header("ETag", "\"same\"");
            let text = if let Some(code) = path.strip_prefix("/dl/") {
                let content = account.file(code).unwrap().content.clone();
                let range = headers
                    .get("range")
                    .map(|r| r.to_str().unwrap().to_string());
                account.calls.push(format!("/dl {range:?}"));
                match range {
                    Some(range) => {
                        let from = range.trim_start_matches("bytes=").trim_end_matches('-');
                        let from: usize = from.parse().unwrap();
                        let (last, len) = (content.len() - 1, content.len());
                        answer = answer
                            .status(206)
                            .header("Content-Range", format!("bytes {from}-{last}/{len}"));
                        content[from..].to_string()
                    }
                    None => content,
                }
            } else {
                if !path.ends_with("/list") && path != "/api/file/info" {
                    let shown = url.query().unwrap_or("").replace("key=k&", "");
                    account.calls.push(format!("{path}?{shown}"));
                }
                let body = String::from_utf8_lossy(&body);
                account.answer(&base, &path, &query, &body).to_string()
            };
            let answer = answer.body(axum::body::Body::from(text)).unwrap();
            async move { answer }
        },
    ));
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    let mut provider = FileLuProvider::new(FileLuConfig {
        api_key: secrecy::SecretString::from("k".to_string()),
        initial_path: None,
    });
    provider.connected = true;
    provider.api_origin_override = Some(origin.clone());
    (provider, account, origin)
}

const TWINS: [&str; 7] = [
    "/Docs/",
    "/Docs/a.txt=UPPER-content",
    "/docs/",
    "/docs/a.txt=lower",
    "/docs/z.txt=only-lower",
    "/other/",
    "/other/new.txt=new",
];

/// An account with [`TWINS`]: `Docs`, which a lookup by path finds first, and
/// `docs`.
async fn twins() -> (FileLuProvider, Shared, String) {
    let mut account = Account::default();
    let upper = account.add_folder(0, "Docs");
    let lower = account.add_folder(0, "docs");
    let other = account.add_folder(0, "other");
    account.add_file(upper, "a.txt", "UPPER-content");
    account.add_file(lower, "a.txt", "lower");
    account.add_file(lower, "z.txt", "only-lower");
    account.add_file(other, "new.txt", "new");
    assert_eq!(account.tree(), TWINS, "setup");
    provider_on(account).await
}

/// [`TWINS`] without `gone` and with `come`.
fn twins_but(gone: &[&str], come: &[&str]) -> Vec<String> {
    let kept = TWINS.iter().filter(|row| !gone.contains(row));
    let mut tree: Vec<_> = kept.chain(come).map(|row| row.to_string()).collect();
    tree.sort();
    tree
}

fn local_file(content: &str) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), content).unwrap();
    file
}

#[tokio::test]
async fn a_read_answers_the_folder_asked_for() {
    let (mut p, _, _) = twins().await;
    assert_eq!(p.download_to_bytes("/docs/a.txt").await.unwrap(), b"lower");
    assert_eq!(
        p.download_to_bytes("/Docs/a.txt").await.unwrap(),
        b"UPPER-content"
    );
    let dir = tempfile::tempdir().unwrap();
    for resume in [false, true] {
        let local = dir.path().join(format!("a{resume}.txt"));
        let to = local.to_str().unwrap();
        if resume {
            p.resume_download("/docs/a.txt", to, 0, None).await.unwrap();
        } else {
            p.download("/docs/a.txt", to, None).await.unwrap();
        }
        assert_eq!(std::fs::read(&local).unwrap(), b"lower");
    }
    for (folder, names) in [("/docs", vec!["a.txt", "z.txt"]), ("/Docs", vec!["a.txt"])] {
        let listed = p.list(folder).await.unwrap();
        let listed: Vec<_> = listed.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(listed, names, "{folder}");
    }
    assert_eq!(p.stat("/docs/a.txt").await.unwrap().size, 5);
    assert!(!p.exists("/Docs/z.txt").await.unwrap());
}

#[tokio::test]
async fn a_delete_takes_the_file_of_the_folder_asked_for() {
    let (mut p, account, _) = twins().await;
    p.delete("/docs/a.txt").await.unwrap();
    let left = twins_but(&["/docs/a.txt=lower"], &[]);
    assert_eq!(account.lock().unwrap().tree(), left);
}

#[tokio::test]
async fn a_folder_delete_takes_only_that_folder() {
    let (mut p, account, _) = twins().await;
    assert!(p.rmdir("/docs").await.is_err(), "it holds files");
    assert_eq!(account.lock().unwrap().tree(), TWINS);
    p.rmdir_recursive("/docs").await.unwrap();
    let gone = ["/docs/", "/docs/a.txt=lower", "/docs/z.txt=only-lower"];
    assert_eq!(account.lock().unwrap().tree(), twins_but(&gone, &[]));
}

#[tokio::test]
async fn a_move_out_of_a_twin_takes_its_own_file() {
    let (mut p, account, _) = twins().await;
    p.rename("/docs/a.txt", "/other/a.txt").await.unwrap();
    let after = twins_but(&["/docs/a.txt=lower"], &["/other/a.txt=lower"]);
    assert_eq!(account.lock().unwrap().tree(), after);
}

#[tokio::test]
async fn a_move_into_a_twin_lands_in_it() {
    let (mut p, account, _) = twins().await;
    p.rename("/other/new.txt", "/docs/new.txt").await.unwrap();
    let after = twins_but(&["/other/new.txt=new"], &["/docs/new.txt=new"]);
    assert_eq!(account.lock().unwrap().tree(), after);
}

#[tokio::test]
async fn a_rename_in_a_twin_names_its_own_file() {
    let (mut p, account, _) = twins().await;
    p.rename("/docs/a.txt", "/docs/b.txt").await.unwrap();
    let after = twins_but(&["/docs/a.txt=lower"], &["/docs/b.txt=lower"]);
    assert_eq!(account.lock().unwrap().tree(), after);
}

#[tokio::test]
async fn a_replace_in_a_twin_replaces_its_own_file() {
    let (mut p, account, _) = twins().await;
    p.replace("/other/new.txt", "/docs/a.txt").await.unwrap();
    let gone = ["/docs/a.txt=lower", "/other/new.txt=new"];
    let after = twins_but(&gone, &["/docs/a.txt=new"]);
    assert_eq!(account.lock().unwrap().tree(), after);
}

#[tokio::test]
async fn a_copy_from_a_twin_copies_its_own_file() {
    let (mut p, account, _) = twins().await;
    let copied = p.server_side_copy("/docs/a.txt", "/other/c.txt").await;
    copied.unwrap();
    let after = twins_but(&[], &["/other/c.txt=lower"]);
    assert_eq!(account.lock().unwrap().tree(), after);
}

#[tokio::test]
async fn a_share_link_opens_the_file_of_the_folder_asked_for() {
    let (mut p, account, _) = twins().await;
    let options = ShareLinkOptions::default();
    let link = p.create_share_link("/docs/a.txt", options).await.unwrap();
    let code = account.lock().unwrap().code("/docs/a.txt");
    assert!(link.url.ends_with(&code), "{} is not {code}", link.url);
}

#[tokio::test]
async fn an_upload_into_a_twin_replaces_its_own_file_and_keeps_the_version() {
    let (mut p, account, _) = twins().await;
    let local = local_file("newer");
    let from = local.path().to_str().unwrap();
    p.upload(from, "/docs/a.txt", None).await.unwrap();
    let after = twins_but(&["/docs/a.txt=lower"], &["/docs/a.txt=newer"]);
    let mut account = account.lock().unwrap();
    assert_eq!(account.tree(), after);
    let code = account.code("/docs/a.txt");
    assert_eq!(account.file(&code).unwrap().versions, ["lower"]);
}

/// A file named with separate accents became a new version of the one with
/// the joined name, and the copy, taken for a stray one, went to the trash
/// with it: neither was left.
#[tokio::test]
async fn a_name_in_nfd_is_refused_before_anything_is_sent() {
    let mut account = Account::default();
    let folder = account.add_folder(0, "d");
    account.add_file(folder, "caff\u{e8}.txt", "uno");
    let (mut p, account, _) = provider_on(account).await;
    let local = local_file("due-due");
    let from = local.path().to_str().unwrap();
    let refused = p.upload(from, "/d/caffe\u{300}.txt", None).await;
    assert!(
        matches!(refused, Err(ProviderError::InvalidPath(_))),
        "{refused:?}"
    );
    let account = account.lock().unwrap();
    assert_eq!(account.tree(), ["/d/", "/d/caff\u{e8}.txt=uno"]);
    assert!(account.calls.is_empty(), "{:?}", account.calls);
}

/// The same loss through a change nobody has measured: the upload says what
/// happened to the file that had the name, and removes nothing.
#[tokio::test]
async fn an_unknown_name_change_onto_a_file_removes_nothing() {
    let mut account = Account::default();
    let folder = account.add_folder(0, "d");
    account.add_file(folder, "a-.txt", "before");
    let (mut p, account, _) = provider_on(account).await;
    let local = local_file("after");
    let from = local.path().to_str().unwrap();
    let error = p.upload(from, "/d/a~.txt", None).await.unwrap_err();
    assert!(error.to_string().contains("among its versions"), "{error}");
    let mut account = account.lock().unwrap();
    assert_eq!(account.tree(), ["/d/", "/d/a-.txt=after"]);
    let code = account.code("/d/a-.txt");
    assert_eq!(account.file(&code).unwrap().versions, ["before"]);
    assert!(!account.calls.iter().any(|c| c.contains("file/remove")));
}

#[tokio::test]
async fn an_unknown_name_change_onto_nothing_trashes_the_copy() {
    let mut account = Account::default();
    account.add_folder(0, "d");
    let (mut p, account, _) = provider_on(account).await;
    let local = local_file("after");
    let from = local.path().to_str().unwrap();
    let error = p.upload(from, "/d/a~.txt", None).await.unwrap_err();
    assert!(
        error.to_string().contains("moved to the FileLu trash"),
        "{error}"
    );
    assert_eq!(account.lock().unwrap().tree(), ["/d/"]);
}

/// Our own change is seen at once, under both names.
#[tokio::test]
async fn a_renamed_folder_is_read_under_its_new_name_only() {
    let (mut p, _, _) = twins().await;
    assert_eq!(p.list("/docs").await.unwrap().len(), 2);
    assert_eq!(p.stat("/docs/a.txt").await.unwrap().size, 5);
    p.rename("/docs", "/papers").await.unwrap();
    assert_eq!(
        p.download_to_bytes("/papers/a.txt").await.unwrap(),
        b"lower"
    );
    for old in ["/docs", "/docs/a.txt"] {
        let stat = p.stat(old).await;
        assert!(matches!(stat, Err(ProviderError::NotFound(_))), "{stat:?}");
    }
    let read = p.download_to_bytes("/docs/a.txt").await;
    assert!(matches!(read, Err(ProviderError::NotFound(_))), "{read:?}");
    let list = p.list("/docs").await;
    assert!(matches!(list, Err(ProviderError::NotFound(_))), "{list:?}");
}

/// A provider that has just read `/work`, which someone else then put in the
/// trash, where it still answers by its id, and made again with `holds`.
async fn work_made_again(holds: &[&str]) -> (FileLuProvider, Shared) {
    let mut account = Account::default();
    let old = account.add_folder(0, "work");
    let other = account.add_folder(0, "other");
    account.add_file(other, "new.txt", "new");
    let (mut p, account, _) = provider_on(account).await;
    assert!(p.list("/work").await.unwrap().is_empty());
    {
        let mut account = account.lock().unwrap();
        account
            .folders
            .iter_mut()
            .find(|f| f.id == old)
            .unwrap()
            .trashed = true;
        let new = account.add_folder(0, "work");
        for name in holds {
            account.add_file(new, name, "kept");
        }
    }
    (p, account)
}

#[tokio::test]
async fn a_change_goes_to_the_folder_that_is_there_now() {
    let local = local_file("x");
    let from = local.path().to_str().unwrap();
    let other = ["/other/", "/other/new.txt=new", "/work/"];

    let (mut p, account) = work_made_again(&[]).await;
    p.upload(from, "/work/up.txt", None).await.unwrap();
    let tree = account.lock().unwrap().tree();
    assert_eq!(tree, [&other[..], &["/work/up.txt=x"]].concat());

    let (mut p, account) = work_made_again(&[]).await;
    p.rename("/other/new.txt", "/work/new.txt").await.unwrap();
    let tree = account.lock().unwrap().tree();
    assert_eq!(tree, ["/other/", "/work/", "/work/new.txt=new"]);

    let (mut p, account) = work_made_again(&[]).await;
    p.mkdir("/work/sub").await.unwrap();
    let tree = account.lock().unwrap().tree();
    assert_eq!(tree, [&other[..], &["/work/sub/"]].concat());

    // Empty when it was read, no longer now.
    let (mut p, account) = work_made_again(&["keep.txt"]).await;
    assert!(p.rmdir("/work").await.is_err());
    let tree = account.lock().unwrap().tree();
    assert_eq!(tree, [&other[..], &["/work/keep.txt=kept"]].concat());

    let (mut p, account) = work_made_again(&["keep.txt"]).await;
    p.rmdir_recursive("/work").await.unwrap();
    let tree = account.lock().unwrap().tree();
    assert_eq!(tree, ["/other/", "/other/new.txt=new"]);
}

/// `file/list` answers an id it does not know with files of the whole
/// account: nothing is done with any of them.
#[tokio::test]
async fn files_of_another_folder_stop_the_operation() {
    let (mut p, account, _) = twins().await;
    account.lock().unwrap().file_list_lost_its_ids = true;
    for outcome in [
        p.list("/docs").await.map(drop),
        p.list_for_display("/docs").await.map(drop),
        p.download_to_bytes("/docs/a.txt").await.map(drop),
        p.delete("/docs/a.txt").await,
        p.rename("/docs/a.txt", "/other/a.txt").await,
    ] {
        let error = outcome.unwrap_err().to_string();
        assert!(error.contains("files of another one"), "{error}");
    }
    let account = account.lock().unwrap();
    assert_eq!(account.tree(), TWINS);
    assert!(account.calls.is_empty(), "{:?}", account.calls);
}

/// Who can see a file is said only when FileLu says it.
#[tokio::test]
async fn a_visibility_that_is_not_stated_is_not_known() {
    let (mut p, _, _) = twins().await;
    let listed = p.list("/docs").await.unwrap();
    assert!(listed.iter().all(|e| e.permissions.is_none()));
    assert!(listed
        .iter()
        .all(|e| !e.metadata.contains_key("filelu_public")));
    assert!(listed
        .iter()
        .all(|e| !e.metadata.contains_key("content_hash")));
}

/// A part left by a version that fetched by path may hold bytes of the twin:
/// it starts over. One left by this version goes on.
#[tokio::test]
async fn only_a_part_fetched_by_code_is_gone_on_from() {
    for (base, range) in [("/apiv2", "None"), ("/api", "Some(\"bytes=2-\")")] {
        let (mut p, account, origin) = twins().await;
        let code = account.lock().unwrap().code("/docs/a.txt");
        let answer = reqwest::get(format!("{origin}/dl/{code}")).await.unwrap();
        let version = RangeSourceFingerprint::of_answer(&answer).unwrap();
        account.lock().unwrap().calls.clear();
        let endpoint = format!("{origin}{base}");
        let source = ResumeSource::new("filelu", &endpoint, &p.resume_account, "/docs/a.txt");
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        let to = local.to_str().unwrap();
        let mut part = ResumableFile::open_for_source(to, &version, &source, false)
            .await
            .unwrap();
        part.write_all(b"low").await.unwrap();
        part.keep_for_resume().await.unwrap();
        p.resume_download("/docs/a.txt", to, 3, None).await.unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), b"lower");
        let calls = account.lock().unwrap().calls.clone();
        let asked: Vec<_> = calls
            .iter()
            .filter_map(|c| c.strip_prefix("/dl "))
            .collect();
        assert_eq!(asked.last(), Some(&range), "{base}: {calls:?}");
    }
}

/// A provider that has just looked at `/work` and, when `seen`, at its
/// `report.txt`; then someone else moved that folder to `/archive` and made a
/// `/work` with a `report.txt` of its own. Also the codes of the two files,
/// the archived one first.
async fn work_archived(seen: bool) -> (FileLuProvider, Shared, [String; 2]) {
    let mut account = Account::default();
    let old = account.add_folder(0, "work");
    let other = account.add_folder(0, "other");
    let archived = account.add_file(old, "report.txt", "archived");
    account.add_file(other, "new.txt", "new");
    let (mut p, account, _) = provider_on(account).await;
    assert!(p.stat("/work").await.unwrap().is_dir);
    if seen {
        assert_eq!(p.stat("/work/report.txt").await.unwrap().size, 8);
    }
    let current = {
        let mut account = account.lock().unwrap();
        account.folders[0].name = "archive".into();
        let new = account.add_folder(0, "work");
        account.add_file(new, "report.txt", "current")
    };
    (p, account, [archived, current])
}

/// The code found below a folder read a moment ago was that of the archived
/// file, and a delete or a move took it.
#[tokio::test]
async fn a_delete_or_a_move_takes_the_file_that_is_there_now() {
    for seen in [false, true] {
        let kept = ["/archive/", "/archive/report.txt=archived", "/other/"];
        let new = "/other/new.txt=new";

        let (mut p, account, _) = work_archived(seen).await;
        p.delete("/work/report.txt").await.unwrap();
        let tree = account.lock().unwrap().tree();
        assert_eq!(tree, [&kept[..], &[new, "/work/"]].concat(), "delete");

        let (mut p, account, _) = work_archived(seen).await;
        p.rename("/work/report.txt", "/other/r.txt").await.unwrap();
        let tree = account.lock().unwrap().tree();
        let after = [new, "/other/r.txt=current", "/work/"];
        assert_eq!(tree, [&kept[..], &after].concat(), "move");

        let (mut p, account, _) = work_archived(seen).await;
        p.replace("/work/report.txt", "/other/new.txt")
            .await
            .unwrap();
        let tree = account.lock().unwrap().tree();
        let after = ["/other/new.txt=current", "/work/"];
        assert_eq!(tree, [&kept[..], &after].concat(), "replace");
    }
}

/// The same for what a change leaves in place: making the archived file public
/// for a link to the other one would show it to whoever has the link. The code
/// that a later purge is given names a file too.
#[tokio::test]
async fn a_change_of_a_file_is_made_to_the_one_that_is_there_now() {
    let (mut p, account, [archived, current]) = work_archived(true).await;
    let path = "/work/report.txt";
    let identities = p.capture_trash_identities(&[path.to_string()]).await;
    assert_eq!(identities[0].as_ref().unwrap().as_ref(), Some(&current));

    let (mut p, account_2, codes) = work_archived(true).await;
    assert_eq!(codes, [archived.clone(), current.clone()], "setup");
    let link = p.create_share_link(path, ShareLinkOptions::default()).await;
    assert!(link.unwrap().url.ends_with(&current));
    let (mut p, account_3, _) = work_archived(true).await;
    p.set_file_privacy(path, false).await.unwrap();
    let (mut p, account_4, _) = work_archived(true).await;
    p.set_file_password(path, "pw").await.unwrap();
    for account in [account, account_2, account_3, account_4] {
        let calls = account.lock().unwrap().calls.clone();
        assert!(calls.iter().all(|c| !c.contains(&archived)), "{calls:?}");
    }
}

/// Both listings hold one file, but not the same one: the size in the first
/// answer is that of neither as far as anyone knows.
#[tokio::test]
async fn a_size_without_its_code_in_the_other_listing_is_not_kept() {
    let (mut p, account, _) = twins().await;
    {
        let mut account = account.lock().unwrap();
        let id = account.folder("/Docs", true).unwrap();
        let other = json!([{"name": "x.txt", "file_code": "GONE", "fld_id": id, "size": 7}]);
        account.misstated_files = Some((id, other));
    }
    let listed = p.list("/Docs").await;
    assert!(
        matches!(listed, Err(ProviderError::ParseError(_))),
        "{listed:?}"
    );
    let warnings = super::super::CallWarnings::default();
    let shown = warnings.scope(p.list_for_display("/Docs")).await.unwrap();
    assert!(shown.iter().all(|e| e.size != 7), "{shown:?}");
    let warnings = warnings.take();
    assert!(
        warnings.iter().any(|w| w.contains("inconsistent")),
        "{warnings:?}"
    );
}

/// The folder found empty is the one removed, also when another has its path
/// by then.
#[tokio::test]
async fn an_rmdir_removes_only_the_folder_it_found_empty() {
    let mut account = Account::default();
    let empty = account.add_folder(0, "work");
    account.after_listing = Some((
        empty,
        Box::new(|account| {
            account.folders[0].name = "moved".into();
            let new = account.add_folder(0, "work");
            account.add_file(new, "keep.txt", "kept");
        }),
    ));
    let (mut p, account, _) = provider_on(account).await;
    p.rmdir("/work").await.unwrap();
    let account = account.lock().unwrap();
    assert!(account.after_listing.is_none(), "setup");
    assert_eq!(account.tree(), ["/work/", "/work/keep.txt=kept"]);
}

/// FileLu keeps a file and a folder of one name side by side, at one path of
/// ours: neither is made next to the other.
#[tokio::test]
async fn a_file_and_a_folder_never_share_a_name() {
    let (mut p, account, _) = twins().await;
    let local = local_file("x");
    let from = local.path().to_str().unwrap();
    let as_folder = p.upload(from, "/docs", None).await;
    let copied = p.server_side_copy("/Docs/a.txt", "/docs").await;
    for refused in [as_folder, copied] {
        let error = refused.unwrap_err();
        assert!(matches!(error, ProviderError::InvalidPath(_)), "{error:?}");
        assert!(error.to_string().contains("/docs is a folder"), "{error}");
    }
    let refused = p.mkdir("/docs/a.txt").await;
    assert!(
        matches!(refused, Err(ProviderError::InvalidPath(_))),
        "{refused:?}"
    );
    let account = account.lock().unwrap();
    assert_eq!(account.tree(), TWINS);
    assert!(account.calls.is_empty(), "{:?}", account.calls);
}

/// The stray copy is in the trash already when the answer says it failed.
#[tokio::test]
async fn a_removal_without_an_answer_is_not_told_as_undone() {
    let mut account = Account::default();
    account.add_folder(0, "d");
    account.remove_loses_its_answer = true;
    let (mut p, account, _) = provider_on(account).await;
    let local = local_file("after");
    let from = local.path().to_str().unwrap();
    let error = p.upload(from, "/d/a~.txt", None).await.unwrap_err();
    assert!(error.to_string().contains("is not known"), "{error}");
    assert_eq!(account.lock().unwrap().tree(), ["/d/"]);
}
