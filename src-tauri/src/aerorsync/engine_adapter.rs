//! Bridge definitions between the native rsync protocol layer and the existing
//! algorithmic delta engine.
//!
//! Sinergia 2 introduced the type-level bridges (`From<ProtocolSignatureBlock>
//! for EngineSignatureBlock`, `TryFrom<ProtocolDeltaInstruction> for
//! EngineDeltaOp`). Sinergia 4 fills in the behavior:
//!
//!   - inverse conversions (engine → protocol) so the receiver side can
//!     publish locally-computed signatures to the wire, and so a locally-
//!     computed engine delta plan can be serialised for upload
//!   - `DeltaEngineAdapter` implemented on `CurrentDeltaSyncBridge` by
//!     delegating to `crate::aerorsync::delta_engine`, the production delta engine
//!
//! Separation of concerns: this module DOES translate between prototype
//! types and the production engine, but DOES NOT replicate any algorithm.
//! If `delta_engine.rs` changes, only the small conversion block here needs
//! maintenance: the rest of the prototype stays stable.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, SeekFrom};

use crate::aerorsync::delta_engine;
use crate::aerorsync::delta_engine::{strong_hash, RollingChecksum};
use crate::aerorsync::engine_protocol_types::{
    DeltaInstruction as ProtocolDeltaInstruction, SignatureBlock as ProtocolSignatureBlock,
};
use xxhash_rust::xxh3::{xxh3_128, xxh3_128_with_seed, xxh3_64_with_seed};
use xxhash_rust::xxh64::xxh64;

/// How to recompute a block's strong checksum when confirming a rolling hit.
///
/// CLAUDE-AV-B3-15: wire signatures store algorithm-specific digests
/// (usually a truncated xxh128-with-seed prefix), NOT the first N bytes
/// of SHA-256. Comparing `strong_hash(window)[..n]` to the wire prefix
/// is wrong and would reject every real match. Engine-native signatures
/// from `delta_engine::compute_signatures` still carry full SHA-256.
///
/// CLAUDE-AV-B3-17: md5 per-block digests mirror rsync 3.2.7
/// `get_checksum2` / `CSUM_MD5` (seeded; seed order gated by
/// `proper_seed_order` / `CF_CHKSUM_SEED_FIX`). Whole-file md5 trailers
/// stay unseeded and live elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockStrongAlgo {
    /// Full SHA-256 of the window. Default for engine-native signatures
    /// (`strong_len == 32` from `delta_engine`).
    #[default]
    Sha256,
    /// xxh3-128 in rsync wire byte order (`lo_u64 LE || hi_u64 LE`),
    /// optionally seeded. Seeded for per-block digests (rsync
    /// `get_checksum2`); the whole-file trailer is unseeded and lives
    /// elsewhere.
    Xxh128 { seed: u64 },
    /// Seeded XXH64, encoded as the 8 little-endian bytes rsync writes
    /// for `CSUM_XXH64`.
    Xxh64 { seed: u64 },
    /// Seeded XXH3-64, encoded as the 8 little-endian bytes rsync writes
    /// for `CSUM_XXH3_64`.
    Xxh3_64 { seed: u64 },
    /// MD5 of the window, 16 wire bytes (padded into the first half of
    /// the 32-byte buffer). Seeded per rsync `get_checksum2`:
    /// - `proper_seed_order == true` (CF_CHKSUM_SEED_FIX): if seed != 0,
    ///   update seed LE bytes then data;
    /// - legacy: data then seed (if seed != 0).
    ///
    /// Seed 0 is identical under both orders (no seed bytes mixed in).
    Md5 { seed: u32, proper_seed_order: bool },
    /// MD4 of the window, 16 wire bytes. Seeded per the rsync 3.2.7
    /// `get_checksum2` BUILTIN `CSUM_MD4` branch: the seed LE bytes are
    /// APPENDED to the data (`SIVAL(buf1, len, checksum_seed)`) when
    /// seed != 0, the opposite of md5's proper order. `proper_seed_order`
    /// never enters the md4 branch, so no flag here.
    ///
    /// Y-RSC.3 interop note: an rsync built where OpenSSL EVP provides
    /// md4 (legacy provider enabled) hashes seed-first through the EVP
    /// fast path instead. Stock OpenSSL 3.x distributions (the CI lane 3
    /// harness included) ship without the legacy provider, so real peers
    /// take the builtin data-then-seed branch mirrored here. A seed-first
    /// peer costs delta efficiency (no rolling hit confirms), never
    /// correctness: the whole-file trailer is unseeded on both paths.
    Md4 { seed: u32 },
    /// SHA1 of the window, 20 wire bytes. rsync implements sha1 only
    /// through the OpenSSL EVP path of `get_checksum2` (a peer without
    /// EVP sha1 cannot advertise it), which feeds the seed LE bytes
    /// BEFORE the data when seed != 0, with no `proper_seed_order`
    /// dependence. Y-RSC.3.
    Sha1 { seed: u32 },
    /// Negotiated block algo we cannot recompute in-tree (sha256/sha512/
    /// none/...). Never confirm a rolling hit: prefer a full transfer
    /// over a silent false match.
    Unknown,
}

impl BlockStrongAlgo {
    /// 32-byte digest buffer. Only the first `strong_len` bytes are
    /// compared against `EngineSignatureBlock::strong`.
    pub fn digest(&self, data: &[u8]) -> [u8; 32] {
        match *self {
            Self::Sha256 => strong_hash(data),
            Self::Xxh128 { seed } => {
                let hash = if seed == 0 {
                    xxh3_128(data)
                } else {
                    xxh3_128_with_seed(data, seed)
                };
                // Same layout as `native_driver::xxh128_wire_bytes`.
                let lo = hash as u64;
                let hi = (hash >> 64) as u64;
                let mut out = [0u8; 32];
                out[..8].copy_from_slice(&lo.to_le_bytes());
                out[8..16].copy_from_slice(&hi.to_le_bytes());
                out
            }
            Self::Xxh64 { seed } => {
                let mut out = [0u8; 32];
                out[..8].copy_from_slice(&xxh64(data, seed).to_le_bytes());
                out
            }
            Self::Xxh3_64 { seed } => {
                let mut out = [0u8; 32];
                out[..8].copy_from_slice(&xxh3_64_with_seed(data, seed).to_le_bytes());
                out
            }
            // CLAUDE-AV-B3-17: rsync 3.2.7 checksum.c::get_checksum2 CSUM_MD5.
            Self::Md5 {
                seed,
                proper_seed_order,
            } => {
                use md5::{Digest, Md5};
                let mut hasher = Md5::new();
                let seedbuf = seed.to_le_bytes(); // SIVALu
                if proper_seed_order {
                    if seed != 0 {
                        hasher.update(seedbuf);
                    }
                    hasher.update(data);
                } else {
                    hasher.update(data);
                    if seed != 0 {
                        hasher.update(seedbuf);
                    }
                }
                let mut out = [0u8; 32];
                out[..16].copy_from_slice(&hasher.finalize());
                out
            }
            // Y-RSC.3: rsync 3.2.7 checksum.c::get_checksum2 builtin
            // CSUM_MD4: full MD4 over (data || seed LE bytes). The
            // pre-protocol-27 tail-skip quirk applies only to
            // CSUM_MD4_BUSTED/ARCHAIC, which name negotiation can never
            // select, so the standard MD4 padding is correct here.
            Self::Md4 { seed } => {
                use md4::{Digest, Md4};
                let mut hasher = Md4::new();
                hasher.update(data);
                if seed != 0 {
                    hasher.update(seed.to_le_bytes());
                }
                let mut out = [0u8; 32];
                out[..16].copy_from_slice(&hasher.finalize());
                out
            }
            // Y-RSC.3: rsync 3.2.7 checksum.c::get_checksum2 OpenSSL EVP
            // branch (the only sha1 implementation): seed LE bytes first
            // when seed != 0, then data.
            Self::Sha1 { seed } => {
                use sha1::{Digest, Sha1};
                let mut hasher = Sha1::new();
                if seed != 0 {
                    hasher.update(seed.to_le_bytes());
                }
                hasher.update(data);
                let mut out = [0u8; 32];
                out[..20].copy_from_slice(&hasher.finalize());
                out
            }
            Self::Unknown => [0u8; 32],
        }
    }
}

/// Chunk-fed delta plan with an explicit block-strong algorithm.
/// Used by the real-wire driver (seed/algo known) and by unit tests.
/// CLAUDE-AV-B3-15.
pub fn plan_delta_with_strong_algo(
    source_data: &[u8],
    destination_signatures: Vec<EngineSignatureBlock>,
    block_size: usize,
    strong_algo: BlockStrongAlgo,
) -> EngineDeltaPlan {
    let file_size: u64 = destination_signatures
        .iter()
        .map(|s| s.block_len as u64)
        .sum();
    let mut producer =
        RollingDeltaPlanProducer::with_strong_algo(block_size, destination_signatures, strong_algo);
    let mut ops = Vec::new();
    producer.drive_chunk(source_data, &mut ops);
    producer.finalize(&mut ops);
    let copy_blocks = producer.stats().copy_blocks;
    let literal_bytes = producer.stats().literal_bytes;
    let total_delta_bytes = literal_bytes + (copy_blocks as u64 * 8);
    let savings_ratio = if file_size > 0 {
        1.0 - (total_delta_bytes as f64 / file_size as f64)
    } else {
        0.0
    };
    EngineDeltaPlan {
        ops,
        copy_blocks,
        literal_bytes,
        total_delta_bytes,
        savings_ratio,
        should_use_delta: savings_ratio > 0.20,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSignatureBlock {
    pub index: u32,
    pub rolling: u32,
    pub strong: [u8; 32],
    pub strong_len: u8,
    pub block_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineDeltaOp {
    CopyBlock(u32),
    Literal(Vec<u8>),
}

// --- protocol → engine (Sinergia 2) ---------------------------------------

impl From<ProtocolSignatureBlock> for EngineSignatureBlock {
    fn from(sb: ProtocolSignatureBlock) -> Self {
        Self {
            index: sb.index,
            rolling: sb.rolling,
            strong: sb.strong,
            strong_len: 32,
            block_len: sb.block_len,
        }
    }
}

/// Errors that can arise converting a wire-level `DeltaInstruction` into an
/// engine-level `EngineDeltaOp`.
///
/// The wire protocol has one extra variant (`EndOfFile`) that marks the end of
/// the delta instruction stream. The engine plan represents end-of-stream
/// implicitly via the length of `EngineDeltaPlan::ops`, so `EndOfFile` has no
/// engine counterpart and must be consumed by the caller as a framing marker
/// rather than converted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaInstructionConversionError {
    /// Tried to convert `DeltaInstruction::EndOfFile`, which is a framing
    /// marker and not a delta operation the engine can execute.
    EndOfFileIsFramingMarker,
}

impl std::fmt::Display for DeltaInstructionConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EndOfFileIsFramingMarker => f.write_str(
                "DeltaInstruction::EndOfFile is a framing marker; \
                 drain it as end-of-stream instead of converting",
            ),
        }
    }
}

impl std::error::Error for DeltaInstructionConversionError {}

impl TryFrom<ProtocolDeltaInstruction> for EngineDeltaOp {
    type Error = DeltaInstructionConversionError;

    fn try_from(di: ProtocolDeltaInstruction) -> Result<Self, Self::Error> {
        match di {
            ProtocolDeltaInstruction::CopyBlock { index } => Ok(Self::CopyBlock(index)),
            ProtocolDeltaInstruction::Literal { data } => Ok(Self::Literal(data)),
            ProtocolDeltaInstruction::EndOfFile => {
                Err(DeltaInstructionConversionError::EndOfFileIsFramingMarker)
            }
        }
    }
}

// --- engine → protocol (Sinergia 4) ---------------------------------------

impl From<EngineSignatureBlock> for ProtocolSignatureBlock {
    fn from(eb: EngineSignatureBlock) -> Self {
        Self {
            index: eb.index,
            rolling: eb.rolling,
            strong: eb.strong,
            block_len: eb.block_len,
        }
    }
}

impl From<EngineDeltaOp> for ProtocolDeltaInstruction {
    fn from(op: EngineDeltaOp) -> Self {
        match op {
            EngineDeltaOp::CopyBlock(i) => Self::CopyBlock { index: i },
            EngineDeltaOp::Literal(d) => Self::Literal { data: d },
        }
    }
}

/// Wrap a complete engine delta stream into a wire-ready sequence of
/// `DeltaInstruction`s terminated by `EndOfFile`: which is required by the
/// driver's pre-flight validation on `UploadPlan.delta_instructions`.
pub fn engine_ops_to_wire(ops: Vec<EngineDeltaOp>) -> Vec<ProtocolDeltaInstruction> {
    let mut out: Vec<ProtocolDeltaInstruction> = ops
        .into_iter()
        .map(ProtocolDeltaInstruction::from)
        .collect();
    out.push(ProtocolDeltaInstruction::EndOfFile);
    out
}

// --- engine ↔ delta_engine::BlockSignature ----------------------------------
// These conversions stay private to the module: the real engine type name
// and field shape is an implementation detail the rest of the prototype
// should not have to know.

impl From<delta_engine::BlockSignature> for EngineSignatureBlock {
    fn from(bs: delta_engine::BlockSignature) -> Self {
        Self {
            index: bs.index,
            rolling: bs.rolling,
            strong: bs.strong,
            strong_len: 32,
            block_len: bs.size,
        }
    }
}

impl From<&EngineSignatureBlock> for delta_engine::BlockSignature {
    fn from(eb: &EngineSignatureBlock) -> Self {
        Self {
            index: eb.index,
            rolling: eb.rolling,
            strong: eb.strong,
            size: eb.block_len,
        }
    }
}

impl From<delta_engine::DeltaOp> for EngineDeltaOp {
    fn from(op: delta_engine::DeltaOp) -> Self {
        match op {
            delta_engine::DeltaOp::CopyBlock(i) => Self::CopyBlock(i),
            delta_engine::DeltaOp::Literal(d) => Self::Literal(d),
        }
    }
}

