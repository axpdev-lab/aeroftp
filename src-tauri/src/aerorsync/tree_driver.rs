//! Tree-list reception: the multi-entry file list of an incremental
//! recursion session, received segment by segment (B3.1).
//!
//! In a real download the sender emits the initial list and then the
//! segments of its own lookahead, and then waits for the receiver's
//! requests: no item ndx ever arrives unprompted on our inbound stream.
//! So reception is split in two calls the B3.2 event loop drives:
//! [`AerorsyncDriver::receive_initial_tree_list`] reads only the initial
//! list (plus the id-name lists of a non-incremental session) and never
//! reads an ndx after it, and [`AerorsyncDriver::receive_tree_segment`]
//! decodes one more segment after the loop has classified a segment
//! marker with [`classify_tree_ndx`]. One [`FileListStreamDecoder`] per
//! segment hands the codec state to the next through
//! [`FileListStreamDecoder::into_parts`]; one [`SessionTables`] and the
//! inbound `NdxState` live for the whole session inside [`TreeListState`],
//! and bytes read past a segment's end-of-list stay in the state, never
//! lost. Items (ndx >= 0) are B3.2: nothing here consumes them.
//!
//! Two numberings exist per segment: [`TreeEntry::ndx`] is the SORTED ndx
//! (`ndx_start +` the entry's position in the segment's sorted order,
//! [`tree_entry_cmp`], sorted per segment in inc and once over the whole
//! list in noinc), which is the ndx the B3.2 generator requests items at;
//! [`TreeEntry::wire_pos`] is the 0-based wire position inside the segment
//! (wire ndx = `ndx_start + wire_pos`), the wire position used by B4 for
//! the hardlink references. With `--iconv` rsync keeps the wire order
//! (`need_unsorted_flist`, options.c:2049); the product never sends
//! `--iconv`. The gap `ndx_start - 1` at every segment boundary is the
//! numbering hole the parent directory leaves (A4).
//! Measured on p9big-dl-inc (NAS 3113): the sender uses that hole as the
//! item ndx of the segment's directory (iflags IS_NEW|LOCAL_CHANGE, no
//! data); B3.2 serves it, B3.1 only records it.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::fmt;
use std::path::{Path, PathBuf};

use crate::aerorsync::engine_adapter::{BaselineSource, EngineDeltaOp, FileBaseline};
use crate::aerorsync::events::EventSink;
use crate::aerorsync::native_driver::FileChecksumHasher;
use crate::aerorsync::native_driver::{
    check_sum_head_echo, map_realwire_error, AerorsyncDriver, AerorsyncSessionPhase,
    DeltaReceiveDecoder, LiteralCompression, TreeFrame, ITEM_REPORT_XATTR,
};
use crate::aerorsync::real_wire::{
    decode_ndx, decode_varint, encode_item_flags, encode_ndx, encode_xattr_request_section,
    is_device_mode, is_directory_mode, is_regular_mode, is_special_mode, is_symlink_mode,
    resolve_xattr_datum_section, DeltaStreamDecoder, DeltaStreamGrammar, FileListCodecState,
    FileListDecodeOutcome, FileListEntry, FileListStreamDecoder, IdListDecoder, IdNameList,
    RealWireError, XattrPair, MAX_FILE_LIST_ENTRY_BYTES, NDX_DEL_STATS, NDX_DONE, NDX_FLIST_EOF,
    NDX_FLIST_OFFSET,
};
use crate::aerorsync::session_state::{ResolvedMetadata, SessionTables, MAX_SESSION_ID_NAMES};
use crate::aerorsync::transport::RawRemoteShellTransport;
use crate::aerorsync::types::{AerorsyncError, AerorsyncErrorKind, SessionRole};

/// `CF_INC_RECURSE` from rsync `compat.c`/`rsync.h`: the peer negotiated
/// incremental recursion, so segments arrive interleaved with the items
/// and the first entry of the initial list is ndx 1, not 0 (a segment
/// boundary always leaves a gap).
pub(super) const CF_INC_RECURSE: i32 = 1;
/// `CF_ID0_NAMES` from rsync `compat.c`/`rsync.h`: id lists carry a name
/// for id 0 after the zero terminator.
const CF_ID0_NAMES: i32 = 1 << 8;

/// Default session ceiling on tree-list entries. Provisional 1.000.000:
/// it must stay above the B0 gate p8-dl (50.001 session entries), and B3.4
/// measures the RSS per entry and fixes the definitive value.
pub const DEFAULT_MAX_TREE_ENTRIES: usize = 1_000_000;

/// Caller-supplied ceilings for tree-list reception. Both are per-entry /
/// per-session bounds, never a bound on the whole list buffer:
/// `FILE_LIST_BUFFER_MAX` in `native_driver.rs` stays where it is and only
/// guards the single-file path (D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeListLimits {
    /// Session ceiling on decoded entries. Default
    /// [`DEFAULT_MAX_TREE_ENTRIES`].
    pub max_entries: usize,
    /// Per-entry byte ceiling, handed to the segment decoder. Default
    /// [`MAX_FILE_LIST_ENTRY_BYTES`].
    pub max_entry_bytes: usize,
    /// Session ceiling on the segments that follow the initial list,
    /// empty ones included: an empty segment carries no entry, so the
    /// entry ceiling alone does not bound how many the session retains.
    /// Default [`DEFAULT_MAX_TREE_SEGMENTS`].
    pub max_segments: usize,
}

/// Default [`TreeListLimits::max_segments`]. Each extra segment lists one
/// directory the sender already sent as an entry, so a real tree never
/// has more segments than the entry ceiling allows entries.
pub const DEFAULT_MAX_TREE_SEGMENTS: usize = DEFAULT_MAX_TREE_ENTRIES;

impl Default for TreeListLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_TREE_ENTRIES,
            max_entry_bytes: MAX_FILE_LIST_ENTRY_BYTES,
            max_segments: DEFAULT_MAX_TREE_SEGMENTS,
        }
    }
}

/// One decoded tree entry: the wire entry plus its resolved metadata, the
/// sorted ndx, the wire position (B4 needs the wire ndx for hardlinks),
/// and the device/special mark that B3.2 turns into
/// `Failed { SpecialUnsupported }` without a wire request.
#[derive(Debug, Clone)]
pub struct TreeEntry {
    /// Sorted ndx of this entry: `ndx_start +` its position in the
    /// segment's sorted order ([`tree_entry_cmp`]). This is the ndx the
    /// B3.2 generator requests items at.
    pub ndx: i32,
    /// 0-based wire position inside the segment (wire ndx =
    /// `ndx_start + wire_pos`): the wire position used by B4 for the
    /// hardlink references (`first_hlink_ndx`, flist.c:507-510).
    pub wire_pos: usize,
    /// The decoded entry, back-references still unresolved at codec level.
    pub entry: FileListEntry,
    /// ACL/xattr references resolved against the session tables.
    pub resolved: ResolvedMetadata,
    /// True for character/block devices, fifos and sockets: received and
    /// marked here, never refused at list level (D3).
    pub device_or_special: bool,
}

/// The sorted order of one segment's entries: rsync's `f_name_cmp`
/// (flist.c:3204-3317), ported line for line by [`f_name_cmp`]. The sort is
/// rsync's stable merge sort (flist.c:1738-1756), so `Vec::sort_by`
/// (stable) is used, never `sort_unstable_by`. The sort runs per segment in
/// inc recursion and once over the whole list in noinc
/// (`flist_sort_and_clean`, flist.c:2968, :2980); the next segment's
/// `ndx_start` is the previous one plus `used` plus 1 (flist.c:2918), so the
/// gap is unchanged. The generator requests items at the sorted ndx, so an
/// order that differs from the sender's by one pair writes one file's data
/// under the other's name.
pub fn tree_entry_cmp(a: &TreeEntry, b: &TreeEntry) -> std::cmp::Ordering {
    flist_entry_cmp(&a.entry, &b.entry)
}

/// [`tree_entry_cmp`] over bare list entries, so tests can sort a decoded
/// capture list with the same rule the driver applies.
pub fn flist_entry_cmp(a: &FileListEntry, b: &FileListEntry) -> std::cmp::Ordering {
    f_name_cmp(
        &a.path,
        is_directory_mode(a.mode),
        &b.path,
        is_directory_mode(b.mode),
    )
}

/// The type `f_name_cmp` gives a name part: `t_PATH` for a directory (and
/// every dirname), `t_ITEM` for anything else. At a type change the
/// `t_ITEM` sorts first, so the files of a directory come before its
/// subdirectories. This driver speaks protocol 31 or later
/// (`MIN_PEER_PROTOCOL`), so the `protocol_version >= 29` branch always
/// holds and a directory is `t_PATH`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FncType {
    Item,
    Path,
}

/// Where `f_name_cmp` is inside a name: the dirname, the `/` after it, the
/// basename, or past its end (where a directory reads one more `/`).
#[derive(Clone, Copy)]
enum FncState {
    Dir,
    Slash,
    Base,
    Trailing,
}

/// One side of [`f_name_cmp`]: the bytes being read (`part[at..]`), the
/// state and type of that part, and the entry's basename and kind.
struct FncCursor<'a> {
    part: &'a [u8],
    at: usize,
    state: FncState,
    kind: FncType,
    basename: &'a [u8],
    is_dir: bool,
}

impl<'a> FncCursor<'a> {
    /// The cursor at its basename (`f1->basename` in flist.c): a directory
    /// named `.` reads as an empty `t_ITEM` past its end, so it sorts first.
    fn at_basename(&mut self) {
        self.part = self.basename;
        self.at = 0;
        self.kind = if self.is_dir {
            FncType::Path
        } else {
            FncType::Item
        };
        if self.kind == FncType::Path && self.basename == b"." {
            self.kind = FncType::Item;
            self.state = FncState::Trailing;
            self.part = b"";
        } else {
            self.state = FncState::Base;
        }
    }

    /// The byte under the cursor, 0 past the end of the part (the C
    /// strings end in NUL; a file-list name never holds one).
    fn byte(&self) -> u8 {
        self.part.get(self.at).copied().unwrap_or(0)
    }
}

/// rsync's `f_name_cmp` (flist.c:3204-3317), protocol 29 and later: the
/// dirname compares as one string with its `/` separators, a `/` follows
/// it, then the basename, and a directory's basename reads one more `/`
/// at its end. So the directory `foo` (`foo/`) sorts after the directory
/// `foo.bar`, because `.` is below `/`, while the file `foo` sorts before
/// the file `foo.bar`. Two entries of one directory share a dirname, which
/// the C code skips by pointer (`c1 == c2`): equal dirnames are skipped
/// here too, which reaches the same result.
pub(crate) fn f_name_cmp(
    a_path: &[u8],
    a_is_dir: bool,
    b_path: &[u8],
    b_is_dir: bool,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn split(path: &[u8]) -> (Option<&[u8]>, &[u8]) {
        match path.iter().rposition(|c| *c == b'/') {
            Some(i) => (Some(&path[..i]), &path[i + 1..]),
            None => (None, path),
        }
    }
    let (a_dir, a_base) = split(a_path);
    let (b_dir, b_base) = split(b_path);
    let (a_dir, b_dir) = if a_dir == b_dir {
        (None, None)
    } else {
        (a_dir, b_dir)
    };
    let mut c1 = FncCursor {
        part: b"",
        at: 0,
        state: FncState::Base,
        kind: FncType::Item,
        basename: a_base,
        is_dir: a_is_dir,
    };
    let mut c2 = FncCursor {
        part: b"",
        at: 0,
        state: FncState::Base,
        kind: FncType::Item,
        basename: b_base,
        is_dir: b_is_dir,
    };
    for (c, dir) in [(&mut c1, a_dir), (&mut c2, b_dir)] {
        match dir {
            None => c.at_basename(),
            Some(dir) => {
                c.part = dir;
                c.at = 0;
                c.kind = FncType::Path;
                c.state = FncState::Dir;
            }
        }
    }
    let by_type = |t1: FncType| {
        if t1 == FncType::Path {
            Ordering::Greater
        } else {
            Ordering::Less
        }
    };
    if c1.kind != c2.kind {
        return by_type(c1.kind);
    }
    loop {
        if c1.byte() == 0 {
            match c1.state {
                FncState::Dir => {
                    c1.state = FncState::Slash;
                    c1.part = b"/";
                    c1.at = 0;
                }
                FncState::Slash => c1.at_basename(),
                FncState::Base => {
                    c1.state = FncState::Trailing;
                    if c1.kind == FncType::Path {
                        c1.part = b"/";
                        c1.at = 0;
                    } else {
                        c1.kind = FncType::Item;
                    }
                }
                FncState::Trailing => c1.kind = FncType::Item,
            }
            if c2.byte() != 0 && c1.kind != c2.kind {
                return by_type(c1.kind);
            }
        }
        if c2.byte() == 0 {
            match c2.state {
                FncState::Dir => {
                    c2.state = FncState::Slash;
                    c2.part = b"/";
                    c2.at = 0;
                }
                FncState::Slash => c2.at_basename(),
                FncState::Base => {
                    c2.state = FncState::Trailing;
                    if c2.kind == FncType::Path {
                        c2.part = b"/";
                        c2.at = 0;
                    } else {
                        if c1.byte() == 0 {
                            return Ordering::Equal;
                        }
                        c2.kind = FncType::Item;
                    }
                }
                FncState::Trailing => {
                    if c1.byte() == 0 {
                        return Ordering::Equal;
                    }
                    c2.kind = FncType::Item;
                }
            }
            if c1.kind != c2.kind {
                return by_type(c1.kind);
            }
        }
        let (b1, b2) = (c1.byte(), c2.byte());
        c1.at += 1;
        c2.at += 1;
        if b1 != b2 {
            return b1.cmp(&b2);
        }
    }
}

/// One file-list segment: the entries of one directory, starting at
/// `ndx_start`. `dir_ndx` is the `dir_flist` index the segment marker
/// carried (`NDX_FLIST_OFFSET - marker`), `None` for the initial list.
/// `gap_ndx` (= `ndx_start - 1`) is the numbering hole the parent
/// directory leaves (A4). The sender uses it as the item ndx of the
/// segment's directory (attributes only, no data); B3.2 serves it.
#[derive(Debug, Clone)]
pub struct DirSegment {
    /// Wire ndx of the segment's first entry.
    pub ndx_start: i32,
    /// `dir_flist` index announced by the segment marker; `None` for the
    /// initial list, which no marker announces.
    pub dir_ndx: Option<i32>,
    /// `ndx_start - 1`: the numbering gap, used by the sender as the item
    /// ndx of the segment's directory (no data); B3.2 serves it.
    pub gap_ndx: i32,
    /// The segment's entries in SORTED order ([`tree_entry_cmp`]): `ndx` is
    /// the sorted ndx (`ndx_start +` position here), `wire_pos` the 0-based
    /// wire position.
    pub entries: Vec<TreeEntry>,
}

/// The file list accumulated so far: every segment received, in arrival
/// order, plus the trailing id-name lists of a non-incremental session.
#[derive(Debug, Clone, Default)]
pub struct SessionFileList {
    pub segments: Vec<DirSegment>,
    /// Uid name list sent after a non-incremental list; empty otherwise.
    pub uid_names: IdNameList,
    /// Gid name list sent after a non-incremental list; empty otherwise.
    pub gid_names: IdNameList,
}

impl SessionFileList {
    /// Every entry of every segment, in segment order.
    pub fn entries(&self) -> impl Iterator<Item = &TreeEntry> {
        self.segments.iter().flat_map(|s| s.entries.iter())
    }

    /// Total number of entries across all segments.
    pub fn len(&self) -> usize {
        self.segments.iter().map(|s| s.entries.len()).sum()
    }

    /// True when no segment carried an entry.
    pub fn is_empty(&self) -> bool {
        self.segments.iter().all(|s| s.entries.is_empty())
    }
}

/// Per-entry outcome, B3.2 and later. Defined now so the B3.2 failure
/// taxonomy has a home; unused in B3.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryResult {
    Committed,
    Skipped,
    Failed(EntryFailure),
}

/// Why an entry failed, B3.2 and later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryFailure {
    /// A device or special arrived in download: the generator never asks
    /// for it, so it fails without any wire request (D3).
    SpecialUnsupported,
    /// Whole-file checksum mismatch at finalize time (A3), on the request
    /// and again on its redo.
    WholeFileChecksumMismatch,
    /// Local I/O failure (create, write, symlink, metadata): the entry is
    /// marked Failed and the walk continues (D4).
    LocalIo,
    /// The peer chose a symlink whose target escapes the download root:
    /// Failed(UnsafeSymlink) and the walk continues.
    UnsafeSymlink,
    /// The sender answered this entry's request with `MSG_NO_SEND`
    /// (sender.c:366: it could not open the file): nothing is created
    /// locally and the walk continues with the next entry.
    NotSentBySender,
    /// The sender's data rebuilt a file of another size than the file list
    /// announced: nothing is published, the old local file stays.
    SizeMismatch { announced: i64, received: u64 },
    /// The source has a directory where the destination has something else
    /// (a regular file): the local entry is left as it is. Stock rsync
    /// deletes it and makes the directory; this download carries no
    /// permission to delete.
    NotADirectoryLocally,
    /// On Windows, a name Win32 would read as another file
    /// ([`is_windows_unrepresentable`]): nothing is created and the walk
    /// continues.
    NameUnrepresentable,
    /// The local file the request was signed from changed in place while
    /// the request was out, and again while its redo was out: a block the
    /// sender copied no longer matches the sum it was signed with. Nothing
    /// is published, the local file stays as it is, and the walk continues.
    BasisChanged,
    /// The entry's local path names an object another entry of this
    /// download already made or prepared, `of` being that entry's ndx: two
    /// remote names the destination folds into one (`Report.txt` and
    /// `report.txt` on a case-insensitive or casefolded filesystem), or a
    /// path inside a directory entry that failed this way. Nothing of this
    /// entry is opened or changed, and the earlier entry stays as it landed.
    Alias { of: i32 },
    /// The directory at this entry's path, or for a file or a symlink the
    /// directory it goes into, was not the one the download found there,
    /// or read back right after making it: when it was prepared (another
    /// directory put at the path in between), when a file or a symlink
    /// was about to be requested or written into it, when a file was
    /// about to be published there, or when the final pass was due to set
    /// its metadata (moved, removed, or replaced by another directory, a
    /// file or a link). Nothing is applied to what is there now, and
    /// nothing of it is read. A directory swapped in between this
    /// download's own mkdir and that read is not seen (see
    /// [`AerorsyncDriver::drive_download_tree`]).
    DirectoryReplaced,
    /// A directory's requested ACLs or xattrs were not applied: a write
    /// failed, or with `fail_on_metadata_loss` the destination does not
    /// support them or the value never arrived (an xattr value sent out of
    /// band, which a tree download does not request for a directory). The
    /// directory is there and its children are served.
    MetadataNotApplied,
}

/// What a decoded ndx means for the B3.2 event loop. Pure function:
/// `NDX_DONE` is a valid case, not an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeNdx {
    /// First (or next) item ndx, >= 0: the sender answered a request.
    Item(i32),
    /// A new segment was announced; `dir_ndx` is the `dir_flist` index
    /// the marker carried (`NDX_FLIST_OFFSET - ndx`).
    Segment { dir_ndx: i32 },
    /// The sender closed the file list (`NDX_FLIST_EOF`).
    FlistEof,
    /// End-of-phase marker (`NDX_DONE`).
    Done,
    /// Delete statistics (`NDX_DEL_STATS`). A receiver gets it only as the
    /// sender's echo of the one its own generator wrote (`rsync.c`
    /// 337-340), which this receiver never writes, so the walk refuses it;
    /// kept total so the classifier never panics on a sentinel.
    DelStats,
}

/// What [`AerorsyncDriver::read_tree_ndx`] popped off the wire.
pub(super) enum TreeNdxRead {
    /// A decoded ndx (item, segment marker, or done/eof sentinel).
    Ndx(i32),
    /// `MSG_NO_SEND` for the awaited file index (already validated
    /// against `TreeListState::awaiting_file_echo`).
    NoSend(i32),
}

/// Classify one decoded ndx for the B3.2 event loop.
pub fn classify_tree_ndx(ndx: i32) -> TreeNdx {
    if ndx >= 0 {
        TreeNdx::Item(ndx)
    } else if ndx == NDX_FLIST_EOF {
        TreeNdx::FlistEof
    } else if ndx == NDX_DONE {
        TreeNdx::Done
    } else if ndx == NDX_DEL_STATS {
        TreeNdx::DelStats
    } else {
        TreeNdx::Segment {
            dir_ndx: NDX_FLIST_OFFSET - ndx,
        }
    }
}

/// Session-wide state that survives between tree-list calls: the session
/// tables, the codec state handed segment to segment, the next wire ndx,
/// the entry total, the accumulated end-of-list I/O error flags, and the
/// bytes already read off the wire but not yet consumed (C1: `rest` from
/// `into_parts` and any frame tail past an end-of-list stay here, the
/// next reader consumes them first).
#[derive(Debug)]
pub struct TreeListState {
    pub tables: SessionTables,
    pub codec_state: FileListCodecState,
    /// Wire ndx the next decoded entry will take.
    pub next_ndx: i32,
    /// Entries decoded so far in this session.
    pub total_entries: usize,
    /// Segments received after the initial list, empty ones included.
    pub total_segments: usize,
    /// The `dir_ndx` of every segment received: the sender lists each
    /// directory once, so a second marker for one is refused.
    pub(crate) segment_dirs: std::collections::HashSet<i32>,
    /// OR of every segment terminator's `io_error`; a segment that ends
    /// with an I/O error does not abort the tree (C3).
    pub io_error: i32,
    /// Bytes read from the wire but not consumed by any decoder yet.
    pub buffered: Vec<u8>,
    /// Session-wide zstd decompressor for the download path: stock rsync
    /// sends ONE zstd frame for the whole session, split across the
    /// files' DEFLATED_DATA records, so the DCtx must outlive each file.
    pub(crate) zstd_rx: Option<crate::aerorsync::real_wire::ZstdSessionDecoder>,
    /// The file ndx whose echo is currently awaited (`Some` only while
    /// `wait_tree_echo` runs for a regular-file request). A `MSG_NO_SEND`
    /// is accepted only for this index; anything else is invalid_frame.
    pub(crate) awaiting_file_echo: Option<i32>,
    /// Set when an accepted `MSG_NO_SEND` overtook a segment mid-read:
    /// the echo for `awaiting_file_echo` will never arrive.
    pub(crate) not_sent: bool,
}

impl TreeListState {
    /// Fresh state for one session direction: with incremental recursion
    /// the first entry is ndx 1 (a segment boundary always leaves a gap),
    /// without it ndx 0.
    pub fn new(inc_recurse: bool) -> Self {
        Self {
            tables: SessionTables::new(),
            codec_state: FileListCodecState::new(),
            next_ndx: if inc_recurse { 1 } else { 0 },
            total_entries: 0,
            total_segments: 0,
            segment_dirs: std::collections::HashSet::new(),
            io_error: 0,
            buffered: Vec::new(),
            zstd_rx: None,
            awaiting_file_echo: None,
            not_sent: false,
        }
    }
}

/// The result of [`AerorsyncDriver::receive_initial_tree_list`]: the
/// initial list as a segment, the session state to carry into the B3.2
/// event loop, and the id-name lists when the session is not incremental.
#[derive(Debug)]
pub struct TreeListStart {
    /// The initial list (`dir_ndx == None`).
    pub initial: DirSegment,
    /// Session state after the initial list; `buffered` may already hold
    /// the next ndx, unread (C1).
    pub state: TreeListState,
    /// Uid name list of a non-incremental session; empty otherwise.
    pub uid_names: IdNameList,
    /// Gid name list of a non-incremental session; empty otherwise.
    pub gid_names: IdNameList,
}

/// `PATH_MAX` bound for a joined local path (Linux default).
pub const PATH_MAX_BYTES: usize = 4096;

/// Why a peer-chosen file-list name is refused as a local path. In a tree
/// download the names come from the peer, so a hostile or broken sender
/// is the new attack surface: a refused name is a STREAM error, the
/// session stops (never a per-entry `Failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreePathError {
    /// Empty name.
    EmptyName,
    /// Absolute name (`/etc/x`).
    AbsoluteName,
    /// A `.` or `..` component.
    DotComponent,
    /// An empty component (`a//b`, trailing slash).
    EmptyComponent,
    /// A NUL byte in the name.
    NulByte,
    /// The joined path exceeds [`PATH_MAX_BYTES`].
    TooLong,
    /// On Windows, a name that leaves the download root there
    /// ([`is_windows_path_escape`]).
    WindowsPathSyntax,
}

impl fmt::Display for TreePathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            TreePathError::EmptyName => "empty file-list name",
            TreePathError::AbsoluteName => "absolute file-list name",
            TreePathError::DotComponent => "file-list name with a . or .. component",
            TreePathError::EmptyComponent => "file-list name with an empty component",
            TreePathError::NulByte => "file-list name with a NUL byte",
            TreePathError::TooLong => "joined local path exceeds PATH_MAX",
            TreePathError::WindowsPathSyntax => {
                "file-list name Windows reads as a separator, a drive or a parent directory"
            }
        };
        f.write_str(msg)
    }
}

impl std::error::Error for TreePathError {}

impl From<TreePathError> for AerorsyncError {
    fn from(err: TreePathError) -> Self {
        // A refused peer-chosen name is a stream error: not a RealWireError,
        // so the retry classification never sees it.
        AerorsyncError::new(
            AerorsyncErrorKind::InvalidFrame,
            format!("unsafe peer-chosen path: {err}"),
        )
    }
}

/// Whether `name` leaves the download root on Windows, all of it legal on
/// Unix: `\\` is a separator there (`..\\..\\x` climbs), a drive letter
/// and `:` open the first component on another drive (`C:x`, `C:\\x`), and
/// a component of dots and spaces only is trimmed by Win32 to `.`, `..`
/// or nothing (`.. ` reads as `..`). A stream error, like every other
/// escape.
pub fn is_windows_path_escape(name: &[u8]) -> bool {
    name.contains(&b'\\')
        || matches!(name, [letter, b':', ..] if letter.is_ascii_alphabetic())
        || name
            .split(|b| *b == b'/')
            .any(|part| part.iter().all(|b| *b == b'.' || *b == b' '))
}

/// Whether Win32 reads `name` as another file than the one it names inside
/// the download root: a `:` opens an alternate data stream, a component
/// ending in `.` or a space loses it, and a reserved device name (`CON`,
/// `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM` or `LPT` with a digit
/// 0-9 or a superscript 1-3, with or without an extension) opens the
/// device. Legal names on Unix: the entry fails alone
/// ([`EntryFailure::NameUnrepresentable`]).
pub fn is_windows_unrepresentable(name: &[u8]) -> bool {
    const DEVICES: [&[u8]; 6] = [b"CON", b"PRN", b"AUX", b"NUL", b"CONIN$", b"CONOUT$"];
    const SUPERSCRIPTS: [&[u8]; 3] = [
        "\u{b9}".as_bytes(),
        "\u{b2}".as_bytes(),
        "\u{b3}".as_bytes(),
    ];
    if name.contains(&b':') {
        return true;
    }
    name.split(|b| *b == b'/').any(|part| {
        if matches!(part.last(), Some(b'.') | Some(b' ')) {
            return true;
        }
        let stem = part.split(|b| *b == b'.').next().unwrap_or(part);
        let stem = stem.trim_ascii_end();
        if DEVICES.iter().any(|d| stem.eq_ignore_ascii_case(d)) {
            return true;
        }
        let Some((port, number)) = stem.split_at_checked(3) else {
            return false;
        };
        (port.eq_ignore_ascii_case(b"COM") || port.eq_ignore_ascii_case(b"LPT"))
            && (matches!(number, [d] if d.is_ascii_digit()) || SUPERSCRIPTS.contains(&number))
    })
}

/// The per-entry Windows refusal, [`is_windows_unrepresentable`] on
/// Windows only; `.`, the download root itself, is never refused.
fn windows_refuses_name(name: &[u8]) -> bool {
    cfg!(windows) && name != b"." && is_windows_unrepresentable(name)
}

/// Map one peer-chosen file-list name to a local path under `dest_root`.
/// Pure: no filesystem access. The name `.` alone is the root itself (the
/// first entry of a list sent from `src/`). Refuses empty names, absolute
/// names, `.` / `..` / empty components, NUL bytes, on Windows the names of
/// [`is_windows_path_escape`], and joined paths over [`PATH_MAX_BYTES`]. The returned path stays under `dest_root` by
/// construction; the no-symlink-component rule is enforced at creation
/// time (step 1's second rule).
pub fn tree_entry_local_path(
    dest_root: &std::path::Path,
    name: &[u8],
) -> Result<std::path::PathBuf, TreePathError> {
    if name.is_empty() {
        return Err(TreePathError::EmptyName);
    }
    if name[0] == b'/' {
        return Err(TreePathError::AbsoluteName);
    }
    if name.contains(&0u8) {
        return Err(TreePathError::NulByte);
    }
    if name == b"." {
        return Ok(dest_root.to_path_buf());
    }
    for part in name.split(|b| *b == b'/') {
        if part.is_empty() {
            return Err(TreePathError::EmptyComponent);
        }
        if part == b"." || part == b".." {
            return Err(TreePathError::DotComponent);
        }
    }
    if cfg!(windows) && is_windows_path_escape(name) {
        return Err(TreePathError::WindowsPathSyntax);
    }
    #[cfg(unix)]
    let joined = {
        use std::os::unix::ffi::OsStrExt;
        dest_root.join(std::ffi::OsStr::from_bytes(name))
    };
    #[cfg(not(unix))]
    let joined = match std::str::from_utf8(name) {
        Ok(text) => dest_root.join(text),
        Err(_) => return Err(TreePathError::NulByte),
    };
    if joined.as_os_str().len() > PATH_MAX_BYTES {
        return Err(TreePathError::TooLong);
    }
    Ok(joined)
}

/// Tree-list failure with its own type, so it never enters the driver's
/// retry classification (which inspects only `RealWireError`), exactly
/// like `SessionTableError` in `session_state.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeListError {
    /// The session decoded more entries than the caller's ceiling.
    TooManyEntries { limit: usize },
    /// The session received more segments than the caller's ceiling.
    TooManySegments { limit: usize },
}

impl fmt::Display for TreeListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeListError::TooManyEntries { limit } => {
                write!(f, "tree list exceeds the {limit} entry session limit")
            }
            TreeListError::TooManySegments { limit } => {
                write!(f, "tree list exceeds the {limit} segment session limit")
            }
        }
    }
}

impl std::error::Error for TreeListError {}

impl From<TreeListError> for AerorsyncError {
    fn from(err: TreeListError) -> Self {
        // Typed and final: it is not a RealWireError, so the retry
        // classification never sees it.
        match err {
            TreeListError::TooManyEntries { limit } => AerorsyncError::new(
                AerorsyncErrorKind::InvalidFrame,
                format!("tree list session limit exceeded: {limit} entries"),
            ),
            TreeListError::TooManySegments { limit } => AerorsyncError::new(
                AerorsyncErrorKind::InvalidFrame,
                format!("tree list segment limit exceeded: {limit} segments"),
            ),
        }
    }
}

impl<T: RawRemoteShellTransport> AerorsyncDriver<T> {
    /// Receive only the initial file list, up to its end-of-list marker,
    /// plus the id-name lists when the session is not incremental (C4:
    /// sent only when `-o`/`-g`/ACL are negotiated and `--numeric-ids`
    /// is not, which this driver's argv never carries). Never reads an
    /// ndx after the list: bytes already fetched past the end-of-list stay
    /// in `TreeListStart::state.buffered` for the B3.2 loop (C1).
    pub async fn receive_initial_tree_list(
        &mut self,
        limits: TreeListLimits,
        bridge: &mut dyn EventSink,
    ) -> Result<TreeListStart, AerorsyncError> {
        self.phase = AerorsyncSessionPhase::FileListReceiving;
        let inc_recurse = self.compat_flags & CF_INC_RECURSE != 0;
        let mut state = TreeListState::new(inc_recurse);
        let initial = self
            .receive_tree_segment_inner(None, limits, &mut state, bridge)
            .await?;
        let mut uid_names = IdNameList::default();
        let mut gid_names = IdNameList::default();
        if !inc_recurse {
            // C4 (Falena Q5, rsync 3.2.7): send_id_lists (uidlist.c:407-413)
            // sends the uid list iff preserve_uid || preserve_acls and the
            // gid list iff preserve_gid || preserve_acls, and it is called
            // only from flist.c:2513-2514 under numeric_ids <= 0 &&
            // !inc_recurse; this driver's argv never carries --numeric-ids.
            let want_uids =
                self.effective_metadata.preserve_owner || self.effective_metadata.preserve_acls;
            let want_gids =
                self.effective_metadata.preserve_group || self.effective_metadata.preserve_acls;
            let id0_names = self.compat_flags & CF_ID0_NAMES != 0;
            if want_uids {
                uid_names = self
                    .read_tree_id_list(&mut state, id0_names, "tree list uid id list", bridge)
                    .await?;
            }
            if want_gids {
                gid_names = self
                    .read_tree_id_list(&mut state, id0_names, "tree list gid id list", bridge)
                    .await?;
            }
            state
                .tables
                .record_id_names(&uid_names, &gid_names)
                .map_err(|e| {
                    AerorsyncError::new(
                        AerorsyncErrorKind::InvalidFrame,
                        format!("tree list id names: {e}"),
                    )
                })?;
        }
        self.phase = AerorsyncSessionPhase::FileListReceived;
        Ok(TreeListStart {
            initial,
            state,
            uid_names,
            gid_names,
        })
    }

    /// Decode one more segment, called by the B3.2 event loop right after
    /// it classified a segment marker (`ndx <= NDX_FLIST_OFFSET`).
    /// `marker_ndx` is the raw marker; the `dir_flist` index it carries is
    /// kept on the returned segment (C2).
    pub async fn receive_tree_segment(
        &mut self,
        marker_ndx: i32,
        state: &mut TreeListState,
        limits: TreeListLimits,
        bridge: &mut dyn EventSink,
    ) -> Result<DirSegment, AerorsyncError> {
        if marker_ndx > NDX_FLIST_OFFSET {
            return Err(AerorsyncError::invalid_frame(format!(
                "receive_tree_segment called with non-segment marker {marker_ndx}"
            )));
        }
        let dir_ndx = NDX_FLIST_OFFSET - marker_ndx;
        // Counted before anything is decoded or retained: a run of empty
        // segment markers carries no entry for the entry ceiling to see.
        state.total_segments += 1;
        if state.total_segments > limits.max_segments {
            return Err(TreeListError::TooManySegments {
                limit: limits.max_segments,
            }
            .into());
        }
        if !state.segment_dirs.insert(dir_ndx) {
            return Err(AerorsyncError::invalid_frame(format!(
                "tree list segment for directory {dir_ndx} announced twice"
            )));
        }
        self.receive_tree_segment_inner(Some(dir_ndx), limits, state, bridge)
            .await
    }

