// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! What AeroCloud's background worker remembers between cycles: when each
//! pair last had its remote folder scanned in full and how soon its provider
//! allows the next scan, and the local changes the watcher reported that no
//! cycle has synced yet.
//!
//! A full scan lists the whole remote folder. It runs at startup (when
//! configured), on "Sync now", at the scheduled interval, and as a fallback
//! when the watcher lost events or a change is too large to sync path by
//! path. The scheduled interval of a pair is the larger of the user's
//! interval and its provider's floor
//! ([`crate::providers::StorageProvider::min_full_scan_interval`]); the
//! floor holds the fallback back too. Between scans the watcher's paths are
//! synced one by one ([`crate::cloud_service::prepare_incremental`]).

use crate::cloud_config::CloudConfig;
use crate::cloud_service::{IncrementalHints, LocalChanges, ProviderScanTraits};
use crate::file_watcher::WatcherEvent;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The interval between two scheduled full scans of a pair: the larger of
/// the user's interval and the provider's floor.
pub fn full_scan_interval(user_interval: Duration, floor: Option<Duration>) -> Duration {
    floor.map_or(user_interval, |floor| user_interval.max(floor))
}

/// A pair's identity for the scheduler, its ledger and the change backlog:
/// the saved profile it syncs with and the paths its baseline is keyed by.
/// The profile is the id the config resolved to
/// ([`CloudConfig::resolved_profile_id`]), so a config naming a profile by
/// id and a pair naming the same one by name are one entry, whichever list
/// they came from. A config not resolved (no vault) is keyed by its pinned
/// id or else its name, each tagged, so a name equal to another profile's id
/// never shares its key. Paths alone were not enough: a placement can give a
/// `~/docs` pair on one server the paths of a `/home/u/docs` pair on another,
/// and a full scan of the first then cleared the second's pending recovery
/// scan and counted its watcher changes as covered.
pub fn pair_key(config: &CloudConfig) -> String {
    let pinned = config
        .resolved_profile_id
        .as_deref()
        .or(config.server_profile_id.as_deref())
        .filter(|id| !id.trim().is_empty());
    let server = match pinned {
        Some(id) => format!("id:{id}"),
        None => format!("name:{}", config.server_profile),
    };
    format!(
        "{server}\u{0}{}|{}",
        config.local_folder.to_string_lossy(),
        config.remote_folder
    )
}

/// The first wait before a pending full scan whose last attempt failed runs
/// again (e.g. offline/connect error; 7Abf1K). It doubles with each failure in
/// a row up to [`FAILED_SCAN_RETRY_CAP`]: a wrong password is not sent to a
/// server that may lock the account, and a folder that never reads in full is
/// not read again, every half minute.
pub const FAILED_SCAN_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const FAILED_SCAN_RETRY_CAP: Duration = Duration::from_secs(60 * 60);

/// The wait after `attempts` failures in a row: `base`, doubled each time.
fn backoff(attempts: u32, base: Duration, cap: Duration) -> Duration {
    base.saturating_mul(1u32 << attempts.saturating_sub(1).min(16))
        .min(cap)
}

#[derive(Debug, Default, Clone)]
struct PairScanState {
    /// When the last full scan started (attempted, whatever its outcome).
    last_full_scan: Option<Instant>,
    /// Earliest instant a failed pending full scan may be retried.
    retry_after: Option<Instant>,
    /// Full scans that failed in a row, see [`FAILED_SCAN_RETRY_BACKOFF`].
    failed_scans: u32,
    /// Cycles in a row whose Explorer states did not hold when published.
    diverged_badges: u32,
    /// What the provider said the last time a cycle connected.
    traits: Option<ProviderScanTraits>,
    /// Why a retryable full scan was asked for and has not run yet (triggers
    /// automatic retry respecting provider floor and failure backoff).
    pending: Option<String>,
    /// Persistent non-looping reconciliation debt (policy-withheld skips such
    /// as review-required Update files, non-authoritative listings, or
    /// unverified packaged badge commits). Keeps root status Pending without
    /// triggering continuous retry scans; cleared only by a complete,
    /// error-free, conflict-free, authoritative full scan with zero unresolved
    /// skips.
    awaiting_full_reconciliation: bool,
    /// Persistent unresolved conflict state for this pair (Group 11). Cleared
    /// only by a complete, error-free, conflict-free, authoritative full scan
    /// (never cleared by an unrelated incremental pass or partial full scan).
    unresolved_conflicts: bool,
}

impl PairScanState {
    fn floor(&self) -> Option<Duration> {
        self.traits.and_then(|traits| traits.min_full_scan_interval)
    }
}

/// When each pair may have its next full scan.
#[derive(Debug, Default)]
pub struct ScanLedger {
    pairs: HashMap<String, PairScanState>,
}

impl ScanLedger {
    /// Whether a scheduled tick scans the pair in full: never scanned, or
    /// scanned at least [`full_scan_interval`] ago. A floor not learned yet
    /// (no cycle connected) holds nothing back; the first connection learns it.
    pub fn scheduled_full_scan_due(
        &self,
        key: &str,
        now: Instant,
        user_interval: Duration,
    ) -> bool {
        let Some(state) = self.pairs.get(key) else {
            return true;
        };
        state.last_full_scan.is_none_or(|last| {
            now.saturating_duration_since(last) >= full_scan_interval(user_interval, state.floor())
        })
    }

    /// Whether a full scan asked for outside the schedule (the watcher lost
    /// events, a change too large) may run now: only the provider's floor and
    /// any post-failure retry backoff hold it back, not the user's interval.
    pub fn full_scan_allowed(&self, key: &str, now: Instant) -> bool {
        let Some(state) = self.pairs.get(key) else {
            return true;
        };
        if state.retry_after.is_some_and(|ready| now < ready) {
            return false;
        }
        match (state.last_full_scan, state.floor()) {
            (Some(last), Some(floor)) => now.saturating_duration_since(last) >= floor,
            _ => true,
        }
    }

    /// Whether a full scan was asked for this specific pair and is still
    /// pending, independent of whether the provider's floor currently permits
    /// running it.
    pub fn has_pending_full_scan(&self, key: &str) -> bool {
        self.pairs
            .get(key)
            .is_some_and(|state| state.pending.is_some())
    }

    /// Whether this pair still has any unreconciled badge debt (either a
    /// retryable pending full scan OR non-looping reconciliation debt from
    /// policy skips / non-authoritative listings).
    pub fn has_unreconciled_badge_state(&self, key: &str) -> bool {
        self.pairs
            .get(key)
            .is_some_and(|state| state.pending.is_some() || state.awaiting_full_reconciliation)
    }

    /// Whether this pair still has unresolved conflicts from an earlier cycle.
    pub fn has_unresolved_conflicts(&self, key: &str) -> bool {
        self.pairs
            .get(key)
            .is_some_and(|state| state.unresolved_conflicts)
    }

    /// Mark non-looping reconciliation debt for `key` (keeps badge Pending
    /// without scheduling continuous retry scans).
    pub fn note_awaiting_reconciliation(&mut self, key: &str) {
        self.pairs
            .entry(key.to_string())
            .or_default()
            .awaiting_full_reconciliation = true;
    }

    /// Mark persistent unresolved conflicts for `key` (keeps badge Conflict
    /// across unrelated incremental passes without triggering continuous
    /// retry scans).
    pub fn note_unresolved_conflicts(&mut self, key: &str) {
        self.pairs
            .entry(key.to_string())
            .or_default()
            .unresolved_conflicts = true;
    }

    /// Record the outcome of a full scan (both normal `PairRun::Full` and
    /// `PairRun::Incremental` fallback that ran a full scan, Contract B):
    /// - `started` records `last_full_scan` for scan spacing/floor enforcement.
    /// - `completed` anchors the backoff when a retry is armed, so a failed scan
    ///   lasting longer than the backoff still waits all of it after completion.
    /// - When `fully_reconciled` is true, clears `pending`, `retry_after`,
    ///   `awaiting_full_reconciliation`, and `unresolved_conflicts`.
    /// - When `needs_retry` is true (error, incomplete listing, failed paths,
    ///   or deferred paths), arms `pending` if `arm_retry_if_absent` (packaged)
    ///   and sets `retry_after`, further away with each failure in a row.
    /// - When `has_policy_or_non_auth_pending` is true (and `!needs_retry`),
    ///   clears any continuous retry loop while retaining
    ///   `awaiting_full_reconciliation` without arming a continuous retry loop.
    /// - When `has_conflicts` is true, sets `unresolved_conflicts` without
    ///   arming a continuous retry loop.
    #[allow(clippy::too_many_arguments)]
    pub fn record_full_scan_reconciliation(
        &mut self,
        key: &str,
        started: Instant,
        completed: Instant,
        fully_reconciled: bool,
        needs_retry: bool,
        arm_retry_if_absent: bool,
        has_policy_or_non_auth_pending: bool,
        has_conflicts: bool,
    ) {
        let state = self.pairs.entry(key.to_string()).or_default();
        state.last_full_scan = Some(started);
        if fully_reconciled {
            state.pending = None;
            state.retry_after = None;
            state.failed_scans = 0;
            state.awaiting_full_reconciliation = false;
            state.unresolved_conflicts = false;
            return;
        }
        if has_conflicts {
            state.unresolved_conflicts = true;
        }
        if has_policy_or_non_auth_pending {
            state.awaiting_full_reconciliation = true;
        }
        if needs_retry {
            if arm_retry_if_absent && state.pending.is_none() {
                state.pending = Some("incomplete or failed full scan".to_string());
            }
            state.failed_scans = state.failed_scans.saturating_add(1);
            if state.pending.is_some() {
                let wait = backoff(
                    state.failed_scans,
                    FAILED_SCAN_RETRY_BACKOFF,
                    FAILED_SCAN_RETRY_CAP,
                );
                state.retry_after = Some(completed.max(started) + wait);
            }
        } else {
            // Non-transient hold (e.g. policy skip, persistent conflict, or
            // non-authoritative provider): clear any retryable `pending` loop
            // so the worker waits for an event, user resolution, or ordinary
            // scheduled scan instead of spinning.
            state.pending = None;
            state.retry_after = None;
            state.failed_scans = 0;
            if !has_conflicts {
                state.awaiting_full_reconciliation = true;
            }
        }
    }

