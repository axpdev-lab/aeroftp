// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * Providers Module - Cloud Storage Provider Registry
 * 
 * Exports the provider registry and types for use throughout the app.
 * 
 * Usage:
 *   import { providerRegistry, getProviderById } from '@/providers';
 *   
 *   const backblaze = getProviderById('backblaze');
 *   const s3Providers = providerRegistry.getByCategory('s3');
 */

// Types
export * from './types';

// Registry
export {
    PROVIDERS,
    providerRegistry,
    getProviderById,
    getProvidersByCategory,
    getAllProviders,
    getStableProviders,
    resolveS3Endpoint,
    s3RegionFromPresetHost,
    resolveProfileS3Location,
    s3OptionsForEdit,
    regionMenuOptions,
    s3OptionsWithTypedEndpoint,
    presetDefaultS3Region,
    presetNeedsUserEndpoint,
    jurisdictionSegment,
    s3TemplateParams,
    endpointNeedsCleartextConsent,
    parseS3EndpointParams,
    R2_JURISDICTIONS,
    s3PresetCredentialLabel,
} from './registry';
