// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useEffect, type RefObject } from 'react';

/** A dialog that opens over other content takes focus while `active`, unless
 *  a control inside it already took it (autoFocus), and gives focus back to
 *  where it was when it closes. Focus left behind on the opener would let
 *  Enter and Space click controls the dialog covers. The element needs
 *  `tabIndex={-1}` to be focusable. */
export function useTakeFocus(ref: RefObject<HTMLElement | null>, active = true): void {
    useEffect(() => {
        if (!active) return;
        const returnTo = document.activeElement as HTMLElement | null;
        if (!ref.current?.contains(returnTo)) ref.current?.focus();
        return () => {
            if (returnTo?.isConnected) returnTo.focus();
        };
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [active]);
}
