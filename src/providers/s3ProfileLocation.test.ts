// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, it, expect } from 'vitest';
import type { ProviderOptions } from '../types';
import { getConnectionPreset } from './connectionManifest';
import { getAllProviders, getProviderById, presetDefaultS3Region, resolveProfileS3Location, regionMenuOptions, resolveS3Endpoint, s3OptionsForEdit, s3OptionsWithTypedEndpoint } from './registry';
import protocolSelectorSource from '../components/ProtocolSelector.tsx?raw';

// One rule for every GUI path that turns a saved S3 profile into an address
// (connect, speed test, edit): stored endpoint, then an explicit host, then
// the preset. Mirrors apply_s3_profile_defaults in profile_loader.rs.
describe('resolveProfileS3Location', () => {
    it('resolves an imported preset alias with the canonical signing defaults', () => {
        const host = 's3.us-west-004.backblazeb2.com';
        expect(resolveProfileS3Location('backblaze-b2', {}, host))
            .toEqual(resolveProfileS3Location('backblaze', {}, host));
    });

    it('keeps an endpoint carried only in the host (Cyberduck / restic import)', () => {
        // Before: the template built s3.us-east-1.cloud-object-storage... (no
        // such region) for an IBM bucket imported with its us-south host.
        expect(resolveProfileS3Location('ibm-cos', {}, 's3.us-south.cloud-object-storage.appdomain.cloud'))
            .toEqual({ endpoint: 's3.us-south.cloud-object-storage.appdomain.cloud', region: 'us-south', signingRegion: 'us-south' });
        expect(resolveProfileS3Location('wasabi', { region: 'eu-central-2' }, 's3.eu-central-2.wasabisys.com'))
            .toEqual({ endpoint: 's3.eu-central-2.wasabisys.com', region: 'eu-central-2', signingRegion: 'eu-central-2' });
    });

    it('prefers the stored endpoint option over the host', () => {
        expect(resolveProfileS3Location(
            'ibm-cos',
            { endpoint: 'https://s3.eu-gb.cloud-object-storage.appdomain.cloud' },
            's3.us-south.cloud-object-storage.appdomain.cloud',
        ).endpoint).toBe('https://s3.eu-gb.cloud-object-storage.appdomain.cloud');
    });

    it('expands the template with the stored region, else the preset default', () => {
        expect(resolveProfileS3Location('ibm-cos', { region: 'jp-tok' }, ''))
            .toEqual({ endpoint: 'https://s3.jp-tok.cloud-object-storage.appdomain.cloud', region: 'jp-tok', signingRegion: 'jp-tok' });
        // No region stored: the default is returned WITH the host built from
        // it, so region and endpoint cannot disagree.
        expect(resolveProfileS3Location('ibm-cos', {}, ''))
            .toEqual({ endpoint: 'https://s3.eu-de.cloud-object-storage.appdomain.cloud', region: 'eu-de', signingRegion: 'eu-de' });
        expect(resolveProfileS3Location('mega-s4', {}, ''))
            .toEqual({ endpoint: 's3.eu-amsterdam-1.megas4.com', region: 'eu-amsterdam-1', signingRegion: 'eu-amsterdam-1' });
        // A stored legacy region still expands to the legacy host. The
        // profile's saved endpoint is not rewritten, and this path is the
        // one used when only the region was stored.
        expect(resolveProfileS3Location('mega-s4', { region: 'eu-central-1' }, ''))
            .toEqual({ endpoint: 's3.eu-central-1.s4.mega.io', region: 'eu-central-1', signingRegion: 'eu-central-1' });
        expect(resolveProfileS3Location('mega-s4', { region: 'eu-amsterdam-2' }, ''))
            .toEqual({ endpoint: 's3.eu-amsterdam-2.megas4.com', region: 'eu-amsterdam-2', signingRegion: 'eu-amsterdam-2' });
    });

    it('does not treat an AWS host as an explicit endpoint', () => {
        expect(resolveProfileS3Location('amazon-s3', { region: 'eu-west-1' }, 's3.eu-west-1.amazonaws.com'))
            .toEqual({ endpoint: null, region: 'eu-west-1', signingRegion: 'eu-west-1' });
    });

    it('returns static preset endpoints and R2 account templates', () => {
        expect(resolveProfileS3Location('filelu-s3', {}, '')).toEqual({ endpoint: 's5lu.com', region: 'global', signingRegion: 'global' });
        expect(resolveProfileS3Location('cloudflare-r2', { accountId: 'abc', jurisdiction: 'eu' }, '').endpoint)
            .toBe('abc.eu.r2.cloudflarestorage.com');
    });
});

