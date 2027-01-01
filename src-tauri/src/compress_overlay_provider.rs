// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Compress overlay decorator (AeroCompress): a [`StorageProvider`] that wraps
//! an inner provider and applies transparent per-file zstd compression on the
//! content path (names unchanged).
//!
//! Used as the outer layer of the AeroCloud overlay stack (before crypt when
//! both enabled). 1:1 object model for P2/P3/P4: one remote object per logical
//! file. A compact header carries the mode + original plaintext length.
//!
//! Robustness (post-review fixes):
//! - **Streaming** upload/download so memory stays bounded regardless of file
//!   size (no whole-file-in-RAM materialization). download_to_bytes stays
//!   buffer-based by contract (small-file / compare callers only).
//! - **Stored mode**: if zstd does not shrink the file (already-compressed media,
//!   archives), the raw bytes are stored with a `stored` header flag instead of a
//!   larger zstd frame, so the overlay never enlarges an incompressible file
//!   beyond the tiny header.
//! - **Legacy passthrough**: an object WITHOUT the AECP magic (e.g. written
//!   before compression was enabled on the pair, or by another client) is passed
//!   through unchanged on download instead of failing, so enabling compression on
//!   an already-populated remote does not break reads.
//! - **Cut upload**: an object that opens with the header and ends before what it
//!   declares is an error on every read, not a legacy file.
//!
//! Design: reports_exact_size=false (like legacy crypt defer) so sync uses
//! timestamp primarily and avoids churn from "plain size != wire compressed size".

use async_trait::async_trait;
use std::io::{Read, Write};

use crate::providers::{
    ChecksumCapability, ProviderError, ProviderType, RemoteEntry, StorageProvider,
};

/// On-wire header: magic(4) + mode(1) + u64 LE plaintext_len(8) = 13 bytes.
const COMPRESS_HEADER_MAGIC: &[u8; 4] = b"AECP";
const COMPRESS_HEADER_LEN: usize = 4 + 1 + 8;
/// zstd-compressed payload follows the header.
const MODE_ZSTD: u8 = 0;
/// raw (stored) payload follows the header (zstd did not shrink it).
const MODE_STORED: u8 = 1;
/// Standard zstd frame magic (little-endian 0xFD2FB528). Used to disambiguate a
/// real AECP-zstd payload from a legacy blob that collided on the `AECP` magic.
const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Build the on-wire header.
fn make_header(mode: u8, plain_len: u64) -> Vec<u8> {
    let mut h = Vec::with_capacity(COMPRESS_HEADER_LEN);
    h.extend_from_slice(COMPRESS_HEADER_MAGIC);
    h.push(mode);
    h.extend_from_slice(&plain_len.to_le_bytes());
    h
}

/// How a downloaded wire blob is laid out.
#[derive(Debug, PartialEq, Eq)]
enum WirePlan {
    /// No AECP magic: the whole blob is already plaintext, pass it through.
    Legacy,
    /// AECP stored: payload after the header is raw plaintext of `plain_len`.
    Stored(u64),
    /// AECP zstd: payload after the header is a zstd frame decompressing to `plain_len`.
    Zstd(u64),
}

/// The error for an object that ends before what its header declares. Its way out
/// does not name the removal of the copy on the server: where the file was synced
/// before, a cycle takes that for a deletion and removes the local one too.
fn cut_upload() -> ProviderError {
    ProviderError::TransferFailed(
        "the copy on the server is incomplete: its upload was cut. Save the file again where you have it whole, and it is sent again".to_string(),
    )
}

/// Classify a wire prefix. `prefix` is at least the 13-byte header (the streaming
/// download reads exactly that) or the whole blob (download_to_bytes); `total_len`
/// is the full wire object length.
///
/// An object that opens with our header and ends before it does, or before the
/// payload it declares, is what a cut upload leaves: an error. Passed through, it
/// replaced the whole local file with a header and a piece of it.
///
/// A legacy plaintext object can open with the `AECP` magic by coincidence (about
/// 2^-32 per file); it used to be silently truncated to a bogus `plain_len` (audit
/// A-L3). It passes through as `Legacy` when the mode byte is not one we write,
/// when more bytes follow than a `Stored` header declares, and when a `Zstd`
/// payload does not begin with the zstd frame magic (verified when the whole blob
/// is in hand, deferred to the decoder, which fails loudly, when only the
/// streaming prefix is). One whose next bytes also read as a longer length is
/// refused, never altered.
fn parse_header_prefix(prefix: &[u8], total_len: u64) -> Result<WirePlan, ProviderError> {
    if !prefix.starts_with(COMPRESS_HEADER_MAGIC) {
        return Ok(WirePlan::Legacy);
    }
    if prefix.len() < COMPRESS_HEADER_LEN {
        // One to three bytes are too few to tell from a tiny legacy file.
        return match prefix.get(4) {
            None | Some(&(MODE_ZSTD | MODE_STORED)) => Err(cut_upload()),
            Some(_) => Ok(WirePlan::Legacy),
        };
    }
    let mode = prefix[4];
    let plain_len = u64::from_le_bytes(
        prefix[5..COMPRESS_HEADER_LEN]
            .try_into()
            .expect("13-byte prefix guaranteed above"),
    );
    match mode {
        MODE_STORED => match total_len.cmp(&plain_len.saturating_add(COMPRESS_HEADER_LEN as u64)) {
            std::cmp::Ordering::Equal => Ok(WirePlan::Stored(plain_len)),
            std::cmp::Ordering::Less => Err(cut_upload()),
            std::cmp::Ordering::Greater => Ok(WirePlan::Legacy),
        },
        MODE_ZSTD => {
            let have_whole_blob = prefix.len() as u64 >= total_len;
            let frame = &prefix[COMPRESS_HEADER_LEN..];
            if !have_whole_blob || frame.starts_with(&ZSTD_FRAME_MAGIC) {
                // Streaming prefix: the frame magic is not in hand yet. The bounded
                // decoder validates it and errors on a non-frame, so a collision
                // surfaces as a loud failure, never silent corruption.
                Ok(WirePlan::Zstd(plain_len))
            } else if ZSTD_FRAME_MAGIC.starts_with(frame) {
                Err(cut_upload())
            } else {
                Ok(WirePlan::Legacy)
            }
        }
        // A mode byte we never emit: the AECP magic collided by chance.
        _ => Ok(WirePlan::Legacy),
    }
}

