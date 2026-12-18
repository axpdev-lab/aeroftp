// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Minimal Chrome DevTools protocol client over a WebSocket (flat sessions),
// for the layout proofs in this folder. Node's built-in WebSocket, no
// dependency. Every command settles: with its result, with the protocol
// error, when the socket closes or errors (every pending command is rejected
// and the table cleared), or at its own deadline when the browser never
// answers. Tested without a browser by cdp-client.test.mjs.

/** Default per-command deadline. Page loads are awaited by polling, so no
 *  single command needs longer. */
export const DEFAULT_COMMAND_TIMEOUT_MS = 30_000;

export class Cdp {
    /**
     * @param {{ send(data: string): void, close(): void, addEventListener(type: string, fn: (ev: any) => void): void }} ws
     * @param {{ timeoutMs?: number }} [options]
     */
    constructor(ws, { timeoutMs = DEFAULT_COMMAND_TIMEOUT_MS } = {}) {
        this.ws = ws;
        this.timeoutMs = timeoutMs;
        this.nextId = 1;
        /** @type {Map<number, { res: (v: any) => void, rej: (e: Error) => void, timer: ReturnType<typeof setTimeout> }>} */
        this.pending = new Map();
        /** Set once the socket closed or failed: later commands reject at once. */
        this.failure = null;
        ws.addEventListener('message', (ev) => {
            let msg;
            try {
                msg = JSON.parse(typeof ev.data === 'string' ? ev.data : ev.data.toString());
            } catch {
                return; // Not a protocol frame: the deadline still settles its command.
            }
            const entry = msg.id !== undefined ? this.pending.get(msg.id) : undefined;
            if (!entry) return;
            this.pending.delete(msg.id);
            clearTimeout(entry.timer);
            if (msg.error) entry.rej(new Error(`${msg.error.message} (${msg.error.code})`));
            else entry.res(msg.result);
        });
        ws.addEventListener('close', (ev) => {
            this.failAll(new Error(`CDP socket closed${ev?.code !== undefined ? ` (code ${ev.code})` : ''}`));
        });
        ws.addEventListener('error', (ev) => {
            this.failAll(new Error(`CDP socket error${ev?.message ? `: ${ev.message}` : ''}`));
        });
    }

    static async connect(url, options) {
        const ws = new WebSocket(url);
        await new Promise((res, rej) => {
            ws.addEventListener('open', res, { once: true });
            ws.addEventListener('error', () => rej(new Error(`CDP socket could not connect to ${url}`)), { once: true });
        });
        return new Cdp(ws, options);
    }

    /** Rejects every pending command with `error` and refuses later ones. */
    failAll(error) {
        this.failure ??= error;
        const entries = [...this.pending.values()];
        this.pending.clear();
        for (const { rej, timer } of entries) {
            clearTimeout(timer);
            rej(error);
        }
    }

    send(method, params = {}, sessionId, { timeoutMs = this.timeoutMs } = {}) {
        if (this.failure) return Promise.reject(new Error(`${method}: ${this.failure.message}`));
        const id = this.nextId++;
        const payload = { id, method, params };
        if (sessionId) payload.sessionId = sessionId;
        return new Promise((res, rej) => {
            const timer = setTimeout(() => {
                if (!this.pending.delete(id)) return;
                rej(new Error(`CDP ${method} got no answer within ${timeoutMs} ms`));
            }, timeoutMs);
            this.pending.set(id, { res, rej, timer });
            try {
                this.ws.send(JSON.stringify(payload));
            } catch (err) {
                this.pending.delete(id);
                clearTimeout(timer);
                rej(err instanceof Error ? err : new Error(String(err)));
            }
        });
    }

    close() {
        this.ws.close();
    }
}
