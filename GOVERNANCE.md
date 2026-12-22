# Governance

> _Last updated: 2026-12-18_

This document describes how AeroFTP is run: who decides, how changes are proposed, reviewed and released, how security reports are handled, and what happens to the project if its maintainer can no longer work on it. It describes the project as it works today, not as it might one day.

## Model

AeroFTP is a maintainer-led open-source project. It lives in the [axpdev-lab](https://github.com/axpdev-lab) GitHub organization and is licensed under [GPL-3.0](LICENSE). It has one maintainer, who has the final say on what is built, what is merged and what is released. Decisions are made in the open wherever possible: proposals, design discussions, review threads and the record of every finding are public on GitHub.

The project has no commercial owner, and no sponsor has a say in its direction. Sponsors are listed in the [README](README.md#sponsors). The desktop app is free, with no paid tier, license gating or telemetry.

## Roles

The people and what each of them looks after are listed in [TEAM.md](TEAM.md).

| Role | Who | Repository access | Responsibilities |
|------|-----|-------------------|------------------|
| Maintainer | A.P. ([@axpnet](https://github.com/axpnet)) | Admin of the repository and owner of the organization | Direction and roadmap, architecture, code review and merges, releases, security response, final decisions |
| Team member | E.K. ([@EhudKirsh](https://github.com/EhudKirsh)) | Triage | Design across the interface and the command line, quality assurance, issue triage |
| Contributor | Anyone | None needed | Bug reports, feature and design proposals, translations, pull requests |

A contributor can join the team when they have contributed consistently over time and the maintainer invites them. Repository access is granted to match the role, starting with triage; write access is given only to people who maintain code, review it and follow the security process below.

## How decisions are made

- **Bugs** are reported as [issues](https://github.com/axpdev-lab/aeroftp/issues).
- **Features** are proposed in [Feature Discussions](https://github.com/axpdev-lab/aeroftp/discussions/categories/feature).
- **Interface and design changes** start in [Design Threads](https://github.com/axpdev-lab/aeroftp/discussions/categories/design-threads), where the design is agreed before code is written, as described in [CONTRIBUTING.md](CONTRIBUTING.md#ui-and-design-changes).
- **Release scope** is tracked publicly: each release has a tracker in the [Tracker category of GitHub Discussions](https://github.com/axpdev-lab/aeroftp/discussions/categories/tracker), where every requested item and every analyzed finding is listed with its score, its status and the commit that resolved it.

The maintainer weighs the input from the community and decides. When a proposal is declined or deferred, the reason is given in the thread.

## How changes land

- Code changes land through pull requests and are squash-merged into `main`. The maintainer may commit documentation and release bookkeeping directly to `main`.
- Every commit carries a `Signed-off-by` line under the [Developer Certificate of Origin](DCO); a CI check enforces it on every pull request. Contributors keep the copyright in their contributions; the project uses no Contributor License Agreement.
- A pull request is merged only when its GitHub Actions checks are green and its review threads are settled. A code change runs the full suite (formatting, Clippy, the Rust and frontend test suites, type checking, i18n validation and the security regression suite); a documentation-only change skips the build and test jobs and runs the checks that apply to it, such as sign-off, commit signing and dependency alerts. Every pull request is reviewed by CodeRabbit and Greptile, with dependency and supply-chain alerts from Socket and Snyk; each thread is closed by a fix or by a written reason.
- The default branch is protected against deletion and force pushes. Maintainer commits are signed (GPG or gitsign), and the signing policy is published in [`.chainguard/source.yaml`](.chainguard/source.yaml).
- The use of AI in development and review is documented in [AI-TRANSPARENCY.md](AI-TRANSPARENCY.md). AI does the work it is given; the maintainer decides which findings are valid, how they are fixed and what ships.

## Releases

The maintainer decides when to release and which version number to use. Before a tag:

1. `main` is pushed, the full local gate (`npm run ci:pre-push`, which also checks that every file declaring the version agrees) passes, and CI must be green on Linux, Windows and macOS.
2. A pre-tag audit reviews every commit since the previous tag. A defect found before the tag is fixed in the release in flight.
3. Only then is the tag created. CI builds the release and publishes it to GitHub Releases; the winget and FlatPark steps run only after that upload succeeds. The Snap Store upload and the FlatPark notification are best-effort and can fail without failing the release run: a failed Snap Store upload is redone by hand from the `.snap` attached to the GitHub Release, and FlatPark picks up the release on its own schedule.

Each release is recorded in the [CHANGELOG](CHANGELOG.md), including its pre-tag audit result, and its tracker is closed when the next one opens.

## Security

Vulnerabilities are reported privately, never in public issues, through [GitHub Security Advisories](https://github.com/axpdev-lab/aeroftp/security/advisories/new) or by email to dev@aeroftp.app. The maintainer responds to a report within 48 hours; a valid report is fixed and published as an advisory, with credit to the first reporter of each unique vulnerability. Supported versions, the security architecture and the disclosure policy are in [SECURITY.md](SECURITY.md).

## Code of conduct

Everyone taking part in the project follows the [Code of Conduct](CODE_OF_CONDUCT.md). Reports go to dev@aeroftp.app, and the maintainer reviews and acts on them.

## Continuity

AeroFTP depends on one maintainer, and this section says what that means for users. The code, the full history, the issues, the discussions and the release trackers are public. Releases are built by GitHub Actions from the public workflows in this repository, so anyone can build the project the same way; only the signatures need the project's private keys. Under GPL-3.0, anyone may fork the project and continue it.

## Changes to this document

This document changes through a pull request like any other change, and it is updated when the way the project is run changes.
