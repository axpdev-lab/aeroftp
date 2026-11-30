//! Tree-list sending: the multi-entry file list of an incremental
//! recursion session, sent segment by segment, plus the literal-only
//! transfer loop (B3.3-1, verdict NAS 3388).
//!
//! In an upload AeroFTP is the sender; the peer's rsync is generator and
//! receiver. This mirrors what `tree_driver.rs` does for the download:
//!
//! - With incremental recursion the sender pushes the initial segment
//!   (only the top dir, `ndx_start` 1) and then one segment per directory,
//!   in depth-first order over the sorted dir tree, each announced with
//!   `NDX_FLIST_OFFSET - dir_ndx` and leaving a one-entry gap for the
//!   parent dir, and finally `NDX_FLIST_EOF` (the sender's own lookahead
//!   drives this, `send_extra_file_list`, flist.c:2089, :2104 loop,
//!   :2117 announcement, :2172 EOF; called from sender.c:225 and
//!   sender.c:259 with `MIN_FILECNT_LOOKAHEAD`, rsync.h:150). The peer
//!   never requests segments.
//! - Without incremental recursion one single segment carries every entry
//!   (`ndx_start` 0), followed by the uid/gid id-name lists
//!   (flist.c:2513-2514), and no `NDX_FLIST_EOF`.
//! - On the wire each segment's entries go out in the caller's scan order;
//!   the ndx the generator requests index the segment's SORTED array, the
//!   same `f_name_cmp` order as the download (`flist_entry_cmp`,
//!   flist.c:2968/:3204; measured on p9-up-inc: wire d3 at ndx 5, d2 at
//!   ndx 6, sorted ndx 5 = d2).
//! - Transfer loop (sender.c:197 `send_files`): read ndx + iflags, echo
//!   both (`write_ndx_and_attrs`, sender.c:178-196); directory items
//!   (0x6000) get no more; file items (`ITEM_TRANSFER`) get the sum_head
//!   echo (sender.c:410), then the data, the end token and the whole-file
//!   checksum (match.c:359, :408). B3.3-1 is literal only: a sum_head
//!   with count > 0 is refused fail-closed (delta on a tree is a later
//!   piece).
//! - Terminal NDX_DONE: the generator sends S+5, the sender answers S+4
//!   (S = extra segments; measured on every b0c0 capture,
//!   `decode_rsync_wire.py` TERMINAL_SENDER_UPLOAD; sender.c:246/:254
//!   echoes, :460 the final write).
//! - `MSG_REDO` (receiver.c:958) and out-of-band xattr requests
//!   (xattrs.c:623, p10-up) close the session with a typed error; the
//!   real redo phase and B3.3-2 are later pieces.
//!
//! Source reference: rsync v3.2.7 (`~/aeroftp-worktrees/.rsync-src/v3.2.7`),
//! cited as `file.c:line`. Compression (`-z`) is out of scope here: a
//! compressed session is refused up front.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use crate::aerorsync::events::EventSink;
use crate::aerorsync::native_driver::{
    map_realwire_error, AerorsyncDriver, AerorsyncSessionPhase, LiteralCompression,
    NextDataFrame, ITEM_REPORT_XATTR,
};
use crate::aerorsync::real_wire::{
    decode_item_flags, decode_ndx, decode_sum_head, encode_file_list_entry,
    encode_file_list_terminator, encode_id_list, encode_item_flags, encode_ndx,
    encode_sum_head, is_directory_mode, is_regular_mode, FileListCodecState, FileListEntry,
    IdNameList, RealWireError, NDX_DEL_STATS, NDX_DONE, NDX_FLIST_EOF, NDX_FLIST_OFFSET,
};
use crate::aerorsync::tree_driver::{flist_entry_cmp, tree_entry_local_path, TreeListLimits};
use crate::aerorsync::transport::RawRemoteShellTransport;
use crate::aerorsync::types::{AerorsyncError, AerorsyncErrorKind, SessionRole};

/// `CF_INC_RECURSE` (compat flags bit 0): the peer negotiated incremental
/// recursion, so the list arrives segment by segment and the first entry
/// of the initial segment is ndx 1 (a segment boundary always leaves a
/// gap).
const CF_INC_RECURSE: i32 = 1;
/// `CF_ID0_NAMES` (compat flags bit 8): id-name lists carry a name for
/// id 0 after the terminating zero.
const CF_ID0_NAMES: i32 = 1 << 8;

