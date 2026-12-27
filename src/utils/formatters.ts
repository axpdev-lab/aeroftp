// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Utility formatting functions
 */

/**
 * Format bytes to human-readable string.
 *
 * Covers up to EB and clamps the unit index so a value at or above the
 * largest unit never renders "X undefined" (parseHumanSize accepts a PB
 * suffix for the manual total-storage override, so PB/EB inputs reach
 * here).
 */
export const formatBytes = (bytes: number | null): string => {
    if (bytes === null || bytes === 0) return '0 B';
    // Guard non-finite / negative inputs (e.g. a malformed server-reported size
    // reaching speed/ETA math) so the display never shows "NaN B" / "Infinity EB".
    if (!Number.isFinite(bytes) || bytes < 0) return '0 B';
    const k = 1024;
    const sizes = ['B', 'KB', 'MB', 'GB', 'TB', 'PB', 'EB'];
    const i = Math.min(
        Math.floor(Math.log(bytes) / Math.log(k)),
        sizes.length - 1,
    );
    return `${parseFloat((bytes / Math.pow(k, i)).toFixed(1))} ${sizes[i]}`;
};

/**
 * Parse a human-readable size string into bytes.
 *
 * Accepts plain integers ("1073741824"), decimal values with a unit
 * ("10 GB", "1.5tb", "512MiB"), case-insensitively and with optional
 * whitespace. Both decimal (KB/MB/GB/TB) and binary (KiB/MiB/GiB/TiB)
 * suffixes are treated as powers of 1024, matching `formatBytes`. Returns
 * null for empty or unparseable input so callers can clear the field.
 * Used by the optional "Total storage (manual)" profile override.
 */
export const parseHumanSize = (input: string | null | undefined): number | null => {
    if (input == null) return null;
    const s = String(input).trim();
    if (!s) return null;
    const m = s.match(/^([0-9]+(?:[.,][0-9]+)?)\s*([a-zA-Z]*)$/);
    if (!m) return null;
    const value = parseFloat(m[1].replace(',', '.'));
    if (!Number.isFinite(value) || value < 0) return null;
    const unit = m[2].toLowerCase().replace(/i?b$/, '');
    const pow: Record<string, number> = { '': 0, k: 1, m: 2, g: 3, t: 4, p: 5 };
    const exp = pow[unit];
    if (exp === undefined) return null;
    const bytes = Math.round(value * Math.pow(1024, exp));
    return Number.isSafeInteger(bytes) ? bytes : null;
};

/**
 * Format bytes for display: returns em-dash for zero (vault/archive/crypto panels)
 */
export const formatSize = (bytes: number): string => {
    if (bytes === 0) return '\u2014';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let i = 0;
    let size = bytes;
    while (size >= 1024 && i < units.length - 1) { size /= 1024; i++; }
    return `${size.toFixed(i > 0 ? 1 : 0)} ${units[i]}`;
};

/**
 * Format transfer speed
 */
export const formatSpeed = (bps: number): string => formatBytes(bps) + '/s';

/**
 * Format estimated time remaining
 */
export const formatETA = (seconds: number): string => {
    if (!Number.isFinite(seconds) || seconds < 0) return '0s';
    if (seconds < 60) return `${Math.round(seconds)}s`;
    if (seconds < 3600) return `${Math.round(seconds / 60)}m`;
    return `${Math.round(seconds / 3600)}h`;
};

/**
 * Format date string using browser locale (Intl.DateTimeFormat)
 * Automatically adapts to user's language/region settings
 * Input formats:
 *   - ISO: "2025-12-17 00:36" or "2025-12-17 00:36:45"
 *   - FTP Unix: "Feb 3 01:34" or "Dec 14 2024"
 *   - DOS: "02-03-25 01:34"
 *   - Date object
 * Output: locale-formatted date like "17 dic 2025, 00:36" (IT) or "Dec 17, 2025, 12:36 AM" (US)
 */
/**
 * The app's chosen UI locale, for any user-facing date or number formatting so
 * it follows the selected language, not the OS locale: switching the app to
 * English must render dates in English too (e.g. "Jul" not "lug"). The i18n
 * provider keeps `<html lang>` in sync with the selected language, so it is the
 * live source; falls back to the browser locale before it is set (first paint).
 */
export const getUiLocale = (): string =>
    (typeof document !== 'undefined' && document.documentElement.lang) || navigator.language;

