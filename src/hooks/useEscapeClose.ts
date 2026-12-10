// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useCallback, useEffect, useRef, type KeyboardEvent as ReactKeyboardEvent, type RefObject } from 'react';
import { isCoveredByLockScreen, isLockScreenShown, joinEscapeStack, topOfEscapeStack, walkEscapeStackTopDown } from './useGuardedClose';

interface Owner {
    ref: RefObject<HTMLElement | null>;
    run: () => void;
}

/** The open dialogs of this hook, by their token in the shared Escape stack of
 *  useGuardedClose. Sharing that stack makes the global shortcuts yield while
 *  one is open (isEscapeClaimed) and keeps one order for every modal. */
const owners = new Map<symbol, Owner>();

/** The token that may take Escape now. Outside a lock that is the plain stack
 *  top. While a lock screen is shown, only a dialog of this hook inside the
 *  lock may take it: a modal that registered behind the lock (an offer
 *  arriving while locked) yields under the lock and must not block the
 *  visible dialog inside it. */
function topEscapeToken(): symbol | undefined {
    const top = topOfEscapeStack();
    if (top === undefined || !isLockScreenShown()) return top;
    const lock = document.querySelector('[data-focus-lock="true"]');
    let eligible: symbol | undefined;
    walkEscapeStackTopDown((token) => {
        const owner = owners.get(token);
        const element = owner?.ref.current;
        if (owner && element && !!lock && lock.contains(element)) {
            eligible = token;
            return true;
        }
        return false;
    });
    return eligible;
}

/** The dialog of this hook on top of the Escape stack, when the top is one. */
function topOwner(): Owner | undefined {
    const top = topEscapeToken();
    return top === undefined ? undefined : owners.get(top);
}

/** For a lock screen: when the dialog on top of the Escape stack sits inside
 *  `root`, close it and say so. A dialog opened in the lock keeps Escape while
 *  focus is elsewhere in the lock, such as on its backdrop after a click. */
export function closeTopDialogWithin(root: Element): boolean {
    const owner = topOwner();
    const element = owner?.ref.current;
    if (!owner || !element || !root.contains(element)) return false;
    owner.run();
    return true;
}

/** Escape closes the dialog on top. Put the returned handler on the dialog's
 *  element: while focus is in the dialog, or in a dialog under it, the key is
 *  taken there for the dialog on top and stopped, so nothing behind them, and
 *  nothing behind a lock screen they sit on, sees it. With focus elsewhere (a
 *  click on the page behind, the mouse Back button) the key reaches the window,
 *  where the dialog on top takes it, unless a lock screen covers that dialog. */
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
        const leave = joinEscapeStack(token);
        owners.set(token, { ref, run: () => onEscapeRef.current() });
        const onKey = (event: KeyboardEvent) => {
            if (event.key !== 'Escape' || event.defaultPrevented) return;
            if (topEscapeToken() !== token) return;
            if (isCoveredByLockScreen(ref.current)) return;
            event.preventDefault();
            onEscapeRef.current();
        };
        window.addEventListener('keydown', onKey);
        return () => {
            leave();
            owners.delete(token);
            window.removeEventListener('keydown', onKey);
        };
    }, [enabled, ref]);
    return useCallback((event: ReactKeyboardEvent) => {
        if (!enabled || event.key !== 'Escape') return;
        // A guarded modal on top answers Escape on the window: let it go there.
        const owner = topOwner();
        if (!owner) return;
        event.stopPropagation();
        owner.run();
    }, [enabled]);
}
