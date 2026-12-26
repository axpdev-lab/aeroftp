// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';
import { localFolderHere, localRootOf, systemRoot } from './localStartFolder';

describe('a saved local folder on this computer', () => {
    const windows = 'C:\\Users\\me';
    it.each([
        ['D:\\Work', 'D:\\Work'],
        ['D:/Work', 'D:/Work'],
        ['D:', 'D:/'],
        ['\\\\nas\\share', '\\\\nas\\share'],
        ['//nas/share', '//nas/share'],
        ['/home/me/site', null],
        ['/', null],
        ['Documents', null],
        ['D:Work', null],
        ['', null],
    ])('on Windows, %j opens as %j', (saved, here) => {
        expect(localFolderHere(saved, windows)).toBe(here);
    });

    it.each([
        ['/home/me/site', '/home/me/site'],
        ['/', '/'],
        ['C:\\Users\\me', null],
        ['D:/Work', null],
        ['Documents', null],
        ['', null],
    ])('on Linux and macOS, %j opens as %j', (saved, here) => {
        expect(localFolderHere(saved, '/home/me')).toBe(here);
    });

    it('knows the root of each system', () => {
        expect(localRootOf(windows)).toBe('C:/');
        expect(localRootOf('\\\\server\\homes\\me')).toBe('\\\\server\\homes');
        expect(localRootOf('/home/me')).toBe('/');
        expect(systemRoot('Win32')).toBe('C:/');
        expect(systemRoot('Linux x86_64')).toBe('/');
    });
});