/// The decorator.
pub struct CompressOverlayProvider {
    inner: Box<dyn StorageProvider>,
    level: i32,
}

impl CompressOverlayProvider {
    /// Wrap `inner` with zstd compression at `level` (recommended 1..=22; 3 balanced, >=19 archive).
    pub fn new(inner: Box<dyn StorageProvider>, level: i32) -> Self {
        Self { inner, level }
    }
}

/// Counts the bytes a reader hands out, so a pass over the source can be
/// checked against the length the header will declare.
struct CountingReader<R> {
    inner: R,
    count: u64,
}

impl<R> CountingReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, count: 0 }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count += n as u64;
        Ok(n)
    }
}

/// The header declares `plain_len`, taken before the source is read. A file
/// that grows or shrinks while it is being read would otherwise go out with a
/// header that disagrees with its payload: a stored payload of the wrong
/// length is not recognised on download and comes back with the header bytes
/// in front, and a zstd payload decompresses to a length the header does not
/// claim. Refusing the upload is the only answer that cannot corrupt a file.
fn ensure_source_unchanged(plain_len: u64, read: u64) -> Result<(), ProviderError> {
    if read == plain_len {
        Ok(())
    } else {
        Err(ProviderError::TransferFailed(format!(
            "source changed while it was being read: expected {plain_len} bytes, read {read}"
        )))
    }
}

/// A decoded zstd payload must be exactly the `plain_len` its header declares.
/// A truncated frame is already an error from the decoder, but a complete frame
/// that disagrees with the header (a corrupt or tampered object) was not: one
/// that decoded shorter came back short with no error, and one that decoded
/// longer was cut at `plain_len` on the streaming path and returned one byte
/// long by `download_to_bytes`.
fn ensure_decoded_len(plain_len: u64, decoded: u64) -> Result<(), ProviderError> {
    if decoded > plain_len {
        Err(ProviderError::TransferFailed(format!(
            "compressed object decodes past the {plain_len} bytes its header declares: \
             the object is corrupt"
        )))
    } else if decoded < plain_len {
        Err(ProviderError::TransferFailed(format!(
            "compressed object ended after {decoded} of the {plain_len} bytes its header \
             declares: the object is corrupt"
        )))
    } else {
        Ok(())
    }
}

/// Streaming decode of a zstd payload into `out`, held to `plain_len`: at most
/// one byte past it is decoded (anti-bomb), and a frame that ends before it or
/// runs past it is an error instead of a short or silently cut file.
fn decode_zstd_to_writer<R: std::io::BufRead, W: Write>(
    payload: R,
    out: &mut W,
    plain_len: u64,
) -> Result<(), ProviderError> {
    let mut decoder = zstd::Decoder::with_buffer(payload)
        .map_err(|e| ProviderError::TransferFailed(format!("zstd decoder: {e}")))?;
    let decoded = std::io::copy(&mut (&mut decoder).take(plain_len.saturating_add(1)), out)
        .map_err(|e| match e.kind() {
            // The frame ends before its end.
            std::io::ErrorKind::UnexpectedEof => cut_upload(),
            _ => ProviderError::TransferFailed(format!("decompress: {e}")),
        })?;
    ensure_decoded_len(plain_len, decoded)
}

/// The plaintext of `wire`, whose first bytes are already in `prefix`, to `out`.
fn write_plain(
    plan: WirePlan,
    prefix: &[u8],
    mut wire: std::fs::File,
    out: &mut impl Write,
) -> Result<(), ProviderError> {
    match plan {
        WirePlan::Legacy => {
            // Whole blob is plaintext: emit the bytes we already read, then the rest.
            out.write_all(prefix)
                .map_err(|e| ProviderError::TransferFailed(format!("write local: {e}")))?;
            std::io::copy(&mut wire, out)
                .map_err(|e| ProviderError::TransferFailed(format!("copy local: {e}")))?;
        }
        WirePlan::Stored(plain_len) => {
            // Raw payload after the header, capped at plain_len.
            std::io::copy(&mut wire.take(plain_len), out)
                .map_err(|e| ProviderError::TransferFailed(format!("copy stored: {e}")))?;
        }
        WirePlan::Zstd(plain_len) => {
            decode_zstd_to_writer(std::io::BufReader::new(wire), out, plain_len)?;
        }
    }
    out.flush()
        .map_err(|e| ProviderError::TransferFailed(format!("flush local: {e}")))
}

/// In-memory decode of a zstd payload for `download_to_bytes`, through the same
/// size-held path as the streaming download.
fn decode_zstd_to_bytes(payload: &[u8], plain_len: u64) -> Result<Vec<u8>, ProviderError> {
    // The header is the object's own claim: a crafted one declaring u64::MAX
    // would leave the decode below unbounded, so the in-memory path keeps the
    // cap of every other in-memory download.
    if plain_len > crate::providers::MAX_DOWNLOAD_TO_BYTES {
        return Err(ProviderError::TransferFailed(format!(
            "compressed object declares {plain_len} bytes, above the in-memory download limit of {} bytes",
            crate::providers::MAX_DOWNLOAD_TO_BYTES
        )));
    }
    let mut out = Vec::with_capacity(plain_len.min(1 << 20) as usize);
    decode_zstd_to_writer(payload, &mut out, plain_len)?;
    Ok(out)
}

