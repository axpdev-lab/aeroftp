// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::sync::atomic::{AtomicU16, Ordering};

/// A `--passive-ports` range no other server of this test binary is given.
/// `serve ftp` defaults to 49 ports, the same for every server: two that pick
/// one port at once both bind it, and the second to listen drops its client's
/// control connection. The ranges lie above the ports Linux hands out itself.
pub fn own_range() -> String {
    const FIRST: u16 = 61_000;
    const PORTS: u16 = 100;
    const RANGES: u16 = 45;
    static SERVERS: AtomicU16 = AtomicU16::new(0);
    let start = FIRST + SERVERS.fetch_add(1, Ordering::Relaxed) % RANGES * PORTS;
    format!("{start}-{}", start + PORTS - 1)
}
