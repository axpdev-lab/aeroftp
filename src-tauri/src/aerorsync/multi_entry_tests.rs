//! B1 oracles: multi-entry file lists decoded, and re-encoded, against the
//! versioned wire captures of B0 (`capture/artifacts_real/frozen/b0c0/`)
//! and of the B1 addendum (`capture/artifacts_real/frozen/b1/`, `b1-*`).
//!
//! The captures are versioned, so a missing one fails the test instead of
//! skipping it. For a test that reads a capture, the reference for its
//! expected values is the byte listing `capture/decode_rsync_wire.py`
//! prints for that capture, and the source of truth is the capture itself:
//! where such a test re-encodes what it decoded, it compares the result
//! with the capture byte for byte. The other tests (limits, ceilings,
//! refusals, encoder preconditions) build their input in code: they have
//! no listing, and what they expect is the property each one names.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

#![cfg(test)]

use std::io::Read;
use std::path::PathBuf;

use crate::aerorsync::real_wire::{
    decode_delta_stream, decode_file_list_entry, decode_id_list, decode_ndx, decode_varint,
    encode_file_list_entry, encode_file_list_terminator, encode_file_list_terminator_with_io_error,
    encode_id_list, encode_varint, encode_varlong, incomplete_entry_needs, is_directory_mode,
    is_incomplete_entry, is_regular_mode, reassemble_msg_data, take_parse_work,
    try_encode_file_list_entry, AclNamedEntry, AclPrincipal, AclWireEntry, FileListAcls,
    FileListCodecState, FileListDecodeOptions, FileListDecodeOutcome, FileListEntry,
    FileListStreamDecoder, IdNameList, MuxPoll, MuxStreamReader, NdxState, Rdev, RealWireError,
    RsyncAcl, XattrPair, XattrWireEntry, CF_SAFE_FLIST, MAXPATHLEN, MAX_ACL_NAMED_ENTRIES,
    MAX_ACL_NAME_LEN, MAX_FILE_LIST_ENTRY_BYTES, MAX_FULL_DATUM, MAX_XATTR_NAME_LEN,
    MAX_XATTR_PAIRS, NDX_FLIST_EOF, NDX_FLIST_OFFSET, XMIT_EXTENDED_FLAGS, XMIT_GROUP_NAME_FOLLOWS,
    XMIT_HLINKED, XMIT_HLINK_FIRST, XMIT_LONG_NAME, XMIT_MOD_NSEC, XMIT_SAME_GID, XMIT_SAME_MODE,
    XMIT_SAME_NAME, XMIT_SAME_RDEV_MAJOR, XMIT_SAME_TIME, XMIT_SAME_UID, XMIT_TOP_DIR,
    XMIT_USER_NAME_FOLLOWS,
};
use crate::aerorsync::session_state::{
    AclTable, SessionTable, SessionTableError, SessionTables, MAX_SESSION_ACLS,
    MAX_SESSION_ID_NAMES, MAX_SESSION_XATTR_SETS,
};

const B0C0_REL: &str = "src/aerorsync/capture/artifacts_real/frozen/b0c0";
/// The B1 addendum captures (`capture/b1_wire_campaign.py`), named `b1-*`.
const B1_REL: &str = "src/aerorsync/capture/artifacts_real/frozen/b1";
/// `CF_VARINT_FLIST_FLAGS`: set by a 3.2+ server that saw the client's `v`.
/// It decides both the flag encoding and whether the checksum and
/// compression lists are negotiated at all (`compat.c`).
const CF_VARINT_FLIST_FLAGS: i64 = 1 << 7;
const MTIME: i64 = 1_700_000_000;
const DIR_MODE: u32 = 0o040_775;
const FILE_MODE: u32 = 0o100_644;

// ---------------------------------------------------------------------------
// Capture access
// ---------------------------------------------------------------------------

/// One file of a capture, transparently gunzipped when only the `.gz`
/// copy is versioned (captures above 256 KiB).
fn capture_bytes(run: &str, file: &str) -> Vec<u8> {
    let rel = if run.starts_with("b1-") {
        B1_REL
    } else {
        B0C0_REL
    };
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(rel)
        .join(run);
    if let Ok(bytes) = std::fs::read(dir.join(file)) {
        return bytes;
    }
    let gz = dir.join(format!("{file}.gz"));
    let compressed = std::fs::read(&gz).unwrap_or_else(|e| {
        panic!(
            "capture {run}/{file} missing ({e}): the b0c0 and b1 oracles are \
             versioned, so this is a broken checkout, not a reason to skip"
        )
    });
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(compressed.as_slice())
        .read_to_end(&mut out)
        .expect("gunzip capture");
    out
}

/// The server's compat flags: the varint after its protocol version.
fn server_compat(run: &str) -> (i64, usize) {
    let out = capture_bytes(run, "capture_out.bin");
    decode_varint(&out[4..]).expect("compat flags")
}

/// True when the capture's own server command carries `-z`: the session
/// negotiated a compression algo (zstd in the p9z capture), so its item
/// answers use the compressed byte-tag token framing instead of the raw
/// int32 tokens of a no-`-z` session.
fn capture_compressed(run: &str) -> bool {
    let command = String::from_utf8(capture_bytes(run, "remote_command.txt")).expect("utf-8");
    command
        .split_whitespace()
        .find(|a| a.starts_with('-') && !a.starts_with("--"))
        .is_some_and(|b| b.split('.').next().unwrap_or("").contains('z'))
}

/// Raw bytes of the direction that carries the file list (the sender)
/// and the offset where multiplexing starts in it.
///
/// Both sides open with the protocol version. The server adds its compat
/// flags varint and, last, the checksum seed. When the compat flags carry
/// `CF_VARINT_FLIST_FLAGS` each side then sends its checksum list (and its
/// compression list under `-z`), one length byte and the names; a server
/// older than 3.2 never sets the flag, and neither side sends a list
/// (measured against 3.1.3: server `1f000000 3f <seed>`, client `1f000000`).
fn sender_raw(run: &str) -> (Vec<u8>, usize) {
    let (compat, compat_len) = server_compat(run);
    let negotiated = compat & CF_VARINT_FLIST_FLAGS != 0;
    let command = String::from_utf8(capture_bytes(run, "remote_command.txt")).expect("utf-8");
    let compress = capture_compressed(run);
    let skip_lists = |raw: &[u8], mut at: usize| {
        if negotiated {
            for _ in 0..if compress { 2 } else { 1 } {
                at += 1 + raw[at] as usize;
            }
        }
        at
    };
    if command.contains("--sender") {
        let raw = capture_bytes(run, "capture_out.bin");
        let start = skip_lists(&raw, 4 + compat_len) + 4;
        (raw, start)
    } else {
        let raw = capture_bytes(run, "capture_in.bin");
        let start = skip_lists(&raw, 4);
        (raw, start)
    }
}

/// The sender's application stream: every `MSG_DATA` payload, in order.
fn sender_app_stream(run: &str) -> Vec<u8> {
    let (raw, start) = sender_raw(run);
    reassemble_msg_data(&raw[start..])
        .expect("sender stream demultiplexes")
        .app_stream
}

/// Options for the flag strings of the campaign: protocol 31 negotiated,
/// `CF_VARINT_FLIST_FLAGS` on, xxh128 (16 bytes) when `-c` is present.
/// `full` is `-a` (the server sees `-logD`); otherwise `-rltp` (`-l` only).
fn options(full: bool, checksum: bool) -> FileListDecodeOptions {
    FileListDecodeOptions {
        protocol: 31,
        xfer_flags_as_varint: true,
        always_checksum: checksum,
        csum_len: 16,
        preserve_uid: full,
        preserve_gid: full,
        preserve_acls: false,
        preserve_xattrs: false,
        preserve_links: true,
        preserve_devices: full,
        preserve_specials: full,
        safe_file_list: true,
        require_utf8_names: false,
    }
}

/// Options read from the capture's own server command, the way the driver
/// reads them from the argv it sends: short options are the letters before
/// the `.`, and `i` after it is incremental recursion. Returns the options
/// and whether the session is incremental.
fn options_from_capture(run: &str) -> (FileListDecodeOptions, bool) {
    let command = String::from_utf8(capture_bytes(run, "remote_command.txt")).expect("utf-8");
    let bundle = command
        .split_whitespace()
        .find(|a| a.starts_with('-') && !a.starts_with("--"))
        .unwrap_or_else(|| panic!("{run}: no short-option bundle in {command:?}"));
    let (short, caps) = bundle.split_once('.').unwrap_or((bundle, ""));
    let has = |c: char| short.contains(c);
    let options = FileListDecodeOptions {
        protocol: 31,
        xfer_flags_as_varint: server_compat(run).0 & CF_VARINT_FLIST_FLAGS != 0,
        always_checksum: has('c'),
        csum_len: 16,
        preserve_uid: has('o'),
        preserve_gid: has('g'),
        preserve_acls: has('A'),
        preserve_xattrs: has('X'),
        preserve_links: has('l'),
        preserve_devices: has('D'),
        preserve_specials: has('D'),
        safe_file_list: server_compat(run).0 & i64::from(CF_SAFE_FLIST) != 0,
        require_utf8_names: false,
    };
    (options, caps.contains('i'))
}

// ---------------------------------------------------------------------------
// List walking
// ---------------------------------------------------------------------------

/// One decoded list, the stream span `[start, end)` it occupied
/// (terminator included) and the I/O error its terminator carried.
struct DecodedList {
    entries: Vec<FileListEntry>,
    start: usize,
    end: usize,
    io_error: i32,
}

fn decode_list(
    app: &[u8],
    start: usize,
    opts: &FileListDecodeOptions,
    state: &mut FileListCodecState,
) -> DecodedList {
    let mut cursor = start;
    let mut entries = Vec::new();
    let io_error = loop {
        let (outcome, consumed) = decode_file_list_entry(&app[cursor..], opts, state)
            .unwrap_or_else(|e| panic!("entry at stream offset {cursor:#x}: {e}"));
        cursor += consumed;
        match outcome {
            FileListDecodeOutcome::Entry(entry) => entries.push(entry),
            FileListDecodeOutcome::EndOfList { io_error } => break io_error,
        }
    };
    DecodedList {
        entries,
        start,
        end: cursor,
        io_error,
    }
}

/// Decode every segment of an incremental-recursion session: the initial
/// list at offset 0, then one list after each `NDX_FLIST_OFFSET - n`,
/// until `NDX_FLIST_EOF`. ONE codec state runs through all of them, as on
/// the wire. The ndx handling here is test scaffolding: segments are B3.
fn decode_inc_session(app: &[u8], opts: &FileListDecodeOptions) -> Vec<DecodedList> {
    let mut state = FileListCodecState::new();
    let mut ndx_state = NdxState::new();
    let mut lists = vec![decode_list(app, 0, opts, &mut state)];
    loop {
        let cursor = lists.last().expect("one list").end;
        let (ndx, consumed) = decode_ndx(&app[cursor..], &mut ndx_state).expect("segment ndx");
        if ndx == NDX_FLIST_EOF {
            return lists;
        }
        assert!(
            ndx <= NDX_FLIST_OFFSET,
            "expected a segment marker at {cursor:#x}, got ndx {ndx}"
        );
        lists.push(decode_list(app, cursor + consumed, opts, &mut state));
    }
}

/// Where the file list starts in the sender's stream. In an upload with
/// `--delete` the receiver wants the filter list, so the client sends it
/// first, inside MSG_DATA (`c13-up-delete`: `00 00 00 00`, an empty list):
/// int32 lengths and rules, closed by a zero length.
fn file_list_start(run: &str, app: &[u8]) -> usize {
    let command = String::from_utf8(capture_bytes(run, "remote_command.txt")).expect("utf-8");
    let is_upload = !command.contains("--sender");
    if !(is_upload && command.contains("--delete")) {
        return 0;
    }
    let mut cursor = 0;
    loop {
        let len = i32::from_le_bytes(app[cursor..cursor + 4].try_into().expect("4 bytes"));
        cursor += 4;
        if len == 0 {
            return cursor;
        }
        cursor += usize::try_from(len).expect("positive filter rule length");
    }
}

/// Every list of a session: the segments of an incremental one, or the one
/// list of a non-incremental one.
fn decode_session(app: &[u8], opts: &FileListDecodeOptions, inc: bool) -> Vec<DecodedList> {
    if inc {
        decode_inc_session(app, opts)
    } else {
        vec![decode_list(app, 0, opts, &mut FileListCodecState::new())]
    }
}

/// The same session through [`FileListStreamDecoder`], fed `chunk` bytes at
/// a time, with one codec state handed from segment to segment through
/// `into_parts`. Returns each list's entries with the `io_error` of its
/// terminator, and the final state.
fn stream_session(
    app: &[u8],
    opts: FileListDecodeOptions,
    inc: bool,
    chunk: usize,
) -> (Vec<(Vec<FileListEntry>, i32)>, FileListCodecState) {
    let placeholder = || FileListStreamDecoder::new(opts, FileListCodecState::new(), 0);
    let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), usize::MAX);
    let mut lists = vec![(Vec::new(), 0)];
    let mut between: Option<(FileListCodecState, Vec<u8>)> = None;
    let mut ndx_state = NdxState::new();
    for piece in app.chunks(chunk) {
        match between.as_mut() {
            Some((_, pending)) => pending.extend_from_slice(piece),
            None => decoder.feed(piece),
        }
        loop {
            if let Some((_, pending)) = between.as_ref() {
                let (ndx, n) = match decode_ndx(pending, &mut ndx_state) {
                    Ok(v) => v,
                    Err(RealWireError::NdxTruncated { .. }) => break,
                    Err(e) => panic!("segment marker: {e}"),
                };
                let (state, pending) = between.take().expect("between");
                if ndx == NDX_FLIST_EOF {
                    return (lists, state);
                }
                assert!(ndx <= NDX_FLIST_OFFSET, "segment marker, got ndx {ndx}");
                decoder = FileListStreamDecoder::new(opts, state, usize::MAX);
                decoder.feed(&pending[n..]);
                lists.push((Vec::new(), 0));
            }
            match decoder
                .next_outcome()
                .expect("no hard error while streaming")
            {
                Some(FileListDecodeOutcome::Entry(entry)) => {
                    lists.last_mut().expect("a list").0.push(entry)
                }
                Some(FileListDecodeOutcome::EndOfList { io_error }) => {
                    lists.last_mut().expect("a list").1 = io_error;
                    let (state, rest) = std::mem::replace(&mut decoder, placeholder()).into_parts();
                    if !inc {
                        return (lists, state);
                    }
                    between = Some((state, rest));
                }
                None => break,
            }
        }
    }
    panic!("stream ended inside the file list");
}

/// Re-encode `lists` with one encoder state running through all of them
/// and require each to reproduce its original span byte for byte.
fn assert_lists_reencode(app: &[u8], lists: &[DecodedList], opts: &FileListDecodeOptions) {
    let mut state = FileListCodecState::new();
    for (i, list) in lists.iter().enumerate() {
        let mut bytes = Vec::new();
        for entry in &list.entries {
            bytes.extend_from_slice(&encode_file_list_entry(entry, opts, &mut state));
        }
        bytes.extend_from_slice(
            &encode_file_list_terminator_with_io_error(opts, list.io_error)
                .expect("a captured session that ends a list with an I/O error negotiated it"),
        );
        let original = &app[list.start..list.end];
        let divergence = bytes.iter().zip(original).position(|(a, b)| a != b);
        assert!(
            bytes == original,
            "list {i} re-encodes to {} bytes against {} original, first divergence at {divergence:?}",
            bytes.len(),
            original.len()
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn assert_entry(
    entry: &FileListEntry,
    path: &str,
    mode: u32,
    size: i64,
    uid: Option<i64>,
    gid: Option<i64>,
    uid_name: Option<&str>,
    checksum_len: usize,
) {
    assert_eq!(entry.path, path.as_bytes(), "path");
    assert_eq!(entry.mode, mode, "mode of {path}");
    assert_eq!(entry.size, size, "size of {path}");
    assert_eq!(entry.mtime, MTIME, "mtime of {path}");
    assert_eq!(entry.uid, uid, "uid of {path}");
    assert_eq!(entry.gid, gid, "gid of {path}");
    assert_eq!(entry.uid_name.as_deref(), uid_name, "uid name of {path}");
    assert_eq!(
        entry.gid_name.as_deref(),
        uid_name,
        "gid name of {path} (one name for both in every capture)"
    );
    assert_eq!(entry.checksum.len(), checksum_len, "checksum of {path}");
}

// ---------------------------------------------------------------------------
// Point 1: directory with two files, incremental recursion
// ---------------------------------------------------------------------------

/// The same session in both directions and with `-c`: a top directory in
/// the initial segment, its two files in the next one. Every file entry
/// inherits mtime (SAME_TIME), the second also the mode (SAME_MODE), and
/// the first file compresses its name against "d", the last entry of the
/// PREVIOUS segment.
fn check_point1(run: &str, owner: &str, checksum: bool) {
    let app = sender_app_stream(run);
    let opts = options(true, checksum);
    let lists = decode_inc_session(&app, &opts);
    assert_eq!(lists.len(), 2, "{run}: initial segment and segment \"d\"");
    let csum = if checksum { 16 } else { 0 };

    assert_eq!(lists[0].entries.len(), 1);
    assert_entry(
        &lists[0].entries[0],
        "d",
        DIR_MODE,
        4096,
        Some(1002),
        Some(1002),
        Some(owner),
        0,
    );
    assert_eq!(lists[1].entries.len(), 2);
    assert_entry(
        &lists[1].entries[0],
        "d/alpha.txt",
        FILE_MODE,
        10,
        Some(1002),
        Some(1002),
        None,
        csum,
    );
    assert_entry(
        &lists[1].entries[1],
        "d/alpha2.txt",
        FILE_MODE,
        20,
        Some(1002),
        Some(1002),
        None,
        csum,
    );
    assert_lists_reencode(&app, &lists, &opts);
}

#[test]
fn b1_point1_upload_decodes_across_segments_and_reencodes() {
    check_point1("p1-up", "axpdev", false);
}

#[test]
fn b1_point1_download_decodes_across_segments_and_reencodes() {
    check_point1("p1-dl", "testuser", false);
}

/// `-c`: 16 bytes of xxh128 after each regular file and none after the
/// directory. Reading a checksum on "d" would swallow the terminator.
#[test]
fn b1_point1_checksum_rides_on_regular_files_only() {
    check_point1("p1c-dl", "testuser", true);
    let app = sender_app_stream("p1c-dl");
    let lists = decode_inc_session(&app, &options(true, true));
    assert_ne!(
        lists[1].entries[0].checksum, lists[1].entries[1].checksum,
        "two different contents, two different digests"
    );
}

// ---------------------------------------------------------------------------
// Point 2: three-level tree without incremental recursion, id lists
// ---------------------------------------------------------------------------

const P2_WIRE_ORDER: [(&str, u32, i64); 9] = [
    ("t", DIR_MODE, 4096),
    ("t/b", DIR_MODE, 4096),
    ("t/x", DIR_MODE, 4096),
    ("t/a.txt", FILE_MODE, 4),
    ("t/x/f1", FILE_MODE, 4),
    ("t/x/y", DIR_MODE, 4096),
    ("t/x/y/z", DIR_MODE, 4096),
    ("t/x/y/f2", FILE_MODE, 4),
    ("t/x/y/z/leaf.txt", FILE_MODE, 5),
];

/// One list with ndx from 0, in the order the sender read the tree (not
/// the sorted order), entries with bare ids, then the uid and gid lists
/// carrying the names, each closed by the name of id 0 (`CF_ID0_NAMES`).
fn check_point2(run: &str, owner: &str) {
    let app = sender_app_stream(run);
    let opts = options(true, false);
    let mut state = FileListCodecState::new();
    let list = decode_list(&app, 0, &opts, &mut state);

    assert_eq!(list.entries.len(), P2_WIRE_ORDER.len());
    for (entry, (path, mode, size)) in list.entries.iter().zip(P2_WIRE_ORDER) {
        assert_entry(entry, path, mode, size, Some(1002), Some(1002), None, 0);
    }
    assert_lists_reencode(&app, std::slice::from_ref(&list), &opts);

    assert_eq!(
        list.end, 0x73,
        "{run}: the id lists start where the capture puts them"
    );
    let expected = IdNameList {
        names: vec![(1002, owner.to_string())],
        id0_name: Some("root".to_string()),
    };
    let (uids, uid_len) = decode_id_list(&app[list.end..], true).expect("uid list");
    assert_eq!(uids, expected, "{run}: uid list");
    let gid_at = list.end + uid_len;
    let (gids, gid_len) = decode_id_list(&app[gid_at..], true).expect("gid list");
    assert_eq!(gids, expected, "{run}: gid list");
    assert_eq!(
        encode_id_list(&uids, true).expect("uid list encodes"),
        app[list.end..gid_at],
        "{run}: uid list re-encodes"
    );
    assert_eq!(
        encode_id_list(&gids, true).expect("gid list encodes"),
        app[gid_at..gid_at + gid_len],
        "{run}: gid list re-encodes"
    );
}

#[test]
fn b1_point2_download_noinc_single_list_and_id_lists() {
    check_point2("p2-dl-noinc", "testuser");
}

#[test]
fn b1_point2_upload_noinc_single_list_and_id_lists() {
    check_point2("p2-up-noinc", "axpdev");
}

// ---------------------------------------------------------------------------
// Point 7: uid/gid follow the flag string, never the bits
// ---------------------------------------------------------------------------

/// Full profile (`-og`) and product profile (`-ltp`) of the same tree. In
/// the product profile the sender still sets SAME_UID|SAME_GID on every
/// entry, the root included, and no id travels: a decoder that keyed the
/// ids on the bits would read one out of the mode bytes.
fn check_point7(full: &str, product: &str, owner: &str) {
    let expected: [(&str, u32, i64); 3] = [
        ("g", DIR_MODE, 4096),
        ("g/f1", FILE_MODE, 4),
        ("g/f2", FILE_MODE, 4),
    ];

    let app_full = sender_app_stream(full);
    let opts_full = options(true, false);
    let lists_full = decode_inc_session(&app_full, &opts_full);
    let full_entries: Vec<&FileListEntry> =
        lists_full.iter().flat_map(|l| l.entries.iter()).collect();
    assert_eq!(full_entries.len(), expected.len());
    for (i, (entry, (path, mode, size))) in full_entries.iter().zip(expected).enumerate() {
        let name = (i == 0).then_some(owner);
        assert_entry(entry, path, mode, size, Some(1002), Some(1002), name, 0);
    }
    assert_lists_reencode(&app_full, &lists_full, &opts_full);

    let app_product = sender_app_stream(product);
    let opts_product = options(false, false);
    let lists_product = decode_inc_session(&app_product, &opts_product);
    let product_entries: Vec<&FileListEntry> = lists_product
        .iter()
        .flat_map(|l| l.entries.iter())
        .collect();
    assert_eq!(product_entries.len(), expected.len());
    for (entry, (path, mode, size)) in product_entries.iter().zip(expected) {
        assert_entry(entry, path, mode, size, None, None, None, 0);
        assert_eq!(
            entry.flags & (XMIT_SAME_UID | XMIT_SAME_GID),
            XMIT_SAME_UID | XMIT_SAME_GID,
            "{path}: the product sender sets both bits with no id behind them"
        );
    }
    assert_lists_reencode(&app_product, &lists_product, &opts_product);

    assert!(
        lists_product[0].end < lists_full[0].end,
        "the product root entry is shorter: no ids, no names"
    );
}

#[test]
fn b1_point7_upload_ids_follow_the_flag_string_not_the_bits() {
    check_point7("p7-up-full", "p7-up-product", "axpdev");
}

#[test]
fn b1_point7_download_ids_follow_the_flag_string_not_the_bits() {
    check_point7("p7-dl-full", "p7-dl-product", "testuser");
}

// ---------------------------------------------------------------------------
// Points 4 and 5: directories under `-A` carry a second (default) ACL
// ---------------------------------------------------------------------------

/// Which ACL a decoded entry carries: `None` for "no default slot", else
/// `Some(Ok(()))` for a literal and `Some(Err(index))` for a reference.
type AclShape = (Result<(), u32>, Option<Result<(), u32>>);

fn acl_shape(entry: &FileListEntry) -> AclShape {
    let shape = |acl: &AclWireEntry| match acl {
        AclWireEntry::Literal(_) => Ok(()),
        AclWireEntry::Reference(index) => Err(*index),
    };
    let acls = entry
        .acls
        .as_ref()
        .unwrap_or_else(|| panic!("{}: -A session, ACLs expected", entry.path_lossy()));
    (shape(&acls.access), acls.default.as_ref().map(shape))
}

/// Decode a `-A` session and compare path, mode, size and ACL shape; the
/// references stay unresolved (the tables are B2).
fn check_acl_session(run: &str, expected: &[(&str, u32, i64, AclShape)]) {
    let app = sender_app_stream(run);
    let opts = FileListDecodeOptions {
        preserve_acls: true,
        ..options(true, false)
    };
    let lists = decode_inc_session(&app, &opts);
    let entries: Vec<&FileListEntry> = lists.iter().flat_map(|l| l.entries.iter()).collect();
    assert_eq!(entries.len(), expected.len(), "{run}");
    for (entry, (path, mode, size, shape)) in entries.iter().zip(expected) {
        assert_eq!(entry.path, path.as_bytes(), "{run}");
        assert_eq!(entry.mode, *mode, "{run}: mode of {path}");
        assert_eq!(entry.size, *size, "{run}: size of {path}");
        assert_eq!(acl_shape(entry), *shape, "{run}: ACLs of {path}");
    }
    assert_lists_reencode(&app, &lists, &opts);
}

/// `da/sub` is a directory sent with XMIT_SAME_MODE: its default ACL (a
/// reference to the default of `da`) is there only because the inherited
/// mode is a directory. With the mode read as zero, the slot is skipped
/// and the reference byte is taken for the next entry's flags. The last
/// segment ("da/sub") is empty and still a segment.
#[test]
fn b1_point5_same_mode_directory_keeps_its_default_acl_slot() {
    let expected = [
        ("da", DIR_MODE, 4096, (Ok(()), Some(Ok(())))),
        ("da/sub", DIR_MODE, 4096, (Ok(()), Some(Err(0)))),
        ("da/f", FILE_MODE, 9, (Ok(()), None)),
    ];
    for run in ["p5-up", "p5-dl"] {
        let app = sender_app_stream(run);
        let opts = FileListDecodeOptions {
            preserve_acls: true,
            ..options(true, false)
        };
        let lists = decode_inc_session(&app, &opts);
        assert_eq!(lists.len(), 3, "{run}: initial, \"da\", empty \"da/sub\"");
        assert!(lists[2].entries.is_empty(), "{run}");
        let sub = &lists[1].entries[0];
        assert_ne!(
            sub.flags & XMIT_SAME_MODE,
            0,
            "{run}: da/sub rides on SAME_MODE"
        );
        check_acl_session(run, &expected);
    }
}

/// Files only in the segment: the third file is SAME_MODE and its access
/// ACL is a reference, the first file's mode is 0664 (not the default).
#[test]
fn b1_point4_access_acl_literals_and_reference_across_files() {
    let expected = [
        ("ac", DIR_MODE, 4096, (Ok(()), Some(Ok(())))),
        ("ac/f3", 0o100_664, 8, (Ok(()), None)),
        ("ac/f1", FILE_MODE, 8, (Ok(()), None)),
        ("ac/f2", FILE_MODE, 8, (Err(2), None)),
    ];
    check_acl_session("p4-up", &expected);
}

// ---------------------------------------------------------------------------
// Encoder contract: a SAME flag that lies is a caller bug
// ---------------------------------------------------------------------------

fn regular_entry(mode: u32, mtime: i64, flags: u32) -> FileListEntry {
    FileListEntry {
        flags,
        path: b"f".to_vec(),
        size: 1,
        mtime,
        mtime_nsec: None,
        mode,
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

/// The peer would give the file the previous entry's mode.
#[test]
#[should_panic(expected = "sets XMIT_SAME_MODE but its mode differs")]
fn b1_encoder_refuses_a_same_mode_flag_that_lies() {
    let mut state = FileListCodecState::new();
    let opts = options(false, false);
    encode_file_list_entry(
        &regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS),
        &opts,
        &mut state,
    );
    encode_file_list_entry(
        &regular_entry(0o100_755, MTIME, XMIT_SAME_MODE),
        &opts,
        &mut state,
    );
}

/// The peer would give the file the previous entry's mtime.
#[test]
#[should_panic(expected = "sets XMIT_SAME_TIME but its mtime differs")]
fn b1_encoder_refuses_a_same_time_flag_that_lies() {
    let mut state = FileListCodecState::new();
    let opts = options(false, false);
    encode_file_list_entry(
        &regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS),
        &opts,
        &mut state,
    );
    encode_file_list_entry(
        &regular_entry(FILE_MODE, MTIME + 1, XMIT_SAME_TIME),
        &opts,
        &mut state,
    );
}

/// A truthful SAME flag after a real entry encodes, and the decoder
/// reproduces the inherited values from its own state.
#[test]
fn b1_encoder_and_decoder_agree_on_inherited_values() {
    let opts = options(false, false);
    // rsync sends XMIT_EXTENDED_FLAGS for an entry with no other flag:
    // a bare zero is the end-of-list marker.
    let first = regular_entry(0o100_600, MTIME, XMIT_EXTENDED_FLAGS);
    let second = FileListEntry {
        path: b"g".to_vec(),
        ..regular_entry(0o100_600, MTIME, XMIT_SAME_MODE | XMIT_SAME_TIME)
    };
    let mut enc = FileListCodecState::new();
    let mut bytes = encode_file_list_entry(&first, &opts, &mut enc);
    let second_at = bytes.len();
    bytes.extend_from_slice(&encode_file_list_entry(&second, &opts, &mut enc));

    let mut dec = FileListCodecState::new();
    let (_, n) = decode_file_list_entry(&bytes, &opts, &mut dec).unwrap();
    assert_eq!(n, second_at);
    let (outcome, _) = decode_file_list_entry(&bytes[n..], &opts, &mut dec).unwrap();
    assert_eq!(outcome, FileListDecodeOutcome::Entry(second));
    assert_eq!(dec, enc, "both ends end in the same state");
}

/// The flag bytes rsync's sender writes (`flist.c::send_file_entry`):
///
/// ```text
/// varint:  write_varint(f, xflags ? xflags : XMIT_EXTENDED_FLAGS);
/// classic: if (!xflags && !S_ISDIR(mode)) xflags |= XMIT_TOP_DIR;
///          if ((xflags & 0xFF00) || !xflags) { xflags |= XMIT_EXTENDED_FLAGS; write_shortint(f, xflags); }
///          else write_byte(f, xflags);
/// ```
///
/// The flags an entry decodes back to, for a given entry and encoding.
fn rsync_wire_flags(flags: u32, directory: bool, varint: bool) -> u32 {
    if varint {
        return if flags == 0 {
            XMIT_EXTENDED_FLAGS
        } else {
            flags
        };
    }
    let mut x = flags;
    if x == 0 && !directory {
        x |= XMIT_TOP_DIR;
    }
    if x & 0xFF00 != 0 || x == 0 {
        x |= XMIT_EXTENDED_FLAGS;
    }
    x
}

/// Pins the mapping on the three cases that decide it. With the classic
/// flags of a pre-3.2 peer, an entry built with only XMIT_MOD_NSEC (the
/// product's own upload entry) needs its high byte, so the encoder adds
/// XMIT_EXTENDED_FLAGS: `04 20`. Writing the low byte alone gave `00`, the
/// end of the list; found by the coordinator's live upload against rsync
/// 3.1.3 ("File-list index 9 not in 0 - 0"). Zero flags are not a caller
/// bug: rsync maps them, to TOP_DIR for a file (`01`), to EXTENDED for a
/// directory (`04 00`) and in varint (`04`).
#[test]
fn b1_encoder_writes_the_flag_bytes_rsync_writes() {
    let classic = FileListDecodeOptions {
        xfer_flags_as_varint: false,
        ..options(false, false)
    };
    let varint = options(false, false);
    let nsec = FileListEntry {
        mtime_nsec: Some(5),
        ..regular_entry(FILE_MODE, MTIME, XMIT_MOD_NSEC)
    };
    let dir = regular_entry(DIR_MODE, MTIME, 0);
    let file = regular_entry(FILE_MODE, MTIME, 0);
    for (entry, opts, head) in [
        (&nsec, classic, &[0x04, 0x20][..]),
        (&file, classic, &[0x01][..]),
        (&dir, classic, &[0x04, 0x00][..]),
        (&file, varint, &[0x04][..]),
        // io.c::write_varint: 0x2000 is `a0 00` (the 0x20 fits the first
        // byte under its length bits), as the measured 0x12b8 is `92 b8`.
        (&nsec, varint, &[0xa0, 0x00][..]),
    ] {
        let bytes = encode_file_list_entry(entry, &opts, &mut FileListCodecState::new());
        assert_eq!(&bytes[..head.len()], head, "{:#x}", entry.flags);
        let (outcome, consumed) =
            decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new())
                .expect("the peer reads an entry, not the end of the list");
        assert_eq!(consumed, bytes.len());
        let expected = FileListEntry {
            flags: rsync_wire_flags(
                entry.flags,
                is_directory_mode(entry.mode),
                opts.xfer_flags_as_varint,
            ),
            ..entry.clone()
        };
        assert_eq!(outcome, FileListDecodeOutcome::Entry(expected.clone()));
        // And the decoded entry, which now carries the bits rsync added,
        // goes back out in the same bytes (`04 00` stays two bytes).
        assert_eq!(
            encode_file_list_entry(&expected, &opts, &mut FileListCodecState::new()),
            bytes,
            "{:#x} re-encoded",
            entry.flags
        );
    }
}

/// The capture oracles cannot see an encoder defect that only shows on an
/// entry built by code: an entry decoded from a capture already carries
/// every bit rsync's sender added, so its round trip passes whatever the
/// encoder does with a bit the caller left out. This is how a classic
/// encoder that dropped the high byte of the flags passed 44 captures and
/// 43 mutations. Here the entries are built the way the product builds
/// them, over every combination of the bits that decide the flag bytes, for
/// a file and a directory, in both encodings; each must decode back to
/// itself, flags aside from what rsync itself adds.
#[test]
fn b1_constructed_entries_round_trip_in_both_flag_encodings() {
    let bits = [
        XMIT_TOP_DIR,
        XMIT_LONG_NAME,
        XMIT_USER_NAME_FOLLOWS,
        XMIT_GROUP_NAME_FOLLOWS,
        XMIT_MOD_NSEC,
    ];
    for mask in 0..1u32 << bits.len() {
        let flags = bits
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .fold(0, |acc, (_, bit)| acc | bit);
        for varint in [true, false] {
            for directory in [false, true] {
                let opts = FileListDecodeOptions {
                    xfer_flags_as_varint: varint,
                    ..options(true, false)
                };
                let entry = FileListEntry {
                    uid: Some(1000),
                    uid_name: (flags & XMIT_USER_NAME_FOLLOWS != 0).then(|| "u".to_string()),
                    gid: Some(1000),
                    gid_name: (flags & XMIT_GROUP_NAME_FOLLOWS != 0).then(|| "g".to_string()),
                    mtime_nsec: (flags & XMIT_MOD_NSEC != 0).then_some(7),
                    ..regular_entry(if directory { DIR_MODE } else { FILE_MODE }, MTIME, flags)
                };
                let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
                let (outcome, consumed) =
                    decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new())
                        .unwrap_or_else(|e| panic!("{flags:#x} varint={varint}: {e}"));
                assert_eq!(consumed, bytes.len(), "{flags:#x} varint={varint}");
                let expected = FileListEntry {
                    flags: rsync_wire_flags(flags, directory, varint),
                    ..entry
                };
                assert_eq!(
                    outcome,
                    FileListDecodeOutcome::Entry(expected),
                    "{flags:#x} varint={varint} directory={directory}"
                );
            }
        }
    }
}

/// A directory never carries the `-c` checksum; handing one to the
/// encoder would silently drop it, so it panics instead.
#[test]
#[should_panic(expected = "carries a checksum the session does not put on the wire")]
fn b1_encoder_refuses_a_checksum_on_a_directory() {
    let entry = FileListEntry {
        checksum: vec![0; 16],
        ..regular_entry(DIR_MODE, MTIME, XMIT_EXTENDED_FLAGS)
    };
    encode_file_list_entry(
        &entry,
        &options(false, true),
        &mut FileListCodecState::new(),
    );
}

// ---------------------------------------------------------------------------
// Point 6: a hard-link follower is a typed refusal, not a misparse
// ---------------------------------------------------------------------------

/// Segment "h" of `p6-dl` sends `c` (group leader), `sub`, `b` (leader),
/// `z`, then `a`, a follower whose body is `first_hlink_ndx = 5` and
/// nothing else. Leaders are full entries and decode; the follower is
/// refused by name, and the codec state still points at `z`.
#[test]
fn b1_point6_hardlink_follower_is_refused_by_name() {
    let app = sender_app_stream("p6-dl");
    let opts = options(true, false);
    let mut state = FileListCodecState::new();
    let initial = decode_list(&app, 0, &opts, &mut state);
    assert_eq!(initial.entries.len(), 1);

    let mut ndx_state = NdxState::new();
    let (ndx, consumed) = decode_ndx(&app[initial.end..], &mut ndx_state).unwrap();
    assert_eq!(ndx, NDX_FLIST_OFFSET);
    let mut cursor = initial.end + consumed;

    let mut decoded = Vec::new();
    let err = loop {
        match decode_file_list_entry(&app[cursor..], &opts, &mut state) {
            Ok((FileListDecodeOutcome::Entry(entry), n)) => {
                decoded.push(entry.path_lossy().into_owned());
                cursor += n;
            }
            Ok((FileListDecodeOutcome::EndOfList { .. }, _)) => {
                panic!("segment \"h\" ended without reaching the follower")
            }
            Err(err) => break err,
        }
    };
    assert_eq!(decoded, ["h/c", "h/sub", "h/b", "h/z"]);
    assert_eq!(
        err,
        RealWireError::HardlinkUnsupported {
            path: "h/a".to_string()
        }
    );
    assert_eq!(
        state.previous_name(),
        Some(&b"h/z"[..]),
        "a refused entry leaves the state untouched"
    );
}

/// The encoding side of point 6. The entries of segment "h" up to `z`,
/// two group leaders among them, re-encode byte for byte (leaders are full
/// entries); a follower built from `z` panics before any byte is written,
/// and the codec state is the one it had before the call.
#[test]
fn b1_point6_encoder_refuses_a_hardlink_follower_and_keeps_leaders() {
    let app = sender_app_stream("p6-dl");
    let opts = options(true, false);
    let mut state = FileListCodecState::new();
    let initial = decode_list(&app, 0, &opts, &mut state);
    let mut ndx_state = NdxState::new();
    let (_, consumed) = decode_ndx(&app[initial.end..], &mut ndx_state).unwrap();
    let start = initial.end + consumed;
    let start_state = state.clone();

    let mut cursor = start;
    let mut entries = Vec::new();
    while let Ok((FileListDecodeOutcome::Entry(entry), n)) =
        decode_file_list_entry(&app[cursor..], &opts, &mut state)
    {
        entries.push(entry);
        cursor += n;
    }
    let leaders = entries
        .iter()
        .filter(|e| e.flags & XMIT_HLINK_FIRST != 0)
        .count();
    assert_eq!(leaders, 2, "segment \"h\" carries the two group leaders");

    let mut enc_state = start_state;
    let mut encoded = Vec::new();
    for entry in &entries {
        encoded.extend(encode_file_list_entry(entry, &opts, &mut enc_state));
    }
    assert_eq!(
        encoded,
        app[start..cursor],
        "the leaders re-encode byte for byte"
    );

    let last = entries.last().expect("entries before the follower");
    let follower = FileListEntry {
        flags: (last.flags | XMIT_HLINKED) & !XMIT_HLINK_FIRST,
        path: b"h/a".to_vec(),
        ..last.clone()
    };
    let before = enc_state.clone();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        encode_file_list_entry(&follower, &opts, &mut enc_state)
    }));
    let message = refused.expect_err("a follower must not encode");
    let message = message
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap_or_default();
    assert!(message.contains("hard-link follower"), "{message}");
    assert_eq!(
        enc_state, before,
        "a refused follower leaves the state untouched"
    );
}