/// `ITEM_TRANSFER` (rsync.h): the generator wants the file's data.
const ITEM_TRANSFER: u16 = 0x8000;
/// `ITEM_IS_NEW` / `ITEM_LOCAL_CHANGE`: directory item requests carry
/// both (0x6000), file requests carry IS_NEW (0xa000 with TRANSFER).
const ITEM_IS_NEW: u16 = 0x4000;
const ITEM_LOCAL_CHANGE: u16 = 0x2000;
/// The only iflags bits B3.3-1 understands. Any other bit (the REPORT_*
/// set, BASIS_TYPE/XNAME followers) is refused fail-closed.
const SUPPORTED_IFLAGS: u16 = ITEM_TRANSFER | ITEM_IS_NEW | ITEM_LOCAL_CHANGE;

/// Terminal NDX_DONE the sender owes on top of the S segment dones:
/// S + 4 in upload (S + 5 on the generator side), measured on all 35
/// b0c0 captures (`decode_rsync_wire.py` `TERMINAL_SENDER_UPLOAD` /
/// `TERMINAL_GENERATOR`); sender.c:246/:254 echo per phase boundary and
/// sender.c:460 writes the final one.
const SENDER_DONE_EXTRA: i32 = 4;

/// Caller-supplied upload source: the local root plus the entries in
/// scan (wire) order, paths relative to `root`.
#[derive(Debug, Clone)]
pub struct TreeUploadSource {
    /// Local root the entry paths resolve against.
    pub root: PathBuf,
    /// Entries in scan (wire) order; `entries[0]` is the top dir in an
    /// incremental session.
    pub entries: Vec<FileListEntry>,
    /// Uid name list sent after a non-incremental list when uid (or ACL)
    /// preservation is on (flist.c:2513-2514, uidlist.c:407-413).
    pub uid_names: IdNameList,
    /// Gid name list, same rule.
    pub gid_names: IdNameList,
}

/// The outcome of [`AerorsyncDriver::drive_upload_tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeUploadOutcome {
    /// Extra file-list segments sent (S); the initial list is not counted.
    pub segments_sent: usize,
    /// Item requests answered (ndx + iflags echoes written).
    pub items_answered: usize,
    /// NDX_DONE written on the sender stream: S + 4.
    pub ndx_done_sent: i32,
}

/// Why a tree upload stopped. Typed and final: it converts into
/// `AerorsyncError` without entering the retry classification, like
/// `TreeListError` in `tree_driver.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeUploadError {
    /// More entries than the session ceiling.
    TooManyEntries { limit: usize },
    /// The caller passed no entries.
    EmptySource,
    /// Incremental session whose first entry is not a directory.
    TopEntryNotDir,
    /// The generator requested an ndx outside every segment's sorted
    /// array (including the gaps).
    NdxOutOfRange { ndx: i32 },
    /// A file-list marker (NDX_FLIST_OFFSET / NDX_FLIST_EOF / DEL_STATS)
    /// arrived on the generator stream: only items and NDX_DONE belong
    /// there in an upload.
    FlistMarkerFromGenerator { ndx: i32 },
    /// iflags carry bits B3.3-1 does not implement.
    UnsupportedIflags { ndx: i32, iflags: u16 },
    /// sum_head with count > 0: delta against a tree is not B3.3-1.
    DeltaNotSupported { ndx: i32, count: i32 },
    /// The generator's NDX_DONE stream ended early (or ran long).
    WrongDoneCount { expected: i32, got: i32 },
    /// MSG_REDO arrived: the redo phase is a later piece
    /// (receiver.c:958, io.c:1513).
    RedoRequested { ndx: u32 },
    /// ITEM_REPORT_XATTR with an out-of-band request: B3.3-2
    /// (xattrs.c:623-672, p10-up).
    XattrOobRequested { ndx: i32 },
    /// The session negotiated a compression algo; B3.3-1 is raw only.
    CompressionUnsupported,
    /// ITEM_TRANSFER requested for a non-regular entry.
    NonRegularTransfer { ndx: i32, mode: u32 },
}

