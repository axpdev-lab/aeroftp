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
//! - `MSG_REDO` (receiver.c:958) closes the session with a typed error;
//!   the real redo phase is a later piece. Out-of-band xattr requests
//!   (B3.3-2, p10-up) are answered: `recv_xattr_request` reads the
//!   relative varints (xattrs.c:681-756) and `send_xattr_request`
//!   (xattrs.c:623-672) writes one record per requested over-threshold
//!   attribute in the ndx+iflags echo, re-reading the value at send time.
//!
//! Source reference: rsync v3.2.7 (`~/aeroftp-worktrees/.rsync-src/v3.2.7`),
//! cited as `file.c:line`. Compression (`-z`) is out of scope here: a
//! compressed session is refused up front.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::aerorsync::events::EventSink;
use crate::aerorsync::native_driver::{
    map_realwire_error, AerorsyncDriver, AerorsyncSessionPhase, LiteralCompression, NextDataFrame,
    ITEM_REPORT_XATTR,
};
use crate::aerorsync::real_wire::{
    decode_item_flags, decode_ndx, decode_sum_head, decode_varint, encode_file_list_entry,
    encode_file_list_terminator, encode_id_list, encode_item_flags, encode_ndx, encode_sum_head,
    encode_varint, is_directory_mode, is_regular_mode, xattr_value_digest, FileListCodecState,
    FileListDecodeOptions, FileListEntry, IdNameList, RealWireError, XattrDatum, XattrPair,
    XattrWireEntry, NDX_DONE, NDX_FLIST_EOF, NDX_FLIST_OFFSET,
};
use crate::aerorsync::transport::RawRemoteShellTransport;
use crate::aerorsync::tree_driver::{flist_entry_cmp, tree_entry_local_path, TreeListLimits};
use crate::aerorsync::types::{AerorsyncError, AerorsyncErrorKind, SessionRole};
use crate::aerorsync::xattr_fs::{
    is_xattr_not_supported, read_user_xattr_value, read_user_xattrs_checked,
};
use tokio::io::AsyncReadExt as _;

/// `CF_ID0_NAMES` (compat flags bit 8): id-name lists carry a name for
/// id 0 after the terminating zero.
const CF_ID0_NAMES: i32 = 1 << 8;

/// `ITEM_TRANSFER` (rsync.h:228): the generator wants the file's data.
const ITEM_TRANSFER: u16 = 1 << 15;
/// `ITEM_IS_NEW` / `ITEM_LOCAL_CHANGE` (rsync.h:226-227): directory item
/// requests carry both (0x6000), file requests carry IS_NEW (0xa000 with
/// TRANSFER).
const ITEM_IS_NEW: u16 = 1 << 13;
const ITEM_LOCAL_CHANGE: u16 = 1 << 14;
/// `ITEM_XNAME_FOLLOWS` (rsync.h:225): a follower the sender would have
/// to echo before any xattr section; it stays refused in B3.3-2, and it
/// is half of the `want_xattr_optim` suppression mask
/// (sender.c:192/:280).
const ITEM_XNAME_FOLLOWS: u16 = 1 << 12;
/// The only iflags bits B3.3-2 understands. Any other bit (the rest of
/// the REPORT_* set, BASIS_TYPE/XNAME followers) is refused fail-closed.
const SUPPORTED_IFLAGS: u16 = ITEM_TRANSFER | ITEM_IS_NEW | ITEM_LOCAL_CHANGE | ITEM_REPORT_XATTR;

/// `CF_AVOID_XATTR_OPTIM` (compat.c:121): set when the peer's `-e`
/// options carry `x` (p10-up's `-e.iLsfxCIvu` does). `want_xattr_optim`
/// is `protocol_version >= 31 && !CF_AVOID_XATTR_OPTIM` (compat.c:746),
/// and when it is set every `ITEM_REPORT_XATTR` request gets a real
/// out-of-band answer instead of being suppressed
/// (sender.c:192/:280, `ITEM_XNAME_FOLLOWS|ITEM_LOCAL_CHANGE` only).
const CF_AVOID_XATTR_OPTIM: i32 = 1 << 4;

/// Terminal NDX_DONE the sender owes on top of the S segment dones:
/// S + 4 in upload (S + 5 on the generator side), measured on all 35
/// b0c0 captures (`decode_rsync_wire.py` `TERMINAL_SENDER_UPLOAD` /
/// `TERMINAL_GENERATOR`); sender.c:246/:254 echo per phase boundary and
/// sender.c:460 writes the final one.
const SENDER_DONE_EXTRA: i32 = 4;

/// `MIN_FILECNT_LOOKAHEAD` (rsync.h:150): with incremental recursion the
/// sender keeps sending extra file-list segments while
/// `file_total - file_old_total < MIN_FILECNT_LOOKAHEAD`
/// (send_extra_file_list, flist.c:2104), called at the top of every
/// send_files iteration and after each item (sender.c:225/:261).
const MIN_FILECNT_LOOKAHEAD: i64 = 1000;

