// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';
import src from './App.tsx?raw';
import b2 from './components/B2HiddenManager.tsx?raw';
import dropbox from './components/DropboxTrashManager.tsx?raw';

/** Every trash window App can show, read from its own states, so that a new
 *  one left out of the lists below fails here. */
const windows = [...src.matchAll(/const \[show(\w*Trash|B2Hidden), setShow\1\] = useState\(false\);/g)].map(m => m[1]);

describe('a trash window and the connection it was opened on', () => {
    it('is closed, whichever it is, when the connection on screen changes', () => {
        expect(windows.length).toBeGreaterThanOrEqual(19);
        const closing = src.match(/useEffect\(\(\) => \{\s*\[(setShowZohoTrash[^\]]*)\]\.forEach\(show => show\(false\)\);\s*\}, \[([^\]]*)\]\);/);
        expect(closing).not.toBeNull();
        expect(closing![1].split(',').map(s => s.trim()).sort()).toEqual(windows.map(w => `setShow${w}`).sort());
        expect(closing![2].split(',').map(s => s.trim())).toEqual(
            expect.arrayContaining(['activeSessionId', 'cloudConnectionOwner', 'isConnected', 'accountLockState']));
    });

    it('keeps the shortcuts and the agent off the files it covers', () => {
        const open = src.match(/const trashWindowOpen = ([^;]*);/);
        expect(open![1].split('||').map(s => s.trim()).sort()).toEqual(windows.map(w => `show${w}`).sort());
        expect(src).toContain('useKeyboardShortcuts(trashWindowOpen ? {} : {');
        expect(src).toMatch(/blocked: [^\n]*\n[^\n]*\|\| trashWindowOpen,/);
    });

    it('is not opened while the backend still holds another connection', () => {
        expect(src).toMatch(/if \(backendServesLiveTab\(\)\) handler\(\);\s*else notify\.error\(/);
    });

    it('deletes by path only on the connection the batch started on', () => {
        for (const source of [b2, dropbox]) {
            expect(source).not.toMatch(/for \(const path of paths\) \{\s*(?:const versions = )?await invoke(?:<number>)?\('\w+_permanent_delete'/);
            expect(source).toContain('forEachOnConnection(paths, t(\'toast.remoteTargetChanged\')');
        }
    });
});
