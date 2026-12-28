# AeroFTP Documentation

> _Last updated: 2026-12-28_

Welcome to the AeroFTP documentation folder. This contains all technical documentation, compatibility audits, and guides.

---

## Table of Contents

| Document | Description |
| -------- | ----------- |
| **[RELEASE.md](./RELEASE.md)** | Complete release process and CI/CD automation |
| **[TRANSLATIONS.md](./TRANSLATIONS.md)** | Internationalization (i18n) guide for adding new languages |
| **[PROTOCOL-FEATURES.md](./PROTOCOL-FEATURES.md)** | Protocol feature comparison matrix and protocol capability notes |
| **[AEROSHARE-P2P.md](./AEROSHARE-P2P.md)** | AeroShare peer-to-peer transfer (Beta preview, v4.1.0) - end-to-end-encrypted user-to-user transfer over iroh, always-on surface, Inbox, friends |
| **[DAG-TRANSFER-ENGINE.md](./DAG-TRANSFER-ENGINE.md)** | Shaped Graph Transfer (DAG) engine - active call paths, single-file multipart, batch and sync file-level parallelism, the copy graph, the range graph, resource classes, AIMD (v4.0.0+) |
| **[UNIVERSAL-VAULT.md](./UNIVERSAL-VAULT.md)** | Universal Vault credential storage architecture, Unified Keystore, backup/restore |
| **[MULTI-USER.md](./MULTI-USER.md)** | Multi-User Account Partition - per-user encrypted vault partitions, Account Lock Screen, admin role, CLI `--user` flag (v4.0.0) |
| **[SECURITY-AUDIT-SUMMARY.md](./SECURITY-AUDIT-SUMMARY.md)** | Independent security and quality audit reports (v2.5.0 + v2.6.0 provider audit) |
| **[AEROAGENT.md](./AEROAGENT.md)** | AeroAgent AI assistant - architecture, tool catalog, safety system, CLI/MCP modes |
| **[AEROAGENT-CAPABILITIES.md](./AEROAGENT-CAPABILITIES.md)** | Current GUI built-in tool catalog, approval levels and surface boundaries |
| **[AEROAGENT-ROADMAP.md](./AEROAGENT-ROADMAP.md)** | Delivered AeroAgent 1.7 foundations and remaining 2.0 proposals |
| **[MCP-MANAGED-INSTALL.md](./MCP-MANAGED-INSTALL.md)** | MCP client managed installation, directory grants and platform isolation limits |
| **[PROVIDER-BULK-TRANSFERS.md](./PROVIDER-BULK-TRANSFERS.md)** | Proton CLI multi-file batching, path handling and measured process-launch reductions |
| **[AEROVAULT-FORMATS.md](./AEROVAULT-FORMATS.md)** | Container families, plaintext `.aerozip`, cross-open rules and current format naming |
| **[AEROVAULT-V2-SPEC.md](./AEROVAULT-V2-SPEC.md)** | AeroVault v2.2 encrypted container format - cryptography, operations, security, application integration (Recent Vaults, folder encryption, OS integration, entry lifecycle parity move/rename/copy, Tauri commands reference) |
| **[AEROVAULT-V3-SPEC.md](./AEROVAULT-V3-SPEC.md)** | AeroVault v3 (Published, shipped in v3.8.0) - chunk-then-compress pipeline (gear-CDC + zstd profiles + AES-256-GCM-SIV per chunk), BLAKE3-128 chunk id / BLAKE3-256 cipher hash, HMAC-SHA512 header, extension directory + payload region for optional embedded v4 Error Correction, plus separate detached `.aerocorrect` recovery files that must be copied alongside the unchanged container |
| **[CLI-GUIDE.md](./CLI-GUIDE.md)** | AeroFTP CLI - command guide, profiles, batch scripting, aliases, completions, agent integration |
| **[COMMUNITY-BENCHMARK.md](./COMMUNITY-BENCHMARK.md)** | Privacy-preserving community benchmark guide and report submission flow |
| **[PROVIDER-INTEGRATION-GUIDE.md](./PROVIDER-INTEGRATION-GUIDE.md)** | Provider integration reference - StorageProvider trait, auth patterns, upload/pagination/XML parsing, adding new providers |
| **[PROVIDERS.md](./PROVIDERS.md)** | Generated provider catalog: every storage company AeroFTP connects to, with HQ country, free tier and connection methods |
| **[BRIDGE-COMPATIBILITY.md](./BRIDGE-COMPATIBILITY.md)** | Profile bridge compatibility matrix: what each import/export bridge to an external tool carries, per protocol and provider |
| **[GITHUB-INTEGRATION.md](./GITHUB-INTEGRATION.md)** | GitHub integration - repositories as filesystems, Device Flow / PAT / GitHub App auth, permissions, local Push First |
| **[HOSTING-INTEGRATION.md](./HOSTING-INTEGRATION.md)** | Hosting provider guide for generating `.aeroftp` connection profiles from a control panel |
| **[HTTP-RETRY-SAFETY.md](./HTTP-RETRY-SAFETY.md)** | Which HTTP requests are retried and which ambiguous writes are never repeated, per provider |
| **[PROTOCOL-RSYNC-COMPARE.md](./PROTOCOL-RSYNC-COMPARE.md)** | AeroRsync compared with rsync, mapped to the current code |
| **[CREDENTIAL-ISOLATION.md](./CREDENTIAL-ISOLATION.md)** | How AI agents operate on remote servers through AeroFTP without seeing credentials |
| **[LLM-INTEGRATION-GUIDE.md](./LLM-INTEGRATION-GUIDE.md)** | Integration guide for LLM and AI agent developers using the AeroFTP CLI or MCP server |
| **[MCP-RECURSIVE-PATH-POLICY.md](./MCP-RECURSIVE-PATH-POLICY.md)** | Local path scope and denylist enforced by the recursive MCP tools (`aeroftp_sync_tree`, `aeroftp_check_tree`) |
| **[THREAT-MODEL.md](./THREAT-MODEL.md)** | STRIDE threat model: trust boundaries, assets, AI-specific scenarios and residual risks |
| **[security/security-report-latest.md](./security/security-report-latest.md)** | Latest self-hosted vulnerability report (cargo audit, npm audit, osv-scanner) |
| **[TESTING.md](./TESTING.md)** | How AeroFTP is tested, protocol by protocol and provider by provider, including known gaps |
| **[architecture/wrapper-stack.md](./architecture/wrapper-stack.md)** | The at-rest transformation pipeline shared by AeroVault and AeroSync |
| **[UI-TOKENS.md](./UI-TOKENS.md)** | Public CSS tokens users can override through `ui-tokens.json` |
| **[UNRAR-LICENSE.md](./UNRAR-LICENSE.md)** | License of the UnRAR code used for RAR extraction |
| **[security-evidence/README.md](./security-evidence/README.md)** | Public security evidence index and release packs |