export const formatDate = (dateStr: string | Date | null): string => {
    if (!dateStr) return '';

    let date: Date;

    if (dateStr instanceof Date) {
        date = dateStr;
    } else {
        const str = dateStr.trim();

        // 1. Try ISO format: "YYYY-MM-DD HH:MM:SS", "YYYY-MM-DDTHH:MM:SS",
        //    with optional fractional seconds and timezone suffix.
        //    Timestamps with 'Z' or '+00:00' are UTC (remote: MLSD/SFTP/cloud APIs)
        //   : use Date.UTC() so Intl.DateTimeFormat converts to local timezone.
        //    Without timezone suffix = already local time (from get_local_files).
        const isoMatch = str.match(/^(\d{4})-(\d{2})-(\d{2})[T\s](\d{2}):(\d{2})(?::(\d{2}))?(?:\.\d+)?(Z|[+-]\d{2}:\d{2})?$/);
        if (isoMatch) {
            const [, year, month, day, hour, minute, second, tz] = isoMatch;
            const y = parseInt(year), mo = parseInt(month) - 1, d = parseInt(day);
            const h = parseInt(hour), mi = parseInt(minute), s = parseInt(second || '0');
            if (tz === 'Z' || tz === '+00:00') {
                date = new Date(Date.UTC(y, mo, d, h, mi, s));
            } else if (tz) {
                // Non-zero offset: parse and apply
                const sign = tz.startsWith('-') ? -1 : 1;
                const [oh, om] = tz.slice(1).split(':').map(Number);
                const offsetMs = sign * (oh * 60 + om) * 60000;
                date = new Date(Date.UTC(y, mo, d, h, mi, s) - offsetMs);
            } else {
                date = new Date(y, mo, d, h, mi, s);
            }
        }
        // 2. Try RFC 2822 format: "Sat, 14 Mar 2026 21:38:50 GMT" (WebDAV/Azure/HTTP)
        // These are always UTC (GMT). Use Date.UTC() for correct local display.
        else if (/^[A-Za-z]{3},\s/.test(str)) {
            const rfc2822 = new Date(str);
            if (!isNaN(rfc2822.getTime())) {
                date = rfc2822; // JS Date() correctly parses RFC 2822 with timezone
            } else {
                return str;
            }
        }
        // 3. Try FTP Unix format: "Feb 3 01:34" or "Dec 14 2024"
        else {
            const months: Record<string, number> = {
                Jan: 0, Feb: 1, Mar: 2, Apr: 3, May: 4, Jun: 5,
                Jul: 6, Aug: 7, Sep: 8, Oct: 9, Nov: 10, Dec: 11
            };
            const ftpMatch = str.match(/^([A-Za-z]{3})\s+(\d{1,2})\s+(\d{2}:\d{2}|\d{4})$/);
            if (ftpMatch) {
                const [, monthStr, dayStr, timeOrYear] = ftpMatch;
                const monthIndex = months[monthStr];
                const day = parseInt(dayStr);
                const currentYear = new Date().getFullYear();

                if (timeOrYear.includes(':')) {
                    // Format: "Feb 3 01:34" - current year assumed
                    const [hour, minute] = timeOrYear.split(':').map(Number);
                    date = new Date(currentYear, monthIndex, day, hour, minute);
                } else {
                    // Format: "Dec 14 2024" - year specified, time unknown
                    const year = parseInt(timeOrYear);
                    date = new Date(year, monthIndex, day, 0, 0);
                }
            } else {
                // Unable to parse - return original string
                return str;
            }
        }
    }

    if (isNaN(date.getTime())) return String(dateStr);

    // User-selectable date format (Settings > General). The pref is mirrored to
    // `<html data-date-format>` app-wide (see App.tsx), so this plain function can
    // read it without React state. Default 'localized' keeps the Intl path.
    const fmt = (typeof document !== 'undefined' && document.documentElement.dataset.dateFormat) || 'localized';

    if (fmt === 'iso' || fmt === 'dmy' || fmt === 'mdy') {
        const p = (n: number) => String(n).padStart(2, '0');
        const Y = date.getFullYear();
        const M = p(date.getMonth() + 1);
        const D = p(date.getDate());
        const h = p(date.getHours());
        const mi = p(date.getMinutes());
        const s = p(date.getSeconds());
        if (fmt === 'iso') return `${Y}-${M}-${D} ${h}:${mi}:${s}`;
        if (fmt === 'dmy') return `${D}/${M}/${Y} ${h}:${mi}:${s}`;
        return `${M}/${D}/${Y} ${h}:${mi}:${s}`; // mdy
    }

    return new Intl.DateTimeFormat(getUiLocale(), {
        day: '2-digit',
        month: 'short',
        year: 'numeric',
        hour: '2-digit',
        minute: '2-digit',
        hour12: false
    }).format(date);
};

/** Elapsed time as hh:mm:ss, always with the hours. */
export function formatClock(ms: number): string {
    const total = Math.max(0, Math.floor(ms / 1000));
    return [Math.floor(total / 3600), Math.floor(total / 60) % 60, total % 60]
        .map(part => String(part).padStart(2, '0'))
        .join(':');
}
