// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MarkdownRenderer } from './MarkdownRenderer';

vi.mock('../../i18n', () => {
    const t = (key: string) => key;
    return { useTranslation: () => t, useI18n: () => ({ t }) };
});

const render = (content: string) => renderToStaticMarkup(createElement(MarkdownRenderer, { content }));

/** The `style` attribute of every `<tag>` in document order, '' when it has none. */
const cellStyles = (html: string, tag: 'th' | 'td') =>
    [...html.matchAll(new RegExp(`<${tag}\\b([^>]*)>`, 'g'))].map(m => /style="([^"]*)"/.exec(m[1])?.[1] ?? '');

describe('MarkdownRenderer tables', () => {
    const table = [
        '| Default | Left | Center | Right |',
        '|---------|:-----|:------:|------:|',
        '| a | first | middle | 1 |',
        '| bb | second | mid | 22 |',
    ].join('\n');

    it('keeps the alignment each column declares, on the header and on every cell', () => {
        const html = render(table);
        expect(cellStyles(html, 'th')).toEqual(['', 'text-align:left', 'text-align:center', 'text-align:right']);
        expect(cellStyles(html, 'td')).toEqual([
            '', 'text-align:left', 'text-align:center', 'text-align:right',
            '', 'text-align:left', 'text-align:center', 'text-align:right',
        ]);
    });

    it('leaves a table that declares nothing on the default alignment', () => {
        const html = render('| A | B |\n|---|---|\n| 1 | 2 |');
        expect(cellStyles(html, 'th')).toEqual(['', '']);
        expect(cellStyles(html, 'td')).toEqual(['', '']);
    });
});

// The box is dark in every theme: without a colour of its own the text took
// the dark one of the light theme and could not be read.
it.each([['without a language', '```\nf1.txt\nf2.txt\n```'], ['with one', '```json\n{}\n```']])('gives a code block %s light text on its dark box', (_, block) => {
    const box = /<pre class="([^"]*)"/.exec(render(block))?.[1].split(' ');
    expect(box).toEqual(expect.arrayContaining(['bg-gray-900', 'text-gray-100']));
});