---

## Quick Links

### Release Process
See **[RELEASE.md](./RELEASE.md)** for complete CI/CD documentation.

**Quick version:**
```bash
# Update the version in every site `npm run check:version-sites` compares (see RELEASE.md), then:
git commit -s -m "chore(release): vX.Y.Z Description"
git push origin main
# Wait until CI on main is green on Linux, Windows AND macOS, then:
git tag -a vX.Y.Z -m "Release vX.Y.Z"
git push origin vX.Y.Z
```

### Automated Distribution
| Platform | Artifacts | Auto-published to |
|----------|-----------|-------------------|
| Linux | `.deb`, `.rpm`, `.AppImage`, `.snap` | GitHub Releases |
| Windows | `.msi`, `.exe`, portable `.zip` | GitHub Releases |
| macOS | `.dmg` | GitHub Releases |

### Security Evidence
See **[security-evidence/README.md](./security-evidence/README.md)** for the public release-by-release security evidence index and template.

---

## Version Files

The files that declare the version, and the field to edit in each, are listed in [RELEASE.md](./RELEASE.md). `npm run check:version-sites` prints every site it compares and fails when any of them disagrees with `src-tauri/Cargo.toml`, so bump them in one block and run it before committing.

---

## Translations

AeroFTP supports multiple languages. See [TRANSLATIONS.md](./TRANSLATIONS.md) for:
- Adding a new language
- Translation file structure
- Contributing translations

