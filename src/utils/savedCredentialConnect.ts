// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { isFourSharedProvider, isOAuthProvider, usesProviderApi, type ConnectionParams, type ProviderType, type SavedProfileTarget, type ServerProfile } from '../types';
import { isFilenDesktopBridge } from './filenDesktopBridge';

/**
 * Whether a connect from a saved profile leaves the profile's password in
 * Rust: the page sends `use_saved_credential` with the profile id and no
 * password, and `provider_connect` reads it from the vault. Every connect
 * from a saved profile asks this one rule, so the page reads the password in
 * exactly the cases listed here as `false`, each for a reason of its own:
 */
export const savedPasswordStaysInRust = (protocol: ProviderType | undefined, providerId?: string | null): boolean => {
  // No protocol goes to `connect_ftp`, which takes no profile id.
  if (!protocol || !usesProviderApi(protocol)) return false;
  // An OAuth or 4shared account has no password: its token is already in Rust.
  if (isOAuthProvider(protocol) || isFourSharedProvider(protocol)) return false;
  // GitHub blanks the password on purpose in its authorize and app modes, so
  // that the backend injects the token it holds: a saved one must not replace it.
  if (protocol === 'github') return false;
  // InfiniCloud's discovery and quota calls send the password themselves.
  if (providerId === 'infinicloud') return false;
  // A Filen Desktop bridge gets admin/admin from the page when it is blank.
  if (isFilenDesktopBridge(providerId ?? undefined)) return false;
  // The MEGAcmd WebDAV bridge is a local, anonymous endpoint.
  if (providerId === 'megacmd-webdav') return false;
  return true;
};

/** Where `profile` points, copied as it is saved (`SavedProfileTarget`). */
export const savedProfileTarget = (
  profile: Pick<ServerProfile, 'protocol' | 'providerId' | 'host' | 'port' | 'username' | 'options'>,
): SavedProfileTarget => ({
  protocol: profile.protocol ?? null,
  providerId: profile.providerId ?? null,
  host: profile.host ?? null,
  port: profile.port ?? null,
  username: profile.username ?? null,
  endpoint: profile.options?.endpoint ?? null,
});

/**
 * The params of a connect from `profile` that say who holds its password. The
 * flag and the target go together: Rust refuses a saved password asked for
 * without one.
 */
export const savedCredentialOf = (
  profile: Parameters<typeof savedProfileTarget>[0],
  staysInRust: boolean,
): Pick<ConnectionParams, 'useSavedCredential' | 'profileTarget'> => staysInRust
  ? { useSavedCredential: true, profileTarget: savedProfileTarget(profile) }
  : { useSavedCredential: false };
