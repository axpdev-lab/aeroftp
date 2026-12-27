// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! A folder copied on a server that answers like vsftpd: it refuses a folder
//! that is missing and one that may not be entered with the same `550 Failed
//! to change directory.`, and does not say why a folder cannot be created.

use super::ftp::FtpProvider;
use super::{FtpConfig, FtpTlsMode, ProviderError, StorageProvider};
use crate::sync_core::scan::{scan_remote_tree_checked, ScanOptions};
use crate::transfer_dag_single_file::{execute_copy_dag, CopyDagOutcome, CopyProviderHandle};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const NO_CWD: &str = "550 Failed to change directory.\r\n";
const NO_MKD: &str = "550 Create directory operation failed.\r\n";

#[derive(Default)]
struct Server {
    /// Every path the server holds: a file has bytes, a folder has none.
    tree: BTreeMap<String, Option<Vec<u8>>>,
    /// Folders that may not be entered.
    closed: BTreeSet<String>,
    /// Paths their folder's listing leaves out.
    hidden: BTreeSet<String>,
    /// Folders in which nothing may be created.
    read_only: BTreeSet<String>,
    /// A folder another client creates, with a file in it, right before the
    /// `MKD` of the same name.
    appears: Option<String>,
    /// `MKD` of a folder that is there answers as if it had made it.
    blind_mkdir: bool,
    commands: Vec<String>,
}

impl Server {
    fn holding(paths: &[&str]) -> Self {
        let mut server = Self::default();
        server.tree.insert("/".into(), None);
        for path in paths {
            let bytes = (!path.ends_with('/')).then(|| format!("bytes of {path}").into_bytes());
            server
                .tree
                .insert(path.trim_end_matches('/').to_string(), bytes);
        }
        server
    }

    fn enters(&self, path: &str) -> bool {
        matches!(self.tree.get(path), Some(None)) && !self.closed.contains(path)
    }

    /// A folder that is not there, or may not be entered, lists as an empty
    /// one: only a `CWD` into it is refused.
    fn listing(&self, folder: &str) -> String {
        if !self.enters(folder) {
            return String::new();
        }
        let rows = self.tree.iter().filter_map(|(path, bytes)| {
            let (parent, name) = path.rsplit_once('/')?;
            let parent = if parent.is_empty() { "/" } else { parent };
            if parent != folder || name.is_empty() || self.hidden.contains(path) {
                return None;
            }
            Some(match bytes {
                Some(bytes) => format!("-rw-r--r-- 1 u g {} Jan 01 2024 {name}\r\n", bytes.len()),
                None => format!("drwxr-xr-x 2 u g 4096 Jan 01 2024 {name}\r\n"),
            })
        });
        rows.collect()
    }

    fn make(&mut self, path: &str) -> String {
        if self.appears.as_deref() == Some(path) {
            self.tree.insert(path.to_string(), None);
            self.tree
                .insert(format!("{path}/theirs.txt"), Some(b"theirs".to_vec()));
        }
        let made = format!("257 \"{path}\" created\r\n");
        if self.tree.contains_key(path) {
            return if self.blind_mkdir {
                made
            } else {
                NO_MKD.into()
            };
        }
        let parent = path.rsplit_once('/').map_or("/", |(parent, _)| parent);
        if self.read_only.contains(parent) {
            return NO_MKD.into();
        }
        self.tree.insert(path.to_string(), None);
        made
    }
}

fn absolute(cwd: &str, argument: &str) -> String {
    if argument.starts_with('/') {
        argument.to_string()
    } else {
        format!("{}/{argument}", cwd.trim_end_matches('/'))
    }
}

