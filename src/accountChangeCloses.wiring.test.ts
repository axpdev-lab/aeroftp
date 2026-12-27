// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';
import APP from './App.tsx?raw';

/** What the change of account must not leave of the previous one. */
describe('another account in the window', () => {
    const body = APP.slice(APP.indexOf('const closeForAccountChange ='), APP.indexOf('setWindowMount(mount => mount + 1);'));

    it('closes the settings and the AeroCloud panel, and mounts both anew', () => {
        expect(body).toContain('closeSettings();');
        expect(body).toContain('setShowCloudPanel(false);');
        expect(APP).toMatch(/<SettingsPanel\s+key=\{`settings-\$\{windowMount\}`\}/);
        expect(APP).toMatch(/<CloudPanel\s+key=\{`cloud-\$\{windowMount\}`\}/);
    });

    it('is asked about when a server form has unsaved changes', () => {
        const ask = APP.slice(APP.indexOf('const mayLeaveAccount ='), APP.indexOf('const lockFromWindow ='));
        expect(ask).toContain('!formsDirtyRef.current()');
        expect(APP).toContain('formsDirtyRef={formsDirtyRef}');
    });
});
