import { expandUsernameInPath } from './usernameTemplate';
import type { ServerProfile } from '../types';
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
// SPDX-License-Identifier: GPL-3.0-or-later
//
// CWP-20B (navigate-out scope): plaintext-absolute scope predicate shared by
// the path-bar badge and (later) the transfer routing, so the two can never
// diverge. Both `scope` (binding.remoteScope) and `displayPath`
// (currentRemoteDisplayPath = the backend's decode_path of pwd) are
// plaintext-absolute, which is the only sound comparison (current_path is
// ciphertext). FAIL-CLOSED: returns true ("inside / encrypted") unless we are
// CONFIDENTLY outside, so a normalization mismatch can only cause a visible
// decrypt error, never silent plaintext exposure.
// Spec: docs/dev/roadmap/APPENDIX-CRYPTO-WRAPPER-PROFILES/tasks/CWP-20B-navigate-out-scope.md
//
// Lifted out of App.tsx so the scope resolution below can be pinned by a test:
// the badge reads it on every render and the difference between "no anchor" and
// "the anchor is the whole remote" is not observable from the rendered tree.

import { isLoginRelativeScope, loginRelativeForm, normalizeRemotePath } from './overlayScope';
import { profileStartAndScope } from './legacyStartFolder';

export { isLoginRelativeScope };

// Match the backend anchor exactly, including literal leading/trailing spaces.
export const normCryptScope = (s?: string | null): string => normalizeRemotePath(s || '');

/**
 * The Remote Path a connect lands on, as given: `/docs ` is its own folder.
 * Its slashes are normalized as in `normCryptScope`, but not its spaces: the
 * anchor's trim would land on another folder. Empty or `/` is the on-wire
 * root ('').
 */
export const normLandingPath = (s?: string | null): string => normCryptScope(s);

/**
 * A login-relative path placed under the login folder the session reported
 * (`provider_login_folder`), as the backend places it; any other path, or no
 * login folder, comes back as given.
 */
export const placeUnderLoginFolder = (path: string | null | undefined, loginFolder: string | null | undefined): string | null => {
  if (!path || !loginFolder || !isLoginRelativeScope(path)) return path ?? null;
  const segments = path === '~' ? [] : path.slice(2).split('/');
  // A `..` would leave the login folder: left unplaced, so it anchors nothing.
  if (segments.includes('..')) return path;
  // `.` and empty segments name the same folder, written as the server lists it.
  const rest = segments.filter((segment) => segment !== '' && segment !== '.').join('/');
  const base = loginFolder.replace(/\/+$/, '');
  return rest ? `${base}/${rest}` : base || '/';
};

/** The live session's spelling of an absolute path (`provider_place_path`). */
export type PlacePath = (path: string) => Promise<string>;

/**
 * `path` as the live session spells it. On WebDAV with a files root found at
 * connect the panel lists `<root>Vault` for a `/Vault` the profile names, and
 * a comparison of the two spellings read the encrypted folder as another
 * folder. The whole account (`''`, `/`), a relative or `~` path, and a path
 * the session cannot place come back as given.
 */
export const placeRemotePath = async (path: string | null | undefined, place: PlacePath): Promise<string | null> => {
  if (!path || !path.startsWith('/')) return path ?? null;
  // Tidied first (`//`, `.`), as the backend reads a path before it places it:
  // a root spelled with a doubled slash is the root, never a folder below it.
  const tidy = normCryptScope(path);
  if (!tidy) return path;
  return place(tidy).catch(() => path);
};

/**
 * A binding's scope as the app can read it before the session resolves it:
 * a login-relative scope reads as '' (the whole remote), so every path counts
 * as inside until the applied anchor replaces it (fail closed).
 */
export const knownCryptScope = (s?: string | null): string =>
  isLoginRelativeScope(s) ? '' : normCryptScope(s);

/**
 * `path` with every `{username}` replaced by the user name exactly as saved,
 * spaces included, as the connect sends it and the backend's `profile_root`
 * inserts it. The text goes in literally (`$&` is no pattern, and a user
 * name that reads `{username}` is not expanded again). A blank user name
 * leaves the placeholder, never an empty folder name.
 */
export const resolveUsernameTemplate = (
  path: string | null | undefined,
  username: string | null | undefined,
): string | null => {
  if (!path) return null;
  return expandUsernameInPath(path, username);
};

/**
 * The connect always opens on the Remote Path. An empty Overlays Path means
 * that folder is the encrypted one, so the opening is already inside it.
 * A Remote Path that is the account root, or any folder above the island,
 * opens outside it: plaintext listing, no decrypt pass until the user enters
 * the island.
 */
