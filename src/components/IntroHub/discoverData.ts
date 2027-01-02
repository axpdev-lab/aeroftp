/**
 * Unified data source for the Discover Services tab.
 * Merges provider registry (S3/WebDAV/FTP presets) with
 * protocol-level cloud services (OAuth providers).
 */
import { ProviderType } from '../../types';
import { getAllProviders, getProvidersByCategory, getProviderById } from '../../providers';
import type { ProviderConfig, ProviderCategory } from '../../providers/types';
import { CatalogCategoryId } from '../../types/catalog';
import { PROVIDER_CATALOG } from '../providerCatalog';

export interface DiscoverCategory {
    id: CatalogCategoryId;
    labelKey: string;
    icon: string; // Lucide icon name
    count: number;
    items: DiscoverItem[];
}

export interface DiscoverItem {
    id: string;
    name: string;
    description?: string;
    protocol: ProviderType;
    providerId?: string;
    badge?: string;
    isGeneric?: boolean;
    helpUrl?: string;
    signupUrl?: string;
    healthCheckUrl?: string;
    source: 'registry' | 'protocol';
    /** Extra lowercase terms the Add Services search matches beyond the visible
     *  fields (e.g. 'aws' for Amazon Web Services). */
    searchAliases?: string[];
    /** Pre-filled demo credentials (read-only test servers) */
    demo?: {
        server: string;
        port: number;
        username: string;
        password: string;
    };
}

