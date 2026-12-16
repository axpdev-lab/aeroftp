#!/usr/bin/env node
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Real-browser layout proof for ExternalUrlConfirm (long destination path).
//
//   npm run proof:url-confirm-layout
//   (= node scripts/layout-proof/external-url-confirm.mjs; CHROME_BIN overrides the browser)
//
// Serves scripts/layout-proof/external-url-confirm.html with the repo's own
// vite.config.ts (React plugin, PostCSS + Tailwind from tailwind.config.js),
// so the REAL component renders with the REAL compiled CSS. Drives headless
// Chrome over the DevTools protocol with Node's built-in WebSocket: no
// puppeteer, no new dependency. For each viewport it asserts, before and
// after scrolling the destination section to its end:
//   - the panel lies inside the viewport and its computed max-height is 80vh;
//   - the destination section really overflows and scrolls (overflow-y auto);
//   - the Cancel / Open footer is a child of the panel, outside the scroller;
//   - both buttons are fully inside the viewport and elementFromPoint at their
//     centre hits the button itself;
// then clicks both buttons with real CDP mouse events and checks the
// component answered cancel and confirm. A negative control removes the
// bound (max-height none, then 180vh) at runtime and requires the same
// checks to FAIL, proving they can. Exit 0 only when everything holds (1 on a
// failed check, 2 on a harness error); compact JSON of the measurements goes
// to stdout, one line per viewport.

import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, existsSync } from 'node:fs';
import { createServer as createNetServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const harnessPath = '/scripts/layout-proof/external-url-confirm.html';
const VIEWPORTS = [
    { width: 1280, height: 720 },
    { width: 1280, height: 500 },
    { width: 1024, height: 400 },
];

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const freePort = () => new Promise((res, rej) => {
    const srv = createNetServer();
    srv.once('error', rej);
    srv.listen(0, '127.0.0.1', () => {
        const { port } = srv.address();
        srv.close(() => res(port));
    });
});

const findChrome = () => {
    const candidates = [process.env.CHROME_BIN, '/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser'];
    const found = candidates.find((p) => p && existsSync(p));
    if (!found) throw new Error('no Chrome/Chromium found; set CHROME_BIN');
    return found;
};

/** Minimal CDP client over the browser WebSocket, flat sessions. */
class Cdp {
    constructor(ws) {
        this.ws = ws;
        this.nextId = 1;
        this.pending = new Map();
        ws.addEventListener('message', (ev) => {
            const msg = JSON.parse(typeof ev.data === 'string' ? ev.data : ev.data.toString());
            if (msg.id && this.pending.has(msg.id)) {
                const { res, rej } = this.pending.get(msg.id);
                this.pending.delete(msg.id);
                if (msg.error) rej(new Error(`${msg.error.message} (${msg.error.code})`));
                else res(msg.result);
            }
        });
    }
    static async connect(url) {
        const ws = new WebSocket(url);
        await new Promise((res, rej) => {
            ws.addEventListener('open', res, { once: true });
            ws.addEventListener('error', rej, { once: true });
        });
        return new Cdp(ws);
    }
    send(method, params = {}, sessionId) {
        const id = this.nextId++;
        const payload = { id, method, params };
        if (sessionId) payload.sessionId = sessionId;
        return new Promise((res, rej) => {
            this.pending.set(id, { res, rej });
            this.ws.send(JSON.stringify(payload));
        });
    }
    close() { this.ws.close(); }
}

// Runs in the page. Returns the measurements and the list of failed checks.
const MEASURE = `(() => {
    const vw = window.innerWidth, vh = window.innerHeight;
    const r = (el) => { const b = el.getBoundingClientRect(); return { top: +b.top.toFixed(1), bottom: +b.bottom.toFixed(1), left: +b.left.toFixed(1), right: +b.right.toFixed(1), height: +b.height.toFixed(1) }; };
    const panel = document.querySelector('[data-external-url-panel]');
    const dest = document.querySelector('[data-external-url-destination]');
    const actions = document.querySelector('[data-external-url-actions]');
    const buttons = Array.from(actions ? actions.querySelectorAll('button') : []);
    const byText = (t) => buttons.find((b) => b.textContent.trim() === t);
    const cancel = byText('Cancel'), open = byText('Open');
    const fail = [];
    if (!panel || !dest || !actions || !cancel || !open) return { fail: ['missing element'] };
    const pr = r(panel), dr = r(dest);
    const cs = getComputedStyle(panel), ds = getComputedStyle(dest);
    const btn = (el) => {
        const b = r(el);
        const cx = (b.left + b.right) / 2, cy = (b.top + b.bottom) / 2;
        const hit = document.elementFromPoint(cx, cy);
        return { rect: b, center: [+cx.toFixed(1), +cy.toFixed(1)], inViewport: b.top >= 0 && b.left >= 0 && b.bottom <= vh && b.right <= vw, hit: !!hit && el.contains(hit) };
    };
    const c = btn(cancel), o = btn(open);
    const lastValue = dest.querySelector('dl dd:last-of-type');
    const pathDd = Array.from(dest.querySelectorAll('dd')).find((d) => d.textContent.length >= 10000);
    const out = {
        viewport: [vw, vh],
        panel: { rect: pr, maxHeight: cs.maxHeight, expectedMaxHeight: (vh * 0.8).toFixed(1) + 'px' },
        destination: { rect: dr, overflowY: ds.overflowY, scrollHeight: dest.scrollHeight, clientHeight: dest.clientHeight, scrollTop: Math.round(dest.scrollTop), pathChars: pathDd ? pathDd.textContent.length : 0 },
        footer: { rect: r(actions), childOfPanel: actions.parentElement === panel, insideScroller: dest.contains(actions) },
        cancel: c, open: o,
    };
    if (pr.top < 0 || pr.bottom > vh) fail.push('panel outside viewport');
    if (Math.abs(parseFloat(cs.maxHeight) - vh * 0.8) > 0.5) fail.push('panel max-height is not 80vh (' + cs.maxHeight + ')');
    if (pr.height > vh * 0.8 + 0.5) fail.push('panel taller than 80vh');
    if (ds.overflowY !== 'auto') fail.push('destination overflow-y is ' + ds.overflowY);
    if (!(dest.scrollHeight > dest.clientHeight)) fail.push('destination does not overflow');
    if (!pathDd) fail.push('10k path not rendered in destination');
    if (!out.footer.childOfPanel || out.footer.insideScroller) fail.push('footer not a panel child outside the scroller');
    for (const [name, b] of [['cancel', c], ['open', o]]) {
        if (!b.inViewport) fail.push(name + ' outside viewport');
        if (!b.hit) fail.push(name + ' hit test failed');
        if (b.rect.top < dr.bottom - 0.5) fail.push(name + ' overlaps the scroller');
    }
    out.lastRowBottom = lastValue ? +lastValue.getBoundingClientRect().bottom.toFixed(1) : null;
    out.fail = fail;
    return out;
})()`;

const evaluate = async (cdp, sessionId, expression) => {
    const { result, exceptionDetails } = await cdp.send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true }, sessionId);
    if (exceptionDetails) throw new Error(`page exception: ${exceptionDetails.exception?.description || exceptionDetails.text}`);
    return result.value;
};

