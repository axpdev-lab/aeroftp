// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { canonicalPresetId } from '../providers/connectionManifest';
import { s3ProviderForHost } from '../providers/s3HostMap';
import { normalizeHost } from './storageDedup';

/** What the connected place says about versions (Rust `VersionsKept`). */
export type VersionsKept = 'yes' | 'notEnabled' | 'notSupported' | 'unknown';

export const versionsOffered = (kept: VersionsKept): boolean => kept === 'yes' || kept === 'unknown';

export interface DeleteNotice {
  key: 'dialog.deletePermanentNoVersioning' | 'dialog.deletePermanentNoVersions' | 'dialog.deletePermanentNoTrash' | 'dialog.deleteToDosyaTrash';
  params?: Record<string, string>;
  permanent: boolean;
}

// Verified live: what these gateways delete lands in the Dosya trash.
const DOSYA_GATEWAYS = new Set(['dosya-s3', 'dosya-sftp']);

// Gateways of services that have, or may have, a trash of their own: whether a
// delete lands there was not checked, so nothing is claimed.
const MAY_HAVE_OWN_TRASH = new Set([
  'filen-desktop-s3', 'filelu-s3', 'quotaless-s3', 's3drive', 'filelu-ftp', 'filelu-ftps', 'drivehq',
  // Its buckets keep deleted objects for a while (soft delete), outside the S3 API.
  'google-cloud-storage',
]);

// The same services by the domain of their FTP and SSH servers. The S3 ones
// are in the shared host table.
const FILE_SERVER_DOMAINS: ReadonlyArray<readonly [domain: string, preset: string]> = [
  ['dosya.dev', 'dosya-sftp'], ['filelu.com', 'filelu-ftps'], ['drivehq.com', 'drivehq'],
];

/** The preset of the service at `server` (a host, `host:port` or a URL): a
 *  profile typed by hand has no preset id, or that of a generic one. */
const presetOfServer = (protocol: string | null | undefined, server: string | null | undefined): string | undefined => {
  const host = normalizeHost(server ?? undefined).replace(/:\d+$/, '');
  if (!host) return undefined;
  if (protocol === 's3') return s3ProviderForHost(host);
  return FILE_SERVER_DOMAINS.find(([domain]) => host === domain || host.endsWith(`.${domain}`))?.[1];
};

/**
 * What the delete confirmation says about getting the item back. Null when
 * that is not known: a delete is called permanent only when it is.
 */
export const deleteNotice = (
  protocol: string | null | undefined,
  providerId: string | null | undefined,
  versionsKept: VersionsKept,
  /** Where the connection goes: the S3 endpoint, else the server. */
  server?: string | null,
): DeleteNotice | null => {
  const preset = canonicalPresetId(providerId) ?? '';
  const service = [preset, presetOfServer(protocol, server) ?? ''];
  if (service.some(id => DOSYA_GATEWAYS.has(id))) return { key: 'dialog.deleteToDosyaTrash', permanent: false };
  if (service.some(id => MAY_HAVE_OWN_TRASH.has(id))) return null;
  switch (protocol) {
    case 's3':
      // Azure rides on the s3 key and has its own soft delete.
      if (preset === 'azure') return null;
      if (versionsKept === 'notEnabled') return { key: 'dialog.deletePermanentNoVersioning', permanent: true };
      if (versionsKept === 'notSupported') return { key: 'dialog.deletePermanentNoVersions', permanent: true };
      return null;
    case 'ftp':
    case 'ftps':
    case 'sftp':
    case 'scp':
      return { key: 'dialog.deletePermanentNoTrash', params: { protocol: protocol.toUpperCase() }, permanent: true };
    default:
      return null;
  }
};
