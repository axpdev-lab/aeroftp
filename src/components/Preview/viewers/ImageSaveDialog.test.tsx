// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ImageSaveDialog } from './ImageSaveDialog';
import { INITIAL_EDIT_STATE, type EditState, type ImageSource } from '../types';

const mocks = vi.hoisted(() => ({
    invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('../../../i18n', () => ({
    useI18n: () => ({ t: (key: string) => key, language: 'en' }),
}));
vi.mock('../../../hooks/useDraggableModal', () => ({
    useDraggableModal: () => ({ panelProps: {}, dragHandleProps: {} }),
}));

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function deferred<T>() {
    let resolve!: (value: T) => void;
    let reject!: (reason: unknown) => void;
    const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
}

let host: HTMLDivElement;
let root: Root;

const flush = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 0)); });

beforeEach(() => {
    host = document.createElement('div');
    document.body.appendChild(host);
    root = createRoot(host);
    mocks.invoke.mockReset().mockImplementation((cmd: string) => {
        if (cmd === 'image_source_format') return Promise.resolve({ format: 'png', multiFrame: false });
        if (cmd === 'process_image') {
            return Promise.resolve({ path: '/out.png', width: 4, height: 2, size: 10, format: 'png' });
        }
        return Promise.resolve(null);
    });
});

afterEach(() => {
    act(() => root.unmount());
    host.remove();
});

const baseProps = {
    isOpen: true,
    filePath: '/pics/photo.png',
    fileName: 'photo.png',
    editState: INITIAL_EDIT_STATE as EditState,
    originalDimensions: { width: 400, height: 300 },
    onSaved: vi.fn(),
    onClose: vi.fn(),
};

async function renderDialog(overrides: Partial<typeof baseProps> = {}) {
    await act(async () => {
        root.render(<ImageSaveDialog {...baseProps} {...overrides} />);
    });
    await flush();
}

const byTestId = (id: string) => host.querySelector(`[data-testid="${id}"]`) as HTMLElement | null;
const toggle = () => byTestId('webp-lossless-toggle') as HTMLInputElement | null;
const saveCopyBtn = () => byTestId('save-copy-button') as HTMLButtonElement | null;
const replaceBtn = () => byTestId('save-replace-button') as HTMLButtonElement | null;
const badgeEl = () => byTestId('format-loss-badge');
const badge = () => badgeEl()?.textContent?.trim();
const ackBox = () => byTestId('reencode-ack') as HTMLInputElement | null;
const reencodeBox = () => byTestId('reencode-warning') ?? null;

const processCalls = () => mocks.invoke.mock.calls.filter(([cmd]) => cmd === 'process_image');
const probeCalls = () => mocks.invoke.mock.calls.filter(([cmd]) => cmd === 'image_source_format');

async function clickEl(el: HTMLElement | null) {
    expect(el).not.toBeNull();
    await act(async () => { el!.click(); });
}

async function changeSelect(value: string) {
    const select = host.querySelector('select') as HTMLSelectElement;
    const setter = Object.getOwnPropertyDescriptor(window.HTMLSelectElement.prototype, 'value')!.set!;
    await act(async () => {
        setter.call(select, value);
        select.dispatchEvent(new Event('change', { bubbles: true }));
    });
}

async function changeRange(el: HTMLInputElement, value: number) {
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')!.set!;
    await act(async () => {
        setter.call(el, String(value));
        el.dispatchEvent(new Event('input', { bubbles: true }));
    });
}

const T = (k: string) => `preview.image.edit.${k}`;