impl fmt::Display for TreeUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeUploadError::TooManyEntries { limit } => {
                write!(f, "upload tree exceeds the {limit} entry session limit")
            }
            TreeUploadError::EmptySource => write!(f, "upload tree: empty source"),
            TreeUploadError::TopEntryNotDir => {
                write!(f, "upload tree: incremental session needs a top dir as first entry")
            }
            TreeUploadError::NdxOutOfRange { ndx } => {
                write!(f, "generator requested ndx {ndx} outside the sorted list")
            }
            TreeUploadError::FlistMarkerFromGenerator { ndx } => {
                write!(f, "file-list marker {ndx} on the generator stream")
            }
            TreeUploadError::UnsupportedIflags { ndx, iflags } => {
                write!(f, "unsupported iflags {iflags:#06x} for ndx {ndx}")
            }
            TreeUploadError::DeltaNotSupported { ndx, count } => {
                write!(f, "sum_head count {count} for ndx {ndx}: delta is not supported in B3.3-1")
            }
            TreeUploadError::WrongDoneCount { expected, got } => {
                write!(f, "NDX_DONE count mismatch: expected {expected} generator dones, read {got}")
            }
            TreeUploadError::RedoRequested { ndx } => {
                write!(f, "MSG_REDO for flist ndx {ndx}: redo phase not supported in B3.3-1")
            }
            TreeUploadError::XattrOobRequested { ndx } => {
                write!(f, "out-of-band xattr request for ndx {ndx}: B3.3-2")
            }
            TreeUploadError::CompressionUnsupported => {
                write!(f, "compressed session: B3.3-1 is literal only")
            }
            TreeUploadError::NonRegularTransfer { ndx, mode } => {
                write!(f, "ITEM_TRANSFER for non-regular ndx {ndx} (mode {mode:#o})")
            }
        }
    }
}

impl std::error::Error for TreeUploadError {}

impl From<TreeUploadError> for AerorsyncError {
    fn from(err: TreeUploadError) -> Self {
        match err {
            TreeUploadError::RedoRequested { .. } => AerorsyncError::new(
                AerorsyncErrorKind::UnexpectedMessage,
                err.to_string(),
            ),
            other => AerorsyncError::new(AerorsyncErrorKind::InvalidFrame, other.to_string()),
        }
    }
}

/// One outgoing file-list segment.
struct UploadSegment {
    /// Wire ndx of the segment's first entry.
    ndx_start: i32,
    /// Sorted `dir_flist` index the announcement marker carries
    /// (`NDX_FLIST_OFFSET - dir_ndx`); `None` for the initial list.
    dir_ndx: Option<i32>,
    /// Entry indices in wire (scan) order.
    wire: Vec<usize>,
    /// `(sorted ndx, entry index)` pairs.
    sorted: Vec<(i32, usize)>,
}

/// The parent path of a relative entry path (`r/d1/f1` -> `r/d1`).
fn parent_path(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|c| *c == b'/') {
        Some(i) => &path[..i],
        None => &[],
    }
}

fn make_segment(
    ndx_start: i32,
    dir_ndx: Option<i32>,
    wire: Vec<usize>,
    entries: &[FileListEntry],
) -> UploadSegment {
    // Stable sort, like rsync's merge sort (flist.c:1738-1756): equal keys
    // keep the wire order.
    let mut order = wire.clone();
    order.sort_by(|&a, &b| flist_entry_cmp(&entries[a], &entries[b]));
    let sorted = order
        .iter()
        .enumerate()
        .map(|(pos, &idx)| (ndx_start + pos as i32, idx))
        .collect();
    UploadSegment {
        ndx_start,
        dir_ndx,
        wire,
        sorted,
    }
}

