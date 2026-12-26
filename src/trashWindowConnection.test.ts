// SPDX-License-Identifier: GPL-3.0-or-later
import { beforeEach, describe, expect, it, vi } from 'vitest';
import src from './App.tsx?raw';
import b2 from './components/B2HiddenManager.tsx?raw';
import dropbox from './components/DropboxTrashManager.tsx?raw';
import { forEachOnConnection } from './utils/forEachOnConnection';

const connection = vi.hoisted(() => ({ generation: 1 }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => connection.generation) }));

/** Every trash window App can show, read from its own states, so that a new
 *  one left out of the lists below fails here. */
const windows = [...src.matchAll(/const \[show(\w*Trash|B2Hidden), setShow\1\] = useState\(false\);/g)].map(m => m[1]);

describe('a trash window and the connection it was opened on', () => {
    it('is closed, whichever it is, when the connection on screen changes', () => {
        expect(windows.length).toBeGreaterThanOrEqual(19);
        const closing = src.match(/useEffect\(\(\) => \{\s*\[(setShowZohoTrash[^\]]*)\]\.forEach\(show => show\(false\)\);([^}]*)\}, \[([^\]]*)\]\);/);
        expect(closing).not.toBeNull();
        expect(closing![1].split(',').map(s => s.trim()).sort()).toEqual(windows.map(w => `setShow${w}`).sort());
        // A window that opens after a wait must not open once this has run: its
        // turn is taken here, and it looks at its turn before it shows.
        const turns = [...src.matchAll(/const (\w+TrashOpenSeqRef) = useRef\(0\);/g)].map(m => m[1]);
        expect(turns.sort()).toEqual(['dosyaTrashOpenSeqRef', 'nextcloudTrashOpenSeqRef']);
        for (const turn of turns) {
            expect(closing![2]).toContain(`${turn}.current += 1;`);
            expect(src).toMatch(new RegExp(`if \\(seq !== ${turn}\\.current\\) return;[^}]*?if \\(queuedTargetProblem`));
        }
        expect(closing![3].split(',').map(s => s.trim())).toEqual(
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

describe('forEachOnConnection', () => {
    beforeEach(() => { connection.generation = 1; });

    it('acts on every item while the connection stays', async () => {
        const done: string[] = [];
        await forEachOnConnection(['/a', '/b'], 'changed', async path => { done.push(path); });
        expect(done).toEqual(['/a', '/b']);
    });

    it('leaves the rest alone once another connection took over', async () => {
        const done: string[] = [];
        await expect(forEachOnConnection(['/a', '/b', '/c'], 'changed', async path => {
            done.push(path);
            connection.generation = 2;
        })).rejects.toThrow('changed');
        expect(done).toEqual(['/a']);
    });
});