/// `CHUNK_SIZE` (rsync.h:157): literal data goes out in tokens of at
/// most 32 KiB (`simple_send_token`, token.c:306-318), so a big file is
/// several `int32 len + bytes` records, not one.
const LITERAL_CHUNK: usize = 32 * 1024;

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
    /// Per-entry xattr sets for a `-X` session, parallel to `entries`:
    /// each set sorted by name, the attribute's wire `num` being its
    /// 1-based position in that order (`rsync_xal_get` sorts by name
    /// then numbers backwards, xattrs.c:296-299). A `None` slot is an
    /// entry with no attributes; when the whole vector is `None` the
    /// sets are read from the local filesystem under `root`
    /// (`xattr_fs::read_user_xattrs`).
    pub xattrs: Option<Vec<Option<Vec<XattrPair>>>>,
    /// Re-read one attribute's value at send time, like rsync's
    /// `get_xattr_data` re-read in `send_xattr_request` (xattrs.c:655-664):
    /// `None` means the re-read failed and the wire carries length 0.
    pub reread_xattr: fn(&Path, &str) -> Option<Vec<u8>>,
    /// Read an entry's attribute set from disk when `xattrs` is `None`.
    /// ENOTSUP/EOPNOTSUPP ("no xattr support on this filesystem",
    /// xattrs.c:160-161) means an empty set; any other error is
    /// fail-closed (`TreeUploadError::XattrReadFailed`).
    pub read_xattrs: fn(&Path) -> std::io::Result<Vec<XattrPair>>,
}

impl Default for TreeUploadSource {
    fn default() -> Self {
        Self {
            root: PathBuf::new(),
            entries: Vec::new(),
            uid_names: IdNameList::default(),
            gid_names: IdNameList::default(),
            xattrs: None,
            reread_xattr: read_user_xattr_value,
            read_xattrs: read_user_xattrs_checked,
        }
    }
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
    /// The generator's out-of-band xattr request names a `num` that does
    /// not exist in the entry's attribute list (xattrs.c:727-731).
    XattrRequestNumNotFound { ndx: i32, num: i64 },
    /// The request names an attribute whose value rides inline
    /// (datum_len <= MAX_FULL_DATUM), not abbreviated: a protocol error
    /// in rsync (xattrs.c:733-737).
    XattrRequestNotAbbreviated { ndx: i32, num: i64 },
    /// The generator stream ended before the request's terminating 0.
    XattrRequestUnterminated { ndx: i32 },
    /// The caller passed an entry whose wire xattr blob is already set
    /// in a -X session: with -X the driver builds blobs itself
    /// (fail-closed, one source of truth).
    PrecomputedXattrBlob { entry: usize },
    /// Reading an entry's attribute set from disk failed; never silently
    /// treated as "no attributes".
    XattrReadFailed { path: PathBuf },
    /// A record length does not fit the varint wire type.
    XattrVarintOverflow { ndx: i32, value: i64 },
    /// The session negotiated a compression algo; B3.3-1 is raw only.
    CompressionUnsupported,
    /// ITEM_TRANSFER requested for a non-regular entry.
    NonRegularTransfer { ndx: i32, mode: u32 },
    /// Bytes left unread on the generator stream after the last NDX_DONE:
    /// the whole generator flow must be consumed.
    TrailingBytes { len: usize },
}

impl fmt::Display for TreeUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeUploadError::TooManyEntries { limit } => {
                write!(f, "upload tree exceeds the {limit} entry session limit")
            }
            TreeUploadError::EmptySource => write!(f, "upload tree: empty source"),
            TreeUploadError::TopEntryNotDir => {
                write!(
                    f,
                    "upload tree: incremental session needs a top dir as first entry"
                )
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
                write!(
                    f,
                    "sum_head count {count} for ndx {ndx}: delta is not supported in B3.3-1"
                )
            }
            TreeUploadError::WrongDoneCount { expected, got } => {
                write!(
                    f,
                    "NDX_DONE count mismatch: expected {expected} generator dones, read {got}"
                )
            }
            TreeUploadError::RedoRequested { ndx } => {
                write!(
                    f,
                    "MSG_REDO for flist ndx {ndx}: redo phase not supported in B3.3-1"
                )
            }
            TreeUploadError::XattrRequestNumNotFound { ndx, num } => {
                write!(
                    f,
                    "xattr request for ndx {ndx} names unknown attribute #{num}"
                )
            }
            TreeUploadError::XattrRequestNotAbbreviated { ndx, num } => {
                write!(
                    f,
                    "xattr request for ndx {ndx} names inline attribute #{num}"
                )
            }
            TreeUploadError::XattrRequestUnterminated { ndx } => {
                write!(
                    f,
                    "xattr request for ndx {ndx} ended before the terminating 0"
                )
            }
            TreeUploadError::PrecomputedXattrBlob { entry } => {
                write!(
                    f,
                    "entry {entry} already carries a precomputed wire xattr blob: with -X the driver builds it from the attribute sets"
                )
            }
            TreeUploadError::XattrReadFailed { path } => {
                write!(f, "xattr read failed for {}", path.display())
            }
            TreeUploadError::XattrVarintOverflow { ndx, value } => {
                write!(
                    f,
                    "xattr record for ndx {ndx} does not fit a varint ({value})"
                )
            }
            TreeUploadError::CompressionUnsupported => {
                write!(f, "compressed session: B3.3-1 is literal only")
            }
            TreeUploadError::NonRegularTransfer { ndx, mode } => {
                write!(
                    f,
                    "ITEM_TRANSFER for non-regular ndx {ndx} (mode {mode:#o})"
                )
            }
            TreeUploadError::TrailingBytes { len } => {
                write!(
                    f,
                    "{len} trailing bytes on the generator stream after the last NDX_DONE"
                )
            }
        }
    }
}

