// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { USERNAME_TEMPLATE_UNRESOLVED } from '../utils/usernameTemplate';
import { ConnectEarlierNotStoppedError, isConnectEarlierNotStoppedError } from '../utils/connectCancel';
import { transformWithOxc } from 'vite';
import { captureIsOf, connectEndpoint, liveProfileScanRoot, providerRootsAtInitialPath, sameEndpoint, scanCaptureAfterReconnect, scanCaptureOf, type ScanCapture } from '../utils/legacyStartFolder';
import { isFolderGone, startFolderToEnter, tabConnectFolder, tabStartFolder } from '../utils/tabReopenFolder';
import { connectTlsMode, loadedCertificateCheck, loadedOptionOn, webdavConnectBasePath } from '../utils/profileSecurity';
import { isFilenDesktopBridge, withFilenBridgeCredentialDefaults } from '../utils/filenDesktopBridge';
import { resolveLiveConnectionParams } from '../utils/liveConnection';
import { probeAliveArgs, reusesOpenTab } from '../utils/probeAliveArgs';
import { scpFallbackConnectParam } from '../utils/scpFallback';
import { usedScanRoot } from '../utils/protonPaths';
import { resolveUsernameTemplate } from '../utils/cryptScope';
import { serverHost } from '../utils/serverHost';
import { connectWaitOf, duringConnectWait } from '../utils/connectWait';
import { findActiveModeGroup } from './providerModeGroups';
import { profileHoldsAccount, profileMatchesConnection, profileOwnsConnection, quotaScanRoot, quotaTabOf, resolveQuotaOwner, scanMeasuresProfileStart } from '../utils/quotaOwner';
import { effectiveManualCap, isFourSharedProvider, isOAuthProvider, isSshProtocol, resolveEffectiveQuota, usesProviderApi } from '../types';
import APP from '../App.tsx?raw';
import React, { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ConnectionParams, ProviderType, ServerProfile } from '../types';
import type { QuotaTab } from '../utils/quotaOwner';
import { withQuotaAnswer } from '../utils/quotaView';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), log: vi.fn(), t: (key: string) => key }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));
vi.mock('../i18n', () => ({
    useTranslation: () => mocks.t,
    useI18n: () => ({ t: mocks.t, language: 'en' }),
    translate: (key: string) => key,
}));
vi.mock('../hooks/useActivityLog', () => ({ useActivityLog: () => ({ log: mocks.log }) }));
// Keep the real QuickConnect controls and save handlers, without signing in.
vi.mock('./OAuthConnect', () => ({
    OAuthConnect: ({ rightColumn, onConnected, disabled }: { rightColumn: React.ReactNode; onConnected: (name: string) => void; disabled?: boolean }) =>
        React.createElement('div', { 'data-sign-in-disabled': String(!!disabled) }, rightColumn,
            React.createElement('button', { onClick: () => onConnected('Account') }, 'Test OAuth sign-in')),
}));
vi.mock('./IconPickerDialog', () => ({
    IconPickerDialog: ({ onSelect, onClose }: { onSelect: (url: string) => void; onClose: () => void }) =>
        React.createElement('button', { onClick: () => { onSelect(icon); onClose(); } }, 'Test select icon'),
}));
vi.mock('./IntroHub/MyServersPanel', () => ({
    MyServersPanel: ({ onEdit }: { onEdit: (profile: ServerProfile) => void }) =>
        React.createElement('div', null, profiles.map(profile => React.createElement('button', {
            key: profile.id, onClick: () => onEdit(profile),
        }, `Edit ${profile.name}`))),
}));
vi.mock('./IntroHub/DiscoverPanel', () => ({
    DiscoverPanel: ({ onSelectProvider }: { onSelectProvider: (protocol: ProviderType) => void }) =>
        React.createElement('button', { onClick: () => onSelectProvider('ftp') }, 'Add FTP'),
}));
vi.mock('./IntroHub/PortableIsolationBanner', () => ({ PortableIsolationBanner: () => null }));

import { ConnectionScreen } from './ConnectionScreen';
import { PROVIDERS, presetNeedsUserEndpoint, resolveProfileS3Location } from '../providers/registry';
import { presetTextReferences, presetTexts, resolvePresetText } from '../providers/presetText';
import type { ProviderConfig } from '../providers/types';
import { BACKEND_SWAP_WAIT_MS, latestSettledBackendSwapToken, swapBackend, useOAuth2, type BackendSwapDetail } from '../hooks/useOAuth2';
import { connectStartFolder } from '../utils/usernameTemplate';
import { savedAccountStamp } from '../utils/savedAccountStamps';
import { savedPasswordStaysInRust } from '../utils/savedCredentialConnect';
import { IntroHub } from './IntroHub/IntroHub';
import { fixture, local, LOCAL } from './appTransfers.testkit';
import PROVIDER_COMMANDS_RS from '../../src-tauri/src/provider_commands.rs?raw';
import MY_SERVERS from './IntroHub/MyServersPanel.tsx?raw';
import CONNECTION_SCREEN from './ConnectionScreen.tsx?raw';
import USE_OAUTH2 from '../hooks/useOAuth2.ts?raw';

const icon = 'data:image/png;base64,dGVzdA==';
let profiles: ServerProfile[];
let container: HTMLDivElement;
let root: Root;
let onFormSaved: ReturnType<typeof vi.fn<() => void>>;
let onConnectSpy: ReturnType<typeof vi.fn<(overrideParams?: ConnectionParams) => void>>;
let abandoned: number;
const countAbandoned = () => { abandoned += 1; };

beforeEach(() => {
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
    localStorage.clear();
    // Every test starts from an empty vault: a test that runs alone (`-t`)
    // must not depend on the profiles an earlier one saved.
    profiles = [];
    mocks.invoke.mockReset();
    mocks.log.mockReset();
    onFormSaved = vi.fn<() => void>();
    onConnectSpy = vi.fn<(overrideParams?: ConnectionParams) => void>();
    abandoned = 0;
    window.addEventListener('aeroftp-sign-in-abandoned', countAbandoned);
    mocks.invoke.mockImplementation(async (command: string, args?: { profiles?: ServerProfile[]; expectedUserId?: number }) => {
        if (command === 'user_partitions_load_active_server_profiles') return structuredClone(profiles);
        if (command === 'user_partitions_load_active_server_profiles_scoped') return { userId: 1, profiles: structuredClone(profiles) };
        if (command === 'user_partitions_save_active_server_profiles') {
            // Every edit Save writes back to the account it read.
            expect(args!.expectedUserId).toBe(1);
            // Match the vault's JSON roundtrip, including removal of undefined fields.
            profiles = JSON.parse(JSON.stringify(args!.profiles));
            return;
        }
        if (command === 'get_credential') return 'fixture-password';
        if (command === 'fourshared_connect') return { display_name: 'Account', account_email: null };
        return null;
    });
    container = document.createElement('div');
    document.body.append(container);
    root = createRoot(container);
});

afterEach(async () => {
    window.removeEventListener('aeroftp-sign-in-abandoned', countAbandoned);
    await act(async () => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
});

async function openEditor(protocol: ProviderType, customIconUrl: string | null = icon) {
    profiles = [{
        id: 'edited', name: 'Account', host: 'example.test', port: 443, username: 'user',
        protocol, password: 'fixture-password', initialPath: '/remote', localInitialPath: '/local', customIconUrl: customIconUrl ?? undefined,
        options: { region: 'eu' },
    }, {
        id: 'other', name: 'Other', host: 'other.test', port: 22, username: 'other', protocol: 'sftp',
    }];
    await renderEditor();
}

async function renderEditor() {
    const profile = profiles[0];
    function Harness() {
        const [params, setParams] = useState<ConnectionParams>({ protocol: profile.protocol, server: '', username: '', password: '' });
        const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
        return React.createElement(ConnectionScreen, {
            connectionParams: params, quickConnectDirs: dirs, loading: false,
            onConnectionParamsChange: setParams, onQuickConnectDirsChange: setDirs,
            onConnect: onConnectSpy, editingProfile: profile, onFormSaved,
        });
    }
    await act(async () => root.render(React.createElement(Harness)));
}

function button(text: string) {
    const found = [...container.querySelectorAll('button')].find(b => b.textContent?.trim() === text);
    expect(found, `button ${text}`).toBeDefined();
    return found!;
}

async function removeIcon() {
    const remove = container.querySelector<HTMLButtonElement>('button[title="settings.removeIcon"]');
    expect(remove, 'custom icon remove button').not.toBeNull();
    await act(async () => remove!.click());
}

async function clearRemotePath() {
    const input = [...container.querySelectorAll('input')].find(i => i.value === '/remote');
    expect(input, 'remote path input').toBeDefined();
    await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, '');
        input!.dispatchEvent(new Event('input', { bubbles: true }));
    });
}

describe('QuickConnect metadata removals (#1100)', () => {
    it.each<ProviderType>(['googledrive', 'googlephotos', 'dropbox', 'onedrive', 'box', 'pcloud', 'zohoworkdrive', 'yandexdisk', 'fourshared'])(
        '%s enables Save for icon removal alone and keeps it removed after reopening', async protocol => {
            await openEditor(protocol);
            expect(button('common.save').disabled).toBe(true);
            const other = structuredClone(profiles[1]);
            await removeIcon();
            expect(button('common.save').disabled).toBe(false);
            await act(async () => button('common.save').click());
            expect(profiles[0].customIconUrl).toBeUndefined();
            expect(profiles[0]).toMatchObject({ host: 'example.test', username: 'user', initialPath: '/remote', options: { region: 'eu' } });
            expect(profiles[1]).toEqual(other);
            expect(onFormSaved).toHaveBeenCalledOnce();
            await renderEditor();
            expect(container.querySelector('button[title="settings.removeIcon"]')).toBeNull();
            expect(button('common.save').disabled).toBe(true);
        },
    );

    it.each([false, true])('persists an empty OAuth remote path (also remove icon: %s)', async alsoRemoveIcon => {
        await openEditor('pcloud');
        await clearRemotePath();
        if (alsoRemoveIcon) await removeIcon();
        expect(button('common.save').disabled).toBe(false);
        await act(async () => button('common.save').click());
        expect(profiles[0].initialPath).toBe('');
        expect(profiles[0].customIconUrl).toBe(alsoRemoveIcon ? undefined : icon);
        await renderEditor();
        expect(button('common.save').disabled).toBe(true);
        expect([...container.querySelectorAll('input')].some(i => i.value === '/remote')).toBe(false);
    });

    it('returns Save to disabled when the original icon is selected again', async () => {
        await openEditor('pcloud');
        await removeIcon();
        expect(button('common.save').disabled).toBe(false);
        await act(async () => container.querySelector<HTMLButtonElement>('button[title="settings.chooseIcon"]')!.click());
        await act(async () => button('Test select icon').click());
        expect(button('common.save').disabled).toBe(true);
    });

    it('keeps a profile without a custom icon unchanged until another field changes', async () => {
        await openEditor('pcloud', null);
        expect(button('common.save').disabled).toBe(true);
        expect(container.querySelector('button[title="settings.removeIcon"]')).toBeNull();
        await clearRemotePath();
        await act(async () => button('common.save').click());
        expect(profiles[0].customIconUrl).toBeUndefined();
    });

    it('discards icon and path removals on Cancel', async () => {
        await openEditor('pcloud');
        const before = structuredClone(profiles);
        await removeIcon();
        await clearRemotePath();
        await act(async () => button('common.cancel').click());
        expect(profiles).toEqual(before);
        expect(mocks.invoke.mock.calls.some(([command]) => command === 'user_partitions_save_active_server_profiles')).toBe(false);
        await renderEditor();
        expect(button('common.save').disabled).toBe(true);
        expect(container.querySelector('button[title="settings.removeIcon"]')).not.toBeNull();
    });

    it('also persists removals when an edited OAuth profile signs in again', async () => {
        await openEditor('pcloud');
        await removeIcon();
        await clearRemotePath();
        await act(async () => button('Test OAuth sign-in').click());
        expect(profiles[0].customIconUrl).toBeUndefined();
        expect(profiles[0].initialPath).toBe('');
        expect(profiles).toHaveLength(2);
    });

    it('persists icon removal together with a rename', async () => {
        await openEditor('pcloud');
        await removeIcon();
        const name = [...container.querySelectorAll('input')].find(i => i.value === 'Account')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(name, 'Renamed');
            name.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await act(async () => button('common.save').click());
        expect(profiles[0]).toMatchObject({ name: 'Renamed', initialPath: '/remote' });
        expect(profiles[0].customIconUrl).toBeUndefined();
    });

    it.each<ProviderType>(['ftp', 'sftp', 'webdav', 'mega', 'swift'])('%s persists removal through the standard Save', async protocol => {
        await openEditor(protocol);
        await removeIcon();
        await clearRemotePath();
        const save = button('common.save');
        expect(save.disabled).toBe(false);
        await act(async () => save.click());
        expect(profiles[0].customIconUrl).toBeUndefined();
        expect(profiles[0].initialPath).toBe('');
        expect(onFormSaved).toHaveBeenCalledOnce();
    });
});

describe('4shared and Swift share the modern QuickConnect columns', () => {
    it('Swift keeps optional endpoint settings collapsed and retains edits after closing them', async () => {
        await openEditor('swift');
        const toggle = button('connection.optionalSettings');
        expect(toggle.getAttribute('aria-expanded')).toBe('false');
        expect(container.querySelector('input[placeholder="connection.swiftAuthUrl"]')).toBeNull();
        await act(async () => toggle.click());
        const endpoint = container.querySelector<HTMLInputElement>('input[placeholder="connection.swiftAuthUrl"]')!;
        expect(endpoint.value).toBe('example.test');
        expect(endpoint.disabled).toBe(true);
        expect(container.querySelector(`label[for="${endpoint.id}"]`)?.textContent).toBe('connection.swiftAuthUrl');
        await act(async () => button('common.edit').click());
        expect(endpoint.disabled).toBe(true);
        await act(async () => button('common.cancel').click());
        expect(endpoint.disabled).toBe(true);
        await act(async () => button('common.edit').click());
        await act(async () => button('protocol.advancedUnlock').click());
        expect(endpoint.disabled).toBe(false);
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(endpoint, 'https://authenticate.blomp.com');
            endpoint.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await act(async () => toggle.click());
        expect(container.querySelector('input[placeholder="connection.swiftAuthUrl"]')).toBeNull();
        await act(async () => toggle.click());
        expect(container.querySelector<HTMLInputElement>('input[placeholder="connection.swiftAuthUrl"]')!.value).toBe('https://authenticate.blomp.com');
        expect(container.querySelector<HTMLInputElement>('input[placeholder="connection.swiftAuthUrl"]')!.disabled).toBe(false);
    });

    it.each([
        ['Blomp', { protocol: 'swift', providerId: 'blomp', host: 'https://authenticate.blomp.com' }, 1],
        ['Blomp with an overlay on', { protocol: 'swift', providerId: 'blomp', host: 'https://authenticate.blomp.com', aeroCryptOverlay: { enabled: true, kind: 'aerocrypt' } }, 0],
        ['Swift that accepts cleartext storage', { protocol: 'swift', host: 'https://keystone.example.test', options: { allowCleartextStorage: true } }, 1],
        ['Swift over HTTPS', { protocol: 'swift', host: 'https://keystone.example.test' }, 0],
        ['FTP without TLS', { protocol: 'ftp', host: 'ftp.example.test', options: { tlsMode: 'none' } }, 0],
    ] as Array<[string, Partial<ServerProfile>, number]>)('advises an overlay in the form of %s: %#', async (_name, extra, shown) => {
        profiles = [{ id: 'edited', name: 'Account', port: 443, username: 'user', password: 'fixture-password', options: {}, ...extra } as ServerProfile];
        await renderEditor();
        expect(container.querySelector<HTMLInputElement>('input[type="password"]')).not.toBeNull();
        expect((container.textContent ?? '').split('statusBar.filesInClear').length - 1).toBe(shown);
    });

    describe('the consent to sign in over plain HTTP', () => {
        const consentBox = () => [...container.querySelectorAll('label')]
            .find(l => l.textContent?.includes('connection.swiftAllowCleartextAuth'))?.querySelector('input') ?? null;
        const edit = async (host: string, options: ServerProfile['options'] = {}) => {
            profiles = [{ id: 'edited', name: 'Lab', port: 443, username: 'user', password: 'fixture-password', protocol: 'swift', host, options } as ServerProfile];
            await renderEditor();
        };
        const typeAddress = async (value: string) => {
            if (!container.querySelector('input[placeholder="connection.swiftAuthUrl"]')) {
                await act(async () => button('connection.optionalSettings').click());
                await act(async () => button('common.edit').click());
                await act(async () => button('protocol.advancedUnlock').click());
            }
            const input = container.querySelector<HTMLInputElement>('input[placeholder="connection.swiftAuthUrl"]')!;
            await act(async () => {
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
                input.dispatchEvent(new Event('input', { bubbles: true }));
            });
        };

        it.each([
            ['https', 'https://keystone.example.test'],
            ['this computer', 'http://127.0.0.1:5000'],
        ])('is not shown for %s', async (_name, host) => {
            await edit(host);
            expect(consentBox()).toBeNull();
        });

        it('is shown without opening the optional settings, and is saved once ticked', async () => {
            await edit('http://keystone.lan:5000');
            expect(consentBox()?.checked).toBe(false);
            await act(async () => consentBox()!.click());
            expect(consentBox()?.checked).toBe(true);
            await act(async () => button('common.save').click());
            expect(profiles[0].options?.allowCleartextAuth).toBe(true);
        });

        it('leaves with another server, comes back with its own, and is not saved for the other', async () => {
            await edit('http://keystone.lan:5000/v2.0', { allowCleartextAuth: true });
            expect(consentBox()?.checked).toBe(true);
            await typeAddress('http://other.lan:5000/v2.0');
            expect(consentBox()?.checked).toBe(false);
            await typeAddress('http://keystone.lan:5000/auth/v1.0');
            expect(consentBox()?.checked).toBe(true);
            await typeAddress('http://other.lan:5000');
            await act(async () => button('common.save').click());
            expect(profiles[0].host).toBe('http://other.lan:5000');
            expect(profiles[0].options?.allowCleartextAuth).toBeUndefined();
        });

        it('does not come back ticked when an https profile turns to http', async () => {
            await edit('https://keystone.lan:5000', { allowCleartextAuth: true });
            await typeAddress('http://keystone.lan:5000');
            expect(consentBox()?.checked).toBe(false);
        });

        it('takes the place of the one for the files', async () => {
            await edit('http://keystone.lan:5000');
            await typeAddress('http://keystone.lan:5000');
            expect(container.textContent).not.toContain('connection.swiftAllowCleartextStorage');
            await typeAddress('https://keystone.lan:5000');
            expect(container.textContent).toContain('connection.swiftAllowCleartextStorage');
        });
    });

    const GUIDE_URL = 'https://www.blomp.com/apps/aeroftp/';
    const guideLink = () => container.querySelector<HTMLAnchorElement>(`a[href="${GUIDE_URL}"]`);

    it.each([
        ['its auth URL', 'https://authenticate.blomp.com'],
        ['the auth URL left to the preset default', ''],
        ['the versioned auth URL of an rclone import', 'https://authenticate.blomp.com/v2.0'],
    ])('shows the Blomp guide link with a copy button for the same URL: %s', async (_name, host) => {
        profiles = [{ id: 'edited', name: 'Blomp account', port: 443, username: 'user@blomp.com',
            protocol: 'swift', providerId: 'blomp', host } as ServerProfile];
        await renderEditor();
        const link = guideLink();
        expect(link).not.toBeNull();
        expect(link!.textContent).toContain('connection.providerGuide');
        const copy = link!.parentElement!.querySelector('button');
        expect(copy).not.toBeNull();
        expect(copy!.getAttribute('aria-label')).toBe(`common.copy: ${GUIDE_URL}`);
    });

    it.each([
        ['generic OpenStack Swift', { host: 'https://keystone.example.test' }],
        ['Blomp repointed to another auth URL', { providerId: 'blomp', host: 'https://keystone.example.test' }],
        ['preset-less Swift on Blomp auth URL (header shows SWIFT)', { host: 'https://authenticate.blomp.com' }],
    ])('does not show the Blomp guide link on %s', async (_name, extra) => {
        profiles = [{ id: 'edited', name: 'Account', port: 443, username: 'user',
            protocol: 'swift', ...extra } as ServerProfile];
        await renderEditor();
        expect(guideLink()).toBeNull();
    });

    it('keeps the advice while the overlay is on without a kind: nothing is saved for it', async () => {
        profiles = [{ id: 'edited', name: 'Account', port: 443, username: 'user', password: 'fixture-password', options: {},
            protocol: 'swift', providerId: 'blomp', host: 'https://authenticate.blomp.com' } as ServerProfile];
        await renderEditor();
        const advised = () => (container.textContent ?? '').includes('statusBar.filesInClear');
        await act(async () => button('aerocryptProfile.overlaysSection').click());
        const enable = [...container.querySelectorAll('label')].find(l => l.textContent?.includes('aerocryptProfile.enable'))!;
        await act(async () => enable.click());
        expect(container.textContent).toContain('aerocryptProfile.chooseKind');
        expect(advised()).toBe(true);
        await act(async () => button('aerocryptProfile.kindNative').click());
        expect(advised()).toBe(false);
    });

    it.each<ProviderType>(['fourshared', 'swift'])('%s hydrates the actual profile name beside its icon in the right column', async protocol => {
        await openEditor(protocol);
        const columns = container.querySelector('[class~="md:grid-cols-2"]')!;
        expect(columns).not.toBeNull();
        const right = columns.lastElementChild!;
        expect(right.querySelector('input')!.value).toBe('Account');
        expect(right.querySelector('button[title="settings.chooseIcon"]')).not.toBeNull();
        expect([...right.querySelectorAll('input')].map(input => input.value)).toEqual(expect.arrayContaining(['/local', '/remote']));
        expect(container.textContent).not.toContain('connection.saveThisConnection');
    });

    it.each(['config_oauth_clients', 'config_aeroftp_oauth_settings', 'fourshared_oauth_settings'])('4shared hydrates %s and reconnects with the matching app pair', async account => {
        const previous = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) => {
            if (command === 'fourshared_has_tokens') return true;
            if (command === 'get_credential' && args.account !== 'server_edited') {
                if (args.account !== account) throw new Error(`Failed to get credential: Credential not found: ${args.account}`);
                return JSON.stringify(account === 'fourshared_oauth_settings'
                    ? { consumer_key: 'legacy-key', consumer_secret: 'legacy-secret' }
                    : { fourshared: { clientId: 'legacy-key', clientSecret: 'legacy-secret' } });
            }
            return previous(command, args);
        });
        await openEditor('fourshared');
        const key = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerKey"]')!;
        const secret = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerSecret"]')!;
        expect(key.value).toBe('legacy-key');
        expect(secret.value).toBe('legacy-secret');
        expect(secret.type).toBe('password');
        const connect = button('connection.fourshared.connectTo4shared');
        expect(connect.disabled).toBe(false);
        await act(async () => connect.click());
        expect(mocks.invoke).toHaveBeenCalledWith('fourshared_connect', { params: { consumer_key: 'legacy-key', consumer_secret: 'legacy-secret', profile_id: 'edited' } });
    });

    it('4shared retains existing tokens after an app credential read fails', async () => {
        const previous = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) => {
            if (command === 'fourshared_has_tokens') return true;
            if (command === 'get_credential' && args.account !== 'server_edited') throw new Error('Vault read failed');
            return previous(command, args);
        });
        await openEditor('fourshared');
        expect(container.textContent).toContain('connection.oauthKeysReadFailed');
        expect(container.textContent).toContain('connection.fourshared.previouslyAuthenticated');
        const key = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerKey"]')!;
        const secret = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerSecret"]')!;
        await act(async () => {
            for (const [input, value] of [[key, 'manual-key'], [secret, 'manual-secret']] as const) {
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
                input.dispatchEvent(new Event('input', { bubbles: true }));
            }
        });
        const connect = button('connection.fourshared.connectTo4shared');
        expect(connect.disabled).toBe(false);
        await act(async () => connect.click());
        expect(mocks.invoke).toHaveBeenCalledWith('fourshared_connect', { params: { consumer_key: 'manual-key', consumer_secret: 'manual-secret', profile_id: 'edited' } });
        expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain('fourshared_full_auth');
    });

    it('4shared saves profile metadata without authenticating again', async () => {
        await openEditor('fourshared');
        const name = [...container.querySelectorAll('input')].find(input => input.value === 'Account')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(name, 'Renamed');
            name.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await clearRemotePath();
        await removeIcon();
        await act(async () => button('common.save').click());
        expect(profiles[0]).toMatchObject({ id: 'edited', name: 'Renamed', initialPath: '' });
        expect(profiles[0].customIconUrl).toBeUndefined();
        expect(onFormSaved).toHaveBeenCalledOnce();
        expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain('fourshared_full_auth');
        expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain('fourshared_connect');
    });

    it("4shared checks and signs out the edited profile's own sign-in, not the shared one", async () => {
        const previous = mocks.invoke.getMockImplementation()!;
        // Only the edited profile's key holds a sign-in.
        mocks.invoke.mockImplementation(async (command: string, args?: any) =>
            command === 'fourshared_has_tokens' ? args?.profileId === 'edited' : previous(command, args));
        await openEditor('fourshared');
        expect(mocks.invoke).toHaveBeenCalledWith('fourshared_has_tokens', { profileId: 'edited' });
        // Seen as signed in: the form offers to connect with it.
        expect(button('connection.fourshared.connectTo4shared')).toBeTruthy();
        const logout = container.querySelector<HTMLButtonElement>('button[title="connection.fourshared.disconnectAccount"]')!;
        await act(async () => logout.click());
        expect(mocks.invoke).toHaveBeenCalledWith('fourshared_logout', { profileId: 'edited' });
    });

    it.each([false, true])('4shared reconnect updates the edited ID after a rename (existing tokens: %s)', async tokens => {
        const previous = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) => command === 'fourshared_has_tokens' ? tokens : previous(command, args));
        await openEditor('fourshared');
        const name = [...container.querySelectorAll('input')].find(input => input.value === 'Account')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(name, 'Renamed');
            name.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await clearRemotePath();
        await removeIcon();
        await act(async () => button(tokens ? 'connection.fourshared.connectTo4shared' : 'connection.fourshared.signInWith4shared').click());
        expect(profiles).toHaveLength(2);
        expect(profiles[0]).toMatchObject({ id: 'edited', name: 'Renamed', initialPath: '' });
        expect(profiles[0].customIconUrl).toBeUndefined();
        expect(mocks.invoke.mock.calls.some(([command]) => command === 'fourshared_full_auth')).toBe(!tokens);
    });
});

describe('A 4shared sign-in of the connection form', () => {
    afterEach(() => { vi.useRealTimers(); });

    // CodeRabbit 4577064144: "Pass the same per-attempt key to
    // `fourshared_full_auth` and `fourshared_connect`, and load the token by
    // that key instead of the singleton."
    it('signs in, connects and saves a new profile under one per-attempt key', async () => {
        profiles = [];
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({ protocol: 'fourshared', server: '', username: '', password: '' });
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params, quickConnectDirs: dirs, loading: false,
                onConnectionParamsChange: setParams, onQuickConnectDirsChange: setDirs,
                onConnect: onConnectSpy, onFormSaved,
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
        const key = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerKey"]')!;
        const secret = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerSecret"]')!;
        await act(async () => {
            for (const [input, value] of [[key, 'form-key'], [secret, 'form-secret']] as const) {
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
                input.dispatchEvent(new Event('input', { bubbles: true }));
            }
        });
        await act(async () => button('connection.fourshared.signInWith4shared').click());
        const params = (command: string) => mocks.invoke.mock.calls.find(([name]) => name === command)?.[1] as { params: { profile_id?: string } } | undefined;
        const signedInAs = params('fourshared_full_auth')?.params.profile_id;
        // The attempt's own key, never the shared singleton another form writes.
        expect(signedInAs).toMatch(/^srv_/);
        expect(params('fourshared_connect')?.params.profile_id).toBe(signedInAs);
        // The saved profile is the one that key names, so it reads that token.
        const saved = profiles.find(profile => profile.protocol === 'fourshared');
        expect(saved?.id).toBe(signedInAs);
    });

    it('moves the token a sign-in wrote to the existing profile the form saves onto', async () => {
        // An existing 4shared profile of the name the connect reports.
        profiles = [{ id: 'kept', name: 'Account', host: 'Account', port: 443, username: '', protocol: 'fourshared' } as ServerProfile];
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({ protocol: 'fourshared', server: '', username: '', password: '' });
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params, quickConnectDirs: dirs, loading: false,
                onConnectionParamsChange: setParams, onQuickConnectDirsChange: setDirs,
                onConnect: onConnectSpy, onFormSaved,
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
        const key = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerKey"]')!;
        const secret = container.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerSecret"]')!;
        await act(async () => {
            for (const [input, value] of [[key, 'form-key'], [secret, 'form-secret']] as const) {
                Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
                input.dispatchEvent(new Event('input', { bubbles: true }));
            }
        });
        await act(async () => button('connection.fourshared.signInWith4shared').click());
        const signedInAs = (mocks.invoke.mock.calls.find(([name]) => name === 'fourshared_full_auth')?.[1] as { params: { profile_id: string } }).params.profile_id;
        expect(signedInAs).not.toBe('kept');
        expect(profiles.map(profile => profile.id)).toEqual(['kept']);
        expect(mocks.invoke).toHaveBeenCalledWith('fourshared_adopt_tokens', { fromProfileId: signedInAs, toProfileId: 'kept' });
    });
});

describe('An address the user completes', () => {
    const openWebDav = async (providerId: string, host: string) => {
        profiles = [{ id: 'edited', name: 'Account', host, port: 443, username: 'me@example.com', protocol: 'webdav', providerId, password: 'fixture-password' } as ServerProfile];
        await renderEditor();
        return [...container.querySelectorAll<HTMLInputElement>('input')].find(input => input.value === host);
    };

    it('is an open field of the Dosya WebDAV form, with its help and nothing under Advanced', async () => {
        const server = await openWebDav('dosya-webdav', 'https://api.dosya.dev/webdav/');
        expect(server, 'server field').toBeDefined();
        expect(server!.readOnly || server!.disabled).toBe(false);
        expect(container.textContent).toContain('/webdav/<workspace id or name>/All/');
        const full = 'https://api.dosya.dev/webdav/ws_1/All/';
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(server, full);
            server!.dispatchEvent(new Event('input', { bubbles: true }));
        });
        await act(async () => button('common.save').click());
        expect(profiles[0].host).toBe(full);
        expect([...container.querySelectorAll('button')].some(b => b.textContent?.trim() === 'protocol.advanced')).toBe(false);
    });

    it('stays under Advanced for a preset that manages its address', async () => {
        expect(await openWebDav('koofr', 'https://app.koofr.net/dav/Koofr')).toBeUndefined();
        expect(button('protocol.advanced')).toBeDefined();
    });
});

