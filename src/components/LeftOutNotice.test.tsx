// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later

import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it, vi } from 'vitest';
import { LeftOutNotice, SavedVersionsNotice } from './LeftOutNotice';
import { CloudReviewNotice } from './CloudReviewNotice';
import { CompareTabContent } from './AeroSync/CompareTabContent';
import { RemoteSyncResultDialog } from './AeroSync/RemoteSyncResultDialog';
import { adaptFileComparisons } from '../utils/recursiveCompare';
import type { SyncRunReport } from '../utils/remoteSyncRunner';

const written = vi.hoisted((): string[] => []);
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('../utils/pickPath', () => ({ pickSave: async () => '/report.json' }));
vi.mock('@tauri-apps/plugin-fs', () => ({ writeTextFile: async (_path: string, text: string) => { written.push(text); } }));
vi.mock('../i18n', () => ({
    useTranslation: () => (key: string, args?: Record<string, unknown>) => (args ? `${key} ${Object.values(args).join(' ')}` : key),
}));

const text = (html: string) => {
    const host = document.createElement('div');
    host.innerHTML = html;
    return host.textContent ?? '';
};

/** Requested 275: with one path left out no place says the sides are equal. */
describe('what a sync left out', () => {
    it.each([
        ['alone', (paths: string[]) => <LeftOutNotice paths={paths} />],
        ['in AeroCloud', (paths: string[]) => <CloudReviewNotice entries={paths.map(path => ({ path, reason: '', is_dir: false, left_out: true }))} />],
    ])('is counted in full, and listed up to a limit until all are asked for (%s)', (_where, notice) => {
        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const paths = Array.from({ length: 83 }, (_, i) => `link-${i}.`);
        const host = document.createElement('div');
        const root = createRoot(host);
        act(() => root.render(notice(paths)));
        expect(host.textContent).toContain('syncPanel.leftOut 83');
        const named = () => paths.filter(path => host.querySelector('ul')!.textContent!.includes(path)).length;
        const button = () => host.querySelector('button')!;
        expect(named()).toBe(80);
        expect(button().textContent).toBe('ai.showMore (+3)');
        act(() => button().click());
        expect(named()).toBe(83);
        expect(button().textContent).toBe('ai.showLess');
        act(() => button().click());
        expect(named()).toBe(80);
        act(() => root.render(notice(paths.slice(0, 80))));
        expect(host.querySelector('button')).toBeNull();
        act(() => root.unmount());
    });

    it('says nothing when nothing was left out', () => {
        expect(renderToStaticMarkup(<LeftOutNotice paths={[]} />)).toBe('');
        expect(renderToStaticMarkup(<LeftOutNotice />)).toBe('');
    });

    const compared = (leftOut?: string[], savedVersions?: string[]) => {
        const summary = {
            examined_count: 4, identical_count: 4, examined_bytes: 40, identical_bytes: 40,
        };
        const result = adaptFileComparisons([], true, summary, null, leftOut, savedVersions);
        return { result, shown: text(renderToStaticMarkup(<CompareTabContent
            result={result} leftLabel="l" rightLabel="r" canMirrorLeftToRight canMirrorRightToLeft
            onApplyMirrorLeftToRight={vi.fn()} onApplyMirrorRightToLeft={vi.fn()}
        />)) };
    };

    it('is named by the Compare tab, which then claims no 0% of difference', () => {
        const equal = compared();
        expect(equal.result.leftOut).toBeUndefined();
        expect(equal.shown).toContain('0%');
        expect(equal.shown).not.toContain('syncPanel.leftOut');
        const { result, shown } = compared(['album/link']);
        expect(result.leftOut).toEqual(['album/link']);
        expect(Object.values(result.buckets).flat()).toEqual([]);
        expect(shown).toContain('syncPanel.leftOut 1');
        expect(shown).toContain('album/link');
        expect(shown).not.toContain('0%');
    });

    const report = {
        total: 1, uploaded: 1, downloaded: 0, deleted: 0, skipped: 0, directoriesCreated: 0,
        retried: 0, verifyFailed: 0, durationMs: 1000, totalBytes: 1, errors: [],
    } as unknown as SyncRunReport;

    it('takes the green check off the result of a run', () => {
        const clean = renderToStaticMarkup(<RemoteSyncResultDialog report={report} onClose={vi.fn()} />);
        expect(clean).toContain('bg-emerald-50');
        expect(clean).toContain('syncPanel.reportSuccess');
        const partial = renderToStaticMarkup(<RemoteSyncResultDialog report={report} leftOut={['album/link']} onClose={vi.fn()} />);
        expect(partial).not.toContain('bg-emerald-50');
        expect(partial).not.toContain('syncPanel.reportSuccess');
        expect(partial).toContain('syncPanel.leftOut 1');
    });

    // The comparison is complete without them: equal sides stay equal, and the
    // text is information, in no amber box.
    it('names the folders of saved versions and still calls the two sides equal', () => {
        expect(compared().result.savedVersions).toBeUndefined();
        expect(compared([], []).result).not.toHaveProperty('savedVersions');
        const { result, shown } = compared(undefined, ['cloud/.aeroversions']);
        expect(result.savedVersions).toEqual(['cloud/.aeroversions']);
        expect(result.leftOut).toBeUndefined();
        expect(shown).toContain('syncPanel.savedVersions 1');
        expect(shown).toContain('cloud/.aeroversions');
        expect(shown).toContain('0%');
        expect(shown).not.toContain('syncPanel.leftOut');
        expect(renderToStaticMarkup(<SavedVersionsNotice paths={['.aeroversions']} />)).not.toContain('amber');
        expect(renderToStaticMarkup(<SavedVersionsNotice paths={[]} />)).toBe('');
        expect(renderToStaticMarkup(<SavedVersionsNotice />)).toBe('');
    });

    it('leaves the green check on a run that did not copy the saved versions, and puts them in the exported report', async () => {
        const dialog = (props: { leftOut?: string[]; savedVersions?: string[] }) =>
            <RemoteSyncResultDialog report={report} {...props} onClose={vi.fn()} />;
        const html = renderToStaticMarkup(dialog({ savedVersions: ['.aeroversions'] }));
        expect(html).toContain('bg-emerald-50');
        expect(html).toContain('syncPanel.reportSuccess');
        expect(html).toContain('syncPanel.savedVersions 1');
        expect(html).not.toContain('syncPanel.leftOut');

        (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
        const exported = async (props: { leftOut?: string[]; savedVersions?: string[] }) => {
            written.length = 0;
            const host = document.createElement('div');
            const root = createRoot(host);
            await act(async () => root.render(dialog(props)));
            const button = Array.from(host.querySelectorAll('button')).find(b => b.textContent === 'syncPanel.exportJSON')!;
            await act(async () => button.click());
            await act(async () => root.unmount());
            expect(written).toHaveLength(1);
            return JSON.parse(written[0]) as Record<string, unknown>;
        };
        expect(await exported({ savedVersions: ['.aeroversions'] })).toMatchObject({ uploaded: 1, savedVersions: ['.aeroversions'] });
        const plain = await exported({});
        expect(plain).not.toHaveProperty('savedVersions');
        expect(plain).not.toHaveProperty('leftOut');
        expect(await exported({ leftOut: ['a'] })).toMatchObject({ leftOut: ['a'] });
    });

    it('is named once by the AeroCloud notice, apart from the files to review', () => {
        const link = { path: 'album/link', reason: '', is_dir: false, left_out: true };
        const html = renderToStaticMarkup(<CloudReviewNotice entries={[link, link]} />);
        expect(html).toContain('syncPanel.leftOut 1');
        expect(html).not.toContain('cloud.untrackedDestinationFiles');
    });
});
