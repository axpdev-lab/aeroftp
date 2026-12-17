// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Link2, Loader2, X, AlertTriangle, ChevronDown } from 'lucide-react';
import { useTranslation } from '../i18n';
import { useGuardedClose } from '../hooks/useGuardedClose';
import { useDraggableModal } from '../hooks/useDraggableModal';
import type { OpenRequest } from '../types';
import {
    URL_SCHEME_SUGGESTIONS,
    applyTemplate,
    filterSuggestions,
    hasInlinePassword,
    nextPlaceholder,
    placeholderRanges,
    schemeOfValue,
    suggestProfileName,
    suggestionForValue,
    type UrlSchemeSuggestion,
} from '../utils/connectUrlSchemes';
import { saveLaunchUrlProfile } from '../utils/connectUrlSave';
import { PROFILES_CHANGED_EVENT } from '../utils/serverProfileStore';

interface ConnectUrlModalProps {
    onClose: () => void;
}

/**
 * File > Connect to URL...: one URL field, live scheme suggestions from the
 * launch-url table, Tab inserts a template and jumps between its
 * placeholders, Enter connects, Esc closes. The URL is handed to the
 * `open_launch_url` command, which parses it with the same `launch_url::parse`
 * as a second-instance launch and queues it for the existing tab-reuse
 * dispatch. The raw URL may hold credentials: it is never logged, never
 * persisted and never auto-submitted; state is cleared on close and on
 * successful submit, and only the backend's parse error is shown.
 *
 * A masked Password field (direct schemes only) keeps secrets out of the
 * URL, and "Save to My Servers" stores the profile in the vault-backed list
 * with the secret written only to the encrypted vault (fail closed).
 */
