// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

/**
 * ProtocolSelector Component
 * Dropdown for selecting storage protocol (FTP, WebDAV, S3, etc.)
 */

import { connectionProtocol } from '../providers/connectionManifest';
import React, { useState } from 'react';
import { Checkbox } from './ui/Checkbox';
import {
    Server,
    Cloud,
    Globe,
    Lock,
    ShieldCheck,
    ShieldAlert,
    HardDrive,
    ChevronDown,
    ExternalLink,
    Pencil,
    Info,
    Settings,
    Flame,
    Eye,
    EyeOff,
    Smartphone,
    Container,
} from 'lucide-react';
import { ProviderType, FtpTlsMode, isSshProtocol } from '../types';
import { scpFallbackAllowed, withScpFallback } from '../utils/scpFallback';
import { useTranslation } from '../i18n';
import { getProviderById, resolveS3Endpoint, jurisdictionSegment, s3TemplateParams, endpointNeedsCleartextConsent, presetNeedsUserEndpoint } from '../providers';
import { resolvePresetText } from '../providers/presetText';
import { fieldPatternIssue } from '../providers/fieldValidation';
import { CopyLinkButton } from './common/CopyLinkButton';
import { ResetEndpointLink } from './common/ResetEndpointLink';
import { s3ConnectionPort, s3ShownEndpoint } from '../providers/presetEndpoint';
import { Bucket } from './connectionMethodIcons';
import { DiscoverableTargetField, type ConnectionTarget } from './common/DiscoverableTargetField';
import { GoogleDriveLogo, GooglePhotosLogo, DropboxLogo, OneDriveLogo, BoxLogo, PCloudLogo, AzureLogo, FilenLogo, FourSharedLogo, ZohoWorkDriveLogo, InternxtLogo, ProtonDriveLogo, KDriveLogo, JottacloudLogo, DrimeCloudLogo, FileLuLogo, KoofrLogo, OpenDriveLogo, YandexDiskLogo, GitHubLogo, GitLabLogo, BlompLogo, FeliCloudLogo, TabDigitalLogo, ImmichLogo, TwakeLogo, ImageKitLogo, UploadcareLogo, CloudinaryLogo } from './ProviderLogos';

// Google Drive, Google Photos, Dropbox and OneDrive used to be redrawn here as
// local copies. The 2026 mark refresh (#347, Ehud) updated the canonical ones in
// `ProviderLogos` and could not see these, so this list kept showing the retired
// Drive and OneDrive marks. They now come from the one place they are defined.

const SourceForgeLogo: React.FC<{ size?: number; className?: string }> = ({ size = 16, className = '' }) => (
    <svg width={size} height={size} viewBox="0 0 117 103" className={className}>
        <path fill="#ff6600" d="M46.2 94.8c-.4 0-.9-.2-1.2-.5L.5 49.8c-.6-.6-.6-1.7 0-2.4l47-47C47.8.2 48.2 0 48.6 0h13.5c.8 0 1.3.5 1.5 1s.2 1.2-.4 1.8L19.1 47c-.9.9-.9 2.3 0 3.2l34.9 35c.6.6.6 1.7 0 2.4l-6.7 6.8c-.3.2-.7.4-1.1.4z" />
        <path fill="#ff6600" d="M55.1 102.6c-.8 0-1.3-.5-1.5-1s-.2-1.2.4-1.8L98.2 55.6c.4-.4.7-1 .7-1.6s-.2-1.2-.7-1.6l-35-35c-.6-.6-.6-1.7 0-2.4L70 8.2c.3-.3.7-.5 1.2-.5s.8.3 1.1.6l44.4 44.5c.3.3.5.7.5 1.2s-.2.9-.5 1.2l-47 47c-.3.3-.7.5-1.2.5H55.1z" />
        <path fill="#ff6600" d="M67 54.2c0-5-1.8-7.4-2.8-8.2-.2-.2-.5 0-.4.2.2 2.9-3.4 3.6-3.4 8v.1c0 2.7 2 4.9 4.6 4.9s4.6-2.2 4.6-4.9v-.1c0-1.3-.5-2.5-1-3.4-.1-.2-.4-.1-.3.1.8 3.8-1.3 6.2-1.3 3.3z" />
    </svg>
);

const MegaLogo: React.FC<{ size?: number; className?: string }> = ({ size = 16, className = '' }) => (
    <svg width={size} height={size} viewBox="0 0 512 512" className={className}>
        <path d="M255.999 6C117.931 6 6 117.932 6 256c0 138.07 111.93 250 250 250s250-111.93 250-250C506 117.931 394.07 6 256 6z" fill="#db282e" />
        <path d="M385.808 344.461a7.693 7.693 0 01-7.693 7.693h-32.692a7.692 7.692 0 01-7.692-7.693V243.9c0-.858-1.036-1.287-1.642-.68l-69.21 69.21c-6.009 6.008-15.749 6.008-21.757 0l-69.21-69.21c-.607-.607-1.643-.178-1.643.68v100.562a7.692 7.692 0 01-7.691 7.693h-32.694a7.693 7.693 0 01-7.693-7.693V167.54a7.693 7.693 0 017.693-7.693h22.475a15.39 15.39 0 0110.878 4.506l86.044 86.043a3.844 3.844 0 005.438 0l86.044-86.043a15.39 15.39 0 0110.879-4.506h22.473a7.693 7.693 0 017.693 7.693v176.922z" fill="#fff" />
    </svg>
);

interface ProtocolSelectorProps {
    value: ProviderType | '' | undefined;
    onChange: (protocol: ProviderType, providerId?: string) => void;
    disabled?: boolean;
    className?: string;
    showLabel?: boolean;
    onOpenChange?: (isOpen: boolean) => void;
    ftpTlsMode?: string;
    /** When set, only these protocols are shown (e.g. editing FTP/FTPS/SFTP connections) */
    allowedProtocols?: ProviderType[];
}

interface ProtocolInfo {
    type: ProviderType;
    name: string;
    icon: React.ReactNode;
    description: string;
    defaultPort: number;
    badge?: string;
    isOAuth?: boolean;
    color?: string;
    isCloudStorage?: boolean;  // Legacy: use category instead
    category?: 'aerocloud' | 'protocol' | 'service';  // Section grouping
    tooltip?: string;  // Tooltip on hover
    disabled?: boolean;  // If true, show as coming soon
    providerId?: string;  // Auto-select this provider preset on click
}

// Cipher-strength badges rendered with a Lock icon.
// "E2E 128-bit" / "E2E 256-bit": provider with native client-side encryption (zero-knowledge).
// "128-bit" / "256-bit": Crypt overlay (cipher strength only; backend has no key).
// Distinct from transport-secure badges (TLS/SSH/HMAC) which keep ShieldCheck.
export const isCipherStrengthBadge = (badge?: string): boolean =>
    !!badge && /^(?:E2E\s+)?\d+-bit$/.test(badge);

// Treat cipher-strength labels and TLS/SSH/HMAC as secure (green chip).
// Legacy "E2E 128" / "E2E 256" without "-bit" kept for any cached/stored value.
export const isSecureBadge = (badge?: string): boolean =>
    !!badge && (
        badge === 'TLS' ||
        badge === 'SSH' ||
        badge === 'HMAC' ||
        isCipherStrengthBadge(badge) ||
        /^E2E\s+\d+$/.test(badge)
    );

// Helper to get protocols with translations
// We define this function outside the component to avoid re-creating the array on every render
const withConnectionDefaults = <T extends { type: ProviderType }>(entries: T[]): Array<T & { defaultPort: number }> =>
    entries.map(entry => ({ ...entry, defaultPort: connectionProtocol(entry.type)?.defaultPort ?? 21 }));