/** Cloud services defined at protocol level (not in provider registry) */
const CLOUD_SERVICES: DiscoverItem[] = [
    { id: 'googledrive', name: 'Google Drive', description: 'Google cloud storage (15 GB free)', protocol: 'googledrive', badge: 'OAuth', signupUrl: 'https://drive.google.com', healthCheckUrl: 'https://www.googleapis.com', source: 'protocol' },
    { id: 'onedrive', name: 'OneDrive', description: 'Microsoft cloud storage (5 GB free)', protocol: 'onedrive', badge: 'OAuth', signupUrl: 'https://onedrive.live.com', healthCheckUrl: 'https://graph.microsoft.com', source: 'protocol' },
    { id: 'dropbox', name: 'Dropbox', description: 'File sync and sharing (2 GB free)', protocol: 'dropbox', badge: 'OAuth', signupUrl: 'https://www.dropbox.com', healthCheckUrl: 'https://api.dropboxapi.com', source: 'protocol' },
    { id: 'mega', name: 'MEGA', description: 'Secure cloud with client-side encryption (20 GB free)', protocol: 'mega', badge: 'E2E 128-bit', signupUrl: 'https://mega.nz/register', healthCheckUrl: 'https://g.api.mega.co.nz', source: 'protocol' },
    { id: 'proton', name: 'Proton Drive', description: 'E2E encrypted cloud, with AeroFTP\'s own client or the Proton Drive CLI', protocol: 'proton', badge: 'E2E 256-bit', signupUrl: 'https://proton.me/drive', healthCheckUrl: 'https://drive-api.proton.me', source: 'protocol' },
    { id: 'box', name: 'Box', description: 'Enterprise cloud content management (10 GB free)', protocol: 'box', badge: 'OAuth', signupUrl: 'https://www.box.com/pricing/individual', healthCheckUrl: 'https://api.box.com', source: 'protocol' },
    { id: 'pcloud', name: 'pCloud Drive', description: 'Swiss cloud storage (10 GB free)', protocol: 'pcloud', badge: 'OAuth', signupUrl: 'https://www.pcloud.com', healthCheckUrl: 'https://api.pcloud.com', source: 'protocol' },
    { id: 'filen', name: 'Filen', description: 'Zero-knowledge encrypted cloud (10 GB free)', protocol: 'filen', badge: 'E2E 256-bit', signupUrl: 'https://filen.io', healthCheckUrl: 'https://gateway.filen.io', source: 'protocol' },
    { id: 'internxt', name: 'Internxt', description: 'Privacy-focused encrypted cloud (1 GB free)', protocol: 'internxt', badge: 'E2E 256-bit', signupUrl: 'https://internxt.com', healthCheckUrl: 'https://gateway.internxt.com', source: 'protocol' },
    { id: 'koofr-cloud', name: 'Koofr', description: 'EU-based privacy-friendly cloud (10 GB free)', protocol: 'koofr', badge: 'API', signupUrl: 'https://koofr.eu', healthCheckUrl: 'https://app.koofr.net', source: 'protocol' },
    { id: 'kdrive', name: 'kDrive', description: 'Infomaniak Swiss cloud (15 GB free)', protocol: 'kdrive', badge: 'API', signupUrl: 'https://www.infomaniak.com/en/kdrive', healthCheckUrl: 'https://api.infomaniak.com', source: 'protocol' },
    { id: 'filelu', name: 'FileLu', description: 'Multi-protocol cloud storage with API, FTP, WebDAV, S3 and Rsync (1 GB free)', protocol: 'filelu', badge: 'API', signupUrl: 'https://filelu.com', healthCheckUrl: 'https://filelu.com/api/', source: 'protocol' },
    { id: 'zohoworkdrive', name: 'Zoho WorkDrive', description: 'Team collaboration and storage (5 GB free)', protocol: 'zohoworkdrive', badge: 'OAuth', signupUrl: 'https://www.zoho.com/workdrive/', healthCheckUrl: 'https://www.zohoapis.com', source: 'protocol' },
    { id: 'drime', name: 'Drime', description: 'Cloud storage with API access (20 GB free)', protocol: 'drime', badge: 'API', signupUrl: 'https://drime.cloud', healthCheckUrl: 'https://app.drime.cloud', source: 'protocol' },
    { id: 'dosya', name: 'Dosya', description: 'Cloud storage over its REST API, with trash, versions and share links (5 GB free)', protocol: 'dosya', badge: 'API', signupUrl: 'https://dosya.dev', healthCheckUrl: 'https://api.dosya.dev', helpUrl: 'https://dosya.dev/developer/api/', source: 'protocol', searchAliases: ['dosya', 'dosya.dev'] },
    { id: 'blomp', name: 'Blomp', description: 'Blomp (40 GB free, OpenStack Swift)', protocol: 'swift', providerId: 'blomp', badge: 'Swift', signupUrl: 'https://dashboard.blomp.com/register', healthCheckUrl: 'https://authenticate.blomp.com', helpUrl: 'https://support.blomp.com/viewforum.php?f=8', source: 'registry', searchAliases: ['swift', 'openstack', 'blomp'] },
    { id: 'twake', name: 'Twake Drive', description: 'Linagora Twake Workplace drive, now home of Cozy Cloud (5 GB free, EU)', protocol: 'twake', badge: 'OAuth', signupUrl: 'https://twake.app', source: 'protocol' },
    { id: 'jottacloud', name: 'Jottacloud', description: 'Norwegian cloud storage (5 GB free)', protocol: 'jottacloud', badge: 'API', signupUrl: 'https://www.jottacloud.com', healthCheckUrl: 'https://jottacloud.com', source: 'protocol' },
    { id: 'fourshared', name: '4shared', description: 'File sharing platform (15 GB free)', protocol: 'fourshared', badge: 'OAuth', signupUrl: 'https://www.4shared.com', healthCheckUrl: 'https://webdav.4shared.com', source: 'protocol' },
    { id: 'opendrive', name: 'OpenDrive', description: 'Cloud storage and backup (5 GB free)', protocol: 'opendrive', badge: 'API', signupUrl: 'https://www.opendrive.com', healthCheckUrl: 'https://dev.opendrive.com', source: 'protocol' },
    { id: 'yandexdisk', name: 'Yandex Disk', description: 'Russian cloud storage (5 GB free)', protocol: 'yandexdisk', badge: 'OAuth', signupUrl: 'https://disk.yandex.com', healthCheckUrl: 'https://cloud-api.yandex.net', source: 'protocol' },
    { id: 'backblaze-native', name: 'Backblaze B2 (native)', description: 'Native B2 v4 API: large-file workflow, server-side copy, version history (10 GB free)', protocol: 'backblaze', providerId: 'backblaze-native', badge: 'API', signupUrl: 'https://www.backblaze.com/sign-up/cloud-storage', healthCheckUrl: 'https://api.backblazeb2.com', helpUrl: 'https://www.backblaze.com/apidocs/', source: 'protocol' },
];

