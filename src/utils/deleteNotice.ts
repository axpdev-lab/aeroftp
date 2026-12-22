// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { canonicalPresetId } from '../providers/connectionManifest';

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

/**
 * What the delete confirmation says about getting the item back. Null when
 * that is not known: a delete is called permanent only when it is.
 */
export const deleteNotice = (
  protocol: string | null | undefined,
  providerId: string | null | undefined,
  versionsKept: VersionsKept,
): DeleteNotice | null => {
  const preset = canonicalPresetId(providerId) ?? '';
  if (DOSYA_GATEWAYS.has(preset)) return { key: 'dialog.deleteToDosyaTrash', permanent: false };
  if (MAY_HAVE_OWN_TRASH.has(preset)) return null;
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