    /// Decode one segment (the initial list when `dir_ndx` is `None`)
    /// with one [`FileListStreamDecoder`], continuing the session codec
    /// state, resolving every entry against the session tables, and
    /// leaving the bytes past the end-of-list in `state.buffered`.
    async fn receive_tree_segment_inner(
        &mut self,
        dir_ndx: Option<i32>,
        limits: TreeListLimits,
        state: &mut TreeListState,
        bridge: &mut dyn EventSink,
    ) -> Result<DirSegment, AerorsyncError> {
        let opts = self.build_flist_options(self.negotiated_file_checksum_len()?);
        let ndx_start = state.next_ndx;
        // A4: the gap ndx_start - 1 is the numbering hole the parent
        // directory leaves; the sender reuses it as the segment directory's
        // item ndx (attributes only), so it is recorded, not skipped here.
        let gap_ndx = ndx_start - 1;
        let mut decoder = FileListStreamDecoder::new(
            opts,
            std::mem::take(&mut state.codec_state),
            limits.max_entries,
        )
        .with_max_entry_bytes(limits.max_entry_bytes);
        decoder.feed(&state.buffered);
        state.buffered.clear();
        let mut entries: Vec<TreeEntry> = Vec::new();
        let io_error = loop {
            self.check_cancel("receive_tree_list segment")?;
            match decoder.next_outcome() {
                Ok(Some(FileListDecodeOutcome::Entry(entry))) => {
                    let wire_ndx = state.next_ndx;
                    state.next_ndx += 1;
                    state.total_entries += 1;
                    if state.total_entries > limits.max_entries {
                        return Err(TreeListError::TooManyEntries {
                            limit: limits.max_entries,
                        }
                        .into());
                    }
                    // `.` names the download root itself: only a directory
                    // may be it, or a link or file would replace the root.
                    if entry.path == b"." && !is_directory_mode(entry.mode) {
                        return Err(AerorsyncError::invalid_frame(
                            "file-list entry . is not a directory",
                        ));
                    }
                    let resolved = state.tables.resolve_entry(&entry).map_err(|e| {
                        AerorsyncError::new(
                            AerorsyncErrorKind::InvalidFrame,
                            format!("tree list session tables: {e}"),
                        )
                    })?;
                    let device_or_special =
                        is_device_mode(entry.mode) || is_special_mode(entry.mode);
                    entries.push(TreeEntry {
                        ndx: wire_ndx,
                        wire_pos: (wire_ndx - ndx_start) as usize,
                        entry,
                        resolved,
                        device_or_special,
                    });
                }
                Ok(Some(FileListDecodeOutcome::EndOfList { io_error })) => break io_error,
                Ok(None) => {
                    // A `MSG_NO_SEND` may overtake the tail of this segment
                    // (io.c:679 flushes data only when no message is
                    // pending): accept it only for the awaited index and
                    // keep reading, the rest of the segment is still coming.
                    match self.next_tree_data_frame(bridge).await? {
                        TreeFrame::Data(payload) => decoder.feed(&payload),
                        TreeFrame::NoSend(n) => {
                            match state.awaiting_file_echo {
                                // One MSG_NO_SEND per segment read; a
                                // second one for the same index is a
                                // protocol violation.
                                Some(w) if u32::try_from(w) == Ok(n) && state.not_sent => {
                                    return Err(AerorsyncError::invalid_frame(format!(
                                        "duplicate MSG_NO_SEND for file index {n} in one segment read"
                                    )))
                                }
                                Some(w) if u32::try_from(w) == Ok(n) => state.not_sent = true,
                                _ => {
                                    return Err(AerorsyncError::invalid_frame(format!(
                                        "MSG_NO_SEND for file index {n} inside a segment with no such request outstanding"
                                    )))
                                }
                            }
                        }
                    }
                }
                Err(RealWireError::FileListTooManyEntries { limit }) => {
                    return Err(TreeListError::TooManyEntries { limit }.into());
                }
                Err(other) => {
                    return Err(map_realwire_error(other, "tree list segment"));
                }
            }
        };
        // C3: an end-of-list I/O error does not abort the tree; the flags
        // accumulate in the state and B3.2 decides how to present them.
        state.io_error |= io_error;
        let (codec_state, rest) = decoder.into_parts();
        state.codec_state = codec_state;
        // C1: bytes past the end-of-list (possibly the next ndx) stay in
        // the state; nothing is read past the segment here.
        state.buffered = rest;
        // NAS 3282 (Q-a): each segment is sorted on its own (a noinc
        // session is one single segment) and `ndx` becomes the SORTED ndx;
        // the wire position stays on `wire_pos`. The generator requests
        // items at the sorted ndx, not at the wire ndx.
        entries.sort_by(tree_entry_cmp);
        for (pos, e) in entries.iter_mut().enumerate() {
            e.ndx = ndx_start + pos as i32;
        }
        // Advance past the segment's entries plus the numbering gap.
        state.next_ndx += 1;
        Ok(DirSegment {
            ndx_start,
            dir_ndx,
            gap_ndx,
            entries,
        })
    }

    /// Read one trailing id-name list (uid or gid) of a non-incremental
    /// tree list, consuming from `state.buffered` first and pulling frames
    /// only when the list is incomplete.
    async fn read_tree_id_list(
        &mut self,
        state: &mut TreeListState,
        id0_names: bool,
        context: &'static str,
        bridge: &mut dyn EventSink,
    ) -> Result<IdNameList, AerorsyncError> {
        // Every wire record counts against the budget, a repeated id
        // included: a real list names each id once, and the session map
        // keeps at most MAX_SESSION_ID_NAMES of them, so a longer list is
        // refused before it grows instead of after it was all parsed.
        let mut decoder = IdListDecoder::new(id0_names, MAX_SESSION_ID_NAMES);
        loop {
            self.check_cancel("receive_tree_list id list")?;
            if !state.buffered.is_empty() {
                // Complete records are consumed once and leave the
                // buffer; a record cut by the frame end stays for the next
                // frame (the same incompleteness rule as the entry
                // decoder).
                let (consumed, done) = decoder
                    .feed(&state.buffered)
                    .map_err(|e| map_realwire_error(e, context))?;
                state.buffered.drain(..consumed);
                if done {
                    return Ok(decoder.into_list());
                }
            }
            match self.next_tree_data_frame(bridge).await? {
                TreeFrame::Data(payload) => state.buffered.extend_from_slice(&payload),
                // No request is outstanding while the id lists are read, so
                // a MSG_NO_SEND here is always a protocol violation.
                TreeFrame::NoSend(n) => {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "MSG_NO_SEND for file index {n} with no request outstanding"
                    )))
                }
            }
        }
    }
}

/// The local basis a file request was signed from: the descriptor it was
/// signed through (kept open, so a file replaced at the local path in the
/// meantime is still the one read), its signed length as the source's
/// length, its block size, the request's block count (`sum_head.count`,
/// which the sender echoes, `sender.c` `write_sum_head`) and the strong
/// sum of each block at its full wire length (`strong_len` bytes each, in
/// `strong`; the request carries them truncated to its s2length). Copy
/// tokens are read from it one block at a time and checked against the
/// full sum, so a file changed in place meanwhile is caught on the block
/// (`changed`) and never publishes bytes that were not signed; the disk
/// holds the basis and the incoming file, as in rsync. Keeping the full
/// sums costs `strong_len` bytes per block whatever the s2length sent
/// (16 MB for a million blocks of a 16-byte checksum), next to the
/// signature table the request already holds.
struct SignedBasis {
    source: Option<FileBaseline>,
    block_size: usize,
    count: i32,
    /// The block length the request's sum_head named, which the sender
    /// must echo with `count`.
    block_length: i32,
    strong: Vec<u8>,
    strong_len: usize,
    changed: bool,
}

/// A signed basis on its way into a request: the descriptor and block
/// size, the request's sum_head and blocks (strong sums truncated to the
/// head's s2length), and every block's full strong sum, `strong_len` bytes
/// each.
struct BasisSignature {
    source: FileBaseline,
    block_size: usize,
    head: crate::aerorsync::real_wire::SumHead,
    blocks: Vec<crate::aerorsync::real_wire::SumBlock>,
    strong: Vec<u8>,
    strong_len: usize,
}

/// rsync's `sum_sizes_sqroot` strong-sum length for a `len`-byte basis
/// signed in `blength`-byte blocks (generator.c:726-737, protocol 27 and
/// later): two bits more per doubling of the file, one less per doubling
/// of the block, so a false block match stays unlikely as files grow; never
/// below `SHORT_SUM_LENGTH` (2) nor above `SUM_LENGTH` (16). A redo signs
/// with the full `SUM_LENGTH` instead (generator.c:2159,
/// `csum_length = SUM_LENGTH`).
pub(crate) fn signature_s2length(len: u64, blength: u64) -> i32 {
    const BLOCKSUM_BIAS: i32 = 10;
    let mut b = BLOCKSUM_BIAS;
    let mut l = len;
    loop {
        l >>= 1;
        if l == 0 {
            break;
        }
        b += 2;
    }
    let mut c = blength;
    loop {
        c >>= 1;
        if c == 0 || b == 0 {
            break;
        }
        b -= 1;
    }
    ((b + 1 - 32 + 7) / 8).clamp(TREE_SHORT_SUM_LENGTH, TREE_SUM_LENGTH)
}

/// rsync's `SHORT_SUM_LENGTH` and `SUM_LENGTH` (rsync.h:713-714).
const TREE_SHORT_SUM_LENGTH: i32 = 2;
const TREE_SUM_LENGTH: i32 = 16;

/// A directory whose ACLs, xattrs, mode and mtime are applied after its
/// children, once the session has completed.
struct PendingDir {
    ndx: i32,
    path: PathBuf,
    mode: u32,
    mtime: i64,
    mtime_nsec: Option<i32>,
    /// What the entry asks for besides its mode and time.
    meta: DirMetadata,
    /// A final symlink is followed only at the download root `.`, the
    /// folder the user chose (see `serve_tree_dir`). Unix only: Windows
    /// keeps the handle it opened, and opens nothing again.
    #[cfg(unix)]
    follow: bool,
    /// The directory this download prepared, read on the handle that
    /// prepared it: the deferred pass applies the mode and time only to
    /// the object that still has this identity at the path.
    #[cfg(unix)]
    identity: LocalIdentity,
    /// Windows has no stable file id in `std`: the handle that prepared the
    /// directory is kept, opened without delete sharing, so nothing can
    /// rename or remove the directory until its time is set through it.
    #[cfg(not(unix))]
    handle: std::fs::File,
}

/// What identifies a local object between two looks at its path: on Unix
/// its device, its inode, its owner and, where the filesystem records one,
/// its birth time, read without following a final symlink; its canonical
/// path elsewhere, which Windows resolves through case, short names and
/// links the way the filesystem does. A directory created again at the
/// same path can get the inode number of the one removed: the birth time
/// tells them apart (APFS, ext4, xfs, btrfs and tmpfs record it), and the
/// owner tells apart one another user made. What is left, a filesystem
/// that records no birth time and reuses the inode for a directory the same
/// user made again in between, is taken for the prepared one; that user
/// could change it anyway, so nobody gains a right this way.
#[cfg(unix)]
type LocalIdentity = (u64, u64, u32, Option<std::time::SystemTime>);
#[cfg(not(unix))]
type LocalIdentity = PathBuf;

#[cfg(unix)]
fn identity_of(md: &std::fs::Metadata) -> LocalIdentity {
    use std::os::unix::fs::MetadataExt;
    (md.dev(), md.ino(), md.uid(), md.created().ok())
}

/// The identity of what `path` names now: `None` when nothing is there (a
/// missing name, or a parent that is not a directory), an error when the
/// question could not be answered, which is never taken for an absence.
async fn local_identity(path: &Path) -> std::io::Result<Option<LocalIdentity>> {
    #[cfg(test)]
    if identity_fault(path) {
        return Err(std::io::Error::other("injected identity read failure"));
    }
    #[cfg(unix)]
    let read = tokio::fs::symlink_metadata(path)
        .await
        .map(|md| identity_of(&md));
    #[cfg(not(unix))]
    let read = tokio::fs::canonicalize(path).await;
    match read {
        Ok(identity) => Ok(Some(identity)),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Test seam: the paths whose identity read fails, each after the number
/// of reads it still answers.
#[cfg(test)]
static IDENTITY_FAULTS: std::sync::Mutex<Vec<(PathBuf, usize)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn identity_fault(path: &Path) -> bool {
    let mut faults = IDENTITY_FAULTS.lock().unwrap_or_else(|e| e.into_inner());
    match faults.iter_mut().find(|(p, _)| p == path) {
        Some((_, 0)) => true,
        Some((_, answers)) => {
            *answers -= 1;
            false
        }
        None => false,
    }
}

#[cfg(test)]
pub(crate) fn fail_identity_reads_of(path: &Path, after: usize) {
    IDENTITY_FAULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((path.to_path_buf(), after));
}

/// The local objects this walk made or prepared, each with the ndx of the
/// entry that made it, and the directory entries that failed as aliases.
/// Two remote names can name one local object: `Report.txt` and
/// `report.txt` on a case-insensitive or casefolded destination, two
/// Unicode spellings of one name on a destination that normalizes names.
/// The destination decides which names fold together, per filesystem and
/// even per directory (ext4 casefold), so its own answer, the identity of
/// what the path names, is asked instead of a case rule guessed for it;
/// on a case-sensitive destination the two names are two objects and
/// both entries land.
#[derive(Default)]
struct TreeAliases {
    owners: std::collections::HashMap<LocalIdentity, i32>,
    /// Remote paths of the directory entries that failed as aliases, each
    /// with the entry it aliases. Looked up by the ancestors of a path, so
    /// a check costs the path's depth, not the number of failed entries.
    failed_dirs: std::collections::HashMap<Vec<u8>, i32>,
}

impl TreeAliases {
    /// `Some(of)` when `local`, the path of entry `ndx` (`remote` on the
    /// wire), names an object entry `of` already made or prepared, or lies
    /// inside a directory entry that failed as an alias of `of`. Asked
    /// before anything of the entry is opened or changed; a path whose
    /// identity cannot be read is an error, never taken for a new name.
    async fn alias_of(
        &self,
        ndx: i32,
        remote: &[u8],
        local: &Path,
    ) -> std::io::Result<Option<i32>> {
        for (at, _) in remote.iter().enumerate().filter(|&(_, &b)| b == b'/') {
            if let Some(&of) = self.failed_dirs.get(&remote[..at]) {
                return Ok(Some(of));
            }
        }
        Ok(local_identity(local)
            .await?
            .and_then(|identity| self.owners.get(&identity).copied())
            .filter(|&of| of != ndx))
    }

    fn record(&mut self, ndx: i32, identity: LocalIdentity) {
        self.owners.entry(identity).or_insert(ndx);
    }

    /// A directory entry failed as an alias: everything under its remote
    /// path would land in the other entry's directory, so it fails too.
    fn fail_dir(&mut self, remote: &[u8], of: i32) {
        self.failed_dirs.entry(remote.to_vec()).or_insert(of);
    }
}

/// The directory each directory entry of this walk prepared, by remote
/// path: its identity, or the failure its children inherit when the
/// entry left no directory to write into (`DirectoryReplaced` for a
/// replaced one, `LocalIo` otherwise). A file or a symlink is written only
/// into the directory its parent entry prepared, through a handle on it
/// ([`TreeParent`]); nothing below a failed directory entry is opened.
#[derive(Default)]
struct TreeParents {
    dirs: std::collections::HashMap<Vec<u8>, Result<LocalIdentity, EntryFailure>>,
}

impl TreeParents {
    fn prepared(&mut self, remote: &[u8], outcome: Result<&LocalIdentity, EntryFailure>) {
        self.dirs.insert(remote.to_vec(), outcome.cloned());
    }

    /// Record a directory entry's own result: its identity when it left a
    /// directory to write into, else the failure its children inherit.
    fn served(&mut self, remote: &[u8], result: &EntryResult, identity: Option<&LocalIdentity>) {
        let outcome = identity.ok_or(match result {
            EntryResult::Failed(EntryFailure::DirectoryReplaced) => EntryFailure::DirectoryReplaced,
            _ => EntryFailure::LocalIo,
        });
        self.prepared(remote, outcome);
    }

    /// The failure of a directory entry above `path` (the download root
    /// included), which every entry below it inherits without anything of
    /// it being opened: a local link a directory entry could not replace
    /// stays, and its children must neither go through it nor stop the
    /// walk as a symlink in their path would.
    fn failed_above(&self, path: &[u8]) -> Option<EntryFailure> {
        let root = std::iter::once(&b"."[..]).filter(|_| path != b".");
        let ancestors = path
            .iter()
            .enumerate()
            .filter(|&(_, &b)| b == b'/')
            .map(|(at, _)| &path[..at]);
        root.chain(ancestors).find_map(|dir| {
            self.dirs
                .get(dir)
                .and_then(|outcome| outcome.as_ref().err().copied())
        })
    }

    /// [`Self::failed_above`] for an entry of the walk: a name Windows
    /// refuses is never opened and keeps its own row.
    fn failed_above_entry(&self, path: &[u8]) -> Option<EntryFailure> {
        self.failed_above(path)
            .filter(|_| !windows_refuses_name(path))
    }
}

/// Names [`park_link_in`] tries for the directory a link is moved into.
const ASIDE_ATTEMPTS: u32 = 16;

/// The open flag that makes a directory descriptor good for `*at` calls
/// without the right to list it: `O_PATH` on Linux, `O_SEARCH` on Apple
/// systems and FreeBSD. Elsewhere none, and the directory is opened for
/// reading.
#[cfg(unix)]
const SEARCH_ONLY: libc::c_int = {
    #[cfg(target_os = "linux")]
    {
        libc::O_PATH
    }
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    {
        libc::O_SEARCH
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "freebsd")))]
    {
        0
    }
};

/// What a directory entry finds or makes at `name` in `dir`, the handle on
/// its verified parent (see [`tree_parent`]): the directory's metadata,
/// read on a descriptor opened through `dir`, and whether it was there
/// before. Every step goes through `dir`, so a parent replaced at its path
/// meanwhile never receives the new directory. A directory already there
/// is this entry; a symlink is replaced, never followed, as rsync does
/// (the remote turned a link into a directory), and kept if the directory
/// cannot take its place ([`park_link_in`]), or where the system has no
/// rename that refuses to replace ([`rename_no_replace`]); anything else (a regular
/// file) is left untouched, mode and dates included. `local` is the path,
/// for the test hooks and the messages.
fn make_tree_dir_in(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    local: &Path,
    warnings: &mut Vec<String>,
) -> Result<(std::fs::Metadata, bool), EntryFailure> {
    let _ = local;
    match dir.create_dir(name) {
        Ok(()) => seen_in(dir, name)
            .map(|seen| (seen, false))
            .map_err(|_| EntryFailure::LocalIo),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            match dir.symlink_metadata(name) {
                Ok(md) if md.is_dir() => seen_in(dir, name)
                    .map(|seen| (seen, true))
                    .map_err(|_| EntryFailure::LocalIo),
                Ok(md) if md.file_type().is_symlink() => {
                    // Moved aside, not removed, until the directory that
                    // replaces it exists: a failed mkdir puts the link back,
                    // so the entry fails without losing it.
                    let aside = match park_link_in(dir, name, local, &md, warnings) {
                        Parking::Parked(aside) => aside,
                        Parking::Left => return Err(EntryFailure::LocalIo),
                        Parking::Exposed => {
                            warnings.push(format!(
                                "{}: the local link is not replaced by the directory: the directory made next to it to hold it while the new one is made is not closed to other users (a file system with fixed modes?), so the link is left as it is",
                                local.display()
                            ));
                            return Err(EntryFailure::LocalIo);
                        }
                        Parking::Kept(aside) => {
                            warnings.push(format!(
                                "{}: something took the place of the local link while it was moved aside, and could not be put back without risking what may have taken its name; it is kept as {}",
                                local.display(),
                                local.with_file_name(&aside).join("link").display()
                            ));
                            return Err(EntryFailure::LocalIo);
                        }
                    };
                    #[cfg(all(test, unix))]
                    prepare_hook(local, PrepareStage::LinkAside);
                    #[cfg(all(test, unix))]
                    let forced = FAIL_LINK_MKDIR.with(|f| f.replace(false));
                    #[cfg(not(all(test, unix)))]
                    let forced = false;
                    if forced || dir.create_dir(name).is_err() {
                        if !restore_link_in(dir, name, &aside, local, warnings) {
                            warnings.push(format!(
                                "{}: the directory could not replace the local link, and the link could not be put back without risking what may have taken its name; it is kept as {}",
                                local.display(),
                                local.with_file_name(&aside.name).join("link").display()
                            ));
                        }
                        return Err(EntryFailure::LocalIo);
                    }
                    let parked = local.with_file_name(&aside.name);
                    match drop_parked_link(dir, &aside, local) {
                        ParkedDrop::Removed => {}
                        ParkedDrop::Kept => warnings.push(format!(
                            "{}: the directory replaced the local link, but the directory it was moved to was opened to other users, or what is in it changed meanwhile; it is kept as {}",
                            local.display(),
                            parked.join("link").display()
                        )),
                        ParkedDrop::LinkLeft => warnings.push(format!(
                            "{}: the directory replaced the local link, but the link could not be removed from the directory it was moved to; it is kept as {}",
                            local.display(),
                            parked.join("link").display()
                        )),
                        ParkedDrop::DirLeft => warnings.push(format!(
                            "{}: the directory replaced the local link and the link was removed, but the empty directory it was moved to could not be removed: {}",
                            local.display(),
                            parked.display()
                        )),
                    }
                    seen_in(dir, name)
                        .map(|seen| (seen, false))
                        .map_err(|_| EntryFailure::LocalIo)
                }
                Ok(_) => Err(EntryFailure::NotADirectoryLocally),
                Err(_) => Err(EntryFailure::LocalIo),
            }
        }
        Err(_) => Err(EntryFailure::LocalIo),
    }
}

/// The metadata of the directory at `name` in `dir`, read on a descriptor
/// opened through `dir` without following a link, as the preparation's own
/// open by path reads it, so the two identities compare. On Unix the
/// descriptor is checked against what `dir` names there (device and inode),
/// so a link resolved inside the handle is never taken for the directory.
fn seen_in(dir: &cap_std::fs::Dir, name: &std::ffi::OsStr) -> std::io::Result<std::fs::Metadata> {
    let not_a_dir = || std::io::Error::other("not a directory");
    let named = dir.symlink_metadata(name)?;
    if !named.is_dir() {
        return Err(not_a_dir());
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(
        &mut options,
        SEARCH_ONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    );
    #[cfg(windows)]
    {
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        cap_std::fs::OpenOptionsExt::access_mode(&mut options, FILE_READ_ATTRIBUTES);
        cap_std::fs::OpenOptionsExt::custom_flags(
            &mut options,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        );
    }
    let seen = dir.open_with(name, &options)?.into_std().metadata()?;
    if !seen.is_dir() {
        return Err(not_a_dir());
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        let named_at = (named.dev(), named.ino());
        if (
            std::os::unix::fs::MetadataExt::dev(&seen),
            std::os::unix::fs::MetadataExt::ino(&seen),
        ) != named_at
        {
            return Err(not_a_dir());
        }
    }
    Ok(seen)
}

/// A link moved aside by [`park_link_in`]: the directory made for it, held
/// open, that directory's name in the parent, and the link's identity as
/// read at its own name before the move. Inside the directory the link is
/// `link`.
struct ParkedLink {
    dir: cap_std::fs::Dir,
    name: std::ffi::OsString,
    #[cfg(unix)]
    id: (u64, u64),
}

/// What [`park_link_in`] did with the link at a directory entry's name.
enum Parking {
    /// Moved aside, and checked to be the link that was read there.
    Parked(ParkedLink),
    /// Nothing moved: what is at the name is where it was.
    Left,
    /// Nothing moved, because the directory made to hold the link is not
    /// closed to other users (a file system with fixed modes, or a mode
    /// another user's process changed): what is at the name is where it
    /// was, and the caller says why.
    Exposed,
    /// What was moved is not that link (something took its place between
    /// the read and the move) and could not be put back without replacing
    /// anything: it is kept, as `link` in the directory with this name.
    Kept(std::ffi::OsString),
}

/// Whether nobody but this process's user (and root) can change what is in
/// `held`: on Unix it is owned by this process's effective user and has no
/// group or other bits. No system removes a name only if it still names a
/// given object, so this is what makes a removal in it safe against other
/// users; this user, or root, can change it between a check and the
/// removal, and could remove what they put there anyway. Only the mode is
/// read: on Apple systems an access control entry the directory inherited
/// from its parent can still let another user add a name to it. Elsewhere
/// there is no parked link (see [`rename_no_replace`]).
fn only_its_owner_writes(held: &cap_std::fs::Dir) -> bool {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        held.dir_metadata().is_ok_and(|md| {
            md.uid() == rustix::process::geteuid().as_raw() && md.mode() & 0o077 == 0
        })
    }
    #[cfg(not(unix))]
    {
        let _ = held;
        false
    }
}

/// Whether `link` in the parked directory is still the link read at the
/// entry's name: a symlink, and on Unix the same device and inode.
fn is_the_parked_link(aside: &ParkedLink) -> bool {
    let Ok(md) = aside.dir.symlink_metadata("link") else {
        return false;
    };
    if !md.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        if (md.dev(), md.ino()) != aside.id {
            return false;
        }
    }
    true
}

/// Move the link at `name` in `dir` into a directory of its own, made for
/// it, and return it. Nothing is ever overwritten on the way:
/// - the directory is made with `mkdir`, mode 0700, which fails rather
///   than replace anything; a name taken is skipped for the next one, at
///   most [`ASIDE_ATTEMPTS`] times; one not owned by this process's user
///   with no group or other bits ([`only_its_owner_writes`]) is not used;
/// - it is then opened without following a link and held, so the move, the
///   put-back and the cleanup all go through that one handle;
/// - the link is moved to `link` inside it by [`rename_no_replace`], which
///   fails if `link` exists: a directory someone filled meanwhile is left as
///   it is, with what is in it, and the next name is tried.
///
/// What was moved is then checked against `read`, the link's metadata as
/// read at `name` before: a symlink with the same identity. Anything else
/// took its place between the read and the move, and is put back by
/// [`restore_link_in`], which never replaces; [`Parking::Kept`] when it
/// cannot be, so it is never removed with the parked link.
///
/// [`Parking::Exposed`] when the directory made for it is not closed to
/// other users. [`Parking::Left`] when no directory can be made, or the
/// link cannot be moved without replacing anything (always where the system has no such
/// rename, see [`rename_no_replace`]), or what was moved has been put back:
/// what is at `name` is then where it was. `local` is the entry's path, for
/// the test hooks.
fn park_link_in(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    local: &Path,
    read: &cap_std::fs::Metadata,
    warnings: &mut Vec<String>,
) -> Parking {
    let _ = (local, read);
    for n in 0..ASIDE_ATTEMPTS {
        let aside =
            std::ffi::OsString::from(format!(".aerorsync-aside-{}-{n}", std::process::id()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = cap_std::fs::DirBuilder::new();
        #[cfg(unix)]
        cap_std::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match dir.create_dir_with(&aside, &builder) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Parking::Left,
        }
        #[cfg(all(test, unix))]
        prepare_hook(local, PrepareStage::AsideMkdir);
        let held = match open_dir_nofollow_in(dir, &aside) {
            Ok(held) if only_its_owner_writes(&held) => held,
            Ok(_) => {
                drop_parking_dir(dir, &aside, local, warnings);
                return Parking::Exposed;
            }
            Err(_) => {
                drop_parking_dir(dir, &aside, local, warnings);
                return Parking::Left;
            }
        };
        #[cfg(all(test, unix))]
        prepare_hook(local, PrepareStage::AsideMade);
        match rename_no_replace(dir, name, &held, std::ffi::OsStr::new("link")) {
            Ok(()) => {
                let parked = ParkedLink {
                    dir: held,
                    name: aside,
                    #[cfg(unix)]
                    id: {
                        use cap_std::fs::MetadataExt as _;
                        (read.dev(), read.ino())
                    },
                };
                if is_the_parked_link(&parked) {
                    return Parking::Parked(parked);
                }
                if restore_link_in(dir, name, &parked, local, warnings) {
                    return Parking::Left;
                }
                return Parking::Kept(parked.name);
            }
            // `link` was made in it meanwhile: left there, never replaced.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Removed only if still empty: `rmdir` never takes content.
                drop_parking_dir(dir, &aside, local, warnings);
                return Parking::Left;
            }
        }
    }
    Parking::Left
}

/// The directory at `name` in `dir`, opened through `dir` without
/// following a link.
fn open_dir_nofollow_in(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
) -> std::io::Result<cap_std::fs::Dir> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_DIRECTORY | libc::O_NOFOLLOW);
    #[cfg(windows)]
    {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        cap_std::fs::OpenOptionsExt::custom_flags(
            &mut options,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        );
    }
    let file = dir.open_with(name, &options)?;
    if !file.metadata()?.is_dir() {
        return Err(std::io::Error::other("not a directory"));
    }
    Ok(cap_std::fs::Dir::from_std_file(file.into_std()))
}

/// Rename `from` in `from_dir` to `to` in `to_dir`, failing with
/// `AlreadyExists` rather than replace anything at `to`: `renameat2` with
/// `RENAME_NOREPLACE` on Linux and Android, `renameatx_np` with
/// `RENAME_EXCL` on Apple systems, both through rustix's safe wrapper.
/// Elsewhere there is no such rename and this always fails, so a link is
/// never moved by a rename that could replace something; such a link stays
/// where it is and its entry fails.
fn rename_no_replace(
    from_dir: &cap_std::fs::Dir,
    from: &std::ffi::OsStr,
    to_dir: &cap_std::fs::Dir,
    to: &std::ffi::OsStr,
) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        rustix::fs::renameat_with(
            from_dir,
            from,
            to_dir,
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(std::io::Error::from)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        let _ = (from_dir, from, to_dir, to);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no rename that refuses to replace on this system",
        ))
    }
}

/// Put what is parked back at `name`, only in a way that never replaces
/// what took the name meanwhile: [`rename_no_replace`] from the held
/// directory, which fails if the name is taken and moves any kind of
/// object, a directory included. The directory made for it is then removed
/// by name with `rmdir`, which takes only an empty directory
/// ([`drop_parking_dir`], which warns when it cannot). `false` when the
/// move cannot be done, for any reason: what is parked then stays there,
/// never put back by a check and a rename, which an object arriving
/// between the two would lose. `local` is the entry's path, for the
/// warning.
fn restore_link_in(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    aside: &ParkedLink,
    local: &Path,
    warnings: &mut Vec<String>,
) -> bool {
    #[cfg(all(test, unix))]
    if FAIL_LINK_RESTORE.with(|f| f.replace(false)) {
        return false;
    }
    if rename_no_replace(&aside.dir, std::ffi::OsStr::new("link"), dir, name).is_err() {
        return false;
    }
    drop_parking_dir(dir, &aside.name, local, warnings);
    true
}

/// Remove `aside`, a directory made in `dir` to hold a link, by name:
/// `rmdir` takes only an empty directory, so one filled meanwhile loses
/// nothing. `false` when it is still there.
fn remove_parking_dir(dir: &cap_std::fs::Dir, aside: &std::ffi::OsStr) -> bool {
    #[cfg(all(test, unix))]
    if FAIL_PARKED_DIR_REMOVE.with(|f| f.replace(false)) {
        return false;
    }
    dir.remove_dir(aside).is_ok()
}

/// [`remove_parking_dir`] where nothing else is left to report: a
/// directory that stays is one the user did not make, so a warning names
/// it instead of passing over it. `local` is the entry's path.
fn drop_parking_dir(
    dir: &cap_std::fs::Dir,
    aside: &std::ffi::OsStr,
    local: &Path,
    warnings: &mut Vec<String>,
) {
    if !remove_parking_dir(dir, aside) {
        warnings.push(format!(
            "{}: the directory made next to the local link to hold it could not be removed: {}",
            local.display(),
            local.with_file_name(aside).display()
        ));
    }
}

/// What [`drop_parked_link`] left behind, for the caller's warning.
enum ParkedDrop {
    /// The link and the directory made for it are gone.
    Removed,
    /// A check failed: nothing was removed.
    Kept,
    /// The checks passed but the link could not be removed: it is still
    /// in the directory made for it.
    LinkLeft,
    /// The link is gone, the empty directory made for it is not.
    DirLeft,
}

/// Remove a parked link, through the held directory, once it is checked to
/// be still the link that was moved there ([`is_the_parked_link`]) in a
/// directory only its owner can write ([`only_its_owner_writes`]), and
/// then the directory made for it, by name in its parent: `rmdir` removes
/// only an empty directory, so a directory put at that name meanwhile loses
/// nothing. `Kept`, with nothing removed, when either check fails: what is
/// parked is kept, and the caller says where. A removal that fails is
/// never taken for a clean one: `LinkLeft` or `DirLeft` says what is left,
/// and the caller warns about each. The check and the removal are two
/// steps, not one: what this process's user or root puts at
/// `link` between them is removed, which they could do themselves; no
/// other user can put anything there through the mode (see
/// [`only_its_owner_writes`] for the access control entries of Apple
/// systems). `local` is the entry's path, for the test hooks.
fn drop_parked_link(dir: &cap_std::fs::Dir, aside: &ParkedLink, local: &Path) -> ParkedDrop {
    let _ = local;
    if !only_its_owner_writes(&aside.dir) || !is_the_parked_link(aside) {
        return ParkedDrop::Kept;
    }
    #[cfg(all(test, unix))]
    prepare_hook(local, PrepareStage::ParkedChecked);
    #[cfg(all(test, unix))]
    let fail_link = FAIL_PARKED_LINK_REMOVE.with(|f| f.replace(false));
    #[cfg(not(all(test, unix)))]
    let fail_link = false;
    if fail_link || aside.dir.remove_file("link").is_err() {
        return ParkedDrop::LinkLeft;
    }
    if !remove_parking_dir(dir, &aside.name) {
        return ParkedDrop::DirLeft;
    }
    ParkedDrop::Removed
}

/// The remote path of the directory an entry sits in: `.` for an entry of
/// the download root.
fn tree_parent_remote(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(at) => &path[..at],
        None => b".",
    }
}

/// A handle on the directory a file or symlink entry is written into,
/// opened and checked against the identity its directory entry prepared
/// before anything of the entry is requested, read or written. The basis
/// read, the temporary, the publish and the cleanup all go through `dir`,
/// never through a path, so a directory put at the parent's path meanwhile
/// is never read or written: on Unix the handle holds the prepared
/// directory wherever it is moved; on Windows it is held without delete
/// sharing, so the directory cannot be renamed or removed while the entry
/// is written.
struct TreeParent {
    dir: std::sync::Arc<cap_std::fs::Dir>,
    path: PathBuf,
    follow: bool,
    identity: LocalIdentity,
}

impl TreeParent {
    /// Whether the parent's path still opens as the directory this handle
    /// holds: asked right before a file is published, so a file is never
    /// left in a directory its path no longer names.
    async fn still_at_path(&self) -> bool {
        let (path, follow) = (self.path.clone(), self.follow);
        // `LocalIdentity` is a path on Windows: taken by reference, cloned
        // once, without a `clone` call that is a copy on Unix.
        let identity = Some(&self.identity).cloned();
        tokio::task::spawn_blocking(move || {
            open_tree_parent(&path, follow).is_ok_and(|(_, now)| Some(now) == identity)
        })
        .await
        .unwrap_or(false)
    }
}

/// Open the directory at `path` for [`TreeParent`] with its identity, read
/// as the preparation recorded it: through the handle on Unix (opened with
/// [`open_tree_dir`], never through a final symlink unless `follow`), as
/// its canonical path elsewhere, read while the handle holds it. Windows:
/// `cap-std` opens the directory without delete sharing.
fn open_tree_parent(
    path: &Path,
    follow: bool,
) -> std::io::Result<(cap_std::fs::Dir, LocalIdentity)> {
    // Search-only where the system has it ([`SEARCH_ONLY`]): a child is
    // written with the directory's write and search bits, as by path, so a
    // drop directory its owner cannot list (0733) still takes it. Every
    // call made through it is an `*at` call on the descriptor.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = SEARCH_ONLY | libc::O_DIRECTORY;
        if !follow {
            flags |= libc::O_NOFOLLOW;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)?;
        let identity = identity_of(&file.metadata()?);
        Ok((cap_std::fs::Dir::from_std_file(file), identity))
    }
    #[cfg(not(unix))]
    {
        let _ = follow;
        let dir = cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        let identity = std::fs::canonicalize(path)?;
        Ok((dir, identity))
    }
}

/// The directory the file or symlink at remote `path` is written into,
/// checked before anything of the entry is requested, read or written:
/// `Err(DirectoryReplaced)` when the parent's path no longer opens as the
/// directory its entry prepared, the failure a directory entry above it
/// left ([`TreeParents::failed_above`]), `Err(LocalIo)` when the directory
/// cannot be opened. A directory the list does not name (no
/// entry for it, as for a download root sent without `.`) is taken as it
/// is found at its first child and held to that for the rest of the walk.
/// A symlink among the path's parents is a stream error, as before
/// ([`ensure_no_symlink_parents`]).
async fn tree_parent(
    dest_root: &Path,
    path: &[u8],
    parents: &mut TreeParents,
) -> Result<Result<TreeParent, EntryFailure>, AerorsyncError> {
    if let Some(failure) = parents.failed_above(path) {
        return Ok(Err(failure));
    }
    let local = tree_entry_local_path(dest_root, path)?;
    ensure_no_symlink_parents(dest_root, &local).await?;
    let Some(at) = local.parent().map(Path::to_path_buf) else {
        return Ok(Err(EntryFailure::LocalIo));
    };
    let remote = tree_parent_remote(path);
    let expected = parents
        .dirs
        .get(remote)
        .and_then(|outcome| outcome.as_ref().ok())
        .cloned();
    let follow = at == dest_root;
    let open_at = at.clone();
    let opened = tokio::task::spawn_blocking(move || open_tree_parent(&open_at, follow))
        .await
        .map_err(|e| AerorsyncError::invalid_frame(format!("parent directory open: {e}")))?;
    Ok(match (opened, expected) {
        (Ok((dir, identity)), Some(prepared)) if identity == prepared => Ok(TreeParent {
            dir: std::sync::Arc::new(dir),
            path: at,
            follow,
            identity,
        }),
        (_, Some(_)) => Err(EntryFailure::DirectoryReplaced),
        (Ok((dir, identity)), None) => {
            parents.prepared(remote, Ok(&identity));
            Ok(TreeParent {
                dir: std::sync::Arc::new(dir),
                path: at,
                follow,
                identity,
            })
        }
        (Err(_), None) => Err(EntryFailure::LocalIo),
    })
}