/// Write the object to upload for `local_path`: the header followed by either
/// the zstd frame or the raw bytes, whichever is smaller. Streams through temp
/// files, so memory stays bounded regardless of file size.
///
/// `remote_path` is the logical name (this overlay sits outside crypt, so the
/// name is plaintext). A name whose extension is already a compressed format
/// (media, archives, office documents, AeroFTP's own encrypted containers) goes
/// straight to stored mode without running zstd over it: the result would be
/// discarded anyway, and on a large video that pass is most of the upload's CPU
/// time. Everything else is still decided on the real outcome, so a file with
/// an unlisted compressed format is stored raw after one pass, never enlarged.
fn build_upload_wire(
    local_path: &str,
    remote_path: &str,
    level: i32,
) -> Result<tempfile::NamedTempFile, ProviderError> {
    // Streaming: compress local -> temp, keep whichever is smaller (zstd vs
    // stored), prepend the header, upload. Bounded memory throughout.
    let plain_len = std::fs::metadata(local_path)
        .map_err(|e| ProviderError::TransferFailed(format!("stat local: {e}")))?
        .len();

    let try_zstd = crate::transfer_pool::should_compress(remote_path);
    // Room for the path the name selects: compressing stages two files that
    // coexist, each at most plain_len plus a small header; a skipped pass
    // leaves comp_tmp empty and only the wire file needs plain_len.
    let dir = crate::util::scratch::staging_dir(if try_zstd {
        plain_len.saturating_mul(2)
    } else {
        plain_len
    })
    .map_err(ProviderError::TransferFailed)?;

    // Pass 1: stream-compress to a temp, unless the format is known not to shrink.
    let comp_tmp = tempfile::NamedTempFile::new_in(&dir)
        .map_err(|e| ProviderError::TransferFailed(format!("tmp comp: {e}")))?;
    if try_zstd {
        let mut reader = std::fs::File::open(local_path)
            .map_err(|e| ProviderError::TransferFailed(format!("open local: {e}")))?;
        let mut writer = comp_tmp
            .reopen()
            .map_err(|e| ProviderError::TransferFailed(format!("reopen comp: {e}")))?;
        let mut counted = CountingReader::new(&mut reader);
        zstd::stream::copy_encode(&mut counted, &mut writer, level)
            .map_err(|e| ProviderError::TransferFailed(format!("compress: {e}")))?;
        ensure_source_unchanged(plain_len, counted.count)?;
        writer
            .flush()
            .map_err(|e| ProviderError::TransferFailed(format!("flush comp: {e}")))?;
    }
    let comp_len = if try_zstd {
        comp_tmp
            .path()
            .metadata()
            .map_err(|e| ProviderError::TransferFailed(format!("stat comp: {e}")))?
            .len()
    } else {
        u64::MAX
    };

    // Build the final wire = header + smaller payload.
    let wire_tmp = tempfile::NamedTempFile::new_in(&dir)
        .map_err(|e| ProviderError::TransferFailed(format!("tmp wire: {e}")))?;
    {
        let mut w = std::io::BufWriter::new(
            wire_tmp
                .reopen()
                .map_err(|e| ProviderError::TransferFailed(format!("reopen wire: {e}")))?,
        );
        if comp_len < plain_len {
            w.write_all(&make_header(MODE_ZSTD, plain_len))
                .map_err(|e| ProviderError::TransferFailed(format!("write header: {e}")))?;
            let mut r = std::fs::File::open(comp_tmp.path())
                .map_err(|e| ProviderError::TransferFailed(format!("open comp: {e}")))?;
            std::io::copy(&mut r, &mut w)
                .map_err(|e| ProviderError::TransferFailed(format!("copy comp: {e}")))?;
        } else {
            // zstd did not help: store raw so the object never grows beyond the header.
            w.write_all(&make_header(MODE_STORED, plain_len))
                .map_err(|e| ProviderError::TransferFailed(format!("write header: {e}")))?;
            let mut r = std::fs::File::open(local_path)
                .map_err(|e| ProviderError::TransferFailed(format!("reopen local: {e}")))?;
            let copied = std::io::copy(&mut r, &mut w)
                .map_err(|e| ProviderError::TransferFailed(format!("copy raw: {e}")))?;
            ensure_source_unchanged(plain_len, copied)?;
        }
        w.flush()
            .map_err(|e| ProviderError::TransferFailed(format!("flush wire: {e}")))?;
    }
    Ok(wire_tmp)
}

