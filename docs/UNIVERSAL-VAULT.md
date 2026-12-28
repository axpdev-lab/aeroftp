# Universal Credential Vault - Technical Documentation

> AeroFTP v4.3.0 - reviewed 28 December 2026

---

## Overview

The Universal Vault is AeroFTP's credential storage system. It uses a common encrypted vault format on Linux, Windows, and macOS, with OS keyring, local-fallback and master-password modes for protecting the passphrase that opens it. Key storage and migration follow the selected mode and the facilities available on the host.

Since **v1.9.0**, the vault scope has been expanded into a **Unified Encrypted Keystore**: all sensitive data that was previously stored in browser localStorage (server profiles, AI provider configuration, OAuth credentials, application settings) is now encrypted in `vault.db`. A migration wizard automatically moves legacy data on first launch, and a backup/restore system enables vault portability across devices.

### Design Goals

1. **Zero-interaction default**: Credentials save and load automatically without any user prompt
2. **Cross-platform reliability**: The default mode stores the high-entropy passphrase in the OS keyring (gnome-keyring, Windows Credential Manager, macOS Keychain) with a robust file-based fallback, so an unavailable keyring can use a permission-protected on-disk passphrase; that fallback has a weaker at-rest boundary than master-password mode
3. **Optional master password**: Users who want extra protection can enable a master password at any time
4. **Common encrypted format**: Mode-specific key storage and migration feed the same encrypted credential database; keyring availability can select the local fallback
5. **Complete coverage** (v1.9.0): No sensitive data in localStorage - everything encrypted in vault
6. **Portable backups** (v1.9.0): Full vault export/import for disaster recovery and device migration

---

## Architecture

### File Layout

```
~/.config/aeroftp/          (Linux; macOS: ~/Library/Application Support/aeroftp/)
%APPDATA%/aeroftp/          (Windows)
├── vault.key               Key mode file (12+ bytes keyring, 76 bytes local fallback, 136 bytes master)
├── vault.db                AES-256-GCM encrypted credential database (JSON)
└── ...
```

### Key-storage modes

| Mode | vault.key marker | Where the passphrase lives | User interaction | Use case |
|------|------------------|----------------------------|------------------|----------|
| **Auto / keyring** (default, mode `0x02`) | Mode marker only | OS keyring (gnome-keyring / Windows Credential Manager / macOS Keychain) | None - fully transparent | Most users |
| **Local fallback / legacy auto** (mode `0x00`) | Passphrase in cleartext inside vault.key | vault.key file | None - fully transparent | No usable keyring, including portable installs; also reads older auto vaults |
| **Master** (optional, mode `0x01`) | Passphrase encrypted with user password | vault.key file (AES-GCM under an Argon2id KEK) | Enter password on app start | Security-conscious users |

### Security Model

**Auto / keyring mode** (default) stores the passphrase in the OS keyring; vault.key on disk holds only a mode marker and is protected by file permissions:
- Unix: `chmod 0o600` (owner read/write only)
- Windows: native ACL hardening attempts to grant full control to the current user, SYSTEM and BUILTIN\Administrators. Failures are logged without aborting vault operations; inheritance may remain or be restored if hardening makes the object inaccessible. A successful vault operation does not guarantee restricted access.

**Local fallback / legacy auto mode** (`0x00`) keeps the cleartext passphrase inside vault.key, protected only by the same file permissions. It is still written when a keyring slot cannot be claimed, including first initialization and disabling a master password. On subsequent startup, the app attempts migration into a fresh keyring slot; failure keeps the local key usable. The database remains encrypted, but a copy of both files is enough to open it in this mode.

**Master mode** adds cryptographic protection:
- User password → Argon2id (128 MiB, t=4, p=4) → 256-bit KEK
- KEK + AES-256-GCM encrypts the 64-byte passphrase in vault.key
- Even if vault.key is exfiltrated, passphrase cannot be recovered without the user password