export function ConnectUrlModal({ onClose }: ConnectUrlModalProps) {
    const t = useTranslation();
    const modalDrag = useDraggableModal();
    const [value, setValue] = useState('');
    const [password, setPassword] = useState('');
    const [saveToServers, setSaveToServers] = useState(false);
    const [profileName, setProfileName] = useState('');
    const [nameEdited, setNameEdited] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const [submitting, setSubmitting] = useState(false);
    const [active, setActive] = useState(0);
    const [listVisible, setListVisible] = useState(false);
    const inputRef = useRef<HTMLInputElement>(null);
    const itemRefs = useRef<Array<HTMLButtonElement | null>>([]);
    // Set when the modal closes or unmounts: a submit still in flight must
    // not save a profile or open a connection after the dialog is gone.
    const cancelledRef = useRef(false);

    // Clear every field on close: no URL or password survives the modal.
    const close = () => {
        cancelledRef.current = true;
        setValue('');
        setPassword('');
        setSaveToServers(false);
        setProfileName('');
        setError(null);
        onClose();
    };
    // The parent unmounts the modal on account lock or account change too:
    // the same invalidation applies to a pending submission. StrictMode
    // replays this effect's setup and cleanup in development while keeping
    // the state, so the setup resets the flag the cleanup of the replay set:
    // a live dialog must start uncancelled.
    useEffect(() => {
        cancelledRef.current = false;
        return () => { cancelledRef.current = true; };
    }, []);
    // An account switch or a lock while the dialog is open discards what it
    // holds (a URL may carry inline credentials): clear every field here too,
    // so no URL or password typed under the previous account survives, and
    // close through the parent.
    const onCloseRef = useRef(onClose);
    useEffect(() => { onCloseRef.current = onClose; });
    useEffect(() => {
        const onProfilesChanged = (event: Event) => {
            if (!(event as CustomEvent<{ accountChanged?: boolean }>).detail?.accountChanged) return;
            cancelledRef.current = true;
            setValue('');
            setPassword('');
            setSaveToServers(false);
            setProfileName('');
            setError(null);
            onCloseRef.current();
        };
        window.addEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
        return () => window.removeEventListener(PROFILES_CHANGED_EVENT, onProfilesChanged);
    }, []);
    const hasScheme = schemeOfValue(value) !== null;
    const suggestions = hasScheme
        ? []
        : filterSuggestions(value, value.trim() ? 8 : URL_SCHEME_SUGGESTIONS.length);
    const showList = listVisible && suggestions.length > 0;
    const { requestClose, onBackdropClick } = useGuardedClose({ guard: null, onClose: close, backdrop: 'never', escape: true, escapeSuspended: showList });
    const suggestion = suggestionForValue(value);
    const signIn = suggestion?.signIn === true;
    const showPassword = suggestion != null && !signIn;
    const inlinePassword = hasInlinePassword(value);

    useEffect(() => {
        if (!showList) return;
        itemRefs.current[active]?.scrollIntoView?.({ block: 'nearest' });
    }, [active, showList]);

    const applySuggestion = (item: UrlSchemeSuggestion) => {
        const applied = applyTemplate(item.template);
        setValue(applied.value);
        setActive(0);
        setListVisible(false);
        if (!nameEdited) setProfileName(suggestProfileName(applied.value));
        // The selection applies to the committed value, after React flushes it.
        requestAnimationFrame(() => {
            const input = inputRef.current;
            if (!input) return;
            input.focus();
            if (applied.selection) input.setSelectionRange(applied.selection.start, applied.selection.end);
        });
    };

    const submit = async () => {
        const url = value.trim();
        if (!url || submitting) return;
        setListVisible(false);
        setSubmitting(true);
        setError(null);
        try {
            // The masked field is sent only for a direct scheme: a sign-in
            // (OAuth/account) URL opens through a saved profile and never
            // carries a password.
            const masked = showPassword && password ? password : null;
            // Save first and fail closed: if the vault is locked or the
            // account changed, nothing is connected or stored. Any backend
            // scheme saves, also one reachable only through an alias
            // (`ftpes://`), so the parsed request's protocol decides.
            if (saveToServers && !signIn) {
                const request = await invoke<OpenRequest>('parse_launch_url', { url, password: masked });
                if (cancelledRef.current) return;
                if (request.protocol) {
                    await saveLaunchUrlProfile(request, profileName, password || undefined);
                    if (cancelledRef.current) return;
                    // Saved once: a retry after a failed connect must not write a
                    // duplicate profile.
                    setSaveToServers(false);
                }
            }
            await invoke('open_launch_url', { url, password: masked });
            if (cancelledRef.current) return;
            close();
        } catch (err) {
            setError(typeof err === 'string' ? err : String(err));
        } finally {
            setSubmitting(false);
        }
    };

    const onKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
        const input = inputRef.current;
        if (!input) return;
        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
            if (showList) {
                e.preventDefault();
                const delta = e.key === 'ArrowDown' ? 1 : -1;
                setActive((prev) => (prev + delta + suggestions.length) % suggestions.length);
            } else if (e.key === 'ArrowDown' && suggestions.length > 0) {
                e.preventDefault();
                setActive(0);
                setListVisible(true);
            }
        } else if (e.key === 'Tab') {
            // Shift+Tab always moves focus backwards; Tab is captured only
            // when it actually applies a placeholder jump or a completion,
            // so keyboard users can always reach the other fields.
            if (e.shiftKey) return;
            if (placeholderRanges(value).length > 0) {
                const next = nextPlaceholder(value, input.selectionStart ?? value.length);
                if (next) {
                    e.preventDefault();
                    input.setSelectionRange(next.start, next.end);
                } else if ((input.selectionStart ?? value.length) < value.length) {
                    // Past the last placeholder: one jump to the end of the
                    // URL, then Tab leaves the field on the next press.
                    e.preventDefault();
                    input.setSelectionRange(value.length, value.length);
                }
            } else if (!schemeOfValue(value) && listVisible && suggestions.length > 0) {
                e.preventDefault();
                applySuggestion(suggestions[Math.min(active, suggestions.length - 1)]);
            }
        } else if (e.key === 'Enter') {
            // An IME composition confirmation must not submit the URL.
            if (e.nativeEvent.isComposing) return;
            e.preventDefault();
            void submit();
        }
    };

    return (
        <div
            className="fixed inset-0 z-50 flex items-start justify-center pt-[14vh] bg-black/50 backdrop-blur-sm animate-fade-in"
            role="dialog"
            aria-modal="true"
            aria-labelledby="connect-url-title"
            // Keyboard island: keys pressed on a dialog button (e.g. Delete)
            // stay inside the dialog and never reach the file panel's global
            // shortcut handlers behind it.
            data-keyboard-island
            onClick={onBackdropClick}
        >
            <div
                {...modalDrag.panelProps}
                className="w-full max-w-lg bg-white dark:bg-gray-800 rounded-lg shadow-2xl border border-gray-200 dark:border-gray-700 animate-scale-in"
                onClick={(e) => e.stopPropagation()}
            >
                <div
                    {...modalDrag.dragHandleProps}
                    className="flex items-center justify-between px-5 py-4 border-b border-gray-200 dark:border-gray-700 rounded-t-lg cursor-grab active:cursor-grabbing select-none"
                >
                    <div className="flex items-center gap-3 min-w-0">
                        <div className="p-2 bg-blue-100 dark:bg-blue-900/40 rounded-lg shrink-0">
                            <Link2 size={18} className="text-blue-600 dark:text-blue-400" />
                        </div>
                        <h2 id="connect-url-title" className="text-base font-semibold truncate">
                            {t('connectUrl.title')}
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
                <div className="px-5 py-4 space-y-3">
                    <div
                        className="relative"
                        onKeyDown={(e) => {
                            if (e.key === 'Escape' && showList) {
                                e.preventDefault();
                                if (document.activeElement !== inputRef.current) {
                                    inputRef.current?.focus();
                                }
                                setListVisible(false);
                            }
                        }}
                        onBlur={(e) => {
                            if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                                setListVisible(false);
                            }
                        }}
                    >
                        <input
                            ref={inputRef}
                            type="text"
                            autoFocus
                            value={value}
                            // No WebView autofill, autocorrect, capitalization or
                            // spellcheck on a field that may hold credentials.
                            autoComplete="off"
                            autoCorrect="off"
                            autoCapitalize="off"
                            spellCheck={false}
                            placeholder={t('connectUrl.placeholder')}
                            onChange={(e) => {
                                const next = e.target.value;
                                setValue(next);
                                setError(null);
                                setActive(0);
                                setListVisible(next.trim().length > 0);
                                // Switching to a sign-in scheme drops the masked
                                // password and the save flag: an OAuth link
                                // opens through a saved profile, never with one.
                                if (suggestionForValue(next)?.signIn === true) {
                                    setPassword('');
                                    setSaveToServers(false);
                                }
                                if (!nameEdited) setProfileName(suggestProfileName(next));
                            }}
                            onKeyDown={onKeyDown}
                            onFocus={() => {
                                if (value.trim().length > 0) setListVisible(true);
                            }}
                            className={`w-full px-3 py-2 border rounded-lg text-sm font-mono bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600 focus:outline-none focus:ring-2 focus:ring-blue-500 ${suggestions.length > 0 ? 'pr-9' : ''}`}
                        />
                        {suggestions.length > 0 && (
                            <button
                                type="button"
                                tabIndex={-1}
                                aria-label={t('connectUrl.title')}
                                aria-expanded={showList}
                                onMouseDown={(e) => {
                                    e.preventDefault();
                                    const nextVisible = !showList;
                                    inputRef.current?.focus();
                                    setActive(0);
                                    setListVisible(nextVisible);
                                }}
                                className="absolute right-1.5 top-1/2 -translate-y-1/2 p-1 rounded text-gray-400 hover:text-gray-600 dark:hover:text-gray-200 hover:bg-gray-200/70 dark:hover:bg-gray-600/60 transition-colors"
                            >
                                <ChevronDown size={15} className={`transition-transform ${showList ? 'rotate-180' : ''}`} />
                            </button>
                        )}
                        {showList && (
                            <ul
                                tabIndex={-1}
                                className="absolute left-0 right-0 top-full mt-1 z-20 max-h-60 overflow-y-auto overscroll-contain rounded-lg border border-gray-200 dark:border-gray-700 bg-white dark:bg-gray-800 shadow-xl"
                            >
                                {suggestions.map((item, i) => (
                                    <li key={item.scheme}>
                                        <button
                                            ref={(el) => { itemRefs.current[i] = el; }}
                                            type="button"
                                            // mousedown keeps the input focused for pointer clicks;
                                            // onClick handles both pointer and keyboard (Enter/Space)
                                            // activation once.
                                            onMouseDown={(e) => e.preventDefault()}
                                            onClick={() => applySuggestion(item)}
                                            onMouseEnter={() => setActive(i)}
                                            className={`w-full flex items-center gap-2 px-3 py-1.5 text-left text-sm ${i === active ? 'bg-blue-100 dark:bg-blue-900/40' : 'hover:bg-gray-100 dark:hover:bg-gray-700'}`}
                                        >
                                            <span className="font-mono text-blue-600 dark:text-blue-400 shrink-0">{item.scheme}://</span>
                                            <span className="truncate text-gray-600 dark:text-gray-300">{item.label}</span>
                                        </button>
                                    </li>
                                ))}
                            </ul>
                        )}
                    </div>
                    {inlinePassword && (
                        <p className="flex items-start gap-1.5 text-xs text-amber-600 dark:text-amber-400">
                            <AlertTriangle size={13} className="mt-0.5 shrink-0" />
                            <span>{t('connectUrl.inlinePasswordWarning')}</span>
                        </p>
                    )}
                    {showPassword && (
                        <input
                            type="password"
                            autoComplete="new-password"
                            value={password}
                            placeholder={saveToServers ? t('connectUrl.password') : t('common.password')}
                            onChange={(e) => { setPassword(e.target.value); setError(null); }}
                            onKeyDown={(e) => { if (e.key === 'Enter' && !e.nativeEvent.isComposing) { e.preventDefault(); void submit(); } }}
                            className="w-full px-3 py-2 border rounded-lg text-sm bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600 focus:outline-none focus:ring-2 focus:ring-blue-500"
                        />
                    )}
                    <div className="flex items-center gap-2">
                        <input
                            id="connect-url-save"
                            type="checkbox"
                            checked={saveToServers}
                            disabled={signIn}
                            onChange={(e) => setSaveToServers(e.target.checked)}
                            className="rounded border-gray-300 dark:border-gray-600"
                        />
                        <label htmlFor="connect-url-save" className={`text-sm ${signIn ? 'text-gray-400 dark:text-gray-500' : 'text-gray-700 dark:text-gray-300'}`}>
                            {t('connectUrl.saveToServers')}
                        </label>
                        {signIn && (
                            <span className="text-xs text-gray-400 dark:text-gray-500">{t('connectUrl.saveSignInHint')}</span>
                        )}
                    </div>
                    {saveToServers && !signIn && (
                        <input
                            type="text"
                            autoComplete="off"
                            value={profileName}
                            placeholder={t('connectUrl.profileName')}
                            onChange={(e) => { setNameEdited(true); setProfileName(e.target.value); }}
                            onKeyDown={(e) => { if (e.key === 'Enter' && !e.nativeEvent.isComposing) { e.preventDefault(); void submit(); } }}
                            className="w-full px-3 py-2 border rounded-lg text-sm bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600 focus:outline-none focus:ring-2 focus:ring-blue-500"
                        />
                    )}
                    {signIn && !error && (
                        <p className="text-xs text-gray-500 dark:text-gray-400">{t('connectUrl.signInHint')}</p>
                    )}
                    {error && (
                        <p className="text-xs text-red-600 dark:text-red-400 break-words">{error}</p>
                    )}
                </div>
                <div className="flex justify-end gap-2 px-5 py-3 border-t border-gray-200 dark:border-gray-700 rounded-b-lg">
                    <button
                        onClick={requestClose}
                        className="px-4 py-2 text-sm rounded-lg border border-gray-300 dark:border-gray-600 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                    >
                        {t('common.cancel')}
                    </button>
                    <button
                        onClick={() => void submit()}
                        disabled={submitting || !value.trim()}
                        className="px-4 py-2 text-sm rounded-lg bg-blue-600 text-white hover:bg-blue-700 transition-colors disabled:opacity-50 flex items-center gap-2"
                    >
                        {submitting && <Loader2 size={14} className="animate-spin" />}
                        {t('common.connect')}
                    </button>
                </div>
            </div>
        </div>
    );
}
