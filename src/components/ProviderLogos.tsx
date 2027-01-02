// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Official provider logo SVG components.
 * Each renders at the given `size` (default 24px) preserving aspect ratio.
 */

import React, { useId } from 'react';
import { Bucket } from './connectionMethodIcons';

interface LogoProps {
    size?: number;
    /**
     * Override the fill of a **single-colour** mark, for the rare surface where
     * the brand colour has no contrast (a solid coloured button). Only the marks
     * whose brand form is one flat shape honour it; a multi-colour or gradient
     * mark ignores it on purpose, because recolouring those breaks the brand
     * guidelines every one of these vendors publishes. Put such a mark on a
     * neutral surface instead (see the Google Drive button in `OAuthConnect`).
     */
    color?: string;
}

// Generic S3: the shared `Bucket` glyph from connectionMethodIcons (the same
// one the sidebar S3 filter and the connection-method map wear), so a generic
// S3 profile shows exactly the same mark on every surface, handle included
// (issue #270, Ehud). A lookalike bucket without the handle would leave My
// Servers and its sidebar disagreeing again.
export const S3CategoryLogo: React.FC<LogoProps> = ({ size = 16, color }) => (
    <Bucket size={size} color={color} />
);

// Generic WebDAV: the shared `Globe` glyph (connectionMethodIcons WebDAV), so a
// generic WebDAV profile in My Servers wears the same shape as the sidebar
// WebDAV category and the list badge. Stroke-based like S3BucketLogo, so it
// inherits `currentColor` on every surface.
export const WebDavLogo: React.FC<LogoProps> = ({ size = 16 }) => (
    <svg
        width={size}
        height={size}
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth={2}
        strokeLinecap="round"
        strokeLinejoin="round"
        aria-hidden="true"
    >
        <circle cx="12" cy="12" r="10" />
        <path d="M2 12h20" />
        <path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z" />
    </svg>
);

// Generic OpenStack Swift: three stacked containers in OpenStack red, echoing
// the shared `Boxes` glyph Swift uses in Quick Connect badges (#347). The red
// tells it apart from Blomp's purple preset logo; Blomp keeps its own entry.
export const OpenStackSwiftLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg
        width={size}
        height={size}
        viewBox="0 0 24 24"
        fill="none"
        stroke="#DA4E31"
        strokeWidth={2}
        strokeLinecap="round"
        strokeLinejoin="round"
        aria-hidden="true"
    >
        <rect x="3" y="3" width="7.5" height="7.5" rx="1.5" />
        <rect x="13.5" y="3" width="7.5" height="7.5" rx="1.5" />
        <rect x="8.25" y="13.5" width="7.5" height="7.5" rx="1.5" />
    </svg>
);

// MEGA: red circle with white "M"
export const MegaLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 512 512">
        <path d="M255.999 6C117.931 6 6 117.932 6 256c0 138.07 111.93 250 250 250s250-111.93 250-250C506 117.931 394.07 6 256 6z" fill="#db282e"/>
        <path d="M385.808 344.461a7.693 7.693 0 01-7.693 7.693h-32.692a7.692 7.692 0 01-7.692-7.693V243.9c0-.858-1.036-1.287-1.642-.68l-69.21 69.21c-6.009 6.008-15.749 6.008-21.757 0l-69.21-69.21c-.607-.607-1.643-.178-1.643.68v100.562a7.692 7.692 0 01-7.691 7.693h-32.694a7.693 7.693 0 01-7.693-7.693V167.54a7.693 7.693 0 017.693-7.693h22.475a15.39 15.39 0 0110.878 4.506l86.044 86.043a3.844 3.844 0 005.438 0l86.044-86.043a15.39 15.39 0 0110.879-4.506h22.473a7.693 7.693 0 017.693 7.693v176.922z" fill="#fff"/>
    </svg>
);

// Cloudflare: two-tone cloud
export const CloudflareLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 74.603 74.603">
        <path d="M51.027 53.772l.378-1.33c.459-1.573.288-3.038-.477-4.105-.702-.986-1.872-1.564-3.294-1.637L20.727 46.357c-.18-.009-.333-.09-.423-.226-.09-.136-.117-.317-.054-.488.09-.262.351-.47.621-.48l27.15-.343c3.222-.145 6.705-2.776 7.929-5.977l1.548-4.07c.045-.108.063-.225.063-.343 0-.063-.009-.127-.018-.19C55.797 26.292 48.732 20.35 40.3 20.35c-7.775 0-14.38 5.046-16.747 12.054-1.53-1.149-3.483-1.764-5.589-1.556-3.735.371-6.731 3.391-7.1 7.144-.1.977-.018 1.908.207 2.794C5.978 40.968 1.092 45.986 1.092 52.144c0 .56.045 1.103.117 1.646.036.262.261.452.522.452l49.666.009c.009 0 .009 0 .018 0 .279-.009.531-.2.612-.48z" fill="#f6821f"/>
        <path d="M59.99 35.074c-.252 0-.495.009-.747.018-.045 0-.081.009-.117.027-.126.045-.234.154-.27.29l-1.062 3.671c-.459 1.573-.288 3.038.477 4.105.702.986 1.872 1.564 3.294 1.637l5.732.344c.171.009.315.09.405.226.099.136.117.316.063.488-.09.262-.351.47-.621.48l-5.957.343c-3.231.154-6.723 2.776-7.947 5.977l-.432 1.13c-.081.208.072.425.279.434.009 0 .009 0 .018 0h20.509c.243 0 .459-.163.531-.398.36-1.275.549-2.613.549-4.006 0-8.147-6.587-14.766-14.705-14.766z" fill="#fbad41"/>
    </svg>
);

// Backblaze: flame icon
export const BackblazeLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="#E21E29">
        <path d="M9.3108.0003c.6527 1.3502 1.5666 4.0812-1.3887 7.1738-1.8096 1.8796-3.078 3.8487-2.3496 6.0644.3642 1.1037 1.1864 2.5079 2.8867 2.7852.6107.1008 1.3425-.0006 1.7403-.1406 2.4538-.8544 2.098-3.4138 1.5546-5.0469-.07-.2129-.1915-.7333-.2363-.9238-.3726-1.6023.776-2.6562 1.129-3.8047.028-.0925.0534-.1819.0702-.2715.042-.21.067-.423.0781-.6387 0-1.8264-.9882-2.6303-1.7754-3.5996C10.1794.5643 9.3107.0003 9.3107.0003Zm6.2754 6.0175s-.709.3366-1.2188.8829c-.4454.4818-.8635.8789-1.2949 1.8593-.028.14-.0518.2863-.0742.4375-.2325 1.6416 1.1473 3.1446.7187 5.1895-.112.535-.3554.7123-.7812 1.6367-.5098 1.1065-.383 2.588.3594 3.5293.6723.8488 1.879 1.2321 3.0527.9492 2.1065-.5042 3.0646-2.2822 2.8965-4.2851-.1317-1.58-.8154-2.7536-2.754-4.961-.9607-1.0925-1.6072-2.409-1.5624-3.4062.1373-1.2074.6582-1.832.6582-1.832zM4.8928 15.1936c-.0222.0145-.0439.0614-.0586.1602a.0469.0469 0 0 1-.0059.0195v.01c-.1148.5406-.1649 1.823.1153 2.9687.353 1.4427 1.4175 3.902 4.412 5.129 2.5184 1.0336 5.718.5411 7.8497-1.627.5294-.5435.408-.4897-.4883-.2012v-.002c-1.1121.3558-3.5182.5463-4.7676-1-1.5239-1.8852-.4302-3.3633-1.3574-3.1504-3.6164.8348-5.2667-1.4657-5.5469-2.1016-.0023-.002-.0857-.2487-.1523-.205z"/>
    </svg>
);

// Wasabi: green globe pattern
export const WasabiLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="#01CD3E">
        <path d="M20.483 3.517A11.91 11.91 0 0 0 12 0a11.91 11.91 0 0 0-8.483 3.517A11.91 11.91 0 0 0 0 12a11.91 11.91 0 0 0 3.517 8.483A11.91 11.91 0 0 0 12 24a11.91 11.91 0 0 0 8.483-3.517A11.91 11.91 0 0 0 24 12a11.91 11.91 0 0 0-3.517-8.483Zm1.29 7.387-5.16-4.683-5.285 4.984-2.774 2.615V9.932l4.206-3.994 3.146-2.969c3.163 1.379 5.478 4.365 5.867 7.935zm-.088 2.828a10.632 10.632 0 0 1-1.025 2.951l-2.952-2.668v-3.87Zm-8.183-11.47-2.227 2.103-2.739 2.598v-4.17A9.798 9.798 0 0 1 12 2.155c.513 0 1.007.035 1.502.106zM6.398 13.891l-4.083-3.658a9.744 9.744 0 0 1 1.078-2.987L6.398 9.95zm0-9.968v3.129l-1.75-1.573a8.623 8.623 0 0 1 1.75-1.556Zm-4.189 9.102 5.284 4.736 5.302-4.983 2.74-2.598v3.817l-7.423 7.016a9.823 9.823 0 0 1-5.903-7.988Zm8.306 8.695 5.02-4.754v4.206a9.833 9.833 0 0 1-3.553.654c-.495 0-.99-.035-1.467-.106zm7.176-1.714v-3.11l1.714 1.555a9.604 9.604 0 0 1-1.714 1.555z"/>
    </svg>
);

// Storj: cloud/arc shape
export const StorjLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 45.504 45.504">
        <path d="m 22.752,8.298 c 12.566,0 22.752,10.186 22.752,22.752 0,2.134-0.294,4.198-0.843,6.157 h-4.34 c 0.676-1.927 1.043-3.999 1.043-6.157 0-10.279-8.333-18.612-18.612-18.612 -10.279,0-18.612,8.333-18.612,18.612 0,0.706 0.039,1.403 0.116,2.088 l 25.795,0 c 1.695,0 3.069-1.374 3.069-3.069 0-1.635-1.278-2.971-2.888-3.064 l-0.222-0.005 -1.791,0.001 -0.258-1.772 c-0.376-2.574-2.596-4.51-5.227-4.51 -2.361,0-4.417,1.563-5.07,3.794 l-0.436,1.488 h-2.025 c-1.577,0-2.855,1.278-2.855,2.855 l 0.004,0.143 H 8.21 l 0,-2.187 c 0-3.434 2.474-6.29 5.737-6.882 l 0.29-0.046 0.032-0.068 C 15.802,18.724 18.996,16.627 22.608,16.579 l 0.126,-0.001 c 4.036,0 7.529,2.552 8.855,6.194 l 0.094,0.273 0.1,0.024 c 3.108,0.767 5.422,3.549 5.476,6.88 l 0.001,0.12 c 0,3.636-2.692,6.644-6.192,7.138 H 0.843 C 0.294,35.248 0,33.183 0,31.05 0,18.484 10.186,8.298 22.752,8.298 Z" fill="#0051fe"/>
    </svg>
);

