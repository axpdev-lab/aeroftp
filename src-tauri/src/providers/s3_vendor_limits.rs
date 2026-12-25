//! Per-vendor S3 limits that differ from the S3 specification, looked up by
//! endpoint host.
//!
//! One row per vendor. Every sizing and capability decision that depends on
//! the vendor (multipart cutoff, part size, part count, largest request body,
//! server-side copy, presigned links) reads [`S3VendorLimits::for_endpoint`],
//! and the DAG reads the same values through the transfer hints, so a new
//! vendor quirk is one new row here instead of a new branch in each helper.
//!
//! Hosts match on a domain boundary, never as a substring, and the match runs
//! on the endpoint itself, so a profile saved from the "Custom S3" form gets
//! the same limits as the preset.

const MIB: usize = 1024 * 1024;

/// What one S3 vendor allows, where it differs from the specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct S3VendorLimits {
    /// Short vendor name, for logs and tests; `"default"` for any other host.
    pub vendor: &'static str,
    /// Most parts one multipart upload may carry.
    pub max_parts: u64,
    /// Largest request body the app sends, a single PUT or one part, when the
    /// vendor accepts less than the specification's 5 GiB.
    pub max_request_body: Option<u64>,
    /// File size from which an upload goes multipart, when the vendor needs a
    /// cutoff other than the global one.
    pub multipart_threshold: Option<usize>,
    /// Part size when the vendor needs one other than the global default.
    pub part_size: Option<usize>,
    /// Whether the vendor implements multipart upload at all.
    pub multipart: bool,
    /// Whether CopyObject and UploadPartCopy exist.
    pub server_copy: bool,
    /// Whether a presigned (SigV4 query string) URL is safe to hand out. It
    /// is not when the access key id is itself a secret.
    pub presigned_urls: bool,
    /// Whether the access key id is a secret (Telnyx: the account API key),
    /// so it is redacted from every message built from a server reply.
    pub access_key_is_secret: bool,
}

/// The S3 specification: 10000 parts, 5 GiB per request, every operation.
pub(crate) const S3_SPEC_LIMITS: S3VendorLimits = S3VendorLimits {
    vendor: "default",
    max_parts: 10_000,
    max_request_body: None,
    multipart_threshold: None,
    part_size: None,
    multipart: true,
    server_copy: true,
    presigned_urls: true,
    access_key_is_secret: false,
};

/// Fastly Object Storage ends any upload request that runs past 120 s with a
/// 408. A 200 MiB single PUT needs 13 Mbit/s sustained to make it, so Fastly
/// gets a lower cutoff (16 MiB needs about 1.1 Mbit/s) and smaller parts
/// (8 MiB needs about 0.6 Mbit/s).
pub(crate) const FASTLY_LIMITS: S3VendorLimits = S3VendorLimits {
    vendor: "fastly",
    multipart_threshold: Some(16 * MIB),
    part_size: Some(8 * MIB),
    ..S3_SPEC_LIMITS
};

/// Scaleway Object Storage: "Number of parts per upload: 1 to 1,000".
const SCALEWAY_LIMITS: S3VendorLimits = S3VendorLimits {
    vendor: "scaleway",
    max_parts: 1_000,
    ..S3_SPEC_LIMITS
};

/// Dosya's gateway refuses a request body over about 100 MB, a single PUT or
/// one part alike, and says the ceiling is approximate and untested. The app
/// stays under it with 95 MiB (99.6 MB) and goes multipart from 64 MiB in
/// 16 MiB parts, the values the vendor's own rclone page uses. Its docs name
/// no presigned URLs, so no share link is offered, as the preset's
/// `shareLink: false` in registry.ts says, until a live probe shows the
/// gateway takes query-string signatures.
const DOSYA_LIMITS: S3VendorLimits = S3VendorLimits {
    vendor: "dosya",
    max_request_body: Some(95 * MIB as u64),
    multipart_threshold: Some(64 * MIB),
    part_size: Some(16 * MIB),
    presigned_urls: false,
    ..S3_SPEC_LIMITS
};

