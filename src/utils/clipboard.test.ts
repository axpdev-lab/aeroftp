import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { withoutComments } from './jsxTag';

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
                    .filter(({ line }) => /\binvoke\s*(<[^>]*>)?\s*\(\s*['"]copy_to_clipboard['"]/.test(line))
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
