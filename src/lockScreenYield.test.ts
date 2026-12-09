// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// Key handlers registered in the capture phase on the window run before a lock
// screen's own capture listener when they were registered first, so each one
// must yield to a shown lock screen itself: Escape on the unlock form must not
// cancel the connection behind it, leave crop mode, or undo an image edit.
import { readFileSync } from 'node:fs';
import { expect, it } from 'vitest';

const source = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8');

// The body of the first `const onKey...` handler that follows `marker`, up to
// the window capture registration that uses it.
const handlerAfter = (text: string, marker: string, name: string): string => {
    const at = text.indexOf(marker);
    expect(at, marker).toBeGreaterThanOrEqual(0);
    const start = text.indexOf(`const ${name} = (`, at);
    const end = text.indexOf(`window.addEventListener('keydown', ${name}, true)`, start);
    expect(start, `${name} after ${marker}`).toBeGreaterThan(at);
    expect(end, `${name} registration`).toBeGreaterThan(start);
    return text.slice(start, end);
};

it('Escape cancels a connection in progress only when no lock screen is shown', () => {
    const body = handlerAfter(source('./App.tsx'), 'Esc aborts an in-progress connection', 'onKeyDown');
    expect(body).toMatch(/e\.key === 'Escape' && activeConnectTokenRef\.current && !isLockScreenShown\(\)/);
});

it('the crop overlay ignores keys while a lock screen is shown', () => {
    const body = handlerAfter(source('./components/Preview/viewers/CropOverlay.tsx'), 'Escape leaves crop mode', 'onKey');
    const guard = body.indexOf('if (isLockScreenShown()) return;');
    expect(guard).toBeGreaterThanOrEqual(0);
    expect(guard).toBeLessThan(body.indexOf("e.key === 'Escape'"));
});

it('the image editor keys are ignored while a lock screen is shown', () => {
    const body = handlerAfter(source('./components/Preview/viewers/ImageViewer.tsx'), 'Editor keys: Ctrl+Z', 'onKey');
    const guard = body.indexOf('if (isLockScreenShown()) return;');
    expect(guard).toBeGreaterThanOrEqual(0);
    expect(guard).toBeLessThan(body.indexOf("e.key === 'ArrowLeft'"));
});

it('the prompt template selector leaves every key to a lock screen', () => {
    expect(source('./components/DevTools/PromptTemplateSelector.tsx'))
        .toMatch(/if \(!visible \|\| flatList\.length === 0 \|\| isLockScreenShown\(\)\) return;/);
});