describe('ImageSaveDialog WebP source probe and encoding options', () => {
    it('probes image_source_format on open and blocks saves until the probe resolves', async () => {
        const probe = deferred<ImageSource>();
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return probe.promise;
            return Promise.resolve({ path: '/x', width: 1, height: 1, size: 1, format: 'png' });
        });
        await renderDialog({ filePath: '/pics/pic.webp', fileName: 'pic.webp' });
        expect(probeCalls()).toEqual([['image_source_format', { inputPath: '/pics/pic.webp' }]]);
        expect(saveCopyBtn()?.disabled).toBe(true);
        expect(replaceBtn()?.disabled).toBe(true);
        await clickEl(saveCopyBtn());
        expect(processCalls()).toHaveLength(0);

        await act(async () => { probe.resolve({ format: 'webp-lossless', multiFrame: false }); });
        await flush();
        expect(saveCopyBtn()?.disabled).toBe(false);
    });

    it('defaults lossy WebP source to lossy output with quality 80 and saves WebP to WebP without acknowledgement', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'webp-lossy', multiFrame: false });
            return Promise.resolve({ path: '/pics/pic_edited.webp', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/pic.webp', fileName: 'pic.webp' });
        expect(toggle()?.checked).toBe(false);
        const slider = byTestId('webp-quality-slider') as HTMLInputElement | null;
        expect(slider).not.toBeNull();
        expect(Number(slider!.value)).toBe(80);
        expect(badge()).toBe(T('lossy'));
        expect(badgeEl()?.className).toContain('amber');
        expect(badgeEl()?.parentElement?.textContent).toContain(T('formatLossyNote'));

        expect(reencodeBox()).toBeNull();
        expect(ackBox()).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
        await changeRange(slider!, 65);
        await clickEl(saveCopyBtn());
        expect(processCalls()).toHaveLength(1);
        expect(processCalls()[0][1]).toMatchObject({
            inputPath: '/pics/pic.webp',
            outputPath: '/pics/pic_edited.webp',
            webpQuality: 65,
            jpegQuality: null,
        });
    });

    it('keeps animated VP8 still exports lossless by default and needs no ack for WebP to WebP', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'webp-lossy', multiFrame: true });
            return Promise.resolve({ path: '/pics/animated_edited.webp', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/animated.webp', fileName: 'animated.webp' });
        expect(toggle()?.checked).toBe(true);
        expect(badge()).toBe(T('lossless'));
        expect(reencodeBox()).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);

        await clickEl(toggle());
        expect(toggle()?.checked).toBe(false);
        expect(badge()).toBe(T('lossy'));
        expect(badgeEl()?.className).toContain('amber');
        expect(badgeEl()?.parentElement?.textContent).toContain(T('formatLossyNote'));
        expect(reencodeBox()).toBeNull();
        expect(ackBox()).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()).toHaveLength(1);
        expect(processCalls()[0][1]).toMatchObject({ webpQuality: 80, jpegQuality: null });
    });

    it('defaults lossless WebP source to lossless WebP with lossless badge and null webpQuality', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'webp-lossless', multiFrame: false });
            return Promise.resolve({ path: '/pics/pic_edited.webp', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/pic.webp', fileName: 'pic.webp' });
        expect(toggle()?.checked).toBe(true);
        expect(byTestId('webp-quality-slider')).toBeNull();
        expect(badge()).toBe(T('lossless'));
        expect(reencodeBox()).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[0][1]).toMatchObject({ webpQuality: null, jpegQuality: null });
    });

    it('keeps WebP quality independent from JPEG quality which remains 90 by default', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'webp-lossy', multiFrame: false });
            return Promise.resolve({ path: '/out', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/pic.webp', fileName: 'pic.webp' });
        await changeRange(byTestId('webp-quality-slider') as HTMLInputElement, 55);
        await changeSelect('jpg');
        const jpegSlider = byTestId('jpeg-quality-slider') as HTMLInputElement | null;
        expect(jpegSlider).not.toBeNull();
        expect(Number(jpegSlider!.value)).toBe(90);
        expect(byTestId('webp-quality-slider')).toBeNull();
        await changeRange(jpegSlider!, 70);

        await changeSelect('webp');
        expect(Number((byTestId('webp-quality-slider') as HTMLInputElement).value)).toBe(55);
        expect(reencodeBox()).toBeNull();
        expect(ackBox()).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[0][1]).toMatchObject({ webpQuality: 55, jpegQuality: null });

        await changeSelect('jpg');
        expect(Number((byTestId('jpeg-quality-slider') as HTMLInputElement).value)).toBe(70);
    });

    it('shows lossless badge and skips lossy reencode ack for lossless WebP target even from JPEG', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'jpg', multiFrame: false });
            return Promise.resolve({ path: '/out', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/photo.jpg', fileName: 'photo.jpg' });
        await changeSelect('webp');
        expect(toggle()?.checked).toBe(true);
        expect(badge()).toBe(T('lossless'));
        expect(reencodeBox()).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[0][1]).toMatchObject({ webpQuality: null, jpegQuality: null });
    });

    it('guards JPEG to lossy WebP and clears the guard and switches badge back to lossless when toggled on', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'jpg', multiFrame: false });
            return Promise.resolve({ path: '/out', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/photo.jpg', fileName: 'photo.jpg' });
        await changeSelect('webp');
        await clickEl(toggle());
        expect(badge()).toBe(T('lossy'));
        expect(reencodeBox()).not.toBeNull();
        expect(reencodeBox()!.textContent).toContain(T('reencodeWarnNote'));
        expect(saveCopyBtn()?.disabled).toBe(true);

        await clickEl(toggle());
        expect(badge()).toBe(T('lossless'));
        expect(reencodeBox()).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
    });

    it('guards GIF to lossy WebP and lossy WebP to GIF with reencodeWarnNote', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'gif', multiFrame: false });
            return Promise.resolve({ path: '/pics/anim_edited.webp', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/anim.gif', fileName: 'anim.gif' });
        await changeSelect('webp');
        expect(toggle()?.checked).toBe(true);
        await clickEl(toggle());
        expect(badge()).toBe(T('lossy'));
        expect(reencodeBox()?.textContent).toContain(T('reencodeWarnNote'));
        expect(saveCopyBtn()?.disabled).toBe(true);
        await clickEl(ackBox());
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[0][1]).toMatchObject({ webpQuality: 80, jpegQuality: null });

        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'webp-lossy', multiFrame: false });
            return Promise.resolve({ path: '/pics/pic_edited.gif', width: 4, height: 2, size: 10, format: 'gif' });
        });
        await renderDialog({ filePath: '/pics/pic.webp', fileName: 'pic.webp', isOpen: false });
        await renderDialog({ filePath: '/pics/pic.webp', fileName: 'pic.webp', isOpen: true });
        await changeSelect('gif');
        expect(badge()).toBe(T('lossy'));
        expect(reencodeBox()?.textContent).toContain(T('reencodeWarnNote'));
        expect(saveCopyBtn()?.disabled).toBe(true);
        await clickEl(ackBox());
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[1][1]).toMatchObject({ webpQuality: null, jpegQuality: null });
    });

    it('guards lossy WebP to JPEG reencode and keeps same JPEG save unguarded', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'webp-lossy', multiFrame: false });
            return Promise.resolve({ path: '/pics/pic_edited.jpg', width: 4, height: 2, size: 10, format: 'jpg' });
        });
        await renderDialog({ filePath: '/pics/pic.webp', fileName: 'pic.webp' });
        await changeSelect('jpg');
        expect(badge()).toBe(T('lossy'));
        expect(reencodeBox()).not.toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(true);
        await clickEl(ackBox() ?? null);
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[0][1]).toMatchObject({ webpQuality: null, jpegQuality: 90 });

        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'jpg', multiFrame: false });
            return Promise.resolve({ path: '/pics/photo_edited.jpg', width: 4, height: 2, size: 10, format: 'jpg' });
        });
        await renderDialog({ filePath: '/pics/photo.jpg', fileName: 'photo.jpg', isOpen: false });
        await renderDialog({ filePath: '/pics/photo.jpg', fileName: 'photo.jpg', isOpen: true });
        expect(reencodeBox()).toBeNull();
        expect(badge()).toBe(T('lossy'));
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[1][1]).toMatchObject({ jpegQuality: 90, webpQuality: null });
    });

    it('tracks real probed content rather than filename extension for source lossiness', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'webp-lossy', multiFrame: false });
            return Promise.resolve({ path: '/out', width: 1, height: 1, size: 1, format: 'jpg' });
        });
        await renderDialog({ filePath: '/pics/misnamed.png', fileName: 'misnamed.png' });
        await changeSelect('jpg');
        expect(badge()).toBe(T('lossy'));
        expect(reencodeBox()).not.toBeNull();
        expect(reencodeBox()!.textContent).toContain(T('reencodeWarnNote'));
        expect(saveCopyBtn()?.disabled).toBe(true);
    });

    it('uses probed JPEG rather than a misleading .webp extension to guard lossy WebP output', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'jpg', multiFrame: false });
            return Promise.resolve({ path: '/pics/misnamed_edited.webp', width: 4, height: 2, size: 10, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/misnamed.webp', fileName: 'misnamed.webp' });
        expect(toggle()?.checked).toBe(true);
        expect(reencodeBox()).toBeNull();

        await clickEl(toggle());
        expect(badge()).toBe(T('lossy'));
        expect(badgeEl()?.className).toContain('amber');
        expect(badgeEl()?.parentElement?.textContent).toContain(T('formatLossyNote'));
        expect(reencodeBox()?.textContent).toContain(T('reencodeWarnNote'));
        expect(saveCopyBtn()?.disabled).toBe(true);
        await clickEl(ackBox());
        expect(saveCopyBtn()?.disabled).toBe(false);
        await clickEl(saveCopyBtn());
        expect(processCalls()[0][1]).toMatchObject({ webpQuality: 80, jpegQuality: null });
    });

    it('blocks lossy WebP when an output side exceeds 16383 and suggests lossless escape', async () => {
        await renderDialog({
            filePath: '/pics/big.webp',
            fileName: 'big.webp',
            originalDimensions: { width: 17000, height: 500 },
        });
        expect(toggle()?.checked).toBe(true);
        expect(byTestId('webp-limit-warning')).toBeNull();

        await clickEl(toggle());
        const warning = byTestId('webp-limit-warning');
        expect(warning).not.toBeNull();
        expect(warning!.textContent).toContain(T('webpLimit'));
        expect(saveCopyBtn()?.disabled).toBe(true);
        expect(replaceBtn()?.disabled).toBe(true);
        await clickEl(saveCopyBtn());
        expect(processCalls()).toHaveLength(0);

        await clickEl(toggle());
        expect(byTestId('webp-limit-warning')).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
    });

    it('allows lossy WebP when resize brings the output sides within 16383', async () => {
        await renderDialog({
            filePath: '/pics/big.webp',
            fileName: 'big.webp',
            originalDimensions: { width: 17000, height: 500 },
            editState: { ...INITIAL_EDIT_STATE, resize: { width: 16000, height: 470 } },
        });
        await clickEl(toggle());
        expect(byTestId('webp-limit-warning')).toBeNull();
        expect(saveCopyBtn()?.disabled).toBe(false);
    });

    it('disables Replace on mismatched format, allows canonical aliases, and writes the original extension path', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format: 'jpg', multiFrame: false });
            return Promise.resolve({ path: '/pics/photo.jpeg', width: 4, height: 2, size: 10, format: 'jpeg' });
        });
        await renderDialog({ filePath: '/pics/photo.jpeg', fileName: 'photo.jpeg' });
        expect(replaceBtn()?.disabled).toBe(false);
        await changeSelect('webp');
        expect(replaceBtn()?.disabled).toBe(true);
        await clickEl(replaceBtn());
        expect(processCalls()).toHaveLength(0);

        await changeSelect('jpg');
        expect(replaceBtn()?.disabled).toBe(false);
        await clickEl(replaceBtn());
        expect(processCalls()).toHaveLength(1);
        expect(processCalls()[0][1]).toMatchObject({ outputPath: '/pics/photo.jpeg' });
    });

    it('says why Replace is off, and takes .jfif for the JPEG it is', async () => {
        await renderDialog({ filePath: '/pics/photo.jpe', fileName: 'photo.jpe' });
        expect(replaceBtn()?.disabled).toBe(true);
        expect(byTestId('replace-note')?.textContent).toBe(T('replaceFormatNote'));
        expect(saveCopyBtn()?.disabled).toBe(false);

        await renderDialog({ filePath: '/pics/photo.jfif', fileName: 'photo.jfif' });
        expect(replaceBtn()?.disabled).toBe(false);
        expect(byTestId('replace-note')?.textContent).toBe(T('saveReplaceConfirm'));
        await changeSelect('png');
        expect(byTestId('replace-note')?.textContent).toBe(T('replaceFormatNote'));
    });

    it.each([
        ['webp-lossy', 'webp'], ['webp-lossless', 'webp'], ['gif', 'gif'], ['png', 'png'], ['tiff', 'tiff'],
    ])('asks before an animated or paged %s original is replaced by one frame', async (format, ext) => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.resolve({ format, multiFrame: true });
            return Promise.resolve({ path: '/out', width: 4, height: 2, size: 10, format: ext });
        });
        await renderDialog({ filePath: `/pics/many.${ext}`, fileName: `many.${ext}` });
        expect(byTestId('one-frame-warning')?.textContent).toContain(T('oneFrameNote'));
        // The copy leaves the original whole: it is announced, not held back.
        expect(saveCopyBtn()?.disabled).toBe(false);
        expect(replaceBtn()?.disabled).toBe(true);
        await clickEl(replaceBtn());
        expect(processCalls()).toHaveLength(0);

        await clickEl(byTestId('one-frame-ack'));
        expect(replaceBtn()?.disabled).toBe(false);
        await clickEl(replaceBtn());
        expect(processCalls()[0][1]).toMatchObject({ outputPath: `/pics/many.${ext}` });

        // Another file asks again, and a still one does not ask.
        await renderDialog({ filePath: `/pics/other.${ext}`, fileName: `other.${ext}` });
        expect(replaceBtn()?.disabled).toBe(true);
        mocks.invoke.mockImplementation(() => Promise.resolve({ format, multiFrame: false }));
        await renderDialog({ filePath: `/pics/still.${ext}`, fileName: `still.${ext}` });
        expect(byTestId('one-frame-warning')).toBeNull();
        expect(replaceBtn()?.disabled).toBe(false);
    });

    it('allows tif extension with tiff format and case-insensitive JPG extension for Replace', async () => {
        await renderDialog({ filePath: '/pics/scan.tif', fileName: 'scan.tif' });
        await changeSelect('tiff');
        expect(replaceBtn()?.disabled).toBe(false);
        await clickEl(replaceBtn());
        expect(processCalls()[0][1]).toMatchObject({ outputPath: '/pics/scan.tif' });

        await renderDialog({ filePath: '/pics/PHOTO.JPG', fileName: 'PHOTO.JPG' });
        expect(replaceBtn()?.disabled).toBe(false);
    });

    it('handles probe failure by surfacing an error and keeping saves blocked', async () => {
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') return Promise.reject(new Error('corrupt webp header'));
            return Promise.resolve({ path: '/out', width: 1, height: 1, size: 1, format: 'png' });
        });
        await renderDialog();
        expect(saveCopyBtn()?.disabled).toBe(true);
        expect(replaceBtn()?.disabled).toBe(true);
        const errEl = byTestId('source-probe-error') ?? host.querySelector('.text-red-400');
        expect(errEl?.textContent ?? '').not.toHaveLength(0);
        await clickEl(saveCopyBtn());
        expect(processCalls()).toHaveLength(0);
    });

    it('ignores a stale probe from a previous file or closed dialog', async () => {
        const firstProbe = deferred<ImageSource>();
        let call = 0;
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') {
                call += 1;
                return call === 1 ? firstProbe.promise : Promise.resolve({ format: 'webp-lossless', multiFrame: false });
            }
            return Promise.resolve({ path: '/out', width: 1, height: 1, size: 1, format: 'webp' });
        });
        await renderDialog({ filePath: '/pics/first.webp', fileName: 'first.webp' });
        expect(probeCalls()).toHaveLength(1);

        await renderDialog({ filePath: '/pics/second.webp', fileName: 'second.webp' });
        expect(probeCalls()).toHaveLength(2);
        expect(probeCalls()[1][1]).toEqual({ inputPath: '/pics/second.webp' });

        await act(async () => { firstProbe.resolve({ format: 'webp-lossy', multiFrame: false }); });
        await flush();
        expect(toggle()?.checked).toBe(true);
        expect(byTestId('webp-quality-slider')).toBeNull();
        expect(replaceBtn()?.disabled).toBe(false);
    });

    it('does not start a second save while one from before a close still runs', async () => {
        let finish: (result: unknown) => void = () => {};
        const save = new Promise((resolve) => { finish = resolve; });
        mocks.invoke.mockImplementation((command: string) => command === 'image_source_format'
            ? Promise.resolve({ format: 'png', multiFrame: false })
            : save);
        const saves = () => mocks.invoke.mock.calls.filter(([command]) => command === 'process_image').length;

        await renderDialog({ filePath: '/pics/a.png', fileName: 'a.png' });
        await act(async () => replaceBtn()!.click());
        await renderDialog({ filePath: '/pics/a.png', fileName: 'a.png', isOpen: false });
        await renderDialog({ filePath: '/pics/a.png', fileName: 'a.png' });
        expect(replaceBtn()!.disabled).toBe(true);
        expect(saveCopyBtn()!.disabled).toBe(true);
        await act(async () => replaceBtn()!.click());
        expect(saves()).toBe(1);

        await act(async () => finish({ path: '/pics/a.png' }));
        await flush();
        expect(replaceBtn()!.disabled).toBe(false);
    });

    it('does not reuse the probe from a closed session when reopened', async () => {
        const firstProbe = deferred<ImageSource>();
        let call = 0;
        mocks.invoke.mockImplementation((cmd: string) => {
            if (cmd === 'image_source_format') {
                call += 1;
                return call === 1 ? firstProbe.promise : new Promise<string>(() => undefined);
            }
            return Promise.resolve({ path: '/out', width: 1, height: 1, size: 1, format: 'png' });
        });
        await renderDialog({ filePath: '/pics/a.png', fileName: 'a.png' });
        await renderDialog({ filePath: '/pics/a.png', fileName: 'a.png', isOpen: false });
        await renderDialog({ filePath: '/pics/a.png', fileName: 'a.png', isOpen: true });
        expect(probeCalls()).toHaveLength(2);

        await act(async () => { firstProbe.resolve({ format: 'png', multiFrame: false }); });
        await flush();
        expect(saveCopyBtn()?.disabled).toBe(true);
        expect(replaceBtn()?.disabled).toBe(true);
    });
});