// ---------------------------------------------------------------------------
// Point 8: 50,000 entries in one segment, decoded in streaming
// ---------------------------------------------------------------------------

const P8_ENTRIES: usize = 50_000;
/// End of the 50,000-entry segment in the sender stream.
const P8_LIST_END: usize = 0x26dbff;
/// Largest `MSG_DATA` payload of `p8-dl`.
const P8_MAX_FRAME: usize = 65_532;

/// Feed `p8-dl` through the multiplex reader in 4 KiB network reads, and
/// the `MSG_DATA` payloads through the streaming decoder as they come out,
/// keeping nothing but a count. The segment is 2.5 MB; the decoder never
/// holds more than one frame plus one unfinished entry of bytes. The initial
/// segment and the `NDX_FLIST_OFFSET` marker are consumed on the way, and
/// the state they leave is what the big segment starts from.
///
/// The bound is measured on the length of the bytes the decoder holds
/// (`retained`), right after each feed, not on the unconsumed ones: a
/// decoder that consumed entries but never released their bytes would
/// keep `buffered` small while holding the whole list. It is a bound on
/// that length, which pins the compaction; the buffer's allocated capacity
/// can be larger after a growth and is not what is asserted here.
#[test]
fn b1_point8_fifty_thousand_entries_stream_within_one_frame_of_memory() {
    #[derive(PartialEq)]
    enum Phase {
        Initial,
        Marker,
        Big,
    }
    let (raw, start) = sender_raw("p8-dl");
    let opts = options(true, false);
    let placeholder = || FileListStreamDecoder::new(opts, FileListCodecState::new(), 0);
    let mut mux = MuxStreamReader::new();
    let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1);
    let mut phase = Phase::Initial;
    let mut carried: Option<FileListCodecState> = None;
    let mut between: Vec<u8> = Vec::new();
    let mut ndx_state = NdxState::new();
    let mut peak = 0usize;
    let mut last_path = String::new();
    let mut app_bytes = 0usize;

    'read: for chunk in raw[start..].chunks(4096) {
        mux.feed(chunk);
        while let Some(frame) = mux.poll_frame() {
            let MuxPoll::Data(payload) = frame.expect("mux frame") else {
                continue;
            };
            app_bytes += payload.len();
            if phase == Phase::Marker {
                between.extend_from_slice(&payload);
            } else {
                decoder.feed(&payload);
                peak = peak.max(decoder.retained());
            }
            loop {
                if phase == Phase::Marker {
                    match decode_ndx(&between, &mut ndx_state) {
                        Ok((ndx, n)) => {
                            assert_eq!(ndx, NDX_FLIST_OFFSET, "segment for dir_flist[0]");
                            let state = carried.take().expect("state of the initial segment");
                            decoder = FileListStreamDecoder::new(opts, state, P8_ENTRIES);
                            decoder.feed(&between[n..]);
                            peak = peak.max(decoder.retained());
                            between.clear();
                            phase = Phase::Big;
                        }
                        Err(RealWireError::NdxTruncated { .. }) => break,
                        Err(e) => panic!("segment marker: {e}"),
                    }
                }
                match decoder.next_outcome().expect("streaming decode") {
                    Some(FileListDecodeOutcome::Entry(entry)) => {
                        last_path = entry.path_lossy().into_owned()
                    }
                    Some(FileListDecodeOutcome::EndOfList { .. }) => {
                        if phase == Phase::Big {
                            break 'read;
                        }
                        let (state, rest) =
                            std::mem::replace(&mut decoder, placeholder()).into_parts();
                        carried = Some(state);
                        between = rest;
                        phase = Phase::Marker;
                    }
                    None => break,
                }
            }
        }
    }

    assert!(phase == Phase::Big, "both segments decoded");
    assert!(decoder.is_finished());
    assert_eq!(decoder.entries_decoded(), P8_ENTRIES);
    assert!(last_path.starts_with("big/") && last_path.ends_with(".bin"));
    assert!(
        app_bytes >= P8_LIST_END,
        "the list was read through its end"
    );
    assert!(
        peak <= P8_MAX_FRAME + 4096,
        "decoder held {peak} bytes: more than one frame plus one unfinished entry"
    );
    assert!(
        peak * 20 < P8_LIST_END,
        "decoder held {peak} bytes, not small against a {P8_LIST_END}-byte list"
    );
}

/// The same 50,000 entries, decoded as one sequence and re-encoded with
/// one running state: 2.5 MB of compressed names, each against the entry
/// before it on the wire, reproduced byte for byte.
#[test]
fn b1_point8_fifty_thousand_entries_reencode_byte_for_byte() {
    let app = sender_app_stream("p8-dl");
    let opts = options(true, false);
    let lists = decode_inc_session(&app, &opts);
    assert_eq!(lists.len(), 2);
    assert_eq!(lists[1].entries.len(), P8_ENTRIES);
    assert_eq!(lists[1].end, P8_LIST_END);
    assert!(lists[1]
        .entries
        .iter()
        .all(|e| e.mode == 0o100_664 && e.size == 0 && e.mtime == MTIME));
    assert_lists_reencode(&app, &lists, &opts);
}

// ---------------------------------------------------------------------------
// B1 addendum captures (`capture/b1_wire_campaign.py`)
// ---------------------------------------------------------------------------

/// Every entry of a capture's session, all lists together.
fn session_entries(run: &str) -> Vec<FileListEntry> {
    let full = sender_app_stream(run);
    let app = &full[file_list_start(run, &full)..];
    let (opts, inc) = options_from_capture(run);
    decode_session(app, &opts, inc)
        .into_iter()
        .flat_map(|l| l.entries)
        .collect()
}

fn entry_named<'a>(entries: &'a [FileListEntry], path: &[u8]) -> &'a FileListEntry {
    entries
        .iter()
        .find(|e| e.path == path)
        .unwrap_or_else(|| panic!("no entry {:?}", String::from_utf8_lossy(path)))
}

/// Devices made by `finish_dv`: (name, mode, major, minor).
const DV_DEVICES: [(&[u8], u32, u32, u32); 5] = [
    (b"dv/cnull", 0o020_644, 1, 3),
    (b"dv/czero", 0o020_644, 1, 5),
    (b"dv/bloop", 0o060_644, 7, 0),
    (b"dv/cwide", 0o020_644, 4, 300),
    (b"dv/cbig", 0o020_644, 259, 70_000),
];

/// `-D` puts a device's number on the wire, and only a device's: at
/// protocol 31 a fifo and a socket carry none. The second major of 1 in a
/// row rides on XMIT_SAME_RDEV_MAJOR and still decodes to 1; a minor of 300
/// and a 259/70000 pair take multi-byte varints. Without `-D` the same
/// devices are still listed, with their modes, and no number. Without
/// `-l` the symlink is listed with no target. Measured on 3.2.7, and on
/// 3.1.3 with the classic flags.
#[test]
fn b1_device_numbers_and_link_targets_follow_the_flag_string() {
    for run in ["b1-dev-dl-full", "b1-dev-dl-noinc", "b1-313-dev-dl"] {
        let entries = session_entries(run);
        for (name, mode, major, minor) in DV_DEVICES {
            let e = entry_named(&entries, name);
            assert_eq!(e.mode, mode, "{run}");
            assert_eq!(e.rdev, Some(Rdev { major, minor }), "{run}");
        }
        for special in [&b"dv/fifo"[..], b"dv/sock"] {
            assert_eq!(entry_named(&entries, special).rdev, None, "{run}");
        }
        assert_eq!(
            entry_named(&entries, b"dv/ln").symlink_target.as_deref(),
            Some(&b"target.txt"[..]),
            "{run}"
        );
    }
    let entries = session_entries("b1-dev-dl-full");
    let wire_order: Vec<&[u8]> = entries.iter().map(|e| e.path.as_slice()).collect();
    let cnull = wire_order.iter().position(|p| *p == b"dv/cnull").unwrap();
    assert_eq!(wire_order[cnull + 1], b"dv/czero", "sent back to back");
    assert_ne!(entries[cnull + 1].flags & XMIT_SAME_RDEV_MAJOR, 0);

    let nodev = session_entries("b1-dev-dl-nodev");
    for (name, mode, _, _) in DV_DEVICES {
        let e = entry_named(&nodev, name);
        assert_eq!((e.mode, e.rdev), (mode, None), "b1-dev-dl-nodev");
    }
    let nolinks = session_entries("b1-dev-dl-nolinks");
    let ln = entry_named(&nolinks, b"dv/ln");
    assert_eq!((ln.mode, ln.symlink_target.as_ref()), (0o120_777, None));
    assert!(entry_named(&nolinks, b"dv/cnull").rdev.is_some());
}

/// A suffix above 255 bytes rides on XMIT_LONG_NAME as a varint (501 bytes
/// measured), and a path of 3,719 bytes decodes and re-encodes; the
/// round trip itself is in the all-captures test.
#[test]
fn b1_long_names_decode_on_both_servers() {
    for run in [
        "b1-long-dl",
        "b1-long-up",
        "b1-long-dl-noinc",
        "b1-313-long-dl",
    ] {
        let entries = session_entries(run);
        assert!(
            entries.iter().any(|e| e.flags & XMIT_LONG_NAME != 0),
            "{run}: some suffix needs LONG_NAME"
        );
        let longest = entries.iter().map(|e| e.path.len()).max().unwrap();
        assert_eq!(longest, 3 + 2 + 14 * 251 + 200, "{run}: ln/d/e.../f");
        assert!(longest < MAXPATHLEN);
    }
}

/// rsync sends a filename's bytes unchanged; a Latin-1 name is a legal
/// entry and the codec keeps it byte for byte.
#[test]
fn b1_non_utf8_names_are_kept_as_bytes() {
    let entries = session_entries("b1-nonutf8-dl");
    for name in [&b"nu/caf\xe9.txt"[..], b"nu/d\xff", b"nu/d\xff/x"] {
        let e = entry_named(&entries, name);
        assert!(std::str::from_utf8(&e.path).is_err());
        assert!(e.path_lossy().contains('\u{fffd}'));
    }
}

/// An unreadable directory makes the sender end the affected list with its
/// I/O error: `00 01` with varint flags, and `04 10 01`
/// (EXTENDED_FLAGS|IO_ERROR_ENDLIST, then the error) with the classic flags
/// of 3.1.3, which the decoder once read as an entry.
#[test]
fn b1_io_error_rides_on_the_terminator_in_both_flag_encodings() {
    for (run, terminator) in [
        ("b1-ioerr-dl", &[0x00, 0x01][..]),
        ("b1-ioerr-dl-noinc", &[0x00, 0x01][..]),
        ("b1-313-ioerr-dl", &[0x04, 0x10, 0x01][..]),
    ] {
        let full = sender_app_stream(run);
        let app = &full[file_list_start(run, &full)..];
        let (opts, inc) = options_from_capture(run);
        let lists = decode_session(app, &opts, inc);
        let failed: Vec<&DecodedList> = lists.iter().filter(|l| l.io_error != 0).collect();
        assert_eq!(
            failed.len(),
            1,
            "{run}: one list met the unreadable directory"
        );
        assert_eq!(failed[0].io_error, 1, "{run}");
        assert!(app[..failed[0].end].ends_with(terminator), "{run}");
        assert_eq!(
            encode_file_list_terminator_with_io_error(&opts, 1).expect("negotiated"),
            terminator,
            "{run}: the encoder writes the same terminator"
        );
    }
}

/// The same tree sent by 3.1.3 (classic flags, no negotiated strings) and
/// by 3.2.7 (varint flags) decodes to the same entries: the flag encoding
/// changes the bytes, never the model.
#[test]
fn b1_classic_and_varint_flags_decode_to_the_same_list() {
    for (classic, varint) in [
        ("b1-313-p1-dl", "p1-dl"),
        ("b1-313-p1c-dl", "p1c-dl"),
        ("b1-313-p2-dl-noinc", "p2-dl-noinc"),
        ("b1-313-p7-dl-product", "p7-dl-product"),
    ] {
        assert!(!options_from_capture(classic).0.xfer_flags_as_varint);
        assert!(options_from_capture(varint).0.xfer_flags_as_varint);
        let key = |e: &FileListEntry| (e.path.clone(), e.mode, e.size, e.mtime, e.uid, e.gid);
        let a: Vec<_> = session_entries(classic).iter().map(key).collect();
        let b: Vec<_> = session_entries(varint).iter().map(key).collect();
        assert_eq!(a, b, "{classic} against {varint}");
    }
}

// ---------------------------------------------------------------------------
// Streaming decoder: boundaries and ceilings
// ---------------------------------------------------------------------------

/// Every capture whose file list B1 models end to end: the B0 campaign and
/// the B1 addendum (`b1-*`, devices, specials, links without `-l`,
/// LONG_NAME, non-UTF-8 names, io_error, and a 3.1.3 server's classic
/// flags).
const DECODABLE: [&str; 46] = [
    "b1-313-dev-dl",
    "b1-313-ioerr-dl",
    "b1-313-long-dl",
    "b1-313-p1-dl",
    "b1-313-p1-up",
    "b1-313-p1c-dl",
    "b1-313-p2-dl-noinc",
    "b1-313-p7-dl-product",
    "b1-dev-dl-full",
    "b1-dev-dl-noinc",
    "b1-dev-dl-nodev",
    "b1-dev-dl-nolinks",
    "b1-ioerr-dl",
    "b1-ioerr-dl-noinc",
    "b1-long-dl",
    "b1-long-dl-noinc",
    "b1-long-up",
    "b1-nonutf8-dl",
    "c10-dl-inc",
    "c10-dl-noinc",
    "c10-up",
    "c11-dl",
    "c12-up-dryrun",
    "c12-up-mkpath",
    "c13-up-delete",
    "p1-dl",
    "p1-up",
    "p1c-dl",
    "p2-dl-noinc",
    "p2-up-noinc",
    "p3-dl",
    "p3-up",
    "p4-dl",
    "p4-up",
    "p5-dl",
    "p5-up",
    "p7-dl-full",
    "p7-dl-product",
    "p7-up-full",
    "p7-up-product",
    "p8-dl",
    "p8-up",
    "p9-dl-inc",
    "p9-dl-noinc",
    "p9-up-inc",
    "p9-up-noinc",
];

/// Every decodable capture, with the options read from its own server
/// command: the whole list (all segments, one state) re-encodes byte for
/// byte, and fed ONE byte at a time the streaming decoder gives the same
/// entries and ends in the same state. Every byte boundary of real lists,
/// inside names, ACLs, checksums and id-bearing fields alike, is therefore
/// a recoverable "feed more", and a failed attempt never moves the state.
/// The two 50,000-entry lists go in 997-byte pieces, which still cut
/// entries at every offset.
#[test]
fn b1_every_decodable_capture_round_trips_and_streams_byte_by_byte() {
    for run in DECODABLE {
        eprintln!("b1 capture: {run}");
        let full = sender_app_stream(run);
        let app = &full[file_list_start(run, &full)..];
        let (opts, inc) = options_from_capture(run);
        let lists = decode_session(app, &opts, inc);
        assert_lists_reencode(app, &lists, &opts);

        let chunk = if run.starts_with("p8") { 997 } else { 1 };
        let (streamed, state) = stream_session(app, opts, inc, chunk);
        let expected: Vec<(Vec<FileListEntry>, i32)> = lists
            .iter()
            .map(|l| (l.entries.clone(), l.io_error))
            .collect();
        assert_eq!(
            streamed, expected,
            "{run}: streamed lists and their io_error"
        );
        let mut batch_state = FileListCodecState::new();
        for list in &lists {
            decode_list(app, list.start, &opts, &mut batch_state);
        }
        assert_eq!(state, batch_state, "{run}: final state");
    }
}

/// The captures B1 does not model say so with a typed error at the first
/// entry it cannot read, never with a misparse: xattr set references are
/// B2, hard-link followers are B4. (`p9big-*` is not here: its segments
/// interleave with transfer items, which is B3's driver, not the codec.)
#[test]
fn b1_captures_beyond_b1_are_refused_by_name() {
    for (run, expected) in [
        ("p6-dl", "hardlink"),
        ("p6-up", "hardlink"),
        ("p6-dl-noinc", "hardlink"),
        ("p6-up-noinc", "hardlink"),
        ("p6c-dl", "hardlink"),
    ] {
        let app = sender_app_stream(run);
        let (opts, inc) = options_from_capture(run);
        let mut state = FileListCodecState::new();
        let mut ndx_state = NdxState::new();
        let mut cursor = 0;
        let err = 'walk: loop {
            loop {
                match decode_file_list_entry(&app[cursor..], &opts, &mut state) {
                    Ok((FileListDecodeOutcome::Entry(_), n)) => cursor += n,
                    Ok((FileListDecodeOutcome::EndOfList { .. }, n)) => {
                        cursor += n;
                        break;
                    }
                    Err(e) => break 'walk e,
                }
            }
            assert!(inc, "{run}: a non-incremental list ended without a refusal");
            let (ndx, n) = decode_ndx(&app[cursor..], &mut ndx_state).expect("marker");
            assert!(
                ndx <= NDX_FLIST_OFFSET,
                "{run}: list ended without a refusal"
            );
            cursor += n;
        };
        match (expected, &err) {
            ("hardlink", RealWireError::HardlinkUnsupported { .. }) => {}
            _ => panic!("{run}: expected a {expected} refusal, got {err:?}"),
        }
    }
}

/// The entry ceiling is the caller's and it bites at the first entry past it.
#[test]
fn b1_streaming_entry_count_ceiling_is_enforced() {
    let app = sender_app_stream("p2-dl-noinc");
    let mut decoder =
        FileListStreamDecoder::new(options(true, false), FileListCodecState::new(), 8);
    decoder.feed(&app);
    for _ in 0..8 {
        assert!(matches!(
            decoder.next_outcome(),
            Ok(Some(FileListDecodeOutcome::Entry(_)))
        ));
    }
    assert_eq!(
        decoder.next_outcome(),
        Err(RealWireError::FileListTooManyEntries { limit: 8 })
    );
}

/// A directory with every field at the codec's own limits: the longest
/// path, two full ACLs of the longest names, the most xattrs with the
/// longest names and the largest inline values. 768 ACL named entries and
/// xattr records in all.
fn largest_legal_entry() -> (FileListEntry, FileListDecodeOptions) {
    let named = |i: usize| AclNamedEntry {
        id: u32::MAX - i as u32,
        principal: AclPrincipal::User,
        access: 7,
        name: Some("n".repeat(MAX_ACL_NAME_LEN)),
    };
    let full_acl = || {
        AclWireEntry::Literal(RsyncAcl {
            user_obj: Some(7),
            group_obj: Some(7),
            mask_obj: Some(7),
            other_obj: Some(7),
            names: (0..MAX_ACL_NAMED_ENTRIES).map(named).collect(),
        })
    };
    let xattrs = (0..MAX_XATTR_PAIRS)
        .map(|i| {
            let name = format!("user.{i:0>width$}", width = MAX_XATTR_NAME_LEN - 5);
            XattrPair::inline(name, vec![0xab; MAX_FULL_DATUM])
        })
        .collect::<Vec<_>>();
    let entry = FileListEntry {
        flags: XMIT_LONG_NAME | XMIT_USER_NAME_FOLLOWS | XMIT_GROUP_NAME_FOLLOWS | XMIT_MOD_NSEC,
        path: "d".repeat(4095).into_bytes(),
        size: i64::MAX,
        mtime: i64::MAX,
        mtime_nsec: Some(999_999_999),
        mode: DIR_MODE,
        uid: Some(i64::from(i32::MAX)),
        uid_name: Some("u".repeat(255)),
        gid: Some(i64::from(i32::MAX)),
        gid_name: Some("g".repeat(255)),
        checksum: Vec::new(),
        symlink_target: None,
        rdev: None,
        xattrs: Some(crate::aerorsync::real_wire::XattrWireEntry::Literal(xattrs)),
        acls: Some(FileListAcls {
            access: full_acl(),
            default: Some(full_acl()),
        }),
    };
    let opts = FileListDecodeOptions {
        preserve_acls: true,
        preserve_xattrs: true,
        ..options(true, false)
    };
    (entry, opts)
}

/// The ceiling never refuses a legal entry: a directory with every field
/// at the codec's own limits (longest path, two full ACLs of the longest
/// names, the most xattrs with the longest names and the largest inline
/// values) encodes under half of it, and streams through it intact.
#[test]
fn b1_streaming_largest_legal_entry_fits_the_ceiling() {
    let (entry, opts) = largest_legal_entry();
    let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
    assert!(
        bytes.len() * 2 < MAX_FILE_LIST_ENTRY_BYTES,
        "largest legal entry is {} bytes, not under half the {MAX_FILE_LIST_ENTRY_BYTES} ceiling",
        bytes.len()
    );
    assert!(bytes.len() > 200_000, "the entry really is at the limits");

    let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1);
    let mut decoded = None;
    for chunk in bytes.chunks(4096) {
        decoder.feed(chunk);
        if let Some(outcome) = decoder
            .next_outcome()
            .expect("a legal entry is not refused")
        {
            decoded = Some(outcome);
        }
    }
    assert_eq!(decoded, Some(FileListDecodeOutcome::Entry(entry)));
}

/// The per-entry ceiling bites on an entry that is still incomplete. Every
/// field has its own bound, so no entry reaches the default ceiling; a
/// caller-lowered one shows the mechanism on a legal entry with a
/// 3,000-byte path. The declared name length is in its first 64 bytes, and
/// it already shows the entry cannot fit: the refusal comes there, not
/// after 1 KiB more of a name that could never be kept.
#[test]
fn b1_streaming_per_entry_byte_ceiling_is_enforced() {
    let entry = FileListEntry {
        path: "p".repeat(3000).into_bytes(),
        ..regular_entry(FILE_MODE, MTIME, XMIT_LONG_NAME)
    };
    let opts = options(false, false);
    let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
    let mut decoder =
        FileListStreamDecoder::new(opts, FileListCodecState::new(), 10).with_max_entry_bytes(1024);
    decoder.feed(&bytes[..64]);
    match decoder.next_outcome() {
        Err(RealWireError::FileListEntryTooLarge { limit, buffered }) => {
            assert_eq!((limit, buffered), (1024, 64), "refused at the first chunk");
        }
        other => panic!(
            "the first 64 bytes of a {}-byte entry under a 1024-byte ceiling: {other:?}",
            bytes.len()
        ),
    }
}

/// rsync's `recv_file_entry` exits on `l1 + l2 >= MAXPATHLEN` before it
/// reads the name. So does the codec, as a refusal and not as a wait: a
/// stream decoder given only the declared length must fail at once,
/// instead of asking for 4 KiB more that could never make the entry legal.
/// One byte shorter is the longest legal path, and decodes.
#[test]
fn b1_path_at_maxpathlen_is_refused_before_its_bytes_arrive() {
    let opts = options(false, false);
    let mut head = encode_varint(XMIT_LONG_NAME as i32);
    head.extend_from_slice(&encode_varint(MAXPATHLEN as i32));
    assert_eq!(
        decode_file_list_entry(&head, &opts, &mut FileListCodecState::new()),
        Err(RealWireError::PathTooLong {
            field: "path",
            declared: MAXPATHLEN,
            max: MAXPATHLEN - 1,
        })
    );
    let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1);
    decoder.feed(&head);
    assert!(matches!(
        decoder.next_outcome(),
        Err(RealWireError::PathTooLong { .. })
    ));

    // The same overflow reached through the prefix of the previous name.
    let mut state = FileListCodecState::new();
    let previous = FileListEntry {
        path: "q".repeat(200).into_bytes(),
        ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
    };
    let mut bytes = encode_file_list_entry(&previous, &opts, &mut state.clone());
    let n = bytes.len();
    bytes.extend_from_slice(&encode_varint((XMIT_SAME_NAME | XMIT_LONG_NAME) as i32));
    bytes.push(200);
    bytes.extend_from_slice(&encode_varint((MAXPATHLEN - 200) as i32));
    decode_file_list_entry(&bytes, &opts, &mut state).expect("previous entry");
    assert!(matches!(
        decode_file_list_entry(&bytes[n..], &opts, &mut state),
        Err(RealWireError::PathTooLong { declared, .. }) if declared == MAXPATHLEN
    ));

    let longest = FileListEntry {
        path: "r".repeat(MAXPATHLEN - 1).into_bytes(),
        ..regular_entry(FILE_MODE, MTIME, XMIT_LONG_NAME)
    };
    let bytes = encode_file_list_entry(&longest, &opts, &mut FileListCodecState::new());
    let (outcome, _) = decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new())
        .expect("a path of MAXPATHLEN - 1 bytes is legal");
    assert_eq!(outcome, FileListDecodeOutcome::Entry(longest));
}

/// A symlink target must fit MAXPATHLEN with its NUL (`linkname_len =
/// read_varint30(f) + 1; if (linkname_len > MAXPATHLEN)` in rsync).
#[test]
fn b1_symlink_target_at_maxpathlen_is_refused_before_its_bytes_arrive() {
    let opts = options(false, false);
    let mut bytes = encode_varint(XMIT_EXTENDED_FLAGS as i32);
    bytes.push(1);
    bytes.push(b'l');
    bytes.extend_from_slice(&encode_varlong(0, 3));
    bytes.extend_from_slice(&encode_varlong(MTIME, 4));
    bytes.extend_from_slice(&0o120_777u32.to_le_bytes());
    bytes.extend_from_slice(&encode_varint(MAXPATHLEN as i32));
    assert_eq!(
        decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new()),
        Err(RealWireError::PathTooLong {
            field: "symlink_target",
            declared: MAXPATHLEN,
            max: MAXPATHLEN - 1,
        })
    );
}

/// Below protocol 30 rsync sends ids, times and device numbers in other
/// shapes; the codec says so instead of reading them as varints.
#[test]
fn b1_protocol_below_30_is_refused_by_name() {
    let opts = FileListDecodeOptions {
        protocol: 29,
        ..options(false, false)
    };
    assert_eq!(
        decode_file_list_entry(&[0x01, 0x01, b'f'], &opts, &mut FileListCodecState::new()),
        Err(RealWireError::FileListProtocolUnsupported { protocol: 29 })
    );
}

/// CodeRabbit CLI on #1645: a name suffix above 255 bytes is encoded with
/// XMIT_LONG_NAME, set by the encoder as rsync's sender sets it, instead of
/// a panic of the upload task. An NTFS or APFS name can be that long: 130
/// times `é` plus `.bin` is 264 UTF-8 bytes. 255 bytes keeps the one-byte
/// length; 256 takes the varint, in both flag dialects.
#[test]
fn b1_encoder_sets_long_name_for_a_suffix_above_255_bytes() {
    let ntfs = format!("{}.bin", "é".repeat(130));
    assert_eq!(ntfs.len(), 264);
    for varint in [true, false] {
        let opts = FileListDecodeOptions {
            xfer_flags_as_varint: varint,
            ..options(false, false)
        };
        for path in [
            "s".repeat(255).into_bytes(),
            "s".repeat(256).into_bytes(),
            ntfs.clone().into_bytes(),
        ] {
            let entry = FileListEntry {
                path: path.clone(),
                ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
            };
            let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
            let (outcome, used) =
                decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new()).unwrap();
            assert_eq!(used, bytes.len(), "varint={varint} len={}", path.len());
            let FileListDecodeOutcome::Entry(decoded) = outcome else {
                panic!("an entry, not the end of the list");
            };
            assert_eq!(decoded.path, path);
            assert_eq!(
                decoded.flags & XMIT_LONG_NAME != 0,
                path.len() > 255,
                "varint={varint} len={}",
                path.len()
            );
        }
    }
}

/// CodeRabbit CLI on #1645: rsync carries ids through a signed varint read
/// back into the unsigned `id_t`, so uid 2147483648 is negative on the
/// wire. The id list and the file list entry take it back unsigned and send
/// it in the same bytes; the list's terminator still ends it.
#[test]
fn b1_ids_at_or_above_2_pow_31_cross_the_wire_unsigned() {
    let high: i64 = 2_147_483_648;
    let list = IdNameList {
        names: vec![
            (high, "big".to_string()),
            (u32::MAX as i64, "top".to_string()),
        ],
        id0_name: None,
    };
    let bytes = encode_id_list(&list, false).expect("list encodes");
    let mut expected = encode_varint(i32::MIN);
    expected.extend_from_slice(&[3, b'b', b'i', b'g']);
    expected.extend_from_slice(&encode_varint(-1));
    expected.extend_from_slice(&[3, b't', b'o', b'p']);
    expected.extend_from_slice(&encode_varint(0));
    assert_eq!(bytes, expected);
    let (decoded, used) = decode_id_list(&bytes, false).unwrap();
    assert_eq!(used, bytes.len(), "the terminator ends the list");
    assert_eq!(decoded, list);

    let opts = options(true, false);
    let entry = FileListEntry {
        uid: Some(high),
        gid: Some(u32::MAX as i64),
        ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
    };
    let mut enc = FileListCodecState::new();
    let bytes = encode_file_list_entry(&entry, &opts, &mut enc);
    let mut dec = FileListCodecState::new();
    let (outcome, _) = decode_file_list_entry(&bytes, &opts, &mut dec).unwrap();
    assert_eq!(outcome, FileListDecodeOutcome::Entry(entry));
    assert_eq!(dec, enc);
}

/// CodeRabbit CLI on #1645: an entry with `-o` and no uid used to send 0
/// while the encoder kept the uid before it, so the two ends inherited
/// different ids. Independent review of #1646: a missing uid or gid now goes
/// out as nothing at all, never as 0 (root): the entry is refused before a
/// byte is written, both ends keep the state they had, and a later
/// XMIT_SAME_UID / XMIT_SAME_GID entry inherits the id the peer saw last.
#[test]
fn b1_an_explicit_missing_id_is_refused_and_the_previous_one_is_inherited() {
    let opts = options(true, false);
    let first = FileListEntry {
        path: b"a".to_vec(),
        uid: Some(1000),
        gid: Some(1000),
        ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
    };
    let mut enc = FileListCodecState::new();
    let mut dec = FileListCodecState::new();
    let mut wire = encode_file_list_entry(&first, &opts, &mut enc);
    let (_, consumed) = decode_file_list_entry(&wire, &opts, &mut dec).unwrap();
    assert_eq!(consumed, wire.len());
    assert_eq!(
        dec, enc,
        "both ends hold the same state after the first entry"
    );
    let mut dec = FileListCodecState::new();
    for (id, missing) in [
        (
            "uid",
            FileListEntry {
                path: b"b".to_vec(),
                gid: Some(1000),
                ..regular_entry(FILE_MODE, MTIME, XMIT_SAME_MODE | XMIT_SAME_TIME)
            },
        ),
        (
            "gid",
            FileListEntry {
                path: b"b".to_vec(),
                uid: Some(1000),
                ..regular_entry(FILE_MODE, MTIME, XMIT_SAME_MODE | XMIT_SAME_TIME)
            },
        ),
    ] {
        let before = enc.clone();
        match try_encode_file_list_entry(&missing, &opts, &mut enc) {
            Err(RealWireError::FileListEntryRejected { reason }) => assert!(
                reason.contains(&format!("carries no {id},")),
                "{id}: {reason}"
            ),
            other => panic!("{id}: expected a refusal, got {other:?}"),
        }
        assert_eq!(enc, before, "{id}: state moved on a refused entry");
    }
    let same = FileListEntry {
        path: b"c".to_vec(),
        ..regular_entry(
            FILE_MODE,
            MTIME,
            XMIT_SAME_MODE | XMIT_SAME_TIME | XMIT_SAME_UID | XMIT_SAME_GID,
        )
    };
    wire.extend(encode_file_list_entry(&same, &opts, &mut enc));
    let mut inherited = Vec::new();
    let mut at = 0;
    while at < wire.len() {
        let (outcome, consumed) = decode_file_list_entry(&wire[at..], &opts, &mut dec).unwrap();
        at += consumed;
        let FileListDecodeOutcome::Entry(decoded) = outcome else {
            panic!("an entry");
        };
        inherited.push((decoded.uid, decoded.gid));
    }
    assert_eq!(dec, enc, "both ends hold the same state");
    assert_eq!(
        inherited,
        vec![(Some(1000), Some(1000)), (Some(1000), Some(1000))]
    );
}

/// CodeRabbit CLI on #1645: an entry refused by the entry count limit used
/// to move the cursor, the count and the inherited state first, so
/// `into_parts` dropped its bytes. It now leaves all three as they were. A
/// terminator right after the last allowed entry is still accepted.
#[test]
fn b1_an_entry_over_the_count_limit_is_not_consumed() {
    let opts = options(false, false);
    let first = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    let second = FileListEntry {
        path: b"g".to_vec(),
        ..regular_entry(FILE_MODE, MTIME, XMIT_SAME_MODE | XMIT_SAME_TIME)
    };
    let mut enc = FileListCodecState::new();
    let first_bytes = encode_file_list_entry(&first, &opts, &mut enc);
    let after_first = enc.clone();
    let second_bytes = encode_file_list_entry(&second, &opts, &mut enc);

    let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1);
    decoder.feed(&first_bytes);
    decoder.feed(&second_bytes);
    assert!(matches!(
        decoder.next_outcome(),
        Ok(Some(FileListDecodeOutcome::Entry(_)))
    ));
    assert_eq!(
        decoder.next_outcome(),
        Err(RealWireError::FileListTooManyEntries { limit: 1 })
    );
    assert_eq!(decoder.entries_decoded(), 1);
    let (state, rest) = decoder.into_parts();
    assert_eq!(state, after_first);
    assert_eq!(rest, second_bytes, "the refused entry's bytes are kept");

    let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1);
    decoder.feed(&first_bytes);
    decoder.feed(&encode_file_list_terminator(&opts));
    assert!(matches!(
        decoder.next_outcome(),
        Ok(Some(FileListDecodeOutcome::Entry(_)))
    ));
    assert_eq!(
        decoder.next_outcome(),
        Ok(Some(FileListDecodeOutcome::EndOfList { io_error: 0 }))
    );
}

/// CodeRabbit CLI on #1645: the per-entry byte ceiling applied only to an
/// entry still incomplete, so the same oversized entry passed when it
/// arrived in one chunk. It is refused however the stream is split, the
/// refusal leaves the codec state and every byte fed where they were (the
/// complete entry and the incomplete one alike), and a chunk holding
/// several entries within the ceiling is accepted.
#[test]
fn b1_the_entry_byte_ceiling_does_not_depend_on_the_chunking() {
    let opts = options(false, false);
    let big = FileListEntry {
        path: "p".repeat(3000).into_bytes(),
        ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
    };
    let bytes = encode_file_list_entry(&big, &opts, &mut FileListCodecState::new());
    for chunk in [64, bytes.len()] {
        let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), usize::MAX)
            .with_max_entry_bytes(1024);
        let mut refused = None;
        let mut fed = 0;
        for piece in bytes.chunks(chunk) {
            decoder.feed(piece);
            fed += piece.len();
            match decoder.next_outcome() {
                Ok(None) => continue,
                Ok(Some(outcome)) => panic!("chunk {chunk}: accepted {outcome:?}"),
                Err(e) => {
                    refused = Some(e);
                    break;
                }
            }
        }
        assert!(
            matches!(
                refused,
                Some(RealWireError::FileListEntryTooLarge { limit: 1024, .. })
            ),
            "chunk {chunk}: {refused:?}"
        );
        assert_eq!(decoder.entries_decoded(), 0, "chunk {chunk}");
        let (state, rest) = decoder.into_parts();
        assert_eq!(
            state,
            FileListCodecState::new(),
            "chunk {chunk}: state moved"
        );
        assert_eq!(rest, bytes[..fed], "chunk {chunk}: fed bytes not kept");
    }

    let mut enc = FileListCodecState::new();
    let mut several = Vec::new();
    for name in ["a", "b", "c"] {
        let entry = FileListEntry {
            path: name.repeat(400).into_bytes(),
            ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
        };
        several.extend_from_slice(&encode_file_list_entry(&entry, &opts, &mut enc));
    }
    assert!(several.len() > 1024);
    let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), usize::MAX)
        .with_max_entry_bytes(1024);
    decoder.feed(&several);
    for _ in 0..3 {
        assert!(matches!(
            decoder.next_outcome(),
            Ok(Some(FileListDecodeOutcome::Entry(_)))
        ));
    }
}

