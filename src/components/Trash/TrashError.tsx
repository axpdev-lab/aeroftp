// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { AlertTriangle } from 'lucide-react';

/** Why an action in a trash window failed, above the list it failed on. */
export function TrashError({ message }: { message: string }) {
  return (
    <div role="alert" className="flex items-start gap-2 px-4 py-2 text-xs text-red-600 dark:text-red-400 bg-red-500/10 border-b border-red-500/20">
      <AlertTriangle size={14} className="mt-0.5 shrink-0" />
      <span className="min-w-0 break-words">{message}</span>
    </div>
  );
}
