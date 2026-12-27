// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it, vi } from 'vitest';
import { countUnlock, noteUnlock } from '../utils/unlockCount';
import { waitedOn } from '../utils/waitedOn.testkit';
import { parseSync } from 'rolldown/experimental';
import { transformWithOxc } from 'vite';
import { splitForFileBatch } from '../utils/fileBatchRouting';
import { usesProviderApi } from '../types';
import { isCancelledTransferError } from '../utils/transferQueueJournal';
import { redactCredentialParams, sanitizeTransferErrorText } from '../utils/transferErrorClassifier';
import app from '../App.tsx?raw';
import appTransfersSrc from './TransferQueue.tsx?raw';
import { DEFAULT_CONFIG, useCircuitBreaker } from '../hooks/useCircuitBreaker';
import { INBOX, LOCAL, REMOTE, SUB, fixture, folder, local, remote, type Options } from './appTransfers.testkit';
import { dispatchGuardForGesture } from './transferQueueActions';

// The circuit breaker keeps its state in refs: outside React, one call of the
// hook is one breaker.
vi.mock('react', async importOriginal => ({
  ...(await importOriginal<typeof import('react')>()),
  useRef: <T,>(value: T) => ({ current: value }),
  useCallback: <T,>(fn: T) => fn,
}));

/**
 * A file that fails is seen by the queue row, the per-file retry and the
 * circuit breaker.
 *
 * uploadFile and downloadFile show an error and answer false, and false is
 * also a skip: the loops that run a selection one file at a time took that
 * answer for a success. The retry, the pause and the reconnect never ran, and
 * the row of a failed file was marked completed unless the backend's error
 * event settled it first. The loops and the queue's Retry now have the error.
 *
 * This runs App's own closures with the IPC mocked and the app's circuit
 * breaker (download retries, three errors in a row pause the batch), and
 * a queue that keeps a settled row as the app does.
 */

const breaker = () => useCircuitBreaker({ ...DEFAULT_CONFIG, baseRetryDelay: 0, maxRetryDelay: 0 });
const UPLOAD = 'provider_upload_file';
const DOWNLOAD = 'provider_download_file';

/** One local file dropped on the remote panel: a lone file runs the loop. */
async function upload(options: Options) {
  const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), ...options });
  await f.drop([local('up.txt')], false, REMOTE, 'local');
  return f;
}
const attempts = (f: ReturnType<typeof fixture>, command: string) =>
  f.invoke.mock.calls.filter(([name]) => name === command).length;

// Exercise the file-picker branch of the actual App closure too. The shared
// fixture reaches selection/drop; this branch starts with no panel selection.
const pickerStart = app.indexOf('  const uploadMultipleFiles = withBatchLatch(');
const pickerEnd = app.indexOf('  // === Bulk Operations ===', pickerStart);
const { code: pickerCode } = await transformWithOxc(
  app.slice(pickerStart, pickerEnd) + '\nreturn uploadMultipleFiles;', 'upload-picker.ts',
);
async function uploadPicked(f: ReturnType<typeof fixture>, circuit: ReturnType<typeof breaker>, picked = [`${LOCAL}/up.txt`], onPick = () => {}, runFileBatch?: unknown) {
  const context = {
    withBatchLatch: <T,>(fn: T) => fn, batchGenerationRef: { current: 0 }, transfersInFlightRef: { current: 0 }, isConnected: true, focusedLocalPanelId: 'local', currentRemotePath: REMOTE,
    getActiveLocalState: () => f.panels.local, resetOverwriteSettings: vi.fn(),
    pickFile: vi.fn(async () => { onPick(); return picked; }), t: (key: string) => key,
    splitForFileBatch, usesProviderApi, liveConnectionParams: f.liveConnectionParams, loadRemoteFiles: f.loadRemoteFiles,
    batchCancelledRef: f.batchCancelledRef, stopCountRef: f.stopCountRef, cancelLevelRef: { current: 0 }, circuitBreaker: circuit,
    invoke: f.invoke, settings: { autoStartTransfers: true }, sessions: [{ id: 'A' }], activeSessionId: 'A',
    transferQueue: f.transferQueue, recordQueueDescriptor: vi.fn(), retryCallbacksRef: f.retryCallbacksRef,
    dispatchGuardForGesture, withTransferGeneration: <T,>(fn: T) => fn, registerTransferCallback: (id: string, cb: () => Promise<void>) => { f.retryCallbacksRef.current.set(id, cb); },
    // App's own target checks and file batch, over the fixture's live
    // connection, which a test can switch while the picker is open.
    ...f.targetChecks,
    captureGuiTarget: async (check: () => void) => { check(); const epoch = await f.invoke('provider_gui_target_epoch'); check(); return epoch; },
    QueuedTargetChangedError: Error,
    uploadFile: f.uploadFile, notify: f.notify, checkOverwrite: f.checkOverwrite, ...(runFileBatch ? { runFileBatch } : {}),
    humanLog: f.humanLog, isCancelledTransferError, redactCredentialParams,
    joinRemotePath: (dir: string, name: string) => `${dir}/${name}`,
  };
  const run = new Function(...Object.keys(context), pickerCode)(...Object.values(context));
  await run();
}

/** The `resume` the backend was asked for, one value per upload sent. */
const resumes = (f: ReturnType<typeof fixture>) =>
  f.invoke.mock.calls.filter(([name]) => name === UPLOAD).map(([, args]) => args!.resume);

// The loops ask about the conflict themselves and tell uploadFile not to: the
// answer has to travel with the call, or "Resume" sends the whole file again.
describe('a lone upload resumes only on the answer Resume', () => {
  const answers = [
    ['resume', { action: 'resume', destinationExists: true }, true],
    ['overwrite', { action: 'overwrite', destinationExists: true }, null],
    ['rename', { action: 'rename', newName: 'up (1).txt', destinationExists: true }, null],
  ] as const;
  const partial = { [LOCAL]: [local('up.txt', LOCAL, 100)], [REMOTE]: [remote('up.txt')] };

  it.each(answers)('a selected file answered %s', async (_name, answer, resume) => {
    const f = fixture({ folders: partial, breaker: breaker() });
    f.checkOverwrite.mockResolvedValueOnce(answer);
    await f.drop([local('up.txt', LOCAL, 100)], false, REMOTE, 'local');
    expect(resumes(f)).toEqual([resume]);
  });

  it.each(answers)('a picked file answered %s', async (_name, answer, resume) => {
    const f = fixture({ folders: partial, breaker: breaker() });
    f.checkOverwrite.mockResolvedValueOnce(answer);
    await uploadPicked(f, breaker());
    expect(resumes(f)).toEqual([resume]);
  });

  it('a file sent without a question goes whole', async () => {
    const f = fixture({ folders: { [LOCAL]: [local('up.txt', LOCAL, 100)] }, breaker: breaker(), policy: 'resume' });
    await f.drop([local('up.txt', LOCAL, 100)], false, REMOTE, 'local');
    await uploadPicked(f, breaker());
    expect(resumes(f)).toEqual([null, null]);
  });

  // The dialog offers Resume, and the "resume" setting picks it, only for a
  // source larger than the destination: a picked file needs its real size.
  it.each([['one', 1], ['several', 2]] as const)('%s picked: the check gets the size and date on disk', async (_name, count) => {
    const f = fixture({ folders: partial, breaker: breaker(), policy: 'resume' });
    const inner = f.invoke.getMockImplementation()!;
    f.invoke.mockImplementation(async (command, args) => command === 'get_file_properties'
      ? { size: 100, modified: '2026-02-01T00:00:00Z' } as never : inner(command, args));
    const batch = vi.fn(async () => ({ aborted: false, staged: false }));
    await uploadPicked(f, breaker(), [`${LOCAL}/up.txt`, `${LOCAL}/b.txt`].slice(0, count), () => {}, batch);
    if (count === 1) {
      expect(f.checkOverwrite.mock.calls[0].slice(0, 3)).toEqual(['up.txt', 100, new Date('2026-02-01T00:00:00Z')]);
      expect(resumes(f)).toEqual([true]);
    } else {
      expect((batch.mock.calls[0] as unknown[])[1]).toEqual(['up.txt', 'b.txt'].map(name =>
        expect.objectContaining({ name, size: 100, modified: '2026-02-01T00:00:00Z' })));
    }
  });
});