/// CodeRabbit on #1645: with a ceiling below the length of an end-of-list
/// marker, the same marker carrying an I/O error was accepted whole and
/// refused when split, because a partial marker was measured against the
/// entry ceiling. Both flag encodings now give the end of the list however
/// the marker arrives.
#[test]
fn b1_a_split_end_of_list_marker_passes_any_entry_ceiling() {
    for varint in [true, false] {
        let mut opts = options(false, false);
        opts.xfer_flags_as_varint = varint;
        let marker = encode_file_list_terminator_with_io_error(&opts, 300).expect("safe list");
        assert!(marker.len() > 2, "varint {varint}: {marker:02x?}");
        for chunk in [marker.len(), 1] {
            let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1)
                .with_max_entry_bytes(2);
            let mut outcome = None;
            for piece in marker.chunks(chunk) {
                decoder.feed(piece);
                outcome = decoder
                    .next_outcome()
                    .unwrap_or_else(|e| panic!("varint {varint}, chunk {chunk}: {e}"));
            }
            assert_eq!(
                outcome,
                Some(FileListDecodeOutcome::EndOfList { io_error: 300 }),
                "varint {varint}, chunk {chunk}"
            );
        }
    }
}

/// CodeRabbit on #1645: every poll on an incomplete entry parsed it again
/// from its first byte, so feeding an entry one byte at a time cost work
/// quadratic in its size. An attempt that stops short now records the
/// bytes the entry needs at least, and the next attempt waits for them:
/// three entries with 3,000-byte names, fed one byte at a time, take a few
/// attempts per field instead of one per byte, and decode exactly as when
/// fed whole.
#[test]
fn b1_a_stream_fed_byte_by_byte_does_not_reparse_every_byte() {
    let opts = options(false, false);
    let mut enc = FileListCodecState::new();
    let mut bytes = Vec::new();
    for name in ["a", "b", "c"] {
        let entry = FileListEntry {
            path: name.repeat(3000).into_bytes(),
            ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
        };
        bytes.extend_from_slice(&encode_file_list_entry(&entry, &opts, &mut enc));
    }
    bytes.extend_from_slice(&encode_file_list_terminator(&opts));

    let run = |chunk: usize| {
        let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), usize::MAX);
        let mut outcomes = Vec::new();
        for piece in bytes.chunks(chunk) {
            decoder.feed(piece);
            while let Some(outcome) = decoder.next_outcome().expect("decode") {
                outcomes.push(outcome);
            }
        }
        (outcomes, decoder.decode_attempts())
    };
    let (whole, whole_attempts) = run(bytes.len());
    let (bytewise, bytewise_attempts) = run(1);
    assert_eq!(bytewise, whole);
    assert_eq!(whole_attempts, 4, "three entries and the marker");
    assert!(
        bytewise_attempts <= 4 * 16,
        "{bytewise_attempts} attempts for {} bytes fed one at a time",
        bytes.len()
    );
}

/// CodeRabbit on #1645, after the resume bound above: an attempt still
/// parsed the entry from its first byte, so an entry with many ACL named
/// entries and xattr records, fed in small pieces, was parsed again from
/// its first record at every record boundary, quadratic in the number of
/// records. The head and every decoded record are now kept across
/// attempts. The largest legal entry, 768 records, is fed whole, in 4 KiB
/// chunks, in 7-byte chunks and one byte at a time: it decodes the same,
/// its head is parsed a fixed number of times whatever the records, and
/// each attempt starts at most one record that it does not finish, counted
/// where the parsing starts rather than from the decoder's own
/// bookkeeping. This entry's head has 13 fields, and an attempt can stop
/// twice in one (the first byte of a varint, then its rest), so the head
/// is parsed at most 2 x 13 times short, once whole, and once more when the
/// poll after the entry starts on an empty buffer: 28. One byte at a time
/// it is parsed 21 times.
#[test]
fn b1_records_decoded_by_an_attempt_are_not_parsed_again() {
    let (entry, opts) = largest_legal_entry();
    let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
    let records = 2 * MAX_ACL_NAMED_ENTRIES + MAX_XATTR_PAIRS;
    for chunk in [bytes.len(), 4096, 7, 1] {
        let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1);
        let mut decoded = None;
        take_parse_work();
        for piece in bytes.chunks(chunk) {
            decoder.feed(piece);
            while let Some(outcome) = decoder.next_outcome().expect("a legal entry") {
                decoded = Some(outcome);
            }
        }
        let (heads, parsed) = take_parse_work();
        let attempts = decoder.decode_attempts();
        assert_eq!(
            decoded,
            Some(FileListDecodeOutcome::Entry(entry.clone())),
            "chunk {chunk}"
        );
        assert!(
            heads <= 2 * 13 + 2,
            "chunk {chunk}: the head was parsed {heads} times in {attempts} attempts"
        );
        assert!(
            parsed <= records + attempts,
            "chunk {chunk}: {parsed} record parses for {records} records in {attempts} attempts"
        );
    }
}

/// The wait above is safe only if the bound it waits for never passes the
/// end of the entry: a decoder that waited past it would sit on a complete
/// entry while the peer waits for an answer. For every entry and marker of
/// every decodable capture (the first 300 of each 50,000-entry list), every
/// proper prefix stops short with a bound above the prefix and at most the
/// entry's own length.
#[test]
fn b1_the_resume_bound_never_passes_the_end_of_a_real_entry() {
    for run in DECODABLE {
        let full = sender_app_stream(run);
        let app = &full[file_list_start(run, &full)..];
        let (opts, inc) = options_from_capture(run);
        let lists = decode_session(app, &opts, inc);
        let mut state = FileListCodecState::new();
        for list in &lists {
            let mut cursor = list.start;
            for index in 0.. {
                let (outcome, n) =
                    decode_file_list_entry(&app[cursor..], &opts, &mut state.clone())
                        .unwrap_or_else(|e| panic!("{run} at {cursor:#x}: {e}"));
                if index < 300 || !run.starts_with("p8") {
                    for k in 0..n {
                        let err = decode_file_list_entry(
                            &app[cursor..cursor + k],
                            &opts,
                            &mut state.clone(),
                        )
                        .expect_err("a proper prefix is incomplete");
                        assert!(is_incomplete_entry(&err), "{run} at {cursor:#x}+{k}: {err}");
                        let needs = incomplete_entry_needs(&err, k);
                        assert!(
                            k < needs && needs <= n,
                            "{run} at {cursor:#x}: prefix {k} of {n} says {needs} ({err})"
                        );
                    }
                }
                decode_file_list_entry(&app[cursor..], &opts, &mut state).expect("decoded above");
                cursor += n;
                if matches!(outcome, FileListDecodeOutcome::EndOfList { .. }) {
                    break;
                }
            }
            assert_eq!(cursor, list.end, "{run}");
        }
    }
}

/// Without `-l` the peer expects no target: sending one would be read as
/// the next entry.
#[test]
#[should_panic(expected = "symlink target the session does not put on the wire")]
fn b1_encoder_refuses_a_symlink_target_without_links() {
    let entry = FileListEntry {
        symlink_target: Some(b"t".to_vec()),
        ..regular_entry(0o120_777, MTIME, XMIT_EXTENDED_FLAGS)
    };
    let opts = FileListDecodeOptions {
        preserve_links: false,
        ..options(false, false)
    };
    encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
}

/// A device number under a session without `-D`, and a device with no
/// number under one with it, are both caller bugs.
#[test]
#[should_panic(expected = "device number the session does not put on the wire")]
fn b1_encoder_refuses_an_rdev_without_devices() {
    let entry = FileListEntry {
        rdev: Some(Rdev { major: 1, minor: 3 }),
        ..regular_entry(0o020_666, MTIME, XMIT_EXTENDED_FLAGS)
    };
    encode_file_list_entry(
        &entry,
        &options(false, false),
        &mut FileListCodecState::new(),
    );
}

#[test]
#[should_panic(expected = "negotiated -D but carries no device number")]
fn b1_encoder_refuses_a_device_without_rdev_under_devices() {
    let entry = FileListEntry {
        uid: Some(1000),
        gid: Some(1000),
        ..regular_entry(0o020_666, MTIME, XMIT_EXTENDED_FLAGS)
    };
    encode_file_list_entry(
        &entry,
        &options(true, false),
        &mut FileListCodecState::new(),
    );
}

#[test]
#[should_panic(expected = "sets XMIT_SAME_RDEV_MAJOR but its major differs")]
fn b1_encoder_refuses_a_same_rdev_major_flag_that_lies() {
    let entry = FileListEntry {
        rdev: Some(Rdev { major: 1, minor: 3 }),
        uid: Some(1000),
        gid: Some(1000),
        ..regular_entry(0o020_666, MTIME, XMIT_SAME_RDEV_MAJOR)
    };
    encode_file_list_entry(
        &entry,
        &options(true, false),
        &mut FileListCodecState::new(),
    );
}

// ---------------------------------------------------------------------------
// Point 3, 4, 5: session tables (12-multi-entry-wire-evidence.md §4, §5, §6)
// ---------------------------------------------------------------------------

/// Decode one capture's whole session into owned lists plus the app
/// stream they came from, so re-encode comparisons can slice it.
fn decode_capture_session(run: &str) -> (Vec<u8>, FileListDecodeOptions, Vec<DecodedList>) {
    let full = sender_app_stream(run);
    let start = file_list_start(run, &full);
    let app = full[start..].to_vec();
    let (opts, inc) = options_from_capture(run);
    let lists = decode_session(&app, &opts, inc);
    (app, opts, lists)
}

/// Every entry of every list of a session, in wire order.
fn wire_order_entries(lists: &[DecodedList]) -> Vec<&FileListEntry> {
    lists.iter().flat_map(|l| l.entries.iter()).collect()
}

/// One named ACL entry as the captures carry it: numeric id, user
/// principal, no inline name (ACL_NAME_FOLLOWS not set in these wires).
fn named_acl_entry(id: u32, access: u8) -> AclNamedEntry {
    AclNamedEntry {
        id,
        principal: AclPrincipal::User,
        access,
        name: None,
    }
}

/// §4: xattr sets resolve in wire order on `p3-up` and `p3-dl`: set 0 is
/// the empty set of the directory, set 1 `user.color=red`, set 2
/// `user.color=blue` + `user.tag=x`, and the last entry is a reference to
/// set 2 that resolves equal to it.
#[test]
fn b2_point3_xattr_sets_resolve_in_wire_order() {
    let red = vec![XattrPair::inline("user.color", "red".as_bytes())];
    let blue_tag = vec![
        XattrPair::inline("user.color", "blue".as_bytes()),
        XattrPair::inline("user.tag", "x".as_bytes()),
    ];
    for run in ["p3-up", "p3-dl"] {
        let (_app, _opts, lists) = decode_capture_session(run);
        let entries = wire_order_entries(&lists);
        assert_eq!(entries.len(), 4, "{run}");
        assert_eq!(entries[0].path, b"xa".as_slice(), "{run}");
        assert_eq!(entries[1].path, b"xa/f3".as_slice(), "{run}");
        assert_eq!(entries[2].path, b"xa/f1".as_slice(), "{run}");
        assert_eq!(entries[3].path, b"xa/f2".as_slice(), "{run}");
        // wire shapes: the directory is literal set 0 (empty), the last
        // entry is the only reference
        assert_eq!(entries[0].xattrs, Some(XattrWireEntry::Literal(vec![])));
        assert_eq!(entries[3].xattrs, Some(XattrWireEntry::Reference(2)));

        let mut tables = SessionTables::new();
        let resolved: Vec<_> = entries
            .iter()
            .map(|e| tables.resolve_entry(e).expect("{run}: resolve"))
            .collect();
        assert_eq!(resolved[0].xattrs, Some(vec![]), "{run}: set 0");
        assert_eq!(resolved[1].xattrs, Some(red.clone()), "{run}: set 1");
        assert_eq!(resolved[2].xattrs, Some(blue_tag.clone()), "{run}: set 2");
        assert_eq!(
            resolved[3].xattrs,
            Some(blue_tag.clone()),
            "{run}: reference to set 2 resolves equal to set 2"
        );
    }
}

/// §5: ACL references resolve in wire order on `p4-up` and `p4-dl` (same
/// shape, verified): `u:12345:rw-` plus the mask-covered group bits on
/// f3, `u:12345:r--` on f1, and f2's reference to access index 2 resolves
/// equal to f1's ACL.
#[test]
fn b2_point4_acl_references_resolve_in_wire_order() {
    let f3_acl = RsyncAcl {
        group_obj: Some(4),
        names: vec![named_acl_entry(12345, 6)],
        ..RsyncAcl::default()
    };
    let f1_acl = RsyncAcl {
        names: vec![named_acl_entry(12345, 4)],
        ..RsyncAcl::default()
    };
    for run in ["p4-up", "p4-dl"] {
        let (_app, _opts, lists) = decode_capture_session(run);
        let entries = wire_order_entries(&lists);
        assert_eq!(entries.len(), 4, "{run}");
        assert_eq!(entries[0].path, b"ac".as_slice(), "{run}");
        assert_eq!(entries[1].path, b"ac/f3".as_slice(), "{run}");
        assert_eq!(entries[2].path, b"ac/f1".as_slice(), "{run}");
        assert_eq!(entries[3].path, b"ac/f2".as_slice(), "{run}");
        assert_eq!(
            entries[3].acls.as_ref().expect("-A session").access,
            AclWireEntry::Reference(2),
            "{run}: f2 is the only access reference"
        );

        let mut tables = SessionTables::new();
        let resolved: Vec<_> = entries
            .iter()
            .map(|e| tables.resolve_entry(e).expect("{run}: resolve"))
            .collect();
        assert_eq!(
            resolved[0].acl_access,
            Some(RsyncAcl::empty()),
            "{run}: ac access"
        );
        assert_eq!(
            resolved[0].acl_default,
            Some(RsyncAcl::empty()),
            "{run}: ac default"
        );
        assert_eq!(resolved[1].acl_access, Some(f3_acl.clone()), "{run}: f3");
        assert_eq!(resolved[2].acl_access, Some(f1_acl.clone()), "{run}: f1");
        assert_eq!(
            resolved[3].acl_access,
            Some(f1_acl.clone()),
            "{run}: f2 via the reference to index 2"
        );
        assert_eq!(
            resolved[1].acl_default, None,
            "{run}: files carry no default ACL"
        );
    }
}

/// §6: `da/sub` resolves DEFAULT 0 after two access literals on `p5-up`
/// and `p5-dl`: access and default have separate index spaces.
#[test]
fn b2_point5_default_acl_has_its_own_index_space() {
    let da_default = RsyncAcl {
        user_obj: Some(7),
        group_obj: Some(7),
        mask_obj: Some(7),
        other_obj: Some(5),
        names: vec![named_acl_entry(12345, 7)],
    };
    let sub_access = RsyncAcl {
        names: vec![named_acl_entry(12345, 7)],
        ..RsyncAcl::default()
    };
    let f_access = RsyncAcl {
        group_obj: Some(7),
        names: vec![named_acl_entry(12345, 7)],
        ..RsyncAcl::default()
    };
    for run in ["p5-up", "p5-dl"] {
        let (_app, _opts, lists) = decode_capture_session(run);
        let entries = wire_order_entries(&lists);
        assert_eq!(entries.len(), 3, "{run}");
        assert_eq!(entries[0].path, b"da".as_slice(), "{run}");
        assert_eq!(entries[1].path, b"da/sub".as_slice(), "{run}");
        assert_eq!(entries[2].path, b"da/f".as_slice(), "{run}");
        assert_eq!(
            entries[1].acls.as_ref().expect("-A session").default,
            Some(AclWireEntry::Reference(0)),
            "{run}: da/sub default is a reference to default 0"
        );

        let mut tables = SessionTables::new();
        let resolved: Vec<_> = entries
            .iter()
            .map(|e| tables.resolve_entry(e).expect("{run}: resolve"))
            .collect();
        // two access literals were emitted (da, da/sub) before the
        // default reference: with one shared table, index 0 would resolve
        // to da's EMPTY access ACL instead of da's default
        assert_eq!(
            resolved[0].acl_access,
            Some(RsyncAcl::empty()),
            "{run}: da access"
        );
        assert_eq!(
            resolved[0].acl_default,
            Some(da_default.clone()),
            "{run}: da default"
        );
        assert_eq!(
            resolved[1].acl_access,
            Some(sub_access.clone()),
            "{run}: da/sub access"
        );
        assert_eq!(
            resolved[1].acl_default,
            Some(da_default.clone()),
            "{run}: da/sub default 0 in its own space"
        );
        assert_eq!(
            resolved[2].acl_access,
            Some(f_access.clone()),
            "{run}: da/f access"
        );
        assert_eq!(resolved[2].acl_default, None, "{run}: da/f has no default");
    }
}

/// The strong oracle: for every p3/p4/p5 capture, resolve each entry with
/// one receiving `SessionTables`, rebuild the wire entries from the
/// resolved metadata with `intern_acl`/`intern_xattrs` on a FRESH sending
/// `SessionTables`, and re-encode: the bytes must equal the capture. This
/// proves wire order, the two ACL index spaces and first-equal interning
/// together.
#[test]
fn b2_session_tables_reencode_every_capture_byte_for_byte() {
    for run in ["p3-dl", "p3-up", "p4-dl", "p4-up", "p5-dl", "p5-up"] {
        let (app, opts, lists) = decode_capture_session(run);
        let mut receive = SessionTables::new();
        let mut send = SessionTables::new();
        let mut state = FileListCodecState::new();
        for (i, list) in lists.iter().enumerate() {
            let mut bytes = Vec::new();
            for entry in &list.entries {
                let resolved = receive.resolve_entry(entry).expect("{run}: resolve");
                let mut rebuilt = entry.clone();
                if entry.acls.is_some() {
                    let access = send
                        .intern_acl(
                            AclTable::Access,
                            resolved.acl_access.clone().expect("access"),
                        )
                        .expect("{run}: intern access");
                    let default = resolved.acl_default.clone().map(|d| {
                        send.intern_acl(AclTable::Default, d)
                            .expect("{run}: intern default")
                    });
                    rebuilt.acls = Some(FileListAcls { access, default });
                }
                if entry.xattrs.is_some() {
                    rebuilt.xattrs = Some(
                        send.intern_xattrs(resolved.xattrs.clone().expect("xattrs"))
                            .expect("{run}: intern xattrs"),
                    );
                }
                bytes.extend_from_slice(&encode_file_list_entry(&rebuilt, &opts, &mut state));
            }
            bytes.extend_from_slice(
                &encode_file_list_terminator_with_io_error(&opts, list.io_error)
                    .expect("a captured end marker is valid for its own session"),
            );
            assert_eq!(
                bytes,
                app[list.start..list.end],
                "{run}: list {i} rebuilt from resolved metadata must re-encode byte for byte"
            );
        }
    }
}

/// CodeRabbit on a5a42577e: an incomplete entry whose fields read so far
/// show it needs more than the per-entry ceiling is refused at once,
/// instead of asking the caller for bytes that could not make it fit. A
/// regular entry of `len` bytes: its first `len - 1` bytes are refused
/// under a ceiling of `len - 1` (the entry needs at least one more byte)
/// and leave the decoder as it was, while under a ceiling of `len` they
/// wait and the last byte completes the entry.
#[test]
fn b1_an_entry_that_cannot_fit_the_ceiling_is_refused_before_it_completes() {
    let opts = options(false, false);
    let entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
    let len = bytes.len();
    let prefix = &bytes[..len - 1];

    let mut tight = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1)
        .with_max_entry_bytes(len - 1);
    tight.feed(prefix);
    match tight.next_outcome() {
        Err(RealWireError::FileListEntryTooLarge { limit, buffered }) => {
            assert_eq!((limit, buffered), (len - 1, len - 1));
        }
        other => panic!(
            "a {len}-byte entry waited under a {}-byte ceiling: {other:?}",
            len - 1
        ),
    }
    let (state, rest) = tight.into_parts();
    assert_eq!(state, FileListCodecState::new(), "state moved");
    assert_eq!(rest, prefix, "fed bytes not kept");

    let mut exact =
        FileListStreamDecoder::new(opts, FileListCodecState::new(), 1).with_max_entry_bytes(len);
    exact.feed(prefix);
    assert_eq!(exact.next_outcome(), Ok(None));
    exact.feed(&bytes[len - 1..]);
    assert_eq!(
        exact.next_outcome(),
        Ok(Some(FileListDecodeOutcome::Entry(entry)))
    );
}

/// The early refusal reads a lower bound on the entry's length from the
/// fields seen so far, and a bound that overshot would refuse a legal
/// entry. An entry exactly as long as the ceiling decodes when fed in
/// chunks of 1, 7 and 4096 bytes and whole: a small regular file, and the
/// largest legal entry ([`largest_legal_entry`]). One byte at a time
/// reaches every buffered length, so a bound that overshot at any of them
/// fails here.
#[test]
fn b1_an_entry_exactly_at_the_ceiling_decodes_in_selected_chunk_sizes() {
    let (large, large_opts) = largest_legal_entry();
    let cases = [
        (
            regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS),
            options(false, false),
        ),
        (large, large_opts),
    ];
    for (entry, opts) in cases {
        let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        for chunk in [1, 7, 4096, bytes.len()] {
            let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1)
                .with_max_entry_bytes(bytes.len());
            let mut decoded = None;
            for piece in bytes.chunks(chunk) {
                decoder.feed(piece);
                let outcome = decoder
                    .next_outcome()
                    .unwrap_or_else(|e| panic!("{}-byte entry, chunk {chunk}: {e}", bytes.len()));
                if outcome.is_some() {
                    decoded = outcome;
                }
            }
            assert_eq!(
                decoded,
                Some(FileListDecodeOutcome::Entry(entry.clone())),
                "{}-byte entry, chunk {chunk}",
                bytes.len()
            );
        }
    }
}

/// A reference past the end of the access ACL table, empty and non-empty.
#[test]
fn b2_acl_access_reference_out_of_range() {
    let mut tables = SessionTables::new();
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.acls = Some(FileListAcls {
        access: AclWireEntry::Reference(0),
        default: None,
    });
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::ReferenceOutOfRange {
            table: SessionTable::AclAccess,
            index: 0,
            len: 0,
        })
    );
    // non-empty table: one literal (index 0), then Reference(1) is one
    // past the end; a "return the last element" bug would resolve it
    let mut tables = SessionTables::new();
    let mut literal_entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    literal_entry.acls = Some(FileListAcls {
        access: AclWireEntry::Literal(RsyncAcl::empty()),
        default: None,
    });
    tables
        .resolve_entry(&literal_entry)
        .expect("the literal fills the table");
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.acls = Some(FileListAcls {
        access: AclWireEntry::Reference(1),
        default: None,
    });
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::ReferenceOutOfRange {
            table: SessionTable::AclAccess,
            index: 1,
            len: 1,
        })
    );
}

/// A reference past the end of the DEFAULT ACL table, with the access
/// table non-empty: the two spaces are separate.
#[test]
fn b2_acl_default_reference_out_of_range_in_its_own_space() {
    let mut tables = SessionTables::new();
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.acls = Some(FileListAcls {
        access: AclWireEntry::Literal(RsyncAcl::empty()),
        default: Some(AclWireEntry::Reference(0)),
    });
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::ReferenceOutOfRange {
            table: SessionTable::AclDefault,
            index: 0,
            len: 0,
        })
    );
    // non-empty default table: access literal + default literal, then an
    // entry with access Reference(0) (valid) and default Reference(1)
    let mut tables = SessionTables::new();
    let mut both_literal = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    both_literal.acls = Some(FileListAcls {
        access: AclWireEntry::Literal(RsyncAcl::empty()),
        default: Some(AclWireEntry::Literal(RsyncAcl::empty())),
    });
    tables
        .resolve_entry(&both_literal)
        .expect("both literals fill their tables");
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.acls = Some(FileListAcls {
        access: AclWireEntry::Reference(0),
        default: Some(AclWireEntry::Reference(1)),
    });
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::ReferenceOutOfRange {
            table: SessionTable::AclDefault,
            index: 1,
            len: 1,
        })
    );
}

/// A reference past the end of the xattr set table, empty and non-empty.
#[test]
fn b2_xattr_reference_out_of_range() {
    let mut tables = SessionTables::new();
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.xattrs = Some(XattrWireEntry::Reference(5));
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::ReferenceOutOfRange {
            table: SessionTable::XattrSet,
            index: 5,
            len: 0,
        })
    );
    // non-empty table: one literal set (index 0), then Reference(1) is one
    // past the end; a "return the last element" bug would resolve it
    let mut tables = SessionTables::new();
    let mut literal_entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    literal_entry.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair::inline(
        "user.color",
        "red".as_bytes(),
    )]));
    tables
        .resolve_entry(&literal_entry)
        .expect("the literal fills the table");
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.xattrs = Some(XattrWireEntry::Reference(1));
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::ReferenceOutOfRange {
            table: SessionTable::XattrSet,
            index: 1,
            len: 1,
        })
    );
}

/// The ACL table refuses the literal past its cap (`TableFull`).
#[test]
fn b2_acl_table_full_at_cap() {
    let mut tables = SessionTables::new();
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.acls = Some(FileListAcls {
        access: AclWireEntry::Literal(RsyncAcl::empty()),
        default: None,
    });
    for _ in 0..MAX_SESSION_ACLS {
        tables.resolve_entry(&entry).expect("under the cap");
    }
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::TableFull {
            table: SessionTable::AclAccess,
            cap: MAX_SESSION_ACLS,
        })
    );
}

/// The xattr table refuses the set past its cap (`TableFull`).
#[test]
fn b2_xattr_table_full_at_cap() {
    let mut tables = SessionTables::new();
    let mut entry = regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS);
    entry.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair::inline(
        "user.color",
        "red".as_bytes(),
    )]));
    for _ in 0..MAX_SESSION_XATTR_SETS {
        tables.resolve_entry(&entry).expect("under the cap");
    }
    assert_eq!(
        tables.resolve_entry(&entry),
        Err(SessionTableError::TableFull {
            table: SessionTable::XattrSet,
            cap: MAX_SESSION_XATTR_SETS,
        })
    );
}

/// The id-name map refuses a new key past its cap (`TableFull`); an
/// existing id is overwritten without counting against the cap.
#[test]
fn b2_id_names_table_full_at_cap() {
    let mut tables = SessionTables::new();
    let big = IdNameList {
        names: (1..=MAX_SESSION_ID_NAMES as i64)
            .map(|id| (id, format!("u{id}")))
            .collect(),
        id0_name: None,
    };
    tables
        .record_id_names(&big, &IdNameList::default())
        .expect("at the cap");
    assert_eq!(tables.uid_name(MAX_SESSION_ID_NAMES as i64), Some("u50000"));
    let one_more = IdNameList {
        names: vec![(999_999, "one-more".to_string())],
        id0_name: None,
    };
    assert_eq!(
        tables.record_id_names(&one_more, &IdNameList::default()),
        Err(SessionTableError::TableFull {
            table: SessionTable::IdNames,
            cap: MAX_SESSION_ID_NAMES,
        })
    );
    // re-recording an existing id is an overwrite, not a new key
    let again = IdNameList {
        names: vec![(1, "renamed".to_string())],
        id0_name: None,
    };
    tables
        .record_id_names(&again, &IdNameList::default())
        .expect("overwrite under the cap");
    assert_eq!(tables.uid_name(1), Some("renamed"));
}

// ---------------------------------------------------------------------------
// B3.1: tree list reception
// ---------------------------------------------------------------------------

mod b3_1 {
    use super::*;
    use crate::aerorsync::events::CollectingSink;
    use crate::aerorsync::mock::{MockRemoteShellTransport, MockTransportConfig};
    use crate::aerorsync::native_driver::AerorsyncDriver;
    use crate::aerorsync::real_wire::{
        encode_ndx, encode_server_preamble, MuxHeader, MuxTag, ServerPreamble, XattrDatum,
    };
    use crate::aerorsync::remote_command::RemoteCommandSpec;
    use crate::aerorsync::transport::CancelHandle;
    use crate::aerorsync::tree_driver::{
        classify_tree_ndx, DirSegment, TreeListLimits, TreeListState, TreeNdx,
        DEFAULT_MAX_TREE_ENTRIES,
    };
    use crate::aerorsync::types::{AerorsyncErrorKind, SessionRole};

    pub(super) fn mux_frame(payload: &[u8]) -> Vec<u8> {
        let header = MuxHeader {
            tag: MuxTag::Data,
            length: payload.len() as u32,
        };
        let mut out = Vec::with_capacity(4 + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(payload);
        out
    }

    pub(super) fn sample_entry(path: &str) -> FileListEntry {
        const XMIT_SAME_UID: u32 = 0x0008;
        const XMIT_SAME_GID: u32 = 0x0010;
        const XMIT_LONG_NAME: u32 = 0x0040;
        const XMIT_SAME_TIME: u32 = 0x0080;
        FileListEntry {
            flags: XMIT_LONG_NAME | XMIT_SAME_UID | XMIT_SAME_GID | XMIT_SAME_TIME,
            path: path.as_bytes().to_vec(),
            size: 1,
            mtime: 0,
            mtime_nsec: None,
            mode: FILE_MODE,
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

    /// A driver on a mock whose inbound is the capture's own server
    /// preamble followed by the sender's app stream, re-muxed into
    /// `MSG_DATA` frames of `chunk` bytes (arbitrary boundaries, as on a
    /// real socket).
    pub(super) async fn driver_for_capture(
        run: &str,
        chunk: usize,
    ) -> AerorsyncDriver<MockRemoteShellTransport> {
        let app = sender_app_stream(run);
        let (compat, _) = server_compat(run);
        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: compat as i32,
            checksum_algos: "xxh128".to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0,
            consumed: 0,
        });
        for piece in app.chunks(chunk) {
            inbound.extend_from_slice(&mux_frame(piece));
        }
        let cfg = MockTransportConfig::healthy_download().with_raw_inbound(inbound);
        let mut d = AerorsyncDriver::new(MockRemoteShellTransport::new(cfg), CancelHandle::inert());
        d.session_role = Some(SessionRole::Receiver);
        let (opts, _) = options_from_capture(run);
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_download("/remote/target"))
            .await
            .unwrap();
        d.perform_preamble_exchange(31, "xxh128", "none")
            .await
            .unwrap();
        // align the file-list checksum flag with what the capture's argv carried
        d.file_list_checksum_enabled = opts.always_checksum;
        d
    }

    /// A driver on a hand-built inbound stream (`preamble + frames`).
    pub(super) async fn hand_driver(
        frames: Vec<u8>,
        compat_flags: i32,
        preserve_xattrs: bool,
    ) -> AerorsyncDriver<MockRemoteShellTransport> {
        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags,
            checksum_algos: "xxh128".to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0,
            consumed: 0,
        });
        inbound.extend_from_slice(&frames);
        let cfg = MockTransportConfig::healthy_download().with_raw_inbound(inbound);
        let mut d = AerorsyncDriver::new(MockRemoteShellTransport::new(cfg), CancelHandle::inert());
        d.session_role = Some(SessionRole::Receiver);
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_download("/remote/target"))
            .await
            .unwrap();
        d.perform_preamble_exchange(31, "xxh128", "none")
            .await
            .unwrap();
        d.file_list_checksum_enabled = false;
        d.effective_metadata.preserve_xattrs = preserve_xattrs;
        d
    }

    /// Read the next ndx from the state's buffered bytes, pulling frames
    /// only when the buffer runs dry. This is the B3.2 loop's read step.
    pub(super) async fn read_next_ndx(
        d: &mut AerorsyncDriver<MockRemoteShellTransport>,
        state: &mut TreeListState,
        sink: &mut CollectingSink,
    ) -> i32 {
        loop {
            if !state.buffered.is_empty() {
                match decode_ndx(&state.buffered, &mut d.inbound_ndx_state) {
                    Ok((n, consumed)) => {
                        state.buffered.drain(..consumed);
                        return n;
                    }
                    Err(RealWireError::NdxTruncated { .. }) => {}
                    Err(e) => panic!("ndx decode: {e}"),
                }
            }
            let payload = d.next_data_frame(sink).await.expect("a data frame");
            state.buffered.extend_from_slice(&payload);
        }
    }

    /// The test-side B3.2 loop: read ndx, decode announced segments, stop
    /// at the first item ndx or at NDX_FLIST_EOF.
    pub(super) async fn drive_segments(
        d: &mut AerorsyncDriver<MockRemoteShellTransport>,
        mut state: TreeListState,
        limits: TreeListLimits,
        sink: &mut CollectingSink,
    ) -> (Vec<DirSegment>, Option<i32>, bool) {
        let mut segments = Vec::new();
        let mut first_item = None;
        let mut saw_eof = false;
        loop {
            let ndx = read_next_ndx(d, &mut state, sink).await;
            match classify_tree_ndx(ndx) {
                TreeNdx::Segment { .. } => {
                    let seg = d
                        .receive_tree_segment(ndx, &mut state, limits, sink)
                        .await
                        .expect("segment decodes");
                    segments.push(seg);
                }
                TreeNdx::Item(n) => {
                    first_item = Some(n);
                    break;
                }
                TreeNdx::FlistEof => {
                    saw_eof = true;
                    break;
                }
                other => panic!("unexpected ndx case {other:?}"),
            }
        }
        (segments, first_item, saw_eof)
    }

    /// 1. p9-dl-inc: every segment of the capture, with ndx_start, dir_ndx,
    /// the A4 gaps, per-segment counts and the resolved wire names, all
    /// from `capture/decode_rsync_wire.py`, not from the code under test.
    #[tokio::test]
    async fn b3_1_p9_dl_inc_list_matches_the_capture() {
        let mut d = driver_for_capture("p9-dl-inc", 7).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits::default();
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the initial list decodes");
        assert_eq!(start.initial.entries.len(), 1);
        assert_eq!(start.initial.ndx_start, 1);
        assert_eq!(start.initial.dir_ndx, None);
        let (extra, first_item, saw_eof) =
            drive_segments(&mut d, start.state, limits, &mut sink).await;
        let mut segments = vec![start.initial];
        segments.extend(extra);
        let starts: Vec<i32> = segments.iter().map(|s| s.ndx_start).collect();
        assert_eq!(starts, vec![1, 3, 8, 11, 14, 16]);
        let dirs: Vec<Option<i32>> = segments.iter().map(|s| s.dir_ndx).collect();
        assert_eq!(
            dirs,
            vec![None, Some(0), Some(1), Some(2), Some(4), Some(3)]
        );
        let gaps: Vec<i32> = segments.iter().map(|s| s.gap_ndx).collect();
        assert_eq!(
            gaps,
            vec![0, 2, 7, 10, 13, 15],
            "A4: ndx_start - 1 is the numbering gap"
        );
        let counts: Vec<usize> = segments.iter().map(|s| s.entries.len()).collect();
        assert_eq!(counts, vec![1, 4, 2, 2, 1, 0]);
        // entries are stored in SORTED order (NAS 3282, Q-a): ndx stays
        // contiguous inside each segment, now as the sorted ndx
        for seg in &segments {
            for (i, e) in seg.entries.iter().enumerate() {
                assert_eq!(e.ndx, seg.ndx_start + i as i32);
            }
        }
        let names: Vec<&[u8]> = segments
            .iter()
            .flat_map(|s| s.entries.iter().map(|e| e.entry.path.as_slice()))
            .collect();
        // sorted order per segment (was wire order before NAS 3282):
        // non-directories first, then directories, names byte for byte
        assert_eq!(
            names,
            vec![
                &b"r"[..],
                b"r/top.txt",
                b"r/d1",
                b"r/d2",
                b"r/d3",
                b"r/d1/f1",
                b"r/d1/f2",
                b"r/d2/f3",
                b"r/d2/sub",
                b"r/d2/sub/f4",
            ]
        );
        // the wire positions survive the sort: the capture's wire order of
        // segment dir_ndx=0 is top.txt, d1, d3, d2 (d3 before d2)
        let seg0 = &segments[1];
        let by_name = |n: &str| {
            seg0.entries
                .iter()
                .find(|e| e.entry.path == n.as_bytes())
                .unwrap()
        };
        assert_eq!(by_name("r/top.txt").wire_pos, 0);
        assert_eq!(by_name("r/d1").wire_pos, 1);
        assert_eq!(by_name("r/d3").wire_pos, 2);
        assert_eq!(by_name("r/d2").wire_pos, 3);
        // sorted ndx (old wire ndx in parentheses): d2 5 (6), d3 6 (5)
        assert_eq!(by_name("r/d2").ndx, 5);
        assert_eq!(by_name("r/d3").ndx, 6);
        // Q-a witness: r/d2/f3 must come out 11 (wire ndx 12)
        let seg2 = &segments[3];
        let f3 = seg2
            .entries
            .iter()
            .find(|e| e.entry.path == b"r/d2/f3")
            .unwrap();
        assert_eq!(f3.ndx, 11);
        assert_eq!(f3.wire_pos, 1);
        assert!(saw_eof, "p9-dl-inc ends the list with NDX_FLIST_EOF");
        assert_eq!(first_item, None);
    }

    /// 2. p9-dl-noinc: one list starting at ndx 0, then the uid/gid id
    /// lists with the CF_ID0_NAMES name of id 0.
    #[tokio::test]
    async fn b3_1_p9_dl_noinc_single_list_and_id_lists() {
        let mut d = driver_for_capture("p9-dl-noinc", 5).await;
        let mut sink = CollectingSink::default();
        let start = d
            .receive_initial_tree_list(TreeListLimits::default(), &mut sink)
            .await
            .expect("the single list decodes");
        assert_eq!(start.initial.ndx_start, 0);
        assert_eq!(start.initial.entries.len(), 10);
        assert_eq!(start.uid_names.id0_name.as_deref(), Some("root"));
        assert_eq!(start.gid_names.id0_name.as_deref(), Some("root"));
        let (extra, first_item, saw_eof) =
            drive_segments(&mut d, start.state, TreeListLimits::default(), &mut sink).await;
        assert!(
            extra.is_empty(),
            "no segment follows a non-incremental list"
        );
        assert!(
            first_item.is_some(),
            "the first item ndx follows the id lists"
        );
        assert!(!saw_eof);
    }

    /// 3. p8-dl: 50.000 entries (2.546.687 bytes) in ONE segment, received
    /// without any whole-list byte ceiling.
    #[tokio::test]
    async fn b3_1_p8_dl_fifty_thousand_entries_one_segment() {
        let mut d = driver_for_capture("p8-dl", 65_536).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits::default();
        let gate: usize = 50_001;
        assert!(
            DEFAULT_MAX_TREE_ENTRIES > gate,
            "the default ceiling must stay above the p8-dl gate ({gate} entries)"
        );
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the initial list decodes");
        assert_eq!(start.initial.entries.len(), 1);
        let (extra, _, _) = drive_segments(&mut d, start.state, limits, &mut sink).await;
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].entries.len(), 50_000);
        assert_eq!(extra[0].ndx_start, 3);
        assert_eq!(extra[0].dir_ndx, Some(0));
    }

    /// 4. p9big-dl-inc: the initial list plus the 18 lookahead segments
    /// arrive before the first item; the loop stops at its ndx.
    #[tokio::test]
    async fn b3_1_p9big_dl_inc_segments_before_the_first_item() {
        let mut d = driver_for_capture("p9big-dl-inc", 4_096).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits {
            max_entries: 100_000,
            ..Default::default()
        };
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the initial list decodes");
        let mut state = start.state;
        let mut dirs: Vec<i32> = Vec::new();
        let mut segments: Vec<DirSegment> = Vec::new();
        let first_item = loop {
            let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
            match classify_tree_ndx(ndx) {
                TreeNdx::Segment { .. } => {
                    let seg = d
                        .receive_tree_segment(ndx, &mut state, limits, &mut sink)
                        .await
                        .expect("a lookahead segment decodes");
                    dirs.push(seg.dir_ndx.expect("announced segment"));
                    segments.push(seg);
                }
                TreeNdx::Item(n) => break Some(n),
                TreeNdx::FlistEof => break None,
                other => panic!("unexpected ndx case {other:?}"),
            }
        };
        // The decoder (decode_rsync_wire.py on b0c0/p9big-dl-inc, NAS
        // 3112/3113): ndx 2 (>= 0) arrives at 0x254c after 18 extra
        // segments (dir_ndx 0..=17); the marker of dir 18 (-119) is at
        // 0x2550, AFTER the first item. So: the initial list plus 18 extra
        // segments is 19 segments, and the first item is 2.
        println!("segment dir_ndx sequence: {dirs:?}");
        assert_eq!(dirs, (0..=17).collect::<Vec<i32>>());
        assert_eq!(
            dirs.len() + 1,
            19,
            "the initial list plus 18 lookahead segments"
        );
        assert_eq!(
            first_item,
            Some(2),
            "the first ndx >= 0 after the lookahead (decoder line 0x254c)"
        );
        // NAS 3113: the first item is exactly the gap of the first extra
        // segment (ndx_start 3, gap 2): the sender uses the gap as the
        // item ndx of the segment's directory.
        assert_eq!(segments[0].ndx_start, 3);
        assert_eq!(first_item, Some(segments[0].gap_ndx));
    }

    /// Fix 1 witness: the same non-incremental list decodes identically
    /// however the stream is chopped into mux frames.
    #[tokio::test]
    async fn b3_1_id_lists_decode_at_every_chunk_boundary() {
        for chunk in [1usize, 2, 3, 5, 7, 13, 64] {
            let mut d = driver_for_capture("p9-dl-noinc", chunk).await;
            let mut sink = CollectingSink::default();
            let start = d
                .receive_initial_tree_list(TreeListLimits::default(), &mut sink)
                .await
                .unwrap_or_else(|e| panic!("chunk {chunk}: {e}"));
            assert_eq!(start.initial.entries.len(), 10, "chunk {chunk}");
            assert_eq!(
                start.uid_names.id0_name.as_deref(),
                Some("root"),
                "chunk {chunk}"
            );
            assert_eq!(
                start.gid_names.id0_name.as_deref(),
                Some("root"),
                "chunk {chunk}"
            );
        }
    }

    /// 5a. The session entry ceiling is a typed, final error (InvalidFrame,
    /// never a retry): p8-dl carries 50,001 entries (a small initial list
    /// and one 50,000-entry segment), the test sets `max_entries` to 1,000,
    /// and the big segment trips that ceiling.
    #[tokio::test]
    async fn b3_1_max_entries_trips_as_a_typed_error() {
        let mut d = driver_for_capture("p8-dl", 65_536).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits {
            max_entries: 1_000,
            ..Default::default()
        };
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the small initial list is under the ceiling");
        let mut state = start.state;
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        assert!(matches!(classify_tree_ndx(ndx), TreeNdx::Segment { .. }));
        let err = d
            .receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect_err("the 50,000-entry segment exceeds the explicit 1,000 ceiling");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(
            err.detail.contains("session limit exceeded: 1000"),
            "unexpected detail: {}",
            err.detail
        );
    }

    /// 5b. A single entry above max_entry_bytes fails in the decoder.
    #[tokio::test]
    async fn b3_1_entry_over_max_entry_bytes_fails_in_the_decoder() {
        let mut d = driver_for_capture("p9-dl-inc", 7).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits {
            max_entry_bytes: 8,
            ..Default::default()
        };
        let err = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect_err("the first capture entry is far above 8 bytes");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(
            err.detail.contains("cannot fit the per-entry limit 8"),
            "unexpected detail: {}",
            err.detail
        );
    }

    /// 5c. An ACL/xattr back-reference past the table end, arriving in a
    /// segment AFTER the first, fails with ReferenceOutOfRange: the session
    /// tables really live across segments.
    #[tokio::test]
    async fn b3_1_reference_out_of_range_in_a_later_segment() {
        let (mut o, _) = options_from_capture("p9-dl-inc");
        o.preserve_xattrs = true;
        let mut e1 = sample_entry("a");
        e1.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair {
            name: "user.a".to_string(),
            datum: XattrDatum::Inline(b"v".to_vec()),
        }]));
        let mut e2 = sample_entry("b");
        e2.xattrs = Some(XattrWireEntry::Reference(9));
        let mut codec = FileListCodecState::new();
        let mut payload = encode_file_list_entry(&e1, &o, &mut codec);
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        payload.extend_from_slice(&encode_ndx(NDX_FLIST_OFFSET, &mut NdxState::new()));
        payload.extend_from_slice(&encode_file_list_entry(&e2, &o, &mut codec));
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        let mut d = hand_driver(mux_frame(&payload), 0x80 | 1, true).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits::default();
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the first segment decodes and interns xattr set 0");
        assert_eq!(start.initial.entries.len(), 1);
        let mut state = start.state;
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        assert!(matches!(classify_tree_ndx(ndx), TreeNdx::Segment { .. }));
        let err = d
            .receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect_err("reference 9 is past the one-element xattr table");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(
            err.detail.contains("out of range"),
            "unexpected detail: {}",
            err.detail
        );
    }

    /// 6. Neutralita': the single-file frozen path is untouched: the same
    /// capture the B1 oracles pin still decodes to the same entries
    /// through the tree receiver, byte-identical names included (in the
    /// sorted order of NAS 3282 since then; the wire order is on
    /// `wire_pos`).
    #[tokio::test]
    async fn b3_1_single_file_capture_still_decodes_through_the_tree_path() {
        let mut d = driver_for_capture("p9-dl-noinc", 3).await;
        let mut sink = CollectingSink::default();
        let start = d
            .receive_initial_tree_list(TreeListLimits::default(), &mut sink)
            .await
            .expect("decodes");
        let app = sender_app_stream("p9-dl-noinc");
        let (opts, _) = options_from_capture("p9-dl-noinc");
        let reference = decode_list(&app, 0, &opts, &mut FileListCodecState::new());
        let got: Vec<&[u8]> = start
            .initial
            .entries
            .iter()
            .map(|e| e.entry.path.as_slice())
            .collect();
        // sorted order (was the wire order r, top.txt, d1, d3, d2, f1, f2,
        // sub, f3, f4 before NAS 3282): non-dirs first, then dirs, by name
        let want: Vec<&[u8]> = vec![
            &b"r"[..],
            b"r/top.txt",
            b"r/d1",
            b"r/d1/f1",
            b"r/d1/f2",
            b"r/d2",
            b"r/d2/f3",
            b"r/d2/sub",
            b"r/d2/sub/f4",
            b"r/d3",
        ];
        assert_eq!(got, want);
        assert_eq!(start.initial.entries.len(), reference.entries.len());
        // every entry still decodes byte-identical, only the storage order
        // changed: the wire positions reproduce the reference wire order
        let mut wire_pos: Vec<usize> = start.initial.entries.iter().map(|e| e.wire_pos).collect();
        wire_pos.sort_unstable();
        assert_eq!(wire_pos, (0..reference.entries.len()).collect::<Vec<_>>());
    }
}

