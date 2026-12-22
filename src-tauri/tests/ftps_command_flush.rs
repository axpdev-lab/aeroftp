//! Every FTPS control command reaches the server, pinned on the library we pin.
//!
//! A TLS stream does not have to send the bytes it accepts: tokio-rustls takes
//! the plaintext into a record and returns, and the record leaves only when the
//! socket is ready or the stream is flushed. Reading the reply never sends it.
//! suppaftp before 12.2.2 wrote each control command with `write_all` and went
//! straight to reading the reply, so a command could stay in the TLS buffer
//! while both sides waited: the FTPS session hung until the server gave up
//! (veeso/suppaftp#204, fixed by #205). AeroFTP's control connection is that
//! stack (tokio + rustls), so the pinned suppaftp must flush every command.
//!
//! The stream below keeps every write until `poll_flush`, which is what a TLS
//! stream may do when the socket is busy, and makes it deterministic. Against
//! the old pin (`9aaa0002`, v12.2.1) `into_secure` never gets a reply to
//! `PBSZ` and the test fails on its deadline; with the flush it completes.

use std::io::{BufRead, BufReader, Write};
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use suppaftp::tokio::{AsyncTlsConnector, ImplAsyncFtpStream, TokioTlsStream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Passes reads through and keeps every write until a flush, as a TLS stream
/// keeps a record the socket has not taken yet.
#[derive(Debug)]
struct HeldUntilFlush {
    socket: TcpStream,
    held: Vec<u8>,
}

impl AsyncRead for HeldUntilFlush {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for HeldUntilFlush {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.held.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        while !this.held.is_empty() {
            let written = ready!(Pin::new(&mut this.socket).poll_write(cx, &this.held))?;
            this.held.drain(..written);
        }
        Pin::new(&mut this.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

impl TokioTlsStream for HeldUntilFlush {
    type InnerStream = TcpStream;

    fn tcp_stream(self) -> suppaftp::FtpResult<TcpStream> {
        Ok(self.socket)
    }

    fn get_ref(&self) -> &TcpStream {
        &self.socket
    }

    fn mut_ref(&mut self) -> &mut Self::InnerStream {
        &mut self.socket
    }
}

/// Stands in for the TLS handshake: wraps the control socket into a
/// [`HeldUntilFlush`], so every command after `AUTH TLS` goes through it.
#[derive(Debug)]
struct HeldConnector;

#[async_trait]
impl AsyncTlsConnector for HeldConnector {
    type Stream = HeldUntilFlush;

    async fn connect(
        &self,
        _domain: &str,
        stream: TcpStream,
    ) -> suppaftp::FtpResult<HeldUntilFlush> {
        Ok(HeldUntilFlush {
            socket: stream,
            held: Vec::new(),
        })
    }
}

#[tokio::test]
async fn a_command_the_tls_stream_holds_until_a_flush_still_reaches_the_server() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // A scripted explicit-FTPS server: greeting, then one reply per command.
    // It records what it receives and gives up after five seconds of silence.
    let server = std::thread::spawn(move || -> std::io::Result<Vec<String>> {
        let (socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(socket);
        reader.get_mut().write_all(b"220 ready\r\n")?;
        let mut commands = Vec::new();
        for reply in [
            &b"234 AUTH TLS successful\r\n"[..],
            b"200 PBSZ=0\r\n",
            b"200 Protection level set to P\r\n",
        ] {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            commands.push(line.trim_end().to_string());
            reader.get_mut().write_all(reply)?;
        }
        Ok(commands)
    });

    let plain = ImplAsyncFtpStream::<HeldUntilFlush>::connect(addr)
        .await
        .unwrap();
    let secured = tokio::time::timeout(
        Duration::from_secs(5),
        plain.into_secure(HeldConnector, "localhost"),
    )
    .await;

    assert!(
        secured.is_ok(),
        "a command stayed in the TLS stream's buffer: the library did not flush it"
    );
    secured.unwrap().unwrap();
    assert_eq!(
        server.join().unwrap().unwrap(),
        ["AUTH TLS", "PBSZ 0", "PROT P"]
    );
}
