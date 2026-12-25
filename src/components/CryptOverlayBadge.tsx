// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React from 'react';
import { Lock } from 'lucide-react';
import { useTranslation } from '../i18n';

interface CryptOverlayBadgeProps {
    kind: 'aerocrypt' | 'rclone-crypt';
    /** `outside`: open, but the current folder is not in its scope, so it is plaintext. */
    state: 'active' | 'decrypting' | 'outside' | 'locked';
    /** Why the open overlay cannot be locked now. The badge menu still opens. */
    lockBlocked?: string;
    onToggle: () => void;
    onMenu: (event: React.MouseEvent) => void;
}

/** The badge of the path bar that locks the open encrypted folder and opens the locked one. */
export const CryptOverlayBadge: React.FC<CryptOverlayBadgeProps> = ({ kind, state, lockBlocked, onToggle, onMenu }) => {
    const t = useTranslation();
    const isAero = kind === 'aerocrypt';
    const label = isAero ? 'AEROCRYPT' : 'RCLONE CRYPT';
    const blocked = state === 'active' || state === 'outside' ? lockBlocked : undefined;
    const pointer = blocked ? 'cursor-not-allowed opacity-60' : 'cursor-pointer';
    const stateCls = {
        active: `${isAero
            ? 'bg-emerald-500/20 hover:bg-emerald-500/30 text-emerald-500 border-emerald-500/30'
            : 'bg-blue-500/20 hover:bg-blue-500/30 text-blue-500 border-blue-500/30'} ${pointer}`,
        decrypting: 'bg-gray-400/15 text-gray-400 border-gray-400/30 animate-pulse cursor-wait',
        // Amber dim distinguishes it from 'locked' (vault locked).
        outside: `bg-amber-500/15 text-amber-500 border-amber-500/30 hover:bg-amber-500/25 ${pointer}`,
        locked: 'bg-gray-400/15 text-gray-400 border-gray-400/30 hover:bg-gray-400/25 cursor-pointer',
    }[state];
    const iconCls = {
        active: isAero ? 'text-emerald-400' : 'text-blue-400',
        decrypting: 'text-gray-400',
        outside: 'text-amber-500',
        locked: 'text-gray-400',
    }[state];
    const says = {
        active: t('aerocrypt.lock'),
        decrypting: '…',
        outside: t('aerocrypt.outsideScope'),
        locked: t('aerocrypt.unlock'),
    }[state];
    const title = `${label} · ${blocked ?? says}`;
    return (
        <button
            type="button"
            disabled={state === 'decrypting'}
            // Not `disabled`: that would take the menu away with the lock.
            aria-disabled={blocked ? true : undefined}
            onClick={blocked ? undefined : onToggle}
            onContextMenu={(event) => { event.preventDefault(); onMenu(event); }}
            className={`flex-shrink-0 inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[10px] font-semibold border transition-colors ${stateCls}`}
            title={title}
            aria-label={title}
        >
            <Lock size={11} className={iconCls} />
            {label}
        </button>
    );
};
