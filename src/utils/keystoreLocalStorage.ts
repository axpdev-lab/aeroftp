// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { readSystemAutostart, writeSystemAutostart } from './storeAutostart';

/**
 * Whitelist of `localStorage` keys included in a full keystore export.
 *
 * Rationale. Not every key in `window.localStorage` is worth persisting
 * across machines: framework/Vite scratch, transient UI animation
 * flags, debug toggles, and migration markers should reset on import,
 * not be carried forward. This list pins the keys whose value is part
 * of the user's identity on AeroFTP -- preferences they chose, layouts
 * they configured, tabs they had open -- and nothing else.
 *
 * Adding a key here is an explicit decision: backups become slightly
 * larger and any breaking schema change to the value format has to
 * support upgrade-on-import. Removing a key here means previously
 * exported backups still carry it but `applyLocalStorage` will drop
 * it on the import side.
 */
// NOTE: every entry below is the exact key the app actually writes.
// The earlier list carried several wrong names (underscore vs hyphen,
// `aeroftp_` vs `aerofile_` prefix), so collectLocalStorage() never
// matched them and the corresponding state (custom icon library, app
// background, theme) was silently absent from every full keystore,
// resetting on import (issue #214 pt.4b). Keep these byte-identical to
// the constants in the owning components.
export const KEYSTORE_LS_WHITELIST: string[] = [
    // AeroAgent agent mode (Safe / Auto / Extreme) -- security-relevant
    'aeroftp_ai_agent_mode',

    // AeroFile multi-tab state (both dual-panel sides)
    'aerofile_local_tabs',
    'aerofile_local_tabs_2',
    'aerofile_active_tab',
    'aerofile_active_tab_2',
    'aerofile_recent_paths',
    'aerofile_show_sidebar',
    'aerofile_sidebar_mode',
    'aerofile_custom_locations',
    // Places sidebar collapsible-section state (issue #216 follow-up).
    // Defaults: Other Locations expanded, Recent and Tags collapsed.
    'aerofile_places_section_other_expanded',
    'aerofile_places_section_recent_expanded',
    'aerofile_places_section_tags_expanded',

    // Server card UX
    // ('aeroftp-favorite-servers' retired: favourites now live in the per-user
    //  encrypted partition, not this global localStorage key.)
    'aeroftp_myservers_filter',
    'aeroftp_hide_server_username',
    'aeroftp-my-servers-density',

    // IntroHub
    'aeroftp-intro-active-tab',
    'aeroftp-intro-view-mode',
    'aeroftp-discover-category',

    // Appearance: theme + background + lock screen
    'aeroftp-theme',
    'aeroftp-theme-schedule',
    'aeroftp-icon-theme',
    'aeroftp_app_background_pattern',
    'aeroftp_lock_pattern',

    // Custom assets the user authored (icon library + its ordering)
    'aeroftp-custom-icons',
    'aeroftp-custom-icons-sort',

    // Terminal preferences
    'aeroftp-terminal-settings',

    // GitHub commit dialog co-authors
    'github-co-authors',

    // Activity log filters
    'aeroftp_activitylog_filters',
    'aeroftp_activitylog_filter',
    'aeroftp_activitylog_show_cloudsync',
];

/**
 * Synthetic key carrying OS-level "launch on system startup" state in
 * the keystore payload. The setting itself lives outside the WebView
 * (LaunchAgent on macOS, .desktop file on Linux, Registry on Windows or
 * the manifest StartupTask on a Store build), so the regular
 * localStorage whitelist cannot capture it. We piggyback on the
 * `local_storage` map in the keystore envelope: `collectLocalStorage`
 * populates this key from the install's own backend at export time,
 * `applyLocalStorage` translates it back through the same backend at
 * import time and never writes it to `window.localStorage`. Older
 * backups without the key simply leave the OS state untouched on
 * import (issue #214 C3 pt.E1).
 */
const AUTOSTART_KEY = '_aeroftp_system_autostart';

/**
 * Event dispatched on the global `window` once `applyLocalStorage` has
 * finished applying restored values. Reactive hooks that snapshot
 * localStorage once on mount (`useTheme`, `useIconTheme`, App's
 * `appBackgroundId`) listen for this and re-read their key so the
 * imported preferences take effect without a manual refresh
 * (issue #214 C3 pt.E2).
 */
export const KEYSTORE_RESTORED_EVENT = 'aeroftp-localstorage-restored';

/**
 * Collect the whitelisted keys from `window.localStorage` into a plain
 * map suitable for serialisation. Missing keys are simply omitted (the
 * backup format treats absence as "user never set this").
 *
 * Also captures OS-level state that does not live in localStorage but
 * is part of the user's identity on this install (currently: the
 * autostart toggle).
 */