describe('IntroHub form drafts across tab switches', () => {
    const hub = () => React.createElement(IntroHub, {
        vaultReady: true,
        connectionParams: { server: '', username: '', password: '' },
        quickConnectDirs: { remoteDir: '', localDir: '' }, loading: false,
        onConnectionParamsChange: vi.fn(), onQuickConnectDirsChange: vi.fn(), onConnect: vi.fn(),
        onSavedServerConnect: vi.fn(async () => {}), onSkipToFileManager: vi.fn(),
    });
    async function openHub(change: Record<string, unknown> = {}) {
        profiles = ['First', 'Second'].map((name, index) => ({
            id: `profile-${index}`, name, host: `${index}.example.test`, port: 21,
            username: `user-${index}`, protocol: 'ftp', password: 'fixture-password',
            initialPath: `/remote-${index}`, localInitialPath: `/local-${index}`, customIconUrl: icon,
            ...(index === 0 ? change : {}),
        }));
        await act(async () => root.render(hub()));
    }
    const activeForm = () => container.querySelector<HTMLElement>('[data-form-tab-id]:not([hidden])')!;
    async function selectTab(label: string) {
        const tab = [...container.querySelectorAll('span')].find(element => element.textContent === label);
        expect(tab, `tab ${label}`).toBeDefined();
        await act(async () => tab!.click());
    }
    async function type(input: HTMLInputElement, value: string) {
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
            input.dispatchEvent(new Event('input', { bubbles: true }));
        });
    }

    async function closeTab(label: string) {
        const tab = [...container.querySelectorAll('span')].find(element => element.textContent === label)!.parentElement!;
        await act(async () => tab.querySelector<HTMLButtonElement>('button[title="common.close"]')!.click());
    }
    async function answer(label: string) {
        const choice = [...container.querySelectorAll<HTMLButtonElement>('[role="alertdialog"] button')].find(element => element.textContent === label);
        expect(choice, label).toBeDefined();
        await act(async () => choice!.click());
    }

    it('blurs behind the page, not on it: a blurred page would hold the dialogs opened from it', async () => {
        await openHub();
        const page = container.firstElementChild!;
        expect(page.querySelector(':scope > [class*="backdrop-blur"]')).not.toBeNull();
        for (let holder: Element | null = button('Edit First'); holder && holder !== container; holder = holder.parentElement) {
            expect(holder.className).not.toMatch(/backdrop-blur/);
        }
    });

    it('preserves independent edit drafts and revealed passwords across two tabs and My Servers', async () => {
        await openHub();
        await act(async () => button('Edit First').click());
        const first = activeForm();
        const name = [...first.querySelectorAll('input')].find(input => input.value === 'First')!;
        await type(name, 'First draft');
        const path = [...first.querySelectorAll('input')].find(input => input.value === '/remote-0')!;
        await type(path, '/different-folder');
        await act(async () => first.querySelector<HTMLButtonElement>('button[title="settings.removeIcon"]')!.click());
        const password = first.querySelector<HTMLInputElement>('input[type="password"]')!;
        const eye = password.parentElement!.querySelector<HTMLButtonElement>('button')!;
        await act(async () => eye.click());
        expect(password.type).toBe('text');
        const within = (text: string) => [...first.querySelectorAll('button')].find(element => element.textContent?.trim() === text)!;
        await act(async () => within('aerocryptProfile.overlaysSection').click());
        const overlayPath = first.querySelector<HTMLInputElement>('input[placeholder="/"]')!;
        await type(overlayPath, '/different-folder/crypt');
        const enableCrypt = [...first.querySelectorAll('label')].find(element => element.textContent?.includes('aerocryptProfile.enable'))!;
        await act(async () => enableCrypt.click());
        await act(async () => within('aerocryptProfile.kindRclone').click());
        await act(async () => button('Edit Second').click());
        const second = activeForm();
        const secondUser = [...second.querySelectorAll('input')].find(input => input.value === 'user-1')!;
        await type(secondUser, 'second-draft');
        await selectTab('First draft');
        expect(activeForm()).toBe(first);
        expect(name.value).toBe('First draft');
        expect(path.value).toBe('/different-folder');
        expect(password.type).toBe('text');
        expect(first.querySelector('button[title="settings.removeIcon"]')).toBeNull();
        expect(overlayPath.value).toBe('/different-folder/crypt');
        expect(enableCrypt.querySelector('[role="checkbox"]')!.getAttribute('aria-checked')).toBe('true');
        expect(within('aerocryptProfile.kindRclone').className).toContain('border-emerald-500');
        await selectTab('introHub.tab.myServers');
        await selectTab('First draft');
        expect(activeForm()).toBe(first);
        expect(path.value).toBe('/different-folder');
        await selectTab('Second');
        expect(activeForm()).toBe(second);
        expect(secondUser.value).toBe('second-draft');
        expect(profiles[0].name).toBe('First');
    });

    it('keeps a new profile name, credentials and paths until the tab is closed', async () => {
        await openHub();
        await selectTab('introHub.tab.discover');
        await act(async () => button('Add FTP').click());
        const draft = activeForm();
        const name = draft.querySelector<HTMLInputElement>('input[placeholder="ftp"]')!;
        expect(name).toBeDefined();
        await type(name, 'New backup');
        const user = [...draft.querySelectorAll('input')].find(input => input.placeholder === 'connection.usernamePlaceholder')!;
        expect(user).toBeDefined();
        await type(user, 'backup-user');
        await act(async () => button('Edit First').click());
        await selectTab('New backup');
        expect(activeForm()).toBe(draft);
        expect(name.value).toBe('New backup');
        expect(user.value).toBe('backup-user');
        // Closing releases the form and all its transient secret state.
        const tab = [...container.querySelectorAll('span')].find(element => element.textContent === 'New backup')!.parentElement!;
        await act(async () => tab.querySelector<HTMLButtonElement>('button[title="common.close"]')!.click());
        // Not without asking: what was typed is not saved yet.
        expect(draft.isConnected).toBe(true);
        expect(activeForm()).toBe(draft);
        await answer('modalGuard.discardAndClose');
        expect(draft.isConnected).toBe(false);
    });

    it('closes an edit at once when nothing was changed', async () => {
        await openHub();
        await act(async () => button('Edit First').click());
        const form = activeForm();
        const eye = form.querySelector<HTMLInputElement>('input[type="password"]')!.parentElement!.querySelector<HTMLButtonElement>('button')!;
        await act(async () => {
            eye.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
            eye.click();
        });
        await closeTab('First');
        expect(container.querySelector('[role="alertdialog"]')).toBeNull();
        expect(form.isConnected).toBe(false);
    });

    it.each([
        ['ftp'], ['ftps'], ['sftp'], ['webdav', 'koofr'], ['webdav', 'nextcloud'], ['s3', 'cloudflare-r2'], ['s3', 'aws-s3'], ['s3', 'telnyx'],
        ['azure'], ['swift', 'blomp'], ['mega'], ['filen'], ['internxt'], ['proton'], ['github'], ['gitlab'], ['koofr'], ['filelu'], ['fourshared'],
        ['googledrive'], ['dropbox'], ['onedrive'], ['box'], ['pcloud'], ['zohoworkdrive'], ['twake'], ['peer'], ['mtp'], ['imagekit'], ['uploadcare'],
    ])('does not ask about a %s %s profile that was only looked at', async (protocol, providerId?: string) => {
        await openHub({ protocol, providerId, password: undefined, hasStoredCredential: true });
        await act(async () => button('Edit First').click());
        const form = activeForm();
        await act(async () => { form.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true })); });
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
        await closeTab('First');
        expect(container.querySelector('[role="alertdialog"]')).toBeNull();
        expect(form.isConnected).toBe(false);
    });

    it('asks about an AeroShare friend whose icon was removed', async () => {
        await openHub({ protocol: 'peer', password: undefined, options: { peerLocalFolder: '/shared' } });
        await act(async () => button('Edit First').click());
        const form = activeForm();
        const remove = form.querySelector<HTMLButtonElement>('button[title="settings.removeIcon"]');
        expect(remove).not.toBeNull();
        await act(async () => remove!.click());
        await closeTab('First');
        expect(form.isConnected).toBe(true);
        await answer('common.save');
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 0)); });
        expect(form.isConnected).toBe(false);
        expect(profiles[0].customIconUrl).toBeUndefined();
    });

    it('offers to save an edit when its tab is closed, and saves it', async () => {
        await openHub();
        await act(async () => button('Edit First').click());
        const form = activeForm();
        const name = [...form.querySelectorAll('input')].find(input => input.value === 'First')!;
        await type(name, 'Renamed');
        await selectTab('introHub.tab.myServers');
        await closeTab('Renamed');
        expect(activeForm()).toBe(form);
        await answer('modalGuard.keepEditing');
        expect(form.isConnected).toBe(true);
        expect(name.value).toBe('Renamed');
        expect(profiles[0].name).toBe('First');
        await closeTab('Renamed');
        await answer('common.save');
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 0)); });
        expect(form.isConnected).toBe(false);
        expect(profiles.map(profile => profile.name)).toEqual(['Renamed', 'Second']);
    });

    it('does not ask about the GitHub App IDs that the form reads by itself', async () => {
        let read = (_: unknown) => {};
        const answered = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: unknown) =>
            command === 'github_get_app_credentials' ? new Promise(resolve => { read = resolve; }) : answered(command, args));
        await openHub({ protocol: 'github', password: undefined, options: { githubAuthMode: 'app' } });
        await act(async () => button('Edit First').click());
        const form = activeForm();
        await act(async () => { form.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true })); });
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
        await act(async () => { read({ app_id: '1', installation_id: '2' }); await new Promise(resolve => setTimeout(resolve, 20)); });
        await closeTab('First');
        expect(container.querySelector('[role="alertdialog"]')).toBeNull();
        expect(form.isConnected).toBe(false);
    });

    it('takes no change to a form while its save runs', async () => {
        await openHub();
        await act(async () => button('Edit First').click());
        const form = activeForm();
        const name = [...form.querySelectorAll('input')].find(input => input.value === 'First')!;
        await type(name, 'Renamed');
        let write = (_: 'ok' | 'refused') => {};
        const answered = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: unknown) => {
            if (command === 'user_partitions_save_active_server_profiles') {
                await new Promise<void>((resolve, reject) => { write = how => how === 'ok' ? resolve() : reject(new Error('refused')); });
            }
            return answered(command, args);
        });
        const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 0)); });
        const closed = () => !!name.closest('[inert]');
        await closeTab('Renamed');
        await answer('common.save');
        await settle();
        expect(closed()).toBe(true);
        // Closing the tab again asks nothing, and a second save does not start.
        const saves = () => mocks.invoke.mock.calls.filter(([command]) => command === 'user_partitions_save_active_server_profiles').length;
        const started = saves();
        await closeTab('Renamed');
        expect(container.querySelector('[role="alertdialog"]')).toBeNull();
        await act(async () => form.querySelector<HTMLButtonElement>('button[data-form-save]')!.click());
        await settle();
        expect(saves()).toBe(started);
        expect(closed()).toBe(true);
        // A save that fails gives the form back, with what was typed.
        await act(async () => write('refused'));
        await settle();
        expect(closed()).toBe(false);
        expect(name.value).toBe('Renamed');
        await act(async () => [...container.querySelectorAll('button')].find(b => b.textContent === 'common.ok')?.click());
        await closeTab('Renamed');
        await answer('common.save');
        await settle();
        await act(async () => write('ok'));
        await settle();
        expect(form.isConnected).toBe(false);
        expect(profiles[0].name).toBe('Renamed');
    });

    it('asks about a 4shared key that was typed, and offers no Save, which would not store it', async () => {
        await openHub({ protocol: 'fourshared', password: undefined, hasStoredCredential: true });
        await act(async () => button('Edit First').click());
        const form = activeForm();
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
        await type(form.querySelector<HTMLInputElement>('input[placeholder="connection.fourshared.enterConsumerKey"]')!, 'typed-key');
        await closeTab('First');
        expect(form.isConnected).toBe(true);
        const choices = [...container.querySelectorAll('[role="alertdialog"] button')].map(element => element.textContent);
        expect(choices).toEqual(['modalGuard.keepEditing', 'modalGuard.discardAndClose']);
    });
});

describe('Puter WebDAV credential guidance and Advanced Server override', () => {
    async function renderPuterNewConnection() {
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: 'webdav',
                providerId: 'puter-webdav',
                server: '',
                username: '',
                password: '',
            });
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: setParams,
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
    }

    it('renders username and password helpText for puter-webdav', async () => {
        await renderPuterNewConnection();
        const text = container.textContent || '';
        expect(text).toContain('API token');
        expect(text).toContain('not your email');
        expect(text).not.toContain('-token');
    });
});

describe('a preset text names the controls its form renders', () => {
    // A label that is not its key: a text left unresolved, or resolved to a
    // key with no translation, cannot pass for the label the form shows.
    const label = (key: string) => `[${key}]`;
    const identity = mocks.t;
    beforeEach(() => { mocks.t = label; });
    afterEach(() => { mocks.t = identity; });

    /** The connection parameters the form last handed up. */
    let handedUp: ConnectionParams | undefined;

    async function renderPreset(provider: ProviderConfig) {
        handedUp = undefined;
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: provider.protocol as ProviderType,
                providerId: provider.id,
                server: '',
                username: '',
                password: '',
            });
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: (next: ConnectionParams) => { handedUp = next; setParams(next); },
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
    }

    /** Open what a user opens to follow the steps: the setup box, Advanced,
     *  and the Edit, Edit anyway unlock of a preset endpoint. Returns every
     *  label and button seen on the way: Edit is gone once it is pressed. */
    async function openEverything() {
        const seen = new Set<string>();
        const look = () => container.querySelectorAll('label, button')
            .forEach(element => seen.add(element.textContent?.trim() || ''));
        for (const expander of container.querySelectorAll<HTMLButtonElement>('button[aria-expanded="false"]')) {
            await act(async () => expander.click());
        }
        for (const name of ['protocol.advanced', 'common.edit', 'protocol.advancedUnlock'].map(label)) {
            look();
            const found = [...container.querySelectorAll('button')].find(b => b.textContent?.trim() === name);
            if (found) await act(async () => found.click());
        }
        look();
        return [...seen];
    }

    const referring = PROVIDERS.filter(provider =>
        presetTexts(provider).some(({ text }) => presetTextReferences(text).length > 0));

    it.each(referring.map(provider => [provider.id, provider] as const))('%s', async (_id, provider) => {
        await renderPreset(provider);
        const controls = await openEverything();
        const shown = [
            container.textContent || '',
            ...[...container.querySelectorAll('input')].map(input => input.placeholder),
        ].join('\n');
        // Each text reaches the form resolved: no reference is left raw.
        expect(shown).not.toMatch(/\{(?:ui|field):/);
        // Each control a text names is one this form shows, under that name.
        for (const { where, text } of presetTexts(provider)) {
            for (const reference of presetTextReferences(text)) {
                const name = resolvePresetText(`{${reference.kind}:${reference.key}}`, provider, label);
                expect(controls.some(control => control.includes(name)), `${provider.id} ${where}: ${name}`).toBe(true);
            }
        }
        // The setup steps are all shown, resolved (a field's help can be
        // replaced by the form's own, as the Filen bridges do).
        for (const step of provider.setupInstructions || []) {
            expect(shown).toContain(resolvePresetText(step, provider, label));
        }
    });

    it('unlocks the S3Drive endpoint with the steps its setup text gives', async () => {
        const s3drive = PROVIDERS.find(provider => provider.id === 's3drive')!;
        await renderPreset(s3drive);
        await act(async () => button(label('protocol.advanced')).click());
        const endpoint = [...container.querySelectorAll('label')]
            .find(element => element.textContent?.trim() === label('protocol.s3Endpoint'))!
            .closest('div')!.parentElement!.querySelector<HTMLInputElement>('input')!;
        expect(endpoint.disabled).toBe(true);
        await act(async () => button(label('common.edit')).click());
        await act(async () => button(label('protocol.advancedUnlock')).click());
        expect(endpoint.disabled).toBe(false);
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(endpoint, 'gateway.storjshare.io');
            endpoint.dispatchEvent(new Event('input', { bubbles: true }));
        });
        expect(endpoint.value).toBe('gateway.storjshare.io');
        // The edit reached the connection, not only the input element.
        expect(handedUp?.options?.endpoint).toBe('gateway.storjshare.io');
    });

    it('takes a custom Filen S3 port in the endpoint its setup text names', async () => {
        const filen = PROVIDERS.find(provider => provider.id === 'filen-desktop-s3')!;
        const step = filen.setupInstructions!
            .map(text => resolvePresetText(text, filen, label))
            .find(text => text.startsWith('On a custom port'))!;
        expect(step).toContain(`open ${label('protocol.advanced')}, press ${label('common.edit')} and ${label('protocol.advancedUnlock')}, and enter in ${label('protocol.s3Endpoint')}`);
        await renderPreset(filen);
        await act(async () => button(label('protocol.advanced')).click());
        const endpoint = [...container.querySelectorAll('label')]
            .find(element => element.textContent?.trim() === label('protocol.s3Endpoint'))!
            .closest('div')!.parentElement!.querySelector<HTMLInputElement>('input')!;
        expect(endpoint.disabled).toBe(true);
        await act(async () => button(label('common.edit')).click());
        await act(async () => button(label('protocol.advancedUnlock')).click());
        expect(endpoint.disabled).toBe(false);
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(endpoint, 'http://local.s3.filen.io:1801');
            endpoint.dispatchEvent(new Event('input', { bubbles: true }));
        });
        // What connect sends: the connection's endpoint, as typed.
        expect(handedUp?.options?.endpoint).toBe('http://local.s3.filen.io:1801');
        // What Fetch sends: the same scheme and port, not the preset default.
        const previous = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) =>
            command === 'provider_discover_targets' ? [] : previous(command, args));
        const fetch = [...container.querySelectorAll('button')]
            .find(element => element.textContent?.includes(label('connection.discovery.fetch')))!;
        await act(async () => fetch.click());
        const discovery = mocks.invoke.mock.calls
            .filter(([command]) => command === 'provider_discover_targets')
            .map(([, args]) => (args as { params: { endpoint?: string } }).params);
        expect(discovery).toHaveLength(1);
        expect(discovery[0].endpoint).toBe('http://local.s3.filen.io:1801');
    });

    it('takes a custom Filen WebDAV port in the field its setup text names', async () => {
        const filen = PROVIDERS.find(provider => provider.id === 'filen-desktop-webdav')!;
        const step = filen.setupInstructions!
            .map(text => resolvePresetText(text, filen, label))
            .find(text => text.startsWith('On a custom port'))!;
        expect(step).toContain(`open ${label('protocol.advanced')}, press ${label('common.edit')} and ${label('protocol.advancedUnlock')}, and set ${label('connection.port')}`);
        await renderPreset(filen);
        await act(async () => button(label('protocol.advanced')).click());
        const port = [...container.querySelectorAll('label')]
            .find(element => element.textContent?.trim() === label('connection.port'))!
            .parentElement!.querySelector<HTMLInputElement>('input')!;
        expect(port.disabled).toBe(true);
        await act(async () => button(label('common.edit')).click());
        await act(async () => button(label('protocol.advancedUnlock')).click());
        expect(port.disabled).toBe(false);
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(port, '1901');
            port.dispatchEvent(new Event('input', { bubbles: true }));
        });
        expect(handedUp?.port).toBe(1901);
    });

    it('shows what the Filen S3 server refuses in the access key and in the secret', async () => {
        mocks.t = ((key: string, values?: { rejected?: string }) => values?.rejected ? `[${key}] ${values.rejected}` : `[${key}]`) as typeof mocks.t;
        await renderPreset(PROVIDERS.find(provider => provider.id === 'filen-desktop-s3')!);
        const rules = [...container.querySelectorAll('p')].map(p => p.textContent!).filter(text => text.startsWith(label('connection.filenBridgeCredentialRules')));
        expect(rules).toHaveLength(2);
        for (const symbol of '/+=') {
            expect(rules[0]).toContain(symbol);
            expect(rules[1]).not.toContain(symbol);
        }
    });

    it('asks for the Filen S3 bucket with the Fetch button the form shows', async () => {
        const filen = PROVIDERS.find(provider => provider.id === 'filen-desktop-s3')!;
        await renderPreset(filen);
        const placeholders = [...container.querySelectorAll('input')].map(input => input.placeholder);
        expect(placeholders).toContain(`Press ${label('connection.discovery.fetch')} to list your folders`);
        expect([...container.querySelectorAll('button')].some(b => b.textContent?.includes(label('connection.discovery.fetch')))).toBe(true);
    });
});

describe('an S3 endpoint the user must type is in the main form, not under Advanced', () => {
    async function renderS3(provider: ProviderConfig) {
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: 's3', providerId: provider.id, server: '', username: '', password: '',
            });
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: setParams,
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
    }

    const withEndpoint = PROVIDERS.filter(provider => provider.protocol === 's3'
        && (provider.fields?.some(field => field.key === 'endpoint') || provider.defaults?.endpoint || provider.defaults?.endpointTemplate));

    it.each(withEndpoint.map(provider => [provider.id, provider] as const))('%s', async (_id, provider) => {
        await renderS3(provider);
        const label = provider.fields?.find(field => field.key === 'endpoint')?.label || 'protocol.s3Endpoint';
        const shown = [...container.querySelectorAll('label')].some(element => element.textContent?.trim() === label);
        expect(shown, `${provider.id}: ${label} before Advanced`).toBe(!!provider.isGeneric || presetNeedsUserEndpoint(provider));
    });
});

describe('Fetch asks for the S3 endpoint before it can list buckets', () => {
    let handed: ConnectionParams | undefined;
    async function renderS3(provider: ProviderConfig, filled: Partial<ConnectionParams> = {}) {
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: 's3', providerId: provider.id, server: '', username: 'key', password: 'secret', ...filled,
            });
            handed = params;
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: setParams,
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
    }
    const fetchButton = () => [...container.querySelectorAll('button')]
        .find(element => element.textContent?.includes('connection.discovery.fetch'))!;
    const asksForEndpoint = () => container.textContent?.includes('toast.fillEndpointCreds');
    const discoveries = () => mocks.invoke.mock.calls.filter(([command]) => command === 'provider_discover_targets');

    // The endpoint is typed, or built from an account ID that is typed (R2).
    const typed = PROVIDERS.filter(provider => provider.protocol === 's3' && !provider.isGeneric
        && (presetNeedsUserEndpoint(provider) || provider.fields?.some(field => field.key === 'accountId')));

    it('covers the presets whose endpoint comes from the user', () => {
        expect(typed.map(provider => provider.id).sort()).toEqual(
            ['backblaze', 'cloudflare-r2', 'idrive-e2', 'minio', 'neon-s3', 'oracle-cloud', 'storj']);
    });

    it.each(typed.map(provider => [provider.id, provider] as const))('%s: blocked while empty, open once filled in', async (_id, provider) => {
        await renderS3(provider);
        expect(fetchButton().disabled).toBe(true);
        expect(asksForEndpoint()).toBe(true);
        await act(async () => fetchButton().click());
        expect(discoveries()).toHaveLength(0);

        await act(async () => root.unmount());
        root = createRoot(container);
        await renderS3(provider, { options: { endpoint: 'https://s3.example.test', accountId: 'account' } });
        expect(fetchButton().disabled).toBe(false);
        expect(asksForEndpoint()).toBe(false);
    });

    it.each(typed.map(provider => [provider.id, provider] as const))('%s: the bucket comes after the field it needs', async (_id, provider) => {
        await renderS3(provider);
        const needed = provider.fields!.find(field => field.key === 'accountId')
            ?? provider.fields!.find(field => field.key === 'endpoint')!;
        const labels = [...container.querySelectorAll('label')].map(element => element.textContent?.trim() || '');
        const at = labels.findIndex(text => text.startsWith(needed.label!));
        const bucket = labels.indexOf(provider.fields!.find(field => field.key === 'bucket')!.label!);
        expect(at).toBeGreaterThanOrEqual(0);
        expect(bucket).toBeGreaterThan(at);
    });

    const r2 = PROVIDERS.find(provider => provider.id === 'cloudflare-r2')!;
    const accountIdInput = () => [...container.querySelectorAll('label')]
        .find(element => element.textContent?.trim().startsWith(r2.fields!.find(field => field.key === 'accountId')!.label!))!
        .parentElement!.parentElement!.querySelector<HTMLInputElement>('input')!;
    const type = (input: HTMLInputElement, value: string) => act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
    });

    it.each(['', '   '])('closes again when the R2 account ID is cleared to "%s", and drops the host it built', async (cleared) => {
        await renderS3(r2);
        await type(accountIdInput(), 'account');
        expect(handed?.options?.endpoint).toBe('account.r2.cloudflarestorage.com');
        expect(fetchButton().disabled).toBe(false);

        await type(accountIdInput(), cleared);
        expect(handed?.options?.endpoint).toBe('');
        expect(fetchButton().disabled).toBe(true);
        expect(asksForEndpoint()).toBe(true);
        await act(async () => fetchButton().click());
        expect(discoveries()).toHaveLength(0);
    });

    it('does not fall back to the server an imported R2 profile came with once the account ID is cleared', async () => {
        await renderS3(r2, { server: 'imported.r2.cloudflarestorage.com' });
        expect(fetchButton().disabled).toBe(false);
        await type(accountIdInput(), 'other');
        expect(handed?.options?.endpoint).toBe('other.r2.cloudflarestorage.com');

        await type(accountIdInput(), '');
        expect(handed?.server).toBe('');
        expect(resolveProfileS3Location(r2.id, handed?.options, handed?.server).endpoint).toBeNull();
        expect(fetchButton().disabled).toBe(true);
        await act(async () => fetchButton().click());
        expect(discoveries()).toHaveLength(0);
    });

    it('stays open for an R2 endpoint that came without an account ID', async () => {
        await renderS3(r2, { options: { endpoint: 'https://r2.example.test' } });
        expect(accountIdInput().value).toBe('');
        expect(fetchButton().disabled).toBe(false);
    });

    it('stays closed when the R2 endpoint is unlocked with no account ID', async () => {
        await renderS3(r2);
        const edit = [...accountIdInput().parentElement!.parentElement!.querySelectorAll('button')]
            .find(element => element.textContent?.includes('common.edit'))!;
        await act(async () => edit.click());
        expect(handed?.options?.endpoint).toBe('');
        expect(fetchButton().disabled).toBe(true);
    });

    it('takes the endpoint an imported profile carries in its server', async () => {
        await renderS3(PROVIDERS.find(provider => provider.id === 'minio')!, { server: 'minio.example.test' });
        expect(fetchButton().disabled).toBe(false);
    });

    it.each(['amazon-s3', 'custom-s3', 'tigris', 'wasabi'])('%s needs nothing typed', async (id) => {
        const provider = PROVIDERS.find(candidate => candidate.id === id)!;
        await renderS3(provider, { options: { region: provider.fields?.find(field => field.key === 'region')?.options?.[0]?.value ?? 'eu-west-1' } });
        expect(fetchButton().disabled).toBe(false);
        expect(asksForEndpoint()).toBe(false);
    });
});

describe('the S3 Advanced menu holds Path-Style URLs on every preset that shows an endpoint row', () => {
    async function renderS3(provider: ProviderConfig) {
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: 's3', providerId: provider.id, server: '', username: '', password: '',
            });
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: setParams,
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
    }

    const labels = () => [...container.querySelectorAll('label')].map(element => element.textContent?.trim() || '');
    const countLabel = (text: string) => labels().filter(label => label === text).length;
    const endpointLabel = (provider: ProviderConfig) =>
        provider.fields?.find(field => field.key === 'endpoint')?.label || 'protocol.s3Endpoint';

    // Presets whose endpoint the user must type per account/branch: the
    // endpoint stays in the main form, Path-Style moves under Advanced.
    const userEndpointPresets = ['neon-s3', 'backblaze', 'oracle-cloud', 'storj']
        .map(id => PROVIDERS.find(provider => provider.id === id)!);

    it.each(userEndpointPresets.map(provider => [provider.id, provider] as const))(
        '%s keeps its endpoint in the main form and moves Path-Style under Advanced', async (_id, provider) => {
            await renderS3(provider);
            const label = endpointLabel(provider);
            expect(countLabel(label), `${provider.id}: endpoint in main form`).toBe(1);
            expect(countLabel('protocol.pathStyle'), `${provider.id}: Path-Style hidden before Advanced`).toBe(0);
            await act(async () => button('protocol.advanced').click());
            expect(countLabel('protocol.pathStyle'), `${provider.id}: Path-Style inside Advanced`).toBe(1);
            // No unlock-gated endpoint override inside Advanced: the endpoint is
            // already editable in the main form, so exactly one endpoint label.
            expect(countLabel(label), `${provider.id}: no endpoint copy inside Advanced`).toBe(1);
            // And Path-Style URLs is not locked behind Edit + Unlock here:
            // the gate only guards an endpoint managed under Advanced.
            const pathStyleBox = [...container.querySelectorAll('label')]
                .find(element => element.textContent?.trim() === 'protocol.pathStyle')
                ?.querySelector('[role="checkbox"]');
            expect(pathStyleBox?.getAttribute('aria-disabled'), `${provider.id}: Path-Style enabled without Edit`).toBe('false');
            const editButtons = [...container.querySelectorAll('button')]
                .filter(element => element.textContent?.trim() === 'common.edit');
            expect(editButtons, `${provider.id}: no Edit gate on a main-form endpoint`).toHaveLength(0);
        },
    );

    it('filebase keeps Advanced with the locked endpoint and Path-Style inside', async () => {
        const filebase = PROVIDERS.find(provider => provider.id === 'filebase')!;
        await renderS3(filebase);
        const label = endpointLabel(filebase);
        expect(countLabel(label), 'filebase: endpoint hidden before Advanced').toBe(0);
        expect(countLabel('protocol.pathStyle'), 'filebase: Path-Style hidden before Advanced').toBe(0);
        await act(async () => button('protocol.advanced').click());
        expect(countLabel(label), 'filebase: endpoint inside Advanced').toBe(1);
        expect(countLabel('protocol.pathStyle'), 'filebase: Path-Style inside Advanced').toBe(1);
        const endpoint = [...container.querySelectorAll('label')]
            .find(element => element.textContent?.trim() === label)!
            .closest('div')!.parentElement!.querySelector<HTMLInputElement>('input')!;
        expect(endpoint.disabled, 'filebase: preset endpoint locked until Edit + Unlock').toBe(true);
    });

    it('neon-s3 stacks Region and S3 Endpoint full width instead of a half-width row', async () => {
        const neon = PROVIDERS.find(provider => provider.id === 'neon-s3')!;
        await renderS3(neon);
        const regionLabel = [...container.querySelectorAll('label')]
            .find(element => element.textContent?.trim() === (neon.fields!.find(field => field.key === 'region')!.label || 'protocol.region'))!;
        const row = regionLabel.parentElement!.parentElement!;
        expect(row.className).not.toContain('grid-cols-2');
        expect(row.className).toContain('space-y-3');
        // Both fields are main-form controls in that row: region select plus endpoint input.
        expect(row.querySelectorAll('select').length).toBe(1);
        expect(row.querySelectorAll('input').length).toBe(1);
    });
});

describe('LifetimeCloud WebDAV credential helpText and overlay defaults', () => {
    it('renders username and password helpText for lifetimecloud and keeps crypt overlay opt-in', async () => {
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: 'webdav',
                providerId: 'lifetimecloud',
                server: '',
                username: '',
                password: '',
            });
            const [dirs, setDirs] = useState({ remoteDir: '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: setParams,
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
        const text = container.textContent || '';
        expect(text).toContain('Used to fill https://lifetimecloud.me/dav/{username}/ automatically');
        expect(text).toContain('Profile > Enable WebDAV > Generate WebDAV token (not your LifetimeCloud account password)');
        expect(container.querySelector('input[placeholder="connection.passwordPlaceholder"]')).not.toBeNull();
    });
});

describe('A crypt overlay folder the user name cannot fill', () => {
    it('shows the refusal and blocks Save until the user name fills it', async () => {
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: 'webdav',
                server: 'https://cloud.example.test',
                username: '',
                password: 'p',
            });
            const [dirs, setDirs] = useState({ remoteDir: '/remote.php/dav/files/{username}/', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: setParams,
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
        const buttons = () => [...container.querySelectorAll('button')];
        await act(async () => buttons().find(b => b.textContent?.trim() === 'aerocryptProfile.overlaysSection')!.click());
        const enable = [...container.querySelectorAll('label')].find(l => l.textContent?.includes('aerocryptProfile.enable'))!;
        await act(async () => enable.click());
        // Blank user name: the overlay would anchor at a folder named after the
        // placeholder, so the form shows the refusal.
        expect(container.textContent).toContain(USERNAME_TEMPLATE_UNRESOLVED);
        // A user name that fills the folder clears it.
        const user = container.querySelector<HTMLInputElement>('input[placeholder="connection.usernamePlaceholder"]')
            ?? [...container.querySelectorAll<HTMLInputElement>('input[type="text"]')].find(i => i.value === '')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(user, 'alice');
            user.dispatchEvent(new Event('input', { bubbles: true }));
        });
        expect(container.textContent).not.toContain(USERNAME_TEMPLATE_UNRESOLVED);
    });

    it('checks a relative Overlays Path on the scope it saves, under the templated Remote Path', async () => {
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({
                protocol: 'webdav',
                server: 'https://cloud.example.test',
                // A backslash cannot fill a folder path: the scope keeps the placeholder.
                username: 'DOMAIN\\alice',
                password: 'p',
            });
            const [dirs, setDirs] = useState({ remoteDir: '/files/{username}/', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params,
                quickConnectDirs: dirs,
                loading: false,
                onConnectionParamsChange: setParams,
                onQuickConnectDirsChange: setDirs,
                onConnect: vi.fn(),
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
        const buttons = () => [...container.querySelectorAll('button')];
        await act(async () => buttons().find(b => b.textContent?.trim() === 'aerocryptProfile.overlaysSection')!.click());
        const enable = [...container.querySelectorAll('label')].find(l => l.textContent?.includes('aerocryptProfile.enable'))!;
        await act(async () => enable.click());
        const overlayPath = container.querySelector<HTMLInputElement>('input[placeholder="/"]')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(overlayPath, 'crypt');
            overlayPath.dispatchEvent(new Event('input', { bubbles: true }));
        });
        // `crypt` alone holds no placeholder, but it is saved as
        // `/files/{username}/crypt`, which the backend refuses to unlock.
        expect(overlayPath.value).toBe('crypt');
        expect(container.textContent).toContain(USERNAME_TEMPLATE_UNRESOLVED);
        const save = () => [...container.querySelectorAll('button')].find(b => ['common.save', 'common.connect'].includes(b.textContent?.trim() ?? ''))!;
        expect(save().disabled).toBe(true);
        // A user name that fills the folder clears the refusal and enables Save.
        const user = [...container.querySelectorAll<HTMLInputElement>('input')].find(i => i.value === 'DOMAIN\\alice')!;
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(user, 'alice');
            user.dispatchEvent(new Event('input', { bubbles: true }));
        });
        expect(container.textContent).not.toContain(USERNAME_TEMPLATE_UNRESOLVED);
        expect(save().disabled).toBe(false);
    });

    it('lets an OAuth sign-in write nothing while the overlay folder is unresolved', async () => {
        // An OAuth profile has no user name, so a `{username}` folder cannot be filled.
        profiles = [{
            id: 'edited', name: 'Account', host: '', port: 443, username: '',
            protocol: 'googledrive', initialPath: '/vault/{username}', localInitialPath: '/local',
        }];
        await renderEditor();
        await act(async () => button('aerocryptProfile.overlaysSection').click());
        const enable = [...container.querySelectorAll('label')].find(l => l.textContent?.includes('aerocryptProfile.enable'))!;
        await act(async () => enable.click());
        expect(container.textContent).toContain(USERNAME_TEMPLATE_UNRESOLVED);
        const before = structuredClone(profiles);
        mocks.invoke.mockClear();
        await act(async () => button('Test OAuth sign-in').click());
        const writes = mocks.invoke.mock.calls.map(([command]) => command)
            .filter(command => /save_active_server_profiles|store_credential|credential_store|aerocrypt/.test(String(command)));
        expect(writes).toEqual([]);
        expect(profiles).toEqual(before);
        // The sign-in is offered disabled, and the swapped backend is reported
        // so App puts the live tab aside.
        expect(container.querySelector('[data-sign-in-disabled]')!.getAttribute('data-sign-in-disabled')).toBe('true');
        expect(onConnectSpy).not.toHaveBeenCalled();
        expect(abandoned).toBe(1);
    });
});

describe('A sign-in that swapped the backend', () => {
    // OAuthConnect and FourSharedConnect swap the backend before the form
    // decides: every exit either hands the connect to App, which parks the
    // live tab first, or reports the abandoned sign-in so App parks it.
    it('hands an OAuth sign-in to App and reports nothing', async () => {
        await openEditor('googledrive');
        await act(async () => button('Test OAuth sign-in').click());
        expect(onConnectSpy).toHaveBeenCalledOnce();
        expect(abandoned).toBe(0);
    });

    it("refuses App's own upload while the sign-in still reads the profile to save", async () => {
        // App's transfers on the live tab, and App's swap listener on the same
        // backend accounting.
        const app = fixture({ folders: { [LOCAL]: [local('a.txt')] } });
        const start = APP.indexOf('  const backendMark = (): BackendMark => ({');
        const listener = APP.indexOf('  const backendSwapRef = useRef<');
        const { code } = await transformWithOxc([
            APP.slice(start, APP.indexOf('  const remoteConnectPhaseVersionRef = useRef(0);', start)),
            APP.slice(listener, APP.indexOf('  // FTP operations', listener)),
        ].join('\n'), 'swap-listener.ts');
        const ctx = {
            useRef: <T,>(current: T) => ({ current }),
            useEffect: (effect: () => () => void) => { cleanups.push(effect()); },
            useLatestCallback: <F,>(fn: F) => fn,
            notify: { error: vi.fn() }, t: (key: string) => key,
            // The takeover only schedules the park: the tab still reads connected.
            takeOverActiveSession: vi.fn(), parkActiveSession: vi.fn(),
            remoteConnectPhaseVersionRef: { current: 7 },
            backendUncertainRef: app.uncertain, backendConfirmationsRef: app.confirmations,
            backendTeardownsRef: app.teardowns, backendReplacementSeqRef: { current: 0 },
        };
        const { confirmBackendConnection } = new Function(...Object.keys(ctx), `${code}; return { confirmBackendConnection };`)(...Object.values(ctx));
        try {
            await openEditor('googledrive');
            // The form's read of the profile to save is held after the swap.
            let release!: () => void;
            let reading!: () => void;
            const readStarted = new Promise<void>(resolve => { reading = resolve; });
            const previous = mocks.invoke.getMockImplementation()!;
            mocks.invoke.mockImplementation(async (command: string, args?: any) => {
                if (command === 'user_partitions_load_active_server_profiles_scoped') {
                    reading();
                    await new Promise<void>(resolve => { release = resolve; });
                }
                return previous(command, args);
            });
            // OAuthConnect swaps the backend through `swapBackend`, then hands
            // the sign-in to the form (`onConnected`), which reads the profile.
            await swapBackend(async () => undefined);
            let signIn!: Promise<void>;
            act(() => { signIn = Promise.resolve(button('Test OAuth sign-in').click()); });
            await readStarted;
            expect(ctx.takeOverActiveSession).toHaveBeenCalled();
            // A write through App's upload now: refused, nothing written.
            await app.uploadFile(`${LOCAL}/a.txt`, 'a.txt', false, 40);
            expect(app.written()).toEqual([]);
            await act(async () => { release(); await signIn; });
            expect(onConnectSpy).toHaveBeenCalledOnce();
            // Once a connect confirms the tab, the same upload lands.
            confirmBackendConnection();
            await app.uploadFile(`${LOCAL}/a.txt`, 'a.txt', false, 40);
            expect(app.written()).toEqual(['/remote/a.txt']);
        } finally {
            cleanups.splice(0).forEach(cleanup => cleanup());
        }
    });

    it('reports an OAuth sign-in whose profile read fails', async () => {
        await openEditor('googledrive');
        const previous = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) => {
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('STORE_NOT_READY');
            return previous(command, args);
        });
        await act(async () => button('Test OAuth sign-in').click());
        expect(onConnectSpy).not.toHaveBeenCalled();
        expect(abandoned).toBe(1);
    });

    it('reports a 4shared connect whose profile read fails', async () => {
        const previous = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) => command === 'fourshared_has_tokens' ? true : previous(command, args));
        await openEditor('fourshared');
        const withTokens = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) => {
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('STORE_NOT_READY');
            return withTokens(command, args);
        });
        await act(async () => button('connection.fourshared.connectTo4shared').click());
        expect(mocks.invoke.mock.calls.some(([command]) => command === 'fourshared_connect')).toBe(true);
        expect(onConnectSpy).not.toHaveBeenCalled();
        expect(abandoned).toBe(1);
    });

    it('tells App before the 4shared connect swaps the backend, and reports that swap', async () => {
        const previous = mocks.invoke.getMockImplementation()!;
        mocks.invoke.mockImplementation(async (command: string, args?: any) => command === 'fourshared_has_tokens' ? true : previous(command, args));
        await openEditor('fourshared');
        const withTokens = mocks.invoke.getMockImplementation()!;
        const order: string[] = [];
        mocks.invoke.mockImplementation(async (command: string, args?: any) => {
            if (command === 'fourshared_connect') order.push(command);
            if (command === 'user_partitions_load_active_server_profiles_scoped') throw new Error('STORE_NOT_READY');
            return withTokens(command, args);
        });
        const { swaps, reports, stop } = listenToSwaps(order);
        try {
            await act(async () => button('connection.fourshared.connectTo4shared').click());
        } finally { stop(); }
        expect(order).toEqual(['swap:start', 'fourshared_connect', 'swap:settled']);
        expect(swaps[0].token).toBe(swaps[1].token);
        expect(reports).toEqual([swaps[0].token]);
    });
});