/// A local I/O failure that stops the walk: the destination is left as
/// far as it got (see [`AerorsyncDriver::drive_download_tree`]).
fn tree_local_error(what: &str, path: &Path, e: impl std::fmt::Display) -> AerorsyncError {
    AerorsyncError::new(
        crate::aerorsync::types::AerorsyncErrorKind::Internal,
        format!("{what} {}: {e}", path.display()),
    )
}

/// A directory this walk gave its owner's rwx bits so its children can
/// be written, with the mode it gets if the walk ends before the deferred
/// pass sets its own: the mode it had, for a directory that was there
/// before this download; the entry's mode, for one this download made
/// (the mode it would have had, without the time, which only the deferred
/// pass sets).
#[cfg(unix)]
struct WidenedDir {
    path: PathBuf,
    follow: bool,
    identity: LocalIdentity,
    mode: u32,
    /// The mode this walk set. A directory found with any other mode when
    /// it is restored was changed since by someone else (another session,
    /// a user's chmod) and is left as it is.
    wide: u32,
}

/// The directories this walk widened. An entry is added right after its
/// directory's mode is first changed, with the mode read back, inside the
/// blocking task that changes it, and the guard travels with the task's result, into the
/// walk, then into the deferred pass, which releases each directory only
/// once its final mode is set. Whatever drops it with entries left (an
/// error return, a cancel that drops the walk's future, a dropped task
/// result nobody waited for) gives each of those directories the mode
/// recorded for it, deepest first, through a handle on it and only if the
/// path still names that directory and the directory still has the mode
/// this walk set: an object put in its place is never changed, and nor is
/// a mode someone else set since (another session on the same tree, a
/// user's chmod). That check is a best effort, not a lock (downloads into
/// overlapping destinations are the caller's to serialize, see
/// `drive_download_tree`): a mode set to
/// the very value this walk set, or set between the check and the
/// restore, is not told apart. A directory moved away meanwhile keeps the mode the walk gave
/// it, which adds only its owner's rwx bits (see [`prepare_tree_dir`]):
/// finding it needs a descriptor kept open for every widened directory,
/// and a tree of read-only directories (a Go module cache, 0555 throughout)
/// would run out of descriptors (`RLIMIT_NOFILE`, 1024 by default on Linux,
/// 256 on macOS) and fail its own entries. The bits it keeps are its
/// owner's, who can set them anyway: nobody else gains access. (Windows
/// keeps one handle per prepared directory instead: its handle table is
/// not bounded by a small per-process soft limit.)
///
/// Keyed by identity, so the deferred pass releases a directory in
/// constant time; one identity is recorded once, with the mode it had
/// before this walk first widened it.
#[derive(Default)]
struct WidenedDirs {
    #[cfg(unix)]
    dirs: std::collections::HashMap<LocalIdentity, WidenedDir>,
}

impl WidenedDirs {
    /// Record a directory before its mode is first changed.
    #[cfg(unix)]
    fn arm(&mut self, dir: WidenedDir) {
        self.dirs.entry(dir.identity).or_insert(dir);
    }

    /// Take over `other`'s directories, which it then no longer restores.
    fn absorb(&mut self, mut other: WidenedDirs) {
        #[cfg(unix)]
        for (identity, dir) in other.dirs.drain() {
            self.dirs.entry(identity).or_insert(dir);
        }
        #[cfg(not(unix))]
        let _ = &mut other;
    }

    /// The deferred pass set this directory's final mode.
    #[cfg(unix)]
    fn release(&mut self, identity: &LocalIdentity) {
        self.dirs.remove(identity);
    }

    /// The final pass changed this directory's mode to `mode`, read through
    /// its verified handle and attributed to its own change, and then
    /// failed: that mode is this walk's own, so the restore still runs.
    #[cfg(unix)]
    fn rewiden(&mut self, identity: &LocalIdentity, mode: u32) {
        if let Some(dir) = self.dirs.get_mut(identity) {
            dir.wide = mode;
        }
    }

    /// Restore this directory now, as the drop would, and forget it: the
    /// final pass could not set it, and its parent, set next, may take
    /// away the search bit the restore needs to reach it.
    #[cfg(unix)]
    fn restore(&mut self, identity: &LocalIdentity) {
        if let Some(dir) = self.dirs.remove(identity) {
            dir.restore();
        }
    }
}

#[cfg(unix)]
impl WidenedDir {
    /// Give the directory the mode recorded for it, through a handle on it,
    /// only if the path still names it and it still has the mode this walk
    /// set (see [`WidenedDirs`]). Nothing is set when that is the mode
    /// recorded: a chmod by an owner outside the directory's group clears
    /// its setgid bit even when the mode asked is the one it has.
    fn restore(&self) {
        use std::os::unix::fs::PermissionsExt;
        if self.mode == self.wide {
            return;
        }
        let Ok(file) = open_tree_dir(&self.path, self.follow) else {
            return;
        };
        if file.metadata().is_ok_and(|md| {
            identity_of(&md) == self.identity && md.permissions().mode() & 0o7777 == self.wide
        }) {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(chmod_mode(self.mode)));
        }
    }
}

impl Drop for WidenedDirs {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let mut dirs: Vec<&WidenedDir> = self.dirs.values().collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.path.components().count()));
            // Synchronous on purpose: a cancel drops the future, and
            // nothing async runs after that.
            for dir in dirs {
                dir.restore();
            }
        }
    }
}

/// Whether a mode read back after a mode change is that change's own: the
/// mode asked, or the mode asked without the setgid bit, which the kernel
/// clears on a chmod (or an access ACL write) by an owner outside the
/// directory's group. Anything else was set by someone else in between,
/// and is never taken for this walk's, so the restore never undoes it.
#[cfg(unix)]
fn set_by_this_walk(read: u32, asked: u32) -> bool {
    read == asked || read == asked & !0o2000
}

#[cfg(all(test, unix))]
thread_local! {
    /// Test seam: the mode sets on this thread lose the setgid bit, as a
    /// chmod by an owner outside the directory's group does.
    pub(crate) static CLEARS_SETGID: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: the next mkdir that replaces a local link fails, with
    /// nothing taking the link's name.
    pub(crate) static FAIL_LINK_MKDIR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: the next move that would put a parked link back fails.
    pub(crate) static FAIL_LINK_RESTORE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: the next removal of a checked parked link fails.
    pub(crate) static FAIL_PARKED_LINK_REMOVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: the next removal of a parking directory fails.
    pub(crate) static FAIL_PARKED_DIR_REMOVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: the next read-back of a widened directory's mode fails.
    pub(crate) static FAIL_WIDEN_READBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: [`chmod_keeps_setgid`] predicts the bit kept while
    /// [`CLEARS_SETGID`] still clears it, as a prediction the system
    /// proves wrong.
    pub(crate) static PREDICTS_SETGID_KEPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The mode a chmod of the tree download leaves for `mode`; in tests
/// [`CLEARS_SETGID`] makes it the kernel's choice for an owner outside the
/// group.
#[cfg(unix)]
fn chmod_mode(mode: u32) -> u32 {
    #[cfg(test)]
    if CLEARS_SETGID.with(|c| c.get()) {
        return mode & !0o2000;
    }
    mode
}

/// Test seam: a hook run at a stage of `prepare_tree_dir` for one path.
#[cfg(all(test, unix))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PrepareStage {
    /// Before the directory is first opened.
    BeforeOpen,
    /// After its owner's rwx bits are set, before the result is returned.
    AfterWiden,
    /// In the final pass, before the directory is opened and set.
    BeforeFinalize,
    /// In the final pass, right before the final mode is set.
    BeforeFinalMode,
    /// In the final pass, after setting the directory failed.
    FinalizeFailed,
    /// A link at a directory entry's path moved aside, before the mkdir
    /// that replaces it.
    LinkAside,
    /// The directory a link is moved into made, before it is opened and
    /// checked to be closed to other users.
    AsideMkdir,
    /// The directory a link is moved into made and held, before the link
    /// is moved.
    AsideMade,
    /// A parked link checked, right before it is removed.
    ParkedChecked,
}

#[cfg(all(test, unix))]
thread_local! {
    /// Test seam: the next final-pass mode set on this thread fails.
    pub(crate) static FAIL_FINAL_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: the next time set of a directory whose metadata stopped
    /// or was refused fails.
    pub(crate) static FAIL_DIR_TIME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, unix))]
type PrepareHook = Box<dyn FnMut(PrepareStage) + Send>;

#[cfg(all(test, unix))]
static PREPARE_HOOKS: std::sync::Mutex<Vec<(PathBuf, PrepareHook)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(all(test, unix))]
pub(crate) fn on_prepare(path: &Path, hook: impl FnMut(PrepareStage) + Send + 'static) {
    PREPARE_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((path.to_path_buf(), Box::new(hook)));
}

#[cfg(all(test, unix))]
fn prepare_hook(path: &Path, stage: PrepareStage) {
    // Taken out while it runs, so a hook can block without holding the
    // lock other tests take.
    let hook = {
        let mut hooks = PREPARE_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
        hooks
            .iter()
            .position(|(p, _)| p == path)
            .map(|i| hooks.remove(i))
    };
    if let Some((p, mut hook)) = hook {
        hook(stage);
        PREPARE_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((p, hook));
    }
}

/// Open a reference to the directory at `path` that its mode does not
/// gate, so a directory its owner cannot read is still reached through a
/// handle before anything of it changes. Linux: `O_PATH`. Elsewhere a
/// plain open ([`open_tree_dir`]): a directory its owner cannot read
/// fails it, and the entry fails without anything being changed.
#[cfg(unix)]
fn open_tree_dir_ref(path: &Path, follow: bool) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_PATH | libc::O_DIRECTORY;
        if !follow {
            flags |= libc::O_NOFOLLOW;
        }
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        open_tree_dir(path, follow)
    }
}

/// The procfs name of an open descriptor: a path call on it reaches the
/// object the descriptor holds, whatever the directory's name names now.
#[cfg(target_os = "linux")]
fn by_fd(file: &std::fs::File) -> PathBuf {
    use std::os::unix::io::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Whether a chmod of the directory `md` describes, made by this process,
/// keeps its setgid bit. The kernel clears it (Linux `setattr_copy`, the
/// BSDs alike) when the caller is not privileged and the directory's group
/// is neither its effective group nor one of its supplementary groups.
/// Root counts as privileged; a process with only `CAP_FSETID` does not,
/// so its directory is left alone rather than changed. A list of groups
/// that cannot be read counts as not a member. In tests [`CLEARS_SETGID`]
/// makes every chmod lose it.
#[cfg(unix)]
fn chmod_keeps_setgid(md: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    if md.mode() & 0o2000 == 0 {
        return true;
    }
    #[cfg(test)]
    if CLEARS_SETGID.with(|c| c.get()) {
        return PREDICTS_SETGID_KEPT.with(|c| c.get());
    }
    if rustix::process::geteuid().is_root() {
        return true;
    }
    let gid = md.gid();
    rustix::process::getegid().as_raw() == gid
        || rustix::process::getgroups()
            .is_ok_and(|groups| groups.iter().any(|group| group.as_raw() == gid))
}

/// Set the mode of the directory `reference` holds.
#[cfg(unix)]
fn set_mode_by_ref(reference: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = std::fs::Permissions::from_mode(chmod_mode(mode));
    // An `O_PATH` descriptor takes no `fchmod`; its procfs name does.
    #[cfg(target_os = "linux")]
    {
        std::fs::set_permissions(by_fd(reference), permissions)
    }
    #[cfg(not(target_os = "linux"))]
    {
        reference.set_permissions(permissions)
    }
}

/// Open the directory at `path` to read or set its metadata through the
/// handle, never through a final symlink unless `follow` (the download
/// root). Unix: `O_DIRECTORY | O_NOFOLLOW`, so a link or a file at the
/// path fails the open. Windows: attribute access only, without delete
/// sharing, `FILE_FLAG_BACKUP_SEMANTICS` (needed to open a directory) and
/// `FILE_FLAG_OPEN_REPARSE_POINT` (the reparse point itself, not where it
/// points); the Win32 values stay local because this module is also built
/// as the standalone crate, without the application's Windows bindings.
fn open_tree_dir(path: &Path, follow: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_DIRECTORY;
        if !follow {
            flags |= libc::O_NOFOLLOW;
        }
        options.read(true).custom_flags(flags);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
        if !follow {
            flags |= FILE_FLAG_OPEN_REPARSE_POINT;
        }
        options
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(flags);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = follow;
        options.read(true);
    }
    options.open(path)
}

/// The ACLs and xattrs one directory entry asks for, as the options and
/// the session allow them.
struct DirMetadata {
    access_acl: Option<crate::aerorsync::real_wire::RsyncAcl>,
    default_acl: Option<crate::aerorsync::real_wire::RsyncAcl>,
    xattrs: Option<Vec<XattrPair>>,
    fail_on_metadata_loss: bool,
}

/// What preparing one directory entry left.
struct PreparedDir {
    result: EntryResult,
    pending: Option<PendingDir>,
    identity: Option<LocalIdentity>,
    /// Armed: dropped with the result, it restores the directory.
    widened: WidenedDirs,
    /// Why the preparation failed, when the row alone does not say.
    warning: Option<String>,
}

impl PreparedDir {
    /// A failed preparation; `widened` restores at once what it changed.
    fn failed(failure: EntryFailure) -> Self {
        Self {
            result: EntryResult::Failed(failure),
            pending: None,
            identity: None,
            warning: None,
            widened: WidenedDirs::default(),
        }
    }
}

/// The directory at `local` exists, made or found by `serve_tree_dir`,
/// which saw it as `seen`: open a handle on it, check that it is still the
/// directory `serve_tree_dir` saw, give it the owner's rwx bits so its
/// children can be written, and queue its ACLs, xattrs, mode and time for
/// the deferred pass ([`finalize_dir`]), which runs once the session has
/// completed. Nothing but the owner's bits changes before then, and those
/// are given back if the walk ends first, so a download that fails leaves
/// an existing directory's ACLs and xattrs as they were. rsync sets a
/// directory's ACLs and xattrs when it makes it (`set_file_attrs`) and its
/// mode and time in `touch_up_dirs` (generator.c); here the files of a
/// session that preserves ACLs carry their own access ACL, so they do not
/// need the default ACL in place while they land. Every change goes
/// through a handle opened before the first one, so an object put at the
/// path in between is never changed.
/// `existed`: the directory was there before this download, so a widening
/// is undone to its own mode if the walk ends before the deferred pass; a
/// directory this download made gets the entry's mode instead.
#[allow(clippy::too_many_arguments)]
fn prepare_tree_dir(
    local: PathBuf,
    follow: bool,
    existed: bool,
    seen: std::fs::Metadata,
    ndx: i32,
    mode: u32,
    mtime: i64,
    mtime_nsec: Option<i32>,
    meta: DirMetadata,
) -> PreparedDir {
    // Armed with the first change: whatever drops it unreleased restores
    // the directory (see `WidenedDirs`).
    let mut widened = WidenedDirs::default();
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        #[cfg(all(test, unix))]
        prepare_hook(&local, PrepareStage::BeforeOpen);
        let Ok(reference) = open_tree_dir_ref(&local, follow) else {
            return PreparedDir::failed(EntryFailure::LocalIo);
        };
        let before = match reference.metadata() {
            Ok(md) if md.is_dir() => md,
            _ => return PreparedDir::failed(EntryFailure::LocalIo),
        };
        let identity = identity_of(&before);
        // Another directory put at the path since `serve_tree_dir` looked
        // is not this entry's: nothing of it is changed.
        if identity != identity_of(&seen) {
            return PreparedDir::failed(EntryFailure::DirectoryReplaced);
        }
        let original = before.mode() & 0o7777;
        // Only the owner's rwx bits are added. An existing directory keeps
        // its own group and other bits; one this download made keeps only
        // those both its mkdir (the umask) and the peer's mode grant. The
        // peer's mode itself waits for the final pass, so a walk that ends
        // early, or a directory moved away meanwhile (which is not
        // restored), is never left wider than that plus its owner's rwx,
        // except a made directory whose narrowing would clear its setgid
        // bit (below), left as its mkdir made it if moved away.
        // The setuid, setgid and sticky bits are the directory's own (a
        // sticky shared directory, a setgid one inherited from its parent)
        // and are kept; the peer's are never applied.
        let special = original & 0o7000;
        let wide = if existed {
            original | 0o0700
        } else {
            special | (original & mode & 0o0777) | 0o0700
        };
        let restore = if existed {
            original
        } else {
            special | (mode & 0o0777)
        };
        // Unix only, masked to the rwx bits: the mode comes from the
        // peer's file list, so setuid/setgid/sticky are attacker-supplied,
        // the same rule as the single-file writer (streaming_writer.rs).
        // A failed set leaves the mode as it was: nothing to restore. A
        // set that would change nothing is not made: a chmod by an owner
        // outside the directory's group clears its setgid bit even when
        // the mode asked is the one it has.
        let changed = wide != original;
        // A chmod that would take the directory's setgid bit away is not
        // made: the children written next would no longer take its group,
        // and the bit could not be given back by this user either. Needed
        // for the owner's rwx bits, the entry fails and none of its
        // children is written; needed only to narrow a directory this
        // download made, it is left as its mkdir made it until the final
        // pass, or, if the walk ends early, given the entry's mode then.
        // So every chmod made while children are written keeps the bit.
        let keeps_setgid = !changed || chmod_keeps_setgid(&before);
        if !keeps_setgid && original & 0o0700 != 0o0700 {
            return PreparedDir {
                warning: Some(format!(
                    "{}: its children are not written: the owner's rwx bits it lacks would be set by a chmod that takes its setgid bit away (its group is not one of this process's), so they would no longer take its group",
                    local.display()
                )),
                ..PreparedDir::failed(EntryFailure::LocalIo)
            };
        }
        let changed = changed && keeps_setgid;
        // The directory is there and checked: its children are still
        // written into it, as they were before the widening existed (a
        // group-writable directory of another owner takes them).
        if changed && set_mode_by_ref(&reference, wide).is_err() {
            return PreparedDir {
                widened,
                identity: Some(identity),
                ..PreparedDir::failed(EntryFailure::LocalIo)
            };
        }
        // The mode as it reads back, taken only when it is this set's own
        // (`set_by_this_walk`): one someone else set in between is neither
        // armed for the restore, so it is never undone, nor checked for a
        // setgid bit this set took away.
        let now = if changed {
            #[cfg(all(test, unix))]
            let read = if FAIL_WIDEN_READBACK.with(|f| f.replace(false)) {
                Err(std::io::Error::other("read-back failed (test seam)"))
            } else {
                reference.metadata()
            };
            #[cfg(not(all(test, unix)))]
            let read = reference.metadata();
            match read {
                Ok(md) => Some(std::os::unix::fs::PermissionsExt::mode(&md.permissions()) & 0o7777)
                    .filter(|&read| set_by_this_walk(read, wide)),
                // The set succeeded and cannot be read back: undone now,
                // with the mode it asked (only if the directory, reopened
                // and checked, still has it), and the entry fails with no
                // identity, so none of its children is written into a
                // directory whose mode is not known. Now and not at the
                // walk's end: a parent set meanwhile without its search
                // bit would keep the walk's guard from reaching it.
                Err(_) => {
                    WidenedDir {
                        path: local.clone(),
                        follow,
                        identity,
                        mode: restore,
                        wide,
                    }
                    .restore();
                    return PreparedDir {
                        widened,
                        ..PreparedDir::failed(EntryFailure::LocalIo)
                    };
                }
            }
        } else {
            Some(original)
        };
        // The setgid bit lost anyway (the prediction above wrong: more
        // groups than the server takes, a squashed root, a namespace's
        // unmapped group): the children would take another group, so the
        // entry fails with no identity, none of its children is written,
        // and the widening is undone now, as for a read-back that fails.
        if let Some(read) = now.filter(|&read| wide & !read & 0o2000 != 0) {
            WidenedDir {
                path: local.clone(),
                follow,
                identity,
                mode: restore,
                wide: read,
            }
            .restore();
            return PreparedDir {
                warning: Some(format!(
                    "{}: its children are not written: the chmod that gave its owner rwx took its setgid bit away, so they would no longer take its group",
                    local.display()
                )),
                widened,
                ..PreparedDir::failed(EntryFailure::LocalIo)
            };
        }
        // Armed against the mode the directory has now, this set's or, when
        // it was not changed, the one found: a directory this download made
        // and left as its mkdir made it (wider than the entry's mode, its
        // setgid kept) still gets the entry's mode if the walk ends early.
        if let Some(now) = now.filter(|&now| now != restore) {
            widened.arm(WidenedDir {
                path: local.clone(),
                follow,
                identity,
                mode: restore,
                wide: now,
            });
        }
        #[cfg(all(test, unix))]
        prepare_hook(&local, PrepareStage::AfterWiden);
        identity
    };
    #[cfg(not(unix))]
    let handle = {
        let _ = (existed, &mut widened);
        let Ok(file) = open_tree_dir(&local, follow) else {
            return PreparedDir::failed(EntryFailure::LocalIo);
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            let real_dir = file.metadata().is_ok_and(|md| {
                md.is_dir() && (follow || md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
            });
            if !real_dir {
                return PreparedDir::failed(EntryFailure::LocalIo);
            }
        }
        // The directory `serve_tree_dir` saw: `std` gives no file id here,
        // so the creation time stands in for it. It narrows the window
        // between that look and this open, no more: NTFS tunneling can give
        // a name made again within 15 seconds its old creation time. From
        // here on the handle, opened without FILE_SHARE_DELETE, keeps the
        // directory at its path.
        let created = file.metadata().ok().and_then(|md| md.created().ok());
        if created != seen.created().ok() {
            return PreparedDir::failed(EntryFailure::DirectoryReplaced);
        }
        file
    };
    #[cfg(unix)]
    let alias_identity = Some(identity);
    // The alias check needs this directory's identity: one that cannot be
    // read fails the entry rather than leave it unchecked.
    #[cfg(not(unix))]
    let alias_identity = match std::fs::canonicalize(&local) {
        Ok(path) => Some(path),
        Err(_) => return PreparedDir::failed(EntryFailure::LocalIo),
    };
    PreparedDir {
        result: EntryResult::Committed,
        pending: Some(PendingDir {
            ndx,
            path: local,
            mode,
            mtime,
            mtime_nsec,
            meta,
            #[cfg(unix)]
            follow,
            #[cfg(unix)]
            identity,
            #[cfg(not(unix))]
            handle,
        }),
        identity: alias_identity,
        widened,
        warning: None,
    }
}

/// Options for [`AerorsyncDriver::drive_download_tree`]: the list limits
/// plus the metadata policies, mirroring the single-file defaults.
#[derive(Debug, Clone, Copy, Default)]
pub struct TreeDownloadOptions {
    pub limits: TreeListLimits,
    pub preserve_acls: bool,
    pub preserve_xattrs: bool,
    pub fail_on_metadata_loss: bool,
}

/// The outcome of [`AerorsyncDriver::drive_download_tree`]: one result per
/// file-list entry, in ndx order, the sender's summary (mandatory: a
/// download without stats is a stream error), and the accumulated
/// end-of-list I/O error flags of the tree.
#[derive(Debug)]
pub struct TreeDownloadOutcome {
    pub results: Vec<(i32, EntryResult)>,
    pub summary: crate::aerorsync::real_wire::SummaryFrame,
    pub io_error: i32,
    /// Metadata the destination could not take and the options allowed to
    /// lose (`fail_on_metadata_loss` off), one line each, as the
    /// single-file transport returns them in its `TransferReport`.
    pub warnings: Vec<String>,
    /// Set when the remote rsync did not end well, or never said how it
    /// ended (`TransportErrorClass::NoExitStatus`). The latter is also what a
    /// good end looks like on a login with a key file: libssh2 does not tell
    /// a status 0 from none. It has one exit status for the whole tree: this does not say
    /// which entries it is about, `results` says what arrived.
    pub remote_end: Option<AerorsyncError>,
}

/// iflags of a file item request, from the p9-dl-inc capture (0xa000 =
/// `ITEM_TRANSFER | ITEM_IS_NEW`); the capture is the source, not a
/// hand-written constant.
const TREE_ITEM_IFLAGS: u16 = 0xa000;
/// iflags of a directory item request (the segment gap `ndx_start - 1`,
/// Q4): `ITEM_IS_NEW | ITEM_LOCAL_CHANGE`, no `ITEM_TRANSFER`, attrs only.
/// In a noinc session every directory entry is requested the same way at
/// its own sorted ndx (NAS 3282, Q-c).
const TREE_DIR_ITEM_IFLAGS: u16 = 0x6000;
/// Phase NDX_DONE markers sent BEFORE waiting for the echoes and the stats
/// (generator.c:2366, :2370, :2392/:2394). The 5th phase marker
/// (generator.c:2420) goes out after the SummaryFrame as our ACK, which
/// the trailing NDX_DONE answers: S dir_flist dones (one per passage to
/// the next list, including the exit from the initial list; none after the
/// last one, NAS 3282) + 4 here + 1 ACK = S + 5 in total.
const TREE_PHASE_NDX_DONE_COUNT: usize = 4;
/// Extra NDX_DONE echoes the sender owes on top of the dir_flist dones
/// (sender.c:234-258): S + 3 in download, then stats, then one final one.
const TREE_SENDER_ECHO_EXTRA: i32 = 3;

/// `NDX_DEL_STATS` reaches a receiver only as the sender's echo of the
/// statistics the receiver's own generator wrote (`rsync.c:337-340`,
/// `am_sender && am_server`; written at `generator.c:2374` and `:2419`).
/// This receiver never writes them, so an echo is a protocol error; its
/// payload is not read and the stream cannot be followed past it.
fn del_stats_unexpected() -> AerorsyncError {
    AerorsyncError::invalid_frame("NDX_DEL_STATS echoed to a receiver that sent none")
}

/// Add a segment's file sizes to the list total checked against the
/// sender's summary.
fn ingest_segment(seg: &DirSegment, total_size: &mut i64) {
    for e in &seg.entries {
        if !is_directory_mode(e.entry.mode) {
            *total_size += e.entry.size.max(0);
        }
    }
}

/// A tree symlink target is safe when it stays under the download root
/// lexically ([`symlink_target_is_safe_in_root`]) AND every `..` comes
/// before its first normal component. A `..` after a normal component
/// can climb out through another symlink of the same session (`d/up ->
/// ..` then `x -> d/up/..`, the chain rsync 3.4.0 closed with
/// CVE-2024-12088), while a leading `..` climbs only the link's own
/// parents, which [`ensure_no_symlink_parents`] keeps real directories.
///
/// [`symlink_target_is_safe_in_root`]: crate::aerorsync::delta_transport_impl::symlink_target_is_safe_in_root
#[cfg(unix)]
fn tree_symlink_target_is_safe(link_rel: &Path, target: &str) -> bool {
    use std::path::Component;
    if !crate::aerorsync::delta_transport_impl::symlink_target_is_safe_in_root(link_rel, target) {
        return false;
    }
    let mut seen_normal = false;
    for component in Path::new(target).components() {
        match component {
            Component::Normal(_) => seen_normal = true,
            Component::ParentDir if seen_normal => return false,
            _ => {}
        }
    }
    true
}

