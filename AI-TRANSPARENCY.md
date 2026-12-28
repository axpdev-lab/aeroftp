# AI Transparency Statement

> _Last updated: 2026-12-28_

## Overview

AeroFTP is designed, architected and maintained by [axpnet](https://github.com/axpnet). AI tools have been part of its development from the first release, and the way we use them has changed as the tools themselves changed: from assistance on code the developer checked line by line, to a team of AI agents that implement, review and audit under the developer's direction.

What has not changed is who decides. Every feature, design decision and architectural choice is human-driven, and so is the judgment on every review finding: whether it is valid, how serious it is, and how it gets fixed. AI accelerates the work and widens the review; it does not direct the project.

## How Our Use of AI Has Evolved

AeroFTP 1.0.0 shipped on 19 December 2025, at the start of the period in which AI coding tools went from autocomplete to agents. We adopted each step as it became reliable, and we describe each one here rather than only the current state.

| Period | How AI was used | What the developer did |
|--------|-----------------|------------------------|
| December 2025 to early 2026 | Assisted coding: AI wrote code to a detailed specification, one change at a time | Wrote every specification, reviewed every generated file line by line, committed by hand |
| Spring and summer 2026 | Delegation: agents implement whole features from a specification, maintain the 47 locales, run tests and documentation passes. Multi-agent security audits become a release gate, and from v4.1.2 (July 2026) every release also gets a pre-tag audit of each commit in the cycle | Specified the work, triaged every audit finding, decided what shipped |
| From March and April 2026 | Review platforms join the pull request flow: [Socket](https://socket.dev) reports supply-chain alerts on every pull request, and [CodeRabbit](https://www.coderabbit.ai) reviews every pull request | Answered every review thread with a fix or a written reason |
| Autumn 2026 to today | Layered review: the work of an implementing agent is reviewed by a different, more capable frontier model before it reaches a pull request; [Greptile](https://www.greptile.com) (since November 2026) reviews every pull request alongside CodeRabbit; [Snyk](https://snyk.io) monitors dependencies | Directs the team of agents, selects and classifies the findings, chooses the implementation, decides each release |

## Why AI Review Matters Now

Vulnerabilities in widely used software, operating systems included, are now found by AI agents at a pace no human review can match. That works in both directions: the same tools that find flaws for defenders find them for attackers. A project that does not review its own code with the strongest tools available leaves those findings for someone else to make first.

We use AI review for that reason. Several models review the same change, because each has its own strengths and blind spots, and a reviewer is never the model that wrote the code. In practice the difference is measurable: mistakes made by an implementing agent are routinely caught and corrected by a stronger reviewing model, then again by the pull request reviewers, before a human decides what lands.

## How AI Tools Are Used

### Code Implementation

The workflow today:

1. **Human defines the work**: feature scope, API design, data structures, security requirements, UI behavior
2. **An agent implements**: following the specification, the project conventions and the existing patterns
3. **A different model reviews**: a stronger frontier model reviews the change, and the implementing agent fixes what it finds
4. **Pull request review**: CodeRabbit and Greptile review the pull request, Socket checks the dependencies, and CI runs the full build and test suite on Linux, Windows and macOS
5. **Human decides**: the developer selects which findings are valid, classifies them, chooses how each is fixed, and directs the merge and the release

The project maintains internal specification files with strict coding guidelines, architectural decisions, dependency pins, security patterns and release procedures. These act as a living specification that constrains every agent's output to the project's standards.

### Translations (47 Languages)

AI tools made it possible for a small team to maintain 47 complete translations. The process:

- English (`en.json`) is the human-written reference
- Italian (`it.json`) is manually translated by the developer (native speaker)
- Remaining 45 languages are batch-translated by AI agents, then validated with automated scripts (`npm run i18n:validate`)
- Technical terms (FTP, SFTP, OAuth, AeroVault, AeroSync) are never translated
- Translation quality audits are performed periodically (e.g., v2.0.7 eliminated 605 silent intruder keys across 46 locales, and in 4.2.9 eleven translations were reviewed entry by entry)

### Documentation

All documentation, including the CLI Guide, Protocol Features matrix, and this transparency statement, is drafted with AI assistance under human direction. The developer defines the structure, content scope and technical accuracy requirements; agents draft, and the facts are checked against the code.

### Code Review and Security Audits

Review is layered, and every layer includes AI:

- **Before a pull request**: a frontier model different from the implementing one reviews the change
- **On every pull request**: CodeRabbit and Greptile review the code, Socket reports dependency and supply-chain alerts, and Snyk monitors the dependency tree
- **Before every release**: a multi-agent security audit of what the release introduces, a counter-audit of the fixes, and a pre-tag audit of every commit in the cycle, in independent lanes

The audits look for:

- OWASP Top 10 vulnerabilities
- Rust-specific safety issues (TOCTOU, path traversal, OOM)
- Cryptographic implementation correctness
- Dependency vulnerability assessment

Over 500 audit findings have been identified and resolved across the project's history. The developer triages every finding, decides which are valid and how severe they are, and implements or rejects fixes based on technical judgment.

### Agent Testing

AeroFTP is designed as a first-class tool for AI agents (CLI with `--json` output, vault-based credential isolation, semantic exit codes). Consequently, AI agents are also used to test the application in realistic scenarios, validating the same workflows that end users and automated agents will execute in production.

### In-Product AI (AeroAgent)

AeroFTP also ships an optional in-product AI assistant, AeroAgent, that the user drives from the desktop app with their own AI provider key. Its tools are curated and scoped by the developer, not open-ended: every action is read-only or approval-gated, credentials stay vault-isolated (the agent receives operation results, never passwords), and a backend-enforced grant system governs what it may do. v4.1.0 adds a foundation "coding loop" for local development work (workspace search, structured compiler diagnostics, git read plus stage and commit, run-checks and verify, and safe patching with automatic checkpoints); it is GUI-only and every mutating step is gated behind explicit user confirmation. AeroAgent assists the user; it does not act autonomously without consent.

## What AI Does NOT Do

- **Architecture decisions**: Protocol selection, encryption choices (AES-256-GCM-SIV, Argon2id), plugin system design, sync engine architecture, all human decisions
- **Security model**: Credential isolation, vault encryption, CSP policies, TOFU host key verification, all designed by the developer
- **Triage of findings**: Which review and audit findings are valid, how they are classified, and how each is fixed, all decided by the developer
- **Feature prioritization**: Roadmap, release scope, provider selection, all human-driven
- **User experience**: UI layout, theme system, keyboard shortcuts, modal behavior, all specified by the developer
- **Dependency choices**: Every crate and npm package is selected and pinned by the developer

## Verification

Reviewers and auditors can verify the development model by examining:

- **Pull requests**: every CodeRabbit and Greptile review thread and every Socket alert is public on its pull request, together with the fix or the written reason that settled it
- **Git history**: Every commit has a descriptive message following Conventional Commits, reflecting deliberate changes
- **SPDX headers**: Source files carry license identifiers and AI-assisted attribution headers as a project convention, but not every source file has them yet
- **Security audit trail**: the [public security evidence index](docs/security-evidence/README.md) links versioned audit reports and remediation evidence; internal working notes are not part of the public repository
- **Release notes**: each release in the [CHANGELOG](CHANGELOG.md) records its pre-tag audit and the findings fixed before the tag
- **Release trackers**: every analyzed finding, its classification and its resolving commit, per release, in [GitHub Discussions](https://github.com/axpdev-lab/aeroftp/discussions/categories/tracker)
- **Issue tracker**: Feature requests, bug reports, and design discussions reflect human decision-making

## Public Tracking of Findings

As the procedures matured, we moved the record of the work into the open. Each release has a public tracker in the [Tracker category of GitHub Discussions](https://github.com/axpdev-lab/aeroftp/discussions/categories/tracker), and every finding that is analyzed, from a user report, a review platform, an audit lane or a reviewing model, is logged there: what it is, how it was classified (a likelihood score for defects, a value score for features), its status, and the commit that resolved it. Together with the review threads on each pull request, this means nothing is triaged out of sight: a reader can follow a finding from the moment it is raised to the release that ships its fix.

## How the Work Is Divided

The team is made of frontier models from more than one vendor, and the mix changes as new models and new vendors appear. Neither the models nor the vendors are named here: a list of products dates within weeks, and naming them reads as endorsement rather than as disclosure. The review platforms are named above because their work is public on every pull request.

Each agent works in a specialized role, with written procedures (skills) for that role: how to implement to the project conventions, how to run a security audit lane, how to translate the locales, how to verify a release. The procedures grow with every release, as each mistake caught in review becomes a check the next agent runs. What matters for transparency is the kind of work each role does:

| Role | What it covers |
|------|----------------|
| Implementation | Agents writing code to a specification, refactoring, following the conventions already in the repository |
| Independent review | A different, stronger frontier model reviews what an implementing agent produced; specialized audit agents run security audits and counter-audits in independent lanes |
| Pull request review | CodeRabbit and Greptile on every pull request; Socket and Snyk on dependencies and supply chain |
| Translation | Propagating the 47 locales from the English reference |
| Documentation | Drafting and keeping documents like this one current |
| Direction | The developer: what gets built, which findings count, how they are fixed, what ships |

Using more than one model is a deliberate choice rather than a preference. A review by the same model that wrote the code repeats that model's blind spots, so review work is given to a different one, and no reviewer decides on its own findings.

## Contact

For questions about AI usage in this project, open an issue on [GitHub](https://github.com/axpdev-lab/aeroftp/issues).

---

*This statement is part of AeroFTP's commitment to transparency in AI-assisted software development.*