// ---------------------------------------------------------------------------
// B3.1 (step 4): session-wide references and the session entry ceiling
// ---------------------------------------------------------------------------

mod b3_1_coverage {
    use super::b3_1::{hand_driver, mux_frame, read_next_ndx, sample_entry};
    use super::*;
    use crate::aerorsync::events::CollectingSink;
    use crate::aerorsync::real_wire::{encode_ndx, XattrDatum};
    use crate::aerorsync::tree_driver::TreeListLimits;
    use crate::aerorsync::types::AerorsyncErrorKind;

    /// A back-reference in a LATER segment resolves against the one
    /// session table: Reference(0) in the second segment must decode Ok
    /// with the exact value interned by the first segment. Red with a
    /// per-segment SessionTables (B3M03).
    #[tokio::test]
    async fn b3_1_reference_resolves_across_segments() {
        let (mut o, _) = options_from_capture("p9-dl-inc");
        o.preserve_xattrs = true;
        let mut e1 = sample_entry("a");
        e1.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair {
            name: "user.a".to_string(),
            datum: XattrDatum::Inline(b"v".to_vec()),
        }]));
        let mut e2 = sample_entry("b");
        e2.xattrs = Some(XattrWireEntry::Reference(0));
        let mut codec = FileListCodecState::new();
        let mut payload = encode_file_list_entry(&e1, &o, &mut codec);
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        payload.extend_from_slice(&encode_ndx(NDX_FLIST_OFFSET, &mut NdxState::new()));
        payload.extend_from_slice(&encode_file_list_entry(&e2, &o, &mut codec));
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        let mut d = hand_driver(mux_frame(&payload), 0x80 | 1, true).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits::default();
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the first segment decodes");
        assert_eq!(start.initial.entries.len(), 1);
        let mut state = start.state;
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        let seg = d
            .receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect("Reference(0) resolves from the session table, not a per-segment one");
        assert_eq!(seg.entries.len(), 1);
        let resolved = seg.entries[0]
            .resolved
            .xattrs
            .as_ref()
            .expect("resolved xattrs");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "user.a");
        assert_eq!(resolved[0].datum, XattrDatum::Inline(b"v".to_vec()));
    }

    /// The session entry ceiling counts ACROSS segments: with
    /// max_entries = 3 and two entries per segment, each segment stays
    /// under the decoder's own ceiling (2 <= 3) and only the session
    /// total (4 > 3) trips. Red with the session check removed (B3M07).
    /// The capture-based 5a does not cover this: at max_entries = 1_000
    /// the segment decoder's own FileListTooManyEntries fires first.
    #[tokio::test]
    async fn b3_1_session_ceiling_counts_across_segments() {
        let (o, _) = options_from_capture("p9-dl-inc");
        let mut codec = FileListCodecState::new();
        let mut payload = Vec::new();
        for name in ["a", "b"] {
            payload.extend_from_slice(&encode_file_list_entry(&sample_entry(name), &o, &mut codec));
        }
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        payload.extend_from_slice(&encode_ndx(NDX_FLIST_OFFSET, &mut NdxState::new()));
        for name in ["c", "d"] {
            payload.extend_from_slice(&encode_file_list_entry(&sample_entry(name), &o, &mut codec));
        }
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        let mut d = hand_driver(mux_frame(&payload), 0x80 | 1, false).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits {
            max_entries: 3,
            ..Default::default()
        };
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the first segment (2 entries) is under the ceiling");
        assert_eq!(start.initial.entries.len(), 2);
        let mut state = start.state;
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        let err = d
            .receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect_err("the session total 4 exceeds the ceiling 3");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(
            err.detail.contains("session limit exceeded: 3"),
            "unexpected detail: {}",
            err.detail
        );
    }

    /// A noinc stream: an initial list of one file, then a uid list of
    /// `records` records (ids 1..=records, or id 1000 in every record when
    /// `repeated`) and an empty gid list, re-muxed in frames of `chunk`
    /// bytes, so records are cut by frame ends.
    fn uid_list_stream(records: usize, repeated: bool, chunk: usize) -> Vec<u8> {
        let (o, _) = options_from_capture("p9-dl-noinc");
        let mut codec = FileListCodecState::new();
        let mut payload = encode_file_list_entry(&sample_entry("a"), &o, &mut codec);
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        let names = (1..=records as i64)
            .map(|i| (if repeated { 1000 } else { i }, "u".to_string()))
            .collect();
        let uids = IdNameList {
            names,
            id0_name: None,
        };
        payload.extend_from_slice(&encode_id_list(&uids, false).expect("uid list encodes"));
        payload.extend_from_slice(
            &encode_id_list(&IdNameList::default(), false).expect("gid list encodes"),
        );
        payload.chunks(chunk).flat_map(mux_frame).collect()
    }

    /// CodeRabbit on #1648 (review 6422015136): the trailing uid and gid
    /// lists were decoded again from their first byte at every frame, and
    /// the name cap ran only once both were whole. Each record is now
    /// consumed once, and the record budget (the session name cap,
    /// `MAX_SESSION_ID_NAMES`) is enforced before the list grows, every
    /// wire record counting, a repeated id included. A list at the budget,
    /// cut into 4093-byte frames, decodes with each record decoded exactly
    /// once.
    #[tokio::test]
    async fn a_fragmented_id_list_at_the_budget_decodes_each_record_once() {
        use crate::aerorsync::real_wire::take_id_records_decoded;
        use crate::aerorsync::session_state::MAX_SESSION_ID_NAMES;
        for repeated in [false, true] {
            let stream = uid_list_stream(MAX_SESSION_ID_NAMES, repeated, 4093);
            let mut d = hand_driver(stream, 0x80, false).await;
            let mut sink = CollectingSink::default();
            take_id_records_decoded();
            let start = d
                .receive_initial_tree_list(TreeListLimits::default(), &mut sink)
                .await
                .unwrap_or_else(|e| panic!("repeated={repeated}: the list at the budget: {e}"));
            assert_eq!(
                take_id_records_decoded(),
                MAX_SESSION_ID_NAMES as u64,
                "repeated={repeated}: every record decoded once, never again at a later frame"
            );
            assert_eq!(start.uid_names.names.len(), MAX_SESSION_ID_NAMES);
            let expected_name = if repeated {
                1000
            } else {
                MAX_SESSION_ID_NAMES as i64
            };
            assert_eq!(start.state.tables.uid_name(expected_name), Some("u"));
        }
    }

    /// The other side of the budget: one record more is refused as a
    /// typed, final InvalidFrame before that record's name is read, with
    /// distinct ids (where the session name cap used to fire only after
    /// the whole list) and with one id repeated (which the name cap never
    /// counted).
    #[tokio::test]
    async fn a_fragmented_id_list_over_the_budget_is_refused_before_it_grows() {
        use crate::aerorsync::real_wire::take_id_records_decoded;
        use crate::aerorsync::session_state::MAX_SESSION_ID_NAMES;
        for repeated in [false, true] {
            let stream = uid_list_stream(MAX_SESSION_ID_NAMES + 1, repeated, 4093);
            let mut d = hand_driver(stream, 0x80, false).await;
            let mut sink = CollectingSink::default();
            take_id_records_decoded();
            let err = d
                .receive_initial_tree_list(TreeListLimits::default(), &mut sink)
                .await
                .err()
                .unwrap_or_else(|| panic!("repeated={repeated}: one record over the budget"));
            assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
            assert!(
                err.detail
                    .contains(&format!("more than {MAX_SESSION_ID_NAMES} records")),
                "repeated={repeated}: unexpected detail: {}",
                err.detail
            );
            assert_eq!(
                take_id_records_decoded(),
                MAX_SESSION_ID_NAMES as u64,
                "repeated={repeated}: the record past the budget is not decoded"
            );
        }
    }

    /// An inc-recursion stream: an initial list of one directory `d`, then
    /// one empty segment per `dir_ndx` in `dirs`, each marker followed by
    /// its terminator only.
    fn empty_segments_stream(dirs: &[i32]) -> Vec<u8> {
        let (o, _) = options_from_capture("p9-dl-inc");
        let mut codec = FileListCodecState::new();
        let mut dir = sample_entry("d");
        dir.mode = DIR_MODE;
        let mut payload = encode_file_list_entry(&dir, &o, &mut codec);
        payload.extend_from_slice(&encode_file_list_terminator(&o));
        let mut ns = NdxState::new();
        for &dir_ndx in dirs {
            payload.extend_from_slice(&encode_ndx(NDX_FLIST_OFFSET - dir_ndx, &mut ns));
            payload.extend_from_slice(&encode_file_list_terminator(&o));
        }
        payload
    }

    /// CodeRabbit on #1648 (review 6422015136): an empty segment carries
    /// no entry, so the entry ceiling never saw a flood of empty segment
    /// markers and every one was retained. The session counts segments:
    /// with `max_segments` 4, four empty segments decode and the fifth is
    /// a typed, final InvalidFrame.
    #[tokio::test]
    async fn empty_segments_past_the_segment_ceiling_are_refused() {
        let dirs: Vec<i32> = (0..5).collect();
        let mut d = hand_driver(mux_frame(&empty_segments_stream(&dirs)), 0x80 | 1, false).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits {
            max_segments: 4,
            ..Default::default()
        };
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the initial list decodes");
        let mut state = start.state;
        for k in 0..4 {
            let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
            let seg = d
                .receive_tree_segment(ndx, &mut state, limits, &mut sink)
                .await
                .unwrap_or_else(|e| panic!("empty segment {k} is within the ceiling: {e}"));
            assert!(seg.entries.is_empty());
        }
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        let err = d
            .receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect_err("the fifth segment exceeds the ceiling of 4");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(
            err.detail.contains("segment limit exceeded: 4"),
            "unexpected detail: {}",
            err.detail
        );
    }

    /// The other half of the ceiling: a real empty directory is one empty
    /// segment, and it decodes within the ceiling (here exactly at it).
    #[tokio::test]
    async fn an_empty_directory_segment_within_the_ceiling_decodes() {
        let mut d = hand_driver(mux_frame(&empty_segments_stream(&[0])), 0x80 | 1, false).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits {
            max_segments: 1,
            ..Default::default()
        };
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the initial list decodes");
        let mut state = start.state;
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        let seg = d
            .receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect("one empty directory is within a ceiling of one segment");
        assert_eq!(seg.dir_ndx, Some(0));
        assert!(seg.entries.is_empty());
    }

    /// The sender lists each directory once: a second marker for the same
    /// `dir_ndx` is refused, however high the ceiling.
    #[tokio::test]
    async fn a_directory_segment_announced_twice_is_refused() {
        let mut d = hand_driver(mux_frame(&empty_segments_stream(&[0, 0])), 0x80 | 1, false).await;
        let mut sink = CollectingSink::default();
        let limits = TreeListLimits::default();
        let start = d
            .receive_initial_tree_list(limits, &mut sink)
            .await
            .expect("the initial list decodes");
        let mut state = start.state;
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        d.receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect("the first segment for directory 0 decodes");
        let ndx = read_next_ndx(&mut d, &mut state, &mut sink).await;
        let err = d
            .receive_tree_segment(ndx, &mut state, limits, &mut sink)
            .await
            .expect_err("a second segment for directory 0");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(
            err.detail.contains("directory 0 announced twice"),
            "unexpected detail: {}",
            err.detail
        );
    }
}

// ---------------------------------------------------------------------------
// B3.2 reactive replay (NAS 3179 verdict): the mock releases the capture's
// sender events only when the generator's own outbound earns them.
// ---------------------------------------------------------------------------

mod b3_2_reactive {
    use super::*;
    use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
    use crate::aerorsync::events::CollectingSink;
    use crate::aerorsync::native_driver::AerorsyncDriver;
    use crate::aerorsync::real_wire::{
        decode_item_flags, decode_sum_head, encode_server_preamble, MuxDemuxer, MuxHeader, MuxTag,
        ServerPreamble, NDX_DEL_STATS, NDX_DONE,
    };
    use crate::aerorsync::remote_command::RemoteCommandSpec;
    use crate::aerorsync::transport::CommandOutcome;
    use crate::aerorsync::transport::{
        BidirectionalByteStream, CancelHandle, RawByteStream, RawRemoteShellTransport,
        RemoteCommandOutput, RemoteExecRequest, RemoteShellTransport, TransportProbe,
    };
    use crate::aerorsync::tree_driver::{TreeDownloadOptions, DEFAULT_MAX_TREE_ENTRIES};
    use crate::aerorsync::types::AerorsyncError;
    use async_trait::async_trait;
    use std::collections::{HashSet, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const CF_INC_RECURSE: i64 = 1;
    const CF_ID0_NAMES: i64 = 256;

    /// NAS 3201 point 1: the delta grammar follows the negotiated
    /// compression on both branches (raw int32 LE without `-z`, the shared
    /// single-file decoder with `-z`).
    #[test]
    fn tree_delta_grammar_follows_negotiated_compression() {
        use crate::aerorsync::native_driver::LiteralCompression;
        use crate::aerorsync::tree_driver::{tree_delta_grammar, TreeDeltaGrammar};
        assert_eq!(
            tree_delta_grammar(&LiteralCompression::None),
            TreeDeltaGrammar::Raw
        );
        assert_eq!(
            tree_delta_grammar(&LiteralCompression::Zstd),
            TreeDeltaGrammar::Compressed
        );
        assert_eq!(
            tree_delta_grammar(&LiteralCompression::Deflate),
            TreeDeltaGrammar::Compressed
        );
        // A compressor this client cannot decode still makes the stock
        // sender use the compressed grammar (`token.c` `send_token`):
        // parsing it as raw int32 tokens would misread every record.
        assert_eq!(
            tree_delta_grammar(&LiteralCompression::Unsupported("lz4".to_string())),
            TreeDeltaGrammar::Compressed
        );
    }
    /// Stall timeout of the reactive mock: when the generator waits for an
    /// event the capture cannot release, the read fails with this error
    /// instead of hanging the test.
    const STALL: Duration = Duration::from_secs(10);

    #[derive(Debug)]
    enum ReplayEvent {
        /// Initial list (+ id lists when non-incremental): released eagerly.
        List(Vec<u8>),
        /// NDX_FLIST_EOF / NDX_DEL_STATS list-stream markers: eager.
        Marker(Vec<u8>),
        /// One announced file-list segment: released when the driver has
        /// sent at least as many NDX_DONE as echoes precede it in the
        /// capture's sender stream (the lookahead model, NAS 3282 Q2).
        Segment(Vec<u8>),
        /// The sender's answer to the generator's request for ndx: released
        /// only after our outbound carries that request.
        ItemAnswer(i32, Vec<u8>),
        /// An out-of-band frame (e.g. MSG_NO_SEND) sent as the answer to the
        /// request for ndx: waits like ItemAnswer, but goes out raw (no
        /// MSG_DATA header) like Oob.
        OobAnswer(i32, Vec<u8>),
        /// One NDX_DONE echo: released after the k-th NDX_DONE we sent, never
        /// at the capture's offset (NAS 3282).
        Echo(Vec<u8>),
        /// SummaryFrame: released after our S dir dones + 4 pre-stats markers.
        Stats(Vec<u8>),
        /// Final NDX_DONE: released after our ACK (the 5th phase marker).
        FinalDone(Vec<u8>),
        /// One raw out-of-band mux frame (e.g. MSG_NO_SEND), released
        /// eagerly in event order, for hand-built fixtures.
        Oob(Vec<u8>),
        /// A change to the local tree, run once our outbound carries the
        /// request for ndx and before the next event: what another local
        /// process does while the receiver waits for the sender.
        Act(i32, LocalAct),
        /// The sender's answer to the redo of ndx: released only after our
        /// outbound carries the second request for it.
        RedoAnswer(i32, Vec<u8>),
        /// A change to the local tree run once our outbound carries the
        /// second request for ndx (its redo).
        RedoAct(i32, LocalAct),
    }

    /// The client's (generator's) app stream from `capture_in.bin`.
    fn generator_app_stream(run: &str) -> Vec<u8> {
        let raw = capture_bytes(run, "capture_in.bin");
        let (compat, _) = server_compat(run);
        let negotiated = compat & CF_VARINT_FLIST_FLAGS != 0;
        let command = String::from_utf8(capture_bytes(run, "remote_command.txt")).unwrap();
        let compress = command
            .split_whitespace()
            .find(|a| a.starts_with('-') && !a.starts_with("--"))
            .is_some_and(|b| b.split('.').next().unwrap_or("").contains('z'));
        let mut at = 4usize;
        if negotiated {
            for _ in 0..if compress { 2 } else { 1 } {
                at += 1 + raw[at] as usize;
            }
        }
        reassemble_msg_data(&raw[at..])
            .expect("generator stream demultiplexes")
            .app_stream
    }

    /// Parse the generator's requests: ordered ndx list + sum_head count per
    /// data request + total NDX_DONE count.
    fn parse_generator_requests(
        gen_app: &[u8],
    ) -> (Vec<i32>, Vec<i32>, std::collections::HashMap<i32, i32>) {
        let mut pos = 0usize;
        let mut state = NdxState::default();
        let mut requests = Vec::new();
        let mut dones = Vec::new();
        let mut counts = std::collections::HashMap::new();
        while pos < gen_app.len() {
            let (ndx, c) = decode_ndx(&gen_app[pos..], &mut state).expect("gen ndx");
            pos += c;
            if ndx == NDX_DONE {
                dones.push(ndx);
                continue;
            }
            let (iflags, c2) = decode_item_flags(&gen_app[pos..]).expect("gen iflags");
            pos += c2;
            if iflags & 0x0100 != 0 {
                // ITEM_REPORT_XATTR: the generator's request section is a
                // run of skip varints closed by varint 0 (p10-dl), before
                // any sum_head.
                loop {
                    let (skip, c3) = decode_varint(&gen_app[pos..]).expect("gen xattr skip");
                    pos += c3;
                    if skip == 0 {
                        break;
                    }
                }
            }
            if iflags & 0x8000 != 0 {
                let (head, c3) = decode_sum_head(&gen_app[pos..]).expect("gen sum_head");
                pos += c3 + (head.count as usize) * (4 + head.checksum_length as usize);
                counts.insert(ndx, head.count);
            }
            requests.push(ndx);
        }
        (requests, dones, counts)
    }

    /// The client's filter list leads the generator's app stream (one int32
    /// length per rule, closed by a zero length); the request stream starts
    /// right after it. A stream that does not start with a well-formed list
    /// has none: nothing is skipped, so a missing list shows as a filter
    /// list that differs from the capture's, not as a panic here.
    fn skip_client_filter_list(app: &[u8]) -> &[u8] {
        let mut pos = 0usize;
        loop {
            let Some(head) = app.get(pos..pos + 4) else {
                return app;
            };
            let len = i32::from_le_bytes(head.try_into().unwrap());
            pos += 4;
            if len == 0 {
                return &app[pos..];
            }
            match usize::try_from(len).ok().and_then(|n| pos.checked_add(n)) {
                Some(next) if next <= app.len() => pos = next,
                _ => return app,
            }
        }
    }

    /// One request of a generator stream: ndx, iflags, and the sum_head
    /// count when ITEM_TRANSFER is set.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct GenRequest {
        ndx: i32,
        iflags: u16,
        sum_count: Option<i32>,
        /// The sum_head's s2length (strong-sum bytes per block).
        s2length: Option<i32>,
    }