    /// Whether a full scan was asked for and may run now.
    pub fn pending_full_scan_due(&self, key: &str, now: Instant) -> bool {
        self.has_pending_full_scan(key) && self.full_scan_allowed(key, now)
    }

    /// Whether any pair waits for a full scan it asked for.
    pub fn any_pending(&self) -> bool {
        self.pairs.values().any(|state| state.pending.is_some())
    }

    /// Ask for a full scan of the pair, to run as soon as its floor allows.
    /// The first reason is kept.
    pub fn request_full_scan(&mut self, key: &str, reason: &str) {
        let state = self.pairs.entry(key.to_string()).or_default();
        if state.pending.is_none() {
            tracing::info!("AeroCloud: full scan asked for {key}: {reason}");
            state.pending = Some(reason.to_string());
        }
    }

    /// Ask for a full scan of the pair with a retry backoff window so a
    /// repeated commit/replay divergence waits longer each time (and the
    /// provider floor) instead of spinning, until [`Self::note_badges_held`].
    pub fn request_full_scan_with_backoff(&mut self, key: &str, reason: &str, now: Instant) {
        self.request_full_scan(key, reason);
        let state = self.pairs.entry(key.to_string()).or_default();
        state.diverged_badges = state.diverged_badges.saturating_add(1);
        let ready = now
            + backoff(
                state.diverged_badges,
                FAILED_SCAN_RETRY_BACKOFF,
                FAILED_SCAN_RETRY_CAP,
            );
        state.retry_after = Some(state.retry_after.map_or(ready, |prev| prev.max(ready)));
    }

    /// A cycle of the pair published its Explorer states and they held.
    pub fn note_badges_held(&mut self, key: &str) {
        if let Some(state) = self.pairs.get_mut(key) {
            state.diverged_badges = 0;
        }
    }

    /// The scan that ended at `completed` could not read everything. The
    /// changes it may have missed stay for a pass of their own; when that pass
    /// asks for a full scan again, this keeps the two from taking turns.
    pub fn hold_full_scan_after_incomplete(&mut self, key: &str, completed: Instant) {
        let state = self.pairs.entry(key.to_string()).or_default();
        let ready = completed + FAILED_SCAN_RETRY_BACKOFF;
        state.retry_after = state.retry_after.max(Some(ready));
    }

    /// The worker starts, at launch or after a change of the settings: what
    /// failed under the old ones is tried again without the wait it earned.
    pub fn forget_retry_waits(&mut self) {
        for state in self.pairs.values_mut() {
            state.failed_scans = 0;
            state.diverged_badges = 0;
            state.retry_after = None;
        }
    }

    /// [`Self::request_full_scan`] for a pair the user just added, turned on or
    /// corrected: it does not wait for the retry of one that failed before.
    pub fn request_first_scan(&mut self, key: &str) {
        self.request_full_scan(key, "the pair is new or was turned on");
        if let Some(state) = self.pairs.get_mut(key) {
            state.retry_after = None;
            state.failed_scans = 0;
            state.diverged_badges = 0;
        }
    }

    /// A full scan of the pair started at `at`: it answers any request.
    #[cfg(test)]
    pub fn record_full_scan(&mut self, key: &str, at: Instant) {
        self.record_full_scan_attempt(key, at, true);
    }

    /// "Sync now" starts a full scan of the pair at `at`. Only the time is
    /// recorded, for the provider's floor: how the scan ends is not known yet.
    ///
    /// On an unpackaged build the scan answers the request made before it, so
    /// that request is handed to the caller. It must leave the ledger now: the
    /// background worker keeps asking while the scan runs, and a request made
    /// in the meantime is about something the scan may have missed. A packaged
    /// request stays, since only the background cycle publishes the Explorer
    /// states it waits for.
    fn start_manual_full_scan(
        &mut self,
        key: &str,
        at: Instant,
        packaged: bool,
    ) -> Option<AnsweredRequest> {
        let state = self.pairs.entry(key.to_string()).or_default();
        state.last_full_scan = Some(at);
        // The user asks again: the waits earned by failures start over.
        state.failed_scans = 0;
        state.diverged_badges = 0;
        let retry_after = state.retry_after.take();
        if packaged {
            return None;
        }
        state.pending.take().map(|reason| AnsweredRequest {
            reason,
            retry_after,
        })
    }

    /// "Sync now" did not finish its scan: the request it had answered counts
    /// again, unless a newer one took its place, and the pair waits the longer
    /// of the delays. A packaged pair asks for a scan if it had not, as it does
    /// after a failed background scan.
    fn manual_full_scan_unfinished(
        &mut self,
        key: &str,
        now: Instant,
        answered: Option<AnsweredRequest>,
        packaged: bool,
    ) {
        let state = self.pairs.entry(key.to_string()).or_default();
        if let Some(answered) = answered {
            state.pending.get_or_insert(answered.reason);
            state.retry_after = state.retry_after.max(answered.retry_after);
        }
        if packaged && state.pending.is_none() {
            state.pending = Some("Sync now did not finish its scan".to_string());
        }
        if state.pending.is_some() {
            state.retry_after = state.retry_after.max(Some(now + FAILED_SCAN_RETRY_BACKOFF));
        }
    }

    /// The key the scan started at `started` under `key` is kept under now: a
    /// pair keyed again while it ran took its state along (see [`Self::moved`]).
    /// No other scan can change `last_full_scan` meanwhile: every scan path
    /// holds the same `CloudSyncGuard`.
    fn key_of_scan(&self, key: &str, started: Instant) -> String {
        if self.pairs.contains_key(key) {
            return key.to_string();
        }
        self.pairs
            .iter()
            .find(|(_, state)| state.last_full_scan == Some(started))
            .map_or_else(|| key.to_string(), |(moved, _)| moved.clone())
    }

    /// Record a full-scan attempt at `at`. Always updates `last_full_scan` for
    /// scan spacing, but clears a pending reconciliation request ONLY when
    /// `succeeded` is true; on failure (e.g. connect error) keeps `pending`
    /// armed with retry backoff so gap edits sync once connectivity returns
    /// without needing a second watcher event (7Abf1K).
    #[cfg(test)]
    pub fn record_full_scan_attempt(&mut self, key: &str, at: Instant, succeeded: bool) {
        let state = self.pairs.entry(key.to_string()).or_default();
        state.last_full_scan = Some(at);
        if succeeded {
            state.pending = None;
            state.retry_after = None;
        } else if state.pending.is_some() {
            state.retry_after = Some(at + FAILED_SCAN_RETRY_BACKOFF);
        }
    }

    /// The pair keyed `from` connected and is now keyed `to`: a `~/...`
    /// remote folder placed under the login folder on this connect. What the
    /// ledger knew under the old key moves to the new one, so a request made
    /// before the placement is answered there, and nothing stays pending
    /// under a key no pair has any more.
    pub fn moved(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let Some(old) = self.pairs.remove(from) else {
            return;
        };
        let state = self.pairs.entry(to.to_string()).or_default();
        state.last_full_scan = state.last_full_scan.max(old.last_full_scan);
        state.traits = state.traits.or(old.traits);
        state.pending = state.pending.take().or(old.pending);
        state.retry_after = state.retry_after.max(old.retry_after);
        state.awaiting_full_reconciliation |= old.awaiting_full_reconciliation;
        state.unresolved_conflicts |= old.unresolved_conflicts;
    }