// DigitalOcean: water droplet
export const DigitalOceanLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="#0080FF">
        <path d="M12.04 0C5.408-.02.005 5.37.005 11.992h4.638c0-4.923 4.882-8.731 10.064-6.855a6.95 6.95 0 014.147 4.148c1.889 5.177-1.924 10.055-6.84 10.064v-4.61H7.391v4.623h4.61V24c7.86 0 13.967-7.588 11.397-15.83-1.115-3.59-3.985-6.446-7.575-7.575A12.8 12.8 0 0012.039 0zM7.39 19.362H3.828v3.564H7.39zm-3.563 0v-2.978H.85v2.978z"/>
    </svg>
);

// Oracle Cloud: pill/capsule shape
export const OracleCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 31.4 31.4">
        <path fill="#C74634" d="M9.9 25.6c-5.5 0-9.9-4.4-9.9-9.9s4.4-9.9 9.9-9.9H21.5c5.5 0 9.9 4.4 9.9 9.9s-4.4 9.9-9.9 9.9H9.9m11.3-3.5c3.6 0 6.4-2.9 6.4-6.4s-2.9-6.4-6.4-6.4h-11c-3.6 0-6.4 2.9-6.4 6.4s2.9 6.4 6.4 6.4h11"/>
    </svg>
);

// IDrive e2: blue "e2" text (official logo)
export const IDriveLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 50 50">
        <g transform="translate(-0.026,-7.955)">
            <g style={{fill: '#0071bc'}} transform="matrix(1.377,0,0,1.377,-155.208,-3.477)">
                <path d="m129.4,18.9c-2-1.6-4.6-2.1-6.8-2.1-3.3,0-5.8,1.1-7.5,2.9-1.6,1.8-2.4,4.2-2.4,6.7 0,2.2,0.6,4.6,2.2,6.5 1.6,1.9,4.1,3.2,7.7,3.2 2.9,0,5.2-0.8,6.7-2 1.6-1.2,2.5-2.8,3-4.4l0.2-0.6h-0.6-2.8l-0.1,0.3c-0.4,1.3-1,2.1-2,2.8-1,0.6-2.4,0.9-4.4,0.9-2.1,0-3.7-0.7-4.8-1.8-1-1-1.6-2.3-1.7-3.8h16.7V27c0-3.9-1.4-6.6-3.4-8.1zm-0.2,5.9h-13.1c0.3-1.7,1.2-2.9,2.3-3.7 1.2-0.9,2.8-1.2,4.3-1.2 1.6,0,3.1,0.4,4.3,1.2 1,0.7,1.8,1.9,2.2,3.7z" style={{fill: '#0071bc'}}/>
                <path d="M149,33.3H148.5 138c0.3-0.3,0.6-0.7,1.2-1.2 1-0.7,2.5-1.7,4.8-2.9v0 0c1.3-0.7,2.4-1.4,3.3-2.4 0.9-1,1.4-2.2,1.4-3.9 0-1.4-0.5-3-1.6-4.1-1.1-1.2-2.9-1.9-5.4-1.9-2.4,0-4.2,0.6-5.5,1.8-1.3,1.2-1.9,3-1.9,5.2v0.2 0.5h3.2v-0.6 0 0c0-1,0.2-2,0.8-2.8 0.6-0.8,1.5-1.4,3.5-1.4 1.4,0,2.3,0.3,2.9,0.8 0.6,0.5,0.9,1.2,0.9,2.4 0,1.1-0.3,1.7-1,2.4-0.8,0.7-2.1,1.5-4,2.5v0c-2.8,1.4-4.3,2.8-5.3,4-0.9,1.3-1.2,2.5-1.3,3.5v0 0.2l-0.1,0.5H149Z" style={{fill: '#0071bc'}}/>
            </g>
        </g>
    </svg>
);

// Nextcloud: three connected dots
export const NextcloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="#0082C9">
        <path d="M12.018 6.537c-2.5 0-4.6 1.712-5.241 4.015-.56-1.232-1.793-2.105-3.225-2.105A3.569 3.569 0 0 0 0 12a3.569 3.569 0 0 0 3.552 3.553c1.432 0 2.664-.874 3.224-2.106.641 2.304 2.742 4.016 5.242 4.016 2.487 0 4.576-1.693 5.231-3.977.569 1.21 1.783 2.067 3.198 2.067A3.568 3.568 0 0 0 24 12a3.569 3.569 0 0 0-3.553-3.553c-1.416 0-2.63.858-3.199 2.067-.654-2.284-2.743-3.978-5.23-3.977zm0 2.085c1.878 0 3.378 1.5 3.378 3.378 0 1.878-1.5 3.378-3.378 3.378A3.362 3.362 0 0 1 8.641 12c0-1.878 1.5-3.378 3.377-3.378zm-8.466 1.91c.822 0 1.467.645 1.467 1.468s-.644 1.467-1.467 1.468A1.452 1.452 0 0 1 2.085 12c0-.823.644-1.467 1.467-1.467zm16.895 0c.823 0 1.468.645 1.468 1.468s-.645 1.468-1.468 1.468A1.452 1.452 0 0 1 18.98 12c0-.823.644-1.467 1.467-1.467z"/>
    </svg>
);

// Koofr: PNG (no SVG available), rendered as img
export const KoofrLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/koofr.png"
        alt="Koofr"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// OpenDrive: PNG logo
export const OpenDriveLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/opendrive.png"
        alt="OpenDrive"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Filebase: PNG brand mark (orange), rendered as img like Koofr
export const FilebaseLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/filebase.png"
        alt="Filebase"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Tigris: PNG brand mark (dark tile, white T, green spark), rendered as img like Filebase
export const TigrisLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/tigris.png"
        alt="Tigris"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Coritan: dark-navy PNG brand mark; rendered white on dark themes for contrast
export const CoritanLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/coritan.png"
        alt="Coritan"
        width={size}
        height={size}
        className="dark:brightness-0 dark:invert"
        style={{ objectFit: 'contain' }}
    />
);

// Dosya: black outline on light themes, the official light outline on dark ones.
export const DosyaLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <>
        <img
            src="/icons/providers/dosya-dark.png"
            alt="Dosya"
            width={size}
            height={size}
            className="hidden dark:block"
            style={{ objectFit: 'contain' }}
        />
        <img
            src="/icons/providers/dosya.png"
            alt="Dosya"
            width={size}
            height={size}
            className="block dark:hidden"
            style={{ objectFit: 'contain' }}
        />
    </>
);

// STRG: PNG brand mark, rendered as img like Fastly
export const StrgLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/strg.png"
        alt="STRG"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Telnyx: black mark on light themes, Telnyx Green (media kit) on dark ones.
export const TelnyxLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <>
        <img
            src="/icons/providers/telnyx-dark.png"
            alt="Telnyx"
            width={size}
            height={size}
            className="hidden dark:block"
            style={{ objectFit: 'contain' }}
        />
        <img
            src="/icons/providers/telnyx.png"
            alt="Telnyx"
            width={size}
            height={size}
            className="block dark:hidden"
            style={{ objectFit: 'contain' }}
        />
    </>
);

// Edge Storage: PNG brand mark, rendered as img like Fastly
export const EdgeStorageLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/edge-storage.png"
        alt="Edge Storage"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Altare: PNG brand mark, rendered as img like Fastly
export const AltareLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/altare.png"
        alt="Altare"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Scaleway: brand violet on light themes, white on dark ones (the violet is too dark there).
export const ScalewayLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <>
        <img
            src="/icons/providers/scaleway-dark.png"
            alt="Scaleway"
            width={size}
            height={size}
            className="hidden dark:block"
            style={{ objectFit: 'contain' }}
        />
        <img
            src="/icons/providers/scaleway.png"
            alt="Scaleway"
            width={size}
            height={size}
            className="block dark:hidden"
            style={{ objectFit: 'contain' }}
        />
    </>
);

// Akamai Cloud (Linode): brand blue on light themes, a lighter blue on dark ones.
export const AkamaiCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <>
        <img
            src="/icons/providers/linode-object-storage-dark.png"
            alt="Akamai Cloud"
            width={size}
            height={size}
            className="hidden dark:block"
            style={{ objectFit: 'contain' }}
        />
        <img
            src="/icons/providers/linode-object-storage.png"
            alt="Akamai Cloud"
            width={size}
            height={size}
            className="block dark:hidden"
            style={{ objectFit: 'contain' }}
        />
    </>
);

// GMX: PNG brand mark, rendered as img like Fastly
export const GmxLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/gmx.png"
        alt="GMX"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// mail.com: PNG brand mark, rendered as img like Fastly
export const MailcomLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/mailcom.png"
        alt="mail.com"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Fastly: PNG brand mark, rendered as img like Filebase and Tigris
export const FastlyLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/fastly.png"
        alt="Fastly"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Neon: 48x48 PNG brand mark, rendered as img like Tigris
export const NeonLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/neon.png"
        alt="Neon"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Puter: 48x48 PNG brand mark, rendered as img like Tigris
export const PuterLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/puter.png"
        alt="Puter"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Yandex Cloud: blue arrows logo (for S3 Object Storage preset)
