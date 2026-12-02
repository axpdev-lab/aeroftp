// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Transfer Error Classifier
 *
 * Synchronous error classification mirroring sync.rs:679 classify_sync_error().
 * Used by the circuit breaker in batch transfer loops for zero-latency classification.
 */

import type { SyncErrorInfo, SyncErrorKind } from '../types';
import { localizeRestrictedCharError } from './restrictedCharError';
import { WRAPPERS_ONLY } from './targetChanged';

/**
 * The plan-limit kind that a typed ProviderError label names where the text
 * starts or behind wrappers only (`Upload failed: File too large: ...`).
 * The label is ours and decides: the server reason quoted after it can name
 * the other limit. Twin of sync.rs `typed_limit_kind`.
 */
const TYPED_LIMIT_LABELS: ReadonlyArray<readonly [string, SyncErrorKind]> = [
  ['file too large: ', 'file_too_large'],
  ['storage quota exceeded: ', 'quota_exceeded'],
];

function typedLimitKind(lower: string): SyncErrorKind | null {
  let first: { at: number; kind: SyncErrorKind } | null = null;
  for (const [label, kind] of TYPED_LIMIT_LABELS) {
    const at = lower.indexOf(label);
    if (at >= 0 && (first === null || at < first.at)) first = { at, kind };
  }
  return first !== null && WRAPPERS_ONLY.test(lower.slice(0, first.at)) ? first.kind : null;
}

type Invoke = <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;

type Translate = (key: string, opts?: Record<string, string | number>) => string;

/** Query parameters whose values are credentials (presigned-URL signatures,
 * tokens, keys): redacted from any error text before it reaches the Activity
 * Log or a toast, so a signed URL inside a transport error cannot leak its
 * secret through either sink. Case-insensitive, anchored to `?`/`&` so a
 * param name inside a longer word never matches. */
