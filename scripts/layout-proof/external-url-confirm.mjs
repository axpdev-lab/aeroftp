#!/usr/bin/env node
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Real-browser layout proof for ExternalUrlConfirm (long destination path,
// and a long contradicting S3 region).
//
//   npm run proof:url-confirm-layout
//   (= node scripts/layout-proof/external-url-confirm.mjs; CHROME_BIN overrides the browser)
//
// Serves scripts/layout-proof/external-url-confirm.html with the repo's own
// vite.config.ts (React plugin, PostCSS + Tailwind from tailwind.config.js),
// so the REAL component renders with the REAL compiled CSS. Drives headless
// Chrome over the DevTools protocol with Node's built-in WebSocket: no
// puppeteer, no new dependency (the client, cdp-client.mjs, is unit-tested
// by cdp-client.test.mjs). For each viewport it asserts, before and after
// scrolling the destination section to its end with the keyboard (Tab from
// the first control reaches the focusable destination region, PageDown
// scrolls it, End reaches its end, all real CDP key events):
//   - the panel lies inside the viewport and its computed max-height is 80vh;
//   - the destination section really overflows and scrolls (overflow-y auto);
//   - the Cancel / Open footer is a child of the panel, outside the scroller;
//   - both buttons are fully inside the viewport and elementFromPoint at their
//     centre hits the button itself;
// then clicks both buttons with real CDP mouse events and checks the
// component answered cancel and confirm. A negative control removes the
// bound (max-height none, then 180vh) at runtime and requires the same
// checks to FAIL, proving they can. The region case (`?case=region`: an S3
// link whose stated region is ~4,000 characters and contradicts its host)
// also requires the region conflict warning inside the scrolling destination,
// and its own negative control moves the warning back into the non-scrolling
// section and requires Open to fail the same checks. Exit 0 only when everything holds (1 on a
// failed check, 2 on a harness error); compact JSON of the measurements goes
// to stdout, one line per viewport.
//
// WebKitGTK leg: when Xvfb, dbus-run-session and PyGObject with WebKit2 4.1
// are installed, external-url-confirm-webkit.py repeats the keyboard checks
// in the engine the Linux app runs on, on a private Xvfb display with its own
// session bus and HOME (never the desktop session), with a negative control
// that drops the region's tabindex. Missing prerequisites are reported as
// `webkit: "skipped: ..."` in the header line, never silently.

import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, existsSync } from 'node:fs';
import { createServer as createNetServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Cdp } from './cdp-client.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const harnessPath = '/scripts/layout-proof/external-url-confirm.html';
const VIEWPORTS = [
    { width: 1280, height: 720 },
    { width: 1280, height: 500 },
    { width: 1024, height: 400 },
];
const CASES = ['path', 'region'];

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