export const YandexCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 32 32" fill="none">
        <path d="M23.8577 27.4311C21.0452 29.3559 17.6544 29.2559 10.8484 29.2965L5.44495 29.2873L8.17863 21.9245L12.2291 21.9168C15.5236 21.9242 17.4894 21.6743 19.0884 20.5299C20.6443 19.4155 21.5921 17.7022 22.7307 14.6107L24.1462 10.8156L32.0001 10.8125L30.115 15.8605C27.7255 22.2493 26.6403 25.4633 23.8577 27.4311Z" fill="#2A9FFF"/>
        <path d="M8.14237 4.60817C10.9549 2.6834 14.3457 2.78337 21.1517 2.74284L26.5552 2.75196L23.8215 10.1148L19.771 10.1225C16.4765 10.1151 14.5107 10.365 12.9117 11.5094C11.3558 12.6238 10.408 14.3371 9.26946 17.4286L7.85397 21.2237L3.05176e-05 21.2268L1.88517 16.1788C4.27457 9.79003 5.3598 6.57599 8.14237 4.60817Z" fill="#2A9FFF"/>
    </svg>
);

// Yandex Disk: official blue UFO hat logo (PNG from yastatic.net)
export const YandexDiskLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/yandex-disk.png"
        alt="Yandex Disk"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// GitLab: Tanuki fox mark
export const GitLabLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 25 24" fill="none">
        <path d="m24.507 9.5-.034-.09L21.082.562a.896.896 0 0 0-1.694.091l-2.29 7.01H7.825L5.535.653a.898.898 0 0 0-1.694-.09L.451 9.411.416 9.5a6.297 6.297 0 0 0 2.09 7.278l.012.01.03.022 5.16 3.867 2.56 1.935 1.554 1.176a1.051 1.051 0 0 0 1.268 0l1.555-1.176 2.56-1.935 5.197-3.89.014-.01A6.297 6.297 0 0 0 24.507 9.5Z" fill="#E24329"/>
        <path d="m24.507 9.5-.034-.09a11.44 11.44 0 0 0-4.56 2.051l-7.447 5.632 4.742 3.584 5.197-3.89.014-.01A6.297 6.297 0 0 0 24.507 9.5Z" fill="#FC6D26"/>
        <path d="m7.707 20.677 2.56 1.935 1.555 1.176a1.051 1.051 0 0 0 1.268 0l1.555-1.176 2.56-1.935-4.743-3.584-4.755 3.584Z" fill="#FCA326"/>
        <path d="M5.01 11.461a11.43 11.43 0 0 0-4.56-2.05L.416 9.5a6.297 6.297 0 0 0 2.09 7.278l.012.01.03.022 5.16 3.867 4.745-3.584-7.444-5.632Z" fill="#FC6D26"/>
    </svg>
);

// GitHub: Octocat mark
export const GitHubLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="currentColor">
        <path d="M12 0c-6.626 0-12 5.373-12 12 0 5.302 3.438 9.8 8.207 11.387.599.111.793-.261.793-.577v-2.234c-3.338.726-4.033-1.416-4.033-1.416-.546-1.387-1.333-1.756-1.333-1.756-1.089-.745.083-.729.083-.729 1.205.084 1.839 1.237 1.839 1.237 1.07 1.834 2.807 1.304 3.492.997.107-.775.418-1.305.762-1.604-2.665-.305-5.467-1.334-5.467-5.931 0-1.311.469-2.381 1.236-3.221-.124-.303-.535-1.524.117-3.176 0 0 1.008-.322 3.301 1.23.957-.266 1.983-.399 3.003-.404 1.02.005 2.047.138 3.006.404 2.291-1.552 3.297-1.23 3.297-1.23.653 1.653.242 2.874.118 3.176.77.84 1.235 1.911 1.235 3.221 0 4.609-2.807 5.624-5.479 5.921.43.372.823 1.102.823 2.222v3.293c0 .319.192.694.801.576 4.765-1.589 8.199-6.086 8.199-11.386 0-6.627-5.373-12-12-12z"/>
    </svg>
);

// Box: blue box logo (centered in square viewBox)
export const BoxLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 40 40">
        <g transform="translate(0, 9.2)">
            <path d="M39.7 19.2c.5.7.4 1.6-.2 2.1-.7.5-1.7.4-2.2-.2l-3.5-4.5-3.4 4.4c-.5.7-1.5.7-2.2.2-.7-.5-.8-1.4-.3-2.1l4-5.2-4-5.2c-.5-.7-.3-1.7.3-2.2.7-.5 1.7-.3 2.2.3l3.4 4.5L37.3 7c.5-.7 1.4-.8 2.2-.3.7.5.7 1.5.2 2.2L35.8 14l3.9 5.2zm-18.2-.6c-2.6 0-4.7-2-4.7-4.6 0-2.5 2.1-4.6 4.7-4.6s4.7 2.1 4.7 4.6c-.1 2.6-2.2 4.6-4.7 4.6zm-13.8 0c-2.6 0-4.7-2-4.7-4.6 0-2.5 2.1-4.6 4.7-4.6s4.7 2.1 4.7 4.6c0 2.6-2.1 4.6-4.7 4.6zM21.5 6.4c-2.9 0-5.5 1.6-6.8 4-1.3-2.4-3.9-4-6.9-4-1.8 0-3.4.6-4.7 1.5V1.5C3.1.7 2.4 0 1.6 0 .7 0 0 .7 0 1.5v12.6c.1 4.2 3.5 7.5 7.7 7.5 3 0 5.6-1.7 6.9-4.1 1.3 2.4 3.9 4.1 6.8 4.1 4.3 0 7.8-3.4 7.8-7.7.1-4.1-3.4-7.5-7.7-7.5z" fill="#0061D5"/>
        </g>
    </svg>
);

// pCloud: teal cloud with "P"
export const PCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 50 50" fill="none">
        <g transform="translate(0,9)">
            <path d="m 50,24 c 0,-2.5 -1.2,-4.8 -3,-6.2 -0.7,1.4 -2,2.6 -3.5,3.2 2.1,-1.1 3.6,-3.4 3.6,-6 0,-3.7 -3,-6.7 -6.7,-6.7 -0.3,0 -0.5,0 -0.8,0 0.9,2 1.4,4.2 1.4,6.6 0,0.2 0,0.3 0,0.5 C 40.7,6.9 33.7,0 25,0 16.3,0 9.3,6.9 9,15.4 9,15.3 9,15.1 9,15 9,12.6 9.5,10.4 10.4,8.4 4.5,9.2 0,14.1 0,20.2 0,26.7 5.4,32 11.9,32 H 42.1 C 46.5,31.9 50,28.4 50,24 Z" fill="#17BED0"/>
            <circle cx="25" cy="16" r="11.2" fill="none" stroke="#ffffff" strokeWidth="1.6"/>
            <text x="22" y="20.5" fill="#ffffff" fontSize="13" fontWeight="bold" fontFamily="Arial,sans-serif">P</text>
        </g>
    </svg>
);

// Azure: Microsoft Azure logo
export const AzureLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 18 18" fill="none">
        <path d="M5.33492 1.37491C5.44717 1.04229 5.75909 0.818359 6.11014 0.818359H11.25L5.91513 16.6255C5.80287 16.9581 5.49095 17.182 5.13991 17.182H1.13968C0.579936 17.182 0.185466 16.6325 0.364461 16.1022L5.33492 1.37491Z" fill="url(#azure_s0)"/>
        <path d="M13.5517 11.4546H5.45126C5.1109 11.4546 4.94657 11.8715 5.19539 12.1037L10.4005 16.9618C10.552 17.1032 10.7515 17.1819 10.9587 17.1819H15.5453L13.5517 11.4546Z" fill="#0078D4"/>
        <path d="M6.11014 0.818359C5.75909 0.818359 5.44717 1.04229 5.33492 1.37491L0.364461 16.1022C0.185466 16.6325 0.579936 17.182 1.13968 17.182H5.13991C5.49095 17.182 5.80287 16.9581 5.91513 16.6255L6.90327 13.6976L10.4005 16.9617C10.552 17.1032 10.7515 17.1818 10.9588 17.1818H15.5454L13.5517 11.4545H7.66032L11.25 0.818359H6.11014Z" fill="url(#azure_s1)"/>
        <path d="M12.665 1.37478C12.5528 1.04217 12.2409 0.818237 11.8898 0.818237H6.16254C6.51358 0.818237 6.82551 1.04217 6.93776 1.37478L11.9082 16.1021C12.0872 16.6324 11.6927 17.1819 11.133 17.1819H16.8603C17.42 17.1819 17.8145 16.6324 17.6355 16.1021L12.665 1.37478Z" fill="url(#azure_s2)"/>
        <defs>
            <linearGradient id="azure_s0" x1="6.075" y1="1.385" x2="0.738" y2="17.151" gradientUnits="userSpaceOnUse"><stop stopColor="#114A8B"/><stop offset="1" stopColor="#0669BC"/></linearGradient>
            <linearGradient id="azure_s1" x1="10.34" y1="11.456" x2="9.107" y2="11.873" gradientUnits="userSpaceOnUse"><stop stopOpacity="0.3"/><stop offset="0.071" stopOpacity="0.2"/><stop offset="0.321" stopOpacity="0.1"/><stop offset="0.623" stopOpacity="0.05"/><stop offset="1" stopOpacity="0"/></linearGradient>
            <linearGradient id="azure_s2" x1="9.459" y1="1.385" x2="15.317" y2="16.993" gradientUnits="userSpaceOnUse"><stop stopColor="#3CCBF4"/><stop offset="1" stopColor="#2892DF"/></linearGradient>
        </defs>
    </svg>
);

