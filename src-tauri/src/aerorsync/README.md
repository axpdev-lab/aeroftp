# aerorsync

**aerorsync** is AeroFTP's native Rust implementation of the rsync wire
protocol 31, an independent clean-room component of the Aero family.
Historical code name: Strada C / `rsync_native_proto`.

## Mission & scope

Speak rsync protocol 31 on the wire from pure Rust, so AeroFTP can deliver
byte-level delta sync on platforms where the stock `rsync` binary is not
readily available (Windows first-class) and as an opt-in accelerator on
Unix. Full rsync parity is the north-star of the roadmap, not a shipped
claim: the current scope is single-file transfers over SSH with the subset
documented in *Known limits* below.

`aerorsync` does **not** bundle or replace the `rsync` binary. Users with
`rsync` installed keep the classic `RsyncBinaryTransport` path (Unix only)
available inside the same `DeltaTransport` trait surface. `aerorsync`
complements that path; it does not supplant it.

## Notice & licensing

Licence: **`MPL-2.0 OR GPL-3.0-or-later`**, stated as an SPDX tag in every
file of the module, in the emitted crate's manifest, and in full in
[`LICENSING.md`](LICENSING.md), which also records the provenance evidence
behind it. The recipient chooses: MPL-2.0 to take the crate as a dependency,
GPL-3.0-or-later for the same files as they compile into AeroFTP. The emitter
refuses to produce a crate if any Rust source file is missing the tag.

This is an **independent, clean-room Rust re-implementation** of the rsync
wire protocol. No rsync source code was copied into this tree. That claim is
about the protocol, not about `scripts/aerorsync-emit.sh`: the emitter performs
a mechanical copy of these files into a standalone package, which is a build
step and not an independent re-implementation. The module depends only on
permissively-licensed Rust crates (`russh` and `ssh2` for SSH transport, `zstd`
and `flate2` for compression, `xxhash-rust`, `md-5`, `md4`, `sha1` and `sha2`
for hashing): it neither links against librsync nor
spawns the rsync binary.

The rsync project (rsync.samba.org) is GPL-3.0-or-later, and the GPL half of
the expression above makes compatibility unconditional (see the repo-level
[`LICENSE`](../../../LICENSE)). The wire protocol itself
(bytes on wire, handshake sequence, file-list format) is not copyrightable:
interface specifications are idea/method, not expression (Sega v. Accolade,
Oracle v. Google). Precedent of an rsync-named clean-room reimplementation
in a different language: OpenBSD's `openrsync` (2019→, BSD-licensed,
shipped as default on OpenBSD).

## Status