describe('a failed file is seen by its queue row, the retry and the circuit breaker', () => {
  it('an upload in a session without a protocol retries a transient failure', async () => {
    const f = await upload({
      protocol: '',
      fail: (_command, call) => call === 1 ? 'Operation timed out' : undefined,
    });
    expect(attempts(f, 'upload_file')).toBe(2);
    expect(f.transferQueue.completeTransfer).toHaveBeenCalledTimes(1);
    expect(f.row('q0')).toMatchObject({ status: 'completed' });
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  it.each(['Operation timed out', 'Upload HTTP 503 Service Unavailable'])(
    'a provider upload answered with %s is not automatically replayed',
    async error => {
      const circuit = breaker();
      // The first write may already have committed. A second invocation would
      // succeed, but can create another revision of that very same file.
      const f = await upload({ breaker: circuit, fail: (_command, call) => call === 1 ? error : undefined });
      expect(attempts(f, UPLOAD)).toBe(1);
      expect(f.row('q0')).toMatchObject({ status: 'error', error });
      expect(f.transferQueue.completeTransfer).not.toHaveBeenCalled();
      // The loop's per-file catch toasts without logging: uploadFile already
      // wrote the single failure line (a notify.error here would add a second).
      expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
      expect(f.notify.error).not.toHaveBeenCalled();
      expect(f.errorLogEntries()).toHaveLength(1);
      expect(circuit.stateRef.current).toBe('closed'); // One failure, not three retries.

      // The owner can inspect the remote state and explicitly Retry the row.
      const [retry] = [...f.retryCallbacksRef.current.values()];
      f.transferQueue.retryItem('q0');
      await retry();
      expect(attempts(f, UPLOAD)).toBe(2);
      expect(f.row('q0')).toMatchObject({ status: 'completed' });
    },
  );

  it('three provider upload failures still reach the circuit breaker', async () => {
    const circuit = breaker();
    // One file per drop uses the single-file path, with a fresh run each time.
    // Preserve the breaker across runs to count independent failures here.
    circuit.reset = () => {};
    const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: circuit, fail: () => 'Operation timed out' });
    for (let i = 0; i < 3; i++) await f.drop([local('up.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(3);
    expect(circuit.stateRef.current).toBe('open');
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(3);
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.errorLogEntries()).toHaveLength(3);
  });

  it.each(['Operation timed out', 'Upload HTTP 503 Service Unavailable'])(
    'a picked provider upload answered with %s waits for explicit Retry',
    async error => {
      const circuit = breaker();
      const f = fixture({ breaker: circuit, fail: (_command, call) => call === 1 ? error : undefined });
      await uploadPicked(f, circuit);
      expect(attempts(f, UPLOAD)).toBe(1);
      expect(f.row('q0')).toMatchObject({ status: 'error', error });
      expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
      expect(f.notify.error).not.toHaveBeenCalled();
      expect(f.errorLogEntries()).toHaveLength(1);
      const [retry] = [...f.retryCallbacksRef.current.values()];
      f.transferQueue.retryItem('q0');
      await retry();
      expect(attempts(f, UPLOAD)).toBe(2);
      expect(f.row('q0')).toMatchObject({ status: 'completed' });
    },
  );

  it('a download that keeps timing out still retries twice', async () => {
    const circuit = breaker();
    const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] }, breaker: circuit, fail: () => 'Operation timed out' });
    await f.drop([remote('a.txt')], true, SUB);
    expect(attempts(f, DOWNLOAD)).toBe(3);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'Operation timed out' });
    expect(circuit.stateRef.current).toBe('open');
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(f.notify.error).not.toHaveBeenCalled();
    // One error line per attempt (3 attempts), never a second line per failure.
    expect(f.errorLogEntries()).toHaveLength(3);
  });

  it('an error that a retry cannot fix fails the row at once', async () => {
    const f = await upload({ fail: () => 'No such file or directory' });
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'No such file or directory' });
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.errorLogEntries()).toHaveLength(1);
  });

  // The backend's error event for the first attempt settles the row, before
  // the retry starts or while it runs: a file the retry lands is completed.
  it.each([['before the retry', 1], ['during the retry', 2]] as const)(
    'an error event of the first attempt %s does not leave a landed file failed',
    async (_when, eventCall) => {
      let f: ReturnType<typeof fixture>;
      let duringRetry: string | undefined;
      const fail = (_command: string, call: number) => {
        if (call === 2) duringRetry = f.row('q0')?.status;
        if (call === eventCall) f.transferQueue.failTransfer('q0', 'Operation timed out');
        return call === 1 ? 'Operation timed out' : undefined;
      };
      f = fixture({ folders: { [REMOTE]: [remote('a.txt')] }, breaker: breaker(), fail });
      await f.drop([remote('a.txt')], true, SUB);
      expect(attempts(f, DOWNLOAD)).toBe(2);
      // The row reads as transferring while the retry runs, not as failed.
      expect(duringRetry).toBe('transferring');
      expect(f.row('q0')).toMatchObject({ status: 'completed' });
    },
  );

  it('a cancelled batch is not retried, and its file reads as cancelled', async () => {
    let f: ReturnType<typeof fixture>;
    const fail = () => {
      f.batchCancelledRef.current = true;
      return 'Transfer cancelled';
    };
    f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail });
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  // Two plain files go out as one batch; a file and a folder keep the loop.
  it('a cancel during a file also stops the folder after it in the same drop', async () => {
    let f: ReturnType<typeof fixture>;
    const fail = () => {
      f.batchCancelledRef.current = true;
      return 'Transfer cancelled';
    };
    const items = [local('up.txt'), folder(local('Sub'))];
    f = fixture({ folders: { [LOCAL]: items }, breaker: breaker(), fail });
    await f.drop(items, false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(attempts(f, 'provider_upload_folder')).toBe(0);
    expect(f.row('q1')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
  });

  it('a Stop during the wait before a download retry cancels the file', async () => {
    let f: ReturnType<typeof fixture>;
    const circuit = breaker();
    const delay = circuit.getRetryDelay;
    circuit.getRetryDelay = (attempt: number) => {
      f.batchCancelledRef.current = true;
      return delay(attempt);
    };
    f = fixture({ folders: { [REMOTE]: [remote('a.txt')] }, breaker: circuit,
      fail: (_command, call) => call === 1 ? 'Operation timed out' : undefined });
    await f.drop([remote('a.txt')], true, SUB);
    expect(attempts(f, DOWNLOAD)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
    expect(f.transferQueue.completeTransfer).not.toHaveBeenCalled();
  });

  it('a download that fails fails its row', async () => {
    const f = fixture({ folders: { [REMOTE]: [remote('a.txt')] }, breaker: breaker(), fail: () => 'No such file or directory' });
    await f.drop([remote('a.txt')], true, SUB);
    expect(attempts(f, DOWNLOAD)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'No such file or directory' });
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.errorLogEntries()).toHaveLength(1);
  });

  it('a failed single-file upload with toast notifications off shows no toast and logs exactly one error line', async () => {
    const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail: () => 'No such file or directory', toastNotifications: false });
    const ok = await f.uploadFile(`${LOCAL}/up.txt`, 'up.txt', false, 10, true);
    expect(ok).toBe(false);
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.toastError).not.toHaveBeenCalled();
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    const errorUpdates = f.humanLog.updateEntry.mock.calls.filter(([, u]) => (u as { status?: string })?.status === 'error');
    expect(errorUpdates).toHaveLength(1);
    expect(f.humanLog.logRaw).not.toHaveBeenCalled();
    // The shared log (notify.error is wired to it in the fixture, as in App)
    // holds exactly one error entry: a regression to notify.error doubles it.
    expect(f.errorLogEntries()).toHaveLength(1);
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  it('a Retry that fails before the transfer starts still logs exactly one error line (not zero)', async () => {
    const f = fixture({
      folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(),
      fail: (command, call) => (command === UPLOAD && call === 1 ? 'No such file or directory' : undefined),
    });
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'No such file or directory' });
    expect(f.errorLogEntries()).toHaveLength(1);
    // The retry's native-cancel rearm now fails before uploadFile is entered.
    const original = f.invoke.getMockImplementation()!;
    f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
      if (command === 'reset_cancel_flag') throw 'CONNECTION_CHANGED: reset refused';
      return original(command, args);
    });
    const [retry] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.retryItem('q0');
    await retry();
    expect(attempts(f, UPLOAD)).toBe(1); // uploadFile never ran again
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'CONNECTION_CHANGED: reset refused' });
    // The pre-transfer failure wrote its own single line: 2 total, never 0.
    expect(f.errorLogEntries()).toHaveLength(2);
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(2);
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  it('Retry from the queue fails the row again when the file fails again', async () => {
    const f = await upload({ fail: () => 'No such file or directory' });
    const [retry] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.retryItem('q0');
    await retry();
    expect(attempts(f, UPLOAD)).toBe(2);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'No such file or directory' });
    // Both the initial loop failure and the row-callback retry toast without
    // logging: each failure wrote its own single log line already.
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(2);
    expect(f.errorLogEntries()).toHaveLength(2);
  });

  it('Retry from the queue completes the row when the file lands', async () => {
    const f = await upload({ fail: (_command, call) => (call === 1 ? 'No such file or directory' : undefined) });
    const [retry] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.retryItem('q0');
    await retry();
    expect(attempts(f, UPLOAD)).toBe(2);
    expect(f.row('q0')).toMatchObject({ status: 'completed' });
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  it.each(['upload', 'download'] as const)('a Stop during a Retry cancels its file and shows no failure (%s)', async direction => {
    let f: ReturnType<typeof fixture>;
    const fail = (_command: string, call: number) => {
      if (call === 1) return 'No such file or directory';
      f.batchCancelledRef.current = true;
      return 'Transfer cancelled by user';
    };
    if (direction === 'upload') {
      f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail });
      await f.drop([local('up.txt')], false, REMOTE, 'local');
    } else {
      f = fixture({ folders: { [REMOTE]: [remote('a.txt')] }, breaker: breaker(), fail });
      await f.drop([remote('a.txt')], true, SUB);
    }
    const [retry] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.retryItem('q0');
    await retry();
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
    // The first attempt's error only, toast without a second log line.
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  // The flag of a stopped batch stays set until the next batch starts.
  it('a Retry after a stopped batch still shows its own error', async () => {
    let f: ReturnType<typeof fixture>;
    const fail = (_command: string, call: number) => {
      if (call === 1) f.batchCancelledRef.current = true;
      return call === 1 ? 'Transfer cancelled' : 'No such file or directory';
    };
    f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail });
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
    const [retry] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.retryItem('q0');
    await retry();
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'No such file or directory' });
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
  });

  it('Retry All Failed after a stopped batch retries the failed rows', async () => {
    const f = await upload({ fail: (_command, call) => (call === 1 ? 'No such file or directory' : undefined) });
    f.batchCancelledRef.current = true;
    await f.retryAllFailedItems();
    expect(attempts(f, UPLOAD)).toBe(2);
    expect(f.row('q0')).toMatchObject({ status: 'completed' });
  });

  // A Stop counts as well as setting the flag (cancelTransfer). A row's Retry
  // after it is a new gesture of the user's, which the earlier Stop of its
  // batch must not cancel.
  it.each(['upload', 'download'] as const)('a Retry after a real Stop of its batch sends the file again (%s)', async direction => {
    const fail = (_command: string, call: number) => (call === 1 ? 'No such file or directory' : undefined);
    let f: ReturnType<typeof fixture>;
    if (direction === 'upload') {
      f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail });
      await f.drop([local('up.txt')], false, REMOTE, 'local');
    } else {
      f = fixture({ folders: { [REMOTE]: [remote('a.txt')] }, breaker: breaker(), fail });
      await f.drop([remote('a.txt')], true, SUB);
    }
    const command = direction === 'upload' ? UPLOAD : DOWNLOAD;
    expect(attempts(f, command)).toBe(1);
    // A hard Stop: the backend's cancel is raised too (Hiron's CLI pass on
    // #1561): the Retry clears it before its dispatch, as a batch does.
    f.hardStop();
    const [retry] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.retryItem('q0');
    await retry();
    expect(attempts(f, command)).toBe(2);
    expect(f.row('q0')).toMatchObject({ status: 'completed' });
    expect(f.nativeCancel.current).toBe(false);
  });

  // CodeRabbit 4580538010: a file routed through runFileBatch's singleDispatcher
  // (e.g. a resumed upload alongside a batch file) rearms native cancellation
  // on Retry or Start after a hard Stop, and cancels if a Stop lands during its
  // epoch read without clearing the native flag raised by that Stop.
  it('a batch-dispatched single-file Retry after a hard Stop rearms native cancellation and sends the file', async () => {
    const f = fixture({
      folders: { [LOCAL]: [local('up.txt'), local('b.txt')], [REMOTE]: [remote('up.txt')] },
      policy: 'overwrite',
      breaker: breaker(),
      fail: (command, call) => (command === UPLOAD && call === 1 ? 'No such file or directory' : undefined),
    });
    f.checkOverwrite.mockResolvedValueOnce({ action: 'resume', destinationExists: true });
    await f.drop([local('up.txt'), local('b.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'completed' });
    expect(f.row('q1')).toMatchObject({ status: 'error', error: 'No such file or directory' });

    f.hardStop();
    const retry = f.retryCallbacksRef.current.get('q1')!;
    f.transferQueue.retryItem('q1');
    await retry();
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(attempts(f, UPLOAD)).toBe(2);
    expect(f.row('q1')).toMatchObject({ status: 'completed' });
    expect(f.nativeCancel.current).toBe(false);
  });

  // CodeRabbit CLI on #1561 (App.tsx rearmNativeCancelForRow): a hard Stop
  // whose cancel the backend runs before the row's reset loses it to that
  // reset, for every transfer the Stop meant. The row raises it again.
  it('a hard Stop that lands while a Retry resets native cancellation keeps it raised', async () => {
    const f = fixture({
      folders: { [LOCAL]: [local('up.txt'), local('b.txt')], [REMOTE]: [remote('up.txt')] },
      policy: 'overwrite',
      breaker: breaker(),
      fail: (command, call) => (command === UPLOAD && call === 1 ? 'No such file or directory' : undefined),
    });
    f.checkOverwrite.mockResolvedValueOnce({ action: 'resume', destinationExists: true });
    await f.drop([local('up.txt'), local('b.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);

    const original = f.invoke.getMockImplementation()!;
    f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
      // The Stop's cancel reaches the backend first, then the row's reset.
      if (command === 'reset_cancel_flag') f.hardStop();
      return original(command, args);
    });
    const retry = f.retryCallbacksRef.current.get('q1')!;
    f.transferQueue.retryItem('q1');
    await retry();
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.nativeCancel.current).toBe(true);
    const resetAt = f.invoke.mock.calls.findIndex(([command]) => command === 'reset_cancel_flag');
    expect(f.invoke.mock.calls.slice(resetAt + 1).map(([command]) => command)).toContain('cancel_transfer');
  });

  it('a Stop during a batch-dispatched single-file Retry epoch read cancels without clearing native cancellation', async () => {
    const f = fixture({
      folders: { [LOCAL]: [local('up.txt'), local('b.txt')], [REMOTE]: [remote('up.txt')] },
      policy: 'overwrite',
      breaker: breaker(),
      fail: (command, call) => (command === UPLOAD && call === 1 ? 'No such file or directory' : undefined),
    });
    f.checkOverwrite.mockResolvedValueOnce({ action: 'resume', destinationExists: true });
    await f.drop([local('up.txt'), local('b.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);

    const original = f.invoke.getMockImplementation()!;
    f.invoke.mockImplementation(async (command: string, args?: Record<string, any>) => {
      if (command === 'provider_gui_target_epoch') f.hardStop();
      return original(command, args);
    });
    const retry = f.retryCallbacksRef.current.get('q1')!;
    f.transferQueue.retryItem('q1');
    await retry();
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.nativeCancel.current).toBe(true);
    expect(f.row('q1')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
  });

  // CodeRabbit 4579437718: a staged single file started after an intervening
  // Stop is a new gesture, sent; a Stop during that Start still cancels it.
  const stagedSingle = async (direction: 'upload' | 'download', extra: Partial<Parameters<typeof fixture>[0]> = {}) => {
    let f: ReturnType<typeof fixture>;
    if (direction === 'upload') {
      f = fixture({ folders: { [LOCAL]: [local('up.txt')], [REMOTE]: extra.policy ? [remote('up.txt')] : [] }, autoStart: false, ...extra });
      await f.drop([local('up.txt')], false, REMOTE, 'local');
    } else {
      f = fixture({ folders: { [REMOTE]: [remote('a.txt')], [SUB]: extra.policy ? [local('a.txt')] : [] }, autoStart: false, ...extra });
      await f.drop([remote('a.txt')], true, SUB);
    }
    return f;
  };
  it.each(['upload', 'download'] as const)('a staged single file started after a Stop is sent (%s)', async direction => {
    const f = await stagedSingle(direction);
    const command = direction === 'upload' ? UPLOAD : DOWNLOAD;
    expect(attempts(f, command)).toBe(0);
    expect(f.row('q0')).toMatchObject({ status: 'staged' });
    f.hardStop();
    const [start] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.startStaged('q0');
    await start();
    expect(attempts(f, command)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'completed' });
  });

  it.each(['upload', 'download'] as const)('a Stop during a staged single file\'s Start sends nothing (%s)', async direction => {
    const f = await stagedSingle(direction, { policy: 'overwrite' });
    const command = direction === 'upload' ? UPLOAD : DOWNLOAD;
    f.hardStop();
    f.checkOverwrite.mockImplementation(async () => {
      f.stopCountRef.current += 1;
      f.batchCancelledRef.current = true;
      return { action: 'overwrite', destinationExists: true };
    });
    const [start] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.startStaged('q0');
    await start();
    expect(f.checkOverwrite).toHaveBeenCalled();
    expect(attempts(f, command)).toBe(0);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
  });

  // A Stop that lands during the Retry's own await (here its overwrite
  // question), before the native dispatch, still cancels that Retry.
  it('a Stop during a Retry, before its dispatch, sends nothing', async () => {
    const f = fixture({
      folders: { [LOCAL]: [local('up.txt')], [REMOTE]: [remote('up.txt')] }, breaker: breaker(), policy: 'overwrite',
      fail: (_command, call) => (call === 1 ? 'No such file or directory' : undefined),
    });
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);
    f.checkOverwrite.mockImplementation(async () => {
      f.stopCountRef.current += 1;
      f.batchCancelledRef.current = true;
      return { action: 'overwrite', destinationExists: true };
    });
    const [retry] = [...f.retryCallbacksRef.current.values()];
    f.transferQueue.retryItem('q0');
    await retry();
    expect(f.checkOverwrite).toHaveBeenCalled();
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
  });

  it('a Stop during Retry All Failed retries no further row', async () => {
    let f: ReturnType<typeof fixture>;
    const fail = (_command: string, call: number) => {
      // The Stop lands during the first retry, which still fails.
      if (call === 3) f.stopCountRef.current += 1;
      return 'No such file or directory';
    };
    f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail });
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(2);
    await f.retryAllFailedItems();
    expect(attempts(f, UPLOAD)).toBe(3);
    expect(f.row('q1')).toMatchObject({ status: 'pending' });
  });

  it.each([true, false])('a Retry pressed while the batch still sends other files (unlocked meanwhile: %s)', async unlocked => {
    const f = fixture({ folders: { [LOCAL]: [local('a.txt'), local('b.txt')] }, breaker: breaker() });
    const answer = f.invoke.getMockImplementation()!;
    const batches: string[][] = [];
    f.invoke.mockImplementation(async (command, args) => {
      if (command !== 'provider_upload_files_batch') return answer(command, args);
      batches.push(args!.params.entries.map((entry: { local_path: string }) => entry.local_path));
      if (batches.length > 1) return answer(command, args);
      // a.txt failed and the batch is still on b.txt: the click waits.
      f.transferQueue.failTransfer('q0', 'No such file or directory');
      f.transferQueue.retryItem('q0');
      void [...f.retryCallbacksRef.current.values()][0]();
      await Promise.resolve();
      if (unlocked) noteUnlock();
      return { completed: 1, failed: 1, cancelled: false, succeeded: [1] };
    });
    await f.drop([local('a.txt'), local('b.txt')], false, REMOTE, 'local');
    await vi.waitFor(() => expect(f.row('q0')).toMatchObject(unlocked ? { status: 'error', error: 'toast.remoteTargetChanged' } : { status: 'completed' }));
    expect(batches.slice(1)).toEqual(unlocked ? [] : [[`${LOCAL}/a.txt`]]);
  });

  // Bam on #1774: the read of the target can wait in the backend, and an unlock
  // meanwhile answers it with the renewed one.
  it.each([
    ['upload', false], ['download', false], ['upload', true], ['download', true],
  ] as const)('a Retry unlocked while its target was read sends nothing (%s, several files: %s)', async (direction, several) => {
    const names = several ? ['a.txt', 'b.txt'] : ['a.txt'];
    const f = direction === 'upload'
      ? fixture({ folders: { [LOCAL]: names.map(name => local(name)) }, breaker: breaker() })
      : fixture({ folders: { [REMOTE]: names.map(name => remote(name)) }, breaker: breaker() });
    if (direction === 'upload') await f.drop(names.map(name => local(name)), false, REMOTE, 'local');
    else await f.drop(names.map(name => remote(name)), true, SUB);
    f.transferQueue.cancelTransfer('q0', 'stopped');
    const row = f.row('q0')!;
    Object.assign(row, { status: 'error', error: 'No such file or directory' });
    const answer = f.invoke.getMockImplementation()!;
    f.invoke.mockImplementation(async (command, args) => {
      if (command === 'provider_gui_target_epoch') noteUnlock();
      return answer(command, args);
    });
    const sent = () => f.invoke.mock.calls.filter(([command]) => /^provider_(upload|download)_file(s_batch)?$/.test(command)).length;
    const before = sent();
    f.transferQueue.retryItem('q0');
    await [...f.retryCallbacksRef.current.values()][0]();
    await vi.waitFor(() => expect(f.row('q0')).toMatchObject({ status: 'error', error: expect.stringContaining('toast.remoteTargetChanged') }));
    expect(sent()).toBe(before);
  });

  // The backend renews the target before the page hears that the unlock
  // succeeded; a refused password renews nothing, and the Retry goes on.
  it.each([true, false])('a Retry that reads its target while an unlock is running (succeeds: %s)', async succeeds => {
    const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail: (_command, call) => (call === 1 ? 'No such file or directory' : undefined) });
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    expect(attempts(f, UPLOAD)).toBe(1);
    let finish!: () => void;
    const attempt = countUnlock(() => new Promise<void>((resolve, reject) => { finish = () => (succeeds ? resolve() : reject('refused')); }));
    const unlock = attempt.catch(() => undefined);
    const reached = waitedOn(attempt);
    f.transferQueue.retryItem('q0');
    const retrying = [...f.retryCallbacksRef.current.values()][0]();
    await reached;
    expect(attempts(f, UPLOAD)).toBe(1);
    finish();
    await unlock;
    await retrying;
    expect(attempts(f, UPLOAD)).toBe(succeeds ? 1 : 2);
    expect(f.row('q0')).toMatchObject(succeeds ? { status: 'error', error: expect.stringContaining('toast.remoteTargetChanged') } : { status: 'completed' });
  });

  // #1774 CodeRabbit: one click starts these rows one after the other, and the
  // unlock renewed the target the next one would read.
  it('an unlock during Retry All Failed sends no further row, and says so on it', async () => {
    const fail = (_command: string, call: number) => {
      if (call === 3) noteUnlock();
      return 'No such file or directory';
    };
    const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail });
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    await f.drop([local('up.txt')], false, REMOTE, 'local');
    await f.retryAllFailedItems();
    expect(attempts(f, UPLOAD)).toBe(3);
    expect(f.row('q1')).toMatchObject({ status: 'error', error: 'toast.remoteTargetChanged' });
  });
});

