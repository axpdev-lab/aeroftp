// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import type { GuardKind } from '../../hooks/useGuardedClose';

/** Quit can disregard just the draft revisions the user agreed to discard. */
export type FormsGuard = (include?: (revision: symbol) => boolean) => GuardKind | null;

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

const isGroup = (value: unknown): value is Record<string, unknown> =>
    typeof value === 'object' && value !== null && !Array.isArray(value);

/** `start` with what the form read by itself between `before` and `now`: a
 *  field that did not move in between keeps the starting point it had. */
function withLoaded(start: unknown, before: unknown, now: unknown): unknown {
    if (canonical(before) === canonical(now)) return start;
    if (!isGroup(now)) return now;
    const from = isGroup(start) ? start : {};
    const was = isGroup(before) ? before : {};
    return Object.fromEntries([...new Set([...Object.keys(from), ...Object.keys(was), ...Object.keys(now)])]
        .map((key) => [key, withLoaded(from[key], was[key], now[key])]));
}

/** `values` with the fields of `chosen` in it. */
const withChosen = (values: unknown, chosen: unknown): unknown => isGroup(chosen)
    ? { ...(isGroup(values) ? values : {}), ...Object.fromEntries(Object.entries(chosen)
        .map(([key, value]) => [key, withChosen(isGroup(values) ? values[key] : undefined, value)])) }
    : chosen;

const modeOf = ({ protocol, providerId }: FormDraftValues): string => `${protocol ?? ''}:${providerId ?? ''}`;

/** What a connection mode keeps for itself. */
const ofMode = ({ server, port, username, loaded }: FormDraftValues): string => canonical({ server, port, username, loaded });

/**
 * Whether a form tab holds changes that closing it would lose.
 *
 * The form fills itself after it opens (stored password, provider defaults), so
 * the starting point follows its values until the user first acts in it; from
 * there on, what differs is the user's, but for what the form reads by itself:
 * a value that changes while it loads, with no key or button pressed before.
 * The values stay in memory only.
 */
export class FormDraft {
    private start: FormDraftValues = {};
    private now: FormDraftValues = {};
    /** Each connection mode after the first: as it was entered, and as it was left. */
    private modes = new Map<string, { entered: string; left: string }>();
    // Allocate only when Quit takes a snapshot. Never retain credentials in it.
    private revision?: symbol;
    private touched = false;
    /** The user is acting: what changes meanwhile is theirs. */
    private acted = false;
    private wasSettled = true;
    private ownFields: GuardKind | null = null;

    /** The form's current values. `settled` is false while it still loads the
     *  stored ones; `editing` is true for a saved profile. */
    update(values: FormDraftValues, { settled, editing }: { settled: boolean; editing: boolean }): void {
        // Choosing the protocol of a new connection fills in its defaults:
        // nothing has been written yet, so the choice alone is not a draft.
        if (!editing && values.protocol !== this.now.protocol && !this.isDirty()) this.touched = false;
        if (modeOf(values) !== modeOf(this.now)) {
            // The form shows one mode at a time: what was changed in the one
            // being left no longer shows, and a save writes it all the same.
            const left = this.modes.get(modeOf(this.now));
            if (left) left.left = ofMode(this.now);
            // Entered again, a mode shows what it was left with.
            if (this.touched && modeOf(values) !== modeOf(this.start) && !this.modes.has(modeOf(values))) {
                this.modes.set(modeOf(values), { entered: ofMode(values), left: ofMode(values) });
            }
        }
        if (!this.touched) this.start = values;
        else if (!this.acted && (!settled || !this.wasSettled)) {
            this.start = { ...this.start, loaded: withLoaded(this.start.loaded, this.now.loaded, values.loaded) };
        }
        if (this.revision && canonical(this.now) !== canonical(values)) this.revision = undefined;
        this.now = values;
        this.wasSettled = settled;
    }

    /** The user pressed a key or a button in the form. */
    interact(): void {
        this.revision = undefined;
        this.touched = true;
        this.acted = true;
        // The form shows what an event did before the next task runs. After
        // it, a value that arrives was read by the form.
        setTimeout(() => { this.acted = false; }, 0);
    }

    /** The user chose these loaded values in a dialog of the system: it answers
     *  long after the press, maybe while the form still reads the stored ones. */
    choose(loaded: Record<string, unknown>): void {
        this.revision = undefined;
        this.touched = true;
        this.now = { ...this.now, loaded: withChosen(this.now.loaded, loaded) };
    }

    /** A part of the form that keeps its own fields says whether they changed
     *  ('dirty'), or that it is working on them ('busy'). */
    setOwnFields(guard: GuardKind | null): void {
        if (this.ownFields !== guard) this.revision = undefined;
        this.ownFields = guard;
    }

    /** What closing now would interrupt or lose. */
    guard(include?: (revision: symbol) => boolean): GuardKind | null {
        if (this.ownFields === 'busy') return 'busy';
        const changed = this.ownFields === 'dirty'
            || (this.touched && canonical(this.start) !== canonical(this.now))
            || (!!this.now.persistModeCredentials && [...this.modes].some(([mode, { entered, left }]) => mode !== modeOf(this.now) && entered !== left));
        if (!changed) return null;
        return !include || include(this.revision ??= Symbol()) ? 'dirty' : null;
    }

    isDirty(): boolean {
        return this.guard() !== null;
    }
}