> Cargo feature `aerorsync` is compiled by default. The runtime mode
> (`auto`, `native` or `classic`, persisted in `native_rsync.toml`)
> **defaults to `auto` since `Z.1.5` (2026-05-12)** for fresh installs
> after the `AERORSYNC_HOST_KEY_ALGS` + russh
> `Preferred.key` follow-up closed the host-key algorithm negotiation
> asymmetry that had motivated the temporary OFF default in `aca4577c`.
> Existing installs keep the user-persisted value; a file written
> before the mode key existed maps its legacy `native_rsync_enabled`
> boolean to `auto` (true) or `classic` (false), and that key keeps its
> historical name for backward compatibility of persisted settings.
> The module ships with wire-protocol 31 parity for the
> single-file delta path on Linux, macOS and Windows. `Z.4.3.f6` (mux
> header/payload coalesce plus Windows `S_IFREG` synthesis) closed the
> last session-reuse deadlock in v3.8.5; `AerorsyncBatch` shares one
> SSH session across N files on every OS. POSIX access ACL (`-A`) is
> Linux-only at the provider metadata policy; Windows has no classic
> `rsync` binary fallback. `scripts/aerorsync-emit.sh` emits the module
> as a standalone crate: `.github/workflows/aerorsync-standalone.yml`
> checks and lints it on Linux, macOS and Windows and runs its own suite
> on Linux. The crate is not published yet.
>
> **Production dispatch (Blocco B closed 2026-04-26)**: `AerorsyncDeltaTransport`
> invokes stock `rsync --server` via `RemoteCommandFlavor::WrapperParity`
> only. The probe runs `rsync --version` and a missing binary maps to
> `RsyncError::RemoteNotAvailable` (soft classic fallback). The pin
> tests `remote_command::tests::{upload,download}_spec_is_always_wrapper_parity_for_production`
> guard the constructors from regressing to the dev helper. The
> `AerorsyncServe` flavor (and the `RemoteCommandSpec::aerorsync_upload` /
> `aerorsync_download` constructors) are kept alive exclusively for
> in-process mock tests and the `live_tests.rs` lane that runs the
> dev-only `/opt/aerorsync/bin/aerorsync_serve` binary under
> `#[cfg(all(test, feature = "aerorsync"))]`. Closure evidence in
> [`2026-04-26_Aerorsync_B2_Step5_Closure.md`](../../../docs/dev/roadmap/BACKUP-APPENDIX/2026-07-25_aerorsync-consolidation/APPENDIX-Y/archive/aerorsync-saga-2026-04/2026-04-26_Aerorsync_B2_Step5_Closure.md).
>
> The binary-rsync classic fallback stays available on Unix through
> `RsyncBinaryTransport` inside the same `DeltaTransport` trait surface,
> except for sessions whose password or private key is pinned in memory,
> which use full SFTP instead (see the Gating table).
> `SftpProvider::delta_transport()` dispatches cross-platform when the
> feature is compiled and the runtime toggle is enabled.

## Module scope

- **Protocol 31/32 wire format**: varint/varlong, preamble (client + server), file-list entries, signature phase (sum_head + sum_block), delta ops (literal + match + literals compressed with the negotiated compressor: zstd, or `zlibx` = raw deflate with `Z_SYNC_FLUSH` per record), summary frame, whole-file checksum trailer in the negotiated winner
- **Compressor advertisement = promise, not wish list**: we announce `zstd zlibx none`, not the stock rsync list `zstd lz4 zlibx zlib none`. The winner is the first name in **our** list that the peer also has (`compat.c::parse_negotiate_str`), so announcing a codec we cannot drive means losing against ourselves: with the stock list, a peer built with lz4 but without zstd made us pick `lz4`, for which no codec exists in the module, while `zlibx` sat one position below, implemented and measured. `none` at the tail makes the two lists intersect against every stock rsync, which always builds `none` into its list (`compat.c` `valid_compressions_items`), so a peer offering only codecs we reject gets uncompressed literals (working delta) instead of an empty intersection. The guarantee holds only while the peer advertises `none` too: a peer whose list was narrowed (for example with `RSYNC_COMPRESS_LIST`) to names we do not advertise shares nothing with ours, `negotiated_compression_algo` returns no winner and the driver falls to raw literals, while stock rsync on that peer refuses the negotiation itself (`Failed to negotiate a compress choice`, exit `RERR_UNSUPPORTED`). Plain `zlib` is refused for structural reasons: it couples the matched block into the compressor history (`token.c::see_deflate_token`) and decoding it needs `inflateIncomp`, a function rsync patches into the zlib it carries inside and that exists neither in the system zlib nor in any Rust crate. This is exactly why upstream created `zlibx`
- **First-class negotiated checksums (Y-RSC.3)**: xxh128, xxh3, xxh64, md5, md4 and sha1 are implemented in both roles and in both directions (block-strong signatures seeded + whole-file trailer/flist digest unseeded, semantics derived from rsync 3.2.7 `checksum.c`). The default advertisement stays `xxh128 xxh3 xxh64 md5 md4` (byte-pinned, md4 last-resort); sha1 is not advertised by default and becomes negotiable via `AEROFTP_RSYNC_CSUM_ALGOS=sha1`. A `none`, `sha256`, `sha512`, `xxhash` winner or an unknown name (override included) is `NegotiationFailed` after the preamble and before the file-list: in the integrated product it does not disable the verify. `none` as an unverified transfer mode remains an explicit design decision for a possible standalone crate, not for AeroFTP.
- **Multiplex framing** bidirectional, enabled after the preamble (`MPLEX_BASE = 7`)
- **Remote-shell mode** via SSH (`SshRemoteShellTransport`: libssh2 with key authentication, the russh leg with ssh-agent or password, see `prefers_russh_leg`), mandatory host key pinning
- **Single-file transfer** (batch / session reuse closed with `AerorsyncBatch`, P3-T01 W3)
- **Explicit sender/receiver role split** in the driver state machine
- **Product metadata profile**: the integrated command sends the literal `--server -ltprIze.iLsfxCIvu` (or the variant with `A` on Linux and `X` on Unix when those metadata are active). `-I` forces the explicitly requested transfer without the `-c` pre-pass; the delta trailer checksum still verifies the transferred file. It does not require and does not emit owner/group/devices (`-o -g -D`). The historical literals `-logDtp...` remain only for capture oracles.

