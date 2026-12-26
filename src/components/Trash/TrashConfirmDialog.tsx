// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useEffect, useId, useRef, type KeyboardEvent, type ReactNode } from 'react';
import { useTranslation } from '../../i18n';

interface TrashConfirmDialogProps {
  /** The question, already translated. */
  message: ReactNode;
  /** Label of the destructive button, already translated. */
  confirmLabel: string;
  onCancel: () => void;
  onConfirm: () => void;
  /** Disables the destructive button (an action still being prepared). */
  confirmDisabled?: boolean;
}

/**
 * The confirmation every trash manager shows before an action that cannot be
 * undone (delete permanently, empty trash). The backdrop and Cancel dismiss
 * it; the manager's own ESC handler closes it before closing the manager.
 *
 * It holds the keyboard while open: focus starts on Cancel, Tab and
 * Shift+Tab stay on its two buttons, and focus goes back where it was when
 * it closes. Without that, Tab reached the manager behind it, where Space
 * could change the selection the confirmation was about.
 */
export function TrashConfirmDialog({ message, confirmLabel, onCancel, onConfirm, confirmDisabled }: TrashConfirmDialogProps) {
  const t = useTranslation();
  const messageId = useId();
  const cancelRef = useRef<HTMLButtonElement>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    const before = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    cancelRef.current?.focus();
    return () => before?.focus();
  }, []);

  const holdFocus = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key !== 'Tab') return;
    e.preventDefault();
    const order = [cancelRef.current, confirmRef.current].filter(
      (b): b is HTMLButtonElement => b !== null && !b.disabled,
    );
    if (order.length === 0) return;
    const at = order.indexOf(document.activeElement as HTMLButtonElement);
    const next = e.shiftKey ? (at <= 0 ? order.length - 1 : at - 1) : (at + 1) % order.length;
    order[next].focus();
  };

  return (
    <div className="fixed inset-0 z-[10000] bg-black/50 flex items-center justify-center" role="dialog" aria-modal="true" aria-label={confirmLabel} aria-describedby={messageId} onClick={e => { e.stopPropagation(); onCancel(); }} onKeyDown={holdFocus}>
      <div className="bg-white dark:bg-gray-800 border border-gray-200 dark:border-gray-700 rounded-lg p-6 shadow-2xl max-w-sm animate-scale-in" onClick={e => e.stopPropagation()}>
        <div id={messageId} className="text-gray-900 dark:text-gray-100 mb-4">{message}</div>
        <div className="flex justify-end gap-2">
          <button ref={cancelRef} onClick={onCancel} className="px-3 py-1.5 text-sm rounded bg-gray-200 hover:bg-gray-300 dark:bg-gray-700 dark:hover:bg-gray-600 text-gray-900 dark:text-gray-100">
            {t('common.cancel')}
          </button>
          <button ref={confirmRef} onClick={onConfirm} disabled={confirmDisabled} className="px-3 py-1.5 text-sm rounded bg-red-600 hover:bg-red-700 text-white disabled:opacity-40 disabled:cursor-not-allowed">
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
