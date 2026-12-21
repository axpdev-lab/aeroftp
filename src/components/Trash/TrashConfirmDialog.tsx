// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useTranslation } from '../../i18n';

interface TrashConfirmDialogProps {
  /** The question, already translated. */
  message: string;
  /** Label of the destructive button, already translated. */
  confirmLabel: string;
  onCancel: () => void;
  onConfirm: () => void;
}

/**
 * The confirmation every trash manager shows before an action that cannot be
 * undone (delete permanently, empty trash). The backdrop and Cancel dismiss
 * it; the manager's own ESC handler closes it before closing the manager.
 */
export function TrashConfirmDialog({ message, confirmLabel, onCancel, onConfirm }: TrashConfirmDialogProps) {
  const t = useTranslation();
  return (
    <div className="fixed inset-0 z-[10000] bg-black/50 flex items-center justify-center" role="dialog" aria-modal="true" onClick={onCancel}>
      <div className="bg-white dark:bg-gray-800 border border-gray-200 dark:border-gray-700 rounded-lg p-6 shadow-2xl max-w-sm animate-scale-in" onClick={e => e.stopPropagation()}>
        <p className="text-gray-900 dark:text-gray-100 mb-4">{message}</p>
        <div className="flex justify-end gap-2">
          <button onClick={onCancel} className="px-3 py-1.5 text-sm rounded bg-gray-200 hover:bg-gray-300 dark:bg-gray-700 dark:hover:bg-gray-600 text-gray-900 dark:text-gray-100">
            {t('common.cancel')}
          </button>
          <button onClick={onConfirm} className="px-3 py-1.5 text-sm rounded bg-red-600 hover:bg-red-700 text-white">
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
