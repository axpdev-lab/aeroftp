// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: async () => () => {} }));
vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));
vi.mock('../IconPickerDialog', () => ({
    IconPickerDialog: ({ onSelect, onClose }: { onSelect: (url: string) => void; onClose: () => void }) => (
        <button onClick={() => { onSelect('data:image/png;base64,AA=='); onClose(); }}>pick</button>
    ),
}));
vi.mock('../../utils/aeroShare', async (original) => ({
    ...await original<typeof import('../../utils/aeroShare')>(),
    peerIdentityGet: vi.fn(async () => ({ afid: 'me' })),
    peerFriendsList: vi.fn(async () => []),
    peerDriveAdd: vi.fn(async () => ({ namespace: 'n', drive_name: 'Drive' })),
    upsertFriendProfile: vi.fn(async () => ({ id: 'p', name: 'Friend' })),
    looksLikeShareLink: () => true,
}));

import { AeroShareHandshakeBody } from './AeroShareHandshakeBody';

let host: HTMLDivElement;
let root: Root;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const press = (text: string) => act(async () => {
    [...host.querySelectorAll('button')].find((b) => b.textContent?.includes(text))!.click();
    await new Promise((resolve) => setTimeout(resolve, 0));
});

it('has nothing unsaved once a drive is received, icon included', async () => {
    const guards: unknown[] = [];
    await act(async () => root.render(
        <AeroShareHandshakeBody variant="page" receiveOnly prefillAfid="friend" defaultLocalPath="/home/u/drive"
            onClose={() => {}} onCloseGuardChange={(guard) => guards.push(guard)} />,
    ));
    expect(guards[guards.length - 1]).toBeNull();
    await press('settings.chooseIcon');
    await press('pick');
    expect(guards[guards.length - 1]).toBe('dirty');
    await press('aeroShare.dialog.receiveSubmit');
    expect(guards[guards.length - 1]).toBeNull();
});
