# AeroAgent capabilities and built-in tools

> AeroFTP v4.2.9 documentation, reviewed 17 December 2026.

AeroAgent 1.7 is the desktop app's optional AI assistant. It supports **25 AI
provider presets** and **86 built-in GUI tools**. The tool names and approval
levels below come from [`AGENT_TOOLS`](../src/types/tools.ts); provider presets
come from [`PROVIDER_PRESETS`](../src/types/ai.ts). Model capabilities depend on
the selected model and transport, rather than every model of a provider
supporting the same features. Unknown-model metadata uses conservative limits.

The GUI, CLI agent and MCP server share Rust operations but expose different
catalogs. The CLI agent has 39 tools. The native MCP server has **78 callable
names: 40 primary tools plus 38 compatibility aliases**, as recorded in the
[command inventory](COMMAND-INVENTORY.json). Do not add those names to the GUI
count or assume an alias exists on every surface. Coding and semantic GUI
control require the desktop context and are not exposed by the native MCP
server. External MCP tools, plugins, macros and the `tool_search` discovery
helper are additional to the 86 built-in GUI entries.

## What the assistant can do

AeroAgent can inspect and manage local files, operate on active or saved remote
profiles, prepare transfers, run checks, review and apply coding patches, create
checkpoints, and use approved MCP servers. Remote operations consume each
provider's actual capabilities: sharing, server-side copy, checksums, trash,
versions and quota are provider-dependent. Cross-profile copies can stage data
locally; they are not a universal direct server-to-server protocol.

The [AeroAgent roadmap](AEROAGENT-ROADMAP.md) documents the delivered Responses
adapter, tool discovery, local/S3 read-only workers, MCP client and semantic GUI
control, plus the boundaries of remaining 2.0 proposals. Workers do not provide
arbitrary provider writes or durable background jobs. The
[MCP managed-install guide](MCP-MANAGED-INSTALL.md) describes Linux STDIO
isolation; production local STDIO launch remains refused on Windows and macOS.
Remote Streamable HTTP has a separate transport and OAuth lifecycle.

## Approval levels

The catalog contains 30 safe, 43 medium and 13 high entries. These are the GUI
catalog classifications, not the CLI's auto-approval policy or MCP rate-limit
categories. Backend grants, path validation, cancellation, account context and
agent-mode policy still apply. Discovery never approves execution. Native
confirmation depends on mode; Expert uses the in-app approval panel and Extreme
can auto-approve tools. Choose a mode appropriate for the workspace and data.

