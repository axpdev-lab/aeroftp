// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest';
import {
    FILEN_BRIDGE_MAX_LENGTH,
    FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS,
    FILEN_S3_REJECTED_CHARACTERS,
    PASSWORD_PRESETS,
    filenBridgeCredentialError,
    passwordCommandArgs,
} from './passwordForge';

describe('passwordForge', () => {
    it('keeps the internal Filen bridge generator at the longest accepted length', () => {
        const preset = PASSWORD_PRESETS.compatible;
        expect(preset.length).toBe(FILEN_BRIDGE_MAX_LENGTH);
        // Filen Desktop takes only letters and digits in its S3 access key.
        expect([preset.symbols, preset.symbolGroups, preset.customCharacters]).toEqual([false, [], '']);
        expect(passwordCommandArgs(preset).requireEachGroup).toBe(true);
    });

    it('validates Filen bridge length and rejected characters', () => {
        expect(filenBridgeCredentialError('A'.repeat(33))).toBe('tooLong');
        expect(filenBridgeCredentialError('valid-but-rejected')).toBe('rejected');
        expect(filenBridgeCredentialError('Valid!BridgeKey23')).toBeNull();
    });

    it('refuses in a Filen S3 key the symbols Filen Desktop refuses', () => {
        for (const symbol of '!@#$%^&*()[]{}<>?~`') {
            expect(filenBridgeCredentialError(`Key${symbol}23`, FILEN_S3_REJECTED_CHARACTERS)).toBe('rejected');
            expect(filenBridgeCredentialError(`Key${symbol}23`, FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS)).toBe('rejected');
        }
        for (const pasted of ['Key23 ', 'Clé23']) {
            expect(filenBridgeCredentialError(pasted, FILEN_S3_REJECTED_CHARACTERS)).toBe('rejected');
            expect(filenBridgeCredentialError(pasted, FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS)).toBe('rejected');
        }
        expect(filenBridgeCredentialError('Secret/+Key=23', FILEN_S3_REJECTED_CHARACTERS)).toBeNull();
        expect(filenBridgeCredentialError('Access/Key23', FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS)).toBe('rejected');
        expect(filenBridgeCredentialError('Access+Key=23', FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS)).toBe('rejected');
        expect(filenBridgeCredentialError('AccessKey23', FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS)).toBeNull();
    });
});
