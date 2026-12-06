// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

import type { ProviderConfig } from './types';
import type { ProviderOptions } from '../types';
import { expandUsernameInPath } from '../utils/usernameTemplate';
import { presetDefaultS3Region, resolveProfileS3Location, resolveS3Endpoint, s3TemplateParams } from './registry';

/** The endpoint a preset connection falls back to when the user resets it. */
export interface EndpointDefault {
    /** Server URL (or S3 endpoint) of the preset default; may carry a `{username}` template. */
    server: string;
    port?: number;
}

/** The slice of connection params the endpoint helpers need. */
export interface EndpointParamsLike {
    server?: string;
    port?: number;
    username?: string;
    options?: ProviderOptions;
}

/** Trailing slashes are not a difference when comparing endpoints. */
const stripTrailingSlashes = (value: string): string => value.trim().replace(/\/+$/, '');

/**
 * The preset default endpoint for a connection, or null when there is none to
 * reset to: generic (custom) providers have no preset default, and an S3
 * preset without endpoint or endpointTemplate (e.g. Amazon S3 itself) derives
 * its endpoint from the region, not from a fixed value.
 *
 * For server-based protocols (WebDAV, Swift, ...) the default is
 * `defaults.server` / `defaults.port`, possibly a `{username}` template (Puter):
 * resetting restores the template, so the URL follows the username again.
 * For S3 presets the endpoint lives in `options.endpoint` and the default is
 * what `resolveS3Endpoint` computes for the current region, exactly the rule
 * the connect path uses.
 */
export function presetEndpointDefault(
    provider: ProviderConfig | null | undefined,
    params: EndpointParamsLike,
): EndpointDefault | null {
    if (!provider || provider.isGeneric) return null;
    if (provider.protocol === 's3') {
        const region = params.options?.region || presetDefaultS3Region(provider.id);
        const endpoint = resolveS3Endpoint(provider.id, region, s3TemplateParams(params.options));
        if (!endpoint) return null;
        return { server: endpoint, port: 443 };
    }
    const server = provider.defaults?.server;
    if (!server) return null;
    return { server, port: provider.defaults?.port };
}

/**
 * What a blank S3 Advanced endpoint connects to, by the rule the connect path
 * uses (`resolveProfileS3Location` with the same server): the explicit
 * endpoint an imported profile carries in its host, else the preset default
 * (static endpoint, or the template built for the region). The field shows
 * this while blank, so it never displays a destination other than the one
 * uploads and deletes reach.
 */
export function s3BlankEndpoint(
    provider: ProviderConfig | null | undefined,
    options: ProviderOptions | null | undefined,
    server: string | null | undefined,
): string {
    return resolveProfileS3Location(provider?.id, { ...(options ?? {}), endpoint: '' }, server).endpoint
        || provider?.defaults?.endpoint
        || '';
}

/**
 * What the S3 Advanced endpoint field shows and its reset link compares: the
 * typed endpoint, or `s3BlankEndpoint` when it is blank. Blank means blank
 * after trimming, as `resolveProfileS3Location` reads it, so an endpoint of
 * spaces shows the destination it really falls back to instead of masking it.
 */
export function s3ShownEndpoint(
    provider: ProviderConfig | null | undefined,
    options: ProviderOptions | null | undefined,
    server: string | null | undefined,
): string {
    const typed = typeof options?.endpoint === 'string' ? options.endpoint : '';
    return typed.trim() ? typed : s3BlankEndpoint(provider, options, server);
}

/**
 * The port an S3 connection applies to an endpoint, as `normalize_s3_endpoint`
 * in Rust does: an endpoint that names its own port keeps it and the
 * configured port is ignored (undefined here), otherwise the configured port
 * is added. The reset link compares this, so a parent-owned port such as 9000
 * left behind by an imported host still reads as a change to reset.
 */
export function s3ConnectionPort(endpoint: string, port: number | undefined): number | undefined {
    const trimmed = endpoint.trim();
    if (!trimmed) return port;
    try {
        const url = new URL(/^https?:\/\//i.test(trimmed) ? trimmed : `http://${trimmed}`);
        if (url.port !== '') return undefined;
    } catch {
        // Not a URL: the configured port applies as it is.
    }
    return port;
}

/** The endpoint value currently held by the connection params. */
export function currentEndpointValue(
    provider: ProviderConfig | null | undefined,
    params: EndpointParamsLike,
): string {
    if (provider?.protocol === 's3') return params.options?.endpoint ?? '';
    return params.server ?? '';
}

/**
 * Whether the current endpoint differs from the preset default: the link
 * "Reset to default" is shown only in that case. A blank value counts as the
 * default only where the form displays the default in its place
 * (`blankShowsDefault`); where the field stays visibly empty, a blank value is
 * a change the user can reset. A trailing slash is not a difference, and a
 * `{username}` template also matches its expansion with the current username.
 * Server and port are both compared.
 */
export function isEndpointCustomized(
    provider: ProviderConfig | null | undefined,
    params: EndpointParamsLike,
    fallbackPort?: number,
    blankShowsDefault = true,
): boolean {
    const def = presetEndpointDefault(provider, params);
    if (!def) return false;
    const current = stripTrailingSlashes(currentEndpointValue(provider, params));
    if (current === '' && !blankShowsDefault) return true;
    if (current !== '') {
        const defServer = stripTrailingSlashes(def.server);
        const expanded = stripTrailingSlashes(expandUsernameInPath(def.server, params.username ?? ''));
        if (current !== defServer && current !== expanded) return true;
    }
    const currentPort = params.port || fallbackPort;
    const defPort = def.port || fallbackPort;
    return currentPort !== defPort;
}
