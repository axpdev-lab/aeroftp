/**
 * Text helpers that read strings as the Rust twins read them, for the TS
 * code that must give the same answer (dedup keys, profile security).
 */

/**
 * What Rust's `str::trim` strips: the Unicode `White_Space` characters at
 * either end (U+0085 included, U+FEFF not), where JS `trim` strips U+FEFF and
 * keeps U+0085. Used wherever TS mirrors a Rust `trim`.
 */
const RUST_WHITE_SPACE = '\\t\\n\\v\\f\\r \\u0085\\u00a0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000';
const RUST_TRIM = new RegExp(`^[${RUST_WHITE_SPACE}]+|[${RUST_WHITE_SPACE}]+$`, 'g');
export const rustTrim = (text: string): string => text.replace(RUST_TRIM, '');

/**
 * What Rust's `to_ascii_lowercase` does: `A` to `Z` lowercased, every other
 * character kept (`É` stays `É`), where JS `toLowerCase` folds all of Unicode.
 */
export const asciiLower = (text: string): string => text.replace(/[A-Z]/g, (c) => c.toLowerCase());
