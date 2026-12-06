// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { prepareQuitApp, cancelPreparedQuit, quitApp, isQuitShortcut, hasActiveTransfers } from './quitApp';

const backend = vi.hoisted(() => ({ invoke: vi.fn(async () => undefined) }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: backend.invoke }));

describe('quitApp', () => {
  it('quits through the prepare_quit_app / cancel_prepared_quit / quit_app backend commands', async () => {
    backend.invoke.mockClear();
    await prepareQuitApp();
    await cancelPreparedQuit();
    await quitApp();
    expect(backend.invoke.mock.calls).toEqual([
      ['prepare_quit_app'],
      ['cancel_prepared_quit'],
      ['quit_app'],
    ]);
  });
});

describe('isQuitShortcut', () => {
  const ev = (over: Record<string, unknown>) => over as unknown as KeyboardEvent;
  const base = { key: 'q', ctrlKey: true, metaKey: false, altKey: false, target: null };

  it('accepts Ctrl+Q on Linux and Windows, where the native menu accelerator is not delivered', () => {
    expect(isQuitShortcut(ev(base), 'Linux x86_64')).toBe(true);
    expect(isQuitShortcut(ev(base), 'Win32')).toBe(true);
  });

  it('accepts Cmd+Q on Linux as the same shortcut', () => {
    expect(isQuitShortcut(ev({ ...base, ctrlKey: false, metaKey: true }), 'Linux aarch64')).toBe(true);
  });

  it('is case-insensitive on the key', () => {
    expect(isQuitShortcut(ev({ ...base, key: 'Q' }), 'Linux x86_64')).toBe(true);
  });

  it('rejects a plain q without ctrl/meta', () => {
    expect(isQuitShortcut(ev({ ...base, ctrlKey: false }), 'Linux x86_64')).toBe(false);
  });

  it('rejects other keys with ctrl', () => {
    expect(isQuitShortcut(ev({ ...base, key: 'w' }), 'Linux x86_64')).toBe(false);
  });

  it('rejects when alt is held', () => {
    expect(isQuitShortcut(ev({ ...base, altKey: true }), 'Linux x86_64')).toBe(false);
  });

  it('keeps the keystroke inside text inputs, textareas and contentEditable', () => {
    const input = { tagName: 'INPUT', isContentEditable: false } as unknown as HTMLElement;
    const textarea = { tagName: 'TEXTAREA', isContentEditable: false } as unknown as HTMLElement;
    const editable = { tagName: 'DIV', isContentEditable: true } as unknown as HTMLElement;
    expect(isQuitShortcut(ev({ ...base, target: input }), 'Linux x86_64')).toBe(false);
    expect(isQuitShortcut(ev({ ...base, target: textarea }), 'Linux x86_64')).toBe(false);
    expect(isQuitShortcut(ev({ ...base, target: editable }), 'Linux x86_64')).toBe(false);
  });

  it('does not bind on macOS, whose app-global menu delivers Cmd+Q natively', () => {
    expect(isQuitShortcut(ev({ ...base, ctrlKey: false, metaKey: true }), 'MacIntel')).toBe(false);
    expect(isQuitShortcut(ev(base), 'MacIntel')).toBe(false);
  });
});

describe('hasActiveTransfers', () => {
  it('is false when nothing is in flight', () => {
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: null, inFlight: 0, queueActive: false, cloudSyncing: false, syncRunning: false, localDragCount: 0 })).toBe(false);
  });

  it('is true when any indicator reports activity', () => {
    expect(hasActiveTransfers({ activeTransfer: { id: 'x' }, batchPending: null, inFlight: 0, queueActive: false, cloudSyncing: false, syncRunning: false })).toBe(true);
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: Promise.resolve(), inFlight: 0, queueActive: false, cloudSyncing: false, syncRunning: false })).toBe(true);
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: null, inFlight: 2, queueActive: false, cloudSyncing: false, syncRunning: false })).toBe(true);
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: null, inFlight: 0, queueActive: true, cloudSyncing: false, syncRunning: false })).toBe(true);
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: null, inFlight: 0, queueActive: false, cloudSyncing: true, syncRunning: false })).toBe(true);
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: null, inFlight: 0, queueActive: false, cloudSyncing: false, syncRunning: true })).toBe(true);
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: null, inFlight: 0, queueActive: false, cloudSyncing: false, syncRunning: false, localDragCount: 1 })).toBe(true);
    expect(hasActiveTransfers({ activeTransfer: null, batchPending: null, inFlight: 0, queueActive: false, cloudSyncing: false, syncRunning: false, localDragCount: 2 })).toBe(true);
  });
});
