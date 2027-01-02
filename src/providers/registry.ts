// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Provider Registry - Known cloud storage providers and generic connections
 * 
 * This file contains configurations for:
 * - Pre-configured providers (Backblaze, Nextcloud, DriveHQ, etc.)
 * - Generic/custom connections for any S3 or WebDAV compatible service
 * 
 * Add new providers here as they are tested and validated.
 */

import type { ProviderConfig, ProviderCategory, BaseProtocol, ProviderRegistry } from './types';
import type { ProviderOptions } from '../types';
import { getConnectionPreset } from './connectionManifest';
import { s3ProviderForEndpoint, withoutTrailingDots } from './s3HostMap';

// ============================================================================
// Cloudflare R2 jurisdictions
// ============================================================================

/**
 * The R2 jurisdictions, as the label the user picks and the segment that goes
 * into the endpoint host. A bucket created in a jurisdiction answers ONLY on
 * that host: `<account>.eu.r2.cloudflarestorage.com` for a bucket created with
 * jurisdiction `eu`, and the plain `<account>.r2.cloudflarestorage.com` for one
 * created without. The jurisdiction is fixed when the bucket is created and
 * cannot be changed afterwards, so this is a property of the bucket the user
 * reports, never something to guess.
 *
 * The empty value is the default and MUST stay first: it is what every profile
 * saved before this field existed resolves to.
 */
export const R2_JURISDICTIONS: ReadonlyArray<{ value: string; label: string; segment: string }> = [
    { value: '', label: 'Default (no jurisdiction)', segment: '' },
    { value: 'eu', label: 'European Union (eu)', segment: '.eu' },
    { value: 'us', label: 'United States (us)', segment: '.us' },
];

/**
 * Endpoint host segment for a jurisdiction value. Anything unknown, empty or
 * absent resolves to the default (no segment) rather than to an error: a
 * profile that never carried the field must keep reaching the endpoint it
 * reached before.
 */
export const jurisdictionSegment = (value?: string | null): string =>
    R2_JURISDICTIONS.find(j => j.value === (value || '').trim().toLowerCase())?.segment ?? '';

/**
 * The host of an S3 endpoint, or of an endpoint template: no scheme, port,
 * path or query, and no final dot of a fully qualified name, which the shared
 * host table ignores too. Mirrors `host_of` of `region_from_s3_template` in
 * src-tauri/src/profile_loader.rs.
 */
