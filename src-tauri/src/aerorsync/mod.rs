//! aerorsync: AeroFTP's native Rust implementation of the rsync wire
//! protocol 31. Clean-room module born as Strada C, now promoted to
//! first-class component of the Aero family.
//!
//! The Cargo feature `aerorsync` is compiled by default. Runtime dispatch
//! is gated by `settings::load_native_rsync_mode()` (default `Auto` = ON
//! since v3.8.0, with automatic fallback to the classic rsync binary on
//! soft refusals; the TOML key retains the legacy `native_rsync_enabled`
//! name for backward compatibility of persisted user settings). See
//! `README.md` for the current product status, scope, and the open
//! stock-rsync interop track.
//!
//! Useful local checks:
//!
//! ```text
//! cargo check --features aerorsync
//! cargo test  --features aerorsync --lib aerorsync
//! cargo clippy --all-targets --features aerorsync -- -D warnings
//! ```
//!
//! Y-RSC.8 retired the legacy RSNP envelope stack (SessionDriver, session,
//! planner, server, aerorsync_serve). Production dispatch is WrapperParity
//! against stock `rsync --server` only.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

pub mod acl_fs;
pub mod delta_engine;
pub mod delta_transport_impl;
pub mod engine_adapter;
pub mod engine_protocol_types;
pub mod events;
pub mod fallback_policy;
pub mod fixtures;
pub mod frame_io;
pub mod live_tests;
pub mod local_transport;
pub mod mock;
pub mod multi_entry_tests;
pub mod native_driver;
pub mod progress;
pub mod real_wire;
pub mod remote_command;
pub mod russh_session_transport;
pub mod session_state;
pub mod shell_escape;
pub mod ssh_transport;
pub mod streaming_writer;
pub mod tests;
pub mod transport;
pub mod tree_driver;
pub mod types;
pub mod xattr_fs;

pub const CURRENT_PROTOCOL_VERSION: u32 = 31;

/// A lane-3 live test that cannot run (harness down, capture key missing)
/// returns early, and libtest counts it as passed: it has no skipped state.
/// With `AERORSYNC_LANE3_REQUIRED=1`, which the lane-3 CI step sets, the
/// skip is a panic instead, so that step cannot go green without running
/// the tests it names.
#[cfg(all(test, ci_lane3))]
pub(crate) fn lane3_skip(message: std::fmt::Arguments<'_>) {
    let required = std::env::var("AERORSYNC_LANE3_REQUIRED")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    assert!(
        !required,
        "AERORSYNC_LANE3_REQUIRED is set and a lane-3 test could not run: {message}"
    );
    eprintln!("{message}");
}