    /// One event of our own outbound app stream.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OutEvent {
        Req(GenRequest),
        Done,
    }

    /// Parse a request stream (the capture's generator stream after the
    /// filter list, or our own outbound app stream) into ordered events.
    /// A truncated tail (mid-write capture of our outbound) just stops.
    fn parse_events_seq(app: &[u8]) -> Vec<OutEvent> {
        let mut events = Vec::new();
        let mut pos = 0usize;
        let mut state = NdxState::default();
        while pos < app.len() {
            let Ok((ndx, c)) = decode_ndx(&app[pos..], &mut state) else {
                break;
            };
            pos += c;
            if ndx == NDX_DONE {
                events.push(OutEvent::Done);
                continue;
            }
            let Ok((iflags, c2)) = decode_item_flags(&app[pos..]) else {
                break;
            };
            pos += c2;
            if iflags & 0x0100 != 0 {
                while let Ok((skip, c3)) = decode_varint(&app[pos..]) {
                    pos += c3;
                    if skip == 0 {
                        break;
                    }
                }
            }
            let mut sum_count = None;
            let mut s2length = None;
            if iflags & 0x8000 != 0 {
                match decode_sum_head(&app[pos..]) {
                    Ok((head, c3)) => {
                        pos += c3 + (head.count as usize) * (4 + head.checksum_length as usize);
                        sum_count = Some(head.count);
                        s2length = Some(head.checksum_length);
                    }
                    Err(_) => break,
                }
            }
            events.push(OutEvent::Req(GenRequest {
                ndx,
                iflags,
                sum_count,
                s2length,
            }));
        }
        events
    }

    /// Requests and NDX_DONE count of a request stream, in order.
    fn parse_requests_seq(app: &[u8]) -> (Vec<GenRequest>, usize) {
        let mut reqs = Vec::new();
        let mut dones = 0usize;
        for ev in parse_events_seq(app) {
            match ev {
                OutEvent::Req(r) => reqs.push(r),
                OutEvent::Done => dones += 1,
            }
        }
        (reqs, dones)
    }

    /// Parse our own captured outbound raw stream into ordered events.
    fn parse_outbound_events(raw: &[u8]) -> Vec<OutEvent> {
        if raw.len() <= 4 {
            return Vec::new();
        }
        let Some(at) = app_stream_offset(raw) else {
            return Vec::new();
        };
        // Demux only the complete frames: while the driver is mid-write the
        // outbound ends inside a mux frame, and that partial tail must not
        // hide the requests already sent.
        let mut app = Vec::new();
        for frame in MuxDemuxer::new(&raw[at..]) {
            match frame {
                Ok((header, payload)) => {
                    if header.tag == MuxTag::Data {
                        app.extend_from_slice(payload);
                    }
                }
                Err(_) => break, // truncated trailing frame: ignore it
            }
        }
        // The filter list leads our app stream as it leads the capture's:
        // the requests start after it.
        parse_events_seq(skip_client_filter_list(&app))
    }

    /// The filter list that leads an app stream, its closing zero length
    /// included: what [`skip_client_filter_list`] skips.
    fn client_filter_list(app: &[u8]) -> &[u8] {
        &app[..app.len() - skip_client_filter_list(app).len()]
    }

    /// Our outbound's app stream (the payload of its complete data frames).
    fn outbound_app_stream(raw: &[u8]) -> Vec<u8> {
        let Some(at) = app_stream_offset(raw) else {
            return Vec::new();
        };
        let mut app = Vec::new();
        for frame in MuxDemuxer::new(&raw[at..]).map_while(Result::ok) {
            if frame.0.tag == MuxTag::Data {
                app.extend_from_slice(frame.1);
            }
        }
        app
    }

    /// Split the sender's app stream into replay events, guided by the
    /// generator's request list (an item answer exists only for a request).
    /// Also returns the session's list ranges as (ndx_start, entry count) in
    /// arrival order, for the NDX_DONE placement checks.
    /// The parsed sender stream: replay events, the total echo count, the
    /// list ranges (ndx_start, entry count) and each list's entries in wire
    /// order.
    struct ParsedSender {
        events: Vec<ReplayEvent>,
        echo_total: usize,
        lists: Vec<(i32, usize)>,
        entries: Vec<Vec<FileListEntry>>,
        /// The sender's whole-file checksum trailer of every transferred
        /// file, in answer order: the source's own xxh128, computed by the
        /// real rsync, so an independent reference for what was served.
        trailers: Vec<Vec<u8>>,
        /// No-`-z` captures: the literal bytes of every transferred file
        /// whose delta is literals only (no basis on the receiver), which
        /// is that file's content as the sender read it.
        literal_contents: Vec<Vec<u8>>,
    }

    fn parse_sender_events(run: &str) -> ParsedSender {
        let app = sender_app_stream(run);
        let (compat, _) = server_compat(run);
        let inc = compat & CF_INC_RECURSE != 0;
        let (opts, _) = options_from_capture(run);
        let gen_app = generator_app_stream(run);
        let (gen_requests, _, _) = parse_generator_requests(&gen_app);
        let mut unanswered: Vec<i32> = gen_requests.clone();
        let mut events: Vec<ReplayEvent> = Vec::new();
        let mut trailers: Vec<Vec<u8>> = Vec::new();
        let mut literal_contents: Vec<Vec<u8>> = Vec::new();
        let mut ndx_state = NdxState::default();
        let mut codec = FileListCodecState::new();
        // Initial list (and the id lists of a non-incremental session).
        let mut dec = FileListStreamDecoder::new(opts, codec, DEFAULT_MAX_TREE_ENTRIES);
        dec.feed(&app);
        let mut initial_entries: Vec<FileListEntry> = Vec::new();
        while !dec.is_finished() {
            match dec.next_outcome() {
                Ok(Some(FileListDecodeOutcome::Entry(e))) => initial_entries.push(e),
                Ok(Some(_)) => {}
                Ok(None) => panic!("capture list truncated"),
                Err(e) => panic!("capture list decode: {e}"),
            }
        }
        let ndx_start0 = if inc { 1 } else { 0 };
        let n_entries = initial_entries.len();
        let mut lists: Vec<(i32, usize)> = vec![(ndx_start0, n_entries)];
        let mut all_entries: Vec<Vec<FileListEntry>> = vec![initial_entries];
        let mut next_start = ndx_start0 + n_entries as i32 + 1;
        let consumed = app.len() - dec.buffered();
        let mut list_bytes = app[..consumed].to_vec();
        let mut pos = consumed;
        codec = dec.into_parts().0;
        if !inc {
            // C4: id lists follow a non-incremental list when uid/gid (or
            // ACL) preservation is on and --numeric-ids is off. With
            // CF_ID0_NAMES each list ends with the id-0 name after the
            // terminating zero varint.
            let id0_names = compat & CF_ID0_NAMES != 0;
            let want_uids = opts.preserve_uid || opts.preserve_acls;
            let want_gids = opts.preserve_gid || opts.preserve_acls;
            if want_uids {
                if let Ok((_, c)) = decode_id_list(&app[pos..], id0_names) {
                    list_bytes.extend_from_slice(&app[pos..pos + c]);
                    pos += c;
                }
            }
            if want_gids {
                if let Ok((_, c)) = decode_id_list(&app[pos..], id0_names) {
                    list_bytes.extend_from_slice(&app[pos..pos + c]);
                    pos += c;
                }
            }
        }
        events.push(ReplayEvent::List(list_bytes));

        // Falena's table: a download sender stream carries exactly S+3
        // NDX_DONE echoes (S = extra segments), then the SummaryFrame, then
        // one final NDX_DONE. The trailing echoes and the stats frame's
        // leading 0x00 are byte-identical, so the tail is split by COUNT,
        // never by trying to parse the summary frame mid-run.
        let mut echoes_seen = 0usize;
        let tail = |events: &mut Vec<ReplayEvent>, pos: usize, app: &[u8]| {
            assert!(
                !app.is_empty() && app[app.len() - 1] == 0x00,
                "capture ends with NDX_DONE"
            );
            events.push(ReplayEvent::Stats(app[pos..app.len() - 1].to_vec()));
            events.push(ReplayEvent::FinalDone(app[app.len() - 1..].to_vec()));
        };
        loop {
            if pos >= app.len() {
                break;
            }
            if unanswered.is_empty() && echoes_seen == (lists.len() - 1) + 3 {
                tail(&mut events, pos, &app);
                let echo_total = events
                    .iter()
                    .filter(|e| matches!(e, ReplayEvent::Echo(_)))
                    .count();
                return ParsedSender {
                    events,
                    echo_total,
                    lists,
                    entries: all_entries,
                    trailers,
                    literal_contents,
                };
            }
            let Ok((ndx, c)) = decode_ndx(&app[pos..], &mut ndx_state) else {
                break;
            };
            if ndx == NDX_DONE {
                echoes_seen += 1;
                events.push(ReplayEvent::Echo(app[pos..pos + c].to_vec()));
                pos += c;
                continue;
            }
            if ndx == NDX_FLIST_EOF || ndx == NDX_DEL_STATS {
                events.push(ReplayEvent::Marker(app[pos..pos + c].to_vec()));
                pos += c;
                continue;
            }
            if ndx >= 0 {
                if !unanswered.contains(&ndx) {
                    break; // past the answers: stats + final marker
                }
                unanswered.retain(|x| *x != ndx);
                let (iflags, c2) = decode_item_flags(&app[pos + c..]).expect("answer iflags");
                let mut end = pos + c + c2;
                if iflags & 0x0100 != 0 {
                    // ITEM_REPORT_XATTR: the sender's out-of-band xattr datum
                    // section (skip varints, each with len+datum, closed by
                    // varint 0) sits before any sum_head (p10-dl).
                    loop {
                        let (skip, c3) = decode_varint(&app[end..]).expect("answer oob skip");
                        end += c3;
                        if skip == 0 {
                            break;
                        }
                        let (ln, c4) = decode_varint(&app[end..]).expect("answer oob len");
                        end += c4 + ln as usize;
                    }
                }
                if iflags & 0x8000 != 0 {
                    // the sender echoes its own sum_head before the delta
                    let (_, csh) = decode_sum_head(&app[end..]).expect("answer sum_head");
                    end += csh;
                    if capture_compressed(run) {
                        // A `-z` capture frames the tokens with the compressed
                        // byte-tag grammar; the DEFLATED_DATA payloads stay
                        // opaque here (the driver inflates them), so the whole
                        // delta + checksum is skipped with the shared decoder.
                        let (_, cdel) = decode_delta_stream(&app[end..], 16, None)
                            .expect("answer compressed delta");
                        end += cdel;
                    } else {
                        // no-`-z` captures use int32 LE tokens: 0 end, >0 literal, <0 match
                        let mut literals = Vec::new();
                        let mut literal_only = true;
                        loop {
                            assert!(end + 4 <= app.len(), "raw token truncated");
                            let tag = i32::from_le_bytes(app[end..end + 4].try_into().unwrap());
                            end += 4;
                            if tag == 0 {
                                break;
                            }
                            if tag > 0 {
                                literals.extend_from_slice(&app[end..end + tag as usize]);
                                end += tag as usize;
                            } else {
                                literal_only = false;
                            }
                        }
                        end += 16; // whole-file checksum (xxh128)
                        if literal_only {
                            literal_contents.push(literals);
                        }
                    }
                    trailers.push(app[end - 16..end].to_vec());
                }
                events.push(ReplayEvent::ItemAnswer(ndx, app[pos..end].to_vec()));
                pos = end;
                continue;
            }
            if ndx <= NDX_FLIST_OFFSET {
                // Segment marker: the body runs to the next end-of-list.
                let mut dec = FileListStreamDecoder::new(opts, codec, DEFAULT_MAX_TREE_ENTRIES);
                dec.feed(&app[pos + c..]);
                let mut ok = false;
                let mut seg_entry_list: Vec<FileListEntry> = Vec::new();
                loop {
                    if dec.is_finished() {
                        ok = true;
                        break;
                    }
                    match dec.next_outcome() {
                        Ok(Some(FileListDecodeOutcome::Entry(e))) => seg_entry_list.push(e),
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                if !ok {
                    break;
                }
                let seg_consumed = (app.len() - pos - c) - dec.buffered();
                let end = pos + c + seg_consumed;
                lists.push((next_start, seg_entry_list.len()));
                next_start += seg_entry_list.len() as i32 + 1;
                all_entries.push(seg_entry_list);
                events.push(ReplayEvent::Segment(app[pos..end].to_vec()));
                pos = end;
                codec = dec.into_parts().0;
                continue;
            }
            break;
        }
        // Tail: SummaryFrame + one final NDX_DONE (Falena's table), split by
        // the echo count, not by parsing the frame mid-run.
        tail(&mut events, pos, &app);
        let echo_total = events
            .iter()
            .filter(|e| matches!(e, ReplayEvent::Echo(_)))
            .count();
        ParsedSender {
            events,
            echo_total,
            lists,
            entries: all_entries,
            trailers,
            literal_contents,
        }
    }

    /// Parse our own captured outbound app stream: requested item ndx set and
    /// NDX_DONE count.
    /// Offset where the mux-framed app stream starts in a client-side raw
    /// stream: after the 4-byte protocol version and the client's negotiated
    /// strings (one or two, depending on whether compression was negotiated).
    /// A mux frame header has its tag in the high byte and a length that
    /// fits the buffer, which distinguishes it from a string's bytes.
    fn app_stream_offset(raw: &[u8]) -> Option<usize> {
        let mut at = 4usize;
        while at + 4 <= raw.len() {
            let hdr = u32::from_le_bytes(raw[at..at + 4].try_into().unwrap());
            let len = (hdr & 0x00FF_FFFF) as usize;
            let tag = (hdr >> 24) as u8;
            if tag >= 7 && at + 4 + len <= raw.len() {
                return Some(at);
            }
            at += 1 + raw[at] as usize;
        }
        None
    }

    fn parse_outbound(raw: &[u8], run: &str) -> (HashSet<i32>, i32) {
        let _ = run;
        let mut requested = HashSet::new();
        let mut dones = 0i32;
        for ev in parse_outbound_events(raw) {
            match ev {
                OutEvent::Req(r) => {
                    requested.insert(r.ndx);
                }
                OutEvent::Done => dones += 1,
            }
        }
        (requested, dones)
    }

    type SharedOutbound = Arc<Mutex<Vec<u8>>>;

    struct ReactiveStream {
        rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
        pending: VecDeque<u8>,
        outbound: SharedOutbound,
        closed: SharedClosed,
        end: CommandOutcome,
    }

    /// Whether the driver shut its stream down.
    type SharedClosed = Arc<std::sync::atomic::AtomicBool>;

    #[async_trait]
    impl RawByteStream for ReactiveStream {
        async fn read_bytes(&mut self, max: usize) -> Result<Vec<u8>, AerorsyncError> {
            if self.pending.is_empty() {
                match tokio::time::timeout(STALL, self.rx.recv()).await {
                    Ok(Some(bytes)) => self.pending.extend(bytes),
                    Ok(None) => {
                        return Err(AerorsyncError::transport_clean_eof(
                            "reactive mock feeder finished",
                        ))
                    }
                    Err(_) => {
                        return Err(AerorsyncError::transport(
                            "REACTIVE MOCK STALL: the generator waited for an event the \
                             capture cannot release (no matching request or marker on \
                             the outbound)",
                        ))
                    }
                }
            }
            let take = max.min(self.pending.len());
            Ok(self.pending.drain(..take).collect())
        }
        async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), AerorsyncError> {
            self.outbound
                .lock()
                .map_err(|_| AerorsyncError::transport("outbound mutex poisoned"))?
                .extend_from_slice(bytes);
            Ok(())
        }
        async fn shutdown(&mut self) -> Result<(), AerorsyncError> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn wait_end(
            &mut self,
            _limit: std::time::Duration,
        ) -> Result<CommandOutcome, AerorsyncError> {
            Ok(self.end.clone())
        }
        async fn set_stderr_aside(&mut self) {}
    }

    struct DummyStream;
    #[async_trait]
    impl BidirectionalByteStream for DummyStream {
        async fn write_frame(&mut self, _frame: &[u8]) -> Result<(), AerorsyncError> {
            Err(AerorsyncError::transport("dummy stream: unused"))
        }
        async fn read_frame(&mut self) -> Result<Vec<u8>, AerorsyncError> {
            Err(AerorsyncError::transport("dummy stream: unused"))
        }
        async fn shutdown(&mut self) -> Result<(), AerorsyncError> {
            Ok(())
        }
    }

    struct ReactiveTransport {
        rx: Arc<Mutex<Option<tokio::sync::mpsc::Receiver<Vec<u8>>>>>,
        outbound: SharedOutbound,
        closed: SharedClosed,
        /// How the remote command ends.
        end: CommandOutcome,
    }

    #[async_trait]
    impl RemoteShellTransport for ReactiveTransport {
        type Stream = DummyStream;
        async fn probe(&self) -> Result<TransportProbe, AerorsyncError> {
            Err(AerorsyncError::transport("probe unused in reactive mock"))
        }
        async fn exec(
            &self,
            _request: RemoteExecRequest,
        ) -> Result<RemoteCommandOutput, AerorsyncError> {
            Err(AerorsyncError::transport("exec unused in reactive mock"))
        }
        async fn open_stream(
            &self,
            _request: RemoteExecRequest,
        ) -> Result<Self::Stream, AerorsyncError> {
            Err(AerorsyncError::transport(
                "open_stream unused in reactive mock",
            ))
        }
        async fn cancel(&self) -> Result<(), AerorsyncError> {
            Ok(())
        }
    }

    #[async_trait]
    impl RawRemoteShellTransport for ReactiveTransport {
        type RawStream = ReactiveStream;
        async fn open_raw_stream(
            &self,
            _request: RemoteExecRequest,
        ) -> Result<Self::RawStream, AerorsyncError> {
            let rx = self
                .rx
                .lock()
                .unwrap()
                .take()
                .expect("open_raw_stream called once");
            Ok(ReactiveStream {
                rx,
                pending: VecDeque::new(),
                outbound: self.outbound.clone(),
                closed: self.closed.clone(),
                end: self.end.clone(),
            })
        }
    }

    /// The feeder: releases the preamble, then every event in capture order,
    /// gated on the generator's outbound actions (NAS 3282): the k-th echo
    /// unlocks at our k-th NDX_DONE (never at the capture's offset), and a
    /// segment unlocks when we have sent at least as many NDX_DONE as echoes
    /// precede it in the capture's sender stream (the lookahead model, Q2).
    /// The change a [`ReplayEvent::Act`] makes.
    struct LocalAct(Box<dyn FnOnce() + Send>);

    impl std::fmt::Debug for LocalAct {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("LocalAct")
        }
    }

    async fn run_feeder(
        tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        preamble: Vec<u8>,
        events: Vec<ReplayEvent>,
        echo_total: usize,
        outbound: SharedOutbound,
        run: &'static str,
    ) {
        let _ = tx.send(preamble).await;
        // echoes preceding each event in the capture's sender stream
        let mut echo_before = Vec::with_capacity(events.len());
        let mut echos = 0usize;
        for ev in &events {
            echo_before.push(echos);
            if matches!(ev, ReplayEvent::Echo(_)) {
                echos += 1;
            }
        }
        let mut echo_idx = 0usize;
        for (i, ev) in events.into_iter().enumerate() {
            match ev {
                ReplayEvent::List(bytes) | ReplayEvent::Marker(bytes) => {
                    let _ = tx.send(mux_frame_pub(&bytes)).await;
                }
                ReplayEvent::Oob(bytes) => {
                    let _ = tx.send(bytes).await;
                }
                ReplayEvent::Segment(bytes) => {
                    let need = echo_before[i];
                    wait_for(&outbound, run, |_, dones| dones >= need as i32).await;
                    let _ = tx.send(mux_frame_pub(&bytes)).await;
                }
                ReplayEvent::ItemAnswer(n, bytes) => {
                    wait_for(&outbound, run, |req, _| req.contains(&n)).await;
                    let _ = tx.send(mux_frame_pub(&bytes)).await;
                }
                ReplayEvent::OobAnswer(n, bytes) => {
                    wait_for(&outbound, run, |req, _| req.contains(&n)).await;
                    let _ = tx.send(bytes).await;
                }
                ReplayEvent::Echo(bytes) => {
                    echo_idx += 1;
                    let k = echo_idx;
                    wait_for(&outbound, run, |_, dones| dones >= k as i32).await;
                    let _ = tx.send(mux_frame_pub(&bytes)).await;
                }
                ReplayEvent::Stats(bytes) => {
                    // our S dir_flist dones + 4 pre-stats markers = S+4
                    let need = echo_total + 1; // echo_total = S+3
                    wait_for(&outbound, run, |_, dones| dones >= need as i32).await;
                    let _ = tx.send(mux_frame_pub(&bytes)).await;
                }
                ReplayEvent::FinalDone(bytes) => {
                    // our ACK (the 5th phase marker) after the summary: S+5
                    let need = echo_total + 2;
                    wait_for(&outbound, run, |_, dones| dones >= need as i32).await;
                    let _ = tx.send(mux_frame_pub(&bytes)).await;
                }
                ReplayEvent::Act(n, act) => {
                    wait_for(&outbound, run, |req, _| req.contains(&n)).await;
                    (act.0)();
                }
                ReplayEvent::RedoAnswer(n, bytes) => {
                    wait_for_requests(&outbound, n, 2).await;
                    let _ = tx.send(mux_frame_pub(&bytes)).await;
                }
                ReplayEvent::RedoAct(n, act) => {
                    wait_for_requests(&outbound, n, 2).await;
                    (act.0)();
                }
            }
        }
    }

    /// Our outbound's requests for `ndx`, in order.
    fn requests_for(outbound: &SharedOutbound, ndx: i32) -> Vec<GenRequest> {
        let raw = outbound.lock().unwrap().clone();
        parse_outbound_events(&raw)
            .into_iter()
            .filter_map(|e| match e {
                OutEvent::Req(r) if r.ndx == ndx => Some(r),
                _ => None,
            })
            .collect()
    }

    /// Wait until our outbound carries at least `k` requests for `ndx`.
    async fn wait_for_requests(outbound: &SharedOutbound, ndx: i32, k: usize) {
        while requests_for(outbound, ndx).len() < k {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_for(
        outbound: &SharedOutbound,
        run: &'static str,
        cond: impl Fn(&HashSet<i32>, i32) -> bool,
    ) {
        loop {
            {
                let raw = outbound.lock().unwrap().clone();
                if !raw.is_empty() {
                    let (req, dones) = parse_outbound(&raw, run);
                    if cond(&req, dones) {
                        return;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn mux_frame_pub(payload: &[u8]) -> Vec<u8> {
        let header = MuxHeader {
            tag: MuxTag::Data,
            length: payload.len() as u32,
        };
        let mut out = Vec::with_capacity(4 + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(payload);
        out
    }

    fn preamble_bytes(run: &str) -> Vec<u8> {
        let (compat, _) = server_compat(run);
        encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: compat as i32,
            checksum_algos: "xxh128".to_string(),
            compression_algos: if capture_compressed(run) {
                "zstd".to_string()
            } else {
                "none".to_string()
            },
            checksum_seed: 0,
            consumed: 0,
        })
    }

    /// B32R1/B32R2/B32R3: drive_download_tree against the capture with the
    /// reactive mock. The mock can never release an item answer before a
    /// request exists; after the rewrite the run must complete and the
    /// outbound must satisfy the structural checks of NAS 3282 (the DONE
    /// offset is receiver-speed dependent, so it is NOT compared).
    #[tokio::test]
    async fn b3_2_reactive_replay_p9_dl_inc() {
        replay_run("p9-dl-inc").await;
    }

    #[tokio::test]
    async fn b3_2_reactive_replay_p9_dl_noinc() {
        replay_run("p9-dl-noinc").await;
    }

    #[tokio::test]
    async fn b3_2_reactive_replay_p9big_dl_inc() {
        replay_run("p9big-dl-inc").await;
    }

    /// NAS 3282 point 4: the p10-dl replay (cherry-picked capture), point
    /// (d): xattr written as per the list, the shared reference included,
    /// the 80-byte value complete.
    #[tokio::test]
    async fn b3_2_reactive_replay_p10_dl() {
        replay_run("p10-dl").await;
    }

    /// The p9z-dl-inc replay (cherry-picked -az capture): the same structural
    /// checks as p9-dl-inc, plus the served file contents must equal
    /// p9-dl-inc's (the generator requests are byte-identical), proving the
    /// compressed branch of the delta grammar and the zstd literal decode.
    #[tokio::test]
    async fn b3_2_reactive_replay_p9z_dl_inc() {
        let p9 = replay_run("p9-dl-inc").await;
        let p9z = replay_run("p9z-dl-inc").await;
        assert!(!p9.is_empty(), "p9-dl-inc served at least one file");
        assert_eq!(
            p9, p9z,
            "p9z-dl-inc must serve the same file contents as p9-dl-inc"
        );
    }

    /// NAS 3282 point 1, test (i): for every regular file of the four
    /// captures, the sorted ndx assigned by `flist_entry_cmp` equals the ndx
    /// the capture's generator requests (the ndx the sender delivers the
    /// content at). `r/d2/f3` must come out 11.
    #[test]
    fn b3_2_sorted_ndx_matches_capture_delivery() {
        use crate::aerorsync::tree_driver::flist_entry_cmp;
        for run in [
            "p9-dl-inc",
            "p9-dl-noinc",
            "p9big-dl-inc",
            "p10-dl",
            "p9z-dl-inc",
        ] {
            assert!(
                file_ndx_sets_conform(run, flist_entry_cmp),
                "{run}: the sorted ndx of every regular file must be the capture's delivery ndx"
            );
        }
        assert_eq!(
            sorted_ndx_of("p9-dl-inc", b"r/d2/f3", flist_entry_cmp),
            Some(11),
            "the Q-a witness: r/d2/f3 must come out 11"
        );
    }

    /// NAS 3282 point 1, test (ii): a dirs-first comparator and the wire
    /// order (identity) must fail the conformance check of (i).
    #[test]
    fn b3_2_sorted_ndx_mutations_fail() {
        use crate::aerorsync::tree_driver::flist_entry_cmp;
        use std::cmp::Ordering;
        let dirs_first = |a: &FileListEntry, b: &FileListEntry| {
            is_directory_mode(b.mode)
                .cmp(&is_directory_mode(a.mode))
                .then_with(|| a.path.cmp(&b.path))
        };
        let identity = |_a: &FileListEntry, _b: &FileListEntry| Ordering::Equal;
        let runs = [
            "p9-dl-inc",
            "p9-dl-noinc",
            "p9big-dl-inc",
            "p10-dl",
            "p9z-dl-inc",
        ];
        for run in runs {
            assert!(
                file_ndx_sets_conform(run, flist_entry_cmp),
                "{run}: the real comparator must conform"
            );
        }
        // The mutations must fail the conformance check of (i) overall; a
        // segment of only files (or only dirs) cannot distinguish them, so
        // the mixed segments of p9-dl-inc / p9-dl-noinc are the witnesses.
        assert!(
            runs.iter().any(|r| !file_ndx_sets_conform(r, dirs_first)),
            "a dirs-first comparator must NOT conform (witnessed by a mixed segment)"
        );
        assert!(
            runs.iter().any(|r| !file_ndx_sets_conform(r, identity)),
            "the wire order must NOT conform"
        );
        assert!(
            !file_ndx_sets_conform("p9-dl-inc", dirs_first),
            "p9-dl-inc: dirs-first must NOT conform (seg0 mixes top.txt with d1/d2/d3)"
        );
        assert!(
            !file_ndx_sets_conform("p9-dl-inc", identity),
            "p9-dl-inc: wire order must NOT conform (r/d2/f3 wire 12, sorted 11)"
        );
    }

    /// The sorted ndx the comparator under test assigns to one path.
    fn sorted_ndx_of(
        run: &str,
        path: &[u8],
        cmp: fn(&FileListEntry, &FileListEntry) -> std::cmp::Ordering,
    ) -> Option<i32> {
        let parsed = parse_sender_events(run);
        let (compat, _) = server_compat(run);
        let inc = compat & CF_INC_RECURSE != 0;
        let mut ndx_start = if inc { 1 } else { 0 };
        for entries in &parsed.entries {
            let mut es = entries.clone();
            es.sort_by(cmp);
            if let Some(pos) = es.iter().position(|e| e.path == path) {
                return Some(ndx_start + pos as i32);
            }
            ndx_start += entries.len() as i32 + 1;
        }
        None
    }

    /// True when the set of sorted ndx assigned to the regular files equals
    /// the set of file-request (ITEM_TRANSFER) ndx of the capture's
    /// generator stream.
    fn file_ndx_sets_conform(
        run: &str,
        cmp: fn(&FileListEntry, &FileListEntry) -> std::cmp::Ordering,
    ) -> bool {
        let parsed = parse_sender_events(run);
        let (compat, _) = server_compat(run);
        let inc = compat & CF_INC_RECURSE != 0;
        let gen_app_raw = generator_app_stream(run);
        let gen_app = skip_client_filter_list(&gen_app_raw);
        let (reqs, _) = parse_requests_seq(gen_app);
        let capture_file_reqs: HashSet<i32> = reqs
            .iter()
            .filter(|r| r.iflags & 0x8000 != 0)
            .map(|r| r.ndx)
            .collect();
        let mut ndx_start = if inc { 1 } else { 0 };
        let mut assigned = HashSet::new();
        for entries in &parsed.entries {
            let mut es = entries.clone();
            es.sort_by(cmp);
            for (pos, e) in es.iter().enumerate() {
                if is_regular_mode(e.mode) {
                    assigned.insert(ndx_start + pos as i32);
                }
            }
            ndx_start += entries.len() as i32 + 1;
        }
        assigned == capture_file_reqs
    }

    /// NAS 3282: the replay checks the NDX_DONE placement structurally, not
    /// by offset: total S+5, each dir_flist done after the last request of
    /// the list it closes, the 5 phase markers after the last item request.
    fn check_done_placement(events: &[OutEvent], lists: &[(i32, usize)]) {
        let s = lists.len().saturating_sub(1); // extra segments
        let done_idx: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, OutEvent::Done))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(done_idx.len(), s + 5, "total NDX_DONE must be S+5");
        let last_req_idx = events
            .iter()
            .rposition(|e| matches!(e, OutEvent::Req(_)))
            .expect("at least one request");
        assert!(
            done_idx[s] > last_req_idx,
            "the 5 phase markers must follow the last item request"
        );
        for k in 0..s {
            let (start, len) = lists[k];
            let last_of_list = events
                .iter()
                .enumerate()
                .filter(|(_, e)| match e {
                    OutEvent::Req(r) => r.ndx >= start && r.ndx < start + len as i32,
                    _ => false,
                })
                .map(|(i, _)| i)
                .max();
            if let Some(li) = last_of_list {
                assert!(
                    done_idx[k] > li,
                    "dir done {k} must come after the last request of its list"
                );
            }
        }
    }

    /// p10-dl point (d): the xattrs on disk match the list: the shared set on
    /// both f1 and f2, the full 80-byte user.long on f3, none on f4.
    fn check_p10_xattrs(dest: &std::path::Path) {
        use crate::aerorsync::real_wire::XattrPair;
        use crate::aerorsync::xattr_fs::read_user_xattrs;
        let as_map = |pairs: &[XattrPair]| -> Vec<(String, Vec<u8>)> {
            let mut v: Vec<(String, Vec<u8>)> = pairs
                .iter()
                .map(|p| (p.name.clone(), p.datum.bytes().unwrap_or(&[]).to_vec()))
                .collect();
            v.sort();
            v
        };
        let read = |rel: &str| read_user_xattrs(&dest.join(rel));
        let f1 = read("xm/d1/f1").unwrap_or_default();
        let f2 = read("xm/d1/f2").unwrap_or_default();
        let want_shared = vec![
            ("user.color".to_string(), b"blue".to_vec()),
            ("user.tag".to_string(), b"x".to_vec()),
        ];
        assert_eq!(as_map(&f1), want_shared, "f1 carries the literal set");
        assert_eq!(
            as_map(&f2),
            want_shared,
            "f2 carries the SAME set via the list reference"
        );
        let f3 = read("xm/d2/f3").unwrap_or_default();
        assert_eq!(
            as_map(&f3),
            vec![("user.long".to_string(), vec![b'L'; 80])],
            "f3's 80-byte value must arrive complete via the OOB section"
        );
        let f4 = read("xm/d2/f4");
        assert!(
            f4.as_ref().is_none_or(|p| p.is_empty()),
            "f4 carries no xattrs"
        );
    }

    fn events_summary(events: &[ReplayEvent]) -> Vec<String> {
        events
            .iter()
            .map(|e| match e {
                ReplayEvent::List(b) => format!("List({})", b.len()),
                ReplayEvent::Marker(b) => format!("Marker({})", b.len()),
                ReplayEvent::Segment(b) => format!("Segment({})", b.len()),
                ReplayEvent::ItemAnswer(n, b) => format!("Item({n},{})", b.len()),
                ReplayEvent::OobAnswer(n, b) => format!("OobItem({n},{})", b.len()),
                ReplayEvent::Echo(_) => "Echo".to_string(),
                ReplayEvent::Stats(b) => format!("Stats({})", b.len()),
                ReplayEvent::FinalDone(_) => "FinalDone".to_string(),
                ReplayEvent::Oob(b) => format!("Oob({})", b.len()),
                ReplayEvent::Act(n, _) => format!("Act({n})"),
                ReplayEvent::RedoAnswer(n, b) => format!("RedoItem({n},{})", b.len()),
                ReplayEvent::RedoAct(n, _) => format!("RedoAct({n})"),
            })
            .collect()
    }

    /// Collect the served files (path relative to the destination root ->
    /// content) so a replay can compare contents across captures
    /// (p9z-dl-inc vs p9-dl-inc).
    fn collect_files(
        root: &std::path::Path,
        rel: PathBuf,
        out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
    ) {
        for entry in std::fs::read_dir(root.join(&rel)).unwrap() {
            let entry = entry.unwrap();
            let mut p = rel.clone();
            p.push(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                collect_files(root, p, out);
            } else {
                out.insert(p, std::fs::read(entry.path()).unwrap());
            }
        }
    }

    /// The regular files of the source tree each replayed capture was
    /// made from, path to content, as `b0c0_wire_campaign.py` builds them
    /// (`tree_p9`, `tree_p9big`, `tree_p10`, lines 143-170). Written out
    /// by hand so the replay checks paths against a record that does not
    /// depend on the list order the driver computes.
    fn campaign_source_tree(run: &str) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let files: Vec<(String, Vec<u8>)> = match run {
            "p9-dl-inc" | "p9-dl-noinc" | "p9z-dl-inc" => vec![
                ("r/top.txt".into(), b"top\n".to_vec()),
                ("r/d1/f1".into(), b"1\n".to_vec()),
                ("r/d1/f2".into(), b"2\n".to_vec()),
                ("r/d2/f3".into(), b"3\n".to_vec()),
                ("r/d2/sub/f4".into(), b"4\n".to_vec()),
            ],
            "p9big-dl-inc" => (0..40)
                .flat_map(|d| (0..60).map(move |f| (format!("w/d{d:02}/f{f:02}"), b"x".to_vec())))
                .collect(),
            "p10-dl" => vec![
                ("xm/d1/f1".into(), b"f1f1f1f1".to_vec()),
                ("xm/d1/f2".into(), b"f2f2f2f2".to_vec()),
                ("xm/d2/f3".into(), b"three\n".to_vec()),
                ("xm/d2/f4".into(), b"four\n".to_vec()),
            ],
            other => panic!("{other}: no recorded source tree for this capture"),
        };
        files
            .into_iter()
            .map(|(path, content)| (path.split('/').collect::<PathBuf>(), content))
            .collect()
    }

    async fn replay_run(run: &'static str) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let parsed = parse_sender_events(run);
        let echo_total = parsed.echo_total;
        let lists = parsed.lists;
        let events = parsed.events;
        let mut trailers = parsed.trailers;
        let mut literal_contents = parsed.literal_contents;
        let regular_entries = parsed
            .entries
            .iter()
            .flatten()
            .filter(|e| crate::aerorsync::real_wire::is_regular_mode(e.mode))
            .count();
        let gen_app_raw = generator_app_stream(run);
        let gen_app = skip_client_filter_list(&gen_app_raw);
        let (gen_reqs, gen_dones) = parse_requests_seq(gen_app);
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let outbound: SharedOutbound = Arc::new(Mutex::new(Vec::new()));
        let feeder_outbound = outbound.clone();
        let preamble = preamble_bytes(run);
        let events_dbg = events_summary(&events);
        eprintln!("events: {:?}", events_dbg);
        tokio::spawn(async move {
            run_feeder(tx, preamble, events, echo_total, feeder_outbound, run).await;
        });
        let transport = ReactiveTransport {
            rx: Arc::new(Mutex::new(Some(rx))),
            outbound: outbound.clone(),
            closed: SharedClosed::default(),
            end: CommandOutcome::exited(0),
        };
        let mut d = AerorsyncDriver::new(transport, CancelHandle::inert());
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_download("/remote/target"))
            .await
            .unwrap();
        let compression = if capture_compressed(run) {
            "zstd"
        } else {
            "none"
        };
        d.perform_preamble_exchange(31, "xxh128", compression)
            .await
            .unwrap();
        let (opts, _) = options_from_capture(run);
        d.file_list_checksum_enabled = opts.always_checksum;
        // the metadata flags of the capture's own argv (p10-dl carries -X)
        d.effective_metadata.preserve_xattrs = opts.preserve_xattrs;
        d.effective_metadata.preserve_acls = opts.preserve_acls;
        d.negotiated_xattrs = opts.preserve_xattrs;
        let dest = tempfile::tempdir().unwrap();
        let dl_opts = TreeDownloadOptions {
            preserve_xattrs: opts.preserve_xattrs,
            preserve_acls: opts.preserve_acls,
            ..Default::default()
        };
        let mut sink = CollectingSink::default();
        let res = d
            .receive_download_tree(dest.path(), dl_opts, &CurrentDeltaSyncBridge, &mut sink)
            .await;
        let outcome = match res {
            Ok(o) => o,
            Err(e) => {
                let raw = outbound.lock().unwrap().clone();
                let (req, dones) = parse_outbound(&raw, run);
                panic!(
                    "drive failed: {e:?}; outbound requests={req:?} dones={dones}; events={:?}",
                    events_dbg
                );
            }
        };
        assert!(!outcome.results.is_empty(), "at least one entry served");
        // NAS 3282: structural checks, NOT the byte offset (the real
        // generator's DONE position depends on receiver speed, Q8).
        let raw = outbound.lock().unwrap().clone();
        // The filter list the real generator sent leads our stream too:
        // without it a real sender never sends the file list (lane 3).
        assert_eq!(
            client_filter_list(&outbound_app_stream(&raw)),
            client_filter_list(&gen_app_raw),
            "{run}: our filter list must be the capture's"
        );
        let events_out = parse_outbound_events(&raw);
        let our_reqs: Vec<GenRequest> = events_out
            .iter()
            .filter_map(|e| match e {
                OutEvent::Req(r) => Some(*r),
                _ => None,
            })
            .collect();
        let our_dones = events_out
            .iter()
            .filter(|e| matches!(e, OutEvent::Done))
            .count();
        // (a) the request sequence equals the capture's generator stream:
        // same ndx (sorted, Q-a), same iflags (dir items Q-c, the xattr
        // report bit), same sum_head counts, same order.
        assert_eq!(
            our_reqs, gen_reqs,
            "the request sequence must match the capture's generator stream"
        );
        // (b) total NDX_DONE = S+5, and the placement rules.
        assert_eq!(our_dones, gen_dones, "total NDX_DONE must be S+5");
        check_done_placement(&events_out, &lists);
        // p10-dl point (d): the xattrs on disk. Only a Unix receiver
        // writes them: elsewhere xattr_fs applies none and reads none.
        if run == "p10-dl" && cfg!(unix) {
            check_p10_xattrs(dest.path());
        }
        let mut served = std::collections::BTreeMap::new();
        collect_files(dest.path(), PathBuf::new(), &mut served);
        // Independent review of B3a: what was served, checked against the
        // capture itself. Every entry committed; one local file per
        // regular entry of the list; the served contents hash to the
        // trailers the real sender computed from the source, and on a
        // no-`-z` capture they equal its literal bytes.
        for (ndx, result) in &outcome.results {
            assert!(
                matches!(
                    result,
                    crate::aerorsync::tree_driver::EntryResult::Committed
                ),
                "{run}: entry {ndx} was not committed: {result:?}"
            );
        }
        assert_eq!(
            served.len(),
            regular_entries,
            "{run}: one served file per regular entry of the list"
        );
        assert_eq!(
            trailers.len(),
            regular_entries,
            "{run}: the capture transfers every regular entry"
        );
        // CodeRabbit on #1648 (review 6422015136): sorted multisets let two
        // verified payloads published at each other's paths pass. The
        // served tree is compared path by path with the source tree the
        // campaign built, recorded here by hand from the campaign script,
        // never derived with the comparator under test.
        let expected = campaign_source_tree(run);
        assert_eq!(
            served, expected,
            "{run}: every served path must hold that path's source content"
        );
        // The recorded tree is the capture's own: the real sender's
        // trailers are the hashes of the recorded contents, and on a
        // no-`-z` capture its literal bytes are those contents.
        let mut expected_hashes: Vec<Vec<u8>> = expected
            .values()
            .map(|content| {
                crate::aerorsync::native_driver::xxh128_wire_bytes(xxhash_rust::xxh3::xxh3_128(
                    content,
                ))
            })
            .collect();
        expected_hashes.sort();
        trailers.sort();
        assert_eq!(
            expected_hashes, trailers,
            "{run}: the recorded source tree must hash to the sender's trailers"
        );
        if !capture_compressed(run) {
            let mut expected_contents: Vec<Vec<u8>> = expected.values().cloned().collect();
            expected_contents.sort();
            literal_contents.sort();
            assert_eq!(
                expected_contents, literal_contents,
                "{run}: the recorded source tree must equal the capture's literal bytes"
            );
        }
        served
    }

    // -----------------------------------------------------------------------
    // T3: MSG_NO_SEND in the tree download (synthetic fixtures, no capture
    // carries a NO_SEND). All tests drive receive_download_tree
    // entry with a bounded timeout; the role is set by the entry point.
    // -----------------------------------------------------------------------
    mod t3_no_send {
        use super::*;
        use crate::aerorsync::events::AerorsyncEvent;
        use crate::aerorsync::native_driver::xxh128_wire_bytes;
        use crate::aerorsync::real_wire::{
            encode_item_flags, encode_ndx, encode_summary_frame, SummaryFrame, NDX_FLIST_EOF,
            NDX_FLIST_OFFSET,
        };
        use crate::aerorsync::tree_driver::{EntryFailure, EntryResult, TreeDownloadOutcome};
        use xxhash_rust::xxh3::xxh3_128;

        /// sender.c: the transfer echo carries ITEM_TRANSFER | ITEM_REPORT_CHANGE.
        const TRANSFER_IFLAGS: u16 = 0x8002;
        /// Q4 dir item request iflags (tree_driver TREE_DIR_ITEM_IFLAGS).
        const DIR_ITEM_IFLAGS: u16 = 0x6000;

        fn file_entry(path: &str, content: &[u8]) -> FileListEntry {
            FileListEntry {
                flags: XMIT_LONG_NAME | XMIT_SAME_UID | XMIT_SAME_GID | XMIT_SAME_TIME,
                path: path.as_bytes().to_vec(),
                size: content.len() as i64,
                mtime: 0,
                mtime_nsec: None,
                mode: FILE_MODE,
                uid: None,
                uid_name: None,
                gid: None,
                gid_name: None,
                // capture_download negotiates always_checksum (the Capture
                // bundle carries no -c, so always_checksum_from_args falls
                // back to true, native_driver.rs:2202-2210): regular files
                // carry a 16-byte xxh128 in the list.
                checksum: xxh128_wire_bytes(xxh3_128(content)),
                symlink_target: None,
                rdev: None,
                xattrs: None,
                acls: None,
            }
        }

        fn dir_entry(path: &str) -> FileListEntry {
            let mut e = file_entry(path, b"");
            e.mode = DIR_MODE;
            e.checksum = Vec::new();
            e
        }

        fn list_bytes(entries: &[FileListEntry]) -> Vec<u8> {
            list_bytes_with(entries, false)
        }

        /// [`list_bytes`] with the xattr field in every entry when
        /// `xattrs`, as a session that negotiated `-X` sends it.
        fn list_bytes_with(entries: &[FileListEntry], xattrs: bool) -> Vec<u8> {
            list_bytes_meta(entries, xattrs, false)
        }

        /// [`list_bytes_with`] with the ACL fields too when `acls`, as a
        /// session that negotiated `-A` sends them.
        fn list_bytes_meta(entries: &[FileListEntry], xattrs: bool, acls: bool) -> Vec<u8> {
            // options(true, true) is the Capture profile's build_flist_options
            // (native_driver.rs:2551-2574 under remote_command.rs:95-104):
            // uid/gid/links/devices on, acls/xattrs off, varint flags (the
            // preamble sets CF_VARINT_FLIST_FLAGS), xxh128 csum_len 16.
            let mut opts = options(true, true);
            opts.preserve_xattrs = xattrs;
            opts.preserve_acls = acls;
            let mut codec = FileListCodecState::new();
            let mut out = Vec::new();
            for e in entries {
                out.extend_from_slice(&encode_file_list_entry(e, &opts, &mut codec));
            }
            out.extend_from_slice(&encode_file_list_terminator(&opts));
            out
        }

        /// One noinc initial list: file list plus the uid and gid id lists
        /// (tree_driver.rs:483-511 reads both under the Capture flags;
        /// id0_names is false, the preamble sets no CF_ID0_NAMES).
        fn noinc_list_bytes(entries: &[FileListEntry]) -> Vec<u8> {
            noinc_list_bytes_with(entries, false)
        }

        /// [`noinc_list_bytes`] for a session that negotiated `-X`.
        fn noinc_list_bytes_with(entries: &[FileListEntry], xattrs: bool) -> Vec<u8> {
            noinc_list_bytes_meta(entries, xattrs, false)
        }

        /// [`noinc_list_bytes`] for a session that negotiated `-X` and `-A`
        /// as given.
        fn noinc_list_bytes_meta(entries: &[FileListEntry], xattrs: bool, acls: bool) -> Vec<u8> {
            let mut out = list_bytes_meta(entries, xattrs, acls);
            out.extend_from_slice(
                &encode_id_list(&IdNameList::default(), false).expect("empty list encodes"),
            );
            out.extend_from_slice(
                &encode_id_list(&IdNameList::default(), false).expect("empty list encodes"),
            );
            out
        }

        /// Just the two trailing id lists, for a fixture that splits them
        /// into their own MSG_DATA frame.
        fn id_lists_bytes() -> Vec<u8> {
            let mut out =
                encode_id_list(&IdNameList::default(), false).expect("empty list encodes");
            out.extend_from_slice(
                &encode_id_list(&IdNameList::default(), false).expect("empty list encodes"),
            );
            out
        }

        /// One raw OOB mux frame carrying MSG_NO_SEND(ndx): tag 102 plus a
        /// raw u32 LE payload (io.c send_msg_int, not ndx-encoded).
        fn oob_no_send(ndx: i32) -> Vec<u8> {
            let header = MuxHeader {
                tag: MuxTag::NoSend,
                length: 4,
            };
            let mut out = header.encode().to_vec();
            out.extend_from_slice(&ndx.to_le_bytes());
            out
        }

        fn echo(ndx: i32, iflags: u16, ndx_state: &mut NdxState) -> Vec<u8> {
            let mut out = encode_ndx(ndx, ndx_state);
            out.extend_from_slice(&encode_item_flags(iflags));
            out
        }

        /// A full transfer answer for one regular file: echo ndx + iflags,
        /// an empty sender sum_head (new file, no basis), the raw-grammar
        /// delta (one int32 LE literal token, the 0 end token, then the
        /// whole-file xxh128 trailer in xxh128_wire_bytes layout;
        /// `simple_send_token` shape).
        fn file_answer(ndx: i32, content: &[u8], ndx_state: &mut NdxState) -> Vec<u8> {
            file_answer_over(ndx, 0, content, ndx_state)
        }

        /// [`file_answer`] for an entry whose local basis has `basis_len`
        /// bytes: the sender echoes the sum_head it was sent.
        fn file_answer_over(
            ndx: i32,
            basis_len: usize,
            content: &[u8],
            ndx_state: &mut NdxState,
        ) -> Vec<u8> {
            let mut delta = (content.len() as i32).to_le_bytes().to_vec();
            delta.extend_from_slice(content);
            delta.extend_from_slice(&0i32.to_le_bytes());
            delta.extend_from_slice(&xxh128_wire_bytes(xxh3_128(content)));
            let mut out = echo(ndx, TRANSFER_IFLAGS, ndx_state);
            out.extend_from_slice(&signed_head(basis_len));
            out.extend_from_slice(&delta);
            out
        }

        /// The sum_head the driver sends for a local basis of `len` bytes,
        /// which the sender echoes before the delta (`sender.c`
        /// `write_sum_head`); all zeros with no basis.
        fn signed_head(len: usize) -> Vec<u8> {
            use crate::aerorsync::real_wire::{encode_sum_head, SumHead};
            if len == 0 {
                return encode_sum_head(&SumHead {
                    count: 0,
                    block_length: 0,
                    checksum_length: 0,
                    remainder_length: 0,
                })
                .to_vec();
            }
            let block = crate::aerorsync::delta_engine::compute_block_size(len as u64);
            signed_head_with(
                len,
                crate::aerorsync::tree_driver::signature_s2length(len as u64, block as u64),
            )
        }

        /// [`signed_head`] for a basis of `len > 0` bytes signed with
        /// `s2length`-byte strong sums (a redo signs with full sums).
        fn signed_head_with(len: usize, s2length: i32) -> Vec<u8> {
            use crate::aerorsync::real_wire::{encode_sum_head, SumHead};
            let block = crate::aerorsync::delta_engine::compute_block_size(len as u64);
            encode_sum_head(&SumHead {
                count: len.div_ceil(block) as i32,
                block_length: block as i32,
                checksum_length: s2length,
                remainder_length: (len % block) as i32,
            })
            .to_vec()
        }

        /// The sender's preamble, offering `compression`.
        fn preamble_with(inc: bool, compression: &str) -> Vec<u8> {
            // CF_VARINT_FLIST_FLAGS and CF_INC_RECURSE are both i64 here;
            // the preamble field is i32.
            let mut compat = CF_VARINT_FLIST_FLAGS;
            if inc {
                compat |= CF_INC_RECURSE;
            }
            encode_server_preamble(&ServerPreamble {
                protocol_version: 31,
                compat_flags: compat as i32,
                checksum_algos: "xxh128".to_string(),
                compression_algos: compression.to_string(),
                checksum_seed: 0,
                consumed: 0,
            })
        }

        fn summary_bytes(total_size: i64) -> Vec<u8> {
            encode_summary_frame(
                &SummaryFrame {
                    total_read: 0,
                    total_written: 0,
                    total_size,
                    flist_buildtime: Some(0),
                    flist_xfertime: Some(0),
                },
                31,
            )
        }

        struct Session {
            outcome: Result<TreeDownloadOutcome, AerorsyncError>,
            sink: CollectingSink,
            dest: tempfile::TempDir,
            outbound: SharedOutbound,
            /// The stream was shut down while the driver was still alive.
            closed: bool,
        }

        async fn run_session(inc: bool, events: Vec<ReplayEvent>, echo_total: usize) -> Session {
            run_session_in(inc, events, echo_total, tempfile::tempdir().unwrap()).await
        }

        /// [`run_session`] into a destination the test prepared.
        async fn run_session_in(
            inc: bool,
            events: Vec<ReplayEvent>,
            echo_total: usize,
            dest: tempfile::TempDir,
        ) -> Session {
            let root = dest.path().to_path_buf();
            run_session_at(inc, events, echo_total, dest, &root, "none").await
        }

        /// [`run_session_in`] downloading into `root` (inside `dest`, or
        /// `dest` itself) with `compression` negotiated.
        async fn run_session_at(
            inc: bool,
            events: Vec<ReplayEvent>,
            echo_total: usize,
            dest: tempfile::TempDir,
            root: &std::path::Path,
            compression: &str,
        ) -> Session {
            let meta = SessionMeta::default();
            run_session_meta(inc, events, echo_total, dest, root, compression, meta).await
        }

        /// What a session negotiated beyond the Capture defaults, and the
        /// receiver's own download options.
        #[derive(Default)]
        struct SessionMeta {
            /// `-X` on the session: the list carries xattr fields and the
            /// sender may answer with an out-of-band datum section.
            negotiated_xattrs: bool,
            /// `-A` on the session: the list carries ACL fields.
            negotiated_acls: bool,
            opts: TreeDownloadOptions,
            /// Run the public `drive_download_tree`, which opens and
            /// negotiates the session itself.
            public_entry: bool,
            /// How the remote command ends, with status 0 when `None`.
            end: Option<CommandOutcome>,
        }

        /// [`run_session_at`] with `meta` negotiated and applied.
        async fn run_session_meta(
            inc: bool,
            events: Vec<ReplayEvent>,
            echo_total: usize,
            dest: tempfile::TempDir,
            root: &std::path::Path,
            compression: &str,
            meta: SessionMeta,
        ) -> Session {
            let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
            let outbound: SharedOutbound = Arc::new(Mutex::new(Vec::new()));
            let closed = SharedClosed::default();
            let feeder_outbound = outbound.clone();
            let pre = preamble_with(inc, compression);
            tokio::spawn(async move {
                run_feeder(tx, pre, events, echo_total, feeder_outbound, "t3").await;
            });
            let transport = ReactiveTransport {
                rx: Arc::new(Mutex::new(Some(rx))),
                outbound: outbound.clone(),
                closed: closed.clone(),
                end: meta.end.unwrap_or(CommandOutcome::exited(0)),
            };
            let mut d = AerorsyncDriver::new(transport, CancelHandle::inert());
            let spec = RemoteCommandSpec::capture_download("/remote/target");
            let dl_opts = meta.opts;
            let mut sink = CollectingSink::default();
            let session = async {
                if meta.public_entry {
                    let first = d
                        .drive_download_tree(
                            spec.clone(),
                            root,
                            dl_opts,
                            &CurrentDeltaSyncBridge,
                            &mut sink,
                        )
                        .await;
                    // The indices and counters of the driver are those of
                    // that session: a second one is refused, not opened.
                    let again = d
                        .drive_download_tree(
                            spec,
                            root,
                            dl_opts,
                            &CurrentDeltaSyncBridge,
                            &mut sink,
                        )
                        .await
                        .unwrap_err();
                    assert_eq!(
                        again.kind,
                        crate::aerorsync::types::AerorsyncErrorKind::IllegalStateTransition
                    );
                    return first;
                }
                d.open_raw_stream_internal(&spec).await.unwrap();
                d.perform_preamble_exchange(31, "xxh128", compression)
                    .await
                    .unwrap();
                d.effective_metadata.preserve_xattrs = meta.negotiated_xattrs;
                d.negotiated_xattrs = meta.negotiated_xattrs;
                d.effective_metadata.preserve_acls = meta.negotiated_acls;
                d.receive_download_tree(root, dl_opts, &CurrentDeltaSyncBridge, &mut sink)
                    .await
            };
            let res = tokio::time::timeout(STALL, session)
                .await
                .expect("tree download stalled past the bounded timeout");
            let closed = closed.load(std::sync::atomic::Ordering::SeqCst);
            Session {
                outcome: res,
                sink,
                dest,
                outbound,
                closed,
            }
        }

        fn ndx_done_bytes(ndx_state: &mut NdxState) -> Vec<u8> {
            encode_ndx(NDX_DONE, ndx_state)
        }

        /// The closing frames of a noinc session with no directory: the
        /// three NDX_DONE echoes, the summary for `total_size`, the final
        /// NDX_DONE. With `coalesce` the last echo and the summary share
        /// one MSG_DATA frame.
        fn closing_events(total_size: i64, coalesce: bool, ns: &mut NdxState) -> Vec<ReplayEvent> {
            let mut events = Vec::new();
            for i in 0..3 {
                let mut bytes = ndx_done_bytes(ns);
                if coalesce && i == 2 {
                    bytes.extend_from_slice(&summary_bytes(total_size));
                }
                events.push(ReplayEvent::Echo(bytes));
            }
            if !coalesce {
                events.push(ReplayEvent::Stats(summary_bytes(total_size)));
            }
            events.push(ReplayEvent::FinalDone(ndx_done_bytes(ns)));
            events
        }

        fn row(outcome: &TreeDownloadOutcome, ndx: i32) -> EntryResult {
            outcome
                .results
                .iter()
                .find(|(n, _)| *n == ndx)
                .unwrap_or_else(|| panic!("row for ndx {ndx}"))
                .1
        }

        /// CodeRabbit on #1648 (review 6422015136, tree_driver.rs:1962):
        /// with `-X` negotiated and xattrs not kept locally the datum
        /// section is skipped record by record, and after a whole record
        /// the loop asked for a new frame even when the terminator and the
        /// file's answer were already buffered: the session waited for a
        /// frame the sender never owed. One frame carrying everything, and
        /// a record split across two frames, both land the file.
        #[tokio::test]
        async fn a_skipped_xattr_section_is_parsed_from_what_is_buffered() {
            use crate::aerorsync::native_driver::ITEM_REPORT_XATTR;
            use crate::aerorsync::real_wire::{encode_varint, XattrPair, XattrWireEntry};
            let content = b"the file after the section".to_vec();
            // Longer than the inline limit: the list carries its digest and
            // the value rides in the section, as rsync sends it.
            let value = vec![b'v'; 100];
            for split in [false, true] {
                let mut ns = NdxState::default();
                let mut entry = file_entry("x.bin", &content);
                entry.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair::inline(
                    "user.big",
                    value.clone(),
                )]));
                let mut events = vec![ReplayEvent::List(noinc_list_bytes_with(&[entry], true))];
                let mut answer = echo(0, TRANSFER_IFLAGS | ITEM_REPORT_XATTR, &mut ns);
                answer.extend_from_slice(&encode_varint(1));
                answer.extend_from_slice(&encode_varint(value.len() as i32));
                let cut = answer.len() + value.len() / 2;
                answer.extend_from_slice(&value);
                answer.extend_from_slice(&encode_varint(0));
                answer.extend_from_slice(&signed_head(0));
                answer.extend_from_slice(&(content.len() as i32).to_le_bytes());
                answer.extend_from_slice(&content);
                answer.extend_from_slice(&0i32.to_le_bytes());
                answer.extend_from_slice(&xxh128_wire_bytes(xxh3_128(&content)));
                if split {
                    events.push(ReplayEvent::ItemAnswer(0, answer[..cut].to_vec()));
                    events.push(ReplayEvent::ItemAnswer(0, answer[cut..].to_vec()));
                } else {
                    events.push(ReplayEvent::ItemAnswer(0, answer));
                }
                events.extend(closing_events(content.len() as i64, false, &mut ns));
                let dest = tempfile::tempdir().unwrap();
                let root = dest.path().to_path_buf();
                let meta = SessionMeta {
                    negotiated_xattrs: true,
                    ..Default::default()
                };
                let s = run_session_meta(false, events, 3, dest, &root, "none", meta).await;
                let outcome = s.outcome.expect("the session reads past the section");
                assert_eq!(row(&outcome, 0), EntryResult::Committed, "split={split}");
                assert_eq!(
                    std::fs::read(s.dest.path().join("x.bin")).unwrap(),
                    content,
                    "split={split}"
                );
            }
        }

        /// Paths of `entries` with the ndx a noinc walk gives them: the
        /// list sorted with rsync's `f_name_cmp`.
        fn noinc_ndx(entries: &[FileListEntry]) -> std::collections::HashMap<Vec<u8>, i32> {
            use crate::aerorsync::tree_driver::f_name_cmp;
            let is_dir = |e: &FileListEntry| e.mode & 0o170000 == 0o040000;
            let mut sorted: Vec<&FileListEntry> = entries.iter().collect();
            sorted.sort_by(|a, b| f_name_cmp(&a.path, is_dir(a), &b.path, is_dir(b)));
            sorted
                .iter()
                .enumerate()
                .map(|(i, e)| (e.path.clone(), i as i32))
                .collect()
        }

        /// `e` with its own `mtime`, sent in full: `XMIT_SAME_TIME` would
        /// claim the previous entry's time. Unix only, like its tests.
        #[cfg(unix)]
        fn timed(mut e: FileListEntry, mtime: i64) -> FileListEntry {
            e.mtime = mtime;
            e.flags &= !XMIT_SAME_TIME;
            e
        }

        fn symlink_entry(path: &str, target: &str) -> FileListEntry {
            let mut e = file_entry(path, b"");
            e.mode = 0o120777;
            e.checksum = Vec::new();
            e.size = target.len() as i64;
            e.symlink_target = Some(target.as_bytes().to_vec());
            e
        }

        /// The events of a noinc walk over `entries`: every directory is
        /// echoed, every regular file `answered` says is requested gets its
        /// answer with the bytes `content` gives it, then the close.
        fn noinc_walk_events(
            entries: &[FileListEntry],
            answered: impl Fn(&str) -> bool,
            content: impl Fn(&str) -> Vec<u8>,
        ) -> Vec<ReplayEvent> {
            let ndx = noinc_ndx(entries);
            let mut order: Vec<&FileListEntry> = entries.iter().collect();
            order.sort_by_key(|e| ndx[&e.path]);
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(entries))];
            let mut total = 0i64;
            for e in order {
                let path = std::str::from_utf8(&e.path).unwrap();
                let n = ndx[&e.path];
                match e.mode & 0o170000 {
                    0o040000 => events.push(ReplayEvent::ItemAnswer(
                        n,
                        echo(n, DIR_ITEM_IFLAGS, &mut ns),
                    )),
                    0o100000 => {
                        total += e.size;
                        if answered(path) {
                            events.push(ReplayEvent::ItemAnswer(
                                n,
                                file_answer(n, &content(path), &mut ns),
                            ));
                        }
                    }
                    _ => total += e.size,
                }
            }
            events.extend(closing_events(total, false, &mut ns));
            events
        }

        /// Whether the file system of `dir` lets a symlink have its own time.
        #[cfg(unix)]
        fn can_date_links(dir: &std::path::Path) -> bool {
            let link = dir.join("probe");
            std::os::unix::fs::symlink("nowhere", &link).unwrap();
            let time = filetime::FileTime::from_unix_time(1_000_000_000, 0);
            filetime::set_symlink_file_times(&link, time, time).is_ok()
        }

        /// The public call opens, negotiates and closes the session on its
        /// own, and a link gets the time the list gives it: its own, never
        /// written through to what it points at.
        #[cfg(unix)]
        #[tokio::test]
        async fn the_public_tree_download_dates_a_link_and_not_its_target() {
            let content = b"what the link points at".to_vec();
            let probe = tempfile::tempdir().unwrap();
            if !can_date_links(probe.path()) {
                eprintln!("skipped: this file system cannot date a symlink");
                return;
            }
            let entries = vec![
                timed(file_entry("target.bin", &content), 1_500_000_000),
                timed(symlink_entry("link", "target.bin"), 1_700_000_000),
            ];
            let ndx = noinc_ndx(&entries);
            for already_there in [false, true] {
                let body = content.clone();
                let events = noinc_walk_events(&entries, |_| true, move |_| body.clone());
                let dest = tempfile::tempdir().unwrap();
                let root = dest.path().to_path_buf();
                if already_there {
                    std::os::unix::fs::symlink("target.bin", root.join("link")).unwrap();
                }
                let meta = SessionMeta {
                    public_entry: true,
                    opts: TreeDownloadOptions {
                        fail_on_metadata_loss: true,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let s = run_session_meta(false, events, 3, dest, &root, "none", meta).await;
                let outcome = s.outcome.expect("the session completes");
                for name in ["link", "target.bin"] {
                    assert_eq!(
                        row(&outcome, ndx[name.as_bytes()]),
                        EntryResult::Committed,
                        "{name}"
                    );
                }
                let mtime = |name: &str| {
                    let md = std::fs::symlink_metadata(root.join(name)).unwrap();
                    filetime::FileTime::from_last_modification_time(&md).unix_seconds()
                };
                assert_eq!(mtime("link"), 1_700_000_000, "existing: {already_there}");
                assert_eq!(mtime("target.bin"), 1_500_000_000);
                assert_eq!(std::fs::read(root.join("link")).unwrap(), content);
            }
        }

        /// A tree that came whole over the protocol says when the remote
        /// command did not end well, or never said: its entries stay what
        /// they are, and nothing is said about a good end.
        #[tokio::test]
        async fn the_public_tree_download_reports_how_the_command_ended() {
            let content = b"some bytes".to_vec();
            let entries = vec![file_entry("a.bin", &content)];
            let mut refused = CommandOutcome::exited(23);
            refused.add_stderr(b"rsync: send_files failed to open: Permission denied (13)\n");
            for (end, told) in [
                (CommandOutcome::exited(0), None),
                (refused, Some("code 23: rsync: send_files failed to open")),
                (CommandOutcome::default(), Some("exit status")),
            ] {
                let body = content.clone();
                let events = noinc_walk_events(&entries, |_| true, move |_| body.clone());
                let dest = tempfile::tempdir().unwrap();
                let root = dest.path().to_path_buf();
                let meta = SessionMeta {
                    public_entry: true,
                    end: Some(end.clone()),
                    ..Default::default()
                };
                let s = run_session_meta(false, events, 3, dest, &root, "none", meta).await;
                assert!(s.closed, "{end:?}");
                let outcome = s.outcome.expect("the session completes");
                let ndx = noinc_ndx(&entries)[b"a.bin".as_slice()];
                assert_eq!(row(&outcome, ndx), EntryResult::Committed, "{end:?}");
                let said = outcome.remote_end.map(|error| error.detail);
                assert_eq!(said.is_some(), told.is_some(), "{end:?}: {said:?}");
                if let (Some(said), Some(told)) = (said, told) {
                    assert!(said.contains(told), "{said}");
                }
            }
        }

        /// The public call ends the session it opened, however it goes: a
        /// caller that keeps the driver keeps no channel open with it.
        #[tokio::test]
        async fn the_public_tree_download_closes_its_stream() {
            let content = b"some bytes".to_vec();
            let entries = vec![file_entry("a.bin", &content)];
            for completes in [true, false] {
                let body = content.clone();
                let events = if completes {
                    noinc_walk_events(&entries, |_| true, move |_| body.clone())
                } else {
                    Vec::new()
                };
                let dest = tempfile::tempdir().unwrap();
                let root = dest.path().to_path_buf();
                let meta = SessionMeta {
                    public_entry: true,
                    ..Default::default()
                };
                let echoes = if completes { 3 } else { 0 };
                let s = run_session_meta(false, events, echoes, dest, &root, "none", meta).await;
                assert_eq!(s.outcome.is_ok(), completes, "{:?}", s.outcome.err());
                assert!(s.closed, "left open; completed: {completes}");
            }
        }

        /// An upload spec is refused before anything is opened.
        #[tokio::test]
        async fn a_tree_download_refuses_an_upload_spec() {
            let transport = ReactiveTransport {
                rx: Arc::new(Mutex::new(None)),
                outbound: Arc::new(Mutex::new(Vec::new())),
                closed: SharedClosed::default(),
                end: CommandOutcome::exited(0),
            };
            let mut d = AerorsyncDriver::new(transport, CancelHandle::inert());
            let dest = tempfile::tempdir().unwrap();
            let err = d
                .drive_download_tree(
                    RemoteCommandSpec::upload("/remote/target"),
                    dest.path(),
                    TreeDownloadOptions::default(),
                    &CurrentDeltaSyncBridge,
                    &mut CollectingSink::default(),
                )
                .await
                .unwrap_err();
            assert_eq!(
                err.kind,
                crate::aerorsync::types::AerorsyncErrorKind::IllegalStateTransition
            );
        }

        /// CodeRabbit on #1648 (review 6422015136, architecture): the tree
        /// writer took `<name>.aerotmp` and reused a file already there as a
        /// stale temporary. In a tree the peer names every file, so that
        /// name can be an entry this download already landed (past 244
        /// bytes the name is cut and hashed, and the cut one can sort
        /// first) or a file of the user's: it was emptied and renamed over
        /// the target, and the earlier row still said Committed. The
        /// temporary is now one the writer creates, and every file stays.
        #[tokio::test]
        async fn a_tree_temporary_never_claims_an_existing_file() {
            use crate::aerorsync::streaming_writer::temp_sibling;
            // 245 bytes: the old temporary of this name is cut and hashed.
            let target = format!("{}{}", "a".repeat(211), "\u{e9}".repeat(17));
            let old_temp = temp_sibling(std::path::Path::new(&target), ".aerotmp")
                .to_str()
                .expect("utf-8")
                .to_string();
            let files: Vec<(String, Vec<u8>)> = vec![
                (
                    old_temp.clone(),
                    b"an entry named like the old temporary".to_vec(),
                ),
                (target.clone(), b"the entry that temporary was for".to_vec()),
                ("user.bin".to_string(), b"downloaded".to_vec()),
            ];
            let entries: Vec<FileListEntry> = files.iter().map(|(p, c)| file_entry(p, c)).collect();
            let ndx = noinc_ndx(&entries);
            assert!(
                ndx[old_temp.as_bytes()] < ndx[target.as_bytes()],
                "the cut name is served first"
            );
            let dest = tempfile::tempdir().unwrap();
            std::fs::write(dest.path().join("user.bin.aerotmp"), b"the user's own file").unwrap();
            let by_name = files.clone();
            let events = noinc_walk_events(
                &entries,
                |_| true,
                move |p| by_name.iter().find(|(n, _)| n == p).unwrap().1.clone(),
            );
            let s = run_session_in(false, events, 3, dest).await;
            let outcome = s.outcome.expect("the session completes");
            for (name, content) in &files {
                assert_eq!(row(&outcome, ndx[name.as_bytes()]), EntryResult::Committed);
                assert_eq!(
                    std::fs::read(s.dest.path().join(name)).unwrap(),
                    *content,
                    "{name} keeps the bytes it was sent"
                );
            }
            assert_eq!(
                std::fs::read(s.dest.path().join("user.bin.aerotmp")).unwrap(),
                b"the user's own file"
            );
            let mut left: Vec<String> = std::fs::read_dir(s.dest.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort();
            let mut expected: Vec<String> = files.iter().map(|(n, _)| n.clone()).collect();
            expected.push("user.bin.aerotmp".to_string());
            expected.sort();
            assert_eq!(left, expected, "no temporary is left behind");
        }

        /// Round 11 internal review: a child's parent is held through a
        /// handle, which must not need a right that writing by path did not.
        /// A directory that can be written and searched but not listed
        /// (0333, as a drop directory) still takes its child, as before. Where
        /// the system has a search-only open (`O_PATH` on Linux, `O_SEARCH`
        /// on Apple systems and FreeBSD), which is where the handle needs no
        /// read right.
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "freebsd"))]
        #[tokio::test]
        async fn a_directory_that_cannot_be_listed_still_takes_its_child() {
            use std::os::unix::fs::PermissionsExt;
            let content = b"dropped".to_vec();
            let entries = vec![file_entry("drop/a.bin", &content)];
            let ndx = noinc_ndx(&entries)[b"drop/a.bin".as_slice()];
            let dest = tempfile::tempdir().unwrap();
            let drop_dir = dest.path().join("drop");
            std::fs::create_dir(&drop_dir).unwrap();
            std::fs::set_permissions(&drop_dir, std::fs::Permissions::from_mode(0o333)).unwrap();
            let sent = content.clone();
            let events = noinc_walk_events(&entries, |_| true, move |_| sent.clone());
            let s = run_session_in(false, events, 3, dest).await;
            let drop_dir = s.dest.path().join("drop");
            std::fs::set_permissions(&drop_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let outcome = s.outcome.expect("the session completes");
            assert_eq!(row(&outcome, ndx), EntryResult::Committed);
            assert_eq!(std::fs::read(drop_dir.join("a.bin")).unwrap(), content);
            assert_eq!(
                std::fs::read_dir(&drop_dir).unwrap().count(),
                1,
                "no temporary left"
            );
        }

        /// CodeRabbit on #1648 (review 6422015136, architecture): with
        /// metadata loss allowed, the writer's warnings were dropped
        /// (`Ok(_) => Committed`), while the single-file transport returns
        /// them. A file whose ACL the destination cannot take lands, and
        /// the loss is in the outcome.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_file_metadata_loss_the_options_allow_is_returned() {
            use crate::aerorsync::real_wire::{AclWireEntry, FileListAcls, RsyncAcl};
            let content = b"a file with an ACL".to_vec();
            let mut entry = file_entry("a.bin", &content);
            entry.acls = Some(FileListAcls {
                access: AclWireEntry::Literal(RsyncAcl::empty()),
                default: None,
            });
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes_meta(
                &[entry],
                false,
                true,
            ))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                file_answer(0, &content, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let dest = tempfile::tempdir().unwrap();
            let root = dest.path().to_path_buf();
            let meta = SessionMeta {
                negotiated_acls: true,
                opts: TreeDownloadOptions {
                    preserve_acls: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            crate::aerorsync::acl_fs::set_forced_enotsup(true);
            let s = run_session_meta(false, events, 3, dest, &root, "none", meta).await;
            crate::aerorsync::acl_fs::set_forced_enotsup(false);
            let outcome = s.outcome.expect("the session completes");
            assert_eq!(row(&outcome, 0), EntryResult::Committed);
            assert_eq!(std::fs::read(s.dest.path().join("a.bin")).unwrap(), content);
            assert!(
                outcome.warnings.iter().any(|w| w.contains("ENOTSUP")),
                "the loss is reported: {:?}",
                outcome.warnings
            );
        }

        /// A destination that carries POSIX ACLs and user xattrs, or `None`
        /// (with the reason printed) on a filesystem that does not.
        #[cfg(target_os = "linux")]
        fn acl_capable_dest() -> Option<tempfile::TempDir> {
            use posix_acl::{PosixACL, Qualifier, ACL_READ};
            use std::os::unix::fs::MetadataExt;
            let dest = tempfile::tempdir().unwrap();
            let uid = std::fs::metadata(dest.path()).unwrap().uid();
            let probe = dest.path().join("probe");
            std::fs::create_dir(&probe).unwrap();
            let mut acl = PosixACL::new(0o755);
            acl.set(Qualifier::User(uid), ACL_READ);
            let capable = acl.write_acl(&probe).is_ok()
                && PosixACL::new(0o755).write_default_acl(&probe).is_ok()
                && crate::aerorsync::xattr_fs::fs_supports_xattrs(dest.path());
            std::fs::remove_dir(&probe).unwrap();
            if !capable {
                eprintln!(
                    "SKIP: {} carries no POSIX ACLs or user xattrs",
                    dest.path().display()
                );
                return None;
            }
            Some(dest)
        }

        /// Directory `d` (mode 0755, mtime 1,000,000) with an access ACL
        /// naming `uid`, a default ACL, and a user xattr `value`; a value
        /// past the inline limit rides out of band.
        #[cfg(target_os = "linux")]
        fn dir_with_metadata(uid: u32, value: &[u8]) -> FileListEntry {
            use crate::aerorsync::real_wire::{
                AclNamedEntry, AclPrincipal, AclWireEntry, FileListAcls, RsyncAcl, XattrPair,
                XattrWireEntry,
            };
            let mut d = timed(dir_entry("d"), 1_000_000);
            // The group bits are the mask, as a sender's stat reports them
            // for a file with an extended ACL.
            d.mode = 0o040755;
            d.acls = Some(FileListAcls {
                // Stripped, as a sender sends an access ACL: the object
                // entries come back from the mode.
                access: AclWireEntry::Literal(RsyncAcl {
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
                default: Some(AclWireEntry::Literal(RsyncAcl {
                    user_obj: Some(7),
                    group_obj: Some(5),
                    mask_obj: None,
                    other_obj: Some(0),
                    names: Vec::new(),
                })),
            });
            d.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair::inline(
                "user.tag",
                value.to_vec(),
            )]));
            d
        }

        #[cfg(target_os = "linux")]
        async fn run_dir_metadata(
            dest: tempfile::TempDir,
            entry: FileListEntry,
            opts: TreeDownloadOptions,
        ) -> Session {
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes_meta(
                &[entry],
                true,
                true,
            ))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.extend(closing_events(0, false, &mut ns));
            let root = dest.path().to_path_buf();
            let meta = SessionMeta {
                negotiated_xattrs: true,
                negotiated_acls: true,
                opts,
                public_entry: false,
                end: None,
            };
            run_session_meta(false, events, 3, dest, &root, "none", meta).await
        }

        /// CodeRabbit on #1648 (review 6422015136, tree_driver.rs:1839-1846
        /// and the architecture note): a directory's resolved ACLs and
        /// xattrs never reached it, and its row said Committed even with
        /// `fail_on_metadata_loss`. They are applied in the final pass,
        /// once the session has completed (review 6422950006), xattrs
        /// before ACLs as in rsync's `set_file_attrs`, and checked on the
        /// filesystem; with preservation off only the mode and the time
        /// are applied, as before.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_directory_gets_the_acls_and_xattrs_it_asks_for() {
            use posix_acl::{PosixACL, Qualifier, ACL_EXECUTE, ACL_READ, ACL_WRITE};
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            for preserve in [true, false] {
                let Some(dest) = acl_capable_dest() else {
                    return;
                };
                let uid = std::fs::metadata(dest.path()).unwrap().uid();
                let opts = TreeDownloadOptions {
                    preserve_acls: preserve,
                    preserve_xattrs: preserve,
                    fail_on_metadata_loss: true,
                    ..Default::default()
                };
                let s = run_dir_metadata(dest, dir_with_metadata(uid, b"tag"), opts).await;
                let outcome = s.outcome.expect("the session completes");
                let dir = s.dest.path().join("d");
                assert_eq!(
                    row(&outcome, 0),
                    EntryResult::Committed,
                    "preserve={preserve}"
                );
                assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
                let named = PosixACL::read_acl(&dir).unwrap().get(Qualifier::User(uid));
                let default = PosixACL::read_default_acl(&dir).unwrap();
                let xattrs = crate::aerorsync::xattr_fs::read_user_xattrs(&dir).unwrap_or_default();
                let tagged = xattrs
                    .iter()
                    .any(|p| p.name == "user.tag" && p.datum.bytes() == Some(b"tag".as_slice()));
                if preserve {
                    assert_eq!(named, Some(ACL_READ | ACL_EXECUTE), "the access ACL");
                    assert_eq!(
                        default.get(Qualifier::UserObj),
                        Some(ACL_READ | ACL_WRITE | ACL_EXECUTE),
                        "the default ACL"
                    );
                    assert_eq!(default.get(Qualifier::Other), Some(0), "the default ACL");
                    assert!(tagged, "the xattr: {xattrs:?}");
                } else {
                    assert_eq!(named, None);
                    assert!(default.entries().is_empty());
                    assert!(!tagged);
                }
                let md = std::fs::metadata(&dir).unwrap();
                assert_eq!(
                    md.permissions().mode() & 0o777,
                    0o755,
                    "preserve={preserve}"
                );
                assert_eq!(md.mtime(), 1_000_000, "preserve={preserve}");
            }
        }

        /// CodeRabbit on #1648 (review 6422015136, tree_driver.rs:1839-1846):
        /// directory metadata the destination cannot take, or that never
        /// arrives (an xattr value sent out of band, which a tree download
        /// does not request for a directory), fails the row with
        /// `fail_on_metadata_loss` and is a warning without it. Either way
        /// the directory is there with its mode and time.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn directory_metadata_loss_follows_the_strict_option() {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            // ENOTSUP from the ACL writes; a 100-byte xattr rides out of band.
            for (case, forced, value) in [
                ("acl", true, b"tag".to_vec()),
                ("oob xattr", false, vec![b'v'; 100]),
            ] {
                for strict in [true, false] {
                    let dest = tempfile::tempdir().unwrap();
                    let opts = TreeDownloadOptions {
                        preserve_acls: forced,
                        preserve_xattrs: !forced,
                        fail_on_metadata_loss: strict,
                        ..Default::default()
                    };
                    crate::aerorsync::acl_fs::set_forced_enotsup(forced);
                    let s = run_dir_metadata(dest, dir_with_metadata(0, &value), opts).await;
                    crate::aerorsync::acl_fs::set_forced_enotsup(false);
                    let outcome = s.outcome.expect("the session completes");
                    let want = if strict {
                        EntryResult::Failed(EntryFailure::MetadataNotApplied)
                    } else {
                        EntryResult::Committed
                    };
                    assert_eq!(row(&outcome, 0), want, "{case} strict={strict}");
                    let needle = if forced { "ENOTSUP" } else { "out of band" };
                    assert_eq!(
                        outcome.warnings.iter().any(|w| w.contains(needle)),
                        !strict,
                        "{case} strict={strict}: {:?}",
                        outcome.warnings
                    );
                    let md = std::fs::metadata(s.dest.path().join("d")).unwrap();
                    assert_eq!(md.permissions().mode() & 0o777, 0o755, "{case}");
                    assert_eq!(md.mtime(), 1_000_000, "{case}");
                }
            }
        }

        /// CodeRabbit on #1648 (review 6422015136, tree_driver.rs:1104-1118):
        /// a directory replaced at its path while the walk went on got the
        /// downloaded mode and time on the replacement, and its row said
        /// Committed. The deferred pass applies them through a handle on
        /// the directory this download prepared, only if the path still
        /// names it; otherwise the row is `DirectoryReplaced` and the
        /// replacement, a directory or a link, is left as it is.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_directory_replaced_before_its_deferred_pass_is_left_alone() {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let x = b"inside the prepared directory".to_vec();
            let z = b"after the replacement".to_vec();
            for replacement in ["directory", "symlink"] {
                let dest = tempfile::tempdir().unwrap();
                let root = dest.path().to_path_buf();
                let mut d = timed(dir_entry("d"), 1_000_000);
                d.mode = 0o040500;
                // `e/z` is served after `d/x` (files sort before the
                // directories of their level, `f_name_cmp`).
                let entries = [
                    d,
                    timed(file_entry("d/x", &x), 0),
                    timed(dir_entry("e"), 0),
                    timed(file_entry("e/z", &z), 0),
                ];
                let ndx = noinc_ndx(&entries);
                let at_ndx = |p: &str| ndx[p.as_bytes()];
                assert_eq!(
                    [at_ndx("d"), at_ndx("d/x"), at_ndx("e"), at_ndx("e/z")],
                    [0, 1, 2, 3]
                );
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&entries))];
                events.push(ReplayEvent::ItemAnswer(
                    0,
                    echo(0, DIR_ITEM_IFLAGS, &mut ns),
                ));
                events.push(ReplayEvent::ItemAnswer(1, file_answer(1, &x, &mut ns)));
                events.push(ReplayEvent::ItemAnswer(
                    2,
                    echo(2, DIR_ITEM_IFLAGS, &mut ns),
                ));
                let (at, moved, other) = (root.join("d"), root.join("d.moved"), root.join("other"));
                events.push(ReplayEvent::Act(
                    3,
                    LocalAct(Box::new(move || {
                        std::fs::rename(&at, &moved).unwrap();
                        if replacement == "directory" {
                            std::fs::create_dir(&at).unwrap();
                        } else {
                            std::fs::create_dir(&other).unwrap();
                            std::os::unix::fs::symlink(&other, &at).unwrap();
                        }
                    })),
                ));
                events.push(ReplayEvent::ItemAnswer(3, file_answer(3, &z, &mut ns)));
                events.extend(closing_events((x.len() + z.len()) as i64, false, &mut ns));
                let s = run_session_at(false, events, 3, dest, &root, "none").await;
                let outcome = s.outcome.expect("the session completes");
                assert_eq!(
                    row(&outcome, 0),
                    EntryResult::Failed(EntryFailure::DirectoryReplaced),
                    "{replacement}"
                );
                for n in 1..=3 {
                    assert_eq!(row(&outcome, n), EntryResult::Committed, "{replacement}");
                }
                let now = if replacement == "directory" {
                    root.join("d")
                } else {
                    root.join("other")
                };
                for (what, path) in [
                    ("what is there now", now),
                    ("the moved one", root.join("d.moved")),
                ] {
                    let md = std::fs::metadata(&path).unwrap();
                    assert_ne!(
                        md.permissions().mode() & 0o777,
                        0o500,
                        "{replacement}: {what}"
                    );
                    assert_ne!(md.mtime(), 1_000_000, "{replacement}: {what}");
                }
                assert_eq!(std::fs::read(root.join("d.moved/x")).unwrap(), x);
            }
        }

        /// CodeRabbit on #1648 (review 6422015136, tree_driver.rs:1833-1837):
        /// an existing read-only directory is widened so its children can
        /// be written, and a walk that failed before the deferred pass left
        /// it widened. It gets its own mode back.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_failed_walk_gives_a_widened_directory_its_mode_back() {
            use std::os::unix::fs::PermissionsExt;
            let dest = tempfile::tempdir().unwrap();
            let dir = dest.path().join("ro");
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let mut ro = dir_entry("ro");
            ro.mode = 0o040555;
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                ro,
                file_entry("ro/a.bin", b"never lands"),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            // The answer names another file than the one requested.
            events.push(ReplayEvent::ItemAnswer(
                1,
                echo(0, TRANSFER_IFLAGS, &mut ns),
            ));
            let s = run_session_in(false, events, 3, dest).await;
            assert!(s.outcome.is_err(), "the walk fails on the wrong answer");
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(mode, 0o555, "the directory has its own mode back");
        }

        /// The alias walk: directories `D` and `d` with files under both,
        /// two files and (with `symlinks`) two links whose names differ in
        /// case. On a destination that folds case the second name of each
        /// pair names the first one's object: it fails `Alias` before
        /// anything of it is requested or written, everything under `d`
        /// fails with it, and the first keeps its bytes. On one that does
        /// not fold, every entry lands.
        async fn alias_scenario(dest: tempfile::TempDir, folds: bool, symlinks: bool) {
            let mut entries = vec![dir_entry("D"), dir_entry("d")];
            for path in ["D/x", "Report.txt", "d/x", "d/y", "report.txt"] {
                entries.push(file_entry(path, path.as_bytes()));
            }
            if symlinks {
                entries.push(symlink_entry("L", "D"));
                entries.push(symlink_entry("l", "D"));
            }
            let ndx = noinc_ndx(&entries);
            let first = |path: &str| -> Option<&'static str> {
                if !folds {
                    return None;
                }
                match path {
                    "d" | "d/x" | "d/y" => Some("D"),
                    "report.txt" => Some("Report.txt"),
                    "l" => Some("L"),
                    _ => None,
                }
            };
            let events =
                noinc_walk_events(&entries, |p| first(p).is_none(), |p| p.as_bytes().to_vec());
            let root = dest.path().to_path_buf();
            let s = run_session_at(false, events, 3, dest, &root, "none").await;
            let outcome = s.outcome.expect("the session completes");
            for e in &entries {
                let path = std::str::from_utf8(&e.path).unwrap();
                let want = match first(path) {
                    Some(of) => EntryResult::Failed(EntryFailure::Alias {
                        of: ndx[of.as_bytes()],
                    }),
                    None => EntryResult::Committed,
                };
                assert_eq!(row(&outcome, ndx[&e.path]), want, "{path} folds={folds}");
            }
            for path in ["D/x", "Report.txt"] {
                assert_eq!(std::fs::read(root.join(path)).unwrap(), path.as_bytes());
            }
            let names = |dir: &std::path::Path| {
                let mut v: Vec<String> = std::fs::read_dir(dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                v.sort();
                v
            };
            if folds {
                assert_eq!(names(&root.join("D")), ["x"], "nothing of d landed in D");
            } else {
                for path in ["d/x", "d/y", "report.txt"] {
                    assert_eq!(std::fs::read(root.join(path)).unwrap(), path.as_bytes());
                }
            }
            let _ = s;
        }

        /// CodeRabbit on #1648 (review 6422015136, tree_driver.rs:1499-1505):
        /// on a case-insensitive destination `Report.txt` and `report.txt`
        /// name one local file, and the second download replaced the first
        /// while both rows said Committed. The destination's own answer
        /// decides: on this host's temporary folder (case-insensitive on
        /// the Windows and macOS runners, case-sensitive on Linux) the
        /// second name fails `Alias`, or both land.
        #[tokio::test]
        async fn two_remote_names_for_one_local_object_land_once() {
            let dest = tempfile::tempdir().unwrap();
            std::fs::write(dest.path().join("Probe"), b"").unwrap();
            let folds = dest.path().join("probe").exists();
            std::fs::remove_file(dest.path().join("Probe")).unwrap();
            alias_scenario(dest, folds, cfg!(unix)).await;
        }

        /// [`two_remote_names_for_one_local_object_land_once`] on a
        /// destination that folds case on Linux too: a casefolded tmpfs in
        /// a user namespace, where the kernel allows one (it runs this test
        /// again in there); elsewhere it says why it is skipped. The run in
        /// there is bounded (`timeout`, exit 124), so a child that hangs
        /// fails this test with its output instead of hanging the suite.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn aliases_are_refused_on_a_casefolded_destination() {
            const ENV: &str = "AERORSYNC_CASEFOLD_DIR";
            if let Some(dir) = std::env::var_os(ENV) {
                let dest = tempfile::tempdir_in(&dir).unwrap();
                std::fs::write(dest.path().join("Probe"), b"").unwrap();
                assert!(
                    dest.path().join("probe").exists(),
                    "the destination folds case"
                );
                std::fs::remove_file(dest.path().join("Probe")).unwrap();
                alias_scenario(dest, true, true).await;
                return;
            }
            let name = format!(
                "{}::aliases_are_refused_on_a_casefolded_destination",
                module_path!().split_once("::").map_or("", |(_, rest)| rest)
            );
            let mnt = tempfile::tempdir().unwrap();
            let script = r#"mount -t tmpfs -o casefold tmpfs "$1" && mkdir "$1/cf" && chattr +F "$1/cf" || exit 77