    /// As [`Self::moved`], for a key that another pair still uses: the state
    /// is merged into `to` and kept under `from`.
    pub fn copied(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let Some(old) = self.pairs.get(from).cloned() else {
            return;
        };
        let state = self.pairs.entry(to.to_string()).or_default();
        state.last_full_scan = state.last_full_scan.max(old.last_full_scan);
        state.traits = state.traits.or(old.traits);
        state.pending = state.pending.take().or(old.pending);
        state.retry_after = state.retry_after.max(old.retry_after);
        state.awaiting_full_reconciliation |= old.awaiting_full_reconciliation;
        state.unresolved_conflicts |= old.unresolved_conflicts;
    }

    /// Remember what a connected provider said about scanning.
    pub fn learn(&mut self, key: &str, traits: ProviderScanTraits) {
        self.pairs.entry(key.to_string()).or_default().traits = Some(traits);
    }

    /// What the incremental pass of the pair may assume before connecting.
    pub fn hints(&self, key: &str, config: &CloudConfig) -> IncrementalHints {
        let exact_sizes = self
            .pairs
            .get(key)
            .and_then(|state| state.traits)
            .is_none_or(|traits| traits.exact_sizes);
        IncrementalHints {
            // The compress overlay always sizes on the wire.
            compare_size: exact_sizes && !config.compress_enabled,
        }
    }
}

/// A request a "Sync now" took out of the ledger, to put back if it fails.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AnsweredRequest {
    reason: String,
    retry_after: Option<Instant>,
}

/// The full scan of a "Sync now", from its start to its end. Dropped without
/// [`Self::complete`] (an error, an early return, a cancelled task), it puts
/// back the request the scan had answered.
#[derive(Debug)]
#[must_use = "dropping it at once reports the scan as unfinished"]
pub struct ManualFullScan {
    key: String,
    started: Instant,
    packaged: bool,
    answered: Option<AnsweredRequest>,
    completed: bool,
}

impl ManualFullScan {
    pub fn start(key: &str, packaged: bool) -> Self {
        let started = Instant::now();
        Self {
            key: key.to_string(),
            started,
            packaged,
            answered: ledger().start_manual_full_scan(key, started, packaged),
            completed: false,
        }
    }

    /// The scan read everything and nothing failed. On a packaged build,
    /// `badges_to_confirm` says that it left Explorer states only a background
    /// cycle can publish: one is asked for. That cycle answers the request also
    /// when it finds the same items left out or in conflict.
    pub fn complete(mut self, badges_to_confirm: bool) {
        self.completed = true;
        if self.packaged && badges_to_confirm {
            let mut ledger = ledger();
            let key = ledger.key_of_scan(&self.key, self.started);
            ledger.request_full_scan(&key, "Sync now left Explorer states to confirm");
        }
    }
}

impl Drop for ManualFullScan {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut ledger = ledger();
        let key = ledger.key_of_scan(&self.key, self.started);
        ledger.manual_full_scan_unfinished(
            &key,
            Instant::now(),
            self.answered.take(),
            self.packaged,
        );
    }
}

/// The ledger the worker and "Sync now" share.
pub fn ledger() -> MutexGuard<'static, ScanLedger> {
    static LEDGER: LazyLock<Mutex<ScanLedger>> = LazyLock::new(Mutex::default);
    LEDGER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The most changed paths the backlog holds. Past it the change is the whole
/// tree, and the backlog reports an overflow (a full scan) instead.
const BACKLOG_PATH_CAP: usize = 100_000;

/// The first wait before a path whose sync failed is tried again; it doubles
/// with each failure up to [`RETRY_DELAY_CAP`].
const RETRY_DELAY_BASE: Duration = FAILED_SCAN_RETRY_BACKOFF;
const RETRY_DELAY_CAP: Duration = Duration::from_secs(30 * 60);

/// The wait before the next try of a path that failed `attempts` times.
pub fn retry_delay(attempts: u32) -> Duration {
    backoff(attempts, RETRY_DELAY_BASE, RETRY_DELAY_CAP)
}

#[derive(Debug, Clone)]
struct Pending {
    /// How many cycles tried the path and failed.
    attempts: u32,
    /// Not handed out before this.
    not_before: Option<Instant>,
    /// Pairs that already covered this exact event generation.
    covered: HashSet<String>,
}

/// Local changes the watcher reported that no cycle has synced yet.
///
/// A path stays until every pair that holds it ran a cycle over it. One whose
/// sync failed for a reason worth retrying comes back after
/// [`retry_delay`]: the next watcher event names only its own paths, so a
/// path dropped on a failure would wait for the next full scan.
#[derive(Debug, Default)]
pub struct ChangeBacklog {
    paths: BTreeMap<PathBuf, Pending>,
    renames: BTreeMap<(PathBuf, PathBuf), HashSet<String>>,
}

/// Whether `path` is under `root` (or is it), the root also read with its
/// links resolved (FSEvents reports resolved paths).
fn under_root(path: &Path, root: &Path, resolved: Option<&Path>) -> bool {
    path.starts_with(root) || resolved.is_some_and(|resolved| path.starts_with(resolved))
}

fn resolved(root: &Path) -> Option<PathBuf> {
    root.canonicalize().ok().filter(|resolved| resolved != root)
}

impl ChangeBacklog {
    /// Take in a watcher event. Returns true when the event says changes were
    /// lost, or the backlog outgrew its cap (it is then emptied): only a full
    /// scan sees everything that changed.
    pub fn absorb(&mut self, event: WatcherEvent) -> bool {
        for path in event.paths {
            // A fresh change of a path that is waiting to be tried again
            // makes it ready now.
            self.paths.insert(
                path,
                Pending {
                    attempts: 0,
                    not_before: None,
                    covered: HashSet::new(),
                },
            );
        }
        for rename in event.renames {
            self.renames.insert(rename, HashSet::new());
        }
        if self.paths.len() > BACKLOG_PATH_CAP || self.renames.len() > BACKLOG_PATH_CAP {
            self.paths.clear();
            self.renames.clear();
            return true;
        }
        event.overflow
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.renames.is_empty()
    }

    /// The changes under `root` that are ready at `now`.
    pub fn changes_for(&self, pair: &str, root: &Path, now: Instant) -> LocalChanges {
        self.changes(Some(pair), root, now)
    }

    #[cfg(test)]
    fn changes_under(&self, root: &Path, now: Instant) -> LocalChanges {
        self.changes(None, root, now)
    }

    fn changes(&self, pair: Option<&str>, root: &Path, now: Instant) -> LocalChanges {
        let resolved = resolved(root);
        let ready = |path: &Path| {
            self.paths
                .get(path)
                .is_none_or(|pending| pending.not_before.is_none_or(|at| at <= now))
        };
        LocalChanges {
            paths: self
                .paths
                .iter()
                .filter(|(path, pending)| {
                    under_root(path, root, resolved.as_deref())
                        && ready(path)
                        && pair.is_none_or(|key| !pending.covered.contains(key))
                })
                .map(|(path, _)| path.clone())
                .collect(),
            renames: self
                .renames
                .iter()
                .filter(|((from, to), covered)| {
                    (under_root(from, root, resolved.as_deref())
                        || under_root(to, root, resolved.as_deref()))
                        && ready(from)
                        && ready(to)
                        && pair.is_none_or(|key| !covered.contains(key))
                })
                .map(|((from, to), _)| (from.clone(), to.clone()))
                .collect(),
        }
    }

    /// How long until the next path waiting to be tried again is ready,
    /// `None` when none waits.
    pub fn next_retry_in(&self, now: Instant) -> Option<Duration> {
        self.paths
            .values()
            .filter_map(|pending| pending.not_before)
            .map(|at| at.saturating_duration_since(now))
            .min()
    }

    /// Forget the changes the cycle synced. `roots` are the local folders of
    /// the enabled pairs and what each covered this cycle. A full scan also
    /// covers deferred retries, but only for its own pair: any overlapping
    /// idle pair or pass that has not read a retry keeps that change alive.
    /// A path no enabled pair holds is dropped. Renames are handed out once:
    /// a pass that does not replay one still syncs both of its paths.
    pub fn settle<K: AsRef<str>>(&mut self, roots: &[(K, &Path, PairJob)], now: Instant) {
        let roots: Vec<(&str, &Path, Option<PathBuf>, PairJob)> = roots
            .iter()
            .map(|(key, root, job)| (key.as_ref(), *root, resolved(root), *job))
            .collect();
        let active: HashSet<&str> = roots.iter().map(|(key, _, _, _)| *key).collect();
        self.paths.retain(|path, pending| {
            pending.covered.retain(|key| active.contains(key.as_str()));
            let ready = pending.not_before.is_none_or(|at| at <= now);
            let mut waits = false;
            for (key, root, resolved, job) in &roots {
                if under_root(path, root, resolved.as_deref()) {
                    if *job == PairJob::FullScan || (*job == PairJob::Changes && ready) {
                        pending.covered.insert((*key).to_string());
                    }
                    waits |= !pending.covered.contains(*key);
                }
            }
            waits
        });
        self.renames.retain(|(from, to), covered| {
            covered.retain(|key| active.contains(key.as_str()));
            let mut waits = false;
            for (key, root, resolved, job) in &roots {
                if under_root(from, root, resolved.as_deref())
                    || under_root(to, root, resolved.as_deref())
                {
                    if *job != PairJob::Idle {
                        covered.insert((*key).to_string());
                    }
                    waits |= !covered.contains(*key);
                }
            }
            waits
        });
    }

