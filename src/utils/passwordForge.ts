// SPDX-License-Identifier: GPL-3.0-or-later

export type PasswordPresetId = 'balanced' | 'maximum' | 'compatible';
export type SymbolGroupId = 'punctuation' | 'brackets' | 'separators' | 'special';

export interface PasswordForgeSettings {
    length: number;
    uppercase: boolean;
    lowercase: boolean;
    digits: boolean;
    symbols: boolean;
    excludeAmbiguous: boolean;
    symbolGroups: SymbolGroupId[];
    customCharacters: string;
    excludedCharacters: string;
    requireEachGroup: boolean;
}

export const FILEN_BRIDGE_MAX_LENGTH = 32;
export const FILEN_BRIDGE_REJECTED_CHARACTERS = `.,:;"'\\/|_-`;
/**
 * Filen Desktop 3.0.55 takes only letters and digits in its S3 access key, and
 * in the secret key also `/`, `+` and `=`. Its WebDAV server takes symbols too.
 */
export const FILEN_S3_REJECTED_CHARACTERS = `${FILEN_BRIDGE_REJECTED_CHARACTERS.replace('/', '')}!@#$%^&*()[]{}<>?~\``;
export const FILEN_S3_ACCESS_KEY_REJECTED_CHARACTERS = `${FILEN_S3_REJECTED_CHARACTERS}/+=`;

export const PASSWORD_PRESETS: Record<PasswordPresetId, PasswordForgeSettings> = {
    balanced: {
        length: 24,
        uppercase: true,
        lowercase: true,
        digits: true,
        symbols: true,
        excludeAmbiguous: true,
        symbolGroups: ['punctuation', 'brackets', 'separators', 'special'],
        customCharacters: '',
        excludedCharacters: '',
        requireEachGroup: true,
    },
    maximum: {
        length: 40,
        uppercase: true,
        lowercase: true,
        digits: true,
        symbols: true,
        excludeAmbiguous: false,
        symbolGroups: ['punctuation', 'brackets', 'separators', 'special'],
        customCharacters: '',
        excludedCharacters: '',
        requireEachGroup: true,
    },
    compatible: {
        length: FILEN_BRIDGE_MAX_LENGTH,
        uppercase: true,
        lowercase: true,
        digits: true,
        symbols: false,
        excludeAmbiguous: true,
        symbolGroups: [],
        customCharacters: '',
        excludedCharacters: FILEN_BRIDGE_REJECTED_CHARACTERS,
        requireEachGroup: true,
    },
};

export function passwordCommandArgs(settings: PasswordForgeSettings, count = 1) {
    return {
        length: settings.length,
        uppercase: settings.uppercase,
        lowercase: settings.lowercase,
        digits: settings.digits,
        symbols: settings.symbols,
        excludeAmbiguous: settings.excludeAmbiguous,
        count,
        symbolGroups: settings.symbolGroups,
        customCharacters: settings.customCharacters || null,
        excludedCharacters: settings.excludedCharacters || null,
        requireEachGroup: settings.requireEachGroup,
    };
}

export function entropyCommandArgs(settings: PasswordForgeSettings) {
    const { count: _count, requireEachGroup: _required, ...args } = passwordCommandArgs(settings);
    return args;
}

export function filenBridgeCredentialError(value: string, rejected = FILEN_BRIDGE_REJECTED_CHARACTERS): 'tooLong' | 'rejected' | null {
    if (value.length > FILEN_BRIDGE_MAX_LENGTH) return 'tooLong';
    // The S3 server also refuses a space or any character that is not ASCII.
    const plainOnly = rejected !== FILEN_BRIDGE_REJECTED_CHARACTERS;
    return [...value].some(char => rejected.includes(char) || (plainOnly && !/[!-~]/.test(char)))
        ? 'rejected'
        : null;
}
