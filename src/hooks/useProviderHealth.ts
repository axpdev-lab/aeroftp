// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * useProviderHealth: Per-tab progressive provider health scan.
 *
 * - Scans only the providers visible in the current tab
 * - Results arrive progressively via Tauri events (wave scan effect)
 * - Shows "pending" state for providers being scanned
 * - Cached per-provider for 5 minutes
 * - Offline-safe: skips scan if navigator.onLine is false
 */

import { useState, useCallback, useRef, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { createTauriListener } from './useTauriListener';

export type HealthStatus = 'up' | 'slow' | 'down' | 'pending' | 'unknown';

export interface ProviderHealthState {
    status: HealthStatus;
    latencyMs: number;
}

export interface HealthTarget {
    id: string;
    url: string;
    /** Optional: when provided the backend probes via TCP for ftp/ftps/sftp. */
    protocol?: string;
    host?: string;
    port?: number;
}

/** Cache duration: 5 minutes */
const CACHE_TTL_MS = 5 * 60 * 1000;

/** Safety timeout: max time a scan can take before auto-reset.
 *  Bumped from 30s → 90s for users with 50+ saved servers, where the wave
 *  scan worst-case (count / MAX_CONCURRENT × per-probe timeout) blows past
 *  half a minute. The hook still fires `health-scan-complete` on the happy
 *  path; this is just the hung-scan fallback. */
const SCAN_SAFETY_TIMEOUT_MS = 90_000;

/** Module-level cache (survives re-renders and re-mounts) */
const healthCache: Map<string, { state: ProviderHealthState; timestamp: number }> = new Map();

/** Generation counter: increments each scan, used to make stable scan IDs */
let scanGeneration = 0;

/**
 * External mark-as-healthy entry point. Used by the connect flow so a
 * successful `provider_connect` immediately flips the My Servers card dot
 * from "unknown / pending" to green without waiting for the next batched
 * health scan. Notifies every mounted `useProviderHealth` instance via a
 * window custom event so subscribers re-read the cache.
 */
export function markProfileHealthy(id: string, latencyMs = 0): void {
    if (!id) return;
    healthCache.set(id, {
        state: { status: 'up', latencyMs },
        timestamp: Date.now(),
    });
    if (typeof window !== 'undefined') {
        window.dispatchEvent(new CustomEvent('provider-health-updated', { detail: { id } }));
    }
}

/** A scan whose results are still arriving. */
interface RunningScan {
    /** The servers it answers for: one asked again since is not among them. */
    ids: Set<string>;
    /** A single server the user asked to check again. */
    retry: boolean;
    dispose: () => void;
}

export function useProviderHealth() {
    const [results, setResults] = useState<Map<string, ProviderHealthState>>(new Map());
    const [scanning, setScanning] = useState(false);
    // Per hook instance, by scan id, oldest first: a retry runs beside the scan
    // that is still waiting for other servers, and each keeps its own listeners.
    const scansRef = useRef<Map<string, RunningScan>>(new Map());
    const mountedRef = useRef(true);

    /** Ends a scan. A server it leaves without an answer is not pending any
     *  more, or it could be neither scanned nor retried until the cache expires. */
    const endScan = useCallback((scanId: string) => {
        const scan = scansRef.current.get(scanId);
        if (!scan) return;
        const unanswered = [...scan.ids].filter(id => healthCache.get(id)?.state.status === 'pending');
        scan.dispose();
        scansRef.current.delete(scanId);
        unanswered.forEach(id => healthCache.delete(id));
    }, []);

    // Cleanup listeners on unmount, so future mounts can scan
    useEffect(() => {
        mountedRef.current = true;
        const scans = scansRef.current;
        return () => {
            mountedRef.current = false;
            [...scans.keys()].forEach(endScan);
        };
    }, [endScan]);

    // Build current view from cache
    const syncFromCache = useCallback(() => {
        if (!mountedRef.current) return;
        const now = Date.now();
        const view = new Map<string, ProviderHealthState>();
        for (const [id, entry] of healthCache) {
            if (now - entry.timestamp < CACHE_TTL_MS) {
                view.set(id, entry.state);
            }
        }
        setResults(view);
    }, []);

    // External cache writes (e.g. markProfileHealthy on connect success): rebuild
    // the local view so the dot flips immediately without waiting for a scan.
    useEffect(() => {
        const onUpdate = () => syncFromCache();
        window.addEventListener('provider-health-updated', onUpdate);
        return () => window.removeEventListener('provider-health-updated', onUpdate);
    }, [syncFromCache]);

    /**
     * Scan a specific list of items (the currently visible tab).
     * Skips items already cached (unless force=true).
     */
    const scanItems = useCallback(async (items: HealthTarget[], force = false) => {
        if (!navigator.onLine) return;
        const retry = force && items.length === 1;
        if (!retry && [...scansRef.current.values()].some(scan => !scan.retry)) return;

        const now = Date.now();

        // Filter to items that need scanning
        const toScan = items.filter(item => {
            if (!item.url) return false;
            if (force) return true;
            const cached = healthCache.get(item.id);
            return !cached || (now - cached.timestamp >= CACHE_TTL_MS);
        });

        // Set pending state for items about to be scanned
        if (toScan.length > 0) {
            for (const item of toScan) {
                healthCache.set(item.id, {
                    state: { status: 'pending', latencyMs: 0 },
                    timestamp: now,
                });
            }
            syncFromCache();
        } else {
            // All cached, just sync
            syncFromCache();
            return;
        }

        // Capture generation for this scan
        const scanId = `health-${Date.now()}-${++scanGeneration}`;
        const finish = () => {
            endScan(scanId);
            syncFromCache();
            if (mountedRef.current) setScanning(scansRef.current.size > 0);
        };

        // Register the listeners before the scan starts, so no event slips
        // through. createTauriListener returns a synchronous disposer and
        // handles late resolution safely.
        const unlisten1 = createTauriListener<{ id: string; status: string; latency_ms: number; scan_id?: string }>(
            'health-scan-result',
            (event) => {
                const { id, status, latency_ms, scan_id } = event.payload;
                if (scan_id && scan_id !== scanId) return;
                if (!scansRef.current.get(scanId)?.ids.has(id)) return; // not asked, or asked again since
                healthCache.set(id, {
                    state: { status: status as HealthStatus, latencyMs: latency_ms },
                    timestamp: Date.now(),
                });
                syncFromCache();
            },
        );

        const unlisten2 = createTauriListener<{ scan_id?: string }>('health-scan-complete', (event) => {
            if (event.payload?.scan_id && event.payload.scan_id !== scanId) return;
            finish();
        });

        // Safety timeout: auto-reset if scan hangs
        const safetyTimer = setTimeout(finish, SCAN_SAFETY_TIMEOUT_MS);
        // The answer shown is the one of the last scan that asked: the others
        // have no say on these servers any more, also once this one is over.
        for (const scan of scansRef.current.values()) toScan.forEach(item => scan.ids.delete(item.id));
        scansRef.current.set(scanId, {
            ids: new Set(toScan.map(item => item.id)),
            retry,
            dispose: () => { clearTimeout(safetyTimer); unlisten1(); unlisten2(); },
        });
        if (mountedRef.current) setScanning(true);

        // Fire scan
        try {
            await invoke('start_health_scan', {
                targets: toScan.map(t => ({
                    id: t.id,
                    url: t.url,
                    protocol: t.protocol,
                    host: t.host,
                    port: t.port,
                })),
                scanId,
            });
        } catch {
            finish();
        }
    }, [syncFromCache, endScan]);

    const getStatus = useCallback((id: string): ProviderHealthState => {
        return results.get(id) || { status: 'unknown', latencyMs: 0 };
    }, [results]);

    return { results, scanning, scanItems, getStatus };
}
