// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useCallback, useEffect, useRef, useState } from 'react';
import type { GuardKind } from '../../hooks/useGuardedClose';
import { FormDraft } from './formDraft';

/** `ready`: the form's Save can be pressed. `blocked`: it is there but refuses
 *  the form as it is. `none`: this form has no plain Save (a sign-in, a mode
 *  change that asks between a copy and a conversion, a form that connects
 *  without saving). */
export type FormSaveState = 'ready' | 'blocked' | 'none';

interface Options {
    /** Ids of the open form tabs. */
    tabIds: readonly string[];
    /** Close a tab at once. */
    close: (id: string) => void;
    /** Bring a tab to the front. */
    activate: (id: string) => void;
}

const saveButton = (id: string): HTMLButtonElement | null =>
    document.querySelector<HTMLButtonElement>(`[data-form-tab-id="${id}"] button[data-form-save]`);

/** A save under way closes the tab itself, or gives the form back. */
export const isSaving = (id: string): boolean => !!document.querySelector(`[data-form-tab-id="${id}"] [inert]`);

/**
 * Closes form tabs, asking first for each one with unsaved changes. Saving goes
 * through the form's own Save button, so it applies the same checks: a save that
 * fails leaves the tab open with the form's message.
 */
export function useFormTabClose({ tabIds, close, activate }: Options) {
    const draftsRef = useRef(new Map<string, FormDraft>());
    const [queue, setQueue] = useState<string[]>([]);
    const [saving, setSaving] = useState(false);
    const current: string | undefined = queue[0];
    const currentOpen = current !== undefined && tabIds.includes(current);

    const draftOf = useCallback((id: string): FormDraft => {
        let draft = draftsRef.current.get(id);
        if (!draft) {
            draft = new FormDraft();
            draftsRef.current.set(id, draft);
        }
        return draft;
    }, []);

    useEffect(() => {
        for (const id of draftsRef.current.keys()) if (!tabIds.includes(id)) draftsRef.current.delete(id);
    }, [tabIds]);

    const requestClose = useCallback((asked: readonly string[]) => {
        const ids = asked.filter((id) => !isSaving(id));
        if (ids.length === 0) return;
        const unsaved = ids.filter((id) => draftOf(id).isDirty());
        for (const id of ids) if (!unsaved.includes(id)) close(id);
        setSaving(false);
        setQueue(unsaved);
    }, [draftOf, close]);

    // The tab in question comes to the front, so the user sees what is at
    // stake; once it is gone, the next one is asked about.
    useEffect(() => {
        if (current === undefined) return;
        if (currentOpen) {
            activate(current);
            return;
        }
        setSaving(false);
        setQueue((ids) => ids.slice(1));
    }, [current, currentOpen, activate]);

    const keep = useCallback(() => setQueue([]), []);
    const discard = useCallback(() => { if (current !== undefined) close(current); }, [current, close]);
    const save = useCallback(() => {
        if (current === undefined) return;
        setSaving(true);
        saveButton(current)?.click();
    }, [current]);

    /** The user acted in the form of `id`. After a save that did not close the
     *  tab, that ends the request: a later save must not close other tabs. The
     *  answer to a question of the save itself is part of it, and ends nothing. */
    const interact = useCallback((id: string) => {
        draftOf(id).interact();
        if (saving && !isSaving(id)) {
            setSaving(false);
            setQueue([]);
        }
    }, [draftOf, saving]);

    const asking = currentOpen && !saving ? current : undefined;
    const button = asking === undefined ? null : saveButton(asking);
    // An operation under way in the form goes on after the tab is closed.
    const kind: GuardKind = (asking === undefined ? null : draftOf(asking).guard()) ?? 'dirty';
    const saveState: FormSaveState = !button ? 'none' : button.disabled ? 'blocked' : 'ready';

    return { requestClose, draftOf, interact, asking, kind, saveState, keep, discard, save };
}