describe('resolveProfileS3Location signingRegion', () => {
    it('keeps the FileLu S5 global fallback for an explicit endpoint without a region', () => {
        // Every connect path (main, AeroCloud, speed test) sends signingRegion;
        // AeroCloud used to fall back to us-east-1 where the main path sent
        // global (CodeRabbit on PR #923).
        expect(resolveProfileS3Location('filelu-s3', { endpoint: 's5lu.com' }, '').signingRegion).toBe('global');
        expect(resolveProfileS3Location('filelu-s3', {}, 's5lu.com').signingRegion).toBe('global');
        expect(resolveProfileS3Location('custom-s3', {}, 'minio.lab:9000').signingRegion).toBe('us-east-1');
        // The template region is also the signing region, never the fallback.
        expect(resolveProfileS3Location('ibm-cos', {}, '').signingRegion).toBe('eu-de');
    });
});

describe('Tigris static endpoint', () => {
    it('resolves the manifest endpoint with the fixed auto region and no region select', () => {
        expect(resolveProfileS3Location('tigris', {}, ''))
            .toEqual({ endpoint: 'https://t3.storage.dev', region: 'auto', signingRegion: 'auto' });
        const preset = getProviderById('tigris');
        expect(preset?.defaults?.pathStyle).toBe(false);
        expect(preset?.fields.some(f => f.key === 'region')).toBe(false);
    });

    it('keeps a profile saved on the legacy host and signs it with auto', () => {
        expect(resolveProfileS3Location('tigris', {}, 'fly.storage.tigris.dev'))
            .toEqual({ endpoint: 'fly.storage.tigris.dev', region: 'auto', signingRegion: 'auto' });
        expect(resolveProfileS3Location('tigris', { endpoint: 'https://fly.storage.tigris.dev' }, '').endpoint)
            .toBe('https://fly.storage.tigris.dev');
    });
});

describe('Fastly regional endpoint', () => {
    it('resolves the template with the default Frankfurt region, path-style on', () => {
        expect(resolveProfileS3Location('fastly', {}, ''))
            .toEqual({ endpoint: 'https://eu-central-1.object.fastlystorage.app', region: 'eu-central-1', signingRegion: 'eu-central-1' });
        expect(getProviderById('fastly')?.defaults?.pathStyle).toBe(true);
    });

    it('signs with the region it was given, which is also the host label', () => {
        expect(resolveProfileS3Location('fastly', { region: 'us-east' }, ''))
            .toEqual({ endpoint: 'https://us-east.object.fastlystorage.app', region: 'us-east', signingRegion: 'us-east' });
        expect(resolveProfileS3Location('fastly', { region: 'us-east-1' }, ''))
            .toEqual({ endpoint: 'https://us-east-1.object.fastlystorage.app', region: 'us-east-1', signingRegion: 'us-east-1' });
    });

    it('answers to the alias used by imports', () => {
        expect(getConnectionPreset('fastly-object-storage')?.id).toBe('fastly');
    });
});