    /// Put back `paths` whose sync failed for a reason worth retrying: they
    /// are handed out again after [`retry_delay`].
    pub fn retry(&mut self, paths: impl IntoIterator<Item = PathBuf>, now: Instant) {
        for path in paths {
            let attempts = self
                .paths
                .get(&path)
                .map_or(0, |pending| pending.attempts)
                .saturating_add(1);
            self.paths.insert(
                path,
                Pending {
                    attempts,
                    not_before: Some(now + retry_delay(attempts)),
                    covered: HashSet::new(),
                },
            );
        }
    }

    /// Merge another backlog into `self`, preserving every pending path and
    /// rename. Used to carry queued watcher changes across a Quit-triggered
    /// worker restart (7AWzXr). Returns true if merging exceeded the cap and
    /// requires a full scan instead.
    pub fn merge_from(&mut self, other: ChangeBacklog) -> bool {
        for (path, pending) in other.paths {
            self.paths.entry(path).or_insert(pending);
        }
        for (rename, covered) in other.renames {
            self.renames.entry(rename).or_insert(covered);
        }
        if self.paths.len() > BACKLOG_PATH_CAP || self.renames.len() > BACKLOG_PATH_CAP {
            self.paths.clear();
            self.renames.clear();
            return true;
        }
        false
    }
}

static PRESERVED_BACKLOG: LazyLock<Mutex<ChangeBacklog>> = LazyLock::new(Mutex::default);

/// Stash unsynced watcher changes when a background worker exits so a
/// restarted worker (after Quit cancel or timeout recovery) syncs them without
/// waiting for a second filesystem event (7AWzXr).
pub fn preserve_backlog(backlog: ChangeBacklog) -> bool {
    if backlog.is_empty() {
        return false;
    }
    let mut slot = PRESERVED_BACKLOG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.merge_from(backlog)
}

/// Take any watcher changes preserved from a previous worker exit.
pub fn take_preserved_backlog() -> ChangeBacklog {
    let mut slot = PRESERVED_BACKLOG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::take(&mut *slot)
}

/// What one pair does in a cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairJob {
    /// List the whole remote folder.
    FullScan,
    /// Sync the watcher's paths under the pair's folder.
    Changes,
    /// Nothing.
    Idle,
}

