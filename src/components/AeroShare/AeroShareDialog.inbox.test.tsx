// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// The session Inbox modal in AeroShareHub opens only on AERO_SHARE_INBOX_EVENT.
// Nothing dispatched it until this button existed, so received files had no
// list to open. Keep one reachable opener.
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({ enabled: true }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../../hooks/useDraggableModal', () => ({ useDraggableModal: () => ({ panelProps: {}, dragHandleProps: {} }) }));
vi.mock('../../hooks/useAeroShareEnabled', () => ({ useAeroShareEnabled: () => mocks.enabled }));
vi.mock('./AeroShareHandshakeBody', () => ({ AeroShareHandshakeBody: () => null }));

import { AeroShareDialog } from './AeroShareDialog';
import { useGuardedClose } from '../../hooks/useGuardedClose';
import { AERO_SHARE_INBOX_EVENT } from '../../utils/aeroShare';

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
    mocks.enabled = true;
});

afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const inboxButton = () => host.querySelector<HTMLButtonElement>('button[aria-label="aeroShare.inbox.title"]');

it('opens the received-files Inbox from the AeroShare dialog', async () => {
    const onInbox = vi.fn();
    window.addEventListener(AERO_SHARE_INBOX_EVENT, onInbox);
    try {
        await act(async () => root.render(<AeroShareDialog onClose={vi.fn()} />));
        expect(inboxButton()).toBeTruthy();
        await act(async () => inboxButton()!.click());
        expect(onInbox).toHaveBeenCalledTimes(1);
    } finally {
        window.removeEventListener(AERO_SHARE_INBOX_EVENT, onInbox);
    }
});

it('hides the Inbox button while AeroShare is off, when no hub listens', async () => {
    mocks.enabled = false;
    await act(async () => root.render(<AeroShareDialog onClose={vi.fn()} />));
    expect(inboxButton()).toBeNull();
});

// Stands in for the Inbox modal: it registers on the shared ESC stack the same way.
function TopModal({ onClose }: { onClose: () => void }) {
    useGuardedClose({ guard: null, onClose, escape: true });
    return <div role="dialog" />;
}

it('Escape over the dialog closes only the modal on top', async () => {
    const onDialogClose = vi.fn();
    const onTopClose = vi.fn();
    await act(async () => root.render(<AeroShareDialog onClose={onDialogClose} />));
    await act(async () => root.render(<><AeroShareDialog onClose={onDialogClose} /><TopModal onClose={onTopClose} /></>));
    await act(async () => window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' })));
    expect(onTopClose).toHaveBeenCalledTimes(1);
    expect(onDialogClose).not.toHaveBeenCalled();
    await act(async () => root.render(<AeroShareDialog onClose={onDialogClose} />));
    await act(async () => window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' })));
    expect(onDialogClose).toHaveBeenCalledTimes(1);
});
