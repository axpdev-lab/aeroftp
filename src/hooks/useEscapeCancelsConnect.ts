// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useEffect, useRef } from 'react';
import { isLockScreenShown } from './useGuardedClose';

/** Escape aborts a connection in progress. The listener is always mounted, in
 *  the capture phase on the window, and acts only while `isConnecting()` says
 *  a connection is in progress, so it never competes with other Escape handlers
 *  when nothing is connecting. It never acts while a lock screen is shown:
 *  Escape on the unlock form is not a cancel of the connection behind it. */
export function useEscapeCancelsConnect(isConnecting: () => boolean, cancel: () => void): void {
    const isConnectingRef = useRef(isConnecting);
    const cancelRef = useRef(cancel);
    useEffect(() => {
        isConnectingRef.current = isConnecting;
        cancelRef.current = cancel;
    });
    useEffect(() => {
        const onKeyDown = (event: KeyboardEvent) => {
            if (event.key !== 'Escape' || !isConnectingRef.current() || isLockScreenShown()) return;
            event.preventDefault();
            event.stopPropagation();
            cancelRef.current();
        };
        window.addEventListener('keydown', onKeyDown, true);
        return () => window.removeEventListener('keydown', onKeyDown, true);
    }, []);
}
