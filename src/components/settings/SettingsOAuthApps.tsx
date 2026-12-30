// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { useId, useState } from 'react';
import { ChevronDown, Cloud, ExternalLink, Eye, EyeOff, Plus, Shield } from 'lucide-react';
import { useTranslation } from '../../i18n';
import { openUrl } from '../../utils/openUrl';
import { oauthCredentialProvider } from '../../utils/oauthClientCredentials';
import { PROVIDER_LOGOS } from '../ProviderLogos';
import { CopySecretButton } from '../common/CopySecretButton';

export type OAuthAppId = 'googledrive' | 'dropbox' | 'onedrive' | 'box' | 'pcloud' | 'fourshared' | 'zohoworkdrive' | 'yandexdisk';
export type OAuthAppField = 'clientId' | 'clientSecret';
export type OAuthAppKeys = Record<OAuthAppId, Record<OAuthAppField, string>>;

/** One pair of keys. `*Key` values are translation keys, the others are shown as they are. */
interface OAuthApp {
    id: OAuthAppId;
    name: string;
    description?: string;
    descriptionKey?: string;
    console: string;
    consoleKey?: string;
    idLabelKey?: string;
    secretLabelKey?: string;
    /** Prefix of the `settings.<prefix>ClientIdPlaceholder` and `...SecretPlaceholder` pair. */
    placeholderKey?: string;
    placeholders?: Record<OAuthAppField, string>;
}

const HEX_PLACEHOLDER = 'x'.repeat(32);

const OAUTH_APPS: OAuthApp[] = [
    { id: 'googledrive', name: 'Google API', description: 'Google Drive, Google Photos', console: 'https://console.cloud.google.com/apis/credentials', placeholderKey: 'google' },
    { id: 'dropbox', name: 'Dropbox', descriptionKey: 'settings.connectWithDropbox', console: 'https://www.dropbox.com/developers/apps', idLabelKey: 'settings.appKey', secretLabelKey: 'settings.appSecret', placeholderKey: 'dropbox' },
    { id: 'onedrive', name: 'OneDrive', descriptionKey: 'settings.connectWithMicrosoft', console: 'https://portal.azure.com/#blade/Microsoft_AAD_RegisteredApps', idLabelKey: 'settings.applicationId', placeholderKey: 'onedrive' },
    { id: 'box', name: 'Box', descriptionKey: 'settings.connectWithBox', console: 'https://app.box.com/developers/console', placeholderKey: 'box' },
    { id: 'pcloud', name: 'pCloud Drive', descriptionKey: 'settings.connectWithPcloud', console: 'https://docs.pcloud.com/my_apps/', consoleKey: 'settings.manageCredentials', placeholderKey: 'pcloud' },
    { id: 'fourshared', name: '4shared', descriptionKey: 'settings.foursharedDesc', console: 'https://www.4shared.com/developer/docs/app/', idLabelKey: 'settings.consumerKey', secretLabelKey: 'settings.consumerSecret', placeholderKey: 'fourshared' },
    { id: 'zohoworkdrive', name: 'Zoho WorkDrive', descriptionKey: 'settings.zohoWorkDriveDesc', console: 'https://api-console.zoho.com/', placeholders: { clientId: '1000.XXXXXXXXXXXXXXXXXXXX', clientSecret: HEX_PLACEHOLDER } },
    { id: 'yandexdisk', name: 'Yandex Disk', descriptionKey: 'settings.yandexDiskDesc', console: 'https://oauth.yandex.com/client/new', placeholders: { clientId: HEX_PLACEHOLDER, clientSecret: HEX_PLACEHOLDER } },
];

/** GitHub signs in with the built-in app: a card to read, no keys to enter. */
type CardId = OAuthAppId | 'github';
const CARD_NAMES: { id: CardId; name: string }[] = [...OAUTH_APPS.map(({ id, name }) => ({ id, name })), { id: 'github', name: 'GitHub' }];
const isCardId = (id: string): id is CardId => CARD_NAMES.some((card) => card.id === id);

const CARD = 'p-4 bg-gray-50 dark:bg-gray-700/50 rounded-lg space-y-3';

