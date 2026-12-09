// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useCallback, useEffect, useRef, type KeyboardEvent as ReactKeyboardEvent, type RefObject } from 'react';
import { isCoveredByLockScreen } from './useGuardedClose';

/** Dialogs closed by Escape, in the order they opened: the last is on top. */
const stack: symbol[] = [];

/** Escape closes a dialog. Put the returned handler on the dialog's element:
 *  while focus is in the dialog it takes the key there and stops it, so no
 *  dialog under it, and nothing behind a lock screen it sits on, sees it.
 *  With focus elsewhere (a click on the page behind, the mouse Back button)
 *  the key reaches the window, where the dialog opened last takes it, unless
 *  a lock screen covers that dialog. */
export function useEscapeClose(
    ref: RefObject<HTMLElement | null>,
    onEscape: () => void,
    enabled = true,
): (event: ReactKeyboardEvent) => void {
    const onEscapeRef = useRef(onEscape);
    useEffect(() => {
        onEscapeRef.current = onEscape;
    });
    useEffect(() => {
        if (!enabled) return;
        const token = Symbol('escape-close');
        stack.push(token);
        const onKey = (event: KeyboardEvent) => {
            if (event.key !== 'Escape' || event.defaultPrevented) return;
            if (stack[stack.length - 1] !== token) return;
            if (isCoveredByLockScreen(ref.current)) return;
            event.preventDefault();
            onEscapeRef.current();
        };
        window.addEventListener('keydown', onKey);
        return () => {
            stack.splice(stack.indexOf(token), 1);
            window.removeEventListener('keydown', onKey);
        };
    }, [enabled, ref]);
    return useCallback((event: ReactKeyboardEvent) => {
        if (!enabled || event.key !== 'Escape') return;
        event.stopPropagation();
        onEscapeRef.current();
    }, [enabled]);
}
