// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { expect, it } from 'vitest';

const managers = Object.entries(import.meta.glob<string>(['../*TrashManager.tsx', '../B2HiddenManager.tsx'], { query: '?raw', import: 'default', eager: true }));

// A refused restore used to replace the whole list with its error: the items
// were back only after a refresh.
it('keeps the list in view when an action in a trash window fails', () => {
  expect(managers.length).toBeGreaterThan(15);
  expect(managers.map(([file]) => file)).toContain('../B2HiddenManager.tsx');
  for (const [file, source] of managers) {
    expect(source, file).toMatch(/\{error && items\.length > 0 && !loading && <TrashError /);
    expect(source, file).not.toMatch(/\) : error \? \(/);
  }
});

it('reads the trash again after a failed action, before showing why it failed', () => {
  for (const [file, source] of managers) {
    // Part of a selection may have been restored or deleted before the failure:
    // the files behind the window are read again wherever a success reads them.
    for (const [, action, body] of source.matchAll(/ try \{\n((?:(?! try \{\n)[\s\S])*?)status: 'error'[^\n]*\n([\s\S]*?)\} finally/g)) {
      const refresh = action.includes('onRefreshFiles?.();') ? 'onRefreshFiles\\?\\.\\(\\);\\s*' : '';
      expect(body, file).toMatch(new RegExp(`^\\s*await load(Trash|Hidden)\\(\\);\\s*${refresh}setError\\(String\\(err\\)\\);\\s*$`));
    }
  }
});
