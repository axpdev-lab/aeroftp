// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::sync::atomic::{AtomicU16, Ordering};

const FIRST: u16 = 61_000;
const PORTS: u16 = 100;
const RANGES: u16 = 45;

/// A `--passive-ports` range no other server of this test binary is given.
/// `serve ftp` defaults to 49 ports, the same for every server: two that pick
/// one port at once both bind it, and the second to listen drops its client's
/// control connection. The ranges lie above the ports Linux hands out itself.
pub fn own_range() -> String {
    static SERVERS: AtomicU16 = AtomicU16::new(0);
    let (start, end) = range(SERVERS.fetch_add(1, Ordering::Relaxed))
        .expect("every passive range was given to a server");
    format!("{start}-{end}")
}

/// The range of the `server`-th start, none past the last: starting over would
/// hand out a range whose server may still run.
fn range(server: u16) -> Option<(u16, u16)> {
    let start = FIRST + (server < RANGES).then_some(server)? * PORTS;
    Some((start, start + PORTS - 1))
}

#[test]
fn passive_ranges_never_repeat() {
    let ranges: Vec<_> = (0..RANGES).map(|n| range(n).unwrap()).collect();
    assert_eq!(ranges[0], (61_000, 61_099));
    assert!(ranges.windows(2).all(|pair| pair[0].1 < pair[1].0));
    assert_eq!(range(RANGES), None);
}