/** Media Services: photo/video platforms with file management.
 *  Google Photos: STANDBY: photoslibrary.readonly scope removed by Google on 2025-03-31.
 *  Browse/download no longer possible. Upload-only via appendonly scope still works.
 *  Re-enable when: Google provides a REST replacement or Picker API is integrated. */
const MEDIA_SERVICES: DiscoverItem[] = [
    { id: 'immich', name: 'Immich', description: 'Self-hosted photo management (open source)', protocol: 'immich' as ProviderType, badge: 'API', isGeneric: true, signupUrl: 'https://immich.app', helpUrl: 'https://immich.app/docs/overview/introduction', source: 'protocol' },
    { id: 'pixelunion', name: 'PixelUnion', description: 'EU-hosted Immich photo cloud', protocol: 'immich' as ProviderType, providerId: 'pixelunion', badge: 'EU', signupUrl: 'https://pixelunion.eu', healthCheckUrl: 'https://pixelunion.eu', source: 'protocol' },
    { id: 'imagekit', name: 'ImageKit', description: 'Media CDN + storage with native folders (20 GB free)', protocol: 'imagekit' as ProviderType, providerId: 'imagekit', badge: 'API', signupUrl: 'https://imagekit.io/registration', helpUrl: 'https://imagekit.io/docs/api-overview', healthCheckUrl: 'https://api.imagekit.io', source: 'protocol' },
    { id: 'uploadcare', name: 'Uploadcare', description: 'EU media management with CDN (1 GB free)', protocol: 'uploadcare' as ProviderType, providerId: 'uploadcare', badge: 'EU', signupUrl: 'https://uploadcare.com/accounts/signup/', helpUrl: 'https://uploadcare.com/docs/start/settings/', healthCheckUrl: 'https://api.uploadcare.com', source: 'protocol' },
    { id: 'cloudinary', name: 'Cloudinary', description: 'Media management CDN (25 credits/month free)', protocol: 'cloudinary' as ProviderType, providerId: 'cloudinary', badge: 'API', signupUrl: 'https://cloudinary.com/users/register/free', helpUrl: 'https://cloudinary.com/documentation', healthCheckUrl: 'https://api.cloudinary.com', source: 'protocol' },
    // Google Photos: STANDBY: photoslibrary.readonly scope removed by Google on 2025-03-31.
    // { id: 'googlephotos', name: 'Google Photos', ... },
];

const PROTOCOL_ITEMS: DiscoverItem[] = [
    { id: 'ftp-generic', name: 'FTP / FTPS', description: 'File Transfer Protocol (plain or TLS)', protocol: 'ftp', badge: 'TLS', isGeneric: true, source: 'protocol' },
    { id: 'sftp-generic', name: 'SFTP', description: 'SSH File Transfer', protocol: 'sftp', badge: 'SSH', isGeneric: true, source: 'protocol' },
    // SCP for SSH servers with no SFTP (a stock OpenWrt router). An SFTP
    // profile already falls back to it, so this is for choosing it outright.
    { id: 'scp-generic', name: 'SCP', description: 'SSH file copy for servers without SFTP', protocol: 'scp', badge: 'SSH', isGeneric: true, source: 'protocol', searchAliases: ['openwrt', 'dropbear', 'router'] },
    // Portable MTP framed as a first-class protocol (with P2P / FTP / SFTP), not
    // a one-item "Devices" catalog category. APPENDIX-DEVICE-PROFILES.
    {
        id: 'mtp-portable',
        name: 'Portable device (MTP)',
        description: 'Phone, camera, or tablet over USB MTP',
        protocol: 'mtp',
        providerId: 'mtp-portable',
        badge: 'MTP',
        isGeneric: true,
        source: 'protocol',
        searchAliases: ['phone', 'android', 'camera', 'wpd', 'usb', 'mtp', 'tablet', 'xperia'],
    },
    { id: 'rebex-ftp-demo', name: 'Rebex FTP Demo', description: 'Public read-only FTP test server', protocol: 'ftp', badge: 'DEMO', healthCheckUrl: 'https://test.rebex.net', source: 'protocol', demo: { server: 'test.rebex.net', port: 21, username: 'demo', password: 'password' } },
    { id: 'rebex-sftp-demo', name: 'Rebex SFTP Demo', description: 'Public read-only SFTP test server', protocol: 'sftp', badge: 'DEMO', healthCheckUrl: 'https://test.rebex.net', source: 'protocol', demo: { server: 'test.rebex.net', port: 22, username: 'demo', password: 'password' } },
];