const getProtocols = (t: (key: string, params?: Record<string, string>) => string): ProtocolInfo[] => withConnectionDefaults<Omit<ProtocolInfo, 'defaultPort'>>([
    // Traditional Server Protocols
    {
        type: 'ftp',
        name: 'FTP',
        icon: <Server size={16} />,
        description: t('protocol.ftpDesc'),
        badge: 'TLS',
        color: 'text-blue-500',
        tooltip: t('protocol.ftpTooltip'),
    },
    {
        type: 'sftp',
        name: 'SFTP',
        icon: <Lock size={16} />,
        description: t('protocol.sftpDesc'),
        badge: 'SSH',
        color: 'text-emerald-500',
        tooltip: t('protocol.sftpTooltip'),
    },
    {
        type: 'scp',
        name: 'SCP',
        icon: <Lock size={16} />,
        description: t('protocol.scpDesc'),
        badge: 'SSH',
        color: 'text-emerald-500',
        tooltip: t('protocol.scpTooltip'),
    },
    {
        type: 'webdav',
        name: 'WebDAV',
        icon: <Globe size={16} />,
        description: t('protocol.webdavDesc'),
        badge: 'TLS',
        color: 'text-orange-500',
        tooltip: t('protocol.webdavTooltip'),
    },
    {
        type: 's3',
        name: 'S3',
        icon: <Bucket size={18} />,
        description: t('protocol.s3Desc'),
        badge: 'HMAC',
        color: 'text-amber-600',
        tooltip: t('protocol.s3Tooltip'),
    },
    {
        type: 'azure',
        name: 'Azure Blob',
        icon: <AzureLogo size={18} />,
        description: t('protocol.azureDesc'),
        badge: 'HMAC',
        color: 'text-blue-500',
        tooltip: t('protocol.azureTooltip'),
    },
    {
        type: 'sftp' as const,
        name: 'SourceForge',
        icon: <SourceForgeLogo size={18} />,
        description: t('protocol.sourceforgeDesc'),
        badge: 'SFTP',
        color: 'text-orange-500',
        tooltip: t('protocol.sourceforgeTooltip'),
        providerId: 'sourceforge',
    },
    {
        type: 'ftps', name: 'FTPS', icon: <Lock size={16} />,
        description: t('protocol.ftpsDesc'), badge: 'TLS',
        color: 'text-blue-500', tooltip: t('protocol.ftpTooltip'),
    },
    {
        type: 'gitlab', name: 'GitLab', icon: <GitLabLogo size={18} />,
        description: t('protocol.gitlabDesc'), badge: 'API',
        color: 'text-orange-500', isCloudStorage: true, category: 'service',
        tooltip: t('protocol.gitlabTooltip'),
    },
    // Service Providers (GitHub first, then cloud services)
    {
        type: 'github',
        name: 'GitHub',
        icon: <GitHubLogo size={18} />,
        description: t('protocol.githubDesc'),
        badge: 'API',
        color: 'text-gray-400',
        isCloudStorage: true,
        category: 'service',
        tooltip: t('protocol.githubTooltip'),
    },
    {
        type: 'googledrive',
        name: 'Google Drive',
        icon: <GoogleDriveLogo size={18} />,
        description: t('protocol.googledriveDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.googledriveTooltip'),
    },
    // Google Photos: kept in development (Photos API problem); hidden in production, available in DEV
    ...(import.meta.env.DEV ? [{
        type: 'googlephotos' as const,
        name: 'Google Photos',
        icon: <GooglePhotosLogo size={18} />,
        description: t('protocol.googlephotosDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.googlephotosTooltip'),
    }] : []),
    {
        type: 'onedrive',
        name: 'OneDrive',
        icon: <OneDriveLogo size={18} />,
        description: t('protocol.onedriveDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.onedriveTooltip'),
    },
    {
        type: 'dropbox',
        name: 'Dropbox',
        icon: <DropboxLogo size={18} />,
        description: t('protocol.dropboxDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.dropboxTooltip'),
    },
    {
        type: 'mega',
        name: 'MEGA',
        icon: <MegaLogo size={18} />,
        description: t('protocol.megaDesc'),
        badge: 'E2E 128-bit',
        color: 'text-red-600',
        isCloudStorage: true,
        tooltip: t('protocol.megaTooltip'),
    },
    {
        type: 'proton',
        name: 'Proton Drive',
        icon: <ProtonDriveLogo size={18} />,
        description: t('protocol.protonDesc'),
        badge: 'E2E 256-bit',
        color: 'text-slate-500',
        isCloudStorage: true,
        tooltip: t('protocol.protonTooltip'),
    },
    {
        type: 'box',
        name: 'Box',
        icon: <BoxLogo size={18} />,
        description: t('protocol.boxDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.boxTooltip'),
    },
    {
        type: 'zohoworkdrive',
        name: 'Zoho WorkDrive',
        icon: <ZohoWorkDriveLogo size={18} />,
        description: t('protocol.zohoworkdriveDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.zohoworkdriveTooltip'),
    },
    {
        type: 'filen',
        name: 'Filen',
        icon: <FilenLogo size={18} />,
        description: t('protocol.filenDesc'),
        badge: 'E2E 256-bit',
        color: 'text-emerald-600',
        isCloudStorage: true,
        tooltip: t('protocol.filenTooltip'),
    },
    {
        type: 'drime',
        name: 'Drime',
        icon: <DrimeCloudLogo size={18} />,
        description: t('protocol.drimeDesc'),
        badge: 'API',
        color: 'text-green-500',
        isCloudStorage: true,
        tooltip: t('protocol.drimeTooltip'),
    },
    {
        type: 'filelu',
        name: 'FileLu',
        icon: <FileLuLogo size={18} />,
        description: t('protocol.fileluDesc'),
        badge: 'API',
        color: 'text-violet-500',
        isCloudStorage: true,
        tooltip: t('protocol.fileluTooltip'),
    },
    {
        type: 'fourshared',
        name: '4shared',
        icon: <FourSharedLogo size={18} />,
        description: t('protocol.foursharedDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.foursharedTooltip'),
    },
    {
        type: 'kdrive',
        name: 'kDrive',
        icon: <KDriveLogo size={18} />,
        description: t('protocol.kdriveDesc'),
        badge: 'API',
        color: 'text-blue-500',
        isCloudStorage: true,
        tooltip: t('protocol.kdriveTooltip'),
    },
    {
        type: 'jottacloud',
        name: 'Jottacloud',
        icon: <JottacloudLogo size={18} />,
        description: t('protocol.jottacloudDesc'),
        badge: 'API',
        color: 'text-purple-500',
        isCloudStorage: true,
        tooltip: t('protocol.jottacloudTooltip'),
    },
    {
        type: 'koofr',
        name: 'Koofr',
        icon: <KoofrLogo size={18} />,
        description: t('protocol.koofrDesc'),
        badge: 'API',
        color: 'text-green-500',
        isCloudStorage: true,
        tooltip: t('protocol.koofrTooltip'),
    },
    {
        type: 'twake',
        name: 'Twake Drive',
        icon: <TwakeLogo size={18} />,
        description: t('protocol.twakeDesc'),
        badge: 'OAuth',
        color: 'text-sky-500',
        isCloudStorage: true,
        tooltip: t('protocol.twakeTooltip'),
    },
    {
        type: 'webdav',
        name: 'Felicloud',
        icon: <FeliCloudLogo size={18} />,
        description: t('protocol.felicloudDesc'),
        badge: 'API OCS',
        color: 'text-orange-500',
        isCloudStorage: true,
        category: 'service',
        tooltip: t('protocol.felicloudTooltip'),
        providerId: 'felicloud',
    },
    {
        type: 'webdav',
        name: 'TAB.DIGITAL',
        icon: <TabDigitalLogo size={18} />,
        description: t('protocol.tabdigitalDesc'),
        badge: 'API OCS',
        color: 'text-emerald-500',
        isCloudStorage: true,
        category: 'service',
        tooltip: t('protocol.tabdigitalTooltip'),
        providerId: 'tabdigital',
    },
    {
        type: 'opendrive',
        name: 'OpenDrive',
        icon: <OpenDriveLogo size={18} />,
        description: t('protocol.opendriveDesc'),
        badge: 'API',
        color: 'text-cyan-500',
        isCloudStorage: true,
        tooltip: t('protocol.opendriveTooltip'),
    },
    {
        type: 'yandexdisk',
        name: 'Yandex Disk',
        icon: <YandexDiskLogo size={18} />,
        description: t('protocol.yandexdiskDesc'),
        badge: 'OAuth',
        color: 'text-yellow-500',
        isCloudStorage: true,
        tooltip: t('protocol.yandexdiskTooltip'),
    },
    {
        type: 'internxt',
        name: 'Internxt',
        icon: <InternxtLogo size={18} />,
        description: t('protocol.internxtDesc'),
        badge: 'E2E 256-bit',
        color: 'text-blue-600',
        isCloudStorage: true,
        tooltip: t('protocol.internxtTooltip'),
    },
    {
        type: 'pcloud',
        name: 'pCloud Drive',
        icon: <PCloudLogo size={18} />,
        description: t('protocol.pcloudDesc'),
        badge: 'OAuth',
        isOAuth: true,
        isCloudStorage: true,
        tooltip: t('protocol.pcloudTooltip'),
    },
    // Blomp: the account (container) listing 403 is by design, and swift.rs falls
    // back to the per-account container. Live-verified and `stable: true` in the
    // registry, so it belongs in the production grid like any other provider.
    {
        type: 'swift' as const,
        name: 'Blomp',
        icon: <BlompLogo size={18} />,
        description: t('protocol.blompDesc'),
        badge: 'Swift',
        color: 'text-purple-500',
        isCloudStorage: true,
        tooltip: t('protocol.blompTooltip'),
        // Every other preset tile carries its id, and this one needs it more
        // than most. The exemption that lets Blomp's cleartext object store
        // through the downgrade guard is keyed on `provider_id`, which only
        // the save paths were injecting, so picking Blomp here and connecting
        // without saving first sent no id at all and the connection was
        // refused. Declaring it also applies the preset's server, port and
        // options through the normal provider branch instead of half of them
        // through a fallback.
        providerId: 'blomp',
    },
]);

// Fallback for getProtocolInfo when called outside a component (no t function
// available). It carries no text: a reader of the description translates it
// from the protocol id (`protocol.<type>Desc`), as ProtocolIcon does.
type ProtocolFallbackInfo = Omit<ProtocolInfo, 'description' | 'tooltip'>;

