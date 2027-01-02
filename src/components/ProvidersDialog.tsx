// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import * as React from 'react';
import { useEffect } from 'react';
import { X, Check, Minus } from 'lucide-react';
import { useTranslation, type TranslationFunction } from '../i18n';
import { PROVIDER_LOGOS } from './ProviderLogos';
import { useDraggableModal } from '../hooks/useDraggableModal';
import { CountryFlag } from './CountryFlag';
import { findCatalogByLogo, findCatalogByProviderId, formatFreeStorage, hasFreeTier, isDevOnlyProvider, isPaidProvider } from './providerCatalog';

interface ProvidersDialogProps {
  isOpen: boolean;
  onClose: () => void;
}

interface ProviderFeatures {
  name: string;
  logoId: string;
  /** Catalog company id for the free/paid + flag join, when it differs from
   *  logoId (e.g. MEGA S4 shares the MEGA logo but is a separate paid product). */
  catalogId?: string;
  base: string[];
  advanced: string[];
  section?: SectionId; // Section header before this provider
}

// Core operations: upload, download, delete, rename, move, mkdir, search (all providers)
const CORE_OPS = ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'] as const;

// Optional features (individual columns)
const OPTIONAL_FEATURES = [
  'shareLink', 'trash', 'versioning',
] as const;

// Extra features (accorpated in single "Extra" column with tooltip)
const EXTRA_FEATURES = ['star', 'comments', 'tags', 'collaborations', 'devTools', 'notes'] as const;

// Premium features (accorpated in single "Premium" column with tooltip)
const PREMIUM_FEATURES = ['watermark', 'folderLock', 'filePassword'] as const;

// Enterprise features (accorpated in single "Enterprise" column with tooltip)
const ENTERPRISE_FEATURES = ['storageClass', 'objectTagging', 'sse', 'checksum', 'tierManagement'] as const;

// Feature names for the column headers, the tooltips and the accessible labels.
const FEATURE_LABELS: Record<string, (t: TranslationFunction) => string> = {
  shareLink: (t) => t('providers.shareLink'), trash: (t) => t('providers.trash'), versioning: (t) => t('providers.versioning'),
  star: (t) => t('providers.star'), comments: (t) => t('providers.comments'), tags: (t) => t('providers.tags'),
  collaborations: (t) => t('providers.collaborations'), devTools: (t) => t('providers.devTools'), notes: (t) => t('providers.notes'),
  watermark: (t) => t('providers.watermark'), folderLock: (t) => t('providers.folderLock'), filePassword: (t) => t('providers.filePassword'),
  storageClass: (t) => t('providers.storageClass'), objectTagging: (t) => t('providers.objectTagging'),
  sse: (t) => t('providers.sse'), checksum: (t) => t('providers.checksum'), tierManagement: (t) => t('providers.tierManagement'),
};

const featureLabel = (feature: string, t: TranslationFunction): string => FEATURE_LABELS[feature]?.(t) ?? feature;

// Per-feature, per-provider details for the tooltip on a listed capability.
// A tick that holds only for some accounts of a provider says so here, so
// Help never advertises a button the app cannot honour for the reader.
const FEATURE_DETAILS: Record<string, Record<string, (t: TranslationFunction) => string>> = {
  trash: {
    // #397: Microsoft Graph has no endpoint for the OneDrive Personal
    // recycle bin (`/me/drive/special/deleted` answers 400 invalidRequest
    // there). The app reports it as a limit; Help must say the same.
    onedrive: (t) => t('providers.trashDetails.onedrive'),
  },
};

