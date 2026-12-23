import { describe, expect, it } from 'vitest';
import { isServerCopyStoppedError, serverCopySource } from './serverCopySource';

describe('serverCopySource', () => {
  it('sends an S3 folder with its trailing slash', () => {
    expect(serverCopySource('/docs', true, 's3', false)).toBe('/docs/');
    expect(serverCopySource('/docs/', true, 's3', false)).toBe('/docs/');
    // CodeRabbit on #1752: Swift, like S3, can hold an object and a folder of
    // one name, and its backend copies the object unless the slash is sent.
    expect(serverCopySource('/docs', true, 'swift', false)).toBe('/docs/');
    expect(serverCopySource('/docs', false, 'swift', false)).toBe('/docs');
    expect(serverCopySource('/docs', true, 'azure', false)).toBe('/docs/');
    expect(serverCopySource('/docs', false, 'azure', false)).toBe('/docs');
  });
  it('leaves files, other protocols, the crypt overlay and the root alone', () => {
    expect(serverCopySource('/docs', false, 's3', false)).toBe('/docs');
    expect(serverCopySource('/docs', true, 'webdav', false)).toBe('/docs');
    expect(serverCopySource('/docs', true, 's3', true)).toBe('/docs');
    expect(serverCopySource('/', true, 's3', false)).toBe('/');
  });
});

describe('isServerCopyStoppedError', () => {
  it.each([
    'Copy of /b/docs stopped after 2 of 5 objects: /b/docs is unchanged, and the 2 copies stay under /b/x, possibly beside objects others wrote there: check /b/x before removing anything or copying again',
    'Copy of /b/docs stopped before any object was copied: /b/docs is unchanged',
    'Copy of /b/docs stopped: /b/docs is unchanged, and what was already copied stays under /b/x, possibly beside objects others wrote there: check /b/x before removing anything or copying again',
  ])('reads the backend stop message %#', (message) => {
    expect(isServerCopyStoppedError(message)).toBe(true);
    expect(isServerCopyStoppedError(new Error(message))).toBe(true);
  });

  it.each([
    'Failed to copy: permission denied',
    'Copied 0 of 3 objects of /a to /b, then /a/x failed: HTTP 403',
    'Server copy failed: HTTP 500 (Copy of /a stopped)',
  ])('leaves another failure a failure %#', (message) => {
    expect(isServerCopyStoppedError(message)).toBe(false);
  });
});