// Filen: connected dots circuit pattern (official logo)
export const FilenLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 2133.89 2133.89">
        <circle cx="1066.95" cy="1066.95" r="1066.95" fill="#1E88E5"/>
        <path fillRule="evenodd" d="M1066.95,0C477.73,0,0,477.73,0,1066.95s477.73,1066.95,1066.95,1066.95,1066.95-477.73,1066.95-1066.95S1656.21,0,1066.95,0ZM498.58,329.87h665.24c22.95-36.62,63.76-60.98,110.34-60.98,71.84,0,130.25,58.16,130.25,130.25s-58.42,130.04-130.25,130.04c-47.31,0-88.76-25.26-111.49-63.03H426.74v1272.58c0,1.41,0,2.31-.21,3.72,65.6,62.14,140,114.74,221.15,155.77v-553.07c0-1.15.21-2.09.21-3.25s.21-2.09.47-3.25.47-2.09.68-3.25c.21-1.15.47-2.09.68-3.25.21-1.15.68-2.09.94-3.25s.68-2.09,1.15-3.25.94-2.09,1.15-3.03c.47-1.15.94-2.09,1.41-3.03s1.15-1.84,1.41-3.03c.47-1.15,1.15-1.84,1.62-2.78.68-.94,1.15-1.84,1.62-2.78.68-.94,1.41-1.62,1.84-2.78.68-.94,1.41-1.62,1.84-2.56.68-.94,1.41-1.62,2.09-2.56s1.41-1.62,2.09-2.31,1.41-1.41,2.31-2.31c.94-.68,1.62-1.41,2.56-2.09s1.62-1.41,2.56-2.09,1.62-1.41,2.56-1.84c.94-.68,1.84-1.41,2.78-1.62.94-.68,1.84-1.15,2.78-1.62,1.15-.47,1.84-1.15,3.03-1.41s1.84-.94,3.03-1.41c1.15-.47,2.09-.94,3.03-1.41,1.15-.47,2.09-.68,3.25-1.15s2.09-.68,3.25-.94,2.09-.68,3.25-.94c1.15-.21,2.09-.47,3.25-.68s2.09-.47,3.25-.47,2.09-.21,3.25-.47c1.15,0,2.09-.21,3.25-.21h229.95c22.95-36.62,63.76-60.98,110.34-60.98,71.84,0,130.25,58.16,130.25,130.25s-58.16,130.25-130.25,130.25c-47.31,0-88.76-25.26-111.49-63.03h-159.23v528.02c0,3.03-.21,6.03-.68,9.06,89.96,28.29,185.42,43.8,284.18,43.8,88.55,0,174.31-12.26,255.42-35.47v-705.12c-36.41-22.95-60.51-63.5-60.51-109.87,0-71.84,58.16-130.25,130.25-130.25s130.25,58.16,130.25,130.25c0,47.52-25.51,89.23-63.76,111.96v652.3c62.61-28.97,121.45-64.91,175.72-106.62v-659.95c0-1.15.21-2.09.21-3.25s.21-2.09.47-3.25c.21-1.15.47-2.09.68-3.25s.47-2.09.68-3.25.68-2.09.94-3.25c.47-1.15.68-2.09,1.15-3.25s.68-2.09,1.15-3.25.94-2.09,1.41-3.03,1.15-1.84,1.41-3.03c.47-1.15,1.15-1.84,1.62-2.78s1.15-1.84,1.62-2.78c.68-.94,1.41-1.84,1.84-2.78s1.41-1.62,1.84-2.56c.68-.94,1.41-1.62,2.09-2.56s1.41-1.62,2.31-2.31,1.41-1.41,2.31-2.31c.94-.68,1.62-1.41,2.56-2.09s1.62-1.41,2.56-2.09c.94-.68,1.62-1.41,2.78-1.84.94-.68,1.84-1.41,2.78-1.62.94-.47,1.84-1.15,2.78-1.62.94-.68,1.84-1.15,3.03-1.41,1.15-.47,1.84-.94,3.03-1.41s2.09-.94,3.03-1.41c1.15-.47,2.09-.94,3.25-1.15,1.15-.47,2.09-.68,3.25-.94s2.09-.47,3.25-.94c1.15-.21,2.09-.47,3.25-.68,1.15-.21,2.09-.21,3.25-.47s2.09-.21,3.25-.21,2.09-.21,3.25-.21h296.7v-12.99c0-232.94-85.55-445.97-227.18-609.18v292.99c0,1.15-.21,2.09-.21,3.46s-.21,2.09-.47,3.25c-.21,1.15-.47,2.09-.68,3.25s-.47,2.09-.68,3.25-.68,2.09-.94,3.25c-.47,1.15-.68,2.09-1.15,3.25s-.94,2.09-1.41,3.25c-.47,1.15-.94,2.09-1.41,3.03-.47,1.15-1.15,1.84-1.41,3.03s-1.15,1.84-1.62,3.03c-.68,1.15-1.15,1.84-1.62,2.78-.68.94-1.41,1.84-1.84,2.78-.68.94-1.41,1.62-2.09,2.56s-1.41,1.62-2.09,2.56-1.41,1.62-2.31,2.31-1.62,1.41-2.31,2.31c-.94.94-1.62,1.41-2.56,2.09s-1.62,1.41-2.56,2.09-1.62,1.41-2.78,1.84c-.94.68-1.84,1.41-2.78,1.62-1.15.68-1.84,1.15-3.03,1.62s-1.84,1.15-3.03,1.41c-1.15.47-2.09.94-3.03,1.41-1.15.47-2.09.94-3.25,1.41s-2.09.68-3.25,1.15-2.09.68-3.25.94-2.09.47-3.25.68c-1.15.21-2.09.47-3.25.68-1.15.21-2.09.21-3.46.47s-2.09.21-3.46.21h-922.21v138.37c38.03,22.73,63.29,64.19,63.29,111.71,0,71.84-58.16,130.25-130.25,130.25s-129.83-58.42-129.83-130.51c0-46.37,24.1-87.14,60.51-110.08v-211.41c0-1.15.21-2.09.21-3.25s.21-2.09.47-3.25.47-2.09.68-3.25.47-2.09.68-3.25.68-2.09.94-3.25.68-2.09,1.15-3.25.94-2.09,1.15-3.03c.47-1.15.94-2.09,1.41-3.03s1.15-1.84,1.41-3.03c.47-1.15,1.15-1.84,1.62-3.03.68-1.15,1.15-1.84,1.62-2.78.68-.94,1.41-1.84,1.84-2.78.68-.94,1.41-1.62,1.84-2.56.68-.94,1.41-1.62,2.09-2.56s1.41-1.62,2.09-2.31l2.31-2.31c.94-.94,1.62-1.41,2.56-2.09s1.62-1.41,2.56-2.09,1.62-1.41,2.56-1.84c.94-.68,1.84-1.41,2.78-1.62.94-.68,1.84-1.15,2.78-1.62,1.15-.47,1.84-1.15,3.03-1.41s1.84-.94,3.03-1.41,2.09-.94,3.03-1.41c1.15-.47,2.09-.94,3.25-1.15s2.09-.68,3.25-.94,2.09-.68,3.25-.94,2.09-.47,3.25-.68c1.15-.21,2.09-.47,3.25-.47s2.09-.21,3.25-.21,2.09-.21,3.25-.21h920.71v-342.52c0-2.09,0-4.19.21-6.24-157.18-121.92-353.97-194.01-567.9-194.01s-411.45,72.31-568.58,193.8h-.13ZM136.07,1066.95c0-189.83,56.79-366.49,154.36-513.45v1027.08c-97.61-147.18-154.36-323.84-154.36-513.67h0v.04ZM1985.82,1216h-215.55v460.33c111.02-127.48,187.52-285.59,215.55-460.33Z" fill="#ffffff"/>
    </svg>
);

// Internxt: blue shield with X pattern (zero-knowledge cloud)
export const InternxtLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 32 32" fill="none">
        <rect width="32" height="32" rx="7" fill="#0066FF"/>
        <path d="M9 9l14 14M23 9L9 23" stroke="#fff" strokeWidth="3.5" strokeLinecap="round"/>
    </svg>
);

// Proton Drive: generic cloud mark. Proton forbids third-party use of its
// logos, trademarks, and design elements (Drive SDK README, Product and
// legal requirements). Keep this swap in this file.
// Proton Drive: a generic purple folder drawn for AeroFTP, not Proton's logo.
// Proton's rules for third-party apps forbid its logo and trademarks, so this
// only recalls the product's colour, like the other provider icons, and the
// connection screen states that AeroFTP is not affiliated with Proton.
export const ProtonDriveLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/protondrive.svg"
        alt="Proton Drive"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Jianguoyun / Nutstore: acorn icon (PNG, no SVG available)
export const JianguoyunLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/jianguoyun.png"
        alt="Jianguoyun"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// InfiniCLOUD: orange infinity loop (official logo)
export const InfiniCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 45.197 45.197">
        <path fill="#EF8200" d="m10.8,16.166c-1.7,0-3.5,0.4-5,1.3-4.4,2.5-6.7,7.7-5.4,12.6 1.3,5,5.9,8.4,11.2,8.4h5.1l-4-6.2c-0.6-0.8-0.9-1-1.5-1v0c-2.1,0-3.9-1.8-3.9-4 0-1.5,0.9-2.9,2.2-3.6 0.4-0.2,0.8-0.3,1.3-0.3 1.3,0,1.9,0.3,3.6,3.1 0.4,0.6,0.7,1.2,1,1.8l0.1,0.1c2.2,4.2,5.3,10,13.9,10 4.4,0,8.5-1.8,11.5-4.9 3-3.2,4.6-7.3,4.3-11.7-0.4-7.9-6.6-14.3-14.4-14.9-5.9-0.5-11,1.9-14.2,6.7l5.3,3.1c0.6,0.3,1.3,0.2,1.7-0.2 1.5-1.6,3.2-2.3,5.8-2.3 2.4,0,4.7,1,6.4,2.8 1.6,1.8,2.4,4.2,2.1,6.6-0.3,2.4-1.5,4.5-3.5,5.9-2,1.5-4.5,2-6.9,1.5-2.7-0.6-3.8-2.4-5.6-5.9-0.4-0.7-0.8-1.5-1.2-2.2-2.1-3.5-4.7-6.7-9.9-6.7"/>
    </svg>
);

// Alibaba Cloud: orange brackets (official logo)
export const AlibabaOSSLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24">
        <path d="M14.752 4.64h5.274C22.242 4.64 24 6.475 24 8.691V15.8a3.947 3.947 0 01-3.974 3.975h-5.274l1.299-1.835 3.822-1.222c.688-.23 1.146-.918 1.146-1.605v-5.81c0-.687-.458-1.375-1.146-1.605L16.05 6.475l-1.3-1.835zM2.98 15.111c0 .688.46 1.376 1.147 1.606l3.822 1.146 1.3 1.835H3.974A3.947 3.947 0 010 15.723V8.69c0-2.216 1.758-4.05 3.975-4.05h5.273L7.95 6.474 4.127 7.697c-.688.23-1.146.918-1.146 1.606v5.808z" fill="#FF6A00"/>
        <path d="M16.051 11.213H8.025v1.835h8.026v-1.835z" fill="#FF6A00"/>
    </svg>
);