async fn serve(stream: TcpStream, server: Arc<Mutex<Server>>) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"220 (vsFTPd 3.0.5)\r\n").await?;
    let mut cwd = "/".to_string();
    let mut data: Option<TcpListener> = None;
    while let Some(line) = lines.next_line().await? {
        let (command, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        let command = command.to_uppercase();
        let path = absolute(&cwd, argument.trim());
        server
            .lock()
            .unwrap()
            .commands
            .push(format!("{command} {path}"));
        let reply = match command.as_str() {
            "USER" => "331 Please specify the password.\r\n".to_string(),
            "PASS" => "230 Login successful.\r\n".to_string(),
            "FEAT" => "211-Features:\r\n UTF8\r\n SIZE\r\n211 End\r\n".to_string(),
            "MLST" | "MLSD" | "MDTM" => "500 Unknown command.\r\n".to_string(),
            "PWD" => format!("257 \"{cwd}\" is the current directory\r\n"),
            "CWD" if server.lock().unwrap().enters(&path) => {
                cwd = path;
                "250 Directory successfully changed.\r\n".to_string()
            }
            "CWD" => NO_CWD.to_string(),
            "MKD" => server.lock().unwrap().make(&path),
            "SIZE" => match server.lock().unwrap().tree.get(&path) {
                Some(Some(bytes)) => format!("213 {}\r\n", bytes.len()),
                _ => "550 Could not get file size.\r\n".to_string(),
            },
            "PASV" => {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                data = Some(listener);
                format!(
                    "227 Entering Passive Mode (127,0,0,1,{},{}).\r\n",
                    port / 256,
                    port % 256
                )
            }
            "LIST" | "RETR" => {
                let sent = match command.as_str() {
                    "LIST" => {
                        let folder = match argument.trim() {
                            "" | "-a" => &cwd,
                            _ => &path,
                        };
                        Some(server.lock().unwrap().listing(folder).into_bytes())
                    }
                    _ => server.lock().unwrap().tree.get(&path).cloned().flatten(),
                };
                match (sent, data.take()) {
                    (Some(sent), Some(listener)) => {
                        write.write_all(b"150 Here it comes.\r\n").await?;
                        let (mut socket, _) = listener.accept().await?;
                        socket.write_all(&sent).await?;
                        socket.shutdown().await?;
                        "226 Transfer complete.\r\n".to_string()
                    }
                    _ => "550 Failed to open file.\r\n".to_string(),
                }
            }
            "STOR" => {
                let parent = path.rsplit_once('/').map_or("/", |(parent, _)| parent);
                let allowed = server.lock().unwrap().enters(parent);
                match data.take() {
                    Some(listener) if allowed => {
                        write.write_all(b"150 Ok to send data.\r\n").await?;
                        let (mut socket, _) = listener.accept().await?;
                        let mut bytes = Vec::new();
                        socket.read_to_end(&mut bytes).await?;
                        server.lock().unwrap().tree.insert(path, Some(bytes));
                        "226 Transfer complete.\r\n".to_string()
                    }
                    _ => "553 Could not create file.\r\n".to_string(),
                }
            }
            "QUIT" => {
                write.write_all(b"221 Goodbye.\r\n").await?;
                return Ok(());
            }
            _ => "200 ok\r\n".to_string(),
        };
        write.write_all(reply.as_bytes()).await?;
    }
    Ok(())
}

async fn connected(server: Server) -> (FtpProvider, Arc<Mutex<Server>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = Arc::new(Mutex::new(server));
    let held = Arc::clone(&server);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, Arc::clone(&held)));
        }
    });
    let mut provider = FtpProvider::new(FtpConfig {
        host: "127.0.0.1".to_string(),
        port,
        username: "u".to_string(),
        password: "p".to_string().into(),
        tls_mode: FtpTlsMode::None,
        verify_cert: false,
        initial_path: None,
        trust_pasv_address: false,
    });
    provider.connect().await.expect("setup: connect");
    (provider, server)
}

/// Copies `/src` to `/d/src` as the application does, once the server gave
/// the two answers these tests are about: `/d/src` is not in the listing of
/// `/d`, and the server refuses to open it without saying why.
async fn copy_src(mut provider: FtpProvider) -> Result<CopyDagOutcome, ProviderError> {
    let seen = provider.stat("/d/src").await;
    assert!(
        matches!(seen, Err(ProviderError::NotFound(_))),
        "setup, stat: {seen:?}"
    );
    let listed = provider.list("/d/src").await;
    assert!(
        matches!(listed, Err(ProviderError::InvalidPath(_))),
        "setup, list: {listed:?}"
    );
    let handle = CopyProviderHandle::required(Arc::new(tokio::sync::Mutex::new(
        Box::new(provider) as Box<dyn StorageProvider>,
    )));
    execute_copy_dag(
        handle,
        "/src".to_string(),
        "/d/src".to_string(),
        Arc::new(crate::transfer_dag::NoopDagObserver),
    )
    .await
}