/// Telnyx Cloud Storage has no CopyObject or UploadPartCopy in any region,
/// and its access key id is the account API key, so a presigned URL, which
/// carries the access key id in its query string, would publish it.
const TELNYX_LIMITS: S3VendorLimits = S3VendorLimits {
    vendor: "telnyx",
    server_copy: false,
    presigned_urls: false,
    access_key_is_secret: true,
    ..S3_SPEC_LIMITS
};

/// Telnyx eu-central-1 also has no multipart upload, so every upload is one
/// PUT, which Telnyx caps at "5 GB" without saying which unit: the app takes
/// the smaller reading.
const TELNYX_EU_LIMITS: S3VendorLimits = S3VendorLimits {
    vendor: "telnyx-eu",
    multipart: false,
    max_request_body: Some(5_000_000_000),
    ..TELNYX_LIMITS
};

/// Altare U3 answers CopyObject with 501 NotImplemented (Tier 0, 2026-12-20).
const ALTARE_LIMITS: S3VendorLimits = S3VendorLimits {
    vendor: "altare",
    server_copy: false,
    ..S3_SPEC_LIMITS
};

/// The lowercase host of `endpoint`, a URL or a bare host, without the
/// trailing dot of a fully qualified name (`host.` resolves to `host`, so it
/// must find the same row, as `bridge_shared` maps it to the same preset).
pub(crate) fn endpoint_host(endpoint: &str) -> Option<String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return None;
    }
    let with_scheme = if endpoint.contains("://") {
        endpoint.to_string()
    } else {
        format!("https://{endpoint}")
    };
    url::Url::parse(&with_scheme).ok().and_then(|url| {
        url.host_str()
            .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
    })
}

/// `host` is `domain` or a subdomain of it.
fn on_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|front| front.ends_with('.'))
}

/// `host` has at least one label in front of `domain` (a regional or bucket
/// host), never the bare apex.
fn under_domain(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|front| front.len() > 1 && front.ends_with('.'))
}

/// Telnyx eu-central-1, with or without a bucket label in front.
fn is_telnyx_eu_host(host: &str) -> bool {
    host == "eu-central-1.telnyxcloudstorage.com"
        || host.ends_with(".eu-central-1.telnyxcloudstorage.com")
}

impl S3VendorLimits {
    /// The limits of the vendor behind `endpoint`; the specification for any
    /// host no row names, and for a profile with no endpoint (AWS).
    pub(crate) fn for_endpoint(endpoint: Option<&str>) -> Self {
        let Some(host) = endpoint.and_then(endpoint_host) else {
            return S3_SPEC_LIMITS;
        };
        if under_domain(&host, "object.fastlystorage.app") {
            FASTLY_LIMITS
        } else if on_domain(&host, "scw.cloud") {
            SCALEWAY_LIMITS
        } else if on_domain(&host, "dosya.dev") {
            DOSYA_LIMITS
        } else if is_telnyx_eu_host(&host) {
            TELNYX_EU_LIMITS
        } else if on_domain(&host, "telnyxcloudstorage.com") {
            TELNYX_LIMITS
        } else if on_domain(&host, "altare.global") {
            ALTARE_LIMITS
        } else {
            S3_SPEC_LIMITS
        }
    }