/// What a pair does this cycle. `startup` scans every pair in full whatever
/// its floor (the user asked for it); a scheduled tick scans a pair whose
/// interval has elapsed; a full scan asked for runs once its floor allows,
/// like the watcher's own changes only once `watcher_ready` (the cooldown is
/// over and no folder transfer runs).
pub fn choose_pair_job(
    ledger: &ScanLedger,
    key: &str,
    now: Instant,
    user_interval: Duration,
    startup: bool,
    scheduled_tick: bool,
    watcher_ready: bool,
) -> PairJob {
    if startup
        || (scheduled_tick && ledger.scheduled_full_scan_due(key, now, user_interval))
        || (watcher_ready && ledger.pending_full_scan_due(key, now))
    {
        PairJob::FullScan
    } else if watcher_ready {
        PairJob::Changes
    } else {
        PairJob::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watcher::WatcherEventKind;

    /// A pair the user corrects or turns on again does not wait for the retry of
    /// the scan that failed, nor for the one of the Explorer states that did not
    /// hold, and the next failure waits as the first one does.
    #[test]
    fn a_pair_the_user_corrects_is_scanned_without_the_wait_it_had_earned() {
        let mut ledger = ScanLedger::default();
        let secs = Duration::from_secs;
        let fails = |ledger: &mut ScanLedger, at: Instant| {
            ledger.record_full_scan_reconciliation("p", at, at, false, true, false, false, false)
        };
        let mut at = Instant::now();
        ledger.request_first_scan("p");
        assert!(ledger.pending_full_scan_due("p", at));
        for wait in [30, 60, 120] {
            fails(&mut ledger, at);
            assert!(!ledger.pending_full_scan_due("p", at + secs(wait - 1)));
            at += secs(wait);
            assert!(ledger.pending_full_scan_due("p", at), "{wait}");
        }
        fails(&mut ledger, at);
        ledger.request_full_scan_with_backoff("p", "the states did not hold", at);
        ledger.request_first_scan("p");
        assert!(ledger.pending_full_scan_due("p", at), "corrected");
        fails(&mut ledger, at);
        assert!(ledger.pending_full_scan_due("p", at + secs(30)));
        ledger.request_first_scan("p");
        ledger.request_full_scan_with_backoff("p", "the states did not hold", at);
        assert!(ledger.pending_full_scan_due("p", at + secs(30)));
    }

    /// A pair whose `~/...` folder was placed on a connect moves to another
    /// key: what the ledger held under the old one follows it, a scan
    /// recorded after the move answers a request made before it, and the old
    /// key keeps nothing pending.
    #[test]
    fn a_placed_pair_takes_its_scan_state_to_the_new_key() {
        let now = Instant::now();
        let traits = ProviderScanTraits {
            min_full_scan_interval: Some(Duration::from_secs(1800)),
            exact_sizes: true,
        };
        let mut ledger = ScanLedger::default();
        ledger.learn("l|~/docs", traits);
        ledger.request_full_scan("l|~/docs", "the watcher lost events");
        ledger.moved("l|~/docs", "l|/home/u/docs");
        assert!(!ledger.pairs.contains_key("l|~/docs"));
        assert!(ledger.pending_full_scan_due("l|/home/u/docs", now));
        assert_eq!(ledger.pairs["l|/home/u/docs"].traits, Some(traits));
        ledger.record_full_scan("l|/home/u/docs", now);
        assert!(!ledger.any_pending());
        // The floor learned under the old key holds the next scan back.
        assert!(!ledger.full_scan_allowed("l|/home/u/docs", now + Duration::from_secs(60)));

        // Moving onto a key that knows more keeps the newer scan and its
        // own request; a key that did not change moves nothing.
        let mut ledger = ScanLedger::default();
        ledger.record_full_scan("l|~/a", now);
        ledger.record_full_scan("l|/h/a", now + Duration::from_secs(5));
        ledger.request_full_scan("l|/h/a", "kept");
        ledger.moved("l|~/a", "l|/h/a");
        assert_eq!(
            ledger.pairs["l|/h/a"].last_full_scan,
            Some(now + Duration::from_secs(5))
        );
        assert_eq!(ledger.pairs["l|/h/a"].pending.as_deref(), Some("kept"));
        ledger.moved("l|/h/a", "l|/h/a");
        assert!(ledger.pairs.contains_key("l|/h/a"));
        ledger.moved("l|missing", "l|/h/a");
        assert_eq!(ledger.pairs.len(), 1);
    }

    /// A key another pair still uses keeps its state when it is copied.
    #[test]
    fn a_copied_pair_keeps_its_scan_state_under_both_keys() {
        let mut ledger = ScanLedger::default();
        ledger.request_full_scan("l|~/docs", "the watcher lost events");
        ledger.copied("l|~/docs", "l|/home/u/docs");
        let now = Instant::now();
        assert!(ledger.pending_full_scan_due("l|~/docs", now));
        assert!(ledger.pending_full_scan_due("l|/home/u/docs", now));
        ledger.record_full_scan("l|/home/u/docs", now);
        assert!(ledger.pending_full_scan_due("l|~/docs", now));
    }

    const HOUR: Duration = Duration::from_secs(3600);
    const FIVE_MIN: Duration = Duration::from_secs(300);

    /// What the shared ledger holds for a pair of its own per test.
    fn pending(key: &str) -> Option<String> {
        ledger()
            .pairs
            .get(key)
            .and_then(|state| state.pending.clone())
    }

    fn waits_a_backoff(key: &str) -> bool {
        let now = Instant::now();
        let ledger = ledger();
        !ledger.full_scan_allowed(key, now)
            && ledger.full_scan_allowed(key, now + FAILED_SCAN_RETRY_BACKOFF)
    }

    /// A packaged pair whose badges diverged keeps its request through a
    /// successful "Sync now", which publishes none: the next background cycle
    /// confirms them, closes the request, and asks for nothing more.
    #[test]
    fn a_packaged_sync_now_leaves_the_confirmation_to_the_background_cycle() {
        let key = "manual|packaged|diverged";
        ledger().request_full_scan(key, "badge verification diverged");
        ManualFullScan::start(key, true).complete(false);
        assert_eq!(pending(key).as_deref(), Some("badge verification diverged"));
        assert!(ledger().pending_full_scan_due(key, Instant::now()));

        let now = Instant::now();
        ledger().record_full_scan_reconciliation(key, now, now, true, false, true, false, false);
        assert_eq!(pending(key), None);
        let job = choose_pair_job(
            &ledger(),
            key,
            now + Duration::from_secs(60),
            HOUR,
            false,
            true,
            true,
        );
        assert_eq!(job, PairJob::Changes, "no scan starts on its own");
    }

    /// Without a request, a packaged "Sync now" asks for one only when it left
    /// states to confirm.
    #[test]
    fn a_packaged_sync_now_asks_for_a_cycle_only_for_states_it_left() {
        let quiet = "manual|packaged|quiet";
        ManualFullScan::start(quiet, true).complete(false);
        assert_eq!(pending(quiet), None);
        let wrote = "manual|packaged|wrote";
        ManualFullScan::start(wrote, true).complete(true);
        assert!(ledger().pending_full_scan_due(wrote, Instant::now()));
        let unpackaged = "manual|unpackaged|wrote";
        ManualFullScan::start(unpackaged, false).complete(true);
        assert_eq!(pending(unpackaged), None);
    }

    /// An unfinished "Sync now" answered nothing: the request it had taken is
    /// back, with a delay, however the scan ended.
    #[test]
    fn an_unfinished_sync_now_puts_the_request_back() {
        for packaged in [false, true] {
            let key = format!("manual|unfinished|{packaged}");
            ledger().request_full_scan(&key, "the watcher lost events");
            drop(ManualFullScan::start(&key, packaged));
            assert_eq!(pending(&key).as_deref(), Some("the watcher lost events"));
            assert!(waits_a_backoff(&key));
        }
        let idle = "manual|unfinished|idle";
        drop(ManualFullScan::start(idle, false));
        assert_eq!(pending(idle), None, "nothing had been asked for");
    }

    /// The background worker keeps asking while an unpackaged "Sync now" runs:
    /// its scan answers the earlier request, never the one made meanwhile.
    #[test]
    fn an_unpackaged_sync_now_answers_only_the_requests_made_before_it() {
        let key = "manual|unpackaged|answered";
        ledger().request_full_scan(key, "earlier");
        ManualFullScan::start(key, false).complete(false);
        assert_eq!(pending(key), None);

        let key = "manual|unpackaged|meanwhile";
        ledger().request_full_scan(key, "earlier");
        let scan = ManualFullScan::start(key, false);
        ledger().request_full_scan(key, "meanwhile");
        scan.complete(false);
        assert_eq!(pending(key).as_deref(), Some("meanwhile"));

        // The scan fails: the newer request stays, the longer delay holds.
        let far = Instant::now() + HOUR;
        ledger().request_full_scan_with_backoff(key, "meanwhile", far);
        let scan = ManualFullScan::start(key, false);
        ledger().request_full_scan(key, "newer");
        drop(scan);
        assert_eq!(pending(key).as_deref(), Some("newer"));
        assert!(!ledger().full_scan_allowed(key, far));
    }

    /// The pair can be keyed again while the scan runs (its `~/...` folder is
    /// placed): the request goes back under the key it has then.
    #[test]
    fn an_unfinished_sync_now_follows_the_pair_to_its_new_key() {
        let (from, to) = ("manual|moved|~/docs", "manual|moved|/home/u/docs");
        ledger().request_full_scan(from, "the watcher lost events");
        let scan = ManualFullScan::start(from, false);
        ledger().moved(from, to);
        drop(scan);
        assert_eq!(pending(from), None);
        assert_eq!(pending(to).as_deref(), Some("the watcher lost events"));
    }

    fn traits(floor: Option<Duration>) -> ProviderScanTraits {
        ProviderScanTraits {
            min_full_scan_interval: floor,
            exact_sizes: true,
        }
    }

    #[test]
    fn the_interval_is_the_larger_of_the_users_and_the_floor() {
        assert_eq!(full_scan_interval(FIVE_MIN, None), FIVE_MIN);
        assert_eq!(full_scan_interval(FIVE_MIN, Some(HOUR)), HOUR);
        assert_eq!(full_scan_interval(2 * HOUR, Some(HOUR)), 2 * HOUR);
    }

    /// The scheduler of a pair whose provider declares an hour: a tick every
    /// five minutes scans it once an hour, while a pair without a floor is
    /// scanned at every tick.
    #[test]
    fn a_scheduled_tick_scans_a_floored_pair_only_once_its_floor_elapsed() {
        let start = Instant::now();
        let mut ledger = ScanLedger::default();
        assert!(
            ledger.scheduled_full_scan_due("p", start, FIVE_MIN),
            "never scanned"
        );
        ledger.record_full_scan("p", start);
        ledger.learn("p", traits(Some(HOUR)));
        ledger.record_full_scan("q", start);
        ledger.learn("q", traits(None));
        for minutes in [5, 30, 59] {
            let now = start + Duration::from_secs(minutes * 60);
            assert!(
                !ledger.scheduled_full_scan_due("p", now, FIVE_MIN),
                "{minutes} min"
            );
            assert!(
                ledger.scheduled_full_scan_due("q", now, FIVE_MIN),
                "{minutes} min"
            );
        }
        assert!(ledger.scheduled_full_scan_due("p", start + HOUR, FIVE_MIN));
        // The user's interval still wins when it is the larger.
        assert!(!ledger.scheduled_full_scan_due("p", start + HOUR, 2 * HOUR));
    }

    /// A manual "Sync now" is the first scan of a pair: it records the scan
    /// (`trigger_cloud_sync`) and, on connecting, the provider's traits
    /// (`sync_one_config`). A pair whose provider declares a 30 minute floor
    /// then holds its scheduled scans back even though the user's interval is
    /// five minutes. Without the traits learned, the next tick scans again.
    #[test]
    fn a_manual_first_scan_holds_the_next_scheduled_scan_back_for_the_floor() {
        let half_hour = Duration::from_secs(30 * 60);
        let start = Instant::now();
        let mut learned = ScanLedger::default();
        learned.record_full_scan("p", start);
        learned.learn("p", traits(Some(half_hour)));
        for minutes in [5, 10, 29] {
            let now = start + Duration::from_secs(minutes * 60);
            assert!(
                !learned.scheduled_full_scan_due("p", now, FIVE_MIN),
                "{minutes} min after a manual scan"
            );
        }
        assert!(learned.scheduled_full_scan_due("p", start + half_hour, FIVE_MIN));

        // The same pair with its traits never learned scans again at once: the
        // gap the learn call in `sync_one_config` closes.
        let mut unlearned = ScanLedger::default();
        unlearned.record_full_scan("p", start);
        assert!(unlearned.scheduled_full_scan_due(
            "p",
            start + Duration::from_secs(5 * 60),
            FIVE_MIN
        ));
    }

    /// A full scan asked for outside the schedule waits for the floor only:
    /// not for the user's interval, and never sooner than the floor.
    #[test]
    fn a_requested_full_scan_waits_for_the_floor_and_not_the_users_interval() {
        let start = Instant::now();
        let mut ledger = ScanLedger::default();
        ledger.record_full_scan("p", start);
        ledger.learn("p", traits(Some(HOUR)));
        assert!(!ledger.pending_full_scan_due("p", start), "nothing asked");
        ledger.request_full_scan("p", "the watcher lost events");
        assert!(ledger.any_pending());
        assert!(!ledger.pending_full_scan_due("p", start + Duration::from_secs(600)));
        assert!(ledger.pending_full_scan_due("p", start + HOUR));

        ledger.record_full_scan("q", start);
        ledger.learn("q", traits(None));
        ledger.request_full_scan("q", "too many changes");
        assert!(
            ledger.pending_full_scan_due("q", start),
            "without a floor it runs at once, 24 h interval or not"
        );

        ledger.record_full_scan("p", start + HOUR);
        assert!(
            !ledger.pending_full_scan_due("p", start + 2 * HOUR),
            "answered"
        );
        assert!(ledger.any_pending(), "q still waits");
    }

    #[test]
    fn choose_pair_job_follows_the_ledger() {
        let start = Instant::now();
        let mut ledger = ScanLedger::default();
        ledger.record_full_scan("p", start);
        ledger.learn("p", traits(Some(HOUR)));
        let at = start + FIVE_MIN;
        let job = |startup, tick, ready, ledger: &ScanLedger| {
            choose_pair_job(ledger, "p", at, FIVE_MIN, startup, tick, ready)
        };
        assert_eq!(
            job(true, false, false, &ledger),
            PairJob::FullScan,
            "startup ignores the floor"
        );
        assert_eq!(
            job(false, true, true, &ledger),
            PairJob::Changes,
            "the floor holds the tick back"
        );
        assert_eq!(job(false, true, false, &ledger), PairJob::Idle);
        ledger.request_full_scan("p", "overflow");
        assert_eq!(
            job(false, false, true, &ledger),
            PairJob::Changes,
            "still inside the floor"
        );
        let later = start + HOUR;
        assert_eq!(
            choose_pair_job(&ledger, "p", later, FIVE_MIN, false, false, true),
            PairJob::FullScan
        );
        assert_eq!(
            choose_pair_job(&ledger, "p", later, FIVE_MIN, false, false, false),
            PairJob::Idle,
            "the cooldown holds a requested scan back like the changes"
        );
    }

    #[test]
    fn hints_read_sizes_only_when_the_provider_reports_them_exactly() {
        let mut ledger = ScanLedger::default();
        let config = CloudConfig::default();
        assert!(
            ledger.hints("p", &config).compare_size,
            "unknown reads as exact"
        );
        ledger.learn(
            "p",
            ProviderScanTraits {
                min_full_scan_interval: None,
                exact_sizes: false,
            },
        );
        assert!(!ledger.hints("p", &config).compare_size);
        let compressed = CloudConfig {
            compress_enabled: true,
            ..CloudConfig::default()
        };
        assert!(!ledger.hints("q", &compressed).compare_size);
    }

    /// Two pairs on `/local`, a `~/docs` one on server A and a `/home/u/docs`
    /// one on server B: A's placement gives it B's paths, never B's key. A
    /// full scan of A covers only A, and B, idle, still has its watcher change
    /// to sync.
    #[test]
    fn a_placed_pair_with_another_servers_paths_does_not_cover_its_changes() {
        let a = on_server("srv_a", "~/docs");
        let b = on_server("srv_b", "/home/u/docs");
        let placed_a = pair_key(&CloudConfig {
            remote_folder: "/home/u/docs".to_string(),
            ..a.clone()
        });
        assert_ne!(placed_a, pair_key(&b), "same paths, another server");
        let now = Instant::now();
        let mut backlog = ChangeBacklog::default();
        backlog.absorb(watcher_event(&["/local/f.txt"], false));
        let root = Path::new("/local");
        backlog.settle(
            &[
                (placed_a.clone(), root, PairJob::FullScan),
                (pair_key(&b), root, PairJob::Idle),
            ],
            now,
        );
        let left = backlog.changes_for(&pair_key(&b), root, now);
        assert_eq!(left.paths, vec![PathBuf::from("/local/f.txt")]);
        assert!(backlog.changes_for(&placed_a, root, now).is_empty());
    }

    /// The same two pairs in the ledger: B's recovery scan, deferred by its
    /// provider's floor, still waits after A scans inside that floor, and is
    /// due once the floor has passed: A's scan records A only.
    #[test]
    fn a_scan_on_one_server_leaves_another_servers_recovery_request() {
        let placed_a = CloudConfig {
            remote_folder: "/home/u/docs".to_string(),
            ..on_server("srv_a", "~/docs")
        };
        let b = on_server("srv_b", "/home/u/docs");
        let floor = Duration::from_secs(600);
        let start = Instant::now();
        let mut ledger = ScanLedger::default();
        ledger.learn(&pair_key(&b), traits(Some(floor)));
        ledger.record_full_scan(&pair_key(&b), start);
        ledger.request_full_scan(&pair_key(&b), "the watcher lost events");
        assert!(
            !ledger.pending_full_scan_due(&pair_key(&b), start),
            "the floor defers B's request"
        );
        // A scans while B's floor still defers B's request.
        ledger.record_full_scan(&pair_key(&placed_a), start + floor / 2);
        assert!(
            !ledger.pending_full_scan_due(&pair_key(&b), start + floor / 2),
            "B's request is still deferred by B's floor"
        );
        assert!(
            ledger.pending_full_scan_due(&pair_key(&b), start + floor),
            "A's scan must not answer B's request"
        );
        ledger.record_full_scan(&pair_key(&b), start + floor);
        assert!(!ledger.pending_full_scan_due(&pair_key(&b), start + floor * 2));
    }

    /// The key is the profile a config selects, never how it names it: a
    /// config pinned by id and a pair naming the same profile by name share
    /// one key once resolved, two profiles with one name do not, and an
    /// unresolved name equal to another profile's id is not that id.
    #[test]
    fn a_pair_key_names_the_selected_profile() {
        let resolved = |id: &str, config: CloudConfig| CloudConfig {
            resolved_profile_id: Some(id.to_string()),
            ..config
        };
        let by_id = on_server("srv_a", "/docs");
        let by_name = CloudConfig {
            server_profile_id: None,
            server_profile: "nas".to_string(),
            ..by_id.clone()
        };
        assert_eq!(
            pair_key(&resolved("srv_a", by_id.clone())),
            pair_key(&resolved("srv_a", by_name.clone())),
            "one profile, one key"
        );
        assert_ne!(
            pair_key(&resolved("srv_a", by_name.clone())),
            pair_key(&resolved("srv_b", by_name.clone())),
            "two profiles named alike"
        );
        let name_is_an_id = CloudConfig {
            server_profile: "srv_a".to_string(),
            ..by_name
        };
        assert_ne!(pair_key(&name_is_an_id), pair_key(&by_id));
        // The worker keys the ledger and the backlog by this key only.
        let worker = include_str!("lib.rs");
        assert!(!worker.contains("backlog_key("), "one key for a pair");
    }

    /// A change the backlog holds is not lost when its pair's key changes
    /// (the vault opened and a name-only config resolved its profile): a
    /// key the backlog has not seen counts it as not yet covered.
    #[test]
    fn a_pending_change_is_reported_under_a_pairs_new_key() {
        let now = Instant::now();
        let mut backlog = ChangeBacklog::default();
        backlog.absorb(watcher_event(&["/local/f.txt"], false));
        let root = Path::new("/local");
        let by_name = CloudConfig {
            server_profile_id: None,
            ..on_server("srv_a", "/docs")
        };
        let resolved = CloudConfig {
            resolved_profile_id: Some("srv_a".to_string()),
            ..by_name.clone()
        };
        backlog.settle(&[(pair_key(&by_name), root, PairJob::Idle)], now);
        assert_eq!(
            backlog.changes_for(&pair_key(&resolved), root, now).paths,
            vec![PathBuf::from("/local/f.txt")]
        );
    }

    fn on_server(id: &str, remote: &str) -> CloudConfig {
        CloudConfig {
            local_folder: PathBuf::from("/local"),
            remote_folder: remote.to_string(),
            server_profile: "nas".to_string(),
            server_profile_id: Some(id.to_string()),
            ..CloudConfig::default()
        }
    }

    fn watcher_event(paths: &[&str], overflow: bool) -> WatcherEvent {
        WatcherEvent {
            paths: paths.iter().map(PathBuf::from).collect(),
            renames: Vec::new(),
            overflow,
            kind: WatcherEventKind::Modified,
        }
    }

    #[test]
    fn the_backlog_routes_paths_to_the_pairs_that_hold_them() {
        let now = Instant::now();
        let mut backlog = ChangeBacklog::default();
        assert!(!backlog.absorb(watcher_event(
            &["/a/x.txt", "/b/y.txt", "/elsewhere/z"],
            false
        )));
        let a = backlog.changes_under(Path::new("/a"), now);
        assert_eq!(a.paths, vec![PathBuf::from("/a/x.txt")]);
        // `/ab` is not under `/a`.
        backlog.absorb(watcher_event(&["/ab/w"], false));
        assert_eq!(backlog.changes_under(Path::new("/a"), now).paths.len(), 1);

        // Pair /a ran, /b did not: /b's path waits, the others go.
        backlog.settle(
            &[
                ("a", Path::new("/a"), PairJob::Changes),
                ("b", Path::new("/b"), PairJob::Idle),
            ],
            now,
        );
        assert_eq!(
            backlog.changes_under(Path::new("/b"), now).paths,
            vec![PathBuf::from("/b/y.txt")]
        );
        assert!(backlog.changes_under(Path::new("/a"), now).paths.is_empty());
        assert!(backlog
            .changes_under(Path::new("/elsewhere"), now)
            .paths
            .is_empty());
    }

    /// The event set overflows: the kernel said so, or more paths changed
    /// than the backlog holds. Either way it reports it, for a full scan.
    #[test]
    fn an_overflowing_event_set_asks_for_a_full_scan() {
        let mut backlog = ChangeBacklog::default();
        assert!(backlog.absorb(watcher_event(&[], true)));
        let many: Vec<String> = (0..=BACKLOG_PATH_CAP).map(|i| format!("/a/{i}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(backlog.absorb(watcher_event(&refs, false)));
        assert!(
            backlog.is_empty(),
            "emptied: the full scan reads the folder"
        );
    }

    #[test]
    fn a_failed_path_comes_back_after_a_growing_delay() {
        let now = Instant::now();
        let mut backlog = ChangeBacklog::default();
        backlog.absorb(watcher_event(&["/a/x"], false));
        backlog.settle(&[("a", Path::new("/a"), PairJob::Changes)], now);
        backlog.retry([PathBuf::from("/a/x")], now);
        assert!(backlog.changes_under(Path::new("/a"), now).paths.is_empty());
        assert_eq!(backlog.next_retry_in(now), Some(RETRY_DELAY_BASE));
        // A cycle that runs before the delay keeps it waiting.
        backlog.settle(&[("a", Path::new("/a"), PairJob::Changes)], now);
        let ready_at = now + RETRY_DELAY_BASE;
        assert_eq!(
            backlog.changes_under(Path::new("/a"), ready_at).paths.len(),
            1
        );
        backlog.retry([PathBuf::from("/a/x")], ready_at);
        assert_eq!(backlog.next_retry_in(ready_at), Some(2 * RETRY_DELAY_BASE));
        // A fresh change makes it ready at once.
        backlog.absorb(watcher_event(&["/a/x"], false));
        assert_eq!(
            backlog.changes_under(Path::new("/a"), ready_at).paths.len(),
            1
        );
        assert_eq!(retry_delay(30), RETRY_DELAY_CAP);
    }

    #[test]
    fn a_full_scan_clears_the_pairs_changes() {
        let now = Instant::now();
        let mut backlog = ChangeBacklog::default();
        backlog.absorb(watcher_event(&["/a/x", "/b/y"], false));
        backlog.retry([PathBuf::from("/a/z")], now);
        backlog.settle(
            &[
                ("a", Path::new("/a"), PairJob::FullScan),
                ("b", Path::new("/b"), PairJob::Idle),
            ],
            now,
        );
        assert!(backlog
            .changes_under(Path::new("/a"), now + HOUR)
            .paths
            .is_empty());
        assert_eq!(backlog.changes_under(Path::new("/b"), now).paths.len(), 1);
    }

    #[test]
    fn a_full_scan_does_not_discharge_an_overlapping_idle_pairs_changes() {
        let now = Instant::now();
        for other in ["/a", "/a/sub"] {
            let mut backlog = ChangeBacklog::default();
            backlog.absorb(watcher_event(&["/a/sub/x"], false));
            backlog.retry([PathBuf::from("/a/sub/later")], now);
            backlog.settle(
                &[
                    ("a", Path::new("/a"), PairJob::FullScan),
                    ("b", Path::new(other), PairJob::Idle),
                ],
                now,
            );
            assert_eq!(
                backlog.changes_under(Path::new(other), now).paths,
                vec![PathBuf::from("/a/sub/x")]
            );
            assert_eq!(
                backlog
                    .changes_under(Path::new(other), now + HOUR)
                    .paths
                    .len(),
                2
            );
            // Even a later full scan cannot clear another pair's retry that
            // its ordinary pass has not read yet.
            backlog.settle(
                &[
                    ("a", Path::new("/a"), PairJob::FullScan),
                    ("b", Path::new(other), PairJob::Changes),
                ],
                now,
            );
            assert_eq!(
                backlog.changes_under(Path::new(other), now + HOUR).paths,
                vec![PathBuf::from("/a/sub/later")]
            );
            backlog.settle(
                &[
                    ("a", Path::new("/a"), PairJob::Changes),
                    ("b", Path::new(other), PairJob::Changes),
                ],
                now + HOUR,
            );
            assert!(backlog.is_empty());
        }
    }

    #[test]
    fn staggered_full_scans_acknowledge_paths_and_renames_across_cycles() {
        let now = Instant::now();
        for other in ["/a", "/a/sub"] {
            let mut backlog = ChangeBacklog::default();
            let mut event = watcher_event(&["/a/sub/from", "/a/sub/to"], false);
            event
                .renames
                .push(("/a/sub/from".into(), "/a/sub/to".into()));
            backlog.absorb(event.clone());
            backlog.settle(
                &[
                    ("a", Path::new("/a"), PairJob::FullScan),
                    ("b", Path::new(other), PairJob::Idle),
                ],
                now,
            );
            assert!(backlog.changes_for("a", Path::new("/a"), now).is_empty());
            let pending = backlog.changes_for("b", Path::new(other), now);
            assert_eq!(pending.paths.len(), 2);
            assert_eq!(pending.renames.len(), 1);
            // A stays idle: its completed obligation must survive this turn.
            backlog.settle(
                &[
                    ("a", Path::new("/a"), PairJob::Idle),
                    ("b", Path::new(other), PairJob::FullScan),
                ],
                now,
            );
            assert!(backlog.is_empty());

            backlog.absorb(event.clone());
            backlog.settle(
                &[
                    ("a", Path::new("/a"), PairJob::FullScan),
                    ("b", Path::new(other), PairJob::Idle),
                ],
                now,
            );
            // A new generation of the same event must be seen by A again.
            backlog.absorb(event);
            let fresh = backlog.changes_for("a", Path::new("/a"), now);
            assert_eq!(fresh.paths.len(), 2);
            assert_eq!(fresh.renames.len(), 1);
            backlog.settle(
                &[
                    ("a", Path::new("/a"), PairJob::FullScan),
                    ("b", Path::new(other), PairJob::Idle),
                ],
                now,
            );
            // A removed pair no longer owns an obligation or an acknowledgement.
            backlog.settle(&[("b", Path::new(other), PairJob::Idle)], now);
            assert!(backlog
                .paths
                .values()
                .all(|pending| pending.covered.is_empty()));
            assert!(backlog.renames.values().all(HashSet::is_empty));
            backlog.settle(&[("b", Path::new(other), PairJob::FullScan)], now);
            assert!(backlog.is_empty());
        }
    }

    /// P1 Round 7 regression: a pending reconciliation requested for pair A
    /// (e.g. after a remote rename) MUST keep `has_pending_full_scan("pair-a")`
    /// true across an intervening clean incremental pass on another file while
    /// the provider floor holds back the full scan, MUST NOT leak into another
    /// root `"pair-b"`, and MUST clear to `Synced` once a full scan succeeds.
    #[test]
    fn pending_full_scan_survives_intervening_incremental_until_full_scan_succeeds() {
        use crate::cloud_filter_packaged_policy::{resolve_root_badge_outcome, RootBadgeOutcome};

        let mut ledger = ScanLedger::default();
        let t0 = Instant::now();
        // Record a prior full scan and a provider floor (300s) that holds back
        // immediate reconciliation.
        ledger.learn(
            "pair-a",
            ProviderScanTraits {
                min_full_scan_interval: Some(Duration::from_secs(300)),
                exact_sizes: true,
            },
        );
        ledger.record_full_scan("pair-a", t0);
        assert!(!ledger.has_pending_full_scan("pair-a"));

        // 1. Remote rename requests reconciliation -> Pending.
        ledger.request_full_scan(
            "pair-a",
            "incremental cycle left unverified renames or deferred paths",
        );
        assert!(ledger.has_pending_full_scan("pair-a"));
        assert!(!ledger.has_pending_full_scan("pair-b"));
        assert!(!ledger.full_scan_allowed("pair-a", t0 + Duration::from_secs(10)));
        assert_eq!(
            resolve_root_badge_outcome(true, false, false, ledger.has_pending_full_scan("pair-a")),
            RootBadgeOutcome::Pending
        );

        // 2. Intervening clean incremental pass on another file (own cycle
        //    has_pending == false, floor still blocks full scan) -> still Pending!
        assert!(ledger.has_pending_full_scan("pair-a"));
        assert_eq!(
            resolve_root_badge_outcome(true, false, false, ledger.has_pending_full_scan("pair-a")),
            RootBadgeOutcome::Pending
        );
        // Another root is unaffected.
        assert_eq!(
            resolve_root_badge_outcome(true, false, false, ledger.has_pending_full_scan("pair-b")),
            RootBadgeOutcome::Synced
        );

        // 3. Failed full scan keeps pending armed -> still Pending/Error.
        ledger.record_full_scan_attempt("pair-a", t0 + Duration::from_secs(301), false);
        assert!(ledger.has_pending_full_scan("pair-a"));

        // 4. Successful full scan clears pending -> Synced.
        ledger.record_full_scan_attempt("pair-a", t0 + Duration::from_secs(400), true);
        assert!(!ledger.has_pending_full_scan("pair-a"));
        assert_eq!(
            resolve_root_badge_outcome(true, false, false, ledger.has_pending_full_scan("pair-a")),
            RootBadgeOutcome::Synced
        );
    }

    /// Group 11 + Contract B regression:
    /// - Persistent unresolved conflicts survive unrelated clean incremental
    ///   passes and partial/incomplete full scans without spinning in a retry loop.
    /// - Isolated per pair and preserved across `moved` and `copied`.
    /// - First failed/incomplete full scan on an empty ledger arms retry debt
    ///   when `arm_retry_if_absent = true`, whereas policy skips / non-auth
    ///   providers set `awaiting_full_reconciliation` without a retry loop.
    #[test]
    fn persistent_conflicts_and_reconciliation_debt_isolate_pairs_and_avoid_retry_loops() {
        use crate::cloud_filter_packaged_policy::{resolve_root_badge_outcome, RootBadgeOutcome};

        let mut ledger = ScanLedger::default();
        let t0 = Instant::now();

        // 1. Conflict on file A in pair-a -> persistent Conflict, NO retry loop!
        ledger.note_unresolved_conflicts("pair-a");
        assert!(ledger.has_unresolved_conflicts("pair-a"));
        assert!(!ledger.has_unresolved_conflicts("pair-b"));
        assert!(!ledger.has_pending_full_scan("pair-a"));
        assert_eq!(
            resolve_root_badge_outcome(
                true,
                false,
                ledger.has_unresolved_conflicts("pair-a"),
                ledger.has_unreconciled_badge_state("pair-a"),
            ),
            RootBadgeOutcome::Conflict
        );

        // 2. Clean incremental pass on unrelated file B does not clear conflict.
        assert!(ledger.has_unresolved_conflicts("pair-a"));
        assert_eq!(
            resolve_root_badge_outcome(
                true,
                false,
                ledger.has_unresolved_conflicts("pair-a"),
                ledger.has_unreconciled_badge_state("pair-a"),
            ),
            RootBadgeOutcome::Conflict
        );

        // 3. Partial / incomplete full scan (not fully reconciled) keeps conflict!
        ledger.record_full_scan_reconciliation("pair-a", t0, t0, false, true, true, false, false);
        assert!(ledger.has_unresolved_conflicts("pair-a"));
        assert!(ledger.has_pending_full_scan("pair-a"));

        // 3b. A sign-in waiting for the user's consent asks for no retry, where
        // any other failed connect does.
        for (message, retries) in [
            (
                "failed to connect provider: Invalid configuration: The Swift sign-in address \
                 k.lan uses plain HTTP: accept it with allowCleartextAuth on the profile",
                false,
            ),
            (
                "failed to connect provider: Connection failed: The S3 endpoint minio.lan:9000 \
                 uses plain HTTP: accept it with allowCleartextEndpoint on the profile",
                false,
            ),
            (
                "failed to connect provider: Connection failed: timed out",
                true,
            ),
        ] {
            let error = crate::cloud_service::PairCycleError::before_connecting(
                message.to_string(),
                "pair-refused".to_string(),
            );
            let mut refused = ScanLedger::default();
            refused.record_full_scan_reconciliation(
                &error.placed_key,
                t0,
                t0,
                false,
                error.worth_retrying(),
                true,
                true,
                false,
            );
            assert_eq!(
                refused.has_pending_full_scan("pair-refused"),
                retries,
                "{message}"
            );
        }

        // 4. Key migration (`moved` and `copied`) preserves conflict and reconciliation debt.
        ledger.moved("pair-a", "pair-a-placed");
        assert!(!ledger.has_unresolved_conflicts("pair-a"));
        assert!(ledger.has_unresolved_conflicts("pair-a-placed"));
        assert!(ledger.has_pending_full_scan("pair-a-placed"));

        ledger.copied("pair-a-placed", "pair-a-copy");
        assert!(ledger.has_unresolved_conflicts("pair-a-copy"));

        // 5. Complete, clean, authoritative full scan clears conflict and pending -> Synced.
        ledger.record_full_scan_reconciliation(
            "pair-a-placed",
            t0 + Duration::from_secs(60),
            t0 + Duration::from_secs(60),
            true,
            false,
            true,
            false,
            false,
        );
        assert!(!ledger.has_unresolved_conflicts("pair-a-placed"));
        assert!(!ledger.has_unreconciled_badge_state("pair-a-placed"));
        assert_eq!(
            resolve_root_badge_outcome(
                true,
                false,
                ledger.has_unresolved_conflicts("pair-a-placed"),
                ledger.has_unreconciled_badge_state("pair-a-placed"),
            ),
            RootBadgeOutcome::Synced
        );
        // Copy remains isolated and unaffected.
        assert!(ledger.has_unresolved_conflicts("pair-a-copy"));

        // 6. Empty ledger + first incomplete full scan arms retry debt (packaged).
        let mut fresh = ScanLedger::default();
        fresh.record_full_scan_reconciliation(
            "pair-fresh",
            t0,
            t0,
            false,
            true,
            true,
            false,
            false,
        );
        assert!(fresh.has_pending_full_scan("pair-fresh"));
        assert!(fresh.has_unreconciled_badge_state("pair-fresh"));
        assert!(!fresh.full_scan_allowed("pair-fresh", t0 + Duration::from_secs(5)));

        // 7. Policy-withheld skip / non-authoritative listing marks non-looping
        //    reconciliation debt (Pending) WITHOUT arming a continuous retry scan.
        let mut policy_ledger = ScanLedger::default();
        policy_ledger.record_full_scan_reconciliation(
            "pair-policy",
            t0,
            t0,
            false,
            false,
            true,
            true,
            false,
        );
        assert!(!policy_ledger.has_pending_full_scan("pair-policy"));
        assert!(policy_ledger.has_unreconciled_badge_state("pair-policy"));
    }

    /// N5 regression: a failed scan whose duration exceeds `FAILED_SCAN_RETRY_BACKOFF`
    /// MUST anchor its retry backoff to scan completion time (while keeping `started`
    /// for provider floor spacing), so the worker does not immediately spin.
    #[test]
    fn failed_scan_longer_than_backoff_still_waits_full_backoff_after_completion() {
        let mut ledger = ScanLedger::default();
        let started = Instant::now();
        let completed = started + FAILED_SCAN_RETRY_BACKOFF + Duration::from_secs(30);

        ledger.record_full_scan_reconciliation(
            "pair-slow",
            started,
            completed,
            false,
            true,
            true,
            false,
            false,
        );
        assert!(ledger.has_pending_full_scan("pair-slow"));
        // Immediately after completion (even though `completed - started > backoff`),
        // retry MUST remain blocked until `completed + FAILED_SCAN_RETRY_BACKOFF`.
        assert!(
            !ledger.full_scan_allowed("pair-slow", completed),
            "retry must not fire immediately when scan duration exceeded backoff"
        );
        assert!(
            !ledger.full_scan_allowed(
                "pair-slow",
                completed + FAILED_SCAN_RETRY_BACKOFF - Duration::from_secs(1)
            ),
            "retry must still wait until full completion-anchored backoff elapses"
        );
        assert!(
            ledger.full_scan_allowed("pair-slow", completed + FAILED_SCAN_RETRY_BACKOFF),
            "retry becomes due once completion-anchored backoff elapses"
        );
    }

    /// A scan that fails the same way each time is tried less and less often,
    /// at most once an hour; a scan that ends well, "Sync now" or a restart of
    /// the worker starts the waits over.
    #[test]
    fn a_scan_that_keeps_failing_waits_longer_each_time() {
        let mut ledger = ScanLedger::default();
        let mut now = Instant::now();
        let fail = |ledger: &mut ScanLedger, at: Instant| {
            ledger.record_full_scan_reconciliation("p", at, at, false, true, true, false, false);
        };
        let mut waits = Vec::new();
        for _ in 0..9 {
            fail(&mut ledger, now);
            let wait = (1..=4000)
                .find(|secs| ledger.pending_full_scan_due("p", now + Duration::from_secs(*secs)))
                .expect("a failed scan is tried again");
            waits.push(wait);
            now += Duration::from_secs(wait);
        }
        assert_eq!(waits, [30, 60, 120, 240, 480, 960, 1920, 3600, 3600]);

        let soon = Duration::from_secs(30);
        ledger.record_full_scan_reconciliation("p", now, now, true, false, true, false, false);
        fail(&mut ledger, now);
        assert!(ledger.pending_full_scan_due("p", now + soon), "a good scan");

        fail(&mut ledger, now);
        fail(&mut ledger, now);
        assert!(!ledger.pending_full_scan_due("p", now + soon), "setup");
        ledger.forget_retry_waits();
        assert!(ledger.pending_full_scan_due("p", now), "a restart");

        fail(&mut ledger, now);
        fail(&mut ledger, now);
        let answered = ledger.start_manual_full_scan("p", now, true);
        ledger.manual_full_scan_unfinished("p", now, answered, true);
        assert!(ledger.pending_full_scan_due("p", now + soon), "Sync now");
    }

    /// Explorer states that never hold ask for a scan less and less often, too.
    #[test]
    fn badges_that_never_hold_do_not_scan_every_half_minute() {
        let mut ledger = ScanLedger::default();
        let now = Instant::now();
        let soon = now + Duration::from_secs(31);
        ledger.request_full_scan_with_backoff("p", "diverged", now);
        assert!(ledger.pending_full_scan_due("p", soon));
        // The scan itself ends well each time: that alone must not reset it.
        ledger.record_full_scan_reconciliation("p", now, now, true, false, true, false, false);
        ledger.request_full_scan_with_backoff("p", "diverged", now);
        assert!(!ledger.pending_full_scan_due("p", soon));
        ledger.record_full_scan_reconciliation("p", now, now, true, false, true, false, false);
        ledger.note_badges_held("p");
        ledger.request_full_scan_with_backoff("p", "diverged", now);
        assert!(ledger.pending_full_scan_due("p", soon));
    }
}
