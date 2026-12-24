// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The `transfer_event`s of a server-side copy started from the GUI.
//!
//! `provider_server_copy` used to await the copy in silence, so a long S3
//! folder copy gave no sign of life until its end (#1633). A
//! [`ServerCopyEvents`] is the copy's [`ServerCopyObserver`]: it sends `start`
//! before the copy, a `progress` for the plan and for each object the provider
//! reports, and one terminal `complete`, `error` or `cancelled`, all with the
//! direction [`SERVER_COPY_DIRECTION`]. A provider that copies in one opaque
//! request reports no object, so between `start` and the end there is no
//! `progress` at all, and the GUI shows a copy without a count.
//!
//! A `progress` of this direction always carries `total_files`, so
//! `transferred` and `total` are object counts, never bytes. A `progress`
//! whose total is 0 withdraws the count: the server refused to finish the
//! copy and it goes on another way, so from there the copy has no count.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::providers::server_copy_progress::{
    diagnostic_without, partial_copy_without, stopped_copy_message, stopped_mid_object_message,
    stopped_waiting_message, WITHHELD, WITHHELD_PARTIAL_COPY,
};
use crate::providers::{ProviderError, ServerCopyObserver};
use crate::transfer_dag_single_file::CopyDecision;
use crate::transfer_event_sink::TransferEventSink;
use crate::{TransferEvent, TransferProgress};

/// The `direction` of every event of a server-side copy.
pub const SERVER_COPY_DIRECTION: &str = "server-copy";

/// The progress of a server-side copy that has confirmed `copied` of `total`
/// objects. Speed and ETA stay 0: the bytes never cross this host, and a count
/// of objects of unknown sizes gives no honest rate.
pub fn server_copy_progress(
    transfer_id: &str,
    filename: &str,
    path: &str,
    copied: u64,
    total: u64,
) -> TransferProgress {
    // No total yet reads as 0 %.
    let percentage = copied
        .min(total)
        .saturating_mul(100)
        .checked_div(total)
        .unwrap_or(0) as u8;
    TransferProgress {
        transfer_id: transfer_id.to_string(),
        filename: filename.to_string(),
        transferred: copied,
        total,
        percentage,
        speed_bps: 0,
        eta_seconds: 0,
        direction: SERVER_COPY_DIRECTION.to_string(),
        total_files: Some(total),
        path: Some(path.to_string()),
    }
}

/// The name a copy is shown by: the last component of its source.
fn leaf_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit('/').next() {
        Some(leaf) if !leaf.is_empty() => leaf.to_string(),
        _ => path.to_string(),
    }
}

/// One GUI server-side copy, from its `start` to its terminal event.
pub struct ServerCopyEvents {
    sink: Arc<dyn TransferEventSink>,
    transfer_id: String,
    filename: String,
    from: String,
    to: String,
    /// The provider state's soft-stop flag, which the hard cancel raises too.
    stop: Arc<AtomicBool>,
    total: AtomicU64,
    copied: AtomicU64,
    /// The provider stopped waiting for a job the server still runs.
    job_continues: std::sync::atomic::AtomicBool,
    /// Objects the server would not copy, sent through this computer.
    relayed: AtomicU64,
    /// An unfinished upload of the copy may remain on the server.
    upload_remains: AtomicBool,
    /// The provider's `session_values`: no event or answer shows one.
    secrets: Option<Vec<String>>,
    /// Told once only the wait for a job on the server is left.
    accepted: tokio::sync::Notify,
}

