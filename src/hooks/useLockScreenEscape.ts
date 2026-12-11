// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useEffect, useRef, type RefObject } from 'react';
import { closeTopDialogWithin } from './useEscapeClose';

/** While a lock screen is shown, Escape belongs to it. Many dialogs listen for
 *  Escape on the window directly, and every one of them that the lock covers
 *  would close on an Escape pressed on the unlock form. The lock takes the key
 *  first, in the capture phase on the window, stops it there and runs its own
 *  action (`onEscape`, if any). A dialog opened inside the lock (the account
 *  manager on the account lock screen) still gets it while focus is in it: it
 *  handles Escape on its own element and stops it, so nothing behind the lock
 *  sees it either. */
export function useLockScreenEscape(rootRef: RefObject<HTMLElement | null>, onEscape?: () => void): void {
    const onEscapeRef = useRef(onEscape);
    useEffect(() => {
        onEscapeRef.current = onEscape;
    });
    useEffect(() => {
        const onKey = (event: KeyboardEvent) => {
            if (event.key !== 'Escape') return;
            const root = rootRef.current;
            if (!root) return;
            const active = document.activeElement;
            const dialog = active?.closest('[aria-modal="true"]');
            if (dialog && dialog !== root && root.contains(dialog)) return;
            event.stopPropagation();
            // A dialog open in the lock keeps Escape while focus is elsewhere
            // in the lock (its backdrop, after a click).
            if (closeTopDialogWithin(root)) return;
            onEscapeRef.current?.();
        };
        window.addEventListener('keydown', onKey, true);
        return () => window.removeEventListener('keydown', onKey, true);
    }, [rootRef]);
}
