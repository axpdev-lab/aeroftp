// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { isNewerRelease } from './releaseVersion';

describe('isNewerRelease', () => {
  it('reports a higher release as newer', () => {
    expect(isNewerRelease('4.2.1', '4.2.0')).toBe(true);
    expect(isNewerRelease('4.3.0', '4.2.9')).toBe(true);
    expect(isNewerRelease('5.0.0', '4.10.10')).toBe(true);
  });

  it('never reports an older or equal release as newer', () => {
    expect(isNewerRelease('4.1.3', '4.2.0')).toBe(false);
    expect(isNewerRelease('4.2.0', '4.2.0')).toBe(false);
    expect(isNewerRelease('4.9.0', '4.10.0')).toBe(false);
  });

  it('applies pre-release precedence', () => {
    expect(isNewerRelease('4.2.0', '4.2.0-rc.1')).toBe(true);
    expect(isNewerRelease('4.2.0-rc.1', '4.2.0')).toBe(false);
    expect(isNewerRelease('4.2.0-rc.10', '4.2.0-rc.2')).toBe(true);
  });

  it('accepts a leading v and ignores build metadata', () => {
    expect(isNewerRelease('v4.2.1', '4.2.0')).toBe(true);
    expect(isNewerRelease('4.2.0+build.7', '4.2.0')).toBe(false);
  });

  it('treats missing or unparsable versions as not newer', () => {
    expect(isNewerRelease(undefined, '4.2.0')).toBe(false);
    expect(isNewerRelease('', '4.2.0')).toBe(false);
    expect(isNewerRelease('latest', '4.2.0')).toBe(false);
    expect(isNewerRelease('4.2.1', 'dev')).toBe(false);
  });
});