describe('S3 bundle B-1 presets', () => {
    it('resolves the template presets with their default region and endpoint', () => {
        expect(resolveProfileS3Location('strg', {}, ''))
            .toEqual({ endpoint: 'https://s3.eu-central-1.strg.net', region: 'eu-central-1', signingRegion: 'eu-central-1' });
        expect(resolveProfileS3Location('strg', { region: 'us-east-1' }, ''))
            .toEqual({ endpoint: 'https://s3.us-east-1.strg.net', region: 'us-east-1', signingRegion: 'us-east-1' });
        expect(resolveProfileS3Location('telnyx', {}, ''))
            .toEqual({ endpoint: 'https://us-central-1.telnyxcloudstorage.com', region: 'us-central-1', signingRegion: 'us-central-1' });
        expect(resolveProfileS3Location('telnyx', { region: 'eu-central-1' }, ''))
            .toEqual({ endpoint: 'https://eu-central-1.telnyxcloudstorage.com', region: 'eu-central-1', signingRegion: 'eu-central-1' });
        expect(resolveProfileS3Location('scaleway', {}, ''))
            .toEqual({ endpoint: 'https://s3.fr-par.scw.cloud', region: 'fr-par', signingRegion: 'fr-par' });
        expect(resolveProfileS3Location('scaleway', { region: 'it-mil' }, ''))
            .toEqual({ endpoint: 'https://s3.it-mil.scw.cloud', region: 'it-mil', signingRegion: 'it-mil' });
    });

    it('resolves the static presets to their fixed endpoint, with no region select', () => {
        expect(resolveProfileS3Location('dosya-s3', {}, ''))
            .toEqual({ endpoint: 'https://api.dosya.dev/s3', region: 'us-east-1', signingRegion: 'us-east-1' });
        expect(resolveProfileS3Location('edge-storage', {}, ''))
            .toEqual({ endpoint: 'https://storage.edge.network', region: 'us-east-1', signingRegion: 'us-east-1' });
        expect(resolveProfileS3Location('altare-u3', {}, ''))
            .toEqual({ endpoint: 'https://u3.altare.global', region: 'auto', signingRegion: 'auto' });
        for (const id of ['dosya-s3', 'edge-storage', 'altare-u3']) {
            expect(getProviderById(id)?.defaults?.pathStyle).toBe(true);
            expect(getProviderById(id)?.fields.some(f => f.key === 'region')).toBe(false);
        }
    });
});

