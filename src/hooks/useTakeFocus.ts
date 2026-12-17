// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useEffect, type RefObject } from 'react';
import { isLockScreenShown } from './useGuardedClose';

/** A dialog that opens over other content takes focus while `active`, unless
 *  a control inside it already took it (autoFocus), and gives focus back to
 *  where it was when it closes. Focus left behind on the opener would let
 *  Enter and Space click controls the dialog covers. The element needs
 *  `tabIndex={-1}` to be focusable.
 *
 *  Focus goes back only to an opener that is not covered: a dialog that
 *  closes under a lock screen (outside it) leaves focus on the lock, and one
 *  that closes while another modal holds focus leaves it there. */
export function useTakeFocus(ref: RefObject<HTMLElement | null>, active = true): void {
    useEffect(() => {
        if (!active) return;
        const dialog = ref.current;
        const returnTo = document.activeElement as HTMLElement | null;
        // Read at open: on close the dialog is already out of the DOM.
        const insideLock = !!dialog?.closest('[data-focus-lock="true"]');
        if (!dialog?.contains(returnTo)) dialog?.focus();
        return () => {
            if (!returnTo?.isConnected) return;
            if (isLockScreenShown() && !insideLock) return;
            const owner = document.activeElement?.closest('[aria-modal="true"]');
            if (owner && !owner.contains(returnTo)) return;
            returnTo.focus();
        };
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [active]);
}
