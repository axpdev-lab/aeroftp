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