describe('signing region read back from an explicit endpoint', () => {
    // Same case table as s3_region_is_read_back_from_a_regional_endpoint in
    // src-tauri/src/profile_loader.rs: the two sides must agree.
    const cases: Array<[string, string, string | undefined]> = [
        ['ibm-cos', 's3.us-south.cloud-object-storage.appdomain.cloud', 'us-south'],
        ['ibm-cos', 'https://s3.eu-gb.cloud-object-storage.appdomain.cloud/bucket', 'eu-gb'],
        ['ibm-cos', 'https://S3.JP-OSA.cloud-object-storage.appdomain.cloud:443', 'jp-osa'],
        ['wasabi', 'https://s3.eu-central-2.wasabisys.com', 'eu-central-2'],
        // Internal and accelerate endpoints (Greptile on #1525).
        ['alibaba-oss', 'https://oss-cn-hangzhou-internal.aliyuncs.com', 'cn-hangzhou'],
        ['alibaba-oss', 'https://oss-accelerate.aliyuncs.com', undefined],
        ['alibaba-oss', 'https://oss-accelerate-overseas.aliyuncs.com', undefined],
        ['tencent-cos', 'https://cos.accelerate.myqcloud.com', undefined],
        ['ibm-cos', 'https://s3.private.us-south.cloud-object-storage.appdomain.cloud', undefined],
        ['wasabi', 's3.wasabisys.com', undefined],
        ['mega-s4', 's3.eu-central-2.s4.mega.io', 'eu-central-2'],
        ['mega-s4', 's3.eu-central-1.s4.mega.io', 'eu-central-1'],
        ['mega-s4', 'https://s3.eu-amsterdam-1.megas4.com', 'eu-amsterdam-1'],
        ['mega-s4', 'https://S3.CA-VANCOUVER-1.megas4.com:443', 'ca-vancouver-1'],
        ['mega-s4', 'https://bucket.s3.eu-amsterdam-1.megas4.com', undefined],
        ['alibaba-oss', 'https://oss-eu-central-1.aliyuncs.com', 'eu-central-1'],
        ['tencent-cos', 'https://cos.eu-frankfurt.myqcloud.com', 'eu-frankfurt'],
        ['digitalocean-spaces', 'https://fra1.digitaloceanspaces.com', 'fra1'],
        ['digitalocean-spaces', 'https://bucket.fra1.digitaloceanspaces.com', undefined],
        ['cloudflare-r2', 'https://abc.r2.cloudflarestorage.com', undefined],
        ['backblaze', 's3.eu-central-003.backblazeb2.com', undefined],
        ['tigris', 'https://t3.storage.dev', undefined],
        ['tigris', 'https://fly.storage.tigris.dev', undefined],
        // Fastly: the region is the first host label. The original regions have
        // no -1 and are not prefixes of each other's answer (us-east is not
        // us-east-1, eu-central is not eu-central-1).
        ['fastly', 'https://us-east.object.fastlystorage.app', 'us-east'],
        ['fastly', 'https://us-east-1.object.fastlystorage.app', 'us-east-1'],
        ['fastly', 'https://eu-central.object.fastlystorage.app', 'eu-central'],
        ['fastly', 'eu-central-1.object.fastlystorage.app', 'eu-central-1'],
        ['fastly', 'https://JP-CENTRAL-1.object.fastlystorage.app:443', 'jp-central-1'],
        ['fastly', 'https://bucket.eu-west-1.object.fastlystorage.app', undefined],
        // Coritan: the template carries a port, and the endpoint may carry
        // it, a path, or neither. A bucket subdomain is not a region.
        ['coritan', 'https://s3.sin.coritan.com:7337', 'sin'],
        ['coritan', 's3.lhr.coritan.com:7337/bucket', 'lhr'],
        ['coritan', 'https://S3.BOM.coritan.com', 'bom'],
        ['coritan', 'https://bucket.s3.fra.coritan.com:7337', undefined],
        // Read as Rust reads it: a Kelvin sign is not ASCII and does not fold to `k`.
        ['coritan', 'https://s3.fra\u212a.coritan.com:7337', undefined],
        // STRG, Telnyx and Scaleway: the region is the host label the template
        // names. A bucket subdomain is not a region. The strg.com mirror
        // serves the same regions, so its label reads back too.
        ['strg', 'https://s3.eu-central-1.strg.net', 'eu-central-1'],
        ['strg', 'https://s3.us-east-1.strg.net', 'us-east-1'],
        ['strg', 'https://s3.us-east-1.strg.com', 'us-east-1'],
        ['strg', 'https://my-bucket.s3.us-east-1.strg.com', undefined],
        ['strg', 'https://my-bucket.s3.eu-central-1.strg.net', undefined],
        ['telnyx', 'https://us-central-1.telnyxcloudstorage.com', 'us-central-1'],
        ['telnyx', 'https://eu-central-1.telnyxcloudstorage.com', 'eu-central-1'],
        ['telnyx', 'https://my-bucket.us-central-1.telnyxcloudstorage.com', undefined],
        ['scaleway', 'https://s3.fr-par.scw.cloud', 'fr-par'],
        ['scaleway', 'https://s3.it-mil.scw.cloud', 'it-mil'],
        ['scaleway', 'https://bucket.s3.fr-par.scw.cloud', undefined],
        // Akamai Cloud (Linode): the label is the S3 endpoint id.
        ['linode-object-storage', 'https://de-fra-1.linodeobjects.com', 'de-fra-1'],
        ['linode-object-storage', 'US-ORD-10.linodeobjects.com:443/bucket', 'us-ord-10'],
        ['linode-object-storage', 'https://bucket.de-fra-1.linodeobjects.com', undefined],
        // The static presets have no template: an explicit endpoint reads back
        // no region and signs with the preset default.
        ['dosya-s3', 'https://api.dosya.dev/s3', undefined],
        ['edge-storage', 'https://storage.edge.network', undefined],
        ['altare-u3', 'https://u3.altare.global', undefined],
    ];
    it.each(cases)('%s %s -> %s', (preset, endpoint, readBack) => {
        // Through both explicit forms: stored endpoint option and host. A host
        // the template cannot read falls back to the preset's declared default,
        // as apply_s3_profile_defaults does in Rust.
        const expected = readBack ?? getProviderById(preset)?.defaults?.region;
        expect(resolveProfileS3Location(preset, { endpoint }, '').region).toBe(expected);
        expect(resolveProfileS3Location(preset, {}, endpoint).region).toBe(expected);
    });

    it('signs an unreadable host with the preset default, like the Rust loader', () => {
        // Mirrors the last case of s3_signing_region_follows_an_explicit_endpoint_without_a_stored_region.
        const location = resolveProfileS3Location('ibm-cos', {}, 'cos.example.internal');
        expect(location.region).toBe('eu-de');
        expect(location.signingRegion).toBe('eu-de');
        // No preset default at all: the generic fallback.
        expect(resolveProfileS3Location('custom-s3', {}, 'minio.lab:9000').signingRegion).toBe('us-east-1');
    });

    it('signs an IBM regional endpoint with its own region, not us-east-1', () => {
        expect(resolveProfileS3Location('ibm-cos', {}, 's3.us-south.cloud-object-storage.appdomain.cloud').signingRegion)
            .toBe('us-south');
        // A stored region the host contradicts loses to the host's (#1506
        // Requested 200): eu-gb cannot sign for the us-south endpoint.
        expect(resolveProfileS3Location('ibm-cos', { region: 'eu-gb' }, 's3.us-south.cloud-object-storage.appdomain.cloud').signingRegion)
            .toBe('us-south');
    });
});

