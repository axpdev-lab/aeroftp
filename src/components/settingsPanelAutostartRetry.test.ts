// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';

/**
 * CodeRabbit review on PR #1679 (thread 7ALmd4): when the StartupTask write
 * fails and the recovery re-read comes back inconclusive (unknown OS state),
 * the autostart change is not persisted. The panel must stay dirty so the
 * Save button stays enabled and the user can retry. The panel is 4000 lines
 * over some 60 modules, too many to mount for one assertion, so the test
 * pins the save tail of handleSave from the source, like the ESC test.
 */
const source = (): string => readFileSync(resolve(process.cwd(), 'src/components/SettingsPanel.tsx'), 'utf8');

describe('the autostart save failure', () => {
    it('keeps the panel dirty when the write failed and the recovery read is inconclusive', () => {
        const src = source();
        const at = src.indexOf('const stillEdited =');
        expect(at).toBeGreaterThan(-1);
        const tail = src.slice(at, at + 700);
        expect(tail).toMatch(
            /setHasChanges\(stillEdited \|\| \(autostartFailed && autostartAtOpen\.current === null\)\)/,
        );
    });
});
