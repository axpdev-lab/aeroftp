// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/** What the status bar, the server cards and the connection form say of the
 *  encryption, for every case of the shared rule. */
import { act, createElement as h, type ComponentProps } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { transformWithOxc } from 'vite';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import app from '../App.tsx?raw';
import type { ServerProfile } from '../types';
import { connectionSecurity } from '../utils/connectionSecurity';
import { CONNECTION_SECURITY_CASES } from '../utils/connectionSecurityCases';
import { ServerBadges } from './IntroHub/ServerCard';
import { ProtocolSelector } from './ProtocolSelector';
import { StatusBar } from './StatusBar';

vi.mock('@tauri-apps/api/core', () => ({ invoke: async () => undefined }));
vi.mock('../i18n', () => {
    const t = (key: string, params?: Record<string, string>) => (params?.protocol ? `${key} ${params.protocol}` : key);
    return { useTranslation: () => t, useI18n: () => ({ t, language: 'en' }) };
});
vi.mock('./AeroShareStatusButton', () => ({ AeroShareStatusButton: () => null }));

let root: Root; let host: HTMLDivElement;
beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
    host = document.createElement('div'); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); vi.unstubAllGlobals(); });

const render = (node: ReturnType<typeof h>) => act(async () => root.render(node));
/** The security icons drawn, by their lucide name. */
const icons = () => [...host.querySelectorAll('svg')].flatMap(svg => /lucide-(lock-open|triangle-alert|shield-alert|shield-check)\b/.exec(svg.getAttribute('class') ?? '')?.[1] ?? []);
const titles = () => [...host.querySelectorAll('[title]')].map(e => e.getAttribute('title') ?? '');

// The prop as App passes it, evaluated: the bar must get the live connection.
const from = app.indexOf('security={') + 'security={'.length;
const { code } = await transformWithOxc(`const result = ${app.slice(from, app.indexOf('}\n', from))};`, 'security-prop.ts');
const securityProp = (liveConnectionParams: unknown, isConnected = true, overlayVaultLit = false, overlayInScope = overlayVaultLit) =>
    new Function('isConnected', 'liveConnectionParams', 'overlayVaultLit', 'overlayInScope', 'connectionSecurity', `${code}\nreturn result;`)(isConnected, liveConnectionParams, overlayVaultLit, overlayInScope, connectionSecurity);

describe('the status bar', () => {
    const bar = (security: unknown) => render(h(StatusBar, { isConnected: true, security } as unknown as ComponentProps<typeof StatusBar>));

    it.each(CONNECTION_SECURITY_CASES)('$name', async ({ source, says, icon }) => {
        await bar(securityProp(source));
        const named = titles().filter(title => title.startsWith('statusBar.secureConnectionTitle'));
        const warns = says === 'warning' || says === 'insecure';
        const encrypted = says && says !== 'local' && !warns;
        expect(named).toEqual(encrypted ? [`statusBar.secureConnectionTitle ${says}`] : []);
        const alerts = host.querySelectorAll('.bg-red-100, .bg-amber-100');
        expect(alerts.length).toBe(warns ? 1 : 0);
        if (warns) {
            expect(alerts[0].className).toContain(says === 'insecure' ? 'bg-red-100' : 'bg-amber-100');
            expect(alerts[0].getAttribute('aria-label')).toBe(alerts[0].getAttribute('title'));
        }
        expect(icons()).toEqual(icon ? [icon] : []);
    });

    it('advises an overlay until one is on', async () => {
        const blomp = { protocol: 'swift', providerId: 'blomp', server: 'https://authenticate.blomp.com' };
        await bar(securityProp(blomp));
        expect(titles()).toContain('statusBar.filesInClear');
        await bar(securityProp(blomp, true, true));
        expect(titles()).toContain('settings.importSecurityCleartextStorage');
        expect(titles()).not.toContain('statusBar.filesInClear');
        // Outside the folder of the overlay the files are in clear again.
        await bar(securityProp(blomp, true, true, false));
        expect(titles()).toContain('statusBar.filesInClear');
    });

    it('claims nothing before a connection', () => {
        expect(securityProp({ protocol: 'swift', server: 'https://keystone.example.test' }, false)).toBeUndefined();
    });
});