describe('MEGA S4 preset', () => {
    it('offers the 14 published endpoints, Amsterdam first, on megas4.com', () => {
        const preset = getProviderById('mega-s4');
        expect(preset?.defaults?.endpointTemplate).toBe('s3.{region}.megas4.com');
        expect(preset?.healthCheckUrl).toBe('https://s3.eu-amsterdam-1.megas4.com');
        expect(preset?.description).not.toContain('4 regions');
        const regionField = preset?.fields?.find(field => field.key === 'region');
        const values = regionField && 'options' in regionField
            ? regionField.options?.map(option => option.value)
            : [];
        expect(values).toEqual([
            'eu-amsterdam-1',
            'eu-amsterdam-2',
            'eu-luxembourg-1',
            'eu-luxembourg-2',
            'eu-paris-1',
            'eu-paris-2',
            'eu-barcelona-1',
            'eu-barcelona-2',
            'ca-montreal-1',
            'ca-montreal-2',
            'ca-vancouver-1',
            'ca-vancouver-2',
            'ap-tokyo-1',
            'ap-tokyo-2',
        ]);
    });

    it('keeps a saved legacy endpoint and does not sign us-east-1', () => {
        const location = resolveProfileS3Location(
            'mega-s4',
            { endpoint: 's3.eu-central-1.s4.mega.io' },
            '',
        );
        expect(location).toEqual({
            endpoint: 's3.eu-central-1.s4.mega.io',
            region: 'eu-central-1',
            signingRegion: 'eu-central-1',
        });
        // The region the host names wins over a stored one that contradicts
        // it (#1506 Requested 200): this host signs eu-central-1.
        expect(resolveProfileS3Location(
            'mega-s4',
            { endpoint: 's3.eu-central-1.s4.mega.io', region: 'eu-central-2' },
            '',
        ).signingRegion).toBe('eu-central-1');
    });

    // #1506 Requested 200, the same table as the Rust test
    // the_region_an_endpoint_names_wins_over_a_contradicting_stored_one.
    it.each([
        ['wasabi', 'https://s3.eu-central-1.wasabisys.com', 'us-east-1', 'eu-central-1'],
        ['wasabi', 'https://s3.eu-central-1.wasabisys.com', 'eu-central-1', 'eu-central-1'],
        ['wasabi', 'https://s3.eu-central-1.wasabisys.com', 'EU-CENTRAL-1', 'eu-central-1'],
        ['wasabi', 'https://s3.eu-central-1.wasabisys.com', ' eu-central-1 ', 'eu-central-1'],
        ['wasabi', 'https://s3.eu-central-1.wasabisys.com', undefined, 'eu-central-1'],
        ['ibm-cos', 'https://s3.us-south.cloud-object-storage.appdomain.cloud', 'eu-de', 'us-south'],
        ['digitalocean-spaces', 'https://fra1.digitaloceanspaces.com', 'us-east-1', 'fra1'],
        ['linode-object-storage', 'https://de-fra-1.linodeobjects.com', 'us-east-1', 'de-fra-1'],
        ['wasabi', 'https://storage.example.com', 'us-west-1', 'us-west-1'],
        ['wasabi', 'https://storage.example.com', ' us-west-1 ', 'us-west-1'],
        ['alibaba-oss', 'https://oss-cn-hangzhou-internal.aliyuncs.com', 'cn-hangzhou', 'cn-hangzhou'],
        ['alibaba-oss', 'https://oss-accelerate.aliyuncs.com', 'cn-shanghai', 'cn-shanghai'],
        ['alibaba-oss', 'https://oss-accelerate-overseas.aliyuncs.com', 'cn-shanghai', 'cn-shanghai'],
    ])('%s %s with stored %s signs %s', (provider, endpoint, region, expected) => {
        const location = resolveProfileS3Location(provider, { endpoint, region }, '');
        expect(location.region).toBe(expected);
        expect(location.signingRegion).toBe(expected);
    });
});

describe('presetDefaultS3Region', () => {
    it('uses the preset default, else the first region option of a template preset', () => {
        expect(presetDefaultS3Region('ibm-cos')).toBe('eu-de');
        expect(presetDefaultS3Region('wasabi')).toBe('us-east-1');
        expect(presetDefaultS3Region('mega-s4')).toBe('eu-amsterdam-1');
        expect(presetDefaultS3Region('amazon-s3')).toBeUndefined();
        expect(presetDefaultS3Region(undefined)).toBeUndefined();
    });
});