**Write serialization** (v1.8.9): All `store()` and `delete()` operations are serialized via `VAULT_WRITE_LOCK` Mutex. This prevents concurrent read-modify-write races when multiple credentials are saved simultaneously (e.g., OAuth settings for multiple providers).

---

## vault.key Binary Format

### Auto / Keyring Mode (12-byte base plus optional slot trailer)

```
Offset  Size  Field        Description
──────  ────  ─────        ───────────
0       8     MAGIC        "AEROVKEY" (ASCII)
8       1     VERSION      0x02
9       1     MODE         0x02 = auto-keyring
10      2     PADDING      Reserved (zeroes)
```

The 64-byte CSPRNG passphrase is stored under service `com.aeroftp.AeroFTP`. The account is scoped to native, portable, Flatpak or Snap installation and to release/debug builds. A new vault never replaces a key already held by that scope: it claims a fresh account with a random suffix when needed.

The default account needs only the 12-byte marker above. A non-default account appends `SLOT` (4 bytes), the account-name length (1 byte), then that many UTF-8 bytes. This trailer names the keyring entry; it contains no passphrase. `aeroftp-cli keystore status` reports the current vault's account. See [PRIVACY.md](../PRIVACY.md#data-stored-locally) for exact names and cleanup boundaries.

### Local Fallback / Legacy Auto Mode (76 bytes)

```
Offset  Size  Field        Description
──────  ────  ─────        ───────────
0       8     MAGIC        "AEROVKEY" (ASCII)
8       1     VERSION      0x02
9       1     MODE         0x00 = legacy-auto (cleartext passphrase)
10      64    PASSPHRASE   64 bytes from CSPRNG
74      2     PADDING      Reserved (zeroes)
```

### Master Mode (136 bytes)

```
Offset  Size  Field             Description
──────  ────  ─────             ───────────
0       8     MAGIC             "AEROVKEY" (ASCII)
8       1     VERSION           0x02
9       1     MODE              0x01 = master
10      32    SALT              Argon2id salt (random)
42      12    NONCE             AES-GCM nonce (random)
54      80    ENC_PASSPHRASE    64-byte passphrase + 16-byte GCM auth tag
134     2     PADDING           Reserved (zeroes)
```

---

## Key Derivation

### Passphrase → Vault Key (all modes)

```
Passphrase (64 bytes, 512 bits entropy)
    │
    ▼
HKDF-SHA256 (RFC 5869)
    info = "aeroftp-vault-v2"
    salt = None (passphrase already high-entropy)
    │
    ▼
Vault Key (32 bytes, 256 bits)
```

HKDF is sufficient here because the input has 512 bits of entropy (CSPRNG-generated). No need for memory-hard KDF on high-entropy input.

### User Password → KEK (master mode only)

```
User Password (low entropy, human-chosen)
    │
    ▼
Argon2id (RFC 9106)
    memory  = 128 MiB (131072 KiB)
    time    = 4 iterations
    threads = 4 parallelism
    salt    = 32 random bytes
    │
    ▼
Key Encryption Key (32 bytes, 256 bits)
```

Argon2id with these parameters exceeds OWASP 2024 recommendations. The high memory cost makes GPU/ASIC attacks impractical.

---

## vault.db Format

The credential database is a JSON object encrypted per-entry with AES-256-GCM:

```json
{
  "version": 2,
  "entries": {
    "server_srv_abc123": {
      "nonce": "<base64 12 bytes>",
      "ciphertext": "<base64 encrypted password + 16-byte tag>"
    },
    "oauth_googledrive_access_token": { ... },
    "ai_apikey_openai": { ... }
  }
}
```

### Credential Key Naming Convention