/** Object storage items defined at protocol level (not in provider registry) */
const OBJECT_STORAGE_ITEMS: DiscoverItem[] = [
    { id: 'azure-generic', name: 'Azure Blob', description: 'Azure Blob Storage', protocol: 'azure', badge: 'HMAC', isGeneric: true, healthCheckUrl: 'https://login.microsoftonline.com/common/v2.0/.well-known/openid-configuration', source: 'protocol' },
    // Generic OpenStack Swift: self-hosted, over the auth flows the connector
    // actually speaks (Keystone v2 / TempAuth, not Keystone v3). No
    // providerId, so the Quick Connect Swift form opens blank and the auth URL
    // must be filled in explicitly (the Blomp default belongs to the Blomp
    // preset alone).
    { id: 'swift-generic', name: 'OpenStack Swift', description: 'Self-hosted OpenStack Swift object storage (Keystone v2 or TempAuth)', protocol: 'swift', badge: 'Swift', isGeneric: true, source: 'protocol', searchAliases: ['openstack', 'swift', 'keystone', 'object storage'] },
];

const DEVELOPER_ITEMS: DiscoverItem[] = [
    { id: 'github', name: 'GitHub', description: 'Repository file system', protocol: 'github', badge: 'API', healthCheckUrl: 'https://api.github.com', source: 'protocol' },
    { id: 'gitlab', name: 'GitLab', description: 'Repository & CI/CD platform', protocol: 'gitlab', badge: 'API', healthCheckUrl: 'https://gitlab.com', source: 'protocol' },
];

/** Reachability probe URL per cloud protocol. Used by My Servers cards to
 *  drive the Health radial without needing to ping the user-supplied host
 *  (their saved profile may not even have a usable hostname for OAuth). */
export const PROVIDER_HEALTH_URLS: Partial<Record<ProviderType, string>> = {
    googledrive: 'https://www.googleapis.com',
    googlephotos: 'https://www.googleapis.com',
    onedrive: 'https://graph.microsoft.com',
    dropbox: 'https://api.dropboxapi.com',
    mega: 'https://g.api.mega.co.nz',
    proton: 'https://drive-api.proton.me',
    box: 'https://api.box.com',
    pcloud: 'https://api.pcloud.com',
    filen: 'https://gateway.filen.io',
    internxt: 'https://gateway.internxt.com',
    koofr: 'https://app.koofr.net',
    kdrive: 'https://api.infomaniak.com',
    filelu: 'https://filelu.com',
    zohoworkdrive: 'https://www.zohoapis.com',
    drime: 'https://app.drime.cloud',
    jottacloud: 'https://jottacloud.com',
    fourshared: 'https://webdav.4shared.com',
    opendrive: 'https://dev.opendrive.com',
    yandexdisk: 'https://cloud-api.yandex.net',
    github: 'https://api.github.com',
    gitlab: 'https://gitlab.com',
    immich: 'https://immich.app',
    imagekit: 'https://api.imagekit.io',
    uploadcare: 'https://api.uploadcare.com',
    cloudinary: 'https://api.cloudinary.com',
    dosya: 'https://api.dosya.dev',
};