The semantic GUI controller uses bounded intents and redacted state, with a
visible control banner and Stop. It does not grant arbitrary clicks, scripts,
master-password access or secret editing. See [AGENTS.md](../AGENTS.md#controlling-the-desktop-gui)
for the closed public action contract.

## Built-in GUI catalog

### Remote files and provider maintenance

| Tool | GUI approval level |
|---|---|
| `remote_list` | safe |
| `remote_read` | safe |
| `remote_info` | safe |
| `remote_search` | safe |
| `remote_edit` | medium |
| `remote_download` | medium |
| `remote_upload` | medium |
| `remote_mkdir` | medium |
| `remote_rename` | medium |
| `remote_delete` | high |
| `server_list_saved` | safe |
| `server_exec` | high |
| `remote_hashsum` | safe |
| `remote_head` | safe |
| `remote_tail` | safe |
| `remote_tree` | safe |
| `remote_storage_quota` | safe |
| `remote_sync_doctor` | safe |
| `remote_reconcile` | safe |
| `remote_speed` | medium |
| `remote_touch` | medium |
| `remote_cleanup` | high |
| `remote_dedupe` | high |
| `remote_versions` | high |
| `remote_trash` | high |

### Transfers, sync and telemetry

| Tool | GUI approval level |
|---|---|
| `generate_transfer_plan` | safe |
| `upload_files` | medium |
| `download_files` | medium |
| `sync_preview` | medium |
| `sync_control` | medium |
| `cross_profile_transfer` | high |
| `aeroftp_benchmark` | medium |
| `aeroftp_transfer_stats` | safe |

### Local files and inspection

| Tool | GUI approval level |
|---|---|
| `preview_edit` | safe |
| `local_list` | medium |
| `local_read` | medium |
| `local_search` | medium |
| `local_mkdir` | medium |
| `local_write` | medium |
| `local_rename` | medium |
| `local_move_files` | medium |
| `local_edit` | medium |
| `local_batch_rename` | medium |
| `local_copy_files` | medium |
| `local_trash` | medium |
| `local_grep` | medium |
| `local_head` | medium |
| `local_tail` | medium |
| `local_stat_batch` | medium |
| `local_tree` | medium |
| `local_diff` | medium |
| `local_file_info` | safe |
| `local_disk_usage` | safe |
| `local_find_duplicates` | safe |
| `hash_file` | safe |
| `local_delete` | high |

### Coding foundation

| Tool | GUI approval level |
|---|---|
| `coding_checkpoint_create` | medium |
| `coding_checkpoint_restore` | high |
| `coding_apply_patch` | high |
| `coding_git_status` | safe |
| `coding_git_diff` | safe |
| `coding_git_stage` | high |
| `coding_git_commit` | high |
| `coding_git_log` | safe |
| `coding_git_show` | safe |
| `coding_run_checks` | medium |
| `coding_verify` | medium |
| `coding_diagnostics` | medium |
| `coding_search` | safe |

`coding_diagnostics` requires a backend approval grant because compiler and linter runs can execute workspace build scripts, proc-macros and configuration code. Its GUI classification is medium, like curated checks and verification; a diagnostic run is not a read-only safety guarantee.

`coding_git_*` and automatic git context inspection execute `git` with config and environment isolation (`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL` pointed at the platform null device `/dev/null` or `NUL`, `GIT_NO_LAZY_FETCH=1`, `GIT_PROTOCOL_FROM_USER=0`, `--no-pager`, disabled `core.fsmonitor`, `core.hooksPath`, `gpg.program`, `protocol.allow=never`, neutralized dynamic `filter.*`/`diff.*`/`remote.*`/`alias.*` drivers, plus subcommand-specific `--no-ext-diff`, `--no-textconv`, `--no-show-signature` on `log`/`show`, and `--ignore-submodules=dirty` on `status`/`diff`). A repository whose config defines config-based hooks (`hook.*`) is refused, because `core.hooksPath` does not disable them. `coding_git_*` requires the resolved git worktree to stay within the declared workspace root and refuses `coding_git_stage` for paths that depend on disabled git filters (such as Git LFS); automatic `get_git_context` also allows a genuine subdirectory of a verified non-dangerous parent repository without intermediate `.git` redirection. So that the isolated `git` reads the working tree as a plain `git` command would, `coding_git_status`, `coding_git_diff`, `coding_git_stage` and `coding_git_commit` pass it what it would otherwise read from the system and global scopes: the effective line-ending and encoding config (`core.autocrlf`, `core.eol`, `core.safecrlf`, `core.checkRoundtripEncoding`), the effective `core.excludesFile`, and a snapshot of the system gitattributes file and the effective `core.attributesFile`. Reads also pass on `attr.tree`; `coding_git_stage` refuses it. When an isolated `git` child fails, its error text is filtered before it is shown: config values of at least 8 bytes that `git config --list` (run with the same isolation) reports are replaced by `<redacted>` where they appear verbatim, except a URL without credentials under a URL key such as `remote.<name>.url`; if that listing cannot be read, this step is skipped. A second filter redacts the values Git echoes in the diagnostic shapes it recognizes (for example an invalid boolean or a malformed enum value) and removes user information from URLs. These filters reduce what reaches an error message; they do not guarantee that every config value is removed.

### Archives and recovery

| Tool | GUI approval level |
|---|---|
| `archive_compress` | medium |
| `archive_decompress` | medium |
| `vault_peek` | safe |
| `aeroftp_correct_gen` | medium |
| `aeroftp_correct_verify` | safe |
| `aeroftp_correct_repair` | medium |

`archive_compress` applies sensitive-path rules to every source, including nested files and resolved aliases, for ZIP, 7z and the TAR family. A forbidden or unreadable source aborts the whole operation; an existing destination is preserved. A call is limited to 100,000 discovered source entries, including directories and links. Safe nested symlinks are omitted, while selected symlink roots are refused. An existing archive temporary (`.aerotmp`) is refused and left intact; wait for its owner or recover it before retrying. Ordinary GUI and CLI compression retain their backup behaviour. These pathname checks do not provide atomic protection against concurrent filesystem changes.

### Context, system and app control

| Tool | GUI approval level |
|---|---|
| `clipboard_read` | medium |
| `clipboard_write` | medium |
| `shell_execute` | high |
| `rag_index` | medium |
| `rag_search` | medium |
| `agent_memory_write` | medium |
| `gui_state` | safe |
| `gui_wait` | safe |
| `gui_run` | medium |
| `set_theme` | safe |
| `app_info` | safe |

## Example workflows

- Inspect a saved deployment profile with `server_list_saved`, then
  `remote_list` / `remote_info` using its exact name or ID. Credentials are
  resolved internally; use an approved transfer tool for writes.
- Search a coding workspace with `coding_search`, inspect diagnostics, review
  a proposed patch, then approve `coding_apply_patch` and run the relevant checks.
- Preview a transfer with `generate_transfer_plan` or `sync_preview`, review its
  destination and conflicts, then approve execution. A preview does not authorize
  a later destructive operation.
- Ask for visible work in AeroFTP with `gui_state`, a supported `gui_run` intent
  and `gui_wait`. Headless CLI operations do not substitute for visible GUI work.

Use [AEROAGENT.md](AEROAGENT.md) for the architecture and
[LLM-INTEGRATION-GUIDE.md](LLM-INTEGRATION-GUIDE.md) for native CLI/MCP integration.
