# AeroFTP Release Process

## Quick Reference

```bash
# After updating every version site (`npm run check:version-sites` must pass) and CHANGELOG.md
git add <the files the release changed>
git commit -s -m "chore(release): vX.Y.Z Description"
git push origin main
# Wait until CI on main is green on Linux, Windows AND macOS, then:
git tag -a vX.Y.Z -m "Release vX.Y.Z - Description"
git push origin vX.Y.Z
```

Never push `main` and the tag in one command: macOS builds but does not publish on a branch, so only a green run on `main` shows that the tag run can publish. The tag run builds, signs and publishes the release; AUR, SourceForge and the tracker follow (see below).

---

## Pre-Release Checklist

### Version Files (7 files - MUST be identical)

| # | File | Field | Notes |
|---|------|-------|-------|
| 1 | `package.json` | `"version": "X.Y.Z"` | Line ~4 |
| 2 | `package-lock.json` | `version` at the root **and** in `packages[""]` | **Two places.** `npm ci` does not check this field (it checks the dependency tree), so a lock left at the previous version installs cleanly and ships: v4.1.9 did. `npm run check:version-sites` is what catches it. Regenerate with the npm bundled with the Node major CI uses (Node 24; npm 11.19.0 when this was written): `npx npm@11.19.0 install --package-lock-only` |
| 3 | `src-tauri/tauri.conf.json` | `"version": "X.Y.Z"` | Line ~4 |
| 4 | `src-tauri/Cargo.toml` | `version = "X.Y.Z"` | Line ~3 |
| 5 | `src-tauri/Cargo.lock` | `name = "aeroftp"` package `version` | Re-locks on `cargo build`; commit it |
| 6 | `snap/snapcraft.yaml` | `version: 'X.Y.Z'` | Path is `snap/`, NOT root |
| 7 | `public/splash.html` | Hardcoded in `.version` div | Tauri IPC not available in splash |

> [!IMPORTANT]
> All seven are enforced by the **R10 check** in `.github/scripts/pre-push-gate.sh`, which fails the gate on any divergence. Bump them in one block rather than one at a time.

> [!IMPORTANT]
> **AUR is maintained in a separate repository**, not the in-repo `aur/` folder (that copy is stale and no longer the source of truth). The AUR `PKGBUILD` / `.SRCINFO` are bumped and pushed from that separate checkout after CI publishes the `.deb` (see Post-CI: AUR Update). Do not treat the in-repo `aur/` files as a release gate.

### Metadata & Release Notes (2 files)

| # | File | What to update |
|---|------|----------------|
| 8 | `app.aeroftp.AeroFTP.metainfo.xml` | Add new `<release version="X.Y.Z" date="YYYY-MM-DD">` with `<description>` (Ubuntu Store / GNOME Software) |
| 9 | `CHANGELOG.md` | New `## [X.Y.Z] - YYYY-MM-DD` section at top (CI extracts this for GitHub Release body) |

### Documentation (2 files)

| # | File | What to update |
|---|------|----------------|
| 10 | `SECURITY.md` | Supported Versions table when a new minor line opens (the footer uses the series form `*AeroFTP v4.3.x*` and needs no per-release bump) |
| 11 | `AGENTS.md` | Footer stamp `*AeroFTP CLI vX.Y.Z - ...*` when the CLI surface changed |

Also sweep `docs/PROTOCOL-FEATURES.md` and the relevant feature guide (`docs/CLI-GUIDE.md`, `docs/PROVIDERS.md`, etc.) when the release adds or changes user-visible behavior, and confirm `CHANGELOG.md` and `app.aeroftp.AeroFTP.metainfo.xml` describe the same set of changes.

### Pre-push Validation

```bash
# i18n
npm run i18n:sync        # Propagate new keys to all 47 languages
npm run i18n:validate    # Verify 100% coverage

# Rust (MUST pass - CI runs this exact command)
cd src-tauri && cargo clippy --all-targets --features test-seed -- -D warnings

# Frontend
npm run build
```

### Pre-tag Smoke (single entrypoint)

```bash
# One command: runs the deterministic suites (cargo test + vitest run) and the
# lab-backed #[ignore] integration lanes. Integration lanes clean-SKIP when their
# enabler is absent (no Docker fixture up / no vault creds); a SKIP never fails the
# run. Prints a PASS/SKIP/FAIL matrix to stdout. Exits non-zero only on a real FAIL.
npm run smoke
```

