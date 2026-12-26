// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { useSyncExternalStore } from 'react';
import { useTranslation } from '../i18n';
import { connectWaitFor, subscribeConnectWaits } from '../utils/connectWait';

/** The text of the "Still connecting" dialog: a slow server, or a step that
 *  waits for the user. `connectToken` gives the attempt that is live now. */
export const StillConnectingReason: React.FC<{ connectToken: () => string | null }> = ({ connectToken }) => {
  const t = useTranslation();
  const wait = useSyncExternalStore(subscribeConnectWaits, () => connectWaitFor(connectToken()));
  return (
    <div className="space-y-2 text-sm text-gray-600 dark:text-gray-300 mb-5">
      <p>{t(wait === 'browser' ? 'toast.stillConnectingBrowser' : 'toast.stillConnectingHint')}</p>
      {wait === 'email' && <p>{t('toast.stillConnectingEmail', { provider: 'pCloud' })}</p>}
    </div>
  );
};