// --- engine plan + adapter trait ------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct EngineDeltaPlan {
    pub ops: Vec<EngineDeltaOp>,
    pub copy_blocks: u32,
    pub literal_bytes: u64,
    /// Sum of literal bytes plus instruction overhead. Not the same as
    /// `literal_bytes`: lets callers size down buffers and decide whether
    /// the delta is worth streaming at all.
    pub total_delta_bytes: u64,
    /// 1.0 means "native delta is as large as full copy". Higher is better.
    pub savings_ratio: f64,
    /// Engine's own recommendation: `true` iff `savings_ratio` crosses its
    /// internal threshold (currently 0.20 of file size).
    pub should_use_delta: bool,
}

pub trait DeltaEngineAdapter: Send + Sync {
    fn compute_block_size(&self, file_size: u64) -> usize;

    fn build_signatures(
        &self,
        destination_data: &[u8],
        block_size: usize,
    ) -> Vec<EngineSignatureBlock>;

    fn compute_delta(
        &self,
        source_data: &[u8],
        destination_signatures: &[EngineSignatureBlock],
        block_size: usize,
    ) -> EngineDeltaPlan;

    /// CLAUDE-AV-B3-15: wire-aware twin of [`Self::compute_delta`].
    /// Real-wire sessions pass the negotiated block-strong algo + seed
    /// so truncated `sig.strong` prefixes are compared correctly.
    ///
    /// Default: ignore `strong_algo` and call [`Self::compute_delta`].
    /// Mock adapters that return canned plans keep working without
    /// override; [`CurrentDeltaSyncBridge`] overrides to honour the algo.
    fn compute_delta_for_wire(
        &self,
        source_data: &[u8],
        destination_signatures: &[EngineSignatureBlock],
        block_size: usize,
        strong_algo: BlockStrongAlgo,
    ) -> EngineDeltaPlan {
        let _ = strong_algo;
        self.compute_delta(source_data, destination_signatures, block_size)
    }

    /// Reconstruct a file from the destination data and a delta instruction
    /// stream. Used by the download-with-engine driver path. `block_size` is
    /// the block size the signatures were computed with.
    ///
    /// Returns the raw underlying engine error as a string: the driver wraps
    /// it into a typed `AerorsyncError::InvalidFrame` before returning to
    /// callers.
    fn apply_delta(
        &self,
        destination_data: &[u8],
        ops: &[EngineDeltaOp],
        block_size: usize,
    ) -> Result<Vec<u8>, String>;
}

/// The production bridge: delegates every call to `crate::aerorsync::delta_engine`.
#[derive(Debug, Default)]
pub struct CurrentDeltaSyncBridge;

impl CurrentDeltaSyncBridge {
    pub fn new() -> Self {
        Self
    }
}

impl DeltaEngineAdapter for CurrentDeltaSyncBridge {
    fn compute_block_size(&self, file_size: u64) -> usize {
        delta_engine::compute_block_size(file_size)
    }

    fn build_signatures(
        &self,
        destination_data: &[u8],
        block_size: usize,
    ) -> Vec<EngineSignatureBlock> {
        let table = delta_engine::compute_signatures(destination_data, block_size);
        table.signatures.into_iter().map(Into::into).collect()
    }

    fn compute_delta(
        &self,
        source_data: &[u8],
        destination_signatures: &[EngineSignatureBlock],
        block_size: usize,
    ) -> EngineDeltaPlan {
        if destination_signatures.iter().any(|sig| sig.strong_len < 32) {
            // CLAUDE-AV-B3-15: truncated wire strong bytes are NOT SHA-256
            // prefixes. Seed-less callers default to xxh128 seed 0.
            // Session-aware code should call `compute_delta_for_wire`.
            return plan_delta_with_strong_algo(
                source_data,
                destination_signatures.to_vec(),
                block_size,
                BlockStrongAlgo::Xxh128 { seed: 0 },
            );
        }

        // Reconstruct the engine's SignatureTable from the engine-form input.
        // `file_size` is recovered as the sum of per-block lengths: which is
        // exact because `delta_engine::compute_signatures` always produces full
        // `block_size` blocks except for a possibly shorter tail.
        let signatures: Vec<delta_engine::BlockSignature> = destination_signatures
            .iter()
            .map(delta_engine::BlockSignature::from)
            .collect();
        let file_size: u64 = destination_signatures
            .iter()
            .map(|s| s.block_len as u64)
            .sum();
        let table = delta_engine::SignatureTable {
            block_size,
            file_size,
            signatures,
        };
        let (ops, result) = delta_engine::compute_delta(source_data, &table);
        EngineDeltaPlan {
            ops: ops.into_iter().map(Into::into).collect(),
            copy_blocks: result.copy_blocks,
            literal_bytes: result.literal_bytes,
            total_delta_bytes: result.total_delta_bytes,
            savings_ratio: result.savings_ratio,
            should_use_delta: result.should_use_delta,
        }
    }

    fn compute_delta_for_wire(
        &self,
        source_data: &[u8],
        destination_signatures: &[EngineSignatureBlock],
        block_size: usize,
        strong_algo: BlockStrongAlgo,
    ) -> EngineDeltaPlan {
        // CLAUDE-AV-B3-15: honour the session's block-strong algo+seed.
        if destination_signatures.iter().any(|sig| sig.strong_len < 32) {
            return plan_delta_with_strong_algo(
                source_data,
                destination_signatures.to_vec(),
                block_size,
                strong_algo,
            );
        }
        self.compute_delta(source_data, destination_signatures, block_size)
    }

    fn apply_delta(
        &self,
        destination_data: &[u8],
        ops: &[EngineDeltaOp],
        block_size: usize,
    ) -> Result<Vec<u8>, String> {
        // Convert prototype ops back to engine ops, then delegate.
        let wire_ops: Vec<delta_engine::DeltaOp> = ops
            .iter()
            .cloned()
            .map(|op| match op {
                EngineDeltaOp::CopyBlock(i) => delta_engine::DeltaOp::CopyBlock(i),
                EngineDeltaOp::Literal(b) => delta_engine::DeltaOp::Literal(b),
            })
            .collect();
        delta_engine::apply_delta(destination_data, &wire_ops, block_size)
    }
}

// --- W1.1: streaming delta plan producer ---------------------------------
//
// `DeltaPlanProducer` is the chunk-fed counterpart of `compute_delta`. The
// bulk planner (`delta_engine::compute_delta`) requires the full source slice
// in memory; the producer accepts the source as a sequence of contiguous
// chunks and emits `EngineDeltaOp`s incrementally. This is the foundational
// piece of P3-T01 W1: removing the 256 MiB in-memory cap on the upload side
// requires a planner that does not materialise the source as a single Vec.
//
// Invariant: for any source slice S and any chunking strategy,
// `RollingDeltaPlanProducer` driven over S produces the exact same sequence
// of ops as `delta_engine::compute_delta(S, ...)`. Pinned by
// `producer_streaming_matches_bulk_*` tests below.

/// Aggregate counters accumulated by a `DeltaPlanProducer`. Mirrors the
/// fields of `delta_engine::DeltaResult` that downstream consumers actually
/// read (copy_blocks, literal_bytes), plus a running `source_bytes_consumed`
/// for progress UX.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineDeltaStats {
    pub copy_blocks: u32,
    pub literal_bytes: u64,
    pub source_bytes_consumed: u64,
}

/// Chunk-fed delta planner. The caller drives source bytes through
/// `drive_chunk` in arbitrary contiguous slices, then calls `finalize`
/// exactly once to drain residual literal bytes. Successive calls after
/// `finalize` are a no-op (idempotent).
pub trait DeltaPlanProducer: Send {
    /// Drive one source chunk through the planner. Emits zero or more ops
    /// into `out`. Calls MUST receive logically contiguous bytes: i.e.
    /// the concatenation of all chunks across `drive_chunk` invocations
    /// must equal the original source slice.
    fn drive_chunk(&mut self, chunk: &[u8], out: &mut Vec<EngineDeltaOp>);

    /// Drain residual ops at end of source. Must be called exactly once.
    /// Output is appended to `out`.
    fn finalize(&mut self, out: &mut Vec<EngineDeltaOp>);

    /// Aggregate stats accumulated so far.
    fn stats(&self) -> &EngineDeltaStats;
}

/// Says quickly that a rolling checksum belongs to no block of the signature.
///
/// Where the source has changed, the planner asks about every byte offset and
/// almost every answer is no. The filter gives that answer from one bit, in a
/// table small enough for the processor's first caches, instead of hashing the
/// checksum for a `HashMap` lookup. "Maybe" sends the caller to the map, which
/// alone decides, so the filter can cost time but never a match.
///
/// The table grows with the signature, between 8 and 16 bits per block and
/// never under 8 KiB, so that at most about one absent checksum in eight gets
/// through whatever the file size.
struct RollingFilter {
    bits: Box<[u64]>,
    /// Bits of the hash to drop, so that the rest index `bits`.
    shift: u32,
}

impl RollingFilter {
    const MIN_INDEX_BITS: u32 = 16;

    fn new(checksums: impl ExactSizeIterator<Item = u32>) -> Self {
        let wanted = checksums.len().saturating_mul(8).max(1);
        // At most 32: the index is taken from a 32-bit hash.
        let index_bits =
            (usize::BITS - (wanted - 1).leading_zeros()).clamp(Self::MIN_INDEX_BITS, u32::BITS);
        let mut filter = Self {
            bits: vec![0u64; 1usize << (index_bits - 6)].into_boxed_slice(),
            shift: u32::BITS - index_bits,
        };
        for checksum in checksums {
            let bit = filter.bit(checksum);
            filter.bits[bit / 64] |= 1 << (bit % 64);
        }
        filter
    }

    /// The top bits of a multiplicative hash. The checksum cannot index the
    /// table directly: its low half is a plain byte sum, which on text falls
    /// in a narrow range.
    #[inline]
    fn bit(&self, checksum: u32) -> usize {
        (checksum.wrapping_mul(0x9e37_79b1) >> self.shift) as usize
    }

    #[inline]
    fn may_contain(&self, checksum: u32) -> bool {
        let bit = self.bit(checksum);
        (self.bits[bit / 64] >> (bit % 64)) & 1 == 1
    }
}

/// `DeltaPlanProducer` impl backed by the same rolling-Adler32 + SHA-256
/// algorithm `delta_engine::compute_delta` uses, but driven incrementally.
///
/// State machine:
/// - `source_buf` holds the sliding window of bytes not yet drained: at
///   any point, `source_buf[..pos]` are bytes already classified
///   (literal-buffered or part of an emitted CopyBlock), `source_buf[pos..]`
///   are pending. `drive_chunk` drains `..pos` at the end so the buffer
///   stays bounded by ~`block_size` (rolling window) plus any in-flight
///   chunk tail.
/// - `rolling` is `Some` when the window at `pos` has been initialised;
///   it is dropped after a CopyBlock match (pos jumps forward by
///   block_size, the next window is fresh) and re-initialised lazily.
/// - `literal_buf` accumulates unmatched bytes one by one, flushed as a
///   single `EngineDeltaOp::Literal` immediately before each `CopyBlock`
///   and again at `finalize`.
///
/// Memory footprint: `O(block_size + literal_run_length)`. The literal run
/// is unbounded for sources that never match: same as the bulk planner;
/// callers that need a hard ceiling enforce it externally (see
/// `PLAN_WINDOW_MAX_BYTES` in `delta_transport_impl`).
pub struct RollingDeltaPlanProducer {
    block_size: usize,
    signatures: Vec<EngineSignatureBlock>,
    lookup: HashMap<u32, Vec<usize>>,
    /// Asked before `lookup`, built from the same checksums.
    filter: RollingFilter,
    /// CLAUDE-AV-B3-15: how to recompute the block strong for confirmation.
    strong_algo: BlockStrongAlgo,
    source_buf: Vec<u8>,
    pos: usize,
    rolling: Option<RollingChecksum>,
    literal_buf: Vec<u8>,
    stats: EngineDeltaStats,
    /// Tracks whether the producer has emitted any op yet. Needed to
    /// match the bulk planner's quirk of emitting a single `Literal(empty)`
    /// for an empty source: see the `source_data.len() < block_size`
    /// short-circuit in `delta_engine::compute_delta`.
    has_emitted: bool,
    finalized: bool,
}

impl RollingDeltaPlanProducer {
    /// Build a producer from a known block size + destination signatures.
    /// Uses [`BlockStrongAlgo::Sha256`] (engine-native). For wire-truncated
    /// signatures, call [`Self::with_strong_algo`] with the negotiated
    /// block algo + seed (CLAUDE-AV-B3-15).
    pub fn new(block_size: usize, signatures: Vec<EngineSignatureBlock>) -> Self {
        Self::with_strong_algo(block_size, signatures, BlockStrongAlgo::Sha256)
    }

    /// CLAUDE-AV-B3-15: producer that confirms rolling hits with the
    /// given block-strong algorithm (must match how `sig.strong` was
    /// produced on the wire or by the engine).
    pub fn with_strong_algo(
        block_size: usize,
        signatures: Vec<EngineSignatureBlock>,
        strong_algo: BlockStrongAlgo,
    ) -> Self {
        let mut lookup: HashMap<u32, Vec<usize>> = HashMap::new();
        for (i, sig) in signatures.iter().enumerate() {
            lookup.entry(sig.rolling).or_default().push(i);
        }
        let filter = RollingFilter::new(lookup.keys().copied());
        Self {
            block_size,
            signatures,
            lookup,
            filter,
            strong_algo,
            source_buf: Vec::new(),
            pos: 0,
            rolling: None,
            literal_buf: Vec::new(),
            stats: EngineDeltaStats::default(),
            has_emitted: false,
            finalized: false,
        }
    }