const SOURCE: [&str; 5] = ["/d/", "/src/", "/src/a.txt", "/src/sub/", "/src/sub/b.txt"];

/// The copy of a folder on vsftpd failed with "the server refused the
/// folder": the destination that is not there cannot be listed either.
#[tokio::test]
async fn a_folder_is_copied_to_a_name_the_server_does_not_hold() {
    let (provider, server) = connected(Server::holding(&SOURCE)).await;
    let outcome = copy_src(provider).await;
    assert!(outcome.is_ok(), "the copy failed: {:?}", outcome.err());
    let server = server.lock().unwrap();
    for (copy, source) in [
        ("/d/src/a.txt", "/src/a.txt"),
        ("/d/src/sub/b.txt", "/src/sub/b.txt"),
    ] {
        let expected = Some(format!("bytes of {source}").into_bytes());
        assert_eq!(server.tree.get(copy), Some(&expected), "{copy}");
        assert_eq!(server.tree.get(source), Some(&expected), "{source}");
    }
}

/// The same two answers can hide a folder that is there. The copy goes on
/// only into a folder it made itself and finds empty: anything else ends it
/// before the first file, and what is there stays as it was.
#[tokio::test]
async fn nothing_is_copied_into_a_folder_the_server_does_not_show() {
    let there = || {
        let mut held = SOURCE.to_vec();
        held.extend(["/d/src/", "/d/src/theirs.txt"]);
        let mut server = Server::holding(&held);
        server.hidden.insert("/d/src".into());
        server.closed.insert("/d/src".into());
        server
    };
    let mut may_not_create = Server::holding(&SOURCE);
    may_not_create.read_only.insert("/d".into());
    let mut says_created = there();
    says_created.blind_mkdir = true;
    let mut appears = Server::holding(&SOURCE);
    appears.appears = Some("/d/src".into());

    for (case, server) in [
        ("missing, and may not be created", may_not_create),
        ("there, and may not be entered", there()),
        ("there, and MKD says it made it", says_created),
        ("made by someone else meanwhile", appears),
    ] {
        let theirs = server.tree.clone();
        let (provider, server) = connected(server).await;
        let Err(error) = copy_src(provider).await else {
            panic!("{case}: the copy went on");
        };
        let server = server.lock().unwrap();
        assert!(
            server.commands.iter().any(|c| c == "MKD /d/src"),
            "{case}: the folder was not tried: {error}"
        );
        assert!(
            !server.commands.iter().any(|c| c.starts_with("STOR")),
            "{case}: a file was sent"
        );
        let mut after = server.tree.clone();
        if server.appears.is_some() {
            assert!(
                matches!(error, ProviderError::AlreadyExists(_)),
                "{case}: {error:?}"
            );
            after.retain(|path, _| !path.starts_with("/d/src"));
        }
        assert_eq!(after, theirs, "{case}");
        let text = error.to_string();
        assert!(
            text.contains("/d/src") && text.contains("Nothing was copied, /src is unchanged"),
            "{case}: {text}"
        );
    }
}

/// Only the folder copy reads those answers further. For a sync the refusal
/// stays an error, never "not there": its files would pass for deleted.
#[tokio::test]
async fn a_sync_never_reads_a_refused_folder_as_missing() {
    let mut server = Server::holding(&["/data/", "/data/a.txt", "/data/closed/"]);
    server.closed.insert("/data/closed".into());
    let (mut provider, _server) = connected(server).await;
    for refused in ["/data/closed", "/data/gone"] {
        let listed = provider.list(refused).await;
        assert!(
            matches!(listed, Err(ProviderError::InvalidPath(_))),
            "{refused}: {listed:?}"
        );
    }
    let mut provider: Box<dyn StorageProvider> = Box::new(provider);
    let (entries, seen, _) =
        scan_remote_tree_checked(&mut provider, "/data", &ScanOptions::default()).await;
    let names: Vec<_> = entries.iter().map(|e| e.rel_path.as_str()).collect();
    assert!(names.contains(&"a.txt"), "setup, scan: {names:?}");
    assert_eq!(seen.list_errors, 1, "{seen:?}");
    assert!(!seen.is_complete());
}
