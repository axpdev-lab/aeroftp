// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { noteSavedAccountStamp, savedAccountStamp } from './savedAccountStamps';

describe('savedAccountStamp', () => {
  it('is empty with no profile or before its login', () => {
    expect(savedAccountStamp(null)).toBe('');
    expect(savedAccountStamp(undefined)).toBe('');
    expect(savedAccountStamp('never-logged-in')).toBe('');
  });

  it('records the stamp a use_saved_credential connect answered, under its profile', () => {
    noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'srv-stamp-1' }, { message: 'ok', account_stamp: 'stamp-a' });
    expect(savedAccountStamp('srv-stamp-1')).toBe('stamp-a');
    expect(savedAccountStamp('other')).toBe('');
  });

  it('records nothing for a connect that did not ask, or has no profile id', () => {
    noteSavedAccountStamp({ profile_id: 'srv-stamp-2' }, { account_stamp: 'stamp-b' });
    noteSavedAccountStamp({ use_saved_credential: true }, { account_stamp: 'stamp-c' });
    noteSavedAccountStamp({ use_saved_credential: true, profile_id: '' }, { account_stamp: 'stamp-d' });
    expect(savedAccountStamp('srv-stamp-2')).toBe('');
  });

  it('records an empty stamp for an answer without one, as an old backend gives', () => {
    noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'srv-stamp-3' }, 'connected');
    expect(savedAccountStamp('srv-stamp-3')).toBe('');
  });

  it('a typed-password login does not inherit the stamp a saved login recorded', () => {
    // Typed A, then a saved login of the same profile records its stamp,
    // then typed A again: the typed connection holds its password itself,
    // so its stamp stays empty in both modes of the lookup.
    expect(savedAccountStamp('srv-stamp-5', false)).toBe('');
    noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'srv-stamp-5' }, { account_stamp: 'stamp-a' });
    expect(savedAccountStamp('srv-stamp-5', true)).toBe('stamp-a');
    expect(savedAccountStamp('srv-stamp-5', false)).toBe('');
  });

  it('a later login replaces the stamp', () => {
    noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'srv-stamp-4' }, { account_stamp: 'first' });
    noteSavedAccountStamp({ use_saved_credential: true, profile_id: 'srv-stamp-4' }, { account_stamp: 'second' });
    expect(savedAccountStamp('srv-stamp-4')).toBe('second');
  });
});
