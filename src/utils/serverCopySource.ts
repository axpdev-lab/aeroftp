/**
 * The source path a remote Paste hands to `provider_server_copy`.
 *
 * On S3 a folder and an object can share a name (`docs` and `docs/...`), and
 * the backend copies the object when the path has no trailing slash. A folder
 * row is sent with its slash, which on S3 names the folder (#1633). Inside a
 * crypt overlay the path is mapped by the overlay, so it is left as it is.
 */
export function serverCopySource(
  path: string,
  isDir: boolean,
  protocol: string | null | undefined,
  cryptOverlayActive: boolean,
): string {
  if (!isDir || protocol !== 's3' || cryptOverlayActive) return path;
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
