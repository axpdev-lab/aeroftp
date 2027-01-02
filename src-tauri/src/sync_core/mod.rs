//! Sync core: helpers shared between the `aeroftp-cli` binary and the MCP
//! server.
//!
//! Scope: pure orchestration of local/remote directory scans, tree
//! comparison, and simple sync execution. Exposes no Tauri types, no Clap
//! types, and no MCP types: so both front-ends can drive it without
//! cross-dependencies.
//!
//! The module is feature-flag friendly: it only depends on `StorageProvider`
//! plus `walkdir`, `globset`, `sha2`, `chrono`, giving a tight `cargo check
//! --lib` footprint (no extra build time).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

pub mod access;
pub mod compare;
pub mod mtime;
pub mod scan;
pub mod walk_scope;

pub use crate::sync::{
    sync_tree_core, ConflictMode, DeltaPolicy, DeltaSavingsSummary, DeltaTransferStats,
    FileOutcome, NoopProgressSink, SyncDirection, SyncError, SyncOptions, SyncPhase,
    SyncProgressSink, SyncReport,
};
pub use compare::{compare_trees, DiffEntry, DiffReport};
pub use scan::{
    saved_versions_left_out, scan_local_tree, scan_local_tree_checked, scan_remote_tree,
    scan_remote_tree_checked, LocalEntry, RemoteEntry, ScanBound, ScanBoundaries, ScanCompleteness,
    ScanOptions, SkippedLink, UnseenPath,
};
pub use walk_scope::{
    keys_under_prefix, listing_to_remove, refused_removal, refused_search, refused_transfer,
    retain_first_per_path, walk_path_key, FindWalk, FoundListing, WalkScope, WalkStep,
};
