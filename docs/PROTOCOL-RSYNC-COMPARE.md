# AeroRsync vs rsync: Reference Guide

Public reference for technical questions of the form "what is AeroRsync compared to rsync?". No total-parity claim: the comparison is honest and mapped to actual code state (`src-tauri/src/aerorsync/`, module README, `aerorsync` 0.0.x crate on crates.io).

Stable public reference for external communication on the relationship between rsync and AeroRsync. Tracks shipping behaviour, not internal roadmap identifiers.

---

## Official positioning (canonical tagline)

> **"Native rsync protocol 31 in pure Rust on SFTP. Cross-OS (Linux, macOS, Windows): no rsync binary required on the client, byte-identical against stock rsync 3.2.7."**

This is the official AeroFTP phrasing to use verbatim in README, product pages, mail and public answers. Decomposed:

| Fragment | Precise meaning |
|---|---|
| **Native rsync protocol 31** | Implements wire protocol 31 (encode/decode 31/32) speaking bytes-on-wire identical to rsync 3.2.x / 3.4.x. Not a separate protocol "inspired by rsync". |
| **in pure Rust** | Zero linking to librsync, zero `Command::new("rsync")`, zero MSYS2 / Cygwin / WSL. Only permissive Rust dependencies (russh, ssh2, zstd, xxhash-rust). |
| **on SFTP** | AeroRsync is wired as the `delta_transport()` of AeroFTP's **SFTP provider**, not a separately exposed protocol in the registry. It is the delta accelerator that, behind an SFTP/SSH server, talks to standard `rsync --server`. |
| **Cross-OS (Linux, macOS, Windows)** | The Cargo feature `aerorsync` compiles and runs on all three. On Windows it is the only delta-sync path possible for AeroFTP (`RsyncBinaryTransport` is `#[cfg(unix)]`). The runtime toggle is **ON by default** (`Auto` mode) since v3.8.0: the host-key algorithm negotiation asymmetry between the libssh2 leg and the russh leg was resolved in May 2026, after which the toggle was flipped. The handful of `#[cfg(unix)]` directives that remain inside `aerorsync/` are limited to Unix-only test gates and to POSIX file-mode preservation helpers with explicit non-Unix fallbacks: they do not block a Windows build. |
| **no rsync binary required on the client** | The user system does not need `rsync` installed. The *remote server* does, because AeroRsync speaks to standard `rsync --server`. |
| **byte-identical against stock rsync 3.2.7** | Verified by CI test `driver_upload_live_lane_3_real_rsync_byte_identical` (gated `RUSTFLAGS='--cfg ci_lane3'`), 1 MiB upload in Docker, output sha256 match, `phase == Complete`, `bytes_sent >= payload`. Plus 985 executed tests in the suite (1001 selected, 16 ignored), part of them against rsync 3.2.7 frozen bytes and the others on constructed input. The workflow fails the job below 985. **The version matters and used to be stated wrong here:** lane 3 runs `aeroftp-rsync-real` on port 2224, a Debian bookworm image carrying **rsync 3.2.7**. The 3.4.1 number belongs to the *other* fixture, `aeroftp-delta-sync-fixture` on port 2222 (Alpine 3.19), which serves the `integration_delta_sync` product-path job. Both are real and both run in CI; attributing the neighbour's version to lane 3 was the error. |

Everything below expands this positioning into operational detail.

---

## TL;DR: one sentence per project

- **rsync** is the de-facto standard utility for Unix delta sync since 1996, written in C, with a public wire protocol (versions 27-32), a system binary and an optional daemon. Maintainer: rsync.samba.org, GPL-3.0-or-later.
- **AeroRsync** is a **clean-room Rust reimplementation** of rsync's *wire protocol 31* only, developed inside AeroFTP (module `src-tauri/src/aerorsync/`, historical code-name "Strada C"). Purpose: talk bytes-on-wire directly to a real remote `rsync --server`, **without depending on the rsync binary on the local machine**. The **public `aerorsync` crate on crates.io is not yet developed**: it is a **name reservation (0.0.x) on roadmap**, zero public API. Real development is happening inside AeroFTP; the crate will be extracted as an independent component only after closing the three promotion gates (stock-rsync interop green end-to-end, dependency direction inverted AeroFTP→aerorsync, separate clean-room commit history).

**Relationship**: AeroRsync **does not replace** rsync, **it talks to** rsync. It is a native wire-31 client that lets AeroFTP do delta sync to a standard `rsync --server` even where the local `rsync` binary does not exist or is not desirable (Windows first).

---

## Full comparison table

