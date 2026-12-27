// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { act, useCallback, useMemo, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import english from '../../i18n/locales/en.json';
import { GuardedCloseConfirm } from '../GuardedCloseConfirm';
import { useFormTabClose } from './useFormTabClose';
import introHub from './IntroHub.tsx?raw';
import header from './IntroHubHeader.tsx?raw';
import screenSource from '../ConnectionScreen.tsx?raw';

vi.mock('../../i18n', () => ({
    useTranslation: () => (key: string) => key.split('.').reduce<unknown>(
        (value, part) => (value as Record<string, unknown>)?.[part], english.translations,
    ) as string,
}));

type Save = 'ok' | 'fails' | 'asks' | 'disabled' | 'none';
const texts = english.translations.modalGuard;
let host: HTMLDivElement;
let root: Root;
let api: ReturnType<typeof useFormTabClose>;
let active: string;
let saved: string[];

function Hub({ saves }: { saves: Record<string, Save> }) {
    const [tabs, setTabs] = useState(Object.keys(saves));
    const [front, setFront] = useState('');
    const [asked, setAsked] = useState('');
    const close = useCallback((id: string) => setTabs((all) => all.filter((x) => x !== id)), []);
    const ids = useMemo(() => tabs, [tabs]);
    api = useFormTabClose({ tabIds: ids, close, activate: setFront });
    active = front;
    return (
        <>
            {tabs.map((id) => (
                <div key={id} data-form-tab-id={id} onPointerDownCapture={() => api.interact(id)}>
                    {/* The form's own body takes no input while it is saved. */}
                    {asked === id && <div ref={(body) => body?.setAttribute('inert', '')} />}
                    {saves[id] !== 'none' && (
                        <button data-form-save disabled={saves[id] === 'disabled'} onClick={() => { saved.push(id); if (saves[id] === 'ok') close(id); if (saves[id] === 'asks') setAsked(id); }}>form</button>
                    )}
                    {asked === id && [true, false].map((yes) => (
                        <button key={String(yes)} data-answer={String(yes)} onClick={() => { setAsked(''); if (yes) close(id); }}>answer</button>
                    ))}
                </div>
            ))}
            {api.asking && (
                <GuardedCloseConfirm key={api.asking} kind={api.kind} canAbort={false} saveState={api.saveState} onSave={api.save} onKeep={api.keep} onConfirm={api.discard} />
            )}
        </>
    );
}

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    saved = [];
    host = document.createElement('div');
    document.body.appendChild(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const mount = async (saves: Record<string, Save>, dirty: string[]) => {
    await act(async () => root.render(<Hub saves={saves} />));
    for (const id of dirty) api.draftOf(id).setOwnFields('dirty');
};
const open = () => [...host.querySelectorAll('[data-form-tab-id]')].map((el) => el.getAttribute('data-form-tab-id'));
const dialog = () => host.querySelector('[role="alertdialog"]');
const labels = () => [...(dialog()?.querySelectorAll('button') ?? [])].map((b) => b.textContent);
const press = (label: string) => act(async () => {
    [...dialog()!.querySelectorAll('button')].find((b) => b.textContent === label)!.click();
});
const close = (...ids: string[]) => act(async () => api.requestClose(ids));

describe('closing connection form tabs', () => {
    it('closes a tab without changes at once', async () => {
        await mount({ a: 'ok' }, []);
        await close('a');
        expect(open()).toEqual([]);
        expect(dialog()).toBeNull();
    });

    it('asks before losing changes, with the tab in front', async () => {
        await mount({ a: 'ok', b: 'ok' }, ['b']);
        await close('b');
        expect(open()).toEqual(['a', 'b']);
        expect(active).toBe('b');
        expect(labels()).toEqual([texts.keepEditing, texts.discardAndClose, 'Save']);
        await press(texts.keepEditing);
        expect(dialog()).toBeNull();
        expect(open()).toEqual(['a', 'b']);
        await close('b');
        await press(texts.discardAndClose);
        expect(open()).toEqual(['a']);
        expect(saved).toEqual([]);
    });

    it('asks about a password changed while the key file was still being read', async () => {
        await mount({ a: 'ok' }, []);
        const draft = api.draftOf('a');
        const show = (password: string, aeroCryptKeyfilePath: string, settled: boolean) =>
            draft.update({ protocol: 'sftp', loaded: { password, aeroCryptKeyfilePath } }, { settled, editing: true });
        show('stored', '', false);
        await act(async () => {
            host.querySelector('[data-form-tab-id="a"]')!.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
            // In the task of the event, as the form shows it.
            show('typed', '', false);
        });
        await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
        // Closed before the reading ends, then after it.
        await close('a');
        expect(open()).toEqual(['a']);
        await press(texts.keepEditing);
        show('typed', '/key', true);
        await close('a');
        expect(open()).toEqual(['a']);
        expect(dialog()).not.toBeNull();
    });

    it('saves through the Save of the form', async () => {
        await mount({ a: 'ok' }, ['a']);
        await close('a');
        await press('Save');
        expect(saved).toEqual(['a']);
        expect(open()).toEqual([]);
        expect(dialog()).toBeNull();
    });

    it('keeps the tab of a save that failed, and closes nothing after it', async () => {
        await mount({ a: 'fails', b: 'ok' }, ['a', 'b']);
        await close('a', 'b');
        await press('Save');
        expect(open()).toEqual(['a', 'b']);
        expect(dialog()).toBeNull();
        // The user goes on in the form and later closes it: b is not asked about.
        await act(async () => {
            host.querySelector('[data-form-tab-id="a"]')!.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
        });
        await close('a');
        await press(texts.discardAndClose);
        expect(open()).toEqual(['b']);
        expect(dialog()).toBeNull();
    });

    // Save of a Proton Drive profile with another mode asks before it writes.
    it.each([[true, ['b'], true], [false, ['a', 'b'], false]])('goes on with the other tabs after a save that asked first, if it was confirmed (%s)', async (yes, left, nextAsked) => {
        await mount({ a: 'asks', b: 'ok' }, ['a', 'b']);
        await close('a', 'b');
        await press('Save');
        expect(dialog()).toBeNull();
        const answer = host.querySelector<HTMLButtonElement>(`[data-answer="${yes}"]`)!;
        await act(async () => {
            answer.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
            answer.click();
        });
        expect(open()).toEqual(left);
        expect(!!dialog()).toBe(nextAsked);
    });

    it('says why there is no Save when the form refuses it', async () => {
        await mount({ a: 'disabled', b: 'none' }, ['a', 'b']);
        await close('a');
        expect(dialog()!.textContent).toContain(texts.dirtyBodySaveBlocked);
        expect(labels()).toEqual([texts.keepEditing, texts.discardAndClose]);
        await close('b');
        expect(dialog()!.textContent).toContain(texts.dirtyBody);
        expect(labels()).toEqual([texts.keepEditing, texts.discardAndClose]);
    });

    it('says that an operation under way goes on, and offers no Save', async () => {
        await mount({ a: 'none' }, []);
        api.draftOf('a').setOwnFields('busy');
        await close('a');
        expect(open()).toEqual(['a']);
        expect(dialog()!.textContent).toContain(texts.busyBodyKeepsRunning);
        expect(labels()).not.toContain('Save');
    });

    it('asks about each unsaved tab in turn when all are closed', async () => {
        await mount({ a: 'ok', b: 'ok', c: 'ok' }, ['a', 'c']);
        await close('a', 'b', 'c');
        expect(open()).toEqual(['a', 'c']);
        expect(active).toBe('a');
        await press('Save');
        expect(active).toBe('c');
        await press(texts.keepEditing);
        expect(open()).toEqual(['c']);
    });

    // ConnectionScreen has no render harness: these read the source.
    it('is the way every close asked by the user goes', () => {
        expect(header).not.toMatch(/onCloseFormTab\b|onCloseAllFormTabs/);
        expect(introHub).toContain('onCloseFormTabs={requestCloseFormTabs}');
        expect(introHub).toContain('requestCloseFormTabs([activeTab]);');
        // A form being saved keeps the app from quitting under it.
        expect(introHub).toContain("isSaving(id) ? 'busy' : draftOf(id).guard(include)");
        // The only direct closes are after a connect and after a save.
        expect(introHub.match(/handleCloseFormTab\(/g)).toHaveLength(2);
        // Every button that runs the form's save can be found by the dialog.
        const saves = screenSource.match(/onClick=\{(?:saveOverride \|\| )?handleConnectAndSave\}/g) ?? [];
        expect(saves).toHaveLength(3);
        expect(screenSource.match(/data-form-save=\{savesProfile[^}]*\}\n\s+onClick=\{(?:saveOverride \|\| )?handleConnectAndSave\}/g)).toHaveLength(saves.length);
    });
});