/**
 * A folder answers with counts, not an error: the row of a folder whose files
 * failed was completed. It now fails with the command's line; skipped files
 * are the overwrite setting at work and do not fail it.
 */
describe('a folder whose files failed fails its queue row', () => {
  const failedFolder = () => ({ completed: 3, failed: 2, message: 'Uploaded 3 files, 0 skipped, 2 errors' });

  it.each([['webdav', 'provider_upload_folder'], ['', 'upload_folder']] as const)(
    'an upload (%j): the row fails with the line, shown once, the folder sent once and not counted toward the pause',
    async (protocol, command) => {
      const circuit = breaker();
      const recordFailure = vi.spyOn(circuit, 'recordFailure');
      const sub = folder(local('Sub'));
      const f = fixture({ protocol, folders: { [LOCAL]: [sub] }, breaker: circuit, folderOutcome: failedFolder });
      await f.drop([sub], false, REMOTE, 'local');
      expect(attempts(f, command)).toBe(1);
      expect(f.row('q0')).toMatchObject({ status: 'error', error: 'Uploaded 3 files, 0 skipped, 2 errors' });
      expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
      expect(f.notify.error).not.toHaveBeenCalled();
      expect(f.errorLogEntries()).toHaveLength(1);
      expect(recordFailure).not.toHaveBeenCalled();
      // The activity line is not turned into a success.
      expect(f.humanLog.updateEntry.mock.calls.some(([, entry]) => entry.message === 'activity.upload_success')).toBe(false);
    },
  );

  it.each([['webdav', 'provider_download_folder'], ['', 'download_folder']] as const)('a download (%j): the row fails with the line', async (protocol, command) => {
    const circuit = breaker();
    const recordFailure = vi.spyOn(circuit, 'recordFailure');
    const pics = folder(remote('pics'));
    const f = fixture({
      protocol, folders: { [REMOTE]: [pics] }, breaker: circuit,
      folderOutcome: () => ({ completed: 1, failed: 1, message: 'Downloaded 1 files, 0 skipped, 1 errors' }),
    });
    await f.drop([pics], true, SUB);
    expect(attempts(f, command)).toBe(1);
    expect(recordFailure).not.toHaveBeenCalled();
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'Downloaded 1 files, 0 skipped, 1 errors' });
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.errorLogEntries()).toHaveLength(1);
    expect(f.humanLog.updateEntry.mock.calls.some(([, entry]) => entry.status === 'success')).toBe(false);
  });

  it('a folder whose files were only skipped completes its row', async () => {
    const sub = folder(local('Sub'));
    const f = fixture({ folders: { [LOCAL]: [sub] }, breaker: breaker(), folderOutcome: () => ({ completed: 0, skipped: 4 }) });
    await f.drop([sub], false, REMOTE, 'local');
    expect(f.row('q0')).toMatchObject({ status: 'completed' });
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  it('a folder stopped by the user reads as cancelled, with no failure shown', async () => {
    let f: ReturnType<typeof fixture>;
    const folderOutcome = () => {
      f.batchCancelledRef.current = true;
      return { completed: 2, cancelled: true, message: 'Upload cancelled after 2 files' };
    };
    const sub = folder(local('Sub'));
    f = fixture({ folders: { [LOCAL]: [sub] }, breaker: breaker(), folderOutcome });
    await f.drop([sub], false, REMOTE, 'local');
    expect(f.row('q0')).toMatchObject({ status: 'error', error: 'transfer.cancelledByUser', cancelled: true });
    expect(f.notify.error).not.toHaveBeenCalled();
  });

  it('binds Push First to the confirmed GitHub repository, branch and commit', async () => {
    const file = local('up.txt');
    const githubSync = {
      is_local_repo: true, repo_matches: true, unpushed_count: 2,
      branch: 'release/v1', push_branch: 'release/v1', push_matches_upload_branch: true,
      expected_repo: 'example/project', expected_source_oid: 'a'.repeat(40),
    };
    const options: Options = { protocol: 'github', folders: { [LOCAL]: [file] }, githubSync };
    const f = fixture(options);
    await f.drop([file], false, INBOX, 'local');
    expect(f.invoke).toHaveBeenCalledWith('github_push_local', {
      localPath: LOCAL, expectedRepo: githubSync.expected_repo,
      expectedBranch: githubSync.branch, expectedSourceOid: githubSync.expected_source_oid,
    });
    expect(f.setGitHubSyncWarning).toHaveBeenCalledWith(expect.objectContaining({ unpushedCount: 2, branch: 'release/v1', canPushFirst: true }));
    for (const change of [{ push_branch: 'other' }, { expected_source_oid: null }, { expected_repo: '' }]) {
      const other = fixture({ ...options, githubSync: { ...githubSync, ...change } });
      await other.drop([file], false, INBOX, 'local');
      expect(other.invoke.mock.calls.some(([cmd]) => cmd === 'github_push_local')).toBe(false);
    }

    // Commits the connected branch lacks still raise the warning when Push
    // First is unavailable (another branch would be updated): no push runs.
    const otherBranch = fixture({
      ...options,
      githubSync: { ...githubSync, push_branch: 'feature', push_matches_upload_branch: false, expected_source_oid: null },
    });
    await otherBranch.drop([file], false, INBOX, 'local');
    expect(otherBranch.invoke.mock.calls.some(([cmd]) => cmd === 'github_push_local')).toBe(false);
    expect(otherBranch.setGitHubSyncWarning).toHaveBeenCalledWith(expect.objectContaining({ unpushedCount: 2, branch: 'release/v1', canPushFirst: false }));

    // Nothing unpushed: no warning, no push.
    const upToDate = fixture({ ...options, githubSync: { ...githubSync, unpushed_count: 0 } });
    await upToDate.drop([file], false, INBOX, 'local');
    expect(upToDate.invoke.mock.calls.some(([cmd]) => cmd === 'github_push_local')).toBe(false);
    expect(upToDate.setGitHubSyncWarning).not.toHaveBeenCalledWith(expect.objectContaining({ unpushedCount: expect.any(Number) }));
  });

  // After a GitHub commit the folders go one by one, without a retry.
  it.each([
    ['whose upload is refused', { fail: (command: string) => (command === 'provider_upload_folder' ? 'Not connected' : undefined) }, 'Not connected'],
    ['whose files failed', { folderOutcome: failedFolder }, 'Uploaded 3 files, 0 skipped, 2 errors'],
  ] as const)('a folder after a GitHub commit %s fails its row', async (_what, options, error) => {
    const pics = folder(local('pics'));
    const f = fixture({ protocol: 'github', folders: { [LOCAL]: [local('up.txt'), pics] }, ...options });
    await f.drop([local('up.txt'), pics], false, INBOX, 'local');
    expect(f.commits()).toEqual([[`${INBOX}/up.txt`]]);
    expect(f.row('q1')).toMatchObject({ status: 'error', error });
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.errorLogEntries()).toHaveLength(1);
  });
});

