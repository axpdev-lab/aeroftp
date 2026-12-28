# Contributing to AeroFTP

> _Last updated: 2026-10-26_

First off, thank you for considering contributing to AeroFTP!

## Code of Conduct

Be respectful, inclusive, and professional. We're here to build great software together.

## Governance

How decisions are made, who reviews and merges, and how releases are cut are described in [GOVERNANCE.md](GOVERNANCE.md).

## How Can I Contribute?

### Reporting Bugs

- Use the issue tracker
- Include steps to reproduce
- Describe expected vs actual behavior
- Include screenshots if relevant

### Suggesting Features

- Check if the feature was already requested
- Describe the use case clearly
- Explain why this would be useful
- Post in [Feature Discussions](https://github.com/axpdev-lab/aeroftp/discussions/categories/feature), or follow [UI and Design Changes](#ui-and-design-changes) for interface proposals

### UI and Design Changes

Changes to how AeroFTP looks or behaves in the interface (layouts, themes, new settings, keyboard interactions, visual polish) start in the [Design Threads](https://github.com/axpdev-lab/aeroftp/discussions/categories/design-threads) category before writing code or opening a pull request. Describe what bothers you and what you propose. Screenshots or mockups are helpful; code is not required.

At this stage of the project, the maintainers handle UI implementation and integration once the design is agreed in the thread, coordinating changes across every theme and all 47 languages. The person who proposed the change is credited as co-author on the commit. Sharing use cases, design ideas and feedback is a welcome contribution in itself; you do not need to prepare code or translate the locales.

**Agreement on a design does not by itself invite a pull request.** Submit a UI or design pull request only if a maintainer explicitly invites you to do so in the thread. Otherwise, leave implementation with the maintainers and continue the design discussion there. UI pull requests opened without that invitation are closed with a link to the design discussion.

Every interface change, proposed or invited, follows the accessibility rules in the [For Contributors](ACCESSIBILITY.md#for-contributors) section of ACCESSIBILITY.md.

### Pull Requests

The steps below apply to code contributions. For UI and design proposals, follow [UI and Design Changes](#ui-and-design-changes); use these steps only if a maintainer has explicitly invited a pull request in the thread.

1. Fork the repo
2. Create a feature branch (`git checkout -b feature/amazing-feature`)
3. Make your changes
4. Run the local checks in [Development and Pre-Push Gates](#development-and-pre-push-gates)
5. Commit **with a sign-off** (`git commit -s -m 'Add amazing feature'`), see [Sign-off](#sign-off-developer-certificate-of-origin); signing the commit is optional, see [Commit Signing](#commit-signing)
6. Push (`git push origin feature/amazing-feature`)
7. Open a Pull Request

## Development and Pre-Push Gates

Owner, 2026-09-04. For a feature/fix PR, GitHub Actions is the green. Do not
also run a full local `npm run ci:pre-push` (~45 minutes of Clippy + the
complete Rust suite) on a PR branch: that duplicates CI.

`checks.yml` is not the full PR green. Clippy, Rust tests, `tsc`,
`i18n:validate`, and the security-regression suite live in `build.yml` on
Linux. Merge only when those jobs are actually green, not when Checks and
DCO alone are green.

How to drive the product from an agent (profiles, `ls` / `get` / `put`, no
credentials) is `AGENTS.md`. That file is not this gate.

### PR branches

Locally, before push, run the short set for what you touched:

- `cargo fmt --all -- --check` in `src-tauri`
- `npx tsc --noEmit` if TypeScript changed
- `npm run i18n:validate` if locales changed
- focused vitest / `cargo test --lib <filter>` for the files you touched

That is about 40 seconds. Do not start a second full Cargo/Tauri compile while
another worktree is already compiling.

### Direct `main`, release, pre-tag

Full `npm run ci:pre-push` remains required for:

- a direct push to `main` without checked PR CI
- a release or pre-tag
- CI cannot run, or the change is in a platform-specific area CI does not cover

For a clean PR merge with complete required GitHub Actions CI already green, use that CI as the merge gate. Additional local checks are required for conflict resolutions, new source edits, concrete integration concerns, CI gaps, release/pre-tag work or unavailable CI. Do not repeat Clippy or the complete local suite solely to merge the same checked revision.

Do not push while a required check is red. If a required gate cannot run, stop and
report the blocker.

## Development Setup

### Prerequisites

Core toolchain (all platforms):

- **Node.js 24+** and npm (CI builds on Node 24 LTS).
- **Rust** stable toolchain via [rustup](https://rustup.rs/) (minimum 1.93, as declared in `src-tauri/Cargo.toml`; use the toolchain pinned in `rust-toolchain.toml`).
- A **C/C++ compiler toolchain** and **Perl**: two native dependencies build
  from source. `ssh2` vendors OpenSSL (needs `perl` on `PATH`) and
  `whisper-rs-sys` vendors whisper.cpp and runs `bindgen` (needs **libclang**
  from LLVM). On most Linux/macOS setups Perl is already present; on Windows it
  is not, so it must be installed explicitly.

Platform-specific native build tools:

- **Windows**:
  - [Strawberry Perl](https://strawberryperl.com/) (fixes
    `openssl-sys ... Command 'perl' not found`).
  - [LLVM](https://github.com/llvm/llvm-project/releases) for `clang.dll` /
    `libclang.dll` (fixes `whisper-rs-sys ... Unable to find libclang`). If the
    build still cannot find it, set `LIBCLANG_PATH` to the LLVM `bin` folder
    (e.g. `C:\Program Files\LLVM\bin`).
  - Visual Studio Build Tools 2022 (MSVC, "Desktop development with C++").
  - WebView2 Runtime (preinstalled on Windows 11 and recent Windows 10).
  - The build links the static MSVC runtime (`+crt-static`), and
    `src-tauri/.cargo/config.toml` forces whisper.cpp to the static runtime too
    so the speech feature links cleanly (GitHub #344). A fresh checkout needs
    nothing extra. If you have a tree that ALREADY built whisper before this fix
    landed, run `cargo clean -p whisper-rs-sys` once after pulling, then rebuild,
    otherwise the cached dynamic-runtime objects re-trigger the `LNK2038` /
    `LNK1120` link error. As a fallback you can always build without the speech
    stack: `cargo build --no-default-features --features aerorsync`.
- **Linux** (Debian/Ubuntu):
  ```bash
  sudo apt-get install -y libwebkit2gtk-4.1-dev libappindicator3-dev \
    librsvg2-dev patchelf libfuse3-dev
  ```
  Optional (MTP / portable devices):
  ```bash
  sudo apt-get install -y libmtp-dev libmtp9t64
  ```
  `pkg-config libmtp` must succeed for the Linux libmtp backend to link. Without
  it the app still builds and runs; portable-device discovery returns an empty
  list and transfer ops report that the MTP backend is not linked. Set
  `AEROFTP_DISABLE_LIBMTP=1` to force the Null backend even when libmtp is
  installed. Runtime package `libmtp9` / `libmtp9t64` is required on end-user
  systems that use the linked backend.
- **macOS**: Xcode Command Line Tools (`xcode-select --install`).

> [!NOTE]
> First build note: `npm run tauri dev` compiles the full Rust dependency tree,
> including OpenSSL and whisper.cpp from source. The first run can take many
> minutes even on a fast CPU and looks like it has stalled. This is expected;
> let it finish. Subsequent builds are incremental and fast.

```bash
# Clone the repo
git clone https://github.com/axpdev-lab/aeroftp.git
cd aeroftp

# Install dependencies
npm install

# Run in development mode
npm run tauri dev

# Build
npm run tauri build
```

## Code Style

- Use TypeScript for frontend code
- Use Rust for backend (Tauri) code
- Follow existing code patterns
- Add comments for complex logic
- Keep functions small and focused

## Commit Messages

- Use clear, descriptive messages
- Start with a verb (Add, Fix, Update, Remove)
- Reference issues when relevant (#123)

## Sign-off (Developer Certificate of Origin)

Every commit must carry a `Signed-off-by` line. Adding one is a single flag:

```bash
git commit -s -m "fix(webdav): handle 405 on root PROPFIND"
```

which appends:

```
Signed-off-by: Your Name <your.email@example.com>
```

The name and email must match the commit author. If you forget, `git commit --amend -s --no-edit` fixes the last commit and `git rebase --signoff <base>` fixes a whole branch. A CI check enforces this on every pull request.

The sign-off certifies the [Developer Certificate of Origin](DCO) 1.1: in short, that you wrote the contribution yourself, or that you have the right to submit it under the project's licence. It is a statement about the origin of the code, not a transfer of anything: **you keep the copyright in your contribution**.

AeroFTP deliberately uses a DCO rather than a Contributor Licence Agreement. A CLA would ask you to grant rights beyond the project's licence, and that is not something this project needs from you.

## Commit Signing

Signing a commit is not the same as signing it off. The `Signed-off-by` line is a statement you make about where the code comes from; a signature lets anyone verify which key signed the commit. AeroFTP requires the first from everyone and **does not require the second from contributors**.

- **Merged pull requests are signed on `main`.** Pull requests are squash-merged, and GitHub signs the squash commit with its own key, so a merged pull request shows as Verified on `main` whether or not your branch commits were signed. If you have turned on vigilant mode on your GitHub account, it shows as Partially verified instead, because you are the commit's author and GitHub, not you, is its committer.
- **The "Enforce - Commit Signing" check is advisory.** It verifies the commits of each pull request against the policy in [`.chainguard/source.yaml`](.chainguard/source.yaml), which accepts three signers: the maintainer's GPG keys published at [github.com/axpnet.gpg](https://github.com/axpnet.gpg), gitsign keyless signatures for the maintainer's GitHub noreply identity, and GitHub's own web-flow key (which signs, for example, commits made in GitHub's web editor). A commit that matches none of them fails the check. On a pull request from a contributor it will usually fail; that does not block the merge and you do not need to do anything about it. The check is separate from GitHub's Verified badge: a commit can show as Verified on GitHub, under the conditions below, and still fail this check when its signature matches none of these three signers, as a commit signed with a contributor's own key does.
- **Maintainer commits are signed** with the GPG keys published at [github.com/axpnet.gpg](https://github.com/axpnet.gpg) (one key per workstation), or with [gitsign](https://github.com/sigstore/gitsign) keyless signatures for that account's noreply identity, the two maintainer signers the policy lists. A maintainer commit that fails the check is a signal worth investigating before merging.

If you sign your commits anyway, with a GPG or SSH key added to your GitHub account, GitHub shows them as Verified on your pull request when the signature verifies against that key; for a GPG key, the committer email must also be listed in the key and be a verified address of your account. See GitHub's guide on [signing commits](https://docs.github.com/en/authentication/managing-commit-signature-verification/signing-commits).

## Test Requirements

All pull requests should include tests for new features and bug fixes where applicable:

- **Backend (Rust)**: Add unit tests in `#[cfg(test)]` modules. Run with `cargo test` from the `src-tauri/` directory.
- **Security checks**: Run `npm run security:regression` to verify security invariants.
- **i18n**: Run `npm run i18n:validate` to ensure every translation key in the English reference (`en.json`) is present in all 46 translation locales (the tool reports `46/46`).
- **Type checking**: Run `npx tsc --noEmit` to verify TypeScript types.

Pull requests that reduce test coverage or break existing tests will not be merged.

## Response Times

- **Bug reports**: We aim to acknowledge bug reports within 7 days.
- **Security vulnerabilities**: We respond within 48 hours (see [SECURITY.md](SECURITY.md) for details).
- **Pull requests**: We aim to review pull requests within 14 days.

## Questions?

Open a discussion or reach out to the maintainers.

Thank you for contributing!