/** Records the sign-in swap events and the form's abandoned reports. */
function listenToSwaps(order: string[]) {
    const swaps: BackendSwapDetail[] = [];
    const reports: (number | undefined)[] = [];
    const swap = (event: Event) => {
        const detail = (event as CustomEvent<BackendSwapDetail>).detail;
        swaps.push(detail);
        order.push(`swap:${detail.phase}`);
    };
    const report = (event: Event) => { reports.push((event as CustomEvent<{ token?: number }>).detail?.token); };
    window.addEventListener('aeroftp-backend-swap', swap);
    window.addEventListener('aeroftp-sign-in-abandoned', report);
    return {
        swaps, reports,
        stop: () => {
            window.removeEventListener('aeroftp-backend-swap', swap);
            window.removeEventListener('aeroftp-sign-in-abandoned', report);
        },
    };
}

describe('The OAuth sign-in swap (useOAuth2.connect)', () => {
    async function connectOnce(result: () => Promise<unknown>) {
        const order: string[] = [];
        mocks.invoke.mockImplementation(async (command: string) => {
            order.push(command);
            return result();
        });
        let connect!: ReturnType<typeof useOAuth2>['connect'];
        function Hook() { connect = useOAuth2().connect; return null; }
        await act(async () => root.render(React.createElement(Hook)));
        const { swaps, stop } = listenToSwaps(order);
        try {
            await act(async () => { await connect({ provider: 'google_drive', client_id: 'id', client_secret: 'secret' }).catch(() => undefined); });
        } finally { stop(); }
        return { order, swaps };
    }

    it('tells App before oauth2_connect swaps the backend, and when it ends', async () => {
        const { order, swaps } = await connectOnce(async () => ({ display_name: 'Account', account_email: null }));
        expect(order).toEqual(['swap:start', 'oauth2_connect', 'swap:settled']);
        expect(swaps[0].token).toBe(swaps[1].token);
        expect(swaps[0].token).toBe(latestSettledBackendSwapToken());
    });

    it('says the swap ended when the connect fails', async () => {
        const { order } = await connectOnce(async () => { throw new Error('refused'); });
        expect(order).toEqual(['swap:start', 'oauth2_connect', 'swap:settled']);
    });
});

/** Runs App's sign-in swap listener (the `backendSwapRef` effect) on stubs. */
async function mountSwapListener() {
    const start = APP.indexOf('  const backendSwapRef = useRef<');
    const end = APP.indexOf('  // FTP operations', start);
    expect(start, 'the swap listener in App.tsx').toBeGreaterThan(-1);
    const { code } = await transformWithOxc(APP.slice(start, end), 'backend-swap.ts');
    const ctx = {
        useRef: <T,>(current: T) => ({ current }),
        useEffect: (effect: () => () => void) => { cleanups.push(effect()); },
        useLatestCallback: <F,>(fn: F) => fn,
        notify: { error: vi.fn() },
        t: (key: string) => key,
        takeOverActiveSession: vi.fn(),
        parkActiveSession: vi.fn(),
        remoteConnectPhaseVersionRef: { current: 7 },
        backendUncertainRef: { current: false },
        replacingBackend: () => () => undefined,
    };
    new Function(...Object.keys(ctx), code)(...Object.values(ctx));
    return ctx;
}
const cleanups: (() => void)[] = [];
const abandon = (token: number) => window.dispatchEvent(new CustomEvent('aeroftp-sign-in-abandoned', { detail: { token } }));
/** The form's hand-off request for a sign-in: true when App accepts it. */
const handOffFor = (token: number) => {
    const request = { token, accepted: true };
    window.dispatchEvent(new CustomEvent('aeroftp-sign-in-handoff', { detail: request }));
    return request.accepted;
};
/** The events of a sign-in swap, sent as `swapBackend` sends them, in an
 *  order the queue no longer lets happen: the token rules hold anyway. */
let eventToken = 9000;
const swapEvents = () => {
    const token = ++eventToken;
    const tell = (phase: 'start' | 'settled') =>
        window.dispatchEvent(new CustomEvent<BackendSwapDetail>('aeroftp-backend-swap', { detail: { token, phase } }));
    tell('start');
    return { token, settle: () => tell('settled') };
};
/** A sign-in swap the test settles when it wants: its token, and the settle. */
const pendingSwap = () => {
    let settle: (() => void) | undefined;
    const done = swapBackend(() => new Promise<void>(resolve => { settle = resolve; }));
    return {
        settle: async () => {
            // Its invoke runs in its turn, a few microtasks after the start.
            for (let i = 0; i < 20 && !settle; i++) await Promise.resolve();
            settle!();
            await done;
        },
    };
};

describe('App around a sign-in swap', () => {
    afterEach(() => { cleanups.splice(0).forEach(cleanup => cleanup()); });

    it('puts the live tab aside before the backend is swapped', async () => {
        const app = await mountSwapListener();
        let parkedFirst = false;
        await swapBackend(async () => { parkedFirst = app.takeOverActiveSession.mock.calls.length === 1; });
        expect(parkedFirst).toBe(true);
        // And again when it settles: a tab connected meanwhile lost its backend.
        expect(app.takeOverActiveSession).toHaveBeenCalledTimes(2);
    });

    it('puts aside a tab opened while the abandoned swap ran', async () => {
        const app = await mountSwapListener();
        // A tab switch or a connect began while oauth2_connect ran: the swap
        // replaced the backend it had opened.
        await swapBackend(async () => { app.remoteConnectPhaseVersionRef.current++; });
        abandon(latestSettledBackendSwapToken());
        expect(app.parkActiveSession).toHaveBeenCalledOnce();
    });

    it('leaves alone a tab opened after the swap, when the report comes late', async () => {
        const app = await mountSwapListener();
        await swapBackend(async () => undefined);
        app.remoteConnectPhaseVersionRef.current++;
        abandon(latestSettledBackendSwapToken());
        expect(app.parkActiveSession).not.toHaveBeenCalled();
    });

    it('leaves the tab alone on a report about a superseded sign-in', async () => {
        const app = await mountSwapListener();
        await swapBackend(async () => undefined);
        const older = latestSettledBackendSwapToken();
        await swapBackend(async () => undefined);
        abandon(older);
        expect(app.parkActiveSession).not.toHaveBeenCalled();
        abandon(latestSettledBackendSwapToken());
        expect(app.parkActiveSession).toHaveBeenCalledOnce();
    });
});

describe('Overlapping sign-ins', () => {
    afterEach(() => { cleanups.splice(0).forEach(cleanup => cleanup()); });

    it('puts aside a tab opened while two sign-ins wait, when the first one settles', async () => {
        const app = await mountSwapListener();
        const a = swapEvents();
        const b = swapEvents();
        // Tab C connects while both wait: its connect advances the phase.
        app.remoteConnectPhaseVersionRef.current++;
        const before = app.takeOverActiveSession.mock.calls.length;
        a.settle();
        // A's settle replaced C's backend: C is put aside.
        expect(app.takeOverActiveSession.mock.calls.length).toBe(before + 1);
        // A's form fails its profile save: its report names A, which owns the backend.
        abandon(a.token);
        expect(app.parkActiveSession).toHaveBeenCalledOnce();
        b.settle();
    });

    it('puts aside the later sign-in\'s tab when the earlier one settles after it', async () => {
        const app = await mountSwapListener();
        const a = swapEvents();
        const b = swapEvents();
        b.settle();
        expect(handOffFor(b.token)).toBe(true);
        // App's connect of B's session.
        app.remoteConnectPhaseVersionRef.current++;
        const before = app.takeOverActiveSession.mock.calls.length;
        a.settle();
        expect(app.takeOverActiveSession.mock.calls.length).toBe(before + 1);
        // A now owns the backend: its own hand-off is the right one.
        expect(handOffFor(a.token)).toBe(true);
    });

    it('refuses the hand-off of a sign-in that another one overtook', async () => {
        const app = await mountSwapListener();
        const a = swapEvents();
        const b = swapEvents();
        a.settle();
        b.settle();
        expect(handOffFor(a.token)).toBe(false);
        expect(app.notify.error).toHaveBeenCalledWith('connection.connectionFailed', 'toast.remoteTargetChanged');
        // Its abandoned report is left alone; B hands off.
        abandon(a.token);
        expect(app.parkActiveSession).not.toHaveBeenCalled();
        expect(handOffFor(b.token)).toBe(true);
    });

    it('refuses a hand-off after a connect took the backend since the settle', async () => {
        const app = await mountSwapListener();
        await swapBackend(async () => undefined);
        app.remoteConnectPhaseVersionRef.current++;
        expect(handOffFor(latestSettledBackendSwapToken())).toBe(false);
    });

    it('does not connect a form sign-in whose hand-off App refuses', async () => {
        const app = await mountSwapListener();
        await openEditor('googledrive');
        await swapBackend(async () => undefined);
        app.remoteConnectPhaseVersionRef.current++;
        await act(async () => button('Test OAuth sign-in').click());
        expect(onConnectSpy).not.toHaveBeenCalled();
        expect(abandoned).toBe(1);
    });
});

/** App's backend confirmation and replacement accounting, its sign-in swap
 *  listener, `backendServesLiveTab`, `remoteActionGuard`, `queuedTargetProblem`
 *  and `queuedTargetGuard`, run together on stubs. */
async function liveTabChecks() {
    const between = (from: string, to: string) => {
        const start = APP.indexOf(from);
        expect(start, from).toBeGreaterThan(-1);
        return APP.slice(start, APP.indexOf(to, start));
    };
    const source = [
        between('  const backendMark = (): BackendMark => ({', '  const remoteConnectPhaseVersionRef = useRef(0);'),
        between('  const backendSwapRef = useRef<', '  // FTP operations'),
        between('  const backendServesLiveTab = () =>', '  /** Fails the rows from'),
    ].join('\n');
    const { code } = await transformWithOxc(source, 'live-tab.ts');
    const params = { protocol: 'ftp', server: 'example.test', username: 'u', password: '' };
    const target = { params, profileId: null, oauthLogins: 0, accountStamp: '', overlay: null, aeroVault: null };
    class QueuedTargetChangedError extends Error {}
    const ctx = {
        useRef: <T,>(current: T) => ({ current }),
        useEffect: (effect: () => () => void) => { cleanups.push(effect()); },
        useLatestCallback: <F,>(fn: F) => fn,
        notify: { error: vi.fn() },
        // The takeover only schedules the park: isConnected still reads true.
        takeOverActiveSession: vi.fn(),
        parkActiveSession: vi.fn(),
        remoteConnectPhaseVersionRef: { current: 7 },
        remoteConnectPhaseRef: { current: false },
        backendTeardownsRef: { current: 0 },
        backendUncertainRef: { current: false },
        backendConfirmationsRef: { current: 0 },
        backendReplacementSeqRef: { current: 0 },
        // The AeroVault overlay a queued transfer was planned under (none).
        aeroVaultSessionRef: { current: null },
        isConnected: true,
        isSameConnection: () => true,
        liveConnectionParams: params,
        accountKeysDiffer: () => false,
        liveProfileId: () => null,
        savedAccountStamp,
        isOAuthProvider: () => false,
        isFourSharedProvider: () => false,
        liveOverlay: () => null,
        snapshotQueuedTarget: () => target,
        QueuedTargetChangedError,
        t: (key: string) => key,
    };
    const fns = new Function(...Object.keys(ctx), `${code}; return { confirmBackendConnection, replacingBackend, remoteActionGuard, queuedTargetProblem, queuedTargetGuard };`)(...Object.values(ctx));
    return { ...fns, target, ctx };
}

describe('The live tab while the backend is being replaced', () => {
    afterEach(() => { cleanups.splice(0).forEach(cleanup => cleanup()); });

    it('refuses the queue and a direct action at once, before React commits the park', async () => {
        const live = await liveTabChecks();
        expect(live.queuedTargetProblem(live.target)).toBeNull();
        expect(() => live.remoteActionGuard()()).not.toThrow();
        const swap = pendingSwap();
        expect(live.queuedTargetProblem(live.target)).toBe('transfer.queuedForAnotherServer');
        expect(() => live.remoteActionGuard()()).toThrow('toast.remoteTargetChanged');
        // The batch's own guard, run before each write while the form still
        // reads the profile to save (the swap settled, the hand-off pending).
        await swap.settle();
        expect(() => live.queuedTargetGuard(live.target)()).toThrow('transfer.queuedForAnotherServer');
        // A connect that confirms a tab binds it again.
        live.confirmBackendConnection();
        expect(live.queuedTargetProblem(live.target)).toBeNull();
    });

    it('keeps the tab another sign-in confirmed unbound while an earlier one is in flight', async () => {
        const live = await liveTabChecks();
        const a = swapEvents();
        const b = swapEvents();
        b.settle();
        // B hands off and its connect confirms B's tab.
        live.confirmBackendConnection();
        // A is still in flight: the backend may hold A's provider already.
        expect(live.queuedTargetProblem(live.target)).toBe('transfer.queuedForAnotherServer');
        expect(() => live.remoteActionGuard()()).toThrow('toast.remoteTargetChanged');
        a.settle();
        // A replaced the backend under B's tab: unbound until a connect confirms.
        expect(live.queuedTargetProblem(live.target)).toBe('transfer.queuedForAnotherServer');
        expect(live.ctx.backendTeardownsRef.current).toBe(0);
    });

    it('does the same when the earlier replacement is a resume connect', async () => {
        const live = await liveTabChecks();
        // The resume of a restored transfer starts its OAuth connect.
        const endResume = live.replacingBackend();
        // Another connect confirms its tab meanwhile.
        live.confirmBackendConnection();
        expect(live.queuedTargetProblem(live.target)).toBe('transfer.queuedForAnotherServer');
        endResume();
        expect(live.queuedTargetProblem(live.target)).toBe('transfer.queuedForAnotherServer');
        // A replacement nobody confirmed around leaves nothing behind.
        live.confirmBackendConnection();
        const endAlone = live.replacingBackend();
        endAlone();
        endAlone();
        expect(live.ctx.backendTeardownsRef.current).toBe(0);
        expect(live.queuedTargetProblem(live.target)).toBeNull();
    });
});

describe('An AeroCloud open after an abandoned sign-in', () => {
    afterEach(() => { cleanups.splice(0).forEach(cleanup => cleanup()); });

    /** App's AeroCloud connect closure, run on stubs, confirming through the
     *  same accounting as `live`; its connect replaces the backend as App's
     *  `runConnect` does. */
    async function aeroCloudConnect(live: Awaited<ReturnType<typeof liveTabChecks>>, isProvider: boolean) {
        const start = APP.indexOf('const connectToCloudServer = async');
        const end = APP.indexOf('// Helper: navigate to remote folder', start);
        expect(start, 'connectToCloudServer in App.tsx').toBeGreaterThan(-1);
        const { code } = await transformWithOxc(APP.slice(start, end), 'aerocloud-connect.ts');
        const runConnect = vi.fn(async () => { live.replacingBackend()(); });
        const ctx = {
            confirmBackendConnection: live.confirmBackendConnection,
            remoteConnectPhaseVersionRef: { current: 0 }, phaseVersion: 0, AEROCLOUD_OPEN_SUPERSEDED: 'AEROCLOUD_OPEN_SUPERSEDED',
            ownsPhase: () => true, supersedeOlderConnects: () => undefined, previousSessionEnded: false,
            invoke: vi.fn(async () => undefined),
            isProvider,
            protocol: isProvider ? 'webdav' : 'ftp',
            cloudServer: { id: 'cloud', providerId: null, host: 'dav.example.test', port: 443, username: 'u', options: {} },
            cloudServerString: 'ftp.example.test:21',
            resolveProfileS3Location: () => ({ endpoint: null, signingRegion: undefined }),
            cloudConfig: { remote_folder: '/sync' },
            cloudPassword: 'dummy-password',
            cloudFilenApiKey: null, cloudPasswordStaysInRust: false,
            runConnect,
            scpFallbackConnectParam: () => ({}),
            loadedCertificateCheck: () => true,
            loadedOption: () => undefined,
            loadedOptionOn: () => false,
            connectTlsMode: () => undefined,
            webdavConnectBasePath: () => null,
            isSshProtocol: () => false,
            acceptCleartextSignIn: async (params: unknown) => params, checkSftpHostKey: vi.fn(async () => true),
            CONNECT_CANCELLED_MARKER: 'cancelled',
        };
        const connect = new Function(...Object.keys(ctx), `${code}; return connectToCloudServer;`)(...Object.values(ctx));
        await connect();
        expect(runConnect).toHaveBeenCalledOnce();
    }

    it.each([['a provider', true], ['an FTP server', false]])('lets a remote action through once it has connected %s', async (_label, isProvider) => {
        const live = await liveTabChecks();
        // A sign-in swapped the backend and was then abandoned.
        await swapBackend(async () => { live.ctx.remoteConnectPhaseVersionRef.current++; });
        abandon(latestSettledBackendSwapToken());
        expect(live.ctx.parkActiveSession).toHaveBeenCalledOnce();
        expect(() => live.remoteActionGuard()()).toThrow('toast.remoteTargetChanged');
        await aeroCloudConnect(live, isProvider);
        expect(() => live.remoteActionGuard()()).not.toThrow();
        expect(live.queuedTargetProblem(live.target)).toBeNull();
    });
});

describe('One sign-in swap at a time', () => {
    afterEach(() => { vi.useRealTimers(); });

    it('starts a second swap only once the first has settled', async () => {
        const settled: number[] = [];
        const record = (event: Event) => {
            const { token, phase } = (event as CustomEvent<BackendSwapDetail>).detail;
            if (phase === 'settled') settled.push(token);
        };
        window.addEventListener('aeroftp-backend-swap', record);
        try {
            const first = pendingSwap();
            const run = vi.fn(async () => undefined);
            const second = swapBackend(run);
            for (let i = 0; i < 5; i++) await Promise.resolve();
            expect(run).not.toHaveBeenCalled();
            await first.settle();
            await second;
            expect(run).toHaveBeenCalledOnce();
            // Installed in settle order: the one that settled last owns the backend.
            expect(latestSettledBackendSwapToken()).toBe(settled[settled.length - 1]);
        } finally {
            window.removeEventListener('aeroftp-backend-swap', record);
        }
    });

    it('stops waiting for a swap that never settles, and keeps the next ones behind it', async () => {
        vi.useFakeTimers();
        const ownerBefore = latestSettledBackendSwapToken();
        // A is still running; B and C queue behind it.
        let settleA!: () => void;
        const a = swapBackend(() => new Promise<void>((resolve) => { settleA = resolve; }));
        const runB = vi.fn(async () => undefined);
        const b = swapBackend(runB).catch((error: Error) => error.message);
        await vi.advanceTimersByTimeAsync(BACKEND_SWAP_WAIT_MS);
        // B fails as a timed-out connect, replacing and owning nothing.
        expect(await b).toBe('toast.connectTimedOut');
        expect(runB).not.toHaveBeenCalled();
        expect(latestSettledBackendSwapToken()).toBe(ownerBefore);
        // C, queued after B gave up, still waits for A, which is running.
        const runC = vi.fn(async () => undefined);
        const c = swapBackend(runC);
        await vi.advanceTimersByTimeAsync(1000);
        expect(runC).not.toHaveBeenCalled();
        // Only once A settles does C start.
        settleA();
        await a;
        await c;
        expect(runC).toHaveBeenCalledOnce();
    });

    it('lets the ones behind go when a swap that ran fails at once', async () => {
        const failing = swapBackend<void>(() => { throw new Error('refused'); }).catch(() => 'failed');
        const next = vi.fn(async () => undefined);
        expect(await failing).toBe('failed');
        await swapBackend(next);
        expect(next).toHaveBeenCalledOnce();
    });
});

