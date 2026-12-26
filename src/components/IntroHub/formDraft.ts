// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/** What the user can change in a connection form, as the form holds it. */
export interface FormDraftValues {
    protocol?: string;
    providerId?: string;
    /** What the form also reads by itself after it opened: the stored password
     *  and keys, the attached device. */
    loaded?: unknown;
    /** The credentials of every connection mode are kept, not of this one only. */
    persistModeCredentials?: boolean;
    [field: string]: unknown;
}

/** One text per meaning: key order and empty fields do not make a change. */
function canonical(value: unknown): string {
    return JSON.stringify(value, (_key, v) => {
        if (v === '' || v === null) return undefined;
        if (typeof v !== 'object' || Array.isArray(v)) return v;
        const entries = Object.entries(v as Record<string, unknown>).filter(([, x]) => x !== '' && x !== null && x !== undefined);
        return Object.fromEntries(entries.sort(([a], [b]) => (a < b ? -1 : 1)));
    }) ?? '';
}

/**
 * Whether a form tab holds changes that closing it would lose.
 *
 * The form fills itself after it opens (stored password, provider defaults), so
 * the starting point follows its values until the user first acts in it; from
 * there on, what differs is the user's, but for the values still being loaded.
 * The values stay in memory only.
 */
export class FormDraft {
    private start: FormDraftValues = {};
    private now: FormDraftValues = {};
    /** The values as the current connection mode was entered. */
    private entered: FormDraftValues = {};
    private touched = false;
    private wasSettled = true;
    private otherModeEdited = false;
    private ownFieldsChanged = false;

    /** The form's current values. `settled` is false while it still loads the
     *  stored ones; `editing` is true for a saved profile. */
    update(values: FormDraftValues, { settled, editing }: { settled: boolean; editing: boolean }): void {
        // Choosing the protocol of a new connection fills in its defaults:
        // nothing has been written yet, so the choice alone is not a draft.
        if (!editing && values.protocol !== this.now.protocol && !this.isDirty()) this.touched = false;
        if (values.protocol !== this.now.protocol || values.providerId !== this.now.providerId) {
            // The form shows one mode at a time: what was changed in the one
            // being left no longer shows, and a save writes it all the same.
            const inFirstMode = this.now.protocol === this.start.protocol && this.now.providerId === this.start.providerId;
            if (this.touched && !inFirstMode && canonical(this.entered) !== canonical(this.now)) this.otherModeEdited = true;
            this.entered = values;
        }
        this.now = values;
        if (!this.touched) this.start = values;
        else if (!settled || !this.wasSettled) this.start = { ...this.start, loaded: values.loaded };
        this.wasSettled = settled;
    }

    /** The user pressed a key or a button in the form. */
    interact(): void {
        this.touched = true;
    }

    /** A part of the form that keeps its own fields says whether they changed. */
    setOwnFieldsChanged(changed: boolean): void {
        this.ownFieldsChanged = changed;
    }

    isDirty(): boolean {
        return this.ownFieldsChanged
            || (this.touched && canonical(this.start) !== canonical(this.now))
            || (this.otherModeEdited && !!this.now.persistModeCredentials);
    }
}