const s3EndpointHost = (endpoint: string): string =>
    withoutTrailingDots(endpoint.trim().replace(/^https?:\/\//i, '').split(/[/?#]/)[0].split(':')[0]);

/**
 * Read back, from an endpoint host, the template parameters that produced it.
 *
 * The inverse of `resolveS3Endpoint` for the parameters a saved profile may be
 * missing: a profile written before a parameter existed carries the endpoint
 * but not the field, and the form needs the field to show the right thing and
 * to recompute the host later.
 *
 * Built by splitting the template on its placeholders rather than by string
 * substitution into a regex, because a substituted `{accountId}` leaves any
 * OTHER placeholder in place as a literal, which then matches nothing. That is
 * exactly what happened when the R2 template gained `{jurisdiction}`: the
 * previous one-line regex looked for the characters `{jurisdiction}` inside the
 * host and silently stopped recovering the account id of every R2 profile
 * saved in the old format.
 */
export const parseS3EndpointParams = (
    providerId: string | undefined,
    endpoint: string | undefined,
): { accountId?: string; jurisdiction?: string } => {
    if (!providerId || !endpoint) return {};
    const template = providerRegistry.getById(providerId)?.defaults?.endpointTemplate;
    if (!template) return {};

    const host = s3EndpointHost(endpoint);
    const escape = (v: string) => v.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const segments = R2_JURISDICTIONS.map(j => j.segment).filter(Boolean);

    const captures: string[] = [];
    const pattern = template
        .split(/(\{accountId\}|\{jurisdiction\})/)
        .map(part => {
            if (part === '{accountId}') {
                captures.push('accountId');
                return '([^.]+)';
            }
            if (part === '{jurisdiction}') {
                captures.push('jurisdiction');
                return `(${segments.map(escape).join('|')})?`;
            }
            return escape(part);
        })
        .join('');

    const match = host.match(new RegExp(`^${pattern}$`, 'i'));
    if (!match) return {};

    const out: { accountId?: string; jurisdiction?: string } = {};
    captures.forEach((name, i) => {
        const value = match[i + 1];
        if (!value) return;
        if (name === 'accountId') out.accountId = value;
        if (name === 'jurisdiction') {
            const code = R2_JURISDICTIONS.find(j => j.segment.toLowerCase() === value.toLowerCase())?.value;
            if (code) out.jurisdiction = code;
        }
    });
    return out;
};

/**
 * Whether an endpoint would need the profile's explicit cleartext consent:
 * plain HTTP, and not on this machine.
 *
 * Loopback is exempt because those bytes never reach a network, and the test is
 * deliberately narrower than "local": an mDNS `.local` name is on a shared
 * network segment, so it needs the consent even though a local bridge's
 * self-signed certificate is accepted from it. Mirrors
 * `endpoint_needs_cleartext_consent` in `src-tauri/src/profile_export.rs`.
 */
export const endpointNeedsCleartextConsent = (endpoint?: string | null): boolean => {
    const value = (endpoint || '').trim();
    if (!/^http:\/\//i.test(value)) return false;
    const authority = value.slice('http://'.length).split('/')[0];
    const hostport = authority.split('@').pop() || authority;
    const host = (hostport.startsWith('[')
        ? hostport.slice(1).split(']')[0]
        : hostport.split(':')[0]
    ).toLowerCase();
    if (host === 'localhost' || host === '::1') return false;
    const v4 = host.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
    if (v4 && v4.slice(1).every(n => Number(n) <= 255) && Number(v4[1]) === 127) return false;
    return true;
};

/**
 * Collect, from a saved profile's options, the parameters an S3 endpoint
 * template can name. One place builds this set, because every caller that
 * recomputes an endpoint has to pass ALL of them: a caller that passes only the
 * parameter it knows about produces a host missing the others.
 */
export const s3TemplateParams = (
    options?: { accountId?: unknown; jurisdiction?: unknown } | null,
): Record<string, string> | undefined => {
    const params: Record<string, string> = {};
    // Blank after trimming is no value: a space must not become a host label.
    const accountId = String(options?.accountId ?? '').trim();
    const jurisdiction = String(options?.jurisdiction ?? '').trim();
    if (accountId) params.accountId = accountId;
    if (jurisdiction) params.jurisdiction = jurisdiction;
    return Object.keys(params).length ? params : undefined;
};

// ============================================================================
// Common Field Definitions (reusable)
// ============================================================================

const COMMON_FIELDS = {
    username: {
        key: 'username',
        label: 'Username',
        type: 'text' as const,
        required: true,
        group: 'credentials' as const,
    },
    password: {
        key: 'password',
        label: 'Password',
        type: 'password' as const,
        required: true,
        group: 'credentials' as const,
    },
    server: {
        key: 'server',
        label: 'Server',
        type: 'url' as const,
        required: true,
        placeholder: 'es. https://example.com',
        group: 'server' as const,
    },
    port: {
        key: 'port',
        label: 'Port',
        type: 'number' as const,
        required: false,
        group: 'server' as const,
    },
    bucket: {
        key: 'bucket',
        label: 'Bucket Name',
        type: 'text' as const,
        required: true,
        group: 'server' as const,
    },
    region: {
        key: 'region',
        label: 'Region',
        type: 'text' as const,
        required: false,
        defaultValue: 'us-east-1',
        group: 'server' as const,
    },
    endpoint: {
        key: 'endpoint',
        label: 'S3 Endpoint',
        type: 'url' as const,
        required: true,
        placeholder: 'es. https://s3.example.com',
        group: 'server' as const,
    },
    accessKeyId: {
        key: 'username',
        label: 'Access Key ID',
        type: 'text' as const,
        required: true,
        group: 'credentials' as const,
    },
    secretAccessKey: {
        key: 'password',
        label: 'Secret Access Key',
        type: 'password' as const,
        required: true,
        group: 'credentials' as const,
    },
};

// ============================================================================
// Provider Definitions
// ============================================================================

/** Labels that only restate "access key" / "secret": the form keeps its translated generic ones. */
const GENERIC_S3_CREDENTIAL_LABELS = new Set([
    'access key', 'access key id', 'secret', 'secret key', 'secret access key',
]);

/**
 * The label an S3 preset gives its own credential field, or `undefined` when it
 * keeps the generic one. The form shows the vendor's term (Telnyx an API key,
 * Backblaze a key ID and an application key) instead of
 * "Access Key ID" / "Secret Access Key"; a preset that only restates the generic
 * label ("Access key", "Secret", in any case) keeps the translated generic one.
 */
export const s3PresetCredentialLabel = (
    provider: Pick<ProviderConfig, 'fields'> | null | undefined,
    key: 'username' | 'password',
): string | undefined => {
    const label = provider?.fields?.find((field) => field.key === key)?.label?.trim();
    return label && !GENERIC_S3_CREDENTIAL_LABELS.has(label.toLowerCase()) ? label : undefined;
};

export const PROVIDERS: ProviderConfig[] = [
    // =========================================================================
    // GENERIC / CUSTOM PROVIDERS (always available)
    // =========================================================================
    {
        id: 'custom-s3',
        name: 'S3 Compatible',
        description: 'Connect to any S3-compatible storage service',
        protocol: 's3',
        category: 's3',
        icon: 'Bucket',
        isGeneric: true,
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, placeholder: 'Your Access Key ID' },
            { ...COMMON_FIELDS.secretAccessKey },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-bucket' },
            { ...COMMON_FIELDS.endpoint, placeholder: 'es. https://s3.region.provider.com' },
            { ...COMMON_FIELDS.region, defaultValue: 'auto' },
            {
                key: 'pathStyle',
                label: 'Path-Style Access',
                type: 'checkbox',
                required: false,
                defaultValue: false,
                helpText: 'Enable for MinIO and some S3-compatible services',
                group: 'advanced',
            },
            {
                key: 'storage_class',
                label: 'Storage Class',
                type: 'select' as const,
                required: false,
                group: 'advanced' as const,
                options: [
                    { value: '', label: 'Default (Standard)' },
                    { value: 'STANDARD', label: 'Standard' },
                    { value: 'STANDARD_IA', label: 'Standard-IA (Infrequent Access)' },
                    { value: 'ONEZONE_IA', label: 'One Zone-IA' },
                    { value: 'INTELLIGENT_TIERING', label: 'Intelligent-Tiering' },
                    { value: 'GLACIER_IR', label: 'Glacier Instant Retrieval' },
                    { value: 'GLACIER', label: 'Glacier Flexible Retrieval' },
                    { value: 'DEEP_ARCHIVE', label: 'Glacier Deep Archive' },
                    { value: 'REDUCED_REDUNDANCY', label: 'Reduced Redundancy' },
                ],
                helpText: 'Default storage class for uploaded objects',
            },
            {
                key: 'sse_mode',
                label: 'Server-Side Encryption',
                type: 'select' as const,
                required: false,
                group: 'advanced' as const,
                options: [
                    { value: '', label: 'None (provider default)' },
                    { value: 'AES256', label: 'SSE-S3 (AES-256)' },
                    { value: 'aws:kms', label: 'SSE-KMS (AWS KMS)' },
                ],
                helpText: 'Encryption applied to uploaded objects',
            },
            {
                key: 'sse_kms_key_id',
                label: 'KMS Key ID',
                type: 'text' as const,
                required: false,
                group: 'advanced' as const,
                placeholder: 'arn:aws:kms:region:account:key/id',
                helpText: 'Optional KMS key ARN (uses default AWS-managed key if empty)',
            },
        ],
        features: {
            shareLink: true, // Presigned URLs
            sync: true,
        },
    },
    {
        id: 'uploadcare',
        name: 'Uploadcare',
        description: 'EU media management with CDN and file APIs',
        protocol: 'uploadcare',
        category: 'object',
        icon: 'Image',
        color: '#20d47d',
        stable: true,
        fields: [
            {
                key: 'username',
                label: 'Public API Key',
                type: 'text',
                required: true,
                placeholder: 'demopublickey...',
                helpText: 'Dashboard -> API Keys -> Public key',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'Secret API Key',
                type: 'password',
                required: true,
                placeholder: 'secret_...',
                helpText: 'Required for REST file management',
                group: 'credentials',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
            thumbnails: true,
        },
        healthCheckUrl: 'https://api.uploadcare.com',
        helpUrl: 'https://uploadcare.com/docs/start/settings/',
        signupUrl: 'https://uploadcare.com/accounts/signup/',
    },
    {
        id: 'cloudinary',
        name: 'Cloudinary',
        description: 'Media management CDN with REST API (25 credits/month free)',
        protocol: 'cloudinary',
        category: 'object',
        icon: 'Image',
        color: '#3448C5',
        stable: true,
        fields: [
            {
                key: 'cloud_name',
                label: 'Cloud Name',
                type: 'text',
                required: true,
                placeholder: 'dxz9abc12',
                helpText: 'Your Cloudinary cloud name (Dashboard -> Account Details)',
                group: 'credentials',
            },
            {
                key: 'username',
                label: 'API Key',
                type: 'text',
                required: true,
                placeholder: 'API key',
                helpText: 'Dashboard -> API Keys -> API Key',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'API Secret',
                type: 'password',
                required: true,
                placeholder: 'API secret',
                helpText: 'Dashboard -> API Keys -> API Secret',
                group: 'credentials',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
            thumbnails: true,
        },
        healthCheckUrl: 'https://api.cloudinary.com',
        helpUrl: 'https://cloudinary.com/documentation',
        signupUrl: 'https://cloudinary.com/users/register/free',
    },
    {
        id: 'imagekit',
        name: 'ImageKit',
        description: 'Media CDN + DAM storage with native folder operations',
        protocol: 'imagekit',
        category: 'object',
        icon: 'Image',
        color: '#1f6bff',
        stable: true,
        fields: [
            {
                key: 'username',
                label: 'URL Endpoint ID',
                type: 'text',
                required: true,
                placeholder: 'your_imagekit_id',
                helpText: 'Dashboard -> Developer Options -> URL endpoint',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'Private API Key',
                type: 'password',
                required: true,
                placeholder: 'private_...',
                helpText: 'Used server-side only via Basic Auth',
                group: 'credentials',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
            thumbnails: true,
        },
        healthCheckUrl: 'https://api.imagekit.io',
        helpUrl: 'https://imagekit.io/docs/api-overview',
        signupUrl: 'https://imagekit.io/registration',
    },
    {
        id: 'custom-webdav',
        name: 'WebDAV Server',
        description: 'Connect to any WebDAV-compatible server',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Globe',
        isGeneric: true,
        stable: true,
        fields: [
            { ...COMMON_FIELDS.server, placeholder: 'es. https://webdav.yourserver.com/', helpText: 'Full WebDAV URL with https://' },
            { ...COMMON_FIELDS.username },
            { ...COMMON_FIELDS.password },
            {
                key: 'basePath',
                label: 'Base Path',
                type: 'text',
                required: false,
                placeholder: '/remote.php/dav/files/username/',
                helpText: 'Optional path prefix for WebDAV requests',
                group: 'advanced',
            },
        ],
        features: {
            shareLink: false, // Depends on specific server
            sync: true,
        },
    },

    // =========================================================================
    // S3 PROVIDERS
    // =========================================================================
    {
        id: 'amazon-s3',
        name: 'Amazon Web Services (AWS)',
        description: 'Amazon Web Services S3 cloud object storage',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#FF9900',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'IAM Console → Users → Security Credentials → Access Keys', pattern: '^(AKIA|ASIA)[A-Z0-9]{16}$', patternMessageKey: 'connection.fieldAwsAccessKeyId' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown only once at key creation' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-bucket', helpText: 'S3 Console → Buckets → Bucket name' },
            {
                key: 'region',
                label: 'AWS Region',
                type: 'select',
                required: true,
                options: [
                    { value: 'us-east-1', label: 'US East (N. Virginia)' },
                    { value: 'us-east-2', label: 'US East (Ohio)' },
                    { value: 'us-west-1', label: 'US West (N. California)' },
                    { value: 'us-west-2', label: 'US West (Oregon)' },
                    { value: 'ca-central-1', label: 'Canada (Central)' },
                    { value: 'sa-east-1', label: 'South America (São Paulo)' },
                    { value: 'eu-west-1', label: 'EU (Ireland)' },
                    { value: 'eu-west-2', label: 'EU (London)' },
                    { value: 'eu-west-3', label: 'EU (Paris)' },
                    { value: 'eu-central-1', label: 'EU (Frankfurt)' },
                    { value: 'eu-central-2', label: 'EU (Zurich)' },
                    { value: 'eu-north-1', label: 'EU (Stockholm)' },
                    { value: 'eu-south-1', label: 'EU (Milan)' },
                    { value: 'eu-south-2', label: 'EU (Spain)' },
                    { value: 'me-south-1', label: 'Middle East (Bahrain)' },
                    { value: 'me-central-1', label: 'Middle East (UAE)' },
                    { value: 'il-central-1', label: 'Israel (Tel Aviv)' },
                    { value: 'af-south-1', label: 'Africa (Cape Town)' },
                    { value: 'ap-east-1', label: 'Asia Pacific (Hong Kong)' },
                    { value: 'ap-southeast-1', label: 'Asia Pacific (Singapore)' },
                    { value: 'ap-southeast-2', label: 'Asia Pacific (Sydney)' },
                    { value: 'ap-southeast-3', label: 'Asia Pacific (Jakarta)' },
                    { value: 'ap-southeast-4', label: 'Asia Pacific (Melbourne)' },
                    { value: 'ap-northeast-1', label: 'Asia Pacific (Tokyo)' },
                    { value: 'ap-northeast-2', label: 'Asia Pacific (Seoul)' },
                    { value: 'ap-northeast-3', label: 'Asia Pacific (Osaka)' },
                    { value: 'ap-south-1', label: 'Asia Pacific (Mumbai)' },
                    { value: 'ap-south-2', label: 'Asia Pacific (Hyderabad)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.amazonaws.com',
        helpUrl: 'https://docs.aws.amazon.com/s3/',
        signupUrl: 'https://aws.amazon.com/free/',
    },
    {
        id: 'backblaze-native',
        name: 'Backblaze B2 (native)',
        description: 'Native B2 v4 API: large-file workflow, server-side copy, version history',
        protocol: 'backblaze',
        category: 'object',
        icon: 'Flame',
        color: '#E31C1C',
        stable: true,
        fields: [
            {
                key: 'username',
                label: 'Application Key ID',
                type: 'text',
                required: true,
                placeholder: '003d90ca9d33900000000001',
                helpText: 'B2 Application Key ID (starts with 003...): App Keys page',
            },
            {
                key: 'password',
                label: 'Application Key',
                type: 'password',
                required: true,
                helpText: 'B2 Application Key (shown only once at creation)',
            },
            {
                key: 'bucket',
                label: 'Bucket Name',
                type: 'text',
                required: true,
                placeholder: 'my-b2-bucket',
                helpText: 'Exact bucket name (case-sensitive)',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://api.backblazeb2.com/b2api/v4/b2_authorize_account',
        helpUrl: 'https://www.backblaze.com/apidocs/',
        signupUrl: 'https://www.backblaze.com/sign-up/cloud-storage',
    },
    {
        id: 'backblaze',
        name: 'Backblaze B2 (S3-compat)',
        description: 'B2 via S3-compatible endpoint (legacy; prefer the native option above)',
        protocol: 's3',
        category: 's3',
        icon: 'Flame',
        color: '#E31C1C',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.accessKeyId,
                label: 'Key ID',
                placeholder: '003d90ca9d33900000000001',
                helpText: 'Your B2 Application Key ID (starts with 003...)',
            },
            {
                ...COMMON_FIELDS.secretAccessKey,
                label: 'Application Key',
                helpText: 'Your B2 Application Key (hidden after creation)',
            },
            {
                ...COMMON_FIELDS.bucket,
                label: 'Bucket Name',
                placeholder: 'my-b2-bucket',
                helpText: 'The exact name of your B2 bucket',
            },
            {
                key: 'endpoint',
                label: 'Endpoint',
                type: 'url',
                required: true,
                placeholder: 'es. s3.eu-central-003.backblazeb2.com',
                helpText: 'Bucket Settings → S3 Endpoint (without https://)',
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.us-west-004.backblazeb2.com',
        helpUrl: 'https://www.backblaze.com/b2/docs/',
        signupUrl: 'https://www.backblaze.com/sign-up/cloud-storage',
    },
    {
        id: 'mega-s4',
        name: 'MEGA S4 Object Storage',
        description: 'S3-compatible, Pro plan required, EU, Canada and Asia-Pacific',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#D9272E',
        stable: true,
        contactVerified: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'S4 Dashboard → Access Keys → Access Key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'S4 Dashboard → Access Keys → Secret Access Key' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-s4-bucket', helpText: 'S4 Dashboard → Buckets → Bucket name' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // Amsterdam first: it succeeds the previous default (old id
                // eu-central-1, also Amsterdam). The signing region is this
                // token, the same one embedded in the host. GoodSync's
                // Vancouver default is one option, not ours.
                // Vendor table, 25 September 2026:
                // https://help.mega.io/megas4/setup-guides/mega-s4-endpoint-urls
                options: [
                    { value: 'eu-amsterdam-1', label: 'Amsterdam 1' },
                    { value: 'eu-amsterdam-2', label: 'Amsterdam 2' },
                    { value: 'eu-luxembourg-1', label: 'Luxembourg 1' },
                    { value: 'eu-luxembourg-2', label: 'Luxembourg 2' },
                    { value: 'eu-paris-1', label: 'Paris 1' },
                    { value: 'eu-paris-2', label: 'Paris 2' },
                    { value: 'eu-barcelona-1', label: 'Barcelona 1' },
                    { value: 'eu-barcelona-2', label: 'Barcelona 2' },
                    { value: 'ca-montreal-1', label: 'Montreal 1' },
                    { value: 'ca-montreal-2', label: 'Montreal 2' },
                    { value: 'ca-vancouver-1', label: 'Vancouver 1' },
                    { value: 'ca-vancouver-2', label: 'Vancouver 2' },
                    { value: 'ap-tokyo-1', label: 'Tokyo 1' },
                    { value: 'ap-tokyo-2', label: 'Tokyo 2' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.eu-amsterdam-1.megas4.com',
        helpUrl: 'https://help.mega.io/megas4/setup-guides/s3-browser-setup-guide-for-mega-s4',
        signupUrl: 'https://mega.nz/register',
    },
    {
        id: 'cloudflare-r2',
        name: 'Cloudflare R2',
        description: 'Zero-egress S3-compatible storage (10 GB free)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#F6821F',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'R2 API Token → Access Key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'R2 API Token → Secret Access Key' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-r2-bucket' },
            {
                key: 'accountId',
                label: 'Account ID',
                type: 'text',
                required: true,
                placeholder: 'a1b2c3d4e5f6...',
                helpText: 'Cloudflare Dashboard → R2 → Overview → Account ID',
                pattern: '^[0-9a-f]{32}$',
                patternMessageKey: 'connection.fieldR2AccountId',
                group: 'server',
            },
            {
                key: 'jurisdiction',
                label: 'Jurisdiction',
                type: 'select',
                required: false,
                defaultValue: '',
                options: R2_JURISDICTIONS.map(j => ({ value: j.value, label: j.label })),
                helpText: 'A bucket created in a jurisdiction is reachable only through that endpoint, and the choice is fixed at bucket creation',
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://www.cloudflare.com',
        helpUrl: 'https://developers.cloudflare.com/r2/',
        signupUrl: 'https://dash.cloudflare.com/sign-up',
    },
    {
        id: 'google-cloud-storage',
        name: 'Google Cloud Storage',
        description: 'Google Cloud S3-compatible object storage (5 GB free)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#4285F4',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, label: 'Access Key', helpText: 'Cloud Storage → Settings → Interoperability → Access Key' },
            { ...COMMON_FIELDS.secretAccessKey, label: 'Secret', helpText: 'Cloud Storage → Settings → Interoperability → Secret' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-gcs-bucket', helpText: 'Cloud Storage → Buckets → Bucket name' },
            {
                key: 'region',
                label: 'Location',
                type: 'select' as const,
                required: true,
                options: [
                    { value: 'auto', label: 'Auto (recommended)' },
                    { value: 'us', label: 'US (multi-region)' },
                    { value: 'eu', label: 'EU (multi-region)' },
                    { value: 'asia', label: 'Asia (multi-region)' },
                    { value: 'us-central1', label: 'Iowa (us-central1)' },
                    { value: 'us-east1', label: 'South Carolina (us-east1)' },
                    { value: 'us-west1', label: 'Oregon (us-west1)' },
                    { value: 'europe-west1', label: 'Belgium (europe-west1)' },
                    { value: 'europe-west3', label: 'Frankfurt (europe-west3)' },
                    { value: 'asia-east1', label: 'Taiwan (asia-east1)' },
                    { value: 'asia-northeast1', label: 'Tokyo (asia-northeast1)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://storage.googleapis.com',
        helpUrl: 'https://cloud.google.com/storage/docs/interoperability',
        signupUrl: 'https://cloud.google.com/free',
    },
    {
        id: 'filebase',
        name: 'Filebase',
        description: 'S3-compatible object storage (5 GB free)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#E8A33D',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, label: 'Access token', helpText: 'Console → Access Keys → Access token' },
            { ...COMMON_FIELDS.secretAccessKey, label: 'Secret Key', helpText: 'Console → Access Keys → Secret Key' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-filebase-bucket', helpText: 'Console → Buckets → Bucket name' },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.filebase.io',
        helpUrl: 'https://filebase.com/docs/s3-api/overview',
        signupUrl: 'https://console.filebase.com/signup',
    },
    {
        id: 'tigris',
        name: 'Tigris',
        description: 'Globally distributed S3 storage, zero egress (5 GB free)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#03FEA3',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, label: 'Access key ID', placeholder: 'tid_...', helpText: 'Console → Access Keys → Access key ID (starts with tid_)' },
            { ...COMMON_FIELDS.secretAccessKey, label: 'Secret access key', placeholder: 'tsec_...', helpText: 'Shown once at creation (starts with tsec_)' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-tigris-bucket', helpText: 'Console → Buckets → Bucket name. Avoid dots in the name: the virtual-host TLS name cannot cover them. Do not open a Cloud Disk bucket (beta): changing its objects corrupts the disk. Listing counts as a write-class request on the free plan, so AeroCloud scans a pair at most every 30 minutes.' },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://t3.storage.dev',
        helpUrl: 'https://www.tigrisdata.com/docs/',
        signupUrl: 'https://console.storage.dev',
    },
    {
        id: 'idrive-e2',
        name: 'IDrive e2',
        description: 'S3-compatible hot storage (10 GB free)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#1A73E8',
        stable: true,
        contactVerified: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'e2 Dashboard → Access Keys → Access Key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'e2 Dashboard → Access Keys → Secret Access Key' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-e2-bucket', helpText: 'e2 Dashboard → Buckets → Bucket name' },
            {
                key: 'endpoint',
                label: 'Region Endpoint',
                type: 'url',
                required: true,
                placeholder: 'es. l4g4.ch11.idrivee2-2.com',
                helpText: 'e2 Dashboard → Regions → your region endpoint (without https://)',
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://www.idrive.com',
        helpUrl: 'https://www.idrive.com/s3-storage-e2/',
        signupUrl: 'https://console.idrivee2.com/signup',
    },
    {
        id: 'wasabi',
        name: 'Wasabi',
        description: 'Hot cloud storage, no egress fees',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#00C853',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Console → Access Keys → Access Key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Console → Access Keys → Secret Access Key' },
            { ...COMMON_FIELDS.bucket, helpText: 'Console → Buckets → Bucket name' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                options: [
                    { value: 'us-east-1', label: 'US East 1 (N. Virginia)' },
                    { value: 'us-east-2', label: 'US East 2 (N. Virginia)' },
                    { value: 'us-west-1', label: 'US West 1 (Oregon)' },
                    { value: 'us-west-2', label: 'US West 2 (San Jose)' },
                    { value: 'us-central-1', label: 'US Central 1 (Texas)' },
                    { value: 'ca-central-1', label: 'CA Central 1 (Toronto)' },
                    { value: 'eu-central-1', label: 'EU Central 1 (Amsterdam)' },
                    { value: 'eu-central-2', label: 'EU Central 2 (Frankfurt)' },
                    { value: 'eu-south-1', label: 'EU South 1 (Milan)' },
                    { value: 'eu-west-1', label: 'EU West 1 (London)' },
                    { value: 'eu-west-2', label: 'EU West 2 (Paris)' },
                    { value: 'ap-northeast-1', label: 'AP Northeast 1 (Tokyo)' },
                    { value: 'ap-northeast-2', label: 'AP Northeast 2 (Osaka)' },
                    { value: 'ap-southeast-1', label: 'AP Southeast 1 (Singapore)' },
                    { value: 'ap-southeast-2', label: 'AP Southeast 2 (Sydney)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.wasabisys.com',
        helpUrl: 'https://docs.wasabi.com/',
        signupUrl: 'https://console.wasabisys.com/signup',
    },
    {
        id: 'ibm-cos',
        name: 'IBM Cloud Object Storage',
        description: 'S3-compatible object storage (IBM Cloud free tier)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#0F62FE',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'IBM Cloud Console → Object Storage → Service credentials (HMAC) → Access Key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'IBM Cloud Console → Object Storage → Service credentials (HMAC) → Secret Access Key' },
            { ...COMMON_FIELDS.bucket, helpText: 'IBM Cloud Console → Object Storage → Buckets → Bucket name' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The public locations of IBM's endpoint table (endpoints.md in
                // github.com/ibm-cloud-docs/cloud-object-storage, 2026-09-29):
                // thirteen regional codes, three cross-region, six single data
                // center. Decommissioned sites (mel01, mex01, tor01, osl01,
                // hkg02, seo01, mil01) are left out. ibmCosLocations.test.ts
                // pins the list.
                options: [
                    { value: 'eu-de', label: 'EU Germany (Frankfurt)' },
                    { value: 'eu-gb', label: 'EU United Kingdom (London)' },
                    { value: 'eu-es', label: 'EU Spain (Madrid)' },
                    { value: 'us-south', label: 'US South (Dallas)' },
                    { value: 'us-east', label: 'US East (Washington DC)' },
                    { value: 'ca-tor', label: 'CA Toronto' },
                    { value: 'ca-mon', label: 'CA Montreal' },
                    { value: 'br-sao', label: 'BR São Paulo' },
                    { value: 'au-syd', label: 'AU Sydney' },
                    { value: 'jp-tok', label: 'JP Tokyo' },
                    { value: 'jp-osa', label: 'JP Osaka' },
                    { value: 'in-che', label: 'IN Chennai' },
                    { value: 'in-mum', label: 'IN Mumbai' },
                    { value: 'us', label: 'US Cross-Region' },
                    { value: 'eu', label: 'EU Cross-Region' },
                    { value: 'ap', label: 'AP Cross-Region' },
                    // Single Data Center locations: same s3.{code} host template.
                    { value: 'ams03', label: 'NL Amsterdam (Single Data Center)' },
                    { value: 'par01', label: 'FR Paris (Single Data Center)' },
                    { value: 'mon01', label: 'CA Montreal (Single Data Center)' },
                    { value: 'sjc04', label: 'US San Jose (Single Data Center)' },
                    { value: 'che01', label: 'IN Chennai (Single Data Center)' },
                    { value: 'sng01', label: 'SG Singapore (Single Data Center)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.eu-de.cloud-object-storage.appdomain.cloud',
        helpUrl: 'https://cloud.ibm.com/docs/cloud-object-storage',
        signupUrl: 'https://cloud.ibm.com/registration',
    },
    {
        id: 'fastly',
        name: 'Fastly Object Storage',
        description: 'S3-compatible object storage, path-style (5 GB free, card required)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#FF282D',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Fastly control panel → Object Storage → Access keys → Access key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when the access key is created' },
            { ...COMMON_FIELDS.bucket, helpText: 'Fastly control panel → Object Storage → Buckets → Bucket name. A bucket lives in one region: pick the region it was created in. Listing counts as a billed request, so AeroCloud scans a pair at most every 30 minutes.' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The twelve regions of the Fastly Object Storage docs, each served at
                // https://<region>.object.fastlystorage.app (verified by DNS, 2026-11-05).
                // The region id is also the SigV4 signing region. us-east, us-west and
                // eu-central (no -1) are separate, older regions, not aliases of the -1
                // ones. fastlyRegions.test.ts pins the list.
                options: [
                    { value: 'eu-central-1', label: 'Frankfurt (eu-central-1)' },
                    { value: 'us-east-1', label: 'Virginia (us-east-1)' },
                    { value: 'us-central-1', label: 'Texas (us-central-1)' },
                    { value: 'us-west-1', label: 'Oregon (us-west-1)' },
                    { value: 'us-east', label: 'US East (us-east)' },
                    { value: 'us-west', label: 'US West (us-west)' },
                    { value: 'uk-east-1', label: 'London (uk-east-1)' },
                    { value: 'eu-west-1', label: 'Paris (eu-west-1)' },
                    { value: 'eu-south-1', label: 'Milan (eu-south-1)' },
                    { value: 'eu-central', label: 'EU Central (eu-central)' },
                    { value: 'jp-central-1', label: 'Tokyo (jp-central-1)' },
                    { value: 'au-east-1', label: 'Sydney (au-east-1)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://us-east-1.object.fastlystorage.app/',
        helpUrl: 'https://www.fastly.com/documentation/guides/platform/object-storage/',
        signupUrl: 'https://manage.fastly.com/resources/object-storage',
    },
    {
        id: 'coritan',
        name: 'Coritan Object Storage',
        description: 'S3-compatible object storage, path-style on port 7337 (10 GB free, no card)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#1E5AA8',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Coritan dashboard → Object Storage → Access keys → Access key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when the access key is created' },
            { ...COMMON_FIELDS.bucket, helpText: 'Coritan dashboard → Object Storage → Buckets → Bucket name. A bucket answers only at the endpoint of its own region: pick the region it was created in.' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The regions whose endpoint https://s3.<region>.coritan.com:7337
                // answered as an S3 server (anonymous request refused with 403,
                // valid certificate) on 2026-11-16; Coritan publishes no region
                // list, and its wildcard DNS sends any other label to 127.0.0.1.
                // Port 443 was closed on all six. Coritan accepts any region name
                // in the SigV4 scope, so the code is also the signing region.
                // coritanRegions.test.ts pins the list.
                options: [
                    { value: 'fra', label: 'Frankfurt (fra)' },
                    { value: 'lhr', label: 'London (lhr)' },
                    { value: 'iad', label: 'Virginia (iad)' },
                    { value: 'pdx', label: 'Oregon (pdx)' },
                    { value: 'sin', label: 'Singapore (sin)' },
                    { value: 'bom', label: 'Mumbai (bom)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.fra.coritan.com:7337/',
        helpUrl: 'https://www.coritan.com/docs/object-storage/',
        signupUrl: 'https://www.coritan.com/storage/object-storage',
    },
    {
        id: 'dosya-s3',
        name: 'Dosya',
        description: 'S3-compatible object storage on one global endpoint (5 GB free, no card)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#16A34A',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Dosya → Profile → API keys → enable S3 credentials → Access key ID (starts with DOSYA)' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when S3 credentials are enabled; it is not the dos_ API token' },
            { ...COMMON_FIELDS.bucket, helpText: 'Workspace id (ws_...) from Integrations → S3. Buckets cannot be created over S3' },
        ],
        features: {
            // Dosya does not document presigned URLs.
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://api.dosya.dev',
        helpUrl: 'https://dosya.dev/developer/s3/',
        signupUrl: 'https://dosya.dev',
    },
    {
        id: 'strg',
        name: 'STRG',
        description: 'S3-compatible object storage in Amsterdam and Virginia (10 GB free, card required)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#5B4FE0',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'STRG dashboard → Access keys' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when the key is created' },
            { ...COMMON_FIELDS.bucket, helpText: 'A bucket answers only at the endpoint of its own region: pick the region it was created in. A verified card is needed before the first bucket' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The two regions STRG publishes; strgRegions.test.ts pins the list.
                options: [
                    { value: 'eu-central-1', label: 'EU Central (Amsterdam)' },
                    { value: 'us-east-1', label: 'US East (Virginia)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.eu-central-1.strg.net',
        helpUrl: 'https://docs.strg.com/s3-api/overview',
        signupUrl: 'https://app.strg.com',
    },
    {
        id: 'telnyx',
        name: 'Telnyx Cloud Storage',
        description: 'S3-compatible object storage in 6 regions (10 GB free in the US regions)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#00C08B',
        stable: true,
        fields: [
            // Telnyx checks only the access key id, which is the account API key.
            // The form asks only that key and stores it as the profile secret;
            // `username` gets a non-secret label derived from it
            // (`telnyxProfileLabel`), the same one an import writes.
            {
                ...COMMON_FIELDS.secretAccessKey,
                label: 'Telnyx API Key',
                placeholder: 'KEY01...',
                helpText: 'Mission Control Portal → Account Settings → API Keys. Paste the whole key, shown only once when it is created (the Key Identifier in the list is not the key). It controls your whole Telnyx account. Kept as a secret, never shown in lists',
            },
            { ...COMMON_FIELDS.bucket, helpText: 'A bucket answers only in its home region. The free tier covers the US regions only' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The six regions Telnyx publishes; telnyxRegions.test.ts pins the list.
                options: [
                    { value: 'us-central-1', label: 'US Central (free tier)' },
                    { value: 'us-east-1', label: 'US East (free tier)' },
                    { value: 'us-west-1', label: 'US West (free tier)' },
                    { value: 'eu-central-1', label: 'Europe' },
                    { value: 'ap-southeast-1', label: 'Australia' },
                    { value: 'ca-central-1', label: 'Canada' },
                ],
                group: 'server',
            },
        ],
        features: {
            // A SigV4 presigned link would carry the account-wide API key.
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://us-central-1.telnyxcloudstorage.com',
        helpUrl: 'https://developers.telnyx.com/docs/cloud-storage/get-started',
        signupUrl: 'https://telnyx.com/sign-up',
    },
    {
        id: 'edge-storage',
        name: 'Edge Storage',
        description: 'S3-compatible object storage on one endpoint (5 GB free)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#0F9D58',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Edge account → Storage → Access keys' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when the key is created' },
            { ...COMMON_FIELDS.bucket, helpText: 'Bucket names cannot contain dots or underscores' },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://storage.edge.network',
        helpUrl: 'https://wiki.edge.network/storage',
        signupUrl: 'https://edge.network/storage',
    },
    {
        id: 'altare-u3',
        name: 'Altare U3',
        description: 'S3-compatible object storage in the US, EU and Asia, free egress (10 GB free, no card)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#111111',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Altare console → U3 → Keys → Access Key ID (starts with GK)' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when the key is created' },
            { ...COMMON_FIELDS.bucket, helpText: 'Create the bucket in the Altare console first: access keys cannot create buckets. One endpoint serves every location' },
        ],
        features: {
            shareLink: true,
            sync: true,
            // Altare U3 keeps no file versions; s3.rs shuts its version gate.
            versioning: false,
        },
        healthCheckUrl: 'https://u3.altare.global',
        helpUrl: 'https://docs.altare.gg/u3',
        signupUrl: 'https://altare.gg',
    },
    {
        id: 'scaleway',
        name: 'Scaleway Object Storage',
        description: 'S3-compatible object storage in Paris, Amsterdam, Warsaw and Milan (90-day trial)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#4F0799',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Scaleway console → IAM → API keys → Access key' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when the API key is created' },
            { ...COMMON_FIELDS.bucket, helpText: 'ListBuckets shows only the buckets of the key\'s preferred project and region' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The four regions Scaleway publishes; scalewayRegions.test.ts pins the list.
                options: [
                    { value: 'fr-par', label: 'Paris (fr-par)' },
                    { value: 'nl-ams', label: 'Amsterdam (nl-ams)' },
                    { value: 'pl-waw', label: 'Warsaw (pl-waw)' },
                    { value: 'it-mil', label: 'Milan (it-mil)' },
                ],
                group: 'server',
            },
            {
                key: 'storage_class',
                label: 'Storage Class',
                type: 'select',
                required: false,
                group: 'advanced',
                // The classes Scaleway lists for its S3 API (checked 2026-12-20).
                options: [
                    { value: '', label: 'Default (Standard)' },
                    { value: 'STANDARD', label: 'Standard (Multi-AZ)' },
                    { value: 'ONEZONE_IA', label: 'One Zone-IA' },
                    { value: 'GLACIER', label: 'Glacier' },
                ],
                helpText: 'Glacier is available in Paris and Amsterdam; a Glacier object must be restored in the Scaleway console before it can be downloaded',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://s3.fr-par.scw.cloud',
        helpUrl: 'https://www.scaleway.com/en/docs/object-storage/',
        signupUrl: 'https://console.scaleway.com/register',
    },
    {
        id: 'linode-object-storage',
        name: 'Akamai Cloud Object Storage',
        description: 'S3-compatible object storage by Akamai Cloud, formerly Linode (paid plan)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#009BDE',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Akamai Cloud Manager → Object Storage → Access Keys → Create Access Key' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Shown once when the access key is created' },
            { ...COMMON_FIELDS.bucket, helpText: 'A limited access key lists every bucket of its regions, but opens only the ones it was granted' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The 32 endpoints Akamai publishes, with their endpoint type
                // (E0 to E3). The value is the id in the endpoint host, which
                // is not always the region id of the console (Frankfurt 2 is
                // region de-fra-2, endpoint de-fra-1). akamaiRegions.test.ts
                // pins the list.
                options: [
                    // Open to new customers.
                    { value: 'us-iad-18', label: 'Washington, DC 2 (us-iad-18, E3)' },
                    { value: 'us-ord-10', label: 'Chicago (us-ord-10, E3)' },
                    { value: 'us-lax-4', label: 'Los Angeles (us-lax-4, E3)' },
                    { value: 'us-sea-1', label: 'Seattle (us-sea-1, E1)' },
                    { value: 'br-gru-1', label: 'Sao Paulo (br-gru-1, E1)' },
                    { value: 'de-fra-1', label: 'Frankfurt 2 (de-fra-1, E3)' },
                    { value: 'gb-lon-1', label: 'London 2 (gb-lon-1, E3)' },
                    { value: 'fr-par-1', label: 'Paris (fr-par-1, E1)' },
                    { value: 'in-maa-5', label: 'Chennai (in-maa-5, E3)' },
                    { value: 'id-cgk-1', label: 'Jakarta (id-cgk-1, E1)' },
                    { value: 'jp-osa-3', label: 'Osaka (jp-osa-3, E3)' },
                    { value: 'jp-tyo-1', label: 'Tokyo 3 (jp-tyo-1, E3)' },
                    { value: 'sg-sin-1', label: 'Singapore 2 (sg-sin-1, E3)' },
                    // Limited availability: kept for existing buckets and imported profiles.
                    { value: 'fr-par-13', label: 'Paris 2 (fr-par-13, E3)' },
                    { value: 'eu-central-1', label: 'Frankfurt (eu-central-1, E0)' },
                    { value: 'it-mil-1', label: 'Milan (it-mil-1, E1)' },
                    { value: 'es-mad-1', label: 'Madrid (es-mad-1, E1)' },
                    { value: 'nl-ams-1', label: 'Amsterdam (nl-ams-1, E1)' },
                    { value: 'se-sto-1', label: 'Stockholm (se-sto-1, E1)' },
                    { value: 'us-sea-9', label: 'Seattle (us-sea-9, E3)' },
                    { value: 'us-ord-1', label: 'Chicago (us-ord-1, E1)' },
                    { value: 'us-lax-1', label: 'Los Angeles (us-lax-1, E1)' },
                    { value: 'us-iad-1', label: 'Washington, DC (us-iad-1, E1)' },
                    { value: 'us-iad-10', label: 'Washington, DC (us-iad-10, E1)' },
                    { value: 'us-mia-1', label: 'Miami (us-mia-1, E1)' },
                    { value: 'us-east-1', label: 'Newark (us-east-1, E0)' },
                    { value: 'us-southeast-1', label: 'Atlanta (us-southeast-1, E0)' },
                    { value: 'in-maa-1', label: 'Chennai (in-maa-1, E1)' },
                    { value: 'jp-osa-1', label: 'Osaka (jp-osa-1, E1)' },
                    { value: 'in-bom-1', label: 'Mumbai 2 (in-bom-1, E3)' },
                    { value: 'ap-south-1', label: 'Singapore (ap-south-1, E0)' },
                    { value: 'au-mel-1', label: 'Melbourne (au-mel-1, E2)' },
                ],
                group: 'server',
                helpText: 'The id in the endpoint of the bucket, such as de-fra-1 in de-fra-1.linodeobjects.com. An access key works only in the regions chosen when it was created',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        // An S3 endpoint of type E3 answers 405 to HEAD; the public region list answers 200.
        healthCheckUrl: 'https://api.linode.com/v4/regions',
        helpUrl: 'https://techdocs.akamai.com/cloud-computing/docs/object-storage',
        signupUrl: 'https://login.linode.com/signup',
    },
    {
        id: 'storj',
        name: 'Storj',
        description: 'Decentralized S3-compatible cloud storage',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#2683FF',
        stable: true,
        contactVerified: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'S3 Gateway access grant → Access Key' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'S3 Gateway access grant → Secret Key' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-storj-bucket' },
            {
                key: 'endpoint',
                label: 'Satellite Gateway',
                type: 'select',
                required: true,
                options: [
                    { value: 'https://gateway.storjshare.io', label: 'US1: North America' },
                    { value: 'https://gateway.eu1.storjshare.io', label: 'EU1: Europe' },
                    { value: 'https://gateway.ap1.storjshare.io', label: 'AP1: Asia-Pacific' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://gateway.storjshare.io',
        helpUrl: 'https://storj.dev/dcs/api/s3/s3-compatible-gateway',
        signupUrl: 'https://www.storj.io/signup',
    },
    {
        id: 'alibaba-oss',
        name: 'Alibaba Cloud OSS',
        description: 'S3-compatible object storage (China & global)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#FF6A00',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, label: 'AccessKey ID', helpText: 'RAM Console → AccessKey Management → AccessKeyId' },
            { ...COMMON_FIELDS.secretAccessKey, label: 'AccessKey Secret', helpText: 'RAM Console → AccessKey Management → AccessKeySecret' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-oss-bucket', helpText: 'Bucket name from OSS Console → Bucket List' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                options: [
                    { value: 'cn-hangzhou', label: 'Hangzhou (China East)' },
                    { value: 'cn-shanghai', label: 'Shanghai (China East)' },
                    { value: 'cn-beijing', label: 'Beijing (China North)' },
                    { value: 'cn-shenzhen', label: 'Shenzhen (China South)' },
                    { value: 'ap-southeast-1', label: 'Singapore (SE Asia)' },
                    { value: 'us-west-1', label: 'Silicon Valley (US)' },
                    { value: 'eu-central-1', label: 'Frankfurt (Europe)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://oss-us-west-1.aliyuncs.com',
        helpUrl: 'https://www.alibabacloud.com/help/en/oss/developer-reference/use-aws-sdks-to-access-oss',
        signupUrl: 'https://account.alibabacloud.com/register/intl_register.htm',
    },
    {
        id: 'tencent-cos',
        name: 'Tencent Cloud COS',
        description: 'S3-compatible object storage (China & global)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#006EFF',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, label: 'SecretId', helpText: 'CAM Console → API Keys → SecretId' },
            { ...COMMON_FIELDS.secretAccessKey, label: 'SecretKey' },
            {
                ...COMMON_FIELDS.bucket,
                placeholder: 'mybucket-1250000000',
                helpText: 'Bucket name must include APPID suffix (e.g. mybucket-1250000000)',
            },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                options: [
                    { value: 'ap-guangzhou', label: 'Guangzhou (China South)' },
                    { value: 'ap-beijing', label: 'Beijing (China North)' },
                    { value: 'ap-shanghai', label: 'Shanghai (China East)' },
                    { value: 'ap-chengdu', label: 'Chengdu (China West)' },
                    { value: 'ap-singapore', label: 'Singapore (SE Asia)' },
                    { value: 'na-siliconvalley', label: 'Silicon Valley (US)' },
                    { value: 'eu-frankfurt', label: 'Frankfurt (Europe)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://cos.ap-guangzhou.myqcloud.com',
        helpUrl: 'https://www.tencentcloud.com/document/product/436/32537',
        signupUrl: 'https://www.tencentcloud.com/account/register',
    },
    {
        id: 'filelu-s3',
        name: 'FileLu S5 (S3)',
        description: 'FileLu S3-compatible object storage (enable in Account Settings)',
        protocol: 's3',
        category: 's3',
        icon: 'Bucket',
        color: '#8B5CF6',
        stable: true,
        contactVerified: true,
        fields: [
            {
                ...COMMON_FIELDS.accessKeyId,
                helpText: 'Account Settings → FileLu S5 Object Storage → Access Key ID',
            },
            {
                ...COMMON_FIELDS.secretAccessKey,
                helpText: 'Account Settings → FileLu S5 Object Storage → Secret Access Key',
            },
            {
                ...COMMON_FIELDS.bucket,
                placeholder: 'my-filelu-bucket',
                helpText: 'Your FileLu S5 bucket name',
            },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                options: [
                    { value: 'global', label: 'Global (default)' },
                    { value: 'us-east', label: 'US East' },
                    { value: 'eu-central', label: 'EU Central' },
                    { value: 'ap-southeast', label: 'AP Southeast' },
                    { value: 'me-central', label: 'ME Central' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://filelu.com/api/',
        helpUrl: 'https://filelu.com/pages/faq/',
        signupUrl: 'https://filelu.com/register/',
    },
    {
        id: 'yandex-storage',
        name: 'Yandex Object Storage',
        description: 'S3-compatible cloud storage by Yandex Cloud (Russia)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#FF6600',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Yandex Cloud Console → Service Accounts → Static Access Keys → Key ID' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Yandex Cloud Console → Service Accounts → Static Access Keys → Secret Key' },
            { ...COMMON_FIELDS.bucket, helpText: 'Yandex Cloud Console → Object Storage → Bucket name' },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://storage.yandexcloud.net',
        helpUrl: 'https://yandex.cloud/en/docs/storage/',
        signupUrl: 'https://console.yandex.cloud/',
    },
    {
        id: 'digitalocean-spaces',
        name: 'DigitalOcean Spaces',
        description: 'S3-compatible object storage with built-in CDN',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#0069FF',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, label: 'Spaces Key', helpText: 'API → Spaces Keys → Key' },
            { ...COMMON_FIELDS.secretAccessKey, label: 'Spaces Secret', helpText: 'API → Spaces Keys → Secret' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-space-name', label: 'Space Name', helpText: 'Spaces Object Storage → Create → Space name' },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                options: [
                    { value: 'nyc3', label: 'New York 3' },
                    { value: 'sfo3', label: 'San Francisco 3' },
                    { value: 'ams3', label: 'Amsterdam 3' },
                    { value: 'sgp1', label: 'Singapore 1' },
                    { value: 'fra1', label: 'Frankfurt 1' },
                    { value: 'syd1', label: 'Sydney 1' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://nyc3.digitaloceanspaces.com',
        helpUrl: 'https://docs.digitalocean.com/products/spaces/',
        signupUrl: 'https://cloud.digitalocean.com/registrations/new',
    },
    {
        id: 'oracle-cloud',
        name: 'Oracle Cloud',
        description: 'S3-compatible object storage (20 GB always free)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#C74634',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, label: 'Access Key', helpText: 'Identity → Users → Customer Secret Keys → Access Key' },
            { ...COMMON_FIELDS.secretAccessKey, label: 'Secret Key', helpText: 'Identity → Users → Customer Secret Keys → Secret Key' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-oci-bucket', helpText: 'Object Storage → Buckets → Bucket name' },
            {
                key: 'endpoint',
                label: 'S3 Endpoint',
                type: 'url',
                required: true,
                placeholder: 'es. <namespace>.compat.objectstorage.<region>.oraclecloud.com',
                helpText: 'Format: namespace.compat.objectstorage.region.oraclecloud.com',
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://objectstorage.us-ashburn-1.oraclecloud.com',
        helpUrl: 'https://docs.oracle.com/en-us/iaas/Content/Object/Tasks/s3compatibleapi.htm',
        signupUrl: 'https://signup.cloud.oracle.com/',
    },

    {
        id: 'minio',
        name: 'MinIO',
        description: 'High-performance self-hosted S3-compatible object storage',
        protocol: 's3',
        category: 's3',
        icon: 'Bucket',
        color: '#C72C48',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, placeholder: 'minioadmin', helpText: 'MinIO Console → Access Keys → Access Key' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'MinIO Console → Access Keys → Secret Key' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-bucket', helpText: 'MinIO Console → Buckets → Bucket name' },
            {
                ...COMMON_FIELDS.endpoint,
                label: 'MinIO Endpoint',
                placeholder: 'es. minio.example.com:9000',
                helpText: 'Your MinIO server address (without https://)',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        helpUrl: 'https://min.io/docs/minio/linux/index.html',
        signupUrl: 'https://min.io/download',
    },
    {
        id: 'quotaless-s3',
        name: 'Quotaless S3',
        description: 'Quotaless cloud storage via S3-compatible API (MinIO)',
        protocol: 's3',
        category: 's3',
        icon: 'Bucket',
        color: '#2563EB',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.accessKeyId,
                helpText: 'Client Area → S3 Account Details → Access Key ID',
            },
            {
                ...COMMON_FIELDS.secretAccessKey,
                helpText: 'Client Area → S3 Account Details → Secret Access Key',
            },
            {
                ...COMMON_FIELDS.bucket,
                placeholder: 'personal-files',
                helpText: 'Your Quotaless bucket name',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://io.quotaless.cloud:8000',
        helpUrl: 'https://quotaless.cloud/',
        signupUrl: 'https://quotaless.cloud/clientarea/index.php?rp=/login',
    },
    {
        id: 'filen-desktop-s3',
        name: 'Filen Desktop (local S3)',
        description: 'Local S3-compatible bridge to a logged-in Filen Desktop instance. Default port 1800, runs on 127.0.0.1 via local.s3.filen.io. Path-style addressing; each top-level folder of your Filen drive is a bucket.',
        protocol: 's3',
        category: 's3',
        icon: 'HardDrive',
        color: '#0033FF',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.accessKeyId,
                label: 'Access key',
                placeholder: 'admin',
                helpText: 'Set in Filen Desktop > Network Drive > S3. Maximum 32 characters; . , : ; " \' \\ / | _ - are rejected. Not your Filen account email. Leave empty to try "admin".',
            },
            {
                ...COMMON_FIELDS.secretAccessKey,
                label: 'Secret key',
                placeholder: 'admin',
                helpText: 'Set in Filen Desktop > Network Drive > S3. Maximum 32 characters; . , : ; " \' \\ / | _ - are rejected. Not your Filen account password. Leave empty to try "admin".',
            },
            {
                ...COMMON_FIELDS.bucket,
                label: 'Bucket (top-level Filen folder)',
                placeholder: 'Press {ui:connection.discovery.fetch} to list your folders',
                helpText: 'Filen Desktop serves every top-level folder of your Filen drive as an S3 bucket. Pick the folder to open. Files directly in the Filen root are not reachable over S3: use the native Filen connection or the Filen Desktop WebDAV bridge for those.',
            },
        ],
        features: { shareLink: false, sync: true },
        healthCheckUrl: 'https://local.s3.filen.io:1800',
        helpUrl: 'https://docs.filen.io/docs/desktop/network-drive',
        signupUrl: 'https://filen.io',
        setupInstructions: [
            'Open Filen Desktop and sign in with your Filen account',
            'Go to Settings > Network Drive > S3',
            'Choose an access key and secret key (different from your account)',
            'Leave {ui:connection.accessKeyId} and {ui:connection.secretAccessKey} blank to use Filen Desktop\'s default "admin"/"admin"; AeroFTP fills them automatically (it does not store them silently)',
            'Toggle "Enabled" and pick port 1800 (default) or a custom one',
            'Filen Desktop serves HTTPS with a self-signed certificate by default, or plain HTTP if you switched it: on the default port 1800 AeroFTP detects which one when it connects or fetches, so there is nothing to change here',
            'On a custom port, open {ui:protocol.advanced}, press {ui:common.edit} and {ui:protocol.advancedUnlock}, and enter in {ui:protocol.s3Endpoint} the scheme and port Filen Desktop serves (for example http://local.s3.filen.io:1801) before you press {ui:connection.discovery.fetch}: the scheme is detected only on port 1800',
            'The S3 region is "filen", set by AeroFTP',
            'Enter the keys, then press {ui:connection.discovery.fetch} next to {field:bucket}: Filen Desktop lists every top-level folder of your Filen drive as a bucket. Pick the one to open. Files directly in the Filen root are not reachable over S3.',
            'For full feature parity (storage quota, trash, share-link passwords, versioning, file/folder passwords, TOTP passthrough) connect through the native Filen API attachment instead: it covers everything this S3 bridge cannot expose.',
            'Keep Filen Desktop running while you connect from AeroFTP',
        ],
    },
    {
        id: 's3drive',
        name: 'S3Drive',
        description: 'S3-compatible cloud built on Storj (12 GB free). Storage quota is not exposed by the standard S3 API.',
        protocol: 's3',
        category: 's3',
        icon: 'HardDrive',
        color: '#0E7490',
        // Verified live on 2026-08-26 against the dev-vault profile: connect,
        // list, put, get with byte-identical content, and delete. The flag had
        // been sitting here with no recorded reason, which is the only thing
        // that kept it unverified for months.
        stable: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, placeholder: 'AKIA...', helpText: 'From S3Drive: open the "Setup with Rclone" page and copy the access_key_id value.' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'From S3Drive: same "Setup with Rclone" page, copy the secret_access_key value.' },
            { ...COMMON_FIELDS.bucket, placeholder: 'your-s3drive-bucket', helpText: 'The bucket created for your S3Drive account (visible in the S3Drive desktop app or in your generated rclone.conf).' },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://storage.kapsa.io',
        helpUrl: 'https://docs.s3drive.app/advanced/rclone_setup',
        signupUrl: 'https://s3drive.app',
        setupInstructions: [
            'Sign in to S3Drive (free plan includes 12 GB on Storj)',
            'In the S3Drive desktop app open Settings, then "Setup with Rclone"',
            'Generate the rclone configuration to reveal the S3 credentials issued for your account',
            'Copy access_key_id, secret_access_key and the bucket name into {ui:connection.accessKeyId}, {ui:connection.secretAccessKey} and {field:bucket}',
            'The same rclone snippet names the endpoint: if it is not storage.kapsa.io, open {ui:protocol.advanced}, press {ui:common.edit}, then {ui:protocol.advancedUnlock}, and change {ui:protocol.s3Endpoint}. The region is us-east-1, set by AeroFTP',
        ],
    },
    {
        id: 'neon-s3',
        name: 'Neon Object Storage',
        description: 'S3-compatible object storage in a Neon project (5 GB free per project)',
        protocol: 's3',
        category: 's3',
        icon: 'Cloud',
        color: '#84CC16',
        stable: true,
        // Neon accepted AeroFTP in its Open Source Program (2026-12).
        sponsorProgram: 'Neon Open Source Program',
        contactVerified: true,
        fields: [
            { ...COMMON_FIELDS.accessKeyId, helpText: 'Neon Console → Storage → Connect → S3 credentials (or `neon credentials create --scope storage:read --scope storage:write`)' },
            { ...COMMON_FIELDS.secretAccessKey, helpText: 'Neon Console → Connect → Storage tab → Reveal credential (or `neon credentials reveal <token_id>`); it can be shown again later' },
            { ...COMMON_FIELDS.bucket, placeholder: 'my-neon-bucket', helpText: 'Bucket created in the Neon Console Storage tab' },
            {
                ...COMMON_FIELDS.endpoint,
                placeholder: 'https://<branch-id>.storage.<cell>.<region>.aws.neon.tech',
                helpText: 'Neon Console → Connect → Storage tab → S3 endpoint (each branch has its own)',
            },
            {
                key: 'region',
                label: 'Region',
                type: 'select',
                required: true,
                // The four regions rclone's Neon provider publishes
                // (backend/s3/provider/Neon.yaml, rclone v1.76.0).
                options: [
                    { value: 'eu-central-1', label: 'EU Central 1 (Frankfurt)' },
                    { value: 'us-east-1', label: 'US East 1 (N. Virginia)' },
                    { value: 'us-east-2', label: 'US East 2 (Ohio)' },
                    { value: 'ap-southeast-1', label: 'AP Southeast 1 (Singapore)' },
                ],
                group: 'server',
            },
        ],
        features: {
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://neon.com',
        helpUrl: 'https://neon.com/docs/storage/overview',
        signupUrl: 'https://console.neon.tech',
    },

    // =========================================================================
    // WEBDAV PROVIDERS
    // =========================================================================
    {
        id: '4shared',
        name: '4shared',
        description: 'File hosting with 15 GB free storage (OAuth 1.0)',
        protocol: 'fourshared',
        category: 'oauth',
        icon: 'Cloud',
        color: '#008BF6',
        stable: true,
        fields: [],
        healthCheckUrl: 'https://webdav.4shared.com',
        features: { shareLink: false, sync: true },
        helpUrl: 'https://www.4shared.com/developer/docs/index.jsp',
        signupUrl: 'https://www.4shared.com/reg0.jsp',
    },
    {
        id: '4shared-webdav',
        name: '4shared (WebDAV)',
        description: '4shared cloud storage via WebDAV',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#008BF6',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'email@example.com', pattern: '^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$', patternMessageKey: 'connection.fieldExpectsEmail' },
            { ...COMMON_FIELDS.password, label: 'Password', helpText: 'Your regular 4shared login password' },
        ],
        features: { shareLink: false, sync: true },
        healthCheckUrl: 'https://webdav.4shared.com',
        helpUrl: 'https://www.4shared.com/developer/docs/index.jsp',
        signupUrl: 'https://www.4shared.com/reg0.jsp',
        setupInstructions: [
            'Use your 4shared account email as the username',
            'Use your regular 4shared login password',
        ],
    },
    {
        id: 'cloudme',
        name: 'CloudMe',
        description: 'Swedish cloud storage with WebDAV (3 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#00AEEF',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, placeholder: 'Your CloudMe username', pattern: '^[^@\\s]+$', patternMessageKey: 'connection.fieldNotEmail' },
            { ...COMMON_FIELDS.password },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://webdav.cloudme.com',
        helpUrl: 'https://www.cloudme.com/en/webdav',
        signupUrl: 'https://www.cloudme.com/signup',
    },
    {
        id: 'puter-webdav',
        name: 'Puter',
        description: 'Puter cloud storage via WebDAV (200 MB free, no card)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#8B5CF6',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                placeholder: 'Your Puter username',
                helpText: 'The username in Puter under Settings > Account > Username, not your email: it names your drive, https://dav.puter.com/{username}',
                pattern: '^[^@]*$',
                patternMessageKey: 'connection.puterUsernameIsEmail',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'API token',
                placeholder: 'Paste your Puter API token',
                helpText: 'Puter > Settings > Account > API Token > Create token. AeroFTP signs in with the token; your Puter password is not used',
            },
        ],
        setupInstructions: [
            'The free plan is small: 200 MB in total, no card, useful to try and evaluate Puter, not for a backup library; a paid Puter plan adds storage',
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://api.puter.com',
        helpUrl: 'https://docs.puter.com',
        signupUrl: 'https://puter.com',
    },
    {
        id: 'drivehq',
        name: 'DriveHQ',
        description: 'Enterprise cloud storage and file sharing',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'HardDrive',
        color: '#0066CC',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, placeholder: 'Your DriveHQ username' },
            { ...COMMON_FIELDS.password },
        ],
        features: {
            shareLink: false, // DriveHQ has separate API for sharing
            sync: true,
        },
        healthCheckUrl: 'https://webdav.drivehq.com',
        helpUrl: 'https://www.drivehq.com/help/',
        signupUrl: 'https://www.drivehq.com/secure/SignUp.aspx',
    },
    {
        id: 'mailru-cloud',
        name: 'Mail.ru Cloud',
        description: 'Russian cloud storage with WebDAV (8 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#005FF9',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'name@mail.ru' },
            {
                ...COMMON_FIELDS.password,
                label: 'App Password',
                helpText: 'Account Settings, Security, Passwords for external applications (not your mailbox password)',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://webdav.cloud.mail.ru',
        passwordGenUrl: 'https://account.mail.ru/user/2-step-auth/passwords/',
        helpUrl: 'https://help.mail.ru/cloud/desktop/webdav/',
        signupUrl: 'https://cloud.mail.ru',
        setupInstructions: [
            'Use your full mailbox address as the username (name@mail.ru, also inbox.ru, list.ru, bk.ru, internet.ru)',
            'Generate an app password at account.mail.ru, Security, Passwords for external applications (mailbox password rejected since 2022)',
            'If the app password does not work, recreate it with Full access to Mail, Cloud and Calendar (Cloud-only scope is known to fail with third-party clients)',
        ],
    },
    {
        id: 'dosya-webdav',
        name: 'Dosya (WebDAV)',
        description: 'Dosya cloud storage over WebDAV with an API key (5 GB free, no card)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#16A34A',
        stable: true,
        serverCompletedByUser: true,
        fields: [
            {
                ...COMMON_FIELDS.server,
                label: 'WebDAV URL',
                placeholder: 'https://api.dosya.dev/webdav/ws_.../All/',
                helpText: 'Add your workspace: /webdav/<workspace id or name>/All/ (ws_... from Integrations). Only All can be written to',
            },
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'name@example.com' },
            {
                ...COMMON_FIELDS.password,
                label: 'API key',
                helpText: 'A dos_ API key with WebDAV enabled (Profile → API keys), not your account password',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://api.dosya.dev',
        helpUrl: 'https://dosya.dev/developer/webdav/',
        signupUrl: 'https://dosya.dev',
    },
    {
        id: 'gmx-webdav',
        name: 'GMX (WebDAV)',
        description: 'GMX cloud storage over WebDAV with an app password (2 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#1C449B',
        // Not verified live: 1&1 refused every signup we tried (2026-12-21).
        stable: false,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'name@gmx.com' },
            {
                ...COMMON_FIELDS.password,
                label: 'App password',
                helpText: 'Security Options → Manage application-specific passwords. Not your mailbox password',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://storage-file-eu.gmx.com',
        helpUrl: 'https://support.gmx.com/cloud/network-drive/index.html',
        signupUrl: 'https://signup.gmx.com',
        setupInstructions: [
            'Use the full email address and an application-specific password. Log in on the web at least every six months: free accounts can lose files after six months without a login',
        ],
    },
    {
        id: 'mailcom-webdav',
        name: 'mail.com (WebDAV)',
        description: 'mail.com cloud storage over WebDAV with an app password (2 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#004788',
        // Not verified live: 1&1 refused every signup we tried (2026-12-21).
        stable: false,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'name@mail.com' },
            {
                ...COMMON_FIELDS.password,
                label: 'App password',
                helpText: 'Security Options → Manage application-specific passwords. Not your mailbox password',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://storage-file-us.mail.com',
        helpUrl: 'https://support.mail.com/cloud/network-drive/mac.html',
        signupUrl: 'https://signup.mail.com',
        setupInstructions: [
            'Use the full email address and an application-specific password. Log in on the web at least every six months: free accounts can lose files after six months without a login',
        ],
    },
    {
        id: 'lifetimecloud',
        name: 'LifetimeCloud',
        description: 'LifetimeCloud storage via WebDAV (1 GB free, no card)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#2563EB',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                placeholder: 'Your LifetimeCloud username',
                helpText: 'Used to fill https://lifetimecloud.me/dav/{username}/ automatically',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'WebDAV token',
                placeholder: 'Paste WebDAV token (not your LifetimeCloud account password)',
                helpText: 'Profile > Enable WebDAV > Generate WebDAV token (not your LifetimeCloud account password)',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://lifetimecloud.me/',
        passwordGenUrl: 'https://lifetimecloud.me/profile',
        helpUrl: 'https://lifetimecloud.me/articles/rclone-webdav-guide.html',
        signupUrl: 'https://lifetimecloud.me/register',
        setupInstructions: [
            'The free plan has no time limit but limited use: 1 GB, at most 50 MB per file and 50 files, no card',
            'Sign in to your LifetimeCloud profile, enable WebDAV, and generate a WebDAV token (if compromised, regenerate it)',
            'Enter that token in {field:password}, not your LifetimeCloud account password',
            'Plain WebDAV transfers are HTTPS-only without provider-side end-to-end encryption, and WebDAV deletes are permanent (no Trash)',
            'Files uploaded from the LifetimeCloud website or apps are listed over WebDAV but download as encrypted data: download those from the website',
            'Optional: enable an AeroCrypt or rclone-crypt overlay in this profile for client-side encryption',
        ],
    },
    {
        id: 'koofr',
        name: 'Koofr',
        description: 'EU-based privacy-friendly cloud (10 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#00B4A0',
        stable: true,
        contactVerified: true,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'email@example.com', pattern: '^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$', patternMessageKey: 'connection.fieldExpectsEmail' },
            {
                ...COMMON_FIELDS.password,
                label: 'App Password',
                helpText: 'Koofr → Preferences → Password → App Passwords (not your login password)',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://app.koofr.net/dav/Koofr',
        passwordGenUrl: 'https://app.koofr.net/app/admin/preferences/password',
        helpUrl: 'https://app.koofr.net/help/webdav',
        signupUrl: 'https://app.koofr.net/signup',
    },
    {
        id: 'megacmd-webdav',
        name: 'MEGAcmd (local WebDAV)',
        description: 'Local WebDAV bridge to MEGA via the official MEGAcmd CLI. Anonymous, runs on 127.0.0.1.',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Server',
        color: '#D9272E',
        stable: true,
        fields: [],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'http://127.0.0.1:4443/',
        helpUrl: 'https://mega.io/cmd',
        signupUrl: 'https://mega.io/cmd',
        setupInstructions: [
            'Install MEGAcmd from https://mega.io/cmd',
            'Open the MEGAcmd terminal and run: login your-email@example.com',
            'Just connect: AeroFTP runs "mega-webdav /" itself to start the bridge and read its address (no manual step). {ui:connection.forms.fetchUrl} below is an optional manual refresh.',
            'To serve over TLS, first run webdav in MEGAcmd to list the locations it serves, then webdav -d --all (it stops every one of them, not only the plain one) and webdav / --tls --certificate=<file> --key=<file>, with a certificate this computer trusts (AeroFTP checks it). Serve again, with the same --tls options, each other location you still need, and point its other clients at the new https:// address. On each connect AeroFTP uses the address mega-webdav / prints',
        ],
    },
    {
        id: 'filen-desktop-webdav',
        name: 'Filen Desktop (local WebDAV)',
        description: 'Local WebDAV bridge to a logged-in Filen Desktop instance. Default port 1900, runs on 127.0.0.1 via local.webdav.filen.io.',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Server',
        color: '#0033FF',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                label: 'WebDAV username',
                placeholder: 'admin',
                helpText: 'Set in Filen Desktop > Network Drive > WebDAV. Maximum 32 characters; . , : ; " \' \\ / | _ - are rejected. Not your Filen account email. Leave empty to try "admin".',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'WebDAV password',
                placeholder: 'admin',
                helpText: 'Set in Filen Desktop > Network Drive > WebDAV. Maximum 32 characters; . , : ; " \' \\ / | _ - are rejected. Not your Filen account password. Leave empty to try "admin".',
            },
        ],
        features: { shareLink: false, sync: true },
        healthCheckUrl: 'http://local.webdav.filen.io:1900',
        helpUrl: 'https://docs.filen.io/docs/desktop/network-drive',
        signupUrl: 'https://filen.io',
        setupInstructions: [
            'Open Filen Desktop and sign in with your Filen account',
            'Go to Settings > Network Drive > WebDAV',
            'Choose a username and password (different from your account)',
            'Leave {field:username} and {field:password} blank to use Filen Desktop\'s default "admin"/"admin"; AeroFTP fills them automatically (it does not store them silently)',
            'Toggle "Enabled" and pick port 1900 (default) or a custom one',
            'Filen Desktop serves HTTP or HTTPS as its HTTP Protocol setting says: on the default port 1900 AeroFTP detects which one when it connects, so there is nothing to match here',
            'On a custom port, open {ui:protocol.advanced}, press {ui:common.edit} and {ui:protocol.advancedUnlock}, and set {ui:connection.port} to the port Filen Desktop serves. AeroFTP connects there over plain HTTP: it detects the scheme and accepts the bridge\'s self-signed HTTPS certificate only on port 1900, so on a custom port set the HTTP Protocol in Filen Desktop to HTTP',
            'Keep Filen Desktop running while you connect from AeroFTP',
        ],
    },
    {
        id: 'opendrive-webdav',
        name: 'OpenDrive (WebDAV)',
        description: 'OpenDrive cloud storage via WebDAV',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#0099CC',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'email@example.com', pattern: '^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$', patternMessageKey: 'connection.fieldExpectsEmail' },
            { ...COMMON_FIELDS.password, label: 'Password', helpText: 'Your regular OpenDrive login password' },
        ],
        features: { shareLink: false, sync: true },
        healthCheckUrl: 'https://webdav.opendrive.com',
        helpUrl: 'https://www.opendrive.com/webdav',
        signupUrl: 'https://www.opendrive.com',
    },
    {
        id: 'pcloud-webdav',
        name: 'pCloud Drive (WebDAV)',
        description: 'Swiss cloud storage via WebDAV',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#00C26F',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'email@example.com' },
            { ...COMMON_FIELDS.password, label: 'Password', helpText: 'Your regular pCloud login password' },
        ],
        features: { shareLink: false, sync: true },
        healthCheckUrl: 'https://webdav.pcloud.com',
        helpUrl: 'https://help.pcloud.com/article/webdav',
        signupUrl: 'https://www.pcloud.com',
        setupInstructions: [
            'Use your pCloud account email as the username',
            'Use your regular pCloud login password',
            'The default server https://webdav.pcloud.com serves the US data region',
            'European region accounts: change the server to https://ewebdav.pcloud.com',
            'On the first connection pCloud may email a "New login attempt. Is this you?" confirmation: approve it to continue',
            'That confirmation email is sent by team@pcloud.com: ignore any lookalike sender',
        ],
    },
    {
        id: 'yandexdisk-webdav',
        name: 'Yandex Disk (WebDAV)',
        description: 'Yandex Disk cloud storage via WebDAV (5 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#FFCC00',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, label: 'Email', placeholder: 'your@yandex.com' },
            { ...COMMON_FIELDS.password, label: 'App Password', helpText: 'Generate an app password at id.yandex.com (not your login password)' },
        ],
        features: { shareLink: false, sync: true },
        healthCheckUrl: 'https://webdav.yandex.ru',
        helpUrl: 'https://yandex.com/support/disk/',
        signupUrl: 'https://passport.yandex.com/registration',
        passwordGenUrl: 'https://id.yandex.com/security/app-passwords',
    },
    {
        id: 'jianguoyun',
        name: 'Jianguoyun',
        description: 'Popular Chinese cloud storage with WebDAV (3 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        contactVerified: true,
        icon: 'Cloud',
        color: '#3A9BDC',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                label: 'Email',
                placeholder: 'email@example.com',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'App Password',
                helpText: 'Account Settings → Security Options → App Passwords (not your login password)',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://dav.jianguoyun.com',
        helpUrl: 'https://help.jianguoyun.com/?p=2064',
        signupUrl: 'https://www.jianguoyun.com/d/signup',
    },
    {
        id: 'infinicloud',
        name: 'InfiniCLOUD',
        description: 'Japanese cloud storage with WebDAV (25 GB free)',
        protocol: 'webdav',
        category: 'webdav',
        contactVerified: true,
        icon: 'Cloud',
        color: '#00A0E9',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.server,
                label: 'WebDAV URL',
                placeholder: 'https://<node>.teracloud.jp',
                helpText: 'My Page → Apps Connection → your personal WebDAV URL',
            },
            {
                ...COMMON_FIELDS.username,
                // The WebDAV Connection ID is the InfiniCLOUD User ID, not the
                // account email (InfiniCLOUD help, Apps Connection page).
                label: 'User ID',
                placeholder: 'your-user-id',
                helpText: 'My Page → Apps Connection → Connection ID (your InfiniCLOUD User ID)',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'Apps Password',
                helpText: 'My Page → Apps Connection → Generate Apps Password (not your login password)',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://infini-cloud.net',
        helpUrl: 'https://infini-cloud.net/en/developer_webdav.html',
        signupUrl: 'https://sso.infinicloud.com/realms/one/account/mypage',
    },
    {
        id: 'seafile',
        name: 'Seafile',
        description: 'Open-source self-hosted cloud storage with WebDAV',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#E86C00',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.server, placeholder: 'es. https://your-server.com/seafdav/' },
            { ...COMMON_FIELDS.username, placeholder: 'Your Seafile email' },
            { ...COMMON_FIELDS.password },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://cloud.seafile.com',
        helpUrl: 'https://manual.seafile.com/latest/',
        signupUrl: 'https://cloud.seafile.com/accounts/register/',
    },
    {
        id: 'hetzner-storage-box',
        name: 'Hetzner Storage Box',
        description: 'Hetzner online storage with SFTP access (port 23)',
        protocol: 'sftp',
        category: 'ftp',
        icon: 'HardDrive',
        color: '#D50C2D',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                placeholder: 'u123456',
                helpText: 'Your Storage Box username (e.g. u123456)',
            },
            { ...COMMON_FIELDS.password },
            {
                key: 'server',
                label: 'Server',
                type: 'text' as const,
                required: true,
                placeholder: 'es. u123456.your-storagebox.de',
                helpText: 'Format: {username}.your-storagebox.de',
                group: 'server' as const,
            },
        ],
        features: {
            sync: true,
        },
        helpUrl: 'https://www.hetzner.com/storage/storage-box/',
        signupUrl: 'https://accounts.hetzner.com/login',
    },
    {
        // sftp.dosya.dev:2222 from the connection manifest. Password login
        // only: the gateway has no SSH key login, and 5 failed logins from one
        // IP within a minute ban that IP for 15 minutes.
        id: 'dosya-sftp',
        name: 'Dosya (SFTP)',
        description: 'Dosya cloud storage over SFTP with an API key (5 GB free, no card)',
        protocol: 'sftp',
        category: 'ftp',
        icon: 'Cloud',
        color: '#16A34A',
        // Tried live 2026-12-21 and 2026-12-24. One `rm` answered Timeout
        // although the file was gone; 24 in a row after it did not.
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                label: 'Account email',
                placeholder: 'name@example.com',
                helpText: 'The email of your Dosya account, with the same capital letters',
                pattern: '^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$',
                patternMessageKey: 'connection.fieldExpectsEmail',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'API Key',
                helpText: 'A dos_ API key with SFTP allowed (Profile > API keys). Not your account password',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        helpUrl: 'https://help.dosya.dev/integrations/sftp-connect',
        signupUrl: 'https://dosya.dev',
        setupInstructions: [
            'Use your Dosya account email as the username, with the same capital letters',
            'Use a dos_ API key as the password: Read-only or Full scope, SFTP allowed, not anchored to a folder and with no IP allowlist (such keys are refused over SFTP)',
            'The server key is ED25519 SHA256:on10rX3hp/rGeg5i9oZ6OUb5+mPgMKmvT/oH1U1k5Mw: compare it with the fingerprint shown when you first connect',
            'The root lists your workspaces; files go inside /<workspace>/',
            'One upload can be at most 352 MiB and cannot be resumed; use the Dosya API or S3 method for larger files',
            'Five failed logins from one IP within a minute block that IP for 15 minutes',
        ],
    },
    {
        id: 'sourceforge',
        name: 'SourceForge',
        description: 'Upload releases to SourceForge File Release System via SFTP',
        protocol: 'sftp',
        category: 'ftp',
        icon: 'Package',
        color: '#FF6600',
        stable: true,
        contactVerified: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                placeholder: 'your-sf-username',
                helpText: 'Your SourceForge username',
            },
            {
                ...COMMON_FIELDS.password,
                helpText: 'Password or use SSH key authentication',
            },
        ],
        features: {
            sync: false,
        },
        healthCheckUrl: 'https://sourceforge.net',
        helpUrl: 'https://docs.aeroftp.app/providers/sourceforge',
        signupUrl: 'https://sourceforge.net/user/registration',
    },
    {
        id: 'filelu-webdav',
        name: 'FileLu WebDAV',
        description: 'FileLu via WebDAV (enable in Account Settings)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Globe',
        color: '#8B5CF6',
        stable: true,
        contactVerified: true,
        fields: [
            {
                key: 'username',
                label: 'Username',
                type: 'text',
                required: true,
                placeholder: 'Your FileLu username',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'Password',
                type: 'password',
                required: true,
                helpText: 'Your FileLu account password',
                group: 'credentials',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://filelu.com/api/',
        helpUrl: 'https://filelu.com/pages/faq/',
        signupUrl: 'https://filelu.com/register/',
    },
    {
        id: 'quotaless-webdav',
        name: 'Quotaless WebDAV',
        description: 'Quotaless cloud storage via WebDAV (ownCloud)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Globe',
        color: '#2563EB',
        stable: true,
        fields: [
            { ...COMMON_FIELDS.username, placeholder: 'Your Quotaless username' },
            { ...COMMON_FIELDS.password },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://io.quotaless.cloud:8000',
        helpUrl: 'https://quotaless.cloud/',
        signupUrl: 'https://quotaless.cloud/clientarea/index.php?rp=/login',
    },
    {
        id: 'nextcloud',
        name: 'Nextcloud',
        description: 'Self-hosted cloud storage platform',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#0082C9',
        // Live-verified on two independent Nextcloud servers (self-hosted and
        // Tab.digital): auto-detected DAV endpoint, quota, transfers, share links.
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.server,
                label: 'Nextcloud URL',
                placeholder: 'es. https://cloud.example.com'
            },
            { ...COMMON_FIELDS.username },
            {
                ...COMMON_FIELDS.password,
                label: 'Password or App Token',
                helpText: 'Use an App Token for better security'
            },
        ],
        endpoints: {
            webdavPath: '/remote.php/dav/files/{username}/',
            shareLink: '/ocs/v2.php/apps/files_sharing/api/v1/shares',
        },
        features: {
            shareLink: true,
            sync: true,
            versioning: true,
            trash: true,
        },
        helpUrl: 'https://docs.nextcloud.com/',
        signupUrl: 'https://nextcloud.com/sign-up/',
    },
    {
        id: 'tabdigital',
        name: 'TAB.DIGITAL',
        description: 'TAB.DIGITAL (8 GB free, Nextcloud-based, EU/GDPR)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#04bb70',
        stable: true,
        // contactVerified intentionally NOT set: we are not in direct contact
        // with TAB.DIGITAL. Felicloud is, hence its "In direct contact for
        // priority support" footer; we should not claim the same here.
        // Felicloud-style minimal form: only username + password are visible.
        // The TAB.DIGITAL endpoint and port live under "Advanced" with the
        // pre-filled regional default (fie.nl), so non-NL users open Advanced
        // and Edit the subdomain (fie.de, fie.it, fie.se, fie.lv) once.
        fields: [
            {
                ...COMMON_FIELDS.username,
                label: 'Email',
                placeholder: 'email@example.com',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'Password or App Token',
                helpText: 'Use an App Token from Settings → Security → Devices for better security (required if 2FA is on).',
            },
        ],
        endpoints: {
            webdavPath: '/remote.php/dav/files/{username}/',
            shareLink: '/ocs/v2.php/apps/files_sharing/api/v1/shares',
        },
        features: {
            shareLink: true,
            sync: true,
            versioning: true,
            trash: true,
        },
        // Health check hits the marketing homepage rather than a regional
        // WebDAV endpoint: subdomains like fie.nl.tab.digital are per-user
        // and we don't know which one the operator will pick. The apex
        // domain is always reachable when the service is up, which is the
        // right granularity for the connection-screen TLS badge.
        healthCheckUrl: 'https://tab.digital',
        helpUrl: 'https://tab.digital/',
        signupUrl: 'https://tab.digital/',
    },
    {
        id: 'felicloud',
        name: 'Felicloud',
        description: 'Felicloud (10 GB free, Nextcloud-based, EU/GDPR)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#2196F3',
        stable: true,
        contactVerified: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                label: 'Email',
                placeholder: 'email@example.com',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'Password or App Token',
                helpText: 'Use an App Token from Settings → Security for better security',
            },
        ],
        endpoints: {
            webdavPath: '/remote.php/dav/files/{username}/',
            shareLink: '/ocs/v2.php/apps/files_sharing/api/v1/shares',
        },
        features: {
            shareLink: true,
            sync: true,
            // No versions: cloud.felicloud.com answers 404 on /remote.php/dav/versions/
            // (the versions app is off; measured 2026-11-16 next to a working trashbin).
            versioning: false,
            trash: true,
        },
        healthCheckUrl: 'https://cloud.felicloud.com',
        helpUrl: 'https://felicloud.com/en/help/',
        signupUrl: 'https://felicloud.com/en/signup/',
    },
    {
        id: 'murena',
        name: 'Murena Workspace',
        description: 'Murena Workspace (1 GB free, Nextcloud-based, EU)',
        protocol: 'webdav',
        category: 'webdav',
        icon: 'Cloud',
        color: '#F15A24',
        stable: true,
        fields: [
            {
                ...COMMON_FIELDS.username,
                placeholder: 'username',
                helpText: 'Your Murena user name, the part of your address before the @',
            },
            {
                ...COMMON_FIELDS.password,
                label: 'App password',
                helpText: 'Murena Workspace → Settings → Security → Devices & sessions → Create new app password',
            },
        ],
        endpoints: {
            webdavPath: '/remote.php/dav/files/{username}/',
            shareLink: '/ocs/v2.php/apps/files_sharing/api/v1/shares',
        },
        // Share links (OCS) and the trashbin are Nextcloud features the WebDAV
        // backend drives, live-tested 2026-11-16.
        features: {
            shareLink: true,
            sync: true,
            // No versions: murena.io answers 404 on /remote.php/dav/versions/
            // (the versions app is off, measured 2026-11-16), as Felicloud does;
            // the WebDAV backend shuts its versions gate for this id.
            versioning: false,
            trash: true,
        },
        healthCheckUrl: 'https://murena.io',
        helpUrl: 'https://doc.e.foundation/workspace/',
        signupUrl: 'https://murena.io/signup',
    },
    {
        id: 'blomp',
        name: 'Blomp',
        description: 'Blomp (40 GB free, OpenStack Swift)',
        protocol: 'swift',
        category: 'swift',
        icon: 'Cloud',
        color: '#7C3AED',
        // Live-verified: Blomp forbids the account (container) listing by design
        // (403), but the per-account Swift container named after the login email
        // works fully. swift.rs falls back to it; see discover_container().
        stable: true,
        contactVerified: true,
        fields: [
            {
                key: 'username',
                label: 'Email',
                type: 'email',
                required: true,
                placeholder: 'your@blomp.com',
                pattern: '^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$',
                patternMessageKey: 'connection.fieldExpectsEmail',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'Password',
                type: 'password',
                required: true,
                group: 'credentials',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
            versioning: false,
            trash: false,
        },
        healthCheckUrl: 'https://authenticate.blomp.com',
        helpUrl: 'https://support.blomp.com/viewforum.php?f=8',
        signupUrl: 'https://dashboard.blomp.com/register',
    },
    {
        id: 'mega',
        name: 'MEGA',
        description: 'Secure cloud storage with client-side encryption',
        protocol: 'mega',
        category: 'mega', // New category if needed, or 's3'/'webdav'. But Type says 'mega'
        icon: 'Cloud', // Or specific icon if available
        color: '#D9231E', // MEGA Red
        stable: true,
        contactVerified: true,
        fields: [
            {
                key: 'username',
                label: 'Email',
                type: 'email',
                required: true,
                placeholder: 'email@example.com',
                pattern: '^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$',
                patternMessageKey: 'connection.fieldExpectsEmail',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'Password',
                type: 'password',
                required: true,
                group: 'credentials',
            },
            {
                key: 'save_session',
                label: 'Remember me (24h)',
                type: 'checkbox',
                required: false,
                defaultValue: true,
                group: 'advanced',
            }
        ],
        features: {
            // Both MEGA backends (MEGAcmd and the native API) answer
            // supports_share_links. Thumbnails and versions come only from
            // MEGAcmd, and a new MEGA connection opens the native API
            // (providerConnectionMeta.ts), so the preset claims neither; a
            // MEGAcmd connection shows both through its gates.
            shareLink: true,
            sync: true,
        },
        healthCheckUrl: 'https://g.api.mega.co.nz',
        helpUrl: 'https://mega.io/help',
        signupUrl: 'https://mega.nz/register',
    },

    // =========================================================================
    // DOSYA: Native REST API (the S3, WebDAV and SFTP presets are above)
    // =========================================================================
    {
        id: 'dosya',
        name: 'Dosya',
        description: 'Cloud storage over its native REST API, with trash, versions and share links (5 GB free, no card)',
        protocol: 'dosya',
        category: 'oauth',
        icon: 'Cloud',
        color: '#16A34A',
        // Native API, SFTP, S3 and WebDAV verified live on 2026-12-21/22.
        stable: true,
        fields: [
            {
                key: 'password',
                label: 'API Key',
                type: 'password',
                required: true,
                placeholder: 'dos_...',
                helpText: 'Dosya → Profile → API keys → Create (a key anchored at a folder works only over WebDAV or S3)',
                group: 'credentials',
            },
            {
                key: 'workspace_id',
                label: 'Workspace ID',
                type: 'text',
                required: false,
                placeholder: 'ws_... (optional)',
                helpText: 'Needed only when the key reaches more than one workspace',
                group: 'advanced',
            },
        ],
        // The trash is the Dosya trash manager's (Tools > Trash): the
        // registry `trash` flag stands for the Nextcloud one (featureClaims.test.ts).
        features: { shareLink: true, sync: true, versioning: true },
        healthCheckUrl: 'https://api.dosya.dev',
        helpUrl: 'https://dosya.dev/developer/api/',
        signupUrl: 'https://dosya.dev',
    },

    // =========================================================================
    // FILELU: Native REST API + FTP/FTPS/WebDAV/S3/Rsync presets
    // =========================================================================
    {
        id: 'filelu',
        name: 'FileLu',
        description: 'Cloud storage with FTP, WebDAV, S3, Rsync and native API (1 GB free)',
        protocol: 'filelu',
        category: 'oauth',
        icon: 'Cloud',
        color: '#8B5CF6',
        stable: true,
        contactVerified: true,
        fields: [
            {
                key: 'password',
                label: 'API Key',
                type: 'password',
                required: true,
                placeholder: 'Your FileLu API key',
                helpText: 'Account Settings → Developer API Key → switch ON to generate',
                group: 'credentials',
            },
        ],
        features: { shareLink: true, sync: true },
        healthCheckUrl: 'https://filelu.com/api/',
        helpUrl: 'https://filelu.com/pages/api',
        signupUrl: 'https://filelu.com/register/',
    },
    {
        id: 'filelu-ftp',
        name: 'FileLu FTP',
        description: 'FileLu via FTP (port 21)',
        protocol: 'ftp',
        category: 'ftp',
        icon: 'Server',
        color: '#8B5CF6',
        stable: true,
        contactVerified: true,
        fields: [
            {
                key: 'username',
                label: 'FTP Login',
                type: 'text',
                required: true,
                placeholder: 'Your FileLu username',
                helpText: 'Account Settings → FTP Login',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'FTP Password',
                type: 'password',
                required: true,
                helpText: 'Account Settings → FTP Password (Account password by default)',
                group: 'credentials',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://filelu.com/api/',
        helpUrl: 'https://filelu.com/pages/faq/',
        signupUrl: 'https://filelu.com/register/',
    },
    {
        id: 'filelu-ftps',
        name: 'FileLu FTPS',
        description: 'FileLu via secure FTPS Implicit (port 990)',
        protocol: 'ftps',
        category: 'ftp',
        icon: 'Lock',
        color: '#8B5CF6',
        stable: true,
        contactVerified: true,
        fields: [
            {
                key: 'username',
                label: 'FTP Login',
                type: 'text',
                required: true,
                placeholder: 'Your FileLu username',
                helpText: 'Account Settings → FTP Login',
                group: 'credentials',
            },
            {
                key: 'password',
                label: 'FTP Password',
                type: 'password',
                required: true,
                helpText: 'Account Settings → FTP Password',
                group: 'credentials',
            },
        ],
        features: {
            shareLink: false,
            sync: true,
        },
        healthCheckUrl: 'https://filelu.com/api/',
        helpUrl: 'https://filelu.com/pages/faq/',
        signupUrl: 'https://filelu.com/register/',
    },
];

// Connection defaults have one owner shared with Rust; this registry owns presentation.
for (const provider of PROVIDERS) {
    provider.defaults = getConnectionPreset(provider.id)?.defaults;
}

// ============================================================================
// Provider Registry Implementation
// ============================================================================

class ProviderRegistryImpl implements ProviderRegistry {
    private providers: Map<string, ProviderConfig>;

    constructor(configs: ProviderConfig[]) {
        this.providers = new Map();
        configs.forEach(p => this.providers.set(p.id, p));
    }

    getAll(): ProviderConfig[] {
        return Array.from(this.providers.values());
    }

    getByCategory(category: ProviderCategory): ProviderConfig[] {
        return this.getAll().filter(p => p.category === category);
    }

    getById(id: string): ProviderConfig | undefined {
        return this.providers.get(id);
    }

    getGeneric(protocol: BaseProtocol): ProviderConfig | undefined {
        return this.getAll().find(p => p.protocol === protocol && p.isGeneric);
    }

    supportsShareLink(providerId: string): boolean {
        const provider = this.getById(providerId);
        return provider?.features?.shareLink ?? false;
    }

    /**
     * Get stable providers only (tested and working)
     */
    getStable(): ProviderConfig[] {
        return this.getAll().filter(p => p.stable);
    }

    /**
     * Get providers grouped by category
     */
    getGrouped(): Record<ProviderCategory, ProviderConfig[]> {
        const grouped: Record<ProviderCategory, ProviderConfig[]> = {
            ftp: [],
            oauth: [],
            s3: [],
            webdav: [],
            mega: [],
            swift: [],
            object: [],
        };

        this.getAll().forEach(p => {
            grouped[p.category].push(p);
        });

        return grouped;
    }
}

// ============================================================================
// Export Singleton Registry
// ============================================================================

export const providerRegistry = new ProviderRegistryImpl(PROVIDERS);

// Helper functions for common operations
export const getProviderById = (id: string) => providerRegistry.getById(id);
export const getProvidersByCategory = (cat: ProviderCategory) => providerRegistry.getByCategory(cat);
export const getAllProviders = () => providerRegistry.getAll();
export const getStableProviders = () => providerRegistry.getStable();

/**
 * Region ids the previous MEGA S4 preset wrote into saved profiles.
 * They still name a host on `s4.mega.io`. They are not options in the
 * current select, and they are not valid on `megas4.com`.
 */
const MEGA_S4_LEGACY_REGIONS = new Set(['eu-central-1', 'eu-central-2', 'ca-central-1', 'ca-west-1']);
const MEGA_S4_LEGACY_ENDPOINT_TEMPLATE = 's3.{region}.s4.mega.io';
/**
 * STRG serves the same regions on `strg.com` as on the preset's `strg.net`.
 * Mirrored in `src-tauri/src/profile_loader.rs`.
 */
const STRG_COM_ENDPOINT_TEMPLATE = 's3.{region}.strg.com';

/**
 * Resolve the S3 endpoint for a provider based on its endpointTemplate.
 * Supports {region} and {accountId} (and any other) template variables.
 * Returns null for providers without a template (e.g. Amazon S3 uses default AWS endpoint).
 */
export const resolveS3Endpoint = (providerId: string | undefined, region?: string, extraParams?: Record<string, string>): string | null => {
    if (!providerId) return null;
    providerId = getConnectionPreset(providerId)?.id ?? providerId;
    const provider = providerRegistry.getById(providerId);
    if (!provider) return null;

    if (provider.defaults?.endpoint) {
        return provider.defaults.endpoint;
    }

    // A saved legacy region expands to the legacy host. Replacing only the
    // preset template would build `s3.eu-central-1.megas4.com`, which MEGA
    // does not publish. The stored endpoint, when present, still wins in
    // resolveProfileS3Location, so this branch does not rewrite profiles.
    let template = provider?.defaults?.endpointTemplate;
    if (providerId === 'mega-s4' && region && MEGA_S4_LEGACY_REGIONS.has(region)) {
        template = MEGA_S4_LEGACY_ENDPOINT_TEMPLATE;
    }
    if (!template) return null;

    let result = template;
    if (region) result = result.replace('{region}', region);
    // Jurisdiction before the generic pass: the stored value is the bare code
    // (`eu`), the host wants the segment (`.eu`), and an absent value is the
    // default rather than an unresolved placeholder.
    if (result.includes('{jurisdiction}')) {
        result = result.replace('{jurisdiction}', jurisdictionSegment(extraParams?.jurisdiction));
    }
    if (extraParams) {
        for (const [key, value] of Object.entries(extraParams)) {
            result = result.replace(`{${key}}`, value);
        }
    }
    // If still has unreplaced placeholders, return null
    if (result.includes('{')) return null;
    return result;
};

/**
 * A saved S3 profile's host is its explicit endpoint unless it is empty or an
 * AWS host. Importers (Cyberduck, restic) and older profiles carry the endpoint
 * only there. Mirrors `apply_s3_profile_defaults` in
 * src-tauri/src/profile_loader.rs, where the same host wins over the preset
 * template for the CLI, MCP and AeroCloud paths.
 */
const isExplicitS3Host = (host?: string | null): boolean => {
    const h = host?.trim() ?? '';
    // On the shared table's domain boundary, as the Rust loader decides it
    // (map_s3_provider_from_endpoint): a lookalike such as
    // `s3.amazonaws.com.example` is an explicit endpoint, not AWS (#1506
    // Requested 173).
    return h !== '' && s3ProviderForEndpoint(h) !== 'amazon-s3';
};

/**
 * A preset whose endpoint the user must type: the endpoint field is required
 * and the preset has no endpoint of its own, neither fixed nor computed from a
 * template (Backblaze, IDrive e2, MinIO, Neon, Oracle Cloud, Storj). The form
 * shows that field in the main form rather than under Advanced.
 */
export const presetNeedsUserEndpoint = (provider?: ProviderConfig | null): boolean =>
    !!provider?.fields?.some((field) => field.key === 'endpoint' && field.required)
    && !provider.defaults?.endpoint
    && !provider.defaults?.endpointTemplate;

/**
 * Region a preset uses when the profile stores none: its default region, else,
 * for a template preset, the first option of its region select (what the form
 * preselects). Undefined for presets that need neither.
 */
export const presetDefaultS3Region = (providerId?: string): string | undefined => {
    const preset = providerId ? getConnectionPreset(providerId) : undefined;
    return preset?.defaults.region || (preset?.defaults.endpointTemplate ? preset.firstRegion ?? undefined : undefined);
};

/**
 * Region an explicit endpoint names, read back through the preset's
 * `{region}` template (`s3.us-south.cloud-object-storage.appdomain.cloud`
 * gives `us-south` for `ibm-cos`). Undefined for a preset without such a
 * template, a template with other placeholders, or a host the template does not
 * produce (a virtual-hosted `bucket.` host, another provider). Mirrors
 * `s3_region_from_endpoint` in src-tauri/src/profile_loader.rs.
 */
/** Labels in a region's place that are not one: see regionFromS3Template. */
const S3_INTERNAL_ENDPOINT_SUFFIX = '-internal';
const S3_NON_REGION_LABELS = ['accelerate', 'accelerate-overseas'];

const regionFromS3Template = (template: string, endpoint: string): string | undefined => {
    // The host alone, of the template as of the endpoint: a template that
    // names its port (`s3.{region}.coritan.com:7337`) kept the port in its
    // suffix while the endpoint's port was cut, so no endpoint ever matched.
    // The same rule as region_from_s3_template in Rust, down to its ASCII-only
    // lowercase: a Kelvin sign does not fold to `k` there.
    const [prefix, suffix, ...rest] = s3EndpointHost(template).split('{region}');
    if (suffix === undefined || rest.length || prefix.includes('{') || suffix.includes('{')) return undefined;
    const host = s3EndpointHost(endpoint).replace(/[A-Z]/g, c => c.toLowerCase());
    if (!host.startsWith(prefix) || !host.endsWith(suffix)) return undefined;
    // An internal endpoint names its region with a suffix and an accelerate
    // endpoint names none (Greptile on #1525); the same lists as
    // region_from_s3_template in Rust.
    const raw = host.slice(prefix.length, host.length - suffix.length);
    const region = raw.endsWith(S3_INTERNAL_ENDPOINT_SUFFIX) ? raw.slice(0, -S3_INTERNAL_ENDPOINT_SUFFIX.length) : raw;
    if (S3_NON_REGION_LABELS.includes(region)) return undefined;
    return /^[a-z0-9-]+$/.test(region) ? region : undefined;
};


const regionFromS3Endpoint = (providerId: string | undefined, endpoint: string): string | undefined => {
    const template = providerId ? getProviderById(providerId)?.defaults?.endpointTemplate : undefined;
    if (!template) return undefined;
    const current = regionFromS3Template(template, endpoint);
    if (current) return current;
    // Profiles saved against s4.mega.io have no stored region on some
    // imports. The current template does not match that host, and mega-s4
    // has no defaults.region, so a miss here signs us-east-1.
    if (providerId === 'mega-s4') return regionFromS3Template(MEGA_S4_LEGACY_ENDPOINT_TEMPLATE, endpoint);
    if (providerId === 'strg') return regionFromS3Template(STRG_COM_ENDPOINT_TEMPLATE, endpoint);
    return undefined;
};

/**
 * Region an S3 endpoint host spells through the `{region}` template of the
 * preset that owns the host in the shared table (`s3.eu-central-2.wasabisys.com`
 * gives `eu-central-2`). Undefined for a host no preset template spells a
 * region in (the global `s3.wasabisys.com`, AWS, a custom endpoint).
 */
export const s3RegionFromPresetHost = (endpoint: string): string | undefined =>
    regionFromS3Endpoint(s3ProviderForEndpoint(endpoint), endpoint);

/**
 * Endpoint and region a saved S3 profile connects with: the stored endpoint
 * option, then an explicit host, then the preset (static endpoint, or template
 * expanded with the stored or default region). With an explicit endpoint and no
 * stored region, `region` is the one the endpoint names, else the preset's
 * `defaults.region`, the same order as `apply_s3_profile_defaults` in Rust.
 * `signingRegion` is what a connection sends: that region, else `us-east-1`.
 * The single rule the connect, AeroCloud, speed-test and edit paths share, so
 * no caller re-derives the fallback.
 */
export const resolveProfileS3Location = (
    providerId: string | undefined,
    options: { endpoint?: unknown; region?: unknown; accountId?: unknown; jurisdiction?: unknown } | null | undefined,
    host?: string | null,
): { endpoint: string | null; region?: string; signingRegion: string } => {
    providerId = providerId ? getConnectionPreset(providerId)?.id ?? providerId : undefined;
    const storedRegion = typeof options?.region === 'string' && options.region.trim() ? options.region.trim() : undefined;
    const storedEndpoint = typeof options?.endpoint === 'string' ? options.endpoint.trim() : '';
    const signing = (region?: string) => region || 'us-east-1';
    // An explicit endpoint signs with the region it names, spelled as the
    // host spells it (SigV4's credential scope is case-sensitive), even over
    // a stored region (an importer's us-east-1, #1506 Requested 200), then
    // the stored region, then the preset's declared default, as the Rust
    // loader does (apply_s3_profile_defaults).
    const explicit = (endpoint: string) => {
        const region = regionFromS3Endpoint(providerId, endpoint)
            || storedRegion
            || (providerId ? getProviderById(providerId)?.defaults?.region : undefined);
        return { endpoint, region, signingRegion: signing(region) };
    };
    if (storedEndpoint) return explicit(storedEndpoint);
    if (isExplicitS3Host(host)) return explicit(host!.trim());
    const region = storedRegion || presetDefaultS3Region(providerId);
    return { endpoint: resolveS3Endpoint(providerId, region, s3TemplateParams(options)), region, signingRegion: signing(region) };
};

/**
 * A saved S3 profile's options as the edit form loads them: the template
 * parameters and the endpoint the profile is missing are filled in, and the
 * region and R2 parameters follow the endpoint the profile connects with.
 */
export const s3OptionsForEdit = (
    providerId: string,
    saved: ProviderOptions,
    host?: string | null,
): ProviderOptions => {
    const provider = getProviderById(providerId);
    if (!provider) return saved;
    let options = saved;
    // Resolve endpoint if missing, with the rule the connect path
    // uses: an endpoint carried only in the host (Cyberduck /
    // restic imports) is kept, not replaced by the template. First, so that
    // the steps below read that endpoint too.
    if (!options.endpoint) {
        const location = resolveProfileS3Location(provider.id, options, host);
        if (location.endpoint) {
            options = { ...options, endpoint: location.endpoint };
            if (location.region && !options.region) {
                options = { ...options, region: location.region };
            }
        }
    }
    // Recover template parameters from the endpoint (Cloudflare R2 account id
    // and jurisdiction). An endpoint the R2 template parses wins over stored
    // values that contradict it, because the connection uses the endpoint:
    // no jurisdiction segment names the default placement, so a stored one is
    // dropped. A host the template does not parse (custom host) keeps stored
    // values.
    if (provider.defaults?.endpointTemplate?.includes('{accountId}') && options.endpoint) {
        const recovered = parseS3EndpointParams(provider.id, options.endpoint);
        if (recovered.accountId) {
            options = {
                ...options,
                accountId: recovered.accountId,
                jurisdiction: recovered.jurisdiction,
            };
        }
    }
    // The region the endpoint names wins on every preset, as it does on the
    // connection (resolveProfileS3Location): an importer's `us-east-1` (4.3.1
    // imported rclone Linode remotes with it next to their real endpoint)
    // otherwise shows one region in the menu while signing with another. An
    // endpoint that names no region keeps the stored region.
    if (options.endpoint) {
        const named = regionFromS3Endpoint(provider.id, options.endpoint);
        if (named && named !== options.region) options = { ...options, region: named };
    }
    return options;
};

/**
 * Entries of a preset's region menu, plus the profile's own region when the
 * list lacks it (a region the provider opened later, a retired one): without
 * it the menu reads as if no region were chosen.
 */
export const regionMenuOptions = (
    menu: readonly { value: string; label: string }[],
    region: unknown,
): readonly { value: string; label: string }[] =>
    typeof region !== 'string' || !region.trim() || menu.some(o => o.value === region)
        ? menu
        : [...menu, { value: region, label: region }];

/**
 * Options after the user types an endpoint by hand: the typed endpoint, plus
 * the region it names when that region is one of the preset menu's options.
 * Otherwise (a half-typed host or custom host that names no region, or a label
 * the menu does not offer) only the endpoint is written, as before.
 */
export const s3OptionsWithTypedEndpoint = (
    providerId: string | undefined,
    options: ProviderOptions,
    endpoint: string,
): ProviderOptions => {
    const updated = { ...options, endpoint };
    const canonicalId = providerId ? getConnectionPreset(providerId)?.id ?? providerId : undefined;
    const named = endpoint.trim() ? regionFromS3Endpoint(canonicalId, endpoint) : undefined;
    if (!named) return updated;
    const regionField = canonicalId
        ? getProviderById(canonicalId)?.fields.find(f => f.key === 'region')
        : undefined;
    const menu = regionField?.type === 'select' ? regionField.options : undefined;
    return menu?.some(o => o.value === named) ? { ...updated, region: named } : updated;
};