| Dimension | rsync (upstream) | AeroRsync (AeroFTP module) | Notes |
|---|---|---|---|
| **Software type** | System binary + optional library | In-process Rust module inside AeroFTP (aerorsync 0.0.x crate = name only) | rsync is an executable; AeroRsync is code linked inside the app |
| **Language** | C | Rust | **23 `unsafe` blocks in the module**, all POSIX calls with no Rust equivalent and each carrying a `SAFETY` note: 11 in `xattr_fs.rs` (the `l*xattr` family, and `fsetxattr` for the directories of a tree download, written through the handle that was checked), 6 in `acl_fs.rs` (`acl_get_fd` / `acl_set_fd` / `PosixACL::from_raw`, and `acl_set_file` for a directory's default ACL, stored with its own mask because posix-acl recalculates it on every write), 3 in `delta_transport_impl.rs` (`utimensat`, `getpwuid_r`, `getgrgid_r`), and 3 in `streaming_writer.rs` (`fchmod` on the still-open temp fd before ACL apply, and `statfs` with the read of the buffer it fills, which keeps the lock on the temp file off NFS). No pointer arithmetic, no hand-rolled parsing in unsafe: every wire byte is decoded in safe Rust. This row used to read "no unsafe in the module", which was measurably wrong, and a memory-safety claim is the last place to round a number |
| **License** | GPL-3.0-or-later (`rsync.h`: version 3, or any later version) | `MPL-2.0 OR GPL-3.0-or-later` | Stated in `src-tauri/src/aerorsync/LICENSING.md` and as an SPDX tag on every Rust file in the module. The old cell said GPL-3.0-only and called that aligned with AeroFTP. AeroFTP is GPL-3.0-or-later, and the module is the dual expression above |
| **Code origin** | Tridgell et al., 1996 | Clean-room 2026, zero copy from rsync sources | Analogous precedent: openrsync (OpenBSD, 2019, BSD-licensed) |
| **Maturity** | ~30 years, production standard | Pre-1.0, runtime toggle ON by default since v3.8.0 | aerorsync crate stays `0.0.x` until stock-rsync interop is green end-to-end on all targets |
| **Wire protocols supported** | 27, 28, 29, 30, 31, 32 with negotiation | 31/32 only (subset of 31, encode/decode 31/32) | rsync must dialog with ancient installs. AeroRsync speaks to rsync 3.1.x as well as 3.2.x / 3.4.x (see the row on peers without negotiated strings); a protocol-30 peer (rsync 3.0.x) is refused before any data moves and the file goes over a plain SFTP transfer without delta, which is the fallback on every platform once the native path is the delta transport. The refusal is remembered for thirty minutes per host, port and user, so a sync batch against such a server opens one refused session, not one per file |
| **Transport** | SSH remote-shell, native rsyncd (`rsync://`), local pipe, batch mode | Native wire client over SSH remote-shell (`SshRemoteShellTransport` or `russh_session_transport`); a separate `LocalDeltaTransport` accelerates local-to-local AeroFTP sync | No `rsync://` daemon or rsync batch-file compatibility; local delta is an application adapter, not a local wire-protocol server |
| **SSH authentication** | SSH key, password, agent, GSSAPI, anything supported by `ssh(1)` | SSH key, password, and SSH agent (Unix `SSH_AUTH_SOCK`, via the russh leg); host-key pinning **mandatory** | Password-backed SFTP profiles now enter the native transport with cross-leg host-key pinning. SSH agent auth resolves identities from a running agent on Unix (Windows Pageant / named-pipe is a follow-up). GSSAPI and keyboard-interactive remain out of scope. |
| **rsyncd mode (`rsync://`)** | Yes, full daemon + password auth | No | **Out of scope by design**: a different transport, not a missing piece of the wire-31 client |
| **File-level checksum** | MD5 (modern default) / xxh3 / xxh128 / MD4 (legacy) | Negotiated: xxh128, xxh3, xxh64, md5, md4 (advertised in that order), plus sha1 reachable via `AEROFTP_RSYNC_CSUM_ALGOS`; MD5, the protocol default, with a peer that negotiates nothing | The whole-file trailer is computed and **verified** for every implemented winner, in both directions; all six are covered live against a real peer. An unsupported or `none` winner is rejected pre-commit (`NegotiationFailed`) and cannot disable verification in the integrated product. Checksum `none` as an unverified transfer mode remains a later explicit design decision for a standalone crate, not for AeroFTP. **sha1 depends on the peer's vintage**: rsync 3.2.7 advertises `xxh128 xxh3 xxh64 md5 md4 sha1 none`, rsync 3.4.1 advertises the same list **without sha1** - upstream dropped it. Forcing sha1 against 3.4.1 gets `requested action not supported (code 4) at compat.c(405)`, which is the peer refusing, not AeroRsync failing |
| **Block-level checksum (signature phase)** | Rolling Adler-32 + MD5/MD4 strong hash | Rolling Adler-32 + the negotiated strong hash (xxh128 / xxh3 / xxh64 / md5 / md4 / sha1), classic `sum_head` / `sum_block` | Rolling is identical. The block-strong seeding mirrors rsync 3.2.7 `checksum.c`: md4 appends the four-byte seed (builtin `get_checksum2`), sha1 prepends it (EVP path) |
| **Literal compression** | Advertises `zstd lz4 zlibx zlib none` | Advertises **`zstd zlibx none`**, and drives every name it advertises. Multi-chunk DEFLATED_DATA splitting >16 KiB | The winner is the first name in **our own** list the peer also advertises, exactly as `compat.c::parse_negotiate_str` computes it, which makes the advertisement a promise rather than a wish list: mirroring stock's list verbatim meant a peer built with `lz4` but without zstd handed us `lz4`, for which there is no codec here at all, while `zlibx` sat one position lower, implemented and measured. `none` is listed last, and every stock rsync builds `none` into its own list, so against a stock peer the two lists always intersect and a peer offering only codecs we decline lands on uncompressed literals, which is a working delta transfer, instead of an empty intersection. A peer whose list was narrowed without `none` (`RSYNC_COMPRESS_LIST`) can share nothing with ours: there is then no winner, our side falls to raw literals and the stock peer refuses the negotiation itself. zstd mirrors `token.c::send_zstd_token`; `zlibx` is raw deflate on one session-wide stream with the four-byte `Z_SYNC_FLUSH` tail the sender strips and the receiver re-appends, pinned against a captured **rsync 3.1.3** wire oracle that runs in CI. Both families share the same outer `TOKEN* / DEFLATED_DATA / END` grammar; only the payload codec and its flush boundaries differ |
| **Why not plain `zlib`** | Its own default before 3.2.0 | Declined, and structurally rather than for effort | `zlib` feeds matched block data through the compressor history on both ends (`token.c::see_deflate_token`), so the decoder needs `inflateIncomp`, a function rsync patches into the zlib it bundles. It is in neither the system zlib nor any Rust crate, which is why upstream split `zlibx` out in the first place: the rsync man page describes zlibx as zlib "with matched data excluded from the compression stream (to try to make it more compatible with an external zlib implementation)". Supporting it would mean owning an inflate implementation, so instead we never negotiate it |
| **Peers without negotiated strings (rsync 3.0.x / 3.1.x)** | The client reads the server's compat flags first and exchanges algorithm lists only if they carry `CF_VARINT_FLIST_FLAGS`; otherwise MD5 and classic flag bytes, and `-z` means legacy `zlib` | Same order, measured against rsync 3.1.3: the protocol version alone, then the compat flags, then lists only when negotiated. Without them: MD5 for block sums and the whole-file trailer (verified), classic one- or two-byte file-list flags, and `--new-compress` on the server argv so compression is `zlibx` rather than `zlib`. An endpoint is remembered per host, port and user, so only its first session pays the reopen with `--new-compress`; should a remembered endpoint fail under `--new-compress`, the entry is dropped and the session retried once with the original argv | Until 2026-09-24 the client sent its lists together with its version; rsync 3.1.3 read them as data and exited with code 12, and the fallback, a plain SFTP transfer without delta, hid it. Both directions now run natively and are exercised in CI against a rsync 3.1.3 server |
| **Literal compression: `lz4`** | Supported when built with liblz4 | Not implemented, and **not advertised** | Previously advertised and ranked above `zlibx` by stock's ordering, which is the shape of the bug described above |
| **Transfer granularity** | Recursive tree sync with a single invocation | **Single-file delta transfer per invocation** | Each file has its own protocol exchange; `AerorsyncBatch` reuses one SSH session across file pairs (see *Session reuse* below) |
| **Preserved metadata** | perms, owner, group, mtime, atime, symlinks, hardlinks, xattrs, ACL, sparse, devices | mtime, base perms via atomic finalize, **symlinks on unix** (single-file, both directions), **`user.*` xattrs on Unix** (`-X`), and **POSIX access ACL on Linux** (`-A`), all against stock rsync; **no owner/group/device/special files** | Production sends `-ltprcz` (plus `A`/`X` when those metadata bits are on), never `-o -g -D`. File-list entries therefore omit uid/gid. A source symlink is detected by `lstat` and never followed, emitted as an `S_IFLNK` file-list entry carrying the target; the receiver materialises it create-temp-then-rename. Linux production opts into `-A`; Unix production opts into `-X`. ACL reads and applies use the already-open fd and never follow a symlink. **Directory default ACL awaits recursive entries.** Hardlink remains structurally blocked on recursive scope. See the taxonomy below |
| **Filters (`--exclude` / `--include` / `--files-from`)** | Full suite, regex-like, patternfile | None at wire level | **Out of scope by design**: AeroFTP filters one layer up (`.aeroignore`, fail-closed since v4.1.6). The residual cost is session count, not correctness, and `AerorsyncBatch` absorbs most of it |
| **Special modes (`--delete`, `--inplace`, `--append`, `--partial-dir`, `--sparse`, `--mkpath`)** | All supported | A `--sparse` analogue (opt-in hole-punched destination writes on the local delta path) is available. `--delete`, `--inplace`, `--append`, `--partial-dir` are **out of scope by design**. `--mkpath` is **not implemented** - this document used to claim it was | Deletion and retention are owned by the sync layer with its own v4.1.6 gates; the destination write strategy is owned by `StreamingAtomicWriter`, whose kill-9 invariant `--inplace` would weaken. The sparse analogue turns all-zero chunks into filesystem holes with the same atomic / kill-9 invariants as the dense write; output reads back byte-identical |
| **Destination atomic writes** | `.~tmp~<random>` with final rename (default), `--inplace` optional | `.aerodelta.aerotmp` with atomic rename via `StreamingAtomicWriter` (P3-T01 W2.3), kill-9 invariant guaranteed | Equivalent behavior, different temp names |
| **Streaming I/O (RSS bound)** | Always streaming, RSS bound `O(block_size)` | Streaming both upload (P3-T01 W1.2 `drive_upload_through_delta_streaming`) and download (P3-T01 W2.5 `apply_delta_streaming`). Y-RSC.5 streaming signatures (`send_signature_phase_from_baseline`) | Peak RSS `O(block_size + writer_buffer + n_blocks)` on download and `O(read_slab + codec_state + mux_payload + n_blocks)` on upload: the file bytes stream, the signature table (one entry per baseline block) is held in memory; 4 GiB sparse RSS acceptance test |
| **Session reuse** | Yes, one SSH session covers the entire dir | Available via `AerorsyncBatch` (W3, 2026-05-01): one SSH session for N file pairs | See `AerorsyncBatch` in `src-tauri/src/aerorsync/delta_transport_impl.rs` and `impl DeltaBatch for AerorsyncBatch` in `src-tauri/src/aerorsync_adapter/delta_transport.rs` |
| **Cross-platform** | Linux/macOS/BSD native. Windows = MSYS2 / Cygwin / WSL (no official native installer) | Linux / macOS / **Windows first-class** (the main reason for existing) | On Windows AeroRsync is the only delta-sync option for AeroFTP |
| **Distribution** | OS package, everywhere on Unix | In-process inside AeroFTP, **no runtime external dependency** | AeroFTP user does not install rsync, nor AeroRsync separately |
| **Tests against real rsync servers** | Community test suite + buildbot | **985** executed tests in the suite (1001 selected, 16 ignored), part of them against **rsync 3.2.7 frozen bytes** and the others on constructed input; **19** CI lane 3 live tests vs stock **rsync 3.2.7** in Docker (gated `RUSTFLAGS='--cfg ci_lane3'`), including byte-identical upload, bidirectional named-user ACL preservation, unsupported checksum fallback, and a tree download whose local basis changes while its request is out (redone with full-length sums); 8 live tests across the negotiated checksum matrix driving the production transports; 3 `#[ignore]` comparative benchmarks | Measured with the workflow's own command on the B3a tree download ([#1648](https://github.com/axpdev-lab/aeroftp/pull/1648)). `.github/workflows/aerorsync-protocol.yml` fails the job below 985. Blocco B closed 2026-04-26: production dispatch uses stock `rsync --server` (`RemoteCommandFlavor::WrapperParity`) |
| **Default enabled in AeroFTP** | N/A (AeroFTP does not spawn it in production) | **Yes, mode `auto` since v3.8.0**. Native is attempted first. The stock `rsync` binary replaces it only on Unix, and only when the native transport cannot be constructed or the parent session did not pin a host key. A native session that then fails does not start that binary: a download, and an upload that has sent no data yet, becomes a plain SFTP transfer, with no delta, on every platform. An upload that fails after its data began to leave is an error and is not written again the ordinary way, and so is a symbolic link that did not arrive. Hard refusals (host-key mismatch and the other non-transient protocol faults) are shown and not retried | Mode `native` never uses the stock binary. Mode `classic` is the binary on purpose. The cross-OS host-key asymmetry that previously kept the toggle off was resolved in May 2026 |
| **Daemon / server-side** | Yes (`rsync --daemon`, `rsyncd.conf`) | **None.** The legacy RSNP server stack (`SessionDriver`, session, planner, server, frame codec, and the `aerorsync_serve` dev binary) was retired in v4.1.6; AeroFTP production talks only to standard `rsync --server` | No intention to write an "AeroRsync server" daemon. Retiring the parallel stack removed the only code path that was not exercised against stock rsync |
| **Identity in AeroFTP code** | Invoked by `rsync_over_ssh.rs` (`RsyncBinaryTransport`) | Module `src-tauri/src/aerorsync/` (`AerorsyncDeltaTransport` impl `DeltaTransport`) | Both implement the same `DeltaTransport` trait, runtime choice |

---

## Operational taxonomy: what one does, what the other does, what both do

**Only rsync, AeroRsync no.** This list is split in two on purpose, because the two halves do not mean the same thing. The first half is **not a backlog**: it is work AeroFTP deliberately does at another layer, or a different transport altogether, and re-implementing it at the rsync wire level would duplicate or actively weaken an authority that already exists. The second half is the real, incremental parity gap.

### First, name the frame

"Out of scope" is meaningless without saying *out of scope of what*, and for most of the first list the honest answer is "of **AeroFTP the product**". The sentence holding that list up is *"AeroFTP already does this one layer up"* - and that sentence is true only while AeroRsync lives inside AeroFTP. A library consumer has no AeroSync owning the tree, no `.aeroignore`, no `StreamingAtomicWriter`. For them `--delete` is not delegated to a better-placed authority; it simply does not exist.

That matters because extracting `aerorsync` as a standalone crate is a stated intention - **with no date and no public commitment**. The moment it is extracted, "another layer owns it" stops being an answer for part of this list, and only for part: some entries are architectural boundaries that hold in either frame.

| Capability | Inside AeroFTP (today) | In a standalone crate (if ever extracted) |
|---|---|---|
| Recursive tree sync | another layer owns it (AeroSync / AeroCloud) | **real backlog** - already tracked as capstone Y-RSC.7 |
| Wire-level filters | another layer owns it (`.aeroignore`) | **backlog**, follows recursive scope |
| `--delete` / `--backup` / `--link-dest` | another layer owns it, with v4.1.6 safety gates | **backlog**, follows recursive scope |
| `--inplace` / `--append` / `--partial-dir` | `StreamingAtomicWriter` owns the write strategy | **backlog** - a consumer picks its own strategy, so these become options |
| Daemon mode `rsync://` | different transport | **still out of scope** - an architectural boundary, not a layering one |
| Protocols 27-30 | deliberate protocol-31-only design | **still out of scope**, same reason |
| hardlink (`-H`) | structurally blocked without tree scope | unblocks by itself once recursive scope lands |
| Checksum `none` (unverified transfer) | rejected pre-commit in the integrated product | **later explicit design decision** |

The first four rows change column. The next two do not, and that is the useful distinction: daemon mode and old-protocol compatibility are design decisions that would survive extraction, while tree scope and everything hanging off it is deferred work that is currently *invisible* because AeroFTP happens to cover it elsewhere.

Read with a library author's eyes, the old flat list undersold the ambition: "out of scope by design" reads as "we will never do this", when for half the entries it means "the product does not need it from this layer". Conditional wording is deliberate throughout - nothing here is a roadmap commitment.

Recursive native rsync tree scope remains a proposal. Product tree sync already exists through AeroFTP's planner and per-file delta accelerator; it does not turn the native protocol engine into a recursive rsync replacement.

### Out of scope by design (owned at another layer, or a different transport)

- **Recursive directory sync with `--archive`.** AeroRsync is a single-file delta accelerator, wired as the `delta_transport()` of the SFTP provider: it transfers one file per invocation and does not own a tree. Enumeration, scheduling, progress and retention for a tree belong to AeroSync / AeroCloud and the DAG transfer engine.
- **`--delete`, `--backup`, `--link-dest`.** Deletion and retention authority lives at the sync layer, together with its safety gates - the scan-completeness gating and the archive-before-propagated-delete helper, both hardened in v4.1.6 (AUDIT-03). Implementing `--delete` at wire level would install a second, weaker deletion authority *underneath* the one that was just hardened. The accurate statement is "AeroFTP deletes at the sync layer, with its own gates", not "AeroRsync lacks `--delete`". (`--link-dest` additionally depends on hardlink support, item 5 below.)
- **`--inplace`, `--append`, `--partial-dir`.** The destination write strategy is owned by `StreamingAtomicWriter`: write to `.aerodelta.aerotmp`, then atomic rename, with a kill-9 invariant. `--inplace` would specifically *weaken* that invariant rather than add a capability.
- **Filters `--exclude` / `--include` / `--files-from` at wire level.** AeroFTP applies filters one layer up (`.aeroignore`, which v4.1.6 made fail-closed), so the behaviour is covered. What is genuinely lost is not correctness but session count: rsync sends one file list for a whole tree, AeroFTP enumerates and invokes per file. `AerorsyncBatch` (one SSH session for N file pairs) absorbs most of that cost. If wire-level filters ever become worth doing, they are worth doing as part of recursive tree scope, not on their own.
- **Daemon mode `rsync://`** with rsyncd modules and `rsyncd.secrets`. A different transport - daemon protocol, module configuration, its own authentication - not a missing piece of the wire-31 client. Nothing in the current design blocks it; whether AeroFTP should speak to public rsync mirrors is a product decision carrying its own security surface (daemon auth, module traversal), and it would arrive as a feature, not as a parity fix.
- **Batch mode (`--write-batch` / `--read-batch`)**, distinct from AeroFTP's SSH session reuse, which is also called "batch".
- **SSH agent forwarding, GSSAPI, custom PAM.** SSH agent *authentication* itself IS supported on Unix via `SSH_AUTH_SOCK`.
- **The compatibility surface to protocols 27-30.** AeroRsync is protocol-31-only by design. With the native path (rsync mode `auto`, the default, or `native`) an older or stripped endpoint is refused before any data moves and the file goes over a plain SFTP transfer without delta, on every platform; only the `classic` mode, Unix only, serves such an endpoint with the stock rsync binary. A frame that is actually corrupt remains a hard error and is shown.
- **Operation as a standalone rsync-flag-compatible CLI.** AeroRsync is reachable from the shell via `aeroftp-cli --delta`, but it does not present an rsync command line.

### Not yet implemented (the real parity gap, ordered by effort)

Metadata the wire protocol can carry and AeroRsync does not. This half *is* a backlog.

1. **owner / group (`-o` / `-g`)** - the integrated product profile does not request them and does not emit uid/gid on the file list. `StreamingAtomicWriter::finalize` applies mode, mtime, Unix `user.*` xattrs and Linux access ACLs. Applying owner/group needs a privileged receiver, which rarely matches AeroFTP's desktop deployment model. Historical capture literals still carry `-o -g -D` for frozen oracles only.
2. **Device and special files** - Unix-only, needs a privileged create. Production does not send `-D`.
3. **hardlink (`-H`)** - the hardest, and the only one that is *structurally* blocked rather than merely unimplemented: it needs a device/inode map across the whole file list, which is a tree-scope concept. A single-file accelerator cannot detect that two paths share an inode. This one waits on recursive scope, not on effort.

Items that have already left this list: **symlinks** ship end-to-end on unix in both directions against stock rsync (Y-RSC.4, single-file scope); **sparse files** have an opt-in `--sparse` analogue on the local delta path; **`user.*` xattrs (`-X`)** ship on Unix single-file against stock rsync; and **POSIX access ACL (`-A`)** ship on Linux single-file in both directions, with fd-based read/apply and Linux-only production opt-in. Named user 65534 plus an explicit mask are covered live in both directions. **Directory default ACL awaits recursive entries.** Windows and macOS stay ACL-off; destination ENOTSUP is soft by default while source ACL read failures are hard.

**Only AeroRsync, rsync no**:
- Delta sync **without installing the rsync binary on the user system** (zero runtime dep)
- Windows first-class without MSYS2/WSL/Cygwin
- Direct linking inside a Tauri app (in-process, no fork+exec)
- **Memory-safe** Rust implementation: every wire byte is decoded in safe Rust, so the buffer-overflow class that comes with parsing untrusted input in C is absent by construction. The 23 `unsafe` blocks in the module are POSIX calls with no Rust equivalent (xattr, ACL fd ops, a directory default ACL kept with its own mask, `fchmod`, `statfs`, `utimensat`, user and group lookup), not parsing
- Atomic writes with `StreamingAtomicWriter` kill-9-safe invariant designed for desktop UI
- Native integration with AeroFTP's `DeltaTransport` trait (event sink, fallback policy, host key pinning as part of UI flow)

**Both**:
- Speak bytes-on-wire **identical** to rsync wire protocol 31 (AeroRsync verifies this byte-identical in CI lane 3)
- Use rolling Adler-32 in signature phase
- Transport via SSH (remote-shell mode)
- Compress literals (rsync advertises `zstd lz4 zlibx zlib none`, AeroRsync advertises `zstd zlibx none` and drives all three)
- Can interoperate: AeroRsync (client) ↔ `rsync --server` (server). This is exactly what AeroFTP does today in production on Unix when the toggle is active
- Share a GPL-3.0-or-later option. Upstream rsync states it in `rsync.h`. AeroRsync states `MPL-2.0 OR GPL-3.0-or-later`, so a recipient can take the module under either licence. The application that compiles the module in is GPL-3.0-or-later

**Same operational field, who does what compared to the other**:

| Scenario | rsync | AeroRsync |
|---|---|---|
| Upload of modified file to Unix SFTP/SSH server | Does it via `rsync -e ssh` on system binary | Does it via native wire-31, talking to remote `rsync --server` |
| Same scenario, but from Windows without MSYS2 | Does not do it (binary not available) | Does it natively |
| Recursive directory sync | One invocation, entire subtree | **Out of scope by design**: AeroSync / AeroCloud own the tree; they enumerate and call AeroRsync per file, with `AerorsyncBatch` reusing one SSH session for N pairs |
| Preserve ACL/xattr/owner | Does it with `-aHAX` | **xattr (`user.*`, `-X`) on Unix** and **POSIX access ACL (`-A`) on Linux**: yes, single-file both directions. Directory default ACL awaits recursive entries. **owner/group**: deliberately neither requested nor applied by the integrated desktop product (needs a privileged receiver) |
| Transfer a symlink | Does it with `-l` / `-a` | Does it on unix, single-file, both directions (target carried in the file-list entry, never followed) |
| Daily backup with `--delete` and `--link-dest` | Classic rsync use case | Out of scope, delegated to AeroSync logic (in AeroFTP) or to rsync binary |
| Sync to `rsync://daemon.example.org/module` | rsyncd password auth | Not supported (no daemon mode) |
| SSH auth key-only, host key pinning UI | Works but pinning is user-side (`~/.ssh/known_hosts`) | Pinning is part of module flow, mandatory, visible in AeroFTP UI |
| Byte-level delta on very large single files | Does it, gold standard | Does it, verified byte-identical against rsync 3.2.7 in CI lane 3 |

---

## Measured timings

Loopback comparison against stock rsync 3.2.7, 28 July 2026, idle 24-core machine, SSH on loopback, 50 MB fixtures. Both sides used the server argument string AeroRsync actually sends (`--server -logDtprcze.iLsfxCIvu`), checked by logging the command line inside the container. The everyday `-az` was not used: the two fixtures share a size and an mtime, so rsync's quick check would skip the transfer. Three cold-upload runs read 1.005 s, 1.049 s and 1.068 s. Byte counts were identical on every run. The table uses 1.068 s.

![AeroRsync and stock rsync on 50 MB fixtures, wall-clock seconds](images/aerorsync-vs-rsync-2026-07-28.png)

| Scenario | AeroRsync | stock rsync 3.2.7 | Bytes on the wire |
|---|---:|---:|---|
| Cold upload, 50 MB incompressible | 1.068 s | 1.367 s | 52 436 493 vs 52 440 795 |
| Delta upload, 640 times 4 KiB regions changed | 2.000 s | 1.358 s | 3 748 322 vs 3 743 589 |
| Delta download, same change set | 1.310 s | 1.344 s | 43 481 sent vs 50 737 |
| Redundant upload, nothing to do | 0.461 s | 1.260 s | 49 B vs 82 B |
| 20 times 256 KiB, one session per file | 4.981 s | 25.249 s | |
| 20 times 256 KiB, one recursive rsync call | no recursive scope | 1.308 s | |

![Twenty files of 256 KiB, per-file sessions against one recursive rsync call](images/aerorsync-smallfiles-2026-07-28.png)

Reading the same runs:

1. AeroRsync is faster where the other side pays for a new process. Cold upload, the no-op, and twenty small files one at a time. Stock rsync pays a fresh `ssh` plus `rsync` fork per file, about 1.25 s each. AeroRsync opens an in-process session. That is the 5.1 times on the small-file batch and the 2.7 times on the no-op.
2. On the delta upload AeroRsync is slower, about 2.000 s against 1.358 s, while the byte counts agree to 0.13 percent (3 748 322 against 3 743 589). The protocol decisions match. The gap is CPU in the Rust encode path.
3. The row with no AeroRsync number is the scope gap. One recursive rsync invocation moves the same twenty files in 1.308 s. AeroRsync does not own the tree. `AerorsyncBatch` reuses one SSH session for many files, and that path is not what this table measures.

The delta fixtures compress. `A_base.bin` compresses 9.1:1, so a real-world delta on incompressible data will move more bytes. Both engines saw the same bytes, so the comparison stands. The cold-upload fixture is incompressible (1.0:1).

## Typical FAQ with correct answers

> **"Is AeroRsync a fork of rsync?"**

No. It is a **clean-room reimplementation in Rust** of the public wire protocol (version 31/32). No line of rsync code has been copied. Same pattern as `openrsync` from OpenBSD (BSD-licensed, from 2019, default on OpenBSD). Wire protocol as interface specification is not copyrightable (Sega v. Accolade, Oracle v. Google).

> **"So does AeroFTP replace rsync?"**

No. AeroRsync is a wire-31 **client**. On the remote server there is still standard `rsync --server` (version 3.2.x / 3.4.x). AeroRsync replaces only the dependency on the rsync binary **on the user's local machine**, and is useful on systems (Windows) or contexts (Tauri app in-process) where spawning the binary is not desirable.

> **"Can I use it as a standalone library?"**

Not yet. The published `aerorsync` crate on crates.io (version `0.0.x`) is a **reserved namespace placeholder** that exports no public API. The code lives in `aeroftp/src-tauri/src/aerorsync/`. Promotion to independent crate (`0.1.0`) requires: (a) stock-rsync interop green end-to-end (done April 2026), (b) dependency direction inverted AeroFTP→aerorsync, (c) separate clean-room commit history.

> **"Does it work against rsync.net / Hetzner Storage Box?"**

The wire layer speaks rsync protocol 31, so yes to a *modern* `rsync --server` (3.2.x / 3.4.x). End-to-end practical status by endpoint class:

1. **Key-based endpoints** (rsync.net, Hetzner Storage Box, generic SFTP+rsync): supported today; the SFTP provider's `delta_transport()` lifts to `AerorsyncDeltaTransport` whenever the parent SSH session has captured a host-key fingerprint. SSH agent identities are also accepted on Unix.
2. **Password-based endpoints**: password-backed SFTP profiles enter the native transport directly, with cross-leg host-key pinning.
3. **Old or stripped-rsync endpoints**: an endpoint whose `rsync --server` negotiates an old wire protocol (27-30) or whose wrapper rejects the standard server flag string is **out of scope** for the native engine, which is protocol-31-only by design. With the native path (rsync mode `auto`, the default, or `native`) such an endpoint is refused before any data moves and the file goes over a plain SFTP transfer without delta, on every platform. A frame that is actually corrupt remains a hard error and is shown. Delta against an old endpoint needs the `classic` mode, which runs the stock `rsync` binary and exists on Unix only. A rsync 3.1.x peer negotiates no algorithm strings and is spoken natively.

> **"What performance does it have vs native rsync?"**

There is now a measured answer, and it is not one number. Run 2026-07-28 on an idle 24-core machine, both engines back-to-back against the same container over SSH loopback.

**Fairness anchor (historical).** The 2026-07-28 numbers used rsync `-logDtprcz`, which produces `--server -logDtprcze.iLsfxCIvu`. That was the AeroRsync capture profile at the time, not the current integrated product profile. Current production sends `-ltprcz` (plus `A`/`X` when those bits are on): `--server -ltprcze.iLsfxCIvu`. These timings were not remeasured with the product flags. The everyday `-az` set was deliberately *not* used for the published numbers, because with it the delta scenarios measure nothing at all - the two 50 MB fixtures share a size and an mtime, so rsync's quick check declares them identical and skips. The `c` (`--checksum`) in the strict set is what forces a real comparison.

| Scenario | AeroRsync | stock rsync 3.2.7 | Wire bytes (AeroRsync / rsync) |
|---|---|---|---|
| A1 cold upload, 50 MB incompressible | **1.068 s** | 1.367 s | 52 436 493 / 52 440 795 |
| A2 delta upload, 640 × 4 KiB changed | 2.000 s | **1.358 s** | 3 748 322 / 3 743 589 |
| A3 delta download, same change set | **1.310 s** | 1.344 s | sent 43 481 / 50 737 |
| A5 redundant upload (nothing to do) | **0.461 s** | 1.260 s | 49 B / 82 B |
| A4 20 × 256 KiB, one session per file | **4.981 s** | 25.249 s | - |
| A4' same tree, one recursive `rsync` call | *no recursive scope* | **1.308 s** | - |

Three distinct results, and the honest reading matters more than the winner count:

1. **AeroRsync wins wherever a process would have to be spawned.** Cold upload, no-op, and twenty small files one at a time. `rsync` pays a fresh `ssh` plus `rsync` fork per file (~1.25 s each); AeroRsync opens an in-process session. That is the 5.1× on A4 and the 2.7× on A5.
2. **AeroRsync loses the delta upload by about 30%, doing identical work on the wire.** 3 748 322 bytes against 3 743 589 is a 0.13% difference, so the protocol decisions match; the gap is CPU in the Rust encode path against 30 years of tuned C.
3. **The real gap is not in this table.** rsync does the whole 20-file tree in *one* invocation in 1.308 s, 3.8× better than AeroRsync's per-file path. That is recursive scope (Y-RSC.7), and `AerorsyncBatch` - one SSH session for N files - is what closes it at the transport layer. This benchmark deliberately exercises the per-file path, so it does not measure the batch improvement.

**Dataset caveat, stated because it flatters the delta rows.** `R_rand.bin` is incompressible (zstd-3 ratio 1.0:1), so A1 is a clean transport measurement. `A_base.bin` compresses 9.1:1, and its 640 mutated 4 KiB regions are largely reconstructible from blocks elsewhere in the basis - rsync reports only 119 800 bytes of literal data for the download. Real-world delta ratios will be worse on incompressible payloads. The *comparison* stays valid, since both engines get the same bytes.

The old answer to this question - "no published benchmark, don't expect miracles, the only big difference is that it works where rsync isn't" - understated the case. Process-spawn-bound workloads are exactly what a desktop file manager does, and there AeroRsync is ahead.

> **"Why xxh128 and not MD5 like modern rsync?"**

Architectural decision of the module. xxh128 is non-cryptographic (faster than MD5) and adequate as integrity checksum when not defending against active adversaries (host-key pinning and SSH transport cover the security part). For full interop with rsync requiring a specific strong hash in negotiation, the module selects the appropriate algorithm in handshake (see `real_wire.rs`).

> **"What is actually still missing compared to rsync?"**

Two different things, and conflating them undersells the design. Most of what rsync does and AeroRsync does not is **deliberately handled at another layer**: deletion and retention belong to AeroSync / AeroCloud, which own the tree and carry their own safety gates; filters are applied one layer up by `.aeroignore`; the destination write strategy is owned by `StreamingAtomicWriter`, whose atomic-rename invariant `--inplace` would weaken; and `rsync://` daemon mode is a different transport rather than a missing piece of the wire-31 client. Re-implementing any of those at wire level would duplicate or weaken something that already exists.

The integrated desktop product has two explicit metadata non-goals: owner/group and device/special files require receiver privileges that do not fit its deployment model, so production neither requests nor emits them. Hardlinks and directory default ACL are different: both require recursive, multi-entry session state and remain gates for that future session model and for the later standalone-crate evaluation, not promises of the current single-file path. **`user.*` xattrs (`-X`) ship on Unix** and **POSIX access ACL (`-A`) ship on Linux**. Symlinks (v4.1.6), xattrs (B1-B4) and ACL (B1-B4, 2026-08-27) are the worked examples of how a metadata type gets added end-to-end here.

> **"Is it production-ready?"**

For the use case *delta accelerator inside AeroFTP*: yes, runtime toggle is **on by default** (`Auto` mode) since v3.8.0, the cross-OS host-key asymmetry has been resolved, and the SFTP-key path is the production default. For the use case *standalone rsync client*: no, and the published crate explicitly declares this. The roadmap to v0.1.0 depends on the three promotion gates, not a hard ETA.

---

## What NOT to say externally (to avoid over-claiming)

- "AeroRsync replaces rsync": it is a wire-31 client, not a functional substitute for the binary
- "Supports all rsync options": supports wire protocol for single-file delta, not `-a`, `--delete`, `--inplace`, etc.
- "Works wherever rsync works": no daemon mode, no recursive tree, no owner/device/hardlink metadata, and protocol-31 only (an endpoint whose `rsync --server` negotiates protocol 27-30, or whose wrapper rejects the standard server flags, is out of scope: the native path moves the file over a plain SFTP transfer without delta there, and delta against it needs the `classic` mode with the stock rsync binary, Unix only). Unix preserves `user.*` xattrs via `-X`; Linux preserves POSIX access ACL via `-A`. Directory default ACL awaits recursive entries. Password auth and SSH agent auth (Unix) are wired into the native transport
- "The aerorsync crate is available on crates.io": the name is registered but the crate is 0.0.x without public API
- "AeroRsync is safer than rsync because Rust": it is memory-safe, but rsync has 30 years of hardening; the correct claim is "memory-safe by construction, different security model, mandatory host-key pinning in the flow"
- "AeroRsync lacks `--delete`" (and the same for filters, `--inplace`, daemon mode): true as a sentence, misleading as a gap. These are handled at another layer on purpose, and saying it the other way invites the reader to score a design decision as a missing feature. Say what AeroFTP *does*: "deletion happens at the sync layer, with its own safety gates". Apply the same discipline to metadata: owner/group and device/special files are integrated-product non-goals, while hardlinks and directory default ACL are future multi-entry/standalone gates (`user.*` xattr on Unix and POSIX access ACL on Linux already ship)

---

## One line per audience

- **For Rust developers**: "Clean-room Rust impl of rsync wire protocol 31, single-file delta over SSH, in-process inside AeroFTP, MPL-2.0 OR GPL-3.0-or-later."
- **For AeroFTP end users**: "Lets AeroFTP do delta sync to standard rsync servers even on Windows, without installing the rsync binary."
- **For the rsync community**: "Not a fork, not a competitor, an independent wire-31 client that talks to real `rsync --server` and tests byte-identical against rsync 3.2.7 in CI."
- **For partners (Hetzner, rsync.net, Filen)**: "The native AeroRsync module speaks wire-31 byte-identical with rsync 3.2.7 and is in production single-file inside AeroFTP for cross-OS coverage, mode `auto` (native first, classic fallback) by default since v3.8.0. Key-based endpoints (rsync.net, Hetzner) work today through the SFTP provider's delta path, including SSH agent identities on Unix, and password-backed SFTP profiles enter the native transport directly. A rsync 3.1.x peer negotiates no algorithm strings and is spoken natively. Endpoints that run an old or stripped `rsync --server` (protocol 27-30) fall outside the protocol-31 native engine: with the native path they are refused before any data moves and the file goes over a plain SFTP transfer without delta, and delta only through the stock rsync binary when the rsync mode is set to `classic` (Unix only)."

---

*Last updated: 2026-12-28; previously 2026-09-24 (legacy peers): the native path speaks to rsync 3.1.x servers, which negotiate no algorithms, in both directions (MD5, classic flag bytes, zlibx via `--new-compress`), live in CI against rsync 3.1.3; protocol-30 peers are refused before any data moves. Previously 2026-08-27 (B4 ACL closeout): POSIX access ACL (`-A`) ship on Linux single-file in both directions against stock rsync 3.2.7; Linux production opts in via `SftpProvider::delta_transport`; Debian and Snap carry the `libacl1` runtime; the two ACL live tests are hard-wired into CI lane 3. Directory default ACL awaits recursive entries. Previously 2026-07-27 (B4 xattr closeout): `user.*` xattrs (`-X`) shipped on Unix single-file and Unix production opted into `-X`. Updated when the AeroRsync module reaches new milestones (recursive scope expansion, filters at wire level).*
