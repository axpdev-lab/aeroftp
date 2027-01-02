// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';

const SOURCES = 'src-tauri/src';

/** The tests of a Rust source that only a Mac compiles, by their full name. */
const macosOnlyTests = (path: string, source: string): string[] => {
    const module = path.replace(/\.rs$/, '').split(/[\\/]/).filter((part) => part !== 'mod' && part !== 'lib');
    const lines = source.split(/\r?\n/);
    return lines.flatMap((line, at) => {
        const name = /^\s*(?:pub(?:\([a-z]+\))? )?(?:async )?fn (\w+)\(\)/.exec(line)?.[1];
        if (!name) return [];
        let first = at;
        while (first > 0 && /^\s*(?:#\[|\/\/|$)/.test(lines[first - 1])) first -= 1;
        const attributes = lines.slice(first, at).map((attribute) => attribute.trim());
        const isTest = attributes.some((attribute) => /^#\[(?:tokio::)?test\b/.test(attribute));
        return isTest && attributes.includes('#[cfg(target_os = "macos")]')
            ? [[...module, 'tests', name].join('::')]
            : [];
    });
};

/** What the build runs: a command that is commented out runs nothing. */
const macosFilters = (workflow: string): string[] =>
    [...workflow.matchAll(/^[^#\n]*cargo test --locked --lib (\S+)/gm)].map((match) => match[1]);

describe('tests that only a Mac compiles', () => {
    it('are found past a blank line, and a commented command does not count', () => {
        const source = '#[cfg(target_os = "macos")]\n\n#[test]\nfn blank_between() {}\n}\n\n#[test]\nfn everywhere() {}';
        expect(macosOnlyTests('a/mod.rs', source)).toEqual(['a::tests::blank_between']);
        expect(macosFilters('  # cargo test --locked --lib off\n  cargo test --locked --lib on -- --nocapture\n')).toEqual(['on']);
    });

    // No job runs the whole Rust suite on macOS: a test the step does not name is
    // never run, and nothing says so.
    it('are each named by the macOS step of the build', () => {
        const filters = macosFilters(readFileSync('.github/workflows/build.yml', 'utf8'));
        const tests = (readdirSync(SOURCES, { recursive: true }) as string[])
            .filter((path) => path.endsWith('.rs') && !/^bin[\\/]/.test(path))
            .flatMap((path) => macosOnlyTests(path, readFileSync(join(SOURCES, path), 'utf8')));
        expect(tests.length).toBeGreaterThan(5);
        expect(tests.filter((test) => !filters.some((filter) => test.includes(filter)))).toEqual([]);
    });
});