/// Whether the target of a link at `link_rel` under `root` stays under
/// `root` once resolved through the destination as it is now: every link
/// already on the path (one the destination had, or one this download
/// made) is followed by reading it, never by opening through it, at most
/// [`TREE_LINK_HOPS`] of them. An absolute target of one counts only when
/// it starts with `root`'s canonical path, and is then resolved from
/// `root`. A `..` above `root`, a `..` after a name that is not a
/// directory there now (missing, a file: what it will be is not known, and
/// a link made there later would change where the `..` leads), and a name
/// that cannot be read all count as leading outside, so the check refuses
/// whenever it cannot tell. The lexical check
/// ([`tree_symlink_target_is_safe`]) cannot see a link of the destination
/// itself that points out of it, through which a consumer of the tree
/// following the new link would leave it. It holds when the link is made:
/// what changes in the tree afterwards is the caller's (see
/// `drive_download_tree`).
#[cfg(unix)]
fn tree_symlink_resolves_inside(root: &Path, link_rel: &Path, target: &str) -> bool {
    use std::path::Component;
    enum Step {
        Up,
        Name(std::ffi::OsString),
    }
    fn steps(path: &Path) -> Option<Vec<Step>> {
        let mut out = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(name) => out.push(Step::Name(name.to_os_string())),
                Component::ParentDir => out.push(Step::Up),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        Some(out)
    }
    // The names from `root` to where the walk is, each with whether it is
    // a directory there now; the link's own parent was prepared as one.
    let mut at: Vec<(std::ffi::OsString, bool)> = Vec::new();
    for step in link_rel.parent().and_then(steps).unwrap_or_default() {
        match step {
            Step::Name(name) => at.push((name, true)),
            Step::Up => return false,
        }
    }
    let Some(first) = steps(Path::new(target)) else {
        return false;
    };
    let mut canonical_root: Option<Option<PathBuf>> = None;
    let mut pending: std::collections::VecDeque<Step> = first.into();
    let mut hops = 0;
    while let Some(step) = pending.pop_front() {
        let name = match step {
            Step::Up => {
                match at.pop() {
                    Some((_, true)) => {}
                    Some((_, false)) | None => return false,
                }
                continue;
            }
            Step::Name(name) => name,
        };
        at.push((name, false));
        let here: PathBuf = std::iter::once(root.as_os_str())
            .chain(at.iter().map(|(n, _)| n.as_os_str()))
            .collect();
        match std::fs::symlink_metadata(&here) {
            Ok(md) if md.file_type().is_symlink() => {
                hops += 1;
                if hops > TREE_LINK_HOPS {
                    return false;
                }
                let Ok(next) = std::fs::read_link(&here) else {
                    return false;
                };
                at.pop();
                let next = if next.is_absolute() {
                    let canonical =
                        canonical_root.get_or_insert_with(|| std::fs::canonicalize(root).ok());
                    let Some(inside) = canonical
                        .as_deref()
                        .and_then(|canonical| next.strip_prefix(canonical).ok())
                    else {
                        return false;
                    };
                    at.clear();
                    steps(inside)
                } else {
                    steps(&next)
                };
                let Some(next) = next else {
                    return false;
                };
                for step in next.into_iter().rev() {
                    pending.push_front(step);
                }
            }
            Ok(md) => {
                if md.is_dir() {
                    if let Some(last) = at.last_mut() {
                        last.1 = true;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    true
}

/// The links [`tree_symlink_resolves_inside`] follows for one target, as
/// Linux's `MAXSYMLINKS`: more counts as leading outside.
#[cfg(unix)]
const TREE_LINK_HOPS: usize = 40;

/// Create the symlink `local -> target`, replacing a symlink or a file
/// already there (a second download into the same tree) without following
/// it. Nothing there: the link is made in place. Something to replace: the
/// link is made under a temporary name in the same directory (unique per
/// process and call, so concurrent downloads do not share one) and renamed
/// over `local`. An existing directory is left alone and the entry fails.
/// Every step goes through `dir`, the handle on the directory `local` is
/// in ([`TreeParent`]); `local` gives the name.
#[cfg(unix)]
async fn place_tree_symlink(
    target: &str,
    local: &Path,
    dir: &std::sync::Arc<cap_std::fs::Dir>,
) -> EntryResult {
    let Some(name) = local.file_name().map(std::ffi::OsStr::to_os_string) else {
        return EntryResult::Failed(EntryFailure::LocalIo);
    };
    let (target, dir) = (target.to_owned(), std::sync::Arc::clone(dir));
    tokio::task::spawn_blocking(move || place_tree_symlink_in(&dir, &name, &target))
        .await
        .unwrap_or(EntryResult::Failed(EntryFailure::LocalIo))
}

#[cfg(unix)]
fn place_tree_symlink_in(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    target: &str,
) -> EntryResult {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    match dir.symlink_metadata(name) {
        Ok(md) if md.file_type().is_symlink() => {
            if dir.read_link_contents(name).ok().as_deref() == Some(Path::new(target)) {
                return EntryResult::Committed;
            }
        }
        Ok(md) if md.is_dir() => return EntryResult::Failed(EntryFailure::LocalIo),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match dir.symlink_contents(target, name) {
                Ok(()) => EntryResult::Committed,
                Err(_) => EntryResult::Failed(EntryFailure::LocalIo),
            };
        }
        Err(_) => return EntryResult::Failed(EntryFailure::LocalIo),
    }
    // A short fixed temporary name, so a target name near NAME_MAX can be
    // replaced too; pid and counter keep it unique.
    let temp = format!(
        ".aerorsync-link-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    );
    if dir.symlink_contents(target, &temp).is_err() {
        return EntryResult::Failed(EntryFailure::LocalIo);
    }
    match dir.rename(&temp, dir, name) {
        Ok(()) => EntryResult::Committed,
        Err(_) => {
            let _ = dir.remove_file(&temp);
            EntryResult::Failed(EntryFailure::LocalIo)
        }
    }
}

/// The local basis of a tree file, opened with its length when `local` is
/// a regular file reached through real directories, `None` otherwise. The
/// basis is local data whose block signatures go to the peer, so it is
/// never read through a symlink: a parent symlink is a stream error, and a
/// symlink at `local` itself counts as no basis. It is opened through
/// `parent`, the handle on the directory its entry goes into, so a file of
/// a directory put at the parent's path is never read.
async fn open_tree_basis(
    root: &Path,
    local: &Path,
    parent: &TreeParent,
) -> Result<Option<(tokio::fs::File, u64)>, AerorsyncError> {
    ensure_no_symlink_parents(root, local).await?;
    let Some(name) = local.file_name().map(std::ffi::OsStr::to_os_string) else {
        return Ok(None);
    };
    let dir = std::sync::Arc::clone(&parent.dir);
    let opened = tokio::task::spawn_blocking(move || open_basis_in(&dir, &name))
        .await
        .map_err(|e| AerorsyncError::invalid_frame(format!("tree basis open: {e}")))?;
    Ok(opened.map(|(file, len)| (tokio::fs::File::from_std(file), len)))
}

/// [`open_tree_basis`] in `dir`: `name` must be a regular file there, read
/// without following it. Unix: opened without following a final symlink,
/// without waiting on a FIFO and without taking a terminal, then checked
/// on the open descriptor against what `name` named before the open, so
/// nothing swapped in after the check is read (`cap-std` resolves a final
/// symlink inside `dir` by itself, which the comparison refuses too).
fn open_basis_in(dir: &cap_std::fs::Dir, name: &std::ffi::OsStr) -> Option<(std::fs::File, u64)> {
    let seen = dir.symlink_metadata(name).ok().filter(|md| md.is_file())?;
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = dir.open_with(name, &options).ok()?.into_std();
    let md = file.metadata().ok().filter(std::fs::Metadata::is_file)?;
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        use std::os::unix::fs::MetadataExt as _;
        if (md.dev(), md.ino()) != (seen.dev(), seen.ino()) {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = seen;
    Some((file, md.len()))
}

/// The ACLs handed to the writer: the entry's resolved literals (its wire
/// ACLs may be back-references into the session table), `None` when the
/// session does not preserve ACLs or the entry carries none.
fn writer_acls(
    resolved: &ResolvedMetadata,
    preserve_acls: bool,
) -> Option<crate::aerorsync::real_wire::FileListAcls> {
    use crate::aerorsync::real_wire::{AclWireEntry, FileListAcls};
    if !preserve_acls {
        return None;
    }
    resolved.acl_access.clone().map(|access| FileListAcls {
        access: AclWireEntry::Literal(access),
        default: resolved.acl_default.clone().map(AclWireEntry::Literal),
    })
}

/// Apply the deferred directory metadata, deepest first, so a read-only
/// parent is set after its read-only children (rsync creates directories
/// with the owner's rwx bits and fixes the mode last). Called once the
/// session has completed. Each directory is set through a handle on the
/// directory this download prepared: on Unix the path is opened again
/// without following a link and must still name the prepared directory
/// (see [`LocalIdentity`]), on Windows the handle kept since the
/// preparation is used. A directory that is no longer there, or whose path
/// now names something else, is `Failed(DirectoryReplaced)` and what is
/// there is left alone; ACLs or xattrs the destination refused are
/// `Failed(MetadataNotApplied)`, or a warning if the options allow the
/// loss; a failed mode or time is `Failed(LocalIo)` (D4). `widened` comes
/// along: each directory is released from it once its final mode is set,
/// and the ones left are restored when the blocking task drops it. A pass
/// that could not run is an error, never a pass with nothing to report.
///
/// Two ways stop the pass before its next directory, and the pass then
/// restores the directories it did not reach (those whose mode nobody
/// changed since, see [`WidenedDirs`]): the driver's cancel handle
/// (`cancel`), checked before each directory, which
/// makes this return `Cancelled` if the pass did not finish, and dropping
/// this future, which nobody is left to hear about. Either way the
/// directory being set when the stop comes finishes; after a drop it does
/// so on the blocking pool. A cancel that comes after the last directory
/// changes nothing: the tree is whole, and the result is `Ok`.
async fn apply_pending_dirs(
    pending: Vec<PendingDir>,
    widened: WidenedDirs,
    results: &mut [(i32, EntryResult)],
    warnings: &mut Vec<String>,
    cancel: crate::aerorsync::transport::CancelHandle,
) -> Result<(), AerorsyncError> {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _stop_on_drop = StopOnDrop(std::sync::Arc::clone(&stop));
    let handle = cancel.clone();
    // The test seam that makes ACL writes answer ENOTSUP is per thread,
    // and the pass runs on a blocking one.
    #[cfg(all(test, target_os = "linux"))]
    let forced_enotsup = crate::aerorsync::acl_fs::forced_enotsup();
    let (failures, lost, stopped) = tokio::task::spawn_blocking(move || {
        #[cfg(all(test, target_os = "linux"))]
        crate::aerorsync::acl_fs::set_forced_enotsup(forced_enotsup);
        finalize_pending_dirs(pending, widened, &|| {
            stop.load(std::sync::atomic::Ordering::Relaxed) || handle.requested()
        })
    })
    .await
    .map_err(|e| AerorsyncError::invalid_frame(format!("directory finalization: {e}")))?;
    if stopped {
        return Err(AerorsyncError::cancelled(
            "driver cancelled during the directory metadata pass",
        ));
    }
    warnings.extend(lost);
    let rows: std::collections::HashMap<i32, usize> = results
        .iter()
        .enumerate()
        .map(|(i, (ndx, _))| (*ndx, i))
        .collect();
    for (ndx, failure) in failures {
        if let Some(&i) = rows.get(&ndx) {
            results[i].1 = EntryResult::Failed(failure);
        }
    }
    Ok(())
}

/// Sets its flag when dropped: the future of [`apply_pending_dirs`] owns
/// one, so a cancel reaches the blocking pass.
struct StopOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The blocking half of [`apply_pending_dirs`]: the failures, by ndx, the
/// metadata lost with the options' leave, and whether `stop` cut the pass
/// short. Asks `stop` before each directory.
fn finalize_pending_dirs(
    mut pending: Vec<PendingDir>,
    #[cfg_attr(not(unix), allow(unused_mut))] mut widened: WidenedDirs,
    stop: &dyn Fn() -> bool,
) -> (Vec<(i32, EntryFailure)>, Vec<String>, bool) {
    pending.sort_by_key(|d| std::cmp::Reverse(d.path.components().count()));
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    let mut stopped = false;
    for dir in &pending {
        if stop() {
            stopped = true;
            break;
        }
        match finalize_dir(dir, &mut warnings) {
            Ok(DirFinal::Set { applied }) => {
                #[cfg(unix)]
                widened.release(&dir.identity);
                if !applied {
                    failures.push((dir.ndx, EntryFailure::MetadataNotApplied));
                }
            }
            Ok(DirFinal::Refused) => {
                // Its widening undone now, as for a walk that ends early:
                // an existing directory gets its own mode back, not the
                // source's.
                #[cfg(unix)]
                widened.restore(&dir.identity);
                failures.push((dir.ndx, EntryFailure::MetadataNotApplied));
            }
            #[cfg(unix)]
            Ok(DirFinal::StoppedAfterAccessAcl { failure }) => {
                widened.release(&dir.identity);
                failures.push((dir.ndx, failure));
            }
            Err((failure, _changed_to)) => {
                #[cfg(all(test, unix))]
                prepare_hook(&dir.path, PrepareStage::FinalizeFailed);
                // This pass changed the mode before it failed: the restore
                // compares with the mode it left. A failure before any
                // change leaves the comparison as it was, so a mode set by
                // someone else meanwhile is still not undone. The restore
                // runs now, before its parent is set: a parent left
                // without its search bit would keep the guard from
                // reaching it at the end of the pass.
                #[cfg(unix)]
                {
                    if let Some(mode) = _changed_to {
                        widened.rewiden(&dir.identity, mode);
                    }
                    widened.restore(&dir.identity);
                }
                failures.push((dir.ndx, failure));
            }
        }
    }
    // The directories left (a failed set, a directory replaced, the ones a
    // stop left out) are restored here, as at any other end before their
    // final mode.
    drop(widened);
    (failures, warnings, stopped)
}

/// What [`apply_dir_metadata`] did to one directory.
#[derive(Default)]
struct DirMetadataSet {
    /// Every ACL and xattr asked for is set, or its loss is allowed.
    applied: bool,
    /// Refused before any write: nothing of the ACLs and xattrs was
    /// written, and the caller leaves the mode alone too.
    refused: bool,
    /// Stopped at a write that failed while the options forbid the loss:
    /// what was written before it stays, nothing after it is written, and
    /// the caller leaves the mode alone too.
    stopped: bool,
    /// The access ACL was written, which sets the mode's group bits (the
    /// mask) from the list's mode.
    access_acl_set: bool,
}

/// How [`finalize_dir`] left one directory.
enum DirFinal {
    /// Its mode and time are set; `applied` is `false` when some of its
    /// ACLs or xattrs are not.
    Set { applied: bool },
    /// Its metadata was refused before any write (see
    /// [`apply_dir_metadata`]): its ACLs, xattrs and mode are as they were
    /// before the pass, the source's mode is not applied (it would rewrite
    /// the mask of an extended ACL the directory keeps), and its time is
    /// set. Also when a write failed while the options forbid the loss,
    /// before the access ACL was written: the writes before it stay, as in
    /// rsync, and nothing after it is made, neither an ACL nor the
    /// source's mode. The caller undoes its widening as for a walk that
    /// ends early: a directory that existed gets its own mode back; one
    /// this download made gets the entry's mode (its ACL is the one its
    /// mkdir inherited, and that mode is never wider than the peer asked,
    /// where the mkdir's own could be).
    Refused,
    /// As `Refused`, for a write that failed after the access ACL was
    /// written (the default ACL, under strict preservation): the directory
    /// keeps the mode that ACL gave it, and the caller forgets its widening
    /// instead of undoing it, since a chmod now would rewrite the owner
    /// and mask entries of the ACL just written. `failure` is the row:
    /// `MetadataNotApplied`, or `LocalIo` when the time set failed too.
    /// Only Unix writes an access ACL.
    #[cfg(unix)]
    StoppedAfterAccessAcl { failure: EntryFailure },
}

/// Set one prepared directory's metadata. A failure carries the mode this
/// pass left on the directory, read through the verified handle, when it
/// is this pass that changed it and the mode read is the one its change
/// gives (the access ACL, or the final mode before a failed time set), and
/// `None` when it failed before changing it or the mode read is someone
/// else's.
fn finalize_dir(
    dir: &PendingDir,
    warnings: &mut Vec<String>,
) -> Result<DirFinal, (EntryFailure, Option<u32>)> {
    #[cfg(all(test, unix))]
    prepare_hook(&dir.path, PrepareStage::BeforeFinalize);
    let mtime = filetime::FileTime::from_unix_time(dir.mtime, dir.mtime_nsec.unwrap_or(0) as u32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = match open_tree_dir(&dir.path, dir.follow) {
            Ok(file) => file,
            // Gone, a link (ELOOP; EMLINK on FreeBSD) or not a directory.
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT | libc::ELOOP | libc::EMLINK | libc::ENOTDIR)
                ) =>
            {
                return Err((EntryFailure::DirectoryReplaced, None))
            }
            Err(_) => return Err((EntryFailure::LocalIo, None)),
        };
        let md = file.metadata().map_err(|_| (EntryFailure::LocalIo, None))?;
        if identity_of(&md) != dir.identity {
            return Err((EntryFailure::DirectoryReplaced, None));
        }
        let found = md.permissions().mode() & 0o7777;
        let mode_now = || {
            file.metadata()
                .ok()
                .map(|md| md.permissions().mode() & 0o7777)
        };
        let set = apply_dir_metadata(&file, dir, warnings);
        if set.refused || set.stopped {
            #[cfg(all(test, unix))]
            let forced = FAIL_DIR_TIME.with(|f| f.replace(false));
            #[cfg(not(all(test, unix)))]
            let forced = false;
            let timed =
                !forced && filetime::set_file_handle_times(&file, None, Some(mtime)).is_ok();
            // After the access ACL a failed time set still forgets the
            // widening rather than undo it: an undo would chmod the
            // directory and rewrite that ACL.
            if set.access_acl_set {
                return Ok(DirFinal::StoppedAfterAccessAcl {
                    failure: if timed {
                        EntryFailure::MetadataNotApplied
                    } else {
                        EntryFailure::LocalIo
                    },
                });
            }
            if !timed {
                return Err((EntryFailure::LocalIo, None));
            }
            return Ok(DirFinal::Refused);
        }
        // The peer's rwx bits; the setuid, setgid and sticky bits stay the
        // directory's own, as it has them now (a shared directory keeps its
        // sticky bit, and a bit someone else changed during the walk stays
        // as they left it), and the peer's are never applied.
        let final_mode = (found & 0o7000) | (dir.mode & 0o0777);
        #[cfg(all(test, unix))]
        prepare_hook(&dir.path, PrepareStage::BeforeFinalMode);
        #[cfg(all(test, unix))]
        let forced = FAIL_FINAL_MODE.with(|f| f.replace(false));
        #[cfg(not(all(test, unix)))]
        let forced = false;
        // A chmod that would change nothing is not made, after the access
        // ACL wrote its bits: a chmod by an owner outside the directory's
        // group clears its setgid bit even when the mode asked is the one
        // it has.
        let needed = forced || mode_now() != Some(final_mode);
        if needed
            && (forced
                || file
                    .set_permissions(std::fs::Permissions::from_mode(chmod_mode(final_mode)))
                    .is_err())
        {
            // The mode was changed here only if the access ACL was
            // written, and then only to the bits that ACL gives: a mode
            // other than that is someone else's, and taking it would undo
            // it.
            #[cfg(target_os = "linux")]
            let acl_bits = dir.meta.access_acl.as_ref().and_then(|access| {
                crate::aerorsync::acl_fs::access_acl_mode_bits(access, dir.mode)
            });
            #[cfg(not(target_os = "linux"))]
            let acl_bits: Option<u32> = None;
            let left = acl_bits
                .filter(|_| set.access_acl_set)
                .map(|bits| (found & 0o7000) | bits)
                .and_then(|asked| mode_now().filter(|&read| set_by_this_walk(read, asked)));
            return Err((EntryFailure::LocalIo, left));
        }
        if filetime::set_file_handle_times(&file, None, Some(mtime)).is_err() {
            let left = mode_now().filter(|&read| set_by_this_walk(read, final_mode));
            return Err((EntryFailure::LocalIo, left));
        }
        // The directory's own setuid, setgid and sticky bits, checked as
        // they read back: a chmod by an owner outside the directory's group
        // clears its setgid bit, here or in the preparation, and its new
        // children would no longer take its group. A read-back that fails
        // proves a loss only when there were bits to keep.
        let kept = final_mode & 0o7000;
        let lost = match mode_now() {
            Some(read) => read & 0o7000 != kept,
            None => kept != 0,
        };
        if lost {
            if dir.meta.fail_on_metadata_loss {
                return Ok(DirFinal::Set { applied: false });
            }
            warnings.push(format!(
                "{}: the system did not keep the directory's own setuid, setgid or sticky bits ({kept:04o})",
                dir.path.display(),
            ));
        }
        Ok(DirFinal::Set {
            applied: set.applied,
        })
    }
    #[cfg(not(unix))]
    {
        let set = apply_dir_metadata(&dir.handle, dir, warnings);
        // No access ACL is applied here (see `acl_fs`), so the mode is
        // never changed before the time set.
        debug_assert!(!set.access_acl_set);
        filetime::set_file_handle_times(&dir.handle, None, Some(mtime))
            .map_err(|_| (EntryFailure::LocalIo, None))?;
        Ok(if set.refused || set.stopped {
            DirFinal::Refused
        } else {
            DirFinal::Set {
                applied: set.applied,
            }
        })
    }
}

/// The ACLs and xattrs `dir` asks for, through `file`, the handle on the
/// directory this download prepared: xattrs first, while the directory
/// still has the owner's rwx bits, then the access ACL, which sets the
/// mode bits from the list's mode, then the default ACL: xattrs before
/// ACLs, as in rsync's `set_file_attrs` (rsync.c); the caller sets the
/// mode and time last, as rsync's `touch_up_dirs` does. `applied` is
/// `false` when one could not be set and the options do not allow the
/// loss; then nothing after that write is made (`stopped`): the failure
/// is known, so no further ACL is written and the caller does not apply
/// the source's mode, which on Linux would rewrite the mask of the ACL the
/// directory still has.
fn apply_dir_metadata(
    file: &std::fs::File,
    dir: &PendingDir,
    warnings: &mut Vec<String>,
) -> DirMetadataSet {
    use crate::aerorsync::acl_fs::AclApplyOutcome;
    use crate::aerorsync::xattr_fs::XattrApplyOutcome;
    let meta = &dir.meta;
    let mut applied = true;
    let mut access_acl_set = false;
    // A directory is not requested from the sender in a tree download, so
    // an xattr value too large to ride in the list never arrives: only the
    // inline ones can be set.
    let (inline, deferred): (Vec<XattrPair>, Vec<XattrPair>) = meta
        .xattrs
        .iter()
        .flatten()
        .cloned()
        .partition(|pair| pair.datum.bytes().is_some());
    // Whatever can be refused before a write is checked first, so such a
    // refusal leaves the directory's xattrs and ACLs as they were instead
    // of half set: a strict loss of an out-of-band value, xattrs the
    // sanitizer refuses, ACLs that cannot be built for the list's mode.
    // What is left is a write the system itself refuses after an earlier
    // one succeeded, which is reported and not rolled back, as in rsync;
    // with the loss forbidden nothing is written after it.
    let refused = DirMetadataSet {
        refused: true,
        ..DirMetadataSet::default()
    };
    if (meta.fail_on_metadata_loss && !deferred.is_empty())
        || crate::aerorsync::xattr_fs::sanitize_xattrs_for_apply(&inline).is_err()
    {
        return refused;
    }
    // ACLs are a Linux feature here: elsewhere they always fail (see
    // `acl_fs`), so nothing is written either.
    #[cfg(not(target_os = "linux"))]
    if meta.access_acl.is_some() || meta.default_acl.is_some() {
        return refused;
    }
    #[cfg(target_os = "linux")]
    if crate::aerorsync::acl_fs::check_dir_acls(
        meta.access_acl.as_ref(),
        meta.default_acl.as_ref(),
        dir.mode,
    )
    .is_err()
    {
        return refused;
    }
    if meta.xattrs.is_some() {
        if !deferred.is_empty() {
            let names: Vec<&str> = deferred.iter().map(|pair| pair.name.as_str()).collect();
            warnings.push(format!(
                "{}: the value of {} is sent out of band, which a directory of a tree download does not request",
                dir.path.display(),
                names.join(", ")
            ));
        }
        if !inline.is_empty() {
            match crate::aerorsync::xattr_fs::apply_xattrs_by_handle(
                file,
                &dir.path,
                &inline,
                meta.fail_on_metadata_loss,
            ) {
                XattrApplyOutcome::Applied { .. } => {}
                XattrApplyOutcome::Unsupported { warnings: lost } => warnings.extend(lost),
                XattrApplyOutcome::Failed { .. } => applied = false,
            }
        }
    }
    let stopped = |access_acl_set: bool| DirMetadataSet {
        applied: false,
        refused: false,
        stopped: true,
        access_acl_set,
    };
    if !applied && meta.fail_on_metadata_loss {
        return stopped(false);
    }
    // Whether the write failed; an allowed loss is a warning.
    let mut acl_failed = |outcome: AclApplyOutcome| match outcome {
        AclApplyOutcome::Applied => false,
        AclApplyOutcome::Unsupported { warning } => {
            warnings.push(warning);
            false
        }
        AclApplyOutcome::Failed { .. } => true,
    };
    if let Some(access) = &meta.access_acl {
        #[cfg(unix)]
        let outcome = {
            use crate::aerorsync::real_wire::{AclWireEntry, FileListAcls};
            use std::os::unix::io::AsRawFd;
            crate::aerorsync::acl_fs::apply_access_acl_fd(
                file.as_raw_fd(),
                &FileListAcls {
                    access: AclWireEntry::Literal(access.clone()),
                    default: None,
                },
                dir.mode,
                meta.fail_on_metadata_loss,
            )
        };
        #[cfg(not(unix))]
        let outcome = {
            let _ = access;
            AclApplyOutcome::Failed {
                message: crate::aerorsync::acl_fs::AclFsError::Unsupported.to_string(),
            }
        };
        // Only a written access ACL changes the mode bits (from the
        // list's mode); the caller relies on knowing it did.
        access_acl_set = matches!(outcome, AclApplyOutcome::Applied);
        if acl_failed(outcome) {
            applied = false;
            if meta.fail_on_metadata_loss {
                return stopped(access_acl_set);
            }
        }
    }
    if let Some(default) = &meta.default_acl {
        // Linux names the checked directory by its handle through procfs;
        // elsewhere a default ACL is refused without the path being used.
        #[cfg(target_os = "linux")]
        let at = by_fd(file);
        #[cfg(not(target_os = "linux"))]
        let at = dir.path.clone();
        if acl_failed(crate::aerorsync::acl_fs::apply_default_acl_path(
            &at,
            default,
            dir.mode,
            meta.fail_on_metadata_loss,
        )) {
            applied = false;
        }
    }
    DirMetadataSet {
        applied,
        refused: false,
        stopped: !applied && meta.fail_on_metadata_loss,
        access_acl_set,
    }
}

/// Refuse if any parent component of `local` under `root` is a symlink
/// (checked with `symlink_metadata`, never followed). A symlink parent is
/// a stream error: the peer chose a name that escapes the tree we are
/// building. The last component is the entry itself and is not checked
/// here: a file is renamed over it and a symlink entry replaces it (both
/// replace a link, never follow it), a directory entry refuses anything
/// but a directory, and the basis read does not follow it.
async fn ensure_no_symlink_parents(root: &Path, local: &Path) -> Result<(), AerorsyncError> {
    let rel = local
        .strip_prefix(root)
        .map_err(|_| AerorsyncError::invalid_frame("tree entry path escapes the download root"))?;
    let mut cur = root.to_path_buf();
    let components: Vec<_> = rel.components().collect();
    let parents = components.len().saturating_sub(1);
    for comp in components.into_iter().take(parents) {
        use std::path::Component;
        match comp {
            Component::Normal(os) => {
                cur.push(os);
                match tokio::fs::symlink_metadata(&cur).await {
                    Ok(md) if md.file_type().is_symlink() => {
                        return Err(AerorsyncError::invalid_frame(format!(
                            "symlink component {} in the tree path",
                            cur.display()
                        )));
                    }
                    _ => {}
                }
            }
            _ => {
                return Err(AerorsyncError::invalid_frame(
                    "tree entry path has a non-normal component",
                ))
            }
        }
    }
    Ok(())
}

impl<T: RawRemoteShellTransport> AerorsyncDriver<T> {
    /// Download a whole tree, lock-step (A1): the generator (us) walks the
    /// file list with a cursor, one entry at a time, and sends the request
    /// for an entry before reading its echo; the sender never sends an
    /// item ndx unprompted. Items are requested at the SORTED ndx
    /// ([`tree_entry_cmp`], NAS 3282 Q-a). Entering a segment requests its
    /// parent dir item (gap `ndx_start - 1`, iflags 0x6000, Q4); in a noinc
    /// session every directory entry is instead requested as an item at its
    /// own sorted ndx (Q-c). Leaving a dir_flist sends its dir_flist done
    /// NDX_DONE, including the exit from the initial list (Falena's
    /// p9-dl-inc row 0x1a, NAS 3282); no done goes out after the LAST list.
    /// In inc recursion directory and symlink list entries are served
    /// locally without a wire request; specials fail without one (D3).
    /// The session opens with the receiver's empty filter list, which the
    /// sender reads before it sends the file list (`main.c` `client_run`).
    /// While waiting for an echo, new segments and NDX_DONE echoes may
    /// arrive; an item ndx different from the requested one is a stream
    /// error. After NDX_FLIST_EOF: the 4 pre-stats phase markers, then
    /// exactly the echoes still owed (S + 3 minus counted), the
    /// SummaryFrame (mandatory), the 5th phase marker as our ACK, the
    /// trailing NDX_DONE. Total NDX_DONE we send: S + 5.
    ///
    /// What a caller gets, and what it does not:
    ///
    /// - Each regular file is published atomically on its own (a temporary
    ///   renamed over the target); the tree is not. Publishing a whole
    ///   tree at once, a staging folder renamed into place for example,
    ///   is the caller's choice.
    /// - `Err` (a protocol error, a local failure that stops the walk, a
    ///   cancel): the destination is partial and no per-entry ledger is
    ///   returned. Entries committed before the error stay; a directory
    ///   widened for its children is given back the mode it had, or the
    ///   entry's mode if this download made it, without its time, unless
    ///   its mode was changed by someone else since (see `WidenedDirs`); no
    ///   temporary of this download is left behind. A directory's ACLs,
    ///   xattrs, mode and time are set only in the final pass, after the
    ///   session completed, so a download that fails before that pass
    ///   leaves an existing directory's ACLs and xattrs as they were. The
    ///   final pass is not undone: a cancel or a drop during it leaves the
    ///   directories it reached with their new metadata, and a write the
    ///   system refuses partway through a directory leaves what was
    ///   already written there (its row is `MetadataNotApplied`).
    /// - A cancel through the driver's cancel handle is also seen by the
    ///   final pass, before each directory: it stops,
    ///   gives the directories it did not reach their recorded mode (as
    ///   for an `Err`), and returns `Cancelled` once all of that is done,
    ///   so awaiting the call after a cancel is the acknowledgment that
    ///   the destination is no longer being changed; one that comes after
    ///   the last directory changes nothing and the result is `Ok`.
    ///   Dropping the future returns at once with no such acknowledgment:
    ///   a blocking step already running ends on the blocking pool (one
    ///   directory's preparation, or the final pass, which stops in the
    ///   same way), and a caller that repairs the same directories right
    ///   after a drop can race those last changes.
    /// - A directory this download makes is read back right after its
    ///   mkdir, through its parent's handle (`std` has no mkdir that
    ///   returns a handle), so another directory put at that name in
    ///   between is taken for it and given the entry's metadata. After that read, `DirectoryReplaced`
    ///   covers the replacements the platform's identity can tell apart:
    ///   on Unix device, inode, owner and birth time, so a directory the
    ///   same user makes again at the path, on a filesystem with no birth
    ///   time that reuses the inode, is not seen (see `LocalIdentity`); on
    ///   Windows the creation time, compared after opening the handle
    ///   against the creation time observed before the open, which NTFS
    ///   tunneling can carry over to a directory made at the same path
    ///   within seconds (see `prepare_tree_dir`).
    /// - A file or a symlink is written only into the directory its parent
    ///   entry prepared (for a directory the list does not name, the one
    ///   found at its first child): the parent is opened through a handle
    ///   checked against that identity before the entry is requested, and
    ///   the basis read, the temporary, the publish and the cleanup go
    ///   through that handle (see `TreeParent`); a file's parent is checked
    ///   at its path once more right before the publish. A parent no longer
    ///   at its path fails the child with `DirectoryReplaced`, and nothing
    ///   of what replaced it is read or changed. A replacement between
    ///   that last check and the rename is not seen, but the rename still
    ///   goes into the prepared directory, never into the replacement.
    /// - A directory whose metadata is refused before any write (strict
    ///   mode and an xattr value never sent, an xattr the sanitizer
    ///   refuses, ACLs that cannot be built for its mode) keeps its own
    ///   ACLs, xattrs and mode, its widening undone (one this download
    ///   made gets the entry's mode, as for an `Err`); its time is set and
    ///   its row is `MetadataNotApplied`. In strict mode the same holds
    ///   once a write fails: what was written before it stays, as in
    ///   rsync, and nothing after it is written, neither an ACL nor the
    ///   source's mode; once the access ACL is written, the directory
    ///   keeps the mode it gave. A directory keeps the setuid, setgid and
    ///   sticky bits it has. While children are written no chmod that
    ///   would clear its setgid bit is made (an owner outside the
    ///   directory's group, not root): a directory that needs its owner's
    ///   rwx bits for that fails with `LocalIo` and a warning, and none of
    ///   its children is written, so none takes another group; one this
    ///   download made that would only be narrowed is left as its mkdir
    ///   made it until the final pass, or until the walk ends early, when
    ///   it gets the entry's mode. A setgid bit the widening loses anyway
    ///   (a wrong prediction) fails the entry the same way. A bit the final
    ///   mode's chmod does not keep is a warning, or `MetadataNotApplied`
    ///   in strict mode.
    /// - A symlink's target is checked when the link is made: lexically,
    ///   and resolved through the destination as it is then, following
    ///   every link already there by reading it; one that leads outside
    ///   the root, or whose resolution cannot be told (a `..` after a name
    ///   missing there, a name that cannot be read), is `UnsafeSymlink`.
    ///   Links the destination already has are not checked themselves:
    ///   one whose target goes through a name missing when it was made
    ///   can lead outside once that name exists, whoever makes it, this
    ///   download included, and a link the destination gets later, by
    ///   anything other than this download, can lead a consumer of the
    ///   tree outside it.
    /// - Two downloads into destinations that overlap are not coordinated:
    ///   the receiver takes no lock on a directory, in this process or
    ///   across processes, two AeroFTP sessions included. A directory's
    ///   restore can then undo a mode the other download set to the very
    ///   value this one set, or set between the check and the chmod (see
    ///   `WidenedDirs`), and either can take the other's directories for
    ///   replacements. A caller that runs several must serialize the ones
    ///   whose destinations overlap.
    /// - A symlink is dated by its name, as in rsync: no portable call dates
    ///   the link it just made. Whatever another program puts at that name
    ///   in between, in the same directory, gets the time instead.
    /// - A local symlink where the list has a directory is replaced by it
    ///   only where the system has a rename that refuses to replace (Linux,
    ///   Android, Apple systems): it is moved aside into a directory made
    ///   for it, closed to other users, and put back or kept if the
    ///   directory cannot be made. Once the directory exists the parked
    ///   link is removed if it is still that link in a directory still
    ///   closed to others, and otherwise kept with a warning naming it.
    ///   Elsewhere, or where that directory cannot be closed to others (a
    ///   file system with fixed modes; a warning says so), the link is
    ///   left as it is and its entry fails with `LocalIo`.
    /// - `Ok`: the walk completed, not every entry. Read
    ///   [`TreeDownloadOutcome::results`] (a row per entry),
    ///   [`TreeDownloadOutcome::io_error`] (the sender's I/O error flags,
    ///   rsync's code 23 condition) and [`TreeDownloadOutcome::warnings`]
    ///   (metadata the options allowed to lose) before relying on the tree.
    /// - `command_spec` is [`RemoteCommandSpec::download`] of the remote
    ///   path, as rsync reads it: with a trailing slash the entries are the
    ///   directory's contents, without one the directory itself is the
    ///   first. Whether the session carries ACLs and xattrs comes from
    ///   `options`, whatever the spec says. The call runs the whole
    ///   session and closes its stream, on an error too: `finish_session`
    ///   is not called after it, and another download needs a new driver.
    ///
    /// [`RemoteCommandSpec::download`]: crate::aerorsync::remote_command::RemoteCommandSpec::download
    pub async fn drive_download_tree(
        &mut self,
        command_spec: crate::aerorsync::remote_command::RemoteCommandSpec,
        dest_root: &Path,
        options: TreeDownloadOptions,
        adapter: &dyn crate::aerorsync::engine_adapter::DeltaEngineAdapter,
        sink: &mut dyn EventSink,
    ) -> Result<TreeDownloadOutcome, AerorsyncError> {
        if command_spec.remote_role != SessionRole::Sender {
            return Err(AerorsyncError::illegal_transition(
                "drive_download_tree needs a download command spec",
            ));
        }
        let command_spec = command_spec
            .with_acls(options.preserve_acls)
            .with_xattrs(options.preserve_xattrs);
        let mut outcome = async {
            self.session_role = Some(SessionRole::Receiver);
            self.remote_command_flavor = command_spec.flavor;
            self.open_and_negotiate(&command_spec).await?;
            self.receive_download_tree(dest_root, options, adapter, sink)
                .await
        }
        .await;
        outcome = match outcome {
            Ok(mut done) => match self.check_remote_end().await {
                Ok(()) => Ok(done),
                Err(e) if e.kind == AerorsyncErrorKind::RemoteCommandFailed => {
                    done.remote_end = Some(e);
                    Ok(done)
                }
                Err(e) => Err(e),
            },
            Err(e) => Err(self.failed(e).await),
        };
        self.close_stream().await;
        self.phase = match &outcome {
            Ok(_) => AerorsyncSessionPhase::Complete,
            Err(_) => AerorsyncSessionPhase::Failed,
        };
        outcome
    }

    /// [`Self::drive_download_tree`] on a session already open and
    /// negotiated.
    pub(super) async fn receive_download_tree(
        &mut self,
        dest_root: &Path,
        options: TreeDownloadOptions,
        adapter: &dyn crate::aerorsync::engine_adapter::DeltaEngineAdapter,
        sink: &mut dyn EventSink,
    ) -> Result<TreeDownloadOutcome, AerorsyncError> {
        // The tree download is a receiver session, like the single-file
        // download: `next_data_frame` refuses a `MSG_NO_SEND` here, and
        // the tree walk below routes the sibling's `NoSend` into a
        // per-entry skip.
        self.session_role = Some(SessionRole::Receiver);
        let inc_recurse = self.compat_flags & CF_INC_RECURSE != 0;
        // The receiver's filter list goes first: a remote sender reads it
        // before it sends the file list (main.c client_run: send_filter_list
        // ahead of recv_file_list), so without it stock rsync waits and the
        // list never comes. No filter rules: the list is its closing zero
        // length alone, the same four bytes the single-file download sends.
        self.send_download_receiver_phase_prefix().await?;
        let start = self.receive_initial_tree_list(options.limits, sink).await?;
        let mut state = start.state;
        let mut segments: Vec<DirSegment> = vec![start.initial];
        let mut total_size: i64 = 0;
        ingest_segment(&segments[0], &mut total_size);
        let mut results: Vec<(i32, EntryResult)> = Vec::new();
        let mut pending_dirs: Vec<PendingDir> = Vec::new();
        // Dropped armed by any early return, or by a cancel that drops this
        // future: existing directories get their own modes back.
        let mut widened = WidenedDirs::default();
        let mut aliases = TreeAliases::default();
        let mut parents = TreeParents::default();
        let mut warnings: Vec<String> = Vec::new();
        let mut seg_idx = 0usize;
        let mut entry_idx = 0usize;
        let mut need_gap_req = false;
        // In a noinc session the single list is complete right after the
        // id lists: no NDX_FLIST_EOF follows it on the wire (measured on
        // p9-dl-noinc), so the walk treats it as done from the start.
        let mut list_done = !inc_recurse;
        let mut done_echoes: i32 = 0;
        'outer: loop {
            if need_gap_req {
                need_gap_req = false;
                let gap = segments[seg_idx].gap_ndx;
                self.send_tree_dir_item_request(gap).await?;
                if self
                    .wait_tree_echo(
                        gap,
                        &mut state,
                        &mut segments,
                        &mut total_size,
                        &mut done_echoes,
                        &mut list_done,
                        &options,
                        sink,
                    )
                    .await?
                    .is_none()
                {
                    // Cannot fire: a directory request never sets
                    // awaiting_file_echo, so read_tree_ndx already rejected
                    // the MSG_NO_SEND with "no such request outstanding".
                    // Kept because the Option forces the arm.
                    return Err(AerorsyncError::invalid_frame(
                        "MSG_NO_SEND for a directory item request",
                    ));
                }
            }
            if entry_idx >= segments[seg_idx].entries.len() {
                // The cursor leaves this dir_flist.
                if seg_idx + 1 < segments.len() {
                    // A passage to another dir_flist exists, so its done
                    // goes out now, including when leaving the INITIAL list
                    // (NAS 3282: Falena's p9-dl-inc table, row 0x1a, the done
                    // right after the ndx-3 request).
                    self.emit_ndx_done_marker().await?;
                    seg_idx += 1;
                    entry_idx = 0;
                    need_gap_req = true;
                    continue 'outer;
                }
                if list_done {
                    // Leaving the LAST dir_flist: no NDX_DONE after it.
                    break 'outer;
                }
                // read more of the list (lookahead)
                let ndx = match self.read_tree_ndx(&mut state, sink).await? {
                    TreeNdxRead::Ndx(n) => n,
                    TreeNdxRead::NoSend(n) => {
                        return Err(AerorsyncError::invalid_frame(format!(
                            "MSG_NO_SEND for file index {n} with no request outstanding"
                        )))
                    }
                };
                match classify_tree_ndx(ndx) {
                    TreeNdx::Segment { .. } => {
                        let seg = self
                            .receive_tree_segment(ndx, &mut state, options.limits, sink)
                            .await?;
                        ingest_segment(&seg, &mut total_size);
                        segments.push(seg);
                    }
                    TreeNdx::Done => {
                        done_echoes += 1;
                    }
                    TreeNdx::FlistEof => {
                        list_done = true;
                    }
                    TreeNdx::DelStats => return Err(del_stats_unexpected()),
                    TreeNdx::Item(n) => {
                        return Err(AerorsyncError::invalid_frame(format!(
                            "item ndx {n} arrived without a request"
                        )))
                    }
                }
                continue 'outer;
            }
            let entry = segments[seg_idx].entries[entry_idx].clone();
            entry_idx += 1;
            let mode = entry.entry.mode;
            if entry.device_or_special {
                results.push((
                    entry.ndx,
                    EntryResult::Failed(EntryFailure::SpecialUnsupported),
                ));
                continue 'outer;
            }
            if is_directory_mode(mode) {
                if !inc_recurse {
                    // Q-c (NAS 3282): in a noinc session every directory of
                    // the list is requested as an item (0x6000) at its sorted
                    // ndx, in list order (p9-dl-noinc: 0, 2, 5, 7, 9). In inc
                    // only the segment gap item is sent (Q4).
                    self.send_tree_dir_item_request(entry.ndx).await?;
                    if self
                        .wait_tree_echo(
                            entry.ndx,
                            &mut state,
                            &mut segments,
                            &mut total_size,
                            &mut done_echoes,
                            &mut list_done,
                            &options,
                            sink,
                        )
                        .await?
                        .is_none()
                    {
                        // Cannot fire: a directory request never sets
                        // awaiting_file_echo, so read_tree_ndx already
                        // rejected the MSG_NO_SEND with "no such request
                        // outstanding". Kept because the Option forces it.
                        return Err(AerorsyncError::invalid_frame(
                            "MSG_NO_SEND for a directory item request",
                        ));
                    }
                }
                // Below a directory entry that failed, nothing is opened or
                // looked at, not even for the alias check (a name Windows
                // refuses keeps its own row).
                if let Some(failure) = parents.failed_above_entry(&entry.entry.path) {
                    parents.prepared(&entry.entry.path, Err(failure));
                    results.push((entry.ndx, EntryResult::Failed(failure)));
                    continue 'outer;
                }
                if let Some(of) = self.tree_alias_of(dest_root, &entry, &aliases).await? {
                    aliases.fail_dir(&entry.entry.path, of);
                    results.push((entry.ndx, EntryResult::Failed(EntryFailure::Alias { of })));
                    continue 'outer;
                }
                let (result, identity) = self
                    .serve_tree_dir(
                        dest_root,
                        &entry,
                        &options,
                        &mut pending_dirs,
                        &mut widened,
                        &mut warnings,
                        &mut parents,
                    )
                    .await?;
                parents.served(&entry.entry.path, &result, identity.as_ref());
                if let Some(identity) = identity {
                    aliases.record(entry.ndx, identity);
                }
                if matches!(result, EntryResult::Committed) {
                    self.committed = true;
                }
                results.push((entry.ndx, result));
                continue 'outer;
            }
            if is_symlink_mode(mode) {
                if let Some(failure) = parents.failed_above_entry(&entry.entry.path) {
                    results.push((entry.ndx, EntryResult::Failed(failure)));
                    continue 'outer;
                }
                if let Some(of) = self.tree_alias_of(dest_root, &entry, &aliases).await? {
                    results.push((entry.ndx, EntryResult::Failed(EntryFailure::Alias { of })));
                    continue 'outer;
                }
                let parent = match self
                    .tree_entry_parent(dest_root, &entry, &mut parents)
                    .await?
                {
                    Ok(parent) => parent,
                    Err(failure) => {
                        results.push((entry.ndx, EntryResult::Failed(failure)));
                        continue 'outer;
                    }
                };
                let result = self
                    .serve_tree_symlink(dest_root, &entry, parent.as_ref(), &options, &mut warnings)
                    .await?;
                // A link in place without its time still holds the name.
                if matches!(
                    result,
                    EntryResult::Committed | EntryResult::Failed(EntryFailure::MetadataNotApplied)
                ) {
                    self.committed = true;
                    self.record_tree_identity(dest_root, &entry, &mut aliases)
                        .await?;
                }
                results.push((entry.ndx, result));
                continue 'outer;
            }
            if !is_regular_mode(mode) {
                results.push((entry.ndx, EntryResult::Failed(EntryFailure::LocalIo)));
                continue 'outer;
            }
            // Regular file: send ndx + iflags (+ xattr request section) +
            // sum_head, wait for the echo. A file that fails its
            // verification (whole-file checksum, or a basis changed in
            // place) is requested once more at once, signed again from the
            // local file with full-length sums, as rsync's generator does on
            // MSG_REDO (generator.c:2156-2185 `check_for_finished_files`,
            // receiver.c:955-958): within its own segment, so the sender
            // still holds its list; the sender serves any requested ndx in
            // any order (sender.c:229-262). A second failure is final.
            // An alias is failed before anything is requested or opened, as
            // a special is (D3): the sender is not asked for it. An entry
            // below a directory entry that failed is failed before even
            // the alias check looks at its path.
            if let Some(failure) = parents.failed_above_entry(&entry.entry.path) {
                results.push((entry.ndx, EntryResult::Failed(failure)));
                continue 'outer;
            }
            if let Some(of) = self.tree_alias_of(dest_root, &entry, &aliases).await? {
                results.push((entry.ndx, EntryResult::Failed(EntryFailure::Alias { of })));
                continue 'outer;
            }
            // So is a file whose directory is no longer the one its entry
            // prepared: nothing of it, nor of what replaced it, is read.
            let parent = match self
                .tree_entry_parent(dest_root, &entry, &mut parents)
                .await?
            {
                Ok(parent) => parent,
                Err(failure) => {
                    results.push((entry.ndx, EntryResult::Failed(failure)));
                    continue 'outer;
                }
            };
            let mut redo = false;
            let result = loop {
                let basis = self
                    .send_tree_file_request(dest_root, &entry, parent.as_ref(), adapter, redo)
                    .await?;
                let want = entry.ndx;
                state.awaiting_file_echo = Some(want);
                let echo = self
                    .wait_tree_echo(
                        want,
                        &mut state,
                        &mut segments,
                        &mut total_size,
                        &mut done_echoes,
                        &mut list_done,
                        &options,
                        sink,
                    )
                    .await;
                state.awaiting_file_echo = None;
                let echo_iflags = match echo? {
                    Some(f) => f,
                    // The sender answered MSG_NO_SEND (sender.c:366):
                    // record the entry as failed and walk on.
                    None => break EntryResult::Failed(EntryFailure::NotSentBySender),
                };
                let result = self
                    .serve_tree_file(
                        dest_root,
                        &entry,
                        parent.as_ref(),
                        basis,
                        echo_iflags,
                        &options,
                        &mut state,
                        &mut warnings,
                        sink,
                    )
                    .await?;
                let verification_failed = matches!(
                    result,
                    EntryResult::Failed(
                        EntryFailure::WholeFileChecksumMismatch | EntryFailure::BasisChanged
                    )
                );
                if verification_failed && !redo {
                    redo = true;
                    continue;
                }
                break result;
            };
            if matches!(result, EntryResult::Committed) {
                self.committed = true;
                self.record_tree_identity(dest_root, &entry, &mut aliases)
                    .await?;
            }
            results.push((entry.ndx, result));
        }
        // Closing sequence (Q1, NAS 3282): the 4 pre-stats phase markers,
        // sent BEFORE waiting for the echoes; the 5th (the ACK after the
        // SummaryFrame, generator.c:2420) goes out below. With the S
        // dir_flist dones that is S + 5 NDX_DONE in total.
        self.write_data_frame(&[0x00; TREE_PHASE_NDX_DONE_COUNT])
            .await?;
        // Then exactly the echoes still owed: S + 3 minus the counted ones.
        let segments_extra = (segments.len() - 1) as i32;
        while done_echoes < segments_extra + TREE_SENDER_ECHO_EXTRA {
            let ndx = match self.read_tree_ndx(&mut state, sink).await? {
                TreeNdxRead::Ndx(n) => n,
                TreeNdxRead::NoSend(n) => {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "MSG_NO_SEND for file index {n} with no request outstanding"
                    )))
                }
            };
            match classify_tree_ndx(ndx) {
                TreeNdx::Done => done_echoes += 1,
                other => {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "expected NDX_DONE echo, got {other:?}"
                    )))
                }
            }
        }
        // Stats (mandatory), our ACK, the trailing NDX_DONE: the same close
        // rule as the single-file path. The last echo and the summary may
        // share one MSG_DATA frame: what the echo loop left unread is the
        // start of the summary.
        self.summary_seed = std::mem::take(&mut state.buffered);
        self.receive_summary_phase(sink).await?;
        let summary = self.received_summary().cloned().ok_or_else(|| {
            AerorsyncError::invalid_frame("download closed without a SummaryFrame")
        })?;
        if summary.total_size != total_size {
            return Err(AerorsyncError::invalid_frame(format!(
                "total_size mismatch: list says {total_size}, sender summary says {}",
                summary.total_size
            )));
        }
        self.emit_ndx_done_marker().await?;
        self.read_trailing_ndx_done(sink).await?;
        // Directory metadata last, after their children and once the
        // session has completed; the pass takes the guard and releases each
        // directory it sets.
        apply_pending_dirs(
            pending_dirs,
            std::mem::take(&mut widened),
            &mut results,
            &mut warnings,
            self.cancel_handle(),
        )
        .await?;
        Ok(TreeDownloadOutcome {
            results,
            summary,
            io_error: state.io_error,
            warnings,
            remote_end: None,
        })
    }

    /// [`TreeAliases::alias_of`] for `entry`. A name Windows refuses is
    /// never opened or changed, so it is not asked.
    async fn tree_alias_of(
        &self,
        dest_root: &Path,
        entry: &TreeEntry,
        aliases: &TreeAliases,
    ) -> Result<Option<i32>, AerorsyncError> {
        if windows_refuses_name(&entry.entry.path) {
            return Ok(None);
        }
        let local = tree_entry_local_path(dest_root, &entry.entry.path)?;
        aliases
            .alias_of(entry.ndx, &entry.entry.path, &local)
            .await
            .map_err(|e| tree_local_error("cannot tell what this entry's path names:", &local, e))
    }

    /// The checked directory a file or symlink entry goes into
    /// ([`tree_parent`]); `None` for a name Windows cannot hold, which is
    /// never opened.
    async fn tree_entry_parent(
        &self,
        dest_root: &Path,
        entry: &TreeEntry,
        parents: &mut TreeParents,
    ) -> Result<Result<Option<TreeParent>, EntryFailure>, AerorsyncError> {
        if windows_refuses_name(&entry.entry.path) {
            return Ok(Ok(None));
        }
        Ok(tree_parent(dest_root, &entry.entry.path, parents)
            .await?
            .map(Some))
    }

    /// Record the object a committed file or symlink entry left at its
    /// path, for the alias check of the entries after it. An entry that
    /// committed and whose object cannot be read back stops the walk: the
    /// entries after it could otherwise land on it unchecked.
    async fn record_tree_identity(
        &self,
        dest_root: &Path,
        entry: &TreeEntry,
        aliases: &mut TreeAliases,
    ) -> Result<(), AerorsyncError> {
        let local = tree_entry_local_path(dest_root, &entry.entry.path)?;
        match local_identity(&local).await {
            Ok(Some(identity)) => {
                aliases.record(entry.ndx, identity);
                Ok(())
            }
            Ok(None) => Err(tree_local_error(
                "a committed entry is no longer at",
                &local,
                "not found",
            )),
            Err(e) => Err(tree_local_error(
                "cannot read back the committed entry at",
                &local,
                e,
            )),
        }
    }

    /// Send one directory item request: ndx + attrs-only iflags, no
    /// sum_head (Q4: the sender echoes the item back with the same iflags
    /// and no data; the receiver applies only the attributes).
    async fn send_tree_dir_item_request(&mut self, ndx: i32) -> Result<(), AerorsyncError> {
        let mut payload = encode_ndx(ndx, &mut self.outbound_ndx_state);
        payload.extend_from_slice(&encode_item_flags(TREE_DIR_ITEM_IFLAGS));
        self.write_data_frame(&payload).await
    }

    /// Send one file item request: ndx + iflags (+ the xattr request
    /// section when the entry carries attributes and `-X` was negotiated),
    /// then the sum_head. The signatures use the same construction as the
    /// single-file path (block size from the adapter, strong = negotiated
    /// block algo truncated to s2length, see `sign_tree_basis`); a `redo`
    /// signs with full-length sums. With no local baseline the head is all
    /// zeros, exactly like the p9-dl-inc capture.
    async fn send_tree_file_request(
        &mut self,
        dest_root: &Path,
        entry: &TreeEntry,
        parent: Option<&TreeParent>,
        adapter: &dyn crate::aerorsync::engine_adapter::DeltaEngineAdapter,
        redo: bool,
    ) -> Result<SignedBasis, AerorsyncError> {
        use crate::aerorsync::real_wire::{encode_sum_block, encode_sum_head, SumHead};
        let local = tree_entry_local_path(dest_root, &entry.entry.path)?;
        // A name Windows cannot hold has no parent and is never opened:
        // `CON` would read the console.
        let source = match parent {
            Some(parent) => open_tree_basis(dest_root, &local, parent).await?,
            None => None,
        };
        let signed = match source {
            Some((file, len)) if len > 0 => {
                self.sign_tree_basis(file, len, &local, adapter, redo)
                    .await?
            }
            _ => None,
        };
        let (head, sum_blocks, basis) = match signed {
            Some(sig) => {
                let (count, block_length) = (sig.head.count, sig.head.block_length);
                (
                    sig.head,
                    sig.blocks,
                    SignedBasis {
                        source: Some(sig.source),
                        block_size: sig.block_size,
                        count,
                        block_length,
                        strong: sig.strong,
                        strong_len: sig.strong_len,
                        changed: false,
                    },
                )
            }
            None => (
                SumHead {
                    count: 0,
                    block_length: 0,
                    checksum_length: 0,
                    remainder_length: 0,
                },
                Vec::new(),
                SignedBasis {
                    source: None,
                    block_size: 1,
                    count: 0,
                    block_length: 0,
                    strong: Vec::new(),
                    strong_len: 0,
                    changed: false,
                },
            ),
        };
        // X.2b: an entry that carries attributes is requested with
        // ITEM_REPORT_XATTR (measured p10-dl: 0xa100 for entries with a
        // set, 0xa000 for f4 whose set is empty), and the request section
        // rides between the iflags and the sum_head.
        let xattr_pairs: Option<&[XattrPair]> = entry.resolved.xattrs.as_deref();
        let report_xattr = self.negotiated_xattrs && xattr_pairs.is_some_and(|p| !p.is_empty());
        let iflags = if report_xattr {
            TREE_ITEM_IFLAGS | ITEM_REPORT_XATTR
        } else {
            TREE_ITEM_IFLAGS
        };
        let mut payload = encode_ndx(entry.ndx, &mut self.outbound_ndx_state);
        payload.extend_from_slice(&encode_item_flags(iflags));
        if let Some(pairs) = xattr_pairs.filter(|_| report_xattr) {
            payload.extend_from_slice(&encode_xattr_request_section(pairs));
        }
        payload.extend_from_slice(&encode_sum_head(&head));
        for b in &sum_blocks {
            payload.extend_from_slice(&encode_sum_block(b));
        }
        self.write_data_frame(&payload).await?;
        Ok(basis)
    }

    /// Sign the basis `source` (`len` bytes when it was opened, never
    /// more) block by block, with the same construction as the
    /// single-file streaming signer (rolling from the bytes, strong = the
    /// negotiated block algo truncated to s2length), read through a bounded
    /// buffer one block at a time; the signature table, as in the
    /// single-file path, grows with the block count. The s2length is
    /// rsync's for the file and block size ([`signature_s2length`]), or the full
    /// `SUM_LENGTH` for a `redo`, never more than the algo's sum. Returns
    /// the descriptor as the signed basis with its signed length, the block
    /// size, the request's sum_head and blocks and every block's full sum;
    /// `None` when the file cannot be read or comes out empty, which
    /// requests the file without a basis. A cancel stops the signing.
    async fn sign_tree_basis(
        &self,
        mut source: tokio::fs::File,
        len: u64,
        local: &Path,
        adapter: &dyn crate::aerorsync::engine_adapter::DeltaEngineAdapter,
        redo: bool,
    ) -> Result<Option<BasisSignature>, AerorsyncError> {
        use crate::aerorsync::real_wire::{SumBlock, SumHead};
        use tokio::io::AsyncReadExt;
        let block_size = adapter.compute_block_size(len).max(1);
        let strong_algo = self.block_strong_algo();
        let strong_len = self.wire_block_strong(&[], strong_algo).len();
        let s2length = if redo {
            TREE_SUM_LENGTH
        } else {
            signature_s2length(len, block_size as u64)
        }
        .min(i32::try_from(strong_len).unwrap_or(TREE_SUM_LENGTH));
        let mut blocks = Vec::new();
        let mut strong_sums = Vec::new();
        let mut block = Vec::with_capacity(block_size);
        let mut signed: u64 = 0;
        {
            const BASIS_READ_BUFFER: usize = 1024 * 1024;
            let mut limited =
                tokio::io::BufReader::with_capacity(BASIS_READ_BUFFER, (&mut source).take(len));
            loop {
                self.check_cancel("tree basis signatures")?;
                block.clear();
                if (&mut limited)
                    .take(block_size as u64)
                    .read_to_end(&mut block)
                    .await
                    .is_err()
                {
                    return Ok(None);
                }
                if block.is_empty() {
                    break;
                }
                let rolling = crate::aerorsync::delta_engine::RollingChecksum::new(&block).value();
                let strong_wire = self.wire_block_strong(&block, strong_algo);
                let strong = strong_wire[..(s2length as usize).min(strong_wire.len())].to_vec();
                strong_sums.extend_from_slice(&strong_wire);
                blocks.push(SumBlock { rolling, strong });
                signed += block.len() as u64;
                if block.len() < block_size {
                    break;
                }
            }
        }
        if signed == 0 {
            return Ok(None);
        }
        let (Ok(count), Ok(block_length)) =
            (i32::try_from(blocks.len()), i32::try_from(block_size))
        else {
            return Ok(None);
        };
        let head = SumHead {
            count,
            block_length,
            checksum_length: s2length,
            remainder_length: (signed % block_size as u64) as i32,
        };
        Ok(Some(BasisSignature {
            source: FileBaseline::from_file(source, signed, local.to_path_buf()),
            block_size,
            head,
            blocks,
            strong: strong_sums,
            strong_len,
        }))
    }

    /// Read until the echo of `want`: consume its ndx AND its 2-byte
    /// iflags, and return those iflags (the caller needs them to know
    /// whether an out-of-band xattr datum section follows). Segments and
    /// NDX_DONE echoes may arrive in between (a segment is received and
    /// ingested, but its gap dir request is deferred to the main loop; NO
    /// dir_flist done is sent here: the done is tied to the cursor leaving
    /// a dir_flist, not to a segment arriving). Any other item ndx is a
    /// stream error.
    #[allow(clippy::too_many_arguments)]
    async fn wait_tree_echo(
        &mut self,
        want: i32,
        state: &mut TreeListState,
        segments: &mut Vec<DirSegment>,
        total_size: &mut i64,
        done_echoes: &mut i32,
        list_done: &mut bool,
        options: &TreeDownloadOptions,
        sink: &mut dyn EventSink,
    ) -> Result<Option<u16>, AerorsyncError> {
        use crate::aerorsync::real_wire::decode_item_flags;
        loop {
            // A `MSG_NO_SEND` accepted mid-segment: the echo for `want`
            // never arrives, the sender moved to the next request.
            if state.not_sent {
                state.not_sent = false;
                state.awaiting_file_echo = None;
                return Ok(None);
            }
            let ndx = match self.read_tree_ndx(state, sink).await? {
                TreeNdxRead::Ndx(n) => n,
                TreeNdxRead::NoSend(_) => {
                    state.awaiting_file_echo = None;
                    return Ok(None);
                }
            };
            match classify_tree_ndx(ndx) {
                TreeNdx::Item(n) if n == want => {
                    // consume the echo's iflags too
                    loop {
                        self.check_cancel("tree echo iflags")?;
                        if state.buffered.len() >= 2 {
                            match decode_item_flags(&state.buffered) {
                                Ok((iflags, c)) => {
                                    state.buffered.drain(..c);
                                    return Ok(Some(iflags));
                                }
                                Err(e) => return Err(map_realwire_error(e, "tree echo iflags")),
                            }
                        }
                        let p = self.next_data_frame(sink).await?;
                        state.buffered.extend_from_slice(&p);
                    }
                }
                TreeNdx::Item(n) => {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "item ndx {n} echoed while waiting for {want}"
                    )))
                }
                TreeNdx::Done => *done_echoes += 1,
                TreeNdx::Segment { .. } => {
                    let seg = self
                        .receive_tree_segment(ndx, state, options.limits, sink)
                        .await?;
                    ingest_segment(&seg, total_size);
                    segments.push(seg);
                }
                TreeNdx::FlistEof => {
                    // the whole list may arrive before the first item echo
                    // (lookahead): mark it and keep waiting for the echo
                    *list_done = true;
                }
                TreeNdx::DelStats => return Err(del_stats_unexpected()),
            }
        }
    }

    /// Read the next ndx off the wire into `state.buffered` first.
    /// A `MSG_NO_SEND` is returned to the caller when it names the index
    /// whose echo is awaited (`state.awaiting_file_echo`); with no request
    /// outstanding, or for any other index, it is a protocol violation.
    async fn read_tree_ndx(
        &mut self,
        state: &mut TreeListState,
        sink: &mut dyn EventSink,
    ) -> Result<TreeNdxRead, AerorsyncError> {
        loop {
            self.check_cancel("tree download ndx")?;
            if !state.buffered.is_empty() {
                match decode_ndx(&state.buffered, &mut self.inbound_ndx_state) {
                    Ok((n, consumed)) => {
                        state.buffered.drain(..consumed);
                        return Ok(TreeNdxRead::Ndx(n));
                    }
                    Err(RealWireError::NdxTruncated { .. }) => {}
                    Err(other) => return Err(map_realwire_error(other, "tree download ndx")),
                }
            }
            match self.next_tree_data_frame(sink).await? {
                TreeFrame::Data(payload) => state.buffered.extend_from_slice(&payload),
                TreeFrame::NoSend(n) => {
                    return match state.awaiting_file_echo {
                        Some(w) if u32::try_from(w) == Ok(n) => Ok(TreeNdxRead::NoSend(w)),
                        _ => Err(AerorsyncError::invalid_frame(format!(
                            "MSG_NO_SEND for file index {n} with no such request outstanding"
                        ))),
                    };
                }
            }
        }
    }

    /// Serve a directory entry: make it (or keep the one there), then
    /// [`prepare_tree_dir`] with what this step saw there. The result, and
    /// the identity of the prepared directory for the alias check of the
    /// entries after it.
    #[allow(clippy::too_many_arguments)]
    async fn serve_tree_dir(
        &mut self,
        dest_root: &Path,
        entry: &TreeEntry,
        options: &TreeDownloadOptions,
        pending_dirs: &mut Vec<PendingDir>,
        widened: &mut WidenedDirs,
        warnings: &mut Vec<String>,
        parents: &mut TreeParents,
    ) -> Result<(EntryResult, Option<LocalIdentity>), AerorsyncError> {
        let local = tree_entry_local_path(dest_root, &entry.entry.path)?;
        if windows_refuses_name(&entry.entry.path) {
            return Ok((EntryResult::Failed(EntryFailure::NameUnrepresentable), None));
        }
        ensure_no_symlink_parents(dest_root, &local).await?;
        let follow = local == dest_root;
        let mut existed = false;
        // What this step found or made: the preparation acts only on that
        // directory, opened by path and checked against it. A directory
        // made here is read right after the mkdir, through its parent's
        // handle, since `std` has no mkdir that returns a handle: another
        // directory put at its name in that gap is taken for it, and is
        // then given only the bits a made directory gets.
        let seen = if follow {
            // `.` is the download root the user chose: a symlink to a
            // directory there is followed, as rsync's chdir into the
            // destination does, and never replaced.
            match tokio::fs::metadata(&local).await {
                Ok(meta) if meta.is_dir() => {
                    existed = true;
                    meta
                }
                Ok(_) => {
                    return Ok((
                        EntryResult::Failed(EntryFailure::NotADirectoryLocally),
                        None,
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if tokio::fs::create_dir(&local).await.is_err() {
                        return Ok((EntryResult::Failed(EntryFailure::LocalIo), None));
                    }
                    match tokio::fs::metadata(&local).await {
                        Ok(meta) => meta,
                        Err(_) => return Ok((EntryResult::Failed(EntryFailure::LocalIo), None)),
                    }
                }
                Err(_) => return Ok((EntryResult::Failed(EntryFailure::LocalIo), None)),
            }
        } else {
            // Made or found in the directory its parent entry prepared,
            // through the handle checked against it, as a file is: a parent
            // replaced at its path never receives this directory.
            let parent = match tree_parent(dest_root, &entry.entry.path, parents).await? {
                Ok(parent) => parent,
                Err(failure) => return Ok((EntryResult::Failed(failure), None)),
            };
            let Some(name) = local.file_name().map(std::ffi::OsStr::to_os_string) else {
                return Ok((EntryResult::Failed(EntryFailure::LocalIo), None));
            };
            let (dir, shown) = (std::sync::Arc::clone(&parent.dir), local.clone());
            let (made, more) = tokio::task::spawn_blocking(move || {
                let mut more = Vec::new();
                let made = make_tree_dir_in(&dir, &name, &shown, &mut more);
                (made, more)
            })
            .await
            .map_err(|e| AerorsyncError::invalid_frame(format!("directory creation: {e}")))?;
            warnings.extend(more);
            match made {
                Ok((meta, found)) => {
                    existed = found;
                    meta
                }
                Err(failure) => return Ok((EntryResult::Failed(failure), None)),
            }
        };
        let meta = DirMetadata {
            access_acl: entry
                .resolved
                .acl_access
                .clone()
                .filter(|_| options.preserve_acls),
            default_acl: entry
                .resolved
                .acl_default
                .clone()
                .filter(|_| options.preserve_acls),
            xattrs: entry
                .resolved
                .xattrs
                .clone()
                .filter(|pairs| options.preserve_xattrs && !pairs.is_empty()),
            fail_on_metadata_loss: options.fail_on_metadata_loss,
        };
        let (ndx, mode, mtime, mtime_nsec) = (
            entry.ndx,
            entry.entry.mode,
            entry.entry.mtime,
            entry.entry.mtime_nsec,
        );
        let prepared = tokio::task::spawn_blocking(move || {
            prepare_tree_dir(
                local, follow, existed, seen, ndx, mode, mtime, mtime_nsec, meta,
            )
        })
        .await
        .map_err(|e| AerorsyncError::invalid_frame(format!("directory preparation: {e}")))?;
        widened.absorb(prepared.widened);
        pending_dirs.extend(prepared.pending);
        warnings.extend(prepared.warning);
        Ok((prepared.result, prepared.identity))
    }

    /// Serve a symlink entry: never followed, target validated against the
    /// download root, lexically and then resolved through the destination
    /// ([`tree_symlink_resolves_inside`]); an unsafe target is
    /// Failed(UnsafeSymlink) and the walk continues (rsync --safe-links
    /// behaviour). The link gets its own modification time.
    async fn serve_tree_symlink(
        &mut self,
        dest_root: &Path,
        entry: &TreeEntry,
        parent: Option<&TreeParent>,
        options: &TreeDownloadOptions,
        warnings: &mut Vec<String>,
    ) -> Result<EntryResult, AerorsyncError> {
        let local = tree_entry_local_path(dest_root, &entry.entry.path)?;
        if windows_refuses_name(&entry.entry.path) {
            return Ok(EntryResult::Failed(EntryFailure::NameUnrepresentable));
        }
        ensure_no_symlink_parents(dest_root, &local).await?;
        let Some(parent) = parent else {
            return Ok(EntryResult::Failed(EntryFailure::LocalIo));
        };
        let Some(target_bytes) = entry.entry.symlink_target.as_deref() else {
            return Ok(EntryResult::Failed(EntryFailure::LocalIo));
        };
        let Ok(target) = std::str::from_utf8(target_bytes) else {
            return Ok(EntryResult::Failed(EntryFailure::LocalIo));
        };
        let rel = local.strip_prefix(dest_root).unwrap_or(&local);
        #[cfg(unix)]
        {
            if !tree_symlink_target_is_safe(rel, target) {
                return Ok(EntryResult::Failed(EntryFailure::UnsafeSymlink));
            }
            let (root, at, to) = (
                dest_root.to_path_buf(),
                rel.to_path_buf(),
                target.to_owned(),
            );
            let inside =
                tokio::task::spawn_blocking(move || tree_symlink_resolves_inside(&root, &at, &to))
                    .await
                    .unwrap_or(false);
            if !inside {
                return Ok(EntryResult::Failed(EntryFailure::UnsafeSymlink));
            }
            let placed = place_tree_symlink(target, &local, &parent.dir).await;
            if placed != EntryResult::Committed {
                return Ok(placed);
            }
            let Some(name) = local.file_name() else {
                return Ok(placed);
            };
            // As rsync: a link that cannot be dated is a warning, unless the
            // caller asked for no metadata loss.
            let dated = crate::aerorsync::delta_transport_impl::set_symlink_times_at(
                &*parent.dir,
                Path::new(name),
                entry.entry.mtime,
                entry.entry.mtime_nsec.unwrap_or(0),
            );
            if dated.applied() {
                return Ok(placed);
            }
            if options.fail_on_metadata_loss {
                return Ok(EntryResult::Failed(EntryFailure::MetadataNotApplied));
            }
            warnings.push(format!(
                "{}: the link's modification time was not set",
                local.display()
            ));
            Ok(placed)
        }
        #[cfg(not(unix))]
        {
            let _ = (rel, target, parent, options, warnings);
            Ok(EntryResult::Failed(EntryFailure::LocalIo))
        }
    }

    /// Serve one regular file whose echo ndx + iflags were just consumed:
    /// when the echoed iflags carry `ITEM_REPORT_XATTR` the sender's
    /// out-of-band xattr datum section follows (before the sum_head), then
    /// the delta is read from `state.buffered` (C1: bytes past the entry
    /// stay there), written through a `StreamingAtomicWriter`, verified
    /// against the whole-file checksum (step 3 helper), then finalized.
    #[allow(clippy::too_many_arguments)]
    async fn serve_tree_file(
        &mut self,
        dest_root: &Path,
        entry: &TreeEntry,
        parent: Option<&TreeParent>,
        mut basis: SignedBasis,
        echo_iflags: u16,
        options: &TreeDownloadOptions,
        state: &mut TreeListState,
        warnings: &mut Vec<String>,
        sink: &mut dyn EventSink,
    ) -> Result<EntryResult, AerorsyncError> {
        let local = tree_entry_local_path(dest_root, &entry.entry.path)?;
        // A name Windows cannot hold is never touched: its delta is read
        // and counted, nothing is written.
        let refused_name = windows_refuses_name(&entry.entry.path);
        if !refused_name {
            ensure_no_symlink_parents(dest_root, &local).await?;
        }
        let file_checksum_len = self.negotiated_file_checksum_len()?;
        // The delta grammar follows the session's negotiated compression
        // (the same state the single-file path reads), never the test argv.
        let compression = self.literal_compression();
        let grammar = tree_delta_grammar(&compression);
        let mut xattr_pairs = if options.preserve_xattrs {
            entry.resolved.xattrs.clone()
        } else {
            None
        };
        // X.2b: on the sender's stream the out-of-band xattr datum section
        // sits between the echoed iflags and the sum_head (measured,
        // 06-xattr-oob-wire-evidence.md §2; sender.c writes it right after
        // write_ndx_and_attrs). Consume it whenever the echo carries the
        // bit; the values fold into the entry's pairs, MD5-verified.
        if self.negotiated_xattrs && echo_iflags & ITEM_REPORT_XATTR != 0 {
            match xattr_pairs.as_mut() {
                Some(pairs) => loop {
                    self.check_cancel("tree file xattr oob")?;
                    if !state.buffered.is_empty() {
                        // Resolve into a candidate so a truncated record
                        // cannot leave an earlier one half-resolved.
                        let mut candidate = pairs.clone();
                        match resolve_xattr_datum_section(&state.buffered, &mut candidate) {
                            Ok(consumed) => {
                                state.buffered.drain(..consumed);
                                *pairs = candidate;
                                break;
                            }
                            Err(RealWireError::TruncatedBuffer { .. }) => {}
                            Err(e) => return Err(map_realwire_error(e, "tree file xattr oob")),
                        }
                    }
                    let p = self.next_data_frame(sink).await?;
                    state.buffered.extend_from_slice(&p);
                },
                None => loop {
                    // No -X locally: skip the section without applying it.
                    self.check_cancel("tree file xattr oob skip")?;
                    if !state.buffered.is_empty() {
                        match decode_varint(&state.buffered) {
                            Ok((skip, c)) => {
                                if skip == 0 {
                                    state.buffered.drain(..c);
                                    break;
                                }
                                // One record = skip + len + datum; commit the
                                // drain only when the whole record is in the
                                // buffer, so a frame-straddling datum just
                                // pulls another frame.
                                match decode_varint(&state.buffered[c..]) {
                                    Ok((len, c2))
                                        if len >= 0
                                            && state.buffered.len() >= c + c2 + len as usize =>
                                    {
                                        state.buffered.drain(..c + c2 + len as usize);
                                        // The next record, the terminator and
                                        // the file's answer may already be
                                        // buffered: parse them before asking
                                        // for a frame the sender owes nothing.
                                        continue;
                                    }
                                    Ok((len, _)) if len < 0 => {
                                        return Err(AerorsyncError::invalid_frame(
                                            "tree xattr oob negative datum length",
                                        ));
                                    }
                                    _ => {}
                                }
                            }
                            Err(RealWireError::TruncatedBuffer { .. }) => {}
                            Err(e) => return Err(map_realwire_error(e, "tree xattr oob skip")),
                        }
                    }
                    let p = self.next_data_frame(sink).await?;
                    state.buffered.extend_from_slice(&p);
                },
            }
        }
        // The sender's answer carries the sum_head of the request after the
        // iflags (already consumed by wait_tree_echo): the echo must name
        // the blocks the request signed, and the copy tokens are checked
        // against the request's own count.
        loop {
            self.check_cancel("tree file sum_head")?;
            if !state.buffered.is_empty() {
                match crate::aerorsync::real_wire::decode_sum_head(&state.buffered) {
                    Ok((head, consumed)) => {
                        state.buffered.drain(..consumed);
                        check_sum_head_echo("tree file", basis.count, basis.block_length, &head)?;
                        break;
                    }
                    Err(RealWireError::TruncatedBuffer { .. }) => {}
                    Err(e) => return Err(map_realwire_error(e, "tree file sum_head")),
                }
            }
            let p = self.next_data_frame(sink).await?;
            state.buffered.extend_from_slice(&p);
        }
        // The single-file incremental decoders: each frame is fed once and
        // decoded from where the last one stopped, and literals are
        // decompressed one bounded step at a time through the session's
        // zstd context. What the delta builds goes straight to a temporary
        // file next to the target, in slices, with the whole-file hash
        // alongside, so the receiver holds one slice and the signed basis,
        // never the file: past the announced size the bytes are only
        // counted and the stream is still read to its end, so a file that
        // grew on the sender fails this entry only (SizeMismatch), as
        // rsync's own receiver goes on.
        let stream_grammar = match grammar {
            TreeDeltaGrammar::Compressed => DeltaStreamGrammar::Compressed,
            TreeDeltaGrammar::Raw => DeltaStreamGrammar::Raw,
        };
        let announced = u64::try_from(entry.entry.size).unwrap_or(0);
        let mut out = TreeFileSink::open(
            (!refused_name)
                .then_some(local.as_path())
                .zip(parent.map(|p| std::sync::Arc::clone(&p.dir))),
            announced,
            self.file_checksum_kind().ok().map(|k| k.streaming_hasher()),
        )
        .await;
        let mut decoder =
            DeltaStreamDecoder::new(stream_grammar, file_checksum_len, Some(basis.count));
        decoder.feed(&std::mem::take(&mut state.buffered));
        let mut receive = DeltaReceiveDecoder::with_zstd(compression, state.zstd_rx.take());
        let strong_of = self.block_strong_fn();
        let decoded: Result<(), AerorsyncError> = async {
            loop {
                self.check_cancel("tree file delta")?;
                match decoder.next_op() {
                    Ok(Some(op)) => {
                        receive.push(op)?;
                        write_tree_engine_ops(&mut receive, &mut basis, &mut out, &strong_of)
                            .await?;
                    }
                    Ok(None) => break,
                    Err(RealWireError::DeltaTokenTruncated { .. })
                    | Err(RealWireError::TruncatedBuffer { .. }) => {
                        let p = self.next_data_frame(sink).await?;
                        decoder.feed(&p);
                    }
                    Err(e) => return Err(map_realwire_error(e, "tree file delta")),
                }
            }
            // Close the trailing literal run, the receive decoder's
            // contract. With a per-file deflate decoder (rsync resets its
            // inflater at every file, token.c:522) a sync-flushed run has
            // already given all its plaintext, so nothing new comes here.
            receive.finish();
            write_tree_engine_ops(&mut receive, &mut basis, &mut out, &strong_of).await
        }
        .await;
        state.zstd_rx = receive.into_zstd();
        if let Err(e) = decoded {
            out.discard().await;
            return Err(e);
        }
        let file_checksum = decoder.file_checksum().to_vec();
        state.buffered = decoder.take_leftover();
        // Every copy is read: the basis is closed before anything replaces
        // the local file (Windows refuses to replace a file still open).
        let basis_changed = basis.changed;
        drop(basis);
        if refused_name {
            out.discard().await;
            return Ok(EntryResult::Failed(EntryFailure::NameUnrepresentable));
        }
        let received = out.produced;
        if received != announced || i64::try_from(received).ok() != Some(entry.entry.size) {
            out.discard().await;
            return Ok(EntryResult::Failed(EntryFailure::SizeMismatch {
                announced: entry.entry.size,
                received,
            }));
        }
        if basis_changed {
            out.discard().await;
            return Ok(EntryResult::Failed(EntryFailure::BasisChanged));
        }
        let Some((writer, actual)) = out.finish().await else {
            return Ok(EntryResult::Failed(EntryFailure::LocalIo));
        };
        // Whole-file verify before finalize (step 3 helper, unseeded).
        let algo = self.effective_checksum_algo();
        let decision = crate::aerorsync::delta_transport_impl::decide_whole_file_checksum(
            algo,
            Some(&file_checksum),
            actual.as_deref(),
        );
        use crate::aerorsync::delta_transport_impl::WholeFileChecksumDecision as D;
        match decision {
            D::Match | D::Absent => {}
            D::Mismatch => {
                crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
                return Ok(EntryResult::Failed(EntryFailure::WholeFileChecksumMismatch));
            }
            D::Unverifiable => {
                crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
                return Err(AerorsyncError::invalid_frame(
                    "tree file has a checksum but no resolved algorithm; refusing unverified",
                ));
            }
        }
        // Checked once more right before the publish: a directory put at
        // the parent's path while the delta was read is not the one this
        // entry goes into. The rename would go through the handle, into
        // the prepared directory, but the entry would not be at its path;
        // it is not published, the temporary is removed through the
        // handle, and what replaced the directory is left as it is.
        if let Some(parent) = parent {
            if !parent.still_at_path().await {
                crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
                return Ok(EntryResult::Failed(EntryFailure::DirectoryReplaced));
            }
        }
        // The pairs as resolved above (the OOB section may have filled in
        // the over-threshold values).
        let xattrs = xattr_pairs;
        let acls = writer_acls(&entry.resolved, options.preserve_acls);
        match writer
            .finalize(
                Some(entry.entry.mode),
                Some((
                    entry.entry.mtime,
                    entry.entry.mtime_nsec.unwrap_or(0) as u32,
                )),
                xattrs,
                acls,
                options.fail_on_metadata_loss,
            )
            .await
        {
            Ok(lost) => {
                warnings.extend(lost);
                Ok(EntryResult::Committed)
            }
            Err(_) => Ok(EntryResult::Failed(EntryFailure::LocalIo)),
        }
    }
}

/// Which delta grammar the sender uses in this session. The choice comes
/// from the negotiated compression alone, read through
/// `AerorsyncDriver::literal_compression`, never from test argv: with a
/// negotiated compressor the tokens follow the compressed grammar; without
/// compression the tokens are raw int32 LE (`simple_send_token`: `0` end,
/// `> 0` literal of that many bytes, `< 0` block match `-(tag + 1)`, as
/// measured on the b0c0 no-`-z` captures). A compressor this client cannot
/// decode (`zlib`, `lz4`) still makes the sender use the compressed grammar
/// (`token.c` `send_token`), so it maps to `Compressed` and fails on its
/// first literal with a named error. Both are read by the single-file
/// incremental decoder, `DeltaStreamDecoder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeDeltaGrammar {
    Compressed,
    Raw,
}