impl ServerCopyEvents {
    /// The events of the copy of `from` to `to`, keyed by `transfer_id`; the
    /// copy stops between objects once `stop` is raised.
    pub fn new(
        sink: Arc<dyn TransferEventSink>,
        transfer_id: String,
        from: &str,
        to: &str,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            sink,
            transfer_id,
            filename: leaf_name(from),
            from: from.to_string(),
            to: to.to_string(),
            stop,
            total: AtomicU64::new(0),
            copied: AtomicU64::new(0),
            job_continues: std::sync::atomic::AtomicBool::new(false),
            relayed: AtomicU64::new(0),
            upload_remains: AtomicBool::new(false),
            secrets: Some(Vec::new()),
            accepted: tokio::sync::Notify::new(),
        }
    }

    /// Withhold `secrets` (the provider's `session_values`) from the names and
    /// messages of this copy: a path the user copies can repeat one.
    pub fn withholding(mut self, secrets: Option<Vec<String>>) -> Self {
        self.secrets = secrets;
        self.from = self.shown(&self.from);
        self.to = self.shown(&self.to);
        // Of the shown path: a value that holds a `/` ends in a leaf that is
        // no longer recognized as a part of it.
        self.filename = leaf_name(&self.from);
        self
    }

    fn shown(&self, text: &str) -> String {
        match &self.secrets {
            Some(secrets) => diagnostic_without(text, secrets),
            None => WITHHELD.to_string(),
        }
    }

    /// The copy as a message may show it: `<from> -> <to>`.
    pub fn shown_paths(&self) -> String {
        format!("{} -> {}", self.from, self.to)
    }

    /// `message` of the copy's end, saying what an upload may have left.
    fn end(&self, message: String) -> String {
        if self.upload_remains.load(Ordering::SeqCst) {
            return format!(
                "{message}. An unfinished multipart upload may remain in the bucket: the server did not confirm it was aborted, and its parts take space until it is"
            );
        }
        message
    }

    /// Resolves once the server has the whole copy as a job of its own, and
    /// never for a copy that uses the connection to its end.
    pub async fn accepted_by_the_server(&self) {
        self.accepted.notified().await;
    }

    fn event(
        &self,
        event_type: &str,
        message: Option<String>,
        progress: Option<TransferProgress>,
    ) -> TransferEvent {
        TransferEvent {
            event_type: event_type.to_string(),
            transfer_id: self.transfer_id.clone(),
            filename: self.filename.clone(),
            direction: SERVER_COPY_DIRECTION.to_string(),
            message,
            progress,
            path: Some(self.from.clone()),
            delta_stats: None,
            fallback_reason: None,
        }
    }

    fn emit_progress(&self) {
        let progress = server_copy_progress(
            &self.transfer_id,
            &self.filename,
            &self.from,
            self.copied.load(Ordering::SeqCst),
            self.total.load(Ordering::SeqCst),
        );
        self.sink
            .emit_transfer_event(self.event("progress", None, Some(progress)));
    }

    /// Send `start`, before the copy reaches the provider.
    pub fn started(&self) {
        self.sink
            .emit_transfer_event(self.event("start", Some(self.shown_paths()), None));
    }

    /// Send the terminal event of `result` and return what the command
    /// answers: a stop is reported with what it left behind, and a copy the
    /// server refused says that its data went through this computer.
    pub fn finished(&self, result: Result<CopyDecision, ProviderError>) -> Result<(), String> {
        let copied = self.copied.load(Ordering::SeqCst);
        let total = self.total.load(Ordering::SeqCst);
        let relayed = self.relayed.load(Ordering::SeqCst);
        match result {
            Ok(decision) => {
                let message = match decision {
                    CopyDecision::DownloadUpload { .. } => {
                        "Copied through this computer: the server did not copy it itself"
                            .to_string()
                    }
                    CopyDecision::FileByFile { server_side, relayed, .. } => format!(
                        "Copied {} files: {relayed} through this computer, because the server would not copy them itself, the others server-side",
                        server_side + relayed
                    ),
                    CopyDecision::ServerSide if total > 0 && relayed > 0 && relayed >= copied => format!(
                        "Copied {copied} of {total} objects through this computer: the server would not copy them itself"
                    ),
                    CopyDecision::ServerSide if total > 0 && relayed > 0 => format!(
                        "Copied {copied} of {total} objects: {relayed} through this computer, because the server would not copy them itself, the others server-side"
                    ),
                    CopyDecision::ServerSide if total > 0 => {
                        format!("Copied {copied} of {total} objects server-side")
                    }
                    CopyDecision::ServerSide => "Copied server-side".to_string(),
                };
                self.sink.emit_transfer_event(self.event(
                    "complete",
                    Some(self.end(message)),
                    None,
                ));
                Ok(())
            }
            Err(ProviderError::Cancelled) => {
                let message = if self.job_continues.load(Ordering::SeqCst) && total > 1 {
                    // One object of a walk: the server finishes that one only.
                    stopped_mid_object_message(copied, total, &self.from, &self.to)
                } else if self.job_continues.load(Ordering::SeqCst) {
                    stopped_waiting_message(&self.from, &self.to)
                } else {
                    stopped_copy_message(copied, total, &self.from, &self.to)
                };
                let message = self.end(message);
                self.sink.emit_transfer_event(self.event(
                    "cancelled",
                    Some(message.clone()),
                    Some(server_copy_progress(
                        &self.transfer_id,
                        &self.filename,
                        &self.from,
                        copied,
                        total,
                    )),
                ));
                Err(message)
            }
            Err(error) => {
                // An error composed outside the provider names the paths too.
                let error = match (error, &self.secrets) {
                    (ProviderError::PartialCopy(text), Some(secrets)) => {
                        ProviderError::PartialCopy(partial_copy_without(&text, secrets)).to_string()
                    }
                    (ProviderError::PartialCopy(_), None) => {
                        ProviderError::PartialCopy(WITHHELD_PARTIAL_COPY.to_string()).to_string()
                    }
                    (error, _) => self.shown(&error.to_string()),
                };
                let message = self.end(format!("Failed to copy: {error}"));
                self.sink
                    .emit_transfer_event(self.event("error", Some(message.clone()), None));
                Err(message)
            }
        }
    }
}

