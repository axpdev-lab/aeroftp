# AeroFTP LLM Integration Guide

> _Last updated: 2026-12-28_
>
> AeroFTP reference: v4.3.0
> Reviewed: 2026-12-28
> For: LLM/AI agent developers integrating with AeroFTP CLI or MCP server

---

## Integration Surfaces

AeroFTP exposes 3 integration points for LLMs:

| Surface | Protocol | Best For |
|---------|----------|----------|
| **CLI** (`aeroftp-cli`) | stdin/stdout + exit codes | Tool use / function calling (any LLM) |
| **MCP Server** (`aeroftp-cli mcp`) | JSON-RPC over stdin/stdout | Claude Desktop, Cursor, VS Code Copilot |
| **AeroAgent** (built-in) | Tauri IPC | Desktop app users (26 AI providers) |

---

## CLI Integration

### Output Contract

| Stream | Content | Format |
|--------|---------|--------|
| **stdout** | Data only (file listings, content, JSON) | Stable, parseable |
| **stderr** | Progress, warnings, errors | Informational, not for parsing |

Use `--json` for machine-readable output and keep stdout/stderr separate. Preserve stderr for failures and warnings, for example `2>log.txt`; discarding it with `2>/dev/null` is suitable only when those diagnostics are deliberately unnecessary.

### Exit Codes

| Code | Meaning | Retryable | Recovery Action |
|------|---------|-----------|-----------------|
| 0 | Success | - | - |
| 1 | Connection failed | Yes | Retry with backoff |
| 2 | Not found | No | Check path exists |
| 3 | Permission denied | No | Check credentials |
| 4 | Transfer failed or partial | Inspect first | Read JSON status, errors and scan-completeness fields before retrying |
| 5 | Invalid usage | No | Fix command syntax |
| 6 | Auth failed | No | Re-authenticate |
| 7 | Not supported | No | Use different operation |
| 8 | Timeout or transfer-budget stop; outcome depends on the command | Inspect first | Inspect the configured timeout and `--max-transfer` limits. JSON `over_budget` counts files skipped by the budget; reaching the exact budget can return 8 without this field, so absence does not imply a timeout. A SITE reply timeout can follow a command the server already applied; verify its outcome before retrying a mutation |
| 9 | Already exists / not empty | No | Preserve the target; overwrite/delete only with explicit authorization |
| 10 | Server/parse error | Maybe | Check server status |
| 11 | Local I/O error | Maybe | Check disk, permissions |
| 99 | Unknown error | Maybe | Inspect error message |
| 130 | Interrupted (Ctrl+C) | - | User cancelled |

### JSON Error Structure

All errors follow this schema (emitted to **stderr**):

```json
{
  "status": "error",
  "error": "human-readable message",
  "code": 2
}
```

### JSON Success Structure

```json
{
  "status": "ok",
  "message": "Created directory: /data"
}
```

Transfer results include additional fields:

```json
{
  "status": "ok",
  "operation": "upload",
  "path": "/remote/file.txt",
  "bytes": 1048576,
  "elapsed_secs": 2.3,
  "speed_bps": 455903
}
```

---

## Safe Patterns

### Pattern 1: List-Filter-Act

```bash
# 1. List (read-only, safe)
aeroftp-cli ls --profile "Server" /data/ --json 2>/dev/null

# 2. Filter (local processing)
# (agent filters JSON result)

# 3. Act (with confirmation)
aeroftp-cli get --profile "Server" /data/target.csv ./local/ --json 2>/dev/null
```

### Pattern 2: Idempotent Directory Setup

```bash
# Create directory tree (no error if exists)
aeroftp-cli mkdir --profile "Server" /data/2026/04/ -p --json 2>/dev/null
# Exit code: always 0
```

### Pattern 3: Safe Upload (no overwrite)

```bash
# Upload only if remote doesn't exist
aeroftp-cli put --profile "Server" ./report.csv /data/ -n --json 2>/dev/null
# Exit code: 0 (uploaded) or 9 (skipped, already exists)
```

### Pattern 4: Idempotent Delete

```bash
# Delete file, no error if already gone
aeroftp-cli rm --profile "Server" /data/old-file.csv -f --json 2>/dev/null
# Exit code: always 0
```

### Pattern 5: Pre-flight Check Before Sync

