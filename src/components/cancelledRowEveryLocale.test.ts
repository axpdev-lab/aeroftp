// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//
// Row 140: a row the user stopped is known by its `cancelled` marker, never by
// its label. The label is translated, so the old text checks ("cancelled",
// "Stopped by user", "cancel") missed it in Italian, German, French and more:
// "Retry all failed" re-ran stopped rows and the journal saved them as failed,
// so they came back after a restart. Checked here with every locale's label.

import { describe, expect, it } from 'vitest';
import type { TransferItem } from './TransferQueue';
import { cancelTransfer, retryAllFailed, stopItems, updateTransferStatus } from './transferQueueActions';
import {
    buildJournalEntries,
    isRestorableJournalEntry,
    type JournalDescriptorFields,
} from '../utils/transferQueueJournal';
import { translationsInEveryLanguage } from '../i18n/I18nContext';

const LOCALES = import.meta.glob<{ translations: { transfer: { cancelledByUser: string; restoredRowsRefused: string } } }>(
    '../i18n/locales/*.json',
    { eager: true, import: 'default' },
);

const LABELS = Object.entries(LOCALES).map(([path, locale]) => ({
    language: path.replace(/^.*\/(.+)\.json$/, '$1'),
    label: locale.translations.transfer.cancelledByUser,
}));

const row = (id: string): TransferItem => ({
    id,
    filename: `${id}.bin`,
    path: `/${id}.bin`,
    size: 1,
    type: 'upload',
    status: 'transferring',
});

const descriptor = (filename: string): JournalDescriptorFields => ({
    direction: 'upload',
    local_path: `/local/${filename}`,
    remote_path: `/remote/${filename}`,
    profile_id: 'p1',
    filename,
    size: 1,
    is_folder: false,
});

describe('a stopped row, in every language', () => {
    it('covers every locale file', () => {
        expect(LABELS.length).toBe(47);
        for (const { language, label } of LABELS) {
            expect(label, language).toBeTruthy();
        }
    });

    it.each(LABELS)('$language: Retry all failed leaves the stopped row alone', ({ label }) => {
        let items = [row('stopped'), row('failed')];
        items = cancelTransfer(items, 'stopped', label);
        items = updateTransferStatus(items, 'failed', 'error', undefined, 'Connection reset');
        const { next, ids } = retryAllFailed(items, () => true);
        expect(ids).toEqual(['failed']);
        expect(next.find(item => item.id === 'stopped')).toMatchObject({ status: 'error', error: label, cancelled: true });
    });

    it.each(LABELS)('$language: the journal saves the stopped row as cancelled', ({ label }) => {
        const items = cancelTransfer([row('stopped')], 'stopped', label);
        const [entry] = buildJournalEntries(items, new Map([['stopped', descriptor('stopped.bin')]]));
        expect(entry.status).toBe('cancelled');
        expect(isRestorableJournalEntry(entry)).toBe(false);
    });

    it.each(LABELS)('$language: an entry an older build saved as failed with the label stays out', ({ label }) => {
        const legacy = new Set(translationsInEveryLanguage('transfer.cancelledByUser'));
        expect(isRestorableJournalEntry({ status: 'failed', last_error: label }, legacy)).toBe(false);
        // A real failure of that older build still comes back.
        expect(isRestorableJournalEntry({ status: 'failed', last_error: 'Connection reset' }, legacy)).toBe(true);
    });
});

// The notice said that no file was changed, which only the restore can promise:
// a transfer the older build left half way may have left half a file.
describe('the notice about rows that were not restored', () => {
    const notice = (language: string) => LOCALES[`../i18n/locales/${language}.json`].translations.transfer.restoredRowsRefused;

    it('warns of a file left incomplete', () => {
        expect(notice('en')).toContain('incomplete');
        expect(notice('en')).not.toContain('No file was changed');
        expect(notice('it')).toContain('incompleto');
    });

    // A profile saved in two accounts leaves the server known and the owner not.
    it('names the account beside the server', () => {
        expect(notice('en')).toContain('server or account');
        expect(notice('it')).toContain('server o account');
    });

    // CodeRabbit on #1796: the rows can be of this version too, queued without an account.
    it('does not say that an earlier version left them', () => {
        expect(notice('en')).not.toContain('version');
        expect(notice('it')).not.toContain('version');
    });

    it('keeps the count in every language', () => {
        for (const { language } of LABELS) expect(notice(language).split('{count}'), language).toHaveLength(2);
    });
});

describe('Stop and Stop all', () => {
    it('mark the rows they stop, and Retry all failed skips them', () => {
        const pending = { ...row('p'), status: 'pending' as const };
        const done = { ...row('d'), status: 'completed' as const };
        const stopped = stopItems([pending, row('t'), done], ['pending', 'transferring'], 'Stopped by user');
        expect(stopped.map(item => item.cancelled)).toEqual([true, true, undefined]);
        expect(retryAllFailed(stopped, () => true).ids).toEqual([]);
    });

    it('a row that already settled keeps its outcome', () => {
        const failed = updateTransferStatus([row('x')], 'x', 'error', undefined, 'Disk full');
        expect(cancelTransfer(failed, 'x', 'Annullato dall\'utente')[0]).toMatchObject({ error: 'Disk full' });
        expect(cancelTransfer(failed, 'x', 'Annullato dall\'utente')[0].cancelled).toBeUndefined();
    });
});