describe('the shield on a server card', () => {
    const shield = async (extra: Partial<ServerProfile>) => {
        await render(h(ServerBadges, { server: { id: 'f', name: 'F', host: 'x.example.test', port: 21, username: 'u', ...extra } as ServerProfile }));
        return titles().filter(title => /^(statusBar|protocol)\./.test(title));
    };
    it('names TLS and SSH only where they are enforced', async () => {
        expect(await shield({ protocol: 'ftp' })).toEqual(['statusBar.secureConnectionTitle TLS']);
        expect(icons()).toEqual(['shield-check']);
        expect(await shield({ protocol: 'sftp' })).toEqual(['statusBar.secureConnectionTitle SSH']);
        expect(await shield({ protocol: 'ftp', options: { tlsMode: 'explicit_if_available' } })).toEqual(['protocol.encryptionExplicitIfAvailable']);
        expect(await shield({ protocol: 'ftps', options: { verifyCert: false } })).toEqual(['statusBar.insecureConnectionTitle']);
        expect(icons()).toEqual(['shield-alert']);
        expect(host.querySelector('[role="img"]')?.getAttribute('aria-label')).toBe('statusBar.insecureConnectionTitle');
        // A profile saved before the protocol was written is an FTP one.
        expect(await shield({ protocol: undefined })).toEqual(['statusBar.secureConnectionTitle TLS']);
        expect(await shield({ protocol: undefined, options: { verifyCert: false } })).toEqual(['statusBar.insecureConnectionTitle']);
    });
    it.each(CONNECTION_SECURITY_CASES)('warns as the status bar does: $name', async ({ source, says, icon }) => {
        await render(h(ServerBadges, { server: { id: 'f', name: 'F', host: source.server ?? '', port: 0, username: 'u', ...source } as unknown as ServerProfile }));
        const warns = says === 'warning' || says === 'insecure';
        // The green shield stays on the cards that name FTP or SSH.
        expect(icons().filter(name => name !== 'shield-check')).toEqual(warns && icon ? [icon] : []);
        const badge = host.querySelector('[role="img"]');
        expect(badge?.className.includes('bg-red-100') ?? false).toBe(says === 'insecure');
    });
    it('advises an overlay until the profile has one', async () => {
        const blomp = { protocol: 'swift', providerId: 'blomp', host: 'https://authenticate.blomp.com' } as const;
        expect(await shield(blomp)).toContain('statusBar.filesInClear');
        const overlay = (aeroCryptOverlay: object) => ({ ...blomp, aeroCryptOverlay } as Partial<ServerProfile>);
        expect(await shield(overlay({ enabled: false, kind: 'aerocrypt' }))).toContain('statusBar.filesInClear');
        // The badge of the overlay takes the place of the one of the transport.
        expect(await shield(overlay({ enabled: true, kind: 'aerocrypt' }))).toEqual([]);
        expect(host.textContent).toContain('introHub.cryptBadge.aerocrypt');
    });
    it('puts no shield on an encrypted server of another protocol', async () => {
        expect(await shield({ protocol: 'webdav', host: 'https://dav.example.test' })).toEqual([]);
        expect(await shield({ protocol: 's3', host: 's3.amazonaws.com', port: 443 })).toEqual([]);
    });
});

describe('a server card whose password crosses in clear', () => {
    it.each(['ftp', 'ftps'] as const)('shows it in red for %s without TLS', async protocol => {
        const card = (host: string) => render(h(ServerBadges, { server: { id: 'f', name: 'F', host, port: 21, username: 'u', protocol, options: { tlsMode: 'none' } } as ServerProfile }));
        await card('ftp.example.test');
        const badge = host.querySelector('[role="img"]');
        expect(badge?.getAttribute('aria-label')).toBe('statusBar.insecureConnectionUnencrypted');
        expect(badge?.className).toContain('bg-red-100');
        expect(icons()).toEqual(['lock-open']);
        await card('127.0.0.1');
        expect(icons()).toEqual([]);
    });
});

describe('the badge of the connection form', () => {
    const badge = async (value: 'webdav' | 'ftp' | 's3', transportInsecure: boolean) => {
        await render(h(ProtocolSelector, { value, onChange: () => undefined, transportInsecure }));
        return [...host.querySelectorAll('span.rounded-full')].map(e => e.textContent);
    };
    it('drops TLS from a connection that is not encrypted', async () => {
        expect(await badge('webdav', false)).toEqual(['TLS']);
        expect(await badge('webdav', true)).toEqual([]);
        expect(await badge('ftp', true)).toEqual([]);
        // HMAC names how S3 signs, and stays true over plain HTTP.
        expect(await badge('s3', true)).toEqual(['HMAC']);
    });
});
