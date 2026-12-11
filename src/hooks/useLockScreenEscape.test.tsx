// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// While a lock screen is shown, Escape is the lock's: a dialog behind it that
// listens on the window must not close on an Escape pressed on the unlock form.
import { act, useRef, type KeyboardEvent as ReactKeyboardEvent } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useLockScreenEscape } from './useLockScreenEscape';
import { useEscapeClose } from './useEscapeClose';
import { useGuardedClose } from './useGuardedClose';

vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));
import { GuardedCloseConfirm } from '../components/GuardedCloseConfirm';

let root: Root;
let host: HTMLDivElement;
const behind = vi.fn();
const onBehind = (e: KeyboardEvent) => { if (e.key === 'Escape') behind(); };
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    behind.mockReset();
    window.addEventListener('keydown', onBehind);
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    window.removeEventListener('keydown', onBehind);
    await act(async () => root.unmount());
    document.body.replaceChildren();
});

function Lock({ onEscape, nested }: { onEscape: () => void; nested?: () => void }) {
    const ref = useRef<HTMLDivElement>(null);
    useLockScreenEscape(ref, onEscape);
    const onNestedKey = (e: ReactKeyboardEvent) => {
        if (e.key !== 'Escape') return;
        e.stopPropagation();
        nested?.();
    };
    return (
        <div ref={ref} role="dialog" aria-modal="true" data-focus-lock="true">
            <input id="password" type="password" />
            {nested && (
                <div role="dialog" aria-modal="true" onKeyDown={onNestedKey}>
                    <button id="nested-button">manage</button>
                </div>
            )}
        </div>
    );
}

const escape = (el: Element) => act(async () => {
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
});

it('Escape on the unlock form runs the lock action and never reaches a dialog behind it', async () => {
    const onEscape = vi.fn();
    await act(async () => root.render(<Lock onEscape={onEscape} />));
    const password = document.getElementById('password')!;
    password.focus();
    await escape(password);
    expect(onEscape).toHaveBeenCalledTimes(1);
    expect(behind).not.toHaveBeenCalled();
    // With no lock shown the same listener still gets Escape.
    await act(async () => root.render(<></>));
    await escape(document.body);
    expect(behind).toHaveBeenCalledTimes(1);
});

it('a dialog opened inside the lock gets Escape, and nothing behind the lock does', async () => {
    const onEscape = vi.fn();
    const nested = vi.fn();
    await act(async () => root.render(<Lock onEscape={onEscape} nested={nested} />));
    const button = document.getElementById('nested-button')!;
    button.focus();
    await escape(button);
    expect(nested).toHaveBeenCalledTimes(1);
    expect(onEscape).not.toHaveBeenCalled();
    expect(behind).not.toHaveBeenCalled();
});

it('a close confirmation left open behind the lock keeps its keys off the unlock form', async () => {
    const onKeep = vi.fn();
    const confirmHost = document.createElement('div');
    document.body.append(confirmHost);
    const confirmRoot = createRoot(confirmHost);
    await act(async () => confirmRoot.render(<GuardedCloseConfirm kind="dirty" canAbort={false} onKeep={onKeep} onConfirm={vi.fn()} />));
    await act(async () => root.render(<Lock onEscape={vi.fn()} />));
    const password = document.getElementById('password')!;
    password.focus();
    await escape(password);
    await act(async () => {
        password.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
    });
    expect(onKeep).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(password);
    await act(async () => confirmRoot.unmount());
});

function LockWithManager({ onEscape, onManager }: { onEscape: () => void; onManager: () => void }) {
    const ref = useRef<HTMLDivElement>(null);
    const managerRef = useRef<HTMLDivElement>(null);
    useLockScreenEscape(ref, onEscape);
    const onManagerKey = useEscapeClose(managerRef, onManager);
    return (
        <div ref={ref} role="dialog" aria-modal="true" data-focus-lock="true">
            <div onKeyDown={onManagerKey}>
                <button id="manager-backdrop">backdrop</button>
                <div ref={managerRef} role="dialog" aria-modal="true">
                    <button id="manager-button">manage</button>
                </div>
            </div>
        </div>
    );
}

it('a dialog open in the lock keeps Escape when focus moved to its backdrop', async () => {
    const onEscape = vi.fn();
    const onManager = vi.fn();
    await act(async () => root.render(<LockWithManager onEscape={onEscape} onManager={onManager} />));
    const backdrop = document.getElementById('manager-backdrop')!;
    backdrop.focus();
    await escape(backdrop);
    expect(onManager).toHaveBeenCalledTimes(1);
    expect(onEscape).not.toHaveBeenCalled();
    expect(behind).not.toHaveBeenCalled();
});

// A guarded modal that arrives while the lock is shown (an AeroShare offer)
// registers its Escape token after the manager's, on top of the shared stack,
// but sits behind the lock and yields there.
function GuardedBehind({ onClose }: { onClose: () => void }) {
    const ref = useRef<HTMLDivElement>(null);
    useGuardedClose({ guard: null, onClose, escape: true });
    return (
        <div ref={ref} role="dialog" aria-modal="true" id="offer">
            <button id="offer-button">offer</button>
        </div>
    );
}

it('a covered guarded modal on top of the stack does not block Escape for the dialog inside the lock', async () => {
    const onEscape = vi.fn();
    const onManager = vi.fn();
    const onOffer = vi.fn();
    await act(async () => root.render(
        <>
            <LockWithManager onEscape={onEscape} onManager={onManager} />
            <GuardedBehind onClose={onOffer} />
        </>,
    ));
    // Focus inside the manager: Escape closes the manager, not the covered offer.
    const button = document.getElementById('manager-button')!;
    button.focus();
    await escape(button);
    expect(onManager).toHaveBeenCalledTimes(1);
    expect(onOffer).not.toHaveBeenCalled();
    expect(onEscape).not.toHaveBeenCalled();
    expect(behind).not.toHaveBeenCalled();
    // Focus on the manager's backdrop: same.
    const backdrop = document.getElementById('manager-backdrop')!;
    backdrop.focus();
    await escape(backdrop);
    expect(onManager).toHaveBeenCalledTimes(2);
    expect(onOffer).not.toHaveBeenCalled();
    expect(behind).not.toHaveBeenCalled();
});
