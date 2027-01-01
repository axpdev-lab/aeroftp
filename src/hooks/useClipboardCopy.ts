// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useCallback, useEffect, useRef, useState } from 'react';
import { copySecret, copyText } from '../utils/clipboard';

export interface ClipboardCopyOptions {
    /** Route the copy through `copySecret` (30s auto-clear owned by Rust). */
    secret?: boolean;
}

/**
 * Copy-to-clipboard with the "green tick for a moment" acknowledgement the app
 * uses everywhere (Ehud #369, #274).
 *
 * Non-secret copies go through `copyText` and secrets through `copySecret`
 * (native commands with the web API only as a fallback), like every other copy
 * affordance in the app: under WebKitGTK the web clipboard API is only available
 * in a secure context and silently rejects often enough that the button would
 * look broken. `utils/clipboard.test.ts` keeps it that way.
 *
 * Secret auto-clear is scheduled in Rust, so it survives this component
 * unmounting; only the visual `copied` state resets on unmount.
 */
export function useClipboardCopy(resetMs = 2000, options?: ClipboardCopyOptions) {
    const defaultSecret = options?.secret ?? false;
    const [copied, setCopied] = useState(false);
    const resetRef = useRef<ReturnType<typeof setTimeout> | null>(null);

    const copy = useCallback(async (text: string, copyOptions?: ClipboardCopyOptions) => {
        try {
            if (copyOptions?.secret ?? defaultSecret) {
                await copySecret(text);
            } else {
                await copyText(text);
            }
            setCopied(true);
            if (resetRef.current) clearTimeout(resetRef.current);
            resetRef.current = setTimeout(() => setCopied(false), resetMs);
            return true;
        } catch {
            // Clipboard access is best-effort: never turn a failed copy into an
            // error dialog, the user can still select the text by hand.
            return false;
        }
    }, [resetMs, defaultSecret]);

    useEffect(() => () => {
        if (resetRef.current) clearTimeout(resetRef.current);
    }, []);

    return { copied, copy };
}