const CREDENTIAL_QUERY_PARAM = /([?&](?:sig|signature|x-amz-signature|x-amz-security-token|x-amz-credential|x-goog-signature|x-goog-credential|awsaccesskeyid|access_token|token|key)=)[^&\s"']+/gi;

/** Redact credential-valued query params (`sig=`, `X-Amz-Signature=`,
 * `access_token=`, ...) from an error text, keeping the param names. */
export const redactCredentialParams = (text: string): string =>
  text.replace(CREDENTIAL_QUERY_PARAM, '$1[redacted]');

/** The text of a transfer error as shown anywhere user-visible (queue row,
 * toast, Activity Log): classification tag dropped and credential query
 * params redacted, so a presigned URL in a transport error cannot leak. */
export const sanitizeTransferErrorText = (text: string): string =>
  withoutErrorTag(redactCredentialParams(text));

/**
 * One formatter for a transfer failure's reason, used by every writer of the
 * failure line (the transfer event handler and the upload/download catches):
 * a restricted-character error is localized, everything else drops the
 * classification tag. Same input, same text, so a line finalized by the event
 * handler is never visibly overwritten by the caller's catch. Credential
 * query params are redacted, so a presigned URL in the error cannot leak
 * into the Activity Log.
 */
export function formatTransferErrorReason(error: unknown, t: Translate): string {
  return redactCredentialParams(localizeRestrictedCharError(error, t) ?? withoutErrorTag(String(error)));
}

/**
 * The text of a command error as the user sees it. A sync runner's command
 * returns a fixed message that ends with the classification made natively
 * from the full error (`[sync-error:<kind>:<retryable>]`, sync.rs
 * `ipc_error_message`); `classify_transfer_error` reads that tag, and nothing
 * shown to the user (toast, activity log, queue row, run report, journal)
 * carries it.
 */
export function withoutErrorTag(text: string): string {
  return text.replace(/\s*\[sync-error:[a-z_]+:(?:true|false)\]\s*$/, '');
}

/**
 * Classify a failed transfer with the backend's classifier
 * (`classify_transfer_error`, sync.rs `classify_sync_error`), the one the
 * executors use. It reads the OS error code, so a full disk or a reset
 * connection is known in any language; the copy below matches English text
 * only (#1506 row 164). The copy answers only when the command cannot be
 * reached. Where the two disagree the backend wins: "broken pipe" is a lost
 * connection, retryable, not a disk error.
 */
export async function classifyTransferFailure(
  rawError: string,
  invoke: Invoke,
): Promise<{ kind: SyncErrorKind; retryable: boolean }> {
  try {
    const info = await invoke<SyncErrorInfo>('classify_transfer_error', { rawError, filePath: null });
    if (info && typeof info.kind === 'string' && typeof info.retryable === 'boolean') {
      return { kind: info.kind, retryable: info.retryable };
    }
  } catch {
    // Fall through to the local copy.
  }
  return classifyErrorFast(rawError);
}

/**
 * Fast synchronous classification for common error patterns.
 * Pattern matching order matches sync.rs:682-717 for consistency.
 */
export function classifyErrorFast(rawError: string): { kind: SyncErrorKind; retryable: boolean } {
  const lower = rawError.toLowerCase();

  const typed = typedLimitKind(lower);
  if (typed !== null) {
    return { kind: typed, retryable: false };
  }

  // Untyped text: checked before the file-size phrases, matching sync.rs.
  if (lower.includes('quota') || lower.includes('storage full') || lower.includes('insufficient storage') || lower.includes('552 ')) {
    return { kind: 'quota_exceeded', retryable: false };
  }
  // One file over the destination's per-file limit (HTTP 413, a plan cap): NOT
  // retryable, and NOT fatal to the batch: the other files still fit. Checked
  // after quota, matching sync.rs.
  if (lower.includes('file too large') || lower.includes('file size limit')
    || lower.includes('maximum allowed file size') || lower.includes('payload too large')
    || lower.includes('request entity too large')) {
    return { kind: 'file_too_large', retryable: false };
  }
  // Authentication (FTP 530): NOT retryable
  if (lower.includes('auth') || lower.includes('login') || lower.includes('credential') || lower.includes('401 ') || lower.includes('530 ')) {
    return { kind: 'auth', retryable: false };
  }
  // Disk full / I/O: NOT retryable
  if (lower.includes('disk full') || lower.includes('no space') || lower.includes('i/o error') || lower.includes('broken pipe')) {
    return { kind: 'disk_error', retryable: false };
  }
  // Permission denied (FTP 550, HTTP 403): NOT retryable
  // Note: FTP 550 is ambiguous: exclude "not found" / "no such" so they classify as path_not_found below
  if (lower.includes('permission denied') || lower.includes('access denied') || lower.includes('403 ')
    || (lower.includes('550 ') && !lower.includes('not found') && !lower.includes('no such'))) {
    return { kind: 'permission_denied', retryable: false };
  }
  // Timeout: retryable
  if (lower.includes('timeout') || lower.includes('timed out')) {
    return { kind: 'timeout', retryable: true };
  }
  // Rate limit (HTTP 429): retryable
  if (lower.includes('rate limit') || lower.includes('too many requests') || lower.includes('429')) {
    return { kind: 'rate_limit', retryable: true };
  }
  // File locked: retryable
  if (lower.includes('locked') || lower.includes('in use')) {
    return { kind: 'file_locked', retryable: true };
  }
  // Network / connection: retryable
  if (lower.includes('connection') || lower.includes('network') || lower.includes('dns')
    || lower.includes('refused') || lower.includes('reset') || lower.includes('eof')
    || lower.includes('data connection') || lower.includes('not connected')) {
    return { kind: 'network', retryable: true };
  }
  // Path not found (FTP 550, HTTP 404): NOT retryable but not fatal
  if (lower.includes('not found') || lower.includes('no such file') || lower.includes('404 ')) {
    return { kind: 'path_not_found', retryable: false };
  }
  // Unknown: default to retryable (conservative)
  return { kind: 'unknown', retryable: true };
}

/** Error kinds that should immediately stop the entire batch: no retry possible */
export const FATAL_ERROR_KINDS: Set<SyncErrorKind> = new Set([
  'quota_exceeded',
  'auth',
  'disk_error',
]);

/** Error kinds that indicate connection loss: should trigger reconnect attempt */
export const RECONNECT_ERROR_KINDS: Set<SyncErrorKind> = new Set([
  'network',
  'timeout',
]);

/** Error kinds that are per-file issues: do NOT count toward consecutive errors */
export const PER_FILE_ERROR_KINDS: Set<SyncErrorKind> = new Set([
  'path_not_found',
  'permission_denied',
  'file_locked',
  'file_too_large',
]);

/**
 * Returns the i18n key for a human-readable error kind label.
 */
export function getErrorKindI18nKey(kind: SyncErrorKind): string {
  return `transfer.errorKind.${kind}`;
}

/**
 * Runs async tasks one at a time, in the order they were handed over: a task
 * starts only when the one before it has settled. The circuit breaker decides
 * each failure through it, since a decision awaits the backend and two in
 * flight could otherwise apply out of order (CodeRabbit, #1520).
 */
export function serialRunner(): <T>(task: () => Promise<T>) => Promise<T> {
  let tail: Promise<unknown> = Promise.resolve();
  return <T>(task: () => Promise<T>): Promise<T> => {
    const run = tail.then(task);
    tail = run.catch(() => undefined);
    return run;
  };
}
