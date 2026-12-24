//! A log line another thread reaches first is still captured.
//!
//! Alone in its own test binary on purpose: the loss needs the capture to be
//! the only subscriber registered in the process, which a second capturing
//! test in the same binary would undo.

use std::sync::{Arc, Mutex};

#[path = "support/log_capture.rs"]
mod log_capture;

struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One log line, the same one whichever thread runs it.
fn log_from(thread: &str) {
    tracing::info!("logged from {thread}");
}

#[test]
fn a_line_another_thread_reaches_first_is_still_captured() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Sink(sink.clone()))
        .finish();
    let _guard = log_capture::set_default(subscriber);

    std::thread::spawn(|| log_from("a thread with no subscriber"))
        .join()
        .unwrap();
    log_from("the capturing thread");

    let logged = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("logged from the capturing thread"),
        "the other thread turned the line off for the whole process: {logged:?}"
    );
    assert!(
        !logged.contains("a thread with no subscriber"),
        "the capture is of its own thread only: {logged:?}"
    );
}
