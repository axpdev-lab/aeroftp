// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// node --test scripts/layout-proof/cdp-client.test.mjs (part of npm run test:unit)
// The CDP client of the layout proof, against a mock socket: no browser.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Cdp } from './cdp-client.mjs';

/** A WebSocket stand-in: records what is sent, lets the test emit events. */
class MockSocket extends EventTarget {
    constructor() {
        super();
        this.sent = [];
        this.closed = false;
        this.throwOnSend = null;
    }
    send(data) {
        if (this.throwOnSend) throw this.throwOnSend;
        this.sent.push(JSON.parse(data));
    }
    close() { this.closed = true; }
    emit(type, props = {}) {
        this.dispatchEvent(Object.assign(new Event(type), props));
    }
    reply(message) { this.emit('message', { data: JSON.stringify(message) }); }
}

const settled = (promise) => promise.then((value) => ({ value }), (error) => ({ error }));

test('a command pending when the socket closes rejects, and the pending table is cleared', async () => {
    const ws = new MockSocket();
    const cdp = new Cdp(ws, { timeoutMs: 60_000 });
    const pending = settled(cdp.send('Runtime.evaluate', { expression: '1' }));
    assert.equal(cdp.pending.size, 1);
    ws.emit('close', { code: 1006 });
    const { error } = await pending;
    assert.match(error.message, /CDP socket closed \(code 1006\)/);
    assert.equal(cdp.pending.size, 0);
    // A command sent after the close rejects at once, without a frame.
    const late = await settled(cdp.send('Page.navigate', { url: 'about:blank' }));
    assert.match(late.error.message, /^Page\.navigate: CDP socket closed/);
    assert.equal(ws.sent.length, 1);
});

test('every command pending when the socket errors rejects', async () => {
    const ws = new MockSocket();
    const cdp = new Cdp(ws, { timeoutMs: 60_000 });
    const first = settled(cdp.send('A.one'));
    const second = settled(cdp.send('A.two'));
    ws.emit('error', { message: 'ECONNRESET' });
    for (const { error } of await Promise.all([first, second])) {
        assert.match(error.message, /CDP socket error: ECONNRESET/);
    }
    assert.equal(cdp.pending.size, 0);
});

test('a command the browser never answers rejects at its deadline; a late answer is ignored', async () => {
    const ws = new MockSocket();
    const cdp = new Cdp(ws, { timeoutMs: 60_000 });
    const { error } = await settled(cdp.send('Browser.getVersion', {}, undefined, { timeoutMs: 20 }));
    assert.match(error.message, /CDP Browser\.getVersion got no answer within 20 ms/);
    assert.equal(cdp.pending.size, 0);
    ws.reply({ id: ws.sent[0].id, result: { product: 'late' } });
    assert.equal(cdp.pending.size, 0);
});

test('an answer resolves its own command and a protocol error rejects it', async () => {
    const ws = new MockSocket();
    const cdp = new Cdp(ws, { timeoutMs: 60_000 });
    const ok = cdp.send('Browser.getVersion');
    const bad = settled(cdp.send('Nope.method', {}, 'session-1'));
    assert.deepEqual(ws.sent[1], { id: 2, method: 'Nope.method', params: {}, sessionId: 'session-1' });
    // Out of order, with a malformed frame and an unrelated event between.
    ws.emit('message', { data: 'not json' });
    ws.reply({ method: 'Target.attachedToTarget', params: {} });
    ws.reply({ id: 2, error: { message: 'method not found', code: -32601 } });
    ws.reply({ id: 1, result: { product: 'Chrome/1' } });
    assert.deepEqual(await ok, { product: 'Chrome/1' });
    assert.match((await bad).error.message, /method not found \(-32601\)/);
    assert.equal(cdp.pending.size, 0);
});

test('a send that throws rejects its command and leaves nothing pending', async () => {
    const ws = new MockSocket();
    ws.throwOnSend = new Error('socket not open');
    const cdp = new Cdp(ws, { timeoutMs: 60_000 });
    const { error } = await settled(cdp.send('Runtime.enable'));
    assert.equal(error.message, 'socket not open');
    assert.equal(cdp.pending.size, 0);
});
