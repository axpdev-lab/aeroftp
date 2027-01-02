//! Real-wire based session driver for the Strada C native rsync prototype.
//!
//! This module is the S8i replacement for the RSNP-envelope driver at
//! `driver.rs`. It lives **side-by-side** with the legacy driver (decision β,
//! approved 2026-04-18): the legacy driver stays untouched so its 270+ mock
//! tests keep serving as regression baseline until `protocol.rs`,
//! `frame_io.rs`, `server.rs` and `driver.rs` are retired in Zona B5.
//!
//! # Scope of A2.1
//!
//! After A2.0 (skeleton + in-memory preamble exchange), A2.1 lands the full
//! file list phase on a real raw byte-stream channel:
//!
//! - `open_raw_stream` via the new `RawRemoteShellTransport::open_raw_stream`.
//! - `perform_preamble_exchange` drains the server preamble from the raw
//!   stream, then writes the client preamble back.
//! - Upload path: `send_file_list_single_file` emits one `FileListEntry` +
//!   terminator, each wrapped in a `MuxHeader{tag: Data, length: N}` frame
//!   via `write_data_frame`.
//! - Download path: `receive_file_list_single_file` drives the
//!   `MuxStreamReader` + `decode_file_list_entry` loop, forwarding OOB
//!   events to the `EventSink` and bailing on terminal OOB.
//!
//! The new stub frontier is **post-file-list**: `drive_*` returns
//! `AerorsyncError::unsupported_version` at sum_head exchange. A2.2 will
//! push the frontier to post-signatures.
//!
//! # Q1 resolution (permanent)
//!
//! A2.1 uses the new `RawByteStream` + `RawRemoteShellTransport` traits in
//! `transport.rs`. The legacy `BidirectionalByteStream` (length-prefixed
//! RSNP) and `RemoteShellTransport` are untouched. A transport may
//! implement both traits to serve both drivers.
//!
//! # Q5 PreCommit/PostCommit boundary
//!
//! The file list phase is PreCommit. `committed` stays `false` until the
//! first outbound `DeltaBatch` in a future sub-phase. If a terminal OOB
//! arrives now, the driver returns a typed `AerorsyncError` and
//! `committed()` reports `false`, letting the A4 adapter decide to fall
//! back to the classic-SFTP path.
//!
//! # Negotiated file-checksum length (CLAUDE-AV-B3-18)
//!
//! File-list checksums and delta-stream trailers have no length prefix.
//! Their width must therefore follow the algorithm that won checksum
//! negotiation. [`AerorsyncDriver::negotiated_file_checksum_len`] is the
//! width of a supported [`FileChecksumKind`]; assuming 16 made downloads
//! from `xxh64` and `xxh3` peers wait forever for eight bytes that were
//! never coming. Named unsupported winners (`none`, `sha256`, `sha512`,
//! `xxhash`, unknown names), a disjoint advertisement and an empty one are
//! `NegotiationFailed` immediately after the preamble, before any
//! file-list byte.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::aerorsync::engine_adapter::{
    apply_delta_streaming, BaselineSource, BlockStrongAlgo, DeltaEngineAdapter, DeltaPlanProducer,
    EngineDeltaOp, EngineSignatureBlock, RollingDeltaPlanProducer,
};
use crate::aerorsync::events::{AerorsyncEvent, EventSink};
use crate::aerorsync::real_wire::{
    compress_zstd_literal_stream, decode_file_list_entry, decode_item_flags, decode_ndx,
    decode_protocol_version, decode_server_hello, decode_server_preamble,
    decode_server_preamble_with, decode_sum_block, decode_sum_head, decode_summary_frame,
    decode_varint, delta_end_marker, encode_client_negotiated_strings, encode_client_preamble,
    encode_delta_op_in, encode_delta_stream_in, encode_file_list_terminator, encode_item_flags,
    encode_ndx, encode_protocol_version, encode_sum_block, encode_sum_head, encode_summary_frame,
    encode_xattr_datum_section, encode_xattr_request_section, is_symlink_mode, max_literal_op_len,
    resolve_xattr_datum_section, try_encode_file_list_entry, ClientPreamble, DeflateLiteralDecoder,
    DeflateLiteralStreamEncoder, DeltaOp, DeltaStreamDecoder, DeltaStreamGrammar,
    DeltaStreamReport, DeltaStreamState, FileListCodecState, FileListDecodeOptions,
    FileListDecodeOutcome, FileListEntry, MuxHeader, MuxPoll, MuxStreamReader, MuxTag, NdxState,
    PreambleCompression, RealWireError, SumBlock, SumHead, SummaryFrame, XattrWireEntry,
    ZstdLiteralStreamEncoder, ZstdSessionDecoder, CF_SAFE_FLIST, CF_VARINT_FLIST_FLAGS,
    DEFLATE_SYNC_FLUSH_TAIL, NDX_DONE, NDX_FLIST_EOF,
};
use crate::aerorsync::remote_command::{
    always_checksum_from_args, metadata_flags_from_args, preamble_compression_from_args,
    ArgvCompression, EffectiveMetadataFlags, RemoteCommandFlavor, RemoteCommandSpec,
};
use crate::aerorsync::transport::{CancelHandle, RawByteStream, RawRemoteShellTransport};
use crate::aerorsync::tree_driver::signature_s2length;
use crate::aerorsync::types::{
    AerorsyncError, AerorsyncErrorKind, SessionRole, SessionStats, UploadProof,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWrite, SeekFrom};
use xxhash_rust::xxh3::{xxh3_128, xxh3_128_with_seed, xxh3_64, Xxh3Default};
use xxhash_rust::xxh64::{xxh64, Xxh64};

/// Compute the 16-byte file-level strong checksum rsync verifies at the
/// end of the delta stream when `xxh128` is the negotiated algo.
///
/// Byte layout: pinned by `xxh128_wire_bytes_match_SIVAL64_pair`
/// against rsync 3.2.7 `checksum.c::hash_struct`:
///
/// ```text
/// out[0..8]  = lo_u64.to_le_bytes()   // SIVAL64(buf, 0, lo)
/// out[8..16] = hi_u64.to_le_bytes()   // SIVAL64(buf, 8, hi)
/// ```
///
/// where `(hi, lo)` come from splitting the xxh3_128 `u128` at the
/// 64-bit boundary.
fn compute_xxh128_wire(data: &[u8]) -> Vec<u8> {
    compute_xxh128_wire_with_seed(data, 0)
}

fn compute_xxh128_wire_with_seed(data: &[u8], seed: u64) -> Vec<u8> {
    let hash = if seed == 0 {
        xxh3_128(data)
    } else {
        xxh3_128_with_seed(data, seed)
    };
    xxh128_wire_bytes(hash)
}

/// CLAUDE-AV-B3-12: split an xxh3-128 digest into rsync's 16-byte wire
/// layout. Extracted so the streaming sender, the bulk sender, and the
/// download-side whole-file verify all serialise the digest through one
/// place instead of three hand-rolled copies of the same byte order.
pub(crate) fn xxh128_wire_bytes(hash: u128) -> Vec<u8> {
    let lo = hash as u64;
    let hi = (hash >> 64) as u64;
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&lo.to_le_bytes());
    out.extend_from_slice(&hi.to_le_bytes());
    out
}

/// `SumHead.remainder_length` for a `file_size`-byte baseline with the
/// given wire `block_length`: `file_size mod block_length`, computed in
/// u64 so baselines >= 2 GiB do not wrap through a signed 32-bit cast.
/// Mirrors `generator.c`'s derivation (`(int32)(size % blength)`); the
/// result always fits i32 because it is strictly smaller than
/// `block_length`, itself an i32 on the wire.
fn sum_head_remainder(file_size: u64, block_length: i32) -> i32 {
    if block_length <= 0 {
        return 0;
    }
    (file_size % block_length as u64) as i32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileChecksumKind {
    Xxh128,
    Xxh3,
    Xxh64,
    Md5,
    Md4,
    Sha1,
}

impl FileChecksumKind {
    fn try_from_negotiated_name(name: &str) -> Result<Self, AerorsyncError> {
        match name {
            XXH128_ALGO_NAME => Ok(Self::Xxh128),
            XXH3_ALGO_NAME => Ok(Self::Xxh3),
            XXH64_ALGO_NAME => Ok(Self::Xxh64),
            MD5_ALGO_NAME => Ok(Self::Md5),
            MD4_ALGO_NAME => Ok(Self::Md4),
            SHA1_ALGO_NAME => Ok(Self::Sha1),
            other => Err(unsupported_checksum_error(other)),
        }
    }

    fn wire_len(self) -> usize {
        match self {
            Self::Xxh128 | Self::Md5 | Self::Md4 => A2_3_FILE_CHECKSUM_LEN,
            Self::Xxh3 | Self::Xxh64 => 8,
            Self::Sha1 => 20,
        }
    }

    /// Whole-file digest for the delta trailer and the `--checksum`
    /// file-list field. UNSEEDED for every kind: rsync 3.2.7 `sum_init`
    /// ignores its seed argument on all the negotiable paths (only the
    /// pre-negotiation `CSUM_MD4_OLD/BUSTED/ARCHAIC` variants mix it in,
    /// and name negotiation can never select those), and `file_checksum`
    /// never seeds. Per-block digests seed via [`BlockStrongAlgo`]
    /// instead: that asymmetry is the B3-12 pin.
    pub(super) fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Xxh128 => compute_xxh128_wire(data),
            Self::Xxh3 => xxh3_64(data).to_le_bytes().to_vec(),
            Self::Xxh64 => xxh64(data, 0).to_le_bytes().to_vec(),
            Self::Md5 => {
                use md5::{Digest, Md5};
                Md5::digest(data).to_vec()
            }
            Self::Md4 => {
                use md4::{Digest, Md4};
                Md4::digest(data).to_vec()
            }
            Self::Sha1 => {
                use sha1::{Digest, Sha1};
                Sha1::digest(data).to_vec()
            }
        }
    }

    pub(super) fn streaming_hasher(self) -> FileChecksumHasher {
        use md5::Digest;
        match self {
            Self::Xxh128 => FileChecksumHasher::Xxh128(Xxh3Default::new()),
            Self::Xxh3 => FileChecksumHasher::Xxh3(Xxh3Default::new()),
            Self::Xxh64 => FileChecksumHasher::Xxh64(Xxh64::new(0)),
            Self::Md5 => FileChecksumHasher::Md5(md5::Md5::new()),
            Self::Md4 => FileChecksumHasher::Md4(md4::Md4::new()),
            Self::Sha1 => FileChecksumHasher::Sha1(sha1::Sha1::new()),
        }
    }
}

pub(super) enum FileChecksumHasher {
    Xxh128(Xxh3Default),
    Xxh3(Xxh3Default),
    Xxh64(Xxh64),
    Md5(md5::Md5),
    Md4(md4::Md4),
    Sha1(sha1::Sha1),
}

impl FileChecksumHasher {
    pub(super) fn update(&mut self, data: &[u8]) {
        use md5::Digest;
        match self {
            Self::Xxh128(hasher) | Self::Xxh3(hasher) => hasher.update(data),
            Self::Xxh64(hasher) => hasher.update(data),
            Self::Md5(hasher) => Digest::update(hasher, data),
            Self::Md4(hasher) => Digest::update(hasher, data),
            Self::Sha1(hasher) => Digest::update(hasher, data),
        }
    }

    pub(super) fn finish(self) -> Vec<u8> {
        use md5::Digest;
        match self {
            Self::Xxh128(hasher) => xxh128_wire_bytes(hasher.digest128()),
            Self::Xxh3(hasher) => hasher.digest().to_le_bytes().to_vec(),
            Self::Xxh64(hasher) => hasher.digest().to_le_bytes().to_vec(),
            Self::Md5(hasher) => hasher.finalize().to_vec(),
            Self::Md4(hasher) => hasher.finalize().to_vec(),
            Self::Sha1(hasher) => hasher.finalize().to_vec(),
        }
    }
}

/// Checksum algorithm names the download-side whole-file verify can
/// recompute in-tree. Named unsupported winners (sha256, sha512, none,
/// xxhash, unknown names) are rejected at preamble time, so the verify
/// path never has to guess a digest it cannot recompute.
pub(crate) const XXH128_ALGO_NAME: &str = "xxh128";
/// CLAUDE-AV-B3-14: md5 whole-file trailer, the practical fallback
/// real rsync uses when xxh* is unavailable. Same 16-byte length as
/// xxh128 (`A2_3_FILE_CHECKSUM_LEN`), unseeded (see `sum_init` for
/// `CSUM_MD5` in rsync 3.2.7). CLAUDE-AV-B3-17: also the per-block
/// strong algo via `get_checksum2` (seeded; see `CF_CHKSUM_SEED_FIX`).
pub(crate) const MD5_ALGO_NAME: &str = "md5";
/// CLAUDE-AV-B3-18: rsync's two 64-bit xxhash names. Despite its name,
/// `xxh3` is the 8-byte variant; the 16-byte variant is `xxh128`.
pub(crate) const XXH3_ALGO_NAME: &str = "xxh3";
pub(crate) const XXH64_ALGO_NAME: &str = "xxh64";
/// Y-RSC.3: legacy md4, the last-resort compatibility entry of the
/// advertisement. Whole-file trailer and file-list digest are UNSEEDED
/// (rsync 3.2.7 `sum_init` mixes the seed only for the pre-negotiation
/// `CSUM_MD4_OLD/BUSTED/ARCHAIC` variants, never for the negotiated
/// `CSUM_MD4`); the per-block strong via the builtin `get_checksum2`
/// branch APPENDS the seed to the data (see [`BlockStrongAlgo::Md4`]).
pub(crate) const MD4_ALGO_NAME: &str = "md4";
/// Y-RSC.3: sha1, negotiable when a peer advertises it (stock rsync
/// builds it via OpenSSL EVP). NOT part of our default advertisement;
/// reachable through the `AEROFTP_RSYNC_CSUM_ALGOS` override. 20-byte
/// digest; whole-file trailer unseeded, per-block seeded seed-first
/// (see [`BlockStrongAlgo::Sha1`]).
pub(crate) const SHA1_ALGO_NAME: &str = "sha1";

/// rsync.h `CF_CHKSUM_SEED_FIX` (`1<<5`). When set in the server's
/// `compat_flags`, `proper_seed_order=1` and `get_checksum2` for
/// `CSUM_MD5` feeds seed LE bytes *before* the block data. Without it
/// the legacy order is data then seed. CLAUDE-AV-B3-17.
const CF_CHKSUM_SEED_FIX: i32 = 1 << 5;

/// The most one raw-stream read returns. Not less than an SSH packet (32 KiB
/// from OpenSSH): a transport hands a larger packet over in pieces, copying
/// the rest each time.
const RAW_READ_CHUNK: usize = 64 * 1024;

/// How long [`AerorsyncDriver::close_stream`] waits for a connection that may
/// be the very thing that failed.
const CLOSE_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a channel that stays open may keep back the exit status of a
/// command that has nothing left to do.
const EXIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the exit status may follow the end of the command's output.
const BROKEN_OFF_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// How long stderr may follow an error the server reported in the protocol.
const REPORTED_LIMIT: std::time::Duration = std::time::Duration::from_millis(250);

/// What the driver learned about the rsync behind an endpoint, keyed by
/// `(host, port, user)` and read from the preamble of each session.
///
/// `Legacy` (3.1.x, which negotiates nothing) only spares such a peer the
/// reopen `open_and_negotiate` performs, and correctness never depends on
/// it: a stale entry sends `--new-compress` to a 3.2+ server, which accepts
/// it and agrees on zlibx (measured 2026-09-24 against rsync 3.2.7); should
/// that session fail anyway (a `ForceCommand` that filters options), the
/// entry is dropped and the session retried once with the original argv. A
/// missing entry costs one reopen. Hence no expiry, only a size bound.
///
/// `Refused` (protocol 30, rsync 3.0.x) turns every session to the endpoint
/// away before it opens, so a sync batch, which runs no probe, pays one
/// refused session per endpoint instead of one per file. It expires after
/// [`REFUSAL_TTL`](peer_dialect::REFUSAL_TTL), thirty minutes, as long as
/// the application's probe cache keeps a negative verdict (`CACHE_TTL_ERR`),
/// so the two caches agree and an upgraded server gets the native path back
/// without a restart.
mod peer_dialect {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    pub(super) type Endpoint = (String, u16, String);

    const MAX_ENDPOINTS: usize = 256;
    pub(super) const REFUSAL_TTL: Duration = Duration::from_secs(1800);

    #[derive(Clone, Copy)]
    enum Dialect {
        Legacy,
        Refused { at: Instant },
    }

    fn with_table<R>(f: impl FnOnce(&mut HashMap<Endpoint, Dialect>) -> R) -> R {
        static TABLE: OnceLock<Mutex<HashMap<Endpoint, Dialect>>> = OnceLock::new();
        let mut table = TABLE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut table)
    }

    pub(super) fn is_known_legacy(endpoint: &Endpoint) -> bool {
        with_table(|table| matches!(table.get(endpoint), Some(Dialect::Legacy)))
    }

    pub(super) fn is_refused(endpoint: &Endpoint) -> bool {
        is_refused_at(endpoint, Instant::now())
    }

    pub(super) fn is_refused_at(endpoint: &Endpoint, now: Instant) -> bool {
        with_table(|table| match table.get(endpoint) {
            Some(Dialect::Refused { at }) if now.saturating_duration_since(*at) < REFUSAL_TTL => {
                true
            }
            Some(Dialect::Refused { .. }) => {
                table.remove(endpoint);
                false
            }
            _ => false,
        })
    }

    /// A session got past the protocol gate.
    pub(super) fn record_negotiation(endpoint: Endpoint, negotiates_strings: bool) {
        if negotiates_strings {
            forget(&endpoint);
        } else {
            insert(endpoint, Dialect::Legacy);
        }
    }

    /// A session was turned away by the protocol gate.
    pub(super) fn record_refusal(endpoint: Endpoint) {
        insert(endpoint, Dialect::Refused { at: Instant::now() });
    }

    pub(super) fn forget(endpoint: &Endpoint) {
        with_table(|table| {
            table.remove(endpoint);
        });
    }

    fn with_unconfirming<R>(f: impl FnOnce(&mut HashMap<Endpoint, Instant>) -> R) -> R {
        static TABLE: OnceLock<Mutex<HashMap<Endpoint, Instant>>> = OnceLock::new();
        let mut table = TABLE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut table)
    }

    /// Whether the endpoint lately refused to be asked for confirmations.
    /// A stale entry costs the wait for the exit status, nothing else.
    pub(super) fn refuses_confirmation(endpoint: &Endpoint) -> bool {
        with_unconfirming(|table| {
            table
                .get(endpoint)
                .is_some_and(|at| at.elapsed() < REFUSAL_TTL)
        })
    }

    pub(super) fn record_confirmation_refused(endpoint: Endpoint) {
        with_unconfirming(|table| {
            if table.len() >= MAX_ENDPOINTS && !table.contains_key(&endpoint) {
                table.clear();
            }
            table.insert(endpoint, Instant::now());
        });
    }

    fn insert(endpoint: Endpoint, dialect: Dialect) {
        with_table(|table| {
            if table.len() >= MAX_ENDPOINTS && !table.contains_key(&endpoint) {
                table.clear();
            }
            table.insert(endpoint, dialect);
        });
    }
}

/// Whether a `--new-compress` session to an endpoint known as legacy that
/// opened and then failed is worth one retry with the original argv. A
/// cancel, a rejected host key and a protocol refusal come back the same
/// whatever the argv.
fn failure_depends_on_argv(err: &AerorsyncError) -> bool {
    !matches!(
        err.kind,
        AerorsyncErrorKind::Cancelled
            | AerorsyncErrorKind::HostKeyRejected
            | AerorsyncErrorKind::PinnedKeyMismatch
            | AerorsyncErrorKind::UnsupportedVersion
    )
}

/// Oldest peer protocol the native path speaks. rsync 3.0.x speaks 30,
/// whose wire this module has never been measured against; it is refused
/// before any data moves, as `UnsupportedVersion`, so the file goes over a
/// plain SFTP transfer without delta (the fallback on every platform once
/// the native path is the delta transport).
pub(crate) const MIN_PEER_PROTOCOL: u32 = 31;

/// Above every protocol an rsync announces: four bytes that say more are not
/// a greeting.
const NEWEST_PEER_PROTOCOL: u32 = 99;

/// P3-T01 W1.2: read-side chunking for the streaming source reader of
/// `send_delta_phase_streaming`. 4 MiB matches the SFTP/HTTP range
/// default and keeps the per-chunk allocation tax (one `vec![0u8; N]`
/// per `read()` call) negligible on multi-GiB sources.
///
/// The producer drains its sliding window after each chunk, so
/// resident memory stays bounded by `block_size + literal_run_length`
/// regardless of `STREAMING_READ_CHUNK_BYTES`. The constant only
/// trades I/O syscalls vs. allocation; bigger is fine, smaller is fine,
/// 4 MiB is the documented default.
const STREAMING_READ_CHUNK_BYTES: usize = 4 * 1024 * 1024;

// A2.2 signature phase constants.
//
// `ITEM_TRANSFER` is the per-file flag (u16) the server-generator sets
// when it wants the sender to push actual delta bytes: i.e. every file
// that we are about to exchange signatures for. `ITEM_REPORT_CHANGE` is
// the common companion bit telling the client "log this as changed".
// Neither mapping belongs in a shared module yet; when a second
// consumer emerges in S8j we will promote to `real_wire.rs`.
const ITEM_TRANSFER: u16 = 0x8000;
const ITEM_REPORT_CHANGE: u16 = 0x0002;
/// X.2b: `ITEM_REPORT_XATTR` (`1<<8` in `rsync.h`). Set on a per-file
/// iflags word when that entry carries extended attributes, and it is
/// this bit, not the presence of any over-threshold value, that says an
/// out-of-band xattr datum section follows the header on the wire.
///
/// Measured as the difference between the `02 a0` and `02 a1` shortints
/// in `06-xattr-oob-wire-evidence.md` §3: with `-X` on, a file with no
/// attribute emits `a0` and no section, a file with even a single small
/// attribute emits `a1` and a section consisting of the lone terminator.
pub(super) const ITEM_REPORT_XATTR: u16 = 0x0100;
/// iflags emitted by the driver in the download path, replicating the
/// frozen oracle's client→server first-file signature shape.
const A2_2_DOWNLOAD_IFLAGS: u16 = ITEM_TRANSFER | ITEM_REPORT_CHANGE;
/// The per-file ndx the driver expects/emits in the single-file A2.2
/// scope. First file of the list, baseline `-1` → diff `+2` → `+1`.
const A2_2_FIRST_FILE_NDX: i32 = 1;
/// Frozen download client->server stream starts with four zero bytes
/// before the server sends the file list and before the receiver's
/// first per-file signature header. Stock rsync emits this
/// receiver-side housekeeping prefix before `write_sum_head`; without
/// it the remote sender waits and never produces the file list.
const A2_2_DOWNLOAD_SIGNATURE_PREFIX_ZEROS: usize = 4;
/// Frozen download client->server stream appends five `NDX_DONE`
/// markers after the receiver's per-file signatures. These finish the
/// receiver-side phase bookkeeping before the remote sender starts
/// producing delta bytes.
const A2_2_DOWNLOAD_SIGNATURE_TAIL_NDX_DONE_COUNT: usize = 5;
/// Historical default for file-level strong checksums (xxh128 / md5 /
/// md4). CLAUDE-AV-B3-18: receive paths use the negotiated width instead;
/// this remains the conservative fallback for absent or unknown winners.
const A2_3_FILE_CHECKSUM_LEN: usize = 16;

/// S8j download: exact count of `NDX_DONE` markers rsync 3.2.7 interleaves
/// between the file-level checksum trailer and the `SummaryFrame` on the
/// server→client app stream. Pinned by `tests.rs` against the frozen
/// download capture (`FROZEN_ORACLE_PRE_SUMMARY_NDX_DONE_COUNT = 3`);
/// kept as an explicit constant here so the driver's drain logic breaks
/// loudly if rsync ever shifts the marker count.
const PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD: usize = 3;

/// State machine phase for the native driver session.
///
/// Pub because the A4 adapter (`AerorsyncDeltaTransport`) may want to
/// inspect it for fallback decisions; the internals exposed are
/// informational only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AerorsyncSessionPhase {
    PreConnect,
    /// Reserved for A2.1+ when probe() is wired into the drive loop.
    #[allow(dead_code)]
    ProbeOk,
    /// Raw byte-stream channel has been opened on the transport.
    RawStreamOpen,
    /// Outbound client preamble has been written to the wire.
    ServerPreambleSent,
    /// Inbound server preamble has been decoded.
    ClientPreambleRecvd,
    /// Upload path: file list entry + terminator mid-flight.
    FileListSending,
    /// Upload path: file list fully emitted.
    FileListSent,
    /// Download path: file list entry decoding in progress.
    FileListReceiving,
    /// Download path: file list fully received.
    FileListReceived,
    /// Upload path: draining ndx+iflags+sum_head from the server.
    SumHeadReceiving,
    /// Upload path: reading the `count` sum_blocks one by one.
    SumBlocksReceiving,
    /// Download path: ndx+iflags+sum_head emitted on the wire.
    SumHeadSent,
    /// Download path: all sum_blocks flushed on the wire.
    SumBlocksSent,
    /// Upload path: computing delta and emitting wire ops.
    DeltaSending,
    /// Upload path: END_FLAG + file_checksum trailer written.
    DeltaSent,
    /// Download path: draining delta stream + decoding ops.
    DeltaReceiving,
    /// Download path: reconstructed file bytes ready.
    DeltaReceived,
    /// A2.4: reading the server's final SummaryFrame.
    SummaryReceiving,
    /// A2.4: SummaryFrame decoded, session_stats populated.
    SummaryReceived,
    /// A2.4: raw stream has been shut down cleanly.
    Complete,
    /// Stub frontier: reserved for sub-phases not yet wired. A2.4
    /// eliminates the stub frontier for happy-path flow; the variant
    /// stays for future incremental sub-steps.
    #[allow(dead_code)]
    Stub,
    /// Irrecoverable error observed; terminal.
    Failed,
}

/// Which literal codec the negotiated compressor maps onto.
///
/// Kept separate from the negotiated *name* so an algorithm we advertise
/// but cannot drive is a case the compiler forces every caller to handle,
/// rather than something that quietly reads as "no compression".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LiteralCompression {
    /// zstd, the modern default (rsync 3.2.0 and later).
    Zstd,
    /// `zlibx`: raw deflate, `Z_SYNC_FLUSH` per record, no matched-data
    /// history coupling. What every pre-3.2 peer ends up on.
    ///
    /// The codec and outer token framing are pinned against the dedicated
    /// rsync 3.1.3 D31 byte oracle. `send_deflated_token` uses the same
    /// TOKEN*/DEFLATED_DATA grammar as `send_zstd_token`; only the literal
    /// stream and its flush boundaries differ.
    Deflate,
    /// Negotiation produced `none`, or the peer sent no algorithm list at
    /// all: literals ride the wire raw.
    None,
    /// Agreed on something this client has no codec for (legacy `zlib`,
    /// `lz4`). Carries the name so the error can say which.
    Unsupported(String),
}

/// Stateful compressor used by the bounded upload path. Unlike the legacy
/// slice-of-slices helpers, this owns only the codec history and one literal's
/// output at a time, so callers can write each result before reading the next
/// source slab.
enum StreamingLiteralEncoder {
    Zstd(ZstdLiteralStreamEncoder),
    Deflate(DeflateLiteralStreamEncoder),
    None,
}

impl StreamingLiteralEncoder {
    fn new(compression: LiteralCompression) -> Result<Self, AerorsyncError> {
        match compression {
            LiteralCompression::Zstd => ZstdLiteralStreamEncoder::new()
                .map(Self::Zstd)
                .map_err(|e| map_realwire_error(e, "zstd streaming encoder")),
            LiteralCompression::Deflate => Ok(Self::Deflate(DeflateLiteralStreamEncoder::new())),
            LiteralCompression::None => Ok(Self::None),
            LiteralCompression::Unsupported(name) => Err(unsupported_compressor_error(&name)),
        }
    }

    fn compress_literal(&mut self, literal: &[u8]) -> Result<Vec<u8>, AerorsyncError> {
        match self {
            Self::Zstd(encoder) => encoder
                .compress_literal(literal)
                .map_err(|e| map_realwire_error(e, "zstd compress streaming literal")),
            Self::Deflate(encoder) => encoder
                .compress_literal(literal)
                .map_err(|e| map_realwire_error(e, "deflate compress streaming literal")),
            Self::None => Ok(literal.to_vec()),
        }
    }

    /// A copied block ends a run of literals.
    fn end_run(&mut self) {
        if let Self::Deflate(encoder) = self {
            encoder.end_run();
        }
    }
}

/// Literal bytes [`AerorsyncDriver::pump_delta_stream`] collects into
/// one `apply_delta_streaming` call before writing them out. Together
/// with the step size of the literal decoders this caps the plaintext
/// the receive loop holds at any moment, whatever the file size.
const RECEIVE_APPLY_BATCH_BYTES: usize = 256 * 1024;

/// Upper bound on queued engine ops per apply call, so a long run of
/// copied blocks is applied in slices too.
const RECEIVE_APPLY_BATCH_OPS: usize = 4096;

/// The wire strong sum of one block under `strong_algo`; `seed` is the
/// session checksum seed, used by the algos that carry none of their own.
fn wire_block_strong_for(strong_algo: BlockStrongAlgo, seed: u64, block: &[u8]) -> Vec<u8> {
    match strong_algo {
        BlockStrongAlgo::Xxh128 { seed } => compute_xxh128_wire_with_seed(block, seed),
        BlockStrongAlgo::Xxh64 { .. } | BlockStrongAlgo::Xxh3_64 { .. } => {
            strong_algo.digest(block)[..8].to_vec()
        }
        // Y-RSC.3: 16-byte seeded digests (md5 proper/legacy
        // order, md4 data-then-seed).
        BlockStrongAlgo::Md5 { .. } | BlockStrongAlgo::Md4 { .. } => {
            strong_algo.digest(block)[..16].to_vec()
        }
        // Y-RSC.3: 20-byte seed-first sha1.
        BlockStrongAlgo::Sha1 { .. } => strong_algo.digest(block)[..20].to_vec(),
        BlockStrongAlgo::Sha256 | BlockStrongAlgo::Unknown => {
            compute_xxh128_wire_with_seed(block, seed)
        }
    }
}

/// One unit of pending work inside [`DeltaReceiveDecoder`].
#[derive(Debug)]
enum ReceiveWork {
    /// One wire literal record, still compressed (or raw bytes when no
    /// compressor was negotiated).
    Record(Vec<u8>),
    /// The literal run closed (a `CopyRun` or the end of the stream
    /// followed): deflate re-attaches the stripped sync-flush tail and
    /// drains what is still pending.
    RunEnd,
    /// The next `remaining` blocks of a `CopyRun`, starting at `next`.
    Copy { next: u32, remaining: u32 },
}

/// Per-file literal decompression state for the fused delta receive
/// loop ([`AerorsyncDriver::pump_delta_stream`]), the step-by-step
/// form of rsync's `recv_deflated_token` / `recv_zstd_token`.
///
/// Wire ops go in through [`Self::push`]; engine ops come out of
/// [`Self::next_engine_op`] one at a time, and a literal never comes
/// out larger than one decoder step (the zstd or inflate staging
/// buffer). Nothing is held per literal run: a file whose content
/// changed entirely is one long run, and it streams through in
/// bounded pieces instead of being decompressed into one buffer
/// (MRSYNC01 D-DL-QUAD, review R1).
///
/// The zstd context lives as long as this decoder, which is one file
/// of a single-file session, so it IS the session context; the tree
/// driver, whose zstd frame spans many files, hands its session context
/// in with [`Self::with_zstd`] and takes it back with
/// [`Self::into_zstd`]. Deflate is
/// per file as in rsync (`inflateReset` at `token.c:520-521`): the
/// inflater is created lazily on the first literal record and dropped
/// with the decoder.
///
/// Splitting a run into many `EngineDeltaOp::Literal` pieces changes
/// nothing downstream: `apply_delta_streaming` writes literal bytes in
/// order, and the receive statistics count copied blocks only.
pub(super) struct DeltaReceiveDecoder {
    compression: LiteralCompression,
    zstd_rx: Option<ZstdSessionDecoder>,
    deflate_rx: Option<DeflateLiteralDecoder>,
    /// True between the first `Literal` of a run and the op that
    /// closes it.
    run_open: bool,
    queue: std::collections::VecDeque<ReceiveWork>,
    /// Read position inside the input of the front `Record` / `RunEnd`.
    input_pos: usize,
}

impl DeltaReceiveDecoder {
    fn new(compression: LiteralCompression) -> Self {
        Self::with_zstd(compression, None)
    }

    /// A decoder continuing a session-wide zstd context (`None` starts
    /// one on the first zstd literal).
    pub(super) fn with_zstd(
        compression: LiteralCompression,
        zstd_rx: Option<ZstdSessionDecoder>,
    ) -> Self {
        Self {
            compression,
            zstd_rx,
            deflate_rx: None,
            run_open: false,
            queue: std::collections::VecDeque::new(),
            input_pos: 0,
        }
    }

    /// The session-wide zstd context, to carry into the next file.
    pub(super) fn into_zstd(self) -> Option<ZstdSessionDecoder> {
        self.zstd_rx
    }

    /// Queue one decoded wire op. An unsupported compressor fails on
    /// the first literal, before any byte of it is applied.
    pub(super) fn push(&mut self, op: DeltaOp) -> Result<(), AerorsyncError> {
        match op {
            DeltaOp::Literal { compressed_payload } => {
                if let LiteralCompression::Unsupported(name) = &self.compression {
                    return Err(unsupported_compressor_error(name));
                }
                // An empty record carries no bytes and must not open a
                // run: a deflate tail on a run that never fed the
                // inflater would be spurious.
                if !compressed_payload.is_empty() {
                    self.run_open = true;
                    self.queue
                        .push_back(ReceiveWork::Record(compressed_payload));
                }
            }
            DeltaOp::CopyRun {
                start_token_index,
                run_length,
            } => {
                self.close_run();
                if start_token_index < 0 {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "negative block index {start_token_index} in delta CopyRun"
                    )));
                }
                if run_length > 0 {
                    self.queue.push_back(ReceiveWork::Copy {
                        next: start_token_index as u32,
                        remaining: run_length,
                    });
                }
            }
        }
        Ok(())
    }

    /// Close the trailing literal run once the delta stream is
    /// finished. Drain [`Self::next_engine_op`] afterwards.
    pub(super) fn finish(&mut self) {
        self.close_run();
    }

    fn close_run(&mut self) {
        if !self.run_open {
            return;
        }
        self.run_open = false;
        if matches!(self.compression, LiteralCompression::Deflate) {
            self.queue.push_back(ReceiveWork::RunEnd);
        }
    }

    /// The next engine op, or `None` when everything queued so far has
    /// been handed out. Each call does at most a bounded amount of
    /// decompression work per output op.
    pub(super) fn next_engine_op(&mut self) -> Result<Option<EngineDeltaOp>, AerorsyncError> {
        loop {
            let Some(front) = self.queue.front_mut() else {
                return Ok(None);
            };
            let (out, done) = match front {
                ReceiveWork::Copy { next, remaining } => {
                    let idx = *next;
                    *next = next.wrapping_add(1);
                    *remaining -= 1;
                    (Some(EngineDeltaOp::CopyBlock(idx)), *remaining == 0)
                }
                ReceiveWork::Record(payload) => match &self.compression {
                    LiteralCompression::None => {
                        (Some(EngineDeltaOp::Literal(std::mem::take(payload))), true)
                    }
                    LiteralCompression::Zstd => {
                        let (chunk, more) = self
                            .zstd_rx
                            .get_or_insert_with(ZstdSessionDecoder::new)
                            .decompress_step(payload, &mut self.input_pos)
                            .map_err(|e| map_realwire_error(e, "zstd decompress delta literal"))?;
                        (non_empty_literal(chunk), !more)
                    }
                    LiteralCompression::Deflate => {
                        let (chunk, more) = self
                            .deflate_rx
                            .get_or_insert_with(DeflateLiteralDecoder::new)
                            .inflate_step(payload, &mut self.input_pos, false)
                            .map_err(|e| {
                                map_realwire_error(e, "deflate decompress delta literal")
                            })?;
                        (non_empty_literal(chunk), !more)
                    }
                    LiteralCompression::Unsupported(name) => {
                        return Err(unsupported_compressor_error(name));
                    }
                },
                ReceiveWork::RunEnd => {
                    let (chunk, more) = self
                        .deflate_rx
                        .get_or_insert_with(DeflateLiteralDecoder::new)
                        .inflate_step(&DEFLATE_SYNC_FLUSH_TAIL, &mut self.input_pos, true)
                        .map_err(|e| map_realwire_error(e, "deflate decompress delta literal"))?;
                    (non_empty_literal(chunk), !more)
                }
            };
            if done {
                self.queue.pop_front();
                self.input_pos = 0;
            }
            if out.is_some() {
                return Ok(out);
            }
        }
    }
}

/// A decoder step's output as an engine literal, or `None` when the
/// step produced nothing (it only consumed input).
fn non_empty_literal(chunk: &[u8]) -> Option<EngineDeltaOp> {
    (!chunk.is_empty()).then(|| EngineDeltaOp::Literal(chunk.to_vec()))
}

/// Hand every engine op [`DeltaReceiveDecoder`] can produce right now
/// to `apply_delta_streaming`, in slices of at most
/// [`RECEIVE_APPLY_BATCH_BYTES`] literal bytes or
/// [`RECEIVE_APPLY_BATCH_OPS`] ops. Every literal byte handed over is
/// added to `literal_bytes`, as plaintext.
async fn apply_decoded_ops(
    literals: &mut DeltaReceiveDecoder,
    baseline: &mut dyn BaselineSource,
    writer: &mut HashingAsyncWriter<'_>,
    block_size: usize,
    literal_bytes: &mut u64,
) -> Result<(), AerorsyncError> {
    let mut batch: Vec<EngineDeltaOp> = Vec::new();
    let mut batch_literal_bytes = 0usize;
    loop {
        let next = literals.next_engine_op()?;
        let incoming = match &next {
            Some(EngineDeltaOp::Literal(bytes)) => bytes.len(),
            _ => 0,
        };
        // Flush BEFORE a literal would push the batch past the byte
        // bound: a batch exceeds the bound only when it is one single
        // piece larger than the bound.
        let would_overflow = !batch.is_empty()
            && (batch_literal_bytes + incoming > RECEIVE_APPLY_BATCH_BYTES
                || batch.len() >= RECEIVE_APPLY_BATCH_OPS);
        if would_overflow || (next.is_none() && !batch.is_empty()) {
            if let Err(e) =
                apply_delta_streaming(baseline, batch.drain(..), block_size, writer).await
            {
                return Err(match writer.refused_at_limit() {
                    Some(limit) => oversized_download_error(limit),
                    None => AerorsyncError::invalid_frame(format!("apply_delta_streaming: {e}")),
                });
            }
            batch_literal_bytes = 0;
        }
        match next {
            Some(op) => {
                batch_literal_bytes += incoming;
                *literal_bytes = literal_bytes.saturating_add(incoming as u64);
                batch.push(op);
            }
            None => return Ok(()),
        }
    }
}

/// In-memory `AsyncWrite` sink for the bulk download path: the fused
/// receive loop applies reconstructed bytes here instead of building
/// one `Vec<EngineDeltaOp>` per file first. `into_inner` returns the
/// buffer once the loop finishes.
struct VecAsyncWriter {
    buf: Vec<u8>,
}

impl VecAsyncWriter {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn into_inner(self) -> Vec<u8> {
        self.buf
    }
}

impl AsyncWrite for VecAsyncWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.buf.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// `AsyncWrite` wrapper that feeds every accepted byte through the
/// negotiated whole-file checksum hasher, so the trailer comparison at
/// END costs no second pass over the reconstructed file (MRSYNC01
/// condition 4). Hashing happens in `poll_write` AFTER the inner sink
/// reports how many bytes it took, so a partial write hashes exactly
/// the accepted prefix. `written` counts that prefix too: the length of
/// the reconstructed file.
///
/// `limit` is the size the file list announced for this file. A write
/// that would carry `written` past it is refused whole, before the
/// inner sink sees a byte of it, so a sender cannot grow the temporary
/// file beyond the announced size while the checksum trailer is still
/// outstanding. `None` applies no bound.
struct HashingAsyncWriter<'a> {
    inner: &'a mut (dyn AsyncWrite + Send + Unpin),
    hasher: FileChecksumHasher,
    written: u64,
    limit: Option<u64>,
    limit_refused: bool,
}

impl HashingAsyncWriter<'_> {
    /// The limit, when a write was refused for crossing it.
    fn refused_at_limit(&self) -> Option<u64> {
        self.limit.filter(|_| self.limit_refused)
    }

    /// Consume the wrapper and return the digest of every byte the
    /// inner sink accepted. Ends the borrow on `inner`.
    fn into_digest(self) -> Vec<u8> {
        self.hasher.finish()
    }
}

impl Unpin for HashingAsyncWriter<'_> {}

impl AsyncWrite for HashingAsyncWriter<'_> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.as_mut().get_mut();
        if let Some(limit) = this.limit {
            if this.written.saturating_add(buf.len() as u64) > limit {
                this.limit_refused = true;
                return std::task::Poll::Ready(Err(std::io::Error::other(format!(
                    "write past the {limit} bytes the file list announced"
                ))));
            }
        }
        match std::pin::Pin::new(&mut *this.inner).poll_write(cx, buf) {
            std::task::Poll::Ready(Ok(n)) => {
                this.hasher.update(&buf[..n]);
                this.written = this.written.saturating_add(n as u64);
                std::task::Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        std::pin::Pin::new(&mut *this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        std::pin::Pin::new(&mut *this.inner).poll_shutdown(cx)
    }
}

/// Turn a clean transport EOF on the download receive path into a plain
/// transport failure. The download never treats a close as a success: a
/// clean exit status says nothing about the local copy (libssh2 reports
/// 0 also when no exit-status message arrived). Nothing else on these
/// paths stands in for a verified transfer either: `NDX_DONE` and an
/// answer without `ITEM_TRANSFER` are refused as `RemoteError`. The
/// failure is pre-commit, so the transport falls back to classic SFTP;
/// dropping the clean class keeps any consumer from reading it as an
/// orderly end.
/// The reconstruction would exceed the size the file list announced.
/// The usual cause is a source that grew between the file list and the
/// transfer; a wrong or hostile sender looks the same. `RemoteError`,
/// pre-commit: the transport falls back to classic SFTP, the same
/// outcome the size guard of the transport layer gives a reconstruction
/// that ended short.
fn oversized_download_error(limit: u64) -> AerorsyncError {
    AerorsyncError::new(
        AerorsyncErrorKind::RemoteError,
        format!(
            "delta download exceeds the {limit} bytes the file list announced \
             (the source changed during the transfer or the sender is wrong)"
        ),
    )
}

fn truncated_download_error(err: AerorsyncError, context: &str) -> AerorsyncError {
    if !err.is_clean_transport_eof() {
        return err;
    }
    AerorsyncError::new(
        AerorsyncErrorKind::TransportFailure,
        format!("{context}: {}", err.detail),
    )
}

/// A download whose sender did not send the requested file. This client
/// always asks for the file with `ITEM_TRANSFER`, so no answer other than
/// the file header means "the local baseline is current": a missing
/// header is a file the sender skipped or could not open. The error is
/// raised before any local byte is written, so the transport can fall
/// back to classic SFTP, which reports the real cause.
fn sender_refused_file_error(what: impl std::fmt::Display) -> AerorsyncError {
    AerorsyncError::new(
        AerorsyncErrorKind::RemoteError,
        format!("delta download: the sender did not send the requested file ({what})"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignatureHeader {
    Transfer {
        ndx: i32,
        iflags: u16,
        head: SumHead,
    },
    NoopDone,
    /// Stock rsync skips an already-up-to-date file with `ndx + iflags`
    /// lacking `ITEM_TRANSFER` and sends **no sum_head** (the signature
    /// only follows a real transfer request, `sender.c` /
    /// `generator.c::recv_generator`). First observed live 2026-07-21
    /// against bookworm rsync 3.2.7 (proto 32 advertised): identical
    /// upload answered `ndx=1, iflags=0x0008` then the phase markers -
    /// the pre-fix driver blocked forever reading a sum_head that was
    /// never coming.
    Skipped {
        ndx: i32,
        iflags: u16,
    },
}

/// Per-endpoint capability advertisement used in the preamble exchange.
///
/// rsync's preamble carries a space-separated, priority-descending list
/// of checksum and compression algorithms. Stock rsync 3.2.x/3.4.x
/// accepts the full default advertisement (byte-pinned in CI lane 3).
/// This type exists so the driver can advertise a reduced list to a
/// non-stock `rsync --server` wrapper if a future endpoint needs it,
/// without touching the byte-pinned default path.
///
/// The default keeps the historical values verbatim so every existing
/// caller, frozen-byte fixture and the byte-identical CI lane are
/// unaffected. [`Self::for_host`] returns the default for every host
/// today; the per-host hook and the [`Self::with_env_overrides`]
/// live-tuning knobs are the supported way to deviate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreambleProfile {
    pub checksum_algos: String,
    pub compression_algos: String,
}

impl Default for PreambleProfile {
    fn default() -> Self {
        // B.2: SPACE-separated, priority-descending. Byte-pinned against
        // the frozen rsync 3.2.7 capture and CI lane 3 (rsync 3.4.1).
        //
        // The compression list deliberately does NOT mirror stock rsync's
        // `zstd lz4 zlibx zlib none`, and the reason is the negotiation
        // rule itself: the winner is the first name in OUR list that the
        // peer also advertises (see `negotiated_compression_algo`). So
        // every name here is a promise that we can drive the codec, and
        // advertising one we cannot is not a harmless superset, it is a
        // way to lose to ourselves. With stock's list, a peer built with
        // lz4 but without zstd made us pick `lz4`, for which there is no
        // codec in this module at all, and fall back to the classic
        // wrapper while `zlibx` sat one position lower, implemented and
        // measured. Same shape for `zlib`, which upstream itself split
        // `zlibx` out of: it feeds matched block data through the
        // compressor history on both ends (`token.c::see_deflate_token`)
        // and so needs rsync's patched internal zlib, whose
        // `inflateIncomp` is in neither the system zlib nor any Rust
        // crate. The rsync man page says as much: zlibx is zlib "with
        // matched data excluded from the compression stream (to try to
        // make it more compatible with an external zlib implementation)".
        //
        // `none` is listed last on purpose. Every stock rsync builds `none`
        // into its own list, so against a stock peer the two lists always
        // intersect and a peer that offers only codecs we decline lands on
        // uncompressed literals, which is a working delta transfer,
        // instead of an empty intersection. A peer whose list was narrowed
        // without `none` (`RSYNC_COMPRESS_LIST`) can still share nothing
        // with ours: then there is no winner, `literal_compression` falls
        // to raw literals and the stock peer refuses the negotiation on
        // its side. That turns the
        // `LiteralCompression::Unsupported` arm into a path the default
        // profile cannot reach; it stays reachable through
        // `AEROFTP_RSYNC_COMPRESS_ALGOS`, which is also the escape hatch
        // for restoring stock's list verbatim on an endpoint that wants
        // it.
        Self {
            checksum_algos: "xxh128 xxh3 xxh64 md5 md4".to_string(),
            compression_algos: "zstd zlibx none".to_string(),
        }
    }
}

/// Test stand-in for `AEROFTP_RSYNC_CSUM_ALGOS`, scoped to the calling thread.
/// The live checksum tests force an algorithm through it rather than through
/// the process environment, so no other test can see their value and no test
/// edits the environment while others read it.
#[cfg(test)]
pub(crate) mod test_checksum_override {
    use std::cell::RefCell;

    /// The forced algorithms and whether a profile has been built from them.
    struct Forced {
        algos: String,
        consumed: bool,
    }

    thread_local! {
        static FORCED: RefCell<Option<Forced>> = const { RefCell::new(None) };
    }

    /// The forced algorithms, recording that a profile used them.
    pub(crate) fn current() -> Option<String> {
        FORCED.with(|slot| {
            slot.borrow_mut().as_mut().map(|forced| {
                forced.consumed = true;
                forced.algos.clone()
            })
        })
    }

    /// Forces the checksum advertisement on this thread until dropped.
    pub(crate) struct ChecksumAlgosOverride(());

    impl ChecksumAlgosOverride {
        pub(crate) fn set(algos: impl Into<String>) -> Self {
            let algos = algos.into();
            FORCED.with(|slot| {
                *slot.borrow_mut() = Some(Forced {
                    algos,
                    consumed: false,
                })
            });
            Self(())
        }

        /// Clears the override and fails the test unless a profile on this
        /// thread was built from it: a transfer that resolved its profile on
        /// another thread would otherwise run the default algorithm while the
        /// test still passes.
        pub(crate) fn expect_consumed(self) {
            let consumed = FORCED.with(|slot| slot.borrow().as_ref().is_some_and(|f| f.consumed));
            drop(self);
            assert!(
                consumed,
                "the forced checksum algorithms never reached PreambleProfile::for_host on this thread"
            );
        }
    }

    impl Drop for ChecksumAlgosOverride {
        fn drop(&mut self) {
            FORCED.with(|slot| *slot.borrow_mut() = None);
        }
    }
}

impl PreambleProfile {
    /// Select a profile from the endpoint host. Every host (rsync.net,
    /// Hetzner, stock SFTP+rsync, the dev fixtures) currently keeps the
    /// default that is byte-pinned in CI. The per-host hook is preserved
    /// so a future non-stock endpoint can be mapped to a reduced
    /// advertisement here without disturbing the byte-pinned path; the
    /// `with_env_overrides` knobs cover live tuning in the meantime.
    pub fn for_host(_host: &str) -> Self {
        Self::resolve(|name| std::env::var(name).ok())
    }

    /// [`Self::for_host`] reading the environment through `env`. In tests a
    /// forced checksum advertisement replaces only the checksum knob, so the
    /// compression override still applies.
    fn resolve(env: impl Fn(&str) -> Option<String>) -> Self {
        let profile = Self::default().with_overrides_from(&env);
        #[cfg(test)]
        if let Some(algos) = test_checksum_override::current() {
            return profile.with_overrides_from(|name| {
                (name == "AEROFTP_RSYNC_CSUM_ALGOS").then(|| algos.clone())
            });
        }
        profile
    }

    /// Live-tuning escape hatch: `AEROFTP_RSYNC_CSUM_ALGOS` and
    /// `AEROFTP_RSYNC_COMPRESS_ALGOS` override the resolved profile at
    /// runtime so the exact algorithm set a stripped remote rsync
    /// wrapper accepts can be found against a live endpoint without a
    /// rebuild per attempt. No-op when unset (the common path), so
    /// production behaviour and the byte-pinned default are unchanged.
    pub fn with_env_overrides(self) -> Self {
        self.with_overrides_from(|name| std::env::var(name).ok())
    }

    /// [`Self::with_env_overrides`] reading the two knobs through `lookup`,
    /// so tests can drive it without touching the process environment.
    fn with_overrides_from(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        if let Some(v) = lookup("AEROFTP_RSYNC_CSUM_ALGOS") {
            if !v.trim().is_empty() {
                self.checksum_algos = v.trim().to_string();
            }
        }
        if let Some(v) = lookup("AEROFTP_RSYNC_COMPRESS_ALGOS") {
            if !v.trim().is_empty() {
                self.compression_algos = v.trim().to_string();
            }
        }
        self
    }
}

/// Append a hex + ASCII annotated record to a file under
/// `$AEROFTP_WIRE_DUMP_DIR`. Best-effort and env-gated: a single
/// `env::var` miss on the normal path, no panic, no behaviour change
/// when the variable is unset. Intended for isolating wire-protocol
/// drift against a real remote rsync (blocco-B methodology) and for
/// producing a concrete artifact to hand to a remote rsync operator.
fn wire_dump_append(file: &str, header: &str, bytes: &[u8]) {
    let dir = match std::env::var("AEROFTP_WIRE_DUMP_DIR") {
        Ok(d) if !d.is_empty() => d,
        _ => return,
    };
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 4 + 128);
    let _ = writeln!(out, "=== {header} ({} bytes) ===", bytes.len());
    for (i, chunk) in bytes.chunks(16).enumerate() {
        let _ = write!(out, "{:08x}  ", i * 16);
        for b in chunk {
            let _ = write!(out, "{b:02x} ");
        }
        for _ in chunk.len()..16 {
            let _ = write!(out, "   ");
        }
        let _ = write!(out, " |");
        for b in chunk {
            let c = *b;
            let _ = write!(
                out,
                "{}",
                if (0x20..0x7f).contains(&c) {
                    c as char
                } else {
                    '.'
                }
            );
        }
        let _ = writeln!(out, "|");
    }
    let _ = writeln!(out);
    let path = std::path::Path::new(&dir).join(file);
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(out.as_bytes());
    }
}

/// Record the exact client preamble (decoded fields + raw bytes) we put
/// on the wire. Env-gated via `wire_dump_append`.
fn wire_dump_client_preamble(
    protocol_version: u32,
    checksum_algos: &str,
    compression_algos: &str,
    raw: &[u8],
) {
    if std::env::var("AEROFTP_WIRE_DUMP_DIR")
        .map(|d| d.is_empty())
        .unwrap_or(true)
    {
        return;
    }
    let summary = format!(
        "protocol_version={protocol_version}\nchecksum_algos={checksum_algos:?}\ncompression_algos={compression_algos:?}",
    );
    wire_dump_append("client_preamble.txt", &summary, raw);
}

/// Record whatever the server sent before the preamble decoded (or
/// before it closed the channel). `state` distinguishes a clean decode
/// from a premature close so the artifact is self-describing.
fn wire_dump_server_response(received: &[u8], state: &str) {
    wire_dump_append(
        "server_response.txt",
        &format!("server-bytes-before-preamble state={state}"),
        received,
    );
}

fn validate_command_metadata_flags(
    command_spec: &RemoteCommandSpec,
    args: &[String],
) -> Result<(), AerorsyncError> {
    if command_spec.flavor != RemoteCommandFlavor::WrapperParity {
        if command_spec.preserve_acls || command_spec.preserve_xattrs {
            return Err(AerorsyncError::new(
                AerorsyncErrorKind::NegotiationFailed,
                "the aerorsync_serve development flavor has no -A/-X metadata negotiation",
            ));
        }
        return Ok(());
    }
    let effective = metadata_flags_from_args(args).ok_or_else(|| {
        AerorsyncError::new(
            AerorsyncErrorKind::NegotiationFailed,
            "rsync server argv has no recognised compact flag bundle",
        )
    })?;
    let requested = command_spec.requested_metadata_flags();
    if effective != requested {
        return Err(AerorsyncError::new(
            AerorsyncErrorKind::NegotiationFailed,
            format!(
                "effective rsync server flags negotiate o/g/l/D/A/X as {:?}, but the session codec requested {:?} (an override must keep -l: the file-list codec reads symlink targets only with it)",
                effective, requested
            ),
        ));
    }
    Ok(())
}

/// One frame from the sender's stream, as the tree driver sees it:
/// either a `MSG_DATA` payload or a `MSG_NO_SEND` notice for one index
/// (sender.c:366: the sender could not open the file, writes nothing
/// on the data stream for it and moves to the next request). The index
/// is the raw `u32` of the event, so the single-file refusal text stays
/// the same; the tree driver compares it against its `i32` ndx.
pub(super) enum TreeFrame {
    Data(Vec<u8>),
    NoSend(u32),
}

/// Real-wire rsync session driver. Parameterised on the raw-capable
/// remote-shell transport so both mock and SSH paths share the machinery.
///
/// A driver runs one session: its index baselines, frame reader and counters
/// are those of that connection. Another transfer needs a new driver, and is
/// refused with `IllegalStateTransition` on this one.
pub struct AerorsyncDriver<T: RawRemoteShellTransport> {
    transport: T,
    cancel_handle: CancelHandle,
    /// Preamble capability advertisement. Defaults to
    /// [`PreambleProfile::default`]; production overrides via
    /// [`Self::with_preamble_profile`] using [`PreambleProfile::for_host`].
    preamble_profile: PreambleProfile,

    // Populated by `perform_preamble_exchange`.
    protocol_version: u32,
    pub(super) compat_flags: i32,
    /// Whether the peer ran the negotiated strings (its compat flags carry
    /// `CF_VARINT_FLIST_FLAGS`). `None` until a server preamble was read.
    /// `Some(false)` is rsync 3.0.x / 3.1.x: MD5 checksums, classic
    /// file-list flags, no algorithm lists in either direction.
    peer_negotiates_strings: Option<bool>,
    /// Set by `perform_preamble_exchange` when the peer negotiates nothing
    /// and the argv carried `-z`, which such a peer reads as legacy zlib.
    /// `open_and_negotiate` reopens with `--new-compress` on this signal.
    legacy_peer_rejected_z: bool,
    /// Set by `perform_preamble_exchange` when the peer's protocol is below
    /// [`MIN_PEER_PROTOCOL`]; `open_and_negotiate` records the refusal.
    peer_protocol_refused: bool,
    /// Whether the command of the last session was started, and whether it
    /// answered as rsync does, which comes after it has read its options.
    session_opened: bool,
    peer_greeted: bool,
    /// Whether any session of this driver was started.
    any_session_opened: bool,
    /// Whether the command asks for confirmations of installed files.
    confirm_install: bool,
    /// The confirmations that came, two at most, each with whether the file
    /// had been sent by then.
    confirmations: Vec<(Option<u32>, bool)>,
    /// Whether this session uploads a link.
    uploads_link: bool,
    /// Whether the server closed the protocol to its last marker.
    clean_goodbye: bool,
    upload_proof: Option<UploadProof>,
    /// What went wrong around an upload that arrived.
    upload_remark: Option<String>,
    /// Whether the argv of the open session carries a compression list in
    /// the negotiated strings (from `preamble_compression_from_args`).
    preamble_compression: PreambleCompression,
    /// Whether the argv of the open session fixed compression to zlibx
    /// with `--new-compress`.
    argv_new_compress: bool,
    checksum_seed: u32,
    negotiated_checksum_algos: String,
    negotiated_compression_algos: String,

    /// Whether this session asked the remote `rsync --server` for `-X`,
    /// captured from the [`RemoteCommandSpec`] when the stream is opened.
    ///
    /// **This is the single source of truth for xattrs on the wire.**
    /// Three separate decisions have to agree, and each one on its own is
    /// enough to desynchronise the stream if it disagrees with the others:
    /// whether `-X` goes into the server flag bundle
    /// (`compact_flags_for`), whether the file-list codec expects a
    /// trailing xattr blob on every entry
    /// (`FileListDecodeOptions::preserve_xattrs`), and whether the sender
    /// emits the out-of-band datum section after the per-file header
    /// (`xattr_datum_section_bytes`). They used to be wired independently
    /// and only agreed because all three were hard-coded off; now they all
    /// read from here, which reads from the spec.
    pub(super) negotiated_xattrs: bool,

    /// Whether this session asked the remote `rsync --server` for `-A`.
    /// Twin of [`Self::negotiated_xattrs`]: command spec, session state
    /// and file-list decode options must agree, or the stream desynchronises
    /// by the ACL blob sitting between checksum and xattr.
    negotiated_acls: bool,

    /// The one session of this driver got past its preamble.
    session_used: bool,

    /// Effective compact-flag metadata captured from the argv actually sent.
    /// File-list decode options read owner/group from here instead of
    /// hardcoding `-o -g`.
    pub(super) effective_metadata: EffectiveMetadataFlags,

    /// Whether the effective server argv contains the user-facing `-c`
    /// option and therefore carries a whole-file checksum in each regular
    /// file-list entry. Product transfers use `-I` instead: an explicitly
    /// requested file is never quick-check skipped, while its integrity is
    /// still verified by the checksum trailer computed during the delta pass.
    /// Capture/oracle profiles retain `-c` and the historical two-pass shape.
    pub(super) file_list_checksum_enabled: bool,

    pub(super) phase: AerorsyncSessionPhase,
    pub(super) committed: bool,

    // A2.1 runtime state.
    stream: Option<<T as RawRemoteShellTransport>::RawStream>,
    mux_reader: MuxStreamReader,
    /// Outbound ndx state: tracks `prev_positive` / `prev_negative` for
    /// every `encode_ndx` we WRITE to the wire. Mirrors the static
    /// inside `io.c::write_ndx` (separate per direction in stock rsync).
    pub(super) outbound_ndx_state: NdxState,
    /// Inbound ndx state: tracks the same baselines for every
    /// `decode_ndx` we READ from the wire. Mirrors the static inside
    /// `io.c::read_ndx`. **B.2 Step 4**: had to be split from the
    /// shared `ndx_state` because conflating read+write state made the
    /// echoed NDX in `send_delta_phase_single_file` shift to a
    /// 3-byte form that the receiver decoded as garbage (rsync exit 2,
    /// "File-list index N not in 0 - -1").
    pub(super) inbound_ndx_state: NdxState,
    /// File-list accumulator. Len 0 or 1 in A2.1 (single-file scope).
    file_list: Vec<FileListEntry>,

    // A2.2 signature-phase state.
    /// Upload path: sum_head decoded from the server message.
    received_sum_head: Option<SumHead>,
    /// Upload path: signature blocks received from the server (length =
    /// `received_sum_head.count`).
    received_signatures: Vec<SumBlock>,
    /// Download path: sum_head we computed and emitted locally.
    sent_sum_head: Option<SumHead>,
    /// Download path: signature blocks we emitted on the wire. Kept for
    /// test visibility; carries the truncated-to-`s2length` strong halves
    /// that actually went on the wire.
    sent_signatures: Vec<SumBlock>,
    /// Last iflags value observed in upload (received) or emitted in
    /// download (sent).
    last_iflags: u16,
    /// Upload path: last NDX received from the receiver in the signature
    /// phase. The sender MUST echo this NDX back at the start of the
    /// delta phase (`sender.c:411` `write_ndx_and_attrs(f_out, ndx, ...)`),
    /// otherwise the receiver mis-aligns its read state and aborts with
    /// "Error allocating core memory buffers" (rsync exit 22).
    last_received_ndx: i32,
    /// Residual bytes left over after `read_signature_header` parsed
    /// `ndx + iflags + sum_head`: these belong to the following
    /// sum_blocks stream. Used as a prefix by `read_signature_blocks`
    /// so MSG_DATA payload bytes never get dropped on the floor.
    sig_residual_after_header: Vec<u8>,
    /// Upload path: stock rsync can answer the file-list with NDX_DONE
    /// when every file is already up to date. In that case there is no
    /// signature or delta payload to exchange, but the sender phase loop
    /// has already consumed one marker.
    upload_noop_transfer: bool,
    sender_phase_markers_seen: i32,

    // A2.3 delta-phase state.
    /// Download path: reconstructed destination file bytes after
    /// `adapter.apply_delta`. The A4 adapter writes them to a temp file
    /// and renames atomically; the driver itself never touches disk.
    /// Populated only on the bulk download path
    /// (`drive_download_through_delta`); stays `None` on the streaming
    /// path (`drive_download_through_delta_streaming`, W2.4) where the
    /// reconstructed bytes flow directly into the caller-supplied
    /// `AsyncWrite` sink passed by reference.
    reconstructed: Option<Vec<u8>>,
    /// Download path: file-level strong checksum trailer read from the
    /// wire, sized by [`Self::negotiated_file_checksum_len`] (16 bytes
    /// for xxh128 / md5 / md4, 8 for xxh3 / xxh64, 20 for sha1).
    received_file_checksum: Option<Vec<u8>>,
    /// Upload path: delta ops emitted on the wire, in emission order.
    /// Kept as a bounded diagnostic sample for test visibility: production
    /// callers should ignore this. The streaming path caps both entries and
    /// payload bytes so observability cannot reintroduce file-sized memory.
    #[cfg(test)]
    emitted_delta_ops: Vec<DeltaOp>,
    #[cfg(test)]
    emitted_delta_capture_bytes: usize,
    /// Upload path: total MSG_DATA payload bytes written. The numerator
    /// of the progress indicator; A4 exposes it to the UI.
    sent_data_bytes: u64,

    // A2.4 summary/done state.
    /// Server-reported `SummaryFrame` (totals + flist timings). `None`
    /// until the summary phase decodes successfully.
    received_summary: Option<SummaryFrame>,
    /// Session-level aggregated stats. `bytes_sent` / `bytes_received`
    /// are derived from `received_summary` when the server emits it;
    /// other fields stay at default (prototype-specific instrumentation
    /// deferred to A4 adapter).
    session_stats: SessionStats,

    // S8j session-finish state.
    /// Role this driver played for the current session; set by the
    /// `drive_*_inner` entry points. Drives the finish-session
    /// dispatcher (download receives summary, upload emits it).
    pub(super) session_role: Option<SessionRole>,
    /// Cumulative MSG_DATA payload bytes the driver has read from the
    /// remote. Mirror of `sent_data_bytes` for the inbound direction.
    /// Updated by `next_data_frame` after each Data poll.
    received_raw_bytes: u64,
    /// Residual post-mux bytes left by `drain_leading_ndx_done_download`
    /// that belong to the following `SummaryFrame`. `receive_summary_phase`
    /// prepends them to its decode buffer.
    pub(super) summary_seed: Vec<u8>,
    /// Remote command family currently being driven. WrapperParity is the
    /// ONLY flavor used in production (`AerorsyncDeltaTransport::upload` /
    /// `::download` pin it via `RemoteCommandSpec::upload` / `download`,
    /// locked by `remote_command::tests::*_is_always_wrapper_parity_*`).
    /// AerorsyncServe survives as a mock-test flavor that keeps the legacy
    /// RSNP-style summary tail for drivers exercised against
    /// `aerorsync_serve` under `#[cfg(test)]` or the
    /// `#[cfg(all(test, feature = "aerorsync"))]` live lane. Do not wire
    /// it into any product-facing code path.
    pub(super) remote_command_flavor: RemoteCommandFlavor,

    /// Fix A: optional GUI progress sink. When set (only on the interactive
    /// command path), the driver reports wire bytes during the network phase
    /// via [`report_wire_progress`](Self::report_wire_progress). `None` for
    /// AeroSync and the CLI, so their hot path stays a single `is_none()`
    /// check per chunk. See `docs/dev/roadmap/APPENDIX-AERORSYNC-DELTA-REDESIGN`.
    progress_sink: Option<crate::aerorsync::progress::ProgressSink>,
    /// Paces `report_wire_progress`: when the sink is next due.
    progress_throttle: crate::aerorsync::progress::ProgressThrottle,
}

impl<T: RawRemoteShellTransport> AerorsyncDriver<T> {
    pub fn new(transport: T, cancel_handle: CancelHandle) -> Self {
        Self {
            transport,
            cancel_handle,
            preamble_profile: PreambleProfile::default(),
            protocol_version: 0,
            compat_flags: 0,
            peer_negotiates_strings: None,
            legacy_peer_rejected_z: false,
            peer_protocol_refused: false,
            session_opened: false,
            any_session_opened: false,
            peer_greeted: false,
            confirm_install: false,
            confirmations: Vec::new(),
            uploads_link: false,
            clean_goodbye: false,
            upload_proof: None,
            upload_remark: None,
            preamble_compression: PreambleCompression::Negotiated,
            argv_new_compress: false,
            checksum_seed: 0,
            negotiated_checksum_algos: String::new(),
            negotiated_compression_algos: String::new(),
            negotiated_xattrs: false,
            negotiated_acls: false,
            session_used: false,
            effective_metadata: EffectiveMetadataFlags::product(false, false),
            file_list_checksum_enabled: true,
            phase: AerorsyncSessionPhase::PreConnect,
            committed: false,
            stream: None,
            mux_reader: MuxStreamReader::new(),
            outbound_ndx_state: NdxState::default(),
            inbound_ndx_state: NdxState::default(),
            file_list: Vec::new(),
            received_sum_head: None,
            received_signatures: Vec::new(),
            sent_sum_head: None,
            sent_signatures: Vec::new(),
            last_iflags: 0,
            last_received_ndx: -1,
            sig_residual_after_header: Vec::new(),
            upload_noop_transfer: false,
            sender_phase_markers_seen: 0,
            reconstructed: None,
            received_file_checksum: None,
            #[cfg(test)]
            emitted_delta_ops: Vec::new(),
            #[cfg(test)]
            emitted_delta_capture_bytes: 0,
            sent_data_bytes: 0,
            received_summary: None,
            session_stats: SessionStats::default(),
            session_role: None,
            received_raw_bytes: 0,
            summary_seed: Vec::new(),
            remote_command_flavor: RemoteCommandFlavor::WrapperParity,
            progress_sink: None,
            progress_throttle: Default::default(),
        }
    }

    /// Override the preamble capability advertisement. Production wires
    /// this from [`PreambleProfile::for_host`] so a future endpoint
    /// running a non-stock `rsync --server` wrapper can advertise a
    /// reduced, accepted algo list. The default keeps the byte-pinned
    /// stock advertisement, so callers that do not opt in are unchanged.
    pub fn with_preamble_profile(mut self, profile: PreambleProfile) -> Self {
        self.preamble_profile = profile;
        self
    }

    /// Fix A: attach an optional GUI progress sink. Only the interactive
    /// command path opts in; AeroSync and the CLI never call this, so their
    /// transfers keep `progress_sink = None` and pay no per-chunk cost.
    pub fn with_progress_sink(
        mut self,
        sink: Option<crate::aerorsync::progress::ProgressSink>,
    ) -> Self {
        self.progress_sink = sink;
        self
    }

    /// Report `transferred` wire bytes (out of `total`, a hint) to the GUI
    /// progress sink when [`ProgressThrottle`](crate::aerorsync::progress::ProgressThrottle)
    /// says it is due. A no-op when no sink is attached (AeroSync / CLI): a
    /// single `is_none()` branch, no time syscall, nothing allocated in the
    /// hot loop.
    fn report_wire_progress(&mut self, transferred: u64, total: u64) {
        let Some(sink) = self.progress_sink.as_mut() else {
            return;
        };
        if self
            .progress_throttle
            .admit(std::time::Instant::now(), transferred, total)
        {
            sink(transferred, total);
        }
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel_handle.clone()
    }

    pub fn phase(&self) -> AerorsyncSessionPhase {
        self.phase
    }
    /// Test-only view of the configured preamble profile so the
    /// builder wiring can be regression-pinned without a live wire.
    #[cfg(test)]
    pub(crate) fn preamble_profile_for_test(&self) -> &PreambleProfile {
        &self.preamble_profile
    }
    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }
    pub fn compat_flags(&self) -> i32 {
        self.compat_flags
    }
    pub fn checksum_seed(&self) -> u32 {
        self.checksum_seed
    }

    /// Block-strong algorithm for
    /// confirming rolling hits against wire signatures. Must match how
    /// the peer (or we, on the download emit path) filled
    /// `SumBlock.strong`. xxh128, xxh3, xxh64, md5, md4, and sha1 are
    /// recomputed in-tree. Named unsupported winners are rejected at
    /// preamble time; `Unknown` remains only as a defensive arm.
    pub(crate) fn block_strong_algo(&self) -> BlockStrongAlgo {
        match self.effective_checksum_algo() {
            Some(XXH128_ALGO_NAME) => BlockStrongAlgo::Xxh128 {
                seed: self.checksum_seed as u64,
            },
            Some(XXH3_ALGO_NAME) => BlockStrongAlgo::Xxh3_64 {
                seed: self.checksum_seed as u64,
            },
            Some(XXH64_ALGO_NAME) => BlockStrongAlgo::Xxh64 {
                seed: self.checksum_seed as u64,
            },
            // CLAUDE-AV-B3-17: rsync get_checksum2 CSUM_MD5 seed order.
            Some(MD5_ALGO_NAME) => BlockStrongAlgo::Md5 {
                seed: self.checksum_seed,
                proper_seed_order: self.compat_flags & CF_CHKSUM_SEED_FIX != 0,
            },
            // Y-RSC.3: builtin CSUM_MD4 appends the seed to the data;
            // CF_CHKSUM_SEED_FIX never enters that branch.
            Some(MD4_ALGO_NAME) => BlockStrongAlgo::Md4 {
                seed: self.checksum_seed,
            },
            // Y-RSC.3: sha1 exists only through rsync's OpenSSL EVP
            // path, which hashes the seed before the data.
            Some(SHA1_ALGO_NAME) => BlockStrongAlgo::Sha1 {
                seed: self.checksum_seed,
            },
            _ => BlockStrongAlgo::Unknown,
        }
    }

    pub(super) fn file_checksum_kind(&self) -> Result<FileChecksumKind, AerorsyncError> {
        self.resolved_file_checksum_kind()
    }

    /// The checksum codec of this session, from [`Self::effective_checksum_algo`].
    ///
    /// A named winner must be one of the six implemented algorithms. No
    /// winner fails closed, pre-commit, as `NegotiationFailed`: a
    /// negotiating peer whose list is empty or shares nothing with ours,
    /// or a peer that negotiates nothing while our advertisement excludes
    /// its fixed MD5. Before 2026-09-25 an empty list from a negotiating
    /// peer was read as xxh128 here while the trailer guard, reading the
    /// same state as "no algorithm", skipped verification.
    fn resolved_file_checksum_kind(&self) -> Result<FileChecksumKind, AerorsyncError> {
        match self.effective_checksum_algo() {
            Some(name) => FileChecksumKind::try_from_negotiated_name(name),
            None => Err(AerorsyncError::new(
                AerorsyncErrorKind::NegotiationFailed,
                match self.peer_negotiates_strings {
                    Some(false) => format!(
                        "rsync peer negotiates no algorithms, so its checksum is MD5, which our \
                         advertisement {:?} excludes; falling back",
                        self.preamble_profile.checksum_algos
                    ),
                    _ => format!(
                        "checksum negotiation found no common algorithm (client {:?} vs server \
                         {:?}); falling back",
                        self.preamble_profile.checksum_algos, self.negotiated_checksum_algos
                    ),
                },
            )),
        }
    }
    pub fn negotiated_checksum_algos(&self) -> &str {
        &self.negotiated_checksum_algos
    }
    /// The checksum algorithm in force for this session, whether it was
    /// negotiated or not. A peer that negotiates nothing (rsync 3.0.x /
    /// 3.1.x) uses the protocol default, MD5 for protocol 30 and later
    /// (`checksum.c`), for the block sums, the whole-file trailer and the
    /// `--checksum` file list alike. Every consumer of "which checksum"
    /// reads this, never [`Self::negotiated_checksum_algo`] directly:
    /// before 2026-09-24 they did, and against such a peer the answer
    /// was `None`, which the download guard took as "no trailer to
    /// verify" and the block matcher as an unknown algorithm.
    ///
    /// `None` means no algorithm, and the session must not go on: a
    /// negotiating peer with an empty or disjoint list, or a peer that
    /// negotiates nothing while our advertisement (for instance an
    /// `AEROFTP_RSYNC_CSUM_ALGOS` override) excludes MD5, which is what
    /// stock rsync refuses as well. Only a driver whose preamble never ran
    /// (unit tests that drive a phase directly) keeps the historical
    /// xxh128 default.
    pub fn effective_checksum_algo(&self) -> Option<&str> {
        match self.peer_negotiates_strings {
            Some(false) => self
                .preamble_profile
                .checksum_algos
                .split_whitespace()
                .any(|ours| ours == MD5_ALGO_NAME)
                .then_some(MD5_ALGO_NAME),
            Some(true) => self.negotiated_checksum_algo(),
            None => self.negotiated_checksum_algo().or_else(|| {
                self.negotiated_checksum_algos
                    .split_whitespace()
                    .next()
                    .is_none()
                    .then_some(XXH128_ALGO_NAME)
            }),
        }
    }
    /// CLAUDE-AV-B3-12: the single checksum algorithm the two peers
    /// actually agreed on, or `None` when the lists intersect nowhere
    /// (or the peer advertised none, e.g. a server that skipped the
    /// negotiated strings entirely).
    ///
    /// [`Self::negotiated_checksum_algos`] is a misnomer worth knowing
    /// about: it holds the peer's RAW advertised list, not a winner, so
    /// "contains xxh128" is NOT the same question as "xxh128 won".
    ///
    /// Mirrors rsync 3.2.7 `compat.c::parse_negotiate_str`: `nno->saw[]`
    /// carries each name's 1-based priority taken from OUR OWN list, the
    /// scan walks the PEER's tokens, and the winner is the candidate with
    /// the best (lowest) `saw` value. That reduces exactly to the first
    /// name in our priority-ordered advertisement that the peer also
    /// advertised. Deriving it here (rather than assuming our profile's
    /// head) keeps the answer honest when `with_env_overrides` reorders
    /// or trims what we advertise.
    pub fn negotiated_checksum_algo(&self) -> Option<&str> {
        self.preamble_profile
            .checksum_algos
            .split_whitespace()
            .find(|ours| {
                self.negotiated_checksum_algos
                    .split_whitespace()
                    .any(|theirs| theirs == *ours)
            })
    }
    /// CLAUDE-AV-B3-18: byte width of both the `--checksum` file-list
    /// digest and the whole-file delta trailer for the negotiated winner.
    ///
    /// Width follows the resolved [`FileChecksumKind`]. Named unsupported
    /// winners, a disjoint advertisement and an empty one error instead of
    /// inventing a width that the digest implementation cannot keep. Only a
    /// driver whose preamble never ran keeps the historical 16-byte xxh128.
    pub(crate) fn negotiated_file_checksum_len(&self) -> Result<usize, AerorsyncError> {
        Ok(self.resolved_file_checksum_kind()?.wire_len())
    }
    pub fn negotiated_compression_algos(&self) -> &str {
        &self.negotiated_compression_algos
    }
    pub fn committed(&self) -> bool {
        self.committed
    }

    /// Whether the remote command was started at least once.
    // Only the link path asks, and that is Unix.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn any_session_opened(&self) -> bool {
        self.any_session_opened
    }
    pub fn file_list(&self) -> &[FileListEntry] {
        &self.file_list
    }
    pub fn downloaded_entry(&self) -> Option<&FileListEntry> {
        if self.session_role == Some(SessionRole::Receiver) {
            self.file_list.first()
        } else {
            None
        }
    }
    pub fn data_bytes_consumed(&self) -> u64 {
        self.mux_reader.data_bytes_consumed()
    }
    pub fn received_sum_head(&self) -> Option<&SumHead> {
        self.received_sum_head.as_ref()
    }
    pub fn received_signatures(&self) -> &[SumBlock] {
        &self.received_signatures
    }
    pub fn sent_sum_head(&self) -> Option<&SumHead> {
        self.sent_sum_head.as_ref()
    }
    pub fn sent_signatures(&self) -> &[SumBlock] {
        &self.sent_signatures
    }
    pub fn last_iflags(&self) -> u16 {
        self.last_iflags
    }
    pub fn reconstructed(&self) -> Option<&[u8]> {
        self.reconstructed.as_deref()
    }
    pub fn received_file_checksum(&self) -> Option<&[u8]> {
        self.received_file_checksum.as_deref()
    }
    #[cfg(test)]
    pub fn emitted_delta_ops(&self) -> &[DeltaOp] {
        &self.emitted_delta_ops
    }
    pub fn sent_data_bytes(&self) -> u64 {
        self.sent_data_bytes
    }
    /// S8j mirror of `sent_data_bytes` for the inbound direction -
    /// cumulative MSG_DATA payload bytes the driver has read from the
    /// remote. Used by `emit_summary_phase` to populate `total_read` in
    /// upload finishes.
    pub fn received_raw_bytes(&self) -> u64 {
        self.received_raw_bytes
    }
    /// S8j role indicator: `Some(Sender)` if the driver is running an
    /// upload, `Some(Receiver)` for a download, `None` if neither
    /// `drive_*_inner` has been entered yet. Used by `finish_session`
    /// to pick the right dispatch.
    pub fn session_role(&self) -> Option<SessionRole> {
        self.session_role
    }
    pub fn received_summary(&self) -> Option<&SummaryFrame> {
        self.received_summary.as_ref()
    }
    pub fn session_stats(&self) -> &SessionStats {
        &self.session_stats
    }

    // --- public drive entry points ---------------------------------------

    pub async fn drive_upload(
        &mut self,
        command_spec: RemoteCommandSpec,
        source_entry: FileListEntry,
        source_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        match self
            .drive_upload_inner(command_spec, source_entry, source_data, adapter, bridge)
            .await
        {
            Ok(()) => {
                // A2.3 stub frontier: reach post-delta and stop. A2.4's
                // `finish_session` (callable separately) drains the
                // SummaryFrame + shuts the stream down.
                self.phase = AerorsyncSessionPhase::Stub;
                Err(AerorsyncError::unsupported_version(
                    "native summary/done phase not yet wired: call finish_session() explicitly",
                ))
            }
            Err(e) => Err(self.failed(e).await),
        }
    }

    pub async fn drive_download(
        &mut self,
        command_spec: RemoteCommandSpec,
        destination_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        match self
            .drive_download_inner(command_spec, destination_data, adapter, bridge)
            .await
        {
            Ok(()) => {
                self.phase = AerorsyncSessionPhase::Stub;
                Err(AerorsyncError::unsupported_version(
                    "native summary/done phase not yet wired: call finish_session() explicitly",
                ))
            }
            Err(e) => Err(self.failed(e).await),
        }
    }

    // --- A4 entry points (stub-frontier elided) --------------------------
    //
    // `drive_upload_through_delta` / `drive_download_through_delta` are the
    // direct siblings of `drive_upload` / `drive_download`, differing only in
    // happy-path return shape: they return `Ok(())` when the inner drive loop
    // completes (so the caller can call `finish_session` explicitly), instead
    // of the `UnsupportedVersion` sentinel the legacy entry points emit.
    //
    // The A4 adapter (`AerorsyncDeltaTransport`) uses these siblings so it
    // does not have to string-match the sentinel detail. Error propagation is
    // identical to the legacy path: any `AerorsyncError` flows through
    // unchanged, `phase = Failed` is set, and the caller is expected to pipe
    // the error into `fallback_policy::classify_fallback`.
    //
    // The legacy `drive_upload` / `drive_download` entry points stay in place
    // because the A2.x test suite pins the sentinel behaviour: removing the
    // sentinel would regress that pin.

    pub async fn drive_upload_through_delta(
        &mut self,
        command_spec: RemoteCommandSpec,
        source_entry: FileListEntry,
        source_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        match self
            .drive_upload_inner(command_spec, source_entry, source_data, adapter, bridge)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => Err(self.failed(e).await),
        }
    }

    /// P3-T01 W1.2: streaming-source sibling of
    /// [`drive_upload_through_delta`]. Identical session-level flow up
    /// to the delta phase; the difference is that the source bytes
    /// arrive as an `AsyncRead` instead of a fully-buffered `&[u8]`,
    /// and the delta plan is produced incrementally via
    /// [`RollingDeltaPlanProducer`] instead of a bulk
    /// `compute_delta` call. Wire output is **byte-identical** with
    /// the bulk path for the same source bytes: pinned by
    /// `streaming_send_matches_bulk_send_*` tests below.
    ///
    /// `source_len` is the declared length of `source_reader` (typically
    /// `metadata.len()` of the file). It is used to populate
    /// `FileListEntry::size` upstream and is sanity-checked here against
    /// the actual byte count drained from the reader; a mismatch aborts
    /// the upload with `InvalidFrame` (the file changed mid-flight).
    pub async fn drive_upload_through_delta_streaming<R>(
        &mut self,
        command_spec: RemoteCommandSpec,
        source_entry: FileListEntry,
        source_reader: R,
        source_len: u64,
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError>
    where
        R: AsyncRead + AsyncSeek + Unpin + Send,
    {
        match self
            .drive_upload_inner_streaming(
                command_spec,
                source_entry,
                source_reader,
                source_len,
                adapter,
                bridge,
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => Err(self.failed(e).await),
        }
    }

    /// Y-RSC.4: upload a single **symlink** entry against stock
    /// `rsync --server`.
    ///
    /// rsync transports a symlink entirely inside the file-list entry
    /// (`S_IFLNK` mode + target string, `flist.c::send_file_entry`);
    /// there is no signature, delta, or data phase for it. The remote
    /// generator creates the link straight from the flist
    /// (`generator.c::recv_generator`, `S_ISLNK` branch) and never
    /// requests a transfer, so after the flist the session goes directly
    /// to the phase-marker bookkeeping: the same shape as the no-op
    /// upload paths already pinned by the skip-notice tests.
    ///
    /// The caller must still invoke [`finish_session`] afterwards,
    /// exactly like the regular upload entry points.
    ///
    /// Errors:
    /// - `IllegalStateTransition` when `source_entry` is not a symlink
    ///   entry (`S_ISLNK(mode)` false or no target): the regular
    ///   `drive_upload_through_delta*` entry points own those.
    /// - `InvalidFrame` when the peer requests a delta transfer for the
    ///   symlink (`ITEM_TRANSFER` set): stock rsync never does; a peer
    ///   that does would next expect a token stream this driver has no
    ///   bytes for, so the session fails closed instead of deadlocking.
    ///
    /// [`finish_session`]: Self::finish_session
    pub async fn drive_upload_symlink(
        &mut self,
        command_spec: RemoteCommandSpec,
        source_entry: FileListEntry,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        match self
            .drive_upload_symlink_inner(command_spec, source_entry, bridge)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => Err(self.failed(e).await),
        }
    }

    async fn drive_upload_symlink_inner(
        &mut self,
        command_spec: RemoteCommandSpec,
        mut source_entry: FileListEntry,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        if !is_symlink_mode(source_entry.mode) || source_entry.symlink_target.is_none() {
            return Err(AerorsyncError::illegal_transition(
                "drive_upload_symlink requires an S_IFLNK entry with a symlink target; \
                 use drive_upload_through_delta* for regular files",
            ));
        }
        Self::reject_outgoing_xattr_reference(command_spec.preserve_xattrs, &source_entry)?;
        self.session_role = Some(SessionRole::Sender);
        self.remote_command_flavor = command_spec.flavor;
        self.uploads_link = true;
        self.open_and_negotiate(&command_spec).await?;
        // No flist checksum for symlinks (proto >= 28, `flist.c` sends it
        // only for S_ISREG entries); the codec skips the field for
        // S_IFLNK modes, this just keeps the entry state truthful.
        source_entry.checksum = Vec::new();
        self.send_file_list_single_file(&source_entry).await?;
        self.receive_signature_phase_single_file(bridge).await?;
        if !self.upload_noop_transfer {
            return Err(AerorsyncError::invalid_frame(
                "peer requested a delta transfer (ITEM_TRANSFER) for a symlink entry; \
                 rsync transports symlinks in the file list only",
            ));
        }
        Ok(())
    }

    pub async fn drive_download_through_delta(
        &mut self,
        command_spec: RemoteCommandSpec,
        destination_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        match self
            .drive_download_inner(command_spec, destination_data, adapter, bridge)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => Err(self.failed(e).await),
        }
    }

    /// P3-T01 W2.4/W2.5 + Y-RSC.5: streaming-sink sibling of
    /// [`drive_download_through_delta`].
    ///
    /// Both the signature phase and the reconstruction phase stream from
    /// `baseline` (`BaselineSource::read_block`): there is no bulk
    /// `destination_data: &[u8]` argument anymore, so no phase holds the
    /// baseline or the reconstructed file (Y-RSC.5 closes the
    /// signature-phase bulk-read left open by W2.5). The receive loop
    /// adds a bounded amount of memory whatever the file size; the
    /// signature table of the signature phase is O(blocks), a few dozen
    /// bytes per block.
    ///
    /// The reconstructed bytes do not materialise as a `Vec<u8>`: they
    /// flow into the caller-supplied `writer` (typically a
    /// `StreamingAtomicWriter`, W2.3) which retains full ownership across
    /// the call so the caller can `finalize` it (commit the temp file
    /// via rename) once the driver returns.
    ///
    /// `baseline` is the random-access source for both
    /// `send_signature_phase_from_baseline` (rolling + wire strong) and
    /// `apply_delta_streaming` (`EngineDeltaOp::CopyBlock(idx)`).
    ///
    /// `writer` is borrowed by `&mut` for the duration of the call -
    /// the caller retains ownership and is responsible for
    /// finalisation (flush + sync_all + rename) on success and for
    /// best-effort cleanup on error.
    pub async fn drive_download_through_delta_streaming(
        &mut self,
        command_spec: RemoteCommandSpec,
        baseline: &mut dyn BaselineSource,
        writer: &mut (dyn AsyncWrite + Send + Unpin),
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        match self
            .drive_download_inner_streaming(command_spec, baseline, writer, adapter, bridge)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => Err(self.failed(e).await),
        }
    }

    async fn drive_upload_inner(
        &mut self,
        command_spec: RemoteCommandSpec,
        mut source_entry: FileListEntry,
        source_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.reject_symlink_entry_on_regular_upload(&source_entry)?;
        Self::reject_outgoing_xattr_reference(command_spec.preserve_xattrs, &source_entry)?;
        crate::aerorsync::acl_fs::validate_outgoing_acls(command_spec.preserve_acls, &source_entry)
            .map_err(|err| match err {
                crate::aerorsync::acl_fs::AclFsError::Unsupported => {
                    AerorsyncError::new(AerorsyncErrorKind::NegotiationFailed, err.to_string())
                }
                other => AerorsyncError::invalid_frame(other.to_string()),
            })?;
        self.session_role = Some(SessionRole::Sender);
        self.remote_command_flavor = command_spec.flavor;
        self.open_and_negotiate(&command_spec).await?;
        source_entry.checksum = if self.file_list_checksum_enabled {
            self.file_checksum_kind()?.digest(source_data)
        } else {
            Vec::new()
        };
        self.send_file_list_single_file(&source_entry).await?;
        self.receive_signature_phase_single_file(bridge).await?;
        if !self.upload_noop_transfer {
            self.send_delta_phase_single_file(source_data, adapter)
                .await?;
        }
        Ok(())
    }

    /// P3-T01 W1.2: streaming-source twin of [`drive_upload_inner`].
    /// The pre-delta phases (preamble, file list, signature receive)
    /// are identical to the bulk path; only the final delta phase
    /// differs. See [`drive_upload_through_delta_streaming`] for the
    /// public wrapper and the parity invariant.
    async fn drive_upload_inner_streaming<R>(
        &mut self,
        command_spec: RemoteCommandSpec,
        mut source_entry: FileListEntry,
        mut source_reader: R,
        source_len: u64,
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError>
    where
        R: AsyncRead + AsyncSeek + Unpin + Send,
    {
        self.reject_symlink_entry_on_regular_upload(&source_entry)?;
        Self::reject_outgoing_xattr_reference(command_spec.preserve_xattrs, &source_entry)?;
        crate::aerorsync::acl_fs::validate_outgoing_acls(command_spec.preserve_acls, &source_entry)
            .map_err(|err| match err {
                crate::aerorsync::acl_fs::AclFsError::Unsupported => {
                    AerorsyncError::new(AerorsyncErrorKind::NegotiationFailed, err.to_string())
                }
                other => AerorsyncError::invalid_frame(other.to_string()),
            })?;
        self.session_role = Some(SessionRole::Sender);
        self.remote_command_flavor = command_spec.flavor;
        self.open_and_negotiate(&command_spec).await?;
        if self.file_list_checksum_enabled {
            let checksum_kind = self.file_checksum_kind()?;
            let mut checksum_hasher = checksum_kind.streaming_hasher();
            let mut checksum_buf = vec![0u8; STREAMING_READ_CHUNK_BYTES];
            loop {
                let n = source_reader.read(&mut checksum_buf).await.map_err(|e| {
                    AerorsyncError::transport(format!(
                        "drive_upload_inner_streaming: checksum read failed: {e}"
                    ))
                })?;
                if n == 0 {
                    break;
                }
                checksum_hasher.update(&checksum_buf[..n]);
            }
            source_entry.checksum = checksum_hasher.finish();
            source_reader.seek(SeekFrom::Start(0)).await.map_err(|e| {
                AerorsyncError::transport(format!(
                    "drive_upload_inner_streaming: source rewind failed: {e}"
                ))
            })?;
        } else {
            source_entry.checksum.clear();
        }
        self.send_file_list_single_file(&source_entry).await?;
        self.receive_signature_phase_single_file(bridge).await?;
        if !self.upload_noop_transfer {
            self.send_delta_phase_streaming(source_reader, source_len, adapter)
                .await?;
        }
        Ok(())
    }

    /// Y-RSC.4 guard: the regular upload entry points must not carry a
    /// symlink entry. rsync transports symlinks flist-only (no
    /// signature / delta / data phases), so pushing one through the
    /// delta pipeline would wait forever on a signature header the
    /// generator never sends. Fails closed with a typed error that
    /// points the caller at [`drive_upload_symlink`].
    ///
    /// [`drive_upload_symlink`]: Self::drive_upload_symlink
    fn reject_symlink_entry_on_regular_upload(
        &self,
        source_entry: &FileListEntry,
    ) -> Result<(), AerorsyncError> {
        if is_symlink_mode(source_entry.mode) {
            return Err(AerorsyncError::illegal_transition(
                "regular upload entry points cannot carry an S_IFLNK entry; \
                 use drive_upload_symlink (symlinks have no delta phase)",
            ));
        }
        Ok(())
    }

    /// A single-file upload sends one entry, so an xattr set reference
    /// (`XattrWireEntry::Reference`) has no earlier set in the session to
    /// point at: a receiver resolving it by the same-session index rule
    /// would fail after the list crossed the wire. Refused before the
    /// stream opens, as an unresolved ACL reference is.
    fn reject_outgoing_xattr_reference(
        preserve_xattrs: bool,
        source_entry: &FileListEntry,
    ) -> Result<(), AerorsyncError> {
        if let (true, Some(XattrWireEntry::Reference(index))) =
            (preserve_xattrs, source_entry.xattrs.as_ref())
        {
            return Err(AerorsyncError::invalid_frame(format!(
                "a single-file upload cannot send xattr set reference {index}: \
                 no earlier entry in the session defines it; pass the set as a literal"
            )));
        }
        Ok(())
    }

    async fn drive_download_inner(
        &mut self,
        command_spec: RemoteCommandSpec,
        destination_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.session_role = Some(SessionRole::Receiver);
        self.remote_command_flavor = command_spec.flavor;
        self.open_and_negotiate(&command_spec).await?;
        self.send_download_receiver_phase_prefix().await?;
        self.receive_file_list_single_file(bridge).await?;
        if self.received_entry_is_symlink() {
            return self.complete_download_symlink_flist_only().await;
        }
        self.send_signature_phase_single_file(destination_data, adapter)
            .await?;
        self.receive_delta_phase_single_file(destination_data, adapter, bridge)
            .await?;
        Ok(())
    }

    /// P3-T01 W2.4 + Y-RSC.5: streaming-sink twin of
    /// [`drive_download_inner`]. Signature send and delta receive both
    /// stream from `baseline` (no bulk `destination_data` slice).
    async fn drive_download_inner_streaming(
        &mut self,
        command_spec: RemoteCommandSpec,
        baseline: &mut dyn BaselineSource,
        writer: &mut (dyn AsyncWrite + Send + Unpin),
        adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.session_role = Some(SessionRole::Receiver);
        self.remote_command_flavor = command_spec.flavor;
        self.open_and_negotiate(&command_spec).await?;
        self.send_download_receiver_phase_prefix().await?;
        self.receive_file_list_single_file(bridge).await?;
        if self.received_entry_is_symlink() {
            return self.complete_download_symlink_flist_only().await;
        }
        self.send_signature_phase_from_baseline(baseline, adapter)
            .await?;
        self.receive_delta_phase_streaming(baseline, writer, adapter, bridge)
            .await?;
        Ok(())
    }

    // --- private helpers -------------------------------------------------

    pub(super) async fn open_raw_stream_internal(
        &mut self,
        command_spec: &RemoteCommandSpec,
    ) -> Result<(), AerorsyncError> {
        self.check_cancel("open_raw_stream")?;
        let request = command_spec.to_exec_request();
        validate_command_metadata_flags(command_spec, &request.args)?;
        if command_spec.preserve_acls {
            crate::aerorsync::acl_fs::ensure_linux_acl_support().map_err(|err| {
                AerorsyncError::new(AerorsyncErrorKind::NegotiationFailed, err.to_string())
            })?;
        }
        // The one place the spec is in hand and every production path goes
        // through. Capturing the choice here is what lets the codec and the
        // sender agree with the flags we actually sent the server.
        let effective = if command_spec.flavor == RemoteCommandFlavor::WrapperParity {
            metadata_flags_from_args(&request.args)
                .unwrap_or_else(|| command_spec.requested_metadata_flags())
        } else {
            command_spec.requested_metadata_flags()
        };
        self.effective_metadata = effective;
        self.negotiated_xattrs = effective.preserve_xattrs;
        self.negotiated_acls = effective.preserve_acls;
        self.file_list_checksum_enabled =
            if command_spec.flavor == RemoteCommandFlavor::WrapperParity {
                always_checksum_from_args(&request.args).unwrap_or(true)
            } else {
                // The test-only aerorsync_serve flavor preserves its legacy
                // checksum-bearing file-list contract.
                true
            };
        if command_spec.flavor == RemoteCommandFlavor::WrapperParity {
            self.preamble_compression = preamble_compression_from_args(&request.args);
            self.argv_new_compress = request.args.iter().any(|arg| arg == "--new-compress");
        } else {
            self.preamble_compression = PreambleCompression::Negotiated;
            self.argv_new_compress = false;
        }
        let stream = self.transport.open_raw_stream(request).await?;
        self.stream = Some(stream);
        self.phase = AerorsyncSessionPhase::RawStreamOpen;
        Ok(())
    }

    /// Open the server exec and run the preamble, reopening once with
    /// `--new-compress` when the peer turns out to predate rsync 3.2.
    ///
    /// A server that negotiates nothing (no `CF_VARINT_FLIST_FLAGS`, rsync
    /// 3.0.x and 3.1.x) reads `-z` as the legacy `zlib` codec, which this
    /// module cannot drive. When its compat flags arrive the client has
    /// sent four bytes, its protocol version, and nothing else: the session
    /// is closed and reopened with the `z` replaced by `--new-compress`
    /// (zlibx), exactly what a stock client sends when asked for it
    /// (`remote_command::ArgvCompression`). Nothing reached the destination,
    /// so the retry is pre-commit; a peer that refuses the second argv
    /// fails the session like any other negotiation failure.
    ///
    /// [`peer_dialect`] shapes the first attempt. An endpoint that refused
    /// the native path within the last thirty minutes is turned away before
    /// any exec. An endpoint known as legacy gets `--new-compress` at once;
    /// if that session opened and then failed for a reason another argv
    /// could change, the entry is dropped and the session retried with the
    /// original argv, which then gets no `--new-compress` reopen of its own.
    /// A session that never opened (connection, handshake, authentication,
    /// channel) is not retried: the argv never reached the server, and on
    /// the libssh2 leg every open authenticates again, so a retry would only
    /// double a refused login.
    ///
    /// An upload also asks the server to confirm the file it installs. A
    /// server that does not take that option ends before it greets: the
    /// session is then retried once without it, and the endpoint is not asked
    /// again for thirty minutes.
    pub(super) async fn open_and_negotiate(
        &mut self,
        command_spec: &RemoteCommandSpec,
    ) -> Result<(), AerorsyncError> {
        if self.session_used {
            return Err(AerorsyncError::illegal_transition(
                "this driver already ran its session: a transfer needs a new one",
            ));
        }
        let endpoint = self.transport.endpoint();
        if let Some((host, port, _)) = endpoint
            .as_ref()
            .filter(|endpoint| peer_dialect::is_refused(endpoint))
        {
            return Err(AerorsyncError::unsupported_version(format!(
                "rsync peer at {host}:{port} speaks a protocol older than \
                 {MIN_PEER_PROTOCOL} (seen within the last {} s); the native path \
                 needs rsync 3.1.0 or later",
                peer_dialect::REFUSAL_TTL.as_secs()
            )));
        }
        let unconfirmed = command_spec.clone().with_install_confirmation(false);
        if !command_spec.confirms_install()
            || endpoint
                .as_ref()
                .is_some_and(peer_dialect::refuses_confirmation)
        {
            return self.negotiate(&unconfirmed, endpoint).await;
        }
        match self.negotiate(command_spec, endpoint.clone()).await {
            Err(err) if self.options_may_be_refused(&err).await => {
                tracing::debug!(
                    "aerorsync: the server ended before its greeting ({err}); \
                     retrying without asking it to confirm files"
                );
                self.close_stream().await;
                self.negotiate(&unconfirmed, endpoint.clone()).await?;
                if let Some(endpoint) = endpoint {
                    peer_dialect::record_confirmation_refused(endpoint);
                }
                Ok(())
            }
            outcome => outcome,
        }
    }

    /// Whether the failure of a session can come from an option the server
    /// does not take: the command ran, and ended with an error before it
    /// greeted, which rsync does after it has read its options. No byte of
    /// the transfer may have left. This looks at what was sent and received,
    /// never at the words of the server.
    async fn options_may_be_refused(&mut self, err: &AerorsyncError) -> bool {
        // What a shell says of a program that is not there or cannot run.
        const NO_PROGRAM: [Option<u32>; 2] = [Some(126), Some(127)];
        if !self.session_opened
            || self.peer_greeted
            || self.sent_data_bytes != 0
            || self.committed
            || !failure_depends_on_argv(err)
        {
            return false;
        }
        let Some(stream) = self.stream.as_mut() else {
            return false;
        };
        let end = stream.wait_end(BROKEN_OFF_LIMIT).await;
        end.is_ok_and(|end| end.failed() && !NO_PROGRAM.contains(&end.status))
    }

    /// One attempt of [`Self::open_and_negotiate`] with this argv, which opens
    /// at most two sessions.
    async fn negotiate(
        &mut self,
        command_spec: &RemoteCommandSpec,
        endpoint: Option<peer_dialect::Endpoint>,
    ) -> Result<(), AerorsyncError> {
        let mut new_compress_failure = None;
        if command_spec.compression == ArgvCompression::Negotiated
            && endpoint.as_ref().is_some_and(peer_dialect::is_known_legacy)
        {
            let forced = command_spec
                .clone()
                .with_compression(ArgvCompression::NewCompress);
            if let Err(err) = self.open_session(&forced).await {
                return self.remember_dialect(endpoint, Err(err));
            }
            match self.exchange_preamble().await {
                Err(err) if failure_depends_on_argv(&err) => {
                    tracing::debug!(
                        "aerorsync: --new-compress to an endpoint known as pre-3.2 failed ({err}); \
                         retrying with the original argv"
                    );
                    if let Some(endpoint) = &endpoint {
                        peer_dialect::forget(endpoint);
                    }
                    self.close_stream().await;
                    new_compress_failure = Some(err);
                }
                outcome => return self.remember_dialect(endpoint, outcome),
            }
        }
        let outcome = match self.open_and_exchange(command_spec).await {
            Err(err) if self.legacy_peer_rejected_z => {
                self.legacy_peer_rejected_z = false;
                self.close_stream().await;
                match new_compress_failure {
                    // The peer wants `--new-compress` and this call already
                    // saw it fail: that failure is the one to report.
                    Some(first) => {
                        tracing::debug!(
                            "aerorsync: peer negotiates no algorithms and --new-compress \
                             already failed in this call; not reopening ({err})"
                        );
                        Err(first)
                    }
                    None => {
                        tracing::debug!(
                            "aerorsync: peer negotiates no algorithms (pre-3.2 rsync); \
                             reopening with --new-compress"
                        );
                        let retry = command_spec
                            .clone()
                            .with_compression(ArgvCompression::NewCompress);
                        self.open_and_exchange(&retry).await
                    }
                }
            }
            other => other,
        };
        self.remember_dialect(endpoint, outcome)
    }

    async fn open_and_exchange(
        &mut self,
        command_spec: &RemoteCommandSpec,
    ) -> Result<(), AerorsyncError> {
        self.open_session(command_spec).await?;
        self.exchange_preamble().await
    }

    /// Open the server exec. A failure here happened before the argv
    /// reached the server.
    async fn open_session(
        &mut self,
        command_spec: &RemoteCommandSpec,
    ) -> Result<(), AerorsyncError> {
        // Verdicts of an earlier session must not outlive it: a session that
        // fails before its preamble would otherwise report them as its own.
        self.legacy_peer_rejected_z = false;
        self.peer_protocol_refused = false;
        self.session_opened = false;
        self.peer_greeted = false;
        self.confirm_install = command_spec.confirms_install();
        self.open_raw_stream_internal(command_spec).await?;
        self.session_opened = true;
        self.any_session_opened = true;
        Ok(())
    }

    async fn exchange_preamble(&mut self) -> Result<(), AerorsyncError> {
        // B.2: rsync wire protocol uses SPACE-separated algo lists in
        // priority-descending order. Using commas causes stock rsync
        // 3.4.1 to parse the whole list as a single unknown algorithm
        // and close the stream. Values cribbed from the frozen capture
        // `capture/artifacts_real/frozen/upload/capture_in.bin` shape.
        let csum_algos = self.preamble_profile.checksum_algos.clone();
        let comp_algos = self.preamble_profile.compression_algos.clone();
        self.perform_preamble_exchange(31, &csum_algos, &comp_algos)
            .await?;
        // rsync has answered twice by now, so what the login shell wrote before
        // it has come too, even where stdout overtook it.
        if let Some(stream) = self.stream.as_mut() {
            stream.set_stderr_aside().await;
        }
        self.session_used = true;
        Ok(())
    }

    /// The session broke off with `error`. When the remote command ended by
    /// itself, its own status and words are the reason, and `error` is only
    /// how it was noticed.
    pub(super) async fn failed(&mut self, error: AerorsyncError) -> AerorsyncError {
        self.phase = AerorsyncSessionPhase::Failed;
        let limit = match error.kind {
            AerorsyncErrorKind::TransportFailure => BROKEN_OFF_LIMIT,
            // The server can be waiting for this side to go on.
            AerorsyncErrorKind::RemoteError => REPORTED_LIMIT,
            _ => return error,
        };
        let Some(stream) = self.stream.as_mut() else {
            return error;
        };
        match stream.wait_end(limit).await {
            Ok(outcome) if outcome.failed() => AerorsyncError::remote_command_failed(&outcome),
            Ok(outcome) if error.kind == AerorsyncErrorKind::RemoteError => {
                match outcome.stderr_text() {
                    text if text.is_empty() => error,
                    text => AerorsyncError {
                        detail: format!("{}: {text}", error.detail),
                        ..error
                    },
                }
            }
            Err(cancelled) if cancelled.kind == AerorsyncErrorKind::Cancelled => cancelled,
            _ => error,
        }
    }

    /// The protocol ran to its end: whether the remote command did too. rsync
    /// closes the protocol in good order also when it could not write the
    /// file, and only its exit status tells.
    pub(super) async fn check_remote_end(&mut self) -> Result<(), AerorsyncError> {
        let Some(stream) = self.stream.as_mut() else {
            return Ok(());
        };
        let outcome = stream.wait_end(EXIT_LIMIT).await?;
        if outcome.is_known() && !outcome.failed() {
            return Ok(());
        }
        Err(AerorsyncError::remote_command_failed(&outcome))
    }

    /// Whether the server confirmed the one file of this upload: one message,
    /// with the index of that file, after it was sent. Anything else that
    /// came is no confirmation. A link is sent with the file list.
    fn file_confirmed(&self) -> bool {
        let [(Some(index), sent)] = self.confirmations[..] else {
            return false;
        };
        self.confirm_install
            && self.session_role == Some(SessionRole::Sender)
            && i64::from(index) == i64::from(self.last_received_ndx)
            && (sent || self.uploads_link)
    }

    /// An upload whose protocol ran to its end: whether the file arrived. A
    /// confirmation is the proof and nothing is waited for; what the server
    /// said against it so far is a remark. Without one, the command has to
    /// end with status 0 and, where it was asked to confirm, without a word.
    async fn check_upload_end(&mut self) -> Result<(), AerorsyncError> {
        let confirmed = self.file_confirmed();
        let Some(stream) = self.stream.as_mut() else {
            return Ok(());
        };
        if confirmed {
            self.upload_proof = Some(UploadProof::Confirmed);
            let known = stream.wait_end(std::time::Duration::ZERO).await;
            // The end was not waited for: that none is known says nothing.
            self.upload_remark = known.ok().and_then(|end| match end.stderr_text() {
                _ if end.failed() => Some(end.describe()),
                text if text.is_empty() => None,
                text => Some(format!("the server wrote: {text}")),
            });
            return Ok(());
        }
        let outcome = stream.wait_end(EXIT_LIMIT).await?;
        let complaint =
            self.confirm_install && !(self.clean_goodbye && outcome.stderr_text().is_empty());
        if outcome.status != Some(0) || outcome.failed() || complaint {
            return Err(AerorsyncError::remote_command_failed(&outcome));
        }
        if self.confirm_install {
            tracing::warn!(
                confirmations = self.confirmations.len(),
                "aerorsync: the server took the option but did not confirm the file; \
                 it ended with status 0, so the upload counts as done"
            );
        }
        self.upload_proof = Some(UploadProof::ExitStatus);
        Ok(())
    }

    /// What the success of this upload rests on, and what went wrong around
    /// it all the same.
    pub(super) fn upload_result(&mut self) -> (Option<UploadProof>, Option<String>) {
        (self.upload_proof, self.upload_remark.take())
    }

    /// Close the stream of a session that failed, is about to be reopened, or
    /// has nothing left to say. The server may be waiting for data it will
    /// never get, and russh sends nothing for a channel that is only dropped.
    /// The outcome is already decided: a teardown that fails, or that takes
    /// longer than [`CLOSE_LIMIT`], changes nothing about it.
    pub(super) async fn close_stream(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = tokio::time::timeout(CLOSE_LIMIT, stream.shutdown()).await;
        }
    }

    /// Record in [`peer_dialect`] what the last preamble said about the
    /// endpoint, then hand the outcome back.
    fn remember_dialect(
        &self,
        endpoint: Option<peer_dialect::Endpoint>,
        outcome: Result<(), AerorsyncError>,
    ) -> Result<(), AerorsyncError> {
        if let Some(endpoint) = endpoint {
            if self.peer_protocol_refused {
                peer_dialect::record_refusal(endpoint);
            } else if let (Ok(()), Some(negotiates)) = (&outcome, self.peer_negotiates_strings) {
                peer_dialect::record_negotiation(endpoint, negotiates);
            }
        }
        outcome
    }

    /// Whether the peer of the last session ran the negotiated strings:
    /// `Some(false)` for rsync 3.0.x / 3.1.x, `None` before any preamble.
    /// `open_and_negotiate` keeps it per endpoint in [`peer_dialect`] so the
    /// next session opens with the right argv instead of paying the reopen.
    pub fn peer_negotiates_strings(&self) -> Option<bool> {
        self.peer_negotiates_strings
    }

    /// The preamble, in the order rsync `compat.c::setup_protocol` imposes.
    ///
    /// 1. The client's protocol version, alone.
    /// 2. The server's protocol version and compat flags.
    /// 3. Only if those carry `CF_VARINT_FLIST_FLAGS`: the client's
    ///    algorithm lists (the compression list only when the argv left the
    ///    choice open), then the server's.
    /// 4. The checksum seed.
    ///
    /// The server writes its lists before reading the client's, and the
    /// seed only after reading them, so step 3 cannot move after step 4.
    /// It cannot move before step 2 either: until 2026-09-24 the client
    /// wrote its lists together with its version, and rsync 3.1.3, which
    /// negotiates nothing, read them as multiplexed data and exited with
    /// code 12 before a single file byte moved. Against a negotiating peer
    /// the bytes on the wire are the same as before, only split in two
    /// writes around a read.
    pub(super) async fn perform_preamble_exchange(
        &mut self,
        protocol_version: u32,
        checksum_algos: &str,
        compression_algos: &str,
    ) -> Result<(), AerorsyncError> {
        self.write_preamble_bytes(&encode_protocol_version(protocol_version))
            .await?;

        let mut scratch = Vec::with_capacity(128);
        let hello = loop {
            self.check_cancel("perform_preamble_exchange recv")?;
            match decode_server_hello(&scratch) {
                Ok(hello) => break hello,
                Err(RealWireError::TruncatedBuffer { .. }) => {
                    self.read_preamble_chunk(&mut scratch).await?;
                    // Any other number is text, of a shell or of a forced
                    // command.
                    self.peer_greeted = decode_protocol_version(&scratch)
                        .is_ok_and(|(version, _)| version <= NEWEST_PEER_PROTOCOL);
                }
                Err(other) => {
                    wire_dump_server_response(&scratch, "preamble-hard-fail");
                    return Err(map_realwire_error(other, "server preamble"));
                }
            }
        };
        self.peer_negotiates_strings = Some(hello.negotiates_strings());
        if hello.protocol_version < MIN_PEER_PROTOCOL {
            self.peer_protocol_refused = true;
            wire_dump_server_response(&scratch, "unsupported-protocol");
            return Err(AerorsyncError::unsupported_version(format!(
                "rsync peer speaks protocol {}; the native path needs protocol {} \
                 (rsync 3.1.0 or later)",
                hello.protocol_version, MIN_PEER_PROTOCOL
            )));
        }

        if hello.negotiates_strings() {
            let compression = (self.preamble_compression == PreambleCompression::Negotiated)
                .then_some(compression_algos);
            let strings = encode_client_negotiated_strings(checksum_algos, compression);
            let mut dumped = encode_protocol_version(protocol_version).to_vec();
            dumped.extend_from_slice(&strings);
            wire_dump_client_preamble(
                protocol_version,
                checksum_algos,
                compression.unwrap_or(""),
                &dumped,
            );
            self.write_preamble_bytes(&strings).await?;
        } else {
            wire_dump_client_preamble(
                protocol_version,
                "",
                "",
                &encode_protocol_version(protocol_version),
            );
            if self.preamble_compression == PreambleCompression::Negotiated {
                // `-z` to a peer that negotiates nothing means legacy
                // zlib. Signal `open_and_negotiate`, which reopens with
                // `--new-compress`; the detail is for a direct caller.
                self.legacy_peer_rejected_z = true;
                return Err(AerorsyncError::new(
                    AerorsyncErrorKind::NegotiationFailed,
                    "rsync peer negotiates no algorithms, so -z would select legacy zlib, \
                     which the native path does not implement; reopen with --new-compress",
                ));
            }
        }

        // Any bytes read past the server preamble's `consumed` cursor are
        // fed into `mux_reader` so the file-list decode sees them.
        loop {
            self.check_cancel("perform_preamble_exchange recv")?;
            match decode_server_preamble_with(&scratch, self.preamble_compression) {
                Ok(preamble) => {
                    wire_dump_server_response(&scratch, "decoded-ok");
                    // Mirror `compat.c::setup_protocol` line 605:
                    //   if (protocol_version > remote_protocol)
                    //       protocol_version = remote_protocol;
                    // The negotiated protocol is MIN(client_max, server_max).
                    // The server's preamble advertises its max; both peers
                    // then speak min() on the wire. Using the server's raw
                    // value (e.g. proto 32 from rsync 3.4.x) while our
                    // encoders target proto 31 produced subtle format drift
                    // that manifested as receiver-side protocol errors and
                    // generator EOF on the error pipe.
                    self.protocol_version = preamble.protocol_version.min(protocol_version);
                    self.compat_flags = preamble.compat_flags;
                    self.checksum_seed = preamble.checksum_seed;
                    self.negotiated_checksum_algos = preamble.checksum_algos;
                    self.negotiated_compression_algos = preamble.compression_algos;
                    // Reject unsupported / disjoint checksum winners before
                    // any leftover bytes are treated as file-list material.
                    self.resolved_file_checksum_kind()?;
                    if let LiteralCompression::Unsupported(name) = self.literal_compression() {
                        return Err(AerorsyncError::new(
                            AerorsyncErrorKind::NegotiationFailed,
                            format!("negotiated compression {name:?} has no codec here"),
                        ));
                    }
                    if preamble.consumed < scratch.len() {
                        self.mux_reader.feed(&scratch[preamble.consumed..]);
                    }
                    break;
                }
                Err(RealWireError::TruncatedBuffer { .. }) => {
                    self.read_preamble_chunk(&mut scratch).await?;
                }
                Err(other) => {
                    // Diagnostics for the intermittent CI-only preamble
                    // desync (scratch observed starting past the 4-byte
                    // protocol-version prefix, decoding it as garbage e.g.
                    // 2015297409). Env-gated (AEROFTP_WIRE_DUMP_DIR), zero
                    // cost when unset, no behaviour change.
                    wire_dump_server_response(&scratch, "preamble-hard-fail");
                    return Err(map_realwire_error(other, "server preamble"));
                }
            }
        }
        self.phase = AerorsyncSessionPhase::ClientPreambleRecvd;
        Ok(())
    }

    async fn write_preamble_bytes(&mut self, bytes: &[u8]) -> Result<(), AerorsyncError> {
        self.check_cancel("perform_preamble_exchange send")?;
        let stream = self.stream.as_mut().ok_or_else(|| {
            AerorsyncError::transport("perform_preamble_exchange: stream not open (pre-write)")
        })?;
        stream.write_bytes(bytes).await
    }

    async fn read_preamble_chunk(&mut self, scratch: &mut Vec<u8>) -> Result<(), AerorsyncError> {
        let stream = self.stream.as_mut().ok_or_else(|| {
            AerorsyncError::transport("perform_preamble_exchange: stream not open")
        })?;
        let chunk = stream.read_bytes(RAW_READ_CHUNK).await?;
        if chunk.is_empty() {
            wire_dump_server_response(scratch, "remote-closed-before-server-preamble");
            return Err(AerorsyncError::transport(
                "perform_preamble_exchange: remote closed before server preamble",
            ));
        }
        scratch.extend_from_slice(&chunk);
        Ok(())
    }

    /// Compute `FileListDecodeOptions` from the driver's current
    /// negotiation state. CLAUDE-AV-B3-18: callers supply the checksum
    /// width because download receives must use the negotiated width while
    /// upload sends use the width of the checksum already computed in the
    /// source entry.
    pub(super) fn build_flist_options(&self, csum_len: usize) -> FileListDecodeOptions {
        FileListDecodeOptions {
            protocol: self.protocol_version,
            // Varint flags only when the peer set CF_VARINT_FLIST_FLAGS.
            // rsync 3.1.3 answers compat 0x3e without it and speaks the
            // classic one or two flag bytes; this used to be a fixed
            // `true`, which was the second half of the pre-3.2 failure.
            xfer_flags_as_varint: self.compat_flags & CF_VARINT_FLIST_FLAGS != 0,
            // Must follow the effective argv. Reading `-c` from the command
            // once at stream-open keeps the file-list codec aligned with
            // environment overrides as well as product/capture profiles.
            always_checksum: self.file_list_checksum_enabled,
            csum_len,
            preserve_uid: self.effective_metadata.preserve_owner,
            preserve_gid: self.effective_metadata.preserve_group,
            preserve_acls: self.effective_metadata.preserve_acls,
            preserve_xattrs: self.effective_metadata.preserve_xattrs,
            // `-D` is `--devices --specials`; the bundle carries no other
            // spelling of either.
            preserve_links: self.effective_metadata.preserve_links,
            preserve_devices: self.effective_metadata.preserve_devices,
            preserve_specials: self.effective_metadata.preserve_devices,
            safe_file_list: self.compat_flags & CF_SAFE_FLIST != 0,
            // The product writes UTF-8 names only: the codec refuses any
            // other path or symlink target at the field, on a received
            // entry (so a connection lost later in the entry cannot turn
            // that hard refusal into a truncation the fallback would retry)
            // and on an entry about to be sent, before a byte of it.
            require_utf8_names: true,
        }
    }

    async fn send_file_list_single_file(
        &mut self,
        entry: &FileListEntry,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::FileListSending;
        let opts = self.build_flist_options(entry.checksum.len());
        // B.2: coalesce entry + terminator + NDX_FLIST_EOF into a single
        // MSG_DATA frame. The frozen oracle's first MSG_DATA payload is
        // 67 bytes carrying exactly this layout (entry 47 B + xxh128
        // 16 B + terminator 2 B + NDX_FLIST_EOF marker 2 B). Split
        // frames break stock rsync's expectation that the whole flist
        // arrives before the sender starts waiting on the receiver.
        // The entry is the caller's: one that breaks a precondition of the
        // wire (a name at `MAXPATHLEN`, a hard-link follower, a SAME flag
        // the first entry cannot inherit, a field the session does not
        // carry) is refused here, as a typed error, before anything of the
        // list is written. This is the one send boundary of the regular,
        // streaming and symlink uploads.
        let mut payload = try_encode_file_list_entry(entry, &opts, &mut FileListCodecState::new())
            .map_err(|e| map_realwire_error(e, "file list entry"))?;
        payload.extend_from_slice(&encode_file_list_terminator(&opts));
        payload.extend_from_slice(&encode_ndx(NDX_FLIST_EOF, &mut self.outbound_ndx_state));
        self.write_data_frame(&payload).await?;
        // S8j: remember the entry on the sender side so
        // `emit_summary_phase` can populate `total_size`. Parity with the
        // receiver path, which already pushes decoded entries.
        self.file_list.push(entry.clone());
        self.phase = AerorsyncSessionPhase::FileListSent;
        Ok(())
    }

    async fn receive_file_list_single_file(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::FileListReceiving;
        // CLAUDE-AV-B3-18: the file-list checksum has no length prefix.
        // A stock xxh64/xxh3 peer sends 8 bytes; assuming 16 consumed the
        // list terminator as checksum and then waited forever for another
        // MSG_DATA frame.
        let opts = self.build_flist_options(self.negotiated_file_checksum_len()?);
        let mut flist_buf: Vec<u8> = Vec::new();
        let mut flist_state = FileListCodecState::new();
        let mut entry_seen = false;
        let mut waiting_for_more = false;
        loop {
            self.check_cancel("receive_file_list")?;
            // Try to decode as much of the file list as we can from the
            // currently buffered bytes. Only fall through to another
            // Data frame when we run out of material.
            if !flist_buf.is_empty() {
                match decode_file_list_entry(&flist_buf, &opts, &mut flist_state) {
                    Ok((FileListDecodeOutcome::Entry(entry), consumed)) => {
                        flist_buf.drain(..consumed);
                        // One file was asked for, and everything after the
                        // list (metadata, symlink target, commit) reads the
                        // first entry: a second one is refused before any of
                        // it, not left for `.first()` to ignore.
                        if entry_seen {
                            return Err(AerorsyncError::invalid_frame(
                                "a single-file download received more than one file-list entry",
                            ));
                        }
                        // Same principle as the non-UTF-8 refusal below:
                        // refuse before any commit, with the error the codec
                        // itself used to raise on this shape, so the verdict
                        // (hard error, no fallback) is unchanged. The codec
                        // has already advanced flist_state by the time it
                        // returns Ok, but this error closes the session,
                        // exactly like the non-UTF-8 one.
                        if let Some(XattrWireEntry::Reference(i)) = entry.xattrs.as_ref() {
                            return Err(map_realwire_error(
                                RealWireError::XattrAbbrevUnsupported {
                                    reference: *i as i64 + 1,
                                },
                                "file list entry",
                            ));
                        }
                        // A name that is not UTF-8 never gets here: the
                        // options ask the codec to refuse it at the field
                        // (`require_utf8_names`), before commit, as a hard
                        // error with no fallback.
                        self.file_list.push(entry);
                        entry_seen = true;
                        continue;
                    }
                    Ok((FileListDecodeOutcome::EndOfList { io_error }, consumed)) => {
                        flist_buf.drain(..consumed);
                        // A sender that could not read part of what it was
                        // asked for ends the list with a nonzero io_error
                        // (`flist.c::write_end_of_flist`: 1 general, 2
                        // vanished, 4 delete limit); stock rsync then exits
                        // 23. The list is not to be trusted, so the session
                        // stops here, pre-commit, as a remote error the
                        // fallback may retry. Checked before the empty-list
                        // case so a vanished file is not taken for a
                        // malformed frame.
                        if io_error != 0 {
                            return Err(AerorsyncError::new(
                                AerorsyncErrorKind::RemoteError,
                                format!(
                                    "rsync sender ended the file list with I/O error {io_error:#x}; \
                                     not trusting a list the peer marks incomplete"
                                ),
                            ));
                        }
                        if !entry_seen {
                            // What a sender answers for a path it cannot
                            // list; its own message is in the events.
                            return Err(AerorsyncError::new(
                                AerorsyncErrorKind::RemoteError,
                                "the remote rsync listed no file: the path is missing or \
                                 cannot be read",
                            ));
                        }
                        self.phase = AerorsyncSessionPhase::FileListReceived;
                        return Ok(());
                    }
                    // A partial FileListEntry can surface several
                    // "need-more-bytes" shapes from `decode_file_list_entry`:
                    // raw truncation, a declared name length that overshoots
                    // the current buffer, or a declared algo-list length that
                    // overshoots. All three are recoverable by pulling
                    // another MSG_DATA frame off the wire.
                    //
                    // X.2a / ACL B1: this list is a contract the xattr and
                    // ACL codecs are written against. A blob that straddles
                    // a frame boundary is `TruncatedBuffer` so it lands
                    // here; `InvalidXattrField` and `InvalidAclField` abort.
                    // An xattr back-reference no longer errors in the codec
                    // (it decodes as `XattrWireEntry::Reference`); the Entry
                    // arm above re-raises it as `XattrAbbrevUnsupported`,
                    // which also aborts here. Widening this arm to
                    // swallow those would turn a hostile blob into an
                    // unbounded frame-pull loop.
                    // Retrying is safe because decoding restarts from the
                    // front of `flist_buf` and a failed decode leaves
                    // `flist_state` untouched.
                    Err(RealWireError::TruncatedBuffer { .. })
                    | Err(RealWireError::InvalidNameLen { .. })
                    | Err(RealWireError::InvalidAlgoListLen { .. }) => {
                        // Need more bytes: poll another Data frame below.
                        waiting_for_more = true;
                    }
                    Err(other) => {
                        return Err(map_realwire_error(other, "file list entry"));
                    }
                }
            }
            if waiting_for_more && flist_buf.len() >= Self::FILE_LIST_BUFFER_MAX {
                return Err(AerorsyncError::invalid_frame(format!(
                    "file list exceeds the {} byte receive limit",
                    Self::FILE_LIST_BUFFER_MAX
                )));
            }
            let payload = self.next_data_frame(bridge).await?;
            flist_buf.extend_from_slice(&payload);
        }
    }

    /// A single-file list has only a small metadata envelope around its path,
    /// checksum and xattrs. The xattr policy allows at most 1 MiB of declared
    /// values; 2 MiB leaves ample framing/name headroom while preventing a peer
    /// from extending a recoverable-truncation retry forever with 16 MiB frames.
    const FILE_LIST_BUFFER_MAX: usize = 2 * 1024 * 1024;

    /// Max `MSG_DATA` payload that fits the rsync multiplexed 24-bit length
    /// field (16 MiB - 1). A single logical payload larger than this is split
    /// across consecutive frames by [`write_data_frame`].
    const MSG_DATA_MAX: usize = 0x00FF_FFFF;

    /// Wrap `payload` in a single `MSG_DATA` mux frame and write it to the raw
    /// stream. `payload` must be `<= MSG_DATA_MAX`; the guard is a defensive
    /// safety net since the only callers ([`write_data_frame`] and the
    /// progress-aware delta send) already chunk to that bound.
    ///
    /// Z.4.3.f6: the header (4 B) and payload were previously emitted as
    /// two separate `write_bytes` calls, which russh turns into two
    /// `SSH_MSG_CHANNEL_DATA` packets back-to-back. Against stock
    /// `rsync --server` over an OpenSSH-side ForceCommand wrapper this
    /// occasionally produced a deadlock: the server side observed the
    /// 4-byte header packet first, started decoding the mux frame, then
    /// blocked waiting for a payload chunk that arrived in a separate
    /// SSH read pass: the receiver replied with a partial sum_head and
    /// then hung waiting for follow-up bytes that never came on the same
    /// read boundary. Trace at
    /// `docs/dev/roadmap/APPENDIX-CHECKPOINTS/2026-05-21/win11-z43-f6-trace/trace_linux.log`
    /// shows the symptom (silence for >13 s, only keepalives, no further
    /// data) after a 12-byte server response that should have been
    /// ~6800 B of signature blocks.
    ///
    /// Coalescing header + payload into a single `write_bytes` call avoids
    /// that separate write. It does not fix where the transport cuts its
    /// packets: one also ends where the channel window does, which can still
    /// be right after the header.
    async fn write_one_data_frame(&mut self, payload: &[u8]) -> Result<(), AerorsyncError> {
        if payload.len() > Self::MSG_DATA_MAX {
            return Err(AerorsyncError::invalid_frame(format!(
                "MSG_DATA payload {} exceeds 24-bit length field",
                payload.len()
            )));
        }
        self.check_cancel("write_data_frame")?;
        let header = MuxHeader {
            tag: MuxTag::Data,
            length: payload.len() as u32,
        };
        let hdr_bytes = header.encode();
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| AerorsyncError::transport("write_data_frame: stream not open"))?;
        let mut frame = Vec::with_capacity(hdr_bytes.len() + payload.len());
        frame.extend_from_slice(&hdr_bytes);
        frame.extend_from_slice(payload);
        stream.write_bytes(&frame).await?;
        self.sent_data_bytes += payload.len() as u64;
        Ok(())
    }

    /// Write a logical `MSG_DATA` payload, splitting it across consecutive mux
    /// frames when it exceeds the 24-bit length field.
    ///
    /// The common case (`payload.len() <= MSG_DATA_MAX`, i.e. <= 16 MiB) sends
    /// exactly one frame, byte-identical to the pre-chunking driver. A larger
    /// logical payload (e.g. the full compressed delta of a multi-hundred-MB
    /// brand-new file) is split into `<= MSG_DATA_MAX` frames. This is
    /// wire-safe: `MuxStreamReader` pops one `Data` frame at a time and every
    /// driver receive loop concatenates consecutive `Data` payloads before
    /// decoding, so N frames reassemble into the original logical payload.
    /// Each frame keeps its header+payload coalesced (the russh single-packet
    /// invariant documented on [`write_one_data_frame`]).
    ///
    /// Before this, an oversized payload was rejected with `InvalidFrame`,
    /// which the fallback classifier treats as a hard rejection with no classic
    /// fallback, so a brand-new upload larger than ~16 MiB failed outright.
    /// Chunking removes that failure at its source; the `InvalidFrame` guard on
    /// [`write_one_data_frame`] remains as an unreachable safety net.
    pub(super) async fn write_data_frame(&mut self, payload: &[u8]) -> Result<(), AerorsyncError> {
        if payload.len() <= Self::MSG_DATA_MAX {
            return self.write_one_data_frame(payload).await;
        }
        for chunk in payload.chunks(Self::MSG_DATA_MAX) {
            self.write_one_data_frame(chunk).await?;
        }
        Ok(())
    }

    /// Size of each MSG_DATA frame of an upload slab when a GUI progress sink
    /// is attached. Writing a slab returns only once the SSH window takes it,
    /// so on a slow uplink one frame per slab meant one report per slab: 2 MiB,
    /// about 10 s at 200 KB/s. Stock rsync writes frames of at most 32 KiB, so
    /// smaller frames are ordinary on the wire; the cost is one 4-byte mux
    /// header per frame.
    const PROGRESS_CHUNK: usize = 256 * 1024;

    /// Write one upload slab's encoded `payload`, which carries the source
    /// bytes `source_from..source_to` of `source_len`.
    ///
    /// With no progress sink attached (AeroSync / CLI) this is exactly
    /// [`write_data_frame`](Self::write_data_frame), byte-identical to before.
    /// With a sink (the GUI command path) it writes `PROGRESS_CHUNK` frames and
    /// reports after each the share of the slab's source bytes that the
    /// written share of its payload stands for, ending exactly at
    /// `source_to`. Mux frame boundaries are transparent to the rsync stream.
    async fn write_slab_with_progress(
        &mut self,
        payload: &[u8],
        source_from: u64,
        source_to: u64,
        source_len: u64,
    ) -> Result<(), AerorsyncError> {
        if self.progress_sink.is_none() {
            return self.write_data_frame(payload).await;
        }
        let slab = u128::from(source_to.saturating_sub(source_from));
        let total = (payload.len() as u128).max(1);
        let mut written = 0u128;
        for chunk in payload.chunks(Self::PROGRESS_CHUNK) {
            self.write_one_data_frame(chunk).await?;
            written += chunk.len() as u128;
            // u128: a slab times the bytes written can exceed u64.
            let share = (slab * written / total) as u64;
            self.report_wire_progress(source_from + share, source_len);
        }
        Ok(())
    }

    /// Frame pump shared by every read path: drive the `MuxStreamReader`
    /// until one frame from the sender's stream pops out, either a
    /// `MSG_DATA` payload or a `MSG_NO_SEND` notice. Non-terminal OOB
    /// frames are routed to `bridge`; the first terminal OOB bails with a
    /// typed error (and is also forwarded to the bridge so it can capture
    /// `first_terminal()` for post-mortem). Never refuses on `MSG_NO_SEND`:
    /// the single-file wrapper below turns it into the refusal, the tree
    /// walk turns it into a per-entry skip.
    pub(super) async fn next_tree_data_frame(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<TreeFrame, AerorsyncError> {
        loop {
            // Poll-first policy: a full frame may already be buffered
            // from a previous chunk. Without this we would deadlock when
            // the server's response arrived in a single read.
            if let Some(res) = self.mux_reader.poll_frame() {
                let poll = res.map_err(|e| map_realwire_error(e, "mux frame"))?;
                match poll {
                    MuxPoll::Data(bytes) => {
                        // S8j: mirror of `sent_data_bytes`, used by
                        // `emit_summary_phase` to populate `total_read`
                        // in upload finishes.
                        self.received_raw_bytes += bytes.len() as u64;
                        return Ok(TreeFrame::Data(bytes));
                    }
                    MuxPoll::Oob(event) => {
                        // `MSG_NO_SEND` goes back to the caller after the
                        // bridge has seen it, so the bridge record does not
                        // change between the two paths.
                        let no_send = match &event {
                            AerorsyncEvent::NoSend { flist_index } => Some(*flist_index),
                            AerorsyncEvent::Success { flist_index } => {
                                if self.confirmations.len() < 2 {
                                    self.confirmations.push((*flist_index, self.committed));
                                }
                                None
                            }
                            _ => None,
                        };
                        bridge.handle(event);
                        if let Some(flist_index) = no_send {
                            return Ok(TreeFrame::NoSend(flist_index));
                        }
                        continue;
                    }
                    MuxPoll::Terminal(event) => {
                        // Forward to the bridge before bailing so
                        // `first_terminal()` captures the full payload.
                        let event_for_bridge = event.clone();
                        bridge.handle(event_for_bridge);
                        return Err(AerorsyncError::from_oob_event(&event));
                    }
                }
            }
            self.check_cancel("next_data_frame")?;
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| AerorsyncError::transport("next_data_frame: stream not open"))?;
            let chunk = match stream.read_bytes(RAW_READ_CHUNK).await {
                Ok(chunk) => chunk,
                // A clean close while the mux reader still holds part of
                // a frame (a partial header, or a header whose payload
                // never fully arrived) is a truncation, not a clean end:
                // the peer stopped inside a frame it had started. Drop
                // the clean class so no caller maps it onto a no-op.
                Err(e) if e.is_clean_transport_eof() && self.mux_reader.buffered() > 0 => {
                    return Err(AerorsyncError::new(
                        AerorsyncErrorKind::TransportFailure,
                        format!(
                            "remote closed inside a mux frame ({} bytes pending): {}",
                            self.mux_reader.buffered(),
                            e.detail
                        ),
                    ));
                }
                Err(e) => return Err(e),
            };
            if chunk.is_empty() {
                return Err(AerorsyncError::transport(
                    "next_data_frame: remote closed mid file list",
                ));
            }
            self.mux_reader.feed(&chunk);
        }
    }

    /// Single-file frame read, unchanged in behaviour: in the Receiver
    /// role a `MSG_NO_SEND` is a refusal before any local byte is written
    /// (sender.c:366); in every other role the frame loop continues.
    pub(super) async fn next_data_frame(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<Vec<u8>, AerorsyncError> {
        loop {
            match self.next_tree_data_frame(bridge).await? {
                TreeFrame::Data(bytes) => return Ok(bytes),
                TreeFrame::NoSend(flist_index) => {
                    if self.session_role == Some(SessionRole::Receiver) {
                        return Err(sender_refused_file_error(format!(
                            "MSG_NO_SEND for file index {flist_index}"
                        )));
                    }
                }
            }
        }
    }

    // --- A2.2 signature phase (upload: receive, download: send) ----------

    /// Upload path: drain `ndx + iflags + sum_head + count × sum_block`
    /// from the server. Populates `received_sum_head`,
    /// `received_signatures`, `last_iflags`. Phase transitions:
    /// `FileListSent → SumHeadReceiving → SumBlocksReceiving`.
    async fn receive_signature_phase_single_file(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::SumHeadReceiving;
        let (ndx, iflags, head) = match self.read_signature_header(bridge).await? {
            SignatureHeader::Transfer { ndx, iflags, head } => (ndx, iflags, head),
            SignatureHeader::NoopDone => {
                // The server answered with a bare NDX_DONE: that marker IS
                // the first phase trigger, so the echo goes out now and the
                // finish-side phase loop starts from phase 1.
                self.upload_noop_transfer = true;
                if self.uploads_link {
                    // The same link was there. The server names no index, and
                    // the list has one entry, which has the first: rsync
                    // counts from 1 with incremental recursion.
                    self.last_received_ndx =
                        self.compat_flags & crate::aerorsync::tree_driver::CF_INC_RECURSE;
                }
                self.received_sum_head = None;
                self.received_signatures.clear();
                self.sender_phase_markers_seen = 1;
                self.emit_ndx_done_marker().await?;
                self.phase = AerorsyncSessionPhase::DeltaSent;
                return Ok(());
            }
            SignatureHeader::Skipped { ndx, .. } => {
                self.last_received_ndx = ndx;
                // The file is already up to date on the receiver. No
                // sum_head, no delta; the phase triggers are still all
                // ahead of us, so the finish-side loop starts from 0 and
                // no echo is due yet (sender.c::send_files).
                self.upload_noop_transfer = true;
                self.received_sum_head = None;
                self.received_signatures.clear();
                self.sender_phase_markers_seen = 0;
                self.phase = AerorsyncSessionPhase::DeltaSent;
                return Ok(());
            }
        };
        if ndx < 0 {
            return Err(AerorsyncError::invalid_frame(format!(
                "unexpected ndx sentinel before signature phase: {ndx}"
            )));
        }
        // B.2 Step 4: stash the received NDX so `send_delta_phase_*`
        // can echo it back at the start of the delta payload (parity
        // with `sender.c::write_ndx_and_attrs`). Without this echo the
        // receiver mis-aligns and aborts with rsync exit 22.
        self.last_received_ndx = ndx;
        self.last_iflags = iflags;
        self.received_sum_head = Some(head);

        if head.count < 0 {
            return Err(AerorsyncError::invalid_frame(format!(
                "server sum_head.count is negative: {}",
                head.count
            )));
        }
        // Reject an implausible block count before allocating: a file
        // cannot yield more than ceil(max_file_size / block_length)
        // signature blocks, so a peer-declared count above that bound is
        // malformed and must not be trusted for sizing.
        const MAX_PLAUSIBLE_FILE_SIZE: u64 = 1 << 44; // 16 TiB
        let max_plausible_blocks = if head.block_length > 0 {
            MAX_PLAUSIBLE_FILE_SIZE.div_ceil(head.block_length as u64)
        } else {
            0
        };
        if head.count as u64 > max_plausible_blocks {
            return Err(AerorsyncError::invalid_frame(format!(
                "server sum_head.count {} exceeds plausible maximum {} for block_length {}",
                head.count, max_plausible_blocks, head.block_length
            )));
        }
        self.phase = AerorsyncSessionPhase::SumBlocksReceiving;
        let blocks = self
            .read_signature_blocks(head.count as usize, head.checksum_length as usize, bridge)
            .await?;
        self.received_signatures = blocks;
        Ok(())
    }

    /// Decode `ndx + iflags + sum_head` from the data stream, pulling
    /// additional `MSG_DATA` frames whenever the decoder reports it
    /// needs more bytes.
    async fn read_signature_header(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<SignatureHeader, AerorsyncError> {
        let mut buf: Vec<u8> = Vec::new();
        // 1. ndx
        let ndx = loop {
            self.check_cancel("read_signature_header ndx")?;
            if !buf.is_empty() {
                match decode_ndx(&buf, &mut self.inbound_ndx_state) {
                    Ok((ndx, consumed)) => {
                        buf.drain(..consumed);
                        break ndx;
                    }
                    Err(RealWireError::NdxTruncated { .. }) => {
                        // need more bytes
                    }
                    Err(other) => return Err(map_realwire_error(other, "signature ndx")),
                }
            }
            let payload = self.next_data_frame(bridge).await?;
            buf.extend_from_slice(&payload);
        };
        if ndx == NDX_DONE {
            self.summary_seed = std::mem::take(&mut buf);
            return Ok(SignatureHeader::NoopDone);
        }
        if ndx == NDX_FLIST_EOF {
            return Err(AerorsyncError::invalid_frame(format!(
                "unexpected ndx sentinel at start of signature phase: {ndx}"
            )));
        }
        // 2. iflags (u16 LE: 2 bytes)
        let iflags = loop {
            self.check_cancel("read_signature_header iflags")?;
            if buf.len() >= 2 {
                match decode_item_flags(&buf) {
                    Ok((flags, consumed)) => {
                        buf.drain(..consumed);
                        break flags;
                    }
                    Err(other) => return Err(map_realwire_error(other, "signature iflags")),
                }
            }
            let payload = self.next_data_frame(bridge).await?;
            buf.extend_from_slice(&payload);
        };
        // Stock rsync only sends a sum_head when the generator asks for
        // the file (ITEM_TRANSFER set). A message without the bit is a
        // skip notice: reading 16 more bytes here would deadlock against
        // a real server, which moves straight to the phase markers.
        if iflags & ITEM_TRANSFER == 0 {
            self.summary_seed = std::mem::take(&mut buf);
            return Ok(SignatureHeader::Skipped { ndx, iflags });
        }
        // 2b. Generator xattr request section (X.2b / B4 live).
        //
        // When the peer set ITEM_REPORT_XATTR, `generator.c` calls
        // `send_xattr_request(NULL, file, f_out)` *before* `write_sum_head`.
        // That section is a run of skip varints (one per over-threshold
        // attribute the receiver still needs) terminated by a single
        // zero byte (`write_byte(f_out, 0)`). Small-only attributes still
        // emit the bare terminator. Skipping it desynchronises sum_head
        // by one byte for the small case (latent; all-zero sum_head can
        // mask it) and by more for OOB values (`count` parses as 1 with
        // `block_length` 0). See rsync 3.2.7 `xattrs.c::send_xattr_request`
        // and `sender.c::send_files` which drains it via
        // `recv_xattr_request` before `receive_sums`.
        if self.negotiated_xattrs && iflags & ITEM_REPORT_XATTR != 0 {
            if self.session_role == Some(SessionRole::Receiver) {
                // Download: sender.c places the actual out-of-band values here.
                // Resolve them into the file-list entry before the filesystem
                // layer sees it; leaving Deferred values until finalize makes
                // every >32-byte attribute fail closed as "unresolved".
                let original_pairs = match self.file_list.first().and_then(|e| e.xattrs.as_ref()) {
                    Some(XattrWireEntry::Literal(pairs)) => pairs.clone(),
                    // Refused at decode time with XattrAbbrevUnsupported, so
                    // a reference cannot be in the list; keep the same
                    // verdict if one ever is.
                    Some(XattrWireEntry::Reference(i)) => {
                        return Err(map_realwire_error(
                            RealWireError::XattrAbbrevUnsupported {
                                reference: *i as i64 + 1,
                            },
                            "file list entry",
                        ));
                    }
                    None => Vec::new(),
                };
                loop {
                    self.check_cancel("read_signature_header xattr_datum_section")?;
                    // Resolution mutates records as it goes. Retry from the
                    // pristine decoded list so a later truncated record cannot
                    // make an earlier resolved record look like a duplicate.
                    let mut candidate = original_pairs.clone();
                    match resolve_xattr_datum_section(&buf, &mut candidate) {
                        Ok(consumed) => {
                            buf.drain(..consumed);
                            if let Some(entry) = self.file_list.first_mut() {
                                entry.xattrs = Some(XattrWireEntry::Literal(candidate));
                            }
                            break;
                        }
                        Err(RealWireError::TruncatedBuffer { .. }) => {
                            if buf.len() >= Self::FILE_LIST_BUFFER_MAX {
                                return Err(AerorsyncError::invalid_frame(format!(
                                    "xattr datum section exceeds the {} byte receive limit",
                                    Self::FILE_LIST_BUFFER_MAX
                                )));
                            }
                            let payload = self.next_data_frame(bridge).await?;
                            buf.extend_from_slice(&payload);
                        }
                        Err(other) => {
                            return Err(map_realwire_error(other, "xattr datum section"));
                        }
                    }
                }
            } else if self.session_role == Some(SessionRole::Sender) {
                // Upload: generator-side request carries only skip varints (no
                // len/datum); those values are emitted later by our sender.
                loop {
                    self.check_cancel("read_signature_header xattr_request")?;
                    match decode_varint(&buf) {
                        Ok((skip, consumed)) => {
                            buf.drain(..consumed);
                            if skip == 0 {
                                break;
                            }
                        }
                        Err(RealWireError::TruncatedBuffer { .. }) => {
                            let payload = self.next_data_frame(bridge).await?;
                            buf.extend_from_slice(&payload);
                        }
                        Err(other) => {
                            return Err(map_realwire_error(other, "signature xattr_request"));
                        }
                    }
                }
            } else {
                return Err(AerorsyncError::illegal_transition(
                    "xattr signature section received before the session role was selected",
                ));
            }
        }
        // 3. sum_head (16 bytes)
        let head = loop {
            self.check_cancel("read_signature_header sum_head")?;
            if buf.len() >= 16 {
                match decode_sum_head(&buf) {
                    Ok((head, consumed)) => {
                        buf.drain(..consumed);
                        break head;
                    }
                    Err(other) => return Err(map_realwire_error(other, "signature sum_head")),
                }
            }
            let payload = self.next_data_frame(bridge).await?;
            buf.extend_from_slice(&payload);
        };
        // Stash any residual bytes back into the mux reader for the
        // subsequent sum_blocks reader. `MuxStreamReader.feed` takes raw
        // mux frames: but at this point `buf` holds POST-mux payload
        // bytes, not raw mux. We cannot re-feed it into the reader.
        // Instead we carry the residual through `read_signature_blocks`
        // via an explicit argument.
        //
        // Implementation choice: pass `buf` to `read_signature_blocks`
        // as the prefix of its own accumulator. Getters stay clean.
        self.sig_residual_after_header = std::mem::take(&mut buf);
        Ok(SignatureHeader::Transfer { ndx, iflags, head })
    }

    /// Read exactly `count` sum_blocks from the data stream, using the
    /// residual bytes left by `read_signature_header` as a prefix to the
    /// accumulator.
    async fn read_signature_blocks(
        &mut self,
        count: usize,
        strong_len: usize,
        bridge: &mut dyn EventSink,
    ) -> Result<Vec<SumBlock>, AerorsyncError> {
        let mut buf: Vec<u8> = std::mem::take(&mut self.sig_residual_after_header);
        // Do not eagerly reserve the peer-declared `count` (it is bounded
        // upstream but can still be large): cap the initial reservation
        // and let the read loop grow the vector incrementally.
        let mut out = Vec::with_capacity(count.min(4096));
        while out.len() < count {
            self.check_cancel("read_signature_blocks")?;
            let block_wire_size = 4 + strong_len;
            if buf.len() >= block_wire_size {
                match decode_sum_block(&buf, strong_len) {
                    Ok((block, consumed)) => {
                        buf.drain(..consumed);
                        out.push(block);
                        continue;
                    }
                    Err(other) => return Err(map_realwire_error(other, "sum_block")),
                }
            }
            let payload = self.next_data_frame(bridge).await?;
            buf.extend_from_slice(&payload);
        }
        // Preserve any trailing bytes (for example a coalesced NDX_DONE phase
        // marker arriving in the same MSG_DATA payload as the signatures, or
        // right after a zero-block SumHead) so the sender phase loop reads them.
        if !buf.is_empty() {
            let mut combined = buf;
            combined.append(&mut self.summary_seed);
            self.summary_seed = combined;
        }
        Ok(out)
    }

    /// Download path (bulk): compute signatures from `destination_data`
    /// via `adapter` and emit a single mux-wrapped blob with
    /// `ndx + iflags + sum_head + count × sum_block`. Phase transitions:
    /// `FileListReceived → SumHeadSent → SumBlocksSent`.
    ///
    /// Kept for the bulk `drive_download` path and mock fixtures that
    /// inject canned signatures through `DeltaEngineAdapter`. Production
    /// downloads use [`Self::send_signature_phase_from_baseline`] (Y-RSC.5).
    async fn send_signature_phase_single_file(
        &mut self,
        destination_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::SumHeadSent;
        let block_size = adapter.compute_block_size(destination_data.len() as u64);
        let engine_sigs = adapter.build_signatures(destination_data, block_size);

        // Build truncated wire SumBlocks.
        // CLAUDE-AV-B3-17: emit block strongs with the negotiated algo
        // (md5 or xxh128), not a hardcoded xxh128. Unknown winners keep
        // the historical xxh128 emit so existing fixtures do not flip;
        // confirm path still refuses Unknown, so a mismatched emit only
        // costs a full transfer rather than a silent false match.
        let strong_algo = self.block_strong_algo();
        let s2length =
            self.download_s2length(destination_data.len() as u64, block_size, strong_algo);
        let s2length_usize = s2length as usize;
        let mut sum_blocks: Vec<SumBlock> = Vec::with_capacity(engine_sigs.len());
        for sig in &engine_sigs {
            let start = sig.index as usize * block_size;
            let end = start
                .saturating_add(sig.block_len as usize)
                .min(destination_data.len());
            let block = destination_data.get(start..end).unwrap_or(&[]);
            let strong_wire = self.wire_block_strong(block, strong_algo);
            let strong = strong_wire[..s2length_usize.min(strong_wire.len())].to_vec();
            sum_blocks.push(SumBlock {
                rolling: sig.rolling,
                strong,
            });
        }

        self.emit_signature_phase_payload(
            destination_data.len() as u64,
            block_size,
            sum_blocks,
            s2length,
        )
        .await
    }

    /// Y-RSC.5: streaming signature phase for production downloads.
    ///
    /// Walks `baseline` once via [`BaselineSource::read_block`]: for each
    /// block computes the Adler-32 rolling checksum (same primitive as
    /// `delta_engine::compute_signatures`) and the negotiated wire strong
    /// hash, then emits the same mux-wrapped blob as the bulk path.
    /// Peak RAM is `O(block_size)` plus the encoded payload buffer
    /// (itself proportional to block count, not file size: each sum
    /// block is a few dozen bytes).
    ///
    /// Rolling fields are byte-identical to bulk
    /// `adapter.build_signatures` / `compute_signatures` for the same
    /// content (see `compute_signatures_streaming_matches_bulk_*` and
    /// `build_signatures_streaming_matches_bulk`). Mock adapters that
    /// return canned signatures are intentionally not consulted: the
    /// streaming path always derives rolling from the baseline bytes so
    /// a large file can never be forced into RAM just to feed the
    /// adapter trait.
    async fn send_signature_phase_from_baseline(
        &mut self,
        baseline: &mut dyn BaselineSource,
        adapter: &dyn DeltaEngineAdapter,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::SumHeadSent;
        let file_len = baseline.len();
        let block_size = adapter.compute_block_size(file_len);
        let strong_algo = self.block_strong_algo();
        let s2length = self.download_s2length(file_len, block_size, strong_algo);
        let s2length_usize = s2length as usize;

        let n_blocks: u32 = if file_len == 0 || block_size == 0 {
            0
        } else {
            let raw = file_len.div_ceil(block_size as u64);
            u32::try_from(raw).map_err(|_| {
                AerorsyncError::invalid_frame("signature block count exceeds the u32 range")
            })?
        };

        let mut sum_blocks: Vec<SumBlock> = Vec::with_capacity(n_blocks as usize);
        for idx in 0..n_blocks {
            let block = baseline
                .read_block(idx, block_size as u32)
                .await
                .map_err(|e| {
                    AerorsyncError::transport(format!(
                        "send_signature_phase_from_baseline: read_block({idx}) failed: {e}"
                    ))
                })?;
            let rolling = crate::aerorsync::delta_engine::RollingChecksum::new(&block).value();
            let strong_wire = self.wire_block_strong(&block, strong_algo);
            let strong = strong_wire[..s2length_usize.min(strong_wire.len())].to_vec();
            sum_blocks.push(SumBlock { rolling, strong });
        }

        self.emit_signature_phase_payload(file_len, block_size, sum_blocks, s2length)
            .await
    }

    /// The strong-sum bytes per block a download signs its basis with:
    /// rsync's length for the file and block size ([`signature_s2length`]),
    /// never more than the negotiated digest has. Too few and a sender
    /// takes changed data for an old block; the whole-file checksum then
    /// refuses the rebuilt file and the delta is lost.
    fn download_s2length(
        &self,
        file_len: u64,
        block_size: usize,
        strong_algo: BlockStrongAlgo,
    ) -> i32 {
        let digest_len = self.wire_block_strong(&[], strong_algo).len();
        signature_s2length(file_len, block_size as u64)
            .min(i32::try_from(digest_len).unwrap_or(i32::MAX))
    }

    /// Shared wire strong-hash dispatch used by both bulk and streaming
    /// signature phases. Keeps the negotiated-algo match arms in one
    /// place so Y-RSC.3 (md4/sha1) cannot drift between the two paths.
    pub(super) fn wire_block_strong(&self, block: &[u8], strong_algo: BlockStrongAlgo) -> Vec<u8> {
        wire_block_strong_for(strong_algo, self.checksum_seed as u64, block)
    }

    /// The session's block strong sum ([`Self::wire_block_strong`] with
    /// the negotiated algo) as a function that holds no borrow of the
    /// driver, for code that reads frames while it checks blocks.
    pub(super) fn block_strong_fn(&self) -> impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static {
        let strong_algo = self.block_strong_algo();
        let seed = self.checksum_seed as u64;
        move |block| wire_block_strong_for(strong_algo, seed, block)
    }

    /// Encode and write the per-file signature mux payload: ndx, iflags,
    /// sum_head, sum_blocks, and the receiver phase tail. Shared by bulk
    /// and streaming signature senders after they have produced
    /// `sum_blocks`.
    ///
    /// Callers supply the already-built `sum_blocks` and the file length
    /// used for `remainder_length`.
    async fn emit_signature_phase_payload(
        &mut self,
        file_len: u64,
        block_size: usize,
        sum_blocks: Vec<SumBlock>,
        s2length: i32,
    ) -> Result<(), AerorsyncError> {
        let s2length_usize = s2length as usize;
        // Compose sum_head. Block length from the engine's choice;
        // remainder is (file_size mod block_size): identical to rsync's
        // own derivation. The modulo is computed in u64: truncating the
        // file size to i32 first wraps negative for baselines >= 2 GiB
        // and would emit a negative remainder_length, which stock rsync
        // rejects in `io.c::read_sum_head`.
        let block_length = block_size as i32;
        let remainder_length = sum_head_remainder(file_len, block_length);
        let head = SumHead {
            count: i32::try_from(sum_blocks.len()).map_err(|_| {
                AerorsyncError::invalid_frame("signature block count exceeds the int32 wire field")
            })?,
            block_length,
            checksum_length: s2length,
            remainder_length,
        };
        self.sent_sum_head = Some(head);

        // Build a single MSG_DATA payload that concatenates the per-file
        // signature header, blocks, and receiver phase tail.
        let mut payload: Vec<u8> = Vec::with_capacity(
            A2_2_DOWNLOAD_SIGNATURE_TAIL_NDX_DONE_COUNT
                + 16 /* sum_head worst */ + 4 /* ndx upper bound */ + 2 /* iflags */
                + sum_blocks.len() * (4 + s2length_usize),
        );
        payload.extend_from_slice(&encode_ndx(
            A2_2_FIRST_FILE_NDX,
            &mut self.outbound_ndx_state,
        ));
        let (iflags, xattr_request) = self.download_request_iflags();
        payload.extend_from_slice(&encode_item_flags(iflags));
        if let Some(request) = xattr_request {
            payload.extend_from_slice(&request);
        }
        payload.extend_from_slice(&encode_sum_head(&head));
        for block in &sum_blocks {
            payload.extend_from_slice(&encode_sum_block(block));
        }
        payload.extend_from_slice(&[0x00; A2_2_DOWNLOAD_SIGNATURE_TAIL_NDX_DONE_COUNT]);

        self.last_iflags = iflags;
        self.write_data_frame(&payload).await?;

        self.sent_signatures = sum_blocks;
        self.phase = AerorsyncSessionPhase::SumBlocksSent;
        Ok(())
    }

    /// The iflags this receiver sends for the file it downloads, and the
    /// xattr request section that follows them on the wire.
    ///
    /// A stock sender puts a value longer than `MAX_FULL_DATUM` into the
    /// file list as a digest only, and sends the value itself only when the
    /// generator asks for it: `ITEM_REPORT_XATTR` in the iflags and the
    /// request between the iflags and the sum_head (`generator.c::itemize`,
    /// `sender.c::send_files`). Without both, every such value stayed
    /// deferred and the commit refused it as unresolved. Same rule as the
    /// tree driver, measured on p10-dl: the bit for an entry that carries a
    /// set (`0xa100`), none for an entry without one (`0xa000`). An empty
    /// remote set needs no request: the commit lands a fresh temporary,
    /// which has no attribute to clear.
    fn download_request_iflags(&self) -> (u16, Option<Vec<u8>>) {
        if !self.negotiated_xattrs {
            return (A2_2_DOWNLOAD_IFLAGS, None);
        }
        match self.file_list.first().and_then(|e| e.xattrs.as_ref()) {
            Some(XattrWireEntry::Literal(pairs)) if !pairs.is_empty() => (
                A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR,
                Some(encode_xattr_request_section(pairs)),
            ),
            _ => (A2_2_DOWNLOAD_IFLAGS, None),
        }
    }

    /// The receiver's filter list with no rules: its closing zero length,
    /// which a remote sender reads before it sends the file list.
    pub(super) async fn send_download_receiver_phase_prefix(
        &mut self,
    ) -> Result<(), AerorsyncError> {
        self.write_data_frame(&[0x00; A2_2_DOWNLOAD_SIGNATURE_PREFIX_ZEROS])
            .await
    }

    /// True when the just-received single-entry file list carries a
    /// symlink (`S_ISLNK(mode)`). Only meaningful after
    /// `receive_file_list_single_file` has populated `file_list`.
    fn received_entry_is_symlink(&self) -> bool {
        self.file_list
            .first()
            .map(|entry| is_symlink_mode(entry.mode))
            .unwrap_or(false)
    }

    /// Y-RSC.4 download tail for a symlink entry: no signature, delta,
    /// or data phase.
    ///
    /// Stock rsync's generator (`generator.c::recv_generator`, `S_ISLNK`
    /// branch) creates the link straight from the flist target and never
    /// writes `ndx + iflags + sum_head` for it: the only receiver-side
    /// bytes after the flist are the same phase-marker bookkeeping the
    /// regular path appends after its signature payload. Emitting the
    /// marker tail (and nothing else) keeps the stock sender's phase
    /// loop advancing, so `finish_session`'s Receiver branch then drains
    /// the standard 3 leading NDX_DONE + SummaryFrame + trailing marker
    /// exactly like a regular download.
    ///
    /// The driver deliberately does NOT create the symlink itself: the
    /// filesystem side (atomic create + rename, `#[cfg(unix)]`) belongs
    /// to the A4 adapter, which reads the target from
    /// [`downloaded_entry`]. `reconstructed` stays `None` and no bytes
    /// reach the caller's writer.
    ///
    /// [`downloaded_entry`]: Self::downloaded_entry
    async fn complete_download_symlink_flist_only(&mut self) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::DeltaReceiving;
        self.write_data_frame(&[0x00; A2_2_DOWNLOAD_SIGNATURE_TAIL_NDX_DONE_COUNT])
            .await?;
        self.received_file_checksum = None;
        self.phase = AerorsyncSessionPhase::DeltaReceived;
        Ok(())
    }

    // --- A2.3 delta phase (upload: send, download: receive) --------------

    /// Upload path: compute delta via `adapter.compute_delta`, compress
    /// literals session-wide, encode the full stream (ops + END_FLAG +
    /// file_checksum trailer), and emit on the wire in a single MSG_DATA
    /// frame. Flips `committed = true` immediately before the first
    /// wire byte: the PreCommit/PostCommit boundary.
    ///
    /// Phase transitions: `SumBlocksReceiving → DeltaSending → DeltaSent`.
    /// X.2b: the out-of-band xattr datum section, which on the sender's
    /// stream sits **between the iflags echo and the sum_head echo**
    /// (measured, `06-xattr-oob-wire-evidence.md` §2). Mirrors
    /// `sender.c::send_files`, which calls the xattr datum writer right
    /// after `write_ndx_and_attrs` and before the sum_head.
    ///
    /// Gated exactly like rsync's own `preserve_xattrs && (iflags &
    /// ITEM_REPORT_XATTR)`: this session must have asked for `-X`, and the
    /// peer must have flagged this entry as carrying attributes. Both
    /// conjuncts matter. Without the first, a peer that sets the bit
    /// against a session that never negotiated xattrs could make us inject
    /// a byte the stream is not expecting, and a spurious byte here
    /// desynchronises everything after it. Without the second, we would
    /// emit a section the peer is not reading.
    ///
    /// Returns empty for every transfer that does not negotiate `-X`,
    /// which is all of them until the sender learns to read attributes off
    /// the local file (X.3). The placement is what this encodes, and the
    /// placement came from a measurement rather than a guess.
    fn xattr_datum_section_bytes(&self) -> Vec<u8> {
        if !self.negotiated_xattrs || self.last_iflags & ITEM_REPORT_XATTR == 0 {
            return Vec::new();
        }
        // A back-reference carries no inline values (its set lives in a
        // session table), so only a literal contributes to the section.
        let pairs = match self.file_list.first().and_then(|e| e.xattrs.as_ref()) {
            Some(XattrWireEntry::Literal(pairs)) => pairs.as_slice(),
            _ => &[],
        };
        encode_xattr_datum_section(pairs)
    }

    async fn send_delta_phase_single_file(
        &mut self,
        source_data: &[u8],
        adapter: &dyn DeltaEngineAdapter,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::DeltaSending;

        // Rebuild EngineSignatureBlock vec from received SumBlocks.
        let engine_sigs = self.wire_sigs_to_engine()?;
        let block_size = self
            .received_sum_head
            .as_ref()
            .map(|h| h.block_length as usize)
            .unwrap_or(0);

        // B.2 Step 4: `block_size == 0` is the "whole file" case: the
        // receiver's local target is absent or zero-byte so it has
        // nothing to diff against. `generator.c::write_sum_head(f_out,
        // NULL)` emits four zero int32s in this scenario. The sender
        // must react by streaming the entire source as a single literal
        // (no block matches possible). We build a synthetic plan with
        // one Literal op covering all `source_data`.
        let plan = if block_size == 0 {
            use crate::aerorsync::engine_adapter::EngineDeltaPlan;
            let ops = if source_data.is_empty() {
                Vec::new()
            } else {
                vec![EngineDeltaOp::Literal(source_data.to_vec())]
            };
            EngineDeltaPlan {
                ops,
                copy_blocks: 0,
                literal_bytes: source_data.len() as u64,
                total_delta_bytes: source_data.len() as u64,
                savings_ratio: 1.0,
                should_use_delta: true,
            }
        } else {
            // CLAUDE-AV-B3-15: seed-aware plan for real wire; mock adapters
            // keep returning canned ops via the trait default.
            adapter.compute_delta_for_wire(
                source_data,
                &engine_sigs,
                block_size,
                self.block_strong_algo(),
            )
        };

        // Extract raw literals in encounter order for session-wide
        // zstd compression (matches `send_zstd_token`'s shared CCtx).
        let pending_raw: Vec<&[u8]> = plan
            .ops
            .iter()
            .filter_map(|op| match op {
                EngineDeltaOp::Literal(raw) => Some(raw.as_slice()),
                EngineDeltaOp::CopyBlock(_) => None,
            })
            .collect();

        // Compress with whatever the negotiation actually chose. Sending
        // raw bytes inside DEFLATED_DATA records to a peer that agreed on
        // a compressor is the mirror image of the download-side defect:
        // the peer inflates them and gets garbage.
        let compression = self.literal_compression();
        let compressed_blobs: Vec<Vec<u8>> = if pending_raw.is_empty() {
            pending_raw.iter().map(|p| p.to_vec()).collect()
        } else {
            match &compression {
                LiteralCompression::Zstd => compress_zstd_literal_stream(&pending_raw)
                    .map_err(|e| map_realwire_error(e, "zstd compress literal stream"))?,
                LiteralCompression::Deflate => {
                    let mut encoder = StreamingLiteralEncoder::new(LiteralCompression::Deflate)?;
                    let mut blobs = Vec::with_capacity(pending_raw.len());
                    for op in &plan.ops {
                        match op {
                            EngineDeltaOp::Literal(raw) => {
                                blobs.push(encoder.compress_literal(raw)?)
                            }
                            EngineDeltaOp::CopyBlock(_) => encoder.end_run(),
                        }
                    }
                    blobs
                }
                LiteralCompression::None => pending_raw.iter().map(|p| p.to_vec()).collect(),
                LiteralCompression::Unsupported(name) => {
                    return Err(unsupported_compressor_error(name));
                }
            }
        };
        // S8j: multi-chunk DEFLATED_DATA splitting.
        //
        // Stock rsync's `send_zstd_token` (token.c:678-776) flushes the
        // zstd output buffer whenever it reaches `MAX_DATA_COUNT`
        // (= 16383, the 14-bit length budget of the DEFLATED_DATA
        // token) and emits a fresh DEFLATED_DATA record with the rest.
        // A compressed literal larger than 16383 bytes therefore lands
        // as N consecutive DEFLATED_DATA frames on the wire; the
        // receiver's single session-wide `ZSTD_DCtx` concatenates the
        // payloads transparently: the chunk boundaries carry no
        // logical meaning, they're pure transport fragmentation.
        //
        // We mirror that behaviour by chunking every compressed blob
        // that exceeds `MAX_DELTA_LITERAL_LEN` into 16383-byte slices
        // and emitting one `DeltaOp::Literal` per slice. Without a
        // compressor the raw grammar's pieces are `CHUNK_SIZE` (32 KiB),
        // the size `simple_send_token` writes (`max_literal_op_len`). The original
        // `EngineDeltaOp::Literal` → wire literal ordering is
        // preserved; CopyRun ops stay interleaved at the same logical
        // positions they occupied in the engine plan. Pre-fix the
        // driver bailed with `InvalidFrame` as soon as any blob
        // crossed 16 KiB, capping the native path at ~16 KiB delta
        // payloads. Post-fix the cap is the 24-bit DEFLATED_DATA
        // per-token length (unchanged) times an unbounded number of
        // tokens: in practice governed by the driver's in-memory
        // cap (`AERORSYNC_MAX_IN_MEMORY_BYTES`).

        // Interleave literals with CopyRun ops in the original engine
        // order. Each EngineDeltaOp::CopyBlock(idx) becomes a single-
        // block CopyRun; the engine may already coalesce runs, but we
        // keep A2.3 simple and emit one CopyRun per CopyBlock. Each
        // EngineDeltaOp::Literal becomes 1..N DeltaOp::Literal records,
        // depending on whether the compressed blob fits in a single
        // DEFLATED_DATA token or needs chunking.
        let grammar = self.delta_stream_grammar();
        let literal_len = max_literal_op_len(grammar);
        let block_count = self.received_sum_head.as_ref().map_or(0, |head| head.count);
        let mut wire_ops: Vec<DeltaOp> =
            Vec::with_capacity(plan.ops.len() + compressed_blobs.len());
        let mut blob_idx: usize = 0;
        for op in &plan.ops {
            match op {
                EngineDeltaOp::Literal(_) => {
                    let blob = &compressed_blobs[blob_idx];
                    blob_idx += 1;
                    if blob.is_empty() {
                        // Skip zero-length blobs: `compress_zstd_literal_stream`
                        // already drops empty inputs, but defensively guard
                        // the non-zstd branch where empty payloads could
                        // surface. DEFLATED_DATA length=0 is a protocol
                        // error (decode_delta_op rejects it).
                        continue;
                    }
                    for chunk in blob.chunks(literal_len) {
                        wire_ops.push(DeltaOp::Literal {
                            compressed_payload: chunk.to_vec(),
                        });
                    }
                }
                EngineDeltaOp::CopyBlock(idx) => {
                    wire_ops.push(copy_block_op(*idx, block_count)?);
                }
            }
        }

        // As rsync's sender counts them (`match.c:121`, `:433`): the plan
        // covers the source with literal runs and matched blocks, a matched
        // last block at its own length, so the matched share is what the
        // literals leave.
        self.session_stats.copy_blocks = u64::from(plan.copy_blocks);
        self.session_stats.literal_bytes = plan.literal_bytes;
        self.session_stats.matched_bytes =
            (source_data.len() as u64).saturating_sub(plan.literal_bytes);

        // File-level trailers are unseeded even though per-block strong
        // digests use the negotiated checksum seed.
        let file_checksum = self.file_checksum_kind()?.digest(source_data);

        #[cfg(test)]
        let captured_wire_ops = wire_ops.clone();
        let report = DeltaStreamReport {
            ops: wire_ops,
            file_checksum,
        };
        // With `none` the stock receiver reads raw int32 tokens
        // (`simple_recv_token`): DEFLATED_DATA records would be misread as
        // literal lengths.
        let delta_bytes = encode_delta_stream_in(grammar, &report)
            .map_err(|e| map_realwire_error(e, "send_delta_phase: encode delta stream"))?;

        // B.2 Step 4: the sender MUST echo back `write_ndx + write_shortint(iflags) +
        // write_sum_head` before the delta tokens, mirroring
        // `sender.c::send_files` (line 411-412). Without this echo the
        // receiver expects sum_head bytes where it gets delta tokens and
        // aborts with rsync exit 22 ("Error allocating core memory
        // buffers": sum.count is read as a huge int from delta bytes).
        //
        // Echo values come from the receiver's signature header that
        // `read_signature_header` stashed in `last_received_ndx`,
        // `last_iflags`, and `received_sum_head`.
        let echo_head = *self.received_sum_head.as_ref().ok_or_else(|| {
            AerorsyncError::invalid_frame(
                "send_delta_phase: missing received sum_head: signature phase didn't run",
            )
        })?;
        let mut payload = Vec::with_capacity(8 + delta_bytes.len());
        payload.extend_from_slice(&encode_ndx(
            self.last_received_ndx,
            &mut self.outbound_ndx_state,
        ));
        payload.extend_from_slice(&encode_item_flags(self.last_iflags));
        // X.2b: the xattr datum section, when the peer's iflags asked for
        // one. Empty (zero bytes appended) on every path that does not
        // negotiate `-X`, so the byte-pinned delta shape is unchanged.
        payload.extend_from_slice(&self.xattr_datum_section_bytes());
        payload.extend_from_slice(&encode_sum_head(&echo_head));
        payload.extend_from_slice(&delta_bytes);

        // PreCommit → PostCommit boundary: flip BEFORE writing the first
        // byte of delta material. Once the server starts receiving the
        // delta stream, we no longer can transparently fall back.
        self.committed = true;
        #[cfg(test)]
        {
            self.emitted_delta_ops = captured_wire_ops;
        }
        self.write_data_frame(&payload).await?;

        self.phase = AerorsyncSessionPhase::DeltaSent;
        Ok(())
    }

    #[cfg(test)]
    const STREAMING_OP_CAPTURE_MAX_ENTRIES: usize = 4096;
    #[cfg(test)]
    const STREAMING_OP_CAPTURE_MAX_BYTES: usize = STREAMING_READ_CHUNK_BYTES;

    /// Compress and encode a bounded batch of engine ops directly into the
    /// next mux payload. `ops` is drained by the caller after every source
    /// slab, so neither raw literals nor encoded wire records survive the
    /// subsequent network write.
    fn append_streaming_delta_ops(
        &mut self,
        ops: impl IntoIterator<Item = EngineDeltaOp>,
        encoder: &mut StreamingLiteralEncoder,
        grammar: DeltaStreamGrammar,
        wire_state: &mut DeltaStreamState,
        payload: &mut Vec<u8>,
    ) -> Result<(), AerorsyncError> {
        let literal_len = max_literal_op_len(grammar);
        let block_count = self.received_sum_head.as_ref().map_or(0, |head| head.count);
        for op in ops {
            match op {
                EngineDeltaOp::Literal(raw) => {
                    if raw.is_empty() {
                        continue;
                    }
                    self.session_stats.literal_bytes = self
                        .session_stats
                        .literal_bytes
                        .saturating_add(raw.len() as u64);
                    let compressed = encoder.compress_literal(&raw)?;
                    for chunk in compressed.chunks(literal_len) {
                        if chunk.is_empty() {
                            continue;
                        }
                        let wire_op = DeltaOp::Literal {
                            compressed_payload: chunk.to_vec(),
                        };
                        payload.extend_from_slice(
                            &encode_delta_op_in(grammar, &wire_op, wire_state).map_err(|e| {
                                map_realwire_error(e, "send_delta_phase_streaming: encode literal")
                            })?,
                        );
                        #[cfg(test)]
                        {
                            self.capture_streaming_wire_op(&wire_op);
                        }
                    }
                }
                EngineDeltaOp::CopyBlock(idx) => {
                    encoder.end_run();
                    self.session_stats.copy_blocks =
                        self.session_stats.copy_blocks.saturating_add(1);
                    let wire_op = copy_block_op(idx, block_count)?;
                    payload.extend_from_slice(
                        &encode_delta_op_in(grammar, &wire_op, wire_state).map_err(|e| {
                            map_realwire_error(e, "send_delta_phase_streaming: encode copy")
                        })?,
                    );
                    #[cfg(test)]
                    {
                        self.capture_streaming_wire_op(&wire_op);
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn capture_streaming_wire_op(&mut self, op: &DeltaOp) {
        if self.emitted_delta_ops.len() >= Self::STREAMING_OP_CAPTURE_MAX_ENTRIES {
            return;
        }
        let payload_len = match op {
            DeltaOp::Literal { compressed_payload } => compressed_payload.len(),
            DeltaOp::CopyRun { .. } => 0,
        };
        if self.emitted_delta_capture_bytes.saturating_add(payload_len)
            > Self::STREAMING_OP_CAPTURE_MAX_BYTES
        {
            return;
        }
        self.emitted_delta_capture_bytes += payload_len;
        self.emitted_delta_ops.push(op.clone());
    }

    /// P3-T01 W1.2 / W1.3, completed for #658: streaming-source twin of
    /// [`send_delta_phase_single_file`]. The engine plan is produced
    /// chunk-by-chunk (`RollingDeltaPlanProducer` for
    /// `block_size != 0`, fixed-slab chunking for `block_size == 0`)
    /// and the file-level xxh128 checksum is computed by streaming
    /// (`Xxh3Default` instead of `xxh3_128(&[u8])`).
    ///
    /// ## Wire-byte parity vs. the bulk path
    ///
    /// - For `block_size != 0` and source `<= STREAMING_READ_CHUNK_BYTES`:
    ///   byte-identical with [`send_delta_phase_single_file`] (pinned by
    ///   `streaming_send_matches_bulk_send_*`).
    /// - For `block_size != 0` and source `> STREAMING_READ_CHUNK_BYTES`:
    ///   protocol-equivalent. Flushing pending unmatched literals after each
    ///   slab changes literal/codec boundaries while preserving reconstructed
    ///   plaintext and the whole-file trailer (pinned by
    ///   `streaming_send_multi_chunk_round_trips_protocol_equivalent`).
    /// - For `block_size == 0` and source `<= STREAMING_READ_CHUNK_BYTES`:
    ///   byte-identical (single literal in both paths).
    /// - For `block_size == 0` and source `> STREAMING_READ_CHUNK_BYTES`:
    ///   wire bytes **diverge** from the bulk path: the streaming
    ///   path emits `ceil(source_len / STREAMING_READ_CHUNK_BYTES)`
    ///   engine literals through the session-wide zstd `CCtx`, where
    ///   the bulk path emits one. The receiver's session-wide
    ///   `ZSTD_DCtx` concatenates both shapes to the same plaintext
    ///   per stock rsync's `send_zstd_token` semantics, so the
    ///   divergence is *protocol-equivalent*. The chunked emission is
    ///   what allows W1.3 to lift the 256 MiB upload-side cap without
    ///   requesting a `Vec<u8>` of `source_len` bytes: the
    ///   contiguous-allocation failure mode that gated the bulk path
    ///   on multi-GiB uploads with no baseline.
    ///
    /// ## Memory bound (#658)
    ///
    /// Resident memory during the function is bounded by:
    ///
    /// - `STREAMING_READ_CHUNK_BYTES` for the read buffer
    /// - `STREAMING_READ_CHUNK_BYTES` for the in-flight literal slab
    ///   (`chunk_acc` for `block_size == 0`, the producer's window for
    ///   `block_size != 0`)
    /// - one source slab's engine ops and compressed output
    /// - one mux payload, flushed after every source slab
    ///
    /// No source, op, compressed, delta-stream, or mux-payload collection is
    /// proportional to `source_len`. This is the production invariant that
    /// prevents a new incompressible 25+ GiB upload from being OOM-killed.
    ///
    /// `source_len` MUST equal the byte count drained from
    /// `source_reader`; mismatches abort the upload with
    /// `InvalidFrame` (the file changed mid-flight or the caller
    /// declared the wrong size).
    async fn send_delta_phase_streaming<R>(
        &mut self,
        mut source_reader: R,
        source_len: u64,
        _adapter: &dyn DeltaEngineAdapter,
    ) -> Result<(), AerorsyncError>
    where
        R: AsyncRead + Unpin + Send,
    {
        self.phase = AerorsyncSessionPhase::DeltaSending;
        let engine_sigs = self.wire_sigs_to_engine()?;
        let block_size = self
            .received_sum_head
            .as_ref()
            .map(|h| h.block_length as usize)
            .unwrap_or(0);
        let mut file_hasher = self.file_checksum_kind()?.streaming_hasher();
        let mut encoder = StreamingLiteralEncoder::new(self.literal_compression())?;
        let grammar = self.delta_stream_grammar();
        let mut wire_state = DeltaStreamState::new();
        let mut producer = (block_size != 0).then(|| {
            RollingDeltaPlanProducer::with_strong_algo(
                block_size,
                engine_sigs,
                self.block_strong_algo(),
            )
        });
        let echo_head = *self.received_sum_head.as_ref().ok_or_else(|| {
            AerorsyncError::invalid_frame(
                "send_delta_phase_streaming: missing received sum_head: signature phase didn't run",
            )
        })?;

        // Start the logical delta payload with the same receiver echo as the
        // bulk path. It remains in the first mux frame together with the first
        // tokens for small files, preserving historical wire bytes there.
        let mut payload = Vec::with_capacity(STREAMING_READ_CHUNK_BYTES + 1024);
        payload.extend_from_slice(&encode_ndx(
            self.last_received_ndx,
            &mut self.outbound_ndx_state,
        ));
        payload.extend_from_slice(&encode_item_flags(self.last_iflags));
        payload.extend_from_slice(&self.xattr_datum_section_bytes());
        payload.extend_from_slice(&encode_sum_head(&echo_head));

        self.committed = true;
        #[cfg(test)]
        {
            self.emitted_delta_ops.clear();
            self.emitted_delta_capture_bytes = 0;
        }
        self.session_stats.copy_blocks = 0;
        self.session_stats.literal_bytes = 0;
        self.progress_throttle = Default::default();

        let mut total_source_bytes: u64 = 0;
        // Source bytes whose encoded ops are already on the wire.
        let mut sent_source_bytes: u64 = 0;
        let mut buf = vec![0u8; STREAMING_READ_CHUNK_BYTES];
        let mut producer_finalized = false;

        loop {
            let n = source_reader.read(&mut buf).await.map_err(|e| {
                AerorsyncError::transport(format!(
                    "send_delta_phase_streaming: source read failed: {e}"
                ))
            })?;
            if n == 0 {
                break;
            }
            let observed_source_bytes =
                total_source_bytes.checked_add(n as u64).ok_or_else(|| {
                    AerorsyncError::invalid_frame(
                        "send_delta_phase_streaming: source byte count overflow",
                    )
                })?;
            if observed_source_bytes > source_len {
                return Err(AerorsyncError::invalid_frame(format!(
                    "send_delta_phase_streaming: source exceeded declared source_len {source_len} (observed at least {observed_source_bytes} bytes)"
                )));
            }
            total_source_bytes = observed_source_bytes;
            file_hasher.update(&buf[..n]);
            let declared_last_slab = total_source_bytes == source_len;

            let mut slab_ops = Vec::new();
            if let Some(producer) = producer.as_mut() {
                producer.drive_chunk(&buf[..n], &mut slab_ops);
                if declared_last_slab {
                    // Preserve the legacy single-literal boundary on the last
                    // declared slab; this keeps <=4 MiB transfers byte-exact.
                    producer.finalize(&mut slab_ops);
                    producer_finalized = true;
                } else {
                    // A no-match baseline otherwise grows `literal_buf` to the
                    // complete file. Splitting here is protocol-equivalent and
                    // keeps the rolling window intact for the next slab.
                    producer.flush_pending_literal(&mut slab_ops);
                }
            } else {
                slab_ops.push(EngineDeltaOp::Literal(buf[..n].to_vec()));
            }
            self.append_streaming_delta_ops(
                slab_ops,
                &mut encoder,
                grammar,
                &mut wire_state,
                &mut payload,
            )?;

            // This write before the next source read is the causal #658
            // invariant: every generation becomes unreachable before another
            // 4 MiB slab enters memory. Mux frame boundaries are transparent to
            // the rsync application stream.
            if !declared_last_slab {
                if !payload.is_empty() {
                    self.write_slab_with_progress(
                        &payload,
                        sent_source_bytes,
                        total_source_bytes,
                        source_len,
                    )
                    .await?;
                    payload.clear();
                }
                sent_source_bytes = total_source_bytes;
                self.report_wire_progress(total_source_bytes, source_len);
            }
        }

        if !producer_finalized {
            if let Some(producer) = producer.as_mut() {
                let mut tail_ops = Vec::new();
                producer.finalize(&mut tail_ops);
                self.append_streaming_delta_ops(
                    tail_ops,
                    &mut encoder,
                    grammar,
                    &mut wire_state,
                    &mut payload,
                )?;
            }
        }

        if total_source_bytes != source_len {
            return Err(AerorsyncError::invalid_frame(format!(
                "send_delta_phase_streaming: declared source_len {source_len} != bytes read {total_source_bytes}"
            )));
        }
        // Same accounting as the bulk sender: the source is literal runs
        // plus matched blocks, each at its own length.
        self.session_stats.matched_bytes =
            total_source_bytes.saturating_sub(self.session_stats.literal_bytes);
        let file_checksum = file_hasher.finish();
        payload.extend_from_slice(delta_end_marker(grammar));
        payload.extend_from_slice(&file_checksum);
        self.write_slab_with_progress(&payload, sent_source_bytes, source_len, source_len)
            .await?;
        self.report_wire_progress(source_len, source_len);

        self.phase = AerorsyncSessionPhase::DeltaSent;
        Ok(())
    }

    /// Download path: drain delta stream bytes from MSG_DATA frames and
    /// run the fused decode→decompress→apply loop
    /// ([`Self::pump_delta_stream`]). The reconstructed bytes are stashed
    /// in `self.reconstructed` for the A4 adapter to flush to disk via
    /// temp+rename.
    ///
    /// `committed` stays `false` throughout: A2.3 download never writes
    /// to disk. A4 will flip committed when it opens the temp file.
    ///
    /// Phase transitions: `SumBlocksSent → DeltaReceiving → DeltaReceived`.
    async fn receive_delta_phase_single_file(
        &mut self,
        destination_data: &[u8],
        _adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::DeltaReceiving;

        // Stock rsync's sender frames every file transfer as
        // `write_ndx_and_attrs` (ndx + iflags) + `write_sum_head`
        // BEFORE the token stream (`sender.c::send_files`), mirroring
        // exactly what our upload `send_delta_phase_single_file` emits.
        // Consume that prefix with the same decoder the upload-receive
        // path uses (`read_signature_header`). Anything else in its
        // place (a leading `NDX_DONE`, a skip notice, a close before or
        // inside the header) is never an identical-baseline no-op: the
        // file was requested with `ITEM_TRANSFER`, so it fails pre-commit
        // and the transport falls back to classic SFTP.
        let seed = match self.read_signature_header(bridge).await {
            Ok(SignatureHeader::Transfer { head, .. }) => {
                self.check_download_echo(&head)?;
                std::mem::take(&mut self.sig_residual_after_header)
            }
            Ok(SignatureHeader::NoopDone) => {
                return Err(sender_refused_file_error("NDX_DONE before the header"));
            }
            Ok(SignatureHeader::Skipped { ndx, iflags }) => {
                return Err(sender_refused_file_error(format!(
                    "index {ndx} answered without ITEM_TRANSFER, iflags {iflags:#06x}"
                )));
            }
            Err(e) => {
                return Err(truncated_download_error(
                    e,
                    "delta download ended before the file data",
                ))
            }
        };

        // Fused loop over an in-memory baseline slice and a Vec sink:
        // same wire handling as the streaming twin, the only difference
        // is where the reconstructed bytes land.
        let mut baseline: &[u8] = destination_data;
        let mut sink = VecAsyncWriter::new();
        self.pump_delta_stream(&seed, &mut baseline, &mut sink, bridge)
            .await?;
        self.reconstructed = Some(sink.into_inner());
        Ok(())
    }

    /// P3-T01 W2.4: streaming sibling of [`receive_delta_phase_single_file`].
    /// Identical wire-handling loop (drain MSG_DATA frames through the
    /// fused [`Self::pump_delta_stream`]); the only difference is the
    /// apply sink: ops are applied via `apply_delta_streaming` against
    /// the caller-supplied baseline + caller-supplied writer.
    ///
    /// `committed` stays `false` throughout: the W2.5 caller flips its
    /// own `local_committed` flag on the first byte successfully written
    /// to the `StreamingAtomicWriter` temp.
    async fn receive_delta_phase_streaming(
        &mut self,
        baseline: &mut dyn BaselineSource,
        writer: &mut (dyn AsyncWrite + Send + Unpin),
        _adapter: &dyn DeltaEngineAdapter,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::DeltaReceiving;

        // Consume the sender's `write_ndx_and_attrs` + `write_sum_head`
        // prefix (ndx + iflags + sum_head) that precedes the token
        // stream. See `receive_delta_phase_single_file` for the full
        // rationale; this is the streaming sink twin.
        let seed = match self.read_signature_header(bridge).await {
            Ok(SignatureHeader::Transfer { head, .. }) => {
                self.check_download_echo(&head)?;
                std::mem::take(&mut self.sig_residual_after_header)
            }
            Ok(SignatureHeader::NoopDone) => {
                return Err(sender_refused_file_error("NDX_DONE before the header"));
            }
            Ok(SignatureHeader::Skipped { ndx, iflags }) => {
                return Err(sender_refused_file_error(format!(
                    "index {ndx} answered without ITEM_TRANSFER, iflags {iflags:#06x}"
                )));
            }
            Err(e) => {
                return Err(truncated_download_error(
                    e,
                    "delta download ended before the file data",
                ))
            }
        };

        self.pump_delta_stream(&seed, baseline, writer, bridge)
            .await
    }

    /// Fused decode→decompress→apply loop for ONE file's compressed
    /// delta stream (MRSYNC01 D-DL-QUAD, Design B). This is the
    /// cursor-based replacement for the old accumulate-then-reparse
    /// loop, which rescanned the whole buffered stream on every
    /// MSG_DATA frame and was quadratic in stream size.
    ///
    /// `seed` is whatever `read_signature_header` over-read past the
    /// sum_head (usually empty or the head of the first data frame).
    /// `baseline`/`writer` are the apply sinks: the bulk path passes an
    /// in-memory slice baseline + `VecAsyncWriter`; the streaming path
    /// passes the caller's `BaselineSource` + `AsyncWrite`.
    ///
    /// The sender already announced this file (the header was read), so
    /// any end of the stream before the checksum trailer is a
    /// truncation, including a clean EOF before the first token: it is
    /// returned as a plain transport failure, never as the
    /// identical-baseline no-op.
    ///
    /// On success: ops were applied in wire
    /// order through `apply_delta_streaming`, the whole-file checksum
    /// trailer was verified against the negotiated digest of the
    /// reconstructed bytes (a mismatch is a typed `RemoteError`,
    /// still fallback-eligible pre-commit, condition 4),
    /// `session_stats.copy_blocks`/`matched_bytes`,
    /// `received_file_checksum` and the progress/cancel cadence match
    /// the retired loop, bytes past the trailer were stashed into
    /// `summary_seed`, and the phase is `DeltaReceived`.
    ///
    /// Memory: the loop holds at most one wire record, one decompression
    /// staging buffer and one apply batch, whatever the file size. The
    /// signature table built before it, in the signature phase, is
    /// O(blocks) and is not part of this bound.
    ///
    /// Disk: the file list announced the file's size, and no write past
    /// it reaches `writer`. The transport layer still checks the final
    /// size, which is what catches a reconstruction that ended short.
    ///
    /// Wire-byte progress is still reported once per MSG_DATA frame
    /// (condition 9). `check_cancel` runs before every record, so a
    /// cancel requested while one record is being applied stops the
    /// remaining records of the same frame.
    async fn pump_delta_stream(
        &mut self,
        seed: &[u8],
        baseline: &mut dyn BaselineSource,
        writer: &mut (dyn AsyncWrite + Send + Unpin),
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        let sum_head_count = self.sent_sum_head.as_ref().map(|h| h.count);
        // CLAUDE-AV-B3-18: like the file-list checksum, the delta trailer
        // has no length prefix and must follow the negotiated winner.
        let checksum_kind = self.file_checksum_kind()?;
        let file_checksum_len = checksum_kind.wire_len();
        let block_size = self
            .sent_sum_head
            .as_ref()
            .map(|h| h.block_length as usize)
            .unwrap_or(0);
        if block_size == 0 {
            return Err(AerorsyncError::invalid_frame(
                "receive_delta_phase: block_size is zero (missing local sum_head)",
            ));
        }

        // The token grammar follows the negotiated compression: with
        // `none` the stock sender writes raw int32 tokens
        // (`simple_send_token`); every compressor, including the ones this
        // client cannot decode, uses the compressed grammar, so an
        // unsupported one still fails on its first literal with a named
        // error instead of a misparse.
        let compression = self.literal_compression();
        let grammar = match compression {
            LiteralCompression::None => DeltaStreamGrammar::Raw,
            _ => DeltaStreamGrammar::Compressed,
        };
        let mut decoder = DeltaStreamDecoder::new(grammar, file_checksum_len, sum_head_count);
        decoder.feed(seed);
        let mut literals = DeltaReceiveDecoder::new(compression);
        // A negative announced size bounds the output at zero; the
        // transport layer refuses such an entry anyway.
        let announced_size = self.file_list.first().map(|e| e.size.max(0) as u64);
        let mut hashing = HashingAsyncWriter {
            inner: writer,
            hasher: checksum_kind.streaming_hasher(),
            written: 0,
            limit: announced_size,
            limit_refused: false,
        };
        let mut copy_blocks: u64 = 0;
        let mut literal_bytes: u64 = 0;
        let phase_started = std::time::Instant::now();
        let mut wire_bytes = seed.len() as u64;

        'outer: loop {
            // Decode every complete record currently buffered and apply
            // its output right away, in bounded slices: a literal record
            // is decompressed step by step, never as a whole run. A
            // `DeltaTokenTruncated` tail stays inside the decoder until
            // the next feed.
            let mut finished = false;
            loop {
                self.check_cancel("receive_delta_phase")?;
                match decoder.next_op() {
                    Ok(Some(op)) => {
                        if let DeltaOp::CopyRun { run_length, .. } = op {
                            copy_blocks += u64::from(run_length);
                        }
                        literals.push(op)?;
                        apply_decoded_ops(
                            &mut literals,
                            baseline,
                            &mut hashing,
                            block_size,
                            &mut literal_bytes,
                        )
                        .await?;
                    }
                    Ok(None) => {
                        finished = true;
                        break;
                    }
                    Err(RealWireError::DeltaTokenTruncated { .. }) => break,
                    // Malformed / out-of-range / decompression failures
                    // are structural: fail now, no more frame pulls
                    // (condition 5).
                    Err(e) => return Err(map_realwire_error(e, "delta stream")),
                }
            }
            if finished {
                // Close the trailing literal run so its plaintext is
                // applied before the checksum compare.
                literals.finish();
                apply_decoded_ops(
                    &mut literals,
                    baseline,
                    &mut hashing,
                    block_size,
                    &mut literal_bytes,
                )
                .await?;
                break 'outer;
            }
            match self.next_data_frame(bridge).await {
                Ok(payload) => {
                    wire_bytes += payload.len() as u64;
                    decoder.feed(&payload);
                    // Fix A: report wire-byte download progress to the GUI sink
                    // (no-op without one). received_raw_bytes is the compressed
                    // delta on the wire; on a real delta hit it is fewer bytes
                    // than the file, so the bar under-fills and completes at
                    // reconstruction (the end card shows the delta savings).
                    let received = self.received_raw_bytes;
                    let total_hint = self
                        .file_list
                        .first()
                        .map(|e| e.size.max(0) as u64)
                        .unwrap_or(0);
                    self.report_wire_progress(received, total_hint);
                }
                Err(e) => {
                    return Err(truncated_download_error(
                        e,
                        "delta stream ended before the file checksum trailer",
                    ))
                }
            }
        }

        // The stream completed: stash the bytes the last frame carried
        // past the checksum trailer (interleaved NDX_DONE markers +
        // SummaryFrame), verify the reconstructed whole-file digest
        // against the trailer, and publish stats.
        let leftover = decoder.take_leftover();
        self.stash_post_delta_into_summary_seed(&leftover);
        self.received_file_checksum = Some(decoder.file_checksum().to_vec());
        let reconstructed_len = hashing.written;
        let announced = hashing.limit;
        let actual = hashing.into_digest();
        if actual.as_slice() != decoder.file_checksum() {
            // RemoteError, not InvalidFrame: the trailer is the SENDER's
            // claim about the file (rsync even signals a source read
            // error with an all-zero sum), so the fault reads as
            // remote-side. Pre-commit it still classifies as
            // AttemptClassicSftpFallback, which is exactly the outcome
            // the retired transport-layer verify produced through
            // `TransferError::Soft`: no AeroFTP behaviour change
            // (condition 4).
            let remote_name = self
                .file_list
                .first()
                .map(|e| e.path_lossy().into_owned())
                .unwrap_or_else(|| "<unknown>".to_string());
            return Err(AerorsyncError::new(
                AerorsyncErrorKind::RemoteError,
                format!(
                    "delta whole-file checksum mismatch for {remote_name} ({}): \
                     reconstructed digest differs from the sender trailer",
                    self.effective_checksum_algo().unwrap_or("unknown")
                ),
            ));
        }
        // A sender whose data ends short of the size the file list announced
        // (a longer one was refused while it wrote) does not get its file
        // committed, even with a trailer that matches what it sent: the same
        // rule as the tree path. Pre-commit, so the classic fallback reads
        // the file as it is now.
        if let Some(announced) = announced.filter(|&n| n != reconstructed_len) {
            let remote_name = self
                .file_list
                .first()
                .map(|e| e.path_lossy().into_owned())
                .unwrap_or_else(|| "<unknown>".to_string());
            return Err(AerorsyncError::new(
                AerorsyncErrorKind::RemoteError,
                format!(
                    "delta download of {remote_name} rebuilt {reconstructed_len} bytes, \
                     the file list announced {announced}"
                ),
            ));
        }
        // Counted as rsync counts what it reconstructs
        // (`receiver.c::receive_data`): every literal byte as plaintext
        // (`:327`), and every matched block at its own length, the last
        // one at the remainder (`:340-344`). The file is exactly those two
        // parts, so the matched share is what the literals leave.
        self.session_stats.copy_blocks = copy_blocks;
        self.session_stats.literal_bytes = literal_bytes;
        self.session_stats.matched_bytes = reconstructed_len.saturating_sub(literal_bytes);
        tracing::debug!(
            "aerorsync delta receive: wire_bytes={} copy_blocks={} matched_bytes={} \
             phase_ms={}",
            wire_bytes,
            copy_blocks,
            self.session_stats.matched_bytes,
            phase_started.elapsed().as_millis(),
        );
        self.phase = AerorsyncSessionPhase::DeltaReceived;
        Ok(())
    }

    /// Prepend the wire bytes the sender wrote AFTER the file checksum
    /// (the interleaved `NDX_DONE` markers + `SummaryFrame` + trailer)
    /// to `summary_seed`. They were pulled into the delta accumulator
    /// because they shared MSG_DATA frame(s) with the tail of the token
    /// stream; the sender then closed the channel, so `finish_session`
    /// must satisfy `drain_leading_ndx_done_download` /
    /// `receive_summary_phase` from this seed rather than the wire.
    fn stash_post_delta_into_summary_seed(&mut self, leftover: &[u8]) {
        if leftover.is_empty() {
            return;
        }
        let mut seeded = Vec::with_capacity(leftover.len() + self.summary_seed.len());
        seeded.extend_from_slice(leftover);
        seeded.extend_from_slice(&self.summary_seed);
        self.summary_seed = seeded;
    }

    /// Rebuild an `EngineSignatureBlock` vec from the driver's received
    /// `SumBlock` vec + `received_sum_head`. The strong bytes are zero-
    /// padded to 32 (engine API shape); only the first `checksum_length`
    /// bytes are ever consulted by the engine for matching.
    fn wire_sigs_to_engine(&self) -> Result<Vec<EngineSignatureBlock>, AerorsyncError> {
        let head = self.received_sum_head.as_ref().ok_or_else(|| {
            AerorsyncError::invalid_frame("wire_sigs_to_engine: no received sum_head")
        })?;
        let block_len = head.block_length as u32;
        let mut out = Vec::with_capacity(self.received_signatures.len());
        for (idx, wire) in self.received_signatures.iter().enumerate() {
            let mut strong = [0u8; 32];
            let take = wire.strong.len().min(32);
            strong[..take].copy_from_slice(&wire.strong[..take]);
            out.push(EngineSignatureBlock {
                index: idx as u32,
                rolling: wire.rolling,
                strong,
                strong_len: take as u8,
                block_len,
            });
        }
        Ok(out)
    }

    /// Convert wire delta ops into engine delta ops, decompressing
    /// literals session-wide when zstd is negotiated. CopyRuns expand
    /// 1:1 into `EngineDeltaOp::CopyBlock(index)` per block in the run.
    ///
    /// **S8j download-side**: stock rsync's `send_zstd_token`
    /// (token.c:678-776) flushes the zstd output buffer whenever it
    /// reaches `MAX_DATA_COUNT` and emits a fresh DEFLATED_DATA frame
    /// with the rest. A single logical literal can therefore arrive
    /// as N ≥ 1 consecutive `DeltaOp::Literal` wire records. We group
    /// those runs (any `DeltaOp::Literal` sequence uninterrupted by a
    /// `DeltaOp::CopyRun`), concatenate their compressed payloads, and
    /// feed ONE concatenated blob per run through the session-wide
    /// DCtx. Pre-S8j this helper assumed 1 wire Literal = 1 logical
    /// literal, which silently mis-scaled the engine plan whenever the
    /// server split (for anything > ~16 KiB of compressed payload).
    ///
    /// Test-only: the receive paths go through the fused
    /// [`Self::pump_delta_stream`]; this batch form stays as the oracle
    /// the equivalence tests compare it against.
    #[cfg(test)]
    fn delta_wire_to_engine_ops(
        &self,
        wire_ops: &[DeltaOp],
        compression: &LiteralCompression,
    ) -> Result<Vec<EngineDeltaOp>, AerorsyncError> {
        // Pass 1: coalesce consecutive DeltaOp::Literal chunks into
        // per-run blobs. Each run represents one logical literal; the
        // fragmentation across DEFLATED_DATA tokens is pure transport.
        let mut literal_run_blobs: Vec<Vec<u8>> = Vec::new();
        let mut current_run: Vec<u8> = Vec::new();
        for op in wire_ops {
            match op {
                DeltaOp::Literal { compressed_payload } => {
                    current_run.extend_from_slice(compressed_payload);
                }
                DeltaOp::CopyRun { .. } => {
                    if !current_run.is_empty() {
                        literal_run_blobs.push(std::mem::take(&mut current_run));
                    }
                }
            }
        }
        if !current_run.is_empty() {
            literal_run_blobs.push(current_run);
        }

        // Decompress each run through whichever codec the negotiation
        // actually picked. Only `None` leaves the wire bytes as the
        // literal; guessing that for every non-zstd peer is what used to
        // corrupt the reconstruction.
        let run_slices: Vec<&[u8]> = literal_run_blobs.iter().map(|b| b.as_slice()).collect();
        let raw_run_literals: Vec<Vec<u8>> = if run_slices.is_empty() {
            literal_run_blobs
        } else {
            match compression {
                LiteralCompression::Zstd => ZstdSessionDecoder::new()
                    .decompress_boundaries(&run_slices)
                    .map_err(|e| map_realwire_error(e, "zstd decompress delta literals"))?,
                LiteralCompression::Deflate => {
                    crate::aerorsync::real_wire::decompress_deflate_literal_stream_boundaries(
                        &run_slices,
                    )
                    .map_err(|e| map_realwire_error(e, "deflate decompress delta literals"))?
                }
                LiteralCompression::None => literal_run_blobs,
                LiteralCompression::Unsupported(name) => {
                    return Err(unsupported_compressor_error(name));
                }
            }
        };

        // Pass 2: emit engine ops in wire order. Consecutive wire
        // literals collapse into a single EngineDeltaOp::Literal
        // (pushed on the first of the run); subsequent literals in
        // the same run are folded silently. A CopyRun closes the
        // current literal run.
        let mut out = Vec::with_capacity(wire_ops.len());
        let mut run_idx: usize = 0;
        let mut in_literal_run = false;
        for op in wire_ops {
            match op {
                DeltaOp::Literal { .. } => {
                    if !in_literal_run {
                        out.push(EngineDeltaOp::Literal(raw_run_literals[run_idx].clone()));
                        run_idx += 1;
                        in_literal_run = true;
                    }
                }
                DeltaOp::CopyRun {
                    start_token_index,
                    run_length,
                } => {
                    in_literal_run = false;
                    for k in 0..*run_length {
                        let block_idx = i64::from(*start_token_index) + i64::from(k);
                        let Ok(block_idx) = u32::try_from(block_idx) else {
                            return Err(AerorsyncError::invalid_frame(format!(
                                "block index {block_idx} out of range in delta CopyRun"
                            )));
                        };
                        out.push(EngineDeltaOp::CopyBlock(block_idx));
                    }
                }
            }
        }
        Ok(out)
    }

    /// The single literal compressor the two peers actually agreed on,
    /// or `None` when the lists intersect nowhere.
    ///
    /// Same rule as [`Self::negotiated_checksum_algo`], and for the same
    /// reason: rsync's `compat.c::parse_negotiate_str` scores the peer's
    /// tokens by *our* priority order, which reduces to the first name in
    /// our advertisement that the peer also advertised.
    ///
    /// This was missing, and its absence is what broke every non-zstd
    /// peer. The old `zstd_negotiated` asked whether the peer's list
    /// *contained* zstd, which is not the same question as whether zstd
    /// *won*. Against a peer advertising `zlibx zlib none` the answer was
    /// "no zstd", the session concluded there was no compression at all,
    /// and the compressed literals were handed on as raw bytes. Nothing
    /// fails at the token layer when that happens: it surfaces much later
    /// as a reconstruction overshooting the file length. Measured against
    /// a WD NAS rsync on 2026-07-28: 262162 bytes rebuilt for a 262144
    /// byte file.
    pub fn negotiated_compression_algo(&self) -> Option<&str> {
        self.preamble_profile
            .compression_algos
            .split_whitespace()
            .find(|ours| {
                self.negotiated_compression_algos
                    .split_whitespace()
                    .any(|theirs| theirs == *ours)
            })
    }

    /// How the negotiated winner maps onto the codecs this client has.
    pub(super) fn literal_compression(&self) -> LiteralCompression {
        // `--new-compress` fixes zlibx on the command line; no list is
        // negotiated for compression then, whatever the peer's version.
        if self.argv_new_compress {
            return LiteralCompression::Deflate;
        }
        match self.negotiated_compression_algo() {
            Some("zstd") => LiteralCompression::Zstd,
            // Measured in both directions against upstream rsync 3.1.3:
            // the outer grammar is byte-identical to the zstd path and
            // the captured 4,218 compressed bytes inflate to the 4,200
            // literal bytes reported by stock `rsync --stats`.
            Some("zlibx") => LiteralCompression::Deflate,
            // Legacy `zlib` additionally runs matched block data through
            // the compressor history on both ends (`see_deflate_token`),
            // which this codec does not model. `lz4` has no codec here at
            // all. Both are named rather than silently treated as "no
            // compression", which is the failure this replaces.
            Some(other) if other != "none" => LiteralCompression::Unsupported(other.to_string()),
            // `none` won, or the peer skipped the negotiated strings
            // entirely (pre-3.2 servers that answer with an empty list):
            // literals ride raw.
            _ => LiteralCompression::None,
        }
    }

    /// [`check_sum_head_echo`] for the file this download asked for, against
    /// the sum_head it sent. With no sum_head sent there is nothing to
    /// match, and the delta read refuses the session itself (no block
    /// size).
    fn check_download_echo(&self, echo: &SumHead) -> Result<(), AerorsyncError> {
        match &self.sent_sum_head {
            Some(sent) => check_sum_head_echo("download", sent.count, sent.block_length, echo),
            None => Ok(()),
        }
    }

    /// The delta-token grammar of this session, in both directions: with
    /// `none` the stock peer writes and reads raw int32 tokens
    /// (`simple_send_token` / `simple_recv_token`); every compressor,
    /// including the ones this client cannot use, takes the compressed
    /// grammar, so an unsupported one still fails on its first literal
    /// with a named error instead of a misparse.
    pub(super) fn delta_stream_grammar(&self) -> DeltaStreamGrammar {
        match self.literal_compression() {
            LiteralCompression::None => DeltaStreamGrammar::Raw,
            _ => DeltaStreamGrammar::Compressed,
        }
    }

    /// A2.4 entry point: drain the server's `SummaryFrame`, populate
    /// `session_stats`, and shut the raw stream down cleanly. Call
    /// **after** `drive_upload` / `drive_download` have reached the
    /// post-delta stub frontier.
    ///
    /// Split from the main drive loop intentionally: the A4 adapter may
    /// want to decide between an eager finish (replicate classic rsync
    /// client UX) vs a deferred one (honour UI cancel during finish).
    /// Keeping the split explicit at the driver boundary avoids a hidden
    /// await that A4 couldn't interrupt cleanly.
    pub async fn finish_session(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        match self.finish_session_inner(bridge).await {
            Ok(()) => {
                self.phase = AerorsyncSessionPhase::Complete;
                Ok(())
            }
            // The file is in its place, whatever became of the session.
            Err(e) if self.file_confirmed() => {
                self.upload_proof = Some(UploadProof::Confirmed);
                self.upload_remark.get_or_insert(e.detail);
                self.session_stats.bytes_sent = self.sent_data_bytes;
                self.session_stats.bytes_received = self.received_raw_bytes;
                self.close_stream().await;
                self.phase = AerorsyncSessionPhase::Complete;
                Ok(())
            }
            Err(e) => Err(self.failed(e).await),
        }
    }

    async fn finish_session_inner(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        // S8j dispatch by session role.
        //
        // - `Some(Receiver)` → real download against rsync 3.2.7: drain
        //   exactly `PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD` leading
        //   NDX_DONE markers, then decode the SummaryFrame from the
        //   residual.
        // - `Some(Sender)` → real upload (A7 lane 3 scope). Upload-side
        //   finish is wired in S8j.3+; legacy receive semantics stay
        //   here for now to keep the A2.4 mock upload tests working.
        // - `None` → legacy mock test that drove `finish_session`
        //   directly on a synthesised inbound buffer without entering
        //   `drive_*_inner`. Skip the drain entirely: the mock inbound
        //   never contains leading NDX_DONE bytes and the peek-based
        //   heuristic of the drain would misread a varlong value of 0
        //   as a marker.
        match self.session_role {
            Some(SessionRole::Receiver) => {
                // Download against real rsync: drain the 3 leading
                // NDX_DONE markers, decode the summary the server
                // emitted, send our own NDX_DONE ACK, and consume the
                // trailing marker rsync echoes back.
                self.drain_leading_ndx_done_download(bridge).await?;
                self.receive_summary_phase(bridge).await?;
                self.emit_ndx_done_marker().await?;
                self.read_trailing_ndx_done(bridge).await?;
                self.check_remote_end().await?;
            }
            Some(SessionRole::Sender) => {
                match self.remote_command_flavor {
                    RemoteCommandFlavor::WrapperParity => {
                        self.finish_stock_rsync_sender_tail(bridge).await?;
                        self.check_upload_end().await?;
                    }
                    RemoteCommandFlavor::AerorsyncServe => {
                        // Dev helper compatibility: aerorsync_serve
                        // still consumes the legacy NDX_DONE +
                        // SummaryFrame tail.
                        self.emit_summary_phase().await?;
                        self.read_trailing_ndx_done(bridge).await?;
                        self.session_stats.bytes_sent = self.sent_data_bytes;
                        self.session_stats.bytes_received = self.received_raw_bytes;
                    }
                }
            }
            None => {
                // U-10: every public `drive_*` entry point sets
                // `session_role` before `open_raw_stream_internal`, so
                // reaching `finish_session` with `session_role = None`
                // means a caller skipped the drive loop entirely. Refuse
                // the call with an explicit illegal-state error instead
                // of silently running receive semantics: that path used
                // to mask wrong-role bugs in mock tests.
                return Err(AerorsyncError::new(
                    AerorsyncErrorKind::IllegalStateTransition,
                    "finish_session called without a session_role: invoke drive_upload*/drive_download* first",
                ));
            }
        }
        self.shutdown_raw_stream().await?;
        Ok(())
    }

    // --- S8j NDX_DONE drain (download direction) -------------------------

    /// Pull MSG_DATA frames until we have accumulated at least
    /// `PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD` bytes, verify that the
    /// first `N` of them are `0x00` (NDX_DONE markers), drop them, and
    /// stash the remainder into `summary_seed` for
    /// `receive_summary_phase` to prepend.
    ///
    /// Empty-drain policy: tests that synthesise a clean `SummaryFrame`
    /// with NO leading markers (all A2.4 mock tests as written) MUST
    /// keep working. We detect that case by a peek at the first byte
    ///: if it is not `0x00`, the drain is a no-op and the summary
    /// decoder sees the data unchanged.
    async fn drain_leading_ndx_done_download(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        let want = PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD;
        let mut buf: Vec<u8> = std::mem::take(&mut self.summary_seed);
        if buf.is_empty() {
            // Pull at least one frame to peek.
            let first = self.next_data_frame(bridge).await?;
            buf.extend_from_slice(&first);
        }

        // Empty-drain: if the first byte is not NDX_DONE, rsync did not
        // emit leading markers on this profile (synthesised mocks). Pass
        // the whole payload through to the summary decoder as-is.
        if buf.first().copied() != Some(0x00) {
            self.summary_seed = buf;
            return Ok(());
        }

        // Pull more frames until we can cover `want` leading bytes AND
        // verify they are all `0x00`.
        while buf.len() < want {
            let more = self.next_data_frame(bridge).await?;
            buf.extend_from_slice(&more);
        }
        for (i, b) in buf.iter().take(want).enumerate() {
            if *b != 0x00 {
                return Err(AerorsyncError::invalid_frame(format!(
                    "expected {want} leading NDX_DONE markers before SummaryFrame, \
                     found non-zero byte 0x{b:02X} at offset {i}"
                )));
            }
        }
        // Drop the drained markers, keep the residual.
        buf.drain(..want);
        self.summary_seed = buf;
        Ok(())
    }

    // --- A2.4 summary phase + shutdown ----------------------------------

    /// Read the `SummaryFrame` from the data stream, populate
    /// `received_summary` + `session_stats`, and advance phase.
    ///
    /// S8j: preloads the decode buffer from `summary_seed`, which the
    /// `drain_leading_ndx_done_download` helper populates after
    /// dropping the leading `NDX_DONE` markers rsync 3.2.7 interleaves
    /// between the file-csum and the summary on the server→client
    /// stream (see `main.c::read_final_goodbye`).
    pub(super) async fn receive_summary_phase(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::SummaryReceiving;
        let mut buf: Vec<u8> = std::mem::take(&mut self.summary_seed);
        let protocol = self.protocol_version;
        loop {
            self.check_cancel("receive_summary_phase")?;
            if !buf.is_empty() {
                match decode_summary_frame(&buf, protocol) {
                    Ok((frame, consumed)) => {
                        buf.drain(..consumed);
                        // The frame counts from the remote sender's side:
                        // what it read is what this side sent. rsync's own
                        // receiver swaps the two fields the same way
                        // (`main.c::handle_stats`). `received_summary` keeps
                        // the frame as it came.
                        self.session_stats.bytes_sent = frame.total_read.max(0) as u64;
                        self.session_stats.bytes_received = frame.total_written.max(0) as u64;
                        self.received_summary = Some(frame);
                        self.phase = AerorsyncSessionPhase::SummaryReceived;
                        return Ok(());
                    }
                    Err(RealWireError::TruncatedBuffer { .. })
                    | Err(RealWireError::DeltaTokenTruncated { .. }) => {
                        // need more bytes
                    }
                    Err(other) => {
                        return Err(map_realwire_error(other, "summary frame"));
                    }
                }
            }
            let payload = self.next_data_frame(bridge).await?;
            buf.extend_from_slice(&payload);
        }
    }

    /// Tear the raw stream down cleanly. Advances phase to `Complete`.
    ///
    /// Best-effort: this is the last step of a session whose data and
    /// summary have already been fully transferred and verified. On a
    /// download the rsync sender (the server) closes the channel first,
    /// so by the time we send EOF the raw worker has often already
    /// exited; that surfaces as a `TransportFailure` ("worker dropped
    /// shutdown reply" / "channel closed"). Treating a teardown failure
    /// as fatal here would fail an otherwise byte-perfect transfer.
    /// Mirrors `read_trailing_ndx_done`'s clean-EOF tolerance and
    /// rsync's own courtesy-only connection teardown.
    async fn shutdown_raw_stream(&mut self) -> Result<(), AerorsyncError> {
        if let Some(mut stream) = self.stream.take() {
            if let Err(e) = stream.shutdown().await {
                if e.kind == AerorsyncErrorKind::TransportFailure {
                    tracing::debug!(
                        "shutdown_raw_stream: peer closed before teardown ({})",
                        e.detail
                    );
                } else {
                    self.phase = AerorsyncSessionPhase::Complete;
                    return Err(e);
                }
            }
        }
        self.phase = AerorsyncSessionPhase::Complete;
        Ok(())
    }

    // --- S8j upload finish helpers ---------------------------------------

    /// Write a single `NDX_DONE` marker (1 byte `0x00`) wrapped in a
    /// MSG_DATA mux frame. `write_data_frame` enforces the wrapping.
    pub(super) async fn emit_ndx_done_marker(&mut self) -> Result<(), AerorsyncError> {
        self.write_data_frame(&[0x00]).await
    }

    /// Finish an upload against stock `rsync --server` while this client
    /// is the sender. Replicates the exact sender-side tail of
    /// `sender.c::send_files` + `main.c::client_run`:
    ///
    /// 1. `sender_phase_loop`: read-then-echo ping-pong with the
    ///    generator's phase markers. For `max_phase = 2` (proto >= 29)
    ///    the generator writes three NDX_DONE triggers on the socket
    ///    (lines 2337, 2366, 2370); the sender echoes the first two and
    ///    breaks on the third (sender.c:232-258).
    /// 2. Final `write_ndx(NDX_DONE)` after the loop (sender.c:462).
    /// 3. `handle_stats(-1)` client-sender branch: no socket writes
    ///    (main.c:325-358 early-returns when !am_server).
    /// 4. `read_final_goodbye` (proto >= 31): read the generator's 4th
    ///    NDX_DONE (generator.c:2376), write the sender-branch ACK
    ///    (main.c:889), read the parent-generator's final NDX_DONE
    ///    (main.c:1121).
    ///
    /// Outbound total on the app stream: 4 NDX_DONE markers.
    /// Inbound total on the app stream: 5 NDX_DONE markers.
    /// Matches the frozen upload capture exactly.
    async fn finish_stock_rsync_sender_tail(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::SummaryReceiving;
        // (1) phase loop with ping-pong echoes
        self.sender_phase_loop(bridge).await?;
        // (2) sender.c:462: final NDX_DONE once the phase loop breaks
        self.emit_ndx_done_marker().await?;
        // (3) handle_stats(-1): intentional no-op for the client sender
        // (4) read_final_goodbye + proto-31 ACK
        self.read_final_goodbye_marker(bridge).await?;
        self.received_summary = None;
        self.session_stats.bytes_sent = self.sent_data_bytes;
        self.session_stats.bytes_received = self.received_raw_bytes;
        self.phase = AerorsyncSessionPhase::SummaryReceived;
        Ok(())
    }

    /// Ping-pong phase loop mirroring `sender.c::send_files` lines
    /// 225-258. For each generator phase trigger we read from the wire,
    /// we either echo NDX_DONE (phase advance not yet past max) or
    /// break out of the loop (phase > max_phase). The final post-loop
    /// NDX_DONE (sender.c:462) is emitted by the caller.
    ///
    /// For proto >= 29 `max_phase = 2`: the loop reads 3 NDX_DONE
    /// triggers and writes 2 echoes. This ordering matters against
    /// stock `rsync --server`: the generator coordinates with its
    /// receiver child via internal `msgdone_cnt` increments that only
    /// happen after the sender's echo reaches the receiver. A
    /// fire-and-forget burst of NDX_DONEs (the pre-fix behaviour)
    /// racewith the generator's phase bookkeeping and left the
    /// receiver child stuck in `read_final_goodbye` long enough for
    /// the generator to see EOF on its error pipe (exit 12).
    async fn sender_phase_loop(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        let max_phase: i32 = if self.protocol_version >= 29 { 2 } else { 1 };
        let mut phase: i32 = self.sender_phase_markers_seen;
        loop {
            self.check_cancel("sender_phase_loop")?;
            let Some(()) = self
                .try_read_ndx_done_marker(bridge, "sender_phase_loop: phase trigger")
                .await?
            else {
                return Err(AerorsyncError::invalid_frame(
                    "sender_phase_loop: remote closed before all phase markers",
                ));
            };
            phase += 1;
            self.sender_phase_markers_seen = phase;
            if phase > max_phase {
                break;
            }
            // sender.c:256: echo NDX_DONE back to advance the receiver's phase loop
            self.emit_ndx_done_marker().await?;
        }
        Ok(())
    }

    async fn read_final_goodbye_marker(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        let Some(()) = self
            .try_read_ndx_done_marker(bridge, "read_final_goodbye first marker")
            .await?
        else {
            return Ok(());
        };

        if self.protocol_version >= 31 {
            self.emit_ndx_done_marker().await?;
            let Some(()) = self
                .try_read_ndx_done_marker(bridge, "read_final_goodbye final marker")
                .await?
            else {
                return Ok(());
            };
        }
        self.clean_goodbye = true;
        Ok(())
    }

    async fn try_read_ndx_done_marker(
        &mut self,
        bridge: &mut dyn EventSink,
        context: &'static str,
    ) -> Result<Option<()>, AerorsyncError> {
        loop {
            if let Some(&b) = self.summary_seed.first() {
                self.summary_seed.drain(..1);
                if b != 0x00 {
                    return Err(AerorsyncError::invalid_frame(format!(
                        "{context}: expected NDX_DONE (0x00), got 0x{b:02X}"
                    )));
                }
                return Ok(Some(()));
            }

            match self.next_data_frame(bridge).await {
                Ok(bytes) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    self.summary_seed.extend_from_slice(&bytes);
                }
                Err(e) if e.kind == AerorsyncErrorKind::TransportFailure => return Err(e),
                Err(e) => return Err(e),
            }
        }
    }

    /// Emit the end-of-session `NDX_DONE` + `SummaryFrame` pair that
    /// rsync 3.2.7 expects from the **sender** (client in upload mode)
    /// after the delta stream and its file-level checksum trailer.
    ///
    /// Wire layout (matches `main.c::read_final_goodbye` + `handle_stats`):
    /// ```text
    ///   [0x00]                                  // NDX_DONE marker
    ///   encode_summary_frame(frame, 31)        // 5 × varlong(_, _, 3)
    /// ```
    /// Both chunks go out in a single MSG_DATA frame for wire economy;
    /// rsync's mux layer accepts either bundled or split.
    ///
    /// Field population:
    /// - `total_read` = `self.received_raw_bytes` (bytes consumed from
    ///   the remote via `next_data_frame`, incl. signatures).
    /// - `total_written` = `self.sent_data_bytes` (bytes written via
    ///   `write_data_frame`, incl. file list, signatures echo, delta).
    /// - `total_size` = size of the first entry in `self.file_list`
    ///   (single-file prototype scope).
    /// - `flist_buildtime` / `flist_xfertime` = `Some(0)`. Rsync's
    ///   `handle_stats` treats these as informational (never validated
    ///   as `> 0`); a future S8k will wire actual `Instant` measurement
    ///   if lane 3 telemetry shows the zeros are surprising.
    async fn emit_summary_phase(&mut self) -> Result<(), AerorsyncError> {
        self.phase = AerorsyncSessionPhase::SummaryReceiving;
        let total_size = self.file_list.first().map(|e| e.size).unwrap_or(0);
        // `SummaryFrame` snapshots the counters as of the moment the
        // client decided to announce them: matching rsync 3.2.7's
        // `handle_stats`, which reads `stats.total_written` before
        // emitting the summary itself (so the reported number does NOT
        // include the summary bytes being written).
        let frame = SummaryFrame {
            total_read: self.received_raw_bytes as i64,
            total_written: self.sent_data_bytes as i64,
            total_size,
            flist_buildtime: Some(0),
            flist_xfertime: Some(0),
        };
        let mut payload = Vec::with_capacity(1 + 9 * 5);
        payload.push(0x00); // NDX_DONE
        payload.extend_from_slice(&encode_summary_frame(&frame, self.protocol_version));
        self.write_data_frame(&payload).await?;
        // `session_stats` is a post-emit aggregate: it DOES include the
        // summary bytes we just wrote, so downstream consumers see the
        // actual wire-level totals for the session.
        self.session_stats.bytes_sent = self.sent_data_bytes;
        self.session_stats.bytes_received = self.received_raw_bytes;
        self.received_summary = Some(frame);
        self.phase = AerorsyncSessionPhase::SummaryReceived;
        Ok(())
    }

    /// Read the final `NDX_DONE` (1 byte `0x00`) the rsync receiver
    /// writes back in `read_final_goodbye` line 887 after consuming
    /// the sender's `NDX_DONE + SummaryFrame`.
    ///
    /// Any `TransportFailure` here is accepted as the end of the session,
    /// not only a clean EOF: a dirty close, a partial final frame or an
    /// SSH error included. This is deliberate: it runs only at the end
    /// of the session, after the file data and the session summary were
    /// exchanged (on a single-file download, after the trailer checksum
    /// and the summary were verified), so it never accepts file bytes.
    /// Some servers close the channel before the marker flushes (WD
    /// MyCloud, proto 31, see `delta_transport_impl::do_download`), and
    /// the SSH worker does not always report such a close as clean.
    /// Narrowing this to `is_clean_transport_eof` would turn those
    /// verified transfers into failures (Codex L2 3528 minor, kept as is).
    pub(super) async fn read_trailing_ndx_done(
        &mut self,
        bridge: &mut dyn EventSink,
    ) -> Result<(), AerorsyncError> {
        // Best-effort read: if the stream is already closed, or the
        // next frame is empty, treat the session as complete.
        match self.next_data_frame(bridge).await {
            Ok(bytes) => {
                if let Some(&b) = bytes.first() {
                    if b != 0x00 {
                        return Err(AerorsyncError::invalid_frame(format!(
                            "expected trailing NDX_DONE (0x00), got 0x{b:02X}"
                        )));
                    }
                }
                // bytes.is_empty() is valid too: nothing to check.
                Ok(())
            }
            Err(e) if e.kind == AerorsyncErrorKind::TransportFailure => {
                // EOF is an acceptable end of a clean rsync session.
                tracing::debug!(
                    "read_trailing_ndx_done: remote closed before trailing marker ({})",
                    e.detail
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    pub(super) fn check_cancel(&self, op: &'static str) -> Result<(), AerorsyncError> {
        if self.cancel_handle.requested() {
            Err(AerorsyncError::cancelled(format!(
                "driver cancelled before {op}"
            )))
        } else {
            Ok(())
        }
    }

    // --- A2.0 preamble helpers preserved for regression pins ---
    //
    // These operate on in-memory buffers rather than the transport. They
    // were the A2.0 surface; A2.1 keeps them as-is so the existing
    // frozen-oracle pins and round-trip tests do not regress. The
    // production drive loop uses `perform_preamble_exchange` instead.

    #[allow(dead_code)] // A2.0 surface kept for frozen-oracle pins
    #[allow(clippy::unused_async)] // kept async for API symmetry with A2.0
    async fn send_client_preamble(
        &mut self,
        sink: &mut Vec<u8>,
        protocol_version: u32,
        checksum_algos: &str,
        compression_algos: &str,
    ) -> Result<(), AerorsyncError> {
        let preamble = ClientPreamble {
            protocol_version,
            checksum_algos: checksum_algos.to_string(),
            compression_algos: compression_algos.to_string(),
            consumed: 0,
        };
        let bytes = encode_client_preamble(&preamble);
        sink.extend_from_slice(&bytes);
        self.phase = AerorsyncSessionPhase::ServerPreambleSent;
        Ok(())
    }

    #[allow(dead_code)] // A2.0 surface kept for frozen-oracle pins
    #[allow(clippy::unused_async)]
    async fn receive_server_preamble(&mut self, source: &[u8]) -> Result<usize, AerorsyncError> {
        let preamble = decode_server_preamble(source).map_err(|e| {
            self.phase = AerorsyncSessionPhase::Failed;
            map_realwire_error(e, "server preamble")
        })?;
        self.protocol_version = preamble.protocol_version;
        self.compat_flags = preamble.compat_flags;
        self.peer_negotiates_strings = Some(preamble.compat_flags & CF_VARINT_FLIST_FLAGS != 0);
        self.checksum_seed = preamble.checksum_seed;
        self.negotiated_checksum_algos = preamble.checksum_algos;
        self.negotiated_compression_algos = preamble.compression_algos;
        self.phase = AerorsyncSessionPhase::ClientPreambleRecvd;
        Ok(preamble.consumed)
    }
}

/// A compressor we advertise but cannot drive is a **negotiation** outcome,
/// not a malformed frame.
///
/// The distinction decides what the user gets. `InvalidFrame` is classified
/// as a hard error on purpose - it means our own code or the peer produced
/// something illegal, and silently retrying would hide a bug. This is the
/// other case: the wire was perfectly well formed, the two peers simply
/// agreed on something this client has no codec for, and the classic rsync
/// wrapper may well handle the same endpoint. `NegotiationFailed` routes it
/// to `AttemptClassicSftpFallback`.
fn unsupported_compressor_error(chosen: &str) -> AerorsyncError {
    AerorsyncError::new(
        AerorsyncErrorKind::NegotiationFailed,
        format!(
            "negotiation chose literal compressor {chosen:?}, which this client does not \
             implement; falling back"
        ),
    )
}

/// A checksum name we cannot drive is a **negotiation** outcome, not a
/// malformed frame. Same pre-commit fallback semantics as
/// [`unsupported_compressor_error`].
fn unsupported_checksum_error(chosen: &str) -> AerorsyncError {
    AerorsyncError::new(
        AerorsyncErrorKind::NegotiationFailed,
        format!(
            "negotiation chose file checksum {chosen:?}, which this client does not \
             implement; falling back"
        ),
    )
}

/// The sender echoes the sum_head of the request it answers (`sender.c`
/// `write_sum_head` after `read_sum_head`): an echo naming another block
/// count or block length is a stream error, so the copy tokens are only
/// ever checked against the table this client signed. Shared by the
/// single-file download and the tree download; `context` names which one
/// in the error.
pub(crate) fn check_sum_head_echo(
    context: &str,
    count: i32,
    block_length: i32,
    echo: &SumHead,
) -> Result<(), AerorsyncError> {
    if echo.count != count {
        return Err(AerorsyncError::invalid_frame(format!(
            "{context} sum_head echo has {} blocks, the request signed {count}",
            echo.count
        )));
    }
    if echo.block_length != block_length {
        return Err(AerorsyncError::invalid_frame(format!(
            "{context} sum_head echo has block length {}, the request signed {block_length}",
            echo.block_length
        )));
    }
    Ok(())
}

/// The wire op for the engine's copy of block `idx`, checked against
/// `block_count`, the blocks of the signature the receiver sent: a block
/// past it, or one no int32 token can carry, is an engine fault reported
/// as such instead of a token the receiver would misread.
fn copy_block_op(idx: u32, block_count: i32) -> Result<DeltaOp, AerorsyncError> {
    match i32::try_from(idx) {
        Ok(index) if index < block_count => Ok(DeltaOp::CopyRun {
            start_token_index: index,
            run_length: 1,
        }),
        _ => Err(AerorsyncError::invalid_frame(format!(
            "delta plan copies block {idx}, outside the {block_count} block(s) of the receiver's signature"
        ))),
    }
}

pub(super) fn map_realwire_error(err: RealWireError, context: &'static str) -> AerorsyncError {
    AerorsyncError::new(
        AerorsyncErrorKind::InvalidFrame,
        format!("{context}: {err}"),
    )
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aerorsync::engine_adapter::{
        CurrentDeltaSyncBridge, DeltaEngineAdapter, EngineDeltaOp, EngineDeltaPlan,
        EngineSignatureBlock,
    };
    use crate::aerorsync::events::{classify_oob_frame, CollectingSink};
    use crate::aerorsync::fixtures::RealRsyncBaselineByteTranscript;
    use crate::aerorsync::mock::{
        MockRemoteShellTransport, MockTransportConfig, OpenRawStreamBehavior,
    };
    use crate::aerorsync::real_wire::{
        decode_client_preamble, decode_delta_stream_in, encode_client_preamble,
        encode_delta_stream, encode_file_list_entry, encode_server_preamble, reassemble_msg_data,
        ClientPreamble, ServerPreamble, MAXPATHLEN, MAX_DELTA_LITERAL_LEN, RAW_LITERAL_CHUNK,
    };

    /// The strong-sum length of a small basis, rsync's `SHORT_SUM_LENGTH`:
    /// what the frozen oracle's 256 KiB profile carries.
    const SMALL_BASIS_S2LENGTH: i32 = 2;

    /// Mock adapter used by A2.2/A2.3 tests. Returns a configurable
    /// block size, pre-fabricated signatures, and a pre-canned delta
    /// plan. `apply_delta` returns the destination data with `literal`
    /// bytes interleaved at the start (simple deterministic output).
    #[derive(Default)]
    struct MockSigAdapter {
        block_size: Option<usize>,
        signatures: Vec<EngineSignatureBlock>,
        upload_plan_ops: Vec<EngineDeltaOp>,
        upload_savings_ratio: f64,
        upload_should_use_delta: bool,
    }

    impl MockSigAdapter {
        fn with_fixed_signatures(block_size: usize, signatures: Vec<EngineSignatureBlock>) -> Self {
            Self {
                block_size: Some(block_size),
                signatures,
                upload_plan_ops: Vec::new(),
                upload_savings_ratio: 1.0,
                upload_should_use_delta: false,
            }
        }

        fn with_upload_plan(mut self, ops: Vec<EngineDeltaOp>) -> Self {
            self.upload_plan_ops = ops;
            self.upload_should_use_delta = true;
            self.upload_savings_ratio = 0.5;
            self
        }
    }

    impl DeltaEngineAdapter for MockSigAdapter {
        fn compute_block_size(&self, _file_size: u64) -> usize {
            self.block_size.unwrap_or(1024)
        }
        fn build_signatures(
            &self,
            _destination_data: &[u8],
            _block_size: usize,
        ) -> Vec<EngineSignatureBlock> {
            self.signatures.clone()
        }
        fn compute_delta(
            &self,
            _source_data: &[u8],
            _destination_signatures: &[EngineSignatureBlock],
            _block_size: usize,
        ) -> EngineDeltaPlan {
            let literal_bytes: u64 = self
                .upload_plan_ops
                .iter()
                .map(|op| match op {
                    EngineDeltaOp::Literal(b) => b.len() as u64,
                    EngineDeltaOp::CopyBlock(_) => 0,
                })
                .sum();
            let copy_blocks: u32 = self
                .upload_plan_ops
                .iter()
                .filter(|op| matches!(op, EngineDeltaOp::CopyBlock(_)))
                .count() as u32;
            EngineDeltaPlan {
                ops: self.upload_plan_ops.clone(),
                copy_blocks,
                literal_bytes,
                total_delta_bytes: literal_bytes,
                savings_ratio: self.upload_savings_ratio,
                should_use_delta: self.upload_should_use_delta,
            }
        }
        fn apply_delta(
            &self,
            destination_data: &[u8],
            ops: &[EngineDeltaOp],
            block_size: usize,
        ) -> Result<Vec<u8>, String> {
            // Simple deterministic reconstructor: literal bytes verbatim;
            // CopyBlock(idx) → destination_data[idx*bs..(idx+1)*bs].
            let mut out: Vec<u8> = Vec::new();
            for op in ops {
                match op {
                    EngineDeltaOp::Literal(raw) => out.extend_from_slice(raw),
                    EngineDeltaOp::CopyBlock(idx) => {
                        let start = (*idx as usize) * block_size;
                        let end = (start + block_size).min(destination_data.len());
                        if start >= destination_data.len() {
                            return Err(format!(
                                "CopyBlock idx {idx} out of bounds for destination len {}",
                                destination_data.len()
                            ));
                        }
                        out.extend_from_slice(&destination_data[start..end]);
                    }
                }
            }
            Ok(out)
        }
    }

    /// Build a synthetic server signature-phase payload (bytes as they
    /// appear inside one or more `MSG_DATA` frames before mux-wrapping).
    /// The caller decides the chunking.
    fn build_sig_phase_payload(
        ndx: i32,
        iflags: u16,
        head: &SumHead,
        blocks: &[SumBlock],
    ) -> Vec<u8> {
        use crate::aerorsync::real_wire::{
            encode_item_flags, encode_ndx, encode_sum_block, encode_sum_head, NdxState,
        };
        let mut st = NdxState::new();
        let mut out = Vec::new();
        out.extend_from_slice(&encode_ndx(ndx, &mut st));
        out.extend_from_slice(&encode_item_flags(iflags));
        out.extend_from_slice(&encode_sum_head(head));
        for b in blocks {
            out.extend_from_slice(&encode_sum_block(b));
        }
        out
    }

    /// The `write_ndx_and_attrs` + `write_sum_head` prefix every stock
    /// rsync sender emits before the token stream on a download
    /// (`sender.c::send_files`). The driver consumes it via
    /// `read_signature_header`. The sender echoes the sum_head it read,
    /// so the fixture names the block count and block length the test's
    /// adapter signs: the driver refuses any other echo
    /// ([`check_sum_head_echo`]).
    fn download_sender_prefix(count: i32, block_length: i32) -> Vec<u8> {
        build_sig_phase_payload(
            A2_2_FIRST_FILE_NDX,
            A2_2_DOWNLOAD_IFLAGS,
            &SumHead {
                count,
                block_length,
                checksum_length: 2,
                remainder_length: 0,
            },
            &[],
        )
    }

    /// Inbound of a single-file download whose sender answers the
    /// requested index with `iflags = 0`: the file is named, never sent.
    /// The answer is followed by what a real sender writes next (the
    /// phase markers and the summary), so a driver that mistook it for a
    /// transfer would find bytes to read instead of a dry transport.
    fn download_inbound_answered_without_item_transfer() -> Vec<u8> {
        use crate::aerorsync::real_wire::{encode_item_flags, encode_ndx, NdxState};

        let opts = FileListDecodeOptions {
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);

        let mut answer = encode_ndx(A2_2_FIRST_FILE_NDX, &mut NdxState::new());
        answer.extend_from_slice(&encode_item_flags(0x0000));
        answer.extend_from_slice(&[0x00; PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD]);
        answer.extend_from_slice(&build_summary_frame_bytes(31));

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &answer));
        inbound
    }

    fn make_sig_block(rolling: u32, strong_first_byte: u8, s2length: usize) -> SumBlock {
        SumBlock {
            rolling,
            strong: vec![strong_first_byte; s2length],
        }
    }

    fn make_engine_sig(
        index: u32,
        rolling: u32,
        strong_first_byte: u8,
        block_len: u32,
    ) -> EngineSignatureBlock {
        let mut strong = [0u8; 32];
        for b in strong.iter_mut().take(32) {
            *b = strong_first_byte;
        }
        EngineSignatureBlock {
            index,
            rolling,
            strong,
            strong_len: 32,
            block_len,
        }
    }
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // ---- helpers ---------------------------------------------------------

    fn mock_transport() -> MockRemoteShellTransport {
        MockRemoteShellTransport::new(MockTransportConfig::healthy_upload())
    }

    fn mock_transport_with_raw_inbound(inbound: Vec<u8>) -> MockRemoteShellTransport {
        let cfg = MockTransportConfig::healthy_upload().with_raw_inbound(inbound);
        MockRemoteShellTransport::new(cfg)
    }

    /// A frozen legacy-peer capture (`capture/artifacts_real/frozen/legacy-peer`).
    fn legacy_peer_capture(rel: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(crate::aerorsync::fixtures::REAL_RSYNC_FROZEN_TRANSCRIPT_REL)
            .join("legacy-peer")
            .join(rel);
        std::fs::read(&path).unwrap_or_else(|e| {
            panic!("frozen legacy-peer capture {} missing: {e}", path.display())
        })
    }

    /// Run `open_and_negotiate` against `inbound`; return the driver, the
    /// bytes the client wrote on the last stream and the last argv.
    async fn negotiate_against(
        inbound: Vec<u8>,
        spec: RemoteCommandSpec,
    ) -> (
        AerorsyncDriver<MockRemoteShellTransport>,
        Result<(), AerorsyncError>,
        Vec<u8>,
        Vec<String>,
    ) {
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let last_exec = transport.last_exec.clone();
        let mut d = make_driver(transport);
        let res = d.open_and_negotiate(&spec).await;
        let outbound = last_raw_outbound
            .lock()
            .unwrap()
            .as_ref()
            .map(|buf| buf.lock().unwrap().clone())
            .unwrap_or_default();
        let argv = last_exec
            .lock()
            .unwrap()
            .as_ref()
            .map(|req| req.args.clone())
            .unwrap_or_default();
        (d, res, outbound, argv)
    }

    fn make_driver(
        transport: MockRemoteShellTransport,
    ) -> AerorsyncDriver<MockRemoteShellTransport> {
        AerorsyncDriver::new(transport, CancelHandle::inert())
    }

    // ---------------------------------------------------------------------
    // X.2b: placement and gating of the out-of-band xattr datum section.
    //
    // The section is unreachable in a real transfer today (nothing
    // negotiates `-X`), so these tests are the only thing standing between
    // the measured placement and a future session guessing at it.
    // ---------------------------------------------------------------------

    /// Driver primed as if the signature phase had just handed us the
    /// peer's per-file header, carrying `iflags`, with `entry` as the
    /// single file-list entry we sent.
    fn driver_primed_for_delta(
        negotiated_xattrs: bool,
        iflags: u16,
        xattrs: Option<Vec<crate::aerorsync::real_wire::XattrPair>>,
    ) -> AerorsyncDriver<MockRemoteShellTransport> {
        let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        let mut entry = sample_file_list_entry("upload.bin");
        entry.xattrs = xattrs.map(XattrWireEntry::Literal);
        d.file_list.push(entry);
        d.last_iflags = iflags;
        d.negotiated_xattrs = negotiated_xattrs;
        d
    }

    #[test]
    fn xattr_section_is_absent_when_the_peer_did_not_ask_for_it() {
        // No ITEM_REPORT_XATTR in the echoed iflags means no section on
        // the wire, even when the entry is loaded with attributes. This is
        // the case every transfer takes today, and the reason the delta
        // shape is byte-identical to before X.2b.
        use crate::aerorsync::real_wire::XattrPair;
        let d = driver_primed_for_delta(
            true,
            A2_2_DOWNLOAD_IFLAGS,
            Some(vec![
                XattrPair::inline("user.small", b"v1".to_vec()),
                XattrPair::inline("user.big", vec![b'B'; 64]),
            ]),
        );
        assert_eq!(
            d.xattr_datum_section_bytes(),
            Vec::<u8>::new(),
            "without the iflags bit the section must contribute zero bytes"
        );
        assert_eq!(
            A2_2_DOWNLOAD_IFLAGS & ITEM_REPORT_XATTR,
            0,
            "the driver's own download iflags must not carry the xattr bit"
        );
    }

    #[test]
    fn xattr_section_is_emitted_when_the_bit_and_the_attributes_agree() {
        // With the bit set and attributes present, the section carries the
        // over-threshold value and nothing else, terminated by the zero
        // skip. Skip 2 because the large attribute is the second of the
        // two, which is the delta encoding measured in §2.
        use crate::aerorsync::real_wire::{encode_varint, XattrPair};
        let big = vec![b'B'; 64];
        let d = driver_primed_for_delta(
            true,
            A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR,
            Some(vec![
                XattrPair::inline("user.small", b"v1".to_vec()),
                XattrPair::inline("user.big", big.clone()),
            ]),
        );
        let mut expected = encode_varint(2);
        expected.extend_from_slice(&encode_varint(64));
        expected.extend_from_slice(&big);
        expected.extend_from_slice(&encode_varint(0));
        assert_eq!(d.xattr_datum_section_bytes(), expected);
    }

    /// A stock sender sends a long value only when the download asks for
    /// it (`generator.c::itemize`, `sender.c::send_files`). The single-file
    /// download used to send bare `ITEM_TRANSFER | ITEM_REPORT_CHANGE`, so
    /// every value over `MAX_FULL_DATUM` stayed a digest and the commit
    /// refused it. Long, short, long: the request walks 1 then 2.
    #[test]
    fn download_request_asks_for_every_long_value_of_the_entry() {
        use crate::aerorsync::real_wire::{
            encode_varint, xattr_value_digest, XattrDatum, XattrPair,
        };
        let deferred = |name: &str, value: &[u8]| XattrPair {
            name: name.to_string(),
            datum: XattrDatum::Deferred {
                len: value.len(),
                digest: xattr_value_digest(value),
            },
        };
        let d = driver_primed_for_delta(
            true,
            0,
            Some(vec![
                deferred("user.a", &[b'A'; 100]),
                XattrPair::inline("user.b", b"small".to_vec()),
                deferred("user.c", &[b'C'; 1000]),
            ]),
        );
        let (iflags, request) = d.download_request_iflags();
        assert_eq!(iflags, A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR);
        let mut expected = encode_varint(1);
        expected.extend_from_slice(&encode_varint(2));
        expected.extend_from_slice(&encode_varint(0));
        assert_eq!(request, Some(expected));
    }

    /// The bit follows the entry, as on the tree driver (p10-dl: `0xa100`
    /// with a set, `0xa000` without): short values only still send the
    /// bare terminator, no set or no `-X` sends neither.
    #[test]
    fn download_request_follows_the_entry_and_the_negotiation() {
        use crate::aerorsync::real_wire::{encode_varint, XattrPair};
        let short_only = driver_primed_for_delta(
            true,
            0,
            Some(vec![XattrPair::inline("user.b", b"small".to_vec())]),
        );
        assert_eq!(
            short_only.download_request_iflags(),
            (
                A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR,
                Some(encode_varint(0))
            )
        );
        for (negotiated, xattrs) in [
            (true, None),
            (true, Some(Vec::new())),
            (
                false,
                Some(vec![XattrPair::inline("user.b", b"small".to_vec())]),
            ),
        ] {
            let d = driver_primed_for_delta(negotiated, 0, xattrs);
            assert_eq!(d.download_request_iflags(), (A2_2_DOWNLOAD_IFLAGS, None));
        }
    }

    #[test]
    fn xattr_section_with_only_small_values_is_still_one_byte() {
        // The measured surprise: the section exists because the entry has
        // attributes, not because any of them is large. Emitting nothing
        // here would leave the peer one byte ahead for the rest of the
        // stream.
        use crate::aerorsync::real_wire::XattrPair;
        let d = driver_primed_for_delta(
            true,
            A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR,
            Some(vec![XattrPair::inline("user.small", b"v1".to_vec())]),
        );
        assert_eq!(d.xattr_datum_section_bytes(), vec![0x00]);
    }

    #[test]
    fn xattr_section_stays_empty_if_the_session_never_negotiated_xattrs() {
        // The conjunct that protects us from the peer. A server that sets
        // ITEM_REPORT_XATTR against a session which never sent `-X` must
        // not be able to make us inject a byte the stream is not
        // expecting: one spurious byte here desynchronises everything
        // after it. Mirrors rsync's own `preserve_xattrs && (iflags &
        // ITEM_REPORT_XATTR)`.
        use crate::aerorsync::real_wire::XattrPair;
        let d = driver_primed_for_delta(
            false,
            A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR,
            Some(vec![XattrPair::inline("user.big", vec![b'B'; 64])]),
        );
        assert_eq!(
            d.xattr_datum_section_bytes(),
            Vec::<u8>::new(),
            "the iflags bit alone must not be enough"
        );
    }

    #[tokio::test]
    async fn download_resolves_split_out_of_band_xattrs_before_sum_head() {
        use crate::aerorsync::real_wire::{
            encode_item_flags, encode_ndx, encode_sum_head, encode_xattr_datum_section,
            xattr_value_digest, NdxState, XattrDatum, XattrPair,
        };

        let value = vec![b'Z'; 96];
        let originals = vec![XattrPair::inline("user.large", value.clone())];
        let deferred = vec![XattrPair {
            name: "user.large".to_string(),
            datum: XattrDatum::Deferred {
                len: value.len(),
                digest: xattr_value_digest(&value),
            },
        }];
        let section = encode_xattr_datum_section(&originals);
        let split = section.len() / 2;
        let mut ndx_state = NdxState::new();
        let iflags = A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR;
        let head = SumHead {
            count: 0,
            block_length: 512,
            checksum_length: 2,
            remainder_length: 0,
        };

        let mut first = encode_ndx(A2_2_FIRST_FILE_NDX, &mut ndx_state);
        first.extend_from_slice(&encode_item_flags(iflags));
        first.extend_from_slice(&section[..split]);
        let mut second = section[split..].to_vec();
        second.extend_from_slice(&encode_sum_head(&head));
        let mut inbound = mux_frame(MuxTag::Data, &first);
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &second));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut entry = sample_file_list_entry("download.bin");
        entry.xattrs = Some(XattrWireEntry::Literal(deferred));
        d.file_list.push(entry);
        d.session_role = Some(SessionRole::Receiver);
        d.open_raw_stream_internal(
            &RemoteCommandSpec::capture_download("/remote/download.bin").with_xattrs(true),
        )
        .await
        .unwrap();

        let parsed = d
            .read_signature_header(&mut CollectingSink::default())
            .await
            .expect("split datum section must resolve before sum_head");
        assert!(matches!(parsed, SignatureHeader::Transfer { head: h, .. } if h == head));
        assert_eq!(
            d.file_list[0].xattrs.as_ref(),
            Some(&XattrWireEntry::Literal(originals.clone()))
        );
    }

    #[tokio::test]
    async fn the_three_xattr_decisions_all_follow_the_command_spec() {
        // The guard this refactor exists for. Whether `-X` goes into the
        // server flag bundle, whether the file-list codec expects a
        // trailing blob on every entry, and whether the sender emits the
        // out-of-band section are three separate decisions that must
        // agree. Each one disagreeing on its own is enough to
        // desynchronise the stream, and they used to be wired
        // independently.
        for want_xattrs in [false, true] {
            let spec =
                RemoteCommandSpec::capture_upload("/remote/target.bin").with_xattrs(want_xattrs);

            // 1. the server flag bundle
            let sends_dash_x = spec
                .to_exec_request()
                .args
                .iter()
                .any(|a| a.contains('X') && a.starts_with("-logDtp"));
            assert_eq!(sends_dash_x, want_xattrs, "flag bundle disagrees");

            let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
            d.open_raw_stream_internal(&spec).await.expect("open");

            // 2. the file-list codec
            assert_eq!(
                d.build_flist_options(16).preserve_xattrs,
                want_xattrs,
                "flist decode options disagree with the flag bundle"
            );

            // 3. the out-of-band section on the sender path
            let mut entry = sample_file_list_entry("upload.bin");
            entry.xattrs = Some(XattrWireEntry::Literal(vec![
                crate::aerorsync::real_wire::XattrPair::inline("user.big", vec![b'B'; 64]),
            ]));
            d.file_list.push(entry);
            d.last_iflags = A2_2_DOWNLOAD_IFLAGS | ITEM_REPORT_XATTR;
            assert_eq!(
                !d.xattr_datum_section_bytes().is_empty(),
                want_xattrs,
                "datum section disagrees with the flag bundle"
            );
        }
    }

    #[tokio::test]
    async fn the_acl_decisions_all_follow_the_command_spec() {
        for want_acls in [false, true] {
            let spec = RemoteCommandSpec::capture_upload("/remote/target.bin").with_acls(want_acls);

            let sends_dash_a = spec
                .to_exec_request()
                .args
                .iter()
                .any(|a| a.contains('A') && a.starts_with("-logDtp"));
            assert_eq!(sends_dash_a, want_acls, "flag bundle disagrees");

            let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
            let opened = d.open_raw_stream_internal(&spec).await;

            // B2 is Linux-only. Off Linux an `-A` opt-in is refused before the
            // remote stream opens (`acl_fs::ensure_linux_acl_support`), so the
            // negotiated state this test reads on Linux never exists and the
            // refusal is the whole observable behaviour. Asserting it here is
            // what keeps the case alive on Windows and macOS instead of
            // disappearing behind a `cfg`.
            if want_acls && !cfg!(target_os = "linux") {
                let err = opened.expect_err("an -A opt-in must be refused off Linux");
                assert_eq!(
                    err.kind,
                    AerorsyncErrorKind::NegotiationFailed,
                    "the platform refusal must be a negotiation failure, got {err:?}"
                );
                // The kind alone does not say WHICH negotiation failed, and the
                // full sentence is prose someone may restyle: match the shortest
                // fragment that still names the subject.
                assert!(
                    err.detail.contains("ACL"),
                    "the refusal must name ACLs, got {}",
                    err.detail
                );
                assert!(
                    d.stream.is_none(),
                    "the remote stream must not open after a refused -A opt-in"
                );
                continue;
            }

            opened.expect("open");

            assert_eq!(d.negotiated_acls, want_acls, "session state disagrees");
            assert_eq!(
                d.build_flist_options(16).preserve_acls,
                want_acls,
                "flist decode options disagree with the flag bundle"
            );
        }
    }

    /// Linux-only, and gated rather than adapted. `validate_outgoing_acls`
    /// calls `ensure_linux_acl_support()` FIRST, so off Linux the run is
    /// refused for the platform before it ever looks at the entry: the
    /// unresolved reference this test is about is never reached, and the
    /// error is `NegotiationFailed` instead of the `InvalidFrame` asserted
    /// below. Asserting the platform refusal here would change what the test
    /// proves instead of repairing it, so the honest form is to say that this
    /// case has nothing to prove off Linux. The platform refusal itself is
    /// pinned by `the_acl_decisions_all_follow_the_command_spec`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unresolved_acl_reference_is_rejected_before_wire_open() {
        use crate::aerorsync::real_wire::{AclWireEntry, FileListAcls};

        let spec = RemoteCommandSpec::capture_upload("/remote/target.bin").with_acls(true);
        let mut entry = sample_file_list_entry("upload.bin");
        entry.acls = Some(FileListAcls {
            access: AclWireEntry::Reference(0),
            default: None,
        });
        let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        let err = d
            .drive_upload_through_delta(
                spec,
                entry,
                b"payload-bytes",
                &MockSigAdapter::default(),
                &mut CollectingSink::default(),
            )
            .await
            .expect_err("unresolved ACL reference must fail closed");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(err.detail.contains("reference"));
        assert!(
            d.stream.is_none(),
            "the remote stream must not open after an unresolved ACL reference"
        );
    }

    /// CodeRabbit on #1646: a single-file upload sends one entry, so an
    /// xattr set reference has nothing to resolve against on the peer. The
    /// regular, streaming and symlink upload paths all refuse it before the
    /// stream opens, and a literal set still goes out.
    #[tokio::test]
    async fn xattr_set_reference_is_rejected_before_wire_open_on_every_upload_path() {
        let spec = || RemoteCommandSpec::capture_upload("/remote/target.bin").with_xattrs(true);
        let with_reference = |mut entry: FileListEntry| {
            entry.xattrs = Some(XattrWireEntry::Reference(0));
            entry
        };
        let check =
            |err: AerorsyncError, d: &AerorsyncDriver<MockRemoteShellTransport>, path: &str| {
                assert_eq!(
                    err.kind,
                    AerorsyncErrorKind::InvalidFrame,
                    "{path}: {err:?}"
                );
                assert!(
                    err.detail.contains("xattr set reference 0"),
                    "{path}: {err:?}"
                );
                assert!(d.stream.is_none(), "{path}: the stream must not open");
            };

        let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        let err = d
            .drive_upload_through_delta(
                spec(),
                with_reference(sample_file_list_entry("upload.bin")),
                b"payload-bytes",
                &MockSigAdapter::default(),
                &mut CollectingSink::default(),
            )
            .await
            .expect_err("regular upload");
        check(err, &d, "regular");

        let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        let err = d
            .drive_upload_through_delta_streaming(
                spec(),
                with_reference(sample_file_list_entry("upload.bin")),
                tokio::io::empty(),
                0,
                &MockSigAdapter::default(),
                &mut CollectingSink::default(),
            )
            .await
            .expect_err("streaming upload");
        check(err, &d, "streaming");

        let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        let err = d
            .drive_upload_symlink(
                spec(),
                with_reference(symlink_file_list_entry("link.lnk", "target.bin")),
                &mut CollectingSink::default(),
            )
            .await
            .expect_err("symlink upload");
        check(err, &d, "symlink");

        let mut literal = sample_file_list_entry("upload.bin");
        literal.xattrs = Some(XattrWireEntry::Literal(Vec::new()));
        assert!(
            AerorsyncDriver::<MockRemoteShellTransport>::reject_outgoing_xattr_reference(
                true, &literal
            )
            .is_ok(),
            "a literal set is not refused"
        );
    }

    #[test]
    fn metadata_flag_override_mismatch_is_rejected_before_wire_open() {
        let spec = RemoteCommandSpec::capture_upload("/remote/target.bin").with_acls(true);
        let mut args = spec.to_exec_request().args;
        let bundle = args
            .iter_mut()
            .find(|arg| arg.starts_with("-logDtp"))
            .expect("compact bundle");
        *bundle = crate::aerorsync::remote_command::OBSERVED_COMPACT_FLAGS.to_string();

        let error = validate_command_metadata_flags(&spec, &args)
            .expect_err("an override that strips -A must fail before wire open");
        assert_eq!(error.kind, AerorsyncErrorKind::NegotiationFailed);
        assert!(error.detail.contains("A/X"));
    }

    #[test]
    fn product_server_flag_override_cannot_insert_owner_group_or_devices() {
        let spec = RemoteCommandSpec::upload("/remote/target.bin");
        let mut args = spec.to_exec_request().args;
        let bundle = args
            .iter_mut()
            .find(|arg| arg.starts_with('-') && !arg.starts_with("--"))
            .expect("compact bundle");
        *bundle = crate::aerorsync::remote_command::OBSERVED_COMPACT_FLAGS.to_string();
        let error = validate_command_metadata_flags(&spec, &args)
            .expect_err("inserting o/g/D into the product profile must fail before wire open");
        assert_eq!(error.kind, AerorsyncErrorKind::NegotiationFailed);
        assert!(error.detail.contains("o/g/l/D"));
    }

    /// CodeRabbit on #1645: the file-list codec now follows `-l` from the
    /// argv actually sent, so a product override that drops it is refused
    /// before wire open, and the refusal names `-l`.
    #[test]
    fn product_server_flag_override_cannot_drop_links() {
        let spec = RemoteCommandSpec::upload("/remote/target.bin");
        let mut args = spec.to_exec_request().args;
        let bundle = args
            .iter_mut()
            .find(|arg| arg.starts_with('-') && !arg.starts_with("--"))
            .expect("compact bundle");
        let (short, rest) = bundle.split_once('.').expect("compact bundle with caps");
        assert!(short.contains('l'), "the product bundle keeps -l: {bundle}");
        *bundle = format!("{}.{rest}", short.replace('l', ""));
        let error = validate_command_metadata_flags(&spec, &args)
            .expect_err("dropping -l from the product profile must fail before wire open");
        assert_eq!(error.kind, AerorsyncErrorKind::NegotiationFailed);
        assert!(error.detail.contains("must keep -l"), "{}", error.detail);
    }

    #[tokio::test]
    async fn product_flist_options_come_from_effective_flags_not_constants() {
        let mut product = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        product
            .open_raw_stream_internal(&RemoteCommandSpec::upload("/remote/target.bin"))
            .await
            .expect("open product");
        let product_opts = product.build_flist_options(16);
        assert!(
            !product_opts.preserve_uid && !product_opts.preserve_gid,
            "product profile must not hardcode uid/gid"
        );
        assert!(
            !product_opts.always_checksum,
            "product profile must use one-pass -I file lists"
        );

        let mut capture = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        capture
            .open_raw_stream_internal(&RemoteCommandSpec::capture_upload("/remote/target.bin"))
            .await
            .expect("open capture");
        let capture_opts = capture.build_flist_options(16);
        assert!(
            capture_opts.preserve_uid && capture_opts.preserve_gid,
            "capture profile retains historical uid/gid"
        );
        assert!(
            capture_opts.always_checksum,
            "capture profile retains byte-pinned -c file lists"
        );
    }

    #[test]
    fn development_command_flavor_rejects_unrepresented_metadata_bits() {
        let spec = RemoteCommandSpec::aerorsync_upload("/remote/target.bin").with_xattrs(true);
        let args = spec.to_exec_request().args;
        let error = validate_command_metadata_flags(&spec, &args)
            .expect_err("a dev argv with no -X representation must fail before wire open");
        assert_eq!(error.kind, AerorsyncErrorKind::NegotiationFailed);
        assert!(error.detail.contains("development flavor"));
    }

    #[test]
    fn item_report_xattr_is_the_measured_bit() {
        // `06-xattr-oob-wire-evidence.md` §3: the per-file shortint moves
        // from `02 a0` to `02 a1` exactly when the entry carries
        // attributes. Little-endian, that is 0xa002 -> 0xa102, a
        // difference of 0x0100.
        let without = u16::from_le_bytes([0x02, 0xa0]);
        let with = u16::from_le_bytes([0x02, 0xa1]);
        assert_eq!(with - without, ITEM_REPORT_XATTR);
        assert_eq!(ITEM_REPORT_XATTR, 1 << 8);
        assert_eq!(with & ITEM_REPORT_XATTR, ITEM_REPORT_XATTR);
        assert_eq!(without & ITEM_REPORT_XATTR, 0);
    }

    fn canonical_server_preamble_bytes() -> Vec<u8> {
        // compat 0x87: CF_VARINT_FLIST_FLAGS (0x80) is what makes a real
        // server send algorithm lists at all. Until 2026-09-24 these
        // fixtures said 0x07 and still carried lists, a combination no
        // rsync emits, which is how the client could ignore the flag.
        // Rsync serialises both lists as SPACE-separated (see
        // `perform_preamble_exchange` and the frozen oracle capture).
        // Using commas here hid the `zstd_negotiated` parsing bug that
        // made live uploads skip zstd compression against stock rsync.
        encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            // CLAUDE-AV-B3-18: this shared fixture carries 16-byte file-list
            // checksums and delta trailers, so its winner must be a 16-byte
            // algorithm. Dedicated xxh64 fixtures below carry 8 bytes.
            checksum_algos: "md5".to_string(),
            compression_algos: "none zstd".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        })
    }

    fn mux_frame(tag: MuxTag, payload: &[u8]) -> Vec<u8> {
        let header = MuxHeader {
            tag,
            length: payload.len() as u32,
        };
        let mut out = Vec::with_capacity(4 + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(payload);
        out
    }

    fn decode_upload_file_and_trailer_checksums(
        outbound: &[u8],
        checksum_len: usize,
        grammar: DeltaStreamGrammar,
    ) -> (Vec<u8>, Vec<u8>) {
        let (entry, report) = decode_upload_entry_and_delta_report(outbound, checksum_len, grammar);
        (entry.checksum, report.file_checksum)
    }

    /// Decode what an upload wrote: the file-list entry, then the delta
    /// stream in `grammar`, which the session's negotiated compression
    /// fixes (`none` is the raw grammar).
    fn decode_upload_entry_and_delta_report(
        outbound: &[u8],
        checksum_len: usize,
        grammar: DeltaStreamGrammar,
    ) -> (FileListEntry, DeltaStreamReport) {
        let client = decode_client_preamble(outbound).expect("decode outbound client preamble");
        let app = reassemble_msg_data(&outbound[client.consumed..])
            .expect("reassemble outbound MSG_DATA")
            .app_stream;
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            always_checksum: true,
            csum_len: checksum_len,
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
        let (entry, mut cursor) =
            match decode_file_list_entry(&app, &opts, &mut FileListCodecState::new())
                .expect("decode outbound file-list entry")
            {
                (FileListDecodeOutcome::Entry(entry), consumed) => (entry, consumed),
                other => panic!("expected outbound file-list entry, got {other:?}"),
            };
        let (_, consumed) =
            decode_file_list_entry(&app[cursor..], &opts, &mut FileListCodecState::new())
                .expect("decode file-list terminator");
        cursor += consumed;

        let mut ndx_state = NdxState::default();
        let (_, consumed) =
            decode_ndx(&app[cursor..], &mut ndx_state).expect("decode NDX_FLIST_EOF");
        cursor += consumed;
        let (_, consumed) =
            decode_ndx(&app[cursor..], &mut ndx_state).expect("decode echoed file NDX");
        cursor += consumed;
        let (_, consumed) = decode_item_flags(&app[cursor..]).expect("decode echoed item flags");
        cursor += consumed;
        let (head, consumed) = decode_sum_head(&app[cursor..]).expect("decode echoed sum head");
        cursor += consumed;
        let (report, _) =
            decode_delta_stream_in(grammar, &app[cursor..], checksum_len, Some(head.count))
                .expect("decode outbound delta stream");
        (entry, report)
    }

    /// Build a `FileListEntry` that the capture-profile encoder/decoder will
    /// round-trip (varint flags, always_checksum on, preserve_uid/gid on with
    /// SAME_UID/SAME_GID gating uid/gid out).
    /// The flags include `XMIT_LONG_NAME` so the suffix length is encoded
    /// as a varint: which the path length (9 chars) still fits in.
    /// [`sample_file_list_entry`] announcing `size` bytes: a download
    /// commits only a file rebuilt at the size its file list announced.
    fn sample_file_list_entry_sized(path: &str, size: usize) -> FileListEntry {
        FileListEntry {
            size: size as i64,
            ..sample_file_list_entry(path)
        }
    }

    fn sample_file_list_entry(path: &str) -> FileListEntry {
        // Flags: XMIT_LONG_NAME (0x0040) | XMIT_SAME_TIME (0x0080) |
        //        XMIT_SAME_UID (0x0008) | XMIT_SAME_GID (0x0010)
        //: the upload case where only the name, size and mode are
        // transmitted. SAME_TIME, SAME_UID and SAME_GID are what rsync
        // sends for a first entry whose mtime and ids equal its zero start
        // state; SAME_MODE is not, because a mode of zero is not a regular
        // file and a regular file is what carries the checksum. The 16-byte
        // checksum is required because capture constructors keep `-c` for
        // byte-identical frozen oracles. Product dispatch uses `-I` and clears
        // this placeholder before encoding the file list.
        const XMIT_SAME_UID: u32 = 0x0008;
        const XMIT_SAME_GID: u32 = 0x0010;
        const XMIT_LONG_NAME: u32 = 0x0040;
        const XMIT_SAME_TIME: u32 = 0x0080;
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
            // 16 bytes filled with a sentinel; xxh128 length, never
            // validated against file content in unit tests.
            checksum: vec![0xAA; 16],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        }
    }

    /// Two-pass synthetic source used by the #658 causal regression. The
    /// checksum pass may consume it freely. On the delta pass, the second read
    /// fails unless the transport capture grew after the first read returned.
    /// The pre-fix implementation reads the entire source before its first
    /// delta write and therefore fails this reader deterministically.
    struct IncrementalWriteProbeReader {
        len: u64,
        pos: u64,
        pass: u8,
        delta_outbound_baseline: Option<usize>,
        outbound:
            std::sync::Arc<std::sync::Mutex<Option<crate::aerorsync::mock::RawOutboundBuffer>>>,
        observed_incremental_write: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    /// Product one-pass probe: reading is supported, any rewind is a hard
    /// failure. This makes the absence of the old whole-file checksum pass a
    /// causal invariant rather than a timing assertion.
    struct NoSeekReader {
        inner: std::io::Cursor<Vec<u8>>,
        seek_attempted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    /// Product one-pass probe for a source that grows after its declared end.
    /// The third read is a sentinel error: a fail-fast implementation returns
    /// `InvalidFrame` after the second read and never reaches it.
    struct GrowingSourceProbeReader {
        declared_chunk_len: usize,
        read_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AsyncRead for NoSeekReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            read_buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, read_buf)
        }
    }

    impl AsyncSeek for NoSeekReader {
        fn start_seek(
            self: std::pin::Pin<&mut Self>,
            _position: std::io::SeekFrom,
        ) -> std::io::Result<()> {
            self.seek_attempted
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Err(std::io::Error::other(
                "product upload attempted a forbidden checksum rewind",
            ))
        }

        fn poll_complete(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<u64>> {
            std::task::Poll::Ready(Ok(self.inner.position()))
        }
    }

    impl AsyncRead for GrowingSourceProbeReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            read_buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            use std::sync::atomic::Ordering;

            let call = self.read_calls.fetch_add(1, Ordering::SeqCst);
            let len = match call {
                0 => self.declared_chunk_len,
                1 => 1,
                _ => {
                    return std::task::Poll::Ready(Err(std::io::Error::other(
                        "reader was polled after source growth should have failed fast",
                    )))
                }
            };
            assert!(read_buf.remaining() >= len);
            read_buf.initialize_unfilled_to(len).fill(0xA5);
            read_buf.advance(len);
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl AsyncSeek for GrowingSourceProbeReader {
        fn start_seek(
            self: std::pin::Pin<&mut Self>,
            _position: std::io::SeekFrom,
        ) -> std::io::Result<()> {
            Err(std::io::Error::other(
                "product source-growth probe must remain one-pass",
            ))
        }

        fn poll_complete(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<u64>> {
            std::task::Poll::Ready(Ok(0))
        }
    }

    impl IncrementalWriteProbeReader {
        fn outbound_len(&self) -> usize {
            let guard = self.outbound.lock().unwrap();
            guard
                .as_ref()
                .map(|buffer| buffer.lock().unwrap().len())
                .unwrap_or(0)
        }
    }

    impl AsyncRead for IncrementalWriteProbeReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            read_buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.pos >= self.len {
                return std::task::Poll::Ready(Ok(()));
            }
            if self.pass > 0 {
                let current = self.outbound_len();
                if let Some(baseline) = self.delta_outbound_baseline {
                    if current <= baseline {
                        return std::task::Poll::Ready(Err(std::io::Error::other(
                            "delta source was read again before the first incremental wire write",
                        )));
                    }
                    self.observed_incremental_write
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                } else {
                    self.delta_outbound_baseline = Some(current);
                }
            }

            let n = read_buf.remaining().min((self.len - self.pos) as usize);
            let start = self.pos;
            let dst = read_buf.initialize_unfilled_to(n);
            for (offset, byte) in dst.iter_mut().enumerate() {
                let index = start + offset as u64;
                *byte = index
                    .wrapping_mul(0x9E37_79B1)
                    .rotate_left(13)
                    .to_le_bytes()[0];
            }
            read_buf.advance(n);
            self.pos += n as u64;
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl AsyncSeek for IncrementalWriteProbeReader {
        fn start_seek(
            mut self: std::pin::Pin<&mut Self>,
            position: std::io::SeekFrom,
        ) -> std::io::Result<()> {
            match position {
                std::io::SeekFrom::Start(0) => {
                    self.pos = 0;
                    self.pass = self.pass.saturating_add(1);
                    self.delta_outbound_baseline = None;
                    Ok(())
                }
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "probe reader only supports rewind",
                )),
            }
        }

        fn poll_complete(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<u64>> {
            std::task::Poll::Ready(Ok(self.pos))
        }
    }

    /// Realistic FIRST-entry shape for live tests against stock rsync.
    ///
    /// `sample_file_list_entry` sets `XMIT_SAME_TIME | XMIT_SAME_MODE` with
    /// zeroed mtime/mode - legal only from the SECOND entry of a list, when
    /// a predecessor exists to be "same" as. Against a real rsync server
    /// the first entry decodes to mode 0 (a non-regular "special" file),
    /// the generator never enters the signature/delta phase, and the
    /// session deadlocks (verified 2026-07-21 by replaying the lane-3
    /// wire capture into stock rsync 3.2.7: the server stalls after
    /// `recv_file_name`; with explicit mtime/mode it proceeds exactly
    /// like the native client). Mock transports never parse the flist, so
    /// the unit suite could not catch this. Production uploads use
    /// `build_source_entry` and were never affected.
    ///
    /// Flags and fields mirror `build_source_entry` for the product upload
    /// session (`RemoteCommandSpec::upload`, no `-o`/`-g`): explicit mtime
    /// (+nsec) and mode on the wire, no uid or gid, which that session
    /// does not send and the encoder refuses to drop in silence.
    fn live_file_list_entry(path: &str) -> FileListEntry {
        const XMIT_MOD_NSEC: u32 = 1 << 13;
        let mtime = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        FileListEntry {
            flags: XMIT_MOD_NSEC,
            path: path.as_bytes().to_vec(),
            size: 4096,
            mtime,
            mtime_nsec: Some(0),
            mode: 0o100_644,
            uid: None,
            uid_name: None,
            gid: None,
            gid_name: None,
            checksum: vec![0xAA; 16],
            symlink_target: None,
            rdev: None,
            xattrs: None,
            acls: None,
        }
    }

    /// Y-RSC.4: realistic FIRST-entry shape for a symlink, mirror of
    /// [`live_file_list_entry`] with `S_IFLNK` mode, the target string,
    /// `size = strlen(target)` (rsync F_LENGTH convention), and an empty
    /// checksum (proto >= 28 sends the flist checksum only for regular
    /// files). Explicit mtime/mode: the audit 2026-07-21 §4.1 lesson,
    /// `XMIT_SAME_*` is legal only from the second entry on.
    fn symlink_file_list_entry(path: &str, target: &str) -> FileListEntry {
        const XMIT_MOD_NSEC: u32 = 1 << 13;
        let mtime = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        FileListEntry {
            flags: XMIT_MOD_NSEC,
            path: path.as_bytes().to_vec(),
            size: target.len() as i64,
            mtime,
            mtime_nsec: Some(0),
            mode: 0o120_777,
            uid: Some(1000),
            uid_name: None,
            gid: Some(1000),
            gid_name: None,
            checksum: vec![],
            symlink_target: Some(target.as_bytes().to_vec()),
            rdev: None,
            xattrs: None,
            acls: None,
        }
    }

    /// Deterministic incompressible payload for live lane tests: the
    /// summary-frame assertion `bytes_sent >= source.len()` only holds
    /// when zstd (negotiated with stock rsync) cannot shrink the literal
    /// stream. A cyclic text payload compresses ~7x and the wire total
    /// legitimately drops below the source length. xorshift64 with a
    /// fixed seed keeps the run reproducible without new dependencies.
    ///
    /// Also used by the one-pass unit pin, so ordinary CI exercises the same
    /// deterministic high-entropy generator as the live lane.
    fn incompressible_payload(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect()
    }

    // ---- sum_head remainder regression pins (baseline >= 2 GiB) ---------

    #[test]
    fn sum_head_remainder_matches_u32_math_below_2_gib() {
        for (size, blen) in [(0u64, 700i32), (1, 700), (4096, 700), (1_048_576, 2048)] {
            let expected = if blen > 0 { (size as i32) % blen } else { 0 };
            assert_eq!(sum_head_remainder(size, blen), expected);
        }
    }

    #[test]
    fn sum_head_remainder_stays_positive_above_2_gib() {
        // 2 GiB + 123 bytes with a 700-byte block: the pre-fix `as i32`
        // cast wrapped the file size negative and produced a negative
        // remainder_length, which stock rsync rejects in read_sum_head.
        let size = (1u64 << 31) + 123;
        let r = sum_head_remainder(size, 700);
        assert!(r >= 0, "remainder must never be negative: {r}");
        assert_eq!(r, (size % 700) as i32);
        // Exact multiple of the block size wraps to zero, not to garbage.
        assert_eq!(sum_head_remainder(700u64 << 22, 700), 0);
        // Degenerate zero block length (whole-file signature) stays 0.
        assert_eq!(sum_head_remainder(size, 0), 0);
    }

    // ---- A2.0 regression pins (preserved) -------------------------------

    #[test]
    fn constructor_initialises_phase_and_defaults() {
        let d = make_driver(mock_transport());
        assert_eq!(d.phase(), AerorsyncSessionPhase::PreConnect);
        assert!(!d.committed());
        assert_eq!(d.protocol_version(), 0);
        assert_eq!(d.compat_flags(), 0);
        assert_eq!(d.checksum_seed(), 0);
        assert!(d.negotiated_checksum_algos().is_empty());
        assert!(d.negotiated_compression_algos().is_empty());
        assert!(d.file_list().is_empty());
        assert_eq!(d.data_bytes_consumed(), 0);
    }

    #[tokio::test]
    async fn send_client_preamble_writes_bytes_that_decode_back() {
        use crate::aerorsync::real_wire::decode_client_preamble;
        let mut d = make_driver(mock_transport());
        let mut sink = Vec::new();
        d.send_client_preamble(&mut sink, 31, "md5,xxh64", "none,zstd")
            .await
            .unwrap();
        let decoded = decode_client_preamble(&sink).unwrap();
        assert_eq!(decoded.protocol_version, 31);
        assert_eq!(decoded.checksum_algos, "md5,xxh64");
        assert_eq!(decoded.compression_algos, "none,zstd");
        assert_eq!(d.phase(), AerorsyncSessionPhase::ServerPreambleSent);
    }

    #[test]
    fn preamble_profile_default_is_byte_pinned() {
        // The default advertisement is byte-pinned against the frozen
        // rsync 3.2.7 capture and CI lane 3 (rsync 3.4.1). Any change
        // here is a wire-format change and must be reviewed against the
        // frozen oracle, not silently accepted.
        //
        // The compression list is deliberately NOT stock rsync's
        // `zstd lz4 zlibx zlib none`: every name we advertise is a name
        // the negotiation can hand us, so it has to be one we can drive.
        // See `PreambleProfile::default` for the full reasoning, and
        // `default_advertisement_never_yields_a_codec_we_cannot_drive`
        // for the property this string exists to satisfy.
        let d = PreambleProfile::default();
        assert_eq!(d.checksum_algos, "xxh128 xxh3 xxh64 md5 md4");
        assert_eq!(d.compression_algos, "zstd zlibx none");
    }

    #[test]
    fn preamble_profile_for_host_returns_byte_pinned_default() {
        // Every host keeps the byte-pinned default today. The per-host
        // hook exists for a future non-stock endpoint but must not
        // silently deviate the default path for any current host.
        for host in [
            "rsync.net",
            "u123.your-storagebox.de",
            "127.0.0.1",
            "host.example.com",
            "",
        ] {
            assert_eq!(
                PreambleProfile::for_host(host),
                PreambleProfile::default(),
                "host {host:?} must keep the byte-pinned default profile"
            );
        }
    }

    #[test]
    fn preamble_profile_env_overrides_are_noop_when_unset() {
        // The common path (no env knobs) must leave the resolved profile
        // exactly equal to the byte-pinned default. The knobs are read
        // through a lookup, so this never edits the process environment,
        // which other tests in the same parallel run read.
        assert_eq!(
            PreambleProfile::default().with_overrides_from(|_| None),
            PreambleProfile::default()
        );
        assert_eq!(
            PreambleProfile::default().with_overrides_from(|_| Some("  ".into())),
            PreambleProfile::default(),
            "a blank knob is ignored"
        );
    }

    #[test]
    fn the_checksum_override_is_seen_only_by_the_thread_that_set_it() {
        use super::test_checksum_override::ChecksumAlgosOverride;
        let unset = || PreambleProfile::default().with_env_overrides();
        let forced = ChecksumAlgosOverride::set("md5");
        assert_eq!(PreambleProfile::for_host("h").checksum_algos, "md5");
        let (other, other_unset) =
            std::thread::spawn(move || (PreambleProfile::for_host("h"), unset()))
                .join()
                .expect("reader thread");
        assert_eq!(other, other_unset, "another thread keeps its own profile");
        forced.expect_consumed();
        assert_eq!(
            PreambleProfile::for_host("h"),
            unset(),
            "dropping the guard clears it"
        );
    }

    #[test]
    fn a_forced_checksum_keeps_the_compression_override() {
        use super::test_checksum_override::ChecksumAlgosOverride;
        let forced = ChecksumAlgosOverride::set("md5");
        let profile = PreambleProfile::resolve(|name| match name {
            "AEROFTP_RSYNC_CSUM_ALGOS" => Some("xxh128".into()),
            "AEROFTP_RSYNC_COMPRESS_ALGOS" => Some("zlibx".into()),
            _ => None,
        });
        forced.expect_consumed();
        assert_eq!(profile.checksum_algos, "md5", "the forced checksum wins");
        assert_eq!(
            profile.compression_algos, "zlibx",
            "the compression override stays"
        );
    }

    #[test]
    #[should_panic(expected = "never reached PreambleProfile::for_host")]
    fn an_override_no_profile_used_fails_the_test() {
        super::test_checksum_override::ChecksumAlgosOverride::set("md5").expect_consumed();
    }

    #[test]
    fn preamble_profile_env_overrides_replace_the_advertised_algorithms() {
        let profile = PreambleProfile::default().with_overrides_from(|name| match name {
            "AEROFTP_RSYNC_CSUM_ALGOS" => Some(" md5 ".into()),
            "AEROFTP_RSYNC_COMPRESS_ALGOS" => Some("zstd".into()),
            _ => None,
        });
        assert_eq!(profile.checksum_algos, "md5");
        assert_eq!(profile.compression_algos, "zstd");
    }

    #[tokio::test]
    async fn driver_with_preamble_profile_stores_custom() {
        // Builder applies an arbitrary reduced profile; a
        // default-constructed driver keeps the byte-pinned default.
        let custom = PreambleProfile {
            checksum_algos: "xxh128 md5".to_string(),
            compression_algos: "zlib none".to_string(),
        };
        let d = make_driver(mock_transport()).with_preamble_profile(custom.clone());
        assert_eq!(d.preamble_profile_for_test(), &custom);
        let d2 = make_driver(mock_transport());
        assert_eq!(d2.preamble_profile_for_test(), &PreambleProfile::default());
    }

    #[tokio::test]
    async fn custom_reduced_preamble_round_trips_through_wire_encoder() {
        // A reduced advertisement must still be a legal client preamble:
        // encode then decode returns the same strings. Proves profile
        // values flow through the real wire encoder unchanged.
        use crate::aerorsync::real_wire::decode_client_preamble;
        let p = PreambleProfile {
            checksum_algos: "xxh128 md5 md4".to_string(),
            compression_algos: "zlib none".to_string(),
        };
        let mut d = make_driver(mock_transport());
        let mut sink = Vec::new();
        d.send_client_preamble(&mut sink, 31, &p.checksum_algos, &p.compression_algos)
            .await
            .unwrap();
        let decoded = decode_client_preamble(&sink).unwrap();
        assert_eq!(decoded.checksum_algos, p.checksum_algos);
        assert_eq!(decoded.compression_algos, p.compression_algos);
    }

    #[tokio::test]
    async fn legacy_peer_gets_the_protocol_version_and_nothing_else() {
        // rsync 3.1.3 (capture: compat 0x3e, no CF_VARINT_FLIST_FLAGS).
        // The client must write its four version bytes and no list, then
        // speak MD5, classic flag bytes and zlibx.
        let inbound =
            legacy_peer_capture("313-stock-download-new-compress/capture_out.first64.bin");
        let spec = RemoteCommandSpec::download("/r").with_compression(ArgvCompression::NewCompress);
        let (d, res, outbound, argv) = negotiate_against(inbound, spec).await;
        res.expect("a 3.1.3 peer negotiates under --new-compress");
        assert_eq!(outbound, encode_protocol_version(31));
        assert_eq!(d.peer_negotiates_strings(), Some(false));
        assert_eq!(d.effective_checksum_algo(), Some(MD5_ALGO_NAME));
        assert_eq!(d.negotiated_file_checksum_len().unwrap(), 16);
        assert!(!d.build_flist_options(16).xfer_flags_as_varint);
        assert_eq!(d.literal_compression(), LiteralCompression::Deflate);
        assert!(matches!(
            d.block_strong_algo(),
            BlockStrongAlgo::Md5 {
                proper_seed_order: true,
                ..
            }
        ));
        assert_eq!(argv[2..4], ["-ltprIe.iLsfxCIvu", "--new-compress"]);
    }

    #[tokio::test]
    async fn legacy_peer_behind_z_is_reopened_with_new_compress() {
        // The product argv carries `-z`, which a pre-3.2 peer reads as
        // legacy zlib. The driver sees compat without the flag after its
        // four version bytes and reopens, pre-commit, with `--new-compress`.
        let inbound = legacy_peer_capture("313-stock-download-z/capture_out.first64.bin");
        let (d, res, outbound, argv) =
            negotiate_against(inbound, RemoteCommandSpec::download("/r")).await;
        res.expect("the reopen with --new-compress succeeds");
        assert!(argv.iter().any(|a| a == "--new-compress"), "argv {argv:?}");
        assert!(!argv[2].split('.').next().unwrap().contains('z'));
        assert_eq!(outbound, encode_protocol_version(31));
        assert_eq!(d.literal_compression(), LiteralCompression::Deflate);
    }

    #[tokio::test]
    async fn negotiating_peer_still_gets_version_and_both_lists() {
        // Against a negotiating server the bytes on the wire are what they
        // were before the preamble was split in two writes.
        let profile = PreambleProfile::default();
        let (d, res, outbound, argv) = negotiate_against(
            canonical_server_preamble_bytes(),
            RemoteCommandSpec::upload("/r"),
        )
        .await;
        res.unwrap();
        assert_eq!(
            outbound,
            encode_client_preamble(&ClientPreamble {
                protocol_version: 31,
                checksum_algos: profile.checksum_algos.clone(),
                compression_algos: profile.compression_algos.clone(),
                consumed: 0,
            })
        );
        assert_eq!(d.peer_negotiates_strings(), Some(true));
        assert!(d.build_flist_options(16).xfer_flags_as_varint);
        assert!(!argv.iter().any(|a| a == "--new-compress"));
    }

    #[tokio::test]
    async fn negotiating_peer_under_new_compress_gets_the_checksum_list_alone() {
        // A peer remembered as legacy that has since moved to 3.2+: the
        // argv says `--new-compress`, the server negotiates the checksum
        // only (capture against rsync 3.2.7), and zlibx carries literals.
        let inbound =
            legacy_peer_capture("327-stock-download-new-compress/capture_out.first64.bin");
        let profile = PreambleProfile::default();
        let spec = RemoteCommandSpec::download("/r").with_compression(ArgvCompression::NewCompress);
        let (d, res, outbound, _) = negotiate_against(inbound, spec).await;
        res.unwrap();
        let mut expected = encode_protocol_version(31).to_vec();
        expected.extend_from_slice(&encode_client_negotiated_strings(
            &profile.checksum_algos,
            None,
        ));
        assert_eq!(outbound, expected);
        assert_eq!(d.peer_negotiates_strings(), Some(true));
        assert_eq!(d.effective_checksum_algo(), Some(XXH128_ALGO_NAME));
        assert_eq!(d.literal_compression(), LiteralCompression::Deflate);
    }

    #[tokio::test]
    async fn negotiating_peer_with_an_empty_checksum_list_is_refused() {
        // CF_VARINT_FLIST_FLAGS on, checksum list empty. Stock rsync never
        // sends that (send_negotiate_str exits), a third-party server may.
        // It used to resolve to xxh128 while the trailer guard read "no
        // algorithm" and skipped verification.
        let inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: String::new(),
            compression_algos: "zstd none".to_string(),
            checksum_seed: 7,
            consumed: 0,
        });
        let (d, res, _, _) = negotiate_against(inbound, RemoteCommandSpec::download("/r")).await;
        let err = res.unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::NegotiationFailed, "{err:?}");
        assert_eq!(d.effective_checksum_algo(), None);
        assert!(!d.committed());
    }

    #[tokio::test]
    async fn legacy_peer_md5_is_used_only_if_our_advertisement_has_it() {
        // A peer that negotiates nothing has MD5 fixed. An advertisement
        // without md5 (an AEROFTP_RSYNC_CSUM_ALGOS override) refuses the
        // session, as stock rsync does; the default list accepts it.
        for (ours, accepted) in [("xxh128 xxh64", false), ("xxh128 md5", true)] {
            let inbound =
                legacy_peer_capture("313-stock-download-new-compress/capture_out.first64.bin");
            let transport = mock_transport_with_raw_inbound(inbound);
            let mut d = make_driver(transport).with_preamble_profile(PreambleProfile {
                checksum_algos: ours.to_string(),
                compression_algos: "zstd zlibx none".to_string(),
            });
            let res = d
                .open_and_negotiate(
                    &RemoteCommandSpec::download("/r")
                        .with_compression(ArgvCompression::NewCompress),
                )
                .await;
            if accepted {
                res.unwrap();
                assert_eq!(d.effective_checksum_algo(), Some(MD5_ALGO_NAME));
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind, AerorsyncErrorKind::NegotiationFailed, "{err:?}");
                assert!(err.detail.contains("MD5"), "{err:?}");
            }
        }
    }

    #[tokio::test]
    async fn protocol_30_peer_is_refused_before_any_data() {
        let (_, res, outbound, _) =
            negotiate_against(protocol_30_hello(), RemoteCommandSpec::download("/r")).await;
        let err = res.unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(outbound, encode_protocol_version(31));
    }

    fn dialect_endpoint(host: &str, user: &str) -> peer_dialect::Endpoint {
        (host.to_string(), 22, user.to_string())
    }

    fn peer_sends(inbound: Vec<u8>) -> OpenRawStreamBehavior {
        OpenRawStreamBehavior::Success { inbound }
    }

    fn protocol_30_hello() -> Vec<u8> {
        let mut inbound = encode_protocol_version(30).to_vec();
        inbound.push(0x00);
        inbound.extend_from_slice(&7u32.to_le_bytes());
        inbound
    }

    /// Run `open_and_negotiate` for `endpoint` against one scripted
    /// behaviour per open; a further open fails as unconfigured. Returns
    /// the outcome and the argv of every open, failed ones included.
    async fn negotiate_scripted(
        endpoint: &peer_dialect::Endpoint,
        script: Vec<OpenRawStreamBehavior>,
    ) -> (Result<(), AerorsyncError>, Vec<Vec<String>>) {
        let config = MockTransportConfig::healthy_upload()
            .with_endpoint(&endpoint.0, endpoint.1, &endpoint.2)
            .with_raw_open_script(script);
        let transport = MockRemoteShellTransport::new(config);
        let history = transport.raw_exec_history.clone();
        let mut d = make_driver(transport);
        let res = d
            .open_and_negotiate(&RemoteCommandSpec::download("/r"))
            .await;
        let argvs = history
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.args.clone())
            .collect();
        (res, argvs)
    }

    fn asks_new_compress(argv: &[String]) -> bool {
        argv.iter().any(|arg| arg == "--new-compress")
    }

    /// rsync 2.6.x (protocols 27 to 29) is a sane server this module does
    /// not speak: a refusal at the gate that falls back and is remembered,
    /// never the corrupt-frame hard error it used to be.
    #[tokio::test]
    async fn protocols_27_and_29_are_refused_at_the_gate_and_remembered() {
        for version in [29u32, 27] {
            let endpoint = dialect_endpoint(&format!("rsync26-{version}.dialect.invalid"), "alice");
            let mut hello = encode_protocol_version(version).to_vec();
            hello.extend_from_slice(&7u32.to_le_bytes());
            let (res, argvs) = negotiate_scripted(&endpoint, vec![peer_sends(hello)]).await;
            let err = res.unwrap_err();
            assert_eq!(
                err.kind,
                AerorsyncErrorKind::UnsupportedVersion,
                "{version}: {err:?}"
            );
            assert_eq!(
                crate::aerorsync::fallback_policy::classify_fallback(&err, false),
                crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback,
                "{version}"
            );
            assert_eq!(argvs.len(), 1);
            assert!(peer_dialect::is_refused(&endpoint), "{version}");
        }
    }

    #[test]
    fn peer_dialect_remembers_legacy_until_a_session_negotiates() {
        let endpoint = dialect_endpoint("remember.dialect.invalid", "alice");
        assert!(!peer_dialect::is_known_legacy(&endpoint));
        peer_dialect::record_negotiation(endpoint.clone(), false);
        assert!(peer_dialect::is_known_legacy(&endpoint));
        let other_port = (
            "remember.dialect.invalid".to_string(),
            23,
            "alice".to_string(),
        );
        assert!(!peer_dialect::is_known_legacy(&other_port));
        let other_user = dialect_endpoint("remember.dialect.invalid", "bob");
        assert!(!peer_dialect::is_known_legacy(&other_user));
        peer_dialect::record_negotiation(endpoint.clone(), true);
        assert!(!peer_dialect::is_known_legacy(&endpoint));
    }

    #[tokio::test]
    async fn known_legacy_endpoint_failing_new_compress_is_retried_with_the_original_argv() {
        // The endpoint was legacy for an earlier session, but this account
        // reaches a 3.2+ rsync behind a wrapper that drops the session on
        // `--new-compress`. The entry goes, the original argv negotiates.
        let endpoint = dialect_endpoint("retry.dialect.invalid", "alice");
        peer_dialect::record_negotiation(endpoint.clone(), false);
        let (res, argvs) = negotiate_scripted(
            &endpoint,
            vec![
                peer_sends(Vec::new()),
                peer_sends(canonical_server_preamble_bytes()),
            ],
        )
        .await;
        res.expect("the original argv negotiates");
        assert_eq!(argvs.len(), 2, "{argvs:?}");
        assert!(asks_new_compress(&argvs[0]), "{argvs:?}");
        assert!(!asks_new_compress(&argvs[1]), "{argvs:?}");
        assert!(!peer_dialect::is_known_legacy(&endpoint));
    }

    #[tokio::test]
    async fn legacy_verdict_of_one_user_does_not_shape_another_users_session() {
        let alice = dialect_endpoint("per-user.dialect.invalid", "alice");
        let bob = dialect_endpoint("per-user.dialect.invalid", "bob");
        peer_dialect::record_negotiation(alice.clone(), false);
        let (res, argvs) =
            negotiate_scripted(&bob, vec![peer_sends(canonical_server_preamble_bytes())]).await;
        res.unwrap();
        assert_eq!(argvs.len(), 1, "{argvs:?}");
        assert!(!asks_new_compress(&argvs[0]), "{argvs:?}");
        assert!(peer_dialect::is_known_legacy(&alice));
    }

    #[tokio::test]
    async fn a_call_opens_at_most_two_sessions_when_new_compress_fails() {
        // Known legacy, the `--new-compress` session opens and the server
        // drops it, the original argv meets a peer that negotiates nothing:
        // no third session, and the error reported is the first one.
        let endpoint = dialect_endpoint("bound.dialect.invalid", "alice");
        peer_dialect::record_negotiation(endpoint.clone(), false);
        let (res, argvs) = negotiate_scripted(
            &endpoint,
            vec![
                peer_sends(Vec::new()),
                peer_sends(legacy_peer_capture(
                    "313-stock-download-z/capture_out.first64.bin",
                )),
            ],
        )
        .await;
        let err = res.unwrap_err();
        assert_eq!(argvs.len(), 2, "{argvs:?}");
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure, "{err:?}");
        assert!(!err.detail.contains("negotiates no algorithms"), "{err:?}");
        assert!(!peer_dialect::is_known_legacy(&endpoint));
    }

    #[tokio::test]
    async fn cancel_or_rejected_host_key_on_new_compress_is_not_retried() {
        for (index, error) in [
            AerorsyncError::cancelled("cancelled by the user"),
            AerorsyncError::new(AerorsyncErrorKind::HostKeyRejected, "host key mismatch"),
        ]
        .into_iter()
        .enumerate()
        {
            let endpoint = dialect_endpoint(&format!("no-retry-{index}.dialect.invalid"), "alice");
            peer_dialect::record_negotiation(endpoint.clone(), false);
            let kind = error.kind;
            let (res, argvs) =
                negotiate_scripted(&endpoint, vec![OpenRawStreamBehavior::FailWith(error)]).await;
            assert_eq!(res.unwrap_err().kind, kind);
            assert_eq!(argvs.len(), 1, "{kind:?}: {argvs:?}");
            assert!(peer_dialect::is_known_legacy(&endpoint), "{kind:?}");
        }
    }

    /// A session that never opened (TCP, handshake, authentication, channel)
    /// never carried the argv, so another argv changes nothing. On the
    /// libssh2 leg each open authenticates again: a retry would put a second
    /// refused login on the server for a revoked key.
    #[tokio::test]
    async fn a_new_compress_session_that_never_opened_is_not_retried() {
        let endpoint = dialect_endpoint("never-opened.dialect.invalid", "alice");
        peer_dialect::record_negotiation(endpoint.clone(), false);
        let (res, argvs) = negotiate_scripted(
            &endpoint,
            vec![
                OpenRawStreamBehavior::Fail("authentication failed".into()),
                peer_sends(canonical_server_preamble_bytes()),
            ],
        )
        .await;
        let err = res.unwrap_err();
        assert!(err.detail.contains("authentication failed"), "{err:?}");
        assert_eq!(argvs.len(), 1, "{argvs:?}");
        assert!(peer_dialect::is_known_legacy(&endpoint));
    }

    #[tokio::test]
    async fn a_protocol_refusal_under_new_compress_is_not_retried() {
        let endpoint = dialect_endpoint("refused-forced.dialect.invalid", "alice");
        peer_dialect::record_negotiation(endpoint.clone(), false);
        let (res, argvs) = negotiate_scripted(
            &endpoint,
            vec![
                peer_sends(protocol_30_hello()),
                peer_sends(canonical_server_preamble_bytes()),
            ],
        )
        .await;
        assert_eq!(
            res.unwrap_err().kind,
            AerorsyncErrorKind::UnsupportedVersion
        );
        assert_eq!(argvs.len(), 1, "{argvs:?}");
        assert!(asks_new_compress(&argvs[0]), "{argvs:?}");
        assert!(peer_dialect::is_refused(&endpoint));
    }

    #[tokio::test]
    async fn protocol_refusal_turns_the_endpoint_away_before_any_exec() {
        // A sync batch runs no probe: without the verdict every file would
        // pay a refused session against rsync 3.0.x.
        let endpoint = dialect_endpoint("refused.dialect.invalid", "alice");
        let (res, argvs) =
            negotiate_scripted(&endpoint, vec![peer_sends(protocol_30_hello())]).await;
        assert_eq!(
            res.unwrap_err().kind,
            AerorsyncErrorKind::UnsupportedVersion
        );
        assert_eq!(argvs.len(), 1);
        assert!(peer_dialect::is_refused(&endpoint));

        let (res, argvs) = negotiate_scripted(
            &endpoint,
            vec![peer_sends(canonical_server_preamble_bytes())],
        )
        .await;
        assert_eq!(
            res.unwrap_err().kind,
            AerorsyncErrorKind::UnsupportedVersion
        );
        assert!(argvs.is_empty(), "no session may open: {argvs:?}");

        let other_user = dialect_endpoint("refused.dialect.invalid", "bob");
        assert!(!peer_dialect::is_refused(&other_user));
    }

    #[test]
    fn protocol_refusal_expires() {
        let endpoint = dialect_endpoint("expiry.dialect.invalid", "alice");
        peer_dialect::record_refusal(endpoint.clone());
        let now = std::time::Instant::now();
        assert!(peer_dialect::is_refused_at(&endpoint, now));
        let later = now + peer_dialect::REFUSAL_TTL;
        assert!(!peer_dialect::is_refused_at(&endpoint, later));
        assert!(
            !peer_dialect::is_refused(&endpoint),
            "an expired verdict is dropped"
        );
    }

    #[tokio::test]
    async fn only_the_protocol_gate_records_a_refusal() {
        // A negotiating peer with an empty checksum list fails the
        // preamble for another reason: nothing about the endpoint's
        // protocol was learned.
        let endpoint = dialect_endpoint("other-failure.dialect.invalid", "alice");
        let inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: String::new(),
            compression_algos: "zstd none".to_string(),
            checksum_seed: 7,
            consumed: 0,
        });
        let (res, _) = negotiate_scripted(&endpoint, vec![peer_sends(inbound)]).await;
        assert_eq!(res.unwrap_err().kind, AerorsyncErrorKind::NegotiationFailed);
        assert!(!peer_dialect::is_refused(&endpoint));
        assert!(!peer_dialect::is_known_legacy(&endpoint));
    }

    #[tokio::test]
    async fn a_session_failing_before_its_preamble_does_not_inherit_a_refusal() {
        // One driver, two calls. The first meets protocol 30; the verdict
        // is then forgotten, and the second session fails at open. Its
        // failure says nothing about the protocol and must not be recorded
        // as a refusal carried over from the first.
        let endpoint = dialect_endpoint("stale.dialect.invalid", "alice");
        let config = MockTransportConfig::healthy_upload()
            .with_endpoint(&endpoint.0, endpoint.1, &endpoint.2)
            .with_raw_open_script(vec![
                peer_sends(protocol_30_hello()),
                OpenRawStreamBehavior::Fail("connection reset".into()),
            ]);
        let mut d = make_driver(MockRemoteShellTransport::new(config));
        let spec = RemoteCommandSpec::download("/r");
        assert_eq!(
            d.open_and_negotiate(&spec).await.unwrap_err().kind,
            AerorsyncErrorKind::UnsupportedVersion
        );
        peer_dialect::forget(&endpoint);
        assert_eq!(
            d.open_and_negotiate(&spec).await.unwrap_err().kind,
            AerorsyncErrorKind::TransportFailure
        );
        assert!(!peer_dialect::is_refused(&endpoint));
    }

    #[tokio::test]
    async fn receive_server_preamble_populates_driver_state() {
        let encoded = canonical_server_preamble_bytes();
        let mut d = make_driver(mock_transport());
        let consumed = d.receive_server_preamble(&encoded).await.unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(d.protocol_version(), 31);
        assert_eq!(d.compat_flags(), 0x87);
        assert_eq!(d.checksum_seed(), 0xDEAD_BEEF);
        assert_eq!(d.negotiated_checksum_algos(), "md5");
        assert_eq!(d.negotiated_compression_algos(), "none zstd");
        assert_eq!(d.phase(), AerorsyncSessionPhase::ClientPreambleRecvd);
    }

    /// CLAUDE-AV-B3-17: md5 winner maps to seeded Md5 with
    /// `proper_seed_order` from CF_CHKSUM_SEED_FIX (0x20).
    #[tokio::test]
    async fn block_strong_algo_maps_md5_with_seed_fix_flag() {
        let encoded = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87 | CF_CHKSUM_SEED_FIX,
            checksum_algos: "md5".to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
            checksum_algos: "xxh128 xxh3 xxh64 md5 md4".to_string(),
            compression_algos: "zstd none".to_string(),
        });
        d.receive_server_preamble(&encoded).await.unwrap();
        assert_eq!(d.negotiated_checksum_algo(), Some(MD5_ALGO_NAME));
        assert_eq!(
            d.block_strong_algo(),
            BlockStrongAlgo::Md5 {
                seed: 0xDEAD_BEEF,
                proper_seed_order: true,
            }
        );
    }

    /// CLAUDE-AV-B3-17: without CF_CHKSUM_SEED_FIX, md5 uses legacy
    /// seed order (data then seed).
    #[tokio::test]
    async fn block_strong_algo_maps_md5_legacy_seed_order_without_flag() {
        let encoded = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87, // no CF_CHKSUM_SEED_FIX
            checksum_algos: "md5".to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0xCAFE_BABE,
            consumed: 0,
        });
        let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
            checksum_algos: "xxh128 xxh3 xxh64 md5 md4".to_string(),
            compression_algos: "zstd none".to_string(),
        });
        d.receive_server_preamble(&encoded).await.unwrap();
        assert_eq!(
            d.block_strong_algo(),
            BlockStrongAlgo::Md5 {
                seed: 0xCAFE_BABE,
                proper_seed_order: false,
            }
        );
    }

    /// Every implemented xxhash winner maps to its seeded block-strong
    /// variant. The seed is widened from rsync's u32 wire field.
    #[tokio::test]
    async fn block_strong_algo_maps_all_xxhash_winners() {
        async fn algo(theirs: &str) -> BlockStrongAlgo {
            let encoded = encode_server_preamble(&ServerPreamble {
                protocol_version: 31,
                compat_flags: 0x87 | CF_CHKSUM_SEED_FIX,
                checksum_algos: theirs.to_string(),
                compression_algos: "none".to_string(),
                checksum_seed: 0x1111_2222,
                consumed: 0,
            });
            let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
                checksum_algos: "xxh128 xxh3 xxh64 md5 md4".to_string(),
                compression_algos: "zstd none".to_string(),
            });
            d.receive_server_preamble(&encoded).await.unwrap();
            d.block_strong_algo()
        }
        assert_eq!(
            algo("xxh128 md5").await,
            BlockStrongAlgo::Xxh128 { seed: 0x1111_2222 }
        );
        assert_eq!(
            algo("xxh64 md5").await,
            BlockStrongAlgo::Xxh64 { seed: 0x1111_2222 }
        );
        assert_eq!(
            algo("xxh3 xxh64 md5").await,
            BlockStrongAlgo::Xxh3_64 { seed: 0x1111_2222 }
        );
    }

    /// Y-RSC.3: md4 and sha1 winners map to their seeded block-strong
    /// variants. Neither carries `proper_seed_order`: the builtin
    /// CSUM_MD4 branch always appends the seed and the sha1 EVP branch
    /// always prepends it, regardless of CF_CHKSUM_SEED_FIX, so the
    /// mapping must be identical with and without the compat flag.
    #[tokio::test]
    async fn block_strong_algo_maps_md4_and_sha1_winners() {
        async fn algo(ours: &str, theirs: &str, compat_flags: i32) -> BlockStrongAlgo {
            let encoded = encode_server_preamble(&ServerPreamble {
                protocol_version: 31,
                compat_flags,
                checksum_algos: theirs.to_string(),
                compression_algos: "none".to_string(),
                checksum_seed: 0x1111_2222,
                consumed: 0,
            });
            let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
                checksum_algos: ours.to_string(),
                compression_algos: "zstd none".to_string(),
            });
            d.receive_server_preamble(&encoded).await.unwrap();
            d.block_strong_algo()
        }
        // md4 through the default advertisement (its last entry).
        for flags in [0x87, 0x87 | CF_CHKSUM_SEED_FIX] {
            assert_eq!(
                algo("xxh128 xxh3 xxh64 md5 md4", "md4", flags).await,
                BlockStrongAlgo::Md4 { seed: 0x1111_2222 },
                "md4 mapping must ignore CF_CHKSUM_SEED_FIX (flags {flags:#x})"
            );
        }
        // sha1 is not in the default advertisement; it becomes the
        // winner only under an `AEROFTP_RSYNC_CSUM_ALGOS`-shaped
        // override profile, mirrored here without touching process env.
        for flags in [0x87, 0x87 | CF_CHKSUM_SEED_FIX] {
            assert_eq!(
                algo("sha1", "xxh128 xxh3 xxh64 md5 md4 sha1 none", flags).await,
                BlockStrongAlgo::Sha1 { seed: 0x1111_2222 },
                "sha1 mapping must ignore CF_CHKSUM_SEED_FIX (flags {flags:#x})"
            );
        }
    }

    #[tokio::test]
    async fn download_signature_emit_uses_negotiated_xxh64_and_xxh3_digest_prefixes() {
        let payload = b"rsync-c-full-known-vector";
        let cases = [
            (
                XXH64_ALGO_NAME,
                vec![0x7e, 0x10, 0xc0, 0x64, 0xd4, 0x24, 0x98, 0xba],
            ),
            (
                XXH3_ALGO_NAME,
                vec![0x3a, 0x02, 0x2e, 0xf8, 0xca, 0xce, 0xd9, 0x6c],
            ),
        ];
        for (algorithm, full_digest) in cases {
            let inbound = encode_server_preamble(&ServerPreamble {
                protocol_version: 31,
                compat_flags: 0x87 | CF_CHKSUM_SEED_FIX,
                checksum_algos: algorithm.to_string(),
                compression_algos: "none".to_string(),
                checksum_seed: 0x1234_5678,
                consumed: 0,
            });
            let transport = mock_transport_with_raw_inbound(inbound);
            let mut driver = make_driver(transport).with_preamble_profile(PreambleProfile {
                checksum_algos: algorithm.to_string(),
                compression_algos: "none".to_string(),
            });
            driver
                .open_raw_stream_internal(&RemoteCommandSpec::capture_download(
                    "/remote/target.bin",
                ))
                .await
                .unwrap();
            driver
                .perform_preamble_exchange(31, algorithm, "none")
                .await
                .unwrap();
            let adapter = MockSigAdapter::with_fixed_signatures(
                payload.len(),
                vec![make_engine_sig(0, 0xA0A0_A0A0, 0, payload.len() as u32)],
            );
            driver
                .send_signature_phase_single_file(payload, &adapter)
                .await
                .unwrap();
            assert_eq!(driver.sent_signatures().len(), 1);
            assert_eq!(
                driver.sent_signatures()[0].strong,
                full_digest[..SMALL_BASIS_S2LENGTH as usize],
                "{algorithm} signature must emit the negotiated digest before protocol truncation"
            );
        }
    }

    /// Y-RSC.3: download-side signature emit for md4 and sha1 winners.
    /// Same shape as the xxh64/xxh3 twin above; expected full digests
    /// come from the independent python oracle (seed 0x1234_5678, md4
    /// data-then-seed, sha1 seed-then-data) so the truncated wire
    /// prefix pins both the algorithm and the seeding order.
    #[tokio::test]
    async fn download_signature_emit_uses_negotiated_md4_and_sha1_digest_prefixes() {
        let payload = b"rsync-c-full-known-vector";
        let cases = [
            (
                MD4_ALGO_NAME,
                vec![
                    0x0d, 0xb1, 0x55, 0xf2, 0x6e, 0x0a, 0x15, 0x05, 0xe4, 0x3d, 0x71, 0xe3, 0xd4,
                    0x1a, 0x85, 0x76,
                ],
            ),
            (
                SHA1_ALGO_NAME,
                vec![
                    0x74, 0x00, 0xfb, 0x71, 0x8f, 0x54, 0x61, 0xb7, 0x36, 0x9d, 0x7c, 0x4a, 0x81,
                    0x0b, 0xad, 0x6e, 0xdf, 0x85, 0x44, 0x9a,
                ],
            ),
        ];
        for (algorithm, full_digest) in cases {
            let inbound = encode_server_preamble(&ServerPreamble {
                protocol_version: 31,
                compat_flags: 0x87 | CF_CHKSUM_SEED_FIX,
                checksum_algos: algorithm.to_string(),
                compression_algos: "none".to_string(),
                checksum_seed: 0x1234_5678,
                consumed: 0,
            });
            let transport = mock_transport_with_raw_inbound(inbound);
            let mut driver = make_driver(transport).with_preamble_profile(PreambleProfile {
                checksum_algos: algorithm.to_string(),
                compression_algos: "none".to_string(),
            });
            driver
                .open_raw_stream_internal(&RemoteCommandSpec::capture_download(
                    "/remote/target.bin",
                ))
                .await
                .unwrap();
            driver
                .perform_preamble_exchange(31, algorithm, "none")
                .await
                .unwrap();
            let adapter = MockSigAdapter::with_fixed_signatures(
                payload.len(),
                vec![make_engine_sig(0, 0xA0A0_A0A0, 0, payload.len() as u32)],
            );
            driver
                .send_signature_phase_single_file(payload, &adapter)
                .await
                .unwrap();
            assert_eq!(driver.sent_signatures().len(), 1);
            assert_eq!(
                driver.sent_signatures()[0].strong,
                full_digest[..SMALL_BASIS_S2LENGTH as usize],
                "{algorithm} signature must emit the negotiated digest before protocol truncation"
            );
        }
    }

    /// A driver past the preamble, ready to sign a download basis.
    async fn driver_ready_to_sign() -> AerorsyncDriver<MockRemoteShellTransport> {
        let inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87 | CF_CHKSUM_SEED_FIX,
            checksum_algos: XXH128_ALGO_NAME.to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0x1234_5678,
            consumed: 0,
        });
        let mut driver = make_driver(mock_transport_with_raw_inbound(inbound));
        driver
            .open_raw_stream_internal(&RemoteCommandSpec::capture_download("/remote/target.bin"))
            .await
            .unwrap();
        driver
            .perform_preamble_exchange(31, XXH128_ALGO_NAME, "none")
            .await
            .unwrap();
        driver
    }

    /// A download signs its basis with as many strong-sum bytes as rsync
    /// would for that size, not with a fixed two. With two, a sender
    /// scanning a large changed file takes a new window for an old block
    /// often enough to matter: measured against rsync 3.2.7 on 50 MiB, block
    /// 2190 of the basis matched unrelated data on the rolling sum and two
    /// strong bytes, the rebuilt file failed its checksum, and the whole
    /// delta was thrown away.
    #[tokio::test]
    async fn download_signatures_take_more_strong_bytes_as_the_basis_grows() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;
        // rsync's lengths for a square-root block: 2 bytes at 1 MiB, 3 from
        // 32 MiB on.
        for (len, expected) in [(1usize << 20, 2i32), (32 << 20, 3)] {
            let adapter = CurrentDeltaSyncBridge::new();
            let mut streamed = driver_ready_to_sign().await;
            streamed
                .send_signature_phase_from_baseline(
                    &mut MemoryBaseline::new(vec![0u8; len]),
                    &adapter,
                )
                .await
                .unwrap();
            let head = *streamed.sent_sum_head().expect("a sum head went out");
            assert_eq!(head.checksum_length, expected, "streamed, {len} bytes");
            assert_eq!(streamed.sent_signatures().len(), head.count as usize);
            assert!(
                streamed
                    .sent_signatures()
                    .iter()
                    .all(|block| block.strong.len() == expected as usize),
                "every block carries the length the head states, {len} bytes"
            );

            let data = vec![0u8; len];
            let block_size = adapter.compute_block_size(len as u64);
            let bulk_adapter = MockSigAdapter::with_fixed_signatures(
                block_size,
                vec![make_engine_sig(0, 0, 0, block_size as u32)],
            );
            let mut bulk = driver_ready_to_sign().await;
            bulk.send_signature_phase_single_file(&data, &bulk_adapter)
                .await
                .unwrap();
            assert_eq!(
                bulk.sent_sum_head().map(|h| h.checksum_length),
                Some(expected),
                "bulk, {len} bytes"
            );
            assert_eq!(bulk.sent_signatures()[0].strong.len(), expected as usize);
        }
    }

    /// CLAUDE-AV-B3-12. Pins rsync 3.2.7 `compat.c::parse_negotiate_str`:
    /// the winner is the first algorithm in OUR priority-ordered
    /// advertisement that the peer also advertised, NOT the head of the
    /// peer's list and NOT merely "the peer mentioned xxh128 somewhere".
    /// The download-side whole-file verify keys off this, so getting the
    /// rule wrong either disables the guard or breaks interop.
    #[tokio::test]
    async fn negotiated_checksum_algo_picks_first_of_our_list_present_in_peers() {
        async fn negotiate(ours: &str, theirs: &str) -> Option<String> {
            let encoded = encode_server_preamble(&ServerPreamble {
                protocol_version: 31,
                compat_flags: 0x87,
                checksum_algos: theirs.to_string(),
                compression_algos: "none zstd".to_string(),
                checksum_seed: 0xDEAD_BEEF,
                consumed: 0,
            });
            let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
                checksum_algos: ours.to_string(),
                compression_algos: "zstd none".to_string(),
            });
            d.receive_server_preamble(&encoded).await.unwrap();
            d.negotiated_checksum_algo().map(str::to_string)
        }

        let default_ours = "xxh128 xxh3 xxh64 md5 md4";

        // Stock rsync 3.2.7+ advertises xxh128 first: it wins, guard armed.
        assert_eq!(
            negotiate(default_ours, "xxh128 xxh3 xxh64 md5 md4").await,
            Some("xxh128".to_string())
        );
        // OUR order decides, not the peer's: the peer leads with md5 but
        // still offers xxh128, so xxh128 (our top choice) wins.
        assert_eq!(
            negotiate(default_ours, "md5 xxh128").await,
            Some("xxh128".to_string())
        );
        // The canonical fixture peer: no xxh128 on offer, so our next
        // common choice wins and the verify must stay disarmed.
        assert_eq!(
            negotiate(default_ours, "md5 xxh64").await,
            Some("xxh64".to_string())
        );
        // md5-only peer: md5 wins. This is the interop case that a naive
        // "assume xxh128" verify would have broken on every file.
        assert_eq!(
            negotiate(default_ours, "md5 md4").await,
            Some("md5".to_string())
        );
        // A peer that skipped the negotiated strings entirely.
        assert_eq!(negotiate(default_ours, "").await, None);
        // No common ground at all.
        assert_eq!(negotiate("xxh128", "md5 md4").await, None);
        // `with_env_overrides` can retune what we advertise: if we stop
        // leading with xxh128, the rule must follow our real list rather
        // than a hardcoded assumption.
        assert_eq!(
            negotiate("md5 xxh128", "xxh128 md5").await,
            Some("md5".to_string())
        );
        // Substring safety: "xxh128" must not be matched by a peer that
        // only offers "xxh12" or "xxh1284".
        assert_eq!(negotiate("xxh128", "xxh12 xxh1284").await, None);
    }

    #[tokio::test]
    async fn negotiated_zlibx_winner_routes_to_deflate_codec() {
        let encoded = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x01ff,
            checksum_algos: "md5 md4 none".to_string(),
            compression_algos: "zlibx zlib none".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
            checksum_algos: "xxh128 xxh3 xxh64 md5 md4 none".to_string(),
            compression_algos: "zstd lz4 zlibx zlib none".to_string(),
        });

        d.receive_server_preamble(&encoded).await.unwrap();

        assert_eq!(d.negotiated_compression_algo(), Some("zlibx"));
        assert_eq!(d.literal_compression(), LiteralCompression::Deflate);
    }

    /// Build a driver carrying the real default advertisement and feed it
    /// a server preamble offering `peer_algos`.
    async fn negotiate_compression_with_default_profile(
        peer_algos: &str,
    ) -> (Option<String>, LiteralCompression) {
        let encoded = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x01ff,
            checksum_algos: "md5 md4 none".to_string(),
            compression_algos: peer_algos.to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        // Deliberately the real default, not a hand-written profile: the
        // whole point of these pins is what we ship, not what a test can
        // construct.
        let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile::default());
        d.receive_server_preamble(&encoded).await.unwrap();
        let winner = d.negotiated_compression_algo().map(|s| s.to_string());
        (winner, d.literal_compression())
    }

    /// The defect this pins, in one sentence: stock rsync ranks `lz4`
    /// above `zlibx`, this module has no lz4 codec at all, and the winner
    /// is the first name in OUR list the peer also has. So mirroring
    /// stock's advertisement made a peer built with lz4 but without zstd
    /// hand us a codec we cannot drive while a working one sat one
    /// position lower, and the transfer fell back to the classic wrapper
    /// for no reason but our own advertisement.
    #[tokio::test]
    async fn lz4_capable_peer_without_zstd_still_lands_on_zlibx() {
        let (winner, codec) =
            negotiate_compression_with_default_profile("lz4 zlibx zlib none").await;
        assert_eq!(winner.as_deref(), Some("zlibx"));
        assert_eq!(codec, LiteralCompression::Deflate);
    }

    /// A peer offering only the one deflate family we decline must end up
    /// on uncompressed literals, which is a working delta transfer, not on
    /// a typed error that costs the whole native path. This is what the
    /// trailing `none` in our advertisement buys.
    #[tokio::test]
    async fn zlib_only_peer_lands_on_uncompressed_literals_not_a_typed_error() {
        let (winner, codec) = negotiate_compression_with_default_profile("zlib none").await;
        assert_eq!(winner.as_deref(), Some("none"));
        assert_eq!(codec, LiteralCompression::None);
    }

    /// The trailing `none` guarantees an intersection only while the peer
    /// advertises `none` as well, which every stock rsync does by default.
    /// A peer whose list was narrowed without it (`RSYNC_COMPRESS_LIST=lz4`)
    /// shares no name with ours: no winner is negotiated, and the literals
    /// fall to the raw grammar rather than to a codec we cannot drive. The
    /// README states this limit; this test keeps the statement true.
    #[tokio::test]
    async fn peer_without_none_and_no_common_name_negotiates_no_winner() {
        let (winner, codec) = negotiate_compression_with_default_profile("lz4").await;
        assert_eq!(winner, None);
        assert_eq!(codec, LiteralCompression::None);
    }

    /// The property, rather than another example: whatever a peer
    /// advertises, the default profile must never negotiate a codec this
    /// module cannot drive. So a future name added to our advertisement
    /// without a codec fails here instead of against a stranger's NAS.
    ///
    /// Two sweeps, because either one alone has a blind spot. The subset
    /// sweep covers every combination a stock rsync can offer, but it is
    /// anchored to a hardcoded list: a codec added to our advertisement
    /// that stock does not know (say a future `brotli`) would never be
    /// offered by it, and the test would stay green while advertising
    /// something undrivable, which is exactly the failure it exists to
    /// catch. The second sweep closes that by driving the advertisement
    /// itself: every token we ship is offered alone, so it must both win
    /// and be drivable.
    #[tokio::test]
    async fn default_advertisement_never_yields_a_codec_we_cannot_drive() {
        const STOCK: [&str; 5] = ["zstd", "lz4", "zlibx", "zlib", "none"];
        for mask in 0u32..(1 << STOCK.len()) {
            let peer: Vec<&str> = STOCK
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, n)| *n)
                .collect();
            let (winner, codec) = negotiate_compression_with_default_profile(&peer.join(" ")).await;
            assert!(
                !matches!(codec, LiteralCompression::Unsupported(_)),
                "peer advertising {peer:?} negotiated {winner:?}, which the default \
                 advertisement must never allow: {codec:?}"
            );
        }

        // Driven from what we actually ship, not from a list beside it.
        for ours in PreambleProfile::default()
            .compression_algos
            .split_whitespace()
        {
            let (winner, codec) = negotiate_compression_with_default_profile(ours).await;
            assert_eq!(
                winner.as_deref(),
                Some(ours),
                "a peer offering only {ours:?} must negotiate it, since we advertise it"
            );
            assert!(
                !matches!(codec, LiteralCompression::Unsupported(_)),
                "the default advertisement carries {ours:?}, which nothing here can \
                 drive: {codec:?}. Either add the codec or stop advertising the name"
            );
        }
    }

    /// The `Unsupported` arm is unreachable through the default profile by
    /// construction, so it keeps its own pin through the documented escape
    /// hatch. Without this, making the default safe would silently delete
    /// the coverage of the typed-error path that the classic fallback
    /// depends on.
    #[tokio::test]
    async fn forcing_zlib_through_the_env_shaped_profile_still_takes_the_typed_error() {
        let encoded = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x01ff,
            checksum_algos: "md5 md4 none".to_string(),
            compression_algos: "zlib none".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
            checksum_algos: "xxh128 xxh3 xxh64 md5 md4".to_string(),
            // What AEROFTP_RSYNC_COMPRESS_ALGOS="zstd lz4 zlibx zlib"
            // produces: stock's list restored by hand.
            compression_algos: "zstd lz4 zlibx zlib".to_string(),
        });

        d.receive_server_preamble(&encoded).await.unwrap();

        assert_eq!(d.negotiated_compression_algo(), Some("zlib"));
        assert_eq!(
            d.literal_compression(),
            LiteralCompression::Unsupported("zlib".to_string())
        );
    }

    async fn resolve_checksum(
        ours: &str,
        theirs: &str,
    ) -> Result<FileChecksumKind, AerorsyncError> {
        let encoded = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: theirs.to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0,
            consumed: 0,
        });
        let mut d = make_driver(mock_transport()).with_preamble_profile(PreambleProfile {
            checksum_algos: ours.to_string(),
            compression_algos: "none".to_string(),
        });
        d.receive_server_preamble(&encoded).await.unwrap();
        d.resolved_file_checksum_kind()
    }

    fn assert_checksum_negotiation_failed(err: &AerorsyncError, named: &str) {
        assert_eq!(err.kind, AerorsyncErrorKind::NegotiationFailed);
        assert!(
            err.detail.contains(named),
            "NegotiationFailed must name {named:?}: {}",
            err.detail
        );
    }

    /// Every name we advertise by default is a codec this client can drive.
    #[tokio::test]
    async fn default_checksum_advertisement_names_are_all_driveable() {
        let default = PreambleProfile::default().checksum_algos;
        for name in default.split_whitespace() {
            let kind = resolve_checksum(&default, name)
                .await
                .unwrap_or_else(|err| panic!("{name} must be driveable, got {err:?}"));
            assert_eq!(
                kind.wire_len(),
                match name {
                    XXH128_ALGO_NAME | MD5_ALGO_NAME | MD4_ALGO_NAME => 16,
                    XXH3_ALGO_NAME | XXH64_ALGO_NAME => 8,
                    other => panic!("unexpected default checksum name {other}"),
                },
                "{name} wire width must follow the implemented codec"
            );
        }
    }

    /// sha1 is omitted from the default advertisement but remains a
    /// first-class override winner.
    #[tokio::test]
    async fn sha1_override_winner_remains_driveable() {
        let kind = resolve_checksum(SHA1_ALGO_NAME, SHA1_ALGO_NAME)
            .await
            .expect("sha1 must stay driveable");
        assert_eq!(kind, FileChecksumKind::Sha1);
        assert_eq!(kind.wire_len(), 20);
    }

    /// Named unsupported winners fail as NegotiationFailed. Widths from
    /// rsync's `csum_len_for_type` are not a codec promise here.
    #[tokio::test]
    async fn named_unsupported_checksum_winners_fail_negotiation() {
        for name in ["none", "sha256", "sha512", "xxhash", "bogus-csum"] {
            let err = resolve_checksum(name, name)
                .await
                .expect_err(&format!("{name} must not be treated as a codec"));
            assert_checksum_negotiation_failed(&err, name);
        }
    }

    /// Two non-empty lists with no intersection fail closed instead of
    /// silently assuming xxh128.
    #[tokio::test]
    async fn disjoint_non_empty_checksum_lists_fail_negotiation() {
        let err = resolve_checksum("xxh128", "md5 md4")
            .await
            .expect_err("disjoint non-empty lists must fail");
        assert_eq!(err.kind, AerorsyncErrorKind::NegotiationFailed);
        assert!(
            err.detail.contains("no common algorithm"),
            "disjoint lists must not be described as a named codec: {}",
            err.detail
        );
    }

    /// A negotiating peer (CF_VARINT_FLIST_FLAGS on) that sends an empty
    /// checksum list leaves no algorithm, and the session is refused.
    /// Until 2026-09-25 this test pinned the opposite, xxh128, which the
    /// trailer guard then read as "no algorithm" and skipped verification.
    /// Only a driver whose preamble never ran keeps the xxh128 default.
    #[tokio::test]
    async fn empty_checksum_list_is_refused_and_only_no_preamble_keeps_xxh128() {
        let err = resolve_checksum(PreambleProfile::default().checksum_algos.as_str(), "")
            .await
            .expect_err("an empty list from a negotiating peer must be refused");
        assert_eq!(err.kind, AerorsyncErrorKind::NegotiationFailed);

        let d = make_driver(mock_transport());
        assert_eq!(
            d.negotiated_file_checksum_len()
                .expect("a driver whose preamble never ran"),
            A2_3_FILE_CHECKSUM_LEN,
            "no preamble keeps the historical xxh128 default"
        );
    }

    /// CLAUDE-AV-B3-18: supported winners keep their real wire widths.
    /// The xxh3 naming trap is intentional: `xxh3` is the 64-bit,
    /// 8-byte variant, while `xxh128` is 16 bytes.
    #[tokio::test]
    async fn file_checksum_len_follows_the_implemented_algorithm() {
        let cases = [
            (XXH128_ALGO_NAME, 16),
            (XXH3_ALGO_NAME, 8),
            (XXH64_ALGO_NAME, 8),
            (MD5_ALGO_NAME, 16),
            (MD4_ALGO_NAME, 16),
            (SHA1_ALGO_NAME, 20),
        ];
        for (algorithm, expected_len) in cases {
            let kind = resolve_checksum(algorithm, algorithm)
                .await
                .unwrap_or_else(|err| panic!("{algorithm} must resolve, got {err:?}"));
            assert_eq!(
                kind.wire_len(),
                expected_len,
                "{algorithm} must use a {expected_len}-byte file checksum"
            );
        }
    }

    /// Unsupported checksum winners fail inside `perform_preamble_exchange`
    /// after the client preamble and before any file-list bytes.
    #[tokio::test]
    async fn unsupported_checksum_winner_fails_before_file_list_bytes() {
        let ours = "none";
        let inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: ours.to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0,
            consumed: 0,
        });
        let expected_client = encode_client_preamble(&ClientPreamble {
            protocol_version: 31,
            checksum_algos: ours.to_string(),
            compression_algos: "none".to_string(),
            consumed: 0,
        });
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport).with_preamble_profile(PreambleProfile {
            checksum_algos: ours.to_string(),
            compression_algos: "none".to_string(),
        });
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_upload("/remote/target.bin"))
            .await
            .unwrap();
        let err = d
            .perform_preamble_exchange(31, ours, "none")
            .await
            .expect_err("none must fail after the preamble");
        assert_checksum_negotiation_failed(&err, "none");
        assert!(!d.committed(), "preamble rejection is pre-commit");
        let guard = last_raw_outbound.lock().unwrap();
        let outbound_arc = guard.as_ref().expect("raw stream must have opened");
        let outbound = outbound_arc.lock().unwrap().clone();
        assert_eq!(
            outbound, expected_client,
            "a rejected checksum winner must not emit file-list bytes"
        );
    }

    /// The upload drive path uses the same preamble validator, so a
    /// named unsupported winner never reaches file-list construction.
    #[tokio::test]
    async fn drive_upload_rejects_unsupported_checksum_before_file_list() {
        let ours = "none";
        let inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: ours.to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0,
            consumed: 0,
        });
        let expected_client = encode_client_preamble(&ClientPreamble {
            protocol_version: 31,
            checksum_algos: ours.to_string(),
            compression_algos: "none".to_string(),
            consumed: 0,
        });
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport).with_preamble_profile(PreambleProfile {
            checksum_algos: ours.to_string(),
            compression_algos: "none".to_string(),
        });
        let err = d
            .drive_upload_through_delta(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                b"payload",
                &MockSigAdapter::default(),
                &mut CollectingSink::default(),
            )
            .await
            .expect_err("drive_upload must fail on checksum none");
        assert_checksum_negotiation_failed(&err, "none");
        assert!(!d.committed(), "unsupported checksum is pre-commit");
        let guard = last_raw_outbound.lock().unwrap();
        let outbound_arc = guard.as_ref().expect("raw stream must have opened");
        let outbound = outbound_arc.lock().unwrap().clone();
        assert_eq!(
            outbound, expected_client,
            "drive_upload must stop before file-list bytes"
        );
    }

    #[test]
    fn unsupported_checksum_error_stays_on_the_classic_fallback_allowlist() {
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};
        let err = unsupported_checksum_error("none");
        assert_eq!(err.kind, AerorsyncErrorKind::NegotiationFailed);
        assert_eq!(
            classify_fallback(&err, false),
            FallbackVerdict::AttemptClassicSftpFallback
        );
        assert_eq!(
            classify_fallback(&err, true),
            FallbackVerdict::HardError,
            "post-commit NegotiationFailed must not silently retry"
        );
    }

    #[tokio::test]
    async fn receive_server_preamble_on_malformed_bytes_marks_failed() {
        let mut d = make_driver(mock_transport());
        let err = d.receive_server_preamble(&[0x01]).await.unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(err.detail.contains("server preamble"));
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    #[tokio::test]
    async fn driver_preamble_exchange_round_trip_matches_frozen_oracle_server_side() {
        let Some(frozen) = RealRsyncBaselineByteTranscript::try_load_frozen() else {
            eprintln!("frozen oracle missing: driver preamble pin skipped");
            return;
        };
        let mut d = make_driver(mock_transport());
        let consumed = d
            .receive_server_preamble(&frozen.upload_server_to_client)
            .await
            .expect("driver must decode frozen server preamble");
        assert!(consumed > 0);
        let re_encoded = encode_server_preamble(&ServerPreamble {
            protocol_version: d.protocol_version(),
            compat_flags: d.compat_flags(),
            checksum_algos: d.negotiated_checksum_algos().to_string(),
            compression_algos: d.negotiated_compression_algos().to_string(),
            checksum_seed: d.checksum_seed(),
            consumed: 0,
        });
        assert_eq!(
            re_encoded.as_slice(),
            &frozen.upload_server_to_client[..consumed],
            "driver round-trip must be byte-identical to frozen oracle prefix"
        );
    }

    #[test]
    fn cancel_handle_returns_clone_sharing_flag() {
        let d = make_driver(mock_transport());
        let h1 = d.cancel_handle();
        let h2 = d.cancel_handle();
        assert!(!h1.requested());
        h1.cancel();
        assert!(h2.requested());
        assert!(d.cancel_handle().requested());
    }

    // ---- A2.1 tests ------------------------------------------------------

    #[tokio::test]
    async fn driver_upload_writes_preamble_then_filelist_then_terminator() {
        // Inbound: server preamble + a minimal synthetic signature
        // phase (upload path in A2.2 drains ndx+iflags+sum_head+blocks
        // after the file list: without these bytes the test would
        // fail with TransportFailure instead of the expected stub
        // frontier.)
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0xAAAAAAAA, 0x11, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        // Stub frontier: sum_head not yet wired.
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);
        // A2.3: drive_upload now crosses the PreCommit/PostCommit boundary
        // during the delta phase. MockSigAdapter returns an empty plan
        // which still emits END_FLAG + file_checksum, counting as
        // "first delta material written" → committed flips true.
        assert!(d.committed());

        // Outbound bytes = encode_client_preamble + mux(entry) + mux(terminator)
        let guard = last_raw_outbound.lock().unwrap();
        let outbound_arc = guard.as_ref().expect("raw stream must have been opened");
        let outbound = outbound_arc.lock().unwrap().clone();

        let expected_client = encode_client_preamble(&ClientPreamble {
            protocol_version: 31,
            // B.2: rsync wire protocol uses SPACE-separated algo lists
            // in priority-descending order. The previous pin
            // ("md5,xxh64,xxh128" / "none,zstd") mirrored the pre-B.2
            // driver implementation that stock rsync 3.4.1 rejects as a
            // single unknown algorithm. The values below match the
            // post-fix driver (and the live wire observed against
            // rsync 3.4.1 / protocol 32).
            checksum_algos: PreambleProfile::default().checksum_algos,
            compression_algos: PreambleProfile::default().compression_algos,
            consumed: 0,
        });
        assert_eq!(
            &outbound[..expected_client.len()],
            expected_client.as_slice(),
            "client preamble prefix mismatch"
        );

        // B.2: the driver now coalesces entry + terminator +
        // NDX_FLIST_EOF marker into a SINGLE MSG_DATA frame, mirroring
        // the frozen oracle's first 67-byte mux frame layout. Reconstruct
        // the expected payload accordingly.
        let opts = FileListDecodeOptions {
            protocol: d.protocol_version(),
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
        };
        let mut expected_entry = sample_file_list_entry("target.bin");
        expected_entry.checksum = FileChecksumKind::Md5.digest(&[]);
        let entry_bytes =
            encode_file_list_entry(&expected_entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);
        let mut ndx_state = NdxState::default();
        let ndx_bytes = encode_ndx(NDX_FLIST_EOF, &mut ndx_state);
        let mut single_payload = Vec::new();
        single_payload.extend_from_slice(&entry_bytes);
        single_payload.extend_from_slice(&term_bytes);
        single_payload.extend_from_slice(&ndx_bytes);
        let expected_tail = mux_frame(MuxTag::Data, &single_payload);

        // A2.3: after the file list the driver also emits the delta
        // phase (END_FLAG + 16-byte checksum trailer wrapped in a mux
        // frame) so the byte-for-byte match is only valid on the prefix
        // through the file-list terminator.
        let suffix_start = expected_client.len();
        assert_eq!(
            &outbound[suffix_start..suffix_start + expected_tail.len()],
            expected_tail.as_slice(),
            "mux-wrapped file list tail mismatch (entry + terminator + NDX_FLIST_EOF coalesced)"
        );
    }

    #[tokio::test]
    async fn write_data_frame_chunks_oversized_payload_wire_safely() {
        // Fix B regression (APPENDIX-AERORSYNC-DELTA-REDESIGN): a logical
        // MSG_DATA payload larger than the 24-bit mux length field must be
        // split into <= MSG_DATA_MAX frames whose concatenation reassembles to
        // the original. At or below the bound it must still go out as a single
        // frame, byte-identical to the pre-chunking driver. Before this an
        // oversized payload was rejected with InvalidFrame, failing every
        // brand-new upload larger than ~16 MiB outright (classic fallback
        // suppressed = data loss).
        use crate::aerorsync::real_wire::{MuxPoll, MuxStreamReader};

        const MAX: usize = AerorsyncDriver::<MockRemoteShellTransport>::MSG_DATA_MAX;

        async fn data_frames_for(payload: &[u8]) -> Vec<Vec<u8>> {
            let transport = mock_transport_with_raw_inbound(Vec::new());
            let last_raw_outbound = transport.last_raw_outbound.clone();
            let mut d = make_driver(transport);
            d.open_raw_stream_internal(&RemoteCommandSpec::capture_upload("/remote/big.bin"))
                .await
                .expect("raw stream opens");
            d.write_data_frame(payload).await.expect("write_data_frame");
            let outbound = {
                let guard = last_raw_outbound.lock().unwrap();
                guard.as_ref().expect("raw stream was opened").clone()
            };
            let bytes = outbound.lock().unwrap().clone();
            // Reassemble through the same reader the receiver uses: it pops one
            // Data frame at a time, exactly as the driver receive loops do.
            let mut reader = MuxStreamReader::new();
            reader.feed(&bytes);
            let mut frames = Vec::new();
            while let Some(res) = reader.poll_frame() {
                match res.expect("well-formed mux frame") {
                    MuxPoll::Data(p) => frames.push(p),
                    other => panic!("expected MSG_DATA frame, got {other:?}"),
                }
            }
            frames
        }

        // Below the bound: one frame, identical bytes.
        let small = vec![0xABu8; 4096];
        let f = data_frames_for(&small).await;
        assert_eq!(f.len(), 1, "<= MSG_DATA_MAX must be a single frame");
        assert_eq!(f[0], small);

        // Exactly at the bound: still a single frame.
        let at = vec![0x5Au8; MAX];
        let f = data_frames_for(&at).await;
        assert_eq!(f.len(), 1, "== MSG_DATA_MAX must be a single frame");
        assert_eq!(f[0].len(), MAX);

        // Over the bound: 2*MAX + 12345 -> three frames, each <= MAX,
        // reassembling to the original. The positional byte pattern proves the
        // frames stay in order.
        let big_len = MAX * 2 + 12_345;
        let big: Vec<u8> = (0..big_len).map(|i| (i % 251) as u8).collect();
        let f = data_frames_for(&big).await;
        assert_eq!(f.len(), 3, "2*MAX + 12345 must be three frames");
        assert!(
            f.iter().all(|fr| !fr.is_empty() && fr.len() <= MAX),
            "every frame must fit the 24-bit length field"
        );
        assert_eq!(
            f.concat(),
            big,
            "frames must reassemble to the original payload"
        );
    }

    /// Data frames a raw outbound capture carries, in order.
    fn captured_data_frames(
        last_raw_outbound: &std::sync::Arc<
            std::sync::Mutex<Option<crate::aerorsync::mock::RawOutboundBuffer>>,
        >,
    ) -> Vec<Vec<u8>> {
        use crate::aerorsync::real_wire::{MuxPoll, MuxStreamReader};
        let outbound = {
            let guard = last_raw_outbound.lock().unwrap();
            guard.as_ref().expect("raw stream opened").clone()
        };
        let bytes = outbound.lock().unwrap().clone();
        let mut reader = MuxStreamReader::new();
        reader.feed(&bytes);
        let mut frames = Vec::new();
        while let Some(res) = reader.poll_frame() {
            if let MuxPoll::Data(p) = res.expect("well-formed mux frame") {
                frames.push(p);
            }
        }
        frames
    }

    #[tokio::test]
    async fn write_slab_with_progress_reports_the_slab_share_of_each_frame() {
        // With a progress sink attached, an upload slab goes out in
        // PROGRESS_CHUNK frames and the sink hears, after each, the share of
        // the slab's source bytes that the written share of its payload
        // stands for, ending exactly at the slab end. The frames reassemble to
        // the payload. Without a sink the slab stays one frame, as before.
        use std::sync::{Arc, Mutex};

        type Driver = AerorsyncDriver<MockRemoteShellTransport>;
        let mib = 1024 * 1024u64;
        let (from, to, source_len) = (10 * mib, 12 * mib, 16 * mib);
        let payload_len = Driver::PROGRESS_CHUNK * 3 + 128 * 1024;
        let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();

        let calls: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_for_sink = calls.clone();
        let sink: crate::aerorsync::progress::ProgressSink = Box::new(move |transferred, total| {
            calls_for_sink.lock().unwrap().push((transferred, total));
        });
        let transport = mock_transport_with_raw_inbound(Vec::new());
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport).with_progress_sink(Some(sink));
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_upload("/remote/big.bin"))
            .await
            .expect("raw stream opens");
        d.write_slab_with_progress(&payload, from, to, source_len)
            .await
            .expect("slab send with progress");

        let frames = captured_data_frames(&last_raw_outbound);
        assert_eq!(frames.len(), 4, "three full frames and the rest");
        assert!(frames.iter().all(|f| f.len() <= Driver::PROGRESS_CHUNK));
        assert_eq!(frames.concat(), payload, "frames reassemble to the payload");

        let reports = calls.lock().unwrap().clone();
        assert_eq!(
            reports.len(),
            frames.len(),
            "one report per frame: {reports:?}"
        );
        assert!(
            reports
                .iter()
                .all(|&(sent, total)| sent > from && sent <= to && total == source_len),
            "{reports:?}"
        );
        assert!(reports.windows(2).all(|w| w[0].0 < w[1].0), "{reports:?}");
        assert_eq!(
            reports.last().unwrap().0,
            to,
            "the last frame ends the slab"
        );

        let transport = mock_transport_with_raw_inbound(Vec::new());
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport);
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_upload("/remote/big.bin"))
            .await
            .expect("raw stream opens");
        d.write_slab_with_progress(&payload, from, to, source_len)
            .await
            .expect("slab send without progress");
        assert_eq!(
            captured_data_frames(&last_raw_outbound),
            vec![payload],
            "without a sink the slab is one frame, as before"
        );
    }

    #[tokio::test]
    async fn driver_download_decodes_filelist_single_entry() {
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry = sample_file_list_entry_sized("target.bin", 0);
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);

        // A2.3: drive_download now proceeds into the delta phase. Append
        // an empty delta stream (END_FLAG + checksum trailer) so the
        // driver reaches the stub frontier instead of stalling on an
        // empty inbound stream. MRSYNC01 cond. 4: the trailer is verified
        // against the negotiated digest of the (empty) reconstruction.
        let empty_delta = encode_delta_stream(&DeltaStreamReport {
            ops: Vec::new(),
            file_checksum: FileChecksumKind::Md5.digest(&[]),
        });
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        // The sender announces the file (ndx + iflags + sum_head) before
        // its tokens; without it the stream is not a transfer at all.
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(0, 1024)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &empty_delta));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);
        assert_eq!(d.file_list().len(), 1);
        assert_eq!(d.file_list()[0].path, b"target.bin");
        assert_eq!(d.file_list()[0].size, 0);
        assert!(!d.committed());
    }

    /// A sender that ends the file list with a nonzero io_error marks the
    /// list incomplete. The download must stop before any data phase, as a
    /// remote error the fallback may retry, in both terminator encodings:
    /// varint (`00 01`) and classic (`04 10 01`, a pre-3.2 peer). A list
    /// that is empty because the file vanished is the same case, not a
    /// malformed frame.
    #[tokio::test]
    async fn download_stops_on_a_file_list_that_ends_with_an_io_error() {
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};
        for (legacy, with_entry) in [(false, true), (true, true), (false, false)] {
            let opts = FileListDecodeOptions {
                protocol: 31,
                xfer_flags_as_varint: !legacy,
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
            };
            let mut inbound = if legacy {
                encode_server_preamble(&ServerPreamble {
                    protocol_version: 31,
                    compat_flags: 0x3f,
                    checksum_algos: String::new(),
                    compression_algos: String::new(),
                    checksum_seed: 0xDEAD_BEEF,
                    consumed: 0,
                })
            } else {
                canonical_server_preamble_bytes()
            };
            if with_entry {
                let entry = sample_file_list_entry("target.bin");
                inbound.extend_from_slice(&mux_frame(
                    MuxTag::Data,
                    &encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new()),
                ));
            }
            let terminator: &[u8] = if legacy {
                &[0x04, 0x10, 0x01]
            } else {
                &[0x00, 0x01]
            };
            inbound.extend_from_slice(&mux_frame(MuxTag::Data, terminator));

            let mut d = make_driver(mock_transport_with_raw_inbound(inbound));
            let mut sink = CollectingSink::default();
            let err = d
                .drive_download(
                    RemoteCommandSpec::capture_download("/remote/target.bin"),
                    &[],
                    &MockSigAdapter::default(),
                    &mut sink,
                )
                .await
                .unwrap_err();
            let case = format!("legacy={legacy} with_entry={with_entry}");
            assert_eq!(err.kind, AerorsyncErrorKind::RemoteError, "{case}: {err:?}");
            assert!(err.detail.contains("I/O error 0x1"), "{case}: {err:?}");
            assert!(!d.committed(), "{case}");
            assert_eq!(
                classify_fallback(&err, d.committed()),
                FallbackVerdict::AttemptClassicSftpFallback,
                "{case}"
            );
        }
    }

    /// Download twin of `do_upload_rejects_non_utf8_symlink_target_hard`.
    /// The codec now carries names as bytes, as rsync sends them; the
    /// product still writes UTF-8 names only. A non-UTF-8 path or symlink
    /// target from the server is refused before commit with the same typed
    /// error the codec used to raise (InvalidFrame, a hard error), and is
    /// never kept in the file list.
    #[tokio::test]
    async fn driver_download_refuses_a_non_utf8_name_before_commit() {
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};
        let opts = FileListDecodeOptions {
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
        };
        let regular = FileListEntry {
            path: b"caf\xe9.bin".to_vec(),
            ..sample_file_list_entry("unused")
        };
        let symlink = FileListEntry {
            path: b"link".to_vec(),
            mode: 0o120_777,
            checksum: Vec::new(),
            symlink_target: Some(b"t\xff".to_vec()),
            ..sample_file_list_entry("unused")
        };
        for entry in [regular, symlink] {
            let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
            let mut inbound = canonical_server_preamble_bytes();
            inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
            inbound.extend_from_slice(&mux_frame(
                MuxTag::Data,
                &encode_file_list_terminator(&opts),
            ));
            let transport = mock_transport_with_raw_inbound(inbound);
            let mut d = make_driver(transport);
            let mut sink = CollectingSink::default();
            let err = d
                .drive_download(
                    RemoteCommandSpec::capture_download("/remote/target.bin"),
                    &[],
                    &MockSigAdapter::default(),
                    &mut sink,
                )
                .await
                .unwrap_err();
            assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame, "{err:?}");
            assert!(err.detail.contains("non-UTF8"), "{err:?}");
            assert!(d.file_list().is_empty());
            assert!(!d.committed());
            assert_eq!(
                classify_fallback(&err, d.committed()),
                FallbackVerdict::HardError
            );
        }
    }

    /// B2: an xattr back-reference in the file list is refused by the
    /// product driver before any commit, with the same typed error the
    /// codec used to raise on that shape, so single-file behaviour and the
    /// fallback verdict are unchanged. The codec now decodes the reference
    /// unresolved (`XattrWireEntry::Reference`); resolving it is the
    /// session table's job (B2/B3), not the codec's.
    #[tokio::test]
    async fn driver_download_refuses_an_xattr_back_reference_before_commit() {
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            always_checksum: true,
            csum_len: 16,
            preserve_uid: true,
            preserve_gid: true,
            preserve_acls: false,
            preserve_xattrs: true,
            preserve_links: true,
            preserve_devices: false,
            preserve_specials: false,
            safe_file_list: true,
            require_utf8_names: false,
        };
        let entry = FileListEntry {
            xattrs: Some(XattrWireEntry::Reference(2)),
            ..sample_file_list_entry("target.bin")
        };
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(
            MuxTag::Data,
            &encode_file_list_terminator(&opts),
        ));
        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin").with_xattrs(true),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame, "{err:?}");
        assert!(err.detail.contains("abbreviated back-reference"), "{err:?}");
        assert!(d.file_list().is_empty());
        assert!(!d.committed());
        assert_eq!(
            classify_fallback(&err, d.committed()),
            FallbackVerdict::HardError
        );
    }

    /// CodeRabbit on #1645 (a5a42577e): the refusal of a non-UTF-8 name must
    /// not depend on the rest of the entry arriving. The stream stops right
    /// after the field (a regular file's path, before its size; a symlink's
    /// target, before the xattr blob `-X` adds) and the download still ends
    /// in the hard InvalidFrame, never in a transport error the fallback
    /// would retry. The control cuts a valid name at the same place, sends
    /// the rest in a second frame, and the entry decodes.
    #[tokio::test]
    async fn driver_download_refuses_a_non_utf8_name_before_the_entry_completes() {
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};
        let regular = |path: &[u8]| FileListEntry {
            path: path.to_vec(),
            ..sample_file_list_entry("unused")
        };
        let symlink = |target: &[u8]| FileListEntry {
            path: b"link".to_vec(),
            mode: 0o120_777,
            checksum: Vec::new(),
            symlink_target: Some(target.to_vec()),
            xattrs: Some(XattrWireEntry::Literal(Vec::new())),
            ..sample_file_list_entry("unused")
        };
        let cases = [
            ("path", false, regular(b"caf\xe9.bin"), regular(b"cafe.bin")),
            ("symlink target", true, symlink(b"t\xff"), symlink(b"tg")),
        ];
        for (field, xattrs, bad, good) in cases {
            let opts = FileListDecodeOptions {
                protocol: 31,
                xfer_flags_as_varint: true,
                always_checksum: true,
                csum_len: 16,
                preserve_uid: true,
                preserve_gid: true,
                preserve_acls: false,
                preserve_xattrs: xattrs,
                preserve_links: true,
                preserve_devices: false,
                preserve_specials: false,
                safe_file_list: true,
                require_utf8_names: false,
            };
            for (entry, is_bad) in [(bad, true), (good, false)] {
                let name = entry
                    .symlink_target
                    .clone()
                    .unwrap_or_else(|| entry.path.clone());
                let bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
                let cut = bytes
                    .windows(name.len())
                    .rposition(|w| w == name.as_slice())
                    .expect("the name is on the wire")
                    + name.len();
                assert!(cut < bytes.len(), "{field}: a field follows the name");
                let mut inbound = canonical_server_preamble_bytes();
                inbound.extend_from_slice(&mux_frame(MuxTag::Data, &bytes[..cut]));
                if !is_bad {
                    inbound.extend_from_slice(&mux_frame(MuxTag::Data, &bytes[cut..]));
                    inbound.extend_from_slice(&mux_frame(
                        MuxTag::Data,
                        &encode_file_list_terminator(&opts),
                    ));
                }
                let mut d = make_driver(mock_transport_with_raw_inbound(inbound));
                let mut sink = CollectingSink::default();
                let err = d
                    .drive_download(
                        RemoteCommandSpec::capture_download("/remote/target.bin")
                            .with_xattrs(xattrs),
                        &[],
                        &MockSigAdapter::default(),
                        &mut sink,
                    )
                    .await
                    .unwrap_err();
                if is_bad {
                    assert_eq!(
                        err.kind,
                        AerorsyncErrorKind::InvalidFrame,
                        "{field}: {err:?}"
                    );
                    assert!(err.detail.contains("non-UTF8"), "{field}: {err:?}");
                    assert!(d.file_list().is_empty(), "{field}");
                    assert!(!d.committed(), "{field}");
                    assert_eq!(
                        classify_fallback(&err, d.committed()),
                        FallbackVerdict::HardError,
                        "{field}"
                    );
                } else {
                    assert_eq!(d.file_list().len(), 1, "{field}: {err:?}");
                    let got = &d.file_list()[0];
                    let got_name = got.symlink_target.as_ref().unwrap_or(&got.path);
                    assert_eq!(got_name, &name, "{field}");
                }
            }
        }
    }

    /// The product options read CF_SAFE_FLIST from the server's compat flags
    /// and always ask the codec for UTF-8 names.
    #[test]
    fn product_file_list_options_follow_safe_flist_and_require_utf8_names() {
        let mut d = make_driver(mock_transport_with_raw_inbound(Vec::new()));
        for compat in [0, CF_SAFE_FLIST] {
            d.compat_flags = compat;
            let opts = d.build_flist_options(16);
            assert_eq!(opts.safe_file_list, compat != 0, "compat {compat:#x}");
            assert!(opts.require_utf8_names, "compat {compat:#x}");
        }
    }

    /// CodeRabbit on #1645 (a5a42577e): the encoder holds rsync's
    /// `MAXPATHLEN` on a path and on a symlink target, and an upload entry
    /// is built by the caller. One at the limit is refused with a typed
    /// error before anything of it is written; one byte shorter is sent.
    #[tokio::test]
    async fn driver_upload_refuses_a_name_at_maxpathlen_before_sending_it() {
        let name = |n: usize| vec![b'p'; n];
        for field in ["path", "symlink_target"] {
            for n in [MAXPATHLEN - 1, MAXPATHLEN] {
                let transport = mock_transport_with_raw_inbound(canonical_server_preamble_bytes());
                let outbound = transport.last_raw_outbound.clone();
                let mut d = make_driver(transport);
                let mut sink = CollectingSink::default();
                let spec = RemoteCommandSpec::capture_upload("/remote/target.bin");
                let err = if field == "path" {
                    let entry = FileListEntry {
                        path: name(n),
                        ..sample_file_list_entry("unused")
                    };
                    d.drive_upload(spec, entry, &[], &MockSigAdapter::default(), &mut sink)
                        .await
                } else {
                    let entry = FileListEntry {
                        path: b"link".to_vec(),
                        mode: 0o120_777,
                        checksum: Vec::new(),
                        symlink_target: Some(name(n)),
                        ..sample_file_list_entry("unused")
                    };
                    d.drive_upload_symlink(spec, entry, &mut sink).await
                }
                .unwrap_err();
                let written = outbound
                    .lock()
                    .unwrap()
                    .as_ref()
                    .expect("raw stream opened")
                    .lock()
                    .unwrap()
                    .clone();
                let sent = written.windows(n).any(|w| w == name(n).as_slice());
                let case = format!("{field} of {n} bytes");
                if n == MAXPATHLEN {
                    assert_eq!(
                        err.kind,
                        AerorsyncErrorKind::InvalidFrame,
                        "{case}: {err:?}"
                    );
                    assert!(
                        err.detail.contains(field) && err.detail.contains("4096"),
                        "{case}: {err:?}"
                    );
                    assert_only_the_client_preamble(&written, &case);
                    assert!(!d.committed(), "{case}");
                } else {
                    assert!(sent, "{case}: not sent ({err:?})");
                }
            }
        }
    }

    /// A refused upload wrote the client preamble and nothing after it: not
    /// the entry, and not a frame header for it either, which a search for
    /// the entry's name alone would miss (CodeRabbit on #1645, 41b715b34).
    fn assert_only_the_client_preamble(written: &[u8], label: &str) {
        let client = decode_client_preamble(written)
            .unwrap_or_else(|err| panic!("{label}: no client preamble ({err:?})"));
        assert_eq!(
            encode_client_preamble(&client),
            written,
            "{label}: bytes after the client preamble: {:02x?}",
            &written[client.consumed.min(written.len())..]
        );
    }

    /// CodeRabbit on #1645 (8d80d4001): an upload entry is the caller's, and
    /// one that breaks a precondition of the wire panicked in the encoder,
    /// past the driver's `Err` path. A hard-link follower (`XMIT_HLINKED`
    /// without `XMIT_HLINK_FIRST`) and a first entry that inherits a mode
    /// (`XMIT_SAME_MODE` over the zeroed start state) are now refused as
    /// `InvalidFrame` with nothing of the entry written, on the regular,
    /// streaming and symlink uploads; the same entry without the flag is
    /// sent on each. Since 41b715b34 the review also covers the leader bit
    /// alone (`XMIT_HLINK_FIRST`, the bit of the I/O-error end marker), and
    /// "nothing written" is the whole capture equal to the client preamble.
    #[tokio::test]
    async fn driver_upload_refuses_an_entry_the_encoder_cannot_write() {
        use crate::aerorsync::real_wire::{XMIT_HLINKED, XMIT_HLINK_FIRST, XMIT_SAME_MODE};
        let regular = FileListEntry {
            path: b"victim.bin".to_vec(),
            ..sample_file_list_entry("unused")
        };
        let symlink = FileListEntry {
            path: b"victim.lnk".to_vec(),
            mode: 0o120_777,
            checksum: Vec::new(),
            symlink_target: Some(b"target".to_vec()),
            ..sample_file_list_entry("unused")
        };
        let cases = [
            ("valid", 0, ""),
            ("hard-link follower", XMIT_HLINKED, "hard-link follower"),
            ("inherited mode", XMIT_SAME_MODE, "XMIT_SAME_MODE"),
            (
                "leader bit alone",
                XMIT_HLINK_FIRST,
                "XMIT_HLINK_FIRST without XMIT_HLINKED",
            ),
        ];
        for upload in ["regular", "streaming", "symlink"] {
            let base = if upload == "symlink" {
                &symlink
            } else {
                &regular
            };
            for (case, extra_flags, named) in cases {
                let entry = FileListEntry {
                    flags: base.flags | extra_flags,
                    ..base.clone()
                };
                let transport = mock_transport_with_raw_inbound(canonical_server_preamble_bytes());
                let outbound = transport.last_raw_outbound.clone();
                let mut d = make_driver(transport);
                let mut sink = CollectingSink::default();
                let spec = RemoteCommandSpec::capture_upload("/remote/target.bin");
                let adapter = MockSigAdapter::default();
                let result = match upload {
                    "regular" => d.drive_upload(spec, entry, &[], &adapter, &mut sink).await,
                    "streaming" => {
                        d.drive_upload_through_delta_streaming(
                            spec,
                            entry,
                            tokio::io::empty(),
                            0,
                            &adapter,
                            &mut sink,
                        )
                        .await
                    }
                    _ => d.drive_upload_symlink(spec, entry, &mut sink).await,
                };
                let written = outbound
                    .lock()
                    .unwrap()
                    .as_ref()
                    .expect("raw stream opened")
                    .lock()
                    .unwrap()
                    .clone();
                let sent = written
                    .windows(base.path.len())
                    .any(|w| w == base.path.as_slice());
                let label = format!("{upload} upload, {case}");
                if extra_flags == 0 {
                    assert!(sent, "{label}: not sent ({result:?})");
                    continue;
                }
                let err = result.expect_err(&label);
                assert_eq!(
                    err.kind,
                    AerorsyncErrorKind::InvalidFrame,
                    "{label}: {err:?}"
                );
                assert!(err.detail.contains(named), "{label}: {err:?}");
                assert_only_the_client_preamble(&written, &label);
                assert!(!d.committed(), "{label}");
            }
        }
    }

    /// CodeRabbit on #1645 (612caf320): `require_utf8_names` was enforced on
    /// decode only, so a caller's entry with a non-UTF-8 path or symlink
    /// target reached the stream. Both are now refused as `InvalidFrame`
    /// with only the client preamble written and nothing committed.
    #[tokio::test]
    async fn driver_upload_refuses_a_non_utf8_name_before_sending_it() {
        for case in ["path", "symlink target"] {
            let transport = mock_transport_with_raw_inbound(canonical_server_preamble_bytes());
            let outbound = transport.last_raw_outbound.clone();
            let mut d = make_driver(transport);
            let mut sink = CollectingSink::default();
            let spec = RemoteCommandSpec::capture_upload("/remote/target.bin");
            let err = if case == "path" {
                let entry = FileListEntry {
                    path: b"caf\xe9.bin".to_vec(),
                    ..sample_file_list_entry("unused")
                };
                d.drive_upload(spec, entry, &[], &MockSigAdapter::default(), &mut sink)
                    .await
            } else {
                let entry = FileListEntry {
                    path: b"link".to_vec(),
                    mode: 0o120_777,
                    checksum: Vec::new(),
                    symlink_target: Some(b"t\xff".to_vec()),
                    ..sample_file_list_entry("unused")
                };
                d.drive_upload_symlink(spec, entry, &mut sink).await
            }
            .expect_err(case);
            let written = outbound
                .lock()
                .unwrap()
                .as_ref()
                .expect("raw stream opened")
                .lock()
                .unwrap()
                .clone();
            assert_eq!(
                err.kind,
                AerorsyncErrorKind::InvalidFrame,
                "{case}: {err:?}"
            );
            assert!(err.detail.contains("non-UTF8"), "{case}: {err:?}");
            assert_only_the_client_preamble(&written, case);
            assert!(!d.committed(), "{case}");
        }
    }

    /// CodeRabbit CLI on #1645: the codec keeps its state across entries, so
    /// a second entry can borrow the first one's name prefix and pass every
    /// check; a single-file download then read `.first()` and could install
    /// the first entry's link at the destination. A second entry is now
    /// refused before any data phase, with a regular file or a symlink
    /// first.
    #[tokio::test]
    async fn driver_download_refuses_a_second_file_list_entry() {
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};
        const XMIT_SAME_NAME: u32 = 1 << 5;
        let opts = FileListDecodeOptions {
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
        };
        let symlink = FileListEntry {
            mode: 0o120_777,
            checksum: Vec::new(),
            symlink_target: Some(b"../../elsewhere".to_vec()),
            ..sample_file_list_entry("target.bin")
        };
        for first in [sample_file_list_entry("target.bin"), symlink] {
            let second = FileListEntry {
                flags: sample_file_list_entry("x").flags | XMIT_SAME_NAME,
                ..sample_file_list_entry("target.bin2")
            };
            let mut state = FileListCodecState::new();
            let mut list = encode_file_list_entry(&first, &opts, &mut state);
            list.extend_from_slice(&encode_file_list_entry(&second, &opts, &mut state));
            let mut inbound = canonical_server_preamble_bytes();
            inbound.extend_from_slice(&mux_frame(MuxTag::Data, &list));
            inbound.extend_from_slice(&mux_frame(
                MuxTag::Data,
                &encode_file_list_terminator(&opts),
            ));
            let mut d = make_driver(mock_transport_with_raw_inbound(inbound));
            let mut sink = CollectingSink::default();
            let err = d
                .drive_download(
                    RemoteCommandSpec::capture_download("/remote/target.bin"),
                    &[],
                    &MockSigAdapter::default(),
                    &mut sink,
                )
                .await
                .unwrap_err();
            assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame, "{err:?}");
            assert!(
                err.detail.contains("more than one file-list entry"),
                "{err:?}"
            );
            assert_eq!(d.file_list().len(), 1);
            assert!(!d.committed());
            assert_eq!(
                classify_fallback(&err, d.committed()),
                FallbackVerdict::HardError
            );
        }
    }

    /// CLAUDE-AV-B3-18: exact regression for the live xxh64 hang. The
    /// server sends one complete file-list frame with an 8-byte checksum
    /// and a terminator. Reading 16 consumes the terminator as checksum,
    /// reports truncation, and waits for a second frame that never exists.
    #[tokio::test]
    async fn driver_download_accepts_xxh64_filelist_checksum_without_an_extra_frame() {
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            always_checksum: true,
            csum_len: 8,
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
        let mut entry = sample_file_list_entry("target.bin");
        entry.checksum = vec![0xA5; 8];
        let mut file_list_payload =
            encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        file_list_payload.extend_from_slice(&encode_file_list_terminator(&opts));

        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: XXH64_ALGO_NAME.to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0x1234_5678,
            consumed: 0,
        });
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &file_list_payload));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport).with_preamble_profile(PreambleProfile {
            checksum_algos: XXH64_ALGO_NAME.to_string(),
            compression_algos: "none".to_string(),
        });
        d.session_role = Some(SessionRole::Receiver);
        d.open_raw_stream_internal(&RemoteCommandSpec::capture_download("/remote/target.bin"))
            .await
            .unwrap();
        d.perform_preamble_exchange(31, XXH64_ALGO_NAME, "none")
            .await
            .unwrap();
        d.send_download_receiver_phase_prefix().await.unwrap();
        d.receive_file_list_single_file(&mut CollectingSink::default())
            .await
            .expect("the complete xxh64 file-list frame must decode without another read");

        assert_eq!(d.phase(), AerorsyncSessionPhase::FileListReceived);
        assert_eq!(d.file_list().len(), 1);
        assert_eq!(d.file_list()[0].checksum, vec![0xA5; 8]);
    }

    #[tokio::test]
    async fn driver_file_list_forwards_mid_phase_warning_to_bridge() {
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry = sample_file_list_entry("target.bin");
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);

        let mut inbound = canonical_server_preamble_bytes();
        // Warning *before* the data frames.
        inbound.extend_from_slice(&mux_frame(MuxTag::Warning, b"skipping something"));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let _ = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await;

        assert_eq!(d.file_list().len(), 1);
        let warnings: Vec<_> = sink
            .events
            .iter()
            .filter(|e| matches!(e, AerorsyncEvent::Warning { .. }))
            .collect();
        assert_eq!(warnings.len(), 1, "expected exactly one Warning forwarded");
    }

    #[tokio::test]
    async fn driver_file_list_aborts_on_terminal_oob_pre_commit() {
        // Inbound: preamble + an Error frame before the file list.
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Error, b"remote kaboom"));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        // Terminal OOB → RemoteError (via AerorsyncError::from_oob_event).
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(err.detail.contains("remote kaboom"));
        // PreCommit pin: committed stays false.
        assert!(
            !d.committed(),
            "stub path must not cross PreCommit boundary"
        );
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
        // Bridge saw the terminal event (forwarded before bail).
        let terminals: Vec<_> = sink
            .events
            .iter()
            .filter(|e| matches!(e, AerorsyncEvent::Error { .. }))
            .collect();
        assert_eq!(terminals.len(), 1);
    }

    #[tokio::test]
    async fn driver_cancel_during_file_list_surfaces_typed_cancelled() {
        // Preamble arrives fine; cancel is triggered before the file list
        // read. The driver's `check_cancel` in `receive_file_list` surfaces
        // a typed `Cancelled`, NOT a `Transport` error.
        let inbound = canonical_server_preamble_bytes();
        let transport = mock_transport_with_raw_inbound(inbound);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_handle = CancelHandle::new(cancel_flag.clone(), None);
        let mut d = AerorsyncDriver::new(transport, cancel_handle);
        let mut sink = CollectingSink::default();

        // Trip the flag BEFORE we start. `drive_download_inner` will:
        // open_raw_stream → check_cancel returns Err already.
        cancel_flag.store(true, Ordering::SeqCst);

        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled);
        assert!(!d.committed());
    }

    #[tokio::test]
    async fn driver_file_list_accumulates_across_multiple_data_frames() {
        // Split a single FileListEntry across two MSG_DATA frames. The
        // driver must accumulate the payloads into `flist_buf` until the
        // decoder finds a complete entry, then continue to the terminator.
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry = sample_file_list_entry("target.bin");
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);

        let mut inbound = canonical_server_preamble_bytes();
        let half = entry_bytes.len() / 2;
        // Two Data frames carrying the entry payload halves, plus a
        // trailing Data frame with the terminator.
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes[..half]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes[half..]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let _ = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await;

        assert_eq!(d.file_list().len(), 1, "split-frame entry must reassemble");
        assert_eq!(d.file_list()[0].path, b"target.bin");
        assert_eq!(d.file_list()[0].size, 4096);
    }

    #[tokio::test]
    async fn driver_stream_exhaustion_during_preamble_surfaces_typed_error() {
        // Empty inbound: the driver should surface a transport error
        // with a clear "remote closed" detail, not panic.
        let transport = mock_transport_with_raw_inbound(Vec::new());
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure);
        assert!(!d.committed());
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    #[tokio::test]
    async fn driver_classify_oob_helper_matches_events_module() {
        // Guard against the bridge / events contract drifting silently.
        // If `events::classify_oob_frame` ever changes its terminal
        // classification, this guard fails loudly in the driver tests.
        let ev = classify_oob_frame(MuxTag::Error, b"x");
        assert!(ev.is_terminal());
        let ev = classify_oob_frame(MuxTag::Warning, b"x");
        assert!(!ev.is_terminal());
    }

    /// A7: Lane 3 live integration test against a real `rsync 3.2.7`
    /// server (Docker harness at `capture/docker-compose.real-rsync.yml`,
    /// listening on `127.0.0.1:2224`).
    ///
    /// The test drives `SshRemoteShellTransport`: not the mock: through
    /// `drive_upload_through_delta` + `finish_session`, then asserts that:
    ///
    /// - upload + finish complete without errors,
    /// - phase reaches `Complete`,
    /// - `session_stats.bytes_sent` is at least the source payload size
    ///   (protocol overhead may raise it above the source length).
    ///
    /// # Gating
    ///
    /// `#[cfg(ci_lane3)]`: the test is compiled only when the
    /// `ci_lane3` cfg flag is set via `RUSTFLAGS='--cfg ci_lane3'`.
    /// Local developers who cloned the repo do not need Docker to run the
    /// default test suite; CI on the `strada-c-*` branch sets the flag.
    ///
    /// # S8j closure
    ///
    /// S8j closed the prior gaps: xxh128 real checksum trailer, NDX_DONE
    /// drain before `SummaryFrame` on the download direction, and the
    /// full upload-side finish (client emits `NDX_DONE + SummaryFrame`
    /// and reads the trailing NDX_DONE from the server). With those in
    /// place the lane 3 CI job runs without `continue-on-error` and any
    /// regression against real rsync 3.2.7 surfaces immediately.
    #[cfg(ci_lane3)]
    #[tokio::test]
    async fn driver_upload_live_lane_3_real_rsync_byte_identical() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use crate::aerorsync::ssh_transport::{
            SshHostKeyPolicy, SshRemoteShellTransport, SshTransportConfig,
        };
        use crate::aerorsync::transport::RemoteExecRequest;

        // Skip-graceful if the Docker harness is not reachable. CI starts
        // the container explicitly; a local dev run without Docker simply
        // observes the skip and moves on.
        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "lane 3 Docker harness not reachable on 127.0.0.1:2224: skipping"
            ));
            return;
        }

        let source_data: Vec<u8> = incompressible_payload(0xA380_5EED_0001, 1024);

        let key_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/aerorsync/capture/keys/id_ed25519");
        assert!(
            key_path.exists(),
            "ssh key not found at {key_path:?}: is the capture bundle present?"
        );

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

        let transport = SshRemoteShellTransport::new(ssh_config);
        let cancel = CancelHandle::inert();
        let mut driver = AerorsyncDriver::new(transport, cancel);
        let adapter = CurrentDeltaSyncBridge::new();
        let mut sink = CollectingSink::default();

        // Unique remote path per run to avoid collision across reruns.
        let remote_path = format!(
            "/workspace/lane3-live-{}.bin",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );

        let entry = live_file_list_entry("lane3-live.bin");
        let entry = FileListEntry {
            size: source_data.len() as i64,
            ..entry
        };

        let spec = RemoteCommandSpec::upload(&remote_path).with_install_confirmation(true);
        let upload_res = driver
            .drive_upload_through_delta(spec, entry, &source_data, &adapter, &mut sink)
            .await;
        assert!(
            upload_res.is_ok(),
            "drive_upload_through_delta failed against real rsync: {upload_res:?}"
        );

        let finish_res = driver.finish_session(&mut sink).await;
        assert!(
            finish_res.is_ok(),
            "finish_session failed against real rsync: {finish_res:?}"
        );
        assert_eq!(driver.phase(), AerorsyncSessionPhase::Complete);
        let stats = driver.session_stats();
        assert!(
            stats.bytes_sent >= source_data.len() as u64,
            "bytes_sent {} < source len {}: summary frame parse probably stale",
            stats.bytes_sent,
            source_data.len()
        );
    }

    /// P3-T01 W1.2: live counterpart of
    /// [`driver_upload_live_lane_3_real_rsync_byte_identical`] that
    /// drives the **streaming** entry point
    /// `drive_upload_through_delta_streaming` against the real rsync
    /// 3.2.7 sshd container. #658 keeps this payload above two read slabs so
    /// the test crosses real incremental zstd + mux writes before verifying
    /// the receiver's final summary. Same Docker harness (`127.0.0.1:2224`),
    /// same skip-graceful behaviour.
    #[cfg(ci_lane3)]
    #[tokio::test]
    async fn driver_upload_streaming_live_lane_3_real_rsync_byte_identical() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use crate::aerorsync::ssh_transport::{
            SshHostKeyPolicy, SshRemoteShellTransport, SshTransportConfig,
        };
        use crate::aerorsync::transport::{RemoteExecRequest, RemoteShellTransport};
        use sha2::{Digest, Sha256};

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "lane 3 Docker harness not reachable on 127.0.0.1:2224: skipping streaming variant"
            ));
            return;
        }

        let source_data: Vec<u8> =
            incompressible_payload(0xA380_5EED_0002, STREAMING_READ_CHUNK_BYTES * 2 + 8192);
        let source_len = source_data.len() as u64;

        let key_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/aerorsync/capture/keys/id_ed25519");
        assert!(
            key_path.exists(),
            "ssh key not found at {key_path:?}: is the capture bundle present?"
        );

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

        let run_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let remote_dir = format!("/workspace/lane3-streaming-force-transfer-{run_id}");
        let remote_path = format!("{remote_dir}/lane3-streaming.bin");
        assert!(bench_reset_remote_dir(&remote_dir).await);

        // Same size + same mtime + different content is the case where
        // dropping `-c` without replacing it by `-I` silently skips. Seed a
        // zero baseline with exactly those metadata so this live test proves
        // product force-transfer semantics against stock rsync.
        const SOURCE_MTIME: i64 = 1_700_000_000;
        let seed_transport = SshRemoteShellTransport::new(ssh_config.clone());
        let seed = seed_transport
            .exec(RemoteExecRequest {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "head -c {source_len} /dev/zero > '{remote_path}' && \
                         touch -d '@{SOURCE_MTIME}' '{remote_path}'"
                    ),
                ],
                environment: Vec::new(),
            })
            .await
            .expect("seed same-size/same-mtime remote baseline");
        assert_eq!(seed.exit_code, 0, "remote baseline seed failed");

        let transport = SshRemoteShellTransport::new(ssh_config);
        let cancel = CancelHandle::inert();
        let mut driver = AerorsyncDriver::new(transport, cancel);
        let adapter = CurrentDeltaSyncBridge::new();
        let mut sink = CollectingSink::default();

        let mut entry = live_file_list_entry("lane3-streaming.bin");
        entry.size = source_len as i64;
        entry.mtime = SOURCE_MTIME;
        entry.mtime_nsec = Some(0);
        let spec = RemoteCommandSpec::upload(&remote_path).with_install_confirmation(true);

        let cursor = std::io::Cursor::new(source_data.clone());
        let transfer_result = async {
            driver
                .drive_upload_through_delta_streaming(
                    spec, entry, cursor, source_len, &adapter, &mut sink,
                )
                .await?;
            driver.finish_session(&mut sink).await
        }
        .await;
        let completed_phase = driver.phase();
        let bytes_sent = driver.session_stats().bytes_sent;
        let remote_hash = if transfer_result.is_ok() {
            bench_remote_sha256(&remote_path).await
        } else {
            None
        };
        let cleanup_ok = bench_reset_remote_dir(&remote_dir).await;

        transfer_result.expect("streaming upload + finish against real rsync");
        assert_eq!(completed_phase, AerorsyncSessionPhase::Complete);
        assert!(
            bytes_sent >= source_len,
            "bytes_sent {} < source len {}: summary frame parse probably stale",
            bytes_sent,
            source_len
        );
        let local_hash = hex::encode(Sha256::digest(&source_data));
        assert_eq!(remote_hash.as_deref(), Some(local_hash.as_str()));
        assert!(cleanup_ok, "clean live force-transfer directory");
    }

    /// Manual #658 acceptance for the reported condition, not only its size:
    /// a physically allocated, incompressible 5 GB or 25.2 GB file is streamed
    /// through the real stock-rsync fixture and verified by SHA-256 on both
    /// ends. Running both sizes with the same RSS sampler demonstrates whether
    /// resident memory stays flat as input grows 5x.
    ///
    /// The operator supplies `AEROFTP_ISSUE_658_SOURCE_PATH`; keeping dataset
    /// generation outside the test makes disk allocation and cleanup explicit.
    /// Ignored so ordinary lane-3 CI stays fast and space-safe.
    #[cfg(ci_lane3)]
    #[tokio::test]
    #[ignore = "manual #658 5/25.2 GB incompressible upload against real rsync"]
    async fn driver_upload_streaming_live_issue_658_incompressible() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use crate::aerorsync::ssh_transport::SshRemoteShellTransport;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            crate::aerorsync::lane3_skip(format_args!(
                "lane 3 Docker harness unavailable: skipping #658 acceptance"
            ));
            return;
        }
        let Some(ssh_config) = bench_ssh_config() else {
            crate::aerorsync::lane3_skip(format_args!(
                "lane 3 capture key not found: skipping #658 acceptance"
            ));
            return;
        };
        const REMOTE_DIR: &str = "/workspace/issue-658-large-acceptance";
        assert!(bench_reset_remote_dir(REMOTE_DIR).await);

        let source_path = std::path::PathBuf::from(
            std::env::var_os("AEROFTP_ISSUE_658_SOURCE_PATH")
                .expect("set AEROFTP_ISSUE_658_SOURCE_PATH to a physical #658 dataset"),
        );
        let metadata = std::fs::metadata(&source_path).expect("stat #658 source dataset");
        let source_len = metadata.len();
        assert!(
            matches!(source_len, 5_000_000_000 | 25_200_000_000),
            "#658 acceptance dataset must be exactly 5 GB or 25.2 GB, got {source_len}"
        );
        let hash_path = source_path.clone();
        let local_hash = tokio::task::spawn_blocking(move || {
            let output = std::process::Command::new("sha256sum")
                .arg("--")
                .arg(hash_path)
                .output()
                .expect("run local sha256sum for #658 source");
            assert!(output.status.success(), "local sha256sum failed");
            String::from_utf8(output.stdout)
                .expect("local sha256sum output is UTF-8")
                .split_whitespace()
                .next()
                .expect("local sha256sum emitted a digest")
                .to_owned()
        })
        .await
        .expect("join local SHA-256 task");
        let source = tokio::fs::File::open(&source_path)
            .await
            .expect("open #658 source dataset for upload");

        let transport = SshRemoteShellTransport::new(ssh_config);
        let mut driver = AerorsyncDriver::new(transport, CancelHandle::inert());
        let mut entry = live_file_list_entry("issue-658-incompressible.bin");
        entry.size = source_len as i64;
        let remote_path = format!("{REMOTE_DIR}/issue-658-{source_len}.bin");
        let transfer_result = async {
            driver
                .drive_upload_through_delta_streaming(
                    RemoteCommandSpec::upload(&remote_path).with_install_confirmation(true),
                    entry,
                    source,
                    source_len,
                    &CurrentDeltaSyncBridge::new(),
                    &mut CollectingSink::default(),
                )
                .await?;
            driver.finish_session(&mut CollectingSink::default()).await
        }
        .await;
        let completed_phase = driver.phase();
        let sent_data_bytes = driver.sent_data_bytes();
        let remote_hash = if transfer_result.is_ok() {
            bench_remote_sha256(&remote_path).await
        } else {
            None
        };

        // Reclaim the physically allocated remote copy before surfacing any
        // assertion, including a content mismatch or protocol failure.
        let cleanup_ok = bench_reset_remote_dir(REMOTE_DIR).await;
        transfer_result.expect("incompressible #658 delta upload and finish");
        assert_eq!(completed_phase, AerorsyncSessionPhase::Complete);
        assert!(
            sent_data_bytes >= source_len,
            "incompressible wire bytes {sent_data_bytes} unexpectedly below logical bytes {source_len}"
        );
        assert_eq!(
            remote_hash.as_deref(),
            Some(local_hash.as_str()),
            "remote SHA-256 must match the physical source dataset"
        );
        assert!(cleanup_ok, "clean remote #658 acceptance directory");
    }

    // ---- A2.2 tests ------------------------------------------------------

    #[tokio::test]
    async fn driver_upload_receives_sigs_and_halts_at_delta_frontier() {
        // Happy path upload: build a synthetic signature-phase payload
        // with 3 blocks, feed it after the preamble, verify driver
        // halts at the delta frontier with all state populated.
        let head = SumHead {
            count: 3,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![
            make_sig_block(0x11111111, 0xAA, 2),
            make_sig_block(0x22222222, 0xBB, 2),
            make_sig_block(0x33333333, 0xCC, 2),
        ];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert!(
            err.detail.contains("summary/done"),
            "A2.3 stub frontier moved to summary/done phase: {}",
            err.detail
        );
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);
        // A2.3: empty delta plan still crosses the commit boundary.
        assert!(d.committed());
        assert_eq!(d.received_sum_head().map(|h| h.count), Some(3));
        assert_eq!(d.received_signatures().len(), 3);
        assert_eq!(d.received_signatures()[0].rolling, 0x11111111);
        assert_eq!(d.last_iflags(), 0x8002);
    }

    #[tokio::test]
    async fn driver_download_computes_and_sends_signatures() {
        // Empty destination_data with a mock adapter that returns 4
        // prefabricated signatures. Verify outbound bytes include the
        // full mux-wrapped sig-phase blob.
        let engine_sigs = vec![
            make_engine_sig(0, 0xA0A0A0A0, 0x01, 1024),
            make_engine_sig(1, 0xB0B0B0B0, 0x02, 1024),
            make_engine_sig(2, 0xC0C0C0C0, 0x03, 1024),
            make_engine_sig(3, 0xD0D0D0D0, 0x04, 512),
        ];
        let adapter = MockSigAdapter::with_fixed_signatures(1024, engine_sigs);

        // We need a minimal download flow: server sends preamble, then
        // a file list entry + terminator, then we emit signatures.
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry_sized("target.bin", 0),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);

        // A2.3: append an empty delta stream to let the driver reach
        // the stub frontier. MRSYNC01 cond. 4: the trailer is verified
        // against the negotiated digest of the (empty) reconstruction.
        let empty_delta = encode_delta_stream(&DeltaStreamReport {
            ops: Vec::new(),
            file_checksum: FileChecksumKind::Xxh128.digest(&[]),
        });
        // CLAUDE-AV-B3-18: this test pins xxh128 signature bytes, so use an
        // explicit xxh128 winner instead of the shared 16-byte md5 fixture.
        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: XXH128_ALGO_NAME.to_string(),
            compression_algos: "none zstd".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        // The sender announces the file (ndx + iflags + sum_head) before
        // its tokens; without it the stream is not a transfer at all.
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(4, 1024)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &empty_delta));

        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let destination_data = vec![0u8; 3584]; // 3.5 KiB: 3 full + 1 partial
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &destination_data,
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);
        assert_eq!(d.sent_sum_head().map(|h| h.count), Some(4));
        assert_eq!(d.sent_signatures().len(), 4);
        assert_eq!(d.last_iflags(), 0x8002);

        // The outbound capture must contain the receiver prefix frame
        // before the file list read, then the exact mux-wrapped
        // signature blob: first-file header, truncated strong sums, and
        // the five NDX_DONE phase markers.
        let guard = last_raw_outbound.lock().unwrap();
        let outbound_arc = guard.as_ref().expect("raw stream must have been opened");
        let outbound = outbound_arc.lock().unwrap().clone();

        let expected_prefix_frame =
            mux_frame(MuxTag::Data, &[0x00; A2_2_DOWNLOAD_SIGNATURE_PREFIX_ZEROS]);
        assert!(
            outbound
                .windows(expected_prefix_frame.len())
                .any(|w| w == expected_prefix_frame.as_slice()),
            "download receiver prefix frame must be sent before signature bytes"
        );

        let mut ndx_state = NdxState::default();
        let head = SumHead {
            count: 4,
            block_length: 1024,
            checksum_length: SMALL_BASIS_S2LENGTH,
            remainder_length: 512,
        };
        let blocks = vec![
            SumBlock {
                rolling: 0xA0A0A0A0,
                strong: compute_xxh128_wire_with_seed(
                    &destination_data[0..1024],
                    d.checksum_seed() as u64,
                )[..SMALL_BASIS_S2LENGTH as usize]
                    .to_vec(),
            },
            SumBlock {
                rolling: 0xB0B0B0B0,
                strong: compute_xxh128_wire_with_seed(
                    &destination_data[1024..2048],
                    d.checksum_seed() as u64,
                )[..SMALL_BASIS_S2LENGTH as usize]
                    .to_vec(),
            },
            SumBlock {
                rolling: 0xC0C0C0C0,
                strong: compute_xxh128_wire_with_seed(
                    &destination_data[2048..3072],
                    d.checksum_seed() as u64,
                )[..SMALL_BASIS_S2LENGTH as usize]
                    .to_vec(),
            },
            SumBlock {
                rolling: 0xD0D0D0D0,
                strong: compute_xxh128_wire_with_seed(
                    &destination_data[3072..3584],
                    d.checksum_seed() as u64,
                )[..SMALL_BASIS_S2LENGTH as usize]
                    .to_vec(),
            },
        ];
        let mut expected_payload = Vec::new();
        expected_payload.extend_from_slice(&encode_ndx(A2_2_FIRST_FILE_NDX, &mut ndx_state));
        expected_payload.extend_from_slice(&encode_item_flags(A2_2_DOWNLOAD_IFLAGS));
        expected_payload.extend_from_slice(&encode_sum_head(&head));
        for block in &blocks {
            expected_payload.extend_from_slice(&encode_sum_block(block));
        }
        expected_payload.extend_from_slice(&[0x00; A2_2_DOWNLOAD_SIGNATURE_TAIL_NDX_DONE_COUNT]);
        let expected_frame = mux_frame(MuxTag::Data, &expected_payload);

        assert!(
            outbound
                .windows(expected_frame.len())
                .any(|w| w == expected_frame.as_slice()),
            "download receiver signature frame must match frozen prefix + NDX_DONE tail"
        );
    }

    #[test]
    fn download_signature_strong_uses_seeded_xxh128_like_frozen_oracle() {
        let Some(frozen) = RealRsyncBaselineByteTranscript::try_load_frozen() else {
            eprintln!("frozen oracle missing: download signature strong pin skipped");
            return;
        };

        let server_pre = decode_server_preamble(&frozen.download_server_to_client)
            .expect("download server preamble");
        let client_pre = decode_client_preamble(&frozen.download_client_to_server)
            .expect("download client preamble");
        let app = reassemble_msg_data(&frozen.download_client_to_server[client_pre.consumed..])
            .expect("download client app stream")
            .app_stream;

        let mut cursor = A2_2_DOWNLOAD_SIGNATURE_PREFIX_ZEROS;
        let mut ndx_state = NdxState::default();
        let (_ndx, n) = decode_ndx(&app[cursor..], &mut ndx_state).expect("file ndx");
        cursor += n;
        let (_iflags, n) = decode_item_flags(&app[cursor..]).expect("iflags");
        cursor += n;
        let (head, n) = decode_sum_head(&app[cursor..]).expect("sum head");
        cursor += n;
        let (first_block, _) = decode_sum_block(&app[cursor..], head.checksum_length as usize)
            .expect("first sum block");

        // The capture harness seeds the download basis as
        // `make_payload(size) = bytes(i % 251 for i in range(size))`
        // (capture/run_real_rsync_capture.sh). Derive the first block from
        // that formula rather than reading capture/workspace/real/local/
        // download.bin: the workspace is gitignored, so a fresh checkout has
        // no such file, and rsync rewrites it during the capture, so the copy
        // on disk is the post-transfer content, not the basis. Only the first
        // block is compared, and it lies inside the untouched prefix.
        let block_len = head.block_length as usize;
        let baseline: Vec<u8> = (0..block_len).map(|i| (i % 251) as u8).collect();
        let expected = compute_xxh128_wire_with_seed(&baseline, server_pre.checksum_seed as u64);

        assert_eq!(
            first_block.strong,
            expected[..head.checksum_length as usize],
            "download receiver signatures must use rsync's seeded xxh128 per-block strong bytes"
        );
    }

    #[tokio::test]
    async fn driver_upload_signature_phase_aborts_on_terminal_oob() {
        // Error frame during the signature phase: driver must bail
        // with RemoteError and committed stays false.
        let mut inbound = canonical_server_preamble_bytes();
        // Corrupt signature phase: just an Error frame.
        inbound.extend_from_slice(&mux_frame(MuxTag::Error, b"sig explode"));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(err.detail.contains("sig explode"));
        assert!(!d.committed(), "signature phase must stay PreCommit");
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    #[tokio::test]
    async fn driver_upload_treats_ndx_done_signature_as_noop() {
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00; 5]));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        d.drive_upload_through_delta(
            RemoteCommandSpec::capture_upload("/remote/target.bin"),
            sample_file_list_entry("target.bin"),
            b"already present",
            &MockSigAdapter::default(),
            &mut sink,
        )
        .await
        .unwrap();

        assert!(d.upload_noop_transfer);
        assert!(!d.committed(), "no delta bytes are emitted for a no-op");
        assert!(d.received_sum_head().is_none());
        assert!(d.received_signatures().is_empty());
        assert!(d.emitted_delta_ops().is_empty());

        d.finish_session(&mut sink).await.unwrap();
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
        assert!(d.session_stats().bytes_sent > 0);
    }

    #[tokio::test]
    async fn streaming_upload_treats_ndx_done_signature_as_noop() {
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00; 5]));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        d.drive_upload_through_delta_streaming(
            RemoteCommandSpec::capture_upload("/remote/target.bin"),
            sample_file_list_entry("target.bin"),
            tokio::io::empty(),
            123,
            &MockSigAdapter::default(),
            &mut sink,
        )
        .await
        .unwrap();

        assert!(d.upload_noop_transfer);
        assert!(!d.committed());
        assert!(d.emitted_delta_ops().is_empty());
        d.finish_session(&mut sink).await.unwrap();
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
    }

    #[tokio::test]
    async fn driver_upload_treats_skip_notice_as_noop() {
        // Stock rsync 3.2.7 skips an up-to-date file with `ndx + iflags`
        // lacking ITEM_TRANSFER and NO sum_head (live-captured shape
        // 2026-07-21: `02 08 00` = ndx 1, iflags 0x0008). The driver must
        // treat it as a clean no-op, not a protocol violation, and the
        // finish-side phase loop consumes the remaining markers.
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x02, 0x08, 0x00]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00; 5]));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        d.drive_upload_through_delta(
            RemoteCommandSpec::capture_upload("/remote/target.bin"),
            sample_file_list_entry("target.bin"),
            b"already present",
            &MockSigAdapter::default(),
            &mut sink,
        )
        .await
        .unwrap();

        assert!(d.upload_noop_transfer);
        assert!(!d.committed(), "no delta bytes are emitted for a skip");
        assert!(d.received_sum_head().is_none());
        assert!(d.received_signatures().is_empty());
        assert!(d.emitted_delta_ops().is_empty());

        d.finish_session(&mut sink).await.unwrap();
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
    }

    // ---- Y-RSC.4 symlink tests ------------------------------------------

    #[tokio::test]
    async fn driver_upload_symlink_emits_flist_only_and_finishes_noop() {
        // A symlink upload is flist-only: the generator creates the link
        // from the entry and answers with the phase markers, never with
        // a transfer request. Scripted inbound mirrors the no-op upload
        // shape (5 NDX_DONE markers across drive + finish).
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00; 5]));

        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let target = "../data/target.bin";
        let entry = symlink_file_list_entry("link.lnk", target);
        d.drive_upload_symlink(
            RemoteCommandSpec::capture_upload("/remote/link.lnk"),
            entry.clone(),
            &mut sink,
        )
        .await
        .expect("symlink upload must complete as a flist-only no-op");

        assert!(d.upload_noop_transfer, "symlinks have no delta phase");
        assert!(!d.committed(), "no delta bytes are emitted for a symlink");
        assert!(d.received_sum_head().is_none());
        assert!(d.received_signatures().is_empty());
        assert!(d.emitted_delta_ops().is_empty());

        // Pinned outbound shape: client preamble, then ONE coalesced
        // MSG_DATA frame with entry + terminator + NDX_FLIST_EOF. The
        // entry must ride the wire with the S_IFLNK mode, the raw target
        // bytes, and NO flist checksum (csum_len 0 in the driver's own
        // options because the checksum stays empty for links).
        let outbound_arc = {
            let guard = last_raw_outbound.lock().unwrap();
            guard
                .as_ref()
                .expect("raw stream must have been opened")
                .clone()
        };
        let outbound = outbound_arc.lock().unwrap().clone();
        // Derived from the shipping profile rather than re-typed: this
        // test checks that the driver EMITS what it advertises, while
        // `preamble_profile_default_is_byte_pinned` is the single place
        // that pins the literal strings. Duplicating them here is what
        // let the advertisement and its pins drift apart before.
        let expected_client = encode_client_preamble(&ClientPreamble {
            protocol_version: 31,
            checksum_algos: PreambleProfile::default().checksum_algos,
            compression_algos: PreambleProfile::default().compression_algos,
            consumed: 0,
        });
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            always_checksum: true,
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
        let mut flist_payload =
            encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        flist_payload.extend_from_slice(&encode_file_list_terminator(&opts));
        let mut ndx_state = NdxState::default();
        flist_payload.extend_from_slice(&encode_ndx(NDX_FLIST_EOF, &mut ndx_state));
        let expected_flist_frame = mux_frame(MuxTag::Data, &flist_payload);
        let suffix_start = expected_client.len();
        assert_eq!(
            &outbound[suffix_start..suffix_start + expected_flist_frame.len()],
            expected_flist_frame.as_slice(),
            "symlink flist frame mismatch (entry + terminator + NDX_FLIST_EOF coalesced)"
        );
        let payload_str = String::from_utf8_lossy(&flist_payload);
        assert!(
            payload_str.contains(target),
            "encoded flist payload must carry the raw symlink target bytes"
        );

        d.finish_session(&mut sink).await.unwrap();
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
        assert!(d.session_stats().bytes_sent > 0);
    }

    #[tokio::test]
    async fn driver_upload_symlink_rejects_transfer_request() {
        // A peer that answers a symlink entry with ITEM_TRANSFER wants a
        // token stream this driver has no bytes for. Fail closed instead
        // of deadlocking on a delta phase that cannot happen.
        let head = SumHead {
            count: 0,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &[]);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload_symlink(
                RemoteCommandSpec::capture_upload("/remote/link.lnk"),
                symlink_file_list_entry("link.lnk", "t.bin"),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    #[tokio::test]
    async fn driver_upload_symlink_rejects_non_symlink_entry() {
        // The dedicated entry point owns S_IFLNK entries only; a regular
        // file must keep using the delta pipeline.
        let mut d = make_driver(mock_transport());
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload_symlink(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                live_file_list_entry("target.bin"),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::IllegalStateTransition);
    }

    #[tokio::test]
    async fn driver_regular_upload_paths_reject_symlink_entry() {
        // Symlinks pushed through the delta pipeline would wait forever
        // on a signature header the generator never sends. Both regular
        // entry points must refuse before any wire byte goes out.
        let entry = symlink_file_list_entry("link.lnk", "t.bin");

        let mut d = make_driver(mock_transport());
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload_through_delta(
                RemoteCommandSpec::capture_upload("/remote/link.lnk"),
                entry.clone(),
                b"",
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::IllegalStateTransition);

        let mut d = make_driver(mock_transport());
        let err = d
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::capture_upload("/remote/link.lnk"),
                entry,
                std::io::Cursor::new(Vec::new()),
                0,
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::IllegalStateTransition);
    }

    #[tokio::test]
    async fn driver_download_symlink_skips_signature_and_delta_phases() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        // Inbound: preamble + flist(symlink entry + terminator), then
        // directly the sender's finish tail (3 leading NDX_DONE +
        // SummaryFrame + trailing marker). No sender delta prefix: the
        // generator never requests symlinks, so the sender has nothing
        // to send for them.
        let opts = FileListDecodeOptions {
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
        };
        let target = "../rel/target.bin";
        let entry = symlink_file_list_entry("link.lnk", target);
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);
        let mut finish_tail = vec![0x00; PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD];
        finish_tail.extend_from_slice(&build_summary_frame_bytes(31));

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &finish_tail));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00]));

        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut baseline = MemoryBaseline::new(Vec::new());
        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        d.drive_download_through_delta_streaming(
            RemoteCommandSpec::capture_download("/remote/link.lnk"),
            &mut baseline,
            &mut writer,
            &MockSigAdapter::default(),
            &mut sink,
        )
        .await
        .expect("symlink download must complete without signature/delta phases");

        let downloaded = d.downloaded_entry().expect("flist entry retained");
        assert!(is_symlink_mode(downloaded.mode));
        assert_eq!(
            downloaded.symlink_target.as_deref(),
            Some(target.as_bytes())
        );
        assert!(
            downloaded.checksum.is_empty(),
            "symlink entries carry no flist checksum on the wire"
        );
        assert!(
            captured.lock().expect("captured lock").is_empty(),
            "no reconstruction bytes may reach the writer for a symlink"
        );
        assert!(d.reconstructed().is_none());
        assert!(d.sent_sum_head().is_none(), "no signature phase for links");
        assert!(d.received_file_checksum().is_none());
        assert_eq!(d.phase(), AerorsyncSessionPhase::DeltaReceived);

        d.finish_session(&mut sink).await.unwrap();
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);

        // Outbound pin: client preamble, then exactly the receiver
        // housekeeping prefix (4 zero bytes), the phase-marker tail
        // (5 NDX_DONE), and the finish ACK marker: never an
        // ndx + iflags + sum_head signature request for the link.
        let outbound_arc = {
            let guard = last_raw_outbound.lock().unwrap();
            guard
                .as_ref()
                .expect("raw stream must have been opened")
                .clone()
        };
        let outbound = outbound_arc.lock().unwrap().clone();
        // Derived from the shipping profile rather than re-typed: this
        // test checks that the driver EMITS what it advertises, while
        // `preamble_profile_default_is_byte_pinned` is the single place
        // that pins the literal strings. Duplicating them here is what
        // let the advertisement and its pins drift apart before.
        let expected_client = encode_client_preamble(&ClientPreamble {
            protocol_version: 31,
            checksum_algos: PreambleProfile::default().checksum_algos,
            compression_algos: PreambleProfile::default().compression_algos,
            consumed: 0,
        });
        let expected_after_preamble = [
            mux_frame(MuxTag::Data, &[0x00; A2_2_DOWNLOAD_SIGNATURE_PREFIX_ZEROS]),
            mux_frame(
                MuxTag::Data,
                &[0x00; A2_2_DOWNLOAD_SIGNATURE_TAIL_NDX_DONE_COUNT],
            ),
            mux_frame(MuxTag::Data, &[0x00]),
        ]
        .concat();
        assert_eq!(
            &outbound[expected_client.len()..],
            expected_after_preamble.as_slice(),
            "symlink download outbound must be housekeeping + phase markers only"
        );
    }

    #[tokio::test]
    async fn driver_download_symlink_bulk_path_skips_phases_too() {
        // Bulk twin of the streaming test: `drive_download_through_delta`
        // must take the same flist-only branch. `reconstructed` stays
        // None on purpose: a symlink has no content stream, consumers
        // read `downloaded_entry().symlink_target` instead.
        let opts = FileListDecodeOptions {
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
        };
        let entry = symlink_file_list_entry("link.lnk", "t/rel.bin");
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        d.drive_download_through_delta(
            RemoteCommandSpec::capture_download("/remote/link.lnk"),
            b"",
            &MockSigAdapter::default(),
            &mut sink,
        )
        .await
        .expect("bulk symlink download must complete after the flist");

        assert!(d.reconstructed().is_none());
        assert!(d.sent_sum_head().is_none());
        assert_eq!(
            d.downloaded_entry()
                .and_then(|e| e.symlink_target.as_deref()),
            Some(&b"t/rel.bin"[..])
        );
        assert_eq!(d.phase(), AerorsyncSessionPhase::DeltaReceived);
    }

    #[tokio::test]
    async fn driver_upload_sigs_split_across_data_frames_reassemble() {
        // Split the signature payload across 3 MSG_DATA frames: header
        // + first block + remaining two blocks. Driver must accumulate
        // the prefix and decode correctly.
        let head = SumHead {
            count: 3,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![
            make_sig_block(0xAAAAAAAA, 0x11, 2),
            make_sig_block(0xBBBBBBBB, 0x22, 2),
            make_sig_block(0xCCCCCCCC, 0x33, 2),
        ];
        let full_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        // Carve out: header (ndx+iflags+sum_head) is roughly 1+2+16 = 19
        // bytes, but ndx encoding varies. Pick a conservative split.
        let split_a = 5;
        let split_b = 19;
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &full_payload[..split_a]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &full_payload[split_a..split_b]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &full_payload[split_b..]));

        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.received_signatures().len(), 3);
        assert_eq!(d.received_signatures()[0].rolling, 0xAAAAAAAA);
        assert_eq!(d.received_signatures()[2].rolling, 0xCCCCCCCC);
    }

    #[tokio::test]
    async fn driver_download_signature_phase_aborts_on_cancel() {
        // Preamble + file list OK, then cancel fires before sigs emit.
        // Verify typed Cancelled and no signature outbound.
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));

        let transport = mock_transport_with_raw_inbound(inbound);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_handle = CancelHandle::new(cancel_flag.clone(), None);
        let mut d = AerorsyncDriver::new(transport, cancel_handle);
        let mut sink = CollectingSink::default();
        // Cancel before the driver starts.
        cancel_flag.store(true, Ordering::SeqCst);
        let adapter =
            MockSigAdapter::with_fixed_signatures(1024, vec![make_engine_sig(0, 0x11, 0x22, 1024)]);
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                b"abc",
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled);
        assert!(!d.committed());
        assert!(d.sent_signatures().is_empty());
    }

    #[tokio::test]
    async fn driver_signature_phase_frozen_oracle_byte_identical() {
        // Feed the full upload server->client capture and verify the
        // driver absorbs the real signature phase: 375 sum_blocks per
        // the frozen oracle's 256 KiB source file.
        let Some(frozen) = RealRsyncBaselineByteTranscript::try_load_frozen() else {
            eprintln!("frozen oracle missing: A2.2 upload sig pin skipped");
            return;
        };
        let transport = mock_transport_with_raw_inbound(frozen.upload_server_to_client.clone());
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let entry = sample_file_list_entry("target.bin");
        let outcome = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/workspace/upload/target.bin"),
                entry,
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await;
        // Either we reached the stub frontier (UnsupportedVersion) or an
        // InvalidFrame bail on the downstream NDX_DONE tail. Both are
        // acceptable as long as the 375-block signature phase decoded.
        assert!(
            d.received_signatures().len() == 375,
            "driver should decode 375 sum_blocks from the frozen oracle (got {}, outcome {outcome:?})",
            d.received_signatures().len()
        );
        assert_eq!(d.received_sum_head().map(|h| h.count), Some(375));
        // A2.3: the driver now proceeds into the delta phase after the
        // sigs. With a default MockSigAdapter the plan is empty but
        // END_FLAG+checksum are still emitted, which flips committed
        // to true. The frozen-oracle pin is on the signature decode
        // (375 blocks), not on the commit boundary.
    }

    // ---- A2.3 tests ------------------------------------------------------

    #[tokio::test]
    async fn driver_upload_delta_sends_ops_and_file_checksum() {
        // Happy path upload with a real delta plan. The adapter returns
        // mixed Literal + CopyBlock ops; verify the outbound capture
        // contains a mux-wrapped encode_delta_stream + END_FLAG + 16B
        // file checksum trailer.
        let head = SumHead {
            count: 2,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![
            make_sig_block(0x11111111, 0xAA, 2),
            make_sig_block(0x22222222, 0xBB, 2),
        ];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let adapter = MockSigAdapter::default().with_upload_plan(vec![
            EngineDeltaOp::Literal(b"hello".to_vec()),
            EngineDeltaOp::CopyBlock(0),
            EngineDeltaOp::Literal(b"world".to_vec()),
            EngineDeltaOp::CopyBlock(1),
        ]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                b"hello\0\0\0world",
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);
        assert!(d.committed(), "delta phase flips committed to true");
        // 4 ops emitted: 2 Literal + 2 CopyRun.
        assert_eq!(d.emitted_delta_ops().len(), 4);
        let literal_count = d
            .emitted_delta_ops()
            .iter()
            .filter(|op| matches!(op, DeltaOp::Literal { .. }))
            .count();
        assert_eq!(literal_count, 2);

        // The canonical test preamble negotiates md5. The outbound
        // capture must therefore contain the real negotiated trailer,
        // not the old hardcoded xxh128 bytes or the prototype's zero
        // placeholder.
        let expected_trailer = FileChecksumKind::Md5.digest(b"hello\0\0\0world");
        assert_eq!(expected_trailer.len(), 16);
        assert!(
            !expected_trailer.iter().all(|&b| b == 0),
            "md5 of a non-empty payload must not be all-zero"
        );
        let guard = last_raw_outbound.lock().unwrap();
        let outbound_arc = guard.as_ref().expect("raw stream must have opened");
        let outbound = outbound_arc.lock().unwrap().clone();
        assert!(
            outbound
                .windows(16)
                .any(|w| w == expected_trailer.as_slice()),
            "real negotiated md5 trailer must appear in outbound bytes"
        );
        assert!(d.sent_data_bytes() > 0);
    }

    #[tokio::test]
    async fn upload_file_list_and_trailer_follow_negotiated_algo_in_bulk_and_streaming_paths() {
        use md5::{Digest, Md5};

        let source = b"rsync-c-full-known-vector";
        let cases = [
            (XXH128_ALGO_NAME, compute_xxh128_wire(source)),
            (MD5_ALGO_NAME, Md5::digest(source).to_vec()),
            (
                XXH64_ALGO_NAME,
                vec![0x52, 0x80, 0x6e, 0xc1, 0x30, 0x3f, 0x06, 0x34],
            ),
            (
                XXH3_ALGO_NAME,
                vec![0x1b, 0x50, 0x88, 0xcd, 0xd5, 0x07, 0x4a, 0xd3],
            ),
            // Y-RSC.3: md4 and sha1 file-list digest + trailer are plain
            // UNSEEDED hashes even though the fixture preamble carries a
            // nonzero checksum_seed (0x1234_5678): `sum_init` /
            // `file_checksum` never seed the negotiated winner. Expected
            // bytes from an independent python oracle (RFC 1320 MD4 /
            // hashlib sha1), not from the crates under test.
            (
                MD4_ALGO_NAME,
                vec![
                    0x55, 0x78, 0x31, 0x98, 0xcb, 0x18, 0x55, 0xc7, 0x10, 0x84, 0x40, 0x04, 0xf6,
                    0x0d, 0x35, 0x19,
                ],
            ),
            (
                SHA1_ALGO_NAME,
                vec![
                    0xec, 0xb3, 0xea, 0x04, 0x18, 0x20, 0x2b, 0x92, 0xfd, 0x27, 0x80, 0xbe, 0x94,
                    0xed, 0xc4, 0xc4, 0xc6, 0x4b, 0x70, 0x07,
                ],
            ),
        ];

        for (algorithm, expected) in cases {
            let head = SumHead {
                count: 0,
                block_length: 0,
                checksum_length: 0,
                remainder_length: 0,
            };
            let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &[]);
            let server_preamble = encode_server_preamble(&ServerPreamble {
                protocol_version: 31,
                compat_flags: 0x87 | CF_CHKSUM_SEED_FIX,
                checksum_algos: algorithm.to_string(),
                compression_algos: "none".to_string(),
                checksum_seed: 0x1234_5678,
                consumed: 0,
            });
            let profile = PreambleProfile {
                checksum_algos: algorithm.to_string(),
                compression_algos: "none".to_string(),
            };

            let mut bulk_inbound = server_preamble.clone();
            bulk_inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
            let bulk_transport = mock_transport_with_raw_inbound(bulk_inbound);
            let bulk_outbound = bulk_transport.last_raw_outbound.clone();
            let mut bulk_driver =
                make_driver(bulk_transport).with_preamble_profile(profile.clone());
            bulk_driver
                .drive_upload_through_delta(
                    RemoteCommandSpec::capture_upload("/remote/target.bin"),
                    sample_file_list_entry("target.bin"),
                    source,
                    &CurrentDeltaSyncBridge::new(),
                    &mut CollectingSink::default(),
                )
                .await
                .unwrap_or_else(|error| panic!("bulk {algorithm} upload failed: {error:?}"));
            let bulk_bytes = {
                let guard = bulk_outbound.lock().unwrap();
                let bytes = guard.as_ref().expect("bulk raw stream").lock().unwrap();
                bytes.clone()
            };
            let (bulk_flist, bulk_trailer) = decode_upload_file_and_trailer_checksums(
                &bulk_bytes,
                expected.len(),
                DeltaStreamGrammar::Raw,
            );
            assert_eq!(bulk_flist, expected, "bulk {algorithm} file-list digest");
            assert_eq!(bulk_trailer, expected, "bulk {algorithm} trailer");

            let mut stream_inbound = server_preamble;
            stream_inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
            let stream_transport = mock_transport_with_raw_inbound(stream_inbound);
            let stream_outbound = stream_transport.last_raw_outbound.clone();
            let mut stream_driver = make_driver(stream_transport).with_preamble_profile(profile);
            stream_driver
                .drive_upload_through_delta_streaming(
                    RemoteCommandSpec::capture_upload("/remote/target.bin"),
                    sample_file_list_entry("target.bin"),
                    std::io::Cursor::new(source.to_vec()),
                    source.len() as u64,
                    &CurrentDeltaSyncBridge::new(),
                    &mut CollectingSink::default(),
                )
                .await
                .unwrap_or_else(|error| panic!("streaming {algorithm} upload failed: {error:?}"));
            let stream_bytes = {
                let guard = stream_outbound.lock().unwrap();
                let bytes = guard.as_ref().expect("stream raw stream").lock().unwrap();
                bytes.clone()
            };
            let (stream_flist, stream_trailer) = decode_upload_file_and_trailer_checksums(
                &stream_bytes,
                expected.len(),
                DeltaStreamGrammar::Raw,
            );
            assert_eq!(
                stream_flist, expected,
                "streaming {algorithm} file-list digest"
            );
            assert_eq!(stream_trailer, expected, "streaming {algorithm} trailer");
        }
    }

    /// S8j pin: a single `EngineDeltaOp::Literal` whose zstd-compressed
    /// output exceeds `MAX_DELTA_LITERAL_LEN` (= 16383) MUST be split
    /// into several consecutive `DeltaOp::Literal` wire records rather
    /// than bailed with `InvalidFrame`. Mirrors `send_zstd_token`
    /// (token.c:678-776) flushing the zstd output buffer whenever it
    /// reaches `MAX_DATA_COUNT` and emitting a fresh DEFLATED_DATA
    /// frame with the rest. Pre-S8j the driver rejected anything
    /// larger than 16 KiB of compressed literal, capping the native
    /// path well below real-file sizes.
    #[tokio::test]
    async fn driver_upload_delta_splits_large_compressed_literal_into_multiple_tokens() {
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11111111, 0xAA, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);

        // 64 KiB of pseudo-random bytes. Zstd cannot meaningfully
        // compress pseudo-random data, so the compressed blob will be
        // ~64 KiB: comfortably above `MAX_DELTA_LITERAL_LEN = 16383`
        // and therefore guaranteed to trigger the S8j chunk-split path.
        // Using a fixed seed keeps the assertion shape stable across
        // runs regardless of the exact zstd block layout.
        let mut payload = vec![0u8; 64 * 1024];
        let mut seed = 0xDEAD_BEEFu32;
        for chunk in payload.chunks_exact_mut(4) {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            chunk.copy_from_slice(&seed.to_le_bytes());
        }

        let adapter = MockSigAdapter::default()
            .with_upload_plan(vec![EngineDeltaOp::Literal(payload.clone())]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &payload,
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        // Reaches the A2.3 stub frontier: the delta phase itself must
        // have succeeded (no InvalidFrame) for this to happen.
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);

        // Every emitted Literal MUST fit the DEFLATED_DATA length
        // budget. Multiple consecutive Literals are the whole point of
        // the split.
        let literal_ops: Vec<&DeltaOp> = d
            .emitted_delta_ops()
            .iter()
            .filter(|op| matches!(op, DeltaOp::Literal { .. }))
            .collect();
        assert!(
            literal_ops.len() >= 2,
            "64 KiB pseudo-random payload must produce multiple \
             DEFLATED_DATA records (got {})",
            literal_ops.len()
        );
        for op in &literal_ops {
            if let DeltaOp::Literal { compressed_payload } = op {
                assert!(
                    !compressed_payload.is_empty()
                        && compressed_payload.len() <= MAX_DELTA_LITERAL_LEN,
                    "chunk size {} out of (0, {}]: S8j must clamp every \
                     chunk to the 14-bit DEFLATED_DATA length budget",
                    compressed_payload.len(),
                    MAX_DELTA_LITERAL_LEN
                );
            }
        }

        // Round-trip: concatenating the compressed chunks back through
        // the session DCtx must recover the original bytes: this is
        // what a real rsync receiver would see across the consecutive
        // DEFLATED_DATA frames (single session-wide DCtx per token.c
        // recv_zstd_token).
        let joined: Vec<u8> = literal_ops
            .iter()
            .flat_map(|op| match op {
                DeltaOp::Literal { compressed_payload } => compressed_payload.clone(),
                _ => Vec::new(),
            })
            .collect();
        let recovered =
            crate::aerorsync::real_wire::decompress_zstd_literal_stream(&[joined.as_slice()])
                .expect("decompress joined chunks");
        assert_eq!(
            recovered, payload,
            "concatenated chunk decompression must recover the original literal"
        );
    }

    /// When `none` wins, the stock receiver reads raw int32 tokens
    /// (`simple_recv_token`, `token.c:290-302`). Before the fix both upload
    /// paths framed literals as DEFLATED_DATA records and ended with
    /// END_FLAG, which that receiver misreads as literal lengths. The bulk
    /// path carries copies in both orders around a literal longer than one
    /// raw chunk; the streaming path a whole-file literal longer than one
    /// raw chunk. Both must decode with the raw grammar, byte for byte.
    #[tokio::test]
    async fn driver_upload_writes_the_raw_grammar_when_none_wins() {
        use crate::aerorsync::engine_adapter::EngineDeltaOp as Op;

        let profile = PreambleProfile {
            checksum_algos: "md5".to_string(),
            compression_algos: "none".to_string(),
        };
        let literal: Vec<u8> = (0..40_000u32)
            .map(|i| (i.wrapping_mul(31) >> 3) as u8)
            .collect();
        let source = b"source bytes whose md5 is the trailer".to_vec();

        // Bulk path, canned plan: copy, literal, copy.
        let head = SumHead {
            count: 2,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![
            make_sig_block(0x1111_1111, 0xAA, 2),
            make_sig_block(0x2222_2222, 0xBB, 2),
        ];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);
        let outbound = transport.last_raw_outbound.clone();
        let adapter = MockSigAdapter::default().with_upload_plan(vec![
            Op::CopyBlock(1),
            Op::Literal(literal.clone()),
            Op::CopyBlock(0),
        ]);
        let mut d = make_driver(transport).with_preamble_profile(profile.clone());
        let _ = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &source,
                &adapter,
                &mut CollectingSink::default(),
            )
            .await;
        assert_eq!(d.negotiated_compression_algo(), Some("none"));
        let bytes = {
            let guard = outbound.lock().unwrap();
            let bytes = guard.as_ref().expect("bulk raw stream").lock().unwrap();
            bytes.clone()
        };
        let (_, report) = decode_upload_entry_and_delta_report(&bytes, 16, DeltaStreamGrammar::Raw);
        let mut copies = Vec::new();
        let mut literal_bytes = Vec::new();
        let mut pieces = Vec::new();
        for op in &report.ops {
            match op {
                DeltaOp::CopyRun {
                    start_token_index,
                    run_length,
                } => {
                    assert!(literal_bytes.is_empty() || literal_bytes.len() == literal.len());
                    copies.push((*start_token_index, *run_length));
                }
                DeltaOp::Literal { compressed_payload } => {
                    assert_eq!(copies.len(), 1, "the literal sits between the two copies");
                    literal_bytes.extend_from_slice(compressed_payload);
                    pieces.push(compressed_payload.len());
                }
            }
        }
        assert_eq!(copies, vec![(1, 1), (0, 1)]);
        assert_eq!(literal_bytes, literal, "raw literal bytes, uncompressed");
        // Codex L2 3532: raw pieces are `CHUNK_SIZE` long, as
        // `simple_send_token` writes them, not cut at the 16383 bytes of a
        // DEFLATED_DATA record.
        assert_eq!(
            pieces,
            vec![RAW_LITERAL_CHUNK, literal.len() - RAW_LITERAL_CHUNK],
            "bulk raw literal pieces"
        );
        assert_eq!(report.file_checksum, FileChecksumKind::Md5.digest(&source));

        // Streaming path, whole-file literal (no baseline).
        let empty = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(
            MuxTag::Data,
            &build_sig_phase_payload(1, 0x8002, &empty, &[]),
        ));
        let transport = mock_transport_with_raw_inbound(inbound);
        let outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport).with_preamble_profile(profile);
        d.drive_upload_through_delta_streaming(
            RemoteCommandSpec::capture_upload("/remote/target.bin"),
            sample_file_list_entry("target.bin"),
            std::io::Cursor::new(literal.clone()),
            literal.len() as u64,
            &CurrentDeltaSyncBridge::new(),
            &mut CollectingSink::default(),
        )
        .await
        .expect("streaming upload with none");
        let bytes = {
            let guard = outbound.lock().unwrap();
            let bytes = guard
                .as_ref()
                .expect("streaming raw stream")
                .lock()
                .unwrap();
            bytes.clone()
        };
        let (_, report) = decode_upload_entry_and_delta_report(&bytes, 16, DeltaStreamGrammar::Raw);
        let streamed: Vec<u8> = report
            .ops
            .iter()
            .flat_map(|op| match op {
                DeltaOp::Literal { compressed_payload } => compressed_payload.clone(),
                DeltaOp::CopyRun { .. } => panic!("no baseline, no copy: {op:?}"),
            })
            .collect();
        assert_eq!(streamed, literal, "streaming raw literal bytes");
        let pieces: Vec<usize> = report
            .ops
            .iter()
            .map(|op| match op {
                DeltaOp::Literal { compressed_payload } => compressed_payload.len(),
                DeltaOp::CopyRun { .. } => 0,
            })
            .collect();
        assert_eq!(
            pieces,
            vec![RAW_LITERAL_CHUNK, literal.len() - RAW_LITERAL_CHUNK],
            "streaming raw literal pieces"
        );
        assert_eq!(report.file_checksum, FileChecksumKind::Md5.digest(&literal));
    }

    /// Codex L2 3532: an engine copy outside the signature the receiver
    /// sent, or past what an int32 token carries, is reported as an engine
    /// fault, never encoded (a negative index would read as `END` or as a
    /// literal length in the raw grammar).
    #[test]
    fn copy_block_op_stays_inside_the_received_signature() {
        for idx in [0, 2] {
            assert_eq!(
                copy_block_op(idx, 3).expect("inside the signature"),
                DeltaOp::CopyRun {
                    start_token_index: idx as i32,
                    run_length: 1,
                }
            );
        }
        for (idx, count) in [
            (3, 3),
            (0, 0),
            (i32::MAX as u32 + 1, i32::MAX),
            (u32::MAX, i32::MAX),
        ] {
            let err = copy_block_op(idx, count).expect_err("outside the signature");
            assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
            assert!(err.detail.contains(&format!("block {idx}")), "{err:?}");
        }
    }

    #[tokio::test]
    async fn driver_download_delta_decodes_ops_and_reconstructs() {
        // Build a server-side delta stream manually: one CopyRun (run=2)
        // + one Literal + END_FLAG + 16-byte checksum trailer. The
        // driver must decode, decompress literals (if zstd negotiated),
        // call adapter.apply_delta, and stash `reconstructed`.
        use crate::aerorsync::real_wire::{compress_zstd_literal_stream, encode_delta_stream};
        let raw_literal = b"LITERAL_PAYLOAD_ABC";
        let compressed = compress_zstd_literal_stream(&[raw_literal.as_slice()]).unwrap();
        assert_eq!(compressed.len(), 1);
        let wire_ops = vec![
            DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 2,
            },
            DeltaOp::Literal {
                compressed_payload: compressed[0].clone(),
            },
        ];
        // MRSYNC01 cond. 4: the trailer is verified against the md5
        // digest (canonical preamble winner) of the reconstruction
        // BLK1 + BLK2 + raw_literal.
        let mut expected_recon = b"BLK1BLK2".to_vec();
        expected_recon.extend_from_slice(raw_literal);
        let expected_checksum = FileChecksumKind::Md5.digest(&expected_recon);
        let report = DeltaStreamReport {
            ops: wire_ops.clone(),
            file_checksum: expected_checksum.clone(),
        };
        let delta_bytes = encode_delta_stream(&report);

        // File list + terminator for download preamble.
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry_sized("target.bin", expected_recon.len()),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(2, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let destination_data: Vec<u8> = b"BLK1BLK2".to_vec(); // 8 bytes, 2 blocks of 4

        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &destination_data,
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);
        // Download stays PreCommit: the reconstructed bytes are in RAM,
        // A4 will flush + rename atomically.
        assert!(
            !d.committed(),
            "download path must stay PreCommit for A4 to decide atomicity"
        );
        // Reconstructed = dest[0..4] + dest[4..8] + "LITERAL_PAYLOAD_ABC".
        let reconstructed = d.reconstructed().expect("must be populated");
        assert_eq!(&reconstructed[0..4], b"BLK1");
        assert_eq!(&reconstructed[4..8], b"BLK2");
        assert_eq!(&reconstructed[8..], raw_literal.as_slice());
        // File checksum trailer exposed.
        assert_eq!(
            d.received_file_checksum(),
            Some(expected_checksum.as_slice()),
        );
    }

    /// S8j download-side pin: a logical literal split by the server
    /// across N consecutive `DEFLATED_DATA` frames MUST coalesce back
    /// into a single `EngineDeltaOp::Literal` on the engine plan. This
    /// mirrors `send_zstd_token`'s flush-on-MAX_DATA_COUNT behaviour
    /// (token.c:678-776) and the receiver's session-wide `zstd_dctx`
    /// concatenation semantics (token.c:778+). Pre-S8j download, the
    /// driver inferred 1 wire Literal = 1 engine Literal, which
    /// silently doubled the engine literal count whenever a chunk
    /// boundary fell inside a run.
    #[tokio::test]
    async fn driver_download_delta_coalesces_consecutive_literal_chunks_into_one_engine_literal() {
        use crate::aerorsync::real_wire::{compress_zstd_literal_stream, encode_delta_stream};

        // Build a 64 KiB pseudo-random logical literal: zstd cannot
        // meaningfully compress high-entropy bytes, so the compressed
        // blob stays above `MAX_DELTA_LITERAL_LEN = 16383` and
        // requires at least 3 DEFLATED_DATA frames. Writing 4 bytes
        // per LCG step (vs 1 byte of the low byte only) keeps the
        // entropy high enough to defeat zstd's level-3 matcher.
        let mut logical_literal = vec![0u8; 64 * 1024];
        let mut seed = 0xCAFE_BABEu32;
        for chunk in logical_literal.chunks_exact_mut(4) {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            chunk.copy_from_slice(&seed.to_le_bytes());
        }
        let compressed = compress_zstd_literal_stream(&[logical_literal.as_slice()])
            .expect("zstd compress literal");
        assert_eq!(compressed.len(), 1);
        let full_blob = &compressed[0];
        assert!(
            full_blob.len() > MAX_DELTA_LITERAL_LEN,
            "test precondition: compressed blob {} must exceed MAX_DELTA_LITERAL_LEN {}",
            full_blob.len(),
            MAX_DELTA_LITERAL_LEN
        );
        // Split the logical literal's compressed blob into 16383-byte
        // wire chunks: exactly what stock rsync's `send_zstd_token`
        // would emit.
        let wire_literal_chunks: Vec<Vec<u8>> = full_blob
            .chunks(MAX_DELTA_LITERAL_LEN)
            .map(<[u8]>::to_vec)
            .collect();
        assert!(
            wire_literal_chunks.len() >= 3,
            "test precondition: need ≥3 chunks to cover the coalesce case"
        );

        // Sandwich the chunk run with CopyRuns on both sides to
        // exercise boundary detection from BOTH directions.
        let mut wire_ops = vec![DeltaOp::CopyRun {
            start_token_index: 0,
            run_length: 1,
        }];
        for chunk in &wire_literal_chunks {
            wire_ops.push(DeltaOp::Literal {
                compressed_payload: chunk.clone(),
            });
        }
        wire_ops.push(DeltaOp::CopyRun {
            start_token_index: 1,
            run_length: 1,
        });

        // MRSYNC01 cond. 4: trailer = md5 of BLK1 + logical_literal + BLK2.
        let mut expected_recon = b"BLK1".to_vec();
        expected_recon.extend_from_slice(&logical_literal);
        expected_recon.extend_from_slice(b"BLK2");
        let report = DeltaStreamReport {
            ops: wire_ops.clone(),
            file_checksum: FileChecksumKind::Md5.digest(&expected_recon),
        };
        let delta_bytes = encode_delta_stream(&report);

        let opts = FileListDecodeOptions {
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
        };
        // The file list announces the real size, as a sender does: the
        // receive pump refuses output past it.
        let entry = FileListEntry {
            size: expected_recon.len() as i64,
            ..sample_file_list_entry("target.bin")
        };
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(2, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));

        // 2 baseline blocks of 4 bytes each: BLK1 (index 0), BLK2 (index 1).
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let destination_data: Vec<u8> = b"BLK1BLK2".to_vec();

        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &destination_data,
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);

        // Reconstructed must equal BLK1 + logical_literal + BLK2 -
        // proof that the N wire chunks collapsed back into exactly
        // ONE engine literal, and the session DCtx recovered the
        // original 40 KiB stream.
        let reconstructed = d.reconstructed().expect("must be populated");
        let mut expected = b"BLK1".to_vec();
        expected.extend_from_slice(&logical_literal);
        expected.extend_from_slice(b"BLK2");
        assert_eq!(
            reconstructed.len(),
            expected.len(),
            "reconstructed length mismatch: got {}, expected {}",
            reconstructed.len(),
            expected.len()
        );
        assert_eq!(
            reconstructed,
            &expected,
            "S8j download coalesce must recover BLK1 + logical_literal + BLK2 \
             even when the logical literal arrives across {} DEFLATED_DATA chunks",
            wire_literal_chunks.len()
        );
    }

    #[tokio::test]
    async fn driver_download_delta_rejects_ndx_done_in_place_of_the_header() {
        let opts = FileListDecodeOptions {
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let summary_bytes = build_summary_frame_bytes(31);

        let mut noop_and_tail = Vec::new();
        noop_and_tail.push(0x00);
        noop_and_tail.extend_from_slice(&[0x00; PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD]);
        noop_and_tail.extend_from_slice(&summary_bytes);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &noop_and_tail));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let destination_data: Vec<u8> = b"BLK1BLK2".to_vec();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_download_through_delta(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &destination_data,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("a download answered without the file header must fail");

        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(err.detail.contains("NDX_DONE before the header"), "{err:?}");
        assert!(
            d.reconstructed().is_none(),
            "the local baseline must never be passed off as the remote file"
        );
        assert!(!d.committed());
        assert_eq!(
            crate::aerorsync::fallback_policy::classify_fallback(&err, d.committed()),
            crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback,
            "a refusal before any byte is committed leaves the classic path open"
        );
    }

    /// The stock sender that cannot open the requested file writes
    /// nothing on the data stream: it sends `MSG_NO_SEND` and waits
    /// (`sender.c::send_files`). The driver must fail on that message
    /// instead of blocking on a header that never comes.
    #[tokio::test]
    async fn driver_download_fails_on_msg_no_send_instead_of_waiting() {
        let opts = FileListDecodeOptions {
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::NoSend, &1u32.to_le_bytes()));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let destination_data: Vec<u8> = b"BLK1BLK2".to_vec();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_download_through_delta(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &destination_data,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("MSG_NO_SEND must fail the download");

        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(
            err.detail.contains("MSG_NO_SEND for file index 1"),
            "{err:?}"
        );
        assert!(d.reconstructed().is_none());
        assert!(!d.committed());
        assert_eq!(
            crate::aerorsync::fallback_policy::classify_fallback(&err, d.committed()),
            crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback,
            "a refusal before any byte is committed leaves the classic path open"
        );
    }

    /// A sender that names the file but leaves `ITEM_TRANSFER` clear is
    /// reporting on it, not sending it (`sender.c::send_files`). On a
    /// single-file download that is a refusal: nothing may be installed.
    #[tokio::test]
    async fn driver_download_delta_rejects_an_answer_without_item_transfer() {
        let inbound = download_inbound_answered_without_item_transfer();
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let destination_data: Vec<u8> = b"BLK1BLK2".to_vec();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_download_through_delta(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &destination_data,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("an answer without ITEM_TRANSFER must fail the download");

        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(
            err.detail
                .contains("index 1 answered without ITEM_TRANSFER, iflags 0x0000"),
            "{err:?}"
        );
        assert!(
            d.reconstructed().is_none(),
            "the local baseline must never be passed off as the remote file"
        );
        assert!(!d.committed());
        assert_eq!(
            crate::aerorsync::fallback_policy::classify_fallback(&err, d.committed()),
            crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback,
            "a refusal before any byte is committed leaves the classic path open"
        );
    }

    #[tokio::test]
    async fn driver_upload_delta_flips_committed_on_first_op() {
        // Even an empty delta plan still emits END_FLAG + checksum,
        // which crosses the PreCommit boundary. Pin the flip timing.
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        assert!(!d.committed(), "starts false");
        let _ = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/x"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await;
        assert!(d.committed(), "flips true after delta phase completes");
    }

    #[tokio::test]
    async fn driver_download_delta_preserves_committed_false() {
        // Full happy download → committed MUST stay false. A4 owns the
        // PostCommit flip when it opens the temp file.
        let wire_ops = vec![DeltaOp::CopyRun {
            start_token_index: 0,
            run_length: 1,
        }];
        // MRSYNC01 cond. 4: trailer = md5 of the 4-byte reconstruction.
        let report = DeltaStreamReport {
            ops: wire_ops,
            file_checksum: FileChecksumKind::Md5.digest(b"BLK0"),
        };
        let delta_bytes = encode_delta_stream(&report);

        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter =
            MockSigAdapter::with_fixed_signatures(4, vec![make_engine_sig(0, 0xA0, 0x01, 4)]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let _ = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/x"),
                b"BLK0",
                &adapter,
                &mut sink,
            )
            .await;
        assert!(!d.committed(), "download A2.3 never crosses PreCommit");
    }

    #[tokio::test]
    async fn driver_download_delta_aborts_on_terminal_oob_post_sigs() {
        // After the file list phase + local signature emission, server
        // sends a terminal Error OOB in place of the delta stream.
        // The driver must bail with RemoteError and committed stays false
        // (download path never crosses PreCommit in A2.3).
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Error, b"delta stream crashed"));
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter =
            MockSigAdapter::with_fixed_signatures(4, vec![make_engine_sig(0, 0xA0, 0x01, 4)]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/x"),
                b"BLK0",
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(err.detail.contains("delta stream crashed"));
        assert!(!d.committed(), "download stays PreCommit even on error");
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    #[tokio::test]
    async fn driver_upload_delta_cancel_surfaces_typed_cancelled() {
        // Cancel the driver before it reaches the delta phase: the
        // check_cancel guards inside send_delta_phase_single_file must
        // surface a typed Cancelled error, not a transport failure.
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_handle = CancelHandle::new(cancel_flag.clone(), None);
        let mut d = AerorsyncDriver::new(transport, cancel_handle);
        let mut sink = CollectingSink::default();
        cancel_flag.store(true, Ordering::SeqCst);
        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/x"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled);
    }

    #[tokio::test]
    async fn driver_delta_split_across_data_frames_reassembles() {
        // Split the delta stream across two Data frames. Driver must
        // accumulate payloads until decode_delta_stream succeeds.
        use crate::aerorsync::real_wire::encode_delta_stream;
        let wire_ops = vec![DeltaOp::CopyRun {
            start_token_index: 0,
            run_length: 1,
        }];
        // MRSYNC01 cond. 4: trailer = md5 of the 4-byte reconstruction.
        let expected_checksum = FileChecksumKind::Md5.digest(b"BLK0");
        let report = DeltaStreamReport {
            ops: wire_ops,
            file_checksum: expected_checksum.clone(),
        };
        let delta_bytes = encode_delta_stream(&report);
        let half = delta_bytes.len() / 2;

        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry_sized("target.bin", b"BLK0".len()),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(1, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes[..half]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes[half..]));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter =
            MockSigAdapter::with_fixed_signatures(4, vec![make_engine_sig(0, 0xA0, 0x01, 4)]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/x"),
                b"BLK0",
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert!(d.reconstructed().is_some());
        assert_eq!(
            d.received_file_checksum(),
            Some(expected_checksum.as_slice()),
        );
    }

    // ---- MRSYNC01 D-DL-QUAD: fused decode→decompress→apply pins ---------

    /// Shared fixture for the incremental-receive split sweeps: a
    /// two-block baseline (`BLK1`/`BLK2`), one CopyRun, a zstd literal
    /// run of two DEFLATED_DATA records (coalescing coverage), a second
    /// CopyRun, and the real md5 trailer the pump now verifies.
    /// Returns `(head_inbound, delta_bytes, expected_recon, expected_md5)`
    /// where `head_inbound` is everything before the delta frames.
    fn delta_split_fixture() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        delta_fixture_ending_with(b"BLK2")
    }

    /// [`delta_split_fixture`] whose second CopyRun copies `tail`, the
    /// baseline's second block: shorter than 4 bytes, it is the partial
    /// last block of a baseline that is not a whole number of blocks.
    fn delta_fixture_ending_with(tail: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        use crate::aerorsync::real_wire::{compress_zstd_literal_stream, encode_delta_stream};

        let lit_a: Vec<u8> = (0..120u32)
            .map(|i| ((i.wrapping_mul(2654435761).wrapping_add(0x1234_5678)) & 0xFF) as u8)
            .collect();
        let lit_b: Vec<u8> = (0..80u32)
            .map(|i| ((i.wrapping_mul(2246822519).wrapping_add(0x9E37_79B9)) & 0xFF) as u8)
            .collect();
        let blobs = compress_zstd_literal_stream(&[lit_a.as_slice(), lit_b.as_slice()])
            .expect("zstd compress literal");
        assert_eq!(blobs.len(), 2);

        let mut expected_recon = b"BLK1".to_vec();
        expected_recon.extend_from_slice(&lit_a);
        expected_recon.extend_from_slice(&lit_b);
        expected_recon.extend_from_slice(tail);
        let expected_md5 = FileChecksumKind::Md5.digest(&expected_recon);

        let report = DeltaStreamReport {
            ops: vec![
                DeltaOp::CopyRun {
                    start_token_index: 0,
                    run_length: 1,
                },
                DeltaOp::Literal {
                    compressed_payload: blobs[0].clone(),
                },
                DeltaOp::Literal {
                    compressed_payload: blobs[1].clone(),
                },
                DeltaOp::CopyRun {
                    start_token_index: 1,
                    run_length: 1,
                },
            ],
            file_checksum: expected_md5.clone(),
        };
        let delta_bytes = encode_delta_stream(&report);

        let opts = FileListDecodeOptions {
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry_sized("target.bin", expected_recon.len()),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);

        let mut head = canonical_server_preamble_bytes();
        head.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        head.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        head.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(2, 4)));
        (head, delta_bytes, expected_recon, expected_md5)
    }

    /// Drive one download whose delta stream arrives as `delta_frames`
    /// (each element becomes one MSG_DATA payload) and return the
    /// reconstructed bytes plus the recorded checksum.
    async fn drive_delta_with_frames(
        head: &[u8],
        delta_frames: &[Vec<u8>],
    ) -> (Vec<u8>, Option<Vec<u8>>) {
        let mut inbound = head.to_vec();
        for frame in delta_frames {
            // k=0 / k=len degenerate to a single frame: empty MSG_DATA
            // payloads carry no information and are skipped.
            if frame.is_empty() {
                continue;
            }
            inbound.extend_from_slice(&mux_frame(MuxTag::Data, frame));
        }
        let transport = mock_transport_with_raw_inbound(inbound);
        // Two 4-byte blocks: index 0 = "BLK1", index 1 = "BLK2".
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                b"BLK1BLK2",
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        (
            d.reconstructed().map(<[u8]>::to_vec).unwrap_or_default(),
            d.received_file_checksum().map(<[u8]>::to_vec),
        )
    }

    /// Condition 6 (driver level): the fused pump must reconstruct the
    /// identical file and record the identical trailer no matter where
    /// the delta stream is cut into MSG_DATA frames.
    #[tokio::test]
    async fn driver_download_delta_every_split_point_reconstructs_identically() {
        let (head, delta_bytes, expected_recon, expected_md5) = delta_split_fixture();
        for k in 0..=delta_bytes.len() {
            let frames = vec![delta_bytes[..k].to_vec(), delta_bytes[k..].to_vec()];
            let (recon, csum) = drive_delta_with_frames(&head, &frames).await;
            assert_eq!(
                recon, expected_recon,
                "reconstruction diverged at split {k}"
            );
            assert_eq!(
                csum.as_deref(),
                Some(expected_md5.as_slice()),
                "trailer diverged at split {k}"
            );
        }
    }

    /// Condition 6 (driver level): 200 deterministic multi-way splits.
    #[tokio::test]
    async fn driver_download_delta_seeded_splits_reconstruct_identically() {
        let (head, delta_bytes, expected_recon, expected_md5) = delta_split_fixture();
        let mut rng = 0x243F_6A88_85A3_08D3u64;
        let mut next = move || {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        for case in 0..200u32 {
            let n_cuts = 1 + (next() % 4) as usize;
            let mut cuts = vec![0usize, delta_bytes.len()];
            for _ in 0..n_cuts {
                cuts.push((next() as usize) % (delta_bytes.len() + 1));
            }
            cuts.sort_unstable();
            cuts.dedup();
            let frames: Vec<Vec<u8>> = cuts
                .windows(2)
                .map(|w| delta_bytes[w[0]..w[1]].to_vec())
                .collect();
            let (recon, csum) = drive_delta_with_frames(&head, &frames).await;
            assert_eq!(
                recon, expected_recon,
                "reconstruction diverged in case {case}"
            );
            assert_eq!(
                csum.as_deref(),
                Some(expected_md5.as_slice()),
                "trailer diverged in case {case}"
            );
        }
    }

    /// Condition 9 pin: `session_stats.copy_blocks`/`matched_bytes`
    /// keep the exact values the retired loop published (two
    /// `CopyRun`s of length 1 over 4-byte blocks), and `literal_bytes`
    /// counts the 200 literal bytes as plaintext, as rsync's
    /// `literal_data` does (`receiver.c:327`), not their zstd size.
    #[tokio::test]
    async fn driver_download_delta_stats_match_retired_loop_values() {
        let (head, delta_bytes, _, _) = delta_split_fixture();
        let mut inbound = head;
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                b"BLK1BLK2",
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.session_stats().copy_blocks, 2);
        assert_eq!(d.session_stats().matched_bytes, 2 * 4);
        assert_eq!(d.session_stats().literal_bytes, 120 + 80);
    }

    /// A matched partial last block counts its own length, as rsync's
    /// `matched_data` does (`receiver.c:340-344`, `match.c:121`): over
    /// the baseline `BLK1BL` (4-byte blocks) the two CopyRuns reuse
    /// 4 + 2 bytes, not two whole blocks.
    #[tokio::test]
    async fn driver_download_delta_counts_a_partial_last_block_at_its_length() {
        let (head, delta_bytes, expected_recon, _) = delta_fixture_ending_with(b"BL");
        let mut inbound = head;
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 2),
            ],
        );
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let _ = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                b"BLK1BL",
                &adapter,
                &mut sink,
            )
            .await;
        assert_eq!(d.reconstructed.as_deref(), Some(expected_recon.as_slice()));
        let stats = d.session_stats();
        assert_eq!(stats.copy_blocks, 2);
        assert_eq!(stats.matched_bytes, 4 + 2);
        assert_eq!(stats.literal_bytes, 120 + 80);
        assert_eq!(
            stats.matched_bytes + stats.literal_bytes,
            expected_recon.len() as u64
        );
    }

    /// Drive one download over `head` + `delta_frames` and return the
    /// driver error together with the driver, for the failure pins.
    async fn drive_delta_expecting_error(
        head: &[u8],
        delta_frames: &[Vec<u8>],
    ) -> (AerorsyncError, AerorsyncDriver<MockRemoteShellTransport>) {
        drive_delta_expecting_error_with_tail(head, delta_frames, &[]).await
    }

    /// [`drive_delta_expecting_error`] with `tail` (raw mux bytes, for
    /// example a sentinel `MSG_ERROR` frame) appended after the delta
    /// frames.
    async fn drive_delta_expecting_error_with_tail(
        head: &[u8],
        delta_frames: &[Vec<u8>],
        tail: &[u8],
    ) -> (AerorsyncError, AerorsyncDriver<MockRemoteShellTransport>) {
        let mut inbound = head.to_vec();
        for frame in delta_frames {
            inbound.extend_from_slice(&mux_frame(MuxTag::Data, frame));
        }
        inbound.extend_from_slice(tail);
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                b"BLK1BLK2",
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        (err, d)
    }

    /// Condition 4 pin (driver level): the driver itself must refuse a
    /// reconstruction whose digest differs from the sender trailer, with
    /// a typed `RemoteError` naming the mismatch, and must not publish
    /// the reconstruction. Before D-DL-QUAD the driver only recorded the
    /// trailer and left the comparison to AeroFTP's transport layer, so
    /// this run reached the later `UnsupportedVersion` stub error.
    #[tokio::test]
    async fn driver_download_delta_refuses_a_wrong_trailer_itself() {
        let (head, mut delta_bytes, _, _) = delta_split_fixture();
        // The md5 trailer is the last 16 bytes of the delta stream.
        let last = delta_bytes.len() - 1;
        delta_bytes[last] ^= 0xFF;
        let (err, d) = drive_delta_expecting_error(&head, &[delta_bytes]).await;
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError, "{err:?}");
        assert!(
            err.detail.contains("checksum mismatch") && err.detail.contains("target.bin"),
            "detail must name the mismatch and the file: {}",
            err.detail
        );
        assert!(
            d.reconstructed().is_none(),
            "an unverified reconstruction must not be published"
        );
    }

    /// Condition 5 pin (driver level): a malformed delta token fails
    /// the transfer as soon as it is decoded, with a typed malformed
    /// error. Before D-DL-QUAD the decoder reported it as "truncated",
    /// so the driver kept pulling frames and surfaced an unrelated
    /// error instead. The frame after the malformed one is a sentinel
    /// `MSG_ERROR`: a driver that reads one more frame fails on the
    /// sentinel, so the pin proves that no further frame was pulled.
    #[tokio::test]
    async fn driver_download_delta_malformed_token_fails_as_malformed() {
        let (head, _, _, _) = delta_split_fixture();
        // CopyRun{0,1} (TOKEN_REL, rel 0), then 0x01: no token class.
        let first = vec![0x80u8, 0x01];
        let sentinel = mux_frame(
            MuxTag::Error,
            b"SENTINEL: the driver read past the malformed token",
        );
        let (err, _) = drive_delta_expecting_error_with_tail(&head, &[first], &sentinel).await;
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame, "{err:?}");
        assert!(
            err.detail.contains("malformed") && !err.detail.contains("SENTINEL"),
            "the error must name the malformed token, before the next frame: {}",
            err.detail
        );
    }

    /// One download over `inbound` that ends in a clean EOF, through
    /// the bulk (`streaming == false`) or the streaming entry point.
    /// Returns the driver result, the bulk reconstruction and the bytes
    /// the streaming writer received. The baseline stands for a stale
    /// local copy: installing it would pass for a successful update.
    /// The size guard of the transport layer is exercised separately,
    /// with a same-length file, in `delta_transport_impl`.
    async fn drive_download_to_clean_eof(
        inbound: Vec<u8>,
        streaming: bool,
    ) -> (Result<(), AerorsyncError>, Option<Vec<u8>>, Vec<u8>) {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let baseline_bytes = b"OLD1OLD2".to_vec();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        if streaming {
            let mut baseline = MemoryBaseline::new(baseline_bytes);
            let (mut writer, captured) = MockAsyncWriter::new();
            let result = d
                .drive_download_through_delta_streaming(
                    RemoteCommandSpec::capture_download("/remote/target.bin"),
                    &mut baseline,
                    &mut writer,
                    &adapter,
                    &mut sink,
                )
                .await;
            let written = captured.lock().expect("captured lock").clone();
            (result, None, written)
        } else {
            let result = d
                .drive_download_through_delta(
                    RemoteCommandSpec::capture_download("/remote/target.bin"),
                    &baseline_bytes,
                    &adapter,
                    &mut sink,
                )
                .await;
            (result, d.reconstructed().map(<[u8]>::to_vec), Vec::new())
        }
    }

    /// Check one download that ended in a clean EOF before the sender
    /// finished the file, including before its first byte. The close must
    /// fail as a truncation: no reconstruction published, nothing written,
    /// no clean-EOF class left on the error, and the pre-commit verdict
    /// of the classic SFTP fallback. Every violated expectation is
    /// returned instead of panicking, so a test that sweeps several cases
    /// reports all of them in one run (Codex L2 3528: on the base the
    /// bulk and the streaming path fail independently).
    fn eof_truncation_violations(
        result: Result<(), AerorsyncError>,
        reconstructed: Option<Vec<u8>>,
        written: Vec<u8>,
        case: &str,
    ) -> Vec<String> {
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};

        let mut violations = Vec::new();
        match result {
            Ok(()) => violations.push(format!(
                "{case}: a truncated download must fail, not install the baseline"
            )),
            Err(err) => {
                if err.kind != AerorsyncErrorKind::TransportFailure {
                    violations.push(format!("{case}: expected TransportFailure: {err:?}"));
                }
                if err.is_clean_transport_eof() {
                    violations.push(format!(
                        "{case}: the truncation must not keep the clean-EOF class: {err:?}"
                    ));
                }
                // Download never commits before the delta lands, so the
                // verdict is the classic SFTP fallback, never a hard error.
                let verdict = classify_fallback(&err, false);
                if verdict != FallbackVerdict::AttemptClassicSftpFallback {
                    violations.push(format!(
                        "{case}: expected the classic SFTP fallback, got {verdict:?}: {err:?}"
                    ));
                }
            }
        }
        if reconstructed.is_some() {
            violations.push(format!("{case}: no reconstruction may be published"));
        }
        if !written.is_empty() {
            violations.push(format!(
                "{case}: nothing may reach the writer ({} bytes)",
                written.len()
            ));
        }
        violations
    }

    /// Owner decision 2026-11-30, after Codex L2 3526: a clean EOF before
    /// any byte of the requested file is no longer the identical-baseline
    /// no-op. A clean exit status does not prove the local copy is
    /// current (libssh2 reports 0 also when no exit-status message
    /// arrived), and no other answer does on these paths: `NDX_DONE` and
    /// a skip notice are refused too. The close fails pre-commit on
    /// both paths, so the transport falls back to classic SFTP. Before
    /// the decision both paths installed the baseline as the result.
    #[tokio::test]
    async fn driver_download_clean_eof_before_the_file_falls_back() {
        let (head, _, _, _) = delta_split_fixture();
        let prefix_frame = mux_frame(MuxTag::Data, &download_sender_prefix(2, 4));
        assert!(head.ends_with(&prefix_frame));
        let inbound = head[..head.len() - prefix_frame.len()].to_vec();
        let mut violations = Vec::new();
        for streaming in [false, true] {
            let (result, reconstructed, written) =
                drive_download_to_clean_eof(inbound.clone(), streaming).await;
            violations.extend(eof_truncation_violations(
                result,
                reconstructed,
                written,
                &format!("no byte of the file, streaming={streaming}"),
            ));
        }
        assert!(violations.is_empty(), "{violations:#?}");
    }

    /// Codex L2 review 3524, finding 2: the sender wrote the complete
    /// file header (ndx, iflags, sum_head) announcing a transfer, then
    /// the channel closed cleanly before the first token. Before the
    /// fix both receive paths treated that close as the
    /// identical-baseline no-op and installed the old baseline as a
    /// successful update.
    #[tokio::test]
    async fn driver_download_clean_eof_after_the_file_header_is_a_truncation() {
        let (head, _, _, _) = delta_split_fixture();
        let mut violations = Vec::new();
        for streaming in [false, true] {
            let (result, reconstructed, written) =
                drive_download_to_clean_eof(head.clone(), streaming).await;
            violations.extend(eof_truncation_violations(
                result,
                reconstructed,
                written,
                &format!("header complete, streaming={streaming}"),
            ));
        }
        assert!(violations.is_empty(), "{violations:#?}");
    }

    /// Codex L2 review 3524, finding 2, partial header: one byte of the
    /// file header arrived, then the channel closed cleanly. The sender
    /// started this file, so the close is a truncation on both paths.
    #[tokio::test]
    async fn driver_download_clean_eof_inside_the_file_header_is_a_truncation() {
        let (head, _, _, _) = delta_split_fixture();
        let prefix = download_sender_prefix(2, 4);
        let prefix_frame = mux_frame(MuxTag::Data, &prefix);
        assert!(head.ends_with(&prefix_frame));
        let mut inbound = head[..head.len() - prefix_frame.len()].to_vec();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &prefix[..1]));
        let mut violations = Vec::new();
        for streaming in [false, true] {
            let (result, reconstructed, written) =
                drive_download_to_clean_eof(inbound.clone(), streaming).await;
            violations.extend(eof_truncation_violations(
                result,
                reconstructed,
                written,
                &format!("one header byte, streaming={streaming}"),
            ));
        }
        assert!(violations.is_empty(), "{violations:#?}");
    }

    /// Codex L2 re-review 3526, finding 2: the channel closes while the
    /// mux reader holds a PHYSICALLY incomplete frame of the file header
    /// (a partial mux header, or a header whose payload never fully
    /// arrived). No MSG_DATA frame was delivered, so the driver's byte
    /// counter has not moved; the close must still fail as a truncation
    /// on both paths.
    #[tokio::test]
    async fn driver_download_clean_eof_inside_a_mux_frame_is_a_truncation() {
        let (head, _, _, _) = delta_split_fixture();
        let prefix_frame = mux_frame(MuxTag::Data, &download_sender_prefix(2, 4));
        assert!(head.ends_with(&prefix_frame));
        let before_prefix = head.len() - prefix_frame.len();
        // 2 = inside the 4-byte mux header; 5 = header plus one byte of
        // a payload that announces more.
        let mut violations = Vec::new();
        for cut in [2usize, 5] {
            let inbound = head[..before_prefix + cut].to_vec();
            for streaming in [false, true] {
                let (result, reconstructed, written) =
                    drive_download_to_clean_eof(inbound.clone(), streaming).await;
                violations.extend(eof_truncation_violations(
                    result,
                    reconstructed,
                    written,
                    &format!("mux frame cut at {cut}, streaming={streaming}"),
                ));
            }
        }
        assert!(violations.is_empty(), "{violations:#?}");
    }

    /// Codex L2 review 3524, finding 4: when the peers settle on `none`,
    /// the stock sender writes literals and matches with the raw
    /// `simple_send_token` grammar (int32 LE tokens: positive = literal
    /// length, negative = `-(block + 1)`, zero = end), which the
    /// download receiver must decode as such, on both entry points.
    #[tokio::test]
    async fn driver_download_decodes_the_raw_grammar_when_none_wins() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let opts = FileListDecodeOptions {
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry_sized("target.bin", b"BLK1NEW-LITERAL-BYTESBLK2".len()),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: "md5".to_string(),
            compression_algos: "none".to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(2, 4)));

        let literal = b"NEW-LITERAL-BYTES";
        let mut expected = b"BLK1".to_vec();
        expected.extend_from_slice(literal);
        expected.extend_from_slice(b"BLK2");
        let mut delta = Vec::new();
        delta.extend_from_slice(&(-1i32).to_le_bytes());
        delta.extend_from_slice(&(literal.len() as i32).to_le_bytes());
        delta.extend_from_slice(literal);
        delta.extend_from_slice(&(-2i32).to_le_bytes());
        delta.extend_from_slice(&0i32.to_le_bytes());
        delta.extend_from_slice(&FileChecksumKind::Md5.digest(&expected));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta));

        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );

        let mut d = make_driver(mock_transport_with_raw_inbound(inbound.clone()));
        let mut sink = CollectingSink::default();
        d.drive_download_through_delta(
            RemoteCommandSpec::capture_download("/remote/target.bin"),
            b"BLK1BLK2",
            &adapter,
            &mut sink,
        )
        .await
        .expect("bulk raw-grammar download");
        assert_eq!(d.negotiated_compression_algo(), Some("none"));
        assert_eq!(d.reconstructed(), Some(expected.as_slice()));

        let mut d = make_driver(mock_transport_with_raw_inbound(inbound));
        let mut sink = CollectingSink::default();
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
        let (mut writer, captured) = MockAsyncWriter::new();
        d.drive_download_through_delta_streaming(
            RemoteCommandSpec::capture_download("/remote/target.bin"),
            &mut baseline,
            &mut writer,
            &adapter,
            &mut sink,
        )
        .await
        .expect("streaming raw-grammar download");
        assert_eq!(*captured.lock().expect("captured lock"), expected);
    }

    /// Drain every engine op [`DeltaReceiveDecoder`] can produce now.
    fn drain_receive_decoder(dec: &mut DeltaReceiveDecoder) -> Vec<EngineDeltaOp> {
        let mut out = Vec::new();
        while let Some(op) = dec.next_engine_op().expect("receive decoder step") {
            out.push(op);
        }
        out
    }

    /// Merge adjacent literals: the receive decoder splits a run into
    /// bounded pieces, the batch helper emits one literal per run, and
    /// both write the same bytes.
    fn coalesce_engine_literals(ops: Vec<EngineDeltaOp>) -> Vec<EngineDeltaOp> {
        let mut out: Vec<EngineDeltaOp> = Vec::new();
        for op in ops {
            if let EngineDeltaOp::Literal(bytes) = &op {
                if bytes.is_empty() {
                    continue;
                }
                if let Some(EngineDeltaOp::Literal(acc)) = out.last_mut() {
                    acc.extend_from_slice(bytes);
                    continue;
                }
            }
            out.push(op);
        }
        out
    }

    /// Wire ops for two literal runs in the shape both senders produce:
    /// each run is ONE compressed payload (one sync flush at the run
    /// end for deflate, `token.c:433-434`), cut into consecutive
    /// `Literal` records at arbitrary byte offsets.
    fn receive_decoder_wire_ops(run1: &[u8], run2: &[u8]) -> Vec<DeltaOp> {
        let lit = |bytes: &[u8]| DeltaOp::Literal {
            compressed_payload: bytes.to_vec(),
        };
        let cut1 = run1.len() / 3;
        let cut2 = 2 * run1.len() / 3;
        vec![
            DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 1,
            },
            lit(&run1[..cut1]),
            lit(&run1[cut1..cut2]),
            lit(&run1[cut2..]),
            DeltaOp::CopyRun {
                start_token_index: 1,
                run_length: 2,
            },
            lit(run2),
        ]
    }

    /// Codec equivalence pin: [`DeltaReceiveDecoder`] stepped op by op
    /// must write the same bytes, in the same order, as the batch
    /// helper `delta_wire_to_engine_ops`, for zstd, deflate and raw
    /// literals, including a run split across records and a trailing
    /// run closed by `finish()`.
    #[test]
    fn delta_receive_decoder_matches_batch_helper_across_compressions() {
        use crate::aerorsync::real_wire::{
            compress_deflate_literal_stream, compress_zstd_literal_stream,
        };

        let mut run1 = vec![0x11u8; 300];
        run1.extend((0..150u32).map(|i| (i % 251) as u8));
        let run2 = vec![0x22u8; 64];
        let plaintexts: [&[u8]; 2] = [run1.as_slice(), run2.as_slice()];

        let codecs = [
            (
                LiteralCompression::Zstd,
                compress_zstd_literal_stream(&plaintexts).expect("zstd fixture"),
            ),
            (
                LiteralCompression::Deflate,
                compress_deflate_literal_stream(&plaintexts).expect("deflate fixture"),
            ),
            (
                LiteralCompression::None,
                plaintexts.iter().map(|p| p.to_vec()).collect::<Vec<_>>(),
            ),
        ];

        for (compression, payloads) in codecs {
            assert_eq!(payloads.len(), 2, "{compression:?} fixture");
            let wire_ops = receive_decoder_wire_ops(&payloads[0], &payloads[1]);

            let d = make_driver(mock_transport());
            let batch = d
                .delta_wire_to_engine_ops(&wire_ops, &compression)
                .expect("batch conversion");

            let mut dec = DeltaReceiveDecoder::new(compression.clone());
            let mut fused = Vec::new();
            for op in &wire_ops {
                dec.push(op.clone()).expect("fused push");
                fused.extend(drain_receive_decoder(&mut dec));
            }
            dec.finish();
            fused.extend(drain_receive_decoder(&mut dec));

            assert_eq!(
                coalesce_engine_literals(fused),
                coalesce_engine_literals(batch),
                "fused ops diverged from batch for {compression:?}"
            );
        }

        // Unsupported compressor names fail in both paths; the fused
        // decoder fails on the first literal, before applying any byte.
        let unsupported = LiteralCompression::Unsupported("lz4".to_string());
        let wire_ops = vec![DeltaOp::Literal {
            compressed_payload: vec![0x01],
        }];
        let d = make_driver(mock_transport());
        assert!(d.delta_wire_to_engine_ops(&wire_ops, &unsupported).is_err());
        let mut dec = DeltaReceiveDecoder::new(unsupported);
        assert!(dec.push(wire_ops[0].clone()).is_err());
    }

    /// Review R1 pin: a file whose content changed entirely is ONE
    /// literal run. The receive decoder must stream it in bounded
    /// pieces instead of decompressing the run into one buffer, for
    /// zstd and deflate, and still produce the exact plaintext. The
    /// zero-filled half is the worst case for expansion: a single
    /// 16 KiB record of it decompresses to megabytes.
    #[test]
    fn delta_receive_decoder_streams_a_large_run_in_bounded_pieces() {
        use crate::aerorsync::real_wire::{
            compress_deflate_literal_stream, compress_zstd_literal_stream,
        };

        let mut plain = vec![0u8; 4 << 20];
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        plain.extend((0..(512 * 1024)).map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        }));
        // Largest piece one decoder step may hand out: the zstd staging
        // buffer (one zstd block) or the 32 KiB inflate staging buffer.
        let piece_bound = zstd::zstd_safe::DCtx::out_size().max(32 * 1024);

        for compression in [LiteralCompression::Zstd, LiteralCompression::Deflate] {
            let compressed = match compression {
                LiteralCompression::Zstd => compress_zstd_literal_stream(&[plain.as_slice()]),
                _ => compress_deflate_literal_stream(&[plain.as_slice()]),
            }
            .expect("compress large run")
            .remove(0);

            let mut dec = DeltaReceiveDecoder::new(compression.clone());
            let mut rebuilt: Vec<u8> = Vec::with_capacity(plain.len());
            let mut largest = 0usize;
            let mut collect = |ops: Vec<EngineDeltaOp>, rebuilt: &mut Vec<u8>| {
                for op in ops {
                    match op {
                        EngineDeltaOp::Literal(bytes) => {
                            largest = largest.max(bytes.len());
                            rebuilt.extend_from_slice(&bytes);
                        }
                        EngineDeltaOp::CopyBlock(idx) => panic!("unexpected CopyBlock({idx})"),
                    }
                }
            };
            for record in compressed.chunks(MAX_DELTA_LITERAL_LEN) {
                dec.push(DeltaOp::Literal {
                    compressed_payload: record.to_vec(),
                })
                .expect("push record");
                collect(drain_receive_decoder(&mut dec), &mut rebuilt);
            }
            dec.finish();
            collect(drain_receive_decoder(&mut dec), &mut rebuilt);

            assert!(
                rebuilt == plain,
                "{compression:?}: rebuilt {} bytes, expected {}",
                rebuilt.len(),
                plain.len()
            );
            assert!(
                largest <= piece_bound,
                "{compression:?}: a literal piece of {largest} bytes exceeds the \
                 {piece_bound}-byte step bound; the run is being buffered"
            );
        }
    }

    // ---- A2.4 tests ------------------------------------------------------

    fn build_summary_frame_bytes(protocol: u32) -> Vec<u8> {
        use crate::aerorsync::real_wire::encode_summary_frame;
        let frame = SummaryFrame {
            total_read: 12345,
            total_written: 67890,
            total_size: 4096,
            flist_buildtime: Some(7),
            flist_xfertime: Some(3),
        };
        encode_summary_frame(&frame, protocol)
    }

    async fn drive_upload_to_stub(
        d: &mut AerorsyncDriver<MockRemoteShellTransport>,
        sink: &mut CollectingSink,
    ) {
        drive_upload_to_stub_with_spec(d, sink, RemoteCommandSpec::capture_upload("/remote/x"))
            .await;
    }

    async fn drive_aerorsync_upload_to_stub(
        d: &mut AerorsyncDriver<MockRemoteShellTransport>,
        sink: &mut CollectingSink,
    ) {
        drive_upload_to_stub_with_spec(d, sink, RemoteCommandSpec::aerorsync_upload("/remote/x"))
            .await;
    }

    async fn drive_upload_to_stub_with_spec(
        d: &mut AerorsyncDriver<MockRemoteShellTransport>,
        sink: &mut CollectingSink,
        spec: RemoteCommandSpec,
    ) {
        // Reach the A2.3 stub frontier so finish_session has a live
        // stream to finalise.
        let err = d
            .drive_upload(
                spec,
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                sink,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
    }

    #[tokio::test]
    async fn driver_finish_session_upload_emits_ndx_done_phase_loop() {
        // B.2 Step 5 pin: stock rsync upload has no client->server
        // SummaryFrame. The client sender emits NDX_DONE for the two
        // send_files phase transitions, one final send_files NDX_DONE,
        // then the read_final_goodbye ACK NDX_DONE.
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        // Frozen upload oracle server->client tail:
        // phase-loop NDX_DONE x3, then read_final_goodbye NDX_DONE x2.
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00, 0x00, 0x00]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00]));
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        drive_upload_to_stub(&mut d, &mut sink).await;
        let outbound_before_finish = {
            let guard = last_raw_outbound.lock().unwrap();
            let outbound_arc = guard.as_ref().expect("raw stream must have been opened");
            let len = outbound_arc.lock().unwrap().len();
            len
        };

        d.finish_session(&mut sink)
            .await
            .expect("finish_session upload stock-rsync tail");

        let expected_suffix = [
            mux_frame(MuxTag::Data, &[0x00]),
            mux_frame(MuxTag::Data, &[0x00]),
            mux_frame(MuxTag::Data, &[0x00]),
            mux_frame(MuxTag::Data, &[0x00]),
        ]
        .concat();
        let guard = last_raw_outbound.lock().unwrap();
        let outbound_arc = guard.as_ref().expect("raw stream must have been opened");
        let outbound = outbound_arc.lock().unwrap().clone();
        assert_eq!(
            &outbound[outbound_before_finish..],
            expected_suffix.as_slice(),
            "upload finish must emit only NDX_DONE markers, no SummaryFrame"
        );
        assert!(
            d.received_summary().is_none(),
            "client-sender upload must not synthesize a SummaryFrame"
        );
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
    }

    #[tokio::test]
    async fn driver_finish_session_aerorsync_serve_upload_emits_summary_frame_and_completes() {
        // Dev helper compatibility: aerorsync_serve still expects the
        // legacy client-emitted NDX_DONE + SummaryFrame and returns one
        // trailing NDX_DONE byte.
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        // Trailing NDX_DONE (single 0x00 byte in MSG_DATA) from server.
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00]));
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_shutdown = transport.last_raw_shutdown.clone();
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        drive_aerorsync_upload_to_stub(&mut d, &mut sink).await;
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);

        d.finish_session(&mut sink)
            .await
            .expect("finish_session upload happy path");
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
        assert_eq!(d.session_role(), Some(SessionRole::Sender));

        // `received_summary()` now holds the LOCALLY emitted summary,
        // populated from the driver's counters as of the pre-emit
        // snapshot (matches rsync's `handle_stats` semantics).
        let summary = d.received_summary().expect("emitted summary cached");
        assert_eq!(summary.total_size, 4096, "from sample_file_list_entry");
        assert!(
            summary.total_written > 0,
            "total_written must be positive (pre-emit delta bytes)"
        );
        // Post-emit wire totals must be >= the pre-emit snapshot, since
        // the summary bytes themselves contribute to sent_data_bytes.
        assert!(
            (summary.total_written as u64) <= d.sent_data_bytes(),
            "summary.total_written ({}) must be <= post-finish sent_data_bytes ({})",
            summary.total_written,
            d.sent_data_bytes()
        );
        // `total_read` is snapshotted pre-emit; `read_trailing_ndx_done`
        // may pull one more byte after that. Invariant: summary value
        // is at most one byte behind the final driver counter.
        assert!(
            summary.total_read as u64 <= d.received_raw_bytes(),
            "summary.total_read ({}) must be <= final received_raw_bytes ({})",
            summary.total_read,
            d.received_raw_bytes()
        );
        assert!(
            d.received_raw_bytes() - summary.total_read as u64 <= 1,
            "trailing NDX_DONE read must add at most 1 byte after snapshot"
        );

        // Verify the outbound wire carries a MSG_DATA whose payload
        // starts with 0x00 (NDX_DONE) followed by the encoded summary.
        let expected_suffix = {
            let mut v = vec![0x00];
            v.extend_from_slice(&encode_summary_frame(summary, 31));
            v
        };
        let guard = last_raw_outbound.lock().unwrap();
        let outbound_arc = guard.as_ref().expect("raw stream must have been opened");
        let outbound = outbound_arc.lock().unwrap().clone();
        assert!(
            outbound
                .windows(expected_suffix.len())
                .any(|w| w == expected_suffix.as_slice()),
            "outbound must contain NDX_DONE + encoded summary as a single MSG_DATA payload"
        );

        // Shutdown flag must still be flipped by the driver.
        let shutdown_arc_guard = last_raw_shutdown.lock().unwrap();
        let shutdown_arc = shutdown_arc_guard
            .as_ref()
            .expect("raw stream must have been opened");
        assert!(
            *shutdown_arc.lock().unwrap(),
            "shutdown_raw_stream must flip the mock flag"
        );
    }

    #[tokio::test]
    async fn driver_finish_session_upload_populates_session_stats_from_counters() {
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00, 0x00, 0x00]));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00]));
        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        drive_upload_to_stub(&mut d, &mut sink).await;
        d.finish_session(&mut sink).await.unwrap();

        let sent = d.sent_data_bytes();
        let recv = d.received_raw_bytes();
        let stats = d.session_stats();
        assert!(sent > 0, "some data must have been written in upload");
        assert!(recv > 0, "some data must have been read for sig phase");
        assert_eq!(stats.bytes_sent, sent);
        assert_eq!(stats.bytes_received, recv);
        // Other SessionStats fields remain at their default: A4 populates
        // files_seen / files_delta / literal_bytes / matched_bytes from
        // its own instrumentation layer.
        assert_eq!(stats.files_seen, 0);
    }

    #[tokio::test]
    async fn driver_finish_session_upload_aborts_on_terminal_oob_in_trailing_slot() {
        // If the server sends an OOB Error where a phase-loop NDX_DONE is
        // expected, finish must bail with RemoteError and phase=Failed.
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        // Terminal Error occupies the trailing NDX_DONE slot.
        inbound.extend_from_slice(&mux_frame(MuxTag::Error, b"trailing phase crash"));
        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        drive_upload_to_stub(&mut d, &mut sink).await;
        let err = d.finish_session(&mut sink).await.unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(err.detail.contains("trailing phase crash"));
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    #[tokio::test]
    async fn driver_finish_session_cancel_surfaces_typed_cancelled() {
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        // No summary frame: but a cancel will fire before the read.
        let transport = mock_transport_with_raw_inbound(inbound);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_handle = CancelHandle::new(cancel_flag.clone(), None);
        let mut d = AerorsyncDriver::new(transport, cancel_handle);
        let mut sink = CollectingSink::default();
        drive_aerorsync_upload_to_stub(&mut d, &mut sink).await;
        cancel_flag.store(true, Ordering::SeqCst);
        let err = d.finish_session(&mut sink).await.unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled);
    }

    #[tokio::test]
    async fn driver_download_finish_session_preserves_committed_false() {
        // Full happy download + finish_session → session complete,
        // committed stays false (A4 flips it when writing to temp file).
        let wire_ops = vec![DeltaOp::CopyRun {
            start_token_index: 0,
            run_length: 1,
        }];
        let delta_bytes = encode_delta_stream(&DeltaStreamReport {
            ops: wire_ops,
            file_checksum: FileChecksumKind::Md5.digest(b"BLK0"),
        });
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry_sized("target.bin", b"BLK0".len()),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let summary_bytes = build_summary_frame_bytes(31);
        // S8j: real rsync 3.2.7 emits exactly 3 leading NDX_DONE
        // markers between the delta stream's file-csum trailer and the
        // SummaryFrame. `finish_session` on a Receiver-role driver now
        // drains them before decoding: replicate that shape here.
        let ndx_done_leading: Vec<u8> = vec![0x00; PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD];
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(1, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &ndx_done_leading));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &summary_bytes));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter =
            MockSigAdapter::with_fixed_signatures(4, vec![make_engine_sig(0, 0xA0, 0x01, 4)]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let _ = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/x"),
                b"BLK0",
                &adapter,
                &mut sink,
            )
            .await;
        d.finish_session(&mut sink).await.unwrap();
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
        assert!(
            !d.committed(),
            "download A2.4 stays PreCommit; A4 owns the flip"
        );
        assert!(d.reconstructed().is_some());
        // The remote sender read 12345 bytes and wrote 67890: from here that
        // is 12345 sent and 67890 received. The frame itself stays as sent.
        let summary = d.received_summary().expect("the summary arrived");
        assert_eq!((summary.total_read, summary.total_written), (12345, 67890));
        let stats = d.session_stats();
        assert_eq!((stats.bytes_sent, stats.bytes_received), (12345, 67890));
    }

    /// What rsync 3.2.7 and 3.5.0 answer for a path that is not there: a
    /// list with no entry and no I/O error. A remote error that says so, not
    /// a malformed frame.
    #[tokio::test]
    async fn download_of_a_missing_path_is_a_remote_error() {
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00, 0x00]));
        let mut d = make_driver(mock_transport_with_raw_inbound(inbound));
        let err = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/missing.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut CollectingSink::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError, "{}", err.detail);
        assert!(err.detail.contains("missing"), "{}", err.detail);
        assert!(!d.committed());
    }

    // ---- S8j tests (xxh128 wire layout) ----------------------------------

    #[test]
    fn xxh128_wire_produces_16_bytes_split_lo_le_hi_le() {
        // Layout invariant pin: `compute_xxh128_wire` must produce exactly
        // 16 bytes whose first half is the lower 64 bits of the hash in
        // little-endian, and whose second half is the upper 64 bits also
        // in little-endian. This mirrors rsync 3.2.7 `checksum.c`:
        //   SIVAL64(buf, 0, lo);
        //   SIVAL64(buf, 8, hi);
        //: `SIVAL64` is the LE 64-bit writer. A future rsync version
        // that switched byte order would surface here before reaching
        // lane 3.
        let payload = b"aeroftp strada-c s8j xxh128 pin";
        let wire = compute_xxh128_wire(payload);
        assert_eq!(wire.len(), 16, "xxh128 wire must be exactly 16 bytes");

        let hash = xxh3_128(payload);
        let lo = hash as u64;
        let hi = (hash >> 64) as u64;
        assert_eq!(
            &wire[0..8],
            &lo.to_le_bytes(),
            "first 8 bytes must be lower u64 little-endian (SIVAL64(buf,0,lo))"
        );
        assert_eq!(
            &wire[8..16],
            &hi.to_le_bytes(),
            "next 8 bytes must be upper u64 little-endian (SIVAL64(buf,8,hi))"
        );
    }

    #[test]
    fn xxh128_wire_is_deterministic_across_calls() {
        // Purity pin: the same payload MUST produce the same 16 bytes
        // every time. Guards against an accidental seed drift if xxhash
        // library grows a "with_seed" helper default.
        let payload = b"determinism check";
        let a = compute_xxh128_wire(payload);
        let b = compute_xxh128_wire(payload);
        assert_eq!(a, b);
    }

    #[test]
    fn xxh128_wire_differs_for_single_bit_flip() {
        // Avalanche sanity: flipping one bit of the payload must change
        // the wire output. Guards against a silent all-zero implementation.
        let a = compute_xxh128_wire(b"payload-A");
        let b = compute_xxh128_wire(b"payload-B");
        assert_ne!(a, b);
    }

    // ---- S8j tests (upload summary emit byte-level) ----------------------

    #[tokio::test]
    async fn emit_summary_phase_byte_level_layout() {
        // Byte-level pin: emitted payload is exactly
        //   [0x00] ++ encode_summary_frame(SummaryFrame{...}, protocol)
        // wrapped in a single MSG_DATA mux frame. This guards the
        // sender-side finish semantics against accidental reordering or
        // split framing in a future refactor.
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &[0x00])); // trailing
        let transport = mock_transport_with_raw_inbound(inbound);
        let last_raw_outbound = transport.last_raw_outbound.clone();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        drive_aerorsync_upload_to_stub(&mut d, &mut sink).await;
        d.finish_session(&mut sink).await.unwrap();

        let emitted = d
            .received_summary()
            .cloned()
            .expect("summary cached on emit");
        let expected_payload = {
            let mut v = Vec::with_capacity(1 + 9 * 5);
            v.push(0x00);
            v.extend_from_slice(&encode_summary_frame(&emitted, 31));
            v
        };
        let expected_mux_frame = mux_frame(MuxTag::Data, &expected_payload);
        let guard = last_raw_outbound.lock().unwrap();
        let arc = guard.as_ref().unwrap();
        let outbound = arc.lock().unwrap().clone();
        assert!(
            outbound
                .windows(expected_mux_frame.len())
                .any(|w| w == expected_mux_frame.as_slice()),
            "outbound must contain the exact MSG_DATA frame for NDX_DONE + summary"
        );
    }

    // ---- S8j tests (NDX_DONE drain download direction) -------------------

    #[tokio::test]
    async fn download_drain_absorbs_three_leading_ndx_done_in_one_frame() {
        // A single MSG_DATA carries `[0x00, 0x00, 0x00, summary_bytes…]`.
        // The drain must strip exactly 3 leading zeros and leave the
        // summary bytes as seed for `receive_summary_phase`.
        let wire_ops = vec![DeltaOp::CopyRun {
            start_token_index: 0,
            run_length: 1,
        }];
        let delta_bytes = encode_delta_stream(&DeltaStreamReport {
            ops: wire_ops,
            file_checksum: FileChecksumKind::Md5.digest(b"BLK0"),
        });
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let summary_bytes = build_summary_frame_bytes(31);

        // Combine 3 NDX_DONE + summary into a single MSG_DATA frame.
        let mut combined = Vec::with_capacity(3 + summary_bytes.len());
        combined.extend_from_slice(&[0x00, 0x00, 0x00]);
        combined.extend_from_slice(&summary_bytes);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(1, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &combined));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter =
            MockSigAdapter::with_fixed_signatures(4, vec![make_engine_sig(0, 0xA0, 0x01, 4)]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let _ = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/x"),
                b"BLK0",
                &adapter,
                &mut sink,
            )
            .await;
        d.finish_session(&mut sink).await.unwrap();
        assert_eq!(d.phase(), AerorsyncSessionPhase::Complete);
        assert!(d.received_summary().is_some());
        assert_eq!(d.session_role(), Some(SessionRole::Receiver));
    }

    #[tokio::test]
    async fn download_drain_rejects_non_zero_in_marker_slot() {
        // If the 3-byte window where rsync MUST emit NDX_DONEs carries
        // anything other than zero, the drain surfaces InvalidFrame
        // instead of silently accepting a drifted summary offset.
        let wire_ops = vec![DeltaOp::CopyRun {
            start_token_index: 0,
            run_length: 1,
        }];
        let delta_bytes = encode_delta_stream(&DeltaStreamReport {
            ops: wire_ops,
            file_checksum: FileChecksumKind::Md5.digest(b"BLK0"),
        });
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);

        // First byte is NDX_DONE (drain enters the strict path), second
        // byte is garbage: the drain must refuse.
        let poisoned = vec![0x00, 0xAB, 0xCD, 0xEF, 0xFE];
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(1, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &poisoned));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter =
            MockSigAdapter::with_fixed_signatures(4, vec![make_engine_sig(0, 0xA0, 0x01, 4)]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let _ = d
            .drive_download(
                RemoteCommandSpec::capture_download("/remote/x"),
                b"BLK0",
                &adapter,
                &mut sink,
            )
            .await;
        let err = d
            .finish_session(&mut sink)
            .await
            .expect_err("drain must reject non-zero in marker slot");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(err.detail.contains("NDX_DONE"), "detail: {}", err.detail);
    }

    // ---- A4 tests (drive_*_through_delta entry points) -------------------

    #[tokio::test]
    async fn drive_upload_through_delta_returns_ok_on_happy_path() {
        // A4 invariant: the new upload entry point elides the
        // `UnsupportedVersion` stub sentinel that `drive_upload` emits on
        // happy path. The inner drive loop reaches post-delta and the
        // caller gets `Ok(())` so it can call `finish_session` explicitly.
        //
        // Inbound: server preamble + signature phase payload (sum_head +
        // 1 sum_block): same shape as
        // `driver_upload_writes_preamble_then_filelist_then_terminator`.
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0xAAAAAAAA, 0x11, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let res = d
            .drive_upload_through_delta(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await;
        assert!(res.is_ok(), "through_delta must return Ok, got {:?}", res);
        // Phase must NOT be Stub (that's the legacy sentinel indicator).
        assert_ne!(
            d.phase(),
            AerorsyncSessionPhase::Stub,
            "through_delta must not set Stub phase"
        );
        // Delta phase crosses the PreCommit→PostCommit boundary.
        assert!(d.committed());
    }

    #[tokio::test]
    async fn drive_download_through_delta_returns_ok_on_happy_path() {
        let wire_ops = vec![DeltaOp::CopyRun {
            start_token_index: 0,
            run_length: 1,
        }];
        let delta_bytes = encode_delta_stream(&DeltaStreamReport {
            ops: wire_ops,
            file_checksum: FileChecksumKind::Md5.digest(b"BLK0"),
        });
        let opts = FileListDecodeOptions {
            protocol: 31,
            xfer_flags_as_varint: true,
            // B.2: align with `build_flist_options()` so test-side
            // pre-encoded payloads round-trip through the driver decoder.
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry_sized("target.bin", b"BLK0".len()),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        // The sender announces the file (ndx + iflags + sum_head) before
        // its tokens; without it the stream is not a transfer at all.
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(1, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &delta_bytes));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter =
            MockSigAdapter::with_fixed_signatures(4, vec![make_engine_sig(0, 0xA0, 0x01, 4)]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let res = d
            .drive_download_through_delta(
                RemoteCommandSpec::capture_download("/remote/x"),
                b"BLK0",
                &adapter,
                &mut sink,
            )
            .await;
        assert!(
            res.is_ok(),
            "through_delta download must return Ok, got {:?}",
            res
        );
        assert!(d.reconstructed().is_some());
        // Download path leaves committed=false; A4 flips it at temp-file open.
        assert!(!d.committed());
    }

    #[tokio::test]
    async fn drive_upload_through_delta_propagates_real_error() {
        // Pin that the new entry point does NOT mask genuine drive errors
        // behind an `Ok(())`: when the remote closes mid-phase, the returned
        // error must be the real `TransportFailure` (not the legacy stub
        // sentinel, and not `Ok(())`), and `phase = Failed` must be set.
        let inbound = canonical_server_preamble_bytes(); // no sig phase → EOF mid-flight
        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload_through_delta(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .expect_err("expected real TransportFailure, not Ok");
        assert_eq!(err.kind, AerorsyncErrorKind::TransportFailure);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    // ---- P3-T01 W1.2 streaming-send parity pins -------------------------
    //
    // These tests are the byte-identical wire pin for
    // `send_delta_phase_streaming` against `send_delta_phase_single_file`.
    // If they fail, the streaming path has diverged from the bulk path
    // on the wire: root-cause is one of:
    //   1. the producer (W1.1) emits different ops than `compute_delta`
    //      (covered by `producer_streaming_matches_bulk_*` in
    //      `engine_adapter.rs`),
    //   2. the streaming xxh3 trailer no longer matches `xxh3_128`
    //      bulk (covered by `streaming_xxh3_matches_bulk_xxh3` below),
    //   3. the post-plan emission code (zstd compression, wire op
    //      construction, NDX/iflags/sum_head echo, payload framing) was
    //      changed in only one of the two functions: they MUST stay
    //      bit-for-bit symmetric until W1.3 lifts the upload cap.
    //
    // The tests avoid relying on `MockSigAdapter`: the bulk path now
    // calls `compute_delta` against `RealEngineAdapter`'s real rolling
    // checksum engine (see `_adapter` parameter in the streaming path,
    // currently unused: both paths derive the plan from
    // `received_signatures` + the source bytes via the producer / bulk
    // computation, no mock substitution).

    fn build_streaming_parity_inbound(head: SumHead, blocks: Vec<SumBlock>) -> Vec<u8> {
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        inbound
    }

    /// xxh3 streaming digest must equal xxh3 bulk digest for any
    /// chunking strategy. If this regresses, the streaming send's
    /// `file_checksum` trailer will silently diverge and rsync will
    /// reject the upload with "WHOLE FILE IS WRONG" (exit 22).
    #[test]
    fn streaming_xxh3_matches_bulk_xxh3() {
        let payload: Vec<u8> = (0..50_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        let bulk = xxh3_128(&payload);

        for chunk_size in [1usize, 7, 1024, 4096, 16384, 50_000] {
            let mut hasher = Xxh3Default::new();
            for chunk in payload.chunks(chunk_size) {
                hasher.update(chunk);
            }
            assert_eq!(
                hasher.digest128(),
                bulk,
                "xxh3 streaming digest must equal bulk digest for chunk_size={chunk_size}"
            );
        }

        // Empty payload edge case.
        let bulk_empty = xxh3_128(b"");
        let mut hasher_empty = Xxh3Default::new();
        hasher_empty.update(b"");
        assert_eq!(hasher_empty.digest128(), bulk_empty);
    }

    /// Wire-byte parity pin: bulk and streaming send paths must produce
    /// the exact same outbound byte sequence on the raw transport. If
    /// the assertion fails, prefix of the diff is the first byte where
    /// the two paths diverged: start hunting there.
    ///
    /// Both paths use [`CurrentDeltaSyncBridge`] so the bulk plan and
    /// the streaming plan come from the SAME algorithm
    /// (`delta_engine::compute_delta` vs. `RollingDeltaPlanProducer`,
    /// already cross-pinned bit-for-bit by `producer_streaming_matches_bulk_*`
    /// in `engine_adapter.rs`).
    async fn assert_send_parity(source: &[u8], head: SumHead, blocks: Vec<SumBlock>) {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;

        // Bulk path
        let bulk_inbound = build_streaming_parity_inbound(head, blocks.clone());
        let bulk_transport = mock_transport_with_raw_inbound(bulk_inbound);
        let bulk_last = bulk_transport.last_raw_outbound.clone();
        let mut bulk_d = make_driver(bulk_transport);
        let mut bulk_sink = CollectingSink::default();
        let bulk_adapter = CurrentDeltaSyncBridge::new();
        bulk_d
            .drive_upload_through_delta(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                source,
                &bulk_adapter,
                &mut bulk_sink,
            )
            .await
            .expect("bulk path must complete");
        let bulk_bytes = {
            let g = bulk_last.lock().unwrap();
            let arc = g.as_ref().expect("bulk: raw stream must have been opened");
            let bytes = arc.lock().unwrap().clone();
            bytes
        };

        // Streaming path
        let stream_inbound = build_streaming_parity_inbound(head, blocks);
        let stream_transport = mock_transport_with_raw_inbound(stream_inbound);
        let stream_last = stream_transport.last_raw_outbound.clone();
        let mut stream_d = make_driver(stream_transport);
        let mut stream_sink = CollectingSink::default();
        let stream_adapter = CurrentDeltaSyncBridge::new();
        let cursor = std::io::Cursor::new(source.to_vec());
        stream_d
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                cursor,
                source.len() as u64,
                &stream_adapter,
                &mut stream_sink,
            )
            .await
            .expect("streaming path must complete");
        let stream_bytes = {
            let g = stream_last.lock().unwrap();
            let arc = g
                .as_ref()
                .expect("streaming: raw stream must have been opened");
            let bytes = arc.lock().unwrap().clone();
            bytes
        };

        assert_eq!(
            bulk_bytes.len(),
            stream_bytes.len(),
            "outbound length mismatch: bulk={} streaming={}",
            bulk_bytes.len(),
            stream_bytes.len()
        );
        if bulk_bytes != stream_bytes {
            let first_diff = bulk_bytes
                .iter()
                .zip(stream_bytes.iter())
                .position(|(a, b)| a != b)
                .unwrap_or(bulk_bytes.len());
            panic!(
                "outbound divergence at byte {first_diff}: bulk={:#04x} streaming={:#04x}",
                bulk_bytes.get(first_diff).copied().unwrap_or(0),
                stream_bytes.get(first_diff).copied().unwrap_or(0)
            );
        }
    }

    /// Empty source against a `block_size == 0` server head: the
    /// realistic shape: the receiver's local target is missing or
    /// zero-byte, so its sum_head emits `block_length = 0`. Both bulk
    /// and streaming paths then go through their respective
    /// "whole-file no-baseline" short-circuits and produce zero
    /// `EngineDeltaOp` (no literal token on the wire) plus the xxh3
    /// trailer of an empty buffer.
    #[tokio::test]
    async fn streaming_send_matches_bulk_send_empty_source_block_size_zero() {
        let head = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        assert_send_parity(&[], head, Vec::new()).await;
    }

    /// Whole-file path with non-empty source: the receiver advertises
    /// `block_length = 0` (no baseline) so both paths emit the entire
    /// source as a single literal. Pin that the streaming path drains
    /// the reader correctly through the whole-file short-circuit
    /// without calling the producer.
    #[tokio::test]
    async fn streaming_send_matches_bulk_send_whole_file_no_baseline() {
        let head = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        let source: Vec<u8> = (0..3000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        assert_send_parity(&source, head, Vec::new()).await;
    }

    /// Source smaller than block_size: producer emits a single literal
    /// with the full source (no rolling window can be initialised).
    #[tokio::test]
    async fn streaming_send_matches_bulk_send_smaller_than_block() {
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0xAAAAAAAA, 0x11, 2)];
        let source: Vec<u8> = (0..500u32).map(|i| (i & 0xFF) as u8).collect();
        assert_send_parity(&source, head, blocks).await;
    }

    /// Source larger than block_size with no signature matches: producer
    /// streams a long literal interleaved with rolling-window walk; this
    /// exercises the chunk-boundary drain logic against `compute_delta`.
    #[tokio::test]
    async fn streaming_send_matches_bulk_send_disjoint_source() {
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0xAAAAAAAA, 0x11, 2)];
        // 5 KB pseudo-random source: rolling sums won't hit 0xAAAAAAAA.
        let source: Vec<u8> = (0..5000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        assert_send_parity(&source, head, blocks).await;
    }

    /// Source whose first block matches the synthetic signature block:
    /// producer emits a CopyBlock followed by a trailing literal. Pin
    /// that the wire CopyRun token matches the bulk path bit-for-bit.
    #[tokio::test]
    async fn streaming_send_matches_bulk_send_with_one_copyblock() {
        // Build a destination block whose rolling+strong signature is
        // computable, then place that block at the start of the source
        // followed by disjoint tail bytes. The signature phase advertises
        // exactly that block to the sender.
        use crate::aerorsync::delta_engine::compute_signatures;
        const BLOCK_LEN: usize = 1024;
        let block_bytes: Vec<u8> = (0..BLOCK_LEN as u32)
            .map(|i| (i.wrapping_mul(0x9E37_79B1) >> 24) as u8)
            .collect();

        let dest_signatures = compute_signatures(&block_bytes, BLOCK_LEN);
        assert_eq!(dest_signatures.signatures.len(), 1);
        let sig0 = &dest_signatures.signatures[0];

        // Build the wire SumBlock the server would have sent. The
        // `checksum_length` is the s2length the receiver advertised;
        // we use 16 here so the strong half match logic exercises the
        // full xxh-style strong field rather than a trivial 2-byte
        // truncation.
        let head = SumHead {
            count: 1,
            block_length: BLOCK_LEN as i32,
            checksum_length: 16,
            remainder_length: 0,
        };
        let block = SumBlock {
            rolling: sig0.rolling,
            strong: sig0.strong[..16].to_vec(),
        };
        let blocks = vec![block];

        // Source = block_bytes (matches) + 700 bytes of disjoint tail.
        let mut source = block_bytes.clone();
        source.extend((0..700u32).map(|i| (i.wrapping_mul(0xDEADBEEF) >> 24) as u8));

        assert_send_parity(&source, head, blocks).await;
    }

    /// The bulk sender takes its counts from the plan: a plan that matches
    /// a shorter last block must count that block at its own length, as
    /// rsync's sender does, not at `block_size`.
    #[tokio::test]
    async fn driver_upload_delta_counts_a_partial_last_block_at_its_length() {
        // Destination "BLK1" + "B2" (block 4, last block 2); the source
        // puts three fresh bytes in front of it.
        let head = SumHead {
            count: 2,
            block_length: 4,
            checksum_length: 2,
            remainder_length: 2,
        };
        let blocks = vec![make_sig_block(0xA0, 0x01, 2), make_sig_block(0xA1, 0x02, 2)];
        let source = b"NEWBLK1B2";
        let adapter = MockSigAdapter::with_fixed_signatures(4, Vec::new()).with_upload_plan(vec![
            EngineDeltaOp::Literal(b"NEW".to_vec()),
            EngineDeltaOp::CopyBlock(0),
            EngineDeltaOp::CopyBlock(1),
        ]);
        let transport =
            mock_transport_with_raw_inbound(build_streaming_parity_inbound(head, blocks));
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        d.drive_upload_through_delta(
            RemoteCommandSpec::capture_upload("/remote/target.bin"),
            sample_file_list_entry("target.bin"),
            source,
            &adapter,
            &mut sink,
        )
        .await
        .expect("bulk upload must complete");

        let stats = d.session_stats();
        assert_eq!(stats.copy_blocks, 2);
        assert_eq!(stats.literal_bytes, 3);
        assert_eq!(
            stats.matched_bytes,
            4 + 2,
            "the matched last block counts at its own length, not at block_size"
        );
        assert_eq!(
            stats.matched_bytes + stats.literal_bytes,
            source.len() as u64
        );
    }

    /// The streaming sender plans with the rolling producer, which only
    /// confirms full `block_size` windows: an unchanged shorter last block
    /// goes out as a literal. The counts must say exactly that, and still
    /// add up to the source.
    #[tokio::test]
    async fn driver_upload_streaming_counts_an_unmatched_short_last_block_as_literal() {
        use crate::aerorsync::delta_engine::compute_signatures;
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        const BLOCK_LEN: usize = 1024;
        const LAST_LEN: usize = 512;
        const PREFIX_LEN: usize = 300;

        let destination: Vec<u8> = (0..(BLOCK_LEN + LAST_LEN) as u32)
            .map(|i| (i.wrapping_mul(0x9E37_79B1) >> 24) as u8)
            .collect();
        let table = compute_signatures(&destination, BLOCK_LEN);
        assert_eq!(table.signatures.len(), 2);
        let head = SumHead {
            count: 2,
            block_length: BLOCK_LEN as i32,
            checksum_length: 16,
            remainder_length: LAST_LEN as i32,
        };
        // Strong sums as the receiver of `canonical_server_preamble_bytes`
        // sends them: md5 with the session seed, legacy seed order (compat
        // 0x87 has no CF_CHKSUM_SEED_FIX). With any other digest no rolling
        // hit confirms and the whole source is one literal.
        let strong = BlockStrongAlgo::Md5 {
            seed: 0xDEAD_BEEF,
            proper_seed_order: false,
        };
        let blocks = table
            .signatures
            .iter()
            .zip(destination.chunks(BLOCK_LEN))
            .map(|(sig, block)| SumBlock {
                rolling: sig.rolling,
                strong: strong.digest(block)[..16].to_vec(),
            })
            .collect();
        let mut source: Vec<u8> = (0..PREFIX_LEN as u32)
            .map(|i| (i.wrapping_mul(0xDEAD_BEEF) >> 24) as u8)
            .collect();
        source.extend_from_slice(&destination);

        let transport =
            mock_transport_with_raw_inbound(build_streaming_parity_inbound(head, blocks));
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        d.drive_upload_through_delta_streaming(
            RemoteCommandSpec::capture_upload("/remote/target.bin"),
            sample_file_list_entry("target.bin"),
            std::io::Cursor::new(source.clone()),
            source.len() as u64,
            &CurrentDeltaSyncBridge::new(),
            &mut sink,
        )
        .await
        .expect("streaming upload must complete");

        let stats = d.session_stats();
        assert_eq!(stats.copy_blocks, 1, "only the full block is matched");
        assert_eq!(stats.literal_bytes, (PREFIX_LEN + LAST_LEN) as u64);
        assert_eq!(stats.matched_bytes, BLOCK_LEN as u64);
        assert_eq!(
            stats.matched_bytes + stats.literal_bytes,
            source.len() as u64
        );
    }

    /// Source long enough to span multiple reads: incremental emission may
    /// introduce protocol-equivalent literal/codec/mux boundaries, so the
    /// invariant is what the receiver rebuilds + the whole-file trailer, not
    /// byte identity with the intentionally bulk legacy path. Literals that
    /// follow each other and literals after a copied block must both decode.
    #[tokio::test]
    async fn streaming_send_multi_chunk_round_trips_protocol_equivalent() {
        for codec in ["zstd", "zlibx"] {
            for streaming in [true, false] {
                multi_chunk_send_round_trips(codec, streaming).await;
            }
        }
    }

    async fn multi_chunk_send_round_trips(codec: &str, streaming: bool) {
        use crate::aerorsync::delta_engine::compute_signatures;
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;

        let label = format!("{codec}, streaming {streaming}");
        // 5 MiB of pseudo-random bytes, more than one read, with the block the
        // receiver has in the last MiB.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let source: Vec<u8> = (0..5 * 1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();
        let at = 4 * 1024 * 1024 + 300_000;
        let block = &source[at..at + 1024];
        let md5 = BlockStrongAlgo::Md5 {
            seed: 0xDEAD_BEEF,
            proper_seed_order: false,
        };
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 16,
            remainder_length: 0,
        };
        let blocks = vec![SumBlock {
            rolling: compute_signatures(block, 1024).signatures[0].rolling,
            strong: wire_block_strong_for(md5, 0, block),
        }];

        let mut inbound = encode_server_preamble(&ServerPreamble {
            protocol_version: 31,
            compat_flags: 0x87,
            checksum_algos: "md5".to_string(),
            compression_algos: codec.to_string(),
            checksum_seed: 0xDEAD_BEEF,
            consumed: 0,
        });
        let signatures = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &signatures));
        let transport = mock_transport_with_raw_inbound(inbound);
        let last = transport.last_raw_outbound.clone();
        let mut driver = make_driver(transport).with_preamble_profile(PreambleProfile::default());
        let mut sink = CollectingSink::default();
        let spec = RemoteCommandSpec::capture_upload("/remote/target.bin");
        let entry = sample_file_list_entry("target.bin");
        let bridge = CurrentDeltaSyncBridge::new();
        if streaming {
            let reader = std::io::Cursor::new(source.clone());
            let len = source.len() as u64;
            driver
                .drive_upload_through_delta_streaming(spec, entry, reader, len, &bridge, &mut sink)
                .await
        } else {
            driver
                .drive_upload_through_delta(spec, entry, &source, &bridge, &mut sink)
                .await
        }
        .expect(&label);

        let outbound = {
            let guard = last.lock().unwrap();
            let bytes = guard
                .as_ref()
                .expect("raw stream opened")
                .lock()
                .unwrap()
                .clone();
            bytes
        };
        let (_, report) =
            decode_upload_entry_and_delta_report(&outbound, 16, DeltaStreamGrammar::Compressed);
        assert_eq!(report.file_checksum, FileChecksumKind::Md5.digest(&source));
        // As rsync reads it: one decoder, told where a run of literals ends.
        let mut decoder = DeltaReceiveDecoder::new(driver.literal_compression());
        let mut ops = Vec::new();
        for op in report.ops {
            decoder.push(op).expect(&label);
            ops.extend(drain_receive_decoder(&mut decoder));
        }
        decoder.finish();
        ops.extend(drain_receive_decoder(&mut decoder));
        let mut copies = 0;
        let mut rebuilt = Vec::with_capacity(source.len());
        for op in ops {
            match op {
                EngineDeltaOp::Literal(bytes) => rebuilt.extend(bytes),
                EngineDeltaOp::CopyBlock(_) => {
                    copies += 1;
                    rebuilt.extend_from_slice(block);
                }
            }
        }
        assert_eq!(copies, 1, "{label}");
        assert!(rebuilt == source, "{label}: {} bytes", rebuilt.len());
    }

    /// A slow uplink takes seconds per source slab, so the GUI sink must hear
    /// about progress while a slab is on the wire, not only once it is all
    /// sent: one call per slab froze the toast and its speed for ~10 s per
    /// 2 MiB at 200 KB/s. The split frames must still reconstruct the source.
    #[tokio::test]
    async fn streaming_send_reports_progress_inside_each_slab() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use std::sync::{Arc, Mutex};

        let head = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        // Incompressible (xorshift), so each slab's payload is as large as
        // the slab: compressible bytes leave a small payload whose write
        // costs nothing to wait for.
        let len = STREAMING_READ_CHUNK_BYTES + 1024 * 1024;
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let source: Vec<u8> = (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();

        let calls: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_for_sink = calls.clone();
        let progress: crate::aerorsync::progress::ProgressSink =
            Box::new(move |transferred, total| {
                calls_for_sink.lock().unwrap().push((transferred, total));
            });
        let inbound = build_streaming_parity_inbound(head, Vec::new());
        let transport = mock_transport_with_raw_inbound(inbound);
        let last = transport.last_raw_outbound.clone();
        let mut driver = make_driver(transport).with_progress_sink(Some(progress));
        let mut sink = CollectingSink::default();
        driver
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                std::io::Cursor::new(source.clone()),
                source.len() as u64,
                &CurrentDeltaSyncBridge::new(),
                &mut sink,
            )
            .await
            .expect("streaming upload with a progress sink");

        let calls = calls.lock().unwrap().clone();
        let slab = STREAMING_READ_CHUNK_BYTES as u64;
        assert!(
            calls.iter().any(|&(sent, _)| sent > 0 && sent < slab),
            "the first slab must report before it is all on the wire: {calls:?}"
        );
        assert!(
            calls.windows(2).all(|w| w[0].0 < w[1].0),
            "reports must only move forward, once each: {calls:?}"
        );
        assert_eq!(calls.last().map(|c| c.0), Some(len as u64), "{calls:?}");
        assert!(
            calls.iter().all(|&(_, total)| total == len as u64),
            "{calls:?}"
        );

        let outbound = {
            let guard = last.lock().unwrap();
            let bytes = guard
                .as_ref()
                .expect("raw stream opened")
                .lock()
                .unwrap()
                .clone();
            bytes
        };
        let (_, report) =
            decode_upload_entry_and_delta_report(&outbound, 16, DeltaStreamGrammar::Compressed);
        let compressed: Vec<&[u8]> = report
            .ops
            .iter()
            .filter_map(|op| match op {
                DeltaOp::Literal { compressed_payload } => Some(compressed_payload.as_slice()),
                DeltaOp::CopyRun { .. } => None,
            })
            .collect();
        let reconstructed =
            crate::aerorsync::real_wire::decompress_zstd_literal_stream(&compressed)
                .expect("split frames still decode");
        assert_eq!(reconstructed, source);
        assert_eq!(report.file_checksum, FileChecksumKind::Md5.digest(&source));
    }

    /// #658 regression: the second delta-source read is permitted only after
    /// the first slab has appeared on the raw transport. This fails on the
    /// v4.1.8 implementation before any RSS measurement is needed: that code
    /// consumes every slab into file-sized op/compression/wire vectors first.
    #[tokio::test]
    async fn streaming_send_writes_each_slab_before_reading_the_next() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let head = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        let inbound = build_streaming_parity_inbound(head, Vec::new());
        let transport = mock_transport_with_raw_inbound(inbound);
        let outbound = transport.last_raw_outbound.clone();
        let observed = std::sync::Arc::new(AtomicBool::new(false));
        let source_len = (STREAMING_READ_CHUNK_BYTES * 2 + 8192) as u64;
        let reader = IncrementalWriteProbeReader {
            len: source_len,
            pos: 0,
            pass: 0,
            delta_outbound_baseline: None,
            outbound,
            observed_incremental_write: observed.clone(),
        };
        let mut entry = sample_file_list_entry("target.bin");
        entry.size = source_len as i64;
        let mut driver = make_driver(transport);
        driver
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                entry,
                reader,
                source_len,
                &CurrentDeltaSyncBridge::new(),
                &mut CollectingSink::default(),
            )
            .await
            .expect("the next source slab must follow an incremental wire write");
        assert!(
            observed.load(Ordering::SeqCst),
            "probe must observe the first delta frame before the second slab read"
        );
    }

    /// Large-file startup pin: product dispatch uses `-I`, so the source is
    /// first touched by the delta pass and is never rewound. The capture
    /// profile deliberately retains the historical `-c` two-pass contract.
    #[tokio::test]
    async fn product_streaming_upload_reads_the_source_exactly_once() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use std::sync::atomic::{AtomicBool, Ordering};

        let head = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        let inbound = build_streaming_parity_inbound(head, Vec::new());
        let transport = mock_transport_with_raw_inbound(inbound);
        let seek_attempted = std::sync::Arc::new(AtomicBool::new(false));
        let source = incompressible_payload(0x6580_1EAD, 64 * 1024 + 17);
        let source_len = source.len() as u64;
        let reader = NoSeekReader {
            inner: std::io::Cursor::new(source),
            seek_attempted: seek_attempted.clone(),
        };
        let mut entry = sample_file_list_entry("target.bin");
        entry.size = source_len as i64;
        let mut driver = make_driver(transport);

        driver
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::upload("/remote/target.bin"),
                entry,
                reader,
                source_len,
                &CurrentDeltaSyncBridge::new(),
                &mut CollectingSink::default(),
            )
            .await
            .expect("product upload must not seek before streaming the source");

        assert!(!seek_attempted.load(Ordering::SeqCst));
        assert!(
            driver.file_list()[0].checksum.is_empty(),
            "a no-`-c` file list must not carry a checksum field"
        );
    }

    /// P3-T01 W1.3: `block_size == 0` chunked-literal pin.
    ///
    /// When the receiver advertises `block_length == 0` (no baseline)
    /// **and** the source exceeds `STREAMING_READ_CHUNK_BYTES`, the
    /// streaming path must emit multiple engine literals through the
    /// session-wide zstd `CCtx` instead of accumulating a single
    /// `Vec<u8>` of `source_len` bytes (the W1.2 shape, OOM-prone on
    /// multi-GiB no-baseline uploads).
    ///
    /// The observable: the wire bytes diverge from the bulk path's
    /// because the bulk path emits one big literal (one zstd frame),
    /// while the streaming path emits N literals (N zstd frames). The
    /// receiver's session-wide `ZSTD_DCtx` concatenates both shapes to
    /// the same plaintext per stock rsync's `send_zstd_token`
    /// semantics, so the divergence is *protocol-equivalent*.
    ///
    /// Companion to `streaming_send_matches_bulk_send_whole_file_no_baseline`
    /// (which pins identity for sources `<= STREAMING_READ_CHUNK_BYTES`).
    /// Together these two tests pin the split-point at
    /// `STREAMING_READ_CHUNK_BYTES`.
    #[tokio::test]
    async fn streaming_send_block_size_zero_chunks_large_source() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;

        let head = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        // 5 MiB pseudo-random source. With `STREAMING_READ_CHUNK_BYTES =
        // 4 MiB`, the streaming path emits 2 engine literals (4 MiB +
        // 1 MiB) while the bulk path emits 1 (5 MiB).
        let len = 5 * 1024 * 1024usize;
        let source: Vec<u8> = (0..len as u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();

        // Bulk path
        let bulk_inbound = build_streaming_parity_inbound(head, Vec::new());
        let bulk_transport = mock_transport_with_raw_inbound(bulk_inbound);
        let bulk_last = bulk_transport.last_raw_outbound.clone();
        let mut bulk_d = make_driver(bulk_transport);
        let mut bulk_sink = CollectingSink::default();
        let bulk_adapter = CurrentDeltaSyncBridge::new();
        bulk_d
            .drive_upload_through_delta(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                &source,
                &bulk_adapter,
                &mut bulk_sink,
            )
            .await
            .expect("bulk path must complete");
        let bulk_wire_op_count = bulk_d.emitted_delta_ops.len();
        let bulk_bytes = {
            let g = bulk_last.lock().unwrap();
            let arc = g.as_ref().expect("bulk: raw stream must have been opened");
            let bytes = arc.lock().unwrap().clone();
            bytes
        };

        // Streaming path
        let stream_inbound = build_streaming_parity_inbound(head, Vec::new());
        let stream_transport = mock_transport_with_raw_inbound(stream_inbound);
        let stream_last = stream_transport.last_raw_outbound.clone();
        let mut stream_d = make_driver(stream_transport);
        let mut stream_sink = CollectingSink::default();
        let stream_adapter = CurrentDeltaSyncBridge::new();
        let cursor = std::io::Cursor::new(source.clone());
        stream_d
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                cursor,
                source.len() as u64,
                &stream_adapter,
                &mut stream_sink,
            )
            .await
            .expect("streaming path must complete");
        let stream_wire_op_count = stream_d.emitted_delta_ops.len();
        let stream_bytes = {
            let g = stream_last.lock().unwrap();
            let arc = g
                .as_ref()
                .expect("streaming: raw stream must have been opened");
            let bytes = arc.lock().unwrap().clone();
            bytes
        };

        // Pin 1: both paths must complete and emit at least one wire
        // literal each (proves we did not regress to "zero ops" on the
        // whole-file branch).
        assert!(
            bulk_wire_op_count > 0,
            "bulk path emitted zero wire ops on a 5 MiB source"
        );
        assert!(
            stream_wire_op_count > 0,
            "streaming path emitted zero wire ops on a 5 MiB source"
        );

        // Pin 2: wire bytes MUST differ. Bulk emits one zstd frame for
        // the full literal; streaming emits two zstd frames (one per
        // 4 MiB slab). The session-wide `CCtx` flush boundary between
        // them is byte-observable in the compressed output.
        assert_ne!(
            bulk_bytes, stream_bytes,
            "block_size==0 with source > STREAMING_READ_CHUNK_BYTES MUST chunk the literal: bulk and streaming wire bytes must differ"
        );

        // Pin 3: byte-count delta is small (at most a few KiB of zstd
        // frame overhead per extra slab). 10% headroom is generous; if
        // the divergence ever blows past this, something is wrong with
        // either the chunk size or the zstd CCtx reuse.
        let len_diff =
            (bulk_bytes.len() as i64 - stream_bytes.len() as i64).unsigned_abs() as usize;
        assert!(
            len_diff < bulk_bytes.len() / 10,
            "zstd-frame overhead ballooned: bulk={} streaming={} diff={} (>10% of bulk)",
            bulk_bytes.len(),
            stream_bytes.len(),
            len_diff
        );
    }

    /// Sanity: a declared `source_len` mismatch aborts with InvalidFrame and
    /// never emits END_FLAG/checksum, so the receiver cannot commit a partial
    /// file. Incremental slabs may already be on the wire by design.
    #[tokio::test]
    async fn streaming_send_rejects_source_len_mismatch() {
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0xAAAAAAAA, 0x11, 2)];
        let inbound = build_streaming_parity_inbound(head, blocks);
        let transport = mock_transport_with_raw_inbound(inbound);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let source = vec![0u8; 100];
        let cursor = std::io::Cursor::new(source.clone());
        let err = d
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::capture_upload("/remote/target.bin"),
                sample_file_list_entry("target.bin"),
                cursor,
                // Lie about the length: declared 200, actual 100.
                200u64,
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await
            .expect_err("must abort on length mismatch");
        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Failed);
    }

    /// A source that grows after its declared end must fail on the first
    /// overlong read. Waiting for EOF can become an unbounded wait when an
    /// active log or recording is still being appended to.
    #[tokio::test]
    async fn streaming_send_rejects_source_growth_before_reading_again() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let head = SumHead {
            count: 0,
            block_length: 0,
            checksum_length: 0,
            remainder_length: 0,
        };
        let inbound = build_streaming_parity_inbound(head, Vec::new());
        let transport = mock_transport_with_raw_inbound(inbound);
        let read_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let source_len = 128u64;
        let reader = GrowingSourceProbeReader {
            declared_chunk_len: source_len as usize,
            read_calls: read_calls.clone(),
        };
        let mut entry = sample_file_list_entry("target.bin");
        entry.size = source_len as i64;
        let mut driver = make_driver(transport);
        let err = driver
            .drive_upload_through_delta_streaming(
                RemoteCommandSpec::upload("/remote/target.bin"),
                entry,
                reader,
                source_len,
                &CurrentDeltaSyncBridge::new(),
                &mut CollectingSink::default(),
            )
            .await
            .expect_err("a growing source must fail at its first overlong read");

        assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(err
            .to_string()
            .contains("source exceeded declared source_len"));
        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            2,
            "the driver must not poll a still-growing source after detecting overflow"
        );
        assert_eq!(driver.phase(), AerorsyncSessionPhase::Failed);
    }

    #[tokio::test]
    async fn driver_upload_delta_literal_over_max_len_survives_via_s8j_chunking() {
        // Historical pre-S8j behaviour: a raw literal whose compressed
        // blob exceeded `MAX_DELTA_LITERAL_LEN` was rejected with
        // `InvalidFrame` and the detail string "multi-chunk splitting
        // deferred". S8j (2026-04-26) removed that bail: the driver
        // now splits the oversized blob into successive DEFLATED_DATA
        // tokens of ≤ 16 383 bytes each. Reaching the A2.3 stub
        // frontier is proof that the delta phase did not abort on the
        // size check; `driver_upload_delta_splits_large_compressed_literal_*`
        // covers the chunking shape itself.
        let mut big_raw = Vec::with_capacity(30_000);
        let mut state: u32 = 0x12345678;
        for _ in 0..30_000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            big_raw.push(state as u8);
        }
        let head = SumHead {
            count: 1,
            block_length: 1024,
            checksum_length: 2,
            remainder_length: 0,
        };
        let blocks = vec![make_sig_block(0x11, 0x22, 2)];
        let sig_payload = build_sig_phase_payload(1, 0x8002, &head, &blocks);
        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &sig_payload));
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::default()
            .with_upload_plan(vec![EngineDeltaOp::Literal(big_raw.clone())]);
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let err = d
            .drive_upload(
                RemoteCommandSpec::capture_upload("/remote/x"),
                sample_file_list_entry("target.bin"),
                &big_raw,
                &adapter,
                &mut sink,
            )
            .await
            .unwrap_err();
        // Post-S8j: delta phase succeeds, the stub frontier fires
        // UnsupportedVersion. Pre-S8j this was InvalidFrame from the
        // blob-size guard.
        assert_eq!(err.kind, AerorsyncErrorKind::UnsupportedVersion);
        assert_eq!(d.phase(), AerorsyncSessionPhase::Stub);
    }

    #[tokio::test]
    async fn driver_file_list_round_trip_matches_frozen_oracle_download() {
        // A2.1 frozen-oracle driver pin. Feed the server -> client byte
        // stream of the download capture to the driver and verify that:
        //   (a) the driver decodes at least one `FileListEntry` from the
        //       real rsync wire bytes (not from our own encoder);
        //   (b) `committed()` stays false during the file list phase.
        // Skip-graceful when the frozen oracle is not checked out.
        //
        // The download capture continues past the file list terminator
        // with ndx / sum_head / delta frames that A2.1 does not handle -
        // the driver will surface an `InvalidFrame` error from the
        // decoder when it tries to read past the terminator as another
        // file-list entry. We accept both terminations as long as at
        // least one entry has already been absorbed.
        let Some(frozen) = RealRsyncBaselineByteTranscript::try_load_frozen() else {
            eprintln!("frozen oracle missing: A2.1 driver pin skipped");
            return;
        };
        let transport = mock_transport_with_raw_inbound(frozen.download_server_to_client.clone());
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();
        let outcome = d
            .drive_download(
                RemoteCommandSpec::capture_download("/workspace/download/target.bin"),
                &[],
                &MockSigAdapter::default(),
                &mut sink,
            )
            .await;
        // Whatever the outcome, the driver MUST have consumed the preamble
        // and started the file list phase. Either the happy path reached
        // the post-terminator stub frontier, or the decoder bailed on a
        // downstream frame: both are acceptable for A2.1 so long as the
        // file list decode landed at least one entry.
        assert!(
            !d.file_list().is_empty(),
            "driver must decode at least one FileListEntry from the frozen download stream \
             (got outcome: {outcome:?})"
        );
        assert!(!d.committed(), "file list phase must stay PreCommit");
        // At minimum the preamble exchange must have populated the state.
        assert!(
            d.protocol_version() >= 30,
            "negotiated protocol must be rsync 30+"
        );
    }

    // ========================================================================
    // P3-T01 W2.4: drive_download_through_delta_streaming tests
    //
    // The 3 existing mock download tests
    // (`driver_download_delta_decodes_ops_and_reconstructs`,
    // `driver_download_delta_coalesces_consecutive_literal_chunks_into_one_engine_literal`,
    // `driver_download_delta_preserves_committed_false`) act as the
    // non-regression pin for the bulk path. Their continued passing is the
    // W2.4 acceptance gate "bulk path unchanged".
    //
    // The tests below exercise the new streaming entry point with the
    // same wire fixture shape (preamble + file list + delta_stream
    // mux frames), substituting `MemoryBaseline` for the destination
    // slice's CopyBlock view and a collecting `MockAsyncWriter` for the
    // reconstructed sink. The fixture is small enough that a careful
    // reader can trace each assertion back to the wire bytes.
    //
    // P3-T01 W2.5: the streaming entry point now takes the writer by
    // `&mut` instead of via a setter+field. The driver no longer owns the
    // writer across the call, which lets the W2.5 caller `finalize` the
    // `StreamingAtomicWriter` without an awkward downcast back through
    // `Box<dyn AsyncWrite>`. The "guard against missing target" test
    // from W2.4 is gone because there is no longer any state to
    // misconfigure.
    // ========================================================================

    use std::sync::Mutex as StdMutex;
    use std::task::Poll;
    use tokio::io::AsyncWrite;

    /// Test sink that accumulates every `poll_write` payload into a
    /// shared `Vec<u8>` so the test body can pin reconstructed bytes
    /// without ownership games. `Arc<StdMutex<>>` rather than
    /// `tokio::sync::Mutex` because `poll_write` is sync-context only
    /// and the lock is held for the duration of one `extend_from_slice`.
    struct MockAsyncWriter {
        bytes: Arc<StdMutex<Vec<u8>>>,
    }

    impl MockAsyncWriter {
        fn new() -> (Self, Arc<StdMutex<Vec<u8>>>) {
            let bytes = Arc::new(StdMutex::new(Vec::new()));
            (
                Self {
                    bytes: bytes.clone(),
                },
                bytes,
            )
        }
    }

    impl AsyncWrite for MockAsyncWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.bytes
                .lock()
                .expect("MockAsyncWriter lock")
                .extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Sink that returns `BrokenPipe` on the first `poll_write`. Used to
    /// pin error propagation through `apply_delta_streaming` and the
    /// driver's `install_reconstructed_from_wire_streaming` boundary.
    struct FailingMockWriter;
    impl AsyncWrite for FailingMockWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "mock writer always fails",
            )))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Build the inbound MSG_DATA-framed stream for the W2.4 download
    /// fixture: server preamble + file list entry + terminator + delta
    /// stream (CopyRun(2) + Literal). Returns the raw bytes the mock
    /// transport emits to the driver.
    fn streaming_fixture_inbound(literal: &[u8]) -> Vec<u8> {
        streaming_fixture_inbound_over(b"BLK1BLK2", literal)
    }

    /// `streaming_fixture_inbound` against an explicit 8-byte baseline:
    /// the sender trailer is the md5 of `baseline + literal`, so the
    /// fixture stays valid for a test that supplies its own baseline.
    fn streaming_fixture_inbound_over(baseline: &[u8], literal: &[u8]) -> Vec<u8> {
        streaming_fixture_inbound_announcing(
            baseline,
            literal,
            (baseline.len() + literal.len()) as i64,
        )
    }

    /// `streaming_fixture_inbound_over` with an explicit file-list size
    /// for `target.bin`, the figure the receive pump bounds its output
    /// with.
    fn streaming_fixture_inbound_announcing(
        baseline: &[u8],
        literal: &[u8],
        announced_size: i64,
    ) -> Vec<u8> {
        use crate::aerorsync::real_wire::{compress_zstd_literal_stream, encode_delta_stream};
        let compressed =
            compress_zstd_literal_stream(&[literal]).expect("zstd compress fixture literal");
        assert_eq!(compressed.len(), 1);
        let wire_ops = vec![
            DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 2,
            },
            DeltaOp::Literal {
                compressed_payload: compressed[0].clone(),
            },
        ];
        // MRSYNC01 cond. 4: the trailer is the md5 of the baseline the
        // caller pairs this fixture with, plus the literal.
        let mut expected_recon = baseline.to_vec();
        expected_recon.extend_from_slice(literal);
        let report = DeltaStreamReport {
            ops: wire_ops,
            file_checksum: FileChecksumKind::Md5.digest(&expected_recon),
        };
        streaming_fixture_inbound_with_delta(&encode_delta_stream(&report), announced_size)
    }

    /// The W2.4 download session around caller-supplied delta-stream
    /// bytes: server preamble + file list entry (announcing
    /// `announced_size`) + terminator + sender header, then the delta
    /// stream in ONE `MSG_DATA` frame.
    fn streaming_fixture_inbound_with_delta(delta_bytes: &[u8], announced_size: i64) -> Vec<u8> {
        let opts = FileListDecodeOptions {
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
        };
        let entry = FileListEntry {
            size: announced_size,
            ..sample_file_list_entry("target.bin")
        };
        let entry_bytes = encode_file_list_entry(&entry, &opts, &mut FileListCodecState::new());
        let term_bytes = encode_file_list_terminator(&opts);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &download_sender_prefix(2, 4)));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, delta_bytes));
        inbound
    }

    /// Adapter and baseline every W2.4 streaming test pairs with the
    /// fixture: two 4-byte blocks, `BLK1BLK2`.
    fn streaming_fixture_adapter() -> MockSigAdapter {
        MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        )
    }

    /// CodeRabbit on #1667: the file list announces 8 bytes and the
    /// sender then reconstructs 8 matched bytes plus a literal. The
    /// writer is observed as the driver leaves it, before any cleanup:
    /// it holds the 8 announced bytes and not one more. The refusal is
    /// pre-commit and remote-shaped, so the transport still falls back
    /// to classic SFTP, as it does for a source that changed size.
    #[tokio::test]
    async fn driver_download_streaming_stops_before_the_announced_size_is_crossed() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};

        let inbound = streaming_fixture_inbound_announcing(b"BLK1BLK2", b"OVERSIZED_TAIL", 8);
        let adapter = streaming_fixture_adapter();
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(mock_transport_with_raw_inbound(inbound));

        let mut sink = CollectingSink::default();
        let err = d
            .drive_download_through_delta_streaming(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &mut baseline,
                &mut writer,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("output past the announced size must be refused");

        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError, "{}", err.detail);
        assert!(
            err.detail.contains("exceeds the 8 bytes"),
            "the error must name the announced size: {}",
            err.detail
        );
        assert_eq!(
            classify_fallback(&err, d.committed()),
            FallbackVerdict::AttemptClassicSftpFallback
        );
        let on_writer = captured.lock().expect("captured lock").clone();
        assert_eq!(
            on_writer, b"BLK1BLK2",
            "the sink must hold the announced bytes and nothing past them"
        );
    }

    /// The bound is not an off-by-one: a reconstruction of exactly the
    /// announced size goes through whole.
    #[tokio::test]
    async fn driver_download_streaming_accepts_exactly_the_announced_size() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let literal = b"EXACT_TAIL";
        let announced = (8 + literal.len()) as i64;
        let inbound = streaming_fixture_inbound_announcing(b"BLK1BLK2", literal, announced);
        let adapter = streaming_fixture_adapter();
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(mock_transport_with_raw_inbound(inbound));

        let mut sink = CollectingSink::default();
        d.drive_download_through_delta_streaming(
            RemoteCommandSpec::capture_download("/remote/target.bin"),
            &mut baseline,
            &mut writer,
            &adapter,
            &mut sink,
        )
        .await
        .expect("a reconstruction of the announced size is accepted");

        let on_writer = captured.lock().expect("captured lock").clone();
        assert_eq!(on_writer, b"BLK1BLK2EXACT_TAIL");
    }

    /// Internal review of the merge with main: the tree download stopped
    /// on a sum_head echo that named another block count or block length,
    /// the single-file download read past it. Both now refuse it, bulk and
    /// streaming, before a byte reaches the destination; the copy tokens
    /// were already checked against the signed table, so this is a peer
    /// error named as such, not a fallback.
    #[tokio::test]
    async fn driver_download_refuses_a_sum_head_echo_it_did_not_sign() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};

        let signed = mux_frame(MuxTag::Data, &download_sender_prefix(2, 4));
        for ((count, block_length), needle) in
            [((3, 4), "echo has 3 blocks"), ((2, 8), "block length 8")]
        {
            let mut inbound = streaming_fixture_inbound_announcing(b"BLK1BLK2", b"TAIL", 12);
            let other = mux_frame(MuxTag::Data, &download_sender_prefix(count, block_length));
            assert_eq!(other.len(), signed.len(), "a fixed-width sum_head");
            let at = inbound
                .windows(signed.len())
                .position(|w| w == signed.as_slice())
                .expect("the echo frame in the fixture");
            inbound[at..at + signed.len()].copy_from_slice(&other);

            for streaming in [false, true] {
                let adapter = streaming_fixture_adapter();
                let mut d = make_driver(mock_transport_with_raw_inbound(inbound.clone()));
                let mut sink = CollectingSink::default();
                let (mut writer, captured) = MockAsyncWriter::new();
                let err = if streaming {
                    let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
                    d.drive_download_through_delta_streaming(
                        RemoteCommandSpec::capture_download("/remote/target.bin"),
                        &mut baseline,
                        &mut writer,
                        &adapter,
                        &mut sink,
                    )
                    .await
                } else {
                    d.drive_download_through_delta(
                        RemoteCommandSpec::capture_download("/remote/target.bin"),
                        b"BLK1BLK2",
                        &adapter,
                        &mut sink,
                    )
                    .await
                }
                .expect_err("an echo the driver did not sign must stop the download");
                assert_eq!(err.kind, AerorsyncErrorKind::InvalidFrame, "{err:?}");
                assert!(
                    err.detail.contains("download sum_head echo") && err.detail.contains(needle),
                    "streaming={streaming}: {err:?}"
                );
                assert!(!d.committed(), "streaming={streaming}");
                assert!(d.reconstructed().is_none(), "streaming={streaming}");
                assert!(captured.lock().expect("captured lock").is_empty());
                assert_eq!(
                    classify_fallback(&err, d.committed()),
                    FallbackVerdict::HardError,
                    "streaming={streaming}"
                );
            }
        }
    }

    /// CodeRabbit CLI on #1648, owner decision on the single-file path: a
    /// reconstruction shorter than the announced size, with a trailer that
    /// matches what was sent, is refused before commit as a longer one is.
    #[tokio::test]
    async fn driver_download_streaming_refuses_less_than_the_announced_size() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;
        use crate::aerorsync::fallback_policy::{classify_fallback, FallbackVerdict};

        let literal = b"SHORT";
        let announced = (8 + literal.len() + 3) as i64;
        let inbound = streaming_fixture_inbound_announcing(b"BLK1BLK2", literal, announced);
        let adapter = streaming_fixture_adapter();
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
        let (mut writer, _captured) = MockAsyncWriter::new();
        let mut d = make_driver(mock_transport_with_raw_inbound(inbound));

        let mut sink = CollectingSink::default();
        let err = d
            .drive_download_through_delta_streaming(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &mut baseline,
                &mut writer,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("output short of the announced size must be refused");
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError, "{}", err.detail);
        assert!(
            err.detail
                .contains("rebuilt 13 bytes, the file list announced 16"),
            "{}",
            err.detail
        );
        assert!(!d.committed());
        assert_eq!(
            classify_fallback(&err, d.committed()),
            FallbackVerdict::AttemptClassicSftpFallback
        );
    }

    /// The bulk path shares the pump, so the same bound caps the
    /// in-memory reconstruction.
    #[tokio::test]
    async fn driver_download_delta_stops_before_the_announced_size_is_crossed() {
        let inbound = streaming_fixture_inbound_announcing(b"BLK1BLK2", b"OVERSIZED_TAIL", 8);
        let adapter = streaming_fixture_adapter();
        let mut d = make_driver(mock_transport_with_raw_inbound(inbound));

        let mut sink = CollectingSink::default();
        let err = d
            .drive_download_through_delta(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                b"BLK1BLK2",
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("output past the announced size must be refused");
        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError, "{}", err.detail);
        assert!(d.reconstructed().is_none(), "nothing may be published");
    }

    /// Sink that requests cancellation the moment it is first written
    /// to, then keeps accepting bytes: whatever reaches it after that
    /// was applied with the cancel already requested.
    struct CancelOnFirstWriteWriter {
        flag: Arc<AtomicBool>,
        captured: Arc<StdMutex<Vec<u8>>>,
    }
    impl AsyncWrite for CancelOnFirstWriteWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.flag.store(true, Ordering::SeqCst);
            self.captured
                .lock()
                .expect("captured lock")
                .extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// CodeRabbit on #1667: one frame holds two records (a copy run and
    /// a literal) and a valid trailer. The cancel is requested while the
    /// first record is being written. The pump must stop there with
    /// `Cancelled`; before the per-record check it applied the literal
    /// too, verified the trailer and returned `Ok`.
    #[tokio::test]
    async fn driver_download_streaming_cancel_stops_between_buffered_records() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let inbound = streaming_fixture_inbound(b"SECOND_RECORD");
        let adapter = streaming_fixture_adapter();
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
        let flag = Arc::new(AtomicBool::new(false));
        let captured = Arc::new(StdMutex::new(Vec::new()));
        let mut writer = CancelOnFirstWriteWriter {
            flag: flag.clone(),
            captured: captured.clone(),
        };
        let mut d = AerorsyncDriver::new(
            mock_transport_with_raw_inbound(inbound),
            CancelHandle::new(flag, None),
        );

        let mut sink = CollectingSink::default();
        let err = d
            .drive_download_through_delta_streaming(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &mut baseline,
                &mut writer,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("a cancel requested mid-frame must stop the pump");

        assert_eq!(err.kind, AerorsyncErrorKind::Cancelled, "{}", err.detail);
        let on_writer = captured.lock().expect("captured lock").clone();
        assert_eq!(
            on_writer, b"BLK1BLK2",
            "the literal record must not be applied after the cancel"
        );
    }

    /// CodeRabbit on #1667, end to end through the pump: stock rsync
    /// 3.2.7 can write an empty `DEFLATED_DATA` record (`40 00`) on a
    /// zstd flush. One before a copy token, one before a literal and
    /// one before END must leave the reconstruction and the trailer
    /// check untouched.
    #[tokio::test]
    async fn driver_download_streaming_accepts_empty_deflated_data_records() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;
        use crate::aerorsync::real_wire::{
            compress_zstd_literal_stream, encode_delta_op, DeltaStreamState,
        };

        let literal = b"TAIL_AFTER_EMPTY_RECORDS";
        let compressed = compress_zstd_literal_stream(&[literal]).expect("zstd fixture literal");
        let mut state = DeltaStreamState::new();
        let mut delta_bytes = vec![0x40, 0x00];
        delta_bytes.extend_from_slice(&encode_delta_op(
            &DeltaOp::CopyRun {
                start_token_index: 0,
                run_length: 2,
            },
            &mut state,
        ));
        delta_bytes.extend_from_slice(&[0x40, 0x00]);
        delta_bytes.extend_from_slice(&encode_delta_op(
            &DeltaOp::Literal {
                compressed_payload: compressed[0].clone(),
            },
            &mut state,
        ));
        delta_bytes.extend_from_slice(&[0x40, 0x00]);
        delta_bytes.push(0x00);
        let mut expected = b"BLK1BLK2".to_vec();
        expected.extend_from_slice(literal);
        delta_bytes.extend_from_slice(&FileChecksumKind::Md5.digest(&expected));

        let inbound = streaming_fixture_inbound_with_delta(&delta_bytes, expected.len() as i64);
        let adapter = streaming_fixture_adapter();
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(mock_transport_with_raw_inbound(inbound));

        let mut sink = CollectingSink::default();
        d.drive_download_through_delta_streaming(
            RemoteCommandSpec::capture_download("/remote/target.bin"),
            &mut baseline,
            &mut writer,
            &adapter,
            &mut sink,
        )
        .await
        .expect("empty DEFLATED_DATA records are legal");

        assert_eq!(captured.lock().expect("captured lock").clone(), expected);
    }

    /// W2.4 test 1: happy path: streaming download decodes the wire
    /// ops and writes the reconstructed bytes (CopyBlock(0) +
    /// CopyBlock(1) + Literal) into the configured `Streaming(writer)`
    /// sink. The shape mirrors
    /// `driver_download_delta_decodes_ops_and_reconstructs` (the
    /// non-regression pin for the bulk path) so any divergence between
    /// streaming and bulk is immediately visible.
    #[tokio::test]
    async fn driver_download_streaming_through_delta_writes_to_writer() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let raw_literal = b"LITERAL_PAYLOAD_ABC";
        let inbound = streaming_fixture_inbound(raw_literal);

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());

        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(transport);

        let mut sink = CollectingSink::default();
        d.drive_download_through_delta_streaming(
            RemoteCommandSpec::capture_download("/remote/target.bin"),
            &mut baseline,
            &mut writer,
            &adapter,
            &mut sink,
        )
        .await
        .expect("streaming download succeeds");

        // Reconstructed = baseline[0..4] + baseline[4..8] + literal.
        let on_writer = captured.lock().expect("captured lock").clone();
        assert_eq!(&on_writer[0..4], b"BLK1");
        assert_eq!(&on_writer[4..8], b"BLK2");
        assert_eq!(&on_writer[8..], raw_literal.as_slice());
        // `committed` stays false on the driver: matches the bulk-path
        // pin in `driver_download_delta_preserves_committed_false`.
        assert!(
            !d.committed(),
            "streaming download must keep committed=false (W2.5 caller flips its own flag)"
        );
        // File checksum trailer still surfaces, identical to bulk.
        let mut expected_recon = b"BLK1BLK2".to_vec();
        expected_recon.extend_from_slice(raw_literal);
        let expected_checksum = FileChecksumKind::Md5.digest(&expected_recon);
        assert_eq!(
            d.received_file_checksum(),
            Some(expected_checksum.as_slice())
        );
    }

    #[tokio::test]
    async fn driver_download_streaming_rejects_ndx_done_in_place_of_the_header() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let opts = FileListDecodeOptions {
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
        };
        let entry_bytes = encode_file_list_entry(
            &sample_file_list_entry("target.bin"),
            &opts,
            &mut FileListCodecState::new(),
        );
        let term_bytes = encode_file_list_terminator(&opts);
        let summary_bytes = build_summary_frame_bytes(31);

        let mut noop_and_tail = Vec::new();
        noop_and_tail.push(0x00);
        noop_and_tail.extend_from_slice(&[0x00; PRE_SUMMARY_NDX_DONE_COUNT_DOWNLOAD]);
        noop_and_tail.extend_from_slice(&summary_bytes);

        let mut inbound = canonical_server_preamble_bytes();
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &entry_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &term_bytes));
        inbound.extend_from_slice(&mux_frame(MuxTag::Data, &noop_and_tail));

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let baseline_bytes = b"BLK1BLK2".to_vec();
        let mut baseline = MemoryBaseline::new(baseline_bytes.clone());
        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_download_through_delta_streaming(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &mut baseline,
                &mut writer,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("a download answered without the file header must fail");

        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(err.detail.contains("NDX_DONE before the header"), "{err:?}");
        let on_writer = captured.lock().expect("captured lock").clone();
        assert!(
            on_writer.is_empty(),
            "no baseline byte may reach the writer: {on_writer:?}"
        );
        assert!(!d.committed());
        assert_eq!(
            crate::aerorsync::fallback_policy::classify_fallback(&err, d.committed()),
            crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback,
            "a refusal before any byte is committed leaves the classic path open"
        );
    }

    #[tokio::test]
    async fn driver_download_streaming_rejects_an_answer_without_item_transfer() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let inbound = download_inbound_answered_without_item_transfer();
        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());
        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(transport);
        let mut sink = CollectingSink::default();

        let err = d
            .drive_download_through_delta_streaming(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &mut baseline,
                &mut writer,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("an answer without ITEM_TRANSFER must fail the download");

        assert_eq!(err.kind, AerorsyncErrorKind::RemoteError);
        assert!(
            err.detail
                .contains("index 1 answered without ITEM_TRANSFER, iflags 0x0000"),
            "{err:?}"
        );
        let on_writer = captured.lock().expect("captured lock").clone();
        assert!(
            on_writer.is_empty(),
            "no baseline byte may reach the writer: {on_writer:?}"
        );
        assert!(d.reconstructed().is_none());
        assert!(!d.committed());
        assert_eq!(
            crate::aerorsync::fallback_policy::classify_fallback(&err, d.committed()),
            crate::aerorsync::fallback_policy::FallbackVerdict::AttemptClassicSftpFallback,
            "a refusal before any byte is committed leaves the classic path open"
        );
    }

    /// W2.4/Y-RSC.5 test 2: pin that the driver dispatches
    /// `CopyBlock(idx)` against the caller-supplied `BaselineSource`.
    /// After Y-RSC.5 the signature phase also streams from the same
    /// baseline (no bulk `destination_data` slice), so this test pins
    /// reconstruction from the baseline bytes the fixture provides.
    #[tokio::test]
    async fn driver_download_streaming_through_delta_consults_baseline_source() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let raw_literal = b"LITERAL";
        let inbound = streaming_fixture_inbound_over(b"XXXXYYYY", raw_literal);

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let baseline_bytes: Vec<u8> = b"XXXXYYYY".to_vec();
        let mut baseline = MemoryBaseline::new(baseline_bytes);

        let (mut writer, captured) = MockAsyncWriter::new();
        let mut d = make_driver(transport);

        let mut sink = CollectingSink::default();
        d.drive_download_through_delta_streaming(
            RemoteCommandSpec::capture_download("/remote/target.bin"),
            &mut baseline,
            &mut writer,
            &adapter,
            &mut sink,
        )
        .await
        .expect("streaming download succeeds");

        let on_writer = captured.lock().expect("captured lock").clone();
        assert_eq!(
            &on_writer[0..8],
            b"XXXXYYYY",
            "CopyBlock dispatch must consult BaselineSource"
        );
        assert_eq!(&on_writer[8..], raw_literal.as_slice());
    }

    /// W2.4 test 3: writer that returns `BrokenPipe` on the first
    /// `poll_write` aborts the download with `InvalidFrame` (the
    /// `apply_delta_streaming: <io error>` envelope). No panic, no
    /// silent success.
    #[tokio::test]
    async fn driver_download_streaming_through_delta_writer_failure_aborts() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let raw_literal = b"WHATEVER";
        let inbound = streaming_fixture_inbound(raw_literal);

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());

        let mut d = make_driver(transport);
        let mut writer = FailingMockWriter;

        let mut sink = CollectingSink::default();
        let err = d
            .drive_download_through_delta_streaming(
                RemoteCommandSpec::capture_download("/remote/target.bin"),
                &mut baseline,
                &mut writer,
                &adapter,
                &mut sink,
            )
            .await
            .expect_err("failing writer must propagate an error");
        assert_eq!(
            err.kind,
            AerorsyncErrorKind::InvalidFrame,
            "writer failure surfaces as InvalidFrame"
        );
        assert!(
            err.detail.contains("apply_delta_streaming"),
            "error message must reference apply_delta_streaming, got: {}",
            err.detail
        );
        assert_eq!(
            d.phase(),
            AerorsyncSessionPhase::Failed,
            "phase must transition to Failed on writer error"
        );
    }

    /// W2.4 test 4: after a successful streaming download,
    /// `driver.reconstructed()` returns `None`. The bytes flowed
    /// through the writer; reading them back from RAM would defeat
    /// the streaming purpose.
    #[tokio::test]
    async fn driver_download_streaming_through_delta_keeps_reconstructed_none() {
        use crate::aerorsync::engine_adapter::MemoryBaseline;

        let raw_literal = b"X";
        let inbound = streaming_fixture_inbound(raw_literal);

        let transport = mock_transport_with_raw_inbound(inbound);
        let adapter = MockSigAdapter::with_fixed_signatures(
            4,
            vec![
                make_engine_sig(0, 0xA0, 0x01, 4),
                make_engine_sig(1, 0xA1, 0x02, 4),
            ],
        );
        let mut baseline = MemoryBaseline::new(b"BLK1BLK2".to_vec());

        let (mut writer, _captured) = MockAsyncWriter::new();
        let mut d = make_driver(transport);

        let mut sink = CollectingSink::default();
        d.drive_download_through_delta_streaming(
            RemoteCommandSpec::capture_download("/remote/target.bin"),
            &mut baseline,
            &mut writer,
            &adapter,
            &mut sink,
        )
        .await
        .expect("streaming download succeeds");

        assert!(
            d.reconstructed().is_none(),
            "streaming path must NOT populate self.reconstructed"
        );
    }

    // ---- Live comparative benchmark vs native rsync (manual, #[ignore]) --
    //
    // Mirrors the native-rsync baseline runs documented in the 2026-07-21
    // AeroRsync audit (docs/dev/roadmap/APPENDIX-C-Y-D/APPENDIX-Y/reports/).
    // Requires the lane-3 Docker harness on 127.0.0.1:2224 and the bench
    // dataset under /tmp/bench (generation steps in the same report).
    // Run with:
    //   cargo test --features aerorsync --lib aerorsync_bench -- --ignored --nocapture --test-threads=1
    //
    // `--test-threads=1` is not optional for the timings: run concurrently,
    // the three scenarios contend for one container and A1 reads 9.49 s
    // instead of 1.008 s. The remote state is reset per scenario, so
    // correctness no longer depends on it, but the numbers still do.
    // Dataset generation: scripts/aerorsync-compare/make-dataset.py (seeded).
    // Skip-graceful when the harness or the dataset is absent.

    /// Wipe and recreate a remote directory over the benchmark SSH endpoint.
    ///
    /// Call ONCE at the top of each scenario, never per driver: the delta
    /// scenarios seed their own baseline and a reset between them would erase
    /// exactly what they are measuring against.
    ///
    /// Without this the suite silently lies. The remote files survive the run,
    /// so from the SECOND execution onward the "cold upload" scenario finds its
    /// target already there and measures a no-op instead: 49 bytes on the wire
    /// in ~480 ms, against 52 MB in ~1 s for a real cold upload. The label does
    /// not change, so a periodic regression suite reads a spectacular
    /// improvement where the test in fact stopped doing anything. Observed
    /// 2026-07-25 over three consecutive runs. It also creates the directory,
    /// which the scenarios used to assume: without it they fail with an opaque
    /// `remote rsync exited with code 3`.
    async fn bench_reset_remote_dir(dir: &str) -> bool {
        use crate::aerorsync::transport::{RemoteExecRequest, RemoteShellTransport};
        let Some(cfg) = bench_ssh_config() else {
            return false;
        };
        let t = crate::aerorsync::ssh_transport::SshRemoteShellTransport::new(cfg);
        let req = RemoteExecRequest {
            program: "sh".into(),
            args: vec!["-c".into(), format!("rm -rf '{dir}' && mkdir -p '{dir}'")],
            environment: Vec::new(),
        };
        match t.exec(req).await {
            Ok(out) if out.exit_code == 0 => true,
            Ok(out) => {
                eprintln!(
                    "[bench] remote reset of {dir} exited {}: {}",
                    out.exit_code,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                false
            }
            Err(e) => {
                eprintln!("[bench] remote reset of {dir} failed: {e}: skipping");
                false
            }
        }
    }

    /// Read one remote file digest through the same SSH fixture used by the
    /// acceptance test. `sha256sum` receives the path as a distinct argv item;
    /// no shell interpolation is involved.
    #[cfg(ci_lane3)]
    async fn bench_remote_sha256(path: &str) -> Option<String> {
        use crate::aerorsync::transport::{RemoteExecRequest, RemoteShellTransport};
        let mut cfg = bench_ssh_config()?;
        // sha256sum is silent until it has read the complete file. The normal
        // 120 s inactivity timeout is appropriate for protocol I/O but too
        // short for a 25.2 GB digest on a throttled/container filesystem.
        // libssh2 also uses `connect_timeout_ms` as its session-wide blocking
        // timeout, so both knobs must cover this intentionally silent command.
        cfg.connect_timeout_ms = 600_000;
        cfg.io_timeout_ms = 600_000;
        let transport = crate::aerorsync::ssh_transport::SshRemoteShellTransport::new(cfg);
        let request = RemoteExecRequest {
            program: "sha256sum".into(),
            args: vec!["--".into(), path.into()],
            environment: Vec::new(),
        };
        match transport.exec(request).await {
            Ok(output) if output.exit_code == 0 => String::from_utf8(output.stdout)
                .ok()
                .and_then(|line| line.split_whitespace().next().map(str::to_owned)),
            Ok(output) => {
                eprintln!(
                    "[bench] remote SHA-256 of {path} exited {}: {}",
                    output.exit_code,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                None
            }
            Err(error) => {
                eprintln!("[bench] remote SHA-256 of {path} failed: {error}");
                None
            }
        }
    }

    /// The lane-3 SSH config, or `None` when the harness or the key is absent.
    fn bench_ssh_config() -> Option<crate::aerorsync::ssh_transport::SshTransportConfig> {
        use crate::aerorsync::ssh_transport::{SshHostKeyPolicy, SshTransportConfig};
        use crate::aerorsync::transport::RemoteExecRequest;

        let key_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/aerorsync/capture/keys/id_ed25519");
        if !key_path.exists() {
            eprintln!("[bench] ssh key not found: skipping");
            return None;
        }
        Some(SshTransportConfig {
            host: "127.0.0.1".into(),
            port: 2224,
            username: "testuser".into(),
            private_key_path: key_path,
            connect_timeout_ms: 10_000,
            io_timeout_ms: 120_000,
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
        })
    }

    /// Shared lane-3 transport config for the benchmark tests.
    ///
    /// Timings want `--test-threads=1`: three concurrent scenarios against one
    /// container measured A1 at 9.49 s versus 1.008 s serialized, which is
    /// contention rather than signal.
    async fn bench_lane3_driver() -> Option<(
        AerorsyncDriver<crate::aerorsync::ssh_transport::SshRemoteShellTransport>,
        CollectingSink,
    )> {
        use crate::aerorsync::ssh_transport::{
            SshHostKeyPolicy, SshRemoteShellTransport, SshTransportConfig,
        };
        use crate::aerorsync::transport::RemoteExecRequest;

        if tokio::net::TcpStream::connect("127.0.0.1:2224")
            .await
            .is_err()
        {
            eprintln!("[bench] lane 3 harness not reachable on 127.0.0.1:2224: skipping");
            return None;
        }
        let key_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/aerorsync/capture/keys/id_ed25519");
        if !key_path.exists() {
            eprintln!("[bench] ssh key not found: skipping");
            return None;
        }
        let ssh_config = SshTransportConfig {
            host: "127.0.0.1".into(),
            port: 2224,
            username: "testuser".into(),
            private_key_path: key_path,
            connect_timeout_ms: 10_000,
            io_timeout_ms: 120_000,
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
        let transport = SshRemoteShellTransport::new(ssh_config);
        let driver = AerorsyncDriver::new(transport, CancelHandle::inert());
        Some((driver, CollectingSink::default()))
    }

    fn bench_read_local(path: &str) -> Option<Vec<u8>> {
        match std::fs::read(path) {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("[bench] dataset missing at {path}: {e}: skipping");
                None
            }
        }
    }

    /// One cold upload + one 5%-changed delta upload + one redundant
    /// upload, timing each and reporting wire bytes from the driver
    /// counters. Native-rsync twin numbers are in the audit report.
    #[ignore = "manual live benchmark vs native rsync"]
    #[tokio::test]
    async fn aerorsync_bench_upload_vs_native() {
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;

        if !bench_reset_remote_dir("/workspace/bench-aero/upload").await {
            return;
        }
        let Some((mut driver, mut sink)) = bench_lane3_driver().await else {
            return;
        };
        let Some(rand50) = bench_read_local("/tmp/bench/local/R_rand.bin") else {
            return;
        };
        let Some(base50) = bench_read_local("/tmp/bench/local/A_base.bin") else {
            return;
        };
        let Some(mod50) = bench_read_local("/tmp/bench/local/A_mod.bin") else {
            return;
        };
        let adapter = CurrentDeltaSyncBridge::new();

        // A1: cold upload, incompressible 50 MiB.
        let remote = "/workspace/bench-aero/upload/R.bin";
        let entry = live_file_list_entry("R.bin");
        let entry = FileListEntry {
            size: rand50.len() as i64,
            ..entry
        };
        let t0 = std::time::Instant::now();
        driver
            .drive_upload_through_delta(
                RemoteCommandSpec::upload(remote),
                entry,
                &rand50,
                &adapter,
                &mut sink,
            )
            .await
            .expect("A1 cold upload");
        driver.finish_session(&mut sink).await.expect("A1 finish");
        eprintln!(
            "[bench] A1 cold-upload-50MB-random: {:?}, wire-sent={} wire-recv={}",
            t0.elapsed(),
            driver.sent_data_bytes(),
            driver.received_raw_bytes()
        );

        // A2: delta upload, 5% scattered changes vs remote baseline.
        let (mut driver, mut sink) = bench_lane3_driver().await.unwrap();
        let remote = "/workspace/bench-aero/upload/A.bin";
        // Seed the baseline with a cold upload first (not timed).
        let entry = live_file_list_entry("A.bin");
        let entry = FileListEntry {
            size: base50.len() as i64,
            ..entry
        };
        driver
            .drive_upload_through_delta(
                RemoteCommandSpec::upload(remote),
                entry,
                &base50,
                &adapter,
                &mut sink,
            )
            .await
            .expect("A2 baseline seed");
        driver
            .finish_session(&mut sink)
            .await
            .expect("A2 seed finish");

        let (mut driver, mut sink) = bench_lane3_driver().await.unwrap();
        let entry = live_file_list_entry("A.bin");
        let entry = FileListEntry {
            size: mod50.len() as i64,
            ..entry
        };
        let t0 = std::time::Instant::now();
        driver
            .drive_upload_through_delta(
                RemoteCommandSpec::upload(remote),
                entry,
                &mod50,
                &adapter,
                &mut sink,
            )
            .await
            .expect("A2 delta upload");
        driver.finish_session(&mut sink).await.expect("A2 finish");
        eprintln!(
            "[bench] A2 delta-upload-50MB-5pct: {:?}, wire-sent={} wire-recv={}",
            t0.elapsed(),
            driver.sent_data_bytes(),
            driver.received_raw_bytes()
        );

        // A5: redundant upload (remote already holds A_mod).
        let (mut driver, mut sink) = bench_lane3_driver().await.unwrap();
        let entry = live_file_list_entry("A.bin");
        let entry = FileListEntry {
            size: mod50.len() as i64,
            ..entry
        };
        let t0 = std::time::Instant::now();
        driver
            .drive_upload_through_delta(
                RemoteCommandSpec::upload(remote),
                entry,
                &mod50,
                &adapter,
                &mut sink,
            )
            .await
            .expect("A5 redundant upload");
        driver.finish_session(&mut sink).await.expect("A5 finish");
        eprintln!(
            "[bench] A5 redundant-upload: {:?}, wire-sent={} wire-recv={}",
            t0.elapsed(),
            driver.sent_data_bytes(),
            driver.received_raw_bytes()
        );
    }

    /// Delta download: remote holds A_base, local baseline is A_mod
    /// (5% scattered changes). Verifies the reconstructed content matches
    /// the remote byte-for-byte (xxh128 whole-file trailer decoded by the
    /// driver) and reports wall time + wire bytes.
    #[ignore = "manual live benchmark vs native rsync"]
    #[tokio::test]
    async fn aerorsync_bench_download_vs_native() {
        if !bench_reset_remote_dir("/workspace/bench-aero/download").await {
            return;
        }
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;

        let Some(base50) = bench_read_local("/tmp/bench/local/A_base.bin") else {
            return;
        };
        let Some(mod50) = bench_read_local("/tmp/bench/local/A_mod.bin") else {
            return;
        };
        let adapter = CurrentDeltaSyncBridge::new();

        // Seed remote B.bin with A_base (cold upload, not timed).
        let (mut driver, mut sink) = {
            let Some(x) = bench_lane3_driver().await else {
                return;
            };
            x
        };
        let remote = "/workspace/bench-aero/download/B.bin";
        let entry = live_file_list_entry("B.bin");
        let entry = FileListEntry {
            size: base50.len() as i64,
            ..entry
        };
        driver
            .drive_upload_through_delta(
                RemoteCommandSpec::upload(remote),
                entry,
                &base50,
                &adapter,
                &mut sink,
            )
            .await
            .expect("seed B.bin");
        driver.finish_session(&mut sink).await.expect("seed finish");

        // A3: delta download against the A_mod baseline.
        let (mut driver, mut sink) = bench_lane3_driver().await.unwrap();
        let t0 = std::time::Instant::now();
        driver
            .drive_download_through_delta(
                RemoteCommandSpec::download(remote),
                &mod50,
                &adapter,
                &mut sink,
            )
            .await
            .expect("A3 delta download");
        driver.finish_session(&mut sink).await.expect("A3 finish");
        let reconstructed = driver
            .reconstructed()
            .expect("bulk download reconstructs in memory")
            .to_vec();
        eprintln!(
            "[bench] A3 delta-download-50MB-5pct: {:?}, wire-sent={} wire-recv={}",
            t0.elapsed(),
            driver.sent_data_bytes(),
            driver.received_raw_bytes()
        );
        assert_eq!(
            reconstructed.len(),
            base50.len(),
            "reconstructed size mismatch"
        );
        assert_eq!(
            reconstructed, base50,
            "reconstructed content must match the remote byte-for-byte"
        );
    }

    /// Small-file batch: 20 x 256 KiB cold uploads, one SSH session per
    /// file (the per-file driver API surface). Native rsync does the same
    /// tree in ONE recursive invocation; the gap is exactly what
    /// `AerorsyncBatch` (session reuse) exists to close at the transport
    /// layer. Reports total wall time.
    #[ignore = "manual live benchmark vs native rsync"]
    #[tokio::test]
    async fn aerorsync_bench_small_batch_vs_native() {
        if !bench_reset_remote_dir("/workspace/bench-aero/small").await {
            return;
        }
        use crate::aerorsync::engine_adapter::CurrentDeltaSyncBridge;

        let adapter = CurrentDeltaSyncBridge::new();
        let t0 = std::time::Instant::now();
        let mut done = 0usize;
        for i in 0..20 {
            let path = format!("/tmp/bench/local/small/f{i:02}.bin");
            let Some(data) = bench_read_local(&path) else {
                return;
            };
            let name = format!("f{i:02}.bin");
            let Some((mut driver, mut sink)) = bench_lane3_driver().await else {
                return;
            };
            let entry = live_file_list_entry(&name);
            let entry = FileListEntry {
                size: data.len() as i64,
                ..entry
            };
            driver
                .drive_upload_through_delta(
                    RemoteCommandSpec::upload(format!("/workspace/bench-aero/small/{name}")),
                    entry,
                    &data,
                    &adapter,
                    &mut sink,
                )
                .await
                .expect("batch upload");
            driver
                .finish_session(&mut sink)
                .await
                .expect("batch finish");
            done += 1;
        }
        eprintln!(
            "[bench] A4 small-batch-20x256KiB-per-file-session: {:?} for {done} files",
            t0.elapsed()
        );
        assert_eq!(done, 20);
    }

    /// The sum_head echo must name the request's block count and block
    /// length, on the tree path and the single-file download alike
    /// (internal review of the merge with main): either one differing
    /// stops the session.
    #[test]
    fn a_sum_head_echo_must_name_the_signed_count_and_block_length() {
        use crate::aerorsync::real_wire::SumHead;
        let echo = |count, block_length| SumHead {
            count,
            block_length,
            checksum_length: 2,
            remainder_length: 0,
        };
        assert!(check_sum_head_echo("tree file", 3, 700, &echo(3, 700)).is_ok());
        assert!(check_sum_head_echo("tree file", 0, 0, &echo(0, 0)).is_ok());
        let wider = check_sum_head_echo("tree file", 3, 700, &echo(9, 700)).unwrap_err();
        assert_eq!(wider.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(wider.to_string().contains("echo has 9 blocks"), "{wider}");
        let other = check_sum_head_echo("tree file", 3, 700, &echo(3, 1400)).unwrap_err();
        assert_eq!(other.kind, AerorsyncErrorKind::InvalidFrame);
        assert!(other.to_string().contains("block length 1400"), "{other}");
    }

    #[tokio::test]
    async fn coalesced_ndx_done_after_signatures_is_preserved_for_finish_session() {
        use crate::aerorsync::real_wire::{
            encode_ndx, encode_sum_block, encode_sum_head, encode_varint, NdxState, SumBlock,
            SumHead, NDX_DONE,
        };
        use crate::aerorsync::transport::RemoteExecRequest;

        for block_count in [0i32, 1i32] {
            let mut ndx_state = NdxState::new();
            let mut payload = Vec::new();
            payload.extend_from_slice(&encode_ndx(0, &mut ndx_state));
            payload.extend_from_slice(&ITEM_TRANSFER.to_le_bytes());
            payload.extend_from_slice(&encode_sum_head(&SumHead {
                count: block_count,
                block_length: if block_count > 0 { 512 } else { 0 },
                checksum_length: if block_count > 0 { 4 } else { 0 },
                remainder_length: 0,
            }));
            if block_count > 0 {
                payload.extend_from_slice(&encode_sum_block(&SumBlock {
                    rolling: 0x1122_3344,
                    strong: vec![0xAA, 0xBB, 0xCC, 0xDD],
                }));
            }
            // First NDX_DONE coalesced in the exact same MSG_DATA frame.
            payload.extend_from_slice(&encode_ndx(NDX_DONE, &mut ndx_state));
            let mut raw = mux_frame(MuxTag::Data, &payload);
            // Remaining two phase-loop triggers (3 total for proto 31) plus the
            // two read_final_goodbye_marker triggers (4 more frames; 5 total).
            // Dropping the coalesced first byte would leave only 4 and fail here.
            for _ in 0..4 {
                let marker = encode_varint(0);
                raw.extend_from_slice(&mux_frame(MuxTag::Data, &marker));
            }

            let mut d = make_driver(mock_transport_with_raw_inbound(raw));
            d.stream = Some(
                d.transport
                    .open_raw_stream(RemoteExecRequest {
                        program: "rsync".into(),
                        args: vec![],
                        environment: vec![],
                    })
                    .await
                    .unwrap(),
            );
            d.session_role = Some(SessionRole::Sender);
            d.protocol_version = 31;
            d.phase = AerorsyncSessionPhase::FileListSent;

            let mut sink = CollectingSink::default();
            d.receive_signature_phase_single_file(&mut sink)
                .await
                .expect("signature phase with coalesced NDX_DONE must succeed");
            assert_eq!(d.received_signatures.len(), block_count as usize);
            assert_eq!(
                d.summary_seed,
                vec![0x00],
                "coalesced NDX_DONE must be preserved in summary_seed (count={block_count})"
            );

            // Simulate delta sent and finish the sender session: both markers
            // (the preserved one plus the second frame) must be consumed cleanly.
            d.phase = AerorsyncSessionPhase::DeltaSent;
            d.finish_session(&mut sink)
                .await
                .expect("finish_session must consume the preserved NDX_DONE");
        }
    }
}