describe('A connect whose backend another invoke replaced meanwhile', () => {
    /** App's createSession, run on stubs; `replaceDuringRead` ends another
     *  replacement while it reads the saved profiles. */
    async function createSessionRun(replaceDuringRead: boolean, confirmDuringRead = false, capture: { own: ScanCapture } | null = null) {
        const start = APP.indexOf('  const createSession = async (');
        const end = APP.indexOf('\n  };\n', start);
        expect(start, 'createSession in App.tsx').toBeGreaterThan(-1);
        const { code } = await transformWithOxc(APP.slice(start, end + '\n  };'.length), 'create-session.ts');
        const seq = { current: 4 };
        const confirmations = { current: 2 };
        const ctx: Record<string, unknown> = {
            backendReplacementSeqRef: seq,
            backendConfirmationsRef: confirmations,
            loadSavedServerProfiles: async () => {
                if (replaceDuringRead) seq.current += 1;
                // Another connect finished meanwhile and confirmed its tab.
                if (confirmDuringRead) confirmations.current += 1;
                return [];
            },
            liveConnectionOwner: async () => '1:1',
            confirmBackendConnection: vi.fn(),
            notify: { error: vi.fn() },
            t: (key: string) => key,
            remoteFiles: [],
            localFiles: [],
        };
        for (const setter of new Set(code.match(/\bset[A-Z]\w+/g))) ctx[setter] = vi.fn();
        const createSession = new Function(...Object.keys(ctx), `${code}; return createSession;`)(...Object.values(ctx));
        // The caller read the mark as its own connect returned.
        const outcome = await createSession('Server', { protocol: 'sftp', server: 'h', username: 'u', password: '', ...(capture ? { savedServerId: 'P' } : {}) }, '/', '/home', [], [], undefined, { replacements: 4, confirmations: 2 }, capture?.own ?? null);
        const added = (ctx.setSessions as ReturnType<typeof vi.fn>).mock.calls[0][0]([]) as { status: string; scanCapture?: ScanCapture | null }[];
        return { ctx, added, outcome };
    }

    it('keeps on the tab the folder its own connect opened, whether the tab ends live or cached (review on #1712, M12)', async () => {
        const endpoint = { host: 'https://dav.jianguoyun.com/dav', port: null, scheme: null, username: 'a@b.c' };
        const own = { endpoint, target: 'dav-target', root: '/reports' };
        // A ends as a cached tab: it keeps /reports for when it is activated.
        const stale = await createSessionRun(true, false, { own });
        expect(stale.outcome).toBe('stale');
        expect(stale.added[0].scanCapture).toBe(own);
        // A ends live: the scan reads the same capture off the tab.
        const live = await createSessionRun(false, false, { own });
        expect(live.outcome).toBe('live');
        expect(live.added[0].scanCapture).toBe(own);
    });

    it('recaptures the scan root after a real reconnect below the original root, so the scan uses the opened folder', () => {
        const params = { protocol: 'webdav', server: 'https://dav.jianguoyun.com/dav', username: 'a@b.c' };
        const tab = { savedServerId: 'P', scanCapture: scanCaptureOf(params, '/photos') };
        // The tab stood in /photos/2026 and the provider reconnect opens it
        // as its root: the capture (and with it the scan request) names
        // /photos/2026, never /photos under the new root.
        const recaptured = scanCaptureAfterReconnect(tab, '/photos/2026', false, params);
        expect(recaptured?.root).toBe('/photos/2026');
        // Control: a live slot reuse keeps the folder the first connect opened.
        expect(scanCaptureAfterReconnect(tab, '/photos/2026', true, params)?.root).toBe('/photos');
        // switchSession stores the recapture on the tab and hands that tab to
        // the quota read.
        const sw = APP.slice(APP.indexOf('  const switchSession = async'), APP.indexOf('  const closeSession = useLatestCallback'));
        expect(sw).toContain('providerReconnectRoot = providerRootsAtInitialPath(providerParams.protocol)');
        expect(sw).toContain("? folder || '/'");
        expect(sw).toContain('scanCaptureAfterReconnect(targetSession, stillAlive ? null : providerReconnectRoot, stillAlive, tabParams)');
        expect(sw).toContain('remotePath: response.current_path, scanCapture, connectionParams: tabParams }');
        expect(sw).toContain('tab: quotaTabOf({ ...targetSession, connectionParams: tabParams, scanCapture }, response.current_path) });');
    });

    it('keeps the tab cached and confirms nothing when a replacement ended during the profile read', async () => {
        const { ctx, added, outcome } = await createSessionRun(true);
        expect(outcome).toBe('stale');
        expect(ctx.confirmBackendConnection).not.toHaveBeenCalled();
        expect(ctx.setActiveSessionId).not.toHaveBeenCalled();
        expect(ctx.setIsConnected).toHaveBeenCalledWith(false);
        expect(added[0].status).toBe('cached');
        expect((ctx.notify as { error: ReturnType<typeof vi.fn> }).error).toHaveBeenCalledWith('connection.connectionFailed', 'toast.remoteTargetChanged');
    });

    it("leaves a newer connect's workspace connected when that one confirmed during the profile read", async () => {
        const { ctx, added } = await createSessionRun(true, true);
        expect(ctx.confirmBackendConnection).not.toHaveBeenCalled();
        expect(ctx.setActiveSessionId).not.toHaveBeenCalled();
        expect(ctx.setIsConnected).not.toHaveBeenCalled();
        expect(added[0].status).toBe('cached');
    });

    it("leaves the live connection's Navigation Sync alone when A is refused as stale", async () => {
        const { ctx } = await createSessionRun(true, true);
        expect(ctx.setIsSyncNavigation).not.toHaveBeenCalled();
        expect(ctx.setSyncBasePaths).not.toHaveBeenCalled();
        const live = await createSessionRun(false);
        expect(live.ctx.setIsSyncNavigation).toHaveBeenCalledWith(false);
        expect(live.ctx.setSyncBasePaths).toHaveBeenCalledWith(null);
    });

    it('confirms and makes the tab live when nothing replaced the backend', async () => {
        const { ctx, added, outcome } = await createSessionRun(false);
        expect(outcome).toBe('live');
        expect(ctx.confirmBackendConnection).toHaveBeenCalledOnce();
        expect(ctx.setActiveSessionId).toHaveBeenCalled();
        expect(added[0].status).toBe('connected');
    });

    it('checks the sequence in every connect path that awaits before it confirms', () => {
        // Every createSession call of a connect flow passes the sequence read
        // right after that flow's own connect (or, for an OAuth hand-off, when
        // the branch starts, after its sign-in's swap returned).
        const calls = [...APP.matchAll(/createSession\(/g)].map(m => m.index!).filter(i => !APP.slice(i - 30, i).includes('const '));
        expect(calls.length).toBe(6);
        for (const call of calls) {
            // The argument list, by parenthesis depth.
            const open = APP.indexOf('(', call);
            let depth = 0;
            let close = open;
            for (let i = open; i < APP.length; i++) {
                if (APP[i] === '(') depth++;
                else if (APP[i] === ')' && --depth === 0) { close = i; break; }
            }
            const args = APP.slice(open, close + 1);
            // A provider connect also hands its own scan capture over (M12).
            expect(args, APP.slice(call, call + 80)).toMatch(/\w+ReplacedAt,?(\s*\w+ScanCapture,?)?\s*\)$/);
            // A stale outcome stops the flow right there: nothing after it
            // (the quota, the overlay, the success return) describes the
            // backend that replaced this tab's.
            const head = APP.slice(APP.lastIndexOf('\n', call) + 1, call);
            expect(head, APP.slice(call, call + 80)).toMatch(/^\s+if \(await (connectScope\.step\(\(\) => )?$/);
            const tail = APP.slice(close + 1, APP.indexOf('\n', close));
            expect(tail, APP.slice(call, call + 80)).toMatch(/^\)? === 'stale'\) return( 'failed' as const)?;$/);
        }
        for (const read of ['providerReplacedAt', 'ftpReplacedAt', 'savedProviderReplacedAt', 'savedFtpReplacedAt']) {
            // Taken from the receipt the flow's own connect filled as its
            // replacement ended, on the statement right after that connect.
            const receipt = read.replace('ReplacedAt', 'Receipt');
            const at = APP.indexOf(`const ${read} = ${receipt}.mark!;`);
            expect(at, read).toBeGreaterThan(-1);
            const before = APP.slice(APP.lastIndexOf('await ', at), at);
            expect(before, read).toMatch(new RegExp(`^await connectUnderRow\\([^]*runConnect\\('(provider_connect|connect_ftp)'[^]*, ${receipt}(, \\w+)?\\)\\)?\\);\\n\\s+$`));
        }
        expect(APP).toContain('const oauthReplacedAt = backendMark();');
        // My Servers' sign-in hands over its own replacement's receipt.
        expect(APP).toContain('const savedOAuthReplacedAt = signInMark ?? backendMark();');
        expect(APP).toMatch(/onSavedServerConnect=\{asConnectPhase\(async \(params, initialPath, localInitialPath, signInMark, connectScope = new ConnectScope\(\)\) => \{/);
        // A tab switch reads it after each of its own connects, before any
        // other statement, and refuses before confirming.
        const swStart = APP.indexOf('  const switchSession = ');
        const sw = APP.slice(swStart, APP.indexOf('\n  };\n', swStart));
        const connects = [...sw.matchAll(/await connectScope\.step\(\(\) => (runConnect|cancellableConnect|swapBackend)\(/g)];
        expect(connects.length).toBeGreaterThanOrEqual(6);
        for (const connect of connects) {
            // The statement's end, by parenthesis depth.
            let depth = 0;
            let close = connect.index!;
            for (let i = sw.indexOf('(', connect.index!); i < sw.length; i++) {
                if (sw[i] === '(') depth++;
                else if (sw[i] === ')' && --depth === 0) { close = i; break; }
            }
            // Only more connects of the same step (a sign-in, then its
            // connect) may come before the read.
            const after = sw.slice(sw.indexOf(';', close) + 1);
            expect(after, sw.slice(connect.index!, connect.index! + 120)).toMatch(/^(\s*await connectScope\.step\(\(\) => (runConnect|cancellableConnect)\([^;]*;)*\s*switchReplacedAt = switchReceipt\.mark!\.replacements;/);
            // Each connect carries the switch's receipt.
            expect(sw.slice(connect.index!, close + 1), sw.slice(connect.index!, connect.index! + 120)).toMatch(/, switchReceipt\)\)$/);
        }
        expect(sw).toMatch(/if \(backendReplacementSeqRef\.current !== switchReplacedAt\) \{\n\s+throw [^\n]+\n\s+\}\n\s+setSessions\(prev => prev\.map\(s => s\.id === sessionId \? \{ \.\.\.s, status: 'connected' \}[^\n]+\n[^\n]+\n\s+confirmBackendConnection\(\);/);
        // The device open counts its own replacement, reads the sequence once
        // it ended, and checks it after its listing.
        expect(APP).toMatch(/const endDeviceReplacement = replacingBackend\(\);\n(\s+\/\/[^\n]*\n)*\s+const deviceOpen = \{ replaced: false \};\n\s+try \{[^]*?mtp_open_gvfs_mount[^]*?mtp_open_device[^]*?\} finally \{\n\s+endDeviceReplacement\(deviceOpen\.replaced\);\n\s+\}\n\s+setActivePortableDeviceId\(session\.deviceId\);\n(\s+\/\/[^\n]*\n)*\s+const deviceReplacedAt = backendReplacementSeqRef\.current;/);
        expect(APP).toMatch(/if \(backendReplacementSeqRef\.current !== deviceReplacedAt\) \{\n\s+throw [^\n]+\n\s+\}\n[^\n]+\n\s+confirmBackendConnection\(\);/);
        // The AeroCloud open (both of its connects) and a GitHub branch switch
        // confirm with no await after their connect: nothing else would.
        // confirm with no await after their connect, and only while no newer
        // connect owns the workspace.
        expect(APP.match(/await runConnect\('(provider_connect|connect_ftp)', (providerParams|ftpParams)\);\n(\s+\/\/[^\n]*\n)*\s+(if \(!ownsPhase\(\)\) throw new Error\(AEROCLOUD_OPEN_SUPERSEDED\);\n\s+confirmBackendConnection\(\);|if \(phaseVersion === remoteConnectPhaseVersionRef\.current\) confirmBackendConnection\(\);)/g)?.length).toBe(3);
    });
});

/** App's code from `from` to `to`, run with every free name it reads taken
 *  from `overrides`, else from the globals, else a stub made on first read (a
 *  `{ current: 0 }` for a ref, a spy otherwise). */
async function runAppSlice(source: string, overrides: Record<string, unknown>, result: string) {
    const { code } = await transformWithOxc(source, 'app-slice.ts');
    // App's own error class and its check, unless a test gives its own: a
    // made-up one would answer every check with a truthy promise.
    overrides.ConnectEarlierNotStoppedError ??= ConnectEarlierNotStoppedError;
    overrides.isConnectEarlierNotStoppedError ??= isConnectEarlierNotStoppedError;
    overrides.connectWaitOf ??= connectWaitOf;
    overrides.duringConnectWait ??= duringConnectWait;
    overrides.useLatestCallback ??= (fn: unknown) => fn;
    const made = new Map<string | symbol, unknown>();
    const scope = new Proxy(overrides, {
        has: (target, key) => typeof key === 'string' && (key in target || !(key in globalThis)),
        get: (target, key) => {
            if (key === Symbol.unscopables) return undefined;
            if (key in target) return target[key as string];
            if (key in globalThis) return (globalThis as Record<string | symbol, unknown>)[key];
            if (!made.has(key)) made.set(key, String(key).endsWith('Ref') ? { current: 0 } : vi.fn(async () => undefined));
            return made.get(key);
        },
        set: (target, key, value) => { target[key as string] = value; return true; },
    });
    return new Function('__scope', `with (__scope) { ${code}\n return ${result}; }`)(scope);
}
const appBetween = (from: string, to: string) => {
    const start = APP.indexOf(from);
    expect(start, from).toBeGreaterThan(-1);
    const end = APP.indexOf(to, start);
    expect(end, to).toBeGreaterThan(start);
    return APP.slice(start, end + to.length);
};
const connectScope = () => ({ assert: () => undefined, step: <T,>(fn: () => T) => fn(), cancellable: <T,>(_c: unknown, fn: () => T) => fn() });

describe('Bot-named runs of the backend replacement checks', () => {
    /** App's real switchSession for an FTP tab whose liveness probe fails, so
     *  the switch reconnects through `runConnect('connect_ftp')`, which ends
     *  its own replacement. `replaceAfterRefresh` ends another one during the
     *  listing that follows the refresh. */
    async function ftpSwitch(replaceAfterRefresh: boolean) {
        const seq = { current: 3 };
        const confirmBackendConnection = vi.fn();
        const logger = { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() };
        const activityLog = { updateEntry: vi.fn(), log: vi.fn() };
        const target = {
            id: 'ftp-tab', serverName: 'ftp.example.test', status: 'cached', remotePath: '/pub', localPath: '/home/me',
            remoteFiles: [], localFiles: [], connectionParams: { protocol: 'ftp', server: 'ftp.example.test', username: 'u', password: '' },
        };
        const invoke = vi.fn(async (command: string) => {
            if (command === 'provider_probe_alive') return false;
            if (command === 'list_files') {
                if (replaceAfterRefresh) seq.current += 1;
                return { files: [], current_path: '/pub' };
            }
            if (command === 'get_local_files') return [];
            return undefined;
        });
        // Ends its own replacement, and hands back the receipt that end leaves.
        const runConnect = vi.fn(async (_command: string, _params: unknown, _scope: unknown, receipt?: { mark?: unknown }) => {
            seq.current += 1;
            if (receipt) receipt.mark = { replacements: seq.current, confirmations: 0 };
        });
        const source = appBetween('  const switchSession = async (', '\n  };\n');
        const switchSession = await runAppSlice(source, {
            sessions: [target], activeSessionId: 'other-tab', backendReplacementSeqRef: seq, confirmBackendConnection,
            logger, activityLog, invoke, runConnect, remoteFiles: [], localFiles: [],
            acceptCleartextSignIn: async (params: unknown) => params, isSshProtocol: () => false, isOAuthProvider: () => false, isFourSharedProvider: () => false, usesProviderApi: () => false,
            probeAliveArgs: () => ({}), loadedOptionOn: () => false, isListingCancelled: () => false, isConnectCancelledError: () => false, isFolderGone,
            withRemoteListSpinner: (fn: () => unknown) => fn(), t: (key: string) => key, humanLog: { logRaw: () => 'log' },
        }, 'switchSession');
        await switchSession('ftp-tab', connectScope());
        return { confirmBackendConnection, logger, activityLog, runConnect };
    }

    it('completes an FTP switch whose liveness probe fails without remoteTargetChanged', async () => {
        const { confirmBackendConnection, logger, activityLog, runConnect } = await ftpSwitch(false);
        expect(runConnect).toHaveBeenCalledWith('connect_ftp', expect.anything(), expect.anything(), expect.anything());
        expect(logger.error).not.toHaveBeenCalled();
        expect(confirmBackendConnection).toHaveBeenCalledOnce();
        expect(activityLog.updateEntry).toHaveBeenLastCalledWith('log', expect.objectContaining({ status: 'success' }));
    });

    it('still fails the FTP switch for a separate replacement after the refresh', async () => {
        const { confirmBackendConnection, logger, activityLog } = await ftpSwitch(true);
        expect(logger.error).toHaveBeenCalledWith('Reconnect error:', new Error('toast.remoteTargetChanged'));
        expect(confirmBackendConnection).not.toHaveBeenCalled();
        expect(activityLog.updateEntry).toHaveBeenLastCalledWith('log', expect.objectContaining({ status: 'error' }));
    });

    it("pauses A's profile lookup, opens a device, and A never becomes live", async () => {
        // App's own replacement accounting, shared by A's createSession and the
        // device open.
        const refs = {
            backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false },
            backendConfirmationsRef: { current: 5 }, backendReplacementSeqRef: { current: 2 },
        };
        const accounting = await runAppSlice(
            appBetween('  const backendMark = (): BackendMark => ({', '\n  const remoteConnectPhaseVersionRef = useRef(0);'),
            { ...refs, useRef: (current: unknown) => ({ current }) },
            '{ confirmBackendConnection, replacingBackend, backendMark }',
        );
        const deviceInvoke = vi.fn(async (command: string) => {
            if (command === 'mtp_open_device') return { deviceId: 'phone', displayName: 'Phone' };
            if (command === 'provider_list_files') return { files: [], current_path: '/' };
            if (command === 'get_local_files') return [];
            return undefined;
        });
        // App's real device open: the callback useCallback wraps.
        const { code: deviceCode } = await transformWithOxc(
            `const openDevice = ${appBetween('  const openMtpSessionFromLiveDevice = useCallback(', '\n  }, [').replace('  const openMtpSessionFromLiveDevice = useCallback(', '').replace(/\n  \}, \[$/, '\n  }')};`,
            'device-open.ts');
        const deviceScope = { ...refs, ...accounting, invoke: deviceInvoke, t: (key: string) => key, findGvfsMtpMount: () => null,
            localFiles: [], remoteFiles: [], currentLocalPath: '/home/me', notify: { info: vi.fn(), error: vi.fn() },
            supersedeOlderConnects: vi.fn(),
            // A sent open that the backend did not refuse replaced the backend.
            phaseCancellable: async (run: (token: string) => unknown, outcome?: { replaced: boolean }) => {
                const result = await run('device-token');
                if (outcome) outcome.replaced = true;
                return result;
            } };
        const open = await runAppSlice(deviceCode, deviceScope, 'openDevice');
        expect(deviceInvoke).not.toHaveBeenCalled();

        const createStart = APP.indexOf('  const createSession = async (');
        const createSource = APP.slice(createStart, APP.indexOf('\n  };\n', createStart) + '\n  };'.length);
        const setActiveSessionId = vi.fn();
        const setSessions = vi.fn();
        const createSession = await runAppSlice(createSource, {
            ...refs, ...accounting, setActiveSessionId, setSessions, remoteFiles: [], localFiles: [],
            notify: { error: vi.fn() }, t: (key: string) => key,
            loadSavedServerProfiles: async () => {
                // The device opens while A reads the saved profiles.
                await open({ deviceId: 'phone', displayName: 'Phone' }, undefined, connectScope());
                return [];
            },
        }, 'createSession');
        // A read its mark as its own connect returned.
        const mark = accounting.backendMark();
        expect(mark).toEqual({ replacements: 2, confirmations: 5 });
        const outcome = await createSession('A', { protocol: 'sftp', server: 'a.example.test', username: 'u', password: '' }, '/', '/home', [], [], undefined, mark);
        expect(deviceInvoke).toHaveBeenCalledWith('mtp_open_device', expect.anything());
        expect(outcome).toBe('stale');
        const added = setSessions.mock.calls.map(([update]) => update([])).flat() as { serverId?: string; status: string; id: string }[];
        const tabA = added.find(tab => tab.serverId === 'A');
        expect(tabA?.status).toBe('cached');
        expect(setActiveSessionId).not.toHaveBeenCalledWith(tabA?.id);
    });

    it.each([
        ['the OAuth connect', 'oauthReplacedAt,', 'fetchStorageQuota(protocol, effectiveParams, { newConnection: true, tab: {'],
        ['the provider connect', 'providerReplacedAt,', 'fetchStorageQuota(protocol, sessionParams, { newConnection: true, tab: {'],
    ])("does not persist backend B's metadata onto saved profile A after %s is refused as stale", async (_name, mark, quota) => {
        // From the caller's createSession to its quota fetch, which writes the
        // connection's quota onto the saved profile (`persistQuotaToProfile`).
        const at = APP.indexOf(mark);
        const from = APP.lastIndexOf('if (await createSession(', at);
        const call = APP.indexOf(quota, at);
        expect(call).toBeGreaterThan(at);
        const source = `const tail = async () => {\n${APP.slice(from, APP.indexOf('} });', call) + '} });'.length)}\n};`;
        const fetchStorageQuota = vi.fn();
        const markSessionOverlayKind = vi.fn();
        const setPendingOverlayUnlock = vi.fn();
        const tail = await runAppSlice(source, {
            createSession: async () => 'stale', fetchStorageQuota, markSessionOverlayKind, setPendingOverlayUnlock,
            overlayHint: { kind: 'aerocrypt', anchor: '/vault', opensOutside: false }, overlaySavedId: 'profile-A',
            shouldAutoUnlockOverlayOnConnect: () => true, getEnabledProfileOverlay: async () => ({}),
        }, 'tail');
        await tail();
        expect(fetchStorageQuota).not.toHaveBeenCalled();
        expect(markSessionOverlayKind).not.toHaveBeenCalled();
        expect(setPendingOverlayUnlock).not.toHaveBeenCalled();
    });
});

// Review on #1712 (CodeRabbit thread 4899232750): a saved WebDAV tab opened at
// /photos and moved to /photos/2026 reconnects with initial_path
// /photos/2026, which the WebDAV provider takes as its root
// (`resolve_root` in providers/webdav.rs keeps a path at or under that root
// and composes any other one below it). The scan request must then name
// /photos/2026: the original /photos capture would be read as
// /photos/2026/photos.
describe('The used-storage scan of a WebDAV tab after a tab switch', () => {
    const davParams = { protocol: 'webdav', server: 'https://dav.example.test', port: 443, username: 'u', password: '', options: {} };
    const savedProfile = { id: 'P', name: 'Photos', protocol: 'webdav', host: 'https://dav.example.test', port: 443, username: 'u', initialPath: '/photos', options: { autoScanUsedOnConnect: true } };
    // Another saved WebDAV profile, on another server, with its own start.
    const qParams = { protocol: 'webdav', server: 'https://q.example.test', port: 443, username: 'u', password: '', options: {}, savedServerId: 'Q' };
    const qProfile = { id: 'Q', name: 'Queue', protocol: 'webdav', host: 'https://q.example.test', port: 443, username: 'u', initialPath: '/q', options: { autoScanUsedOnConnect: true } };

    /** The quota read and its scans as App runs them, on an in-memory store
     *  of saved profiles that `mergeSavedServerProfile` really writes. */
    function quotaRig(profiles: Array<Record<string, unknown>>) {
        const store = new Map<string, Record<string, unknown>>(profiles.map(p => [p.id as string, structuredClone(p)]));
        const writes: Array<{ id: string; lastQuota: { usedSource?: string; used: number; total: number } }> = [];
        const display: { current: unknown } = { current: null };
        const refs = {
            quotaVersionRef: { current: 0 }, quotaConnectionRef: { current: 0 }, scanInFlightRef: { current: false },
        };
        const overrides = {
            ...refs, usedScanStatus: null,
            loadSavedServerProfiles: async () => [...store.values()].map(p => structuredClone(p)),
            mergeSavedServerProfile: async (id: string, update: (p: Record<string, unknown>) => Record<string, unknown> | Promise<Record<string, unknown>>) => {
                const current = store.get(id);
                if (!current) return [];
                const next = await update(current);
                if (next !== current) {
                    store.set(id, next);
                    writes.push({ id, lastQuota: next.lastQuota as never });
                }
                return [...store.values()];
            },
            setServersRefreshKey: vi.fn(),
            setStorageQuota: (next: unknown) => { display.current = typeof next === 'function' ? (next as (prev: unknown) => unknown)(display.current) : next; },
            setUsedScanStatus: vi.fn(),
            serverHost, resolveUsernameTemplate, usedScanRoot, liveProfileScanRoot, sameEndpoint, connectEndpoint,
            quotaTabOf, resolveQuotaOwner, quotaScanRoot, scanMeasuresProfileStart, profileOwnsConnection, profileHoldsAccount, profileMatchesConnection,
            effectiveManualCap: () => undefined, s3PresetReportsUsage: () => false,
            resolveEffectiveQuota: (used: number, total: number) => ({ used, total }), withQuotaAnswer,
            shouldPersistUsedScan: () => true, usedScanBoundKey: () => null, formatBytes: String,
            listen: async () => () => undefined,
            activityLog: { log: vi.fn(() => 'scan-log'), updateEntry: vi.fn() }, t: (key: string) => key,
        };
        const scanWrites = () => writes.filter(w => w.lastQuota?.usedSource === 'scan').map(w => w.id);
        const apiWrites = () => writes.filter(w => w.lastQuota?.usedSource === 'api').map(w => w.id);
        return { store, writes, display, refs, overrides, scanWrites, apiWrites };
    }
    const quotaSource = () => appBetween('  const resolveLiveProfile = (', '\n  };\n')
        + appBetween('  const persistQuotaToProfile = async (', '\n  };\n')
        + appBetween('  const currentQuotaTab = (', '\n  };\n')
        + appBetween('  const scanUsedStorage = async (', '\n  };\n');
    const fetchSource = () => appBetween('  const fetchStorageQuota = async (', '\n  };\n');
    const scanDone = async (rig: ReturnType<typeof quotaRig>, invoke: ReturnType<typeof vi.fn>) => {
        await vi.waitFor(() => {
            expect(invoke.mock.calls.some(([command]) => command === 'provider_scan_used' || command === 'mega_df_query')).toBe(true);
            expect(rig.refs.scanInFlightRef.current).toBe(false);
        });
    };

    type Outgoing = 'ftp' | 'Q' | 'unbound';
    type QuotaMode = 'empty' | 'usable' | 'none';
    /** App's real switchSession (with its real buildProviderParams) for a
     *  WebDAV tab standing in `at`, then App's real used-storage scan, both on
     *  one recorded invoke. `liveSlot` makes the liveness probe answer that
     *  the backend still holds the tab's provider; `saved` is a tab of the
     *  saved profile P, whose connect captured /photos, else a Quick Connect
     *  tab with no capture and no id. `outgoing` is the tab the render that
     *  runs the switch shows. Without `quota` the status bar scan runs in the
     *  render that follows the switch; with it, the switch's own quota read
     *  runs for real in the switch's render (provider_storage_info answering
     *  0/0, a quota, or no usage API at all) and starts the opted-in scan. */
    async function switchThenScan({ liveSlot, saved, profileListed = saved, at = '/photos/2026', outgoing = 'ftp', quota, tab: ownTab, listed, answer, settled }: {
        liveSlot: boolean; saved: boolean; profileListed?: boolean; at?: string; outgoing?: Outgoing; quota?: QuotaMode;
        /** Another tab to switch to: its connection, and the folder its connect opened. */
        tab?: { params: ConnectionParams; opened: string | null };
        /** The saved profiles, instead of P and Q. */
        listed?: Array<Record<string, unknown>>;
        /** An answer for a command the rig does not answer itself. */
        answer?: (command: string, args?: Record<string, unknown>) => unknown;
        /** Waits until the switch's own quota read is over (default: its scan). */
        settled?: (invoke: ReturnType<typeof vi.fn>) => Promise<void>;
    }) {
        const tabParams = ownTab?.params ?? (saved ? { ...davParams, savedServerId: 'P' } : { ...davParams });
        const firstCapture: ScanCapture | null = ownTab
            ? (ownTab.opened === null ? null : scanCaptureOf(ownTab.params, ownTab.opened))
            : saved ? scanCaptureOf(tabParams, '/photos') : null;
        const target = {
            id: 'dav-tab', serverName: 'Photos', savedServerId: ownTab ? ownTab.params.savedServerId : saved ? 'P' : undefined, status: 'cached',
            remotePath: at, localPath: '/home/me', remoteFiles: [], localFiles: [],
            connectionParams: tabParams, scanCapture: firstCapture,
        };
        const qCapture: ScanCapture = scanCaptureOf(qParams, '/q');
        const other = outgoing === 'Q'
            ? { id: 'q-tab', serverName: 'Queue', savedServerId: 'Q', status: 'connected', remotePath: '/q/inbox', localPath: '/home/me',
                remoteFiles: [], localFiles: [], connectionParams: qParams, scanCapture: qCapture }
            : outgoing === 'unbound'
                // A Quick Connect tab on P's endpoint and user, with no id,
                // standing in P's start folder.
                ? { id: 'quick-tab', serverName: 'dav.example.test', status: 'connected', remotePath: '/photos', localPath: '/home/me',
                    remoteFiles: [], localFiles: [], connectionParams: { ...davParams }, scanCapture: null }
                : { id: 'ftp-tab', serverName: 'ftp.example.test', status: 'connected', remotePath: '/pub', localPath: '/home/me',
                    remoteFiles: [], localFiles: [], connectionParams: { protocol: 'ftp', server: 'ftp.example.test', username: 'f', password: '' } };
        const rig = quotaRig(listed ?? [...(profileListed ? [savedProfile] : []), qProfile]);
        const scanArgs: unknown[] = [];
        const invoke = vi.fn(async (command: string, args?: Record<string, unknown>) => {
            const answered = answer?.(command, args);
            if (answered !== undefined) return answered;
            if (command === 'provider_probe_alive') return liveSlot;
            if (command === 'provider_change_dir' || command === 'provider_list_files') return { files: [], current_path: at };
            if (command === 'get_local_files') return [];
            if (command === 'provider_storage_info') return quota === 'usable' ? { used: 5, total: 100, free: 95 } : { used: 0, total: 0, free: 0 };
            if (command === 'provider_scan_used') {
                scanArgs.push(args);
                return { used: 10, file_count: 1, dir_count: 0, truncated: false, method: 'bfs' };
            }
            return undefined;
        });
        const seq = { current: 1 };
        const runConnect = vi.fn(async (_command: string, _params: Record<string, unknown>, _scope: unknown, receipt?: { mark?: unknown }) => {
            seq.current += 1;
            if (receipt) receipt.mark = { replacements: seq.current, confirmations: 0 };
        });
        // React state the switch writes; each render's closures keep the
        // values of the render they were made in.
        const state = { sessions: [other, target] as Array<Record<string, unknown>>, active: other.id as string | null,
            path: other.remotePath, params: other.connectionParams as unknown as ConnectionParams };
        const logger = { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() };
        const notify = { info: vi.fn(), success: vi.fn(), error: vi.fn(), warning: vi.fn() };
        const shared: Record<string, unknown> = {
            ...rig.overrides,
            setSessions: (next: (prev: typeof state.sessions) => typeof state.sessions) => { state.sessions = next(state.sessions); },
            setActiveSessionId: (id: string | null) => { state.active = id; },
            setCurrentRemotePath: (path: string) => { state.path = path; },
            setConnectionParams: (params: ConnectionParams) => { state.params = params; },
            remoteFiles: [], localFiles: [], invoke, runConnect, backendReplacementSeqRef: seq, logger, notify,
            humanLog: { logRaw: () => 'log' }, withRemoteListSpinner: (fn: () => unknown) => fn(),
            isListingCancelled: () => false, isConnectCancelledError: () => false,
            acceptCleartextSignIn: async (params: unknown) => params, isSshProtocol, isOAuthProvider, isFourSharedProvider, usesProviderApi, probeAliveArgs,
            isFilenDesktopBridge, withFilenBridgeCredentialDefaults, scpFallbackConnectParam,
            connectTlsMode, loadedCertificateCheck, webdavConnectBasePath, loadedOptionOn,
            providerRootsAtInitialPath, scanCaptureAfterReconnect, resolveProfileS3Location,
            isFolderGone, startFolderToEnter, tabConnectFolder, tabStartFolder,
            isMegaCmdQuotaProfile: () => false,
            connectionSupportsStorageQuota: () => quota !== 'none',
            // The MEGAcmd bridge preflight runs its command under a token.
            cancellableConnect: (run: (token: string) => unknown) => run('bridge-token'),
        };
        const render = () => ({
            ...shared, sessions: state.sessions, activeSessionId: state.active, currentRemotePath: state.path, connectionParams: state.params,
            liveConnectionParams: resolveLiveConnectionParams(state.sessions as never, state.active, state.params),
        });
        const source = appBetween('  const normalizeProviderConnectionParams = (', '\n  };\n')
            + appBetween('  const buildProviderParams = useLatestCallback(', '\n  });\n')
            + appBetween('  const switchSession = async (', '\n  };\n')
            + quotaSource() + (quota ? fetchSource() : '');
        type Slice = { switchSession: (id: string, scope: unknown) => Promise<boolean>; scanUsedStorage: () => Promise<void> };
        // The render that runs the switch: it shows the outgoing tab.
        const before = await runAppSlice(source, render(), '{ switchSession, scanUsedStorage }') as Slice;
        const switched = await before.switchSession('dav-tab', connectScope());
        if (settled) {
            await settled(invoke);
        } else if (quota) {
            await scanDone(rig, invoke);
        } else {
            // The next render: the switch's own state, the live params
            // derived from it as App derives them.
            const after = await runAppSlice(source, render(), '{ switchSession, scanUsedStorage }') as Slice;
            await after.scanUsedStorage();
        }
        const tab = state.sessions.find(s => s.id === 'dav-tab')!;
        const providerConnects = runConnect.mock.calls.filter(([command]) => command === 'provider_connect');
        /** The render after the switch, as App makes it from the switch's state. */
        const next = async () => await runAppSlice(source, render(), '{ fetchStorageQuota, scanUsedStorage }') as {
            fetchStorageQuota: (protocol?: string, params?: ConnectionParams) => Promise<void>; scanUsedStorage: () => Promise<void>;
        };
        return { switched, logger, notify, scanArgs, tab, providerConnects, persistedOn: rig.scanWrites(),
            apiWrites: rig.apiWrites(), store: rig.store, shown: rig.display.current, invoke, next };
    }

    it('names the reopened folder after a real reconnect and the first folder on a live slot reuse', async () => {
        // A real reconnect: the provider is opened at /photos/2026, so the
        // scan request names /photos/2026 (never /photos, which this root
        // would turn into /photos/2026/photos).
        const reconnect = await switchThenScan({ liveSlot: false, saved: true });
        expect(reconnect.switched).toBe(true);
        expect(reconnect.logger.error).not.toHaveBeenCalled();
        expect(reconnect.providerConnects.map(([, params]) => params.initial_path)).toEqual(['/photos/2026']);
        expect(reconnect.scanArgs).toEqual([{ path: '/photos/2026' }]);
        expect((reconnect.tab.scanCapture as ScanCapture).root).toBe('/photos/2026');
        expect(reconnect.notify.error).not.toHaveBeenCalled();
        // A subfolder of P's start: shown, never saved as P's used.
        expect(reconnect.persistedOn).toEqual([]);

        // A live slot reuse opens no provider: the one the first connect
        // opened at /photos is still there, and the scan names /photos, P's
        // own start, whose used it saves.
        const reuse = await switchThenScan({ liveSlot: true, saved: true });
        expect(reuse.switched).toBe(true);
        expect(reuse.providerConnects).toEqual([]);
        expect(reuse.scanArgs).toEqual([{ path: '/photos' }]);
        expect((reuse.tab.scanCapture as ScanCapture).root).toBe('/photos');
        expect(reuse.notify.error).not.toHaveBeenCalled();
        expect(reuse.persistedOn).toEqual(['P']);
    });

    it('invents no capture for a tab that had none, and scans the folder the tab stands in', async () => {
        // A Quick Connect tab: no saved profile, no capture. The reconnect
        // opens /photos/2026 as well, and the scan falls back to the folder
        // the tab lists, which is that root.
        const quick = await switchThenScan({ liveSlot: false, saved: false });
        expect(quick.switched).toBe(true);
        expect(quick.providerConnects.map(([, params]) => params.initial_path)).toEqual(['/photos/2026']);
        expect(quick.tab.scanCapture).toBeNull();
        expect(quick.scanArgs).toEqual([{ path: '/photos/2026' }]);
        expect(quick.notify.error).not.toHaveBeenCalled();
    });
    it('scans the folder a Quick Connect tab stands in when it only matches a saved profile by host and user', async () => {
        // The tab carries no profile id: the saved profile P matches its
        // endpoint and user, whose start folder is /photos. The tab was
        // opened at /photos/2026 and scans that folder, never P's start
        // folder (review on #1712).
        const quick = await switchThenScan({ liveSlot: false, saved: false, profileListed: true });
        expect(quick.switched).toBe(true);
        expect(quick.providerConnects.map(([, params]) => params.initial_path)).toEqual(['/photos/2026']);
        expect(quick.scanArgs).toEqual([{ path: '/photos/2026' }]);
        // Another folder's used is shown, never saved as P's.
        expect(quick.persistedOn).toEqual([]);
        expect(quick.notify.error).not.toHaveBeenCalled();

        // The same tab standing in P's own start folder scans it and saves
        // the figure on P's card.
        const atStart = await switchThenScan({ liveSlot: false, saved: false, profileListed: true, at: '/photos' });
        expect(atStart.scanArgs).toEqual([{ path: '/photos' }]);
        expect(atStart.persistedOn).toEqual(['P']);
    });

    // What an answer without figures leaves on the account's profile: that the
    // server has none, and no figure.
    const noQuota = { lastQuota: undefined, lastQuotaStatus: { state: 'unsupported', checked_at: expect.any(String) } };

    // The switch reads the quota at once, in the render that still shows the
    // outgoing tab: neither that tab's session (its id, its capture) nor its
    // folder may name what the incoming one scans (review on #1712, R7J 3).
    it.each([
        ['empty', 'Q'], ['empty', 'unbound'], ['empty', 'ftp'],
        ['usable', 'Q'], ['usable', 'unbound'],
        ['none', 'Q'], ['none', 'unbound'],
    ] as const)('the automatic scan of a Quick Connect tab after a switch (quota %s, outgoing %s) reads the tab it switched to', async (quota, outgoing) => {
        const qBefore = structuredClone(qProfile);
        const quick = await switchThenScan({ liveSlot: false, saved: false, profileListed: true, outgoing, quota });
        expect(quick.switched).toBe(true);
        expect(quick.logger.error).not.toHaveBeenCalled();
        expect(quick.providerConnects.map(([, params]) => params.initial_path)).toEqual(['/photos/2026']);
        // The folder the tab stands in: not P's start, not the concurrent
        // /photos capture, not the outgoing tab's folder or start.
        expect(quick.scanArgs).toEqual([{ path: '/photos/2026' }]);
        // The live figure is the scan's, on the total the quota read showed.
        const total = quota === 'usable' ? 100 : 0;
        expect(quick.shown).toEqual({ used: 10, total, free: Math.max(total - 10, 0), files: 1 });
        // A subfolder's used is saved nowhere; Q is never written.
        expect(quick.persistedOn).toEqual([]);
        expect(quick.store.get('Q')).toEqual(qBefore);
        // The account quota the server reported is P's: same endpoint, same
        // user. Nothing else lands on P.
        expect(quick.apiWrites).toEqual(quota === 'usable' ? ['P'] : []);
        if (quota === 'none') expect(quick.store.get('P')).toEqual(savedProfile);
        if (quota === 'empty') expect(quick.store.get('P')).toEqual({ ...savedProfile, ...noQuota });
        expect(quick.notify.error).not.toHaveBeenCalled();
    });

    it('saves the automatic scan of a Quick Connect tab that stands in the start folder of the profile it matches', async () => {
        const atStart = await switchThenScan({ liveSlot: false, saved: false, profileListed: true, outgoing: 'Q', quota: 'empty', at: '/photos' });
        expect(atStart.scanArgs).toEqual([{ path: '/photos' }]);
        expect(atStart.persistedOn).toEqual(['P']);
        expect((atStart.store.get('P')!.lastQuota as { used: number }).used).toBe(10);
        expect(atStart.store.get('Q')).toEqual(qProfile);
    });

    it('the automatic scan of a saved tab after a switch reads its own capture, below its start, and saves nothing', async () => {
        const reconnect = await switchThenScan({ liveSlot: false, saved: true, outgoing: 'Q', quota: 'empty' });
        expect(reconnect.scanArgs).toEqual([{ path: '/photos/2026' }]);
        expect(reconnect.persistedOn).toEqual([]);
        expect(reconnect.store.get('P')).toEqual({ ...savedProfile, ...noQuota });
        expect(reconnect.store.get('Q')).toEqual(qProfile);
        // A live slot reuse stands in P's start through its own capture.
        const reuse = await switchThenScan({ liveSlot: true, saved: true, outgoing: 'Q', quota: 'empty' });
        expect(reuse.scanArgs).toEqual([{ path: '/photos' }]);
        expect(reuse.persistedOn).toEqual(['P']);
        expect(reuse.store.get('Q')).toEqual(qProfile);
    });

    // Review on #1712 (R8 item 6): a real reconnect rebuilds the connection
    // (an InfiniCloud node discovered again, the URL the MEGAcmd bridge
    // serves now). The tab, its capture, the switch's own quota read and the
    // next read all use the rebuilt connection, never the one from before.
    describe('after a reconnect that rebuilt the connection', () => {
        const flush = () => new Promise(resolve => setTimeout(resolve, 0));
        const called = (command: string) => async (invoke: ReturnType<typeof vi.fn>) => {
            await vi.waitFor(() => expect(invoke.mock.calls.map(([name]) => name)).toContain(command));
            for (let i = 0; i < 5; i++) await flush();
        };

        it("reads the quota of the node the discovery found, keeps it on the tab and saves it on the tab's own card only", async () => {
            const host = 'https://ogi.teracloud.jp/dav';
            const infini = { id: 'I', name: 'InfiniCloud', protocol: 'webdav', providerId: 'infinicloud', host, port: 443, username: 'u', initialPath: '/', options: { apiKey: 'fixture-key' } };
            const params: ConnectionParams = { protocol: 'webdav', providerId: 'infinicloud', server: host, port: 443, username: 'u', password: 'tab-secret',
                options: { apiKey: 'fixture-key', infinicloudNode: 'n1' }, savedServerId: 'I' };
            const nodes: unknown[] = [];
            const run = await switchThenScan({
                liveSlot: false, saved: false, outgoing: 'Q', quota: 'usable', listed: [infini, qProfile], tab: { params, opened: '/' },
                answer: (command, args) => {
                    if (command === 'infinicloud_discover') return { node: 'n2', webdav_url: host, capacity: 20, user: 'u', introduce_code: 'code' };
                    if (command === 'infinicloud_quota') { nodes.push(args!.node); return { total: 100, used: 7, available: 93 }; }
                    return undefined;
                },
                settled: called('infinicloud_quota'),
            });
            expect(run.switched).toBe(true);
            // The quota read the switch started asked the new node.
            expect(nodes).toEqual(['n2']);
            // The tab keeps the rebuilt connection with its own password, and
            // a capture made on it at the folder the reconnect opened.
            const live = run.tab.connectionParams as ConnectionParams;
            expect(live.options?.infinicloudNode).toBe('n2');
            expect(live.password).toBe('tab-secret');
            expect(captureIsOf(run.tab.scanCapture as ScanCapture, live)).toBe(true);
            expect((run.tab.scanCapture as ScanCapture).root).toBe('/photos/2026');
            // The next read, from the render that shows the tab, asks n2 too.
            await (await run.next()).fetchStorageQuota('webdav');
            await flush();
            expect(nodes).toEqual(['n2', 'n2']);
            expect(run.store.get('I')!.lastQuota).toMatchObject({ used: 7, total: 100, usedSource: 'api' });
            expect(run.store.get('Q')).toEqual(qProfile);
        });

        it.each([
            ['a tab of the bridge profile', 'M'],
            ['a Quick Connect tab', undefined],
        ] as const)('binds %s to the URL the MEGAcmd bridge serves now, and saves its quota on that profile only', async (_label, savedServerId) => {
            // M names the bridge as it serves now; Old names the address it had.
            const bridge = (id: string, name: string, port: number) => ({ id, name, protocol: 'webdav', providerId: 'megacmd-webdav',
                host: `http://127.0.0.1:${port}`, port, username: '', initialPath: '/', options: { anonymous: true } });
            const current = bridge('M', 'MEGAcmd', 4444);
            const old = bridge('Old', 'MEGAcmd before', 4443);
            const params: ConnectionParams = { protocol: 'webdav', providerId: 'megacmd-webdav', server: 'http://127.0.0.1:4443', port: 4443, username: '',
                password: '', options: { anonymous: true }, ...(savedServerId && { savedServerId }) };
            const run = await switchThenScan({
                liveSlot: false, saved: false, outgoing: 'Q', quota: 'usable', listed: [current, old, qProfile], tab: { params, opened: '/' },
                answer: command => (command === 'mega_webdav_url' ? 'http://127.0.0.1:4444/' : undefined),
                settled: called('provider_storage_info'),
            });
            expect(run.switched).toBe(true);
            expect(run.providerConnects.map(([, sent]) => sent.server)).toEqual(['http://127.0.0.1:4444/']);
            const live = run.tab.connectionParams as ConnectionParams;
            expect([live.server, live.port]).toEqual(['http://127.0.0.1:4444/', 4444]);
            expect(captureIsOf(run.tab.scanCapture as ScanCapture, live)).toBe(true);
            expect(run.store.get('M')!.lastQuota).toMatchObject({ used: 5, total: 100, usedSource: 'api' });
            expect(run.store.get('Old')).toEqual(old);
            expect(run.store.get('Q')).toEqual(qProfile);
        });

    // Review R11 on #1712 (F3): a tab of P whose JSON has no user name logged
    // in with the login of P's structured credential, which stays in Rust.
    // The switch probes the slot with no login, and the backend refuses a
    // slot whose login it cannot match
    // (a_tab_without_its_login_is_not_the_slot_of_a_login_the_vault_resolved):
    // the switch then reconnects with the saved credential.
    it('probes a saved tab that does not know its login with no login, and reconnects when the slot is not its', async () => {
        const params = { protocol: 'webdav', server: 'https://dav.example.test', port: 443, username: '', password: '',
            options: {}, savedServerId: 'P', useSavedCredential: true } as unknown as ConnectionParams;
        const run = await switchThenScan({ liveSlot: false, saved: true, tab: { params, opened: null }, settled: async () => undefined });
        const probes = run.invoke.mock.calls.filter(([command]) => command === 'provider_probe_alive');
        expect(probes).toHaveLength(1);
        expect(probes[0][1]).toMatchObject({ protocol: 'webdav', username: null, profileId: 'P' });
        expect(run.providerConnects).toHaveLength(1);
        expect(run.providerConnects[0][1]).toMatchObject({ profile_id: 'P', username: '', use_saved_credential: true });
    });

    // Review R10 on #1712 (item 2B, 2C): the switch probes the backend slot
    // directly, so its probe carries what the tab's connect sent: the WebDAV
    // scheme override, and the S3 endpoint and signing region a preset left
    // implicit in the options. The backend rebuilds the slot's target with
    // the same values (a_webdav_slot_and_tab_compare_the_scheme_each_connect_resolves,
    // an_s3_slot_is_its_exact_signing_region_and_its_endpoint).
    it.each([
        ['a WebDAV tab with a scheme override', { protocol: 'webdav', server: 'dav.example.test', port: 8443, username: 'u', password: '',
            options: { webdavScheme: 'http', basePath: '/team' } }, ['tlsMode', 'tls_mode']],
        ['an S3 tab of a preset with implicit options', { protocol: 's3', providerId: 'ibm-cos', server: '', port: 443, username: 'AKIAFIXTURE', password: '',
            options: { bucket: 'b' } }, ['endpoint', 'endpoint', 'region', 'region']],
    ] as const)('probes %s with the values its connect sends', async (_label, params, keys) => {
        const run = await switchThenScan({ liveSlot: false, saved: false, tab: { params: params as unknown as ConnectionParams, opened: null }, settled: async () => undefined });
        const probe = run.invoke.mock.calls.find(([command]) => command === 'provider_probe_alive')?.[1] as Record<string, unknown>;
        expect(probe).toBeDefined();
        const sent = run.providerConnects[0][1] as Record<string, unknown>;
        for (let k = 0; k < keys.length; k += 2) {
            expect(sent[keys[k + 1]], keys[k + 1]).toBeTruthy();
            expect(probe[keys[k]], keys[k]).toBe(sent[keys[k + 1]]);
        }
    });
    });
});

// Review on #1712 (R7J 4): a recursive figure is saved on a profile only when
// it measured that profile's own start folder over a connection the profile
// owns; an account figure only on an owning profile. Checked again on the
// stored profile when it is written.
describe('Where a used-storage figure is saved', () => {
    const baseline = { used: 999, total: 0, usedSource: 'scan', used_at: '2026-01-01T00:00:00.000Z', fileCount: 9, fetched_at: '2026-01-01T00:00:00.000Z' };
    const davParams: ConnectionParams = { protocol: 'webdav', server: 'https://dav.example.test/dav', port: 443, username: 'u', password: '', options: {} };
    const profileP = { id: 'P', name: 'Photos', protocol: 'webdav', host: 'https://dav.example.test/dav', port: 443, username: 'u', initialPath: '/photos', options: {}, lastQuota: baseline };

    /** App's real Quick Connect profile adoption (connectToFtp), with App's
     *  real resolveLiveProfile, over `profiles`. */
    async function adopt(profiles: Array<Record<string, unknown>>, params: ConnectionParams): Promise<ConnectionParams> {
        const block = appBetween('    if (!effectiveParams.savedServerId) {\n      try {\n        const all = (await loadSavedServerProfiles()) || [];', '      } catch { /* best-effort profile linkage only */ }\n    }\n');
        const run = await runAppSlice(appBetween('  const resolveLiveProfile = (', '\n  };\n')
            + `\nconst adopt = async (effectiveParams) => {\n${block}\n  return effectiveParams;\n};`, {
            loadSavedServerProfiles: async () => profiles.map(p => structuredClone(p)), isOAuth: false, protocol: 'webdav',
            findActiveModeGroup, profileMatchesConnection,
        }, 'adopt') as (params: ConnectionParams) => Promise<ConnectionParams>;
        return run({ ...params });
    }

    /** The tab a provider connect makes (connectToFtp, onSavedServerConnect):
     *  with an id, it captures the folder it opened on its endpoint. */
    const connectedTab = (params: ConnectionParams, opened: string, current = opened): QuotaTab => ({
        params, savedServerId: params.savedServerId || null, currentPath: current,
        capture: params.savedServerId ? scanCaptureOf(params, opened) : null,
    });

    /** App's real scan (or quota read) of `tab` on an in-memory store. With
     *  `manual` the status bar scan of the render that shows the tab runs;
     *  otherwise the connect's quota read. `whileScanning` runs while the
     *  scan request is out. */
    async function measure(profiles: Array<Record<string, unknown>>, tab: QuotaTab, options: {
        manual?: boolean; usage?: { used: number; total: number }; megacmd?: [number, number];
        whileScanning?: (store: Map<string, Record<string, unknown>>) => void;
    } = {}) {
        const store = new Map<string, Record<string, unknown>>(profiles.map(p => [p.id as string, structuredClone(p)]));
        const scanRequests: unknown[] = [];
        const refs = { quotaVersionRef: { current: 0 }, quotaConnectionRef: { current: 0 }, scanInFlightRef: { current: false } };
        const invoke = vi.fn(async (command: string, args?: Record<string, unknown>) => {
            if (command === 'provider_storage_info') return { ...(options.usage ?? { used: 0, total: 0 }), free: 0 };
            if (command === 'mega_df_query') return options.megacmd;
            if (command === 'provider_scan_used') {
                scanRequests.push(args);
                await Promise.resolve();
                options.whileScanning?.(store);
                return { used: 10, file_count: 1, dir_count: 0, truncated: false, method: 'bfs' };
            }
            return undefined;
        });
        const session = { id: 'tab', savedServerId: tab.savedServerId ?? undefined, remotePath: tab.currentPath, connectionParams: tab.params, scanCapture: tab.capture };
        // Every figure the status bar showed, functional updates applied.
        const shown: unknown[] = [];
        const setStorageQuota = (next: unknown) => {
            shown.push(typeof next === 'function' ? (next as (prev: unknown) => unknown)(shown[shown.length - 1] ?? null) : next);
        };
        const slice = await runAppSlice(
            appBetween('const isMegaCmdQuotaProfile = (', '\n};\n')
            + appBetween('  const persistQuotaToProfile = async (', '\n  };\n')
            + appBetween('  const fetchStorageQuota = async (', '\n  };\n')
            + appBetween('  const currentQuotaTab = (', '\n  };\n')
            + appBetween('  const scanUsedStorage = async (', '\n  };\n'), {
                ...refs, usedScanStatus: null, invoke,
                sessions: [session], activeSessionId: 'tab', currentRemotePath: tab.currentPath, liveConnectionParams: tab.params,
                loadSavedServerProfiles: async () => [...store.values()].map(p => structuredClone(p)),
                mergeSavedServerProfile: async (id: string, update: (p: Record<string, unknown>) => Record<string, unknown>) => {
                    const current = store.get(id);
                    if (current) store.set(id, await update(current));
                    return [...store.values()];
                },
                setServersRefreshKey: vi.fn(), setStorageQuota, setUsedScanStatus: vi.fn(),
                quotaTabOf, resolveQuotaOwner, quotaScanRoot, scanMeasuresProfileStart, profileOwnsConnection, profileHoldsAccount, usedScanRoot,
                // App's own cap rules, so a manual cap a profile lends shows.
                effectiveManualCap, s3PresetReportsUsage: () => false,
                connectionSupportsStorageQuota: () => !!options.usage,
                resolveEffectiveQuota, withQuotaAnswer,
                shouldPersistUsedScan: () => true, usedScanBoundKey: () => null, formatBytes: String,
                listen: async () => () => undefined, notify: { info: vi.fn(), success: vi.fn(), error: vi.fn() },
                activityLog: { log: vi.fn(() => 'scan-log'), updateEntry: vi.fn() }, t: (key: string) => key,
            }, '{ fetchStorageQuota, scanUsedStorage }') as {
                fetchStorageQuota: (protocol: string, params: ConnectionParams, lifecycle: unknown) => Promise<void>;
                scanUsedStorage: () => Promise<void>;
            };
        if (options.manual) {
            await slice.scanUsedStorage();
        } else {
            await slice.fetchStorageQuota(tab.params.protocol!, tab.params, { newConnection: true, tab });
            await vi.waitFor(() => expect(refs.scanInFlightRef.current).toBe(false));
        }
        return { store, scanRequests, invoke, shown };
    }

    it('keeps the baseline of a profile when an adopted Quick Connect or a saved tab measured a folder below its start', async () => {
        // A Quick Connect to P's endpoint and user, opened at /photos/2026:
        // the connect adopts P's id (for the card filter) and captures the
        // folder it opened.
        const adopted = await adopt([profileP], davParams);
        expect(adopted.savedServerId).toBe('P');
        const quick = await measure([profileP], connectedTab(adopted, '/photos/2026'), { manual: true });
        expect(quick.scanRequests).toEqual([{ path: '/photos/2026' }]);
        expect(quick.store.get('P')).toEqual(profileP);

        // A saved tab of P reconnected below its start (the switch recaptures
        // the folder the reconnect opened).
        const below = await measure([profileP], connectedTab({ ...davParams, savedServerId: 'P' }, '/photos/2026'), { manual: true });
        expect(below.scanRequests).toEqual([{ path: '/photos/2026' }]);
        expect(below.store.get('P')).toEqual(profileP);

        // Standing below the start of a tab that opened the start: the scan
        // reads the start, and saves it.
        const fromStart = await measure([profileP], connectedTab({ ...davParams, savedServerId: 'P' }, '/photos', '/photos/2026'), { manual: true });
        expect(fromStart.scanRequests).toEqual([{ path: '/photos' }]);
        expect(fromStart.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan', fileCount: 1 });

        // The adopted Quick Connect opened at P's start: its figure is P's.
        const quickAtStart = await measure([profileP], connectedTab(adopted, '/photos'), { manual: true });
        expect(quickAtStart.scanRequests).toEqual([{ path: '/photos' }]);
        expect(quickAtStart.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
    });

    it('saves an account quota on the profile that owns the connection, wherever the tab stands', async () => {
        const below = { ...davParams, savedServerId: 'P' };
        const owned = await measure([profileP], connectedTab(below, '/photos/2026'), { usage: { used: 5, total: 100 } });
        expect(owned.store.get('P')!.lastQuota).toMatchObject({ total: 100, used: 999, usedSource: 'scan' });
        // A tab that carries P's id over another server: P is not its account.
        const elsewhere = { ...below, server: 'https://other.example.test/dav' };
        const foreign = await measure([profileP], connectedTab(elsewhere, '/photos'), { usage: { used: 5, total: 100 } });
        expect(foreign.store.get('P')).toEqual(profileP);
    });

    it.each([
        ['another https host', { server: 'https://other.example.test/dav' }],
        // A URL with a scheme names its own port (the port field is not read).
        ['another port', { server: 'https://dav.example.test:8443/dav' }],
        ['another base URL', { server: 'https://dav.example.test/other' }],
        ['an anonymous session', { options: { anonymous: true } }],
    ] as const)('neither adopts nor feeds a WebDAV profile from %s with the same user and folder', async (_label, change) => {
        const params = { ...davParams, ...change } as ConnectionParams;
        const adopted = await adopt([profileP], params);
        expect(adopted.savedServerId).toBeUndefined();
        // Standing in /photos, P's start folder by name.
        const quick = await measure([profileP], connectedTab(adopted, '/photos'), { manual: true });
        expect(quick.scanRequests).toEqual([{ path: '/photos' }]);
        expect(quick.store.get('P')).toEqual(profileP);
        // Its account quota is not P's either.
        const usage = await measure([profileP], connectedTab(adopted, '/photos'), { usage: { used: 5, total: 100 } });
        expect(usage.store.get('P')).toEqual(profileP);
    });

    it('a Quick Connect with no id on the same endpoint feeds the profile it matches from its start folder only', async () => {
        // P listed after the connect: the tab carries no id.
        const unbound = connectedTab({ ...davParams }, '/photos');
        const atStart = await measure([profileP], unbound, { manual: true });
        expect(atStart.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
        const below = await measure([profileP], connectedTab({ ...davParams }, '/photos/2026'), { manual: true });
        expect(below.store.get('P')).toEqual(profileP);
    });

    it.each([
        ['moved to another server', { host: 'https://other.example.test/dav' }],
        ['given another start folder', { initialPath: '/other' }],
        ['given another user', { username: 'v' }],
    ] as const)('leaves a profile %s while the scan ran as it is now', async (_label, edit) => {
        const tab = connectedTab({ ...davParams, savedServerId: 'P' }, '/photos');
        const edited = await measure([profileP], tab, { manual: true, whileScanning: store => store.set('P', { ...store.get('P')!, ...edit }) });
        expect(edited.scanRequests).toEqual([{ path: '/photos' }]);
        expect(edited.store.get('P')).toEqual({ ...profileP, ...edit });
        // Untouched meanwhile, the same scan is saved.
        const plain = await measure([profileP], tab, { manual: true });
        expect(plain.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
    });

    // An edit of a non-WebDAV profile's server is noticed too: the host, and
    // the port when both server fields carry one. An OAuth profile's host is
    // a display name and is not compared.
    it.each([
        ['an SFTP profile moved to another host', 'sftp', 'box.example.test', 'u', { host: 'other.example.test' }, false],
        ['an S3 profile moved to another endpoint', 's3', 'https://s3.example.test', 'AKIAFIXTURE', { host: 'https://s3.other.example.test' }, false],
        // The port field is the port the connect uses (a port written in the
        // host is not read when the field names one).
        ['an FTP profile moved to another port', 'ftp', 'ftp.example.test', 'u', { port: 2122 }, false],
        ['an FTP profile whose host only gained its scheme', 'ftp', 'ftp.example.test', 'u', { host: 'ftp://ftp.example.test' }, true],
        ['an OAuth profile renamed', 'googledrive', 'www.googleapis.com', '', { host: 'Renamed Drive' }, true],
    ] as const)('checks the server of %s while the scan ran', async (_label, protocol, server, username, edit, saved) => {
        const profile = { id: 'S', name: 'Server', protocol, host: protocol === 'googledrive' ? 'My Drive' : server, port: 22, username, initialPath: '/data', options: {} };
        const params: ConnectionParams = { protocol: protocol as ProviderType, server, port: 22, username, password: '', options: {}, savedServerId: 'S' };
        const tab = connectedTab(params, '/data');
        const edited = await measure([profile], tab, { manual: true, whileScanning: store => store.set('S', { ...store.get('S')!, ...edit }) });
        expect(edited.scanRequests).toEqual([{ path: '/data' }]);
        if (saved) expect(edited.store.get('S')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
        else expect(edited.store.get('S')).toEqual({ ...profile, ...edit });
        // Untouched meanwhile, the same scan is saved.
        const plain = await measure([profile], tab, { manual: true });
        expect(plain.store.get('S')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
    });

    // Review on #1712 (R8 item 5): where a connection lands is the WebDAV URL
    // with the base path the builder splices in, the effective port, the S3
    // bucket. A connection that differs from a profile in one of them alone
    // is not that profile's: no adoption, no reuse of its live tab, no figure
    // saved on its card, and none of its cache, cap or scan opt-in lent.
    describe('a connection that differs from a profile only in its base path, port or bucket', () => {
        type Case = [string, { protocol: string; host: string; port: number; username: string }, Record<string, unknown>,
            { port?: number; options?: Record<string, unknown> }];
        const cases: Case[] = [
            ['the WebDAV base path', { protocol: 'webdav', host: 'https://dav.example.test', port: 443, username: 'u' },
                { basePath: '/team-a' }, { options: { basePath: '/team-b' } }],
            ['the numeric port', { protocol: 'sftp', host: 'box.example.test', port: 22, username: 'u' }, {}, { port: 2222 }],
            ['the S3 bucket', { protocol: 's3', host: 'https://s3.example.test', port: 443, username: 'AKIAFIXTURE' },
                { bucket: 'bucket-a' }, { options: { bucket: 'bucket-b' } }],
            // R9 review: the user name goes into the URL as the backend fills
            // it, one encoded segment: `/dav/{username}` for `x?y` requests
            // /dav/x%3Fy/, a written `/dav/x?y` requests /dav/x/?y.
            ['the WebDAV base a user name with ? fills', { protocol: 'webdav', host: 'https://dav.example.test', port: 443, username: 'x?y' },
                { basePath: '/dav/{username}' }, { options: { basePath: '/dav/x?y' } }],
            ['the WebDAV base a user name with # fills', { protocol: 'webdav', host: 'https://dav.example.test', port: 443, username: 'x#y' },
                { basePath: '/dav/{username}' }, { options: { basePath: '/dav/x#y' } }],
            // R10 review: the provider trims the path alone, so a slash that
            // ends the base's query is part of the request (/dav/?view=x/).
            ['the slash that ends a WebDAV base query', { protocol: 'webdav', host: 'https://dav.example.test', port: 443, username: 'u' },
                { basePath: '/dav?view=x/' }, { options: { basePath: '/dav?view=x' } }],
            // The endpoint's path prefix keeps its case on the wire
            // (providers/s3.rs endpoint()): /Team/b/ and /team/b/ are two trees.
            ['the S3 endpoint path case', { protocol: 's3', host: 'https://gateway.example.test/Team', port: 443, username: 'AKIAFIXTURE' },
                { bucket: 'b', pathStyle: true, endpoint: 'https://gateway.example.test/Team' },
                { options: { bucket: 'b', pathStyle: true, endpoint: 'https://gateway.example.test/team' } }],
            // The signing region as written: SigV4's scope is case-sensitive.
            ['the S3 signing region case', { protocol: 's3', host: 'https://gateway.example.test', port: 443, username: 'AKIAFIXTURE' },
                { bucket: 'b', endpoint: 'https://gateway.example.test', region: 'Lab-1' },
                { options: { bucket: 'b', endpoint: 'https://gateway.example.test', region: 'lab-1' } }],
            // R11 review (F2): the connect places the port field in the
            // endpoint's authority, and a schemeless gateway on 9000 is
            // reached over http: two gateways on one host and two ports, or
            // one host over http and https, are two destinations.
            ['the S3 gateway port', { protocol: 's3', host: 'https://gateway.example.test', port: 9000, username: 'AKIAFIXTURE' },
                { bucket: 'b', endpoint: 'https://gateway.example.test', region: 'lab-1' }, { port: 9001 }],
            ['the S3 scheme a gateway without one resolves', { protocol: 's3', host: 'gateway.example.test', port: 9000, username: 'AKIAFIXTURE' },
                { bucket: 'b', endpoint: 'gateway.example.test', region: 'lab-1' },
                { options: { bucket: 'b', endpoint: 'https://gateway.example.test', region: 'lab-1' } }],
        ];
        const profileOf = ([, server, dest]: Case, extra: Record<string, unknown> = { lastQuota: baseline }) => ({
            id: 'P', name: 'Profile', ...server, initialPath: '/photos',
            options: { ...dest, manualTotalBytes: 1000, autoScanUsedOnConnect: true }, ...extra,
        });
        const liveOf = ([, server, dest]: Case): ConnectionParams => ({
            protocol: server.protocol as ProviderType, server: server.host, port: server.port, username: server.username, password: '', options: { ...dest },
        });
        const otherOf = (c: Case): ConnectionParams => ({ ...liveOf(c), ...c[3] } as ConnectionParams);
        /** No figure of the profile on screen: neither its scanned 999 nor its 1000 cap. */
        const lendsNothing = (shown: unknown[]) => {
            for (const figure of shown) {
                expect((figure as { used?: number } | null)?.used).not.toBe(999);
                expect((figure as { total?: number } | null)?.total).not.toBe(1000);
            }
        };

        it.each(cases)('a Quick Connect that differs in %s adopts nothing and feeds nothing', async (...c) => {
            const profile = profileOf(c);
            expect((await adopt([profile], otherOf(c))).savedServerId).toBeUndefined();
            // Positive control: the same destination is adopted.
            expect((await adopt([profile], liveOf(c))).savedServerId).toBe('P');
            const quick = await measure([profile], connectedTab(otherOf(c), '/photos'), { manual: true });
            expect(quick.scanRequests).toHaveLength(1);
            expect(quick.store.get('P')).toEqual(profile);
            lendsNothing(quick.shown);
        });

        it.each(cases)("a tab that carries the profile's id but differs in %s updates no card and reads none of its figures", async (...c) => {
            const profile = profileOf(c);
            const tab = connectedTab({ ...otherOf(c), savedServerId: 'P' }, '/photos');
            // The status bar scan: the profile's cap is not the denominator.
            const scan = await measure([profile], tab, { manual: true });
            expect(scan.store.get('P')).toEqual(profile);
            lendsNothing(scan.shown);
            // An account quota the server reported is not the profile's.
            const usage = await measure([profile], tab, { usage: { used: 5, total: 100 } });
            expect(usage.store.get('P')).toEqual(profile);
            // A 0/0 answer, and a connection with no usage API at all: no
            // cached figure or cap of the profile is shown.
            for (const options of [{ usage: { used: 0, total: 0 } }, {}]) {
                const read = await measure([profile], tab, options);
                expect(read.store.get('P')).toEqual(profile);
                expect(read.scanRequests).toEqual([]);
                lendsNothing(read.shown);
            }
            // Without a baseline, its scan opt-in starts no scan either.
            const optIn = profileOf(c, {});
            for (const options of [{ usage: { used: 0, total: 0 } }, {}]) {
                const read = await measure([optIn], tab, options);
                expect(read.scanRequests).toEqual([]);
                expect(read.store.get('P')).toEqual(optIn);
            }
            // Positive control: the profile's own destination reads its cache
            // and its cap, starts the opted-in scan, and saves on its card.
            const own = connectedTab({ ...liveOf(c), savedServerId: 'P' }, '/photos');
            const cached = await measure([profile], own, { usage: { used: 0, total: 0 } });
            expect(cached.shown).toContainEqual(expect.objectContaining({ used: 999, total: 1000 }));
            const started = await measure([optIn], own, {});
            expect(started.scanRequests).toHaveLength(1);
            expect(started.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
        });

        it.each(cases)('an edit of %s alone while the scan ran leaves the profile as it is now', async (...c) => {
            const profile = profileOf(c);
            const tab = connectedTab({ ...liveOf(c), savedServerId: 'P' }, '/photos');
            const moved = { ...profile, ...c[3], options: { ...profile.options, ...c[3].options } };
            const edited = await measure([profile], tab, { manual: true, whileScanning: store => store.set('P', structuredClone(moved)) });
            expect(edited.store.get('P')).toEqual(moved);
            const plain = await measure([profile], tab, { manual: true });
            expect(plain.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
        });

        it.each(cases)("a connect that differs in %s does not reuse the profile's live tab", (...c) => {
            const open = { ...liveOf(c), savedServerId: 'P' };
            expect(reusesOpenTab(open, { ...otherOf(c), savedServerId: 'P' }, c[1].protocol)).toBe(false);
            expect(reusesOpenTab(open, { ...liveOf(c), savedServerId: 'P' }, c[1].protocol)).toBe(true);
            // A tab's capture is about the destination it was made on.
            expect(captureIsOf(scanCaptureOf(open, '/photos'), otherOf(c))).toBe(false);
            expect(captureIsOf(scanCaptureOf(open, '/photos'), liveOf(c))).toBe(true);
        });

        // The connect splits a port written in the host off and connects to
        // it, over the port field (splitInlineHostPort, parse_server_field):
        // a profile `box:2222` with port 22 lands on 2222, never on 22.
        it('reads a port written in the host before the port field, as the connect does', async () => {
            const profile = { id: 'P', name: 'Box', protocol: 'sftp', host: 'box.example.test:2222', port: 22, username: 'u', initialPath: '/photos' } as ServerProfile;
            const live = (server: string, port: number): ConnectionParams => ({ protocol: 'sftp', server, port, username: 'u', password: '' });
            const lands = live('box.example.test', 2222);
            expect(profileOwnsConnection(profile, lands)).toBe(true);
            expect(profileMatchesConnection(profile, lands)).toBe(true);
            expect((await adopt([{ ...profile }], lands)).savedServerId).toBe('P');
            // The field's 22 is not where the profile connects.
            const field = live('box.example.test', 22);
            expect(profileOwnsConnection(profile, field)).toBe(false);
            expect(profileMatchesConnection(profile, field)).toBe(false);
            expect((await adopt([{ ...profile }], field)).savedServerId).toBeUndefined();
            // Both sides written the same way still land on one port.
            expect(profileOwnsConnection(profile, live('box.example.test:2222', 22))).toBe(true);
            // A bracketed IPv6 host splits its port too; an unbracketed one,
            // and a number that is no port, leave the field standing.
            const v6 = { ...profile, host: '[2001:db8::1]:2222' } as ServerProfile;
            expect(profileOwnsConnection(v6, live('2001:db8::1', 2222))).toBe(true);
            expect(profileOwnsConnection(v6, live('2001:db8::1', 22))).toBe(false);
            expect(profileOwnsConnection({ ...profile, host: '2001:db8::1' } as ServerProfile, live('2001:db8::1', 22))).toBe(true);
            const noPort = { ...profile, host: 'box.example.test:70000' } as ServerProfile;
            expect(profileOwnsConnection(noPort, live('box.example.test:70000', 22))).toBe(true);
            expect(profileOwnsConnection(noPort, live('box.example.test:70000', 2222))).toBe(false);
        });

        it('reads one destination where the spellings differ but the connect lands on one', async () => {
            // An implicit default port and a written one.
            const sftp = { id: 'P', name: 'Box', protocol: 'sftp', host: 'box.example.test', username: 'u', initialPath: '/photos', options: {} };
            const written = { ...sftp, host: 'box.example.test:22' };
            const at22: ConnectionParams = { protocol: 'sftp', server: 'box.example.test', port: 22, username: 'u', password: '', options: {} };
            for (const profile of [sftp, written]) {
                expect((await adopt([profile], at22)).savedServerId).toBe('P');
                const saved = await measure([profile], connectedTab({ ...at22, savedServerId: 'P' }, '/photos'), { manual: true });
                expect(saved.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
            }
            expect((await adopt([sftp], { ...at22, port: 2222 })).savedServerId).toBeUndefined();
            // A DAV host with a path of its own: the builder ignores the base.
            const dav = { id: 'P', name: 'Dav', protocol: 'webdav', host: 'https://dav.example.test/dav', port: 443, username: 'u', initialPath: '/photos', options: { basePath: '/team-a' } };
            const other: ConnectionParams = { protocol: 'webdav', server: 'https://dav.example.test/dav', port: 443, username: 'u', password: '', options: { basePath: '/team-b' } };
            expect((await adopt([dav], other)).savedServerId).toBe('P');
            const davSaved = await measure([dav], connectedTab({ ...other, savedServerId: 'P' }, '/photos'), { manual: true });
            expect(davSaved.store.get('P')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
            expect(reusesOpenTab({ ...other, options: { basePath: '/team-a' }, savedServerId: 'P' }, { ...other, savedServerId: 'P' }, 'webdav')).toBe(true);
            // A base with or without its trailing slash is one collection.
            const slashed: ConnectionParams = { protocol: 'webdav', server: 'https://dav.example.test', port: 443, username: 'u', password: '', options: { basePath: '/dav/' } };
            const bare = { ...slashed, options: { basePath: '/dav' } };
            expect(reusesOpenTab({ ...slashed, savedServerId: 'P' }, { ...bare, savedServerId: 'P' }, 'webdav')).toBe(true);
            // Without ids the raw base still decides, as before.
            expect(reusesOpenTab(slashed, bare, 'webdav')).toBe(false);
            expect((await adopt([{ ...dav, id: 'D', host: 'https://dav.example.test', options: { basePath: '/dav/' } }], bare)).savedServerId).toBe('D');
            // A user name the URL encodes, written in the base the way the
            // backend fills it, is the same request (/dav/x%3Fy/).
            const encoded: ConnectionParams = { protocol: 'webdav', server: 'https://dav.example.test', port: 443, username: 'x?y', password: '', options: { basePath: '/dav/x%3Fy' } };
            const template = { ...encoded, options: { basePath: '/dav/{username}' } };
            expect(reusesOpenTab({ ...template, savedServerId: 'P' }, { ...encoded, savedServerId: 'P' }, 'webdav')).toBe(true);
            expect(captureIsOf(scanCaptureOf(template, '/photos'), encoded)).toBe(true);
            // An S3 endpoint whose scheme and host name alone differ in case,
            // or by a trailing slash, is one endpoint.
            const s3 = { id: 'S', name: 'S3', protocol: 's3', host: 'https://gateway.example.test/Team', port: 443, username: 'AKIAFIXTURE', initialPath: '/',
                options: { bucket: 'b', pathStyle: true, endpoint: 'https://gateway.example.test/Team', region: 'Lab-1' } };
            const s3Live: ConnectionParams = { protocol: 's3', server: 'https://gateway.example.test/Team', port: 443, username: 'AKIAFIXTURE', password: '',
                options: { bucket: 'b', pathStyle: true, endpoint: 'HTTPS://Gateway.Example.Test/Team/', region: 'Lab-1' } };
            expect((await adopt([s3], s3Live)).savedServerId).toBe('S');
            expect(reusesOpenTab({ ...s3Live, savedServerId: 'S' }, { ...s3Live, options: { ...s3.options }, savedServerId: 'S' }, 's3')).toBe(true);
        });

        it('refuses a WebDAV destination whose URL the user name cannot fill', () => {
            // The backend refuses `..` in a URL: such a connect opens nothing,
            // so it matches no tab, capture or profile, not even its twin.
            const dotted: ConnectionParams = { protocol: 'webdav', server: 'https://dav.example.test', port: 443, username: '..', password: '', options: { basePath: '/dav/{username}' } };
            expect(reusesOpenTab({ ...dotted, savedServerId: 'P' }, { ...dotted, savedServerId: 'P' }, 'webdav')).toBe(false);
            // Two Quick Connect copies, and one with an id (R10 review).
            expect(reusesOpenTab({ ...dotted }, { ...dotted }, 'webdav')).toBe(false);
            expect(reusesOpenTab({ ...dotted, savedServerId: 'P' }, { ...dotted }, 'webdav')).toBe(false);
            expect(captureIsOf(scanCaptureOf(dotted, '/photos'), dotted)).toBe(false);
            expect(profileOwnsConnection({ id: 'P', name: 'Dav', protocol: 'webdav', host: 'https://dav.example.test', port: 443, username: '..', initialPath: '/photos', options: { basePath: '/dav/{username}' } } as ServerProfile, dotted)).toBe(false);
        });

        // Review R10 on #1712 (item 1): P's live tab signed in as alice; P was
        // edited to bob. A Quick Connect as bob adopts P, and the probe would
        // answer alive for alice's tab: the connect goes on to sign in as bob.
        it.each([
            ['an SFTP user', 'sftp', 'box.example.test', 22, 'alice', 'bob', {}],
            ['the case of an SFTP user', 'sftp', 'box.example.test', 22, 'Alice', 'alice', {}],
            ['an S3 access key', 's3', 'https://s3.example.test', 443, 'AKIAFIXTUREONE', 'AKIAFIXTURETWO', { bucket: 'b' }],
        ] as const)('a connect as another login (%s) of an edited profile does not reactivate its old tab', async (_label, protocol, host, port, before, after, options) => {
            const edited = { id: 'P', name: 'Box', protocol, host, port, username: after, initialPath: '/photos', options: { ...options } };
            const asked: ConnectionParams = { protocol: protocol as ProviderType, server: host, port, username: after, password: '', options: { ...options } };
            const adopted = await adopt([edited], asked);
            expect(adopted.savedServerId).toBe('P');
            const open: ConnectionParams = { ...asked, username: before, savedServerId: 'P' };
            const other = await connectWhileTabIsOpen(open, adopted, protocol);
            expect(other.outcome).toBe('reconnects');
            expect(other.ctx.setActiveSessionId).not.toHaveBeenCalled();
            expect(other.ctx.setConnectionParams).not.toHaveBeenCalled();
            expect(other.ctx.confirmBackendConnection).not.toHaveBeenCalled();
            // Positive control: the tab of the same login, port written or
            // implied and host in another case, is reactivated.
            const same = await connectWhileTabIsOpen({ ...open, username: after, server: host.toUpperCase(), port: protocol === 'sftp' ? undefined : port }, adopted, protocol);
            expect(same.outcome).toBeUndefined();
            expect(same.ctx.setActiveSessionId).toHaveBeenCalledWith('s1');
        });

        // Review R11 on #1712 (F2): P's live tab is on the gateway's port
        // 9000; P was edited to 9001 with the same access key, bucket and
        // region. A Quick Connect to 9001 adopts P, and the probe would
        // answer alive for the 9000 tab: the connect goes on to 9001, and the
        // old tab's figures are not P's.
        it('a connect to another port of an S3 gateway does not reactivate the tab of the old port', async () => {
            const options = { bucket: 'photos', endpoint: 'https://gateway.example.test', region: 'lab-1' };
            const edited = { id: 'P', name: 'Gateway', protocol: 's3', host: 'https://gateway.example.test', port: 9001, username: 'AKIAFIXTURE', initialPath: '/', options };
            const asked: ConnectionParams = { protocol: 's3', server: 'https://gateway.example.test', port: 9001, username: 'AKIAFIXTURE', password: '', options: { ...options } };
            // Before the edit, P on 9000 is not the connect to 9001.
            expect((await adopt([{ ...edited, port: 9000 }], asked)).savedServerId).toBeUndefined();
            const adopted = await adopt([edited], asked);
            expect(adopted.savedServerId).toBe('P');
            const open: ConnectionParams = { ...asked, port: 9000, savedServerId: 'P' };
            const other = await connectWhileTabIsOpen(open, adopted, 's3');
            expect(other.outcome).toBe('reconnects');
            expect(other.ctx.setActiveSessionId).not.toHaveBeenCalled();
            expect(other.ctx.confirmBackendConnection).not.toHaveBeenCalled();
            // After the edit, the quota the 9000 tab reads is not saved on P.
            const stale = await measure([edited], connectedTab(open, '/'), { usage: { used: 5, total: 100 } });
            expect(stale.store.get('P')).toEqual(edited);
            // Positive controls: the tab of the same port, its host name in
            // another case, is reactivated, and its quota is P's.
            const same = await connectWhileTabIsOpen({ ...open, port: 9001, options: { ...options, endpoint: 'https://GATEWAY.Example.test/' } }, adopted, 's3');
            expect(same.outcome).toBeUndefined();
            expect(same.ctx.setActiveSessionId).toHaveBeenCalledWith('s1');
            const own = await measure([edited], connectedTab({ ...open, port: 9001 }, '/'), { usage: { used: 5, total: 100 } });
            expect(own.store.get('P')!.lastQuota).toMatchObject({ total: 100 });
        });

        it("saves a bucket's encryption only on a profile that still names that bucket", async () => {
            const b2 = { id: 'B', name: 'B2', protocol: 'backblaze', host: 'api.backblazeb2.com', username: 'key-id', options: { bucket: 'bucket-a' } };
            const params: ConnectionParams = { protocol: 'backblaze', server: 'api.backblazeb2.com', username: 'key-id', password: '', options: { bucket: 'bucket-a' }, savedServerId: 'B' };
            /** `afterLookup` edits the store once the profile was looked up,
             *  before the answer is written. */
            const read = async (tabParams: ConnectionParams, afterLookup?: (store: Map<string, Record<string, unknown>>) => void) => {
                const store = new Map<string, Record<string, unknown>>([['B', structuredClone(b2)]]);
                const slice = await runAppSlice(appBetween('  const persistBucketEncryptionToProfile = async (', '\n  };\n')
                    + appBetween('  const fetchBucketEncryption = async (', '\n  };\n'), {
                    invoke: vi.fn(async () => ({ state: 'on', mode: 'SSE-B2', algorithm: 'AES256' })),
                    loadSavedServerProfiles: async () => {
                        const listed = [...store.values()].map(p => structuredClone(p));
                        afterLookup?.(store);
                        return listed;
                    },
                    mergeSavedServerProfile: async (id: string, update: (p: Record<string, unknown>) => Record<string, unknown>) => {
                        const current = store.get(id);
                        if (current) store.set(id, update(current));
                        return [...store.values()];
                    },
                    resolveQuotaOwner, profileOwnsConnection,
                }, 'fetchBucketEncryption') as (protocol: string, tab: QuotaTab) => Promise<void>;
                await slice('backblaze', connectedTab(tabParams, '/'));
                await vi.waitFor(() => expect(store.get('B')).toBeDefined());
                await new Promise(resolve => setTimeout(resolve, 0));
                return store.get('B');
            };
            expect(await read(params)).toMatchObject({ lastBucketEncryption: { state: 'on' } });
            // Another bucket under B's id.
            expect(await read({ ...params, options: { bucket: 'bucket-b' } })).toEqual(b2);
            // B moved to another bucket while the answer was on its way.
            const moved = { ...b2, options: { bucket: 'bucket-b' } };
            expect(await read(params, store => store.set('B', structuredClone(moved)))).toEqual(moved);
        });

        it('bumps the used figure after an upload only on a profile the connection lands on', async () => {
            const profile = { id: 'P', name: 'Box', protocol: 'sftp', host: 'box.example.test', port: 22, username: 'u', options: {}, lastQuota: baseline };
            const bump = async (params: ConnectionParams) => {
                const store = new Map<string, Record<string, unknown>>([['P', structuredClone(profile)]]);
                const slice = await runAppSlice(appBetween('  const resolveLiveProfile = (', '\n  };\n')
                    + appBetween('  const handleQuotaAfterTransfer = (', '\n  };\n'), {
                    sessions: [{ id: 'tab', savedServerId: params.savedServerId, connectionParams: params }], activeSessionId: 'tab',
                    liveConnectionParams: params, connectionSupportsStorageQuota: () => false, s3PresetReportsUsage: () => false,
                    setStorageQuota: vi.fn(), setServersRefreshKey: vi.fn(),
                    loadSavedServerProfiles: async () => [...store.values()].map(p => structuredClone(p)),
                    mergeSavedServerProfile: async (id: string, update: (p: Record<string, unknown>) => Record<string, unknown>) => {
                        const current = store.get(id);
                        if (current) store.set(id, update(current));
                        return [...store.values()];
                    },
                    resolveEffectiveQuota: (used: number, total: number) => ({ used, total, totalSource: 'none' }),
                    profileMatchesConnection, profileOwnsConnection,
                }, 'handleQuotaAfterTransfer') as (info: { direction: string; bytes: number }) => void;
                slice({ direction: 'upload', bytes: 1 });
                await new Promise(resolve => setTimeout(resolve, 0));
                await new Promise(resolve => setTimeout(resolve, 0));
                return store.get('P')!.lastQuota as { used: number };
            };
            const live: ConnectionParams = { protocol: 'sftp', server: 'box.example.test', port: 22, username: 'u', password: '', savedServerId: 'P' };
            expect((await bump(live)).used).toBe(1000);
            expect((await bump({ ...live, port: 2222 })).used).toBe(999);
        });
    });

    // #385: the modes of a provider whose modes address one account (Koofr:
    // native API and WebDAV) share its account quota; a folder's used stays
    // with the mode that measured it, whose paths the other mode names its
    // own way.
    describe('across the modes of one account (#385)', () => {
        const webdavCard = { id: 'K', name: 'Koofr WebDAV', protocol: 'webdav', providerId: 'koofr', host: 'https://app.koofr.net/dav/Koofr',
            port: 443, username: 'me@example.test', initialPath: '/', options: {}, aeroCryptOverlay: { enabled: true, kind: 'aerocrypt' } };
        const apiCard = { id: 'A', name: 'Koofr API', protocol: 'koofr', host: 'app.koofr.net', port: 443, username: 'me@example.test',
            initialPath: '/', options: {}, aeroCryptOverlay: { enabled: true, kind: 'aerocrypt' } };
        const apiParams: ConnectionParams = { protocol: 'koofr', server: 'app.koofr.net', port: 443, username: 'me@example.test', password: '', options: {} };
        const davLive: ConnectionParams = { protocol: 'webdav', providerId: 'koofr', server: 'https://app.koofr.net/dav/Koofr', port: 443, username: 'me@example.test', password: '', options: {} };

        it('saves the account quota an API tab read on the WebDAV card it adopted, and the other way round', async () => {
            const overApi = await adopt([webdavCard], apiParams);
            expect(overApi.savedServerId).toBe('K');
            const api = await measure([webdavCard], connectedTab(overApi, '/photos', '/photos'), { usage: { used: 5, total: 100 } });
            expect(api.store.get('K')!.lastQuota).toMatchObject({ used: 5, total: 100, usedSource: 'api' });

            const overDav = await adopt([apiCard], davLive);
            expect(overDav.savedServerId).toBe('A');
            const dav = await measure([apiCard], connectedTab(overDav, '/photos', '/photos'), { usage: { used: 5, total: 100 } });
            expect(dav.store.get('A')!.lastQuota).toMatchObject({ used: 5, total: 100, usedSource: 'api' });

            // Another account of the same provider: not this card's quota.
            const stranger = await measure([webdavCard], connectedTab({ ...overApi, username: 'you@example.test' }, '/photos'), { usage: { used: 5, total: 100 } });
            expect(stranger.store.get('K')).toEqual(webdavCard);
        });

        it('adopts a crypt card of the other mode only, never one of the same mode the exact match refused', async () => {
            // The WebDAV card on its own port: a WebDAV connect to another port
            // of the same host, same user, is another destination, not a
            // sibling mode (review on #1712).
            const otherPort: ConnectionParams = { ...davLive, server: 'https://app.koofr.net:8443/dav/Koofr' };
            expect((await adopt([webdavCard], otherPort)).savedServerId).toBeUndefined();
            expect((await adopt([webdavCard], davLive)).savedServerId).toBe('K');
            // Positive control: the API mode adopts the WebDAV card (#385).
            expect((await adopt([webdavCard], apiParams)).savedServerId).toBe('K');
        });

        it("never saves a folder scan read over the API on the WebDAV card, its start folder or not", async () => {
            const overApi = await adopt([webdavCard], apiParams);
            for (const [opened, current] of [['/', '/'], ['/', '/photos'], ['/photos', '/photos']]) {
                const scan = await measure([webdavCard], connectedTab(overApi, opened, current), { manual: true });
                expect(scan.scanRequests).toHaveLength(1);
                expect(scan.store.get('K')).toEqual(webdavCard);
            }
        });
    });

    it('saves the MEGAcmd account quota from a tab standing in a subfolder', async () => {
        const mega = { id: 'M', name: 'Mega', protocol: 'mega', host: 'mega.nz', username: 'm@example.test', initialPath: '/', options: { mega_mode: 'megacmd' } };
        const params: ConnectionParams = { protocol: 'mega', server: 'mega.nz', port: 443, username: 'm@example.test', password: '', options: { mega_mode: 'megacmd' }, savedServerId: 'M' };
        const sub = await measure([mega], connectedTab(params, '/', '/sub/deep'), { manual: true, megacmd: [50, 1000] });
        expect(sub.invoke.mock.calls.map(([command]) => command)).toContain('mega_df_query');
        expect(sub.store.get('M')!.lastQuota).toMatchObject({ used: 50, total: 1000, usedSource: 'api' });
        // A tab with no id that finds M by its account, standing in a folder
        // that is not M's start: the account quota is still M's.
        const { savedServerId: _id, ...unboundParams } = params;
        const unbound = await measure([mega], { params: unboundParams, savedServerId: null, currentPath: '/sub/deep', capture: null }, { manual: true, megacmd: [50, 1000] });
        expect(unbound.invoke.mock.calls.map(([command]) => command)).toContain('mega_df_query');
        expect(unbound.store.get('M')!.lastQuota).toMatchObject({ used: 50, total: 1000, usedSource: 'api' });
        // Another account's tab carrying M's id: not saved.
        const other = await measure([mega], connectedTab({ ...params, username: 'n@example.test' }, '/', '/sub'), { manual: true, megacmd: [50, 1000] });
        expect(other.store.get('M')).toEqual(mega);
    });

    it('a profile without a start folder takes the folder its own connect landed in', async () => {
        const sftp = { id: 'S', name: 'Box', protocol: 'sftp', host: 'box.example.test', username: 'u', options: {} };
        const params: ConnectionParams = { protocol: 'sftp', server: 'box.example.test', port: 22, username: 'u', password: '', savedServerId: 'S' };
        // The connect was given no folder and landed in /home/u.
        const landed = (current: string): QuotaTab => ({ params, savedServerId: 'S', currentPath: current,
            capture: scanCaptureOf(params, '/', '/home/u') });
        const home = await measure([sftp], landed('/home/u'), { manual: true });
        expect(home.scanRequests).toEqual([{ path: '/home/u' }]);
        expect(home.store.get('S')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
        const deeper = await measure([sftp], landed('/home/u/src'), { manual: true });
        expect(deeper.scanRequests).toEqual([{ path: '/home/u/src' }]);
        expect(deeper.store.get('S')).toEqual(sftp);
        // A Quick Connect with no id to the same host as the same user
        // landed where a connect of the profile lands: its login folder is
        // the profile's start, and a subfolder is not.
        const { savedServerId: _sid, ...quickParams } = params;
        const quick = (current: string, openedBy: ConnectionParams = quickParams): QuotaTab => ({ params: quickParams, savedServerId: null,
            currentPath: current, capture: scanCaptureOf(openedBy, '/', '/home/u') });
        const quickHome = await measure([sftp], quick('/home/u'), { manual: true });
        expect(quickHome.scanRequests).toEqual([{ path: '/home/u' }]);
        expect(quickHome.store.get('S')!.lastQuota).toMatchObject({ used: 10, usedSource: 'scan' });
        expect((await measure([sftp], quick('/home/u/src'), { manual: true })).store.get('S')).toEqual(sftp);
        // A capture made on another endpoint is not this connection's.
        const elsewhere = await measure([sftp], quick('/home/u', { ...quickParams, server: 'other.example.test' }), { manual: true });
        expect(elsewhere.store.get('S')).toEqual(sftp);
        // A connect that opened a folder of its own recorded no login folder.
        const given = await measure([sftp], { params, savedServerId: 'S', currentPath: '/home/u',
            capture: scanCaptureOf(params, '/srv') }, { manual: true });
        expect(given.store.get('S')).toEqual(sftp);
    });
});

// Review on #1712 (R8 item 7): the debounced quota refresh after an upload
// closes over the render of the tab the upload ran on. Once the quota
// connection moved on (a switch, a connect, a reused live tab), the live
// backend is another tab's: the refresh is dropped before it reads anything.
describe('The quota refresh an upload schedules', () => {
    const aParams: ConnectionParams = { protocol: 'backblaze', server: 'api.backblazeb2.com', username: 'key-a', password: '', options: { bucket: 'bucket-a' }, savedServerId: 'A' };
    const bParams: ConnectionParams = { protocol: 'backblaze', server: 'api.backblazeb2.com', username: 'key-b', password: '', options: { bucket: 'bucket-b' }, savedServerId: 'B' };
    // A opted in to a first scan and has no figure yet: a 0/0 answer read as
    // A's would start one.
    const profileA = { id: 'A', name: 'A', protocol: 'backblaze', host: 'api.backblazeb2.com', username: 'key-a', options: { bucket: 'bucket-a', autoScanUsedOnConnect: true } };
    const profileB = { id: 'B', name: 'B', protocol: 'backblaze', host: 'api.backblazeb2.com', username: 'key-b', options: { bucket: 'bucket-b' } };
    afterEach(() => { vi.useRealTimers(); });

    /** App's real upload refresh in the render that shows tab A, on one
     *  backend: `answer` is what its usage call says (B's once B is live). */
    async function uploadRig(answer: { used: number; total: number } | Error) {
        vi.useFakeTimers();
        const store = new Map<string, Record<string, unknown>>([['A', structuredClone(profileA)], ['B', structuredClone(profileB)]]);
        const refs = { quotaVersionRef: { current: 3 }, quotaConnectionRef: { current: 7 }, scanInFlightRef: { current: false }, quotaRefreshTimer: { current: null } };
        const shown: unknown[] = [];
        const backend = { answer };
        const invoke = vi.fn(async (command: string) => {
            if (command === 'provider_storage_info') {
                if (backend.answer instanceof Error) throw backend.answer.message;
                return { ...backend.answer, free: 0 };
            }
            if (command === 'provider_bucket_encryption') return { state: 'unknown' };
            if (command === 'provider_scan_used') return { used: 10, file_count: 1, dir_count: 0, truncated: false, method: 'bfs' };
            return undefined;
        });
        const sessions = [
            { id: 'a', savedServerId: 'A', connectionParams: aParams, remotePath: '/', scanCapture: scanCaptureOf(aParams, '/') },
            { id: 'b', savedServerId: 'B', connectionParams: bParams, remotePath: '/', scanCapture: scanCaptureOf(bParams, '/') },
        ];
        const slice = await runAppSlice(
            appBetween('const isMegaCmdQuotaProfile = (', '\n};\n')
            + appBetween('  const persistBucketEncryptionToProfile = async (', '\n  };\n')
            + appBetween('  const persistQuotaToProfile = async (', '\n  };\n')
            + appBetween('  const resolveLiveProfile = (', '\n  };\n')
            + appBetween('  const fetchBucketEncryption = async (', '\n  };\n')
            + appBetween('  const fetchStorageQuota = async (', '\n  };\n')
            + appBetween('  const currentQuotaTab = (', '\n  };\n')
            + appBetween('  const scanUsedStorage = async (', '\n  };\n')
            + appBetween('  const dropQuotaRefresh = (', '\n  };\n')
            + appBetween('  const handleQuotaAfterTransfer = (', '\n  };\n'), {
                ...refs, usedScanStatus: null, invoke, sessions, activeSessionId: 'a', currentRemotePath: '/', liveConnectionParams: aParams,
                loadSavedServerProfiles: async () => [...store.values()].map(p => structuredClone(p)),
                mergeSavedServerProfile: async (id: string, update: (p: Record<string, unknown>) => Record<string, unknown>) => {
                    const current = store.get(id);
                    if (current) store.set(id, await update(current));
                    return [...store.values()];
                },
                setServersRefreshKey: vi.fn(), setUsedScanStatus: vi.fn(),
                setStorageQuota: (next: unknown) => {
                    shown.push(typeof next === 'function' ? (next as (prev: unknown) => unknown)(shown[shown.length - 1] ?? null) : next);
                },
                quotaTabOf, resolveQuotaOwner, quotaScanRoot, scanMeasuresProfileStart, profileOwnsConnection, profileHoldsAccount, profileMatchesConnection, usedScanRoot,
                effectiveManualCap, resolveEffectiveQuota, withQuotaAnswer, s3PresetReportsUsage: () => false, connectionSupportsStorageQuota: () => true,
                shouldPersistUsedScan: () => true, usedScanBoundKey: () => null, formatBytes: String,
                listen: async () => () => undefined, notify: { info: vi.fn(), success: vi.fn(), error: vi.fn() },
                activityLog: { log: vi.fn(() => 'scan-log'), updateEntry: vi.fn() }, t: (key: string) => key,
            }, '{ handleQuotaAfterTransfer, fetchStorageQuota, dropQuotaRefresh }') as {
                handleQuotaAfterTransfer: (info: { direction: string; bytes: number }) => void;
                fetchStorageQuota: (protocol: string, params: ConnectionParams, lifecycle: unknown) => Promise<void>;
                dropQuotaRefresh: () => void;
            };
        const settle = async () => { for (let i = 0; i < 10; i++) await vi.advanceTimersByTimeAsync(0); };
        const calls = (command: string) => invoke.mock.calls.filter(([name]) => name === command).length;
        return { slice, store, refs, shown, backend, invoke, settle, calls, tabB: quotaTabOf(sessions[1]) };
    }

    it.each([
        ['a distinguishable quota', { used: 777, total: 9999 }],
        ['0/0', { used: 0, total: 0 }],
    ] as const)("drops A's refresh once B is live and answers with %s", async (_label, answer) => {
        const rig = await uploadRig({ used: 5, total: 100 });
        rig.slice.handleQuotaAfterTransfer({ direction: 'upload', bytes: 10 });
        // B becomes live before the timer fires: a connect that reuses B's
        // live tab reads B's quota as a new quota connection.
        rig.backend.answer = answer;
        await rig.slice.fetchStorageQuota('backblaze', bParams, { newConnection: true, tab: rig.tabB });
        await rig.settle();
        const afterB = { usage: rig.calls('provider_storage_info'), encryption: rig.calls('provider_bucket_encryption'),
            shown: rig.shown.length, version: rig.refs.quotaVersionRef.current };
        expect(afterB.usage).toBe(1);
        await vi.advanceTimersByTimeAsync(1500);
        await rig.settle();
        // Nothing read, shown or counted for A, no scan on B's backend.
        expect(rig.calls('provider_storage_info')).toBe(afterB.usage);
        expect(rig.calls('provider_bucket_encryption')).toBe(afterB.encryption);
        expect(rig.calls('provider_scan_used')).toBe(0);
        expect(rig.shown).toHaveLength(afterB.shown);
        expect(rig.refs.quotaVersionRef.current).toBe(afterB.version);
        expect(rig.store.get('A')).toEqual(profileA);
        expect(rig.refs.quotaRefreshTimer.current).toBeNull();
    });

    it('refreshes A once, after the last of its uploads, while A stays live', async () => {
        const rig = await uploadRig({ used: 5, total: 100 });
        rig.slice.handleQuotaAfterTransfer({ direction: 'upload', bytes: 10 });
        await vi.advanceTimersByTimeAsync(1000);
        rig.slice.handleQuotaAfterTransfer({ direction: 'upload', bytes: 10 });
        await vi.advanceTimersByTimeAsync(1000);
        expect(rig.calls('provider_storage_info')).toBe(0);
        await vi.advanceTimersByTimeAsync(500);
        await rig.settle();
        expect(rig.calls('provider_storage_info')).toBe(1);
        expect(rig.calls('provider_bucket_encryption')).toBe(1);
        expect(rig.shown[rig.shown.length - 1]).toMatchObject({ used: 5, total: 100 });
        expect(rig.store.get('A')!.lastQuota).toMatchObject({ used: 5, total: 100, usedSource: 'api' });
        expect(rig.store.get('B')).toEqual(profileB);
    });

    // Review of the bundle (Bam, Q1): a server that reports no quota is
    // refused by the backend, and still shows what the profile knows.
    describe('on a WebDAV server that reports no quota', () => {
        const refused = new Error('Failed to get storage info: Operation not supported: storage_info');
        const cached = { used: 40, total: 0, usedSource: 'scan', fileCount: 3 };
        async function connect(options: Record<string, unknown>, extra: Record<string, unknown> = {}, answer = refused, live: Partial<ConnectionParams> = {}) {
            const params = { protocol: 'webdav', server: 'https://dav.example.test/', username: 'u', password: '', options, savedServerId: 'W', ...(extra.providerId ? { providerId: extra.providerId } : {}), ...live } as ConnectionParams;
            const profile = { id: 'W', name: 'W', protocol: 'webdav', host: 'https://dav.example.test/', username: 'u', options, ...extra };
            const rig = await uploadRig(answer);
            if (params.savedServerId) rig.store.set('W', structuredClone(profile));
            await rig.slice.fetchStorageQuota('webdav', params, { newConnection: true,
                tab: quotaTabOf({ id: 'w', savedServerId: params.savedServerId, connectionParams: params, remotePath: '/', scanCapture: scanCaptureOf(params, '/') } as Parameters<typeof quotaTabOf>[0]) });
            await rig.settle();
            return { first: rig.shown[0], last: rig.shown[rig.shown.length - 1], scans: rig.calls('provider_scan_used') };
        }

        it('shows the manual total', async () => {
            expect(await connect({ manualTotalBytes: 100 })).toMatchObject({ last: { used: 0, total: 100, free: 100 }, scans: 0 });
        });
        it('shows the cached scan, under the manual total when there is one', async () => {
            expect(await connect({}, { lastQuota: cached })).toMatchObject({ last: { used: 40, files: 3 }, scans: 0 });
            expect(await connect({ manualTotalBytes: 100 }, { lastQuota: cached })).toMatchObject({ last: { used: 40, total: 100, free: 60 } });
        });
        it('shows the manual total beside a saved figure of zero', async () => {
            const empty = { used: 0, total: 0, usedSource: 'scan', fileCount: 0 };
            expect(await connect({ manualTotalBytes: 100 }, { lastQuota: empty })).toMatchObject({ last: { used: 0, total: 100, free: 100 }, scans: 0 });
            // Before the scan the profile opted in to, when the zero is no scan.
            expect(await connect({ manualTotalBytes: 100, autoScanUsedOnConnect: true }, { lastQuota: { ...empty, usedSource: 'api' } }))
                .toMatchObject({ first: { used: 0, total: 100, free: 100 }, scans: 1 });
            // Without a cap there is still nothing to show.
            expect((await connect({}, { lastQuota: empty })).last).toBeNull();
        });
        it('starts the first scan the profile opted in to, once', async () => {
            expect((await connect({ autoScanUsedOnConnect: true })).scans).toBe(1);
            expect((await connect({ autoScanUsedOnConnect: true }, { lastQuota: cached })).scans).toBe(0);
        });
        it('does both for a connection that is not saved, from its own options', async () => {
            const unsaved = { savedServerId: undefined };
            expect(await connect({ manualTotalBytes: 100 }, {}, refused, unsaved)).toMatchObject({ last: { used: 0, total: 100, free: 100 }, scans: 0 });
            expect((await connect({ autoScanUsedOnConnect: true }, {}, refused, unsaved)).scans).toBe(1);
            // Without either, nothing is shown and nothing scanned; and a cap
            // is still ignored where the provider serves its own quota.
            expect(await connect({}, {}, refused, unsaved)).toMatchObject({ last: null, scans: 0 });
            expect((await connect({ manualTotalBytes: 100 }, { providerId: 'koofr' }, refused, unsaved)).last).toBeNull();
        });
        it('ignores a leftover manual total where the provider serves its own quota', async () => {
            expect((await connect({ manualTotalBytes: 100 }, { providerId: 'koofr' })).last).toBeNull();
        });
        it('shows what is known after any other failure, and starts no scan', async () => {
            const lost = new Error('Failed to get storage info: Connection failed: reset');
            const options = { manualTotalBytes: 100, autoScanUsedOnConnect: true };
            expect(await connect(options, { lastQuota: cached }, lost)).toMatchObject({ last: { used: 40, total: 100, free: 60 }, scans: 0 });
            expect(await connect(options, {}, lost)).toMatchObject({ last: { used: 0, total: 100, free: 100 }, scans: 0 });
            expect(await connect({}, {}, lost)).toMatchObject({ last: null, scans: 0 });
        });
    });

    it('is dropped by a switch, a park and a disconnect, which move the quota connection on', async () => {
        const rig = await uploadRig({ used: 5, total: 100 });
        rig.slice.handleQuotaAfterTransfer({ direction: 'upload', bytes: 10 });
        rig.slice.dropQuotaRefresh();
        expect(rig.refs.quotaRefreshTimer.current).toBeNull();
        await vi.advanceTimersByTimeAsync(1500);
        await rig.settle();
        expect(rig.invoke).not.toHaveBeenCalled();
        // Each place that moves the counter on, but a connect's own quota
        // read, drops the pending refresh right there.
        const moves = APP.split('quotaConnectionRef.current++').slice(1).map(rest => rest.slice(0, 120));
        expect(moves).toHaveLength(4);
        expect(moves.filter(rest => /^;[^\n]*\n\s*dropQuotaRefresh\(\);/.test(rest))).toHaveLength(3);
        for (const owner of ['  const switchSession = async (', '  const parkActiveSession = ', '  const disconnectFromFtp = async (']) {
            const start = APP.indexOf(owner);
            expect(start, owner).toBeGreaterThan(-1);
            const body = APP.slice(start, APP.indexOf('quotaConnectionRef.current++', start) + 200);
            expect(body, owner).toMatch(/quotaConnectionRef\.current\+\+;[^\n]*\n\s*dropQuotaRefresh\(\);/);
        }
    });
});

describe('Reviewed ownership of a connect', () => {
    /** App's backend accounting on fresh refs. */
    async function accountingOn(refs: Record<string, unknown>) {
        return runAppSlice(
            appBetween('  const backendMark = (): BackendMark => ({', '\n  const remoteConnectPhaseVersionRef = useRef(0);'),
            { ...refs, useRef: (current: unknown) => ({ current }) },
            '{ confirmBackendConnection, replacingBackend, backendMark }',
        );
    }
    const freshRefs = () => ({
        backendTeardownsRef: { current: 0 }, backendUncertainRef: { current: false },
        backendConfirmationsRef: { current: 0 }, backendReplacementSeqRef: { current: 0 },
        remoteConnectPhaseVersionRef: { current: 0 },
    });

    it("keeps the backend uncertain when B confirms before A's branch-switch connect returns", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        // A's connect replaces the backend; B starts, connects and confirms
        // its tab before A's connect returns.
        const runConnect = vi.fn(async () => {
            const endA = accounting.replacingBackend();
            refs.remoteConnectPhaseVersionRef.current += 1;
            accounting.confirmBackendConnection();
            endA();
        });
        const source = APP.slice(APP.indexOf('  const switchGitHubBranch ='), APP.indexOf('  const requestGitHubBatchCommitMessage'));
        const switchGitHubBranch = await runAppSlice(`const __switch = ${source.replace(/^\s*const switchGitHubBranch =\s*/, '').replace(/;\s*$/, '')};`, {
            ...refs, ...accounting, runConnect, useCallback: (fn: unknown) => fn,
            normalizeProviderConnectionParams: () => ({}), liveConnectionParams: {}, activeSessionId: null, currentRemotePath: '/',
            buildProviderParams: async () => ({ effectiveParams: {}, providerParams: {} }),
            invoke: vi.fn(async (command: string) => command === 'provider_list_files' ? { files: [], current_path: '/' } : undefined),
            withRemoteListSpinner: (fn: () => unknown) => fn(), t: (key: string) => key, notify: { success: vi.fn(), error: vi.fn() },
            isConnectCancelledError: () => false, isListingCancelled: () => false,
        }, '__switch');
        await switchGitHubBranch('other');
        expect(runConnect).toHaveBeenCalledOnce();
        expect(refs.backendUncertainRef.current).toBe(true);
    });

    /** A backend as the Rust side keeps it: one provider slot and one legacy
     *  FTP session, each with the generation its connect and disconnect move,
     *  and a disconnect that ends only the generation it names. `hold` keeps
     *  a disconnect (or A's host-key check) waiting until the test releases it. */
    function fakeBackend(hold: string[]) {
        const backend = { provider: 'old' as string | null, providerGeneration: 1, ftp: 'old' as string | null, ftpGeneration: 1 };
        const gates: Record<string, { reached: Promise<void>; release: () => void }> = {};
        const gate = (name: string) => {
            if (!hold.includes(name)) return async () => undefined;
            let reach!: () => void;
            let release!: () => void;
            const reached = new Promise<void>(resolve => { reach = resolve; });
            const released = new Promise<void>(resolve => { release = resolve; });
            gates[name] = { reached, release };
            return async () => { reach(); await released; };
        };
        const providerTeardown = gate('provider_disconnect');
        const ftpTeardown = gate('disconnect_ftp');
        const hostKey = gate('hostKey');
        const owns = (expected: number | undefined, live: number) => expected === undefined || expected === live;
        const invoke = vi.fn(async (command: string, args?: { expectedGeneration?: number }) => {
            if (command === 'provider_connection_generation') return backend.providerGeneration;
            if (command === 'ftp_connection_generation') return backend.ftpGeneration;
            if (command === 'provider_disconnect') {
                await providerTeardown();
                if (owns(args?.expectedGeneration, backend.providerGeneration)) { backend.provider = null; backend.providerGeneration += 1; }
            }
            if (command === 'disconnect_ftp') {
                await ftpTeardown();
                if (owns(args?.expectedGeneration, backend.ftpGeneration)) { backend.ftp = null; backend.ftpGeneration += 1; }
            }
            return undefined;
        });
        return { backend, gates, invoke, hostKey };
    }

    /** B's connect for real on that backend: its click opens a newer phase,
     *  it replaces the backend (provider or FTP, moving that generation),
     *  selects its own tab and confirms it, as App records a connect. */
    function connectB(
        refs: ReturnType<typeof freshRefs>,
        accounting: { replacingBackend: () => () => void; confirmBackendConnection: () => void },
        fake: ReturnType<typeof fakeBackend>,
        ui: { activeSessionId: string | null },
        kind: 'provider' | 'ftp',
    ) {
        refs.remoteConnectPhaseVersionRef.current += 1;
        const endB = accounting.replacingBackend();
        if (kind === 'provider') { fake.backend.provider = 'B'; fake.backend.providerGeneration += 1; }
        else { fake.backend.ftp = 'B'; fake.backend.ftpGeneration += 1; }
        endB();
        ui.activeSessionId = 'B-tab';
        accounting.confirmBackendConnection();
    }

    /** App's AeroCloud connect for A, opened at phase 0, with the click's own
     *  phase check, on the fake backend. */
    async function aeroCloudRace(isProvider: boolean, hold: string[]) {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const fake = fakeBackend(hold);
        const runConnect = vi.fn(async () => { accounting.replacingBackend()(); });
        // App's own phase owner (the click's phase and connection counter) and
        // its AeroCloud connect.
        const source = 'const phaseVersion = 0;\nlet previousSessionEnded = false;\n'
            + appBetween('    const connectionAtEntry = quotaConnectionRef.current;', '&& connectionAtEntry === quotaConnectionRef.current;\n')
            + appBetween('const connectToCloudServer = async', '\n      };\n');
        const connect = await runAppSlice(source, {
            ...refs, ...accounting, runConnect, invoke: fake.invoke, isProvider, protocol: isProvider ? 'sftp' : 'ftp',
            quotaConnectionRef: { current: 0 },
            AEROCLOUD_OPEN_SUPERSEDED: 'AEROCLOUD_OPEN_SUPERSEDED', CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED',
            cloudServer: { id: 'cloud', providerId: null, host: 'nas.example.test', port: 22, username: 'u', options: {} },
            cloudServerString: 'ftp.example.test:21', cloudConfig: { remote_folder: '/sync' }, cloudPassword: 'p', cloudFilenApiKey: null, cloudPasswordStaysInRust: false,
            resolveProfileS3Location: () => ({ endpoint: null, signingRegion: undefined }), scpFallbackConnectParam: () => ({}),
            loadedCertificateCheck: () => true, loadedOption: () => undefined, loadedOptionOn: () => false,
            isSshProtocol: (protocol: string) => protocol === 'sftp', acceptCleartextSignIn: async (params: unknown) => params, checkSftpHostKey: async () => { await fake.hostKey(); return true; },
        }, 'connectToCloudServer');
        const ui = { activeSessionId: 'old-tab' as string | null };
        return { refs, fake, runConnect, connect, ui, connectB: (kind: 'provider' | 'ftp') => connectB(refs, accounting, fake, ui, kind) };
    }

    it("leaves B installed when B's connect phase begins while A waits inside provider_connect", async () => {
        // App's own connect wrappers, from the live-token refs to runConnect.
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        // A backend with one slot that honours cancel_connection: a connect
        // cancelled while it waited is refused at its install.
        const backend = { slot: 'old' as string, cancelled: new Set<string>() };
        let releaseA!: () => void;
        let reachA!: () => void;
        const aReached = new Promise<void>(resolve => { reachA = resolve; });
        const aReleased = new Promise<void>(resolve => { releaseA = resolve; });
        const invoke = vi.fn(async (command: string, args: { token?: string; params?: { server: string; connectToken: string } }) => {
            if (command === 'cancel_connection') { backend.cancelled.add(args.token!); return undefined; }
            if (command === 'provider_connect') {
                const { server, connectToken } = args.params!;
                if (server === 'A') { reachA(); await aReleased; }
                if (backend.cancelled.has(connectToken)) throw 'CONNECT_CANCELLED';
                backend.slot = server;
                return undefined;
            }
            return undefined;
        });
        const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect, supersedeOlderConnects }');
        // A's connect, begun in phase 0, waits inside provider_connect.
        const a = wrappers.runConnect('provider_connect', { server: 'A' });
        await aReached;
        // B's connect phase begins (as every phase start does) and B connects.
        const bPhase = ++refs.remoteConnectPhaseVersionRef.current;
        wrappers.supersedeOlderConnects(bPhase);
        await wrappers.runConnect('provider_connect', { server: 'B' });
        expect(backend.slot).toBe('B');
        releaseA();
        // A was cancelled, so the backend refused its install: B stays.
        await expect(a).rejects.toThrow('CONNECT_CANCELLED');
        expect(backend.slot).toBe('B');
        expect(invoke).toHaveBeenCalledWith('cancel_connection', { token: 'token-1' });
        // Superseded is not a user cancel: no cancel toast.
        expect(notify.info).not.toHaveBeenCalled();
    });

    it("sends B's connect only after A's cancel reached the backend, when the cancel is slow", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        // One slot; a connect whose token was cancelled before its install is
        // refused there. A's cancel is held, as a slow IPC would.
        const backend = { slot: 'old' as string, cancelled: new Set<string>() };
        const order: string[] = [];
        let releaseA!: () => void;
        let reachA!: () => void;
        const aReached = new Promise<void>(resolve => { reachA = resolve; });
        const aReleased = new Promise<void>(resolve => { releaseA = resolve; });
        let deliverCancel!: () => void;
        const cancelHeld = new Promise<void>(resolve => { deliverCancel = resolve; });
        const invoke = vi.fn(async (command: string, args: { token?: string; params?: { server: string; connectToken: string } }) => {
            if (command === 'cancel_connection') {
                await cancelHeld;
                backend.cancelled.add(args.token!);
                order.push(`cancel ${args.token}`);
                return undefined;
            }
            if (command === 'provider_connect') {
                const { server, connectToken } = args.params!;
                order.push(`connect ${server}`);
                if (server === 'A') { reachA(); await aReleased; }
                if (backend.cancelled.has(connectToken)) throw 'CONNECT_CANCELLED';
                backend.slot = server;
                return undefined;
            }
            return undefined;
        });
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify: { info: vi.fn(), error: vi.fn(), success: vi.fn() }, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect, supersedeOlderConnects }');
        vi.useRealTimers();
        const a = wrappers.runConnect('provider_connect', { server: 'A' }).then(() => 'connected', (error: unknown) => String(error));
        await aReached;
        // B's phase begins: A's cancel is sent but not yet delivered.
        wrappers.supersedeOlderConnects(++refs.remoteConnectPhaseVersionRef.current);
        const b = wrappers.runConnect('provider_connect', { server: 'B' });
        await new Promise(resolve => setTimeout(resolve, 20));
        expect(order).toEqual(['connect A']);
        // The cancel is delivered: only now is B's connect sent.
        deliverCancel();
        await b;
        expect(order).toEqual(['connect A', 'cancel token-1', 'connect B']);
        expect(backend.slot).toBe('B');
        // A comes back late: cancelled in the backend, its install is refused.
        releaseA();
        expect(await a).toContain('CONNECT_CANCELLED');
        expect(backend.slot).toBe('B');
    });

    it("fails B closed, without sending it, when A's cancel fails twice", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        // One slot. Every cancel delivery fails, so A is never cancelled in
        // the backend and still installs when it comes back.
        const backend = { slot: 'old' as string, cancelled: new Set<string>() };
        const order: string[] = [];
        let releaseA!: () => void;
        let reachA!: () => void;
        const aReached = new Promise<void>(resolve => { reachA = resolve; });
        const aReleased = new Promise<void>(resolve => { releaseA = resolve; });
        const invoke = vi.fn(async (command: string, args: { token?: string; params?: { server: string; connectToken: string } }) => {
            if (command === 'cancel_connection') {
                order.push(`cancel ${args.token} failed`);
                throw new Error('IPC unavailable');
            }
            if (command === 'provider_connect') {
                const { server, connectToken } = args.params!;
                order.push(`connect ${server}`);
                if (server === 'A') { reachA(); await aReleased; }
                if (backend.cancelled.has(connectToken)) throw 'CONNECT_CANCELLED';
                backend.slot = server;
                return undefined;
            }
            return undefined;
        });
        const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect, supersedeOlderConnects }');
        const a = wrappers.runConnect('provider_connect', { server: 'A' }).then(() => 'connected', (error: unknown) => String(error));
        await aReached;
        // B's phase begins: both deliveries of A's cancel fail.
        wrappers.supersedeOlderConnects(++refs.remoteConnectPhaseVersionRef.current);
        const b = wrappers.runConnect('provider_connect', { server: 'B' });
        // B fails, as a failure (not a cancel), and is never sent: A may
        // still install, and would replace it.
        await expect(b).rejects.toThrow('toast.connectEarlierNotStopped');
        await expect(b).rejects.toSatisfy(isConnectEarlierNotStoppedError);
        expect(order).toEqual(['connect A', 'cancel token-1 failed', 'cancel token-1 failed']);
        expect(notify.info).not.toHaveBeenCalled();
        // B replaced nothing: the backend's tab is still the one it was.
        expect(refs.backendReplacementSeqRef.current).toBe(0);
        // A, never cancelled in the backend, installs when it comes back.
        releaseA();
        await a;
        expect(backend.slot).toBe('A');
        // A has ended: nothing can install over a connect sent now.
        await wrappers.runConnect('provider_connect', { server: 'C' });
        expect(backend.slot).toBe('C');
        expect(order.slice(3)).toEqual(['connect C']);
    });

    it("ends A superseded when A installed before its cancel and answers after B's phase began", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        // One slot. A installs at once, then its answer is held (the install
        // beat the cancel, so the backend has nothing left to refuse).
        const backend = { slot: 'old' as string, cancelled: new Set<string>() };
        let releaseA!: () => void;
        let reachA!: () => void;
        const aInstalled = new Promise<void>(resolve => { reachA = resolve; });
        const aReleased = new Promise<void>(resolve => { releaseA = resolve; });
        const invoke = vi.fn(async (command: string, args: { token?: string; params?: { server: string; connectToken: string } }) => {
            if (command === 'cancel_connection') { backend.cancelled.add(args.token!); return undefined; }
            if (command === 'provider_connect') {
                const { server, connectToken } = args.params!;
                if (backend.cancelled.has(connectToken)) throw 'CONNECT_CANCELLED';
                backend.slot = server;
                if (server === 'A') { reachA(); await aReleased; }
                return { server };
            }
            return undefined;
        });
        const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect, supersedeOlderConnects }');
        const a = wrappers.runConnect('provider_connect', { server: 'A' }).then((value: unknown) => value, (error: unknown) => String(error));
        await aInstalled;
        // B's phase begins and B connects over A's slot.
        wrappers.supersedeOlderConnects(++refs.remoteConnectPhaseVersionRef.current);
        await expect(wrappers.runConnect('provider_connect', { server: 'B' })).resolves.toEqual({ server: 'B' });
        expect(backend.slot).toBe('B');
        // A's answer comes back late: B's phase owns the workspace, so A ends
        // as a cancel (not applied), without the cancel toast.
        releaseA();
        expect(await a).toContain('CONNECT_CANCELLED');
        expect(notify.info).not.toHaveBeenCalled();
        expect(backend.slot).toBe('B');
    });

    it("does not send a connect whose phase a newer one overtook before it was sent", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const invoke = vi.fn(async () => undefined);
        const notify = { info: vi.fn(), error: vi.fn(), success: vi.fn() };
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect, supersedeOlderConnects }');
        // A's phase (0) began, then B's phase began during A's preflight.
        wrappers.supersedeOlderConnects(++refs.remoteConnectPhaseVersionRef.current);
        const receipt: { phase?: number; mark?: unknown } = { phase: 0 };
        await expect(wrappers.runConnect('provider_connect', { server: 'A' }, undefined, receipt)).rejects.toThrow('CONNECT_CANCELLED');
        // A was never sent and replaced nothing; not a user cancel: no toast.
        expect(invoke).not.toHaveBeenCalledWith('provider_connect', expect.anything());
        expect(refs.backendReplacementSeqRef.current).toBe(0);
        expect(notify.info).not.toHaveBeenCalled();
        // A connect of the current phase is sent.
        await wrappers.runConnect('provider_connect', { server: 'B' }, undefined, { phase: 1 });
        expect(invoke).toHaveBeenCalledWith('provider_connect', expect.anything());
    });

    it.each([
        ['refused by the backend', 'refused'],
        ['never sent', 'unsent'],
        ['installed', 'installs'],
    ] as const)("ends a device open %s with the replacement it really made, B confirming meanwhile", async (_label, fate) => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const backend = { slot: 'old' as string, cancelled: new Set<string>() };
        let releaseA!: () => void;
        let reachA!: () => void;
        const aReached = new Promise<void>(resolve => { reachA = resolve; });
        const aReleased = new Promise<void>(resolve => { releaseA = resolve; });
        const invoke = vi.fn(async (command: string, args: { token?: string; connectToken?: string; params?: { server: string; connectToken: string } }) => {
            if (command === 'cancel_connection') { if (fate === 'refused') backend.cancelled.add(args.token!); return undefined; }
            if (command === 'mtp_open_device') {
                reachA(); await aReleased;
                if (backend.cancelled.has(args.connectToken!)) throw 'CONNECT_CANCELLED';
                backend.slot = 'device';
                return { deviceId: 'd' };
            }
            if (command === 'provider_connect') { backend.slot = args.params!.server; return undefined; }
            return undefined;
        });
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify: { info: vi.fn(), error: vi.fn(), success: vi.fn() }, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect, supersedeOlderConnects, phaseCancellable }');
        // A device open as App runs it: its replacement ends with what the
        // open really did (`phaseCancellable`'s outcome).
        const endDeviceReplacement = accounting.replacingBackend();
        const deviceOpen = { replaced: false };
        if (fate === 'unsent') {
            // An older connect X whose cancel never reaches the backend still
            // runs, so A's open is not sent (`trackedConnect`); a connect
            // confirms a tab meanwhile.
            invoke.mockImplementation((async (command: string, args: { params?: { server: string } }) => {
                if (command === 'cancel_connection') throw new Error('IPC unavailable');
                if (command === 'provider_connect' && args.params!.server === 'X') { reachA(); await aReleased; }
                if (command === 'mtp_open_device') backend.slot = 'device';
                return undefined;
            }) as typeof invoke);
            const x = wrappers.runConnect('provider_connect', { server: 'X' }).catch(() => undefined);
            await aReached;
            wrappers.supersedeOlderConnects(++refs.remoteConnectPhaseVersionRef.current);
            accounting.confirmBackendConnection();
            await expect(wrappers.phaseCancellable((connectToken: string) => invoke('mtp_open_device', { connectToken }), deviceOpen)).rejects.toThrow('toast.connectEarlierNotStopped');
            expect(backend.slot).toBe('old');
            // X ends after A's replacement has (`void`: its own end is X's).
            void x;
        } else {
            const a = wrappers.phaseCancellable((connectToken: string) => invoke('mtp_open_device', { connectToken }), deviceOpen).then(() => 'opened', (error: unknown) => String(error));
            await aReached;
            if (fate === 'installs') releaseA();
            wrappers.supersedeOlderConnects(++refs.remoteConnectPhaseVersionRef.current);
            await wrappers.runConnect('provider_connect', { server: 'B' });
            accounting.confirmBackendConnection();
            const seqAfterB = refs.backendReplacementSeqRef.current;
            expect(seqAfterB).toBe(1);
            releaseA();
            await a;
        }
        const seqBeforeAEnd = refs.backendReplacementSeqRef.current;
        endDeviceReplacement(deviceOpen.replaced);
        if (fate === 'installs') {
            // A did replace the backend after B confirmed: uncertain.
            expect(refs.backendReplacementSeqRef.current).toBe(seqBeforeAEnd + 1);
            expect(refs.backendUncertainRef.current).toBe(true);
        } else {
            // A replaced nothing: B's confirmed backend stays certain.
            expect(refs.backendReplacementSeqRef.current).toBe(seqBeforeAEnd);
            expect(refs.backendUncertainRef.current).toBe(false);
        }
        releaseA();
    });

    it('ends every device, OAuth and 4shared replacement with what its connects did', () => {
        expect(APP).toContain('endDeviceReplacement(deviceOpen.replaced);');
        expect(APP).toContain('endOAuthReplacement(oauthConnects.replaced);');
        expect(APP).toContain('endFourSharedReplacement(fourSharedConnects.replaced);');
        expect(APP.match(/phaseCancellable\(/g)?.length).toBe(6);
        expect(APP.match(/\), (?:deviceOpen|oauthConnects|fourSharedConnects)\)\)?;?/g)?.length).toBe(6);
    });

    it("keeps B's backend certain when B confirms while a cancelled A is still cleaning up", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const backend = { slot: 'old' as string, cancelled: new Set<string>() };
        let releaseA!: () => void;
        let reachA!: () => void;
        const aReached = new Promise<void>(resolve => { reachA = resolve; });
        const aReleased = new Promise<void>(resolve => { releaseA = resolve; });
        const invoke = vi.fn(async (command: string, args: { token?: string; params?: { server: string; connectToken: string } }) => {
            if (command === 'cancel_connection') { backend.cancelled.add(args.token!); return undefined; }
            if (command === 'provider_connect') {
                const { server, connectToken } = args.params!;
                // A is in its cleanup: refused before its install, it still
                // disconnects its own provider before it answers.
                if (server === 'A') { reachA(); await aReleased; }
                if (backend.cancelled.has(connectToken)) throw 'CONNECT_CANCELLED';
                backend.slot = server;
                return undefined;
            }
            return undefined;
        });
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify: { info: vi.fn(), error: vi.fn(), success: vi.fn() }, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 120000,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect, supersedeOlderConnects }');
        vi.useRealTimers();
        const a = wrappers.runConnect('provider_connect', { server: 'A' }).then(() => 'connected', (error: unknown) => String(error));
        await aReached;
        await wrappers.supersedeOlderConnects(++refs.remoteConnectPhaseVersionRef.current);
        await wrappers.runConnect('provider_connect', { server: 'B' });
        accounting.confirmBackendConnection();
        expect(refs.backendUncertainRef.current).toBe(false);
        const replacementsWithB = refs.backendReplacementSeqRef.current;
        // A answers only now, refused before its install.
        releaseA();
        expect(await a).toContain('CONNECT_CANCELLED');
        expect(backend.slot).toBe('B');
        // A replaced nothing: B's tab keeps its backend.
        expect(refs.backendUncertainRef.current).toBe(false);
        expect(refs.backendReplacementSeqRef.current).toBe(replacementsWithB);
        expect(refs.backendTeardownsRef.current).toBe(0);
    });

    it("keeps B in the slot when A times out, B connects and is confirmed, then A's connect returns", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        // A backend with one slot that honours cancel_connection: a connect
        // cancelled while it waited is refused at its install.
        const backend = { slot: 'old' as string, cancelled: new Set<string>() };
        let releaseA!: () => void;
        let reachA!: () => void;
        const aReached = new Promise<void>(resolve => { reachA = resolve; });
        const aReleased = new Promise<void>(resolve => { releaseA = resolve; });
        let aReturned!: () => void;
        const aDone = new Promise<void>(resolve => { aReturned = resolve; });
        const invoke = vi.fn(async (command: string, args: { token?: string; params?: { server: string; connectToken: string } }) => {
            if (command === 'cancel_connection') { backend.cancelled.add(args.token!); return undefined; }
            if (command === 'provider_connect') {
                const { server, connectToken } = args.params!;
                if (server === 'A') {
                    reachA();
                    await aReleased;
                    try {
                        if (backend.cancelled.has(connectToken)) throw 'CONNECT_CANCELLED';
                        backend.slot = server;
                    } finally { aReturned(); }
                    return undefined;
                }
                if (backend.cancelled.has(connectToken)) throw 'CONNECT_CANCELLED';
                backend.slot = server;
                return undefined;
            }
            return undefined;
        });
        let tokens = 0;
        const wrappers = await runAppSlice(appBetween('  const activeConnectTokenRef = useRef', '  }), [cancellableConnect, showConnectWarnings]);'), {
            ...refs, ...accounting, invoke, notify: { info: vi.fn(), error: vi.fn(), success: vi.fn() }, t: (key: string) => key,
            useRef: (current: unknown) => ({ current }), useCallback: (fn: unknown) => fn, useState: (v: unknown) => [v, () => undefined],
            makeConnectToken: () => `token-${++tokens}`,
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() },
            // A short hard timeout, so the test times A out for real.
            STILL_CONNECTING_DELAY_MS: 8000, CONNECT_HARD_TIMEOUT_MS: 20,
            CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED', CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_HARD_TIMEOUT_MARKER: 'CONNECT_HARD_TIMEOUT',
            isConnectCancelledError: (error: unknown) => String(error).includes('CONNECT_CANCELLED'),
            isConnectSupersededError: (error: unknown) => String(error).includes('CONNECT_SUPERSEDED'),
            isConnectHardTimeoutError: (error: unknown) => String(error).includes('CONNECT_HARD_TIMEOUT'),
        }, '{ runConnect }');
        vi.useRealTimers();
        // A waits inside provider_connect until its hard timeout gives it up.
        const a = wrappers.runConnect('provider_connect', { server: 'A' }).then(() => 'connected', (error: unknown) => String(error));
        await aReached;
        expect(await a).toContain('toast.connectTimedOut');
        expect(invoke).toHaveBeenCalledWith('cancel_connection', { token: 'token-1' });
        // B connects and its tab is confirmed.
        await wrappers.runConnect('provider_connect', { server: 'B' });
        accounting.confirmBackendConnection();
        expect(backend.slot).toBe('B');
        // A's connect returns late: its install is refused, B stays.
        releaseA();
        await aDone;
        expect(backend.slot).toBe('B');
    });

    it("stops A's AeroCloud open before its teardown when B connects during an earlier await", async () => {
        const race = await aeroCloudRace(true, ['hostKey']);
        const a = race.connect();
        await race.fake.gates.hostKey.reached;
        race.connectB('provider');
        race.fake.gates.hostKey.release();
        await expect(a).rejects.toThrow('AEROCLOUD_OPEN_SUPERSEDED');
        expect(race.fake.invoke).not.toHaveBeenCalledWith('provider_disconnect', expect.anything());
        expect(race.runConnect).not.toHaveBeenCalled();
        // B's backend and tab are B's; B's confirmed tab keeps the backend.
        expect(race.fake.backend.provider).toBe('B');
        expect(race.ui.activeSessionId).toBe('B-tab');
        expect(race.refs.backendConfirmationsRef.current).toBe(1);
        expect(race.refs.backendUncertainRef.current).toBe(false);
    });

    it.each([
        ['a provider', true, 'provider_disconnect', 'provider'],
        ['an FTP server', false, 'disconnect_ftp', 'ftp'],
    ] as const)("leaves B's backend connected when B connects while A's teardown of %s is in flight", async (_label, isProvider, teardown, kind) => {
        const race = await aeroCloudRace(isProvider, [teardown]);
        const a = race.connect();
        await race.fake.gates[teardown].reached;
        // A's disconnect is already dispatched, naming the session A saw.
        expect(race.fake.invoke).toHaveBeenCalledWith(teardown, { expectedGeneration: 1 });
        race.connectB(kind);
        race.fake.gates[teardown].release();
        await expect(a).rejects.toThrow('AEROCLOUD_OPEN_SUPERSEDED');
        expect(race.runConnect).not.toHaveBeenCalled();
        // The late disconnect named an older session: B's is still there.
        expect(kind === 'provider' ? race.fake.backend.provider : race.fake.backend.ftp).toBe('B');
        expect(race.ui.activeSessionId).toBe('B-tab');
        expect(race.refs.backendConfirmationsRef.current).toBe(1);
        expect(race.refs.backendUncertainRef.current).toBe(false);
    });

    it("leaves B's tab and backend alone when B connects while A's same-server open waits for its credentials", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const fake = fakeBackend([]);
        const ui = { activeSessionId: 'old-tab' as string | null };
        let releaseCredential!: () => void;
        let reachCredential!: () => void;
        const credentialReached = new Promise<void>(resolve => { reachCredential = resolve; });
        const credentialReleased = new Promise<void>(resolve => { releaseCredential = resolve; });
        const invoke = vi.fn(async (command: string, args?: { expectedGeneration?: number }) => {
            if (command === 'get_cloud_config') return { enabled: true, local_folder: '/home/me/sync', remote_folder: '/sync', server_profile: 'nas' };
            if (command === 'get_credential') { reachCredential(); await credentialReleased; return 'p'; }
            if (command === 'provider_list_files') return { files: [], current_path: '/sync' };
            if (command === 'get_local_files') return [];
            return fake.invoke(command, args);
        });
        const setSessions = vi.fn();
        const setConnectionParams = vi.fn();
        const handleCloudTabClick = await runAppSlice(appBetween('  const handleCloudTabClick = async () => {', '\n  };\n'), {
            ...refs, ...accounting, invoke, remoteConnectPhaseRef: { current: false }, uncancelledOlderConnectRuns: () => false,
            CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED',
            isConnectSupersededError: (error: unknown) => error instanceof Error && error.message === 'CONNECT_SUPERSEDED',
            isConnectCancelledError: () => false, isListingCancelled: () => false,
            loadSavedServerProfiles: async () => [{ id: 'cloud', name: 'nas', protocol: 'sftp', providerId: null, host: 'dav.example.test', port: 443, username: 'u', options: {} }],
            selectAeroCloudProfile: (servers: { id: string }[]) => servers[0],
            acceptCleartextSignIn: async (params: unknown) => params, usesProviderApi: () => true, connectionViaLabel: () => 'WebDAV', isSshProtocol: () => false, savedPasswordStaysInRust,
            // The tab live at A's click is the cloud's own server: the same-server branch.
            isConnected: true, liveConnectionParams: {}, isSameConnection: () => true, normalizeProviderConnectionParams: (params: unknown) => params,
            activeSessionId: 'old-tab', setActiveSessionId: (id: string | null) => { ui.activeSessionId = id; },
            setSessions, setConnectionParams, remoteFiles: [], localFiles: [], currentRemotePath: '/', currentLocalPath: '/',
            isSyncNavigation: false, syncBasePaths: null, showHiddenFiles: false, showToastNotifications: false,
            withRemoteListSpinner: (fn: () => unknown) => fn(), listingReason: () => '',
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() }, notify: { error: vi.fn(), success: vi.fn() },
            toast: { info: vi.fn() }, t: (key: string) => key,
            humanLog: { logRaw: vi.fn(), logStart: () => 'log', logSuccess: vi.fn(), updateEntry: vi.fn() },
        }, 'handleCloudTabClick');
        const a = handleCloudTabClick();
        await credentialReached;
        connectB(refs, accounting, fake, ui, 'provider');
        releaseCredential();
        await a;
        // A's view of the connection is from before B: it changes nothing of B's.
        expect(ui.activeSessionId).toBe('B-tab');
        expect(setSessions).not.toHaveBeenCalled();
        expect(setConnectionParams).not.toHaveBeenCalled();
        expect(invoke).not.toHaveBeenCalledWith('provider_list_files', expect.anything());
        expect(invoke).not.toHaveBeenCalledWith('trigger_cloud_sync');
        expect(fake.backend.provider).toBe('B');
        expect(refs.backendConfirmationsRef.current).toBe(1);
        expect(refs.backendUncertainRef.current).toBe(false);
    });

    it.each([
        ['AeroCloud is off', { enabled: false }, [], false, []],
        ['no profile is saved', {}, [], false, []],
        ['the live server is the cloud\'s', {}, ['cloud'], true, ['provider_connection_generation', 'supersede 1', 'provider_connection_generation']],
        ['the open ends another server to connect its own', {}, ['cloud'], false, ['supersede 1', 'provider_connection_generation']],
    ] as const)('cancels a connect in flight only where the AeroCloud open takes the backend (%s)', async (_label, config, profiles, sameServer, expected) => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const fake = fakeBackend([]);
        const events: string[] = [];
        const invoke = vi.fn(async (command: string, args?: { expectedGeneration?: number }) => {
            events.push(command);
            if (command === 'get_cloud_config') return { enabled: true, local_folder: '/home/me/sync', remote_folder: '/sync', server_profile: 'nas', server_profile_id: 'cloud', ...config };
            if (command === 'get_credential') return 'p';
            if (command === 'provider_list_files') return { files: [], current_path: '/sync' };
            if (command === 'get_local_files') return [];
            return fake.invoke(command, args);
        });
        const supersedeOlderConnects = vi.fn((phase: number) => { events.push(`supersede ${phase}`); });
        const handleCloudTabClick = await runAppSlice(appBetween('  const handleCloudTabClick = async () => {', '\n  };\n'), {
            ...refs, ...accounting, invoke, supersedeOlderConnects, remoteConnectPhaseRef: { current: false }, uncancelledOlderConnectRuns: () => false,
            CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED',
            isConnectSupersededError: (error: unknown) => error instanceof Error && error.message === 'CONNECT_SUPERSEDED',
            isConnectCancelledError: () => false, isListingCancelled: () => false,
            loadSavedServerProfiles: async () => profiles.map(id => ({ id, name: 'nas', protocol: 'webdav', providerId: null, host: 'dav.example.test', port: 443, username: 'u', options: {} })),
            selectAeroCloudProfile: (servers: { id: string }[]) => servers[0],
            acceptCleartextSignIn: async (params: unknown) => params, usesProviderApi: () => true, connectionViaLabel: () => 'WebDAV', isSshProtocol: () => false,
            isConnected: true, liveConnectionParams: {}, isSameConnection: () => sameServer, mayReuseForAeroCloud: () => true,
            normalizeProviderConnectionParams: (params: unknown) => params,
            activeSessionId: 'old-tab', setActiveSessionId: vi.fn(), setShowCloudPanel: vi.fn(),
            setSessions: vi.fn(), setConnectionParams: vi.fn(), remoteFiles: [], localFiles: [], currentRemotePath: '/', currentLocalPath: '/',
            isSyncNavigation: false, syncBasePaths: null, showHiddenFiles: false, showToastNotifications: false,
            withRemoteListSpinner: (fn: () => unknown) => fn(), listingReason: () => '',
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() }, notify: { error: vi.fn(), success: vi.fn() },
            toast: { info: vi.fn() }, t: (key: string) => key,
            humanLog: { logRaw: vi.fn(), logStart: () => 'log', logSuccess: vi.fn(), updateEntry: vi.fn() },
        }, 'handleCloudTabClick');
        await handleCloudTabClick();
        // A server connect still in flight is cancelled only by an open that
        // uses the backend, and before that open ends anything.
        const relevant = events.filter(event => event.startsWith('supersede') || event === 'provider_connection_generation');
        expect(relevant.slice(0, expected.length)).toEqual(expected);
        if (expected.length === 0) expect(supersedeOlderConnects).not.toHaveBeenCalled();
        else expect(supersedeOlderConnects).toHaveBeenCalledTimes(1);
    });

    it.each([
        ['A installs before its delayed cancel arrives: the open reconnects', 'installs'],
        ['the delayed cancel refuses A: the open reuses the live backend', 'refused'],
        ["A's cancel never arrives and A still runs: the open fails closed", 'undelivered'],
    ] as const)('revalidates the live backend after a delayed cancellation during same-server reuse (%s)', async (_label, a) => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const fake = fakeBackend([]);
        const invoke = vi.fn(async (command: string, args?: { expectedGeneration?: number }) => {
            if (command === 'get_cloud_config') return { enabled: true, local_folder: '/home/me/sync', remote_folder: '/sync', server_profile: 'nas', server_profile_id: 'cloud' };
            if (command === 'get_credential') return 'p';
            if (command === 'provider_list_files') return { files: [], current_path: '/sync' };
            if (command === 'get_local_files') return [];
            return fake.invoke(command, args);
        });
        // The cancels of the reuse's supersede are held, as a slow IPC would.
        let sendCancels!: () => void;
        let deliverCancels!: () => void;
        const cancelsSent = new Promise<void>(resolve => { sendCancels = resolve; });
        const cancelsDelivered = new Promise<void>(resolve => { deliverCancels = resolve; });
        let supersedes = 0;
        const supersedeOlderConnects = vi.fn(async () => {
            if (++supersedes > 1) return;
            sendCancels();
            await cancelsDelivered;
        });
        // AeroCloud's own connect, when it reconnects: it installs the cloud.
        const runConnect = vi.fn(async () => { fake.backend.provider = 'cloud'; fake.backend.providerGeneration += 1; });
        const notify = { error: vi.fn(), success: vi.fn() };
        const setActiveSessionId = vi.fn();
        const setConnectionParams = vi.fn();
        const handleCloudTabClick = await runAppSlice(appBetween('  const handleCloudTabClick = async () => {', '\n  };\n'), {
            ...refs, ...accounting, invoke, supersedeOlderConnects, runConnect, remoteConnectPhaseRef: { current: false },
            uncancelledOlderConnectRuns: () => a === 'undelivered',
            CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED',
            isConnectSupersededError: (error: unknown) => error instanceof Error && error.message === 'CONNECT_SUPERSEDED',
            isConnectCancelledError: () => false, isListingCancelled: () => false,
            loadSavedServerProfiles: async () => [{ id: 'cloud', name: 'nas', protocol: 'webdav', providerId: null, host: 'dav.example.test', port: 443, username: 'u', options: {} }],
            selectAeroCloudProfile: (servers: { id: string }[]) => servers[0],
            acceptCleartextSignIn: async (params: unknown) => params, usesProviderApi: () => true, connectionViaLabel: () => 'WebDAV', isSshProtocol: () => false,
            // The live tab is the cloud's own server: the same-server branch.
            isConnected: true, liveConnectionParams: {}, isSameConnection: () => true, mayReuseForAeroCloud: () => true,
            normalizeProviderConnectionParams: (params: unknown) => params,
            activeSessionId: 'old-tab', setActiveSessionId, setShowCloudPanel: vi.fn(),
            setSessions: vi.fn(), setConnectionParams, remoteFiles: [], localFiles: [], currentRemotePath: '/', currentLocalPath: '/',
            isSyncNavigation: false, syncBasePaths: null, showHiddenFiles: false, showToastNotifications: false,
            withRemoteListSpinner: (fn: () => unknown) => fn(), listingReason: () => '',
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() }, notify,
            toast: { info: vi.fn() }, t: (key: string) => key,
            humanLog: { logRaw: vi.fn(), logStart: () => 'log', logSuccess: vi.fn(), updateEntry: vi.fn() },
        }, 'handleCloudTabClick');
        const open = handleCloudTabClick();
        await cancelsSent;
        // A connect that began before the open and is still in flight: its
        // cancel is on its way.
        if (a === 'installs') { fake.backend.provider = 'A'; fake.backend.providerGeneration += 1; }
        deliverCancels();
        await open;
        // The folder open's next step after its listing.
        const listed = invoke.mock.calls.some(([command]) => command === 'get_local_files');
        if (a === 'installs') {
            // The backend serves A now, not the live tab: the open ends A's
            // session and connects the cloud's own before it lists.
            expect(invoke).toHaveBeenCalledWith('provider_disconnect', { expectedGeneration: 2 });
            expect(runConnect).toHaveBeenCalledWith('provider_connect', expect.objectContaining({ server: 'dav.example.test' }));
            expect(fake.backend.provider).toBe('cloud');
            expect(listed).toBe(true);
        } else if (a === 'refused') {
            // Nothing moved: the live backend is the cloud's, reused as is.
            expect(runConnect).not.toHaveBeenCalled();
            expect(invoke).not.toHaveBeenCalledWith('provider_disconnect', expect.anything());
            expect(fake.backend.provider).toBe('old');
            expect(setConnectionParams).toHaveBeenCalledOnce();
            expect(listed).toBe(true);
        } else {
            // A may still install: nothing is listed, reused or connected,
            // and the previous session is live again.
            expect(notify.error).toHaveBeenCalledWith('toast.connectionFailedTitle', 'toast.connectEarlierNotStopped');
            expect(runConnect).not.toHaveBeenCalled();
            expect(setConnectionParams).not.toHaveBeenCalled();
            expect(listed).toBe(false);
            expect(setActiveSessionId).toHaveBeenLastCalledWith('old-tab');
        }
    });

    it.each([
        ['A answers after its late cancel, before the reuse decides: the open reconnects', 'answered'],
        ["A's answer is still on its way when the reuse decides: the open reconnects", 'pending'],
        ["A's cancel fails twice and A still runs: the parked tab is not given back as connected", 'undelivered'],
        ['the cancel refuses A before its install: the open reuses the live backend', 'refused'],
        ["the host key is refused while A's answer is on its way: the parked tab is not given back as connected", 'hostKeyRefused'],
        ['the host key is refused and nothing replaced the backend: the parked tab is connected again', 'hostKeyRefusedAlone'],
    ] as const)('checks that the backend still serves the tab on screen when an earlier connect installed before the first generation read (%s)', async (_label, a) => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const fake = fakeBackend([]);
        // A connect that began before the open (a GitHub branch switch) and is
        // still in flight replaces the backend. It installed before the open
        // read anything, unless the cancel refuses it, or there is none.
        const endA = a === 'hostKeyRefusedAlone' ? null : accounting.replacingBackend();
        if (a !== 'refused' && a !== 'hostKeyRefusedAlone') { fake.backend.provider = 'A'; fake.backend.providerGeneration += 1; }
        const hostKeyRefused = a === 'hostKeyRefused' || a === 'hostKeyRefusedAlone';
        const invoke = vi.fn(async (command: string, args?: { expectedGeneration?: number }) => {
            if (command === 'get_cloud_config') return { enabled: true, local_folder: '/home/me/sync', remote_folder: '/sync', server_profile: 'nas', server_profile_id: 'cloud' };
            if (command === 'get_credential') return 'p';
            if (command === 'provider_list_files') return { files: [], current_path: '/sync' };
            if (command === 'get_local_files') return [];
            return fake.invoke(command, args);
        });
        let sendCancels!: () => void;
        let deliverCancels!: () => void;
        const cancelsSent = new Promise<void>(resolve => { sendCancels = resolve; });
        const cancelsDelivered = new Promise<void>(resolve => { deliverCancels = resolve; });
        let supersedes = 0;
        const supersedeOlderConnects = vi.fn(async () => {
            if (++supersedes > 1) return;
            sendCancels();
            await cancelsDelivered;
        });
        const runConnect = vi.fn(async () => { fake.backend.provider = 'cloud'; fake.backend.providerGeneration += 1; });
        const notify = { error: vi.fn(), success: vi.fn() };
        const setActiveSessionId = vi.fn();
        const setSessions = vi.fn();
        const setIsConnected = vi.fn();
        const setShowConnectionScreen = vi.fn();
        const handleCloudTabClick = await runAppSlice(appBetween('  const handleCloudTabClick = async () => {', '\n  };\n'), {
            ...refs, ...accounting, invoke, supersedeOlderConnects, runConnect, remoteConnectPhaseRef: { current: false },
            uncancelledOlderConnectRuns: () => a === 'undelivered',
            CONNECT_SUPERSEDED_MARKER: 'CONNECT_SUPERSEDED', CONNECT_CANCELLED_MARKER: 'CONNECT_CANCELLED',
            isConnectSupersededError: (error: unknown) => error instanceof Error && error.message === 'CONNECT_SUPERSEDED',
            isConnectCancelledError: (error: unknown) => error instanceof Error && error.message === 'CONNECT_CANCELLED',
            isListingCancelled: () => false,
            loadSavedServerProfiles: async () => [{ id: 'cloud', name: 'nas', protocol: hostKeyRefused ? 'sftp' : 'webdav', providerId: null, host: 'dav.example.test', port: hostKeyRefused ? 22 : 443, username: 'u', options: {} }],
            selectAeroCloudProfile: (servers: { id: string }[]) => servers[0],
            usesProviderApi: () => true, connectionViaLabel: () => 'WebDAV',
            isSshProtocol: (protocol: string) => protocol === 'sftp', acceptCleartextSignIn: async (params: unknown) => params, checkSftpHostKey: async () => false,
            // The live tab is the cloud's own server, except where the open
            // reconnects to check a host key.
            isConnected: true, liveConnectionParams: {}, isSameConnection: () => !hostKeyRefused, mayReuseForAeroCloud: () => true,
            normalizeProviderConnectionParams: (params: unknown) => params,
            activeSessionId: 'old-tab', setActiveSessionId, setShowCloudPanel: vi.fn(),
            setSessions, setIsConnected, setShowConnectionScreen, setConnectionParams: vi.fn(),
            remoteFiles: [], localFiles: [], currentRemotePath: '/', currentLocalPath: '/',
            isSyncNavigation: false, syncBasePaths: null, showHiddenFiles: false, showToastNotifications: false,
            withRemoteListSpinner: (fn: () => unknown) => fn(), listingReason: () => '',
            logger: { debug: vi.fn(), warn: vi.fn(), error: vi.fn(), info: vi.fn() }, notify,
            toast: { info: vi.fn() }, t: (key: string) => key,
            humanLog: { logRaw: vi.fn(), logStart: () => 'log', logSuccess: vi.fn(), updateEntry: vi.fn() },
        }, 'handleCloudTabClick');
        const open = handleCloudTabClick();
        if (!hostKeyRefused) {
            await cancelsSent;
            // A's answer: an install the late cancel no longer stops, or the
            // refusal of one the cancel reached in time.
            if (a === 'answered') endA!();
            if (a === 'refused') endA!(false);
            deliverCancels();
        }
        await open;
        if (a === 'pending' || a === 'hostKeyRefused') endA!();
        const listed = invoke.mock.calls.some(([command]) => command === 'get_local_files');
        // What the parked tab ends as, after every update the open made.
        const parkedTab = setSessions.mock.calls.reduce(
            (tabs: { id: string; status: string }[], [update]) => update(tabs),
            [{ id: 'old-tab', status: 'connected' }],
        )[0];
        if (a === 'answered' || a === 'pending') {
            // The backend serves A, whatever the generations said: the open
            // connects the cloud's own before it lists.
            expect(runConnect).toHaveBeenCalledWith('provider_connect', expect.objectContaining({ server: 'dav.example.test' }));
            expect(fake.backend.provider).toBe('cloud');
            expect(listed).toBe(true);
        } else if (a === 'refused') {
            expect(runConnect).not.toHaveBeenCalled();
            expect(fake.backend.provider).toBe('old');
            expect(listed).toBe(true);
        } else if (a === 'hostKeyRefusedAlone') {
            expect(runConnect).not.toHaveBeenCalled();
            expect(setActiveSessionId).toHaveBeenLastCalledWith('old-tab');
            expect(parkedTab.status).toBe('connected');
            expect(setIsConnected).not.toHaveBeenCalledWith(false);
        } else {
            // The backend may hold A: the tab stays cached, to reconnect with
            // a click, and the workspace is disconnected.
            if (a === 'undelivered') expect(notify.error).toHaveBeenCalledWith('toast.connectionFailedTitle', 'toast.connectEarlierNotStopped');
            expect(runConnect).not.toHaveBeenCalled();
            expect(listed).toBe(false);
            expect(setActiveSessionId).not.toHaveBeenCalledWith('old-tab');
            expect(parkedTab.status).toBe('cached');
            expect(setIsConnected).toHaveBeenCalledWith(false);
            expect(setShowConnectionScreen).toHaveBeenCalledWith(true);
        }
    });

    it.each([
        ['superseded', 'AEROCLOUD_OPEN_SUPERSEDED', 1, 1],
        ['refused after a newer connect began', 'refused', 1, 1],
        ['refused', 'refused', 0, 0],
        ['connected after a newer connect began', null, 1, 1],
    ] as const)("settles the AeroCloud first-connect log row as cancelled only when the open is superseded (%s)", async (_label, failure, phase, settled) => {
        // App's own phase owner and SCENARIO 2 block, from the log row it
        // opens to the first step after the open.
        const updateEntry = vi.fn();
        const owns = appBetween('    const connectionAtEntry = quotaConnectionRef.current;', '&& connectionAtEntry === quotaConnectionRef.current;\n');
        const block = appBetween("      const logId = humanLog.logStart('CONNECT'", '      connectedHere = true;');
        const open = await runAppSlice(`const phaseVersion = 0;\n${owns}const open = async () => {\n${block}\n  return 'connected';\n};`, {
            remoteConnectPhaseVersionRef: { current: phase }, quotaConnectionRef: { current: 0 },
            humanLog: { logStart: () => 'cloud-log', updateEntry }, cloudConfig: { server_profile: 'nas' }, protocolLabel: 'SFTP',
            showToastNotifications: false,
            connectToCloudServer: async () => { if (failure) throw new Error(failure); },
        }, 'open');
        if (failure) await expect(open()).rejects.toThrow(failure);
        else expect(await open()).toBeUndefined();
        expect(updateEntry).toHaveBeenCalledTimes(settled);
        if (settled) expect(updateEntry).toHaveBeenCalledWith('cloud-log', { status: 'cancelled' });
    });

    it("hands A the receipt of its own replacement when B's ends between A's end and A's continuation", async () => {
        // A sequence ref that queues B's end right after A's end, ahead of
        // A's continuation.
        let seq = 0;
        let afterNextEnd: (() => void) | null = null;
        const backendReplacementSeqRef = {
            get current() { return seq; },
            set current(value: number) {
                seq = value;
                const next = afterNextEnd;
                afterNextEnd = null;
                if (next) queueMicrotask(next);
            },
        };
        const refs = { ...freshRefs(), backendReplacementSeqRef };
        const accounting = await accountingOn(refs);
        const wrappers = await runAppSlice(
            `${appBetween('  const cancellableConnect = useCallback(async <T,>(', '\n  }, [beginConnectAttempt, cancelConnectAttempt, endConnectAttempt, notify, t]);')}\n${appBetween('  const runConnect = useCallback(<T,>(', '\n  }), [cancellableConnect, showConnectWarnings]);')}\n${appBetween('  const connectUnderRow = async (', '\n  };\n')}`,
            { ...refs, ...accounting, useCallback: (fn: unknown) => fn, beginConnectAttempt: () => 'token', endConnectAttempt: () => undefined,
                invoke: vi.fn(async () => undefined), connectCancelledRef: { current: false }, extendHardTimeoutRef: { current: null },
                CONNECT_HARD_TIMEOUT_MS: 120000,
                isConnectHardTimeoutError: () => false, isConnectCancelledError: () => false, attemptCancelled: () => false, humanLog: { updateEntry: vi.fn() },
                trackedConnect: <T,>(run: (token: string) => Promise<T>, token: string) => run(token) },
            '{ runConnect, connectUnderRow }',
        );
        const endB = accounting.replacingBackend();
        afterNextEnd = endB;
        const receipt: { mark?: { replacements: number; confirmations: number } } = {};
        await wrappers.connectUnderRow(null, () => wrappers.runConnect('provider_connect', {}, undefined, receipt));
        // B's end landed before A's continuation: the receipt is A's own.
        expect(seq).toBe(2);
        expect(receipt.mark).toEqual({ replacements: 1, confirmations: 0 });
        expect(accounting.backendMark().replacements).toBe(2);
        // And createSession refuses A on that receipt.
        const createStart = APP.indexOf('  const createSession = async (');
        const createSession = await runAppSlice(APP.slice(createStart, APP.indexOf('\n  };\n', createStart) + '\n  };'.length), {
            ...refs, ...accounting, remoteFiles: [], localFiles: [], notify: { error: vi.fn() }, t: (key: string) => key,
            loadSavedServerProfiles: async () => [],
        }, 'createSession');
        expect(await createSession('A', { protocol: 'sftp', server: 'a.example.test', username: 'u', password: '' }, '/', '/home', [], [], undefined, receipt.mark)).toBe('stale');
    });
    it("does not confirm or activate A when sign-in B settles during A's profile read", async () => {
        const refs = freshRefs();
        const accounting = await accountingOn(refs);
        const backendSwapRef = { current: null as { token: number; settledAtPhase: number } | null };
        const takeOverActiveSession = vi.fn();
        // App's own sign-in swap listener: a form's sign-in replaces the
        // backend from its start to its settle.
        const swap = await runAppSlice(
            appBetween('    const swapsInFlight = new Map<number, () => void>();', "    window.addEventListener('aeroftp-backend-swap', swap);"),
            { ...refs, ...accounting, backendSwapRef, takeOverActiveSession },
            'swap',
        ) as (event: Event) => void;
        const signIn = (phase: 'start' | 'settled') => swap(new CustomEvent('aeroftp-backend-swap', { detail: { token: 7, phase } }));
        const setActiveSessionId = vi.fn();
        const setSessions = vi.fn();
        const notify = { error: vi.fn() };
        const confirmBackendConnection = vi.fn(accounting.confirmBackendConnection);
        // App's own createSession for connection A.
        const createSession = await runAppSlice(appBetween('  const createSession = async (', '\n  };\n'), {
            ...refs, confirmBackendConnection, setActiveSessionId, setSessions, notify, t: (key: string) => key,
            remoteFiles: [], localFiles: [],
            loadSavedServerProfiles: async () => {
                // Sign-in B starts and settles while A reads the saved profiles.
                signIn('start');
                signIn('settled');
                return [];
            },
        }, 'createSession');
        // A's connect returned: the mark it takes then.
        const aConnectedAt = accounting.backendMark();
        const outcome = await createSession('Server A', { protocol: 'sftp', server: 'a.example.test', username: 'u', password: '' }, '/', '/home', [], [], undefined, aConnectedAt);
        expect(takeOverActiveSession).toHaveBeenCalled();
        expect(outcome).toBe('stale');
        expect(confirmBackendConnection).not.toHaveBeenCalled();
        expect(setActiveSessionId).not.toHaveBeenCalled();
        expect(refs.backendUncertainRef.current).toBe(true);
        expect(notify.error).toHaveBeenCalledWith('connection.connectionFailed', 'toast.remoteTargetChanged');
        const added = setSessions.mock.calls[0][0]([]) as { status: string }[];
        expect(added[0].status).toBe('cached');
    });
});