// Tencent Cloud: three-color cloud (official logo)
export const TencentCOSLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24">
        <path d="M20.048 17.142c-.354.35-1.061.875-2.3.875-.53 0-1.149 0-1.414 0-.354 0-3.007 0-6.191 0 2.3-2.186 4.245-4.023 4.422-4.198.177-.175.619-.612 1.061-1.037.885-.787 1.592-.875 2.211-.875.885 0 1.592.35 2.211.875 1.238 1.137 1.238 3.148 0 4.36zM21.552 11.457c-.885-.962-2.211-1.574-3.626-1.574-1.238 0-2.3.437-3.272 1.137-.354.35-.884.7-1.327 1.225-.354.35-7.96 7.696-7.96 7.696.443.087.973.087 1.415.087s8.843 0 9.197 0c.708 0 1.238 0 1.769-.087 1.15-.088 2.3-.525 3.272-1.4 2.034-1.924 2.034-5.16 0-7.084z" fill="#00A3FF"/>
        <path d="M9.17 10.932c-.973-.7-1.946-1.05-3.095-1.05-1.415 0-2.742.613-3.626 1.575-1.946 2.011-1.946 5.16 0 7.171.884.787 1.769 1.225 2.83 1.312l2.034-1.924c-.354 0-.796 0-1.15 0-1.15-.087-1.857-.437-2.3-.875-1.238-1.224-1.238-3.148-.088-4.373.619-.612 1.327-.875 2.211-.875.531 0 1.327.088 2.123.875.354.35 1.327 1.05 1.68 1.4h.089l1.327-1.312v-.088c-.619-.612-1.592-1.399-2.034-1.836z" fill="#00C8DC"/>
        <path d="M18.456 8.745c-.973-2.623-3.538-4.46-6.456-4.46-3.449 0-6.191 2.536-6.722 5.685.266 0 .531-.088.885-.088s.796.088 1.15.088c.442-2.187 2.388-3.761 4.687-3.761 1.946 0 3.626 1.137 4.422 2.799 0 0 .089.087.089 0 .619-.088 1.327-.263 1.946-.263z" fill="#006EFF"/>
    </svg>
);

// Google Cloud Storage: multicolor cloud
export const GoogleCloudStorageLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 97.75 78.62">
        <path d="M62.21 21.73l3.13.06 8.53-8.51.42-3.6a38.2 38.2 0 0 0-62.3 18.57c.88-.64 2.88-.16 2.88-.16l17-2.8s.88-1.44 1.31-1.35a21.19 21.19 0 0 1 29-2.21z" fill="#ea4335"/>
        <path d="M85.79 28.27a38.32 38.32 0 0 0-11.54-18.6l-12 12a21.2 21.2 0 0 1 7.92 16.53v2.19a10.63 10.63 0 1 1 0 21.25h-21.3l-2.12 2.14v12.73l2.12 2.12h21.25a27.61 27.61 0 0 0 15.67-50.36z" fill="#4285f4"/>
        <path d="M27.62 78.63h21.25v-17H27.62a10.54 10.54 0 0 1-4.38-1l-3.06.94-8.51 8.55-.74 2.88a27.47 27.47 0 0 0 16.69 5.63z" fill="#34a853"/>
        <path d="M27.62 23.39A27.61 27.61 0 0 0 10.94 73l12.32-12.32a10.62 10.62 0 1 1 14-14l12.36-12.36a27.6 27.6 0 0 0-22-10.93z" fill="#fbbc04"/>
    </svg>
);

// Google Drive: official 2026 gradient triangle (from workspace.google.com brand assets)
export const GoogleDriveLogo: React.FC<LogoProps> = ({ size = 24 }) => {
    const maskId = useId();
    const g1 = useId();
    const g2 = useId();
    const g3 = useId();
    return (
        <svg width={size} height={size} viewBox="0 0 192 192" fill="none">
            <mask id={maskId} width="168" height="154" x="12" y="18" maskUnits="userSpaceOnUse" style={{ maskType: 'alpha' }}>
                <path fill="#b43333" d="M63.09 37c14.626-25.333 51.193-25.334 65.819 0l45.033 78c14.626 25.334-3.657 57.001-32.91 57.001H50.967c-29.253 0-47.536-31.667-32.91-57.001z" />
            </mask>
            <g mask={`url(#${maskId})`}>
                <path fill={`url(#${g1})`} d="M206.905 172.02h-91.888l-19.015-32.934 45.944-79.578z" />
                <path fill={`url(#${g2})`} d="M-14.919 172.006 50.04 59.494v.002L31.032 92.422h38.02L115 172.004l-129.918.001z" />
                <path fill={`url(#${g3})`} d="M96.007-20.085 141.954 59.5l-19.011 32.928H31.048z" />
            </g>
            <defs>
                <linearGradient id={g1} x1="193.6" x2="103.09" y1="165.6" y2="111.21" gradientUnits="userSpaceOnUse">
                    <stop offset=".09" stopColor="#ffe921" />
                    <stop offset="1" stopColor="#fec700" />
                </linearGradient>
                <linearGradient id={g2} x1="114.4" x2="15.53" y1="181.61" y2="121.8" gradientUnits="userSpaceOnUse">
                    <stop offset=".15" stopColor="#a9a8ff" />
                    <stop offset=".33" stopColor="#6d97ff" />
                    <stop offset=".48" stopColor="#3186ff" />
                </linearGradient>
                <linearGradient id={g3} x1="128.88" x2="28.7" y1="37.88" y2="84.64" gradientUnits="userSpaceOnUse">
                    <stop offset=".55" stopColor="#0ebc5f" />
                    <stop offset=".85" stopColor="#78c9ff" />
                </linearGradient>
            </defs>
        </svg>
    );
};

// PixelUnion: PNG logo (scaled up 1.4x like other PNG logos)
export const PixelUnionLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/pixelunion.png"
        width={Math.round(size * 1.4)}
        height={Math.round(size * 1.4)}
        alt="PixelUnion"
        style={{ objectFit: 'contain' }}
    />
);

// Twake Drive (Linagora): official mark supplied by the owner
export const TwakeLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/twake.svg"
        alt="Twake Drive"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Immich: multi-color star/pinwheel
export const ImmichLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 512 512">
        <path d="M238.8 155.5c33.5 29.7 60.5 61.5 77.9 91.5 29.9-53.4 49.8-116.9 50.1-157.3v-.8c0-59.8-59.7-83.1-111.1-83.1S144.6 29 144.6 88.8V92c28.7 12.8 62.6 35.6 94.2 63.5" fill="#fa2921" />
        <path d="M55.9 318.6c21-23.3 53.1-48.6 89.4-69.9 38.6-22.7 77.2-38.6 111.1-45.8-41.6-44.9-95.8-83.5-134.1-96.2-.3-.1-.5-.2-.7-.2-57-18.7-97.6 30.9-113.5 79.8S-4.1 299.1 52.8 317.6c.8.2 1.8.6 3.1 1" fill="#ed79b5" />
        <path d="M503.9 185.4C488 136.6 447.4 87 390.5 105.5c-.8.3-1.8.6-3.1 1-3.3 31.2-14.4 70.5-31.2 109.1-17.9 41.1-39.8 76.6-62.9 102.4 60 11.9 126.5 11.3 165.1-1 .3-.1.5-.2.7-.2 57-18.6 60.6-82.5 44.8-131.4" fill="#ffb400" />
        <path d="M205 366.3c-9.7-43.7-12.8-85.3-9.3-119.8-55.5 25.7-109 65.3-133 97.8-.2.2-.3.4-.5.6-35.2 48.4-.6 102.3 41 132.5s103.5 46.4 138.7-1.9c.5-.7 1.1-1.5 1.9-2.6-15.6-27.1-29.7-65.5-38.8-106.6" fill="#1e83f7" />
        <path d="M448.8 341.9c-30.7 6.5-71.5 8.1-113.4 4-44.6-4.3-85.1-14.2-116.8-28.2 7.2 60.8 28.4 123.8 51.9 156.7.2.2.3.4.5.6 35.2 48.4 97.1 32.2 138.7 1.9 41.6-30.2 76.2-84.1 41-132.5-.5-.6-1.1-1.4-1.9-2.5" fill="#18c249" />
    </svg>
);

// Google Photos: four-color pinwheel
export const GooglePhotosLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 48 48">
        <path fill="#ffc107" d="M24,22.5C24,16.701,19.299,12,13.5,12S3,16.701,3,22.5c0,0,0,0.339,0,0.5c0,0.552,0.448,1,1,1 s20,0,20,0s0-0.448,0-1C24,22.839,24,22.5,24,22.5z" />
        <path fill="#4caf50" d="M22.5,24C16.701,24,12,28.701,12,34.5S16.701,45,22.5,45c0,0,0.339,0,0.5,0c0.552,0,1-0.448,1-1 s0-20,0-20s-0.448,0-1,0C22.839,24,22.5,24,22.5,24z" />
        <path fill="#1976d2" d="M24,25.5C24,31.299,28.701,36,34.5,36S45,31.299,45,25.5c0,0,0-0.339,0-0.5c0-0.552-0.448-1-1-1 s-20,0-20,0s0,0.448,0,1C24,25.161,24,25.5,24,25.5z" />
        <path fill="#ff3d00" d="M25.5,24C31.299,24,36,19.299,36,13.5S31.299,3,25.5,3c0,0-0.339,0-0.5,0c-0.552,0-1,0.448-1,1 s0,20,0,20s0.448,0,1,0C25.161,24,25.5,24,25.5,24z" />
    </svg>
);

// Dropbox: blue diamond shape
export const DropboxLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 43 40" fill="#0061ff">
        <path d="M12.5 0L0 8.1l8.5 6.9 12.5-8.2L12.5 0zM0 22l12.5 8.1 8.5-6.8-12.5-8.2L0 22zm21 1.3l8.5 6.8L42 22l-8.5-6.9-12.5 8.2zm21-15.2L29.5 0 21 6.8l12.5 8.2L42 8.1zM21.1 24.4l-8.6 6.9-3.9-2.6v2.9l12.5 7.5 12.5-7.5v-2.9l-3.9 2.6-8.6-6.9z" />
    </svg>
);

// DriveHQ: PNG cloud drive icon (scaled up 1.4x to compensate for PNG padding)
export const DriveHQLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/drivehq.png"
        alt="DriveHQ"
        width={Math.round(size * 1.4)}
        height={Math.round(size * 1.4)}
        style={{ objectFit: 'contain' }}
    />
);

