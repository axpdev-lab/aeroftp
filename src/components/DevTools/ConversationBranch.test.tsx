// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, it, vi } from 'vitest';

vi.mock('../../i18n', () => ({ useTranslation: () => (key: string) => key }));

import { BranchSelector } from './ConversationBranch';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

// Seen live before 4.3.0: every branch was listed with "0 msg". The list is
// read without the messages, so it has no number to show.
it('lists each branch by its name, with no number of messages', () => {
    const host = document.createElement('div');
    const root = createRoot(host);
    const branches = ['Branch 1', 'Branch 2'].map(name => ({ id: name, name, createdAt: '2026-12-25T00:00:00Z' }));
    const onSwitchBranch = vi.fn();
    act(() => root.render(<BranchSelector branches={branches} activeBranchId={null} onSwitchBranch={onSwitchBranch} onDeleteBranch={vi.fn()} />));
    act(() => host.querySelector('button')!.click());
    const shown = [...host.querySelectorAll('button')].slice(1).map(b => b.textContent).filter(Boolean);
    expect(shown).toEqual(['ai.branch.main', 'Branch 1', 'Branch 2']);
    act(() => [...host.querySelectorAll('button')].find(b => b.textContent === 'Branch 2')!.click());
    expect(onSwitchBranch).toHaveBeenCalledExactlyOnceWith('Branch 2');
    act(() => root.unmount());
});
