// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later

import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it, vi } from 'vitest';
import { LeftOutNotice } from './LeftOutNotice';
import { CloudReviewNotice } from './CloudReviewNotice';
import { CompareTabContent } from './AeroSync/CompareTabContent';
import { RemoteSyncResultDialog } from './AeroSync/RemoteSyncResultDialog';
import { adaptFileComparisons } from '../utils/recursiveCompare';
import type { SyncRunReport } from '../utils/remoteSyncRunner';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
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
    it('is counted in full and listed up to a limit', () => {
        const paths = Array.from({ length: 83 }, (_, i) => `link-${i}`);
        const html = renderToStaticMarkup(<LeftOutNotice paths={paths} />);
        expect(html).toContain('syncPanel.leftOut 83');
        expect(html.match(/<li/g)).toHaveLength(81);
        expect(html).toContain('+3');
        expect(renderToStaticMarkup(<LeftOutNotice paths={[]} />)).toBe('');
        expect(renderToStaticMarkup(<LeftOutNotice />)).toBe('');
    });

    const compared = (leftOut?: string[]) => {
        const summary = {
            examined_count: 4, identical_count: 4, examined_bytes: 40, identical_bytes: 40,
        };
        const result = adaptFileComparisons([], true, summary, null, leftOut);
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

    it('is named once by the AeroCloud notice, apart from the files to review', () => {
        const link = { path: 'album/link', reason: '', is_dir: false, left_out: true };
        const html = renderToStaticMarkup(<CloudReviewNotice entries={[link, link]} />);
        expect(html).toContain('syncPanel.leftOut 1');
        expect(html).not.toContain('cloud.untrackedDestinationFiles');
    });
});
