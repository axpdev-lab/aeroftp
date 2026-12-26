// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * GlobalTooltip: intercepts all [title] attributes in the DOM and replaces
 * the native browser tooltip with a smooth animated one.
 *
 * Drop-in: mount once in App.tsx, no changes needed to existing components.
 */

import { useEffect, useRef } from 'react';

const SHOW_DELAY = 400; // ms before showing
const HIDE_DELAY = 80;  // ms before hiding after mouseleave

export const GlobalTooltip: React.FC = () => {
    const tooltipRef = useRef<HTMLDivElement | null>(null);
    const showTimer = useRef<number>(0);
    const hideTimer = useRef<number>(0);
    const currentTarget = useRef<HTMLElement | null>(null);
    // The titles taken off while a tooltip is up: the target's and those of the
    // elements around it. One left on would bring up the native tooltip of the
    // outer element over ours.
    const muted = useRef(new Map<Element, string>());

    useEffect(() => {
        // Create tooltip element once
        const tip = document.createElement('div');
        tip.className = 'aero-tooltip';
        tip.setAttribute('role', 'tooltip');
        document.body.appendChild(tip);
        tooltipRef.current = tip;

        const show = (target: HTMLElement) => {
            const title = muted.current.get(target);
            if (!title || !title.trim()) return;

            const tip = tooltipRef.current!;
            tip.textContent = title;

            // Position below the element
            const rect = target.getBoundingClientRect();
            const tipWidth = tip.offsetWidth || 120;
            let left = rect.left + rect.width / 2 - tipWidth / 2;
            let top = rect.bottom + 6;

            // Clamp to viewport
            const vw = window.innerWidth;
            const vh = window.innerHeight;
            if (left < 6) left = 6;
            if (left + tipWidth > vw - 6) left = vw - tipWidth - 6;

            // Flip above if near bottom
            if (top + 30 > vh) {
                top = rect.top - 30 - 6;
            }

            tip.style.left = `${left}px`;
            tip.style.top = `${top}px`;
            tip.classList.add('visible');
        };

        const restoreTitles = () => {
            for (const [element, title] of muted.current) {
                // One set meanwhile is the newer one.
                if (!element.hasAttribute('title')) element.setAttribute('title', title);
            }
            muted.current.clear();
        };

        const hide = () => {
            tooltipRef.current?.classList.remove('visible');
            restoreTitles();
            currentTarget.current = null;
        };

        const onMouseEnter = (e: MouseEvent) => {
            restoreTitles();
            const target = (e.target as HTMLElement).closest?.('[title]') as HTMLElement | null;
            if (!target || !target.getAttribute('title')) return;

            // Immediately strip native titles to prevent browser tooltips
            for (let element: Element | null = target; element; element = element.parentElement?.closest('[title]') ?? null) {
                muted.current.set(element, element.getAttribute('title')!);
                element.removeAttribute('title');
            }
            clearTimeout(hideTimer.current);
            // Moving inside the element keeps its tooltip, unless it says something else by now.
            const tip = tooltipRef.current;
            if (currentTarget.current === target && tip?.classList.contains('visible') && tip.textContent === muted.current.get(target)) return;
            tooltipRef.current?.classList.remove('visible');
            currentTarget.current = target;

            clearTimeout(showTimer.current);
            showTimer.current = window.setTimeout(() => show(target), SHOW_DELAY);
        };

        const onMouseLeave = (e: MouseEvent) => {
            const related = e.relatedTarget as HTMLElement | null;

            // If moving to a child of the current tooltip target, stay open
            if (currentTarget.current && related && currentTarget.current.contains(related)) return;

            // If leaving to another [title] element, let mouseenter handle it
            if (related?.closest?.('[title]')?.getAttribute('title')) return;

            if (currentTarget.current) {
                clearTimeout(showTimer.current);
                hideTimer.current = window.setTimeout(hide, HIDE_DELAY);
            }
        };

        const onMouseDown = () => {
            clearTimeout(showTimer.current);
            hide();
        };

        const onScroll = () => {
            clearTimeout(showTimer.current);
            hide();
        };

        const onKeyDown = (e: KeyboardEvent) => {
            if (e.key === 'Escape') {
                clearTimeout(showTimer.current);
                hide();
            }
        };

        document.addEventListener('mouseover', onMouseEnter, true);
        document.addEventListener('mouseout', onMouseLeave, true);
        document.addEventListener('mousedown', onMouseDown, true);
        document.addEventListener('scroll', onScroll, true);
        document.addEventListener('keydown', onKeyDown, true);

        return () => {
            document.removeEventListener('mouseover', onMouseEnter, true);
            document.removeEventListener('mouseout', onMouseLeave, true);
            document.removeEventListener('mousedown', onMouseDown, true);
            document.removeEventListener('scroll', onScroll, true);
            document.removeEventListener('keydown', onKeyDown, true);
            clearTimeout(showTimer.current);
            clearTimeout(hideTimer.current);
            hide();
            tip.remove();
        };
    }, []);

    return null; // Renderless component
};

export default GlobalTooltip;
