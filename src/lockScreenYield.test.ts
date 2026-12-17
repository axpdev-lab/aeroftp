// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// Key handlers registered in the capture phase on the window run before a lock
// screen's own capture listener when they were registered first, so each one
// must yield to a shown lock screen itself: keys typed on the unlock form must
// not leave crop mode, save an image edit or pick a prompt template. Each test
// mounts the real component, shows a lock element, dispatches the handled keys
// and asserts the action does not run, then removes the lock and asserts the
// same keys do run. (The connection cancel has its own test:
// useEscapeCancelsConnect.test.tsx.)
import { act, createElement, createRef } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { CropOverlay } from './components/Preview/viewers/CropOverlay';
import { ImageViewer } from './components/Preview/viewers/ImageViewer';
import PromptTemplateSelector from './components/DevTools/PromptTemplateSelector';
import type { PromptTemplate } from './components/DevTools/aiChatPromptTemplates';
import type { PreviewFileData } from './components/Preview/types';

const spies = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('./i18n', () => ({
    useI18n: () => ({ t: (k: string) => k }),
    useTranslation: () => (k: string) => k,
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: spies.invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('./utils/imagePreviewBg', () => ({
    useImagePreviewBg: () => ({ value: 'checkerboard', style: {} }),
    IMAGE_PREVIEW_BG_PRESETS: [{ id: 'checkerboard' }],
    writeImagePreviewBg: vi.fn(),
}));
vi.mock('./components/Preview/viewers/ImageEditor', () => ({ default: () => null }));

// jsdom has no ResizeObserver: a stand-in that records what is watched.
class FakeResizeObserver {
    observe() {}
    unobserve() {}
    disconnect() {}
}

// The viewer is 600 x 400; the image is shown at 400 x 300, centred, so it
// starts 100 px from the left and 50 px from the top of the overlay. The
// file itself is 800 x 600.
const OVERLAY = { left: 0, top: 0, width: 600, height: 400 };
const IMAGE = { left: 100, top: 50, width: 400, height: 300 };
const rect = (b: typeof OVERLAY) =>
    ({ ...b, x: b.left, y: b.top, right: b.left + b.width, bottom: b.top + b.height, toJSON: () => b }) as DOMRect;

let root: Root;
let host: HTMLDivElement;
let lock: HTMLDivElement;
const showLock = () => {
    lock = document.createElement('div');
    lock.setAttribute('data-focus-lock', 'true');
    document.body.append(lock);
};
const hideLock = () => lock.remove();

const key = (k: string, init: KeyboardEventInit = {}) => act(async () => {
    document.body.dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true, ...init }));
});

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.stubGlobal('ResizeObserver', FakeResizeObserver);
    Element.prototype.scrollIntoView = () => {};
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
    lock?.remove();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    document.body.replaceChildren();
});

it('the crop overlay ignores Enter and Escape while a lock screen is shown', async () => {
    const img = document.createElement('img');
    Object.defineProperty(img, 'naturalWidth', { value: 800 });
    Object.defineProperty(img, 'naturalHeight', { value: 600 });
    img.getBoundingClientRect = () => rect(IMAGE);
    vi.spyOn(HTMLDivElement.prototype, 'getBoundingClientRect').mockImplementation(() => rect(OVERLAY));
    const imageRef = createRef<HTMLImageElement>() as { current: HTMLImageElement | null };
    imageRef.current = img;
    let applied = 0;
    let cancelled = 0;
    const props = {
        imageRef, aspectRatio: null,
        onCropChange: () => {},
        onApply: () => { applied += 1; },
        onCancel: () => { cancelled += 1; },
    };
    await act(async () => root.render(createElement(CropOverlay, props)));
    // A second render places the frame once the overlay element exists.
    await act(async () => root.render(createElement(CropOverlay, props)));

    showLock();
    await key('Enter');
    await key('Escape');
    expect(applied).toBe(0);
    expect(cancelled).toBe(0);

    hideLock();
    await key('Enter');
    await key('Escape');
    expect(applied).toBe(1);
    expect(cancelled).toBe(1);
});

it('the image editor ignores Ctrl+S while a lock screen is shown', async () => {
    const file: PreviewFileData = { name: 'photo.png', path: '/pictures/photo.png', size: 123, isRemote: false, blobUrl: 'blob:photo' };
    await act(async () => root.render(createElement(ImageViewer, { file, onImageSaved: vi.fn() })));
    const image = host.querySelector('img')!;
    Object.defineProperties(image, { naturalWidth: { value: 800 }, naturalHeight: { value: 600 } });
    await act(async () => image.dispatchEvent(new Event('load')));
    await act(async () => {
        host.querySelector('button[title="preview.image.edit.editImage"]')!
            .dispatchEvent(new MouseEvent('click', { bubbles: true }));
    });

    showLock();
    await key('s', { ctrlKey: true });
    expect(host.querySelector('[role="dialog"]')).toBeNull();

    hideLock();
    await key('s', { ctrlKey: true });
    expect(host.querySelector('[role="dialog"]')).not.toBeNull();
});

it('the prompt template selector ignores Enter and Escape while a lock screen is shown', async () => {
    const onSelect = vi.fn();
    const onDismiss = vi.fn();
    const template: PromptTemplate = { id: '1', name: 'Code review', icon: 'code', command: '/code', description: 'd', prompt: 'p', category: 'code' };
    await act(async () => root.render(createElement(PromptTemplateSelector, {
        input: '/', templates: [template], onSelect, onDismiss, visible: true,
    })));

    showLock();
    await key('Enter');
    await key('Escape');
    expect(onSelect).not.toHaveBeenCalled();
    expect(onDismiss).not.toHaveBeenCalled();

    hideLock();
    await key('Enter');
    await key('Escape');
    expect(onSelect).toHaveBeenCalledTimes(1);
    expect(onSelect).toHaveBeenCalledWith(template);
    expect(onDismiss).toHaveBeenCalledTimes(1);
});
