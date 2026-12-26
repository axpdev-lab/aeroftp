// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use serde::{Deserialize, Serialize};

use crate::providers::{ProviderType, TransferOptimizationHints};
use crate::transfer_settings::{download_segments_preference_for, DownloadSegmentsPreference};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Unsupported,
    Supported,
    SupportedAfterProbe,
    Experimental,
}

impl Capability {
    pub fn from_bool(value: bool) -> Self {
        if value {
            Self::Supported
        } else {
            Self::Unsupported
        }
    }

    pub fn is_available(self) -> bool {
        matches!(
            self,
            Self::Supported | Self::SupportedAfterProbe | Self::Experimental
        )
    }
}

fn unsupported_capability() -> Capability {
    Capability::Unsupported
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferCapabilities {
    pub file_parallel: Capability,
    pub session_pool: Capability,
    pub strict_concurrent_range_download: Capability,
    pub resume_download: Capability,
    pub resume_upload: Capability,
    pub multipart_upload: Capability,
    pub offset_upload: Capability,
    pub upload_session: Capability,
    pub server_side_copy: Capability,
    pub list_parallel: Capability,
    pub batch_list: Capability,
    /// One native invocation carries multiple files; independent of session
    /// cloning and file_parallel. Protocol defaults never claim this.
    #[serde(default = "unsupported_capability")]
    pub bulk_upload: Capability,
    #[serde(default = "unsupported_capability")]
    pub bulk_download: Capability,
    pub server_checksum: Capability,
    /// Whether a replace puts one file in place of another in one step, with
    /// no moment in which neither is there. `unsupported` also stands for
    /// "not established": see [`atomic_replace_baseline`] for who declares
    /// it, and `StorageProvider::atomic_replace_capability` for the live
    /// answer (SFTP's comes from the server).
    pub atomic_rename: Capability,
    pub rate_limited_api: Capability,
    pub max_file_slots: Option<u16>,
    pub max_chunk_slots: Option<u16>,
    pub max_checker_slots: Option<u16>,
    pub preferred_chunk_size: Option<u64>,
    /// Provider-scoped Auto policy, including whether the number was measured.
    /// This is a preference, never a capability ceiling.
    pub preferred_download_segments: Option<DownloadSegmentsPreference>,
    /// Minimum file size (bytes) at or above which an upload should fan out
    /// into multipart parts. Mirrors the per-provider `multipart_threshold`
    /// hint that the legacy `upload()` path honours. `0` means "unset": the
    /// shaping profile falls back to the chunk size, preserving the historical
    /// "fan out any file larger than one part" behaviour for providers that
    /// declare multipart without a threshold. Defaults to `u64::MAX` so a
    /// capability built without hints never accidentally fans out a small file.
    pub multipart_threshold: u64,
    /// DAG-P2-05: the provider streams multipart part bodies from disk one
    /// bounded window at a time (`StorageProvider::multipart_streams_part_body`)
    /// instead of holding the whole part in memory. When `true`, the shaping
    /// profile reserves only a streaming window of `buffer_bytes` per part; when
    /// `false`, it reserves the whole part size, as providers that must own the
    /// buffer to hash/encrypt/sign it require. Defaults to `false` so a snapshot
    /// built without provider truth stays on the safe full-part reservation.
    #[serde(default)]
    pub multipart_streaming_body: bool,
    /// Most parts one multipart upload may carry, from the provider's
    /// `multipart_max_parts` hint. `None` means the S3 specification limit
    /// (`MAX_MULTIPART_PARTS` in the builder); a smaller value makes the
    /// shaping profile grow the part size instead of exceeding it.
    #[serde(default)]
    pub max_multipart_parts: Option<u64>,
    /// Largest part a multipart upload may take when its part size is rounded
    /// up to the S3 delta grid of the file, from the provider's
    /// `multipart_delta_part_max` hint. `None` rounds nothing.
    #[serde(default)]
    pub multipart_delta_part_max: Option<u64>,
}

impl Default for TransferCapabilities {
    fn default() -> Self {
        Self {
            file_parallel: Capability::Unsupported,
            session_pool: Capability::Unsupported,
            strict_concurrent_range_download: Capability::Unsupported,
            resume_download: Capability::Unsupported,
            resume_upload: Capability::Unsupported,
            multipart_upload: Capability::Unsupported,
            offset_upload: Capability::Unsupported,
            upload_session: Capability::Unsupported,
            server_side_copy: Capability::Unsupported,
            list_parallel: Capability::Unsupported,
            batch_list: Capability::Unsupported,
            bulk_upload: Capability::Unsupported,
            bulk_download: Capability::Unsupported,
            server_checksum: Capability::Unsupported,
            atomic_rename: Capability::Unsupported,
            rate_limited_api: Capability::Unsupported,
            max_file_slots: Some(1),
            max_chunk_slots: Some(1),
            max_checker_slots: Some(1),
            preferred_chunk_size: None,
            preferred_download_segments: None,
            multipart_threshold: u64::MAX,
            multipart_streaming_body: false,
            max_multipart_parts: None,
            multipart_delta_part_max: None,
        }
    }
}

/// What a provider type declares about an atomic replace before any
/// connection, the snapshot's `atomic_rename` for protocol defaults and the
/// live default.
///
/// SFTP's answer belongs to the server, which advertises
/// `posix-rename@openssh.com` or not, so it is known only after asking (a
/// connection reports what it learned, see `SftpProvider`). Google Drive
/// replaces a file by uploading a revision of it, so the file is there
/// throughout. WebDAV's replace sets the old file aside, because RFC 4918
/// section 9.9.3 has a MOVE with `Overwrite: T` DELETE the destination before
/// it moves and a move that then failed would leave no file; the name is
/// empty between its two moves, so the property is not there. Every other
/// provider either says no in its `supports_atomic_replace` (it sets the old
/// item aside, its move over a file is not one documented step, or it has no
/// replace) or answers `true` only in the sense of "no known obstacle",
/// which is not an established capability: `Unsupported` for WebDAV and all
/// of them.
pub fn atomic_replace_baseline(provider_type: ProviderType) -> Capability {
    match provider_type {
        ProviderType::Sftp => Capability::SupportedAfterProbe,
        ProviderType::GoogleDrive => Capability::Supported,
        _ => Capability::Unsupported,
    }
}

impl TransferCapabilities {
    pub fn from_provider_hints(
        provider_type: ProviderType,
        hints: &TransferOptimizationHints,
        supports_server_side_copy: bool,
    ) -> Self {
        let mut caps = Self {
            resume_download: Capability::from_bool(hints.supports_resume_download),
            resume_upload: Capability::from_bool(hints.supports_resume_upload),
            multipart_upload: Capability::from_bool(hints.supports_multipart),
            server_checksum: Capability::from_bool(hints.supports_server_checksum),
            server_side_copy: Capability::from_bool(supports_server_side_copy),
            atomic_rename: atomic_replace_baseline(provider_type),
            preferred_chunk_size: (hints.multipart_part_size > 0)
                .then_some(hints.multipart_part_size),
            preferred_download_segments: Some(download_segments_preference_for(provider_type)),
            max_chunk_slots: Some(hints.multipart_max_parallel.max(1) as u16),
            // 0 = unset: the profile falls back to the chunk size (preserving
            // pre-fix behaviour). A provider that advertises multipart with a
            // very high threshold can opt out of fan-out without lying about
            // `supports_multipart` (the filen-s3 CreateMultipartUpload hazard).
            multipart_threshold: hints.multipart_threshold,
            max_multipart_parts: hints.multipart_max_parts,
            multipart_delta_part_max: hints.multipart_delta_part_max,
            ..Self::default()
        };

        match provider_type {
            ProviderType::Ftp | ProviderType::Ftps => {
                caps.file_parallel = Capability::Supported;
                caps.session_pool = Capability::Supported;
                caps.max_file_slots = Some(8);
                caps.max_checker_slots = Some(4);
            }
            ProviderType::S3
            | ProviderType::Azure
            | ProviderType::Swift
            | ProviderType::Backblaze => {
                // Backblaze B2 is S3-class object storage: its
                // `b2_download_file_by_name` endpoint honours `Range` natively
                // (HTTP 206), so concurrent range download needs no per-session
                // probe. Treat it like the other object stores rather than the
                // probe-gated WebDAV family.
                caps.strict_concurrent_range_download =
                    Capability::from_bool(hints.supports_range_download);
                caps.max_file_slots = Some(1);
                caps.max_checker_slots = Some(8);
            }
            ProviderType::WebDav | ProviderType::Koofr => {
                caps.strict_concurrent_range_download = if hints.supports_range_download {
                    Capability::SupportedAfterProbe
                } else {
                    Capability::Unsupported
                };
                caps.max_file_slots = Some(1);
                caps.max_checker_slots = Some(4);
            }
            // SCP shares this row: its pool and ranged reads come with the
            // executor kind, like SFTP's (`StorageProvider::transfer_capabilities`).
            ProviderType::Sftp | ProviderType::Scp => {
                // SFTP has range primitives, but until the shared SFTP pool
                // lands, provider-generic GUI transfers are a single lease.
                caps.session_pool = Capability::Unsupported;
                caps.strict_concurrent_range_download = Capability::Unsupported;
                caps.max_file_slots = Some(1);
                caps.max_checker_slots = Some(4);
            }
            ProviderType::GoogleDrive
            | ProviderType::GooglePhotos
            | ProviderType::Dropbox
            | ProviderType::OneDrive
            | ProviderType::Box
            | ProviderType::PCloud
            | ProviderType::ZohoWorkdrive
            | ProviderType::FourShared
            | ProviderType::YandexDisk
            | ProviderType::KDrive
            | ProviderType::Jottacloud
            | ProviderType::DrimeCloud
            | ProviderType::FileLu
            | ProviderType::OpenDrive
            // Dosya: 600 requests a minute per key, 429 with Retry-After.
            | ProviderType::Dosya
            // Filen gateway/ingest: KE-E3 maps 429/503 + Retry-After into typed
            // congestion (DAG-P1-05D).
            | ProviderType::Filen => {
                caps.rate_limited_api = Capability::Supported;
                caps.max_file_slots = Some(1);
                caps.max_checker_slots = Some(4);
            }
            ProviderType::GitHub | ProviderType::GitLab => {
                caps.rate_limited_api = Capability::Supported;
                caps.max_file_slots = Some(1);
                caps.max_checker_slots = Some(2);
            }
            ProviderType::AeroCloud
            | ProviderType::Mega
            | ProviderType::Proton
            | ProviderType::Internxt
            | ProviderType::Immich
            | ProviderType::Twake
            | ProviderType::ImageKit
            | ProviderType::Uploadcare
            | ProviderType::Cloudinary
            // Synthetic local mount; never enters the transfer DAG. Keep the
            // conservative no-special-capabilities default.
            | ProviderType::AeroVaultMount
            // AeroShare peer drive: local replica reads, hint defaults apply.
            | ProviderType::Peer
            // MTP/WPD portable device: whole-file only; MtpProvider overrides
            // transfer_capabilities() with an explicit honest set.
            | ProviderType::Mtp
            // Local directory: DirectoryProvider overrides
            // transfer_capabilities() with the same honest whole-file set.
            | ProviderType::Local => {}
        }

        if !caps.multipart_upload.is_available() {
            caps.max_chunk_slots = caps.max_chunk_slots.map(|slots| slots.min(1));
        }

        caps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_provider_defaults_to_single_file_lease() {
        let caps = TransferCapabilities::from_provider_hints(
            ProviderType::Sftp,
            &TransferOptimizationHints {
                supports_range_download: true,
                ..TransferOptimizationHints::default()
            },
            false,
        );

        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.session_pool, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
        assert_eq!(
            caps.strict_concurrent_range_download,
            Capability::Unsupported
        );
    }

    #[test]
    fn ftp_advertises_the_existing_pool_without_overclaiming_range() {
        let caps = TransferCapabilities::from_provider_hints(
            ProviderType::Ftp,
            &TransferOptimizationHints {
                supports_resume_download: true,
                supports_resume_upload: true,
                supports_range_download: true,
                ..TransferOptimizationHints::default()
            },
            false,
        );

        assert_eq!(caps.file_parallel, Capability::Supported);
        assert_eq!(caps.session_pool, Capability::Supported);
        assert_eq!(caps.max_file_slots, Some(8));
        assert_eq!(
            caps.strict_concurrent_range_download,
            Capability::Unsupported
        );
    }

    #[test]
    fn webdav_range_is_probe_gated() {
        let caps = TransferCapabilities::from_provider_hints(
            ProviderType::WebDav,
            &TransferOptimizationHints {
                supports_range_download: true,
                ..TransferOptimizationHints::default()
            },
            false,
        );

        assert_eq!(
            caps.strict_concurrent_range_download,
            Capability::SupportedAfterProbe
        );
    }

    #[test]
    fn backblaze_range_is_supported_not_probe_gated() {
        // B2 is S3-class object storage: its download endpoint honours Range
        // natively, so concurrent range download is `Supported` (no per-session
        // probe), unlike the WebDAV family.
        let caps = TransferCapabilities::from_provider_hints(
            ProviderType::Backblaze,
            &TransferOptimizationHints {
                supports_range_download: true,
                ..TransferOptimizationHints::default()
            },
            false,
        );

        assert_eq!(caps.strict_concurrent_range_download, Capability::Supported);
        assert_eq!(caps.max_checker_slots, Some(8));
    }

    #[test]
    fn backblaze_range_off_when_hint_unset() {
        let caps = TransferCapabilities::from_provider_hints(
            ProviderType::Backblaze,
            &TransferOptimizationHints::default(),
            false,
        );

        assert_eq!(
            caps.strict_concurrent_range_download,
            Capability::Unsupported
        );
    }

    /// #1081 row 14: `atomic_rename` was `Unsupported` for every provider,
    /// SFTP included. SFTP's answer is the server's own
    /// (`posix-rename@openssh.com`), so without a connection it is known only
    /// after asking; Google Drive replaces a file by uploading a revision of
    /// it; for the rest it is not established, WebDAV included, whose
    /// replace sets the old file aside because a MOVE with `Overwrite: T`
    /// deletes the destination before it moves.
    #[test]
    fn atomic_rename_is_declared_where_a_provider_established_it() {
        let atomic_rename = |provider_type| {
            TransferCapabilities::from_provider_hints(
                provider_type,
                &TransferOptimizationHints::default(),
                false,
            )
            .atomic_rename
        };
        assert_eq!(
            atomic_rename(ProviderType::Sftp),
            Capability::SupportedAfterProbe
        );
        assert_eq!(
            atomic_rename(ProviderType::GoogleDrive),
            Capability::Supported
        );
        for provider_type in [
            ProviderType::WebDav,
            ProviderType::Ftp,
            ProviderType::Ftps,
            ProviderType::S3,
            ProviderType::Mega,
            ProviderType::Dropbox,
            ProviderType::Local,
        ] {
            assert_eq!(
                atomic_rename(provider_type),
                Capability::Unsupported,
                "{provider_type:?}"
            );
        }
    }
}