// OneDrive: official Microsoft cloud mark (2025-present brand). One flat shape,
// so `color` can restate it in a single other colour without distorting it.
export const OneDriveLogo: React.FC<LogoProps> = ({ size = 24, color = '#0078D4' }) => (
    <svg width={size} height={size} viewBox="0 0 24 24" fill={color}>
        <path d="M19.35 10.04C18.67 6.59 15.64 4 12 4 9.11 4 6.61 5.64 5.36 8.04 2.35 8.36 0 10.91 0 14c0 3.31 2.69 6 6 6h13c2.76 0 5-2.24 5-5 0-2.64-2.05-4.78-4.65-4.96z" />
    </svg>
);

// FileLu: PNG logo
export const FileLuLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/filelu.png"
        alt="FileLu"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Felicloud: blue cloud outline (Nextcloud-based, EU)
export const FeliCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/felicloud.png"
        alt="Felicloud"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Murena Workspace: official favicon (Nextcloud-based, EU)
export const MurenaLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/murena.png"
        alt="Murena"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// TAB.DIGITAL: teal + charcoal arrows; rendered white on dark themes for contrast
export const TabDigitalLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/tabdigital.png"
        alt="TAB.DIGITAL"
        width={size}
        height={size}
        className="dark:brightness-0 dark:invert"
        style={{ objectFit: 'contain' }}
    />
);

// S3Drive: Storj-backed S3 client, official logo
export const S3DriveLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/s3drive.png"
        alt="S3Drive"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// Blomp: purple smiling cloud (OpenStack Swift, 40 GB free)
export const BlompLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img
        src="/icons/providers/blomp.png"
        alt="Blomp"
        width={size}
        height={size}
        style={{ objectFit: 'contain' }}
    />
);

// 4shared: blue "4" logo
export const FourSharedLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 400 400">
        <path d="M 333.33333,233.33333 V 20 H 240 L 0,233.33333 V 300 h 253.33333 v 80 h 80 V 300 H 400 v -66.66667 z m -80,0 H 93.333333 L 253.33333,86.666667 Z" fill="#008bf6"/>
    </svg>
);

// Seafile: orange cloud logo (open-source file sync)
export const SeafileLogo: React.FC<LogoProps> = ({ size = 24 }) => {
    const gradId = useId();
    return (
        <svg width={size} height={size} viewBox="0 0 55.239 55.239">
            <defs>
                <linearGradient id={gradId} x1="0" y1="0" x2="1" y2="0" gradientUnits="userSpaceOnUse" gradientTransform="matrix(0,35.588,-35.588,0,27.616,9.831)">
                    <stop offset="0" stopColor="#fad956"/><stop offset="1" stopColor="#ffa10f"/>
                </linearGradient>
            </defs>
            <path d="m 0,25.371 c 0,-0.92 0.746,-1.658 1.667,-1.658 0.439,0 0.829,0.174 1.128,0.448 -0.008,-0.149 -0.017,-0.29 -0.017,-0.439 0,-3.076 2.487,-5.564 5.564,-5.564 0.796,0 1.55,0.166 2.239,0.473 -0.008,-0.158 -0.017,-0.315 -0.017,-0.464 0,-4.61 3.731,-8.341 8.341,-8.341 4.577,0 8.291,3.69 8.341,8.258 -1.509,1.327 -2.711,3.001 -3.482,4.892 -1.492,-0.929 -3.25,-1.484 -5.132,-1.484 -3.88,0 -7.23,2.206 -8.797,5.539 H 3.889 1.667 C 0.746,27.013 0,26.292 0,25.371 Z M 43.92,20.388 c -2.065,-2.065 -4.909,-3.341 -8.059,-3.341 -5.746,0 -10.505,4.254 -11.285,9.792 -1.418,-1.89 -3.681,-3.118 -6.227,-3.118 -4.303,0 -7.786,3.491 -7.786,7.786 0,1.252 0.298,2.429 0.821,3.482 -2.703,0.547 -4.71,2.645 -4.71,5.141 0,2.919 2.736,5.282 6.119,5.282 1.492,0 2.861,-0.464 3.922,-1.235 l 12.512,-12.305 c 1.385,-1.269 3.225,-2.04 5.248,-2.04 4.229,0 7.67,3.375 7.786,7.578 0,0 0,-0.008 -0.008,-0.008 0.066,1.244 -0.58,2.496 -1.774,3.184 -1.667,0.962 -3.756,0.448 -4.668,-1.136 -0.92,-1.592 -0.315,-3.657 1.352,-4.618 0.39,-0.224 0.796,-0.365 1.211,-0.439 -0.357,-0.075 -0.73,-0.108 -1.111,-0.108 -3.068,0 -5.564,2.487 -5.564,5.564 0,3.076 2.487,5.564 5.564,5.564 0.133,0 0.274,-0.008 0.406,-0.017 l -0.008,-0.017 0.158,-0.017 h 10.92 v 0.041 c 3.341,-0.149 6.5,-3.225 6.5,-6.973 0,-3.839 -3.283,-6.973 -7.122,-6.973 -0.008,0 -0.008,0 -0.017,0 -0.622,1.111 -1.376,1.758 -2.23,2.454 0.895,-1.633 1.41,-3.491 1.41,-5.481 -0.019,-3.141 -1.296,-5.977 -3.36,-8.042 z" fill={`url(#${gradId})`}/>
        </svg>
    );
};

// CloudMe: cloud icon (Swedish cloud storage)
export const CloudMeLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 105.834 105.833">
        <path fill="#00AEEF" d="M 150.626,95.663 C 155.735,85.266 143.218,80.154 143.218,80.154 131.588,73.455 123.48,84.207 123.48,84.207 119.428,63.237 83.477,72.398 83.477,72.398 54.749,81.561 69.201,105.181 69.201,105.181 63.302,100.321 57.271,98.749 52.12,98.622 v 5.266 C 65.121,102.724 76.604,113.992 76.604,113.992 63.387,91.96 80.13,82.799 80.13,82.799 c 7.579,-4.23 17.801,-4.937 17.801,-4.937 24.142,0.53 23.439,12.513 23.439,12.513 8.459,-10.75 18.149,-6.345 18.149,-6.345 11.984,5.642 7.23,17.098 7.23,17.098 4.243,-1.619 7.966,-1.804 11.205,-1.076 v -5.026 c -4.27,-0.163 -7.329,0.637 -7.329,0.637 z" transform="translate(-52.12,-39.283)"/>
    </svg>
);

// Zoho WorkDrive: blue folder with people (official logo)
export const ZohoWorkDriveLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="#226DB4" fillRule="evenodd">
        <path d="M21.2062 22H16.6624L16.6547 22L16.6468 22H7.02891C6.98027 22 6.93281 21.9951 6.88699 21.9858C6.56624 21.9209 6.32578 21.6401 6.32578 21.3023L6.32581 21.2963V19.7232C6.32581 18.9953 6.54612 18.2953 6.96565 17.6976C7.38518 17.1 7.96877 16.6511 8.65784 16.4L9.26336 16.1773C8.95723 15.8139 8.77271 15.3464 8.77271 14.8372C8.77271 13.6837 9.71958 12.7442 10.8821 12.7442C12.0446 12.7442 12.9915 13.6837 12.9915 14.8372C12.9915 14.8499 12.9913 14.8626 12.9911 14.8753C13.1503 14.7878 13.3171 14.712 13.4906 14.6488L13.836 14.5219C13.4815 14.1305 13.2656 13.6131 13.2656 13.0465C13.2656 11.8279 14.2641 10.8372 15.4922 10.8372C16.7203 10.8372 17.7188 11.8279 17.7188 13.0465C17.7188 13.0782 17.7181 13.1098 17.7167 13.1412C17.8505 13.0704 17.9897 13.0085 18.1336 12.9558L18.626 12.7749C18.2367 12.3661 17.9977 11.8148 17.9977 11.2092C17.9977 9.95105 19.0289 8.9278 20.2969 8.9278C21.5297 8.9278 22.5387 9.89503 22.5938 11.105V7.09766C22.5938 6.3372 21.9703 5.72092 21.2062 5.72092H12.2719C11.6742 5.72092 11.0789 5.52557 10.6008 5.16976L8.57344 3.66744C8.33437 3.49069 8.04141 3.39302 7.74375 3.39302H2.79375C2.02969 3.39535 1.40625 4.01395 1.40625 4.77209V19.2279C1.40625 19.9883 2.02969 20.6046 2.79375 20.6046H4.19297C4.58203 20.6046 4.89609 20.9162 4.89609 21.3023C4.89609 21.6883 4.58203 22 4.19297 22H2.79375C1.25391 22 0 20.7558 0 19.2279V4.77209C0 3.24418 1.25391 2 2.79375 2H7.74375C8.34141 2 8.93672 2.19535 9.41484 2.55116L11.4422 4.05348C11.6813 4.23023 11.9742 4.3279 12.2719 4.3279H21.2062C22.7461 4.3279 24 5.57209 24 7.09999V19.2302C24 20.7558 22.7461 22 21.2062 22ZM22.5938 11.3132V19.2279C22.5938 19.986 21.9727 20.6046 21.2062 20.6046H17.3601V16.0651C17.3601 15.2651 17.8687 14.5419 18.6234 14.2651L21.0726 13.3651C21.1091 13.3516 21.1437 13.3354 21.1765 13.3168C21.9785 12.9856 22.5526 12.216 22.5938 11.3132ZM15.9515 16.0628V20.6046H12.5672V17.972C12.5672 17.079 13.1344 16.2697 13.9804 15.9581L16.068 15.1915C15.9909 15.4729 15.9515 15.7652 15.9515 16.0628ZM15.7757 13.8103C16.0887 13.6956 16.3125 13.3965 16.3125 13.0465C16.3125 12.5977 15.9445 12.2325 15.4922 12.2325C15.0398 12.2325 14.6719 12.5977 14.6719 13.0465C14.6719 13.4953 15.0398 13.8604 15.4922 13.8604C15.5808 13.8604 15.6662 13.8464 15.7462 13.8205C15.756 13.8169 15.7658 13.8135 15.7757 13.8103ZM9.14768 17.7093L11.3213 16.9099C11.2137 17.2508 11.1586 17.6079 11.1586 17.972V20.6046H7.7344V19.7232C7.7344 18.8302 8.30159 18.0209 9.14768 17.7093ZM10.179 14.8372C10.179 14.4535 10.4954 14.1395 10.8821 14.1395C11.2688 14.1395 11.5852 14.4535 11.5852 14.8372C11.5852 15.2209 11.2688 15.5349 10.8821 15.5349C10.4954 15.5349 10.179 15.2209 10.179 14.8372ZM19.4039 11.2069C19.4039 10.7185 19.8047 10.3208 20.2969 10.3208C20.7891 10.3208 21.1899 10.7185 21.1899 11.2069C21.1899 11.6952 20.7891 12.0929 20.2969 12.0929C19.8047 12.0929 19.4039 11.6952 19.4039 11.2069Z" />
    </svg>
);