/// Bytes gathered before one write to the temporary file of a tree file.
const TREE_WRITE_SLICE: usize = 256 * 1024;

/// Where one tree file's delta output goes as it is decoded: the
/// temporary file next to the target, fed in slices of about
/// [`TREE_WRITE_SLICE`] bytes, and the whole-file hash. Past the announced
/// size, or once the temporary file cannot be opened or written, the
/// bytes are only counted, so the delta can still be read to its end.
struct TreeFileSink {
    writer: Option<crate::aerorsync::streaming_writer::StreamingAtomicWriter>,
    hasher: Option<FileChecksumHasher>,
    pending: Vec<u8>,
    produced: u64,
    announced: u64,
}

impl TreeFileSink {
    /// With no `target` the bytes are only counted. With one, the file's
    /// path and the handle on the directory it is in, the temporary is
    /// made, published and removed through that handle
    /// ([`StreamingAtomicWriter::create_exclusive_in`]).
    async fn open(
        target: Option<(&Path, std::sync::Arc<cap_std::fs::Dir>)>,
        announced: u64,
        hasher: Option<FileChecksumHasher>,
    ) -> Self {
        // The peer names every file of the tree, so a deterministic
        // `<name>.aerotmp` can be another entry of this download or a file
        // of the user's: the temporary is one this writer creates.
        let writer = match target {
            Some((local, dir)) => {
                crate::aerorsync::streaming_writer::StreamingAtomicWriter::create_exclusive_in(
                    dir, local,
                )
                .await
                .ok()
            }
            None => None,
        };
        Self {
            writer,
            hasher,
            pending: Vec::new(),
            produced: 0,
            announced,
        }
    }