AERORSYNC_CASEFOLD_DIR="$1/cf" exec timeout -k 5 120 "$2" --exact "$3" --nocapture --test-threads=1"#;
            let run = std::process::Command::new("unshare")
                .args(["-rm", "sh", "-c", script, "sh"])
                .arg(mnt.path())
                .arg(std::env::current_exe().unwrap())
                .arg(&name)
                .output();
            let out = match run {
                Ok(out) => out,
                Err(e) => {
                    eprintln!("SKIP: unshare is not available here: {e}");
                    return;
                }
            };
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if out.status.code() == Some(77) || text.starts_with("unshare:") {
                eprintln!("SKIP: no casefolded tmpfs in a user namespace here: {text}");
                return;
            }
            assert!(out.status.success(), "{text}");
            assert!(text.contains("1 passed"), "the scenario ran: {text}");
        }

        /// Independent review of round 8 (x3): a failed identity read was
        /// taken for a name nothing is at, so on a destination that folds
        /// case `report.txt` could land on `Report.txt` unchecked when the
        /// read after the first commit, or the check of the second name,
        /// failed. Either failure now stops the walk before the second
        /// name is opened, and the first file keeps its bytes.
        #[tokio::test]
        async fn a_failed_identity_read_stops_the_walk_before_the_next_entry() {
            // Report.txt answers its check (one read), then fails its record;
            // report.txt fails its own check.
            for (faulty, after) in [("Report.txt", 1usize), ("report.txt", 0)] {
                let dest = tempfile::tempdir().unwrap();
                let root = dest.path().to_path_buf();
                crate::aerorsync::tree_driver::fail_identity_reads_of(&root.join(faulty), after);
                let entries: Vec<_> = ["Report.txt", "report.txt"]
                    .into_iter()
                    .map(|p| file_entry(p, p.as_bytes()))
                    .collect();
                let ndx = noinc_ndx(&entries);
                assert_eq!(
                    (ndx[b"Report.txt".as_slice()], ndx[b"report.txt".as_slice()]),
                    (0, 1)
                );
                let events =
                    noinc_walk_events(&entries, |p| p == "Report.txt", |p| p.as_bytes().to_vec());
                let s = run_session_at(false, events, 3, dest, &root, "none").await;
                let err = s.outcome.expect_err("the walk stops");
                assert!(
                    format!("{err:?}").contains("injected identity read failure"),
                    "{faulty}: {err:?}"
                );
                assert_eq!(
                    std::fs::read(root.join("Report.txt")).unwrap(),
                    b"Report.txt",
                    "{faulty}"
                );
                let names: Vec<_> = std::fs::read_dir(&root)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                assert_eq!(names, ["Report.txt"], "{faulty}: nothing else was opened");
            }
        }

        /// CodeRabbit CLI on #1648: when the last NDX_DONE echo and the
        /// summary arrive in one MSG_DATA frame, the summary bytes the echo
        /// loop left unread must reach the summary reader; the session used
        /// to wait for a frame that never came. Separate frames still work.
        #[tokio::test]
        async fn a_summary_sharing_the_last_echo_frame_is_read() {
            let content = b"one file".to_vec();
            for coalesce in [true, false] {
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[file_entry(
                    "a.bin", &content,
                )]))];
                events.push(ReplayEvent::ItemAnswer(
                    0,
                    file_answer(0, &content, &mut ns),
                ));
                events.extend(closing_events(content.len() as i64, coalesce, &mut ns));
                let s = run_session(false, events, 3).await;
                let outcome = s
                    .outcome
                    .unwrap_or_else(|e| panic!("coalesce={coalesce}: {e:?}"));
                assert_eq!(row(&outcome, 0), EntryResult::Committed);
                assert_eq!(outcome.summary.total_size, content.len() as i64);
                assert_eq!(std::fs::read(s.dest.path().join("a.bin")).unwrap(), content);
            }
        }

        /// CodeRabbit CLI on #1648: data that rebuilds a file of another
        /// size than the list announced, with a trailer that matches it,
        /// was published as Committed. It now fails that entry and the old
        /// local file stays.
        #[tokio::test]
        async fn a_file_rebuilt_at_another_size_is_not_published() {
            let announced = b"eight by".to_vec();
            let sent = b"six by".to_vec();
            let dest = tempfile::tempdir().unwrap();
            std::fs::write(dest.path().join("a.bin"), b"old").unwrap();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[file_entry(
                "a.bin", &announced,
            )]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                file_answer_over(0, b"old".len(), &sent, &mut ns),
            ));
            events.extend(closing_events(announced.len() as i64, false, &mut ns));
            let s = run_session_in(false, events, 3, dest).await;
            let outcome = s.outcome.expect("the session goes on past the entry");
            assert_eq!(
                row(&outcome, 0),
                EntryResult::Failed(EntryFailure::SizeMismatch {
                    announced: 8,
                    received: 6
                })
            );
            assert_eq!(std::fs::read(s.dest.path().join("a.bin")).unwrap(), b"old");
        }

        /// Independent review of B3a: a read-only directory used to get its
        /// mode as soon as it was created, so its own children could not be
        /// written. It is created with the owner's rwx bits, its child
        /// lands, and its real mode is applied at the end.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_read_only_directory_still_receives_its_children() {
            use std::os::unix::fs::PermissionsExt;
            let content = b"inside a read-only directory".to_vec();
            let mut ro = dir_entry("ro");
            ro.mode = 0o040555;
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                ro,
                file_entry("ro/a.bin", &content),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::ItemAnswer(
                1,
                file_answer(1, &content, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session(false, events, 3).await;
            let outcome = s.outcome.expect("the session completes");
            let dir = s.dest.path().join("ro");
            assert_eq!(row(&outcome, 0), EntryResult::Committed);
            assert_eq!(row(&outcome, 1), EntryResult::Committed);
            assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), content);
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o555
            );
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// Independent review of B3a: the walk checks every symlink target
        /// before creating the link. A target that climbs after a name
        /// (the chained class of CVE-2024-12088) fails that entry and no
        /// link is made; a safe one lands next to it.
        #[cfg(unix)]
        #[tokio::test]
        async fn an_unsafe_symlink_target_fails_its_entry_only() {
            let link = |path: &str, target: &str| {
                let mut e = file_entry(path, b"");
                e.mode = 0o120777;
                e.checksum = Vec::new();
                e.size = target.len() as i64;
                e.symlink_target = Some(target.as_bytes().to_vec());
                e
            };
            let bad = "up/../../outside";
            let good = "target";
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                link("a", bad),
                link("b", good),
            ]))];
            events.extend(closing_events(
                (bad.len() + good.len()) as i64,
                false,
                &mut ns,
            ));
            let s = run_session(false, events, 3).await;
            let outcome = s.outcome.expect("the session goes on past the entry");
            assert_eq!(
                row(&outcome, 0),
                EntryResult::Failed(EntryFailure::UnsafeSymlink)
            );
            assert_eq!(row(&outcome, 1), EntryResult::Committed);
            assert!(std::fs::symlink_metadata(s.dest.path().join("a")).is_err());
            assert_eq!(
                std::fs::read_link(s.dest.path().join("b")).unwrap(),
                std::path::Path::new(good)
            );
        }

        /// Independent review of B3a: the delta was held whole and decoded
        /// again from its start on every frame. What it builds is now
        /// counted as it is decoded, and a sender whose file grew after the
        /// list (rsync sends the size it reads now, `sender.c` `map_file`)
        /// fails that entry only, as rsync's own receiver would go on: the
        /// stream is read to its end and the next file still lands.
        #[tokio::test]
        async fn a_file_grown_on_the_sender_fails_only_its_entry() {
            let announced = b"four".to_vec();
            let sent = b"four and far more than four".to_vec();
            let other = b"the next file".to_vec();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                file_entry("a.bin", &announced),
                file_entry("b.bin", &other),
            ]))];
            events.push(ReplayEvent::ItemAnswer(0, file_answer(0, &sent, &mut ns)));
            events.push(ReplayEvent::ItemAnswer(1, file_answer(1, &other, &mut ns)));
            events.extend(closing_events(
                (announced.len() + other.len()) as i64,
                false,
                &mut ns,
            ));
            let s = run_session(false, events, 3).await;
            let outcome = s.outcome.expect("the session goes on past the entry");
            assert_eq!(
                row(&outcome, 0),
                EntryResult::Failed(EntryFailure::SizeMismatch {
                    announced: announced.len() as i64,
                    received: sent.len() as u64,
                })
            );
            assert_eq!(row(&outcome, 1), EntryResult::Committed);
            assert!(!s.dest.path().join("a.bin").exists());
            assert_eq!(std::fs::read(s.dest.path().join("b.bin")).unwrap(), other);
        }

        /// Independent review of B3a: `NDX_DEL_STATS` was taken for the end
        /// of the list, so its five counters were then read as indexes. A
        /// sender only echoes the receiver's own, which this receiver
        /// never sends: the session stops.
        #[tokio::test]
        async fn an_unsolicited_del_stats_stops_the_session() {
            let content = b"one file".to_vec();
            let mut ns = NdxState::default();
            let mut del_stats = encode_ndx(crate::aerorsync::real_wire::NDX_DEL_STATS, &mut ns);
            for _ in 0..5 {
                del_stats.extend_from_slice(&crate::aerorsync::real_wire::encode_varint(0));
            }
            let events = vec![
                ReplayEvent::List(noinc_list_bytes(&[file_entry("a.bin", &content)])),
                ReplayEvent::Marker(del_stats),
            ];
            let s = run_session(false, events, 0).await;
            let err = s.outcome.expect_err("the session must stop");
            assert!(
                err.to_string()
                    .contains("NDX_DEL_STATS echoed to a receiver that sent none"),
                "{err}"
            );
        }

        /// Independent review of B3a: a second download where the remote
        /// turned a symlink into a directory with children. The local link
        /// used to fail its row and stop the session at the first child;
        /// it is replaced (never followed, so its target is untouched) and
        /// the child lands in the new directory.
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        #[tokio::test]
        async fn a_local_symlink_where_the_list_has_a_directory_is_replaced() {
            let content = b"child of the new directory".to_vec();
            let dest = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), dest.path().join("d")).unwrap();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                dir_entry("d"),
                file_entry("d/a.bin", &content),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::ItemAnswer(
                1,
                file_answer(1, &content, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session_in(false, events, 3, dest).await;
            let outcome = s.outcome.expect("the session completes");
            let d = s.dest.path().join("d");
            assert_eq!(row(&outcome, 0), EntryResult::Committed);
            assert_eq!(row(&outcome, 1), EntryResult::Committed);
            assert!(std::fs::symlink_metadata(&d).unwrap().is_dir());
            assert_eq!(std::fs::read(d.join("a.bin")).unwrap(), content);
            assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        }

        /// CodeRabbit on #1648 (review 6427317053, architecture): a local
        /// link where the list has a directory was removed before the mkdir
        /// that replaces it, so a failed mkdir lost the link. It is moved
        /// into a directory made for it, under a name `mkdir` takes only if
        /// free, so nothing already there is overwritten (a file holds the
        /// first candidate name here). When the mkdir fails it is put back
        /// by a rename that never replaces what took the name; when that
        /// is not possible (the name taken, or the move refused)
        /// it stays parked and a warning names it. Either way the entry
        /// fails and its child is never requested. Onda's review of round
        /// 11 (o2): the move into that directory replaced a `link` made in
        /// it meanwhile. The move refuses to replace: here a `link` is put
        /// in the second candidate right after it is made, and is left
        /// there, with the link parked under the third. Where the system
        /// has a rename that refuses to replace (Linux, Android, Apple).
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        #[tokio::test]
        async fn a_link_a_directory_cannot_replace_is_kept() {
            use crate::aerorsync::tree_driver::{
                on_prepare, PrepareStage, FAIL_LINK_MKDIR, FAIL_LINK_RESTORE,
                FAIL_PARKED_DIR_REMOVE,
            };
            let first = format!(".aerorsync-aside-{}-0", std::process::id());
            let filled = format!(".aerorsync-aside-{}-1", std::process::id());
            let used = format!(".aerorsync-aside-{}-2", std::process::id());
            for case in ["free", "taken", "not restored", "restored, directory left"] {
                let content = b"child of the new directory".to_vec();
                let dest = tempfile::tempdir().unwrap();
                let elsewhere = tempfile::tempdir().unwrap();
                std::fs::write(dest.path().join(&first), b"sentinel").unwrap();
                let d = dest.path().join("d");
                std::os::unix::fs::symlink(elsewhere.path(), &d).unwrap();
                let at = d.clone();
                let in_the_aside = dest.path().join(&filled).join("link");
                let mut made = 0;
                on_prepare(&d, move |stage| {
                    if stage == PrepareStage::AsideMade {
                        made += 1;
                        if made == 1 {
                            std::fs::write(&in_the_aside, b"made in the aside").unwrap();
                        }
                    }
                    if stage == PrepareStage::LinkAside {
                        match case {
                            // Something else takes the name: the mkdir fails.
                            "taken" => std::fs::write(&at, b"in the way").unwrap(),
                            "free" => FAIL_LINK_MKDIR.with(|f| f.set(true)),
                            "restored, directory left" => {
                                FAIL_LINK_MKDIR.with(|f| f.set(true));
                                FAIL_PARKED_DIR_REMOVE.with(|f| f.set(true));
                            }
                            _ => {
                                FAIL_LINK_MKDIR.with(|f| f.set(true));
                                FAIL_LINK_RESTORE.with(|f| f.set(true));
                            }
                        }
                    }
                });
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                    dir_entry("d"),
                    file_entry("d/a.bin", &content),
                ]))];
                events.push(ReplayEvent::ItemAnswer(
                    0,
                    echo(0, DIR_ITEM_IFLAGS, &mut ns),
                ));
                events.extend(closing_events(content.len() as i64, false, &mut ns));
                let s = run_session_in(false, events, 3, dest).await;
                let outcome = s.outcome.expect("the session completes");
                assert_eq!(
                    row(&outcome, 0),
                    EntryResult::Failed(EntryFailure::LocalIo),
                    "{case}"
                );
                assert_eq!(
                    row(&outcome, 1),
                    EntryResult::Failed(EntryFailure::LocalIo),
                    "{case}"
                );
                assert!(
                    requests_for(&s.outbound, 1).is_empty(),
                    "{case}: never requested"
                );
                assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
                assert_eq!(
                    std::fs::read(s.dest.path().join(&first)).unwrap(),
                    b"sentinel",
                    "{case}: the first candidate name is left as it is"
                );
                assert_eq!(
                    std::fs::read(s.dest.path().join(&filled).join("link")).unwrap(),
                    b"made in the aside",
                    "{case}: what was put in the aside meanwhile is never replaced"
                );
                let parked = s.dest.path().join(&used).join("link");
                if case == "free" {
                    assert_eq!(std::fs::read_link(&d).unwrap(), elsewhere.path());
                    let mut want = vec![
                        std::ffi::OsString::from(&first),
                        std::ffi::OsString::from(&filled),
                        "d".into(),
                    ];
                    want.sort();
                    assert_eq!(names_in(s.dest.path()), want, "nothing parked is left");
                    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
                    continue;
                }
                // Internal review of the merge with main: the empty
                // directory a put-back link leaves was removed without a
                // word when the removal failed.
                if case == "restored, directory left" {
                    assert_eq!(std::fs::read_link(&d).unwrap(), elsewhere.path());
                    let left = s.dest.path().join(&used);
                    assert!(left.is_dir(), "{case}: the directory is left");
                    assert_eq!(std::fs::read_dir(&left).unwrap().count(), 0, "{case}");
                    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
                    assert!(
                        outcome.warnings[0].contains("could not be removed")
                            && outcome.warnings[0].contains(&used),
                        "{:?}",
                        outcome.warnings
                    );
                    continue;
                }
                if case == "taken" {
                    assert_eq!(std::fs::read(&d).unwrap(), b"in the way", "left as it is");
                } else {
                    assert!(std::fs::symlink_metadata(&d).is_err(), "not put back");
                }
                assert_eq!(
                    std::fs::read_link(&parked).unwrap(),
                    elsewhere.path(),
                    "{case}"
                );
                assert_eq!(outcome.warnings.len(), 1, "{case}: {:?}", outcome.warnings);
                assert!(
                    outcome.warnings[0].contains(&used),
                    "{case}: {:?}",
                    outcome.warnings
                );
            }
        }

        /// Onda's review of round 11 (o2b): the link was read as a symlink
        /// before it was moved aside, so an object that took its name in
        /// between was moved instead, and removed with the parked link once
        /// the directory replaced it. What is moved is checked against the
        /// link that was read (a symlink, same device and inode), and is
        /// put back by a rename that never replaces when it is not; when
        /// that cannot be done it is kept and a warning names it. The check
        /// is repeated before the cleanup: a parked link that changed after
        /// the move is kept, not removed. Here a regular file takes the
        /// link's place right before the move ("put back", "not put back"),
        /// or the parked link's place right before the mkdir ("changed
        /// while parked"); its content is never lost.
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        #[tokio::test]
        async fn an_object_that_takes_the_links_place_is_never_removed() {
            use crate::aerorsync::tree_driver::{on_prepare, PrepareStage, FAIL_LINK_RESTORE};
            let aside = format!(".aerorsync-aside-{}-0", std::process::id());
            for case in ["put back", "not put back", "changed while parked"] {
                let content = b"child of the new directory".to_vec();
                let dest = tempfile::tempdir().unwrap();
                let elsewhere = tempfile::tempdir().unwrap();
                let d = dest.path().join("d");
                std::os::unix::fs::symlink(elsewhere.path(), &d).unwrap();
                let at = d.clone();
                let parked_at = dest.path().join(&aside).join("link");
                on_prepare(&d, move |stage| match (case, stage) {
                    ("put back" | "not put back", PrepareStage::AsideMade) => {
                        std::fs::remove_file(&at).unwrap();
                        std::fs::write(&at, b"sentinel").unwrap();
                        if case == "not put back" {
                            FAIL_LINK_RESTORE.with(|f| f.set(true));
                        }
                    }
                    ("changed while parked", PrepareStage::LinkAside) => {
                        std::fs::remove_file(&parked_at).unwrap();
                        std::fs::write(&parked_at, b"sentinel").unwrap();
                    }
                    _ => {}
                });
                let committed = case == "changed while parked";
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                    dir_entry("d"),
                    file_entry("d/a.bin", &content),
                ]))];
                events.push(ReplayEvent::ItemAnswer(
                    0,
                    echo(0, DIR_ITEM_IFLAGS, &mut ns),
                ));
                if committed {
                    events.push(ReplayEvent::ItemAnswer(
                        1,
                        file_answer(1, &content, &mut ns),
                    ));
                }
                events.extend(closing_events(content.len() as i64, false, &mut ns));
                let s = run_session_in(false, events, 3, dest).await;
                let outcome = s.outcome.expect("the session completes");
                let d = s.dest.path().join("d");
                let parked = s.dest.path().join(&aside).join("link");
                assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
                if committed {
                    assert_eq!(row(&outcome, 0), EntryResult::Committed, "{case}");
                    assert_eq!(row(&outcome, 1), EntryResult::Committed, "{case}");
                    assert_eq!(std::fs::read(d.join("a.bin")).unwrap(), content);
                } else {
                    for i in 0..2 {
                        assert_eq!(
                            row(&outcome, i),
                            EntryResult::Failed(EntryFailure::LocalIo),
                            "{case}: row {i}"
                        );
                    }
                    assert!(
                        requests_for(&s.outbound, 1).is_empty(),
                        "{case}: never requested"
                    );
                }
                if case == "put back" {
                    assert_eq!(std::fs::read(&d).unwrap(), b"sentinel", "put back");
                    assert_eq!(names_in(s.dest.path()), vec![std::ffi::OsString::from("d")]);
                    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
                    continue;
                }
                if case == "not put back" {
                    assert!(std::fs::symlink_metadata(&d).is_err(), "not put back");
                }
                assert_eq!(std::fs::read(&parked).unwrap(), b"sentinel", "{case}: kept");
                assert_eq!(outcome.warnings.len(), 1, "{case}: {:?}", outcome.warnings);
                assert!(
                    outcome.warnings[0].contains(&aside),
                    "{case}: {:?}",
                    outcome.warnings
                );
            }
        }

        /// CodeRabbit on #1648 (review 6429761720, inline 4992595851): what
        /// takes `link`'s place between the last check and the removal was
        /// removed with it. No system removes a name only if it still names
        /// a given object, so the name is kept to this user: the aside
        /// directory is made 0700 and a parked link is removed only from a
        /// directory owned by this user with no group or other bits, checked
        /// on the held handle right before the removal (the new hook sits
        /// between that check and the removal). One opened to others meanwhile
        /// keeps the link, and a warning names it. Internal review of that
        /// fix: an aside that cannot be closed to others (a file system with
        /// fixed modes, simulated by a chmod right after its mkdir) leaves
        /// the link and says why; and the hook between the check and the
        /// removal shows the stated limit: what this same user puts at
        /// `link` there is removed, as the user could remove it anyway.
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        #[tokio::test]
        async fn a_parked_link_is_removed_only_where_only_its_owner_writes() {
            use crate::aerorsync::tree_driver::{
                on_prepare, PrepareStage, FAIL_PARKED_DIR_REMOVE, FAIL_PARKED_LINK_REMOVE,
            };
            use std::os::unix::fs::PermissionsExt;
            let aside = format!(".aerorsync-aside-{}-0", std::process::id());
            for case in [
                "owner only",
                "opened to others",
                "exposed when made",
                "exposed, directory left",
                "same user after the check",
                "link removal fails",
                "parking directory removal fails",
            ] {
                let content = b"child of the new directory".to_vec();
                let dest = tempfile::tempdir().unwrap();
                let elsewhere = tempfile::tempdir().unwrap();
                let d = dest.path().join("d");
                std::os::unix::fs::symlink(elsewhere.path(), &d).unwrap();
                let held = dest.path().join(&aside);
                let checked = std::sync::Arc::new(std::sync::Mutex::new(None));
                let seen = std::sync::Arc::clone(&checked);
                on_prepare(&d, move |stage| match stage {
                    PrepareStage::LinkAside if case == "opened to others" => {
                        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o755))
                            .unwrap();
                    }
                    PrepareStage::AsideMkdir if case.starts_with("exposed") => {
                        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o755))
                            .unwrap();
                        if case == "exposed, directory left" {
                            FAIL_PARKED_DIR_REMOVE.with(|f| f.set(true));
                        }
                    }
                    PrepareStage::ParkedChecked => {
                        let md = std::fs::metadata(&held).unwrap();
                        *seen.lock().unwrap() = Some(md.permissions().mode() & 0o777);
                        match case {
                            "link removal fails" => FAIL_PARKED_LINK_REMOVE.with(|f| f.set(true)),
                            "parking directory removal fails" => {
                                FAIL_PARKED_DIR_REMOVE.with(|f| f.set(true))
                            }
                            _ => {}
                        }
                        if case == "same user after the check" {
                            let sentinel = held.join("sentinel");
                            std::fs::write(&sentinel, b"put there after the check").unwrap();
                            std::fs::rename(&sentinel, held.join("link")).unwrap();
                        }
                    }
                    _ => {}
                });
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                    dir_entry("d"),
                    file_entry("d/a.bin", &content),
                ]))];
                events.push(ReplayEvent::ItemAnswer(
                    0,
                    echo(0, DIR_ITEM_IFLAGS, &mut ns),
                ));
                // An entry whose parent failed is never requested.
                if !case.starts_with("exposed") {
                    events.push(ReplayEvent::ItemAnswer(
                        1,
                        file_answer(1, &content, &mut ns),
                    ));
                }
                events.extend(closing_events(content.len() as i64, false, &mut ns));
                let s = run_session_in(false, events, 3, dest).await;
                let outcome = s.outcome.expect("the session completes");
                let d = s.dest.path().join("d");
                // Internal review of the merge with main: an exposed
                // directory that cannot be removed is named, not passed over.
                if case == "exposed, directory left" {
                    assert_eq!(
                        row(&outcome, 0),
                        EntryResult::Failed(EntryFailure::LocalIo),
                        "{case}"
                    );
                    assert_eq!(std::fs::read_link(&d).unwrap(), elsewhere.path(), "{case}");
                    assert!(s.dest.path().join(&aside).is_dir(), "{case}: left");
                    assert_eq!(outcome.warnings.len(), 2, "{:?}", outcome.warnings);
                    assert!(
                        outcome
                            .warnings
                            .iter()
                            .any(|w| w.contains("could not be removed") && w.contains(&aside)),
                        "{:?}",
                        outcome.warnings
                    );
                    assert!(
                        outcome
                            .warnings
                            .iter()
                            .any(|w| w.contains("not closed to other users")),
                        "{:?}",
                        outcome.warnings
                    );
                    continue;
                }
                if case == "exposed when made" {
                    assert_eq!(
                        row(&outcome, 0),
                        EntryResult::Failed(EntryFailure::LocalIo),
                        "{case}"
                    );
                    assert_eq!(std::fs::read_link(&d).unwrap(), elsewhere.path(), "{case}");
                    assert_eq!(names_in(s.dest.path()), vec![std::ffi::OsString::from("d")]);
                    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
                    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
                    assert!(
                        outcome.warnings[0].contains("not closed to other users"),
                        "{:?}",
                        outcome.warnings
                    );
                    continue;
                }
                assert_eq!(row(&outcome, 0), EntryResult::Committed, "{case}");
                assert_eq!(row(&outcome, 1), EntryResult::Committed, "{case}");
                assert_eq!(std::fs::read(d.join("a.bin")).unwrap(), content, "{case}");
                assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
                let parked = s.dest.path().join(&aside).join("link");
                if case == "owner only" || case == "same user after the check" {
                    assert_eq!(*checked.lock().unwrap(), Some(0o700), "checked at 0700");
                    assert_eq!(names_in(s.dest.path()), vec![std::ffi::OsString::from("d")]);
                    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
                    continue;
                }
                // Ally L2 on #1648: a removal that fails after the checks
                // was taken for a clean one and its warning dropped.
                if case == "link removal fails" {
                    assert_eq!(*checked.lock().unwrap(), Some(0o700), "{case}");
                    assert_eq!(std::fs::read_link(&parked).unwrap(), elsewhere.path());
                    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
                    assert!(
                        outcome.warnings[0].contains("the link could not be removed")
                            && outcome.warnings[0].contains(&aside),
                        "{:?}",
                        outcome.warnings
                    );
                    continue;
                }
                if case == "parking directory removal fails" {
                    assert_eq!(*checked.lock().unwrap(), Some(0o700), "{case}");
                    let held = s.dest.path().join(&aside);
                    assert!(held.is_dir(), "{case}: the parking directory is left");
                    assert_eq!(std::fs::read_dir(&held).unwrap().count(), 0, "{case}");
                    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
                    assert!(
                        outcome.warnings[0].contains("the link was removed")
                            && outcome.warnings[0].contains(&aside),
                        "{:?}",
                        outcome.warnings
                    );
                    continue;
                }
                assert_eq!(*checked.lock().unwrap(), None, "{case}: never removed");
                assert_eq!(std::fs::read_link(&parked).unwrap(), elsewhere.path());
                assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
                assert!(
                    outcome.warnings[0].contains(&aside),
                    "{:?}",
                    outcome.warnings
                );
            }
        }

        /// Onda's review of round 12 (A3): a widening that loses the setgid
        /// bit although it was predicted kept failed its entry but kept its
        /// identity, so the walk still requested and wrote the children,
        /// which took another group. Driven through the session: the child
        /// is never requested nor written, and the directory is back to its
        /// own mode (without the bit, which this user cannot give back).
        #[cfg(unix)]
        #[tokio::test]
        async fn a_directory_that_lost_its_setgid_gets_no_children() {
            use crate::aerorsync::tree_driver::{
                on_prepare, PrepareStage, CLEARS_SETGID, PREDICTS_SETGID_KEPT,
            };
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
            let content = b"would take another group".to_vec();
            let dest = tempfile::tempdir().unwrap();
            let d = dest.path().join("d");
            std::fs::create_dir(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o2555)).unwrap();
            if mode(&d) != 0o2555 {
                eprintln!("SKIP: {} does not keep a setgid bit", dest.path().display());
                return;
            }
            on_prepare(&d, |stage| {
                if stage == PrepareStage::BeforeOpen {
                    CLEARS_SETGID.with(|c| c.set(true));
                    PREDICTS_SETGID_KEPT.with(|c| c.set(true));
                }
            });
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                dir_entry("d"),
                file_entry("d/a.bin", &content),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session_in(false, events, 3, dest).await;
            let outcome = s.outcome.expect("the session completes");
            let d = s.dest.path().join("d");
            assert_eq!(row(&outcome, 0), EntryResult::Failed(EntryFailure::LocalIo));
            assert_eq!(row(&outcome, 1), EntryResult::Failed(EntryFailure::LocalIo));
            assert!(requests_for(&s.outbound, 1).is_empty(), "never requested");
            assert!(names_in(&d).is_empty(), "nothing written into it");
            assert_eq!(mode(&d), 0o0555, "its widening undone");
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|w| w.contains("took its setgid bit away")),
                "{:?}",
                outcome.warnings
            );
        }

        /// Onda's review of round 12 (A4): a widening that could not be read
        /// back kept its identity and left its undo to the walk's guard, so
        /// its children were still written, and a parent finalized at 0600
        /// kept the guard from reaching it at the end. Driven through the
        /// session: the child is never requested, and the directory has its
        /// own mode back although its parent ends without a search bit.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_widening_that_cannot_be_read_back_gets_no_children() {
            use crate::aerorsync::tree_driver::{on_prepare, PrepareStage, FAIL_WIDEN_READBACK};
            use std::os::unix::fs::PermissionsExt;
            let set = |p: &std::path::Path, m: u32| {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
            };
            let content = b"under an unread widening".to_vec();
            let dest = tempfile::tempdir().unwrap();
            let p = dest.path().join("p");
            let c = p.join("c");
            std::fs::create_dir_all(&c).unwrap();
            set(&p, 0o600);
            let refused = std::fs::read_dir(&c).is_err();
            set(&p, 0o755);
            if !refused {
                eprintln!(
                    "SKIP: a parent without its search bit does not stop the open here (root)"
                );
                return;
            }
            set(&c, 0o555);
            on_prepare(&c, |stage| {
                if stage == PrepareStage::BeforeOpen {
                    FAIL_WIDEN_READBACK.with(|f| f.set(true));
                }
            });
            let mut parent = dir_entry("p");
            parent.mode = 0o040600;
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                parent,
                dir_entry("p/c"),
                file_entry("p/c/a.bin", &content),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::ItemAnswer(
                1,
                echo(1, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session_in(false, events, 3, dest).await;
            let outcome = s.outcome.expect("the session completes");
            let (p, c) = (s.dest.path().join("p"), s.dest.path().join("p/c"));
            assert_eq!(row(&outcome, 1), EntryResult::Failed(EntryFailure::LocalIo));
            assert_eq!(row(&outcome, 2), EntryResult::Failed(EntryFailure::LocalIo));
            assert!(requests_for(&s.outbound, 2).is_empty(), "never requested");
            let parent_mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
            set(&p, 0o755);
            assert_eq!(parent_mode, 0o600, "the parent's final mode");
            assert_eq!(
                std::fs::metadata(&c).unwrap().permissions().mode() & 0o7777,
                0o555,
                "its widening undone before the parent was set"
            );
            assert!(names_in(&c).is_empty(), "nothing written into it");
        }

        /// Onda's review of round 11 (I1/A3): the parent check covered
        /// files and symlinks, but a child directory was still made by
        /// path, so a parent replaced after its preparation received the
        /// child directory, which then took its own children as the
        /// directory its entry prepared. A child directory is made through
        /// its verified parent too: with `d` replaced before `d/sub` is
        /// prepared, `d/sub` and `d/sub/a.bin` fail `DirectoryReplaced`,
        /// and neither the replacement nor the moved directory gets
        /// anything.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_child_directory_is_never_made_in_a_replaced_parent() {
            use crate::aerorsync::tree_driver::{on_prepare, PrepareStage};
            let content = b"two levels down".to_vec();
            let entries = [
                dir_entry("d"),
                dir_entry("d/sub"),
                file_entry("d/sub/a.bin", &content),
            ];
            let ndx = noinc_ndx(&entries);
            let at_ndx = |p: &str| ndx[p.as_bytes()];
            assert_eq!(
                [at_ndx("d"), at_ndx("d/sub"), at_ndx("d/sub/a.bin")],
                [0, 1, 2]
            );
            let dest = tempfile::tempdir().unwrap();
            let d = dest.path().join("d");
            let moved = dest.path().join("moved");
            let (at, to) = (d.clone(), moved.clone());
            on_prepare(&d, move |stage| {
                if stage == PrepareStage::AfterWiden {
                    std::fs::rename(&at, &to).unwrap();
                    std::fs::create_dir(&at).unwrap();
                }
            });
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&entries))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::ItemAnswer(
                1,
                echo(1, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session_in(false, events, 3, dest).await;
            let outcome = s.outcome.expect("the session completes");
            assert_eq!(
                row(&outcome, 1),
                EntryResult::Failed(EntryFailure::DirectoryReplaced)
            );
            assert_eq!(
                row(&outcome, 2),
                EntryResult::Failed(EntryFailure::DirectoryReplaced)
            );
            assert!(requests_for(&s.outbound, 2).is_empty(), "never requested");
            assert!(names_in(&d).is_empty(), "the replacement gets nothing");
            assert!(names_in(&moved).is_empty(), "nor does the moved directory");
        }

        /// CodeRabbit on #1648 (review 6427317053, inline 4990678989): a
        /// child was published by path, so a directory put at its parent's
        /// path while the sender answered received it over a file of its
        /// own. The parent is checked again right before the publish: the
        /// replacement and its file are left as they are, the prepared
        /// directory (moved) keeps no temporary, and with the parent
        /// unchanged the child lands as before.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_parent_replaced_while_its_child_is_answered_gets_nothing() {
            for replace in [false, true] {
                let content = b"child of the prepared directory".to_vec();
                let dest = tempfile::tempdir().unwrap();
                let d = dest.path().join("d");
                let moved = dest.path().join("moved");
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                    dir_entry("d"),
                    file_entry("d/a.bin", &content),
                ]))];
                events.push(ReplayEvent::ItemAnswer(
                    0,
                    echo(0, DIR_ITEM_IFLAGS, &mut ns),
                ));
                if replace {
                    let (at, to) = (d.clone(), moved.clone());
                    events.push(ReplayEvent::Act(
                        1,
                        LocalAct(Box::new(move || {
                            std::fs::rename(&at, &to).unwrap();
                            std::fs::create_dir(&at).unwrap();
                            std::fs::write(at.join("a.bin"), b"pre-existing").unwrap();
                        })),
                    ));
                }
                events.push(ReplayEvent::ItemAnswer(
                    1,
                    file_answer(1, &content, &mut ns),
                ));
                events.extend(closing_events(content.len() as i64, false, &mut ns));
                let s = run_session_in(false, events, 3, dest).await;
                let outcome = s.outcome.expect("the session completes");
                if replace {
                    assert_eq!(
                        row(&outcome, 1),
                        EntryResult::Failed(EntryFailure::DirectoryReplaced)
                    );
                    assert_eq!(std::fs::read(d.join("a.bin")).unwrap(), b"pre-existing");
                    assert_eq!(names_in(&d), ["a.bin"]);
                    assert!(names_in(&moved).is_empty(), "no temporary left");
                } else {
                    assert_eq!(row(&outcome, 0), EntryResult::Committed);
                    assert_eq!(row(&outcome, 1), EntryResult::Committed);
                    assert_eq!(std::fs::read(d.join("a.bin")).unwrap(), content);
                    assert_eq!(names_in(&d), ["a.bin"]);
                }
            }
        }

        /// CodeRabbit on #1648 (review 6427317053, inline 4990678989 and the
        /// basis architecture finding): a directory put at the parent's
        /// path after the parent entry was prepared had its file signed as
        /// the basis, its blocks described to the peer. The child of a
        /// replaced parent fails before it is requested: nothing of the
        /// replacement is read or changed.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_child_of_a_replaced_parent_is_never_requested() {
            use crate::aerorsync::tree_driver::{on_prepare, PrepareStage};
            let content = b"child of the prepared directory".to_vec();
            let dest = tempfile::tempdir().unwrap();
            let d = dest.path().join("d");
            let (at, to) = (d.clone(), dest.path().join("moved"));
            on_prepare(&d, move |stage| {
                if stage == PrepareStage::AfterWiden {
                    std::fs::rename(&at, &to).unwrap();
                    std::fs::create_dir(&at).unwrap();
                    std::fs::write(at.join("a.bin"), b"foreign basis").unwrap();
                }
            });
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                dir_entry("d"),
                file_entry("d/a.bin", &content),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session_in(false, events, 3, dest).await;
            let outcome = s.outcome.expect("the session completes");
            assert_eq!(
                row(&outcome, 1),
                EntryResult::Failed(EntryFailure::DirectoryReplaced)
            );
            assert!(requests_for(&s.outbound, 1).is_empty(), "never requested");
            assert_eq!(std::fs::read(d.join("a.bin")).unwrap(), b"foreign basis");
            assert_eq!(names_in(&d), ["a.bin"]);
        }

        /// Independent review of B3a: the copy tokens were range-checked
        /// against the block count the sender echoed, not the one the
        /// request signed. The sender echoes the head it was sent
        /// (`sender.c` `write_sum_head`): an echo naming other blocks
        /// stops the session.
        #[tokio::test]
        async fn a_sum_head_echo_with_other_blocks_stops_the_session() {
            let basis = b"BASIS-CONTENT-0123456789".to_vec();
            let content = b"new content".to_vec();
            let dest = tempfile::tempdir().unwrap();
            std::fs::write(dest.path().join("a.bin"), &basis).unwrap();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[file_entry(
                "a.bin", &content,
            )]))];
            // echo of a head with no blocks, while the request signed some
            events.push(ReplayEvent::ItemAnswer(
                0,
                file_answer_over(0, 0, &content, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session_in(false, events, 3, dest).await;
            let err = s.outcome.expect_err("the session must stop");
            assert!(
                err.to_string().contains("sum_head echo has 0 blocks"),
                "{err}"
            );
            assert_eq!(std::fs::read(s.dest.path().join("a.bin")).unwrap(), basis);
        }

        /// Independent review of B3a: on Windows the trailing-dot rule
        /// refused `.` itself, so a list sent from `src/` failed its root
        /// and every child. The root entry commits on every platform.
        #[tokio::test]
        async fn a_dot_root_entry_commits() {
            let content = b"under the root".to_vec();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                dir_entry("."),
                file_entry("a.bin", &content),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::ItemAnswer(
                1,
                file_answer(1, &content, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session(false, events, 3).await;
            let outcome = s.outcome.expect("the session completes");
            assert_eq!(row(&outcome, 0), EntryResult::Committed);
            assert_eq!(row(&outcome, 1), EntryResult::Committed);
            assert_eq!(std::fs::read(s.dest.path().join("a.bin")).unwrap(), content);
        }

        /// Independent review of B3a: `.` maps to the download root, and a
        /// root that is the user's symlink to a directory was replaced by
        /// an empty directory (the symlink rule for entries inside the
        /// tree). The root is followed, as rsync's chdir does: the link
        /// stays and the files land where it points.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_download_root_that_is_a_symlink_is_followed() {
            let content = b"into the linked root".to_vec();
            let outer = tempfile::tempdir().unwrap();
            let real = outer.path().join("real");
            let link = outer.path().join("link");
            std::fs::create_dir(&real).unwrap();
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                dir_entry("."),
                file_entry("a.bin", &content),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::ItemAnswer(
                1,
                file_answer(1, &content, &mut ns),
            ));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let s = run_session_at(false, events, 3, outer, &link, "none").await;
            let outcome = s.outcome.expect("the session completes");
            assert_eq!(row(&outcome, 0), EntryResult::Committed);
            assert_eq!(row(&outcome, 1), EntryResult::Committed);
            assert!(std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read(real.join("a.bin")).unwrap(), content);
        }

        /// Independent review of B3a: copies were held as ops and rebuilt
        /// in memory before the size check, so tokens naming a block over
        /// and over grew the receiver far past the announced size. The
        /// output now goes to disk as it is decoded and past the announced
        /// size is only counted: the entry fails alone, its old file stays,
        /// and the next file lands. CodeRabbit on #1648 (review
        /// 6422015136): a copy that takes the file past its announced size
        /// is not read or hashed either, so 50 copy tokens of a 100-byte
        /// block read the basis only while the file still fits: never for
        /// 5 announced bytes, once for 150, twice for 200 (the second copy
        /// ends exactly at the announced size).
        #[tokio::test]
        async fn copies_past_the_announced_size_fail_only_their_entry() {
            use crate::aerorsync::tree_driver::take_tree_basis_reads;
            let basis = vec![b'B'; 100];
            for (announced_len, expected_reads) in [(5usize, 0u64), (150, 1), (200, 2)] {
                let announced = vec![b'a'; announced_len];
                let other = b"the next file".to_vec();
                let dest = tempfile::tempdir().unwrap();
                std::fs::write(dest.path().join("a.bin"), &basis).unwrap();
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                    file_entry("a.bin", &announced),
                    file_entry("b.bin", &other),
                ]))];
                let mut answer = echo(0, TRANSFER_IFLAGS, &mut ns);
                answer.extend_from_slice(&signed_head(basis.len()));
                for _ in 0..50 {
                    answer.extend_from_slice(&(-1i32).to_le_bytes());
                }
                answer.extend_from_slice(&0i32.to_le_bytes());
                answer.extend_from_slice(&xxh128_wire_bytes(xxh3_128(&announced)));
                events.push(ReplayEvent::ItemAnswer(0, answer));
                events.push(ReplayEvent::ItemAnswer(1, file_answer(1, &other, &mut ns)));
                events.extend(closing_events(
                    (announced.len() + other.len()) as i64,
                    false,
                    &mut ns,
                ));
                take_tree_basis_reads();
                let s = run_session_in(false, events, 3, dest).await;
                let reads = take_tree_basis_reads();
                let outcome = s.outcome.expect("the session goes on past the entry");
                assert_eq!(
                    row(&outcome, 0),
                    EntryResult::Failed(EntryFailure::SizeMismatch {
                        announced: announced.len() as i64,
                        received: 50 * basis.len() as u64,
                    }),
                    "announced {announced_len}"
                );
                assert_eq!(
                    reads, expected_reads,
                    "basis blocks read for {announced_len} announced bytes: a copy past the \
                     announced size must be counted, never read"
                );
                assert_eq!(row(&outcome, 1), EntryResult::Committed);
                assert_eq!(std::fs::read(s.dest.path().join("a.bin")).unwrap(), basis);
                assert_eq!(std::fs::read(s.dest.path().join("b.bin")).unwrap(), other);
            }
        }

        /// Independent review of B3a: no tree test used deflate, so the
        /// deflate grammar and decoder were never exercised on the tree
        /// path. A `zlibx` session downloads a file whose whole content is
        /// one deflated run.
        #[tokio::test]
        async fn a_deflated_file_lands_whole() {
            use crate::aerorsync::real_wire::{
                compress_deflate_literal_stream, encode_delta_op, DeltaOp, DeltaStreamState,
            };
            let content = b"a deflated literal run that ends with the file".repeat(8);
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[file_entry(
                "z.bin", &content,
            )]))];
            let mut answer = echo(0, TRANSFER_IFLAGS, &mut ns);
            answer.extend_from_slice(&signed_head(0));
            let mut state = DeltaStreamState::new();
            for payload in compress_deflate_literal_stream(&[&content]).unwrap() {
                answer.extend_from_slice(&encode_delta_op(
                    &DeltaOp::Literal {
                        compressed_payload: payload,
                    },
                    &mut state,
                ));
            }
            answer.push(0x00);
            answer.extend_from_slice(&xxh128_wire_bytes(xxh3_128(&content)));
            events.push(ReplayEvent::ItemAnswer(0, answer));
            events.extend(closing_events(content.len() as i64, false, &mut ns));
            let dest = tempfile::tempdir().unwrap();
            let root = dest.path().to_path_buf();
            let s = run_session_at(false, events, 3, dest, &root, "zlibx").await;
            let outcome = s.outcome.expect("the session completes");
            assert_eq!(row(&outcome, 0), EntryResult::Committed);
            assert_eq!(std::fs::read(s.dest.path().join("z.bin")).unwrap(), content);
        }

        /// CodeRabbit CLI on #1648: a directory entry over a regular file of
        /// the same name took AlreadyExists for success, set the
        /// directory's mode and date on the file and reported Committed.
        /// The file is now left as it was and the entry fails naming the
        /// conflict; an existing directory is still this entry.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_directory_entry_over_a_regular_file_leaves_the_file() {
            use std::os::unix::fs::PermissionsExt;
            for file_there in [true, false] {
                let dest = tempfile::tempdir().unwrap();
                let local = dest.path().join("reports");
                let old_mtime = std::time::SystemTime::UNIX_EPOCH
                    + std::time::Duration::from_secs(1_600_000_000);
                if file_there {
                    std::fs::write(&local, b"keep").unwrap();
                    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o600))
                        .unwrap();
                    std::fs::File::options()
                        .write(true)
                        .open(&local)
                        .unwrap()
                        .set_modified(old_mtime)
                        .unwrap();
                } else {
                    std::fs::create_dir(&local).unwrap();
                }
                let mut ns = NdxState::default();
                let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[dir_entry("reports")]))];
                events.push(ReplayEvent::ItemAnswer(
                    0,
                    echo(0, DIR_ITEM_IFLAGS, &mut ns),
                ));
                events.extend(closing_events(0, false, &mut ns));
                let s = run_session_in(false, events, 3, dest).await;
                let outcome = s.outcome.expect("the session goes on past the entry");
                if file_there {
                    assert_eq!(
                        row(&outcome, 0),
                        EntryResult::Failed(EntryFailure::NotADirectoryLocally)
                    );
                    let meta = std::fs::symlink_metadata(&local).unwrap();
                    assert!(meta.is_file());
                    assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
                    assert_eq!(meta.modified().unwrap(), old_mtime);
                    assert_eq!(std::fs::read(&local).unwrap(), b"keep");
                } else {
                    assert_eq!(row(&outcome, 0), EntryResult::Committed);
                    assert!(local.is_dir());
                }
            }
        }

        /// The local basis of `b.bin` in the basis tests, and the file the
        /// sender holds: the basis plus a tail.
        const BASIS_B: &[u8] = b"BASIS-CONTENT-0123456789";
        const TAIL_B: &[u8] = b"+tail";

        fn content_b() -> Vec<u8> {
            [BASIS_B, TAIL_B].concat()
        }

        /// The sender's answer for `b.bin` (ndx 1) over a basis whose
        /// sum_head is `head`: block 0 matched (token -1), the tail as a
        /// literal, the end token, then `trailer` as the whole-file sum.
        fn copy_answer(head: Vec<u8>, trailer: &[u8], ns: &mut NdxState) -> Vec<u8> {
            let mut out = echo(1, TRANSFER_IFLAGS, ns);
            out.extend_from_slice(&head);
            out.extend_from_slice(&(-1i32).to_le_bytes());
            out.extend_from_slice(&(TAIL_B.len() as i32).to_le_bytes());
            out.extend_from_slice(TAIL_B);
            out.extend_from_slice(&0i32.to_le_bytes());
            out.extend_from_slice(trailer);
            out
        }

        /// The sender's answer for `b.bin` (ndx 1) sending the whole file as
        /// a literal over a basis whose sum_head is `head`.
        fn literal_answer(head: Vec<u8>, ns: &mut NdxState) -> Vec<u8> {
            let content = content_b();
            let mut out = echo(1, TRANSFER_IFLAGS, ns);
            out.extend_from_slice(&head);
            out.extend_from_slice(&(content.len() as i32).to_le_bytes());
            out.extend_from_slice(&content);
            out.extend_from_slice(&0i32.to_le_bytes());
            out.extend_from_slice(&xxh128_wire_bytes(xxh3_128(&content)));
            out
        }

        fn good_trailer() -> Vec<u8> {
            xxh128_wire_bytes(xxh3_128(&content_b())).to_vec()
        }

        fn bad_trailer() -> Vec<u8> {
            xxh128_wire_bytes(xxh3_128(b"not the file")).to_vec()
        }

        /// A session where `a.bin` is new and `b.bin` is rebuilt over its
        /// local basis [`BASIS_B`]; `events_b` gives the events for b (after
        /// a's answer, before the closing). Returns the session and b's path.
        async fn basis_session(
            events_b: impl FnOnce(&std::path::Path, &mut NdxState) -> Vec<ReplayEvent>,
        ) -> (Session, std::path::PathBuf) {
            let content_a = b"first file of the session".to_vec();
            let dest = tempfile::tempdir().unwrap();
            let local_b = dest.path().join("b.bin");
            std::fs::write(&local_b, BASIS_B).unwrap();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                file_entry("a.bin", &content_a),
                file_entry("b.bin", &content_b()),
            ]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                file_answer(0, &content_a, &mut ns),
            ));
            events.extend(events_b(&local_b, &mut ns));
            events.extend(closing_events(
                (content_a.len() + content_b().len()) as i64,
                false,
                &mut ns,
            ));
            let s = run_session_in(false, events, 3, dest).await;
            assert_eq!(
                std::fs::read(s.dest.path().join("a.bin")).unwrap(),
                content_a,
                "the other file of the session lands"
            );
            (s, local_b)
        }

        fn names_in(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        }

        fn s2lengths(s: &Session, ndx: i32) -> Vec<Option<i32>> {
            requests_for(&s.outbound, ndx)
                .iter()
                .map(|r| r.s2length)
                .collect()
        }

        /// CodeRabbit CLI on #1648: the delta was applied to the local file
        /// as it was when the sender answered, read again, at a block size
        /// computed again. A file replaced while the request was out (here
        /// by an empty one) made the sender's copy tokens point past it and
        /// the error closed the whole session after other files were
        /// published. The delta now applies to the basis the request was
        /// signed from, held open, and both files land without a redo. Unix
        /// only: Windows may refuse to replace a file that another handle
        /// holds open, which is the replacement failing, not the download.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_basis_replaced_while_the_request_is_out_fails_nothing_else() {
            let (s, local_b) = basis_session(|path, ns| {
                let path = path.to_path_buf();
                vec![
                    ReplayEvent::Act(
                        1,
                        LocalAct(Box::new(move || {
                            let other = path.with_file_name("replacement");
                            std::fs::write(&other, b"").unwrap();
                            std::fs::rename(&other, &path).unwrap();
                        })),
                    ),
                    ReplayEvent::ItemAnswer(
                        1,
                        copy_answer(signed_head(BASIS_B.len()), &good_trailer(), ns),
                    ),
                ]
            })
            .await;
            let outcome = s
                .outcome
                .as_ref()
                .expect("one replaced basis does not end the session");
            assert_eq!(row(outcome, 0), EntryResult::Committed);
            assert_eq!(row(outcome, 1), EntryResult::Committed);
            assert_eq!(std::fs::read(&local_b).unwrap(), content_b());
            assert_eq!(names_in(s.dest.path()), ["a.bin", "b.bin"]);
            assert_eq!(s2lengths(&s, 1).len(), 1, "no redo");
        }

        /// Independent review of B3a: a basis changed in place while the
        /// request is out (emptied, or rewritten at the same length) gives
        /// back blocks that were not signed. The entry is requested again at
        /// once, signed from the file as it now is with full-length sums, as
        /// rsync's redo does, and lands; nothing else is left beside it.
        #[tokio::test]
        async fn a_basis_changed_in_place_is_redone() {
            for rewrite in [b"".to_vec(), b"basis-content-0123456789".to_vec()] {
                let redo_head = if rewrite.is_empty() {
                    signed_head(0)
                } else {
                    signed_head_with(rewrite.len(), 16)
                };
                let redo_s2 = if rewrite.is_empty() { 0 } else { 16 };
                let (s, local_b) = basis_session(move |path, ns| {
                    let path = path.to_path_buf();
                    vec![
                        ReplayEvent::Act(
                            1,
                            LocalAct(Box::new(move || std::fs::write(&path, &rewrite).unwrap())),
                        ),
                        ReplayEvent::ItemAnswer(
                            1,
                            copy_answer(signed_head(BASIS_B.len()), &good_trailer(), ns),
                        ),
                        ReplayEvent::RedoAnswer(1, literal_answer(redo_head, ns)),
                    ]
                })
                .await;
                let outcome = s
                    .outcome
                    .as_ref()
                    .expect("one changed basis does not end the session");
                assert_eq!(row(outcome, 0), EntryResult::Committed);
                assert_eq!(row(outcome, 1), EntryResult::Committed);
                assert_eq!(std::fs::read(&local_b).unwrap(), content_b());
                assert_eq!(names_in(s.dest.path()), ["a.bin", "b.bin"]);
                assert_eq!(s2lengths(&s, 1), [Some(2), Some(redo_s2)]);
            }
        }

        /// Independent review of B3a: a basis changed in place again while
        /// its redo is out fails that entry alone (`BasisChanged`), once:
        /// the local file stays as it was left and the walk goes on.
        #[tokio::test]
        async fn a_basis_changed_again_during_its_redo_fails_only_its_entry() {
            let first = b"basis-content-0123456789".to_vec();
            let second = b"BASIS-content-0123456789".to_vec();
            let left = second.clone();
            let (s, local_b) = basis_session(move |path, ns| {
                let (p1, p2) = (path.to_path_buf(), path.to_path_buf());
                vec![
                    ReplayEvent::Act(
                        1,
                        LocalAct(Box::new(move || std::fs::write(&p1, &first).unwrap())),
                    ),
                    ReplayEvent::ItemAnswer(
                        1,
                        copy_answer(signed_head(BASIS_B.len()), &good_trailer(), ns),
                    ),
                    ReplayEvent::RedoAct(
                        1,
                        LocalAct(Box::new(move || std::fs::write(&p2, &second).unwrap())),
                    ),
                    ReplayEvent::RedoAnswer(
                        1,
                        copy_answer(signed_head_with(BASIS_B.len(), 16), &good_trailer(), ns),
                    ),
                ]
            })
            .await;
            let outcome = s
                .outcome
                .as_ref()
                .expect("one changed basis does not end the session");
            assert_eq!(row(outcome, 0), EntryResult::Committed);
            assert_eq!(
                row(outcome, 1),
                EntryResult::Failed(EntryFailure::BasisChanged)
            );
            assert_eq!(std::fs::read(&local_b).unwrap(), left);
            assert_eq!(names_in(s.dest.path()), ["a.bin", "b.bin"]);
            assert_eq!(s2lengths(&s, 1), [Some(2), Some(16)], "one redo only");
        }

        /// Independent review of B3a: a file that fails its whole-file
        /// checksum (a false block match on short sums, as rsync expects)
        /// is redone with full-length sums over the same basis and lands.
        #[tokio::test]
        async fn a_checksum_failure_is_redone_with_full_sums() {
            let (s, local_b) = basis_session(|_, ns| {
                vec![
                    ReplayEvent::ItemAnswer(
                        1,
                        copy_answer(signed_head(BASIS_B.len()), &bad_trailer(), ns),
                    ),
                    ReplayEvent::RedoAnswer(
                        1,
                        copy_answer(signed_head_with(BASIS_B.len(), 16), &good_trailer(), ns),
                    ),
                ]
            })
            .await;
            let outcome = s.outcome.as_ref().expect("the session completes");
            assert_eq!(row(outcome, 1), EntryResult::Committed);
            assert_eq!(std::fs::read(&local_b).unwrap(), content_b());
            assert_eq!(names_in(s.dest.path()), ["a.bin", "b.bin"]);
            assert_eq!(s2lengths(&s, 1), [Some(2), Some(16)]);
        }

        /// Independent review of B3a: a second checksum failure, on the
        /// redo, is final: that entry fails, its basis stays, the walk goes
        /// on.
        #[tokio::test]
        async fn a_checksum_failure_on_the_redo_is_final() {
            let (s, local_b) = basis_session(|_, ns| {
                vec![
                    ReplayEvent::ItemAnswer(
                        1,
                        copy_answer(signed_head(BASIS_B.len()), &bad_trailer(), ns),
                    ),
                    ReplayEvent::RedoAnswer(
                        1,
                        copy_answer(signed_head_with(BASIS_B.len(), 16), &bad_trailer(), ns),
                    ),
                ]
            })
            .await;
            let outcome = s.outcome.as_ref().expect("the session completes");
            assert_eq!(
                row(outcome, 1),
                EntryResult::Failed(EntryFailure::WholeFileChecksumMismatch)
            );
            assert_eq!(std::fs::read(&local_b).unwrap(), BASIS_B);
            assert_eq!(names_in(s.dest.path()), ["a.bin", "b.bin"]);
            assert_eq!(s2lengths(&s, 1), [Some(2), Some(16)], "one redo only");
        }

        #[tokio::test]
        async fn no_send_vanished_entry_is_failed_and_the_walk_continues() {
            // Lock-step, noinc: A (ndx 0) is answered with MSG_NO_SEND,
            // B (ndx 1) transfers normally. B's answer is released eagerly
            // so that before the fix the red is exactly
            // "item ndx 1 echoed while waiting for 0".
            let content_a = b"vanished file content".to_vec();
            let content_b = b"present file content, a bit longer".to_vec();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                file_entry("a.bin", &content_a),
                file_entry("b.bin", &content_b),
            ]))];
            events.push(ReplayEvent::OobAnswer(0, oob_no_send(0)));
            events.push(ReplayEvent::Marker(file_answer(1, &content_b, &mut ns)));
            for _ in 0..3 {
                events.push(ReplayEvent::Echo(ndx_done_bytes(&mut ns)));
            }
            events.push(ReplayEvent::Stats(summary_bytes(
                (content_a.len() + content_b.len()) as i64,
            )));
            events.push(ReplayEvent::FinalDone(ndx_done_bytes(&mut ns)));

            let s = run_session(false, events, 3).await;
            let outcome = s.outcome.expect("session must complete");
            let row_a = outcome
                .results
                .iter()
                .find(|(n, _)| *n == 0)
                .expect("row for ndx 0");
            assert!(
                matches!(row_a.1, EntryResult::Failed(EntryFailure::NotSentBySender)),
                "ndx 0 must be Failed(NotSentBySender), got {:?}",
                row_a.1
            );
            let row_b = outcome
                .results
                .iter()
                .find(|(n, _)| *n == 1)
                .expect("row for ndx 1");
            assert!(matches!(row_b.1, EntryResult::Committed));
            assert!(!s.dest.path().join("a.bin").exists());
            assert_eq!(
                std::fs::read(s.dest.path().join("b.bin")).unwrap(),
                content_b
            );
            assert!(s
                .sink
                .events
                .iter()
                .any(|e| matches!(e, AerorsyncEvent::NoSend { flist_index: 0 })));
        }

        // Shared inc fixture for tests 2 and 3d. seg0 holds the directory
        // "sub" and the file "a.bin" in wire order; the per-segment sort
        // (tree_driver.rs:126-129, tree_entry_cmp: a t_ITEM beats a t_PATH at
        // the same level, tree_driver.rs:115-126) makes a.bin ndx 1 and sub
        // ndx 2 (ndx_start is 1 in inc, TreeListState::new). The segment
        // marker value is arbitrary here: the driver stores
        // dir_ndx = NDX_FLIST_OFFSET - marker (receive_tree_segment,
        // tree_driver.rs:525-527) but never reads it. seg1
        // starts at ndx_start 4 (next_ndx = 1 + 2 entries + 1 gap,
        // tree_driver.rs:609-630), so b.bin is ndx 4 and the gap request is
        // ndx 3.
        fn inc_fixture_events(
            content_a: &[u8],
            content_b: &[u8],
            extra_no_send: bool,
        ) -> (Vec<ReplayEvent>, usize) {
            let mut ns = NdxState::default();
            let seg0 = list_bytes(&[dir_entry("sub"), file_entry("a.bin", content_a)]);
            let marker = encode_ndx(NDX_FLIST_OFFSET - 2, &mut ns);
            let seg1 = list_bytes(&[file_entry("sub/b.bin", content_b)]);
            let mut events = vec![ReplayEvent::List(seg0)];
            events.push(ReplayEvent::Segment(marker.clone()));
            events.push(ReplayEvent::Oob(oob_no_send(1)));
            if extra_no_send {
                events.push(ReplayEvent::Oob(oob_no_send(1)));
            }
            events.push(ReplayEvent::Segment(seg1));
            events.push(ReplayEvent::ItemAnswer(
                3,
                echo(3, DIR_ITEM_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::Marker(file_answer(4, content_b, &mut ns)));
            events.push(ReplayEvent::Marker(encode_ndx(NDX_FLIST_EOF, &mut ns)));
            for _ in 0..4 {
                events.push(ReplayEvent::Echo(ndx_done_bytes(&mut ns)));
            }
            events.push(ReplayEvent::Stats(summary_bytes(
                (content_a.len() + content_b.len()) as i64,
            )));
            events.push(ReplayEvent::FinalDone(ndx_done_bytes(&mut ns)));
            (events, 4)
        }

        #[tokio::test]
        async fn no_send_overtaking_a_segment_is_recorded_and_skips_the_file() {
            // inc_recurse: while the driver waits for A's echo (ndx 1), the
            // segment announcing sub arrives split in two MSG_DATA frames
            // with MSG_NO_SEND(1) between them (io.c:679 flushes data only
            // when no message is pending).
            let content_a = b"vanished".to_vec();
            let content_b = b"second segment file".to_vec();
            let (events, echo_total) = inc_fixture_events(&content_a, &content_b, false);

            let s = run_session(true, events, echo_total).await;
            let outcome = s.outcome.expect("session must complete");
            let row_a = outcome
                .results
                .iter()
                .find(|(n, _)| *n == 1)
                .expect("row for ndx 1");
            assert!(
                matches!(row_a.1, EntryResult::Failed(EntryFailure::NotSentBySender)),
                "ndx 1 must be Failed(NotSentBySender), got {:?}",
                row_a.1
            );
            let row_b = outcome
                .results
                .iter()
                .find(|(n, _)| *n == 4)
                .expect("row for ndx 4");
            assert!(matches!(row_b.1, EntryResult::Committed));
            assert!(!s.dest.path().join("a.bin").exists());
            assert_eq!(
                std::fs::read(s.dest.path().join("sub/b.bin")).unwrap(),
                content_b
            );
            assert!(s
                .sink
                .events
                .iter()
                .any(|e| matches!(e, AerorsyncEvent::NoSend { flist_index: 1 })));
        }

        #[tokio::test]
        async fn no_send_after_the_echo_fails_inside_serve_tree_file() {
            // Guard 3a: the echo for A arrived, so the sender is past
            // sender.c:409; a NO_SEND while serve_tree_file reads the
            // sum_head is a protocol violation and fails the session.
            let content_a = b"file a".to_vec();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[file_entry(
                "a.bin", &content_a,
            )]))];
            events.push(ReplayEvent::ItemAnswer(
                0,
                echo(0, TRANSFER_IFLAGS, &mut ns),
            ));
            events.push(ReplayEvent::Oob(oob_no_send(0)));
            for _ in 0..3 {
                events.push(ReplayEvent::Echo(ndx_done_bytes(&mut ns)));
            }
            events.push(ReplayEvent::Stats(summary_bytes(content_a.len() as i64)));
            events.push(ReplayEvent::FinalDone(ndx_done_bytes(&mut ns)));

            let s = run_session(false, events, 3).await;
            let err = s
                .outcome
                .expect_err("a NO_SEND after the echo must fail the session");
            assert!(
                err.detail.contains("MSG_NO_SEND"),
                "expected the refusal, got {err:?}"
            );
        }

        #[tokio::test]
        async fn no_send_for_an_unrequested_index_is_invalid_frame() {
            // Guard 3b: MSG_NO_SEND(7) names no outstanding request. It is
            // first polled while the driver waits for the echo of request 0
            // (read_tree_ndx), so the slot holds 0 and 7 mismatches.
            let content_a = b"file a".to_vec();
            let content_b = b"file b".to_vec();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[
                file_entry("a.bin", &content_a),
                file_entry("b.bin", &content_b),
            ]))];
            events.push(ReplayEvent::Oob(oob_no_send(7)));
            events.push(ReplayEvent::Marker(file_answer(0, &content_a, &mut ns)));
            events.push(ReplayEvent::Marker(file_answer(1, &content_b, &mut ns)));
            for _ in 0..3 {
                events.push(ReplayEvent::Echo(ndx_done_bytes(&mut ns)));
            }
            events.push(ReplayEvent::Stats(summary_bytes(
                (content_a.len() + content_b.len()) as i64,
            )));
            events.push(ReplayEvent::FinalDone(ndx_done_bytes(&mut ns)));

            let s = run_session(false, events, 3).await;
            let err = s
                .outcome
                .expect_err("a NO_SEND for an unrequested index must fail");
            assert!(
                err.detail.contains("no such request outstanding"),
                "got {err:?}"
            );
        }

        #[tokio::test]
        async fn no_send_for_a_directory_item_request_is_invalid_frame() {
            // Guard 3c: the list holds only the directory "d" (sorted ndx 0),
            // so the first request is a directory item request, which carries
            // no ITEM_TRANSFER and is always echoed (sender.c:284-286). The
            // NO_SEND is rejected in read_tree_ndx before the dir arm runs:
            // a directory request never sets awaiting_file_echo. The
            // file_answer(1) bytes and the content_b in the stats are not for
            // a missing list entry: they are eager filler that, before the
            // fix, turn the swallowed NO_SEND into an immediate InvalidFrame
            // instead of a stall; after the fix they are never read.
            let content_b = b"file b".to_vec();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(noinc_list_bytes(&[dir_entry("d")]))];
            events.push(ReplayEvent::OobAnswer(0, oob_no_send(0)));
            events.push(ReplayEvent::Marker(file_answer(1, &content_b, &mut ns)));
            for _ in 0..3 {
                events.push(ReplayEvent::Echo(ndx_done_bytes(&mut ns)));
            }
            events.push(ReplayEvent::Stats(summary_bytes(content_b.len() as i64)));
            events.push(ReplayEvent::FinalDone(ndx_done_bytes(&mut ns)));

            let s = run_session(false, events, 3).await;
            let err = s
                .outcome
                .expect_err("a NO_SEND for a directory item request must fail the session");
            assert!(
                err.detail.contains("no such request outstanding"),
                "got {err:?}"
            );
        }

        #[tokio::test]
        async fn duplicate_no_send_inside_one_segment_is_invalid_frame() {
            // Guard 3d: the C1 duplicate rule on the segment path. Same inc
            // shape as test 2, with a second MSG_NO_SEND(1) right after the
            // first, both inside the segment read.
            let content_a = b"vanished".to_vec();
            let content_b = b"second segment file".to_vec();
            let (events, echo_total) = inc_fixture_events(&content_a, &content_b, true);

            let s = run_session(true, events, echo_total).await;
            let err = s
                .outcome
                .expect_err("a duplicate MSG_NO_SEND in one segment read must fail");
            assert!(
                err.detail
                    .contains("duplicate MSG_NO_SEND for file index 1"),
                "got {err:?}"
            );
        }

        #[tokio::test]
        async fn no_send_while_reading_an_id_list_is_invalid_frame() {
            // Guard 3e: noinc, but the initial list frame ends at the file
            // list terminator; the uid id list read then meets MSG_NO_SEND(7)
            // before any request was sent.
            let content_a = b"file a".to_vec();
            let mut ns = NdxState::default();
            let mut events = vec![ReplayEvent::List(list_bytes(&[file_entry(
                "a.bin", &content_a,
            )]))];
            events.push(ReplayEvent::Oob(oob_no_send(7)));
            events.push(ReplayEvent::Marker(id_lists_bytes()));
            events.push(ReplayEvent::Marker(file_answer(0, &content_a, &mut ns)));
            for _ in 0..3 {
                events.push(ReplayEvent::Echo(ndx_done_bytes(&mut ns)));
            }
            events.push(ReplayEvent::Stats(summary_bytes(content_a.len() as i64)));
            events.push(ReplayEvent::FinalDone(ndx_done_bytes(&mut ns)));

            let s = run_session(false, events, 3).await;
            let err = s
                .outcome
                .expect_err("a NO_SEND during the id list read must fail");
            assert!(
                err.detail.contains("with no request outstanding"),
                "got {err:?}"
            );
        }
    }
}