describe('Every invoke that installs a provider in the backend slot', () => {
    it('is counted as a replacement, for every command the backend lists', () => {
        // The backend's own list of the commands that install into the slot
        // (`PROVIDER_SLOT_INSTALLERS`, pinned there against its installers).
        const list = PROVIDER_COMMANDS_RS.match(/const PROVIDER_SLOT_INSTALLERS: &\[&str\] = &\[([^\]]*)\]/);
        expect(list, 'PROVIDER_SLOT_INSTALLERS in provider_commands.rs').not.toBeNull();
        const commands = [...list![1].matchAll(/"([a-z0-9_]+)"/g)].map(m => m[1]);
        expect(commands).toContain('mtp_open_device');
        const sources = { 'App.tsx': APP, 'MyServersPanel.tsx': MY_SERVERS, 'ConnectionScreen.tsx': CONNECTION_SCREEN, 'useOAuth2.ts': USE_OAUTH2 };
        let sites = 0;
        for (const command of commands) {
            for (const [file, source] of Object.entries(sources)) {
                for (const site of source.matchAll(new RegExp(`(invoke(<[^()]*?>)?\\(|runConnect\\()'${command}'`, 'g'))) {
                    sites += 1;
                    const at = site.index!;
                    const line = source.slice(source.lastIndexOf('\n', at) + 1, source.indexOf('\n', at));
                    const before = source.slice(Math.max(0, at - 1500), at);
                    const where = `${command} in ${file}: ${line.trim()}`;
                    if (site[0].startsWith('runConnect(') || /swapBackend\(\(\) => invoke/.test(line)) continue;
                    if (file === 'MyServersPanel.tsx') {
                        // Its connect closures run through App's cancellableConnect.
                        const fn = before.match(/const (do\w+Connect) = async[^]*$/);
                        expect(fn, where).not.toBeNull();
                        expect(source, where).toMatch(new RegExp(`scopedCancellable\\(${fn![1]}[,)]`));
                        continue;
                    }
                    expect(/cancellableConnect\(|= replacingBackend\(\);/.test(before), where).toBe(true);
                }
            }
        }
        expect(sites).toBeGreaterThanOrEqual(commands.length);
    });
});

describe('A tab switch that probes the live backend', () => {
    it('fails when a replacement ends while the probe runs', async () => {
        const from = APP.indexOf('      // Read before the probe (a replacement');
        const to = APP.indexOf('      // Each connect of this switch fills it as its own replacement ends.', from);
        expect(from, 'switchSession probe').toBeGreaterThan(-1);
        expect(to).toBeGreaterThan(from);
        const { code } = await transformWithOxc(`async () => {\n${APP.slice(from, to)}\nreturn { stillAlive, switchReplacedAt };\n}\n`, 'switch-probe.ts');
        const run = async (replacedDuringProbe: boolean, replacementRunning = false) => {
            const backendReplacementSeqRef = { current: 3 };
            const ctx: Record<string, unknown> = {
                backendReplacementSeqRef,
                backendTeardownsRef: { current: replacementRunning ? 1 : 0 },
                targetSession: { cryptOverlay: null, connectionParams: {} },
                protocol: 'webdav',
                probeAliveArgs: () => ({}),
                connectScope: { step: (fn: () => unknown) => fn(), assert: () => undefined },
                // A sign-in swap (no new phase) replaces the backend while
                // the probe waits; the probe still answers for the old server.
                invoke: async () => { if (replacedDuringProbe) backendReplacementSeqRef.current += 1; return true; },
            };
            const probe = await (new Function(...Object.keys(ctx), `return (${code.trim().replace(/;$/, '')})()`)(...Object.values(ctx)) as Promise<{ stillAlive: boolean; switchReplacedAt: number }>);
            // The switch's final check: refuse when the sequence moved.
            return { ...probe, refused: backendReplacementSeqRef.current !== probe.switchReplacedAt };
        };
        expect(await run(false)).toEqual({ stillAlive: true, switchReplacedAt: 3, refused: false });
        expect(await run(true)).toEqual({ stillAlive: true, switchReplacedAt: 3, refused: true });
    });

    it('reconnects while a connect that replaces the backend is still running', async () => {
        // A connect that began before the switch (a GitHub branch switch)
        // installed under the same identity and has not answered yet: the
        // probe says alive for it, and the switch must not reuse it.
        const from = APP.indexOf('      // Read before the probe (a replacement');
        const to = APP.indexOf('      // Each connect of this switch fills it as its own replacement ends.', from);
        const { code } = await transformWithOxc(`async () => {\n${APP.slice(from, to)}\nreturn stillAlive;\n}\n`, 'switch-probe-running.ts');
        const probe = (running: number) => (new Function('backendReplacementSeqRef', 'backendTeardownsRef', 'targetSession', 'protocol', 'probeAliveArgs', 'connectScope', 'invoke',
            `return (${code.trim().replace(/;$/, '')})()`)(
            { current: 0 }, { current: running }, { cryptOverlay: null, connectionParams: {} }, 'github', () => ({}),
            { step: (fn: () => unknown) => fn(), assert: () => undefined }, async () => true,
        ) as Promise<boolean>);
        expect(await probe(0)).toBe(true);
        expect(await probe(1)).toBe(false);
    });
});

describe('A connect overtaken while its SSH host key prompt is open', () => {
    // The host key prompt and the teardown after it, from each connect path
    // that asks it inside its own phase.
    const SITES: Array<[string, string, string, Record<string, unknown>]> = [
        ['connectToFtpImpl', '        if (isSshProtocol(protocol)) {\n          const target', '        parkActiveSession();\n',
            { protocol: 'sftp', effectiveParams: { server: 'h', port: 22 }, normalizeProviderConnectionParams: (p: unknown) => p }],
        ['onSavedServerConnect', '                    if (isSshProtocol(normalizedParams.protocol)) {', '                    parkActiveSession();\n',
            { normalizedParams: { protocol: 'sftp', server: 'h', port: 22 }, connectScope: { step: (fn: () => unknown) => fn() } }],
    ];
    it.each(SITES)('%s ends without ending the newer connection', async (_name, from, to, extra) => {
        const start = APP.indexOf(from);
        const end = APP.indexOf(to, start);
        expect(start).toBeGreaterThan(-1);
        expect(end).toBeGreaterThan(start);
        const body = APP.slice(start, end + to.length);
        const run = async (overtake: boolean) => {
            const ref = { current: 1 };
            const ctx: Record<string, unknown> = {
                ...extra,
                connectPhase: 1,
                remoteConnectPhaseVersionRef: ref,
                logId: 'log-a',
                isSshProtocol: (protocol: string) => protocol === 'sftp',
                acceptCleartextSignIn: async (params: unknown) => params, checkSftpHostKey: async () => { if (overtake) ref.current += 1; return true; },
                setLoading: vi.fn(),
                humanLog: { updateEntry: vi.fn() },
                parkActiveSession: vi.fn(),
            };
            const { code } = await transformWithOxc(`async () => {\n${body}\nreturn 'went on';\n}\n`, 'host-key-phase.ts');
            const outcome = await (new Function(...Object.keys(ctx), `return (${code.trim().replace(/;$/, '')})()`)(...Object.values(ctx)) as Promise<unknown>);
            return { outcome, ctx };
        };
        // The user accepts the key with no newer connect: the connect goes on.
        const plain = await run(false);
        expect(plain.outcome).toBe('went on');
        expect(plain.ctx.parkActiveSession).toHaveBeenCalledOnce();
        // B's phase began while the prompt was open: A stops before it puts
        // B's tab aside (its teardown ends B's connection).
        const overtaken = await run(true);
        expect(overtaken.outcome).not.toBe('went on');
        expect(overtaken.ctx.parkActiveSession).not.toHaveBeenCalled();
        expect((overtaken.ctx.humanLog as { updateEntry: ReturnType<typeof vi.fn> }).updateEntry).toHaveBeenCalledWith('log-a', { status: 'cancelled' });
    });

    it('sends each of their connects with the phase the connect began in', () => {
        for (const receipt of ['providerReceipt', 'ftpReceipt', 'savedProviderReceipt', 'savedFtpReceipt']) {
            expect(APP, receipt).toContain(`const ${receipt}: ConnectReceipt = { phase: connectPhase };`);
        }
    });
});

describe('A provider connect that could reuse a live session', () => {
    it('refuses a start folder the user name cannot fill before the reuse', async () => {
        const start = APP.indexOf('    if (isProvider) {\n', APP.indexOf('  const connectToFtpImpl = async ('));
        const end = APP.indexOf('      setLoading(true);\n', start);
        expect(start, 'the provider branch of connectToFtpImpl').toBeGreaterThan(-1);
        const { code } = await transformWithOxc(`async () => {\n${APP.slice(start, end)}}\n}`, 'provider-reuse.ts');
        const params = { protocol: 'webdav', server: 'https://dav.example.test', username: 'alice/team', password: 'x', savedServerId: 'p1' };
        const ctx: Record<string, unknown> = {
            effectiveParams: params,
            protocol: 'webdav',
            isProvider: true,
            remoteDirInput: '',
            // App's startFolderFor for a connect that is no launch (opts undefined).
            startFolderFor: (username: string) => connectStartFolder(ctx.remoteDirInput as string, username),
            opts: undefined,
            sessions: [{ id: 's1', connectionParams: params, remoteFiles: [], remotePath: '/docs', localPath: '/home/u' }],
            invoke: vi.fn(async (command: string) => (command === 'get_local_files' ? [] : command === 'provider_probe_alive')),
            notify: { error: vi.fn() },
            t: (key: string) => key,
            connectStartFolder,
            probeAliveArgs: () => ({}),
            loadedOptionOn, reusesOpenTab: () => true, quotaTabOf,
            confirmBackendConnection: vi.fn(),
            fetchStorageQuota: vi.fn(),
            showHiddenFiles: false,
            logger: { debug: () => undefined },
            connectPhase: 1,
            remoteConnectPhaseVersionRef: { current: 1 },
            backendReplacementSeqRef: { current: 0 },
            backendTeardownsRef: { current: 0 },
        };
        const run = async (remoteDirInput: string) => {
            ctx.remoteDirInput = remoteDirInput;
            for (const setter of new Set(code.match(/\bset[A-Z]\w+/g))) ctx[setter] = vi.fn();
            await (new Function(...Object.keys(ctx), `return (${code.trim().replace(/;$/, '')})`)(...Object.values(ctx)) as () => Promise<void>)();
        };
        // A folder the name fills: the live session is reused.
        await run('/docs');
        expect(ctx.setActiveSessionId).toHaveBeenCalledWith('s1');
        (ctx.invoke as ReturnType<typeof vi.fn>).mockClear();
        (ctx.confirmBackendConnection as ReturnType<typeof vi.fn>).mockClear();
        await run('/{username}');
        expect((ctx.notify as { error: ReturnType<typeof vi.fn> }).error).toHaveBeenCalledOnce();
        expect(ctx.setActiveSessionId).not.toHaveBeenCalled();
        expect(ctx.confirmBackendConnection).not.toHaveBeenCalled();
        expect((ctx.invoke as ReturnType<typeof vi.fn>).mock.calls.map(([command]) => command)).not.toContain('provider_probe_alive');
    });
});

/** App's real provider branch of connectToFtpImpl up to its reconnect, with
 *  the real reuse rule and probe arguments, for a connect of `wanted` while
 *  the tab `open` is cached. The probe answers alive for whatever it is
 *  asked: the old tab's slot is live. */
async function connectWhileTabIsOpen(open: ConnectionParams, wanted: ConnectionParams, protocol: string) {
    const start = APP.indexOf('    if (isProvider) {\n', APP.indexOf('  const connectToFtpImpl = async ('));
    const end = APP.indexOf('      setLoading(true);\n', start);
    const { code } = await transformWithOxc(`async () => {\n${APP.slice(start, end)}}\nreturn 'reconnects';\n}\n`, 'provider-reuse-login.ts');
    const ctx: Record<string, unknown> = {
        effectiveParams: wanted, protocol, isProvider: true, remoteDirInput: '', opts: undefined,
        startFolderFor: (username: string) => connectStartFolder(ctx.remoteDirInput as string, username),
        sessions: [{ id: 's1', connectionParams: open, remoteFiles: [], remotePath: '/photos', localPath: '/home/u' }],
        invoke: vi.fn(async (command: string) => command === 'provider_probe_alive' || []),
        notify: { error: vi.fn() }, t: (key: string) => key, connectStartFolder, probeAliveArgs,
        loadedOptionOn, reusesOpenTab, quotaTabOf, confirmBackendConnection: vi.fn(), fetchStorageQuota: vi.fn(), showHiddenFiles: false,
        logger: { debug: () => undefined },
        connectPhase: 1, remoteConnectPhaseVersionRef: { current: 1 }, backendReplacementSeqRef: { current: 0 }, backendTeardownsRef: { current: 0 },
    };
    for (const setter of new Set(code.match(/\bset[A-Z]\w+/g))) ctx[setter] = vi.fn();
    const outcome = await (new Function(...Object.keys(ctx), `return (${code.trim().replace(/;$/, '')})()`)(...Object.values(ctx)) as Promise<unknown>);
    return { outcome, ctx };
}

describe('A provider connect that reuses a live session after a probe', () => {
    it.each([
        ['nothing happens meanwhile', 'none', true],
        ['a sign-in swap replaces the backend', 'replaced', false],
        ['a newer connect begins', 'overtaken', false],
        ['a connect that replaces the backend is still running', 'running', false],
    ] as const)('reuses the tab only if %s', async (_label, during, reuses) => {
        const start = APP.indexOf('    if (isProvider) {\n', APP.indexOf('  const connectToFtpImpl = async ('));
        const end = APP.indexOf('      setLoading(true);\n', start);
        const { code } = await transformWithOxc(`async () => {\n${APP.slice(start, end)}}\nreturn 'reconnects';\n}\n`, 'provider-reuse-probe.ts');
        const params = { protocol: 'webdav', server: 'https://dav.example.test', username: 'alice', password: 'x', savedServerId: 'p1' };
        const backendReplacementSeqRef = { current: 0 };
        const remoteConnectPhaseVersionRef = { current: 1 };
        const ctx: Record<string, unknown> = {
            effectiveParams: params, protocol: 'webdav', isProvider: true, remoteDirInput: '/docs', opts: undefined,
            startFolderFor: (username: string) => connectStartFolder(ctx.remoteDirInput as string, username),
            sessions: [{ id: 's1', connectionParams: params, remoteFiles: [], remotePath: '/docs', localPath: '/home/u' }],
            invoke: vi.fn(async (command: string) => {
                if (command !== 'provider_probe_alive') return [];
                if (during === 'replaced') backendReplacementSeqRef.current += 1;
                if (during === 'overtaken') remoteConnectPhaseVersionRef.current += 1;
                return true;
            }),
            notify: { error: vi.fn() }, t: (key: string) => key, connectStartFolder, probeAliveArgs: () => ({}),
            loadedOptionOn, reusesOpenTab: () => true, quotaTabOf, confirmBackendConnection: vi.fn(), fetchStorageQuota: vi.fn(), showHiddenFiles: false,
            logger: { debug: () => undefined },
            connectPhase: 1, remoteConnectPhaseVersionRef, backendReplacementSeqRef,
            // A GitHub branch switch that installed before the probe and has
            // not answered yet: the probe says alive for it.
            backendTeardownsRef: { current: during === 'running' ? 1 : 0 },
        };
        for (const setter of new Set(code.match(/\bset[A-Z]\w+/g))) ctx[setter] = vi.fn();
        const outcome = await (new Function(...Object.keys(ctx), `return (${code.trim().replace(/;$/, '')})()`)(...Object.values(ctx)) as Promise<unknown>);
        if (reuses) {
            expect(ctx.setActiveSessionId).toHaveBeenCalledWith('s1');
            expect(ctx.confirmBackendConnection).toHaveBeenCalledOnce();
            // The quota read is about the reused tab, standing where it
            // stood, not about the tab the render still shows.
            expect(ctx.fetchStorageQuota).toHaveBeenCalledWith('webdav', params, { newConnection: true, tab: {
                params, savedServerId: 'p1', currentPath: '/docs', capture: null,
            } });
        } else {
            expect(ctx.setActiveSessionId).not.toHaveBeenCalled();
            expect(ctx.confirmBackendConnection).not.toHaveBeenCalled();
            // Replaced or still being replaced: it reconnects; overtaken: it
            // ends, leaving B alone.
            expect(outcome).toBe(during === 'overtaken' ? undefined : 'reconnects');
        }
    });
});

describe('The transfer queue after a sign-in put the tab aside', () => {
    it('refuses a batch while no tab is connected', async () => {
        const start = APP.indexOf('  const queuedTargetProblem = useLatestCallback(');
        const end = APP.indexOf('\n  });\n', start);
        expect(start, 'queuedTargetProblem in App.tsx').toBeGreaterThan(-1);
        const { code } = await transformWithOxc(APP.slice(start, end + '\n  });'.length), 'queued-target.ts');
        const problem = (isConnected: boolean) => {
            const ctx = {
                useLatestCallback: <F,>(fn: F) => fn,
                backendServesLiveTab: () => true,
                isConnected,
                isSameConnection: () => true,
                liveConnectionParams: { protocol: 'ftp', server: 'example.test', username: 'u', password: '' },
                accountKeysDiffer: () => false,
                liveProfileId: () => null,
                savedAccountStamp,
                isOAuthProvider: () => false,
                isFourSharedProvider: () => false,
                liveOverlay: () => null,
                aeroVaultSessionRef: { current: null },
            };
            const fn = new Function(...Object.keys(ctx), `${code}; return queuedTargetProblem;`)(...Object.values(ctx));
            return fn({ params: { protocol: 'ftp', server: 'example.test', username: 'u', password: '' }, profileId: null, oauthLogins: 0, accountStamp: '', overlay: null, aeroVault: null });
        };
        // parkActiveSession sets isConnected(false).
        expect(problem(false)).toBe('transfer.queuedForAnotherServer');
        expect(problem(true)).toBeNull();
    });
});

describe('Mode conversion credential guard and Dosya WebDAV endpoint', () => {
    const convertButton = () => {
        const found = [...container.querySelectorAll('button')].find(b => b.textContent?.trim() === 'connection.convertToMode');
        expect(found, 'Convert button').toBeDefined();
        return found as HTMLButtonElement;
    };
    const clickTab = async (label: string) => {
        const tab = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')].find(b => b.textContent?.trim() === label);
        expect(tab, `mode tab ${label}`).toBeDefined();
        await act(async () => tab!.click());
    };
    const typePassword = async (value: string) => {
        const input = container.querySelector<HTMLInputElement>('input[type="password"]');
        expect(input, 'password input').not.toBeNull();
        await act(async () => {
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
            input!.dispatchEvent(new Event('input', { bubbles: true }));
        });
    };
    const renderProfileEdit = async (profile: ServerProfile) => {
        profiles = [profile];
        function Harness() {
            const [params, setParams] = useState<ConnectionParams>({ protocol: profile.protocol, server: profile.host, username: profile.username, password: '' });
            const [dirs, setDirs] = useState({ remoteDir: profile.initialPath || '', localDir: '' });
            return React.createElement(ConnectionScreen, {
                connectionParams: params, quickConnectDirs: dirs, loading: false,
                onConnectionParamsChange: setParams, onQuickConnectDirsChange: setDirs,
                onConnect: onConnectSpy, editingProfile: profile, onFormSaved,
            });
        }
        await act(async () => root.render(React.createElement(Harness)));
    };

    it('gates Convert on a non-shared credential only where the mode asks for a password', async () => {
        const needs = (await import('./ConnectionScreen') as Record<string, unknown>).modeConvertNeedsPassword as
            (protocol: string | undefined, providerId: string | undefined, password: string | undefined) => boolean;
        expect(typeof needs, 'modeConvertNeedsPassword export').toBe('function');
        expect(needs('dosya', 'dosya', '')).toBe(true);
        expect(needs('webdav', 'dosya-webdav', '')).toBe(true);
        expect(needs('s3', 'dosya-s3', '')).toBe(true);
        expect(needs('filelu', undefined, '')).toBe(true);
        expect(needs('dosya', 'dosya', 'dos_secret')).toBe(false);
        // Credential-free Convert stays available for shared groups, OAuth,
        // Proton (sign-in or external CLI) and the local MEGAcmd bridge.
        expect(needs('koofr', 'koofr', '')).toBe(false);
        expect(needs('opendrive', 'opendrive-webdav', '')).toBe(false);
        expect(needs('proton', undefined, '')).toBe(false);
        expect(needs('googledrive', undefined, '')).toBe(false);
        expect(needs('webdav', 'megacmd-webdav', '')).toBe(false);
        // SFTP asks for the password or for a private key.
        const sftpNeeds = needs as (...args: (string | undefined)[]) => boolean;
        expect(sftpNeeds('sftp', 'dosya-sftp', '')).toBe(true);
        expect(sftpNeeds('sftp', 'dosya-sftp', '', '/home/me/.ssh/id_ed25519')).toBe(false);
    });

    it('disables Convert for an empty Dosya S3 key, then converts with a supplied key', async () => {
        await renderProfileEdit({
            id: 'dosya-api', name: 'Dosya', protocol: 'dosya', providerId: 'dosya',
            host: 'api.dosya.dev', port: 443, username: 'api-key', password: 'fixture-password',
            options: { bucket: 'ws_1' },
        } as ServerProfile);
        await clickTab('S3');
        expect(convertButton().disabled).toBe(true);

        await typePassword('s3-secret-key');
        expect(convertButton().disabled).toBe(false);
        await act(async () => convertButton().click());
        await vi.waitFor(() => expect(onFormSaved).toHaveBeenCalled());
        expect(profiles).toHaveLength(1);
        expect(profiles[0].id).not.toBe('dosya-api');
        expect(profiles[0].protocol).toBe('s3');
        expect(profiles[0].hasStoredCredential).toBe(true);
    });

    const runConvertHandler = async (password: string, storeOk: boolean) => {
        const start = CONNECTION_SCREEN.indexOf('    const handleConvertMode = async () => {');
        const end = CONNECTION_SCREEN.indexOf('\n    const ', start + 1);
        expect(start).toBeGreaterThan(-1);
        const { code } = await transformWithOxc(CONNECTION_SCREEN.slice(start, end), 'convert-mode.ts');
        const rollback = vi.fn(async () => {});
        const original = { id: 'old', name: 'Original', protocol: 'dosya', providerId: 'dosya', host: 'api.dosya.dev', port: 443, username: 'api-key', password: 'old-key' };
        const events: Array<{ type: string; detail?: any }> = [];
        class Event { constructor(public type: string, public init?: { detail: unknown }) {} get detail() { return this.init?.detail; } }
        const ctx: Record<string, any> = {
            modeConvertNeedsPassword: (await import('./ConnectionScreen') as Record<string, unknown>).modeConvertNeedsPassword,
            protocol: 's3', editingProfileId: 'old', modeChanged: true,
            remotePathEscapesOverlay: false, overlaySaveBlocked: false,
            connectionParams: { server: 'https://api.dosya.dev/s3', username: '', password, options: {} },
            quickConnectDirs: { remoteDir: '', localDir: '' }, connectionName: 'Original',
            selectedProvider: undefined, selectedProviderId: 'dosya-s3', activeProviderId: 'dosya-s3',
            aeroCryptEnabled: false, customIconForSave: undefined, faviconForSave: undefined,
            persistModeCredentials: false, inModeGroup: true, originalEditMode: { protocol: 'dosya' },
            targetModeLabel: 'S3',
            readProfilesForSave: vi.fn(async () => ({ profiles: [original], userId: 1, revision: 'r1' })),
            persistProfilesForSave: vi.fn(async (list: ServerProfile[]) => list),
            tryStoreCredential: vi.fn(async () => storeOk),
            stashFilenApiKey: vi.fn(async () => false), migrateCryptCredentials: vi.fn(async () => ({})),
            aeroCryptOverlayFields: vi.fn(async () => ({})), normalizeMegaOptions: (v: unknown) => v,
            getDefaultPort: () => 443, syncPersistedModeCredentials: vi.fn(async () => true),
            deleteModeCredentials: vi.fn(), carryFavoriteServer: vi.fn(), carryServerGroups: vi.fn(),
            setSavedServersUpdate: vi.fn(), logActivity: vi.fn(), setGitHubAlert: vi.fn(),
            endEditSession: vi.fn(), setConnectionName: vi.fn(), setSaveConnection: vi.fn(),
            onConnectionParamsChange: vi.fn(), onQuickConnectDirsChange: vi.fn(), onFormSaved: vi.fn(),
            warnIfSavedByOtherAccount: vi.fn(), getProviderById: () => undefined,
            logger: { warn: vi.fn(), error: vi.fn() }, t: (key: string) => key,
            window: { dispatchEvent: vi.fn((e: Event) => { events.push({ type: e.type, detail: e.detail }); }) }, CustomEvent: Event,
            invoke: vi.fn(async () => undefined), console: { error: vi.fn() },
            createProfileCredentialJournal: () => ({ rollback, commit: vi.fn(), assertReady: vi.fn() }),
        };
        const fn = new Function(...Object.keys(ctx), `${code}\nreturn handleConvertMode;`)(...Object.values(ctx)) as () => Promise<void>;
        await fn();
        return { ctx, events, original, rollback };
    };

    it('handleConvertMode refuses an empty key on its own before reading or writing', async () => {
        const { ctx, events, rollback } = await runConvertHandler('', true);
        expect(ctx.readProfilesForSave).not.toHaveBeenCalled();
        expect(ctx.tryStoreCredential).not.toHaveBeenCalled();
        expect(ctx.persistProfilesForSave).not.toHaveBeenCalled();
        expect(events.filter(e => e.detail?.type === 'success')).toEqual([]);
        expect(ctx.setGitHubAlert).toHaveBeenCalled();
        expect(rollback).not.toHaveBeenCalled();
    });

    it('handleConvertMode stops and restores credentials when storing a non-empty password fails', async () => {
        const { ctx, events, rollback } = await runConvertHandler('s3-secret-key', false);
        expect(rollback).toHaveBeenCalledOnce();
        expect(ctx.tryStoreCredential).toHaveBeenCalledOnce();
        expect(ctx.setGitHubAlert).toHaveBeenCalledWith(expect.objectContaining({ title: 'toast.saveFailed', type: 'error' }));
        expect(ctx.persistProfilesForSave).not.toHaveBeenCalled();
        expect(ctx.syncPersistedModeCredentials).not.toHaveBeenCalled();
        expect(ctx.deleteModeCredentials).not.toHaveBeenCalled();
        expect(ctx.carryFavoriteServer).not.toHaveBeenCalled();
        expect(ctx.endEditSession).not.toHaveBeenCalled();
        expect(events.filter(e => e.detail?.type === 'success')).toEqual([]);
    });

    it('keeps Convert enabled on a shared-credential mode switch', async () => {
        const needs = (await import('./ConnectionScreen') as Record<string, unknown>).modeConvertNeedsPassword as
            (protocol: string | undefined, providerId: string | undefined, password: string | undefined) => boolean;
        expect(needs('koofr', undefined, '')).toBe(false);
        await renderProfileEdit({
            id: 'koofr-api', name: 'Koofr', protocol: 'koofr', providerId: 'koofr',
            host: 'app.koofr.net', port: 443, username: 'me@example.com', password: 'fixture-password',
            options: {},
        } as ServerProfile);
        await clickTab('WebDAV');
        expect(convertButton().disabled).toBe(false);
    });

    it('builds the Dosya WebDAV address with its workspace on mode switch', async () => {
        await renderProfileEdit({
            id: 'dosya-api', name: 'Dosya', protocol: 'dosya', providerId: 'dosya',
            host: 'api.dosya.dev', port: 443, username: 'api-key', password: 'fixture-password',
            options: { bucket: 'ws_team' },
        } as ServerProfile);
        await clickTab('WebDAV');
        const urlInput = [...container.querySelectorAll<HTMLInputElement>('input[type="url"], input[type="text"]')]
            .find(i => i.value.startsWith('https://api.dosya.dev/webdav'));
        expect(urlInput?.value).toBe('https://api.dosya.dev/webdav/ws_team/All/');

        // Back to S3: the workspace is read from the WebDAV URL into the bucket.
        await clickTab('S3');
        expect([...container.querySelectorAll<HTMLInputElement>('input')].some(i => i.value === 'ws_team')).toBe(true);
    });

    const dosyaWebdav = (host: string, initialPath: string, options: ServerProfile['options']) => ({
        id: 'dosya-dav', name: 'Dosya', protocol: 'webdav', providerId: 'dosya-webdav',
        host, port: 443, username: 'me@example.com', password: 'fixture-password', initialPath, options,
    } as ServerProfile);
    const inputValues = () => [...container.querySelectorAll<HTMLInputElement>('input')].map(i => i.value);

    it.each(['S3', 'provider.modes.nativeApi'])('carries the workspace of a Dosya WebDAV profile imported from rclone to %s', async (mode) => {
        await renderProfileEdit(dosyaWebdav('api.dosya.dev', '', { basePath: '/webdav/ws_1/All/', webdavScheme: 'https' }));
        await clickTab(mode);
        expect(inputValues(), 'the imported profile lost its workspace').toContain('ws_1');
    });

    it.each([
        ['https://api.dosya.dev/webdav/Main/All/', '', {}],
        ['https://api.dosya.dev/webdav/ws_1/other/', '', {}],
        ['https://api.dosya.dev/webdav/', '/ws_1/All', {}],
        ['api.dosya.dev', '', { basePath: '/webdav/Main/All/', webdavScheme: 'https' }],
    ])('stops the switch from %s in "%s", which gives no workspace id', async (host, start, options) => {
        await renderProfileEdit(dosyaWebdav(host, start, options as ServerProfile['options']));
        for (const mode of ['S3', 'provider.modes.nativeApi']) {
            await clickTab(mode);
            expect(document.body.textContent, `${mode}: the switch was not refused`).toContain('toast.missingFields');
            expect(document.body.textContent).toContain('https://api.dosya.dev/webdav/connection.forms.dosyaWorkspacePlaceholder/All/');
            expect(inputValues(), `${mode}: the form left WebDAV`).toContain(host);
        }
    });

    it('leaves a Dosya WebDAV address without a workspace to the user', async () => {
        await renderProfileEdit(dosyaWebdav('https://api.dosya.dev/webdav/', '', {}));
        await clickTab('S3');
        expect(inputValues()).not.toContain('https://api.dosya.dev/webdav/');
        expect(document.body.textContent).not.toContain('toast.missingFields');
    });
});
