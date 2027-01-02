# AeroFTP CLI - User Guide

**Binary**: `aeroftp-cli` (ships alongside the GUI)  
**Version reference**: v4.3.1 - commands reviewed on 28 December 2026, unchanged since v4.3.0  
**License**: GPL-3.0

---

## Overview

AeroFTP CLI is a production command-line client for multi-protocol file transfers. It shares the same Rust backend as the AeroFTP desktop app, with direct URL support for core protocols and `--profile` access for saved GUI-authorized providers. Beyond basic transfer commands, the CLI also covers cross-profile copy planning and execution, continuous bidirectional sync (`sync --watch`), reconcile/sync-doctor preflights for agents, stdin upload, remote copy/share/edit flows, batch scripting, shell completions, aliases, encrypted overlays (`crypt`), single-file AeroVault containers (`vault`), plaintext `.aerozip` archives (`archive`), local archives (`compress`/`extract`), local server bridges (`serve http/webdav/ftp/sftp`), MCP server mode for the official VS Code extension, and AI agent discovery/orchestration.

### Direct URL Protocols

One table of URL schemes serves the CLI and the desktop app: `aeroftp-cli ls <url>` and `aeroftp <url>` (also a link handed to the running app) accept the same schemes and read them the same way, with one difference: a sign-in provider (see below) opens in the CLI only through `--profile <name>`, while the app opens the saved account a link names. A URL never has to carry a secret: each scheme reads it from its environment variable, then `AEROFTP_PASSWORD` (the CLI also takes `--password-stdin` and `--token`). A password written in the URL still works for tools that pass a single argument, and it is masked in every log.

Inside the app, File > Connect to URL (`Ctrl+L`) opens the same URLs. A link the operating system hands over (a click in a browser or another app, once AeroFTP is the handler in Settings > File associations) is read differently: only `ftp`, `ftps`, `ftpes`, `sftp`, `scp`, `webdav`, `webdavs`, `dav`, `davs` and `s3` links whose handler is enabled are taken, sign-in providers are not, a confirmation dialog shows the destination and the matched profile before anything connects, a password written in the link is discarded, and no secret is read from the environment (an `s3` link reads no key from the AWS chain either).