## Gating

| Gate | Default | Effect |
|---|---|---|
| Cargo feature `aerorsync` | on | Compiles the native backend and the module tests; it can be disabled with `--no-default-features` for lean builds/debug |
| `settings::load_native_rsync_mode()` (runtime TOML) | `auto` (fresh installs since Z.1.5) | In `auto`/`native`, with the feature on and the host key fingerprint captured by the SFTP session, `SftpProvider::delta_transport()` returns `AerorsyncDeltaTransport`; if the fingerprint is missing or the transport cannot be built, `auto` falls back to classic while `native` does not use the binary and returns `None` (full SFTP); in `classic` it forces `RsyncBinaryTransport` on Unix or full SFTP on Windows. Exception on Unix, in `classic` and in the `auto` fallback alike: a session that logged in with a password (`pinned_password`) or whose private key is pinned in memory (`pinned_private_key`) never gets the binary, because `ssh -i` cannot use an in-memory key and OpenSSH always sends `none` first, so `classic_binary_fallback` (`providers/sftp.rs`) returns `None` and the transfer is full SFTP |
| `#[cfg(ci_lane3)]` on `driver_upload_live_lane_3_real_rsync_byte_identical` (+ streaming twin) | off | Enabled with `RUSTFLAGS='--cfg ci_lane3'` by the `lane3` job of `.github/workflows/aerorsync-protocol.yml`, on pushes and PRs to `main` that touch the module |

## How to exercise it

```bash
# Compile check with the feature on
cargo check  --features aerorsync

# Clippy (D warnings)
cargo clippy --features aerorsync --all-targets -- -D warnings

# Unit tests (against frozen transcripts captured from real rsync 3.2.7)
cargo test --features aerorsync --lib aerorsync

# Live greeting test against real rsync (requires env vars for the Docker fixture)
RSNP_TEST_REAL_SSH_KEY=.../ssh_key \
RSNP_TEST_REAL_HOST_FINGERPRINT=<sha256-hex> \
RSNP_TEST_REAL_REMOTE_UPLOAD_TARGET=/workdir/probe.bin \
cargo test --features aerorsync \
  aerorsync::live_tests::live_real_rsync_lane \
  -- --ignored --nocapture

# CI lane 3 full-upload byte-identical against rsync 3.2.7 in Docker
RUSTFLAGS='--cfg ci_lane3' \
cargo test --features aerorsync \
  driver_upload_live_lane_3_real_rsync_byte_identical
```

## Environment variables

All optional; without them, the behavior is the byte-pinned default.