impl std::error::Error for TreeUploadError {}

impl From<TreeUploadError> for AerorsyncError {
    fn from(err: TreeUploadError) -> Self {
        match err {
            TreeUploadError::RedoRequested { .. } => {
                AerorsyncError::new(AerorsyncErrorKind::UnexpectedMessage, err.to_string())
            }
            other => AerorsyncError::new(AerorsyncErrorKind::InvalidFrame, other.to_string()),
        }
    }
}

/// One outgoing file-list segment.
pub(super) struct UploadSegment {
    /// Wire ndx of the segment's first entry.
    pub(super) ndx_start: i32,
    /// `dir_flist` insertion index the announcement marker carries
    /// (`NDX_FLIST_OFFSET - dir_ndx`); `None` for the initial list.
    pub(super) dir_ndx: Option<i32>,
    /// Entry indices in wire (scan) order.
    pub(super) wire: Vec<usize>,
    /// `(sorted ndx, entry index)` pairs.
    pub(super) sorted: Vec<(i32, usize)>,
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

/// What `build_segments` returns: the segments in send order, the
/// `ndx -> entry index` map (gaps included: a segment's gap ndx maps to
/// its parent dir), and S, the number of extra segments.
pub(super) type SegmentsPlan = (Vec<UploadSegment>, HashMap<i32, usize>, usize);

/// Split the caller's scan-order entry list into segments and build the
/// sorted-ndx lookup.
pub(super) fn build_segments(
    entries: &[FileListEntry],
    inc_recurse: bool,
    limits: TreeListLimits,
) -> Result<SegmentsPlan, TreeUploadError> {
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
    // Direct children grouped by parent path once, in caller order
    // (avoids an O(n^2) rescan per directory).
    let mut children: HashMap<&[u8], Vec<usize>> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        children.entry(parent_path(&e.path)).or_default().push(i);
    }
    let children_of = |d: usize| -> Vec<usize> {
        children
            .get(entries[d].path.as_slice())
            .cloned()
            .unwrap_or_default()
    };
    // Direct subdirs of `d`, sorted with the same comparator. rsync's
    // add_dirs_to_tree (flist.c:1763-1790) appends each segment's sorted
    // subdirs at the tail of dir_flist (called for the initial list at
    // flist.c:2536 and for every received segment after its sort at
    // flist.c:2157), so a directory's dir_ndx is its *insertion* position
    // in dir_flist, not its rank in a global sort of all directories.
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
        by_ndx.extend(seg.sorted.iter().map(|(n, i)| (*n, *i)));
        segments.push(seg);
        let mut next_start = 1 + 1 + 1; // used + gap
                                        // dir_flist insertion numbering: the top dir is 0; when a dir's
                                        // segment is built, its sorted subdirs take the next free numbers,
                                        // appended in tail order (flist.c:1763-1790, :2157, :2536).
        let mut dir_ndx_of: HashMap<usize, i32> = HashMap::new();
        dir_ndx_of.insert(0, 0);
        let mut next_dir_ndx: i32 = 1;
        // Pre-order DFS over the sorted children (flist.c:2164-2184,
        // DIR_FIRST_CHILD/DIR_NEXT_SIBLING). Measured on p9-up-inc the
        // announcements go dir_ndx 0,1,2,4,3: the segment of r/d2 adds
        // r/d2/sub as dir_ndx 4 before r/d3's 3 is visited.
        let mut stack: Vec<usize> = vec![0];
        while let Some(d) = stack.pop() {
            let subs = subdirs_of(d);
            for &s in &subs {
                dir_ndx_of.insert(s, next_dir_ndx);
                next_dir_ndx += 1;
            }
            for &s in subs.iter().rev() {
                stack.push(s);
            }
            let seg = make_segment(next_start, Some(dir_ndx_of[&d]), children_of(d), entries);
            // The gap ndx is the item ndx of the segment's directory.
            by_ndx.insert(seg.ndx_start - 1, d);
            by_ndx.extend(seg.sorted.iter().map(|(n, i)| (*n, *i)));
            next_start += seg.wire.len() as i32 + 1;
            segments.push(seg);
        }
    } else {
        let wire: Vec<usize> = (0..entries.len()).collect();
        let seg = make_segment(0, None, wire, entries);
        by_ndx.extend(seg.sorted.iter().map(|(n, i)| (*n, *i)));
        segments.push(seg);
    }
    let extra = segments.len() - 1;
    Ok((segments, by_ndx, extra))
}