const AppHeader: React.FC<{ logo: string; name: string; description: string; children: React.ReactNode }> = ({ logo, name, description, children }) => {
    const Logo = PROVIDER_LOGOS[logo];
    return (
        <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2 min-w-0">
                <div className="w-8 h-8 shrink-0 bg-white dark:bg-gray-600 border border-gray-200 dark:border-gray-500 rounded-lg flex items-center justify-center">
                    {Logo ? <Logo size={18} /> : <Cloud size={16} />}
                </div>
                <div className="min-w-0">
                    <h4 className="font-medium">{name}</h4>
                    <p className="text-xs text-gray-500">{description}</p>
                </div>
            </div>
            {children}
        </div>
    );
};

/**
 * One key with its own controls, as in the connection form: the id is plain
 * text with a copy button; the secret starts hidden, its eye shows this one
 * only, and it can be copied while it is shown.
 */
const KeyField: React.FC<{ label: string; value: string; placeholder: string; secret?: boolean; autoFocus?: boolean; onChange: (value: string) => void }> = ({ label, value, placeholder, secret = false, autoFocus = false, onChange }) => {
    const t = useTranslation();
    const id = useId();
    const [revealed, setRevealed] = useState(false);
    const readable = !secret || revealed;
    const canCopy = readable && value !== '';
    return (
        <div className="min-w-0">
            <label htmlFor={id} className="block text-xs font-medium mb-1">{label}</label>
            <div className="relative">
                <input
                    id={id}
                    type={readable ? 'text' : 'password'}
                    value={value}
                    onChange={(e) => onChange(e.target.value)}
                    placeholder={placeholder}
                    autoComplete="off"
                    autoFocus={autoFocus}
                    className={`w-full pl-3 py-2 text-sm rounded-lg border dark:bg-gray-800 dark:border-gray-600 ${secret ? 'pr-16' : 'pr-9'}`}
                />
                <div className="absolute right-2 top-1/2 -translate-y-1/2 flex items-center gap-2">
                    {canCopy && <CopySecretButton value={value} secret={secret} className="inline-flex" tabStop />}
                    {secret && (
                        <button
                            data-agent="deny"
                            type="button"
                            onClick={() => setRevealed(!revealed)}
                            title={revealed ? t('settings.hideSecrets') : t('settings.showSecrets')}
                            aria-label={`${revealed ? t('settings.hideSecrets') : t('settings.showSecrets')}: ${label}`}
                            className="inline-flex text-gray-400 hover:text-gray-600 dark:hover:text-gray-200"
                        >
                            {revealed ? <EyeOff size={16} /> : <Eye size={16} />}
                        </button>
                    )}
                </div>
            </div>
        </div>
    );
};

/**
 * Settings > OAuth Providers: the user's own developer app keys. They are
 * stored once per provider, not per profile, and this is the one place that
 * changes them without a new sign-in.
 *
 * Only the providers in use are listed: the ones with stored keys and the ones
 * a saved profile connects to. The others wait behind the add button.
 *
 * What is revealed lives in the fields, so leaving the tab, closing Settings
 * or locking the vault (the panel unmounts this tab) hides every key again.
 */
