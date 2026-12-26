// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import React, { useState, useEffect, useRef } from 'react';
import { Brain, ChevronDown, ChevronRight } from 'lucide-react';
import { useTranslation } from '../../i18n';

interface ThinkingBlockProps {
    content: string;
    /** The colours of the chat's theme. */
    ct: Record<string, string>;
    isComplete: boolean;
    duration?: number;
}

export const ThinkingBlock: React.FC<ThinkingBlockProps> = ({ content, ct, isComplete, duration }) => {
    const [expanded, setExpanded] = useState(!isComplete);
    const [userToggled, setUserToggled] = useState(false);
    const [elapsed, setElapsed] = useState(duration || 0);
    const startRef = useRef(Date.now());
    const t = useTranslation();

    // Live timer while thinking is in progress
    useEffect(() => {
        if (isComplete) {
            if (duration !== undefined) setElapsed(duration);
            // Only auto-collapse if the user hasn't manually toggled
            if (!userToggled) setExpanded(false);
            return;
        }
        startRef.current = Date.now();
        const interval = setInterval(() => {
            setElapsed(Math.round((Date.now() - startRef.current) / 1000));
        }, 1000);
        return () => clearInterval(interval);
    }, [isComplete, duration, userToggled]);

    const headerLabel = isComplete
        ? (t('ai.thinkingBlock.thoughtFor', { seconds: elapsed }) || `Thought for ${elapsed}s`)
        : `${t('ai.thinkingBlock.thinking') || 'Thinking...'} ${elapsed}s`;

    return (
        <div className={`my-2 rounded border ${ct.border} ${ct.bgHalf} overflow-hidden`}>
            {/* Header: clickable to expand/collapse */}
            <button
                onClick={() => { setExpanded(!expanded); setUserToggled(true); }}
                className={`w-full flex items-center gap-2 px-3 py-1.5 text-xs ${ct.textSecondary} ${ct.textHover} transition-colors`}
            >
                <Brain size={13} className={isComplete ? 'text-purple-400' : 'text-purple-400 animate-pulse'} />
                <span className="font-medium">{headerLabel}</span>
                <span className="ml-auto">
                    {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                </span>
            </button>

            {/* Content: collapsible */}
            {expanded && (
                <div className={`px-3 pb-2 border-t ${ct.border}`}>
                    <div className={`text-[11px] ${ct.textSecondary} italic font-mono leading-relaxed whitespace-pre-wrap max-h-60 overflow-y-auto mt-1.5`}>
                        {content}
                    </div>
                </div>
            )}
        </div>
    );
};

export default ThinkingBlock;