/// `find_matching_xattr` (xattrs.c:395-447): same count, then per
/// attribute (both lists name-sorted) same name_len, datum_len and name
/// bytes, and finally the datum: the digest for over-threshold values
/// (`memcmp` of the `xattr_sum_len` bytes at datum+1), the bytes
/// themselves for inline ones.
fn xattr_sets_equal(a: &[XattrPair], b: &[XattrPair]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        if x.name.len() != y.name.len()
            || x.datum.len() != y.datum.len()
            || x.name.as_bytes() != y.name.as_bytes()
        {
            return false;
        }
        match (&x.datum, &y.datum) {
            (XattrDatum::Inline(va), XattrDatum::Inline(vb)) => {
                if x.datum.is_out_of_band() {
                    xattr_value_digest(va) == xattr_value_digest(vb)
                } else {
                    va == vb
                }
            }
            _ => false,
        }
    })
}

/// Session hash of an attribute set, mirroring `xattr_lookup_hash`
/// (xattrs.c:373-389): the count, then per attribute the name (with its
/// length) and the datum - the digest for over-threshold values, the
/// bytes for inline ones. Only a bucket candidate still goes through
/// [`xattr_sets_equal`], exactly like rsync's hashtable lookup
/// (xattrs.c:395-412), so the lookup is not quadratic in the number of
/// distinct sets.
fn xattr_set_key(pairs: &[XattrPair]) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut h = DefaultHasher::new();
    pairs.len().hash(&mut h);
    for p in pairs {
        p.name.len().hash(&mut h);
        p.datum.len().hash(&mut h);
        p.name.as_bytes().hash(&mut h);
        match &p.datum {
            XattrDatum::Inline(v) => {
                if p.datum.is_out_of_band() {
                    xattr_value_digest(v).hash(&mut h);
                } else {
                    v.hash(&mut h);
                }
            }
            XattrDatum::Deferred { digest, .. } => digest.hash(&mut h),
        }
    }
    h.finish()
}

/// With `-X` negotiated, build the wire xattr blob of every entry
/// ourselves, in send order, like `send_xattr` + `rsync_xal_store`
/// (xattrs.c:495-543, :453-...): inline values ride in the literal
/// blob, over-threshold ones are replaced by their digest
/// (`encode_xattr_blob`), and a set equal to one already sent becomes a
/// back-reference `Reference(ndx)` (wire `varint(ndx+1)`). This is the
/// single source of truth: an entry that already carries a blob is
/// refused fail-closed, and a failed on-disk read of the sets is a
/// typed error, never "no attributes" (deliberately stricter than
/// rsync, which skips the file with `io_error |= IOERR_GENERAL`,
/// flist.c:1639-1642, and exits 23; the skip is a later piece).
/// ENOTSUP/EOPNOTSUPP from the read means "no xattr support on this
/// filesystem", i.e. an empty set (xattrs.c:160-161), not an error.
/// The name-sorted sets stay in `out.xattrs` and answer later OOB
/// requests; only the value is re-read at send time, like rsync.
fn prepare_source(
    source: &TreeUploadSource,
    preserve_xattrs: bool,
    segments: &[UploadSegment],
) -> Result<TreeUploadSource, AerorsyncError> {
    if !preserve_xattrs {
        return Ok(source.clone());
    }
    let mut out = source.clone();
    let mut sets: Vec<Option<Vec<XattrPair>>> = vec![None; out.entries.len()];
    // rsync_xal_l grows in send order: initial segment, then each extra
    // segment in DFS order. Hash buckets over set keys, like rsync's
    // rsync_xal_h (xattrs.c:395-412).
    let mut table: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut stored: Vec<Vec<XattrPair>> = Vec::new();
    for ei in segments.iter().flat_map(|s| s.wire.iter().copied()) {
        if out.entries[ei].xattrs.is_some() {
            return Err(TreeUploadError::PrecomputedXattrBlob { entry: ei }.into());
        }
        let mut pairs = match &source.xattrs {
            Some(sets0) => sets0.get(ei).and_then(|s| s.clone()).unwrap_or_default(),
            None => {
                let local = tree_entry_local_path(&source.root, &source.entries[ei].path)?;
                match (source.read_xattrs)(&local) {
                    Ok(p) => p,
                    Err(e) if is_xattr_not_supported(&e) => Vec::new(),
                    Err(_) => {
                        return Err(TreeUploadError::XattrReadFailed { path: local }.into());
                    }
                }
            }
        };
        // rsync_xal_get sorts by name then numbers backwards (xattrs.c:296-299)
        pairs.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        let key = xattr_set_key(&pairs);
        let reference = table
            .get(&key)
            .into_iter()
            .flatten()
            .copied()
            .find(|&ndx| xattr_sets_equal(&stored[ndx], &pairs));
        match reference {
            Some(ndx) => out.entries[ei].xattrs = Some(XattrWireEntry::Reference(ndx as u32)),
            None => {
                out.entries[ei].xattrs = Some(XattrWireEntry::Literal(pairs.clone()));
                table.entry(key).or_default().push(stored.len());
                stored.push(pairs.clone());
            }
        }
        sets[ei] = Some(pairs);
    }
    out.xattrs = Some(sets);
    Ok(out)
}