// Infomaniak kDrive: blue mountain/cloud (Swiss cloud storage)
export const KDriveLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 40 40" fill="none">
        <path opacity="0.5" fillRule="evenodd" clipRule="evenodd" d="M15.41 4.09c0-1.2 1.2-2.02 2.28-1.56l2.84 1.21c.43.19.77.56.92 1.01l1.13 3.38c.18.54.62.95 1.17 1.09l11.8 2.95c.74.19 1.25.86 1.25 1.64v14.1c0 1.13-1.07 1.94-2.13 1.61L16.57 23.82c-.69-.22-1.16-.87-1.16-1.61V4.09Z" fill="#A2BFFF"/>
        <path opacity="0.8" fillRule="evenodd" clipRule="evenodd" d="M11.3 7.45c0-1.2 1.2-2.02 2.28-1.55l2.84 1.21c.43.19.77.55.92 1.01l1.13 3.37c.18.54.62.96 1.17 1.09l11.8 2.95c.74.19 1.25.86 1.25 1.64v14.1c0 1.13-1.07 1.94-2.13 1.61l-18.1-5.7c-.69-.22-1.16-.87-1.16-1.61V7.45Z" fill="#A0BDFF"/>
        <path fillRule="evenodd" clipRule="evenodd" d="M7.18 10.32c0-1.2 1.2-2.02 2.28-1.55l2.84 1.21c.43.19.77.55.92 1.01l1.13 3.37c.18.55.62.96 1.17 1.1l11.8 2.95c.74.18 1.25.86 1.25 1.64v14.1c0 1.13-1.07 1.94-2.13 1.6L8.34 30.05c-.69-.22-1.16-.87-1.16-1.61V10.32Z" fill="#1A47FF"/>
        <path fillRule="evenodd" clipRule="evenodd" d="M3.3 18.41c-.44-1.28.7-2.55 1.99-2.18l18.28 5.2c.55.16.98.6 1.14 1.16l3.44 12.34c.18.64-.41 1.23-1.03 1.04L7.97 29.93c-.5-.16-.9-.55-1.07-1.05L3.3 18.41Z" fill="#5287FF"/>
    </svg>
);

// Jottacloud: official purple "J" mark (Norwegian GDPR cloud)
export const JottacloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 26 33" fill="none">
        <path fill="#7D5FE6" d="M25.699 7v17.334a8.72 8.72 0 0 1-2.51 6.128A8.52 8.52 0 0 1 17.133 33h-3.427V15.667a8.72 8.72 0 0 1 2.51-6.129A8.52 8.52 0 0 1 22.271 7zM0 20.867h3.427c2.272 0 4.45.913 6.058 2.538a8.72 8.72 0 0 1 2.509 6.128V33H8.567a8.52 8.52 0 0 1-6.058-2.538A8.72 8.72 0 0 1 0 24.334z"/>
    </svg>
);

// Drime Cloud: official green "D" logo
export const DrimeCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <svg width={size} height={size} viewBox="0 0 512 512" fill="none">
        <path d="m 373,206 c 29.7,0 59.4,0 90,0 0,0.99 0,1.98 0,3 0.99,0 1.98,0 3,0 0,1.32 0,2.64 0,4 1.32,0 2.64,0 4,0 0.023,31.288 0.041,62.576 0.051,93.864 0,3.691 0.002,7.383 0.004,11.074 0,1.102 0,1.102 0.001,2.227 0.004,11.909 0.012,23.819 0.021,35.728 0.009,12.214 0.015,24.429 0.017,36.643 0.001,7.541 0.006,15.081 0.014,22.622 0.006,5.776 0.007,11.552 0.005,17.328 0,2.374 0.002,4.748 0.006,7.122 0.005,3.231 0.004,6.461 0.001,9.692 0.004,1.423 0.004,1.423 0.009,2.874-0.002,0.863-0.004,1.726-0.006,2.615 0,0.746 0.001,1.492 0.001,2.261C470,459 470,459 469,462c-0.99,0-1.98,0-3,0 0,1.32 0,2.64 0,4-2.31,0-4.62,0-7,0 0,1.32 0,2.64 0,4-27.06,0-54.12,0-82,0-0.33-1.32-0.66-2.64-1-4-1.98,0-3.96,0-6,0-0.33-2.31-0.66-4.62-1-7-0.99,0-1.98,0-3,0 0-20.13 0-40.26 0-61-0.99,0-1.98,0-3,0 0,1.32 0,2.64 0,4-0.99,0-1.98,0-3,0-0.33,1.32-0.66,2.64-1,4-0.99,0-1.98,0-3,0 0,0.99 0,1.98 0,3-1.32,0-2.64,0-4,0 0,1.32 0,2.64 0,4-0.99,0-1.98,0-3,0-0.33,2.31-0.66,4.62-1,7-0.99,0-1.98,0-3,0 0,1.32 0,2.64 0,4-0.99,0-1.98,0-3,0 0,0.99 0,1.98 0,3-1.32,0-2.64,0-4,0 0,1.32 0,2.64 0,4-0.99,0-1.98,0-3,0-0.33,2.31-0.66,4.62-1,7-0.99,0-1.98,0-3,0 0,0.99 0,1.98 0,3-0.99,0-1.98,0-3,0 0,1.32 0,2.64 0,4-1.32,0-2.64,0-4,0 0,0.99 0,1.98 0,3-1.32,0-2.64,0-4,0 0,2.31 0,4.62 0,7-0.99,0-1.98,0-3,0 0,1.32 0,2.64 0,4-1.32,0-2.64,0-4,0 0,1.32 0,2.64 0,4-0.99,0-1.98,0-3,0 0,0.99 0,1.98 0,3-1.32,0-2.64,0-4,0 0,0.99 0,1.98 0,3-2.776,0.925-4.411,1.124-7.273,1.123-0.877,0.002-1.754,0.004-2.657,0.006-1.446-0.004-1.446-0.004-2.921-0.009-1.024,0.001-2.047,0.002-3.101,0.003-3.446,0.002-6.891-0.004-10.337-0.009-2.463,0-4.927,0-7.39,0-5.312,0-10.624-0.003-15.936-0.008-7.68-0.008-15.361-0.011-23.041-0.012-12.46-0.002-24.921-0.009-37.381-0.018-12.105-0.009-24.21-0.016-36.315-0.021-0.746,0-1.492,0-2.261-0.001-3.742-0.001-7.484-0.003-11.227-0.004C115.106,470.041 84.053,470.023 53,470.001c0-1.32 0-2.64 0-4-1.32,0-2.64,0-4,0 0-0.99 0-1.98 0-3-0.99,0-1.98,0-3,0 0-30.69 0-61.38 0-93 2.31-0.33 4.62-0.66 7-1 0-0.99 0-1.98 0-3 102.3,0 204.6,0 310,0 0,0.99 0,1.98 0,3 0.99,0 1.98,0 3,0 0-50.49 0-100.98 0-153 0.99,0 1.98,0 3,0 0-2.31 0-4.62 0-7 1.32,0 2.64,0 4,0 0-0.991 0-1.981 0-3.001z" fill="#31EA87"/>
        <path d="m 54,42c26.73,0 53.46,0 81,0 0.495,1.98 0.495,1.98 1,4 2.31,0 4.62,0 7,0 0,1.32 0,2.64 0,4 0.99,0 1.98,0 3,0 0,22.11 0,44.22 0,67 0.99,0 1.98,0 3,0 0-1.32 0-2.64 0-4 0.99,0 1.98,0 3,0 0-0.99 0-1.98 0-3 1.32,0 2.64,0 4,0 0-2.31 0-4.62 0-7 1.32,0 2.64,0 4,0 0-1.32 0-2.64 0-4 0.99,0 1.98,0 3,0 0-0.99 0-1.98 0-3 1.32,0 2.64,0 4,0 0-1.32 0-2.64 0-4 0.99,0 1.98,0 3,0 0-1.98 0-3.96 0-6 1.32-0.33 2.64-0.66 4-1 0-1.32 0-2.64 0-4 0.99,0 1.98,0 3,0 0-0.99 0-1.98 0-3 1.32,0 2.64,0 4,0 0-1.32 0-2.64 0-4 0.99,0 1.98,0 3,0 0.33-2.31 0.66-4.62 1-7 0.99,0 1.98,0 3,0 0-0.99 0-1.98 0-3 1.32,0 2.64,0 4,0 0-1.32 0-2.64 0-4 0.99,0 1.98,0 3,0 0-1.32 0-2.64 0-4 1.32,0 2.64,0 4,0 0-1.98 0-3.96 0-6 0.99,0 1.98,0 3,0 0-1.32 0-2.64 0-4 2.31,0 4.62,0 7,0 0.33-1.32 0.66-2.64 1-4 82.17,0 164.34,0 249,0 0,1.32 0,2.64 0,4 2.31,0 4.62,0 7,0 0,1.32 0,2.64 0,4 0.99,0 1.98,0 3,0 1.25,3.751 1.131,7.237 1.114,11.143 0,0.83 0,1.659 0,2.514-0.001,2.743-0.008,5.487-0.016,8.23-0.002,1.901-0.003,3.803-0.004,5.704-0.004,5.006-0.014,10.012-0.025,15.018-0.01,5.108-0.015,10.215-0.02,15.323-0.011,10.023-0.028,20.046-0.049,30.068-1.32,0.33-2.64,0.66-4,1 0,1.32 0,2.64 0,4-1.32,0-2.64,0-4,0 0,0.99 0,1.98 0,3-103.29,0-206.58,0-313,0 0-0.99 0-1.98 0-3-0.99,0-1.98,0-3,0 0,51.48 0,102.96 0,156-0.99,0-1.98,0-3,0-0.33,2.31-0.66,4.62-1,7-30.69,0-61.38,0-93,0 0-0.99 0-1.98 0-3-0.99,0-1.98,0-3,0 0-83.82 0-167.64 0-254 0.99,0 1.98,0 3,0 0-0.99 0-1.98 0-3 1.32,0 2.64,0 4,0 0.33-1.32 0.66-2.64 1-4z" fill="#31EA87"/>
        <path d="m 213,206c29.7,0 59.4,0 90,0 0,0.99 0,1.98 0,3 0.99,0 1.98,0 3,0 0,31.02 0,62.04 0,94-0.99,0-1.98,0-3,0 0,0.99 0,1.98 0,3-30.69,0-61.38,0-93,0-0.33-2.31-0.66-4.62-1-7-0.99,0-1.98,0-3,0 0-28.38 0-56.76 0-86 0.99,0 1.98,0 3,0 0-1.32 0-2.64 0-4 1.32,0 2.64,0 4,0 0-0.99 0-1.98 0-3z" fill="#31EA87"/>
    </svg>
);

