// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useState } from 'react';
import { TriangleAlert } from 'lucide-react';
import { useTranslation } from '../i18n';
import type { ServerProfile } from '../types';
import { profileWithCleartextConsent, refusedCleartextHost } from '../utils/cleartextConsent';
import { loadSavedServerProfilesStrict, mergeSavedServerProfile } from '../utils/serverProfileStore';

/** The hosts AeroCloud was refused, once each, out of its errors. */
export const refusedHosts = (errors: string[]): string[] =>
    [...new Set(errors.map(refusedCleartextHost).filter((host): host is string => !!host))];

/**
 * AeroCloud stopped at a sign-in over plain HTTP that nobody accepted: says
 * so, and takes the answer for the profiles it syncs with.
 */
export function CleartextSignInNotice({ errors, targets, onAccepted }: {
    errors: string[];
    /** The profiles AeroCloud syncs with, as its configuration names them. */
    targets: { profile: string; profileId?: string | null }[];
    onAccepted: (host: string) => void;
}) {
    const t = useTranslation();
    const [saving, setSaving] = useState(false);
    const [failure, setFailure] = useState<string | null>(null);
    const accept = async (host: string) => {
        setSaving(true);
        setFailure(null);
        try {
            // The id decides: the name beside it can be the one before a rename.
            const used = (profile: ServerProfile) => targets.some(target => target.profileId
                ? target.profileId === profile.id
                : target.profile === (profile.name || profile.host));
            const asked = (await loadSavedServerProfilesStrict())
                .filter(profile => used(profile) && profileWithCleartextConsent(profile, host) !== profile);
            for (const profile of asked) {
                await mergeSavedServerProfile(profile.id, current => profileWithCleartextConsent(current, host));
            }
            onAccepted(host);
        } catch (error) {
            setFailure(String(error));
        } finally {
            setSaving(false);
        }
    };
    return (
        <>
            {refusedHosts(errors).map(host => (
                <div key={host} role="alert" className="mb-4 flex items-center justify-between gap-3 rounded-lg border border-orange-300 bg-orange-50 p-3 text-sm text-orange-900 dark:border-orange-700 dark:bg-orange-900/20 dark:text-orange-200">
                    <div className="flex items-start gap-2">
                        <TriangleAlert size={16} className="mt-0.5 shrink-0" />
                        <span>{t('connection.cleartextAuthConfirm', { host })}{failure && <span className="block text-red-700 dark:text-red-300">{failure}</span>}</span>
                    </div>
                    <button
                        type="button"
                        disabled={saving}
                        onClick={() => { void accept(host); }}
                        className="shrink-0 rounded bg-orange-500 px-3 py-1 text-xs font-medium text-white hover:bg-orange-600 disabled:opacity-50"
                    >
                        {t('connection.cleartextAuthAccept')}
                    </button>
                </div>
            ))}
        </>
    );
}
