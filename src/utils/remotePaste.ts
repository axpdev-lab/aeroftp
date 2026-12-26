// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/** What Paste has to know about the live session and the clipboard. */
export interface RemotePasteContext {
  protocol: string | null | undefined;
  clipboard: { isRemote: boolean; operation: 'copy' | 'cut' } | null;
  /** Write mode the open repository reported (GitHub, GitLab). */
  repoWriteMode?: string | null;
  /** The panel shows an open vault, not the server. */
  inVault?: boolean;
}

/** Services that keep one item per content, so a copy on the same server makes
 *  no second one. */
const KEEPS_ONE_ITEM_PER_CONTENT = new Set([
  // Answers "duplicate" to the same bytes: nothing new in the same folder, the
  // old name in another album (seen on a live server).
  'immich',
  // Not tried: another photo library, left as it was.
  'googlephotos',
]);

/**
 * Whether Paste into the remote panel can work. A server that cannot copy by
 * itself is not refused: the copy then passes through this computer. This is
 * the only place that names services, each with its reason.
 */
export function canPasteOnRemote({ protocol, clipboard, repoWriteMode, inVault }: RemotePasteContext): boolean {
  if (!clipboard) return false;
  if (inVault) return true;
  // An AeroShare drive is a read-only replica of somebody else's folder.
  if (protocol === 'peer') return false;
  // The session's own answer: the token cannot push to this repository.
  if (repoWriteMode === 'readonly') return false;
  return !(clipboard.isRemote && clipboard.operation === 'copy' && KEEPS_ONE_ITEM_PER_CONTENT.has(protocol ?? ''));
}
