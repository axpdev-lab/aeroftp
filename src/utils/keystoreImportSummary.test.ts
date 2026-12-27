// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)
//
// Tests for the message shown after a keystore backup import: every part of
// the import that failed or needs a restart must reach the user.

import { describe, expect, it } from 'vitest';
import { databasesLeftAsTheyWere, keystoreImportModalResult, keystoreImportSummary } from './keystoreImportSummary';

// Echo the key and its parameters, so the assertions read what was asked for.
const t = (key: string, params?: Record<string, string | number>) => {
    const shown = Object.entries(params ?? {})
        .map(([k, v]) => `${k}=${v}`)
        .join(',');
    return shown ? `${key}(${shown})` : key;
};

describe('keystoreImportSummary', () => {
    it('translates only the partition restore code and keeps the backend detail after its line', () => {
        const summary = (profileDecisionsError: string) => keystoreImportSummary(
            { imported: 3, skipped: 0, profileDecisionsError }, null, t, { reviewed: false },
        );
        expect(summary('PARTITION_NOT_RESTORED').text).toBe(
            'settings.keystoreImported(imported=3,skipped=0). settings.keystorePartitionNotRestored',
        );
        const warning = summary('PARTITION_NOT_RESTORED: what the translation says\nfailed to restore key_42');
        expect(warning.type).toBe('info');
        expect(warning.text).toContain('settings.keystorePartitionNotRestored failed to restore key_42.');
        expect(warning.text).not.toContain('what the translation says');
        expect(summary('PARTITION_NOT_RESTORED_OTHER').text).toContain('settings.keystoreListMergeFailed(error=PARTITION_NOT_RESTORED_OTHER.)');
    });

    it('reports a clean import as a success', () => {
        expect(keystoreImportSummary({ imported: 12, skipped: 1 }, null, t)).toEqual({
            type: 'success',
            text: 'settings.keystoreImported(imported=12,skipped=1)',
        });
    });

    it('names the restored servers whose security options were put back to safe', () => {
        const summary = keystoreImportSummary({
            imported: 4, skipped: 0,
            securityReset: [{ name: 'lab', keys: ['trustUnknownHosts', 'verifyCert'] }],
        }, null, t);
        expect(summary.text).toContain(
            'settings.keystoreSecurityReset(count=1,details=lab (settings.importSecurityUnknownHostKeys, settings.importSecurityVerifyCert))',
        );
    });

    it('reports reset failures instead of hiding them in logs', () => {
        const summary = keystoreImportSummary({ imported: 2, skipped: 0, securityResetFailed: 1 }, null, t);
        expect(summary.type).toBe('info');
        expect(summary.text).toContain('settings.keystoreSecurityResetFailed(count=1)');
    });

    it('reports the quarantined database and carries its path into the result modal', () => {
        const result = {
            imported: 2, skipped: 0,
            securityResetQuarantine: '/tmp/user_partitions.db.security-reset-failed-test',
        };
        const summary = keystoreImportSummary(result, null, t);
        expect(summary.type).toBe('info');
        expect(summary.text).toContain('settings.keystoreSecurityResetQuarantine(path=/tmp/user_partitions.db.security-reset-failed-test)');
        expect(keystoreImportModalResult(result)).toEqual(result);
    });

    it('carries reset details and failures into the Settings result modal', () => {
        const result = {
            imported: 2, skipped: 0,
            securityReset: [{ name: 'lab', keys: ['trustUnknownHosts'] }],
            securityResetFailed: 1,
        };
        expect(keystoreImportModalResult(result)).toEqual(result);
        expect(keystoreImportModalResult({ imported: 2, skipped: 0 })).toBeNull();
    });

    it('reports the databases that could not be restored, by name', () => {
        const summary = keystoreImportSummary({ imported: 12, skipped: 0, sqliteDbsFailed: ['ai_chat.db', 'file_tags.db'] }, null, t);
        expect(summary.type).toBe('info');
        expect(summary.text).toContain('settings.keystoreDatabasesFailed(names=ai_chat.db, file_tags.db)');
    });

    it('does not say that a database the import could not undo keeps what it held', () => {
        const result = {
            imported: 12, skipped: 0,
            sqliteDbsFailed: ['ai_chat.db', 'user_partitions.db'],
            sqliteDbsNotKept: [{ name: 'user_partitions.db', detail: 'user_partitions.db still holds the backup' }],
        };
        const summary = keystoreImportSummary(result, null, t);
        expect(summary.type).toBe('info');
        expect(summary.text).toBe(
            'settings.keystoreImported(imported=12,skipped=0). settings.keystoreDatabasesFailed(names=ai_chat.db) user_partitions.db still holds the backup.',
        );
        expect(databasesLeftAsTheyWere(result)).toEqual(['ai_chat.db']);
        expect(keystoreImportModalResult(result)).toEqual(result);
    });

    it('reports preferences that could not be restored, with the error', () => {
        const summary = keystoreImportSummary({ imported: 12, skipped: 0 }, 'QuotaExceededError', t);
        expect(summary.type).toBe('info');
        expect(summary.text).toContain('settings.keystorePreferencesFailed(error=QuotaExceededError.)');
    });

    it('keeps reporting a restart and a failed profile decision', () => {
        const summary = keystoreImportSummary(
            { imported: 3, skipped: 0, requiresRestart: true, profileDecisionsError: 'locked' },
            null,
            t,
        );
        expect(summary.type).toBe('info');
        expect(summary.text).toBe(
            'settings.keystoreImported(imported=3,skipped=0). settings.keystoreDecisionsFailed(error=locked.) settings.keystoreRestartRequired',
        );
    });

    it('reports a failed default plan as an unmerged list, not as choices that failed', () => {
        // B1 (4.2.1): with no review the user made no choices; the default
        // plan the import applied on its own is what failed.
        const summary = keystoreImportSummary(
            { imported: 3, skipped: 0, profileDecisionsError: 'locked' },
            null,
            t,
            { reviewed: false },
        );
        expect(summary.type).toBe('info');
        expect(summary.text).toBe(
            'settings.keystoreImported(imported=3,skipped=0). settings.keystoreListMergeFailed(error=locked.)',
        );
        // A reviewed import keeps naming the user's choices.
        expect(keystoreImportSummary(
            { imported: 3, skipped: 0, profileDecisionsError: 'locked' }, null, t, { reviewed: true },
        ).text).toContain('settings.keystoreDecisionsFailed(error=locked.)');
    });

    it('says when the backup partition was left out of the restore', () => {
        const summary = keystoreImportSummary(
            { imported: 2, skipped: 1, profilePartitionSkipped: true }, null, t, { reviewed: false },
        );
        expect(summary.type).toBe('info');
        expect(summary.text).toBe(
            'settings.keystoreImported(imported=2,skipped=1). settings.keystorePartitionSkipped',
        );
    });

    it('ends an error with a full stop, so the next note does not run into it', () => {
        const summary = keystoreImportSummary(
            { imported: 1, skipped: 0, requiresRestart: true },
            'QuotaExceededError: The quota has been exceeded',
            t,
        );
        expect(summary.text).toContain('(error=QuotaExceededError: The quota has been exceeded.) settings.keystoreRestartRequired');
        // An error that already ends a sentence is left as it is.
        expect(keystoreImportSummary({ imported: 1, skipped: 0 }, 'Disk full.', t).text)
            .toContain('(error=Disk full.)');
    });

    it('treats re-keyed accounts as information, and unreadable ones as a warning', () => {
        expect(keystoreImportSummary({ imported: 1, skipped: 0, userPartitionsRekeyed: 2 }, null, t).type).toBe('success');
        expect(keystoreImportSummary({ imported: 1, skipped: 0, userPartitionsUnreadable: 1 }, null, t).type).toBe('info');
    });
});
