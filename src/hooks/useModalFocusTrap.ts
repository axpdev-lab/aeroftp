// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useEffect, type RefObject } from 'react';
import { isCoveredByLockScreen, keyBelongsElsewhere } from './useGuardedClose';

const FOCUSABLE_SELECTOR = [
    'a[href]',
    'button:not([disabled])',
    'input:not([disabled])',
    'select:not([disabled])',
    'textarea:not([disabled])',
    '[tabindex]:not([tabindex="-1"])',
].join(',');

/**
 * Holds keyboard focus inside a modal panel for as long as it is mounted.
 *
 * `aria-modal` tells assistive technology that the page behind is inert; it
 * does not make it so. Without this, Tab walks out of the dialog into the file
 * panel underneath. On mount focus moves to `initialFocusRef` (or the first
 * control of the panel), Tab and Shift+Tab wrap at its ends, and on unmount
 * focus goes back to the element that had it, the same contract as
 * `ConfirmOverlay`, unless another modal above it holds focus by then.
 *
 * Tab is also kept from the window-level shortcuts: the file manager binds it
 * to switching panels, and that handler would swallow the key and switch the
 * panel behind the dialog instead of moving focus.
 *
 * Mount-only by design: callers pass refs, so an inline `onClose` arrow from
 * the parent never re-runs it and never steals focus back mid-edit.
 */
export function useModalFocusTrap(
    panelRef: RefObject<HTMLElement | null>,
    initialFocusRef?: RefObject<HTMLElement | null>,
): void {
    useEffect(() => {
        const returnTo = document.activeElement as HTMLElement | null;
        const panelAtMount = panelRef.current;
        const focusable = () => Array.from(panelRef.current?.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR) ?? []);
        const onKey = (event: KeyboardEvent) => {
            // Focus on the panel itself (a prompt that opens on its own) is on
            // no control, so Enter and Space would fall through to the window
            // shortcuts of the file manager behind: open the selected folder,
            // preview a file. They stop here; the shortcuts skip only buttons.
            if ((event.key === 'Enter' || event.key === ' ') && document.activeElement === panelRef.current) {
                if (keyBelongsElsewhere(panelRef.current)) return;
                event.preventDefault();
                event.stopPropagation();
                return;
            }
            if (event.key !== 'Tab') return;
            // Another modal opened above this one (the lock screen, a confirm
            // portaled elsewhere) owns the keyboard: Tab must move between its
            // controls, not be pulled back into a panel the user cannot see.
            if (keyBelongsElsewhere(panelRef.current)) return;
            event.stopPropagation();
            // A dialog open inside this panel (the account manager on the
            // account lock screen) owns Tab while focus is in it: it wraps
            // there, not across the screen behind it.
            const nested = (document.activeElement as HTMLElement | null)?.closest<HTMLElement>('[aria-modal="true"]');
            const scope = nested && nested !== panelRef.current && panelRef.current?.contains(nested)
                ? nested
                : panelRef.current;
            const items = Array.from(scope?.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR) ?? []);
            if (items.length === 0) {
                event.preventDefault();
                return;
            }
            const first = items[0];
            const last = items[items.length - 1];
            const active = document.activeElement;
            // Focus on the panel itself (a prompt that opens on its own and
            // takes no action on a stray key) is not on a control yet: Tab
            // goes to the first, Shift+Tab to the last.
            const inside = active !== scope && !!scope?.contains(active);
            if (event.shiftKey && (active === first || !inside)) {
                event.preventDefault();
                last.focus();
            } else if (!event.shiftKey && (active === last || !inside)) {
                event.preventDefault();
                first.focus();
            }
        };
        document.addEventListener('keydown', onKey, true);
        const focusInitial = () => (initialFocusRef?.current ?? focusable()[0])?.focus();
        // A modal mounted under a lock screen (an offer arriving while the app
        // is locked) waits: focus stays on the unlock form, and moves here
        // once the lock screen is gone, unless something else took it.
        let unlockWatch: MutationObserver | null = null;
        // A lock screen (or a dialog inside one) is not covered by itself.
        if (!isCoveredByLockScreen(panelAtMount)) {
            focusInitial();
        } else {
            unlockWatch = new MutationObserver(() => {
                if (isCoveredByLockScreen(panelAtMount)) return;
                unlockWatch?.disconnect();
                unlockWatch = null;
                const active = document.activeElement;
                if (!active || active === document.body) focusInitial();
            });
            unlockWatch.observe(document.body, { childList: true, subtree: true });
        }
        return () => {
            document.removeEventListener('keydown', onKey, true);
            unlockWatch?.disconnect();
            // A modal above this one (the lock screen) keeps focus when this
            // one closes underneath it: the opener sits behind it.
            if (keyBelongsElsewhere(panelAtMount)) return;
            returnTo?.focus?.();
        };
    }, [panelRef, initialFocusRef]);
}
