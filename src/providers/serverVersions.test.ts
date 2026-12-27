// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';
import FORM from '../components/ConnectionScreen.tsx?raw';
import { supportedServerVersion } from './serverVersions';

describe('the server version shown in Quick Connect', () => {
    it('is told for Immich, whose server the user runs, and not for a hosted one', () => {
        expect(supportedServerVersion('immich')).toMatch(/^\d+\.\d+$/);
        expect(supportedServerVersion('pixelunion')).toBeUndefined();
        expect(FORM).toContain('serverVersion: supportedServerVersion(logoId)');
    });
});