// 4.3.1 imported an rclone Linode remote without a region as `us-east-1`,
// which the preset's menu lists as Newark, next to the real endpoint.
describe('s3OptionsForEdit on an Akamai profile imported by 4.3.1', () => {
    const endpoint = 'https://de-fra-1.linodeobjects.com';
    const saved = { bucket: 'b', region: 'us-east-1', endpoint, pathStyle: true };

    it('shows the region of the endpoint and keeps the endpoint', () => {
        const shown = s3OptionsForEdit('linode-object-storage', saved, 'de-fra-1.linodeobjects.com');
        expect(shown).toEqual({ ...saved, region: 'de-fra-1' });
        const menu = getProviderById('linode-object-storage')?.fields?.find(f => f.key === 'region')?.options;
        expect(menu?.some(o => o.value === shown.region)).toBe(true);
        // What the menu shows and what the profile reaches are one address.
        expect(resolveS3Endpoint('linode-object-storage', shown.region)).toBe(endpoint);
    });

    it('does the same when only the host carries the endpoint', () => {
        const shown = s3OptionsForEdit('linode-object-storage', { region: 'us-east-1' }, 'de-fra-1.linodeobjects.com');
        expect(shown.region).toBe('de-fra-1');
        expect(shown.endpoint).toBe('de-fra-1.linodeobjects.com');
    });

    it('keeps a stored region the endpoint confirms or does not name', () => {
        const newark = { region: 'us-east-1', endpoint: 'https://us-east-1.linodeobjects.com' };
        expect(s3OptionsForEdit('linode-object-storage', newark, '')).toEqual(newark);
        const proxy = { region: 'us-east-1', endpoint: 'https://s3.example.com' };
        expect(s3OptionsForEdit('linode-object-storage', proxy, '')).toEqual(proxy);
    });

    it("keeps the stored region next to another service's endpoint", () => {
        // That host names a region of its own service, which is neither an
        // entry of this menu nor the region this profile signs with.
        const foreign = { region: 'us-ord-10', endpoint: 'https://s3.eu-central-2.wasabisys.com' };
        expect(s3OptionsForEdit('linode-object-storage', foreign, '')).toEqual(foreign);
    });
});

describe('s3OptionsForEdit on an imported Cloudflare R2 profile', () => {
    it('recovers the account id and the jurisdiction and keeps the endpoint on every reopening', () => {
        const endpoint = 'https://abc.eu.r2.cloudflarestorage.com';
        const shown = s3OptionsForEdit('cloudflare-r2', { bucket: 'b', endpoint }, '');
        expect(shown).toMatchObject({ bucket: 'b', accountId: 'abc', jurisdiction: 'eu', endpoint });
        expect(s3OptionsForEdit('cloudflare-r2', shown, '')).toEqual(shown);
    });
});

