// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The account stamp of the last login of each saved profile whose password
 * stays in Rust (`use_saved_credential`): `provider_connect` answers it, equal
 * for two logins with the same secrets and different otherwise. The page no
 * longer holds such a profile's password, so a queued write tells "the same
 * profile, logged in again after its saved password was changed" from "the
 * same account" by this stamp. The live tab's login is always its profile's
 * last one: switching back to a tab logs in again.
 */
const stamps = new Map<string, string>();

/** The stamp of `profileId`'s last login, `''` with no profile or none yet.
 *  A connection whose password the page holds (`credentialStaysInRust`
 *  false) gets `''`: its password is compared directly, and a saved login
 *  of the same profile in between must not lend it a stamp it never had. */
export function savedAccountStamp(profileId: string | null | undefined, credentialStaysInRust?: boolean): string {
  if (credentialStaysInRust === false) return '';
  return profileId ? stamps.get(profileId) ?? '' : '';
}

/** Records what a `provider_connect` that asked for its profile's saved
 *  password answered. Any other connect is left out: the page compares its
 *  password itself. */
export function noteSavedAccountStamp(params: Record<string, unknown>, answer: unknown): void {
  if (params.use_saved_credential !== true || typeof params.profile_id !== 'string' || !params.profile_id) return;
  const stamp = typeof answer === 'object' && answer !== null ? (answer as { account_stamp?: unknown }).account_stamp : undefined;
  stamps.set(params.profile_id, typeof stamp === 'string' ? stamp : '');
}
