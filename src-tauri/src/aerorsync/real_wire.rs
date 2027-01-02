//! Real rsync wire format (protocol 31/32): read-only layer.
//!
//! Sinergie 8b + 8c + 8d.
//!
//! Layer one is the protocol version handshake. 4-byte little-endian u32
//! at the very start of both directions of the SSH exec channel.
//!
//! Layer two is the capability negotiation preamble. On the server side
//! the wire shape is `version(4)` + `compat_flags(rsync varint)` +
//! `len_u8 + checksum_algos_ascii` + `len_u8 + compression_algos_ascii` +
//! `checksum_seed(4, LE u32)`, typically 71 bytes for the profile
//! `"xxh128 xxh3 xxh64 md5 md4 sha1 none"` over `"zstd lz4 zlibx zlib
//! none"` with all CF_* negotiated. On the client side the wire shape is
//! `version(4)` + `len_u8 + checksum_algos_ascii` + `len_u8 +
//! compression_algos_ascii` with no `compat_flags` and no seed, typically
//! 55 bytes for the matching profile. That 55 is an OBSERVED peer shape,
//! not ours: with the shipping [`PreambleProfile::default`] advertisement
//! (`"xxh128 xxh3 xxh64 md5 md4"` over `"zstd zlibx none"`) the client
//! preamble AeroRsync emits is 4 + 1+25 + 1+15 = 46 bytes. Early S8b
//! drafts treated
//! `compat_flags` as a fixed 2-byte opaque block; `compat.c::read_varint`
//! in rsync 3.2.7 shows it is a proper rsync varint whose length depends
//! on which bits are set: fixed in S8d.
//!
//! Layer three is multiplex framing activated after the preamble on
//! **both** channels in remote-shell mode with protocol 31/32. Each
//! frame is a 4-byte LE u32 header; the high byte (obtained via
//! `>> 24`) equals `MPLEX_BASE + tag_code`, the low 24 bits are the
//! payload length, and `length` bytes of payload follow. `MPLEX_BASE`
//! is 7 so the first 7 enum slots used by the unmultiplexed prefix
//! cannot collide with a multiplex header.
//!
//! Early drafts of S8b assumed the client-to-server channel was raw;
//! the S8a byte oracle proved otherwise (see
//! `real_wire_client_to_server_upload_is_multiplexed_like_server_side`).
//! Both directions go through `reassemble_msg_data` symmetrically.
//!
//! Layer four (S8d) is the rsync varint / varlong primitive, used
//! everywhere in the application-level protocol above `MSG_DATA`. Layer
//! five (S8d) is the file-list entry decoder that sits on top of the
//! reassembled app stream: it is the first byte-level consumer of the
//! rsync app protocol. Every subsequent feature (signature blocks,
//! delta instructions, summary frame) piggybacks on these primitives.
//!
//! Both decoder and encoder paths are wired: the module now powers the
//! production native rsync transport (proto 31, S8j closed) via the
//! `delta_transport_impl` driver. All functions stay `pub` because the
//! driver and the live-wire test lane both reach into this primitive
//! layer directly.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

#![allow(dead_code)]

use std::fmt;

/// Value added to the tag to produce the high byte of a multiplex header.
/// Matches `MPLEX_BASE` in rsync's `io.h`.
pub const MPLEX_BASE: u8 = 7;

/// Fixed size of the protocol version prefix on both channels.
pub const PROTOCOL_VERSION_LEN: usize = 4;

/// Fixed size of the server's `checksum_seed` (LE u32) right before the
/// channel switches into multiplex mode.
pub const CHECKSUM_SEED_LEN: usize = 4;

/// Fixed size of a multiplex frame header.
pub const MUX_HEADER_LEN: usize = 4;

/// Lookup table mirroring `int_byte_extra` in rsync 3.2.7 `io.c:119-125`.
/// Indexed by `first_byte / 4`, gives the number of *additional* bytes
/// that follow the first byte of a varint / varlong.
///
/// The table encodes the leading-1-bits convention: for first bytes with
/// MSB clear (`0x00..=0x7F`) the value is 0 (single-byte varint). From
/// `0x80..=0xBF` one extra byte (two-byte encoding). `0xC0..=0xDF` two
/// extras (three-byte encoding). Then, respectively, 3, 4, 5, 6.
///
/// Copy-pasted from the rsync source because a derived expression would
/// hide the exact breakpoints at `0xE0/0xF0/0xF8/0xFC` where the leading
/// 1-bit run grows from 3 to 6.
pub const INT_BYTE_EXTRA: [u8; 64] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // (00-3F)/4
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // (40-7F)/4
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // (80-BF)/4
    2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 5, 6, // (C0-FF)/4
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealWireError {
    TruncatedBuffer {
        at: &'static str,
        needed: usize,
        available: usize,
    },
    InvalidProtocolVersion {
        value: u32,
    },
    InvalidAlgoListLen {
        declared: usize,
        available: usize,
    },
    InvalidMuxHeader {
        raw_high_byte: u8,
    },
    NonAsciiAlgoList {
        offset: usize,
        byte: u8,
    },
    /// The first byte of a varint / varlong claims more extra bytes
    /// than an int32 / int64 can hold. Matches rsync's `Overflow in
    /// read_varint()` exit path.
    VarintOverflow {
        first_byte: u8,
    },
    /// The declared size of a length-prefixed name (e.g. uid_name, file
    /// path without `XMIT_LONG_NAME`) exceeds the remaining buffer.
    InvalidNameLen {
        declared: usize,
        available: usize,
    },
    /// A non-UTF8 byte sequence was decoded where rsync guarantees ASCII
    /// (uid_name, gid_name), or found in a path or symlink target, decoded
    /// or about to be encoded, when
    /// [`FileListDecodeOptions::require_utf8_names`] is on. We surface the
    /// first offending offset.
    NonUtf8Name {
        offset: usize,
    },
    /// The decoder was asked to parse a file-list entry that relies on
    /// a previous name (via `XMIT_SAME_NAME` with `l1 > 0`) but no
    /// previous entry was provided by the caller.
    SameNameWithoutPrevious,
    /// `XMIT_SAME_NAME`'s `l1` prefix length exceeds the length of the
    /// previously-decoded name.
    SameNamePrefixTooLong {
        l1: usize,
        previous_len: usize,
    },
    /// `decode_ndx` ran out of bytes mid-encoding. `form` identifies
    /// which branch of `read_ndx` (single / three / five / negative).
    NdxTruncated {
        form: &'static str,
    },
    /// A `sum_head` field read cleanly as int32 LE but the value is
    /// outside rsync's own validation range (see `io.c::read_sum_head`).
    /// Surfaced instead of silently accepting bogus sums.
    SumHeadFieldOutOfRange {
        field: &'static str,
        value: i32,
        max: i32,
    },
    /// A delta-token record ran out of bytes mid-decoding. `at` identifies
    /// which sub-record (header / run_count / deflated_len / payload) and
    /// the byte counts surface the exact shortfall.
    DeltaTokenTruncated {
        at: &'static str,
        needed: usize,
        available: usize,
    },
    /// A COPY / COPYRUN token referenced a block index outside the
    /// `0..sum_head.count` range negotiated earlier. Matches rsync's own
    /// `token.c` behaviour of aborting on bogus block references.
    DeltaTokenOutOfRange {
        token_index: i32,
        block_count: i32,
    },
    /// A delta-token record is structurally impossible: an unknown tag
    /// byte or any other value the grammar cannot produce. Unlike [`RealWireError::DeltaTokenTruncated`]
    /// this is NOT fixed by more bytes, so the streaming decoder fails
    /// immediately instead of pulling frames until EOF. `at` names the
    /// rejected field, mirroring `DeltaTokenTruncated::at`.
    DeltaTokenMalformed {
        at: &'static str,
    },
    /// A `DeltaOp::Literal`'s compressed payload could not be decoded
    /// by the zstd library. `reason` carries the underlying error
    /// message: malformed frame, truncated stream, unsupported
    /// dictionary, etc.
    ZstdDecompressionFailed {
        reason: String,
    },
    /// A `DEFLATED_DATA` payload could not be inflated. Raised on the
    /// `zlibx` / `zlib` path, the compressors every rsync built before
    /// zstd landed in 3.2.0 offers.
    DeflateDecompressionFailed {
        reason: String,
    },
    /// The two peers agreed on a literal compressor this client does not
    /// implement.
    ///
    /// Worth a typed error rather than a silent fallback: the failure it
    /// replaces was treating a compressed literal stream as raw bytes,
    /// which does not fail at the token layer at all. It surfaces later as
    /// a reconstruction that overshoots the file length by the size of the
    /// compression headers, which reads like a delta bug and is not one.
    UnsupportedCompressor {
        chosen: String,
    },
    /// The xattr blob opened with a non-zero `write_varint(ndx + 1)`,
    /// i.e. the abbreviated "same list as a previously sent entry" form
    /// (`xattrs.c::send_xattr`). Resolving it needs the per-session list
    /// table that only a multi-entry file-list builds; in the current
    /// single-file scope stock rsync never emits it. Rejected rather than
    /// mis-parsed, since the following bytes are an index and not a list.
    XattrAbbrevUnsupported {
        reference: i64,
    },
    /// A peer-declared xattr length (`count`, `name_len` or `datum_len`)
    /// is negative, zero where the wire forbids it, or larger than the
    /// bytes actually left in the buffer. `field` names which one.
    InvalidXattrField {
        field: &'static str,
        declared: i64,
        available: usize,
    },
    /// An xattr name did not end with the NUL byte that rsync's
    /// `name_len` counts. Mirrors the `name[name_len-1] != '\0'` guard in
    /// `xattrs.c::recv_xattr`: without it a crafted blob could smuggle a
    /// name whose length disagrees with its content.
    XattrNameNotNulTerminated {
        name_len: usize,
    },
    /// A record in the out-of-band xattr datum section carried a skip or
    /// a length the entry does not support: a non-positive skip (zero is
    /// the terminator and cannot also be a record), or one that walks past
    /// the end of the entry's attribute list.
    XattrDatumSectionInvalid {
        field: &'static str,
        value: i64,
    },
    /// The section supplied bytes for an attribute that never asked for
    /// them: one whose value already rode inline, or one already
    /// resolved, or whose length disagrees with what the entry declared.
    XattrDatumUnexpected {
        name: String,
        reason: &'static str,
    },
    /// The bytes in the section do not hash to the digest the entry
    /// carried. rsync gives us this check for free, so not making it
    /// would be throwing away the one integrity signal the split form
    /// provides.
    XattrDatumDigestMismatch {
        name: String,
    },
    /// A peer-declared ACL field is negative, uses a reserved bit, sits
    /// outside the 0..7 permission range, or exceeds the named-entry /
    /// name-length ceilings. `field` names which one. Truncation of an
    /// otherwise well-formed ACL is [`RealWireError::TruncatedBuffer`],
    /// not this variant: the driver retries only on the recoverable set.
    InvalidAclField {
        field: &'static str,
        declared: i64,
        available: usize,
    },
    /// A file-list entry carries `XMIT_HLINKED` without
    /// `XMIT_HLINK_FIRST`: a hard-link follower whose body is a
    /// `first_hlink_ndx` back-reference and, inside the same segment,
    /// nothing else. Decoding it as a full entry would read the index as
    /// the file size and desynchronise the rest of the list, so the codec
    /// refuses it by name. Hard links are not supported in this version
    /// (measured on the `p6-dl` and `p6-dl-noinc` captures).
    HardlinkUnsupported {
        path: String,
    },
    /// The streaming file-list decoder holds `buffered` bytes of an entry
    /// that cannot fit the per-entry ceiling `limit`: a complete entry that
    /// took more, or an incomplete one whose buffered bytes, or whose fields
    /// read so far, already show it needs more. The ceiling bounds one
    /// entry, never the list: a legitimate list of any length decodes
    /// within it.
    FileListEntryTooLarge {
        limit: usize,
        buffered: usize,
    },
    /// The streaming file-list decoder reached its caller-chosen entry
    /// ceiling before the end-of-list marker.
    FileListTooManyEntries {
        limit: usize,
    },
    /// A path or a symlink target at or beyond [`MAXPATHLEN`]. rsync's
    /// `recv_file_entry` exits with "overflow" on the same condition,
    /// before reading a single byte of the name: it is a structural
    /// refusal, never "the entry is not complete yet".
    PathTooLong {
        field: &'static str,
        declared: usize,
        max: usize,
    },
    /// The file-list codec speaks protocol 30 and later: below 30 rsync
    /// sends ids, times and device numbers in other shapes.
    FileListProtocolUnsupported {
        protocol: u32,
    },
    /// A list cannot end with a nonzero I/O error in classic flags in a
    /// session without a safe file list
    /// ([`FileListDecodeOptions::has_safe_file_list`]): protocol 30 without
    /// [`CF_SAFE_FLIST`]. With varint flags the error is written.
    FileListIoErrorUnsupported {
        io_error: i32,
    },
    /// An entry sets `XMIT_MOD_NSEC` below protocol 31. rsync's sender sets
    /// the bit only from 31 (`flist.c::send_file_entry`), its receiver reads
    /// the nanoseconds whenever the bit is set, and this codec carries the
    /// field from 31 only, so the bytes that follow could not be read in
    /// step with the peer.
    FileListModNsecUnsupported {
        protocol: u32,
    },
    /// An entry the encoder refuses before writing a byte: it breaks a
    /// precondition of the wire (a hard-link follower, a `XMIT_SAME_*` flag
    /// whose value differs from the previous entry, a field the session
    /// does not put on the wire, and so on). `reason` names the entry and
    /// the precondition. See [`try_encode_file_list_entry`].
    FileListEntryRejected {
        reason: String,
    },
    /// A uid or gid name list the encoder refuses before writing a byte: an
    /// id the wire cannot carry, a name over 255 bytes or with an embedded
    /// NUL, or a name for id 0 that does not match `CF_ID0_NAMES`. `reason`
    /// names the id or the name and the precondition. See
    /// [`encode_id_list`].
    IdListRejected {
        reason: String,
    },
    /// A received uid or gid list carries more records than the caller's
    /// budget, refused before the record past it is read. See
    /// [`IdListDecoder`].
    IdListTooLong {
        limit: usize,
    },
}

impl fmt::Display for RealWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RealWireError::TruncatedBuffer {
                at,
                needed,
                available,
            } => {
                write!(
                    f,
                    "truncated buffer at {at}: need {needed}, have {available}"
                )
            }
            RealWireError::InvalidProtocolVersion { value } => {
                write!(f, "invalid rsync protocol version: {value}")
            }
            RealWireError::InvalidAlgoListLen {
                declared,
                available,
            } => {
                write!(
                    f,
                    "algo-list length {declared} exceeds remaining buffer {available}"
                )
            }
            RealWireError::InvalidMuxHeader { raw_high_byte } => {
                write!(
                    f,
                    "multiplex header high byte {raw_high_byte:#04x} is below MPLEX_BASE={}",
                    MPLEX_BASE
                )
            }
            RealWireError::NonAsciiAlgoList { offset, byte } => {
                write!(
                    f,
                    "algo-list byte {byte:#04x} at offset {offset} is not printable ASCII"
                )
            }
            RealWireError::VarintOverflow { first_byte } => {
                write!(
                    f,
                    "varint overflow: first byte {first_byte:#04x} claims more than 4 extra bytes"
                )
            }
            RealWireError::InvalidNameLen {
                declared,
                available,
            } => {
                write!(
                    f,
                    "name length {declared} exceeds remaining buffer {available}"
                )
            }
            RealWireError::NonUtf8Name { offset } => {
                write!(f, "non-UTF8 byte at name offset {offset}")
            }
            RealWireError::SameNameWithoutPrevious => {
                write!(
                    f,
                    "XMIT_SAME_NAME with l1 > 0 requires a previous file-list entry"
                )
            }
            RealWireError::SameNamePrefixTooLong { l1, previous_len } => {
                write!(
                    f,
                    "XMIT_SAME_NAME prefix length {l1} exceeds previous name length {previous_len}"
                )
            }
            RealWireError::NdxTruncated { form } => {
                write!(f, "read_ndx: truncated buffer in {form} form")
            }
            RealWireError::SumHeadFieldOutOfRange { field, value, max } => {
                write!(
                    f,
                    "sum_head field `{field}` value {value} out of range (max {max})"
                )
            }
            RealWireError::DeltaTokenTruncated {
                at,
                needed,
                available,
            } => {
                write!(
                    f,
                    "delta token truncated at {at}: need {needed}, have {available}"
                )
            }
            RealWireError::DeltaTokenOutOfRange {
                token_index,
                block_count,
            } => {
                write!(
                    f,
                    "delta token {token_index} out of range for sum_head.count={block_count}"
                )
            }
            RealWireError::DeltaTokenMalformed { at } => {
                write!(f, "delta token malformed at {at}")
            }
            RealWireError::ZstdDecompressionFailed { reason } => {
                write!(f, "zstd decompression failed: {reason}")
            }
            RealWireError::DeflateDecompressionFailed { reason } => {
                write!(f, "deflate decompression failed: {reason}")
            }
            RealWireError::UnsupportedCompressor { chosen } => {
                write!(
                    f,
                    "negotiation chose literal compressor {chosen:?}, which this client does not implement"
                )
            }
            RealWireError::XattrAbbrevUnsupported { reference } => {
                write!(
                    f,
                    "xattr blob uses the abbreviated back-reference form (list index {}), \
                     which the single-file codec does not resolve",
                    reference - 1
                )
            }
            RealWireError::InvalidXattrField {
                field,
                declared,
                available,
            } => {
                write!(
                    f,
                    "invalid xattr {field}: declared {declared}, {available} byte(s) available"
                )
            }
            RealWireError::XattrNameNotNulTerminated { name_len } => {
                write!(
                    f,
                    "xattr name of declared length {name_len} is not NUL-terminated"
                )
            }
            RealWireError::XattrDatumSectionInvalid { field, value } => {
                write!(f, "invalid xattr datum section {field}: {value}")
            }
            RealWireError::XattrDatumUnexpected { name, reason } => {
                write!(
                    f,
                    "unexpected out-of-band datum for xattr {name:?}: {reason}"
                )
            }
            RealWireError::XattrDatumDigestMismatch { name } => {
                write!(
                    f,
                    "out-of-band datum for xattr {name:?} does not match the digest \
                     carried by the file-list entry"
                )
            }
            RealWireError::InvalidAclField {
                field,
                declared,
                available,
            } => {
                write!(
                    f,
                    "invalid acl {field}: declared {declared}, {available} byte(s) available"
                )
            }
            RealWireError::HardlinkUnsupported { path } => {
                write!(
                    f,
                    "file-list entry {path:?} is a hard-link follower; hard links are not supported in this version"
                )
            }
            RealWireError::FileListEntryTooLarge { limit, buffered } => {
                write!(
                    f,
                    "file-list entry cannot fit the per-entry limit {limit} ({buffered} byte(s) buffered)"
                )
            }
            RealWireError::FileListTooManyEntries { limit } => {
                write!(f, "file list exceeds the {limit} entry limit")
            }
            RealWireError::PathTooLong {
                field,
                declared,
                max,
            } => {
                write!(f, "file-list {field} of {declared} bytes exceeds {max}")
            }
            RealWireError::FileListProtocolUnsupported { protocol } => {
                write!(
                    f,
                    "file-list codec supports protocol 30 and later, not {protocol}"
                )
            }
            RealWireError::FileListIoErrorUnsupported { io_error } => {
                write!(
                    f,
                    "file list cannot end with I/O error {io_error}: classic flags need a safe file list (protocol 30 without CF_SAFE_FLIST)"
                )
            }
            RealWireError::FileListModNsecUnsupported { protocol } => {
                write!(
                    f,
                    "file-list entry sets XMIT_MOD_NSEC at protocol {protocol}, where this codec carries no nanoseconds"
                )
            }
            RealWireError::FileListEntryRejected { reason } => {
                write!(f, "file-list entry cannot be encoded: {reason}")
            }
            RealWireError::IdListRejected { reason } => {
                write!(f, "uid or gid list cannot be encoded: {reason}")
            }
            RealWireError::IdListTooLong { limit } => {
                write!(f, "uid or gid list carries more than {limit} records")
            }
        }
    }
}

impl std::error::Error for RealWireError {}

/// Decoded view of the server-side preamble (bytes before multiplex kicks in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerPreamble {
    pub protocol_version: u32,
    /// rsync `compat_flags`, the varint written by `compat.c` right
    /// after the protocol version on the server side. Individual bits
    /// are `CF_*` constants (`CF_VARINT_FLIST_FLAGS`, `CF_INC_RECURSE`,
    /// …). We return the raw i32 so callers can test bits without a
    /// duplicated `CompatFlags` enum.
    pub compat_flags: i32,
    pub checksum_algos: String,
    pub compression_algos: String,
    pub checksum_seed: u32,
    /// Exact number of bytes consumed by this preamble. Callers use this
    /// to position the multiplex cursor.
    pub consumed: usize,
}

/// Decoded view of the client-side preamble.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientPreamble {
    pub protocol_version: u32,
    pub checksum_algos: String,
    pub compression_algos: String,
    pub consumed: usize,
}

/// Recognised rsync multiplex message tags, keyed by the raw code
/// `high_byte - MPLEX_BASE`. Tag values track the canonical rsync
/// constants from `io.h` of rsync 3.2.7; unknown codes are surfaced via
/// `MuxTag::Unknown(raw)` rather than being dropped, so a future protocol
/// bump doesn't silently corrupt the demux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxTag {
    Data,
    ErrorXfer,
    Info,
    Error,
    Warning,
    ErrorSocket,
    Log,
    Client,
    ErrorUtf8,
    Redo,
    Stats,
    IoError,
    IoTimeout,
    Noop,
    ErrorExit,
    Success,
    Deleted,
    NoSend,
    Unknown(u8),
}

impl MuxTag {
    pub fn from_code(code: u8) -> Self {
        match code {
            0 => MuxTag::Data,
            1 => MuxTag::ErrorXfer,
            2 => MuxTag::Info,
            3 => MuxTag::Error,
            4 => MuxTag::Warning,
            5 => MuxTag::ErrorSocket,
            6 => MuxTag::Log,
            7 => MuxTag::Client,
            8 => MuxTag::ErrorUtf8,
            9 => MuxTag::Redo,
            10 => MuxTag::Stats,
            22 => MuxTag::IoError,
            33 => MuxTag::IoTimeout,
            42 => MuxTag::Noop,
            86 => MuxTag::ErrorExit,
            100 => MuxTag::Success,
            101 => MuxTag::Deleted,
            102 => MuxTag::NoSend,
            other => MuxTag::Unknown(other),
        }
    }

    pub fn code(&self) -> u8 {
        match *self {
            MuxTag::Data => 0,
            MuxTag::ErrorXfer => 1,
            MuxTag::Info => 2,
            MuxTag::Error => 3,
            MuxTag::Warning => 4,
            MuxTag::ErrorSocket => 5,
            MuxTag::Log => 6,
            MuxTag::Client => 7,
            MuxTag::ErrorUtf8 => 8,
            MuxTag::Redo => 9,
            MuxTag::Stats => 10,
            MuxTag::IoError => 22,
            MuxTag::IoTimeout => 33,
            MuxTag::Noop => 42,
            MuxTag::ErrorExit => 86,
            MuxTag::Success => 100,
            MuxTag::Deleted => 101,
            MuxTag::NoSend => 102,
            MuxTag::Unknown(raw) => raw,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxHeader {
    pub tag: MuxTag,
    pub length: u32,
}

impl MuxHeader {
    /// Encode the header into its 4-byte LE wire form.
    pub fn encode(&self) -> [u8; MUX_HEADER_LEN] {
        let combined: u32 =
            ((MPLEX_BASE as u32 + self.tag.code() as u32) << 24) | (self.length & 0x00FF_FFFF);
        combined.to_le_bytes()
    }

    /// Decode a 4-byte LE header. Returns `InvalidMuxHeader` if the high
    /// byte is below `MPLEX_BASE`: an early sign that the demuxer was
    /// started before the capability preamble finished.
    pub fn decode(bytes: [u8; MUX_HEADER_LEN]) -> Result<Self, RealWireError> {
        let raw = u32::from_le_bytes(bytes);
        let raw_high = (raw >> 24) as u8;
        if raw_high < MPLEX_BASE {
            return Err(RealWireError::InvalidMuxHeader {
                raw_high_byte: raw_high,
            });
        }
        let code = raw_high - MPLEX_BASE;
        let length = raw & 0x00FF_FFFF;
        Ok(MuxHeader {
            tag: MuxTag::from_code(code),
            length,
        })
    }
}

/// Decode the 4-byte protocol version prefix. Accepts 20..=40, rsync's own
/// `MIN_PROTOCOL_VERSION` and `MAX_PROTOCOL_VERSION` (`rsync.h`): every
/// value in that range is a real rsync, and whether this module speaks its
/// protocol is the driver's gate to decide, as a refusal that falls back.
/// Until 2026-09-25 the floor was 30, so rsync 2.6.x (protocols 27 to 29)
/// came out as a corrupt frame, a hard error with no fallback. A value
/// outside the range means the stream is not rsync talking (shell noise on
/// the channel, the wrong channel), and is flagged here.
pub fn decode_protocol_version(buf: &[u8]) -> Result<(u32, usize), RealWireError> {
    if buf.len() < PROTOCOL_VERSION_LEN {
        return Err(RealWireError::TruncatedBuffer {
            at: "protocol_version",
            needed: PROTOCOL_VERSION_LEN,
            available: buf.len(),
        });
    }
    let mut arr = [0u8; PROTOCOL_VERSION_LEN];
    arr.copy_from_slice(&buf[..PROTOCOL_VERSION_LEN]);
    let version = u32::from_le_bytes(arr);
    if !(RSYNC_MIN_PROTOCOL_VERSION..=RSYNC_MAX_PROTOCOL_VERSION).contains(&version) {
        return Err(RealWireError::InvalidProtocolVersion { value: version });
    }
    Ok((version, PROTOCOL_VERSION_LEN))
}

/// rsync's `MIN_PROTOCOL_VERSION` (`rsync.h`), the oldest protocol any rsync
/// still speaks.
pub const RSYNC_MIN_PROTOCOL_VERSION: u32 = 20;
/// rsync's `MAX_PROTOCOL_VERSION` (`rsync.h`).
pub const RSYNC_MAX_PROTOCOL_VERSION: u32 = 40;

/// Encode the 4-byte LE protocol version.
pub fn encode_protocol_version(version: u32) -> [u8; PROTOCOL_VERSION_LEN] {
    version.to_le_bytes()
}

fn read_u8_len_prefixed_ascii(
    buf: &[u8],
    offset: usize,
    section: &'static str,
) -> Result<(String, usize), RealWireError> {
    if offset >= buf.len() {
        return Err(RealWireError::TruncatedBuffer {
            at: section,
            needed: 1,
            available: buf.len().saturating_sub(offset),
        });
    }
    let len = buf[offset] as usize;
    let start = offset + 1;
    let end = start + len;
    // Z.1.6 fix (2026-05-12): when `end > buf.len()` the caller may simply
    // not have read the rest of the wire frame yet. Returning a hard
    // `InvalidAlgoListLen` here turned a "keep reading" condition into a
    // terminal error, causing the `perform_preamble_exchange` loop to give
    // up on ~2% of high-cardinality batch transfers (finding Z.1.1-A).
    //
    // The right semantics: signal `TruncatedBuffer` so the streaming
    // decoder asks for more bytes. A genuinely impossible declared length
    // (u8 max is 255 bytes of ASCII algo names, which fits any sane chunk)
    // will surface as an ASCII validation error downstream, not here.
    if end > buf.len() {
        return Err(RealWireError::TruncatedBuffer {
            at: section,
            needed: len + 1,
            available: buf.len().saturating_sub(offset),
        });
    }
    let mut out = String::with_capacity(len);
    for (i, &b) in buf[start..end].iter().enumerate() {
        // rsync uses plain ASCII for algorithm names. Reject anything
        // outside 0x20..=0x7E: a non-ASCII byte at this offset is
        // almost always a framing mistake, not a real algo name.
        if !(0x20..=0x7E).contains(&b) {
            return Err(RealWireError::NonAsciiAlgoList {
                offset: start + i,
                byte: b,
            });
        }
        out.push(b as char);
    }
    Ok((out, end - offset))
}

/// `CF_VARINT_FLIST_FLAGS` from rsync `compat.c`. It means more than the
/// file-list flag width: a server sets it only for a client that advertised
/// `v` in its capability string AND that it can negotiate with, and from
/// that point `negotiate_the_strings` runs. Without it (rsync 3.0.x and
/// 3.1.x) no algorithm list travels in either direction, the checksum is
/// the protocol default (MD5 for protocol 30 and later) and the file-list
/// flags are the classic one or two bytes.
pub const CF_VARINT_FLIST_FLAGS: i32 = 1 << 7;

/// `CF_SAFE_FLIST` from rsync `compat.c`: `use_safe_inc_flist`, which
/// among other things lets a sender carry a nonzero I/O error in the
/// end-of-list marker ([`FileListDecodeOptions::safe_file_list`]).
pub const CF_SAFE_FLIST: i32 = 1 << 3;

/// Whether a compression list follows the checksum list in the negotiated
/// strings. `compat.c::negotiate_the_strings` sends it only when
/// compression is on and its choice was not already fixed on the command
/// line: a client that passes `--new-compress` (zlibx) gets a checksum
/// list alone from a 3.2+ server, measured on 2026-09-24 against rsync
/// 3.2.7 (`-e.LsfxCIvu --new-compress` in the server argv, then
/// `23 "xxh128 xxh3 xxh64 md5 md4 sha1 none"` and the seed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreambleCompression {
    /// `-z` in the argv, choice left to negotiation: both lists travel.
    Negotiated,
    /// Choice fixed in the argv (`--new-compress`), or compression off:
    /// only the checksum list travels.
    FixedOrOff,
}

/// The first two fields of the server preamble: protocol version and
/// compat flags. The client needs them before it may send anything else,
/// because they decide whether the negotiated strings exist at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerHello {
    pub protocol_version: u32,
    pub compat_flags: i32,
    pub consumed: usize,
}

impl ServerHello {
    /// True when the negotiated strings run in this session.
    pub fn negotiates_strings(&self) -> bool {
        self.compat_flags & CF_VARINT_FLIST_FLAGS != 0
    }
}

/// Parse the protocol version and compat flags at the start of `buf`.
pub fn decode_server_hello(buf: &[u8]) -> Result<ServerHello, RealWireError> {
    let (protocol_version, mut cursor) = decode_protocol_version(buf)?;
    // Compat flags exist from protocol 30 on (`compat.c::setup_protocol`).
    // An older peer sends none: waiting for them would read its checksum
    // seed, or hang on a peer that sends nothing more before reading.
    if protocol_version < 30 {
        return Ok(ServerHello {
            protocol_version,
            compat_flags: 0,
            consumed: cursor,
        });
    }
    // compat_flags is a rsync varint written by `compat.c`. Width depends
    // on which CF_* bits are set: values up to 0x7F take one byte,
    // larger ones take two or more.
    let (compat_raw, consumed_cf) = decode_varint(&buf[cursor..])?;
    cursor += consumed_cf;
    Ok(ServerHello {
        protocol_version,
        compat_flags: compat_raw as i32,
        consumed: cursor,
    })
}

/// Parse the server-side preamble from the start of `buf`, for a session
/// whose argv left compression to negotiation (`-z`, the product and
/// capture profiles). See [`decode_server_preamble_with`].
pub fn decode_server_preamble(buf: &[u8]) -> Result<ServerPreamble, RealWireError> {
    decode_server_preamble_with(buf, PreambleCompression::Negotiated)
}

/// Parse the server-side preamble from the start of `buf`. Returns a
/// `ServerPreamble` whose `consumed` field gives the byte cursor at which
/// the multiplex stream begins.
///
/// The algorithm lists are present only when the compat flags carry
/// [`CF_VARINT_FLIST_FLAGS`]; the compression list only when
/// `compression` is [`PreambleCompression::Negotiated`]. An absent list
/// decodes as an empty string. Before 2026-09-24 both lists were read
/// unconditionally, so against rsync 3.1.3 (protocol 31, compat `0x3e`,
/// no strings) the seed and the first multiplexed bytes were taken for
/// algorithm names.
pub fn decode_server_preamble_with(
    buf: &[u8],
    compression: PreambleCompression,
) -> Result<ServerPreamble, RealWireError> {
    let hello = decode_server_hello(buf)?;
    let mut cursor = hello.consumed;

    let mut checksum_algos = String::new();
    let mut compression_algos = String::new();
    if hello.negotiates_strings() {
        let (algos, consumed_ck) =
            read_u8_len_prefixed_ascii(buf, cursor, "server_checksum_algos")?;
        checksum_algos = algos;
        cursor += consumed_ck;
        if compression == PreambleCompression::Negotiated {
            let (algos, consumed_cmp) =
                read_u8_len_prefixed_ascii(buf, cursor, "server_compression_algos")?;
            compression_algos = algos;
            cursor += consumed_cmp;
        }
    }

    if buf.len() < cursor + CHECKSUM_SEED_LEN {
        return Err(RealWireError::TruncatedBuffer {
            at: "checksum_seed",
            needed: CHECKSUM_SEED_LEN,
            available: buf.len().saturating_sub(cursor),
        });
    }
    let mut seed_bytes = [0u8; CHECKSUM_SEED_LEN];
    seed_bytes.copy_from_slice(&buf[cursor..cursor + CHECKSUM_SEED_LEN]);
    let checksum_seed = u32::from_le_bytes(seed_bytes);
    cursor += CHECKSUM_SEED_LEN;

    Ok(ServerPreamble {
        protocol_version: hello.protocol_version,
        compat_flags: hello.compat_flags,
        checksum_algos,
        compression_algos,
        checksum_seed,
        consumed: cursor,
    })
}

/// Parse the client-side preamble. No compat_flags, no seed.
pub fn decode_client_preamble(buf: &[u8]) -> Result<ClientPreamble, RealWireError> {
    let (version, mut cursor) = decode_protocol_version(buf)?;

    let (checksum_algos, consumed_ck) =
        read_u8_len_prefixed_ascii(buf, cursor, "client_checksum_algos")?;
    cursor += consumed_ck;

    let (compression_algos, consumed_cmp) =
        read_u8_len_prefixed_ascii(buf, cursor, "client_compression_algos")?;
    cursor += consumed_cmp;

    Ok(ClientPreamble {
        protocol_version: version,
        checksum_algos,
        compression_algos,
        consumed: cursor,
    })
}

// ----------------------------------------------------------------------------
// Sinergia 8i-encode: preamble + file checksum + sum block writers.
//
// Symmetric encoders for the read paths above. Each encoder is the
// byte-identical inverse of the matching decoder, validated by
// round-trip unit tests AND by re-encoding the frozen oracle
// preambles + sum blocks.
// ----------------------------------------------------------------------------

/// Encode `len` (must fit in u8) as a 1-byte length prefix followed by
/// the ASCII bytes of `algos`. Mirrors `read_u8_len_prefixed_ascii`.
/// Panics on non-ASCII or len > 255: both are programming errors here.
fn write_u8_len_prefixed_ascii(out: &mut Vec<u8>, algos: &str, section: &'static str) {
    let bytes = algos.as_bytes();
    assert!(
        bytes.len() <= u8::MAX as usize,
        "{section}: algo list length {} exceeds u8 max",
        bytes.len()
    );
    for (i, b) in bytes.iter().enumerate() {
        assert!(
            (0x20..=0x7E).contains(b),
            "{section}: byte {b:#04x} at offset {i} is not printable ASCII"
        );
    }
    out.push(bytes.len() as u8);
    out.extend_from_slice(bytes);
}

/// Encode the server-side preamble for a session whose compression is left
/// to negotiation. See [`encode_server_preamble_with`].
pub fn encode_server_preamble(preamble: &ServerPreamble) -> Vec<u8> {
    encode_server_preamble_with(preamble, PreambleCompression::Negotiated)
}

/// Encode the server-side preamble. Output is byte-identical to what
/// rsync writes in `compat.c::setup_protocol`: the algorithm lists only
/// when the compat flags carry [`CF_VARINT_FLIST_FLAGS`], the compression
/// list only when `compression` is negotiated. A list handed in for a
/// shape that does not carry it is a caller bug and panics, because the
/// peer would read it as the seed.
///
/// `consumed` on the input is ignored (the encoder produces fresh
/// bytes; the round-trip path sets `consumed` from the decoder).
pub fn encode_server_preamble_with(
    preamble: &ServerPreamble,
    compression: PreambleCompression,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(preamble.consumed.max(64));
    out.extend_from_slice(&encode_protocol_version(preamble.protocol_version));
    out.extend_from_slice(&encode_varint(preamble.compat_flags));
    let strings = preamble.compat_flags & CF_VARINT_FLIST_FLAGS != 0;
    if strings {
        write_u8_len_prefixed_ascii(&mut out, &preamble.checksum_algos, "server_checksum_algos");
    } else {
        assert!(
            preamble.checksum_algos.is_empty(),
            "a server without CF_VARINT_FLIST_FLAGS sends no checksum list"
        );
    }
    if strings && compression == PreambleCompression::Negotiated {
        write_u8_len_prefixed_ascii(
            &mut out,
            &preamble.compression_algos,
            "server_compression_algos",
        );
    } else {
        assert!(
            preamble.compression_algos.is_empty(),
            "no compression list travels for this preamble shape"
        );
    }
    out.extend_from_slice(&preamble.checksum_seed.to_le_bytes());
    out
}

/// Encode the client-side preamble as one block: protocol version and
/// both algorithm lists. This is what a client writes to a server that
/// negotiates strings with compression left open; the driver writes the
/// same bytes in two steps ([`encode_protocol_version`], then
/// [`encode_client_negotiated_strings`] once the server's compat flags
/// have been read).
pub fn encode_client_preamble(preamble: &ClientPreamble) -> Vec<u8> {
    let mut out = Vec::with_capacity(preamble.consumed.max(48));
    out.extend_from_slice(&encode_protocol_version(preamble.protocol_version));
    out.extend_from_slice(&encode_client_negotiated_strings(
        &preamble.checksum_algos,
        Some(&preamble.compression_algos),
    ));
    out
}

/// The client's negotiated strings: the checksum list, then the
/// compression list when compression is left to negotiation. Sent only
/// after the server's compat flags show [`CF_VARINT_FLIST_FLAGS`]: a
/// server without it (rsync 3.1.3, measured 2026-09-24) reads these bytes
/// as multiplexed data and exits with code 12.
pub fn encode_client_negotiated_strings(
    checksum_algos: &str,
    compression_algos: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    write_u8_len_prefixed_ascii(&mut out, checksum_algos, "client_checksum_algos");
    if let Some(algos) = compression_algos {
        write_u8_len_prefixed_ascii(&mut out, algos, "client_compression_algos");
    }
    out
}

/// Iterator-style reader over a fully-buffered post-preamble mux stream.
/// Yields one `(MuxHeader, &[u8])` per frame. Stops at end-of-buffer;
/// returns `Err(...)` if the buffer ends mid-frame.
pub struct MuxDemuxer<'a> {
    buf: &'a [u8],
    pos: usize,
    exhausted: bool,
}

impl<'a> MuxDemuxer<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            exhausted: false,
        }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn remaining(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }
}

impl<'a> Iterator for MuxDemuxer<'a> {
    type Item = Result<(MuxHeader, &'a [u8]), RealWireError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.exhausted {
            return None;
        }
        if self.pos == self.buf.len() {
            return None;
        }
        if self.buf.len() - self.pos < MUX_HEADER_LEN {
            self.exhausted = true;
            return Some(Err(RealWireError::TruncatedBuffer {
                at: "mux_header",
                needed: MUX_HEADER_LEN,
                available: self.buf.len() - self.pos,
            }));
        }
        let mut hdr_bytes = [0u8; MUX_HEADER_LEN];
        hdr_bytes.copy_from_slice(&self.buf[self.pos..self.pos + MUX_HEADER_LEN]);
        let header = match MuxHeader::decode(hdr_bytes) {
            Ok(h) => h,
            Err(e) => {
                self.exhausted = true;
                return Some(Err(e));
            }
        };
        let payload_start = self.pos + MUX_HEADER_LEN;
        let payload_end = payload_start + header.length as usize;
        if payload_end > self.buf.len() {
            self.exhausted = true;
            return Some(Err(RealWireError::TruncatedBuffer {
                at: "mux_payload",
                needed: header.length as usize,
                available: self.buf.len() - payload_start,
            }));
        }
        let payload = &self.buf[payload_start..payload_end];
        self.pos = payload_end;
        Some(Ok((header, payload)))
    }
}

/// Decoded slice of the multiplex stream: which tag carried it, and the
/// reassembled bytes. Used by `reassemble_msg_data` so callers can still
/// observe what out-of-band traffic was interleaved with the app stream
/// without having to re-decode the demuxer themselves.
///
/// `out_of_band` (kept for backward compatibility with all S8c-era
/// tests) records `(tag, length)` only: the OOB payload is dropped.
/// `oob_frames` was added in Sinergia 8h to retain the full payload
/// so the event classifier in `events::classify_oob_frame` can produce
/// typed `AerorsyncEvent`s without re-walking the demuxer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassemblyReport {
    /// Concatenated payload of every `MSG_DATA` frame in encounter order.
    pub app_stream: Vec<u8>,
    /// Tag + length of every non-`MSG_DATA` frame observed, in order.
    /// Zero entries when the stream is pure data. Kept for S8c parity.
    pub out_of_band: Vec<(MuxTag, u32)>,
    /// Tag + full payload of every non-`MSG_DATA` frame observed
    /// (Sinergia 8h). Same encounter order as `out_of_band` and always
    /// the same length. Feed pairs into `events::classify_oob_frame`.
    pub oob_frames: Vec<(MuxTag, Vec<u8>)>,
    /// Number of frames consumed overall (data + oob).
    pub frames_consumed: usize,
}

/// Walk every mux frame in `buf`, concatenate the `MSG_DATA` payloads
/// into one contiguous byte vector, and keep a log of out-of-band tags.
///
/// Any demux error (truncated header, truncated payload, invalid high
/// byte) aborts and is returned verbatim: partial reassembly is a
/// design mistake when the output is meant to feed a strict parser.
pub fn reassemble_msg_data(buf: &[u8]) -> Result<ReassemblyReport, RealWireError> {
    let mut app_stream = Vec::new();
    let mut out_of_band = Vec::new();
    let mut oob_frames = Vec::new();
    let mut frames_consumed = 0;
    for frame in MuxDemuxer::new(buf) {
        let (header, payload) = frame?;
        match header.tag {
            MuxTag::Data => app_stream.extend_from_slice(payload),
            other => {
                out_of_band.push((other, header.length));
                oob_frames.push((other, payload.to_vec()));
            }
        }
        frames_consumed += 1;
    }
    Ok(ReassemblyReport {
        app_stream,
        out_of_band,
        oob_frames,
        frames_consumed,
    })
}

// =============================================================================
// Sinergia 8h: Classified reassembly with OOB events.
//
// Two entry points sit on top of `reassemble_msg_data`:
//
// - `reassemble_with_events`     : full pass, classify every OOB frame.
// - `reassemble_until_terminal`  : same, but stop the moment a terminal
//                                  event (per `events::is_terminal`)
//                                  shows up: `app_stream` then ends at
//                                  the last byte BEFORE the terminal
//                                  header, never inside it.
//
// Both return `ClassifiedReassemblyReport`. A non-`None` `terminal`
// field means the stream bailed; the consumer (future S8i driver) maps
// it to a `AerorsyncError` via `events::AerorsyncEvent`.
//
// Design choice: the bail path returns `Ok` with `terminal: Some(...)`
// rather than synthesising a `RealWireError` variant. A remote-driven
// terminal event is structured stream state, not a parser error;
// conflating the two would force every consumer to pattern-match on
// two layers (`Result` + variant) where one suffices.
// =============================================================================

/// Result of `reassemble_with_events` / `reassemble_until_terminal`.
///
/// `terminal` is `Some(event)` only when `reassemble_until_terminal`
/// stops early on a terminal OOB frame (e.g. `MSG_ERROR`). In that
/// case `consumed_bytes` points to the byte immediately AFTER the
/// terminating frame's header + payload: so a caller that wants to
/// inspect or re-drive the trailing bytes can resume from
/// `&buf[report.consumed_bytes..]` if it ever becomes useful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedReassemblyReport {
    pub app_stream: Vec<u8>,
    pub events: Vec<crate::aerorsync::events::AerorsyncEvent>,
    pub terminal: Option<crate::aerorsync::events::AerorsyncEvent>,
    pub consumed_bytes: usize,
    pub frames_consumed: usize,
}

/// Walk every mux frame, classify every OOB frame into a typed
/// `AerorsyncEvent`, never bail. `terminal` is always `None`.
///
/// Equivalent in app_stream contents to `reassemble_msg_data` -
/// pinned by the `reassemble_with_events_app_stream_matches_legacy`
/// regression test.
pub fn reassemble_with_events(buf: &[u8]) -> Result<ClassifiedReassemblyReport, RealWireError> {
    use crate::aerorsync::events::classify_oob_frame;

    let mut app_stream = Vec::new();
    let mut events = Vec::new();
    let mut frames_consumed = 0;
    let mut consumed_bytes = 0;
    for frame in MuxDemuxer::new(buf) {
        let (header, payload) = frame?;
        consumed_bytes += MUX_HEADER_LEN + payload.len();
        match header.tag {
            MuxTag::Data => app_stream.extend_from_slice(payload),
            other => events.push(classify_oob_frame(other, payload)),
        }
        frames_consumed += 1;
    }
    Ok(ClassifiedReassemblyReport {
        app_stream,
        events,
        terminal: None,
        consumed_bytes,
        frames_consumed,
    })
}

/// Same as `reassemble_with_events` but stops at the first terminal
/// OOB frame (per `AerorsyncEvent::is_terminal`). The terminating
/// event is moved into `terminal`; subsequent bytes are NOT consumed.
///
/// **Stop semantics, hardening-pinned**: `app_stream` ends at the byte
/// before the terminating frame's header. No `MSG_DATA` payload that
/// arrives AFTER the terminal frame is ever appended. `consumed_bytes`
/// includes the terminating frame's header + payload but no further
/// bytes. See `reassemble_until_terminal_does_not_consume_data_after_error`.
pub fn reassemble_until_terminal(buf: &[u8]) -> Result<ClassifiedReassemblyReport, RealWireError> {
    use crate::aerorsync::events::classify_oob_frame;

    let mut app_stream = Vec::new();
    let mut events = Vec::new();
    let mut terminal = None;
    let mut frames_consumed = 0;
    let mut consumed_bytes = 0;
    for frame in MuxDemuxer::new(buf) {
        let (header, payload) = frame?;
        consumed_bytes += MUX_HEADER_LEN + payload.len();
        frames_consumed += 1;
        match header.tag {
            MuxTag::Data => app_stream.extend_from_slice(payload),
            other => {
                let event = classify_oob_frame(other, payload);
                if event.is_terminal() {
                    terminal = Some(event);
                    break;
                }
                events.push(event);
            }
        }
    }
    Ok(ClassifiedReassemblyReport {
        app_stream,
        events,
        terminal,
        consumed_bytes,
        frames_consumed,
    })
}

// =============================================================================
// Sinergia 8i: Streaming mux reader + progress counter.
//
// `reassemble_*` above operate on a fully buffered post-preamble stream -
// fine for unit tests with frozen oracle slices, wrong shape for a live
// driver that reads chunks from an SSH channel and needs to emit progress
// ticks while bytes are in flight.
//
// `MuxStreamReader` is the live counterpart: the driver feeds it whatever
// chunks the transport yields (partial frames OK) and polls for one frame
// at a time. An internal `data_bytes_consumed` counter tracks only
// `MSG_DATA` payload bytes, which is the correct denominator for
// per-file progress (OOB traffic does not count against the transfer
// total). Terminal OOB frames lock the reader: subsequent polls return
// `None` so the driver cannot accidentally process app-stream bytes that
// arrived after the remote bailed.
//
// No allocations beyond the input buffer: every popped frame detaches the
// exact header+payload slice from the reader's `Vec<u8>` and hands
// ownership to the caller. Internal buffer grows only while awaiting a
// completed frame; once a frame is returned, its bytes are drained.
// =============================================================================

/// One atomic result of polling the streaming mux reader.
///
/// `Data` carries the payload of a single `MSG_DATA` frame. The caller
/// concatenates these into the app stream for the current protocol phase.
///
/// `Oob` is a classified non-terminal out-of-band event (warnings,
/// info, state markers). The driver forwards these to the `EventSink`.
///
/// `Terminal` is a classified terminal event. The driver MUST translate
/// it via `AerorsyncError::from_oob_event` and abort the session. After
/// `Terminal` is returned once, the reader is locked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxPoll {
    Data(Vec<u8>),
    Oob(crate::aerorsync::events::AerorsyncEvent),
    Terminal(crate::aerorsync::events::AerorsyncEvent),
}

/// Streaming multiplex reader. Decouples SSH read cadence from
/// frame-level consumption. Built for S8i production wiring.
#[derive(Debug, Default)]
pub struct MuxStreamReader {
    buf: Vec<u8>,
    data_bytes_consumed: u64,
    terminal_seen: bool,
}

impl MuxStreamReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a transport-level chunk. `feed` is cheap and O(chunk.len()).
    /// The chunk may contain 0, 1 or N frames and may end mid-frame.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Total `MSG_DATA` payload bytes drained so far. Monotone, excludes
    /// mux header bytes and OOB payloads. Use this as the progress
    /// numerator: the denominator comes from the FileListEntry size.
    pub fn data_bytes_consumed(&self) -> u64 {
        self.data_bytes_consumed
    }

    /// Bytes still held in the internal buffer awaiting frame completion.
    /// Exposed for diagnostics; a healthy stream flushes to 0 between
    /// frame boundaries.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// `true` after a terminal OOB event has been surfaced. Subsequent
    /// `poll_frame` calls return `None`.
    pub fn terminal_seen(&self) -> bool {
        self.terminal_seen
    }

    /// Attempt to pop one complete frame. Returns `None` when:
    ///
    /// - fewer than `MUX_HEADER_LEN` bytes are buffered, OR
    /// - the header is present but the payload is still in flight, OR
    /// - a terminal event has already been observed (reader is locked).
    ///
    /// Returns `Some(Err(...))` on a malformed header: this is a hard
    /// protocol error that must abort the session. The reader is NOT
    /// auto-locked in this case (the driver decides whether to retry or
    /// bail); callers that want the locked behaviour should flip
    /// `terminal_seen` themselves or stop polling.
    pub fn poll_frame(&mut self) -> Option<Result<MuxPoll, RealWireError>> {
        use crate::aerorsync::events::classify_oob_frame;

        if self.terminal_seen {
            return None;
        }
        if self.buf.len() < MUX_HEADER_LEN {
            return None;
        }
        let mut hdr_bytes = [0u8; MUX_HEADER_LEN];
        hdr_bytes.copy_from_slice(&self.buf[..MUX_HEADER_LEN]);
        let header = match MuxHeader::decode(hdr_bytes) {
            Ok(h) => h,
            Err(e) => return Some(Err(e)),
        };
        let payload_len = header.length as usize;
        if self.buf.len() < MUX_HEADER_LEN + payload_len {
            return None;
        }
        // Drain the header.
        self.buf.drain(..MUX_HEADER_LEN);
        // Collect the payload. `drain().collect()` moves the bytes into a
        // fresh Vec owned by the caller; the reader's buffer shrinks by
        // the exact amount consumed.
        let payload: Vec<u8> = self.buf.drain(..payload_len).collect();
        match header.tag {
            MuxTag::Data => {
                self.data_bytes_consumed += payload.len() as u64;
                Some(Ok(MuxPoll::Data(payload)))
            }
            other => {
                let event = classify_oob_frame(other, &payload);
                if event.is_terminal() {
                    self.terminal_seen = true;
                    Some(Ok(MuxPoll::Terminal(event)))
                } else {
                    Some(Ok(MuxPoll::Oob(event)))
                }
            }
        }
    }
}

// =============================================================================
// Section 4: rsync varint / varlong primitives (S8d)
//
// These are rsync-specific encodings, NOT Google protobuf varints. The
// first byte carries a leading-1-bit run whose length equals the number
// of additional bytes that follow; the remaining low bits of the first
// byte combine with the subsequent bytes as little-endian payload. See
// `INT_BYTE_EXTRA` above and rsync 3.2.7 `io.c:1794-1898` for the
// canonical definition.
// =============================================================================

/// Decode a rsync varint from the start of `buf`. Returns the decoded
/// signed 32-bit value (widened to `i64` for uniform call-sites) and the
/// number of bytes consumed.
///
/// Mirrors `io.c::read_varint`. Values in `0x00..=0x7F` encode as a
/// single byte; wider values pack the high bits of the top byte into the
/// first wire byte alongside the leading-1-bit marker.
pub fn decode_varint(buf: &[u8]) -> Result<(i64, usize), RealWireError> {
    if buf.is_empty() {
        return Err(RealWireError::TruncatedBuffer {
            at: "varint_first_byte",
            needed: 1,
            available: 0,
        });
    }
    let ch = buf[0];
    let extra = INT_BYTE_EXTRA[(ch / 4) as usize] as usize;
    if extra == 0 {
        // Single-byte encoding: first byte MSB clear, value fits in
        // 7 bits so there is no sign-extension concern.
        return Ok((i64::from(ch), 1));
    }
    if extra > 4 {
        // A varint can carry at most int32, i.e. 4 extra bytes after the
        // marker. Surface the rsync overflow path rather than silently
        // producing a bogus value.
        return Err(RealWireError::VarintOverflow { first_byte: ch });
    }
    if 1 + extra > buf.len() {
        return Err(RealWireError::TruncatedBuffer {
            at: "varint_payload",
            needed: extra,
            available: buf.len() - 1,
        });
    }
    let bit: u8 = 1u8 << (8 - extra as u8);
    let mut u = [0u8; 4];
    u[..extra].copy_from_slice(&buf[1..1 + extra]);
    // Stash the high bits of the first byte (after stripping the marker)
    // into u[extra]. If extra == 4 the high bits occupy the final byte,
    // otherwise they go into the next free slot.
    if extra < 4 {
        u[extra] = ch & (bit - 1);
    }
    let raw = u32::from_le_bytes(u) as i32;
    Ok((i64::from(raw), 1 + extra))
}

/// Encode a signed 32-bit value as a rsync varint. Mirrors
/// `io.c::write_varint`.
pub fn encode_varint(x: i32) -> Vec<u8> {
    let mut b = [0u8; 5];
    let le = (x as u32).to_le_bytes();
    b[1..5].copy_from_slice(&le);

    let mut cnt: usize = 4;
    while cnt > 1 && b[cnt] == 0 {
        cnt -= 1;
    }
    let bit: u8 = 1u8 << (7 - cnt as u8 + 1);

    if b[cnt] >= bit {
        cnt += 1;
        b[0] = !(bit - 1);
    } else if cnt > 1 {
        // bit*2 fits in u8 because `cnt >= 2` implies `bit <= 0x40`.
        b[0] = b[cnt] | !(bit.wrapping_mul(2).wrapping_sub(1));
    } else {
        b[0] = b[1];
    }

    b[..cnt].to_vec()
}

/// Decode a rsync varlong from the start of `buf` with the given
/// `min_bytes` floor. Mirrors `io.c::read_varlong`.
///
/// Unlike `decode_varint`, the varlong always reads at least
/// `min_bytes` bytes, then potentially `extra` more if the first byte
/// signals a wider encoding. Used in the file-list for file size
/// (`min_bytes=3`), mtime (`min_bytes=4`), atime, crtime.
pub fn decode_varlong(buf: &[u8], min_bytes: u8) -> Result<(i64, usize), RealWireError> {
    if min_bytes == 0 || min_bytes > 8 {
        // Defensive: rsync calls varlong with min_bytes in {3, 4}; any
        // other value would indicate a caller bug.
        return Err(RealWireError::VarintOverflow { first_byte: 0 });
    }
    let min_bytes = min_bytes as usize;
    if buf.len() < min_bytes {
        return Err(RealWireError::TruncatedBuffer {
            at: "varlong_min_bytes",
            needed: min_bytes,
            available: buf.len(),
        });
    }
    let first = buf[0];
    let extra = INT_BYTE_EXTRA[(first / 4) as usize] as usize;
    if min_bytes + extra > 9 {
        return Err(RealWireError::VarintOverflow { first_byte: first });
    }
    if buf.len() < min_bytes + extra {
        return Err(RealWireError::TruncatedBuffer {
            at: "varlong_extra",
            needed: min_bytes + extra,
            available: buf.len(),
        });
    }
    // The rsync C algorithm reads `min_bytes` bytes into b2, copies
    // b2[1..min_bytes] into u.b[0..min_bytes-1], then optionally reads
    // `extra` more bytes into u.b[min_bytes-1..min_bytes-1+extra]. The
    // high-bit-stripped first byte lands at u.b[min_bytes + extra - 1].
    let mut u = [0u8; 9];
    u[..min_bytes - 1].copy_from_slice(&buf[1..min_bytes]);
    if extra > 0 {
        u[min_bytes - 1..min_bytes - 1 + extra].copy_from_slice(&buf[min_bytes..min_bytes + extra]);
        let bit: u8 = 1u8 << (8 - extra as u8);
        u[min_bytes + extra - 1] = first & (bit - 1);
    } else {
        u[min_bytes - 1] = first;
    }
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&u[..8]);
    let raw = i64::from_le_bytes(arr);
    Ok((raw, min_bytes + extra))
}

/// Encode an `i64` as a rsync varlong with the given `min_bytes` floor.
/// Mirrors `io.c::write_varlong`.
///
/// `min_bytes` must be 3 to 8, the widths at which every `i64` reads
/// back: `read_varlong` takes at most 6 bytes past the floor, and a value
/// of 2^56 or more needs 9 bytes in all, so at width 1 or 2 its marker
/// would be read as a shorter field, another value, with the rest left
/// for the next field. rsync itself uses widths 3 and 4.
pub fn encode_varlong(x: i64, min_bytes: u8) -> Vec<u8> {
    assert!(
        (3..=8).contains(&min_bytes),
        "min_bytes must be in 3..=8, the widths that carry every i64, got {min_bytes}"
    );
    let min_bytes = min_bytes as usize;
    let mut b = [0u8; 9];
    b[1..9].copy_from_slice(&(x as u64).to_le_bytes());

    let mut cnt: usize = 8;
    while cnt > min_bytes && b[cnt] == 0 {
        cnt -= 1;
    }
    // `io.c` computes `7 - cnt + min_bytes` in `int`. Here `cnt` reaches 8
    // for any value of 2^56 and above, so the subtraction must not happen
    // in `u8` before the addition (it overflowed, and panicked in debug).
    let bit: u8 = 1u8 << (7 + min_bytes - cnt);

    if b[cnt] >= bit {
        cnt += 1;
        b[0] = !(bit - 1);
    } else if cnt > min_bytes {
        b[0] = b[cnt] | !(bit.wrapping_mul(2).wrapping_sub(1));
    } else {
        b[0] = b[cnt];
    }

    b[..cnt].to_vec()
}

// =============================================================================
// Section 5: File-list entry decoder (S8d)
//
// The rsync file-list is a sequence of `send_file_entry` records, each
// carrying flags + path + size + times + mode + uid/gid (optionally
// with stringified names) + optional checksum. The list ends with a
// terminator: a bare zero byte in the classic encoding, or a varint(0)
// when `CF_VARINT_FLIST_FLAGS` is negotiated.
//
// Field order mirrors `flist.c::send_file_entry` / `recv_file_entry` in
// rsync 3.2.7, restricted to protocol ≥ 31 + regular file + non-hlink.
// Device, symlink, and hardlink paths will ship in a later sinergia.
// =============================================================================

// --- XMIT flag constants (rsync.h, protocol 30+) -----------------------------

pub const XMIT_TOP_DIR: u32 = 1 << 0;
pub const XMIT_SAME_MODE: u32 = 1 << 1;
pub const XMIT_EXTENDED_FLAGS: u32 = 1 << 2;
pub const XMIT_SAME_UID: u32 = 1 << 3;
pub const XMIT_SAME_GID: u32 = 1 << 4;
pub const XMIT_SAME_NAME: u32 = 1 << 5;
pub const XMIT_LONG_NAME: u32 = 1 << 6;
pub const XMIT_SAME_TIME: u32 = 1 << 7;
pub const XMIT_SAME_RDEV_MAJOR: u32 = 1 << 8;
pub const XMIT_NO_CONTENT_DIR: u32 = 1 << 8;
pub const XMIT_HLINKED: u32 = 1 << 9;
pub const XMIT_USER_NAME_FOLLOWS: u32 = 1 << 10;
pub const XMIT_GROUP_NAME_FOLLOWS: u32 = 1 << 11;
pub const XMIT_HLINK_FIRST: u32 = 1 << 12;
pub const XMIT_IO_ERROR_ENDLIST: u32 = 1 << 12;
pub const XMIT_MOD_NSEC: u32 = 1 << 13;
pub const XMIT_SAME_ATIME: u32 = 1 << 14;

// --- Public option / outcome / entry types ----------------------------------

/// Caller-supplied context needed to decode a file-list entry. The rsync
/// wire format is not self-describing: several fields are gated by
/// command-line options (`--checksum`, `--numeric-ids`, `-o/-g`, …) and
/// by negotiated compat flags. This struct captures what is needed to
/// walk the bytes unambiguously.
#[derive(Debug, Clone, Copy)]
pub struct FileListDecodeOptions {
    /// Negotiated protocol version (31 or 32 in current transcripts).
    pub protocol: u32,
    /// `CF_VARINT_FLIST_FLAGS` was negotiated: flags are encoded as a
    /// varint instead of a 1-or-2 byte `XMIT_EXTENDED_FLAGS`-gated
    /// sequence.
    pub xfer_flags_as_varint: bool,
    /// `--checksum` is active on the wire, so each regular-file entry
    /// carries `csum_len` trailing bytes.
    pub always_checksum: bool,
    /// Length of the negotiated checksum (xxh128 = 16, md5 = 16, md4 =
    /// 16, sha1 = 20, …).
    pub csum_len: usize,
    /// `-o` / `--owner` equivalent: uid field is present when
    /// `XMIT_SAME_UID` is not set.
    pub preserve_uid: bool,
    /// `-g` / `--group` equivalent: gid field is present when
    /// `XMIT_SAME_GID` is not set.
    pub preserve_gid: bool,
    /// `-A` / `--acls` was negotiated, so every non-symlink entry carries
    /// an access ACL after the checksum (and a directory also carries a
    /// default ACL). Symlinks skip ACL entirely, matching
    /// `flist.c::send_file_entry` / `receive_acl`. Off by default: the
    /// frozen oracles were captured without `-A`, and leaving it off is
    /// what keeps their byte-pinned path unchanged.
    pub preserve_acls: bool,
    /// `-X` / `--xattrs` was negotiated, so every entry carries a
    /// trailing xattr blob - including entries whose file has no
    /// extended attribute at all, where the blob is still `00 00`
    /// (measured, `04-xattr-wire-evidence.md` §4.1). The blob's presence
    /// is keyed on this option alone and never on the entry contents,
    /// because the wire is not self-describing here.
    ///
    /// Off by default: the frozen oracles were captured without `-X`, and
    /// leaving it off is what keeps their byte-pinned path unchanged.
    pub preserve_xattrs: bool,
    /// `-l` / `--links`: a symlink entry carries its target. Without it the
    /// sender still lists the symlink, with no target on the wire
    /// (`flist.c::send_file_entry` gates the target on `preserve_links`),
    /// so the target is keyed on this option and never on the mode alone.
    pub preserve_links: bool,
    /// `-D` / `--devices`: a character or block device entry carries its
    /// device number. Without it the device is still listed, with no
    /// number on the wire.
    pub preserve_devices: bool,
    /// `-D` / `--specials`: below protocol 31 a fifo or socket entry
    /// carries a device number too; from 31 on it never does.
    pub preserve_specials: bool,
    /// [`CF_SAFE_FLIST`] was negotiated. rsync's own sender puts a nonzero
    /// I/O error into the end marker only in a session with a safe file
    /// list (`flist.c::send_file_list` passes the error only when
    /// `use_safe_inc_flist` is set), and its receiver exits on the classic
    /// extended marker otherwise ("Invalid flist flag"). rsync sets it from this bit
    /// or from protocol 31 on (`compat.c::setup_protocol`:
    /// `(compat_flags & CF_SAFE_FLIST) || protocol_version >= 31`, the same
    /// line in 3.1.3, 3.2.7 and 3.5.2), so
    /// [`FileListDecodeOptions::has_safe_file_list`] reads both and
    /// [`encode_file_list_terminator_with_io_error`] refuses only when
    /// neither holds and the flags are classic: with varint flags the
    /// receiver reads the error after the zero flags whatever this says
    /// (`flist.c::recv_file_list`), and only the classic extended marker
    /// needs `use_safe_inc_flist`. The decoder reads the marker whatever
    /// this says: reading it is harmless, only writing the classic marker
    /// to a peer without a safe file list breaks the session.
    pub safe_file_list: bool,
    /// Refuse a path or a symlink target that is not UTF-8 with
    /// [`RealWireError::NonUtf8Name`]: on decode as soon as the field is
    /// complete, and on encode before a byte of the entry is written. The
    /// product writes UTF-8 names only, and refusing at the field, before
    /// the rest of the entry arrives, keeps a connection lost later in the
    /// entry from turning the refusal into a truncation a fallback may
    /// retry. Off for a caller of the codec alone, which gets and sends the
    /// bytes as they are (see [`FileListEntry::path`]).
    pub require_utf8_names: bool,
}

impl FileListDecodeOptions {
    /// Whether the session has a safe file list, rsync's
    /// `use_safe_inc_flist`: [`Self::safe_file_list`] or protocol 31 and
    /// later.
    pub fn has_safe_file_list(&self) -> bool {
        self.safe_file_list || self.protocol >= 31
    }

    /// Defaults tailored for the S8a frozen oracle capture: rsync 3.2.7
    /// with protocol 32, `--checksum` active, xxh128 negotiated,
    /// `CF_VARINT_FLIST_FLAGS` on, and the `-logD` of its flag string.
    pub fn frozen_oracle_default() -> Self {
        Self {
            protocol: 32,
            xfer_flags_as_varint: true,
            always_checksum: true,
            csum_len: 16,
            preserve_uid: true,
            preserve_gid: true,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: true,
            preserve_specials: true,
            safe_file_list: true,
            require_utf8_names: false,
        }
    }
}

/// What one file-list entry inherits from the entry sent **before it on
/// the wire**: the path that `XMIT_SAME_NAME` compresses against, and the
/// values that `XMIT_SAME_MODE`, `XMIT_SAME_TIME`, `XMIT_SAME_UID` and
/// `XMIT_SAME_GID` stand for. Mirrors the function-local statics of
/// `flist.c::recv_file_entry` / `send_file_entry` in rsync 3.2.7, which
/// start at zero and the empty name.
///
/// Three facts measured on the wire (the `p1-up` and `p1c-dl` captures)
/// fix the shape of this type:
///
/// - the reference is the previous entry **as sent**, not as sorted, so
///   the state follows the byte stream and never a sorted list;
/// - the state **crosses segments** under incremental recursion: the first
///   entry of segment "d" compresses its name against the last entry of
///   the segment before it, so one state lives for the whole session
///   direction, not for one list;
/// - end-of-list leaves the state untouched, and a failed decode must not
///   touch it either (a truncated entry is retried once more bytes arrive).
///
/// uid and gid only move when `-o` / `-g` put them on the wire, and the
/// device major (what `XMIT_SAME_RDEV_MAJOR` stands for) only when a device
/// number is on the wire. The
/// product profile (`-ltp`) sets `XMIT_SAME_UID|XMIT_SAME_GID` on entries
/// that carry no id at all (the `p7-*-product` captures), so the bits
/// alone never mean "an id exists".
///
/// Decoder and encoder each own one instance per direction. Nanoseconds
/// are not part of it: rsync resets them to zero unless `XMIT_MOD_NSEC`
/// is set on the entry itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileListCodecState {
    name: Option<Vec<u8>>,
    mode: u32,
    mtime: i64,
    uid: i64,
    gid: i64,
    rdev_major: u32,
}

impl FileListCodecState {
    /// The state before the first entry of a session direction.
    pub fn new() -> Self {
        Self::default()
    }

    /// Full path of the previous entry on the wire, `None` before the first.
    pub fn previous_name(&self) -> Option<&[u8]> {
        self.name.as_deref()
    }

    /// Record `entry` as the previous entry on the wire.
    fn advance(&mut self, entry: &FileListEntry, options: &FileListDecodeOptions) {
        self.name = Some(entry.path.clone());
        self.mode = entry.mode;
        self.mtime = entry.mtime;
        // The inherited id is the one last sent on the wire. Under `-o` an
        // entry reaches here with a uid unless it sets XMIT_SAME_UID (the
        // encoder refuses a missing one, the decoder always fills it), and
        // `None` under XMIT_SAME_UID is the inheritance itself. Same for
        // the gid.
        if options.preserve_uid {
            if let Some(uid) = entry.uid {
                self.uid = uid;
            }
        }
        if options.preserve_gid {
            if let Some(gid) = entry.gid {
                self.gid = gid;
            }
        }
        if let Some(rdev) = entry.rdev {
            self.rdev_major = rdev.major;
        }
    }
}

/// What `decode_file_list_entry` yielded. The caller then either
/// appends the entry to its working file-list or finalises the list.
///
/// The `Entry` variant is far larger than `EndOfList` - X.2a pushed
/// `FileListEntry` past clippy's 200-byte threshold - but boxing it would
/// be a pessimisation here, not a fix. This enum is only ever built as an
/// immediate return value and matched on the spot: every construction
/// site is a `return Ok((…, cursor))` and every consumer destructures it
/// straight away, moving the `FileListEntry` into the caller's file-list.
/// It is never held in a collection, which is the case the lint exists
/// for. Boxing would add a heap allocation and a free per decoded entry
/// on the file-list path - precisely the path the recursive tree sync
/// (Y-RSC.7) will make hot - to save memory that is never actually held.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileListDecodeOutcome {
    Entry(FileListEntry),
    EndOfList {
        /// IO error code carried by the terminator varint in protocol
        /// 31+ with `CF_VARINT_FLIST_FLAGS`. Zero for the happy path.
        io_error: i32,
    },
}

/// rsync's `MAX_FULL_DATUM` (`xattrs.c`): an xattr value of at most this
/// many bytes travels inline inside the file-list entry. A strictly
/// larger value is replaced in the entry by a 16-byte digest and shipped
/// out of band in a later section, with `datum_len` still carrying the
/// real length.
///
/// Measured at the byte against rsync 3.2.7 (32 inline, 33 out of band):
/// `docs/dev/roadmap/APPENDIX-AERORSYNC/04-xattr-wire-evidence.md` §4.5.
pub const MAX_FULL_DATUM: usize = 32;

/// Wire-side copies of the filesystem policy ceilings. They live here so a
/// hostile peer is rejected while the file list is still being decoded,
/// before the streaming receiver can grow its retry buffer without bound.
pub const MAX_XATTR_PAIRS: usize = 256;
pub const MAX_XATTR_NAME_LEN: usize = 255;
pub const MAX_XATTR_TOTAL_BYTES: usize = 1024 * 1024;

/// Length of the digest rsync substitutes for an over-threshold value in
/// the file-list entry. Measured to be **MD5** of the value
/// (`06-xattr-oob-wire-evidence.md` §1), not merely assumed.
pub const XATTR_DIGEST_LEN: usize = 16;

/// The value side of an extended attribute. Two shapes because the wire
/// has two: rsync inlines a value of at most [`MAX_FULL_DATUM`] bytes in
/// the file-list entry, and replaces anything larger with a digest,
/// shipping the bytes in a later per-file section.
///
/// Modelling this as an enum rather than as "a `Vec<u8>` plus an optional
/// digest" is deliberate: after decoding an entry, a large attribute's
/// bytes are genuinely not known yet, and a `Vec` would have to lie about
/// that by being empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XattrDatum {
    /// The value itself, carried in the entry. Always used by a sender,
    /// which has the bytes in hand; the encoder decides from the length
    /// whether the wire gets the value or its digest.
    Inline(Vec<u8>),
    /// Decoded from an entry whose value was too large to inline: the
    /// declared real length and the digest that stood in for the bytes.
    /// [`resolve_xattr_datum_section`] turns this back into
    /// [`XattrDatum::Inline`] once the out-of-band section arrives.
    Deferred {
        /// The value's real length, which the entry carries verbatim in
        /// `datum_len` even though the bytes are elsewhere.
        len: usize,
        digest: [u8; XATTR_DIGEST_LEN],
    },
}

impl XattrDatum {
    /// The value's length, known in both shapes.
    pub fn len(&self) -> usize {
        match self {
            XattrDatum::Inline(v) => v.len(),
            XattrDatum::Deferred { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True when this value is too large to ride inside the entry and
    /// therefore travels in the out-of-band section.
    pub fn is_out_of_band(&self) -> bool {
        self.len() > MAX_FULL_DATUM
    }

    /// The bytes, when they are actually known.
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            XattrDatum::Inline(v) => Some(v),
            XattrDatum::Deferred { .. } => None,
        }
    }
}

/// One extended attribute carried by a file-list entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XattrPair {
    /// Attribute name including its namespace prefix (`user.foo`) but
    /// WITHOUT the trailing NUL. The NUL is a wire artifact that the
    /// codec appends on encode and strips on decode; rsync's `name_len`
    /// counts it, so on the wire `name_len == name.len() + 1`.
    pub name: String,
    /// The value. Not NUL-terminated and not necessarily text:
    /// `datum_len` is authoritative and embedded NUL bytes pass through
    /// intact (measured, `04-xattr-wire-evidence.md` §4.3).
    pub datum: XattrDatum,
}

impl XattrPair {
    /// Build a pair from bytes in hand. This is what a sender always
    /// uses: it has the value, and the encoder works out whether the wire
    /// carries it or its digest.
    pub fn inline(name: impl Into<String>, value: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            datum: XattrDatum::Inline(value.into()),
        }
    }
}

/// A file-list xattr set is either a full literal or a back-reference to
/// a set already sent earlier in this session. `xattrs.c::send_xattr`
/// opens the blob with `write_varint(ndx + 1)`: `ndx >= 0` selects an
/// identical set already on the wire and the payload is that index
/// alone, while `ndx == -1` sends the full list, written as marker 0.
/// `Reference(i)` is the 0-based index of that earlier set (measured,
/// `12-multi-entry-wire-evidence.md` point 3: wire `03` is
/// `Reference(2)`). The codec does not resolve references: that needs a
/// per-session table the recursive file-list will own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XattrWireEntry {
    Literal(Vec<XattrPair>),
    Reference(u32),
}

impl XattrWireEntry {
    /// Pairs in the literal form; a reference carries none inline, its
    /// set lives in the session table.
    pub fn literal_len(&self) -> usize {
        match self {
            XattrWireEntry::Literal(pairs) => pairs.len(),
            XattrWireEntry::Reference(_) => 0,
        }
    }
}

/// MD5 of an xattr value, the digest rsync puts in the entry in place of
/// an over-threshold value (`06-xattr-oob-wire-evidence.md` §1).
pub fn xattr_value_digest(value: &[u8]) -> [u8; XATTR_DIGEST_LEN] {
    use md5::{Digest, Md5};
    let mut hasher = Md5::new();
    hasher.update(value);
    let out = hasher.finalize();
    let mut digest = [0u8; XATTR_DIGEST_LEN];
    digest.copy_from_slice(&out);
    digest
}

/// Literal ACL flag bits from rsync 3.2.7 `acls.c`. One byte on the wire.
pub const ACL_XMIT_USER_OBJ: u8 = 1 << 0;
pub const ACL_XMIT_GROUP_OBJ: u8 = 1 << 1;
pub const ACL_XMIT_MASK_OBJ: u8 = 1 << 2;
pub const ACL_XMIT_OTHER_OBJ: u8 = 1 << 3;
pub const ACL_XMIT_NAME_LIST: u8 = 1 << 4;
pub const ACL_XMIT_FLAGS_MASK: u8 = 0x1f;

/// Low bits of a named-entry `xbits` varint (`acls.c`).
pub const ACL_NAME_FOLLOWS: u8 = 1;
pub const ACL_NAME_IS_USER: u8 = 2;
pub const ACL_XBITS_FLAGS_MASK: u8 = 0x03;
pub const ACL_ACCESS_MAX: u8 = 7;
pub const ACL_XBITS_MAX: u8 = (ACL_ACCESS_MAX << 2) | ACL_XBITS_FLAGS_MASK;

/// Peer-supplied ceilings for one ACL. A count above this is a hostile
/// blob, not a frame boundary: the driver must abort rather than retry.
pub const MAX_ACL_NAMED_ENTRIES: usize = 256;
pub const MAX_ACL_NAME_LEN: usize = 255;

/// A file-list ACL is either a full literal or a back-reference to an
/// ACL already sent in this session (`write_varint(ndx + 1)` with
/// `ndx >= 0`). The codec does not resolve references: that needs a
/// per-session table the recursive file-list will own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AclWireEntry {
    Literal(RsyncAcl),
    Reference(u32),
}

/// POSIX ACL body as rsync puts it on the wire. Object permissions that
/// rsync can infer from the file mode are omitted (`None`); B1 preserves
/// that shape instead of reconstructing the policy.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RsyncAcl {
    pub user_obj: Option<u8>,
    pub group_obj: Option<u8>,
    pub mask_obj: Option<u8>,
    pub other_obj: Option<u8>,
    pub names: Vec<AclNamedEntry>,
}

impl RsyncAcl {
    pub fn empty() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclPrincipal {
    User,
    Group,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclNamedEntry {
    pub id: u32,
    pub principal: AclPrincipal,
    pub access: u8,
    pub name: Option<String>,
}

/// Access ACL plus the optional default ACL a directory carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileListAcls {
    pub access: AclWireEntry,
    pub default: Option<AclWireEntry>,
}

/// Decoded file-list entry, protocol 30 and later: a regular file, a
/// directory, a symlink, a device or a special file. Every `XMIT_SAME_*`
/// field holds the resolved value (the one inherited from
/// [`FileListCodecState`]), and `flags` keeps the raw wire bits, so
/// re-encoding reproduces the original bytes. Each optional field is
/// present exactly when the session and the flags put it on the wire, and
/// the encoder refuses an entry that disagrees (see
/// [`try_encode_file_list_entry`]). Hard-link followers are not modelled:
/// a follower is refused with [`RealWireError::HardlinkUnsupported`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileListEntry {
    pub flags: u32,
    /// Path relative to the transfer root, as rsync sends it: bytes, not
    /// text. rsync puts a filename's bytes on the wire unchanged, and a
    /// name that is not UTF-8 (measured, `b1-nonutf8-dl`: `nu/caf\xe9.txt`)
    /// is a legal entry. Whether a caller can use such a name is the
    /// caller's policy; [`FileListEntry::path_lossy`] is for logs and errors.
    pub path: Vec<u8>,
    pub size: i64,
    pub mtime: i64,
    /// Nanoseconds of `mtime`, present iff the protocol is 31 or later and
    /// `XMIT_MOD_NSEC` is set.
    pub mtime_nsec: Option<i32>,
    pub mode: u32,
    /// Present iff `-o` was negotiated: the entry's own uid, or under
    /// `XMIT_SAME_UID` the inherited one (the encoder also takes `None`
    /// there).
    pub uid: Option<i64>,
    /// Present iff the name is on the wire: `-o`, no `XMIT_SAME_UID` and
    /// `XMIT_USER_NAME_FOLLOWS`. It may be empty.
    pub uid_name: Option<String>,
    /// As `uid`, for `-g` and `XMIT_SAME_GID`.
    pub gid: Option<i64>,
    /// As `uid_name`, for `-g`, `XMIT_SAME_GID` and
    /// `XMIT_GROUP_NAME_FOLLOWS`.
    pub gid_name: Option<String>,
    /// Raw checksum bytes for a regular file when `always_checksum` is
    /// active. Length equals `options.csum_len`; empty otherwise. Always empty for
    /// symlink entries: from proto 28 onward `flist.c` sends the flist
    /// checksum only for `S_ISREG` entries.
    pub checksum: Vec<u8>,
    /// Symlink target, present iff this entry's `mode` is `S_IFLNK` and
    /// `-l` was negotiated (without it rsync lists the symlink and sends no
    /// target: measured, `b1-dev-dl-nolinks`). `None` for every other
    /// entry, so the encoder emits zero extra bytes for them and the
    /// byte-pinned regular-file path is provably unchanged (the
    /// frozen-oracle tests are the regression proof). Bytes, like the path:
    /// rsync sends the target unchanged. rsync proto >= 30 wire shape:
    /// `write_varint(len)` then `len` raw target bytes, placed after the
    /// uid/gid block and the device number and before the trailing
    /// checksum (mirrors `flist.c::send_file_entry`'s `S_ISLNK` branch).
    pub symlink_target: Option<Vec<u8>>,
    /// Device number, present iff this entry is a character or block
    /// device and `-D` was negotiated (or, below protocol 31, a fifo or
    /// socket under `--specials`). `None` for everything else, and for a
    /// device listed without `-D`, whose number is not on the wire.
    pub rdev: Option<Rdev>,
    /// Extended attributes, present iff `-X` was negotiated for the
    /// session (`FileListDecodeOptions::preserve_xattrs`). Three states,
    /// all measured on rsync 3.2.7 (`04-xattr-wire-evidence.md` §4.1):
    ///
    /// | State | Wire | Here |
    /// |---|---|---|
    /// | `-X` not negotiated | zero bytes | `None` |
    /// | `-X` negotiated, file has no xattr | `00 00` | `Some(Literal(vec![]))` |
    /// | `-X` negotiated, file has xattrs | `00 <count> …` | `Some(Literal(vec![..]))` |
    /// | `-X` negotiated, set already sent | `<ndx+1>` alone | `Some(Reference(i))` |
    ///
    /// `Some(Literal(vec![]))` is NOT the same as `None`: with `-X` active
    /// the blob is mandatory on the wire, so the encoder still emits its
    /// two bytes. Conflating the two would desynchronise the stream.
    ///
    /// Unlike `symlink_target` this is not gated on `mode`: rsync sends
    /// the blob for symlink entries too (`flist.c::send_file_entry` gates
    /// it on `preserve_xattrs` alone, with no `S_ISLNK` exclusion - that
    /// exclusion applies to ACLs, not xattrs). References stay unresolved
    /// here, like the ACL ones: a session table owns that.
    pub xattrs: Option<XattrWireEntry>,
    /// POSIX ACLs, present iff `-A` was negotiated
    /// (`FileListDecodeOptions::preserve_acls`) and this entry is not a
    /// symlink. Three states, matching the xattr field:
    ///
    /// | State | Wire | Here |
    /// |---|---|---|
    /// | `-A` not negotiated, or symlink | zero bytes | `None` |
    /// | `-A` negotiated, no extra ACL | literal with flags 0 | `Some` with empty objects |
    /// | `-A` negotiated, ACL present | literal or reference | `Some(...)` |
    ///
    /// Directories also carry `FileListAcls::default`. The codec keeps
    /// references unresolved: a later session table owns that.
    pub acls: Option<FileListAcls>,
}

impl FileListEntry {
    /// The path for logs and error messages: never fails, a byte that is
    /// not UTF-8 shows as U+FFFD.
    pub fn path_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.path)
    }
}

/// A device number as rsync puts it on the wire: major and minor, each a
/// 32-bit value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rdev {
    pub major: u32,
    pub minor: u32,
}

/// rsync's `MAXPATHLEN` on Linux. A path, relative to the transfer root,
/// must be shorter than this (`l1 + l2 >= MAXPATHLEN` is an overflow in
/// `recv_file_entry`), and so must a symlink target. A sender on a
/// platform with a smaller `MAXPATHLEN` (macOS: 1024) never exceeds it.
pub const MAXPATHLEN: usize = 4096;

/// POSIX `S_IFMT` mask and file-type values. Used to gate checksum,
/// symlink, device and directory wire handling on the entry mode exactly
/// like rsync's `S_ISREG` / `S_ISLNK` / `S_ISDIR` / `IS_DEVICE` /
/// `IS_SPECIAL`.
pub const S_IFMT: u32 = 0o170000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFIFO: u32 = 0o010000;
pub const S_IFSOCK: u32 = 0o140000;

/// True for a character or block device (rsync's `IS_DEVICE`).
#[inline]
pub fn is_device_mode(mode: u32) -> bool {
    matches!(mode & S_IFMT, S_IFCHR | S_IFBLK)
}

/// True for a fifo or a socket (rsync's `IS_SPECIAL`).
#[inline]
pub fn is_special_mode(mode: u32) -> bool {
    matches!(mode & S_IFMT, S_IFIFO | S_IFSOCK)
}

/// Whether an entry of `mode` carries a device number under `options`.
/// Mirrors the condition of `flist.c::send_file_entry` /
/// `recv_file_entry`.
fn carries_rdev(mode: u32, options: &FileListDecodeOptions) -> bool {
    (options.preserve_devices && is_device_mode(mode))
        || (options.preserve_specials && is_special_mode(mode) && options.protocol < 31)
}

/// True when `mode`'s file-type bits mark a regular file. Mirrors libc
/// `S_ISREG`, the gate rsync uses for the per-entry `--checksum` bytes.
#[inline]
pub fn is_regular_mode(mode: u32) -> bool {
    (mode & S_IFMT) == S_IFREG
}

/// True when `mode`'s file-type bits mark a symbolic link. Mirrors the
/// libc `S_ISLNK` macro so the wire codec keys symlink-target presence
/// on exactly the same condition stock rsync does.
#[inline]
pub fn is_symlink_mode(mode: u32) -> bool {
    (mode & S_IFMT) == S_IFLNK
}

/// True when `mode`'s file-type bits mark a directory. Mirrors libc
/// `S_ISDIR` so a negotiated `-A` session emits the default-ACL slot
/// on the same condition stock rsync does.
#[inline]
pub fn is_directory_mode(mode: u32) -> bool {
    (mode & S_IFMT) == S_IFDIR
}

/// [`FileListDecodeOptions::require_utf8_names`]: refuse a complete path or
/// symlink target that is not UTF-8, at the field. With the option off the
/// bytes pass as rsync sent them.
fn check_utf8_name(bytes: &[u8], options: &FileListDecodeOptions) -> Result<(), RealWireError> {
    if !options.require_utf8_names {
        return Ok(());
    }
    std::str::from_utf8(bytes)
        .map(|_| ())
        .map_err(|e| RealWireError::NonUtf8Name {
            offset: e.valid_up_to(),
        })
}

/// Read `len` bytes from `buf[offset..]` and interpret them as UTF-8, for
/// a field that is text on the wire (an owner or group name, an ACL name).
fn read_utf8_slice(buf: &[u8], offset: usize, len: usize) -> Result<String, RealWireError> {
    let end = offset
        .checked_add(len)
        .ok_or(RealWireError::InvalidNameLen {
            declared: len,
            available: buf.len().saturating_sub(offset),
        })?;
    if end > buf.len() {
        return Err(RealWireError::InvalidNameLen {
            declared: len,
            available: buf.len().saturating_sub(offset),
        });
    }
    match std::str::from_utf8(&buf[offset..end]) {
        Ok(s) => Ok(s.to_string()),
        Err(e) => Err(RealWireError::NonUtf8Name {
            offset: offset + e.valid_up_to(),
        }),
    }
}

/// Decode the flags field at the start of a file-list entry. When
/// `xfer_flags_as_varint` is true, flags are a rsync varint. Otherwise,
/// it's a single byte with an optional high byte when
/// `XMIT_EXTENDED_FLAGS` is set.
fn decode_flist_flags(
    buf: &[u8],
    xfer_flags_as_varint: bool,
) -> Result<(u32, usize), RealWireError> {
    if xfer_flags_as_varint {
        let (raw, consumed) = decode_varint(buf)?;
        Ok((raw as u32, consumed))
    } else {
        if buf.is_empty() {
            return Err(RealWireError::TruncatedBuffer {
                at: "flist_flags_byte",
                needed: 1,
                available: 0,
            });
        }
        let lo = buf[0] as u32;
        if lo & XMIT_EXTENDED_FLAGS != 0 {
            if buf.len() < 2 {
                return Err(RealWireError::TruncatedBuffer {
                    at: "flist_flags_ext_byte",
                    needed: 1,
                    available: 0,
                });
            }
            let hi = buf[1] as u32;
            Ok(((hi << 8) | lo, 2))
        } else {
            Ok((lo, 1))
        }
    }
}

/// Decode the trailing xattr blob of a file-list entry. Returns the
/// decoded pairs and the number of bytes consumed.
///
/// Wire shape, measured on rsync 3.2.7 and mirroring
/// `xattrs.c::send_xattr`:
///
/// ```text
/// marker(varint)  count(varint)
/// per xattr: name_len(varint) datum_len(varint) name+NUL datum
/// ```
///
/// The per-xattr records are concatenated with no separator; `count` in
/// the header is what says where the blob ends
/// (`04-xattr-wire-evidence.md` §4.2). Both lengths come first, then both
/// payloads - not name_len/name/datum_len/datum.
///
/// **Fail-closed.** Every length here is peer-supplied. Negative values,
/// a zero `name_len`, a name missing its NUL, and values above
/// [`MAX_FULL_DATUM`] all produce a typed error. None of them may panic:
/// the precedent is `negative_symlink_target_len_errors_not_panics` and,
/// before it, audit S1 on peer-supplied symlink targets.
///
/// **Truncation is reported as [`RealWireError::TruncatedBuffer`]**, and
/// that choice is load-bearing rather than cosmetic. The file list is
/// decoded from a streaming buffer that is refilled one `MSG_DATA` frame
/// at a time, and `receive_file_list_single_file` treats exactly three
/// error shapes as "pull another frame and retry" - `TruncatedBuffer`,
/// `InvalidNameLen`, `InvalidAlgoListLen` - while everything else aborts
/// the transfer. A blob that straddles a frame boundary is normal, so it
/// must land in the recoverable set; a structurally impossible length is
/// not, so it must not.
#[cfg(test)]
fn decode_xattr_blob(buf: &[u8]) -> Result<(XattrWireEntry, usize), RealWireError> {
    let mut decode = XattrDecode::default();
    let consumed = decode.resume(buf)?;
    Ok((decode.into_set(), consumed))
}

/// An xattr blob decoded record by record. A stream that stops inside the
/// blob keeps the records already decoded, and the next attempt starts at
/// the record that stopped, not at the blob's first byte: CodeRabbit on
/// #1645, a list of many records fed in small pieces would otherwise be
/// parsed again from its start at every field boundary, quadratic in the
/// number of records.
#[derive(Debug, Default)]
struct XattrDecode {
    /// Bytes of the blob taken by the header and the records decoded so far.
    cursor: usize,
    /// The declared record count, once the header is decoded.
    count: Option<usize>,
    /// The earlier set this blob points at, when its marker is a
    /// back-reference: the blob is then the marker alone.
    reference: Option<u32>,
    pairs: Vec<XattrPair>,
    /// Sum of the declared value lengths of `pairs`.
    total_declared_bytes: usize,
}

impl XattrDecode {
    /// The decoded set, once [`Self::resume`] returned `Ok`: the reference
    /// unresolved, or the literal list.
    fn into_set(self) -> XattrWireEntry {
        match self.reference {
            Some(index) => XattrWireEntry::Reference(index),
            None => XattrWireEntry::Literal(self.pairs),
        }
    }

    /// Continue on `buf`, the blob from its first byte (the same bytes as
    /// the last call, possibly with more after them). `Ok(consumed)` once
    /// the whole blob is decoded.
    fn resume(&mut self, buf: &[u8]) -> Result<usize, RealWireError> {
        let count = match self.count {
            Some(count) => count,
            None => {
                let mut cursor = 0usize;
                // `send_xattr` opens with `write_varint(ndx + 1)`: `ndx` is
                // the index of an identical xattr list already sent, or -1
                // when the list is new, so a fresh list writes 0. A non-zero
                // value selects the abbreviated form, whose payload is an
                // index rather than a list; the codec keeps it unresolved
                // as `Reference(ndx)`.
                let (marker, consumed) = decode_varint(&buf[cursor..])?;
                cursor += consumed;
                if marker < 0 || marker - 1 > u32::MAX as i64 {
                    return Err(RealWireError::InvalidXattrField {
                        field: "reference",
                        declared: marker,
                        available: buf.len().saturating_sub(cursor),
                    });
                }
                if marker > 0 {
                    self.reference = Some((marker - 1) as u32);
                    self.cursor = cursor;
                    return Ok(cursor);
                }

                let (count, consumed) = decode_varint(&buf[cursor..])?;
                cursor += consumed;
                if count < 0 {
                    return Err(RealWireError::InvalidXattrField {
                        field: "count",
                        declared: count,
                        available: buf.len().saturating_sub(cursor),
                    });
                }
                let count = count as usize;
                if count > MAX_XATTR_PAIRS {
                    return Err(RealWireError::InvalidXattrField {
                        field: "count",
                        declared: count as i64,
                        available: buf.len().saturating_sub(cursor),
                    });
                }
                // Deliberately no `Vec::with_capacity(count)`: `count` is
                // peer-supplied and a bogus large value would reserve memory
                // before a single one of its bytes has been validated.
                // Growing on push costs nothing at the handful of xattrs a
                // real file carries.
                self.count = Some(count);
                self.cursor = cursor;
                count
            }
        };

        while self.pairs.len() < count {
            #[cfg(test)]
            count_parse_work(0, 1);
            let mut cursor = self.cursor;
            let (name_len, consumed) = decode_varint(&buf[cursor..])?;
            cursor += consumed;
            let (datum_len, consumed) = decode_varint(&buf[cursor..])?;
            cursor += consumed;
            let available = buf.len().saturating_sub(cursor);

            // `name_len` counts the trailing NUL, so the shortest
            // well-formed name field is 1 byte (an empty name plus its NUL).
            if name_len < 1 {
                return Err(RealWireError::InvalidXattrField {
                    field: "name_len",
                    declared: name_len,
                    available,
                });
            }
            if datum_len < 0 {
                return Err(RealWireError::InvalidXattrField {
                    field: "datum_len",
                    declared: datum_len,
                    available,
                });
            }
            let name_len = name_len as usize;
            let datum_len = datum_len as usize;
            if name_len - 1 > MAX_XATTR_NAME_LEN {
                return Err(RealWireError::InvalidXattrField {
                    field: "name_len",
                    declared: name_len as i64,
                    available,
                });
            }
            // Added to the running total only once the record is decoded,
            // so a record that stops short and is decoded again later is
            // counted once.
            let total_declared_bytes = self.total_declared_bytes.checked_add(datum_len).ok_or(
                RealWireError::InvalidXattrField {
                    field: "total_datum_len",
                    declared: i64::MAX,
                    available,
                },
            )?;
            if total_declared_bytes > MAX_XATTR_TOTAL_BYTES {
                return Err(RealWireError::InvalidXattrField {
                    field: "total_datum_len",
                    declared: i64::try_from(total_declared_bytes).unwrap_or(i64::MAX),
                    available,
                });
            }

            // Above the threshold the entry does NOT carry the value: it
            // carries a 16-byte MD5 and the bytes follow in the out-of-band
            // section. `datum_len` stays the real length either way, so the
            // number of bytes to actually read here is not `datum_len`.
            let on_wire_len = if datum_len > MAX_FULL_DATUM {
                XATTR_DIGEST_LEN
            } else {
                datum_len
            };

            // Checked add: on a 32-bit target two large-but-legal varints
            // could otherwise wrap and pass the bounds test below.
            let need =
                name_len
                    .checked_add(on_wire_len)
                    .ok_or(RealWireError::InvalidXattrField {
                        field: "name_len+datum_len",
                        declared: i64::MAX,
                        available,
                    })?;
            // Not enough bytes for a name+datum whose declared lengths are
            // themselves well-formed: on a streaming file-list that is a
            // frame boundary, not an attack. Reporting it as a truncation
            // puts it in the driver's recoverable set, where the record is
            // retried once the next `MSG_DATA` frame has landed.
            if need > available {
                return Err(RealWireError::TruncatedBuffer {
                    at: "flist_xattr_payload",
                    needed: need,
                    available,
                });
            }

            // The NUL is a wire artifact: validate it, then keep it out of
            // the Rust-side name so `name.len() + 1` reconstructs `name_len`.
            if buf[cursor + name_len - 1] != 0 {
                return Err(RealWireError::XattrNameNotNulTerminated { name_len });
            }
            let name = read_utf8_slice(buf, cursor, name_len - 1)?;
            cursor += name_len;

            let datum = if datum_len > MAX_FULL_DATUM {
                let mut digest = [0u8; XATTR_DIGEST_LEN];
                digest.copy_from_slice(&buf[cursor..cursor + XATTR_DIGEST_LEN]);
                cursor += XATTR_DIGEST_LEN;
                XattrDatum::Deferred {
                    len: datum_len,
                    digest,
                }
            } else {
                let v = buf[cursor..cursor + datum_len].to_vec();
                cursor += datum_len;
                XattrDatum::Inline(v)
            };

            self.pairs.push(XattrPair { name, datum });
            self.total_declared_bytes = total_declared_bytes;
            self.cursor = cursor;
        }

        Ok(self.cursor)
    }
}

fn invalid_acl(field: &'static str, declared: i64, available: usize) -> RealWireError {
    RealWireError::InvalidAclField {
        field,
        declared,
        available,
    }
}

fn decode_acl_perm(
    buf: &[u8],
    cursor: &mut usize,
    field: &'static str,
) -> Result<u8, RealWireError> {
    let (raw, consumed) = decode_varint(&buf[*cursor..])?;
    *cursor += consumed;
    if raw < 0 || raw > i64::from(ACL_ACCESS_MAX) {
        return Err(invalid_acl(field, raw, buf.len().saturating_sub(*cursor)));
    }
    Ok(raw as u8)
}

/// Decode one rsync ACL (`send_rsync_acl` / `recv_rsync_acl`).
///
/// Wire shape:
/// - `varint(0)` then a literal: flags byte, optional object perms,
///   optional named list;
/// - `varint(N)` with `N > 0`: reference to previously sent ACL `N-1`.
///
/// Truncation of a well-formed prefix is [`RealWireError::TruncatedBuffer`].
/// Reserved flag bits, out-of-range access, a negative index, and a
/// named-entry count above [`MAX_ACL_NAMED_ENTRIES`] are
/// [`RealWireError::InvalidAclField`].
#[cfg(test)]
fn decode_acl_wire(buf: &[u8]) -> Result<(AclWireEntry, usize), RealWireError> {
    let mut decode = AclDecode::default();
    let consumed = decode.resume(buf)?;
    let entry = decode
        .done
        .expect("resume returned Ok, so the ACL is complete");
    Ok((entry, consumed))
}

/// One ACL decoded named entry by named entry, for the reason given on
/// [`XattrDecode`]: a stream that stops inside the named list resumes at
/// the entry that stopped.
#[derive(Debug, Default)]
struct AclDecode {
    /// Bytes of the ACL taken by the header and the named entries decoded
    /// so far, or by the whole ACL once `done`.
    cursor: usize,
    /// A literal whose header is decoded: the named entries so far, and the
    /// declared count.
    literal: Option<(RsyncAcl, usize)>,
    /// The whole ACL, once decoded.
    done: Option<AclWireEntry>,
}

impl AclDecode {
    /// Continue on `buf`, the ACL from its first byte (the same bytes as the
    /// last call, possibly with more after them). `Ok(consumed)` once the
    /// whole ACL is decoded; it is then in `done`.
    fn resume(&mut self, buf: &[u8]) -> Result<usize, RealWireError> {
        if self.done.is_some() {
            return Ok(self.cursor);
        }
        if self.literal.is_none() {
            let mut cursor = 0usize;
            let (ndx, consumed) = decode_varint(&buf[cursor..])?;
            cursor += consumed;
            if ndx < 0 {
                return Err(invalid_acl("ndx", ndx, buf.len().saturating_sub(cursor)));
            }
            if ndx > 0 {
                self.done = Some(AclWireEntry::Reference((ndx as u32) - 1));
                self.cursor = cursor;
                return Ok(cursor);
            }

            if cursor >= buf.len() {
                return Err(RealWireError::TruncatedBuffer {
                    at: "flist_acl_flags",
                    needed: 1,
                    available: 0,
                });
            }
            let flags = buf[cursor];
            cursor += 1;
            if flags & !ACL_XMIT_FLAGS_MASK != 0 {
                return Err(invalid_acl(
                    "flags",
                    i64::from(flags),
                    buf.len().saturating_sub(cursor),
                ));
            }

            let user_obj = if flags & ACL_XMIT_USER_OBJ != 0 {
                Some(decode_acl_perm(buf, &mut cursor, "user_obj")?)
            } else {
                None
            };
            let group_obj = if flags & ACL_XMIT_GROUP_OBJ != 0 {
                Some(decode_acl_perm(buf, &mut cursor, "group_obj")?)
            } else {
                None
            };
            let mask_obj = if flags & ACL_XMIT_MASK_OBJ != 0 {
                Some(decode_acl_perm(buf, &mut cursor, "mask_obj")?)
            } else {
                None
            };
            let other_obj = if flags & ACL_XMIT_OTHER_OBJ != 0 {
                Some(decode_acl_perm(buf, &mut cursor, "other_obj")?)
            } else {
                None
            };

            let count = if flags & ACL_XMIT_NAME_LIST != 0 {
                let (count, consumed) = decode_varint(&buf[cursor..])?;
                cursor += consumed;
                if count < 0 {
                    return Err(invalid_acl(
                        "count",
                        count,
                        buf.len().saturating_sub(cursor),
                    ));
                }
                let count = count as usize;
                if count > MAX_ACL_NAMED_ENTRIES {
                    return Err(invalid_acl(
                        "count",
                        count as i64,
                        buf.len().saturating_sub(cursor),
                    ));
                }
                count
            } else {
                0
            };
            let acl = RsyncAcl {
                user_obj,
                group_obj,
                mask_obj,
                other_obj,
                names: Vec::new(),
            };
            self.literal = Some((acl, count));
            self.cursor = cursor;
        }

        if let Some((acl, count)) = self.literal.as_mut() {
            while acl.names.len() < *count {
                #[cfg(test)]
                count_parse_work(0, 1);
                let mut cursor = self.cursor;
                let (id, consumed) = decode_varint(&buf[cursor..])?;
                cursor += consumed;
                // rsync's `id_t` is `unsigned int`, but `read_varint` returns
                // `int32`. Values in the upper half therefore arrive negative
                // and are intentionally reinterpreted as their u32 bit pattern.
                let id = id as i32 as u32;
                let (xbits, consumed) = decode_varint(&buf[cursor..])?;
                cursor += consumed;
                if xbits < 0 || xbits > i64::from(ACL_XBITS_MAX) {
                    return Err(invalid_acl(
                        "xbits",
                        xbits,
                        buf.len().saturating_sub(cursor),
                    ));
                }
                let xbits = xbits as u8;
                let access = xbits >> 2;
                let xflags = xbits & ACL_XBITS_FLAGS_MASK;
                let principal = if xflags & ACL_NAME_IS_USER != 0 {
                    AclPrincipal::User
                } else {
                    AclPrincipal::Group
                };
                let name = if xflags & ACL_NAME_FOLLOWS != 0 {
                    if cursor >= buf.len() {
                        return Err(RealWireError::TruncatedBuffer {
                            at: "flist_acl_name_len",
                            needed: 1,
                            available: 0,
                        });
                    }
                    let name_len = buf[cursor] as usize;
                    cursor += 1;
                    if name_len > MAX_ACL_NAME_LEN {
                        return Err(invalid_acl(
                            "name_len",
                            name_len as i64,
                            buf.len().saturating_sub(cursor),
                        ));
                    }
                    let available = buf.len().saturating_sub(cursor);
                    if name_len > available {
                        return Err(RealWireError::TruncatedBuffer {
                            at: "flist_acl_name",
                            needed: name_len,
                            available,
                        });
                    }
                    let s = read_utf8_slice(buf, cursor, name_len)?;
                    cursor += name_len;
                    Some(s)
                } else {
                    None
                };
                acl.names.push(AclNamedEntry {
                    id,
                    principal,
                    access,
                    name,
                });
                self.cursor = cursor;
            }
        }
        if let Some((acl, _)) = self.literal.take() {
            self.done = Some(AclWireEntry::Literal(acl));
        }
        Ok(self.cursor)
    }
}

fn encode_acl_perm(perm: u8, field: &'static str, out: &mut Vec<u8>) -> Result<(), RealWireError> {
    require(perm <= ACL_ACCESS_MAX, || {
        format!("ACL {field} permission {perm} is outside 0..={ACL_ACCESS_MAX}")
    })?;
    out.extend_from_slice(&encode_varint(i32::from(perm)));
    Ok(())
}

fn encode_acl_id(id: u32, out: &mut Vec<u8>) {
    // Upstream passes unsigned `id_t` through the signed `write_varint(int32)`
    // API, preserving the full 32-bit bit pattern.
    out.extend_from_slice(&encode_varint(id as i32));
}

/// Encode one rsync ACL. Exact mirror of [`decode_acl_wire`].
///
/// An ACL the wire cannot carry (a permission above
/// [`ACL_ACCESS_MAX`], a reference past the signed varint, more than
/// [`MAX_ACL_NAMED_ENTRIES`] named entries, a name longer than
/// [`MAX_ACL_NAME_LEN`]) is refused with
/// [`RealWireError::FileListEntryRejected`]. `out` may then hold part of
/// the ACL: the caller drops it with the rest of the entry.
fn encode_acl_wire(entry: &AclWireEntry, out: &mut Vec<u8>) -> Result<(), RealWireError> {
    match entry {
        AclWireEntry::Reference(index) => {
            let ndx = index
                .checked_add(1)
                .and_then(|ndx| i32::try_from(ndx).ok())
                .ok_or_else(|| RealWireError::FileListEntryRejected {
                    reason: format!("ACL reference {index} does not fit a signed varint"),
                })?;
            out.extend_from_slice(&encode_varint(ndx));
        }
        AclWireEntry::Literal(acl) => {
            out.extend_from_slice(&encode_varint(0));
            let mut flags = 0u8;
            if acl.user_obj.is_some() {
                flags |= ACL_XMIT_USER_OBJ;
            }
            if acl.group_obj.is_some() {
                flags |= ACL_XMIT_GROUP_OBJ;
            }
            if acl.mask_obj.is_some() {
                flags |= ACL_XMIT_MASK_OBJ;
            }
            if acl.other_obj.is_some() {
                flags |= ACL_XMIT_OTHER_OBJ;
            }
            if !acl.names.is_empty() {
                flags |= ACL_XMIT_NAME_LIST;
            }
            out.push(flags);
            if let Some(perm) = acl.user_obj {
                encode_acl_perm(perm, "user_obj", out)?;
            }
            if let Some(perm) = acl.group_obj {
                encode_acl_perm(perm, "group_obj", out)?;
            }
            if let Some(perm) = acl.mask_obj {
                encode_acl_perm(perm, "mask_obj", out)?;
            }
            if let Some(perm) = acl.other_obj {
                encode_acl_perm(perm, "other_obj", out)?;
            }
            if !acl.names.is_empty() {
                require(acl.names.len() <= MAX_ACL_NAMED_ENTRIES, || {
                    format!(
                        "ACL named-entry count {} exceeds MAX_ACL_NAMED_ENTRIES",
                        acl.names.len()
                    )
                })?;
                out.extend_from_slice(&encode_varint(acl.names.len() as i32));
                for named in &acl.names {
                    encode_acl_id(named.id, out);
                    require(named.access <= ACL_ACCESS_MAX, || {
                        format!(
                            "ACL named access {} is outside 0..={ACL_ACCESS_MAX}",
                            named.access
                        )
                    })?;
                    let mut xflags = 0u8;
                    if named.name.is_some() {
                        xflags |= ACL_NAME_FOLLOWS;
                    }
                    if named.principal == AclPrincipal::User {
                        xflags |= ACL_NAME_IS_USER;
                    }
                    out.extend_from_slice(&encode_varint(i32::from((named.access << 2) | xflags)));
                    if let Some(name) = &named.name {
                        require(name.len() <= MAX_ACL_NAME_LEN, || {
                            format!("ACL name length {} exceeds u8 wire encoding", name.len())
                        })?;
                        // `acls.c::recv_ida_entries` hands the name to
                        // `uidlist.c::recv_user_name`, a C string.
                        require(!name.contains('\0'), || {
                            format!(
                                "ACL name {name:?} contains a NUL byte, where rsync ends the name"
                            )
                        })?;
                        out.push(name.len() as u8);
                        out.extend_from_slice(name.as_bytes());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Decode a single file-list entry, or signal end-of-list if the entry
/// is the terminator. Returns `(outcome, bytes_consumed)`.
///
/// `state` is the previous entry on the wire (see [`FileListCodecState`]):
/// `XMIT_SAME_*` fields resolve to its values, and a decoded entry
/// becomes the new state. On end-of-list and on any error the state is
/// left exactly as it was, so a caller that hits `TruncatedBuffer` can
/// retry the same entry once more bytes have arrived.
pub fn decode_file_list_entry(
    buf: &[u8],
    options: &FileListDecodeOptions,
    state: &mut FileListCodecState,
) -> Result<(FileListDecodeOutcome, usize), RealWireError> {
    let (outcome, consumed) = EntryProgress::default().resume(buf, options, state)?;
    if let FileListDecodeOutcome::Entry(entry) = &outcome {
        state.advance(entry, options);
    }
    Ok((outcome, consumed))
}

/// Sections 1 to 9 of [`decode_file_list_entry`]: everything before the
/// ACLs and the xattr blob. `state` is only read.
fn decode_entry_head(
    buf: &[u8],
    options: &FileListDecodeOptions,
    state: &FileListCodecState,
) -> Result<EntryHead, RealWireError> {
    #[cfg(test)]
    count_parse_work(1, 0);
    let mut cursor = 0;

    if options.protocol < 30 {
        return Err(RealWireError::FileListProtocolUnsupported {
            protocol: options.protocol,
        });
    }

    // --- 1. Flags -----------------------------------------------------------
    let (flags, consumed_flags) = decode_flist_flags(&buf[cursor..], options.xfer_flags_as_varint)?;
    cursor += consumed_flags;

    // Terminator: flags == 0 means end of file-list. For varint mode an
    // explicit io_error varint follows the terminator (mirroring
    // `flist.c::write_end_of_flist` which emits two `write_varint(0)`
    // calls on the happy path). For classic mode a
    // `XMIT_EXTENDED_FLAGS | XMIT_IO_ERROR_ENDLIST` pairing carries the
    // same info.
    // Classic flags end a list that met an I/O error with the short
    // XMIT_EXTENDED_FLAGS | XMIT_IO_ERROR_ENDLIST followed by the error as
    // a varint (`flist.c::write_end_of_flist`, protocol 30+).
    let classic_io_error_end =
        !options.xfer_flags_as_varint && flags == XMIT_EXTENDED_FLAGS | XMIT_IO_ERROR_ENDLIST;
    if flags == 0 || classic_io_error_end {
        let io_error = if options.xfer_flags_as_varint || classic_io_error_end {
            let (raw, consumed) = decode_varint(&buf[cursor..])?;
            cursor += consumed;
            raw as i32
        } else {
            0
        };
        return Ok(EntryHead::End {
            io_error,
            consumed: cursor,
        });
    }
    // rsync's receiver reads the nanoseconds whenever XMIT_MOD_NSEC is set
    // (`flist.c::recv_file_entry`), and this codec reads them from protocol
    // 31 only, so below 31 the bit is refused here, before the entry body,
    // as the encoder refuses to write it.
    if options.protocol < 31 && flags & XMIT_MOD_NSEC != 0 {
        return Err(RealWireError::FileListModNsecUnsupported {
            protocol: options.protocol,
        });
    }

    // --- 2. Name length + name ---------------------------------------------
    let mut path_bytes: Vec<u8> = Vec::new();
    if flags & XMIT_SAME_NAME != 0 {
        if cursor >= buf.len() {
            return Err(RealWireError::TruncatedBuffer {
                at: "flist_same_name_l1",
                needed: 1,
                available: 0,
            });
        }
        let l1 = buf[cursor] as usize;
        cursor += 1;
        if l1 > 0 {
            let prev = state
                .previous_name()
                .ok_or(RealWireError::SameNameWithoutPrevious)?;
            if l1 > prev.len() {
                return Err(RealWireError::SameNamePrefixTooLong {
                    l1,
                    previous_len: prev.len(),
                });
            }
            path_bytes.extend_from_slice(&prev[..l1]);
        }
    }

    let l2: usize = if flags & XMIT_LONG_NAME != 0 {
        let (raw, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        if raw < 0 {
            return Err(RealWireError::InvalidNameLen {
                declared: 0,
                available: 0,
            });
        }
        raw as usize
    } else {
        if cursor >= buf.len() {
            return Err(RealWireError::TruncatedBuffer {
                at: "flist_name_len",
                needed: 1,
                available: 0,
            });
        }
        let n = buf[cursor] as usize;
        cursor += 1;
        n
    };

    // `recv_file_entry`: `if (l2 >= MAXPATHLEN - l1)` is an overflow exit,
    // checked before the name is read. Refused here for the same reason: a
    // declared length the peer can never legally finish is not a truncation
    // to wait out.
    let declared_path = path_bytes.len().saturating_add(l2);
    if declared_path >= MAXPATHLEN {
        return Err(RealWireError::PathTooLong {
            field: "path",
            declared: declared_path,
            max: MAXPATHLEN - 1,
        });
    }

    if cursor + l2 > buf.len() {
        return Err(RealWireError::InvalidNameLen {
            declared: l2,
            available: buf.len().saturating_sub(cursor),
        });
    }
    path_bytes.extend_from_slice(&buf[cursor..cursor + l2]);
    cursor += l2;

    let path = path_bytes;
    check_utf8_name(&path, options)?;

    // --- 2.5 Hard-link follower ------------------------------------------
    // `flist.c::recv_file_entry` reads `first_hlink_ndx` right here, and a
    // follower in the same segment ends at that index (the `p6-dl`
    // capture). Reading on as if it were a full entry would take the
    // index for the file size. A group leader (`XMIT_HLINK_FIRST`) is a
    // full entry and decodes as one; only followers are refused.
    if flags & XMIT_HLINKED != 0 && flags & XMIT_HLINK_FIRST == 0 {
        return Err(RealWireError::HardlinkUnsupported {
            path: String::from_utf8_lossy(&path).into_owned(),
        });
    }

    // --- 3. Size (varlong, min_bytes=3) ------------------------------------
    let (size, consumed_size) = decode_varlong(&buf[cursor..], 3)?;
    cursor += consumed_size;

    // --- 4. mtime (varlong, min_bytes=4) unless XMIT_SAME_TIME -------------
    let mtime: i64 = if flags & XMIT_SAME_TIME != 0 {
        state.mtime
    } else {
        let (m, consumed) = decode_varlong(&buf[cursor..], 4)?;
        cursor += consumed;
        m
    };

    // --- 5. Mtime nanoseconds (protocol ≥ 31, XMIT_MOD_NSEC) --------------
    let mtime_nsec: Option<i32> = if options.protocol >= 31 && (flags & XMIT_MOD_NSEC != 0) {
        let (n, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        Some(n as i32)
    } else {
        None
    };

    // --- 6. Mode (u32 LE) unless XMIT_SAME_MODE ----------------------------
    let mode: u32 = if flags & XMIT_SAME_MODE != 0 {
        state.mode
    } else {
        if cursor + 4 > buf.len() {
            return Err(RealWireError::TruncatedBuffer {
                at: "flist_mode",
                needed: 4,
                available: buf.len().saturating_sub(cursor),
            });
        }
        let mut a = [0u8; 4];
        a.copy_from_slice(&buf[cursor..cursor + 4]);
        cursor += 4;
        u32::from_le_bytes(a)
    };

    // --- 7. uid (varint) + optional USER_NAME_FOLLOWS ----------------------
    // Keyed on `-o` first and on the bit second: without `-o` the product
    // profile still sets XMIT_SAME_UID and no uid travels (the
    // `p7-*-product` captures). With `-o` and the bit set the uid is the previous one.
    let (uid, uid_name) = if !options.preserve_uid {
        (None, None)
    } else if flags & XMIT_SAME_UID != 0 {
        (Some(state.uid), None)
    } else {
        let (uid_raw, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        let name = if flags & XMIT_USER_NAME_FOLLOWS != 0 {
            if cursor >= buf.len() {
                return Err(RealWireError::TruncatedBuffer {
                    at: "flist_uid_name_len",
                    needed: 1,
                    available: 0,
                });
            }
            let name_len = buf[cursor] as usize;
            cursor += 1;
            let s = read_utf8_slice(buf, cursor, name_len)?;
            cursor += name_len;
            Some(s)
        } else {
            None
        };
        (Some(wire_id(uid_raw)), name)
    };

    // --- 8. gid (varint) + optional GROUP_NAME_FOLLOWS ---------------------
    let (gid, gid_name) = if !options.preserve_gid {
        (None, None)
    } else if flags & XMIT_SAME_GID != 0 {
        (Some(state.gid), None)
    } else {
        let (gid_raw, consumed) = decode_varint(&buf[cursor..])?;
        let gid_raw = wire_id(gid_raw);
        cursor += consumed;
        let name = if flags & XMIT_GROUP_NAME_FOLLOWS != 0 {
            if cursor >= buf.len() {
                return Err(RealWireError::TruncatedBuffer {
                    at: "flist_gid_name_len",
                    needed: 1,
                    available: 0,
                });
            }
            let name_len = buf[cursor] as usize;
            cursor += 1;
            let s = read_utf8_slice(buf, cursor, name_len)?;
            cursor += name_len;
            Some(s)
        } else {
            None
        };
        (Some(gid_raw), name)
    };

    // --- 8.2 Device number (`-D`) -----------------------------------------
    // `flist.c::recv_file_entry`, protocol 30 and later: the major travels
    // as a varint unless XMIT_SAME_RDEV_MAJOR (bit 8, the same bit a
    // directory uses for NO_CONTENT_DIR) repeats the previous device's,
    // then the minor as a varint. Both are unsigned 32-bit values carried
    // in the signed varint, so the bit pattern is kept, not the sign.
    let rdev = if carries_rdev(mode, options) {
        let major = if flags & XMIT_SAME_RDEV_MAJOR != 0 {
            state.rdev_major
        } else {
            let (raw, consumed) = decode_varint(&buf[cursor..])?;
            cursor += consumed;
            raw as u32
        };
        let (raw_minor, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        Some(Rdev {
            major,
            minor: raw_minor as u32,
        })
    } else {
        None
    };

    // --- 8.5 Symlink target (proto >= 30, `-l` and S_ISLNK(mode)) ----------
    // Mirrors `flist.c::recv_file_entry`:
    //   if (preserve_links && S_ISLNK(mode)) {
    //       len = read_varint30(f); read `len` raw bytes
    //   }
    // Without `-l` the symlink is still listed and carries no target.
    // Placed after the uid/gid block and before the trailing checksum,
    // exactly like `send_file_entry`. Regular files and directories
    // never set S_IFLNK, so they skip this branch and their wire bytes
    // are identical to before this change (the frozen-oracle round-trip
    // tests are the regression proof). A SAME_MODE symlink is recognised
    // too, because `mode` above is the inherited one.
    let symlink_target = if options.preserve_links && is_symlink_mode(mode) {
        let (len, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        if len < 0 {
            return Err(RealWireError::InvalidNameLen {
                declared: 0,
                available: 0,
            });
        }
        let len = len as usize;
        // `linkname_len = read_varint30(f) + 1; if (... > MAXPATHLEN)`:
        // the target plus its NUL must fit, checked before reading it.
        if len >= MAXPATHLEN {
            return Err(RealWireError::PathTooLong {
                field: "symlink_target",
                declared: len,
                max: MAXPATHLEN - 1,
            });
        }
        if cursor + len > buf.len() {
            return Err(RealWireError::InvalidNameLen {
                declared: len,
                available: buf.len().saturating_sub(cursor),
            });
        }
        let target = buf[cursor..cursor + len].to_vec();
        cursor += len;
        check_utf8_name(&target, options)?;
        Some(target)
    } else {
        None
    };

    // --- 9. Checksum (always_checksum active) ------------------------------
    // flist.c gates the flist checksum on `always_checksum &&
    // (S_ISREG(mode) || protocol_version < 28)`: from proto 28 onward a
    // symlink entry carries NO checksum bytes on the wire (the target
    // string in section 8.5 is its whole payload). Decoding `csum_len`
    // bytes here for a symlink would swallow the list terminator and
    // desynchronise the stream against stock rsync. The same holds for a
    // directory (`p1c-dl`: 16 bytes of xxh128 after each regular file,
    // none after "d"), so the gate is the full `S_ISREG(mode)`, on the
    // inherited mode when XMIT_SAME_MODE is set.
    let checksum = if options.always_checksum && options.csum_len > 0 && is_regular_mode(mode) {
        if cursor + options.csum_len > buf.len() {
            return Err(RealWireError::TruncatedBuffer {
                at: "flist_checksum",
                needed: options.csum_len,
                available: buf.len().saturating_sub(cursor),
            });
        }
        let v = buf[cursor..cursor + options.csum_len].to_vec();
        cursor += options.csum_len;
        v
    } else {
        Vec::new()
    };

    let entry = FileListEntry {
        flags,
        path,
        size,
        mtime,
        mtime_nsec,
        mode,
        uid,
        uid_name,
        gid,
        gid_name,
        checksum,
        symlink_target,
        rdev,
        xattrs: None,
        acls: None,
    };
    Ok(EntryHead::Entry(Box::new(entry), cursor))
}

#[cfg(test)]
thread_local! {
    /// Parse work started on this thread: entry heads, and ACL named
    /// entries plus xattr records. Counted where the parsing starts, so a
    /// decode that starts again from an earlier byte shows up here.
    static PARSE_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
fn count_parse_work(heads: usize, records: usize) {
    PARSE_WORK.with(|work| {
        let (h, r) = work.get();
        work.set((h + heads, r + records));
    });
}

/// `(heads, records)` parses started on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_parse_work() -> (usize, usize) {
    PARSE_WORK.with(|work| work.replace((0, 0)))
}

/// Sections 1 to 9 of an entry, or the end-of-list marker.
#[derive(Debug)]
enum EntryHead {
    End {
        io_error: i32,
        consumed: usize,
    },
    /// The entry without its ACLs and xattrs, and the bytes its head took.
    Entry(Box<FileListEntry>, usize),
}

/// One entry decoded across attempts on a growing buffer, as
/// [`FileListStreamDecoder`] does. The head (sections 1 to 9) is decoded
/// once, and each ACL and the xattr blob resume at the record that stopped
/// (see [`XattrDecode`]), so an attempt parses only what follows the last
/// decoded record. The head itself is a fixed set of fields, so decoding it
/// again until it completes costs a bounded number of attempts.
#[derive(Debug, Default)]
pub(crate) struct EntryProgress {
    head: Option<(FileListEntry, usize)>,
    access_acl: AclDecode,
    default_acl: AclDecode,
    xattrs: XattrDecode,
}

impl EntryProgress {
    /// Continue the entry at the start of `buf` (the same bytes as the last
    /// call, possibly with more after them) against `state`, the previous
    /// entry, which this does not change. On success the progress is reset
    /// for the next entry; on an error it keeps what is decoded.
    fn resume(
        &mut self,
        buf: &[u8],
        options: &FileListDecodeOptions,
        state: &FileListCodecState,
    ) -> Result<(FileListDecodeOutcome, usize), RealWireError> {
        let (mut entry, head) = match self.head.take() {
            Some(head) => head,
            None => match decode_entry_head(buf, options, state)? {
                EntryHead::End { io_error, consumed } => {
                    return Ok((FileListDecodeOutcome::EndOfList { io_error }, consumed));
                }
                EntryHead::Entry(entry, head) => (*entry, head),
            },
        };
        let tail = match self.resume_tail(&buf[head..], entry.mode, options) {
            Ok(tail) => tail,
            Err(err) => {
                self.head = Some((entry, head));
                return Err(err);
            }
        };
        let done = std::mem::take(self);
        if options.preserve_acls && !is_symlink_mode(entry.mode) {
            entry.acls = Some(FileListAcls {
                access: done
                    .access_acl
                    .done
                    .expect("resume_tail returned Ok, so the access ACL is complete"),
                default: done.default_acl.done,
            });
        }
        if options.preserve_xattrs {
            entry.xattrs = Some(done.xattrs.into_set());
        }
        Ok((FileListDecodeOutcome::Entry(entry), head + tail))
    }

    /// The ACLs and the xattr blob, from the first byte after the head.
    fn resume_tail(
        &mut self,
        buf: &[u8],
        mode: u32,
        options: &FileListDecodeOptions,
    ) -> Result<usize, RealWireError> {
        let mut cursor = 0;
        // --- 9.5 ACL (`-A` negotiated, skipped on symlinks) ---------------
        // `flist.c::send_file_entry` calls `send_acl` after the checksum and
        // before `send_xattr`. `receive_acl` skips `S_ISLNK` and always reads
        // a default ACL for `S_ISDIR`. With `-A` off this branch consumes
        // nothing, so every byte-pinned capture stays identical. Under
        // XMIT_SAME_MODE the directory test runs on the inherited mode.
        if options.preserve_acls && !is_symlink_mode(mode) {
            cursor += self.access_acl.resume(&buf[cursor..])?;
            if is_directory_mode(mode) {
                cursor += self.default_acl.resume(&buf[cursor..])?;
            }
        }

        // --- 10. Xattr blob (`-X` negotiated) -----------------------------
        // Last field of the entry, sitting AFTER checksum and ACL: measured
        // on the wire (`04-xattr-wire-evidence.md` §2) and matching
        // `flist.c::send_file_entry`, which calls `send_xattr` at the very
        // end of the entry. Gated on the option alone, never on `mode` or on
        // the entry contents: with `-X` active even a file with no extended
        // attribute carries the two-byte empty-list blob, and a file-list
        // decoder that skipped it would swallow the list terminator and
        // desynchronise the stream.
        //
        // With `-X` off this branch consumes nothing, so every byte-pinned
        // capture decodes exactly as it did before this codec existed.
        if options.preserve_xattrs {
            cursor += self.xattrs.resume(&buf[cursor..])?;
        }
        Ok(cursor)
    }
}

// ----------------------------------------------------------------------------
// Sinergia 8i-encode: file_list_entry writer.
//
// Mirror of `decode_file_list_entry`. Field order, gating semantics, and
// every length-prefix shape MUST match `flist.c::send_file_entry` in
// rsync 3.2.7. Validated by round-trip tests against the decoder AND
// by re-encoding the frozen oracle's flist entry byte-for-byte.
//
// **SAME_NAME prefix semantics**: when `entry.flags & XMIT_SAME_NAME`
// is set, the encoder computes `l1` as the longest common byte prefix
// between `entry.path` and the previous name in the codec state. The remaining
// suffix length `l2 = entry.path.len() - l1` is emitted via `l2` length
// prefix (varint if `XMIT_LONG_NAME` else 1-byte) followed by the raw
// suffix bytes. This is the exact mirror of `flist.c:480` `for (l1=0;
// fname[l1]==lastname[l1] && (fname[l1] || lastname[l1]); l1++) {}`
// modulo the rsync `<255` clamp on classic-flag mode.
// ----------------------------------------------------------------------------

/// Compute `(l1, l2_bytes)` for a file-list entry given the previous
/// name and the SAME_NAME flag. Mirrors `flist.c:480-486`. When
/// SAME_NAME is unset, `l1` is always 0 and the full path is the
/// suffix.
fn compute_flist_name_split<'a>(
    entry_path: &'a [u8],
    previous_name: Option<&[u8]>,
    same_name: bool,
) -> (usize, &'a [u8]) {
    if !same_name {
        return (0, entry_path);
    }
    let entry_bytes = entry_path;
    let prev_bytes = previous_name.unwrap_or(b"");
    let max_common = entry_bytes.len().min(prev_bytes.len()).min(255);
    let mut l1 = 0;
    while l1 < max_common && entry_bytes[l1] == prev_bytes[l1] {
        l1 += 1;
    }
    (l1, &entry_bytes[l1..])
}

/// Encode the trailing xattr blob. Exact mirror of [`decode_xattr_blob`],
/// so a round trip is byte-stable.
///
/// `datum_len` is always the value's **real** length. Whether the bytes
/// that follow the name are the value or its MD5 depends on that length
/// alone: at most [`MAX_FULL_DATUM`] and the value rides inline, above it
/// and the entry carries [`XATTR_DIGEST_LEN`] digest bytes while the
/// value travels in the out-of-band section (see
/// [`encode_xattr_datum_section`]).
///
/// A blob the wire cannot carry, or that the decoder would not read back,
/// is refused with [`RealWireError::FileListEntryRejected`] before a byte
/// of it is written: a back reference whose marker (`index + 1`) does not
/// fit the signed varint; in a literal list, more than
/// [`MAX_XATTR_PAIRS`] attributes, a name longer than
/// [`MAX_XATTR_NAME_LEN`], declared value lengths above
/// [`MAX_XATTR_TOTAL_BYTES`] in all (the decoder's three ceilings), and a
/// [`XattrDatum::Deferred`] value whose declared length is at most
/// [`MAX_FULL_DATUM`]. The decoder reads that length as an inline value,
/// so the 16 digest bytes would be read as that many value bytes and the
/// rest as the next record. Within the ceilings every count and length
/// fits the signed varint it goes out as.
fn encode_xattr_blob(
    entry: Option<&XattrWireEntry>,
    out: &mut Vec<u8>,
) -> Result<(), RealWireError> {
    let pairs: &[XattrPair] = match entry {
        // `write_varint(ndx + 1)` with `ndx >= 0`: the abbreviated form is
        // the marker alone, no count and no pairs.
        Some(XattrWireEntry::Reference(i)) => {
            let marker = i
                .checked_add(1)
                .and_then(|marker| i32::try_from(marker).ok())
                .ok_or_else(|| RealWireError::FileListEntryRejected {
                    reason: format!("xattr reference {i} does not fit the wire marker"),
                })?;
            out.extend_from_slice(&encode_varint(marker));
            return Ok(());
        }
        Some(XattrWireEntry::Literal(pairs)) => pairs,
        // `ndx == -1`: the full list. `None` under an xattr session means
        // "no attribute on this file", still two bytes (`00 00`), because
        // `-X` makes the blob mandatory.
        None => &[],
    };
    require(pairs.len() <= MAX_XATTR_PAIRS, || {
        format!(
            "xattr count {} exceeds MAX_XATTR_PAIRS ({MAX_XATTR_PAIRS})",
            pairs.len()
        )
    })?;
    let mut total = 0usize;
    for pair in pairs {
        require(pair.name.len() <= MAX_XATTR_NAME_LEN, || {
            format!(
                "xattr name length {} exceeds MAX_XATTR_NAME_LEN ({MAX_XATTR_NAME_LEN})",
                pair.name.len()
            )
        })?;
        // `xattrs.c::receive_xattr` checks only the trailing NUL and keeps
        // the name as a C string, so one inside would end it there.
        require(!pair.name.contains('\0'), || {
            format!(
                "xattr name {:?} contains a NUL byte, where rsync ends the name",
                pair.name
            )
        })?;
        total = total
            .checked_add(pair.datum.len())
            .filter(|total| *total <= MAX_XATTR_TOTAL_BYTES)
            .ok_or_else(|| RealWireError::FileListEntryRejected {
                reason: format!(
                    "xattr values declare more than MAX_XATTR_TOTAL_BYTES ({MAX_XATTR_TOTAL_BYTES}) bytes"
                ),
            })?;
        if let XattrDatum::Deferred { len, .. } = &pair.datum {
            require(*len > MAX_FULL_DATUM, || {
                format!(
                    "xattr {:?} is deferred at length {len}, which the peer reads inline \
                     (at most {MAX_FULL_DATUM} bytes)",
                    pair.name
                )
            })?;
        }
    }
    // `write_varint(ndx + 1)` with `ndx == -1`: the full list.
    out.extend_from_slice(&encode_varint(0));
    out.extend_from_slice(&encode_varint(pairs.len() as i32));
    for pair in pairs {
        // `name_len` counts the trailing NUL that rsync writes with the
        // name; `XattrPair::name` deliberately does not store it.
        out.extend_from_slice(&encode_varint(pair.name.len() as i32 + 1));
        out.extend_from_slice(&encode_varint(pair.datum.len() as i32));
        out.extend_from_slice(pair.name.as_bytes());
        out.push(0);
        match &pair.datum {
            XattrDatum::Inline(v) if v.len() <= MAX_FULL_DATUM => out.extend_from_slice(v),
            // Over the threshold the sender substitutes the digest and
            // remembers to ship the bytes in the section that follows the
            // per-file header.
            XattrDatum::Inline(v) => out.extend_from_slice(&xattr_value_digest(v)),
            XattrDatum::Deferred { digest, .. } => out.extend_from_slice(digest),
        }
    }
    Ok(())
}

/// Encode the per-file xattr datum section: the bytes of every value too
/// large to have ridden inside the file-list entry.
///
/// Wire shape, measured (`06-xattr-oob-wire-evidence.md` §2):
///
/// ```text
/// per over-threshold value: skip(varint) len(varint) datum
/// then: varint(0)
/// ```
///
/// `skip` is **not** the attribute's index. It is the distance from the
/// previously emitted attribute, starting from a notional -1, so the
/// first record in a list is always `1` and a run of large values in a row
/// reads `1 1 1`. Three measured cases separate the two readings: large
/// attributes at indices 0 and 2 produce `1, 2`, not `1, 3`. Because a
/// skip of zero cannot occur, `varint(0)` is unambiguous as the
/// terminator.
///
/// **The section is not only about large values.** It is emitted for every
/// entry whose iflags carry `ITEM_REPORT_XATTR` (`1<<8`, measured as the
/// `a0` to `a1` difference in the per-file shortint), so a file with
/// nothing but small attributes still emits the bare `varint(0)`. A file
/// with no attributes at all emits nothing. Getting that wrong
/// desynchronises the stream by exactly one byte, which is why the caller
/// decides on the iflags bit and this function is only ever called under
/// it.
pub fn encode_xattr_datum_section(pairs: &[XattrPair]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut previous: isize = -1;
    for (index, pair) in pairs.iter().enumerate() {
        if !pair.datum.is_out_of_band() {
            continue;
        }
        let skip = index as isize - previous;
        previous = index as isize;
        out.extend_from_slice(&encode_varint(skip as i32));
        out.extend_from_slice(&encode_varint(pair.datum.len() as i32));
        match &pair.datum {
            XattrDatum::Inline(v) => out.extend_from_slice(v),
            // A sender that only ever saw the digest cannot produce the
            // bytes. Reaching here means an entry decoded from a peer was
            // handed straight back to the encoder without being resolved.
            XattrDatum::Deferred { .. } => panic!(
                "xattr {:?} is still deferred: its bytes were never resolved from the \
                 out-of-band section, so they cannot be re-sent",
                pair.name
            ),
        }
    }
    out.extend_from_slice(&encode_varint(0));
    out
}

/// The generator's request for out-of-band xattr values
/// (`xattrs.c::send_xattr_request` with a NULL name): one skip varint per
/// value longer than [`MAX_FULL_DATUM`], numbered as in
/// [`encode_xattr_datum_section`], then `varint(0)`. The receiving side
/// writes it right after the iflags of an entry whose iflags carry
/// `ITEM_REPORT_XATTR`, and the sender then answers with the values in
/// [`encode_xattr_datum_section`] form. A stock sender sends a long value
/// only when it is asked for here: without the request the entry keeps
/// nothing but the digest. A set of short values still sends the bare
/// terminator.
///
/// Every long value is requested. rsync's generator skips the ones whose
/// digest matches the local file and copies those from the basis instead;
/// asking for all of them costs their bytes once and keeps the result
/// independent of whatever the local file holds.
pub fn encode_xattr_request_section(pairs: &[XattrPair]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut previous: isize = -1;
    for (index, pair) in pairs.iter().enumerate() {
        if !pair.datum.is_out_of_band() {
            continue;
        }
        out.extend_from_slice(&encode_varint((index as isize - previous) as i32));
        previous = index as isize;
    }
    out.extend_from_slice(&encode_varint(0));
    out
}

/// Read the out-of-band xattr datum section and fold the bytes back into
/// `pairs`, turning every [`XattrDatum::Deferred`] it names into an
/// [`XattrDatum::Inline`]. Returns the bytes consumed.
///
/// Exact mirror of [`encode_xattr_datum_section`], including the fact that
/// a lone `varint(0)` is a complete and legal section.
///
/// **Fail-closed, and then some.** Beyond the usual peer-supplied length
/// checks, the split form hands us an integrity check the inline form does
/// not have: the entry already carried MD5 of the value, so bytes that do
/// not hash to it are rejected rather than applied. Refusing here costs
/// nothing and is the only place the check can be made.
///
/// Truncation is reported as [`RealWireError::TruncatedBuffer`] for the
/// same reason as in the entry blob: the section is read from a streaming
/// buffer and a record straddling a frame boundary must be retried, not
/// treated as hostile.
pub fn resolve_xattr_datum_section(
    buf: &[u8],
    pairs: &mut [XattrPair],
) -> Result<usize, RealWireError> {
    let mut cursor = 0usize;
    let mut previous: isize = -1;

    loop {
        let (skip, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        if skip == 0 {
            return Ok(cursor);
        }
        if skip < 0 {
            return Err(RealWireError::XattrDatumSectionInvalid {
                field: "skip",
                value: skip,
            });
        }

        // `skip` is a distance from the previously resolved attribute, so
        // the index it lands on has to be computed, not read.
        let index =
            previous
                .checked_add(skip as isize)
                .ok_or(RealWireError::XattrDatumSectionInvalid {
                    field: "skip",
                    value: skip,
                })?;
        if index < 0 || index as usize >= pairs.len() {
            return Err(RealWireError::XattrDatumSectionInvalid {
                field: "skip walks past the attribute list",
                value: index as i64,
            });
        }
        previous = index;
        let index = index as usize;

        let (declared, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        if declared < 0 {
            return Err(RealWireError::XattrDatumSectionInvalid {
                field: "datum_len",
                value: declared,
            });
        }
        let declared = declared as usize;

        // Only an attribute the entry marked as out-of-band may receive
        // bytes here. An already-inline one would mean the peer is
        // contradicting its own entry, and a second record for the same
        // attribute would mean it is overwriting a resolved value.
        let expected = match &pairs[index].datum {
            XattrDatum::Deferred { len, digest } => (*len, *digest),
            XattrDatum::Inline(_) => {
                return Err(RealWireError::XattrDatumUnexpected {
                    name: pairs[index].name.clone(),
                    reason: "its value already travelled inside the file-list entry",
                });
            }
        };
        if declared != expected.0 {
            return Err(RealWireError::XattrDatumUnexpected {
                name: pairs[index].name.clone(),
                reason: "the section declares a different length than the entry did",
            });
        }

        let available = buf.len().saturating_sub(cursor);
        if declared > available {
            return Err(RealWireError::TruncatedBuffer {
                at: "xattr_datum_section_payload",
                needed: declared,
                available,
            });
        }
        let value = buf[cursor..cursor + declared].to_vec();
        cursor += declared;

        if xattr_value_digest(&value) != expected.1 {
            return Err(RealWireError::XattrDatumDigestMismatch {
                name: pairs[index].name.clone(),
            });
        }

        pairs[index].datum = XattrDatum::Inline(value);
    }
}

/// Encode a `FileListEntry` using the same option set the decoder
/// would consume. Returns the byte sequence written to the wire.
///
/// **Caller contract**: `entry.flags` carries the XMIT_* gating
/// decisions (SAME_NAME, LONG_NAME, MOD_NSEC, USER_NAME_FOLLOWS, …).
/// The encoder honours those flags exactly: it does NOT recompute
/// SAME_TIME/SAME_MODE/SAME_UID/SAME_GID from entry deltas, because
/// the decision matrix lives one layer up (the planner /
/// flist-builder), and because the wire does not always set them by
/// value: the product profile sets SAME_UID|SAME_GID with no id at all.
/// For SAME_NAME, the encoder DOES compute `l1` from `entry.path` vs the
/// previous name in `state`, since that is the only well-defined choice
/// given the path.
///
/// Zero flags are mapped the way rsync maps them (see the flags section
/// below). An entry that breaks a precondition of the wire is refused with
/// a typed error, with nothing written and `state` unchanged:
/// - a SAME_MODE / SAME_TIME / SAME_UID / SAME_GID / SAME_RDEV_MAJOR flag
///   whose value differs from `state`, because the peer would silently apply
///   the previous entry's value, which is metadata loss (a `None` uid or gid
///   under its SAME flag means "inherit" and passes);
/// - a hard-link follower (`XMIT_HLINKED` without `XMIT_HLINK_FIRST`): its
///   body on the wire is a `first_hlink_ndx`, which this codec does not
///   write, and a full entry in its place would make the receiver read the
///   file size as that index (group leaders are full entries and encode);
/// - `XMIT_HLINK_FIRST` without `XMIT_HLINKED`, which shares its bit with
///   `XMIT_IO_ERROR_ENDLIST` and in classic flags reads as the end of the
///   list with an I/O error;
/// - a carried uid or gid outside `0..=u32::MAX`, an ACL the wire cannot
///   carry (see `encode_acl_wire`), and an xattr list it cannot carry, such
///   as a deferred value of inline length (see `encode_xattr_blob`);
/// - `XMIT_MOD_NSEC` below protocol 31, where this codec writes no
///   nanoseconds and rsync's receiver still reads them for the bit;
/// - a path, symlink target, owner or group name, ACL name or xattr name
///   with an embedded NUL, where rsync's receiver ends the string;
/// - a path or a symlink target that is not UTF-8 when
///   `options.require_utf8_names` is set ([`RealWireError::NonUtf8Name`]);
/// - a path or a symlink target at or past [`MAXPATHLEN`]
///   ([`RealWireError::PathTooLong`]), a protocol below 30
///   ([`RealWireError::FileListProtocolUnsupported`]), and a field the
///   session or the entry's flags do not put on the wire, or one they do
///   put there that is missing: nanoseconds, a checksum, a uid or gid the
///   session does not carry or a missing one it does (under `XMIT_SAME_*`
///   the inherited value, or `None`), owner and group names, the target of
///   a `-l` symlink, a device number, ACL data
///   ([`RealWireError::FileListEntryRejected`]). Xattrs are the one field a
///   `-X` session accepts as `None`, written as the empty list: no xattr
///   and an empty list are the same fact, while an ACL left out and
///   written empty would replace the file's real one.
///
/// Otherwise the entry becomes the new `state`, exactly as on the decoding
/// side. [`encode_file_list_entry`] is the same encoder for entries whose
/// preconditions the caller guarantees.
pub fn try_encode_file_list_entry(
    entry: &FileListEntry,
    options: &FileListDecodeOptions,
    state: &mut FileListCodecState,
) -> Result<Vec<u8>, RealWireError> {
    let mut out = Vec::with_capacity(64);

    if options.protocol < 30 {
        return Err(RealWireError::FileListProtocolUnsupported {
            protocol: options.protocol,
        });
    }
    // rsync's sender sets XMIT_MOD_NSEC only from protocol 31
    // (`flist.c::send_file_entry`: `NSEC_BUMP(file) && protocol_version
    // >= 31`), and its receiver reads the nanoseconds whenever the bit is
    // set, at any protocol (`flist.c::recv_file_entry`). This codec writes
    // the field from 31 only, so at 30 the bit would go out without it.
    require(
        options.protocol >= 31 || entry.flags & XMIT_MOD_NSEC == 0,
        || {
            format!(
                "entry {:?} sets XMIT_MOD_NSEC at protocol {}, which carries no nanoseconds",
                entry.path_lossy(),
                options.protocol
            )
        },
    )?;
    check_path_len("path", &entry.path)?;
    if let Some(target) = entry.symlink_target.as_deref() {
        check_path_len("symlink_target", target)?;
    }
    // The decoder's UTF-8 rule on what is sent: a session that requires
    // UTF-8 names (the driver's) refuses any other path or symlink target
    // before a byte of the entry is written.
    check_utf8_name(&entry.path, options)?;
    if let Some(target) = entry.symlink_target.as_deref() {
        check_utf8_name(target, options)?;
    }
    // rsync keeps a received name and link target as C strings
    // (`flist.c::recv_file_entry` NUL-terminates them and reads the name
    // with `strlcpy`, `strrchr` and `strlen`), so an embedded NUL would cut
    // the name the receiver uses short of the one this state records.
    for (field, bytes) in [
        ("path", Some(entry.path.as_slice())),
        ("symlink_target", entry.symlink_target.as_deref()),
    ] {
        if let Some(bytes) = bytes {
            require(!bytes.contains(&0), || {
                format!(
                    "{field} of entry {:?} contains a NUL byte, where rsync ends the name",
                    entry.path_lossy()
                )
            })?;
        }
    }
    require(
        entry.flags & XMIT_HLINKED == 0 || entry.flags & XMIT_HLINK_FIRST != 0,
        || {
            format!(
                "entry {:?} is a hard-link follower (XMIT_HLINKED without XMIT_HLINK_FIRST): \
         hard links are not supported in this version",
                entry.path_lossy()
            )
        },
    )?;
    // XMIT_HLINK_FIRST is the bit of XMIT_IO_ERROR_ENDLIST, and it means
    // a hard-link leader only next to XMIT_HLINKED. Alone it is no entry
    // rsync sends: in classic flags the encoder adds XMIT_EXTENDED_FLAGS,
    // and `04 10` is the end of the list with an I/O error, so the peer
    // would read the name length as the error code.
    require(
        entry.flags & XMIT_HLINK_FIRST == 0 || entry.flags & XMIT_HLINKED != 0,
        || {
            format!(
                "entry {:?} sets XMIT_HLINK_FIRST without XMIT_HLINKED, \
         which the peer reads as the end of the list",
                entry.path_lossy()
            )
        },
    )?;
    // A uid or gid goes out as its low 32 bits (`id_on_wire`), and the
    // peer inherits that value for a later XMIT_SAME_UID or XMIT_SAME_GID.
    // An id outside `0..=u32::MAX` would leave this state on a value the
    // peer never saw, so it is refused before anything is written.
    for (field, id, carried) in [
        ("uid", entry.uid, options.preserve_uid),
        ("gid", entry.gid, options.preserve_gid),
    ] {
        if let (true, Some(id)) = (carried, id) {
            require(u32::try_from(id).is_ok(), || {
                format!(
                    "entry {:?} has {field} {id}, outside the 32-bit ids the wire carries",
                    entry.path_lossy()
                )
            })?;
        }
    }

    if entry.flags & XMIT_SAME_MODE != 0 {
        require(entry.mode == state.mode, || {
            format!(
                "entry {:?} sets XMIT_SAME_MODE but its mode differs from the previous entry",
                entry.path_lossy()
            )
        })?;
    }
    if entry.flags & XMIT_SAME_TIME != 0 {
        require(entry.mtime == state.mtime, || {
            format!(
                "entry {:?} sets XMIT_SAME_TIME but its mtime differs from the previous entry",
                entry.path_lossy()
            )
        })?;
    }
    if options.preserve_uid && entry.flags & XMIT_SAME_UID != 0 {
        require(entry.uid.is_none() || entry.uid == Some(state.uid), || {
            format!(
                "entry {:?} sets XMIT_SAME_UID but its uid differs from the previous entry",
                entry.path_lossy()
            )
        })?;
    }
    if options.preserve_gid && entry.flags & XMIT_SAME_GID != 0 {
        require(entry.gid.is_none() || entry.gid == Some(state.gid), || {
            format!(
                "entry {:?} sets XMIT_SAME_GID but its gid differs from the previous entry",
                entry.path_lossy()
            )
        })?;
    }

    // The name suffix decides XMIT_LONG_NAME, which goes out with the flags:
    // rsync's sender sets it for any suffix above 255 bytes
    // (`flist.c::send_file_entry`: `if (l2 > 255) xflags |= XMIT_LONG_NAME`),
    // so a name that long is encoded, never refused. An NTFS or APFS name
    // can exceed 255 UTF-8 bytes within its filesystem's limit.
    let same_name = (entry.flags & XMIT_SAME_NAME) != 0;
    let (l1, suffix) = compute_flist_name_split(&entry.path, state.previous_name(), same_name);
    let flags = if suffix.len() > u8::MAX as usize {
        entry.flags | XMIT_LONG_NAME
    } else {
        entry.flags
    };

    // --- 1. Flags ---------------------------------------------------------
    // The bytes rsync's sender writes (`flist.c::send_file_entry`):
    //   varint:  write_varint(f, xflags ? xflags : XMIT_EXTENDED_FLAGS);
    //   classic: if (!xflags && !S_ISDIR(mode)) xflags |= XMIT_TOP_DIR;
    //            if ((xflags & 0xFF00) || !xflags) {
    //                xflags |= XMIT_EXTENDED_FLAGS; write_shortint(f, xflags);
    //            } else write_byte(f, xflags);
    // Zero flags are therefore mapped, never written as the end-of-list
    // marker, and a classic entry with any high bit (XMIT_MOD_NSEC, the name
    // FOLLOWS bits) carries its second byte whether or not the caller set
    // XMIT_EXTENDED_FLAGS: writing the low byte alone of the product's
    // MOD_NSEC-only entry gave `00`, the end of the list, against rsync
    // 3.1.3. One condition goes beyond rsync, whose sender never has
    // XMIT_EXTENDED_FLAGS set at this point: an entry decoded from `04 00`
    // (a directory with no other flag) has, and must go back out in the
    // same two bytes.
    if options.xfer_flags_as_varint {
        let xflags = if flags == 0 {
            XMIT_EXTENDED_FLAGS
        } else {
            flags
        };
        out.extend_from_slice(&encode_varint(xflags as i32));
    } else {
        // `flist.c::send_file_entry`, protocol 28+ without varint flags: a
        // zero value would read as end of list, so a non-directory gets
        // XMIT_TOP_DIR; any bit in the high byte, or a value still zero,
        // turns on XMIT_EXTENDED_FLAGS and goes out as a little-endian
        // short. Until 2026-09-24 the high byte was dropped unless the
        // caller had set XMIT_EXTENDED_FLAGS itself: the product entry
        // (XMIT_MOD_NSEC, 0x2000) went out as the single byte 0x00, and
        // rsync 3.1.3 read the upload's file list as empty.
        // Classic flags are at most a short; protocol 31 defines no bit
        // above 14. A wider value would be truncated on the wire without a
        // trace, so it is refused like the encoder's other preconditions,
        // in release builds too.
        require(flags <= 0xFFFF, || {
            format!(
                "entry {:?} has flags {:#x}, wider than the classic two-byte encoding",
                entry.path, flags
            )
        })?;
        let mut xflags = flags;
        if xflags == 0 && !is_directory_mode(entry.mode) {
            xflags |= XMIT_TOP_DIR;
        }
        // XMIT_EXTENDED_FLAGS already set also means two bytes: an entry
        // decoded from `04 00` (a directory with no other flag) carries
        // 0x0004, and as the single byte `04` the peer would read the next
        // byte as the high half. rsync's sender never has the bit set at
        // this point, so its bytes are unchanged (found by the B1 lane).
        if xflags & 0xFF00 != 0 || xflags == 0 || xflags & XMIT_EXTENDED_FLAGS != 0 {
            xflags |= XMIT_EXTENDED_FLAGS;
            out.extend_from_slice(&(xflags as u16).to_le_bytes());
        } else {
            out.push(xflags as u8);
        }
    }

    // --- 2. Name length + suffix bytes -----------------------------------
    // A suffix above 255 bytes always has XMIT_LONG_NAME here (see above),
    // so the one-byte length never cuts it.
    if same_name {
        out.push(l1 as u8);
    }
    if (flags & XMIT_LONG_NAME) != 0 {
        out.extend_from_slice(&encode_varint(suffix.len() as i32));
    } else {
        out.push(suffix.len() as u8);
    }
    out.extend_from_slice(suffix);

    // --- 3. Size (varlong, min_bytes=3) ----------------------------------
    out.extend_from_slice(&encode_varlong(entry.size, 3));

    // --- 4. mtime (varlong, min_bytes=4) unless XMIT_SAME_TIME -----------
    if (entry.flags & XMIT_SAME_TIME) == 0 {
        out.extend_from_slice(&encode_varlong(entry.mtime, 4));
    }

    // --- 5. mtime nsec (protocol ≥ 31, XMIT_MOD_NSEC) --------------------
    // Exact mirror of the decoder: nanoseconds the entry does not write,
    // or a bit set without them, are caller bugs (one would be lost, the
    // other would put a made-up 0 on the wire).
    if options.protocol >= 31 && (entry.flags & XMIT_MOD_NSEC) != 0 {
        let n = entry
            .mtime_nsec
            .ok_or_else(|| RealWireError::FileListEntryRejected {
                reason: format!(
                    "entry {:?} sets XMIT_MOD_NSEC but carries no nanoseconds",
                    entry.path_lossy()
                ),
            })?;
        out.extend_from_slice(&encode_varint(n));
    } else {
        require(entry.mtime_nsec.is_none(), || {
            format!(
                "entry {:?} carries nanoseconds the entry does not put on the wire",
                entry.path_lossy()
            )
        })?;
    }

    // --- 6. Mode (u32 LE) unless XMIT_SAME_MODE --------------------------
    if (entry.flags & XMIT_SAME_MODE) == 0 {
        out.extend_from_slice(&entry.mode.to_le_bytes());
    }

    // --- 7. uid + optional name ------------------------------------------
    // The decoder fills `uid_name` only when the name is on the wire, so a
    // name supplied where none is written would be lost without a trace.
    require(
        entry.uid_name.is_none()
            || (options.preserve_uid
                && entry.flags & XMIT_SAME_UID == 0
                && entry.flags & XMIT_USER_NAME_FOLLOWS != 0),
        || {
            format!(
                "entry {:?} carries a uid_name the entry does not put on the wire",
                entry.path_lossy()
            )
        },
    )?;
    // A uid the session does not carry would be lost, and a missing one it
    // does carry would go out as 0, root: both are caller bugs.
    require(options.preserve_uid || entry.uid.is_none(), || {
        format!(
            "entry {:?} carries a uid the session does not put on the wire",
            entry.path_lossy()
        )
    })?;
    if options.preserve_uid && (entry.flags & XMIT_SAME_UID) == 0 {
        let uid_value = entry
            .uid
            .ok_or_else(|| RealWireError::FileListEntryRejected {
                reason: format!(
                    "entry {:?} carries no uid, which the session puts on the wire",
                    entry.path_lossy()
                ),
            })?;
        out.extend_from_slice(&encode_varint(id_on_wire(uid_value)));
        if (entry.flags & XMIT_USER_NAME_FOLLOWS) != 0 {
            let name =
                entry
                    .uid_name
                    .as_deref()
                    .ok_or_else(|| RealWireError::FileListEntryRejected {
                        reason: format!(
                            "entry {:?} sets the uid name-follows bit but carries no uid_name",
                            entry.path_lossy()
                        ),
                    })?;
            require(name.len() <= u8::MAX as usize, || {
                format!("uid_name length {} exceeds u8 wire encoding", name.len())
            })?;
            // `uidlist.c::recv_user_name` keeps the name as a C string.
            require(!name.contains('\0'), || {
                format!("uid_name {name:?} contains a NUL byte, where rsync ends the name")
            })?;
            out.push(name.len() as u8);
            out.extend_from_slice(name.as_bytes());
        }
    }

    // --- 8. gid + optional name ------------------------------------------
    // The decoder fills `gid_name` only when the name is on the wire, so a
    // name supplied where none is written would be lost without a trace.
    require(
        entry.gid_name.is_none()
            || (options.preserve_gid
                && entry.flags & XMIT_SAME_GID == 0
                && entry.flags & XMIT_GROUP_NAME_FOLLOWS != 0),
        || {
            format!(
                "entry {:?} carries a gid_name the entry does not put on the wire",
                entry.path_lossy()
            )
        },
    )?;
    // A gid the session does not carry would be lost, and a missing one it
    // does carry would go out as 0, root: both are caller bugs.
    require(options.preserve_gid || entry.gid.is_none(), || {
        format!(
            "entry {:?} carries a gid the session does not put on the wire",
            entry.path_lossy()
        )
    })?;
    if options.preserve_gid && (entry.flags & XMIT_SAME_GID) == 0 {
        let gid_value = entry
            .gid
            .ok_or_else(|| RealWireError::FileListEntryRejected {
                reason: format!(
                    "entry {:?} carries no gid, which the session puts on the wire",
                    entry.path_lossy()
                ),
            })?;
        out.extend_from_slice(&encode_varint(id_on_wire(gid_value)));
        if (entry.flags & XMIT_GROUP_NAME_FOLLOWS) != 0 {
            let name =
                entry
                    .gid_name
                    .as_deref()
                    .ok_or_else(|| RealWireError::FileListEntryRejected {
                        reason: format!(
                            "entry {:?} sets the gid name-follows bit but carries no gid_name",
                            entry.path_lossy()
                        ),
                    })?;
            require(name.len() <= u8::MAX as usize, || {
                format!("gid_name length {} exceeds u8 wire encoding", name.len())
            })?;
            // `uidlist.c::recv_user_name` keeps the name as a C string.
            require(!name.contains('\0'), || {
                format!("gid_name {name:?} contains a NUL byte, where rsync ends the name")
            })?;
            out.push(name.len() as u8);
            out.extend_from_slice(name.as_bytes());
        }
    }

    // --- 8.2 Device number (`-D`) -----------------------------------------
    // Exact mirror of the decoder. A number the session does not carry, or
    // a missing one it does, is a caller bug: one would desynchronise the
    // peer, the other would give the device a number it never had.
    if carries_rdev(entry.mode, options) {
        let rdev = entry
            .rdev
            .ok_or_else(|| RealWireError::FileListEntryRejected {
                reason: format!(
                    "device entry {:?} negotiated -D but carries no device number",
                    entry.path_lossy()
                ),
            })?;
        if entry.flags & XMIT_SAME_RDEV_MAJOR != 0 {
            require(rdev.major == state.rdev_major, || {
                format!("entry {:?} sets XMIT_SAME_RDEV_MAJOR but its major differs from the previous device",
                entry.path_lossy())
            })?;
        } else {
            out.extend_from_slice(&encode_varint(rdev.major as i32));
        }
        out.extend_from_slice(&encode_varint(rdev.minor as i32));
    } else {
        require(entry.rdev.is_none(), || {
            format!(
                "entry {:?} carries a device number the session does not put on the wire",
                entry.path_lossy()
            )
        })?;
    }

    // --- 8.5 Symlink target (proto >= 30, `-l` and S_ISLNK(mode)) ----------
    // Exact mirror of the decoder: `write_varint(len)` then `len` raw
    // bytes, only for symlink entries of a `-l` session.
    if options.preserve_links && is_symlink_mode(entry.mode) {
        // The decoder always fills the target of a `-l` symlink, an empty
        // one included, so a missing target is a caller bug.
        let target = entry.symlink_target.as_deref().ok_or_else(|| {
            RealWireError::FileListEntryRejected {
                reason: format!(
                    "symlink entry {:?} carries no target, which the session puts on the wire",
                    entry.path_lossy()
                ),
            }
        })?;
        out.extend_from_slice(&encode_varint(target.len() as i32));
        out.extend_from_slice(target);
    } else {
        require(entry.symlink_target.is_none(), || {
            format!(
                "entry {:?} carries a symlink target the session does not put on the wire",
                entry.path_lossy()
            )
        })?;
    }

    // --- 9. Checksum (always_checksum) ------------------------------------
    // Mirror of the decoder gate: from proto 28 onward
    // `flist.c::send_file_entry` sends the flist checksum only for
    // `S_ISREG(mode)`, never for a directory or a symlink.
    if options.always_checksum && options.csum_len > 0 && is_regular_mode(entry.mode) {
        require(entry.checksum.len() == options.csum_len, || {
            format!(
                "checksum length mismatch: entry has {} bytes, options.csum_len = {}",
                entry.checksum.len(),
                options.csum_len
            )
        })?;
        out.extend_from_slice(&entry.checksum);
    } else {
        // The decoder reads a checksum only for a regular file under
        // `-c`, so one carried anywhere else would be lost.
        require(entry.checksum.is_empty(), || {
            format!(
                "entry {:?} carries a checksum the session does not put on the wire (rsync sends one only for a regular file under -c)",
                entry.path_lossy()
            )
        })?;
    }

    // --- 9.5 ACL (`-A` negotiated, skipped on symlinks) -------------------
    // Mirror of the decoder: after checksum, before xattr. A non-symlink
    // under `-A` always emits an access ACL. Directories also emit a default
    // ACL. Missing model fields are caller bugs: silently inventing an empty
    // ACL here would turn a forgotten filesystem read into metadata loss.
    // Symlinks emit zero ACL bytes even when the session negotiated `-A`.
    if options.preserve_acls {
        if is_symlink_mode(entry.mode) {
            require(entry.acls.is_none(), || {
                format!(
                    "symlink entry {:?} carries ACL bytes, which rsync never puts on the wire",
                    entry.path_lossy()
                )
            })?;
        } else {
            let acls = entry
                .acls
                .as_ref()
                .ok_or_else(|| RealWireError::FileListEntryRejected {
                    reason: format!(
                        "entry {:?} negotiated -A but carries no access ACL",
                        entry.path_lossy()
                    ),
                })?;
            encode_acl_wire(&acls.access, &mut out)?;
            if is_directory_mode(entry.mode) {
                let default =
                    acls.default
                        .as_ref()
                        .ok_or_else(|| RealWireError::FileListEntryRejected {
                            reason: format!(
                                "directory entry {:?} negotiated -A but carries no default ACL",
                                entry.path_lossy()
                            ),
                        })?;
                encode_acl_wire(default, &mut out)?;
            } else {
                require(acls.default.is_none(), || {
                    format!(
                        "non-directory entry {:?} carries a default ACL that rsync would not send",
                        entry.path_lossy()
                    )
                })?;
            }
        }
    } else {
        require(entry.acls.is_none(), || {
            format!(
                "entry {:?} carries ACL data but the session did not negotiate -A",
                entry.path_lossy()
            )
        })?;
    }

    // --- 10. Xattr blob (`-X` negotiated) ---------------------------------
    // Mirror of the decoder: last field, after checksum and ACL, keyed on
    // the option alone. `None` under an xattr session means "this file has
    // no extended attribute", which is still two bytes on the wire
    // (`00 00`), because with `-X` active rsync makes the blob mandatory.
    // Decoding that back therefore yields `Some(vec![])`, not `None`.
    if options.preserve_xattrs {
        encode_xattr_blob(entry.xattrs.as_ref(), &mut out)?;
    } else {
        // Emitting the blob would desynchronise a peer that never
        // negotiated `-X`; dropping it quietly would lose metadata the
        // caller explicitly attached. Both are wrong, so the mismatch is
        // a caller bug and says so.
        require(entry.xattrs.is_none(), || {
            format!(
                "entry {:?} carries {} xattr(s) but the session did not negotiate -X",
                entry.path_lossy(),
                entry.xattrs.as_ref().map_or(0, XattrWireEntry::literal_len)
            )
        })?;
    }

    state.advance(entry, options);
    Ok(out)
}

/// [`try_encode_file_list_entry`] for an entry whose preconditions the
/// caller guarantees (a fixture, an oracle re-encode): a broken
/// precondition is a bug in the caller and panics with the refusal.
/// Code that encodes an entry it did not build itself, such as the
/// driver's upload of a caller's entry, uses the fallible form.
pub fn encode_file_list_entry(
    entry: &FileListEntry,
    options: &FileListDecodeOptions,
    state: &mut FileListCodecState,
) -> Vec<u8> {
    try_encode_file_list_entry(entry, options, state).unwrap_or_else(|err| panic!("{err}"))
}

/// [`require`] for [`encode_id_list`]: the refusal is the list's.
fn require_id_list(holds: bool, reason: impl FnOnce() -> String) -> Result<(), RealWireError> {
    if holds {
        Ok(())
    } else {
        Err(RealWireError::IdListRejected { reason: reason() })
    }
}

/// `Ok` when `holds`, otherwise the encoder's refusal of the entry, with
/// the reason built only on that path.
fn require(holds: bool, reason: impl FnOnce() -> String) -> Result<(), RealWireError> {
    if holds {
        Ok(())
    } else {
        Err(RealWireError::FileListEntryRejected { reason: reason() })
    }
}

/// Refuse a name field at or past [`MAXPATHLEN`], with the error the
/// decoder gives for the same field.
fn check_path_len(field: &'static str, bytes: &[u8]) -> Result<(), RealWireError> {
    if bytes.len() >= MAXPATHLEN {
        return Err(RealWireError::PathTooLong {
            field,
            declared: bytes.len(),
            max: MAXPATHLEN - 1,
        });
    }
    Ok(())
}

/// Encode the end-of-list marker of a list that met no I/O error: `00 00`
/// (two varint zeros) with varint flags, `00` with classic flags.
pub fn encode_file_list_terminator(options: &FileListDecodeOptions) -> Vec<u8> {
    if options.xfer_flags_as_varint {
        vec![0u8, 0u8]
    } else {
        vec![0u8]
    }
}

/// Encode the end-of-list marker carrying `io_error`, in the shapes of
/// `flist.c::write_end_of_flist`, which the decoder reads as `EndOfList`:
///
/// | Flags | `io_error` | Wire |
/// |---|---|---|
/// | any | 0 | [`encode_file_list_terminator`] |
/// | varint | not 0 | `varint(0) varint(io_error)` |
/// | classic | not 0 | `04 10 varint(io_error)` (`XMIT_EXTENDED_FLAGS \| XMIT_IO_ERROR_ENDLIST`) |
///
/// With classic flags a nonzero error needs
/// [`FileListDecodeOptions::has_safe_file_list`]: without it stock rsync
/// rejects the extended marker ("Invalid flist flag"), so the error is
/// refused here with [`RealWireError::FileListIoErrorUnsupported`] instead
/// of being written to a peer that cannot read it or silently dropped.
/// With varint flags the receiver reads the error after the zero flags in
/// any session (`flist.c::recv_file_list`), so it is written, where
/// rsync's own sender would write a plain end without a safe file list.
pub fn encode_file_list_terminator_with_io_error(
    options: &FileListDecodeOptions,
    io_error: i32,
) -> Result<Vec<u8>, RealWireError> {
    if io_error == 0 {
        return Ok(encode_file_list_terminator(options));
    }
    let mut out = if options.xfer_flags_as_varint {
        encode_varint(0)
    } else {
        if !options.has_safe_file_list() {
            return Err(RealWireError::FileListIoErrorUnsupported { io_error });
        }
        let flags = XMIT_EXTENDED_FLAGS | XMIT_IO_ERROR_ENDLIST;
        vec![(flags & 0xFF) as u8, (flags >> 8) as u8]
    };
    out.extend_from_slice(&encode_varint(io_error));
    Ok(out)
}

// ---------------------------------------------------------------------------
// B1: uid / gid name lists.
//
// Without incremental recursion the file-list entries carry bare ids and
// the names follow the list, one list per preserved id kind
// (`uidlist.c::send_id_lists`). Measured on `p2-dl-noinc`:
//
//   83 ea 08 "testuser"   id 1002, name length, name
//   00 04 "root"          end (varint 0), then with CF_ID0_NAMES the name of id 0
//
// With incremental recursion the names ride inline in the entries
// (`XMIT_USER_NAME_FOLLOWS`) and these lists are not sent.
// ---------------------------------------------------------------------------

/// One uid or gid name list, as sent after a non-incremental file list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdNameList {
    /// `(id, name)` pairs in wire order. Never id 0: a zero id is the
    /// list terminator on the wire.
    pub names: Vec<(i64, String)>,
    /// Name of id 0, present iff `CF_ID0_NAMES` was negotiated.
    pub id0_name: Option<String>,
}

/// Read a name prefixed by one length byte.
fn read_byte_len_name(
    buf: &[u8],
    cursor: usize,
    at: &'static str,
) -> Result<(String, usize), RealWireError> {
    let Some(&len) = buf.get(cursor) else {
        return Err(RealWireError::TruncatedBuffer {
            at,
            needed: 1,
            available: 0,
        });
    };
    let len = len as usize;
    let name = read_utf8_slice(buf, cursor + 1, len)?;
    Ok((name, 1 + len))
}

/// A uid or gid as read off the wire. rsync sends ids through a signed
/// 32-bit varint and reads them back into the unsigned `id_t`
/// (`uidlist.c::recv_id_list`, `flist.c::recv_file_entry`), so an id at or
/// above 2^31 arrives negative: it is taken back as the same 32 bits,
/// unsigned.
pub(crate) fn wire_id(raw: i64) -> i64 {
    i64::from(raw as i32 as u32)
}

/// The signed 32-bit varint value a uid or gid goes out as, the inverse of
/// [`wire_id`]: the low 32 bits of the id, an id at or above 2^31 included.
/// Ids come from the 32-bit `uid_t` and `gid_t`.
pub(crate) fn id_on_wire(id: i64) -> i32 {
    id as u32 as i32
}

/// Decode one uid or gid list. `id0_names` is the negotiated
/// `CF_ID0_NAMES` compat flag. Returns the list and the bytes consumed.
pub fn decode_id_list(buf: &[u8], id0_names: bool) -> Result<(IdNameList, usize), RealWireError> {
    let mut cursor = 0usize;
    let mut list = IdNameList::default();
    loop {
        let (id, consumed) = decode_varint(&buf[cursor..])?;
        cursor += consumed;
        if id == 0 {
            break;
        }
        let id = wire_id(id);
        let (name, consumed) = read_byte_len_name(buf, cursor, "id_list_name_len")?;
        cursor += consumed;
        list.names.push((id, name));
    }
    if id0_names {
        let (name, consumed) = read_byte_len_name(buf, cursor, "id_list_id0_name_len")?;
        cursor += consumed;
        list.id0_name = Some(name);
    }
    Ok((list, cursor))
}

/// [`decode_id_list`] for a list that arrives in pieces: each
/// [`IdListDecoder::feed`] consumes the complete records at the front of
/// what it is given, once, and keeps the list decoded so far, so a list
/// split over many frames costs one pass over its bytes, where decoding
/// the whole buffer again at every frame cost one pass per frame. A
/// record past `max_records` is refused before its name is read, repeated
/// ids included: every wire record counts, so a list cannot grow the work
/// or the pending list past the budget by naming one id over and over.
#[derive(Debug)]
pub struct IdListDecoder {
    list: IdNameList,
    id0_names: bool,
    ids_done: bool,
    max_records: usize,
}

impl IdListDecoder {
    /// A decoder for one list; `id0_names` is the negotiated
    /// `CF_ID0_NAMES` compat flag.
    pub fn new(id0_names: bool, max_records: usize) -> Self {
        Self {
            list: IdNameList::default(),
            id0_names,
            ids_done: false,
            max_records,
        }
    }

    /// Consume the complete records at the front of `buf`. Returns the
    /// bytes consumed and whether the list is complete (its terminator
    /// and, with `CF_ID0_NAMES`, the name of id 0); a record cut by the
    /// end of `buf` is left there for the next call.
    pub fn feed(&mut self, buf: &[u8]) -> Result<(usize, bool), RealWireError> {
        fn incomplete(e: &RealWireError) -> bool {
            match e {
                RealWireError::TruncatedBuffer { .. } => true,
                RealWireError::InvalidNameLen {
                    declared,
                    available,
                } => available < declared,
                _ => false,
            }
        }
        let mut cursor = 0usize;
        while !self.ids_done {
            let (id, id_len) = match decode_varint(&buf[cursor..]) {
                Ok(v) => v,
                Err(e) if incomplete(&e) => return Ok((cursor, false)),
                Err(e) => return Err(e),
            };
            if id == 0 {
                cursor += id_len;
                self.ids_done = true;
                break;
            }
            if self.list.names.len() >= self.max_records {
                return Err(RealWireError::IdListTooLong {
                    limit: self.max_records,
                });
            }
            match read_byte_len_name(buf, cursor + id_len, "id_list_name_len") {
                Ok((name, name_len)) => {
                    note_id_record_decoded();
                    self.list.names.push((wire_id(id), name));
                    cursor += id_len + name_len;
                }
                Err(e) if incomplete(&e) => return Ok((cursor, false)),
                Err(e) => return Err(e),
            }
        }
        if self.id0_names && self.list.id0_name.is_none() {
            match read_byte_len_name(buf, cursor, "id_list_id0_name_len") {
                Ok((name, name_len)) => {
                    cursor += name_len;
                    self.list.id0_name = Some(name);
                }
                Err(e) if incomplete(&e) => return Ok((cursor, false)),
                Err(e) => return Err(e),
            }
        }
        Ok((cursor, true))
    }

    /// The decoded list, once [`Self::feed`] reported it complete.
    pub fn into_list(self) -> IdNameList {
        self.list
    }
}

#[cfg(test)]
thread_local! {
    /// Id-list records [`IdListDecoder`] decoded on this thread.
    /// Test-only, per thread so parallel tests do not see each other's.
    static ID_RECORDS_DECODED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_id_record_decoded() {
    ID_RECORDS_DECODED.with(|c| c.set(c.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn note_id_record_decoded() {}

/// This thread's decoded id-list records since the last call, which
/// resets the count.
#[cfg(test)]
pub(crate) fn take_id_records_decoded() -> u64 {
    ID_RECORDS_DECODED.with(|c| c.replace(0))
}

/// Encode one uid or gid list, exact mirror of [`decode_id_list`].
///
/// A list the wire cannot carry is refused with
/// [`RealWireError::IdListRejected`], writing nothing: an id that is
/// 0 or wider than 32 bits (0 ends the list), a name longer than 255 bytes
/// or with an embedded NUL (`uidlist.c::recv_user_name` keeps the name as
/// a C string, so the peer would map the prefix), and a name for id 0 that
/// is missing with `CF_ID0_NAMES` or present without it.
pub fn encode_id_list(list: &IdNameList, id0_names: bool) -> Result<Vec<u8>, RealWireError> {
    let check_name = |name: &str| {
        require_id_list(name.len() <= u8::MAX as usize, || {
            format!(
                "id list name length {} exceeds u8 wire encoding",
                name.len()
            )
        })?;
        require_id_list(!name.contains('\0'), || {
            format!("id list name {name:?} contains a NUL byte, where rsync ends the name")
        })
    };
    for (id, name) in &list.names {
        require_id_list(*id > 0 && *id <= i64::from(u32::MAX), || {
            format!("id list entry {id} is not a 32-bit id other than 0 (0 terminates the list)")
        })?;
        check_name(name)?;
    }
    match (id0_names, list.id0_name.as_deref()) {
        (true, Some(name)) => check_name(name)?,
        (true, None) => {
            return Err(RealWireError::IdListRejected {
                reason: "CF_ID0_NAMES negotiated but the id list carries no name for id 0"
                    .to_string(),
            })
        }
        (false, Some(_)) => {
            return Err(RealWireError::IdListRejected {
                reason: "id list carries a name for id 0 but CF_ID0_NAMES was not negotiated"
                    .to_string(),
            })
        }
        (false, None) => {}
    }
    let mut out = Vec::new();
    let push_name = |out: &mut Vec<u8>, name: &str| {
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
    };
    for (id, name) in &list.names {
        out.extend_from_slice(&encode_varint(id_on_wire(*id)));
        push_name(&mut out, name);
    }
    out.extend_from_slice(&encode_varint(0));
    if let Some(name) = list.id0_name.as_deref().filter(|_| id0_names) {
        push_name(&mut out, name);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// B1: streaming file-list decoder.
//
// Measured on `p8-dl`: one
// directory of 50,000 files is ONE segment of 2,546,687 bytes spread over
// MSG_DATA frames of up to 65,532 bytes. A decoder that buffers the whole
// list before looking at it needs a ceiling on the list, and any ceiling
// small enough to protect memory rejects a legitimate directory. This one
// holds at most one incomplete entry plus the last chunk fed, as long as
// the caller drains every decoded entry before feeding the next chunk, and
// bounds the entry, not the list.
// ---------------------------------------------------------------------------

/// Ceiling on the bytes one file-list entry may occupy before it is
/// complete. It bounds one entry, never the list.
///
/// The largest legal entry is a directory (the only kind with two ACLs),
/// every field at the ceiling this codec enforces:
///
/// | Field | Bytes |
/// |---|---|
/// | flags, size, mtime, nsec, mode, uid, gid | under 64 |
/// | path, `MAXPATHLEN` 4096 minus the NUL, plus its length varint | 4,100 |
/// | owner and group names | 2 x 256 |
/// | two ACLs, [`MAX_ACL_NAMED_ENTRIES`] names of [`MAX_ACL_NAME_LEN`] bytes each | 2 x (11 + 256 x 262) = 134,166 |
/// | [`MAX_XATTR_PAIRS`] xattrs, names of [`MAX_XATTR_NAME_LEN`], values inline up to [`MAX_FULL_DATUM`] | 10 + 256 x (10 + 256 + 32) = 76,298 |
///
/// About 215,000 bytes. [`MAX_XATTR_TOTAL_BYTES`] does not sit in the
/// entry: a value above [`MAX_FULL_DATUM`] rides out of band behind a
/// 16-byte digest. A symlink adds a target of at most 4,100 bytes but
/// carries no ACL. 512 KiB leaves more than twice the maximum, and
/// `b1_streaming_largest_legal_entry_fits_the_ceiling` builds that
/// entry and pins it under the ceiling.
///
/// Every field is bounded by its own check (the path and the symlink
/// target by [`MAXPATHLEN`]), so neither a legal entry nor a malformed one
/// the codec can recognise ever reaches this ceiling. It is the last line:
/// what keeps a codec defect, or a field added later without its own
/// bound, from turning into unbounded buffering. The default of
/// [`FileListStreamDecoder`]; a caller can lower it with
/// [`FileListStreamDecoder::with_max_entry_bytes`].
pub const MAX_FILE_LIST_ENTRY_BYTES: usize = 512 * 1024;

/// True when `err` only means "the entry is not complete yet". A
/// structurally impossible value is never in this set, so it fails at
/// once instead of waiting for bytes that cannot fix it.
pub(crate) fn is_incomplete_entry(err: &RealWireError) -> bool {
    match err {
        RealWireError::TruncatedBuffer { .. } => true,
        RealWireError::InvalidNameLen {
            declared,
            available,
        } => available < declared,
        _ => false,
    }
}

/// The fewest bytes the entry at the start of the buffer can take, read
/// from an attempt on `buffered` bytes that stopped short with `err`. Every
/// truncation names the bytes a field still needs (`needed`, or the
/// declared length of a name) counted from where its own `available` bytes
/// start, and those reach the end of the buffer, so the field ends at
/// `buffered - available + needed`. The entry cannot end before that field,
/// so a new attempt with fewer bytes would stop at the same place. The
/// result is always more than `buffered`.
pub(crate) fn incomplete_entry_needs(err: &RealWireError, buffered: usize) -> usize {
    let bound = match err {
        RealWireError::TruncatedBuffer {
            needed, available, ..
        } => buffered.saturating_sub(*available) + needed,
        RealWireError::InvalidNameLen {
            declared,
            available,
        } => buffered.saturating_sub(*available) + declared,
        _ => 0,
    };
    bound.max(buffered + 1)
}

/// Longest varint [`decode_varint`] accepts: a marker byte and four more.
const MAX_VARINT_BYTES: usize = 1 + 4;

/// Longest end-of-list marker the decoder accepts: the flags, then the I/O
/// error as a varint. Varint flags are a varint zero, which `read_varint`
/// accepts in any width up to five bytes (`80 00` is zero as well as
/// `00`); classic flags are the two-byte short
/// `XMIT_EXTENDED_FLAGS | XMIT_IO_ERROR_ENDLIST`.
fn max_file_list_terminator_bytes(options: &FileListDecodeOptions) -> usize {
    let flags = if options.xfer_flags_as_varint {
        MAX_VARINT_BYTES
    } else {
        2
    };
    flags + MAX_VARINT_BYTES
}

/// Whether `buf`, an incomplete start of the next item, can still be an
/// end-of-list marker, by the same rules the decoder ends a list with.
/// With varint flags that is any prefix of a varint zero: `00`, or a marker
/// byte whose value bits are zero followed by zero bytes, then the I/O
/// error. A classic marker without an I/O error is the single byte `00`,
/// never incomplete; with one it starts `04 10`.
fn may_be_file_list_terminator(buf: &[u8], options: &FileListDecodeOptions) -> bool {
    if buf.len() > max_file_list_terminator_bytes(options) {
        return false;
    }
    if options.xfer_flags_as_varint {
        let Some(&first) = buf.first() else {
            return true;
        };
        let extra = INT_BYTE_EXTRA[(first / 4) as usize] as usize;
        if extra > 4 {
            return false;
        }
        // The first byte's value bits below its marker run; with four
        // extra bytes `decode_varint` drops them, so any value passes.
        let value_bits = match extra {
            0 => first,
            4 => 0,
            _ => first & ((1u8 << (8 - extra)) - 1),
        };
        return value_bits == 0 && buf.iter().skip(1).take(extra).all(|&b| b == 0);
    }
    let marker = (XMIT_EXTENDED_FLAGS | XMIT_IO_ERROR_ENDLIST).to_le_bytes();
    buf.iter().take(2).zip(marker.iter()).all(|(a, b)| a == b)
}

/// Decode one file list entry by entry from bytes that arrive in chunks
/// of any size (for example `MSG_DATA` payloads, whose boundaries are
/// arbitrary, as the `p8-dl` capture shows).
///
/// Memory is bounded by one incomplete entry, at most
/// [`MAX_FILE_LIST_ENTRY_BYTES`] (or the caller's
/// [`FileListStreamDecoder::with_max_entry_bytes`]), plus the chunk being
/// fed, provided the caller drains [`FileListStreamDecoder::next_outcome`]
/// until it returns `Ok(None)` before each feed: `feed` checks no limit and
/// keeps every byte it is given until an entry consumes it, so complete
/// entries fed together are all held until they are polled. The number of
/// entries is bounded by the caller's `max_entries`. Decoded entries are handed out
/// one at a time and never kept.
///
/// Work is linear in the bytes fed, however small the chunks. An attempt
/// on an incomplete entry records the bytes it needs at least and the
/// next attempt waits for them, and what the attempt decoded is kept: the
/// head of the entry once complete, and every ACL named entry and xattr
/// record (see [`EntryProgress`]). The next attempt parses only from the
/// record that stopped.
///
/// The decoder covers one list, up to and including its end-of-list
/// marker. [`FileListStreamDecoder::into_parts`] then returns the codec
/// state, which the next segment of the same session direction must
/// continue from, and the bytes fed past the marker.
#[derive(Debug)]
pub struct FileListStreamDecoder {
    options: FileListDecodeOptions,
    state: FileListCodecState,
    pending: Vec<u8>,
    start: usize,
    max_entries: usize,
    max_entry_bytes: usize,
    entries: usize,
    finished: bool,
    /// Buffered bytes the next attempt needs, from the last attempt that
    /// stopped short (see [`incomplete_entry_needs`]); 0 when none did.
    resume_at: usize,
    /// What earlier attempts decoded of the incomplete entry.
    progress: EntryProgress,
    #[cfg(test)]
    attempts: usize,
}

impl FileListStreamDecoder {
    /// Start a list from `state`: [`FileListCodecState::new`] for the
    /// first list of a session direction, the state returned by the
    /// previous list's [`FileListStreamDecoder::into_parts`] otherwise.
    pub fn new(
        options: FileListDecodeOptions,
        state: FileListCodecState,
        max_entries: usize,
    ) -> Self {
        Self {
            options,
            state,
            pending: Vec::new(),
            start: 0,
            max_entries,
            max_entry_bytes: MAX_FILE_LIST_ENTRY_BYTES,
            entries: 0,
            finished: false,
            resume_at: 0,
            progress: EntryProgress::default(),
            #[cfg(test)]
            attempts: 0,
        }
    }

    /// Replace the per-entry ceiling ([`MAX_FILE_LIST_ENTRY_BYTES`] by
    /// default), for a caller that wants a tighter memory bound.
    pub fn with_max_entry_bytes(mut self, max_entry_bytes: usize) -> Self {
        self.max_entry_bytes = max_entry_bytes;
        self
    }

    /// Append the next chunk of the application stream. The chunk is kept
    /// until decoded, so drain [`Self::next_outcome`] until it returns
    /// `Ok(None)` before feeding more to keep the memory bound in the type
    /// docs.
    pub fn feed(&mut self, chunk: &[u8]) {
        if self.start > 0 {
            self.pending.drain(..self.start);
            self.start = 0;
        }
        self.pending.extend_from_slice(chunk);
    }

    /// Bytes fed and not yet consumed by a decoded entry.
    pub fn buffered(&self) -> usize {
        self.pending.len() - self.start
    }

    /// Length of the bytes held, consumed ones not yet compacted included,
    /// as opposed to [`Self::buffered`]. It is the buffer's length, not its
    /// allocated capacity: after a growth the allocation can be up to twice
    /// as large, so a bound on this value pins that consumed bytes are
    /// released, not the size of the allocation.
    #[cfg(test)]
    pub(crate) fn retained(&self) -> usize {
        self.pending.len()
    }

    /// Decode attempts made so far, the ones that stopped short included.
    #[cfg(test)]
    pub(crate) fn decode_attempts(&self) -> usize {
        self.attempts
    }

    /// Refuse an incomplete start that has outgrown the per-entry ceiling.
    /// A possible end-of-list marker is measured against the longest marker
    /// instead, so a marker split across chunks is accepted exactly as a
    /// whole one is, whatever ceiling the caller set.
    fn check_incomplete_ceiling(&self) -> Result<(), RealWireError> {
        self.check_incomplete_needs(self.buffered())
    }

    /// Refuse an incomplete start that needs at least `needs` bytes when
    /// that is past the ceiling [`Self::check_incomplete_ceiling`] applies:
    /// the entry cannot fit, so waiting for more bytes would only delay
    /// the same refusal.
    fn check_incomplete_needs(&self, needs: usize) -> Result<(), RealWireError> {
        let ceiling = if may_be_file_list_terminator(&self.pending[self.start..], &self.options) {
            self.max_entry_bytes
                .max(max_file_list_terminator_bytes(&self.options))
        } else {
            self.max_entry_bytes
        };
        if needs > ceiling {
            return Err(RealWireError::FileListEntryTooLarge {
                limit: self.max_entry_bytes,
                buffered: self.buffered(),
            });
        }
        Ok(())
    }

    /// Entries decoded so far, the end-of-list marker excluded.
    pub fn entries_decoded(&self) -> usize {
        self.entries
    }

    /// True once the end-of-list marker has been decoded.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Decode the next entry or the end-of-list marker. `Ok(None)` means
    /// the buffered bytes do not hold a complete one yet (feed more), or
    /// that the list is already finished ([`Self::is_finished`]).
    pub fn next_outcome(&mut self) -> Result<Option<FileListDecodeOutcome>, RealWireError> {
        if self.finished {
            return Ok(None);
        }
        // The last attempt showed how many bytes the entry needs at least:
        // with fewer, a new attempt would stop at the same field. Waiting
        // for them keeps a stream fed in small chunks from attempting the
        // same entry again for every chunk.
        if self.buffered() < self.resume_at {
            self.check_incomplete_ceiling()?;
            return Ok(None);
        }
        #[cfg(test)]
        {
            self.attempts += 1;
        }
        let buf = &self.pending[self.start..];
        // The state moves on only once both limits pass: an entry refused by
        // a limit leaves the cursor, the count and the inherited state where
        // they were, so `into_parts` still returns its bytes. Both limits
        // hold however the sender split the stream: a complete entry is
        // measured by what it consumed, as an incomplete one is by what is
        // buffered.
        match self.progress.resume(buf, &self.options, &self.state) {
            Ok((outcome, consumed)) => {
                match &outcome {
                    FileListDecodeOutcome::EndOfList { .. } => self.finished = true,
                    FileListDecodeOutcome::Entry(entry) => {
                        if consumed > self.max_entry_bytes {
                            return Err(RealWireError::FileListEntryTooLarge {
                                limit: self.max_entry_bytes,
                                buffered: consumed,
                            });
                        }
                        if self.entries >= self.max_entries {
                            return Err(RealWireError::FileListTooManyEntries {
                                limit: self.max_entries,
                            });
                        }
                        self.entries += 1;
                        self.state.advance(entry, &self.options);
                    }
                }
                self.start += consumed;
                self.resume_at = 0;
                Ok(Some(outcome))
            }
            Err(err) if is_incomplete_entry(&err) => {
                let needs = incomplete_entry_needs(&err, self.buffered());
                self.check_incomplete_needs(needs)?;
                self.resume_at = needs;
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// The codec state after the last decoded entry, and the bytes fed
    /// past the end-of-list marker (or not yet decoded, if the list is
    /// unfinished).
    pub fn into_parts(mut self) -> (FileListCodecState, Vec<u8>) {
        self.pending.drain(..self.start);
        (self.state, self.pending)
    }
}

// ---------------------------------------------------------------------------
// Sinergia 8e: file-index (ndx), item flags, and signature block decoder.
//
// After the file-list terminator, rsync's generator and sender interleave
// a per-file header (`write_ndx` + `write_shortint(iflags)`) with a
// `write_sum_head` (four int32 LE fields) and `count` pairs of
// (rolling checksum u32 LE, truncated strong checksum `s2length` bytes).
// Phase transitions are signalled via `NDX_DONE` single-byte markers, and
// the sender announces the end of the file-list phase with `NDX_FLIST_EOF`.
//
// Wire shape validated byte-for-byte against the frozen oracle's
// `upload_server_to_client` stream:
//   [write_ndx(1)] 02
//   [write_shortint(ITEM_TRANSFER|ITEM_REPORT_CHANGE)] 02 80
//   [write_sum_head(count=375, blen=700, s2len=2, rem=344)] 77 01 00 00
//                                                            bc 02 00 00
//                                                            02 00 00 00
//                                                            58 01 00 00
//   [375 * (rolling u32 LE, strong 2B)] 2250 bytes
//   [5 * write_ndx(NDX_DONE)] 00 00 00 00 00
// Total 2274 bytes, exactly what `reassemble_msg_data` delivers.
// ---------------------------------------------------------------------------

/// Sentinel ndx values from `rsync.h`. Negative-on-wire values that the
/// sender / generator use to signal phase transitions and end-of-stream.
pub const NDX_DONE: i32 = -1;
pub const NDX_FLIST_EOF: i32 = -2;
pub const NDX_DEL_STATS: i32 = -3;
pub const NDX_FLIST_OFFSET: i32 = -101;

/// Rsync `sum_head` validation bounds from `io.c::read_sum_head` +
/// `rsync.h` constants. Matching exactly keeps overflow errors
/// surface-compatible with the reference implementation.
pub const SUM_HEAD_MAX_BLOCK_LEN_PROTO30PLUS: i32 = 131_072;
pub const SUM_HEAD_MAX_DIGEST_LEN: i32 = 20;

/// State carried between successive `decode_ndx` calls on the **same**
/// direction. The rsync ndx stream is diff-encoded against two rolling
/// baselines (positive and negative indices): a fresh state starts at
/// `(prev_positive = -1, prev_negative = 1)` per `io.c::read_ndx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NdxState {
    prev_positive: i32,
    prev_negative: i32,
}

impl NdxState {
    /// Fresh baselines matching rsync's static initialisers.
    pub fn new() -> Self {
        Self {
            prev_positive: -1,
            prev_negative: 1,
        }
    }

    /// Current positive baseline. Exposed for white-box testing; a
    /// production driver never needs to peek at it.
    pub fn prev_positive(&self) -> i32 {
        self.prev_positive
    }

    /// Current negative baseline (stored as a positive magnitude, as
    /// rsync does internally).
    pub fn prev_negative(&self) -> i32 {
        self.prev_negative
    }
}

impl Default for NdxState {
    fn default() -> Self {
        Self::new()
    }
}

/// Decoded `sum_head`: four int32 LE values, validated against
/// `read_sum_head`'s bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SumHead {
    /// Number of signature blocks that follow.
    pub count: i32,
    /// Block length used for rolling checksum windowing.
    pub block_length: i32,
    /// Bytes of strong checksum transmitted per block. Often
    /// truncated below the native digest length to save bandwidth.
    pub checksum_length: i32,
    /// Size of the final partial block (0..block_length).
    pub remainder_length: i32,
}

/// Decoded signature block: 4-byte LE rolling checksum + `strong_len`
/// bytes of strong checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumBlock {
    pub rolling: u32,
    pub strong: Vec<u8>,
}

/// Decode one ndx value and update the caller's baselines. Returns the
/// consumed byte count. Matches `io.c::read_ndx` for protocol >= 30:
/// single byte (diff 1..=253), three-byte form (`0xFE + u16 BE diff`),
/// five-byte form (`0xFE + 4-byte absolute int32 with high bit set`),
/// negative prefix `0xFF` followed by one of the above on the negative
/// baseline, or single-byte 0 meaning `NDX_DONE`.
pub fn decode_ndx(buf: &[u8], state: &mut NdxState) -> Result<(i32, usize), RealWireError> {
    if buf.is_empty() {
        return Err(RealWireError::NdxTruncated { form: "prefix" });
    }

    let first = buf[0];

    // Special single-byte case: 0 = NDX_DONE. `read_ndx` returns this
    // directly without touching either baseline.
    if first == 0 {
        return Ok((NDX_DONE, 1));
    }

    // A 0xFF prefix says "the remainder is a diff against the
    // **negative** baseline". Consume the prefix byte and then continue
    // with the standard 1/3/5-byte form on the second byte.
    let (payload, negate, consumed_prefix) = if first == 0xFF {
        if buf.len() < 2 {
            return Err(RealWireError::NdxTruncated {
                form: "negative_prefix",
            });
        }
        (&buf[1..], true, 1usize)
    } else {
        (buf, false, 0usize)
    };

    let (raw, consumed_body) = decode_ndx_body(payload, negate, state)?;
    Ok((raw, consumed_prefix + consumed_body))
}

fn decode_ndx_body(
    buf: &[u8],
    negate: bool,
    state: &mut NdxState,
) -> Result<(i32, usize), RealWireError> {
    if buf.is_empty() {
        return Err(RealWireError::NdxTruncated {
            form: "body_first_byte",
        });
    }
    let first = buf[0];

    // Helper: look up which baseline to update and finalise the value.
    fn finalize(state: &mut NdxState, negate: bool, num: i32) -> i32 {
        if negate {
            state.prev_negative = num;
            -num
        } else {
            state.prev_positive = num;
            num
        }
    }

    if first == 0xFE {
        // Either 3-byte (0xFE + hi8 + lo8 diff) or 5-byte (0xFE +
        // (abs >> 24) | 0x80) + abs LE lower 24 bits). The
        // discriminator is the high bit of the second byte.
        if buf.len() < 3 {
            return Err(RealWireError::NdxTruncated { form: "fe_prefix" });
        }
        let second = buf[1];
        if (second & 0x80) != 0 {
            // 5-byte form: b[1] carries abs >> 24 with 0x80 bit,
            // b[2]=abs low byte, b[3]=abs mid byte, b[4]=abs high byte.
            if buf.len() < 5 {
                return Err(RealWireError::NdxTruncated { form: "fe_5byte" });
            }
            let top = u32::from(second & 0x7F);
            let lo = u32::from(buf[2]);
            let mid = u32::from(buf[3]);
            let hi = u32::from(buf[4]);
            // Reassemble: `lo` + `mid << 8` + `hi << 16` + `top << 24`.
            let abs = lo | (mid << 8) | (hi << 16) | (top << 24);
            let num = abs as i32;
            Ok((finalize(state, negate, num), 5))
        } else {
            // 3-byte form: diff = (b[1] << 8) | b[2], applied on top of
            // the selected baseline. No sign-extension.
            let hi = u32::from(second);
            let lo = u32::from(buf[2]);
            let diff = (hi << 8) | lo;
            let baseline = if negate {
                state.prev_negative
            } else {
                state.prev_positive
            };
            let num = baseline.wrapping_add(diff as i32);
            Ok((finalize(state, negate, num), 3))
        }
    } else {
        // Single-byte diff (1..=253). `first` is always interpreted as
        // unsigned here, added on top of the selected baseline.
        let diff = u32::from(first);
        let baseline = if negate {
            state.prev_negative
        } else {
            state.prev_positive
        };
        let num = baseline.wrapping_add(diff as i32);
        Ok((finalize(state, negate, num), 1))
    }
}

/// Encode an ndx value against the caller's rolling state. Mirrors
/// `io.c::write_ndx`. Used by the production driver
/// (`delta_transport_impl`) to frame outgoing ndx values and by the
/// test lane for round-trip assertions.
pub fn encode_ndx(ndx: i32, state: &mut NdxState) -> Vec<u8> {
    // NDX_DONE is always a single zero byte, no baseline mutation.
    if ndx == NDX_DONE {
        return vec![0];
    }
    let mut out: Vec<u8> = Vec::with_capacity(6);
    let (abs, diff, is_negative) = if ndx >= 0 {
        let diff = ndx.wrapping_sub(state.prev_positive);
        state.prev_positive = ndx;
        (ndx, diff, false)
    } else {
        out.push(0xFF);
        let abs = -ndx;
        let diff = abs.wrapping_sub(state.prev_negative);
        state.prev_negative = abs;
        (abs, diff, true)
    };
    let _ = is_negative; // handled by the 0xFF prefix above

    if diff > 0 && diff < 0xFE {
        out.push(diff as u8);
    } else if !(0..=0x7FFF).contains(&diff) {
        // 5-byte form with the 32-bit absolute ndx, high bit set on top.
        out.push(0xFE);
        let abs_u = abs as u32;
        out.push(((abs_u >> 24) as u8) | 0x80);
        out.push((abs_u & 0xFF) as u8);
        out.push(((abs_u >> 8) & 0xFF) as u8);
        out.push(((abs_u >> 16) & 0xFF) as u8);
    } else {
        // 3-byte form: 0xFE + hi8 + lo8 of the diff.
        out.push(0xFE);
        out.push(((diff >> 8) & 0xFF) as u8);
        out.push((diff & 0xFF) as u8);
    }
    out
}

/// Decode a `write_shortint(iflags)`: 2 bytes little-endian u16.
pub fn decode_item_flags(buf: &[u8]) -> Result<(u16, usize), RealWireError> {
    if buf.len() < 2 {
        return Err(RealWireError::TruncatedBuffer {
            at: "item_flags",
            needed: 2,
            available: buf.len(),
        });
    }
    let lo = u16::from(buf[0]);
    let hi = u16::from(buf[1]);
    Ok(((hi << 8) | lo, 2))
}

/// Encode iflags as 2-byte LE u16. Mirrors `write_shortint`.
pub fn encode_item_flags(flags: u16) -> [u8; 2] {
    flags.to_le_bytes()
}

/// Decode a `write_sum_head`: four int32 LE fields with bounds
/// validation matching `io.c::read_sum_head` (count >= 0, 0 <= blength
/// <= MAX_BLOCK_SIZE, 0 <= s2length <= MAX_DIGEST_LEN, 0 <= remainder
/// <= blength).
pub fn decode_sum_head(buf: &[u8]) -> Result<(SumHead, usize), RealWireError> {
    if buf.len() < 16 {
        return Err(RealWireError::TruncatedBuffer {
            at: "sum_head",
            needed: 16,
            available: buf.len(),
        });
    }
    let count = i32::from_le_bytes(buf[0..4].try_into().unwrap());
    let block_length = i32::from_le_bytes(buf[4..8].try_into().unwrap());
    let checksum_length = i32::from_le_bytes(buf[8..12].try_into().unwrap());
    let remainder_length = i32::from_le_bytes(buf[12..16].try_into().unwrap());

    if count < 0 {
        return Err(RealWireError::SumHeadFieldOutOfRange {
            field: "count",
            value: count,
            max: i32::MAX,
        });
    }
    if !(0..=SUM_HEAD_MAX_BLOCK_LEN_PROTO30PLUS).contains(&block_length) {
        return Err(RealWireError::SumHeadFieldOutOfRange {
            field: "block_length",
            value: block_length,
            max: SUM_HEAD_MAX_BLOCK_LEN_PROTO30PLUS,
        });
    }
    if !(0..=SUM_HEAD_MAX_DIGEST_LEN).contains(&checksum_length) {
        return Err(RealWireError::SumHeadFieldOutOfRange {
            field: "checksum_length",
            value: checksum_length,
            max: SUM_HEAD_MAX_DIGEST_LEN,
        });
    }
    if !(0..=block_length).contains(&remainder_length) {
        return Err(RealWireError::SumHeadFieldOutOfRange {
            field: "remainder_length",
            value: remainder_length,
            max: block_length,
        });
    }

    Ok((
        SumHead {
            count,
            block_length,
            checksum_length,
            remainder_length,
        },
        16,
    ))
}

/// Encode a SumHead as 4×int32 LE. For unit-test round-trip only.
pub fn encode_sum_head(head: &SumHead) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&head.count.to_le_bytes());
    out[4..8].copy_from_slice(&head.block_length.to_le_bytes());
    out[8..12].copy_from_slice(&head.checksum_length.to_le_bytes());
    out[12..16].copy_from_slice(&head.remainder_length.to_le_bytes());
    out
}

/// Decode a single signature block: u32 LE rolling checksum followed by
/// exactly `strong_len` bytes of strong checksum. Caller passes
/// `strong_len` from a previously-decoded `SumHead.checksum_length`.
pub fn decode_sum_block(buf: &[u8], strong_len: usize) -> Result<(SumBlock, usize), RealWireError> {
    let needed = 4usize
        .checked_add(strong_len)
        .ok_or(RealWireError::SumHeadFieldOutOfRange {
            field: "checksum_length",
            value: strong_len as i32,
            max: SUM_HEAD_MAX_DIGEST_LEN,
        })?;
    if buf.len() < needed {
        return Err(RealWireError::TruncatedBuffer {
            at: "sum_block",
            needed,
            available: buf.len(),
        });
    }
    let rolling = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    let strong = buf[4..4 + strong_len].to_vec();
    Ok((SumBlock { rolling, strong }, needed))
}

/// Encode a single signature block (Sinergia 8i-encode). Inverse of
/// `decode_sum_block`. The strong-checksum slice MUST already be the
/// per-`SumHead.checksum_length` length the receiver agreed to -
/// truncation is a caller responsibility (see `checksum.c::sum_init`
/// in rsync 3.2.7).
pub fn encode_sum_block(block: &SumBlock) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + block.strong.len());
    out.extend_from_slice(&block.rolling.to_le_bytes());
    out.extend_from_slice(&block.strong);
    out
}

/// Encode a file-level strong checksum (Sinergia 8i-encode). It is the
/// raw `checksum_length` bytes appended after `END_FLAG` by
/// `match.c::match_sums`. No length prefix; the receiver knows the
/// negotiated length up front. This helper is a no-op transformation
/// retained for symmetry + intent clarity at call sites.
pub fn encode_file_checksum(bytes: &[u8]) -> Vec<u8> {
    bytes.to_vec()
}

// =============================================================================
// Sezione 7: delta instruction stream (match_sums → send_*_token output)
// =============================================================================
//
// Rsync 3.2.7 emits the delta stream through one of three sibling functions:
//   - `token.c::simple_send_token`     (no compression negotiated)
//   - `token.c::send_deflated_token`   (zlib, CPRES_ZLIB/CPRES_ZLIBX)
//   - `token.c::send_zstd_token`       (zstd, CPRES_ZSTD: proto 31+ when
//                                       negotiation elects it)
//
// The **uncompressed** path uses a simple 4-byte-integer framing: every
// record is a single `write_int` and the data follows raw. The **compressed**
// paths (zlib + zstd) share an IDENTICAL **outer** byte framing, documented
// in `token.c` lines 321-327 as the `END_FLAG / TOKEN_* / DEFLATED_DATA /
// TOKENRUN_* / TOKEN_REL / TOKENRUN_REL` tag set. What changes between the
// two compressed variants is the payload stream inside DEFLATED_DATA records:
// zlibx carries raw-deflate segments with a stripped Z_SYNC_FLUSH tail,
// while zstd carries pieces of one streaming zstd frame. The outer tag
// parsing is bit-identical. This was measured in both directions against
// the dedicated rsync 3.1.3 D31 byte oracle on 2026-07-28.
//
// The decoder below deals with the **compressed outer framing** only -
// appropriate for the Strada C frozen oracle (proto 31 + zstd negotiated via
// `CF_VARINT_FLIST_FLAGS + negotiate_the_strings`). The payload inside each
// `Literal` is returned as opaque `compressed_payload: Vec<u8>`; real zstd
// decoding is performed downstream in the driver (`delta_transport_impl`)
// where the decompressor owns window state across frames. The
// `simple_send_token` (uncompressed) shape is intentionally not implemented
// here: it is unreachable via the frozen oracle and would require a
// separate capture lane before we can wire it.
//
// After the tag stream a single `END_FLAG=0x00` marks end-of-tokens for the
// current file. Immediately after the END_FLAG the sender writes the
// `xfer_sum_len`-byte file-level strong checksum RAW, with no length prefix
// (`match.c::match_sums` line 423). The length is negotiated upfront (see
// `checksum.c::csum_len_for_type`) and defaults to 16 for MD5 / xxh128 /
// xxh3 derivatives: in the frozen oracle profile the negotiated algo is
// xxh128 (host + server both xxh3-linked), so `checksum_length = 16`.
//
// Wire tags (matches `token.c:321-327`):
//   END_FLAG       0x00            end-of-tokens for this file
//   TOKEN_LONG     0x20            absolute 32-bit token_index (int32 LE follows)
//   TOKENRUN_LONG  0x21            absolute token_index + 16-bit extra-run count
//   DEFLATED_DATA  0x40 | hi6(len) compressed literal: (len=(hi6<<8)|lo8), lo8 byte follows, then `len` raw bytes
//                                  valid len range: 1..=16383
//   TOKEN_REL      0x80 | rel6     relative offset in [0,63] from last token_index, single-block match
//   TOKENRUN_REL   0xC0 | rel6     relative offset + 16-bit extra-run count little-endian
//
// State carried across successive records on the SAME file is the
// last token index (`last_run_end` in rsync's sender, `rx_token` in
// its receiver): used to resolve relative tokens. A fresh
// `DeltaStreamState` starts at 0.

/// Outer token framing tags from `token.c:321-327`. Copied as runtime
/// constants for use in pattern matching and error messages.
pub const TOKEN_END_FLAG: u8 = 0x00;
pub const TOKEN_LONG: u8 = 0x20;
pub const TOKENRUN_LONG: u8 = 0x21;
pub const TOKEN_DEFLATED_DATA: u8 = 0x40;
pub const TOKEN_REL: u8 = 0x80;
pub const TOKENRUN_REL: u8 = 0xC0;

/// Maximum literal payload size in a single DEFLATED_DATA record: 14 bits
/// spread as `hi6 << 8 | lo8`.
pub const MAX_DELTA_LITERAL_LEN: usize = 16_383;

/// Largest piece of a raw-grammar literal [`DeltaStreamDecoder`] hands
/// out at once: rsync's `CHUNK_SIZE` (`rsync.h:157`), the size
/// `simple_recv_token` reads its residue in.
pub(crate) const RAW_LITERAL_CHUNK: usize = 32 * 1024;

/// Most blocks one `TOKENRUN_*` record can carry: the first block plus a
/// 16-bit extra count of 65535. The stock sender closes a run exactly at
/// this size (`token >= run_start + 65536`, `token.c:384`), so a long
/// unchanged stretch produces records of the full 65536 blocks.
pub(crate) const MAX_COPY_RUN_BLOCKS: u32 = 65_536;

/// One decoded delta instruction. The compressed path's three distinct
/// encodings are normalised into two op variants here: `CopyRun` with
/// `run_length == 1` is equivalent to a single `Copy` and the caller gets
/// to decide whether to coalesce at their layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaOp {
    /// One or more consecutive matched blocks starting at
    /// `start_token_index`. `run_length >= 1`. One wire record carries
    /// at most 65536 blocks (a 16-bit extra count plus the first block),
    /// which is why the field is wider than `u16`; the encoder splits a
    /// longer run into several records.
    CopyRun {
        start_token_index: i32,
        run_length: u32,
    },
    /// An opaque compressed literal payload. The bytes are the raw
    /// contents of a streaming raw-deflate or zstd segment: the outer
    /// framing does NOT tell us which compressor produced them; the caller
    /// is expected to know from the negotiated algo.
    Literal { compressed_payload: Vec<u8> },
}

/// State carried between successive `decode_delta_op` calls on the **same**
/// file. Tracks the "last_run_end" baseline used to interpret relative
/// tokens (`TOKEN_REL` / `TOKENRUN_REL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeltaStreamState {
    /// The last token index emitted by the most recent decoded CopyRun.
    /// Starts at 0 per `token.c::send_deflated_token` / `recv_*_token`
    /// (`last_run_end = 0`, `rx_token = 0` after token init).
    last_run_end: i32,
}

impl DeltaStreamState {
    pub fn new() -> Self {
        Self { last_run_end: 0 }
    }

    /// Current last_run_end baseline. White-box access for tests.
    pub fn last_run_end(&self) -> i32 {
        self.last_run_end
    }
}

/// Outcome of a single `decode_delta_op` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaOpOutcome {
    /// A regular delta op (CopyRun or Literal).
    Op(DeltaOp),
    /// The `END_FLAG=0x00` sentinel: no more delta ops follow for this
    /// file. The caller should then read the file-level strong checksum
    /// via `decode_file_checksum`.
    EndFlag,
}

/// Full decoded report of one file's delta stream plus the trailing
/// file-level strong checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaStreamReport {
    pub ops: Vec<DeltaOp>,
    /// Raw bytes of the file-level strong checksum (xxh128 / MD5 / SHA1 /
    /// xxh3-derived: negotiated upfront, not tagged on the wire).
    pub file_checksum: Vec<u8>,
}

/// Decode one delta-stream record. Mutates `state.last_run_end` for
/// TOKEN_REL / TOKENRUN_REL / TOKEN_LONG / TOKENRUN_LONG variants.
/// Returns either an `Op` or the `EndFlag` sentinel plus the byte count
/// consumed. The END_FLAG case returns `1`: the caller should then call
/// `decode_file_checksum` against the following bytes.
pub fn decode_delta_op(
    buf: &[u8],
    state: &mut DeltaStreamState,
) -> Result<(DeltaOpOutcome, usize), RealWireError> {
    if buf.is_empty() {
        return Err(RealWireError::DeltaTokenTruncated {
            at: "tag",
            needed: 1,
            available: 0,
        });
    }
    let tag = buf[0];

    // END_FLAG: single byte, no state mutation.
    if tag == TOKEN_END_FLAG {
        return Ok((DeltaOpOutcome::EndFlag, 1));
    }

    // DEFLATED_DATA: tag = 0x40 | hi6(len); second byte = low 8 bits of len.
    // Total len = (hi6 << 8) | lo8, range 0..=16383.
    if (tag & 0xC0) == TOKEN_DEFLATED_DATA {
        if buf.len() < 2 {
            return Err(RealWireError::DeltaTokenTruncated {
                at: "deflated_len",
                needed: 2,
                available: buf.len(),
            });
        }
        let hi6 = usize::from(tag & 0x3F);
        let lo8 = usize::from(buf[1]);
        let len = (hi6 << 8) | lo8;
        // A zero-length record is legal. Stock rsync 3.2.7 writes it on a
        // zstd flush that has nothing to emit: `send_zstd_token` gates
        // the write on `flush == ZSTD_e_flush`, not on `pos > 0`
        // (`token.c:755-762`), and `recv_zstd_token` reads the empty
        // record and goes back to parsing (`token.c:814-822`, `:863`).
        // It decodes as an empty literal that consumes its two header
        // bytes.
        let payload_start = 2usize;
        let payload_end = payload_start + len;
        if buf.len() < payload_end {
            return Err(RealWireError::DeltaTokenTruncated {
                at: "deflated_payload",
                needed: len,
                available: buf.len() - payload_start,
            });
        }
        let payload = buf[payload_start..payload_end].to_vec();
        return Ok((
            DeltaOpOutcome::Op(DeltaOp::Literal {
                compressed_payload: payload,
            }),
            payload_end,
        ));
    }

    // TOKENRUN_REL: tag = 0xC0 | rel6; next 2 bytes = extra run count
    // LE u16. Rsync returns the first token immediately and then
    // returns `run_extra` more tokens from r_running, so the semantic
    // run length is `run_extra + 1`.
    // Relative forms must come BEFORE the TOKEN_REL test because 0xC0 also
    // has the 0x80 bit set.
    if (tag & 0xC0) == TOKENRUN_REL {
        if buf.len() < 3 {
            return Err(RealWireError::DeltaTokenTruncated {
                at: "tokenrun_rel",
                needed: 3,
                available: buf.len(),
            });
        }
        let rel = i32::from(tag & 0x3F);
        let run_extra = u16::from_le_bytes([buf[1], buf[2]]);
        let run_length = u32::from(run_extra) + 1;
        let start = state.last_run_end.wrapping_add(rel);
        state.last_run_end = start.wrapping_add(i32::from(run_extra));
        return Ok((
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: start,
                run_length,
            }),
            3,
        ));
    }

    // TOKEN_REL: tag = 0x80 | rel6, single block match, no payload.
    if (tag & 0xC0) == TOKEN_REL {
        let rel = i32::from(tag & 0x3F);
        let start = state.last_run_end.wrapping_add(rel);
        state.last_run_end = start;
        return Ok((
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: start,
                run_length: 1,
            }),
            1,
        ));
    }

    // TOKENRUN_LONG: 0x21 + int32 LE absolute token + u16 LE extra run.
    if tag == TOKENRUN_LONG {
        if buf.len() < 7 {
            return Err(RealWireError::DeltaTokenTruncated {
                at: "tokenrun_long",
                needed: 7,
                available: buf.len(),
            });
        }
        let start = i32::from_le_bytes(buf[1..5].try_into().unwrap());
        let run_extra = u16::from_le_bytes([buf[5], buf[6]]);
        let run_length = u32::from(run_extra) + 1;
        state.last_run_end = start.wrapping_add(i32::from(run_extra));
        return Ok((
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: start,
                run_length,
            }),
            7,
        ));
    }

    // TOKEN_LONG: 0x20 + int32 LE absolute token, single block.
    if tag == TOKEN_LONG {
        if buf.len() < 5 {
            return Err(RealWireError::DeltaTokenTruncated {
                at: "token_long",
                needed: 5,
                available: buf.len(),
            });
        }
        let start = i32::from_le_bytes(buf[1..5].try_into().unwrap());
        state.last_run_end = start;
        return Ok((
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: start,
                run_length: 1,
            }),
            5,
        ));
    }

    // Any other tag byte is unknown: rsync itself exits on unknown tags.
    // Malformed, not truncated: no amount of additional input can make
    // this record valid, so callers must fail instead of pulling frames.
    Err(RealWireError::DeltaTokenMalformed { at: "unknown_tag" })
}

/// Decode the file-level strong checksum that follows `END_FLAG`.
/// The length is not encoded on the wire: it comes from the earlier
/// algorithm negotiation (commonly 16 bytes for MD5 / xxh128, 20 for
/// SHA1). Returns the checksum bytes and the consumed byte count.
pub fn decode_file_checksum(buf: &[u8], len: usize) -> Result<(Vec<u8>, usize), RealWireError> {
    if buf.len() < len {
        return Err(RealWireError::DeltaTokenTruncated {
            at: "file_checksum",
            needed: len,
            available: buf.len(),
        });
    }
    Ok((buf[..len].to_vec(), len))
}

// ----------------------------------------------------------------------------
// Sinergia 8i-encode: delta op + delta stream writers.
//
// Mirror of `decode_delta_op` / `decode_delta_stream`. For each
// `CopyRun`, the encoder picks between the REL and LONG forms based
// on whether `start_token_index - state.last_run_end` fits in 0..=63
// (the 6-bit field of TOKEN_REL / TOKENRUN_REL). For `Literal`, the
// payload length (must be in 1..=MAX_DELTA_LITERAL_LEN) is split into
// `hi6 << 8 | lo8` and stored in the 2-byte header. State is mutated
// the same way the decoder does so a re-encode of a decoded ops vec
// produces an identical wire trail.
// ----------------------------------------------------------------------------

/// Encode a single delta op into its wire form. `state.last_run_end`
/// is updated for every `CopyRun` variant, mirroring the decoder.
///
/// Panics on a `Literal` whose payload is empty or larger than
/// `MAX_DELTA_LITERAL_LEN`, and on a `CopyRun` no token can name
/// ([`checked_copy_run`]): both are caller programming errors (rsync never
/// emits them; the decoder rejects them). The upload paths use the
/// fallible [`encode_delta_op_in`].
pub fn encode_delta_op(op: &DeltaOp, state: &mut DeltaStreamState) -> Vec<u8> {
    encode_delta_op_in(DeltaStreamGrammar::Compressed, op, state).unwrap_or_else(|error| match op {
        DeltaOp::Literal { compressed_payload } => panic!(
            "Literal payload length {} outside valid 1..={} range",
            compressed_payload.len(),
            MAX_DELTA_LITERAL_LEN
        ),
        DeltaOp::CopyRun {
            start_token_index,
            run_length,
        } => panic!(
            "CopyRun of {run_length} block(s) from {start_token_index} has no token: {error}"
        ),
    })
}

/// The blocks a [`DeltaOp::CopyRun`] names, as `(start, blocks)`, with a
/// zero `run_length` read as one block, as the encoders always have.
///
/// `Err` when no token can name them: a negative start (in the raw grammar
/// `-(start + 1)` would read as `END` or as a literal length, in the
/// compressed one as a block before the file) or a last block past
/// `i32::MAX`. The encoders check this before they allocate or write
/// anything.
pub(crate) fn checked_copy_run(
    start_token_index: i32,
    run_length: u32,
) -> Result<(i32, u32), RealWireError> {
    let blocks = run_length.max(1);
    let last = i64::from(start_token_index) + i64::from(blocks) - 1;
    if start_token_index < 0 || last > i64::from(i32::MAX) {
        return Err(RealWireError::DeltaTokenMalformed {
            at: "copy_run_range",
        });
    }
    Ok((start_token_index, blocks))
}

/// The most literal bytes one [`DeltaOp::Literal`] carries in `grammar`:
/// one `DEFLATED_DATA` record ([`MAX_DELTA_LITERAL_LEN`], the 14-bit
/// length `send_zstd_token` flushes at) in the compressed grammar, one
/// `simple_send_token` piece ([`RAW_LITERAL_CHUNK`], rsync's `CHUNK_SIZE`)
/// in the raw one.
pub(crate) fn max_literal_op_len(grammar: DeltaStreamGrammar) -> usize {
    match grammar {
        DeltaStreamGrammar::Compressed => MAX_DELTA_LITERAL_LEN,
        DeltaStreamGrammar::Raw => RAW_LITERAL_CHUNK,
    }
}

/// One `TOKEN_*` / `TOKENRUN_*` record of `blocks` (1..=
/// [`MAX_COPY_RUN_BLOCKS`]) consecutive blocks from `start`.
fn encode_copy_run_record(start: i32, blocks: u32, state: &mut DeltaStreamState) -> Vec<u8> {
    let rel = start.wrapping_sub(state.last_run_end);
    let use_rel = (0..=63).contains(&rel);
    let run_extra = (blocks - 1) as u16;
    state.last_run_end = start.wrapping_add(i32::from(run_extra));
    if use_rel && blocks == 1 {
        // TOKEN_REL: single byte 0x80 | rel6
        vec![TOKEN_REL | (rel as u8)]
    } else if use_rel {
        // TOKENRUN_REL: 0xC0 | rel6 + 2-byte extra-run LE
        let mut out = Vec::with_capacity(3);
        out.push(TOKENRUN_REL | (rel as u8));
        out.extend_from_slice(&run_extra.to_le_bytes());
        out
    } else if blocks == 1 {
        // TOKEN_LONG: 0x20 + 4-byte int32 LE
        let mut out = Vec::with_capacity(5);
        out.push(TOKEN_LONG);
        out.extend_from_slice(&start.to_le_bytes());
        out
    } else {
        // TOKENRUN_LONG: 0x21 + 4-byte int32 LE + 2-byte extra-run LE
        let mut out = Vec::with_capacity(7);
        out.push(TOKENRUN_LONG);
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&run_extra.to_le_bytes());
        out
    }
}

/// Encode a complete delta stream: every op via `encode_delta_op`,
/// then the `END_FLAG` sentinel, then the raw `file_checksum` bytes.
/// Symmetric to `decode_delta_stream`.
pub fn encode_delta_stream(report: &DeltaStreamReport) -> Vec<u8> {
    let mut state = DeltaStreamState::new();
    let mut out = Vec::with_capacity(report.ops.len() * 4 + 1 + report.file_checksum.len());
    for op in &report.ops {
        out.extend_from_slice(&encode_delta_op(op, &mut state));
    }
    out.push(TOKEN_END_FLAG);
    out.extend_from_slice(&report.file_checksum);
    out
}

/// Encode one delta op in `grammar`.
///
/// `Compressed` is the `TOKEN_*` / `DEFLATED_DATA` framing: a literal is
/// one record of 1..=[`MAX_DELTA_LITERAL_LEN`] bytes, a run goes out as
/// records of at most [`MAX_COPY_RUN_BLOCKS`] blocks, the way the stock
/// sender splits it. `Raw` is the uncompressed `simple_send_token` shape
/// (`token.c:305-320`) a stock receiver reads whenever no compressor was
/// negotiated: a literal goes out as int32 LE lengths of at most
/// [`RAW_LITERAL_CHUNK`] bytes, each followed by those bytes, and every
/// copied block as its own int32 `-(index + 1)`. An empty raw literal
/// writes nothing, as `simple_send_token` does for `n == 0`.
///
/// `Err` (and nothing written to `state`) for an op no record can carry:
/// a compressed literal outside 1..=[`MAX_DELTA_LITERAL_LEN`], or a run
/// [`checked_copy_run`] refuses.
pub(crate) fn encode_delta_op_in(
    grammar: DeltaStreamGrammar,
    op: &DeltaOp,
    state: &mut DeltaStreamState,
) -> Result<Vec<u8>, RealWireError> {
    match op {
        DeltaOp::Literal { compressed_payload } => match grammar {
            DeltaStreamGrammar::Compressed => {
                let len = compressed_payload.len();
                if !(1..=MAX_DELTA_LITERAL_LEN).contains(&len) {
                    return Err(RealWireError::DeltaTokenMalformed { at: "literal_len" });
                }
                let hi6 = ((len >> 8) & 0x3F) as u8;
                let lo8 = (len & 0xFF) as u8;
                let mut out = Vec::with_capacity(2 + len);
                out.push(TOKEN_DEFLATED_DATA | hi6);
                out.push(lo8);
                out.extend_from_slice(compressed_payload);
                Ok(out)
            }
            DeltaStreamGrammar::Raw => {
                let chunks = compressed_payload.len().div_ceil(RAW_LITERAL_CHUNK);
                let mut out = Vec::with_capacity(compressed_payload.len() + 4 * chunks);
                for chunk in compressed_payload.chunks(RAW_LITERAL_CHUNK) {
                    // A chunk is at most RAW_LITERAL_CHUNK bytes.
                    out.extend_from_slice(&(chunk.len() as i32).to_le_bytes());
                    out.extend_from_slice(chunk);
                }
                Ok(out)
            }
        },
        DeltaOp::CopyRun {
            start_token_index,
            run_length,
        } => {
            let (start, blocks) = checked_copy_run(*start_token_index, *run_length)?;
            match grammar {
                DeltaStreamGrammar::Compressed => {
                    let mut out = Vec::new();
                    let mut start = start;
                    let mut remaining = blocks;
                    loop {
                        let chunk = remaining.min(MAX_COPY_RUN_BLOCKS);
                        out.extend_from_slice(&encode_copy_run_record(start, chunk, state));
                        remaining -= chunk;
                        if remaining == 0 {
                            break;
                        }
                        // Below the checked last block, so no overflow.
                        start += chunk as i32;
                    }
                    Ok(out)
                }
                DeltaStreamGrammar::Raw => {
                    let mut out = Vec::with_capacity(4 * blocks as usize);
                    for offset in 0..blocks {
                        // `start + offset` is at most the checked last
                        // block, and `-index - 1` of an index up to
                        // `i32::MAX` is at least `i32::MIN`.
                        let index = start + offset as i32;
                        out.extend_from_slice(&(-index - 1).to_le_bytes());
                    }
                    Ok(out)
                }
            }
        }
    }
}

/// The record that ends a file's tokens in `grammar`: `END_FLAG` in the
/// compressed grammar, an int32 `0` in the raw one (`send_token(f, -1, ..)`
/// writes `-(-1 + 1)`).
pub(crate) fn delta_end_marker(grammar: DeltaStreamGrammar) -> &'static [u8] {
    match grammar {
        DeltaStreamGrammar::Compressed => &[TOKEN_END_FLAG],
        DeltaStreamGrammar::Raw => &[0, 0, 0, 0],
    }
}

/// [`encode_delta_stream`] in `grammar`: every op, the end marker, then
/// the raw `file_checksum` bytes. `Err` at the first op
/// [`encode_delta_op_in`] refuses.
pub(crate) fn encode_delta_stream_in(
    grammar: DeltaStreamGrammar,
    report: &DeltaStreamReport,
) -> Result<Vec<u8>, RealWireError> {
    let mut state = DeltaStreamState::new();
    let mut out = Vec::with_capacity(report.ops.len() * 4 + 4 + report.file_checksum.len());
    for op in &report.ops {
        out.extend_from_slice(&encode_delta_op_in(grammar, op, &mut state)?);
    }
    out.extend_from_slice(delta_end_marker(grammar));
    out.extend_from_slice(&report.file_checksum);
    Ok(out)
}

/// Which delta-token grammar a session's download stream uses.
///
/// `Compressed` is the `TOKEN_*` / `DEFLATED_DATA` tag framing emitted
/// whenever a literal compressor was negotiated (`send_zstd_token` /
/// `send_deflated_token` in `token.c`). `Raw` is the uncompressed
/// `simple_send_token` shape: int32 LE tokens where `0` ends the file
/// data, `> 0` is a literal of that many raw bytes and `< 0` a
/// single-block match `-(tag + 1)` (measured on the b0c0 no-`-z`
/// captures). Every path picks between them from the negotiated
/// compression, in both directions: `none` is `Raw`, every compressor
/// (supported or not) is `Compressed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeltaStreamGrammar {
    Compressed,
    Raw,
}

/// Incremental decoder for one file's delta stream, covering BOTH wire
/// grammars ([`DeltaStreamGrammar`]).
///
/// This is the cursor-based replacement for the quadratic
/// accumulate-then-reparse loop: bytes are fed once ([`Self::feed`]),
/// consumed bytes are compacted once per feed, and each
/// [`Self::next_op`] call decodes at most one record from the retained
/// tail. Peak buffered memory is bounded by one incomplete record
/// plus the current feed: a `DEFLATED_DATA` literal is at most
/// [`MAX_DELTA_LITERAL_LEN`] payload bytes plus header, and a raw
/// literal is handed out in pieces of at most [`RAW_LITERAL_CHUNK`]
/// bytes as they arrive, whatever length the peer declared, exactly
/// like rsync's `simple_recv_token` reads its residue
/// (`token.c:290-302`).
///
/// Error contract, per `next_op`:
/// - `Ok(Some(op))`: one decoded op.
/// - `Ok(None)`: the stream is finished (END marker AND the
///   `checksum_len`-byte trailer consumed); [`Self::is_finished`] is
///   true. Bytes fed past the trailer stay buffered for
///   [`Self::take_leftover`].
/// - `Err(DeltaTokenTruncated { .. })`: the buffered tail does not hold
///   a complete record yet; feed more bytes and call again. The
///   compressed grammar consumed nothing; the raw grammar may have
///   consumed a literal header whose payload has not arrived yet, and
///   that residue carries over to the next call, so retrying after a
///   feed is always correct.
/// - `Err(DeltaTokenMalformed { .. })` / `Err(DeltaTokenOutOfRange { .. })`
///   / decompression-shaped errors: structural failures that more input
///   cannot fix; the caller must abort the transfer.
///
/// The `Compressed` grammar reuses [`decode_delta_op`] per record, so
/// `TOKEN_REL`/`TOKENRUN_REL` resolution through
/// [`DeltaStreamState::last_run_end`] is identical to the one-shot
/// decoder. The `Raw` grammar keeps no cross-record state.
pub(crate) struct DeltaStreamDecoder {
    grammar: DeltaStreamGrammar,
    /// Bytes fed but not yet consumed. `start` is the decode cursor;
    /// `feed` compacts `..start` once per call so the retained prefix
    /// never grows past one feed's worth of unconsumed tail.
    pending: Vec<u8>,
    start: usize,
    /// Compressed grammar only: relative-token baseline.
    state: DeltaStreamState,
    /// Length of the whole-file checksum trailer that follows the END
    /// marker (negotiated upfront, never tagged on the wire).
    checksum_len: usize,
    /// `sum_head.count` range check for `CopyRun` ops on both
    /// grammars, `None` to skip (hand-assembled fixtures).
    sum_head_count: Option<i32>,
    /// Raw grammar only: payload bytes of the current literal record
    /// not handed out yet.
    raw_residue: usize,
    /// END marker seen; the decoder now expects `checksum_len` trailer
    /// bytes before reporting finished.
    end_seen: bool,
    /// END marker AND trailer consumed.
    finished: bool,
    /// Trailer bytes captured at END (empty until then).
    file_checksum: Vec<u8>,
}

impl DeltaStreamDecoder {
    /// Start decoding one file's delta stream. `checksum_len` is the
    /// negotiated whole-file checksum width; `sum_head_count` enables
    /// the `CopyRun` range check on the compressed grammar (`None`
    /// disables it, matching `decode_delta_stream`'s contract).
    pub(crate) fn new(
        grammar: DeltaStreamGrammar,
        checksum_len: usize,
        sum_head_count: Option<i32>,
    ) -> Self {
        Self {
            grammar,
            pending: Vec::new(),
            start: 0,
            state: DeltaStreamState::new(),
            checksum_len,
            sum_head_count,
            raw_residue: 0,
            end_seen: false,
            finished: false,
            file_checksum: Vec::new(),
        }
    }

    /// Append the next chunk of the token stream. Consumed bytes are
    /// dropped first, so `pending` holds at most one unconsumed tail
    /// plus `chunk`.
    pub(crate) fn feed(&mut self, chunk: &[u8]) {
        if self.start > 0 {
            self.pending.drain(..self.start);
            self.start = 0;
        }
        self.pending.extend_from_slice(chunk);
    }

    /// Bytes fed and not yet consumed (the incomplete record tail).
    #[cfg(test)]
    pub(crate) fn buffered(&self) -> usize {
        self.pending.len() - self.start
    }

    /// Bytes the decoder holds in memory, consumed or not. This is the
    /// figure the memory bound is about: it stays small only while
    /// `feed` keeps dropping the consumed prefix.
    #[cfg(test)]
    pub(crate) fn retained(&self) -> usize {
        self.pending.len()
    }

    /// True once the END marker and the whole-file checksum trailer
    /// have been consumed.
    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    /// The whole-file checksum trailer bytes, available once
    /// [`Self::is_finished`] is true.
    pub(crate) fn file_checksum(&self) -> &[u8] {
        &self.file_checksum
    }

    /// Bytes fed past the end of this file's delta stream (the next
    /// phase's markers sharing the last frame). Only meaningful after
    /// [`Self::is_finished`]; drains the decoder.
    pub(crate) fn take_leftover(&mut self) -> Vec<u8> {
        let out = self.pending[self.start..].to_vec();
        self.pending.clear();
        self.start = 0;
        out
    }

    /// Decode the next op, the END transition, or report that more
    /// input is needed. See the type-level docs for the error contract.
    pub(crate) fn next_op(&mut self) -> Result<Option<DeltaOp>, RealWireError> {
        if self.finished {
            return Ok(None);
        }
        if self.end_seen {
            return self.finish_checksum();
        }
        let buf = &self.pending[self.start..];
        match self.grammar {
            DeltaStreamGrammar::Compressed => {
                let (outcome, consumed) = decode_delta_op(buf, &mut self.state)?;
                self.start += consumed;
                match outcome {
                    DeltaOpOutcome::EndFlag => {
                        self.end_seen = true;
                        self.next_op()
                    }
                    DeltaOpOutcome::Op(op) => {
                        if let DeltaOp::CopyRun {
                            start_token_index,
                            run_length,
                        } = &op
                        {
                            self.check_copy_range(*start_token_index, *run_length)?;
                        }
                        Ok(Some(op))
                    }
                }
            }
            DeltaStreamGrammar::Raw => self.next_op_raw(),
        }
    }

    /// Reject a `CopyRun` that addresses blocks outside the receiver's
    /// own signature set (`sum_head.count`), on either grammar. Without
    /// a count (hand-assembled fixtures) every index is accepted.
    fn check_copy_range(
        &self,
        start_token_index: i32,
        run_length: u32,
    ) -> Result<(), RealWireError> {
        let Some(count) = self.sum_head_count else {
            return Ok(());
        };
        let end = i64::from(start_token_index) + i64::from(run_length);
        if start_token_index < 0 || end > i64::from(count) {
            return Err(RealWireError::DeltaTokenOutOfRange {
                token_index: start_token_index,
                block_count: count,
            });
        }
        Ok(())
    }

    /// Consume the `checksum_len`-byte trailer once the END marker has
    /// been seen. `Ok(None)` reports completion; a short tail is
    /// `DeltaTokenTruncated` so the caller feeds another frame.
    fn finish_checksum(&mut self) -> Result<Option<DeltaOp>, RealWireError> {
        let buf = &self.pending[self.start..];
        if buf.len() < self.checksum_len {
            return Err(RealWireError::DeltaTokenTruncated {
                at: "file_checksum",
                needed: self.checksum_len,
                available: buf.len(),
            });
        }
        self.file_checksum = buf[..self.checksum_len].to_vec();
        self.start += self.checksum_len;
        self.finished = true;
        Ok(None)
    }

    /// One raw-grammar record (`simple_send_token`): int32 LE tag,
    /// `0` = end of file data, `> 0` = literal of `tag` raw bytes,
    /// `< 0` = single-block match `-(tag + 1)`.
    ///
    /// A literal is never buffered whole: once its header is consumed
    /// the payload is handed out as `Literal` pieces of at most
    /// [`RAW_LITERAL_CHUNK`] bytes as they arrive, the way rsync's
    /// `simple_recv_token` reads its residue (`token.c:290-302`). The
    /// stock sender never writes more than `CHUNK_SIZE` per record
    /// (`token.c:308-314`), but the receiver must not trust a peer's
    /// declared length to size a buffer.
    fn next_op_raw(&mut self) -> Result<Option<DeltaOp>, RealWireError> {
        let buf = &self.pending[self.start..];
        if self.raw_residue > 0 {
            if buf.is_empty() {
                return Err(RealWireError::DeltaTokenTruncated {
                    at: "raw_literal",
                    needed: self.raw_residue.min(RAW_LITERAL_CHUNK),
                    available: 0,
                });
            }
            let take = buf.len().min(self.raw_residue).min(RAW_LITERAL_CHUNK);
            let payload = buf[..take].to_vec();
            self.start += take;
            self.raw_residue -= take;
            return Ok(Some(DeltaOp::Literal {
                compressed_payload: payload,
            }));
        }
        if buf.len() < 4 {
            return Err(RealWireError::DeltaTokenTruncated {
                at: "raw_token",
                needed: 4,
                available: buf.len(),
            });
        }
        let tag = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if tag == 0 {
            self.start += 4;
            self.end_seen = true;
            return self.next_op();
        }
        if tag > 0 {
            self.start += 4;
            self.raw_residue = tag as usize;
            return self.next_op_raw();
        }
        let start_token_index = -(tag + 1);
        self.check_copy_range(start_token_index, 1)?;
        self.start += 4;
        Ok(Some(DeltaOp::CopyRun {
            start_token_index,
            run_length: 1,
        }))
    }
}

/// One-shot decoder: iterate delta tokens until `END_FLAG`, then read the
/// trailing file checksum of length `checksum_len`. Validates COPY
/// targets against `sum_head.count` if provided; pass `None` to skip the
/// range check (useful when driving the decoder against hand-assembled
/// fixtures where no sum_head precedes the stream).
///
/// Thin wrapper over `DeltaStreamDecoder` kept for the existing
/// tests and callers that genuinely need the whole report at once;
/// production receive paths use the incremental decoder directly.
pub fn decode_delta_stream(
    buf: &[u8],
    checksum_len: usize,
    sum_head_count: Option<i32>,
) -> Result<(DeltaStreamReport, usize), RealWireError> {
    decode_delta_stream_in(
        DeltaStreamGrammar::Compressed,
        buf,
        checksum_len,
        sum_head_count,
    )
}

/// [`decode_delta_stream`] in `grammar`.
pub(crate) fn decode_delta_stream_in(
    grammar: DeltaStreamGrammar,
    buf: &[u8],
    checksum_len: usize,
    sum_head_count: Option<i32>,
) -> Result<(DeltaStreamReport, usize), RealWireError> {
    let mut decoder = DeltaStreamDecoder::new(grammar, checksum_len, sum_head_count);
    decoder.feed(buf);
    let mut ops: Vec<DeltaOp> = Vec::new();
    while let Some(op) = decoder.next_op()? {
        ops.push(op);
    }
    let leftover = decoder.take_leftover();
    let consumed = buf.len() - leftover.len();
    Ok((
        DeltaStreamReport {
            ops,
            file_checksum: decoder.file_checksum().to_vec(),
        },
        consumed,
    ))
}

/// Decompress every `DeltaOp::Literal.compressed_payload` of a session
/// in wire order and return the concatenated raw bytes.
///
/// Rsync's `send_zstd_token` (`token.c` lines 678-770 in rsync 3.2.7)
/// calls `ZSTD_compressStream2` with `ZSTD_e_continue` or
/// `ZSTD_e_flush` but NEVER `ZSTD_e_end`. Each `DEFLATED_DATA` record
/// is therefore a **flush block** inside a single streaming zstd
/// context shared across the whole session (per file, per direction).
/// The receiver (`recv_zstd_token`, token.c:780+) uses a matching
/// `zstd_dctx` preserved across calls.
///
/// Implication for this decoder: calling a single-frame API like
/// `zstd::stream::decode_all` on ONE literal fails with
/// "incomplete frame": the frame epilogue never ships. Callers MUST
/// feed the payloads in emission order through one streaming
/// decoder; this helper does that by concatenating the compressed
/// chunks and handing the result to `zstd::stream::Decoder`, which
/// processes back-to-back blocks transparently.
///
/// Available only when the `aerorsync` feature is enabled
/// (the `zstd` crate is an optional dependency gated behind it).
pub fn decompress_zstd_literal_stream(payloads: &[&[u8]]) -> Result<Vec<u8>, RealWireError> {
    // A session-wide zstd context mirrors `recv_zstd_token`'s
    // `zstd_dctx` (token.c:778+: a single static DCtx across all
    // DEFLATED_DATA records of the session). Feeding one payload at a
    // time through `decompress_stream` matches the receiver's own
    // ZSTD_decompressStream loop: and crucially does NOT require the
    // frame to be terminated, since the sender's encoder never emits
    // the frame epilogue (`send_zstd_token` uses ZSTD_e_continue or
    // ZSTD_e_flush, never ZSTD_e_end).
    let total: usize = payloads.iter().map(|p| p.len()).sum();
    if total == 0 {
        return Ok(Vec::new());
    }

    use zstd::zstd_safe::{DCtx, InBuffer, OutBuffer};

    let mut ctx = DCtx::create();
    let mut out: Vec<u8> = Vec::new();
    // Pre-allocate an output staging buffer sized to one zstd stream
    // block. Each call to `decompress_stream` writes up to this many
    // bytes; we copy the produced bytes into `out` after each call.
    let staging_capacity = DCtx::out_size().max(1 << 14);
    let mut staging: Vec<u8> = vec![0u8; staging_capacity];

    for payload in payloads {
        if payload.is_empty() {
            continue;
        }
        let mut input = InBuffer::around(payload);
        // Drain the decoder for this payload. A call that consumes the
        // last input byte can still leave decompressed bytes buffered
        // inside the DCtx when it saturated the staging buffer; an
        // input-only loop condition (`input.pos < payload.len()`)
        // exits one drain call too early and silently truncates the
        // tail by up to `staging_capacity` bytes per payload.
        loop {
            let mut output = OutBuffer::around(&mut staging[..]);
            ctx.decompress_stream(&mut output, &mut input)
                .map_err(|code| {
                    let reason = zstd::zstd_safe::get_error_name(code).to_string();
                    RealWireError::ZstdDecompressionFailed { reason }
                })?;
            let produced = output.pos();
            out.extend_from_slice(output.as_slice());
            // More input still to feed: keep going.
            if input.pos() < payload.len() {
                continue;
            }
            // Input exhausted: keep draining only while the decoder
            // keeps saturating the staging buffer (more buffered
            // output is ready). A non-full / empty produce means the
            // flushed block is fully decompressed.
            if produced < staging_capacity {
                break;
            }
        }
    }

    Ok(out)
}

/// Session-wide zstd decompressor for the download path. Stock rsync
/// (`token.c::send_zstd_token`) compresses the whole session's token
/// stream into ONE streaming zstd frame and emits it as successive
/// `DEFLATED_DATA` records (one per flushed chunk, not one per file), so
/// the `DCtx` must persist across files: a fresh context per file fails
/// on every chunk after the first with "Unknown frame descriptor"
/// (measured on the p9z-dl-inc capture: one zstd magic in the whole
/// sender stream).
pub(crate) struct ZstdSessionDecoder {
    ctx: zstd::zstd_safe::DCtx<'static>,
    /// Output buffer of [`Self::decompress_step`]: one step never
    /// yields more than this many plaintext bytes.
    staging: Vec<u8>,
}

impl std::fmt::Debug for ZstdSessionDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ZstdSessionDecoder(..)")
    }
}

impl ZstdSessionDecoder {
    pub(crate) fn new() -> Self {
        Self {
            ctx: zstd::zstd_safe::DCtx::create(),
            staging: vec![0u8; zstd::zstd_safe::DCtx::out_size().max(1 << 14)],
        }
    }

    /// One bounded decompression step for the fused receive loop:
    /// feed `input[*pos..]` to the session context once, advance `*pos`
    /// past what it consumed, and return the plaintext it produced (at
    /// most one staging buffer) plus whether another step on the same
    /// input may still yield bytes.
    ///
    /// Calling this until it reports `false` is the step-by-step form
    /// of the loop in [`Self::decompress_boundaries`], including its
    /// rule that a step which fills the staging buffer is followed by
    /// one more, so the last buffered block is never dropped. The
    /// zstd stream is indifferent to where the record boundaries fall,
    /// so stepping record by record yields the same bytes as
    /// decompressing the concatenated run.
    pub(crate) fn decompress_step(
        &mut self,
        input: &[u8],
        pos: &mut usize,
    ) -> Result<(&[u8], bool), RealWireError> {
        use zstd::zstd_safe::{InBuffer, OutBuffer};

        let capacity = self.staging.len();
        let mut in_buf = InBuffer::around(input);
        in_buf.set_pos(*pos);
        let mut out_buf = OutBuffer::around(&mut self.staging[..]);
        self.ctx
            .decompress_stream(&mut out_buf, &mut in_buf)
            .map_err(|code| RealWireError::ZstdDecompressionFailed {
                reason: zstd::zstd_safe::get_error_name(code).to_string(),
            })?;
        let produced = out_buf.pos();
        let before = *pos;
        *pos = in_buf.pos();
        if produced == 0 && *pos == before && *pos < input.len() {
            // No input taken and no output given: stepping again would
            // spin forever on the same bytes.
            return Err(RealWireError::ZstdDecompressionFailed {
                reason: format!("zstd stalled after {} of {} bytes", *pos, input.len()),
            });
        }
        let more = *pos < input.len() || produced == capacity;
        Ok((&self.staging[..produced], more))
    }

    /// Decompress a sequence of compressed literal payloads in wire order
    /// through the session context and return one `Vec<u8>` **per input
    /// payload** (preserving the boundaries between them), so the driver
    /// knows which decompressed bytes belong to which `DeltaOp::Literal`
    /// when interleaving them with `CopyRun` ops. Empty input payloads
    /// produce empty outputs (1:1 mapping for tidy indexing).
    pub(crate) fn decompress_boundaries(
        &mut self,
        payloads: &[&[u8]],
    ) -> Result<Vec<Vec<u8>>, RealWireError> {
        decompress_zstd_literal_stream_boundaries_ctx(&mut self.ctx, payloads)
    }
}

fn decompress_zstd_literal_stream_boundaries_ctx(
    ctx: &mut zstd::zstd_safe::DCtx<'_>,
    payloads: &[&[u8]],
) -> Result<Vec<Vec<u8>>, RealWireError> {
    use zstd::zstd_safe::{InBuffer, OutBuffer};

    let staging_capacity = zstd::zstd_safe::DCtx::out_size().max(1 << 14);
    let mut staging: Vec<u8> = vec![0u8; staging_capacity];
    let mut results: Vec<Vec<u8>> = Vec::with_capacity(payloads.len());

    for payload in payloads {
        let mut this_out: Vec<u8> = Vec::new();
        if !payload.is_empty() {
            let mut input = InBuffer::around(payload);
            // See `decompress_zstd_literal_stream`: an input-only loop
            // condition drops the last buffered output block (up to
            // `staging_capacity` bytes) whenever the final
            // `decompress_stream` call both consumes the last input
            // byte and saturates the staging buffer.
            loop {
                let mut output = OutBuffer::around(&mut staging[..]);
                ctx.decompress_stream(&mut output, &mut input)
                    .map_err(|code| {
                        let reason = zstd::zstd_safe::get_error_name(code).to_string();
                        RealWireError::ZstdDecompressionFailed { reason }
                    })?;
                let produced = output.pos();
                this_out.extend_from_slice(output.as_slice());
                if input.pos() < payload.len() {
                    continue;
                }
                if produced < staging_capacity {
                    break;
                }
            }
        }
        results.push(this_out);
    }

    Ok(results)
}

// ----------------------------------------------------------------------------
// Sinergia 8i-encode: Fase 4: zstd literal stream compressor (mirror of
// `decompress_zstd_literal_stream`).
//
// Produces one compressed `Vec<u8>` per input payload, suitable for
// embedding inside a `DeltaOp::Literal` DEFLATED_DATA record. Mirrors
// `send_zstd_token` (`token.c:678-770` in rsync 3.2.7):
//
//   - one session-wide `ZSTD_CCtx` shared across every payload,
//   - `compress_stream2` called with `EndDirective::Continue` while the
//     payload still has unconsumed bytes,
//   - one final `compress_stream2` call with `EndDirective::Flush` per
//     payload boundary (the `flush = ZSTD_e_flush` branch in
//     token.c:741),
//   - **NEVER** `EndDirective::End`: the frame epilogue is never
//     written, the receiver's `recv_zstd_token` does not expect it.
//
// Round-trip pinned: feeding the output of this function into
// `decompress_zstd_literal_stream` MUST yield the original
// concatenated input bytes.
// ----------------------------------------------------------------------------

// ----------------------------------------------------------------------------
// zlibx / zlib literal codec (`token.c::send_deflated_token`,
// `recv_deflated_token`)
//
// Every rsync built before zstd arrived in 3.2.0 offers only the deflate
// family, and plenty of them are still in service: NAS firmware, embedded
// boxes, older LTS images. Against those the negotiation lands here, so
// without this codec the native engine has nothing to talk with.
//
// Three details decide whether the bytes line up, all from token.c:
//
//   1. **Raw deflate, no zlib wrapper.** rsync uses `deflateInit2(...,
//      -15, ...)` / `inflateInit2(..., -15)`. A two-byte zlib header would
//      desynchronise the very first token.
//   2. **One stream per session and direction**, exactly like the zstd
//      `ZSTD_DCtx`. Each `DEFLATED_DATA` record is a `Z_SYNC_FLUSH` block
//      inside that shared stream, never a self-contained one.
//   3. **The four-byte sync-flush tail is stripped on the wire.** After
//      `deflate(..., Z_SYNC_FLUSH)` the sender drops the trailing
//      `00 00 FF FF` and sends what is left; the receiver appends those
//      four bytes back before inflating. Miss this and inflate stalls
//      waiting for a block that already arrived.
//
// **`zlibx` versus `zlib`.** Only `zlibx` is implemented here, and that is
// a deliberate boundary rather than an omission. Legacy `zlib` also feeds
// the *matched* (copied) block data through the compressor history on both
// ends - `see_deflate_token()` in token.c - so the decoder has to be handed
// the reconstructed data as it goes, which the payload-only API here
// cannot express. `zlibx` exists upstream precisely to drop that coupling,
// and it is what a peer offering both will pick, since our advertisement
// lists it first. A peer that offers only legacy `zlib` gets a typed
// `UnsupportedCompressor` rather than a corrupted stream.
// ----------------------------------------------------------------------------

/// The four bytes `deflate(Z_SYNC_FLUSH)` leaves at the end of a block and
/// that rsync strips before putting the record on the wire.
pub(crate) const DEFLATE_SYNC_FLUSH_TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// Inflate a sequence of `DEFLATED_DATA` payloads through one
/// file-wide raw-inflate stream, mirroring `recv_deflated_token`.
///
/// Returns the concatenated raw literal bytes. Payload boundaries carry no
/// meaning, same as on the zstd path.
///
/// Available only when the `aerorsync` feature is enabled.
pub fn decompress_deflate_literal_stream(payloads: &[&[u8]]) -> Result<Vec<u8>, RealWireError> {
    let boundaries = decompress_deflate_literal_stream_boundaries(payloads)?;
    Ok(boundaries.concat())
}

/// Per-file raw-deflate literal decompressor, the streaming twin of
/// [`DeflateLiteralStreamEncoder`] and of rsync's `recv_deflated_token`
/// (`inflateReset` at every file boundary, `token.c:522`). One instance
/// covers exactly one file's `DEFLATED_DATA` records: the fused
/// decode→apply loop creates it per file and drops it at END, which is
/// also what [`decompress_deflate_literal_stream_boundaries`] did
/// implicitly by building a fresh `Decompress` per call.
///
/// Available only when the `aerorsync` feature is enabled.
pub(crate) struct DeflateLiteralDecoder {
    inflater: flate2::Decompress,
    staging: Vec<u8>,
}

impl DeflateLiteralDecoder {
    pub(crate) fn new() -> Self {
        Self {
            // `false` = raw deflate, no zlib header: the `-15` of
            // inflateInit2 (token.c:514).
            inflater: flate2::Decompress::new(false),
            staging: vec![0u8; 32 * 1024],
        }
    }

    /// One bounded inflate step for the fused receive loop, the
    /// step-by-step form of rsync's `recv_deflated_token`.
    ///
    /// - With `run_end == false`, `input` is one `DEFLATED_DATA`
    ///   payload, inflated as it arrives with no flush, like the
    ///   `r_inflating` state (`token.c:601-614`).
    /// - With `run_end == true`, `input` must be
    ///   [`DEFLATE_SYNC_FLUSH_TAIL`]: the literal run just closed (a
    ///   token or END followed), so the stripped tail goes back in and
    ///   every pending output byte is drained, like the `r_inflated`
    ///   branch (`token.c:543-581`).
    ///
    /// Each step feeds `input[*pos..]` once, advances `*pos`, and
    /// returns the plaintext produced (at most one staging buffer) plus
    /// whether another step on the same input may still yield bytes.
    /// The stock sender flushes only at the end of a run
    /// (`token.c:433-434`), so records inside a run end at arbitrary
    /// bytes; stepping them one by one and adding the tail once at the
    /// end yields the same bytes as inflating the concatenated run.
    pub(crate) fn inflate_step(
        &mut self,
        input: &[u8],
        pos: &mut usize,
        run_end: bool,
    ) -> Result<(&[u8], bool), RealWireError> {
        use flate2::FlushDecompress;

        let flush = if run_end {
            FlushDecompress::Sync
        } else {
            FlushDecompress::None
        };
        let before_in = self.inflater.total_in();
        let before_out = self.inflater.total_out();
        let status = self
            .inflater
            .decompress(&input[*pos..], &mut self.staging, flush)
            .map_err(|e| RealWireError::DeflateDecompressionFailed {
                reason: e.to_string(),
            })?;
        let read = (self.inflater.total_in() - before_in) as usize;
        let wrote = (self.inflater.total_out() - before_out) as usize;
        *pos += read;
        if matches!(status, flate2::Status::StreamEnd) {
            return Err(deflate_final_block_error());
        }
        if read == 0 && wrote == 0 && *pos < input.len() {
            return Err(RealWireError::DeflateDecompressionFailed {
                reason: format!("inflate stalled after {} of {} bytes", *pos, input.len()),
            });
        }
        let more = *pos < input.len() || wrote == self.staging.len();
        Ok((&self.staging[..wrote], more))
    }

    /// Inflate ONE `DEFLATED_DATA` payload and return its plaintext.
    /// The four-byte `Z_SYNC_FLUSH` tail the sender stripped is
    /// re-attached first, exactly as `recv_deflated_token` does; the
    /// inflater keeps its history for the next record of the same file.
    pub(crate) fn decompress_literal(&mut self, payload: &[u8]) -> Result<Vec<u8>, RealWireError> {
        use flate2::FlushDecompress;

        if payload.is_empty() {
            return Ok(Vec::new());
        }
        // Re-attach the tail the sender stripped, then inflate the whole
        // block. Both halves go through one call sequence so the stream
        // stays positioned for the next record.
        let mut framed = Vec::with_capacity(payload.len() + DEFLATE_SYNC_FLUSH_TAIL.len());
        framed.extend_from_slice(payload);
        framed.extend_from_slice(&DEFLATE_SYNC_FLUSH_TAIL);

        let mut produced: Vec<u8> = Vec::new();
        let mut consumed_total = 0usize;

        loop {
            let before_in = self.inflater.total_in();
            let before_out = self.inflater.total_out();
            let status = self
                .inflater
                .decompress(
                    &framed[consumed_total..],
                    &mut self.staging,
                    FlushDecompress::Sync,
                )
                .map_err(|e| RealWireError::DeflateDecompressionFailed {
                    reason: e.to_string(),
                })?;
            let read = (self.inflater.total_in() - before_in) as usize;
            let wrote = (self.inflater.total_out() - before_out) as usize;
            consumed_total += read;
            produced.extend_from_slice(&self.staging[..wrote]);
            // Before the "all consumed" exit: an empty final block can
            // consume the whole input with StreamEnd and no output.
            if matches!(status, flate2::Status::StreamEnd) {
                return Err(deflate_final_block_error());
            }

            // Done when the whole framed block has been handed over and
            // the last call produced nothing more. `read == 0 && wrote == 0`
            // also guards against an inflater that cannot make progress,
            // which would otherwise spin here.
            if consumed_total >= framed.len() && wrote == 0 {
                break;
            }
            if read == 0 && wrote == 0 {
                return Err(RealWireError::DeflateDecompressionFailed {
                    reason: format!(
                        "inflate stalled after {consumed_total} of {} bytes",
                        framed.len()
                    ),
                });
            }
        }
        Ok(produced)
    }
}

/// The literal stream reached a final deflate block. The stock sender
/// only sync-flushes (`token.c` `send_deflated_token`) and its receiver
/// fails on anything but `Z_OK` / `Z_BUF_ERROR` (`recv_deflated_token`),
/// so a finished stream is malformed, refused before its bytes count.
fn deflate_final_block_error() -> RealWireError {
    RealWireError::DeflateDecompressionFailed {
        reason: "deflate literal stream ended with a final block; rsync only sync-flushes"
            .to_string(),
    }
}

/// Same stream, but keeping one output `Vec` per input payload.
///
/// A payload is a whole run of literals: its records joined as they came, up to
/// the next copied block or the end of the file. Only the last record of a run
/// lacks its sync-flush tail, and each payload gets one back here, so records of
/// one run handed over apart would be completed twice.
///
/// The delta path needs this: it maps literal *runs* back onto the wire
/// ops that produced them, and a single concatenated blob loses that.
pub fn decompress_deflate_literal_stream_boundaries(
    payloads: &[&[u8]],
) -> Result<Vec<Vec<u8>>, RealWireError> {
    // One inflater for the whole call: the caller hands it exactly one
    // file's records, matching rsync's per-file `inflateReset`.
    let mut decoder = DeflateLiteralDecoder::new();
    payloads
        .iter()
        .map(|payload| decoder.decompress_literal(payload))
        .collect()
}

/// Deflates the literals of one file through one raw-deflate stream, as rsync
/// does.
///
/// Each record loses its `Z_SYNC_FLUSH` tail. The receiver puts one tail back,
/// at the end of a run of literals, so a record that follows another in the
/// same run starts with the tail the one before it lost. [`Self::end_run`]
/// says that the run is over.
///
/// Available only when the `aerorsync` feature is enabled.
pub struct DeflateLiteralStreamEncoder {
    deflater: flate2::Compress,
    /// The tail of the last record is missing, and the run goes on.
    tail_owed: bool,
    staging: Vec<u8>,
}

impl DeflateLiteralStreamEncoder {
    pub fn new() -> Self {
        Self {
            // Level 6 is rsync's default (`compression_level` defaults to 6
            // in options.c when `-z` is given without `--compress-level`).
            // `false` = raw deflate, matching `deflateInit2(..., -15, ...)`.
            deflater: flate2::Compress::new_with_window_bits(
                flate2::Compression::new(6),
                false,
                15,
            ),
            tail_owed: false,
            staging: vec![0u8; 32 * 1024],
        }
    }

    /// A copied block comes next: the receiver completes the last record.
    pub fn end_run(&mut self) {
        self.tail_owed = false;
    }

    /// Compress one logical literal while retaining the file-wide deflate
    /// history for the next call. The returned bytes are one bounded literal,
    /// not an accumulated file payload.
    pub fn compress_literal(&mut self, payload: &[u8]) -> Result<Vec<u8>, RealWireError> {
        use flate2::FlushCompress;

        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let mut produced: Vec<u8> = Vec::new();
        if std::mem::take(&mut self.tail_owed) {
            produced.extend_from_slice(&DEFLATE_SYNC_FLUSH_TAIL);
        }
        let mut consumed_total = 0usize;

        loop {
            let before_in = self.deflater.total_in();
            let before_out = self.deflater.total_out();
            self.deflater
                .compress(
                    &payload[consumed_total..],
                    &mut self.staging,
                    FlushCompress::Sync,
                )
                .map_err(|e| RealWireError::DeflateDecompressionFailed {
                    reason: format!("deflate: {e}"),
                })?;
            let read = (self.deflater.total_in() - before_in) as usize;
            let wrote = (self.deflater.total_out() - before_out) as usize;
            consumed_total += read;
            produced.extend_from_slice(&self.staging[..wrote]);

            if consumed_total >= payload.len() && wrote == 0 {
                break;
            }
            if read == 0 && wrote == 0 {
                return Err(RealWireError::DeflateDecompressionFailed {
                    reason: "deflate stalled".to_string(),
                });
            }
        }

        // Strip the sync-flush tail: the receiver appends it back.
        if produced.ends_with(&DEFLATE_SYNC_FLUSH_TAIL) {
            produced.truncate(produced.len() - DEFLATE_SYNC_FLUSH_TAIL.len());
            self.tail_owed = true;
        }
        Ok(produced)
    }
}

impl Default for DeflateLiteralStreamEncoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Each payload as a run of its own, one record per payload that is not empty.
pub fn compress_deflate_literal_stream(payloads: &[&[u8]]) -> Result<Vec<Vec<u8>>, RealWireError> {
    let mut encoder = DeflateLiteralStreamEncoder::new();
    let mut out: Vec<Vec<u8>> = Vec::new();

    for payload in payloads {
        if payload.is_empty() {
            continue;
        }
        out.push(encoder.compress_literal(payload)?);
        encoder.end_run();
    }
    Ok(out)
}

/// Compress a sequence of literal payloads through a single
/// session-wide `ZSTD_CCtx`. Returns one compressed `Vec<u8>` per
/// non-empty input payload, in encounter order.
///
/// Empty input payloads are skipped silently: they yield no
/// DEFLATED_DATA record (consistent with `send_zstd_token` not
/// emitting an empty token, see token.c:691 `if (nb)` guard).
///
/// Available only when `aerorsync` is enabled.
pub struct ZstdLiteralStreamEncoder {
    ctx: zstd::zstd_safe::CCtx<'static>,
    staging: Vec<u8>,
}

impl ZstdLiteralStreamEncoder {
    pub fn new() -> Result<Self, RealWireError> {
        use zstd::zstd_safe::CParameter;

        let mut ctx = zstd::zstd_safe::CCtx::create();
        ctx.set_parameter(CParameter::CompressionLevel(3))
            .map_err(|code| RealWireError::ZstdDecompressionFailed {
                reason: format!(
                    "set CompressionLevel: {}",
                    zstd::zstd_safe::get_error_name(code)
                ),
            })?;
        let staging_capacity = zstd::zstd_safe::CCtx::out_size().max(1 << 14);
        Ok(Self {
            ctx,
            staging: vec![0u8; staging_capacity],
        })
    }

    /// Compress one logical literal while retaining the session-wide zstd
    /// context. At most this literal's compressed bytes are materialised.
    pub fn compress_literal(&mut self, payload: &[u8]) -> Result<Vec<u8>, RealWireError> {
        use zstd::zstd_safe::zstd_sys::ZSTD_EndDirective;
        use zstd::zstd_safe::{InBuffer, OutBuffer};

        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let mut blob: Vec<u8> = Vec::new();
        let mut input = InBuffer::around(payload);

        while input.pos < payload.len() {
            let mut output = OutBuffer::around(&mut self.staging[..]);
            self.ctx
                .compress_stream2(&mut output, &mut input, ZSTD_EndDirective::ZSTD_e_continue)
                .map_err(|code| RealWireError::ZstdDecompressionFailed {
                    reason: format!(
                        "compress_stream2 Continue: {}",
                        zstd::zstd_safe::get_error_name(code)
                    ),
                })?;
            blob.extend_from_slice(output.as_slice());
        }

        let empty: &[u8] = &[];
        loop {
            let mut empty_in = InBuffer::around(empty);
            let mut output = OutBuffer::around(&mut self.staging[..]);
            let remaining = self
                .ctx
                .compress_stream2(&mut output, &mut empty_in, ZSTD_EndDirective::ZSTD_e_flush)
                .map_err(|code| RealWireError::ZstdDecompressionFailed {
                    reason: format!(
                        "compress_stream2 Flush: {}",
                        zstd::zstd_safe::get_error_name(code)
                    ),
                })?;
            blob.extend_from_slice(output.as_slice());
            if remaining == 0 {
                break;
            }
        }
        Ok(blob)
    }
}

pub fn compress_zstd_literal_stream(payloads: &[&[u8]]) -> Result<Vec<Vec<u8>>, RealWireError> {
    let mut encoder = ZstdLiteralStreamEncoder::new()?;
    let mut blobs: Vec<Vec<u8>> = Vec::with_capacity(payloads.len());
    for payload in payloads {
        if payload.is_empty() {
            continue;
        }
        blobs.push(encoder.compress_literal(payload)?);
    }

    Ok(blobs)
}

// =============================================================================
// Sezione 8: End-of-session summary frame (S8g)
// =============================================================================
//
// Rsync 3.2.7 `main.c::handle_stats` (lines 323-386) is the centralised
// point where per-session totals are written to / read from the wire. Of
// the 5 call sites in `main.c` the one that reaches the wire in a
// client<->server transfer is `handle_stats(f_out)` at line 960: invoked
// by `do_server_sender` right after the final `io_flush(FULL_FLUSH)` of
// `send_files`. Lookups on the other side: `handle_stats(f_in)` at line
// 1056 in `do_recv` reads the same frame on the client receiver.
//
// Critical side-effect: `handle_stats` is ONLY emitted by the
// server-sender path (see line 340 `if (am_server) if (am_sender) {...}`).
// Server-receiver returns silently. Client-sender writes to `batch_fd` if
// `--write-batch` is active (line 374-381) but never to the wire socket.
// Therefore the summary frame appears EXCLUSIVELY on the
// server->client direction of a `download` (server acts as sender).
// Neither direction of an upload carries it.
//
// Protocol gates (`main.c:346-353` + `io.h:46` inline):
//   - proto < 29  → 3 fields only (total_read, total_written, total_size)
//   - proto = 29  → 5 fields, all encoded as `write_longint`
//   - proto >= 30 → 5 fields, all encoded as `write_varlong(_, x, 3)`
//
// Field order on the wire is always: total_read, total_written,
// total_size, flist_buildtime, flist_xfertime. The reader side in
// `main.c::handle_stats` (line 364-370) swaps the first two in memory
// because "read/write meaning swaps when switching from sender to
// receiver": this is an in-memory semantic swap by the CLIENT, not a
// wire reordering. On the wire the sender-side order is canonical.
//
// Session-level framing around the summary (proto >= 31, per
// `main.c::read_final_goodbye` line 883-895):
//   1. `send_files` emits its final `NDX_DONE` marking end-of-transfer.
//   2. `handle_stats` emits the summary varlong/longint sequence.
//   3. The client reads the summary, then sends `NDX_DONE` back.
//   4. The server reads the client's NDX_DONE, then writes one more
//      `NDX_DONE` via `write_ndx(f_out, NDX_DONE)` (line 887).
//   5. The client reads the trailing NDX_DONE and exits.
// Decoding the whole tail of a download-server-to-client app stream
// therefore looks like: `...delta...file_csum...NDX_DONE...summary...NDX_DONE`.
//
// Wire formats used:
//   - `write_longint` (`io.c:1867` + SIVAL): 4 bytes LE if
//     `0 <= x <= 0x7FFFFFFF`; otherwise 12 bytes = FF FF FF FF sentinel,
//     then int64 split into low32/high32 LE. Mirrored by `read_longint`
//     (`io.c:1867` readback).
//   - `write_varlong(_, x, 3)`: already decoded by `decode_varlong` from
//     S8d. Minimum 3 bytes, maximum 9 bytes, first byte's leading-1s
//     signal extra-byte count.
//
// The frozen oracle profile is proto 31 (negotiated downwards from the
// server's proto 32), so the on-wire format is 5 × varlong with
// min_bytes=3. The `proto<30` branches are implemented for symmetry and
// round-trip unit tests, but have no live fixture yet.

/// Minimum bytes floor used by `write_varlong30(_, _, 3)` when serialising
/// stats fields in proto >= 30. See `main.c::handle_stats` and
/// `io.h::write_varlong30`.
pub const SUMMARY_VARLONG_MIN_BYTES: u8 = 3;

/// Protocol version at which `handle_stats` started emitting the extra
/// `flist_buildtime` + `flist_xfertime` fields (`main.c:350`).
pub const PROTOCOL_SUMMARY_ADDS_FLIST_TIMES: u32 = 29;

/// Protocol version at which the 5 summary fields switched from
/// `write_longint` to `write_varlong(_, _, 3)` (`io.h:46`).
pub const PROTOCOL_SUMMARY_SWITCHES_TO_VARLONG: u32 = 30;

/// Decoded end-of-session statistics. Missing optional fields are
/// `None` only when `protocol_version < 29`: for proto >= 29 both
/// `flist_*` fields are always written on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryFrame {
    /// Cumulative bytes read by the sender (`stats.total_read` at end
    /// of session).
    pub total_read: i64,
    /// Cumulative bytes written by the sender.
    pub total_written: i64,
    /// Sum of the logical size of all files in the transfer
    /// (`stats.total_size`). For a single-file transfer this equals
    /// the plain file size in bytes.
    pub total_size: i64,
    /// Time spent building the file list, in seconds. `Some` for
    /// proto >= 29, `None` otherwise.
    pub flist_buildtime: Option<i64>,
    /// Time spent transferring the file list, in seconds. `Some` for
    /// proto >= 29, `None` otherwise.
    pub flist_xfertime: Option<i64>,
}

/// Decode the summary frame that follows `send_files`' final NDX_DONE on
/// the server-to-client direction of a download. Returns the parsed
/// frame plus the number of bytes consumed from `buf`.
///
/// Protocol 30+ uses 5 × `write_varlong(_, _, 3)`. Protocol 29 uses 5
/// × `write_longint`. Protocol 28 and older use 3 × `write_longint`.
///
/// This function only parses the summary itself: the surrounding
/// NDX_DONE markers (`main.c::read_final_goodbye`) belong to the caller.
pub fn decode_summary_frame(
    buf: &[u8],
    protocol_version: u32,
) -> Result<(SummaryFrame, usize), RealWireError> {
    let with_flist_times = protocol_version >= PROTOCOL_SUMMARY_ADDS_FLIST_TIMES;
    let use_varlong = protocol_version >= PROTOCOL_SUMMARY_SWITCHES_TO_VARLONG;

    let mut cursor = 0usize;
    let mut read_field = |field: &'static str| -> Result<i64, RealWireError> {
        let slice = &buf[cursor..];
        let (value, consumed) = if use_varlong {
            decode_varlong(slice, SUMMARY_VARLONG_MIN_BYTES).map_err(|e| {
                // Retag varlong's generic TruncatedBuffer with a
                // field-specific `at` so error messages can pinpoint
                // which summary field tripped.
                match e {
                    RealWireError::TruncatedBuffer {
                        needed, available, ..
                    } => RealWireError::TruncatedBuffer {
                        at: field,
                        needed,
                        available,
                    },
                    other => other,
                }
            })?
        } else {
            decode_longint(slice, field)?
        };
        cursor += consumed;
        Ok(value)
    };

    let total_read = read_field("summary_total_read")?;
    let total_written = read_field("summary_total_written")?;
    let total_size = read_field("summary_total_size")?;
    let (flist_buildtime, flist_xfertime) = if with_flist_times {
        (
            Some(read_field("summary_flist_buildtime")?),
            Some(read_field("summary_flist_xfertime")?),
        )
    } else {
        (None, None)
    };

    Ok((
        SummaryFrame {
            total_read,
            total_written,
            total_size,
            flist_buildtime,
            flist_xfertime,
        },
        cursor,
    ))
}

/// Encode a `SummaryFrame` for the given protocol version. Mirrors
/// `main.c::handle_stats` write path. Used only for round-trip unit
/// tests: `real_wire.rs` is decode-oriented.
pub fn encode_summary_frame(frame: &SummaryFrame, protocol_version: u32) -> Vec<u8> {
    let with_flist_times = protocol_version >= PROTOCOL_SUMMARY_ADDS_FLIST_TIMES;
    let use_varlong = protocol_version >= PROTOCOL_SUMMARY_SWITCHES_TO_VARLONG;

    let mut out: Vec<u8> = Vec::new();
    let mut push = |value: i64| {
        if use_varlong {
            out.extend_from_slice(&encode_varlong(value, SUMMARY_VARLONG_MIN_BYTES));
        } else {
            out.extend_from_slice(&encode_longint(value));
        }
    };

    push(frame.total_read);
    push(frame.total_written);
    push(frame.total_size);
    if with_flist_times {
        // Mirror rsync: for proto >= 29 both fields are always written.
        // We serialise 0 when the caller left them `None` (shouldn't
        // happen for valid inputs, but avoids panics on malformed
        // frames).
        push(frame.flist_buildtime.unwrap_or(0));
        push(frame.flist_xfertime.unwrap_or(0));
    }
    out
}

/// Decode a `write_longint` field. Mirrors `io.c::read_longint`:
/// reads a 4-byte little-endian signed int; if the value is
/// `-1` (0xFFFFFFFF) it reads 8 more bytes and returns their combined
/// `low | (high << 32)` value. Otherwise the initial int32 widened to
/// `i64` is returned.
///
/// The `field` tag is threaded through so a truncated-buffer error
/// can pinpoint which summary slot tripped.
fn decode_longint(buf: &[u8], field: &'static str) -> Result<(i64, usize), RealWireError> {
    if buf.len() < 4 {
        return Err(RealWireError::TruncatedBuffer {
            at: field,
            needed: 4,
            available: buf.len(),
        });
    }
    let low = i32::from_le_bytes(buf[0..4].try_into().unwrap());
    if low != -1 {
        return Ok((i64::from(low), 4));
    }
    if buf.len() < 12 {
        return Err(RealWireError::TruncatedBuffer {
            at: field,
            needed: 12,
            available: buf.len(),
        });
    }
    let lo = u32::from_le_bytes(buf[4..8].try_into().unwrap());
    let hi = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    let combined = (u64::from(lo)) | (u64::from(hi) << 32);
    Ok((combined as i64, 12))
}

/// Encode an `i64` as `write_longint`. 4-byte LE if the value fits in
/// `0..=0x7FFFFFFF`, otherwise 12 bytes = `FF FF FF FF` sentinel then
/// low32 LE then high32 LE. Used only for round-trip unit tests.
fn encode_longint(value: i64) -> Vec<u8> {
    if (0..=0x7FFFFFFF).contains(&value) {
        let as_i32 = value as i32;
        return as_i32.to_le_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
    let bits = value as u64;
    out.extend_from_slice(&(bits as u32).to_le_bytes());
    out.extend_from_slice(&((bits >> 32) as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // -------------------------------------------------------------------------
    // Protocol version round-trips
    // -------------------------------------------------------------------------

    #[test]
    fn protocol_version_round_trip_31() {
        let bytes = encode_protocol_version(31);
        assert_eq!(bytes, [0x1F, 0, 0, 0]);
        let (v, n) = decode_protocol_version(&bytes).unwrap();
        assert_eq!((v, n), (31, 4));
    }

    #[test]
    fn protocol_version_round_trip_32() {
        let bytes = encode_protocol_version(32);
        assert_eq!(bytes, [0x20, 0, 0, 0]);
        let (v, n) = decode_protocol_version(&bytes).unwrap();
        assert_eq!((v, n), (32, 4));
    }

    #[test]
    fn protocol_version_rejects_out_of_range() {
        for version in [999, 41, 19, 0] {
            let bytes = encode_protocol_version(version);
            let err = decode_protocol_version(&bytes).unwrap_err();
            assert!(
                matches!(err, RealWireError::InvalidProtocolVersion { .. }),
                "{version}: {err:?}"
            );
        }
    }

    /// Every protocol a real rsync speaks decodes; refusing the ones this
    /// module does not implement is the driver's gate, not a corrupt frame.
    #[test]
    fn protocol_version_accepts_every_rsync_protocol() {
        for version in [20, 27, 29, 30, 31, 40] {
            let (decoded, _) = decode_protocol_version(&encode_protocol_version(version))
                .unwrap_or_else(|e| panic!("{version}: {e:?}"));
            assert_eq!(decoded, version);
        }
    }

    #[test]
    fn a_server_hello_below_protocol_30_carries_no_compat_flags() {
        let hello = decode_server_hello(&encode_protocol_version(29)).expect("hello");
        assert_eq!(
            (hello.protocol_version, hello.compat_flags, hello.consumed),
            (29, 0, 4)
        );
    }

    #[test]
    fn protocol_version_rejects_truncated() {
        let err = decode_protocol_version(&[0x1F, 0]).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::TruncatedBuffer {
                at: "protocol_version",
                ..
            }
        ));
    }

    /// Pin for known issue #3 (tracker #458): `InvalidProtocolVersion
    /// { value: 2015297409 }` is not random garbage. It is the LE u32 of
    /// the four bytes that follow a stock server's 4-byte protocol version
    /// in the capability preamble - i.e. a decode that started at offset
    /// +4 into a valid frame.
    ///
    /// Root cause (2026-07-26): `ssh2::Channel::flush` after the client
    /// preamble write discarded those first 4 version bytes from the
    /// libssh2 read buffer when the server had already replied. See the
    /// raw-worker Write arm in `ssh_transport.rs`.
    #[test]
    fn invalid_protocol_version_2015297409_is_server_preamble_at_offset_4() {
        // Alpine 3.19 / rsync 3.4.1 shape observed live against the
        // sftp-rsync fixture (checksum algos length 0x1e = 30, starting
        // with "xxh128..."):
        //   20 00 00 00 | 81 ff 1e 78 78 68 ...
        //   ^ version 32  ^ compat 0x01FF + len + first 'x'
        let mut preamble = Vec::new();
        preamble.extend_from_slice(&encode_protocol_version(32));
        preamble.extend_from_slice(&[0x81, 0xff]); // varint(0x01FF)
        preamble.push(0x1e); // checksum_algos len
        preamble.extend_from_slice(b"xxh128 xxh3 xxh64 md5 md4 none");
        preamble.push(0x18); // compression_algos len
        preamble.extend_from_slice(b"zstd lz4 zlibx zlib none");
        preamble.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        assert_eq!(&preamble[4..8], &[0x81, 0xff, 0x1e, 0x78]);
        let misaligned = u32::from_le_bytes(preamble[4..8].try_into().unwrap());
        assert_eq!(misaligned, 2015297409);
        // A decoder that starts at offset 4 must hard-reject with exactly
        // this value - the historical CI failure signature.
        match decode_protocol_version(&preamble[4..]) {
            Err(RealWireError::InvalidProtocolVersion { value }) => {
                assert_eq!(value, 2015297409);
            }
            other => panic!("expected InvalidProtocolVersion(2015297409), got {other:?}"),
        }
        // Full buffer at offset 0 must still decode cleanly.
        let decoded = decode_server_preamble(&preamble).expect("full preamble at offset 0");
        assert_eq!(decoded.protocol_version, 32);
        assert_eq!(decoded.compat_flags, 0x01ff);
    }

    // -------------------------------------------------------------------------
    // Multiplex header
    // -------------------------------------------------------------------------

    #[test]
    fn mux_header_msg_data_round_trip() {
        let header = MuxHeader {
            tag: MuxTag::Data,
            length: 2269,
        };
        let wire = header.encode();
        // Shape: tag_raw = MPLEX_BASE + 0 = 7; length = 0x0008DD; LE u32 = 0xDD 0x08 0x00 0x07.
        assert_eq!(wire, [0xDD, 0x08, 0x00, 0x07]);
        let decoded = MuxHeader::decode(wire).unwrap();
        assert_eq!(decoded, header);
    }

    #[test]
    fn mux_header_other_tags_round_trip() {
        for tag in [MuxTag::Info, MuxTag::Warning, MuxTag::Error, MuxTag::Stats] {
            let header = MuxHeader { tag, length: 17 };
            let wire = header.encode();
            let decoded = MuxHeader::decode(wire).unwrap();
            assert_eq!(decoded, header);
        }
    }

    #[test]
    fn mux_header_unknown_tag_preserves_raw_code() {
        let header = MuxHeader {
            tag: MuxTag::Unknown(123),
            length: 5,
        };
        let wire = header.encode();
        let decoded = MuxHeader::decode(wire).unwrap();
        match decoded.tag {
            MuxTag::Unknown(raw) => assert_eq!(raw, 123),
            other => panic!("expected Unknown(123), got {:?}", other),
        }
    }

    #[test]
    fn mux_header_rejects_high_byte_below_base() {
        // high byte 0 = classic "no mux yet" signal (e.g. reading into
        // the capability preamble). Detected as InvalidMuxHeader.
        let err = MuxHeader::decode([0x00, 0x00, 0x00, 0x00]).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::InvalidMuxHeader { raw_high_byte: 0 }
        ));
    }

    // -------------------------------------------------------------------------
    // Client preamble
    // -------------------------------------------------------------------------

    #[test]
    fn client_preamble_parses_observed_31_profile() {
        // Shape: version(4) + 0x1E + "xxh128 xxh3 xxh64 md5 md4 sha1" (30) +
        //        0x13 + "zstd lz4 zlibx zlib" (19) = 55 bytes.
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_protocol_version(31));
        buf.push(30);
        buf.extend_from_slice(b"xxh128 xxh3 xxh64 md5 md4 sha1");
        buf.push(19);
        buf.extend_from_slice(b"zstd lz4 zlibx zlib");
        assert_eq!(buf.len(), 55);

        let preamble = decode_client_preamble(&buf).unwrap();
        assert_eq!(preamble.protocol_version, 31);
        assert_eq!(preamble.checksum_algos, "xxh128 xxh3 xxh64 md5 md4 sha1");
        assert_eq!(preamble.compression_algos, "zstd lz4 zlibx zlib");
        assert_eq!(preamble.consumed, 55);
    }

    // -------------------------------------------------------------------------
    // Server preamble
    // -------------------------------------------------------------------------

    // Z.1.6 regression pin (2026-05-12): mid-preamble truncation must
    // surface as `TruncatedBuffer` (recoverable, "keep reading") rather
    // than `InvalidAlgoListLen` (terminal). Pre-fix this returned
    // InvalidAlgoListLen and produced 2-3% hard rejections on
    // high-cardinality batch transfers (finding Z.1.1-A).
    #[test]
    fn server_preamble_truncated_mid_algo_list_signals_truncated_buffer() {
        // Build a valid preamble, then truncate so the read sees the
        // checksum_algos length byte (24) but only a few of the declared
        // ASCII bytes. Pre-fix this exact shape leaked InvalidAlgoListLen.
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_protocol_version(32));
        buf.extend_from_slice(&[0x81, 0xFF]); // varint compat_flags
        buf.push(24); // declares 24 ASCII bytes of checksum_algos
                      // but only push 5 of them: the next read off the wire
                      // is supposed to bring the rest.
        buf.extend_from_slice(b"xxh12");

        let err = decode_server_preamble(&buf).unwrap_err();
        match err {
            RealWireError::TruncatedBuffer {
                at,
                needed,
                available,
            } => {
                assert_eq!(at, "server_checksum_algos");
                assert_eq!(needed, 25); // 1 len byte + 24 declared bytes
                assert!(
                    available < needed,
                    "available={available} should be < needed={needed}"
                );
            }
            other => panic!(
                "expected TruncatedBuffer (recoverable), got {other:?} \
                 -- pre-Z.1.6 this would be InvalidAlgoListLen"
            ),
        }
    }

    #[test]
    fn server_preamble_truncated_mid_compression_list_signals_truncated_buffer() {
        // Same recoverable-truncation guarantee on the SECOND length-
        // prefixed section: checksum_algos complete, compression_algos
        // length declared but bytes still missing.
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_protocol_version(32));
        buf.extend_from_slice(&[0x81, 0xFF]);
        buf.push(7);
        buf.extend_from_slice(b"xxh128 ");
        buf.push(24); // compression_algos declares 24 bytes
        buf.extend_from_slice(b"zstd");

        let err = decode_server_preamble(&buf).unwrap_err();
        match err {
            RealWireError::TruncatedBuffer {
                at,
                needed,
                available,
            } => {
                assert_eq!(at, "server_compression_algos");
                assert_eq!(needed, 25);
                assert!(available < needed);
            }
            other => panic!("expected TruncatedBuffer, got {other:?}"),
        }
    }

    #[test]
    fn server_preamble_parses_observed_32_profile() {
        // compat_flags on the wire is a rsync varint, not a fixed 2-byte
        // block. In the frozen transcript it decodes as 0x01FF (all nine
        // `CF_*` bits set), and happens to encode as a 2-byte varint.
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_protocol_version(32));
        buf.extend_from_slice(&[0x81, 0xFF]); // varint(0x01FF) observed
        buf.push(35);
        buf.extend_from_slice(b"xxh128 xxh3 xxh64 md5 md4 sha1 none");
        buf.push(24);
        buf.extend_from_slice(b"zstd lz4 zlibx zlib none");
        buf.extend_from_slice(&0x69E2_7A9Au32.to_le_bytes()); // seed from frozen capture
        assert_eq!(buf.len(), 71);

        let preamble = decode_server_preamble(&buf).unwrap();
        assert_eq!(preamble.protocol_version, 32);
        assert_eq!(preamble.compat_flags, 0x01FF);
        assert_eq!(
            preamble.checksum_algos,
            "xxh128 xxh3 xxh64 md5 md4 sha1 none"
        );
        assert_eq!(preamble.compression_algos, "zstd lz4 zlibx zlib none");
        assert_eq!(preamble.checksum_seed, 0x69E2_7A9A);
        assert_eq!(preamble.consumed, 71);
    }

    #[test]
    fn server_preamble_rejects_non_ascii_algo_byte() {
        // Length 3 with a NUL in the middle: should be surfaced with
        // offset so the caller can point at the offending byte. The
        // compat flags carry CF_VARINT_FLIST_FLAGS, so the lists travel.
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_protocol_version(32));
        buf.extend_from_slice(&encode_varint(CF_VARINT_FLIST_FLAGS));
        buf.push(3);
        buf.extend_from_slice(&[b'a', 0x00, b'b']);
        // compression_algos section (len 0) + 4-byte seed: even though the
        // checksum_algos section will already error out, finish the frame
        // so decode_server_preamble doesn't trip on a truncation first.
        buf.push(0);
        buf.extend_from_slice(&[0u8; 4]);
        let err = decode_server_preamble(&buf).unwrap_err();
        assert!(
            matches!(err, RealWireError::NonAsciiAlgoList { .. }),
            "expected NonAsciiAlgoList, got {err:?}"
        );
    }

    /// A frozen legacy-peer capture (`capture/artifacts_real/frozen/legacy-peer`,
    /// see its PROVENANCE.md). A missing file fails the test, never skips it.
    fn legacy_peer_capture(rel: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(crate::aerorsync::fixtures::REAL_RSYNC_FROZEN_TRANSCRIPT_REL)
            .join("legacy-peer")
            .join(rel);
        std::fs::read(&path).unwrap_or_else(|e| {
            panic!("frozen legacy-peer capture {} missing: {e}", path.display())
        })
    }

    #[test]
    fn rsync_313_server_preamble_carries_no_algorithm_lists() {
        // Stock rsync 3.2.7 client against rsync 3.1.3: version 31, compat
        // 0x3e (no CF_VARINT_FLIST_FLAGS), seed, then multiplexing.
        let out = legacy_peer_capture("313-stock-download-z/capture_out.first64.bin");
        let hello = decode_server_hello(&out).unwrap();
        assert_eq!((hello.protocol_version, hello.compat_flags), (31, 0x3e));
        assert!(!hello.negotiates_strings());
        let p = decode_server_preamble(&out).unwrap();
        assert_eq!(p.checksum_algos, "");
        assert_eq!(p.compression_algos, "");
        assert_eq!(
            p.checksum_seed,
            u32::from_le_bytes(out[5..9].try_into().unwrap())
        );
        assert_eq!(p.consumed, 9);
        // The next four bytes are a multiplex header, not a list length.
        let mux = MuxHeader::decode(out[9..13].try_into().unwrap()).unwrap();
        assert_eq!(mux.tag, MuxTag::Data);
    }

    #[test]
    fn rsync_313_stock_client_sends_no_algorithm_lists() {
        // The same session, client side: the protocol version and then
        // straight to multiplexed data. A stock client reads the compat
        // flags before deciding whether lists exist.
        let inbound = legacy_peer_capture("313-stock-download-z/capture_in.first64.bin");
        assert_eq!(inbound[..4], encode_protocol_version(31));
        let mux = MuxHeader::decode(inbound[4..8].try_into().unwrap()).unwrap();
        assert_eq!(mux.tag, MuxTag::Data);
    }

    #[test]
    fn the_client_preamble_that_killed_rsync_313() {
        // Before 2026-09-24 the native client wrote its version and both
        // lists in one go (46 bytes); rsync 3.1.3 answered its own 9-byte
        // preamble and exited with code 12. The fixed client writes only
        // the first four of those bytes to such a peer.
        let sent = legacy_peer_capture("313-native-download-before-fix/capture_in.bin");
        assert_eq!(
            sent,
            encode_client_preamble(&ClientPreamble {
                protocol_version: 31,
                checksum_algos: "xxh128 xxh3 xxh64 md5 md4".to_string(),
                compression_algos: "zstd zlibx none".to_string(),
                consumed: 0,
            })
        );
        let answer = legacy_peer_capture("313-native-download-before-fix/capture_out.bin");
        let p = decode_server_preamble(&answer).unwrap();
        assert_eq!(
            (p.protocol_version, p.compat_flags, p.consumed),
            (31, 0x3f, 9)
        );
        assert!(p.checksum_algos.is_empty() && p.compression_algos.is_empty());
    }

    #[test]
    fn negotiating_server_with_fixed_compression_sends_the_checksum_list_alone() {
        // Stock rsync 3.2.7 client with `-z --new-compress` against rsync
        // 3.2.7: the compression choice is on the argv, so only the
        // checksum list travels before the seed.
        let out = legacy_peer_capture("327-stock-download-new-compress/capture_out.first64.bin");
        let p = decode_server_preamble_with(&out, PreambleCompression::FixedOrOff).unwrap();
        assert!(p.compat_flags & CF_VARINT_FLIST_FLAGS != 0);
        assert_eq!(p.checksum_algos, "xxh128 xxh3 xxh64 md5 md4 sha1 none");
        assert_eq!(p.compression_algos, "");
        assert_eq!(p.consumed, 4 + 2 + 1 + 35 + 4);
        let mux = MuxHeader::decode(out[p.consumed..p.consumed + 4].try_into().unwrap()).unwrap();
        assert_eq!(mux.tag, MuxTag::Data);
        // Read as if compression were negotiated, the seed becomes a list
        // length and the parse lands somewhere else: the shape parameter is
        // not decoration.
        let wrong = decode_server_preamble(&out);
        assert!(wrong.map(|w| w.consumed != p.consumed).unwrap_or(true));
    }

    #[test]
    fn classic_flags_entry_from_a_stock_client_decodes_and_reencodes() {
        // Stock rsync 3.2.7 uploading to rsync 3.1.3: classic flags
        // 0x1c 0x20 = EXTENDED | SAME_UID | SAME_GID | MOD_NSEC.
        let raw = legacy_peer_capture("313-stock-upload-new-compress/capture_in.first64.bin");
        let flist = &raw[8..8 + 31]; // after the version and the MSG_DATA header
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: false,
            always_checksum: false,
            csum_len: 16,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let (outcome, consumed) =
            decode_file_list_entry(flist, &opts, &mut FileListCodecState::new()).unwrap();
        let FileListDecodeOutcome::Entry(entry) = outcome else {
            panic!("expected an entry, got {outcome:?}");
        };
        assert_eq!(entry.flags, 0x201c);
        assert_eq!(entry.path, b"local.bin");
        assert_eq!(entry.size, 256 * 1024);
        assert_eq!(entry.mode, 0o100664); // b4 81 00 00 on the wire
        assert_eq!(
            encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new()),
            flist[..consumed]
        );
        let (end, _) =
            decode_file_list_entry(&flist[consumed..], &opts, &mut FileListCodecState::new())
                .unwrap();
        assert_eq!(end, FileListDecodeOutcome::EndOfList { io_error: 0 });
    }

    #[test]
    fn classic_flags_encoder_sets_extended_for_a_high_bit_or_zero() {
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: false,
            always_checksum: false,
            csum_len: 16,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let entry = |flags: u32, mode: u32| FileListEntry {
            flags,
            path: b"f".to_vec(),
            size: 0,
            mtime: 0,
            mtime_nsec: (flags & XMIT_MOD_NSEC != 0).then_some(1),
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
        };
        // The product entry: MOD_NSEC only. Must not collapse to 0x00.
        let bytes = encode_file_list_entry(
            &entry(XMIT_MOD_NSEC, 0o100644),
            &opts,
            &mut FileListCodecState::new(),
        );
        assert_eq!(bytes[..2], [0x04, 0x20]);
        let (decoded, _) =
            decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new()).unwrap();
        assert!(matches!(decoded, FileListDecodeOutcome::Entry(e) if e.flags == 0x2004));
        // Zero flags: XMIT_TOP_DIR for a file, the extended zero for a directory.
        assert_eq!(
            encode_file_list_entry(&entry(0, 0o100644), &opts, &mut FileListCodecState::new())[0],
            0x01
        );
        assert_eq!(
            encode_file_list_entry(&entry(0, 0o040755), &opts, &mut FileListCodecState::new())[..2],
            [0x04, 0x00]
        );
        // That directory decodes to flags 0x0004 and must go back out as
        // the same two bytes, not as the lone `04`.
        let dir =
            encode_file_list_entry(&entry(0, 0o040755), &opts, &mut FileListCodecState::new());
        let (decoded, _) =
            decode_file_list_entry(&dir, &opts, &mut FileListCodecState::new()).unwrap();
        let FileListDecodeOutcome::Entry(dir_entry) = decoded else {
            panic!("expected the directory entry back, got {decoded:?}");
        };
        assert_eq!(dir_entry.flags, XMIT_EXTENDED_FLAGS);
        assert_eq!(
            encode_file_list_entry(&dir_entry, &opts, &mut FileListCodecState::new()),
            dir
        );
    }

    #[test]
    #[should_panic(expected = "wider than the classic two-byte encoding")]
    fn classic_flags_wider_than_a_short_are_refused() {
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: false,
            always_checksum: false,
            csum_len: 16,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        encode_file_list_entry(
            &FileListEntry {
                flags: 0x1_0000 | XMIT_MOD_NSEC,
                path: b"f".to_vec(),
                size: 0,
                mtime: 0,
                mtime_nsec: Some(1),
                mode: 0o100644,
                uid: None,
                uid_name: None,
                gid: None,
                gid_name: None,
                checksum: Vec::new(),
                symlink_target: None,
                rdev: None,
                xattrs: None,
                acls: None,
            },
            &opts,
            &mut FileListCodecState::new(),
        );
    }

    #[test]
    fn classic_flags_list_ending_with_an_io_error_is_the_end_of_the_list() {
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: false,
            always_checksum: false,
            csum_len: 16,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let (outcome, consumed) =
            decode_file_list_entry(&[0x04, 0x10, 0x17], &opts, &mut FileListCodecState::new())
                .unwrap();
        assert_eq!(outcome, FileListDecodeOutcome::EndOfList { io_error: 23 });
        assert_eq!(consumed, 3);
    }

    #[test]
    fn server_preamble_round_trips_in_every_shape() {
        let negotiating = ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x1ff,
            checksum_algos: "xxh128 md5".to_string(),
            compression_algos: String::new(),
            checksum_seed: 7,
            consumed: 0,
        };
        let bytes = encode_server_preamble_with(&negotiating, PreambleCompression::FixedOrOff);
        let back = decode_server_preamble_with(&bytes, PreambleCompression::FixedOrOff).unwrap();
        assert_eq!(
            (back.checksum_algos.as_str(), back.consumed),
            ("xxh128 md5", bytes.len())
        );

        let legacy = ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x3f,
            checksum_algos: String::new(),
            compression_algos: String::new(),
            checksum_seed: 9,
            consumed: 0,
        };
        for shape in [
            PreambleCompression::Negotiated,
            PreambleCompression::FixedOrOff,
        ] {
            let bytes = encode_server_preamble_with(&legacy, shape);
            assert_eq!(bytes.len(), 9);
            let back = decode_server_preamble_with(&bytes, shape).unwrap();
            assert_eq!((back.checksum_seed, back.consumed), (9, 9));
        }
    }

    #[test]
    #[should_panic(expected = "sends no checksum list")]
    fn encoding_lists_for_a_server_that_negotiates_nothing_panics() {
        encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x3f,
            checksum_algos: "md5".to_string(),
            compression_algos: String::new(),
            checksum_seed: 0,
            consumed: 0,
        });
    }

    #[test]
    fn client_negotiated_strings_omit_the_compression_list_when_fixed() {
        let both = encode_client_negotiated_strings("xxh128 md5", Some("zstd none"));
        let checksum_only = encode_client_negotiated_strings("xxh128 md5", None);
        assert_eq!(checksum_only, [&[10u8][..], b"xxh128 md5"].concat());
        assert_eq!(both[..checksum_only.len()], checksum_only[..]);
        assert_eq!(
            both[checksum_only.len()..],
            [&[9u8][..], b"zstd none"].concat()
        );
    }

    #[test]
    fn server_preamble_reads_one_byte_varint_compat_flags() {
        // A compat value below 0x80 is one varint byte, and it can never
        // carry CF_VARINT_FLIST_FLAGS (0x80): such a server negotiates no
        // strings, so the seed follows the compat byte directly. Locks the
        // S8d fix (the byte after a one-byte compat is not its high byte)
        // in the shape rsync 3.1.x actually sends. Until 2026-09-24 this
        // test put algorithm lists after a one-byte compat, a preamble no
        // rsync emits, and the decoder read them unconditionally.
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_protocol_version(31));
        buf.push(0x3e); // varint(0x3e), rsync 3.1.3 without -r
        buf.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        assert_eq!(buf.len(), 4 + 1 + 4);

        let preamble = decode_server_preamble(&buf).unwrap();
        assert_eq!(preamble.compat_flags, 0x3e);
        assert_eq!(preamble.checksum_algos, "");
        assert_eq!(preamble.compression_algos, "");
        assert_eq!(preamble.checksum_seed, 0x1234_5678);
        assert_eq!(preamble.consumed, buf.len());
    }

    // -------------------------------------------------------------------------
    // Demuxer
    // -------------------------------------------------------------------------

    #[test]
    fn demuxer_reads_sequence_of_msg_data_frames() {
        // Simulated tail of upload/capture_out.bin:
        //   MSG_DATA len=1  -> 0x00
        //   MSG_DATA len=3  -> 0x00 0x00 0x00
        //   MSG_DATA len=1  -> 0x00
        let mut buf = Vec::new();
        for (len, payload_byte) in [(1u32, 0x00), (3u32, 0x00), (1u32, 0x00)] {
            buf.extend_from_slice(
                &MuxHeader {
                    tag: MuxTag::Data,
                    length: len,
                }
                .encode(),
            );
            for _ in 0..len {
                buf.push(payload_byte);
            }
        }
        let demuxer = MuxDemuxer::new(&buf);
        let frames: Vec<_> = demuxer.map(|r| r.unwrap()).collect();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].0.length, 1);
        assert_eq!(frames[1].0.length, 3);
        assert_eq!(frames[2].0.length, 1);
        for (hdr, _) in &frames {
            assert_eq!(hdr.tag, MuxTag::Data);
        }
    }

    #[test]
    fn demuxer_flags_truncated_payload_on_final_frame() {
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 5,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0xAA, 0xBB]); // only 2 of 5 payload bytes
        let mut demuxer = MuxDemuxer::new(&buf);
        let result = demuxer.next().unwrap();
        assert!(matches!(
            result,
            Err(RealWireError::TruncatedBuffer {
                at: "mux_payload",
                ..
            })
        ));
        // Subsequent next() returns None: iterator is exhausted once
        // an error is surfaced.
        assert!(demuxer.next().is_none());
    }

    #[test]
    fn demuxer_flags_truncated_header_when_less_than_4_bytes_remain() {
        let buf = [0x07, 0x00]; // 2 bytes, not enough for a header
        let mut demuxer = MuxDemuxer::new(&buf);
        let result = demuxer.next().unwrap();
        assert!(matches!(
            result,
            Err(RealWireError::TruncatedBuffer {
                at: "mux_header",
                ..
            })
        ));
    }

    // -------------------------------------------------------------------------
    // Reassembly
    // -------------------------------------------------------------------------

    #[test]
    fn reassembly_concatenates_two_msg_data_payloads() {
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 3,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 2,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0xDD, 0xEE]);

        let report = reassemble_msg_data(&buf).unwrap();
        assert_eq!(report.app_stream, vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        assert!(report.out_of_band.is_empty());
        assert_eq!(report.frames_consumed, 2);
    }

    #[test]
    fn reassembly_filters_out_of_band_frames_but_records_them() {
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 2,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0x01, 0x02]);
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Info,
                length: 4,
            }
            .encode(),
        );
        buf.extend_from_slice(b"info");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 1,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0x03]);
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Warning,
                length: 3,
            }
            .encode(),
        );
        buf.extend_from_slice(b"WRN");

        let report = reassemble_msg_data(&buf).unwrap();
        assert_eq!(report.app_stream, vec![0x01, 0x02, 0x03]);
        assert_eq!(
            report.out_of_band,
            vec![(MuxTag::Info, 4), (MuxTag::Warning, 3)]
        );
        assert_eq!(report.frames_consumed, 4);
    }

    #[test]
    fn reassembly_propagates_demuxer_errors() {
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 5,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0xAA, 0xBB]); // short: only 2 of 5 bytes
        let err = reassemble_msg_data(&buf).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::TruncatedBuffer {
                at: "mux_payload",
                ..
            }
        ));
    }

    #[test]
    fn reassembly_of_empty_buffer_is_empty() {
        let report = reassemble_msg_data(&[]).unwrap();
        assert!(report.app_stream.is_empty());
        assert!(report.out_of_band.is_empty());
        assert!(report.oob_frames.is_empty());
        assert_eq!(report.frames_consumed, 0);
    }

    #[test]
    fn reassembly_oob_frames_carry_full_payload_alongside_legacy_lengths() {
        // S8h regression: `oob_frames` MUST carry the same (tag, payload)
        // sequence that `out_of_band` describes by length only. A drift
        // between the two would silently break event classification.
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 2,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0xFE, 0xED]);
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Info,
                length: 5,
            }
            .encode(),
        );
        buf.extend_from_slice(b"hello");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Warning,
                length: 3,
            }
            .encode(),
        );
        buf.extend_from_slice(b"WRN");

        let report = reassemble_msg_data(&buf).unwrap();
        assert_eq!(report.app_stream, vec![0xFE, 0xED]);
        assert_eq!(
            report.out_of_band,
            vec![(MuxTag::Info, 5), (MuxTag::Warning, 3)]
        );
        assert_eq!(
            report.oob_frames,
            vec![
                (MuxTag::Info, b"hello".to_vec()),
                (MuxTag::Warning, b"WRN".to_vec()),
            ]
        );
        assert_eq!(report.out_of_band.len(), report.oob_frames.len());
        assert_eq!(report.frames_consumed, 3);
    }

    // -------------------------------------------------------------------------
    // Sinergia 8h: Classified reassembly with OOB events.
    // -------------------------------------------------------------------------

    #[test]
    fn reassemble_with_events_app_stream_matches_legacy() {
        // Invariant: the app_stream produced by `reassemble_with_events`
        // equals the one produced by `reassemble_msg_data` on the same
        // buffer. Classification is purely additive.
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 2,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0x01, 0x02]);
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Info,
                length: 4,
            }
            .encode(),
        );
        buf.extend_from_slice(b"info");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 1,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0x03]);

        let legacy = reassemble_msg_data(&buf).unwrap();
        let new = reassemble_with_events(&buf).unwrap();
        assert_eq!(legacy.app_stream, new.app_stream);
        assert_eq!(legacy.frames_consumed, new.frames_consumed);
        assert_eq!(new.events.len(), 1);
        assert!(new.terminal.is_none());
        assert_eq!(new.consumed_bytes, buf.len());
    }

    #[test]
    fn reassemble_with_events_collects_every_oob_in_order() {
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Info,
                length: 3,
            }
            .encode(),
        );
        buf.extend_from_slice(b"one");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Warning,
                length: 3,
            }
            .encode(),
        );
        buf.extend_from_slice(b"two");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 4,
            }
            .encode(),
        );
        buf.extend_from_slice(b"DATA");

        let report = reassemble_with_events(&buf).unwrap();
        assert_eq!(report.app_stream, b"DATA");
        assert_eq!(report.events.len(), 2);
        assert!(report.terminal.is_none());
        // Order preserved: Info before Warning.
        assert!(matches!(
            &report.events[0],
            crate::aerorsync::events::AerorsyncEvent::Info { message } if message == "one"
        ));
        assert!(matches!(
            &report.events[1],
            crate::aerorsync::events::AerorsyncEvent::Warning { message } if message == "two"
        ));
    }

    #[test]
    fn reassemble_until_terminal_does_not_consume_data_after_error() {
        // HARDENING: pin S8h's stop semantics. A `MSG_DATA` frame that
        // sits AFTER a terminal `MSG_ERROR` MUST NOT be appended to
        // `app_stream`. consumed_bytes stops at the end of the Error
        // frame's header + payload, not at end-of-buffer.
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 2,
            }
            .encode(),
        );
        buf.extend_from_slice(b"OK");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Warning,
                length: 2,
            }
            .encode(),
        );
        buf.extend_from_slice(b"hm");
        let error_header_offset = buf.len();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Error,
                length: 5,
            }
            .encode(),
        );
        buf.extend_from_slice(b"BOOM!");
        let consumed_at_terminal = buf.len();
        // These MUST NOT be touched.
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 6,
            }
            .encode(),
        );
        buf.extend_from_slice(b"AFTER!");

        let report = reassemble_until_terminal(&buf).unwrap();
        assert_eq!(report.app_stream, b"OK");
        assert_eq!(report.events.len(), 1);
        assert!(matches!(
            &report.events[0],
            crate::aerorsync::events::AerorsyncEvent::Warning { .. }
        ));
        assert!(matches!(
            report.terminal.as_ref().unwrap(),
            crate::aerorsync::events::AerorsyncEvent::Error { message } if message == "BOOM!"
        ));
        // 3 frames consumed: Data, Warning, Error (NOT the trailing Data).
        assert_eq!(report.frames_consumed, 3);
        assert_eq!(report.consumed_bytes, consumed_at_terminal);
        assert!(consumed_at_terminal > error_header_offset);
        assert!(consumed_at_terminal < buf.len());
    }

    #[test]
    fn reassemble_until_terminal_full_pass_when_no_terminal_present() {
        // No terminal frame -> terminal: None, consumed_bytes == buf.len(),
        // every event in `events` (warnings, info, etc.).
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 2,
            }
            .encode(),
        );
        buf.extend_from_slice(b"AB");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Warning,
                length: 1,
            }
            .encode(),
        );
        buf.extend_from_slice(b"!");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::IoError,
                length: 4,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);

        let report = reassemble_until_terminal(&buf).unwrap();
        assert_eq!(report.app_stream, b"AB");
        assert_eq!(report.events.len(), 2);
        assert!(report.terminal.is_none());
        assert_eq!(report.consumed_bytes, buf.len());
    }

    #[test]
    fn reassemble_until_terminal_bail_on_error_exit_with_nonzero_code() {
        // ErrorExit semantics: code > 0 is terminal. Pinned vs
        // events::is_terminal source-of-truth.
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 1,
            }
            .encode(),
        );
        buf.extend_from_slice(b"x");
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::ErrorExit,
                length: 4,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0x17, 0x00, 0x00, 0x00]); // 23 = RERR_PARTIAL

        let report = reassemble_until_terminal(&buf).unwrap();
        assert!(matches!(
            report.terminal.as_ref().unwrap(),
            crate::aerorsync::events::AerorsyncEvent::ErrorExit { code: Some(23) }
        ));
    }

    #[test]
    fn reassemble_until_terminal_does_not_bail_on_error_exit_zero() {
        // ErrorExit with code 0 (cleanup signal) is NOT terminal. Pinned
        // by the same dual-payload rules in events::classify_oob_frame.
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::ErrorExit,
                length: 0,
            }
            .encode(),
        );
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 3,
            }
            .encode(),
        );
        buf.extend_from_slice(b"OK!");

        let report = reassemble_until_terminal(&buf).unwrap();
        assert!(report.terminal.is_none());
        assert_eq!(report.app_stream, b"OK!");
    }

    #[test]
    fn classified_reassembly_propagates_demux_errors_verbatim() {
        // A truncated header inside reassemble_with_events / _until_terminal
        // surfaces the same `RealWireError::TruncatedBuffer` the legacy
        // path would. No silent recovery, no partial classification.
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &MuxHeader {
                tag: MuxTag::Data,
                length: 5,
            }
            .encode(),
        );
        buf.extend_from_slice(&[0xAA, 0xBB]); // short
        let err1 = reassemble_with_events(&buf).unwrap_err();
        let err2 = reassemble_until_terminal(&buf).unwrap_err();
        assert!(matches!(
            err1,
            RealWireError::TruncatedBuffer {
                at: "mux_payload",
                ..
            }
        ));
        assert!(matches!(
            err2,
            RealWireError::TruncatedBuffer {
                at: "mux_payload",
                ..
            }
        ));
    }

    // -------------------------------------------------------------------------
    // Varint / varlong primitives (S8d)
    //
    // Golden pairs derived from rsync 3.2.7 `io.c::write_varint`. Encoder
    // emits `b[0..cnt]` where cnt is the index of the topmost non-zero
    // byte in the LE layout (stored at b[1..5]) plus one extra when the
    // topmost byte would collide with the marker bits.
    // -------------------------------------------------------------------------

    #[test]
    fn varint_round_trip_golden_pairs() {
        let golden: &[(i32, &[u8])] = &[
            (0, &[0x00]),
            (1, &[0x01]),
            (127, &[0x7F]),
            (128, &[0x80, 0x80]),
            (255, &[0x80, 0xFF]),
            (256, &[0x81, 0x00]),
            (1024, &[0x84, 0x00]),
            (65_535, &[0xC0, 0xFF, 0xFF]),
            (65_536, &[0xC1, 0x00, 0x00]),
            (262_144, &[0xC4, 0x00, 0x00]),
            (i32::MAX, &[0xF0, 0xFF, 0xFF, 0xFF, 0x7F]),
        ];
        for &(value, bytes) in golden {
            let encoded = encode_varint(value);
            assert_eq!(encoded.as_slice(), bytes, "encode_varint({value}) mismatch");
            let (decoded, consumed) = decode_varint(bytes).unwrap();
            assert_eq!(decoded as i32, value, "decode_varint({bytes:?}) mismatch");
            assert_eq!(consumed, bytes.len(), "varint consumed {value}");
        }
    }

    #[test]
    fn varint_decodes_negative_i32_via_sign_extension() {
        let encoded = encode_varint(-1);
        // -1 LE is [0xFF; 4]; topmost byte is 0xFF >= 0x10 so cnt
        // extends to 5. First byte = ~(0x10 - 1) = 0xF0.
        assert_eq!(encoded, vec![0xF0, 0xFF, 0xFF, 0xFF, 0xFF]);
        let (decoded, _) = decode_varint(&encoded).unwrap();
        assert_eq!(decoded as i32, -1);
    }

    #[test]
    fn varint_empty_buffer_is_truncated() {
        let err = decode_varint(&[]).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::TruncatedBuffer {
                at: "varint_first_byte",
                ..
            }
        ));
    }

    #[test]
    fn varint_truncated_payload() {
        // 0xC0 claims 2 extras but we only give 1.
        let err = decode_varint(&[0xC0, 0x01]).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::TruncatedBuffer {
                at: "varint_payload",
                ..
            }
        ));
    }

    #[test]
    fn varint_overflow_rejected() {
        // 0xFE has extra=5 per INT_BYTE_EXTRA; int32 can carry at most 4.
        let err = decode_varint(&[0xFE, 0, 0, 0, 0, 0]).unwrap_err();
        assert!(matches!(err, RealWireError::VarintOverflow { .. }));
    }

    #[test]
    fn varlong_round_trip_size_min_bytes_3() {
        // Golden for file-size field: size = 262_144 with min_bytes = 3.
        // cnt lands at 3 (the topmost non-zero byte of the LE layout) and
        // is equal to min_bytes, so no marker bit is set.
        let encoded = encode_varlong(262_144, 3);
        assert_eq!(encoded, vec![0x04, 0x00, 0x00]);
        let (decoded, consumed) = decode_varlong(&encoded, 3).unwrap();
        assert_eq!(decoded, 262_144);
        assert_eq!(consumed, 3);
    }

    #[test]
    fn varlong_round_trip_mtime_min_bytes_4() {
        // A plausible mtime from the frozen oracle (bytes 75..79 of the
        // upload client-to-server stream, after reassembly).
        let mtime: i64 = 0x69E2_7F58;
        let encoded = encode_varlong(mtime, 4);
        // Single-byte-first-byte path: cnt == 4 == min_bytes. Result is
        // [topmost_byte, b[1], b[2], b[3]] with no marker.
        assert_eq!(encoded, vec![0x69, 0x58, 0x7F, 0xE2]);
        let (decoded, consumed) = decode_varlong(&encoded, 4).unwrap();
        assert_eq!(decoded, mtime);
        assert_eq!(consumed, 4);
    }

    #[test]
    fn varlong_extends_when_value_exceeds_min_bytes_floor() {
        // 2^40 + 1 requires 6 bytes total on wire with min_bytes=4.
        let value: i64 = (1i64 << 40) + 1;
        let encoded = encode_varlong(value, 4);
        let (decoded, consumed) = decode_varlong(&encoded, 4).unwrap();
        assert_eq!(decoded, value);
        assert_eq!(consumed, encoded.len());
        assert!(
            encoded.len() >= 5,
            "value 2^40 + 1 must take at least 5 bytes under min_bytes=4"
        );
    }

    #[test]
    fn varlong_full_width_values_match_rsync_bytes() {
        // Expected bytes from `io.c::write_varlong`, emulated with C `int`
        // arithmetic; the same emulation gives the measured mtime
        // `65 00 f1 53` for 1_700_000_000 (B0 evidence, section 2).
        let cases: [(i64, u8, &[u8]); 7] = [
            (1 << 56, 3, &[0xf9, 0, 0, 0, 0, 0, 0, 0]),
            (
                (1 << 56) - 1,
                3,
                &[0xf8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            ),
            (
                i64::MAX,
                3,
                &[0xfc, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
            ),
            (
                -1,
                3,
                &[0xfc, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            ),
            (1 << 56, 4, &[0xf1, 0, 0, 0, 0, 0, 0, 0]),
            (
                i64::MAX,
                4,
                &[0xf8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
            ),
            (1_700_000_000, 4, &[0x65, 0x00, 0xf1, 0x53]),
        ];
        for (value, min_bytes, expected) in cases {
            let encoded = encode_varlong(value, min_bytes);
            assert_eq!(encoded, expected, "encode {value} min {min_bytes}");
            let (decoded, consumed) = decode_varlong(&encoded, min_bytes).unwrap();
            assert_eq!(
                (decoded, consumed),
                (value, expected.len()),
                "decode {value}"
            );
        }
    }

    #[test]
    fn varlong_truncated_min_bytes() {
        let err = decode_varlong(&[0x01, 0x02], 3).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::TruncatedBuffer {
                at: "varlong_min_bytes",
                ..
            }
        ));
    }

    // -------------------------------------------------------------------------
    // File-list entry decoder (S8d)
    // -------------------------------------------------------------------------

    fn frozen_oracle_opts() -> FileListDecodeOptions {
        FileListDecodeOptions::frozen_oracle_default()
    }

    /// Codec state whose previous entry on the wire is `name`, every
    /// other field at rsync's zero start.
    fn state_after_name(name: &str) -> FileListCodecState {
        FileListCodecState {
            name: Some(name.as_bytes().to_vec()),
            ..FileListCodecState::new()
        }
    }

    #[test]
    fn decode_file_list_entry_happy_path_varint_flags() {
        // Hand-assembled entry matching the frozen oracle's layout:
        // flags varint carrying USER_NAME_FOLLOWS|GROUP_NAME_FOLLOWS|
        // MOD_NSEC, name "sample.bin" (10 bytes), size 262_144,
        // mtime 0x69E2_7F58, nsec 958_829_505, mode 0o100_664 (0x81B4),
        // uid 1000 + "axpnet", gid 1000 + "axpnet", 16-byte checksum.
        let mut buf: Vec<u8> = Vec::new();
        let flags = XMIT_USER_NAME_FOLLOWS | XMIT_GROUP_NAME_FOLLOWS | XMIT_MOD_NSEC;
        buf.extend_from_slice(&encode_varint(flags as i32));
        buf.push(10); // l2 (name length, classic byte because !XMIT_LONG_NAME)
        buf.extend_from_slice(b"sample.bin");
        buf.extend_from_slice(&encode_varlong(262_144, 3));
        buf.extend_from_slice(&encode_varlong(0x69E2_7F58, 4));
        buf.extend_from_slice(&encode_varint(958_829_505));
        buf.extend_from_slice(&0x81B4u32.to_le_bytes());
        buf.extend_from_slice(&encode_varint(1000));
        buf.push(6);
        buf.extend_from_slice(b"axpnet");
        buf.extend_from_slice(&encode_varint(1000));
        buf.push(6);
        buf.extend_from_slice(b"axpnet");
        buf.extend_from_slice(&[0xAA; 16]); // xxh128 checksum

        let opts = frozen_oracle_opts();
        let (outcome, consumed) =
            decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()).unwrap();
        assert_eq!(consumed, buf.len());
        let entry = match outcome {
            FileListDecodeOutcome::Entry(e) => e,
            _ => panic!("expected Entry, got {outcome:?}"),
        };
        assert_eq!(entry.path, b"sample.bin");
        assert_eq!(entry.size, 262_144);
        assert_eq!(entry.mtime, 0x69E2_7F58);
        assert_eq!(entry.mtime_nsec, Some(958_829_505));
        assert_eq!(entry.mode, 0x81B4);
        assert_eq!(entry.uid, Some(1000));
        assert_eq!(entry.uid_name.as_deref(), Some("axpnet"));
        assert_eq!(entry.gid, Some(1000));
        assert_eq!(entry.gid_name.as_deref(), Some("axpnet"));
        assert_eq!(entry.checksum.len(), 16);
        assert!(entry.checksum.iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn decode_file_list_entry_recognises_terminator_varint_zero() {
        let opts = frozen_oracle_opts();
        // B.2 fix: terminator in varint mode is 2 bytes (flags varint(0) +
        // io_error count varint(0)) per write_end_of_flist semantics.
        let buf = [0x00u8, 0x00u8];
        let (outcome, consumed) =
            decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()).unwrap();
        assert_eq!(consumed, 2);
        assert_eq!(outcome, FileListDecodeOutcome::EndOfList { io_error: 0 });
    }

    #[test]
    fn decode_file_list_entry_classic_flags_mode_single_byte() {
        // Classic encoding (xfer_flags_as_varint=false) with no flags
        // requiring a high byte. Entry: "A.txt" (5), size 7, mtime 100,
        // mode 0644, no uid/gid, no checksum. A bare 0x00 would be the
        // terminator, so we set XMIT_TOP_DIR to get a non-zero flag byte.
        let single_byte_flags: u8 = XMIT_TOP_DIR as u8;
        let mut buf: Vec<u8> = Vec::new();
        buf.push(single_byte_flags);
        buf.push(5); // name length
        buf.extend_from_slice(b"A.txt");
        buf.extend_from_slice(&encode_varlong(7, 3));
        buf.extend_from_slice(&encode_varlong(100, 4));
        buf.extend_from_slice(&0o100_644u32.to_le_bytes());

        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: false,
            always_checksum: false,
            csum_len: 0,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let (outcome, consumed) =
            decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()).unwrap();
        assert_eq!(consumed, buf.len());
        let entry = match outcome {
            FileListDecodeOutcome::Entry(e) => e,
            _ => panic!("expected Entry"),
        };
        assert_eq!(entry.path, b"A.txt");
        assert_eq!(entry.size, 7);
        assert_eq!(entry.mtime, 100);
        assert_eq!(entry.mode, 0o100_644);
        assert_eq!(entry.uid, None);
        assert_eq!(entry.gid, None);
        assert!(entry.checksum.is_empty());
    }

    #[test]
    fn decode_file_list_entry_classic_flags_uses_ext_byte_when_bit_set() {
        // XMIT_EXTENDED_FLAGS signals a high byte follows. Use MOD_NSEC
        // (bit 13 = 0x2000) so the high byte carries 0x20.
        let mut buf: Vec<u8> = Vec::new();
        let flags_lo = XMIT_EXTENDED_FLAGS as u8 | XMIT_TOP_DIR as u8;
        buf.push(flags_lo);
        buf.push(0x20); // high byte: only XMIT_MOD_NSEC (0x2000 >> 8 = 0x20)
        buf.push(1);
        buf.extend_from_slice(b"x");
        buf.extend_from_slice(&encode_varlong(1, 3));
        buf.extend_from_slice(&encode_varlong(0, 4));
        buf.extend_from_slice(&encode_varint(42));
        buf.extend_from_slice(&0o100_600u32.to_le_bytes());

        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: false,
            always_checksum: false,
            csum_len: 0,
            preserve_uid: false,
            preserve_gid: false,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let (outcome, _) =
            decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()).unwrap();
        let entry = match outcome {
            FileListDecodeOutcome::Entry(e) => e,
            _ => panic!("expected Entry"),
        };
        assert_eq!(entry.path, b"x");
        assert_eq!(entry.mtime_nsec, Some(42));
        assert_eq!(
            entry.flags & XMIT_MOD_NSEC,
            XMIT_MOD_NSEC,
            "high byte must land in the returned flags"
        );
    }

    #[test]
    fn decode_file_list_entry_same_name_without_previous_errors() {
        let mut buf: Vec<u8> = Vec::new();
        // varint flags with XMIT_SAME_NAME set, l1 = 3: and no
        // previous name in the codec state.
        let flags = XMIT_SAME_NAME;
        buf.extend_from_slice(&encode_varint(flags as i32));
        buf.push(3); // l1

        let opts = frozen_oracle_opts();
        let err = decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()).unwrap_err();
        assert!(matches!(err, RealWireError::SameNameWithoutPrevious));
    }

    #[test]
    fn decode_file_list_entry_same_name_reuses_previous_prefix() {
        let mut buf: Vec<u8> = Vec::new();
        let flags =
            XMIT_SAME_NAME | XMIT_SAME_UID | XMIT_SAME_GID | XMIT_SAME_TIME | XMIT_SAME_MODE;
        buf.extend_from_slice(&encode_varint(flags as i32));
        buf.push(4); // l1: reuse "/tmp" prefix
        buf.push(3); // l2: " .a"
        buf.extend_from_slice(b"/.a");
        buf.extend_from_slice(&encode_varlong(0, 3)); // size 0

        let opts = FileListDecodeOptions {
            protocol: 32,
            xfer_flags_as_varint: true,
            always_checksum: false,
            csum_len: 0,
            preserve_uid: true,
            preserve_gid: true,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let (outcome, _consumed) =
            decode_file_list_entry(&buf, &opts, &mut state_after_name("/tmp")).unwrap();
        let entry = match outcome {
            FileListDecodeOutcome::Entry(e) => e,
            _ => panic!("expected Entry"),
        };
        assert_eq!(entry.path, b"/tmp/.a");
        assert_eq!(entry.size, 0);
    }

    // -------------------------------------------------------------------------
    // Sinergia 8e: ndx / item_flags / sum_head / sum_block
    // -------------------------------------------------------------------------

    #[test]
    fn decode_ndx_single_byte_positive_form_round_trips() {
        // Fresh state: prev_positive=-1. Single-byte diff=2 encodes ndx=1.
        let mut enc_state = NdxState::new();
        let bytes = encode_ndx(1, &mut enc_state);
        assert_eq!(bytes, vec![0x02]);

        let mut dec_state = NdxState::new();
        let (ndx, consumed) = decode_ndx(&bytes, &mut dec_state).unwrap();
        assert_eq!(ndx, 1);
        assert_eq!(consumed, 1);
        assert_eq!(dec_state.prev_positive(), 1);
    }

    #[test]
    fn decode_ndx_three_byte_form_encodes_medium_diff() {
        // diff > 0x7FFF forces 5-byte form; diff in [254, 0x7FFF] uses 3-byte.
        // Start at -1, send ndx=300: diff=301 → 3-byte form.
        let mut enc_state = NdxState::new();
        let bytes = encode_ndx(300, &mut enc_state);
        assert_eq!(bytes[0], 0xFE);
        assert_eq!(bytes.len(), 3);
        // diff=301 = 0x012D → hi=0x01, lo=0x2D.
        assert_eq!(bytes[1], 0x01);
        assert_eq!(bytes[2], 0x2D);

        let mut dec_state = NdxState::new();
        let (ndx, consumed) = decode_ndx(&bytes, &mut dec_state).unwrap();
        assert_eq!(ndx, 300);
        assert_eq!(consumed, 3);
        assert_eq!(dec_state.prev_positive(), 300);
    }

    #[test]
    fn decode_ndx_five_byte_form_encodes_large_absolute() {
        // ndx = 0x12345 requires 5-byte form from baseline -1 (diff > 0x7FFF).
        let mut enc_state = NdxState::new();
        let target: i32 = 0x12345;
        let bytes = encode_ndx(target, &mut enc_state);
        assert_eq!(bytes[0], 0xFE);
        assert_eq!(bytes.len(), 5);
        // 5-byte form encodes abs, not diff: b[1] = (abs>>24)|0x80 = 0x80.
        assert_eq!(bytes[1], 0x80);
        assert_eq!(bytes[2], (target & 0xFF) as u8);
        assert_eq!(bytes[3], ((target >> 8) & 0xFF) as u8);
        assert_eq!(bytes[4], ((target >> 16) & 0xFF) as u8);

        let mut dec_state = NdxState::new();
        let (ndx, consumed) = decode_ndx(&bytes, &mut dec_state).unwrap();
        assert_eq!(ndx, target);
        assert_eq!(consumed, 5);
    }

    #[test]
    fn decode_ndx_negative_prefix_matches_write_ndx_for_flist_eof() {
        // NDX_FLIST_EOF (-2) from a fresh state: prefix 0xFF, then diff=1
        // against prev_negative=1 (abs=2, diff=2-1=1 → single byte).
        let mut enc_state = NdxState::new();
        let bytes = encode_ndx(NDX_FLIST_EOF, &mut enc_state);
        assert_eq!(bytes, vec![0xFF, 0x01]);

        let mut dec_state = NdxState::new();
        let (ndx, consumed) = decode_ndx(&bytes, &mut dec_state).unwrap();
        assert_eq!(ndx, NDX_FLIST_EOF);
        assert_eq!(consumed, 2);
        assert_eq!(dec_state.prev_negative(), 2);
    }

    #[test]
    fn decode_ndx_done_marker_is_single_zero_byte_no_state_change() {
        // NDX_DONE is written as a single 0 byte with neither baseline
        // touched (matching `io.c::read_ndx`).
        let mut enc_state = NdxState::new();
        let bytes = encode_ndx(NDX_DONE, &mut enc_state);
        assert_eq!(bytes, vec![0x00]);
        assert_eq!(enc_state.prev_positive(), -1);
        assert_eq!(enc_state.prev_negative(), 1);

        let mut dec_state = NdxState::new();
        let (ndx, consumed) = decode_ndx(&bytes, &mut dec_state).unwrap();
        assert_eq!(ndx, NDX_DONE);
        assert_eq!(consumed, 1);
        assert_eq!(dec_state.prev_positive(), -1);
        assert_eq!(dec_state.prev_negative(), 1);
    }

    #[test]
    fn decode_item_flags_round_trips_known_bits() {
        // ITEM_TRANSFER | ITEM_REPORT_CHANGE = 0x8002: the flag profile
        // observed at the start of every per-file header in the frozen
        // oracle (both upload and download directions).
        let iflags = 0x8002u16;
        let enc = encode_item_flags(iflags);
        assert_eq!(enc, [0x02, 0x80]);
        let (dec, consumed) = decode_item_flags(&enc).unwrap();
        assert_eq!(dec, iflags);
        assert_eq!(consumed, 2);
    }

    #[test]
    fn decode_item_flags_truncated_buffer() {
        let err = decode_item_flags(&[0x02]).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::TruncatedBuffer {
                at: "item_flags",
                ..
            }
        ));
    }

    #[test]
    fn decode_sum_head_accepts_frozen_oracle_profile() {
        // The exact 16 bytes that follow the per-file header in the frozen
        // upload server->client stream: count=375, blength=700,
        // s2length=2 (truncated), remainder=344.
        let bytes: [u8; 16] = [
            0x77, 0x01, 0x00, 0x00, // count = 375
            0xBC, 0x02, 0x00, 0x00, // blength = 700
            0x02, 0x00, 0x00, 0x00, // s2length = 2
            0x58, 0x01, 0x00, 0x00, // remainder = 344
        ];
        let (head, consumed) = decode_sum_head(&bytes).unwrap();
        assert_eq!(consumed, 16);
        assert_eq!(head.count, 375);
        assert_eq!(head.block_length, 700);
        assert_eq!(head.checksum_length, 2);
        assert_eq!(head.remainder_length, 344);
        // Encoder parity.
        assert_eq!(encode_sum_head(&head), bytes);
    }

    #[test]
    fn decode_sum_head_rejects_blength_above_max_block_size() {
        let bad = SumHead {
            count: 1,
            block_length: SUM_HEAD_MAX_BLOCK_LEN_PROTO30PLUS + 1,
            checksum_length: 16,
            remainder_length: 0,
        };
        let bytes = encode_sum_head(&bad);
        let err = decode_sum_head(&bytes).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::SumHeadFieldOutOfRange {
                field: "block_length",
                ..
            }
        ));
    }

    #[test]
    fn decode_sum_head_rejects_remainder_exceeding_blength() {
        let bad = SumHead {
            count: 1,
            block_length: 100,
            checksum_length: 16,
            remainder_length: 200,
        };
        let bytes = encode_sum_head(&bad);
        let err = decode_sum_head(&bytes).unwrap_err();
        assert!(matches!(
            err,
            RealWireError::SumHeadFieldOutOfRange {
                field: "remainder_length",
                ..
            }
        ));
    }

    #[test]
    fn decode_sum_block_with_truncated_strong_len_two() {
        // rsync truncates the strong checksum to save bandwidth when the
        // block count is small. s2length=2 is what the frozen oracle uses.
        let buf: &[u8] = &[
            0xAB, 0xCD, 0xEF, 0x01, // rolling LE = 0x01EFCDAB
            0x42, 0x99, // strong (2 bytes)
            0xFF, // extra byte past the block: must not be consumed
        ];
        let (block, consumed) = decode_sum_block(buf, 2).unwrap();
        assert_eq!(consumed, 6);
        assert_eq!(block.rolling, 0x01EF_CDAB);
        assert_eq!(block.strong, vec![0x42, 0x99]);
    }

    #[test]
    fn decode_sum_block_truncation_reports_needed_vs_available() {
        let buf: &[u8] = &[0x00, 0x00, 0x00, 0x00, 0x01]; // 4 rolling + 1 strong
        let err = decode_sum_block(buf, 16).unwrap_err();
        let (needed, available) = match err {
            RealWireError::TruncatedBuffer {
                needed, available, ..
            } => (needed, available),
            other => panic!("unexpected error variant: {other:?}"),
        };
        assert_eq!(needed, 20);
        assert_eq!(available, 5);
    }

    // S8e hardening: edge cases surfaced while reading `io.c::write_ndx`
    // against `io.c::read_ndx`. Not on the frozen oracle's happy path but
    // they pin the decoder's contract so future changes can't drift.

    #[test]
    fn encode_ndx_diff_zero_uses_three_byte_form_per_rsync_comment() {
        // rsync comment: "A diff of 254 - 32767 or 0 is sent as a 0xFE +
        // a two-byte diff". Re-emitting the same ndx yields diff=0 and
        // must land in the 3-byte form with both diff bytes zero.
        let mut state = NdxState::new();
        // First call sets prev_positive = 7 (diff=8 from baseline -1).
        let _ = encode_ndx(7, &mut state);
        assert_eq!(state.prev_positive(), 7);
        // Second call: diff = 7 - 7 = 0 → 3-byte form `FE 00 00`.
        let bytes = encode_ndx(7, &mut state);
        assert_eq!(bytes, vec![0xFE, 0x00, 0x00]);

        // And decode must round-trip back to 7 without mutating the
        // baseline (the value is already there).
        let mut dec_state = NdxState::new();
        let _ = encode_ndx(7, &mut dec_state); // bring decoder baseline to 7
        let (ndx, consumed) = decode_ndx(&bytes, &mut dec_state).unwrap();
        assert_eq!(ndx, 7);
        assert_eq!(consumed, 3);
        assert_eq!(dec_state.prev_positive(), 7);
    }

    #[test]
    fn decode_ndx_ff_zero_sequence_returns_negated_baseline() {
        // `FF 00` is not a sequence rsync ever emits (NDX_DONE is the
        // unprefixed 0x00), but the decoder's contract when faced with
        // it is "single-byte diff 0 on the negative baseline". Pin the
        // observable outcome so a refactor that accidentally short-circuits
        // on `buf[1] == 0` inside the negative branch can't slip past.
        let mut state = NdxState::new();
        let (ndx, consumed) = decode_ndx(&[0xFF, 0x00], &mut state).unwrap();
        // Fresh negative baseline is 1, diff=0 → num=1, return -1.
        assert_eq!(ndx, -1);
        assert_eq!(consumed, 2);
        // prev_negative is unchanged (still 1, set by the finalize step).
        assert_eq!(state.prev_negative(), 1);
        // prev_positive is untouched.
        assert_eq!(state.prev_positive(), -1);
    }

    // -------------------------------------------------------------------------
    // Sezione 7: delta instruction stream
    // -------------------------------------------------------------------------

    #[test]
    fn decode_delta_op_end_flag_returns_sentinel_without_state_change() {
        let mut state = DeltaStreamState::new();
        let (outcome, consumed) = decode_delta_op(&[TOKEN_END_FLAG], &mut state).unwrap();
        assert_eq!(outcome, DeltaOpOutcome::EndFlag);
        assert_eq!(consumed, 1);
        // END_FLAG never updates last_run_end.
        assert_eq!(state.last_run_end(), 0);
    }

    #[test]
    fn decode_delta_op_tokenrun_rel_matches_frozen_oracle_header() {
        // The first record the sender emits on the frozen upload client
        // stream is `C0 0A 00`: TOKENRUN_REL with rel=0, extra-run=10.
        // With fresh state (last_run_end=0) this resolves to
        // CopyRun { start=0, run=11 } and advances last_run_end to 10.
        let mut state = DeltaStreamState::new();
        let (outcome, consumed) = decode_delta_op(&[0xC0, 0x0A, 0x00], &mut state).unwrap();
        assert_eq!(
            outcome,
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 11,
            })
        );
        assert_eq!(consumed, 3);
        assert_eq!(state.last_run_end(), 10);
    }

    #[test]
    fn decode_delta_op_token_rel_advances_last_run_end_to_token() {
        // TOKEN_REL with rel=5 after last_run_end=10 → start=15, run=1,
        // last_run_end advances to 15.
        let mut state = DeltaStreamState { last_run_end: 10 };
        let tag = TOKEN_REL | 5;
        let (outcome, consumed) = decode_delta_op(&[tag], &mut state).unwrap();
        assert_eq!(
            outcome,
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: 15,
                run_length: 1,
            })
        );
        assert_eq!(consumed, 1);
        assert_eq!(state.last_run_end(), 15);
    }

    #[test]
    fn decode_delta_op_deflated_data_parses_len_and_payload() {
        // `41 1D 28 B5 2F FD ... (285 bytes total payload)`: frozen oracle
        // shape for the first LITERAL. hi6=1, lo8=0x1D → len=285.
        let mut payload_bytes: Vec<u8> = vec![0x41, 0x1D];
        // Fabricate a deterministic 285-byte payload (content doesn't matter
        // here: the decoder returns it opaque).
        payload_bytes.extend((0..285u16).map(|i| (i & 0xFF) as u8));

        let mut state = DeltaStreamState::new();
        let (outcome, consumed) = decode_delta_op(&payload_bytes, &mut state).unwrap();

        match outcome {
            DeltaOpOutcome::Op(DeltaOp::Literal { compressed_payload }) => {
                assert_eq!(compressed_payload.len(), 285);
                assert_eq!(compressed_payload[0], 0); // first byte of fabricated payload
                assert_eq!(compressed_payload[255], 0xFF);
                assert_eq!(compressed_payload[256], 0); // wraps on our counter
            }
            other => panic!("expected Literal, got {:?}", other),
        }
        assert_eq!(consumed, 2 + 285);
        // Literals do not mutate last_run_end.
        assert_eq!(state.last_run_end(), 0);
    }

    #[test]
    fn decode_delta_op_deflated_data_zero_length_is_an_empty_literal() {
        // Stock rsync 3.2.7 writes `40 00` on a zstd flush with no
        // pending output (`token.c:755-762`). The record consumes its
        // two header bytes and nothing else.
        let mut state = DeltaStreamState::new();
        let (outcome, consumed) = decode_delta_op(&[0x40, 0x00, 0xFF], &mut state).unwrap();
        assert_eq!(consumed, 2);
        match outcome {
            DeltaOpOutcome::Op(DeltaOp::Literal { compressed_payload }) => {
                assert!(compressed_payload.is_empty());
            }
            other => panic!("expected an empty Literal, got {:?}", other),
        }
        assert_eq!(state.last_run_end(), 0);
    }

    #[test]
    fn decode_delta_op_deflated_payload_truncation_reports_needed() {
        // Declare len=10 but supply only 3 payload bytes.
        let mut state = DeltaStreamState::new();
        let err = decode_delta_op(&[0x40, 0x0A, 0x11, 0x22, 0x33], &mut state).unwrap_err();
        match err {
            RealWireError::DeltaTokenTruncated {
                at,
                needed,
                available,
            } => {
                assert_eq!(at, "deflated_payload");
                assert_eq!(needed, 10);
                assert_eq!(available, 3);
            }
            other => panic!("unexpected error: {:?}", other),
        }
    }

    #[test]
    fn decode_delta_op_tokenrun_long_uses_absolute_index() {
        // TOKENRUN_LONG (0x21) + int32 LE absolute + u16 LE extra-run
        // token_index = 0x0001_1223 = 70179, extra-run = 0x0005.
        let mut state = DeltaStreamState::new();
        let wire = [0x21, 0x23, 0x12, 0x01, 0x00, 0x05, 0x00];
        let (outcome, consumed) = decode_delta_op(&wire, &mut state).unwrap();
        assert_eq!(
            outcome,
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: 70_179,
                run_length: 6,
            })
        );
        assert_eq!(consumed, 7);
        // last_run_end = start + extra-run
        assert_eq!(state.last_run_end(), 70_184);
    }

    #[test]
    fn decode_delta_op_token_long_uses_absolute_index_single_block() {
        let mut state = DeltaStreamState::new();
        let wire = [0x20, 0x2A, 0x00, 0x00, 0x00]; // token_index = 42
        let (outcome, consumed) = decode_delta_op(&wire, &mut state).unwrap();
        assert_eq!(
            outcome,
            DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index: 42,
                run_length: 1,
            })
        );
        assert_eq!(consumed, 5);
        assert_eq!(state.last_run_end(), 42);
    }

    /// Codex L2 review 3524, finding 3: the stock sender closes a run at
    /// 65536 blocks (`token.c:384`, `token >= run_start + 65536`), so a
    /// TOKENRUN record with extra 65535 is valid and carries 65536
    /// blocks. A `u16` run length saturated it to 65535 and silently
    /// dropped the last block of every full run.
    #[test]
    fn decode_delta_op_full_run_of_65536_blocks_keeps_every_block() {
        for wire in [
            // TOKENRUN_REL, rel 0, extra 65535
            vec![0xC0u8, 0xFF, 0xFF],
            // TOKENRUN_LONG, index 0, extra 65535
            vec![0x21u8, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF],
        ] {
            let mut state = DeltaStreamState::new();
            let (outcome, consumed) = decode_delta_op(&wire, &mut state).unwrap();
            assert_eq!(consumed, wire.len());
            let DeltaOpOutcome::Op(DeltaOp::CopyRun {
                start_token_index,
                run_length,
            }) = outcome
            else {
                panic!("expected a CopyRun, got {outcome:?}");
            };
            assert_eq!(start_token_index, 0);
            assert_eq!(u64::from(run_length), 65_536, "wire {wire:02X?}");
            assert_eq!(state.last_run_end(), 65_535);
        }
    }

    #[test]
    fn decode_delta_op_empty_buffer_truncates_at_tag() {
        let mut state = DeltaStreamState::new();
        let err = decode_delta_op(&[], &mut state).unwrap_err();
        match err {
            RealWireError::DeltaTokenTruncated {
                at,
                needed,
                available,
            } => {
                assert_eq!(at, "tag");
                assert_eq!(needed, 1);
                assert_eq!(available, 0);
            }
            other => panic!("unexpected error: {:?}", other),
        }
    }

    #[test]
    fn decode_delta_op_tokenrun_rel_truncated_body_is_rejected() {
        let mut state = DeltaStreamState::new();
        // TOKENRUN_REL tag with only one following byte (needs two for
        // the u16 extra-run count).
        let err = decode_delta_op(&[0xC0, 0x05], &mut state).unwrap_err();
        match err {
            RealWireError::DeltaTokenTruncated {
                at,
                needed,
                available,
            } => {
                assert_eq!(at, "tokenrun_rel");
                assert_eq!(needed, 3);
                assert_eq!(available, 2);
            }
            other => panic!("unexpected error: {:?}", other),
        }
        // State must NOT have been mutated on error.
        assert_eq!(state.last_run_end(), 0);
    }

    #[test]
    fn decode_delta_stream_iterates_and_captures_file_checksum() {
        // Fabricated short stream: TOKENRUN_REL rel=0 extra-run=3, then
        // TOKEN_REL rel=1 (next single block match), then END_FLAG,
        // then a 4-byte file checksum.
        let mut wire: Vec<u8> = Vec::new();
        wire.extend_from_slice(&[0xC0, 0x03, 0x00]); // run of 4 @ 0
        wire.push(TOKEN_REL | 1); // rel=1 single match → start=4
        wire.push(TOKEN_END_FLAG);
        wire.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

        let (report, consumed) = decode_delta_stream(&wire, 4, Some(10)).unwrap();
        assert_eq!(report.ops.len(), 2);
        assert_eq!(
            report.ops[0],
            DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 4
            }
        );
        assert_eq!(
            report.ops[1],
            DeltaOp::CopyRun {
                start_token_index: 4,
                run_length: 1
            }
        );
        assert_eq!(report.file_checksum, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(consumed, 3 + 1 + 1 + 4);
    }

    #[test]
    fn decode_delta_stream_rejects_copy_past_sum_head_count() {
        // A run that ends at 11 with sum_head.count=10 must be rejected.
        let wire = [0xC0, 0x0B, 0x00, TOKEN_END_FLAG];
        let err = decode_delta_stream(&wire, 0, Some(10)).unwrap_err();
        match err {
            RealWireError::DeltaTokenOutOfRange {
                token_index,
                block_count,
            } => {
                assert_eq!(token_index, 0);
                assert_eq!(block_count, 10);
            }
            other => panic!("unexpected error: {:?}", other),
        }
    }

    #[test]
    fn decode_delta_stream_accepts_exact_count_boundary() {
        // Boundary: run of 10 starting at 0 with sum_head.count=10 is
        // valid (ends exactly at count). One past that (end=11) was
        // rejected by the previous test.
        let wire = [0xC0, 0x09, 0x00, TOKEN_END_FLAG];
        let (report, consumed) = decode_delta_stream(&wire, 0, Some(10)).unwrap();
        assert_eq!(report.ops.len(), 1);
        assert_eq!(consumed, 4);
    }

    #[test]
    fn decode_delta_stream_empty_deltas_still_reads_file_checksum() {
        // Stream with only END_FLAG + 16-byte checksum. rsync may emit
        // this when every block matches AND nothing is literal: a
        // pathological case that pins the "zero ops" code path.
        let mut wire = vec![TOKEN_END_FLAG];
        wire.extend_from_slice(&[0xAB; 16]);
        let (report, consumed) = decode_delta_stream(&wire, 16, None).unwrap();
        assert!(report.ops.is_empty());
        assert_eq!(report.file_checksum, vec![0xAB; 16]);
        assert_eq!(consumed, 1 + 16);
    }

    /// CLAUDE-AV-B3-18: an xxh64/xxh3 delta trailer is exactly 8 bytes.
    /// The same complete wire buffer must decode at the negotiated width
    /// and remain truncated under the historical hardcoded width.
    #[test]
    fn decode_delta_stream_respects_an_eight_byte_file_checksum() {
        let mut wire = vec![TOKEN_END_FLAG];
        wire.extend_from_slice(&[0xA5; 8]);

        let (report, consumed) = decode_delta_stream(&wire, 8, None).unwrap();
        assert!(report.ops.is_empty());
        assert_eq!(report.file_checksum, vec![0xA5; 8]);
        assert_eq!(consumed, wire.len());

        assert!(matches!(
            decode_delta_stream(&wire, 16, None),
            Err(RealWireError::DeltaTokenTruncated {
                at: "file_checksum",
                needed: 16,
                available: 8,
            })
        ));
    }

    #[test]
    fn decode_file_checksum_truncation_reports_needed() {
        let err = decode_file_checksum(&[0x11, 0x22], 16).unwrap_err();
        match err {
            RealWireError::DeltaTokenTruncated {
                at,
                needed,
                available,
            } => {
                assert_eq!(at, "file_checksum");
                assert_eq!(needed, 16);
                assert_eq!(available, 2);
            }
            other => panic!("unexpected error: {:?}", other),
        }
    }

    // ---------------------------------------------------------------------
    // MRSYNC01 D-DL-QUAD: DeltaStreamDecoder incremental-decode pins.
    // ---------------------------------------------------------------------

    /// Mixed op stream exercising TOKEN_REL/TOKENRUN_REL relative
    /// resolution, DEFLATED_DATA literals and the END+checksum trailer,
    /// plus trailing bytes that belong to the NEXT phase (the leftover
    /// pin: they must come back untouched through `take_leftover`).
    fn delta_decoder_fixture() -> (Vec<u8>, DeltaStreamReport) {
        let report = DeltaStreamReport {
            ops: vec![
                DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 3,
                },
                DeltaOp::Literal {
                    compressed_payload: vec![0xAB; 40],
                },
                DeltaOp::CopyRun {
                    start_token_index: 4,
                    run_length: 2,
                },
                DeltaOp::Literal {
                    compressed_payload: vec![0xCD; 5],
                },
                DeltaOp::CopyRun {
                    start_token_index: 8,
                    run_length: 1,
                },
            ],
            file_checksum: vec![0x5A; 16],
        };
        let mut wire = encode_delta_stream(&report);
        wire.extend_from_slice(b"NEXT_PHASE");
        (wire, report)
    }

    /// Drain every currently-decodable record; `DeltaTokenTruncated`
    /// means "feed more", anything else is a hard failure.
    fn drain_decoder(dec: &mut DeltaStreamDecoder) -> Vec<DeltaOp> {
        let mut ops = Vec::new();
        loop {
            match dec.next_op() {
                Ok(Some(op)) => ops.push(op),
                Ok(None) => break,
                Err(RealWireError::DeltaTokenTruncated { .. }) => break,
                Err(e) => panic!("unexpected decoder error: {e:?}"),
            }
        }
        ops
    }

    /// Merge adjacent raw literals: the raw grammar hands a literal out
    /// in the pieces that have arrived, so where a feed boundary falls
    /// changes the piece boundaries but never the bytes.
    fn coalesce_raw_literals(ops: Vec<DeltaOp>) -> Vec<DeltaOp> {
        let mut out: Vec<DeltaOp> = Vec::new();
        for op in ops {
            if let DeltaOp::Literal { compressed_payload } = &op {
                if let Some(DeltaOp::Literal {
                    compressed_payload: acc,
                }) = out.last_mut()
                {
                    acc.extend_from_slice(compressed_payload);
                    continue;
                }
            }
            out.push(op);
        }
        out
    }

    /// Condition 6: feeding the SAME bytes split at ANY single point
    /// must produce the one-shot result, byte for byte, including the
    /// trailer and the post-stream leftover.
    #[test]
    fn delta_stream_decoder_matches_one_shot_at_every_split_point() {
        let (wire, _) = delta_decoder_fixture();
        let stream_len = wire.len() - b"NEXT_PHASE".len();
        let (expected, _) = decode_delta_stream(&wire[..stream_len], 16, None).unwrap();

        for k in 0..=wire.len() {
            let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Compressed, 16, None);
            dec.feed(&wire[..k]);
            let mut ops = drain_decoder(&mut dec);
            dec.feed(&wire[k..]);
            ops.extend(drain_decoder(&mut dec));
            assert!(dec.is_finished(), "split {k}: decoder not finished");
            assert_eq!(ops, expected.ops, "ops diverged at split {k}");
            assert_eq!(
                dec.file_checksum(),
                expected.file_checksum.as_slice(),
                "checksum diverged at split {k}"
            );
            assert_eq!(
                dec.take_leftover().as_slice(),
                b"NEXT_PHASE",
                "leftover diverged at split {k}"
            );
        }
    }

    /// Condition 6: 200 deterministic pseudo-random multi-way splits
    /// (xorshift64*, fixed seed) must equal the one-shot decode.
    #[test]
    fn delta_stream_decoder_matches_one_shot_under_200_seeded_splits() {
        let (wire, _) = delta_decoder_fixture();
        let stream_len = wire.len() - b"NEXT_PHASE".len();
        let (expected, _) = decode_delta_stream(&wire[..stream_len], 16, None).unwrap();

        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };

        for case in 0..200u32 {
            let n_cuts = 1 + (next() % 4) as usize;
            let mut cuts = vec![0usize, wire.len()];
            for _ in 0..n_cuts {
                cuts.push((next() as usize) % (wire.len() + 1));
            }
            cuts.sort_unstable();
            cuts.dedup();

            let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Compressed, 16, None);
            let mut ops = Vec::new();
            for w in cuts.windows(2) {
                dec.feed(&wire[w[0]..w[1]]);
                ops.extend(drain_decoder(&mut dec));
            }
            assert!(dec.is_finished(), "case {case}: decoder not finished");
            assert_eq!(ops, expected.ops, "ops diverged in case {case}");
            assert_eq!(
                dec.file_checksum(),
                expected.file_checksum.as_slice(),
                "checksum diverged in case {case}"
            );
            assert_eq!(
                dec.take_leftover().as_slice(),
                b"NEXT_PHASE",
                "leftover diverged in case {case}"
            );
        }
    }

    /// The `Raw` grammar (`simple_send_token`: int32 LE tags, `0` = end,
    /// `> 0` literal bytes, `< 0` single-block match) gets the same
    /// split-equivalence guarantee on both axes.
    #[test]
    fn delta_stream_decoder_raw_grammar_matches_reference_at_every_split() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&3i32.to_le_bytes()); // literal "abc"
        wire.extend_from_slice(b"abc");
        wire.extend_from_slice(&(-4i32).to_le_bytes()); // match block -(−4+1)=3
        wire.extend_from_slice(&7i32.to_le_bytes()); // literal 7 bytes
        wire.extend_from_slice(b"1234567");
        wire.extend_from_slice(&0i32.to_le_bytes()); // end of file data
        wire.extend_from_slice(&[0x11; 8]); // 8-byte checksum trailer
        wire.extend_from_slice(b"TAIL");

        let expected_ops = vec![
            DeltaOp::Literal {
                compressed_payload: b"abc".to_vec(),
            },
            DeltaOp::CopyRun {
                start_token_index: 3,
                run_length: 1,
            },
            DeltaOp::Literal {
                compressed_payload: b"1234567".to_vec(),
            },
        ];

        for k in 0..=wire.len() {
            let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Raw, 8, None);
            dec.feed(&wire[..k]);
            let mut ops = drain_decoder(&mut dec);
            dec.feed(&wire[k..]);
            ops.extend(drain_decoder(&mut dec));
            assert!(dec.is_finished(), "raw split {k}: not finished");
            assert_eq!(
                coalesce_raw_literals(ops),
                expected_ops,
                "raw ops diverged at split {k}"
            );
            assert_eq!(dec.file_checksum(), [0x11; 8].as_slice());
            assert_eq!(dec.take_leftover().as_slice(), b"TAIL");
        }
    }

    /// Review R2 pin: a raw literal is handed out as it arrives, in
    /// pieces of at most `RAW_LITERAL_CHUNK` bytes, so the decoder never
    /// buffers a peer-declared length. A 1 MiB literal fed in 1-byte and
    /// 7 KiB frames must come back byte-exact while `buffered()` stays
    /// within one piece plus one feed.
    #[test]
    fn delta_stream_decoder_raw_literal_streams_its_residue() {
        let literal: Vec<u8> = (0..(1u32 << 20)).map(|i| (i % 253) as u8).collect();
        let mut wire = Vec::new();
        wire.extend_from_slice(&(literal.len() as i32).to_le_bytes());
        wire.extend_from_slice(&literal);
        wire.extend_from_slice(&0i32.to_le_bytes());
        wire.extend_from_slice(&[0x33; 8]);

        for feed_len in [1usize, 7 * 1024] {
            let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Raw, 8, None);
            let mut ops = Vec::new();
            let mut peak_buffered = 0usize;
            let mut peak_retained = 0usize;
            for chunk in wire.chunks(feed_len) {
                dec.feed(chunk);
                peak_buffered = peak_buffered.max(dec.buffered());
                peak_retained = peak_retained.max(dec.retained());
                ops.extend(drain_decoder(&mut dec));
                peak_retained = peak_retained.max(dec.retained());
            }
            assert!(dec.is_finished(), "feed {feed_len}: not finished");
            assert!(ops.iter().all(|op| matches!(
                op,
                DeltaOp::Literal { compressed_payload } if compressed_payload.len() <= RAW_LITERAL_CHUNK
            )));
            assert_eq!(
                coalesce_raw_literals(ops),
                vec![DeltaOp::Literal {
                    compressed_payload: literal.clone()
                }],
                "feed {feed_len}: literal bytes diverged"
            );
            assert!(
                peak_buffered <= 4 + RAW_LITERAL_CHUNK + feed_len,
                "feed {feed_len}: peak buffered {peak_buffered} means the literal is hoarded"
            );
            // The same bound on what the decoder holds, cursor aside: a
            // decoder that advanced the cursor without dropping the
            // consumed prefix would keep `buffered()` small and still
            // retain the whole megabyte.
            assert!(
                peak_retained <= 4 + RAW_LITERAL_CHUNK + feed_len,
                "feed {feed_len}: peak retained {peak_retained} means consumed bytes are kept"
            );
        }

        // One feed holding the whole 1 MiB literal: still handed out in
        // pieces, none above the bound.
        let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Raw, 8, None);
        dec.feed(&wire);
        let ops = drain_decoder(&mut dec);
        assert!(dec.is_finished());
        assert!(ops.len() >= literal.len() / RAW_LITERAL_CHUNK);
    }

    /// Review R3 pin: the raw grammar range-checks a match against
    /// `sum_head.count` exactly like the compressed grammar, and fails
    /// without asking for more input.
    /// Finding 3, encoder side: a run longer than one record goes out as
    /// consecutive records of at most [`MAX_COPY_RUN_BLOCKS`] blocks and
    /// decodes back to the same blocks in the same order.
    #[test]
    fn encode_delta_op_splits_runs_longer_than_one_record() {
        for blocks in [65_536u32, 65_537, 2 * 65_536 + 3] {
            let mut enc_state = DeltaStreamState::new();
            let wire = encode_delta_op(
                &DeltaOp::CopyRun {
                    start_token_index: 5,
                    run_length: blocks,
                },
                &mut enc_state,
            );
            let mut dec_state = DeltaStreamState::new();
            let mut pos = 0usize;
            let mut next = 5i64;
            let mut total = 0u64;
            let mut records = 0u32;
            while pos < wire.len() {
                let (outcome, used) = decode_delta_op(&wire[pos..], &mut dec_state).unwrap();
                pos += used;
                let DeltaOpOutcome::Op(DeltaOp::CopyRun {
                    start_token_index,
                    run_length,
                }) = outcome
                else {
                    panic!("expected a CopyRun, got {outcome:?}");
                };
                assert_eq!(i64::from(start_token_index), next, "{blocks} blocks");
                assert!(run_length <= MAX_COPY_RUN_BLOCKS);
                next += i64::from(run_length);
                total += u64::from(run_length);
                records += 1;
            }
            assert_eq!(total, u64::from(blocks));
            assert_eq!(records, blocks.div_ceil(MAX_COPY_RUN_BLOCKS));
            assert_eq!(enc_state.last_run_end(), dec_state.last_run_end());
        }
    }

    /// Codex L2 review 3524, minor point on question 1: a deflate
    /// stream that reaches a final block is not something the stock
    /// sender writes (it only sync-flushes), and both inflate paths
    /// refuse it at once instead of ending the record early.
    #[test]
    fn deflate_final_block_is_refused_by_both_inflate_paths() {
        let mut compress = flate2::Compress::new(flate2::Compression::new(6), false);
        let mut finished = vec![0u8; 256];
        compress
            .compress(
                b"literal bytes",
                &mut finished,
                flate2::FlushCompress::Finish,
            )
            .expect("deflate finish");
        finished.truncate(compress.total_out() as usize);

        let mut step = DeflateLiteralDecoder::new();
        let mut pos = 0usize;
        assert!(matches!(
            step.inflate_step(&finished, &mut pos, false),
            Err(RealWireError::DeflateDecompressionFailed { .. })
        ));
        let mut batch = DeflateLiteralDecoder::new();
        assert!(matches!(
            batch.decompress_literal(&finished),
            Err(RealWireError::DeflateDecompressionFailed { .. })
        ));

        // Codex L2 3526: an EMPTY final stored block whose LEN/NLEN come
        // from the re-attached sync-flush tail (`01` + `00 00 ff ff`)
        // consumes all input with StreamEnd and no output; both paths
        // must still refuse it.
        let empty_final = [0x01u8];
        let mut step = DeflateLiteralDecoder::new();
        let mut pos = 0usize;
        let (out, _) = step
            .inflate_step(&empty_final, &mut pos, false)
            .expect("the block header alone is not an error yet");
        assert!(out.is_empty());
        let mut tail_pos = 0usize;
        assert!(matches!(
            step.inflate_step(&DEFLATE_SYNC_FLUSH_TAIL, &mut tail_pos, true),
            Err(RealWireError::DeflateDecompressionFailed { .. })
        ));
        let mut batch = DeflateLiteralDecoder::new();
        assert!(matches!(
            batch.decompress_literal(&empty_final),
            Err(RealWireError::DeflateDecompressionFailed { .. })
        ));
    }

    #[test]
    fn delta_stream_decoder_raw_match_out_of_range_fails_now() {
        let count = 4i32;
        let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Raw, 8, Some(count));
        // -(3 + 1): block 3, the last valid one.
        dec.feed(&(-4i32).to_le_bytes());
        assert_eq!(
            dec.next_op().unwrap(),
            Some(DeltaOp::CopyRun {
                start_token_index: 3,
                run_length: 1
            })
        );
        // -(4 + 1): block 4 == count, out of range.
        dec.feed(&(-(count + 1)).to_le_bytes());
        assert!(matches!(
            dec.next_op(),
            Err(RealWireError::DeltaTokenOutOfRange {
                token_index: 4,
                block_count: 4
            })
        ));
        assert!(!dec.is_finished());
    }

    /// Condition 5: a structurally impossible record must surface as
    /// `DeltaTokenMalformed` immediately, and feeding MORE bytes must
    /// not change that (the cursor did not consume the bad tag).
    #[test]
    fn delta_stream_decoder_malformed_tag_fails_without_more_input() {
        let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Compressed, 4, None);
        dec.feed(&[0x80]); // TOKEN_REL rel=0 -> CopyRun{0,1}
        assert_eq!(
            dec.next_op().unwrap(),
            Some(DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 1
            })
        );
        // 0x05 is none of END/REL/LONG/DEFLATED_DATA: malformed.
        dec.feed(&[0x05, 0xAA, 0xBB]);
        let err = dec.next_op().unwrap_err();
        assert!(
            matches!(
                err,
                RealWireError::DeltaTokenMalformed { at: "unknown_tag" }
            ),
            "expected unknown_tag malformed, got {err:?}"
        );
        // Extra input cannot repair it: the bad tag is still next.
        dec.feed(&[TOKEN_END_FLAG, 0, 0, 0, 0]);
        assert!(matches!(
            dec.next_op(),
            Err(RealWireError::DeltaTokenMalformed { .. })
        ));
        assert!(!dec.is_finished());
    }

    #[test]
    fn delta_stream_decoder_accepts_zero_length_deflated_data() {
        let empty = DeltaOp::Literal {
            compressed_payload: Vec::new(),
        };

        // `40 00` before a copy token: the copy still decodes, and a
        // relative token still resolves against the right baseline.
        let copy = DeltaOp::CopyRun {
            start_token_index: 3,
            run_length: 1,
        };
        let mut state = DeltaStreamState::new();
        let copy_bytes = encode_delta_op(&copy, &mut state);
        let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Compressed, 4, None);
        dec.feed(&[0x40, 0x00]);
        dec.feed(&copy_bytes);
        dec.feed(&[TOKEN_END_FLAG, 1, 2, 3, 4]);
        assert_eq!(drain_decoder(&mut dec), vec![empty.clone(), copy]);
        assert!(dec.is_finished());
        assert_eq!(dec.file_checksum(), &[1, 2, 3, 4]);

        // `40 00` right before END: the stream still finishes.
        let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Compressed, 4, None);
        dec.feed(&[0x40, 0x00, TOKEN_END_FLAG, 9, 8, 7, 6]);
        assert_eq!(drain_decoder(&mut dec), vec![empty]);
        assert!(dec.is_finished());
        assert_eq!(dec.file_checksum(), &[9, 8, 7, 6]);
    }

    /// Condition 2 pin: `pending` is compacted once per `feed`, so the
    /// buffered tail stays within ~one maximum-size record plus the
    /// current chunk, no matter how large the stream is. A decoder that
    /// accumulated everything would show `buffered()` growing to the
    /// full stream length.
    #[test]
    fn delta_stream_decoder_buffered_stays_within_one_record() {
        const CHUNK: usize = 4_096;
        let mut ops = Vec::new();
        // Three max-size literal records plus REL copy runs: the encoded
        // stream is ~49 KiB, far above any single record.
        for i in 0..3u8 {
            ops.push(DeltaOp::Literal {
                compressed_payload: vec![0x30 + i; MAX_DELTA_LITERAL_LEN],
            });
            ops.push(DeltaOp::CopyRun {
                start_token_index: i as i32,
                run_length: 1,
            });
        }
        ops.push(DeltaOp::CopyRun {
            start_token_index: 7,
            run_length: 1,
        });
        let report = DeltaStreamReport {
            ops,
            file_checksum: vec![0x77; 16],
        };
        let wire = encode_delta_stream(&report);
        assert!(
            wire.len() > 3 * (MAX_DELTA_LITERAL_LEN + 2),
            "fixture must exceed three max-size records"
        );

        let (expected, _) = decode_delta_stream(&wire, 16, None).unwrap();
        let mut dec = DeltaStreamDecoder::new(DeltaStreamGrammar::Compressed, 16, None);
        let mut ops_out = Vec::new();
        let mut peak_buffered = 0usize;
        let mut peak_retained = 0usize;
        let mut fed = 0usize;
        while fed < wire.len() {
            let end = (fed + CHUNK).min(wire.len());
            dec.feed(&wire[fed..end]);
            fed = end;
            peak_buffered = peak_buffered.max(dec.buffered());
            peak_retained = peak_retained.max(dec.retained());
            ops_out.extend(drain_decoder(&mut dec));
            peak_retained = peak_retained.max(dec.retained());
        }
        assert!(dec.is_finished());
        ops_out.extend(drain_decoder(&mut dec));
        assert_eq!(ops_out, expected.ops);
        // One DEFLATED_DATA record is at most 2 + MAX_DELTA_LITERAL_LEN
        // bytes; plus the in-flight chunk and a small slack for the
        // just-fed tail. Anything near the ~49 KiB stream size would
        // mean the decoder is hoarding instead of consuming.
        let bound = 2 + MAX_DELTA_LITERAL_LEN + CHUNK + 64;
        assert!(
            peak_buffered <= bound,
            "peak buffered {peak_buffered} exceeds one-record bound {bound} \
             (stream was {} bytes)",
            wire.len()
        );
        // Same bound on the whole retained buffer, cursor aside: without
        // the per-feed compaction `buffered()` would still look small
        // while `pending` grew to the full stream.
        assert!(
            peak_retained <= bound,
            "peak retained {peak_retained} exceeds one-record bound {bound} \
             (stream was {} bytes)",
            wire.len()
        );
        assert_eq!(dec.file_checksum(), expected.file_checksum.as_slice());
    }

    #[test]
    fn decode_delta_op_deflated_data_max_length_round_trips() {
        // Hardening: the 14-bit len field maxes out at 16383. Pin the
        // top boundary so a future refactor that truncates len to 8192
        // (say, a naive mask change) fails loudly.
        let len = MAX_DELTA_LITERAL_LEN;
        let hi6 = (len >> 8) as u8;
        let lo8 = (len & 0xFF) as u8;
        let tag = TOKEN_DEFLATED_DATA | hi6;
        let mut wire = vec![tag, lo8];
        wire.extend(std::iter::repeat_n(0xAA, len));

        let mut state = DeltaStreamState::new();
        let (outcome, consumed) = decode_delta_op(&wire, &mut state).unwrap();
        match outcome {
            DeltaOpOutcome::Op(DeltaOp::Literal { compressed_payload }) => {
                assert_eq!(compressed_payload.len(), MAX_DELTA_LITERAL_LEN);
                assert!(compressed_payload.iter().all(|&b| b == 0xAA));
            }
            other => panic!("expected Literal, got {:?}", other),
        }
        assert_eq!(consumed, 2 + MAX_DELTA_LITERAL_LEN);
    }

    // -------------------------------------------------------------------------
    // Section 8: Summary frame (S8g)
    // -------------------------------------------------------------------------

    #[test]
    fn summary_frame_proto31_round_trip_small_values() {
        // Canonical proto 31 frame with small positive values: every
        // varlong fits in the 3-byte floor.
        let frame = SummaryFrame {
            total_read: 42,
            total_written: 1_000,
            total_size: 262_144,
            flist_buildtime: Some(0),
            flist_xfertime: Some(3),
        };
        let wire = encode_summary_frame(&frame, 31);
        let (decoded, consumed) = decode_summary_frame(&wire, 31).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(consumed, wire.len());
    }

    #[test]
    fn summary_frame_proto31_round_trip_large_values() {
        // Force varlong extra bytes: value > 2^31 triggers min_bytes + extra.
        let frame = SummaryFrame {
            total_read: 8_589_934_592,    // 2^33
            total_written: 4_294_967_296, // 2^32
            total_size: 10_737_418_240,   // 10 GiB
            flist_buildtime: Some(250),
            flist_xfertime: Some(500),
        };
        let wire = encode_summary_frame(&frame, 31);
        let (decoded, consumed) = decode_summary_frame(&wire, 31).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(consumed, wire.len());
    }

    #[test]
    fn summary_frame_proto31_zero_size_is_accepted() {
        // `total_size == 0` is legitimate for an empty transfer and must
        // decode without error.
        let frame = SummaryFrame {
            total_read: 0,
            total_written: 0,
            total_size: 0,
            flist_buildtime: Some(0),
            flist_xfertime: Some(0),
        };
        let wire = encode_summary_frame(&frame, 31);
        let (decoded, _) = decode_summary_frame(&wire, 31).unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn summary_frame_proto31_pins_field_order() {
        // Hardening: if a future refactor swaps the order of writes,
        // this test catches it. Each field gets a distinct value.
        let frame = SummaryFrame {
            total_read: 111,
            total_written: 222,
            total_size: 333,
            flist_buildtime: Some(444),
            flist_xfertime: Some(555),
        };
        let wire = encode_summary_frame(&frame, 31);
        let (decoded, _) = decode_summary_frame(&wire, 31).unwrap();
        assert_eq!(decoded.total_read, 111);
        assert_eq!(decoded.total_written, 222);
        assert_eq!(decoded.total_size, 333);
        assert_eq!(decoded.flist_buildtime, Some(444));
        assert_eq!(decoded.flist_xfertime, Some(555));
    }

    #[test]
    fn summary_frame_proto31_truncated_third_field_pinpoints_total_size() {
        let frame = SummaryFrame {
            total_read: 5,
            total_written: 5,
            total_size: 5,
            flist_buildtime: Some(0),
            flist_xfertime: Some(0),
        };
        let wire = encode_summary_frame(&frame, 31);
        // Keep only the first two varlongs (each 3 bytes at min_bytes=3).
        let truncated = &wire[..6];
        let err = decode_summary_frame(truncated, 31).unwrap_err();
        assert!(
            matches!(
                err,
                RealWireError::TruncatedBuffer {
                    at: "summary_total_size",
                    ..
                }
            ),
            "expected truncated-buffer pointing at summary_total_size, got {:?}",
            err
        );
    }

    #[test]
    fn summary_frame_proto31_empty_buffer_reports_first_field() {
        let err = decode_summary_frame(&[], 31).unwrap_err();
        assert!(
            matches!(
                err,
                RealWireError::TruncatedBuffer {
                    at: "summary_total_read",
                    ..
                }
            ),
            "expected truncation on first field, got {:?}",
            err
        );
    }

    #[test]
    fn summary_frame_proto31_exact_buffer_has_no_slack() {
        let frame = SummaryFrame {
            total_read: 1,
            total_written: 2,
            total_size: 3,
            flist_buildtime: Some(4),
            flist_xfertime: Some(5),
        };
        let wire = encode_summary_frame(&frame, 31);
        let (_, consumed) = decode_summary_frame(&wire, 31).unwrap();
        // Hardening: consumed must exactly match the buffer length -
        // a reader that over- or under-consumes would desync the next
        // frame.
        assert_eq!(consumed, wire.len());
    }

    #[test]
    fn summary_frame_proto32_behaves_like_proto31() {
        // Proto 32 doesn't change `handle_stats`: wire format must be
        // bit-identical to proto 31.
        let frame = SummaryFrame {
            total_read: 100,
            total_written: 200,
            total_size: 300,
            flist_buildtime: Some(400),
            flist_xfertime: Some(500),
        };
        let wire31 = encode_summary_frame(&frame, 31);
        let wire32 = encode_summary_frame(&frame, 32);
        assert_eq!(wire31, wire32);
        let (decoded, _) = decode_summary_frame(&wire32, 32).unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn summary_frame_proto29_uses_longint_with_flist_times() {
        // Proto 29 still has the 2 extra fields but serialises via
        // write_longint (4 or 12 bytes per field).
        let frame = SummaryFrame {
            total_read: 42,
            total_written: 100,
            total_size: 262_144,
            flist_buildtime: Some(1),
            flist_xfertime: Some(2),
        };
        let wire = encode_summary_frame(&frame, 29);
        // All 5 values fit in i32 positive → 4 bytes each → 20 bytes total.
        assert_eq!(wire.len(), 20);
        let (decoded, consumed) = decode_summary_frame(&wire, 29).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(consumed, 20);
    }

    #[test]
    fn summary_frame_proto28_omits_flist_times() {
        let frame = SummaryFrame {
            total_read: 42,
            total_written: 100,
            total_size: 262_144,
            flist_buildtime: None,
            flist_xfertime: None,
        };
        let wire = encode_summary_frame(&frame, 28);
        // 3 × 4-byte longint = 12 bytes.
        assert_eq!(wire.len(), 12);
        let (decoded, consumed) = decode_summary_frame(&wire, 28).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(consumed, 12);
        assert_eq!(decoded.flist_buildtime, None);
        assert_eq!(decoded.flist_xfertime, None);
    }

    #[test]
    fn summary_frame_proto29_large_value_uses_12_byte_longint() {
        // Value > 0x7FFFFFFF triggers the 12-byte write_longint branch.
        let frame = SummaryFrame {
            total_read: 8_589_934_592, // 2^33
            total_written: 0,
            total_size: 0,
            flist_buildtime: Some(0),
            flist_xfertime: Some(0),
        };
        let wire = encode_summary_frame(&frame, 29);
        // total_read = 12 bytes, four small fields = 4 bytes each,
        // total 12 + 4*4 = 28 bytes.
        assert_eq!(wire.len(), 28);
        // total_read wire: FF FF FF FF + low32(2^33) LE + high32(2^33) LE.
        assert_eq!(wire[0..4], [0xFF, 0xFF, 0xFF, 0xFF]);
        let low = u32::from_le_bytes(wire[4..8].try_into().unwrap());
        let high = u32::from_le_bytes(wire[8..12].try_into().unwrap());
        assert_eq!(low, 0);
        assert_eq!(high, 2);
        let (decoded, _) = decode_summary_frame(&wire, 29).unwrap();
        assert_eq!(decoded.total_read, 8_589_934_592);
    }

    #[test]
    fn summary_frame_proto30_uses_varlong_gate() {
        // Proto 30 must already use varlong (same as proto 31+). This
        // test pins the exact protocol at which the encoding switches.
        let frame = SummaryFrame {
            total_read: 42,
            total_written: 42,
            total_size: 42,
            flist_buildtime: Some(42),
            flist_xfertime: Some(42),
        };
        let wire_30 = encode_summary_frame(&frame, 30);
        let wire_29 = encode_summary_frame(&frame, 29);
        // Proto 30 uses varlong(min=3) → 3 bytes per small value → 15 bytes.
        // Proto 29 uses longint → 4 bytes per small value → 20 bytes.
        assert_eq!(wire_30.len(), 15);
        assert_eq!(wire_29.len(), 20);
        let (decoded_30, _) = decode_summary_frame(&wire_30, 30).unwrap();
        let (decoded_29, _) = decode_summary_frame(&wire_29, 29).unwrap();
        assert_eq!(decoded_30, frame);
        assert_eq!(decoded_29, frame);
    }

    #[test]
    fn summary_frame_longint_negative_sentinel_round_trip() {
        // Hardening for the write_longint sentinel branch: a negative
        // value like -1 triggers the 12-byte encoding because
        // `-1 < 0` fails the fast-path guard.
        let frame = SummaryFrame {
            total_read: -1,
            total_written: 0,
            total_size: 0,
            flist_buildtime: Some(0),
            flist_xfertime: Some(0),
        };
        let wire = encode_summary_frame(&frame, 29);
        // total_read = 12 bytes longint; other 4 fields = 4 bytes each.
        assert_eq!(wire.len(), 28);
        let (decoded, _) = decode_summary_frame(&wire, 29).unwrap();
        assert_eq!(decoded.total_read, -1);
    }

    // -------------------------------------------------------------------------
    // zlibx / zlib literal stream codec
    // -------------------------------------------------------------------------

    /// The property that matters: whatever the encoder puts on the wire,
    /// the decoder must give the original bytes back. Both run through one
    /// session stream, so this also covers the cross-record dependency -
    /// the second record only inflates correctly if the first left the
    /// stream positioned right.
    #[test]
    fn deflate_literal_stream_round_trips_across_records() {
        let a = b"first literal run, long enough to actually compress aaaaaaaaaaaaaaaa".to_vec();
        let b = b"second literal run bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_vec();
        let inputs: Vec<&[u8]> = vec![&a, &b];

        let records = compress_deflate_literal_stream(&inputs).expect("deflate");
        assert_eq!(records.len(), 2, "one record per non-empty payload");

        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let out = decompress_deflate_literal_stream_boundaries(&refs).expect("inflate");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], a, "first record must rebuild exactly");
        assert_eq!(out[1], b, "second record must rebuild exactly");
    }

    /// The receiver adds the missing tail only where a run of literals ends.
    /// Literals that follow each other must inflate without one in between.
    #[test]
    fn deflate_records_of_one_run_need_one_tail() {
        let pieces = [vec![b'a'; 5000], vec![b'b'; 70_000], b"end".to_vec()];
        let mut encoder = DeflateLiteralStreamEncoder::new();
        let mut inflater = flate2::Decompress::new(false);
        for run in 0..2 {
            let mut wire = Vec::new();
            for piece in &pieces {
                wire.extend(encoder.compress_literal(piece).unwrap());
            }
            encoder.end_run();
            wire.extend(DEFLATE_SYNC_FLUSH_TAIL);
            let mut out = Vec::with_capacity(100_000);
            inflater
                .decompress_vec(&wire, &mut out, flate2::FlushDecompress::Sync)
                .unwrap_or_else(|e| panic!("run {run}: {e}"));
            assert!(out == pieces.concat(), "run {run}: {} bytes", out.len());
        }
    }

    /// rsync strips the four-byte `Z_SYNC_FLUSH` tail before putting a
    /// record on the wire, and the receiver appends it back. If the
    /// encoder ever stopped stripping it, a stock rsync receiver would
    /// see four stray bytes at every token boundary - so pin its absence.
    #[test]
    fn deflate_records_carry_no_sync_flush_tail() {
        let payload = vec![b'z'; 4096];
        let records = compress_deflate_literal_stream(&[&payload]).expect("deflate");
        assert_eq!(records.len(), 1);
        assert!(
            !records[0].ends_with(&DEFLATE_SYNC_FLUSH_TAIL),
            "the 00 00 FF FF tail must be stripped: rsync's receiver re-appends it"
        );
    }

    /// Raw deflate, not the zlib wrapper: `deflateInit2(..., -15, ...)`.
    /// A zlib header would start 0x78 and desynchronise the first token.
    #[test]
    fn deflate_records_are_raw_without_zlib_header() {
        let payload = b"header check payload".to_vec();
        let records = compress_deflate_literal_stream(&[&payload]).expect("deflate");
        assert!(!records[0].is_empty());
        assert_ne!(
            records[0][0], 0x78,
            "0x78 is the zlib wrapper magic; rsync uses raw deflate"
        );
    }

    /// Empty payloads emit no record, matching `send_deflated_token`'s
    /// `if (nb)` guard and the zstd path's behaviour.
    #[test]
    fn deflate_skips_empty_payloads() {
        let empty: Vec<u8> = Vec::new();
        let full = b"content".to_vec();
        let records = compress_deflate_literal_stream(&[&empty, &full]).expect("deflate");
        assert_eq!(records.len(), 1, "the empty payload contributes no record");
    }

    /// A payload larger than one staging buffer must still round-trip:
    /// the encode and decode loops both refill, and an off-by-one there
    /// would truncate silently rather than error.
    #[test]
    fn deflate_round_trips_a_payload_larger_than_the_staging_buffer() {
        // Incompressible-ish so the output cannot collapse to nothing.
        let mut state = 0x1234_5678u32;
        let payload: Vec<u8> = (0..(200 * 1024))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let records = compress_deflate_literal_stream(&[&payload]).expect("deflate");
        let refs: Vec<&[u8]> = records.iter().map(|r| r.as_slice()).collect();
        let out = decompress_deflate_literal_stream(&refs).expect("inflate");
        assert_eq!(
            out.len(),
            payload.len(),
            "length must survive the round trip"
        );
        assert_eq!(out, payload, "bytes must survive the round trip");
    }

    // -------------------------------------------------------------------------
    // zstd literal stream decompression (S8f-bis)
    // -------------------------------------------------------------------------

    #[test]
    fn decompress_zstd_literal_stream_round_trip_single_complete_frame_ascii() {
        // A caller-supplied single-element slice with a complete zstd
        // frame (`encode_all` terminates with `ZSTD_e_end`) must
        // round-trip. This is the synthetic-test path: NOT what
        // rsync emits on the wire (see token.c:741 / ZSTD_e_flush
        // without ZSTD_e_end).
        let original: Vec<u8> = b"real-live-upload sample payload".to_vec();
        let compressed = zstd::stream::encode_all(&original[..], 3).unwrap();
        // Pin the frame magic so a silent library change to a different
        // container (e.g. bare deflate) fails loudly.
        assert_eq!(&compressed[..4], &[0x28, 0xB5, 0x2F, 0xFD]);
        let decompressed = decompress_zstd_literal_stream(&[compressed.as_slice()]).unwrap();
        assert_eq!(decompressed, original);
    }

    #[test]
    fn decompress_zstd_literal_stream_round_trip_empty_frame() {
        let original: Vec<u8> = Vec::new();
        let compressed = zstd::stream::encode_all(&original[..], 3).unwrap();
        let decompressed = decompress_zstd_literal_stream(&[compressed.as_slice()]).unwrap();
        assert!(decompressed.is_empty());
    }

    #[test]
    fn decompress_zstd_literal_stream_round_trip_patterned_bytes() {
        // The incrementing-byte pattern used by the frozen oracle
        // fixture. zstd should shrink this aggressively since the
        // pattern is deterministic, then restore it exactly.
        let original: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let compressed = zstd::stream::encode_all(&original[..], 3).unwrap();
        assert!(
            compressed.len() < original.len(),
            "zstd must reduce a highly-patterned buffer"
        );
        let decompressed = decompress_zstd_literal_stream(&[compressed.as_slice()]).unwrap();
        assert_eq!(decompressed, original);
    }

    #[test]
    fn decompress_zstd_literal_stream_concatenates_multiple_input_slices() {
        // Hardening: splitting one zstd frame across multiple input
        // slices must yield the same output as feeding it contiguous.
        // This pins the stream-aware behaviour (single shared
        // decoder context) that the frozen oracle needs.
        let original: Vec<u8> = (0..512u16).map(|i| (i % 256) as u8).collect();
        let compressed = zstd::stream::encode_all(&original[..], 3).unwrap();
        assert!(compressed.len() > 8);
        let mid = compressed.len() / 2;
        let split: [&[u8]; 2] = [&compressed[..mid], &compressed[mid..]];
        let decompressed = decompress_zstd_literal_stream(&split).unwrap();
        assert_eq!(decompressed, original);
    }

    #[test]
    fn decompress_zstd_literal_stream_rejects_malformed_frame() {
        // Random bytes that don't start with the zstd magic.
        let garbage: &[u8] = &[0xAA, 0xBB, 0xCC, 0xDD, 0x01, 0x02];
        let err = decompress_zstd_literal_stream(&[garbage]).unwrap_err();
        assert!(matches!(err, RealWireError::ZstdDecompressionFailed { .. }));
    }

    #[test]
    fn decompress_zstd_literal_stream_accepts_unfinished_frame() {
        // Hardening: rsync's `send_zstd_token` (token.c:741) calls
        // `ZSTD_compressStream2` with `ZSTD_e_flush` but NEVER
        // `ZSTD_e_end`: the frame epilogue is never shipped. The
        // stream-aware decoder MUST tolerate a prefix of a frame
        // that has only seen flushes; a pedantic "frame not
        // terminated" error here would break every real capture.
        let original: Vec<u8> = (0..=99u8).collect();
        let compressed = zstd::stream::encode_all(&original[..], 3).unwrap();
        // Drop the final 3 bytes to simulate the missing epilogue.
        // On a stream-aware decoder we still get the body out.
        let unfinished = &compressed[..compressed.len() - 3];
        let out = decompress_zstd_literal_stream(&[unfinished])
            .expect("unfinished frame must not error on stream-aware decoder");
        // We accept any prefix of the original (bounded by
        // flush-block granularity); it must be byte-equal to the
        // corresponding prefix of `original`.
        assert!(
            !out.is_empty(),
            "at least one flush block should have produced output"
        );
        assert_eq!(out, original[..out.len()]);
    }

    #[test]
    fn decompress_zstd_literal_stream_empty_input_is_empty_output() {
        // No payloads at all must yield an empty Vec, not an error.
        // `zstd::stream::read::Decoder::new` rejects a zero-byte init,
        // so the helper must short-circuit on an empty slice list.
        let out = decompress_zstd_literal_stream(&[]).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn summary_frame_proto28_truncated_reports_correct_field() {
        let frame = SummaryFrame {
            total_read: 1,
            total_written: 2,
            total_size: 3,
            flist_buildtime: None,
            flist_xfertime: None,
        };
        let wire = encode_summary_frame(&frame, 28);
        // Keep only the first longint (4 bytes). Second field should
        // fail with `summary_total_written`.
        let err = decode_summary_frame(&wire[..4], 28).unwrap_err();
        assert!(
            matches!(
                err,
                RealWireError::TruncatedBuffer {
                    at: "summary_total_written",
                    ..
                }
            ),
            "expected truncation on total_written, got {:?}",
            err
        );
    }

    // -------------------------------------------------------------------------
    // Sinergia 8i-encode: Fase 1: preamble + sum_block + file_csum encoders.
    // -------------------------------------------------------------------------

    #[test]
    fn server_preamble_round_trip_typical_proto31_profile() {
        let original = ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: "xxh128 xxh3 xxh64 md5 md4 sha1 none".to_string(),
            compression_algos: "zstd lz4 zlibx zlib none".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        };
        let bytes = encode_server_preamble(&original);
        let decoded = decode_server_preamble(&bytes).unwrap();
        assert_eq!(decoded.protocol_version, original.protocol_version);
        assert_eq!(decoded.compat_flags, original.compat_flags);
        assert_eq!(decoded.checksum_algos, original.checksum_algos);
        assert_eq!(decoded.compression_algos, original.compression_algos);
        assert_eq!(decoded.checksum_seed, original.checksum_seed);
        assert_eq!(decoded.consumed, bytes.len());
    }

    #[test]
    fn server_preamble_round_trip_minimal_compat_flags() {
        // Single-byte compat_flags varint (0x00): pin the boundary
        // where varint encoder emits exactly one byte. Without
        // CF_VARINT_FLIST_FLAGS no list travels: version, compat, seed.
        let original = ServerPreamble {
            protocol_version: 30,
            compat_flags: 0,
            checksum_algos: String::new(),
            compression_algos: String::new(),
            checksum_seed: 0,
            consumed: 0,
        };
        let bytes = encode_server_preamble(&original);
        assert_eq!(bytes.len(), 4 + 1 + 4);
        let decoded = decode_server_preamble(&bytes).unwrap();
        assert_eq!(decoded.consumed, bytes.len());
        assert_eq!(decoded.compat_flags, 0);
    }

    #[test]
    fn client_preamble_round_trip_typical_profile() {
        let original = ClientPreamble {
            protocol_version: 31,
            checksum_algos: "xxh128 xxh3 xxh64 md5 md4 sha1 none".to_string(),
            compression_algos: "zstd lz4 zlibx zlib none".to_string(),
            consumed: 0,
        };
        let bytes = encode_client_preamble(&original);
        let decoded = decode_client_preamble(&bytes).unwrap();
        assert_eq!(decoded.protocol_version, 31);
        assert_eq!(decoded.checksum_algos, original.checksum_algos);
        assert_eq!(decoded.compression_algos, original.compression_algos);
        assert_eq!(decoded.consumed, bytes.len());
    }

    #[test]
    fn sum_block_round_trip_with_2byte_strong_checksum() {
        // Frozen oracle profile: checksum_length = 2.
        let original = SumBlock {
            rolling: 0xCAFE_BABE,
            strong: vec![0xAB, 0xCD],
        };
        let bytes = encode_sum_block(&original);
        assert_eq!(bytes.len(), 4 + 2);
        let (decoded, consumed) = decode_sum_block(&bytes, 2).unwrap();
        assert_eq!(decoded, original);
        assert_eq!(consumed, bytes.len());
    }

    #[test]
    fn sum_block_round_trip_with_16byte_strong_checksum() {
        let original = SumBlock {
            rolling: 0,
            strong: (0..16).collect(),
        };
        let bytes = encode_sum_block(&original);
        let (decoded, _) = decode_sum_block(&bytes, 16).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn file_checksum_round_trip_is_byte_identical() {
        let csum: Vec<u8> = (0..16).collect();
        let encoded = encode_file_checksum(&csum);
        assert_eq!(encoded, csum);
    }

    #[test]
    #[should_panic(expected = "is not printable ASCII")]
    fn write_u8_len_prefixed_ascii_rejects_non_ascii_at_caller_boundary() {
        // HARDENING: a non-ASCII byte in the algo list is a programmer
        // error caught at encode time, never silently smuggled.
        let mut out = Vec::new();
        write_u8_len_prefixed_ascii(&mut out, "zstd\u{00FF}", "test");
    }

    #[test]
    #[should_panic(expected = "exceeds u8 max")]
    fn write_u8_len_prefixed_ascii_rejects_overlong_list() {
        let mut out = Vec::new();
        let long = "a".repeat(256);
        write_u8_len_prefixed_ascii(&mut out, &long, "test");
    }

    // -------------------------------------------------------------------------
    // Sinergia 8i-encode: Fase 2: file_list_entry round-trip.
    // -------------------------------------------------------------------------

    fn frozen_oracle_options_for_test() -> FileListDecodeOptions {
        FileListDecodeOptions::frozen_oracle_default()
    }

    fn assert_flist_entry_round_trip(entry: FileListEntry, opts: &FileListDecodeOptions) {
        assert_flist_entry_round_trip_from(entry, opts, &FileListCodecState::new());
    }

    /// Round trip with both codec ends starting from `state`.
    fn assert_flist_entry_round_trip_from(
        entry: FileListEntry,
        opts: &FileListDecodeOptions,
        state: &FileListCodecState,
    ) {
        let bytes = encode_file_list_entry(&entry, opts, &mut state.clone());
        let (outcome, consumed) = decode_file_list_entry(&bytes, opts, &mut state.clone())
            .expect("entry must decode after encode");
        assert_eq!(
            consumed,
            bytes.len(),
            "decoder should consume exactly the encoded slice"
        );
        match outcome {
            FileListDecodeOutcome::Entry(decoded) => {
                assert_eq!(decoded.flags, entry.flags, "flags drift");
                assert_eq!(decoded.path, entry.path, "path drift");
                assert_eq!(decoded.size, entry.size, "size drift");
                assert_eq!(decoded.mtime, entry.mtime, "mtime drift");
                assert_eq!(decoded.mtime_nsec, entry.mtime_nsec, "mtime_nsec drift");
                assert_eq!(decoded.mode, entry.mode, "mode drift");
                assert_eq!(decoded.uid, entry.uid, "uid drift");
                assert_eq!(decoded.uid_name, entry.uid_name, "uid_name drift");
                assert_eq!(decoded.gid, entry.gid, "gid drift");
                assert_eq!(decoded.gid_name, entry.gid_name, "gid_name drift");
                assert_eq!(decoded.checksum, entry.checksum, "checksum drift");
                assert_eq!(
                    decoded.symlink_target, entry.symlink_target,
                    "symlink_target drift"
                );
                // With `-X` off the field is absent at both ends. With
                // `-X` on the blob is mandatory, so an entry that carried
                // `None` comes back as the empty list: that is the
                // encoder normalising "no xattr on this file" to the two
                // bytes rsync requires, not a round-trip failure.
                let expected_xattrs = if opts.preserve_xattrs {
                    Some(
                        entry
                            .xattrs
                            .clone()
                            .unwrap_or(XattrWireEntry::Literal(Vec::new())),
                    )
                } else {
                    None
                };
                assert_eq!(decoded.xattrs, expected_xattrs, "xattrs drift");
                let expected_acls = if opts.preserve_acls && !is_symlink_mode(entry.mode) {
                    Some(entry.acls.clone().expect("-A entry must carry ACL model"))
                } else {
                    None
                };
                assert_eq!(decoded.acls, expected_acls, "acls drift");
            }
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    fn baseline_entry() -> FileListEntry {
        FileListEntry {
            // varint flags: includes USER+GROUP names, MOD_NSEC, LONG_NAME bit
            // off (path < 255 bytes), no SAME_*.
            flags: XMIT_USER_NAME_FOLLOWS | XMIT_GROUP_NAME_FOLLOWS | XMIT_MOD_NSEC,
            path: b"upload.bin".to_vec(),
            size: 262_144,
            mtime: 1_700_000_000,
            mtime_nsec: Some(123_456_789),
            mode: 0o100_644,
            uid: Some(1000),
            uid_name: Some("axpnet".to_string()),
            gid: Some(1000),
            gid_name: Some("axpnet".to_string()),
            checksum: vec![0xAB; 16],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        }
    }

    #[test]
    fn encode_file_list_entry_round_trip_baseline() {
        let opts = frozen_oracle_options_for_test();
        assert_flist_entry_round_trip(baseline_entry(), &opts);
    }

    #[test]
    fn is_symlink_mode_matches_posix_s_islnk() {
        assert!(is_symlink_mode(S_IFLNK | 0o777));
        assert!(is_symlink_mode(0o120000));
        assert!(!is_symlink_mode(0o100_644)); // S_IFREG
        assert!(!is_symlink_mode(0o040_755)); // S_IFDIR
        assert!(!is_symlink_mode(0)); // SAME_MODE sentinel
    }

    #[test]
    fn is_directory_mode_matches_posix_s_isdir() {
        assert!(is_directory_mode(S_IFDIR | 0o755));
        assert!(is_directory_mode(0o040_755));
        assert!(!is_directory_mode(0o100_644));
        assert!(!is_directory_mode(S_IFLNK | 0o777));
        assert!(!is_directory_mode(0));
    }

    #[test]
    fn symlink_entry_round_trips_through_codec() {
        // A symlink file-list entry: S_IFLNK mode, target carried in
        // `symlink_target`, size = target length (rsync F_LENGTH
        // convention for links). The round-trip helper also asserts
        // `symlink_target` equality. The checksum is empty because from
        // proto 28 onward `flist.c` sends the flist checksum only for
        // regular files, even with `always_checksum` active.
        let target = "../relative/path/to/target.bin".to_string();
        let entry = FileListEntry {
            flags: XMIT_USER_NAME_FOLLOWS | XMIT_GROUP_NAME_FOLLOWS,
            path: b"link.lnk".to_vec(),
            size: target.len() as i64,
            mtime: 1_700_000_000,
            mtime_nsec: None,
            mode: S_IFLNK | 0o777,
            uid: Some(1000),
            uid_name: Some("axpnet".to_string()),
            gid: Some(1000),
            gid_name: Some("axpnet".to_string()),
            checksum: vec![],
            symlink_target: Some(target.into_bytes()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let opts = frozen_oracle_options_for_test();
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn symlink_entry_carries_no_flist_checksum_even_with_csum_len_set() {
        // Y-RSC.4 pin: with `always_checksum` on and `csum_len = 16`
        // (the production xxh128 decode options), a symlink entry must
        // encode WITHOUT checksum bytes and decode back with an empty
        // checksum: `flist.c` proto >= 28 sends the flist checksum only
        // for `S_ISREG` entries. Before this gate the decoder consumed
        // 16 bytes past the symlink target and swallowed the list
        // terminator, desynchronising against stock rsync.
        let target = "rel/tgt.bin".to_string();
        let entry = FileListEntry {
            flags: XMIT_MOD_NSEC,
            path: b"pin.lnk".to_vec(),
            size: target.len() as i64,
            mtime: 1_750_000_000,
            mtime_nsec: Some(0),
            mode: S_IFLNK | 0o777,
            uid: Some(1000),
            uid_name: None,
            gid: Some(1000),
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(target.clone().into_bytes()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let opts = frozen_oracle_options_for_test();
        assert_eq!(opts.csum_len, 16, "pin assumes the production csum_len");
        let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());

        // Encoded length: identical entry with a 16-byte checksum would
        // be exactly 16 bytes longer. Prove the tail really is the
        // symlink target, not checksum padding.
        assert!(
            bytes.ends_with(target.as_bytes()),
            "symlink entry must end with the raw target bytes (no trailing checksum)"
        );

        let (outcome, consumed) =
            decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new()).expect("decode");
        assert_eq!(consumed, bytes.len(), "no residual bytes");
        match outcome {
            FileListDecodeOutcome::Entry(d) => {
                assert_eq!(d.symlink_target.as_deref(), Some(target.as_bytes()));
                assert!(
                    d.checksum.is_empty(),
                    "symlink entries must decode with an empty flist checksum"
                );
            }
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[test]
    fn symlink_target_adds_exactly_varint_len_plus_bytes_over_regular() {
        // Regression: the encoder must emit the symlink target ONLY for
        // S_IFLNK entries: exactly `varint(len) + len` extra bytes versus
        // the identical entry encoded as a regular file, MINUS the
        // `csum_len` flist checksum that proto >= 28 reserves for regular
        // files (`flist.c::send_file_entry` sends it only under
        // `S_ISREG(mode)`). This proves non-symlink entries are
        // byte-identical to before the symlink codec was added (the
        // frozen-oracle tests are the companion proof on real captured
        // bytes).
        let opts = frozen_oracle_options_for_test();
        let target = "target/over/here".to_string();

        let mut reg = baseline_entry();
        reg.symlink_target = None;
        reg.mode = 0o100_644; // S_IFREG
        let reg_bytes = encode_file_list_entry(&reg, &opts, &mut FileListCodecState::new());

        let mut lnk = baseline_entry();
        lnk.mode = S_IFLNK | 0o777;
        lnk.checksum = vec![];
        lnk.symlink_target = Some(target.clone().into_bytes());
        let lnk_bytes = encode_file_list_entry(&lnk, &opts, &mut FileListCodecState::new());

        let expected_extra = encode_varint(target.len() as i32).len() + target.len();
        assert_eq!(
            lnk_bytes.len() + opts.csum_len,
            reg_bytes.len() + expected_extra,
            "symlink entry must add exactly varint(len)+len bytes and drop the csum_len checksum"
        );

        // And a regular entry decodes back with no symlink target.
        let (outcome, _) =
            decode_file_list_entry(&reg_bytes, &opts, &mut FileListCodecState::new()).unwrap();
        match outcome {
            FileListDecodeOutcome::Entry(d) => {
                assert!(
                    d.symlink_target.is_none(),
                    "regular file must have no symlink target"
                );
            }
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[test]
    fn empty_symlink_target_round_trips() {
        // Degenerate but legal: a zero-length link target. varint(0) +
        // zero bytes. Must decode back to Some(empty), not None.
        // flags MUST be non-zero: a zero flags byte is the file-list
        // terminator, not an entry. XMIT_TOP_DIR is a pure marker bit
        // with no extra-field implications in the decoder.
        let entry = FileListEntry {
            flags: XMIT_TOP_DIR,
            path: b"e.lnk".to_vec(),
            size: 0,
            mtime: 0,
            mtime_nsec: None,
            mode: S_IFLNK | 0o777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(Vec::new()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let mut opts = frozen_oracle_options_for_test();
        opts.always_checksum = false;
        opts.csum_len = 0;
        opts.preserve_uid = false;
        opts.preserve_gid = false;
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn negative_symlink_target_len_errors_not_panics() {
        // A malicious/MITM server can send a negative varint for the
        // symlink-target length. Without a negativity guard the `as usize`
        // cast wraps to a huge value and overflows the slice read. The
        // decoder must reject it with a typed error, never panic.
        let entry = FileListEntry {
            flags: XMIT_TOP_DIR,
            path: b"e.lnk".to_vec(),
            size: 0,
            mtime: 0,
            mtime_nsec: None,
            mode: S_IFLNK | 0o777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(Vec::new()),
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let mut opts = frozen_oracle_options_for_test();
        opts.always_checksum = false;
        opts.csum_len = 0;
        opts.preserve_uid = false;
        opts.preserve_gid = false;

        // With checksum disabled and an empty target, the trailing bytes
        // are exactly the symlink-target varint (varint(0) == 0x00).
        // Replace it with a negative varint to hit the vulnerable branch.
        let mut buf = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        assert_eq!(buf.pop(), Some(0x00), "expected trailing symlink varint(0)");
        buf.extend_from_slice(&encode_varint(-1));

        match decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()) {
            Err(RealWireError::InvalidNameLen { .. }) => {}
            other => panic!("expected InvalidNameLen error, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // X.2a - xattr blob, inline values (≤ MAX_FULL_DATUM).
    //
    // Every byte sequence asserted below was measured against rsync 3.2.7
    // with `--only-write-batch` on 2026-07-25 and is written up in
    // `docs/dev/roadmap/APPENDIX-AERORSYNC/04-xattr-wire-evidence.md`.
    // These are pins on real captured bytes, not on our own encoder's
    // opinion: an encoder that round-trips with its own decoder but
    // disagrees with stock rsync would still pass a pure round-trip test
    // and fail on the wire.
    // -------------------------------------------------------------------------

    /// Options for an entry sent under a negotiated `-X` session.
    fn xattr_options_for_test() -> FileListDecodeOptions {
        let mut opts = frozen_oracle_options_for_test();
        opts.preserve_xattrs = true;
        opts
    }

    /// The blob alone, stripped from an entry encoded with the given
    /// xattrs: encode once with `-X` off and once on, and return the tail
    /// that only the second one carries.
    fn encoded_xattr_blob(pairs: Vec<XattrPair>) -> Vec<u8> {
        let mut without = baseline_entry();
        without.xattrs = None;
        let base = encode_file_list_entry(
            &without,
            &frozen_oracle_options_for_test(),
            &mut FileListCodecState::new(),
        );

        let mut with = baseline_entry();
        with.xattrs = Some(XattrWireEntry::Literal(pairs));
        let full = encode_file_list_entry(
            &with,
            &xattr_options_for_test(),
            &mut FileListCodecState::new(),
        );

        assert!(
            full.starts_with(&base),
            "the xattr blob must be appended to an otherwise identical entry, \
             not woven into it"
        );
        full[base.len()..].to_vec()
    }

    #[test]
    fn xattr_blob_matches_measured_rsync_bytes() {
        // `04-xattr-wire-evidence.md` §2: one xattr, `user.aeroftp.test`
        // = `v1`, captured as 24 bytes.
        //   00    marker: full list, not a back-reference
        //   01    count = 1
        //   12    name_len = 18 - 17 name bytes PLUS the trailing NUL
        //   02    datum_len = 2
        //   ...   "user.aeroftp.test\0"
        //   ...   "v1", no terminator
        let blob = encoded_xattr_blob(vec![XattrPair::inline("user.aeroftp.test", b"v1".to_vec())]);

        let mut expected: Vec<u8> = vec![0x00, 0x01, 0x12, 0x02];
        expected.extend_from_slice(b"user.aeroftp.test\0");
        expected.extend_from_slice(b"v1");

        assert_eq!(
            blob, expected,
            "blob diverges from the captured rsync bytes"
        );
        assert_eq!(blob.len(), 24, "the captured blob is 24 bytes");
    }

    #[test]
    fn xattr_blob_with_no_attributes_is_exactly_two_zero_bytes() {
        // §4.1: with `-X` active a file that has no extended attribute
        // still carries `00 00` - marker plus a zero count. This is the
        // measurement that forced three states instead of two: absence
        // (`None`) and empty (`Some(vec![])`) are different on the wire.
        assert_eq!(encoded_xattr_blob(vec![]), vec![0x00, 0x00]);

        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(vec![]));
        let opts = xattr_options_for_test();
        let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let (outcome, consumed) =
            decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new()).expect("decode");
        assert_eq!(consumed, bytes.len(), "no residual bytes");
        match outcome {
            FileListDecodeOutcome::Entry(d) => assert_eq!(
                d.xattrs,
                Some(XattrWireEntry::Literal(vec![])),
                "an empty list must decode as Some(Literal(vec![])), never as None: \
                 conflating them loses the fact that -X was negotiated"
            ),
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[test]
    fn xattr_blob_adds_exactly_its_bytes_and_zero_when_not_negotiated() {
        // Companion to `symlink_target_adds_exactly_varint_len_plus_bytes_over_regular`,
        // and the invariant the whole task hangs on: with `-X` off the
        // encoder must emit byte-for-byte what it emitted before this
        // codec existed. Not "roughly the same", not "the same plus a
        // zero byte": identical.
        let opts_off = frozen_oracle_options_for_test();
        let mut off = baseline_entry();
        off.xattrs = None;
        let off_bytes = encode_file_list_entry(&off, &opts_off, &mut FileListCodecState::new());

        let pair = XattrPair::inline("user.aeroftp.test", b"v1".to_vec());
        let mut on = baseline_entry();
        on.xattrs = Some(XattrWireEntry::Literal(vec![pair]));
        let on_bytes = encode_file_list_entry(
            &on,
            &xattr_options_for_test(),
            &mut FileListCodecState::new(),
        );

        assert_eq!(
            on_bytes.len(),
            off_bytes.len() + 24,
            "the measured blob is 24 bytes and must be added whole"
        );
        assert_eq!(
            &on_bytes[..off_bytes.len()],
            &off_bytes[..],
            "the bytes before the blob must be untouched"
        );

        // And the un-negotiated entry decodes back with no xattr field at
        // all, so nothing downstream can mistake absence for emptiness.
        let (outcome, consumed) =
            decode_file_list_entry(&off_bytes, &opts_off, &mut FileListCodecState::new())
                .expect("decode");
        assert_eq!(consumed, off_bytes.len());
        match outcome {
            FileListDecodeOutcome::Entry(d) => assert!(d.xattrs.is_none()),
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[test]
    fn multiple_xattrs_concatenate_with_no_separator() {
        // §4.2, measured: `00 03 | 07 02 user.a\0 v1 | 08 03 user.bb\0 v22
        // | 09 04 user.ccc\0 v333`. The count in the header is the only
        // thing that says where the blob ends - there is no separator and
        // no terminator to resynchronise on.
        let pairs = vec![
            XattrPair::inline("user.a", b"v1".to_vec()),
            XattrPair::inline("user.bb", b"v22".to_vec()),
            XattrPair::inline("user.ccc", b"v333".to_vec()),
        ];
        let mut expected: Vec<u8> = vec![0x00, 0x03, 0x07, 0x02];
        expected.extend_from_slice(b"user.a\0v1");
        expected.extend_from_slice(&[0x08, 0x03]);
        expected.extend_from_slice(b"user.bb\0v22");
        expected.extend_from_slice(&[0x09, 0x04]);
        expected.extend_from_slice(b"user.ccc\0v333");

        assert_eq!(encoded_xattr_blob(pairs.clone()), expected);

        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(pairs));
        assert_flist_entry_round_trip(entry, &xattr_options_for_test());
    }

    #[test]
    fn binary_xattr_value_with_embedded_nul_survives_intact() {
        // §4.3, measured: `user.bin` = `A\0B\0C`, encoded as
        // `00 01 09 05 user.bin\0 41 00 42 00 43`. `datum_len` is
        // authoritative: the value is NOT NUL-terminated and its interior
        // NULs are payload, so anything that treats the value as a C
        // string truncates it at the first byte.
        let pair = XattrPair::inline("user.bin", vec![b'A', 0x00, b'B', 0x00, b'C']);
        let mut expected: Vec<u8> = vec![0x00, 0x01, 0x09, 0x05];
        expected.extend_from_slice(b"user.bin\0");
        expected.extend_from_slice(&[0x41, 0x00, 0x42, 0x00, 0x43]);
        assert_eq!(encoded_xattr_blob(vec![pair.clone()]), expected);

        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(vec![pair]));
        assert_flist_entry_round_trip(entry, &xattr_options_for_test());
    }

    #[test]
    fn xattr_value_at_the_inline_limit_stays_inline() {
        // §4.5: the cut is at 32 bytes INCLUSIVE (rsync's
        // `MAX_FULL_DATUM`). 32 travels inline; 33 would be a digest plus
        // an out-of-band datum. Pin the boundary itself, since an
        // off-by-one here produces a wire that stock rsync mis-reads
        // rather than an error we would notice.
        assert_eq!(MAX_FULL_DATUM, 32, "rsync's MAX_FULL_DATUM, measured");
        let value = vec![b'L'; MAX_FULL_DATUM];
        let pair = XattrPair::inline("user.at_limit", value.clone());
        let blob = encoded_xattr_blob(vec![pair.clone()]);
        assert!(
            blob.ends_with(&value),
            "a 32-byte value must appear inline, in full, at the end of the blob"
        );

        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(vec![pair]));
        assert_flist_entry_round_trip(entry, &xattr_options_for_test());
    }

    #[test]
    fn xattr_value_one_byte_over_the_limit_becomes_a_digest_in_the_entry() {
        // X.2b. One byte over the threshold the entry stops carrying the
        // value and carries MD5 of it instead, while `datum_len` still
        // reports the real length. Pinned against the exact byte layout
        // measured in `06-xattr-oob-wire-evidence.md` §1.
        let value = vec![b'L'; MAX_FULL_DATUM + 1];
        let blob = encoded_xattr_blob(vec![XattrPair::inline("user.long", value.clone())]);

        let mut expected: Vec<u8> = vec![0x00, 0x01, 0x0a, 0x21]; // marker, count, name_len, datum_len=33
        expected.extend_from_slice(b"user.long\0");
        expected.extend_from_slice(&xattr_value_digest(&value));
        assert_eq!(
            blob, expected,
            "over the threshold the entry must carry the digest, not the value"
        );

        // The blob is shorter than the value it stands for: that is the
        // whole point of the split form.
        assert_eq!(blob.len(), 4 + 10 + XATTR_DIGEST_LEN);
        assert!(
            !blob.ends_with(&value),
            "the value itself must NOT be in the entry"
        );

        // And it decodes back as deferred, not as a 16-byte value.
        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair::inline(
            "user.long",
            value.clone(),
        )]));
        let opts = xattr_options_for_test();
        let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let (outcome, consumed) =
            decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new()).expect("decode");
        assert_eq!(consumed, bytes.len());
        match outcome {
            FileListDecodeOutcome::Entry(d) => {
                let pairs = match d.xattrs.expect("xattrs present") {
                    XattrWireEntry::Literal(pairs) => pairs,
                    other => panic!("expected a literal xattr set, got {other:?}"),
                };
                assert_eq!(pairs.len(), 1);
                assert_eq!(
                    pairs[0].datum,
                    XattrDatum::Deferred {
                        len: MAX_FULL_DATUM + 1,
                        digest: xattr_value_digest(&value),
                    },
                    "the entry alone cannot yield the bytes, and must not pretend otherwise"
                );
                assert_eq!(pairs[0].datum.len(), MAX_FULL_DATUM + 1);
                assert!(pairs[0].datum.bytes().is_none());
            }
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[test]
    fn xattr_digest_in_the_entry_is_md5_of_the_value() {
        // `06-xattr-oob-wire-evidence.md` §1: the 16 bytes are MD5, taken
        // from the capture rather than assumed. This pins the exact digest
        // observed on the wire for the exact value that produced it, so a
        // future switch to another 16-byte hash cannot pass quietly.
        let value: Vec<u8> = b"ABCDEFGHIJ".repeat(4);
        assert_eq!(value.len(), 40);
        assert_eq!(
            xattr_value_digest(&value),
            [
                0xd4, 0x4d, 0xa2, 0xc1, 0x55, 0x5c, 0x20, 0xff, 0xe8, 0xb7, 0x75, 0x33, 0x04, 0x53,
                0x5f, 0x5a,
            ],
            "measured on rsync 3.2.7 for user.long = \"ABCDEFGHIJ\" * 4"
        );

        let blob = encoded_xattr_blob(vec![XattrPair::inline("user.long", value.clone())]);
        let mut expected: Vec<u8> = vec![0x00, 0x01, 0x0a, 0x28];
        expected.extend_from_slice(b"user.long\0");
        expected.extend_from_slice(&[
            0xd4, 0x4d, 0xa2, 0xc1, 0x55, 0x5c, 0x20, 0xff, 0xe8, 0xb7, 0x75, 0x33, 0x04, 0x53,
            0x5f, 0x5a,
        ]);
        assert_eq!(
            blob, expected,
            "blob diverges from the captured rsync bytes"
        );
    }

    // -------------------------------------------------------------------------
    // X.2b - the out-of-band datum section.
    //
    // Byte sequences below come from captures taken on rsync 3.2.7 and
    // written up in `06-xattr-oob-wire-evidence.md`. The measurements that
    // matter most are the ones that separated a skip delta from an
    // absolute index (§2), because the two agree on every simple case and
    // only diverge when large values are not adjacent.
    // -------------------------------------------------------------------------

    #[test]
    fn datum_section_skip_is_a_delta_not_an_index() {
        // Measured cases F and H. Large attributes at list positions 0 and
        // 2 emit skips `1, 2`; at 0 and 4 they emit `1, 4`. Absolute
        // indices would have produced `1, 3` and `1, 5`. This is the pin
        // that stops the easy misreading, since every single-attribute
        // case emits `1` under either interpretation.
        let big_a = vec![b'A'; 40];
        let big_c = vec![b'C'; 44];

        // F: a_big, b_small, c_big
        let pairs_f = vec![
            XattrPair::inline("user.a_big", big_a.clone()),
            XattrPair::inline("user.b_small", b"s".to_vec()),
            XattrPair::inline("user.c_big", big_c.clone()),
        ];
        let mut expected_f: Vec<u8> = vec![0x01, 0x28];
        expected_f.extend_from_slice(&big_a);
        expected_f.extend_from_slice(&[0x02, 0x2c]);
        expected_f.extend_from_slice(&big_c);
        expected_f.push(0x00);
        assert_eq!(
            encode_xattr_datum_section(&pairs_f),
            expected_f,
            "skips must be 1 then 2, not 1 then 3"
        );

        // H: a_big, three smalls, e_big
        let pairs_h = vec![
            XattrPair::inline("user.a_big", big_a.clone()),
            XattrPair::inline("user.b_s", b"s".to_vec()),
            XattrPair::inline("user.c_s", b"s".to_vec()),
            XattrPair::inline("user.d_s", b"s".to_vec()),
            XattrPair::inline("user.e_big", big_c.clone()),
        ];
        let mut expected_h: Vec<u8> = vec![0x01, 0x28];
        expected_h.extend_from_slice(&big_a);
        expected_h.extend_from_slice(&[0x04, 0x2c]);
        expected_h.extend_from_slice(&big_c);
        expected_h.push(0x00);
        assert_eq!(
            encode_xattr_datum_section(&pairs_h),
            expected_h,
            "skips must be 1 then 4, not 1 then 5"
        );
    }

    #[test]
    fn datum_section_skip_is_a_varint_not_a_byte() {
        // Measured case I: 130 small attributes followed by a large one
        // produce a skip of 131, which appears on the wire as the two-byte
        // varint `80 83`. A single byte would have been `83`. Under 128
        // the two encodings coincide, which is why this needs a list this
        // long to pin at all.
        let mut pairs: Vec<XattrPair> = (0..130)
            .map(|i| XattrPair::inline(format!("user.s{i:03}"), b"x".to_vec()))
            .collect();
        pairs.push(XattrPair::inline("user.zbig", vec![b'Z'; 40]));

        let section = encode_xattr_datum_section(&pairs);
        assert_eq!(
            &section[..3],
            &[0x80, 0x83, 0x28],
            "skip 131 must be the varint 80 83, then the length"
        );
        assert_eq!(
            decode_varint(&section[..2]).unwrap(),
            (131, 2),
            "and it must decode back to 131"
        );
    }

    #[test]
    fn datum_section_with_only_small_values_is_a_bare_terminator() {
        // The finding the plan did not predict. The section is keyed on
        // the entry having xattrs at all (the ITEM_REPORT_XATTR iflag),
        // not on any of them being large, so a file with nothing but small
        // attributes still emits one byte. Measured as the difference
        // between 16 and 17 zero bytes before the compressed payload.
        // Emitting nothing here would desynchronise the stream by exactly
        // one byte, which is the hardest kind of bug to see.
        let pairs = vec![
            XattrPair::inline("user.a", b"v1".to_vec()),
            XattrPair::inline("user.b", vec![b'x'; MAX_FULL_DATUM]),
        ];
        assert_eq!(
            encode_xattr_datum_section(&pairs),
            vec![0x00],
            "a section with no large values is still one terminator byte"
        );
        assert_eq!(
            encode_xattr_datum_section(&[]),
            vec![0x00],
            "and so is an empty attribute list, when the caller emits a section at all"
        );
    }

    #[test]
    fn entry_plus_section_reconstructs_every_value() {
        // The end-to-end shape: encode an entry and its section the way a
        // sender would, decode both the way a receiver would, and end up
        // with exactly the attributes we started from. Mixed sizes, in the
        // interleaved order that made the skip encoding observable.
        let originals = vec![
            XattrPair::inline("user.a_small", b"s1".to_vec()),
            XattrPair::inline("user.b_big", vec![b'B'; 50]),
            XattrPair::inline("user.c_edge", vec![b'E'; MAX_FULL_DATUM]),
            XattrPair::inline(
                "user.d_huge",
                (0u8..=255).cycle().take(1000).collect::<Vec<u8>>(),
            ),
        ];
        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(originals.clone()));
        let opts = xattr_options_for_test();

        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let section_bytes = encode_xattr_datum_section(&originals);

        let (outcome, consumed) =
            decode_file_list_entry(&entry_bytes, &opts, &mut FileListCodecState::new())
                .expect("decode");
        assert_eq!(consumed, entry_bytes.len());
        let mut decoded = match outcome {
            FileListDecodeOutcome::Entry(d) => match d.xattrs.expect("xattrs present") {
                XattrWireEntry::Literal(pairs) => pairs,
                other => panic!("expected a literal xattr set, got {other:?}"),
            },
            other => panic!("expected Entry, got {other:?}"),
        };

        // Before the section lands, the two large values are known only by
        // length and digest.
        assert!(matches!(decoded[0].datum, XattrDatum::Inline(_)));
        assert!(matches!(decoded[1].datum, XattrDatum::Deferred { .. }));
        assert!(matches!(decoded[2].datum, XattrDatum::Inline(_)));
        assert!(matches!(decoded[3].datum, XattrDatum::Deferred { .. }));

        let used = resolve_xattr_datum_section(&section_bytes, &mut decoded).expect("resolve");
        assert_eq!(used, section_bytes.len(), "section fully consumed");
        assert_eq!(decoded, originals, "every value must come back intact");
    }

    #[test]
    fn datum_section_rejects_bytes_that_do_not_match_the_digest() {
        // The entry already carried MD5 of the value, so the split form
        // hands us an integrity check the inline form never had. A single
        // flipped byte in the section must be refused, not applied.
        let value = vec![b'B'; 50];
        let originals = vec![XattrPair::inline("user.big", value)];
        let mut decoded = decode_pairs_from_entry(&originals);

        let mut section = encode_xattr_datum_section(&originals);
        let last = section.len() - 2; // inside the payload, before the terminator
        section[last] ^= 0x01;

        match resolve_xattr_datum_section(&section, &mut decoded) {
            Err(RealWireError::XattrDatumDigestMismatch { name }) => {
                assert_eq!(name, "user.big");
            }
            other => panic!("expected XattrDatumDigestMismatch, got {other:?}"),
        }
    }

    /// Round-trip helper: encode an entry carrying `pairs`, decode it, and
    /// hand back the decoded attribute list (large values still deferred).
    fn decode_pairs_from_entry(pairs: &[XattrPair]) -> Vec<XattrPair> {
        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(pairs.to_vec()));
        let opts = xattr_options_for_test();
        let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        match decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new())
            .expect("decode")
            .0
        {
            FileListDecodeOutcome::Entry(d) => match d.xattrs.expect("xattrs present") {
                XattrWireEntry::Literal(pairs) => pairs,
                other => panic!("expected a literal xattr set, got {other:?}"),
            },
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[test]
    fn hostile_datum_sections_error_and_never_panic() {
        // Fail-closed sweep over the section's own peer-supplied fields,
        // matching the stance the entry blob already takes.
        let originals = vec![
            XattrPair::inline("user.a_small", b"s".to_vec()),
            XattrPair::inline("user.b_big", vec![b'B'; 40]),
        ];

        // A skip that walks past the end of the attribute list.
        let mut d = decode_pairs_from_entry(&originals);
        let mut b = encode_varint(9);
        b.extend_from_slice(&encode_varint(40));
        b.extend_from_slice(&[b'B'; 40]);
        b.extend_from_slice(&encode_varint(0));
        assert!(matches!(
            resolve_xattr_datum_section(&b, &mut d),
            Err(RealWireError::XattrDatumSectionInvalid { .. })
        ));

        // A negative skip.
        let mut d = decode_pairs_from_entry(&originals);
        let mut b = encode_varint(-1);
        b.extend_from_slice(&encode_varint(1));
        b.push(b'x');
        assert!(matches!(
            resolve_xattr_datum_section(&b, &mut d),
            Err(RealWireError::XattrDatumSectionInvalid { .. })
        ));

        // Bytes offered for an attribute whose value already rode inline
        // (skip 1 lands on `user.a_small`).
        let mut d = decode_pairs_from_entry(&originals);
        let mut b = encode_varint(1);
        b.extend_from_slice(&encode_varint(1));
        b.push(b's');
        b.extend_from_slice(&encode_varint(0));
        match resolve_xattr_datum_section(&b, &mut d) {
            Err(RealWireError::XattrDatumUnexpected { name, .. }) => {
                assert_eq!(name, "user.a_small");
            }
            other => panic!("expected XattrDatumUnexpected, got {other:?}"),
        }

        // A length that disagrees with what the entry declared.
        let mut d = decode_pairs_from_entry(&originals);
        let mut b = encode_varint(2);
        b.extend_from_slice(&encode_varint(39));
        b.extend_from_slice(&[b'B'; 39]);
        b.extend_from_slice(&encode_varint(0));
        assert!(matches!(
            resolve_xattr_datum_section(&b, &mut d),
            Err(RealWireError::XattrDatumUnexpected { .. })
        ));

        // A second record for an attribute already resolved: the first
        // pass makes it inline, so the second must be refused rather than
        // silently overwriting it.
        let mut d = decode_pairs_from_entry(&originals);
        let one = {
            let mut b = encode_varint(2);
            b.extend_from_slice(&encode_varint(40));
            b.extend_from_slice(&[b'B'; 40]);
            b
        };
        let mut b = one.clone();
        b.extend_from_slice(&encode_varint(0)); // skip 0 would terminate, so re-target
        let mut twice = one.clone();
        twice.extend_from_slice(&encode_varint(1)); // lands on index 2+1, out of range
        twice.extend_from_slice(&encode_varint(40));
        twice.extend_from_slice(&[b'B'; 40]);
        twice.extend_from_slice(&encode_varint(0));
        assert!(matches!(
            resolve_xattr_datum_section(&twice, &mut d),
            Err(RealWireError::XattrDatumSectionInvalid { .. })
        ));
        // (the single-record form is the legal one)
        let mut d2 = decode_pairs_from_entry(&originals);
        assert!(resolve_xattr_datum_section(&b, &mut d2).is_ok());
    }

    #[test]
    fn truncated_datum_section_is_recoverable_not_fatal() {
        // Same contract as the entry blob: the section is read from a
        // buffer refilled one MSG_DATA frame at a time, so every prefix
        // that cuts into it must read as a truncation the driver can
        // retry, never as a hostile record.
        let originals = vec![XattrPair::inline("user.big", vec![b'B'; 60])];
        let section = encode_xattr_datum_section(&originals);

        for cut in 0..section.len() {
            let mut d = decode_pairs_from_entry(&originals);
            match resolve_xattr_datum_section(&section[..cut], &mut d) {
                Err(RealWireError::TruncatedBuffer { .. }) => {}
                other => panic!("section cut at {cut} must be recoverable, got {other:?}"),
            }
        }

        let mut d = decode_pairs_from_entry(&originals);
        assert_eq!(
            resolve_xattr_datum_section(&section, &mut d).expect("complete section"),
            section.len()
        );
        assert_eq!(d, originals);
    }

    #[test]
    fn abbreviated_xattr_back_reference_decodes_unresolved() {
        // `xattrs.c::send_xattr` opens with `write_varint(ndx + 1)`: a
        // non-zero value means "same list as a previously sent entry" and
        // what follows is an index, not a list. The codec keeps it as
        // `Reference(ndx)` without resolving it; the product driver
        // re-refuses it with the same error as before (see
        // native_driver), so single-file behaviour is unchanged.
        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(vec![]));
        let opts = xattr_options_for_test();
        let mut bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        // Replace the two-byte empty literal (`00 00`) with the one-byte
        // reference marker `03` (= index 2).
        assert_eq!(&bytes[bytes.len() - 2..], &[0x00, 0x00]);
        bytes.truncate(bytes.len() - 1);
        let last = bytes.len() - 1;
        bytes[last] = 0x03;

        let (outcome, consumed) =
            decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new())
                .expect("a back-reference decodes unresolved");
        assert_eq!(consumed, bytes.len(), "the reference is the whole blob");
        match outcome {
            FileListDecodeOutcome::Entry(d) => {
                assert_eq!(d.xattrs, Some(XattrWireEntry::Reference(2)));
                let reencoded = encode_file_list_entry(&d, &opts, &mut FileListCodecState::new());
                assert_eq!(reencoded, bytes, "a reference round-trips byte for byte");
            }
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[test]
    fn hostile_xattr_lengths_error_and_never_panic() {
        // Fail-closed sweep over the three peer-supplied lengths, in the
        // spirit of `negative_symlink_target_len_errors_not_panics` and of
        // audit S1 (peer-supplied symlink targets materialised without
        // sanitisation). Each case must produce a typed error; none may
        // panic, wrap around, or allocate on the declared size.
        let opts = xattr_options_for_test();
        let mut base = baseline_entry();
        base.xattrs = Some(XattrWireEntry::Literal(vec![]));
        let prefix = {
            let bytes = encode_file_list_entry(&base, &opts, &mut FileListCodecState::new());
            bytes[..bytes.len() - 2].to_vec() // drop the `00 00` blob
        };

        let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();

        // Negative count.
        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(-1));
        cases.push(("negative count", b));

        // Negative name_len.
        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(1));
        b.extend_from_slice(&encode_varint(-1));
        b.extend_from_slice(&encode_varint(1));
        b.push(b'x');
        cases.push(("negative name_len", b));

        // name_len == 0: the NUL rsync counts cannot fit.
        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(1));
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(0));
        cases.push(("zero name_len", b));

        // Negative datum_len.
        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(1));
        b.extend_from_slice(&encode_varint(6));
        b.extend_from_slice(&encode_varint(-1));
        b.extend_from_slice(b"user.a\0");
        cases.push(("negative datum_len", b));

        // name_len + datum_len past the end of the buffer.
        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(1));
        b.extend_from_slice(&encode_varint(120));
        b.extend_from_slice(&encode_varint(4));
        b.extend_from_slice(b"user.a\0v1");
        cases.push(("lengths past end of buffer", b));

        // A count far larger than the bytes that follow: must run out of
        // buffer and stop, not spin or pre-allocate.
        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(100_000));
        cases.push(("count with no payload", b));

        // Truncated mid-name.
        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.extend_from_slice(&encode_varint(1));
        b.extend_from_slice(&encode_varint(7));
        b.extend_from_slice(&encode_varint(2));
        b.extend_from_slice(b"use");
        cases.push(("truncated mid-name", b));

        // Blob header cut off entirely.
        cases.push(("empty blob", prefix.clone()));

        for (label, buf) in cases {
            match decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()) {
                Err(_) => {}
                Ok(other) => panic!("{label}: expected a typed error, decoded {other:?}"),
            }
        }
    }

    #[test]
    fn xattr_wire_limits_reject_before_stream_buffer_growth() {
        // Count is rejected before reserving or waiting for any records.
        let mut too_many = encode_varint(0);
        too_many.extend_from_slice(&encode_varint((MAX_XATTR_PAIRS + 1) as i32));
        assert!(matches!(
            decode_xattr_blob(&too_many),
            Err(RealWireError::InvalidXattrField { field: "count", .. })
        ));

        // name_len includes the trailing NUL, hence the policy + 1 wire cap.
        let mut long_name = encode_varint(0);
        long_name.extend_from_slice(&encode_varint(1));
        long_name.extend_from_slice(&encode_varint((MAX_XATTR_NAME_LEN + 2) as i32));
        long_name.extend_from_slice(&encode_varint(0));
        assert!(matches!(
            decode_xattr_blob(&long_name),
            Err(RealWireError::InvalidXattrField {
                field: "name_len",
                ..
            })
        ));

        // Deferred values carry only a digest in the file list. Their declared
        // sizes must still count toward the 1 MiB policy before the receiver
        // waits for an arbitrarily large out-of-band section.
        let half_plus = MAX_XATTR_TOTAL_BYTES / 2 + 1;
        let mut oversized_total = encode_varint(0);
        oversized_total.extend_from_slice(&encode_varint(2));
        for name in [b"user.a\0".as_slice(), b"user.b\0".as_slice()] {
            oversized_total.extend_from_slice(&encode_varint(name.len() as i32));
            oversized_total.extend_from_slice(&encode_varint(half_plus as i32));
            oversized_total.extend_from_slice(name);
            oversized_total.extend_from_slice(&[0u8; XATTR_DIGEST_LEN]);
        }
        assert!(matches!(
            decode_xattr_blob(&oversized_total),
            Err(RealWireError::InvalidXattrField {
                field: "total_datum_len",
                ..
            })
        ));
    }

    #[test]
    fn truncated_xattr_blob_is_recoverable_but_a_bogus_one_is_not() {
        // The file list is decoded from a buffer refilled one MSG_DATA
        // frame at a time, and `receive_file_list_single_file` retries
        // only on `TruncatedBuffer` / `InvalidNameLen` /
        // `InvalidAlgoListLen`. So the split between "come back with more
        // bytes" and "abort" is not cosmetic: classify a frame boundary
        // as fatal and a perfectly good transfer dies; classify a hostile
        // length as recoverable and the driver pulls frames forever.
        //
        // If that allowlist in `native_driver.rs` ever changes, this test
        // is what should stop it.
        let opts = xattr_options_for_test();
        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair::inline(
            "user.aeroftp.test",
            b"v1".to_vec(),
        )]));
        let full = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());

        // Every prefix that cuts into the blob must read as a truncation.
        let blob_starts = full.len() - 24;
        for cut in blob_starts..full.len() {
            match decode_file_list_entry(&full[..cut], &opts, &mut FileListCodecState::new()) {
                Err(RealWireError::TruncatedBuffer { .. }) => {}
                other => panic!(
                    "a blob cut at byte {cut} of {} must be recoverable, got {other:?}",
                    full.len()
                ),
            }
        }
        // And the whole thing decodes once the last byte is there.
        let (_, consumed) = decode_file_list_entry(&full, &opts, &mut FileListCodecState::new())
            .expect("complete blob decodes");
        assert_eq!(consumed, full.len());

        // A structurally impossible length must NOT be recoverable, or
        // the driver would sit in a frame-pull loop against a hostile
        // peer instead of failing.
        let mut bogus = full[..blob_starts].to_vec();
        bogus.extend_from_slice(&encode_varint(0)); // marker
        bogus.extend_from_slice(&encode_varint(1)); // count
        bogus.extend_from_slice(&encode_varint(-1)); // name_len
        bogus.extend_from_slice(&encode_varint(2)); // datum_len
        match decode_file_list_entry(&bogus, &opts, &mut FileListCodecState::new()) {
            Err(RealWireError::InvalidXattrField { field, .. }) => {
                assert_eq!(field, "name_len");
            }
            other => panic!("a negative name_len must abort, got {other:?}"),
        }
    }

    #[test]
    fn xattr_name_without_its_nul_is_refused() {
        // `name_len` counts a trailing NUL. A name whose last byte is not
        // NUL means the declared length disagrees with the content, which
        // is how a crafted blob would shift every following field.
        // Mirrors the `name[name_len-1] != '\0'` guard in
        // `xattrs.c::recv_xattr`.
        let opts = xattr_options_for_test();
        let mut base = baseline_entry();
        base.xattrs = Some(XattrWireEntry::Literal(vec![]));
        let mut buf = {
            let bytes = encode_file_list_entry(&base, &opts, &mut FileListCodecState::new());
            bytes[..bytes.len() - 2].to_vec()
        };
        buf.extend_from_slice(&encode_varint(0)); // marker
        buf.extend_from_slice(&encode_varint(1)); // count
        buf.extend_from_slice(&encode_varint(6)); // name_len, no room for a NUL
        buf.extend_from_slice(&encode_varint(2)); // datum_len
        buf.extend_from_slice(b"user.a"); // ...and indeed no NUL
        buf.extend_from_slice(b"v1");

        match decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()) {
            Err(RealWireError::XattrNameNotNulTerminated { name_len }) => {
                assert_eq!(name_len, 6);
            }
            other => panic!("expected XattrNameNotNulTerminated, got {other:?}"),
        }
    }

    #[test]
    fn symlink_entry_carries_the_xattr_blob_too() {
        // rsync gates the blob on `preserve_xattrs` alone: unlike ACLs,
        // which `send_acl` skips for symlinks, xattrs are sent for symlink
        // entries as well. A symlink carries no flist checksum, so here
        // the blob follows the target directly - the one shape where the
        // two optional tails are adjacent.
        //
        // **Provenance**: unlike every other pin in this block, this one
        // is read off `send_file_name`'s call order in rsync 3.2.7 rather
        // than measured - §4 of the evidence doc never captured a symlink
        // under `-X`, because on Linux a symlink cannot hold a `user.*`
        // attribute and the capture used `user.aeroftp.test`. The shape
        // is not in doubt (the blob is unconditional once `-X` is on) but
        // it is the one xattr claim here without bytes behind it, so X.6
        // should cover a symlink in the Docker fixture, where a
        // privileged `security.*` attribute is reachable.
        let target = "rel/tgt.bin".to_string();
        let mut entry = baseline_entry();
        entry.path = b"pin.lnk".to_vec();
        entry.mode = S_IFLNK | 0o777;
        entry.size = target.len() as i64;
        entry.checksum = vec![];
        entry.symlink_target = Some(target.clone().into_bytes());
        entry.xattrs = Some(XattrWireEntry::Literal(vec![]));

        let opts = xattr_options_for_test();
        let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        assert_eq!(
            &bytes[bytes.len() - 2..],
            &[0x00, 0x00],
            "the blob must still be present on a symlink entry"
        );
        assert!(
            bytes[..bytes.len() - 2].ends_with(target.as_bytes()),
            "and it must sit after the symlink target, with no checksum between"
        );
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    #[should_panic(expected = "did not negotiate -X")]
    fn encoding_xattrs_without_negotiating_them_is_a_caller_bug() {
        // Emitting the blob to a peer that never asked for `-X` would
        // desynchronise the stream; dropping it silently would lose
        // metadata the caller attached. Neither is acceptable, so the
        // combination is refused outright.
        let mut entry = baseline_entry();
        entry.xattrs = Some(XattrWireEntry::Literal(vec![XattrPair::inline(
            "user.a",
            b"v1".to_vec(),
        )]));
        let _ = encode_file_list_entry(
            &entry,
            &frozen_oracle_options_for_test(),
            &mut FileListCodecState::new(),
        );
    }

    #[test]
    fn encode_file_list_entry_round_trip_with_long_name() {
        let mut entry = baseline_entry();
        entry.flags |= XMIT_LONG_NAME;
        entry.path = "a".repeat(300).into_bytes();
        let opts = frozen_oracle_options_for_test();
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn encode_file_list_entry_round_trip_with_same_name_full_prefix_match() {
        let mut entry = baseline_entry();
        entry.flags |= XMIT_SAME_NAME;
        entry.path = b"upload.bin".to_vec();
        let opts = frozen_oracle_options_for_test();
        // l1 should equal full path length, suffix length 0.
        assert_flist_entry_round_trip_from(entry, &opts, &state_after_name("upload.bin"));
    }

    #[test]
    fn encode_file_list_entry_round_trip_with_same_name_partial_prefix() {
        let mut entry = baseline_entry();
        entry.flags |= XMIT_SAME_NAME;
        entry.path = b"upload.bin".to_vec();
        // Common prefix "upload." (7 bytes), suffix "bin".
        let opts = frozen_oracle_options_for_test();
        assert_flist_entry_round_trip_from(entry, &opts, &state_after_name("upload.txt"));
    }

    #[test]
    fn encode_file_list_entry_round_trip_same_time_omits_mtime() {
        let mut entry = baseline_entry();
        entry.flags |= XMIT_SAME_TIME;
        let opts = frozen_oracle_options_for_test();
        // Gated out on the wire: the decoder takes the mtime from the
        // previous entry, so the round trip holds only against that state.
        let previous = FileListCodecState {
            mtime: entry.mtime,
            ..state_after_name("previous.bin")
        };
        assert_flist_entry_round_trip_from(entry, &opts, &previous);
    }

    #[test]
    fn encode_file_list_entry_round_trip_same_mode_omits_mode_field() {
        let mut entry = baseline_entry();
        entry.flags |= XMIT_SAME_MODE;
        let opts = frozen_oracle_options_for_test();
        let previous = FileListCodecState {
            mode: entry.mode,
            ..state_after_name("previous.bin")
        };
        assert_flist_entry_round_trip_from(entry, &opts, &previous);
    }

    #[test]
    fn encode_file_list_entry_round_trip_no_uid_no_gid_preservation() {
        // HARDENING: flags must be non-zero to avoid triggering the
        // terminator path. XMIT_TOP_DIR = 1 << 0 is harmless here and
        // the decoder ignores it for regular files. The point of this
        // test is the decoder option toggle, not the flag value.
        let entry = FileListEntry {
            flags: XMIT_TOP_DIR,
            path: b"x.bin".to_vec(),
            size: 42,
            mtime: 1_700_000_000,
            mtime_nsec: None,
            mode: 0o100_600,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![0; 16],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let mut opts = FileListDecodeOptions::frozen_oracle_default();
        opts.preserve_uid = false;
        opts.preserve_gid = false;
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn encode_file_list_entry_round_trip_no_checksum() {
        let mut entry = baseline_entry();
        entry.checksum = Vec::new();
        let mut opts = FileListDecodeOptions::frozen_oracle_default();
        opts.always_checksum = false;
        opts.csum_len = 0;
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn encode_file_list_entry_round_trip_classic_flags_no_extended() {
        let entry = FileListEntry {
            // Lower-byte flags only, no XMIT_EXTENDED_FLAGS bit.
            flags: XMIT_SAME_GID,
            path: b"small.txt".to_vec(),
            size: 100,
            mtime: 1_700_000_000,
            mtime_nsec: None,
            mode: 0o100_644,
            uid: Some(1000),
            uid_name: None,
            gid: Some(0), // gated out by SAME_GID: inherited from the zero start state
            gid_name: None,
            checksum: vec![],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let mut opts = FileListDecodeOptions::frozen_oracle_default();
        opts.xfer_flags_as_varint = false;
        opts.always_checksum = false;
        opts.csum_len = 0;
        opts.preserve_gid = true;
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn encode_file_list_entry_round_trip_classic_flags_with_extended() {
        let entry = FileListEntry {
            flags: XMIT_EXTENDED_FLAGS | XMIT_USER_NAME_FOLLOWS | XMIT_MOD_NSEC,
            path: b"ext.txt".to_vec(),
            size: 100,
            mtime: 1_700_000_000,
            mtime_nsec: Some(0),
            mode: 0o100_644,
            uid: Some(1000),
            uid_name: Some("u".to_string()),
            gid: Some(1000),
            gid_name: None,
            checksum: vec![],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        };
        let mut opts = FileListDecodeOptions::frozen_oracle_default();
        opts.xfer_flags_as_varint = false;
        opts.always_checksum = false;
        opts.csum_len = 0;
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn encode_file_list_terminator_round_trip_varint_mode() {
        let mut opts = FileListDecodeOptions::frozen_oracle_default();
        opts.xfer_flags_as_varint = true;
        let bytes = encode_file_list_terminator(&opts);
        // B.2 fix: terminator in varint mode is 2 bytes (flags varint(0)
        // + io_error count varint(0)) per write_end_of_flist semantics.
        assert_eq!(bytes, vec![0x00, 0x00]);
        let (outcome, consumed) =
            decode_file_list_entry(&bytes, &opts, &mut FileListCodecState::new()).unwrap();
        assert!(matches!(
            outcome,
            FileListDecodeOutcome::EndOfList { io_error: 0 }
        ));
        assert_eq!(consumed, 2);
    }

    #[test]
    fn encode_file_list_terminator_round_trip_classic_mode() {
        let mut opts = FileListDecodeOptions::frozen_oracle_default();
        opts.xfer_flags_as_varint = false;
        let bytes = encode_file_list_terminator(&opts);
        assert_eq!(bytes, vec![0x00]);
    }

    #[test]
    fn compute_flist_name_split_handles_disjoint_paths() {
        let (l1, suffix) = compute_flist_name_split(b"foo.txt", Some(b"bar.txt"), true);
        assert_eq!(l1, 0);
        assert_eq!(suffix, b"foo.txt");
    }

    #[test]
    fn compute_flist_name_split_caps_at_255_bytes() {
        let prev = vec![b'x'; 300];
        let entry = vec![b'x'; 300];
        let (l1, suffix) = compute_flist_name_split(&entry, Some(&prev), true);
        assert_eq!(l1, 255);
        assert_eq!(suffix.len(), 45);
    }

    // -------------------------------------------------------------------------
    // ACL B1: wire codec and default-off negotiation.
    //
    // The 14-byte access-ACL blob was measured against rsync 3.2.7 on
    // 2026-08-27 (`user:nobody:r--` after checksum). The encoder must
    // reproduce those bytes; the decoder must round-trip them without
    // resolving references.
    // -------------------------------------------------------------------------

    const MEASURED_ACL_NOBODY: &[u8] = &[
        0x00, 0x10, 0x01, 0xc0, 0xfe, 0xff, 0x13, 0x06, 0x6e, 0x6f, 0x62, 0x6f, 0x64, 0x79,
    ];

    fn nobody_named_user() -> AclNamedEntry {
        AclNamedEntry {
            id: 65534,
            principal: AclPrincipal::User,
            access: 4,
            name: Some("nobody".to_string()),
        }
    }

    fn nobody_access_acl() -> FileListAcls {
        FileListAcls {
            access: AclWireEntry::Literal(RsyncAcl {
                names: vec![nobody_named_user()],
                ..RsyncAcl::empty()
            }),
            default: None,
        }
    }

    fn acl_options_for_test() -> FileListDecodeOptions {
        let mut opts = frozen_oracle_options_for_test();
        opts.preserve_acls = true;
        opts
    }

    fn encoded_acl_blob(acls: FileListAcls) -> Vec<u8> {
        let mut without = baseline_entry();
        without.acls = None;
        let base = encode_file_list_entry(
            &without,
            &frozen_oracle_options_for_test(),
            &mut FileListCodecState::new(),
        );

        let mut with = baseline_entry();
        with.acls = Some(acls);
        let full = encode_file_list_entry(
            &with,
            &acl_options_for_test(),
            &mut FileListCodecState::new(),
        );

        assert!(
            full.starts_with(&base),
            "the ACL blob must be appended after an otherwise identical entry"
        );
        full[base.len()..].to_vec()
    }

    #[test]
    fn acl_blob_matches_measured_rsync_bytes() {
        assert_eq!(encoded_acl_blob(nobody_access_acl()), MEASURED_ACL_NOBODY);
    }

    #[test]
    fn acl_then_empty_xattr_matches_measured_ax_tail() {
        let mut without = baseline_entry();
        without.acls = None;
        without.xattrs = None;
        let base = encode_file_list_entry(
            &without,
            &frozen_oracle_options_for_test(),
            &mut FileListCodecState::new(),
        );

        let mut with = baseline_entry();
        with.acls = Some(nobody_access_acl());
        with.xattrs = Some(XattrWireEntry::Literal(vec![]));
        let mut opts = acl_options_for_test();
        opts.preserve_xattrs = true;
        let full = encode_file_list_entry(&with, &opts, &mut FileListCodecState::new());

        assert_eq!(&full[..base.len()], &base[..]);
        let mut expected = MEASURED_ACL_NOBODY.to_vec();
        expected.extend_from_slice(&[0x00, 0x00]);
        assert_eq!(&full[base.len()..], expected.as_slice());
    }

    #[test]
    fn acl_literal_with_all_objects_and_named_user_and_group_round_trips() {
        let acls = FileListAcls {
            access: AclWireEntry::Literal(RsyncAcl {
                user_obj: Some(6),
                group_obj: Some(4),
                mask_obj: Some(6),
                other_obj: Some(4),
                names: vec![
                    nobody_named_user(),
                    AclNamedEntry {
                        id: 1000,
                        principal: AclPrincipal::Group,
                        access: 5,
                        name: Some("staff".to_string()),
                    },
                ],
            }),
            default: None,
        };
        let mut entry = baseline_entry();
        entry.acls = Some(acls);
        assert_flist_entry_round_trip(entry, &acl_options_for_test());
    }

    #[test]
    fn acl_nonzero_reference_round_trips_without_resolution() {
        let mut entry = baseline_entry();
        entry.acls = Some(FileListAcls {
            access: AclWireEntry::Reference(3),
            default: None,
        });
        assert_flist_entry_round_trip(entry, &acl_options_for_test());
        let blob = encoded_acl_blob(FileListAcls {
            access: AclWireEntry::Reference(3),
            default: None,
        });
        assert_eq!(blob, encode_varint(4));
    }

    #[test]
    fn acl_named_id_preserves_the_full_unsigned_32_bit_space() {
        let mut entry = baseline_entry();
        entry.acls = Some(FileListAcls {
            access: AclWireEntry::Literal(RsyncAcl {
                names: vec![AclNamedEntry {
                    id: u32::MAX - 1,
                    principal: AclPrincipal::User,
                    access: 4,
                    name: None,
                }],
                ..RsyncAcl::empty()
            }),
            default: None,
        });
        assert_flist_entry_round_trip(entry, &acl_options_for_test());
    }

    #[test]
    #[should_panic(expected = "negotiated -A but carries no access ACL")]
    fn acl_negotiated_without_access_model_panics_instead_of_losing_metadata() {
        let entry = baseline_entry();
        let _ = encode_file_list_entry(
            &entry,
            &acl_options_for_test(),
            &mut FileListCodecState::new(),
        );
    }

    #[test]
    #[should_panic(expected = "non-directory entry")]
    fn regular_entry_with_default_acl_panics_instead_of_dropping_it() {
        let mut entry = baseline_entry();
        entry.acls = Some(FileListAcls {
            access: AclWireEntry::Literal(RsyncAcl::empty()),
            default: Some(AclWireEntry::Literal(RsyncAcl::empty())),
        });
        let _ = encode_file_list_entry(
            &entry,
            &acl_options_for_test(),
            &mut FileListCodecState::new(),
        );
    }

    #[test]
    fn directory_carries_access_and_default_acl() {
        let acls = FileListAcls {
            access: AclWireEntry::Literal(RsyncAcl {
                names: vec![nobody_named_user()],
                ..RsyncAcl::empty()
            }),
            default: Some(AclWireEntry::Literal(RsyncAcl {
                user_obj: Some(7),
                group_obj: Some(5),
                mask_obj: Some(7),
                other_obj: Some(0),
                names: vec![],
            })),
        };
        let mut entry = baseline_entry();
        entry.mode = S_IFDIR | 0o755;
        entry.checksum = vec![];
        entry.acls = Some(acls);
        let mut opts = acl_options_for_test();
        opts.always_checksum = false;
        opts.csum_len = 0;
        assert_flist_entry_round_trip(entry, &opts);
    }

    #[test]
    fn symlink_with_acls_negotiated_emits_zero_acl_bytes() {
        let target = "rel/tgt.bin".to_string();
        let mut entry = baseline_entry();
        entry.mode = S_IFLNK | 0o777;
        entry.checksum = vec![];
        entry.symlink_target = Some(target.clone().into_bytes());
        entry.acls = None;
        entry.size = target.len() as i64;

        let off = frozen_oracle_options_for_test();
        let on = acl_options_for_test();
        let off_bytes = encode_file_list_entry(&entry, &off, &mut FileListCodecState::new());
        let on_bytes = encode_file_list_entry(&entry, &on, &mut FileListCodecState::new());
        assert_eq!(
            off_bytes, on_bytes,
            "symlink entries must not grow when -A is negotiated"
        );
        assert_flist_entry_round_trip(entry.clone(), &on);

        let mut ax_entry = entry;
        ax_entry.xattrs = Some(XattrWireEntry::Literal(vec![]));
        let mut ax_opts = on;
        ax_opts.preserve_xattrs = true;
        let ax_bytes = encode_file_list_entry(&ax_entry, &ax_opts, &mut FileListCodecState::new());
        assert_eq!(
            &ax_bytes[..on_bytes.len()],
            &on_bytes[..],
            "ACL must stay absent on a symlink even with -AX"
        );
        assert_eq!(&ax_bytes[on_bytes.len()..], &[0x00, 0x00]);
        assert_flist_entry_round_trip(ax_entry, &ax_opts);
    }

    #[test]
    fn truncated_acl_blob_is_recoverable_but_a_bogus_one_is_not() {
        let opts = acl_options_for_test();
        let mut entry = baseline_entry();
        entry.acls = Some(nobody_access_acl());
        let full = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let blob_starts = full.len() - MEASURED_ACL_NOBODY.len();
        for cut in blob_starts..full.len() {
            match decode_file_list_entry(&full[..cut], &opts, &mut FileListCodecState::new()) {
                Err(RealWireError::TruncatedBuffer { .. }) => {}
                other => panic!(
                    "an ACL cut at byte {cut} of {} must be recoverable, got {other:?}",
                    full.len()
                ),
            }
        }
        let (_, consumed) = decode_file_list_entry(&full, &opts, &mut FileListCodecState::new())
            .expect("complete ACL decodes");
        assert_eq!(consumed, full.len());

        for cut in 0..MEASURED_ACL_NOBODY.len() {
            match decode_acl_wire(&MEASURED_ACL_NOBODY[..cut]) {
                Err(RealWireError::TruncatedBuffer { .. }) => {}
                other => panic!("ACL blob prefix {cut} must be TruncatedBuffer, got {other:?}"),
            }
        }

        let mut bogus = full[..blob_starts].to_vec();
        bogus.extend_from_slice(&encode_varint(0));
        bogus.push(0x20);
        match decode_file_list_entry(&bogus, &opts, &mut FileListCodecState::new()) {
            Err(RealWireError::InvalidAclField { field, .. }) => {
                assert_eq!(field, "flags");
            }
            other => panic!("reserved ACL flag bits must abort, got {other:?}"),
        }
    }

    #[test]
    fn hostile_acl_fields_error_and_never_panic() {
        let opts = acl_options_for_test();
        let mut base = baseline_entry();
        base.acls = Some(nobody_access_acl());
        let prefix = {
            let bytes = encode_file_list_entry(&base, &opts, &mut FileListCodecState::new());
            bytes[..bytes.len() - MEASURED_ACL_NOBODY.len()].to_vec()
        };

        let mut cases: Vec<(&str, Vec<u8>, &'static str)> = Vec::new();

        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(-1));
        cases.push(("negative ndx", b, "ndx"));

        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.push(ACL_XMIT_USER_OBJ);
        b.extend_from_slice(&encode_varint(8));
        cases.push(("user_obj out of range", b, "user_obj"));

        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.push(ACL_XMIT_NAME_LIST);
        b.extend_from_slice(&encode_varint((MAX_ACL_NAMED_ENTRIES + 1) as i32));
        cases.push(("count above ceiling", b, "count"));

        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.push(ACL_XMIT_NAME_LIST);
        b.extend_from_slice(&encode_varint(-3));
        cases.push(("negative count", b, "count"));

        let mut b = prefix.clone();
        b.extend_from_slice(&encode_varint(0));
        b.push(ACL_XMIT_NAME_LIST);
        b.extend_from_slice(&encode_varint(1));
        b.extend_from_slice(&encode_varint(1000));
        b.extend_from_slice(&encode_varint(i32::from(ACL_XBITS_MAX) + 1));
        cases.push(("xbits out of range", b, "xbits"));

        for (label, buf, field) in cases {
            match decode_file_list_entry(&buf, &opts, &mut FileListCodecState::new()) {
                Err(RealWireError::InvalidAclField {
                    field: got_field, ..
                }) => {
                    assert_eq!(got_field, field, "{label}");
                }
                other => panic!("{label}: expected InvalidAclField({field}), got {other:?}"),
            }
        }
    }

    #[test]
    fn acl_default_off_adds_zero_bytes() {
        let opts_off = frozen_oracle_options_for_test();
        let mut off = baseline_entry();
        off.acls = None;
        let off_bytes = encode_file_list_entry(&off, &opts_off, &mut FileListCodecState::new());

        let mut on = baseline_entry();
        on.acls = Some(nobody_access_acl());
        let on_bytes =
            encode_file_list_entry(&on, &acl_options_for_test(), &mut FileListCodecState::new());
        assert_eq!(on_bytes.len(), off_bytes.len() + MEASURED_ACL_NOBODY.len());
        assert_eq!(&on_bytes[..off_bytes.len()], &off_bytes[..]);

        let (outcome, consumed) =
            decode_file_list_entry(&off_bytes, &opts_off, &mut FileListCodecState::new())
                .expect("decode");
        assert_eq!(consumed, off_bytes.len());
        match outcome {
            FileListDecodeOutcome::Entry(d) => assert!(d.acls.is_none()),
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // B.2 Step 3: Byte-level pin against the frozen oracle's first
    // MSG_DATA payload (file list entry + checksum + end-of-flist +
    // NDX_FLIST_EOF marker, 67 bytes total). The expected bytes are taken
    // verbatim from
    // `src-tauri/src/aerorsync/capture/artifacts_real/frozen/upload/capture_in.bin`
    // bytes [59..126] (after the `43 00 00 07` mux header). Decoded
    // field-by-field in
    // `docs/dev/roadmap/APPENDIX-C-Y-D/APPENDIX-Y/2026-04-25_File_List_Wire_Annotation.md`.
    // -------------------------------------------------------------------------

    /// FileListEntry mirroring the oracle's encoding of `upload.bin`
    /// (mtime + nsec + mode + uid/gid + name + xxh128 checksum).
    fn oracle_upload_bin_entry() -> FileListEntry {
        FileListEntry {
            // xflags varint = 0x2c00 = USER_NAME_FOLLOWS | GROUP_NAME_FOLLOWS | MOD_NSEC.
            // No SAME_* and no LONG_NAME: first entry, name <= 255.
            flags: XMIT_USER_NAME_FOLLOWS | XMIT_GROUP_NAME_FOLLOWS | XMIT_MOD_NSEC,
            path: b"upload.bin".to_vec(),
            size: 262_144,
            mtime: 1_776_451_416, // 0x69E27F58 (decoded from oracle bytes `69 58 7f e2`)
            mtime_nsec: Some(958_813_121), // 0x39265301 (decoded from oracle bytes `f0 c1 53 26 39`)
            mode: 0o100_664,               // 0x000081B4 (S_IFREG | rw-rw-r--)
            uid: Some(1000),
            uid_name: Some("axpnet".to_string()),
            gid: Some(1000),
            gid_name: Some("axpnet".to_string()),
            checksum: vec![
                0x0c, 0x22, 0x11, 0xc6, 0xe2, 0xe7, 0xc9, 0x9c, 0x96, 0xc3, 0xfd, 0xfb, 0x51, 0x2c,
                0x82, 0xc9,
            ],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        }
    }

    /// Decode options matching the oracle compat negotiation:
    /// CF_VARINT_FLIST_FLAGS on, --checksum on (xxh128, 16 B),
    /// preserve_uid + preserve_gid on (rsync command had `-o -g`).
    fn oracle_upload_bin_options() -> FileListDecodeOptions {
        FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            always_checksum: true,
            csum_len: 16,
            preserve_uid: true,
            preserve_gid: true,
            preserve_acls: false,
            preserve_xattrs: false,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        }
    }

    /// Bytes [0..63] of the oracle file-list MSG_DATA payload: the
    /// FileListEntry (47 B) + the 16-byte xxh128 file checksum.
    const ORACLE_FLIST_ENTRY_BYTES: &[u8] = &[
        // xflags varint (0x2c00 → "ac 00")
        0xac, 0x00, // name_len byte (10)
        0x0a, // name "upload.bin"
        0x75, 0x70, 0x6c, 0x6f, 0x61, 0x64, 0x2e, 0x62, 0x69, 0x6e,
        // size varlong3 (262144)
        0x04, 0x00, 0x00, // mtime varlong4 (1776844632)
        0x69, 0x58, 0x7f, 0xe2, // mod_nsec varint (959968705)
        0xf0, 0xc1, 0x53, 0x26, 0x39, // mode int32 LE (0x000081b4)
        0xb4, 0x81, 0x00, 0x00, // uid varint (1000)
        0x83, 0xe8, // user_name length + "axpnet"
        0x06, 0x61, 0x78, 0x70, 0x6e, 0x65, 0x74, // gid varint (1000)
        0x83, 0xe8, // group_name length + "axpnet"
        0x06, 0x61, 0x78, 0x70, 0x6e, 0x65, 0x74, // xxh128 file checksum (16 bytes)
        0x0c, 0x22, 0x11, 0xc6, 0xe2, 0xe7, 0xc9, 0x9c, 0x96, 0xc3, 0xfd, 0xfb, 0x51, 0x2c, 0x82,
        0xc9,
    ];

    #[test]
    fn encode_file_list_entry_matches_oracle_byte_for_byte() {
        let entry = oracle_upload_bin_entry();
        let opts = oracle_upload_bin_options();
        let encoded = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        assert_eq!(
            encoded, ORACLE_FLIST_ENTRY_BYTES,
            "encoder output diverges from frozen oracle bytes [0..63] (entry+checksum)"
        );
        assert_eq!(encoded.len(), 63, "entry+checksum must be 63 B");
    }

    #[test]
    fn encode_file_list_terminator_emits_two_zero_bytes_in_varint_mode() {
        // After the entry, the oracle emits `00 00`: write_varint(0) for
        // the flags terminator AND write_varint(0) for the io_error
        // count (write_end_of_flist with `xfer_flags_as_varint`).
        let mut opts = FileListDecodeOptions::frozen_oracle_default();
        opts.xfer_flags_as_varint = true;
        let bytes = encode_file_list_terminator(&opts);
        assert_eq!(
            bytes,
            vec![0x00, 0x00],
            "terminator must be 2 bytes (varint(0) + varint(0)) in CF_VARINT_FLIST_FLAGS mode"
        );
    }

    #[test]
    fn encode_ndx_flist_eof_first_call_emits_ff_01() {
        // After the file-list terminator, the sender emits write_ndx(NDX_FLIST_EOF=-2).
        // First call: prev_negative starts at 1, diff = 2 - 1 = 1 → "ff 01".
        let mut state = NdxState::default();
        let bytes = encode_ndx(NDX_FLIST_EOF, &mut state);
        assert_eq!(
            bytes,
            vec![0xff, 0x01],
            "NDX_FLIST_EOF marker must be 2 bytes (0xff prefix + diff=1)"
        );
    }

    // -------------------------------------------------------------------------
    // Sinergia 8i-encode: Fase 3: delta op + delta stream round-trip.
    // -------------------------------------------------------------------------

    fn round_trip_delta_op(op: DeltaOp, expected_form: &'static str) {
        let mut enc_state = DeltaStreamState::new();
        let bytes = encode_delta_op(&op, &mut enc_state);
        // Pin which form the encoder selected.
        let form = match bytes[0] {
            b if b == TOKEN_END_FLAG => "END_FLAG",
            b if (b & 0xC0) == TOKEN_DEFLATED_DATA => "DEFLATED_DATA",
            b if (b & 0xC0) == TOKENRUN_REL => "TOKENRUN_REL",
            b if (b & 0xC0) == TOKEN_REL => "TOKEN_REL",
            TOKENRUN_LONG => "TOKENRUN_LONG",
            TOKEN_LONG => "TOKEN_LONG",
            _ => "UNKNOWN",
        };
        assert_eq!(form, expected_form, "encoder picked the wrong wire form");

        let mut dec_state = DeltaStreamState::new();
        let (outcome, consumed) = decode_delta_op(&bytes, &mut dec_state).unwrap();
        assert_eq!(
            consumed,
            bytes.len(),
            "decoder did not consume entire encoded slice"
        );
        assert_eq!(
            enc_state, dec_state,
            "state divergence between encoder and decoder"
        );
        match (op, outcome) {
            (a, DeltaOpOutcome::Op(b)) => assert_eq!(a, b, "op round-trip drift"),
            _ => panic!("unexpected outcome"),
        }
    }

    #[test]
    fn encode_delta_op_picks_token_rel_for_small_offset_run_one() {
        round_trip_delta_op(
            DeltaOp::CopyRun {
                start_token_index: 5,
                run_length: 1,
            },
            "TOKEN_REL",
        );
    }

    #[test]
    fn encode_delta_op_picks_tokenrun_rel_for_small_offset_run_many() {
        round_trip_delta_op(
            DeltaOp::CopyRun {
                start_token_index: 10,
                run_length: 7,
            },
            "TOKENRUN_REL",
        );
    }

    #[test]
    fn encode_delta_op_picks_token_long_for_large_offset_run_one() {
        round_trip_delta_op(
            DeltaOp::CopyRun {
                start_token_index: 100_000,
                run_length: 1,
            },
            "TOKEN_LONG",
        );
    }

    #[test]
    fn encode_delta_op_picks_tokenrun_long_for_large_offset_run_many() {
        round_trip_delta_op(
            DeltaOp::CopyRun {
                start_token_index: 100_000,
                run_length: 17,
            },
            "TOKENRUN_LONG",
        );
    }

    #[test]
    fn encode_delta_op_literal_fits_in_two_byte_header() {
        round_trip_delta_op(
            DeltaOp::Literal {
                compressed_payload: vec![0xAB; 100],
            },
            "DEFLATED_DATA",
        );
    }

    #[test]
    fn encode_delta_op_literal_at_max_size_round_trips() {
        round_trip_delta_op(
            DeltaOp::Literal {
                compressed_payload: vec![0xCD; MAX_DELTA_LITERAL_LEN],
            },
            "DEFLATED_DATA",
        );
    }

    #[test]
    #[should_panic(expected = "outside valid 1..=16383 range")]
    fn encode_delta_op_literal_zero_length_panics_caller_error() {
        let mut state = DeltaStreamState::new();
        encode_delta_op(
            &DeltaOp::Literal {
                compressed_payload: Vec::new(),
            },
            &mut state,
        );
    }

    #[test]
    #[should_panic(expected = "outside valid 1..=16383 range")]
    fn encode_delta_op_literal_overlong_panics_caller_error() {
        let mut state = DeltaStreamState::new();
        encode_delta_op(
            &DeltaOp::Literal {
                compressed_payload: vec![0; MAX_DELTA_LITERAL_LEN + 1],
            },
            &mut state,
        );
    }

    #[test]
    #[should_panic(expected = "has no token")]
    fn encode_delta_op_negative_run_panics_caller_error() {
        let mut state = DeltaStreamState::new();
        encode_delta_op(
            &DeltaOp::CopyRun {
                start_token_index: -1,
                run_length: 1,
            },
            &mut state,
        );
    }

    /// Codex L2 3532: a run no token can name (a negative start, which the
    /// raw grammar would write as `END` or as a literal length, or a last
    /// block past `i32::MAX`) is refused before anything is written, in
    /// both grammars, and the stream state is left as it was. The highest
    /// index an int32 token carries is still encoded.
    #[test]
    fn encoder_refuses_a_run_no_token_can_name() {
        for grammar in [DeltaStreamGrammar::Compressed, DeltaStreamGrammar::Raw] {
            for (start, run_length) in [
                (-1, 1),
                (i32::MIN, 1),
                (i32::MAX, 2),
                (i32::MAX - 1, 3),
                (0, u32::MAX),
            ] {
                let mut state = DeltaStreamState::new();
                let before = state.last_run_end();
                let op = DeltaOp::CopyRun {
                    start_token_index: start,
                    run_length,
                };
                assert_eq!(
                    encode_delta_op_in(grammar, &op, &mut state),
                    Err(RealWireError::DeltaTokenMalformed {
                        at: "copy_run_range"
                    }),
                    "{grammar:?} {start} x {run_length}"
                );
                assert_eq!(state.last_run_end(), before);
                let report = DeltaStreamReport {
                    ops: vec![op],
                    file_checksum: Vec::new(),
                };
                assert!(encode_delta_stream_in(grammar, &report).is_err());
            }
        }
        let mut state = DeltaStreamState::new();
        let last = DeltaOp::CopyRun {
            start_token_index: i32::MAX,
            run_length: 1,
        };
        assert_eq!(
            encode_delta_op_in(DeltaStreamGrammar::Raw, &last, &mut state),
            Ok(i32::MIN.to_le_bytes().to_vec())
        );
        let compressed = encode_delta_op_in(DeltaStreamGrammar::Compressed, &last, &mut state)
            .expect("the last index fits a TOKEN_LONG");
        assert_eq!(compressed[0], TOKEN_LONG);
        assert_eq!(state.last_run_end(), i32::MAX);
        for len in [0, MAX_DELTA_LITERAL_LEN + 1] {
            assert_eq!(
                encode_delta_op_in(
                    DeltaStreamGrammar::Compressed,
                    &DeltaOp::Literal {
                        compressed_payload: vec![0; len],
                    },
                    &mut state,
                ),
                Err(RealWireError::DeltaTokenMalformed { at: "literal_len" })
            );
        }
    }

    /// Codex L2 3532: one literal op carries what one record of its grammar
    /// carries: a DEFLATED_DATA record compressed, a `CHUNK_SIZE` piece raw,
    /// so a raw literal of 32 KiB goes out under one length header, as
    /// `simple_send_token` writes it.
    #[test]
    fn literal_ops_are_sized_by_grammar() {
        assert_eq!(
            max_literal_op_len(DeltaStreamGrammar::Compressed),
            MAX_DELTA_LITERAL_LEN
        );
        assert_eq!(max_literal_op_len(DeltaStreamGrammar::Raw), 32 * 1024);
        let mut state = DeltaStreamState::new();
        let wire = encode_delta_op_in(
            DeltaStreamGrammar::Raw,
            &DeltaOp::Literal {
                compressed_payload: vec![0x7A; RAW_LITERAL_CHUNK],
            },
            &mut state,
        )
        .expect("raw literal");
        assert_eq!(wire[..4], (RAW_LITERAL_CHUNK as i32).to_le_bytes());
        assert_eq!(wire.len(), 4 + RAW_LITERAL_CHUNK);
    }

    #[test]
    fn encode_delta_op_state_advances_to_run_end() {
        let mut state = DeltaStreamState::new();
        let _ = encode_delta_op(
            &DeltaOp::CopyRun {
                start_token_index: 50,
                run_length: 10,
            },
            &mut state,
        );
        assert_eq!(state.last_run_end(), 59);
    }

    #[test]
    fn encode_delta_op_chain_of_relative_ops_uses_correct_baselines() {
        let mut state = DeltaStreamState::new();
        // First: rel 0, run 1 => last_run_end = 0
        let bytes = encode_delta_op(
            &DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 1,
            },
            &mut state,
        );
        assert_eq!(bytes, vec![TOKEN_REL]);
        assert_eq!(state.last_run_end(), 0);
        // Second: rel 6, run 1 => start_token_index = 6, last_run_end = 6
        let bytes = encode_delta_op(
            &DeltaOp::CopyRun {
                start_token_index: 6,
                run_length: 1,
            },
            &mut state,
        );
        assert_eq!(bytes, vec![TOKEN_REL | 6]);
        assert_eq!(state.last_run_end(), 6);
        // Third: same relative op decoded should match symmetric position.
    }

    /// The raw grammar `simple_send_token` writes when no compressor was
    /// negotiated (`token.c:305-320`): int32 LE literal lengths of at most
    /// CHUNK_SIZE each followed by the bytes, one `-(index + 1)` per copied
    /// block, and an int32 `0` before the trailer. Pinned byte for byte on
    /// a small stream, then round-tripped through the raw decoder with a
    /// literal that spans three chunks and a two-block run.
    #[test]
    fn raw_grammar_encoder_matches_simple_send_token() {
        let report = DeltaStreamReport {
            ops: vec![
                DeltaOp::Literal {
                    compressed_payload: b"abc".to_vec(),
                },
                DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 1,
                },
            ],
            file_checksum: vec![0xEE; 2],
        };
        let wire = encode_delta_stream_in(DeltaStreamGrammar::Raw, &report).expect("encode");
        let mut expected = 3i32.to_le_bytes().to_vec();
        expected.extend_from_slice(b"abc");
        expected.extend_from_slice(&(-1i32).to_le_bytes());
        expected.extend_from_slice(&0i32.to_le_bytes());
        expected.extend_from_slice(&[0xEE, 0xEE]);
        assert_eq!(wire, expected);

        let literal: Vec<u8> = (0..(2 * RAW_LITERAL_CHUNK + 7))
            .map(|i| (i % 251) as u8)
            .collect();
        let report = DeltaStreamReport {
            ops: vec![
                DeltaOp::CopyRun {
                    start_token_index: 4,
                    run_length: 2,
                },
                DeltaOp::Literal {
                    compressed_payload: literal.clone(),
                },
                DeltaOp::Literal {
                    compressed_payload: Vec::new(),
                },
                DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 1,
                },
            ],
            file_checksum: vec![0x11; 16],
        };
        let wire = encode_delta_stream_in(DeltaStreamGrammar::Raw, &report).expect("encode");
        // Three literal records: two full chunks and the 7-byte rest.
        assert_eq!(
            wire.len(),
            3 * 4 + literal.len() + 3 * 4 + 4 + 16,
            "length records, literal, three copy tokens, end, trailer"
        );
        let (decoded, consumed) =
            decode_delta_stream_in(DeltaStreamGrammar::Raw, &wire, 16, Some(6))
                .expect("raw decode");
        assert_eq!(consumed, wire.len());
        assert_eq!(decoded.file_checksum, vec![0x11; 16]);
        let mut copies = Vec::new();
        let mut bytes = Vec::new();
        let mut records = 0;
        for op in &decoded.ops {
            match op {
                DeltaOp::CopyRun {
                    start_token_index,
                    run_length,
                } => copies.push((*start_token_index, *run_length)),
                DeltaOp::Literal { compressed_payload } => {
                    assert!(compressed_payload.len() <= RAW_LITERAL_CHUNK);
                    records += 1;
                    bytes.extend_from_slice(compressed_payload);
                }
            }
        }
        assert_eq!(copies, vec![(4, 1), (5, 1), (0, 1)]);
        assert_eq!(records, 3);
        assert_eq!(bytes, literal);

        // The compressed grammar is unchanged through the same entry
        // point (with a literal it can carry in one record).
        let report = DeltaStreamReport {
            ops: vec![
                DeltaOp::CopyRun {
                    start_token_index: 4,
                    run_length: 2,
                },
                DeltaOp::Literal {
                    compressed_payload: vec![0x5A; 40],
                },
                DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 1,
                },
            ],
            file_checksum: vec![0x11; 16],
        };
        assert_eq!(
            encode_delta_stream_in(DeltaStreamGrammar::Compressed, &report).expect("encode"),
            encode_delta_stream(&report)
        );
    }

    #[test]
    fn encode_delta_stream_full_round_trip_matches_decoder() {
        let report = DeltaStreamReport {
            ops: vec![
                DeltaOp::Literal {
                    compressed_payload: vec![0x01; 10],
                },
                DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 3,
                },
                DeltaOp::CopyRun {
                    start_token_index: 100,
                    run_length: 1,
                },
                DeltaOp::Literal {
                    compressed_payload: vec![0x02; 50],
                },
                DeltaOp::CopyRun {
                    start_token_index: 200_000,
                    run_length: 5,
                },
            ],
            file_checksum: vec![0xFE; 16],
        };
        let bytes = encode_delta_stream(&report);
        let (decoded, consumed) = decode_delta_stream(&bytes, 16, None).unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded, report);
    }

    // -------------------------------------------------------------------------
    // Sinergia 8i-encode: Fase 4: zstd literal stream compress round-trip.
    // -------------------------------------------------------------------------

    #[test]
    fn compress_zstd_literal_stream_empty_input_yields_empty_output() {
        let blobs = compress_zstd_literal_stream(&[]).unwrap();
        assert!(blobs.is_empty());
    }

    #[test]
    fn compress_zstd_literal_stream_skips_empty_payloads_silently() {
        // Mirrors token.c:691 `if (nb)` guard: empty payloads do not
        // produce DEFLATED_DATA records.
        let blobs = compress_zstd_literal_stream(&[&[][..], &[][..]]).unwrap();
        assert!(blobs.is_empty());
    }

    #[test]
    fn compress_zstd_literal_stream_single_payload_round_trip_matches_input() {
        let original = b"hello rsync zstd literal stream payload!".repeat(8);
        let blobs = compress_zstd_literal_stream(&[&original[..]]).unwrap();
        assert_eq!(blobs.len(), 1);
        assert!(!blobs[0].is_empty(), "compressed output must be non-empty");
        // First blob carries the ZSTD frame magic 28 B5 2F FD.
        assert_eq!(
            &blobs[0][..4],
            &[0x28, 0xB5, 0x2F, 0xFD],
            "first blob must begin with ZSTD frame magic"
        );
        // Round-trip via the decoder (also session-wide).
        let blob_refs: Vec<&[u8]> = blobs.iter().map(|v| v.as_slice()).collect();
        let decoded = decompress_zstd_literal_stream(&blob_refs).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn compress_zstd_literal_stream_multi_payload_round_trip_concatenates_input() {
        // Two separate payloads through the same session -> one
        // streaming context across both. After decompression the
        // concatenation MUST equal the input concatenation.
        let p1 = b"alpha alpha alpha alpha alpha alpha alpha alpha alpha".repeat(4);
        let p2 = b"beta beta beta beta beta beta beta beta beta beta beta".repeat(4);
        let blobs = compress_zstd_literal_stream(&[&p1[..], &p2[..]]).unwrap();
        assert_eq!(blobs.len(), 2, "one blob per non-empty input payload");
        // First blob carries the magic, second is a continuation block.
        assert_eq!(&blobs[0][..4], &[0x28, 0xB5, 0x2F, 0xFD]);
        assert_ne!(
            &blobs[1][..4],
            &[0x28, 0xB5, 0x2F, 0xFD],
            "second blob is a continuation, no fresh frame magic"
        );

        let blob_refs: Vec<&[u8]> = blobs.iter().map(|v| v.as_slice()).collect();
        let decoded = decompress_zstd_literal_stream(&blob_refs).unwrap();
        let mut expected = p1.clone();
        expected.extend_from_slice(&p2);
        assert_eq!(decoded, expected);
    }

    #[test]
    fn compress_zstd_literal_stream_each_payload_is_independently_decodable_in_session() {
        // HARDENING: pin the per-payload boundary semantics: feeding
        // ONLY the first compressed blob to the session decoder must
        // yield exactly the first payload's bytes (because we flushed
        // at the boundary). A drift to ZSTD_e_continue (no flush)
        // would make the first blob undecodable on its own.
        let p1: Vec<u8> = (0..2_000_u32).map(|i| (i % 251) as u8).collect();
        let p2: Vec<u8> = (0..1_500_u32).map(|i| ((i + 7) % 251) as u8).collect();
        let blobs = compress_zstd_literal_stream(&[&p1[..], &p2[..]]).unwrap();
        assert_eq!(blobs.len(), 2);

        // Decode just the first blob.
        let only_first = decompress_zstd_literal_stream(&[&blobs[0][..]]).unwrap();
        assert_eq!(only_first, p1, "first blob must decode to p1 in isolation");
    }

    // ==========================================================================
    // Sinergia 8i: MuxStreamReader (streaming demuxer + progress counter)
    // ==========================================================================

    use crate::aerorsync::events::AerorsyncEvent;

    fn frame(tag: MuxTag, payload: &[u8]) -> Vec<u8> {
        let hdr = MuxHeader {
            tag,
            length: payload.len() as u32,
        };
        let mut out = hdr.encode().to_vec();
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn mux_stream_reader_empty_yields_none() {
        let mut r = MuxStreamReader::new();
        assert!(r.poll_frame().is_none());
        assert_eq!(r.data_bytes_consumed(), 0);
    }

    #[test]
    fn mux_stream_reader_partial_header_yields_none() {
        let mut r = MuxStreamReader::new();
        r.feed(&[0x07]); // 1 byte of header
        assert!(r.poll_frame().is_none());
        assert_eq!(r.buffered(), 1);
    }

    #[test]
    fn mux_stream_reader_partial_payload_yields_none() {
        let mut r = MuxStreamReader::new();
        let mut frm = frame(MuxTag::Data, b"hello world");
        // Feed header + only part of payload.
        frm.truncate(MUX_HEADER_LEN + 5);
        r.feed(&frm);
        assert!(r.poll_frame().is_none());
        assert_eq!(r.buffered(), MUX_HEADER_LEN + 5);
        assert_eq!(r.data_bytes_consumed(), 0);
    }

    #[test]
    fn mux_stream_reader_pops_single_data_frame_and_counts_payload() {
        let mut r = MuxStreamReader::new();
        r.feed(&frame(MuxTag::Data, b"abc"));
        let got = r.poll_frame().unwrap().unwrap();
        assert_eq!(got, MuxPoll::Data(b"abc".to_vec()));
        assert_eq!(r.data_bytes_consumed(), 3);
        assert_eq!(r.buffered(), 0);
        assert!(r.poll_frame().is_none());
    }

    #[test]
    fn mux_stream_reader_counter_excludes_oob_payload() {
        let mut r = MuxStreamReader::new();
        r.feed(&frame(MuxTag::Info, b"chatter"));
        r.feed(&frame(MuxTag::Data, b"real"));
        // First poll: OOB Info (non-terminal)
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Oob(AerorsyncEvent::Info { message }) => {
                assert_eq!(message, "chatter");
            }
            other => panic!("expected Oob(Info), got {other:?}"),
        }
        assert_eq!(r.data_bytes_consumed(), 0, "OOB must NOT count");
        // Second poll: Data
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Data(d) => assert_eq!(d, b"real"),
            other => panic!("expected Data, got {other:?}"),
        }
        assert_eq!(r.data_bytes_consumed(), 4);
    }

    #[test]
    fn mux_stream_reader_feeds_chunks_across_frame_boundary() {
        // Split one frame across two feeds: must still pop correctly.
        let mut r = MuxStreamReader::new();
        let frm = frame(MuxTag::Data, b"chunked_payload");
        let mid = MUX_HEADER_LEN + 3; // header + first 3 bytes of payload
        r.feed(&frm[..mid]);
        assert!(r.poll_frame().is_none());
        r.feed(&frm[mid..]);
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Data(d) => assert_eq!(d, b"chunked_payload"),
            other => panic!("expected Data, got {other:?}"),
        }
        assert_eq!(r.data_bytes_consumed(), 15);
    }

    #[test]
    fn mux_stream_reader_multiple_frames_in_one_chunk() {
        let mut r = MuxStreamReader::new();
        let mut big = Vec::new();
        big.extend_from_slice(&frame(MuxTag::Data, b"one"));
        big.extend_from_slice(&frame(MuxTag::Data, b"two"));
        big.extend_from_slice(&frame(MuxTag::Info, b"info"));
        big.extend_from_slice(&frame(MuxTag::Data, b"three"));
        r.feed(&big);
        // Pop in order.
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Data(d) => assert_eq!(d, b"one"),
            other => panic!("{other:?}"),
        }
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Data(d) => assert_eq!(d, b"two"),
            other => panic!("{other:?}"),
        }
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Oob(AerorsyncEvent::Info { .. }) => {}
            other => panic!("{other:?}"),
        }
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Data(d) => assert_eq!(d, b"three"),
            other => panic!("{other:?}"),
        }
        assert!(r.poll_frame().is_none());
        assert_eq!(r.data_bytes_consumed(), 3 + 3 + 5);
    }

    #[test]
    fn mux_stream_reader_terminal_locks_further_polls_hardening() {
        // HARDENING: after a terminal event, even if the buffer holds a
        // complete subsequent Data frame, `poll_frame` MUST return None.
        // The driver cannot be allowed to process app-stream bytes that
        // arrived after the remote bailed. Mirrors the bail semantics of
        // `reassemble_until_terminal`.
        let mut r = MuxStreamReader::new();
        r.feed(&frame(MuxTag::Data, b"before"));
        r.feed(&frame(MuxTag::Error, b"remote boom\n"));
        r.feed(&frame(MuxTag::Data, b"after-bail"));

        // Data before terminal
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Data(d) => assert_eq!(d, b"before"),
            other => panic!("{other:?}"),
        }
        // Terminal
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Terminal(AerorsyncEvent::Error { message }) => {
                assert_eq!(message, "remote boom");
            }
            other => panic!("{other:?}"),
        }
        // Lock: even though buffer still holds a Data frame, poll returns None.
        assert!(r.terminal_seen());
        assert!(r.poll_frame().is_none());
        assert!(r.buffered() > 0, "buffer residue preserved for inspection");
        assert_eq!(
            r.data_bytes_consumed(),
            6,
            "counter frozen at terminal boundary"
        );
    }

    #[test]
    fn mux_stream_reader_malformed_header_returns_error() {
        let mut r = MuxStreamReader::new();
        // High byte below MPLEX_BASE (7): invalid per `MuxHeader::decode`.
        r.feed(&[0x00, 0x00, 0x00, 0x00]);
        match r.poll_frame().unwrap() {
            Err(RealWireError::InvalidMuxHeader { .. }) => {}
            other => panic!("expected InvalidMuxHeader, got {other:?}"),
        }
    }

    #[test]
    fn mux_stream_reader_counter_monotone_under_interleaved_feed_poll() {
        // HARDENING: stress: interleave small feeds and polls. Counter
        // must be monotone and match the sum of MSG_DATA payload lengths.
        let mut r = MuxStreamReader::new();
        let mut big = Vec::new();
        let mut expected = 0u64;
        for i in 0..20 {
            let payload: Vec<u8> = (0..=i).map(|b| b as u8).collect();
            big.extend_from_slice(&frame(MuxTag::Data, &payload));
            expected += payload.len() as u64;
            // Sprinkle a non-terminal OOB between data frames.
            if i % 3 == 0 {
                big.extend_from_slice(&frame(MuxTag::Info, b"tick"));
            }
        }
        // Feed in tiny 7-byte chunks and poll after each feed.
        let mut last_counter = 0u64;
        for chunk in big.chunks(7) {
            r.feed(chunk);
            while let Some(result) = r.poll_frame() {
                let _ = result.unwrap();
                let cur = r.data_bytes_consumed();
                assert!(cur >= last_counter, "counter went backwards");
                last_counter = cur;
            }
        }
        assert_eq!(r.data_bytes_consumed(), expected);
    }

    #[test]
    fn mux_stream_reader_error_exit_zero_is_oob_not_terminal() {
        // Regression: ErrorExit with code 0 is non-terminal per events.rs
        // policy. MuxStreamReader MUST classify it as Oob, not Terminal -
        // otherwise a cleanup signal would wrongly lock the reader.
        let mut r = MuxStreamReader::new();
        r.feed(&frame(MuxTag::ErrorExit, &[0u8, 0, 0, 0]));
        match r.poll_frame().unwrap().unwrap() {
            MuxPoll::Oob(AerorsyncEvent::ErrorExit { code: Some(0) }) => {}
            other => panic!("expected Oob(ErrorExit(0)), got {other:?}"),
        }
        assert!(!r.terminal_seen());
    }

    // -------------------------------------------------------------------------
    // CodeRabbit on #1645 (41b715b34): entries the fallible encoder still
    // accepted although the peer cannot read them back as sent.
    // -------------------------------------------------------------------------

    /// `try_encode_file_list_entry`, asserting a refusal that names
    /// `named` and leaves `state` as it was.
    fn assert_entry_refused(
        entry: &FileListEntry,
        opts: &FileListDecodeOptions,
        state: &FileListCodecState,
        named: &str,
        label: &str,
    ) {
        let mut after = state.clone();
        match try_encode_file_list_entry(entry, opts, &mut after) {
            Err(RealWireError::FileListEntryRejected { reason }) => {
                assert!(reason.contains(named), "{label}: {reason}");
            }
            other => panic!("{label}: expected a refusal naming {named:?}, got {other:?}"),
        }
        assert_eq!(&after, state, "{label}: state moved on a refused entry");
    }

    /// `XMIT_HLINK_FIRST` is the bit of `XMIT_IO_ERROR_ENDLIST`. Alone, in
    /// classic flags, the encoder adds `XMIT_EXTENDED_FLAGS` and the entry
    /// opens with `04 10`, the end of the list with an I/O error: the peer
    /// reads the name length as the error code. It is refused in both flag
    /// forms, and a group leader (both bits) still round-trips.
    #[test]
    fn hlink_first_without_hlinked_is_refused_and_a_leader_still_encodes() {
        for varint in [false, true] {
            let mut opts = frozen_oracle_options_for_test();
            opts.xfer_flags_as_varint = varint;
            let label = format!("varint flags {varint}");
            let lone = FileListEntry {
                flags: XMIT_HLINK_FIRST,
                ..baseline_entry()
            };
            assert_entry_refused(
                &lone,
                &opts,
                &FileListCodecState::new(),
                "XMIT_HLINK_FIRST without XMIT_HLINKED",
                &label,
            );
            // Classic flags with a high bit decode with XMIT_EXTENDED_FLAGS
            // set, so the leader starts from that form.
            let extended = if varint { 0 } else { XMIT_EXTENDED_FLAGS };
            let leader = FileListEntry {
                flags: baseline_entry().flags | XMIT_HLINKED | XMIT_HLINK_FIRST | extended,
                ..baseline_entry()
            };
            assert_flist_entry_round_trip(leader, &opts);
        }
    }

    /// An id goes out as its low 32 bits and the peer inherits that value
    /// for a later SAME flag. An id outside `0..=u32::MAX` is refused with
    /// the previous id still in `state`, so a following SAME entry with
    /// that id encodes and decodes to it; `u32::MAX` itself round-trips.
    #[test]
    fn an_id_outside_32_bits_is_refused_and_keeps_the_previous_one() {
        let opts = frozen_oracle_options_for_test();
        let first = FileListEntry {
            uid: Some(7),
            gid: Some(9),
            ..baseline_entry()
        };
        let mut enc_state = FileListCodecState::new();
        let mut wire = try_encode_file_list_entry(&first, &opts, &mut enc_state)
            .expect("the first entry encodes");
        for (field, value) in [
            ("uid", 1_i64 << 32),
            ("uid", -1),
            ("gid", 1_i64 << 32),
            ("gid", -1),
        ] {
            let mut entry = FileListEntry {
                path: b"second.bin".to_vec(),
                ..first.clone()
            };
            if field == "uid" {
                entry.uid = Some(value);
            } else {
                entry.gid = Some(value);
            }
            assert_entry_refused(
                &entry,
                &opts,
                &enc_state,
                &format!("{field} {value}"),
                &format!("{field} {value}"),
            );
        }
        // A SAME entry puts no id and no name on the wire.
        let same = FileListEntry {
            flags: (first.flags | XMIT_SAME_UID | XMIT_SAME_GID)
                & !(XMIT_USER_NAME_FOLLOWS | XMIT_GROUP_NAME_FOLLOWS),
            path: b"second.bin".to_vec(),
            uid_name: None,
            gid_name: None,
            ..first.clone()
        };
        wire.extend(
            try_encode_file_list_entry(&same, &opts, &mut enc_state)
                .expect("a SAME entry inherits the id the peer saw"),
        );
        let mut dec_state = FileListCodecState::new();
        let mut at = 0;
        for expected in [&first, &same] {
            let (outcome, consumed) =
                decode_file_list_entry(&wire[at..], &opts, &mut dec_state).expect("decodes");
            at += consumed;
            match outcome {
                FileListDecodeOutcome::Entry(got) => {
                    assert_eq!((got.uid, got.gid), (Some(7), Some(9)));
                    assert_eq!(got.path, expected.path);
                }
                other => panic!("expected an entry, got {other:?}"),
            }
        }
        assert_eq!(at, wire.len());
        assert_flist_entry_round_trip(
            FileListEntry {
                uid: Some(i64::from(u32::MAX)),
                gid: Some(i64::from(u32::MAX)),
                ..baseline_entry()
            },
            &opts,
        );
    }

    /// An ACL the wire cannot carry panicked inside the fallible encoder,
    /// past the driver's error mapping. Each case is now a refusal with
    /// `state` unchanged, for the access ACL and a directory's default
    /// ACL; the largest reference that fits still round-trips.
    #[test]
    fn an_acl_the_wire_cannot_carry_is_refused() {
        let opts = acl_options_for_test();
        let named = |access: u8, name: Option<String>| AclNamedEntry {
            access,
            name,
            ..nobody_named_user()
        };
        let literal = AclWireEntry::Literal;
        let bad: Vec<(&str, AclWireEntry)> = vec![
            (
                "user_obj permission 8",
                literal(RsyncAcl {
                    user_obj: Some(8),
                    ..RsyncAcl::empty()
                }),
            ),
            (
                "other_obj permission 8",
                literal(RsyncAcl {
                    other_obj: Some(8),
                    ..RsyncAcl::empty()
                }),
            ),
            (
                "named access 8",
                literal(RsyncAcl {
                    names: vec![named(8, None)],
                    ..RsyncAcl::empty()
                }),
            ),
            (
                "named-entry count 257",
                literal(RsyncAcl {
                    names: vec![named(4, None); MAX_ACL_NAMED_ENTRIES + 1],
                    ..RsyncAcl::empty()
                }),
            ),
            (
                "name length 256",
                literal(RsyncAcl {
                    names: vec![named(4, Some("n".repeat(MAX_ACL_NAME_LEN + 1)))],
                    ..RsyncAcl::empty()
                }),
            ),
            (
                "reference 2147483647",
                AclWireEntry::Reference(i32::MAX as u32),
            ),
            ("reference 4294967295", AclWireEntry::Reference(u32::MAX)),
        ];
        for (reason, acl) in bad {
            let file = FileListEntry {
                acls: Some(FileListAcls {
                    access: acl.clone(),
                    default: None,
                }),
                ..baseline_entry()
            };
            assert_entry_refused(
                &file,
                &opts,
                &FileListCodecState::new(),
                reason,
                &format!("access ACL, {reason}"),
            );
            let dir = FileListEntry {
                mode: 0o040_755,
                checksum: Vec::new(),
                acls: Some(FileListAcls {
                    access: AclWireEntry::Literal(RsyncAcl::empty()),
                    default: Some(acl),
                }),
                ..baseline_entry()
            };
            assert_entry_refused(
                &dir,
                &opts,
                &FileListCodecState::new(),
                reason,
                &format!("default ACL, {reason}"),
            );
        }
        assert_flist_entry_round_trip(
            FileListEntry {
                acls: Some(FileListAcls {
                    access: AclWireEntry::Reference(i32::MAX as u32 - 1),
                    default: None,
                }),
                ..baseline_entry()
            },
            &opts,
        );
    }

    /// A deferred value carries a 16-byte digest, but a declared length of
    /// at most `MAX_FULL_DATUM` makes the decoder read that many value
    /// bytes inline and the rest of the digest as the next record. It is
    /// refused; a deferred value above the threshold and a one-byte inline
    /// value still round-trip.
    #[test]
    fn a_deferred_xattr_of_inline_length_is_refused() {
        let opts = xattr_options_for_test();
        let pair = |datum: XattrDatum| XattrPair {
            name: "user.k".to_string(),
            datum,
        };
        let deferred = |len: usize| XattrDatum::Deferred {
            len,
            digest: [0x5a; XATTR_DIGEST_LEN],
        };
        for len in [0, 1, MAX_FULL_DATUM] {
            let entry = FileListEntry {
                xattrs: Some(XattrWireEntry::Literal(vec![pair(deferred(len))])),
                ..baseline_entry()
            };
            assert_entry_refused(
                &entry,
                &opts,
                &FileListCodecState::new(),
                &format!("deferred at length {len}"),
                &format!("deferred length {len}"),
            );
        }
        for datum in [deferred(MAX_FULL_DATUM + 1), XattrDatum::Inline(vec![0x07])] {
            assert_flist_entry_round_trip(
                FileListEntry {
                    xattrs: Some(XattrWireEntry::Literal(vec![pair(datum)])),
                    ..baseline_entry()
                },
                &opts,
            );
        }
    }

    // -------------------------------------------------------------------------
    // CodeRabbit on #1645 (612caf320).
    // -------------------------------------------------------------------------

    /// A session that requires UTF-8 names refuses a non-UTF-8 path or
    /// symlink target on the way out, as on the way in, with `state`
    /// unchanged; without the requirement the same bytes still encode.
    #[test]
    fn a_non_utf8_name_is_refused_when_the_session_requires_utf8() {
        let mut strict = frozen_oracle_options_for_test();
        strict.require_utf8_names = true;
        let path = FileListEntry {
            path: b"caf\xe9.bin".to_vec(),
            ..baseline_entry()
        };
        let link = FileListEntry {
            path: b"link".to_vec(),
            mode: 0o120_777,
            checksum: Vec::new(),
            symlink_target: Some(b"t\xff".to_vec()),
            ..baseline_entry()
        };
        for (label, entry, offset) in [("path", &path, 3), ("symlink target", &link, 1)] {
            let state = FileListCodecState::new();
            let mut after = state.clone();
            assert_eq!(
                try_encode_file_list_entry(entry, &strict, &mut after),
                Err(RealWireError::NonUtf8Name { offset }),
                "{label}"
            );
            assert_eq!(after, state, "{label}: state moved");
        }
        let lax = frozen_oracle_options_for_test();
        assert!(!lax.require_utf8_names);
        assert_flist_entry_round_trip(path, &lax);
        assert_flist_entry_round_trip(link, &lax);
    }

    /// Width 1 can only hold values below 2^56: 2^56 would need nine bytes,
    /// and `read_varlong` takes at most six past the floor. The encoder
    /// admits only widths 3 to 8, where every `i64` reads back (pinned at
    /// both ends of the range here); widths 3 and 4 keep the bytes of
    /// `varlong_full_width_values_match_rsync_bytes`.
    #[test]
    #[should_panic(expected = "min_bytes must be in 3..=8")]
    fn varlong_width_one_is_not_admitted() {
        let _ = encode_varlong(1 << 56, 1);
    }

    #[test]
    #[should_panic(expected = "min_bytes must be in 3..=8")]
    fn varlong_width_two_is_not_admitted() {
        let _ = encode_varlong(1 << 56, 2);
    }

    #[test]
    fn varlong_admitted_widths_carry_every_i64() {
        for min_bytes in 3..=8u8 {
            for value in [0, 1, -1, 1 << 56, (1 << 56) - 1, i64::MAX, i64::MIN] {
                let encoded = encode_varlong(value, min_bytes);
                assert_eq!(
                    decode_varlong(&encoded, min_bytes).unwrap(),
                    (value, encoded.len()),
                    "{value} at width {min_bytes}"
                );
            }
        }
    }

    /// The decoder's three xattr ceilings hold on the way out: the exact
    /// limit encodes and decodes back, one past it is refused with `state`
    /// unchanged.
    #[test]
    fn xattr_ceilings_hold_on_the_way_out() {
        let opts = xattr_options_for_test();
        let inline = |name: String| XattrPair {
            name,
            datum: XattrDatum::Inline(vec![1]),
        };
        let deferred = |name: &str, len: usize| XattrPair {
            name: name.to_string(),
            datum: XattrDatum::Deferred {
                len,
                digest: [0x5a; XATTR_DIGEST_LEN],
            },
        };
        let count = |n: usize| {
            (0..n)
                .map(|i| inline(format!("user.{i}")))
                .collect::<Vec<_>>()
        };
        let name = |len: usize| vec![inline("n".repeat(len))];
        let total = |len: usize| {
            vec![
                deferred("user.a", len - (MAX_FULL_DATUM + 1)),
                deferred("user.b", MAX_FULL_DATUM + 1),
            ]
        };
        let cases: [(&str, Vec<XattrPair>, Vec<XattrPair>); 3] = [
            (
                "xattr count 257",
                count(MAX_XATTR_PAIRS),
                count(MAX_XATTR_PAIRS + 1),
            ),
            (
                "xattr name length 256",
                name(MAX_XATTR_NAME_LEN),
                name(MAX_XATTR_NAME_LEN + 1),
            ),
            (
                "MAX_XATTR_TOTAL_BYTES",
                total(MAX_XATTR_TOTAL_BYTES),
                total(MAX_XATTR_TOTAL_BYTES + 1),
            ),
        ];
        for (reason, at_limit, past_limit) in cases {
            assert_flist_entry_round_trip(
                FileListEntry {
                    xattrs: Some(XattrWireEntry::Literal(at_limit)),
                    ..baseline_entry()
                },
                &opts,
            );
            assert_entry_refused(
                &FileListEntry {
                    xattrs: Some(XattrWireEntry::Literal(past_limit)),
                    ..baseline_entry()
                },
                &opts,
                &FileListCodecState::new(),
                reason,
                reason,
            );
        }
    }

    /// rsync ends a received name or link target at the first NUL, so one
    /// inside is refused with `state` unchanged; a NUL-free non-UTF-8 path
    /// still encodes.
    #[test]
    fn an_embedded_nul_is_refused_in_a_path_or_link_target() {
        let opts = frozen_oracle_options_for_test();
        let path = FileListEntry {
            path: b"a\0b.bin".to_vec(),
            ..baseline_entry()
        };
        let link = FileListEntry {
            path: b"link".to_vec(),
            mode: 0o120_777,
            checksum: Vec::new(),
            symlink_target: Some(b"t\0x".to_vec()),
            ..baseline_entry()
        };
        for (field, entry) in [("path", &path), ("symlink_target", &link)] {
            assert_entry_refused(
                entry,
                &opts,
                &FileListCodecState::new(),
                &format!("{field} of entry"),
                field,
            );
        }
        assert_flist_entry_round_trip(
            FileListEntry {
                path: b"caf\xe9.bin".to_vec(),
                ..baseline_entry()
            },
            &opts,
        );
    }

    /// rsync's receiver reads the nanoseconds whenever `XMIT_MOD_NSEC` is
    /// set, and this codec writes them from protocol 31 only: at protocol
    /// 30 the bit is refused, at 31 the entry carries the field and its
    /// bytes equal those at 32.
    #[test]
    fn mod_nsec_is_refused_below_protocol_31() {
        let entry = baseline_entry();
        assert_ne!(entry.flags & XMIT_MOD_NSEC, 0);
        let at = |protocol: u32| FileListDecodeOptions {
            protocol,
            ..frozen_oracle_options_for_test()
        };
        assert_entry_refused(
            &entry,
            &at(30),
            &FileListCodecState::new(),
            "XMIT_MOD_NSEC at protocol 30",
            "protocol 30",
        );
        let at31 = encode_file_list_entry(&entry, &at(31), &mut FileListCodecState::new());
        let at32 = encode_file_list_entry(&entry, &at(32), &mut FileListCodecState::new());
        assert_eq!(at31, at32);
        assert_flist_entry_round_trip(entry.clone(), &at(31));
        assert_flist_entry_round_trip(
            FileListEntry {
                flags: entry.flags & !XMIT_MOD_NSEC,
                mtime_nsec: None,
                ..entry
            },
            &at(30),
        );
    }

    /// rsync keeps the owner and group names, the ACL names and the xattr
    /// names it receives as C strings too, so a NUL inside any of them is
    /// refused with `state` unchanged, like a path.
    #[test]
    fn an_embedded_nul_is_refused_in_every_name_rsync_reads_as_a_c_string() {
        let opts = frozen_oracle_options_for_test();
        let uid = FileListEntry {
            uid_name: Some("ax\0p".to_string()),
            ..baseline_entry()
        };
        let gid = FileListEntry {
            gid_name: Some("ax\0p".to_string()),
            ..baseline_entry()
        };
        let acl = FileListEntry {
            acls: Some(FileListAcls {
                access: AclWireEntry::Literal(RsyncAcl {
                    names: vec![AclNamedEntry {
                        name: Some("no\0body".to_string()),
                        ..nobody_named_user()
                    }],
                    ..RsyncAcl::empty()
                }),
                default: None,
            }),
            ..baseline_entry()
        };
        let xattr = FileListEntry {
            xattrs: Some(XattrWireEntry::Literal(vec![XattrPair::inline(
                "user.a\0b",
                vec![1u8],
            )])),
            ..baseline_entry()
        };
        for (label, entry, entry_opts) in [
            ("uid_name", &uid, opts),
            ("gid_name", &gid, opts),
            ("ACL name", &acl, acl_options_for_test()),
            ("xattr name", &xattr, xattr_options_for_test()),
        ] {
            assert_entry_refused(
                entry,
                &entry_opts,
                &FileListCodecState::new(),
                &format!("{label} "),
                label,
            );
        }
    }
    /// B2: an xattr back reference goes out as the marker `index + 1` in a
    /// signed varint. An index whose marker does not fit is refused with
    /// `state` unchanged; the largest that fits round-trips.
    #[test]
    fn an_xattr_reference_past_the_marker_is_refused() {
        let opts = xattr_options_for_test();
        for index in [i32::MAX as u32, u32::MAX] {
            let entry = FileListEntry {
                xattrs: Some(XattrWireEntry::Reference(index)),
                ..baseline_entry()
            };
            assert_entry_refused(
                &entry,
                &opts,
                &FileListCodecState::new(),
                &format!("xattr reference {index}"),
                &format!("reference {index}"),
            );
        }
        assert_flist_entry_round_trip(
            FileListEntry {
                xattrs: Some(XattrWireEntry::Reference(i32::MAX as u32 - 1)),
                ..baseline_entry()
            },
            &opts,
        );
    }

    /// CodeRabbit on #1646 (7f65fda77): rsync's receiver reads the
    /// nanoseconds whenever `XMIT_MOD_NSEC` is set, and this codec reads them
    /// from protocol 31 only, so at protocol 30 the bit is refused before the
    /// entry body, in both flag forms, with `state` unchanged. Without the
    /// bit an entry decodes at 30.
    #[test]
    fn the_decoder_refuses_mod_nsec_below_protocol_31() {
        for varint in [true, false] {
            let at = |protocol: u32| FileListDecodeOptions {
                protocol,
                xfer_flags_as_varint: varint,
                ..frozen_oracle_options_for_test()
            };
            let entry = baseline_entry();
            assert_ne!(entry.flags & XMIT_MOD_NSEC, 0);
            let bytes = encode_file_list_entry(&entry, &at(31), &mut FileListCodecState::new());
            // The flags alone already carry the refusal: the check sits at
            // the flag boundary, before any byte of the entry body.
            let flags_len = if varint {
                encode_varint(entry.flags as i32).len()
            } else {
                2
            };
            for buf in [&bytes[..], &bytes[..flags_len]] {
                let mut state = FileListCodecState::new();
                assert_eq!(
                    decode_file_list_entry(buf, &at(30), &mut state),
                    Err(RealWireError::FileListModNsecUnsupported { protocol: 30 }),
                    "varint flags {varint}, {} bytes",
                    buf.len()
                );
                assert_eq!(state, FileListCodecState::new(), "varint flags {varint}");
            }
            // Classic flags with a high byte go out with
            // XMIT_EXTENDED_FLAGS, which the decoder keeps.
            let extended = if varint { 0 } else { XMIT_EXTENDED_FLAGS };
            let plain = FileListEntry {
                flags: (entry.flags & !XMIT_MOD_NSEC) | extended,
                mtime_nsec: None,
                ..entry
            };
            assert_flist_entry_round_trip(plain, &at(30));
        }
    }

    /// CodeRabbit on #1646 (7f65fda77): `uidlist.c::recv_user_name` keeps an
    /// id-list name as a C string, so a NUL inside one is refused, for a
    /// nonzero id and for the name of id 0; the list's other preconditions
    /// are refused the same way, and a clean list round-trips.
    #[test]
    fn an_id_list_the_wire_cannot_carry_is_refused() {
        let list = |names: Vec<(i64, &str)>, id0: Option<&str>| IdNameList {
            names: names.into_iter().map(|(i, n)| (i, n.to_string())).collect(),
            id0_name: id0.map(str::to_string),
        };
        let clean = list(vec![(1002, "testuser")], Some("root"));
        let bytes = encode_id_list(&clean, true).expect("a clean list encodes");
        assert_eq!(decode_id_list(&bytes, true), Ok((clean, bytes.len())));
        let long = "n".repeat(256);
        for (label, bad, id0_names, named) in [
            (
                "NUL, nonzero id",
                list(vec![(1002, "test\0user")], None),
                false,
                "NUL",
            ),
            (
                "NUL, id 0",
                list(vec![(1002, "testuser")], Some("ro\0ot")),
                true,
                "NUL",
            ),
            (
                "id 0 in the list",
                list(vec![(0, "root")], None),
                false,
                "not a 32-bit id",
            ),
            (
                "id past 32 bits",
                list(vec![(1 << 32, "x")], None),
                false,
                "not a 32-bit id",
            ),
            (
                "name past 255",
                list(vec![(1, &long)], None),
                false,
                "exceeds u8",
            ),
            (
                "missing id 0 name",
                list(vec![], None),
                true,
                "no name for id 0",
            ),
            (
                "unexpected id 0 name",
                list(vec![], Some("root")),
                false,
                "was not negotiated",
            ),
        ] {
            match encode_id_list(&bad, id0_names) {
                Err(RealWireError::IdListRejected { reason }) => {
                    assert!(reason.contains(named), "{label}: {reason}");
                }
                other => panic!("{label}: expected a refusal naming {named:?}, got {other:?}"),
            }
        }
    }

    /// CodeRabbit on #1646 (7f65fda77): the decoder fills `uid_name` and
    /// `gid_name` only when the name is on the wire, so a name supplied
    /// where the session or the entry's flags write none is refused with
    /// `state` unchanged: without the name-follows bit, with the SAME bit,
    /// and with owner or group not preserved. The baseline, which writes
    /// both names, still round-trips.
    #[test]
    fn a_name_the_entry_does_not_write_is_refused() {
        let opts = frozen_oracle_options_for_test();
        let mut previous = FileListCodecState::new();
        encode_file_list_entry(&baseline_entry(), &opts, &mut previous);
        for (kind, follows, same) in [
            ("uid_name", XMIT_USER_NAME_FOLLOWS, XMIT_SAME_UID),
            ("gid_name", XMIT_GROUP_NAME_FOLLOWS, XMIT_SAME_GID),
        ] {
            let named = format!("carries a {kind} the entry does not put on the wire");
            let no_follows = FileListEntry {
                flags: baseline_entry().flags & !follows,
                ..baseline_entry()
            };
            assert_entry_refused(
                &no_follows,
                &opts,
                &FileListCodecState::new(),
                &named,
                &format!("{kind} without the name-follows bit"),
            );
            let same = FileListEntry {
                flags: baseline_entry().flags | same,
                path: b"next.bin".to_vec(),
                ..baseline_entry()
            };
            assert_entry_refused(
                &same,
                &opts,
                &previous,
                &named,
                &format!("{kind} with the SAME bit"),
            );
            let mut off = opts;
            // The name-follows bit stays on: only the option keeps the
            // name off the wire here.
            let not_preserved = if kind == "uid_name" {
                off.preserve_uid = false;
                FileListEntry {
                    uid: None,
                    ..baseline_entry()
                }
            } else {
                off.preserve_gid = false;
                FileListEntry {
                    gid: None,
                    ..baseline_entry()
                }
            };
            assert_entry_refused(
                &not_preserved,
                &off,
                &FileListCodecState::new(),
                &named,
                &format!("{kind} not preserved"),
            );
        }
        assert_flist_entry_round_trip(baseline_entry(), &opts);
    }

    /// CodeRabbit on #1646 (7f65fda77): the decoder always fills the target
    /// of a `-l` symlink, so a symlink entry without one is refused with
    /// `state` unchanged, while an explicit empty target still round-trips
    /// (`empty_symlink_target_round_trips`).
    #[test]
    fn a_symlink_without_a_target_is_refused() {
        let mut opts = frozen_oracle_options_for_test();
        opts.always_checksum = false;
        opts.csum_len = 0;
        opts.preserve_uid = false;
        opts.preserve_gid = false;
        let link = |target: Option<Vec<u8>>| FileListEntry {
            flags: XMIT_TOP_DIR,
            path: b"e.lnk".to_vec(),
            size: 0,
            mtime: 0,
            mtime_nsec: None,
            mode: S_IFLNK | 0o777,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![],
            symlink_target: target,
            rdev: None,
            xattrs: None,
            acls: None,
        };
        assert_entry_refused(
            &link(None),
            &opts,
            &FileListCodecState::new(),
            "carries no target",
            "missing target",
        );
        assert_flist_entry_round_trip(link(Some(Vec::new())), &opts);
        assert_flist_entry_round_trip(link(Some(b"t".to_vec())), &opts);
    }

    /// Independent review of the #1646 fixes: the class of F4 and F5 in the
    /// other fields. A field the session or the flags put on the wire and
    /// the entry does not carry would go out as a made-up value (a uid of
    /// 0 is root), and a field they do not put there would be lost, so
    /// both are refused with `state` unchanged, for nanoseconds, uid, gid,
    /// the owner and group names, and a checksum outside a regular file
    /// under `-c`.
    #[test]
    fn a_field_the_wire_disagrees_with_is_refused() {
        let opts = frozen_oracle_options_for_test();
        let fresh = FileListCodecState::new();
        let base = baseline_entry;
        let cases: Vec<(&str, FileListEntry, FileListDecodeOptions, &str)> = vec![
            (
                "nanoseconds missing",
                FileListEntry {
                    mtime_nsec: None,
                    ..base()
                },
                opts,
                "carries no nanoseconds",
            ),
            (
                "nanoseconds without the bit",
                FileListEntry {
                    flags: base().flags & !XMIT_MOD_NSEC,
                    ..base()
                },
                opts,
                "carries nanoseconds the entry does not put on the wire",
            ),
            (
                "uid missing",
                FileListEntry {
                    uid: None,
                    ..base()
                },
                opts,
                "carries no uid,",
            ),
            (
                "gid missing",
                FileListEntry {
                    gid: None,
                    ..base()
                },
                opts,
                "carries no gid,",
            ),
            (
                "uid without -o",
                FileListEntry {
                    flags: base().flags & !XMIT_USER_NAME_FOLLOWS,
                    uid_name: None,
                    ..base()
                },
                FileListDecodeOptions {
                    preserve_uid: false,
                    ..opts
                },
                "carries a uid the session does not put on the wire",
            ),
            (
                "gid without -g",
                FileListEntry {
                    flags: base().flags & !XMIT_GROUP_NAME_FOLLOWS,
                    gid_name: None,
                    ..base()
                },
                FileListDecodeOptions {
                    preserve_gid: false,
                    ..opts
                },
                "carries a gid the session does not put on the wire",
            ),
            (
                "uid_name missing",
                FileListEntry {
                    uid_name: None,
                    ..base()
                },
                opts,
                "carries no uid_name",
            ),
            (
                "gid_name missing",
                FileListEntry {
                    gid_name: None,
                    ..base()
                },
                opts,
                "carries no gid_name",
            ),
            (
                "checksum without -c",
                base(),
                FileListDecodeOptions {
                    always_checksum: false,
                    ..opts
                },
                "carries a checksum the session does not put on the wire",
            ),
            (
                "checksum on a directory",
                FileListEntry {
                    mode: 0o040_755,
                    ..base()
                },
                opts,
                "carries a checksum the session does not put on the wire",
            ),
        ];
        for (label, entry, o, named) in &cases {
            assert_entry_refused(entry, o, &fresh, named, label);
        }
        // An empty name the entry does carry still round-trips.
        assert_flist_entry_round_trip(
            FileListEntry {
                uid_name: Some(String::new()),
                ..base()
            },
            &opts,
        );
    }
}
