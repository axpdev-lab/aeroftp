// SPDX-License-Identifier: GPL-3.0-or-later
import { transformWithOxc } from 'vite';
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

    // The opening of App itself, with an answer of the backend that comes only
    // when the test sends it, and the closing App runs when the connection
    // changes. The target is reported unchanged, so only the turn can stop it.
    it.each([['Dosya', 'dosya: '], ['Nextcloud', 'handler = ']])('does not open the %s trash when the answer comes after a connection change', async (name, start) => {
        const turn = `${name.toLowerCase()}TrashOpenSeqRef`;
        const from = src.lastIndexOf(`${start}async () => {`, src.indexOf(`const seq = ++${turn}.current;`)) + start.length;
        const shows = `setShow${name}Trash(true);`;
        const opening = `${src.slice(from, src.indexOf(shows, from) + shows.length)}\n}`;
        const closing = src.match(/useEffect\(\(\) => \{\s*(\[setShowZohoTrash[^\]]*\]\.forEach\(show => show\(false\)\);[^}]*)\}, \[/)![1];
        const { code } = await transformWithOxc(`const open = ${opening};\nconst change = () => {${closing}};`, 'opening.ts');

        const app = () => {
            const shown: Record<string, boolean> = {};
            const setters = windows.map(w => (on: boolean) => { shown[w] = on; });
            const owner = vi.fn();
            const error = vi.fn();
            const answers: { resolve: (generation: number) => void; reject: (why: string) => void }[] = [];
            const invoke = vi.fn((_command: string) => new Promise<number>((resolve, reject) => { answers.push({ resolve, reject }); }));
            const { open, change } = new Function(
                ...windows.map(w => `setShow${w}`), 'dosyaTrashOpenSeqRef', 'nextcloudTrashOpenSeqRef', `set${name}TrashOwner`,
                'notify', 't', 'invoke', 'backendServesLiveTab', 'snapshotQueuedTarget', 'queuedTargetProblem', 'activeSessionId',
                `${code}\nreturn { open, change };`,
            )(...setters, { current: 0 }, { current: 0 }, owner, { error }, (key: string) => key, invoke, () => true, () => 'target', () => null, 's1') as
                { open: () => Promise<void>; change: () => void };
            return { open, change, shown, owner, error, answers, invoke };
        };

        // Answered while the connection stays: it opens on that connection.
        const stays = app();
        const opened = stays.open();
        expect(stays.invoke).toHaveBeenCalledWith('provider_connection_generation');
        stays.answers[0].resolve(7);
        await opened;
        expect(stays.owner).toHaveBeenCalledWith({ sessionId: 's1', generation: 7 });
        expect(stays.shown[`${name}Trash`]).toBe(true);

        // Answered, or refused, after the change: no window, and no message
        // about the connection that is no longer on screen.
        for (const late of ['answered', 'refused']) {
            const changed = app();
            const pending = changed.open();
            changed.change();
            if (late === 'answered') changed.answers[0].resolve(7);
            else changed.answers[0].reject('late');
            await pending;
            expect(changed.shown[`${name}Trash`], late).toBe(false);
            expect(changed.owner, late).not.toHaveBeenCalled();
            expect(changed.error, late).not.toHaveBeenCalled();
        }

        // Clicked again on the new connection before the old answer: only the
        // new one opens it.
        const twice = app();
        const first = twice.open();
        twice.change();
        const second = twice.open();
        twice.answers[1].resolve(8);
        await second;
        twice.answers[0].resolve(7);
        await first;
        expect(twice.owner.mock.calls).toEqual([[{ sessionId: 's1', generation: 8 }]]);
        expect(twice.shown[`${name}Trash`]).toBe(true);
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
