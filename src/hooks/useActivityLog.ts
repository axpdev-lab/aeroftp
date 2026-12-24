// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Activity Log Hook
 * Centralized logging service for all app operations
 * 
 * Features:
 * - Type-safe operation logging
 * - Auto-cleanup (max 500 entries)
 * - Timestamp and status tracking
 * - Context provider for app-wide access
 */

import React, { useState, useCallback, createContext, useContext, useMemo, ReactNode } from 'react';

// ============================================================================
// Types
// ============================================================================

export type OperationType =
    | 'CONNECT'
    | 'DISCONNECT'
    | 'UPLOAD'
    | 'DOWNLOAD'
    | 'DELETE'
    | 'RENAME'
    | 'MOVE'
    | 'MKDIR'
    | 'NAVIGATE'
    | 'UPDATE'
    | 'ERROR'
    | 'INFO'
    | 'SUCCESS'
    | 'RESTORE'
    | 'PROFILE_SAVE'
    | 'PROFILE_DUPLICATE';

export type OperationStatus = 'pending' | 'running' | 'success' | 'error' | 'cancelled';

export interface LogEntry {
    id: string;
    timestamp: Date;
    operation: OperationType;
    status: OperationStatus;
    message: string;
    details?: string;
}

export interface ActivityLogContextValue {
    /** All log entries */
    entries: LogEntry[];

    /** Add a new log entry */
    log: (operation: OperationType, message: string, status?: OperationStatus, details?: string) => string;

    /** Update an existing log entry. An entry cleared or evicted meanwhile is
     *  left gone, unless `goneAs` names the operation to write it anew as: for
     *  an outcome no other entry tells. */
    updateEntry: (id: string, updates: Partial<Pick<LogEntry, 'status' | 'message' | 'details'>>, goneAs?: OperationType) => void;

    /** Clear all log entries */
    clear: () => void;

    /** Clear entries by operation type */
    clearByType: (operation: OperationType) => void;

    /** Get count of running operations */
    runningCount: number;

    /** Check if any operation is running */
    hasRunning: boolean;
}

// ============================================================================
// Constants
// ============================================================================

const MAX_ENTRIES = 500;
const ENTRY_ID_PREFIX = 'log_';
let entryCounter = 0;

// ============================================================================
// Context
// ============================================================================

const ActivityLogContext = createContext<ActivityLogContextValue | null>(null);

// ============================================================================
// Hook
// ============================================================================

/**
 * Hook to access the Activity Log context
 * Must be used within an ActivityLogProvider
 */
export function useActivityLog(): ActivityLogContextValue {
    const context = useContext(ActivityLogContext);
    if (!context) {
        throw new Error('useActivityLog must be used within an ActivityLogProvider');
    }
    return context;
}

/**
 * Internal hook for managing the activity log state
 */
function useActivityLogState(): ActivityLogContextValue {
    const [entries, setEntries] = useState<LogEntry[]>([]);

    // Generate unique entry ID
    const generateId = useCallback((): string => {
        entryCounter += 1;
        return `${ENTRY_ID_PREFIX}${Date.now()}_${entryCounter}`;
    }, []);

    // Add a new log entry
    const log = useCallback((
        operation: OperationType,
        message: string,
        status: OperationStatus = 'success',
        details?: string
    ): string => {
        const id = generateId();
        const entry: LogEntry = {
            id,
            timestamp: new Date(),
            operation,
            status,
            message,
            details,
        };

        setEntries(prev => {
            const newEntries = [...prev, entry];
            // Auto-cleanup: keep only the last MAX_ENTRIES
            if (newEntries.length > MAX_ENTRIES) {
                return newEntries.slice(-MAX_ENTRIES);
            }
            return newEntries;
        });

        return id;
    }, [generateId]);

    // Update an existing entry
    const updateEntry = useCallback((
        id: string,
        updates: Partial<Pick<LogEntry, 'status' | 'message' | 'details'>>,
        goneAs?: OperationType
    ): void => {
        setEntries(prev => {
            if (goneAs && !prev.some(entry => entry.id === id)) {
                const entry: LogEntry = { id, timestamp: new Date(), operation: goneAs, status: 'success', message: '', ...updates };
                return [...prev, entry].slice(-MAX_ENTRIES);
            }
            return prev.map(entry =>
                entry.id === id
                    ? { ...entry, ...updates }
                    : entry
            );
        });
    }, []);

    // Clear all entries
    const clear = useCallback((): void => {
        setEntries([]);
    }, []);

    // Clear entries by operation type
    const clearByType = useCallback((operation: OperationType): void => {
        setEntries(prev => prev.filter(entry => entry.operation !== operation));
    }, []);

    // Computed values
    const runningCount = useMemo(() =>
        entries.filter(e => e.status === 'running' || e.status === 'pending').length,
        [entries]
    );

    const hasRunning = runningCount > 0;

    return {
        entries,
        log,
        updateEntry,
        clear,
        clearByType,
        runningCount,
        hasRunning,
    };
}

// ============================================================================
// Provider Component
// ============================================================================

interface ActivityLogProviderProps {
    children: ReactNode;
}

export function ActivityLogProvider({ children }: ActivityLogProviderProps): React.ReactElement {
    const value = useActivityLogState();

    return React.createElement(
        ActivityLogContext.Provider,
        { value },
        children
    );
}

// ============================================================================
// Utility Functions
// ============================================================================

/**
 * Get the Lucide icon name for an operation type
 * Icons are rendered in ActivityLogPanel component
 */
export function getOperationIcon(operation: OperationType): string {
    const icons: Record<OperationType, string> = {
        CONNECT: 'plug',
        DISCONNECT: 'unplug',
        UPLOAD: 'upload',
        DOWNLOAD: 'download',
        DELETE: 'trash-2',
        RENAME: 'pencil',
        MOVE: 'move',
        MKDIR: 'folder-plus',
        NAVIGATE: 'folder-open',
        UPDATE: 'refresh-cw',
        ERROR: 'alert-circle',
        INFO: 'info',
        SUCCESS: 'check-circle',
        RESTORE: 'rotate-ccw',
        PROFILE_SAVE: 'server',
        PROFILE_DUPLICATE: 'copy',
    };
    return icons[operation];
}

/**
 * Format timestamp for display
 */
export function formatTimestamp(date: Date): string {
    return date.toLocaleTimeString('it-IT', {
        hour: '2-digit',
        minute: '2-digit',
        second: '2-digit',
    });
}

export default useActivityLog;