    /// Whether `len` more bytes take the file past its announced size,
    /// where it fails `SizeMismatch` whatever those bytes are.
    fn passes_announced(&self, len: u64) -> bool {
        self.produced.saturating_add(len) > self.announced
    }

    /// Count `len` bytes past the announced size without producing them:
    /// the file already fails, so nothing is read, hashed or kept.
    fn count_past_announced(&mut self, len: u64) {
        self.produced = self.produced.saturating_add(len);
        self.pending = Vec::new();
    }

    async fn put(&mut self, bytes: &[u8]) {
        self.produced = self.produced.saturating_add(bytes.len() as u64);
        if self.produced > self.announced {
            self.pending = Vec::new();
            return;
        }
        if self.writer.is_none() {
            return;
        }
        if let Some(hasher) = self.hasher.as_mut() {
            hasher.update(bytes);
        }
        self.pending.extend_from_slice(bytes);
        if self.pending.len() >= TREE_WRITE_SLICE {
            self.write_pending().await;
        }
    }

    /// `len` bytes that cannot be produced: counted, and the file fails
    /// (its temporary is dropped now).
    async fn lose(&mut self, len: u64) {
        self.produced = self.produced.saturating_add(len);
        self.pending = Vec::new();
        if let Some(writer) = self.writer.take() {
            crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
        }
    }

    async fn write_pending(&mut self) {
        use tokio::io::AsyncWriteExt;
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        if writer.write_all(&self.pending).await.is_err() {
            if let Some(writer) = self.writer.take() {
                crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
            }
        }
        self.pending.clear();
    }

    /// The temporary file, flushed, and the whole-file digest; `None`
    /// when the file could not be opened or written (its temporary is
    /// already gone).
    async fn finish(
        mut self,
    ) -> Option<(
        crate::aerorsync::streaming_writer::StreamingAtomicWriter,
        Option<Vec<u8>>,
    )> {
        use tokio::io::AsyncWriteExt;
        self.write_pending().await;
        let mut writer = self.writer.take()?;
        if writer.flush().await.is_err() {
            crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
            return None;
        }
        Some((writer, self.hasher.map(FileChecksumHasher::finish)))
    }

    async fn discard(mut self) {
        if let Some(writer) = self.writer.take() {
            crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
        }
    }
}