| Variable | Where | Effect |
|---|---|---|
| `AEROFTP_RSYNC_CSUM_ALGOS` | `native_driver.rs` | Replaces the list of announced checksums (for example `sha1`) |
| `AEROFTP_RSYNC_COMPRESS_ALGOS` | `native_driver.rs` | Replaces the list of announced compressors |
| `AEROFTP_RSYNC_SERVER_FLAGS` | `remote_command.rs` | Replaces the compact flag string of `rsync --server`, to probe non-stock remote wrappers |
| `AEROFTP_WIRE_DUMP_DIR` | `native_driver.rs`, `ssh_transport.rs`, `russh_session_transport.rs` | Diagnostics: writes the channel bytes and the remote command line into that folder |
| `AEROFTP_DEFLATE_CAPTURE` | `tests.rs` | Test: rsync 3.1.3 capture folder for the `zlibx` oracle |
| `AEROFTP_ISSUE_658_SOURCE_PATH` | `native_driver.rs` | Manual test #658: large incompressible source |
| `RSNP_TEST_REAL_*`, `RSNP_TEST_ONLY_CSUM_ALGO` | `live_tests.rs` | Live tests: key, host, port, fingerprint, remote targets, lane requirement, single checksum |

## Test status

- **777 test functions** in the module (static count of `#[test]` and `#[tokio::test]` as of 2026-11-26, including 17 `#[ignore]` and 16 under `ci_lane3`), against real bytes of frozen rsync 3.2.7 and against the byte oracle captured from rsync 3.1.3: wire, protocol, zstd and deflate compression, file-list, delta ops, summary frame, xattr, ACL and provider/probe policy pins
- **8 live tests** `#[ignore]` on the negotiated checksum matrix (xxh128, xxh3, xxh64, md5, md4, sha1) that drive the production upload and download transports, plus the live tests for Docker fixtures + **3 live benchmarks** `#[ignore]` (`aerorsync_bench_*`, direct comparison with native rsync on the same harness)
- **15 CI tests** `ci_lane3` against real stock rsync 3.2.7 in Docker: byte-identical upload (sha256 match), streaming upload, symlinks in both directions, checksum and compressor fallback, `user.*` xattr inline / out-of-band / binary with NUL / empty, batch paths, symlink without inherited xattr, and POSIX access ACL with named user + mask in both directions. The sixteenth test under `ci_lane3`, `driver_upload_streaming_live_issue_658_incompressible`, is `#[ignore]` and is run by hand with `AEROFTP_ISSUE_658_SOURCE_PATH`
- **1 dedicated deflate lane** in `.github/workflows/aerorsync-protocol.yml`: Docker fixture with client and server both pinned to rsync 3.1.3 protocol 31, which is the vintage without zstd, plus the captured byte oracle that pins the framing of the `zlibx` tokens

## Known limits (to close)