export const SettingsOAuthApps: React.FC<{
    apps: OAuthAppKeys;
    onChange: (app: OAuthAppId, field: OAuthAppField, value: string) => void;
    /** Protocols of the saved profiles. */
    usedProtocols: string[];
    /** The provider whose missing keys brought the user here, if any. */
    openFor?: string;
}> = ({ apps, onChange, usedProtocols, openFor }) => {
    const t = useTranslation();
    // First on the page: the others load later and would push it out of view.
    // Google Photos opens the Google pair.
    const openedId = openFor ? oauthCredentialProvider(openFor) : '';
    const opened: CardId[] = isCardId(openedId) ? [openedId] : [];
    // Added in this visit, newest last.
    const [added, setAdded] = useState<CardId[]>([]);
    // A card whose keys are being emptied stays until the user leaves the tab.
    const [edited, setEdited] = useState<CardId[]>([]);
    const [picking, setPicking] = useState(false);

    const used = new Set(usedProtocols.map(oauthCredentialProvider));
    const hasKeys = (id: CardId) => id !== 'github' && Boolean(apps[id].clientId || apps[id].clientSecret);
    const listed = CARD_NAMES.map((card) => card.id)
        .filter((id) => !opened.includes(id) && !added.includes(id) && (used.has(id) || hasKeys(id) || edited.includes(id)));
    const shown = [...opened, ...listed, ...added];
    const others = CARD_NAMES.filter((card) => !shown.includes(card.id));
    const pickerOpen = picking || shown.length === 0;

    const change = (id: OAuthAppId, field: OAuthAppField, value: string) => {
        setEdited((ids) => (ids.includes(id) ? ids : [...ids, id]));
        onChange(id, field, value);
    };

    const appCard = (app: OAuthApp) => (
        <div key={app.id} className={CARD}>
            <AppHeader logo={app.id} name={app.name} description={app.descriptionKey ? t(app.descriptionKey) : app.description ?? ''}>
                <button type="button" onClick={() => openUrl(app.console)} className="shrink-0 text-xs text-blue-500 hover:text-blue-600 flex items-center gap-1">
                    {t(app.consoleKey ?? 'settings.getCredentials')} <ExternalLink size={12} />
                </button>
            </AppHeader>
            <div className="grid grid-cols-2 gap-3">
                <KeyField
                    autoFocus={opened.includes(app.id) || added.includes(app.id)}
                    label={t(app.idLabelKey ?? 'settings.clientId')}
                    value={apps[app.id].clientId}
                    placeholder={app.placeholders?.clientId ?? t(`settings.${app.placeholderKey}ClientIdPlaceholder`)}
                    onChange={(value) => change(app.id, 'clientId', value)}
                />
                <KeyField
                    secret
                    label={t(app.secretLabelKey ?? 'settings.clientSecret')}
                    value={apps[app.id].clientSecret}
                    placeholder={app.placeholders?.clientSecret ?? t(`settings.${app.placeholderKey}ClientSecretPlaceholder`)}
                    onChange={(value) => change(app.id, 'clientSecret', value)}
                />
            </div>
        </div>
    );

    const githubCard = (
        <div key="github" className={CARD}>
            <AppHeader logo="github" name="GitHub" description={t('settings.githubOauthDesc')}>
                <span className="shrink-0 text-xs bg-green-100 dark:bg-green-800 text-green-700 dark:text-green-300 px-2 py-0.5 rounded-full">{t('settings.noApiKeysNeeded')}</span>
            </AppHeader>
            <p className="text-sm text-gray-600 dark:text-gray-400">{t('settings.githubOauthInfo')}</p>
        </div>
    );

    return (
        <div className="space-y-6">
            <h3 className="text-sm font-semibold text-gray-500 uppercase tracking-wide">{t('settings.cloudProviderSettings')}</h3>
            <p className="text-sm text-gray-500">{t('settings.oauthKeysShared')}</p>

            {shown.map((id) => (id === 'github' ? githubCard : appCard(OAUTH_APPS.find((app) => app.id === id)!)))}

            {others.length > 0 && (
                <div className="rounded-lg border border-dashed border-gray-300 dark:border-gray-600">
                    <button
                        type="button"
                        onClick={() => setPicking(!pickerOpen)}
                        aria-expanded={pickerOpen}
                        className="w-full px-4 py-3 flex items-center justify-center gap-2 text-sm font-medium text-gray-600 dark:text-gray-300 hover:text-blue-500 dark:hover:text-blue-400"
                    >
                        <Plus size={16} /> {t('settings.oauthAddProvider')}
                        <ChevronDown size={14} className={pickerOpen ? 'rotate-180' : ''} />
                    </button>
                    {pickerOpen && (
                        <div className="px-3 pb-3 grid grid-cols-2 gap-2">
                            {others.map(({ id, name }) => {
                                const Logo = PROVIDER_LOGOS[id];
                                return (
                                    <button
                                        key={id}
                                        type="button"
                                        onClick={() => { setAdded((ids) => [...ids, id]); setPicking(false); }}
                                        className="min-w-0 px-3 py-2 flex items-center gap-2 text-sm rounded-lg bg-gray-50 dark:bg-gray-700/50 hover:bg-gray-100 dark:hover:bg-gray-700"
                                    >
                                        <span className="shrink-0">{Logo ? <Logo size={18} /> : <Cloud size={16} />}</span>
                                        <span className="truncate">{name}</span>
                                    </button>
                                );
                            })}
                        </div>
                    )}
                </div>
            )}

            <div className="p-3 bg-blue-50 dark:bg-blue-900/30 rounded-lg border border-blue-200 dark:border-blue-700 flex items-start gap-2">
                <Shield size={16} className="mt-0.5 flex-shrink-0 text-blue-500 dark:text-blue-400" />
                <p className="text-sm text-blue-700 dark:text-blue-300">{t('settings.oauthNote')}</p>
            </div>
        </div>
    );
};
