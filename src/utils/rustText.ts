/**
 * Text helpers that read strings as the Rust twins read them, for the TS
 * code that must give the same answer (dedup keys, profile security).
 */

/**
 * What Rust's `str::trim` strips: the Unicode `White_Space` characters at
 * either end (U+0085 included, U+FEFF not), where JS `trim` strips U+FEFF and
 * keeps U+0085. Used wherever TS mirrors a Rust `trim`.
 */
const RUST_WHITE_SPACE = new Set([
    0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x20, 0x85, 0xa0, 0x1680,
    0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200a,
    0x2028, 0x2029, 0x202f, 0x205f, 0x3000,
]);
/** Scans inward from each end, so a long run inside the text costs nothing. */
export const rustTrim = (text: string): string => {
    let start = 0;
    let end = text.length;
    while (start < end && RUST_WHITE_SPACE.has(text.charCodeAt(start))) start++;
    while (end > start && RUST_WHITE_SPACE.has(text.charCodeAt(end - 1))) end--;
    return text.slice(start, end);
};

/**
 * What Rust's `to_ascii_lowercase` does: `A` to `Z` lowercased, every other
 * character kept (`É` stays `É`), where JS `toLowerCase` folds all of Unicode.
 */
export const asciiLower = (text: string): string => text.replace(/[A-Z]/g, (c) => c.toLowerCase());