| Type | Key format | Example |
|------|-----------|---------|
| Server password | `server_{id}` | `server_srv_abc123` |
| Server profile | `profile_{id}` | `profile_srv_abc123` |
| OAuth access token | `oauth_{provider}_access_token` | `oauth_googledrive_access_token` |
| OAuth refresh token | `oauth_{provider}_refresh_token` | `oauth_dropbox_refresh_token` |
| OAuth client ID | `oauth_{provider}_client_id` | `oauth_onedrive_client_id` |
| OAuth client secret | `oauth_{provider}_client_secret` | `oauth_box_client_secret` |
| AI API key | `ai_apikey_{provider}` | `ai_apikey_openai` |
| AI settings | `ai_settings_{provider}` | `ai_settings_openai` |
| App config | `config_{key}` | `config_theme_preference` |
| WebDAV password | `server_{id}` | Same as server |
| S3 secret key | `server_{id}` | Same as server |

> [!NOTE]
> **v1.9.0 expansion**: `profile_*`, `ai_settings_*`, and `config_*` entries are new in v1.9.0 and correspond to data previously stored in browser localStorage.

---

## Startup Flow

### First Run (no vault.key exists)

```
App start
  → init_credential_store()
  → vault.key NOT found
  → Generate 64-byte CSPRNG passphrase
  → If AEROFTP_MASTER_PASSWORD is non-empty:
      → Require at least 8 bytes; reject a shorter supplied password
      → Initialize master mode; do not claim a keyring account
    Otherwise (variable unset or empty):
      → Claim a free install-scoped OS keyring account; write vault.key (12-byte marker, optional account trailer)
      → If no keyring slot is usable, write the permission-protected 76-byte local fallback instead
  → Set file permissions (0o600 / ACL)
  → Create empty vault.db
  → HKDF(passphrase) → vault key
  → Cache vault key in VAULT_CACHE
  → Return "OK"

Frontend: credentials ready, no LockScreen
Header: Shield icon → "Set Master Password" tooltip
```

### Subsequent Launch (auto / keyring mode)

```
App start
  → init_credential_store()
  → vault.key exists, mode = 0x02 (auto-keyring); 0x00 (local fallback) attempts keyring migration
  → Read passphrase from OS keyring (or from vault.key for legacy-auto)
  → HKDF(passphrase) → vault key
  → Open vault.db, cache vault key
  → Return "OK"

Credentials available immediately.
```

### Launch with Master Password

```
App start
  → init_credential_store()
  → vault.key exists, mode = 0x01 (master)
  → Return "MASTER_PASSWORD_REQUIRED"

Frontend: show LockScreen
User enters password
  → unlock_credential_store(password)
  → Argon2id(password, salt) → KEK
  → AES-GCM decrypt(KEK, nonce, encrypted_passphrase)
  → HKDF(passphrase) → vault key
  → Open vault.db, cache vault key
  → Return OK

LockScreen dismissed, credentials available.
```

---

## Operations

### Enable Master Password

```
User clicks Shield icon → MasterPasswordSetupDialog
  → enable_master_password(password, timeout_seconds)
  → Resolve current passphrase (from OS keyring or legacy-auto vault.key)
  → Generate random salt (32 bytes) + nonce (12 bytes)
  → Argon2id(password, salt) → KEK
  → AES-GCM encrypt(KEK, nonce, passphrase) → encrypted_passphrase
  → Rewrite vault.key in master mode (136 bytes)
  → Set auto-lock timeout
  → Vault key remains cached (no re-unlock needed)
```

### Disable Master Password

```
Settings → Security → Remove Master Password
  → disable_master_password(current_password)
  → Read vault.key (master mode)
  → Argon2id(password, salt) → KEK
  → Decrypt passphrase
  → Try to store passphrase in OS keyring → vault.key auto-keyring mode (12 bytes)
  → If the keyring write fails, fall back to legacy-auto vault.key (76 bytes, cleartext)
    so disabling never leaves the user stuck in master mode (issue #333)
```

### Change Master Password

```
Settings → Security → Change Password
  → change_master_password(old_password, new_password)
  → Read vault.key → decrypt with old password
  → Generate new salt + nonce
  → Encrypt passphrase with new password
  → Rewrite vault.key
```

### Lock / Unlock

