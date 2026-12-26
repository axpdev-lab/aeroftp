// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * GuardedCloseConfirm: the inline confirm shown when the user tries to close a
 * modal that is busy (operation running) or dirty (unsaved edits). Pair with
 * useGuardedClose. Rendered as a fixed overlay so it sits above its host modal
 * regardless of the host's stacking context.
 */

import React, { useEffect, useRef } from 'react';
import { AlertTriangle, Loader2 } from 'lucide-react';
import { useTranslation } from '../i18n';
import { MODAL_Z } from '../utils/modalLayers';
import { keyBelongsElsewhere, type GuardKind } from '../hooks/useGuardedClose';

interface GuardedCloseConfirmProps {
  kind: GuardKind;
  /** Keep running (busy) / keep editing (dirty). */
  onKeep: () => void;
  /** Stop and close (busy) / discard and close (dirty). */
  onConfirm: () => void;
  /** For 'busy': whether closing stops the operation (default true). An
   *  operation that cannot be stopped goes on after the close, and the
   *  confirm says so instead of offering to stop it. */
  canAbort?: boolean;
  /** For 'dirty', where closing can also save: whether the host's Save can run
   *  now ('ready'), refuses what is there ('blocked'), or is not offered. */
  saveState?: 'ready' | 'blocked' | 'none';
  onSave?: () => void;
}

export const GuardedCloseConfirm: React.FC<GuardedCloseConfirmProps> = ({ kind, onKeep, onConfirm, canAbort = true, saveState = 'none', onSave }) => {
  const t = useTranslation();
  const busy = kind === 'busy';
  const keepsRunning = busy && !canAbort;
  const canSave = !busy && !!onSave && saveState === 'ready';
  const saveBlocked = !busy && !!onSave && saveState === 'blocked';
  const rootRef = useRef<HTMLDivElement>(null);
  const keepRef = useRef<HTMLButtonElement>(null);

  // The confirm owns the keyboard while open: focus starts on the safe
  // action, Tab cycles only between its buttons (a window capture
  // listener runs before any host focus trap), and closing hands focus back
  // to whatever had it (Discussion #1527 review pass 2).
  useEffect(() => {
    const previouslyFocused = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    keepRef.current?.focus();
    return () => { previouslyFocused?.focus(); };
  }, []);

  // Esc keeps working (the safe default); it never confirms the destructive action.
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      // Under a lock screen that does not contain it, the keys are the lock's.
      if (keyBelongsElsewhere(rootRef.current)) return;
      if (e.key === 'Escape') {
        e.stopPropagation();
        onKeep();
        return;
      }
      if (e.key === 'Tab') {
        e.preventDefault();
        e.stopPropagation();
        const buttons = rootRef.current?.querySelectorAll<HTMLButtonElement>('button');
        if (!buttons || buttons.length === 0) return;
        const index = Array.from(buttons).indexOf(document.activeElement as HTMLButtonElement);
        const next = index === -1
          ? 0
          : e.shiftKey
            ? (index === 0 ? buttons.length - 1 : index - 1)
            : (index === buttons.length - 1 ? 0 : index + 1);
        buttons[next].focus();
      }
    };
    window.addEventListener('keydown', handler, true);
    return () => window.removeEventListener('keydown', handler, true);
  }, [onKeep]);

  return (
    <div
      ref={rootRef}
      className={`fixed inset-0 ${MODAL_Z.guardedClose} flex items-center justify-center bg-black/40 backdrop-blur-[1px]`}
      role="alertdialog"
      aria-modal="true"
      onClick={(e) => { if (e.target === e.currentTarget) onKeep(); }}
      // The confirm sits inside its host modal: a keystroke on one of its
      // buttons (Enter confirms "keep editing") must not bubble to a host
      // onKeyDown that would act on it (Discussion #1527 review).
      onKeyDown={(e) => e.stopPropagation()}
    >
      <div className="w-[360px] max-w-[90vw] bg-white dark:bg-gray-800 border border-gray-200 dark:border-gray-700 rounded-lg shadow-2xl p-5 animate-scale-in">
        <div className="flex items-start gap-3">
          <div className="shrink-0 mt-0.5 text-amber-500">
            {busy ? <Loader2 size={20} className="animate-spin" /> : <AlertTriangle size={20} />}
          </div>
          <div className="min-w-0">
            <h3 className="text-sm font-semibold text-gray-900 dark:text-gray-100">
              {busy ? t('modalGuard.busyTitle') : t('modalGuard.dirtyTitle')}
            </h3>
            <p className="mt-1 text-xs text-gray-600 dark:text-gray-400 leading-relaxed">
              {keepsRunning ? t('modalGuard.busyBodyKeepsRunning') : busy ? t('modalGuard.busyBody') : canSave ? t('modalGuard.dirtyBodySave') : saveBlocked ? t('modalGuard.dirtyBodySaveBlocked') : t('modalGuard.dirtyBody')}
            </p>
          </div>
        </div>
        <div className="mt-4 flex flex-wrap justify-end gap-2">
          <button
            ref={keepRef}
            type="button"
            onClick={onKeep}
            className="px-3 py-1.5 text-xs font-medium rounded-lg bg-gray-100 dark:bg-gray-700 text-gray-700 dark:text-gray-200 hover:bg-gray-200 dark:hover:bg-gray-600 transition-colors"
          >
            {busy ? t('modalGuard.wait') : t('modalGuard.keepEditing')}
          </button>
          <button
            type="button"
            onClick={onConfirm}
            className="px-3 py-1.5 text-xs font-medium rounded-lg bg-red-600 hover:bg-red-500 text-white transition-colors"
          >
            {keepsRunning ? t('modalGuard.closeAnyway') : busy ? t('modalGuard.stopAndClose') : t('modalGuard.discardAndClose')}
          </button>
          {canSave && (
            <button
              type="button"
              onClick={onSave}
              className="px-3 py-1.5 text-xs font-medium rounded-lg bg-blue-600 hover:bg-blue-500 text-white transition-colors"
            >
              {t('common.save')}
            </button>
          )}
        </div>
      </div>
    </div>
  );
};