/// Write every engine op the receive decoder can produce now: a copy is
/// the block of the signed basis it names (the decoder already refused a
/// token outside the signed blocks), a literal its plaintext. A copied
/// block is checked against the strong sum sent for it (`strong_of`
/// computes the session's block strong sum): a block the basis no longer
/// gives back as it was signed (the file changed or shrank in place)
/// marks the basis changed and fails the file, its length still counted,
/// and the stream goes on; the later copies of that file are counted
/// without reading the basis. A copy that takes the file past its
/// announced size is counted the same way, never read or hashed: the file
/// fails `SizeMismatch` whatever the block holds, and a run of copy tokens
/// must not turn into that much local read work. A read error other than
/// a short read fails the file as a local I/O error, the basis not marked
/// changed.
async fn write_tree_engine_ops(
    receive: &mut DeltaReceiveDecoder,
    basis: &mut SignedBasis,
    out: &mut TreeFileSink,
    strong_of: &(dyn Fn(&[u8]) -> Vec<u8> + Sync),
) -> Result<(), AerorsyncError> {
    while let Some(op) = receive.next_engine_op()? {
        match op {
            EngineDeltaOp::CopyBlock(index) => {
                let block_size = basis.block_size;
                let Some(source) = basis.source.as_mut() else {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "tree file copy token {index} without a signed basis"
                    )));
                };
                let start = u64::from(index).saturating_mul(block_size as u64);
                let nominal = source.len().saturating_sub(start).min(block_size as u64);
                if nominal == 0 {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "tree file copy token {index} is outside the signed basis"
                    )));
                }
                if out.passes_announced(nominal) {
                    out.count_past_announced(nominal);
                    continue;
                }
                if basis.changed {
                    // The file already failed: its remaining copies are
                    // only counted, never read or hashed.
                    out.lose(nominal).await;
                    continue;
                }
                note_tree_basis_read();
                let at = (index as usize).saturating_mul(basis.strong_len);
                let signed = basis.strong.get(at..at.saturating_add(basis.strong_len));
                match source.read_block(index, block_size as u32).await {
                    Ok(block)
                        if block.len() as u64 == nominal
                            && signed.is_some_and(|sum| strong_of(&block) == sum) =>
                    {
                        out.put(&block).await
                    }
                    Ok(_) => {
                        basis.changed = true;
                        out.lose(nominal).await
                    }
                    Err(e) => {
                        basis.changed |= e.kind() == std::io::ErrorKind::UnexpectedEof;
                        out.lose(nominal).await
                    }
                }
            }
            EngineDeltaOp::Literal(bytes) => out.put(&bytes).await,
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Basis blocks the copy path read on this thread. Test-only, per
    /// thread so parallel tests do not see each other's reads.
    static TREE_BASIS_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_tree_basis_read() {
    TREE_BASIS_READS.with(|c| c.set(c.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn note_tree_basis_read() {}

/// This thread's basis block reads since the last reset, which it does.
#[cfg(test)]
pub(crate) fn take_tree_basis_reads() -> u64 {
    TREE_BASIS_READS.with(|c| c.replace(0))
}

/// The [`TreeDeltaGrammar`] of a session that negotiated `compression`.
pub(crate) fn tree_delta_grammar(compression: &LiteralCompression) -> TreeDeltaGrammar {
    match compression {
        LiteralCompression::None => TreeDeltaGrammar::Raw,
        LiteralCompression::Zstd
        | LiteralCompression::Deflate
        | LiteralCompression::Unsupported(_) => TreeDeltaGrammar::Compressed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aerorsync::events::CollectingSink;
    use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
    use crate::aerorsync::real_wire::{
        decode_ndx, encode_file_list_entry, encode_file_list_terminator,
        encode_file_list_terminator_with_io_error, encode_ndx, encode_server_preamble,
        FileListDecodeOptions, MuxHeader, MuxTag, NdxState, ServerPreamble,
    };
    use crate::aerorsync::remote_command::RemoteCommandSpec;
    use crate::aerorsync::transport::CancelHandle;
    use crate::aerorsync::types::SessionRole;

    const XMIT_SAME_UID: u32 = 0x0008;
    const XMIT_SAME_GID: u32 = 0x0010;
    const XMIT_LONG_NAME: u32 = 0x0040;
    const XMIT_SAME_TIME: u32 = 0x0080;

    fn sample_entry(path: &str) -> FileListEntry {
        FileListEntry {
            flags: XMIT_LONG_NAME | XMIT_SAME_UID | XMIT_SAME_GID | XMIT_SAME_TIME,
            path: path.as_bytes().to_vec(),
            size: 4096,
            mtime: 0,
            mtime_nsec: None,
            mode: 0o100_644,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: Vec::new(),
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        }
    }

    fn opts() -> FileListDecodeOptions {
        FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            always_checksum: false,
            csum_len: 16,
            preserve_uid: true,
            preserve_gid: true,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: true,
            preserve_specials: true,
            safe_file_list: false,
            require_utf8_names: false,
        }
    }

    fn mux_frame(payload: &[u8]) -> Vec<u8> {
        let header = MuxHeader {
            tag: MuxTag::Data,
            length: payload.len() as u32,
        };
        let mut out = Vec::with_capacity(4 + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(payload);
        out
    }

    /// A driver on a mock whose inbound stream is `preamble + frames`.
    async fn tree_driver(
        inbound: Vec<u8>,
        compat_flags: i32,
    ) -> AerorsyncDriver<MockRemoteShellTransport> {
        let mut preamble = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags,
            checksum_algos: "xxh128".to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0x1234_5678,
            consumed: 0,
        });
        preamble.extend_from_slice(&inbound);
        let cfg = MockTransportConfig::healthy_download().with_raw_inbound(preamble);
        let mut d = AerorsyncDriver::new(MockRemoteShellTransport::new(cfg), CancelHandle::inert());
        d.session_role = Some(SessionRole::Receiver);
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_download("/remote/target"))
            .await
            .unwrap();
        d.perform_preamble_exchange(31, "xxh128", "none")
            .await
            .unwrap();
        // the hand-built lists below carry no per-entry checksum
        d.file_list_checksum_enabled = false;
        d
    }

    /// C1: the initial list must stop at its end-of-list and leave any
    /// following bytes (here an item ndx) unread in the state. Red with
    /// the old shape that kept reading the next ndx inside the call.
    #[tokio::test]
    async fn initial_list_leaves_the_next_ndx_unread_in_the_state() {
        let o = opts();
        let mut payload =
            encode_file_list_entry(&sample_entry("a.txt"), &o, &mut FileListCodecState::new());
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        // one item ndx right after the terminator, in the SAME frame
        payload.extend_from_slice(&encode_ndx(0, &mut NdxState::new()));
        let mut d = tree_driver(mux_frame(&payload), 0x80 | CF_INC_RECURSE).await;
        let start = d
            .receive_initial_tree_list(TreeListLimits::default(), &mut CollectingSink::default())
            .await
            .expect("the initial list decodes");
        assert_eq!(start.initial.entries.len(), 1);
        assert_eq!(start.initial.dir_ndx, None);
        assert_eq!(
            start.initial.ndx_start, 1,
            "inc-recursive sessions start at ndx 1"
        );
        assert!(
            !start.state.buffered.is_empty(),
            "the item ndx must stay unread"
        );
        let mut ndx_state = NdxState::new();
        let (ndx, _) = decode_ndx(&start.state.buffered, &mut ndx_state).unwrap();
        assert_eq!(classify_tree_ndx(ndx), TreeNdx::Item(0));
    }

    /// flist.c:3221-3225 (NAS 3291, Q7): the basename "." (the implied top
    /// dir) always sorts first. No frozen capture carries it, so this test
    /// pins the rule.
    #[test]
    fn dot_basename_sorts_first() {
        let mut dot = sample_entry(".");
        dot.mode = 0o040_775;
        let file = sample_entry("a.txt");
        let mut zdir = sample_entry("z");
        zdir.mode = 0o040_775;
        assert_eq!(flist_entry_cmp(&dot, &file), std::cmp::Ordering::Less);
        assert_eq!(flist_entry_cmp(&dot, &zdir), std::cmp::Ordering::Less);
        assert_eq!(flist_entry_cmp(&file, &dot), std::cmp::Ordering::Greater);
        let mut v = [zdir, file, dot];
        v.sort_by(flist_entry_cmp);
        assert_eq!(v[0].path, b".");
        assert_eq!(v[1].path, b"a.txt");
        assert_eq!(v[2].path, b"z");
    }

    /// The order of a whole noinc list is rsync's: the expected sequence is
    /// the output of rsync 3.2.7's own `f_name_cmp` (flist.c:3204-3317,
    /// compiled unchanged into a qsort harness), over a tree whose names
    /// put a byte below `/` (space, `!`, `+`, `-`, `.`) after a shared
    /// prefix, at the top and inside dirnames. The per-component key this
    /// replaced sorted the directory `foo` before the directory `foo.bar`;
    /// rsync compares `foo/` with `foo.`, so `foo.bar` comes first.
    #[test]
    fn the_list_sorts_like_rsyncs_f_name_cmp() {
        const RSYNC_ORDER: &[&str] = &[
            "d:.",
            "f:A",
            "f:_x",
            "f:a!",
            "f:a+",
            "f:a-b",
            "f:ab",
            "f:a~",
            "f:cafe",
            "f:foo.txt",
            "f:foo0",
            "d:a b",
            "f:a b/x",
            "f:a b/x y",
            "f:a b/x-y",
            "f:a b/x.y",
            "d:a b/s-t",
            "f:a b/s-t/leaf",
            "f:a b/s-t/leaf.z",
            "d:a b/s.t",
            "f:a b/s.t/leaf",
            "f:a b/s.t/leaf.z",
            "d:a b/s",
            "f:a b/s/leaf",
            "f:a b/s/leaf.z",
            "d:a.b",
            "f:a.b/x",
            "f:a.b/x y",
            "f:a.b/x-y",
            "f:a.b/x.y",
            "d:a.b/s-t",
            "f:a.b/s-t/leaf",
            "f:a.b/s-t/leaf.z",
            "d:a.b/s.t",
            "f:a.b/s.t/leaf",
            "f:a.b/s.t/leaf.z",
            "d:a.b/s",
            "f:a.b/s/leaf",
            "f:a.b/s/leaf.z",
            "d:a",
            "f:a/x",
            "f:a/x y",
            "f:a/x-y",
            "f:a/x.y",
            "d:a/s-t",
            "f:a/s-t/leaf",
            "f:a/s-t/leaf.z",
            "d:a/s.t",
            "f:a/s.t/leaf",
            "f:a/s.t/leaf.z",
            "d:a/s",
            "f:a/s/leaf",
            "f:a/s/leaf.z",
            "d:café",
            "f:café/x",
            "f:café/x y",
            "f:café/x-y",
            "f:café/x.y",
            "d:café/s-t",
            "f:café/s-t/leaf",
            "f:café/s-t/leaf.z",
            "d:café/s.t",
            "f:café/s.t/leaf",
            "f:café/s.t/leaf.z",
            "d:café/s",
            "f:café/s/leaf",
            "f:café/s/leaf.z",
            "d:foo-bar",
            "f:foo-bar/x",
            "f:foo-bar/x y",
            "f:foo-bar/x-y",
            "f:foo-bar/x.y",
            "d:foo-bar/s-t",
            "f:foo-bar/s-t/leaf",
            "f:foo-bar/s-t/leaf.z",
            "d:foo-bar/s.t",
            "f:foo-bar/s.t/leaf",
            "f:foo-bar/s.t/leaf.z",
            "d:foo-bar/s",
            "f:foo-bar/s/leaf",
            "f:foo-bar/s/leaf.z",
            "d:foo.bar",
            "f:foo.bar/x",
            "f:foo.bar/x y",
            "f:foo.bar/x-y",
            "f:foo.bar/x.y",
            "d:foo.bar/s-t",
            "f:foo.bar/s-t/leaf",
            "f:foo.bar/s-t/leaf.z",
            "d:foo.bar/s.t",
            "f:foo.bar/s.t/leaf",
            "f:foo.bar/s.t/leaf.z",
            "d:foo.bar/s",
            "f:foo.bar/s/leaf",
            "f:foo.bar/s/leaf.z",
            "d:foo",
            "f:foo/x",
            "f:foo/x y",
            "f:foo/x-y",
            "f:foo/x.y",
            "d:foo/s-t",
            "f:foo/s-t/leaf",
            "f:foo/s-t/leaf.z",
            "d:foo/s.t",
            "f:foo/s.t/leaf",
            "f:foo/s.t/leaf.z",
            "d:foo/s",
            "f:foo/s/leaf",
            "f:foo/s/leaf.z",
        ];
        let entry = |spec: &str| {
            let (kind, path) = spec.split_once(':').unwrap();
            let mut e = sample_entry(path);
            if kind == "d" {
                e.mode = 0o040_755;
            }
            e
        };
        // The input in reverse byte order of the spec, so the sort moves
        // every pair it has to.
        let mut input: Vec<FileListEntry> = RSYNC_ORDER.iter().map(|s| entry(s)).collect();
        input.sort_by(|a, b| b.path.cmp(&a.path));
        input.sort_by(flist_entry_cmp);
        let got: Vec<String> = input
            .iter()
            .map(|e| {
                let kind = if is_directory_mode(e.mode) { "d" } else { "f" };
                format!("{kind}:{}", String::from_utf8_lossy(&e.path))
            })
            .collect();
        assert_eq!(got, RSYNC_ORDER, "the sorted list must be rsync's order");
        // The pair the per-component key got wrong, on its own.
        let foo = entry("d:foo");
        let foo_bar = entry("d:foo.bar");
        assert_eq!(
            flist_entry_cmp(&foo_bar, &foo),
            std::cmp::Ordering::Less,
            "the directory foo.bar sorts before the directory foo"
        );
        // Files keep the plain byte order: no trailing `/` on a file.
        assert_eq!(
            flist_entry_cmp(&entry("f:foo"), &entry("f:foo.bar")),
            std::cmp::Ordering::Less
        );
    }

    /// Step 1: one test per refused name shape.
    #[test]
    fn tree_entry_local_path_refuses_unsafe_names() {
        let root = std::path::Path::new("/dest");
        assert_eq!(
            tree_entry_local_path(root, b""),
            Err(TreePathError::EmptyName)
        );
        assert_eq!(
            tree_entry_local_path(root, b"/etc/x"),
            Err(TreePathError::AbsoluteName)
        );
        assert_eq!(
            tree_entry_local_path(root, b"../x"),
            Err(TreePathError::DotComponent)
        );
        assert_eq!(
            tree_entry_local_path(root, b"a/../../b"),
            Err(TreePathError::DotComponent)
        );
        assert_eq!(
            tree_entry_local_path(root, b"a/./b"),
            Err(TreePathError::DotComponent)
        );
        assert_eq!(
            tree_entry_local_path(root, b"a//b"),
            Err(TreePathError::EmptyComponent)
        );
        assert_eq!(
            tree_entry_local_path(root, b"a/"),
            Err(TreePathError::EmptyComponent)
        );
        assert_eq!(
            tree_entry_local_path(root, b"a\0b"),
            Err(TreePathError::NulByte)
        );
        let long = vec![b'a'; PATH_MAX_BYTES + 1];
        assert_eq!(
            tree_entry_local_path(root, &long),
            Err(TreePathError::TooLong)
        );
        assert_eq!(
            tree_entry_local_path(root, b"a/b/c.txt").unwrap(),
            root.join("a/b/c.txt")
        );
    }

    /// A handle on `path` for a test's [`TreeFileSink`].
    fn sink_dir(path: &Path) -> std::sync::Arc<cap_std::fs::Dir> {
        std::sync::Arc::new(
            cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority()).unwrap(),
        )
    }

    /// Independent review of B3a: the tree file output is written in
    /// slices and nothing past the announced size is held, so memory does
    /// not follow what a sender makes the delta build; a discarded sink
    /// leaves no temporary file.
    #[tokio::test]
    async fn the_tree_file_sink_holds_one_slice_and_nothing_past_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = TreeFileSink::open(
            Some((&dir.path().join("f"), sink_dir(dir.path()))),
            3 * TREE_WRITE_SLICE as u64,
            None,
        )
        .await;
        out.put(&vec![1u8; TREE_WRITE_SLICE]).await;
        assert!(out.pending.is_empty(), "a full slice is written out");
        out.put(&[2u8; 10]).await;
        assert_eq!(out.pending.len(), 10);
        let mut over =
            TreeFileSink::open(Some((&dir.path().join("g"), sink_dir(dir.path()))), 4, None).await;
        over.put(b"abc").await;
        over.put(b"defgh").await;
        over.put(b"more").await;
        assert_eq!(over.produced, 12);
        assert!(
            over.pending.is_empty(),
            "nothing is held past the announced size"
        );
        out.discard().await;
        over.discard().await;
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// Independent review of B3a: a file over several slices lands whole
    /// and its hash is the hash of what was written, across slice
    /// boundaries.
    #[tokio::test]
    async fn a_file_over_several_slices_lands_whole_with_its_hash() {
        use crate::aerorsync::native_driver::FileChecksumKind;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big");
        let data: Vec<u8> = (0..TREE_WRITE_SLICE * 5 / 2)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut out = TreeFileSink::open(
            Some((&local, sink_dir(dir.path()))),
            data.len() as u64,
            Some(FileChecksumKind::Xxh128.streaming_hasher()),
        )
        .await;
        for piece in data.chunks(70_001) {
            out.put(piece).await;
        }
        let (writer, digest) = out.finish().await.expect("the file is written");
        writer
            .finalize(None, None, None, None, false)
            .await
            .expect("finalize");
        assert_eq!(std::fs::read(&local).unwrap(), data);
        let mut expected = FileChecksumKind::Xxh128.streaming_hasher();
        expected.update(&data);
        assert_eq!(digest, Some(expected.finish()));
    }

    /// Independent review of B3a: `.` is the download root, so only a
    /// directory may be it; a `.` file, link or device stops the list.
    #[tokio::test]
    async fn a_dot_entry_must_be_a_directory() {
        let o = opts();
        for (mode, ok) in [(0o040_755, true), (0o100_644, false), (0o120_777, false)] {
            let mut entry = sample_entry(".");
            entry.mode = mode;
            entry.size = 0;
            if mode == 0o120_777 {
                entry.symlink_target = Some(b"elsewhere".to_vec());
            }
            let mut payload = encode_file_list_entry(&entry, &o, &mut FileListCodecState::new());
            payload.extend_from_slice(&encode_file_list_terminator(&o));
            let mut d = tree_driver(mux_frame(&payload), 0x80 | CF_INC_RECURSE).await;
            let res = d
                .receive_initial_tree_list(
                    TreeListLimits::default(),
                    &mut CollectingSink::default(),
                )
                .await;
            match res {
                Ok(_) => assert!(ok, "mode {mode:o} must be refused"),
                Err(e) => {
                    assert!(!ok, "mode {mode:o}: {e:?}");
                    assert!(
                        e.to_string()
                            .contains("file-list entry . is not a directory"),
                        "{e}"
                    );
                }
            }
        }
    }

    /// Independent review of B3a: a list sent from `src/` opens with `.`,
    /// the root itself, which maps to `dest_root` instead of stopping the
    /// session; `.` inside a longer name is still refused.
    #[test]
    fn a_lone_dot_is_the_download_root() {
        let root = std::path::Path::new("/dest");
        assert_eq!(tree_entry_local_path(root, b".").unwrap(), root);
        assert_eq!(
            tree_entry_local_path(root, b"./a"),
            Err(TreePathError::DotComponent)
        );
    }

    /// Independent review of B3a: on Windows `\\`, a drive prefix and a
    /// component of dots and spaces leave the root (a stream error), while
    /// a stream `:`, a trailing `.` or space and the device names only
    /// name another file (that entry fails alone). The predicates are the
    /// same on every platform.
    #[test]
    fn windows_path_syntax_is_recognised() {
        for name in [
            &b"..\\..\\x"[..],
            b"C:\\x",
            b"c:x",
            b"a\\b",
            b"a/.. /b",
            b"...",
            b"d/ ",
        ] {
            assert!(is_windows_path_escape(name), "{name:?}");
        }
        // `a:stream` at the start names drive A:, an escape; the same
        // stream inside a folder stays in the root.
        assert!(is_windows_path_escape(b"a:stream"));
        for name in [
            &b"d/a:stream"[..],
            b"12:30.log",
            b"d/x.",
            b"notes ",
            b"aux.c",
        ] {
            assert!(!is_windows_path_escape(name), "{name:?}");
        }
        for name in [
            &b"d/a:stream"[..],
            b"12:30.log",
            b"d/x.",
            b"notes ",
            b"NUL",
            b"d/con.txt",
            b"aux.c",
            b"COM1",
            b"com0",
            b"lpt9.log",
            b"aux .txt",
            b"CONIN$",
            b"conout$.log",
            "COM\u{b9}".as_bytes(),
            "lpt\u{b3}.txt".as_bytes(),
        ] {
            assert!(is_windows_unrepresentable(name), "{name:?}");
        }
        for name in [
            &b"a/b"[..],
            b"caf\xc3\xa9",
            b".hidden",
            b"console",
            b"COM10",
            b"nul2",
            b"a.b/c",
            b"CO",
            "COM\u{b4}".as_bytes(),
        ] {
            assert!(!is_windows_unrepresentable(name), "{name:?}");
        }
        if cfg!(windows) {
            assert_eq!(
                tree_entry_local_path(std::path::Path::new("C:\\dest"), b"..\\x"),
                Err(TreePathError::WindowsPathSyntax)
            );
        }
    }

    /// C3: an end-of-list I/O error accumulates in the state instead of
    /// aborting the tree. Red with the old shape that returned Err.
    #[tokio::test]
    async fn segment_io_error_accumulates_without_aborting() {
        let o = opts();
        let mut payload =
            encode_file_list_entry(&sample_entry("a.txt"), &o, &mut FileListCodecState::new());
        payload.extend_from_slice(
            &encode_file_list_terminator_with_io_error(&o, 2)
                .expect("protocol 31 has a safe file list"),
        );
        let mut d = tree_driver(mux_frame(&payload), 0x80 | CF_INC_RECURSE).await;
        let start = d
            .receive_initial_tree_list(TreeListLimits::default(), &mut CollectingSink::default())
            .await
            .expect("an io_error terminator must not abort the tree");
        assert_eq!(start.initial.entries.len(), 1);
        assert_eq!(start.state.io_error, 2);
    }

    /// Independent review of B3a, chained targets: a `..` after a normal
    /// component can climb out through another link of the same tree
    /// (CVE-2024-12088's class), a leading `..` only climbs real parents.
    #[cfg(unix)]
    #[test]
    fn a_tree_symlink_target_climbing_after_a_name_is_refused() {
        let link = Path::new("d/x");
        assert!(tree_symlink_target_is_safe(link, "y"));
        assert!(tree_symlink_target_is_safe(link, "../y"));
        assert!(tree_symlink_target_is_safe(Path::new("a/b/x"), "../../y"));
        assert!(!tree_symlink_target_is_safe(link, "up/../y"));
        assert!(!tree_symlink_target_is_safe(link, "../d/up/../../y"));
        assert!(!tree_symlink_target_is_safe(link, "../../y"));
        assert!(!tree_symlink_target_is_safe(link, "/etc/passwd"));
    }

    /// CodeRabbit on #1648 (review 6429761720, architecture): the target
    /// was checked lexically, so a link of the destination itself that
    /// points out of it let a peer's link lead there (`x -> out/f`). It is
    /// resolved through the destination: links are followed by reading
    /// them, a chain that stays inside is accepted, one that climbs out,
    /// an absolute one or a loop is refused, and a name not there yet is
    /// taken as written.
    #[cfg(unix)]
    #[test]
    fn a_tree_symlink_target_is_resolved_through_the_destination() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let r = root.path();
        std::fs::create_dir_all(r.join("d/e")).unwrap();
        std::os::unix::fs::symlink(outside.path(), r.join("out")).unwrap();
        std::os::unix::fs::symlink("../not-made-yet", r.join("d/rel")).unwrap();
        std::os::unix::fs::symlink("..", r.join("d/up")).unwrap();
        std::os::unix::fs::symlink("../../..", r.join("d/e/up3")).unwrap();
        std::os::unix::fs::symlink("e", r.join("d/to-e")).unwrap();
        std::os::unix::fs::symlink("loop-b", r.join("loop-a")).unwrap();
        std::os::unix::fs::symlink("loop-a", r.join("loop-b")).unwrap();
        let inside =
            |link: &str, target: &str| tree_symlink_resolves_inside(r, Path::new(link), target);
        assert!(!inside("x", "out/f"), "through a link that points outside");
        assert!(!inside("x", "out"));
        assert!(inside("x", "d/up/d/e"), "d/up is the root");
        assert!(!inside("x", "d/e/up3/f"), "d/e/up3 is the root's parent");
        assert!(inside("x", "d/to-e/f"), "a chain that stays inside");
        assert!(
            inside("d/x", "rel"),
            "d/rel leads to the root's not-made-yet"
        );
        assert!(!inside("x", "loop-a"), "a loop");
        assert!(inside("x", "not/there/yet"), "taken as written");
        assert!(inside("d/e/x", "../../d"));
        assert!(!inside("d/x", "../.."));

        // Internal review of the round 12 fix. A `..` after a name that is
        // not a directory there now cannot be told: a link made at that
        // name later (by this download too) would change where it leads.
        std::fs::write(r.join("f"), b"").unwrap();
        std::os::unix::fs::symlink("nf/../../elsewhere", r.join("d/q")).unwrap();
        std::os::unix::fs::symlink("../f/../d", r.join("d/q2")).unwrap();
        assert!(!inside("x", "d/q"), "a `..` after a missing name");
        assert!(!inside("x", "d/q2"), "a `..` after a file");
        // An absolute target of a link already there counts when it is
        // under the root's canonical path, resolved from the root.
        let canonical = std::fs::canonicalize(r).unwrap();
        std::os::unix::fs::symlink(canonical.join("d/e"), r.join("abs")).unwrap();
        std::os::unix::fs::symlink(canonical.join("d/up/.."), r.join("abs-up")).unwrap();
        std::os::unix::fs::symlink(canonical.parent().unwrap(), r.join("abs-out")).unwrap();
        assert!(inside("x", "abs/f"), "an absolute link into the root");
        assert!(!inside("x", "abs-up"), "resolved from the root: above it");
        assert!(
            !inside("x", "abs-out/f"),
            "an absolute link out of the root"
        );
    }

    /// Independent review of B3a, a second download into the same tree:
    /// an existing link with the same target is this entry, one with
    /// another target or a file is replaced without being followed, and a
    /// directory is left alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tree_symlink_replaces_an_existing_link_without_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let local = dir.path().join("l");
        let at = std::sync::Arc::new(
            cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority()).unwrap(),
        );
        std::os::unix::fs::symlink("t", &local).unwrap();
        assert_eq!(
            place_tree_symlink("t", &local, &at).await,
            EntryResult::Committed
        );
        assert_eq!(std::fs::read_link(&local).unwrap(), Path::new("t"));
        std::fs::remove_file(&local).unwrap();
        std::os::unix::fs::symlink(&victim, &local).unwrap();
        assert_eq!(
            place_tree_symlink("u", &local, &at).await,
            EntryResult::Committed
        );
        assert_eq!(std::fs::read_link(&local).unwrap(), Path::new("u"));
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        std::fs::remove_file(&local).unwrap();
        std::fs::write(&local, b"old").unwrap();
        assert_eq!(
            place_tree_symlink("v", &local, &at).await,
            EntryResult::Committed
        );
        assert_eq!(std::fs::read_link(&local).unwrap(), Path::new("v"));
        std::fs::remove_file(&local).unwrap();
        std::fs::create_dir(&local).unwrap();
        assert_eq!(
            place_tree_symlink("w", &local, &at).await,
            EntryResult::Failed(EntryFailure::LocalIo)
        );
        assert!(std::fs::symlink_metadata(&local).unwrap().is_dir());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("l")]);
        // A name near NAME_MAX with nothing there is made in place: a
        // temporary name would not fit.
        let long = dir.path().join("n".repeat(250));
        assert_eq!(
            place_tree_symlink("t", &long, &at).await,
            EntryResult::Committed
        );
        assert_eq!(std::fs::read_link(&long).unwrap(), Path::new("t"));
    }

    /// Independent review of B3a: only the parents must be real
    /// directories; the entry's own name may already be a link (it is
    /// replaced, never followed).
    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_parents_must_be_real_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("d")).unwrap();
        std::os::unix::fs::symlink("d", root.join("s")).unwrap();
        assert!(ensure_no_symlink_parents(root, &root.join("s"))
            .await
            .is_ok());
        assert!(ensure_no_symlink_parents(root, &root.join("d/x"))
            .await
            .is_ok());
        assert!(ensure_no_symlink_parents(root, &root.join("s/x"))
            .await
            .is_err());
    }

    /// A [`TreeParent`] on `path`, as the walk opens one for a directory
    /// the list does not name.
    #[cfg(unix)]
    fn held_parent(path: &Path) -> TreeParent {
        let (dir, identity) = open_tree_parent(path, true).unwrap();
        TreeParent {
            dir: std::sync::Arc::new(dir),
            path: path.to_path_buf(),
            follow: true,
            identity,
        }
    }

    /// CodeRabbit on #1648 (review 6427317053, inline and architecture): a
    /// file was read and written by path, so a directory put at its
    /// parent's path after the parent entry was prepared had its file
    /// signed as the basis and replaced. The parent now opens through a
    /// handle checked against the identity its entry prepared: a
    /// replacement is `DirectoryReplaced` before anything is read, a
    /// handle taken before the swap still reads the prepared directory and
    /// knows it is no longer at its path, a failed parent entry fails its
    /// children, and a directory the list does not name is held to what
    /// its first child found.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_goes_only_into_the_directory_its_entry_prepared() {
        use tokio::io::AsyncReadExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let d = root.join("d");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("f"), b"mine").unwrap();
        let mut parents = TreeParents::default();
        parents.prepared(b"d", Ok(&open_tree_parent(&d, false).unwrap().1));
        let read = |parent: &TreeParent| {
            let parent = TreeParent {
                dir: std::sync::Arc::clone(&parent.dir),
                path: parent.path.clone(),
                follow: parent.follow,
                identity: parent.identity,
            };
            let local = d.join("f");
            async move {
                let (mut file, _) = open_tree_basis(root, &local, &parent)
                    .await
                    .unwrap()
                    .expect("a basis");
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).await.unwrap();
                bytes
            }
        };
        let held = tree_parent(root, b"d/f", &mut parents)
            .await
            .unwrap()
            .expect("the prepared directory, unchanged");
        assert!(held.still_at_path().await);
        assert_eq!(read(&held).await, b"mine");

        std::fs::rename(&d, root.join("moved")).unwrap();
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("f"), b"foreign").unwrap();
        assert!(matches!(
            tree_parent(root, b"d/f", &mut parents).await.unwrap(),
            Err(EntryFailure::DirectoryReplaced)
        ));
        assert!(!held.still_at_path().await);
        assert_eq!(read(&held).await, b"mine", "the prepared one, moved");
        assert_eq!(std::fs::read(d.join("f")).unwrap(), b"foreign");

        parents.prepared(b"x", Err(EntryFailure::LocalIo));
        assert!(matches!(
            tree_parent(root, b"x/f", &mut parents).await.unwrap(),
            Err(EntryFailure::LocalIo)
        ));
        parents.prepared(b"r", Err(EntryFailure::DirectoryReplaced));
        std::os::unix::fs::symlink(root.join("moved"), root.join("r")).unwrap();
        assert!(
            matches!(
                tree_parent(root, b"r/s/f", &mut parents).await.unwrap(),
                Err(EntryFailure::DirectoryReplaced)
            ),
            "inherited, the link in its path never reached"
        );
        std::fs::create_dir(root.join("u")).unwrap();
        assert!(tree_parent(root, b"u/f", &mut parents)
            .await
            .unwrap()
            .is_ok());
        std::fs::rename(root.join("u"), root.join("u.old")).unwrap();
        std::fs::create_dir(root.join("u")).unwrap();
        assert!(matches!(
            tree_parent(root, b"u/g", &mut parents).await.unwrap(),
            Err(EntryFailure::DirectoryReplaced)
        ));
    }

    /// Independent review of B3a: the basis is never read through a link,
    /// so a file outside the root is never signed for the peer.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_basis_is_never_read_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, b"secret").unwrap();
        let root = dir.path();
        std::fs::write(root.join("f"), b"basis").unwrap();
        let parent = held_parent(root);
        let parent = &parent;
        let read = |local: std::path::PathBuf| async move {
            use tokio::io::AsyncReadExt;
            let (mut file, len) = open_tree_basis(root, &local, parent).await?.unwrap();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(len, bytes.len() as u64);
            Ok::<_, AerorsyncError>(bytes)
        };
        assert_eq!(read(root.join("f")).await.unwrap(), b"basis");
        std::os::unix::fs::symlink(&secret, root.join("l")).unwrap();
        assert!(open_tree_basis(root, &root.join("l"), parent)
            .await
            .unwrap()
            .is_none());
        std::os::unix::fs::symlink(outside.path(), root.join("p")).unwrap();
        assert!(open_tree_basis(root, &root.join("p/secret"), parent)
            .await
            .is_err());
        assert!(open_tree_basis(root, &root.join("missing"), parent)
            .await
            .unwrap()
            .is_none());
    }

    /// Independent review of B3a: a FIFO where the basis would be must not
    /// block the download waiting for a writer; it is no basis.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_basis_never_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("q");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let parent = held_parent(dir.path());
        let opened = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            open_tree_basis(dir.path(), &fifo, &parent),
        )
        .await;
        let Ok(opened) = opened else {
            // The blocked open holds a runtime thread the runtime waits
            // for on drop: a writer releases it, so this fails instead of
            // hanging.
            drop(std::fs::OpenOptions::new().write(true).open(&fifo));
            panic!("opening a FIFO basis must not wait for a writer");
        };
        assert!(opened.unwrap().is_none());
    }

    /// Lane 3 wrapper: an SSH transport whose stream runs `act` once, right
    /// after the first write of at least [`LIVE_SIGNED_REQUEST_BYTES`]: in a
    /// tree download that is the request carrying a basis's signatures (one
    /// request is one data frame, one write). `signed` counts those writes.
    #[cfg(ci_lane3)]
    struct ActAfterSignedRequest<T> {
        inner: T,
        act: LiveAct,
        signed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(ci_lane3)]
    const LIVE_SIGNED_REQUEST_BYTES: usize = 2048;

    /// The one-shot action both lane 3 wrappers share: taken by the first
    /// signed request, so it runs once.
    #[cfg(ci_lane3)]
    type LiveAct = std::sync::Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    #[cfg(ci_lane3)]
    struct ActAfterSignedRequestStream<S> {
        inner: S,
        act: LiveAct,
        signed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(ci_lane3)]
    #[async_trait::async_trait]
    impl<S: crate::aerorsync::transport::RawByteStream> crate::aerorsync::transport::RawByteStream
        for ActAfterSignedRequestStream<S>
    {
        async fn read_bytes(&mut self, max: usize) -> Result<Vec<u8>, AerorsyncError> {
            self.inner.read_bytes(max).await
        }
        async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), AerorsyncError> {
            self.inner.write_bytes(bytes).await?;
            if bytes.len() >= LIVE_SIGNED_REQUEST_BYTES {
                self.signed
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let act = self.act.lock().unwrap().take();
                if let Some(act) = act {
                    act();
                }
            }
            Ok(())
        }
        async fn shutdown(&mut self) -> Result<(), AerorsyncError> {
            self.inner.shutdown().await
        }

        async fn wait_end(
            &mut self,
            limit: std::time::Duration,
        ) -> Result<crate::aerorsync::transport::CommandOutcome, AerorsyncError> {
            self.inner.wait_end(limit).await
        }

        async fn set_stderr_aside(&mut self) {
            self.inner.set_stderr_aside().await
        }
    }

    #[cfg(ci_lane3)]
    #[async_trait::async_trait]
    impl<T: crate::aerorsync::transport::RemoteShellTransport>
        crate::aerorsync::transport::RemoteShellTransport for ActAfterSignedRequest<T>
    {
        type Stream = T::Stream;
        async fn probe(
            &self,
        ) -> Result<crate::aerorsync::transport::TransportProbe, AerorsyncError> {
            self.inner.probe().await
        }
        async fn exec(
            &self,
            request: crate::aerorsync::transport::RemoteExecRequest,
        ) -> Result<crate::aerorsync::transport::RemoteCommandOutput, AerorsyncError> {
            self.inner.exec(request).await
        }
        async fn open_stream(
            &self,
            request: crate::aerorsync::transport::RemoteExecRequest,
        ) -> Result<Self::Stream, AerorsyncError> {
            self.inner.open_stream(request).await
        }
        async fn cancel(&self) -> Result<(), AerorsyncError> {
            self.inner.cancel().await
        }
    }

    #[cfg(ci_lane3)]
    #[async_trait::async_trait]
    impl<T: RawRemoteShellTransport> RawRemoteShellTransport for ActAfterSignedRequest<T> {
        type RawStream = ActAfterSignedRequestStream<T::RawStream>;
        async fn open_raw_stream(
            &self,
            request: crate::aerorsync::transport::RemoteExecRequest,
        ) -> Result<Self::RawStream, AerorsyncError> {
            Ok(ActAfterSignedRequestStream {
                inner: self.inner.open_raw_stream(request).await?,
                act: self.act.clone(),
                signed: self.signed.clone(),
            })
        }
    }

    /// Lane 3, independent review of B3a: a tree download from stock rsync
    /// (3.2.7 in CI; `--server --sender`, the product argv, zstd negotiated),
    /// into a destination that already holds an older copy of one file.
    /// That basis is changed in place right after its signed request goes
    /// out, so the blocks the sender copies are not the ones that were
    /// signed: the entry is redone at once with full-length sums and lands
    /// with the sender's content, which only a working redo can produce
    /// (without it the entry fails as `BasisChanged`). The first live run
    /// of `drive_download_tree` against stock rsync.
    #[cfg(ci_lane3)]
    #[tokio::test]
    async fn tree_download_live_lane_3_real_rsync_redoes_a_changed_basis() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use crate::aerorsync::events::CollectingSink;
        use crate::aerorsync::ssh_transport::{
            SshHostKeyPolicy, SshRemoteShellTransport, SshTransportConfig,
        };
        use crate::aerorsync::transport::RemoteExecRequest;
        use crate::aerorsync::types::TransportErrorClass;
        use std::io::{Seek, Write};

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "lane 3 Docker harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }
        let key_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/aerorsync/capture/keys/id_ed25519");
        assert!(key_path.exists(), "ssh key not found at {key_path:?}");
        // The harness bind-mounts capture/workspace at /workspace; a local
        // container started from another checkout is reached through
        // AERORSYNC_LANE3_WORKSPACE.
        let workspace = std::env::var("AERORSYNC_LANE3_WORKSPACE")
            .ok()
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("src/aerorsync/capture/workspace")
            });
        let name = format!(
            "lane3-tree-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let remote = workspace.join(&name);
        let pseudo = |seed: u64, len: usize| -> Vec<u8> {
            let mut x = seed | 1;
            (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                })
                .collect()
        };
        let a = pseudo(0xA11CE, 100 * 1024);
        let b = pseudo(0xB0B, 600 * 1024);
        std::fs::create_dir_all(remote.join("sub")).unwrap();
        std::fs::write(remote.join("a.bin"), &a).unwrap();
        std::fs::write(remote.join("sub/b.bin"), &b).unwrap();

        // The local basis: the sender's b with one region changed, so the
        // delta copies most blocks.
        let dest = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dest.path().join("sub")).unwrap();
        let local_b = dest.path().join("sub/b.bin");
        let mut basis = b.clone();
        basis[300 * 1024..308 * 1024].fill(0x5A);
        std::fs::write(&local_b, &basis).unwrap();
        let changed_at = local_b.clone();
        let act: Box<dyn FnOnce() + Send> = Box::new(move || {
            // In place, same length: the first 64 KiB, all signed blocks
            // the sender will copy, now hold other bytes.
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .open(&changed_at)
                .unwrap();
            f.seek(std::io::SeekFrom::Start(0)).unwrap();
            f.write_all(&vec![0xC3; 64 * 1024]).unwrap();
        });

        let ssh_config = SshTransportConfig {
            host: "127.0.0.1".into(),
            port: 2224,
            username: "testuser".into(),
            private_key_path: key_path,
            connect_timeout_ms: 10_000,
            io_timeout_ms: 30_000,
            worker_idle_poll_ms: 250,
            max_frame_size: 1 << 20,
            host_key_policy: SshHostKeyPolicy::AcceptAny,
            probe_request: RemoteExecRequest {
                program: "rsync".into(),
                args: vec!["--version".into()],
                environment: Vec::new(),
            },
            auth_password: None,
            auth_agent: false,
            pinned_private_key: None,
            pinned_password: false,
        };
        let transport = ActAfterSignedRequest {
            inner: SshRemoteShellTransport::new(ssh_config),
            act: std::sync::Arc::new(std::sync::Mutex::new(Some(act))),
            signed: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let act_slot = transport.act.clone();
        let signed = transport.signed.clone();
        let mut d = AerorsyncDriver::new(transport, CancelHandle::inert());
        let mut sink = CollectingSink::default();
        let outcome = d
            .drive_download_tree(
                RemoteCommandSpec::download(format!("/workspace/{name}/")),
                dest.path(),
                TreeDownloadOptions::default(),
                &CurrentDeltaSyncBridge,
                &mut sink,
            )
            .await;
        let _ = std::fs::remove_dir_all(&remote);
        let outcome = outcome.expect("the tree download completes against real rsync");
        assert!(
            act_slot.lock().unwrap().is_none(),
            "the basis was changed while its request was out"
        );
        // This login runs on libssh2, which cannot tell a status 0 from none.
        let said = outcome.remote_end.as_ref().map(|end| end.transport_class);
        assert!(
            matches!(said, None | Some(Some(TransportErrorClass::NoExitStatus))),
            "{:?}",
            outcome.remote_end
        );
        for (ndx, result) in &outcome.results {
            assert_eq!(*result, EntryResult::Committed, "entry {ndx}");
        }
        assert_eq!(std::fs::read(dest.path().join("a.bin")).unwrap(), a);
        assert_eq!(
            signed.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "b is requested with signatures twice: the request and its redo"
        );
        assert_eq!(
            std::fs::read(&local_b).unwrap(),
            b,
            "b lands through its redo"
        );
    }

    /// Independent review of B3a: the strong-sum length follows rsync's
    /// formula. The expected values come from generator.c:726-737 compiled
    /// as C (protocol 31, csum_length = SHORT_SUM_LENGTH), not from this
    /// port.
    #[test]
    fn the_strong_sum_length_is_rsyncs() {
        let rsync: [(u64, u64, i32); 16] = [
            (1, 512, 2),
            (24, 700, 2),
            (4096, 8192, 2),
            (2_109_497, 512, 2),
            (1 << 30, 512, 4),
            (1 << 30, 8192, 4),
            (1 << 30, 131_072, 3),
            (5 << 30, 700, 5),
            (5 << 30, 8192, 4),
            (1 << 40, 512, 7),
            (1 << 40, 8192, 6),
            (1 << 40, 131_072, 6),
            (1 << 50, 8192, 9),
            (1 << 50, 131_072, 8),
            (i64::MAX as u64, 512, 12),
            (i64::MAX as u64, 131_072, 11),
        ];
        for (len, blength, s2) in rsync {
            assert_eq!(
                signature_s2length(len, blength),
                s2,
                "len {len} blength {blength}"
            );
        }
    }

    /// Independent review of B3a: the basis is signed exactly as the
    /// whole file was before (the adapter's signatures, the strong sum of
    /// each block truncated to s2length) through a buffer larger than a
    /// block, its head matches, and every block reads back from the signed
    /// descriptor as it was.
    #[tokio::test]
    async fn the_basis_is_signed_like_the_whole_file() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        // More than one 1 MiB read buffer, at the production block size.
        let s2 = check_basis_signing(&CurrentDeltaSyncBridge, 2 * 1024 * 1024 + 12_345).await;
        assert_eq!(s2, 2);
        // 4 MiB in 64-byte blocks: rsync's formula gives 3 bytes here
        // (10 + 2 * 22 - 6 = 48, (48 + 1 - 32 + 7) / 8), so a request that
        // sent a fixed 2 is caught.
        let s2 = check_basis_signing(&FixedBlocks(64), 4 * 1024 * 1024).await;
        assert_eq!(s2, 3);
    }

    /// The production adapter with a fixed block size.
    struct FixedBlocks(usize);

    impl crate::aerorsync::engine_adapter::DeltaEngineAdapter for FixedBlocks {
        fn compute_block_size(&self, _file_size: u64) -> usize {
            self.0
        }
        fn build_signatures(
            &self,
            destination_data: &[u8],
            block_size: usize,
        ) -> Vec<crate::aerorsync::engine_adapter::EngineSignatureBlock> {
            crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge
                .build_signatures(destination_data, block_size)
        }
        fn compute_delta(
            &self,
            source_data: &[u8],
            destination_signatures: &[crate::aerorsync::engine_adapter::EngineSignatureBlock],
            block_size: usize,
        ) -> crate::aerorsync::engine_adapter::EngineDeltaPlan {
            crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge.compute_delta(
                source_data,
                destination_signatures,
                block_size,
            )
        }
        fn apply_delta(
            &self,
            destination_data: &[u8],
            ops: &[EngineDeltaOp],
            block_size: usize,
        ) -> Result<Vec<u8>, String> {
            crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge.apply_delta(
                destination_data,
                ops,
                block_size,
            )
        }
    }

    /// Sign a `len`-byte basis through `adapter` and compare every request
    /// field with the whole-file construction; returns the s2length sent.
    async fn check_basis_signing(
        adapter: &dyn crate::aerorsync::engine_adapter::DeltaEngineAdapter,
        len: usize,
    ) -> i32 {
        let d = tree_driver(Vec::new(), 0x80 | CF_INC_RECURSE).await;
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
        let local = dir.path().join("f");
        std::fs::write(&local, &data).unwrap();
        let file = tokio::fs::File::open(&local).await.unwrap();
        let BasisSignature {
            mut source,
            block_size,
            head,
            blocks,
            strong: full,
            strong_len,
        } = d
            .sign_tree_basis(file, data.len() as u64, &local, adapter, false)
            .await
            .unwrap()
            .expect("the basis is signed");
        assert_eq!(block_size, adapter.compute_block_size(data.len() as u64));
        let expected = adapter.build_signatures(&data, block_size);
        let s2 = signature_s2length(data.len() as u64, block_size as u64);
        assert_eq!(head.count as usize, expected.len());
        assert_eq!(head.block_length as usize, block_size);
        assert_eq!(head.checksum_length, s2);
        assert_eq!(head.remainder_length as usize, data.len() % block_size);
        assert_eq!(blocks.len(), expected.len());
        let strong_of = d.block_strong_fn();
        for (i, (sig, got)) in expected.iter().zip(&blocks).enumerate() {
            let slice = &data[i * block_size..((i + 1) * block_size).min(data.len())];
            let strong = d.wire_block_strong(slice, d.block_strong_algo());
            assert_eq!(got.rolling, sig.rolling, "rolling of block {i}");
            assert_eq!(got.strong, strong[..s2 as usize], "strong of block {i}");
            assert_eq!(strong_of(slice), strong, "the borrow-free sum of block {i}");
            assert_eq!(
                full[i * strong_len..(i + 1) * strong_len],
                strong,
                "the full sum kept for block {i}"
            );
            assert_eq!(
                source
                    .read_block(i as u32, block_size as u32)
                    .await
                    .unwrap(),
                slice,
                "block {i} read back"
            );
        }
        assert_eq!(source.len(), data.len() as u64);
        s2
    }

    /// Independent review of B3a: a cancel stops the signing of the basis,
    /// as an error, not as a file requested without a basis.
    #[tokio::test]
    async fn a_cancel_stops_the_basis_signing() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        let d = tree_driver(Vec::new(), 0x80 | CF_INC_RECURSE).await;
        d.cancel_handle().cancel();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, vec![1u8; 20_000]).unwrap();
        let file = tokio::fs::File::open(&local).await.unwrap();
        let err = d
            .sign_tree_basis(file, 20_000, &local, &CurrentDeltaSyncBridge, false)
            .await
            .err()
            .expect("a cancel is an error");
        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled);
    }

    /// Independent review of B3a: a copied block that no longer matches
    /// the sum sent for it, or that the basis no longer gives back whole,
    /// marks the basis changed and fails the file (its length still
    /// counted, its temporary dropped); a block that matches is written.
    #[tokio::test]
    async fn a_copied_block_unlike_its_signed_sum_fails_the_file() {
        use crate::aerorsync::real_wire::DeltaOp;
        let strong_of = |b: &[u8]| xxhash_rust::xxh3::xxh3_128(b).to_le_bytes().to_vec();
        // A block whose sum shares its first two bytes with the signed
        // block's (what a two-byte s2length puts on the wire) and differs
        // after them: only the full sum tells the two apart.
        let signed_block = vec![7u8; 100];
        let short = strong_of(&signed_block)[..2].to_vec();
        let collision = (0u32..)
            .map(|i| {
                let mut b = signed_block.clone();
                b[..4].copy_from_slice(&i.to_le_bytes());
                b
            })
            .find(|b| *b != signed_block && strong_of(b)[..2] == short[..])
            .expect("a two-byte collision exists");
        for (on_disk, signed_from, claimed, lands) in [
            (vec![7u8; 100], vec![7u8; 100], 100u64, true),
            (vec![8u8; 100], vec![7u8; 100], 100, false),
            (vec![7u8; 60], vec![7u8; 100], 100, false),
            (collision, signed_block.clone(), 100, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let basis_path = dir.path().join("basis");
            std::fs::write(&basis_path, &on_disk).unwrap();
            let file = tokio::fs::File::open(&basis_path).await.unwrap();
            let mut basis = SignedBasis {
                source: Some(FileBaseline::from_file(file, claimed, basis_path.clone())),
                block_size: 100,
                count: 1,
                block_length: 100,
                strong: strong_of(&signed_from),
                strong_len: 16,
                changed: false,
            };
            let local = dir.path().join("out");
            let mut out = TreeFileSink::open(Some((&local, sink_dir(dir.path()))), 100, None).await;
            let mut receive = DeltaReceiveDecoder::with_zstd(LiteralCompression::None, None);
            receive
                .push(DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 1,
                })
                .unwrap();
            write_tree_engine_ops(&mut receive, &mut basis, &mut out, &strong_of)
                .await
                .expect("the stream goes on");
            assert_eq!(out.produced, 100);
            assert_eq!(basis.changed, !lands);
            let finished = out.finish().await;
            assert_eq!(finished.is_some(), lands);
            if let Some((writer, _)) = finished {
                writer
                    .finalize(None, None, None, None, false)
                    .await
                    .unwrap();
                assert_eq!(std::fs::read(&local).unwrap(), on_disk);
            } else {
                let names: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect();
                assert_eq!(names, ["basis"], "no temporary is left");
            }
        }
        // A read error that is not a short read (a directory under the
        // descriptor answers EISDIR) fails the file without marking the
        // basis changed: it is a local I/O error, not a change to redo.
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let held = dir.path().join("held");
            std::fs::create_dir(&held).unwrap();
            let file = tokio::fs::File::open(&held).await.unwrap();
            let mut basis = SignedBasis {
                source: Some(FileBaseline::from_file(file, 100, held.clone())),
                block_size: 100,
                count: 1,
                block_length: 100,
                strong: strong_of(&[7u8; 100]),
                strong_len: 16,
                changed: false,
            };
            let local = dir.path().join("out");
            let mut out = TreeFileSink::open(Some((&local, sink_dir(dir.path()))), 100, None).await;
            let mut receive = DeltaReceiveDecoder::with_zstd(LiteralCompression::None, None);
            receive
                .push(DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 1,
                })
                .unwrap();
            write_tree_engine_ops(&mut receive, &mut basis, &mut out, &strong_of)
                .await
                .expect("the stream goes on");
            assert_eq!(out.produced, 100);
            assert!(!basis.changed, "a read error is not a changed basis");
            assert!(out.finish().await.is_none(), "nothing is published");
            assert!(!local.exists());
        }
    }

    /// Independent review of B3a: the writer gets the resolved ACL
    /// literals, never the wire's table references.
    #[test]
    fn the_writer_gets_the_resolved_acls() {
        use crate::aerorsync::real_wire::{AclWireEntry, RsyncAcl};
        let access = RsyncAcl {
            user_obj: Some(7),
            ..RsyncAcl::empty()
        };
        let default = RsyncAcl {
            other_obj: Some(5),
            ..RsyncAcl::empty()
        };
        let resolved = ResolvedMetadata {
            acl_access: Some(access.clone()),
            acl_default: Some(default.clone()),
            xattrs: None,
        };
        let acls = writer_acls(&resolved, true).expect("acls");
        assert_eq!(acls.access, AclWireEntry::Literal(access));
        assert_eq!(acls.default, Some(AclWireEntry::Literal(default)));
        assert!(writer_acls(&resolved, false).is_none());
        assert!(writer_acls(&ResolvedMetadata::default(), true).is_none());
    }

    /// A pending directory for `path` as the walk prepares one: its
    /// identity read from the directory there now.
    #[cfg(unix)]
    fn pending_dir_at(ndx: i32, path: &Path, mode: u32, mtime: i64) -> PendingDir {
        let md = std::fs::symlink_metadata(path).unwrap();
        PendingDir {
            ndx,
            path: path.to_path_buf(),
            mode,
            mtime,
            mtime_nsec: None,
            meta: no_dir_metadata(),
            follow: false,
            identity: identity_of(&md),
        }
    }

    /// CodeRabbit on #1648 (review 6422015136, tree_driver.rs:1833-1837):
    /// a cancel drops the walk's future, so nothing after it runs: the
    /// widened directories get their own modes back from the guard's drop,
    /// deepest first. A directory the deferred pass released (its final
    /// mode is set) keeps the mode it has, and a directory replaced in
    /// between is not touched.
    #[cfg(unix)]
    #[test]
    fn widened_directories_get_their_mode_back_when_the_walk_is_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let widened = |p: &Path, m: u32| {
            let md = std::fs::symlink_metadata(p).unwrap();
            WidenedDir {
                path: p.to_path_buf(),
                follow: false,
                identity: identity_of(&md),
                mode: m,
                wide: md.permissions().mode() & 0o7777,
            }
        };
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("p");
        let child = parent.join("c");
        std::fs::create_dir_all(&child).unwrap();
        // The parent's own mode has no search bit: restored first, the
        // child could no longer be reached.
        let mut guard = WidenedDirs::default();
        guard.arm(widened(&parent, 0o600));
        guard.arm(widened(&child, 0o555));
        drop(guard);
        assert_eq!(mode(&parent), 0o600);
        set(&parent, 0o755);
        assert_eq!(mode(&child), 0o555);

        set(&child, 0o755);
        let mut guard = WidenedDirs::default();
        guard.arm(widened(&parent, 0o600));
        let released = widened(&child, 0o555);
        let identity = released.identity;
        guard.arm(released);
        guard.release(&identity);
        drop(guard);
        assert_eq!(mode(&parent), 0o600, "the others still are");
        set(&parent, 0o755);
        assert_eq!(mode(&child), 0o755, "a released directory is not restored");

        let mut guard = WidenedDirs::default();
        guard.arm(widened(&child, 0o555));
        let moved = parent.join("moved");
        std::fs::rename(&child, &moved).unwrap();
        std::fs::create_dir(&child).unwrap();
        set(&child, 0o755);
        drop(guard);
        assert_eq!(mode(&child), 0o755, "the replacement is not touched");
        assert_eq!(
            mode(&moved),
            0o755,
            "nor is the moved one, which the path no longer names: it keeps its owner's bits (see WidenedDirs)"
        );

        // CodeRabbit on #1648 (review 6426508488, architecture): a mode
        // someone else set since this walk widened the directory (another
        // session that completed, a user's chmod) is theirs, and stays.
        set(&child, 0o755);
        let mut guard = WidenedDirs::default();
        guard.arm(widened(&child, 0o555));
        set(&child, 0o750);
        drop(guard);
        assert_eq!(mode(&child), 0o750, "a mode changed since is not undone");
    }

    #[cfg(unix)]
    fn no_dir_metadata() -> DirMetadata {
        DirMetadata {
            access_acl: None,
            default_acl: None,
            xattrs: None,
            fail_on_metadata_loss: false,
        }
    }

    /// Wait up to five seconds for `done`, checked every 10 ms.
    #[cfg(unix)]
    async fn eventually(mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..500 {
            if done() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        done()
    }

    /// Independent review of round 8 (x8, c3): the guard existed only once
    /// the walk had the preparation's result, so a cancel while the
    /// blocking task was out, or a task that failed, left the directory at
    /// its working mode. The guard is armed in the task before the first
    /// change and travels with its result: a result nobody waits for is
    /// dropped when the task ends, and restores. An existing directory gets
    /// its own mode back, one this download made gets the entry's mode.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_or_failed_preparation_restores_the_directory() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let root = tempfile::tempdir().unwrap();
        for (name, existed, entry_mode, own, wide, want, panics) in [
            ("existing", true, 0o040555, 0o555, 0o755, 0o555, false),
            ("made", false, 0o040500, 0o755, 0o700, 0o500, false),
            // The peer asks for 0777: none of its group or other bits
            // reach the directory before the final pass.
            ("failed", true, 0o040777, 0o500, 0o700, 0o500, true),
        ] {
            let dir = root.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(own)).unwrap();
            let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
            let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
            // Both waits are bounded: a preparation that fails before
            // `AfterWiden` never signals, and a failed assertion must not
            // leave the hook's blocking task waiting forever.
            const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
            on_prepare(&dir, move |stage| {
                if stage == PrepareStage::AfterWiden {
                    let _ = reached_tx.send(());
                    let _ = go_rx.recv_timeout(WAIT);
                    assert!(!panics, "the preparation fails after the widening");
                }
            });
            let path = dir.clone();
            let seen = std::fs::symlink_metadata(&dir).unwrap();
            let task = tokio::spawn(async move {
                tokio::task::spawn_blocking(move || {
                    prepare_tree_dir(
                        path,
                        false,
                        existed,
                        seen,
                        0,
                        entry_mode,
                        1_000_000,
                        None,
                        no_dir_metadata(),
                    )
                })
                .await
            });
            let reached = tokio::task::spawn_blocking(move || reached_rx.recv_timeout(WAIT))
                .await
                .unwrap();
            if reached.is_err() {
                task.abort();
                panic!("{name}: the preparation never reached AfterWiden");
            }
            assert_eq!(
                mode(&dir),
                wide,
                "{name}: only the owner's bits added while out"
            );
            if panics {
                go_tx.send(()).unwrap();
                let joined = task.await.unwrap();
                assert!(joined.is_err_and(|e| e.is_panic()), "{name}");
            } else {
                task.abort();
                assert!(matches!(task.await, Err(e) if e.is_cancelled()));
                go_tx.send(()).unwrap();
            }
            assert!(
                eventually(|| mode(&dir) == want).await,
                "{name}: mode {:o}, not {want:o}",
                mode(&dir)
            );
        }
    }

    /// Independent review of round 8 (x7): the directory is opened before
    /// anything of it changes, and everything goes through that handle. A
    /// link put at the path before the first open fails the entry, and
    /// what the link points to keeps its mode and time. CodeRabbit on #1648
    /// (review 6422950006, tree_driver.rs:1574): another real directory put
    /// there instead is not the one `serve_tree_dir` saw, so the entry is
    /// `DirectoryReplaced` and the replacement is not touched either.
    #[cfg(unix)]
    #[test]
    fn a_link_put_before_the_first_open_is_never_changed() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        for (replacement, want) in [
            ("symlink", EntryFailure::LocalIo),
            ("directory", EntryFailure::DirectoryReplaced),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("d");
            let other = root.path().join("other");
            std::fs::create_dir(&dir).unwrap();
            std::fs::create_dir(&other).unwrap();
            if replacement == "symlink" {
                std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o555)).unwrap();
            }
            let seen = std::fs::symlink_metadata(&dir).unwrap();
            let looked_at = if replacement == "symlink" {
                other.clone()
            } else {
                dir.clone()
            };
            // Read in the hook, after the swap: the rename itself changes
            // the moved directory's ctime.
            let swapped = std::sync::Arc::new(std::sync::Mutex::new(None));
            let (at, to, look, slot) = (
                dir.clone(),
                other.clone(),
                looked_at.clone(),
                std::sync::Arc::clone(&swapped),
            );
            on_prepare(&dir, move |stage| {
                if stage == PrepareStage::BeforeOpen {
                    std::fs::remove_dir(&at).unwrap();
                    if replacement == "symlink" {
                        std::os::unix::fs::symlink(&to, &at).unwrap();
                    } else {
                        // On macOS/BSD, renaming a 0555 directory fails with
                        // EACCES because rename checks write permission on the
                        // moved directory itself; tighten to 0555 right after
                        // rename, still before prepare_tree_dir opens `at`.
                        std::fs::rename(&to, &at).unwrap();
                        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o555))
                            .unwrap();
                    }
                    *slot.lock().unwrap() = Some(std::fs::metadata(&look).unwrap());
                }
            });
            let prepared = prepare_tree_dir(
                dir,
                false,
                false,
                seen,
                0,
                0o040500,
                1_000_000,
                None,
                no_dir_metadata(),
            );
            assert_eq!(prepared.result, EntryResult::Failed(want), "{replacement}");
            assert!(prepared.pending.is_none(), "{replacement}");
            drop(prepared);
            let before = swapped
                .lock()
                .unwrap()
                .take()
                .expect("the hook ran before the first open");
            let after = std::fs::metadata(&looked_at).unwrap();
            assert_eq!(after.ino(), before.ino(), "{replacement}: the same object");
            assert_eq!(after.permissions().mode() & 0o7777, 0o555, "{replacement}");
            assert_eq!(after.mtime(), before.mtime(), "{replacement}");
            assert_eq!(
                (after.ctime(), after.ctime_nsec()),
                (before.ctime(), before.ctime_nsec()),
                "{replacement}: not even a mode set to the same value"
            );
        }
    }

    /// CodeRabbit on #1648 (review 6422950006, architecture): a directory
    /// prepared by a download that then fails kept the ACLs and xattrs it
    /// was given, which a restored mode does not take back. The
    /// preparation now sets only the owner's bits; the final pass, which
    /// runs once the session has completed, sets the rest.
    #[cfg(unix)]
    #[test]
    fn a_directory_gets_its_acls_and_xattrs_only_in_the_final_pass() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        const NAME: &str = "user.aerorsync.final-pass";
        let has = |p: &Path| {
            crate::aerorsync::xattr_fs::read_user_xattrs(p)
                .unwrap_or_default()
                .iter()
                .any(|pair| pair.name == NAME)
        };
        let meta = DirMetadata {
            xattrs: Some(vec![XattrPair::inline(NAME, b"v".to_vec())]),
            ..no_dir_metadata()
        };
        let seen = std::fs::symlink_metadata(&dir).unwrap();
        let prepared = prepare_tree_dir(
            dir.clone(),
            false,
            true,
            seen,
            1,
            0o040755,
            1_000_000,
            None,
            meta,
        );
        assert_eq!(prepared.result, EntryResult::Committed);
        assert!(
            !has(&dir),
            "nothing but the owner's bits before the final pass"
        );
        let (failures, lost, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        assert!(failures.is_empty(), "{failures:?}");
        if !lost.is_empty() {
            eprintln!("skipping the positive half, no user xattrs here: {lost:?}");
            return;
        }
        assert!(has(&dir), "the final pass sets them");
    }

    /// CodeRabbit on #1648 (review 6426508488, tree_driver.rs:5068-5071):
    /// the same for ACLs. A directory whose own access and default ACLs
    /// differ from the source keeps both through a preparation that is
    /// abandoned, and takes the source's in the final pass. The source has
    /// no default ACL, so the final pass removes the directory's, as rsync
    /// does (review 6426508488, architecture: strict mode used to fail
    /// there after the access ACL was already written).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_keeps_its_own_acls_until_the_final_pass() {
        use crate::aerorsync::real_wire::{AclNamedEntry, AclPrincipal, RsyncAcl};
        use posix_acl::{PosixACL, Qualifier, ACL_EXECUTE, ACL_READ};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let uid = std::fs::metadata(&dir).unwrap().uid();
        // A principal other than the owner, whatever uid the test runs as.
        let other = if uid == 65534 { 65533 } else { 65534 };
        let mut own = PosixACL::read_acl(&dir).unwrap();
        own.set(Qualifier::User(other), ACL_READ);
        if own.write_acl(&dir).is_err() || PosixACL::new(0o750).write_default_acl(&dir).is_err() {
            eprintln!("SKIP: {} carries no POSIX ACLs", root.path().display());
            return;
        }
        let acls = |p: &Path| {
            (
                PosixACL::read_acl(p).unwrap().as_text(),
                PosixACL::read_default_acl(p).unwrap().as_text(),
            )
        };
        let own_acls = acls(&dir);
        let meta = || DirMetadata {
            // Stripped, as a sender sends an access ACL.
            access_acl: Some(RsyncAcl {
                user_obj: None,
                group_obj: None,
                mask_obj: Some(5),
                other_obj: None,
                names: vec![AclNamedEntry {
                    id: uid,
                    principal: AclPrincipal::User,
                    access: 5,
                    name: None,
                }],
            }),
            // rsync's NO_ENTRY: the source directory has no default ACL.
            default_acl: Some(RsyncAcl::empty()),
            xattrs: None,
            fail_on_metadata_loss: true,
        };
        let prepare = || {
            let seen = std::fs::symlink_metadata(&dir).unwrap();
            prepare_tree_dir(
                dir.clone(),
                false,
                true,
                seen,
                1,
                0o040755,
                1_000_000,
                None,
                meta(),
            )
        };
        let abandoned = prepare();
        assert_eq!(abandoned.result, EntryResult::Committed);
        assert_eq!(acls(&dir), own_acls, "unchanged by the preparation");
        drop(abandoned);
        assert_eq!(acls(&dir), own_acls, "unchanged once it is abandoned");

        let prepared = prepare();
        let (failures, lost, stopped) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        assert!(
            failures.is_empty() && lost.is_empty() && !stopped,
            "{failures:?} {lost:?}"
        );
        let access = PosixACL::read_acl(&dir).unwrap();
        assert_eq!(
            access.get(Qualifier::User(uid)),
            Some(ACL_READ | ACL_EXECUTE)
        );
        assert_eq!(
            access.get(Qualifier::User(other)),
            None,
            "the source's, not its own"
        );
        assert!(
            PosixACL::read_default_acl(&dir)
                .unwrap()
                .entries()
                .is_empty(),
            "the default ACL the source does not have is removed"
        );
    }

    /// CodeRabbit on #1648 (review 6427317053, inline 4990679001 and the
    /// architecture finding on refusals): a strict refusal before any
    /// write left the ACLs and xattrs alone, but the source's mode was
    /// still applied, and a chmod rewrites the mask of an extended access
    /// ACL, changing what its named entries may do. A refusal now leaves
    /// the mode too: the row is `MetadataNotApplied`, the ACL and the mode
    /// are the directory's own, the widening is undone.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_directory_keeps_its_acl_and_its_mode() {
        use crate::aerorsync::real_wire::{XattrDatum, XattrPair};
        use posix_acl::{PosixACL, Qualifier, ACL_EXECUTE, ACL_READ, ACL_WRITE};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o550)).unwrap();
        let uid = std::fs::metadata(&dir).unwrap().uid();
        let other = if uid == 65534 { 65533 } else { 65534 };
        let mut own = PosixACL::read_acl(&dir).unwrap();
        own.set(Qualifier::User(other), ACL_READ | ACL_WRITE | ACL_EXECUTE);
        if own.write_acl(&dir).is_err() {
            eprintln!("SKIP: {} carries no POSIX ACLs", root.path().display());
            return;
        }
        let own_acl = PosixACL::read_acl(&dir).unwrap().as_text();
        let own_mode = mode(&dir);
        let mut meta = no_dir_metadata();
        meta.fail_on_metadata_loss = true;
        meta.xattrs = Some(vec![XattrPair {
            name: "user.aerorsync.large".to_string(),
            datum: XattrDatum::Deferred {
                len: 1_000,
                digest: [0; crate::aerorsync::real_wire::XATTR_DIGEST_LEN],
            },
        }]);
        let seen = std::fs::symlink_metadata(&dir).unwrap();
        let prepared = prepare_tree_dir(
            dir.clone(),
            false,
            true,
            seen,
            1,
            0o040700,
            1_000_000,
            None,
            meta,
        );
        assert_eq!(prepared.result, EntryResult::Committed);
        assert_ne!(mode(&dir), own_mode, "widened for its children");
        let (failures, _, stopped) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        assert_eq!(failures, vec![(1, EntryFailure::MetadataNotApplied)]);
        assert!(!stopped);
        assert_eq!(PosixACL::read_acl(&dir).unwrap().as_text(), own_acl);
        assert_eq!(mode(&dir), own_mode, "its own mode, not the source's");
    }

    /// CodeRabbit on #1648 (review 6427317053, inline 4990679007): after a
    /// written access ACL, a failed final mode took whatever mode it read
    /// for its own, so a mode another session set in between was undone
    /// by the restore. Only the mode the ACL gives is taken: without the
    /// other session the restore still runs, with it the other session's
    /// mode stays.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_mode_changed_after_the_acl_write_is_not_undone() {
        use crate::aerorsync::real_wire::{AclNamedEntry, AclPrincipal, RsyncAcl};
        use posix_acl::{PosixACL, Qualifier, ACL_READ};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        for concurrent in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("d");
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let uid = std::fs::metadata(&dir).unwrap().uid();
            let mut probe = PosixACL::read_acl(&dir).unwrap();
            probe.set(Qualifier::User(uid), ACL_READ);
            if probe.write_acl(&dir).is_err() {
                eprintln!("SKIP: {} carries no POSIX ACLs", root.path().display());
                return;
            }
            PosixACL::new(0o755).write_acl(&dir).unwrap();
            let mut widened = WidenedDirs::default();
            widened.arm(WidenedDir {
                path: dir.clone(),
                follow: false,
                identity: identity_of(&std::fs::symlink_metadata(&dir).unwrap()),
                mode: 0o555,
                wide: 0o755,
            });
            let mut pending = pending_dir_at(1, &dir, 0o040750, 1_000_000);
            pending.meta.access_acl = Some(RsyncAcl {
                user_obj: None,
                group_obj: None,
                mask_obj: Some(5),
                other_obj: None,
                names: vec![AclNamedEntry {
                    id: uid,
                    principal: AclPrincipal::User,
                    access: 5,
                    name: None,
                }],
            });
            let d = dir.clone();
            on_prepare(&dir, move |stage| {
                if stage == PrepareStage::BeforeFinalMode {
                    assert_eq!(mode(&d), 0o750, "the mode the written ACL gives");
                    if concurrent {
                        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o711))
                            .unwrap();
                    }
                    FAIL_FINAL_MODE.with(|f| f.set(true));
                }
            });
            let (failures, _, _) = finalize_pending_dirs(vec![pending], widened, &|| false);
            assert_eq!(failures, vec![(1, EntryFailure::LocalIo)], "{concurrent}");
            let want = if concurrent { 0o711 } else { 0o555 };
            assert_eq!(mode(&dir), want, "concurrent={concurrent}");
        }
    }

    /// CodeRabbit on #1648 (review 6426508488, architecture): the final
    /// mode took the peer's rwx bits over the whole mode, so a shared
    /// directory lost its sticky bit. The setuid, setgid and sticky bits
    /// are the directory's own, kept through the widening and the final
    /// pass; the peer's are never applied.
    #[cfg(unix)]
    #[test]
    fn a_directory_keeps_its_own_special_bits() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shared");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let seen = std::fs::symlink_metadata(&dir).unwrap();
        // The peer asks for 0755 with its own setuid bit.
        let prepared = prepare_tree_dir(
            dir.clone(),
            false,
            true,
            seen,
            1,
            0o044755,
            1_000_000,
            None,
            no_dir_metadata(),
        );
        assert_eq!(prepared.result, EntryResult::Committed);
        assert_eq!(mode(&dir), 0o1777, "the widening keeps the sticky bit");
        let (failures, _, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(
            mode(&dir),
            0o1755,
            "the peer's rwx, the directory's sticky bit"
        );

        // A directory this download makes under a setgid parent inherits
        // the setgid bit from its mkdir, and keeps it.
        let parent = root.path().join("team");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o2755)).unwrap();
        if mode(&parent) & 0o2000 == 0 {
            eprintln!("SKIP the setgid half: the setgid bit does not stick here");
            return;
        }
        let made = parent.join("made");
        std::fs::create_dir(&made).unwrap();
        std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o2755)).unwrap();
        let seen = std::fs::symlink_metadata(&made).unwrap();
        let prepared = prepare_tree_dir(
            made.clone(),
            false,
            false,
            seen,
            2,
            0o040750,
            1_000_000,
            None,
            no_dir_metadata(),
        );
        assert_eq!(prepared.result, EntryResult::Committed);
        assert_eq!(mode(&made), 0o2750, "the widening keeps the setgid bit");
        let (failures, _, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(mode(&made), 0o2750, "the final pass keeps it too");

        // CodeRabbit on #1648 (review 6427317053, inline 4990678994): a
        // chmod by an owner outside the directory's group clears its
        // setgid bit, simulated here (the test's owner is in its group).
        // A chmod that changes nothing is not made, in the widening or in
        // the final pass, so a 2755 directory asked for 0755 keeps the bit
        // with no warning. Review 6429761720 (architecture): a widening
        // that lost the bit let the children written next take another
        // group, so a chmod that would lose it is not made before the final
        // pass: a 2555 directory, which needs its owner's rwx bits, fails
        // with a warning, keeps its mode, and has nothing to restore.
        for (start, strict) in [
            (0o2755, false),
            (0o2755, true),
            (0o2555, false),
            (0o2555, true),
        ] {
            let d = parent.join(format!("stripped-{start:o}-{strict}"));
            std::fs::create_dir(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(start)).unwrap();
            let seen = std::fs::symlink_metadata(&d).unwrap();
            let mut meta = no_dir_metadata();
            meta.fail_on_metadata_loss = strict;
            CLEARS_SETGID.with(|c| c.set(true));
            let prepared = prepare_tree_dir(
                d.clone(),
                false,
                true,
                seen,
                3,
                0o040755,
                1_000_000,
                None,
                meta,
            );
            let prepared_mode = mode(&d);
            let (result, warning) = (prepared.result, prepared.warning.clone());
            let (failures, lost, _) = finalize_pending_dirs(
                prepared.pending.into_iter().collect(),
                prepared.widened,
                &|| false,
            );
            CLEARS_SETGID.with(|c| c.set(false));
            let case = format!("{start:o} strict={strict}");
            if start == 0o2755 {
                assert_eq!(
                    prepared_mode, 0o2755,
                    "{case}: no chmod that changes nothing"
                );
                assert_eq!(mode(&d), 0o2755, "{case}: nor in the final pass");
                assert!(failures.is_empty(), "{case}: {failures:?}");
                assert!(lost.is_empty(), "{case}: {lost:?}");
                continue;
            }
            assert_eq!(result, EntryResult::Failed(EntryFailure::LocalIo), "{case}");
            assert!(
                warning.as_deref().is_some_and(|w| w.contains("setgid")),
                "{case}: {warning:?}"
            );
            assert_eq!(prepared_mode, 0o2555, "{case}: no chmod that loses it");
            assert_eq!(mode(&d), 0o2555, "{case}: nothing to restore");
            assert!(failures.is_empty() && lost.is_empty(), "{case}");
        }

        // A directory this download made, which only a narrowing would
        // change, is left as its mkdir made it: no chmod before the final
        // pass. The final mode's chmod then loses the bit, reported as
        // before.
        let made = parent.join("made-narrowed");
        std::fs::create_dir(&made).unwrap();
        std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o2775)).unwrap();
        let seen = std::fs::symlink_metadata(&made).unwrap();
        CLEARS_SETGID.with(|c| c.set(true));
        let prepared = prepare_tree_dir(
            made.clone(),
            false,
            false,
            seen,
            4,
            0o040750,
            1_000_000,
            None,
            no_dir_metadata(),
        );
        let prepared_mode = mode(&made);
        let (failures, lost, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        CLEARS_SETGID.with(|c| c.set(false));
        assert_eq!(prepared_mode, 0o2775, "left as its mkdir made it");
        assert_eq!(mode(&made), 0o0750, "the final mode, without the bit");
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(lost.len(), 1, "{lost:?}");

        // The same directory when the walk ends early: it is not left as
        // its mkdir made it, wider than the entry asks, but gets the
        // entry's mode (internal review of the round 12 fix).
        for (peer, after) in [(0o040750, 0o0750), (0o040700, 0o0700)] {
            let made = parent.join(format!("made-narrowed-dropped-{peer:o}"));
            std::fs::create_dir(&made).unwrap();
            std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o2775)).unwrap();
            let seen = std::fs::symlink_metadata(&made).unwrap();
            CLEARS_SETGID.with(|c| c.set(true));
            let prepared = prepare_tree_dir(
                made.clone(),
                false,
                false,
                seen,
                4,
                peer,
                1_000_000,
                None,
                no_dir_metadata(),
            );
            let prepared_mode = mode(&made);
            drop(prepared);
            CLEARS_SETGID.with(|c| c.set(false));
            assert_eq!(prepared_mode, 0o2775, "{peer:o}: left as made while out");
            assert_eq!(
                mode(&made),
                after,
                "{peer:o}: the entry's mode at the early end"
            );
        }

        // A setgid bit the widening loses although it was predicted kept
        // (more groups than a server takes, a squashed root): the entry
        // fails with a warning and no identity, so no child is written
        // into it, and its widening is undone at once (the bit cannot be
        // given back by this user). Onda's review of round 12: the
        // identity was kept, and the walk still wrote the children.
        let d = parent.join("mispredicted");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o2555)).unwrap();
        let seen = std::fs::symlink_metadata(&d).unwrap();
        CLEARS_SETGID.with(|c| c.set(true));
        PREDICTS_SETGID_KEPT.with(|c| c.set(true));
        let prepared = prepare_tree_dir(
            d.clone(),
            false,
            true,
            seen,
            5,
            0o040755,
            1_000_000,
            None,
            no_dir_metadata(),
        );
        PREDICTS_SETGID_KEPT.with(|c| c.set(false));
        CLEARS_SETGID.with(|c| c.set(false));
        assert_eq!(prepared.result, EntryResult::Failed(EntryFailure::LocalIo));
        assert!(prepared.identity.is_none(), "no directory for its children");
        assert!(
            prepared.pending.is_none(),
            "nothing left for the final pass"
        );
        assert!(
            prepared
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("took its setgid bit away")),
            "{:?}",
            prepared.warning
        );
        assert_eq!(mode(&d), 0o0555, "the widening undone before it returns");

        // A bit someone else changes during the walk stays as they left
        // it: a sticky bit set after the preparation is not taken away by
        // the final mode.
        let d = root.path().join("made-sticky");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o0755)).unwrap();
        let seen = std::fs::symlink_metadata(&d).unwrap();
        let prepared = prepare_tree_dir(
            d.clone(),
            false,
            true,
            seen,
            4,
            0o040750,
            1_000_000,
            None,
            no_dir_metadata(),
        );
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o1755)).unwrap();
        let (failures, lost, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        assert!(failures.is_empty(), "{failures:?}");
        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(mode(&d), 0o1750, "the peer's rwx, the sticky bit kept");
    }

    /// CodeRabbit on #1648 (review 6429761720, architecture): a widening
    /// whose read-back failed armed nothing, so a later failure left the
    /// owner's rwx bits on the directory. The record is armed with the
    /// mode the set asked and the entry fails, which restores it at once.
    #[cfg(unix)]
    #[test]
    fn a_widening_that_cannot_be_read_back_is_undone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let root = tempfile::tempdir().unwrap();
        let d = root.path().join("d");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();
        let seen = std::fs::symlink_metadata(&d).unwrap();
        FAIL_WIDEN_READBACK.with(|f| f.set(true));
        let prepared = prepare_tree_dir(
            d.clone(),
            false,
            true,
            seen,
            1,
            0o040755,
            1_000_000,
            None,
            no_dir_metadata(),
        );
        assert!(
            !FAIL_WIDEN_READBACK.with(|f| f.get()),
            "the seam was reached"
        );
        assert_eq!(prepared.result, EntryResult::Failed(EntryFailure::LocalIo));
        assert!(prepared.pending.is_none());
        assert!(prepared.identity.is_none(), "no directory for its children");
        assert_eq!(mode(&d), 0o555, "undone before it returns");
    }

    /// CodeRabbit on #1648 (review 6429761720, architecture): in strict
    /// mode a failed access ACL write only marked the result incomplete,
    /// and the final pass still wrote the default ACL and the source's
    /// mode, which rewrites the mask of the ACL the directory keeps. Once a
    /// write fails nothing after it is made: the directory keeps its own
    /// ACLs and mode and its row is `MetadataNotApplied`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_strict_failure_stops_the_directory_metadata() {
        use crate::aerorsync::real_wire::RsyncAcl;
        use posix_acl::{PosixACL, Qualifier, ACL_READ};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let uid = std::fs::metadata(&dir).unwrap().uid();
        let other = if uid == 65534 { 65533 } else { 65534 };
        let mut own = PosixACL::read_acl(&dir).unwrap();
        own.set(Qualifier::User(other), ACL_READ);
        if own.write_acl(&dir).is_err() || PosixACL::new(0o750).write_default_acl(&dir).is_err() {
            eprintln!("SKIP: {} carries no POSIX ACLs", root.path().display());
            return;
        }
        let acls = |p: &Path| {
            (
                PosixACL::read_acl(p).unwrap().as_text(),
                PosixACL::read_default_acl(p).unwrap().as_text(),
            )
        };
        let (own_acls, own_mode) = (acls(&dir), mode(&dir));
        let seen = std::fs::symlink_metadata(&dir).unwrap();
        let prepared = prepare_tree_dir(
            dir.clone(),
            false,
            true,
            seen,
            1,
            0o040710,
            1_000_000,
            None,
            DirMetadata {
                access_acl: Some(RsyncAcl::empty()),
                default_acl: Some(RsyncAcl::empty()),
                xattrs: None,
                fail_on_metadata_loss: true,
            },
        );
        assert_eq!(prepared.result, EntryResult::Committed);
        crate::aerorsync::acl_fs::set_forced_enotsup(true);
        let (failures, lost, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        crate::aerorsync::acl_fs::set_forced_enotsup(false);
        assert_eq!(failures, vec![(1, EntryFailure::MetadataNotApplied)]);
        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(acls(&dir), own_acls, "no ACL written after the failure");
        assert_eq!(mode(&dir), own_mode, "nor the source's mode");

        // Only the default ACL fails, after the access ACL was written
        // (internal review of the round 12 fix): the directory keeps the
        // mode that ACL gave it and its own default ACL. Its widening is
        // forgotten, not undone: the peer's 0755 is also the widened mode
        // of this 0555 directory, so an undo would chmod it back to 0555,
        // a write after the known failure that rewrites the ACL just set.
        let dir = root.path().join("d2");
        std::fs::create_dir(&dir).unwrap();
        let mut own = PosixACL::read_acl(&dir).unwrap();
        own.set(Qualifier::User(other), ACL_READ);
        own.write_acl(&dir).unwrap();
        PosixACL::new(0o750).write_default_acl(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let own_default = acls(&dir).1;
        let seen = std::fs::symlink_metadata(&dir).unwrap();
        let prepared = prepare_tree_dir(
            dir.clone(),
            false,
            true,
            seen,
            2,
            0o040755,
            1_000_000,
            None,
            DirMetadata {
                access_acl: Some(RsyncAcl::empty()),
                default_acl: Some(RsyncAcl::empty()),
                xattrs: None,
                fail_on_metadata_loss: true,
            },
        );
        assert_eq!(prepared.result, EntryResult::Committed);
        assert_eq!(mode(&dir), 0o755, "widened");
        crate::aerorsync::acl_fs::set_forced_default_enotsup(true);
        let (failures, lost, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        crate::aerorsync::acl_fs::set_forced_default_enotsup(false);
        assert_eq!(failures, vec![(2, EntryFailure::MetadataNotApplied)]);
        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(
            PosixACL::read_acl(&dir)
                .unwrap()
                .get(Qualifier::User(other)),
            None,
            "the source's access ACL was written"
        );
        assert_eq!(acls(&dir).1, own_default, "its own default ACL");
        assert_eq!(
            mode(&dir),
            0o755,
            "the mode the access ACL gave, not undone"
        );

        // The same with the time set failing too (Onda's review of round
        // 12): the row is `LocalIo`, and the widening is still forgotten,
        // not undone through the error path.
        let dir = root.path().join("d3");
        std::fs::create_dir(&dir).unwrap();
        PosixACL::new(0o750).write_default_acl(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let own_default = acls(&dir).1;
        let seen = std::fs::symlink_metadata(&dir).unwrap();
        let prepared = prepare_tree_dir(
            dir.clone(),
            false,
            true,
            seen,
            3,
            0o040755,
            1_000_000,
            None,
            DirMetadata {
                access_acl: Some(RsyncAcl::empty()),
                default_acl: Some(RsyncAcl::empty()),
                xattrs: None,
                fail_on_metadata_loss: true,
            },
        );
        assert_eq!(prepared.result, EntryResult::Committed);
        crate::aerorsync::acl_fs::set_forced_default_enotsup(true);
        FAIL_DIR_TIME.with(|f| f.set(true));
        let (failures, lost, _) = finalize_pending_dirs(
            prepared.pending.into_iter().collect(),
            prepared.widened,
            &|| false,
        );
        crate::aerorsync::acl_fs::set_forced_default_enotsup(false);
        assert!(
            !FAIL_DIR_TIME.with(|f| f.replace(false)),
            "the seam was reached"
        );
        assert_eq!(failures, vec![(3, EntryFailure::LocalIo)]);
        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(acls(&dir).1, own_default, "its own default ACL");
        assert_eq!(mode(&dir), 0o755, "not undone through the error path");
    }

    /// CodeRabbit on #1648 (review 6427317053, inline 4990678997): a child
    /// whose final mode failed was restored only at the end of the pass,
    /// after its parent had its own final mode, which can take away the
    /// search bit the restore needs: the child kept the owner's rwx the
    /// walk gave it. It is restored before the pass moves on.
    #[cfg(unix)]
    #[test]
    fn a_failed_child_is_restored_before_its_parent_is_set() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("p");
        let child = parent.join("c");
        std::fs::create_dir_all(&child).unwrap();
        set(&parent, 0o600);
        let refused = open_tree_dir(&child, false).is_err();
        set(&parent, 0o755);
        if !refused {
            eprintln!("SKIP: a parent without its search bit does not stop the open here (root)");
            return;
        }
        set(&child, 0o755);
        let mut widened = WidenedDirs::default();
        widened.arm(WidenedDir {
            path: child.clone(),
            follow: false,
            identity: identity_of(&std::fs::symlink_metadata(&child).unwrap()),
            mode: 0o555,
            wide: 0o755,
        });
        let pending = vec![
            pending_dir_at(1, &parent, 0o040600, 1_000_000),
            pending_dir_at(2, &child, 0o040555, 1_000_000),
        ];
        on_prepare(&child, |stage| {
            if stage == PrepareStage::BeforeFinalMode {
                FAIL_FINAL_MODE.with(|f| f.set(true));
            }
        });
        let (failures, _, stopped) = finalize_pending_dirs(pending, widened, &|| false);
        assert_eq!(mode(&parent), 0o600, "the parent's final mode is set");
        set(&parent, 0o755);
        assert_eq!(failures, vec![(2, EntryFailure::LocalIo)]);
        assert!(!stopped);
        assert_eq!(mode(&child), 0o555, "restored before its parent was set");
    }

    /// CodeRabbit on #1648 (review 6422950006, tree_driver.rs:1980-1981):
    /// a cancel does not stop a blocking pass already running. Dropping
    /// the pass's future while it sets one directory tells it to stop:
    /// that directory finishes, the next one (its parent, deepest first)
    /// is not set, and gets the mode recorded for it back.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_final_pass_stops_before_its_next_directory_and_restores() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("p");
        let child = parent.join("c");
        std::fs::create_dir_all(&child).unwrap();
        let mut widened = WidenedDirs::default();
        for dir in [&parent, &child] {
            set(dir, 0o755);
            widened.arm(WidenedDir {
                path: dir.clone(),
                follow: false,
                identity: identity_of(&std::fs::symlink_metadata(dir).unwrap()),
                mode: 0o500,
                wide: 0o755,
            });
        }
        let pending = vec![
            pending_dir_at(1, &parent, 0o040555, 1_000_000),
            pending_dir_at(2, &child, 0o040555, 1_000_000),
        ];
        const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        on_prepare(&child, move |stage| {
            if stage == PrepareStage::BeforeFinalize {
                let _ = reached_tx.send(());
                let _ = go_rx.recv_timeout(WAIT);
            }
        });
        let task = tokio::spawn(async move {
            let mut results = vec![(1, EntryResult::Committed), (2, EntryResult::Committed)];
            apply_pending_dirs(
                pending,
                widened,
                &mut results,
                &mut Vec::new(),
                crate::aerorsync::transport::CancelHandle::inert(),
            )
            .await
        });
        let reached = tokio::task::spawn_blocking(move || reached_rx.recv_timeout(WAIT))
            .await
            .unwrap();
        if reached.is_err() {
            task.abort();
            panic!("the final pass never reached the child");
        }
        task.abort();
        assert!(matches!(task.await, Err(e) if e.is_cancelled()));
        go_tx.send(()).unwrap();
        assert!(
            eventually(|| mode(&child) == 0o555).await,
            "the directory being set when the future was dropped finishes: {:o}",
            mode(&child)
        );
        assert!(
            eventually(|| mode(&parent) == 0o500).await,
            "the next one is not set and gets its recorded mode back: {:o}",
            mode(&parent)
        );
        assert_ne!(
            std::fs::metadata(&parent).unwrap().mtime(),
            1_000_000,
            "nor its time"
        );
        set(&parent, 0o755);
        set(&child, 0o755);
    }

    /// External review of round 10: a final pass that fails before it
    /// changes a directory's mode (here its open, refused once) must not
    /// take a mode someone else set meanwhile for its own, or the restore
    /// would undo it.
    #[cfg(unix)]
    #[test]
    fn a_failure_before_the_final_mode_does_not_undo_another_change() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("p");
        let dir = parent.join("d");
        std::fs::create_dir_all(&dir).unwrap();
        set(&parent, 0o000);
        let refused = open_tree_dir(&dir, false).is_err();
        set(&parent, 0o755);
        if !refused {
            eprintln!("SKIP: a 0000 parent does not stop the open here (root)");
            return;
        }
        set(&dir, 0o755);
        let mut widened = WidenedDirs::default();
        widened.arm(WidenedDir {
            path: dir.clone(),
            follow: false,
            identity: identity_of(&std::fs::symlink_metadata(&dir).unwrap()),
            mode: 0o555,
            wide: 0o755,
        });
        let pending = vec![pending_dir_at(1, &dir, 0o040555, 1_000_000)];
        let (p, d) = (parent.clone(), dir.clone());
        on_prepare(&dir, move |stage| match stage {
            PrepareStage::BeforeFinalize => {
                // Another session sets its own mode, then the open fails.
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o750)).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            PrepareStage::FinalizeFailed => {
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            _ => {}
        });
        let (failures, _, stopped) = finalize_pending_dirs(pending, widened, &|| false);
        set(&parent, 0o755);
        assert_eq!(failures, vec![(1, EntryFailure::LocalIo)]);
        assert!(!stopped);
        assert_eq!(mode(&dir), 0o750, "the other session's mode is kept");
    }

    /// External review of round 10, second pass: a final mode set that
    /// fails with no access ACL written must not take a mode someone else
    /// set since the open for the pass's own, or the restore would undo it.
    #[cfg(unix)]
    #[test]
    fn a_failed_final_mode_without_an_acl_does_not_undo_another_change() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut widened = WidenedDirs::default();
        widened.arm(WidenedDir {
            path: dir.clone(),
            follow: false,
            identity: identity_of(&std::fs::symlink_metadata(&dir).unwrap()),
            mode: 0o555,
            wide: 0o755,
        });
        let pending = vec![pending_dir_at(1, &dir, 0o040555, 1_000_000)];
        let d = dir.clone();
        on_prepare(&dir, move |stage| {
            if stage == PrepareStage::BeforeFinalMode {
                // Another session sets its own mode, then the set fails.
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o750)).unwrap();
                FAIL_FINAL_MODE.with(|f| f.set(true));
            }
        });
        let (failures, _, stopped) = finalize_pending_dirs(pending, widened, &|| false);
        assert_eq!(failures, vec![(1, EntryFailure::LocalIo)]);
        assert!(!stopped);
        assert_eq!(mode(&dir), 0o750, "the other session's mode is kept");
    }

    /// CodeRabbit on #1648 (review 6426508488, tree_driver.rs:2517): the
    /// driver's cancel handle reaches the final pass too. Cancelled while
    /// the future is still awaited and a child is being set, the pass
    /// finishes that child, does not set its parent, gives the parent its
    /// recorded mode back and returns `Cancelled`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_cancel_handle_stops_the_final_pass_before_its_next_directory() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("p");
        let child = parent.join("c");
        std::fs::create_dir_all(&child).unwrap();
        let mut widened = WidenedDirs::default();
        for dir in [&parent, &child] {
            set(dir, 0o755);
            widened.arm(WidenedDir {
                path: dir.clone(),
                follow: false,
                identity: identity_of(&std::fs::symlink_metadata(dir).unwrap()),
                mode: 0o500,
                wide: 0o755,
            });
        }
        let pending = vec![
            pending_dir_at(1, &parent, 0o040555, 1_000_000),
            pending_dir_at(2, &child, 0o040555, 1_000_000),
        ];
        const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        on_prepare(&child, move |stage| {
            if stage == PrepareStage::BeforeFinalize {
                let _ = reached_tx.send(());
                let _ = go_rx.recv_timeout(WAIT);
            }
        });
        let cancel = crate::aerorsync::transport::CancelHandle::inert();
        let handle = cancel.clone();
        let task = tokio::spawn(async move {
            let mut results = vec![(1, EntryResult::Committed), (2, EntryResult::Committed)];
            apply_pending_dirs(pending, widened, &mut results, &mut Vec::new(), handle).await
        });
        let reached = tokio::task::spawn_blocking(move || reached_rx.recv_timeout(WAIT))
            .await
            .unwrap();
        if reached.is_err() {
            task.abort();
            panic!("the final pass never reached the child");
        }
        cancel.cancel();
        go_tx.send(()).unwrap();
        let result = tokio::time::timeout(WAIT, task)
            .await
            .expect("the pass ends")
            .unwrap();
        assert!(
            matches!(
                &result,
                Err(e) if matches!(e.kind, crate::aerorsync::types::AerorsyncErrorKind::Cancelled)
            ),
            "{result:?}"
        );
        assert_eq!(mode(&child), 0o555, "the directory being set finishes");
        assert_eq!(
            mode(&parent),
            0o500,
            "the next one gets its recorded mode back"
        );
        assert_ne!(std::fs::metadata(&parent).unwrap().mtime(), 1_000_000);
        set(&parent, 0o755);
        set(&child, 0o755);
    }

    /// Independent review of B3a: directory modes are applied after the
    /// children, deepest first. The parent here loses its search bit, so
    /// its child can be reached only if the child is set first.
    #[cfg(unix)]
    #[tokio::test]
    async fn directory_modes_are_applied_last_and_deepest_first() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("p");
        let child = parent.join("c");
        std::fs::create_dir_all(&child).unwrap();
        let pending = vec![
            pending_dir_at(1, &parent, 0o040600, 1_000_000),
            pending_dir_at(2, &child, 0o040500, 2_000_000),
        ];
        let mut results = vec![(1, EntryResult::Committed), (2, EntryResult::Committed)];
        apply_pending_dirs(
            pending,
            WidenedDirs::default(),
            &mut results,
            &mut Vec::new(),
            crate::aerorsync::transport::CancelHandle::inert(),
        )
        .await
        .unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let mtime = |p: &Path| {
            std::fs::metadata(p)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };
        assert_eq!(results[0].1, EntryResult::Committed);
        assert_eq!(results[1].1, EntryResult::Committed);
        assert_eq!(mode(&parent), 0o600);
        assert_eq!(mtime(&parent), 1_000_000);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mode(&child), 0o500);
        assert_eq!(mtime(&child), 2_000_000);
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Reproduces the `drive_download_tree` hang when a remote sender streams
    /// more than the real 16 MiB `EARLY_BYTES` cap (e.g. a huge incremental
    /// directory segment) while the client is blocked writing signatures for a
    /// local baseline in `send_tree_file_request`, and the remote then closes
    /// the channel without ever granting write room.
    #[tokio::test]
    async fn drive_download_tree_observes_channel_close_past_early_bytes_cap() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use crate::aerorsync::russh_session_transport::RusshSessionTransport;
        use crate::aerorsync::ssh_transport::{SshHostKeyPolicy, SshTransportConfig};
        use crate::aerorsync::transport::RemoteExecRequest;
        use secrecy::SecretString;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        struct FloodsLookaheadThenCloses {
            initial_bytes: Vec<u8>,
            flood_bytes: usize,
            channel: Option<russh::Channel<russh::server::Msg>>,
            flood_started: Arc<AtomicBool>,
            flood_sent: Arc<AtomicUsize>,
        }

        impl russh::server::Handler for FloodsLookaheadThenCloses {
            type Error = russh::Error;

            async fn auth_password(
                &mut self,
                _user: &str,
                _password: &str,
            ) -> Result<russh::server::Auth, Self::Error> {
                Ok(russh::server::Auth::Accept)
            }

            async fn channel_open_session(
                &mut self,
                channel: russh::Channel<russh::server::Msg>,
                reply: russh::server::ChannelOpenHandle,
                _session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                // Keep the server channel alive so russh does not auto-adjust
                // the receive window once our task stops reading.
                self.channel = Some(channel);
                reply.accept().await;
                Ok(())
            }

            async fn exec_request(
                &mut self,
                channel: russh::ChannelId,
                _data: &[u8],
                session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                session.channel_success(channel)?;
                session.data(channel, self.initial_bytes.clone())?;
                let mut srv_channel = self.channel.take().expect("opened channel");
                let handle = session.handle();
                let flood_bytes = self.flood_bytes;
                let flood_started = Arc::clone(&self.flood_started);
                let flood_sent = Arc::clone(&self.flood_sent);
                tokio::spawn(async move {
                    // Drain only until the client enters `send_tree_file_request`
                    // (preamble + 4-byte filter mux frame < 100 B). Then keep
                    // `srv_channel` alive without calling `wait()` so the
                    // server's 512-byte receive window stays closed forever.
                    let mut received = 0usize;
                    while received < 100 {
                        match srv_channel.wait().await {
                            Some(russh::ChannelMsg::Data { data }) => received += data.len(),
                            Some(_) => continue,
                            None => return,
                        }
                    }
                    flood_started.store(true, Ordering::SeqCst);
                    let chunk = vec![b'z'; 64 * 1024];
                    let mut sent = 0usize;
                    while sent < flood_bytes {
                        if handle.data(channel, chunk.clone()).await.is_err() {
                            break;
                        }
                        sent += chunk.len();
                        flood_sent.store(sent, Ordering::SeqCst);
                    }
                    let _ = handle.eof(channel).await;
                    let _ = handle.close(channel).await;
                    drop(srv_channel);
                });
                Ok(())
            }
        }

        // Build server preamble + initial dir_flist (`CF_INC_RECURSE`, Product
        // flags: `-c` sets `always_checksum = true`, no uid/gid lists)
        // containing `.` and `big.bin`.
        let mut o = opts();
        o.always_checksum = true;
        o.preserve_uid = false;
        o.preserve_gid = false;
        o.preserve_devices = false;
        o.preserve_specials = false;
        let mut dot = sample_entry(".");
        dot.mode = 0o040_755;
        dot.size = 0;
        let mut big = sample_entry("big.bin");
        big.size = 256 * 1024;
        big.checksum = vec![0u8; 16];
        let mut codec = FileListCodecState::new();
        let mut flist = encode_file_list_entry(&dot, &o, &mut codec);
        flist.extend_from_slice(&encode_file_list_entry(&big, &o, &mut codec));
        flist.extend_from_slice(&encode_file_list_terminator(&o));

        let mut initial_bytes = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x80 | CF_INC_RECURSE,
            checksum_algos: "xxh128".to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0x1234_5678,
            consumed: 0,
        });
        initial_bytes.extend_from_slice(&mux_frame(&flist));

        // Local destination already has a 256 KiB basis for `big.bin`, so
        // `send_tree_file_request` writes ~5 KiB of block signatures (> the
        // server's 512-byte receive window) and blocks in `write_piece`.
        let dest_dir = tempfile::tempdir().unwrap();
        std::fs::write(dest_dir.path().join("big.bin"), vec![0x42u8; 256 * 1024]).unwrap();

        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let server_cfg = Arc::new({
            let mut cfg = russh::server::Config::default();
            cfg.keys = vec![host_key];
            cfg.window_size = 512;
            cfg
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Exceed the real 16 MiB `EARLY_BYTES` cap (2 * 8 MiB channel window).
        let flood_bytes = 16 * 1024 * 1024 + 128 * 1024;
        let flood_started = Arc::new(AtomicBool::new(false));
        let flood_started_srv = Arc::clone(&flood_started);
        let flood_sent = Arc::new(AtomicUsize::new(0));
        let flood_sent_srv = Arc::clone(&flood_sent);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let session = russh::server::run_stream(
                server_cfg,
                stream,
                FloodsLookaheadThenCloses {
                    initial_bytes,
                    flood_bytes,
                    channel: None,
                    flood_started: flood_started_srv,
                    flood_sent: flood_sent_srv,
                },
            )
            .await;
            let _ = session.expect("ssh session").await;
        });

        let transport = RusshSessionTransport::connect(SshTransportConfig {
            host: "127.0.0.1".into(),
            port,
            username: "test".into(),
            private_key_path: std::path::PathBuf::from("/dev/null"),
            connect_timeout_ms: 5_000,
            io_timeout_ms: 30_000,
            worker_idle_poll_ms: 250,
            max_frame_size: 1 << 20,
            host_key_policy: SshHostKeyPolicy::AcceptAny,
            probe_request: RemoteExecRequest {
                program: "rsync".into(),
                args: vec!["--version".into()],
                environment: Vec::new(),
            },
            auth_password: Some(SecretString::from("any".to_string())),
            auth_agent: false,
            pinned_private_key: None,
            pinned_password: false,
        })
        .await
        .expect("login");

        let mut driver = AerorsyncDriver::new(transport, CancelHandle::inert());
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            driver.drive_download_tree(
                RemoteCommandSpec::download("/remote/tree/"),
                dest_dir.path(),
                TreeDownloadOptions::default(),
                &CurrentDeltaSyncBridge::new(),
                &mut CollectingSink::default(),
            ),
        )
        .await
        .expect("drive_download_tree must not hang when peer closes after >16 MiB unread output")
        .expect_err("closed channel without write room must fail");
        assert!(
            flood_started.load(Ordering::SeqCst),
            "server must have flooded past the 16 MiB EARLY_BYTES cap"
        );
        assert!(
            flood_sent.load(Ordering::SeqCst) >= flood_bytes,
            "server must have sent all >16 MiB before closing, sent {}",
            flood_sent.load(Ordering::SeqCst)
        );
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err}");
        assert!(err.detail.contains("the command ended"), "{err}");
    }
}