```
Lock (manual or auto-timeout):
  → lock_credential_store()
  → Clear VAULT_CACHE (zeroed)
  → MasterPasswordState.locked = true
  → Frontend shows LockScreen

Unlock:
  → unlock_credential_store(password)
  → Decrypt vault.key → HKDF → vault key → cache
  → MasterPasswordState.locked = false
  → LockScreen dismissed
```

### Auto-Lock

```
Every 30 seconds:
  → app_master_password_check_timeout()
  → If (now - last_activity) > timeout_seconds:
    → lock_credential_store()
    → Show LockScreen

Activity updated on:
  → Mouse move, keyboard press, scroll events
  → app_master_password_update_activity()
```

---

## Tauri Commands

| Command | Description |
|---------|-------------|
| `init_credential_store` | Initialize vault on app start. Returns "OK" or "MASTER_PASSWORD_REQUIRED" |
| `get_credential_store_status` | Returns `{ master_mode, locked, timeout_seconds }` |
| `store_credential` | Encrypt and store a credential in vault.db |
| `get_credential` | Decrypt and retrieve a credential from vault.db |
| `delete_credential` | Remove a credential from vault.db |
| `unlock_credential_store` | Unlock vault with master password |
| `lock_credential_store` | Lock vault (clear cache) |
| `enable_master_password` | Switch from auto → master mode |
| `disable_master_password` | Switch from master → auto mode |
| `change_master_password` | Re-encrypt vault.key with new password |

---

## Cryptographic Primitives

| Primitive | Library | Usage |
|-----------|---------|-------|
| AES-256-GCM | `aes-gcm 0.10` | vault.db per-entry encryption, vault.key passphrase encryption (master mode) |
| Argon2id | `argon2 0.6` | Master password → KEK derivation |
| HKDF-SHA256 | `hkdf 0.12` + `sha2 0.10` | Passphrase → vault key derivation |
| CSPRNG | `rand 0.8` | Passphrase generation, nonce generation, salt generation |
| OS keyring | `keyring 3` | Default-mode passphrase storage in gnome-keyring / Windows Credential Manager / macOS Keychain |

---

## Comparison with Previous System

| Aspect | v1.8.x (Dual Mode) | v1.8.6 (Universal Vault) | v1.9.0 (Unified Keystore) |
|--------|--------------------|-----------------------|--------------------------|
| Backends | OS Keyring + Encrypted Vault | Single vault only | Single vault only |
| Scope | Passwords + tokens only | Passwords + tokens only | **All sensitive data** (profiles, AI config, OAuth, settings) |
| localStorage usage | Server profiles, AI settings, configs | Server profiles, AI settings, configs | **Non-sensitive UI state only** |
| Windows | Silent failures | Reliable | Reliable |
| Linux | gnome-keyring dependency | No dependency | No dependency |
| Default UX | May require master password | Zero interaction | Zero interaction + auto-migration |
| Backup/restore | None | None | `.aeroftp-keystore` (Argon2id + AES-256-GCM) |
| Migration | None | None (clean break) | Automatic wizard from localStorage |
| Fallback chain | 5 levels | None needed | Vault-first + localStorage read fallback |
| Code complexity | ~800 lines | ~450 lines | ~550 lines (+ secureStorage.ts) |
| Crate dependencies | keyring + argon2 + aes-gcm | argon2 + aes-gcm + hkdf | argon2 + aes-gcm + hkdf |

---

## Unified Keystore (v1.9.0)

### Motivation

Before v1.9.0, the Universal Vault stored only credential secrets (passwords, tokens, API keys). Server profile metadata (host, port, username, protocol), AI provider settings (model selection, temperature), and application preferences remained in browser localStorage - unencrypted and accessible to any code running in the webview.

The Unified Keystore moves **all sensitive data** into `vault.db`, eliminating the last unencrypted storage surface.

### secureStorage.ts API

The frontend uses a `secureStorage` utility that abstracts vault access:

```typescript
// Vault-first with localStorage fallback
await secureStorage.setItem('profile_srv_abc', jsonString);
const data = await secureStorage.getItem('profile_srv_abc');
await secureStorage.removeItem('profile_srv_abc');
```

