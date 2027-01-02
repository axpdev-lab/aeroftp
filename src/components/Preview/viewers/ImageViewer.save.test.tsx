// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, type ComponentProps } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type ImageEditor from './ImageEditor';
import type { ImageSaveDialogProps } from './ImageSaveDialog';

type EditorProps = ComponentProps<typeof ImageEditor>;

const mocks = vi.hoisted(() => ({
    invoke: vi.fn(),
    dialog: null as unknown,
    editor: null as unknown,
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('../../../i18n', () => ({ useI18n: () => ({ t: (key: string) => key }), useTranslation: () => (key: string) => key }));
vi.mock('./ImageSaveDialog', () => ({
    ImageSaveDialog: (props: ImageSaveDialogProps) => { mocks.dialog = props; return null; },
}));

vi.mock('./ImageEditor', () => ({ default: (props: EditorProps) => { mocks.editor = props; return null; } }));

import { ImageViewer } from './ImageViewer';

const picture = (name: string) => ({
    name: `${name}.png`, path: `/pics/${name}.png`, size: 1, isRemote: false, blobUrl: `blob:${name}`,
});
const saved = (name: string) => ({ path: `/pics/${name}.png`, width: 1, height: 1, size: 1, format: 'png' });
const dialog = () => mocks.dialog as ImageSaveDialogProps;

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
    URL.createObjectURL = vi.fn(() => 'blob:reloaded');
    URL.revokeObjectURL = vi.fn();
    mocks.invoke.mockReset().mockImplementation((command: string) => Promise.resolve(command === 'read_local_file_base64' ? btoa('x') : null));
    host = document.createElement('div');
    document.body.appendChild(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    vi.unstubAllGlobals();
});

const show = (name: string) => act(async () => root.render(<ImageViewer file={picture(name) as never} />));
const sources = () => [...host.querySelectorAll('img')].map((img) => img.getAttribute('src'));
const reads = () => mocks.invoke.mock.calls.filter(([command]) => command === 'read_local_file_base64');

describe('a save that ends after its dialog was closed', () => {
    it('reads the replaced file again while that file is shown', async () => {
        await show('a');
        await act(async () => { dialog().onSaved(saved('a') as never); });
        expect(reads()).toEqual([['read_local_file_base64', { path: '/pics/a.png' }]]);
        expect(sources()).toContain('blob:reloaded');
    });

    it('leaves another picture alone, and still reports the changed file', async () => {
        const changed = vi.fn();
        window.addEventListener('file-changed', changed);
        await show('a');
        const ended = dialog().onSaved;
        await show('b');
        await act(async () => { ended(saved('a') as never); });
        window.removeEventListener('file-changed', changed);
        expect(changed).toHaveBeenCalledTimes(1);
        expect(reads()).toEqual([]);
        expect(sources()).not.toContain('blob:reloaded');
    });

    it('leaves another picture alone that was opened while the replaced file was read again', async () => {
        let read!: (base64: string) => void;
        mocks.invoke.mockImplementation((command: string) => command === 'read_local_file_base64'
            ? new Promise(resolve => { read = resolve; })
            : Promise.resolve(null));
        await show('a');
        await act(async () => { dialog().onSaved(saved('a') as never); });
        expect(reads()).toHaveLength(1);
        await show('b');
        // An edit made to it meanwhile stays too.
        await act(async () => {
            host.querySelectorAll('img').forEach((img) => img.dispatchEvent(new Event('load')));
            host.querySelector('[data-image-edit-toggle]')!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        });
        const editor = mocks.editor as EditorProps;
        await act(async () => editor.onEditStateChange({ ...editor.editState, brightness: 20 }));
        expect(dialog().editState.brightness).toBe(20);
        await act(async () => read(btoa('x')));
        expect(sources()).toContain('blob:b');
        expect(sources()).not.toContain('blob:reloaded');
        expect(dialog().editState.brightness).toBe(20);
    });
});
