// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * TransferToastContainer: Isolated transfer-progress affordance.
 *
 * From TQ-5 the Transfer Queue panel is the primary surface; this container
 * renders the demoted indicator (MinimizedTransferIndicator) that the user
 * clicks to reopen the panel.
 *
 * Subscribes to 'transfer-toast-update' custom DOM events to update WITHOUT
 * causing the parent (App.tsx) to re-render. This prevents the entire file
 * browser from re-rendering on every progress tick, which caused visible
 * theme flicker in WebKitGTK.
 */

import React, { useState, useEffect, useRef, useCallback } from 'react';
import { MinimizedTransferIndicator, ProgressCard, TransferToastState } from './index';

/** Custom event name for transfer progress updates */
export const TRANSFER_TOAST_EVENT = 'transfer-toast-update';
export const TRANSFER_TOAST_TOGGLE_EVENT = 'transfer-toast-toggle';
let latestTransferToastState: TransferToastState | null = null;
let activeTransferToastId: string | null = null;
let dismissedTransferToastId: string | null = null;

/** Dispatch a transfer toast update (called from useTransferEvents) */
export function dispatchTransferToast(transfer: TransferToastState | null): void {
    if (!transfer) {
        latestTransferToastState = null;
        activeTransferToastId = null;
        dismissedTransferToastId = null;
    } else {
        latestTransferToastState = transfer;
        const nextTransferId = transfer.summary.transfer_id || null;
        if (nextTransferId && nextTransferId !== activeTransferToastId) {
            dismissedTransferToastId = null;
        }
        activeTransferToastId = nextTransferId;
        if (nextTransferId && nextTransferId === dismissedTransferToastId) {
            return;
        }
    }
    window.dispatchEvent(new CustomEvent(TRANSFER_TOAST_EVENT, { detail: transfer }));
}

export function dismissTransferToast(): void {
    dismissedTransferToastId = activeTransferToastId;
    window.dispatchEvent(new CustomEvent(TRANSFER_TOAST_EVENT, { detail: null }));
}

/** Toggle the compact/full AeroProgress surface for the active transfer. */
export function toggleTransferToast(): void {
    if (!latestTransferToastState) return;
    dismissedTransferToastId = null;
    window.dispatchEvent(new CustomEvent(TRANSFER_TOAST_TOGGLE_EVENT));
}

interface TransferToastContainerProps {
    /** Show or hide the Transfer Queue panel, from the card's queue button.
     *  Wired by App.tsx to the queue hook's toggle, the same action as the
     *  status-bar Queue chip. It used to be a one-way "show": with the panel
     *  already on screen (the default during a transfer) the button changed
     *  nothing, and read as broken (#658 test, 2026-10-10). */
    onToggleQueue?: () => void;
    /** Whether the Transfer Queue panel is on screen. */
    queueOpen?: boolean;
}

export const TransferToastContainer: React.FC<TransferToastContainerProps> = ({ onToggleQueue, queueOpen = false }) => {
    const [transfer, setTransfer] = useState<TransferToastState | null>(null);
    const [minimized, setMinimized] = useState(false);
    const lastProgressUpdate = useRef<number>(Date.now());
    const currentIdRef = useRef<string | null>(null);

    // Subscribe to transfer toast events
    useEffect(() => {
        const handler = (e: Event) => {
            const detail = (e as CustomEvent<TransferToastState | null>).detail;
            if (!detail) {
                setTransfer(null);
                return;
            }
            if (detail.summary.transfer_id && detail.summary.transfer_id === dismissedTransferToastId) {
                return;
            }
            // New transfer session -> default back to the full card (owner choice:
            // shown by default; minimize is a per-transfer opt-in).
            const nextId = detail.summary.transfer_id || null;
            if (nextId !== currentIdRef.current) {
                currentIdRef.current = nextId;
                setMinimized(false);
            }
            setTransfer(detail);
            lastProgressUpdate.current = Date.now();
        };
        window.addEventListener(TRANSFER_TOAST_EVENT, handler);
        return () => window.removeEventListener(TRANSFER_TOAST_EVENT, handler);
    }, []);

    // The status-bar Progress chip is the peer of the Queue chip: repeated
    // clicks collapse and restore its own window instead of being a one-way
    // "reopen" action (#364).
    useEffect(() => {
        const toggle = () => {
            if (latestTransferToastState) setMinimized((value) => !value);
        };
        window.addEventListener(TRANSFER_TOAST_TOGGLE_EVENT, toggle);
        return () => window.removeEventListener(TRANSFER_TOAST_TOGGLE_EVENT, toggle);
    }, []);

    // Stuck detection: auto-close if no updates for 30 seconds. Not for a
    // server copy (#1633): one the provider does not count sends nothing
    // between its start and its terminal event, which closes the card.
    const serverCopy = transfer?.summary.direction === 'server-copy';
    useEffect(() => {
        if (!transfer || serverCopy) return;

        lastProgressUpdate.current = Date.now();

        const checkStuck = setInterval(() => {
            if (Date.now() - lastProgressUpdate.current > 30000) {
                setTransfer(null);
                // Also dispatch so App.tsx hasActiveTransfer stays in sync
                dispatchTransferToast(null);
            }
        }, 5000);

        return () => clearInterval(checkStuck);
    }, [transfer?.summary.percentage, serverCopy]);

    const handleCancel = useCallback(() => {
        setTransfer(null);
        dismissTransferToast();
    }, []);

    const handleToggleQueue = useCallback(() => {
        onToggleQueue?.();
    }, [onToggleQueue]);

    if (!transfer) return null;
    if (minimized) {
        return (
            <MinimizedTransferIndicator
                transfer={transfer}
                onOpen={() => setMinimized(false)}
                onCancel={handleCancel}
            />
        );
    }
    return (
        <ProgressCard
            transfer={transfer}
            onCancel={handleCancel}
            onMinimize={() => setMinimized(true)}
            onToggleQueue={onToggleQueue ? handleToggleQueue : undefined}
            queueOpen={queueOpen}
        />
    );
};
