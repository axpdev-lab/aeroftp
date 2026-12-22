// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

let unlocks = 0;

/** Called right before each command that unlocks the vault or an account: the
 *  backend then lets the open connection write again. */
export const noteUnlock = (): void => { unlocks += 1; };

/** How many unlocks were asked for so far. A gesture that has to wait (a Start
 *  or a Retry behind a sync run) compares it with the count at its click: what
 *  was clicked before a lock does not write after the unlock. */
export const unlockCount = (): number => unlocks;
