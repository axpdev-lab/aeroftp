// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/** Settles once something starts to wait for `promise`, so a test acts when the
 *  code under test has reached that wait and not after a guessed delay. */
export const waitedOn = (promise: Promise<unknown>): Promise<void> => new Promise(reached => {
    const then = promise.then.bind(promise);
    promise.then = ((...handlers: Parameters<typeof then>) => {
        reached();
        return then(...handlers);
    }) as typeof promise.then;
});
