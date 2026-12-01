// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
import { describe, expect, it } from 'vitest';
import { isMsixInstall, startupTaskEnabled, startupTaskHintKey } from './storeAutostart';

describe('storeAutostart helpers', () => {
  it('detects the msix install format case-insensitively', () => {
    expect(isMsixInstall('msix')).toBe(true);
    expect(isMsixInstall('MSIX')).toBe(true);
    expect(isMsixInstall('msi')).toBe(false);
    expect(isMsixInstall('portable')).toBe(false);
    expect(isMsixInstall(null)).toBe(false);
    expect(isMsixInstall(undefined)).toBe(false);
  });

  it('counts enabled and enabledByPolicy as on', () => {
    expect(startupTaskEnabled('enabled')).toBe(true);
    expect(startupTaskEnabled('enabledByPolicy')).toBe(true);
    expect(startupTaskEnabled('disabled')).toBe(false);
    expect(startupTaskEnabled('disabledByUser')).toBe(false);
    expect(startupTaskEnabled('disabledByPolicy')).toBe(false);
    expect(startupTaskEnabled(null)).toBe(false);
  });

  it('maps only the refusal states to a hint key', () => {
    expect(startupTaskHintKey('disabledByUser')).toBe('settings.autostartStoreDisabledByUser');
    expect(startupTaskHintKey('disabledByPolicy')).toBe('settings.autostartStoreDisabledByPolicy');
    expect(startupTaskHintKey('enabled')).toBeNull();
    expect(startupTaskHintKey('disabled')).toBeNull();
    expect(startupTaskHintKey(null)).toBeNull();
  });
});