    fn flush_literal(&mut self, out: &mut Vec<EngineDeltaOp>) {
        if !self.literal_buf.is_empty() {
            self.stats.literal_bytes += self.literal_buf.len() as u64;
            let literal = std::mem::take(&mut self.literal_buf);
            out.push(EngineDeltaOp::Literal(literal));
            self.has_emitted = true;
        }
    }

    /// Bound an incremental caller's unmatched literal run without changing
    /// rolling-window state. Splitting a literal at an arbitrary boundary is
    /// delta-equivalent: the receiver concatenates adjacent literals, while
    /// the producer can continue matching across the same source window.
    ///
    /// The default producer never calls this itself so bulk/parity users keep
    /// their historical op boundaries. The native upload wire path calls it
    /// after each source slab to prevent a no-match baseline from retaining
    /// the complete file in `literal_buf`.
    pub(crate) fn flush_pending_literal(&mut self, out: &mut Vec<EngineDeltaOp>) {
        self.flush_literal(out);
    }

    /// Linear scan over candidates with matching rolling checksum. Returns
    /// the signature index (not the block index) of the first hit.
    ///
    /// CLAUDE-AV-B3-15: always compare the first `strong_len` bytes of the
    /// recomputed block strong against `sig.strong`. The previous short-
    /// circuit `strong_len < 32 || ...` accepted ANY rolling hit when the
    /// wire carried a truncated digest (s2length=2), which is the weak-
    /// hash false-match vector demoted (not fixed) by the whole-file
    /// trailer verify. Do NOT compare SHA-256 prefixes to wire xxh128
    /// prefixes: they are different algorithms.
    fn find_match(&self, rolling_val: u32) -> Option<usize> {
        if !self.filter.may_contain(rolling_val) {
            return None;
        }
        let candidates = self.lookup.get(&rolling_val)?;
        // Unknown algo: refuse confirmation rather than rolling-only.
        if matches!(self.strong_algo, BlockStrongAlgo::Unknown) {
            return None;
        }
        let window = &self.source_buf[self.pos..self.pos + self.block_size];
        let computed = self.strong_algo.digest(window);
        candidates
            .iter()
            .find(|&&idx| {
                let sig = &self.signatures[idx];
                let n = (sig.strong_len as usize).min(32);
                // Empty strong: no confirmation (do not fall back to
                // rolling-only; that reopens the false-match path).
                n > 0 && sig.strong[..n] == computed[..n]
            })
            .copied()
    }
}

impl DeltaPlanProducer for RollingDeltaPlanProducer {
    fn drive_chunk(&mut self, chunk: &[u8], out: &mut Vec<EngineDeltaOp>) {
        if self.finalized || chunk.is_empty() {
            return;
        }
        self.source_buf.extend_from_slice(chunk);
        self.stats.source_bytes_consumed += chunk.len() as u64;

        loop {
            // Lazily initialise the rolling window after a match (or at
            // the very start). Bail out if there are not enough bytes
            // for a full block_size window: wait for the next chunk.
            if self.rolling.is_none() {
                if self.source_buf.len() - self.pos >= self.block_size {
                    let window = &self.source_buf[self.pos..self.pos + self.block_size];
                    self.rolling = Some(RollingChecksum::new(window));
                } else {
                    break;
                }
            }

            let rolling_val = self
                .rolling
                .as_ref()
                .expect("rolling initialised above")
                .value();

            if let Some(sig_idx) = self.find_match(rolling_val) {
                self.flush_literal(out);
                let copy_idx = self.signatures[sig_idx].index;
                out.push(EngineDeltaOp::CopyBlock(copy_idx));
                self.stats.copy_blocks += 1;
                self.has_emitted = true;
                self.pos += self.block_size;
                self.rolling = None;
                continue;
            }

            // No match: to roll forward by 1 we need both `pos`
            // (byte to drop) and `pos + block_size` (byte to add) in the
            // buffer. If the +block_size byte is missing, wait for more.
            if self.source_buf.len() - self.pos < self.block_size + 1 {
                break;
            }
            let old_byte = self.source_buf[self.pos];
            let new_byte = self.source_buf[self.pos + self.block_size];
            self.literal_buf.push(old_byte);
            self.rolling
                .as_mut()
                .expect("rolling initialised above")
                .roll(old_byte, new_byte);
            self.pos += 1;
        }

        if self.pos > 0 {
            self.source_buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    fn finalize(&mut self, out: &mut Vec<EngineDeltaOp>) {
        if self.finalized {
            return;
        }
        // Tail bytes that never reached a full block_size window survive
        // in `source_buf`: bulk semantics emit them as the trailing
        // literal.
        if self.source_buf.len() > self.pos {
            self.literal_buf
                .extend_from_slice(&self.source_buf[self.pos..]);
        }
        self.flush_literal(out);
        // Bulk-planner parity: an entirely empty source produces a single
        // `Literal(empty)` (see `compute_delta` short-circuit). Match it
        // so `streaming_ops == bulk_ops` holds bit-for-bit.
        if !self.has_emitted && self.stats.source_bytes_consumed == 0 {
            out.push(EngineDeltaOp::Literal(Vec::new()));
            self.has_emitted = true;
        }
        self.source_buf.clear();
        self.pos = 0;
        self.rolling = None;
        self.finalized = true;
    }

    fn stats(&self) -> &EngineDeltaStats {
        &self.stats
    }
}

// --- W2.1: streaming download baseline source ----------------------------
//
// `BaselineSource` is the random-access read counterpart of the streaming
// upload producer (`DeltaPlanProducer`). Where the producer turns a chunk
// stream of *source* bytes into delta ops, the baseline source feeds the
// download-side `apply_delta_streaming` (W2.2) the *destination* bytes
// referenced by `EngineDeltaOp::CopyBlock(idx)` without ever materialising
// the destination as a single `Vec<u8>`.
//
// Why a trait: in-memory tests (`MemoryBaseline`) and live downloads
// (`FileBaseline` over `tokio::fs::File`) share the same caller: the
// streaming `apply_delta`: but differ in storage. The trait is the seam
// that lets unit tests pin parity with the bulk `apply_delta` byte-for-byte
// while production code reads from a file handle without buffering.
//
// Memory bound: `O(read_block_size)` for the returned `Vec<u8>` plus the
// implementation's own state (a single `tokio::fs::File` handle for
// `FileBaseline`, a `Vec<u8>` for `MemoryBaseline`). No dependence on the
// total baseline length once the source is opened.
//
// Semantic alignment with `delta_engine::apply_delta`: a `CopyBlock(idx)` in
// the bulk path slices `dest_data[idx*block_size .. min((idx+1)*block_size,
// dest_data.len())]`. `BaselineSource::read_block(idx, block_size)` returns
// the same range. The tail block (when `len % block_size != 0`) returns a
// `Vec<u8>` shorter than `block_size`. Out-of-range reads (`idx*block_size
// > len()`) error out: the caller is expected to skip them, mirroring the
// bulk path's `if offset >= dest_data.len() { return Err(...) }`.

/// Random-access read interface over the download-side baseline. Used by
/// `apply_delta_streaming` (W2.2) to satisfy `EngineDeltaOp::CopyBlock(idx)`
/// without holding the entire baseline in memory.
#[async_trait]
pub trait BaselineSource: Send {
    /// Total length of the baseline in bytes. Stable for the lifetime of
    /// the source.
    fn len(&self) -> u64;

    /// `true` iff `len() == 0`.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Random-access read of the block at `block_idx` assuming a stride of
    /// `block_size` bytes per block. Returns up to `block_size` bytes; the
    /// returned `Vec<u8>` is shorter than `block_size` for the tail block
    /// when the baseline length is not a multiple of `block_size`.
    ///
    /// Errors:
    /// - `InvalidInput` if `block_idx as u64 * block_size as u64` strictly
    ///   exceeds `len()`. (Equality is allowed and yields an empty `Vec`.)
    /// - `InvalidInput` if `block_size == 0` and `block_idx > 0` (offset
    ///   computation would alias to zero).
    /// - I/O error from the underlying source on read failure.
    ///
    /// Wire alignment: the returned bytes are byte-identical to
    /// `delta_engine::apply_delta`'s `dest_data[offset..end]` slice. Pinned
    /// by the W2.1 unit tests.
    async fn read_block(&mut self, block_idx: u32, block_size: u32) -> std::io::Result<Vec<u8>>;
}

/// Compute the `(offset, len)` pair for `read_block(block_idx, block_size)`
/// against a baseline of length `total_len`. Shared between the file-backed
/// and in-memory implementations so the slicing semantics never drift.
///
/// Returns `Ok((offset, len))` on success. `len` may be zero (block_size 0,
/// or offset == total_len for a probe at the boundary). Errors as documented
/// on `BaselineSource::read_block`.
fn baseline_block_bounds(
    block_idx: u32,
    block_size: u32,
    total_len: u64,
) -> std::io::Result<(u64, usize)> {
    if block_size == 0 {
        if block_idx == 0 {
            return Ok((0, 0));
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("BaselineSource::read_block: block_size == 0 with block_idx {block_idx} > 0"),
        ));
    }
    let offset = block_idx as u64 * block_size as u64;
    if offset > total_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "BaselineSource::read_block: offset {offset} > baseline len {total_len} \
                 (block_idx={block_idx}, block_size={block_size})"
            ),
        ));
    }
    let end = (offset + block_size as u64).min(total_len);
    let len = (end - offset) as usize;
    Ok((offset, len))
}

/// `BaselineSource` backed by a `tokio::fs::File` opened in read-only mode.
/// The file handle is held open for the lifetime of the source.
///
/// Blocks read one after the other, as the signature pass and a long run of
/// copies ask for them, come from one read of [`BASELINE_READ_AHEAD`] bytes.
/// A block out of that order is read alone. A byte leaves the read-ahead when
/// it is served, so asking for a block again reads the file again: what the
/// signature pass read never stands in for what the file holds at the copy.
/// Within one read-ahead a block is what the file held when it was read, as
/// in rsync's own 256 KiB map window: a file changed or cut meanwhile shows
/// from the next read on. The whole-file checksum decides about the result.
pub struct FileBaseline {
    file: tokio::fs::File,
    len: u64,
    path: PathBuf,
    /// Bytes read and not served yet: `ahead[ahead_pos..]` starts at `next`.
    ahead: Vec<u8>,
    ahead_pos: usize,
    /// Offset after the last byte served: where a sequential read goes on.
    next: u64,
    /// Offset of the descriptor when known; `None` seeks before the read. An
    /// interrupted or failed read leaves it `None`.
    file_pos: Option<u64>,
    #[cfg(test)]
    file_reads: usize,
}

/// How much [`FileBaseline`] reads at a time while the blocks are asked in
/// order: a few dozen blocks, and little memory per open basis.
const BASELINE_READ_AHEAD: usize = 256 * 1024;

impl FileBaseline {
    /// Open `path` for read and snapshot its length via `metadata`. The
    /// returned source is positioned arbitrarily: `read_block` seeks when
    /// the block does not follow the last one, so out-of-order reads are
    /// safe.
    pub async fn open(path: &Path) -> std::io::Result<Self> {
        let file = tokio::fs::File::open(path).await?;
        let metadata = file.metadata().await?;
        Ok(Self::from_file(file, metadata.len(), path.to_path_buf()))
    }

    /// A source over an already open file of `len` bytes, such as the
    /// descriptor a tree basis was signed through; `path` is diagnostic
    /// only.
    pub(crate) fn from_file(file: tokio::fs::File, len: u64, path: PathBuf) -> Self {
        Self {
            file,
            len,
            path,
            ahead: Vec::new(),
            ahead_pos: 0,
            next: 0,
            file_pos: None,
            #[cfg(test)]
            file_reads: 0,
        }
    }

    /// Fill the read-ahead from `offset` with up to `want` bytes, fewer only
    /// when the file ends first.
    async fn fill(&mut self, offset: u64, want: usize) -> std::io::Result<()> {
        #[cfg(test)]
        {
            self.file_reads += 1;
        }
        // Taken out while the read runs: one that fails, or is dropped
        // half-way, leaves nothing to serve.
        let mut ahead = std::mem::take(&mut self.ahead);
        ahead.clear();
        self.ahead_pos = 0;
        if self.file_pos.take() != Some(offset) {
            self.file.seek(SeekFrom::Start(offset)).await?;
        }
        ahead.reserve_exact(want);
        let read = (&mut self.file)
            .take(want as u64)
            .read_to_end(&mut ahead)
            .await?;
        self.ahead = ahead;
        self.file_pos = Some(offset + read as u64);
        Ok(())
    }

    /// Path the source was opened from. Diagnostic only: the source does
    /// not re-open this path on retry.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[async_trait]
impl BaselineSource for FileBaseline {
    fn len(&self) -> u64 {
        self.len
    }

    async fn read_block(&mut self, block_idx: u32, block_size: u32) -> std::io::Result<Vec<u8>> {
        let (offset, len) = baseline_block_bounds(block_idx, block_size, self.len)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let sequential = offset == self.next;
        if !sequential || self.ahead.len() - self.ahead_pos < len {
            let left = usize::try_from(self.len - offset).unwrap_or(usize::MAX);
            let want = if sequential {
                // Whole blocks, so the next read starts where this one ends.
                let blocks = (BASELINE_READ_AHEAD / len).max(1);
                (blocks * len).min(left)
            } else {
                len
            };
            self.fill(offset, want).await?;
        }
        let end = self.ahead_pos + len;
        let Some(block) = self.ahead.get(self.ahead_pos..end).map(<[u8]>::to_vec) else {
            // The file is shorter than when it was opened.
            self.ahead = Vec::new();
            self.ahead_pos = 0;
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        };
        self.ahead_pos = end;
        self.next = offset + len as u64;
        if self.ahead_pos == self.ahead.len() && self.next == self.len {
            // The pass is over: an idle source keeps no buffer.
            self.ahead = Vec::new();
            self.ahead_pos = 0;
        }
        Ok(block)
    }
}

/// `BaselineSource` over an in-memory byte slice, for callers that
/// already hold the whole baseline (the bulk download path and tests).
/// Read semantics are identical to [`MemoryBaseline`]; the difference is
/// that no `Vec<u8>` copy is made.
///
/// Length is read through `<[u8]>::len` on purpose: a plain `self.len()`
/// here resolves to THIS trait method (the impl target is `&[u8]`
/// itself), which would recurse forever.
#[async_trait]
impl BaselineSource for &[u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }

    async fn read_block(&mut self, block_idx: u32, block_size: u32) -> std::io::Result<Vec<u8>> {
        let total_len = <[u8]>::len(*self) as u64;
        let (offset, len) = baseline_block_bounds(block_idx, block_size, total_len)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let start = offset as usize;
        Ok((*self)[start..start + len].to_vec())
    }
}

/// `BaselineSource` backed by an in-memory byte buffer. Intended for unit
/// tests that need to pin parity with `delta_engine::apply_delta` without
/// touching the filesystem; can also serve as a small-file fast path if
/// callers ever need it (no current production user).
pub struct MemoryBaseline {
    data: Vec<u8>,
}

impl MemoryBaseline {
    pub fn new(data: Vec<u8>) -> Self {
        Self { data }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }
}

#[async_trait]
impl BaselineSource for MemoryBaseline {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    async fn read_block(&mut self, block_idx: u32, block_size: u32) -> std::io::Result<Vec<u8>> {
        let (offset, len) = baseline_block_bounds(block_idx, block_size, self.len())?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let start = offset as usize;
        Ok(self.data[start..start + len].to_vec())
    }
}

// --- Y-RSC.5: streaming build_signatures --------------------------------
//
// Free function (not a trait method), same rationale as
// `apply_delta_streaming`: there is one correct implementation (walk
// `BaselineSource::read_block` with the same Adler-32 + SHA-256
// primitives as `delta_engine::compute_signatures`), and forcing every
// mock adapter to re-implement it would only create drift.
//
// Wire path note: `AerorsyncDriver::send_signature_phase_from_baseline`
// does a *single* pass over the baseline (rolling + negotiated wire
// strong in one `read_block` each) and does not call this free function,
// so large downloads do not pay for a second baseline scan. This helper
// exists for parity tests, classic-engine consumers, and any future
// caller that needs engine-form signatures without bulk RAM.

/// Streaming twin of [`DeltaEngineAdapter::build_signatures`].
///
/// Reads the baseline via [`BaselineSource::read_block`] so peak RAM is
/// `O(block_size)`. Output is byte-identical to
/// `CurrentDeltaSyncBridge::build_signatures(full_bytes, block_size)` for
/// the same content (pinned by `build_signatures_streaming_matches_bulk`).
///
/// `block_size` must be greater than zero when the baseline is non-empty.
/// An empty baseline yields an empty `Vec`.
pub async fn build_signatures_streaming(
    baseline: &mut dyn BaselineSource,
    block_size: usize,
) -> std::io::Result<Vec<EngineSignatureBlock>> {
    let file_len = baseline.len();
    if file_len == 0 {
        return Ok(Vec::new());
    }
    if block_size == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "build_signatures_streaming: block_size must be > 0 for a non-empty baseline",
        ));
    }

    let n_blocks = file_len.div_ceil(block_size as u64) as u32;
    let mut out = Vec::with_capacity(n_blocks as usize);
    for index in 0..n_blocks {
        let block = baseline.read_block(index, block_size as u32).await?;
        let rolling = delta_engine::RollingChecksum::new(&block);
        let strong = delta_engine::strong_hash(&block);
        out.push(EngineSignatureBlock {
            index,
            rolling: rolling.value(),
            strong,
            strong_len: 32,
            block_len: block.len() as u32,
        });
    }
    Ok(out)
}

// --- W2.2: streaming download apply_delta -------------------------------
//
// `apply_delta_streaming` is the chunk-driven counterpart of
// `delta_engine::apply_delta` (and of the trait method on `DeltaEngineAdapter`).
// Where the bulk path returns the reconstructed file as a single
// `Vec<u8>`, the streaming path takes a `BaselineSource` (W2.1) for the
// destination side and an `AsyncWrite` sink, and writes the reconstructed
// bytes directly to the sink as ops are consumed.
//
// Why a free function (not a trait method): `DeltaEngineAdapter` exists
// to abstract the *production* of delta plans (`compute_delta`,
// `build_signatures`). `apply_delta_streaming` is a *consumer* of an
// already-produced plan: it does not depend on `delta_engine` internals
// at all, only on the `EngineDeltaOp` enum + the W2.1 baseline trait.
// Putting it on the trait would force every adapter impl (including
// future ones) to re-implement what is in fact a single, generic loop.
//
// Wire-parity invariant pinned by `streaming_apply_delta_*` tests below:
// for any (`baseline`, `ops`, `block_size`), the bytes written by
// `apply_delta_streaming` are byte-identical to the bytes returned by
// `delta_engine::apply_delta(baseline_as_slice, ops, block_size)`. Holds
// because:
//
// - `Literal(bytes)` writes `bytes` verbatim: same as the bulk path.
// - `CopyBlock(idx)` writes `baseline.read_block(idx, block_size)`,
//   pinned in W2.1 to equal `dest_data[offset..end]`: same slice the
//   bulk path produces.
//
// Memory bound: `O(max literal size) + O(block_size)` for the
// `read_block` allocation, plus `APPLY_WRITE_BYTES`. No accumulation of
// the reconstructed file in memory.

/// Streaming-write counterpart of `delta_engine::apply_delta`. Consumes the
/// op stream sequentially, reading destination blocks from `baseline`
/// (typically a `FileBaseline`) and writing reconstructed bytes to
/// `writer` (typically a `StreamingAtomicWriter`, W2.3).
///
/// Small pieces are written together ([`APPLY_WRITE_BYTES`]); by the time
/// the call returns `Ok` every byte has gone to `writer`.
///
/// Returns the total number of bytes written. Errors propagate from the
/// baseline (`InvalidInput` for out-of-range `CopyBlock(idx)`, I/O for
/// read failures) and from the writer (`io::Error` for write failures).
///
/// `block_size` is the stride the signatures were built with: must
/// match the `block_size` recorded on the wire. Bulk-parity-pinned by
/// the W2.2 tests.
pub async fn apply_delta_streaming<I, W>(
    baseline: &mut dyn BaselineSource,
    ops: I,
    block_size: usize,
    writer: &mut W,
) -> std::io::Result<u64>
where
    I: IntoIterator<Item = EngineDeltaOp>,
    I::IntoIter: Send,
    W: AsyncWrite + Send + Unpin + ?Sized,
{
    if block_size > u32::MAX as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "apply_delta_streaming: block_size {block_size} exceeds u32::MAX; \
                 cannot address baseline blocks at this stride"
            ),
        ));
    }
    let block_size_u32 = block_size as u32;
    let mut bytes_written: u64 = 0;
    let mut pending: Vec<u8> = Vec::new();
    for op in ops {
        let piece = match op {
            EngineDeltaOp::Literal(bytes) => bytes,
            EngineDeltaOp::CopyBlock(idx) => match baseline.read_block(idx, block_size_u32).await {
                Ok(block) => block,
                Err(e) => {
                    // What came before the failure is still written.
                    writer.write_all(&pending).await?;
                    return Err(e);
                }
            },
        };
        bytes_written += piece.len() as u64;
        if pending.is_empty() {
            pending = piece;
        } else {
            pending.extend_from_slice(&piece);
        }
        if pending.len() >= APPLY_WRITE_BYTES {
            writer.write_all(&pending).await?;
            pending.clear();
        }
    }
    if !pending.is_empty() {
        writer.write_all(&pending).await?;
    }
    Ok(bytes_written)
}

/// How much rebuilt data [`apply_delta_streaming`] collects before it
/// writes. A block is at most 8 KiB for most files, and each write to a
/// tokio file is a trip to the blocking pool.
const APPLY_WRITE_BYTES: usize = 256 * 1024;

#[cfg(test)]
mod apply_delta_streaming_tests {
    use super::*;
    use crate::aerorsync::delta_engine::{compute_delta, compute_signatures};

    fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
        // Mixing seed into the position so different fixtures don't collide
        // even at identical lengths. Same multiplier family as the producer
        // pseudo-random fixture for visual continuity.
        (0..len)
            .map(|i| (((i as u64).wrapping_mul(2654435761).wrapping_add(seed)) & 0xFF) as u8)
            .collect()
    }

    fn engine_sigs_from_dest(dest: &[u8], block_size: usize) -> Vec<EngineSignatureBlock> {
        let table = compute_signatures(dest, block_size);
        table.signatures.into_iter().map(Into::into).collect()
    }

    fn engine_ops_from_bulk(source: &[u8], dest: &[u8], block_size: usize) -> Vec<EngineDeltaOp> {
        let table = compute_signatures(dest, block_size);
        let (ops, _) = compute_delta(source, &table);
        ops.into_iter().map(Into::into).collect()
    }

    fn bulk_apply(dest: &[u8], ops: &[EngineDeltaOp], block_size: usize) -> Vec<u8> {
        let bridge = CurrentDeltaSyncBridge::new();
        bridge
            .apply_delta(dest, ops, block_size)
            .expect("bulk apply_delta must succeed on parity fixture")
    }

    /// Drive `apply_delta_streaming` with `MemoryBaseline` and collect the
    /// output into a `Vec<u8>`. Returns `(reconstructed, bytes_written)`.
    async fn run_streaming(
        dest: &[u8],
        ops: Vec<EngineDeltaOp>,
        block_size: usize,
    ) -> (Vec<u8>, u64) {
        let mut baseline = MemoryBaseline::new(dest.to_vec());
        let mut sink: Vec<u8> = Vec::new();
        let written = apply_delta_streaming(&mut baseline, ops, block_size, &mut sink)
            .await
            .expect("streaming apply must succeed on parity fixture");
        (sink, written)
    }

    /// Y-RSC.5: `build_signatures_streaming` must be byte-identical to
    /// bulk `CurrentDeltaSyncBridge::build_signatures` for the same
    /// content. Identical engine signatures => identical wire rolling
    /// fields on the production single-pass path.
    #[tokio::test]
    async fn build_signatures_streaming_matches_bulk() {
        let bridge = CurrentDeltaSyncBridge::new();
        let cases: Vec<(Vec<u8>, usize)> = vec![
            (Vec::new(), 512),
            (vec![0xABu8; 100], 512),
            (vec![0x11u8; 4096], 512),
            (vec![0x5Au8; 3 * 512 + 17], 512),
            (deterministic_bytes(64 * 1024 + 333, 0x51C), 1024),
        ];
        for (data, block_size) in cases {
            let bulk = bridge.build_signatures(&data, block_size);
            let mut baseline = MemoryBaseline::new(data.clone());
            let streaming = build_signatures_streaming(&mut baseline, block_size)
                .await
                .expect("streaming signatures must succeed");
            assert_eq!(
                streaming,
                bulk,
                "streaming signatures must match bulk for len={} block_size={}",
                data.len(),
                block_size
            );
        }
    }

    /// Parse `VmHWM` (peak resident set) from `/proc/self/status`, in bytes.
    fn read_vmhwm_bytes() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb.saturating_mul(1024));
            }
        }
        None
    }

    /// Y-RSC.5 acceptance: stream signatures over a 4 GiB *sparse*
    /// baseline without the process peak RSS growing by more than
    /// 128 MiB. A bulk `fs::read` of the same file would push growth by
    /// ~4 GiB and fail this gate immediately.
    ///
    /// Ignored by default (disk + wall-clock: walks 524288 blocks of 8
    /// KiB). Run with:
    /// `cargo test --features aerorsync --lib \
    ///   aerorsync::engine_adapter::apply_delta_streaming_tests::build_signatures_streaming_rss_under_128mib_on_4gib_sparse \
    ///   -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "Y-RSC.5 RSS acceptance: 4 GiB sparse baseline, peak VmHWM growth < 128 MiB"]
    async fn build_signatures_streaming_rss_under_128mib_on_4gib_sparse() {
        const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
        const BLOCK: usize = 8192; // MAX_BLOCK_SIZE for large files
        const LIMIT: u64 = 128 * 1024 * 1024;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sparse-4gib.bin");
        {
            let f = std::fs::File::create(&path).expect("create sparse");
            f.set_len(FOUR_GIB).expect("set_len 4 GiB sparse");
        }

        let hwm_before = read_vmhwm_bytes().expect("VmHWM readable on Linux");
        let mut baseline = FileBaseline::open(&path)
            .await
            .expect("open sparse baseline");
        assert_eq!(baseline.len(), FOUR_GIB);

        let sigs = build_signatures_streaming(&mut baseline, BLOCK)
            .await
            .expect("streaming signatures over 4 GiB sparse");
        let expected_blocks = (FOUR_GIB / BLOCK as u64) as usize;
        assert_eq!(
            sigs.len(),
            expected_blocks,
            "signature count for 4 GiB / 8 KiB"
        );
        assert_eq!(sigs[0].block_len, BLOCK as u32);
        assert_eq!(sigs[expected_blocks - 1].block_len, BLOCK as u32);

        let hwm_after = read_vmhwm_bytes().expect("VmHWM readable after");
        let growth = hwm_after.saturating_sub(hwm_before);
        assert!(
            growth < LIMIT,
            "VmHWM grew by {growth} bytes (limit {LIMIT}); streaming signatures must not load the 4 GiB baseline (before={hwm_before} after={hwm_after})"
        );
    }

    /// Source consists entirely of literal bytes (no overlap with dest).
    /// Streaming output must match bulk output and `bytes_written` must
    /// equal source length.
    #[tokio::test]
    async fn streaming_apply_only_literals_matches_bulk() {
        let block_size = 512;
        let dest = vec![0xAAu8; 8 * block_size];
        let mut source = vec![0u8; 3 * block_size + 17];
        for (i, b) in source.iter_mut().enumerate() {
            *b = 0x55u8.wrapping_add((i as u8) & 0x0F);
        }
        let ops = engine_ops_from_bulk(&source, &dest, block_size);
        // Sanity: every op must be a Literal in this scenario.
        assert!(
            ops.iter().all(|op| matches!(op, EngineDeltaOp::Literal(_))),
            "fixture should produce only Literals"
        );

        let bulk_out = bulk_apply(&dest, &ops, block_size);
        let (stream_out, written) = run_streaming(&dest, ops, block_size).await;
        assert_eq!(stream_out, bulk_out, "literal-only stream must match bulk");
        assert_eq!(written, source.len() as u64);
        assert_eq!(stream_out, source);
    }

    /// Source is the destination: every op is `CopyBlock`. Streaming
    /// output must match bulk output and `bytes_written` must equal
    /// destination length.
    #[tokio::test]
    async fn streaming_apply_only_copyblocks_matches_bulk() {
        let block_size = 512;
        let n_blocks = 8;
        let dest = deterministic_bytes(n_blocks * block_size, 0xC0DE);
        let source = dest.clone();
        let ops = engine_ops_from_bulk(&source, &dest, block_size);
        assert!(
            ops.iter()
                .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))),
            "identical source/dest fixture should produce only CopyBlocks"
        );

        let bulk_out = bulk_apply(&dest, &ops, block_size);
        let (stream_out, written) = run_streaming(&dest, ops, block_size).await;
        assert_eq!(
            stream_out, bulk_out,
            "copyblock-only stream must match bulk"
        );
        assert_eq!(written, dest.len() as u64);
        assert_eq!(stream_out, source);
    }

    /// Mixed Literal + CopyBlock with deterministic payloads at multiple
    /// block sizes. The canonical W2.2 invariant: bulk and streaming
    /// produce byte-identical reconstructions for every fixture.
    #[tokio::test]
    async fn streaming_apply_mixed_ops_matches_bulk() {
        for &block_size in &[128usize, 256, 512, 1024] {
            let n_blocks = 6;
            let dest = deterministic_bytes(n_blocks * block_size, 0xDE57);
            // Source: matched block 0, 100B literal, matched block 3
            // (out of order), 7B literal tail.
            let mut source = Vec::new();
            source.extend(&dest[0..block_size]);
            source.extend(std::iter::repeat_n(0xEEu8, 100));
            source.extend(&dest[3 * block_size..4 * block_size]);
            source.extend(b"TAILEND");

            let ops = engine_ops_from_bulk(&source, &dest, block_size);
            let bulk_out = bulk_apply(&dest, &ops, block_size);
            let (stream_out, written) = run_streaming(&dest, ops, block_size).await;
            assert_eq!(
                stream_out, bulk_out,
                "block_size={block_size}: stream must match bulk"
            );
            assert_eq!(written, source.len() as u64);
            assert_eq!(stream_out, source);
        }
    }

    /// Tail block of the destination is shorter than `block_size`.
    /// `apply_delta_streaming` must produce the same truncated tail the
    /// bulk path emits when the source references the tail via
    /// `CopyBlock(last_idx)`.
    #[tokio::test]
    async fn streaming_apply_tail_block_truncation_matches_bulk() {
        let block_size = 512;
        let dest_len = 4 * block_size + 137; // tail = 137 B
        let dest = deterministic_bytes(dest_len, 0x7411);
        let source = dest.clone();
        let ops = engine_ops_from_bulk(&source, &dest, block_size);

        let bulk_out = bulk_apply(&dest, &ops, block_size);
        let (stream_out, written) = run_streaming(&dest, ops, block_size).await;
        assert_eq!(
            stream_out, bulk_out,
            "tail-block fixture: stream must match bulk"
        );
        assert_eq!(written, dest_len as u64);
    }

    /// Plan produced by the W1.1 streaming producer (driven chunked over
    /// pseudo-random source/dest), then applied through the W2.2 streaming
    /// apply over `MemoryBaseline`. End-to-end bulk-vs-streaming parity:
    /// the chain produces byte-identical reconstruction.
    #[tokio::test]
    async fn streaming_apply_pseudo_random_e2e_matches_bulk() {
        let block_size = 256;
        let dest_len = 16 * block_size;
        let dest = deterministic_bytes(dest_len, 0xA1B2);
        let mut source = deterministic_bytes(dest_len + 137, 0xC3D4);
        // Splice 2 matched blocks for non-trivial CopyBlock coverage.
        source[block_size..2 * block_size].copy_from_slice(&dest[2 * block_size..3 * block_size]);
        source[5 * block_size..6 * block_size]
            .copy_from_slice(&dest[7 * block_size..8 * block_size]);

        let sigs = engine_sigs_from_dest(&dest, block_size);
        let mut producer = RollingDeltaPlanProducer::new(block_size, sigs);
        let mut ops = Vec::new();
        for chunk in source.chunks(257) {
            producer.drive_chunk(chunk, &mut ops);
        }
        producer.finalize(&mut ops);

        let bulk_out = bulk_apply(&dest, &ops, block_size);
        let (stream_out, written) = run_streaming(&dest, ops, block_size).await;
        assert_eq!(stream_out, bulk_out);
        assert_eq!(written, source.len() as u64);
        assert_eq!(stream_out, source);
    }

    /// `CopyBlock(idx)` whose offset exceeds the baseline length must
    /// surface as an error from `read_block`. The stream must abort and
    /// the bytes written before the failure must remain in the sink (no
    /// rollback: the writer is the caller's atomic strategy, W2.3).
    #[tokio::test]
    async fn streaming_apply_oob_copyblock_errors() {
        let block_size = 512;
        let dest = vec![0u8; 4 * block_size];
        let mut baseline = MemoryBaseline::new(dest);
        let ops = vec![
            EngineDeltaOp::Literal(b"OK".to_vec()),
            EngineDeltaOp::CopyBlock(99), // offset = 99 * 512 >> 4*512
        ];
        let mut sink: Vec<u8> = Vec::new();
        let err = apply_delta_streaming(&mut baseline, ops, block_size, &mut sink)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            sink, b"OK",
            "literal before the failure must remain in the sink"
        );
    }

    /// A failing writer aborts the stream and propagates the error. The
    /// `bytes_written` accounting up to the failure point reflects only
    /// the bytes the *writer* accepted (i.e. zero in this fixture, since
    /// the very first write fails).
    #[tokio::test]
    async fn streaming_apply_writer_failure_propagates() {
        struct FailingWriter;
        impl tokio::io::AsyncWrite for FailingWriter {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "synthetic writer failure",
                )))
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
        let block_size = 512;
        let dest = vec![0xAAu8; block_size];
        let mut baseline = MemoryBaseline::new(dest);
        let ops = vec![EngineDeltaOp::Literal(b"never written".to_vec())];
        let mut writer = FailingWriter;
        let err = apply_delta_streaming(&mut baseline, ops, block_size, &mut writer)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// Empty op vec produces zero bytes written. Empty-source bulk path
    /// emits a single `Literal(empty)` (see `RollingDeltaPlanProducer`'s
    /// quirk-matcher); we verify that path also works through streaming.
    #[tokio::test]
    async fn streaming_apply_empty_inputs_match_bulk() {
        let block_size = 512;
        let dest = vec![0u8; 4 * block_size];

        // Empty op stream → empty output.
        let (out, written) = run_streaming(&dest, Vec::new(), block_size).await;
        assert!(out.is_empty());
        assert_eq!(written, 0);

        // Single Literal(empty): same shape the bulk planner emits for
        // an empty source.
        let (out, written) =
            run_streaming(&dest, vec![EngineDeltaOp::Literal(Vec::new())], block_size).await;
        assert!(out.is_empty());
        assert_eq!(written, 0);
    }

    /// `block_size > u32::MAX` is rejected up front before any I/O. The
    /// trait stores the stride as `u32` so we need to refuse oversized
    /// inputs cleanly rather than truncate.
    #[tokio::test]
    async fn streaming_apply_block_size_overflow_errors() {
        let mut baseline = MemoryBaseline::new(vec![0u8; 16]);
        let mut sink: Vec<u8> = Vec::new();
        let err = apply_delta_streaming(
            &mut baseline,
            Vec::<EngineDeltaOp>::new(),
            (u32::MAX as usize) + 1,
            &mut sink,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}

#[cfg(test)]
mod baseline_source_tests {
    use super::*;
    use std::io::Write;

    fn deterministic_payload(len: usize) -> Vec<u8> {
        // Same generator pattern as the producer pseudo-random tests so the
        // baseline content is reproducible and not byte-uniform.
        (0..len)
            .map(|i| ((i.wrapping_mul(2654435761)) & 0xFF) as u8)
            .collect()
    }

    fn write_temp_file(name: &str, payload: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("aerorsync-w2-1-{}-{}", name, std::process::id()));
        let mut f = std::fs::File::create(&path).expect("create temp file");
        f.write_all(payload).expect("write temp file");
        f.sync_all().expect("sync temp file");
        path
    }

    /// A pass in order reads the file in large pieces, twice over (the
    /// signatures, then the copies); any order gives the reference's bytes.
    #[tokio::test]
    async fn a_pass_in_order_reads_ahead_and_any_order_is_right() {
        let block_size: u32 = 7_000;
        let payload: Vec<u8> = (0..3_000_123u32)
            .flat_map(|i| (i / 4).wrapping_mul(2654435761).to_le_bytes())
            .take(3_000_123)
            .collect();
        let blocks = payload.len().div_ceil(block_size as usize) as u32;
        let mut mem = MemoryBaseline::new(payload.clone());
        let path = write_temp_file("read-ahead", &payload);
        let mut file = FileBaseline::open(&path).await.unwrap();
        for _pass in 0..2 {
            for idx in 0..blocks {
                assert_eq!(
                    file.read_block(idx, block_size).await.unwrap(),
                    mem.read_block(idx, block_size).await.unwrap(),
                    "block {idx}"
                );
            }
            assert_eq!(file.ahead.capacity(), 0, "an idle source keeps no buffer");
        }
        // The first block of the second pass goes back, so it is read alone.
        let grouped = payload
            .len()
            .div_ceil(BASELINE_READ_AHEAD - block_size as usize);
        assert!(
            file.file_reads <= 2 * grouped + 2,
            "{} reads for {blocks} blocks",
            file.file_reads
        );
        let mut at = 1u32;
        for step in 0..2_000u32 {
            // Runs, repeats and jumps both ways.
            at = match step % 7 {
                0 => at.wrapping_mul(2654435761) % blocks,
                3 => at,
                _ => (at + 1) % blocks,
            };
            assert_eq!(
                file.read_block(at, block_size).await.unwrap(),
                mem.read_block(at, block_size).await.unwrap(),
                "step {step} block {at}"
            );
        }
        std::fs::remove_file(&path).ok();
    }

    /// A block asked for again is read from the file again, and a file cut
    /// short is an error from the next read on.
    #[tokio::test]
    async fn a_block_read_again_is_what_the_file_holds_now() {
        let path = write_temp_file("changed", &[1u8; 300]);
        let mut file = FileBaseline::open(&path).await.unwrap();
        for idx in 0..3 {
            assert_eq!(file.read_block(idx, 100).await.unwrap(), [1u8; 100]);
        }
        std::fs::write(&path, [2u8; 300]).unwrap();
        for idx in 0..3 {
            assert_eq!(file.read_block(idx, 100).await.unwrap(), [2u8; 100]);
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(150)
            .unwrap();
        assert_eq!(file.read_block(0, 100).await.unwrap(), [2u8; 100]);
        for _ in 0..2 {
            let err = file.read_block(1, 100).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        }
        assert_eq!(file.read_block(0, 100).await.unwrap(), [2u8; 100]);
        std::fs::remove_file(&path).ok();
    }

    /// `MemoryBaseline` and `FileBaseline` produce byte-identical reads for
    /// every block index against the same payload. This is the canonical
    /// W2.1 parity: the file-backed impl never deviates from the in-memory
    /// reference.
    #[tokio::test]
    async fn baselines_read_identical_blocks_in_order() {
        let block_size: u32 = 1024;
        let block_count = 16;
        let payload = deterministic_payload(block_count * block_size as usize);

        let mut mem = MemoryBaseline::new(payload.clone());
        let path = write_temp_file("identical-in-order", &payload);
        let mut file = FileBaseline::open(&path).await.expect("open file baseline");

        for idx in 0..block_count as u32 {
            let from_mem = mem.read_block(idx, block_size).await.unwrap();
            let from_file = file.read_block(idx, block_size).await.unwrap();
            assert_eq!(from_mem, from_file, "block {idx} mem vs file diverges");
            assert_eq!(from_mem.len(), block_size as usize);
        }
        assert_eq!(mem.len(), payload.len() as u64);
        assert_eq!(file.len(), payload.len() as u64);
        std::fs::remove_file(&path).ok();
    }

    /// Random-access reads (reverse order, then arbitrary jumps) match the
    /// in-memory reference and the bulk `apply_delta` slicing.
    #[tokio::test]
    async fn file_baseline_supports_random_access() {
        let block_size: u32 = 512;
        let block_count = 32;
        let payload = deterministic_payload(block_count * block_size as usize);
        let path = write_temp_file("random-access", &payload);
        let mut file = FileBaseline::open(&path).await.unwrap();

        // Reverse order
        for idx in (0..block_count as u32).rev() {
            let buf = file.read_block(idx, block_size).await.unwrap();
            let want = &payload
                [idx as usize * block_size as usize..(idx as usize + 1) * block_size as usize];
            assert_eq!(buf, want, "reverse-order block {idx} mismatch");
        }

        // Arbitrary jumps
        for &idx in &[7u32, 0, 31, 15, 4, 28, 8, 8, 0] {
            let buf = file.read_block(idx, block_size).await.unwrap();
            let want = &payload
                [idx as usize * block_size as usize..(idx as usize + 1) * block_size as usize];
            assert_eq!(buf, want, "jump block {idx} mismatch");
        }
        std::fs::remove_file(&path).ok();
    }

    /// The tail block (when `len % block_size != 0`) returns a `Vec<u8>`
    /// shorter than `block_size`. This mirrors `delta_engine::apply_delta`'s
    /// `min((idx+1)*block_size, dest_data.len())` clamp.
    #[tokio::test]
    async fn baseline_tail_block_is_truncated() {
        let block_size: u32 = 512;
        let payload_len = 4 * block_size as usize + 137; // tail = 137 B
        let payload = deterministic_payload(payload_len);

        let mut mem = MemoryBaseline::new(payload.clone());
        let path = write_temp_file("tail-block", &payload);
        let mut file = FileBaseline::open(&path).await.unwrap();

        let tail_idx = 4u32;
        let mem_tail = mem.read_block(tail_idx, block_size).await.unwrap();
        let file_tail = file.read_block(tail_idx, block_size).await.unwrap();
        assert_eq!(mem_tail.len(), 137, "mem tail must be 137 bytes");
        assert_eq!(file_tail.len(), 137, "file tail must be 137 bytes");
        assert_eq!(mem_tail, file_tail);
        assert_eq!(&mem_tail[..], &payload[4 * block_size as usize..]);
        std::fs::remove_file(&path).ok();
    }

    /// Reading at `block_idx == 0` with `len == 0` and an empty baseline
    /// returns an empty `Vec`, not an error. Symmetric with
    /// `apply_delta`'s tolerance for empty `dest_data` when the only ops
    /// are `Literal`.
    #[tokio::test]
    async fn baseline_empty_file_block_zero_returns_empty() {
        let mut mem = MemoryBaseline::new(Vec::new());
        let path = write_temp_file("empty", &[]);
        let mut file = FileBaseline::open(&path).await.unwrap();

        assert_eq!(mem.len(), 0);
        assert!(mem.is_empty());
        assert_eq!(file.len(), 0);
        assert!(file.is_empty());

        let mem_empty = mem.read_block(0, 1024).await.unwrap();
        let file_empty = file.read_block(0, 1024).await.unwrap();
        assert!(mem_empty.is_empty(), "empty mem read must be empty Vec");
        assert!(file_empty.is_empty(), "empty file read must be empty Vec");
        std::fs::remove_file(&path).ok();
    }

    /// `block_idx` whose offset exceeds `len()` is an `InvalidInput` error.
    /// Caller is expected to never produce such ops; the source is the
    /// last line of defence against a corrupt delta plan.
    #[tokio::test]
    async fn baseline_oob_block_idx_errors() {
        let block_size: u32 = 256;
        let payload = deterministic_payload(2 * block_size as usize);

        let mut mem = MemoryBaseline::new(payload.clone());
        let err = mem.read_block(10, block_size).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let path = write_temp_file("oob", &payload);
        let mut file = FileBaseline::open(&path).await.unwrap();
        let err = file.read_block(10, block_size).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        std::fs::remove_file(&path).ok();
    }

    /// `block_size == 0` is permitted only for `block_idx == 0` and yields
    /// an empty buffer. With `block_idx > 0`, it errors instead of silently
    /// aliasing every index to offset 0.
    #[tokio::test]
    async fn baseline_block_size_zero_special_case() {
        let payload = deterministic_payload(1024);
        let mut mem = MemoryBaseline::new(payload.clone());
        assert!(mem.read_block(0, 0).await.unwrap().is_empty());
        let err = mem.read_block(1, 0).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let path = write_temp_file("bs-zero", &payload);
        let mut file = FileBaseline::open(&path).await.unwrap();
        assert!(file.read_block(0, 0).await.unwrap().is_empty());
        let err = file.read_block(1, 0).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        std::fs::remove_file(&path).ok();
    }

    /// Pin the slicing parity with `delta_engine::apply_delta`: for every
    /// block of a synthetic file, `BaselineSource::read_block` returns the
    /// exact same bytes the bulk `apply_delta` would emit for a single
    /// `CopyBlock(idx)` op. This is the invariant W2.2 will rely on to
    /// claim wire parity between bulk and streaming download.
    #[tokio::test]
    async fn baseline_block_matches_apply_delta_copyblock_slice() {
        let block_size: u32 = 1024;
        // Non-multiple length so the tail block exercises the truncation.
        let payload = deterministic_payload(7 * block_size as usize + 333);
        let mut mem = MemoryBaseline::new(payload.clone());

        let bulk_block_count = (payload.len() as u64).div_ceil(block_size as u64) as u32;

        for idx in 0..bulk_block_count {
            // `apply_delta` for `CopyBlock(idx)` produces:
            //   dest_data[idx*block_size .. min((idx+1)*block_size, len)]
            let offset = idx as usize * block_size as usize;
            let end = ((idx as usize + 1) * block_size as usize).min(payload.len());
            let bulk_slice = &payload[offset..end];
            let from_baseline = mem.read_block(idx, block_size).await.unwrap();
            assert_eq!(
                from_baseline, bulk_slice,
                "block {idx}: streaming baseline diverges from apply_delta slice"
            );
        }
    }

    /// `baseline_block_bounds` is the shared math behind both impls. Pin
    /// it directly so any future regression there surfaces here, not only
    /// through the impl tests above.
    #[test]
    fn baseline_block_bounds_math() {
        // Standard mid-file block.
        assert_eq!(baseline_block_bounds(2, 512, 4096).unwrap(), (1024, 512));
        // Tail block with truncation.
        assert_eq!(
            baseline_block_bounds(7, 512, 7 * 512 + 100).unwrap(),
            (3584, 100)
        );
        // Boundary read at offset == len returns empty.
        assert_eq!(baseline_block_bounds(8, 512, 4096).unwrap(), (4096, 0));
        // OOB block_idx errors.
        assert!(baseline_block_bounds(9, 512, 4096).is_err());
        // block_size == 0 special case.
        assert_eq!(baseline_block_bounds(0, 0, 4096).unwrap(), (0, 0));
        assert!(baseline_block_bounds(1, 0, 4096).is_err());
    }
}

#[cfg(test)]
mod producer_tests {
    use super::*;
    use crate::aerorsync::delta_engine::{compute_delta, compute_signatures};

    fn engine_sigs_from_dest(dest: &[u8], block_size: usize) -> Vec<EngineSignatureBlock> {
        let table = compute_signatures(dest, block_size);
        table.signatures.into_iter().map(Into::into).collect()
    }

    fn ops_to_engine(ops: Vec<delta_engine::DeltaOp>) -> Vec<EngineDeltaOp> {
        ops.into_iter().map(Into::into).collect()
    }

    /// Drive `source` through the producer using fixed-size chunks.
    /// `chunk_size == 0` is interpreted as "single chunk = full source".
    fn run_producer(
        block_size: usize,
        signatures: Vec<EngineSignatureBlock>,
        source: &[u8],
        chunk_size: usize,
    ) -> (Vec<EngineDeltaOp>, EngineDeltaStats) {
        run_producer_with_algo(
            block_size,
            signatures,
            source,
            chunk_size,
            BlockStrongAlgo::Sha256,
        )
    }

    fn run_producer_with_algo(
        block_size: usize,
        signatures: Vec<EngineSignatureBlock>,
        source: &[u8],
        chunk_size: usize,
        strong_algo: BlockStrongAlgo,
    ) -> (Vec<EngineDeltaOp>, EngineDeltaStats) {
        let mut producer =
            RollingDeltaPlanProducer::with_strong_algo(block_size, signatures, strong_algo);
        let mut out = Vec::new();
        if chunk_size == 0 {
            producer.drive_chunk(source, &mut out);
        } else {
            for chunk in source.chunks(chunk_size) {
                producer.drive_chunk(chunk, &mut out);
            }
        }
        producer.finalize(&mut out);
        (out, producer.stats().clone())
    }

    fn bulk_ops(source: &[u8], dest: &[u8], block_size: usize) -> Vec<EngineDeltaOp> {
        let table = compute_signatures(dest, block_size);
        let (ops, _) = compute_delta(source, &table);
        ops_to_engine(ops)
    }

    /// Wire-shaped truncated signatures: rolling from the engine, strong
    /// = first 2 bytes of seeded xxh128 of each block (CLAUDE-AV-B3-15).
    /// Pre-fix helpers zeroed the strong and relied on the short-circuit
    /// `strong_len < 32` accept-any path; that is the bug under test.
    fn wire_xxh128_short_sigs_from_dest(
        dest: &[u8],
        block_size: usize,
        seed: u64,
    ) -> Vec<EngineSignatureBlock> {
        engine_sigs_from_dest(dest, block_size)
            .into_iter()
            .map(|mut sig| {
                let start = sig.index as usize * block_size;
                let end = (start + sig.block_len as usize).min(dest.len());
                let block = &dest[start..end];
                let digest = BlockStrongAlgo::Xxh128 { seed }.digest(block);
                let mut strong = [0u8; 32];
                strong[..2].copy_from_slice(&digest[..2]);
                sig.strong = strong;
                sig.strong_len = 2;
                sig
            })
            .collect()
    }

    /// CLAUDE-AV-B3-17: same shape as the xxh128 helper, but strong
    /// prefixes come from seeded md5 (`get_checksum2` CSUM_MD5).
    fn wire_md5_short_sigs_from_dest(
        dest: &[u8],
        block_size: usize,
        seed: u32,
        proper_seed_order: bool,
    ) -> Vec<EngineSignatureBlock> {
        engine_sigs_from_dest(dest, block_size)
            .into_iter()
            .map(|mut sig| {
                let start = sig.index as usize * block_size;
                let end = (start + sig.block_len as usize).min(dest.len());
                let block = &dest[start..end];
                let digest = BlockStrongAlgo::Md5 {
                    seed,
                    proper_seed_order,
                }
                .digest(block);
                let mut strong = [0u8; 32];
                strong[..2].copy_from_slice(&digest[..2]);
                sig.strong = strong;
                sig.strong_len = 2;
                sig
            })
            .collect()
    }

    fn wire_short_sigs_from_dest_with_algo(
        dest: &[u8],
        block_size: usize,
        algo: BlockStrongAlgo,
    ) -> Vec<EngineSignatureBlock> {
        engine_sigs_from_dest(dest, block_size)
            .into_iter()
            .map(|mut sig| {
                let start = sig.index as usize * block_size;
                let end = (start + sig.block_len as usize).min(dest.len());
                let digest = algo.digest(&dest[start..end]);
                sig.strong = [0u8; 32];
                sig.strong[..2].copy_from_slice(&digest[..2]);
                sig.strong_len = 2;
                sig
            })
            .collect()
    }

    fn patterned_blocks(block_size: usize, count: usize) -> Vec<u8> {
        (0..block_size * count)
            .map(|index| ((index * 37 + index / block_size * 11) % 251) as u8)
            .collect()
    }

    /// Pseudo-random bytes, the same on every run.
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as u8
            })
            .collect()
    }

    /// The filter never denies a checksum it was built from, and denies most
    /// of the others from a small signature to that of a 16 GiB file. With a
    /// table of one size the larger ones filled it, and a changed 1 GiB file
    /// was planned barely faster than with no filter.
    #[test]
    fn the_rolling_filter_denies_only_absent_checksums() {
        let as_checksums = |bytes: Vec<u8>| -> Vec<u32> {
            bytes
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        };
        let absent = as_checksums(noise(2, 100_000 * 4));
        for blocks in [1, 7_242, 32_768, 131_072] {
            let mut present = as_checksums(noise(1, blocks * 4));
            present.extend([0, u32::MAX, 0xffff, 0xffff_0000, 0x0001_ffff]);
            let filter = RollingFilter::new(present.iter().copied());
            assert!(present.iter().all(|c| filter.may_contain(*c)));

            let passed = absent.iter().filter(|c| filter.may_contain(**c)).count();
            assert!(
                passed < 15_000,
                "{blocks} blocks: {passed} of 100000 absent checksums passed"
            );
        }
        assert!(!RollingFilter::new(std::iter::empty()).may_contain(0));
    }

    /// The plan is the one of `compute_delta`, which has no filter, for every
    /// way a source can differ from its basis: untouched, shifted by a few
    /// bytes, changed at the start, in the middle and at the end, blocks
    /// repeated and reordered, and nothing in common.
    #[test]
    fn the_filtered_producer_plans_what_the_unfiltered_planner_does() {
        const BLOCK: usize = 512;
        let mut basis = noise(3, BLOCK * 60 + 77);
        // Two blocks with the same content share one checksum.
        basis.copy_within(BLOCK * 4..BLOCK * 5, BLOCK * 9);
        let with_noise_at = |at: usize, len: usize| {
            let mut source = basis.clone();
            source[at..at + len].copy_from_slice(&noise(4, len));
            source
        };
        let sources = [
            basis.clone(),
            [b"abc".as_slice(), &basis].concat(),
            basis[1..].to_vec(),
            with_noise_at(0, 3_000),
            with_noise_at(BLOCK * 30 + 5, 3_000),
            with_noise_at(basis.len() - 700, 700),
            [
                &basis[BLOCK * 20..],
                &basis[..BLOCK * 20],
                &basis[BLOCK * 9..],
            ]
            .concat(),
            noise(5, BLOCK * 40 + 3),
            vec![0; BLOCK * 3],
        ];
        for (case, source) in sources.iter().enumerate() {
            let expected = bulk_ops(source, &basis, BLOCK);
            for chunk in [0, 1, BLOCK - 1, BLOCK, 4_099] {
                let (ops, _) =
                    run_producer(BLOCK, engine_sigs_from_dest(&basis, BLOCK), source, chunk);
                assert_eq!(ops, expected, "source {case}, chunks of {chunk}");
            }
        }
    }

    #[test]
    fn seeded_xxh64_wire_bytes_match_libxxhash_known_vector() {
        // Expected bytes were generated independently with the system
        // libxxhash `XXH64` symbol, not with xxhash-rust.
        let digest =
            BlockStrongAlgo::Xxh64 { seed: 0x1234_5678 }.digest(b"rsync-c-full-known-vector");
        assert_eq!(
            &digest[..8],
            &[0x7e, 0x10, 0xc0, 0x64, 0xd4, 0x24, 0x98, 0xba]
        );
    }

    #[test]
    fn seeded_xxh3_64_wire_bytes_match_libxxhash_known_vector() {
        // Expected bytes were generated independently with the system
        // libxxhash `XXH3_64bits_withSeed` symbol.
        let digest =
            BlockStrongAlgo::Xxh3_64 { seed: 0x1234_5678 }.digest(b"rsync-c-full-known-vector");
        assert_eq!(
            &digest[..8],
            &[0x3a, 0x02, 0x2e, 0xf8, 0xca, 0xce, 0xd9, 0x6c]
        );
    }

    /// Y-RSC.3: per-block md4 mirrors the rsync 3.2.7 builtin
    /// `get_checksum2` CSUM_MD4 branch: MD4(data || seed LE bytes) when
    /// seed != 0, plain MD4(data) at seed 0. Expected bytes were derived
    /// with an independent pure-python RFC 1320 implementation
    /// (self-checked against the RFC appendix test suite), not with the
    /// `md4` crate under test.
    #[test]
    fn seeded_md4_block_digest_appends_seed_after_data() {
        let payload = b"rsync-c-full-known-vector";
        // MD4(payload || 0x78563412 LE): the builtin data-then-seed order.
        let seeded = BlockStrongAlgo::Md4 { seed: 0x1234_5678 }.digest(payload);
        assert_eq!(
            &seeded[..16],
            &[
                0x0d, 0xb1, 0x55, 0xf2, 0x6e, 0x0a, 0x15, 0x05, 0xe4, 0x3d, 0x71, 0xe3, 0xd4, 0x1a,
                0x85, 0x76
            ]
        );
        // Seed 0 mixes no seed bytes at all.
        let unseeded = BlockStrongAlgo::Md4 { seed: 0 }.digest(payload);
        assert_eq!(
            &unseeded[..16],
            &[
                0x55, 0x78, 0x31, 0x98, 0xcb, 0x18, 0x55, 0xc7, 0x10, 0x84, 0x40, 0x04, 0xf6, 0x0d,
                0x35, 0x19
            ]
        );
        // Divergence pin: the OpenSSL EVP path (legacy provider enabled,
        // NOT the stock OpenSSL 3.x deployment) would hash seed-first.
        // MD4(seed LE || payload) from the same python oracle must NOT
        // match the builtin order implemented here.
        assert_ne!(
            &seeded[..16],
            &[
                0x64, 0x43, 0xca, 0xe9, 0x1e, 0x3f, 0x4d, 0xfd, 0x6c, 0xa3, 0xa1, 0xba, 0x38, 0x7d,
                0xee, 0xa1
            ],
            "builtin CSUM_MD4 must append the seed, not prepend it"
        );
    }

    /// Y-RSC.3: per-block sha1 mirrors the rsync 3.2.7 OpenSSL EVP
    /// branch of `get_checksum2` (the only sha1 implementation): SHA1
    /// (seed LE bytes || data) when seed != 0, plain SHA1(data) at seed
    /// 0. Expected bytes from python3 hashlib.
    #[test]
    fn seeded_sha1_block_digest_prepends_seed_before_data() {
        let payload = b"rsync-c-full-known-vector";
        let seeded = BlockStrongAlgo::Sha1 { seed: 0x1234_5678 }.digest(payload);
        assert_eq!(
            &seeded[..20],
            &[
                0x74, 0x00, 0xfb, 0x71, 0x8f, 0x54, 0x61, 0xb7, 0x36, 0x9d, 0x7c, 0x4a, 0x81, 0x0b,
                0xad, 0x6e, 0xdf, 0x85, 0x44, 0x9a
            ]
        );
        let unseeded = BlockStrongAlgo::Sha1 { seed: 0 }.digest(payload);
        assert_eq!(
            &unseeded[..20],
            &[
                0xec, 0xb3, 0xea, 0x04, 0x18, 0x20, 0x2b, 0x92, 0xfd, 0x27, 0x80, 0xbe, 0x94, 0xed,
                0xc4, 0xc4, 0xc6, 0x4b, 0x70, 0x07
            ]
        );
        // Divergence pin: SHA1(payload || seed LE) (the md4-style
        // data-then-seed order) must NOT match: the EVP branch is
        // unconditionally seed-first, with no proper_seed_order input.
        assert_ne!(
            &seeded[..20],
            &[
                0xdf, 0x1e, 0x3c, 0x55, 0x56, 0x05, 0x2c, 0xac, 0x0b, 0x83, 0x9e, 0x7d, 0x9b, 0xbd,
                0x9d, 0x6f, 0xcd, 0x4b, 0x17, 0x0f
            ],
            "sha1 EVP order is seed-then-data"
        );
    }

    #[test]
    fn producer_empty_source_matches_bulk_literal_empty() {
        let block_size = 512;
        let dest = vec![0u8; 4096];
        let sigs = engine_sigs_from_dest(&dest, block_size);
        let bulk = bulk_ops(&[], &dest, block_size);

        let (streaming, stats) = run_producer(block_size, sigs, &[], 0);
        assert_eq!(streaming, bulk, "empty source must match bulk shape");
        assert_eq!(stats.source_bytes_consumed, 0);
        assert_eq!(stats.copy_blocks, 0);
        assert_eq!(stats.literal_bytes, 0);
    }

    #[test]
    fn producer_smaller_than_block_matches_bulk_single_literal() {
        let block_size = 512;
        let dest = vec![0xAAu8; 4096];
        let sigs = engine_sigs_from_dest(&dest, block_size);
        let source = b"too small for a full block".to_vec();
        let bulk = bulk_ops(&source, &dest, block_size);

        let (streaming, stats) = run_producer(block_size, sigs, &source, 0);
        assert_eq!(streaming, bulk);
        assert_eq!(stats.source_bytes_consumed, source.len() as u64);
    }

    #[test]
    fn producer_identical_source_dest_emits_only_copy_blocks() {
        let block_size = 512;
        let mut dest = vec![0u8; 8 * block_size];
        for (i, b) in dest.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let source = dest.clone();
        let sigs = engine_sigs_from_dest(&dest, block_size);
        let bulk = bulk_ops(&source, &dest, block_size);

        let (streaming, stats) = run_producer(block_size, sigs, &source, 0);
        assert_eq!(streaming, bulk, "identical source/dest must match bulk");
        assert!(
            streaming
                .iter()
                .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))),
            "identical source must produce only CopyBlocks"
        );
        assert_eq!(stats.copy_blocks, 8);
        assert_eq!(stats.literal_bytes, 0);
    }

    #[test]
    fn producer_disjoint_source_dest_emits_only_literal() {
        let block_size = 512;
        let dest = vec![0xAAu8; 8 * block_size];
        let mut source = vec![0u8; 8 * block_size];
        for (i, b) in source.iter_mut().enumerate() {
            // Bytes deliberately chosen so no window matches the dest
            // signature (all 0xAA blocks). 0x55 + position-based jitter
            // never coincides with a 0xAA block.
            *b = 0x55u8.wrapping_add((i as u8) & 0x0F);
        }
        let sigs = engine_sigs_from_dest(&dest, block_size);
        let bulk = bulk_ops(&source, &dest, block_size);

        let (streaming, stats) = run_producer(block_size, sigs, &source, 0);
        assert_eq!(streaming, bulk, "disjoint source/dest must match bulk");
        assert!(
            streaming
                .iter()
                .all(|op| matches!(op, EngineDeltaOp::Literal(_))),
            "disjoint source must produce only Literals"
        );
        assert_eq!(stats.copy_blocks, 0);
    }

    #[test]
    fn producer_chunk_boundary_invariant_synthetic() {
        // Build a source that mixes matched blocks (from dest) with
        // unmatched literal runs of various lengths. Then drive it
        // through the producer with several chunk sizes and verify the
        // ops are byte-for-byte equal to the bulk planner.
        let block_size = 512;
        let mut dest = Vec::new();
        for blk in 0..6u32 {
            let mut block = vec![0u8; block_size];
            for (i, b) in block.iter_mut().enumerate() {
                *b = ((blk as usize + i) % 251) as u8;
            }
            dest.extend(&block);
        }
        let mut source = Vec::new();
        // matched block 0
        source.extend(&dest[0..block_size]);
        // 100 bytes of literal
        source.extend(std::iter::repeat_n(0xEE, 100));
        // matched block 3 (out of order)
        source.extend(&dest[3 * block_size..4 * block_size]);
        // 7-byte literal tail
        source.extend(b"TAILEND");
        let sigs = engine_sigs_from_dest(&dest, block_size);
        let bulk = bulk_ops(&source, &dest, block_size);

        for &chunk_size in &[1usize, 2, 7, 13, 64, 100, 256, 512, 1024, 4096] {
            let (streaming, _) = run_producer(block_size, sigs.clone(), &source, chunk_size);
            assert_eq!(
                streaming, bulk,
                "chunk_size={chunk_size} must produce the same ops as bulk"
            );
        }
    }

    #[test]
    fn producer_chunk_boundary_invariant_pseudo_random() {
        // Deterministic pseudo-random source + destination, no matches
        // expected most of the time. Pin: the streaming ops match the
        // bulk ops for every chunk size we try.
        let block_size = 256;
        let dest_len = 16 * block_size;
        let mut dest = vec![0u8; dest_len];
        for (i, b) in dest.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(2654435761)) & 0xFF) as u8;
        }
        let mut source = vec![0u8; dest_len + 137];
        for (i, b) in source.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(40503) ^ 0xA5) & 0xFF) as u8;
        }
        // Splice in 2 matched blocks to exercise the match path.
        source[block_size..2 * block_size].copy_from_slice(&dest[2 * block_size..3 * block_size]);
        source[5 * block_size..6 * block_size]
            .copy_from_slice(&dest[7 * block_size..8 * block_size]);
        let sigs = engine_sigs_from_dest(&dest, block_size);
        let bulk = bulk_ops(&source, &dest, block_size);

        for &chunk_size in &[1usize, 3, 17, 63, 128, 256, 257, 1024, 1 << 20] {
            let (streaming, _) = run_producer(block_size, sigs.clone(), &source, chunk_size);
            assert_eq!(
                streaming, bulk,
                "pseudo-random chunk_size={chunk_size} must match bulk"
            );
        }
    }

    #[test]
    fn producer_stats_match_bulk_counters() {
        let block_size = 512;
        let dest = vec![0u8; 4 * block_size];
        let sigs_engine = engine_sigs_from_dest(&dest, block_size);
        // Source with 2 matched blocks (idx 0, 2) and a 60-byte literal tail.
        let mut source = Vec::new();
        source.extend(&dest[0..block_size]);
        source.extend(&dest[2 * block_size..3 * block_size]);
        source.extend(std::iter::repeat_n(0xCC, 60));
        let bulk_table = compute_signatures(&dest, block_size);
        let (_, bulk_result) = compute_delta(&source, &bulk_table);

        let (_, stats) = run_producer(block_size, sigs_engine, &source, 64);
        assert_eq!(stats.copy_blocks, bulk_result.copy_blocks);
        assert_eq!(stats.literal_bytes, bulk_result.literal_bytes);
        assert_eq!(stats.source_bytes_consumed, source.len() as u64);
    }

    #[test]
    fn producer_matches_rsync_wire_short_signatures_for_localized_tail_change() {
        // CLAUDE-AV-B3-15: short wire strongs are real xxh128 prefixes
        // (seed 0), not zeroed placeholders that rode the old short-circuit.
        let block_size = 1024;
        let dest_len = 1024 * 1024;
        let mut dest = vec![0u8; dest_len];
        for (i, b) in dest.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(131) ^ (i >> 3) ^ 0x5A) & 0xFF) as u8;
        }
        let mut source = dest.clone();
        let changed_start = dest_len - 100 * 1024;
        for (i, b) in source[changed_start..].iter_mut().enumerate() {
            *b = ((i.wrapping_mul(97) ^ 0xC3) & 0xFF) as u8;
        }

        let seed = 0u64;
        let algo = BlockStrongAlgo::Xxh128 { seed };
        let sigs = wire_xxh128_short_sigs_from_dest(&dest, block_size, seed);
        let (streaming, stats) =
            run_producer_with_algo(block_size, sigs.clone(), &source, 4096, algo);
        assert!(
            stats.copy_blocks >= 900,
            "expected most leading blocks to match, got {}",
            stats.copy_blocks
        );
        assert!(
            stats.literal_bytes <= 110 * 1024,
            "localized tail should stay near 100 KiB literal, got {}",
            stats.literal_bytes
        );
        assert!(
            streaming
                .iter()
                .any(|op| matches!(op, EngineDeltaOp::CopyBlock(_))),
            "wire-short signatures must produce CopyBlock ops"
        );

        // Bridge truncated path defaults to xxh128 seed 0, same as this fixture.
        let bridge = CurrentDeltaSyncBridge::new();
        let bulk_plan = bridge.compute_delta(&source, &sigs, block_size);
        assert_eq!(bulk_plan.copy_blocks, stats.copy_blocks);
        assert_eq!(bulk_plan.literal_bytes, stats.literal_bytes);
    }

    /// CLAUDE-AV-B3-15: a rolling hit whose truncated strong disagrees
    /// must NOT become a CopyBlock. Pre-fix, `strong_len < 32` short-
    /// circuited the strong check and accepted any rolling match.
    #[test]
    fn producer_truncated_strong_mismatch_rejects_rolling_hit() {
        let block_size = 512;
        let dest = vec![0xAAu8; 4 * block_size];
        let source = dest.clone();
        let mut sigs = engine_sigs_from_dest(&dest, block_size);
        for sig in &mut sigs {
            // Keep rolling (so find_match still enters the candidate list)
            // but poison the wire-truncated strong prefix.
            sig.strong = [0xFFu8; 32];
            sig.strong_len = 2;
        }
        let (ops, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &source,
            0,
            BlockStrongAlgo::Xxh128 { seed: 0 },
        );
        assert_eq!(
            stats.copy_blocks, 0,
            "poisoned truncated strong must yield zero CopyBlocks, got {}",
            stats.copy_blocks
        );
        assert!(
            ops.iter().all(|op| matches!(op, EngineDeltaOp::Literal(_))),
            "expected only Literal ops when strong prefixes disagree"
        );
        assert_eq!(stats.literal_bytes, source.len() as u64);
    }

    /// CLAUDE-AV-B3-15: positive twin of the reject test: real xxh128
    /// prefixes with the matching algo confirm identical source/dest.
    #[test]
    fn producer_truncated_xxh128_strong_confirms_identical_source() {
        let block_size = 512;
        let mut dest = vec![0u8; 4 * block_size];
        for (i, b) in dest.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let source = dest.clone();
        let seed = 0xDEAD_BEEFu64;
        let algo = BlockStrongAlgo::Xxh128 { seed };
        let sigs = wire_xxh128_short_sigs_from_dest(&dest, block_size, seed);
        let (ops, stats) = run_producer_with_algo(block_size, sigs, &source, 64, algo);
        assert_eq!(stats.copy_blocks, 4);
        assert_eq!(stats.literal_bytes, 0);
        assert!(
            ops.iter()
                .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))),
            "identical source with correct xxh128 prefixes must be all CopyBlocks"
        );
    }

    #[test]
    fn producer_truncated_xxh64_strong_confirms_identical_source() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 4);
        let algo = BlockStrongAlgo::Xxh64 { seed: 0xDEAD_BEEF };
        let sigs = wire_short_sigs_from_dest_with_algo(&dest, block_size, algo);
        let (ops, stats) = run_producer_with_algo(block_size, sigs, &dest, 64, algo);
        assert_eq!(stats.copy_blocks, 4);
        assert_eq!(stats.literal_bytes, 0);
        assert!(ops
            .iter()
            .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))));
    }

    #[test]
    fn producer_truncated_xxh3_strong_confirms_identical_source() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 4);
        let algo = BlockStrongAlgo::Xxh3_64 { seed: 0xDEAD_BEEF };
        let sigs = wire_short_sigs_from_dest_with_algo(&dest, block_size, algo);
        let (ops, stats) = run_producer_with_algo(block_size, sigs, &dest, 64, algo);
        assert_eq!(stats.copy_blocks, 4);
        assert_eq!(stats.literal_bytes, 0);
        assert!(ops
            .iter()
            .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))));
    }

    #[test]
    fn producer_poisoned_xxh64_prefix_rejects_rolling_hits() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 4);
        let mut sigs = engine_sigs_from_dest(&dest, block_size);
        for sig in &mut sigs {
            sig.strong = [0xFF; 32];
            sig.strong_len = 2;
        }
        let (ops, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &dest,
            64,
            BlockStrongAlgo::Xxh64 { seed: 0xDEAD_BEEF },
        );
        assert_eq!(stats.copy_blocks, 0);
        assert!(ops.iter().all(|op| matches!(op, EngineDeltaOp::Literal(_))));
    }

    #[test]
    fn producer_poisoned_xxh3_prefix_rejects_rolling_hits() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 4);
        let mut sigs = engine_sigs_from_dest(&dest, block_size);
        for sig in &mut sigs {
            sig.strong = [0xFF; 32];
            sig.strong_len = 2;
        }
        let (ops, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &dest,
            64,
            BlockStrongAlgo::Xxh3_64 { seed: 0xDEAD_BEEF },
        );
        assert_eq!(stats.copy_blocks, 0);
        assert!(ops.iter().all(|op| matches!(op, EngineDeltaOp::Literal(_))));
    }

    #[test]
    fn producer_wrong_xxh64_seed_disables_matches() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 2);
        let wire_algo = BlockStrongAlgo::Xxh64 { seed: 0xDEAD_BEEF };
        let sigs = wire_short_sigs_from_dest_with_algo(&dest, block_size, wire_algo);
        let (_, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &dest,
            64,
            BlockStrongAlgo::Xxh64 { seed: 0xCAFE_BABE },
        );
        assert_eq!(stats.copy_blocks, 0);
    }

    #[test]
    fn producer_wrong_xxh3_seed_disables_matches() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 2);
        let wire_algo = BlockStrongAlgo::Xxh3_64 { seed: 0xDEAD_BEEF };
        let sigs = wire_short_sigs_from_dest_with_algo(&dest, block_size, wire_algo);
        let (_, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &dest,
            64,
            BlockStrongAlgo::Xxh3_64 { seed: 0xCAFE_BABE },
        );
        assert_eq!(stats.copy_blocks, 0);
    }

    /// CLAUDE-AV-B3-15 landmine guard: comparing SHA-256 prefixes to
    /// xxh128 wire prefixes must not be how we "fix" truncated matching
    /// (that would reject every real match and silently disable delta).
    #[test]
    fn producer_sha256_algo_on_xxh128_wire_sigs_disables_matches() {
        let block_size = 512;
        let dest = vec![0xCCu8; 2 * block_size];
        let source = dest.clone();
        let sigs = wire_xxh128_short_sigs_from_dest(&dest, block_size, 0);
        // Wrong algo on purpose: Sha256 prefixes != xxh128 prefixes.
        let (_, stats) =
            run_producer_with_algo(block_size, sigs, &source, 0, BlockStrongAlgo::Sha256);
        assert_eq!(
            stats.copy_blocks, 0,
            "SHA-256 vs xxh128-prefix compare must not spuriously match"
        );
    }

    /// CLAUDE-AV-B3-17: truncated md5 prefixes confirm identical
    /// source/dest when seed and proper_seed_order match.
    #[test]
    fn producer_truncated_md5_strong_confirms_identical_source() {
        let block_size = 512;
        let mut dest = vec![0u8; 4 * block_size];
        for (i, b) in dest.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let source = dest.clone();
        let seed = 0xDEAD_BEEFu32;
        let proper = true;
        let algo = BlockStrongAlgo::Md5 {
            seed,
            proper_seed_order: proper,
        };
        let sigs = wire_md5_short_sigs_from_dest(&dest, block_size, seed, proper);
        let (ops, stats) = run_producer_with_algo(block_size, sigs, &source, 64, algo);
        assert_eq!(stats.copy_blocks, 4);
        assert_eq!(stats.literal_bytes, 0);
        assert!(
            ops.iter()
                .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))),
            "identical source with correct md5 prefixes must be all CopyBlocks"
        );
    }

    /// CLAUDE-AV-B3-17: poisoned truncated md5 prefix rejects rolling hits.
    #[test]
    fn producer_truncated_md5_strong_mismatch_rejects_rolling_hit() {
        let block_size = 512;
        let dest = vec![0xAAu8; 4 * block_size];
        let source = dest.clone();
        let mut sigs = engine_sigs_from_dest(&dest, block_size);
        for sig in &mut sigs {
            sig.strong = [0xFFu8; 32];
            sig.strong_len = 2;
        }
        let (ops, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &source,
            0,
            BlockStrongAlgo::Md5 {
                seed: 0xDEAD_BEEF,
                proper_seed_order: true,
            },
        );
        assert_eq!(
            stats.copy_blocks, 0,
            "poisoned truncated md5 strong must yield zero CopyBlocks, got {}",
            stats.copy_blocks
        );
        assert!(
            ops.iter().all(|op| matches!(op, EngineDeltaOp::Literal(_))),
            "expected only Literal ops when md5 strong prefixes disagree"
        );
        assert_eq!(stats.literal_bytes, source.len() as u64);
    }

    /// CLAUDE-AV-B3-17 landmine: wrong seed (nonzero) must match nothing.
    /// Wrong algo/seed does not error; it silently disables delta.
    #[test]
    fn producer_wrong_md5_seed_disables_matches() {
        let block_size = 512;
        let dest = vec![0xCCu8; 2 * block_size];
        let source = dest.clone();
        let wire_seed = 0xDEAD_BEEFu32;
        let sigs = wire_md5_short_sigs_from_dest(&dest, block_size, wire_seed, true);
        let wrong_algo = BlockStrongAlgo::Md5 {
            seed: 0xCAFE_BABE,
            proper_seed_order: true,
        };
        let (_, stats) = run_producer_with_algo(block_size, sigs, &source, 0, wrong_algo);
        assert_eq!(
            stats.copy_blocks, 0,
            "wrong md5 seed must not spuriously match"
        );
    }

    /// CLAUDE-AV-B3-17 landmine: with nonzero seed, wrong proper_seed_order
    /// yields a different digest and matches nothing.
    #[test]
    fn producer_wrong_md5_seed_order_disables_matches() {
        let block_size = 512;
        let dest = vec![0xDDu8; 2 * block_size];
        let source = dest.clone();
        let seed = 0x1234_5678u32;
        // Wire was emitted with proper order (seed then data).
        let sigs = wire_md5_short_sigs_from_dest(&dest, block_size, seed, true);
        let wrong_order = BlockStrongAlgo::Md5 {
            seed,
            proper_seed_order: false,
        };
        let (_, stats) = run_producer_with_algo(block_size, sigs, &source, 0, wrong_order);
        assert_eq!(
            stats.copy_blocks, 0,
            "legacy vs proper seed order must not spuriously match when seed != 0"
        );
    }

    /// CLAUDE-AV-B3-17: seed 0 is identical under both orders (no seed
    /// bytes mixed in), so order mismatch must NOT disable matches.
    #[test]
    fn producer_md5_seed_zero_order_irrelevant() {
        let block_size = 512;
        let dest = vec![0xEEu8; 2 * block_size];
        let source = dest.clone();
        let sigs = wire_md5_short_sigs_from_dest(&dest, block_size, 0, true);
        let legacy = BlockStrongAlgo::Md5 {
            seed: 0,
            proper_seed_order: false,
        };
        let (_, stats) = run_producer_with_algo(block_size, sigs, &source, 0, legacy);
        assert_eq!(
            stats.copy_blocks, 2,
            "seed 0 digests must match regardless of proper_seed_order"
        );
    }

    /// Y-RSC.3: truncated md4 strong prefixes confirm an identical
    /// source when the seed matches, exactly like the md5 twin above.
    #[test]
    fn producer_truncated_md4_strong_confirms_identical_source() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 4);
        let source = dest.clone();
        let algo = BlockStrongAlgo::Md4 { seed: 0xDEAD_BEEF };
        let sigs = wire_short_sigs_from_dest_with_algo(&dest, block_size, algo);
        let (ops, stats) = run_producer_with_algo(block_size, sigs, &source, 64, algo);
        assert_eq!(stats.copy_blocks, 4);
        assert_eq!(stats.literal_bytes, 0);
        assert!(
            ops.iter()
                .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))),
            "identical source with correct md4 prefixes must be all CopyBlocks"
        );
    }

    /// Y-RSC.3 landmine: a wrong (nonzero) md4 seed must match nothing.
    #[test]
    fn producer_wrong_md4_seed_disables_matches() {
        let block_size = 512;
        let dest = vec![0xBBu8; 2 * block_size];
        let source = dest.clone();
        let sigs = wire_short_sigs_from_dest_with_algo(
            &dest,
            block_size,
            BlockStrongAlgo::Md4 { seed: 0xDEAD_BEEF },
        );
        let (_, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &source,
            0,
            BlockStrongAlgo::Md4 { seed: 0xCAFE_BABE },
        );
        assert_eq!(
            stats.copy_blocks, 0,
            "wrong md4 seed must not spuriously match"
        );
    }

    /// Y-RSC.3: truncated sha1 strong prefixes confirm an identical
    /// source when the seed matches.
    #[test]
    fn producer_truncated_sha1_strong_confirms_identical_source() {
        let block_size = 512;
        let dest = patterned_blocks(block_size, 4);
        let source = dest.clone();
        let algo = BlockStrongAlgo::Sha1 { seed: 0xDEAD_BEEF };
        let sigs = wire_short_sigs_from_dest_with_algo(&dest, block_size, algo);
        let (ops, stats) = run_producer_with_algo(block_size, sigs, &source, 64, algo);
        assert_eq!(stats.copy_blocks, 4);
        assert_eq!(stats.literal_bytes, 0);
        assert!(
            ops.iter()
                .all(|op| matches!(op, EngineDeltaOp::CopyBlock(_))),
            "identical source with correct sha1 prefixes must be all CopyBlocks"
        );
    }

    /// Y-RSC.3 landmine: a wrong (nonzero) sha1 seed must match nothing.
    #[test]
    fn producer_wrong_sha1_seed_disables_matches() {
        let block_size = 512;
        let dest = vec![0x99u8; 2 * block_size];
        let source = dest.clone();
        let sigs = wire_short_sigs_from_dest_with_algo(
            &dest,
            block_size,
            BlockStrongAlgo::Sha1 { seed: 0xDEAD_BEEF },
        );
        let (_, stats) = run_producer_with_algo(
            block_size,
            sigs,
            &source,
            0,
            BlockStrongAlgo::Sha1 { seed: 0xCAFE_BABE },
        );
        assert_eq!(
            stats.copy_blocks, 0,
            "wrong sha1 seed must not spuriously match"
        );
    }

    #[test]
    fn producer_finalize_is_idempotent() {
        let block_size = 512;
        let dest = vec![0u8; 4096];
        let sigs = engine_sigs_from_dest(&dest, block_size);
        let mut producer = RollingDeltaPlanProducer::new(block_size, sigs);
        let mut out = Vec::new();
        producer.drive_chunk(b"short", &mut out);
        producer.finalize(&mut out);
        let after_first = out.clone();
        // Second finalize + post-finalize drive_chunk are no-ops.
        producer.finalize(&mut out);
        producer.drive_chunk(b"ignored", &mut out);
        assert_eq!(out, after_first);
    }
}