```bash
# Dry-run first (no changes)
aeroftp-cli sync --profile "Server" ./local/ /remote/ --dry-run --json 2>/dev/null

# Only proceed if dry-run succeeds
aeroftp-cli sync --profile "Server" ./local/ /remote/ --json 2>/dev/null
```

### Pattern 6: Retry with Exit Code Branching

```python
import subprocess, time

def run_with_retry(cmd, max_retries=3):
    for attempt in range(max_retries):
        result = subprocess.run(cmd, capture_output=True, text=True)
        code = result.returncode

        if code == 0:
            return json.loads(result.stdout)
        elif code in (5, 6, 7, 9):  # Non-retryable
            raise Exception(f"Fatal error (code {code}): {result.stderr}")
        elif code in (1, 4, 8, 10, 11):  # Retryable
            time.sleep(2 ** attempt)
            continue

    raise Exception(f"Max retries exceeded")
```

---

## Anti-Patterns

### DO NOT: Parse Text Output

```bash
# BAD - text format is locale-dependent and unstable
aeroftp-cli ls --profile "Server" /data/ | grep "\.csv"

# GOOD - use JSON
aeroftp-cli ls --profile "Server" /data/ --json 2>/dev/null | jq '.entries[] | select(.name | endswith(".csv"))'
```

### DO NOT: Chain Shell Commands via shell_execute

```bash
# BAD - shell injection risk, no error handling, mixes data and control
aeroftp-cli agent --provider ollama --message "run: ls /data && rm -rf /tmp/*"

# GOOD - use batch files for multi-step operations
cat > workflow.aeroftp-script << 'EOF'
CONNECT sftp://server
LS /data
EOF
aeroftp-cli batch workflow.aeroftp-script --json 2>/dev/null
```

### DO NOT: Embed Credentials in URLs

```bash
# BAD - password in process list, shell history, logs
aeroftp-cli ls sftp://admin:p4ssw0rd@server/data/

# GOOD - use encrypted vault profiles
aeroftp-cli ls --profile "Production Server" /data/ --json 2>/dev/null
```

### DO NOT: Assume Provider Capabilities

```bash
# BAD - not all providers support server-side copy
aeroftp-cli cp --profile "Server" /old.txt /new.txt

# GOOD - check capabilities first
capabilities=$(aeroftp-cli agent-info --json 2>/dev/null)
# Then check if server_copy is supported before calling
```

The same rule applies to transfer-scheduling flags (`--parallel`,
`--chunk-size`, `--partial`, the segmented and delta paths): not every
protocol can honor them. Read the machine-readable transfer-capability
surface instead of assuming:

```bash
# Per-protocol defaults plus a per-profile block (no connection, no credentials)
aeroftp-cli agent-info --json 2>/dev/null \
  | jq '.protocol_transfer_capabilities, (.profiles.servers[] | {name, transfer_capabilities})'

# Single profile, optionally refined against the live backend
aeroftp-cli agent-connect --profile "Server" --json 2>/dev/null \
  | jq '.capabilities.transfer_capabilities'
```

