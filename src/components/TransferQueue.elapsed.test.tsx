// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

vi.mock('../i18n', () => ({ useTranslation: () => (key: string) => key }));

import { TransferQueue, type TransferItem } from './TransferQueue';
import { clearRestoredFlags, queueElapsedSpan } from './transferQueueActions';
import { formatClock } from '../utils/formatters';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const START = 1_800_000_000_000;
let host: HTMLDivElement;
let root: Root;

const row = (id: string, over: Partial<TransferItem>): TransferItem => ({
    id, filename: id, path: `/${id}`, size: 1, type: 'upload', status: 'transferring', startTime: START, ...over,
});
const show = (items: TransferItem[]) => act(async () => root.render(
    <TransferQueue items={items} canRetryItem={() => false} isVisible onToggle={() => {}} />,
));
const shown = () => host.querySelector('[data-testid="queue-elapsed"]')?.textContent;

beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(START);
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    vi.useRealTimers();
});

it('counts each second while a row runs and stops at its end', async () => {
    await show([row('a', {})]);
    expect(shown()).toBe('00:00:00');
    await act(async () => { vi.advanceTimersByTime(65_000); });
    expect(shown()).toBe('00:01:05');
    await show([row('a', { status: 'completed', endTime: START + 65_000 })]);
    await act(async () => { vi.advanceTimersByTime(60_000); });
    expect(shown()).toBe('00:01:05');
});

it('shows no time for rows that wait for Start or Resume', async () => {
    await show([row('a', { status: 'staged' }), row('b', { status: 'pending', restored: true })]);
    expect(shown()).toBeUndefined();
});

it('counts files of one folder together and leaves an earlier group out', () => {
    const done = (from: number, to: number) => row('x', { status: 'completed', startTime: START + from, endTime: START + to });
    expect(queueElapsedSpan([done(0, 5_000), done(5_100, 9_000)])).toEqual({ startedAt: START, endedAt: START + 9_000 });
    expect(queueElapsedSpan([done(0, 5_000), done(600_000, 603_000)]))
        .toEqual({ startedAt: START + 600_000, endedAt: START + 603_000 });
});

it('counts a restored row from its Resume, not from the opening of the app', () => {
    vi.setSystemTime(START + 3_600_000);
    const [resumed] = clearRestoredFlags([row('a', { status: 'pending', restored: true })]);
    expect(queueElapsedSpan([resumed]).startedAt).toBe(START + 3_600_000);
});

it('always writes the hours', () => {
    expect(formatClock(0)).toBe('00:00:00');
    expect(formatClock(3_661_999)).toBe('01:01:01');
    expect(formatClock(100 * 3_600_000)).toBe('100:00:00');
});