/// CodeRabbit on a5a42577e: with `require_utf8_names` (the product's
/// options) a path or a symlink target that is not UTF-8 is refused as
/// soon as the field is complete, before the rest of the entry arrives.
/// The same bytes with the option off are only an incomplete entry, and a
/// valid name cut at the same place waits for the rest, then decodes.
#[test]
fn b1_a_required_utf8_name_is_refused_at_the_field() {
    let mut lax = options(false, false);
    lax.preserve_xattrs = true;
    let mut strict = lax;
    strict.require_utf8_names = true;
    let regular = |path: &[u8]| FileListEntry {
        path: path.to_vec(),
        xattrs: Some(XattrWireEntry::Literal(Vec::new())),
        ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
    };
    let symlink = |target: &[u8]| FileListEntry {
        path: b"link".to_vec(),
        mode: 0o120_777,
        symlink_target: Some(target.to_vec()),
        xattrs: Some(XattrWireEntry::Literal(Vec::new())),
        ..regular_entry(FILE_MODE, MTIME, XMIT_EXTENDED_FLAGS)
    };
    let cases = [
        ("path", regular(b"caf\xe9"), regular(b"cafe")),
        ("symlink target", symlink(b"t\xff"), symlink(b"tg")),
    ];
    for (field, bad, good) in cases {
        for (entry, is_bad) in [(bad, true), (good, false)] {
            let name = entry
                .symlink_target
                .clone()
                .unwrap_or_else(|| entry.path.clone());
            let bytes = encode_file_list_entry(&entry, &lax, &mut FileListCodecState::new());
            let cut = bytes
                .windows(name.len())
                .rposition(|w| w == name.as_slice())
                .expect("the name is on the wire")
                + name.len();
            assert!(cut < bytes.len(), "{field}: a field follows the name");
            let head = &bytes[..cut];
            let required = decode_file_list_entry(head, &strict, &mut FileListCodecState::new());
            if is_bad {
                assert!(
                    matches!(required, Err(RealWireError::NonUtf8Name { .. })),
                    "{field}: {required:?}"
                );
                let bytes_only = decode_file_list_entry(head, &lax, &mut FileListCodecState::new());
                assert!(
                    matches!(&bytes_only, Err(e) if is_incomplete_entry(e)),
                    "{field} without the option: {bytes_only:?}"
                );
            } else {
                assert!(
                    matches!(&required, Err(e) if is_incomplete_entry(e)),
                    "{field}: {required:?}"
                );
                let (outcome, consumed) =
                    decode_file_list_entry(&bytes, &strict, &mut FileListCodecState::new())
                        .expect("a valid name decodes");
                assert_eq!(consumed, bytes.len(), "{field}");
                match outcome {
                    FileListDecodeOutcome::Entry(e) => {
                        assert_eq!(e.symlink_target.unwrap_or(e.path), name, "{field}")
                    }
                    other => panic!("{field}: {other:?}"),
                }
            }
        }
    }
}