- **Write**: Always writes to vault via Tauri `store_credential` command
- **Read**: Reads from vault first; falls back to localStorage if not found (migration may be partial)
- **Delete**: Removes from both vault and localStorage

### Data Categories

| Category | Key prefix | Count tracked | Example data |
|----------|-----------|---------------|--------------|
| Server credentials | `server_` | Yes | Passwords, SSH keys |
| Connection profiles | `profile_` | Yes | Host, port, username, protocol config |
| AI API keys | `ai_apikey_` | Yes | OpenAI, Anthropic, Gemini keys |
| AI settings | `ai_settings_` | Yes | Model, provider, temperature |
| OAuth tokens | `oauth_` | Yes | Access/refresh tokens for OAuth providers |
| Config entries | `config_` | Yes | Theme, locale, UI preferences |

---

## Migration Wizard (v1.9.0)

### Trigger

The migration wizard runs automatically on first launch after upgrading to v1.9.0. It detects localStorage entries matching known key patterns and migrates them to the encrypted vault.

### Migration Flow

```
App start (v1.9.0 first launch)
  → detect_legacy_data()
  → Found: server profiles, AI settings, OAuth tokens in localStorage
  → Show migration dialog with category summary
  → User confirms (or auto-migrate in background)
  → For each entry:
    → Read from localStorage
    → store_credential(key, value) → vault.db
    → Verify: get_credential(key) matches original
    → Mark localStorage entry as migrated
  → Show completion summary
  → Remove migrated localStorage entries
```

### Safety

- Migration is **non-destructive**: localStorage entries are only removed after successful vault write + verification
- If migration is interrupted, it resumes on next launch (idempotent)
- Entries that fail to migrate remain in localStorage and continue to work via the fallback read path

---

## Keystore Backup and Restore (v1.9.0)

### Export (.aeroftp-keystore)

The backup file contains a complete snapshot of all vault entries, encrypted with a user-chosen backup password.

```
Export flow:
  → User enters backup password
  → Read all entries from vault.db
  → Serialize to JSON with category metadata
  → Argon2id(password, random_salt) → backup KEK
  → AES-256-GCM encrypt(KEK, payload) → authenticated ciphertext
    (the GCM tag is the integrity check; no separate HMAC step)
  → Write .aeroftp-keystore file (JSON envelope):
    { version: 2, salt: <32B base64>, nonce: <12B base64>,
      encrypted_payload: <base64 AES-256-GCM ciphertext+tag>,
      compression: "zstd", metadata: { manifestVersion, scope,
      exportDate, aeroftpVersion, entriesCount, categories } }
```

### Import

```
Import flow:
  → User selects .aeroftp-keystore file
  → Verify magic bytes and version
  → User enters backup password
  → Argon2id(password, salt) → backup KEK
  → AES-256-GCM authenticated decryption verifies integrity (tampering causes decrypt to fail)
  → AES-256-GCM decrypt → JSON payload
  → Parse categories and entry count summary
  → User selects merge strategy:
    → Skip existing: only import entries not in current vault
    → Overwrite all: replace all entries with backup data
  → Import entries to vault.db
  → Show completion summary with per-category counts
```

### Backup Encryption Parameters

| Parameter | Value |
|-----------|-------|
| KDF | Argon2id |
| Memory | 128 MiB (131072 KiB) |
| Iterations | 4 |
| Parallelism | 4 |
| Salt | 32 random bytes |
| Encryption | AES-256-GCM (12-byte nonce) |
| Integrity | AES-256-GCM authentication tag |
| File extension | `.aeroftp-keystore` |

---

## Security Considerations

### Auto Mode Threat Model

- **File access**: Unix files are restricted to owner read/write (`0600`). Windows ACL hardening is best effort and also grants SYSTEM and BUILTIN\Administrators full control when successful; failure or restored inheritance can leave broader access. In local fallback mode, anyone able to copy both vault.key and vault.db can open the credential database.
- **Root access**: Root can read any file. This is the same threat model as OS keyring on Linux (gnome-keyring is also accessible to root).
- **Mitigation**: Enable master password mode when filesystem permissions cannot be trusted; it cryptographically wraps the passphrase rather than relying only on access restrictions.