#[async_trait]
impl StorageProvider for CompressOverlayProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    /// Compression keeps every name, so the spelling is the wrapped one's.
    fn canonical_path(&self, path: &str) -> String {
        self.inner.canonical_path(path)
    }

    fn root_aliases(&self) -> Vec<String> {
        self.inner.root_aliases()
    }

    fn provider_type(&self) -> ProviderType {
        self.inner.provider_type()
    }

    /// The wrapped session's poison (see the crypt overlay).
    fn target_poison(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        self.inner.target_poison()
    }

    /// The wrapped session's account and namespace (CodeRabbit 4575254547):
    /// compression changes what the files hold, never which account, mount
    /// or branch they are on. Without them a wrapped session had no sync
    /// identity at all.
    fn account_email(&self) -> Option<String> {
        self.inner.account_email()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        self.inner.sync_namespace_identity()
    }

    fn durable_account_identity(&self) -> Option<String> {
        self.inner.durable_account_identity()
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        self.inner.endpoint_identity()
    }

    fn manages_upload_retries(&self) -> bool {
        self.inner.manages_upload_retries()
    }

    fn mtime_precision(&self) -> Option<std::time::Duration> {
        self.inner.mtime_precision()
    }

    fn display_name(&self) -> String {
        format!("{}+compress", self.inner.display_name())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.inner.connect().await
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.inner.disconnect().await
    }

    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    fn finish_was_in_flight(&self) -> bool {
        self.inner.finish_was_in_flight()
    }

    fn forget_finish(&mut self) {
        self.inner.forget_finish();
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // Names unchanged; sizes are wire (deferred) sizes. Sync will see
        // reports_exact_size=false and drop size-compare.
        self.inner.list(path).await
    }

    async fn list_for_display(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        self.inner.list_for_display(path).await
    }

    async fn list_with_gaps(
        &mut self,
        path: &str,
    ) -> Result<(Vec<RemoteEntry>, bool), ProviderError> {
        self.inner.list_with_gaps(path).await
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        self.inner.pwd().await
    }

    fn login_folder_hint(&self) -> Option<String> {
        self.inner.login_folder_hint()
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.cd(path).await
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.inner.cd_up().await
    }

    async fn return_to_folder(&mut self, folder: &str) -> Result<(), ProviderError> {
        self.inner.return_to_folder(folder).await
    }

    fn download_was_refused(&self) -> bool {
        self.inner.download_was_refused()
    }

    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        self.inner.take_download_time(source_refused)
    }

    fn expect_moved_source(&mut self) {
        self.inner.expect_moved_source();
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // Pull the wire to a temp, classify the header, then stream to local_path
        // with bounded memory (no whole-file materialization).
        let dir =
            crate::util::scratch::staging_dir(self.inner.size(remote_path).await.unwrap_or(0))
                .map_err(ProviderError::TransferFailed)?;
        let tmp = tempfile::NamedTempFile::new_in(&dir)
            .map_err(|e| ProviderError::TransferFailed(format!("tmp download: {e}")))?;
        let tmp_path = tmp.path().to_path_buf();
        self.inner
            .download(remote_path, tmp_path.to_str().unwrap(), on_progress)
            .await?;

        let mut wire = std::fs::File::open(&tmp_path)
            .map_err(|e| ProviderError::TransferFailed(format!("open tmp: {e}")))?;
        let wire_len = wire
            .metadata()
            .map_err(|e| ProviderError::TransferFailed(format!("stat tmp: {e}")))?
            .len();
        let mut prefix = Vec::with_capacity(COMPRESS_HEADER_LEN);
        std::io::Read::by_ref(&mut wire)
            .take(COMPRESS_HEADER_LEN as u64)
            .read_to_end(&mut prefix)
            .map_err(|e| ProviderError::TransferFailed(format!("read header: {e}")))?;
        let plan = parse_header_prefix(&prefix, wire_len)?;

        let target = std::path::Path::new(local_path);
        let create =
            |e: std::io::Error| ProviderError::TransferFailed(format!("create local: {e}"));
        if crate::providers::atomic_write::inplace_active() {
            // Created, the file is this download's: a retry may write on it again.
            let mut out = crate::providers::seen_local::InPlace::create(target).map_err(create)?;
            return write_plain(plan, &prefix, wire, &mut out);
        }
        // An upload that was cut shows only at the end of what can be decoded: the
        // file that is there goes when the new one is whole.
        let staged = crate::util::temp_name::unshared_beside(target).map_err(create)?;
        let mut out = crate::providers::private_temp::options()
            .open(&staged)
            .map_err(create)?;
        write_plain(plan, &prefix, wire, &mut out)?;
        out.sync_all().map_err(create)?;
        // Windows does not rename an open file.
        drop(out);
        crate::providers::private_temp::open_up_closed(&staged).await;
        crate::providers::seen_local::publish_off_runtime(&staged, target)
            .await
            .map_err(create)?;
        Ok(())
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        let wire = self.inner.download_to_bytes(remote_path).await?;
        let wire_len = wire.len() as u64;
        match parse_header_prefix(&wire, wire_len)? {
            WirePlan::Legacy => Ok(wire),
            WirePlan::Stored(plain_len) => {
                let start = COMPRESS_HEADER_LEN;
                let end = start.saturating_add(plain_len as usize).min(wire.len());
                Ok(wire[start.min(wire.len())..end].to_vec())
            }
            WirePlan::Zstd(plain_len) => {
                decode_zstd_to_bytes(&wire[COMPRESS_HEADER_LEN..], plain_len)
            }
        }
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let wire_tmp = build_upload_wire(local_path, remote_path, self.level)?;
        self.inner
            .upload(wire_tmp.path().to_str().unwrap(), remote_path, on_progress)
            .await
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.mkdir(path).await
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.delete(path).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.rmdir(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.rmdir_recursive(path).await
    }

    async fn rmdir_with_identity(
        &mut self,
        path: &str,
        recursive: bool,
        identity: Option<&str>,
    ) -> Result<(), ProviderError> {
        self.inner
            .rmdir_with_identity(path, recursive, identity)
            .await
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.inner.rename(from, to).await
    }

    /// Forwarded for the same reason as every other verb here: the trait
    /// default would fall back to `rename` and reach the inner provider's
    /// refusing path instead of its replacing one (G119).
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.inner.replace(from, to).await
    }

    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        self.inner.supports_atomic_replace().await
    }

    fn atomic_replace_capability(&self) -> crate::transfer_dag::Capability {
        self.inner.atomic_replace_capability()
    }

    fn replace_sets_aside(&self) -> bool {
        self.inner.replace_sets_aside()
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        // Return wire size (deferred semantics). Caller sees logical name.
        self.inner.stat(path).await
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        self.inner.size(path).await
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        self.inner.exists(path).await
    }

    async fn wait_until_readable(
        &mut self,
        path: &str,
    ) -> Result<Option<std::time::Duration>, ProviderError> {
        self.inner.wait_until_readable(path).await
    }

    async fn prepare_file_move(&mut self, path: &str) -> Result<(), ProviderError> {
        self.inner.prepare_file_move(path).await
    }

    fn measurement_note(&self) -> Option<&'static str> {
        self.inner.measurement_note()
    }

    fn trash_left_unpurged(&self) -> Option<&'static str> {
        self.inner.trash_left_unpurged()
    }

    fn purges_live_path(&self) -> bool {
        self.inner.purges_live_path()
    }

    fn records_dir_identities(&self) -> bool {
        self.inner.records_dir_identities()
    }

    async fn capture_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        self.inner.capture_trash_identities(paths).await
    }

    async fn delete_permanent_with_identity(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        self.inner
            .delete_permanent_with_identity(path, identity)
            .await
    }

    async fn capture_dir_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        self.inner.capture_dir_trash_identities(paths).await
    }

    async fn delete_permanent_dir_with_identity(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        self.inner
            .delete_permanent_dir_with_identity(path, identity)
            .await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // Without it every purge behind compression was the trait's no-op:
        // a benchmark or a cleanup left its items in the provider's trash.
        self.inner.delete_permanent(path).await
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        self.inner.keep_alive().await
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        self.inner.server_info().await
    }

    fn listing_is_authoritative(&self) -> bool {
        // The wrapper lists what the inner provider lists: a listing that can
        // omit stored objects stays non-authoritative through the overlay.
        self.inner.listing_is_authoritative()
    }

    fn min_full_scan_interval(&self) -> Option<std::time::Duration> {
        // A full scan through the wrapper is a full scan of the inner backend.
        self.inner.min_full_scan_interval()
    }

    fn reports_exact_size(&self) -> bool {
        // Compress changes size; we do not map wire->plain without I/O.
        // Sync honors this and drops size-compare (timestamp-driven).
        false
    }

    fn supports_checksum(&self) -> bool {
        // Wire checksum would be over compressed bytes; do not advertise.
        false
    }

    /// Empty, overriding the matrix default. `provider_type()` forwards to the
    /// inner backend, so without this the overlay would inherit that backend's
    /// entry and advertise plaintext digests for objects stored compressed.
    fn checksum_capability(&self, _path: &str) -> ChecksumCapability {
        ChecksumCapability::default()
    }

    // Delegate the rest via defaults or explicit for the ones used in cloud/sync.
    // Add more explicit forwards here if a concrete provider path hits them.
}