// The region case: the conflict warning, its length and where it sits.
const REGION_WARNING = `(() => {
    const w = document.querySelector('[data-external-url-region-conflict]');
    const dest = document.querySelector('[data-external-url-destination]');
    return { shown: !!w, chars: w ? w.textContent.length : 0, insideDestination: !!w && !!dest && dest.contains(w), stated: window.__proof.regionLength };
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

// Keyboard state of the destination region, read after each key.
const KEY_STATE = `(() => {
    const d = document.querySelector('[data-external-url-destination]');
    const a = document.activeElement;
    return {
        focusedDestination: a === d,
        focused: a ? (a.getAttribute('aria-label') || a.textContent.trim().slice(0, 20) || a.tagName) : null,
        scrollTop: Math.round(d.scrollTop), maxScroll: d.scrollHeight - d.clientHeight,
    };
})()`;
const FOCUS_FIRST = `(() => { document.querySelector('[data-external-url-panel] button').focus(); return true; })()`;
const KEY_CODES = { Tab: 9, PageDown: 34, End: 35 };

// A real key press through the browser's input pipeline.
const pressKey = async (cdp, sessionId, key) => {
    const fields = { key, code: key, windowsVirtualKeyCode: KEY_CODES[key], nativeVirtualKeyCode: KEY_CODES[key] };
    await cdp.send('Input.dispatchKeyEvent', { type: 'rawKeyDown', ...fields }, sessionId);
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', ...fields }, sessionId);
};

// The key state once scrolling holds still (keyboard scrolls may animate).
const keyStateSettled = async (cdp, sessionId) => {
    let previous = null;
    for (let i = 0; i < 40; i++) {
        await sleep(100);
        const state = await evaluate(cdp, sessionId, KEY_STATE);
        if (previous && state.scrollTop === previous.scrollTop) return state;
        previous = state;
    }
    return previous;
};

const click = async (cdp, sessionId, [x, y]) => {
    for (const type of ['mouseMoved', 'mousePressed', 'mouseReleased']) {
        await cdp.send('Input.dispatchMouseEvent', { type, x, y, button: type === 'mouseMoved' ? 'none' : 'left', clickCount: type === 'mouseMoved' ? 0 : 1 }, sessionId);
    }
};

const hasCommand = (name) => spawnSync('sh', ['-c', `command -v ${name}`], { stdio: 'ignore' }).status === 0;

// The WebKitGTK keyboard leg on a private Xvfb display, own session bus and
// HOME. Returns { skipped } when a prerequisite is missing.
async function runWebKitLeg(url) {
    for (const command of ['Xvfb', 'dbus-run-session', 'python3']) {
        if (!hasCommand(command)) return { skipped: `${command} not installed` };
    }
    const gi = spawnSync('python3', ['-I', '-c', "import gi; gi.require_version('Gtk', '3.0'); gi.require_version('WebKit2', '4.1')"], { stdio: 'ignore' });
    if (gi.status !== 0) return { skipped: 'PyGObject with WebKit2 4.1 not installed' };
    let display = 90;
    while (existsSync(`/tmp/.X11-unix/X${display}`) || existsSync(`/tmp/.X${display}-lock`)) {
        if (++display > 140) return { skipped: 'no free X display number' };
    }
    const home = mkdtempSync(join(tmpdir(), 'aeroftp-layout-proof-webkit-'));
    // GLX off and -noreset: a private Xvfb with GLX can accept connections
    // and never answer on this hardware.
    const xvfb = spawn('Xvfb', [`:${display}`, '-screen', '0', '1600x1000x24', '-nolisten', 'tcp', '-noreset', '-extension', 'GLX'], { stdio: 'ignore' });
    try {
        const t0 = Date.now();
        const ready = () => existsSync(`/tmp/.X11-unix/X${display}`)
            && (!hasCommand('xdpyinfo') || spawnSync('xdpyinfo', ['-display', `:${display}`], { stdio: 'ignore', timeout: 2000 }).status === 0);
        while (!ready()) {
            if (xvfb.exitCode !== null || Date.now() - t0 > 15000) return { ok: false, error: `Xvfb :${display} did not start` };
            await sleep(100);
        }
        const env = { ...process.env, DISPLAY: `:${display}`, GDK_BACKEND: 'x11', NO_AT_BRIDGE: '1', WEBKIT_DISABLE_COMPOSITING_MODE: '1', HOME: home };
        for (const dir of ['XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'XDG_STATE_HOME']) {
            env[dir] = join(home, dir.toLowerCase());
            mkdirSync(env[dir]);
        }
        // Never the desktop session: no Wayland socket, no X authority, and
        // dbus-run-session gives the run its own session bus.
        for (const name of ['WAYLAND_DISPLAY', 'XAUTHORITY', 'DBUS_SESSION_BUS_ADDRESS', 'AT_SPI_BUS_ADDRESS']) delete env[name];
        const script = join(repoRoot, 'scripts/layout-proof/external-url-confirm-webkit.py');
        const viewports = JSON.stringify(VIEWPORTS.map((v) => [v.width, v.height]));
        const child = spawn('dbus-run-session', ['--', 'python3', '-I', script, url, viewports], { env, stdio: ['ignore', 'pipe', 'pipe'] });
        let stdout = '', stderr = '';
        child.stdout.on('data', (d) => { stdout += d; });
        child.stderr.on('data', (d) => { stderr += d; });
        const killer = setTimeout(() => child.kill('SIGKILL'), 120_000);
        await new Promise((res) => child.once('exit', res));
        clearTimeout(killer);
        const line = stdout.trim().split('\n').pop();
        try {
            return JSON.parse(line);
        } catch {
            return { ok: false, error: `WebKitGTK leg produced no result: ${stderr.trim().slice(-500)}` };
        }
    } finally {
        xvfb.kill('SIGTERM');
        await new Promise((res) => { if (xvfb.exitCode !== null) res(); else { xvfb.once('exit', res); setTimeout(res, 3000); } });
        rmSync(home, { recursive: true, force: true });
    }
}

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
        for (const proofCase of CASES) for (const vp of VIEWPORTS) {
            const caseUrl = proofCase === 'path' ? url : `${url}?case=${proofCase}`;
            const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
            const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
            await cdp.send('Runtime.enable', {}, sessionId);
            await cdp.send('Emulation.setDeviceMetricsOverride', { width: vp.width, height: vp.height, deviceScaleFactor: 1, mobile: false }, sessionId);
            await cdp.send('Page.navigate', { url: caseUrl }, sessionId);
            await waitFor(cdp, sessionId, `!!document.querySelector('[data-external-url-actions] button') && document.fonts.status === 'loaded'`);
            await evaluate(cdp, sessionId, settle);

            const before = await evaluate(cdp, sessionId, MEASURE);
            // The region case: the warning is shown, inside the scroller.
            const region = proofCase === 'region' ? await evaluate(cdp, sessionId, REGION_WARNING) : null;
            if (region && !region.insideDestination) before.fail.push('region warning not inside the destination');
            // Keyboard: Tab from the first control (the X) reaches the
            // destination region, PageDown scrolls it, End reaches its end.
            await evaluate(cdp, sessionId, FOCUS_FIRST);
            await pressKey(cdp, sessionId, 'Tab');
            const afterTab = await keyStateSettled(cdp, sessionId);
            await pressKey(cdp, sessionId, 'PageDown');
            const afterPageDown = await keyStateSettled(cdp, sessionId);
            await pressKey(cdp, sessionId, 'End');
            const afterEnd = await keyStateSettled(cdp, sessionId);
            await evaluate(cdp, sessionId, settle);
            const after = await evaluate(cdp, sessionId, MEASURE);
            const keyboardFail = [];
            if (!afterTab.focusedDestination) keyboardFail.push(`Tab from the first control reached ${JSON.stringify(afterTab.focused)}, not the destination`);
            if (!(afterPageDown.scrollTop > afterTab.scrollTop)) keyboardFail.push('PageDown did not scroll the destination');
            if (afterEnd.scrollTop < afterEnd.maxScroll - 1) keyboardFail.push('End did not reach the end of the destination');
            const scrollFail = [...keyboardFail];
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
            if (region) {
                // Back to the bound, then the warning where it used to be: in
                // the non-scrolling section above the action row.
                await evaluate(cdp, sessionId, `(() => { document.querySelector('[data-external-url-panel]').style.maxHeight = ''; const w = document.querySelector('[data-external-url-region-conflict]'); const fixed = document.querySelector('[data-external-url-actions]').previousElementSibling; fixed.prepend(w); return true; })()`);
                await evaluate(cdp, sessionId, settle);
                const m = await evaluate(cdp, sessionId, MEASURE);
                negative.warningOutsideScroller = { panelHeight: m.panel.rect.height, openBottom: m.open.rect.bottom, openHit: m.open.hit, cancelHit: m.cancel.hit, fail: m.fail };
            }
            const negOk = Object.values(negative).every((n) => n.fail.some((f) => /open (outside viewport|hit test failed)/.test(f)));

            const ok = before.fail.length === 0 && after.fail.length === 0 && clickFail.length === 0 && negOk;
            allOk &&= ok;
            results.push({
                case: proofCase, viewport: `${vp.width}x${vp.height}`, ok,
                pathChars: before.destination.pathChars,
                ...(region ? { region } : {}),
                panel: { maxHeight: before.panel.maxHeight, expected: before.panel.expectedMaxHeight, top: before.panel.rect.top, bottom: before.panel.rect.bottom, height: before.panel.rect.height },
                destination: { overflowY: before.destination.overflowY, scrollHeight: before.destination.scrollHeight, clientHeight: before.destination.clientHeight, scrollTopBefore: before.destination.scrollTop, scrollTopAfter: after.destination.scrollTop, lastRowBottomAfter: after.lastRowBottom, scrollerBottom: after.destination.rect.bottom },
                keyboard: { tabFocusedDestination: afterTab.focusedDestination, scrollTopAfterTab: afterTab.scrollTop, scrollTopAfterPageDown: afterPageDown.scrollTop, scrollTopAfterEnd: afterEnd.scrollTop, maxScroll: afterEnd.maxScroll, fail: keyboardFail },
                footer: { childOfPanel: before.footer.childOfPanel, insideScroller: before.footer.insideScroller },
                before: { cancel: { rect: before.cancel.rect, inViewport: before.cancel.inViewport, hit: before.cancel.hit }, open: { rect: before.open.rect, inViewport: before.open.inViewport, hit: before.open.hit }, fail: before.fail },
                after: { cancel: { rect: after.cancel.rect, inViewport: after.cancel.inViewport, hit: after.cancel.hit }, open: { rect: after.open.rect, inViewport: after.open.inViewport, hit: after.open.hit }, fail: after.fail },
                clicks: { events, fail: clickFail },
                negativeControl: { detected: negOk, ...negative },
            });
            await cdp.send('Target.closeTarget', { targetId });
        }
        const webkit = await runWebKitLeg(url);
        if (!webkit.skipped) allOk &&= webkit.ok;
        // Compact: one header line, then one JSON line per viewport.
        console.log(JSON.stringify({
            proof: 'ExternalUrlConfirm long-destination layout', browser: version, ok: allOk,
            viewports: results.map((r) => `${r.case} ${r.viewport}`),
            webkit: webkit.skipped ? `skipped: ${webkit.skipped}` : { engine: webkit.engine, ok: webkit.ok, error: webkit.error },
        }));
        for (const r of results) console.log(JSON.stringify({ leg: 'chromium', ...r }));
        for (const r of webkit.viewports ?? []) console.log(JSON.stringify({ leg: 'webkitgtk', ...r }));
        await cleanup();
        process.exit(allOk ? 0 : 1);
    } catch (err) {
        console.error(`layout proof error: ${err.stack || err}`);
        await cleanup();
        process.exit(2);
    }
}

main();
