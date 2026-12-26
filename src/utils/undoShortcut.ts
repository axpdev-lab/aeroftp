// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/** Inputs that hold no text to undo. */
const NOT_TEXT = ['button', 'checkbox', 'color', 'file', 'image', 'radio', 'range', 'reset', 'submit'];

function holdsText(target: EventTarget | null): boolean {
    if (!(target instanceof HTMLElement)) return false;
    // The terminal sends its keys to the shell.
    if (target.closest('.xterm')) return false;
    if (target instanceof HTMLInputElement) return !NOT_TEXT.includes(target.type);
    return target instanceof HTMLTextAreaElement || target.isContentEditable;
}

/**
 * Ctrl+Z, Ctrl+Shift+Z and Ctrl+Y in a text field on Linux. WebKitGTK keeps the
 * history of a field but binds no key to it, unlike the web views of Windows
 * and macOS, so a paste over a field could not be taken back. An editor that
 * answers these keys itself has already prevented the default.
 */
export function bindUndoKeys(userAgent: string = navigator.userAgent): () => void {
    if (!userAgent.includes('Linux')) return () => {};
    const onKey = (e: KeyboardEvent) => {
        if (e.defaultPrevented || !e.ctrlKey || e.altKey || e.metaKey || !holdsText(e.target)) return;
        // On a layout without Latin letters the key is known by its place.
        const key = /^[a-z]$/i.test(e.key) ? e.key.toLowerCase() : { KeyZ: 'z', KeyY: 'y' }[e.code];
        if (key !== 'z' && !(key === 'y' && !e.shiftKey)) return;
        e.preventDefault();
        document.execCommand(key === 'z' && !e.shiftKey ? 'undo' : 'redo');
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
}
