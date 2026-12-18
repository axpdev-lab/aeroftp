// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ExternalUrlConfirm, externalUrlTransportInsecure, type ExternalUrlConfirmAnswer } from './ExternalUrlConfirm';
import type { OpenRequest } from '../types';
import s3Cases from '../utils/externalS3LaunchRequests.fixture.json';
import { launchS3Location } from '../utils/launchUrlProfile';

const invoke = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('../i18n', () => ({
    useTranslation: () => (key: string, params?: Record<string, string>) =>
        params ? `${key} ${JSON.stringify(params)}` : key,
}));
vi.mock('../utils/serverProfileStore', () => ({ PROFILES_CHANGED_EVENT: 'aeroftp-profiles-changed' }));

let root: Root;
let host: HTMLDivElement;

beforeEach(() => {
    (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
    invoke.mockReset();
    host = document.createElement('div');
    document.body.append(host);
    root = createRoot(host);
});
afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
});

const sftpRequest = (extra: Partial<OpenRequest> = {}): OpenRequest => ({
    kind: 'remoteUrl', path: 'sftp://alice@example.com:2222/reports', folder: '/reports', name: '',
    isDir: true, protocol: 'sftp', server: 'example.com', port: 2222, username: 'alice',
    password: 'secret-pw', initialPath: '/reports', origin: 'urlHandler', ...extra,
});

const render = async (props: Partial<Parameters<typeof ExternalUrlConfirm>[0]> = {}) => {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();
    const request = props.request ?? sftpRequest();
    await act(async () => root.render(createElement(ExternalUrlConfirm, {
        request, matchedProfileName: null, matchedProfileId: null, onConfirm, onCancel, ...props,
    })));
    return { onConfirm, onCancel, request };
};

const buttonByText = (text: string) =>
    Array.from(host.querySelectorAll('button')).find(b => b.textContent === text);
const key = (el: Element | Window, k: string) => {
    let event: KeyboardEvent | null = null;
    act(() => {
        event = new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true });
        (el as Window).dispatchEvent(event);
    });
    return event!;
};
const passwordInput = () => host.querySelector<HTMLInputElement>('#external-url-password');
const accessKeyInput = () => host.querySelector<HTMLInputElement>('#external-url-access-key-id');
const setInputValue = (input: HTMLInputElement, value: string) => {
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')!.set!;
    act(() => {
        setter.call(input, value);
        input.dispatchEvent(new Event('input', { bubbles: true }));
    });
};
const clickOpen = async () => { await act(async () => { buttonByText('common.open')!.click(); }); };
const lastAnswer = (onConfirm: ReturnType<typeof vi.fn>): ExternalUrlConfirmAnswer =>
    onConfirm.mock.calls[onConfirm.mock.calls.length - 1][0] as ExternalUrlConfirmAnswer;

