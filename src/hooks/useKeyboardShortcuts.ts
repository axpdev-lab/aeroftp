// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { useEffect, useRef } from 'react';
import { isEscapeClaimed, isLockScreenShown } from './useGuardedClose';

type KeyHandler = (e: KeyboardEvent) => void;

interface ShortcutConfig {
    [key: string]: KeyHandler;
}

// A container marked `data-keyboard-island` keeps its keys the way an input
// does, buttons included: Security Tools in AeroTools sits next to the file
// panels, and a Tab or Delete on one of its buttons must not switch or delete
// files behind it. A modal (`aria-modal`) does the same wherever focus is in
// it, on a control or on the dialog itself: Enter, Space, Delete or Ctrl+A
// there must not open, preview, delete or select files it covers.
const isTextEditingTarget = (element: HTMLElement | null): boolean => {
    if (!element) return false;
    const tag = element.tagName;
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || element.isContentEditable) {
        return true;
    }
    return !!element.closest('.monaco-editor, .xterm, [role="textbox"], [contenteditable="true"], [data-keyboard-island], [aria-modal="true"]');
};

// An ordinary text field, not a field inside an embedded terminal, editor or
// keyboard island: those own their Ctrl keys (Ctrl+L clears the terminal
// screen).
const isPlainTextField = (element: HTMLElement | null): boolean => {
    if (!element) return false;
    const tag = element.tagName;
    if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT') return false;
    return !element.closest('.monaco-editor, .xterm, [role="textbox"], [contenteditable="true"], [data-keyboard-island]');
};

// Combos that still run from an ordinary text field even though the field
// would otherwise swallow them: Ctrl+L opens Connect to URL from a Quick
// Connect input or the dialog's own URL field. Every other Ctrl-combo stays
// field-local, and embedded terminals/editors keep all of their keys.
const TEXT_FIELD_ALLOWED_COMBOS = ['Ctrl+L'];

export const useKeyboardShortcuts = (config: ShortcutConfig, deps: React.DependencyList = []) => {
    const configRef = useRef(config);

    useEffect(() => {
        configRef.current = config;
    });

    useEffect(() => {
        const handleKeyDown = (event: KeyboardEvent) => {
            // A lock screen owns the keyboard: no app shortcut runs behind it.
            // Ctrl+L typed in its password field would otherwise open Connect
            // to URL underneath, and the rest of the password would land in
            // that dialog's plain-text field (pre-tag audit, 4.2.9).
            if (isLockScreenShown()) return;
            const target = event.target instanceof HTMLElement ? event.target : null;
            const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;
            if (isTextEditingTarget(target) || isTextEditingTarget(active)) {
                // F-keys and Escape run even from inputs, editors and islands.
                // In a modal only Escape and F1 (the shortcuts help) do: F2
                // would rename, F4 to F7 act on, the files the modal covers.
                const inModal = !!(target?.closest('[aria-modal="true"]') || active?.closest('[aria-modal="true"]'));
                const isFunctionKey = /^F\d{1,2}$/.test(event.key);
                if (inModal && isFunctionKey && event.key !== 'F1') return;
                if (!isFunctionKey && event.key !== 'Escape') {
                    // Ctrl+L still runs from ordinary text fields (Quick
                    // Connect, the dialog's URL field); terminals and editor
                    // islands keep their Ctrl keys, and every other combo
                    // stays field-local as before.
                    const key = event.key.length === 1 ? event.key.toUpperCase() : event.key;
                    const combo = [
                        ...(event.ctrlKey || event.metaKey ? ['Ctrl'] : []),
                        ...(event.altKey ? ['Alt'] : []),
                        ...(event.shiftKey ? ['Shift'] : []),
                        key,
                    ].join('+');
                    const fromPlainField = isPlainTextField(target) || isPlainTextField(active);
                    if (!fromPlainField || !TEXT_FIELD_ALLOWED_COMBOS.includes(combo)) {
                        return;
                    }
                }
            }

            // A11y: when an interactive element (button/link/role=button/contenteditable false but focusable)
            // has focus, Enter and Space must trigger its native click instead of being captured by a global
            // shortcut. Without this, focus-then-Enter does not activate the button (a wishlist regression
            // reported by users keyboard-navigating My Servers / Discover / Settings).
            if (event.key === 'Enter' || event.key === ' ') {
                const ae = document.activeElement as HTMLElement | null;
                if (ae) {
                    const tag = ae.tagName;
                    const role = ae.getAttribute('role');
                    const isInteractive =
                        tag === 'BUTTON' ||
                        tag === 'A' ||
                        tag === 'SELECT' ||
                        role === 'button' ||
                        role === 'link' ||
                        role === 'menuitem' ||
                        role === 'option' ||
                        role === 'tab' ||
                        role === 'checkbox' ||
                        role === 'radio' ||
                        role === 'switch';
                    if (isInteractive && !ae.hasAttribute('aria-disabled') && !(ae as HTMLButtonElement).disabled) {
                        return;
                    }
                }
            }

            const keys: string[] = [];
            // Normalize Meta (Cmd on macOS) to Ctrl for cross-platform shortcut matching
            if (event.ctrlKey || event.metaKey) keys.push('Ctrl');
            if (event.altKey) keys.push('Alt');
            if (event.shiftKey) keys.push('Shift');

            let key = event.key;

            // Ignore modifier key presses themselves
            if (['Control', 'Shift', 'Alt', 'Meta'].includes(key)) return;

            // Normalize common keys
            if (key === 'Escape') key = 'Escape'; // Keep consistent
            if (key === ' ') key = 'Space';
            if (key.length === 1) key = key.toUpperCase();

            keys.push(key);
            const combo = keys.join('+');

            // Debug
            // console.log('Key pressed:', combo);

            // An open modal answers ESC itself (useGuardedClose); taking the
            // key here would close what is underneath it, or swallow it
            // (Discussion #1527).
            if (combo === 'Escape' && isEscapeClaimed()) return;

            const handler = configRef.current[combo];
            if (handler) {
                // Let the browser perform a native copy/cut when the user has an
                // active text selection (e.g. text selected in the file Preview via
                // the line-number gutter). Otherwise the global file-manager
                // Ctrl+C/Ctrl+X would preventDefault and swallow the copy, so only
                // the right-click menu worked (Ehud, discussion #347). Selecting
                // files does not create a DOM text selection, so file copy/cut is
                // unaffected.
                if (combo === 'Ctrl+C' || combo === 'Ctrl+X') {
                    const sel = window.getSelection();
                    if (sel && !sel.isCollapsed && sel.toString().length > 0) {
                        return;
                    }
                }
                event.preventDefault();
                handler(event);
            }
        };

        window.addEventListener('keydown', handleKeyDown);
        return () => window.removeEventListener('keydown', handleKeyDown);
    }, deps);
};
