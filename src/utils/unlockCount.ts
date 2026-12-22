// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

let unlocks = 0;
const running = new Set<Promise<unknown>>();

/** An unlock that succeeded: the backend let the open connection write again. */
export const noteUnlock = (): void => { unlocks += 1; };

/** Runs a command that unlocks the vault or an account. Only a success counts:
 *  a refused password or code changes nothing on the connection. */
export const countUnlock = <T>(run: () => Promise<T>): Promise<T> => {
    const attempt = run().then(result => { noteUnlock(); return result; });
    running.add(attempt);
    const done = () => { running.delete(attempt); };
    attempt.then(done, done);
    return attempt;
};

/** How many unlocks succeeded so far. A gesture that has to wait (a Start or a
 *  Retry behind a sync run) compares it with the count at its click: what was
 *  clicked before a lock does not write after the unlock. */
export const unlockCount = (): number => unlocks;

/** Waits for the unlocks still running. The backend renews the target before
 *  the page hears of the success, so whoever reads the target waits for this
 *  before it compares the count. */
export const unlocksSettled = async (): Promise<void> => {
    while (running.size > 0) await Promise.allSettled([...running]);
};
