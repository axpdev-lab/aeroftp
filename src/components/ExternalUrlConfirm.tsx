// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { useEffect, useRef, useState } from 'react';
import { AlertTriangle, Link2, X } from 'lucide-react';
import { useTranslation } from '../i18n';
import { useGuardedClose } from '../hooks/useGuardedClose';
import { useDraggableModal } from '../hooks/useDraggableModal';
import { useModalFocusTrap } from '../hooks/useModalFocusTrap';
import { connectionProtocol } from '../providers/connectionManifest';
import { PROFILES_CHANGED_EVENT } from '../utils/serverProfileStore';
import { launchEntryToOpen, launchFolderToOpen, launchPathShown, launchS3Location, launchS3RegionConflict } from '../utils/launchUrlProfile';
import type { OpenRequest } from '../types';

/** The user's answer to the confirmation. `profileId` is the saved profile
 *  matched in `enqueueExternalUrlConfirm` BEFORE this dialog opened (null
 *  when the link matches none); the dialog never picks one itself.
 *  `password` and `username` are what the connect will use for an unmatched
 *  link: the password is only what the user typed here (blank stays blank),
 *  the username is the one typed here or the link's own. Nothing here is
 *  saved. */
export interface ExternalUrlConfirmAnswer {
  profileId: string | null;
  /** The start folder the matched profile opened on when the dialog showed
   *  it (null when none matched): the caller refuses the link if the fresh
   *  profile names another one. */
  profileStart: string | null;
  /** The folder the dialog showed as the destination path, the one the
   *  launch opens: on the fresh connection's start and in an already open
   *  tab alike, so consent never covers a folder other than the one shown. */
  folder: string;
  /** The last segment of a link path that ends without a slash, shown as
   *  part of the path: the launch enters it in `folder` when it is a folder
   *  and selects it when it is a file (null when the link names a folder). */
  entry: string | null;
  /** For an S3 link, the signing region the dialog showed (null for any
   *  other protocol): the caller refuses the link if the fresh profile now
   *  resolves another one, and reuses only a session that signs with it. */
  s3SigningRegion: string | null;
  /** The endpoint the matched profile supplies for a link that names none,
   *  as the dialog showed it (null otherwise): the caller refuses the link
   *  if the fresh profile now names another one. */
  profileEndpoint: string | null;
  password: string;
  username: string;
}

export interface ExternalUrlConfirmProps {
  /** The launch request as the backend parsed it. The dialog only displays
   *  it: it never re-parses the URL through the trusted commands
   *  (`parse_launch_url` / `open_launch_url`). */
  request: OpenRequest;
  /** Name of the saved profile the link matches exactly
   *  (`savedProfileMatchesLaunch`), when one does. Profile metadata only:
   *  no secret is read to show it. */
  matchedProfileName?: string | null;
  /** Id of that same matched profile, determined before the dialog opened.
   *  Carried back in the answer so the caller can reuse only this profile. */
  matchedProfileId?: string | null;
  /** The folder that matched profile opens on, shown when the link names
   *  none and carried back in the answer. */
  matchedProfileStart?: string | null;
  /** For an S3 link, the signing region the connect will use, resolved by
   *  the caller with `launchS3Location` over the matched profile. Absent, the
   *  dialog resolves it the same way over the link alone (no profile). */
  s3SigningRegion?: string | null;
  /** The endpoint the matched profile supplies when the link names none
   *  (`launchProfileEndpoint`): the connection goes there, so it is shown. */
  matchedProfileEndpoint?: string | null;
  onConfirm: (answer: ExternalUrlConfirmAnswer) => void;
  onCancel: () => void;
}

/** Whether the transport a launch request pins is unencrypted: a cleartext
 *  S3 endpoint, a WebDAV link that is not HTTPS, or FTP without explicit or
 *  implicit TLS (the `ftps` token is implicit TLS by the manifest default).
 *  The dialog warns about these before anything connects. */
