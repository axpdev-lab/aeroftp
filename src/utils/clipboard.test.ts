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
        expect(clearNow).toContain('clear_with_gtk_fallback_and_verify(');
        const gtkHelper = clip.slice(clip.indexOf('fn clear_with_gtk_fallback_and_verify'), clip.indexOf('fn clear_secret_clipboard_now('));
        expect(gtkHelper).toContain('poll_after_gtk_release_and_clear(');
        expect(gtkHelper).toContain('gtk_release()');
        expect(gtkHelper).toContain('arboard_clear()');
        expect(gtkHelper).toContain('CLEAR_WRITE_FAILED_MSG');
        const pollHelper = clip.slice(clip.indexOf('fn poll_after_gtk_release_and_clear'), clip.indexOf('fn clear_with_gtk_fallback_and_verify'));
        expect(pollHelper).toContain('read_clipboard()');
        expect(pollHelper).toContain('clear_arboard()');
        expect(pollHelper).toContain('sleep_step()');
        expect(pollHelper).toContain('CLEAR_WRITE_FAILED_MSG');
        const notify = clip.slice(clip.indexOf('fn notify_secret_clear_failed('), clip.indexOf('fn run_secret_clear_with_retries('));
        expect(notify).toContain('.notification()');
        expect(notify).toContain('tracing::warn!');

        const lib = readFile('src-tauri/src/lib.rs');
        expect(lib).toContain('if let tauri::RunEvent::Exit =');
        expect(lib).toContain('system_clipboard::clear_pending_secret_on_exit();');
        expect(lib).toContain('cancel_secret_clipboard_clear,');
        // Accepts function item spawn_blocking(system_clipboard::cancel_pending_secret_clear)
        // as well as expression or block closure forms with optional generation arg.
        const spawnCancelForms = [
            /tokio::task::spawn_blocking\(\s*system_clipboard::cancel_pending_secret_clear\s*\)/,
            /tokio::task::spawn_blocking\(\s*move \|\|\s*system_clipboard::cancel_pending_secret_clear\([^)]*\)\s*\)/,
            /tokio::task::spawn_blocking\(\s*move \|\|\s*\{\s*system_clipboard::cancel_pending_secret_clear\([^)]*\)\s*\}\s*\)/,
        ];
        expect(lib).toMatch(/async fn cancel_secret_clipboard_clear\([^)]*\)[^{]*\{\s*tokio::task::spawn_blocking\(/);
        expect(spawnCancelForms.some(re => re.test(lib))).toBe(true);
        // Self-check regexes against both required forms explicitly.
        expect(spawnCancelForms[0].test('tokio::task::spawn_blocking(system_clipboard::cancel_pending_secret_clear)')).toBe(true);
        expect(spawnCancelForms[1].test('tokio::task::spawn_blocking(move || system_clipboard::cancel_pending_secret_clear())')).toBe(true);
        expect(spawnCancelForms[1].test('tokio::task::spawn_blocking(move || system_clipboard::cancel_pending_secret_clear(expected_generation))')).toBe(true);
        expect(spawnCancelForms[2].test('tokio::task::spawn_blocking(move || { system_clipboard::cancel_pending_secret_clear(expected_generation) })')).toBe(true);
        // restart_app clears pending secret before restarting the app.
        const restartIdx = lib.indexOf('fn restart_app(');
        const restartBody = withoutComments(lib.slice(restartIdx, lib.indexOf('\n}', restartIdx) + 2));
        expect(restartBody).toContain('system_clipboard::clear_pending_secret_on_exit()');
        expect(restartBody.indexOf('clear_pending_secret_on_exit')).toBeLessThan(restartBody.indexOf('app.restart()'));
        // Option A: should_clear_from_read never authorizes arboard clear on Unavailable.
        const sfrStart = clip.indexOf('fn should_clear_from_read(');
        const sfrBody = clip.slice(sfrStart, clip.indexOf('\n}', sfrStart) + 2);
        expect(sfrBody).toContain('ClipboardRead::Text(current) if current == secret');
        expect(sfrBody).not.toContain('Unavailable');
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
            'poll_after_gtk_release_and_clear(',
        ].map(marker => gtkBranch.indexOf(marker));
        for (let i = 0; i < order.length; i++) expect(order[i], `step ${i} present`).toBeGreaterThan(-1);
        for (let i = 1; i < order.length; i++) expect(order[i]).toBeGreaterThan(order[i - 1]);
        expect(gtkBranch).not.toContain('should_clear_after_gtk_exit_release');
        expect(pollHelper).toContain('.map(|_| true)');
        expect(pollHelper).toContain('Ok(false)');
        // Exit failure path notifies via static-only handler, never logs {err} dynamically.
        expect(exitFn).not.toContain('{err}');
        expect(exitFn).toContain('finish_exit_clear_result(result, notify_secret_clear_failed)');
        const finFn = clip.slice(clip.indexOf('fn finish_exit_clear_result('), clip.indexOf('pub fn clear_pending_secret_on_exit('));
        expect(finFn).toContain('result.is_err()');
        expect(finFn).toContain('notify()');
        expect(finFn).toContain('tracing::warn!');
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

    it('holds newer copy behind an in-flight FIFO fallback clear so newer copy is written last and never wiped', async () => {
        vi.useFakeTimers();
        let resolveRead!: (value: string) => void;
        const readPromise = new Promise<string>(res => { resolveRead = res; });
        const { webWrite } = setupWebClipboard(
            vi.fn().mockResolvedValue(undefined),
            vi.fn().mockReturnValue(readPromise),
        );
        invokeMock.mockReset().mockImplementation((cmd: string) =>
            cmd === 'cancel_secret_clipboard_clear'
                ? Promise.resolve()
                : Promise.reject(new Error(`native down: ${cmd}`)));

        await copySecret('stale-secret', 30);
        await vi.advanceTimersByTimeAsync(30_000);

        // Fallback clear is now running inside FIFO and awaiting readText.
        const newerPromise = copyText('newer-copy');
        await vi.advanceTimersByTimeAsync(0);
        // Strict FIFO: newer copy has NOT run its web write while clear is unsettled.
        expect(webWrite).not.toHaveBeenCalledWith('newer-copy');

        resolveRead('stale-secret');
        await newerPromise;
        await vi.advanceTimersByTimeAsync(0);
        await vi.advanceTimersByTimeAsync(60_000);

        // Clear settled first, newer copy wrote after and stayed on clipboard.
        expect(webWrite).toHaveBeenCalledWith('');
        const clearCallIdx = webWrite.mock.calls.findIndex(c => c[0] === '');
        expect(webWrite.mock.calls[webWrite.mock.calls.length - 1]?.[0]).toBe('newer-copy');
        expect(clearCallIdx).toBeGreaterThanOrEqual(0);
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


    it('executes concurrent copySecret and copyText invokes in strict FIFO order', async () => {
        vi.useFakeTimers();
        const webWrite = vi.fn().mockResolvedValue(undefined);
        setupWebClipboard(webWrite, vi.fn().mockResolvedValue(''));
        const order: string[] = [];
        let resolveFirst!: (v: unknown) => void;
        const firstInvoke = new Promise(res => { resolveFirst = res; });
        invokeMock.mockReset().mockImplementation((cmd: string, args?: { text?: string }) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            order.push(`${cmd}:${args?.text}`);
            if (args?.text === 'first-secret') return firstInvoke;
            return Promise.resolve();
        });

        const p1 = copySecret('first-secret', 30);
        const p2 = copyText('second-link');
        const p3 = copySecret('third-secret', 30);
        await vi.advanceTimersByTimeAsync(0);
        // Only the first job has started its native invoke; p2 and p3 are queued behind it.
        expect(order).toEqual(['copy_secret_to_clipboard:first-secret']);

        resolveFirst(1);
        await Promise.all([p1, p2, p3]);
        expect(order).toEqual([
            'copy_secret_to_clipboard:first-secret',
            'copy_to_clipboard:second-link',
            'copy_secret_to_clipboard:third-secret',
        ]);
        expect(webWrite).not.toHaveBeenCalled();
    });

    it('late-failing older copySecret web fallback never leaves secret without timer or overwrites newer copy', async () => {
        vi.useFakeTimers();
        let clipboardValue = '';
        const webWrite = vi.fn().mockImplementation(async (text: string) => { clipboardValue = text; });
        const webRead = vi.fn().mockImplementation(async () => clipboardValue);
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: webRead } });

        let rejectOld!: (e: Error) => void;
        const oldInvoke = new Promise<number>((_, rej) => { rejectOld = rej; });
        invokeMock.mockReset().mockImplementation((cmd: string, args?: { text?: string }) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            if (cmd === 'copy_secret_to_clipboard' && args?.text === 'slow-secret') return oldInvoke;
            if (cmd === 'copy_to_clipboard' && args?.text === 'newer-link') {
                clipboardValue = args.text;
                return Promise.resolve();
            }
            return Promise.resolve();
        });

        const olderSecret = copySecret('slow-secret', 30);
        const newerLink = copyText('newer-link');
        await vi.advanceTimersByTimeAsync(10_000);

        // Older native invoke fails LATE: job 1 must run web fallback + arm timer BEFORE job 2 runs.
        rejectOld(new Error('late native failure'));
        await olderSecret;
        await newerLink;

        // Newer copy ran after older fallback: clipboard has the newer link, not the old secret.
        expect(clipboardValue).toBe('newer-link');
        const secretWebIdx = webWrite.mock.calls.findIndex(c => c[0] === 'slow-secret');
        expect(secretWebIdx).toBeGreaterThanOrEqual(0);
        expect(clipboardValue).not.toBe('slow-secret');
        await vi.advanceTimersByTimeAsync(60_000);
        expect(clipboardValue).toBe('newer-link');
    });

    it('late-failing older secret fallback timer still protects secret when newer write also fails', async () => {
        vi.useFakeTimers();
        let clipboardValue = '';
        const webWrite = vi.fn().mockImplementation(async (text: string) => {
            if (text === 'failing-new-link') throw new Error('web write failed');
            clipboardValue = text;
        });
        const webRead = vi.fn().mockImplementation(async () => clipboardValue);
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: webRead } });

        let rejectOld!: (e: Error) => void;
        const oldInvoke = new Promise<number>((_, rej) => { rejectOld = rej; });
        invokeMock.mockReset().mockImplementation((cmd: string) => {
            if (cmd === 'cancel_secret_clipboard_clear') return Promise.resolve();
            if (cmd === 'copy_secret_to_clipboard') return oldInvoke;
            if (cmd === 'copy_to_clipboard') return Promise.reject(new Error('native copy failed'));
            return Promise.resolve();
        });

        const olderSecret = copySecret('protected-secret', 30);
        const newerFailing = copyText('failing-new-link');
        rejectOld(new Error('late native secret failure'));
        await olderSecret;
        await expect(newerFailing).rejects.toThrow('web write failed');

        // Older fallback timer was armed in job 1 and resumed after job 2 failed: secret still auto-clears.
        expect(clipboardValue).toBe('protected-secret');
        await vi.advanceTimersByTimeAsync(60_000);
        expect(clipboardValue).toBe('');
    });

    it('serializes fallback writeText clear inside FIFO so it settles before a newer copy begins', async () => {
        vi.useFakeTimers();
        let clipboardValue = 'fifo-secret';
        let resolveClearWrite!: () => void;
        const clearWritePending = new Promise<void>(res => { resolveClearWrite = res; });
        const webWrite = vi.fn().mockImplementation((text: string) => {
            if (text === '') return clearWritePending.then(() => { clipboardValue = ''; });
            clipboardValue = text;
            return Promise.resolve();
        });
        const webRead = vi.fn().mockImplementation(async () => clipboardValue);
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: webRead } });
        invokeMock.mockReset().mockImplementation((cmd: string) =>
            cmd === 'cancel_secret_clipboard_clear' ? Promise.resolve() : Promise.reject(new Error('native down')));

        await copySecret('fifo-secret', 30);
        await vi.advanceTimersByTimeAsync(30_000);
        // Clear job started writeText('') which is still pending: clipboard not yet cleared.
        expect(webWrite).toHaveBeenCalledWith('');

        const nextCopy = copyText('after-clear-link');
        await vi.advanceTimersByTimeAsync(10);
        // Newer write cannot start until the clear job settles.
        expect(clipboardValue).toBe('fifo-secret');

        resolveClearWrite();
        await nextCopy;
        await vi.advanceTimersByTimeAsync(60_000);
        expect(clipboardValue).toBe('after-clear-link');
    });

    it('passes expectedGeneration to cancel_secret_clipboard_clear when native returns generation, guarding newer native timer', async () => {
        const simClipboard = { text: '' };
        let rustGeneration = 0;
        const nativeTimer = { gen: 0, pending: false };
        const webWrite = vi.fn().mockImplementation(async (t: string) => { simClipboard.text = t; });
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: vi.fn(async () => simClipboard.text) } });

        invokeMock.mockReset().mockImplementation(async (cmd: string, args?: { text?: string; expectedGeneration?: number }) => {
            if (cmd === 'copy_secret_to_clipboard') {
                if (args?.text === 'web-second' || args?.text === 'web-third') {
                    throw new Error('native unavailable for fallback');
                }
                rustGeneration += 1;
                simClipboard.text = args!.text!;
                nativeTimer.gen = rustGeneration;
                nativeTimer.pending = true;
                return rustGeneration;
            }
            if (cmd === 'copy_to_clipboard') {
                throw new Error('native unavailable');
            }
            if (cmd === 'cancel_secret_clipboard_clear') {
                const exp = args?.expectedGeneration;
                if (exp === undefined || exp === rustGeneration) {
                    nativeTimer.pending = false;
                    rustGeneration += 1;
                }
                return undefined;
            }
            return undefined;
        });

        await copySecret('native-first', 30);
        // Native write failed for second copy, fallback runs with expectedGeneration=1 -> cancels gen 1 timer.
        await copySecret('web-second', 30);
        expect(invokeMock).toHaveBeenCalledWith('cancel_secret_clipboard_clear', { expectedGeneration: 1 });
        expect(nativeTimer.pending).toBe(false);
        expect(simClipboard.text).toBe('web-second');

        // Now simulate a newer native timer already at generation 10 while TS last known is 2 (stale):
        // Rust guard skips stale cancel so the newer native timer survives.
        rustGeneration = 10;
        nativeTimer.gen = 10;
        nativeTimer.pending = true;
        await copySecret('web-third', 30);
        // web fallback timer armed for web-third, and stale native cancel was refused by Rust guard:
        // the newer native timer (gen 10) was NOT cancelled.
        expect(nativeTimer.pending).toBe(true);
        expect(nativeTimer.gen).toBe(10);
        expect(simClipboard.text).toBe('web-third');
    });
});