### Master Mode Threat Model

- **Brute force**: Argon2id increases the cost of each guess; the actual time depends on the attacker's hardware. Protection still depends on a strong, unique master password.
- **Wrong-password throttle**: after five wrong master passwords, every check of that vault in the same AeroFTP process (lock screen, Settings, CLI, MCP server) waits 30 seconds, doubling up to 15 minutes; the right password ends the count. The count is kept in memory and ends with the process. It slows guesses made through AeroFTP; it does not protect a copied `vault.key`, which can be attacked offline without AeroFTP.
- **Memory dump**: Vault key is in memory while app is unlocked. Auto-lock timeout limits exposure window.
- **vault.key exfiltration**: Without the user password, the encrypted passphrase cannot be recovered.

### What We Don't Protect Against

- Keyloggers capturing the master password as it's typed
- Memory forensics on a running, unlocked application
- A compromised Tauri frontend sending credentials to a malicious endpoint

These threats are out of scope for any client-side credential manager, including OS keyrings.

---

## Recent Additions (post-v1.9.0)

| Version | Feature | Description |
|---------|---------|-------------|
| v2.2.4 | **TOTP 2FA** | Optional second factor for master password (RFC 6238). QR code setup, 6-digit verification, exponential rate limiting |
| v2.2.4 | **Remote Vault** | Open `.aerovault` files on remote servers - download, operate locally, "Save & Close" uploads back |
| v4.0.9 | **AeroVault Zip plaintext lane (`.aerozip`)** | A fast, honestly-unencrypted archive format with optional Reed-Solomon recovery parity (opt-out, `--recovery-level 0` to disable), a real measured size estimate, CLI (`aeroftp archive`) and a GUI scaffold, opened by header on double-click with the OS file-type association |
| v4.0.9 | **AeroMount read-only mount + Save-All** | Mount an unlocked Cryptomator vault, `.aerovault` or `.aerozip` as a read-only filesystem, or export its whole decrypted tree in one shot to a folder, a `.zip` or a `.aerozip`; the password is passed over stdin and never stored, and the mount auto-unmounts on lock or quit |
| v4.0.9 | **AeroVault create redesign** | Compressor-style create: a required Vault Name, mode cards with a conditional password, a result receipt, and a tabbed Home/Recent/Files shell shared by the standalone modal and the browser |
| v4.0.8 | **Change Mode (v2 <-> v3 repack)** | Re-pack an open vault between the v2 and v3 formats under a new security level, keeping the same password; available next to Change Password in the GUI and as `aeroftp vault change-mode` in the CLI |
| v4.0.5 | **AeroVault v4 (v3 + Error Correction)** | The v3 container plus a Reed-Solomon error-correction wrapper for self-healing vaults that survive bit-rot and partial corruption |
| v3.8.0 | **AeroVault v3 format** | Wrapper-stack container with content-defined chunking, per-chunk zstd compression, content-addressed chunks and a forward-compatible extension directory; see AEROVAULT-V3-SPEC.md |
| v2.9.4 | **Recent Vaults** | SQLite WAL-backed vault history with last-opened tracking and one-click reopen |
| v2.9.4 | **Folder Encryption** | Encrypt entire directories as AeroVault containers with recursive scan and progress events |
| v2.9.2 | **OS File Association** | `.aerovault` double-click open on Linux (.deb/Snap), Windows (NSIS), and macOS. Deep-link handler with single-instance forwarding |
| v1.8.0 | **AeroVault v2.1** | AES-256-GCM-SIV (RFC 8452) content encryption, Argon2id KDF (128 MiB/t=4/p=4), AES-256-KW key wrapping, AES-256-SIV filename encryption, optional ChaCha20-Poly1305 cascade mode |

---

*This document is maintained as part of AeroFTP development documentation.*