export const connectLandsOutsideOverlay = (
  remotePath?: string | null,
  overlayPath?: string | null,
): boolean => {
  const island = normCryptScope(overlayPath);
  if (!island) return false;
  // An island under the login folder compares only with a landing under it,
  // and a landing under it that the session could not place compares with no
  // absolute island: where it stands is known once connected, so the connect
  // unlocks and the backend anchors it (fail closed).
  if (isLoginRelativeScope(overlayPath) !== isLoginRelativeScope(remotePath)) return false;
  // The folder the connect opens, read as navigation reads it: `/Crypt ` is
  // another folder than an island at `/Crypt`, and opens outside it.
  const landing = normLandingPath(remotePath);
  if (!landing) return true;
  if (landing === island || landing.startsWith(island + '/')) return false;
  return true;
};

export const shouldAutoUnlockOverlayOnConnect = (
  hint: { opensOutside: boolean } | null | undefined,
): boolean => !hint?.opensOutside;

export const isWithinCryptScope = (
  scope: string | undefined | null,
  displayPath: string | null | undefined,
): boolean => {
  const s = normCryptScope(scope);
  if (s === '') return true; // whole-remote scope (== legacy anchored session)
  if (displayPath == null) return true; // unknown path => fail closed
  const p = normLandingPath(displayPath);
  return p === s || p.startsWith(s + '/');
};

/**
 * The anchor the active tab is bound to, whatever the vault's lock state.
 *
 * `cryptOverlay` holds the live vault and is cleared when the overlay locks, so
 * reading the scope from it alone made a locked tab fall back to '' — which
 * `isWithinCryptScope` reads as "the whole remote is the anchor". Every folder
 * then looked in-scope and the path bar kept offering the grey crypt toggle in
 * plaintext territory instead of the 'Overlays Path' jump. `cryptOverlayScope`
 * is the same value kept across the lock, exactly like `cryptOverlayKind`.
 */
export const resolveBoundCryptScope = (
  session: { cryptOverlay?: { remoteScope?: string } | null; cryptOverlayScope?: string | null } | null | undefined,
): string => normCryptScope(session?.cryptOverlay?.remoteScope ?? session?.cryptOverlayScope ?? '');

/**
 * The folder a profile's overlay is bound to: its Overlays Path, or its
 * Remote Path when the binding names none, with the `{username}` template
 * resolved and the hosted Nextcloud WebDAV root read as the root, by the rule
 * the start folder is read with (`profileStartAndScope`). The one place that
 * fallback lives, so the anchor, the badge and restored transfers read the
 * same folder. On SFTP, SCP, FTP and FTPS a relative folder opens under the
 * login folder, so it comes back as `~/...`: read as `/docs`, the anchor was a
 * folder the session never opened.
 */
export const profileOverlayScope = (
  profile: Pick<ServerProfile, 'aeroCryptOverlay' | 'initialPath' | 'username' | 'protocol' | 'providerId'> & Partial<Pick<ServerProfile, 'host'>>,
): string => loginRelativeForm(profileStartAndScope(profile).scope, profile.protocol);

/** A restored path outside the encrypted island is ordinary plaintext. Unknown
 * relative paths fail closed; the persisted absolute remote path retains the
 * plaintext anchor even when its encrypted tail is opaque. A scope under the
 * login folder is placed where the live session reports it (`loginFolder`,
 * from `provider_login_folder`): the backend compares the active overlay's
 * absolute anchor, so the unplaced `~/docs` refused every restored retry.
 * Without a login folder it reads as the whole remote (fail closed). The
 * scope is then spelled as the session spells it (`place`), as the restored
 * path is, so `/Vault` and `<root>Vault` read as one folder.
 */
export const restoredTransferCryptScope = async (
  profile: Pick<ServerProfile, 'aeroCryptOverlay' | 'initialPath' | 'username' | 'protocol' | 'providerId'>,
  loginFolder: string | null | undefined,
  place: PlacePath,
): Promise<string | undefined> => profile.aeroCryptOverlay?.enabled
  ? knownCryptScope(await placeRemotePath(placeUnderLoginFolder(profileOverlayScope(profile), loginFolder), place))
  : undefined;

/** Whether a restored transfer of `remotePath` goes through the overlay, read
 * against `scope` ([`restoredTransferCryptScope`]) with the path spelled as the
 * session spells it. */
export const restoredTransferRequiresOverlay = async (
  profile: Pick<ServerProfile, 'aeroCryptOverlay'>,
  remotePath: string | null | undefined,
  scope: string | undefined,
  place: PlacePath,
): Promise<boolean> => {
  if (!profile.aeroCryptOverlay?.enabled) return false;
  if (!remotePath?.startsWith('/')) return true;
  return isWithinCryptScope(scope, await placeRemotePath(remotePath, place));
};