| Protocol | URL form | Secret from the environment |
|----------|----------|-----------------------------|
| FTP | `ftp://user@host/path` | `FTP_PASSWORD` |
| FTP, explicit TLS | `ftpes://user@host/path` | `FTP_PASSWORD` |
| FTPS, implicit TLS | `ftps://user@host/path` | `FTP_PASSWORD` |
| SFTP | `sftp://user@host:22/path` (`ssh://` too) | `SFTP_PASSWORD`, or `--key` |
| SCP | `scp://user@host/path` | `SFTP_PASSWORD`, or `--key` |
| WebDAV | `webdav://user@host/path` (HTTP), `webdavs://user@host/path` (HTTPS); `dav://` and `davs://` too | `WEBDAV_PASSWORD` |
| S3 and S3-compatible | `s3://ACCESS_KEY@endpoint/path?bucket=name&region=eu-central-1` (also `endpoint=`, `path_style=true`) | The AWS chain below |
| Azure Blob | `azure://account@account.blob.core.windows.net/path?container=name` | `AZURE_STORAGE_KEY` |
| Backblaze B2 | `backblaze://KEY_ID@bucket/path` (`b2://` too) | `B2_APPLICATION_KEY`; key id also from `B2_APPLICATION_KEY_ID` |
| OpenStack Swift | `swift://user@auth-host/path` | `ST_KEY`, `OS_PASSWORD` |
| MEGA | `mega://you%40example.com@mega.nz/path` | `AEROFTP_PASSWORD` |
| Proton Drive | `proton://you%40proton.me@drive.proton.me/path` | `AEROFTP_PASSWORD` |
| Filen | `filen://you%40example.com@gateway.filen.io/path` | `AEROFTP_PASSWORD` |
| Internxt | `internxt://you%40example.com@drive.internxt.com/path` | `AEROFTP_PASSWORD` |
| Jottacloud | `jottacloud://user@jfs.jottacloud.com/path` | `AEROFTP_PASSWORD` |
| FileLu | `filelu://filelu.com/path` (the API key never goes in the URL) | `AEROFTP_PASSWORD` |
| Koofr | `koofr://you%40example.com@app.koofr.net/path` | `AEROFTP_PASSWORD` |
| OpenDrive | `opendrive://user@dev.opendrive.com/path` | `AEROFTP_PASSWORD` |
| kDrive | `kdrive://DRIVE_ID/path` | `KDRIVE_TOKEN` |
| Drime | `drime:///path` | `DRIME_TOKEN` |
| Dosya | `dosya:///path` (`?workspace=ws_...` when the key reaches more than one workspace) | `DOSYA_API_KEY` |
| Immich | `immich://host:2283/path` (`?scheme=http` for a plain-HTTP server) | `IMMICH_API_KEY` |
| ImageKit | `imagekit://IMAGEKIT_ID/path` | `IMAGEKIT_PRIVATE_KEY` |
| Uploadcare | `uploadcare://PUBLIC_KEY/path` | `UPLOADCARE_SECRET_KEY` |
| Cloudinary | `cloudinary://API_KEY@cloud_name/path` (Cloudinary's own `CLOUDINARY_URL` form) | `CLOUDINARY_API_SECRET` |
| GitHub | `github://owner/repo[@branch]` (or `?branch=`; a branch may hold `/`, as in `github://owner/repo@release/2026`) | `AEROFTP_PASSWORD`, or `--token` |
| GitLab | `gitlab://host[:port]/group/project[@branch]` (or `?branch=`; subgroups allowed; the host names the instance: a full name such as `gitlab.com` or `git.example.com:8443`, `localhost`, an IP address such as `10.0.0.5` or `[::1]:8443`, or a short name with its port such as `gitlab:8443`; a bare short name is refused) | `GITLAB_TOKEN`, or `--token` |
| Yandex Disk | `yandexdisk:///path` | `--token` (CLI); the app opens a saved profile |
| Local folder | `/abs/path`, `./rel/path`, `file:///abs/path` | None (a folder of this machine) |

A query string only takes the options listed above for its scheme; any other name, and any secret, is refused before connecting.

### S3 credentials: the AWS chain

An `s3://` URL reads the credentials the AWS tools read, highest first:

| Source | Access key id | Secret key | Session token | Region |
|--------|---------------|------------|---------------|--------|
| The CLI flags | | `--token`, `--password-stdin` | | `--region` (below a host that spells its region) |
| The URL | user part | password part | (never in a URL) | `?region=` |
| AeroFTP environment | | `AEROFTP_PASSWORD` | | |
| AWS environment | `AWS_ACCESS_KEY_ID` | `AWS_SECRET_ACCESS_KEY` | `AWS_SESSION_TOKEN` | `AWS_REGION`, `AWS_DEFAULT_REGION` |
| AWS files | `aws_access_key_id` | `aws_secret_access_key` | `aws_session_token` | `region` |

The files are `~/.aws/credentials` and `~/.aws/config` (or the paths in `AWS_SHARED_CREDENTIALS_FILE` and `AWS_CONFIG_FILE`), section `AWS_PROFILE` or `default`. A secret key and its session token are taken only together with their own access key id, so a key pair of another identity is never mixed in. A URL that names everything never reads `~/.aws`.

The endpoint host selects its provider preset (Wasabi, Cloudflare R2, IBM COS, Backblaze S3, MinIO and the other S3 presets), with the preset's path style. A host that spells its region (`s3.eu-central-2.wasabisys.com`) signs with that region over any other source, `--region` included, as a saved profile of the same endpoint does: SigV4 signs with the region the host serves.

### Sign-in providers

Google Drive (`googledrive://`), Dropbox (`dropbox://`), OneDrive (`onedrive://`), Box (`box://`), pCloud (`pcloud://`), Zoho WorkDrive (`zohoworkdrive://`), 4shared (`fourshared://`) and Twake (`twake://`) sign in through the provider's own browser authorization, which no URL can carry. Authorize the account once in My Servers; then `--profile <name>` opens it in the CLI, and a link such as `dropbox://<profile name>/Photos/` opens it in the app on that folder (`dropbox:///Photos/` when only one Dropbox account is saved; without the final `/` the last name is read as a file). This is a limit of OAuth, not of AeroFTP: the token lives in the vault, never in a link.

### Profile-Backed Providers

Use `--profile` for any saved connection when you prefer vault-backed credentials over a URL.

---

## Installation

The CLI binary (`aeroftp-cli`) is included in all AeroFTP distribution packages (.deb, .rpm, .AppImage, .snap, .msi, .dmg). After installing AeroFTP, the CLI is available system-wide.

```bash
# Verify installation
aeroftp-cli --version
# aeroftp X.Y.Z

aeroftp-cli --help
```

### Windows portable ZIP

The Windows portable build (`AeroFTP-<version>-portable-windows-x64.zip`, no
installer) ships `aeroftp-cli.exe` next to `AeroFTP.exe` (since v4.0.8). It is
not on `PATH` automatically: either call it by its full path, `cd` into the
extracted folder, or add that folder to your `PATH`.

```powershell
# From inside the extracted portable folder
.\aeroftp-cli.exe --version
.\aeroftp-cli.exe --help
```

The portable CLI shares the portable `data\` folder, so the servers and vault
you set up in the GUI are visible to the CLI and vice versa.

### Building from Source

```bash
git clone https://github.com/axpdev-lab/aeroftp.git
cd aeroftp/src-tauri
cargo build --release --bin aeroftp-cli
# Binary at target/release/aeroftp-cli
```

---

## Short Invocation

All AeroFTP packages ship a small native dispatcher so the CLI is reachable under several names without merging the GUI and CLI binaries. The dispatcher is `GUI by default`: anything ambiguous opens the GUI, so file associations and launcher entries can never be swallowed by accident.

The shipped set:

| Name | Routes to | Notes |
|---|---|---|
| `aeroftp` | GUI when called bare, with a `.aerovault` / `.aeroftp` / `.aeroftp-keystore` file, or with `-` flags | Same behavior as before |
| `aeroftp <subcommand>` | CLI | Any CLI subcommand (e.g. `aeroftp ls`, `aeroftp sync`) is routed automatically |
| `aftp` | CLI | Short 4-character built-in name, always present |
| `aeroftp-cli` | CLI | Kept for back-compat: scripts, CI, MCP, `cargo install` |

Arguments, signals and exit codes are passed through untouched.

### The `aero` opt-in alias

`aero` is officially provided as an opt-in alias you can enable with a single command. It is not shipped as a global binary because a package owning `/usr/bin/aero` would hard-fail to install on any system where another package already owns that path (a file conflict at the package manager level).

The same command both enables and disables the alias (toggle):

```bash
# Turn the alias On (creates ~/.local/bin/aero -> dispatcher)
aeroftp-cli alias-toggle aero
# The 'aero' alias is now On

# Same command turns it Off
aeroftp-cli alias-toggle aero
# The 'aero' alias is now Off
```

The command is idempotent and exits with code 0 in both directions. The default target directory is `~/.local/bin`; pass `--bin-dir <path>` to override. If the target directory is not on your `PATH`, a one-line note on stderr explains how to add it.

The toggle refuses to overwrite an existing non-symlink file at the target path, and refuses to remove a symlink that does not point at the current AeroFTP binary. This protects user-owned files and foreign installations.

JSON output for scripting:

```bash
aeroftp-cli --json alias-toggle aero
# {"alias":"aero","path":".../aero","path_in_env":false,"state":"on", ...}
```

Microsoft Store (MSIX) builds: `alias-toggle` is not supported there. The Store package already installs the `aeroftp-cli` and `aftp` aliases in `%LOCALAPPDATA%\Microsoft\WindowsApps`, so the opt-in `aero` shim is unnecessary; the command refuses with exit code 7 and creates or changes no alias shim. To define your own short name instead, add a function to your PowerShell profile that forwards to the CLI, e.g. `function aero { aeroftp-cli @args }`. The function runs `aeroftp-cli` in the terminal only (CLI route); it never opens the GUI.

Once `aero` is enabled, anything that works under `aeroftp` works under `aero`: `aero ls`, `aero sync`, `aero vault`, `aero mcp`, and so on.

The shorter names (`aero`, `aftp`) were added at the community's request (discussion #273) for quicker, more comfortable typing than the full `aeroftp-cli`.

### Manual recipes (alternative)

If you prefer to wire the alias yourself, the snippets below are equivalent to the toggle command above. They do not need root and they do not touch the package layout.

**bash** (`~/.bashrc`):

```bash
alias aero='aeroftp'
```

**zsh** (`~/.zshrc`):

```zsh
alias aero='aeroftp'
```

**fish** (`~/.config/fish/config.fish`):

```fish
alias aero 'aeroftp'
funcsave aero
```

**PowerShell** (`$PROFILE`), non-Store builds only. On the Microsoft Store (MSIX) package the manifest installs only `aeroftp-cli.exe` and `aftp.exe`, and `alias-toggle` refuses there, so use the Store profile function documented above (the `alias-toggle` section, `function aero { aeroftp-cli @args }`) instead:

```powershell
Set-Alias -Name aero -Value aeroftp
```

After editing the file, reopen the shell or `source` the rc file. Verify with `aero --version`.

---

## URL Format

All commands use a URL to specify the server connection:

```
protocol://user:password@host:port/path
```

### Examples

```bash
# SFTP with default port (22)
sftp://user@myserver.com

# FTP on custom port
ftp://admin@files.example.com:2121

# WebDAV over HTTPS
webdavs://user@nextcloud.example.com/remote.php/dav/files/user/

# S3 (access key as user, secret as password)
s3://AKIAIOSFODNN7EXAMPLE:secret@s3.amazonaws.com

# MEGA (email as user)
mega://user@example.com

# A folder of this machine, wherever a URL goes
/srv/share
./build
file:///srv/share
```

### A Local Folder as the Remote

Every command that takes a URL also takes a folder of this machine: an absolute path, a path that starts at the current directory (`.`, `..`, `./x`, `../x`), or a `file:///abs/path` URL. A bare word such as `share` stays a URL error, because it is more often a profile name typed without `--profile`.

```bash
aeroftp-cli serve webdav /srv/share                 # share a folder over WebDAV
aeroftp-cli ls file:///srv/share /docs -l
aeroftp-cli put ./backup /home/me/report.pdf /reports/
aeroftp-cli sync /mnt/archive ./photos /2026 --direction upload
```

- The folder is the root of a path jail: `..` stops at it, and a symbolic link that resolves outside it is refused, for reads and for writes. A served client can never reach a file outside the folder.
- On Windows, names containing `:` are refused: `file.txt:stream` and `file.txt::$DATA` address NTFS file streams. Local folder URLs and served shares expose file entries. On Unix, a colon remains an ordinary filename character.
- A listing shows a symbolic link only when it points to a file inside the folder (with that file's size and date). A link to a folder, a link that leaves the folder and a link that points nowhere are left out, and the command prints a warning naming them.
- A file uploaded into the folder keeps the modification time of its source, so the next `sync` does not read the copy as newer.
- A path that names a file opens its folder, with the file as the path, the same as a URL whose path names a remote file.
- `hashsum`, `check --checksum` and `sync --checksum` get md5, sha1, sha256, sha512 or blake3 computed by reading the file in place, with no download. `df` reports the filesystem that holds the folder, `cp` copies inside it (staged beside the destination, then renamed onto it), and an interrupted transfer resumes from the bytes the partial copy holds. `get`, `put` and `sync` move whole files, one at a time; every `serve` mode and `mount` read a served file by range.
- `sync` with two local folders and no REMOTE keeps using the local-to-local copier (`aeroftp-cli sync /a /b`). Give a REMOTE other than `/` to sync against the first folder as a remote with the full sync engine.

### Password Handling

Passwords can be provided in several ways (in order of preference, first match wins):

1. **`--token` flag** (or `AEROFTP_TOKEN` environment variable)
2. **stdin**: `echo "password" | aeroftp --password-stdin connect sftp://user@host`
3. **Environment variable**: the scheme variable (`FTP_PASSWORD`, `SFTP_PASSWORD`, `WEBDAV_PASSWORD`, ...), then `AEROFTP_PASSWORD`
4. **URL** (least secure): `sftp://user:password@host` - a warning is displayed
5. **Interactive prompt**: on a TTY when no other source provides a password

An `s3://` URL follows its own order after the flag and stdin: the secret in the URL, `AEROFTP_PASSWORD`, the AWS variables, the AWS files, then the prompt. A secret left in the URL therefore wins over the environment.

> [!IMPORTANT]
> Stdin passwords are limited to 4 KB. A warning is shown when passwords appear in URLs.

---

## Server Profiles (`--profile`)

The most powerful way to use the CLI. Connect to any saved server from the AeroFTP encrypted vault - **zero credentials exposed** in the command line, shell history, or process list.

### Setup

1. Open the AeroFTP GUI
2. Connect to a server and save it (check "Save this connection")
3. Use `--profile` in the CLI to connect by name

### Usage

```bash
# List all saved profiles
aeroftp-cli profiles

# Connect using a profile name
aeroftp-cli ls --profile "My Server" /path/

# Fuzzy name matching (case-insensitive)
aeroftp-cli ls --profile "aruba" /www/

# Connect by profile index number
aeroftp-cli ls --profile 3 /

# JSON output for scripting
aeroftp-cli profiles --json
```

Each JSON record carries a `#` field: the 1-based index of the profile, the same number accepted by `--profile <n>` and by the interactive `profiles -i` commands. Because the JSON keys are sorted, `#` is the leading field of every record, so a script can map a chosen index straight back to a `--profile` call:

```bash
# Pick the index of the first SFTP profile, then use it
idx=$(aeroftp-cli profiles --json | jq -r 'map(select(.protocol=="sftp")) | .[0]["#"]')
aeroftp-cli ls --profile "$idx" /
```

Pass `--breakdown` to wrap the array in `{ profiles, summary, breakdown }`; the per-profile records keep the same shape (including `#`).

### Profile Matching

The CLI matches profiles in this order:
1. **Index** - the 1-based number `aeroftp-cli profiles` shows. A selector made only of digits is always read as an index, so select a profile whose name is a number by its id
2. **Exact name** (case-insensitive)
3. **Exact ID** (internal UUID)
4. **Substring match** - if only one profile matches, that profile is selected. If multiple match, an error lists the candidates

```bash
$ aeroftp-cli ls --profile "SSH" /
Error: Ambiguous profile 'SSH'. Matches: SSH Lumo Cloud, SSH MyCloud HD. Use exact name or index number.
```

### `pwd` - Where a profile starts, without connecting

Every relative path you give the CLI is resolved against the profile's base path. `pwd` prints that base, reading the saved profile and opening no connection, so it costs nothing and answers while the server is down.

```bash
$ aeroftp-cli pwd "My NAS"
/srv/data
profile: My NAS (sftp), base: /srv/data/
```

The path goes to stdout and the context to stderr, so a script gets one clean line:

```bash
BASE=$(aeroftp-cli pwd "My NAS" 2>/dev/null)
```

With `--json` it carries everything an agent needs before planning a path:

```json
{
  "profile": "My NAS",
  "id": "srv_1700000000000_example01",
  "protocol": "sftp",
  "host": "nas.example.com",
  "base": "/srv/data/",
  "resolved_root": "/srv/data",
  "start_folder": null
}
```

`start_folder` is where a relative path, or a command given no path, lands when that is not the root: `/my-files` for a Proton Drive profile in CLI mode that saves no initial folder, whose `/` lists the account's sections. It is `null` otherwise, and the text output then prints the root.

The selector follows Profile Matching above, and is optional: without one, `pwd` uses the global `--profile`.

### OAuth Providers via Profile

Saved OAuth profiles can be authorized from the CLI or MCP without opening a browser on the server. The same profile-bound vault slots are used for later noninteractive reconnects and token refresh.

```bash
aeroftp-cli profile-add --name "My Google Drive" --protocol googledrive
# oauth-client.json: {"action":"configure","client_id":"YOUR_CLIENT_ID","client_secret":"YOUR_CLIENT_SECRET"}
aeroftp-cli profile-auth "My Google Drive" --request-json-file oauth-client.json
# begin.json: {"action":"begin","redirect_port":19899}
aeroftp-cli profile-auth "My Google Drive" --request-json-file begin.json
# Visit authorization_url on your browser machine. Copy the resulting loopback
# callback URL, including code and state, into finish.json:
# {"action":"finish","callback_url":"http://127.0.0.1:19899/callback?code=...&state=..."}
aeroftp-cli profile-auth "My Google Drive" --request-json-file finish.json
aeroftp-cli --profile "My Google Drive" ls /
```

`configure` accepts the OAuth application's `client_id`, `client_secret`, and optional `region` (pCloud or Zoho). Google Drive, Google Photos (DEV only), Dropbox, OneDrive, Box, pCloud, Zoho WorkDrive and Yandex Disk use PKCE with a profile-bound state valid for ten minutes. Register the printed redirect URI with your application where required. A remote browser can receive it through an SSH port forward or supply the complete callback URL to `finish`; the headless process does not need a graphical session. `status` reports readiness and pending state; `cancel` discards the pending attempt. Protect request files containing application secrets.

GitHub uses `configure` with `mode:"authorize"`, then `begin` returns `verification_uri` and `user_code`. Approve the code in your browser and call `finish` with no authorization code; it polls GitHub within the attempt's expiry. For GitHub App mode, configure `mode:"app"`, numeric `app_id` and `installation_id`, and the PEM contents in `pem`. Each new CLI or MCP connection mints an installation token from the encrypted PEM, so an expired token is not reused. Existing GUI PEM references and Device Flow tokens are also readable.

4shared uses `configure` with the consumer key as `client_id` and consumer secret as `client_secret`, then `begin`. After approving its URL, use `finish` with the returned `oauth_token` and optional `verifier`. Twake uses its saved instance host: `begin` dynamically registers a client and `finish` accepts the callback URL or `code` plus `state`.

MCP exposes the identical steps as `aeroftp_profile_auth`, with `server` and a `request` object. Only authorization URLs, device user codes and status metadata are returned. Client secrets, PEMs, PKCE verifiers and tokens stay in the encrypted vault. OAuth providers reject generic `server_<id>` seeding; use the authorization route to populate their typed profile slot.

### Master Password

If the vault is protected with a master password:

```bash
# Via environment variable (recommended)
AEROFTP_MASTER_PASSWORD=secret aeroftp-cli ls --profile "server" /

# Interactive prompt (hidden input)
aeroftp-cli ls --profile "server" /
# Master password: ********

# Via flag (visible in process list - use env var instead)
aeroftp-cli ls --profile "server" --master-password secret /
```

### AI Agent Integration

The `--profile` flag is designed for AI coding agents (Claude Code, Cursor, Codex, Devin). The agent never sees credentials:

```bash
# Agent runs this - no password anywhere
aeroftp-cli put --profile "Production" ./dist/app.js /var/www/app.js

# Agent can list, upload, download, sync - all credential-free
aeroftp-cli sync --profile "Staging" ./build/ /var/www/ --dry-run
```

---

## Commands

### connect - Test Connection

```bash
aeroftp-cli connect sftp://user@myserver.com
```

Connects to the server, displays server info (type, version, storage quota if available), and disconnects. Useful for verifying credentials and connectivity.

### ls - List Files

```bash
# Basic listing
aeroftp-cli ls sftp://user@host /var/www/

# Long format (permissions, size, date)
aeroftp-cli ls sftp://user@host /var/www/ -l

# Sort by size, reversed
aeroftp-cli ls sftp://user@host / -l --sort size --reverse

# Show hidden files
aeroftp-cli ls sftp://user@host / --all
```

### lsd / lsl / lsf - List Variants for Shell Pipelines

```bash
# Directories only
aeroftp-cli lsd --profile "My S3" /

# Long listing (permissions, size, date, name)
aeroftp-cli lsl --profile "My S3" /backups

# Flat names, one entry per line (pipe-friendly)
aeroftp-cli lsf --profile "My S3" / | grep '\.tar\.gz$'
```

Predictable list shapes for shell pipelines. `lsd` shows only directories, `lsl` is the long format, and `lsf` prints bare entries one per line. The human summary always goes to stderr, so `lsf` stdout stays clean for pipelines. All three accept the same path and `--profile` rules as `ls`.

### lsjson - Stable JSON Listing

```bash
# One JSON record per entry in a directory
aeroftp-cli lsjson --profile "My S3" /backups

# Recurse the whole subtree
aeroftp-cli lsjson --profile "My S3" / -R

# Only files, no MimeType field, piped into jq
aeroftp-cli lsjson --profile "My S3" /backups -R --files-only --no-mimetype | jq -r '.[].Path'

# A single object describing the path itself
aeroftp-cli lsjson --profile "My S3" /backups/report.pdf --stat

# Opt-in per-file hashes (server-side digests only, never downloads)
aeroftp-cli lsjson --profile "My S3" /backups --hash --hash-type md5
```

Emits a pretty-printed JSON **array** to stdout with a stable, machine-parsable record schema, so scripts and CI can depend on the field names (with `--ndjson`, unsorted newline-delimited JSON objects instead of one array). The output is JSON regardless of the global `--json`/text flag; an empty listing is `[]`, or no output at all with `--ndjson`. Records are sorted by `Path` for reproducible diffs unless `--ndjson` is given.

| Field | Type | Notes |
|---|---|---|
| `Path` | string | Relative to the listed root: leaf name non-recursively, `/`-joined subpath with `-R`. |
| `Name` | string | Leaf name only. |
| `Size` | int64 | Byte size; directories are `-1` by convention. |
| `MimeType` | string | `inode/directory` for directories, otherwise guessed from the name. Omitted with `--no-mimetype`. |
| `ModTime` | string | Provider-native modification time, passed through verbatim (RFC3339 where the provider supplies it; empty string when unknown). Not re-normalized. Omitted with `--no-modtime`. |
| `IsDir` | bool | Whether the entry is a directory. |
| `Hashes` | object | Only with `--hash`: `{ "<algo>": "<hex>" }`, server-side only (never downloads). Omitted for directories and when the backend does not expose the requested digest cheaply. |

Flags: `-R`/`--recursive`, `--files-only`, `--dirs-only` (mutually exclusive with `--files-only`), `--stat` (single object for the path itself, not its contents), `--no-modtime`, `--no-mimetype`, `--hash`, `--hash-type <md5|sha1|sha256|sha512|blake3|quickxor|dropbox>` (default `sha256`), `--ndjson` (emits unsorted NDJSON objects instead of one sorted JSON array, incompatible with `--stat`). The global `--max-depth` caps recursion. `--hash` is server-side only: it reports a digest the backend already exposes (S3/MinIO/R2 ETag `md5`, B2 `contentSha1`, pCloud, SFTP `sha256sum` over an exec channel) without ever downloading the file. It is off by default; the `Hashes` field is omitted for directories and for any file whose backend does not provide the requested digest cheaply (it never falls back to downloading). Exit code `0` on success, `2` on a missing path. Same path and `--profile` rules as `ls`.

### archive - Plaintext `.aerozip` Archives

```bash
# Create a passwordless archive with compression + recovery parity
aeroftp-cli archive create backup.aerozip ./docs ./photos

# Recovery parity is on by default; disable it for a smaller, parity-free file
aeroftp-cli archive create backup.aerozip ./docs --recovery-level 0   # also: off / none

# Tune archive-local compression; --profile remains a hidden compatibility alias
aeroftp-cli archive create backup.aerozip ./docs --compression-profile archive

# List entries; renamed files are accepted by header detection
aeroftp-cli archive list backup.aerozip

# Extract, repairing from embedded recovery parity first when possible
aeroftp-cli archive extract backup.aerozip ./restore

# Machine-readable reports
aeroftp-cli --json archive create backup.aerozip ./docs
```

`archive` is for `.aerozip` plaintext archives (`application/x-aerozip`) backed by the internal `aerovz` lane. It uses the AeroVault v3 wrapper stack without encryption: chunking, zstd compression, integrity checks, and Reed-Solomon recovery parity.

Important threat-model note: `.aerozip` is **not confidential**. It has no password and the CLI rejects `--password`; anyone who can read the archive can read the contents. Use `vault create` and `.aerovault` when you need encryption.

`archive create` writes the current product extension (`.aerozip`). `archive list` and `archive extract` identify plaintext archives from the container header, so a renamed file still opens as long as the header marks the plaintext lane. Encrypted `.aerovault` containers are rejected by `archive`, and plaintext archives are rejected by encrypted `vault` commands.

JSON reports include `encrypted: false`, `confidential: false`, file/entry/chunk counts, compression ratio, MIME, and recovery status/overhead.

### get - Download Files

```bash
# Download a single file
aeroftp-cli get sftp://user@host /var/www/index.html

# Download to specific local path
aeroftp-cli get sftp://user@host /var/www/index.html ./local-copy.html

# Glob pattern - download all CSV files
aeroftp-cli get sftp://user@host "/data/*.csv"

# Recursive directory download
aeroftp-cli get sftp://user@host /var/www/ ./backup/ -r

# Delta-aware single-file download (SFTP only)
aeroftp-cli get sftp://user@host /var/www/index.html ./local-copy.html --delta
```

> [!TIP]
> **Glob patterns**: Quote the remote path to prevent shell expansion. The CLI expands `*` and `?` patterns server-side. Only the last part of the path is a pattern. A file whose name is exactly what you typed comes first, so `get "/data/what?.txt"` downloads `what?.txt` when it exists, and a note says how many other files match; `put` reads its local path the same way.

> [!NOTE]
> **`--delta`**: routes the transfer through `AerorsyncDeltaTransport` (native rsync wire protocol 31 over SSH). Falls back to the classic transfer when the provider does not expose a delta transport (every provider except SFTP for downloads), the file is too small (< 1 MiB), or the SFTP session is not delta-eligible (no host key fingerprint pinned from this session; password authentication is not a reason, a delta batch opens over a password-only server too). No-op for recursive / glob downloads (use `aeroftp sync --delta` for those). See [AeroRsync section](#aerorsync---delta-sync-engine) for the full surface.

### pget - Segmented Parallel Download

```bash
# Default: 4 parallel segments
aeroftp-cli pget --profile "AWS S3" /backup/big.tar.gz ./big.tar.gz

# Tune segment count (range 2-16)
aeroftp-cli pget --profile "AWS S3" /backup/big.tar.gz --segments 8

# JSON progress output
aeroftp-cli pget --profile "AWS S3" /backup/big.tar.gz --json
```

Alias of `get` with a parallel-segments preset. Splits a single file into N byte ranges and downloads them concurrently, then stitches them back together. Useful when latency or per-connection throughput is the bottleneck (large `.tar.gz` archives, S3 buckets from far regions). Falls back to a single sequential stream when the provider does not advertise range-request support.

Plain `get` is multi-threaded by default as well, on the same terms as rclone: files at or above `--multi-thread-cutoff` (default `250M`) are fetched with `--multi-thread-streams` concurrent range streams (default `4`) when the provider implements the option (S3, Backblaze B2, SFTP and FTP on independent connections, SCP on exec channels of its one connection when the server has `dd`, `cat` and `head`, WebDAV and Koofr after a strict 206 probe; other providers can still split a download through the desktop app's segmented path when a segment count is configured); smaller files and backends without strict ranges use one stream. `--multi-thread-streams 1` restores the single-stream behaviour, and `AEROFTP_MULTI_THREAD_STREAMS` sets the default for a shell. An invalid `--multi-thread-cutoff` value, whether it comes from the flag or from `AEROFTP_MULTI_THREAD_CUTOFF`, is a usage error (exit 5) on every command that downloads, and the message names the value and where it came from; before 4.2.1 it fell back to `250M` without a word. A command that never downloads does not read it.

### put - Upload Files

```bash
# Upload a single file
aeroftp-cli put sftp://user@host ./report.pdf /uploads/

# Glob pattern - upload all JSON files
aeroftp-cli put sftp://user@host "./*.json" /data/

# Recursive upload
aeroftp-cli put sftp://user@host ./project/ /var/www/project/ -r

# Delta-aware single-file upload (SFTP, and S3 for large objects this client uploaded before)
aeroftp-cli put sftp://user@host ./report.pdf /uploads/report.pdf --delta

# Set the uploaded file's privacy on OpenDrive (private | public | hidden)
aeroftp-cli put opendrive://user@host ./secret.pdf /docs/ --access private
```

> [!NOTE]
> **`--delta`**: same semantics as on `get` (see above). On a successful delta upload the CLI prints `bytes_on_wire / total` and the delta speedup ratio so you can confirm the saving.

> [!NOTE]
> **`--delta` on S3**: uploading a file larger than 200 MiB over an object this client uploaded before sends only the parts that changed. The client keeps a local record of per-part digests of what it uploaded (`s3_delta_baselines.db` in the AeroFTP data directory, `~/.config/aeroftp/` on Linux, at most 10,000 objects), compares the local file against it without reading the object back, and rebuilds the object with a multipart upload in which the unchanged parts are server-side copies pinned to the object's ETag. It falls back to a normal upload when the file is 200 MiB or smaller, when there is no record for the object, when the object changed since it was recorded (ETag or size) or no part still matches, when the object is in an archive storage class, when the endpoint does not support multipart upload or ranged copy (a refusal is remembered for 5 minutes by the running process), and on a profile with a crypt overlay. An authentication or permission refusal is reported as an error (exit 4) rather than a fallback. Downloads with `--delta` stay SFTP only.

> [!NOTE]
> **`-n, --no-clobber`**: leave an existing remote file alone. Honoured by the single-file `put`, by `put -r` and by `put` with a glob, which run on one connection per worker for it (the pooled uploader has no existence check). A skip ends the run with exit 0, or 9 when every file was skipped. A file whose existence check loses the connection is not written, since the upload would reconnect and overwrite it: in a batch it is tried once more on a new connection, which checks again: a file that is there is skipped, and one that is not is uploaded, and a single `put` exits with the provider's code (1, which `--retries` retries). Any other failure of the check (a timeout on a live connection, a permission error, a server without `stat`) lets the upload go on, as it always has. A file that an earlier attempt of the same command (`--retries`) failed on is reported as an error instead of skipped, since it may be that attempt's partial. That record lives only as long as the command: a manual rerun, or a script or agent that invokes the command again (`--json` runs one attempt), does not know about it and skips the partial. `--immutable` catches it on any run when its size differs from the local file's and the provider's size can be trusted; a partial that already has the local file's size is skipped like a complete one, since a size check cannot tell the two apart.

> [!NOTE]
> **`--access <private|public|hidden>`** (issue #252): on providers that model a three-level access scheme (OpenDrive today), sets the uploaded file's privacy. When omitted on an OpenDrive target the upload defaults to **private** (max-privacy, opt out with `--access public`), mirroring rclone's `--opendrive-access`. Applies to single-file uploads; for recursive/glob uploads set the destination folder privacy with `mkdir --access`, which cascades to children. Ignored, with a note, on providers that do not model access.

### mkdir - Create Directory

```bash
aeroftp-cli mkdir sftp://user@host /var/www/new-folder

# Create a private OpenDrive folder (privacy cascades to its children)
aeroftp-cli mkdir opendrive://user@host /private-docs --access private
```

> [!NOTE]
> **`--access <private|public|hidden>`** (issue #252): on OpenDrive, sets the created folder's privacy, which cascades to existing children server-side. Defaults to **private** when omitted on an OpenDrive target.

### access - Set Privacy of an Existing File or Folder

```bash
# Make an existing folder public (cascades to its children)
aeroftp-cli access --profile "My OpenDrive" /shared-docs --to public

# Hide an existing file (reachable by direct link only, not searchable)
aeroftp-cli access --profile "My OpenDrive" /docs/invoice.pdf --to hidden

# Lock a file back down to private (owner-only)
aeroftp-cli access opendrive://user@host /docs/invoice.pdf --to private
```

The CLI counterpart of the GUI's **Properties > Permissions** tab (issue #252): changes the privacy of a path that already exists, on providers that model a three-level access scheme (OpenDrive today). File vs folder is detected automatically via `stat`, and folder privacy cascades to children server-side. The three levels are **private** (not listed or shared, reachable only by the owner), **public** (anyone with the link can access; searchable) and **hidden** (reachable by direct link only; not searchable). Use `put --access` / `mkdir --access` to set privacy at creation time, and `access` to change it afterwards. On a provider that does not model access the command reports that the level was not applied.

### rm - Delete File or Directory

```bash
# Delete a file
aeroftp-cli rm sftp://user@host /var/www/old-file.txt

# Delete a directory recursively
aeroftp-cli rm sftp://user@host /var/www/old-folder/ -rf
```

Without `-r`, `rm` removes a file, a link, or an empty directory. A directory that still holds anything (dotfiles included) is refused with exit code 9 and nothing is removed: on S3, Azure, Google Drive, OneDrive, Dropbox, pCloud, Box, MEGA, Filen, kDrive, Koofr, Jottacloud and WebDAV the provider's own delete of a folder takes its content along, so `-r` is the only way to ask for that. The served FTP `RMD`, SFTP `RMDIR`, the mount's `rmdir`, and the MCP and AeroAgent deletes without `recursive` follow the same rule.

### rmdir - Remove an Empty Directory

```bash
aeroftp-cli rmdir --profile "My S3" /backups/2024-archived
```

Removes a single directory only when it is empty. A non-empty target is refused with exit code 9 (the emptiness check counts every entry, including dotfiles), so `rmdir` is safe to script against where `rm -r` / `purge` would wipe the whole subtree. Returns exit 2 if the path does not exist.

### rmdirs - Recursively Prune Empty Directories

```bash
# Dry-run (default): list which empty directories would be removed
aeroftp-cli rmdirs --profile "My S3" /staging

# Actually remove them
aeroftp-cli rmdirs --profile "My S3" /staging --force --json
```

Recursively removes **only empty** directories under the path. Files and any directory that still contains entries are left untouched, and the target path itself is never removed. Pruning is bottom-up, so a parent that becomes empty once its empty children are removed is cleaned up in the same pass. Dry-run by default (prints what would be removed); pass `--force` to delete. `--json` reports `removed[]`, `removed_count`, `kept_nonempty`, and `scan_errors`/`delete_errors`; the run is idempotent (a second pass over a clean tree exits `0` with nothing removed). Honors the shared scan-depth/entry caps and path-traversal validation.

### purge - Recursive Delete of a Path

```bash
# Confirms interactively unless --force
aeroftp-cli purge --profile "My S3" /tmp/old-namespace
aeroftp-cli purge --profile "My S3" /tmp/old-namespace --force
```

Removes a path and everything under it. It routes through the same engine as `rm -r`, so it inherits the root guard (refuses to purge `/`), the confirmation prompt, and the shared error / exit-code mapping.

### trash - Server-Side Trash

```bash
# What is in the trash (id, deletion time, original name)
aeroftp-cli trash list --profile "My FileLu"
# Put one item back, or delete it for good, by the id from `trash list`
aeroftp-cli trash restore --profile "My FileLu" 2a7b9xq1k0zz
aeroftp-cli trash delete --profile "My FileLu" 2a7b9xq1k0zz
# Permanently delete every item: irreversible, so --force is required
aeroftp-cli trash empty --profile "My Nextcloud" --force
```

On a provider with a recycle bin, `rm` moves the file to the server's trash, where it can still be restored; whether a trashed file still counts against the storage quota depends on the provider. These commands list, restore or permanently delete what is there, the same as the GUI trash managers. Supported today: Nextcloud WebDAV, FileLu (where the id is the file code) and Dosya through its native API (where `trash list` shows the id of each file and folder). FileLu has no call that empties the trash at once, so `trash empty` deletes the items one by one; if one fails it stops, exits with code 5 and says how many it had already deleted. A FileLu row without a file code cannot be deleted: it is left in place, and `trash empty` exits with code 5 and says how many such rows remain. Dosya has no call that empties the trash at once either: `trash empty` purges the items one by one, and if one fails it stops and exits with code 5; run `trash list` to see what is left. Purging a trashed Dosya folder also purges what was trashed from inside it earlier. A Dosya restore whose answer is lost exits with code 5 and says so: the item may be back in its place or still in the trash, so look in both. Every other backend exits with code 4.

### mv - Rename / Move

```bash
aeroftp-cli mv sftp://user@host /var/www/old-name.txt /var/www/new-name.txt
```

### cp - Server-Side Copy

```bash
aeroftp-cli cp --profile "server" /var/www/app.js /var/www/app.backup.js
```

Copies a remote file, object or folder on the server side when supported, falling back to download then upload (file by file for folders) when native copy is unavailable or rejected recoverably. A successful copy or fallback exits 0.

### link - Create Share Link

```bash
aeroftp-cli link --profile "server" /public/report.pdf
```

Creates a share link for a remote file when the provider supports share URLs. The returned link is printed to stdout or emitted as JSON with `--json`.

### edit - Remote Find/Replace

```bash
# Replace all occurrences
aeroftp-cli edit --profile "server" /var/www/index.html "Old Title" "New Title"

# Replace only the first occurrence
aeroftp-cli edit --profile "server" /var/www/index.html "Old Title" "New Title" --first
```

This is a scripted remote text edit flow, not an interactive `$EDITOR` session. The CLI downloads the remote UTF-8 file, applies a deterministic find/replace, then uploads the modified content.

On a server that cannot put one file over another in a single step, `edit` refuses and writes nothing. Where that server's replace sets the previous file aside (MEGA through the native API, Filen, FileLu, Dropbox, Koofr, Drime, kDrive, Dosya, WebDAV), `--allow-non-atomic` is the opt-in: the previous file is set aside, the new one is moved into its place, and the old one is then deleted. There is a short moment with no file. If the run stops before the new file is in place, the target stays absent, and the old file stays in the same folder under a `.aeroftp-replaced-` name until it is renamed back by hand. If the run stops after the new file is in place, the old file remains under that name and can be deleted by hand. On any other such server (for example Box, Internxt, 4shared, WorkDrive, MEGAcmd, Jottacloud, or SFTP without `posix-rename@openssh.com`) the opt-in is refused as well, before anything is written. The same switch is `allow_non_atomic` on the MCP `aeroftp_edit` tool and on AeroAgent `remote_edit`.

### cat - Print File Content

```bash
# Print file to stdout
aeroftp-cli cat sftp://user@host /etc/config.ini

# Pipe to grep
aeroftp-cli cat sftp://user@host /etc/config.ini | grep DB_HOST

# Redirect to local file
aeroftp-cli cat sftp://user@host /data/export.csv > local.csv
```

> [!IMPORTANT]
> Files larger than 256 MB are rejected to prevent OOM.

### stat - File Metadata

```bash
aeroftp-cli stat sftp://user@host /var/www/index.html
```

Displays: name, path, type (file/directory), size, permissions, owner, group, modification date.

### find - Search Files

```bash
aeroftp-cli find sftp://user@host /var/www/ "*.php"
```

Searches recursively for files matching the glob pattern. Uses server-side search when available, falls back to BFS traversal.

### df - Storage Quota

```bash
aeroftp-cli df sftp://user@host

# Recursive used-storage scan for no-quota backends (FTP/FTPS/SFTP/S3/WebDAV).
# Scans the profile initialPath subtree; --full scans from the account root.
aeroftp-cli df --profile "My S3" --scan
aeroftp-cli df --profile "My S3" --scan --full
```

Displays used/total storage with a visual progress bar. Returns exit code 7 if the protocol doesn't support storage info.

`--scan` computes `used` recursively for backends with no quota API (S3 list-recursive, WebDAV `Depth:infinity` with a BFS fallback, generic BFS elsewhere) and caches it on the profile so a later `df` / `profiles` shows it without rescanning. A user-set manual total cap (`options.manualTotalBytes` on the profile, also accepted via `--manual-total "50 GB"` on `profile-add` / `profile-duplicate`) is a TRUE override: it wins even over an API-reported total, because SFTP `statfs` reports the whole server disk rather than the user's allotment. The effective used/total/% follows the single `resolveEffectiveQuota` rule shared with the GUI, with a source marker (api / manual / scan).

### tree - Directory Tree

```bash
# Full tree
aeroftp-cli tree sftp://user@host /var/www/

# Limit depth
aeroftp-cli tree sftp://user@host /var/www/ -d 2
```

Renders a tree with Unicode connectors (├──, └──) showing the directory hierarchy. Cycle-safe with visited-path tracking.

### size - Total Size and Object Count

```bash
# Scan the profile initialPath subtree
aeroftp-cli size --profile "My S3" /

# A specific subtree, JSON output
aeroftp-cli --json size --profile "My S3" /backups
```

Reports the recursive object count and total bytes under a path. It reuses the same scan engine as `df --scan`: S3 flat list-recursive, WebDAV `Depth:infinity` with a BFS fallback, generic BFS elsewhere, and the same depth/entry caps. Files and directories are reported separately because SFTP/FTP/WebDAV model real directories that object stores do not. A capped scan sets `truncated: true` (JSON) or prints a `TRUNCATED` marker. A scan stopped by the user prints `CANCELLED` and, in `size --json`, sets both `cancelled: true` and `truncated: true` together (the field is `cancelled`, not `scan_cancelled`). A `--max-depth` that was respected is not a truncation: `depth_limited: true` records that the figure is a lower bound of the full tree and a complete answer to the depth that was asked. Never issues a per-file `stat()`. The first Ctrl+C (or SIGTERM, or Ctrl+Break on Windows) is a cooperative cancel: the lower bound is printed and the command exits **4** (partial), the same code `reconcile` uses for a partial result, so a script can tell an interrupted measurement from a complete one. Exit 130 is only a second Ctrl+C, when the process-wide handler force-exits. Note that `df --scan` shares this scan engine and this signal but still exits 0 when cancelled: only `size` was changed here, and the two are worth reading together before scripting against either.

### head - First N Lines

```bash
# Print first 20 lines (default)
aeroftp-cli head --profile "server" /var/log/app.log

# First 5 lines
aeroftp-cli head sftp://user@host /var/log/app.log -n 5

# JSON output
aeroftp-cli head --profile "server" /path/file.txt -n 3 --json
```

Prints the first N lines of a remote text file. Default: 20 lines. Files larger than 500 MiB are rejected with exit code 4 (`TransferFailed`). Binary files return exit code 5 in line mode (`--bytes N` reads raw bytes, base64 in JSON when not valid UTF-8).

### tail - Last N Lines

```bash
# Print last 20 lines (default)
aeroftp-cli tail --profile "server" /var/log/app.log

# Last 5 lines
aeroftp-cli tail sftp://user@host /var/log/app.log -n 5
```

Similar to `head` but prints the last N lines. Useful for viewing log files.

### touch - Create Empty File

```bash
# Create a new empty file
aeroftp-cli touch --profile "server" /remote/path/newfile.txt

# Verify file already exists
aeroftp-cli touch --profile "server" /remote/path/existing.txt
```

Creates an empty file if it doesn't exist. If the file already exists, confirms it without error (exit code 0).

### hashsum - Compute File Hash

```bash
# SHA-256 hash
aeroftp-cli hashsum --profile "server" -a sha256 /data/file.bin

# MD5 hash
aeroftp-cli hashsum sftp://user@host -a md5 /data/file.iso

# BLAKE3 hash
aeroftp-cli hashsum --profile "server" -a blake3 /path/file.dat

# JSON output
aeroftp-cli hashsum --profile "server" -a sha256 /file.txt --json
```

Supported algorithms: `md5`, `sha1`, `sha256`, `sha512`, `blake3`, plus the server-only `quickxor` (OneDrive) and `dropbox` (Dropbox content hash). Output format matches standard `sha256sum` format: `<hash>  <path>`.

When the backend can supply the requested digest without transferring the file, `hashsum` takes a server-side fast-path and never downloads it: S3/MinIO/R2 `md5` from the object ETag, Backblaze B2 `sha1` from `contentSha1`, pCloud via its checksum API, Google Drive / OneDrive / Box / Dropbox from their listing metadata, SFTP by running `sha256sum` on the server over an exec channel, ownCloud/Nextcloud WebDAV from the `oc:checksums` property, and FTP/FTPS when the server advertises `HASH`/`XSHA256`/`XMD5`/`XCRC` in `FEAT`. `sha512`/`blake3`, multipart/SSE S3 objects, and other backends without a cheap digest for a locally computable algorithm fall back to download-and-digest automatically (same result, just slower). `quickxor` and `dropbox` never fall back to local hashing: they exit 7 when the backend has no matching server digest, even with `--download`. A backend that reads parts of a file is hashed as the bytes arrive, with nothing written to disk; one that can open connections of its own (SFTP, FTP, S3, B2, WebDAV, Azure) reads a large file over up to 4 of them, and a read that stalls resumes where it stopped. Any other backend downloads the file into the AeroFTP cache folder first, never the temporary folder (often a RAM-backed tmpfs), and the command fails before the transfer if that disk lacks room.

### check - Verify Local/Remote Match

```bash
# Compare local and remote directories
aeroftp-cli check --profile "server" /local/dir /remote/dir

# Request content comparison where both sides provide SHA-256
aeroftp-cli check --profile "server" /local/ /remote/ --checksum

# One-way: only check files that exist locally
aeroftp-cli check --profile "server" /local/ /remote/ --one-way

# JSON output with details
aeroftp-cli check --profile "server" /local/ /remote/ --json
```

Compares local and remote tree state and reports matches, differences and missing paths. The default comparison is size-based. With `--checksum`, plain (non-crypt) paths request local SHA-256 and the provider's remote checksum. A pair is compared by content only when the remote checksum is also SHA-256; otherwise it falls back to size, including unsupported checksums and crypt overlays. The text output then says how many files were matched by size alone, and the `check` JSON carries `checksum` (`compared`, `unverifiable`). The `check` JSON `details` array omits matching entries, and its entries have no `compare_method` field. Use `reconcile --checksum --json` for per-pair `compare_method` (`checksum` or `size`) on matching and differing pairs; do not treat every exit `0` as content-integrity proof. Reports: matches, differences, files missing on either side. When either scan could not read its whole tree (a local directory it cannot read, a remote directory that fails to list, the entry cap), the result is `partial` rather than `ok`, and the JSON output says which scan: `local_scan_incomplete`, `local_scan_errors`, `local_scan_truncated`, `remote_scan_incomplete`, `remote_scan_errors`, `remote_scan_truncated`. The paths a scan did not see are named as well, in `local_scan_boundaries` and `remote_scan_boundaries`, each entry a `{"path": ..., "reason": ...}` object, with the same list printed on stderr in text mode; a scan that saw everything adds no key, so the document of a clean run is unchanged. A link the walk did not follow is in that list too, with the reason `link_not_followed`, because what sits behind it was not read either. On stderr the list stops at 20 paths and says how many more there are, so it cannot bury the summary line above it. A gap with a name makes the result `partial`: the comparison still runs and the report says which paths the verdict does not cover. A gap the scan cannot name at all (its own root did not open, it was cancelled, it stopped at the entry cap) is refused instead: exit `4` with no report, because nothing can say which part of the tree a verdict would cover. Exit codes: `0` (the trees match, both scans are complete and neither left a named path out), `4` (differences found, the result is partial, or the run was refused for a gap with no name), `5` (invalid usage).

### cryptcheck - Verify Crypt/Cleartext Integrity

```bash
# Compare a local cleartext directory against a remote encrypted directory
aeroftp-cli cryptcheck --profile "server" /local/cleartext /remote/encrypted

# Use MD5 instead of SHA-256
aeroftp-cli cryptcheck --profile "server" /local/ /remote/ -a md5

# Password via flag (not recommended, use AEROFTP_RCLONE_CRYPT_PASSWORD)
aeroftp-cli cryptcheck --profile "server" /local/ /remote/ --password "secret"

# JSON output with details
aeroftp-cli cryptcheck --profile "server" /local/ /remote/ --json

# Password typed as it is, salt copied from rclone.conf (obscured)
aeroftp-cli cryptcheck --profile "server" /local/ /remote/ --password "secret" --password2 "<obscured>" --password-form clear --salt-form obscured
```

`--password-form` and `--salt-form` say how `--password` and `--password2` (or `AEROFTP_RCLONE_CRYPT_PASSWORD` / `AEROFTP_RCLONE_CRYPT_PASSWORD2`) are written: `clear` as typed, `obscured` as rclone.conf keeps them. The default, `auto`, reads an rclone-obscured value as such, and refuses a value of 22 characters or more whose reading would be 2 characters or fewer, since that reading is as likely wrong as right (a salt rclone generates reveals to nothing): pass `clear` or `obscured` for it.

Verifies the integrity of files stored on a remote encrypted with `rclone crypt`. Stream-decrypts the remote files (without saving to disk) and computes their hash to compare against local cleartext files. Supports `sha256` and `md5`. Reports: matches, differences, files missing on either side, and files that could not be compared. The result is `partial` when a file could not be compared, when either scan could not read its whole tree, or when either scan left out a path it can name, with the same `local_scan_*`, `remote_scan_*` and `*_scan_boundaries` JSON fields as `check`, the same 20 path cap on the stderr list, and the same refusal for a gap the scan cannot name. Exit codes: `0` (success), `4` (differences found, the result is partial, or the run was refused for a gap with no name), `5` (invalid usage).

### audit - Autonomous Server Audits

```bash
# Storage quota: alert when used/total exceeds 80%
aeroftp-cli audit storage-quota --servers '*' --threshold 80 --json

# Backup freshness: newest file under /backups must be < 7 days old
aeroftp-cli audit backup-freshness --servers "NAS" --path /backups --max-age-hours 168 --json

# File presence: confirm /www/index.html exists and is at least 1KB
aeroftp-cli audit file-exists --servers "Production" --path /www/index.html --min-size 1024
```

Predefined audit checks that run deterministic, parallel inspections across one or more saved profiles selected by the `--servers` glob (default `all`). Designed for monitoring pipelines and on-demand spot-checks. Exit codes: `0` ok (also with `--exit-code`), `1` at least one warning (quota over threshold, backup older than max age, file below min size), `2` at least one critical result (file missing) or error result (connection/query failure, unsupported quota or timeout). Invalid audit parameter values exit `3` (clap parsing errors, such as an unknown flag or a missing required argument, exit `2`). Output is JSON by default or markdown with `--markdown`. Use `aeroftp-cli audit help` to list every check; new checks are added incrementally.

### about - Server Info & Storage Quota

```bash
# Detailed server info with storage quota
aeroftp-cli about --profile "server"

# JSON output
aeroftp-cli about --profile "server" --json
```

Shows provider name, type, server info, and storage quota (used/free/total) when available. More detailed than `df` - includes protocol version, server software, and connection parameters alongside quota information. Some object-storage providers do not expose quota via the upstream API, so `about` and `df` may return provider info without quota fields.

### site - FTP SITE Commands

```bash
# A server-defined command, with or without the word SITE
aeroftp-cli site --profile "glftpd" USER alice
aeroftp-cli site --profile "glftpd" CHANGE alice ratio 5

# A password without echo, kept out of shell history: {pw} is replaced by the value
aeroftp-cli site --profile "glftpd" --secret pw CHPASS alice {pw}

# Several commands on one connection, from a file ('-' reads stdin)
aeroftp-cli site --profile "glftpd" --file admin.txt --fail-fast

# Machine-readable reply
aeroftp-cli site --profile "glftpd" --json STAT

# A saved template: text holes with --set, a secret asked without echo
aeroftp-cli site --profile "glftpd" --template "change password" --set user=alice --secret pw

# Keep the line on the profile. {pw:secret} is a hole, not a password
aeroftp-cli site-template --profile "glftpd" add "change password" "CHPASS {user} {pw:secret}"
aeroftp-cli site-template --profile "glftpd" import
aeroftp-cli site-template --profile "glftpd" list
```

Sends a `SITE` command through an FTP or FTPS connection and prints the reply exactly as the server sent it: every line of a multi-line reply, with its code (`--strip-codes` removes the `NNN-` prefixes). Servers such as glFTPd run their whole account administration through `SITE` (`USER`, `USERS`, `WHO`, `CHANGE`, `ADDUSER`, `CHPASS`, `DELUSER`...). In the TUI the same command is `:site <command>`, and its reply opens in the pager. A saved template is `:site @name key=value`.

- **Options go before the command.** Everything from the command's first word on is sent to the server as typed.
- **A reply code does not say whether the command worked.** glFTPd answers `200` to some refusals (`200 You do not have access to this command.`), so read the text. The exit code follows the code: `0` for 1xx-3xx, `10` for 4xx-5xx.
- **A command is sent once.** If the reply does not arrive within the global `--timeout` (default 60 s for `site`, up to 900: a longer value waits 900) the outcome is unknown and the exit code is `8`; if the connection is lost or the reply cannot be read after sending, it is `1`. In both cases the server may or may not have applied the command, and it is not sent again.
- **Secrets.** `--secret NAME` asks for the value without echo (or reads `AEROFTP_SITE_SECRET_<NAME>`) and puts it where `{NAME}` appears. Arguments typed on the command line stay in your shell history and are visible to other local users while the command runs. Neither the arguments nor the replies are written to any log, and `--json` names the command by its verb only (`"command": "SITE CHPASS"`). On plain FTP everything, passwords included, crosses the network unencrypted.
- **Batches** (`--file`) run on one connection; blank lines and `#` comments are skipped; the run stops at the first command that could not be sent or whose outcome is unknown, and with `--fail-fast` also at the first 4xx/5xx reply.
- **Templates.** `site-template` keeps named SITE lines on a saved profile (`list`, `add`, `remove`, `export`, `import`). `import` with no file loads the built-in glFTPd catalog; `--file` reads a catalog you wrote; a name already saved, ignoring ASCII case, is left as it is. A password position is a `{name:secret}` hole: the saved line never holds a password. `site --template NAME` fills text and number holes with `--set NAME=VALUE` (or asks on a terminal) and asks for each secret without echo, or reads `AEROFTP_SITE_SECRET_<NAME>`. `--set` refuses a secret hole. The filled line is printed to stderr with secrets masked, then sent once. `--template` cannot be combined with `--file`. In the TUI the same template is `:site @name key=value`. A template that asks for a secret is refused there, because that prompt cannot hide what is typed: use the SITE dialog, or `site --template` with `--secret`.

### dedupe - Find Duplicate Files

```bash
# Scan for duplicate files (report only)
aeroftp-cli dedupe --profile "server" /data --dry-run

# Report only, no action (default mode)
aeroftp-cli dedupe --profile "server" /data --mode skip

# JSON output with group details
aeroftp-cli dedupe --profile "server" /data --dry-run --json

# Destructive mode in a script: --force is required without a TTY
aeroftp-cli dedupe --profile "server" /data --mode newest --force --max-delete 50
```

Finds duplicate files by content hash (SHA-256). Groups files by size first (fast pre-filter), then hashes to confirm. Modes: `skip` (report only), `newest` (keep newest), `oldest` (keep oldest), `largest` (keep largest), `smallest` (keep smallest), `rename` (rename duplicates with numeric suffix), `interactive` (prompt per group), `list` (list without action).

The destructive modes (`delete`, `newest`, `oldest`, `largest`, `smallest`, `rename`) are gated like `rm -r` and `sync --delete`: in an interactive terminal they prompt for confirmation, and in a non-interactive (non-TTY/JSON/cron) context they **fail closed (exit 5)** unless `--force` is passed. A safety cap bounds how many files one run may delete/rename: default **100**, raised or lowered with `--max-delete N` (or `N%` of the scanned files); exceeding the cap aborts with exit 4. Use `--dry-run` to preview without acting.

### cleanup - Remove Orphaned Temp Files

```bash
# Dry-run: list orphaned .aerotmp files without deleting
aeroftp-cli cleanup --profile "server" /remote/path/ --json

# Delete orphaned temp files
aeroftp-cli cleanup --profile "server" /remote/path/ --force
```

Scans a remote directory recursively for `.aerotmp` files left behind by interrupted downloads. Dry-run by default. Use `--force` to delete. JSON output includes `orphans`, `bytes`, and `bytes_freed`.

On Backblaze B2 it also lists the unfinished large-file uploads under the path (sessions started with `b2_start_large_file` and never finished, which keep billing their uploaded parts as storage). With `--force` it cancels those at least `--unfinished-min-age` old (default `24h`, e.g. `6h`, `2d`); an upload with no known start time is reported but never cancelled, because it may be a transfer still running on another machine. Age alone does not prove an upload is abandoned: a transfer still running past the threshold (a very large file on a slow link) is cancelled too, so set `--unfinished-min-age` above the longest upload you expect, and run without `--force` first to see what would be cancelled. JSON output then adds `abandoned_uploads`, `abandoned_stale`, `abandoned_min_age_secs`, `abandoned_files`, and with `--force` `abandoned_cancelled` and `abandoned_cancel_errors`. If the unfinished-upload listing fails (the server refuses it, for example a key limited to another prefix, or it does not end within 200 pages), nothing is cancelled and the CLI counts it as one scan error: JSON output then has no `abandoned_*` field, `status` is `partial` and the exit code is not 0, so a missing field after a failed run does not mean the provider has no unfinished uploads. The MCP report adds `abandoned_error` with the reason. `cleanup` refuses the global selection flags (`--include`, `--exclude-global`, `--include-from`, `--exclude-from`, `--files-from`, `--files-from-raw`, `--min-size`, `--max-size`, `--max-age`, `--max-depth`) with exit 5: it cleans the whole path, so narrow the path instead.

### sync - Synchronize Directories

```bash
# Preview what would be synced
aeroftp-cli sync --profile "server" ./local/ /remote/ --dry-run

# Upload only
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction upload

# Download only
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction download

# Sync with delete (mirror mode)
aeroftp-cli sync sftp://user@host ./local/ /remote/ --delete

# Exclude patterns
aeroftp-cli sync --profile "server" ./local/ /remote/ --exclude "*.tmp" --exclude ".git"

# Safety limit: abort if more than 50 files would be deleted
aeroftp-cli sync --profile "server" ./local/ /remote/ --delete --max-delete 50

# Safety limit: abort if more than 25% of files would be deleted
aeroftp-cli sync --profile "server" ./local/ /remote/ --delete --max-delete 25%

# Detect renamed files to avoid re-upload
aeroftp-cli sync --profile "server" ./local/ /remote/ --delete --track-renames --dry-run
# Without --track-renames: 1 upload + 1 delete
# With --track-renames: 1 server-side rename (no data transfer)

# Time-based bandwidth schedule
aeroftp-cli sync --profile "server" ./local/ /remote/ --bwlimit "08:00,512k 12:00,10M 18:00,512k 23:00,off"

# Simple bandwidth limit (alternative to --limit-rate with schedule syntax)
aeroftp-cli sync --profile "server" ./local/ /remote/ --bwlimit "1M"

# Generate Reed-Solomon recovery sidecars after successful uploads
aeroftp-cli sync --profile "Backup" ./photos/ /backup/photos/ --direction upload --error-correction

# Pick an overhead level: low=7, medium=15, quartile=25, high=30, or 5-50
aeroftp-cli sync --profile "Backup" ./photos/ /backup/photos/ --direction upload --ec=quartile

# GUI Backup / Update preset: never overwrite a destination copy that is newer
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction upload --update --conflict-mode skip

# Mirror with One-way Update: keep newer destination files and delete destination-only files
# Preview first; choose the deletion ceiling deliberately for an unattended real run
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction upload --update --delete --dry-run
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction upload --update --delete --max-delete 10%

# Compare same-size files by checksum instead of modification time
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction upload --checksum --dry-run

# A wider same-instant window (seconds) for a store whose clock drifts
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction download --modify-window 60
```

How an unchanged file is recognised: in one-way sync (`--direction upload` or `download`) a file is skipped when the sizes match and the destination copy is not older than the source, within the modification window. This is what lets `sync` converge on backends whose listings report the upload time as the object's mtime (S3 and compatible stores). Objects uploaded by AeroFTP or rclone also carry the source mtime as `x-amz-meta-mtime`, which `stat` and downloads use, so a per-object comparison is exact; listings do not expose metadata, hence the rule above for the scan. The trade-off is the same as rclone's `--update`: a destination edited later than the source with content of the same size is treated as current; when that can happen, add `--checksum` or run `check` afterwards. `--skip-matching` (alias `--size-only`) skips on size alone.

The modification window is the one rule the GUI compare, the CLI and MCP `sync_tree` share: two times within 2 s (or `--modify-window SECS`) are the same instant, and the window is raised to the precision the backend keeps its times with. A backend whose listing carries no comparable time is compared by size only, and the run says so on stderr and in the JSON result (`modify_window`): an FTP server without MLSD is the common case, since `LIST` dates are server-local with no zone. A date that is missing or does not read leaves the sizes to decide, as the GUI does.

A file present on both sides is a change when the sizes differ, or when the sizes match and the source copy is newer than the destination beyond the window; a pair of the same size is current when its times are within the window, when the destination copy is the newer one, or when the dates cannot order it (see above). In one-way sync a change goes to the destination: the source copy wins (the GUI Mirror preset). `--update` applies to a changed pair only: it leaves one alone when the destination copy is newer than the source beyond the window, as rsync's `--update` does (the GUI Backup and Update presets), and also one the dates cannot order, since the destination may be newer; a destination whose date is the same within the window is not newer, and a changed pair of that kind is transferred. It applies to `--direction upload` and `download` and is refused with `both`. A change the dates cannot order (a different size inside the window, a date that is unknown, a size-only window) is a conflict: `--conflict-mode source` (the one-way default) transfers it, `--conflict-mode skip` leaves the destination as it is. Every pair left alone this way is named on stderr and listed in the JSON result under `conflicts_open`.

In `--direction both`, `newer` and `older` need dates that order the pair. When they do not (a size-only window, a missing date, the same date within the window), the bisync snapshot says which side changed since the last sync and that side is the newer one; when it cannot tell (no snapshot, both sides changed), the pair is left open: skipped, named on stderr and listed under `conflicts_open`. A pair left open stays open until it is settled: make the two copies the same, choose a rule for it (`--conflict-mode rename`; `larger` or `smaller` only settle copies of different sizes), or sync it one way (`--direction upload` or `download` with `--files-from` naming it). `--resync` does not settle it, and deleting one copy by hand is not a way out: with `--delete` the next run deletes the other copy too. The size is never taken as a stand-in for the date. The snapshot records only what a run settled: a pair it left open, or a transfer it did not finish, keeps the entry it had before (except after `--resync`, which decides without the snapshot and drops the entries of the pairs it saw and did not settle, so a later run has no earlier state to settle them by), and a downloaded file is recorded as it was when its download completed. With no comparable time, a pair of the same size is current only when the snapshot says the local copy has not changed since; a same-size local edit is uploaded (under `newer`; `older` keeps the side that did not change, so it downloads the remote copy over it). The snapshot keeps no content hash: a local copy whose only change is its modification time (a `touch`, a copy that does not keep the time, a restore with an older time) counts as a local edit too, and under `newer` it is uploaded over a same-size remote copy the backend cannot tell apart. The snapshot's local side is always read with the local clock, whatever `--modify-window` says. The two-way modes (`older`, `larger`, `smaller`, `rename`) are refused in a one-way sync instead of being ignored; `newer` is accepted there and has no effect (the source copy wins), because scripts exported by the GUI carry it whatever the direction. A file whose upload an earlier attempt of the same command (`--retries`) failed on is uploaded again whatever the conflict mode says, since the copy on the server may be that attempt's partial (with `--immutable` it is refused, exit 4). A later command does not know about it, so there the copy under `newer` is compared before it replaces anything: a finished download that is shorter than the local file and equal to its first bytes is what a cut upload leaves, and the local file is kept and named as an error (exit 4), on every run until you decide. To send the file again use `--direction upload` with `--files-from` naming it, or `put`; if the file was really shortened that way on the server, `--direction download` takes it. The comparison is not made when the snapshot says that only the server's copy changed since the last sync, or with `--inplace`.

`--checksum` compares the files of the same size by content: the backend's server-side checksum against a local digest of the same algorithm (SHA-256, SHA-512, BLAKE3, SHA-1 or MD5, strongest first). A match is current whatever the dates; a mismatch is a change and is decided like one. A file without a checksum both sides can compute (a backend without server-side checksums, a crypt overlay) is compared by size and time, and the run counts those (`checksum.unverifiable` in the JSON result). It cannot be combined with `--skip-matching`.

With `--delete`, a one-way sync also removes the destination directories its deletes left empty, deepest first, on every backend: local directories (`--direction download`) and remote ones, through the backend's own `rmdir`, which since 4.2.1 refuses a directory that holds anything (FTP `RMD` and SFTP `rmdir` by protocol, Box and pCloud with their non-recursive calls, the object stores by removing only the directory marker, every other cloud API by listing first). A directory is removed only when the source has no directory of that name and the exclude list does not name it; a file the run's listing did not show (an excluded one, one written since, a dot file an FTP `LIST` hides) makes the removal fail, and the directory is kept with a note that says how many entries it holds, or the server's refusal. The dry run lists them as `RMDIR (..., if empty after the deletes)`; the JSON result counts the removed ones in `dirs_deleted` and lists every one kept after a failed removal, with the reason, under `dirs_kept`.

`sync --local` (local-to-local) copies every file from the source to the destination without planning, so it refuses `--direction download` and the planning flags (`--delete`, `--max-delete`, `--conflict-mode`, `--update`, `--checksum`, `--modify-window`, `--skip-matching`, `--track-renames`, `--backup-dir`, `--compare-dest`, `--copy-dest`, `--from-reconcile`, `--resync`, `--watch`, `--files-from`, `--files-from-raw`) with exit 5 instead of ignoring them.

In the AeroSync GUI, choose **Mirror** and enable **Skip newer destination files (One-way Update)** for the `--update --delete` combination. It keeps the one-way direction: the conflict policy cannot copy a newer destination back to the source. Different contents with equal dates within the comparison window still follow the source; files without comparable dates are compared by size, and size differences remain unresolved for review. The destructive confirmation still applies to deletes and is reset when the option changes. Saved presets, `.aerosync` templates and exported scripts retain the option; older files keep ordinary Mirror behavior.

The **Sync Scheduler** is in the AeroCloud panel and in Settings > AeroCloud, and it schedules the AeroCloud worker. The AeroSync window runs a plan only when you start it. Dedicated scheduled AeroSync jobs are tracked in [Requested 101](https://github.com/axpdev-lab/aeroftp/discussions/1424). Foreground AeroSync GUI and CLI Mirror Update keep their stateless deletion contract.

In AeroCloud, enable the same option under **Send Only** or **Receive Only**. AeroCloud runs in the background and keeps a baseline: with additive backup off, One-way Update deletes **only destination-only files with proof of a real, stabilized AeroCloud transfer**. A destination-only file that this device has never synced is kept and reported by name in preview and execution, including later cycles; it is not silently added to the baseline. For example, if a phone uploads a new photo to the cloud and is then lost, running AeroCloud from a PC that never saw the photo preserves that sole copy. The dashboard lists the kept files; CLI JSON exposes `reviewRequiredFiles` and each skipped entry's `needsReview` flag. To decide on intentional deletions, open the same source and destination in AeroSync, select Mirror with One-way Update, review the plan and confirm the deletions. The stateless AeroSync GUI and CLI `sync --update --delete` retain the original mirror semantics and can delete untracked destination files under their existing confirmation/deletion-cap rules.

AeroCloud stores a separate receipt only after a real, stabilized transfer to that destination. The receipt is bound to the resolved endpoint, authenticated account or namespace, local root, destination side and exact counterpart; changing those settings cannot lend old deletion authority to another target. Where a provider exposes no authenticated account identity, files remain protected. ImageKit binds proof to its authenticated high-entropy API credential generation, so rotating that key conservatively retires prior authority. A Skip, an identical/mirrored pair or an old v2 comparison baseline does not create that receipt. Legacy entries remain protected until a real transfer establishes proof; changing the destination side, remapping its counterpart or replacing the index from a foreground sync can conservatively remove deletion authority. Destination-only files are deleted only with a matching receipt and unchanged recorded size/mtime; detected modifications and unverifiable state are preserved and named for review, including changes found immediately before deletion. These are metadata checks, so a content rewrite that preserves both size and timestamp cannot be distinguished without content verification. Providers without conditional writes also leave a race between a successful upload and capture of its destination metadata; the receipt is not a byte-for-byte attestation.

One-way Update inspects relevant changed rows and deletion candidates through the provider's STAT channel before deciding. After a successful scan, it caches verified LIST-to-STAT clock conversions separately from transfer receipts. The next scan or preview reuses a conversion only for the same account/root, exact raw listed snapshot and unchanged verified local snapshot; this avoids repeated HEAD requests for unchanged S3 objects whose server upload date differs from their logical file date. The first scan of such a tree still needs those inspections. Changed or unknown snapshots are inspected again, and attempted mutations invalidate cached observations even if they fail. The cache never grants deletion authority or replaces the fresh pre-mutation checks. A file that disappears, changes type or cannot be inspected is kept and reported individually; unrelated transfers continue and deletions remain disabled for that incomplete cycle. During One-way Update, real stabilized transfers retain their receipts and exact counterpart bookkeeping even when another file fails; failed, uncertain and unsettled transfers never gain proof. A temporary failure to read the authenticated account preserves existing receipts without using them or minting new ones, so authority can recover on the next known-account cycle.

AeroCloud separates the current scan's directory guard from its persisted receipt identity. Native volume/file identities survive remounts when available: Linux filesystem UUID and opaque file handle (or NFS export and server handle), macOS volume UUID/file ID, and Windows volume serial/128-bit file ID. No marker is written into the source tree. Where native identity is unavailable, Linux 6.8 or newer can bind authority to a boot ID, guaranteed nonreused mount-instance ID and directory inode. An unmount/remount or reboot then conservatively retires that authority, even when a FUSE mount reuses the old device and inode numbers. Scan, execution and cache guards also distinguish those mount instances. When neither native identity nor a safe mount-instance token can be verified, existing receipts are retained but cannot authorize deletion and new transfers cannot mint proof. Review those destinations in AeroSync; device/inode numbers or creation time alone are insufficient.

AeroCloud rechecks current source/destination state immediately before each One-way Update transfer or deletion, including native bulk transfers. This is a best-effort check: providers without conditional writes cannot prevent another writer changing a file between the final check and the write. A source edited during upload is left as an unsettled conflict instead of retrying against its own server-stamped copy; review both copies in AeroSync and explicitly resolve the transfer before resuming One-way Update.

Full AeroCloud scans and watcher events use the same timestamp and baseline rule, including native bulk transfers. An empty or incomplete source, incomplete destination scan or non-authoritative remote source listing cannot authorize deletes. The mass-deletion gate still blocks at least 10 **receipt-authorized** deletions when they exceed half the destination files. Preview and execution report that refusal as an error and retain the last good baseline. AeroCloud retains destination directories; two-way sync and existing configurations keep their previous behavior.

Sync options: `--direction` (upload/download/both), `--dry-run`, `--delete` (in a non-interactive shell, a pipeline or an agent run, `--delete` is refused unless `--max-delete N` or `N%` caps it or `--dry-run` previews it: rclone deletes by default, AeroFTP asks for the ceiling first), `--exclude`, `--error-correction[=LEVEL]` / `--ec[=LEVEL]`, `--max-delete`, `--backup-dir`, `--backup-suffix`, `--track-renames`, `--bwlimit`, `--conflict-mode`, `--update`, `--checksum`, `--modify-window`, `--skip-matching` / `--size-only`, `--resync`.

`--exclude` (repeatable, joined by the global `--exclude-global` and `--exclude-from`) is read by `sync`, `sync --watch`, `sync-doctor` and `reconcile` with the matcher the desktop app uses, case-insensitively. A bare name such as `node_modules` or `.git` matches any folder or file of that name, and an excluded folder takes everything under it with it; `*` also crosses folders, so `a*z` excludes `abc/xyz`; a pattern with `/` matches that run of folders anywhere, and a leading `/` anchors it at the root. Since 4.2.1 an invalid pattern, or an `--exclude-from` file that cannot be read, is a usage error (exit 5): before, an invalid pattern was dropped in silence and the files it was meant to protect stayed in scope.

`--max-delete N%` caps each side on its own at N percent of the files the scan found there, rounded down: `--max-delete 50%` allows 1 delete of 3 files and none of 1, so a cap under 100% never lets a run delete every file of a side.

With `--immutable`, a planned transfer whose destination already exists is not made. On an upload the sizes of the two listings are compared: a destination of another size is refused as an error (exit 4, named in the JSON `errors`), since it is most often the partial an interrupted upload left, and one of the same size is counted in `skipped`. The size is not compared where it cannot be trusted (the same cases as `put --immutable`, and a 0 on FTP, which a `LIST` row without a readable size also reads as); such a destination is skipped, unless an earlier attempt of the same command (`--retries`) failed on it: then it is refused too (exit 4). That record does not reach a later command or the next cycle of `sync --watch`. A download over an existing local file is skipped and counted in `skipped`: a download lands through a temporary file, so a local file is never a partial one.

Ctrl+C stops a `sync` in any phase (transfers, renames, deletes, the removal of emptied directories) and ends it with exit 130 and `"status": "interrupted"`; the counters say what was done before it. `get -r`, `put -r` and `get` / `put` with a glob do the same. A second Ctrl+C force-exits.

`--error-correction` is opt-in for CLI sync and protects uploaded remote files at rest by writing a sibling `<remote>.aerocorrect` sidecar after each successful upload. If no level is supplied the CLI uses `medium` (15% target overhead). When enabled, sync automatically excludes `*.aerocorrect` from comparisons so parity sidecars are not mirrored back as user data or deleted as orphans. Remote deletes best-effort remove the protected file's companion sidecar after the primary delete succeeds; missing sidecars are ignored and sidecar delete failures do not fail the file delete. Windowed sidecar generation has a default 1 GiB per-source-file cap; larger files are uploaded normally and counted as `ec_skipped_too_large`. JSON sync reports include `ec_generated`, `ec_skipped_too_large`, `ec_skipped_low_benefit`, `ec_generate_failed`, `ec_sidecar_deleted`, and `ec_sidecar_delete_failed` when EC is enabled. Local-to-local sync ignores this flag.

#### Bisync (bidirectional)

```bash
# Bidirectional sync (default --direction both)
aeroftp-cli sync --profile "server" ./local/ /remote/

# Conflict resolution: newer file wins (default)
aeroftp-cli sync --profile "server" ./local/ /remote/ --conflict-mode newer

# Other modes: older, larger, smaller, skip (two-way only; one-way takes source or skip)
aeroftp-cli sync --profile "server" ./local/ /remote/ --conflict-mode skip --dry-run

# Rename mode: keep both versions (local uploaded as .conflict-{timestamp})
aeroftp-cli sync --profile "server" ./local/ /remote/ --conflict-mode rename

# Force full resync (ignore previous snapshot)
aeroftp-cli sync --profile "server" ./local/ /remote/ --resync

# Keep a copy of each local file before sync deletes it (local deletes only;
# overwritten files and remote deletes are not backed up)
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction download --delete --backup-dir /tmp/bak
```

Bisync saves a `.aeroftp-bisync.json` snapshot after each successful sync. This enables delta detection: files deleted on one side are propagated to the other with `--delete`.

#### Continuous Sync (Watch Mode)

Watch a local directory for changes and re-sync automatically. Runs in the foreground, stopped with Ctrl+C.

```bash
# Watch and sync on changes (default: native watcher, 15s cooldown, 5min rescan)
aeroftp-cli sync --profile "server" ./local/ /remote/ --watch

# Upload-only watch
aeroftp-cli sync --profile "server" ./local/ /remote/ --direction upload --watch

# Poll mode for network filesystems (NFS, SMB)
aeroftp-cli sync sftp://user@host ./local/ /remote/ --watch --watch-mode poll

# Custom cooldown and rescan interval
aeroftp-cli sync --profile "server" ./local/ /remote/ --watch --watch-cooldown 30 --watch-rescan 600

# Skip initial sync, only react to changes
aeroftp-cli sync --profile "server" ./local/ /remote/ --watch --watch-no-initial

# NDJSON output for monitoring pipelines
aeroftp-cli sync --profile "server" ./local/ /remote/ --watch --json
```

Watch options:

| Flag | Default | Description |
|------|---------|-------------|
| `--watch` | false | Enable continuous sync |
| `--watch-mode` | auto | Watcher backend: `auto`, `native`, `poll` |
| `--watch-debounce-ms` | 1500 | Debounce window for filesystem events |
| `--watch-cooldown` | 15 | Minimum seconds between consecutive syncs |
| `--watch-rescan` | 300 | Full rescan interval in seconds (0 to disable) |
| `--watch-no-initial` | false | Skip initial full sync on startup |

Output per cycle (text mode on stderr):
```
[14:32:01] Sync #1 (initial) -- 12 up, 0 down, 0 del (3.2s)
[14:35:18] Sync #2 (watcher: 2 paths) -- 2 up, 1 down, 0 del (0.8s)
[14:37:01] Sync #3 (rescan) -- no changes (0.2s)
```

With `--json`, each cycle emits one NDJSON object on stdout with `cycle`, `trigger`, `uploaded`, `downloaded`, `deleted`, `skipped`, `errors`, `elapsed_secs`, and `timestamp` fields.

Anti-loop protection: an event during a sync or within the cooldown window does not start a cycle; it is kept, and one cycle syncs what came in when the cooldown ends. Reads are ignored, and so is the bisync snapshot (`.aeroftp-bisync.json`) that every `both` cycle rewrites, so a cycle never starts the next one. Editor temp files (`.swp`, `.tmp`, `~`, `.aerotmp`) are automatically filtered. When the system drops events (an inotify queue overflow), the next cycle rescans the whole tree instead of trusting its snapshot.

### reconcile - Categorized Local/Remote Diff

```bash
# Detailed diff with all 4 categories (matches / differs / missing-remote / missing-local)
aeroftp-cli reconcile --profile "server" ./local /remote --json > diff.json

# Summary mode (counts only, faster for large trees)
aeroftp-cli reconcile --profile "server" ./local /remote --reconcile-format summary

# Feed the diff into a sync command without re-scanning
aeroftp-cli sync --profile "server" ./local /remote --from-reconcile diff.json --direction upload
```

`reconcile` returns a structured diff in 4 buckets, designed for AI agents and CI pipelines that need to *plan* a sync before executing it. Pair with `sync --from-reconcile` to skip the rescan.

### sync-doctor - Pre-Sync Preflight Checks

Scan completeness here describes whether the preflight's counts cover the whole tree. An `attention` result with a scan risk does not certify a subset of files; use the suggested dry run to inspect actions, or `check` / `cryptcheck` for a comparison that names unseen paths. The preflight therefore reports completeness counts and risks, while those comparison commands report per-path boundaries.

```bash
# Preflight: risks + suggested next command
aeroftp-cli sync-doctor --profile "server" ./local /remote --json

# Include an AeroSync EC sidecar cost estimate without generating parity
aeroftp-cli sync-doctor --profile "server" ./local /remote --ec=medium --json
```

Emits a JSON report with planned upload/download/delete counts, bandwidth estimate, top-level diff buckets, and a `suggested_next_command` field containing an `aeroftp-cli sync ... --dry-run --json` follow-up. The suggestion omits `--ec-max-overhead`; append the same value used in preflight when that estimate limit matters. When either scan could not read its whole tree (a local directory it cannot open, a local file it can list but not stat, a remote directory that fails to list, the remote depth limit, the entry cap), the counts above are a lower bound: the status is `attention` rather than `ok`, the exit code is `4` rather than `0`, the `checks` array gains `local_scan_complete` and `remote_scan_complete` with the error count and the truncation flag, the summary gains `local_scan_incomplete`, `local_scan_errors`, `local_scan_truncated`, `remote_scan_incomplete`, `remote_scan_errors` and `remote_scan_truncated`, and `risks` says which side is partial. No field is renamed or removed. With `--error-correction[=LEVEL]` / `--ec[=LEVEL]`, sync-doctor automatically excludes `*.aerocorrect` from scans and adds estimate fields (`ec_enabled`, `ec_level_pct`, `ec_estimated_sidecars`, `ec_estimated_overhead_bytes`, `ec_skipped_too_large`, `ec_max_file_size`, `ec_skipped_low_benefit`) without computing or uploading parity. **Recommended discovery surface for AI coding agents** before they execute mutating sync.

### AEROSYNC-EC - Sync Error Correction Sidecars

AeroSync stores Reed-Solomon parity next to each protected remote file as
`<remote-file>.aerocorrect`, using the same unified `AEROCORR` format v2 as
standalone `correct` and detached AeroVault recovery. The locator is triplicated
with per-copy checksums; per-shard checksums localize damaged parity rather than
rejecting the whole file for a single flipped bit. The locked `aerovault` crate
provides this shared engine through `src-tauri/src/error_correction/mod.rs`.

Generation and verification process 64 MiB windows. The default source-file cap
is 1 GiB, so the old 256 MiB single-buffer limit no longer applies. The CLI opts
in per run with `sync --error-correction` or `--ec` (default level `medium`, 15%).
`--ec-max-overhead <PCT>` skips a sidecar whose serialized size would exceed that
percentage of the protected file; `0` disables this benefit gate. This matters
for tiny files, where fixed parity-shard floors dominate the nominal overhead.
The sync-doctor estimate uses the same windowed geometry without generating
parity and reports skipped-large and skipped-low-benefit candidates.

As of v4.3.0, CLI `sync --ec` generates sidecars after successful uploads; it does not automatically verify or repair downloaded files. The separate desktop sync repair path requires an expected SHA-256 from the scanned item and skips repair when that hash is unavailable; an S3 MD5 is not a SHA-256 authenticity anchor.

For explicit recovery, download the damaged file and its `.aerocorrect` sidecar, then use a SHA-256 of the known-good content obtained independently from a trusted source:

```bash
aeroftp-cli get --profile "Backup" /backup/report.bin ./report.bin
aeroftp-cli get --profile "Backup" /backup/report.bin.aerocorrect ./report.bin.aerocorrect
aeroftp-cli correct repair ./report.bin --parity ./report.bin.aerocorrect --expect-sha256 YOUR_64_HEX_SHA256
```

Replace the hash placeholder before running the command. A bare `correct repair` checks the sidecar's own content hash for integrity, but that hash does not authenticate a sidecar supplied by an attacker who can replace both objects. Detached recovery data must be refreshed after content changes.

A repair that writes the file leaves a persistent `<file>.aerolock` beside it. `correct gen` likewise leaves locks next to the source and the sidecar it writes. Leave these files in place so readers and writers continue to coordinate on the same lock. A read-only verify leaves no new lock. AeroFTP sync excludes these locks even when Error Correction is off.

EC covers damage within the selected Reed-Solomon budget. It does not recover
logical deletes, ransomware replacing a whole file, complete file loss or damage
beyond that budget. Each protected file adds a remote object and the selected
storage overhead. The text EC summary reports generated, skipped-too-large and failure outcomes, but omits low-benefit skips. Those skips appear per file on stderr unless quiet mode suppresses the messages, and in the `ec_skipped_low_benefit` JSON counter. Inspect stderr or request JSON and check the EC counters before treating a backup as protected. Desktop sync also reports its verification and repair outcomes.

### transfer - Cross-Profile Transfer

Copy files directly between two saved profiles without exposing credentials in the shell.

```bash
# Preview plan, checks, and risks
aeroftp-cli transfer-doctor "FTP Aruba" "AWS S3" /www.site.it /backup/site --json

# Execute a recursive copy
aeroftp-cli transfer "FTP Aruba" "AWS S3" /www.site.it /backup/site --recursive

# Skip files that already exist on destination
aeroftp-cli transfer "Cloudflare R2" "Wasabi" /logs /archive/logs --recursive --skip-existing
```

`transfer` uses two vault-backed profiles, one for the source and one for the destination.

### transfer-doctor - Cross-Profile Preflight

```bash
# JSON preflight before transfer (recommended for automation/agents)
aeroftp-cli transfer-doctor "FTP Aruba" "AWS S3" /www.site.it /backup/site --json

# Recursive preflight
aeroftp-cli transfer-doctor "Cloudflare R2" "Wasabi" /logs /archive/logs --recursive --json
```

Same arguments as `transfer`, no side effects. Returns the planned copy (file list and total bytes), a risk summary (overwrites, missing source paths, destination quota pressure), and a suggested next command. Recommended preflight for automation pipelines and AI agent workflows because the output is structured and the exit code maps to risk severity.

### mount - FUSE Virtual Filesystem

Mount any remote as a local directory. Any application can then access remote files with standard tools.

```bash
# Mount S3 as local directory
mkdir /mnt/cloud
aeroftp-cli --profile "S3 Storj" mount /mnt/cloud

# Mount with read-only access
aeroftp-cli --profile "server" mount /mnt/remote --read-only

# Custom cache TTL (seconds)
aeroftp-cli --profile "NAS" mount /mnt/nas --cache-ttl 60

# Windows: mount as drive letter
aeroftp-cli --profile "server" mount Z:
```

On Linux and macOS (FUSE), supported operations include ls, cat, cp, vim, grep, mkdir, rm, touch, mv and df, and file managers such as Nautilus and Dolphin can browse the mount natively. On Windows the WebDAV bridge mounts a network drive browsable in Explorer: `--read-only` refuses all changing requests, and copying a new file to such a drive still fails with an error and leaves an empty file behind.

- **Linux/macOS**: FUSE (requires libfuse3-dev on Linux, macFUSE on macOS)
- **Windows**: WebDAV bridge mapped as network drive (zero extra software)
- Unmount: `fusermount -u /mnt/cloud` or Ctrl+C

### ncdu - Interactive Disk Usage Explorer

```bash
# Interactive TUI (navigate with keyboard)
aeroftp-cli --profile "server" ncdu /

# Scan depth limit
aeroftp-cli --profile "server" ncdu / -d 5

# Export to JSON (non-interactive)
aeroftp-cli --profile "server" ncdu / --export /tmp/usage.json

# JSON to stdout
aeroftp-cli --profile "server" ncdu / --json
```

TUI controls: Up/Down navigate, Enter opens directory, Backspace goes back, q quits.

### serve - Expose Remote as Local Server

#### serve http (read-only)

```bash
aeroftp-cli --profile "server" serve http _ / --addr 127.0.0.1:8080
# Browse at http://127.0.0.1:8080
```

#### serve webdav (read-write)

```bash
aeroftp-cli --profile "server" serve webdav _ / --addr 127.0.0.1:8080
```

#### serve ftp (read-write)

```bash
aeroftp-cli --profile "server" serve ftp _ / --addr 0.0.0.0:2121 --allow-remote-bind --passive-ports 49152-49200
# A login is required on a non-loopback address: user aeroftp, password printed at start
# Connect with any FTP client; curl asks for the password: curl -u aeroftp ftp://this-host:2121/
```

In active mode the server connects only back to the client: a `PORT` naming another host, or a port below 1024, is refused.

#### serve sftp (read-write)

```bash
aeroftp-cli --profile "server" serve sftp _ / --addr 0.0.0.0:2222 --allow-remote-bind
# Connect with: sftp -P 2222 aeroftp@localhost (the password is printed at start)
# Or: curl sftp://localhost:2222/
```

#### serve a local folder

```bash
aeroftp-cli serve webdav /srv/share
aeroftp-cli serve sftp ./public --addr 0.0.0.0:2222 --allow-remote-bind
```

Any of the four modes serves a folder of this machine instead of a remote (see [A Local Folder as the Remote](#a-local-folder-as-the-remote)): the folder is the jail root, nothing outside it can be reached.

All serve modes expose any AeroFTP provider (S3, MEGA, WebDAV, FTP, etc.) or a local folder as a local server of the chosen protocol, and stop with Ctrl+C. Every mode listens on loopback by default; a non-loopback `--addr` is refused unless `--allow-remote-bind` is given. On a loopback address no login is asked unless you set one. On any other address a login is always required: HTTP and WebDAV take `--auth-token`, generated and printed at start when it is not given; FTP and SFTP take `--auth-user` and `--auth-password`, where a missing user is `aeroftp` and a missing password is generated and printed at start. With `--quiet` only a generated credential is printed (one line on stderr); with `--format json` it is the `generated_auth_token` (HTTP, WebDAV) or `generated_auth_password` (FTP, SFTP) field. A credential you set is never printed: the banner shows `the one you set (not shown)`. Ctrl+C or SIGTERM stops a server cleanly from the moment its banner is printed.

A served file goes out as it is read, in windows paid to `--limit-rate`, so a file of any size can be served and the cap holds. HTTP and WebDAV answer a `Range` request with `206 Partial Content`. FTP accepts `REST` to resume a download, and writes `APPE` (or `REST` then `STOR`) after the bytes the file already holds; an offset past the end of the file is refused. SFTP answers a READ with at most 255 KiB, as OpenSSH's `sftp-server` does. A backend that cannot read part of a file is downloaded once into the AeroFTP cache folder (never the temporary folder) and served from there; a file it lists as empty, such as a Google Docs document, is served as what it downloads to.

### daemon - Background Service

```bash
# Start daemon (HTTP API on port 14320)
aeroftp-cli daemon start

# Check status
aeroftp-cli daemon status

# Stop daemon
aeroftp-cli daemon stop
```

The daemon enables persistent mounts, scheduled transfers, and job management via HTTP RC API at `http://localhost:14320`.

### jobs - Background Transfer Jobs

```bash
# Add a job (requires daemon running)
aeroftp-cli jobs add get --profile "S3" /backups/db.sql ./

# List jobs
aeroftp-cli jobs list

# Check job status
aeroftp-cli jobs status <id>

# Cancel a job
aeroftp-cli jobs cancel <id>
```

Jobs are persisted in SQLite (`~/.config/aeroftp/jobs.db`).

### crypt - Zero-Knowledge Encrypted Storage

```bash
# Initialize encrypted overlay on a remote directory
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt init _ /encrypted

# Re-initialize over an existing overlay (DESTRUCTIVE: orphans existing files)
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt init _ /encrypted --force

# Upload a file with encryption (content + filename encrypted)
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt put ./secret.pdf _ /encrypted

# Upload a whole directory tree (-r): every level gets an encrypted name
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt put ./photos _ /encrypted -r

# List one level (shows decrypted names)
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt ls _ /encrypted

# List the whole tree (-R): decrypted relative paths
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt ls _ /encrypted -R

# Download and decrypt a single file
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt get secret.pdf _ /encrypted ./decrypted.pdf

# Download and decrypt a directory tree (-r) into ./photos
AEROFTP_CRYPT_PASSWORD=MySecret aeroftp-cli --profile "S3" crypt get photos _ /encrypted . -r
```

By default `crypt init` is headerless: it requires a saved `--profile` (exit code 5 when omitted), stores the overlay config in the local vault for that profile and exits with code 9 if a config already exists there, because re-init rotates the salt and would permanently orphan every file already encrypted under the old overlay. With `--with-header` it writes the remote `.aerocrypt.tsv` marker and exits with code 9 if that marker exists; if it cannot verify the marker absent it refuses without writing (exit code from the probe error). Pass `--force` to overwrite intentionally (DESTRUCTIVE).

Encryption: new overlays are written as **AECR v3**. Content is AES-256-GCM-SIV (RFC 8452, 64KB blocks) under a per-file random data key wrapped with AES-256-KW (RFC 3394); filenames are encrypted with AES-256-SIV; the master key is derived with Argon2id (128 MiB / t=4 / p=4) and subkeys via HKDF-SHA256. Each content block binds its index and the total block count (length-binding), and the overlay config carries a key-bound HKDF-SHA256 MAC so its parameters cannot be tampered with. Legacy overlays (v2 GCM-SIV, v1 plain AES-256-GCM) stay readable but are never written. The cloud provider never sees file names or content.

#### Default salt: the password alone opens the vault

```bash
# Create a default-salt vault (a generated Strong password of 20+ characters is required)
AEROFTP_CRYPT_PASSWORD=... aeroftp-cli --profile "S3" crypt init _ /encrypted --use-default-salt --i-understand-linkability --emergency-kit kit.txt

# Marker and keystore config both gone: open the vault from the password alone
AEROFTP_CRYPT_PASSWORD=... aeroftp-cli --profile "S3" crypt ls _ /encrypted --use-default-salt

# Record the intent on the profile, so every connect rebuilds what is missing
AEROFTP_CRYPT_PASSWORD=... aeroftp-cli --profile "S3" crypt bind /encrypted --use-default-salt
```

`--use-default-salt` replaces the random per-vault salt with the public constant `SHA-256("AeroCrypt default salt v1")`, so the password (and keyfile, when the vault has one) alone derives the master key. When neither the remote marker nor the profile keystore holds the config, `crypt ls`, `crypt get` and `crypt put` with `--use-default-salt` rebuild it in memory, and a profile bound with the default salt (the GUI toggle, or `crypt bind --use-default-salt`) rebuilds it on connect and writes back the marker (headed vaults) and the keystore copy. A rebuild is accepted only after at least one name in the folder decrypts with the derived key: a wrong password, or a vault created with a per-vault salt, is refused (exit 6) and nothing is written, and a marker that exists but could not be probed refuses it too (exit 10). The rebuilt config carries a new random vault ID, so save a new Recovery Kit afterwards. The tradeoff is the one the flag names: the salt is public, so the password has to carry the entropy, and vaults that share a password have linkable encrypted names.

### vault - AeroVault Encrypted Container

Create and manage a single-file `.aerovault` container directly from the
CLI, for every AeroVault format: v3 (the wrapper-stack default), v2
(AES-256-GCM-SIV) and the legacy v1 WinZip-AES container. This calls the
exact backend the desktop app uses, so a CLI round-trip proves the format
end to end.

```bash
# Create an empty v3 vault (compression profile: fast | balanced | archive)
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create my.aerovault --profile balanced

# Create a v2 vault (--cascade enables the ChaCha20-Poly1305 paranoid mode)
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create v2.aerovault --vault-version v2 --cascade

# Create a legacy v1 vault
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create v1.aerovault --vault-version v1

# Add files (v3 batches sub-256KB files into shared packs before chunking).
# The version is auto-detected from the file header; --vault-version forces it.
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault add my.aerovault ./a.txt ./b.bin

# Add files and export the behind-the-scenes technical receipt
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault add my.aerovault ./*.csv --receipt receipt.json

# Show vault info (auto-detects v1/v2/v3) as JSON
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault info my.aerovault

# Extract an entry to a file or a directory destination (all versions)
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault extract my.aerovault a.txt ./out/
```

`--vault-version` accepts `v1` | `v2` | `v3` (and `auto`, the default for
`info`/`add`/`extract`, which reads the file header: v3 magic, v2
self-describing, else v1). `create` defaults to v3. v3 pipeline:
small-file batching, Gear-CDC chunking, keyed BLAKE3-128 chunk ids
(dedup), per-chunk zstd, AES-256-GCM-SIV, BLAKE3-256 cipher-block hashes;
the `archive` compression profile widens the CDC bounds for a better
ratio at the cost of finer-grained dedup. Password resolves from

### Error Correction (v4 track): Reed-Solomon error correction

v4 = v3 + non-critical "error-correction.reed-solomon" (Error Correction last wrapper). Opt-in at create:

```bash
# Create v3 + Error Correction (real RS shards on every seal; ~20% overhead, v2 grid)
# Flag spelling confirmed with Ehud Kirsh (#276): --error-correction, short alias --ec.
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create myvault.aerovault --error-correction
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create myvault.aerovault --ec   # short alias

# Info advertises it
aeroftp-cli vault info myvault.aerovault --json   # has_error_correction: true, error_correction: {enabled,algorithm:"reed-solomon",...}

# Scrub (returns checked + damaged list + the parity source repair would use)
aeroftp-cli vault scrub myvault.aerovault

# Repair (honest: "repaired R of D" or "vault left untouched"; --dry-run preview).
# Exits 1 while any damaged chunk stays unrepaired, in a dry run as well.
aeroftp-cli vault repair myvault.aerovault --dry-run
aeroftp-cli vault repair myvault.aerovault
```

**Recovery placement (the SIDECAR slice, #276).** Parity can live inside the
container (`embedded`, the default), in a sibling `.aerocorrect` recovery file
(`detached`), or `both`. Detached keeps the encrypted container byte-identical to
a plain vault (so a remote storage/browse view stays stable) and lets you add or
refresh parity *after* the fact, the concrete win over Kopia (which can only
enable EC at creation). The unified sidecar records the container's SHA-256.
A damaged container cannot match its original hash, so vault repair verifies the
reconstructed header and manifest/data against their authenticated values before
persisting anything. A foreign or stale sidecar must fail that verification.

```bash
# Create with a detached sidecar instead of embedded parity
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create myvault.aerovault --ec --recovery-placement detached

# Pick the QR-style overhead level (#276): named low|medium|quartile|high, or a number 5-50.
# Overhead is P/K; low ~7%, medium ~15%, quartile ~25%, high ~30%; default 20% (K=10/P=2).
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create myvault.aerovault --ec --recovery-level low
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault create myvault.aerovault --ec --recovery-level 12

# Add parity later to a vault created without it (reads the container, never rewrites it)
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault export-parity myvault.aerovault            # -> myvault.aerovault.aerocorrect
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault export-parity myvault.aerovault -o out.aerocorrect # custom path

# Repair from an explicit recovery file (authenticated reconstructed regions are verified)
aeroftp-cli vault repair myvault.aerovault --parity myvault.aerovault.aerocorrect
aeroftp-cli vault scrub  myvault.aerovault --parity myvault.aerovault.aerocorrect   # reports parity_source

# Drop the embedded copy once a sidecar exists (refused without one unless --force)
AEROFTP_VAULT_PASSWORD=secret aeroftp-cli vault strip-parity myvault.aerovault
```

Repair resolves the parity source in priority order: explicit `--parity` ->
`<vault>.aerocorrect` sidecar -> embedded extension, and reports which it used
(`parity_source` in `--json`). Detached parity tracks a fixed data set, so re-run
`export-parity` after editing a detached/both vault.

**Memory and interrupted updates.** Before it loads a v3 vault into memory, AeroVault compares the data section with the memory the system reports (on Linux including reclaimable cache and the swap the cgroup allows), and Error Correction checks its own buffers the same way. When the check finds that they do not fit, open, save or repair fails with the number of bytes it needs. This is a preflight estimate for the buffers it checks, not a limit on the memory of the whole process. For a trusted vault on a host with enough memory, set `AEROVAULT_V3_DATA_BUDGET_BYTES` to a byte count before starting the GUI or the CLI: it replaces that estimate (a value outside the supported range makes every v3 open fail with an error naming the range). In the GUI, AeroFTP's own check on the size of the files being added still applies. On Linux, an update that publishes a vault together with its detached sidecar keeps a recovery journal under `$XDG_STATE_HOME/aerovault/journals` (default `~/.local/state/aerovault/journals`, fallback `~/.aerovault-state/journals`), and the next open finishes or rolls back an interrupted one. If that update ran with a different `XDG_STATE_HOME`, set it back before reopening the vault. AeroFTP sync never transfers these journal folders.

See `aeroftp-cli vault --help`, [AEROVAULT-V3-SPEC §11](AEROVAULT-V3-SPEC.md#11-v4-evolution-note-t-aerovault-ecc-shipped), and [AGENTS.md](../AGENTS.md) (use direct paths for vault; `--profile` for remote servers). Receipts (`--receipt` or GUI) now include error_correction_* fields when present (P3-03). All via the shared engine (22 tests, live verified 20.1% overhead + full corrupt→repair→extract SHA-256 match).

(Closes T-AEROVAULT-ECC.)
`--password` / `-p`, `AEROFTP_VAULT_PASSWORD`, or a TTY prompt. `vault
add --receipt <path>` writes a machine-readable JSON receipt and prints a
human-readable summary to stderr (stdout stays clean JSON for piping).
Exit codes: 5 create, 4 add, 1 open/info, 2 extract.

When the global `--profile <name>` is set, `vault add` also records a
per-profile compression aggregate on that saved profile (plaintext vs
compressed bytes and ratio). It surfaces in the optional, default-hidden
`Saved` / `Saved%` columns: `aeroftp-cli profiles --show saved,saved%`
(text and `--json`) and the My Servers table column picker in the GUI.

### rclone-crypt - rclone-Compatible Encrypted Upload

```bash
# Encrypt + upload a file using the rclone crypt format (Standard mode)
AEROFTP_RCLONE_CRYPT_PASSWORD=MySecret \
    aeroftp-cli --profile "S3" rclone-crypt put ./report.pdf /backups/report.pdf

# Obfuscate filename mode (for providers with case-folding issues)
AEROFTP_RCLONE_CRYPT_PASSWORD=MySecret AEROFTP_RCLONE_CRYPT_SALT=Salt \
    aeroftp-cli --profile "S3" rclone-crypt put ./report.pdf /backups/report.pdf --filename-encryption obfuscate
```

`--password-form` / `--salt-form` (`clear`, `obscured` or `auto`) say how the password and salt are written, as for `cryptcheck` above.

A saved profile with an rclone-crypt overlay records how its stored password and salt are written. Profiles saved before AeroFTP recorded it are read automatically (a crypt remote AeroFTP imported from rclone.conf was stored as typed, so as `clear`), and one whose values could mean two things is refused with a message. Record the form once, for both secrets: the command refuses to leave one recorded and the other not.

```bash
aeroftp-cli --profile "S3" crypt set-form --password-form clear --salt-form obscured
```

A crypt secret taken from `AEROFTP_CRYPT_OVERLAY_PASSWORD` / `AEROFTP_CRYPT_OVERLAY_SALT` states its form in `AEROFTP_CRYPT_OVERLAY_PASSWORD_FORM` / `AEROFTP_CRYPT_OVERLAY_SALT_FORM` (`clear` or `obscured`).

Drop-in compatible with the format produced by [`rclone crypt`](https://rclone.org/crypt/), so a file uploaded here can be read back with `rclone` and vice versa. Separate from the `crypt` subcommand above (which is the AeroFTP-native overlay): use `rclone-crypt` when the bucket must remain interoperable with the rclone toolchain, use `crypt` for AeroFTP-only flows.

### compress / extract - Local Archives

```bash
# Create an archive (format inferred from the output extension)
aeroftp-cli compress backup.zip ./docs ./photos

# Force a format and tune the compression level (0-9)
aeroftp-cli compress backup.tar.gz ./src --archive-format tar.gz -l 9

# AES-256 encrypted zip / 7z (also AEROFTP_ARCHIVE_PASSWORD)
aeroftp-cli compress secret.7z ./private -p "secret"

# Extract an archive into the current directory (or a target dir)
aeroftp-cli extract backup.zip ./restored

# Extract an encrypted archive
aeroftp-cli extract secret.7z ./out -p "secret"
```

Local-only archive operations (no connection). Supported formats: `zip`, `7z`, `tar`, `tar.gz` (alias `tgz`), `tar.xz` (alias `txz`), `tar.bz2` (alias `tbz2`, also inferred from `.tbz`), the single-file codecs `gz` (alias `gzip`), `xz` and `bz2` (alias `bzip2`) (compress and extract; `compress` takes one input file for them), and `rar` (extract only). The format is inferred from the file extension unless `--archive-format` is given. Only `zip` and `7z` accept an AES-256 `--password`; the tar family is unencrypted. `--level`/`-l` (0-9, default 5 = 7-Zip "Normal"; 0 = store) applies to zip, 7z, and the tar.gz/tar.xz/tar.bz2 families; for 7z it maps onto the LZMA2 preset. The 7-Zip canonical presets are 1 Fastest, 3 Fast, 5 Normal, 7 Maximum, 9 Ultra. `extract` honors `--subfolder` to unpack into a directory named after the archive.

> [!NOTE]
> **ZIP store-if-larger**: when deflate would not shrink a given file (already-compressed payloads such as JPEG, MP4, or zip), `compress` stores that ZIP entry uncompressed instead of inflating it. This is a per-entry decision inside the ZIP container and does not change the framing of the tar.gz / tar.xz / tar.bz2 formats.

### batch - Execute Script

```bash
aeroftp-cli batch deploy.aeroftp-script
```

Executes a `.aeroftp-script` file containing a sequence of commands. See [Batch Scripting](#batch-scripting) below. The `.aeroftp` extension is reserved for profile-export backups (the GUI Settings -> Backup format) and is rejected here with a rename hint; pipe through stdin with `-` if you genuinely want to script directly from a pipe.

### rcat - Upload stdin Directly

```bash
printf 'hello from stdin\n' | aeroftp-cli rcat --profile "server" /remote/path/message.txt
```

Reads stdin and uploads it directly to a remote file. Useful for pipelines, generated content, and agent workflows where creating a temporary local file would be unnecessary.

### alias - Manage Command Aliases

```bash
# Create or update an alias
aeroftp-cli alias set prod-ls ls --profile Production /var/www/ -l

# Show one alias
aeroftp-cli alias show prod-ls

# List all aliases
aeroftp-cli alias list

# Remove an alias
aeroftp-cli alias remove prod-ls
```

Aliases are stored in the CLI `config.toml` file and expanded before command parsing. Alias expansion is cycle-protected.

### agent - AeroAgent from the CLI

```bash
# One-shot prompt
aeroftp-cli agent --provider ollama --message "list the saved servers"

# Orchestration mode over stdin/stdout
aeroftp-cli agent --orchestrate

# MCP server mode (full alias)
aeroftp-cli agent --mcp
```

The model comes from `--model <id>`, else from the default saved for that provider in AeroFTP desktop (Settings > AI). For `custom`, `ollama` and `neon` only a model saved for the same server counts. With neither, the agent asks the provider for its list: it runs the only model there is, or prints the available ids and exits with code 5. Models that cannot run the agent (images, voice, embeddings, no tool calls) are left out of that list when the provider says so or their name does; the models installed in Ollama are all listed, and a model that turns out not to support tools answers without them. There are no built-in default models, because providers retire them often. `kilo` alone falls back to its own free router, `kilo-auto/free`.

When a model in Ollama does not support tools, the agent warns on stderr, and `--json` and the `agent/chat` result of `--orchestrate` give `"tools_refused": true`: that answer is text only and did nothing on your files or servers. What a tool did earlier in the same run stays done. The exit code stays 0.

`neon` (Neon AI Gateway) reads `NEON_AI_GATEWAY_TOKEN` and `NEON_AI_GATEWAY_BASE_URL`, the two variables the Neon Console and `neon env pull` give you. Without `--provider` the agent picks Neon by itself only when both are set. A key from the environment never goes to an address saved in AeroFTP desktop, because nothing says that the two belong together: with the token alone, `--provider neon` stops with exit code 5 and asks for `NEON_AI_GATEWAY_BASE_URL`. The same holds for `--provider custom` with `CUSTOM_API_KEY`, which has no variable for the address: save the key and its Base URL in AeroFTP desktop (Settings > AI) and unset the variable.

Runs AeroAgent through the shared Rust backend. It supports one-shot prompts, interactive runs, orchestration mode, and MCP server mode for external agent clients.

### mcp - MCP Server (top-level shortcut)

```bash
# Start the MCP server on stdin/stdout (used by the official VS Code extension)
aeroftp-cli mcp
```

`aeroftp-cli mcp` is a top-level alias for `aeroftp-cli agent --mcp` (added in v3.5.4). The official VS Code extension `axpdev-lab.aeroftp-mcp` registers exactly this argv, so the shortcut keeps the extension self-contained without nested subcommands. The server initializes the Universal Vault automatically (or falls back to `AEROFTP_MASTER_PASSWORD` when set) so saved profiles work out-of-the-box, serializes per-profile tool calls, and validates `inputSchema.required` before dispatch.

### aerorsync - Delta Sync Engine

`aerorsync` is the configuration + diagnostics surface for the AeroFTP native delta sync engine (rsync wire protocol 31 implemented in Rust via `russh` and `xxhash`). It mirrors the GUI **Settings → Native Rsync** toggle so headless deployments and AI agents have the same controls available.

#### `aerorsync mode`: get / set the engine mode

```bash
# Print the current mode (auto / classic / native)
aeroftp-cli aerorsync mode get

# Persist a new mode (writes the same TOML the GUI uses)
aeroftp-cli aerorsync mode set native
aeroftp-cli aerorsync mode set classic
aeroftp-cli aerorsync mode set auto       # default

# JSON output for scripts
aeroftp-cli --json aerorsync mode get
# {"mode":"auto"}
```

**Modes**:

| Mode | Behaviour |
|---|---|
| `auto` | Try the native russh transport first; transparently fall back to the classic `rsync` binary path when not delta-eligible. Default. |
| `classic` | Always use the classic `rsync -e ssh` subprocess path (Unix only). Use when troubleshooting native protocol regressions. |
| `native` | Always use the native russh path; refuse the classic fallback. Use to enforce the cross-OS path on Windows or to validate native-only regressions in CI. |

The mode is process-global (persisted in `native_rsync.toml` under the AeroFTP data directory, `~/.config/aeroftp/native_rsync.toml` for a Linux release install) so a `set` here is immediately picked up by the GUI on its next launch and by every subsequent CLI invocation.

#### `aerorsync probe`: live test of the russh password transport

Z.4.5 R1 dispatch step (2026-05-14): smoke-test that an SSH endpoint accepts the AeroFTP russh password authentication and runs the requested remote command. Useful to validate an `rsync.<provider>.com:2222` endpoint **before** committing to a full profile. Without `--profile-rsync` it does not consult the vault and credentials are passed explicitly. With `--profile-rsync` it reads host, port, user and saved password from a saved profile in the vault (explicit host, user or non-default port arguments override the profile).

```bash
# Probe the password fixture (tests/fixtures/sftp-rsync/docker-compose.password.yml)
docker compose -f src-tauri/tests/fixtures/sftp-rsync/docker-compose.password.yml up -d
AEROFTP_PROBE_PW="testpass" aeroftp-cli aerorsync probe \
    127.0.0.1 testuser \
    --port 2223 \
    --password-env AEROFTP_PROBE_PW \
    --accept-any-host-key

# Probe a real rsync-as-a-service endpoint (FileLu, Hetzner Storage Box, etc.)
read -s -p "Password: " FILELU_RSYNC_PW && export FILELU_RSYNC_PW
aeroftp-cli aerorsync probe \
    rsync.filelu.com your-filelu-username \
    --port 2222 \
    --password-env FILELU_RSYNC_PW \
    --accept-any-host-key

# Custom remote command + JSON output
aeroftp-cli --json aerorsync probe 127.0.0.1 testuser \
    --port 2223 \
    --password-env AEROFTP_PROBE_PW \
    --accept-any-host-key \
    --remote-command "whoami"
# {"exit_code":0,"host":"127.0.0.1","port":2223,"remote_command":"whoami","stderr":"","stdout":"testuser\n","user":"testuser"}
```

**Password sources** (resolution order, first match wins):

1. `--password-env <VAR>` reads from the named environment variable
2. `--password-stdin` reads one line from stdin (`echo "pass" | aeroftp-cli aerorsync probe ... --password-stdin`); passing both flags exits 5
3. With `--profile-rsync`, the saved password from the profile's vault entry (when present and non-empty)
4. Interactive `rpassword` prompt

The password is **never** echoed, **never** logged, **never** included in error messages. The remote banner IS printed on success: it is public information from the server.

**`--accept-any-host-key`**: the probe is intentionally lighter than the production provider and does NOT pin host keys to a TOFU file. The flag is required to acknowledge that the operator is opting into a one-shot smoke; production providers always pin the SHA-256 fingerprint after the first connection.

**Exit codes**:

| Code | Meaning |
|---|---|
| 0 | Connect + remote exec succeeded with exit 0 |
| 4 | Endpoint reachable + auth OK, but the remote command exited non-zero (e.g. `rsync` not installed on the server) |
| 5 | Configuration error (missing password env var, empty password, invalid mode, conflicting flags) |
| 6 | SSH transport failure: connection refused, timeout, or password rejected by server |
| 7 | `aerorsync` cargo feature is not compiled in this binary, or remote exec transport failed after connecting |

**Build requirement**: the probe requires the binary to be compiled with `--features aerorsync`. The release `.deb`/`.rpm`/`.AppImage` bundles ship with the feature on by default; a custom build that omits it surfaces exit 7 with a clear message.

### speed - Bandwidth Benchmark

```bash
# Default test (10 MB synthetic file)
aeroftp-cli speed --profile "server"

# Custom size (alias --size / -s)
aeroftp-cli speed --profile "server" --size 100M

# JSON output
aeroftp-cli speed --profile "server" --size 50M --json
```

Uploads a synthetic file, downloads it back, and reports upload/download MB/s, latency, and round-trip time. Useful for diagnosing slow connections or comparing providers.

### speed-compare - Multi-Server Benchmark

```bash
# Rank two or more servers side-by-side
aeroftp-cli speed-compare sftp://user@host1 sftp://user@host2 sftp://user@host3

# Custom test size and parallelism
aeroftp-cli speed-compare --size 100M --parallel 4 sftp://user@host1 sftp://user@host2

# Persist reports to disk (JSON v1 + CSV + Markdown)
aeroftp-cli speed-compare sftp://user@host1 sftp://user@host2 \
    --json-out report.json --csv-out report.csv --md-out report.md
```

Benchmarks two or more servers in parallel and emits a ranked comparison table with download/upload throughput, TTFB, and SHA-256 integrity status. Up to 4 parallel runs (`--parallel`, default 2). Schema `aeroftp.speedtest.v1` stable across single (`speed`) and multi-server (`speed-compare`) reports. Passwords are redacted from every output path; CSV cells are spreadsheet-formula-safe; Markdown cells escape pipes/newlines/backslashes.

### benchmark - Community Benchmark Suite

```bash
# Default level (quick, ~30s)
aeroftp-cli benchmark --profile "server"

# Heavier levels stress more operations (valid levels: quick, standard, deep, custom)
aeroftp-cli benchmark --profile "server" standard
aeroftp-cli benchmark --profile "server" deep

# JSON for scripts / community submission
aeroftp-cli benchmark --profile "server" --json
```

Runs a deterministic benchmark across upload, download, list, and stat operations and emits a sanitized, opt-in report shaped after the public schema `aeroftp.benchmark.v1`. **The output is intentionally credential-free**: hostnames, paths, bucket names, and credentials are NOT recorded; only protocol family, region (when known), file sizes, and timings. Use this command to compare providers honestly, to file regression reports against AeroFTP, or to contribute results to the community benchmark.

#### Many small files (`--file-count`)

The single-file size sweep measures raw throughput on one large transfer. A *many small files* workload measures something different and complementary: per-file overhead (connection handshake, request signing, metadata round-trips), which is where S3 typically pulls ahead of WebDAV and FTP. This is a **separate axis** and is never averaged into the single-file numbers.

```bash
# 1000 files of 64 KB each (replaces the default size sweep unless --sizes is given)
aeroftp-cli benchmark --profile "server" --file-count 1000

# Tune the per-file size (e.g. 4 KB to stress metadata cost)
aeroftp-cli benchmark --profile "server" --file-count 5000 --file-size 4K --json
```

When `--file-count N` is set (`--file-size` defaults to `64K`), the run executes five dedicated small-files operations (**`upload-all`**, **`list-dir`** (one listing of the N-file directory), **`stat-all`**, **`download-all`** and **`delete-all`**) instead of the single-file size sweep; pass explicit `--sizes` to run both axes together. Each reports **`files_per_second`** and a per-file latency distribution (`latency_ms` is the p50 median per-file time, not the mean) alongside raw `throughput_mbps` for the transfer ops. The aggregate payload (`file-count` x `file-size`) is capped at 5 GiB and `--file-count` at 100000.

#### Selecting what to benchmark

```bash
# Every saved profile (--all is the same flag)
aeroftp-cli benchmark standard --all-profiles

# Every saved profile, over every transport mode its provider offers
aeroftp-cli benchmark standard --all-profiles --all-protocols

# One account over each of its modes
aeroftp-cli benchmark --profile "Koofr" --all-protocols
```

`--all-profiles` selects; `--all-protocols` expands a selection. Profiles that fail to connect, and modes whose credentials or endpoint cannot be resolved, are reported as skipped rather than measured as zero. Both combine with `--compare`, `--group` and the `-i` / `--tui` pickers.

The comparison tables and the profile pickers show a **Server** column (who and where: `Koofr`, `TAB.DIGITAL`, `MEGA`, or `Custom` for a plain transport aimed at a host of your own) next to a **Protocol** column (how: `WebDAV`, `SFTP`, `S3`, `OAuth 2.0`, `REST API`). A preconfigured Koofr profile connected over WebDAV reads `Koofr / WebDAV`; a custom WebDAV server reads `Custom / WebDAV`.

On Proton Drive in CLI mode, whose root lists the account's sections where nothing can be written, the scratch folder of a run without `--test-root-prefix`, a relative or empty prefix, and the file `speed` generates all go under My Files, where the session starts; an absolute prefix such as `/my-files/bench` is taken as given.

#### v4.1.0 improvements (#368)

- The scratch base directory is removed after a run (guarded), honouring `--test-root-prefix`.
- The scratch tree is built with parent directories in one step (mkdir-parents), which fixes pCloud WebDAV refusing a nested collection whose parent did not yet exist.
- The per-profile header and the comparison tables gained a protocol / transport column.
- A public-IP fairness snapshot flags a run as not-comparable if the public IP changed mid-sweep.
- Multi-profile runs show `[k/N]` per profile, plus the per-operation run `k/N`.
- A Yandex region hint is added on endpoint errors.
- The connection-type field is clarified as downstream Mbps.

### import - Import Server Profiles

`import` scans configurations from external tools. Most sources only list what can be imported and leave the vault write to the GUI (Settings > Export/Import); `import rclone` previews by default and writes profiles and secrets to the vault only with `--apply`, and `import template` also writes with `--apply`. There are also `import aeroftp` (an alias of `profile-import`) and `import rclone-filter` (converts a filter file to `.aeroignore` on stdout). The 15 external profile tools are `rclone`, `winscp`, `filezilla`, `aws`, `ssh`, `mc`, `cyberduck`, `s3cmd`, `lftp`, `putty`, `mobaxterm`, `dreamweaver`, `kopia`, `duplicacy`, `restic`. The three original sources (rclone, winscp, filezilla) have dedicated examples below; the other twelve share the same `aeroftp import <tool> [path]` interface (see [import (other tools)](#import-other-tools)). Use `--json` on any subcommand for scripting.

#### import rclone

```bash
# Auto-detect rclone.conf and list importable remotes
aeroftp-cli import rclone

# Specify config path explicitly
aeroftp-cli import rclone /path/to/rclone.conf

# JSON output for scripting
aeroftp-cli import rclone --json
```

Supports these rclone backend types: FTP (and FTPS), SFTP, S3, WebDAV, Google Drive, Dropbox, OneDrive, MEGA, Internxt, Filen, Box, pCloud, Azure Blob, Swift, Yandex Disk, Zoho WorkDrive, Koofr, Jottacloud, Backblaze B2, OpenDrive, Drime, kDrive, Cloudinary, ImageKit, Proton Drive and Dosya, plus `crypt` remotes (as an encrypted overlay) and `alias` remotes (as the remote they point at, opened in their folder). An alias that opens a crypt remote is skipped, since the crypt remote imports on its own, and so is one that opens a folder inside a Drive remote rooted at a `root_folder_id`, each with the reason. Fields rclone obscures (passwords, the Filen API key, crypt passwords) are revealed the way rclone reveals them: one that does not reveal is left out, the profile still imports, and the command lists it under warnings. Proton Drive is the exception: the import never reads the account password or the mailbox password. A build on the native client imports the session rclone has cached, when the remote holds a complete one, and the profile connects with it for as long as Proton accepts it. Otherwise, or once Proton no longer accepts it, you sign in, in the AeroFTP app or with `aeroftp-cli proton sign-in <profile>`, and on a build that reaches Proton Drive through the official CLI with `proton-drive auth login`. The command lists which applies under warnings. A crypt remote whose password or salt does not reveal is skipped instead, since the overlay would open with a wrong key. Keys rclone writes as they are (S3, Azure, Swift, B2, Drime, Cloudinary, ImageKit) are imported as they are, with one exception: AeroFTP's own export obscured the S3 and Azure keys before 3.7.6 and the Swift key before 4.0.5. A file it wrote then is recognised by its `# Generated by AeroFTP` and `# Exported:` header, which rclone keeps when it rewrites the file, and a key in it that reveals to a key's shape is revealed and listed under warnings; one that does not, such as a key fixed later in plain text, is kept as written. From 4.2.1 the header also names the AeroFTP version, which settles the question without guessing. A kDrive remote imports only when its token JSON contains the static Bearer token, with an explicit `root_folder_id = 1` (the whole drive) and the default API endpoint. An OAuth PKCE browser session, any other root and any other endpoint are skipped with the reason. rclone's kdrive backend writes some names another way before it asks kDrive for them, so an alias or a crypt remote that opens a kDrive folder with such a name (a space at one end, `.`, `..`, a backslash, a name not in Unicode NFC, or a control character) is skipped with the reason, and so is one over a kdrive remote that sets its own `encoding`: rclone would open another folder than AeroFTP. A FileLu remote is skipped, since it holds the FileLu Rclone key and not the Developer API key AeroFTP signs in with, and so are a Drime remote pinned to a workspace or to a root folder id, a Cloudinary remote on a regional `upload_prefix` and a OneDrive remote on a SharePoint document library (AeroFTP's OneDrive opens the signed-in user's own drive), each with the reason. See the full [rclone Integration Guide](https://docs.aeroftp.app/features/rclone) for the complete backend mapping table. For existing `rclone crypt` remotes (full read/write interop with transparent encrypted overlay session), see [rclone crypt interoperability](https://docs.aeroftp.app/features/rclone-crypt).

#### import winscp

```bash
# Auto-detect WinSCP.ini on Windows
aeroftp-cli import winscp

# Specify path explicitly
aeroftp-cli import winscp /path/to/WinSCP.ini

# JSON output
aeroftp-cli import winscp --json
```

Scans saved WinSCP sessions and prints what can be imported, including SCP. It does not write them into the vault. Finish the import in the GUI under Settings, Export/Import, Import from WinSCP. The scan covers SFTP, SCP, FTP, FTPS (implicit and explicit TLS), WebDAV (HTTP/HTTPS), and S3. Passwords are decoded from WinSCP's XOR obfuscation. See the [WinSCP Bridge guide](https://docs.aeroftp.app/features/winscp).

#### import filezilla

```bash
# Auto-detect sitemanager.xml
aeroftp-cli import filezilla

# Specify path explicitly
aeroftp-cli import filezilla /path/to/sitemanager.xml

# JSON output
aeroftp-cli import filezilla --json
```

Scans sites from FileZilla's `sitemanager.xml` and lists what can be imported (FTP, SFTP, FTPS implicit and explicit, and S3). It does not write them into the vault and never prints passwords. Finish the import in the GUI under Settings, Export/Import, Import from FileZilla. See the [FileZilla Bridge guide](https://docs.aeroftp.app/features/filezilla).

#### import (other tools)

The remaining twelve sources use the same `aeroftp import <tool> [path]` interface and `--json` envelope. When no path is given, AeroFTP auto-detects each tool's conventional config location.

```bash
aeroftp-cli import kopia                       # auto-detect repository.config
aeroftp-cli import s3cmd ~/.s3cfg --json       # explicit path + JSON
```

| Tool | Config / file | Protocols | Credentials |
|---|---|---|---|
| `aws` | `credentials` / `config` (INI) | S3 | Full |
| `mc` | `config.json` (JSON) | S3 | Full |
| `s3cmd` | `.s3cfg` (INI) | S3, SFTP, WebDAV | Full |
| `ssh` | `ssh config` | SFTP | Metadata only (key / agent) |
| `putty` | registry `.reg` export | SFTP | Metadata only |
| `mobaxterm` | `MobaXterm.ini` | FTP, FTPS, SFTP, WebDAV, S3 | Limited (host-bound) |
| `lftp` | `rc` / bookmarks | FTP, FTPS, SFTP, WebDAV | Limited |
| `cyberduck` | `.duck` bookmark (plist/XML) | FTP, FTPS, SFTP, WebDAV, S3 | Metadata only (keychain) |
| `dreamweaver` | `.ste` site export (XML) | FTP, FTPS, SFTP, WebDAV, S3 | Full |
| `kopia` | `repository.config` (JSON) | S3, SFTP, WebDAV | Full |
| `restic` | env script (`RESTIC_REPOSITORY` + AWS env) | S3, SFTP, WebDAV | Full |
| `duplicacy` | `preferences` (JSON) | S3, SFTP, WebDAV | Limited |

> [!NOTE]
> **Credentials:** *Full* = the secret is recovered from the config during the scan (never printed by the CLI and stored in the vault only by finishing the import in the GUI); *Limited* = only part of the secret material is recoverable (host-bound or optional); *Metadata only* = connection metadata is listed but the secret stays in the OS keychain / SSH agent / an interactive prompt.

#### import rclone-filter

```bash
# Convert an rclone filter file to .aeroignore on stdout
aeroftp-cli import rclone-filter ~/.config/rclone/filter.txt

# Write directly to a file (refuses to overwrite without --force)
aeroftp-cli import rclone-filter filter.txt -o /project/.aeroignore

# Read filter rules from stdin (e.g. piping from another tool)
cat filter.txt | aeroftp-cli import rclone-filter -

# JSON envelope (status, input path, generated text, warnings)
aeroftp-cli import rclone-filter filter.txt --json
```

Converts an rclone `--filter-from` file (`+ pattern` / `- pattern` / `# comments` / `! ` reset) into an `.aeroignore` (gitignore syntax). Because rclone uses **first-match-wins** and gitignore uses **last-match-wins**, the generated rules are emitted in **reversed order** to preserve precedence: the highest-priority rclone rule ends up last in the output. Includes (`+ pattern`) become re-include rules (`!pattern`), excludes pass through unchanged.

Two non-fatal warnings are surfaced (text on stderr, JSON in the `warnings` array):

- `! ` reset directive: gitignore has no direct equivalent. The rules above the reset are kept (rclone discards them at runtime) so you can review and prune manually.
- `{a,b}` brace alternation: gitignore does not support brace expansion natively. The pattern is passed through unchanged; expand manually if the rule must apply.

Exit codes: `0` ok, `2` input file not found, `9` output file exists without `--force`, `11` I/O error reading stdin or writing output.

### export - Export Server Profiles

The reverse direction of `import`: takes the AeroFTP vault and emits a configuration file in the dialect of an external tool, so you can hand off a connection bundle to operators or migrate away. All 15 bridge tools are valid export targets (`rclone`, `winscp`, `filezilla`, `aws`, `ssh`, `mc`, `cyberduck`, `s3cmd`, `lftp`, `putty`, `mobaxterm`, `dreamweaver`, `kopia`, `duplicacy`, `restic`):

```bash
# rclone.conf format (the providers listed below)
aeroftp-cli export rclone --output ./rclone.conf

# WinSCP.ini format (FTP/FTPS/SFTP)
aeroftp-cli export winscp --output ./WinSCP.ini

# FileZilla sitemanager.xml format
aeroftp-cli export filezilla --output ./sitemanager.xml

# Any other bridge target, e.g. restic env script or s3cmd config
aeroftp-cli export restic --output ./restic-env.sh
aeroftp-cli export s3cmd  --output ./.s3cfg

# Only some profiles: index, name (any case), id, or a unique substring
aeroftp-cli export rclone --profiles "NAS,srv_1792220220358_7cks9su5d,3" --output ./rclone.conf
```

`--profiles` takes a comma-separated list, and each selector picks a profile the way `--profile` does (see Profile Matching above). Without it every exportable profile is exported. A selector that picks nothing is listed with the skipped profiles, with the reason (`no profile matches 'NAS2'`, `no profile at index 9 (range 1..=8)`), and the rest is exported. One rule is stricter than `--profile`: a name that two profiles share, possible in a vault saved before names were unique, picks neither and the reason lists both ids, because the export would otherwise write the credentials of whichever comes first; select one by id. The command exits 4 when nothing was exported, whatever the reason.

Use rclone 1.76.0 or newer with the exported file. Earlier releases can disclose OpenStack Swift credentials on redirects and have authentication-proxy flaws when an exported remote is exposed through `rclone serve`; the file header links to the upstream security advisories.

OAuth profiles **are** exported to rclone for every provider that has a matching rclone backend: Google Drive, Dropbox, OneDrive, Box, pCloud Drive, Yandex Disk, Zoho WorkDrive and Jottacloud. Each remote is written with the profile's `token` and the `client_id` and `client_secret` configured in AeroFTP for that provider, so it is usable and refreshable without re-authorising. This requires all three to be in the vault, which is the case for a profile you authorised in AeroFTP with your own OAuth app, and rclone can refresh the token only while that app is still the one configured: after switching to another app, authorise the profile again before exporting. When any of the three is missing, the remote is still written and a comment tells you to run `rclone config reconnect "<remote>:"` before use, rather than emitting a silently broken half-remote. Zoho WorkDrive also carries `region` (mapped to rclone's TLD slug, so AeroFTP `us` becomes rclone `com`) and `root_folder_id` when the profile is pinned to a workspace or team folder.

A profile with an rclone-crypt overlay exports as two remotes: the base server, then a sibling `type = crypt` remote whose `remote = <base>:<path>` is the Overlays Path (always at or below the server's remote path). The crypt password and salt are read the way the profile records them (typed, or pasted from rclone.conf) and rclone-obscured once. When a stored password or salt was saved before AeroFTP recorded that and could be read two ways, the crypt remote is not written: the base server still is, the file carries a comment with the reason, and the command lists the profile among the skipped ones with the same reason; record the form with `crypt set-form` (see above) and export again. Native AeroCrypt overlays are not rclone `crypt` remotes and are not emitted this way.

Keep in mind that AeroFTP and rclone use different redirect URIs. Register both under the same app in the provider's developer console so the one `client_id` / `client_secret` pair works in both tools.

Every exported profile carries its own secret and gets its own entry. Two profiles that would be written under one entry name (two of one name in a list saved before names were unique, or two names the target tool's rules turn into one, as `my lab` and `my_lab` are one lftp bookmark) are written as `<name>` and `<name>-2`, the way the rclone, Cyberduck and Duplicacy exports already named them. For WinSCP, PuTTY, MobaXterm and Cyberduck, `Lab` and `lab` count as one name, as Windows and macOS keep them. A profile called `Default Settings` goes out to WinSCP and PuTTY as `Default Settings-2`: that name is the session both load as their defaults.

The AWS, s3cmd, ssh, WinSCP and lftp exports write one value per line. A profile is skipped when a value written to the file holds a line break or another control character (a tab is kept), and the reason names the field, never the value. The profile name is checked in the AWS, ssh and lftp exports, which write it as it is; s3cmd does not write it, and WinSCP writes it percent-encoded, as WinSCP itself does, so a line break in it stays on its line. Written as is, the rest of the line would become entries of its own, such as an AWS `credential_process` or an ssh `ProxyCommand`, programs the tool runs later. It is skipped rather than cleaned, because a value with the break removed would point at another host, user or key. A break at either end of a value counts too. ssh writes every value so that OpenSSH reads it back as the profile holds it, except for whitespace at either end of the host, the user name and the jump host, which is dropped (a key file path keeps it, quoted, as part of the file's name). It skips a host, user name or jump host that holds whitespace (a tab included) between other characters, a quote, an apostrophe or a backslash ssh reads as an escape, or that starts with `#` or `=`; a jump host holding `#` as well; a user name or key file path holding `${`, which ssh would expand as an environment variable; a user name holding `%`, which OpenSSH reads as a token from version 10.0 and as itself before; a jump host holding `%` in a hop before the last, which each ssh down the chain reads as a token again; a port outside 1 to 65535, for which ssh would refuse the whole file; and a profile whose name is empty. It writes a `%` in a value as `%%`, since ssh expands `%` tokens, except the `%XX` escapes of an `ssh://` jump host, which ssh decodes and which are written as the profile holds them, and a key file path with spaces, an apostrophe, or a leading `#` or `=` in double quotes, read back without them. The `Host` alias turns the characters ssh would read as something else (whitespace, quotes, `*`, `?`, `!`, `@`, shell characters) into `-`, so `prod*` becomes `prod-` and no longer matches another host. lftp skips a host with a space.

An export that writes no profile, because every one was skipped, leaves the file already at the destination as it was, and exits 4.

The ssh import reads each host as `ssh -G` would: from every block that applies to it, in file order, the first value of each key wins. That takes in the lines before the first `Host`, `Host` patterns with `*`, `?` and `!`, a second `Host` block of the same host (imported once, from the first), and `Match` blocks whose conditions the file decides (`all`, `host`, `originalhost`, `user`, `localuser`, `canonical`, `final`), including the second reading of the file that `Match final` or `CanonicalizeHostname` asks for, which keeps the host name of the first. A host is listed as skipped, with the reason, when a `Match` on a condition known only when ssh runs (`exec`, `localnetwork`, `tagged` ...) may set one of its values or turn on `CanonicalizeHostname` (the reason asks for the value in a `Host` block above that line, since the first value read wins), when `CanonicalizeHostname` (`yes`, `true` or `always`) with `CanonicalDomains` or `CanonicalizePermittedCNAMEs`, or a host name ending in `.`, lets DNS rename it (`CanonicalDomains none` does not), or when it is reached through a `ProxyCommand`, which AeroFTP does not run, or a jump host (`ProxyJump`), which AeroFTP does not open (`ProxyCommand none` and `ProxyJump none`, the word alone in any case, turn either off; a quoted `"none"` is a command, and `ProxyJump none # comment` a jump through a host called `none`, as ssh reads them). `Include` lines of the account's own ssh config (`~/.ssh/config`, or a link to it) and of the files it includes are read where they stand, as OpenSSH 10 reads them on Linux and macOS; in any other file imported, the import opens no path an `Include` names and lists the hosts the line applies to as skipped, with the reason. They are read this way: each word is a pattern (`*`, `?`, `[...]` with the POSIX classes such as `[[:digit:]]`, `\` escaping the character after it), a relative one under `~/.ssh/`, with `~` (the home folder from `HOME`, or the local account's when `HOME` is empty), `%%` and the variables listed below expanded; a path longer than 4095 bytes reads nothing, as for ssh; the files it matches are read in order, with the state of the block the `Include` is in, so a host defined in an included file is imported (an `Include` of OrbStack's or Colima's file at the top of `~/.ssh/config` included), and a jump host set in one reaches its host. A pattern that matches nothing, a folder and a variable that is not set read nothing, and a pattern ending in `/` matches folders only. ssh refuses the whole file, and the import lists every host as skipped, for an included file holding a line ssh refuses (even in a block that does not apply), a file or folder another account owns or can write or that cannot be opened (a file its group can write is read on Debian and Ubuntu when the group is the owner's alone, as their ssh reads it), something that is not a regular file, one included more than 16 deep, an `Include` with no file or an empty one, a `${` never closed and a `%` token `Include` does not take (any but `%C`, `%d`, `%h`, `%i`, `%j`, `%k`, `%L`, `%l`, `%n`, `%p`, `%r`, `%u` and `%%`). Only the lines listed below are checked in an included file, as in the file itself: a keyword ssh does not know is not. An `Include` named through another variable or with a `%` token, which ssh expands for each host, is not read, and a host it applies to, or may apply to, is listed as skipped; so is a host whose values a second reading of the file would change, since such an `Include` may hold a `Match final`, which ssh acts on even in a block that does not apply. The import does not check the lines of an `Include` it does not read, for which ssh may still refuse the whole file, so a host imported from a file with such an `Include` says nothing about the files it names. An included file that is not UTF-8 text is not read, as the file itself is not, and no host of the file is imported. On Windows, where OpenSSH reads `Include` with its own rules for paths and file permissions, the import does not read it, and a host it applies to is listed as skipped with that reason. The files and bytes it reads, each look-up in the file system and each account a `~name` names count toward the 200,000,000 steps below. The import expands the `%` tokens (`%h`, `%n`, `%p`, `%r`, `%d`, `%u`, `%%`) and the `${HOME}`, `${USER}`, `${USERNAME}`, `${USERPROFILE}` and `${LOGNAME}` variables the way ssh does for that host, so the profile holds the value ssh uses: `%u`, `%d`, a leading `~/` and `%r` in a host with no `User` come from the local account, not from the environment, a host with no `User` takes the local account's name, as ssh logs in with it, and the host name has its ASCII letters lowercased, as ssh does, while a numeric address is written in its canonical form (`127.1` is `127.0.0.1`) and any other name with a `:` or a `%` is kept as written, as ssh keeps it (`AB:CD`, `fe80::1%LabLink` on an interface the system does not know). A host is imported under the first name of its `Host` line that the line applies to (`Host !old old backup` is `backup`). The profile keeps one key: the first `IdentityFile` that applies to the host and is not `none`; ssh also tries the later ones, which the profile does not hold, so a host that signs in only with a later key needs that key chosen in the profile. A host with more than 100 `IdentityFile` lines is listed as skipped, as ssh refuses it. Patterns match byte by byte, so `?` stands for one byte of a UTF-8 name, and a `Match` pattern list with an entry of 1,023 bytes or more matches nothing, as ssh reads it. A host that uses another token (such as `%C`) or another variable is listed as skipped with the reason; the value of a variable outside that list is never read. OpenSSH expands tokens in `User` only from version 10.0, and the import reads them as 10.0 does. A file with a line ssh refuses (a quote left open, a second value or no value for `HostName`, `Port`, `User`, `IdentityFile` or `CanonicalizeHostname`, no value for `Host`, `ProxyJump` or `ProxyCommand`, a port outside 1 to 65535 or a service name the system does not know, a jump host ssh cannot read, a `CanonicalizeHostname`, `CanonicalDomains` or `CanonicalizePermittedCNAMEs` value ssh does not take, or a `Match` line ssh does not accept: no condition, an unknown one, a condition with no value, an empty value except for `tagged` and `command`, a value given to `all`, `canonical` or `final`, a condition after `all`, or `all` after two conditions) makes ssh read none of its hosts, wherever the line is, so every host in it is listed as skipped with that line's number and reason, which never repeats the value. A port written as a service name (`Port ssh`) is looked up as ssh does, in the system's services database. A file with more than 10,000 `Host` and `Match` blocks, whose number of hosts times its `Match` and wildcard `Host` blocks passes 2,000,000, or whose matching of hosts against blocks passes 200,000,000 steps, is not imported, since a block past the limit may change an earlier host: the hosts read up to the limit are listed as skipped with that reason, and a file with no host left to list fails the import with it. The reason asks for a copy of the file that keeps the hosts needed and every block that applies to them, in their order.

Password-based cloud accounts export with the secret AeroFTP already holds: MEGA and Internxt as email + password, Filen as email + password + CLI API key, Koofr and OpenDrive as user + password, Azure, Swift and Backblaze B2 as account + key. API-key providers export their keys as they are, since rclone does not obscure them: Drime as its API token, Cloudinary as cloud name + API key + API secret, ImageKit as URL endpoint + public key + private key. AeroFTP signs ImageKit requests with the private key alone, so a profile created in the app has no public key and is skipped with that reason; one imported from rclone keeps the public key and exports. kDrive (rclone 1.76.0 or newer) exports with an explicit `root_folder_id = 1` (the whole drive) and a token JSON that contains the static Bearer token, with no refresh token and no real expiry written. The exported `rclone.conf` holds that token in plaintext, so protect the file. A kDrive start folder whose name rclone's kdrive encoding writes another way (the same names the import skips) is not written as an alias: the remote opens at the drive root and the command lists the profile under warnings, and a crypt overlay over such a folder is not written, with the reason. FileLu is skipped as well: rclone's `filelu` backend signs in with the FileLu Rclone key (`RC_...`, shown in My Account once Rclone is switched on), a different key from the Developer API key AeroFTP holds; add that remote with `rclone config`. A native Proton Drive profile exports its cached session (UID, access token, refresh token and key password) when recoverable from the unlocked vault; sign in before exporting an unsigned native profile. A profile using the official Proton Drive CLI is skipped because the CLI owns its session. Existing profiles without an explicit mode keep CLI behavior. Any other profile (for example 4shared, GitHub or GitLab) is skipped: the command lists it with the reason, and nothing is written for it in the file. An Internxt remote needs one `rclone config reconnect "<remote>:"` before use: rclone signs in with the exported email and password and stores the encryption mnemonic it needs, which AeroFTP does not keep on disk (the file says so above the remote; when no password was exported it names `rclone config update "<remote>" --all` instead, which asks for it). Internxt lets rclone sign in only on plans that include rclone access: on other plans, the free one included, the sign-in stops with `402 rclone access not allowed for this user tier`, whichever way the remote was made. rclone obscures passwords in rclone.conf but does not encrypt them, and after that sign-in the file also holds the Internxt mnemonic, the key to the account's files: protect the file with `rclone config encryption set`. Passwords for non-OAuth profiles are re-encoded in the target tool's native obfuscation (rclone reversible obscure, WinSCP password mask, FileZilla base64). Use `--json` on any subcommand for a machine-readable summary of what was exported and what was skipped.

### profile-export / profile-import - Native `.aeroftp` Profile Backup

`profile-export` and `profile-import` read and write AeroFTP's own password-encrypted `.aeroftp` profile backup. The file is byte-compatible with the GUI **My Servers > Export / Import**: a file exported from the CLI imports in the GUI, and a GUI export imports here. Both operate on the active user's vault.

```bash
# Export every profile of the active user (configuration only, no secrets)
aeroftp-cli profile-export --output ./my-servers.aeroftp

# Include saved secrets (opt-in): per-profile passwords, OAuth / Jottacloud
# tokens, crypt-overlay passwords, and the per-protocol credential snapshots
aeroftp-cli profile-export --output ./my-servers.aeroftp --include-credentials

# Export only some profiles. Each token is resolved the same way --profile is
# (see Profile Matching above): index, exact name, id, or a unique substring.
# --name and --names are aliases of --ids, because the flag name used to send
# people looking for internal ids they never needed.
aeroftp-cli profile-export --output ./subset.aeroftp --ids "Backup,3"
aeroftp-cli profile-export --output ./subset.aeroftp --name "axpbuntu-remote (admin)"

# Re-import: a profile you already have (same id) is skipped by default
aeroftp-cli profile-import --input ./my-servers.aeroftp

# Refresh existing profiles and their secrets from the backup, in place
aeroftp-cli profile-import --input ./my-servers.aeroftp --on-existing overwrite

# Preview what a duplicate import would do, touching nothing
aeroftp-cli profile-import --input ./my-servers.aeroftp --on-existing duplicate --dry-run
```

`--on-existing` decides what happens to a profile of the file that the active user already has, recognised by its profile id (the GUI import offers the same three choices):

| Mode | Existing profile | Its secrets |
|------|------------------|-------------|
| `skip` (default) | kept as it is | kept as they are |
| `overwrite` | replaced in place under the same id, so it stays in favorites and groups | every secret the file carries replaces the stored one; a secret the file does not carry is kept; a file that points the profile at another server is refused |
| `duplicate` | kept; the file's copy is added under a new id with the first free " (1)", " (2)" name | the copy gets the file's secrets, the original keeps its own |

A profile that only shares host, port and username with an existing one is never a conflict: it is added in every mode and reported as resembling an existing profile. Secrets are restored only for the profiles that are added, overwritten or duplicated, never for a skipped one, and `--dry-run` restores none. An overwrite follows the file for the settings a backup always carries, including an empty one and the whole of its options. Three things stay as stored, because the file cannot speak to them: a setting the format omits when empty (the Crypt overlay, the share-link base, the icons, the per-protocol credential opt-in), so a backup never turns an overlay off; a secret kept in the options that the file does not carry; and a setting outside the format. Secrets shared by every profile of a provider (a custom OAuth app's client id, secret and region, the legacy Jottacloud chain) are written only when none is stored or they already belong to that same app or profile, so an import never swaps the ones another profile uses; when a profile came with another OAuth app, the import says so, and that profile may need a new sign-in. If the file would point a profile at another server (a different host, port, username, protocol or provider, or a different endpoint, region or account option) or over a weaker connection (TLS mode, WebDAV scheme, certificate verification), an overwrite refuses that profile and says so: it keeps its configuration and secrets, so a password is never sent to the new server; use `duplicate` to add the file's copy, or delete the profile first. A different bucket or container stays an overwrite. Secrets are written for the account the import read; `--user` must name the active account, except with `--dry-run`, because restored secrets also reach the shared vault.

The import is one operation, whether it starts from the CLI or the GUI: the profile list and each profile's own secrets end up from the same file, or neither changes. A failure before the list is saved (a secret or the list that cannot be written) saves no profile and puts the secrets it wrote back, so stored credentials stay as they were, except any key the error names, without its value, as keeping the file's one; run the same import again with the same `--on-existing`. Two imports at once run one after the other. If the list changes while an import runs, the import plans again once, and if it changes again it stops without changes and asks you to import again. A secret shared across profiles (a custom OAuth app, the legacy Jottacloud chain) or a native Proton session is written after the list: if that write fails, the import stands with the file's other credentials in place, and the warning names the profile to sign in again; no new import is needed.

A Jottacloud refresh chain changes on every connection, so only one holder of it stays signed in. When an imported, overwritten or duplicated Jottacloud profile brings its chain, the import warns: the first copy that connects signs the other out (the device the file came from, or the profile it was duplicated from), which then needs a new Personal Login Token.

Secrets are **opt-in**: without `--include-credentials` the file carries only the profile configuration and never any secret. The password resolution order (first match wins) is the `AEROFTP_PROFILE_PASSWORD` environment variable, then `--password-stdin`, then `--password <pw>` (visible in `ps`), then an interactive prompt. Use `--json` for a machine-readable summary.

### keystore - Encrypted Full-State Backup

The keystore is AeroFTP's portable backup format: a single encrypted `.aeroftp-keystore` file that bundles the entire installation state (vault entries, SQLite databases, plugins, sync snapshots, UI preferences) under a single password. The same envelope is produced and consumed by the GUI **Settings → Backup** flow, so a CLI export can be imported through the GUI and vice versa.

```bash
# Export full state to an encrypted backup
AEROFTP_KEYSTORE_PASSWORD=MyBackupPassword \
    aeroftp-cli keystore export --output ./aeroftp-2026-05-14.aeroftp-keystore

# Vault-only export (skip SQLite + files)
aeroftp-cli keystore export --output ./vault-only.aeroftp-keystore --mode vault-only \
    --password-stdin <<< "$BACKUP_PW"

# Inspect a backup WITHOUT decrypting (cleartext envelope metadata only)
aeroftp-cli keystore info --input ./aeroftp-2026-05-14.aeroftp-keystore --json

# Import a backup, skipping a section if you don't want to overwrite it
AEROFTP_KEYSTORE_PASSWORD=MyBackupPassword \
    aeroftp-cli keystore import --input ./aeroftp-2026-05-14.aeroftp-keystore \
    --merge skip --skip-local-storage
```

**Password resolution chain** for both `export` and `import`: `AEROFTP_KEYSTORE_PASSWORD` env var, then `--password-stdin`, then `--password <pw>` (visible in `ps`, prints a warning), then an interactive `rpassword` prompt on stderr when stdin is a TTY. Backend enforces a minimum password length of 8 characters.

**Modes**: `full` (vault, SQLite databases, plugins and sync snapshots) and `vault-only` (vault entries only, with no filesystem state). Two things are not in a backup made by the CLI: the interface preferences that the desktop app keeps in its web view (export from the app to include them) and the settings files of the data directory, such as `native_rsync.toml`, which no export contains.

**Merge strategies on import**: `skip` (default, never overwrite existing vault entries) and `overwrite` (replace existing vault entries). The `--skip-*` flags let you opt out of an entire section per import (vault, sqlite, files, local-storage).

After a successful import that touched SQLite or files, the CLI prints `requires_restart=true` on stdout and exits 0. The AeroFTP GUI must be restarted before the restored databases become visible.

### flatpak-import - Import a Native Configuration into the Flatpak Sandbox

A Flatpak install keeps its own data root inside the sandbox, so it does not see the saved servers and encrypted vault of a native (`.deb`, `.rpm`, AppImage) install in `~/.config/aeroftp`. Run inside the Flatpak sandbox, `flatpak-import` copies that configuration into the sandbox. It copies only the files the sandbox does not have yet: an existing file is never overwritten, and SQLite sidecars and symbolic links inside the folder are never copied (a `~/.config/aeroftp` that is itself a link, as a dotfiles manager creates, is followed). The GUI offers the same import once, at its first start.

```bash
# Is an import available? Copies nothing.
aeroftp-cli flatpak-import --status

# Import, then restart AeroFTP to load what was copied
aeroftp-cli flatpak-import --json
```

The host vault and the saved servers encrypted under it come in only when the sandbox has no vault of its own. The GUI creates one at its first start, so after a first start they stay behind, and the output says so. The JSON result carries `imported` and `requires_restart` (both true only when files were copied), `copied` (the number of files), `vault_imported`, `vault_skipped` (the host has a vault and the sandbox already had its own), `nothing_importable` (no file was copied because the host configuration holds none the import copies), `source` and `target`.

Exit codes: `0` when files were imported, when no file was copied (each file the import would copy already has a file with the same name in the sandbox, or the host configuration holds nothing the import copies), with `--status`, and outside a Flatpak, where the command does nothing; `1` when there is no host configuration at `~/.config/aeroftp`, or when the copy failed (files copied before the error stay in the sandbox, and nothing is overwritten).

### completions - Generate Shell Completion Scripts

```bash
aeroftp-cli completions bash
aeroftp-cli completions zsh
```

Generates completion scripts for `bash`, `zsh`, `fish`, `elvish`, and `powershell`.

### users - Multi-User Accounts

Since v4.0.0 the vault can be split into per-user encrypted partitions (Argon2id-derived keys, AES partition encryption). The feature is optional: single-user installs are unchanged and an older single-user keystore is migrated automatically. See [MULTI-USER.md](./MULTI-USER.md) for the full model.

```bash
# Manage local users
aeroftp-cli users list
aeroftp-cli users add alice
aeroftp-cli users switch alice            # persists the active user
aeroftp-cli users set-passphrase alice    # set/change; --remove returns to device-wrapped access
aeroftp-cli users rename alice alicia
aeroftp-cli users sort alice bob carol    # order for the GUI dropdown / lock screen
aeroftp-cli users delete alice
aeroftp-cli users lock                    # lock the in-memory session

# Interactive prompt (TTY). Action bar ordered safe-first (read-only verbs and
# Help first, destructive Delete last): Help (H/?), List (L), Tree (T),
# New (N, create a user from inside the loop), Rename (R), Copy (C),
# Fav (F, marks the DEFAULT user; auto-unlocked on launch), Delete (D).
# Refresh with `.` clears the screen.
aeroftp-cli users -i
```

`users -i` matches the `profiles -i` engine: a `New (N)` verb creates a user from
inside the loop, the action bar is reordered safe-first with `Help`/`?` leading
and destructive `Delete` last, `.` refreshes (clears) the screen, and the
selectors are compact with count columns. `f` / Fav marks the **default** user,
which is now a real `is_default` database column and is auto-unlocked on launch.
Server groups and favourites are per-user.

Each user keeps an isolated set of server profiles and AeroSync settings inside its own partition. An opt-in admin role gates user management, with a last-admin guard so an installation cannot lock itself out.

The global `--user <name>` flag runs a single command as a specific user **for that invocation only**, without changing the persistent active user:

```bash
aeroftp-cli --user alice ls --profile "Backup" /
aeroftp-cli --user alice sync --profile "Backup" /local /remote
```

When the selected partition is passphrase-protected, supply it with `--user-passphrase`, `--passphrase-file`, or the `AEROFTP_USER_PASSPHRASE` environment variable; otherwise the CLI prompts on a TTY. `--user` is optional everywhere and defaults to the active user, so existing scripts keep working unchanged.

### groups - Server-Profile Groups

`groups` manages the named group labels on saved profiles (the My Servers group chips). Membership lives in each user's encrypted partition, shared with the GUI, so a change made in the CLI shows up in My Servers and vice versa. Server groups and favourites are now per-user. The GUI list is drag-reorderable; the CLI exposes the same order via re-index.

```bash
# List the group chips (optionally as JSON)
aeroftp-cli groups
aeroftp-cli groups --json

# Interactive prompt (TTY). Action bar ordered safe-first (read-only verbs and
# Help first, destructive Delete last): Help (H/?), List (L),
# New (N, create a group from inside the loop), Rename (R), Copy (C),
# a <group> <profile...> add member profile(s), x <group> <profile...> remove,
# re-index (#), Delete (D). Refresh with `.` clears the screen.
aeroftp-cli groups -i
```

The interactive prompt shares the same `-i` engine as `profiles -i` and `users -i`: select a target by index or name, `.` refreshes (clears) the screen, `h` / `?` shows help, and only an explicit Quit exits the sticky loop. A `New (N)` verb creates a group from inside the loop, and `a <group> <profile...>` / `x <group> <profile...>` add or remove member profiles. The action bar is reordered safe-first, with read-only verbs and Help first and the destructive Delete last.

### profiles - List Saved Profiles

```bash
# Print saved profiles (text format)
aeroftp-cli profiles

# Same payload as JSON for scripting
aeroftp-cli profiles --json

# Show the optional, default-hidden compression columns
aeroftp-cli profiles --show name,saved,saved%
```

Lists every server profile in the encrypted vault: display name, protocol, host, optional saved path, and a credential indicator (passwords are never printed). The JSON form is the canonical input for AI agents that need to discover what's available before running anything else.

`--show` is an exclusive allowlist (the pinned `#`/`Name` plus the listed columns), `--hide` is subtractive, and both accept `*`/`all`. Column choices are saved in the encrypted application settings shared with the GUI; later runs read them automatically. `--sort` overrides only the current run. `--breakdown` remembers the storage-by-protocol view, and `--breakdown=false` turns it off; the same checkbox is in the My Servers table footer. The GUI reloads CLI changes after vault unlock and when it regains focus. Default `--json` stays a flat array even when breakdown is saved; only explicit `--breakdown` requests the JSON wrapper. Column aliases include `used`, `total`, `pct`, `saved`, `saved%` (alias `savedpct`), `path`, `last`, `fav`. `saved` and `saved%` are the compression telemetry columns (Ehud [#162](https://github.com/axpdev-lab/aeroftp/issues/162)), hidden by default and populated by `aeroftp-cli --profile <name> vault add`; they also appear in `--json` as `lastCompression`.

The bare `profiles` command also opens an **interactive shell** when stdin is a TTY: it prints the list and accepts single-letter actions like `l <selector>` (list root), `t <selector>` (tree depth 2), `d <selector>` (delete with tombstone), `f <selector>` (toggle favourite), `c <selector>` (duplicate), `r <selector>` (rename), `e <selector>` (inline edit). It also accepts `# <selector> <N>` to move a profile to a new 1-based position (`# 3 1` moves profile 3 to the top); the target is clamped to the profile count and the new order is persisted to the vault. After a move the table is reprinted with a visual diff: the moved profile shows as a struck-through ghost at its old slot and a live row at its new slot joined by a left-gutter arrow, and every row whose index shifted is marked `old -> new`. Reordering needs manual order, so when a sort is active (the displayed order differs from the saved order) the move is refused with a hint to re-run with `--sort manual`. On a multi-user vault, `u` lists the users and `u <selector>` switches the active user; the compact forms `u3` and `3u` are accepted as well, matching the other actions' attached-selector tokens (use the spaced `u <name>` form for names containing spaces). The `New (N)` verb creates a profile from inside the loop and is catalog-driven (it lists the provider catalog and prompts for the remaining fields). The action bar is ordered safe-first, with read-only verbs and `Help`/`?` first and the destructive `Delete` last; `.` refreshes (clears) the screen. Type `?` for the full reference. Selectors can be 1-based indices, exact names, exact ids, or unique substrings.

### profile-add - Create a New Profile

```bash
# SFTP with explicit host
aeroftp-cli profile-add \
    --name "My NAS" \
    --protocol sftp \
    --host nas.local \
    --port 22 \
    --username admin \
    --initial-path /volume1/backups

# Cloud preset (no host required)
aeroftp-cli profile-add \
    --name "My Koofr" \
    --protocol koofr \
    --username myuser
```

Scriptable equivalent of the GUI **New Server** flow and of the interactive shell's `n` action. Can seed the credential in the same step so the new profile is immediately connectable: pass the global `--password-stdin` for a plain secret, or `--credential-json` / `--credential-json-file` for a password or API-key wrapper. These go into the same `server_<id>` vault key the GUI Edit modal and `profile-set-password` write to, and are mutually exclusive (at most one). Omit them and the profile is created credential-free, exactly as before, to be finished later with `profile-set-password` (below) or the GUI Edit modal. The credential source is read and JSON-validated before the profile is persisted, so a malformed blob fails fast without leaving an orphan profile.

```bash
# Seed a plain password while creating an FTP/SFTP/WebDAV profile
printf '%s\n' "$FTP_PASSWORD" | aeroftp-cli profile-add \
    --name "My NAS" --protocol sftp --host nas.local --username admin \
    --password-stdin

# Seed a structured credential (token / API key providers)
aeroftp-cli profile-add \
    --name "My S3" --protocol s3 --bucket my-bucket \
    --credential-json '{"username":"AKIA...","password":"..."}'
```

For S3, `username` maps to the access key ID and `password` to the secret access key. A `--credential-json` object accepts only `username` plus exactly one of `password`, `api_key` or `access_token` (exit 5 otherwise).

`--protocol` accepts the lowercase protocol identifier: `ftp`, `ftps`, `sftp`, `scp`, `webdav`, `webdavs`, `s3`, `swift`, `mega`, `dropbox`, `googledrive`, `onedrive`, `box`, `pcloud`, `zohoworkdrive`, `fourshared`, `filen`, `internxt`, `kdrive`, `koofr`, `drime`, `filelu`, `yandexdisk`, `opendrive`, `jottacloud`, `twake`, `azure`, `b2`, `backblaze`, `imagekit`, `uploadcare`, `cloudinary`, `dosya`, `tabdigital`, `felicloud`, `github`, `gitlab`, `immich`, `pixelunion`, `proton`, `blomp` (also `googlephotos` in DEV builds only; other protocol aliases are accepted too). Cloud providers that resolve their endpoint from the protocol alone do not require `--host`.

A Proton Drive profile (`--protocol proton`) takes `--proton-mode`, the API and CLI tabs of the GUI form: `native` is AeroFTP's own client, signed in with [`proton sign-in`](#proton---sign-a-native-proton-drive-profile-in-or-out); `cli` drives Proton's official `proton-drive` CLI, signed in with `proton-drive auth login`. Without the flag the profile gets the native client in a build that has it, as the GUI form and `import rclone` do. The flag is refused on any other protocol.

Both modes open in My Files. In native mode paths start there, so My Files is `/`. In CLI mode absolute paths start from the account's sections, so My Files is `/my-files`, `ls /` lists the sections and the others (`/devices`, `/shared-with-me`, ...) stay reachable; a relative path, and a command given no path, resolve in My Files. For a CLI-mode profile that saves no initial folder `pwd` prints `/my-files`, and its `--json` gives `resolved_root` `/` and `start_folder` `/my-files`. To move a profile between the two modes with its saved paths, see [`profile-convert-mode`](#profile-duplicate-mode--profile-convert-mode---switch-a-profiles-mode).

```bash
aeroftp-cli profile-add --name "Proton" --protocol proton --proton-mode native
aeroftp-cli proton sign-in "Proton"
```

### proton - Sign a Native Proton Drive Profile In or Out

```bash
aeroftp-cli proton sign-in "Proton"             # opens Proton's page in the browser
aeroftp-cli proton sign-in "Proton" --no-browser  # prints the page address instead
aeroftp-cli proton status "Proton"
aeroftp-cli proton sign-out "Proton"
```

For profiles on AeroFTP's own Proton Drive client (`profile-add --protocol proton --proton-mode native`); a profile on the official CLI is refused and pointed to `proton-drive auth login`. `sign-in` runs the GUI's Sign in: it opens Proton's sign-in page in the system browser and waits, up to ten minutes, until you sign in there (Ctrl-C cancels), then unlocks the account keys and saves the session in the vault under the profile. The page can be opened on any device. On an interactive terminal its address is also printed, and `--no-browser` prints it without opening a browser, for a host without one. The address carries a one-time key for this sign-in, so it is written only to an interactive stderr: never to stdout, a log or `--json` output, and a sign-in that has no way to show it (no browser opened and stderr is not a terminal) stops with exit 5. A new sign-in replaces the profile's session and ends the old one on Proton. Exit codes: 0 signed in, 6 the sign-in failed, 8 the page expired, 130 cancelled.

`status` reports whether the profile has a saved session (`signed_in` in `--json`), read from the vault without contacting Proton. `sign-out` ends the session on Proton and removes it from the vault, keeping the profile; the session stays alive while another saved profile (a duplicate) uses it. `profile-delete` ends the session the same way.

### profile-duplicate - Duplicate a Saved Profile

```bash
# Duplicate "Production" as "Production (copy)"
aeroftp-cli profile-duplicate "Production"

# Duplicate with a custom name
aeroftp-cli profile-duplicate 4 --name "Production - sandbox"
```

Mirrors the **Duplicate** action in the GUI server context menu and the `c` action in the interactive shell. Copies both the configuration entry and any stored credential (`server_<id>` vault key) under a fresh `srv_<ms>_<rand>` id so the copy is identical, including the password, until you change it.

### profile-delete - Delete a Saved Profile

```bash
# Interactive: prompts for y/N on stderr
aeroftp-cli profile-delete "Production - sandbox"

# Skip the prompt (CI / scripts)
aeroftp-cli profile-delete "Production - sandbox" --yes

# JSON output for pipelines
aeroftp-cli --json profile-delete 4 --yes
```

Headless equivalent of the GUI **MyServersPanel** confirmDelete action and of the interactive shell's `d` action. Removes three pieces of state in one atomic step: the profile config entry in `config_server_profiles`, the per-profile credential blob (`server_<id>`), and any membership in `config_favorite_servers`.

Without `--yes` and with stdin attached to a TTY, the command prompts for `y/N` on stderr. **In non-TTY contexts** (CI, pipes, daemons) the absence of `--yes` is a hard error (exit 5) so a script never silently consumes stdin. Exit codes: 0 success or user cancellation, 2 selector not found, 5 vault read/write failure or missing `--yes` in a non-TTY shell.

### profile-accept-cleartext - Accept a Plain HTTP Connection

```bash
# Interactive: names the server and prompts for y/N on stderr
aeroftp-cli profile-accept-cleartext "Lab Swift"

# Skip the prompt (required without a terminal)
aeroftp-cli profile-accept-cleartext "Lab Swift" --yes

# Take the consent back
aeroftp-cli profile-accept-cleartext "Lab Swift" --revoke
```

A Swift profile whose sign-in address is `http://` on another machine sends its password and receives its access token unencrypted. Its files cross the network unencrypted too when the storage address the server answers with is `http://`, and the same answer accepts that. An S3 profile whose endpoint is `http://` on another machine sends its signed credentials and files unencrypted. AeroFTP refuses that connection before it sends anything, until you accept it for that server: here, or with the checkbox in the connection form. An address on this machine (`localhost`, `127.0.0.1`) needs no consent.

The answer is saved on the profile as `allowCleartextAuth` (Swift) or `allowCleartextEndpoint` (S3) and belongs to the scheme, host and port it was given for: another path keeps it, another server drops it. `allowCleartextStorage`, which accepts a cleartext storage address after an HTTPS sign-in, does not cover the password. For a new profile, `profile-add --options-json '{"allowCleartextAuth":true}'` accepts it in the same step. With `--json` the result has `host`, `accepted` and `changed`.

Exit codes: 0 success or user cancellation, 2 selector not found, 5 nothing to accept (the address is not plain HTTP to another machine), vault read/write failure, or missing `--yes` in a non-TTY shell.

### profile-set-password - Write Credential into the Vault

```bash
# Single-secret shape: read from env var (recommended)
read -s -p "SSH password: " SSH_PW && export SSH_PW
aeroftp-cli profile-set-password "My NAS" --password-env SSH_PW

# Read from stdin (good for piping from a secret manager)
op read "op://AeroFTP/My NAS/password" \
    | aeroftp-cli profile-set-password "My NAS" --password-stdin

# Inline (not recommended: visible in `ps` and shell history)
aeroftp-cli profile-set-password "Test Server" --password "weak-test-pw"

# JSON credential wrapper for a native API provider
aeroftp-cli profile-set-password "Backblaze B2" \
    --credential-json '{"username":"K001...","password":"K001...secret"}'

# Read the same supported wrapper from a file
aeroftp-cli profile-set-password "Backblaze B2" \
    --credential-json-file ./credential.json
```

Writes the per-protocol credential blob into the vault key `server_<id>`, **the exact same place** the GUI Edit modal writes to. A credential written via the CLI is read back by the GUI on the next reload. Two write modes:

- **Single-secret** (`--password*`): stores the raw secret as the credential value. Matches the FTP / SFTP / WebDAV `password` field on the GUI side.
- **JSON blob** (`--credential-json*`): accepts a nonempty JSON string or an object with optional `username` and exactly one nonempty `password`, `api_key`, or `access_token` string. All three secret aliases reach the same provider credential sink. Unsupported fields and ambiguous wrappers fail before the vault write. OAuth token bundles use `profile-auth` instead.

The two modes are **mutually exclusive**: pass exactly one source. Inline `--password` emits a "visible in ps" warning; prefer `--password-env` or `--password-stdin` for production.

### ai-models - List Configured AI Providers

```bash
aeroftp-cli ai-models
aeroftp-cli ai-models --json
```

Lists every AI provider configured in the encrypted vault with the model saved for it (empty in JSON, `-` in the table, when none is saved). API keys are never printed. Useful for verifying which providers are wired up before invoking `agent --provider <id>`.

### agent-bootstrap - Canonical Quick-Start for AI Agents

```bash
# General intro payload
aeroftp-cli agent-bootstrap --json

# Task-tailored variants
aeroftp-cli agent-bootstrap --task explore --path /var/www --json
aeroftp-cli agent-bootstrap --task verify-file --remote-path /a.txt --local-path ./a.txt --json
aeroftp-cli agent-bootstrap --task transfer \
    --source-profile "FTP Aruba" --dest-profile "AWS S3" \
    --source-path /www --dest-path /backup/www --json
```

Returns the canonical task-oriented quick-start that agents should follow before issuing real commands. The payload includes the recommended workflow, profile inventory with per-profile auth state (`valid` / `expired` / `needs_refresh` / `no_credentials` / `unknown`), and ready-to-run command templates for each supported task. Tasks: `explore`, `verify-file`, `transfer`, `backup`, `reconcile`.

### agent-connect - Single-Shot Agent Connect

```bash
# One JSON payload covering connect, capabilities, quota, and root listing
aeroftp-cli agent-connect "AWS S3" --json
```

Replaces the boilerplate `connect -> about -> df -> ls /` sequence agents would otherwise run. Returns a single JSON envelope with four blocks: `connect`, `capabilities`, `quota`, `path`. Each block carries one of `ok` / `unsupported` / `unavailable` / `error`. The `capabilities` block also carries a `transfer_capabilities` sub-block; on the discovery path it reports `source: "protocol_defaults"`, and when the backend is actually opened it is upgraded in place to `source: "live_provider"` from the live provider instance (no credentials are exposed). See [Transfer Capabilities by Protocol](#transfer-capabilities-by-protocol). Live-connect allowlist: FTP, FTPS, SFTP, WebDAV, S3, GitHub, GitLab. For other providers (pCloud, Dropbox, OneDrive, Box, Filen, MEGA, Koofr, kDrive, Jottacloud, Drime, FileLu, Yandex, 4shared, Internxt, Swift, Azure, Google Drive, Zoho WorkDrive, Immich) the `connect` block returns `status: "unsupported"` but `capabilities`, `path`, and `profile` stay actionable, and the CLI exits 0. Exit codes: `0` ok or unsupported with valid capabilities, `1` connect attempted and failed, `2` profile lookup failed.

### agent-info - AI Agent Discovery Metadata

```bash
aeroftp-cli agent-info --json
```

Prints structured JSON describing safe/modify/destructive command groups, credential model, output hygiene, saved profile inventory with connection metadata, and a `protocol_features` map keyed by protocol (share_links, resume, server_copy, versions, thumbnails, change_tracking) plus an `agent_connect_supported_protocols` array. This is the recommended discovery surface for AI coding agents and the canonical input for capability-aware tool routing. Its profile projection omits `auth_state`; use `profiles --json` for per-profile local readiness.

It also emits the transfer-scheduler surface: a `protocol_transfer_capabilities` map (one block per protocol, `source: "protocol_defaults"`) and a per-profile `transfer_capabilities` block (`source: "profile_defaults"`) under `profiles.servers[]`, alongside the safe profile fields `id`, `name`, `protocol`, `host`, `port`, `username`, `initialPath`, `providerId`. Each block is `{ status, source, source_is_live, capabilities }`, where `capabilities` is the `TransferCapabilities` object documented in [Transfer Capabilities by Protocol](#transfer-capabilities-by-protocol). The top-level `capability_source_semantics` object explains the three source labels (`protocol_defaults` / `profile_defaults` / `live_provider`) so agents never treat the static registry as a live probe. Baselines are capability-driven from the provider implementations even without a session. These fields are additive: consumers reading only `protocol_features` keep working unchanged.

---

## Global Flags

| Flag | Description |
|------|-------------|
| `--profile <name>` / `-P` | Use a saved server profile from the encrypted vault |
| `--master-password <pw>` | Unlock vault master password (env: `AEROFTP_MASTER_PASSWORD`) |
| `--timeout <secs>` | Seconds to wait for a server that does not answer. On the HTTP providers it replaces the connect limit (30 s on most), the silence allowed while a request is under way (30 minutes), the whole of each WebDAV listing, stat, date change or new folder request (2 minutes; not the recursive `Depth: infinity` listing that `size` and `df --scan` use, which streams under the silence limit and can run longer) and of an OAuth sign-in or token step (30 s). Backblaze B2, Proton Drive and the GitHub and Twake sign-ins keep their own limits. On `site` it is the wait for the whole reply (default 60, up to 900), on `audit` the wait for each server (default 30). FTP and SFTP keep their own limits |
| `--json` / `--format json` | Machine-readable JSON output. One global flag, accepted before or after the subcommand, and almost every command reads it, `import`, `export` and `keystore` included (`completions` always writes the shell script) |
| `--machine` | Agent mode: JSON output as with `--json`, plus `--quiet` and no banner, so stdout carries only the result (env: `AEROFTP_MACHINE=1`) |
| `--quiet` / `-q` | Suppress info messages (errors only) |
| `--verbose` / `-v` | Debug output (`-vv` for trace) |
| `--password-stdin` | Read password from stdin pipe |
| `--key <path>` | SSH private key file for SFTP |
| `--key-passphrase <pass>` | Passphrase for encrypted SSH key |
| `--bucket <name>` | S3 bucket name |
| `--region <region>` | S3/Azure region |
| `--container <name>` | Azure container name |
| `--token <token>` | Bearer/API token (env: `AEROFTP_TOKEN`) |
| `--tls <mode>` | FTP TLS mode: `none`, `explicit`, `implicit`, `explicit_if_available` |
| `--insecure` | Skip TLS certificate verification |
| `--trust-host-key` | Trust unknown SSH host keys |
| `--two-factor <code>` | 2FA code for Filen/Internxt (env: `AEROFTP_2FA`) |
| `--limit-rate <speed>` | Speed limit (e.g., `1M`, `500K`) |
| `--sftp-readahead <N>` | SFTP read-ahead window (2 to 1024). Default 32 when unset, which keeps up to 32 reads in flight on one connection; `AEROFTP_SFTP_READAHEAD=off` (or `0`) restores one read per round trip; a bandwidth cap always uses the serial loop |
| `--bwlimit <schedule>` | Bandwidth schedule (e.g., `"08:00,512k 18:00,off"` or `"1M"`) |
| `--parallel <n>` | Number of parallel transfer workers for recursive/bulk operations (default 4, up to 32). Each provider has its own ceiling (SFTP 16 connections, FTP 5, S3 and B2 their clone pools, single-session providers 1); when the ceiling is lower than the request the CLI prints a note in text mode |
| `--checkers <n>` | Directories listed at once by the remote scan of `sync`, `reconcile`, `check`, `cryptcheck`, `df --scan` and `size` (default 8, range 1-64), capped by the provider's list pool; single-session providers walk one directory at a time |
| `--partial` | Resume interrupted transfers when the provider supports partial files or remote offsets. An upload appends the local tail only when a local record proves this machine started uploading this version of the file to this destination and the remote bytes checked (head and tail windows) match the local ones; otherwise the whole file is sent. A provider with no append path uses its normal upload, which on a multipart backend skips the parts a reusable checkpoint already confirms. The windows are the first 64 KiB and the last 4 MiB of the remote partial: a change between them, made by something else after the interruption, is not detected. Just before the append the local file and the modification time of the remote one are compared again, and nothing is appended if either changed. A program that changes the remote file after that, or while the tail is being sent, is noticed only by the windows, which are read again after the append: a mismatch there is reported as an error, a change between them is not detected. Before an upload of 16 MiB or more on an append-capable provider AeroFTP tries to write that record, so a plain upload killed halfway can usually be resumed by a later `--partial`; if the record cannot be written, the upload still runs and a later `--partial` sends the whole file. An upload that holds such a record keeps a second one to the same destination from this machine waiting, whichever file it sends: it goes on when the first ends, and an attempt fails when the first is still running after 10 seconds. Uploads without a record, such as those of files under 16 MiB, are not kept apart, and neither is another program or machine writing there. Downloads combined with `--inplace` restart from byte 0: the final file has no source-version record. Use `--partial` without `--inplace` for source-bound download resumption on providers that support it |
| `--include <pattern>` | Include only files matching glob pattern (repeatable) |
| `--exclude-global <pattern>` | Exclude files matching glob pattern (repeatable). On `sync`, `sync-doctor` and `reconcile` it joins `--exclude` and follows its rules (see [sync](#sync---synchronize-directories)) |
| `--include-from <file>` | Read include patterns from file |
| `--exclude-from <file>` | Read exclude patterns from file |
| `--min-size <size>` | Minimum file size filter (e.g., `100k`, `1M`) |
| `--max-size <size>` | Maximum file size filter (e.g., `1G`) |
| `--min-age <duration>` | Skip files newer than duration (e.g., `7d`, `24h`) |
| `--max-age <duration>` | Skip files older than duration (e.g., `30d`) |
| `--max-transfer <size>` | Abort session after transferring N bytes (e.g., `10G`). Exit code 8 indicates a budget stop on this path. On `sync` that code means this budget specifically: a timeout there fails transfers and is reported as a failure (exit 4) instead. With `--json`, `over_budget` counts files left behind; an exact-budget stop can return 8 without that field |
| `--retries <n>` | Retry failed transfers N times (default: 3). Auth/usage errors not retried, and neither is a transfer stopped by Ctrl+C: a Ctrl+C after a failed attempt, or during `--retries-sleep`, ends the command with 130 |
| `--retries-sleep <dur>` | Delay between retries (e.g., `5s`, `1m`, `500ms`). Default: 1s |
| `--max-backlog <n>` | Max queued transfer tasks for parallel operations (default: 10000) |
| `--files-from <file>` | Transfer only files listed in file (one per line, `#` comments). Works with get -r, put -r, sync |
| `--files-from-raw <file>` | Like `--files-from` but preserves whitespace and empty lines |
| `--ignore-checksum` | Do not compare a finished download with the hash the server publishes. By default a file that differs is not published and the transfer fails. A source whose hash moves during the download gets one more download, and one that keeps moving is downloaded unchecked with a warning. A file with no published hash, or on FTP, Proton or Immich, has no hash check, and only what its provider checks by itself still applies. |
| `--immutable` | Skip a destination the pre-write check finds already there (append-only mode, best effort). Honoured by `put`, `cp`, `mv`, `get` and `sync`: an existing target is skipped with exit 9 and left untouched, and a target whose existence cannot be checked (timeout, permission error, unsupported `stat`) is refused with the provider's error code rather than written. On `put` (single file, `-r` and glob) an existing file whose size differs from the local one is not skipped but refused as an error (exit 4; `--retries` does not repeat a run whose only failures are such refusals): it is most often the partial an interrupted upload left, and a skip would report it as uploaded. A file of 0 bytes counts, since it is what an upload cut right after its create leaves. The same goes for a file an earlier attempt of the same command failed on. The size is not compared where it cannot be trusted: the AeroCrypt v1/v2 and compress overlays, Proton Drive (a file without a `claimedSize` reports its encrypted size), a size an FTP server did not give (an MLST without a size fact and a SIZE it refuses, a LIST row without a readable size), a 0 on WebDAV and Google Drive (a server that sends no length, a native Google Doc), and `cp` and `mv`, whose source is remote. `sync` decides at plan time from the sizes its listings report, with the same rule (see [sync](#sync---synchronize-directories)), and counts a same-size destination as skipped rather than exiting 9. In a batch, a target whose existence cannot be checked is a failed file (the run exits 4), after one more try on a new connection when the check lost the connection; a single `put` exits with the provider's code. The check is a stat before the write, not a server-side precondition, so two writers racing for the same target can still both pass it |
| `--skip-restricted` | Recursive `put`: skip files or folders whose name the destination forbids, upload the rest, report each skip; the run ends `partial` (exit 4) like rclone does with failed items. Default refuses the whole batch before uploading anything |
| `--no-check-dest` | Skip remote directory listing during sync (assume destination is empty) |
| `--max-depth <n>` | Maximum recursion depth for lsjson -R, find, sync, get -r, put -r |
| `--default-time <ts>` | Fallback mtime when backend returns None. Accepts ISO 8601, RFC 3339, or `now` |
| `--fast-list` | S3 only: recursive listing (fewer API calls for large buckets). Sync leaves depth-limited subtrees alone on both sides and refuses a listing cut at the entry cap, even without `--delete`. |
| `--inplace` | Write downloads directly to final path (no .aerotmp temp file). With `--partial`, keep interrupted bytes but restart the next download from byte 0, even when the existing file has the remote size |
| `--chunk-size <size>` | Override upload chunk size (e.g., `64M`). Min 5M for S3 multipart |
| `--buffer-size <size>` | Override download buffer size (e.g., `256K`, `1M`) |
| `--dump <kinds>` | Debug: `headers`, `bodies`, `auth` (comma-separated). Prints to stderr |

A global filter the CLI cannot read ends any command with exit 5 before it connects: a `--min-age`, `--max-age`, `--min-size` or `--max-size` value that does not parse, an `--include` or `--exclude-global` pattern that is not a valid glob, or an `--include-from` or `--exclude-from` file that cannot be read or holds an invalid pattern. A dropped filter would widen what a command touches (`rm -rf --max-age=-1d` would otherwise delete every file), so the run is refused instead.

---

## Transfer Capabilities by Protocol

Not every protocol can honor every transfer flag. `--parallel`, `--chunk-size`,
`--partial`, and the segmented/delta paths each depend on what the underlying
backend actually supports. The shaped single-file runner reads the connected
provider's `TransferCapabilities` before choosing its transfer core; batch and
sync currently have more conservative adapter paths, and copy/range commands
have their own routing. The same capability fields are exposed as
machine-readable JSON by [`agent-info`](#agent-info---ai-agent-discovery-metadata)
(`protocol_transfer_capabilities` and per-profile `transfer_capabilities`) and
by [`agent-connect`](#agent-connect---single-shot-agent-connect).

The table below is the **provider-type baseline** exposed without a live
connection (`source: "protocol_defaults"` / `"profile_defaults"`). It is
generated from the same capability registry that backs
`agent-info --json` and mirrors what each provider implementation advertises
in code. It is still a capability advertisement, not a guarantee that every
command path will use the corresponding DAG shape; live provider data and the
selected runner still control the operation. Each JSON block also carries
`source_is_live` (false for this table) and `agent-info` documents the three
source labels under `capability_source_semantics`.

| Protocol(s) | Parallel files | Session pool | Concurrent range GET | Multipart upload | Resume DL / UL | Server checksum | API rate-limited |
|---|---|---|---|---|---|---|---|
| FTP, FTPS | yes (8 slots) | yes | no | no | yes / yes | no | no |
| SFTP | no (1 slot) | no | no | no | no / no | no | no |
| S3 | yes (8 slots) | yes | yes | yes (4 parts, 16 MiB, thr 200 MiB) | yes / no | yes (ETag) | no |
| Azure Blob | yes (8 slots) | yes | yes | yes (4 parts, 8 MiB, thr 200 MiB) | yes / no | no | no |
| Backblaze B2 | yes (8 slots) | yes | yes | yes (4 parts, 100 MiB, thr 200 MiB) | no / no | no | no |
| OpenStack Swift | no (1 slot) | no | no | no | yes / no | no | no |
| WebDAV | yes (8 slots) | yes | after probe | no | yes / no | no | no |
| Koofr | no (1 slot) | no | after probe | no | yes / no | yes (koofr) | no |
| Dropbox | yes (4 slots) | yes | no | yes (4 parts, 8 MiB, thr 150 MiB) | yes / yes | no | yes |
| Box | yes (4 slots) | yes | no | yes (4 parts, 8 MiB, thr 20 MiB) | yes / yes | yes (sha1) | yes |
| Google Drive | no (1 slot) | no | no | yes (1 part stream, 8 MiB, thr 5 MiB) | yes / yes | no | yes |
| OneDrive | no (1 slot) | no | no | yes (1 part stream, 10 MiB, thr 4 MiB) | yes / yes | no | yes |
| pCloud | no (1 slot) | no | no | yes (2 parts, 4 MiB) | yes / yes | no | yes |
| Yandex Disk | no (1 slot) | no | no | yes (1 part stream, 8 MiB, thr 32 MiB) | yes / yes | no | yes |
| OpenDrive | no (1 slot) | no | no | yes (1 part stream, 5 MiB) | yes / yes | yes (md5) | yes |
| Drime | yes (4 slots) | yes | no | yes (4 parts, 5 MiB) | yes / yes | yes (etag) | yes |
| Filen | yes (4 slots) | yes | no | yes (4 parts, 1 MiB) | yes / yes | no | yes |
| MEGA | no (1 slot) | no | no | yes (1 part stream, 1 MiB, thr 32 MiB) | yes / yes | no | no |
| Uploadcare | yes (4 slots) | yes | no | yes (4 parts, 5 MiB, thr 10 MiB) | yes / yes | no | no |
| Cloudinary | no (1 slot) | no | yes | yes (1 part stream, 20 MiB, thr 100 MiB) | yes / yes | no | no |
| kDrive | no (1 slot) | no | no | yes (4 parts, 64 MiB, thr 64 MiB + 1 B) | yes / no | no | yes |
| Dosya | yes (4 slots) | yes | no | no (the server chooses the parts of a file over 50 MiB inside one upload) | yes / no | yes (sha256, single-request uploads only) | yes |
| Google Photos, Zoho WorkDrive, 4shared, FileLu, Jottacloud, Internxt | no (1 slot) | no | no | no | yes / no | no | yes (all except Internxt) |
| ImageKit | no (1 slot) | no | no | no | yes / no | no | no |
| GitHub, GitLab | no (1 slot) | no | no | no | no / no | no | yes |
| AeroCloud, Immich | no (1 slot) | no | no | no | no / no | no | no |

Legend: **yes** = `supported`, **no** = `unsupported`, **after probe** = `supported_after_probe` (the capability is exercised only after a runtime range probe confirms the server honors `Range:` correctly). "Parallel files" is `file_parallel` with its `max_file_slots`; "Multipart upload" lists `max_chunk_slots`, `preferred_chunk_size`, and `multipart_threshold` when the backend sets them. Sequential resumable sessions (Drive/OneDrive/Yandex/OpenDrive/MEGA/Cloudinary) correctly report multipart with `max_chunk_slots = 1`. The JSON block also carries `max_checker_slots` (listing/verify fan-out) and the remaining `TransferCapabilities` fields (`offset_upload`, `upload_session`, `server_side_copy`, `list_parallel`, `batch_list`, `atomic_rename`); per-protocol feature tokens (`share_links`, `versions`, ...) live in the `protocol_features` map.

Notes on honesty of the matrix:

- **FTP/FTPS** advertise file-level parallelism through the session pool (up to 8 concurrent file slots) rather than strict concurrent range GET on a single file; the capability surface deliberately does not overclaim single-file range parallelism for FTP. Live connections with a `connection_spec` may further enable concurrent range via the FTP pool under `live_provider`.
- **SFTP** reports a single-lease provider-generic profile by design (the shared SFTP pool requires a connection_spec and only appears under `live_provider`). SFTP-specific acceleration is still available and is documented separately: byte-level delta via [`--delta`](#get---download-files) and segmented single-file download via [`pget`](#pget---segmented-parallel-download).
- **S3 / Azure / B2** advertise HttpClonePool file-level slots and concurrent Range in `protocol_defaults` because those executors do not depend on a live connection_spec. Endpoint quirks (for example filen-s3 disabling multipart) still require `live_provider`.
- **`atomic_rename`** says whether a replace puts one file in place of another in one step. SFTP reports `supported_after_probe` under `protocol_defaults`, because the answer belongs to the server (`posix-rename@openssh.com`); a live connection reports `supported` or `unsupported` once a replace, or `supports_atomic_replace`, has asked it. Google Drive reports `supported`: a replace uploads a revision of the file, which is there throughout. WebDAV reports `unsupported`: RFC 4918 has a `MOVE` with `Overwrite: T` delete the destination before it moves, so a replace sets the old file aside, moves the new one in and only then deletes the old one, and the name is empty between the two moves. For every other backend `unsupported` also means "not established".
- **Dropbox / Box / Filen / Drime** advertise `file_parallel` and `session_pool` from static `HttpClonePool` entries in `protocol_defaults` (ceiling 4). pCloud remains locked-single (one slot, no `session_pool`) because concurrent live `upload_write` calls fail with result 2068.
- Discovery surfaces report `source: "profile_defaults"` (`agent-info` per-profile) or `source: "protocol_defaults"` (`agent-info` `protocol_transfer_capabilities`, `agent-connect` discovery path), plus `source_is_live: false`. Only a real connection upgrades a block to `source: "live_provider"` / `source_is_live: true`, which can differ from the defaults above. See `capability_source_semantics` in `agent-info --json`.

Per-file size limits are intentionally not a column here. A maximum single-file size is a provider plan or account policy, not a transfer-scheduler capability, so it is not part of the generated `TransferCapabilities` block this table is built from. For those limits see [wrapper-stack: Free-tier max single file](architecture/wrapper-stack.md#chunking-in-depth) (the largest single file a provider's free plan accepts, which AeroFTP's chunking is built to bypass) and [PROVIDER-INTEGRATION-GUIDE: Upload Pattern Summary](PROVIDER-INTEGRATION-GUIDE.md#upload-pattern-summary) (the API single-request ceiling before a chunked upload strategy is needed).

---

## JSON Output

Almost every command uses `--json` for structured machine-readable output (`completions` is an exception: it always writes the shell script to stdout):

```bash
# JSON directory listing
aeroftp-cli ls sftp://user@host / --json

# JSON file metadata
aeroftp-cli stat sftp://user@host /file.txt --json

# JSON tree
aeroftp-cli tree sftp://user@host / --json
```

### JSON Structure

```json
{
  "status": "ok",
  "entries": [
    {
      "name": "index.html",
      "path": "/var/www/index.html",
      "is_dir": false,
      "size": 4096,
      "permissions": "-rw-r--r--",
      "modified": "2026-03-10 14:30"
    }
  ],
  "summary": {
    "total": 5,
    "dirs": 1,
    "files": 4,
    "total_size": 102400
  }
}
```

Error responses:

```json
{
  "status": "error",
  "error": "Authentication failed",
  "code": 6
}
```

---

## CLI Configuration

The CLI reads defaults and aliases from `config.toml` under the user config directory:

- Linux: `~/.config/aeroftp/config.toml`
- macOS: `~/Library/Application Support/aeroftp/config.toml`
- Windows: `%APPDATA%/aeroftp/config.toml`

Example:

```toml
[defaults]
profile = "Production"
json = true
parallel = 8
partial = true
limit_rate = "5M"

[aliases]
prod-ls = ["ls", "--profile", "Production", "/var/www/", "-l"]
```

Supported defaults include `profile`, `format`, `json`, `parallel`, `partial`, `quiet`, `verbose`, `limit_rate`, `bwlimit`, `max_transfer`, `max_backlog`, `retries`, and `retries_sleep`.

---

## Output Hygiene

The CLI follows Unix conventions for clean pipeline integration:

- **stdout**: Data output only (file listings, file content, JSON)
- **stderr**: Info messages, progress bars, connection status, summaries
- **`--quiet`**: Suppresses all non-error stderr output
- **`NO_COLOR`**: Disables ANSI colors (also `CLICOLOR=0`)
- **`CLICOLOR_FORCE=1`**: Forces colors even when not a TTY

```bash
# Pipe file content without noise
aeroftp-cli cat sftp://user@host /data.csv > output.csv 2>/dev/null

# Parse JSON programmatically
aeroftp-cli ls sftp://user@host / --json 2>/dev/null | jq '.entries[].name'
```

---

## Additional subcommands

These commands round out discovery, file preview, and profile management.

### `peek` - smart file preview

```bash
aeroftp-cli peek --profile NAME /path/file [-n N] [--bytes B] [--tail]
```

Smart preview of a remote file: by default the first 20 lines, `--tail` for the
last lines, `--bytes B` for a binary-safe byte slice (base64 in JSON when the
slice is not valid UTF-8).

### `catalog` - provider catalog (SSOT)

```bash
aeroftp-cli catalog [--json] [--free] [--paid]
```

Prints the built-in provider catalog (the same single source of truth that drives
the GUI Discover Services view): protocol, auth model, free/paid tier, storage
region, and website. `--free` / `--paid` filter by pricing tier.

### `profile-duplicate-mode` / `profile-convert-mode` - switch a profile's mode

```bash
aeroftp-cli profile-duplicate-mode SELECTOR --mode <api|webdav|s3|ftp|sftp|native|cli> [--name NAME] [--username USER] [--password-stdin]
aeroftp-cli profile-convert-mode   SELECTOR --mode <api|webdav|s3|ftp|sftp|native|cli> [--name NAME] [--username USER] [--password-stdin] [--yes]
```

`profile-duplicate-mode` creates a second profile for the same account in a different access mode (e.g. FileLu API key vs WebDAV), cloning the source credential when the modes share one (Koofr, OpenDrive).
The modes of FileLu (`api`, `webdav`, `s3`, `ftp`), Filen (`api`, `webdav`, `s3`) and Dosya (`api`, `s3`, `webdav`, `sftp`) each sign in with credentials of their own: a duplicate starts without any, and a convert requires the new secret via `--password-env`, `--password-stdin` or `--password` (it exits with code 5 when omitted), since it deletes the old one.
`profile-convert-mode` does the same but **replaces** the original (keeping its slot), like the GUI's "Convert to ..." button; it prompts for confirmation on a TTY unless `--yes` is given. Prefer `--password-env VAR` or `--password-stdin` over inline `--password` so the secret never lands in argv or shell history.

Proton Drive takes `--mode native` (AeroFTP's client) or `--mode cli` (the
official `proton-drive` CLI). The two spell My Files differently: the CLI shows
the account's sections at its root, so My Files is `/my-files`; the native
client is rooted in My Files, so the same folder is `/`. A Proton convert keeps
the profile, its id and everything bound to it, and moves every path saved for
it to the other spelling: the initial folder, the AeroCloud folders that sync
with it, and the sync histories (index and resumable journal) that record it.
The prompt lists them before anything is written; `--json` reports them as
`translated`, and a folder in another section (`/shared-with-me/...`), which
has no native equivalent, as `without_equivalent`, kept as it is. Sync histories
written before they recorded a profile cannot be told apart from another
server's with the same folders and are not moved (`legacy_histories`): the next
sync of their folders compares without history, which deletes nothing because
of it. The convert is refused, with nothing changed, while an AeroCloud sync
uses the profile (disable it with `aeroftp-cli aerocloud disable`, switch, enable
it again, or switch from the app, which holds AeroCloud for the time of the
switch) or while a sync of one of its folders is pending. A Proton duplicate
gets the initial folder translated and leaves the source's histories and
AeroCloud where they are. `--username` and `--password` do not apply: sign the
native mode in with `aeroftp-cli proton sign-in`, the CLI with `proton-drive auth
login`.

```bash
aeroftp-cli profile-convert-mode "Proton" --mode native --yes --json
```

### `profile-copy-user` / `profile-move-user` - relocate a profile between users

```bash
aeroftp-cli profile-copy-user SELECTOR --to-user NAME
aeroftp-cli profile-move-user SELECTOR --to-user NAME [--yes]
```

Multi-user installs only: copy (or move) a saved profile from the active user's
encrypted partition into another user's partition. `profile-move-user` removes the
source after the copy and prompts for confirmation on a TTY unless `--yes` is
given. See [MULTI-USER.md](./MULTI-USER.md) for the partition model.

---

## Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | Connection / network error |
| 2 | Not found |
| 3 | Permission denied |
| 4 | Transfer failed / partial |
| 5 | Invalid config / usage error, including a global filter that cannot be read or parsed (see [Global Flags](#global-flags)), which ends any command before it connects. Also, when a command transfers one file, a file larger than the provider accepts (a per-file size limit, as on OpenDrive's free plan) or a full storage quota or plan limit (WebDAV 507: storage full or maximum number of files): the same upload fails again, so it shares the code `--retries` does not repeat. Inside `sync` or a recursive `put` such a refusal is recorded as that file's error, and the command exits 4 |
| 6 | Authentication failed (credentials refused, or the server's host key rejected) |
| 7 | Not supported |
| 8 | Timeout or transfer-budget stop, with command-specific outcomes. A SITE reply timeout can follow a command the server applied: verify before retrying a mutation. On sync, a timeout that fails a transfer reports 4; the budget stop reports 8. JSON `over_budget` counts skipped files and can be absent at the exact budget, so inspect the configured limits |
| 9 | Already exists / directory not empty (--immutable, --no-clobber) |
| 10 | Server error / parse error |
| 11 | I/O error |
| 99 | Unknown error |
| 130 | Interrupted by SIGINT (Ctrl+C), also when it stopped a batch or a `sync` part way (JSON `"status": "interrupted"`); second Ctrl+C force-exits |

```bash
aeroftp-cli connect sftp://user@host
echo "Exit code: $?"
```

---

## Batch Scripting

Create `.aeroftp-script` files for automated workflows:

### Script Format

```
# Comment lines start with #
SET SERVER=sftp://deploy@prod.example.com

CONNECT ${SERVER}
LS -l /var/www/
PUT ./dist/index.html /var/www/index.html
PUT ./dist/app.js /var/www/app.js
ECHO Deployment complete
DISCONNECT
```

A saved profile connects with `CONNECT --profile "<name>"`, resolved exactly as `--profile` on the command line. A line ending in a space and then `\` continues on the next line, so a long `SYNC` reads like the command it is. A backslash glued to the last word is part of that word, as at the end of a Windows path (`SET DEST=C:\Backup\`), and the next line is a command of its own:

```
SET LOCAL="/home/me/Local Copy"
SET REMOTE=/Backup

CONNECT --profile "My NAS"
SYNC ${LOCAL} ${REMOTE} \
  --direction download \
  --delete \
  --max-delete 50% \
  --exclude "*.tmp"
DISCONNECT
```

`ECHO` and `SET` take the rest of their line as text, so `ECHO Don't forget` and `SET MSG=it's done` are fine. Every other line is split into arguments: spaces separate them, double quotes group them (inside double quotes `\\` is one backslash and `\"` a quote, any other backslash is kept, so `"C:\Users\me"` reads as written), and single quotes group them with every character literal. Quote an argument that contains an apostrophe with double quotes, as in `CONNECT "sftp://me:it's@host/"`. A UNC path between double quotes needs its leading backslashes doubled, `"\\\\nas\\share"`, or single quotes, `'\\nas\share'`; written `"\\nas\share"` it reads as `\nas\share`. Variables are expanded before the line is split, also inside single quotes.

The whole script is read and checked before anything runs: an unknown command, a flag the command does not take, a wrong number of arguments, an unclosed quote, a `\` followed by a blank line, a variable no earlier line has `SET`, a `SYNC` value `sync` would refuse, a command that needs a connection before any `CONNECT`, or a `TRANSFER` before both `CONNECT_SOURCE_PROFILE` and `CONNECT_DEST_PROFILE` stops the script with the line number, and no line has run yet. `--` ends the flags, so `RM -- -odd-name` removes a file whose name starts with `-`.

### Commands

| Command | Description |
|---------|-------------|
| `SET KEY=VALUE` | Define a variable |
| `CONNECT <url>` | Connect to a server URL (`protocol://host/path`) |
| `CONNECT --profile "<name>"` | Connect to a saved profile (a bare name is refused: it would read as a URL) |
| `DISCONNECT` | Disconnect from server |
| `LS [-l] [path]` | List directory |
| `GET <remote> [local]` | Download file |
| `PUT <local> [remote]` | Upload file |
| `MKDIR <path>` | Create directory |
| `RM [-r] <path>` | Delete file (`-r` for a directory) |
| `MV <from> <to>` | Move/rename |
| `CAT <path>` | Print file |
| `STAT <path>` | File info |
| `FIND <path> <pattern>` | Search files |
| `TREE [path]` | Directory tree |
| `DF` | Storage quota |
| `SYNC <local> <remote> [flags]` | Synchronize directories: the same flags and the same code as `aeroftp-cli sync` (`--direction`, `--delete`, `--exclude`, `--conflict-mode`, `--dry-run`, ...); global flags such as `--profile` are not accepted on the line, and neither is `--local` |
| `CONNECT_SOURCE_PROFILE <name>` | Open the source profile for `TRANSFER` |
| `CONNECT_DEST_PROFILE <name>` | Open the destination profile for `TRANSFER` |
| `TRANSFER <source> <dest> [-r] [--skip-existing] [--dry-run]` | Copy between the two profiles |
| `ECHO <message>` | Print message |
| `ON_ERROR CONTINUE\|FAIL` | Set error handling policy |

A script exported from the AeroSync template dialog is in this form. Preset settings `aeroftp-cli sync` has no flag for yet (compare mode, retry, verify) are named in a comment above its `SYNC` line and kept in the metadata for the GUI import, not applied by the run. A preset that deletes orphans is exported with `--max-delete 50%`: a batch run is never interactive and `sync` refuses an unattended `--delete` without a cap. When the plan would delete more than half of the files on the side it deletes from, the sync stops before transferring or deleting anything and exits 4. That stops a source that lost most of its files and one whose files were all replaced; an empty or missing source is refused on its own.

### Variable Substitution

```
SET ENV=production
SET VERSION=2.9.1
ECHO Deploying ${ENV} v${VERSION}
# Use $$ to produce a literal $
ECHO Price: $$$VERSION  # → Price: $2.9.1
```

`${NAME}` and `$NAME` are replaced by the value of an earlier `SET`, once: a value is never expanded again. A variable that no earlier line has `SET` stops the script before anything runs, so a typo such as `${REMOT}` cannot become the name of a folder; write `$$` for a literal `$`. A script exported from AeroSync writes every `$` of a path as `$$`.

### Error Handling

```
# Continue on error (default: FAIL)
ON_ERROR CONTINUE

# Stop on first error
ON_ERROR FAIL
```

A line stopped by Ctrl+C ends the script with exit 130 under either policy: `ON_ERROR CONTINUE` is for failures, and Ctrl+C asks the whole script to stop. A script that finds Ctrl+C pressed between two lines exits 130 too.

### Running Batch Scripts

```bash
aeroftp-cli batch deploy.aeroftp-script
aeroftp-cli batch deploy.aeroftp-script --json    # JSON output for all commands
aeroftp-cli batch deploy.aeroftp-script --quiet   # Errors only
```

---

## Protocol-Specific Notes

### GitHub

```bash
# Browse repository as filesystem
aeroftp-cli ls github://token:YOUR_PAT@owner/repo /src/ -l

# Specific branch
aeroftp-cli ls github://token:YOUR_PAT@owner/repo@develop /

# Upload file → creates Git commit
aeroftp-cli put github://token:YOUR_PAT@owner/repo ./fix.py /src/fix.py

# Read file to stdout
aeroftp-cli cat github://token:YOUR_PAT@owner/repo /README.md

# Delete file → creates Git commit
aeroftp-cli rm github://token:YOUR_PAT@owner/repo /old-file.txt

# Using saved profile (recommended - no token exposed)
aeroftp-cli ls --profile "My GitHub Repo" /src/ -l
aeroftp-cli put --profile "My GitHub Repo" ./app.js /dist/app.js

# Connection info (shows branch, write mode, rate limit)
aeroftp-cli connect --profile "My GitHub Repo"
```

Every upload and delete creates a real Git commit. For protected branches, AeroFTP automatically creates a working branch (`aeroftp/{user}/{base}`) and offers PR creation.

Generate a Fine-grained PAT at: https://github.com/settings/personal-access-tokens/new
Required permissions: `Contents: Read and write`, `Metadata: Read`.

### SFTP

```bash
# Password authentication
aeroftp-cli connect sftp://user@host

# SSH key authentication
aeroftp-cli connect sftp://user@host --key ~/.ssh/id_ed25519

# Non-standard port
aeroftp-cli connect sftp://user@host:2222

# Trust unknown host keys (first connection)
aeroftp-cli connect sftp://user@host --trust-host-key
```

### FTP / FTPS

```bash
# Plain FTP
aeroftp-cli connect ftp://user@host

# Explicit TLS (recommended)
aeroftp-cli connect ftp://user@host --tls explicit

# Implicit TLS (port 990)
aeroftp-cli connect ftps://user@host

# Skip certificate verification (invalid, self-signed, or hostname-mismatched cert)
aeroftp-cli connect ftp://user@host --tls explicit --insecure
```

When certificate verification is enabled, FTPS connections fail closed on invalid certificates, including hostname mismatch. Use `--insecure` only when you intentionally trust that server despite certificate validation failure.

The same rule applies to saved `--profile` connections. If a saved FTPS profile points to a host whose certificate does not match the configured hostname, AeroFTP CLI fails immediately and does not retry automatically with verification disabled. For example, a saved Aruba profile like `aeroftp.app` fails closed on `hostname mismatch` until you explicitly allow invalid/self-signed certificates in the saved profile or use `--insecure` for a direct URL connection.

### S3

```bash
# Backblaze B2
aeroftp-cli ls s3://keyId:appKey@s3.eu-central-003.backblazeb2.com \
  --bucket my-bucket --region eu-central-003 /

# AWS S3
aeroftp-cli ls s3://AKID:SECRET@s3.amazonaws.com \
  --bucket my-bucket --region us-east-1 /
```

### WebDAV

```bash
# HTTPS (webdavs://)
aeroftp-cli ls webdavs://user@nextcloud.example.com/remote.php/dav/files/user/ /

# HTTP (webdav://)
aeroftp-cli ls webdav://user@webdav.example.com /
```

### Token-Based Providers

```bash
# Jottacloud (token via env)
AEROFTP_TOKEN=mytoken aeroftp-cli ls jottacloud://user@jottacloud.com /

# FileLu (API key as token)
aeroftp-cli ls filelu://user@filelu.com --token my-api-key /

# 2FA (Filen)
aeroftp-cli connect filen://user@filen.io --two-factor 123456
```

---

## Security

The CLI implements the same security standards as the GUI:

- **Path traversal prevention**: All remote paths validated against `..` components and null bytes
- **Password protection**: stdin limit (4 KB), URL password warnings, env var hiding (`hide_env_values`)
- **ANSI sanitization**: Filenames from servers are stripped of ANSI escape sequences and control characters
- **OOM protection**: `cat` limited to 256 MB, `tree`/`find` limited to 500,000 entries
- **BFS cycle detection**: `tree` and `find` use visited-path tracking to prevent infinite loops
- **Output hygiene**: Data on stdout, messages on stderr - safe for piping
- **NO_COLOR compliance**: Respects `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE` environment variables

---

## Examples

### Automated Deployment

```bash
#!/bin/bash
set -e

SERVER="sftp://deploy@prod.example.com"
echo "$DEPLOY_PASSWORD" | aeroftp --password-stdin put $SERVER \
  ./dist/app.js /var/www/app.js

echo "$DEPLOY_PASSWORD" | aeroftp --password-stdin put $SERVER \
  ./dist/index.html /var/www/index.html
```

### Backup Script

```bash
#!/bin/bash
DATE=$(date +%Y%m%d)
aeroftp-cli get sftp://backup@nas:2222 /data/database.sql \
  "./backups/db-${DATE}.sql" --key ~/.ssh/backup_key
```

### CI/CD Integration

```yaml
# GitHub Actions example
- name: Deploy to server
  env:
    DEPLOY_PASS: ${{ secrets.DEPLOY_PASSWORD }}
  run: |
    echo "$DEPLOY_PASS" | aeroftp --password-stdin put \
      sftp://deploy@prod.example.com ./dist/ /var/www/ -r
```

### Monitoring with JSON

```bash
# Check storage quota and alert
USAGE=$(aeroftp-cli df sftp://user@host --json 2>/dev/null | jq '.used_pct')
if (( $(echo "$USAGE > 90" | bc -l) )); then
  echo "WARNING: Storage at ${USAGE}%"
fi
```

### Batch Deployment

```
# deploy.aeroftp-script
SET SERVER=sftp://deploy@prod.example.com:2222
ON_ERROR FAIL

CONNECT ${SERVER}
ECHO Starting deployment...

# Upload new build
PUT ./dist/app.js /var/www/app.js
PUT ./dist/styles.css /var/www/styles.css
PUT ./dist/index.html /var/www/index.html

# Verify
STAT /var/www/index.html
ECHO Deployment successful!
DISCONNECT
```

---

## Troubleshooting

### Connection Issues

```bash
# Verbose output for debugging
aeroftp-cli connect sftp://user@host -vv

# Test with --insecure for certificate issues
aeroftp-cli connect ftp://user@host --tls explicit --insecure
```

If a saved FTPS profile fails with `certificate verify failed` or `hostname mismatch`, that is now the expected secure behavior unless the profile explicitly allows invalid or self-signed certificates.

### FTP Passive Mode

If FTP downloads hang, the server may have passive mode issues. Try SFTP or WebDAV instead.

### Large File Transfers

Use `--limit-rate` for a fixed cap, or `--bwlimit` for time-based scheduling:

```bash
# Fixed speed cap
aeroftp-cli get sftp://user@host /large-file.iso --limit-rate 5M

# Scheduled bandwidth: slow during business hours, unlimited at night
aeroftp-cli get sftp://user@host /large-file.iso --bwlimit "08:00,512k 18:00,off"
```

The cap is process-wide and protocol-independent: it is enforced by the transfer governor where the bytes move (the HTTP download and upload streams, every multipart part, the FTP data channel, the SFTP loops), so it holds on S3, WebDAV, FTP/FTPS, Azure, Backblaze B2 and the HTTP cloud providers as well as on SFTP and MEGA. Concurrent files and parts share the one budget: `--parallel 8 --limit-rate 5M` moves at most 5 MiB/s in total, not per file. The `--bwlimit` schedule is resolved once at startup. Owned request bodies (S3 signed parts, B2 parts) are paced in 256 KiB slices, so a low cap still produces a smooth rate rather than one burst per part. Segmented downloads (`pget`, `get --segments`, and the large files that `get -r`, `sync` and the app split into ranges) charge each range before reading it, about one second of the cap per read, so the cap holds from the first byte instead of after one read per segment. Servers and mounts pay the cap for what they send: `serve http`, `serve webdav` and `serve ftp` read a file in windows paid before each is read, and `serve sftp` and `mount` pay each read their client asks for before making it, so a capped server or mount serves at the cap too.

### Encoding Issues

The CLI sanitizes filenames with ANSI escape sequences. If filenames appear truncated, the server is sending control characters in directory listings.

---

## Live Test Results

The following providers have been tested live via CLI with `--profile`:

| Provider | Protocol | connect | ls | put/get | head/tail | hashsum | check | about | dedupe | track-renames | bwlimit | touch | tree | df |
|----------|----------|---------|----|---------|-----------|---------|-------|-------|--------|---------------|---------|-------|------|------|
| WD MyCloud NAS | SFTP | PASS | PASS | PASS | PASS | PASS | PASS | PASS | PASS | PASS | PASS | PASS | PASS | PASS |
| axpdev.it | FTP | PASS | PASS | - | PASS | PASS | - | PASS | - | - | PASS | - | - | - |
| Playground | GitHub | PASS | PASS | PASS | PASS | PASS | - | PASS | - | - | - | PASS | PASS | - |
| MEGA.nz | MEGA | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | - |
| OpenDrive | OpenDrive | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | PASS |
| Filen | Filen (E2E) | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | PASS |
| Koofr | WebDAV | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | - |
| Koofr | Native API | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | PASS |
| WD MyCloud NAS | WebDAV | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | - |
| Backblaze B2 | S3 | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | - |
| Azure | Azure Blob | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | - |
| 4shared | OAuth 1.0 | PASS | PASS | - | - | - | - | PASS | - | - | - | - | - | PASS |

**12 providers tested**, all core operations verified. `about` tested on all 12 providers. `dedupe`, `track-renames`, and `bwlimit` tested on SFTP.

---

## Recent Highlights

- **v4.0.x - AeroVault from the CLI + multi-user**: single-file `.aerovault` create/add/extract/info for the v1/v2/v3 families, Reed-Solomon error correction (`vault create --error-correction` / `--ec`, `vault info` with an `ecc` object, `vault scrub <path>`, `vault repair <path> [--dry-run]`, all with `--json` output) shipped in v4.0.5, and per-user encrypted vault partitions (Argon2id-derived keys, the `users` subcommand and `--user` global flag) shipped since v4.0.0.
- **v3.7.2 - CLI security hardening + community polish**: Codex CLI external audit closes 17 paired findings (CLI-AUDIT-01..17). Highlights: GUI tool execution now enforces backend approval, MCP / AI core remote dispatcher path validation (null bytes, traversal, control chars, option-like forms, length cap), `server_exec` strictly read-only (rejects get/put/mkdir/rm/mv with explicit-use error), MCP profile lookup requires exact id/name or unique substring (no silent first-match), `local_copy_files` and `local_stat_batch` validate every path including symlink rejection, SFTP packet parser bounds-checked end to end, `.aerotmp` writes use `create_new` and refuse symlinked temp paths, inline upload temp files use `tempfile::Builder::tempfile()`, daemon auth token created with `O_NOFOLLOW` + mode 0600, `sync --direction <invalid>` fails before connecting with exit code 5, `sync-doctor` resolves remote paths the same way `sync` does, `sync-doctor --checksum` no longer suggests the non-existent flag, `transfer` checks cancellation between plan and execution returning exit code 130, `agent-info --json` treats missing profile list as empty, CLI help footer documents the extended exit-code contract (9, 10, 11, 130). CLI `profiles` dynamic terminal-width-aware layout (Ehud, #161), unified `--breakdown` table folding TOTAL into the breakdown rows, `--hide=fav` / `favorite` / `favourite` / `favs` alias surface documented. Direct `rsa = "0.9"` dependency dropped, `jsonwebtoken` switched to `aws-lc-rs`. `audit.toml` documents the two remaining transitive RSA paths (sigstore, russh) with written threat-model justifications.
- **v3.7.1 - Mount Manager + community polish**: GUI Mount Manager dialog wraps `aeroftp-cli mount` with persistent configs, sidecar JSON or vault-backed storage, cross-platform autostart (systemd-user / Task Scheduler ONLOGON), and an "Open mount in file manager" shortcut. CLI `profiles -i` interactive prompt loop with compact `1l` / `2t` / `3d` tokens. Filen Desktop local WebDAV / S3 bridges connect on the first try thanks to the layered WebDAV scheme detection rewrite.
- **v3.7.0 - AeroRsync session-cached batch + crypto overlay**: new `AerorsyncBatch` trait amortizes one SSH session across many delta transfers; `SyncReport` exposes `delta_files[]` and `bytes_on_wire`. Cross-profile transfer (`aeroftp_transfer`, `aeroftp_transfer_tree`) and six new ops tools (`aeroftp_touch`, `aeroftp_cleanup`, `aeroftp_speed`, `aeroftp_sync_doctor`, `aeroftp_dedupe`, `aeroftp_reconcile`) bring MCP to 39 tools. rclone crypt becomes full read/write through transparent overlay session; AeroVault gets matching overlay-session model.
- **v3.6.1 - Windows first-class delta sync**: native rsync protocol 31 in pure Rust (`aerorsync`), no `rsync.exe` bundle, no WSL requirement. The Windows binary now performs delta uploads byte-identical to stock rsync 3.2.7 in CI.
- **v3.5.4 - MCP hardening**: `aeroftp-cli mcp` top-level alias, vault auto-init in MCP, per-profile serialization, schema validation, S3 bucket fix, FTP/SFTP/WebDAV/Filen/FileLu/Drime/Immich error message hardening.
- **v3.5.3 - Continuous bidirectional `sync --watch`**: native filesystem watcher (inotify/FSEvents/ReadDirectoryChangesW) with anti-loop cooldown, periodic rescan, NDJSON output. No external sync daemon required.
- **v3.5.3 - Agent-friendly flags**: `--files-from`, `--immutable`, `--no-check-dest`, `--max-depth`, `--inplace`, `--fast-list` (S3), `--compare-dest`/`--copy-dest`, `cleanup` for orphan `.aerotmp`.
- **v3.5.2 - Determinism & threat model**: 12 structured exit codes mapping all `ProviderError` variants, `mkdir --parents`, `rm --force`, `put --no-clobber`, `--chunk-size`/`--buffer-size` overrides, [`docs/THREAT-MODEL.md`](THREAT-MODEL.md), [`docs/LLM-INTEGRATION-GUIDE.md`](LLM-INTEGRATION-GUIDE.md).
- **v3.3.4 - Local server bridges**: `serve http` (read-only HTTP, Range requests), `serve webdav` (read-write, axum-based), `serve ftp` / `serve sftp` (anonymous read-write).

---

*AeroFTP CLI is part of the [AeroFTP](https://github.com/axpdev-lab/aeroftp) project - GPL-3.0*