const PROTOCOLS_FALLBACK: ProtocolFallbackInfo[] = withConnectionDefaults<Omit<ProtocolFallbackInfo, 'defaultPort'>>([
    { type: 'ftps', name: 'FTPS', icon: <Lock size={16} />, badge: 'TLS', color: 'text-blue-500' },
    { type: 'gitlab', name: 'GitLab', icon: <GitLabLogo size={18} />, badge: 'API', color: 'text-orange-500', isCloudStorage: true },
    { type: 'ftp', name: 'FTP', icon: <Server size={16} />, badge: 'TLS', color: 'text-blue-500' },
    { type: 'sftp', name: 'SFTP', icon: <Lock size={16} />, badge: 'SSH', color: 'text-emerald-500' },
    { type: 'scp', name: 'SCP', icon: <Lock size={16} />, badge: 'SSH', color: 'text-emerald-500' },
    { type: 'webdav', name: 'WebDAV', icon: <Globe size={16} />, badge: 'TLS', color: 'text-orange-500' },
    { type: 's3', name: 'S3', icon: <Bucket size={18} />, badge: 'HMAC', color: 'text-amber-600' },
    { type: 'azure', name: 'Azure Blob', icon: <AzureLogo size={18} />, badge: 'HMAC', color: 'text-blue-500', isCloudStorage: true },
    { type: 'sftp' as const, name: 'SourceForge', icon: <SourceForgeLogo size={18} />, badge: 'SFTP', color: 'text-orange-500', providerId: 'sourceforge' },
    { type: 'aerocloud', name: 'AeroCloud', icon: <Cloud size={18} />, badge: 'Sync', color: 'text-sky-500', isCloudStorage: true },
    { type: 'googledrive', name: 'Google Drive', icon: <GoogleDriveLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'googlephotos', name: 'Google Photos', icon: <GooglePhotosLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'onedrive', name: 'OneDrive', icon: <OneDriveLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'dropbox', name: 'Dropbox', icon: <DropboxLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'mega', name: 'MEGA', icon: <MegaLogo size={18} />, badge: 'E2E 128-bit', color: 'text-red-600', isCloudStorage: true },
    { type: 'proton', name: 'Proton Drive', icon: <ProtonDriveLogo size={18} />, badge: 'E2E 256-bit', color: 'text-slate-500', isCloudStorage: true },
    { type: 'box', name: 'Box', icon: <BoxLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'zohoworkdrive', name: 'Zoho WorkDrive', icon: <ZohoWorkDriveLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'filen', name: 'Filen', icon: <FilenLogo size={18} />, badge: 'E2E 256-bit', color: 'text-emerald-600', isCloudStorage: true },
    { type: 'drime', name: 'Drime', icon: <DrimeCloudLogo size={18} />, badge: 'API', color: 'text-green-500', isCloudStorage: true },
    { type: 'filelu', name: 'FileLu', icon: <FileLuLogo size={18} />, badge: 'API', color: 'text-sky-500', isCloudStorage: true },
    { type: 'fourshared', name: '4shared', icon: <FourSharedLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'kdrive', name: 'kDrive', icon: <KDriveLogo size={18} />, badge: 'API', color: 'text-blue-500', isCloudStorage: true },
    { type: 'jottacloud', name: 'Jottacloud', icon: <JottacloudLogo size={18} />, badge: 'API', color: 'text-purple-500', isCloudStorage: true },
    { type: 'koofr', name: 'Koofr', icon: <KoofrLogo size={18} />, badge: 'API', color: 'text-green-500', isCloudStorage: true },
    { type: 'opendrive', name: 'OpenDrive', icon: <OpenDriveLogo size={18} />, badge: 'API', color: 'text-cyan-500', isCloudStorage: true },
    { type: 'yandexdisk', name: 'Yandex Disk', icon: <YandexDiskLogo size={18} />, badge: 'OAuth', color: 'text-yellow-500', isCloudStorage: true },
    { type: 'github', name: 'GitHub', icon: <GitHubLogo size={18} />, badge: 'API', color: 'text-gray-400', isCloudStorage: true },
    { type: 'internxt', name: 'Internxt', icon: <InternxtLogo size={18} />, badge: 'E2E 256-bit', color: 'text-blue-600', isCloudStorage: true },
    { type: 'pcloud', name: 'pCloud Drive', icon: <PCloudLogo size={18} />, badge: 'OAuth', isOAuth: true, isCloudStorage: true },
    { type: 'webdav', name: 'Felicloud', icon: <FeliCloudLogo size={18} />, badge: 'API OCS', color: 'text-orange-500', isCloudStorage: true, providerId: 'felicloud' },
    { type: 'webdav', name: 'TAB.DIGITAL', icon: <TabDigitalLogo size={18} />, badge: 'API OCS', color: 'text-emerald-500', isCloudStorage: true, providerId: 'tabdigital' },
    { type: 'immich', name: 'Immich', icon: <ImmichLogo size={18} />, badge: 'API', color: 'text-indigo-500', isCloudStorage: true },
    { type: 'twake', name: 'Twake Drive', icon: <TwakeLogo size={18} />, badge: 'OAuth', color: 'text-sky-500', isCloudStorage: true },
    { type: 'imagekit', name: 'ImageKit', icon: <ImageKitLogo size={18} />, badge: 'API', color: 'text-blue-500', isCloudStorage: true },
    { type: 'uploadcare', name: 'Uploadcare', icon: <UploadcareLogo size={18} />, badge: 'EU', color: 'text-emerald-500', isCloudStorage: true },
    { type: 'cloudinary', name: 'Cloudinary', icon: <CloudinaryLogo size={18} />, badge: 'API', color: 'text-indigo-600', isCloudStorage: true },
    { type: 'backblaze', name: 'Backblaze B2', icon: <Flame size={18} />, badge: 'API', color: 'text-red-600', isCloudStorage: true },
    // Portable MTP/WPD: open from PLACES or a saved device profile (Add Services > Devices).
    { type: 'mtp', name: 'Portable (MTP)', icon: <Smartphone size={18} />, badge: 'USB', color: 'text-slate-500' },
]);

export const getProtocolInfo = (type: ProviderType | ''): ProtocolFallbackInfo | null => {
    if (!type) return null;
    return PROTOCOLS_FALLBACK.find(p => p.type === type) ?? null;
};

export const getDefaultPort = (type: ProviderType): number => {
    return connectionProtocol(type)?.defaultPort ?? 21;
};

export const isOAuthProtocol = (type: ProviderType): boolean => {
    return getProtocolInfo(type)?.isOAuth ?? false;
};

export const ProtocolSelector: React.FC<ProtocolSelectorProps> = ({
    value,
    onChange,
    disabled = false,
    className = '',
    showLabel = true,
    onOpenChange,
    ftpTlsMode,
    allowedProtocols,
}) => {
    const t = useTranslation();
    const PROTOCOLS = React.useMemo(() => getProtocols(t), [t]);
    const selectedProtocol = value ? PROTOCOLS.find(p => p.type === value) : null;

    // Dynamic badge: FTP with tlsMode=none should not show TLS badge
    const effectiveBadge = selectedProtocol
        ? (value === 'ftp' && ftpTlsMode === 'none' ? undefined : selectedProtocol.badge)
        : undefined;
    const [isOpen, setIsOpen] = React.useState(false);

    // Close dropdown when value is set externally (e.g., Edit button)
    React.useEffect(() => {
        if (value) {
            setIsOpen(false);
        }
    }, [value]);

    // Notify parent when isOpen changes
    const handleOpenChange = (newIsOpen: boolean) => {
        setIsOpen(newIsOpen);
        onOpenChange?.(newIsOpen);
    };

    return (
        <div className={className}>
            {showLabel && (
                <label className="block text-sm font-medium mb-1.5">{t('connection.protocol')}</label>
            )}

            {/* Custom dropdown button */}
            <div className="relative">
                <button
                    type="button"
                    onClick={() => !disabled && handleOpenChange(!isOpen)}
                    disabled={disabled}
                    className="w-full px-4 py-3 pl-10 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-left cursor-pointer focus:ring-2 focus:ring-blue-500 focus:border-transparent flex items-center justify-between"
                >
                    <span className={selectedProtocol ? '' : 'text-gray-400'}>
                        {selectedProtocol
                            ? `${selectedProtocol.name} - ${selectedProtocol.description}`
                            : t('protocol.selectProtocol')}
                    </span>
                    <ChevronDown size={16} className={`transition-transform ${isOpen ? 'rotate-180' : ''}`} />
                </button>
                <div className="absolute left-3 top-1/2 -translate-y-1/2 text-gray-500 dark:text-gray-400 pointer-events-none">
                    {selectedProtocol ? selectedProtocol.icon : <Server size={16} />}
                </div>
            </div>

            {/* Protocol Grid (always visible when no selection or dropdown open) */}
            {(isOpen || !value) && (
                <div className="mt-3 grid grid-cols-2 gap-2">
                    {/* Server Protocols */}
                    <div className="col-span-2">
                        <p className="text-xs text-gray-500 uppercase tracking-wide mb-2">{t('introHub.category.protocols')}</p>
                    </div>
                    {PROTOCOLS.filter(p => !p.isCloudStorage && (!allowedProtocols || (allowedProtocols.includes(p.type) && !p.providerId))).map((protocol) => (
                        <button
                            key={protocol.type}
                            type="button"
                            onClick={() => {
                                if (!protocol.disabled) {
                                    onChange(protocol.type, protocol.providerId);
                                    handleOpenChange(false);
                                }
                            }}
                            disabled={disabled || protocol.disabled}
                            title={protocol.tooltip}
                            className={`flex items-center gap-2 p-2.5 rounded-lg border transition-all text-left
                                ${protocol.disabled
                                    ? 'opacity-50 cursor-not-allowed border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-800'
                                    : value === protocol.type
                                        ? 'border-blue-500 bg-blue-50 dark:bg-blue-900/30'
                                        : 'border-gray-200 dark:border-gray-600 hover:border-blue-300 hover:bg-gray-50 dark:hover:bg-gray-700'}
                            `}
                        >
                            <div className={`flex-shrink-0 ${protocol.disabled ? 'grayscale' : ''} ${protocol.color || ''}`}>
                                {protocol.icon}
                            </div>
                            <div className="min-w-0 flex-1">
                                <div className="font-medium text-sm whitespace-nowrap">{protocol.name}</div>
                                <div className="text-xs text-gray-500 truncate">{protocol.description}</div>
                            </div>
                            {protocol.badge && (
                                <span className={`text-[10px] px-1.5 py-0.5 rounded inline-flex items-center gap-0.5 flex-shrink-0 ${isSecureBadge(protocol.badge)
                                        ? 'bg-green-100 text-green-700 dark:bg-green-900 dark:text-green-300'
                                        : protocol.badge === 'Soon'
                                            ? 'bg-yellow-100 text-yellow-700 dark:bg-yellow-900 dark:text-yellow-300'
                                            : 'bg-gray-100 text-gray-600 dark:bg-gray-700 dark:text-gray-400'
                                    }`} style={protocol.badge === 'API OCS' ? { backgroundColor: '#0083ce22', color: '#0083ce' } : undefined}>
                                    {isCipherStrengthBadge(protocol.badge)
                                        ? <Lock size={10} />
                                        : isSecureBadge(protocol.badge) && <ShieldCheck size={10} />}
                                    {protocol.badge}
                                </span>
                            )}
                        </button>
                    ))}

                    {/* Service Providers: hidden when allowedProtocols filters them all out */}
                    {(!allowedProtocols || PROTOCOLS.some(p => p.isCloudStorage && allowedProtocols.includes(p.type))) && (
                    <div className="col-span-2 mt-2">
                        <p className="text-xs text-gray-500 uppercase tracking-wide mb-2">{t('protocol.servicesHeading')}</p>
                    </div>
                    )}
                    {PROTOCOLS.filter(p => p.isCloudStorage && (!allowedProtocols || allowedProtocols.includes(p.type))).map((protocol) => (
                        <button
                            key={protocol.type}
                            type="button"
                            onClick={() => {
                                if (!protocol.disabled) {
                                    onChange(protocol.type, protocol.providerId);
                                    handleOpenChange(false);
                                }
                            }}
                            disabled={disabled || protocol.disabled}
                            title={protocol.tooltip}
                            className={`flex items-center gap-2 p-2.5 rounded-lg border transition-all text-left
                                ${protocol.disabled
                                    ? 'opacity-50 cursor-not-allowed border-gray-200 dark:border-gray-700 bg-gray-50 dark:bg-gray-800'
                                    : value === protocol.type
                                        ? 'border-blue-500 bg-blue-50 dark:bg-blue-900/30'
                                        : protocol.type === 'aerocloud'
                                            ? 'border-sky-200 dark:border-sky-700 hover:border-sky-400 bg-sky-50/50 dark:bg-sky-900/20 hover:bg-sky-50 dark:hover:bg-sky-900/30'
                                            : 'border-gray-200 dark:border-gray-600 hover:border-blue-300 hover:bg-gray-50 dark:hover:bg-gray-700'}
                            `}
                        >
                            <div className={`flex-shrink-0 ${protocol.disabled ? 'grayscale' : ''} ${protocol.color || ''}`}>
                                {protocol.icon}
                            </div>
                            <div className="min-w-0 flex-1">
                                <div className="font-medium text-sm whitespace-nowrap">{protocol.name}</div>
                                <div className="text-xs text-gray-500 truncate">{protocol.description}</div>
                            </div>
                            {protocol.badge && (
                                <span className={`text-[10px] px-1.5 py-0.5 rounded inline-flex items-center gap-0.5 flex-shrink-0 ${protocol.badge === 'Sync'
                                        ? 'bg-sky-100 text-sky-700 dark:bg-sky-900 dark:text-sky-300'
                                        : protocol.badge === 'OAuth'
                                            ? 'bg-purple-100 text-purple-700 dark:bg-purple-900 dark:text-purple-300'
                                            : protocol.badge === 'API'
                                                ? 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300'
                                            : isSecureBadge(protocol.badge)
                                                ? 'bg-green-100 text-green-700 dark:bg-green-900 dark:text-green-300'
                                                : protocol.badge === 'Soon'
                                                    ? 'bg-yellow-100 text-yellow-700 dark:bg-yellow-900 dark:text-yellow-300'
                                                    : 'bg-gray-100 text-gray-600 dark:bg-gray-700 dark:text-gray-400'
                                    }`} style={protocol.badge === 'API OCS' ? { backgroundColor: '#0083ce22', color: '#0083ce' } : undefined}>
                                    {isCipherStrengthBadge(protocol.badge)
                                        ? <Lock size={10} />
                                        : isSecureBadge(protocol.badge) && <ShieldCheck size={10} />}
                                    {protocol.badge}
                                </span>
                            )}
                        </button>
                    ))}
                </div>
            )}

            {/* Badge for selected protocol (hidden when FTP encryption is none) */}
            {value && effectiveBadge && !isOpen && (
                <span className={`inline-flex items-center gap-1 mt-1.5 text-xs px-2 py-0.5 rounded-full ${isSecureBadge(effectiveBadge)
                        ? 'bg-green-100 text-green-700 dark:bg-green-900 dark:text-green-300'
                        : effectiveBadge === 'OAuth'
                            ? 'bg-purple-100 text-purple-700 dark:bg-purple-900 dark:text-purple-300'
                            : effectiveBadge === 'API'
                                ? 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300'
                            : effectiveBadge === 'Sync'
                                ? 'bg-sky-100 text-sky-700 dark:bg-sky-900 dark:text-sky-300'
                                : 'bg-gray-100 text-gray-600 dark:bg-gray-700 dark:text-gray-400'
                    }`}>
                    {isCipherStrengthBadge(effectiveBadge)
                        ? <Lock size={12} />
                        : isSecureBadge(effectiveBadge) && <ShieldCheck size={12} />}
                    {effectiveBadge}
                </span>
            )}
        </div>
    );
};