// Share link capability details for tooltip
const SHARE_LINK_DETAILS: Record<string, (t: TranslationFunction) => string> = {
  googledrive: (t) => t('providers.shareLinkDetails.permissions'),
  dropbox: (t) => t('providers.shareLinkDetails.passwordExpiryPlan', { plan: 'Pro+' }),
  onedrive: (t) => t('providers.shareLinkDetails.passwordPersonalExpiryPermissions'),
  box: (t) => t('providers.shareLinkDetails.passwordExpiryPaid'),
  pcloud: (t) => t('providers.shareLinkDetails.passwordExpiryPlan', { plan: 'Premium' }),
  zohoworkdrive: (t) => t('providers.shareLinkDetails.passwordExpiryPermissions'),
  kdrive: (t) => t('providers.shareLinkDetails.passwordExpiryPaid'),
  jottacloud: (t) => t('providers.shareLinkDetails.basicOnly'),
  filelu: (t) => t('providers.shareLinkDetails.publicToggle'),
  koofr: (t) => t('providers.shareLinkDetails.basic'),
  opendrive: (t) => t('providers.shareLinkDetails.expiringDefaultYear'),
  yandexdisk: (t) => t('providers.shareLinkDetails.publishUnpublish'),
  github: (t) => t('providers.shareLinkDetails.permanentUrl'),
  immich: (t) => t('providers.shareLinkDetails.sharedAlbum'),
  mega: (t) => t('providers.shareLinkDetails.megaPresignedS4'),
  nextcloud: (t) => t('providers.shareLinkDetails.autoPasswordExpiry'),
  felicloud: (t) => t('providers.shareLinkDetails.autoPasswordExpiry'),
  murena: (t) => t('providers.shareLinkDetails.autoPasswordExpiry'),
  drime: (t) => t('providers.shareLinkDetails.passwordExpiryPermissions'),
  // Password and expiry; the workspace may cap the expiry.
  dosya: (t) => t('providers.shareLinkDetails.passwordExpiry'),
  'amazon-s3': (t) => t('providers.shareLinkDetails.presigned'),
};

type SectionId = 'oauth' | 'media' | 's3' | 'webdav' | 'sftp' | 'swift' | 'other';

// Section headers of the table.
const SECTION_LABELS: Record<SectionId, (t: TranslationFunction) => string> = {
  oauth: (t) => t('providers.tabOAuth'),
  media: (t) => t('providers.sectionMedia'),
  s3: (t) => t('providers.tabS3'),
  webdav: (t) => t('providers.tabWebDAV'),
  sftp: () => 'SFTP',
  swift: () => 'Swift',
  other: (t) => t('providers.sectionOther'),
};

