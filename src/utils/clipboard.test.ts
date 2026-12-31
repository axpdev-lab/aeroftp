import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { withoutComments } from './jsxTag';
import { copySecret, copyText } from './clipboard';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

// Every source file under src, as text. Tests are left out: they may name the
// web API on purpose.
const sources = import.meta.glob(['../**/*.ts', '../**/*.tsx', '!../**/*.test.ts', '!../**/*.test.tsx'], {
    query: '?raw',
    import: 'default',
    eager: true,
}) as Record<string, string>;

// Any use of the web clipboard, read or write, in any spelling: a bound
// `navigator.clipboard`, a bracket access, a destructured `{ clipboard }`, a
// call split over lines, the Tauri clipboard plugin. Matching `.writeText(`
// on one line missed all of them, and any line that also said `copyText`
// (pre-release review of 4.2.1, L20).
const WEB_CLIPBOARD = [
    /\bnavigator\s*(?:\?\.|\.)\s*clipboard\b/g,
    /\bnavigator\s*(?:\?\.)?\s*\[\s*['"`]clipboard['"`]\s*\]/g,
    /\{[^{}]*\bclipboard\b[^{}]*\}\s*=\s*(?:(?:window|globalThis)\s*\.\s*)?navigator\b/g,
    /['"`]@tauri-apps\/plugin-clipboard-manager['"`]/g,
];

/** The lines of `text` that use the web clipboard. Comments are blanked by the
 *  shared, string-aware `withoutComments`: a comment may name the API, and a
 *  regex that hunts for `//` finds it inside a literal. Line numbers are kept. */
function webClipboardLines(text: string): number[] {
    const code = withoutComments(text);
    return WEB_CLIPBOARD.flatMap(pattern =>
        [...code.matchAll(pattern)].map(m => code.slice(0, m.index).split('\n').length),
    );
}

describe('clipboard writes', () => {
    it('reads a real source tree', () => {
        // A glob that matched nothing would make the next test pass on nothing.
        expect(Object.keys(sources).length).toBeGreaterThan(100);
    });

    // Blanking the comments of every source file took 3.4 s under a load average
    // of 26 and timed out at vitest's default 5 s under one of 21.
    it('go through copyText, never straight to navigator.clipboard', () => {
        const offenders = Object.entries(sources)
            .filter(([path]) => path !== './clipboard.ts')
            .flatMap(([path, text]) => webClipboardLines(text).map(n => `${path}:${n}`));
        expect(offenders).toEqual([]);
    }, 30_000);

    it('the web clipboard check sees every spelling it is meant to see', () => {
        // The check above passes on a clean tree, which is also what a blind
        // check does: held against each spelling it must flag, it flags it,
        // and it leaves a comment that names the API alone.
        for (const code of [
            'const c = navigator.clipboard;',
            'await navigator?.clipboard?.readText();',
            "const f = navigator['clipboard'];",
            'await navigator\n    .clipboard.writeText(t);',
            'const { clipboard } = navigator;',
            'const { clipboard: c } = window.navigator;',
            "import { writeText } from '@tauri-apps/plugin-clipboard-manager';",
            'navigator.clipboard.writeText(t); // copyText',
        ]) {
            expect(webClipboardLines(code), code).not.toEqual([]);
        }
        for (const code of [
            '// WebKitGTK rejects navigator.clipboard here',
            '/**\n * `navigator.clipboard` is only the fallback\n */',
            "const url = 'https://example.org/'; // navigator.clipboard",
        ]) {
            expect(webClipboardLines(code), code).toEqual([]);
        }
    });

    it('never call the native command directly, so a failure falls back and is reported once', () => {
        // A direct call skipped the web fallback, and a site that retried
        // through copyText after it ran the native command twice.
        const offenders = Object.entries(sources)
            .filter(([path]) => path !== './clipboard.ts')
            .flatMap(([path, text]) =>
                text
                    .split('\n')
                    .map((line, i) => ({ line, n: i + 1 }))
                    .filter(({ line }) => /\binvoke\s*(<[^>]*>)?\s*\(\s*['"](?:copy_to_clipboard|copy_secret_to_clipboard)['"]/.test(line))
                    .map(({ n }) => `${path}:${n}`),
            );
        expect(offenders).toEqual([]);
    });

    it('are one write on the native side, done when the command answers', () => {
        // A second write from a detached thread could put a copied secret back
        // after the user had replaced it.
        const read = (file: string) => readFileSync(resolve(process.cwd(), 'src-tauri/src', file), 'utf8');
        const lib = read('lib.rs');
        const start = lib.indexOf('async fn copy_to_clipboard(');
        const command = withoutComments(lib.slice(start, lib.indexOf('#[tauri::command]', start)));
        expect(command).toContain('spawn_blocking(move || system_clipboard::write_text(text))\n        .await');
        const whole = withoutComments(read('system_clipboard.rs'));
        expect(whole).not.toMatch(/thread::|\btokio::spawn\(|\.wait\(/);
        // On Linux the running app copies through GTK: a Wayland browser asks
        // for a text format that arboard announces and then refuses.
        expect(whole).toMatch(/if goes_through_gtk\(&text\) && gtk::is_initialized\(\) \{\s*match write_with_gtk\(text\)\?/);
        // Only for the active window: Wayland drops a write from the background
        // without an error, and a copied password would never be cleared.
        expect(whole).toMatch(/let not_written = if active \{\s*gtk::Clipboard::get\([^)]*\)\.set_text\(&text\);\s*None\s*\} else \{\s*Some\(text\)/);
        // A write given up on after the wait is taken back, never done later.
        expect(whole).toMatch(/recv_timeout\([\s\S]*let given_up = pending[\s\S]*\.take\(\)\s*\.is_some\(\);/);
        const split = whole.indexOf('fn write_with_arboard(');
        expect(whole.slice(0, split).match(/\bset_text\(/g)).toHaveLength(1);
        const code = whole.slice(split);
        expect(code.match(/\bset_text\(/g)).toHaveLength(1);
        // The clipboard outlives the call: on X11 the text goes with its last one.
        expect(code).toMatch(/\bstatic CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>>/);
        expect(code.match(/Clipboard::new\(\)/g)).toHaveLength(1);
        expect(code).toMatch(/Some\(clipboard\) => clipboard,\s*None => kept\.insert\(\s*arboard::Clipboard::new\(\)/);
        expect(code.match(/\*kept = None;/g)).toHaveLength(1);
        expect(code).toMatch(/if written\.is_err\(\) \{\s*\*kept = None;/);
    });

    it('initializes clipboard reads, retries failed clears, clears on exit, and has a cancel command', () => {
        const readFile = (p: string) => readFileSync(resolve(process.cwd(), p), 'utf8');
        const clip = withoutComments(readFile('src-tauri/src/system_clipboard.rs'));
        // A GTK copy leaves the kept arboard connection None: read must initialize it,
        // never early-return Unavailable without reading (which wipes newer content).
        const readFn = clip.slice(clip.indexOf('fn read_with_arboard('), clip.indexOf('fn read_clipboard_for_clear('));
        expect(readFn).toContain('with_kept_arboard(');
        expect(readFn).not.toContain('let Some(clipboard) = kept.as_mut()');
        // Delayed clear retries failed clear writes and falls back to GTK clear.
        const writer = clip.slice(clip.indexOf('pub fn write_secret_with_clear('));
        expect(writer).toContain('run_secret_clear_with_retries(');
        expect(writer).not.toMatch(/let _ = run_secret_clear_with_retries|let _ = serialized_secret_clear_check/);
        const clearNow = clip.slice(clip.indexOf('fn clear_secret_clipboard_now('), clip.indexOf('const DEFAULT_SECRET_CLEAR_SECS'));
        expect(clearNow).toContain('clear_with_gtk()');
        // User is told when retries exhaust.
        const notify = clip.slice(clip.indexOf('fn notify_secret_clear_failed('), clip.indexOf('fn run_secret_clear_with_retries('));
        expect(notify).toContain('.notification()');
        expect(notify).toContain('tracing::warn!');

        const lib = readFile('src-tauri/src/lib.rs');
        expect(lib).toContain('if let tauri::RunEvent::Exit =');
        expect(lib).toContain('system_clipboard::clear_pending_secret_on_exit();');
        expect(lib).toContain('cancel_secret_clipboard_clear,');
        expect(lib).toContain('system_clipboard::cancel_pending_secret_clear()');
        // cancel_secret_clipboard_clear must be async + spawn_blocking, never sync on GTK main thread.
        expect(lib).toMatch(/async fn cancel_secret_clipboard_clear\(\)[^{]*\{\s*tokio::task::spawn_blocking\(move \|\| system_clipboard::cancel_pending_secret_clear\(\)\)/);
        // Linux GTK-main-thread exit path: GTK3 set_text leaves clipboard.owner() None,
        // so never gate on owner(). Sequence must be GTK clear -> display sync ->
        // arboard read -> arboard clear ONLY on matching Text(secret), never blind.
        const exitFn = clip.slice(clip.indexOf('pub fn clear_pending_secret_on_exit('), clip.indexOf('pub fn write_secret_with_clear('));
        const gtkBranch = exitFn.slice(exitFn.indexOf('if gtk::is_initialized() {'), exitFn.indexOf('\n        return;\n    }'));
        expect(gtkBranch).not.toContain('clipboard.owner()');
        expect(gtkBranch).not.toContain('get_text(');
        const order = [
            'clipboard.clear();',
            'display.sync();',
            'read_with_arboard()',
            'should_clear_after_gtk_exit_release(secret, &read)',
            'write_with_arboard(String::new())?;',
        ].map(marker => gtkBranch.indexOf(marker));
        for (let i = 0; i < order.length; i++) expect(order[i], `step ${i} present`).toBeGreaterThan(-1);
        for (let i = 1; i < order.length; i++) expect(order[i]).toBeGreaterThan(order[i - 1]);
        expect(gtkBranch).toContain('return Ok(true);');
        expect(gtkBranch).toContain('Ok(false)');
        // PENDING_SECRET for a secret copy is set inside serialized_write_with_generation update closure.
        const secretWriter = clip.slice(clip.indexOf('pub fn write_secret_with_clear('));
        expect(secretWriter).toMatch(/serialized_write_with_generation\([\s\S]*Some\(PendingSecret/);
    });

    it('reach the clipboard from AeroAgent through the same native write', () => {
        const tools = readFileSync(resolve(process.cwd(), 'src-tauri/src/ai_core/system_tools.rs'), 'utf8');
        const start = tools.indexOf('pub async fn clipboard_write(');
        const code = withoutComments(tools.slice(start, tools.indexOf('pub async fn', start + 10)));
        expect(code).toContain('crate::system_clipboard::write_text(');
        expect(code).not.toContain('arboard::');
    });
});

describe('copySecret and copyText commands', () => {
    beforeEach(() => {
        invokeMock.mockReset().mockResolvedValue(undefined);
        vi.stubGlobal('navigator', { clipboard: { writeText: vi.fn().mockResolvedValue(undefined) } });
    });

    afterEach(() => {
        vi.unstubAllGlobals();
    });

    it('copySecret invokes copy_secret_to_clipboard with a 30s default', async () => {
        await copySecret('top-secret');
        expect(invokeMock).toHaveBeenCalledTimes(1);
        expect(invokeMock).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'top-secret', clearAfterSecs: 30 });
    });

    it('copySecret forwards a custom clearAfterSecs', async () => {
        await copySecret('otp-code', 45);
        expect(invokeMock).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'otp-code', clearAfterSecs: 45 });
    });

    it('copyText still invokes copy_to_clipboard without a timer argument', async () => {
        await copyText('https://example.org/share');
        expect(invokeMock).toHaveBeenCalledTimes(1);
        expect(invokeMock).toHaveBeenCalledWith('copy_to_clipboard', { text: 'https://example.org/share' });
    });

    it('copySecret falls back to the web clipboard and clears it after the delay if unchanged', async () => {
        vi.useFakeTimers();
        try {
            invokeMock.mockRejectedValueOnce(new Error('native unavailable'));
            const webWrite = vi.fn().mockResolvedValue(undefined);
            const webRead = vi.fn().mockResolvedValue('fallback-secret');
            vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: webRead } });
            await copySecret('fallback-secret', 30);
            expect(invokeMock).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'fallback-secret', clearAfterSecs: 30 });
            expect(webWrite).toHaveBeenCalledWith('fallback-secret');
            await vi.advanceTimersByTimeAsync(30_000);
            expect(webRead).toHaveBeenCalledTimes(1);
            expect(webWrite).toHaveBeenLastCalledWith('');
        } finally {
            vi.useRealTimers();
        }
    });

    it('copySecret fallback preserves newer clipboard content when replaced before timer fires', async () => {
        vi.useFakeTimers();
        try {
            invokeMock.mockRejectedValueOnce(new Error('native unavailable'));
            const webWrite = vi.fn().mockResolvedValue(undefined);
            const webRead = vi.fn().mockResolvedValue('https://example.org/other');
            vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: webRead } });
            await copySecret('fallback-secret', 30);
            await vi.advanceTimersByTimeAsync(30_000);
            expect(webWrite).toHaveBeenCalledTimes(1);
        } finally {
            vi.useRealTimers();
        }
    });

    it('copySecret rejects when both native and web paths fail', async () => {
        invokeMock.mockRejectedValueOnce(new Error('native unavailable'));
        vi.stubGlobal('navigator', {});
        await expect(copySecret('secret')).rejects.toThrow('native unavailable');
    });

    it('registers the native command and schedules the Rust secret writer', () => {
        const lib = readFileSync(resolve(process.cwd(), 'src-tauri/src/lib.rs'), 'utf8');
        expect(lib).toMatch(/async fn copy_secret_to_clipboard\(/);
        expect(lib).toContain('system_clipboard::write_secret_with_clear(text, clear_after_secs)');
        expect(lib).toMatch(/\n\s*copy_secret_to_clipboard,/);
    });
});

describe('fallback timer ownership and cross-layer superseding', () => {
    afterEach(() => {
        vi.useRealTimers();
        vi.unstubAllGlobals();
    });

    function setupWebClipboard(initialWrite = vi.fn().mockResolvedValue(undefined), initialRead = vi.fn().mockResolvedValue('')) {
        const webWrite = initialWrite;
        const webRead = initialRead;
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: webRead } });
        return { webWrite, webRead };
    }

    it('cancels a pending fallback timer when copyText writes the SAME value (not just content check)', async () => {
        vi.useFakeTimers();
        const { webWrite } = setupWebClipboard(
            vi.fn().mockResolvedValue(undefined),
            vi.fn().mockResolvedValue('same-value'),
        );
        // 1st native invoke (copy_secret) fails -> browser fallback arms timer.
        invokeMock.mockReset()
            .mockRejectedValueOnce(new Error('native unavailable'))
            .mockResolvedValue(undefined);
        await copySecret('same-value', 30);
        expect(webWrite).toHaveBeenCalledTimes(1);

        await copyText('same-value');
        await vi.advanceTimersByTimeAsync(60_000);
        expect(webWrite).not.toHaveBeenCalledWith('');
        expect(webWrite).toHaveBeenCalledTimes(1);
    });

    it('cancels a pending fallback timer on copyText web fallback even without readText', async () => {
        vi.useFakeTimers();
        const webWrite = vi.fn().mockResolvedValue(undefined);
        // No readText at all on navigator.clipboard: only timer cancellation protects the new copy.
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite } });
        invokeMock.mockReset().mockImplementation((cmd: string) =>
            cmd === 'cancel_secret_clipboard_clear'
                ? Promise.resolve()
                : Promise.reject(new Error(`native down: ${cmd}`)));
        await copySecret('fallback-secret', 30);
        await copyText('newer non-secret');
        expect(webWrite).toHaveBeenCalledWith('newer non-secret');
        await vi.advanceTimersByTimeAsync(60_000);
        expect(webWrite).not.toHaveBeenCalledWith('');
    });

    it('blocks a pending fallback timer from clearing a newer native write that commits while invoke is pending', async () => {
        vi.useFakeTimers();
        const { webWrite, webRead } = setupWebClipboard(
            vi.fn().mockResolvedValue(undefined),
            vi.fn().mockResolvedValue('old-fallback-secret'),
        );
        let resolveInvoke!: () => void;
        const invokePending = new Promise<void>(res => { resolveInvoke = res; });
        invokeMock.mockReset().mockImplementation((cmd: string) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            if (cmd === 'copy_to_clipboard') return invokePending;
            return Promise.reject(new Error(`native down: ${cmd}`));
        });

        await copySecret('old-fallback-secret', 30);
        const laterCopy = copyText('newer-native-text');
        await vi.advanceTimersByTimeAsync(30_000);
        // Timer never ran its clear check while the native write was in flight.
        expect(webRead).not.toHaveBeenCalled();
        expect(webWrite).not.toHaveBeenCalledWith('');

        resolveInvoke();
        await laterCopy;
        await vi.advanceTimersByTimeAsync(60_000);
        expect(webWrite).not.toHaveBeenCalledWith('');
    });

    it('preserves the pending fallback clear when BOTH native and browser writes fail', async () => {
        vi.useFakeTimers();
        const webWrite = vi.fn().mockImplementation((text: string) =>
            text === 'new-failing-copy' ? Promise.reject(new Error('web write failed')) : Promise.resolve());
        const webRead = vi.fn().mockResolvedValue('old-secret');
        setupWebClipboard(webWrite, webRead);
        invokeMock.mockReset().mockImplementation((cmd: string) =>
            cmd === 'cancel_secret_clipboard_clear'
                ? Promise.resolve()
                : Promise.reject(new Error('native unavailable')));

        await copySecret('old-secret', 30);
        await expect(copyText('new-failing-copy')).rejects.toThrow('web write failed');

        // Nothing new was written, so the old secret still auto-clears.
        await vi.advanceTimersByTimeAsync(30_000);
        expect(webRead).toHaveBeenCalledTimes(1);
        expect(webWrite).toHaveBeenLastCalledWith('');
    });

    it('also preserves the fallback clear when only native fails and web writeText is missing', async () => {
        vi.useFakeTimers();
        vi.stubGlobal('navigator', {});
        invokeMock.mockReset()
            .mockRejectedValueOnce(new Error('native unavailable'))
            .mockRejectedValueOnce(new Error('native still unavailable'));
        await expect(copySecret('secret', 30)).rejects.toThrow('native unavailable');
        await expect(copyText('other')).rejects.toThrow('native still unavailable');
        // No timer was armed because no secret ever reached any clipboard path.
        await vi.advanceTimersByTimeAsync(60_000);
        expect(invokeMock).toHaveBeenCalledTimes(2);
    });

    it('checks generation after an async readText resolves late, so a newer copy is never wiped', async () => {
        vi.useFakeTimers();
        let resolveRead!: (value: string) => void;
        const readPromise = new Promise<string>(res => { resolveRead = res; });
        const { webWrite } = setupWebClipboard(
            vi.fn().mockResolvedValue(undefined),
            vi.fn().mockReturnValue(readPromise),
        );
        invokeMock.mockReset()
            .mockRejectedValueOnce(new Error('native unavailable'))
            .mockResolvedValue(undefined);
        await copySecret('stale-secret', 30);
        await vi.advanceTimersByTimeAsync(30_000);

        // Newer copy completes BEFORE the old readText promise resolves.
        await copyText('newer-copy');
        await vi.advanceTimersByTimeAsync(0);
        resolveRead('stale-secret');
        await vi.advanceTimersByTimeAsync(0);

        expect(webWrite).not.toHaveBeenCalledWith('');
    });

    it('makes a successful browser fallback copy supersede any pending native timer (copyText and copySecret)', async () => {
        vi.useFakeTimers();
        const simClipboard = { text: 'native-secret' };
        let nativeTimerPending = true;
        let invokeStartedNativeTimer = false;
        const webWrite = vi.fn().mockImplementation(async (text: string) => { simClipboard.text = text; });
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: vi.fn(async () => simClipboard.text) } });

        invokeMock.mockReset().mockImplementation(async (cmd: string, args?: { text?: string }) => {
            if (cmd === 'copy_secret_to_clipboard') {
                simClipboard.text = args!.text!;
                nativeTimerPending = true;
                invokeStartedNativeTimer = true;
                return undefined;
            }
            if (cmd === 'copy_to_clipboard') {
                throw new Error('native write failed');
            }
            if (cmd === 'cancel_secret_clipboard_clear') {
                nativeTimerPending = false;
                return undefined;
            }
            throw new Error(`unexpected command ${cmd}`);
        });

        // 1. Native secret copy succeeds and starts the native timer.
        await copySecret('native-secret');
        expect(invokeStartedNativeTimer).toBe(true);
        expect(nativeTimerPending).toBe(true);

        // 2. Later copyText fails natively but succeeds via browser fallback.
        await copyText('newer-browser-link');
        expect(invokeMock).toHaveBeenCalledWith('cancel_secret_clipboard_clear');
        expect(nativeTimerPending).toBe(false);
        expect(simClipboard.text).toBe('newer-browser-link');

        // Simulate the old native timer firing later: it is no longer pending.
        const runSimNativeTimer = () => { if (nativeTimerPending) simClipboard.text = ''; };
        runSimNativeTimer();
        expect(simClipboard.text).toBe('newer-browser-link');

        // 3. Same for a copySecret that itself falls back to the browser.
        nativeTimerPending = true;
        invokeMock.mockRejectedValueOnce(new Error('native write failed 2'));
        await copySecret('newer-browser-secret');
        expect(nativeTimerPending).toBe(false);
        expect(simClipboard.text).toBe('newer-browser-secret');
        await vi.advanceTimersByTimeAsync(30_000);
    });


    it('a failed concurrent copyText that started AFTER copySecret does not block its web fallback timer', async () => {
        vi.useFakeTimers();
        const webWrite = vi.fn().mockImplementation((text: string) =>
            text === 'failed-nonsecret' ? Promise.reject(new Error('web failed')) : Promise.resolve());
        const webRead = vi.fn().mockResolvedValue('secret-from-B');
        setupWebClipboard(webWrite, webRead);

        let rejectBNative!: (e: Error) => void;
        const bNative = new Promise<void>((_, rej) => { rejectBNative = rej; });
        let rejectANative!: (e: Error) => void;
        const aNative = new Promise<void>((_, rej) => { rejectANative = rej; });

        invokeMock.mockReset().mockImplementation((cmd: string, args?: { text?: string }) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            if (cmd === 'copy_secret_to_clipboard') return bNative;
            if (cmd === 'copy_to_clipboard') return aNative;
            return Promise.resolve();
        });

        // B (secret) starts first (token 1); A (non-secret) starts second (token 2) and fails FIRST.
        const promiseB = copySecret('secret-from-B', 30);
        const promiseA = copyText('failed-nonsecret');
        await vi.advanceTimersByTimeAsync(0);
        rejectANative(new Error('native A failed'));
        await expect(promiseA).rejects.toThrow('web failed');

        // Now B finishes: its native failed but web succeeded. Its timer must still be scheduled.
        rejectBNative(new Error('native B failed'));
        await promiseB;
        await vi.advanceTimersByTimeAsync(30_000);

        expect(webRead).toHaveBeenCalled();
        expect(webWrite).toHaveBeenLastCalledWith('');
    });

    it('a failed concurrent copyText resolving AFTER web copySecret succeeded cannot cancel its timer', async () => {
        vi.useFakeTimers();
        const webWrite = vi.fn().mockImplementation((text: string) =>
            text === 'failing-A' ? Promise.reject(new Error('web A failed')) : Promise.resolve());
        const webRead = vi.fn().mockResolvedValue('secret-B');
        setupWebClipboard(webWrite, webRead);

        let rejectANative!: (e: Error) => void;
        const aNative = new Promise<void>((_, rej) => { rejectANative = rej; });
        invokeMock.mockReset().mockImplementation((cmd: string) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            if (cmd === 'copy_to_clipboard') return aNative;
            return Promise.reject(new Error('native unavailable'));
        });

        await copySecret('secret-B', 30);
        const promiseA = copyText('failing-A');
        rejectANative(new Error('native A failed'));
        await expect(promiseA).rejects.toThrow('web A failed');
        await vi.advanceTimersByTimeAsync(30_000);
        expect(webWrite).toHaveBeenLastCalledWith('');
    });

    it('an older slow copyText (token 1) completing native AFTER newer web copySecret (token 2) does not cancel its timer', async () => {
        vi.useFakeTimers();
        const webWrite = vi.fn().mockResolvedValue(undefined);
        const webRead = vi.fn().mockResolvedValue('newer-secret-B');
        setupWebClipboard(webWrite, webRead);

        let resolveA!: () => void;
        const aInvoke = new Promise<void>(res => { resolveA = res; });
        invokeMock.mockReset().mockImplementation((cmd: string, args?: { text?: string }) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            if (cmd === 'copy_secret_to_clipboard') return Promise.reject(new Error('native B failed'));
            if (cmd === 'copy_to_clipboard' && args?.text === 'older-A') return aInvoke;
            return Promise.resolve();
        });

        const promiseA = copyText('older-A'); // token 1, slow native write
        await copySecret('newer-secret-B', 30); // token 2, native fails -> web succeeds
        const cancelCallsAfterB = invokeMock.mock.calls.filter(c => c[0] === 'cancel_secret_clipboard_clear').length;

        // Older A commits and resolves AFTER B already succeeded on web.
        resolveA();
        await promiseA;
        const cancelCallsAfterA = invokeMock.mock.calls.filter(c => c[0] === 'cancel_secret_clipboard_clear').length;
        expect(cancelCallsAfterA).toBe(cancelCallsAfterB);

        await vi.advanceTimersByTimeAsync(30_000);
        expect(webRead).toHaveBeenCalledTimes(1);
        expect(webWrite).toHaveBeenLastCalledWith('');
    });

    it('an older slow copyText completing via web-nonsecret late does not cancel newer web secret timer', async () => {
        vi.useFakeTimers();
        let resolveWebA!: () => void;
        const webAWrite = new Promise<void>(res => { resolveWebA = res; });
        const webWrite = vi.fn().mockImplementation((text: string) =>
            text === 'older-web-A' ? webAWrite : Promise.resolve());
        const webRead = vi.fn().mockResolvedValue('secret-B-web');
        setupWebClipboard(webWrite, webRead);

        invokeMock.mockReset().mockImplementation((cmd: string) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            return Promise.reject(new Error('native unavailable'));
        });

        const promiseA = copyText('older-web-A'); // token 1: native rejects, web write pending
        await vi.advanceTimersByTimeAsync(0);
        await copySecret('secret-B-web', 30); // token 2: web secret succeeded, timer armed
        const cancelsBeforeA = invokeMock.mock.calls.filter(c => c[0] === 'cancel_secret_clipboard_clear').length;

        resolveWebA(); // A finishes web-nonsecret LATE
        await promiseA;
        expect(invokeMock.mock.calls.filter(c => c[0] === 'cancel_secret_clipboard_clear').length).toBe(cancelsBeforeA);

        await vi.advanceTimersByTimeAsync(30_000);
        expect(webWrite).toHaveBeenLastCalledWith('');
    });
});
