// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { expect, it } from 'vitest';

const managers = Object.entries(import.meta.glob<string>('../*TrashManager.tsx', { query: '?raw', import: 'default', eager: true }));

// A refused restore used to replace the whole list with its error: the items
// were back only after a refresh.
it('keeps the list in view when an action in a trash window fails', () => {
  expect(managers.length).toBeGreaterThan(15);
  for (const [file, source] of managers) {
    expect(source, file).toMatch(/\{error && items\.length > 0 && !loading && <TrashError /);
    expect(source, file).not.toMatch(/\) : error \? \(/);
  }
});

it('reads the trash again after a failed action, before showing why it failed', () => {
  for (const [file, source] of managers) {
    // Part of a selection may have been restored or deleted before the failure.
    for (const [, body] of source.matchAll(/status: 'error'[^\n]*\n([\s\S]*?)\} finally/g)) {
      expect(body, file).toMatch(/^\s*await loadTrash\(\);\s*setError\(String\(err\)\);\s*$/);
    }
  }
});