/** Maps provider/item IDs to i18n keys for translated descriptions */
export const DISCOVER_DESC_KEYS: Record<string, string> = {
    // S3 registry providers
    'custom-s3': 'protocol.discoverCustomS3',
    'amazon-s3': 'protocol.discoverAmazonS3',
    'google-cloud-storage': 'protocol.discoverGoogleCloudStorage',
    'backblaze': 'protocol.discoverBackblaze',
    'mega-s4': 'protocol.discoverMegaS4',
    'cloudflare-r2': 'protocol.discoverCloudflareR2',
    'idrive-e2': 'protocol.discoverIDriveE2',
    'wasabi': 'protocol.discoverWasabi',
    'storj': 'protocol.discoverStorj',
    'alibaba-oss': 'protocol.discoverAlibabaOSS',
    'tencent-cos': 'protocol.discoverTencentCOS',
    'filelu-s3': 'protocol.discoverFileLuS3',
    'filebase': 'protocol.discoverFilebase',
    'tigris': 'protocol.discoverTigris',
    'fastly': 'protocol.discoverFastly',
    'neon-s3': 'protocol.discoverNeon',
    'coritan': 'protocol.discoverCoritan',
    'dosya-s3': 'protocol.discoverDosya',
    'strg': 'protocol.discoverStrg',
    'telnyx': 'protocol.discoverTelnyx',
    'edge-storage': 'protocol.discoverEdgeStorage',
    'altare-u3': 'protocol.discoverAltareU3',
    'scaleway': 'protocol.discoverScaleway',
    'linode-object-storage': 'protocol.discoverAkamaiCloud',
    'yandex-storage': 'protocol.discoverYandexStorage',
    'digitalocean-spaces': 'protocol.discoverDigitalOceanSpaces',
    'oracle-cloud': 'protocol.discoverOracleCloud',
    'minio': 'protocol.discoverMinIO',
    'quotaless-s3': 'protocol.discoverQuotalessS3',
    // WebDAV registry providers
    'custom-webdav': 'protocol.discoverCustomWebdav',
    'fourshared-webdav': 'protocol.discover4shared',
    'cloudme': 'protocol.discoverCloudMe',
    'drivehq': 'protocol.discoverDriveHQ',
    'felicloud': 'protocol.discoverFelicloud',
    'tabdigital': 'protocol.discoverTabDigital',
    'murena': 'protocol.discoverMurena',
    'jianguoyun': 'protocol.discoverJianguoyun',
    'infinicloud': 'protocol.discoverInfiniCloud',
    'seafile': 'protocol.discoverSeafile',
    'filelu-webdav': 'protocol.discoverFileLuWebdav',
    'quotaless-webdav': 'protocol.discoverQuotalessWebdav',
    'nextcloud': 'protocol.discoverNextcloud',
    'pcloud-webdav': 'protocol.discoverPCloudWebdav',
    'puter-webdav': 'protocol.discoverPuter',
    'lifetimecloud': 'protocol.discoverLifetimeCloud',
    // FTP registry providers
    'hetzner-storage-box': 'protocol.discoverHetzner',
    'dosya-sftp': 'protocol.discoverDosyaSftp',
    'sourceforge': 'protocol.discoverSourceForge',
    'filelu-ftp': 'protocol.discoverFileLuFtp',
    'filelu-ftps': 'protocol.discoverFileLuFtps',
    'blomp': 'protocol.discoverBlomp',
    'filen-cloud': 'protocol.discoverFilen',
    'filelu-cloud': 'protocol.discoverFileLu',
    // Cloud services (protocol-level)
    'googledrive': 'protocol.discoverGoogleDrive',
    'onedrive': 'protocol.discoverOneDrive',
    'dropbox': 'protocol.discoverDropbox',
    'mega': 'protocol.discoverMega',
    'box': 'protocol.discoverBox',
    'pcloud': 'protocol.discoverPCloud',
    'filen': 'protocol.discoverFilenCloud',
    'internxt': 'protocol.discoverInternxt',
    'zohoworkdrive': 'protocol.discoverZohoWorkDrive',
    'kdrive': 'protocol.discoverKDrive',
    'filelu': 'protocol.discoverFileLuCloud',
    'koofr-cloud': 'protocol.discoverKoofr',
    'koofr': 'protocol.discoverKoofr',
    'proton': 'protocol.protonDesc',
    '4shared-webdav': 'protocol.discover4sharedWebdav',
    'filen-desktop-s3': 'protocol.discoverFilenDesktopS3',
    'filen-desktop-webdav': 'protocol.discoverFilenDesktopWebdav',
    'ibm-cos': 'protocol.discoverIbmCos',
    'mailru-cloud': 'protocol.discoverMailruCloud',
    'dosya-webdav': 'protocol.discoverDosyaWebdav',
    'gmx-webdav': 'protocol.discoverGmxWebdav',
    'mailcom-webdav': 'protocol.discoverMailcomWebdav',
    'megacmd-webdav': 'protocol.discoverMegacmdWebdav',
    'opendrive-webdav': 'protocol.discoverOpenDriveWebdav',
    's3drive': 'protocol.discoverS3Drive',
    'yandexdisk-webdav': 'protocol.discoverYandexDiskWebdav',
    'drime': 'protocol.discoverDrimeCloud',
    'dosya': 'protocol.discoverDosyaApi',
    'jottacloud': 'protocol.discoverJottacloud',
    'fourshared': 'protocol.discoverFourShared',
    'opendrive': 'protocol.discoverOpenDrive',
    'yandexdisk': 'protocol.discoverYandexDisk',
    'twake': 'protocol.discoverTwake',
    'backblaze-native': 'protocol.discoverBackblazeNative',
    // Protocol items
    'ftp-generic': 'protocol.discoverFtpFtps',
    'sftp-generic': 'protocol.discoverSftp',
    'scp-generic': 'protocol.discoverScp',
    'rebex-ftp-demo': 'protocol.discoverRebexFtp',
    'rebex-sftp-demo': 'protocol.discoverRebexSftp',
    'azure-generic': 'protocol.discoverAzureBlob',
    'github': 'protocol.discoverGitHub',
    'gitlab': 'protocol.discoverGitLab',
    'googlephotos': 'protocol.discoverGooglePhotos',
    'immich': 'protocol.discoverImmich',
    'pixelunion': 'protocol.discoverPixelUnion',
    'imagekit': 'protocol.discoverImageKit',
    'uploadcare': 'protocol.discoverUploadcare',
    'cloudinary': 'protocol.discoverCloudinary',
    // Generic protocol tiles
    'swift-generic': 'protocol.discoverSwiftGeneric',
    // Devices (APPENDIX-DEVICE-PROFILES)
    'mtp-portable': 'protocol.discoverMtpPortable',
};

