// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * The host the connect activity log names. An S3 form leaves `server` empty
 * and carries the host as the resolved endpoint (a Cloudflare R2 profile
 * logged "localhost -> 127.0.0.1:443" for a connection to
 * r2.cloudflarestorage.com); an AWS profile has no endpoint and signs for its
 * region's host. Any other protocol without a server keeps the provider's own
 * fallback.
 */
export function connectLogHost(
    protocol: string | undefined,
    server: string | undefined,
    location: { endpoint?: string | null; region?: string | null },
    fallback: () => string,
): string {
    if (server) return server;
    if (location.endpoint) return location.endpoint;
    if (protocol === 's3') return `s3.${location.region || 'us-east-1'}.amazonaws.com`;
    return fallback();
}