// Protocol-specific fields component
interface ProtocolFieldsProps {
    protocol: ProviderType;
    options: {
        bucket?: string;
        region?: string;
        endpoint?: string;
        accountId?: string;
        jurisdiction?: string;
        allowCleartextEndpoint?: boolean;
        pathStyle?: boolean;
        // S3 temporary credentials (AWS STS AssumeRole / SSO), issue #301
        sessionToken?: string;
        // S3 STS AssumeRole config (issue #301 Fase 2)
        roleArn?: string;
        roleExternalId?: string;
        roleSessionName?: string;
        roleDurationSeconds?: number;
        roleMfaSerial?: string;
        roleMfaTokenCode?: string;
        // SFTP-specific (SCP uses the first three)
        private_key_path?: string;
        key_passphrase?: string;
        timeout?: number;
        allowScpFallback?: boolean;
        // FTP/FTPS-specific
        tlsMode?: FtpTlsMode;
        verifyCert?: boolean;
        trustPasvAddress?: boolean;
        // WebDAV local-bridge presets (Filen Desktop, MEGAcmd)
        webdavScheme?: 'http' | 'https' | 'auto';
    };
    onChange: (options: ProtocolFieldsProps['options']) => void;
    disabled?: boolean;
    onBrowseKeyFile?: () => void;  // Callback for key file selection
    selectedProviderId?: string | null;  // Provider preset ID for customized hints/placeholders
    isEditing?: boolean;  // Hide help links when editing existing server
    presetUnlocked?: Record<string, boolean>;  // Which preset fields are unlocked for editing
    onPresetUnlock?: (field: string) => void;  // Callback to unlock a preset field
    discoverS3Targets?: () => Promise<ConnectionTarget[]>;
    canDiscoverS3Targets?: boolean;
    s3DiscoveryResetKey?: string;
    /** The connection's server: an imported S3 profile can carry its endpoint there. */
    server?: string;
    /** The connection's port, which an S3 endpoint without its own port connects with. */
    port?: number;
    /** Restores the S3 preset endpoint and the parent-owned port in one update. */
    onEndpointReset: (options: ProtocolFieldsProps['options'], port: number) => void;
}