/** Badge overrides for registry providers with distinctive features */
const BADGE_OVERRIDES: Record<string, string> = {
    'felicloud': 'API OCS',   // Nextcloud-based, OCS REST API for sharing
    'tabdigital': 'API OCS',  // TAB.DIGITAL is also Nextcloud-as-a-service
    'murena': 'API OCS',      // Murena Workspace too
    'megacmd-webdav': 'LOCAL',
    'filen-desktop-webdav': 'LOCAL',
    'filen-desktop-s3': 'LOCAL',
    'nextcloud': 'OCS',       // Self-hosted Nextcloud, OCS REST API
    'filelu-ftp': 'FTP',      // Plain FTP (port 21); the FTPS variant is not surfaced
};

/** The tile with the search aliases of its catalog company beside its own, so
 *  the grid finds a service by the same words as the list. A tile without a
 *  preset id belongs to the company that lists its protocol without one. */
function withCatalogAliases(item: DiscoverItem): DiscoverItem {
    const company = PROVIDER_CATALOG.find(c => c.protocols.some(ref => item.providerId
        ? ref.providerId === item.providerId
        : !ref.providerId && ref.protocol === item.protocol));
    if (!company?.searchAliases) return item;
    return { ...item, searchAliases: [...new Set([...(item.searchAliases ?? []), ...company.searchAliases])] };
}

/** What the Add Services search matches a tile by. */
export const discoverSearchText = (item: DiscoverItem): string =>
    [item.name, item.description, item.badge, item.protocol, item.providerId, item.id, ...(item.searchAliases ?? [])]
        .filter(Boolean).join(' ').toLowerCase();

function registryToDiscoverItem(p: ProviderConfig): DiscoverItem {
    const autoBadge = p.protocol === 'sftp' ? 'SSH'
        : p.protocol === 's3' ? 'HMAC'
        : p.protocol === 'webdav' ? 'TLS'
        : p.protocol === 'swift' ? 'Swift'
        : undefined;

    return {
        id: p.id,
        name: p.name,
        description: p.description,
        protocol: p.protocol as ProviderType,
        providerId: p.id,
        badge: BADGE_OVERRIDES[p.id] ?? autoBadge,
        isGeneric: p.isGeneric,
        helpUrl: p.helpUrl,
        signupUrl: p.signupUrl,
        healthCheckUrl: p.healthCheckUrl,
        source: 'registry',
    };
}