/// CodeRabbit on a5a42577e and 8d80d4001: rsync's receiver exits on the
/// classic extended marker (`XMIT_EXTENDED_FLAGS | XMIT_IO_ERROR_ENDLIST`)
/// unless the session has a safe file list, which it sets from
/// CF_SAFE_FLIST or from protocol 31 on (`use_safe_inc_flist` in
/// `compat.c`). CodeRabbit on #1646 (7f65fda77): with varint flags the
/// receiver reads the error after the zero flags in any session
/// (`flist.c::recv_file_list`), so only the classic marker needs it. The
/// encoder refuses the error only with classic flags at protocol 30 without
/// the bit; every other case round-trips. A list without an error ends the
/// same way in every case.
#[test]
fn b1_an_io_error_end_marker_needs_a_safe_file_list() {
    for protocol in [30, 31] {
        for varint in [true, false] {
            for bit in [true, false] {
                let mut opts = options(false, false);
                opts.protocol = protocol;
                opts.xfer_flags_as_varint = varint;
                opts.safe_file_list = bit;
                let case = format!("protocol {protocol}, varint {varint}, CF_SAFE_FLIST {bit}");
                assert_eq!(
                    encode_file_list_terminator_with_io_error(&opts, 0),
                    Ok(encode_file_list_terminator(&opts)),
                    "{case}"
                );
                let with_error = encode_file_list_terminator_with_io_error(&opts, 23);
                if varint || bit || protocol >= 31 {
                    let marker = with_error
                        .unwrap_or_else(|e| panic!("{case}: a safe list carries the error: {e}"));
                    let decoded =
                        decode_file_list_entry(&marker, &opts, &mut FileListCodecState::new());
                    assert_eq!(
                        decoded,
                        Ok((
                            FileListDecodeOutcome::EndOfList { io_error: 23 },
                            marker.len()
                        )),
                        "{case}"
                    );
                } else {
                    assert_eq!(
                        with_error,
                        Err(RealWireError::FileListIoErrorUnsupported { io_error: 23 }),
                        "{case}"
                    );
                }
            }
        }
    }
}

/// CodeRabbit on 8d80d4001: `read_varint` reads `80 00` as zero just as it
/// reads `00`, so with varint flags `80 00 00` ends a list. The check that
/// refuses an entry which cannot fit the ceiling must see every prefix of
/// such a marker as a possible end, or the same bytes end the list when fed
/// whole and are refused when `80` arrives alone. Each zero width ends the
/// list fed whole and fed in every chunk size under a one-byte ceiling,
/// the canonical `00 00` included; a first byte with a value bit set is
/// not a marker and is still refused at once.
#[test]
fn b1_an_end_marker_ends_the_list_whole_or_split() {
    let opts = options(false, false);
    assert!(opts.xfer_flags_as_varint);
    let markers: [&[u8]; 5] = [
        &[0x00, 0x00],
        &[0x80, 0x00, 0x00],
        &[0xC0, 0x00, 0x00, 0x00],
        &[0xE0, 0x00, 0x00, 0x00, 0x00],
        &[0xF7, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    for marker in markers {
        assert_eq!(
            decode_file_list_entry(marker, &opts, &mut FileListCodecState::new()),
            Ok((
                FileListDecodeOutcome::EndOfList { io_error: 0 },
                marker.len()
            )),
            "marker {marker:02x?} whole"
        );
        for chunk in 1..=marker.len() {
            let mut decoder = FileListStreamDecoder::new(opts, FileListCodecState::new(), 1)
                .with_max_entry_bytes(1);
            let mut end = None;
            for piece in marker.chunks(chunk) {
                decoder.feed(piece);
                let outcome = decoder
                    .next_outcome()
                    .unwrap_or_else(|e| panic!("marker {marker:02x?}, chunk {chunk}: {e}"));
                if outcome.is_some() {
                    end = outcome;
                }
            }
            assert_eq!(
                end,
                Some(FileListDecodeOutcome::EndOfList { io_error: 0 }),
                "marker {marker:02x?}, chunk {chunk}"
            );
        }
    }
    let mut decoder =
        FileListStreamDecoder::new(opts, FileListCodecState::new(), 1).with_max_entry_bytes(1);
    decoder.feed(&[0x81]);
    assert_eq!(
        decoder.next_outcome(),
        Err(RealWireError::FileListEntryTooLarge {
            limit: 1,
            buffered: 1
        })
    );
}