// Amazon Web Services: official logo, theme-aware (white text for dark, dark text for light)
export const AwsLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <>
        <img src="/icons/providers/aws-dark.svg" width={size} height={size} alt="AWS" className="hidden dark:block" style={{ objectFit: 'contain' }} />
        <img src="/icons/providers/aws-light.svg" width={size} height={size} alt="AWS" className="block dark:hidden" style={{ objectFit: 'contain' }} />
    </>
);

// MinIO: official logo
export const MinIOLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/minio.png" width={size} height={size} alt="MinIO" style={{ objectFit: 'contain' }} />
);

const SourceForgeLogo: React.FC<LogoProps> = ({ size = 20 }) => (
    <svg width={size} height={size} viewBox="0 0 117 103">
        <path fill="#ff6600" d="M46.2 94.8c-.4 0-.9-.2-1.2-.5L.5 49.8c-.6-.6-.6-1.7 0-2.4l47-47C47.8.2 48.2 0 48.6 0h13.5c.8 0 1.3.5 1.5 1s.2 1.2-.4 1.8L19.1 47c-.9.9-.9 2.3 0 3.2l34.9 35c.6.6.6 1.7 0 2.4l-6.7 6.8c-.3.2-.7.4-1.1.4z" />
        <path fill="#ff6600" d="M55.1 102.6c-.8 0-1.3-.5-1.5-1s-.2-1.2.4-1.8L98.2 55.6c.4-.4.7-1 .7-1.6s-.2-1.2-.7-1.6l-35-35c-.6-.6-.6-1.7 0-2.4L70 8.2c.3-.3.7-.5 1.2-.5s.8.3 1.1.6l44.4 44.5c.3.3.5.7.5 1.2s-.2.9-.5 1.2l-47 47c-.3.3-.7.5-1.2.5H55.1z" />
        <path fill="#ff6600" d="M67 54.2c0-5-1.8-7.4-2.8-8.2-.2-.2-.5 0-.4.2.2 2.9-3.4 3.6-3.4 8v.1c0 2.7 2 4.9 4.6 4.9s4.6-2.2 4.6-4.9v-.1c0-1.3-.5-2.5-1-3.4-.1-.2-.4-.1-.3.1.8 3.8-1.3 6.2-1.3 3.3z" />
    </svg>
);

// Quotaless: brand blue (#0848B2) on light themes, white on dark/cyber themes.
export const QuotalessLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <>
        <img
            src="/icons/providers/quotaless.png"
            alt="Quotaless"
            width={size}
            height={size}
            className="hidden dark:block"
            style={{ objectFit: 'contain' }}
        />
        <img
            src="/icons/providers/quotaless-light.png"
            alt="Quotaless"
            width={size}
            height={size}
            className="block dark:hidden"
            style={{ objectFit: 'contain' }}
        />
    </>
);

// Hetzner: PNG logo
export const HetznerLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/hetzner.png" alt="Hetzner" width={size} height={size} style={{ objectFit: 'contain' }} />
);

// ASPnix: hosting provider with AeroFTP control panel integration
export const ASPnixLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/aspnix.png" alt="ASPnix" width={size} height={size} style={{ objectFit: 'contain' }} />
);

export const ImageKitLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/imagekit.png" alt="ImageKit" width={size} height={size} style={{ objectFit: 'contain' }} />
);

export const UploadcareLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/uploadcare.png" alt="Uploadcare" width={size} height={size} style={{ objectFit: 'contain' }} />
);

export const CloudinaryLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/cloudinary.png" alt="Cloudinary" width={size} height={size} style={{ objectFit: 'contain' }} />
);

// IBM Cloud Object Storage: 48x48 PNG (the source SVG has no viewBox and
// renders clipped when scaled down in an <img>).
export const IbmCosLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/ibm-cloud.png" alt="IBM Cloud" width={size} height={size} style={{ objectFit: 'contain' }} />
);

// Mail.ru Cloud: 48x48 PNG (same reason as IBM COS above).
export const MailruCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/mailru-cloud.png" alt="Mail.ru Cloud" width={size} height={size} style={{ objectFit: 'contain' }} />
);

export const LifetimeCloudLogo: React.FC<LogoProps> = ({ size = 24 }) => (
    <img src="/icons/providers/lifetimecloud.png" alt="LifetimeCloud" width={size} height={size} style={{ objectFit: 'contain' }} />
);

/** Map of provider ID → logo component */
export const PROVIDER_LOGOS: Record<string, React.FC<LogoProps>> = {
    // Generic (non-preset) protocols get a category glyph here, so a saved
    // profile without a preset providerId wears the same mark as its sidebar
    // category and list badge. Presets keep their brand logos via their own
    // providerId keys below.
    's3': S3CategoryLogo,
    'webdav': WebDavLogo,
    'swift': OpenStackSwiftLogo,
    'amazon-s3': AwsLogo,
    'mega': MegaLogo,
    'mega-s4': MegaLogo,
    'cloudflare-r2': CloudflareLogo,
    'backblaze': BackblazeLogo,
    'backblaze-native': BackblazeLogo,
    'megacmd-webdav': MegaLogo,
    'wasabi': WasabiLogo,
    'storj': StorjLogo,
    's3drive': S3DriveLogo,
    'minio': MinIOLogo,
    'digitalocean-spaces': DigitalOceanLogo,
    'oracle-cloud': OracleCloudLogo,
    'idrive-e2': IDriveLogo,
    'filebase': FilebaseLogo,
    'tigris': TigrisLogo,
    'fastly': FastlyLogo,
    'neon': NeonLogo,
    'neon-s3': NeonLogo,
    'coritan': CoritanLogo,
    'dosya': DosyaLogo,
    'dosya-s3': DosyaLogo,
    'dosya-webdav': DosyaLogo,
    'dosya-sftp': DosyaLogo,
    'strg': StrgLogo,
    'telnyx': TelnyxLogo,
    'edge-storage': EdgeStorageLogo,
    'altare': AltareLogo,
    'altare-u3': AltareLogo,
    'scaleway': ScalewayLogo,
    'linode-object-storage': AkamaiCloudLogo,
    'gmx': GmxLogo,
    'gmx-webdav': GmxLogo,
    'mailcom': MailcomLogo,
    'mailcom-webdav': MailcomLogo,
    'nextcloud': NextcloudLogo,
    'koofr': KoofrLogo,
    'opendrive': OpenDriveLogo,
    'opendrive-webdav': OpenDriveLogo,
    'github': GitHubLogo,
    'gitlab': GitLabLogo,
    'box': BoxLogo,
    'pcloud': PCloudLogo,
    'pcloud-webdav': PCloudLogo,
    'azure': AzureLogo,
    'filen': FilenLogo,
    'filen-desktop-s3': FilenLogo,
    'filen-desktop-webdav': FilenLogo,
    'jianguoyun': JianguoyunLogo,
    'infinicloud': InfiniCloudLogo,
    'alibaba-oss': AlibabaOSSLogo,
    'tencent-cos': TencentCOSLogo,
    'google-cloud-storage': GoogleCloudStorageLogo,
    'googledrive': GoogleDriveLogo,
    'googlephotos': GooglePhotosLogo,
    'dropbox': DropboxLogo,
    'onedrive': OneDriveLogo,
    'drivehq': DriveHQLogo,
    '4shared': FourSharedLogo,
    'fourshared': FourSharedLogo,
    '4shared-webdav': FourSharedLogo,
    'seafile': SeafileLogo,
    'cloudme': CloudMeLogo,
    'puter': PuterLogo,
    'puter-webdav': PuterLogo,
    'zohoworkdrive': ZohoWorkDriveLogo,
    'zoho-workdrive': ZohoWorkDriveLogo,
    'internxt': InternxtLogo,
    'proton': ProtonDriveLogo,
    'protondrive': ProtonDriveLogo,
    'kdrive': KDriveLogo,
    'jottacloud': JottacloudLogo,
    'drime': DrimeCloudLogo,
    'filelu': FileLuLogo,
    'filelu-ftp': FileLuLogo,
    'filelu-ftps': FileLuLogo,
    'filelu-webdav': FileLuLogo,
    'filelu-s3': FileLuLogo,
    'yandexdisk': YandexDiskLogo,
    'yandexdisk-webdav': YandexDiskLogo,
    'yandex-storage': YandexCloudLogo,
    'felicloud': FeliCloudLogo,
    'murena': MurenaLogo,
    'tabdigital': TabDigitalLogo,
    'tab-digital': TabDigitalLogo,
    'blomp': BlompLogo,
    'sourceforge': SourceForgeLogo,
    'quotaless-s3': QuotalessLogo,
    'quotaless-webdav': QuotalessLogo,
    'hetzner-storage-box': HetznerLogo,
    'aspnix': ASPnixLogo,
    'immich': ImmichLogo,
    'twake': TwakeLogo,
    'pixelunion': PixelUnionLogo,
    'imagekit': ImageKitLogo,
    'uploadcare': UploadcareLogo,
    'cloudinary': CloudinaryLogo,
    'ibm-cos': IbmCosLogo,
    'mailru-cloud': MailruCloudLogo,
    'lifetimecloud': LifetimeCloudLogo,
};