1. ~~**Stock rsync interop**: production dispatch still uses `aerorsync_serve`~~ Done: Blocco B closed on 2026-04-26. Production dispatch uses stock `rsync --server` (WrapperParity); pin tests in `remote_command::tests`. Live gate green with sha256 match against rsync 3.4.1.
1a. ~~**Multi-chunk DEFLATED_DATA splitting (S8j)**: cap 16 KiB per literal~~ Done (2026-04-26): `send_delta_phase_single_file` splits the zstd blobs beyond `MAX_DELTA_LITERAL_LEN` into N consecutive DEFLATED_DATA (mirror of `token.c::send_zstd_token`). Live 1 MiB upload against rsync 3.4.1 passes with sha256 match in ~330 ms.
2a. ~~**256 MiB in-memory cap upload-side** (`AERORSYNC_MAX_IN_MEMORY_BYTES`)~~ Done (P3-T01 W1.3 + #658): `upload_inner` opens the source as `tokio::fs::File` and streams it through `drive_upload_through_delta_streaming`. #658 completes the streaming up to the wire: each slab is planned, compressed, encoded into tokens and written into a mux frame before the next read. The RSS peak is therefore `O(read_slab + codec_state + mux_payload + n_blocks)`, where `n_blocks` is the number of blocks of the remote baseline: its signature table is held twice, as the received sum blocks (`read_signature_blocks`) and as the engine's signature vector (`wire_sigs_to_engine`), and is empty for an absent target (`block_size == 0`). No raw/compressed generation remains proportional to `source_len`, also for a baseline without matches.
2b. ~~**256 MiB in-memory cap download-side**~~ Done (P3-T01 W2.5): `download_inner` opens the local baseline as `FileBaseline` for the `CopyBlock` dispatch and the reconstructed bytes flow through `StreamingAtomicWriter` (`<target>.aerotmp` → `finalize` with atomic rename). The `AERORSYNC_MAX_IN_MEMORY_BYTES` cap is removed. RSS scales with `O(baseline + writer_buffer)` instead of `O(baseline + reconstructed)`. Y-RSC.5: signature phase streams via `send_signature_phase_from_baseline` (no bulk `tokio::fs::read`); peak RSS `O(block_size + writer_buffer + n_blocks)`. The baseline bytes are read one block at a time, but the signature table is not streamed: `sum_blocks` holds one entry per baseline block, all of them are encoded into a single MSG_DATA payload of `n_blocks * (4 + s2length)` bytes, and the table stays in `sent_signatures` for the rest of the file. **W2.1** (additive): `BaselineSource` trait + `FileBaseline` + `MemoryBaseline`. **W2.2** (additive): `apply_delta_streaming(baseline, ops, block_size, writer) -> io::Result<u64>` with bit-for-bit parity pins against `delta_engine::apply_delta`. **W2.3** (additive): `StreamingAtomicWriter` in `streaming_writer.rs`, kill-9 invariant: a drop without finalize leaves the temp orphaned and the original `target` intact. **W2.4+W2.5** (refactor): `drive_download_through_delta_streaming(spec, baseline, writer, adapter, bridge)` accepts the writer as a `&mut (dyn AsyncWrite + Send + Unpin)` parameter. The caller keeps full ownership of the `StreamingAtomicWriter` to call `finalize(mode, mtime)` after the driver returns. The 3 existing mock download tests (`driver_download_delta_*`) remain the non-regression of the bulk path.
3. ~~**Session reuse**: each file opens a new SSH session~~ Done (P3-T01 W3, `AerorsyncBatch` in `delta_transport_impl.rs`): one SSH session wraps N files, used by sync-tree core, DAG serial lane and CLI sync. Validated live (Z.1.1, smoke KPI).
4. **Functional scope**: single-file delta accelerator, not a full replacement for rsync. The categories below must not be lumped into a single backlog (see `docs/PROTOCOL-RSYNC-COMPARE.md`, operational taxonomy). **(a) Out of scope by design of the integrated product**, because the authority lives at another layer, requires privileges incompatible with the desktop product or is another transport: recursive tree sync, `--delete*`, `--backup`, `--link-dest` (deletion and retention belong to AeroSync/AeroCloud, with the v4.1.6 AUDIT-03 gates), `--inplace` / `--append` / `--partial-dir` (the write strategy belongs to `StreamingAtomicWriter`), wire filters `--exclude` / `--include` / `--files-from`, daemon mode `rsync://`, owner/group (`-o`/`-g`) and device/special files (`-D`). **(b) Gates of the future multi-entry session and of the standalone evaluation**, not promises of the integrated single-file path: hardlink (`-H`, requires a tree-scope device/inode map) and directory default ACL. **Supported**: symlinks end-to-end on Unix; **`user.*` xattr (`-X`) on Unix** with production opt-in and soft ENOTSUP by default; **POSIX access ACL (`-A`) on Linux** with read/apply on the same fd, named user + mask live in both directions and Linux-only production opt-in. A source ACL read error is hard; ENOTSUP in apply stays soft by default; symlinks and non-Linux do not enter the ACL path. An analogous opt-in `--sparse` on the local delta path is also supported. **`--mkpath` is NOT implemented**.

## Boundary

The module imports nothing from the application: no line
`crate::<application module>` exists here, and the test that measures it is
`tests::aerorsync_module_imports_nothing_from_the_app`, which scans the
flat folder and also rejects the forms that a blind scan would not
see (grouped imports, `super::super::`, `path` attribute, inclusion
macros, subfolders).

The only other shared source is `src-tauri/src/ssh_client_config.rs`, a
neutral SSH policy that does not read application state. The emitter copies it
to the standalone crate root, so `crate::ssh_client_config` resolves to the same
source in both builds without depending on the rest of the application.

Everything the application must see goes through
`src-tauri/src/aerorsync_adapter/`: there live the `impl` of
`DeltaTransport` and `DeltaBatch` for the remote transport and for the local
one, the construction of a transport from a profile (`config.rs`) and the
maps toward `RsyncError`, `RsyncStats` and `RsyncCapability` (`errors.rs`).
The adapter in turn declares its own perimeter with
`aerorsync_adapter::tests::aerorsync_adapter_declares_its_imports`: on one
side the application imports, on the other the submodules of the module it
touches, which are the minimal public surface the crate will have to
expose when it is extracted.

## Module files

List aligned with `mod.rs` (one line per file, from the file's head doc).

- `acl_fs.rs`: local POSIX.1e ACL I/O (B2)
- `delta_engine.rs`: delta engine with rolling checksum + block matching, entered the module with tranche A1
- `delta_transport_impl.rs`: `AerorsyncDeltaTransport`, its crate-owned entry points and `AerorsyncBatch` for session reuse; the `impl DeltaTransport` lives in the adapter (see Boundary)
- `engine_adapter.rs`: bridge between the native protocol layer and the delta engine
- `engine_protocol_types.rs`: protocol-shape types left after Y-RSC.8
- `events.rs`: out-of-band mux events, `EventSink`, `AerorsyncEvent::notice()` and `WarningCollector`
- `fallback_policy.rs`: fallback policy matrix (A5)
- `fixtures.rs`: golden fixtures derived from the real wrapper capture
- `frame_io.rs`: length-prefixed stdio framing of the prototype transport
- `live_tests.rs`: opt-in live tests against a real server, driven by environment variables
- `local_transport.rs`: local-to-local delta transport (Z.2.1)
- `mock.rs`: in-process mock transport
- `mod.rs`: module declaration + `aerorsync` gating
- `native_driver.rs`: upload/download state machine on the real wire
- `progress.rs`: driver progress contract (`ProgressSink`)
- `real_wire.rs`: rsync 31/32 wire format, encode/decode
- `remote_command.rs`: remote command line in remote-shell mode
- `russh_session_transport.rs`: russh SSH session transport for the batch path
- `shell_escape.rs`: POSIX escaping for SSH `exec` command lines
- `ssh_transport.rs`: live SSH transport
- `streaming_writer.rs`: `StreamingAtomicWriter` and the atomic write helpers
- `tests.rs`: module unit tests against the frozen transcripts
- `transport.rs`: transport abstraction
- `types.rs`: core types
- `xattr_fs.rs`: local extended attribute I/O (B3)

Total: 25 `.rs` files + `capture/` harness.

## Cross-reference

- **Assessment 22 Apr 2026**: `docs/dev/roadmap/BACKUP-APPENDIX/2026-07-25_aerorsync-consolidation/APPENDIX-Y/archive/strada-c-replan-2026-04-21/strategic/2026-04-22_Native_Rsync_Assessment.md`
- **Windows promotion plan**: `docs/dev/roadmap/BACKUP-APPENDIX/2026-07-25_aerorsync-consolidation/APPENDIX-Y/archive/strada-c-replan-2026-04-21/tasks/PR-T11_Native_Rsync_Cross_OS.md`
- **Y production roadmap**: `docs/dev/roadmap/BACKUP-APPENDIX/2026-07-25_aerorsync-consolidation/APPENDIX-Y/archive/strada-c-replan-2026-04-21/strategic/2026-04-22_P1-T03_ROADMAP_Produzione_Evoluzione.md`
- **Public trait `DeltaTransport`**: `src-tauri/src/delta_transport.rs`
- **Classic fallback adapter**: `src-tauri/src/delta_transport.rs` (`RsyncBinaryTransport`), on the plumbing of `src-tauri/src/rsync_over_ssh.rs`
- **Production dispatcher**: `src-tauri/src/providers/sftp.rs::delta_transport()`