export const ProtocolFields: React.FC<ProtocolFieldsProps> = ({
    protocol,
    options,
    onChange,
    disabled = false,
    onBrowseKeyFile,
    selectedProviderId,
    isEditing = false,
    presetUnlocked = {},
    onPresetUnlock,
    discoverS3Targets,
    canDiscoverS3Targets = false,
    s3DiscoveryResetKey,
    server,
    port,
    onEndpointReset,
}) => {
    const t = useTranslation();
    const providerConfig = selectedProviderId ? getProviderById(selectedProviderId) : null;
    const [showInsecureCertModal, setShowInsecureCertModal] = useState(false);
    const [showS3Advanced, setShowS3Advanced] = useState(false);
    const [s3AdvancedUnlocked, setS3AdvancedUnlocked] = useState(false);
    const [showS3AdvancedWarning, setShowS3AdvancedWarning] = useState(false);
    const [showS3SessionToken, setShowS3SessionToken] = useState(false);
    // SSH auth section open state. Must stay at the top level (not inside the
    // SFTP/SCP branch) so the hook count is stable when the user
    // edits a saved profile and switches protocol, otherwise React throws
    // "Rendered fewer hooks than expected" (minified error #300). See #336.
    const [sshOpen, setSshOpen] = useState(
        !!(options.private_key_path || options.key_passphrase) || selectedProviderId === 'sourceforge'
    );

    if (isSshProtocol(protocol)) {
        const isScp = protocol === 'scp';
        const isSourceForge = selectedProviderId === 'sourceforge';
        const [sfKeyBefore, sfKeyRest = ''] = t('protocol.sourceforgeSshKeyHelp', { cmd: '{cmd}', link: '{link}' }).split('{cmd}');
        const [sfKeyMiddle, sfKeyAfter = ''] = sfKeyRest.split('{link}');
        return (
            <div className="space-y-3 pt-2 border-t border-gray-200 dark:border-gray-700 mt-3">
                {isScp && (
                    <p className="flex items-start gap-1.5 text-xs text-gray-500">
                        <Info size={13} className="shrink-0 mt-0.5" />
                        {t('protocol.scpOnlyNote')}
                    </p>
                )}
                {/* Collapsible SSH Auth header */}
                <button
                    type="button"
                    onClick={() => setSshOpen(!sshOpen)}
                    className="w-full flex items-center gap-2 text-sm font-medium text-gray-700 dark:text-gray-300 hover:text-blue-500 dark:hover:text-blue-400 transition-colors cursor-pointer"
                >
                    <ChevronDown size={14} className={`transition-transform duration-200 ${sshOpen ? '' : '-rotate-90'}`} />
                    <Lock size={14} />
                    {isSourceForge
                        ? t('protocol.sshAuth').replace(/\s*\(.*?\)\s*$/, '')
                        : t('protocol.sshAuth')
                    }
                    {isSourceForge && (
                        <span className="text-xs font-normal text-amber-500">
                            ({t('common.required')})
                        </span>
                    )}
                </button>
                {sshOpen && (
                    <div className="space-y-3 animate-fade-in-down">
                        <p className="text-xs text-gray-500">
                            {t('protocol.sshAuthHelp')}
                        </p>
                        {isSourceForge && (
                            <div className="flex items-start gap-2 p-2.5 bg-amber-50 dark:bg-amber-900/10 border border-amber-200/50 dark:border-amber-800/30 rounded-lg text-xs text-amber-800 dark:text-amber-200">
                                <Info size={13} className="shrink-0 mt-0.5" />
                                <span>
                                    {sfKeyBefore}
                                    <code className="bg-amber-100 dark:bg-amber-900/30 px-1 rounded text-[11px]">ssh-keygen -t ed25519</code>
                                    {sfKeyMiddle}
                                    <a href="https://sourceforge.net/auth/shell_services" target="_blank" rel="noopener noreferrer" className="underline hover:text-amber-600 dark:hover:text-amber-300">{t('protocol.sourceforgeSshSettings')}</a><CopyLinkButton url="https://sourceforge.net/auth/shell_services" />{sfKeyAfter}{' '}
                                    <a href={providerConfig?.helpUrl || 'https://docs.aeroftp.app/providers/sourceforge'} target="_blank" rel="noopener noreferrer" className="underline hover:text-amber-600 dark:hover:text-amber-300">{t('protocol.fullGuide')}</a><CopyLinkButton url={providerConfig?.helpUrl || 'https://docs.aeroftp.app/providers/sourceforge'} />
                                </span>
                            </div>
                        )}
                        <div>
                            <label className="block text-sm font-medium mb-1.5">{t('protocol.privateKeyPath')}</label>
                            <div className="flex gap-2">
                                <input
                                    type="text"
                                    value={options.private_key_path || ''}
                                    onChange={(e) => onChange({ ...options, private_key_path: e.target.value })}
                                    disabled={disabled}
                                    className="flex-1 px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg"
                                    placeholder={t('protocol.privateKeyPlaceholder')}
                                />
                                {onBrowseKeyFile && (
                                    <button
                                        type="button"
                                        onClick={onBrowseKeyFile}
                                        disabled={disabled}
                                        className="px-3 py-2.5 bg-gray-100 dark:bg-gray-600 border border-gray-300 dark:border-gray-600 rounded-lg hover:bg-gray-200 dark:hover:bg-gray-500 transition-colors"
                                        title={t('protocol.browseKeyFile')}
                                    >
                                        <HardDrive size={16} />
                                    </button>
                                )}
                            </div>
                        </div>
                        {options.private_key_path && (
                            <div>
                                <label className="block text-sm font-medium mb-1.5">{t('protocol.keyPassphrase')}</label>
                                <input
                                    type="password"
                                    value={options.key_passphrase || ''}
                                    onChange={(e) => onChange({ ...options, key_passphrase: e.target.value })}
                                    disabled={disabled}
                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                    placeholder={t('protocol.keyPassphraseHelp')}
                                />
                            </div>
                        )}
                    </div>
                )}
                <div>
                    <label className="block text-sm font-medium mb-1.5">{t('protocol.connectionTimeout')}</label>
                    <input
                        type="number"
                        value={options.timeout || 30}
                        onChange={(e) => onChange({ ...options, timeout: parseInt(e.target.value) || 30 })}
                        disabled={disabled}
                        min={5}
                        max={300}
                        className="w-24 px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg"
                    />
                </div>
                {!isScp && (
                    <div>
                        <Checkbox
                            checked={scpFallbackAllowed(options)}
                            onChange={(allowed) => onChange(withScpFallback(options, allowed))}
                            disabled={disabled}
                            label={<span className="text-sm">{t('protocol.allowScpFallback')}</span>}
                        />
                        <p className="mt-1 text-xs text-gray-500">{t('protocol.allowScpFallbackHint')}</p>
                    </div>
                )}
            </div>
        );
    }

    if (protocol === 's3') {
        // Get provider-specific field configs from registry
        const bucketField = providerConfig?.fields?.find(f => f.key === 'bucket');
        const regionField = providerConfig?.fields?.find(f => f.key === 'region');
        const endpointField = providerConfig?.fields?.find(f => f.key === 'endpoint');
        const accountIdField = providerConfig?.fields?.find(f => f.key === 'accountId');
        // Live shape warning for fields with a pattern (e.g. the R2 account ID),
        // the same helper and look ConnectionScreen uses for username/password.
        const accountIdPatternIssue = fieldPatternIssue(accountIdField, options.accountId ? String(options.accountId) : undefined);
        const jurisdictionField = providerConfig?.fields?.find(f => f.key === 'jurisdiction');
        const hasRegionSelect = regionField?.type === 'select' && regionField?.options;
        // A preset's own text names a control of this form by reference.
        const presetText = (text: string) => resolvePresetText(text, providerConfig, t);

        // Endpoint architecture:
        // - hasEndpointTemplate: endpoint computed from region/accountId (Wasabi, DO, Cloudflare R2)
        // - hasStaticEndpoint: fixed endpoint (FileLu S3)
        // - hasUserEndpointField: user must enter endpoint (Backblaze, IDrive e2, Storj)
        // - hasAccountIdTemplate: endpoint computed from accountId (Cloudflare R2): shows only fixed part
        const hasEndpointTemplate = !!providerConfig?.defaults?.endpointTemplate;
        const hasStaticEndpoint = !!providerConfig?.defaults?.endpoint;
        const hasAccountIdTemplate = hasEndpointTemplate && !!accountIdField;
        const hasPresetEndpoint = (hasEndpointTemplate || hasStaticEndpoint) && !providerConfig?.isGeneric;
        const hasUserEndpointField = !!endpointField && !hasPresetEndpoint;

        // For accountId templates, extract the fixed suffix (e.g. ".r2.cloudflarestorage.com")
        const endpointFixedPart = hasAccountIdTemplate
            ? providerConfig!.defaults!.endpointTemplate!
                .replace(/\{accountId\}/, '')
                .replace(/\{jurisdiction\}/, jurisdictionSegment(options.jurisdiction))
            : undefined;

        // Show endpoint row: for accountId providers show fixed part inline, otherwise full endpoint
        const showEndpoint = (hasPresetEndpoint && !hasAccountIdTemplate) || hasUserEndpointField;

        // Every handler that recomputes the endpoint must pass the WHOLE set of
        // template parameters, not just the one it changed: a template can carry
        // more than one placeholder (R2 carries accountId and jurisdiction), and
        // an omitted one either resolves to a stale value or leaves the endpoint
        // unresolved. `override` is what this particular edit changed, since
        // `options` still holds the pre-edit value.
        const endpointExtraParams = (override?: Record<string, string>): Record<string, string> | undefined =>
            s3TemplateParams({ ...options, ...(override || {}) });

        // Region change handler: for endpointTemplate providers, also recompute endpoint
        const handleRegionChange = (newRegion: string) => {
            const updatedOptions = { ...options, region: newRegion };
            if (hasEndpointTemplate && selectedProviderId) {
                const computed = resolveS3Endpoint(selectedProviderId, newRegion, endpointExtraParams());
                if (computed) updatedOptions.endpoint = computed;
            }
            onChange(updatedOptions);
        };

        // Account ID change handler: for accountId-based endpointTemplate (Cloudflare R2)
        const handleAccountIdChange = (newAccountId: string) => {
            const updatedOptions = { ...options, accountId: newAccountId };
            if (hasEndpointTemplate && selectedProviderId) {
                const computed = resolveS3Endpoint(selectedProviderId, options.region, endpointExtraParams({ accountId: newAccountId }));
                if (computed) updatedOptions.endpoint = computed;
            }
            onChange(updatedOptions);
        };

        // Jurisdiction change handler: an R2 bucket created in a jurisdiction
        // answers only on that host, so the endpoint is recomputed with it.
        const handleJurisdictionChange = (newJurisdiction: string) => {
            const updatedOptions = { ...options, jurisdiction: newJurisdiction || undefined };
            if (hasEndpointTemplate && selectedProviderId) {
                const computed = resolveS3Endpoint(selectedProviderId, options.region, endpointExtraParams({ jurisdiction: newJurisdiction }));
                if (computed) updatedOptions.endpoint = computed;
            }
            onChange(updatedOptions);
        };

        // Endpoint in Advanced: every non-generic preset, except one whose
        // endpoint the user must type (no preset endpoint to fall back on): a
        // required field hidden under Advanced reads as a form with nothing
        // left to fill.
        const endpointInAdvanced = !providerConfig?.isGeneric && !!providerConfig?.id
            && !presetNeedsUserEndpoint(providerConfig)
            && (hasPresetEndpoint || hasUserEndpointField);
        // Preset endpoints are disabled in Advanced until unlocked
        const endpointDisabled = hasPresetEndpoint && !presetUnlocked['endpoint'];
        // The Edit + Unlock gate guards only a preset endpoint managed under
        // Advanced: on presets whose endpoint the user types in the main form
        // (`endpointInAdvanced` false) Path-Style URLs stays editable without
        // the unlock.
        const advancedLocked = endpointInAdvanced && endpointDisabled && !s3AdvancedUnlocked;
        // What a blank Advanced endpoint connects to, by the connect path's
        // rule with the same server: an imported profile's explicit host, else
        // the preset's static endpoint or the one its template builds for the
        // region. The field shows it while blank (after trimming, as the
        // resolver reads it), so a cleared field never reads empty or names
        // another destination, and the reset link compares that same value
        // (blankShowsDefault below).
        const s3EndpointShown = s3ShownEndpoint(providerConfig, options, server);
        // The port that endpoint connects with, which the reset compares and restores too.
        const s3EndpointPort = s3ConnectionPort(s3EndpointShown, port);

        // Path-Style URLs belongs inside the Advanced menu on every preset,
        // not just the fixed-endpoint ones: on presets whose endpoint the user
        // must type per account/branch (Neon, Backblaze B2 S3-compat, Oracle,
        // Storj, MinIO, and the generic S3 tile) the checkbox used to sit bare
        // in the main form, with no Advanced menu at all. The endpoint itself
        // stays in the main form there: it is required, and a required field
        // hidden under Advanced reads as a form with nothing left to fill.
        const pathStyleOutsideAdvanced = (showEndpoint || hasAccountIdTemplate) && !endpointInAdvanced;
        const hasS3AdvancedSection = endpointInAdvanced || pathStyleOutsideAdvanced;
        // Region and endpoint share one row only when the endpoint is managed
        // under Advanced; when both are main-form fields they stack full width
        // so a long region label (Neon: "EU Central 1 (Frankfurt)") is not
        // truncated by a half-width select.
        const regionEndpointSideBySide = showEndpoint && !endpointInAdvanced;

        // Endpoint placeholder: use template pattern when available
        const endpointPlaceholder = (endpointField?.placeholder && presetText(endpointField.placeholder))
            || (providerConfig?.defaults?.endpointTemplate ? t('protocol.endpointTemplateExample', { template: providerConfig.defaults.endpointTemplate.replace(/\{(\w+)\}/g, '<$1>') }) : null)
            || t('protocol.endpointPlaceholder');

        return (
            <div className="space-y-3 pt-2 border-t border-gray-200 dark:border-gray-700 mt-3">
                <div className="text-sm font-medium text-gray-700 dark:text-gray-300 flex items-center gap-2">
                    <Bucket size={14} />
                    {providerConfig ? `${providerConfig.name}: ${t('protocol.s3Config')}` : t('protocol.s3Config')}
                </div>
                <DiscoverableTargetField
                    label={bucketField?.label || t('protocol.bucketNameRequired')}
                    value={options.bucket || ''}
                    onChange={(bucket) => onChange({ ...options, bucket })}
                    onDiscover={discoverS3Targets || (async () => [])}
                    canDiscover={canDiscoverS3Targets && !!discoverS3Targets}
                    disabled={disabled}
                    placeholder={(bucketField?.placeholder && presetText(bucketField.placeholder)) || t('protocol.bucketPlaceholder')}
                    helpText={!isEditing && bucketField?.helpText ? presetText(bucketField.helpText) : undefined}
                    required
                    resetKey={s3DiscoveryResetKey}
                />

                {/* Session token + AssumeRole below are all optional (AWS STS
                    temporary credentials, issue #301). Per Ehud (discussion #347)
                    the word is written once as a section caption instead of
                    repeating "(optional)" on every label. Only meaningful on AWS /
                    self-hosted STS-capable backends, so it is shown for the
                    generic S3 tile and hidden on purpose-built presets (Wasabi,
                    R2, B2, Filen, ...) that have no STS. */}
                {(!providerConfig || providerConfig.isGeneric) && (
                    <div className="pt-1 text-[10px] font-semibold uppercase tracking-wider text-gray-400 dark:text-gray-500">
                        {t('common.optional')}
                    </div>
                )}
                {(!providerConfig || providerConfig.isGeneric) && (
                    <div>
                        <label className="block text-sm font-medium mb-1.5">
                            {t('protocol.s3SessionToken')}
                        </label>
                        <div className="relative">
                            <input
                                type={showS3SessionToken ? 'text' : 'password'}
                                value={options.sessionToken || ''}
                                onChange={(e) => onChange({ ...options, sessionToken: e.target.value })}
                                disabled={disabled}
                                autoComplete="off"
                                spellCheck={false}
                                className="w-full px-4 py-2.5 pr-12 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                placeholder={t('protocol.s3SessionTokenPlaceholder')}
                            />
                            <button data-agent="deny"
                                type="button"
                                tabIndex={-1}
                                onClick={() => setShowS3SessionToken(v => !v)}
                                className="absolute inset-y-0 right-0 flex items-center px-3 text-gray-400 hover:text-gray-600 dark:hover:text-gray-300"
                            >
                                {showS3SessionToken ? <EyeOff size={18} /> : <Eye size={18} />}
                            </button>
                        </div>
                        <p className="text-xs text-gray-500 mt-1">{t('protocol.s3SessionTokenHint')}</p>
                    </div>
                )}

                {/* AWS STS AssumeRole (issue #301 Fase 2). Same AWS-only visibility
                    as the session token. When a Role ARN is set, connect() exchanges
                    the access keys above for temporary, role-scoped credentials; the
                    accessory fields appear only once a Role ARN is entered. */}
                {(!providerConfig || providerConfig.isGeneric) && (
                    <div className="space-y-3 rounded-lg border border-gray-200 dark:border-gray-700 p-3">
                        <div>
                            <label className="block text-sm font-medium mb-1.5">
                                {t('protocol.s3RoleArn')}
                            </label>
                            <input
                                type="text"
                                value={options.roleArn || ''}
                                onChange={(e) => onChange({ ...options, roleArn: e.target.value })}
                                disabled={disabled}
                                autoComplete="off"
                                spellCheck={false}
                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                placeholder={t('protocol.s3RoleArnPlaceholder')}
                            />
                            <p className="text-xs text-gray-500 mt-1">{t('protocol.s3RoleArnHint')}</p>
                        </div>
                        {(options.roleArn || '').trim() !== '' && (
                            <>
                                <div>
                                    <label className="block text-sm font-medium mb-1.5">
                                        {t('protocol.s3RoleExternalId')}
                                    </label>
                                    <input
                                        type="text"
                                        value={options.roleExternalId || ''}
                                        onChange={(e) => onChange({ ...options, roleExternalId: e.target.value })}
                                        disabled={disabled}
                                        autoComplete="off"
                                        spellCheck={false}
                                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                    />
                                </div>
                                <div className="grid grid-cols-2 gap-3">
                                    <div>
                                        <label className="block text-sm font-medium mb-1.5">
                                            {t('protocol.s3RoleSessionName')}
                                        </label>
                                        <input
                                            type="text"
                                            value={options.roleSessionName || ''}
                                            onChange={(e) => onChange({ ...options, roleSessionName: e.target.value })}
                                            disabled={disabled}
                                            autoComplete="off"
                                            spellCheck={false}
                                            className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                            placeholder={t('protocol.s3RoleSessionNamePlaceholder')}
                                        />
                                    </div>
                                    <div>
                                        <label className="block text-sm font-medium mb-1.5">
                                            {t('protocol.s3RoleDurationSeconds')}
                                        </label>
                                        <input
                                            type="number"
                                            min={900}
                                            max={43200}
                                            value={options.roleDurationSeconds ?? ''}
                                            onChange={(e) =>
                                                onChange({
                                                    ...options,
                                                    roleDurationSeconds: e.target.value
                                                        ? Number(e.target.value)
                                                        : undefined,
                                                })
                                            }
                                            disabled={disabled}
                                            className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                            placeholder={t('protocol.s3RoleDurationSecondsPlaceholder')}
                                        />
                                    </div>
                                </div>
                                <div>
                                    <label className="block text-sm font-medium mb-1.5">
                                        {t('protocol.s3RoleMfaSerial')}
                                    </label>
                                    <input
                                        type="text"
                                        value={options.roleMfaSerial || ''}
                                        onChange={(e) => onChange({ ...options, roleMfaSerial: e.target.value })}
                                        disabled={disabled}
                                        autoComplete="off"
                                        spellCheck={false}
                                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                        placeholder={t('protocol.s3RoleMfaSerialPlaceholder')}
                                    />
                                </div>
                                {(options.roleMfaSerial || '').trim() !== '' && (
                                    <div>
                                        <label className="block text-sm font-medium mb-1.5">
                                            {t('protocol.s3RoleMfaTokenCode')}
                                        </label>
                                        <input
                                            type="text"
                                            inputMode="numeric"
                                            value={options.roleMfaTokenCode || ''}
                                            onChange={(e) => onChange({ ...options, roleMfaTokenCode: e.target.value || undefined })}
                                            disabled={disabled}
                                            autoComplete="off"
                                            spellCheck={false}
                                            className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm font-mono"
                                            placeholder={t('protocol.s3RoleMfaTokenCodePlaceholder')}
                                        />
                                        <p className="text-xs text-gray-500 mt-1">{t('protocol.s3RoleMfaTokenCodeHint')}</p>
                                    </div>
                                )}
                            </>
                        )}
                    </div>
                )}

                {/* Account ID + fixed endpoint suffix (e.g. Cloudflare R2: [account_id].r2.cloudflarestorage.com) */}
                {accountIdField && (
                    <div>
                        <div className="flex items-center gap-2 mb-1.5">
                            <label className="block text-sm font-medium">
                                {presetUnlocked['endpointSuffix'] ? t('protocol.endpoint') : (accountIdField.label || t('protocol.accountId'))}
                                {endpointFixedPart && !presetUnlocked['endpointSuffix'] && (
                                    <span className="text-xs font-normal text-gray-400 ml-1.5">→ {t('protocol.endpoint')}</span>
                                )}
                            </label>
                            {endpointFixedPart && onPresetUnlock && !isEditing && (
                                <button
                                    type="button"
                                    onClick={() => {
                                        if (presetUnlocked['endpointSuffix']) {
                                            onPresetUnlock('endpointSuffix');
                                        } else {
                                            // When unlocking, merge accountId + suffix into endpoint for manual editing
                                            const fullEndpoint = options.endpoint || ((options.accountId || '') + endpointFixedPart);
                                            onChange({ ...options, endpoint: fullEndpoint });
                                            onPresetUnlock('endpointSuffix');
                                        }
                                    }}
                                    className="text-xs text-blue-500 hover:text-blue-600 flex items-center gap-0.5"
                                >
                                    <Pencil size={10} />
                                    {presetUnlocked['endpointSuffix'] ? t('protocol.s3Endpoint') : t('common.edit')}
                                </button>
                            )}
                        </div>
                        {presetUnlocked['endpointSuffix'] ? (
                            /* Unlocked: full endpoint field */
                            <input
                                type="text"
                                value={options.endpoint || ''}
                                onChange={(e) => onChange({ ...options, endpoint: e.target.value })}
                                disabled={disabled}
                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                placeholder={endpointPlaceholder}
                            />
                        ) : (
                            /* Locked: Account ID input + fixed suffix */
                            <div className="flex items-center gap-0">
                                <input
                                    type="text"
                                    value={options.accountId || ''}
                                    onChange={(e) => handleAccountIdChange(e.target.value)}
                                    disabled={disabled}
                                    className={`px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border ${accountIdPatternIssue ? 'border-amber-500' : 'border-gray-300 dark:border-gray-600'} ${endpointFixedPart ? 'rounded-l-lg border-r-0 flex-1 min-w-0' : 'rounded-lg w-full'}`}
                                    placeholder={(accountIdField.placeholder && presetText(accountIdField.placeholder)) || t('protocol.accountId')}
                                    required={accountIdField.required}
                                    aria-invalid={!!accountIdPatternIssue}
                                />
                                {endpointFixedPart && (
                                    jurisdictionField?.options?.length ? (
                                        /* The suffix is not fixed for this preset: the jurisdiction
                                           chooses it, so it is picked here and the user reads the
                                           host they will actually get. */
                                        <select
                                            value={options.jurisdiction || ''}
                                            onChange={(e) => handleJurisdictionChange(e.target.value)}
                                            disabled={disabled}
                                            aria-label={jurisdictionField.label || t('protocol.jurisdiction')}
                                            className="px-3 py-2.5 bg-gray-100 dark:bg-gray-600 border border-gray-300 dark:border-gray-600 rounded-r-lg text-sm text-gray-600 dark:text-gray-200 whitespace-nowrap"
                                        >
                                            {jurisdictionField.options.map(opt => (
                                                <option key={opt.value} value={opt.value}>
                                                    {providerConfig!.defaults!.endpointTemplate!
                                                        .replace(/\{accountId\}/, '')
                                                        .replace(/\{jurisdiction\}/, jurisdictionSegment(opt.value))}
                                                </option>
                                            ))}
                                        </select>
                                    ) : (
                                        <span className="px-3 py-2.5 bg-gray-100 dark:bg-gray-600 border border-gray-300 dark:border-gray-600 rounded-r-lg text-sm text-gray-500 dark:text-gray-300 whitespace-nowrap">
                                            {endpointFixedPart}
                                        </span>
                                    )
                                )}
                            </div>
                        )}
                        {accountIdPatternIssue ? (
                            <p className="mt-1.5 text-xs text-amber-600 dark:text-amber-400" role="alert">{t(accountIdPatternIssue)}</p>
                        ) : !isEditing && accountIdField.helpText && !presetUnlocked['endpointSuffix'] && (
                            <p className="text-xs text-gray-500 mt-1">{presetText(accountIdField.helpText)}</p>
                        )}
                        {!isEditing && jurisdictionField?.helpText && !presetUnlocked['endpointSuffix'] && (
                            <p className="text-xs text-gray-500 mt-1">{presetText(jurisdictionField.helpText)}</p>
                        )}
                    </div>
                )}

                {/* Region field */}
                {regionField && (
                    <div className={regionEndpointSideBySide ? "space-y-3" : (showEndpoint ? "grid grid-cols-2 gap-3" : "")}>
                        <div>
                            <label className="block text-sm font-medium mb-1.5">
                                {regionField.label || t('protocol.region')}
                            </label>
                            {hasRegionSelect ? (
                                <select
                                    value={options.region || ''}
                                    onChange={(e) => handleRegionChange(e.target.value)}
                                    disabled={disabled}
                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                >
                                    <option value="">{t('protocol.selectRegion')}</option>
                                    {regionField.options!.map(opt => (
                                        <option key={opt.value} value={opt.value}>{opt.label}</option>
                                    ))}
                                </select>
                            ) : (
                                <input
                                    type="text"
                                    value={options.region || ''}
                                    onChange={(e) => handleRegionChange(e.target.value)}
                                    disabled={disabled}
                                    className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                    placeholder={providerConfig?.defaults?.region || t('protocol.regionPlaceholder')}
                                />
                            )}
                        </div>

                        {/* Endpoint next to region: only when NOT hidden in Advanced */}
                        {showEndpoint && !endpointInAdvanced && (
                            <div>
                                <div className="flex items-center gap-2 mb-1.5">
                                    <label className="block text-sm font-medium">
                                        {endpointField?.label || t('protocol.s3Endpoint')}
                                    </label>
                                </div>
                                {endpointField?.type === 'select' && endpointField.options ? (
                                    <select
                                        value={options.endpoint || ''}
                                        onChange={(e) => onChange({ ...options, endpoint: e.target.value })}
                                        disabled={disabled}
                                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                    >
                                        <option value="">{t('protocol.selectRegion')}</option>
                                        {endpointField.options.map(opt => (
                                            <option key={opt.value} value={opt.value}>{opt.label}</option>
                                        ))}
                                    </select>
                                ) : (
                                    <input
                                        type="text"
                                        value={options.endpoint || ''}
                                        onChange={(e) => onChange({ ...options, endpoint: e.target.value })}
                                        disabled={disabled}
                                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                        placeholder={endpointPlaceholder}
                                    />
                                )}
                                {!isEditing && endpointField?.helpText && (
                                    <p className="text-xs text-gray-500 mt-1">{presetText(endpointField.helpText)}</p>
                                )}
                            </div>
                        )}
                    </div>
                )}

                {/* Endpoint standalone: only when NOT hidden in Advanced */}
                {showEndpoint && !regionField && !endpointInAdvanced && (
                    <div>
                        <div className="flex items-center gap-2 mb-1.5">
                            <label className="block text-sm font-medium">
                                {endpointField?.label || t('protocol.s3Endpoint')}
                            </label>
                        </div>
                        {endpointField?.type === 'select' && endpointField.options ? (
                            <select
                                value={options.endpoint || ''}
                                onChange={(e) => onChange({ ...options, endpoint: e.target.value })}
                                disabled={disabled}
                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                            >
                                <option value="">{t('protocol.selectRegion')}</option>
                                {endpointField.options.map(opt => (
                                    <option key={opt.value} value={opt.value}>{opt.label}</option>
                                ))}
                            </select>
                        ) : (
                            <input
                                type="text"
                                value={options.endpoint || ''}
                                onChange={(e) => onChange({ ...options, endpoint: e.target.value })}
                                disabled={disabled}
                                className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                                placeholder={endpointPlaceholder}
                            />
                        )}
                        {!isEditing && endpointField?.helpText && (
                            <p className="text-xs text-gray-500 mt-1">{presetText(endpointField.helpText)}</p>
                        )}
                    </div>
                )}

                {/* Cleartext endpoint consent. Shown only when the endpoint actually
                    needs it (plain HTTP, not on this machine), and NOT tucked into
                    Advanced even when the endpoint field is: a connection refused for
                    a reason whose switch is hidden reads as a broken client. */}
                {endpointNeedsCleartextConsent(options.endpoint) && (
                    <Checkbox
                        checked={options.allowCleartextEndpoint === true}
                        onChange={(v) => onChange({ ...options, allowCleartextEndpoint: v ? true : undefined })}
                        disabled={disabled}
                        label={<span className="text-xs text-gray-500 dark:text-gray-400">{t('protocol.s3AllowCleartextEndpoint')}</span>}
                    />
                )}

                {/* Advanced Options: unlock-gated endpoint for fixed-endpoint
                    presets, plus Path-Style URLs for every preset that shows an
                    endpoint row (it used to sit bare in the main form on the
                    presets whose endpoint the user must type). */}
                {hasS3AdvancedSection && (
                    <div className="pt-1">
                        <button
                            type="button"
                            onClick={() => setShowS3Advanced(!showS3Advanced)}
                            className="flex items-center gap-1.5 text-xs text-gray-400 hover:text-gray-500 dark:text-gray-500 dark:hover:text-gray-400 transition-colors"
                        >
                            <Settings size={12} />
                            <span>{t('protocol.advanced')}</span>
                            <ChevronDown size={12} className={`transition-transform duration-200 ${showS3Advanced ? 'rotate-180' : ''}`} />
                        </button>
                        {showS3Advanced && (
                            <div className="mt-2 space-y-2">
                                {endpointInAdvanced && (
                                <div>
                                    <label className="block text-xs font-medium mb-1 text-gray-500">
                                        {endpointField?.label || t('protocol.s3Endpoint')}
                                    </label>
                                    <input
                                        type="text"
                                        value={s3EndpointShown}
                                        onChange={(e) => onChange({ ...options, endpoint: e.target.value })}
                                        disabled={disabled || advancedLocked}
                                        className={`w-full px-3 py-2 border rounded-lg text-sm ${advancedLocked ? 'bg-gray-100 dark:bg-gray-800 border-gray-200 dark:border-gray-700 text-gray-400 dark:text-gray-500 cursor-not-allowed' : 'bg-gray-50 dark:bg-gray-700 border-gray-300 dark:border-gray-600'}`}
                                        placeholder={endpointPlaceholder}
                                    />
                                    {!isEditing && endpointField?.helpText && (
                                        <p className="text-xs text-gray-500 mt-1">{presetText(endpointField.helpText)}</p>
                                    )}
                                    <ResetEndpointLink
                                        provider={providerConfig}
                                        params={{ port: s3EndpointPort, options: { ...options, endpoint: s3EndpointShown } }}
                                        fallbackPort={443}
                                        // The input above shows the fallback endpoint while blank.
                                        blankShowsDefault
                                        onReset={(def) => onEndpointReset({ ...options, endpoint: def.server }, def.port ?? 443)}
                                    />
                                </div>
                                )}
                                <Checkbox
                                    checked={options.pathStyle ?? providerConfig?.defaults?.pathStyle ?? false}
                                    onChange={(v) => onChange({ ...options, pathStyle: v })}
                                    disabled={disabled || advancedLocked}
                                    label={<span className="text-sm">{t('protocol.pathStyle')}</span>}
                                />
                                {advancedLocked && (
                                    <button
                                        type="button"
                                        onClick={() => setShowS3AdvancedWarning(true)}
                                        className="inline-flex items-center gap-1 text-xs text-blue-500 hover:text-blue-600 dark:text-blue-400 dark:hover:text-blue-300 mt-1"
                                    >
                                        <Pencil size={10} />
                                        {t('common.edit')}
                                    </button>
                                )}
                                {showS3AdvancedWarning && (
                                    <div className="p-3 bg-amber-50 dark:bg-amber-900/20 border border-amber-200 dark:border-amber-700/50 rounded-lg">
                                        <p className="text-xs text-amber-700 dark:text-amber-300 mb-2">
                                            <ShieldAlert size={12} className="inline mr-1 -mt-0.5" />
                                            {t('protocol.advancedWarning')}
                                        </p>
                                        <div className="flex gap-2">
                                            <button
                                                type="button"
                                                onClick={() => { setS3AdvancedUnlocked(true); setShowS3AdvancedWarning(false); }}
                                                className="px-3 py-1 text-xs bg-amber-500 hover:bg-amber-600 text-white rounded-md transition-colors"
                                            >
                                                {t('protocol.advancedUnlock')}
                                            </button>
                                            <button
                                                type="button"
                                                onClick={() => setShowS3AdvancedWarning(false)}
                                                className="px-3 py-1 text-xs text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-300"
                                            >
                                                {t('common.cancel')}
                                            </button>
                                        </div>
                                    </div>
                                )}
                            </div>
                        )}
                    </div>
                )}
            </div>
        );
    }

    if (protocol === 'webdav') {
        const isNextcloud = selectedProviderId === 'nextcloud';
        const isCustomOrGeneric = !selectedProviderId || selectedProviderId === 'custom-webdav';
        const showNextcloudHint = isNextcloud || isCustomOrGeneric;
        // The Filen Desktop bridge protocol is a user setting in the Filen app;
        // AeroFTP detects it at connect on the default port (#389), so the form
        // shows a note instead of a scheme choice. MEGAcmd has its own form.
        const isFilenLocalBridge = selectedProviderId === 'filen-desktop-webdav';

        return (
            <div className="pt-2 border-t border-gray-200 dark:border-gray-700 mt-3 space-y-3">
                {isFilenLocalBridge && (
                    <div className="text-sm text-gray-600 dark:text-gray-400 flex items-start gap-2">
                        <Cloud size={14} className="mt-0.5 shrink-0" />
                        <span>{t('protocol.webdavLocalSchemeAuto')}</span>
                    </div>
                )}
                {showNextcloudHint && (
                    <>
                        <div className="text-sm text-gray-600 dark:text-gray-400 flex items-center gap-2">
                            <Cloud size={14} />
                            <span>{t('protocol.webdavNote')}</span>
                        </div>
                        <p className="text-xs text-gray-500">
                            {t('protocol.webdavExampleLabel')} <code className="bg-gray-100 dark:bg-gray-700 px-1.5 py-0.5 rounded">https://cloud.example.com/remote.php/dav/files/user/</code>
                        </p>
                    </>
                )}
            </div>
        );
    }

    if (protocol === 'azure') {
        return (
            <div className="space-y-3 pt-2 border-t border-gray-200 dark:border-gray-700 mt-3">
                <div className="text-sm font-medium text-gray-700 dark:text-gray-300 flex items-center gap-2">
                    <Container size={14} />
                    {t('protocol.azureBlobStorage')}
                </div>
                <div>
                    <label className="block text-sm font-medium mb-1.5">{t('protocol.azureContainerName')}</label>
                    <input
                        type="text"
                        value={options.bucket || ''}
                        onChange={(e) => onChange({ ...options, bucket: e.target.value })}
                        disabled={disabled}
                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                        placeholder={t('protocol.azureContainerPlaceholder')}
                        required
                    />
                </div>
                <p className="text-xs text-gray-500">
                    {t('protocol.azureAuthHelp')}
                </p>
            </div>
        );
    }

    if (protocol === 'pcloud') {
        return (
            <div className="space-y-3 pt-2 border-t border-gray-200 dark:border-gray-700 mt-3">
                <div className="text-sm font-medium text-gray-700 dark:text-gray-300 flex items-center gap-2">
                    <Cloud size={14} />
                    {t('protocol.pcloudRegion')}
                </div>
                <div className="flex gap-3">
                    <label className="flex items-center gap-2 text-sm cursor-pointer">
                        <input
                            type="radio"
                            name="pcloud-region"
                            checked={(options.region || 'us') === 'us'}
                            onChange={() => onChange({ ...options, region: 'us' })}
                            disabled={disabled}
                            className="text-blue-500 focus:ring-blue-500"
                        />
                        {t('protocol.pcloudUS')}
                    </label>
                    <label className="flex items-center gap-2 text-sm cursor-pointer">
                        <input
                            type="radio"
                            name="pcloud-region"
                            checked={options.region === 'eu'}
                            onChange={() => onChange({ ...options, region: 'eu' })}
                            disabled={disabled}
                            className="text-blue-500 focus:ring-blue-500"
                        />
                        {t('protocol.pcloudEU')}
                    </label>
                </div>
                <p className="text-xs text-gray-500">
                    {t('protocol.pcloudRegionHelp')}
                </p>
            </div>
        );
    }

    if (protocol === 'ftp' || protocol === 'ftps') {
        const defaultTlsMode = protocol === 'ftps' ? 'implicit' : 'explicit';
        const currentTlsMode = options.tlsMode || defaultTlsMode;
        const showInsecureWarning = currentTlsMode === 'none';

        return (
            <div className="space-y-3 pt-2 border-t border-gray-200 dark:border-gray-700 mt-3">
                {/* Encryption mode */}
                <div>
                    <label className="block text-sm font-medium mb-1.5">{t('protocol.encryption')}</label>
                    <select
                        value={currentTlsMode}
                        onChange={(e) => onChange({ ...options, tlsMode: e.target.value as FtpTlsMode })}
                        disabled={disabled}
                        className="w-full px-4 py-2.5 bg-gray-50 dark:bg-gray-700 border border-gray-300 dark:border-gray-600 rounded-lg text-sm"
                    >
                        {protocol === 'ftp' && (
                            <option value="explicit_if_available">{t('protocol.encryptionExplicitIfAvailable')}</option>
                        )}
                        <option value="explicit">{t('protocol.encryptionExplicit')}</option>
                        <option value="implicit">{t('protocol.encryptionImplicit')}</option>
                        {protocol === 'ftp' && (
                            <option value="none">{t('protocol.encryptionNone')}</option>
                        )}
                    </select>
                </div>

                {/* Accept invalid certificates (only when TLS is used) */}
                {currentTlsMode !== 'none' && (
                    <Checkbox
                        checked={options.verifyCert === false}
                        onChange={(v) => {
                            if (v) {
                                setShowInsecureCertModal(true);
                            } else {
                                onChange({ ...options, verifyCert: true });
                            }
                        }}
                        disabled={disabled}
                        label={<span className="text-sm">{t('protocol.acceptInvalidCerts')}</span>}
                    />
                )}

                {/* #1506 Requested 188: data connections go to the control host by
                    default; this opt-in follows the PASV reply's address instead. */}
                <Checkbox
                    checked={options.trustPasvAddress === true}
                    onChange={(v) => onChange({ ...options, trustPasvAddress: v })}
                    disabled={disabled}
                    label={<span className="text-sm">{t('protocol.trustPasvAddress')}</span>}
                />
                <p className="text-xs text-gray-500 dark:text-gray-400 -mt-1">{t('protocol.trustPasvAddressHelp')}</p>

                {/* Insecure warning: only when user explicitly chooses plain FTP */}
                {showInsecureWarning && (
                    <div className="p-3 bg-amber-50 dark:bg-amber-900/20 border border-amber-200 dark:border-amber-800 rounded-lg">
                        <div className="flex items-start gap-2">
                            <ShieldCheck size={16} className="text-amber-500 mt-0.5 flex-shrink-0" />
                            <div>
                                <p className="text-sm font-medium text-amber-700 dark:text-amber-300">
                                    {t('protocol.ftpWarningTitle')}
                                </p>
                                <p className="text-xs text-amber-600 dark:text-amber-400 mt-1">
                                    {t('protocol.ftpWarningDesc')}
                                </p>
                            </div>
                        </div>
                    </div>
                )}

                {/* Insecure certificate confirmation modal */}
                {showInsecureCertModal && (
                    <div className="fixed inset-0 z-[9999] flex items-center justify-center bg-black/50 backdrop-blur-sm" onClick={() => setShowInsecureCertModal(false)} role="dialog" aria-modal="true" aria-label={t('protocol.insecureCertDialogLabel')}>
                        <div className="bg-white dark:bg-gray-800 rounded-lg shadow-2xl border border-gray-200 dark:border-gray-700 max-w-md w-full mx-4 overflow-hidden" onClick={e => e.stopPropagation()}>
                            <div className="p-6">
                                <div className="flex items-center gap-3 mb-4">
                                    <div className="w-10 h-10 rounded-full bg-amber-100 dark:bg-amber-900/30 flex items-center justify-center flex-shrink-0">
                                        <ShieldAlert size={20} className="text-amber-500" />
                                    </div>
                                    <h3 className="text-lg font-semibold text-gray-900 dark:text-white">
                                        {t('protocol.insecureCertTitle')}
                                    </h3>
                                </div>
                                <p className="text-sm text-gray-600 dark:text-gray-400 leading-relaxed">
                                    {t('protocol.insecureCertConfirmFirst')}
                                </p>
                            </div>
                            <div className="flex border-t border-gray-200 dark:border-gray-700">
                                <button
                                    onClick={() => setShowInsecureCertModal(false)}
                                    className="flex-1 px-4 py-3 text-sm font-medium text-gray-700 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                                >
                                    {t('common.cancel')}
                                </button>
                                <button
                                    onClick={() => {
                                        setShowInsecureCertModal(false);
                                        onChange({ ...options, verifyCert: false });
                                    }}
                                    className="flex-1 px-4 py-3 text-sm font-medium text-amber-600 dark:text-amber-400 hover:bg-amber-50 dark:hover:bg-amber-900/20 transition-colors border-l border-gray-200 dark:border-gray-700"
                                >
                                    {t('protocol.insecureCertAccept')}
                                </button>
                            </div>
                        </div>
                    </div>
                )}
            </div>
        );
    }

    return null;
};