impl ServerCopyObserver for ServerCopyEvents {
    fn planned(&self, objects: u64, _bytes: Option<u64>) {
        self.total.fetch_add(objects, Ordering::SeqCst);
        self.emit_progress();
    }

    fn object_done(&self, _key: &str, _bytes: Option<u64>) {
        self.copied.fetch_add(1, Ordering::SeqCst);
        self.emit_progress();
    }

    fn should_stop(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn unfinished_upload_remains(&self) {
        self.upload_remains.store(true, Ordering::SeqCst);
    }

    fn count_abandoned(&self) {
        self.total.store(0, Ordering::SeqCst);
        self.copied.store(0, Ordering::SeqCst);
        self.relayed.store(0, Ordering::SeqCst);
        self.emit_progress();
    }

    fn server_job_continues(&self) {
        self.job_continues.store(true, Ordering::SeqCst);
    }

    fn server_job_accepted(&self) {
        self.accepted.notify_one();
    }

    fn object_relayed(&self) {
        self.relayed.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer_dag_single_file::CopyFallbackTrigger;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<TransferEvent>>,
    }

    impl TransferEventSink for RecordingSink {
        fn emit_transfer_event(&self, event: TransferEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn events_for(stop: bool) -> (Arc<RecordingSink>, ServerCopyEvents) {
        let sink = Arc::new(RecordingSink::default());
        let events = ServerCopyEvents::new(
            Arc::clone(&sink) as Arc<dyn TransferEventSink>,
            "copy-1".to_string(),
            "/bucket/docs/",
            "/bucket/dest/docs/",
            Arc::new(AtomicBool::new(stop)),
        );
        (sink, events)
    }

    /// (transferred, total, total_files) of an event's progress.
    type Counts = (u64, u64, Option<u64>);

    /// (event_type, transferred, total, total_files) of each recorded event.
    fn shape(sink: &RecordingSink) -> Vec<(String, Option<Counts>)> {
        sink.events
            .lock()
            .unwrap()
            .iter()
            .map(|event| {
                assert_eq!(event.direction, SERVER_COPY_DIRECTION);
                assert_eq!(event.transfer_id, "copy-1");
                assert_eq!(event.filename, "docs");
                (
                    event.event_type.clone(),
                    event
                        .progress
                        .as_ref()
                        .map(|p| (p.transferred, p.total, p.total_files)),
                )
            })
            .collect()
    }

    #[test]
    fn the_progress_counts_objects_and_says_so() {
        let progress = server_copy_progress("id", "docs", "/docs", 1, 3);
        assert_eq!(progress.direction, "server-copy");
        assert_eq!(progress.total_files, Some(3));
        assert_eq!((progress.transferred, progress.total), (1, 3));
        assert_eq!(progress.percentage, 33);
        assert_eq!((progress.speed_bps, progress.eta_seconds), (0, 0));
        assert_eq!(server_copy_progress("id", "d", "/d", 0, 0).percentage, 0);
        assert_eq!(server_copy_progress("id", "d", "/d", 4, 4).percentage, 100);
    }

    /// A Stop while the server copies one object of a folder says how many
    /// were copied and that only that object may still arrive, not that the
    /// server goes on with the whole copy.
    #[test]
    fn a_stop_inside_a_counted_copy_names_the_object_still_being_copied() {
        let (_, events) = events_for(true);
        events.planned(5, None);
        events.object_done("docs/a", None);
        events.server_job_continues();
        let message = events.finished(Err(ProviderError::Cancelled)).unwrap_err();
        assert!(message.starts_with("Copy of "), "{message}");
        assert!(
            message.contains("stopped after 1 of 5 objects"),
            "{message}"
        );
        assert!(message.contains("may still complete"), "{message}");
        assert!(!message.contains("stopped being watched"), "{message}");
    }

    #[test]
    fn a_counted_copy_reports_its_plan_each_object_and_its_end() {
        let (sink, events) = events_for(false);
        events.started();
        events.planned(2, None);
        events.object_done("docs/a", None);
        events.object_done("docs/b", None);
        assert_eq!(events.finished(Ok(CopyDecision::ServerSide)), Ok(()));
        assert_eq!(
            shape(&sink),
            vec![
                ("start".to_string(), None),
                ("progress".to_string(), Some((0, 2, Some(2)))),
                ("progress".to_string(), Some((1, 2, Some(2)))),
                ("progress".to_string(), Some((2, 2, Some(2)))),
                ("complete".to_string(), None),
            ]
        );
        let last = sink.events.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            last.message.as_deref(),
            Some("Copied 2 of 2 objects server-side")
        );
    }

    /// #1633 follow-up (external review F2): the server refused to finish a
    /// counted copy and it went on through this computer. The count is
    /// withdrawn with a progress of total 0, so a later count cannot add up
    /// to the abandoned one, and the end says where the data went.
    #[test]
    fn an_abandoned_count_is_withdrawn_and_the_end_names_the_local_copy() {
        let (sink, events) = events_for(false);
        events.started();
        events.planned(10, None);
        events.object_done("docs/a", None);
        events.count_abandoned();
        let fallback = CopyDecision::DownloadUpload {
            trigger: crate::transfer_dag_single_file::CopyFallbackTrigger::CapabilityUnavailable,
        };
        assert_eq!(events.finished(Ok(fallback)), Ok(()));
        assert_eq!(
            shape(&sink),
            vec![
                ("start".to_string(), None),
                ("progress".to_string(), Some((0, 10, Some(10)))),
                ("progress".to_string(), Some((1, 10, Some(10)))),
                ("progress".to_string(), Some((0, 0, Some(0)))),
                ("complete".to_string(), None),
            ]
        );
        let last = sink.events.lock().unwrap().last().unwrap().clone();
        let message = last.message.unwrap_or_default();
        assert!(
            message.starts_with("Copied through this computer"),
            "{message}"
        );
    }

    /// A provider that copies in one request reports nothing between start
    /// and end: no progress with a made-up total.
    #[test]
    fn an_opaque_copy_sends_no_progress() {
        let (sink, events) = events_for(false);
        events.started();
        assert_eq!(events.finished(Ok(CopyDecision::ServerSide)), Ok(()));
        assert_eq!(
            shape(&sink),
            vec![("start".to_string(), None), ("complete".to_string(), None)]
        );
    }

    #[test]
    fn a_stop_is_reported_with_what_was_copied() {
        let (sink, events) = events_for(true);
        assert!(events.should_stop());
        events.started();
        events.planned(5, None);
        events.object_done("docs/a", None);
        let answer = events.finished(Err(ProviderError::Cancelled));
        let message = answer.expect_err("a stop is not a success");
        assert!(message.contains("after 1 of 5 objects"), "{message}");
        assert!(message.contains("/bucket/docs/ is unchanged"), "{message}");
        let recorded = shape(&sink);
        assert_eq!(
            recorded.last(),
            Some(&("cancelled".to_string(), Some((1, 5, Some(5)))))
        );
        let last = sink.events.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.message.as_deref(), Some(message.as_str()));
    }

    /// CodeRabbit on #1752: a copy whose objects partly went through this
    /// computer (the server refused them) does not end saying it all
    /// happened server-side.
    #[test]
    fn a_copy_with_relayed_objects_says_how_many_went_through_this_computer() {
        let (sink, events) = events_for(true);
        events.planned(3, None);
        events.object_done("a", None);
        events.object_relayed();
        events.object_done("b", None);
        events.object_done("c", None);
        events
            .finished(Ok(CopyDecision::ServerSide))
            .expect("a finished copy");
        let last = sink.events.lock().unwrap().last().cloned().unwrap();
        let message = last.message.unwrap();
        assert!(message.contains("1 through this computer"), "{message}");
        assert!(message.contains("Copied 3 of 3 objects"), "{message}");
        // When every object did, none is called server-side.
        let (sink, events) = events_for(true);
        events.planned(1, None);
        events.object_relayed();
        events.object_done("a", None);
        events
            .finished(Ok(CopyDecision::ServerSide))
            .expect("a finished copy");
        let last = sink.events.lock().unwrap().last().cloned().unwrap();
        let message = last.message.unwrap();
        assert!(message.contains("through this computer"), "{message}");
        assert!(!message.contains("server-side"), "{message}");
    }

    /// CodeRabbit on #1752: a stop that ended only the wait for a job the
    /// server accepted says the server may still complete it, and keeps the
    /// stop wording the GUI classifies by; it never tells the user to remove
    /// the destination as if the writes had stopped.
    #[test]
    fn a_stopped_wait_for_a_server_job_says_the_job_may_still_complete() {
        let (sink, events) = events_for(true);
        events.server_job_continues();
        let message = events
            .finished(Err(ProviderError::Cancelled))
            .expect_err("a stop is not a success");
        assert!(message.starts_with("Copy of "), "{message}");
        assert!(message.contains(" stopped "), "{message}");
        assert!(message.contains("may still complete it"), "{message}");
        assert!(!message.contains("remove "), "{message}");
        let last = sink.events.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last.event_type, "cancelled");
        assert_eq!(last.message.as_deref(), Some(message.as_str()));
    }

