// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { FlaskConical } from 'lucide-react';
import { useTranslation } from '../i18n';
import type { ProviderConfig } from '../providers';

/**
 * Orange "Beta" banner shown inside the connection form when the selected
 * provider is flagged `stable: false`, which means only that AeroFTP has not
 * fully tested it yet (types.ts). It says so and nothing more: it must not
 * suggest that the provider's own service is unreliable, and it stays mild
 * because the user is about to type their credentials into this form.
 */
export const UnstableProviderNotice: React.FC<{ provider?: ProviderConfig | null }> = ({ provider }) => {
    const t = useTranslation();

    if (!provider || provider.stable !== false) return null;

    return (
        <div
            className="mb-3 rounded-lg border border-amber-300/70 bg-amber-50 dark:bg-amber-950/30 dark:border-amber-600/50 px-3 py-2.5 text-sm"
            role="status"
        >
            <div className="flex items-start gap-2.5">
                <FlaskConical className="w-5 h-5 text-amber-600 dark:text-amber-400 shrink-0 mt-0.5" />
                <div className="min-w-0">
                    <div className="font-semibold text-amber-800 dark:text-amber-200">
                        {t('connection.unstableTitle')}
                    </div>
                    <div className="text-amber-700 dark:text-amber-300 mt-0.5">
                        {t('connection.unstableBody', { provider: provider.name })}
                    </div>
                </div>
            </div>
        </div>
    );
};

export default UnstableProviderNotice;
