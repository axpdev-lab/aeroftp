// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { FormDraft } from './formDraft';

const EDIT = { settled: true, editing: true };
const NEW = { settled: true, editing: false };

describe('FormDraft', () => {
    it('does not take what the form fills in by itself for a change', () => {
        const draft = new FormDraft();
        draft.update({ protocol: 'sftp', loaded: { password: '' } }, { settled: false, editing: true });
        // A click while the stored password is still being read. It arrives
        // with the end of the reading, or just before it.
        draft.interact();
        draft.update({ protocol: 'sftp', loaded: { password: 'stored' } }, EDIT);
        expect(draft.isDirty()).toBe(false);
        draft.update({ protocol: 'sftp', loaded: { password: 'typed' } }, EDIT);
        expect(draft.isDirty()).toBe(true);
    });

    it('keeps what was typed while the stored values were still being read', () => {
        const draft = new FormDraft();
        draft.update({ protocol: 'sftp', name: 'NAS', loaded: {} }, { settled: false, editing: true });
        draft.interact();
        draft.update({ protocol: 'sftp', name: 'NAS 2', loaded: {} }, { settled: false, editing: true });
        draft.update({ protocol: 'sftp', name: 'NAS 2', loaded: { password: 'stored' } }, EDIT);
        expect(draft.isDirty()).toBe(true);
    });

    it('remembers a change made in another mode of the same provider, when a save writes it', () => {
        const visit = (typed: string, persistModeCredentials: boolean) => {
            const draft = new FormDraft();
            const api = { protocol: 'filen', loaded: { password: 'one' }, persistModeCredentials };
            draft.update(api, EDIT);
            draft.interact();
            draft.update({ ...api, protocol: 's3', loaded: { password: 'two' } }, EDIT);
            draft.update({ ...api, protocol: 's3', loaded: { password: typed } }, EDIT);
            draft.update(api, EDIT);
            return draft.isDirty();
        };
        expect(visit('three', true)).toBe(true);
        expect(visit('two', true)).toBe(false);
        expect(visit('three', false)).toBe(false);
    });

    it('sees a change, and that it was undone', () => {
        const draft = new FormDraft();
        draft.update({ protocol: 'sftp', name: 'NAS', options: { a: 1, b: 2 } }, EDIT);
        draft.interact();
        draft.update({ protocol: 'sftp', name: 'NAS 2', options: { a: 1, b: 2 } }, EDIT);
        expect(draft.isDirty()).toBe(true);
        draft.update({ protocol: 'sftp', name: 'NAS', options: { b: 2, a: 1, c: '' } }, EDIT);
        expect(draft.isDirty()).toBe(false);
    });

    it('sees a check mark taken off a field that was not set', () => {
        const draft = new FormDraft();
        draft.update({ options: {} }, EDIT);
        draft.interact();
        draft.update({ options: { verify: false } }, EDIT);
        expect(draft.isDirty()).toBe(true);
    });

    it('does not count the choice of a protocol alone in a new connection', () => {
        const draft = new FormDraft();
        draft.update({ protocol: undefined }, NEW);
        draft.interact();
        draft.update({ protocol: 'sftp', port: 22 }, NEW);
        draft.update({ protocol: 'sftp', port: 22, options: { timeout: 30 } }, NEW);
        expect(draft.isDirty()).toBe(false);
        draft.interact();
        draft.update({ protocol: 'sftp', port: 22, server: 'nas.local' }, NEW);
        expect(draft.isDirty()).toBe(true);
        // What was written stays a draft when the protocol changes after it.
        draft.update({ protocol: 'ftp', port: 21, server: 'nas.local' }, NEW);
        expect(draft.isDirty()).toBe(true);
    });

    it('counts a protocol change in a saved profile', () => {
        const draft = new FormDraft();
        draft.update({ protocol: 'ftp', port: 21 }, EDIT);
        draft.interact();
        draft.update({ protocol: 'sftp', port: 22 }, EDIT);
        expect(draft.isDirty()).toBe(true);
    });

    it('follows a part that keeps its own fields', () => {
        const draft = new FormDraft();
        draft.update({ protocol: 'peer' }, EDIT);
        draft.setOwnFieldsChanged(true);
        expect(draft.isDirty()).toBe(true);
        draft.setOwnFieldsChanged(false);
        expect(draft.isDirty()).toBe(false);
    });
});