    #[test]
    fn a_failure_is_an_error_event_with_the_cause() {
        let (sink, events) = events_for(false);
        events.started();
        let answer = events.finished(Err(ProviderError::NotFound("/bucket/docs/".into())));
        let message = answer.expect_err("a failure");
        assert!(message.starts_with("Failed to copy: "), "{message}");
        assert_eq!(shape(&sink).last(), Some(&("error".to_string(), None)));
    }

    #[test]
    fn the_shown_name_is_the_source_leaf() {
        assert_eq!(leaf_name("/a/b/docs/"), "docs");
        assert_eq!(leaf_name("/a/file.txt"), "file.txt");
        assert_eq!(leaf_name("/"), "/");
    }

    /// Greptile on #1752: a pasted path can repeat a value the session sent,
    /// and the events and the answer named it raw. A value with a `/` in it
    /// leaves no tail in the shown name, and an error composed outside the
    /// provider is covered too.
    #[test]
    fn no_event_or_answer_shows_a_session_value() {
        const TOKEN: &str = "AbC/dEf+GhIjK/tailOfToken";
        let run = |secrets: Option<Vec<String>>, end: Result<CopyDecision, ProviderError>| {
            let sink = Arc::new(RecordingSink::default());
            let events = ServerCopyEvents::new(
                Arc::clone(&sink) as Arc<dyn TransferEventSink>,
                "copy-1".to_string(),
                &format!("/bucket/{TOKEN}"),
                &format!("/dest/{TOKEN}"),
                Arc::new(AtomicBool::new(false)),
            )
            .withholding(secrets);
            events.started();
            events.planned(2, None);
            let answer = events.finished(end);
            let sent = serde_json::to_string(&*sink.events.lock().unwrap()).unwrap();
            // The page takes the destination from what follows the source.
            let start = sink.events.lock().unwrap()[0].clone();
            let source = format!("{} -> ", start.path.unwrap());
            assert!(start.message.unwrap().starts_with(&source));
            (answer, sent)
        };
        for known in [true, false] {
            for end in [
                Err(ProviderError::Cancelled),
                Err(ProviderError::AlreadyExists(format!(
                    "/dest/{TOKEN}: taken"
                ))),
                Err(ProviderError::PartialCopy(format!("{TOKEN} was left"))),
                Ok(CopyDecision::ServerSide),
            ] {
                let (answer, sent) = run(known.then(|| vec![TOKEN.to_string()]), end);
                for text in [format!("{answer:?}"), sent] {
                    assert!(!text.contains("tailOfToken"), "{text}");
                    assert!(!text.contains("AbC"), "{text}");
                }
            }
        }
        let (answer, sent) = run(Some(Vec::new()), Err(ProviderError::Cancelled));
        assert!(answer.unwrap_err().contains(TOKEN));
        assert!(sent.contains(TOKEN));
    }