    /// The part size to use given the configured `base` (an override or the
    /// default): never above the vendor's largest request body.
    pub(crate) fn clamp_part_size(&self, base: usize) -> usize {
        match self.max_request_body {
            Some(max) => base.min(usize::try_from(max).unwrap_or(usize::MAX)),
            None => base,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vendor(endpoint: &str) -> &'static str {
        S3VendorLimits::for_endpoint(Some(endpoint)).vendor
    }

    #[test]
    fn each_vendor_host_finds_its_row_with_any_scheme_case_or_path() {
        let cases = [
            ("https://us-east.object.fastlystorage.app", "fastly"),
            ("https://s3.fr-par.scw.cloud", "scaleway"),
            ("S3.NL-AMS.SCW.CLOUD", "scaleway"),
            ("https://bucket.s3.it-mil.scw.cloud/key", "scaleway"),
            ("https://api.dosya.dev/s3", "dosya"),
            ("https://us-central-1.telnyxcloudstorage.com", "telnyx"),
            // The bare domain too, as `s3-host-map.json` maps it.
            ("https://telnyxcloudstorage.com", "telnyx"),
            ("https://bucket.us-west-1.telnyxcloudstorage.com", "telnyx"),
            ("https://eu-central-1.telnyxcloudstorage.com", "telnyx-eu"),
            (
                "https://bucket.eu-central-1.telnyxcloudstorage.com",
                "telnyx-eu",
            ),
            ("https://u3.altare.global", "altare"),
            ("u3.altare.global:443", "altare"),
            // A fully qualified name with its trailing dot is the same host.
            ("https://us-central-1.telnyxcloudstorage.com.", "telnyx"),
            (
                "https://eu-central-1.telnyxcloudstorage.com./b",
                "telnyx-eu",
            ),
            ("https://s3.fr-par.scw.cloud.", "scaleway"),
            ("api.dosya.dev.", "dosya"),
        ];
        for (endpoint, expected) in cases {
            assert_eq!(vendor(endpoint), expected, "{endpoint}");
        }
    }

    #[test]
    fn lookalike_hosts_and_other_vendors_get_the_specification() {
        for endpoint in [
            "https://object.fastlystorage.app",
            "https://notscw.cloud",
            "https://s3.fr-par.scw.cloud.example.com",
            "https://api.dosya.dev.example",
            "https://notdosya.dev",
            "https://telnyxcloudstorage.com.evil.net",
            "https://eu-central-1.telnyxcloudstorage.com.evil.net",
            "https://nottelnyxcloudstorage.com",
            "https://u3.altare.global.example",
            "https://notaltare.global",
            "https://s3.amazonaws.com",
            "https://t3.storage.dev",
            "",
            "not a url at all",
        ] {
            assert_eq!(vendor(endpoint), "default", "{endpoint}");
        }
        assert_eq!(S3VendorLimits::for_endpoint(None), S3_SPEC_LIMITS);
    }

    #[test]
    fn the_rows_carry_the_vendor_facts() {
        let scaleway = S3VendorLimits::for_endpoint(Some("https://s3.pl-waw.scw.cloud"));
        assert_eq!(scaleway.max_parts, 1_000);

        let dosya = S3VendorLimits::for_endpoint(Some("https://api.dosya.dev/s3"));
        let ceiling = dosya.max_request_body.unwrap();
        assert!(ceiling < 100_000_000, "under the gateway's 100 MB ceiling");
        assert!(dosya.multipart_threshold.unwrap() as u64 <= ceiling);
        assert!(dosya.part_size.unwrap() as u64 <= ceiling);
        // No share link where the vendor names no presigned URL, as in the
        // frontend preset (`shareLink: false`).
        assert!(!dosya.presigned_urls);

        let telnyx = S3VendorLimits::for_endpoint(Some("https://us-east-1.telnyxcloudstorage.com"));
        assert!(!telnyx.server_copy && !telnyx.presigned_urls && telnyx.multipart);
        assert!(telnyx.access_key_is_secret);
        let telnyx_eu =
            S3VendorLimits::for_endpoint(Some("https://eu-central-1.telnyxcloudstorage.com"));
        assert!(!telnyx_eu.server_copy && !telnyx_eu.presigned_urls && !telnyx_eu.multipart);
        assert!(telnyx_eu.access_key_is_secret);
        const { assert!(!S3_SPEC_LIMITS.access_key_is_secret) };

        let altare = S3VendorLimits::for_endpoint(Some("https://u3.altare.global"));
        assert!(!altare.server_copy && altare.presigned_urls && altare.multipart);
        assert!(!altare.access_key_is_secret);

        const { assert!(S3_SPEC_LIMITS.server_copy && S3_SPEC_LIMITS.multipart) };
    }

    #[test]
    fn a_part_size_override_never_passes_the_request_body_ceiling() {
        let dosya = S3VendorLimits::for_endpoint(Some("https://api.dosya.dev/s3"));
        assert_eq!(dosya.clamp_part_size(512 * MIB), 95 * MIB);
        assert_eq!(dosya.clamp_part_size(16 * MIB), 16 * MIB);
        assert_eq!(S3_SPEC_LIMITS.clamp_part_size(512 * MIB), 512 * MIB);
    }
}