describe('s3OptionsForEdit: the region the endpoint names wins on every preset', () => {
    const templateMenuPresets = getAllProviders().filter(p => {
        const regionField = p.fields.find(f => f.key === 'region');
        return p.defaults?.endpointTemplate?.includes('{region}')
            && regionField?.type === 'select'
            && (regionField.options?.length ?? 0) > 0;
    });

    it('finds the {region} template presets with a region menu', () => {
        expect(templateMenuPresets.map(p => p.id).sort()).toEqual([
            'alibaba-oss',
            'coritan',
            'digitalocean-spaces',
            'fastly',
            'ibm-cos',
            'linode-object-storage',
            'mega-s4',
            'scaleway',
            'strg',
            'telnyx',
            'tencent-cos',
            'wasabi',
        ]);
    });

    it.each(templateMenuPresets.map(p => p.id))('%s shows each menu region its endpoint names', (id) => {
        const regionField = getProviderById(id)?.fields.find(f => f.key === 'region');
        const menu = regionField?.type === 'select' ? regionField.options : undefined;
        expect(menu?.length).toBeTruthy();
        for (const opt of menu ?? []) {
            const endpoint = resolveS3Endpoint(id, opt.value);
            expect(endpoint).toBeTruthy();
            const shown = s3OptionsForEdit(id, { bucket: 'b', region: 'us-east-1', endpoint: endpoint! }, '');
            expect(shown.region).toBe(opt.value);
            expect(shown.endpoint).toBe(endpoint);
            expect(resolveProfileS3Location(id, shown, '').region).toBe(opt.value);
        }
    });

    it('reads legacy MEGA, STRG .com and internal Alibaba hosts, and keeps hosts that name no region', () => {
        const cases: Array<[string, string, string, string]> = [
            // preset, endpoint, stored region, expected region
            ['mega-s4', 'https://s3.eu-central-2.s4.mega.io', 'us-east-1', 'eu-central-2'],
            ['mega-s4', 's3.eu-central-1.s4.mega.io', 'eu-west-1', 'eu-central-1'],
            ['strg', 'https://s3.eu-central-1.strg.com', 'us-east-1', 'eu-central-1'],
            ['strg', 'https://s3.us-east-1.strg.com', 'eu-central-1', 'us-east-1'],
            ['wasabi', 'https://s3.example.com:8443', 'us-west-1', 'us-west-1'],
            ['wasabi', 'https://my-bucket.s3.eu-central-1.wasabisys.com', 'us-west-1', 'us-west-1'],
            ['alibaba-oss', 'https://oss-accelerate.aliyuncs.com', 'cn-shanghai', 'cn-shanghai'],
            ['alibaba-oss', 'https://oss-accelerate-overseas.aliyuncs.com', 'cn-shanghai', 'cn-shanghai'],
            ['alibaba-oss', 'https://oss-cn-hangzhou-internal.aliyuncs.com', 'us-east-1', 'cn-hangzhou'],
            ['alibaba-oss', 'https://oss-eu-central-1.aliyuncs.com', 'us-east-1', 'eu-central-1'],
        ];
        for (const [preset, endpoint, storedRegion, expected] of cases) {
            const saved = { bucket: 'b', region: storedRegion, endpoint };
            const shown = s3OptionsForEdit(preset, saved, '');
            expect(shown.region).toBe(expected);
            expect(shown.endpoint).toBe(endpoint);
            expect(resolveProfileS3Location(preset, shown, '').region).toBe(expected);
        }
    });

    it('applies the endpoint region when only the host carries it on a non-Linode preset', () => {
        const shown = s3OptionsForEdit('wasabi', { region: 'us-east-1' }, 's3.eu-central-2.wasabisys.com');
        expect(shown.region).toBe('eu-central-2');
        expect(shown.endpoint).toBe('s3.eu-central-2.wasabisys.com');
        expect(resolveProfileS3Location('wasabi', shown, 's3.eu-central-2.wasabisys.com').region).toBe('eu-central-2');
    });
});

describe('s3OptionsForEdit never changes what a profile connects with', () => {
    const s3Presets = getAllProviders().filter(p => p.protocol === 's3');

    it.each(s3Presets.map(p => p.id))('%s connects to the same endpoint and region after an edit', (id) => {
        const field = getProviderById(id)?.fields.find(f => f.key === 'region');
        const menu = field?.type === 'select' ? (field.options ?? []).map(o => o.value) : [];
        const named = menu.map(r => resolveS3Endpoint(id, r)).filter((e): e is string => !!e);
        const hosts = ['', 'https://s3.example.com:8443', 'https://s3.wasabisys.com', 'https://s3.eu-central-1.wasabisys.com', ...named];
        let compared = 0;
        for (const region of [undefined, '', 'us-east-1', ...menu]) {
            for (const address of hosts) {
                const shapes: Array<[ProviderOptions, string]> = [
                    [{ bucket: 'b', region, endpoint: address }, ''],
                    [{ bucket: 'b', region }, address],
                ];
                for (const [saved, host] of shapes) {
                    const before = resolveProfileS3Location(id, saved, host);
                    const after = resolveProfileS3Location(id, s3OptionsForEdit(id, saved, host), host);
                    expect({ endpoint: after.endpoint, signingRegion: after.signingRegion }, `${region} ${address} ${host}`)
                        .toEqual({ endpoint: before.endpoint, signingRegion: before.signingRegion });
                    compared++;
                }
            }
        }
        expect(compared).toBeGreaterThanOrEqual(24);
    });
});