export const externalUrlTransportInsecure = (request: OpenRequest): boolean => {
    const protocol = (request.protocol || '').toLowerCase();
    const options = request.options || {};
    const endpoint = typeof options.endpoint === 'string' ? options.endpoint.trim() : '';
    if (/^http:\/\//i.test(endpoint)) return true;
    if (protocol === 'webdav') {
        const scheme = (typeof options.webdavScheme === 'string' ? options.webdavScheme : '').trim().toLowerCase();
        if (scheme !== 'https') return true;
    }
    if (protocol === 'ftp' || protocol === 'ftps') {
        const rawTls = options.tlsMode ?? options.ftpsMode;
        const tlsMode = (typeof rawTls === 'string' ? rawTls : '').trim().toLowerCase();
        if (protocol === 'ftps') {
            if (tlsMode === 'none') return true;
        } else if (tlsMode !== 'explicit' && tlsMode !== 'implicit') {
            return true;
        }
    }
    return false;
};

/**
 * Confirmation for an OS-registered protocol link (`--url-handler URL`).
 * Another application asked AeroFTP to open the link, so nothing runs until
 * the user consents here: no network, no focus change, no navigation, no
 * secret lookup happened before this dialog. The destination is shown
 * readonly, exactly as the parsed request describes it.
 *
 * When no saved profile matches, the password is a real masked input the
 * user can fill or correct (for S3, an access key ID input appears too when
 * the link supplies none). The field starts empty and only what the user
 * types is used: an external link never supplies a password, and a blank
 * field connects with no password. When a saved profile matches, there is no
 * credential input at all: the saved secret stays in the vault.
 *
 * There is no save option and nothing is re-parsed: confirming answers with
 * the confirmed profile id (or null) and the credentials typed here.
 * Cancel is the default action (it holds focus, Escape answers it), and
 * Enter inside an input never submits. The dialog is modal (a full-window
 * backdrop, `aria-modal`), so Tab and Shift+Tab stay inside it.
 *
 * The panel is bounded by the viewport: a long destination scrolls inside
 * its own section, while the warning, the credential inputs and the
 * Cancel / Open footer stay visible.
 */
export function ExternalUrlConfirm({ request, matchedProfileName, matchedProfileId, matchedProfileStart, s3SigningRegion, matchedProfileEndpoint, onConfirm, onCancel }: ExternalUrlConfirmProps) {
    const t = useTranslation();
    const modalDrag = useDraggableModal();
    const panelRef = useRef<HTMLDivElement>(null);
    const cancelRef = useRef<HTMLButtonElement>(null);
    // Cancel is the default focus, never the Open button, and focus stays
    // inside the dialog until it closes (then it returns to the opener).
    useModalFocusTrap(panelRef, cancelRef);
    // An account switch while the dialog is open cancels it: the link was
    // presented under the previous account.
    useEffect(() => {
        const onProfilesChanged = (event: Event) => {
            if ((event as CustomEvent<{ accountChanged?: boolean }>).detail?.accountChanged) onCancel();
        };
        window.addEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
        return () => window.removeEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
    }, [onCancel]);
    const { requestClose, onBackdropClick } = useGuardedClose({ guard: null, onClose: onCancel, backdrop: 'never', escape: true });

    const [password, setPassword] = useState('');
    const [accessKeyId, setAccessKeyId] = useState('');

    const protocol = request.protocol || '';
    const port = request.port || connectionProtocol(protocol)?.defaultPort;
    const options = request.options || {};
    const bucket = typeof options.bucket === 'string' ? options.bucket : '';
    const linkEndpoint = typeof options.endpoint === 'string' ? options.endpoint : '';
    // The endpoint the connection uses: the link's, else the one the matched
    // profile supplies (the matcher accepts that profile for a link that
    // names none), so the destination never hides where the link goes.
    const profileEndpoint = linkEndpoint ? null : (matchedProfileEndpoint || null);
    const endpoint = linkEndpoint || profileEndpoint || '';
    const insecure = externalUrlTransportInsecure(request);
    const hasMatchedProfile = matchedProfileId != null || matchedProfileName != null;
    const isS3 = protocol.toLowerCase() === 's3';
    const showAccessKeyInput = !hasMatchedProfile && isS3 && !request.username;
    // The user name the connect logs in with: the one typed here or the link's.
    const username = showAccessKeyInput ? accessKeyId : (request.username || '');
    // The folder shown is the folder used: the link's own (its `{username}`
    // filled by that user name, as the connect fills it), else the matched
    // profile's start, else the root, for a fresh connect and an open tab.
    const folder = launchFolderToOpen(request.initialPath, username) || matchedProfileStart || '/';
    // A link path without a trailing slash names its last segment too: the
    // path shown is the whole one the link names.
    const entry = launchEntryToOpen(request);
    // The region the connect signs with, next to the host, from the same
    // resolver the connection uses; a host that spells another region than
    // the link states is flagged.
    const s3Region = isS3 ? (s3SigningRegion ?? launchS3Location(request).signingRegion) : null;
    const regionConflict = isS3 ? launchS3RegionConflict(request) : null;

    const confirm = () => {
        onConfirm({
            profileId: matchedProfileId ?? null,
            profileStart: matchedProfileStart ?? null,
            folder,
            entry,
            s3SigningRegion: s3Region,
            profileEndpoint,
            // A matched profile supplies its secret from the vault later;
            // never a typed one. Unmatched: only what the user typed.
            password: hasMatchedProfile ? '' : password,
            username,
        });
    };

    const rows: Array<[string, string]> = [
        [t('connection.protocol'), protocol || '-'],
        [t('settings.host'), request.server || '-'],
        ...(s3Region ? [[t('settings.region'), s3Region] as [string, string]] : []),
        [t('connection.port'), port ? String(port) : '-'],
        [t('common.path'), launchPathShown(folder, entry)],
        [t('connection.username'), request.username || '-'],
    ];
    if (bucket) rows.push([t('settings.bucket'), bucket]);
    if (endpoint) rows.push([t('connection.endpointUrl'), endpoint]);

    return (
        <div
            className="fixed inset-0 z-50 flex items-start justify-center pt-[14vh] bg-black/50 backdrop-blur-sm animate-fade-in"
            role="dialog"
            aria-modal="true"
            aria-labelledby="external-url-confirm-title"
            // Keyboard island: keys pressed on a dialog button stay inside
            // the dialog and never reach the global shortcut handlers.
            data-keyboard-island
            onClick={onBackdropClick}
            onKeyDown={(e) => {
                // Enter in an input never submits this dialog; only the Open
                // button confirms.
                if (e.key === 'Enter' && (e.target as HTMLElement).tagName === 'INPUT') {
                    e.preventDefault();
                    e.stopPropagation();
                }
            }}
        >
            <div
                {...modalDrag.panelProps}
                ref={panelRef}
                data-external-url-panel
                className="w-full max-w-lg max-h-[80vh] flex flex-col bg-white dark:bg-gray-800 rounded-lg shadow-2xl border border-gray-200 dark:border-gray-700 animate-scale-in"
                onClick={(e) => e.stopPropagation()}
            >
                <div
                    {...modalDrag.dragHandleProps}
                    className="shrink-0 flex items-center justify-between px-5 py-4 border-b border-gray-200 dark:border-gray-700 rounded-t-lg cursor-grab active:cursor-grabbing select-none"
                >
                    <div className="flex items-center gap-3 min-w-0">
                        <div className="p-2 bg-amber-100 dark:bg-amber-900/40 rounded-lg shrink-0">
                            <Link2 size={18} className="text-amber-600 dark:text-amber-400" />
                        </div>
                        <h2 id="external-url-confirm-title" className="text-base font-semibold truncate">
                            {t('urlHandlers.confirm')}
                        </h2>
                    </div>
                    <button
                        onClick={requestClose}
                        className="p-1.5 rounded-lg text-gray-400 hover:text-gray-600 dark:hover:text-gray-200 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors cursor-pointer"
                        aria-label={t('common.close')}
                    >
                        <X size={16} />
                    </button>
                </div>
                {/* A focusable named region, so a keyboard user can scroll a
                    long destination with the arrow and page keys. Everything
                    whose length comes from the link or a profile (the region
                    a link states, a profile's name) lives in here, so it can
                    never push the action row out of a short viewport. */}
                <div
                    data-external-url-destination
                    role="region"
                    tabIndex={0}
                    aria-labelledby="external-url-confirm-title"
                    className="flex-1 min-h-0 overflow-y-auto px-5 pt-4 pb-3"
                >
                    {regionConflict && (
                        <p data-external-url-region-conflict className="flex items-start gap-1.5 mb-3 text-xs text-amber-600 dark:text-amber-400">
                            <AlertTriangle size={13} className="mt-0.5 shrink-0" />
                            <span className="min-w-0 break-all">{t('urlHandlers.regionConflict', { hostRegion: regionConflict.hostRegion, region: regionConflict.region })}</span>
                        </p>
                    )}
                    <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5 text-sm">
                        {rows.map(([label, value]) => (
                            <React.Fragment key={label}>
                                <dt className="text-gray-500 dark:text-gray-400 shrink-0">{label}</dt>
                                <dd className="font-mono text-gray-800 dark:text-gray-100 break-all select-text">{value}</dd>
                            </React.Fragment>
                        ))}
                    </dl>
                    {matchedProfileName && (
                        <p className="mt-3 text-xs text-gray-600 dark:text-gray-300 break-all">
                            {t('urlHandlers.saved')}: <span className="font-medium">{matchedProfileName}</span>
                        </p>
                    )}
                </div>
                <div className="shrink-0 px-5 pb-4 space-y-3 empty:hidden">
                    {insecure && (
                        <p className="flex items-start gap-1.5 text-xs text-amber-600 dark:text-amber-400">
                            <AlertTriangle size={13} className="mt-0.5 shrink-0" />
                            <span>{t('urlHandlers.insecure')}</span>
                        </p>
                    )}
                    {!hasMatchedProfile && (
                        <div className="space-y-2">
                            {showAccessKeyInput && (
                                <div>
                                    <label
                                        htmlFor="external-url-access-key-id"
                                        className="block text-xs font-medium text-gray-600 dark:text-gray-300"
                                    >
                                        {t('connection.accessKeyId')}
                                    </label>
                                    <input
                                        id="external-url-access-key-id"
                                        type="text"
                                        value={accessKeyId}
                                        onChange={(e) => setAccessKeyId(e.target.value)}
                                        autoComplete="off"
                                        className="mt-1 w-full px-3 py-2 text-sm rounded-lg border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-gray-800 dark:text-gray-100"
                                    />
                                </div>
                            )}
                            <div>
                                <label
                                    htmlFor="external-url-password"
                                    className="block text-xs font-medium text-gray-600 dark:text-gray-300"
                                >
                                    {t('common.password')}
                                </label>
                                <input
                                    id="external-url-password"
                                    type="password"
                                    value={password}
                                    onChange={(e) => setPassword(e.target.value)}
                                    autoComplete="off"
                                    className="mt-1 w-full px-3 py-2 text-sm rounded-lg border border-gray-300 dark:border-gray-600 bg-white dark:bg-gray-700 text-gray-800 dark:text-gray-100"
                                />
                            </div>
                        </div>
                    )}
                </div>
                <div data-external-url-actions className="shrink-0 flex justify-end gap-2 px-5 py-3 border-t border-gray-200 dark:border-gray-700 rounded-b-lg">
                    <button
                        ref={cancelRef}
                        onClick={requestClose}
                        className="px-4 py-2 text-sm rounded-lg border border-gray-300 dark:border-gray-600 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                    >
                        {t('common.cancel')}
                    </button>
                    <button
                        onClick={confirm}
                        className="px-4 py-2 text-sm rounded-lg bg-blue-600 text-white hover:bg-blue-700 transition-colors"
                    >
                        {t('common.open')}
                    </button>
                </div>
            </div>
        </div>
    );
}