const settle = `new Promise((res) => {
    const done = () => requestAnimationFrame(() => requestAnimationFrame(() => res(true)));
    Promise.all(document.getAnimations().map((a) => a.finished.catch(() => null))).then(done);
})`;

const waitFor = async (cdp, sessionId, expression, timeoutMs = 30000) => {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
        if (await evaluate(cdp, sessionId, expression).catch(() => false)) return;
        await sleep(100);
    }
    throw new Error(`timeout waiting for: ${expression}`);
};

const click = async (cdp, sessionId, [x, y]) => {
    for (const type of ['mouseMoved', 'mousePressed', 'mouseReleased']) {
        await cdp.send('Input.dispatchMouseEvent', { type, x, y, button: type === 'mouseMoved' ? 'none' : 'left', clickCount: type === 'mouseMoved' ? 0 : 1 }, sessionId);
    }
};

async function main() {
    const { createServer } = await import('vite');
    const cacheDir = mkdtempSync(join(tmpdir(), 'aeroftp-layout-proof-vite-'));
    const profileDir = mkdtempSync(join(tmpdir(), 'aeroftp-layout-proof-chrome-'));
    const vitePort = await freePort();
    let vite, chrome, cdp;
    const cleanup = async () => {
        try { cdp?.close(); } catch { /* already closed */ }
        if (chrome && chrome.exitCode === null) {
            chrome.kill('SIGTERM');
            await new Promise((res) => { chrome.once('exit', res); setTimeout(res, 3000); });
        }
        await vite?.close().catch(() => {});
        rmSync(cacheDir, { recursive: true, force: true });
        rmSync(profileDir, { recursive: true, force: true });
    };
    try {
        // The repo's own vite.config.ts (React plugin, defines); only the port,
        // HMR and the dep cache (kept out of the shared node_modules) differ.
        vite = await createServer({
            root: repoRoot,
            configFile: join(repoRoot, 'vite.config.ts'),
            cacheDir,
            logLevel: 'error',
            clearScreen: false,
            server: { host: '127.0.0.1', port: vitePort, strictPort: true, hmr: false, watch: null },
        });
        await vite.listen();

        chrome = spawn(findChrome(), [
            '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profileDir}`,
            '--no-first-run', '--no-default-browser-check', '--disable-gpu',
            '--disable-extensions', '--disable-background-networking', 'about:blank',
        ], { stdio: ['ignore', 'ignore', 'pipe'] });
        let chromeErr = '';
        chrome.stderr.on('data', (d) => { chromeErr += d; });
        const portFile = join(profileDir, 'DevToolsActivePort');
        const t0 = Date.now();
        while (!existsSync(portFile)) {
            if (chrome.exitCode !== null || Date.now() - t0 > 20000) throw new Error(`Chrome did not start: ${chromeErr.slice(-500)}`);
            await sleep(50);
        }
        const [devPort, wsPath] = readFileSync(portFile, 'utf8').trim().split('\n');
        cdp = await Cdp.connect(`ws://127.0.0.1:${devPort}${wsPath}`);
        const version = (await cdp.send('Browser.getVersion')).product;

        const results = [];
        let allOk = true;
        const url = `http://127.0.0.1:${vitePort}${harnessPath}`;
        for (const vp of VIEWPORTS) {
            const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
            const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
            await cdp.send('Runtime.enable', {}, sessionId);
            await cdp.send('Emulation.setDeviceMetricsOverride', { width: vp.width, height: vp.height, deviceScaleFactor: 1, mobile: false }, sessionId);
            await cdp.send('Page.navigate', { url }, sessionId);
            await waitFor(cdp, sessionId, `!!document.querySelector('[data-external-url-actions] button') && document.fonts.status === 'loaded'`);
            await evaluate(cdp, sessionId, settle);

            const before = await evaluate(cdp, sessionId, MEASURE);
            await evaluate(cdp, sessionId, `(() => { const d = document.querySelector('[data-external-url-destination]'); d.scrollTop = d.scrollHeight; return true; })()`);
            await evaluate(cdp, sessionId, settle);
            const after = await evaluate(cdp, sessionId, MEASURE);
            const scrollFail = [];
            const d = after.destination;
            if (!(d.scrollTop > 0)) scrollFail.push('destination did not scroll');
            if (d.scrollTop + d.clientHeight < d.scrollHeight - 1) scrollFail.push('destination end not reached');
            if (after.lastRowBottom === null || after.lastRowBottom > d.rect.bottom + 0.5) scrollFail.push('last destination row not visible after scroll');
            for (const k of ['cancel', 'open']) {
                if (JSON.stringify(after[k].rect) !== JSON.stringify(before[k].rect)) scrollFail.push(`${k} moved on scroll`);
            }
            after.fail.push(...scrollFail);

            // Real pointer input at the measured centres, after the scroll.
            await click(cdp, sessionId, after.cancel.center);
            await click(cdp, sessionId, after.open.center);
            const events = await evaluate(cdp, sessionId, 'window.__proof.events.slice()');
            const clickFail = JSON.stringify(events) === JSON.stringify(['cancel', 'confirm']) ? [] : [`clicks answered ${JSON.stringify(events)}`];

            // Negative control: without the bound the same checks must fail.
            const negative = {};
            for (const maxHeight of ['none', '180vh']) {
                await evaluate(cdp, sessionId, `(() => { const p = document.querySelector('[data-external-url-panel]'); p.style.maxHeight = '${maxHeight}'; const d = document.querySelector('[data-external-url-destination]'); d.scrollTop = 0; return true; })()`);
                await evaluate(cdp, sessionId, settle);
                const m = await evaluate(cdp, sessionId, MEASURE);
                negative[maxHeight] = { panelHeight: m.panel.rect.height, openBottom: m.open.rect.bottom, openHit: m.open.hit, cancelHit: m.cancel.hit, fail: m.fail };
            }
            const negOk = Object.values(negative).every((n) => n.fail.some((f) => /open (outside viewport|hit test failed)/.test(f)));

            const ok = before.fail.length === 0 && after.fail.length === 0 && clickFail.length === 0 && negOk;
            allOk &&= ok;
            results.push({
                viewport: `${vp.width}x${vp.height}`, ok,
                pathChars: before.destination.pathChars,
                panel: { maxHeight: before.panel.maxHeight, expected: before.panel.expectedMaxHeight, top: before.panel.rect.top, bottom: before.panel.rect.bottom, height: before.panel.rect.height },
                destination: { overflowY: before.destination.overflowY, scrollHeight: before.destination.scrollHeight, clientHeight: before.destination.clientHeight, scrollTopBefore: before.destination.scrollTop, scrollTopAfter: after.destination.scrollTop, lastRowBottomAfter: after.lastRowBottom, scrollerBottom: after.destination.rect.bottom },
                footer: { childOfPanel: before.footer.childOfPanel, insideScroller: before.footer.insideScroller },
                before: { cancel: { rect: before.cancel.rect, inViewport: before.cancel.inViewport, hit: before.cancel.hit }, open: { rect: before.open.rect, inViewport: before.open.inViewport, hit: before.open.hit }, fail: before.fail },
                after: { cancel: { rect: after.cancel.rect, inViewport: after.cancel.inViewport, hit: after.cancel.hit }, open: { rect: after.open.rect, inViewport: after.open.inViewport, hit: after.open.hit }, fail: after.fail },
                clicks: { events, fail: clickFail },
                negativeControl: { detected: negOk, ...negative },
            });
            await cdp.send('Target.closeTarget', { targetId });
        }
        // Compact: one header line, then one JSON line per viewport.
        console.log(JSON.stringify({ proof: 'ExternalUrlConfirm long-destination layout', browser: version, ok: allOk, viewports: results.map((r) => r.viewport) }));
        for (const r of results) console.log(JSON.stringify(r));
        await cleanup();
        process.exit(allOk ? 0 : 1);
    } catch (err) {
        console.error(`layout proof error: ${err.stack || err}`);
        await cleanup();
        process.exit(2);
    }
}

main();