// Protocol icons for quick display
export const ProtocolIcon: React.FC<{ protocol?: ProviderType; size?: number; className?: string }> = ({
    protocol = 'ftp',
    size = 16,
    className = '',
}) => {
    const t = useTranslation();
    const info = getProtocolInfo(protocol);
    if (!info) return null;
    return (
        <span className={`inline-flex items-center ${className}`} title={t(`protocol.${info.type}Desc`)}>
            {React.cloneElement(info.icon as React.ReactElement, { size })}
        </span>
    );
};

// Protocol badge with name
export const ProtocolBadge: React.FC<{ protocol?: ProviderType; className?: string }> = ({
    protocol = 'ftp',
    className = '',
}) => {
    const info = getProtocolInfo(protocol);
    if (!info) return null;

    const colorClass: Record<ProviderType, string> = {
        ftp: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        ftps: 'bg-green-100 text-green-700 dark:bg-green-900 dark:text-green-300',
        sftp: 'bg-purple-100 text-purple-700 dark:bg-purple-900 dark:text-purple-300',
        scp: 'bg-purple-100 text-purple-700 dark:bg-purple-900 dark:text-purple-300',
        webdav: 'bg-orange-100 text-orange-700 dark:bg-orange-900 dark:text-orange-300',
        s3: 'bg-amber-100 text-amber-700 dark:bg-amber-900 dark:text-amber-300',
        aerocloud: 'bg-sky-100 text-sky-700 dark:bg-sky-900 dark:text-sky-300',
        googledrive: 'bg-red-100 text-red-700 dark:bg-red-900 dark:text-red-300',
        googlephotos: 'bg-amber-100 text-amber-700 dark:bg-amber-900 dark:text-amber-300',
        dropbox: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        onedrive: 'bg-sky-100 text-sky-700 dark:bg-sky-900 dark:text-sky-300',
        mega: 'bg-red-100 text-red-700 dark:bg-red-900 dark:text-red-300',
        proton: 'bg-slate-100 text-slate-700 dark:bg-slate-800 dark:text-slate-300',
        box: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        pcloud: 'bg-cyan-100 text-cyan-700 dark:bg-cyan-900 dark:text-cyan-300',
        azure: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        filen: 'bg-emerald-100 text-emerald-700 dark:bg-emerald-900 dark:text-emerald-300',
        internxt: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        kdrive: 'bg-sky-100 text-sky-700 dark:bg-sky-900 dark:text-sky-300',
        jottacloud: 'bg-purple-100 text-purple-700 dark:bg-purple-900 dark:text-purple-300',
        drime: 'bg-green-100 text-green-700 dark:bg-green-900 dark:text-green-300',
        fourshared: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        zohoworkdrive: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        filelu: 'bg-sky-100 text-sky-700 dark:bg-sky-900 dark:text-sky-300',
        koofr: 'bg-green-100 text-green-700 dark:bg-green-900 dark:text-green-300',
        opendrive: 'bg-cyan-100 text-cyan-700 dark:bg-cyan-900 dark:text-cyan-300',
        yandexdisk: 'bg-yellow-100 text-yellow-700 dark:bg-yellow-900 dark:text-yellow-300',
        github: 'bg-gray-100 text-gray-700 dark:bg-gray-900 dark:text-gray-300',
        gitlab: 'bg-orange-100 text-orange-700 dark:bg-orange-900 dark:text-orange-300',
        swift: 'bg-purple-100 text-purple-700 dark:bg-purple-900 dark:text-purple-300',
        immich: 'bg-pink-100 text-pink-700 dark:bg-pink-900 dark:text-pink-300',
        twake: 'bg-sky-100 text-sky-700 dark:bg-sky-900 dark:text-sky-300',
        imagekit: 'bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300',
        uploadcare: 'bg-emerald-100 text-emerald-700 dark:bg-emerald-900 dark:text-emerald-300',
        cloudinary: 'bg-indigo-100 text-indigo-700 dark:bg-indigo-900 dark:text-indigo-300',
        backblaze: 'bg-red-100 text-red-700 dark:bg-red-900 dark:text-red-300',
        // AeroShare friend (the badge is never reached for "peer": ServerBadges
        // renders a dedicated violet chip; this entry only satisfies the
        // exhaustive Record<ProviderType, string>).
        peer: 'bg-violet-100 text-violet-700 dark:bg-violet-900 dark:text-violet-300',
        // Portable MTP/WPD session (opened from PLACES, not the connect form).
        mtp: 'bg-slate-100 text-slate-700 dark:bg-slate-800 dark:text-slate-300',
    };

    return (
        <span className={`inline-flex items-center gap-1 text-xs px-2 py-0.5 rounded-full font-medium ${colorClass[protocol]} ${className}`}>
            {info.icon}
            {info.name}
        </span>
    );
};

export default ProtocolSelector;
