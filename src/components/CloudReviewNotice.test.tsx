// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later

import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it, vi } from 'vitest';
import { CloudReviewNotice } from './CloudReviewNotice';
import en from '../i18n/locales/en.json';

vi.mock('../i18n', () => ({ useTranslation: () => (_key: string, args?: { count: number }) =>
    en.translations.cloud.untrackedDestinationFiles.replace('{count}', String(args?.count)) }));

describe('preserved AeroCloud destination files', () => {
    it('names all preserved files, counts only decisions, and explains the confirming route', () => {
        const html = renderToStaticMarkup(<CloudReviewNotice entries={[
            { path: 'phone/photo.jpg', reason: '', is_dir: false, needs_review: true },
            { path: 'phone/notes.txt', reason: '', is_dir: false, needs_review: true },
            { path: 'ordinary-skip', reason: '', is_dir: false },
        ]} />);
        expect(html).toContain('role="alert"');
        expect(html).toContain('2 destination files');
        expect(html).toContain('phone/photo.jpg');
        expect(html).toContain('phone/notes.txt');
        expect(html).not.toContain('ordinary-skip');
        expect(html).toContain('AeroSync');
        expect(html).toContain('kept for review');
        expect(html).toContain('before deciding on deletion');
    });

    it('displays safety errors even without preserved files or a changed sync status', () => {
        const html = renderToStaticMarkup(<CloudReviewNotice entries={[]} errors={['Blocked 20 deletes while conflicts remain']} />);
        expect(html).toContain('role="alert"');
        expect(html).toContain('Blocked 20 deletes while conflicts remain');
    });

    it('names a file left for a later cycle with its reason, once if it is an error too', () => {
        const later = (path: string) => ({ path, reason: 'Changed during the download; kept for the next cycle', is_dir: false, deferred: true });
        const html = renderToStaticMarkup(<CloudReviewNotice entries={[later('a.txt'), later('b.txt')]} errors={[`b.txt: ${later('b.txt').reason}`]} />);
        expect(html).toContain('a.txt: Changed during the download');
        expect(html.split('b.txt: Changed during the download')).toHaveLength(2);
        expect(html).toContain('role="status"');
    });

    it('leaves old and ordinary results without a warning', () => {
        expect(renderToStaticMarkup(<CloudReviewNotice entries={[]} />)).toBe('');
        expect(renderToStaticMarkup(<CloudReviewNotice entries={[
            { path: 'folder', reason: 'directory kept', is_dir: true },
        ]} />)).toBe('');
    });
});
