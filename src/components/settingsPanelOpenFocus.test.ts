// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it, vi } from 'vitest';

/**
 * The "app keys missing" notice opens Settings on a provider, whose first field
 * takes the focus. The panel then moved it to its own menu. The panel is too
 * large to mount for one rule, so like settingsPanelEscape.test.ts this runs
 * the part of its source that places the focus.
 */
const openFocus = (): string => {
    const src = readFileSync(resolve(process.cwd(), 'src/components/SettingsPanel.tsx'), 'utf8');
    const end = src.indexOf('sidebarButtonRefs.current[activeIndex]?.focus();');
    const start = src.lastIndexOf('window.setTimeout(() => {', end);
    expect(start).toBeGreaterThan(-1);
    return src.slice(start + 'window.setTimeout(() => {'.length, src.indexOf('}, 0);', end));
};

const open = (focusInPanel: boolean) => {
    const focus = vi.fn();
    const scope = {
        panelRef: { current: { contains: () => focusInPanel } },
        document: { activeElement: {} },
        tabs: [{ id: 'general' }, { id: 'cloudproviders' }],
        activeTab: 'cloudproviders',
        sidebarButtonRefs: { current: [null, { focus }] },
    };
    new Function('scope', `with (scope) { ${openFocus()} }`)(scope);
    return focus;
};

describe('the focus when Settings opens', () => {
    it('goes to the menu entry of the open tab', () => {
        expect(open(false)).toHaveBeenCalledTimes(1);
    });

    it('stays in a field of the panel that already has it', () => {
        expect(open(true)).not.toHaveBeenCalled();
    });
});
