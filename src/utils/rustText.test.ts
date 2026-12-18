import { describe, expect, it } from 'vitest';
import { asciiLower, rustTrim } from './rustText';

describe('rustText', () => {
    it('trims what Rust str::trim trims, and only that', () => {
        // Rust `char::is_whitespace`: the Unicode White_Space set.
        const white = '\t\n\v\f\r \u0085                 　';
        expect(rustTrim(`${white}a b${white}`)).toBe('a b');
        // Not White_Space, so Rust keeps them where JS `trim` drops U+FEFF.
        expect(rustTrim('﻿a﻿')).toBe('﻿a﻿');
        expect(rustTrim('​a᠎')).toBe('​a᠎');
        expect(rustTrim(white)).toBe('');
        expect(rustTrim('')).toBe('');
    });

    it('stays linear on a long run of spaces inside or at the end', () => {
        const inner = `a${' '.repeat(200_000)}b`;
        const trailing = `a${' '.repeat(200_000)}`;
        const started = performance.now();
        expect(rustTrim(inner)).toBe(inner);
        expect(rustTrim(trailing)).toBe('a');
        expect(rustTrim(` ${inner} `)).toBe(inner);
        expect(performance.now() - started).toBeLessThan(200);
    });

    it('lowercases ASCII only, as to_ascii_lowercase', () => {
        expect(asciiLower('ÉLISE Alice')).toBe('Élise alice');
    });
});