Each block carries `source` and `source_is_live`. `protocol_defaults` /
`profile_defaults` are the provider-type baseline from the binary
capability registry (no connection); they are capability-driven from
the provider implementations, not an empty stub. `live_provider`
means a real connection refined the block and may differ (endpoint
quirks, SFTP/FTP connection-spec pools). `agent-info --json` also
exposes `capability_source_semantics` with the full label meanings.
Honor the advertised limits (for example `max_file_slots`,
`max_chunk_slots`, `session_pool`) rather than passing a `--parallel`
value the backend will silently clamp. The human-readable matrix is in
[CLI-GUIDE: Transfer Capabilities by Protocol](CLI-GUIDE.md#transfer-capabilities-by-protocol).

### DO NOT: Retry Non-Retryable Errors

```bash
# BAD - retrying auth failure wastes time and may trigger lockout
while ! aeroftp-cli ls --profile "Server" /data/ --json 2>/dev/null; do
    sleep 5
done

# GOOD - check exit code before retrying
aeroftp-cli ls --profile "Server" /data/ --json 2>/dev/null
code=$?
if [ $code -eq 6 ]; then
    echo "Authentication failed - fix credentials" >&2
    exit 1
fi
```

---

## MCP Server Integration

### VS Code Extension (Recommended)

Install the [AeroFTP MCP Server](https://marketplace.visualstudio.com/items?itemName=axpdev-lab.aeroftp-mcp) extension to auto-configure the MCP server for Claude Code, Claude Desktop, Cursor, and Windsurf with one click.

### Starting the MCP Server

```bash
aeroftp-cli mcp
```

The MCP server communicates via JSON-RPC 2.0 over stdin/stdout. It is multi-server by design: remote tool calls carry a `server` argument naming a saved profile, so one process can route across the vault. Diagnostics, local recovery tools and cross-profile operations have their own schemas. Auto-initializes the Universal Vault, or falls back to `AEROFTP_MASTER_PASSWORD` when set. Per-profile tool calls are serialized.

### Rate Limits

| Category | Limit | Examples |
|----------|-------|----------|
| ReadOnly | 1200/min | `aeroftp_list_files`, `aeroftp_read_file`, `aeroftp_file_info`, `aeroftp_search_files`, `aeroftp_storage_quota`, `aeroftp_list_servers`, `aeroftp_check_tree`, `aeroftp_agent_connect`, `aeroftp_mcp_info`, `aeroftp_head`, `aeroftp_tail`, `aeroftp_tree`, `aeroftp_hashsum`, `aeroftp_sync_doctor`, `aeroftp_reconcile`, `aeroftp_benchmark`, `aeroftp_debug_snapshot`, `aeroftp_debug_run_test`, `aeroftp_correct_verify` |
| Mutative | 400/min | `aeroftp_upload_file`, `aeroftp_upload_many`, `aeroftp_create_directory`, `aeroftp_rename`, `aeroftp_edit`, `aeroftp_download_file`, `aeroftp_sync_tree`, `aeroftp_close_connection`, `aeroftp_transfer`, `aeroftp_transfer_tree`, `aeroftp_touch`, `aeroftp_speed`, `aeroftp_correct_gen`, `aeroftp_correct_repair` |
| Destructive | 100/min | `aeroftp_delete`, `aeroftp_delete_many`, `aeroftp_cleanup`, `aeroftp_dedupe`, `server_exec` |

### Available Tools (40 primary tools, 38 compatibility aliases)

The MCP server exposes 78 names: 40 primary tools (39 `aeroftp_*` names plus `server_exec`) and 38 compatibility aliases. Alias availability is tool-specific; introspect `tools/list` rather than constructing names. The generated [command inventory](COMMAND-INVENTORY.json) records the full name list.

> [!NOTE]
> The v4.1.0 AeroAgent coding tools (the `coding_*` workspace search, diagnostics, git, run-checks / verify, and patch tools) are GUI-only. They are **not** exposed over the MCP server, so they do not appear in the table below.

| Tool | Category | Description |
|------|----------|-------------|
| `aeroftp_list_servers` | ReadOnly | List saved server profiles in the vault (filters: `name_contains`, `protocol`, `limit`, `offset`) |
| `aeroftp_agent_connect` | ReadOnly | Single-shot connect probe: connect / capabilities / quota / path in one envelope |
| `aeroftp_mcp_info` | ReadOnly | MCP process diagnostics (started_at, uptime_secs, protocol coverage) |
| `aeroftp_profile_auth` | Mutative | Authorize a saved profile: configure, begin, finish, status or cancel; supports provider-specific OAuth, GitHub Device Flow/App credentials, and vault-held auth state |
| `aeroftp_transfer_stats` | ReadOnly | Most recent DAG engine transfer statistics; reports unavailable if no transfer has run |
| `server_exec` | Destructive | Read-only compatibility operations `ls`, `cat`, `stat`, `find`, `df` (rate-limited as Destructive because its core danger level is High); use dedicated tools for mutations |
| `aeroftp_list_files` | ReadOnly | List files in a remote directory (glob, `name_contains`, `recursive`, `limit`) |
| `aeroftp_read_file` | ReadOnly | Read a bounded remote text preview; inspect the schema for the current preview and truncation controls |
| `aeroftp_file_info` | ReadOnly | Stat a remote file or directory (size, mtime, type, hash where supported) |
| `aeroftp_search_files` | ReadOnly | Search remote tree by name pattern (glob, extension filters) |
| `aeroftp_storage_quota` | ReadOnly | Storage quota / usage where the protocol exposes it. The default answer has `total_bytes` and `free_bytes`, a scan has `total_bytes` and `used_percent`; both are `null` when the limit was not determined, which is no proof of unlimited space |
| `aeroftp_head` / `aeroftp_tail` | ReadOnly | First / last N lines of a remote text file |
| `aeroftp_tree` | ReadOnly | Recursive directory tree, depth-capped |
| `aeroftp_hashsum` | ReadOnly | Compute a remote file hash through the shared read/download path (cap 256 MiB); do not assume a server-side checksum API |
| `aeroftp_check_tree` | ReadOnly | Compare local vs remote tree with two-sided checksum, per-group caps (`max_match`, `max_differ`, `max_missing_local`, `max_missing_remote`), `omit_match`, `compare_method` flag per entry |
| `aeroftp_sync_doctor` | ReadOnly | Preflight risk summary with `suggested_next_command` (lighter than `sync_tree dry_run`) |
| `aeroftp_reconcile` | ReadOnly | Categorized diff with `elapsed_secs` + `suggested_next_command`; default size, optional BLAKE3 through capped remote download, distinct from `check_tree` SHA-256/size fallback |
| `aeroftp_dedupe` | Destructive | SHA-256 duplicate detection grouped per size: modes `newest` / `oldest` / `largest` / `smallest` / `list`, dry-run by default (rate-limited as Destructive because its core danger level is High) |
| `aeroftp_upload_file` | Mutative | Upload one local file (`create_parents`, `no_clobber`) |
| `aeroftp_upload_many` | Mutative | Batch upload from an `items: []` array of objects with `local_path` and `remote_path` |
| `aeroftp_download_file` | Mutative | Download one remote file with progress stream |
| `aeroftp_create_directory` | Mutative | Create a remote directory (idempotent with `parents`) |
| `aeroftp_rename` | Mutative | Rename / move a remote file or directory |
| `aeroftp_edit` | Mutative | Find-and-replace in a bounded remote UTF-8 text file; publication safety depends on provider replace capabilities |
| `aeroftp_sync_tree` | Mutative | Bidirectional sync with `plan[]` (per-file decision) and `summary.delta_files[]` (per-file delta breakdown) |
| `aeroftp_transfer` | Mutative | Cross-profile single-file copy between two saved profiles |
| `aeroftp_transfer_tree` | Mutative | Cross-profile recursive directory copy (`max_files` cap, `summary_only`, `dry_run`) |
| `aeroftp_touch` | Mutative | Create empty file or report `action: "exists"` |
| `aeroftp_speed` | Mutative | Throughput probe (random payload upload + download + SHA-256 integrity + cleanup) |
| `aeroftp_close_connection` | Mutative | Close a pooled server connection explicitly |
| `aeroftp_delete` | Destructive | Delete a remote file or directory |
| `aeroftp_delete_many` | Destructive | Batch delete with caps + configurable backoff |
| `aeroftp_cleanup` | Destructive | BFS scan for orphan `.aerotmp` partial-transfer files (dry-run by default) |
| `aeroftp_benchmark` | ReadOnly | Run the community benchmark suite against a saved profile and return the schema-v1 JSON report |
| `aeroftp_debug_snapshot` | ReadOnly | Static diagnostic snapshot for triage (host/runtime info plus the last N redacted lines of `AeroFTP.log`) |
| `aeroftp_debug_run_test` | ReadOnly | Execute one self-contained diagnostic probe (e.g. `known_hosts`) and return its result |
| `aeroftp_correct_verify` | ReadOnly | Verify a local file against its `.aerocorrect` sidecar (never mutates the file) |
| `aeroftp_correct_gen` | Mutative | Generate a detached `.aerocorrect` Reed-Solomon recovery sidecar for a local file (par2-style) |
| `aeroftp_correct_repair` | Mutative | Repair a corrupted local file in place from its `.aerocorrect` sidecar (atomic, all-or-nothing) |

### MCP Resources

In addition to tools, the server exposes the resource URI `aeroftp://connections` so clients can introspect the active connection pool (server name, protocol, last-used timestamp) without invoking a tool. Useful for clients that surface a "running tasks" panel.

### MCP Best Practices

1. **Always specify absolute paths** - relative paths are resolved against the server's working directory, which varies by protocol.
2. **Run `aeroftp_agent_connect` first** when targeting a saved profile - one round trip returns connect / capabilities / quota / path in a single envelope.
3. **Use `aeroftp_check_tree` before `aeroftp_sync_tree`** when the agent needs to confirm what would change.
4. **Prefer batch tools** (`aeroftp_upload_many`, `aeroftp_delete_many`) over loops to amortize connection setup and let the server pace the per-item backoff.
5. **Listen for `notifications/progress`** during uploads, downloads, and sync operations when you pass a `progressToken` in the request - the server emits coalesced progress samples through the lifetime of the call.

---

## Batch Scripting for Agents

Batch files (`.aeroftp-script`) are safer than shell scripts for agents:

```
SET SERVER=sftp://backup-server
CONNECT {SERVER}

# Idempotent setup
MKDIR /backups/2026-04-15

# Upload with error handling
ON_ERROR CONTINUE
PUT ./report.csv /backups/2026-04-15/
PUT ./summary.pdf /backups/2026-04-15/
ON_ERROR FAIL

DISCONNECT
```

**Advantages over shell scripts**:
- Single-pass variable expansion (no shell injection)
- `ON_ERROR CONTINUE` for fault tolerance
- No shell metacharacter interpretation
- Deterministic execution order
- 1MB file limit (prevents runaway scripts)
- Max 256 variables (prevents memory exhaustion)

---

## Agent Discovery

Use `agent-info` for machine-readable capability discovery:

```bash
aeroftp-cli agent-info --json 2>/dev/null
```

Returns:
- `capabilities.main_command_groups` gives the complete top-level command count (99 in this release); the `commands` object is a smaller curated guide grouped as `safe` / `modify` / `destructive` / `advanced`, not the full list. Use `aeroftp-cli inventory` for the complete command catalog, including `vault` and `correct`.
- `protocols` array: protocol IDs this command lists. It does not include `scp`. The generated counts, 8 transport protocols and 27 native integrations, are in [`docs/PROVIDER-INVENTORY.json`](PROVIDER-INVENTORY.json)
- Per-protocol `protocol_features` map (token vocabulary: `resume`, `find`, `server_copy`, `checksum`, `chmod`, `symlinks`, `permissions`, `share_links`, `versions`, `change_tracking`, `thumbnails`)
- `agent_connect_supported_protocols` array for the live-connect allowlist
- Exit code definitions
- Safety rules
- Credential model
- Saved server profiles with connection metadata (`host`, `port`, `username`, `initialPath`) without passwords. This `agent-info` projection does not forward `auth_state`; use `profiles --json` for that per-profile local readiness signal. `agent-info --redact-identifiers` replaces only `host` and `username` with `[redacted]`; port, initialPath and the remaining profile fields stay visible.

---

## Performance Tuning

### Chunk Size Override

```bash
# Explicitly request 64 MiB S3 parts; provider constraints still apply
aeroftp-cli put --profile "S3" --chunk-size 64M ./large-file.tar.gz /backups/

# Explicitly set a 256 KiB SFTP buffer (also the provider default)
aeroftp-cli get --profile "NAS" --buffer-size 256K /data/big-file.bin ./local/
```

### Parallel Transfers

```bash
# 8 concurrent file transfers (default: 4)
aeroftp-cli put --profile "Server" ./data/ /remote/ -r --parallel 8

# Segmented download (4 parallel chunks per file)
aeroftp-cli get --profile "S3" /data/large.bin ./local/ --segments 4
```

---

## Security Considerations for Agents

1. **Never log credentials** - use `--profile`, not URL-embedded passwords
2. **Validate paths** - the CLI validates internally, but agents should check results
3. **Use `--dry-run`** before sync operations to preview changes
4. **Confirm destructive operations** - `rm`, `rm -rf`, `sync --delete` require user confirmation unless `--force`
5. **Monitor exit codes** - distinguish retryable (1,4,8) from fatal (5,6,7,9) errors
6. **Use `--no-clobber`** for uploads where overwrite is not intended

---

*For the full threat model see [THREAT-MODEL.md](THREAT-MODEL.md). For the AeroAgent tool surface and end-to-end agent capabilities see [AEROAGENT.md](AEROAGENT.md) and [AEROAGENT-CAPABILITIES.md](AEROAGENT-CAPABILITIES.md). For the per-provider feature matrix see [PROTOCOL-FEATURES.md](PROTOCOL-FEATURES.md).*