Currently supported: **47 languages** at 100% coverage

---

## Security Audits

### v2.6.0 - Provider Security Audit (147 findings)

Post-release audit covering all 8 cloud storage providers (S3, pCloud, kDrive, Azure Blob, 4shared, Filen, Internxt, MEGA). **147 findings remediated**: URL injection, SSRF endpoint validation, path traversal, OAuth token handling, XML entity limits, E2E key derivation hardening, pagination safeguards, and more. All fixes verified via `cargo check` (0 errors).

### v2.5.0 - 6-Domain Independent Audit (86 findings)

Comprehensive 6-domain independent audit covering Security & Cryptography, Rust Code Quality, CI/CD, Documentation & OpenSSF, Performance, and Frontend Quality. All 86 findings (9 Critical, 17 High, 28 Medium, 19 Low, 13 Info) were remediated. Post-remediation composite grade: **A-**. See **[SECURITY-AUDIT-SUMMARY.md](./SECURITY-AUDIT-SUMMARY.md)** for the full report.

The **Unified Encrypted Keystore** stores all sensitive data in the AES-256-GCM encrypted vault. See [UNIVERSAL-VAULT.md](./UNIVERSAL-VAULT.md), [SECURITY.md](../SECURITY.md), and [security-evidence/README.md](./security-evidence/README.md) for full details.

## AeroVault Directory Support (v1.9.0)

AeroVault v2 encrypted containers now support **full directory hierarchies**: create nested folders inside vaults, navigate with breadcrumb UI, add files to specific directories, and recursively delete directories with all contents. Three new backend commands: `vault_v2_create_directory`, `vault_v2_delete_entries` (recursive), `vault_v2_add_files_to_dir`.

## AeroFTP CLI

Production command-line client with direct URL mode for core protocols plus vault-backed `--profile` access for saved servers and browser-authorized providers. Features structured `--json` output, glob and recursive transfers, `.aeroftp-script` batch files, `config.toml` defaults, aliases, shell completions, agent discovery, and AeroAgent orchestration. See **[CLI-GUIDE.md](./CLI-GUIDE.md)** for complete usage documentation.

## AeroAgent

AeroAgent provides a broad built-in tool catalog across local files, remote operations, archives, search, sync control, clipboard, shell execution, and persistent memory, with support for 26 AI providers. It also includes a Command Palette, plugin registry, tool execution safety system, and CLI/MCP integration paths.

## Transfer Engine (DAG)

Since v4.0.0, AeroFTP has a shared provider-agnostic DAG core. Eligible single-file transfers, batch, non-dry-run sync, same-provider copy and segmented downloads use DAG runners, with explicit provider-direct, resume and delta exceptions: batch and sync reach file-level parallelism on providers with a clone or session pool and stay serial elsewhere, and the range graph is the only production range scheduler. Cross-profile copy still uses its temp-file/provider-owned path. See **[DAG-TRANSFER-ENGINE.md](./DAG-TRANSFER-ENGINE.md)** for the call-path matrix.

## Multi-User Account Partition

Since v4.0.0, the vault can be split into per-user encrypted partitions with a boot-time Account Lock Screen, per-user profiles and settings, an opt-in admin role, and a CLI `--user` flag. Single-user installs are unchanged and migration is automatic. See **[MULTI-USER.md](./MULTI-USER.md)**.

---

- **Documentation Version**: 4.3.0
- **Last Update**: 28 December 2026

---

**Maintainer**: axpnet
**Project**: [github.com/axpdev-lab/aeroftp](https://github.com/axpdev-lab/aeroftp)
