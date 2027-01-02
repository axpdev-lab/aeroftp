// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import source from './ProtocolSelector.tsx?raw';
import screenSource from './ConnectionScreen.tsx?raw';
import { withoutComments } from '../utils/jsxTag';
import { getProviderById } from '../providers';
import { PROVIDERS, resolveProfileS3Location } from '../providers/registry';
import { isEndpointCustomized, presetEndpointDefault, s3BlankEndpoint, s3ConnectionPort, s3ShownEndpoint } from '../providers/presetEndpoint';

// The S3 Advanced endpoint passes blankShowsDefault to its reset link, so a
// blank value must display what the connection really reaches: a template
// preset (Wasabi) has no static defaults.endpoint and used to read empty once
// cleared, and an imported profile whose endpoint sits in its host (Cyberduck,
// restic) used to show the preset default while connecting to that host.
const code = withoutComments(source);
const screen = withoutComments(screenSource);

/** What the reset link sees: the field's value, the blank fallback included, as the binding passes it. */
const resetShown = (id: string, options: Record<string, string>, server?: string, port?: number) => {
    const provider = getProviderById(id);
    const shown = s3ShownEndpoint(provider, options, server);
    return isEndpointCustomized(provider, { port: s3ConnectionPort(shown, port), options: { ...options, endpoint: shown } }, 443, true);
};

describe('S3 Advanced endpoint shows the destination it connects to while blank', () => {
    it('binds the input and the reset link to the connect rule, with the connection server', () => {
        expect(code).toContain('const s3EndpointShown = s3ShownEndpoint(providerConfig, options, server);');
        expect(code).toContain('value={s3EndpointShown}');
        // The consent box judges the same destination, not the field as typed.
        expect(code).toContain("asksCleartextConsent({ protocol, providerId: selectedProviderId ?? undefined, server: server ?? '', port, options })");
        expect(code).toContain('const s3EndpointPort = s3ConnectionPort(s3EndpointShown, port);');
        expect(code).toContain('params={{ port: s3EndpointPort, options: { ...options, endpoint: s3EndpointShown } }}');
        expect(code).toContain('onReset={(def) => onEndpointReset({ ...options, endpoint: def.server }, def.port ?? 443)}');
        expect(screen).toMatch(/<ProtocolFields[^>]*port=\{connectionParams\.port\}/);
        expect(screen).toContain('onEndpointReset={(options, port) => onConnectionParamsChange({ ...connectionParams, options, port })}');
        expect(screen).toMatch(/<ProtocolFields[^>]*server=\{connectionParams\.server\}/);
    });

    it('an imported endpoint held in the server is what a blank field shows, and the reset is offered', () => {
        const wasabi = getProviderById('wasabi');
        const server = 'https://s3.storage.example.net';
        const options = { region: 'eu-central-1', endpoint: '' };
        const shown = s3BlankEndpoint(wasabi, options, server);
        expect(shown).toBe(server);
        expect(shown).toBe(resolveProfileS3Location('wasabi', options, server).endpoint);
        expect(resetShown('wasabi', options, server)).toBe(true);
        // The reset stores the preset endpoint, which then wins over the host.
        const restored = { ...options, endpoint: 'https://s3.eu-central-1.wasabisys.com' };
        expect(resolveProfileS3Location('wasabi', restored, server).endpoint).toBe(restored.endpoint);
        expect(resetShown('wasabi', restored, server)).toBe(false);
    });

    it('an endpoint of spaces is blank, as the resolver reads it: the host shows and the reset is offered', () => {
        const wasabi = getProviderById('wasabi');
        const server = 'https://s3.storage.example.net';
        const options = { region: 'eu-central-1', endpoint: '   ' };
        expect(resolveProfileS3Location('wasabi', options, server).endpoint).toBe(server);
        expect(s3ShownEndpoint(wasabi, options, server)).toBe(server);
        expect(resetShown('wasabi', options, server)).toBe(true);
        // A typed endpoint is shown as typed.
        expect(s3ShownEndpoint(wasabi, { ...options, endpoint: 'https://s3.custom.example.org' }, server)).toBe('https://s3.custom.example.org');
    });

    it('a nondefault port left by an imported host is part of the reset: offered, then restored to 443', () => {
        const server = 'https://s3.storage.example.net';
        const cleared = { region: 'eu-central-1', endpoint: '' };
        expect(resetShown('wasabi', cleared, server, 9000)).toBe(true);
        const def = presetEndpointDefault(getProviderById('wasabi'), { options: cleared });
        expect(def?.port).toBe(443);
        // The preset endpoint with port 9000 still connects to :9000 (normalize_s3_endpoint), so the reset stays.
        const presetEndpoint = { ...cleared, endpoint: def!.server };
        expect(resetShown('wasabi', presetEndpoint, server, 9000)).toBe(true);
        // After the reset restores endpoint and port together, nothing is left to reset.
        expect(resetShown('wasabi', presetEndpoint, server, def!.port)).toBe(false);
    });

    it('an endpoint that names its own port ignores the configured one, as the connection does', () => {
        expect(s3ConnectionPort('https://s3.storage.example.net:9000', 443)).toBeUndefined();
        expect(s3ConnectionPort('s3.storage.example.net:9000', 443)).toBeUndefined();
        expect(s3ConnectionPort('https://s3.storage.example.net', 9000)).toBe(9000);
        expect(s3ConnectionPort('https://s3.storage.example.net:443', 9000)).toBe(9000);
        // The preset endpoint with the default port and no configured port: nothing to reset.
        expect(resetShown('wasabi', { region: 'eu-central-1', endpoint: 'https://s3.eu-central-1.wasabisys.com' }, '', undefined)).toBe(false);
    });

    it('an AWS host in the server is not an explicit endpoint: the preset default shows', () => {
        const options = { region: 'eu-central-1', endpoint: '' };
        expect(s3BlankEndpoint(getProviderById('wasabi'), options, 's3.amazonaws.com')).toBe('https://s3.eu-central-1.wasabisys.com');
    });

    it('a template preset (Wasabi) shows the region endpoint once cleared, and no reset is needed', () => {
        const wasabi = getProviderById('wasabi');
        expect(wasabi?.defaults?.endpoint).toBeFalsy();
        expect(wasabi?.defaults?.endpointTemplate).toBeTruthy();
        expect(s3BlankEndpoint(wasabi, { region: 'eu-central-1' }, '')).toBe('https://s3.eu-central-1.wasabisys.com');
        expect(resetShown('wasabi', { region: 'eu-central-1', endpoint: '' })).toBe(false);
    });

    it('a static preset shows its fixed endpoint once cleared', () => {
        const staticPreset = PROVIDERS.find((p) => p.protocol === 's3' && !p.isGeneric && p.defaults?.endpoint);
        expect(staticPreset).toBeTruthy();
        expect(s3BlankEndpoint(staticPreset, {}, undefined)).toBe(staticPreset!.defaults!.endpoint);
    });

    it('every S3 preset whose template needs only the region shows, blank, exactly what it connects to', () => {
        for (const p of PROVIDERS) {
            if (p.protocol !== 's3' || p.isGeneric) continue;
            const template = p.defaults?.endpointTemplate;
            if (p.defaults?.endpoint || (template && !template.replace(/\{region\}/g, '').includes('{'))) {
                const shown = s3BlankEndpoint(p, {}, '');
                expect(shown, p.id).not.toBe('');
                expect(shown, p.id).toBe(resolveProfileS3Location(p.id, {}, '').endpoint || p.defaults?.endpoint);
            }
        }
    });
});