// All providers in a single flat list with section markers
const ALL_PROVIDERS: ProviderFeatures[] = [
  // ── OAuth / API ──
  { name: 'Google Drive', logoId: 'googledrive', section: 'oauth',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: ['star', 'comments'] },
  { name: 'Dropbox', logoId: 'dropbox',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'versioning'],
    advanced: [] },
  { name: 'OneDrive', logoId: 'onedrive',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  { name: 'Box', logoId: 'box',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: ['comments', 'tags', 'collaborations', 'watermark', 'folderLock'] },
  { name: 'Zoho WorkDrive', logoId: 'zohoworkdrive',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  { name: 'pCloud Drive', logoId: 'pcloud',
    // trash omitted: pCloud refuses trash endpoints to OAuth tokens
    // (result 1000 "Log in required."), so the GUI no longer offers View Trash
    // (#397 / #642). Help must match that, not advertise a button the app hides.
    // versioning omitted for the same refusal on listrevisions (measured
    // 2026-11-16 with the token as query parameter and as Bearer header).
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: ['checksum'] },
  { name: 'MEGA (API)', logoId: 'mega',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: [] },
  { name: 'MEGA (MEGAcmd)', logoId: 'mega',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  { name: 'Filen', logoId: 'filen',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'trash', 'versioning'],
    advanced: ['notes'] },
  { name: 'Internxt', logoId: 'internxt',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: [] },
  { name: 'kDrive', logoId: 'kdrive',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  { name: 'Jottacloud', logoId: 'jottacloud',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: [] },
  { name: 'FileLu', logoId: 'filelu',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: ['filePassword'] },
  // No checksum tick: Dosya has none for a file uploaded in parts, and this
  // column has no room to say so.
  { name: 'Dosya (API)', logoId: 'dosya',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  { name: 'Twake Drive', logoId: 'twake',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir'],
    advanced: ['checksum'] },
  { name: 'Koofr', logoId: 'koofr',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  { name: 'OpenDrive', logoId: 'opendrive',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: [] },
  { name: 'Yandex Disk', logoId: 'yandexdisk',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: [] },
  { name: '4shared', logoId: '4shared',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'GitHub', logoId: 'github',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: ['devTools', 'checksum'] },
  { name: 'GitLab', logoId: 'gitlab',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir'],
    advanced: ['devTools', 'checksum'] },

  // ── Media / Photo Cloud ──
  { name: 'Immich', logoId: 'immich', section: 'media',
    base: ['upload', 'download', 'delete', 'mkdir', 'search', 'shareLink'],
    advanced: ['checksum'] },
  { name: 'PixelUnion', logoId: 'pixelunion',
    base: ['upload', 'download', 'delete', 'mkdir', 'search', 'shareLink'],
    advanced: ['checksum'] },
  { name: 'Google Photos', logoId: 'googlephotos',
    base: ['upload', 'download', 'mkdir'],
    advanced: [] },
  { name: 'ImageKit', logoId: 'imagekit',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Uploadcare', logoId: 'uploadcare',
    base: ['upload', 'download', 'delete', 'shareLink'],
    advanced: [] },
  { name: 'Cloudinary', logoId: 'cloudinary',
    base: ['upload', 'download', 'delete', 'rename', 'mkdir', 'search', 'shareLink'],
    advanced: [] },

  // ── S3 Compatible ──
  { name: 'Amazon Web Services (AWS)', logoId: 'amazon-s3', section: 's3',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'versioning'],
    advanced: ['storageClass', 'objectTagging', 'sse', 'checksum'] },
  { name: 'Backblaze B2', logoId: 'backblaze',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'versioning'],
    advanced: [] },
  { name: 'Cloudflare R2', logoId: 'cloudflare-r2',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Wasabi', logoId: 'wasabi',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'IDrive e2', logoId: 'idrive-e2',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Filebase', logoId: 'filebase',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Tigris', logoId: 'tigris',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Fastly Object Storage', logoId: 'fastly',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Neon', logoId: 'neon',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Coritan Object Storage', logoId: 'coritan',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Dosya', logoId: 'dosya',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'STRG', logoId: 'strg',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Telnyx Cloud Storage', logoId: 'telnyx',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Edge Storage', logoId: 'edge-storage',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Altare U3', logoId: 'altare',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Scaleway Object Storage', logoId: 'scaleway',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Akamai Cloud Object Storage', logoId: 'linode-object-storage',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Storj', logoId: 'storj',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'DigitalOcean Spaces', logoId: 'digitalocean-spaces',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Oracle Cloud', logoId: 'oracle-cloud',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Alibaba OSS', logoId: 'alibaba-oss',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'Tencent COS', logoId: 'tencent-cos',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'FileLu S5', logoId: 'filelu',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'MEGA S4 Object Storage', logoId: 'mega', catalogId: 'mega-s4',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },
  { name: 'MinIO', logoId: 'minio',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink'],
    advanced: [] },

  // ── WebDAV ──
  { name: 'CloudMe', logoId: 'cloudme', section: 'webdav',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Puter', logoId: 'puter',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'DriveHQ', logoId: 'drivehq',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Koofr (WebDAV)', logoId: 'koofr',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Jianguoyun', logoId: 'jianguoyun',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'InfiniCloud', logoId: 'infinicloud',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Seafile', logoId: 'seafile',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'FileLu WebDAV', logoId: 'filelu',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Nextcloud', logoId: 'nextcloud',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  // versioning omitted: Felicloud answered 404 on the Nextcloud versions
  // endpoint (measured 2026-11-16).
  { name: 'Felicloud', logoId: 'felicloud',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: [] },
  { name: 'LifetimeCloud', logoId: 'lifetimecloud',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  // versioning omitted: Murena answered 404 on the Nextcloud versions
  // endpoint (measured 2026-11-16).
  { name: 'Murena Workspace', logoId: 'murena',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash'],
    advanced: [] },
  { name: 'TAB.DIGITAL', logoId: 'tabdigital',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'trash', 'versioning'],
    advanced: [] },
  { name: 'Dosya (WebDAV)', logoId: 'dosya',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'GMX (WebDAV)', logoId: 'gmx',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'mail.com (WebDAV)', logoId: 'mailcom',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },

  // ── SFTP ──
  { name: 'Hetzner Storage Box', logoId: 'hetzner', section: 'sftp',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },
  { name: 'Dosya (SFTP)', logoId: 'dosya',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },

  // ── OpenStack Swift ──
  { name: 'Blomp', logoId: 'blomp', section: 'swift',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search'],
    advanced: [] },

  // ── Other ──
  { name: 'Drime', logoId: 'drime', section: 'other',
    base: ['upload', 'download', 'delete', 'rename', 'move', 'mkdir', 'search', 'shareLink', 'versioning'],
    advanced: [] },
];

// Helper: get extra/premium features a provider has
function getExtraFeatures(p: ProviderFeatures, t: TranslationFunction): string[] {
  return EXTRA_FEATURES.filter(f => p.advanced.includes(f)).map(f => featureLabel(f, t));
}
function getPremiumFeatures(p: ProviderFeatures, t: TranslationFunction): string[] {
  return PREMIUM_FEATURES.filter(f => p.advanced.includes(f)).map(f => featureLabel(f, t));
}
function getEnterpriseFeatures(p: ProviderFeatures, t: TranslationFunction): string[] {
  return ENTERPRISE_FEATURES.filter(f => p.advanced.includes(f)).map(f => featureLabel(f, t));
}

export function ProvidersDialog({ isOpen, onClose }: ProvidersDialogProps) {
  const t = useTranslation();
  const modalDrag = useDraggableModal();

  useEffect(() => {
    if (isOpen) {
      document.documentElement.classList.add('modal-open');
      return () => { document.documentElement.classList.remove('modal-open'); };
    }
  }, [isOpen]);

  useEffect(() => {
    if (!isOpen) return;
    const handleKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', handleKey);
    return () => window.removeEventListener('keydown', handleKey);
  }, [isOpen, onClose]);

  if (!isOpen) return null;

  return (
    <div className="fixed inset-0 z-50 flex items-start justify-center pt-[3vh]">
      <div className="absolute inset-0 bg-black/50" onClick={onClose} />

      <div
        {...modalDrag.panelProps}
        className="relative bg-white dark:bg-gray-800 border border-gray-200 dark:border-gray-700 rounded-lg shadow-2xl w-full max-w-[780px] overflow-hidden flex flex-col animate-scale-in"
        style={{ maxHeight: '90vh', ...modalDrag.panelProps.style }}
        role="dialog"
        aria-modal="true"
      >
        {/* Header */}
        <div
          {...modalDrag.dragHandleProps}
          className="flex items-center justify-between px-5 py-3 border-b border-gray-200 dark:border-gray-700 shrink-0 cursor-grab active:cursor-grabbing"
        >
          <div className="flex items-center gap-2.5 pointer-events-none">
            <img src="/icons/AeroFTP_simbol_color_512x512.png" alt="AeroFTP" className="w-6 h-6 object-contain" />
            <h2 className="text-base font-semibold text-gray-900 dark:text-gray-100">
              {t('providers.title')}
            </h2>
          </div>
          <button onClick={onClose} className="p-1 rounded hover:bg-gray-200 dark:hover:bg-gray-700" title={t('common.close')}>
            <X size={16} className="text-gray-500 dark:text-gray-400" />
          </button>
        </div>

        {/* Legend */}
        <div className="flex items-center gap-4 px-5 py-2 border-b border-gray-200 dark:border-gray-700/50 shrink-0">
          <div className="flex items-center gap-1.5 text-[10px] text-gray-500 dark:text-gray-400">
            <Check size={12} className="text-emerald-500" />
            <span>{t('providers.baseFeatures')}</span>
          </div>
          <div className="flex items-center gap-1.5 text-[10px] text-gray-500 dark:text-gray-400">
            <Check size={12} className="text-blue-500" />
            <span>{t('providers.proFeatures')}</span>
          </div>
          <div className="flex items-center gap-1.5 text-[10px] text-gray-500 dark:text-gray-400">
            <span className="text-[9px] font-bold bg-gradient-to-r from-amber-500 to-orange-500 text-white px-1 rounded">PRO</span>
            <span>{t('providers.enterpriseOnly')}</span>
          </div>
          <div className="flex items-center gap-1.5 text-[10px] text-gray-500 dark:text-gray-400">
            <span className="text-[9px] font-medium px-1 rounded bg-blue-100 text-blue-700 dark:bg-blue-900/40 dark:text-blue-300">GB</span>
            <span>{t('providers.freeTier')}</span>
          </div>
          <div className="flex items-center gap-1.5 text-[10px] text-gray-500 dark:text-gray-400">
            <span className="text-[9px] font-medium px-1 rounded bg-amber-100 text-amber-700 dark:bg-amber-900/40 dark:text-amber-300">$</span>
            <span>{t('providers.paidTier')}</span>
          </div>
        </div>

        {/* Single unified table */}
        <div className="overflow-y-auto overflow-x-auto flex-1">
          <table className="w-full text-xs">
            <thead className="sticky top-0 bg-white dark:bg-gray-800 z-10">
              <tr className="border-b border-gray-200 dark:border-gray-700">
                <th className="text-left py-2 px-3 font-medium text-gray-500 dark:text-gray-400 min-w-[150px]">
                  {t('providers.provider')}
                </th>
                <th className="text-center py-2 px-2 font-medium text-gray-500 dark:text-gray-400 whitespace-nowrap">
                  {t('providers.baseFeatures')}
                </th>
                {OPTIONAL_FEATURES.map(f => (
                  <th key={f} className="text-center py-2 px-2 font-medium text-gray-500 dark:text-gray-400 whitespace-nowrap">
                    {featureLabel(f, t)}
                  </th>
                ))}
                <th className="text-center py-2 px-2 font-medium text-gray-500 dark:text-gray-400 whitespace-nowrap">
                  {t('providers.extraFeatures')}
                </th>
                <th className="text-center py-2 px-2 font-medium text-gray-500 dark:text-gray-400 whitespace-nowrap">
                  <span className="text-[9px] font-bold bg-gradient-to-r from-amber-500 to-orange-500 text-white px-1.5 py-0.5 rounded">PRO</span>
                </th>
                <th className="text-center py-2 px-2 font-medium text-gray-500 dark:text-gray-400 whitespace-nowrap">
                  <span className="text-[9px] font-bold bg-gradient-to-r from-cyan-500 to-blue-500 text-white px-1.5 py-0.5 rounded">S3/AZ</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {ALL_PROVIDERS.filter(p => import.meta.env.DEV || !isDevOnlyProvider(p.logoId)).map((provider, idx) => {
                const Logo = PROVIDER_LOGOS[provider.logoId];
                const hasCoreOps = CORE_OPS.every(op => provider.base.includes(op));
                const catalog = findCatalogByLogo(provider.catalogId ?? provider.logoId)
                    ?? findCatalogByProviderId(provider.catalogId ?? '')?.company;
                // Method-pinned rows (catalogId) show the method's tier, not the
                // company's: MEGA S4 is paid even though MEGA has a free tier.
                const isFree = catalog ? hasFreeTier(catalog) && !isPaidProvider(provider.catalogId) : false;
                return (
                  <React.Fragment key={`${provider.logoId}-${idx}`}>
                    {provider.section && (
                      <tr>
                        <td
                          colSpan={2 + OPTIONAL_FEATURES.length + 3}
                          className="py-2 px-3 text-[10px] font-semibold text-gray-400 dark:text-gray-500 uppercase tracking-wider bg-gray-50 dark:bg-gray-800/80 border-t border-b border-gray-200 dark:border-gray-700"
                        >
                          {SECTION_LABELS[provider.section](t)}
                        </td>
                      </tr>
                    )}
                    <tr className="border-b border-gray-200 dark:border-gray-700/30 hover:bg-gray-50 dark:hover:bg-gray-800/50 transition-colors">
                      <td className="py-1.5 px-3">
                        <div className="flex items-center gap-2">
                          <div className="w-5 h-5 flex-shrink-0 flex items-center justify-center">
                            {Logo ? <Logo size={16} /> : <div className="w-4 h-4 rounded bg-gray-400" />}
                          </div>
                          <span className="font-medium text-gray-900 dark:text-gray-100 whitespace-nowrap text-[11px]">{provider.name}</span>
                          {catalog?.countryCode && (
                            <CountryFlag code={catalog.countryCode} title={catalog.countryCode} className="w-4 h-3 rounded-[2px] shadow-sm shrink-0" />
                          )}
                          {catalog && (
                            isFree ? (
                              <span className="text-[9px] font-medium px-1 py-0.5 rounded bg-blue-100 text-blue-700 dark:bg-blue-900/40 dark:text-blue-300 whitespace-nowrap shrink-0">
                                {catalog.freeStorageGb != null ? formatFreeStorage(catalog.freeStorageGb) : t('providers.freeTier')}
                              </span>
                            ) : (
                              <span className="text-[9px] font-medium px-1 py-0.5 rounded bg-amber-100 text-amber-700 dark:bg-amber-900/40 dark:text-amber-300 whitespace-nowrap shrink-0">
                                {t('providers.paidTier')}
                              </span>
                            )
                          )}
                        </div>
                      </td>
                      <td className="text-center py-1.5 px-2" title={hasCoreOps ? t('providers.coreOpsList') : ''}>
                        {hasCoreOps ? (
                          <Check size={13} className="inline-block text-emerald-500 cursor-help" />
                        ) : (
                          <Minus size={11} className="inline-block text-gray-400 dark:text-gray-600" />
                        )}
                      </td>
                      {OPTIONAL_FEATURES.map(f => (
                        <td key={f} className="text-center py-1.5 px-2">
                          {provider.base.includes(f) ? (
                            (() => {
                              const detail = (f === 'shareLink' ? SHARE_LINK_DETAILS[provider.logoId] : FEATURE_DETAILS[f]?.[provider.logoId])?.(t) || '';
                              // A caveat that only lives in `title` is unreachable from the
                              // keyboard and unreliable for screen readers, so a tick that
                              // carries one is focusable and names it as its label.
                              return (
                                <span
                                  title={detail}
                                  aria-label={detail ? t('providers.featureDetail', { feature: featureLabel(f, t), detail }) : undefined}
                                  tabIndex={detail ? 0 : undefined}
                                  className={detail ? 'cursor-help inline-block rounded focus:outline-none focus:ring-2 focus:ring-blue-500' : ''}
                                >
                                  <Check size={13} className="inline-block text-emerald-500" />
                                </span>
                              );
                            })()
                          ) : (
                            <Minus size={11} className="inline-block text-gray-400 dark:text-gray-600" />
                          )}
                        </td>
                      ))}
                      {/* Extra column */}
                      <td className="text-center py-1.5 px-2">
                        {(() => {
                          const extras = getExtraFeatures(provider, t);
                          return extras.length > 0 ? (
                            <span title={extras.join(', ')} className="cursor-help"><Check size={13} className="inline-block text-blue-500" /></span>
                          ) : (
                            <Minus size={11} className="inline-block text-gray-400 dark:text-gray-600" />
                          );
                        })()}
                      </td>
                      {/* Premium column */}
                      <td className="text-center py-1.5 px-2">
                        {(() => {
                          const prems = getPremiumFeatures(provider, t);
                          return prems.length > 0 ? (
                            <span title={prems.join(', ')} className="cursor-help">
                              <Check size={13} className="inline-block text-amber-500" />
                            </span>
                          ) : (
                            <Minus size={11} className="inline-block text-gray-400 dark:text-gray-600" />
                          );
                        })()}
                      </td>
                      {/* Enterprise S3/Azure column */}
                      <td className="text-center py-1.5 px-2">
                        {(() => {
                          const ent = getEnterpriseFeatures(provider, t);
                          return ent.length > 0 ? (
                            <span title={ent.join(', ')} className="cursor-help">
                              <Check size={13} className="inline-block text-cyan-500" />
                            </span>
                          ) : (
                            <Minus size={11} className="inline-block text-gray-400 dark:text-gray-600" />
                          );
                        })()}
                      </td>
                    </tr>
                  </React.Fragment>
                );
              })}
            </tbody>
          </table>
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between px-5 py-2 border-t border-gray-200 dark:border-gray-700 shrink-0">
          <p className="text-[10px] text-gray-400 dark:text-gray-500">
            {t('providers.coreOpsLegend')}
          </p>
          <p className="text-[10px] text-gray-400 dark:text-gray-500">
            {t('providers.totalCount', { count: ALL_PROVIDERS.length })}
          </p>
        </div>
      </div>
    </div>
  );
}
