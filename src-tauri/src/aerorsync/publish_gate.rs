// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! A question the application can answer right before a finished download takes
//! the name of the file it replaces.
//!
//! This module names no type of the application, so the answer comes through a
//! function set once. Nobody set it: every file is published.

use std::io;
use std::path::Path;
use std::sync::OnceLock;

type Gate = fn(&Path, &Path) -> io::Result<()>;

static GATE: OnceLock<Gate> = OnceLock::new();

/// Ask `gate` before each rename from now on. The first one set stays.
pub fn set(gate: Gate) {
    let _ = GATE.set(gate);
}

/// An error means that the file at `target` must stay, and that the finished one
/// at `written` must not replace it.
pub(crate) fn ask(written: &Path, target: &Path) -> io::Result<()> {
    GATE.get().map_or(Ok(()), |gate| gate(written, target))
}
