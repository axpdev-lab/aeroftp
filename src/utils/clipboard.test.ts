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
                    .filter(({ line }) => /\binvoke\s*(<[^>]*>)?\s*\(\s*['"](?:copy_to_clipboard|copy_secret_to_clipboard|track_secret_clipboard)['"]/.test(line))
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
        expect(whole).not.toMatch(/thread::(?!sleep\()|\btokio::spawn\(|\.wait\(/);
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

    it('initializes clipboard reads, runs Rust-owned timers and exit/restart clears, and registers track command', () => {
        const readFile = (p: string) => readFileSync(resolve(process.cwd(), p), 'utf8');
        const clip = withoutComments(readFile('src-tauri/src/system_clipboard.rs'));
        const readFn = clip.slice(clip.indexOf('fn read_with_arboard('), clip.indexOf('fn read_clipboard_for_clear('));
        expect(readFn).toContain('with_kept_arboard(');
        expect(readFn).not.toContain('let Some(clipboard) = kept.as_mut()');

        // Shared timer helper used by BOTH write_secret_with_clear and track_secret_clipboard.
        const armStart = clip.indexOf('fn arm_secret_clear_timer(');
        const armFn = clip.slice(armStart, clip.indexOf('pub fn write_secret_with_clear(', armStart));
        expect(armFn).toContain('run_secret_clear_with_retries(');
        expect(armFn).not.toMatch(/let _ = run_secret_clear_with_retries|let _ = serialized_secret_clear_check/);
        const writer = clip.slice(clip.indexOf('pub fn write_secret_with_clear('), clip.indexOf('fn register_tracked_secret('));
        expect(writer).toContain('arm_secret_clear_timer(');
        expect(writer).toMatch(/serialized_write_with_generation\([\s\S]*Some\(PendingSecret/);
        const trackStart = clip.indexOf('pub fn track_secret_clipboard(');
        const trackFn = clip.slice(trackStart, clip.indexOf('#[cfg(test)]', trackStart));
        expect(trackFn).toContain('register_tracked_secret(');
        expect(trackFn).toContain('arm_secret_clear_timer(');
        expect(trackFn).not.toContain('write_text'); // writes NOTHING to the clipboard
        expect(trackFn).not.toContain('tracing'); // never logs text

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
        expect(pollHelper).toContain('.map(|_| true)');
        expect(pollHelper).toContain('Ok(false)');

        // Option A: should_clear_from_read never authorizes arboard clear on Unavailable.
        const sfrStart = clip.indexOf('fn should_clear_from_read(');
        const sfrBody = clip.slice(sfrStart, clip.indexOf('\n}', sfrStart) + 2);
        expect(sfrBody).toContain('ClipboardRead::Text(current) if is_copied_secret(secret, current)');
        expect(sfrBody).not.toContain('Unavailable');

        // Exit clear reads generation after take via closure, no dynamic {err}.
        const exitTakeStart = clip.indexOf('fn run_exit_secret_clear');
        const exitTakeFn = clip.slice(exitTakeStart, clip.indexOf('fn should_report_unverified_on_exit', exitTakeStart));
        expect(exitTakeFn.indexOf('.take()')).toBeLessThan(exitTakeFn.indexOf('current_generation()'));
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
        expect(exitFn).not.toContain('{err}');
        expect(exitFn.indexOf('wait_for_copy_in_progress(')).toBeGreaterThan(-1);
        expect(exitFn.indexOf('wait_for_copy_in_progress(')).toBeLessThan(exitFn.indexOf('run_exit_secret_clear('));
        expect(exitFn).toContain('finish_exit_clear_result(result, notify_secret_clear_failed)');
        const finFn = clip.slice(clip.indexOf('fn finish_exit_clear_result('), clip.indexOf('pub fn clear_pending_secret_on_exit('));
        expect(finFn).toContain('result.is_err()');
        expect(finFn).toContain('notify()');
        expect(finFn).toContain('tracing::warn!');

        const notify = clip.slice(clip.indexOf('fn notify_secret_clear_failed('), clip.indexOf('fn run_secret_clear_with_retries('));
        expect(notify).toContain('.notification()');
        expect(notify).toContain('tracing::warn!');
        expect(notify).not.toContain('.emit(');

        const lib = readFile('src-tauri/src/lib.rs');
        expect(lib).toContain('if let tauri::RunEvent::Exit =');
        expect(lib).toContain('system_clipboard::clear_pending_secret_on_exit();');
        expect(lib).toContain('cancel_secret_clipboard_clear,');
        expect(lib).toContain('track_secret_clipboard,');
        const cancelCmdStart = lib.indexOf('async fn cancel_secret_clipboard_clear(');
        const cancelCmd = withoutComments(lib.slice(cancelCmdStart, lib.indexOf('#[tauri::command]', cancelCmdStart)));
        expect(cancelCmd).toContain('tokio::task::spawn_blocking');
        const trackCmdStart = lib.indexOf('async fn track_secret_clipboard(');
        const trackCmd = withoutComments(lib.slice(trackCmdStart, lib.indexOf('#[tauri::command]', trackCmdStart)));
        expect(trackCmd).toContain('tokio::task::spawn_blocking');
        expect(trackCmd).toContain('system_clipboard::track_secret_clipboard(text, clear_after_secs)');
        const restartIdx = lib.indexOf('fn restart_app(');
        const restartBody = withoutComments(lib.slice(restartIdx, lib.indexOf('\n}', restartIdx) + 2));
        expect(restartBody).toContain('system_clipboard::clear_pending_secret_on_exit()');
        expect(restartBody.indexOf('clear_pending_secret_on_exit')).toBeLessThan(restartBody.indexOf('app.restart()'));
    });

    it('keeps zero JavaScript secret timer machinery in clipboard.ts (Rust owns all timers)', () => {
        const raw = readFileSync(resolve(process.cwd(), 'src/utils/clipboard.ts'), 'utf8');
        const ts = withoutComments(raw);
        expect(ts).not.toContain('setTimeout');
        expect(ts).not.toContain('readText');
        expect(ts).not.toContain('PendingFallbackClear');
        expect(ts).not.toContain('fallbackPending');
        expect(ts).toContain('clipboardOpQueue'); // FIFO queue preserved
    });

    it('reach the clipboard from AeroAgent through the same native write', () => {
        const tools = readFileSync(resolve(process.cwd(), 'src-tauri/src/ai_core/system_tools.rs'), 'utf8');
        const start = tools.indexOf('pub async fn clipboard_write(');
        const code = withoutComments(tools.slice(start, tools.indexOf('pub async fn', start + 10)));
        expect(code).toContain('crate::system_clipboard::write_text(');
        expect(code).not.toContain('arboard::');
    });
});

describe('copySecret and copyText commands with Rust-owned timers', () => {
    beforeEach(() => {
        invokeMock.mockReset().mockResolvedValue(undefined);
        vi.stubGlobal('navigator', { clipboard: { writeText: vi.fn().mockResolvedValue(undefined) } });
    });

    afterEach(() => {
        vi.useRealTimers();
        vi.unstubAllGlobals();
    });

    it('copySecret native success invokes copy_secret_to_clipboard with 30s default and never calls track or cancel', async () => {
        await copySecret('top-secret');
        expect(invokeMock).toHaveBeenCalledTimes(1);
        expect(invokeMock).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'top-secret', clearAfterSecs: 30 });
        expect(invokeMock).not.toHaveBeenCalledWith('track_secret_clipboard', expect.anything());
        expect(invokeMock).not.toHaveBeenCalledWith('cancel_secret_clipboard_clear', expect.anything());
    });

    it('copySecret forwards a custom clearAfterSecs to native', async () => {
        await copySecret('otp-code', 45);
        expect(invokeMock).toHaveBeenCalledWith('copy_secret_to_clipboard', { text: 'otp-code', clearAfterSecs: 45 });
    });

    it('copyText still invokes copy_to_clipboard without a timer argument', async () => {
        await copyText('https://example.org/share');
        expect(invokeMock).toHaveBeenCalledTimes(1);
        expect(invokeMock).toHaveBeenCalledWith('copy_to_clipboard', { text: 'https://example.org/share' });
    });

    it('fallback success calls track_secret_clipboard (30s default and custom secs), NOT cancel, and starts no JS timer', async () => {
        for (const secs of [30, 45]) {
            invokeMock.mockReset().mockImplementation((cmd: string) =>
                cmd === 'copy_secret_to_clipboard'
                    ? Promise.reject(new Error('native unavailable'))
                    : Promise.resolve());
            const webWrite = vi.fn().mockResolvedValue(undefined);
            const webRead = vi.fn();
            vi.stubGlobal('navigator', { clipboard: { writeText: webWrite, readText: webRead } });
            vi.useFakeTimers();
            try {
                await copySecret('fallback-secret', secs);
                expect(webWrite).toHaveBeenCalledWith('fallback-secret');
                expect(invokeMock).toHaveBeenCalledWith('track_secret_clipboard', { text: 'fallback-secret', clearAfterSecs: secs });
                expect(invokeMock.mock.calls.some(c => c[0] === 'cancel_secret_clipboard_clear')).toBe(false);
                // No JS timer ever clears it later: advancing 2 minutes triggers nothing from JS.
                await vi.advanceTimersByTimeAsync(120_000);
                expect(webWrite).not.toHaveBeenCalledWith('');
                expect(webRead).not.toHaveBeenCalled();
                expect(webWrite).toHaveBeenCalledTimes(1);
            } finally {
                vi.useRealTimers();
            }
        }
    });

    it('track_secret_clipboard failure after browser write succeeded attempts writeText(empty) and rethrows', async () => {
        const webWrite = vi.fn().mockResolvedValue(undefined);
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite } });
        invokeMock.mockReset().mockImplementation((cmd: string) => {
            if (cmd === 'copy_secret_to_clipboard') return Promise.reject(new Error('native write failed'));
            if (cmd === 'track_secret_clipboard') return Promise.reject(new Error('track failed'));
            return Promise.resolve();
        });
        await expect(copySecret('web-secret', 30)).rejects.toThrow('track failed');
        expect(webWrite.mock.calls.map(c => c[0])).toEqual(['web-secret', '']);
    });

    it('track_secret_clipboard failure swallows secondary writeText(empty) failure and still rejects with track error', async () => {
        const webWrite = vi.fn().mockImplementation((t: string) =>
            t === '' ? Promise.reject(new Error('secondary clear failed')) : Promise.resolve());
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite } });
        invokeMock.mockReset().mockImplementation((cmd: string) =>
            cmd === 'track_secret_clipboard'
                ? Promise.reject(new Error('track failed'))
                : Promise.reject(new Error('native write failed')));
        await expect(copySecret('web-secret', 30)).rejects.toThrow('track failed');
        expect(webWrite.mock.calls.map(c => c[0])).toEqual(['web-secret', '']);
    });

    it('when BOTH native and browser writes fail, older native timer stays intact (no cancel call) and copy rejects', async () => {
        // Simulate an older pending native timer that is only cleared by cancel_secret_clipboard_clear.
        const nativeTimer = { pending: true };
        const webWrite = vi.fn().mockRejectedValue(new Error('browser write failed'));
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite } });
        invokeMock.mockReset().mockImplementation((cmd: string) => {
            if (cmd === 'cancel_secret_clipboard_clear') {
                nativeTimer.pending = false;
                return Promise.resolve();
            }
            if (cmd === 'track_secret_clipboard') return Promise.resolve();
            return Promise.reject(new Error('native unavailable'));
        });
        await expect(copySecret('secret', 30)).rejects.toThrow('browser write failed');
        expect(nativeTimer.pending).toBe(true);
        expect(invokeMock.mock.calls.some(c => c[0] === 'cancel_secret_clipboard_clear')).toBe(false);
        expect(invokeMock.mock.calls.some(c => c[0] === 'track_secret_clipboard')).toBe(false);

        // Also when navigator.clipboard.writeText is missing entirely: rejects nativeError, no cancel.
        vi.stubGlobal('navigator', {});
        await expect(copySecret('secret2', 30)).rejects.toThrow('native unavailable');
        expect(nativeTimer.pending).toBe(true);
        expect(invokeMock.mock.calls.some(c => c[0] === 'cancel_secret_clipboard_clear')).toBe(false);
    });

    it('copyText still cancels native secret timer on browser fallback and passes expectedGeneration', async () => {
        let nativeTimerPending = true;
        let rustGeneration = 0;
        const webWrite = vi.fn().mockResolvedValue(undefined);
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite } });
        invokeMock.mockReset().mockImplementation((cmd: string, args?: { expectedGeneration?: number }) => {
            if (cmd === 'copy_secret_to_clipboard') {
                rustGeneration += 1;
                nativeTimerPending = true;
                return Promise.resolve(rustGeneration);
            }
            if (cmd === 'copy_to_clipboard') return Promise.reject(new Error('native copy failed'));
            if (cmd === 'cancel_secret_clipboard_clear') {
                if (args?.expectedGeneration === undefined || args.expectedGeneration === rustGeneration) {
                    nativeTimerPending = false;
                }
                return Promise.resolve();
            }
            return Promise.resolve();
        });

        await copySecret('native-secret', 30);
        expect(nativeTimerPending).toBe(true);

        await copyText('browser-link');
        expect(invokeMock).toHaveBeenCalledWith('cancel_secret_clipboard_clear', { expectedGeneration: 1 });
        expect(nativeTimerPending).toBe(false);
        expect(webWrite).toHaveBeenCalledWith('browser-link');
    });

    it('executes concurrent copySecret and copyText calls in strict FIFO order including track step', async () => {
        const order: string[] = [];
        let resolveFirst!: (v: unknown) => void;
        const firstInvoke = new Promise(res => { resolveFirst = res; });
        const webWrite = vi.fn().mockResolvedValue(undefined);
        vi.stubGlobal('navigator', { clipboard: { writeText: webWrite } });
        invokeMock.mockReset().mockImplementation((cmd: string, args?: { text?: string }) => {
            order.push(`${cmd}:${args?.text ?? ''}`);
            if (cmd === 'copy_secret_to_clipboard' && args?.text === 'first-secret') return firstInvoke;
            return Promise.resolve();
        });

        const p1 = copySecret('first-secret', 30);
        const p2 = copyText('second-link');
        const p3 = copySecret('third-secret', 45);
        await new Promise(r => setTimeout(r, 10));
        expect(order).toEqual(['copy_secret_to_clipboard:first-secret']);

        resolveFirst(1);
        await Promise.all([p1, p2, p3]);
        expect(order).toEqual([
            'copy_secret_to_clipboard:first-secret',
            'copy_to_clipboard:second-link',
            'copy_secret_to_clipboard:third-secret',
        ]);

        // When secret native write fails and falls back: track runs in its job slot, copyText after,
        // and copyText's own native-timer cancel runs last in its own job.
        order.length = 0;
        invokeMock.mockReset().mockImplementation((cmd: string, args?: { text?: string }) => {
            order.push(`${cmd}:${args?.text ?? ''}`);
            if (cmd === 'copy_secret_to_clipboard' || cmd === 'copy_to_clipboard') {
                return Promise.reject(new Error('native failed'));
            }
            return Promise.resolve();
        });
        await Promise.all([copySecret('slow-web', 30), copyText('later-link')]);
        expect(order).toEqual([
            'copy_secret_to_clipboard:slow-web',
            'track_secret_clipboard:slow-web',
            'copy_to_clipboard:later-link',
            'cancel_secret_clipboard_clear:',
        ]);
    });

    it('registers track_secret_clipboard native command and schedules Rust writer for copy_secret', () => {
        const lib = readFileSync(resolve(process.cwd(), 'src-tauri/src/lib.rs'), 'utf8');
        expect(lib).toMatch(/async fn copy_secret_to_clipboard\(/);
        expect(lib).toContain('system_clipboard::write_secret_with_clear(text, clear_after_secs)');
        expect(lib).toMatch(/\n\s*copy_secret_to_clipboard,/);
        expect(lib).toMatch(/\n\s*track_secret_clipboard,/);
    });
});