    /// Greptile on #1752: parts the server did not confirm as removed are
    /// told at the end, which is still a stop for the page.
    #[test]
    fn an_upload_that_may_remain_is_told_at_the_end() {
        let (sink, events) = events_for(true);
        events.unfinished_upload_remains();
        let message = events.finished(Err(ProviderError::Cancelled)).unwrap_err();
        assert!(
            message.starts_with("Copy of /bucket/docs/ stopped"),
            "{message}"
        );
        assert!(message.contains("multipart upload may remain"), "{message}");
        let sent = sink.events.lock().unwrap()[0].message.clone();
        assert_eq!(sent, Some(message));
    }

    /// Greptile on #1752: a folder copied file by file says how its files
    /// were really copied.
    #[test]
    fn a_file_by_file_copy_says_how_many_went_through_this_computer() {
        let (sink, events) = events_for(false);
        let decision = CopyDecision::FileByFile {
            trigger: CopyFallbackTrigger::CapabilityUnavailable,
            server_side: 3,
            relayed: 1,
        };
        assert_eq!(events.finished(Ok(decision)), Ok(()));
        let message = sink.events.lock().unwrap()[0].message.clone().unwrap();
        assert!(
            message.starts_with("Copied 4 files: 1 through this computer"),
            "{message}"
        );
    }
}