export const collectLocalStorage = async (): Promise<Record<string, string>> => {
    const out: Record<string, string> = {};
    for (const key of KEYSTORE_LS_WHITELIST) {
        try {
            const value = localStorage.getItem(key);
            if (value !== null) out[key] = value;
        } catch {
            // Storage quota or disabled storage: skip silently.
        }
    }
    // OS-level autostart state, read through the backend that owns the
    // current install (manifest StartupTask on MSIX, autostart plugin
    // otherwise) so a Store build never reports the plugin's registry key.
    try {
        const state = await readSystemAutostart();
        if (state) out[AUTOSTART_KEY] = state.enabled ? 'true' : 'false';
    } catch {
        // Backend unavailable (web preview, dev): skip silently.
    }
    return out;
};

/** What {@link applyLocalStorage} restored, and what it could not. */
export interface AppliedLocalStorage {
    /** Keys restored, the autostart toggle included. */
    applied: number;
    /**
     * Why part of the preferences was not restored, or `null` when all of them
     * were. The caller reports it: the import is otherwise announced as a
     * success.
     */
    error: string | null;
}

const describeError = (e: unknown): string => {
    if (e instanceof Error || (typeof DOMException !== 'undefined' && e instanceof DOMException)) {
        const { name, message } = e as Error;
        return name && name !== 'Error' ? `${name}: ${message}` : message;
    }
    return String(e);
};

/**
 * Restore a previously exported localStorage map into the running
 * window. Only keys still on the whitelist are applied; entries from
 * an older backup whose key has since been retired are dropped (the
 * backup remains valid, the user just won't see ghosts of removed
 * features).
 *
 * The synthetic `AUTOSTART_KEY` is intercepted and translated into an
 * OS-level enable/disable call through the install's own backend
 * (StartupTask commands on MSIX, autostart plugin otherwise) instead of
 * being written to `window.localStorage`.
 *
 * After the map has been applied, dispatches `KEYSTORE_RESTORED_EVENT`
 * on `window` so hooks that snapshot localStorage once on mount can
 * re-read their key without requiring the user to refresh the page.
 *
 * Returns the number of keys actually applied (including the autostart
 * toggle if present) and the failure, if any: a full storage quota stops
 * the remaining keys, and a failed autostart change skips only itself.
 * Neither aborts the import, and neither is swallowed.
 */
export const applyLocalStorage = async (
    map: Record<string, string> | undefined | null,
): Promise<AppliedLocalStorage> => {
    if (!map) return { applied: 0, error: null };
    let applied = 0;
    const errors: string[] = [];
    const allowed = new Set(KEYSTORE_LS_WHITELIST);
    // Legacy backups restore their original manual/system appearance rather
    // than leaving a newer machine's schedule in control of the imported theme.
    if ('aeroftp-theme' in map && !('aeroftp-theme-schedule' in map)) {
        try { localStorage.removeItem('aeroftp-theme-schedule'); }
        catch (e) { errors.push(describeError(e)); }
    }
    for (const [key, value] of Object.entries(map)) {
        if (key === AUTOSTART_KEY) {
            try {
                // Same backend selection as the Settings toggle: the
                // StartupTask commands on MSIX, the plugin elsewhere.
                // A portable install skips (null), a failed write throws
                // and is reported without aborting the other keys.
                const wanted = value === 'true';
                const resulting = await writeSystemAutostart(wanted);
                if (resulting === null) continue;
                if (resulting !== wanted) {
                    // The OS refused the change (e.g. DisabledByUser or
                    // DisabledByPolicy on a Store build): report it instead
                    // of counting the toggle as restored.
                    errors.push(
                        `autostart ${wanted ? 'enable' : 'disable'} refused by the OS ` +
                        `(state is now ${resulting ? 'enabled' : 'disabled'})`,
                    );
                } else {
                    applied++;
                }
            } catch (e) {
                // Report it, but keep restoring the other preferences.
                errors.push(describeError(e));
            }
            continue;
        }
        if (!allowed.has(key)) continue;
        try {
            localStorage.setItem(key, value);
            applied++;
        } catch (e) {
            // Quota: stop trying further keys to avoid partial-state churn.
            errors.push(describeError(e));
            break;
        }
    }
    if (applied > 0) {
        try {
            window.dispatchEvent(new CustomEvent(KEYSTORE_RESTORED_EVENT));
            // The custom-icons manager already listens for its own
            // pre-existing event; re-emit it so the library refreshes
            // alongside theme + background.
            window.dispatchEvent(new CustomEvent('aeroftp-custom-icons-changed'));
        } catch {
            // CustomEvent missing in some test environments: ignore.
        }
    }
    return { applied, error: errors.length > 0 ? errors.join('; ') : null };
};