/// Split the caller's scan-order entry list into segments and build the
/// sorted-ndx lookup. Returns the segments in send order, the
/// `ndx -> entry index` map (gaps included: a segment's gap ndx maps to
/// its parent dir), and S, the number of extra segments.
fn build_segments(
    entries: &[FileListEntry],
    inc_recurse: bool,
    limits: TreeListLimits,
) -> Result<(Vec<UploadSegment>, HashMap<i32, usize>, usize), TreeUploadError> {
    if entries.is_empty() {
        return Err(TreeUploadError::EmptySource);
    }
    if entries.len() > limits.max_entries {
        return Err(TreeUploadError::TooManyEntries {
            limit: limits.max_entries,
        });
    }
    if inc_recurse && !is_directory_mode(entries[0].mode) {
        return Err(TreeUploadError::TopEntryNotDir);
    }
    // dir_flist->sorted: every directory, sorted with the same comparator
    // (flist.c:3403 flist_sort_and_clean over the dir list).
    let mut dirs: Vec<usize> = (0..entries.len())
        .filter(|&i| is_directory_mode(entries[i].mode))
        .collect();
    dirs.sort_by(|&a, &b| flist_entry_cmp(&entries[a], &entries[b]));
    let dir_pos: HashMap<usize, i32> = dirs
        .iter()
        .enumerate()
        .map(|(pos, &idx)| (idx, pos as i32))
        .collect();
    // Direct children of dir `d` (files and subdirs), in caller order.
    let children_of = |d: usize| -> Vec<usize> {
        let dp = entries[d].path.as_slice();
        (0..entries.len())
            .filter(|&i| parent_path(&entries[i].path) == dp)
            .collect()
    };
    // Direct subdirs of `d`, sorted (the dir tree's child order).
    let subdirs_of = |d: usize| -> Vec<usize> {
        let mut v: Vec<usize> = children_of(d)
            .into_iter()
            .filter(|&i| is_directory_mode(entries[i].mode))
            .collect();
        v.sort_by(|&a, &b| flist_entry_cmp(&entries[a], &entries[b]));
        v
    };

    let mut segments: Vec<UploadSegment> = Vec::new();
    let mut by_ndx: HashMap<i32, usize> = HashMap::new();
    if inc_recurse {
        // Initial segment: only the top dir, ndx_start 1.
        let seg = make_segment(1, None, vec![0], entries);
        by_ndx.extend(seg.sorted.iter().map(|(n, &i)| (*n, i)));
        segments.push(seg);
        let mut next_start = 1 + 1 + 1; // used + gap
        // Depth-first over the dir tree (flist.c:2164-2184
        // DIR_FIRST_CHILD/DIR_NEXT_SIBLING/DIR_PARENT): measured on
        // p9-up-inc the announcements go dir_ndx 0,1,2,4,3.
        let mut stack: Vec<usize> = vec![0];
        while let Some(d) = stack.pop() {
            for &s in subdirs_of(d).iter().rev() {
                stack.push(s);
            }
            let seg = make_segment(next_start, Some(dir_pos[&d]), children_of(d), entries);
            // The gap ndx is the item ndx of the segment's directory.
            by_ndx.insert(seg.ndx_start - 1, d);
            by_ndx.extend(seg.sorted.iter().map(|(n, &i)| (*n, i)));
            next_start += seg.wire.len() as i32 + 1;
            segments.push(seg);
        }
    } else {
        let wire: Vec<usize> = (0..entries.len()).collect();
        let seg = make_segment(0, None, wire, entries);
        by_ndx.extend(seg.sorted.iter().map(|(n, &i)| (*n, i)));
        segments.push(seg);
    }
    let extra = segments.len() - 1;
    Ok((segments, by_ndx, extra))
}

impl<T: RawRemoteShellTransport> AerorsyncDriver<T> {
    /// Drive a tree upload, literal only (B3.3-1): send the file list in
    /// segments (or as one list without incremental recursion), then
    /// answer the generator's item requests with ndx+iflags echoes and,
    /// for `ITEM_TRANSFER` files, the sum_head echo + literal data + end
    /// token + whole-file checksum, and finally the S+4 NDX_DONE.
    pub async fn drive_upload_tree(
        &mut self,
        source: &TreeUploadSource,
        inc_recurse: bool,
        limits: TreeListLimits,
        sink: &mut dyn EventSink,
    ) -> Result<TreeUploadOutcome, AerorsyncError> {
        let _ = (source, inc_recurse, limits, sink);
        Err(AerorsyncError::unsupported_version(
            "B3.3-1 stub: drive_upload_tree not implemented yet",
        ))
    }
}