describe('s3OptionsWithTypedEndpoint', () => {
    it('sets a region the typed endpoint names when the menu offers it', () => {
        expect(s3OptionsWithTypedEndpoint('wasabi', { bucket: 'b', region: 'us-east-1' }, 'https://s3.eu-central-2.wasabisys.com'))
            .toEqual({ bucket: 'b', region: 'eu-central-2', endpoint: 'https://s3.eu-central-2.wasabisys.com' });
        expect(s3OptionsWithTypedEndpoint('linode-object-storage', { region: 'us-east-1' }, 'de-fra-1.linodeobjects.com'))
            .toEqual({ region: 'de-fra-1', endpoint: 'de-fra-1.linodeobjects.com' });
    });

    it('writes only the endpoint for a half-typed label', () => {
        const typed = 'https://s3.eu-central-2.wasabisys.co';
        expect(s3OptionsWithTypedEndpoint('wasabi', { region: 'us-east-1' }, typed))
            .toEqual({ region: 'us-east-1', endpoint: typed });
        const partial = 'https://s3.eu-central-';
        expect(s3OptionsWithTypedEndpoint('wasabi', { region: 'us-east-1' }, partial))
            .toEqual({ region: 'us-east-1', endpoint: partial });
    });

    it('writes only the endpoint for a cleared field or a custom host', () => {
        expect(s3OptionsWithTypedEndpoint('wasabi', { region: 'eu-central-2' }, ''))
            .toEqual({ region: 'eu-central-2', endpoint: '' });
        const custom = 'https://s3.custom-proxy.example.test:9000';
        expect(s3OptionsWithTypedEndpoint('wasabi', { region: 'eu-west-1' }, custom))
            .toEqual({ region: 'eu-west-1', endpoint: custom });
    });

    it('writes only the endpoint when the named region is not a menu option', () => {
        // MEGA legacy host names eu-central-1, which the current MEGA menu dropped.
        const legacy = 'https://s3.eu-central-1.s4.mega.io';
        expect(s3OptionsWithTypedEndpoint('mega-s4', { region: 'eu-amsterdam-1' }, legacy))
            .toEqual({ region: 'eu-amsterdam-1', endpoint: legacy });
        // Cloudflare R2 has no {region} template.
        expect(s3OptionsWithTypedEndpoint('cloudflare-r2', { region: 'auto' }, 'https://acc.r2.cloudflarestorage.com'))
            .toEqual({ region: 'auto', endpoint: 'https://acc.r2.cloudflarestorage.com' });
    });
});

describe('regionMenuOptions', () => {
    const menu = getProviderById('wasabi')!.fields.find(f => f.key === 'region')!.options!;

    it('offers a region the list lacks, so the form names the one the profile signs with', () => {
        const endpoint = 'https://s3.eu-north-9.wasabisys.com';
        const shown = s3OptionsForEdit('wasabi', { region: 'us-east-1', endpoint }, '');
        expect(shown.region).toBe('eu-north-9');
        expect(regionMenuOptions(menu, shown.region)).toEqual([...menu, { value: 'eu-north-9', label: 'eu-north-9' }]);
    });

    it('leaves the list alone for a listed or blank region', () => {
        for (const region of [menu[0].value, '', '  ', undefined]) expect(regionMenuOptions(menu, region)).toBe(menu);
    });

    it('fills the region menu of the form', () => {
        expect(protocolSelectorSource).toContain('{regionMenuOptions(regionField.options!, options.region).map(opt => (');
    });
});

// The same cases as `s3_region_ignores_the_final_dot_of_the_endpoint_host` in
// src-tauri/src/profile_loader.rs.
describe('the final dot of an endpoint host', () => {
    it.each([
        ['linode-object-storage', 'https://us-east-1.linodeobjects.com.', 'us-east-1'],
        ['linode-object-storage', 'us-east-1.linodeobjects.com.:443', 'us-east-1'],
        ['coritan', 'https://s3.fra.coritan.com.:7337/', 'fra'],
        ['mega-s4', 'https://s3.eu-central-1.s4.mega.io.', 'eu-central-1'],
        ['strg', 's3.us-east-1.strg.com..', 'us-east-1'],
        ['linode-object-storage', 'bucket.us-east-1.linodeobjects.com.', undefined],
    ])('%s %s names %s', (providerId, endpoint, region) => {
        const location = resolveProfileS3Location(providerId, { endpoint, region: 'stored-1' }, '');
        expect(location.signingRegion).toBe(region ?? 'stored-1');
        // The stored endpoint is used as written.
        expect(location.endpoint).toBe(endpoint);
    });
});
