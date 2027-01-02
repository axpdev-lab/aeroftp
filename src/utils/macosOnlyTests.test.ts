// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { parse } from 'yaml';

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

/** The leg of the build that runs tests on a Mac, as the `if:` of a step says it. */
const ON_MACOS = "matrix.target == 'macos' && matrix.arch == 'aarch64'";

const STEP_KEYS = ['name', 'if', 'working-directory', 'run', 'env'];

interface Workflow {
    jobs: Record<string, { steps?: { if?: string; run?: string }[] }>;
}

/**
 * The tests a build runs on a Mac. Only the steps of that leg count, and a step
 * with one more condition or key does not: it can be left out of a build, or
 * fail without failing it. A command counts only as the whole line written here:
 * one more argument, such as `--exact`, can leave it with no test to run.
 */
const macosFilters = (workflow: string): string[] =>
    Object.values((parse(workflow) as Workflow).jobs)
        .flatMap((job) => job.steps ?? [])
        .filter((step) => step.if === ON_MACOS && Object.keys(step).every((key) => STEP_KEYS.includes(key)))
        .flatMap((step) => [...(step.run ?? '').matchAll(/^cargo test --locked --lib (\w+(?:::\w+)*)$/gm)])
        .map((match) => match[1]);

describe('tests that only a Mac compiles', () => {
    it('are found past a blank line', () => {
        const source = '#[cfg(target_os = "macos")]\n\n#[test]\nfn blank_between() {}\n}\n\n#[test]\nfn everywhere() {}';
        expect(macosOnlyTests('a/mod.rs', source)).toEqual(['a::tests::blank_between']);
    });

    it('count as run only by a command of a step that every build runs on a Mac', () => {
        const step = (condition: string, command: string, key = '') =>
            `      - if: ${condition}\n${key}        run: |\n          ${command}\n`;
        const workflow = `jobs:\n  build:\n    steps:\n${[
            step(ON_MACOS, '# cargo test --locked --lib commented'),
            step(ON_MACOS, 'cargo test --locked --lib on_a_mac'),
            step(ON_MACOS, 'cargo test --locked --lib no_full_name -- --exact'),
            step(ON_MACOS, 'cargo test --locked --lib passes_anyway || true'),
            step(ON_MACOS, 'cargo test --locked --lib may_fail', '        continue-on-error: true\n'),
            step("matrix.target == 'linux'", 'cargo test --locked --lib on_linux'),
            step(`${ON_MACOS} && inputs.extra`, 'cargo test --locked --lib on_demand'),
            '      - run: cargo test --locked --lib everywhere\n',
        ].join('')}`;
        expect(macosFilters(workflow)).toEqual(['on_a_mac']);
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
