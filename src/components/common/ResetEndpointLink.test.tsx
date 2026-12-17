// @vitest-environment jsdom
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import React, { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { getProviderById } from '../../providers';
import type { ProviderConfig } from '../../providers/types';
import type { EndpointDefault } from '../../providers/presetEndpoint';
import { ResetEndpointLink } from './ResetEndpointLink';

vi.mock('../../i18n', () => ({
    useTranslation: () => (key: string) => key,
    translate: (key: string) => key,
    useI18n: () => ({ t: (key: string) => key, language: 'en' }),
}));

// The same wiring the WebDAV Advanced block uses: an endpoint input whose
// state lives in connectionParams, plus the reset link.
function Harness({ providerId, initialServer, username = 'alice', blankShowsDefault = false }: { providerId: string; initialServer: string; username?: string; blankShowsDefault?: boolean }) {
    const provider = getProviderById(providerId);
    const [params, setParams] = useState({ server: initialServer, port: 443, username });
    return (
        <div>
            <input
                aria-label="endpoint"
                value={params.server}
                onChange={(e) => setParams({ ...params, server: e.target.value })}
            />
            <ResetEndpointLink
                provider={provider}
                params={params}
                fallbackPort={443}
                blankShowsDefault={blankShowsDefault}
                onReset={(def: EndpointDefault) => setParams({ ...params, server: def.server, port: def.port ?? 443 })}
            />
        </div>
    );
}

describe('ResetEndpointLink', () => {
    let container: HTMLDivElement;
    let root: Root;

    beforeEach(() => {
        container = document.createElement('div');
        document.body.appendChild(container);
        root = createRoot(container);
    });

    afterEach(() => {
        act(() => root.unmount());
        container.remove();
    });

    const render = async (ui: React.ReactElement) => {
        await act(async () => {
            root.render(ui);
        });
    };

    const link = () => container.querySelector('button');
    const input = () => container.querySelector('input') as HTMLInputElement;

    it('is hidden at the preset default and appears once the endpoint changes', async () => {
        await render(<Harness providerId="puter-webdav" initialServer="https://dav.puter.com/{username}" />);
        expect(link()).toBeNull();
        await act(async () => {
            // React reads the value through its own tracker, so set it with
            // the native setter before dispatching the input event.
            const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')!.set!;
            setter.call(input(), 'https://dav.example.com/alice');
            input().dispatchEvent(new Event('input', { bubbles: true }));
        });
        expect(link()).not.toBeNull();
        expect(link()!.textContent).toContain('connection.resetEndpointToDefault');
    });

    it('click restores the preset default and the link disappears', async () => {
        await render(<Harness providerId="puter-webdav" initialServer="https://dav.example.com/alice" />);
        expect(link()).not.toBeNull();
        await act(async () => {
            link()!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        });
        expect(input().value).toBe('https://dav.puter.com/{username}');
        expect(link()).toBeNull();
    });

    it('renders nothing for a generic provider', async () => {
        await render(<Harness providerId="custom-webdav" initialServer="https://anything.example.com" />);
        expect(link()).toBeNull();
    });

    // A preset whose defaults name a server but no port: resetting must fall
    // back to the fallback port, not keep the custom one being edited.
    const portlessPreset = {
        id: 'portless-webdav',
        name: 'Portless',
        protocol: 'webdav',
        category: 'webdav',
        isGeneric: false,
        defaults: { server: 'https://dav.portless.example.com' },
    } as unknown as ProviderConfig;

    function PortHarness() {
        // Mirrors the fixed ConnectionScreen call site: `def.port ?? fallback`.
        const [params, setParams] = useState({ server: 'https://custom.example.com/alice', port: 8443, username: 'alice' });
        return (
            <div>
                <input
                    aria-label="endpoint"
                    value={params.server}
                    onChange={(e) => setParams({ ...params, server: e.target.value })}
                />
                <span aria-label="port">{params.port}</span>
                <ResetEndpointLink
                    provider={portlessPreset}
                    params={params}
                    fallbackPort={443}
                    blankShowsDefault={false}
                    onReset={(def: EndpointDefault) => setParams({ ...params, server: def.server, port: def.port ?? 443 })}
                />
            </div>
        );
    }

    it('a preset without defaults.port resets a custom port 8443 back to the fallback 443 and the link disappears', async () => {
        await render(<PortHarness />);
        expect(link()).not.toBeNull(); // server and port both differ from the default
        expect(container.querySelector('[aria-label="port"]')!.textContent).toBe('8443');
        await act(async () => {
            link()!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        });
        expect(input().value).toBe('https://dav.portless.example.com');
        expect(container.querySelector('[aria-label="port"]')!.textContent).toBe('443');
        expect(link()).toBeNull(); // no longer customized
    });

    it('is hidden on a legacy Puter profile whose account lives only in the host path', async () => {
        // The username is still the wire user -token: resetting to the
        // {username} template would target /-token and drop the account.
        await render(<Harness providerId="puter-webdav" initialServer="https://dav.puter.com/alice/Documents" username="-token" />);
        expect(link()).toBeNull();
        expect(input().value).toBe('https://dav.puter.com/alice/Documents');
    });

    it('is still offered for the same customized endpoint once the username is the account', async () => {
        await render(<Harness providerId="puter-webdav" initialServer="https://dav.puter.com/alice/Documents" username="alice" />);
        expect(link()).not.toBeNull();
    });

    const typeInto = async (value: string) => {
        await act(async () => {
            const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')!.set!;
            setter.call(input(), value);
            input().dispatchEvent(new Event('input', { bubbles: true }));
        });
    };

    it('stays available on a field that remains empty once cleared, and the click restores the default', async () => {
        // The Swift auth URL and the plain server inputs show the raw value, so
        // a cleared field is visibly empty: the user must be able to restore it.
        await render(<Harness providerId="puter-webdav" initialServer="https://dav.puter.com/{username}" />);
        expect(link()).toBeNull();
        await typeInto('');
        expect(input().value).toBe('');
        expect(link()).not.toBeNull();
        await act(async () => {
            link()!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        });
        expect(input().value).toBe('https://dav.puter.com/{username}');
        expect(link()).toBeNull();
    });

    it('is not offered for a blank value where the field displays the default in its place', async () => {
        await render(<Harness providerId="puter-webdav" initialServer="https://dav.puter.com/{username}" blankShowsDefault />);
        await typeInto('');
        expect(link()).toBeNull();
    });
});