/** IDs to exclude from the Discover FTP pull. FileLu FTPS stays hidden (it is only
 *  the implicit-TLS variant of the same host as FileLu FTP, so one FTP tile is
 *  enough). FileLu FTP itself is now surfaced (EF-13, Ehud #274): it is pulled into
 *  the Protocols grid below and carries an FTP badge on the FileLu catalog row. */
const EXCLUDED_IDS = new Set(['filelu-ftps']);

export function buildDiscoverCategories(): DiscoverCategory[] {
    const s3Providers = [...getProvidersByCategory('s3').map(registryToDiscoverItem), ...OBJECT_STORAGE_ITEMS]
        .sort((a, b) => {
            const priority: Record<string, number> = {
                // Row 1: generic + self-hosted + decentralized
                'custom-s3': 0, 'swift-generic': 0, 'minio': 1, 'storj': 2,
                // Row 2: major cloud providers
                'amazon-s3': 3, 'google-cloud-storage': 4, 'cloudflare-r2': 5, 'azure-generic': 6,
                // Row 3: mid-tier providers
                'mega-s4': 7, 'backblaze': 8, 'idrive-e2': 9,
                // Row 4+: remaining
                'digitalocean-spaces': 10, 'filelu-s3': 11, 'wasabi': 12,
                'oracle-cloud': 13, 's3drive': 14, 'filen-desktop-s3': 15,
                'filebase': 16, 'tigris': 17, 'fastly': 18, 'coritan': 19,
                'dosya-s3': 20, 'strg': 21, 'telnyx': 22, 'edge-storage': 23, 'altare-u3': 24,
                // Asian providers
                'alibaba-oss': 25, 'tencent-cos': 26, 'yandex-storage': 27,
                // Paid, trial-only or restricted signup: kept at the end
                'quotaless-s3': 99, 'scaleway': 99, 'linode-object-storage': 99,
            };
            const pa = priority[a.id] ?? 15;
            const pb = priority[b.id] ?? 15;
            if (pa !== pb) return pa - pb;
            return a.name.localeCompare(b.name);
        });
    const webdavProviders = getProvidersByCategory('webdav').map(registryToDiscoverItem)
        .sort((a, b) => {
            // WebDAV Server (generic) first, then Nextcloud, Felicloud, Koofr (partners),
            // then alphabetical. Quotaless is trial-only → pushed to the very end.
            const priority: Record<string, number> = {
                'custom-webdav': 0,
                'nextcloud': 1,
                'felicloud': 2,
                'tabdigital': 3,
                'koofr': 4,
                'megacmd-webdav': 5,
                'filen-desktop-webdav': 6,
                'dosya-webdav': 7,
                'gmx-webdav': 8,
                'mailcom-webdav': 9,
                'quotaless-webdav': 99,
            };
            const pa = priority[a.id] ?? 10;
            const pb = priority[b.id] ?? 10;
            if (pa !== pb) return pa - pb;
            return a.name.localeCompare(b.name);
        });
    const ftpProviders = getProvidersByCategory('ftp')
        .filter(p => !EXCLUDED_IDS.has(p.id))
        .map(registryToDiscoverItem);

    // Add SourceForge FIRST in developer items (SSH-based, foundational)
    const sfInRegistry = ftpProviders.find(p => p.id === 'sourceforge');
    const devItems = sfInRegistry
        ? [{ ...sfInRegistry, description: 'Open source hosting' }, ...DEVELOPER_ITEMS]
        : [...DEVELOPER_ITEMS];

    // Build protocol items: generics (incl. MTP) first, then Hetzner, then demos last.
    // No separate Devices category: one MTP connector belongs with Protocols.
    const hetzner = ftpProviders.find(p => p.id === 'hetzner-storage-box');
    // FileLu FTP surfaced in the Protocols grid (EF-13): FileLu already appears in
    // Cloud / S3 / WebDAV, so FTP was the only method missing from Add Service.
    const fileluFtp = ftpProviders.find(p => p.id === 'filelu-ftp');
    // Dosya SFTP: Dosya's S3 and WebDAV presets sit in their own grids.
    const dosyaSftp = ftpProviders.find(p => p.id === 'dosya-sftp');
    const protoItems = [
        ...PROTOCOL_ITEMS.filter(p => !p.demo),
        ...(hetzner ? [hetzner] : []),
        ...(dosyaSftp ? [dosyaSftp] : []),
        ...(fileluFtp ? [fileluFtp] : []),
        ...PROTOCOL_ITEMS.filter(p => !!p.demo),
    ];

    const categories: DiscoverCategory[] = [
        {
            id: 'protocols',
            labelKey: 'introHub.category.protocols',
            icon: 'Server',
            count: protoItems.length,
            items: protoItems,
        },
        {
            id: 'object-storage',
            labelKey: 'introHub.category.objectStorage',
            icon: 'Bucket',
            count: s3Providers.length,
            items: s3Providers,
        },
        {
            id: 'webdav',
            labelKey: 'introHub.category.webdav',
            icon: 'Globe',
            count: webdavProviders.length,
            items: webdavProviders,
        },
        {
            id: 'cloud-storage',
            labelKey: 'introHub.category.cloudStorage',
            icon: 'Cloud',
            count: CLOUD_SERVICES.length,
            items: CLOUD_SERVICES,
        },
        {
            id: 'media-services',
            labelKey: 'introHub.category.mediaServices',
            icon: 'Camera',
            count: MEDIA_SERVICES.length,
            items: MEDIA_SERVICES,
        },
        {
            id: 'developer',
            labelKey: 'introHub.category.developer',
            icon: 'Code',
            count: devItems.length,
            items: devItems,
        },
    ];

    return categories.map(category => ({ ...category, items: category.items.map(withCatalogAliases) }));
}