#[cfg(test)]
mod tests {

    /// CodeRabbit 4575254547: the overlay answers the wrapped session's
    /// account and namespace identity, so a GitHub session on `main` and one
    /// on its working branch stay two sync targets when their files are
    /// compressed.
    #[test]
    fn the_overlay_forwards_the_wrapped_sessions_namespace_identity() {
        let (on_main, on_branch) =
            crate::providers::github::GitHubProvider::on_main_and_on_its_working_branch_for_test();
        let expected = [
            on_main.sync_namespace_identity(),
            on_branch.sync_namespace_identity(),
        ];
        assert!(expected.iter().all(Option::is_some));
        let wrapped = [
            CompressOverlayProvider::new(Box::new(on_main), 3),
            CompressOverlayProvider::new(Box::new(on_branch), 3),
        ];
        for (overlay, inner) in wrapped.iter().zip(&expected) {
            assert_eq!(&overlay.sync_namespace_identity(), inner);
            assert_eq!(overlay.account_email().as_deref(), Some("alice"));
        }
        assert_ne!(
            wrapped[0].sync_namespace_identity(),
            wrapped[1].sync_namespace_identity(),
            "main and its working branch are two trees"
        );
    }

    #[test]
    fn the_overlay_forwards_durable_and_endpoint_identity() {
        let (on_main, on_branch) =
            crate::providers::github::GitHubProvider::on_main_and_on_its_working_branch_for_test();
        let expected = [
            (
                on_main.durable_account_identity(),
                on_main.endpoint_identity(),
            ),
            (
                on_branch.durable_account_identity(),
                on_branch.endpoint_identity(),
            ),
        ];
        let wrapped = [
            CompressOverlayProvider::new(Box::new(on_main), 3),
            CompressOverlayProvider::new(Box::new(on_branch), 3),
        ];
        for (overlay, (durable, endpoint)) in wrapped.iter().zip(&expected) {
            assert_eq!(&overlay.durable_account_identity(), durable);
            assert_eq!(&overlay.endpoint_identity(), endpoint);
        }
        assert_eq!(expected[0].1, expected[1].1);
    }

    /// The in-memory decode trusted the header's plain length: a frame whose
    /// header declares more than the in-memory limit is refused before any
    /// byte is decoded.
    #[test]
    fn an_in_memory_decode_refuses_a_declared_length_past_the_limit() {
        let frame = zstd::encode_all(&b"small"[..], 3).unwrap();
        let err = decode_zstd_to_bytes(&frame, u64::MAX).expect_err("u64::MAX is refused");
        assert!(
            err.to_string().contains("in-memory download limit"),
            "{err}"
        );
        let err = decode_zstd_to_bytes(&frame, crate::providers::MAX_DOWNLOAD_TO_BYTES + 1)
            .expect_err("one past the limit is refused");
        assert!(
            err.to_string().contains("in-memory download limit"),
            "{err}"
        );
        assert_eq!(decode_zstd_to_bytes(&frame, 5).unwrap(), b"small");
    }
    use super::*;
    use aerovault::v3::chunking::zstd_compress;