The deterministic PASS lines must be green before tagging. To exercise the
integration lanes too (optional, before a big release): bring the Docker fixtures up
(`src-tauri/tests/fixtures/sftp-rsync` and `.../ftp`), export the vault-backed creds
(`AEROFTP_MASTER_PASSWORD`, `AEROFTP_TEST_B2_*`), then re-run `npm run smoke`; those
lanes flip from SKIP to PASS/FAIL.

### Sync the winget fork (do this BEFORE the tag)

```bash
gh repo sync axpnet/winget-pkgs
```

`microsoft/winget-pkgs` takes hundreds of commits a day, so a fork that was current at the previous release is weeks behind by the next one. komac creates its branch from the upstream head; when the fork does not have that commit, GitHub answers with a **permissions** error that has nothing to do with permissions:

```
axpnet does not have the correct permissions to execute `CreateRef`
failed to create branch axpnet.AeroFTP-X.Y.Z-<uuid>
```

Read that message literally and you will go rotate `WINGET_TOKEN`, which changes nothing. It cost three reruns and a regenerated token at v4.1.7 before the real cause was found in [winget-releaser#319](https://github.com/vedantmgoyal9/winget-releaser/issues/319), where the action's own maintainer answers it with "update your fork manually, then re-run". One `gh repo sync` fixed it on the first attempt.

Two things that are *not* the cause, checked at v4.1.7 so nobody has to check them again: the fork was public, unarchived and carried `push`/`admin` for the account, and the classic PAT held the documented `public_repo` scope. Note that the action requires a **classic** PAT: fine-grained tokens authenticate and then fail exactly like a stale fork, which is what makes this error so easy to misread.

### Commit, Tag & Push

```bash
git add <the files the release changed>
git commit -s -m "chore(release): vX.Y.Z Short Release Title"
git push origin main
# Wait until CI on main is green on Linux, Windows AND macOS, then:
git tag -a vX.Y.Z -m "Release vX.Y.Z - Short Release Title"
git push origin vX.Y.Z
```

---

## Post-CI: AUR Update

The AUR package is `aeroftp-bin`, maintained in its own checkout (`ssh://aur@aur.archlinux.org/aeroftp-bin.git`), separate from this repo. The package installs the `.deb` payload (not the AppImage, which hit `EGL_BAD_PARAMETER` on some GPU drivers). After GitHub Actions publishes the release artifacts:

> [!IMPORTANT]
> **Always `git fetch` the AUR checkout first.** A local copy can be a release behind if a previous bump was pushed from another machine; a stale base makes the push fail non-fast-forward. Rebase the bump onto `origin/master`, never force.

### 1. Compute SHA-256 for the .deb

The PKGBUILD has **two sources and two `sha256sums`**, not three: the `.deb` and its Sigstore bundle. Only index 0 (the `.deb`) is a real hash.

```bash
curl -L -o /tmp/AeroFTP.deb \
  "https://github.com/axpdev-lab/aeroftp/releases/download/vX.Y.Z/AeroFTP_X.Y.Z_amd64.deb"
sha256sum /tmp/AeroFTP.deb
```

> [!WARNING]
> `sha256sums[1]` is **deliberately `SKIP`** and must stay that way. The Sigstore bundle is authenticated in `prepare()` by `cosign verify-blob`, pinned to the release workflow identity and the GitHub OIDC issuer, so a swapped bundle either fails cosign or attests a different artifact than the hash-pinned `.deb`. A checksum there would be redundant. This is the one place the "never leave SKIP" rule does not apply.

### 2. Update PKGBUILD and .SRCINFO (in the AUR checkout)

- Bump `pkgver=X.Y.Z` and reset `pkgrel=1`
- Replace `sha256sums[0]` with the new `.deb` hash; leave `sha256sums[1]` as `SKIP`
- Both source URLs interpolate `${pkgver}`, so they follow the bump automatically in `PKGBUILD`. `.SRCINFO` is expanded, so its two `source =` lines carry the version literally (twice each) and must be edited
- Regenerate `.SRCINFO` with `makepkg --printsrcinfo > .SRCINFO` when on Arch. Off Arch, hand-edit it to mirror the PKGBUILD exactly, then confirm no old version string survives: `grep -c '<old-version>' PKGBUILD .SRCINFO` must be `0 0`

### 3. Verify before pushing

```bash
# From this repo, pointed at the AUR checkout. Add --offline to skip the URL check.
.github/scripts/aur-preflight.sh /path/to/aeroftp-bin
```

It refuses the push when the `PKGBUILD` does not parse, when `.SRCINFO` disagrees with it on any value (sources and checksums compared one by one, expanded, not just the scalar fields), when `sha256sums[0]` is not a full 64 hex digest, when a source was left on the previous version, or when a release URL does not answer 200. Off Arch it evaluates the `PKGBUILD` so that `${pkgver}` inside a URL is compared expanded, slicing out the top level assignments first rather than sourcing the file: a preflight reads as "only checks" and must not run a package's code.

> [!TIP]
> **Install it as the pre-push hook of the AUR checkout**, once per machine, so a bad package cannot leave even in a hurry:
>
> ```bash
> ln -s /path/to/aeroftp/.github/scripts/aur-preflight.sh \
>       /path/to/aeroftp-bin/.git/hooks/pre-push
> ```
>
> `ln -s` and not `ln -sf`: if a `pre-push` hook is already there it may be doing something else, and the command should refuse rather than replace it silently. Inspect it and chain the two by hand in that case.

The check earns its place: **v3.5.2 shipped a `PKGBUILD` whose `sha256sums` array was closed after its first element**, so the file could not be sourced and `makepkg` aborted before downloading anything. Nobody could install `aeroftp-bin` for about 23 hours, until v3.5.3 replaced it, and the report came from a user rather than from us. The AUR runs no CI of any kind: what is pushed is what every user gets, on their next `yay -S`, with no gate in between. `bash -n` costs nothing and catches exactly that class of break.

The cosign identity in `prepare()` pins `refs/tags/vX.Y.Z`, so it re-pins per release; confirm the bundle's certificate really carries that tag before publishing. The preflight does not check the signature, only that the artifacts exist: `cosign verify-blob` runs at build time in `prepare()`.

### 4. Push to AUR

```bash
cd /path/to/aeroftp-bin   # the separate AUR checkout
git fetch origin && git rebase origin/master
git add PKGBUILD .SRCINFO
git commit -s -m "aeroftp-bin X.Y.Z - Short Release Title"
git push origin master
```

---

## Automated CI/CD Pipeline

### Trigger
The pipeline runs automatically when a tag matching `v*` is pushed.

### Build Matrix

| Platform | Runner | Artifacts |
|----------|--------|-----------|
| Linux | `ubuntu-22.04` (snap on `ubuntu-24.04`) | `.deb`, `.rpm`, `.AppImage`, `.snap` |
| Windows | `windows-latest` | `.msi`, `.exe` (NSIS), portable `.zip` |
| macOS | `macos-15` | `.dmg` (Apple Silicon + Intel, two builds) |

### Distribution

| Destination | Artifacts | Automation |
|-------------|-----------|------------|
| GitHub Releases | All platforms | Automatic via `softprops/action-gh-release` |
| Snap Store | `.snap` (stable channel) | Automatic via `snapcraft upload` |
| AUR | `.deb` (in `aeroftp-bin`, separate repo) | Manual post-CI (see above) |

---

## Snap Store Integration

### How It Works
1. The `ubuntu-22.04` Linux leg builds the payload and hands it to `build-snap` as an artifact
2. `build-snap` (on `ubuntu-24.04`, for LXD headroom) packages it with `snapcore/action-build@v1`
3. Two blocking gates run before anything is published (see below)
4. Uploads to Snap Store with `snapcraft upload --release=stable`
5. Users with AeroFTP installed via snap get auto-updates

### The one invariant: build host release == snap base

**The payload must be compiled on the same Ubuntu release the snap's `base:` is built
from.** `base: core22` means jammy, so the binaries must come from the `ubuntu-22.04`
leg — never from the `ubuntu-24.04` runner that packages the snap.

A snap never ships its own glibc: it comes from the base snap (core22 → GLIBC_2.35
ceiling). A payload compiled on a newer runner asks for symbols the base cannot provide
and the loader refuses it — the app installs and then dies with
`version 'GLIBC_2.38' not found`. That shipped for ~30 releases (v3.7.2 → v4.1.6,
issue #460) because nothing in CI ever ran the snap it published.

If `base:` is ever bumped (e.g. to `core24`), the payload leg must move with it —
and note that moving the Linux leg raises the glibc floor of the `.deb`/`.rpm`/
`.AppImage` too, which is a user-facing compatibility decision, not a CI convenience.

Two gates enforce this on every snap build:

| Gate | What it does | Why |
|------|--------------|-----|
| **G1** `scripts/snap-abi-check.sh` | Every ELF in the built snap must fit the glibc ceiling *derived from the base snap itself* | Deterministic, ~5 s, catches the mismatch before publishing |
| **G2** install + smoke | `snap install --dangerous`, then `aeroftp ls --help` | Proves the payload actually loads at runtime |

> [!NOTE]
> G2 deliberately uses a CLI subcommand. `aeroftp --version` is **not** a valid smoke
> test: a leading dash routes to `DispatchRoute::Gui` (which needs a display), and the
> dispatcher can answer without the payload ever being loaded.

### Keeping a published revision fresh (`snap-refresh.yml`)

The snap freezes its `stage-packages` at build time, so the published revision ages
between releases until the Snap Store mails *"contains outdated Ubuntu packages"*.
The `Snap security refresh` workflow runs weekly, compares the published revision's
`primed-stage-packages` against the live Ubuntu archive, and rebuilds **only when
something is genuinely stale**. The version string does not change — the Store just
serves a newer revision — so the in-app updater stays quiet.

It is also the on-demand rebuild path: dispatch it with `force: true` (and
`publish: true` when you mean it) to rebuild any tag with today's pipeline.

```bash
gh workflow run snap-refresh.yml -f tag=v4.1.6 -f force=true -f publish=false
node scripts/snap-stale-packages.mjs        # same audit, locally
```

### Required Secret
The workflow requires `SNAPCRAFT_STORE_CREDENTIALS` in GitHub repository secrets.

**To generate credentials:**
```bash
snapcraft login
snapcraft export-login --snaps=aeroftp --acls=package_upload credentials.txt
cat credentials.txt | base64 -w 0
```

Add the base64 output as `SNAPCRAFT_STORE_CREDENTIALS` secret in:
GitHub Repo > Settings > Secrets and variables > Actions > New repository secret

### Manual Upload (Fallback)
```bash
snapcraft login
snapcraft upload aeroftp_X.Y.Z_amd64.snap --release=stable
```

---

## Monitoring Releases

### Check Workflow Status
```bash
gh run list --limit 5
gh run watch <run-id>
gh run view <run-id> --log
```

### Verify Snap Store
```bash
snap info aeroftp
snapcraft status aeroftp
```

### Verify GitHub Release
```bash
gh release view vX.Y.Z
```

### Verify AUR
```bash
yay -Si aeroftp-bin   # Check version on AUR
```

---

## Troubleshooting

### Snap Upload Fails
1. Check if `SNAPCRAFT_STORE_CREDENTIALS` secret exists
2. Verify credentials haven't expired (re-export if needed)
3. Check Snap Store review queue for manual review requirements

### Build Fails
1. Check workflow logs: `gh run view <run-id> --log`
2. Common issues: missing apt dependencies, Rust compilation errors, TypeScript type errors

### Release Not Appearing
1. Wait for all 3 platform builds to complete
2. Check if tag was pushed: `git tag -l | grep vX.Y.Z`
3. Verify workflow ran: `gh run list`

### Past Mistakes
- **v2.1.0**: `snap/snapcraft.yaml` forgotten at `2.0.11` (path confusion with root)
- **v2.2.3**: `public/splash.html` hardcoded version missed (Tauri IPC unavailable in splash)
- **v2.6.10**: `aur/.SRCINFO` not updated alongside PKGBUILD
- **v4.1.7**: the winget fork was two weeks stale, and `CreateRef` failed with a permissions message. Diagnosed as a token problem twice before the fork was checked. Syncing the fork is now a pre-tag step above
- **v4.1.6 (caught pre-tag)**: `package-lock.json` was absent from this checklist and from the R10 gate, so the bump left it at the previous version. The local gate never runs `npm ci`, so it stayed green; CI would have failed on `npm ci` only after the tag was pushed. Both the checklist and R10 now cover it, along with `Cargo.lock` and `public/splash.html`

---

## Release Channels

| Channel | Purpose | Update Frequency |
|---------|---------|------------------|
| `stable` | Production releases | On git tags |
| `edge` | Pre-release testing | Manual uploads |
| `beta` | Public beta testing | Manual uploads |

To release to edge first:
```bash
snapcraft upload aeroftp_X.Y.Z_amd64.snap --release=edge
# After testing, promote to stable:
snapcraft release aeroftp <revision> stable
```

---

*Last updated: 2026-12-28; release reference v4.3.0*
