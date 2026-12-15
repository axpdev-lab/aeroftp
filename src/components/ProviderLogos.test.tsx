// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { existsSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { renderToStaticMarkup } from 'react-dom/server';
import { createElement } from 'react';
import { PROVIDER_LOGOS, S3CategoryLogo, WebDavLogo, OpenStackSwiftLogo, QuotalessLogo, CoritanLogo, TabDigitalLogo } from './ProviderLogos';
import { Bucket } from './connectionMethodIcons';
import { getServerIcon } from './IntroHub/ServerCard';
import type { ServerProfile } from '../types';

// The My Servers icon rule: a preset profile wears its brand logo (keyed by
// providerId), a generic profile wears the protocol's category glyph (keyed
// by protocol) that matches the sidebar category chip. Swift must never fall
// through to an empty square.
const profile = (partial: Partial<ServerProfile>): ServerProfile => partial as ServerProfile;

describe('generic protocol logos in PROVIDER_LOGOS', () => {
    it('maps the generic s3 / webdav / swift protocols to their category glyphs', () => {
        expect(PROVIDER_LOGOS['s3']).toBe(S3CategoryLogo);
        expect(PROVIDER_LOGOS['webdav']).toBe(WebDavLogo);
        expect(PROVIDER_LOGOS['swift']).toBe(OpenStackSwiftLogo);
    });

    it('keeps preset brand logos distinct from the generic glyphs', () => {
        expect(PROVIDER_LOGOS['minio']).toBeDefined();
        expect(PROVIDER_LOGOS['minio']).not.toBe(PROVIDER_LOGOS['s3']);
        expect(PROVIDER_LOGOS['nextcloud']).toBeDefined();
        expect(PROVIDER_LOGOS['nextcloud']).not.toBe(PROVIDER_LOGOS['webdav']);
        expect(PROVIDER_LOGOS['blomp']).toBeDefined();
        expect(PROVIDER_LOGOS['blomp']).not.toBe(PROVIDER_LOGOS['swift']);
    });
});

describe('getServerIcon: generic profiles vs presets', () => {
    it('a generic S3 profile wears the shared bucket glyph, not a brand logo', () => {
        const html = renderToStaticMarkup(createElement(() => <>{getServerIcon(profile({ protocol: 's3' }))}</>));
        expect(html).toContain('<svg');
        expect(html).not.toContain('<img');
        // The generic S3 glyph IS the shared Bucket (handle included), the same
        // one the sidebar S3 filter wears: identical markup, not a lookalike.
        expect(html).toBe(renderToStaticMarkup(createElement(Bucket, { size: 20 })));
    });

    it('a generic WebDAV profile wears the globe glyph', () => {
        const html = renderToStaticMarkup(createElement(() => <>{getServerIcon(profile({ protocol: 'webdav' }))}</>));
        expect(html).toContain('<svg');
        expect(html).toContain('<circle cx="12" cy="12" r="10"');
        expect(html).toBe(renderToStaticMarkup(createElement(WebDavLogo, { size: 20 })));
    });

    it('a generic Swift profile wears the OpenStack Swift logo instead of an empty square', () => {
        const html = renderToStaticMarkup(createElement(() => <>{getServerIcon(profile({ protocol: 'swift' }))}</>));
        // Regression: before the swift logo entry this fell through to
        // ProtocolIcon, which has no swift entry and rendered null.
        expect(html).not.toBe('');
        expect(html).toContain('#DA4E31');
        expect(html).toBe(renderToStaticMarkup(createElement(OpenStackSwiftLogo, { size: 20 })));
    });

    it('preset profiles keep their brand logos over the generic protocol glyph', () => {
        const minio = renderToStaticMarkup(createElement(() => <>{getServerIcon(profile({ protocol: 's3', providerId: 'minio' }))}</>));
        expect(minio).toContain('minio.png');
        const nextcloud = renderToStaticMarkup(createElement(() => <>{getServerIcon(profile({ protocol: 'webdav', providerId: 'nextcloud' }))}</>));
        expect(nextcloud).toContain('#0082C9');
        expect(nextcloud).not.toBe(renderToStaticMarkup(createElement(WebDavLogo, { size: 20 })));
        const blomp = renderToStaticMarkup(createElement(() => <>{getServerIcon(profile({ protocol: 'swift', providerId: 'blomp' }))}</>));
        expect(blomp).toContain('blomp.png');
    });

    it('a preset without its own logo (custom-s3) still gets the shared S3 bucket glyph', () => {
        const html = renderToStaticMarkup(createElement(() => <>{getServerIcon(profile({ protocol: 's3', providerId: 'custom-s3' }))}</>));
        expect(html).toBe(renderToStaticMarkup(createElement(Bucket, { size: 20 })));
    });
});

describe('light/dark contrast variants for provider logos', () => {
    it('Quotaless renders blue light asset on light themes and white asset on dark themes', () => {
        const html = renderToStaticMarkup(createElement(QuotalessLogo, { size: 24 }));
        expect(html).toContain('/icons/providers/quotaless.png');
        expect(html).toContain('hidden dark:block');
        expect(html).toContain('/icons/providers/quotaless-light.png');
        expect(html).toContain('block dark:hidden');
        expect(existsSync(resolve(__dirname, '../../public/icons/providers/quotaless-light.png'))).toBe(true);
    });

    it('Coritan and TAB.DIGITAL invert to white on dark themes', () => {
        const coritan = renderToStaticMarkup(createElement(CoritanLogo, { size: 24 }));
        const tabdigital = renderToStaticMarkup(createElement(TabDigitalLogo, { size: 24 }));
        expect(coritan).toContain('dark:brightness-0 dark:invert');
        expect(tabdigital).toContain('dark:brightness-0 dark:invert');
    });
});