    fn wire_for(name: &str, content: &[u8]) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("payload");
        std::fs::write(&local, content).unwrap();
        let wire = build_upload_wire(local.to_str().unwrap(), name, 3).unwrap();
        std::fs::read(wire.path()).unwrap()
    }

    /// A known compressed format is stored without a zstd pass, even when the
    /// bytes themselves would shrink: the extension decides, before any CPU is
    /// spent. The content here is all zeros, which zstd would crush.
    #[test]
    fn a_precompressed_name_is_stored_without_trying_zstd() {
        let plain = vec![0u8; 64 * 1024];
        for name in [
            "/videos/holiday.mp4",
            "/backups/servers.aeroftp-keystore",
            "/a/b.ZIP",
        ] {
            let wire = wire_for(name, &plain);
            assert_eq!(
                parse_header_prefix(&wire, wire.len() as u64).unwrap(),
                WirePlan::Stored(plain.len() as u64),
                "{name}"
            );
            assert_eq!(&wire[COMPRESS_HEADER_LEN..], &plain[..], "{name}");
        }
    }

    /// A source whose length no longer matches the header is refused, never
    /// sent with a header that disagrees with its payload.
    #[test]
    fn a_source_that_changed_size_is_refused() {
        assert!(ensure_source_unchanged(10, 10).is_ok());
        let err = ensure_source_unchanged(10, 12).unwrap_err().to_string();
        assert!(err.contains("expected 10 bytes, read 12"), "{err}");
        assert!(ensure_source_unchanged(10, 7).is_err());
    }

    /// Everything else is still decided on the real outcome.
    #[test]
    fn other_names_are_compressed_when_it_helps_and_stored_when_it_does_not() {
        let zeros = vec![0u8; 64 * 1024];
        let wire = wire_for("/docs/notes.txt", &zeros);
        assert_eq!(
            parse_header_prefix(&wire, wire.len() as u64).unwrap(),
            WirePlan::Zstd(zeros.len() as u64)
        );
        assert!(wire.len() < zeros.len() / 10);

        // Deterministic noise: zstd cannot shrink it, so it is stored raw.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let noise: Vec<u8> = (0..64 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let wire = wire_for("/data/blob.bin", &noise);
        assert_eq!(
            parse_header_prefix(&wire, wire.len() as u64).unwrap(),
            WirePlan::Stored(noise.len() as u64)
        );
    }

    #[test]
    fn header_zstd_roundtrip_and_bounded() {
        let plain = b"hello aerocompress world, this will be compressed a bit";
        let comp = zstd_compress(plain, 3).expect("compress");
        let mut wire = make_header(MODE_ZSTD, plain.len() as u64);
        wire.extend_from_slice(&comp);
        let wire_len = wire.len() as u64;
        match parse_header_prefix(&wire, wire_len).unwrap() {
            WirePlan::Zstd(len) => {
                assert_eq!(len, plain.len() as u64);
                let out =
                    decode_zstd_to_bytes(&wire[COMPRESS_HEADER_LEN..], len).expect("decompress");
                assert_eq!(out, plain);
            }
            other => panic!("expected Zstd, got {other:?}"),
        }
    }

    // A complete zstd frame that disagrees with the length its header declares
    // (a corrupt or tampered object) is refused on both download paths. Before,
    // a frame that decoded shorter came back short with no error, and one that
    // decoded longer was cut at the declared length by the streaming download
    // and returned one byte long by download_to_bytes.
    #[test]
    fn a_zstd_payload_that_disagrees_with_its_header_is_refused() {
        let plain = b"hello aerocompress world, this will be compressed a bit";
        let frame = zstd_compress(plain, 3).expect("compress");
        let n = plain.len() as u64;

        // Truthful header: both paths return the plaintext.
        assert_eq!(decode_zstd_to_bytes(&frame, n).expect("exact"), plain);
        let mut streamed = Vec::new();
        decode_zstd_to_writer(&frame[..], &mut streamed, n).expect("exact");
        assert_eq!(streamed, plain);

        for (declared, expected) in [
            (n + 5, format!("ended after {n} of the {} bytes", n + 5)),
            (n - 5, format!("decodes past the {} bytes", n - 5)),
            (
                crate::providers::MAX_DOWNLOAD_TO_BYTES,
                format!(
                    "ended after {n} of the {} bytes",
                    crate::providers::MAX_DOWNLOAD_TO_BYTES
                ),
            ),
        ] {
            let err = decode_zstd_to_bytes(&frame, declared)
                .expect_err("in memory")
                .to_string();
            assert!(err.contains(&expected), "declared {declared}: {err}");
            let err = decode_zstd_to_writer(&frame[..], &mut Vec::new(), declared)
                .expect_err("streaming")
                .to_string();
            assert!(err.contains(&expected), "declared {declared}: {err}");
        }
        // Past the in-memory limit only the streaming path decodes, and it
        // still reports the short payload.
        let err = decode_zstd_to_writer(&frame[..], &mut Vec::new(), u64::MAX)
            .expect_err("streaming")
            .to_string();
        assert!(
            err.contains(&format!("ended after {n} of the {} bytes", u64::MAX)),
            "{err}"
        );
    }

    #[test]
    fn header_stored_classified() {
        let plain = b"already-compressed-ish bytes";
        let mut wire = make_header(MODE_STORED, plain.len() as u64);
        wire.extend_from_slice(plain);
        let wire_len = wire.len() as u64;
        match parse_header_prefix(&wire, wire_len).unwrap() {
            WirePlan::Stored(len) => {
                assert_eq!(len, plain.len() as u64);
                assert_eq!(&wire[COMPRESS_HEADER_LEN..], plain);
            }
            other => panic!("expected Stored, got {other:?}"),
        }
    }

    #[test]
    fn legacy_passthrough_on_absent_magic() {
        // F1: a blob without the AECP magic (pre-compression object, foreign client)
        // is classified Legacy and passed through, not rejected.
        assert_eq!(parse_header_prefix(b"NOPE", 4).unwrap(), WirePlan::Legacy);
        assert_eq!(parse_header_prefix(b"", 0).unwrap(), WirePlan::Legacy);
        let sentence = b"plain text file contents with no header";
        assert_eq!(
            parse_header_prefix(sentence, sentence.len() as u64).unwrap(),
            WirePlan::Legacy
        );
        // A tiny file that a header also begins with.
        assert_eq!(parse_header_prefix(b"A", 1).unwrap(), WirePlan::Legacy);
    }

    #[test]
    fn legacy_passthrough_on_magic_collision() {
        // A-L3: a legacy plaintext object that coincidentally opens with the AECP
        // magic must NOT be silently truncated or fed to the zstd decoder.
        // Stored with more bytes after the header than it declares:
        let mut stored_mismatch = make_header(MODE_STORED, 5);
        stored_mismatch.extend_from_slice(b"only-a-few-bytes-follow");
        let n = stored_mismatch.len() as u64;
        assert_eq!(
            parse_header_prefix(&stored_mismatch, n).unwrap(),
            WirePlan::Legacy,
            "a stored payload past plain_len bytes must fall back to Legacy"
        );
        // Zstd mode but the payload does not begin with the zstd frame magic
        // (whole blob in hand, so the magic is verified):
        let mut zstd_no_magic = make_header(MODE_ZSTD, 10);
        zstd_no_magic.extend_from_slice(b"not-a-real-zstd-frame");
        let n = zstd_no_magic.len() as u64;
        assert_eq!(
            parse_header_prefix(&zstd_no_magic, n).unwrap(),
            WirePlan::Legacy,
            "zstd payload without the frame magic must fall back to Legacy"
        );
        // A mode byte we never emit is a chance collision -> Legacy:
        let mut unknown_mode = make_header(7, 5);
        unknown_mode.extend_from_slice(b"xxxxx");
        let n = unknown_mode.len() as u64;
        assert_eq!(
            parse_header_prefix(&unknown_mode, n).unwrap(),
            WirePlan::Legacy
        );
    }

    #[test]
    fn streaming_prefix_defers_zstd_magic_to_decoder() {
        // Streaming download passes only the 13-byte header (prefix.len() <
        // total_len): the zstd magic is not in hand, so classification defers to
        // the bounded decoder (which fails loudly, never silently) instead of
        // misfiring Legacy on a genuine compressed object.
        let header = make_header(MODE_ZSTD, 4096);
        assert_eq!(
            parse_header_prefix(&header, 4096 + COMPRESS_HEADER_LEN as u64).unwrap(),
            WirePlan::Zstd(4096)
        );
    }

    // ── Staging location (#658 follow-up: staging leaves the tmpfs) ──────────

    /// The staging gate shared by these tests: the path must live in the
    /// on-disk scratch folder, never in the temporary folder (on many Linux
    /// systems a tmpfs sized from RAM, so a large transfer staged there eats
    /// RAM and can fail).
    fn assert_on_disk_scratch(path: &std::path::Path) {
        if dirs::cache_dir().is_some() {
            assert!(
                !path.starts_with(std::env::temp_dir()),
                "{} must not be in the temporary folder",
                path.display()
            );
            assert!(
                path.ancestors()
                    .any(|a| a.file_name() == Some(std::ffi::OsStr::new("scratch"))),
                "{} must live under a scratch folder",
                path.display()
            );
        } else {
            // The documented fallback with no cache folder: scratch is
            // temp_dir()/aeroftp-scratch.
            assert!(
                path.starts_with(std::env::temp_dir().join("aeroftp-scratch")),
                "{} must live under the scratch fallback",
                path.display()
            );
        }
    }

    #[test]
    fn an_upload_stages_its_wire_on_disk_not_in_the_temporary_folder() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("payload.txt");
        std::fs::write(&local, b"compress me on disk, not in a tmpfs").unwrap();
        let wire = build_upload_wire(local.to_str().unwrap(), "/docs/payload.txt", 3).unwrap();
        assert_on_disk_scratch(wire.path());
    }

    /// The benchmark's cleanup goes through the overlay: the trash hooks and
    /// the purge itself must reach the provider underneath.
    #[tokio::test]
    async fn the_overlay_forwards_the_trash_hooks_and_the_purge() {
        let purged: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let inner = RecordingProvider {
            content: Vec::new(),
            download_targets: std::sync::Mutex::new(Vec::new()),
            trash_note: Some("kept in the trash"),
            purge_live: true,
            purged: purged.clone(),
        };
        let mut provider = CompressOverlayProvider::new(Box::new(inner), 3);
        assert_eq!(provider.trash_left_unpurged(), Some("kept in the trash"));
        assert!(provider.purges_live_path());
        assert!(provider.delete_permanent("/run/f.txt").await.unwrap());
        let identities = provider
            .capture_trash_identities(&["/run/f.txt".to_string()])
            .await;
        let identity = identities[0].as_ref().unwrap().as_deref();
        assert!(provider
            .delete_permanent_with_identity("/run/f.txt", identity)
            .await
            .unwrap());
        assert_eq!(
            *purged.lock().unwrap(),
            vec![
                "/run/f.txt".to_string(),
                "capture:/run/f.txt".to_string(),
                "purge:UID:/run/f.txt".to_string()
            ]
        );
    }

    /// A minimal inner provider whose `download` writes its canned content to
    /// the path it was handed and records that path.
    struct RecordingProvider {
        content: Vec<u8>,
        download_targets: std::sync::Mutex<Vec<String>>,
        /// Trash hooks, and the paths `delete_permanent` was asked to purge.
        trash_note: Option<&'static str>,
        purge_live: bool,
        purged: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl StorageProvider for RecordingProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn trash_left_unpurged(&self) -> Option<&'static str> {
            self.trash_note
        }
        fn purges_live_path(&self) -> bool {
            self.purge_live
        }
        async fn capture_trash_identities(
            &mut self,
            paths: &[String],
        ) -> Vec<Result<Option<String>, ProviderError>> {
            paths
                .iter()
                .map(|path| {
                    self.purged.lock().unwrap().push(format!("capture:{path}"));
                    Ok(Some("UID".to_string()))
                })
                .collect()
        }
        async fn delete_permanent_with_identity(
            &mut self,
            path: &str,
            identity: Option<&str>,
        ) -> Result<bool, ProviderError> {
            self.purged
                .lock()
                .unwrap()
                .push(format!("purge:{}:{path}", identity.unwrap_or("none")));
            Ok(true)
        }
        async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
            self.purged.lock().unwrap().push(path.to_string());
            Ok(true)
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::Ftp
        }
        fn display_name(&self) -> String {
            "recording".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, _path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            Ok(vec![])
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote_path: &str,
            local_path: &str,
            on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            if let Some(on_progress) = on_progress {
                on_progress(1, 1);
            }
            self.download_targets
                .lock()
                .unwrap()
                .push(local_path.to_string());
            std::fs::write(local_path, &self.content).map_err(ProviderError::IoError)
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Ok(self.content.clone())
        }
        async fn upload(
            &mut self,
            _local_path: &str,
            _remote_path: &str,
            _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.purged.lock().unwrap().push(format!("rmdir:{path}"));
            Ok(())
        }
        async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
            self.purged
                .lock()
                .unwrap()
                .push(format!("rmdir_recursive:{path}"));
            Ok(())
        }
        async fn rmdir_with_identity(
            &mut self,
            path: &str,
            recursive: bool,
            identity: Option<&str>,
        ) -> Result<(), ProviderError> {
            self.purged.lock().unwrap().push(format!(
                "rmdir_with_identity:{path}:{recursive}:{identity:?}"
            ));
            Err(ProviderError::Other("refused by the inner provider".into()))
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
            Ok(RemoteEntry {
                name: path.rsplit('/').next().unwrap_or(path).to_string(),
                path: path.to_string(),
                is_dir: false,
                size: self.content.len() as u64,
                modified: None,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: None,
                metadata: Default::default(),
            })
        }
        async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
            Ok(self.content.len() as u64)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("recording".into())
        }
    }

    /// CodeRabbit CLI on #1745: the identity-checked removal reaches the
    /// inner provider with its three arguments, and the inner answer comes
    /// back as is; the plain removals are never called in its place.
    #[tokio::test]
    async fn an_identity_checked_removal_is_forwarded_to_the_inner_provider() {
        for recursive in [false, true] {
            let purged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let inner = RecordingProvider {
                content: Vec::new(),
                download_targets: std::sync::Mutex::new(Vec::new()),
                trash_note: None,
                purge_live: false,
                purged: purged.clone(),
            };
            let mut provider = CompressOverlayProvider::new(Box::new(inner), 3);
            let outcome = provider
                .rmdir_with_identity("/data/run", recursive, Some("ID-1"))
                .await;
            assert!(
                matches!(&outcome, Err(ProviderError::Other(m)) if m == "refused by the inner provider"),
                "{outcome:?}"
            );
            assert_eq!(
                *purged.lock().unwrap(),
                vec![format!(
                    "rmdir_with_identity:/data/run:{recursive}:Some(\"ID-1\")"
                )]
            );
        }
    }

    #[tokio::test]
    async fn a_download_stages_its_wire_on_disk_not_in_the_temporary_folder() {
        let payload = b"decompress me on disk, not in a tmpfs";
        let mut wire = make_header(MODE_STORED, payload.len() as u64);
        wire.extend_from_slice(payload);
        let inner = RecordingProvider {
            content: wire,
            download_targets: std::sync::Mutex::new(Vec::new()),
            trash_note: None,
            purge_live: false,
            purged: Default::default(),
        };
        let mut provider = CompressOverlayProvider::new(Box::new(inner), 3);

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("out.txt");
        provider
            .download("/docs/payload.txt", local.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), payload);
        #[cfg(unix)]
        crate::providers::private_temp::seen::written_privately(&local);

        let inner = provider
            .inner
            .as_any_mut()
            .downcast_mut::<RecordingProvider>()
            .unwrap();
        let targets = inner.download_targets.lock().unwrap();
        assert_eq!(targets.len(), 1, "one staged download: {targets:?}");
        assert_on_disk_scratch(std::path::Path::new(&targets[0]));
    }

    /// What a cut upload leaves, at every place it can be cut, is refused by both
    /// reads with the way out, and the file that was there stays whole. Passed
    /// through, it took its place; refused half way, it left it cut.
    #[tokio::test]
    async fn an_object_its_upload_was_cut_in_is_refused_by_every_read() {
        let photo = wire_for("photo.jpg", &b"not compressed again".repeat(50));
        let notes = wire_for("notes.txt", &b"a line that repeats itself\n".repeat(4000));
        assert_eq!((photo[4], notes[4]), (MODE_STORED, MODE_ZSTD), "setup");
        for (name, wire) in [("photo.jpg", photo), ("notes.txt", notes)] {
            let header = COMPRESS_HEADER_LEN;
            for kept in [
                4,
                5,
                header - 1,
                header,
                header + 1,
                header + 4,
                wire.len() / 2,
                wire.len() - 1,
                wire.len(),
            ] {
                let inner = RecordingProvider {
                    content: wire[..kept].to_vec(),
                    download_targets: std::sync::Mutex::new(Vec::new()),
                    trash_note: None,
                    purge_live: false,
                    purged: Default::default(),
                };
                let mut provider = CompressOverlayProvider::new(Box::new(inner), 3);
                let dir = tempfile::tempdir().unwrap();
                let local = dir.path().join(name);
                let path = local.to_str().unwrap();
                std::fs::write(&local, b"the file that was there").unwrap();
                let streamed = provider.download(name, path, None).await;
                let in_memory = provider.download_to_bytes(name).await;
                let case = format!("{name}, {kept} of {} bytes", wire.len());
                let left = std::fs::read_dir(dir.path()).unwrap().count();
                assert_eq!(left, 1, "{case}: a temporary stayed");
                if kept == wire.len() {
                    streamed.unwrap();
                    assert_eq!(std::fs::read(&local).unwrap(), in_memory.unwrap(), "{case}");
                    continue;
                }
                let there = std::fs::read(&local).unwrap();
                assert_eq!(there, b"the file that was there", "{case}");
                for (read, error) in [("file", streamed.err()), ("memory", in_memory.err())] {
                    let error = error.map(|e| e.to_string()).unwrap_or_default();
                    assert!(
                        error.contains("its upload was cut") && error.contains("Save the file"),
                        "{case}, to {read}: {error:?}"
                    );
                }
            }
        }
    }

    /// A sync says what it saw at the destination, and a file saved while the wire
    /// arrives stays whole: the overlay puts its file there only then. A download
    /// nobody compared replaces it as always.
    #[tokio::test]
    async fn a_file_saved_while_the_wire_arrives_is_kept_for_a_sync_only() {
        use crate::providers::seen_local::{expect, SeenLocal, CHANGED};
        for compared in [true, false] {
            let payload = b"from the server";
            let mut wire = make_header(MODE_STORED, payload.len() as u64);
            wire.extend_from_slice(payload);
            let inner = RecordingProvider {
                content: wire,
                download_targets: std::sync::Mutex::new(Vec::new()),
                trash_note: None,
                purge_live: false,
                purged: Default::default(),
            };
            let mut provider = CompressOverlayProvider::new(Box::new(inner), 3);
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("out.txt");
            std::fs::write(&local, b"old").unwrap();
            let _held = compared.then(|| expect(&local, SeenLocal::now(&local)));
            let saved = local.clone();
            let outcome = provider
                .download(
                    "/docs/out.txt",
                    local.to_str().unwrap(),
                    Some(Box::new(move |_, _| {
                        std::fs::write(&saved, b"saved by the user").unwrap();
                    })),
                )
                .await;
            let now = std::fs::read(&local).unwrap();
            if compared {
                let kept = outcome.expect_err("the saved file was replaced");
                assert!(kept.to_string().contains(CHANGED), "{kept}");
                assert_eq!(now, b"saved by the user");
            } else {
                outcome.unwrap();
                assert_eq!(now, payload);
            }
        }
    }
}