/**
 * Always-on synthetic discovery tiles surfaced in the grid (Protocols + All) that
 * are NOT wire protocols, so they live neither in `buildDiscoverCategories()` nor in
 * the company catalog: currently just AeroShare (peer). They are still a selectable
 * "service" on the Add Service page, so the canonical total counts them. Single
 * source for the "+1" that used to be duplicated in DiscoverPanel's sidebar "All"
 * badge and its Protocols category badge (EF-16).
 */
export const SYNTHETIC_TILE_COUNT = 1;

/**
 * Canonical total number of services in the Add Service catalog: every category
 * item plus the always-on synthetic tiles (AeroShare). THE single source of truth
 * for the Discover tab badge (IntroHub), the sidebar "All" badge and the grid "All"
 * header (EF-16). Previously this summed only the categories (68) while the sidebar
 * added AeroShare (69), so the tab badge and the sidebar disagreed by one; both now
 * derive from here, and the AeroShare tile is counted because it is always rendered.
 */
export function getTotalServiceCount(): number {
    return buildDiscoverCategories().reduce((sum, cat) => sum + cat.count, 0) + SYNTHETIC_TILE_COUNT;
}

/**
 * Look up the full translated card description as shown in Add Services
 * for a given providerId or protocol.
 */
export function getDiscoverCardDescription(
    providerId: string | null | undefined,
    protocol: string | null | undefined,
    t: (key: string) => string,
): string | undefined {
    const candidates = [
        providerId,
        providerId === 'fourshared-webdav' ? '4shared-webdav' : undefined,
        protocol ? `${protocol}-generic` : undefined,
        protocol === 's3' && !providerId ? 'custom-s3' : undefined,
        protocol === 'webdav' && !providerId ? 'custom-webdav' : undefined,
        protocol === 'koofr' ? 'koofr-cloud' : undefined,
        protocol === 'mtp' ? 'mtp-portable' : undefined,
        protocol,
    ].filter(Boolean) as string[];

    for (const id of candidates) {
        if (DISCOVER_DESC_KEYS[id]) {
            return t(DISCOVER_DESC_KEYS[id]);
        }
    }

    for (const id of candidates) {
        const prov = getProviderById(id);
        if (prov?.description) return prov.description;
    }

    const allItems = buildDiscoverCategories().flatMap(c => c.items);
    for (const id of candidates) {
        const item = allItems.find(it => it.id === id);
        if (item?.description) return item.description;
    }

    return undefined;
}