/**
 * Every place that turns a transfer into a queue row hands the error to the
 * row. A source guard, not a behaviour test: the loop of the file dialog, the
 * Retry of a dialog upload and of a download, the Retry of a row restored from
 * the journal and the folders after a batch are not reached by the cases
 * above, so each `try` that awaits uploadFile or downloadFile and then
 * completes a row is read from App and must pass `'throw'`.
 */
describe('every transfer that completes a queue row passes its error on', () => {
  /** The calls in App that complete a row after they return. */
  function rowCalls(source: string) {
    type Node = { type: string; start: number; end: number; [key: string]: unknown };
    const { program, errors } = parseSync('row-calls.tsx', source);
    expect(errors).toEqual([]);
    const found: { call: string; throws: boolean }[] = [];
    const isNode = (value: unknown): value is Node => !!value && typeof value === 'object' && 'type' in value;
    const isFunction = (node: Node) => /Function/.test(node.type) || node.type === 'ArrowFunctionExpression';
    const children = (node: Node) => Object.values(node).flatMap(value =>
      Array.isArray(value) ? value.filter(isNode) : isNode(value) ? [value] : []);
    const hasCompletionAfter = (block: Node, end: number): boolean => {
      const scan = (node: Node): boolean => {
        if (node !== block && (node.type === 'TryStatement' || isFunction(node))) return false;
        if (node.start >= end && node.type === 'CallExpression' && isNode(node.callee)) {
          const c = node.callee;
          if (c.type === 'MemberExpression' && isNode(c.object) && c.object.type === 'Identifier'
            && c.object.name === 'transferQueue' && isNode(c.property) && c.property.name === 'completeTransfer') return true;
        }
        return children(node).some(scan);
      };
      return scan(block);
    };
    const visit = (node: Node, parents: Node[] = []) => {
      if (node.type === 'AwaitExpression' && isNode(node.argument) && node.argument.type === 'CallExpression') {
        const call = node.argument;
        const callee = call.callee as Node;
        const name = callee.type === 'Identifier' ? callee.name
          : callee.type === 'MemberExpression' && isNode(callee.property) ? callee.property.name : null;
        if (name === 'downloadFile' || name === 'uploadFile') {
          let block: Node | undefined;
          for (const parent of [...parents].reverse()) {
            if (isFunction(parent)) break;
            if (parent.type === 'TryStatement') {
              if (isNode(parent.block) && parent.block.start <= node.start && node.end <= parent.block.end) block = parent.block;
              break;
            }
          }
          if (block && hasCompletionAfter(block, node.end)) {
            const argument = (call.arguments as Node[])[name === 'downloadFile' ? 6 : 7];
            found.push({ call: source.slice(node.start, node.end).replace(/\s+/g, ' '),
              throws: !!argument && ['Literal', 'StringLiteral'].includes(argument.type) && argument.value === 'throw' });
          }
        }
      }
      children(node).forEach(child => visit(child, [...parents, node]));
    };
    visit(program as unknown as Node);
    return found;
  }

  it('reads the actual error slot with optional ownership, nested commas and trailing arguments', () => {
    const source = `try { await fns.uploadFile(a, nested(b, c), false, 2, false, undefined, '/dir', 'throw', { profileId: 'A' }, ); transferQueue.completeTransfer(id); } catch (e) {}`;
    expect(rowCalls(source)).toEqual([{ call: source.slice(6, source.indexOf(';')).replace(/\s+/g, ' '), throws: true }]);
    expect(rowCalls(`try { await downloadFile(a, b, c, false, undefined, false, 'throw', owner); transferQueue.completeTransfer(id); } catch (e) {}`)[0].throws).toBe(true);
    for (const call of ["downloadFile(a, b)", "downloadFile(a, b, c, false, 2, false, 'notify', 'throw')", "uploadFile(a, b, false, 2, false, undefined, 'throw', 'notify')"]) {
      expect(rowCalls(`try { await ${call}; transferQueue.completeTransfer(id); } catch (e) {}`)[0].throws).toBe(false);
    }
    expect(rowCalls('if (await uploadFile(a)) ok += 1; try { x(); } catch (e) {}')).toEqual([]);
  });

  it('bounds completion to its own try block across optional catches, finally and nested functions', () => {
    const transfer = "await downloadFile(a,b,c,false,2,false,'throw')";
    for (const tail of ['catch {}', 'finally {}', 'catch (e) {} finally {}']) {
      expect(rowCalls(`try { ${transfer}; transferQueue.completeTransfer(id); } ${tail}`)).toHaveLength(1);
      expect(rowCalls(`try { ${transfer}; } ${tail} try { transferQueue.completeTransfer(other); } catch {}`)).toEqual([]);
    }
    expect(rowCalls(`try { ${transfer}; try { other(); } catch {} transferQueue.completeTransfer(id); } catch {}`)).toHaveLength(1);
    expect(rowCalls(`try { ${transfer}; try { transferQueue.completeTransfer(other); } catch {} } catch {}`)).toEqual([]);
    expect(rowCalls(`try { ${transfer}; const later = () => transferQueue.completeTransfer(other); } catch {}`)).toEqual([]);
    expect(rowCalls(`try { const later = async () => { ${transfer}; }; transferQueue.completeTransfer(other); } catch {}`)).toEqual([]);
    expect(rowCalls(`${transfer}; transferQueue.completeTransfer(id);`)).toEqual([]);
    expect(rowCalls(`try { x(); } catch { ${transfer}; } finally { transferQueue.completeTransfer(other); }`)).toEqual([]);
  });

  it('the three loops, the four Retry callbacks and the folders after a batch', () => {
    const calls = rowCalls(app);
    expect(calls.filter(c => !c.throws)).toEqual([]);
    // Nine calls: the Retry of a restored row has one for each direction.
    expect(calls).toHaveLength(9);
  });

  /** The catch block of each Retry callback, whole. */
  function retryCatches(source: string) {
    return [...source.matchAll(/transferQueue\.completeTransfer\(id\);\s*\} catch \(error\) \{/g)].map(match => {
      const start = match.index + match[0].length;
      let depth = 1;
      let end = start;
      for (; end < source.length && depth > 0; end++) {
        if (source[end] === '{') depth++;
        if (source[end] === '}') depth--;
      }
      return source.slice(start, end - 1);
    });
  }

  // The flag stays set after a stopped batch, so a Retry tells its own Stop
  // by the cancel error. The cases above run the drop's two; the dialog's
  // and the journal's are read here.
  it('each Retry callback takes a Stop during it for a cancel, and shows any other failure', () => {
    expect(retryCatches('transferQueue.completeTransfer(id);\n } catch (error) {\n if (a) { x(); } else { notify.error(a); }\n }\n y();'))
      .toEqual(['\n if (a) { x(); } else { notify.error(a); }\n ']);
    const catches = retryCatches(app);
    expect(catches).toHaveLength(4);
    expect(catches.filter(text => !text.includes('batchCancelledRef.current && isCancelledTransferError(String(error))'))).toEqual([]);
    expect(catches.filter(text => !/transferQueue\.failTransfer\(id, String\(error\)\);[\s\S]*errorToastOnly\(/.test(text))).toEqual([]);
    // No Retry catch may log a second line through notify.error.
    expect(catches.filter(text => text.includes('notify.error('))).toEqual([]);
  });

  // The cases run the drop's two loops; the dialog's is read here.
  it('each loop checks for a Stop after the wait before a retry', () => {
    const waits = [...app.matchAll(/await new Promise\(r => setTimeout\(r, circuitBreaker\.getRetryDelay\(attempt\)\)\);/g)]
      .map(({ index }) => app.slice(index, app.indexOf('transferQueue.retryItem(item.id);', index)));
    expect(waits).toHaveLength(3);
    const stops = /if \(batchCancelledRef\.current\) \{\s*transferQueue\.cancelTransfer\(item\.id, t\('transfer\.cancelledByUser'\)\);\s*break;/;
    expect(waits.filter(text => !stops.test(text))).toEqual([]);
  });

  // Retry All tells a Stop during it by the count, since the flag can be left
  // set: every place a Stop sets the flag counts it, in Stop's handler (which
  // counts first) or on the same line.
  it('every Stop that sets the flag is counted', () => {
    const start = app.indexOf('const cancelTransfer = async () => {');
    const end = app.indexOf('\n  };\n', start);
    expect(app.slice(start, end)).toMatch(/^const cancelTransfer = async \(\) => \{\n\s*stopCountRef\.current \+= 1;/);
    const uncounted = [...app.matchAll(/batchCancelledRef\.current = true/g)].filter(({ index }) => {
      if (index > start && index < end) return false;
      const line = app.slice(app.lastIndexOf('\n', index), app.indexOf('\n', index));
      return !line.includes('stopCountRef.current += 1');
    });
    expect(uncounted).toEqual([]);
  });
});

/**
 * The picker stays open as long as the user wants: a switch to another server
 * meanwhile left the upload to run on it, because the batch took its target
 * after the picker. The target is the one taken before it opened.
 */
describe('a switch to another server while the file picker is open', () => {
  it.each([
    ['one file', [`${LOCAL}/up.txt`]],
    ['two files', [`${LOCAL}/up.txt`, `${LOCAL}/b.txt`]],
  ])('uploads nothing to the server switched to, with %s', async (_label, picked) => {
    const f = fixture({ folders: { [LOCAL]: [local('up.txt'), local('b.txt')] } });
    await uploadPicked(f, breaker(), picked, () => f.switchServer());
    expect(f.written()).toEqual([]);
  });

  it('uploads when the server stays the same', async () => {
    const f = fixture({ folders: { [LOCAL]: [local('up.txt'), local('b.txt')] } });
    await uploadPicked(f, breaker(), [`${LOCAL}/up.txt`, `${LOCAL}/b.txt`]);
    expect(f.written()).toEqual([`${REMOTE}/up.txt`, `${REMOTE}/b.txt`]);
  });
});

it('does not dispatch multiple picker files after Stop while the picker is open', async () => {
  const f = fixture({ folders: { [LOCAL]: [local('up.txt'), local('b.txt')] } });
  await uploadPicked(f, breaker(), [`${LOCAL}/up.txt`, `${LOCAL}/b.txt`], () => {
    f.stopCountRef.current++;
    f.batchCancelledRef.current = true;
  });
  expect(f.written()).toEqual([]);
  expect(f.transferQueue.addItem).not.toHaveBeenCalled();
});

it.each(['upload', 'download'] as const)('creates no pending %s rows after Stop during destination listing', async direction => {
  const entry = direction === 'upload' ? folder(local('dir')) : folder(remote('dir'));
  const destination = direction === 'upload' ? INBOX : SUB;
  const f = fixture({ folders: { [LOCAL]: [folder(local('dir'))], [REMOTE]: [folder(remote('dir'))], [destination]: [] } });
  let finish!: () => void;
  let listing = false;
  const held = new Promise<void>(resolve => { finish = resolve; });
  const original = f.invoke.getMockImplementation()!;
  f.invoke.mockImplementation(async (cmd: string, args?: Record<string, any>) => {
    if (cmd === (direction === 'upload' ? 'provider_list_files' : 'get_local_files') && args?.path === destination) {
      listing = true;
      await held;
    }
    return original(cmd, args);
  });
  const pending = f.drop([entry], direction === 'download', destination, 'local');
  await vi.waitFor(() => expect(listing).toBe(true));
  f.stopCountRef.current++;
  f.batchCancelledRef.current = true;
  finish();
  await pending;
  expect(f.transferQueue.addItem).not.toHaveBeenCalled();
  expect(f.written()).toEqual([]);
});

describe('bot review on #1643: early failures keep the supplied destination, post-execution catches do not log twice', () => {
  // The failure line's filename: the params of the t() call that built the
  // updateEntry message, or of the raw logRaw params when no entry was open.
  const failureFilenames = (f: ReturnType<typeof fixture>, key: string) => [
    ...f.humanLog.logRaw.mock.calls.filter(([k]) => k === key).map(([, , p]) => (p as { filename?: string } | undefined)?.filename),
    ...f.t.mock.calls.filter(([k]) => k === key).map(([, p]) => (p as { filename?: string } | undefined)?.filename),
  ].filter(Boolean);

  it('an upload whose destination listing fails still names the supplied remote dir, in its single error line', async () => {
    const f = fixture({ folders: { [LOCAL]: [local('report.txt')] }, unlistable: ['/backup'] });
    const ok = await f.uploadFile(`${LOCAL}/report.txt`, 'report.txt', false, 10, false, undefined, '/backup', 'notify');
    expect(ok).toBe(false);
    expect(attempts(f, UPLOAD)).toBe(0); // the listing failed before any write
    expect(f.errorLogEntries()).toHaveLength(1);
    // The line names the supplied destination, not the bare filename.
    expect(failureFilenames(f, 'activity.upload_error_reason')).toEqual(['/backup/report.txt']);
  });

  it('a download whose destination listing fails still names the supplied local dir, in its single error line', async () => {
    const f = fixture({ folders: { [REMOTE]: [remote('report.txt')] }, unlistable: ['/downloads'] });
    const ok = await f.downloadFile(`${REMOTE}/report.txt`, 'report.txt', '/downloads', false, 10, false, 'notify');
    expect(ok).toBe(false);
    expect(attempts(f, DOWNLOAD)).toBe(0);
    expect(f.errorLogEntries()).toHaveLength(1);
    expect(failureFilenames(f, 'activity.download_error_reason')).toEqual(['/downloads/report.txt']);
  });

  it('a clipboard paste whose upload fails logs exactly one error line (no notify.error second entry)', async () => {
    const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, breaker: breaker(), fail: () => 'Disk full' });
    f.clipboardCut([local('up.txt')], false, LOCAL);
    await f.clipboardPaste(true, REMOTE);
    expect(attempts(f, UPLOAD)).toBe(1);
    // uploadFile's own catch wrote the single failure line; the paste catch
    // toasts only, a notify.error here would add a second Activity Log entry.
    expect(f.errorLogEntries()).toHaveLength(1);
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
  });

  it('a clipboard paste refused for a changed target logs exactly one error line and toasts only', async () => {
    const f = fixture({ folders: { [LOCAL]: [local('up.txt')] }, fail: () => 'CONNECTION_CHANGED: target moved' });
    f.clipboardCut([local('up.txt')], false, LOCAL);
    await f.clipboardPaste(true, REMOTE);
    expect(attempts(f, UPLOAD)).toBe(1);
    expect(f.errorLogEntries()).toHaveLength(1);
    expect(f.notify.error).not.toHaveBeenCalled();
    expect(f.notify.errorToastOnly).toHaveBeenCalledTimes(1);
  });

  it('an early ownership refusal on upload still names the supplied remote dir, in its single error line', async () => {
    const f = fixture({ folders: { [LOCAL]: [local('report.txt')] } });
    const refuse = () => { throw new Error('CONNECTION_CHANGED: target moved'); };
    const ok = await f.uploadFile(`${LOCAL}/report.txt`, 'report.txt', false, 10, false, undefined, '/backup', 'notify', undefined, refuse);
    expect(ok).toBe(false);
    expect(attempts(f, UPLOAD)).toBe(0); // refused before any write
    expect(f.errorLogEntries()).toHaveLength(1);
    expect(failureFilenames(f, 'activity.upload_error_reason')).toEqual(['/backup/report.txt']);
  });

  it('an early ownership refusal on download still names the supplied local dir, in its single error line', async () => {
    const f = fixture({ folders: { [REMOTE]: [remote('report.txt')] } });
    const refuse = () => { throw new Error('CONNECTION_CHANGED: target moved'); };
    const ok = await f.downloadFile(`${REMOTE}/report.txt`, 'report.txt', '/downloads', false, 10, false, 'notify', undefined, refuse);
    expect(ok).toBe(false);
    expect(attempts(f, DOWNLOAD)).toBe(0);
    expect(f.errorLogEntries()).toHaveLength(1);
    expect(failureFilenames(f, 'activity.download_error_reason')).toEqual(['/downloads/report.txt']);
  });

  it('the unified plan loops toast only after a post-execution refusal (no notify.error in their catches)', () => {
    // The two per-entry catches run after uploadFile/downloadFile already
    // wrote the entry's failure line: they must toast, never log again.
    expect(app).toContain("notify.errorToastOnly(t('toast.uploadFailed') || 'Upload failed', `${entry.name}: ${redactCredentialParams(String(e))}`)");
    expect(app).toContain("notify.errorToastOnly(t('toast.downloadFailed') || 'Download failed', `${entry.name}: ${redactCredentialParams(String(e))}`)");
    expect(app).not.toContain("notify.error(t('toast.uploadFailed') || 'Upload failed', `${entry.name}");
    expect(app).not.toContain("notify.error(t('toast.downloadFailed') || 'Download failed', `${entry.name}");
  });
});

describe('bot review on #1643 final round: credential redaction, batch download local target', () => {
  it.each(['upload', 'download'] as const)('a signed-URL secret in a %s transport error is redacted from the log line and the toast', async direction => {
    const err = 'Transfer failed: https://cdn.example/f.bin?X-Amz-Credential=AKIAEXAMPLE%2Fdate&X-Amz-Signature=SECRETVALUE123&sig=TOPSECRET456&token=tok789';
    const f = fixture({ folders: { [LOCAL]: [local('up.txt')], [REMOTE]: [remote('up.txt')] }, fail: () => err });
    if (direction === 'upload') {
      await f.uploadFile(`${LOCAL}/up.txt`, 'up.txt', false, 10, true);
    } else {
      await f.downloadFile(`${REMOTE}/up.txt`, 'up.txt', '/downloads', false, 10, true);
    }
    const logText = f.activityLogEntries.map(e => e.message).join('\n')
      + JSON.stringify(f.t.mock.calls)
      + JSON.stringify(f.humanLog.logRaw.mock.calls)
      + JSON.stringify(f.humanLog.updateEntry.mock.calls);
    for (const secret of ['SECRETVALUE123', 'TOPSECRET456', 'tok789', 'AKIAEXAMPLE']) {
      expect(logText).not.toContain(secret);
    }
    expect(logText).toContain('[redacted]');
    const toastText = JSON.stringify(f.toastError.mock.calls);
    for (const secret of ['SECRETVALUE123', 'TOPSECRET456', 'tok789', 'AKIAEXAMPLE']) {
      expect(toastText).not.toContain(secret);
    }
  });

  it('runFileBatch registers a download batch\'s local destination under its "N files" label, cleaned in finally', () => {
    const batchStart = app.indexOf('const runFileBatch = useLatestCallback(');
    const batch = app.slice(batchStart, app.indexOf('\n  const uploadMultipleFiles =', batchStart));
    // The backend names the batch "N files" (provider_commands.rs) and its
    // start.path is the first entry's remote folder: the local destination is
    // registered under that label for downloads only, so the start binds it
    // and child file_error events map remote paths onto it.
    expect(batch).toMatch(/if \(isDownload\) pushPendingFileEntry\(pendingFileTargetPaths\.current, batchLabel, targetDir\);/);
    expect(batch).toContain('removePendingFileEntry(pendingFileTargetPaths.current, batchLabel, targetDir)');
  });
});

describe('bot review on #1643 last round: central redaction sinks', () => {
  it('the queue row, notify.error and notify.errorToastOnly all sanitize centrally', () => {
    // transferQueue.failTransfer (the single definition behind every caller,
    // including the restored-entry catch and the batch paths) sanitizes.
    const tqStart = appTransfersSrc.indexOf('const failTransfer = (id: string, error: string)');
    expect(tqStart).toBeGreaterThanOrEqual(0);
    expect(appTransfersSrc.slice(tqStart, tqStart + 220)).toContain('sanitizeTransferErrorText(error)');
    // App's notify.error and notify.errorToastOnly sanitize the raw message once.
    const errOnly = app.match(/const message = rawMessage === undefined \? undefined : sanitizeTransferErrorText\(rawMessage\);/g) ?? [];
    expect(errOnly).toHaveLength(2);
    // ...and the title too (a title can carry a raw error via t(key, { error: String(e) })).
    const safeTitles = app.match(/const safeTitle = sanitizeTransferErrorText\(title\);/g) ?? [];
    expect(safeTitles).toHaveLength(2);
  });

  it('a signed-URL secret in a notify title is sanitized (pure check of the central transform)', () => {
    const title = sanitizeTransferErrorText(`Rename failed: https://cdn.example/f?x-signature=TITLESECRET&sig=T2`);
    expect(title).not.toContain('TITLESECRET');
    expect(title).not.toContain('T2');
    expect(title).toContain('[redacted]');
  });
});
