/**
 * The source path a remote Paste hands to `provider_server_copy`.
 *
 * On S3, Swift and Azure a folder and an object can share a name (`docs` and
 * `docs/...`), and the backend copies the object when the path has no
 * trailing slash. A folder row is sent with its slash, which there names the
 * folder (#1633). Inside a crypt overlay the path is mapped by the overlay, so
 * it is left as it is.
 */
const SLASH_NAMES_A_FOLDER = new Set(['s3', 'swift', 'azure']);

export function serverCopySource(
  path: string,
  isDir: boolean,
  protocol: string | null | undefined,
  cryptOverlayActive: boolean,
): string {
  if (!isDir || !protocol || !SLASH_NAMES_A_FOLDER.has(protocol) || cryptOverlayActive) return path;
  const trimmed = path.replace(/\/+$/, '');
  return trimmed === '' ? path : `${trimmed}/`;
}

/**
 * Whether `error` is the backend's own Stop of a server copy
 * (`stopped_copy_message` in `providers/server_copy_progress.rs`, always
 * "Copy of <from> stopped..."). The error decides, not whether a Stop came
 * during the paste: a Stop pressed while another copy fails for its own
 * reason must not relabel that failure as a stop.
 */
export function isServerCopyStoppedError(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error);
  return /^Copy of .+ stopped\b/s.test(message);
}

// Server copies whose `start` event arrived. From then on the copy's own
// lifecycle events write and close its Activity Log entry
// (useTransferEvents), so the paste that ran it reports the outcome as a toast
// only. A copy refused before its start (target pin, crypt guard, not
// connected) has no entry yet, and the paste logs it.
//
// The command's answer and its events reach the webview by different ways,
// with no order between them: whichever of the two sides comes first owns the
// entry, and the other one finds that out. Bounded for ids the other side
// never asks about: past 200 ids, only the latest 100 stay.
const loggedServerCopies = new Set<string>();
const settledServerCopies = new Set<string>();

function remember(ids: Set<string>, id: string): void {
  ids.add(id);
  if (ids.size > 200) {
    for (const old of [...ids].slice(0, ids.size - 100)) ids.delete(old);
  }
}

/** Claim `transferId`'s Activity Log entry for its lifecycle events. False
 *  when the paste already reported the end of that copy: a `start` this late
 *  opens neither an entry nor a card. */
export function noteServerCopyLogOwner(transferId: string): boolean {
  if (settledServerCopies.has(transferId)) return false;
  remember(loggedServerCopies, transferId);
  return true;
}

/** Whether `transferId`'s lifecycle events own its Activity Log entry. The
 *  paste asks once, when the copy has ended; from then on the copy is settled,
 *  and when no `start` had arrived the entry is the paste's to write. */
export function takeServerCopyLogOwner(transferId: string): boolean {
  remember(settledServerCopies, transferId);
  return loggedServerCopies.delete(transferId);
}
