// SPDX-License-Identifier: GPL-3.0-or-later
import { expect, it } from 'vitest';
import APP from '../App.tsx?raw';

// The text says the vault still uses the old marker and asks to convert it: it
// was also the title of the notice for a conversion that had just succeeded.
it('asks to convert the old marker only when the conversion could not start', () => {
    const uses = APP.split("t('aerocryptNative.legacyMarkerConnectBanner')").slice(1);
    expect(uses.map((after) => /^,\s*t\('aerocryptNative\.(\w+)'\)/.exec(after)?.[1])).toEqual(['migrateNeedsFactors']);
});