/// The entry's attribute set as prepared by [`prepare_source`]: already
/// name-sorted, the wire `num` being the 1-based position in that order.
fn entry_xattr_pairs(source: &TreeUploadSource, ei: usize) -> Vec<XattrPair> {
    source
        .xattrs
        .as_ref()
        .and_then(|sets| sets.get(ei))
        .and_then(|s| s.clone())
        .unwrap_or_default()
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
        // B3.3-1 is raw only; a -z session needs the session encoder of a
        // later piece (the p9z-up-inc capture is Falena's).
        if !matches!(self.literal_compression(), LiteralCompression::None) {
            return Err(TreeUploadError::CompressionUnsupported.into());
        }
        self.session_role = Some(SessionRole::Sender);
        let (segments, by_ndx, extra) = build_segments(&source.entries, inc_recurse, limits)?;
        let s = extra as i32;

        // --- file list: the initial segment goes out immediately ---
        self.phase = AerorsyncSessionPhase::FileListSending;
        let csum_len = self.negotiated_file_checksum_len()?;
        let opts = self.build_flist_options(csum_len);
        // B3.3-2: with -X negotiated the wire xattr blobs are built here,
        // in send order, from the attribute sets (single source of truth).
        let source = &prepare_source(source, opts.preserve_xattrs, &segments)?;
        let mut codec = FileListCodecState::new();
        let id0_names = self.compat_flags & CF_ID0_NAMES != 0;

        let first = &segments[0];
        let mut payload = Vec::new();
        for &ei in &first.wire {
            payload.extend_from_slice(&encode_file_list_entry(
                &source.entries[ei],
                &opts,
                &mut codec,
            ));
        }
        payload.extend_from_slice(&encode_file_list_terminator(&opts, 0));
        self.write_data_frame(&payload).await?;

        if !inc_recurse {
            // Non-incremental: one list, then the id-name lists
            // (flist.c:2513-2514, uidlist.c:407-413).
            if opts.preserve_uid || opts.preserve_acls {
                let b = encode_id_list(&source.uid_names, id0_names);
                self.write_data_frame(&b).await?;
            }
            if opts.preserve_gid || opts.preserve_acls {
                let b = encode_id_list(&source.gid_names, id0_names);
                self.write_data_frame(&b).await?;
            }
        }

        // Lookahead state for incremental recursion: extra segments are
        // sent while file_total - file_old_total < MIN_FILECNT_LOOKAHEAD
        // (send_extra_file_list, flist.c:2104), where file_old_total tracks
        // the entries up to the segment the last read item belonged to
        // (flist_for_ndx, rsync.c:395-400). Called at the top of every
        // send_files iteration and after each read item (sender.c:225/:261).
        let mut next_seg = 1usize;
        let mut file_total = segments[0].wire.len() as i64;
        let mut file_old_total = file_total;
        let mut eof_sent = false;
        let mut first_done = true;
        let mut cum = Vec::with_capacity(segments.len());
        let mut acc = 0i64;
        for seg in &segments {
            acc += seg.wire.len() as i64;
            cum.push(acc);
        }
        let mut ndx_seg: HashMap<i32, usize> = HashMap::new();
        for (i, seg) in segments.iter().enumerate() {
            ndx_seg.insert(seg.ndx_start - 1, i); // the gap belongs to this segment
            for k in 0..seg.wire.len() as i32 {
                ndx_seg.insert(seg.ndx_start + k, i);
            }
        }

        // --- transfer loop (sender.c:197 send_files) ---
        self.phase = AerorsyncSessionPhase::DeltaSending;
        let want_gen_dones = s + 5; // the generator sends S+5; we answer S+4
        let mut buffered: Vec<u8> = Vec::new();
        let mut dones_read = 0i32;
        let mut dones_sent = 0i32;
        let mut items = 0usize;
        'xfer: loop {
            if inc_recurse {
                self.send_pending_segments(
                    source,
                    &segments,
                    &opts,
                    &mut codec,
                    &mut next_seg,
                    &mut file_total,
                    file_old_total,
                    &mut eof_sent,
                    MIN_FILECNT_LOOKAHEAD,
                )
                .await?;
            }
            let ndx = loop {
                self.check_cancel("tree upload ndx")?;
                if !buffered.is_empty() {
                    match decode_ndx(&buffered, &mut self.inbound_ndx_state) {
                        Ok((n, c)) => {
                            buffered.drain(..c);
                            break n;
                        }
                        Err(RealWireError::NdxTruncated { .. }) => {}
                        Err(o) => return Err(map_realwire_error(o, "tree upload ndx")),
                    }
                }
                self.fill_frame(&mut buffered, sink, want_gen_dones, dones_read)
                    .await?;
            };
            if ndx == NDX_DONE {
                // The sender owes S+4 dones in total (sender.c:246/:254
                // phase echoes plus the final write at sender.c:460): echo
                // each as it is read until S+4 are out; the (S+5)-th
                // generator done ends the loop without an echo.
                if first_done {
                    // sender.c:241: the initial list leaves file_old_total
                    first_done = false;
                    file_old_total = file_old_total.saturating_sub(segments[0].wire.len() as i64);
                }
                dones_read += 1;
                if dones_sent < s + SENDER_DONE_EXTRA {
                    let b = encode_ndx(NDX_DONE, &mut self.outbound_ndx_state);
                    self.write_data_frame(&b).await?;
                    dones_sent += 1;
                } else {
                    break 'xfer;
                }
                continue;
            }
            if ndx < 0 {
                // Only items and NDX_DONE belong on the generator stream of
                // an upload; segment markers are sender->generator only.
                return Err(TreeUploadError::FlistMarkerFromGenerator { ndx }.into());
            }
            self.fill_until(&mut buffered, 2, sink, want_gen_dones, dones_read)
                .await?;
            let (iflags, c2) = match decode_item_flags(&buffered) {
                Ok((f, c)) => (f, c),
                Err(e) => return Err(map_realwire_error(e, "tree upload iflags")),
            };
            buffered.drain(..c2);
            if inc_recurse {
                // flist_for_ndx (rsync.c:395-400): the item's segment
                // advances file_old_total, then sender.c:261 may send more
                // extra file-list segments before the item is answered.
                if let Some(&si) = ndx_seg.get(&ndx) {
                    file_old_total = cum[si];
                }
                self.send_pending_segments(
                    source,
                    &segments,
                    &opts,
                    &mut codec,
                    &mut next_seg,
                    &mut file_total,
                    file_old_total,
                    &mut eof_sent,
                    MIN_FILECNT_LOOKAHEAD,
                )
                .await?;
            }
            if iflags & !SUPPORTED_IFLAGS != 0 {
                return Err(TreeUploadError::UnsupportedIflags { ndx, iflags }.into());
            }
            let Some(&ei) = by_ndx.get(&ndx) else {
                return Err(TreeUploadError::NdxOutOfRange { ndx }.into());
            };
            let entry = &source.entries[ei];
            // sender.c:279-281 (request) and sender.c:180-194 (answer):
            // the out-of-band exchange happens only when the session
            // negotiates -X and want_xattr_optim does not suppress it
            // (compat.c:746: protocol >= 31 and no CF_AVOID_XATTR_OPTIM;
            // the XNAME_FOLLOWS|LOCAL_CHANGE mask, sender.c:192/:280).
            let want_xattr_optim =
                self.protocol_version() >= 31 && self.compat_flags & CF_AVOID_XATTR_OPTIM == 0;
            let report_xattr = iflags & ITEM_REPORT_XATTR != 0
                && self.negotiated_xattrs
                && !(want_xattr_optim && iflags & (ITEM_XNAME_FOLLOWS | ITEM_LOCAL_CHANGE) != 0);
            let mut xattr_section: Vec<u8> = Vec::new();
            if report_xattr {
                let pairs = entry_xattr_pairs(source, ei);
                let requested = self
                    .read_xattr_request(&mut buffered, sink, ndx, &pairs)
                    .await?;
                // send_xattr_request (xattrs.c:633-651): answers in num
                // order, once per requested attribute, whatever the
                // request order. The value is re-read at send time
                // (xattrs.c:655-664); a failed re-read writes length 0
                // and the session goes on.
                let mut prior = 0i64;
                for &num in &requested {
                    let pair = &pairs[(num - 1) as usize];
                    let skip = i32::try_from(num - prior).map_err(|_| {
                        TreeUploadError::XattrVarintOverflow {
                            ndx,
                            value: num - prior,
                        }
                    })?;
                    xattr_section.extend_from_slice(&encode_varint(skip));
                    prior = num;
                    let local = tree_entry_local_path(&source.root, &entry.path)?;
                    match (source.reread_xattr)(&local, &pair.name) {
                        Some(v) => {
                            let len = i32::try_from(v.len()).map_err(|_| {
                                TreeUploadError::XattrVarintOverflow {
                                    ndx,
                                    value: v.len() as i64,
                                }
                            })?;
                            xattr_section.extend_from_slice(&encode_varint(len));
                            xattr_section.extend_from_slice(&v);
                        }
                        None => xattr_section.extend_from_slice(&encode_varint(0)),
                    }
                }
                xattr_section.push(0);
            }
            // Echo of ndx + iflags (write_ndx_and_attrs, sender.c:178-196),
            // with the out-of-band xattr section right after the iflags.
            let mut payload = encode_ndx(ndx, &mut self.outbound_ndx_state);
            payload.extend_from_slice(&encode_item_flags(iflags));
            payload.extend_from_slice(&xattr_section);
            if iflags & ITEM_TRANSFER != 0 {
                if !is_regular_mode(entry.mode) {
                    return Err(TreeUploadError::NonRegularTransfer {
                        ndx,
                        mode: entry.mode,
                    }
                    .into());
                }
                // sum_head from the generator; B3.3-1 answers literal only.
                self.fill_until(&mut buffered, 16, sink, want_gen_dones, dones_read)
                    .await?;
                let (head, c3) = match decode_sum_head(&buffered) {
                    Ok((h, c)) => (h, c),
                    Err(e) => return Err(map_realwire_error(e, "tree upload sum_head")),
                };
                buffered.drain(..c3);
                let blocks = head.count as usize * (4 + head.checksum_length as usize);
                self.fill_until(&mut buffered, blocks, sink, want_gen_dones, dones_read)
                    .await?;
                buffered.drain(..blocks);
                if head.count > 0 {
                    return Err(TreeUploadError::DeltaNotSupported {
                        ndx,
                        count: head.count,
                    }
                    .into());
                }
                // sum_head echo (sender.c:410), then the literal token
                // stream (match.c:359): int32 len + bytes per chunk of at
                // most CHUNK_SIZE (simple_send_token, token.c:306-318),
                // end token 0, whole-file checksum (:408). The file is
                // streamed chunk by chunk, never held whole in memory.
                payload.extend_from_slice(&encode_sum_head(&head));
                self.write_data_frame(&payload).await?;
                let local = tree_entry_local_path(&source.root, &entry.path)?;
                let mut file = tokio::fs::File::open(&local).await.map_err(|e| {
                    AerorsyncError::transport(format!(
                        "tree upload: cannot open {}: {e}",
                        local.display()
                    ))
                })?;
                let mut hasher = self.file_checksum_kind()?.streaming_hasher();
                let mut chunk = vec![0u8; LITERAL_CHUNK];
                loop {
                    let n = file.read(&mut chunk).await.map_err(|e| {
                        AerorsyncError::transport(format!(
                            "tree upload: cannot read {}: {e}",
                            local.display()
                        ))
                    })?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&chunk[..n]);
                    let mut tok = Vec::with_capacity(4 + n);
                    tok.extend_from_slice(&(n as i32).to_le_bytes());
                    tok.extend_from_slice(&chunk[..n]);
                    self.write_data_frame(&tok).await?;
                }
                let mut tail = 0i32.to_le_bytes().to_vec();
                tail.extend_from_slice(&hasher.finish());
                self.write_data_frame(&tail).await?;
                items += 1;
                continue 'xfer;
            }
            self.write_data_frame(&payload).await?;
            items += 1;
        }
        // The whole generator flow must be consumed: nothing may be left
        // unread after the last NDX_DONE.
        if !buffered.is_empty() {
            return Err(TreeUploadError::TrailingBytes {
                len: buffered.len(),
            }
            .into());
        }
        self.phase = AerorsyncSessionPhase::DeltaSent;
        Ok(TreeUploadOutcome {
            segments_sent: extra,
            items_answered: items,
            ndx_done_sent: dones_sent,
        })
    }

    /// `send_extra_file_list` (flist.c:2089-2184): send pending dir
    /// segments while `file_total - file_old_total < at_least`
    /// (flist.c:2104), each announced with `NDX_FLIST_OFFSET - dir_ndx`
    /// (flist.c:2117); when the dir walk is exhausted, write
    /// `NDX_FLIST_EOF` (flist.c:2172).
    #[allow(clippy::too_many_arguments)]
    async fn send_pending_segments(
        &mut self,
        source: &TreeUploadSource,
        segments: &[UploadSegment],
        opts: &FileListDecodeOptions,
        codec: &mut FileListCodecState,
        next_seg: &mut usize,
        file_total: &mut i64,
        file_old_total: i64,
        eof_sent: &mut bool,
        at_least: i64,
    ) -> Result<(), AerorsyncError> {
        while *file_total - file_old_total < at_least {
            let Some(seg) = segments.get(*next_seg) else {
                break;
            };
            let mut p = encode_ndx(
                NDX_FLIST_OFFSET - seg.dir_ndx.unwrap_or(0),
                &mut self.outbound_ndx_state,
            );
            for &ei in &seg.wire {
                p.extend_from_slice(&encode_file_list_entry(&source.entries[ei], opts, codec));
            }
            p.extend_from_slice(&encode_file_list_terminator(opts, 0));
            self.write_data_frame(&p).await?;
            *file_total += seg.wire.len() as i64;
            *next_seg += 1;
            if *next_seg == segments.len() && !*eof_sent {
                let eof = encode_ndx(NDX_FLIST_EOF, &mut self.outbound_ndx_state);
                self.write_data_frame(&eof).await?;
                *eof_sent = true;
                self.phase = AerorsyncSessionPhase::FileListSent;
            }
        }
        Ok(())
    }

    /// `recv_xattr_request` on the sender (xattrs.c:681-756): read
    /// relative varints until the terminating 0, each accumulating onto
    /// an absolute 1-based `num` into the entry's name-sorted attribute
    /// list. The result is sorted and deduplicated (the answer goes out
    /// in num order, once per attribute, xattrs.c:633-651). A `num`
    /// with no matching attribute, or one whose value rides inline, is
    /// a protocol error in rsync (xattrs.c:727-737); here both are
    /// typed errors, and so is a stream that ends before the 0.
    /// Never a panic.
    async fn read_xattr_request(
        &mut self,
        buffered: &mut Vec<u8>,
        sink: &mut dyn EventSink,
        ndx: i32,
        pairs: &[XattrPair],
    ) -> Result<Vec<i64>, AerorsyncError> {
        let mut requested = Vec::new();
        let mut num = 0i64;
        loop {
            let rel = loop {
                self.check_cancel("xattr request")?;
                if !buffered.is_empty() {
                    match decode_varint(&buffered[..]) {
                        Ok((v, c)) => {
                            buffered.drain(..c);
                            break v;
                        }
                        Err(RealWireError::TruncatedBuffer { .. }) => {}
                        Err(o) => return Err(map_realwire_error(o, "xattr request")),
                    }
                }
                match self.next_data_frame_redo_aware(sink).await? {
                    NextDataFrame::Data(b) => buffered.extend_from_slice(&b),
                    NextDataFrame::Redo { flist_index } => {
                        return Err(TreeUploadError::RedoRequested { ndx: flist_index }.into())
                    }
                    NextDataFrame::Closed => {
                        return Err(TreeUploadError::XattrRequestUnterminated { ndx }.into())
                    }
                }
            };
            if rel == 0 {
                break;
            }
            num += rel;
            requested.push(num);
        }
        // The request may arrive in any order (negative steps allowed,
        // xattrs.c:701-706) and may repeat a num; the answer is sent in
        // num order, once per attribute (xattrs.c:633-651).
        requested.sort_unstable();
        requested.dedup();
        for &num in &requested {
            if num < 1 || num as usize > pairs.len() {
                return Err(TreeUploadError::XattrRequestNumNotFound { ndx, num }.into());
            }
            if !pairs[(num - 1) as usize].datum.is_out_of_band() {
                return Err(TreeUploadError::XattrRequestNotAbbreviated { ndx, num }.into());
            }
        }
        Ok(requested)
    }

    /// Pull one more mux frame into `buffered`, mapping the two non-data
    /// outcomes the same way at every call site: MSG_REDO surfaces as the
    /// typed redo error, a clean EOF as the wrong-done-count error.
    async fn fill_frame(
        &mut self,
        buffered: &mut Vec<u8>,
        sink: &mut dyn EventSink,
        want_gen_dones: i32,
        dones_read: i32,
    ) -> Result<(), AerorsyncError> {
        self.check_cancel("tree upload fill")?;
        match self.next_data_frame_redo_aware(sink).await? {
            NextDataFrame::Data(b) => {
                buffered.extend_from_slice(&b);
                Ok(())
            }
            NextDataFrame::Redo { flist_index } => {
                Err(TreeUploadError::RedoRequested { ndx: flist_index }.into())
            }
            NextDataFrame::Closed => Err(TreeUploadError::WrongDoneCount {
                expected: want_gen_dones,
                got: dones_read,
            }
            .into()),
        }
    }

    /// Fill `buffered` until at least `need` app bytes are available.
    async fn fill_until(
        &mut self,
        buffered: &mut Vec<u8>,
        need: usize,
        sink: &mut dyn EventSink,
        want_gen_dones: i32,
        dones_read: i32,
    ) -> Result<(), AerorsyncError> {
        while buffered.len() < need {
            self.fill_frame(buffered, sink, want_gen_dones, dones_read)
                .await?;
        }
        Ok(())
    }
}