describe('ExternalUrlConfirm', () => {
    it('shows the readonly destination of a matched profile: protocol, host, port, path, user, bucket, endpoint, no credential input', async () => {
        await render({
            matchedProfileName: 'Production', matchedProfileId: 'srv_1',
            request: {
                kind: 'remoteUrl', path: 's3://AKIAEXAMPLE@minio.local:9000/data', folder: '/data', name: '',
                isDir: true, protocol: 's3', server: 'minio.local', port: 9000, username: 'AKIAEXAMPLE',
                initialPath: '/data', options: { bucket: 'data', endpoint: 'https://minio.local:9000' }, origin: 'urlHandler',
            },
        });
        const text = host.textContent || '';
        for (const expected of ['connection.protocol', 's3', 'settings.host', 'minio.local', 'connection.port', '9000', 'common.path', '/data', 'connection.username', 'AKIAEXAMPLE', 'settings.bucket', 'data', 'connection.endpointUrl', 'https://minio.local:9000']) {
            expect(text).toContain(expected);
        }
        // A matched profile supplies its secret from the vault: no editable
        // field, no save option.
        expect(host.querySelectorAll('input')).toHaveLength(0);
        expect(text).toContain('urlHandlers.saved');
        expect(text).toContain('Production');
    });

    it('fills the protocol default port when the link names none', async () => {
        const { request } = await render();
        await act(async () => root.render(createElement(ExternalUrlConfirm, {
            request: { ...request, port: undefined }, matchedProfileName: null, matchedProfileId: null,
            onConfirm: () => {}, onCancel: () => {},
        })));
        // sftp's manifest default, not the link's 2222.
        expect(host.textContent).toContain('22');
        expect(host.textContent).not.toContain('2222');
    });

    it('warns on an insecure transport and stays quiet on an encrypted one', async () => {
        const cases: Array<[OpenRequest, boolean]> = [
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 's3', server: 'minio.local', options: { endpoint: 'http://minio.local:9000' } }, true],
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'webdav', server: 'dav.local', options: { webdavScheme: 'http' } }, true],
            // A plain webdav:// link pins no HTTPS: warn.
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'webdav', server: 'dav.local' }, true],
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'ftp', server: 'f.local' }, true],
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'ftp', server: 'f.local', options: { tlsMode: 'none' } }, true],
            // ftpes:// arrives as ftp with explicit TLS: no warning.
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'ftp', server: 'f.local', options: { tlsMode: 'explicit' } }, false],
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'ftp', server: 'f.local', options: { tlsMode: 'implicit' } }, false],
            // ftps is implicit TLS by the manifest default.
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'ftps', server: 'f.local' }, false],
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'ftps', server: 'f.local', options: { tlsMode: 'none' } }, true],
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'webdav', server: 'd.local', options: { webdavScheme: 'https' } }, false],
            [{ kind: 'remoteUrl', path: '', folder: '/', name: '', isDir: true, protocol: 'sftp', server: 's.local' }, false],
        ];
        for (const [req, expected] of cases) {
            expect(externalUrlTransportInsecure(req)).toBe(expected);
        }
        await render({ request: cases[0][0] });
        expect(host.textContent).toContain('urlHandlers.insecure');
        await render({ request: cases[cases.length - 1][0] });
        expect(host.textContent).not.toContain('urlHandlers.insecure');
    });

    it('confirming a matched profile answers its confirmed id and no credentials', async () => {
        const { onConfirm } = await render({ matchedProfileName: 'Production', matchedProfileId: 'srv_1' });
        expect(host.textContent).not.toContain('common.password');
        expect(host.textContent).not.toContain('secret-pw');
        await clickOpen();
        expect(onConfirm).toHaveBeenCalledTimes(1);
        expect(lastAnswer(onConfirm)).toEqual({ profileId: 'srv_1', profileStart: null, folder: '/reports', entry: null, s3SigningRegion: null, profileEndpoint: null, password: '', username: 'alice' });
    });

    // #1534: without a trailing slash the last segment may be a folder: the
    // dialog shows the whole path, the connect opens its parent, and the
    // answer carries the segment the launch enters or selects there.
    it('a link path without a trailing slash shows the whole path and answers its last segment', async () => {
        const { onConfirm } = await render({
            request: sftpRequest({ path: 'sftp://alice@example.com:2222/usr/local/nagios/etc', folder: '/usr/local/nagios', name: 'etc', isDir: false, initialPath: '/usr/local/nagios' }),
            matchedProfileName: 'Production', matchedProfileId: 'srv_1',
        });
        expect(host.textContent).toContain('/usr/local/nagios/etc');
        await clickOpen();
        expect(lastAnswer(onConfirm)).toEqual({ profileId: 'srv_1', profileStart: null, folder: '/usr/local/nagios', entry: 'etc', s3SigningRegion: null, profileEndpoint: null, password: '', username: 'alice' });
    });

    // Review 6404800188 (architecture): a fresh connect fills `{username}`
    // in its start folder. The dialog shows and answers that same folder, so
    // an open tab and a fresh connect open the one the user confirmed.
    it('shows and answers a link folder with its {username} filled as the connect fills it', async () => {
        const { onConfirm } = await render({
            request: sftpRequest({ path: 'sftp://alice@example.com:2222/home/{username}/etc', folder: '/home/{username}', name: 'etc', isDir: false, initialPath: '/home/{username}' }),
            matchedProfileName: 'Production', matchedProfileId: 'srv_1',
        });
        expect(host.textContent).toContain('/home/alice/etc');
        expect(host.textContent).not.toContain('{username}');
        await clickOpen();
        expect(lastAnswer(onConfirm)).toMatchObject({ folder: '/home/alice', entry: 'etc', username: 'alice' });
    });

    // Review r4973851207: a user name that writes `{username}` back is filled
    // once; the dialog shows and answers the folder both launch paths open.
    it('shows and answers a nested {username} folder filled once', async () => {
        const { onConfirm } = await render({
            request: sftpRequest({ path: 'sftp://user@example.com/%7B%7Busername%7Dname%7D/etc', username: 'user', folder: '/{{username}name}', name: 'etc', isDir: false, initialPath: '/{{username}name}' }),
            matchedProfileName: 'Production', matchedProfileId: 'srv_1',
        });
        expect(host.textContent).toContain('/{username}/etc');
        await clickOpen();
        expect(lastAnswer(onConfirm)).toMatchObject({ folder: '/{username}', entry: 'etc', username: 'user' });
    });

    it('a link that names no folder shows the matched profile start folder and answers it', async () => {
        const { onConfirm } = await render({
            request: { ...sftpRequest(), initialPath: undefined },
            matchedProfileName: 'Production', matchedProfileId: 'srv_1', matchedProfileStart: '/srv/www',
        });
        expect(host.textContent).toContain('/srv/www');
        await clickOpen();
        expect(lastAnswer(onConfirm)).toEqual({ profileId: 'srv_1', profileStart: '/srv/www', folder: '/srv/www', entry: null, s3SigningRegion: null, profileEndpoint: null, password: '', username: 'alice' });
    });

    it('an unmatched link gets a real controlled masked password input; the carried secret never reaches the DOM', async () => {
        const { onConfirm } = await render();
        const input = passwordInput();
        expect(input).toBeTruthy();
        expect(input!.type).toBe('password');
        // Starts empty: the link's own password is never shown or hinted at.
        expect(input!.value).toBe('');
        expect(host.textContent).not.toContain('secret-pw');
        expect(host.innerHTML).not.toContain('secret-pw');
        setInputValue(input!, 'hunter2');
        expect(input!.value).toBe('hunter2');
        await clickOpen();
        expect(lastAnswer(onConfirm)).toEqual({ profileId: null, profileStart: null, folder: '/reports', entry: null, s3SigningRegion: null, profileEndpoint: null, password: 'hunter2', username: 'alice' });
    });

    it('a blank password field answers no password, never one the payload carries', async () => {
        // An external link's password is dropped in Rust; a payload that
        // still carries one is not trusted as a fallback.
        const { onConfirm } = await render();
        expect(passwordInput()!.value).toBe('');
        await clickOpen();
        const answered = lastAnswer(onConfirm);
        expect(answered.profileId).toBeNull();
        expect(answered.password).toBe('');
        expect(host.innerHTML).not.toContain('secret-pw');
    });

    it('S3 without a supplied access key ID also gets an access key input, answered as the username', async () => {
        const { onConfirm } = await render({
            request: sftpRequest({
                protocol: 's3', server: 's3.amazonaws.com', port: undefined, username: undefined,
                path: 's3://s3.amazonaws.com/data', options: { bucket: 'data' },
            }),
        });
        const keyInput = accessKeyInput();
        expect(keyInput).toBeTruthy();
        expect(keyInput!.type).toBe('text');
        expect(passwordInput()).toBeTruthy();
        setInputValue(keyInput!, 'AKIA-TYPED');
        setInputValue(passwordInput()!, 's3-secret');
        await clickOpen();
        expect(lastAnswer(onConfirm)).toMatchObject({ profileId: null, profileStart: null, password: 's3-secret', username: 'AKIA-TYPED' });
    });

    it('S3 with a supplied access key ID shows only the password input and answers the link username', async () => {
        const { onConfirm } = await render({
            request: sftpRequest({
                protocol: 's3', server: 's3.amazonaws.com', port: undefined, username: 'AKIAEXAMPLE',
                path: 's3://AKIAEXAMPLE@s3.amazonaws.com/data', options: { bucket: 'data' },
            }),
        });
        expect(accessKeyInput()).toBeNull();
        expect(passwordInput()).toBeTruthy();
        expect(host.textContent).toContain('AKIAEXAMPLE');
        await clickOpen();
        expect(lastAnswer(onConfirm).username).toBe('AKIAEXAMPLE');
    });

    it('focuses Cancel by default, never the Open button', async () => {
        await render();
        const cancel = buttonByText('common.cancel');
        expect(cancel).toBeTruthy();
        expect(document.activeElement).toBe(cancel);
        expect(document.activeElement).not.toBe(buttonByText('common.open'));
    });

    it('keeps Tab inside the modal dialog: Tab from Open wraps to the first control, Shift+Tab from it wraps to Open', async () => {
        await render();
        const panel = host.querySelector<HTMLElement>('[data-external-url-panel]')!;
        const close = host.querySelector<HTMLButtonElement>('button[aria-label="common.close"]')!;
        const open = buttonByText('common.open')!;
        // Cancel keeps the initial focus with the trap in place.
        expect(document.activeElement).toBe(buttonByText('common.cancel'));
        act(() => { open.focus(); });
        const tab = new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true });
        act(() => { open.dispatchEvent(tab); });
        expect(tab.defaultPrevented).toBe(true);
        expect(document.activeElement).toBe(close);
        const shiftTab = new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true });
        act(() => { close.dispatchEvent(shiftTab); });
        expect(shiftTab.defaultPrevented).toBe(true);
        expect(document.activeElement).toBe(open);
        expect(panel.contains(document.activeElement)).toBe(true);
    });

    it('returns focus to the opener when the dialog closes', async () => {
        const opener = document.createElement('button');
        document.body.append(opener);
        opener.focus();
        await render();
        expect(document.activeElement).toBe(buttonByText('common.cancel'));
        await act(async () => root.render(createElement('div')));
        expect(document.activeElement).toBe(opener);
        opener.remove();
    });

    it('bounds the panel to the viewport: a long destination scrolls in its own section, Cancel and Open stay reachable', async () => {
        const longPath = '/' + Array.from({ length: 400 }, (_, i) => `very-long-folder-name-${i}`).join('/');
        await render({ request: sftpRequest({ protocol: 'ftp', initialPath: longPath, path: `ftp://alice@example.com${longPath}` }) });
        const panel = host.querySelector<HTMLElement>('[data-external-url-panel]')!;
        const destination = host.querySelector<HTMLElement>('[data-external-url-destination]')!;
        const actions = host.querySelector<HTMLElement>('[data-external-url-actions]')!;
        const cancel = buttonByText('common.cancel')!;
        const open = buttonByText('common.open')!;
        // jsdom computes no layout, so the property is pinned on the box
        // model that produces it: a flex column bounded to exactly 80vh
        // (the only max-height class) whose destination section is the one
        // that shrinks and scrolls. The measured proof in Chromium, with the
        // compiled CSS, is `npm run proof:url-confirm-layout`.
        expect(panel.className.split(/\s+/).filter(c => c.startsWith('max-h-'))).toEqual(['max-h-[80vh]']);
        expect(panel.className.split(/\s+/)).toEqual(expect.arrayContaining(['flex', 'flex-col']));
        expect(destination.textContent).toContain(longPath);
        expect(destination.className.split(/\s+/)).toEqual(expect.arrayContaining(['flex-1', 'min-h-0', 'overflow-y-auto']));
        // The footer is a non-shrinking sibling of the scrolling section,
        // never inside it, and it holds both actions.
        expect(actions.parentElement).toBe(panel);
        expect(actions.className.split(/\s+/)).toContain('shrink-0');
        expect(destination.contains(actions)).toBe(false);
        expect(actions.contains(cancel) && actions.contains(open)).toBe(true);
        // The cleartext warning and the password input stay outside the
        // scrolling section too.
        expect(destination.textContent).not.toContain('urlHandlers.insecure');
        expect(host.textContent).toContain('urlHandlers.insecure');
        expect(destination.contains(passwordInput())).toBe(false);
        // Both actions are reachable from the keyboard and still answer.
        expect(cancel.disabled || open.disabled).toBe(false);
        act(() => { open.focus(); });
        expect(document.activeElement).toBe(open);
    });

    it('the destination is a focusable region named by the dialog title, so the keyboard can scroll it', async () => {
        await render();
        const destination = host.querySelector<HTMLElement>('[data-external-url-destination]')!;
        expect(destination.tabIndex).toBe(0);
        expect(destination.getAttribute('tabindex')).toBe('0');
        expect(destination.getAttribute('role')).toBe('region');
        const labelledBy = destination.getAttribute('aria-labelledby')!;
        expect(document.getElementById(labelledBy)?.textContent).toBe('urlHandlers.confirm');
        act(() => { destination.focus(); });
        expect(document.activeElement).toBe(destination);
        // The measured keyboard scroll (PageDown / End) in a real browser is
        // `npm run proof:url-confirm-layout`.
    });

    it('Escape cancels, the X cancels, Cancel cancels, Open confirms', async () => {
        const { onConfirm, onCancel } = await render();
        key(window, 'Escape');
        expect(onCancel).toHaveBeenCalledTimes(1);
        expect(onConfirm).not.toHaveBeenCalled();
        await clickOpen();
        expect(onConfirm).toHaveBeenCalledTimes(1);
        await act(async () => { (host.querySelector('button[aria-label="common.close"]') as HTMLButtonElement).click(); });
        expect(onCancel).toHaveBeenCalledTimes(2);
    });

    it('an account change while the dialog is open cancels it', async () => {
        const { onCancel, onConfirm } = await render();
        act(() => {
            window.dispatchEvent(new CustomEvent('aeroftp-profiles-changed', { detail: { accountChanged: true } }));
        });
        expect(onCancel).toHaveBeenCalledTimes(1);
        expect(onConfirm).not.toHaveBeenCalled();
        act(() => {
            window.dispatchEvent(new CustomEvent('aeroftp-profiles-changed', { detail: { accountChanged: false } }));
        });
        expect(onCancel).toHaveBeenCalledTimes(1);
    });

    it('Enter inside an input never submits the dialog', async () => {
        const { onConfirm } = await render();
        const dialog = host.querySelector('[role="dialog"]')!;
        const stray = document.createElement('input');
        dialog.appendChild(stray);
        const event = key(stray, 'Enter');
        expect(event.defaultPrevented).toBe(true);
        expect(onConfirm).not.toHaveBeenCalled();
        stray.remove();
    });

    describe('S3 region', () => {
        const s3Request = (url: string): OpenRequest => {
            const found = (s3Cases as Array<{ url: string; request: OpenRequest }>).find(c => c.url === url);
            if (!found) throw new Error(`no fixture case for ${url}`);
            return found.request;
        };
        const rowValue = (label: string) => {
            const dt = Array.from(host.querySelectorAll('dt')).find(d => d.textContent === label);
            return dt?.nextElementSibling?.textContent ?? null;
        };
        const conflictFlag = () => host.querySelector('[data-external-url-region-conflict]');

        it('flags a host whose region contradicts the stated one and shows the region the connect signs with', async () => {
            const { onConfirm } = await render({ request: s3Request('s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1&region=eu-central-1') });
            expect(rowValue('settings.host')).toBe('s3.eu-west-1.amazonaws.com');
            expect(rowValue('settings.region')).toBe('eu-central-1');
            expect(conflictFlag()?.textContent).toBe('urlHandlers.regionConflict {"hostRegion":"eu-west-1","region":"eu-central-1"}');
            // The flag opens the scrolling destination: shown first, and a long
            // region scrolls with the rest instead of pushing the action row away.
            expect(host.querySelector('[data-external-url-destination]')!.firstElementChild).toBe(conflictFlag());
            await clickOpen();
            expect(lastAnswer(onConfirm)).toMatchObject({ s3SigningRegion: 'eu-central-1' });
        });

        it.each([
            ['a region that agrees with the host', 's3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1&region=eu-west-1', 'eu-west-1'],
            ['a regional host with no stated region', 's3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1', 'eu-west-1'],
            ['the global host with a stated region', 's3://KEY@s3.amazonaws.com/?bucket=b1&region=eu-central-1', 'eu-central-1'],
            ['a regional Wasabi host', 's3://KEY@s3.eu-central-2.wasabisys.com/?bucket=b1', 'eu-central-2'],
        ])('%s shows its region and no flag', async (_label, url, region) => {
            await render({ request: s3Request(url) });
            expect(rowValue('settings.region')).toBe(region);
            expect(conflictFlag()).toBeNull();
        });

        it('shows the endpoint a matched profile supplies for a link that names none, and answers it', async () => {
            // `s3://KEY@alpha/?bucket=b1` matches a profile on host alpha whose
            // endpoint is beta: the connection goes to beta, so beta is shown.
            const s3Link = (options: Record<string, string>): OpenRequest => ({
                kind: 'remoteUrl', path: 's3://KEY@alpha/', folder: '/', name: '', isDir: true,
                protocol: 's3', server: 'alpha', username: 'KEY', options, origin: 'urlHandler',
            } as OpenRequest);
            const request = s3Link({ bucket: 'b1' });
            const { onConfirm } = await render({
                request, matchedProfileName: 'Alpha', matchedProfileId: 'p-alpha',
                matchedProfileEndpoint: 'https://beta.example.com',
            });
            expect(rowValue('settings.host')).toBe('alpha');
            expect(rowValue('connection.endpointUrl')).toBe('https://beta.example.com');
            await clickOpen();
            expect(lastAnswer(onConfirm)).toMatchObject({ profileId: 'p-alpha', profileEndpoint: 'https://beta.example.com' });
            // A link that names its own endpoint shows that one, never the profile's.
            await act(async () => root.render(createElement('div')));
            await render({
                request: s3Link({ bucket: 'b1', endpoint: 'https://gamma.example.com' }),
                matchedProfileName: 'Alpha', matchedProfileId: 'p-alpha', matchedProfileEndpoint: 'https://beta.example.com',
            });
            expect(rowValue('connection.endpointUrl')).toBe('https://gamma.example.com');
        });

        it('shows the region the caller resolved over the matched profile, not the link alone', async () => {
            // A global-host link that states no region: the matched profile's
            // own region is the one the connect signs with.
            const global = s3Request('s3://KEY@s3.amazonaws.com/?bucket=b1&region=eu-central-1');
            const request = { ...global, options: { bucket: 'b1' } };
            const profile = { providerId: 'amazon-s3', options: { bucket: 'b1', region: 'eu-north-1' } };
            const resolved = launchS3Location(request, profile).signingRegion;
            expect(resolved).toBe('eu-north-1');
            await render({ request, matchedProfileName: 'AWS', matchedProfileId: 'aws', s3SigningRegion: resolved });
            expect(rowValue('settings.region')).toBe('eu-north-1');
            await act(async () => root.render(createElement('div')));
            await render({ request });
            expect(rowValue('settings.region')).toBe('us-east-1');
        });

        it('shows no region row for a protocol other than S3', async () => {
            await render();
            expect(rowValue('settings.region')).toBeNull();
            expect(conflictFlag()).toBeNull();
        });
    });

    it('never calls a backend command: the shown request is never re-parsed, nothing is saved', async () => {
        await render();
        await clickOpen();
        expect(invoke).not.toHaveBeenCalled();
    });
});
