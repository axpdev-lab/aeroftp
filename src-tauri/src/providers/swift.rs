//! OpenStack Swift provider (Blomp, OVH, Rackspace)
//!
//! Keystone v2 / TempAuth v1 authentication + Swift Object Store REST API.
//! Version detection is self-healing: if the detected flow fails, the other is
//! attempted before surfacing an error (see `authenticate`).
//!
//! Blomp-specific behaviour (black-box verified against a live account,
//! 2026-07-28):
//!   - Auth is Keystone v2 with `tenantName = "storage"`; the object-store
//!     endpoint resolves to `http://swiftproxy.acs.ai.net:8080` (cleartext
//!     HTTP on 8080 — HTTPS is not offered on that port). The catalog is
//!     still trusted because Keystone itself is reached over HTTPS.
//!   - The account (container-list) operation `GET {storage_url}?format=json`
//!     is **forbidden at the proxy** — HTTP 403 for every request and every
//!     User-Agent, not a spurious/transient failure. This is what made Blomp
//!     look "broken" (rclone hits the same wall).
//!   - A single per-account container DOES exist and is fully usable
//!     (list/upload/download/rename/delete); its name is the login username
//!     (email). `discover_container` therefore falls back to the username
//!     container when the account listing is denied.
//!   - Single container per account (creating a second returns 403); large
//!     files use SLO segments under `.file-segments/`.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use log::{debug, info, warn};
use reqwest::{Client, Method, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::time::{Duration, Instant};

use super::{
    http_retry::{send_with_retry_replayable, HttpRetryConfig},
    ProviderError, ProviderType, RemoteEntry, StorageInfo, StorageProvider,
};

/// Per-request timeout for the (tiny) auth exchanges. The shared client keeps a
/// long read timeout for large object bodies; auth responses are small, so cap
/// them separately so an accepting-but-stalling endpoint cannot hang a connect
/// for the full body timeout.
const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// ─── Configuration ─────────────────────────────────────────────────

/// OpenStack Swift configuration (extracted from ProviderConfig)
pub struct SwiftConfig {
    pub auth_url: String,
    pub username: String,
    pub password: SecretString,
    pub verify_cert: bool,
    /// Per-profile opt-in to a cleartext object-store endpoint.
    ///
    /// Swift lets the catalog point object storage at a different host AND a
    /// different scheme, and some deployments (Blomp publishes
    /// `http://swiftproxy.acs.ai.net:8080`) offer no TLS there at all. That is a
    /// real deployment, and it is not a reason to let every Swift account
    /// downgrade in silence: the storage endpoint carries `X-Auth-Token`, which
    /// is a bearer credential for the whole account. So the guard fails closed
    /// and the user opts in on the one profile that needs it, exactly as
    /// `verify_cert` already works on this same struct.
    pub allow_cleartext_storage_endpoint: bool,
    /// Per-profile opt-in to signing in over plain HTTP.
    ///
    /// Its own option and not the storage one: a profile that accepted files
    /// and a token in clear never accepted its password in clear, and the
    /// Blomp preset turns the storage option on by itself.
    pub allow_cleartext_auth: bool,
}

/// The saved option that accepts a plain-HTTP sign-in. Its name in a refusal
/// is how AeroCloud and the app recognize one.
pub const CLEARTEXT_AUTH_OPTION: &str = "allowCleartextAuth";

/// How the refusal of an unaccepted plain-HTTP sign-in begins.
pub(crate) const CLEARTEXT_SIGN_IN_REFUSAL: &str = "The Swift sign-in address ";

/// Presets whose object store genuinely offers no HTTPS, verified against the
/// live service rather than assumed. Keep this list to deployments someone has
/// actually connected to: it is a statement of fact about a service, and every
/// entry costs the confidentiality of that provider's traffic.
fn preset_publishes_cleartext_storage(provider_id: &str) -> bool {
    matches!(provider_id, "blomp")
}

/// Whether the configured auth host is the preset's own server. A profile can
/// name the Blomp preset and point at another Keystone (an imported file sets
/// both, #1506 Requested 198); that one gets no cleartext exemption. The host
/// compared is the one the user configured, never the catalog's answer.
fn preset_owns_auth_host(provider_id: &str, host: &str) -> bool {
    let own = crate::connection_manifest::preset(provider_id)
        .and_then(|preset| preset.defaults.get("server"))
        .and_then(|server| server.as_str())
        .and_then(crate::util::endpoint::endpoint_host);
    own.is_some() && own == crate::util::endpoint::endpoint_host(host)
}

impl SwiftConfig {
    pub fn from_provider_config(config: &super::ProviderConfig) -> Result<Self, ProviderError> {
        // A URL scheme is case-insensitive (RFC 3986), and "http" alone can be the
        // start of a schemeless host name.
        let host = config.host.trim();
        let has_scheme = |name: &str| {
            host.split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(name))
        };
        // Plain HTTP sends the password in clear, so only its exact spelling is
        // taken: a typing slip must not turn into a cleartext login.
        if has_scheme("http") && !config.host.starts_with("http://") {
            return Err(ProviderError::InvalidConfig(
                "The Swift auth URL uses unencrypted HTTP. Use https://, or write it as http:// in lowercase with no leading space to connect without encryption."
                    .to_string(),
            ));
        }
        let auth_url = if has_scheme("http") || has_scheme("https") {
            host.to_string()
        } else {
            format!("https://{host}")
        };
        Ok(Self {
            auth_url,
            username: config.username.clone().unwrap_or_default(),
            password: SecretString::from(config.password.clone().unwrap_or_default()),
            verify_cert: config
                .extra
                .get("verify_cert")
                .map(|v| v != "false")
                .unwrap_or(true),
            // Two ways in, and the preset is the one that matters in practice.
            //
            // A per-profile flag covers the private OpenStack deployments whose
            // catalog publishes cleartext object storage. But a Blomp profile is
            // not expressing a preference: its object store has no TLS on 8080
            // as a fact about the service, so the preset declares it and every
            // Blomp profile keeps working, including the ones saved before this
            // build, and including the CLI, MCP, benchmark and AeroCloud paths
            // that never see the GUI form.
            //
            // This keys on the preset the USER picked, not on the hostname the
            // catalog returned. Trusting a returned hostname would let the thing
            // being validated choose its own exemption; the preset cannot.
            allow_cleartext_storage_endpoint: config
                .extra
                .get("allow_cleartext_storage_endpoint")
                .is_some_and(|v| v == "true")
                || config
                    .extra
                    .get("provider_id")
                    .map(String::as_str)
                    .is_some_and(|id| {
                        preset_publishes_cleartext_storage(id)
                            && preset_owns_auth_host(id, &config.host)
                    }),
            // No preset signs in over plain HTTP, so only the profile says it.
            allow_cleartext_auth: config
                .extra
                .get("allow_cleartext_auth")
                .is_some_and(|v| v == "true"),
        })
    }
}

// ─── Internal types ────────────────────────────────────────────────

/// Detected auth version
#[derive(Debug)]
enum AuthVersion {
    V1, // TempAuth
    V2, // Keystone v2
}

/// Auth state (works for both v1 and v2)
struct SwiftAuth {
    token: SecretString,
    storage_url: String,
    obtained_at: Instant,
}

/// A container or object name as a URL path segment: UTF-8, percent-encoded,
/// with `/` kept as the separator it is inside an object name.
fn encode_swift_name(name: &str) -> String {
    urlencoding::encode(name).replace("%2F", "/")
}

impl SwiftAuth {
    fn is_valid(&self) -> bool {
        self.obtained_at.elapsed() < Duration::from_secs(23 * 3600)
    }
}

#[derive(Debug, Deserialize)]
struct ContainerEntry {
    name: String,
    #[allow(dead_code)]
    count: u64,
    #[allow(dead_code)]
    bytes: u64,
}

#[derive(Debug, Deserialize)]
struct ObjectEntry {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    bytes: Option<u64>,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    #[serde(default)]
    subdir: Option<String>,
}

#[derive(serde::Serialize)]
struct SloSegment {
    path: String,
    etag: String,
    size_bytes: u64,
}

/// Compute MD5 hex digest for a byte slice
fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    let hash = Md5::digest(data);
    format!("{:x}", hash)
}

// ─── Provider ──────────────────────────────────────────────────────

pub struct SwiftProvider {
    config: SwiftConfig,
    client: Client,
    auth: Option<SwiftAuth>,
    /// The tokens and storage URLs of the logins this session renewed: a remote
    /// name can still repeat one, so they stay out of what is shown.
    retired: Vec<(SecretString, String)>,
    container: String,
    current_path: String,
    connected: bool,
}

/// The error of a server-side copy answered with a failure `status`.
fn copy_status_error(status: StatusCode) -> ProviderError {
    ProviderError::ServerError(format!("Server copy failed: HTTP {status}"))
}

impl SwiftProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: SwiftConfig) -> Self {
        let client = Client::builder()
            .user_agent(crate::providers::AEROFTP_USER_AGENT)
            .connect_timeout(crate::providers::http_limits::limit(Duration::from_secs(
                30,
            )))
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ))
            // Swift requests carry the non-standard X-Auth-Token header.
            // reqwest strips a few standard credentials on cross-origin
            // redirects, but cannot know this provider-specific header is a
            // secret. Refuse redirects rather than forwarding the token.
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(!config.verify_cert)
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            config,
            client,
            auth: None,
            retired: Vec::new(),
            container: String::new(),
            current_path: "/".to_string(),
            connected: false,
        }
    }

    // ─── Auth ──────────────────────────────────────────────────

    /// Swift deliberately permits Identity and Object Storage to use different
    /// hosts *and* schemes, so plain same-origin with `auth_url` is not a valid
    /// requirement. Blomp is the concrete production case: Keystone is
    /// `https://authenticate.blomp.com` while the object-store publicURL is
    /// `http://swiftproxy.acs.ai.net:8080/...` (no TLS on that port).
    ///
    /// The TLS-authenticated Keystone/TempAuth response that *named* this
    /// endpoint establishes that the endpoint is AUTHENTIC. It does not make the
    /// connection to it CONFIDENTIAL, and those are different questions: an
    /// authentic endpoint reached over cleartext still hands `X-Auth-Token` and
    /// every object byte to any passive observer on the path. So a downgrade
    /// from an HTTPS auth session fails closed, and the deployments that really
    /// do publish cleartext object storage opt in per profile.
    ///
    /// Every token-bearing request stays bound to this origin through
    /// `validate_request_target`, and authenticated redirects are refused.
    ///
    /// The consent to sign in over plain HTTP covers the storage too: it was
    /// asked for the password, the token and the files. A sign-in on this
    /// machine asked for nothing, so it covers only storage on this machine.
    fn validate_storage_endpoint(&self, candidate: &str) -> Result<String, ProviderError> {
        let auth = reqwest::Url::parse(&self.config.auth_url).map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Invalid Swift auth URL: {e}"))
        })?;
        let endpoint = reqwest::Url::parse(candidate).map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Invalid Swift storage URL: {e}"))
        })?;
        if !matches!(endpoint.scheme(), "http" | "https") || endpoint.host_str().is_none() {
            return Err(ProviderError::AuthenticationFailed(
                "Swift storage endpoint must be an absolute HTTP(S) URL".into(),
            ));
        }
        if !endpoint.username().is_empty() || endpoint.password().is_some() {
            return Err(ProviderError::AuthenticationFailed(
                "Swift storage endpoint must not contain URL credentials".into(),
            ));
        }
        let cleartext = endpoint.scheme() != "https"
            && (auth.scheme() == "https"
                || crate::profile_export::endpoint_needs_cleartext_consent(Some(candidate)));
        if cleartext {
            let accepted_at_sign_in =
                self.config.allow_cleartext_auth && self.signs_in_over_cleartext();
            if !self.config.allow_cleartext_storage_endpoint && !accepted_at_sign_in {
                // The switch now has a home, so the message names it. It stays
                // useful for the profiles that never see the form: the CLI, MCP
                // and AeroCloud carry the same key, which is why both are named
                // rather than only the checkbox.
                return Err(ProviderError::AuthenticationFailed(format!(
                    "This Swift catalog serves object storage from {} over plain HTTP. \
                     The access token and every file \
                     would cross the network unencrypted, so the connection was refused. \
                     Accept it for this deployment with the cleartext object store option \
                     in the connection form, or set allow_cleartext_storage_endpoint on \
                     the profile.",
                    endpoint.host_str().unwrap_or("?")
                )));
            }
            warn!(
                "[SWIFT] object-store endpoint {} is CLEARTEXT HTTP: token and payload are \
                 unencrypted (opted in on this profile)",
                endpoint.host_str().unwrap_or("?")
            );
        }
        Ok(candidate.trim_end_matches('/').to_string())
    }

    /// Whether signing in sends the password over plain HTTP to another machine.
    fn signs_in_over_cleartext(&self) -> bool {
        crate::profile_export::endpoint_needs_cleartext_consent(Some(&self.config.auth_url))
    }

    /// Refuses a sign-in that would send the password in clear, unless the
    /// profile accepts it for its server.
    fn check_cleartext_sign_in(&self) -> Result<(), ProviderError> {
        if !self.signs_in_over_cleartext() {
            return Ok(());
        }
        let host = crate::profile_export::endpoint_authority(&self.config.auth_url);
        if !self.config.allow_cleartext_auth {
            // The safe way first, then every way to accept it: the profiles
            // that never see a form (CLI, MCP, reconnects) end here too. What
            // is at stake comes last, as some surfaces cut a message at 200
            // characters.
            return Err(ProviderError::InvalidConfig(format!(
                "{CLEARTEXT_SIGN_IN_REFUSAL}{host} uses plain HTTP. Use https://, or accept it \
                 with `aeroftp-cli profile-accept-cleartext` or in the connection form \
                 ({CLEARTEXT_AUTH_OPTION}). Nothing was sent: the password, the access token and \
                 every file would cross the network unencrypted."
            )));
        }
        warn!(
            "[SWIFT] sign-in address {host} is CLEARTEXT HTTP: password, token and payload are \
             unencrypted (accepted on this profile)"
        );
        Ok(())
    }

    /// Every token-bearing request must stay on the origin selected by the
    /// authenticated storage endpoint. This also re-runs after a 401 refresh,
    /// because a refreshed catalog is allowed to move the endpoint.
    fn validate_request_target(&self, raw_target: &str) -> Result<(), ProviderError> {
        let storage = reqwest::Url::parse(self.storage_url()?).map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Invalid Swift storage URL: {e}"))
        })?;
        let target = reqwest::Url::parse(raw_target)
            .map_err(|e| ProviderError::InvalidPath(format!("Invalid Swift request URL: {e}")))?;
        let same_origin = storage.scheme() == target.scheme()
            && storage.host_str() == target.host_str()
            && storage.port_or_known_default() == target.port_or_known_default();
        if !same_origin {
            return Err(ProviderError::AuthenticationFailed(
                "Refusing to send X-Auth-Token outside the authenticated Swift storage origin"
                    .into(),
            ));
        }
        // An object name with a `.` or `..` segment is addressed by a URL
        // the parser rewrites: the request would reach another object.
        super::s3::refuse_rewritten_path(raw_target, &target)
    }

    /// Authenticate against OpenStack Swift.
    /// Auto-detects auth version by probing the endpoint:
    ///   - If root JSON contains "v2.0" → Keystone v2 (POST /v2.0/tokens)
    ///   - Otherwise → TempAuth v1 (GET /auth/v1.0)
    async fn authenticate(&mut self) -> Result<(), ProviderError> {
        // Before the version probe: nothing is sent to an address the profile
        // did not accept. A later sign-in (an expired token) passes here too.
        self.check_cleartext_sign_in()?;
        let base = self.config.auth_url.trim_end_matches('/').to_string();

        // Probe root to detect auth version.
        let version = self.detect_auth_version(&base).await;
        debug!("Swift auth version detected: {:?}", version);

        // Try the detected flow, then self-heal by falling back to the other
        // one. The probe is best-effort (a transient GET failure used to drop
        // us to V1, which then hits a non-existent /auth/v1.0 → 404 and a bogus
        // "credentials" error), so never let a single guess be terminal.
        let (primary, secondary) = match version {
            AuthVersion::V2 => (
                self.auth_keystone_v2(&base).await,
                AuthVersion::V1, // fallback flow to attempt on failure
            ),
            AuthVersion::V1 => (self.auth_tempauth_v1(&base).await, AuthVersion::V2),
        };
        if primary.is_ok() {
            return primary;
        }
        let primary_err = primary.expect_err("primary is Err after is_ok check");
        debug!("Swift primary auth failed; trying fallback flow {secondary:?}");
        let fallback = match secondary {
            AuthVersion::V2 => self.auth_keystone_v2(&base).await,
            AuthVersion::V1 => self.auth_tempauth_v1(&base).await,
        };
        match fallback {
            Ok(()) => Ok(()),
            Err(fallback_err) => Err(Self::prefer_swift_auth_error(primary_err, fallback_err)),
        }
    }

    /// Choose which of two failed auth flows to surface.
    ///
    /// TempAuth `/auth/v1.0` returns HTTP 404 on Keystone-only deployments
    /// (Blomp). If the probe guessed V1 first, that 404 used to mask the real
    /// Keystone diagnostic ("Invalid credentials", catalog problems, …). Prefer
    /// any non-TempAuth-404 error; only keep the 404 when both sides are 404.
    fn prefer_swift_auth_error(primary: ProviderError, fallback: ProviderError) -> ProviderError {
        let is_tempauth_404 = |e: &ProviderError| match e {
            ProviderError::AuthenticationFailed(msg) => {
                msg.contains("TempAuth failed: HTTP 404")
                    || msg.contains("TempAuth failed: HTTP 404 Not Found")
            }
            _ => false,
        };
        if is_tempauth_404(&primary) && !is_tempauth_404(&fallback) {
            fallback
        } else if is_tempauth_404(&fallback) && !is_tempauth_404(&primary) {
            primary
        } else {
            // Detected-flow error is the better default when both are real.
            primary
        }
    }

    /// Detect auth version from the root version document.
    ///
    /// Keystone endpoints advertise `v2.0` / `v3` in the root JSON (and often
    /// answer HTTP 300 Multiple Choices); legacy TempAuth (Rackspace-style)
    /// does not. On any probe failure we default to Keystone v2 — the modern
    /// norm and what Blomp serves — because `authenticate()` self-heals to
    /// TempAuth v1 if that guess is wrong.
    async fn detect_auth_version(&self, base: &str) -> AuthVersion {
        // Known Blomp/AIN Keystone hosts never speak TempAuth; skip the probe
        // so a transient HTML interstitial cannot push us down the V1 path.
        if let Ok(url) = reqwest::Url::parse(base) {
            if let Some(host) = url.host_str() {
                let host = host.to_ascii_lowercase();
                if host == "authenticate.blomp.com"
                    || host == "authenticate.ain.net"
                    || host.ends_with(".blomp.com")
                {
                    return AuthVersion::V2;
                }
            }
        }

        match self
            .client
            .get(base)
            .timeout(crate::providers::http_limits::limit(AUTH_REQUEST_TIMEOUT))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                debug!(
                    "Swift auth probe: status={} body_len={}",
                    status.as_u16(),
                    text.len()
                );
                if text.contains("v2.0")
                    || text.contains("v3")
                    || text.contains("\"versions\"")
                    || status.as_u16() == 300
                {
                    return AuthVersion::V2;
                }
                if text.is_empty() {
                    // Empty body: do not assume TempAuth (that path 404s on
                    // Keystone and used to poison the user-facing error).
                    return AuthVersion::V2;
                }
                // Reachable root that names neither Keystone version → TempAuth.
                AuthVersion::V1
            }
            Err(e) => {
                debug!("Swift auth probe failed: {e}");
                AuthVersion::V2
            }
        }
    }

    /// TempAuth v1: GET {base}/auth/v1.0 with X-Auth-User + X-Auth-Key
    async fn auth_tempauth_v1(&mut self, base: &str) -> Result<(), ProviderError> {
        let url = format!("{base}/auth/v1.0");
        debug!("Swift TempAuth v1: {}", url);

        let resp = self
            .client
            .get(&url)
            .timeout(crate::providers::http_limits::limit(AUTH_REQUEST_TIMEOUT))
            .header("X-Auth-User", &self.config.username)
            .header("X-Auth-Key", self.config.password.expose_secret())
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("Auth request failed: {e}"))
            })?;

        match resp.status() {
            StatusCode::OK | StatusCode::NO_CONTENT => {
                let token = resp
                    .headers()
                    .get("x-auth-token")
                    .or_else(|| resp.headers().get("x-storage-token"))
                    .ok_or_else(|| {
                        ProviderError::AuthenticationFailed("No X-Auth-Token in response".into())
                    })?
                    .to_str()
                    .map_err(|_| {
                        ProviderError::AuthenticationFailed("Invalid token header encoding".into())
                    })?
                    .to_string();

                let storage_url = resp
                    .headers()
                    .get("x-storage-url")
                    .ok_or_else(|| {
                        ProviderError::AuthenticationFailed("No X-Storage-Url in response".into())
                    })?
                    .to_str()
                    .map_err(|_| {
                        ProviderError::AuthenticationFailed(
                            "Invalid storage URL header encoding".into(),
                        )
                    })?
                    .to_string();
                let storage_url = self.validate_storage_endpoint(&storage_url)?;

                info!("Swift TempAuth OK: storage: {}", storage_url);
                self.retire_auth();
                self.auth = Some(SwiftAuth {
                    token: SecretString::from(token),
                    storage_url,
                    obtained_at: Instant::now(),
                });
                Ok(())
            }
            StatusCode::UNAUTHORIZED => Err(ProviderError::AuthenticationFailed(
                "Invalid credentials".into(),
            )),
            StatusCode::FORBIDDEN => Err(ProviderError::AuthenticationFailed(
                "Account suspended or forbidden".into(),
            )),
            status => Err(ProviderError::AuthenticationFailed(format!(
                "TempAuth failed: HTTP {status}"
            ))),
        }
    }

    /// Keystone v2 tokens URL. `base` is the auth root, but a saved profile
    /// sometimes already ends in `/v2.0` or `/v2.0/tokens`. Appending the
    /// suffix again is a path Keystone answers with 301.
    fn keystone_v2_tokens_url(base: &str) -> String {
        let trimmed = base.trim_end_matches('/');
        if let Some(root) = trimmed.strip_suffix("/v2.0/tokens") {
            format!("{root}/v2.0/tokens")
        } else if let Some(root) = trimmed.strip_suffix("/v2.0") {
            format!("{root}/v2.0/tokens")
        } else {
            format!("{trimmed}/v2.0/tokens")
        }
    }

    /// Resolve a Keystone `Location` against the URL we posted to.
    fn keystone_redirect_target(from: &str, location: &str) -> Option<String> {
        let base = reqwest::Url::parse(from).ok()?;
        let next = base.join(location).ok()?;
        if !matches!(next.scheme(), "http" | "https") {
            return None;
        }
        Some(next.to_string())
    }

    fn urls_match(a: &str, b: &str) -> bool {
        match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        }
    }

    fn same_origin_url(a: &str, b: &str) -> bool {
        let (Ok(a), Ok(b)) = (reqwest::Url::parse(a), reqwest::Url::parse(b)) else {
            return false;
        };
        a.scheme() == b.scheme()
            && a.host_str() == b.host_str()
            && a.port_or_known_default() == b.port_or_known_default()
    }

    /// POST a Keystone token request, bounded like the other auth requests.
    async fn post_keystone_json(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response, ProviderError> {
        self.client
            .post(url)
            .timeout(crate::providers::http_limits::limit(AUTH_REQUEST_TIMEOUT))
            .header("Content-Type", "application/json")
            .json(body)
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("Keystone v2 request failed: {e}"))
            })
    }

    /// POST the tokens body. reqwest's default redirect policy turns a 301
    /// of a POST into a GET and drops the body, so this client refuses
    /// redirects and, when Keystone points at another path on the same
    /// origin (the trailing slash), posts again itself. An off-host 301 is
    /// not a URL we built: one retry of the same POST, then the status stands.
    ///
    /// Returns the last response and the URL it answered.
    async fn post_keystone_v2(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<(reqwest::Response, String), ProviderError> {
        let resp = self.post_keystone_json(url, body).await?;
        if !Self::is_keystone_redirect(resp.status()) {
            return Ok((resp, url.to_string()));
        }
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        match Self::keystone_redirect_target(url, location) {
            Some(next) if !Self::urls_match(url, &next) && Self::same_origin_url(url, &next) => {
                let resp = self.post_keystone_json(&next, body).await?;
                Ok((resp, next))
            }
            _ => Ok((self.post_keystone_json(url, body).await?, url.to_string())),
        }
    }

    fn is_keystone_redirect(status: StatusCode) -> bool {
        matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        )
    }

    /// Where a redirect that was not followed pointed, for the error: the
    /// origin and path of its `Location` resolved against `from`, never the
    /// user, password, query or fragment it may carry.
    fn redirect_origin_and_path(from: &str, location: Option<&str>) -> String {
        let Some(location) = location.filter(|l| !l.trim().is_empty()) else {
            return "no Location header".to_string();
        };
        match reqwest::Url::parse(from).and_then(|base| base.join(location)) {
            Ok(next) if next.has_host() => {
                format!(
                    "Location {}{}",
                    next.origin().ascii_serialization(),
                    next.path()
                )
            }
            _ => "a Location that is not a URL".to_string(),
        }
    }

    /// Keystone v2: POST {base}/v2.0/tokens
    /// Body: {"auth":{"passwordCredentials":{"username":"...","password":"..."}}}
    /// Response: token in access.token.id, storage URL in access.serviceCatalog
    async fn auth_keystone_v2(&mut self, base: &str) -> Result<(), ProviderError> {
        let url = Self::keystone_v2_tokens_url(base);
        debug!("Swift Keystone v2: {}", url);

        // Blomp uses tenantName = "storage" (fixed for all accounts).
        // Other Swift providers may use the username or project name.
        let body = serde_json::json!({
            "auth": {
                "passwordCredentials": {
                    "username": self.config.username,
                    "password": self.config.password.expose_secret()
                },
                "tenantName": "storage"
            }
        });

        let (resp, answered) = self.post_keystone_v2(&url, &body).await?;

        match resp.status() {
            StatusCode::OK => {
                let json: serde_json::Value = resp.json().await.map_http_err(|e| {
                    ProviderError::AuthenticationFailed(format!("Invalid Keystone response: {e}"))
                })?;

                // Extract token
                let token = json["access"]["token"]["id"]
                    .as_str()
                    .ok_or_else(|| {
                        ProviderError::AuthenticationFailed("No token in Keystone response".into())
                    })?
                    .to_string();

                // Extract storage URL from service catalog
                // Try "object-store" first, fall back to any service with a publicURL
                let catalog = json["access"]["serviceCatalog"].as_array();
                let storage_url_str = catalog
                    .and_then(|cat| {
                        // First try object-store
                        cat.iter()
                            .find(|svc| svc["type"].as_str() == Some("object-store"))
                            .or_else(|| {
                                // Log available types for debugging
                                let types: Vec<&str> =
                                    cat.iter().filter_map(|s| s["type"].as_str()).collect();
                                debug!("Keystone catalog types: {:?}", types);
                                // Fall back to first service with a publicURL
                                cat.iter().find(|svc| {
                                    svc["endpoints"]
                                        .as_array()
                                        .and_then(|eps| eps.first())
                                        .and_then(|ep| ep["publicURL"].as_str())
                                        .is_some()
                                })
                            })
                    })
                    .and_then(|svc| svc["endpoints"].as_array())
                    .and_then(|endpoints| endpoints.first())
                    .and_then(|ep| {
                        ep["publicURL"]
                            .as_str()
                            .or_else(|| ep["internalURL"].as_str())
                    })
                    .ok_or_else(|| {
                        // Dump catalog for debugging
                        let cat_debug = catalog
                            .map(|c| {
                                c.iter()
                                    .map(|s| {
                                        format!(
                                            "type={}, endpoints={}",
                                            s["type"].as_str().unwrap_or("?"),
                                            s["endpoints"]
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            })
                            .unwrap_or_else(|| "empty catalog".to_string());
                        warn!("Keystone catalog: {}", cat_debug);
                        ProviderError::AuthenticationFailed(
                            "No storage endpoint in Keystone service catalog".into(),
                        )
                    })?;
                let storage_url = self.validate_storage_endpoint(storage_url_str)?;

                info!("Swift Keystone v2 OK: storage: {}", storage_url);
                self.retire_auth();
                self.auth = Some(SwiftAuth {
                    token: SecretString::from(token),
                    storage_url,
                    obtained_at: Instant::now(),
                });
                Ok(())
            }
            StatusCode::UNAUTHORIZED => Err(ProviderError::AuthenticationFailed(
                "Invalid credentials".into(),
            )),
            StatusCode::FORBIDDEN => Err(ProviderError::AuthenticationFailed(
                "Account suspended or forbidden".into(),
            )),
            // Not followed (see `post_keystone_v2`). Where it pointed says
            // whether an intermittent 301 left the host or named a path.
            status if Self::is_keystone_redirect(status) => {
                let location = resp.headers().get("location").and_then(|v| v.to_str().ok());
                Err(ProviderError::AuthenticationFailed(format!(
                    "Keystone v2 failed: HTTP {status}, redirect not followed ({})",
                    Self::redirect_origin_and_path(&answered, location)
                )))
            }
            status => Err(ProviderError::AuthenticationFailed(format!(
                "Keystone v2 failed: HTTP {status}"
            ))),
        }
    }

    /// Ensure we have a valid token, re-auth if expired
    async fn ensure_auth(&mut self) -> Result<(), ProviderError> {
        if self.auth.as_ref().is_none_or(|a| !a.is_valid()) {
            self.authenticate().await?;
        }
        Ok(())
    }

    fn token(&self) -> Result<&str, ProviderError> {
        self.auth
            .as_ref()
            .map(|a| a.token.expose_secret())
            .ok_or_else(|| ProviderError::AuthenticationFailed("Not authenticated".into()))
    }

    fn storage_url(&self) -> Result<&str, ProviderError> {
        self.auth
            .as_ref()
            .map(|a| a.storage_url.as_str())
            .ok_or_else(|| ProviderError::AuthenticationFailed("Not authenticated".into()))
    }

    // ─── Container discovery ───────────────────────────────────

    /// Discover the working container.
    ///
    /// Standard Swift deployments (OVH, Rackspace, self-hosted) answer the
    /// account listing `GET {storage_url}?format=json` with the list of
    /// containers. Blomp, however, forbids the account-level operation at the
    /// proxy (HTTP 403 for every request and every User-Agent — verified
    /// black-box against a live account) while still serving a single
    /// per-account container named exactly after the login username/email.
    ///
    /// So: try the account listing first; on 403/401 (or an empty account),
    /// fall back to the deterministic Blomp container named `= username`,
    /// confirming it exists with a HEAD before committing.
    async fn discover_container(&mut self) -> Result<String, ProviderError> {
        let url = format!("{}?format=json", self.storage_url()?);
        debug!("Swift container discovery: {}", url);

        let resp = self.swift_request(Method::GET, &url, None, &[]).await?;
        let status = resp.status();

        // Blomp: account listing is forbidden — fall back to the username
        // container. Also cover 401 (some proxies mask it) and 404.
        if matches!(
            status,
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND
        ) {
            debug!("Account listing HTTP {status}; trying username container fallback");
            return self.fallback_username_container().await;
        }

        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Container list failed: HTTP {status}: {}",
                &body[..body.floor_char_boundary(200)]
            )));
        }

        let text = resp
            .text()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("Read body failed: {e}")))?;
        debug!(
            "Container list (HTTP {}): {}",
            status,
            &text[..text.floor_char_boundary(300)]
        );

        let containers: Vec<ContainerEntry> = serde_json::from_str(&text).map_err(|e| {
            ProviderError::ServerError(format!(
                "Invalid container JSON: {e}: body: {}",
                &text[..text.floor_char_boundary(200)]
            ))
        })?;

        match containers.first() {
            Some(c) => {
                info!("Swift using container: {}", c.name);
                Ok(c.name.clone())
            }
            // Empty account: the container may exist but be hidden from the
            // account listing (Blomp-style). Try the username fallback.
            None => self.fallback_username_container().await,
        }
    }

    /// Blomp fallback: the single container is named after the login username.
    /// Confirm it with a HEAD so we fail with a clear message if absent.
    async fn fallback_username_container(&mut self) -> Result<String, ProviderError> {
        let name = self.config.username.trim().to_string();
        if name.is_empty() {
            return Err(ProviderError::ServerError(
                "No containers found and no username to derive the container name".into(),
            ));
        }

        // The container name is used verbatim throughout object_url(), so probe
        // it verbatim here too (Blomp accepts the raw email as the path segment).
        let url = format!("{}/{}", self.storage_url()?, name);
        let resp = self.swift_request(Method::HEAD, &url, None, &[]).await?;
        let status = resp.status();
        if status.is_success() {
            // Do not log `name`: the Blomp container name is the login email (PII).
            info!("Swift using per-account username container (Blomp fallback)");
            Ok(name)
        } else {
            Err(ProviderError::ServerError(format!(
                "Account listing denied and the per-account (username) container is not reachable (HTTP {status})"
            )))
        }
    }

    /// The bytes used and the quota, when set, in the headers of a HEAD on the
    /// account or a container (`level` names which). A refused HEAD is an
    /// error, never "0 used". Swift sends the account quota as
    /// `X-Account-Quota-Bytes`, which wins over the obsolete
    /// `X-Account-Meta-Quota-Bytes`; a container has only the `Meta` one.
    async fn head_usage(
        &mut self,
        url: &str,
        level: &str,
    ) -> Result<(u64, Option<u64>), ProviderError> {
        let resp = self.swift_request(Method::HEAD, url, None, &[]).await?;
        let status = resp.status();
        if !status.is_success() {
            let message = format!("Quota request on the {level} failed: HTTP {status}");
            return Err(match status {
                // The container has just accepted the login that the account
                // refuses, also after a new one: a refusal like the 403.
                StatusCode::UNAUTHORIZED if level != "account" => {
                    ProviderError::AuthenticationFailed(message)
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    ProviderError::PermissionDenied(message)
                }
                _ => ProviderError::ServerError(message),
            });
        }
        let read = |name: String| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
        };
        Ok((
            read(format!("x-{level}-bytes-used")).unwrap_or(0),
            read(format!("x-{level}-quota-bytes"))
                .or_else(|| read(format!("x-{level}-meta-quota-bytes")))
                .filter(|quota| *quota > 0),
        ))
    }

    /// The free plan Blomp publishes, for an account whose headers leave the
    /// quota out. No other server has a figure we could know.
    fn published_quota(&self) -> Option<u64> {
        preset_owns_auth_host("blomp", &self.config.auth_url).then_some(40 * 1024 * 1024 * 1024)
    }

    // ─── URL helpers ───────────────────────────────────────────

    fn object_url(&self, path: &str) -> Result<String, ProviderError> {
        let storage = self.storage_url()?;
        let clean = path.trim_start_matches('/');
        if clean.is_empty() {
            Ok(format!("{}/{}", storage, self.container))
        } else {
            Ok(format!(
                "{}/{}/{}",
                storage,
                self.container,
                encode_swift_name(clean)
            ))
        }
    }

    /// `/{container}/{object}` as a header or a bulk-delete line must carry
    /// it: "You must UTF-8-encode and then URL-encode the names of the
    /// container and object" (Swift API reference, `X-Copy-From`), and the
    /// bulk middleware unquotes every line it reads. Sent raw, a name with
    /// `%` names another object and a non-ASCII name fails the request.
    fn object_reference(&self, object: &str) -> String {
        format!(
            "/{}/{}",
            encode_swift_name(&self.container),
            encode_swift_name(object)
        )
    }

    /// Delete the objects `references` names (each an [`object_reference`])
    /// with the bulk-delete middleware, 10000 per request.
    ///
    /// [`object_reference`]: SwiftProvider::object_reference
    async fn bulk_delete(&mut self, references: &[String]) -> Result<(), ProviderError> {
        for chunk in references.chunks(10000) {
            let body = chunk.join("\n");
            let bulk_url = format!("{}?bulk-delete", self.storage_url()?);

            let headers = vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
            ];

            let resp = self
                .swift_request(Method::POST, &bulk_url, Some(body.into_bytes()), &headers)
                .await?;

            if !resp.status().is_success() {
                return Err(ProviderError::ServerError(format!(
                    "Bulk delete failed: HTTP {}",
                    resp.status()
                )));
            }

            // Swift bulk-delete can return HTTP 200 with per-object failures in
            // the JSON body (`Errors` array). Accept is already application/json;
            // parse it so we do not report a full success when objects remain.
            // Spec: https://docs.openstack.org/swift/latest/middleware.html#bulk-delete
            let body_bytes = resp.bytes().await.map_http_err(|e| {
                ProviderError::ServerError(format!("Bulk delete body read failed: {e}"))
            })?;
            if !body_bytes.is_empty() {
                if let Ok(report) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                    let errors = report
                        .get("Errors")
                        .or_else(|| report.get("errors"))
                        .and_then(|e| e.as_array());
                    if let Some(errors) = errors {
                        if !errors.is_empty() {
                            let sample = errors
                                .iter()
                                .take(3)
                                .map(|e| e.to_string())
                                .collect::<Vec<_>>()
                                .join("; ");
                            return Err(ProviderError::ServerError(format!(
                                "Bulk delete reported {} object failure(s): {sample}",
                                errors.len()
                            )));
                        }
                    }
                    // Some proxies put the overall status in the body even when
                    // the HTTP status is 200.
                    if let Some(rs) = report
                        .get("Response Status")
                        .or_else(|| report.get("response_status"))
                        .and_then(|v| v.as_str())
                    {
                        let ok = rs.starts_with('2')
                            || rs.to_ascii_lowercase().contains("200")
                            || rs.eq_ignore_ascii_case("ok");
                        if !ok {
                            return Err(ProviderError::ServerError(format!(
                                "Bulk delete response status: {rs}"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// One server-side copy: a PUT on `to` with `X-Copy-From` naming `from`.
    /// It replaces whatever `to` holds, and never carries `If-None-Match: *`:
    /// Swift evaluates a copy's conditional headers on the source, so every
    /// copy would answer 304 (see `copy_then_delete`).
    /// Answers the status, whatever it is: see [`copy_status_error`].
    async fn copy_object(&mut self, from: &str, to: &str) -> Result<StatusCode, ProviderError> {
        let dest_url = self.object_url(to)?;
        let headers = vec![
            ("X-Copy-From".to_string(), self.object_reference(from)),
            ("Content-Length".to_string(), "0".to_string()),
        ];
        let resp = self
            .swift_request(Method::PUT, &dest_url, Some(vec![]), &headers)
            .await?;
        Ok(resp.status())
    }

    /// `text` with this session's token and storage URL withheld. A remote
    /// name can hold any bytes, a reflected token included, and copy
    /// diagnostics reach the Activity Log and the webview.
    fn withhold_session(&self, text: &str) -> String {
        let (text, secrets) = self.text_and_secrets(text);
        super::server_copy_progress::diagnostic_without(&text, &secrets)
    }

    /// End the current login, keeping what [`Self::withhold_session`] needs.
    fn retire_auth(&mut self) {
        let Some(auth) = self.auth.take() else {
            return;
        };
        let known = self.retired.iter().any(|(token, storage_url)| {
            token.expose_secret() == auth.token.expose_secret() && *storage_url == auth.storage_url
        });
        if !known {
            self.retired.push((auth.token, auth.storage_url));
        }
    }

    /// Every (token, storage URL) this session used, the current one first.
    fn logins(&self) -> impl Iterator<Item = (&str, &str)> {
        let current = self
            .auth
            .iter()
            .map(|auth| (&auth.token, &auth.storage_url));
        let retired = self.retired.iter().map(|(token, url)| (token, url));
        current
            .chain(retired)
            .map(|(token, url)| (token.expose_secret(), url.as_str()))
    }

    /// `text` with the storage URLs withheld, and the tokens still to withhold.
    fn text_and_secrets(&self, text: &str) -> (String, Vec<String>) {
        let mut text = text.to_string();
        let mut secrets = Vec::new();
        for (token, storage_url) in self.logins() {
            if !storage_url.is_empty() {
                text = text.replace(storage_url, "[storage]");
            }
            secrets.push(token.to_string());
        }
        (text, secrets)
    }

    /// Logs a stopped folder copy. `from` can repeat a session value, so the
    /// line is withheld too; it is returned so that a test can read it.
    fn log_stopped_copy(&self, from: &str, copied: usize, total: usize) -> String {
        let line = self.withhold_session(&format!(
            "Server copy of {from} stopped after {copied} of {total} objects"
        ));
        info!("{line}");
        line
    }

    /// [`Self::withhold_session`] over the text an error carries.
    fn withhold_session_in(&self, error: ProviderError) -> ProviderError {
        use ProviderError::*;
        match error {
            ServerError(m) => ServerError(self.withhold_session(&m)),
            Other(m) => Other(self.withhold_session(&m)),
            InvalidPath(m) => InvalidPath(self.withhold_session(&m)),
            ParseError(m) => ParseError(self.withhold_session(&m)),
            NotFound(m) => NotFound(self.withhold_session(&m)),
            AlreadyExists(m) => AlreadyExists(self.withhold_session(&m)),
            PartialCopy(m) => {
                let (m, secrets) = self.text_and_secrets(&m);
                PartialCopy(super::server_copy_progress::partial_copy_without(
                    &m, &secrets,
                ))
            }
            ConnectionFailed(m) => ConnectionFailed(self.withhold_session(&m)),
            NetworkError(m) => NetworkError(self.withhold_session(&m)),
            TransferFailed(m) => TransferFailed(self.withhold_session(&m)),
            other => other,
        }
    }

    /// Whether the object `name` exists: a HEAD that succeeds. A 404 is
    /// "no"; any other answer is an error, not a guess.
    async fn object_exists(&mut self, name: &str) -> Result<bool, ProviderError> {
        let url = self.object_url(name)?;
        let head = self.swift_request(Method::HEAD, &url, None, &[]).await?;
        match head.status() {
            status if status.is_success() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            status => Err(ProviderError::ServerError(format!(
                "Checking {} failed: HTTP {status}",
                self.withhold_session(name)
            ))),
        }
    }

    /// Whether anything is at `to`: an object of that name, its folder
    /// marker, or an object under `to/`. A folder copy onto it would merge
    /// the two and overwrite what they share. A server that ignores the
    /// listing prefix answers names outside it, which are not counted.
    async fn destination_is_occupied(&mut self, to: &str) -> Result<bool, ProviderError> {
        if self.object_exists(to).await? || self.object_exists(&format!("{to}/")).await? {
            return Ok(true);
        }
        let url = format!(
            "{}/{}?format=json&prefix={}/&limit=1",
            self.storage_url()?,
            self.container,
            urlencoding::encode(to)
        );
        let resp = self.swift_request(Method::GET, &url, None, &[]).await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "Listing {}/ failed: HTTP {status}",
                self.withhold_session(to)
            )));
        }
        let body = resp.bytes().await.map_http_err(|e| {
            ProviderError::ServerError(format!(
                "Listing {}/ failed: {e}",
                self.withhold_session(to)
            ))
        })?;
        if status == StatusCode::NO_CONTENT || body.iter().all(u8::is_ascii_whitespace) {
            return Ok(false);
        }
        let entries: Vec<ObjectEntry> = serde_json::from_slice(&body).map_err(|e| {
            ProviderError::ParseError(format!("Listing {}/: {e}", self.withhold_session(to)))
        })?;
        let prefix = format!("{to}/");
        Ok(entries
            .iter()
            .filter_map(|entry| entry.name.as_deref())
            .any(|name| name.starts_with(&prefix)))
    }

    /// Copy one object, or every object of a folder. Its errors still hold the
    /// remote names as they are: the caller withholds the session's values.
    async fn copy_unwithheld(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        // A trailing slash names the folder. Without it, an object of exactly
        // that name is the file even when a folder shares the name.
        let names_a_folder = from.len() > 1 && from.ends_with('/');
        let from_clean = Self::normalize_path(from);
        let to_clean = Self::normalize_path(to);
        if !from_clean.is_empty()
            && (names_a_folder
                || (!self.object_exists(&from_clean).await?
                    && self.is_a_folder(&from_clean).await?))
        {
            return self
                .copy_folder_objects(&from_clean, &to_clean, observer)
                .await;
        }
        observer.planned(1, None);
        if observer.should_stop() {
            return Err(ProviderError::Cancelled);
        }
        let status = self.copy_object(&from_clean, &to_clean).await?;
        if !status.is_success() {
            return Err(copy_status_error(status));
        }
        observer.object_done(&self.withhold_session(&from_clean), None);
        Ok(())
    }

    /// Every object name under `prefix/`, all listing pages, in listing
    /// order. A page must end past the marker, and every name must be under
    /// the prefix, as for the recursive delete.
    async fn names_under(&mut self, prefix: &str) -> Result<Vec<String>, ProviderError> {
        let base = format!("{}/{}", self.storage_url()?, self.container);
        let mut names = Vec::new();
        // A server can repeat a row it already sent, the marker's above all:
        // copied twice, an object would look like someone else's.
        let mut seen = std::collections::HashSet::new();
        let mut marker = String::new();
        loop {
            let mut url = format!(
                "{base}?format=json&prefix={}/&limit=10000",
                urlencoding::encode(prefix)
            );
            if !marker.is_empty() {
                url.push_str(&format!("&marker={}", urlencoding::encode(&marker)));
            }
            let resp = self.swift_request(Method::GET, &url, None, &[]).await?;
            let status = resp.status();
            if !status.is_success() {
                return Err(ProviderError::ServerError(format!(
                    "Listing {prefix}/ failed: HTTP {status}"
                )));
            }
            let body = resp.bytes().await.map_http_err(|e| {
                ProviderError::ServerError(format!("Listing {prefix}/ failed: {e}"))
            })?;
            if status == StatusCode::NO_CONTENT || body.iter().all(u8::is_ascii_whitespace) {
                break;
            }
            let entries: Vec<ObjectEntry> = serde_json::from_slice(&body)
                .map_err(|e| ProviderError::ParseError(format!("Listing {prefix}/: {e}")))?;
            if entries.is_empty() {
                break;
            }
            let page = crate::sync_core::keys_under_prefix(
                &format!("{prefix}/"),
                entries.into_iter().filter_map(|entry| entry.name).collect(),
                "copy",
            )?;
            let last = page.last().cloned().unwrap_or_default();
            if last.as_str() <= marker.as_str() {
                return Err(ProviderError::ServerError(format!(
                    "Listing {prefix}/ did not move past {marker}: the copy was not started"
                )));
            }
            names.extend(page.into_iter().filter(|name| seen.insert(name.clone())));
            marker = last;
        }
        Ok(names)
    }

    /// Copy every object under `from/` to the same name under `to/`, one PUT
    /// each, after listing them all. Counted for the observer, and stopped
    /// between objects; a stop or a failure leaves `from` unchanged and says
    /// how many objects were copied.
    async fn copy_folder_objects(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        if to == from || to.starts_with(&format!("{from}/")) {
            return Err(ProviderError::InvalidPath(self.withhold_session(&format!(
                "Cannot copy {from} into itself ({to})"
            ))));
        }
        if self
            .destination_is_occupied(to)
            .await
            .map_err(|e| self.withhold_session_in(e))?
        {
            return Err(ProviderError::AlreadyExists(self.withhold_session(&format!(
                "{to} already exists, and copying a folder into it would merge the two: nothing was copied"
            ))));
        }
        let mut names = self
            .names_under(from)
            .await
            .map_err(|e| self.withhold_session_in(e))?;
        if names.is_empty() {
            // A folder whose marker answers while its listing is still empty
            // (an eventually consistent listing) is copied as that marker, so
            // the destination folder exists.
            let marker = format!("{from}/");
            if self.object_exists(&marker).await? {
                names.push(marker);
            } else {
                return Err(ProviderError::NotFound(self.withhold_session(from)));
            }
        }
        // A `.` or `..` segment in a name is removed by URL parsing, so the
        // copy's PUT would write outside `to` (`d/../keep` copied to `e`
        // lands on `keep`). Every target is checked before the first copy.
        for name in &names {
            let target = self.object_url(&format!("{to}/{}", &name[from.len() + 1..]))?;
            self.validate_request_target(&target)
                .map_err(|e| self.withhold_session_in(e))?;
        }
        let total = names.len();
        observer.planned(total as u64, None);
        for (copied, name) in names.iter().enumerate() {
            if observer.should_stop() {
                self.log_stopped_copy(from, copied, total);
                return Err(ProviderError::Cancelled);
            }
            let rest = &name[from.len() + 1..];
            let target = format!("{to}/{rest}");
            // The emptiness check above does not reserve the destination, and
            // Swift has no conditional copy (see `copy_object`): each target
            // is looked at right before its own copy, so an object another
            // writer put there during the walk is left untouched. Only a
            // write landing between this look and the PUT is not seen.
            let (may_be_written, outcome) = match self.object_exists(&target).await {
                // A Stop pressed during the look ends the walk before this
                // object is asked for.
                Ok(false) if observer.should_stop() => {
                    self.log_stopped_copy(from, copied, total);
                    return Err(ProviderError::Cancelled);
                }
                Ok(false) => match self.copy_object(name, &target).await {
                    Ok(status) if status.is_success() => (true, Ok(())),
                    Ok(status) => (
                        !super::server_copy_progress::write_was_refused(status.as_u16()),
                        Err(copy_status_error(status)),
                    ),
                    Err(error) => (true, Err(error)),
                },
                Ok(true) => (
                    false,
                    Err(ProviderError::AlreadyExists(format!(
                        "{target} appeared at the destination while copying, written by someone else, and was left untouched"
                    ))),
                ),
                Err(error) => (false, Err(error)),
            };
            // A Stop while a refused request waited is a stop, not a failed
            // object: the refused write was not sent again.
            if matches!(outcome, Err(ProviderError::Cancelled)) {
                self.log_stopped_copy(from, copied, total);
                return Err(ProviderError::Cancelled);
            }
            if let Err(error) = outcome {
                // Nothing was written when the first object was never sent,
                // or was refused for certain: the error stands as it is, so a
                // server that cannot copy (HTTP 501) still lets the copy go
                // on another way. Any other failure (a 503, a lost answer)
                // leaves the destination changed, or may have: never retried
                // another way.
                if copied == 0 && !may_be_written {
                    return Err(self.withhold_session_in(error));
                }
                return Err(self.withhold_session_in(ProviderError::PartialCopy(format!(
                    "Copied {copied} of {total} objects of {from} to {to}, then {name} failed: {error}. {from} is unchanged; {to} holds the objects copied so far and possibly objects written there by others, so check it before removing anything or copying again"
                ))));
            }
            observer.object_done(&self.withhold_session(name), None);
        }
        Ok(())
    }

    /// Whether a folder is at `name`: Swift has no folders, only objects
    /// named under `name/`. The directory marker `mkdir` writes (`name/`) is
    /// looked at first, with a HEAD: an object reads back right after its
    /// PUT, while the container listing is eventually consistent, and a
    /// folder made a moment earlier was not in it yet (live on Blomp,
    /// 2026-09-27: a rename took the name of a folder just created). Then
    /// one listing of the prefix answers for a folder without a marker.
    async fn is_a_folder(&mut self, name: &str) -> Result<bool, ProviderError> {
        let marker = self.object_url(&format!("{name}/"))?;
        let head = self.swift_request(Method::HEAD, &marker, None, &[]).await?;
        if head.status().is_success() {
            return Ok(true);
        }
        if head.status() != StatusCode::NOT_FOUND {
            return Err(ProviderError::ServerError(format!(
                "Looking at {name}/ failed: HTTP {}",
                head.status()
            )));
        }
        let url = format!(
            "{}?format=json&prefix={}/&limit=1",
            self.object_url("")?,
            urlencoding::encode(name)
        );
        let resp = self.swift_request(Method::GET, &url, None, &[]).await?;
        if !resp.status().is_success() {
            return Err(ProviderError::ServerError(format!(
                "Listing {name}/ failed: HTTP {}",
                resp.status()
            )));
        }
        let entries: Vec<ObjectEntry> = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(format!("Listing {name}/: {e}")))?;
        Ok(!entries.is_empty())
    }

    /// Rename or replace by a PUT with X-Copy-From, then a DELETE of the
    /// source. With `overwrite` false an occupied destination is refused
    /// before anything is copied (the `rename` contract); with it true the
    /// copy lands over whatever the destination holds (the `replace`
    /// contract).
    async fn move_object(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<(), ProviderError> {
        let from_clean = Self::normalize_path(from);
        let to_clean = Self::normalize_path(to);
        // Onto itself a copy-then-delete would delete the only copy.
        if from_clean == to_clean {
            return Ok(());
        }

        // The trait promises no overwrite, and a PUT with X-Copy-From
        // replaces whatever the destination holds: look first.
        //
        // The look and the copy are two requests, so an object written to
        // the destination between them is overwritten. `If-None-Match: *`
        // closes that window on a plain PUT, but not on a copy: Swift's copy
        // middleware (swift/common/middleware/copy.py) fetches the source
        // with `req.copy_get()`, which keeps the client's headers, so the
        // condition reaches the GET of the source, which exists and answers
        // 304, and the copy fails every time. The window stays open.
        if !overwrite {
            match self.stat(to).await {
                Ok(_) => return Err(ProviderError::AlreadyExists(to.to_string())),
                Err(ProviderError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        // A folder is only a prefix: no object holds its name, so the look
        // above finds none and the copy would put an object named like the
        // folder beside it. A rename may not take a folder's name, and a
        // replace puts a file only in place of a file.
        if self.is_a_folder(&to_clean).await? {
            if !overwrite {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            super::refuse_replace_across_types(to, false, true)?;
        }

        let dest_url = self.object_url(&to_clean)?;
        let copy_from = self.object_reference(&from_clean);

        let headers = vec![
            ("X-Copy-From".to_string(), copy_from),
            ("Content-Length".to_string(), "0".to_string()),
        ];

        let resp = self
            .swift_request(Method::PUT, &dest_url, Some(vec![]), &headers)
            .await?;
        // The copy middleware answers 404 when the source object is missing
        // (the container is the same for both ends, and the destination look
        // above already reached it).
        if resp.status() == StatusCode::NOT_FOUND {
            return Err(ProviderError::NotFound(from.to_string()));
        }
        if !resp.status().is_success() {
            return Err(ProviderError::ServerError(format!(
                "Copy for rename failed: HTTP {}",
                resp.status()
            )));
        }

        self.delete(from).await
    }

    /// Swift object keys are flat, so a path is only ever a prefix. This turns
    /// a UI path into that prefix, and the root case is the point: without it,
    /// `.` survives as a literal segment and the listing asks the server for the
    /// objects starting with `./`, which are none. The server answers 200 with an
    /// empty array, so the panel shows an empty container with no error at all,
    /// which is exactly how this hid.
    ///
    /// The GUI reaches it: `provider_list_files` defaults its path to `"."`, so
    /// the first listing after connecting sent `./` and every Swift account
    /// looked empty in the app while the CLI, which passes `/`, worked.
    fn normalize_path(path: &str) -> String {
        // Leading and trailing slashes are framing and go, exactly as the
        // original trim did. Nothing else does.
        let trimmed = path.trim_matches('/');
        // A whole path of `.` is the GUI saying "the container root", and it is the
        // only dot this function is allowed to interpret. Anything else stays byte
        // for byte, INCLUDING `.` and `..` as segments: a Swift object name is an
        // opaque key, so `foo/../bar` and `bar` are two different objects, exactly
        // as `a//b` and `a/b` are. Resolving them here pointed `rmdir_recursive`,
        // `rename` and `server_side_copy` at a prefix the caller never asked for,
        // so a recursive delete of the literal prefix `foo/../bar/` removed the
        // unrelated objects under `bar/`. Navigation is where a relative segment
        // has meaning, and `cd` resolves it there.
        if trimmed == "." {
            return String::new();
        }
        trimmed.to_string()
    }

    /// The folder a listing of `path` reads, from the container root. `.` is the
    /// folder `cd` reached; `normalize_path` alone reads it as the container
    /// root, so every folder entered in the GUI showed the root.
    fn listed_folder(&self, path: &str) -> String {
        if path.is_empty() || path == "." || path == "./" {
            Self::normalize_path(&self.current_path)
        } else {
            Self::normalize_path(path)
        }
    }

    // ─── Request with 401 retry ────────────────────────────────

    async fn swift_request(
        &mut self,
        method: Method,
        url: &str,
        body: Option<Vec<u8>>,
        extra_headers: &[(String, String)],
    ) -> Result<reqwest::Response, ProviderError> {
        // Copied once into refcounted `Bytes`: every attempt clones a pointer.
        let body = body.map(bytes::Bytes::from);
        self.swift_send(method, url, extra_headers, &|| {
            body.clone().map(reqwest::Body::from)
        })
        .await
    }

    /// [`Self::swift_request`] over a body built again for every attempt, so
    /// a streamed or counted body is retried like a buffer: on a retryable
    /// status, and once more after re-authenticating on a 401.
    async fn swift_send(
        &mut self,
        method: Method,
        url: &str,
        extra_headers: &[(String, String)],
        make_body: &(dyn Fn() -> Option<reqwest::Body> + Sync),
    ) -> Result<reqwest::Response, ProviderError> {
        self.ensure_auth().await?;
        self.validate_request_target(url)?;

        let token = self.token()?;
        let resp = send_with_retry_replayable(
            &self.client,
            || self.build_request(&method, url, token, extra_headers, make_body),
            &HttpRetryConfig::default(),
        )
        .await;
        super::copy_stop::refusal_kept(&resp)?;
        let resp =
            resp.map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {e}")))?;

        if resp.status() == StatusCode::UNAUTHORIZED {
            // Re-auth and retry once
            self.authenticate().await?;
            super::copy_stop::stop_if_requested()?;
            self.validate_request_target(url)?;
            let token = self.token()?;
            let sent = send_with_retry_replayable(
                &self.client,
                || self.build_request(&method, url, token, extra_headers, make_body),
                &HttpRetryConfig::default(),
            )
            .await;
            super::copy_stop::refusal_kept(&sent)?;
            sent.map_http_err(|e| ProviderError::ConnectionFailed(format!("Retry failed: {e}")))
        } else {
            Ok(resp)
        }
    }

    fn build_request(
        &self,
        method: &Method,
        url: &str,
        token: &str,
        extra_headers: &[(String, String)],
        make_body: &(dyn Fn() -> Option<reqwest::Body> + Sync),
    ) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .request(method.clone(), url)
            .header("X-Auth-Token", token);
        for (k, v) in extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(body) = make_body() {
            req = req.body(body);
        }
        req
    }

    // ─── SLO upload ────────────────────────────────────────────

    /// Upload file >5GB via Static Large Objects.
    /// 1. Split into 1GiB chunks
    /// 2. PUT each to {container}/.file-segments/{object}/{seq:010}
    /// 3. PUT SLO manifest to {container}/{object}?multipart-manifest=put
    async fn upload_slo(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use tokio::io::AsyncReadExt;

        let file = tokio::fs::File::open(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Open failed: {e}")))?;
        let file_size = file
            .metadata()
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Metadata failed: {e}")))?
            .len();

        let chunk_size: usize = 1024 * 1024 * 1024; // 1 GiB
                                                    // Each stored segment moves the bar; 100 percent waits for the
                                                    // manifest (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(on_progress, file_size);
        let object_name = Self::normalize_path(remote_path);
        let mut segments: Vec<SloSegment> = Vec::new();
        let mut reader = tokio::io::BufReader::new(file);
        let mut seq: u64 = 1;
        let mut uploaded: u64 = 0;

        loop {
            let mut buf = vec![0u8; chunk_size];
            let mut total_read = 0usize;

            loop {
                let n = reader.read(&mut buf[total_read..]).await.map_err(|e| {
                    ProviderError::TransferFailed(format!("Read chunk failed: {e}"))
                })?;
                if n == 0 {
                    break;
                }
                total_read += n;
                if total_read >= chunk_size {
                    break;
                }
            }

            if total_read == 0 {
                break;
            }
            buf.truncate(total_read);

            let segment_path = format!(".file-segments/{object_name}/{seq:010}");
            let segment_url = self.object_url(&segment_path)?;
            let digest = md5_hex(&buf);
            let segment_size = buf.len() as u64;

            let headers = vec![
                (
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                ),
                ("ETag".to_string(), digest.clone()),
            ];

            let resp = self
                .swift_request(Method::PUT, &segment_url, Some(buf), &headers)
                .await?;
            if resp.status() != StatusCode::CREATED {
                return Err(ProviderError::ServerError(format!(
                    "Segment {seq} upload failed: HTTP {}",
                    resp.status()
                )));
            }

            let etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.trim_matches('"').to_string())
                .unwrap_or(digest);

            segments.push(SloSegment {
                path: format!("/{}/{}", self.container, segment_path),
                etag,
                size_bytes: segment_size,
            });

            uploaded += segment_size;
            progress.report(uploaded);
            seq += 1;
        }

        // PUT SLO manifest
        let manifest_url = format!("{}?multipart-manifest=put", self.object_url(&object_name)?);
        let manifest_json = serde_json::to_vec(&segments)
            .map_err(|e| ProviderError::ServerError(format!("Manifest JSON failed: {e}")))?;

        let headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        // Every segment is stored: the manifest that makes them a file is not
        // held back by a Stop, which would leave them as hidden leftovers.
        let resp = super::copy_stop::finish_anyway(self.swift_request(
            Method::PUT,
            &manifest_url,
            Some(manifest_json),
            &headers,
        ))
        .await?;
        if !resp.status().is_success() {
            return Err(ProviderError::ServerError(format!(
                "SLO manifest upload failed: HTTP {}",
                resp.status()
            )));
        }

        progress.complete();
        info!(
            "SLO upload complete: {} ({} segments)",
            object_name,
            segments.len()
        );
        Ok(())
    }
}

// ─── StorageProvider trait ──────────────────────────────────────────

#[async_trait]
impl StorageProvider for SwiftProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn provider_type(&self) -> ProviderType {
        ProviderType::Swift
    }
    fn display_name(&self) -> String {
        format!("Swift ({})", self.config.username)
    }
    fn account_email(&self) -> Option<String> {
        Some(self.config.username.clone())
    }
    fn is_connected(&self) -> bool {
        self.connected
    }

    fn opened_container(&self) -> Option<String> {
        Some(self.container.clone())
    }

    /// Connect: authenticate + discover default container
    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.authenticate().await?;
        self.container = self.discover_container().await?;
        self.connected = true;
        info!("Swift connected: container: {}", self.container);
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.retire_auth();
        self.connected = false;
        Ok(())
    }

    /// List objects with virtual directory simulation.
    /// GET {storage_url}/{container}?prefix={path}/&delimiter=/&format=json&limit=10000
    ///
    /// Pages follow `marker` until one comes back empty. A page shorter than
    /// `limit=10000` is not the last one: a server whose listing cap is lower
    /// (Ceph RGW answers at most 1000 by default) answers short pages all the
    /// way through, and stopping on the first one hid the rest of the folder.
    /// Swift lists names in byte order, so a page must end past the marker
    /// already sent; one that does not is an error instead of a loop. An
    /// empty page may be a 204 with no body.
    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let prefix = self.listed_folder(path);
        let prefix_query = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };

        let mut all_entries = Vec::new();
        let mut marker = String::new();

        loop {
            let base = format!("{}/{}", self.storage_url()?, self.container);
            let mut url = format!("{base}?format=json&delimiter=/&limit=10000");
            if !prefix_query.is_empty() {
                url.push_str(&format!("&prefix={}", urlencoding::encode(&prefix_query)));
            }
            if !marker.is_empty() {
                url.push_str(&format!("&marker={}", urlencoding::encode(&marker)));
            }

            let resp = self.swift_request(Method::GET, &url, None, &[]).await?;
            let status = resp.status();
            if !status.is_success() {
                return Err(ProviderError::ServerError(format!(
                    "List failed: HTTP {status}"
                )));
            }
            // An empty listing may be a 204 with no body instead of `[]`.
            let body = resp
                .bytes()
                .await
                .map_http_err(|e| ProviderError::ServerError(format!("List failed: {e}")))?;
            if status == StatusCode::NO_CONTENT || body.iter().all(u8::is_ascii_whitespace) {
                break;
            }
            let entries: Vec<ObjectEntry> = serde_json::from_slice(&body)
                .map_err(|e| ProviderError::ServerError(format!("List JSON parse failed: {e}")))?;

            if entries.is_empty() {
                break;
            }

            let last_name = entries
                .last()
                .and_then(|e| e.name.as_ref().or(e.subdir.as_ref()))
                .cloned()
                .unwrap_or_default();
            // Byte order: a page must end past the marker already sent. One
            // that does not (a listing that ignores `marker`, or one that
            // goes back) stops here instead of looping.
            if last_name.as_str() <= marker.as_str() {
                return Err(ProviderError::ServerError(
                    "Swift listing did not advance past its page".into(),
                ));
            }

            for entry in &entries {
                let key = entry
                    .name
                    .as_deref()
                    .or(entry.subdir.as_deref())
                    .unwrap_or("");
                if key <= marker.as_str() {
                    continue;
                }
                // The folder being listed is not one of its own children. The
                // zero-byte marker `prefix/` that `mkdir` writes sits under
                // the prefix it marks, so the server returns it in the
                // folder's own listing, and it used to come out as a child
                // folder with the folder's own name and path: a walk that
                // follows it lists the same folder again, without end.
                let is_marker_or_subdir = entry.subdir.is_some() || entry.bytes.unwrap_or(0) == 0;
                if !prefix_query.is_empty() && key == prefix_query && is_marker_or_subdir {
                    continue;
                }
                if let Some(ref subdir) = entry.subdir {
                    // Virtual directory pseudo-entry
                    let dir_name = subdir
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or(subdir);
                    if !dir_name.is_empty() {
                        all_entries.push(RemoteEntry::directory(
                            dir_name.to_string(),
                            format!("/{}", subdir.trim_end_matches('/')),
                        ));
                    }
                } else if let Some(ref name) = entry.name {
                    // Skip .file-segments/ (SLO internals)
                    if name.contains("/.file-segments/") || name.starts_with(".file-segments/") {
                        continue;
                    }

                    if name.ends_with('/') && entry.bytes.unwrap_or(0) == 0 {
                        // Directory marker object
                        let dir_name = name
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .unwrap_or(name);
                        if !dir_name.is_empty() {
                            all_entries.push(RemoteEntry::directory(
                                dir_name.to_string(),
                                format!("/{}", name.trim_end_matches('/')),
                            ));
                        }
                    } else {
                        // Regular file
                        let file_name = name.rsplit('/').next().unwrap_or(name);
                        let mut re = RemoteEntry::file(
                            file_name.to_string(),
                            format!("/{name}"),
                            entry.bytes.unwrap_or(0),
                        );
                        re.modified = entry.last_modified.clone();
                        re.mime_type = entry.content_type.clone();
                        if let Some(ref hash) = entry.hash {
                            re.metadata.insert("etag".to_string(), hash.clone());
                        }
                        all_entries.push(re);
                    }
                }
            }

            marker = last_name;
        }

        Ok(all_entries)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let joined = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };
        // `.` and `..` are resolved HERE and nowhere else. This is navigation, where
        // a relative segment is what the user means; `normalize_path` addresses
        // objects, where the same characters are part of an opaque key.
        let mut segments: Vec<&str> = Vec::new();
        for segment in joined.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    segments.pop();
                }
                other => segments.push(other),
            }
        }
        self.current_path = if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        };
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path != "/" {
            if let Some((parent, _)) = self.current_path.rsplit_once('/') {
                self.current_path = if parent.is_empty() {
                    "/".to_string()
                } else {
                    parent.to_string()
                };
            }
        }
        Ok(())
    }

    /// GET {storage_url}/{container}/{object}
    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let url = self.object_url(remote_path)?;
        let resp = self.swift_request(Method::GET, &url, None, &[]).await?;

        if !resp.status().is_success() {
            return Err(ProviderError::ServerError(format!(
                "Download failed: HTTP {}",
                resp.status()
            )));
        }

        let total = resp.content_length().unwrap_or(0);

        // Read full response body
        let bytes = resp.bytes().await.map_http_err(|e| {
            ProviderError::TransferFailed(format!("Download body read failed: {e}"))
        })?;
        let bytes_written = bytes.len() as u64;

        super::atomic_write::write_whole(local_path, &bytes)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Write file failed: {e}")))?;

        if let Some(cb) = on_progress {
            cb(bytes_written, total.max(bytes_written));
        }

        Ok(())
    }

    fn supports_resume(&self) -> bool {
        true
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.ensure_auth().await?;
        let url = self.object_url(remote_path)?;
        let token = self.token()?.to_string();

        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "swift",
                &self.config.auth_url,
                &self.config.username,
                &url,
            ),
            |range_header| {
                let mut req = self.client.get(&url).header("X-Auth-Token", &token);
                if let Some(range) = range_header {
                    req = req.header("Range", range);
                }
                req
            },
            on_progress,
        )
        .await
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        let url = self.object_url(remote_path)?;
        let resp = self.swift_request(Method::GET, &url, None, &[]).await?;

        if !resp.status().is_success() {
            return Err(ProviderError::ServerError(format!(
                "Download failed: HTTP {}",
                resp.status()
            )));
        }

        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_http_err(|e| ProviderError::TransferFailed(format!("Read bytes failed: {e}")))
    }

    /// PUT {storage_url}/{container}/{object}
    /// Headers: Content-Type, ETag (MD5), X-Object-Meta-Mtime
    /// For files >5GB, delegates to upload_slo()
    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let metadata = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Stat local file failed: {e}")))?;
        let file_size = metadata.len();

        // SLO for files > 5 GiB
        if file_size > 5 * 1024 * 1024 * 1024 {
            return self.upload_slo(local_path, remote_path, on_progress).await;
        }

        let data = tokio::fs::read(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Read local file failed: {e}")))?;

        let url = self.object_url(remote_path)?;

        // Content-Type from filename
        let mime = mime_guess::from_path(remote_path)
            .first_or_octet_stream()
            .to_string();

        // MD5 for integrity
        let digest = md5_hex(&data);

        // Preserve local mtime
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| format!("{}.000000", d.as_secs()));

        let mut headers = vec![
            ("Content-Type".to_string(), mime),
            ("ETag".to_string(), digest),
        ];
        if let Some(mt) = mtime {
            headers.push(("X-Object-Meta-Mtime".to_string(), mt));
        }

        // The body reports the bytes as they go out, paced by the upload
        // governor, and is built again for every attempt; 100 percent waits
        // for Swift's answer (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(on_progress, file_size);
        progress.start();
        let data = bytes::Bytes::from(data);
        let resp = self
            .swift_send(Method::PUT, &url, &headers, &|| {
                Some(progress.bytes_body(data.clone()))
            })
            .await?;

        match resp.status() {
            StatusCode::CREATED => {
                progress.complete();
                Ok(())
            }
            StatusCode::UNPROCESSABLE_ENTITY => Err(ProviderError::ServerError(
                "ETag mismatch: data corrupted in transit".into(),
            )),
            status => Err(ProviderError::ServerError(format!(
                "Upload failed: HTTP {status}"
            ))),
        }
    }

    /// PUT zero-byte object with trailing / as directory marker
    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let dir_path = format!("{}/", Self::normalize_path(path));
        let url = self.object_url(&dir_path)?;

        let headers = vec![
            (
                "Content-Type".to_string(),
                "application/directory".to_string(),
            ),
            ("Content-Length".to_string(), "0".to_string()),
        ];

        let resp = self
            .swift_request(Method::PUT, &url, Some(vec![]), &headers)
            .await?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(ProviderError::ServerError(format!(
                "Mkdir failed: HTTP {}",
                resp.status()
            )))
        }
    }

    /// DELETE {storage_url}/{container}/{object}
    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let url = self.object_url(path)?;
        let resp = self.swift_request(Method::DELETE, &url, None, &[]).await?;

        match resp.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => Ok(()),
            StatusCode::NOT_FOUND => Err(ProviderError::NotFound(path.to_string())),
            status => Err(ProviderError::ServerError(format!(
                "Delete failed: HTTP {status}"
            ))),
        }
    }

    /// Delete the pseudo-folder marker, once nothing else is under the prefix.
    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: this answered Ok on a folder that
        // still held objects, which stayed behind an "empty" folder. Two
        // names of the prefix are enough to tell "only the marker" from
        // "anything else" (Swift lists names in byte order and the marker,
        // `prefix/`, is the shortest).
        let prefix = Self::normalize_path(path);
        if prefix.is_empty() {
            return Err(ProviderError::InvalidPath(
                "Refusing to remove the container root '/'.".into(),
            ));
        }
        let dir_path = format!("{prefix}/");
        let base = format!("{}/{}", self.storage_url()?, self.container);
        let url = format!(
            "{base}?format=json&prefix={}&limit=2",
            urlencoding::encode(&dir_path)
        );
        let resp = self.swift_request(Method::GET, &url, None, &[]).await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "List for rmdir failed: HTTP {status}"
            )));
        }
        let body = resp
            .bytes()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("List for rmdir failed: {e}")))?;
        let names: Vec<String> = if status == StatusCode::NO_CONTENT
            || body.iter().all(u8::is_ascii_whitespace)
        {
            Vec::new()
        } else {
            let entries: Vec<ObjectEntry> = serde_json::from_slice(&body)
                .map_err(|e| ProviderError::ServerError(format!("List for rmdir failed: {e}")))?;
            entries.into_iter().filter_map(|entry| entry.name).collect()
        };
        let content = names.iter().filter(|name| **name != dir_path).count();
        if content > 0 {
            return Err(super::directory_not_empty(path, content));
        }
        // Only the marker (directory marker convention: trailing slash).
        let url = self.object_url(&dir_path)?;
        let resp = self.swift_request(Method::DELETE, &url, None, &[]).await?;
        match resp.status() {
            StatusCode::NO_CONTENT | StatusCode::OK | StatusCode::NOT_FOUND => Ok(()),
            status => Err(ProviderError::ServerError(format!(
                "Rmdir failed: HTTP {status}"
            ))),
        }
    }

    /// Recursive delete via bulk-delete, one listing page at a time.
    /// POST {storage_url}?bulk-delete
    ///   Content-Type: text/plain
    ///   Body: /{container}/path1\n/{container}/path2\n...
    /// Max 10000 per request.
    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        if path.trim_matches('/').is_empty() {
            return Err(ProviderError::InvalidPath(
                "Refusing to recursively delete root '/'. This would erase the entire container."
                    .into(),
            ));
        }
        let prefix = Self::normalize_path(path);

        // Flat listing, every page, until a page comes back empty. One page of
        // `limit=10000` used to answer Ok after deleting only that page, and a
        // short page is not the last one either: a server whose listing cap is
        // lower than the limit asked for (Ceph RGW answers at most 1000 by
        // default) answers short pages all the way through.
        //
        // Each page is deleted before the next one is asked for, so memory
        // holds one page and not the whole folder. That also carries a
        // listing that ignores `marker` through: after a page is deleted it
        // starts after what is gone, so a small folder is deleted as it was
        // before paging, and a large one too. Swift lists names in byte
        // order, so a page must end past the marker: one that does not (a
        // listing that ignores `marker` and still shows what was deleted, or
        // one that goes back) stops the delete with an error instead of
        // looping, and a name it repeats from before the marker is not sent
        // again. A failure after the first page leaves the pages before it
        // deleted, as a failed bulk request already could.
        let base = format!("{}/{}", self.storage_url()?, self.container);
        let mut marker = String::new();
        let mut deleted_any = false;
        loop {
            let mut url = format!(
                "{base}?format=json&prefix={}/&limit=10000",
                urlencoding::encode(&prefix)
            );
            if !marker.is_empty() {
                url.push_str(&format!("&marker={}", urlencoding::encode(&marker)));
            }
            let resp = self.swift_request(Method::GET, &url, None, &[]).await?;
            let status = resp.status();
            if !status.is_success() {
                return Err(ProviderError::ServerError(format!(
                    "List for delete failed: HTTP {status}"
                )));
            }
            // An empty listing may be a 204 with no body instead of `[]`.
            let body = resp.bytes().await.map_http_err(|e| {
                ProviderError::ServerError(format!("List for delete failed: {e}"))
            })?;
            if status == StatusCode::NO_CONTENT || body.iter().all(u8::is_ascii_whitespace) {
                break;
            }
            let entries: Vec<ObjectEntry> = serde_json::from_slice(&body)
                .map_err(|e| ProviderError::ServerError(format!("List for delete failed: {e}")))?;
            if entries.is_empty() {
                break;
            }
            // Every name must be under the prefix before any is deleted: a
            // listing that ignored `prefix` would name other folders' objects.
            let names = crate::sync_core::keys_under_prefix(
                &format!("{prefix}/"),
                entries.into_iter().filter_map(|entry| entry.name).collect(),
                "delete",
            )?;
            let last_name = names.last().cloned().unwrap_or_default();
            if last_name.as_str() <= marker.as_str() {
                return Err(ProviderError::ServerError(
                    "Swift listing for delete did not advance past its page".into(),
                ));
            }
            let references: Vec<String> = names
                .iter()
                .filter(|name| name.as_str() > marker.as_str())
                .map(|name| self.object_reference(name))
                .collect();
            self.bulk_delete(&references).await?;
            deleted_any = true;
            marker = last_name;
        }

        // Also delete the directory marker itself. A folder that held nothing
        // is answered Ok whatever its marker does, as it always was.
        let dir_path = format!("{prefix}/");
        let url = self.object_url(&dir_path)?;
        let marker_deleted = match self.swift_request(Method::DELETE, &url, None, &[]).await {
            Ok(resp) => match resp.status() {
                StatusCode::NO_CONTENT | StatusCode::OK | StatusCode::NOT_FOUND => Ok(()),
                status => Err(ProviderError::ServerError(format!(
                    "Rmdir failed: HTTP {status}"
                ))),
            },
            Err(e) => Err(e),
        };
        if deleted_any {
            marker_deleted?;
        }
        Ok(())
    }

    /// Rename via server-side COPY + DELETE (Swift has no atomic rename).
    /// PUT {dest_url} with X-Copy-From: /{container}/{source}
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.move_object(from, to, false).await
    }

    /// A PUT with X-Copy-From puts the new object over the old one in one
    /// step, so a replace is the rename without its destination check.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.move_object(from, to, true).await
    }

    /// HEAD {storage_url}/{container}/{object}
    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let url = self.object_url(path)?;
        let resp = self.swift_request(Method::HEAD, &url, None, &[]).await?;

        match resp.status() {
            StatusCode::OK | StatusCode::NO_CONTENT => {
                let size = resp
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);

                let modified = resp
                    .headers()
                    .get("last-modified")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.to_string());

                let mime = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.to_string());

                let is_dir =
                    mime.as_deref() == Some("application/directory") || path.ends_with('/');
                let name = path
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(path)
                    .to_string();

                let mut entry = if is_dir {
                    RemoteEntry::directory(name, format!("/{}", path.trim_matches('/')))
                } else {
                    RemoteEntry::file(name, format!("/{}", path.trim_matches('/')), size)
                };
                entry.modified = modified;
                entry.mime_type = mime;

                if let Some(etag) = resp.headers().get("etag").and_then(|v| v.to_str().ok()) {
                    entry
                        .metadata
                        .insert("etag".to_string(), etag.trim_matches('"').to_string());
                }
                if let Some(mtime) = resp
                    .headers()
                    .get("x-object-meta-mtime")
                    .and_then(|v| v.to_str().ok())
                {
                    entry
                        .metadata
                        .insert("mtime".to_string(), mtime.to_string());
                }

                Ok(entry)
            }
            StatusCode::NOT_FOUND => Err(ProviderError::NotFound(path.to_string())),
            status => Err(ProviderError::ServerError(format!(
                "Stat failed: HTTP {status}"
            ))),
        }
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        self.stat(path).await.map(|e| e.size)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// HEAD {storage_url}: lightweight, validates token
    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        self.ensure_auth().await?;
        let url = self.storage_url()?.to_string();
        let resp = self.swift_request(Method::HEAD, &url, None, &[]).await?;
        if resp.status().is_success() || resp.status() == StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(ProviderError::ConnectionFailed("Keep-alive failed".into()))
        }
    }

    /// HEAD {storage_url} -> account info headers
    async fn server_info(&mut self) -> Result<String, ProviderError> {
        let url = self.storage_url()?.to_string();
        let resp = self.swift_request(Method::HEAD, &url, None, &[]).await?;

        let get_header = |name: &str| -> String {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("?")
                .to_string()
        };

        Ok(format!(
            "OpenStack Swift\nContainer: {}\nContainers: {}\nObjects: {}\nStorage used: {} bytes",
            self.container,
            get_header("x-account-container-count"),
            get_header("x-account-object-count"),
            get_header("x-account-bytes-used"),
        ))
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn session_values(&self) -> Option<Vec<String>> {
        let values = self
            .logins()
            .flat_map(|(token, url)| [url.to_string(), token.to_string()]);
        Some(values.collect())
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real `X-Copy-From` PUT lives on `server_side_copy`
        // (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.server_side_copy_observed(from, to, &super::NoopServerCopyObserver)
            .await
    }

    /// A folder is a prefix: its objects are copied one `X-Copy-From` PUT
    /// each, counted and stoppable between objects. One PUT on the folder's
    /// own name copied only its marker object (or failed 404) and reported
    /// the folder copied, the defect #1633 fixed on S3.
    async fn server_side_copy_observed(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        self.copy_unwithheld(from, to, observer)
            .await
            .map_err(|e| self.withhold_session_in(e))
    }

    /// The quota of the open container when it has one, else the account's.
    /// When both answer without one, or the account is refused, the total stays
    /// 0: not determined, beside the used bytes of the container. A request
    /// that fails is an error, because the next one may give the limit saved
    /// on the profile. The container comes
    /// first because the profile works in it, and because Blomp sends its
    /// quota there.
    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let container_url = self.object_url("")?;
        let (container_used, container_quota) =
            self.head_usage(&container_url, "container").await?;
        let (used, total) = match container_quota {
            Some(quota) => (container_used, quota),
            None => {
                let account_url = self.storage_url()?.to_string();
                let account = self.head_usage(&account_url, "account").await;
                quota_from_account(container_used, account, self.published_quota())?
            }
        };

        Ok(StorageInfo {
            used,
            total,
            free: total.saturating_sub(used),
            versioning_bytes: None,
        })
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_resume_download: true,
            ..Default::default()
        }
    }
}

/// Used bytes and limit for a container that answered without a quota, from
/// the answer of its account.
fn quota_from_account(
    container_used: u64,
    account: Result<(u64, Option<u64>), ProviderError>,
    published: Option<u64>,
) -> Result<(u64, u64), ProviderError> {
    match (account, published) {
        (Ok((used, Some(quota))), _) => Ok((used, quota)),
        // Nothing used and the limit refused is no figure: as an answer of
        // zeros it would read as a server without a quota.
        (Err(refused @ ProviderError::PermissionDenied(_)), None) if container_used == 0 => {
            Err(refused)
        }
        // Blomp refuses the account to its users, as any server may do to a
        // user of one container: what the container said still holds.
        (Ok((_, None)) | Err(ProviderError::PermissionDenied(_)), published) => {
            Ok((container_used, published.unwrap_or(0)))
        }
        (Err(e), _) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = test_provider();
        for opened in ["/opened", "/other/folder"] {
            provider.current_path = opened.to_string();
            crate::providers::path_resolution_guard::assert_opened_folder(
                crate::providers::ProviderType::Swift,
                opened,
                |path| provider.listed_folder(path),
            );
        }
    }

    fn test_provider() -> SwiftProvider {
        SwiftProvider::new(SwiftConfig {
            auth_url: "https://keystone.example.com:5000/v3".to_string(),
            username: "user".to_string(),
            password: SecretString::from("pw".to_string()),
            verify_cert: true,
            // The shipping default: the downgrade guard is armed.
            allow_cleartext_storage_endpoint: false,
            allow_cleartext_auth: false,
        })
    }

    /// A profile that has explicitly accepted a cleartext object-store endpoint,
    /// which is what the Blomp preset ships with.
    fn cleartext_opted_in_provider() -> SwiftProvider {
        SwiftProvider::new(SwiftConfig {
            auth_url: "https://authenticate.blomp.com".to_string(),
            username: "user".to_string(),
            password: SecretString::from("pw".to_string()),
            verify_cert: true,
            allow_cleartext_storage_endpoint: true,
            allow_cleartext_auth: false,
        })
    }

    /// Status, used bytes and quota headers of one HEAD answer.
    type HeadAnswer = (u16, &'static str, &'static [(&'static str, &'static str)]);

    /// The quota read against a double that gives these answers to the HEAD of
    /// the container and of the account.
    async fn quota_against(
        auth_url: &str,
        container: HeadAnswer,
        account: HeadAnswer,
    ) -> Result<(u64, u64, u64), ProviderError> {
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri| async move {
                let (level, (status, used, quota)) = match uri.path() {
                    "/v1/AUTH_a/c" => ("container", container),
                    "/v1/AUTH_a" => ("account", account),
                    other => panic!("unexpected request: {other}"),
                };
                let mut answer = axum::response::Response::builder()
                    .status(status)
                    .header(format!("x-{level}-bytes-used"), used);
                for (name, value) in quota {
                    answer = answer.header(*name, *value);
                }
                answer.body(axum::body::Body::empty()).unwrap()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = cleartext_opted_in_provider();
        provider.config.auth_url = auth_url.to_string();
        provider.auth = Some(SwiftAuth {
            token: SecretString::from("tok".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        provider.container = "c".to_string();
        provider.connected = true;
        let info = provider.storage_info().await?;
        Ok((info.used, info.total, info.free))
    }

    const OWN: &str = "https://keystone.example.com:5000/v3";
    const BLOMP: &str = "https://authenticate.blomp.com";

    /// Every server without the account quota header was given Blomp's 40 GB,
    /// and the header of a current Swift was not read at all.
    #[tokio::test]
    async fn the_quota_is_the_one_the_server_sends() {
        const GIB40: u64 = 42_949_672_960;
        const CONTAINER: &str = "x-container-meta-quota-bytes";
        const OLD: &str = "x-account-meta-quota-bytes";
        const NEW: &str = "x-account-quota-bytes";
        let cases: [(HeadAnswer, HeadAnswer, (u64, u64, u64)); 6] = [
            (
                (204, "23", &[(CONTAINER, "100")]),
                (204, "50", &[(NEW, "900")]),
                (23, 100, 77),
            ),
            (
                (204, "23", &[]),
                (204, "50", &[(NEW, "900")]),
                (50, 900, 850),
            ),
            (
                (204, "23", &[]),
                (204, "50", &[(OLD, "900")]),
                (50, 900, 850),
            ),
            // Swift enforces the current one when both are set.
            (
                (204, "23", &[]),
                (204, "50", &[(OLD, "70"), (NEW, "900")]),
                (50, 900, 850),
            ),
            ((204, "23", &[]), (204, "0", &[]), (23, 0, 0)),
            (
                (204, "23", &[(CONTAINER, "0")]),
                (204, "0", &[(NEW, "none")]),
                (23, 0, 0),
            ),
        ];
        for (container, account, expected) in cases {
            assert_eq!(
                quota_against(OWN, container, account).await.unwrap(),
                expected,
                "{container:?} {account:?}"
            );
        }
        // Blomp sends it on the container; its published plan is the fallback.
        let sent: HeadAnswer = (204, "23", &[(CONTAINER, "42949672960")]);
        for container in [sent, (204, "23", &[])] {
            let read = quota_against(BLOMP, container, (403, "0", &[])).await;
            assert_eq!(read.unwrap(), (23, GIB40, GIB40 - 23), "{container:?}");
        }
    }

    /// A user of one container may be refused the account for ever: the bytes
    /// the container gave stay, with the plan its host publishes or no limit.
    /// A 401 is such a refusal after a new login, and an error when that login
    /// itself fails.
    #[tokio::test]
    async fn a_refused_account_leaves_the_bytes_of_the_container() {
        let open: HeadAnswer = (204, "23", &[]);
        let refused = quota_against(OWN, open, (403, "0", &[])).await;
        assert_eq!(refused.unwrap(), (23, 0, 0));
        let empty = quota_against(OWN, (204, "0", &[]), (403, "0", &[])).await;
        assert!(
            matches!(empty, Err(ProviderError::PermissionDenied(_))),
            "{empty:?}"
        );

        for (login, expected) in [(200, Some((23, 0))), (403, None)] {
            let app = axum::Router::new().fallback(axum::routing::any(
                move |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
                    let host = headers["host"].to_str().unwrap();
                    let answer = axum::response::Response::builder();
                    let answer = match uri.path() {
                        "/auth/v1.0" => answer
                            .status(login)
                            .header("x-storage-url", format!("http://{host}/v1/AUTH_a"))
                            .header("x-auth-token", "new"),
                        "/v1/AUTH_a/c" => answer.status(204).header("x-container-bytes-used", "23"),
                        "/v1/AUTH_a" => answer.status(401),
                        _ => answer.status(404),
                    };
                    answer.body(axum::body::Body::empty()).unwrap()
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = cleartext_opted_in_provider();
            provider.config.auth_url = origin.clone();
            provider.auth = Some(SwiftAuth {
                token: SecretString::from("old".to_string()),
                storage_url: format!("{origin}/v1/AUTH_a"),
                obtained_at: Instant::now(),
            });
            provider.container = "c".to_string();
            provider.connected = true;
            let read = provider.storage_info().await;
            assert_eq!(
                read.as_ref().ok().map(|info| (info.used, info.total)),
                expected,
                "login {login}: {read:?}"
            );
        }
    }

    /// A failed question hides a limit the profile may have saved. Answered as
    /// "no limit", it replaced that figure.
    #[tokio::test]
    async fn a_quota_question_that_fails_is_an_error() {
        let open: HeadAnswer = (204, "23", &[]);
        for (host, container, account) in [
            (OWN, open, 503),
            (BLOMP, open, 503),
            (OWN, (503, "0", &[]), 204),
            (OWN, (403, "0", &[]), 204),
            (OWN, (503, "0", &[]), 503),
        ] {
            let read = quota_against(host, container, (account, "50", &[])).await;
            let refused = container.0 == 403;
            assert!(
                match &read {
                    Err(ProviderError::PermissionDenied(_)) => refused,
                    Err(ProviderError::ServerError(_)) => !refused,
                    _ => false,
                },
                "{host} {container:?} {account}: {read:?}"
            );
        }
    }

    /// Upload a 300 KB file through the object PUT to a local storage double
    /// answering `status` (503 first when `busy_first`); returns the outcome,
    /// the progress updates and the body length of every PUT it read.
    async fn object_put_against_fixture(
        status: u16,
        busy_first: bool,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>, Vec<usize>) {
        use crate::providers::upload_progress::fixture::{
            recorder, serve_logged, temp_file, Route,
        };
        let mut route = Route::put("/v1/AUTH_a/c/f.dat", status, "");
        if busy_first {
            route = route.busy_first();
        }
        let (base, server, received) = serve_logged(vec![route]).await;
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("{base}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = p
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        let puts = received
            .lock()
            .unwrap()
            .iter()
            .map(|&(_, len)| len)
            .collect();
        (outcome, updates, puts)
    }

    /// #368: the object PUT, every file up to 5 GiB, reported only the total
    /// after Swift's answer. The bar now follows the bytes going out and
    /// reaches 100 only on success. A gateway error after consuming a PUT
    /// is uncertain: replaying can create another object version.
    #[tokio::test]
    async fn object_put_reports_progress_but_does_not_replay_an_ambiguous_write() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates, puts) = object_put_against_fixture(201, false).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(puts, [300 * 1024]);
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates, _) = object_put_against_fixture(403, false).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);

        let (outcome, updates, puts) = object_put_against_fixture(201, true).await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(
            puts,
            [300 * 1024],
            "an uncertain PUT must not create another version"
        );
        assert_real_progress(&updates, 300 * 1024, false);
    }

    /// Every request the storage double received: method, raw path (as
    /// sent, percent-encoding included), `X-Copy-From`, body.
    type StorageLog =
        std::sync::Arc<std::sync::Mutex<Vec<(String, String, Option<String>, String)>>>;

    /// A storage double at `/v1/AUTH_a` for container `my box`. HEAD finds
    /// an object only if its raw path is in `existing`; GET lists `listing`;
    /// PUT, DELETE and the bulk-delete POST succeed.
    async fn provider_on_storage(
        existing: &'static [&'static str],
        listing: serde_json::Value,
    ) -> (SwiftProvider, StorageLog) {
        provider_on_storage_without(existing, listing, &[]).await
    }

    /// [`provider_on_storage`] where a copy from one of `absent` (an
    /// `X-Copy-From` value) answers 404, as Swift does for a missing source.
    async fn provider_on_storage_without(
        existing: &'static [&'static str],
        listing: serde_json::Value,
        absent: &'static [&'static str],
    ) -> (SwiftProvider, StorageLog) {
        let log: StorageLog = Default::default();
        let seen = std::sync::Arc::clone(&log);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = std::sync::Arc::clone(&seen);
                let listing = listing.clone();
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    // A listing past `marker` holds only the names after it,
                    // as on Swift: a paging loop sees its last page empty.
                    let marker = req
                        .uri()
                        .query()
                        .unwrap_or("")
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("marker="))
                        .map(|m| urlencoding::decode(m).unwrap().to_string());
                    let copy_from = req
                        .headers()
                        .get("x-copy-from")
                        .map(|v| v.to_str().unwrap().to_string());
                    let from_absent = copy_from
                        .as_deref()
                        .is_some_and(|source| absent.contains(&source));
                    // A source named NOCOPY is one this server cannot copy;
                    // BUSY answers 503, DROP closes without an answer.
                    let unavailable = copy_from
                        .as_deref()
                        .is_some_and(|source| source.contains("BUSY"));
                    let drops = copy_from
                        .as_deref()
                        .is_some_and(|source| source.contains("DROP"));
                    let cannot_copy = copy_from
                        .as_deref()
                        .is_some_and(|source| source.contains("NOCOPY"));
                    // Swift's copy middleware sends the client's conditional
                    // headers to the GET of the source, which exists: a copy
                    // with `If-None-Match: *` always answers 304.
                    let conditional_copy =
                        copy_from.is_some() && req.headers().contains_key("if-none-match");
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    let body = String::from_utf8_lossy(&body).to_string();
                    seen.lock()
                        .unwrap()
                        .push((method.clone(), path.clone(), copy_from, body));
                    if drops {
                        panic!("the server took the copy and dropped its answer");
                    }
                    let status = match method.as_str() {
                        "HEAD" if existing.contains(&path.as_str()) => 200,
                        "HEAD" => 404,
                        "PUT" if from_absent => 404,
                        "PUT" if cannot_copy => 501,
                        "PUT" if unavailable => 503,
                        "PUT" if conditional_copy => 304,
                        "PUT" => 201,
                        "DELETE" => 204,
                        _ => 200,
                    };
                    let body = match (method.as_str(), &marker, listing.as_array()) {
                        ("GET", Some(marker), Some(entries)) => serde_json::Value::Array(
                            entries
                                .iter()
                                .filter(|entry| {
                                    entry["name"]
                                        .as_str()
                                        .is_some_and(|name| name > marker.as_str())
                                })
                                .cloned()
                                .collect(),
                        )
                        .to_string(),
                        ("GET", _, _) => listing.to_string(),
                        _ => String::new(),
                    };
                    axum::response::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "my box".to_string();
        (p, log)
    }

    /// A download that fills the disk leaves the file it was to replace whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_download_that_fills_the_disk_keeps_the_file_there() {
        use super::super::atomic_write::full_disk;
        full_disk::run(
            module_path!(),
            "a_download_that_fills_the_disk_keeps_the_file_there",
            async {
                let object = serde_json::json!("s".repeat(full_disk::BODY));
                let (mut provider, _) = provider_on_storage(&[], object).await;
                full_disk::keeps_the_file_there(&mut provider, "/a.txt").await;
            },
        );
    }

    #[test]
    fn object_reference_encodes_container_and_object_names() {
        let mut p = test_provider();
        p.container = "my box".to_string();
        assert_eq!(
            p.object_reference("d/\u{e9}t\u{e9} 25%.txt"),
            "/my%20box/d/%C3%A9t%C3%A9%2025%25.txt"
        );
    }

    #[tokio::test]
    async fn rename_copies_from_an_encoded_source_then_deletes_it() {
        let (mut p, log) = provider_on_storage(&[], serde_json::json!([])).await;
        p.rename("/d/\u{e9}t\u{e9} 25%.txt", "/d/x.txt")
            .await
            .expect("rename");
        let log = log.lock().unwrap().clone();
        let put = log.iter().find(|r| r.0 == "PUT").expect("a PUT");
        assert_eq!(put.1, "/v1/AUTH_a/my%20box/d/x.txt");
        assert_eq!(
            put.2.as_deref(),
            Some("/my%20box/d/%C3%A9t%C3%A9%2025%25.txt")
        );
        assert!(log
            .iter()
            .any(|r| r.0 == "DELETE" && r.1 == "/v1/AUTH_a/my%20box/d/%C3%A9t%C3%A9%2025%25.txt"));
    }

    #[tokio::test]
    async fn rename_refuses_an_existing_destination_before_copying() {
        let (mut p, log) =
            provider_on_storage(&["/v1/AUTH_a/my%20box/d/x.txt"], serde_json::json!([])).await;
        let outcome = p.rename("/d/a.txt", "/d/x.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(!log
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.0 == "PUT" || r.0 == "DELETE"));
    }

    /// A missing source answered the copy with 404, reported as a server
    /// error (CLI exit 10, seen live on Blomp): it is NotFound, and nothing
    /// is deleted.
    #[tokio::test]
    async fn rename_of_a_missing_source_is_not_found() {
        let (mut p, log) =
            provider_on_storage_without(&[], serde_json::json!([]), &["/my%20box/d/a.txt"]).await;
        let outcome = p.rename("/d/a.txt", "/d/x.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(!log.lock().unwrap().iter().any(|r| r.0 == "DELETE"));
    }

    /// `replace` is the verb for "put this over that" (CLI `edit`, MCP
    /// `remote_edit`, the AeroCrypt marker publish), and the trait default
    /// forwards it to `rename`, which refuses an occupied destination.
    #[tokio::test]
    async fn replace_copies_the_source_over_an_existing_destination() {
        let (mut p, log) =
            provider_on_storage(&["/v1/AUTH_a/my%20box/d/x.txt"], serde_json::json!([])).await;
        p.replace("/d/a.txt", "/d/x.txt").await.expect("replace");
        let log = log.lock().unwrap().clone();
        let put = log.iter().find(|r| r.0 == "PUT").expect("a PUT");
        assert_eq!(put.1, "/v1/AUTH_a/my%20box/d/x.txt");
        assert_eq!(put.2.as_deref(), Some("/my%20box/d/a.txt"));
        assert!(log
            .iter()
            .any(|r| r.0 == "DELETE" && r.1 == "/v1/AUTH_a/my%20box/d/a.txt"));
    }

    /// A folder is only the prefix of the objects under it, so the HEAD of
    /// `d/x.txt` found nothing and the copy put an object `d/x.txt` beside
    /// the folder `d/x.txt/`. A rename or a replace of a file onto it is
    /// refused before anything is copied.
    #[tokio::test]
    async fn a_file_onto_a_prefix_folder_is_refused_before_copying() {
        let (mut p, log) = provider_on_storage(
            &[],
            serde_json::json!([{ "name": "d/x.txt/y.txt", "bytes": 1 }]),
        )
        .await;
        let renamed = p.rename("/d/a.txt", "/d/x.txt").await;
        let replaced = p.replace("/d/a.txt", "/d/x.txt").await;
        for outcome in [renamed, replaced] {
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{outcome:?}"
            );
        }
        let log = log.lock().unwrap().clone();
        assert!(
            !log.iter().any(|r| r.0 == "PUT" || r.0 == "DELETE"),
            "{log:?}"
        );
        assert!(
            log.iter().any(|r| r.0 == "GET"),
            "the folder was looked for: {log:?}"
        );
    }

    /// A folder made a moment earlier has its marker object, which a HEAD
    /// reads back at once, but the eventually consistent container listing
    /// did not list it yet: the look found no folder and the copy put an
    /// object beside it under its name (live on Blomp). The marker is
    /// looked at first.
    #[tokio::test]
    async fn a_folder_the_listing_does_not_show_yet_is_found_by_its_marker() {
        let (mut p, log) =
            provider_on_storage(&["/v1/AUTH_a/my%20box/d/x.txt/"], serde_json::json!([])).await;
        let outcome = p.rename("/d/a.txt", "/d/x.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let log = log.lock().unwrap().clone();
        assert!(
            !log.iter().any(|r| r.0 == "PUT" || r.0 == "DELETE"),
            "{log:?}"
        );
    }

    /// A copy-then-delete onto itself would delete the only copy.
    #[tokio::test]
    async fn rename_or_replace_onto_the_same_path_is_a_no_op() {
        let (mut p, log) =
            provider_on_storage(&["/v1/AUTH_a/my%20box/d/a.txt"], serde_json::json!([])).await;
        p.rename("/d/a.txt", "/d/a.txt").await.expect("rename");
        p.replace("/d/a.txt", "d/a.txt").await.expect("replace");
        assert!(!log
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.0 == "PUT" || r.0 == "DELETE"));
    }

    /// Records what a server copy reports, and stops once `stop_after`
    /// objects are done.
    #[derive(Default)]
    struct CopyRecorder {
        planned: std::sync::Mutex<Vec<u64>>,
        done: std::sync::Mutex<Vec<String>>,
        stop_after: Option<usize>,
    }

    impl crate::providers::ServerCopyObserver for CopyRecorder {
        fn planned(&self, objects: u64, _bytes: Option<u64>) {
            self.planned.lock().unwrap().push(objects);
        }
        fn object_done(&self, key: &str, _bytes: Option<u64>) {
            self.done.lock().unwrap().push(key.to_string());
        }
        fn should_stop(&self) -> bool {
            self.stop_after
                .is_some_and(|after| self.done.lock().unwrap().len() >= after)
        }
    }

    fn folder_listing() -> serde_json::Value {
        serde_json::json!([
            { "name": "d/", "bytes": 0 },
            { "name": "d/a.txt", "bytes": 1 },
            { "name": "d/sub/b.txt", "bytes": 2 },
        ])
    }

    fn copies(log: &StorageLog) -> Vec<(String, Option<String>)> {
        log.lock()
            .unwrap()
            .iter()
            .filter(|r| r.0 == "PUT")
            .map(|r| (r.1.clone(), r.2.clone()))
            .collect()
    }

    /// CodeRabbit on #1752: a Stop pressed while the last target is looked
    /// at sends no copy for it, and the walk ends as stopped, not copied.
    #[tokio::test]
    async fn a_stop_during_the_look_at_a_target_copies_nothing_more() {
        struct StopAtHead(StorageLog, &'static str);
        impl crate::providers::ServerCopyObserver for StopAtHead {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, _: &str, _: Option<u64>) {}
            fn should_stop(&self) -> bool {
                let log = self.0.lock().unwrap();
                log.iter().any(|r| r.0 == "HEAD" && r.1 == self.1)
            }
        }
        let last = "/v1/AUTH_a/my%20box/e/sub/b.txt";
        let (mut p, log) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], folder_listing()).await;
        let observer = StopAtHead(StorageLog::clone(&log), last);
        let outcome = p.server_side_copy_observed("/d", "/e", &observer).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        let copies = copies(&log);
        assert_eq!(copies.len(), 2, "{copies:?}");
        assert!(copies.iter().all(|copy| copy.0 != last), "{copies:?}");
    }

    /// #1633 follow-up: a folder is a prefix, so its copy is one PUT per
    /// object, counted; one PUT on the folder's name copied only its marker.
    #[tokio::test]
    async fn a_folder_copy_copies_every_object_under_it_and_counts_them() {
        let (mut p, log) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], folder_listing()).await;
        let recorder = CopyRecorder::default();
        p.server_side_copy_observed("/d", "/e", &recorder)
            .await
            .expect("copy");
        assert_eq!(
            copies(&log),
            vec![
                (
                    "/v1/AUTH_a/my%20box/e/".to_string(),
                    Some("/my%20box/d/".to_string())
                ),
                (
                    "/v1/AUTH_a/my%20box/e/a.txt".to_string(),
                    Some("/my%20box/d/a.txt".to_string())
                ),
                (
                    "/v1/AUTH_a/my%20box/e/sub/b.txt".to_string(),
                    Some("/my%20box/d/sub/b.txt".to_string())
                ),
            ]
        );
        assert_eq!(*recorder.planned.lock().unwrap(), vec![3]);
        assert_eq!(
            *recorder.done.lock().unwrap(),
            vec!["d/", "d/a.txt", "d/sub/b.txt"]
        );
    }

    #[tokio::test]
    async fn a_stop_halts_a_folder_copy_between_objects() {
        let (mut p, log) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], folder_listing()).await;
        let recorder = CopyRecorder {
            stop_after: Some(1),
            ..Default::default()
        };
        let outcome = p.server_side_copy_observed("/d", "/e", &recorder).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(copies(&log).len(), 1);
        assert!(!log.lock().unwrap().iter().any(|r| r.0 == "DELETE"));
    }

    #[tokio::test]
    async fn a_folder_is_not_copied_into_itself() {
        let (mut p, log) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], folder_listing()).await;
        let outcome = p.server_side_copy("/d", "/d/inner").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(_))),
            "{outcome:?}"
        );
        assert!(copies(&log).is_empty());
    }

    /// Quick F10: a listed name with a `..` segment would be copied through
    /// a PUT URL the parser rewrites, onto an object outside the
    /// destination. The copy is refused before any object is copied.
    #[tokio::test]
    async fn a_folder_copy_refuses_a_name_that_would_land_outside_its_destination() {
        let listing = serde_json::json!([
            { "name": "d/a.txt", "bytes": 1 },
            { "name": "d/../keep", "bytes": 1 },
        ]);
        let (mut p, log) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], listing).await;
        let outcome = p.server_side_copy("/d", "/e").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(_))),
            "{outcome:?}"
        );
        assert!(copies(&log).is_empty());
    }

    /// CodeRabbit on #1752: an object and a folder that share a name. Without
    /// a slash the object is copied; with it, the folder.
    #[tokio::test]
    async fn an_object_beside_a_same_named_folder_is_copied_as_the_file() {
        let existing: &[&str] = &["/v1/AUTH_a/my%20box/d", "/v1/AUTH_a/my%20box/d/"];
        let (mut p, log) = provider_on_storage(existing, folder_listing()).await;
        p.server_side_copy("/d", "/e").await.expect("file copy");
        assert_eq!(
            copies(&log),
            vec![(
                "/v1/AUTH_a/my%20box/e".to_string(),
                Some("/my%20box/d".to_string())
            )]
        );
        let (mut p, log) = provider_on_storage(existing, folder_listing()).await;
        p.server_side_copy("/d/", "/e").await.expect("folder copy");
        assert_eq!(copies(&log).len(), 3, "{:?}", copies(&log));
    }

    /// CodeRabbit on #1752: a folder whose marker answers while its listing
    /// is still empty is copied as its marker.
    #[tokio::test]
    async fn a_folder_with_an_empty_listing_is_copied_as_its_marker() {
        let (mut p, log) =
            provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], serde_json::json!([])).await;
        p.server_side_copy("/d", "/e").await.expect("marker copy");
        assert_eq!(
            copies(&log),
            vec![(
                "/v1/AUTH_a/my%20box/e/".to_string(),
                Some("/my%20box/d/".to_string())
            )]
        );
    }

    /// CodeRabbit on #1752: a folder copy onto an occupied destination is
    /// refused before any object is copied, whether the destination is an
    /// object or holds objects under it.
    #[tokio::test]
    async fn a_folder_copy_onto_an_occupied_destination_copies_nothing() {
        let (mut p, log) = provider_on_storage(
            &["/v1/AUTH_a/my%20box/d/", "/v1/AUTH_a/my%20box/e"],
            folder_listing(),
        )
        .await;
        let outcome = p.server_side_copy("/d", "/e").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(copies(&log).is_empty());

        let listing = serde_json::json!([
            { "name": "d/a.txt", "bytes": 1 },
            { "name": "e/kept.txt", "bytes": 1 },
        ]);
        let (mut p, log) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], listing).await;
        let outcome = p.server_side_copy("/d/", "/e").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(copies(&log).is_empty());
    }

    /// CodeRabbit on #1752: a failure after some objects were copied is a
    /// partial copy (never retried another way), and a session token a
    /// remote name reflects is withheld from its message.
    #[tokio::test]
    async fn a_failed_folder_copy_is_partial_and_withholds_the_session_token() {
        let listing = serde_json::json!([
            { "name": "d/a.txt", "bytes": 1 },
            { "name": "d/tok-SECRET-123456", "bytes": 1 },
        ]);
        let (mut p, _) = provider_on_storage_without(
            &["/v1/AUTH_a/my%20box/d/"],
            listing,
            &["/my%20box/d/tok-SECRET-123456"],
        )
        .await;
        p.auth.as_mut().unwrap().token = SecretString::from("tok-SECRET-123456".to_string());
        let outcome = p.server_side_copy("/d", "/e").await;
        let Err(ProviderError::PartialCopy(message)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(message.contains("Copied 1 of 2"), "{message}");
        assert!(!message.contains("tok-SECRET-123456"), "{message}");
        assert!(!crate::copy_fallback::should_attempt_copy_fallback(
            &ProviderError::PartialCopy(message)
        ));
    }

    /// The look that tells a file from a folder names the source too: a
    /// session token that name reflects is withheld from its error.
    #[tokio::test]
    async fn a_failed_look_at_the_source_withholds_the_session_token() {
        use crate::providers::copy_stop::fixture;
        let (base, seen) = fixture::serve(|request, _| {
            let marker = request.starts_with("HEAD /v1/AUTH_a/c/d/tok-SECRET-123456/ ");
            fixture::reply(if marker { 403 } else { 404 }, "")
        })
        .await;
        let mut provider = cleartext_opted_in_provider();
        provider.auth = Some(SwiftAuth {
            token: SecretString::from("tok-SECRET-123456".to_string()),
            storage_url: format!("{base}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        provider.container = "c".to_string();
        let copy = provider.server_side_copy_observed("/d/tok-SECRET-123456", "/e", seen.as_ref());
        let error = copy.await.unwrap_err().to_string();
        assert!(error.contains("Looking at d/[REDACTED]/"), "{error}");
        assert!(!error.contains("tok-SECRET-123456"), "{error}");
        assert_eq!(seen.count("PUT"), 0);
    }

    /// The names told to the observer are what a message may show: a session
    /// token one of them reflects is withheld, for a file and in a folder.
    #[tokio::test]
    async fn a_copied_name_that_reflects_the_session_token_is_withheld() {
        let listing = serde_json::json!([{ "name": "d/tok-SECRET-123456", "bytes": 1 }]);
        for (existing, from) in [
            (&["/v1/AUTH_a/my%20box/d/"][..], "/d"),
            (
                &["/v1/AUTH_a/my%20box/d/tok-SECRET-123456"][..],
                "/d/tok-SECRET-123456",
            ),
        ] {
            let (mut p, _) = provider_on_storage(existing, listing.clone()).await;
            p.auth.as_mut().unwrap().token = SecretString::from("tok-SECRET-123456".to_string());
            let recorder = CopyRecorder::default();
            p.server_side_copy_observed(from, "/e", &recorder)
                .await
                .unwrap_or_else(|error| panic!("{from}: {error:?}"));
            assert_eq!(*recorder.done.lock().unwrap(), vec!["d/[REDACTED]"]);
        }
    }

    /// CodeRabbit on #1752: TempAuth and Keystone take a token of any length.
    /// One too short to cut out of a word withholds the text that holds it,
    /// and a partial copy still says to check the destination.
    #[tokio::test]
    async fn a_short_session_token_is_withheld_too() {
        for token in ["q7Z", "q7Z/x9W"] {
            let encoded = urlencoding::encode(token).into_owned();
            let mut p = cleartext_opted_in_provider();
            p.auth = Some(SwiftAuth {
                token: SecretString::from(token.to_string()),
                storage_url: "https://s.example/v1/AUTH_a".to_string(),
                obtained_at: Instant::now(),
            });
            for held in [token, encoded.as_str()] {
                let text = format!("Looking at d/a{held}b/ failed");
                let other = p.withhold_session_in(ProviderError::Other(text.clone()));
                let ProviderError::Other(shown) = other else {
                    panic!("{other:?}");
                };
                assert!(!shown.contains(held), "{shown}");
                assert!(shown.contains("withheld"), "{shown}");
                let partial = p.withhold_session_in(ProviderError::PartialCopy(text));
                let ProviderError::PartialCopy(shown) = partial else {
                    panic!("{partial:?}");
                };
                assert!(!shown.contains(held), "{shown}");
                assert!(shown.contains("check the destination"), "{shown}");
            }
            let kept = p.withhold_session("Looking at d/plain/ failed");
            assert_eq!(kept, "Looking at d/plain/ failed");
        }
    }

    /// The same through a real folder copy: the name of the object that
    /// failed reflects a short token.
    #[tokio::test]
    async fn a_failed_folder_copy_withholds_a_short_session_token() {
        let listing = serde_json::json!([
            { "name": "d/a.txt", "bytes": 1 },
            { "name": "d/q7Z", "bytes": 1 },
        ]);
        let (mut p, _) =
            provider_on_storage_without(&["/v1/AUTH_a/my%20box/d/"], listing, &["/my%20box/d/q7Z"])
                .await;
        p.auth.as_mut().unwrap().token = SecretString::from("q7Z".to_string());
        let outcome = p.server_side_copy("/d", "/e").await;
        let Err(ProviderError::PartialCopy(message)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(!message.contains("q7Z"), "{message}");
        assert!(message.contains("check the destination"), "{message}");
    }

    /// CodeRabbit on #1752: a server that refuses the first object (HTTP
    /// 501) wrote nothing, so the refusal stands as it is and the copy can
    /// go on another way; a refusal after an object was copied is partial.
    #[tokio::test]
    async fn a_refused_first_object_keeps_the_fallback_open() {
        let listing = serde_json::json!([
            { "name": "d/NOCOPY-a.txt", "bytes": 1 },
            { "name": "d/b.txt", "bytes": 1 },
        ]);
        let (mut p, log) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], listing).await;
        let error = p.server_side_copy("/d", "/e").await.unwrap_err();
        assert!(
            matches!(error, ProviderError::ServerError(ref m) if m.contains("501")),
            "{error:?}"
        );
        assert!(crate::copy_fallback::should_attempt_copy_fallback(&error));
        let puts = log.lock().unwrap().iter().filter(|r| r.0 == "PUT").count();
        assert_eq!(puts, 1);
        let listing = serde_json::json!([
            { "name": "d/a.txt", "bytes": 1 },
            { "name": "d/NOCOPY-b.txt", "bytes": 1 },
        ]);
        let (mut p, _) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], listing).await;
        let error = p.server_side_copy("/d", "/e").await.unwrap_err();
        assert!(matches!(error, ProviderError::PartialCopy(_)), "{error:?}");
        assert!(!crate::copy_fallback::should_attempt_copy_fallback(&error));
    }

    /// CodeRabbit on #1752: a first object answered with a 503, or not
    /// answered at all, may have been written: `copied == 0` alone does not
    /// open the fallback, and the message says to check the destination.
    #[tokio::test]
    async fn a_first_object_that_may_be_written_is_a_partial_copy() {
        for name in ["d/BUSY.txt", "d/DROP.txt"] {
            let listing = serde_json::json!([{ "name": name, "bytes": 1 }]);
            let (mut p, _) = provider_on_storage(&["/v1/AUTH_a/my%20box/d/"], listing).await;
            let error = p.server_side_copy("/d", "/e").await.unwrap_err();
            assert!(
                matches!(error, ProviderError::PartialCopy(ref m) if m.contains("Copied 0 of 1")),
                "{name}: {error:?}"
            );
            assert!(!crate::copy_fallback::should_attempt_copy_fallback(&error));
        }
    }

    /// CodeRabbit on #1752: the emptiness check does not reserve the
    /// destination, so each target is looked at right before its copy: an
    /// object another writer put there meanwhile is left untouched, and the
    /// message does not ask to remove the destination wholesale. The look is
    /// a HEAD, not `If-None-Match: *`, which fails every copy on Swift.
    #[tokio::test]
    async fn a_folder_copy_never_overwrites_an_object_that_appeared_meanwhile() {
        let listing = serde_json::json!([
            { "name": "d/a.txt", "bytes": 1 },
            { "name": "d/b.txt", "bytes": 1 },
        ]);
        let (mut p, log) = provider_on_storage(
            &["/v1/AUTH_a/my%20box/d/", "/v1/AUTH_a/my%20box/e/b.txt"],
            listing.clone(),
        )
        .await;
        let outcome = p.server_side_copy("/d", "/e").await;
        let Err(ProviderError::PartialCopy(message)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(message.contains("Copied 1 of 2"), "{message}");
        assert!(message.contains("left untouched"), "{message}");
        assert!(!message.contains("remove e"), "{message}");
        assert!(
            message.contains("check it before removing anything"),
            "{message}"
        );
        let puts: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.0 == "PUT")
            .map(|r| r.1.clone())
            .collect();
        assert_eq!(puts, vec!["/v1/AUTH_a/my%20box/e/a.txt"]);
        let (mut p, log) = provider_on_storage(
            &["/v1/AUTH_a/my%20box/d/", "/v1/AUTH_a/my%20box/e/a.txt"],
            listing,
        )
        .await;
        let error = p.server_side_copy("/d", "/e").await.unwrap_err();
        assert!(
            matches!(error, ProviderError::AlreadyExists(ref m) if m.contains("left untouched")),
            "{error:?}"
        );
        assert!(log.lock().unwrap().iter().all(|r| r.0 != "PUT"));
    }

    #[tokio::test]
    async fn server_side_copy_sends_an_encoded_source() {
        let (mut p, log) = provider_on_storage(&[], serde_json::json!([])).await;
        p.server_side_copy("/d/a b%.txt", "/d/c.txt")
            .await
            .expect("copy");
        let log = log.lock().unwrap().clone();
        let put = log.iter().find(|r| r.0 == "PUT").expect("a PUT");
        assert_eq!(put.2.as_deref(), Some("/my%20box/d/a%20b%25.txt"));
    }

    #[tokio::test]
    async fn bulk_delete_lines_name_the_objects_url_encoded() {
        let (mut p, log) = provider_on_storage(
            &[],
            serde_json::json!([{ "name": "d/a b%.txt", "bytes": 1 }]),
        )
        .await;
        p.rmdir_recursive("/d").await.expect("recursive delete");
        let log = log.lock().unwrap().clone();
        let bulk = log.iter().find(|r| r.0 == "POST").expect("a bulk delete");
        assert_eq!(bulk.3, "/my%20box/d/a%20b%25.txt");
        assert!(
            log.iter()
                .any(|r| r.0 == "DELETE" && r.1 == "/v1/AUTH_a/my%20box/d/"),
            "the folder marker goes last, once the pages are deleted: {log:?}"
        );
    }

    /// A listing of the prefix `d/` that names an object outside it, as a
    /// listing that ignored `prefix` would, had the recursive delete remove
    /// that object. The delete fails before it deletes anything.
    #[tokio::test]
    async fn a_recursive_delete_never_deletes_an_object_outside_the_prefix() {
        let (mut p, log) = provider_on_storage(
            &[],
            serde_json::json!([
                { "name": "d/a.txt", "bytes": 1 },
                { "name": "other/keep.txt", "bytes": 1 },
            ]),
        )
        .await;
        let outcome = p.rmdir_recursive("/d").await;
        let log = log.lock().unwrap().clone();
        assert!(outcome.is_err(), "{log:?}");
        assert!(
            log.iter().all(|r| r.0 == "GET"),
            "nothing is deleted: {log:?}"
        );
    }

    /// A folder of more than one page used to be deleted only up to the first
    /// `limit=10000`, and the call still answered Ok. Both pages are deleted.
    #[tokio::test]
    async fn recursive_delete_follows_the_listing_marker_until_the_page_is_short() {
        let log: StorageLog = Default::default();
        let seen = std::sync::Arc::clone(&log);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = std::sync::Arc::clone(&seen);
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    let body = axum::body::to_bytes(req.into_body(), 8 << 20)
                        .await
                        .unwrap();
                    let body = String::from_utf8_lossy(&body).to_string();
                    seen.lock().unwrap().push((
                        method.clone(),
                        path,
                        Some(query.clone()),
                        body.clone(),
                    ));
                    let listing = if method == "GET" {
                        if query.contains("marker=d%2Flast") {
                            "[]".to_string()
                        } else if query.contains("marker=") {
                            r#"[{"name":"d/last","bytes":1}]"#.to_string()
                        } else {
                            let mut page = String::from("[");
                            for i in 0..10000 {
                                if i > 0 {
                                    page.push(',');
                                }
                                page.push_str(&format!(r#"{{"name":"d/f{i:05}","bytes":1}}"#));
                            }
                            page.push(']');
                            page
                        }
                    } else {
                        String::new()
                    };
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(listing))
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "my box".to_string();
        p.rmdir_recursive("/d").await.expect("both pages");
        let log = log.lock().unwrap().clone();
        let queries: Vec<&str> = log
            .iter()
            .filter(|row| row.0 == "GET")
            .map(|row| row.2.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            queries.len(),
            3,
            "a full page asks for the next one, and so does a short one, until a page \
             comes back empty: {queries:?}"
        );
        assert!(
            queries[1].contains("marker=d%2Ff09999"),
            "the second page starts after the last name of the first: {}",
            queries[1]
        );
        assert!(queries[2].contains("marker=d%2Flast"), "{}", queries[2]);
        let bulk: String = log
            .iter()
            .filter(|row| row.0 == "POST")
            .map(|row| row.3.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(bulk.contains("/my%20box/d/f00000"), "{bulk}");
        assert!(bulk.contains("/my%20box/d/f09999"), "{bulk}");
        assert!(bulk.contains("/my%20box/d/last"), "{bulk}");
        assert!(bulk.contains("/my%20box/d/"), "{bulk}");
    }

    /// L6 of the 4.2.1 closeout: a server whose listing cap is lower than
    /// the `limit=10000` asked for (Ceph RGW answers at most 1000 by
    /// default) answers short pages that are not the last one. Stopping on a
    /// short page deleted the first page and answered Ok. The listing now
    /// goes on until a page is empty, and an empty page may be a 204 with no
    /// body, which used to fail the whole delete before anything went.
    #[tokio::test]
    async fn recursive_delete_pages_a_server_with_a_smaller_listing_cap() {
        const CAP: usize = 3;
        let names: Vec<String> = (0..6).map(|i| format!("d/o{i}")).collect();
        let log: StorageLog = Default::default();
        let seen = std::sync::Arc::clone(&log);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = std::sync::Arc::clone(&seen);
                let names = names.clone();
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    let body = String::from_utf8_lossy(&body).to_string();
                    seen.lock()
                        .unwrap()
                        .push((method.clone(), path, Some(query.clone()), body));
                    if method != "GET" {
                        return axum::response::Response::builder()
                            .status(200)
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    let marker = query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("marker="))
                        .map(|m| urlencoding::decode(m).unwrap().to_string())
                        .unwrap_or_default();
                    let page: Vec<String> = names
                        .iter()
                        .filter(|name| marker.is_empty() || name.as_str() > marker.as_str())
                        .take(CAP)
                        .map(|name| format!(r#"{{"name":"{name}","bytes":1}}"#))
                        .collect();
                    if page.is_empty() {
                        return axum::response::Response::builder()
                            .status(204)
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(format!("[{}]", page.join(","))))
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();
        p.rmdir_recursive("/d").await.expect("every page");
        let log = log.lock().unwrap().clone();
        let queries: Vec<&str> = log
            .iter()
            .filter(|row| row.0 == "GET")
            .map(|row| row.2.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            queries.len(),
            3,
            "two pages of 3, then the empty 204: {queries:?}"
        );
        assert!(queries[1].contains("marker=d%2Fo2"), "{}", queries[1]);
        assert!(queries[2].contains("marker=d%2Fo5"), "{}", queries[2]);
        let bulk: String = log
            .iter()
            .filter(|row| row.0 == "POST")
            .map(|row| row.3.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for i in 0..6 {
            assert!(
                bulk.contains(&format!("/c/d/o{i}")),
                "d/o{i} not deleted: {bulk}"
            );
        }
        // Each page is deleted before the next one is asked for, so what the
        // delete holds is one page, not the whole folder.
        let methods: Vec<&str> = log.iter().map(|row| row.0.as_str()).collect();
        let first_post = methods.iter().position(|m| *m == "POST");
        let second_get = methods
            .iter()
            .enumerate()
            .filter(|(_, m)| **m == "GET")
            .nth(1)
            .map(|(i, _)| i);
        assert!(
            matches!((first_post, second_get), (Some(post), Some(get)) if post < get),
            "the first page must be deleted before the second is listed: {methods:?}"
        );
    }

    /// A delimited container listing used to stop when a page came back
    /// shorter than `limit=10000`. A server whose cap is lower (Ceph RGW
    /// answers at most 1000) then hid everything after the first page. The
    /// listing now follows `marker` until a page is empty, a 204 with no
    /// body counts as empty, and a name repeated from the marker already
    /// sent is not shown twice.
    #[tokio::test]
    async fn list_follows_a_short_page_until_the_listing_is_empty() {
        const CAP: usize = 3;
        // Byte order, the order Swift returns. `notes/c/` is a pseudo-directory.
        let rows: Vec<(&str, bool)> = vec![
            ("notes/a.txt", false),
            ("notes/b.txt", false),
            ("notes/c/", true),
            ("notes/d.txt", false),
            ("notes/e.txt", false),
            ("notes/f.txt", false),
        ];
        let log: StorageLog = Default::default();
        let seen = std::sync::Arc::clone(&log);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = std::sync::Arc::clone(&seen);
                let rows = rows.clone();
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    seen.lock().unwrap().push((
                        method.clone(),
                        path,
                        Some(query.clone()),
                        String::new(),
                    ));
                    let marker = query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("marker="))
                        .map(|m| urlencoding::decode(m).unwrap().into_owned())
                        .unwrap_or_default();
                    let mut page: Vec<(&str, bool)> = rows
                        .iter()
                        .copied()
                        .filter(|(name, _)| *name > marker.as_str())
                        .take(CAP)
                        .collect();
                    if page.is_empty() {
                        return axum::response::Response::builder()
                            .status(204)
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    // Hand the marker back at the front of the next page. It
                    // must not be listed a second time.
                    if let Some(boundary) = rows
                        .iter()
                        .copied()
                        .find(|(name, _)| !marker.is_empty() && *name == marker)
                    {
                        page.insert(0, boundary);
                    }
                    let body = page
                        .iter()
                        .map(|(name, directory)| {
                            if *directory {
                                format!(r#"{{"subdir":"{name}"}}"#)
                            } else if *name == "notes/a.txt" {
                                r#"{"name":"notes/a.txt","bytes":4,"content_type":"text/plain","hash":"abc","last_modified":"2026-01-02T03:04:05.000000"}"#.to_string()
                            } else {
                                format!(r#"{{"name":"{name}","bytes":1}}"#)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(format!("[{body}]")))
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();
        let entries = p.list("/notes").await.expect("every page");
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            ["a.txt", "b.txt", "c", "d.txt", "e.txt", "f.txt"],
            "a short page is not the end of the folder"
        );
        let folder = entries.iter().find(|entry| entry.name == "c").unwrap();
        assert!(folder.is_dir, "{folder:?}");
        assert_eq!(folder.path, "/notes/c");
        let file = entries.iter().find(|entry| entry.name == "a.txt").unwrap();
        assert_eq!(file.path, "/notes/a.txt");
        assert_eq!(file.size, 4);
        assert_eq!(file.mime_type.as_deref(), Some("text/plain"));
        assert_eq!(file.metadata.get("etag").map(String::as_str), Some("abc"));
        assert_eq!(file.modified.as_deref(), Some("2026-01-02T03:04:05.000000"));
        let queries: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.0 == "GET")
            .map(|row| row.2.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            queries.len(),
            3,
            "two short pages, then the empty 204: {queries:?}"
        );
        assert!(
            queries.iter().all(|query| query.contains("delimiter=/")
                && query.contains("prefix=notes%2F")
                && query.contains("limit=10000")),
            "{queries:?}"
        );
        assert!(
            queries[1].contains("marker=notes%2Fc%2F"),
            "the second page starts after the pseudo-directory: {}",
            queries[1]
        );
        assert!(
            queries[2].contains("marker=notes%2Ff.txt"),
            "{}",
            queries[2]
        );
    }

    /// A listing that ignores `marker` and answers the same page again must
    /// stop with an error. Treating that page as new would loop.
    #[tokio::test]
    async fn list_stops_when_a_page_does_not_advance_past_its_marker() {
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&gets);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |_req: axum::extract::Request| {
                let seen = std::sync::Arc::clone(&seen);
                async move {
                    let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // A guard for a loop in the client: the assertion below
                    // expects the error, not a hang.
                    let body = if n > 4 {
                        "[]".to_string()
                    } else {
                        r#"[{"name":"notes/a.txt","bytes":1},{"name":"notes/b.txt","bytes":1}]"#
                            .to_string()
                    };
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();
        let outcome = p.list("/notes").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref message)) if message.contains("did not advance")),
            "{outcome:?}"
        );
        assert_eq!(
            gets.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the repeated page is refused on the next read"
        );
    }

    /// Seen live on a Swift server: listing the prefix `d/` returns the
    /// zero-byte marker `d/` that `mkdir` wrote, and it came out as a child
    /// folder `d` with the path `/d`, the folder being listed. A walk that
    /// follows children listed `/d` inside `/d` again and again. The folder is
    /// not its own child; its real content is listed as before.
    #[tokio::test]
    async fn a_listing_of_the_current_folder_follows_the_cd() {
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| async move {
                let query = req.uri().query().unwrap_or("").to_string();
                if query.contains("marker=") {
                    return axum::response::Response::builder()
                        .status(204)
                        .body(axum::body::Body::empty())
                        .unwrap();
                }
                let body = if query.contains("prefix=d%2F") || query.contains("prefix=d/") {
                    r#"[{"name":"d/a.txt","bytes":1}]"#
                } else {
                    r#"[{"name":"top.txt","bytes":1}]"#
                };
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();
        p.cd("/d").await.expect("the folder");
        let inside = p.list(".").await.expect("the folder");
        assert_eq!(inside[0].path, "/d/a.txt");
        let again = p.list("./").await.expect("the folder");
        assert_eq!(again[0].path, "/d/a.txt");
        p.cd("/").await.expect("the root");
        let top = p.list(".").await.expect("the root");
        assert_eq!(top[0].path, "/top.txt");
    }

    #[tokio::test]
    async fn list_leaves_out_the_marker_of_the_folder_being_listed() {
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| async move {
                let query = req.uri().query().unwrap_or("").to_string();
                if query.contains("marker=") {
                    return axum::response::Response::builder()
                        .status(204)
                        .body(axum::body::Body::empty())
                        .unwrap();
                }
                // Byte order, as Swift returns it: the marker `d/` sorts first.
                let body = r#"[{"name":"d/","bytes":0,"content_type":"application/directory"},{"name":"d/a.txt","bytes":1},{"subdir":"d/e/"}]"#;
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();
        let entries = p.list("/d").await.expect("the listing");
        let listed: Vec<(&str, &str, bool)> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.path.as_str(), entry.is_dir))
            .collect();
        assert_eq!(
            listed,
            [("a.txt", "/d/a.txt", false), ("e", "/d/e", true)],
            "the folder `/d` is not listed inside itself"
        );
    }

    /// A storage double whose listing ignores `marker` and answers the
    /// first `cap` names still stored, the way a listing that drops the
    /// parameter would; the bulk delete removes the names it is sent.
    async fn provider_on_a_listing_that_ignores_the_marker(
        names: Vec<String>,
        cap: usize,
    ) -> (
        SwiftProvider,
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    ) {
        let stored: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(names.into_iter().collect()));
        let shared = std::sync::Arc::clone(&stored);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let stored = std::sync::Arc::clone(&shared);
                async move {
                    let method = req.method().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    let body = String::from_utf8_lossy(&body).to_string();
                    match method.as_str() {
                        "GET" => {
                            let page: Vec<String> = stored
                                .lock()
                                .unwrap()
                                .iter()
                                .take(cap)
                                .map(|name| format!(r#"{{"name":"{name}","bytes":1}}"#))
                                .collect();
                            axum::response::Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(format!("[{}]", page.join(","))))
                                .unwrap()
                        }
                        "POST" => {
                            let mut stored = stored.lock().unwrap();
                            for line in body.lines() {
                                let line = urlencoding::decode(line).unwrap();
                                if let Some(name) = line.strip_prefix("/c/") {
                                    stored.remove(name);
                                }
                            }
                            axum::response::Response::builder()
                                .status(200)
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                        _ => axum::response::Response::builder()
                            .status(204)
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();
        (p, stored)
    }

    /// L-d of the 4.2.1 closeout: against a listing that ignores `marker`,
    /// collecting every page before deleting saw the first page again and
    /// failed with "did not advance", with nothing deleted, even on a folder
    /// that fits one page, which the delete before paging did remove. With
    /// each page deleted before the next listing, the next listing starts
    /// after what is gone: a small folder is deleted as it used to be, and a
    /// larger one too.
    #[tokio::test]
    async fn recursive_delete_empties_a_folder_on_a_listing_that_ignores_the_marker() {
        for (count, cap) in [(2, 1000), (6, 3)] {
            let names: Vec<String> = (0..count).map(|i| format!("d/o{i}")).collect();
            let (mut p, stored) = provider_on_a_listing_that_ignores_the_marker(names, cap).await;
            p.rmdir_recursive("/d")
                .await
                .unwrap_or_else(|e| panic!("{count} objects, pages of {cap}: {e}"));
            {
                let seen_stored = stored.lock().unwrap().clone();
                assert!(
                    seen_stored.is_empty(),
                    "{count} objects, pages of {cap}: left {:?}",
                    seen_stored
                );
            }
        }
    }

    /// A listing that goes back to a page before the marker looped forever:
    /// the guard caught only a page ending exactly on the marker, and every
    /// name was kept in memory meanwhile. A page with no name past the
    /// marker now stops the delete with an error.
    #[tokio::test]
    async fn recursive_delete_stops_on_a_listing_that_goes_back() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&calls);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let counter = std::sync::Arc::clone(&counter);
                async move {
                    if req.method() != axum::http::Method::GET {
                        return axum::response::Response::builder()
                            .status(200)
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let page = if n.is_multiple_of(2) {
                        r#"[{"name":"d/a","bytes":1},{"name":"d/b","bytes":1}]"#
                    } else {
                        r#"[{"name":"d/c","bytes":1},{"name":"d/d","bytes":1}]"#
                    };
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(page))
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = cleartext_opted_in_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("http://{addr}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        p.container = "c".to_string();

        let outcome = tokio::time::timeout(Duration::from_secs(10), p.rmdir_recursive("/d")).await;
        let listings = calls.load(std::sync::atomic::Ordering::SeqCst);
        let outcome = outcome
            .unwrap_or_else(|_| panic!("the delete never stopped: {listings} listings in 10 s"));
        let error = outcome.expect_err("a listing that goes back cannot be deleted through");
        assert!(error.to_string().contains("did not advance"), "{error}");
        assert_eq!(listings, 3, "the third page goes back and stops it");
    }

    /// Round 2 of the 4.2.1 review: `rmdir` deleted the pseudo-folder marker
    /// and answered Ok whatever was under the prefix, so an "empty" folder
    /// stayed on the server with its objects. The prefix is listed first:
    /// anything under it but the marker refuses the removal.
    #[tokio::test]
    async fn rmdir_refuses_a_prefix_with_content_and_deletes_only_the_marker() {
        use std::sync::{Arc, Mutex};
        for (listing, expect_refusal) in [
            (
                r#"[{"name":"d/","bytes":0},{"name":"d/a","bytes":1}]"#,
                true,
            ),
            (r#"[{"name":"d/a","bytes":1}]"#, true),
            (r#"[{"name":"d/","bytes":0}]"#, false),
            ("[]", false),
        ] {
            let deletes: Arc<Mutex<Vec<String>>> = Arc::default();
            let seen = Arc::clone(&deletes);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| {
                    let seen = Arc::clone(&seen);
                    async move {
                        if req.method() == axum::http::Method::DELETE {
                            seen.lock().unwrap().push(req.uri().path().to_string());
                            return axum::response::Response::builder()
                                .status(204)
                                .body(axum::body::Body::empty())
                                .unwrap();
                        }
                        axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(listing))
                            .unwrap()
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut p = cleartext_opted_in_provider();
            p.auth = Some(SwiftAuth {
                token: SecretString::from("test-token".to_string()),
                storage_url: format!("http://{addr}/v1/AUTH_a"),
                obtained_at: Instant::now(),
            });
            p.container = "c".to_string();
            let outcome = p.rmdir("/d").await;
            let deletes = deletes.lock().unwrap();
            if expect_refusal {
                assert!(
                    matches!(outcome, Err(ProviderError::DirectoryNotEmpty(_))),
                    "{listing}: {outcome:?}"
                );
                assert!(deletes.is_empty(), "{listing}: nothing is deleted");
            } else {
                outcome.expect("an empty prefix loses its marker");
                assert_eq!(*deletes, ["/v1/AUTH_a/c/d/"], "{listing}");
            }
        }
    }

    /// The GUI's default listing path is `"."`, not `"/"`, and Swift turned that
    /// into the prefix `./`, which matches no object. The container listed as
    /// empty in the app with a 200 and no error, while the CLI (which passes
    /// `/`) listed it correctly. Live-reproduced against Blomp: `ls /` returned
    /// ten entries and `ls .` returned zero.
    #[test]
    fn a_dot_path_is_the_container_root_like_a_slash() {
        assert_eq!(SwiftProvider::normalize_path("."), "");
        assert_eq!(SwiftProvider::normalize_path("./"), "");
        assert_eq!(SwiftProvider::normalize_path("/."), "");
        assert_eq!(
            SwiftProvider::normalize_path("."),
            SwiftProvider::normalize_path("/"),
            "the GUI default and the CLI default must address the same place"
        );
        // A dot inside a path is a segment to drop, not part of a name.
        assert_eq!(SwiftProvider::normalize_path("foo/./bar"), "foo/./bar");
        // And `..` walks up rather than surviving into a prefix the server
        // would match literally.
        assert_eq!(SwiftProvider::normalize_path("foo/../bar"), "foo/../bar");
        assert_eq!(SwiftProvider::normalize_path("/foo/bar/../"), "foo/bar/..");
        // A leading `..` cannot escape the container: there is nothing above it.
        assert_eq!(SwiftProvider::normalize_path("../secrets"), "../secrets");
        // A file whose name merely contains a dot is untouched.
        assert_eq!(SwiftProvider::normalize_path("/a.txt"), "a.txt");
        assert_eq!(SwiftProvider::normalize_path("dir/.hidden"), "dir/.hidden");
    }

    #[test]
    fn normalize_path_strips_leading_and_trailing_slashes() {
        assert_eq!(SwiftProvider::normalize_path(""), "");
        assert_eq!(SwiftProvider::normalize_path("/"), "");
        assert_eq!(SwiftProvider::normalize_path("///"), "");
        assert_eq!(SwiftProvider::normalize_path("foo"), "foo");
        assert_eq!(SwiftProvider::normalize_path("/foo/bar/"), "foo/bar");
        assert_eq!(SwiftProvider::normalize_path("/a/b/c"), "a/b/c");
    }

    /// A Swift object name is an opaque key, so a repeated slash inside it is
    /// part of the name and not punctuation to tidy away. The first cut of the
    /// dot-path fix dropped every empty segment, which silently turned `a//b`
    /// into `a/b`: listing kept the server's name while rename, copy and delete
    /// went through the normalizer and addressed a different object. Raised by
    /// CodeRabbit on the pull request that introduced it.
    /// `foo/../bar` and `bar` are two DIFFERENT objects on a Swift account, because
    /// an object name is an opaque key and the server does no path resolution. The
    /// normalizer used to resolve the dot segments, so a recursive delete of the
    /// literal prefix `foo/../bar/` was sent as `bar/` and removed objects the caller
    /// never named. The property under test is the distinctness, not either value:
    /// asserting only that `foo/../bar` survives would still pass if `bar` were
    /// rewritten into it.
    #[test]
    fn dot_segments_inside_an_opaque_key_are_not_resolved() {
        assert_ne!(
            SwiftProvider::normalize_path("foo/../bar"),
            SwiftProvider::normalize_path("bar"),
            "two distinct object keys must not collapse onto one"
        );
        assert_eq!(SwiftProvider::normalize_path("foo/../bar"), "foo/../bar");
        assert_eq!(SwiftProvider::normalize_path("bar"), "bar");
        // The prefix a recursive delete builds from each of them, which is the value
        // that actually reached the server.
        assert_eq!(
            format!("{}/", SwiftProvider::normalize_path("foo/../bar")),
            "foo/../bar/"
        );
        assert_ne!(
            format!("{}/", SwiftProvider::normalize_path("foo/../bar")),
            format!("{}/", SwiftProvider::normalize_path("bar"))
        );
        // A single leading `..` is a legal key too, and used to become `secrets`.
        assert_ne!(
            SwiftProvider::normalize_path("../secrets"),
            SwiftProvider::normalize_path("secrets")
        );
    }

    /// Navigation is the place where a relative segment means what the user thinks
    /// it means, so `cd` resolves what `normalize_path` no longer touches. Without
    /// this, moving the resolution out of the normalizer would have left `cd ..`
    /// walking into a literal `..` directory that does not exist.
    #[tokio::test]
    async fn cd_resolves_relative_segments_that_the_normalizer_leaves_alone() {
        let mut provider = cleartext_opted_in_provider();
        provider.cd("/docs/reports").await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/docs/reports");
        provider.cd("..").await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/docs");
        provider.cd("./drafts").await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/docs/drafts");
        provider.cd("../..").await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/");
        // Past the root it stops, rather than producing a path with no container.
        provider.cd("..").await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/");
    }

    #[test]
    fn normalize_path_keeps_repeated_slashes_inside_the_name() {
        assert_eq!(SwiftProvider::normalize_path("a//b"), "a//b");
        assert_eq!(SwiftProvider::normalize_path("/a//b/"), "a//b");
        assert_eq!(
            SwiftProvider::normalize_path("dir//sub///file.txt"),
            "dir//sub///file.txt"
        );
        // Framing still goes, and the dot segments still resolve around them.
        assert_eq!(SwiftProvider::normalize_path("//a//b//"), "a//b");
        assert_eq!(SwiftProvider::normalize_path("a//./b"), "a//./b");
    }

    #[test]
    fn md5_hex_produces_stable_hex_digest() {
        let digest = md5_hex(b"hello");
        assert_eq!(digest, "5d41402abc4b2a76b9719d911017c592");
        // md5 of empty
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn object_url_returns_error_when_not_authenticated() {
        let p = test_provider();
        // Without having authenticated, storage_url is unavailable → error
        assert!(p.object_url("some/object").is_err());
    }

    #[test]
    fn swift_auth_is_valid_within_ttl() {
        let auth = SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: "https://obj.example.com/v1/AUTH_a".to_string(),
            obtained_at: Instant::now(),
        };
        assert!(auth.is_valid());
    }

    #[test]
    fn storage_endpoint_rejects_credentials_and_malformed_urls() {
        let p = test_provider();
        assert_eq!(
            p.validate_storage_endpoint("https://objects.example.net/v1/AUTH_a/")
                .unwrap(),
            "https://objects.example.net/v1/AUTH_a"
        );
        assert!(p
            .validate_storage_endpoint("https://user:pw@objects.example.net/v1/AUTH_a")
            .is_err());
        assert!(p
            .validate_storage_endpoint("ftp://objects.example.net/v1/AUTH_a")
            .is_err());
        assert!(p.validate_storage_endpoint("not-a-url").is_err());
    }

    /// An HTTPS-authenticated session must not silently continue over cleartext.
    /// The catalog naming the endpoint proves it is authentic, not that the path
    /// to it is private, and the endpoint carries `X-Auth-Token`, which is a
    /// bearer credential for the whole account. v4.1.7 refused this; v4.1.8
    /// briefly accepted it for every Swift account, which is what this pins.
    #[test]
    fn an_https_session_refuses_a_cleartext_storage_endpoint_by_default() {
        let p = test_provider();
        let err = p
            .validate_storage_endpoint("http://objects.example.net/v1/AUTH_a")
            .expect_err("a downgrade must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("plain HTTP") && msg.contains("unencrypted"),
            "the refusal has to say what is at stake, got: {msg}"
        );
        // The opt-in now has a control, so the refusal points at it. Both names
        // are required: the form covers the GUI, and the profile key covers the
        // CLI, MCP and AeroCloud paths that never see a form. This assertion was
        // the inverse until the control existed, and it passed by accident for a
        // moment afterwards because the new wording happened to avoid the two
        // words it forbade.
        assert!(
            msg.contains("connection form"),
            "the refusal must name the control that lifts it: {msg}"
        );
        assert!(
            msg.contains("allow_cleartext_storage_endpoint"),
            "a profile without a form needs the key named too: {msg}"
        );
    }

    /// The one deployment that motivated the change still works, because the
    /// profile opts in rather than because the guard was removed for everyone.
    /// Blomp's Keystone is HTTPS while its object store is cleartext on 8080.
    #[test]
    fn an_opted_in_profile_still_accepts_its_cleartext_endpoint() {
        let p = cleartext_opted_in_provider();
        assert_eq!(
            p.validate_storage_endpoint(
                "http://swiftproxy.acs.ai.net:8080/v1/AUTH_8b989f118e624ca6957e102775583f6f"
            )
            .unwrap(),
            "http://swiftproxy.acs.ai.net:8080/v1/AUTH_8b989f118e624ca6957e102775583f6f"
        );
        // Opting in relaxes the scheme, and nothing else.
        assert!(p
            .validate_storage_endpoint("http://user:pw@swiftproxy.acs.ai.net:8080/v1/AUTH_a")
            .is_err());
    }

    /// The regression this nearly shipped with: arming the guard broke every
    /// Blomp profile that already existed, because nothing backfills a new
    /// per-profile flag onto profiles saved before the flag existed, and the
    /// CLI, MCP, benchmark and AeroCloud paths never see the GUI form that
    /// would have set it. The preset declaration is what makes those work, so
    /// this pins a profile carrying only `provider_id`, which is what a saved
    /// Blomp profile actually carries.
    #[test]
    fn a_saved_blomp_profile_keeps_working_without_any_stored_flag() {
        use std::collections::HashMap;
        let mut extra = HashMap::new();
        extra.insert("provider_id".to_string(), "blomp".to_string());
        let config = super::super::ProviderConfig {
            name: "Blomp".to_string(),
            provider_type: ProviderType::Swift,
            host: "https://authenticate.blomp.com".to_string(),
            port: None,
            username: Some("user".to_string()),
            password: Some("pw".to_string()),
            initial_path: None,
            extra,
        };
        let swift = SwiftConfig::from_provider_config(&config).expect("swift config");
        assert!(
            swift.allow_cleartext_storage_endpoint,
            "the Blomp preset has to carry its own exemption"
        );
        // Only at Blomp's own auth host: the preset named on another server
        // keeps the check armed (#1506 Requested 198).
        let elsewhere = super::super::ProviderConfig {
            host: "https://keystone.attacker.example".to_string(),
            ..config.clone()
        };
        assert!(
            !SwiftConfig::from_provider_config(&elsewhere)
                .expect("swift config")
                .allow_cleartext_storage_endpoint
        );

        // And it is the preset, not Swift in general: another Swift profile with
        // no flag stays armed.
        let mut other = HashMap::new();
        other.insert("provider_id".to_string(), "custom-swift".to_string());
        let config = super::super::ProviderConfig {
            name: "Private cloud".to_string(),
            provider_type: ProviderType::Swift,
            host: "https://keystone.example.com".to_string(),
            port: None,
            username: Some("user".to_string()),
            password: Some("pw".to_string()),
            initial_path: None,
            extra: other,
        };
        let swift = SwiftConfig::from_provider_config(&config).expect("swift config");
        assert!(!swift.allow_cleartext_storage_endpoint);
    }

    /// The form reads the scheme case-insensitively and ignores outer spaces, so
    /// an address it calls Blomp has to reach Blomp here too. A schemeless host
    /// whose name starts with "http" still gets its `https://`.
    /// Plain HTTP is the exception: only the exact `http://` is accepted.
    #[test]
    fn the_auth_url_scheme_is_read_like_the_form_reads_it() {
        let config = |host: &str| {
            SwiftConfig::from_provider_config(&super::super::ProviderConfig {
                name: "Swift".to_string(),
                provider_type: ProviderType::Swift,
                host: host.to_string(),
                port: None,
                username: Some("user".to_string()),
                password: Some("pw".to_string()),
                initial_path: None,
                extra: std::collections::HashMap::new(),
            })
        };
        for (host, want) in [
            (
                "HTTPS://authenticate.blomp.com/v2.0",
                "https://authenticate.blomp.com/v2.0/tokens",
            ),
            (
                " https://authenticate.blomp.com ",
                "https://authenticate.blomp.com/v2.0/tokens",
            ),
            (
                "http://keystone.internal:5000",
                "http://keystone.internal:5000/v2.0/tokens",
            ),
            (
                "httpstore.example.com",
                "https://httpstore.example.com/v2.0/tokens",
            ),
            (
                "authenticate.blomp.com",
                "https://authenticate.blomp.com/v2.0/tokens",
            ),
        ] {
            let auth_url = config(host).expect("swift config").auth_url;
            let posted = SwiftProvider::keystone_v2_tokens_url(&auth_url);
            let parsed = reqwest::Url::parse(&posted).map(|url| url.to_string());
            assert_eq!(parsed.as_deref(), Ok(want), "{host:?}");
        }
        // The password travels in clear over http, so that scheme gets none of the
        // tolerance above. The message must not repeat the address.
        let refused = [
            "HTTP://keystone.internal",
            "Http://keystone.internal:5000",
            " http://keystone.internal",
        ];
        let not_refused: Vec<_> = refused
            .into_iter()
            .filter(|host| {
                !matches!(config(host), Err(ProviderError::InvalidConfig(message))
                    if !message.contains("keystone.internal"))
            })
            .collect();
        assert!(not_refused.is_empty(), "{not_refused:?}");
    }

    /// A cleartext Keystone was never an HTTPS session to begin with, so there is
    /// no downgrade to refuse: the consent to sign in over plain HTTP covers the
    /// token and the files too, and no second one is asked.
    #[test]
    fn a_cleartext_auth_session_is_not_a_downgrade() {
        let p = SwiftProvider::new(SwiftConfig {
            auth_url: "http://keystone.internal:5000/v3".to_string(),
            username: "user".to_string(),
            password: SecretString::from("pw".to_string()),
            verify_cert: true,
            allow_cleartext_storage_endpoint: false,
            allow_cleartext_auth: true,
        });
        assert_eq!(
            p.validate_storage_endpoint("http://objects.internal/v1/AUTH_a")
                .unwrap(),
            "http://objects.internal/v1/AUTH_a"
        );
    }

    /// A sign-in on this machine crosses no network, so it asks for no consent
    /// and stands for none: a catalog that then sends the token to another
    /// machine over plain HTTP needs the storage one.
    #[test]
    fn a_loopback_sign_in_does_not_cover_cleartext_storage_elsewhere() {
        let mut p = test_provider();
        p.config.auth_url = "http://127.0.0.1:5000".to_string();
        let message = p
            .validate_storage_endpoint("http://objects.example.net/v1/AUTH_a")
            .expect_err("the token would cross the network in clear")
            .to_string();
        assert!(
            message.contains("allow_cleartext_storage_endpoint"),
            "{message}"
        );
        for local in [
            "http://127.0.0.1:8080/v1/AUTH_a",
            "http://localhost/v1/AUTH_a",
        ] {
            assert!(p.validate_storage_endpoint(local).is_ok(), "{local}");
        }
        p.config.allow_cleartext_storage_endpoint = true;
        assert!(p
            .validate_storage_endpoint("http://objects.example.net/v1/AUTH_a")
            .is_ok());
    }

    /// Signs in at an `http://` address that is not on this machine: a name
    /// the client alone resolves to a local server. Returns the outcome and
    /// how many requests that server received.
    async fn sign_in_over_http(consent: bool, storage: bool) -> (Result<(), ProviderError>, usize) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            async {
                axum::Json(serde_json::json!({"access": {
                    "token": {"id": "tok"},
                    "serviceCatalog": [{"type": "object-store", "endpoints": [
                        {"publicURL": "http://objects.example.net/v1/AUTH_a"}
                    ]}]
                }}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = SwiftProvider::new(SwiftConfig {
            auth_url: format!("http://keystone.example.com:{}/v2.0", addr.port()),
            username: "user".to_string(),
            password: SecretString::from("pw".to_string()),
            verify_cert: true,
            allow_cleartext_storage_endpoint: storage,
            allow_cleartext_auth: consent,
        });
        p.client = Client::builder()
            .resolve("keystone.example.com", addr)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        let outcome = p.authenticate().await;
        (outcome, hits.load(Ordering::SeqCst))
    }

    /// Requested 321: without the profile's consent nothing is sent to a
    /// plain-HTTP sign-in address, the version probe included, and the refusal
    /// names the host, what is at stake and both ways to accept it. Accepting
    /// cleartext storage is not accepting a password in clear.
    #[tokio::test]
    async fn an_http_sign_in_without_consent_sends_nothing() {
        use crate::cleartext_consent::is_cleartext_refusal;
        for storage in [false, true] {
            let (outcome, requests) = sign_in_over_http(false, storage).await;
            assert_eq!(requests, 0, "storage consent: {storage}");
            let Err(ProviderError::InvalidConfig(message)) = outcome else {
                panic!("refused as a configuration to change: {outcome:?}");
            };
            for part in [
                "keystone.example.com",
                "password",
                "connection form",
                "allowCleartextAuth",
                "https://",
            ] {
                assert!(message.contains(part), "{part} missing from: {message}");
            }
            // MCP cuts a message at 200 characters: what to do is still there.
            let cut = crate::providers::sanitize_plain_error(
                &ProviderError::InvalidConfig(message.clone()).to_string(),
            );
            let safe = cut.find("https://").expect("the safe way is named");
            let accept = cut.find("profile-accept-cleartext`").expect("the command");
            assert!(safe < accept, "{cut}");
            assert!(cut.contains("connection form"), "{cut}");
            // As AeroCloud reports it: recognized, and never tried again.
            let reported = format!(
                "failed to connect provider: {}",
                ProviderError::InvalidConfig(message)
            );
            assert!(is_cleartext_refusal(&reported), "{reported}");
            assert!(!crate::sync::classify_sync_error(&reported, None).retryable);
            assert!(!is_cleartext_refusal(&format!(
                "failed to read \"/{reported}\""
            )));
        }
    }

    #[tokio::test]
    async fn an_http_sign_in_connects_once_accepted() {
        let (outcome, requests) = sign_in_over_http(true, false).await;
        outcome.expect("the profile accepted it");
        assert!(requests > 0);
    }

    /// Only the literal `true` is consent, and the preset gives none.
    #[test]
    fn only_the_profile_accepts_an_http_sign_in() {
        let accepted = |provider_id: &str, value: Option<&str>| {
            let mut extra = std::collections::HashMap::new();
            extra.insert("provider_id".to_string(), provider_id.to_string());
            if let Some(value) = value {
                extra.insert("allow_cleartext_auth".to_string(), value.to_string());
            }
            SwiftConfig::from_provider_config(&super::super::ProviderConfig {
                name: "Swift".to_string(),
                provider_type: ProviderType::Swift,
                host: "http://authenticate.blomp.com".to_string(),
                port: None,
                username: Some("user".to_string()),
                password: Some("pw".to_string()),
                initial_path: None,
                extra,
            })
            .expect("swift config")
            .allow_cleartext_auth
        };
        assert!(accepted("custom-swift", Some("true")));
        for value in [None, Some("false"), Some("yes"), Some("")] {
            assert!(!accepted("blomp", value), "{value:?}");
        }
    }

    /// An HTTPS Keystone that answers the login with a redirect to plain HTTP,
    /// on the same host or not, gets no second post there.
    #[test]
    fn a_redirect_from_https_to_http_is_another_origin() {
        let from = "https://keystone.example.com/v2.0/tokens";
        for location in [
            "http://keystone.example.com/v2.0/tokens/",
            "http://keystone.example.com:443/v2.0/tokens/",
            "http://other.example.com/v2.0/tokens",
        ] {
            let next = SwiftProvider::keystone_redirect_target(from, location).unwrap();
            assert!(!SwiftProvider::same_origin_url(from, &next), "{location}");
        }
    }

    #[test]
    fn prefer_swift_auth_error_masks_tempauth_404_behind_keystone() {
        let tempauth_404 =
            || ProviderError::AuthenticationFailed("TempAuth failed: HTTP 404 Not Found".into());
        let invalid = || ProviderError::AuthenticationFailed("Invalid credentials".into());
        match SwiftProvider::prefer_swift_auth_error(tempauth_404(), invalid()) {
            ProviderError::AuthenticationFailed(msg) => assert_eq!(msg, "Invalid credentials"),
            other => panic!("unexpected {other:?}"),
        }
        match SwiftProvider::prefer_swift_auth_error(invalid(), tempauth_404()) {
            ProviderError::AuthenticationFailed(msg) => assert_eq!(msg, "Invalid credentials"),
            other => panic!("unexpected {other:?}"),
        }
        // Both 404 → keep primary
        match SwiftProvider::prefer_swift_auth_error(tempauth_404(), tempauth_404()) {
            ProviderError::AuthenticationFailed(msg) => {
                assert!(msg.contains("TempAuth failed: HTTP 404"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn token_bearing_requests_stay_on_authenticated_storage_origin() {
        let mut p = test_provider();
        p.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: "https://objects.example.net/v1/AUTH_a".to_string(),
            obtained_at: Instant::now(),
        });
        assert!(p
            .validate_request_target("https://objects.example.net/v1/AUTH_a/container/file")
            .is_ok());
        assert!(p
            .validate_request_target("https://other.example.net/v1/AUTH_a/container/file")
            .is_err());
    }

    #[test]
    fn keystone_v2_tokens_url_does_not_append_the_suffix_twice() {
        assert_eq!(
            SwiftProvider::keystone_v2_tokens_url("https://authenticate.blomp.com"),
            "https://authenticate.blomp.com/v2.0/tokens"
        );
        assert_eq!(
            SwiftProvider::keystone_v2_tokens_url("https://authenticate.blomp.com/"),
            "https://authenticate.blomp.com/v2.0/tokens"
        );
        assert_eq!(
            SwiftProvider::keystone_v2_tokens_url("https://authenticate.blomp.com/v2.0"),
            "https://authenticate.blomp.com/v2.0/tokens"
        );
        assert_eq!(
            SwiftProvider::keystone_v2_tokens_url("https://authenticate.blomp.com/v2.0/tokens/"),
            "https://authenticate.blomp.com/v2.0/tokens"
        );
    }

    /// Blomp's tokens path has answered 301 to the same path with a trailing
    /// slash. reqwest would turn that POST into a GET. We post again, with
    /// the body, and we do not follow a 301 that leaves the host.
    #[tokio::test]
    async fn keystone_v2_reposts_a_same_origin_301_and_retries_an_off_host_one() {
        use std::sync::{Arc, Mutex};
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&log);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 64 * 1024)
                        .await
                        .unwrap_or_default();
                    if method == axum::http::Method::POST {
                        seen.lock()
                            .unwrap()
                            .push(format!("{method} {path} {}", body.len()));
                    }
                    if path == "/v2.0/tokens/"
                        && method == axum::http::Method::POST
                        && !body.is_empty()
                    {
                        let json = r#"{"access":{"token":{"id":"tok"},"serviceCatalog":[{"type":"object-store","endpoints":[{"publicURL":"http://127.0.0.1/v1/AUTH_a"}]}]}}"#;
                        return axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(json))
                            .unwrap();
                    }
                    if path == "/off/v2.0/tokens" {
                        return axum::response::Response::builder()
                            .status(301)
                            .header(
                                "location",
                                "http://leak:hunter2@127.0.0.1:1/steal?token=abc#frag",
                            )
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    axum::response::Response::builder()
                        .status(301)
                        .header("location", "/v2.0/tokens/")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });

        let mut provider = SwiftProvider::new(SwiftConfig {
            auth_url: format!("http://{addr}"),
            username: "user".to_string(),
            password: SecretString::from("pw".to_string()),
            verify_cert: true,
            allow_cleartext_storage_endpoint: true,
            allow_cleartext_auth: false,
        });
        provider
            .authenticate()
            .await
            .expect("same-origin 301 is re-posted");
        let slash = log.lock().unwrap().clone();
        assert_eq!(slash.len(), 2, "{slash:?}");
        assert!(
            slash[0].starts_with("POST /v2.0/tokens ")
                && !slash[0].contains("/v2.0/tokens/")
                && !slash[0].ends_with(" 0"),
            "the first post must carry the JSON body, got {}",
            slash[0]
        );
        assert!(
            slash[1].starts_with("POST /v2.0/tokens/ ") && !slash[1].ends_with(" 0"),
            "the redirect must be another POST with the body, got {}",
            slash[1]
        );
        assert!(provider.storage_url().unwrap().contains("AUTH_a"));

        log.lock().unwrap().clear();
        let mut off = SwiftProvider::new(SwiftConfig {
            auth_url: format!("http://{addr}/off"),
            username: "user".to_string(),
            password: SecretString::from("pw".to_string()),
            verify_cert: true,
            allow_cleartext_storage_endpoint: true,
            allow_cleartext_auth: false,
        });
        let err = off
            .authenticate()
            .await
            .expect_err("off-host 301 is not followed");
        let text = err.to_string();
        assert!(
            text.contains("301"),
            "the retry still answers 301, got: {text}"
        );
        // L5 of the 4.2.1 closeout: the 301 that is not followed names where
        // it pointed, so the next intermittent one says whether it left the
        // host. Origin and path only: no user, password, query or fragment.
        assert!(
            text.contains("http://127.0.0.1:1/steal"),
            "the error must name the Location's origin and path, got: {text}"
        );
        for secret in ["leak", "hunter2", "token=abc", "frag", "\"pw\""] {
            assert!(!text.contains(secret), "{secret} leaked into: {text}");
        }
        let off_log = log.lock().unwrap().clone();
        assert_eq!(off_log.len(), 2, "one retry, not a follow: {off_log:?}");
        assert!(
            off_log
                .iter()
                .all(|line| line.starts_with("POST /off/v2.0/tokens ")),
            "{off_log:?}"
        );
    }

    // Live smoke (ignored): confirms Blomp host forces Keystone and accepts HTTP storage URL shape.
    #[tokio::test]
    #[ignore = "network; requires BLOMP_USER + BLOMP_PASS"]
    async fn live_blomp_keystone_accepts_http_storage_url() {
        let user = std::env::var("BLOMP_USER").expect("BLOMP_USER");
        let pass = std::env::var("BLOMP_PASS").expect("BLOMP_PASS");
        let mut p = SwiftProvider::new(SwiftConfig {
            auth_url: "https://authenticate.blomp.com".into(),
            username: user,
            password: SecretString::from(pass),
            verify_cert: true,
            // Blomp's catalog publishes cleartext object storage, so the preset
            // opts in; without this the downgrade guard refuses the endpoint.
            allow_cleartext_storage_endpoint: true,
            allow_cleartext_auth: false,
        });
        p.authenticate().await.expect("blomp auth");
        let url = p.storage_url().unwrap();
        assert!(
            url.starts_with("http://swiftproxy.acs.ai.net:8080/"),
            "got {url}"
        );
    }

    /// A Stop pressed during the login that follows a 401 does not send the
    /// copy again; without one it is sent again.
    #[tokio::test]
    async fn a_stop_during_a_new_login_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        for (stop_on, sent) in [(None, 2), (Some("/auth/v1.0"), 1)] {
            let base = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
            let storage = std::sync::Arc::clone(&base);
            let (origin, seen) = fixture::serve(move |request, nth| {
                if request.contains("/auth/v1.0") {
                    let mut answer = fixture::reply(200, "");
                    let url = format!("{}/v1/AUTH_a", storage.get().unwrap());
                    let headers = answer.headers_mut();
                    headers.insert("x-storage-url", url.parse().unwrap());
                    headers.insert("x-auth-token", "new".parse().unwrap());
                    return answer;
                }
                if request.starts_with("PUT") || request.starts_with("COPY") {
                    return fixture::reply(if nth == 1 { 401 } else { 201 }, "");
                }
                if request.starts_with("HEAD") {
                    return fixture::reply(200, "");
                }
                fixture::reply(200, "[]")
            })
            .await;
            base.set(origin.clone()).unwrap();
            let mut provider = cleartext_opted_in_provider();
            provider.config.auth_url = origin.clone();
            provider.auth = Some(SwiftAuth {
                token: SecretString::from("old".to_string()),
                storage_url: format!("{origin}/v1/AUTH_a"),
                obtained_at: Instant::now(),
            });
            provider.container = "c".to_string();
            seen.stop_on(stop_on);
            let copy = provider.server_side_copy("/a.txt", "/b.txt");
            let outcome = stoppable(seen.as_ref(), copy).await;
            assert_eq!(
                seen.count("PUT ") + seen.count("COPY "),
                sent,
                "{outcome:?}"
            );
            assert_eq!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                sent == 1,
                "{outcome:?}"
            );
        }
    }

    /// A Stop while a refused object of a folder waits to be sent again ends
    /// the walk as stopped, not as a partial copy, on the first object and on
    /// a later one, and the object is not sent again.
    #[tokio::test]
    async fn a_stop_during_a_refused_object_of_a_folder_is_a_stop() {
        use crate::providers::copy_stop::{fixture, stoppable};
        for (refused, sent) in [
            ("PUT /v1/AUTH_a/c/e/a.txt", 1),
            ("PUT /v1/AUTH_a/c/e/b.txt", 2),
        ] {
            let (base, seen) = fixture::serve(move |request, _| {
                if request.starts_with("HEAD") {
                    return fixture::reply(404, "");
                }
                if request.starts_with("PUT") {
                    return fixture::reply(if request.contains(refused) { 429 } else { 201 }, "");
                }
                let source = request.contains("prefix=d") && !request.contains("marker=");
                fixture::reply(
                    200,
                    if source {
                        r#"[{"name":"d/a.txt","bytes":1},{"name":"d/b.txt","bytes":1}]"#
                    } else {
                        "[]"
                    },
                )
            })
            .await;
            let mut provider = cleartext_opted_in_provider();
            provider.auth = Some(SwiftAuth {
                token: SecretString::from("test-token".to_string()),
                storage_url: format!("{base}/v1/AUTH_a"),
                obtained_at: Instant::now(),
            });
            provider.container = "c".to_string();
            seen.stop_on(Some(refused));
            let copy = provider.server_side_copy_observed("/d", "/e", seen.as_ref());
            let outcome = stoppable(seen.as_ref(), copy).await;
            assert!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                "{outcome:?}"
            );
            assert_eq!(seen.count("PUT"), sent);
        }
    }

    /// Once every segment is stored, a Stop does not keep back the manifest
    /// that makes them a file, also when it is refused at first.
    #[tokio::test]
    async fn a_stop_after_the_segments_still_writes_the_manifest() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, nth| {
            let refused = request.contains("multipart-manifest=put") && nth == 1;
            fixture::reply(if refused { 429 } else { 201 }, "")
        })
        .await;
        {
            let mut provider = cleartext_opted_in_provider();
            provider.auth = Some(SwiftAuth {
                token: SecretString::from("test-token".to_string()),
                storage_url: format!("{base}/v1/AUTH_a"),
                obtained_at: Instant::now(),
            });
            provider.container = "c".to_string();
            let local = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(local.path(), b"x").unwrap();
            seen.stop_on(Some("multipart-manifest=put"));
            let upload = provider.upload_slo(local.path().to_str().unwrap(), "/big.bin", None);
            stoppable(seen.as_ref(), upload).await.expect("uploaded");
            assert_eq!(seen.count("multipart-manifest=put"), 2);
        }
    }

    /// The same when the object is refused after a renewed login: the walk
    /// ends as stopped, although an object was already copied.
    #[tokio::test]
    async fn a_stop_during_an_object_refused_after_a_new_login_is_a_stop() {
        use crate::providers::copy_stop::{fixture, stoppable};
        use std::sync::{Arc, OnceLock};
        let shared = Arc::new(OnceLock::<(String, Arc<fixture::Seen>)>::new());
        let server = Arc::clone(&shared);
        let (origin, seen) = fixture::serve(move |request, nth| {
            let (origin, seen) = server.get().unwrap();
            if request.contains("/auth/v1.0") {
                let mut answer = fixture::reply(200, "");
                let headers = answer.headers_mut();
                headers.insert(
                    "x-storage-url",
                    format!("{origin}/v1/AUTH_a").parse().unwrap(),
                );
                headers.insert("x-auth-token", "new".parse().unwrap());
                return answer;
            }
            if request.starts_with("PUT /v1/AUTH_a/c/e/b.txt") {
                if nth == 1 {
                    return fixture::reply(401, "");
                }
                seen.press_stop();
                return fixture::reply(429, "");
            }
            if request.starts_with("PUT") {
                return fixture::reply(201, "");
            }
            if request.starts_with("HEAD") {
                return fixture::reply(404, "");
            }
            let source = request.contains("prefix=d") && !request.contains("marker=");
            fixture::reply(
                200,
                if source {
                    r#"[{"name":"d/a.txt","bytes":1},{"name":"d/b.txt","bytes":1}]"#
                } else {
                    "[]"
                },
            )
        })
        .await;
        assert!(shared.set((origin.clone(), Arc::clone(&seen))).is_ok());
        let mut provider = cleartext_opted_in_provider();
        provider.config.auth_url = origin.clone();
        provider.auth = Some(SwiftAuth {
            token: SecretString::from("old".to_string()),
            storage_url: format!("{origin}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        provider.container = "c".to_string();
        let copy = provider.server_side_copy_observed("/d", "/e", seen.as_ref());
        let outcome = stoppable(seen.as_ref(), copy).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.count("PUT /v1/AUTH_a/c/e/b.txt"), 2);
    }

    /// CodeRabbit on #1752: the token of a login renewed during the session is
    /// still withheld, from what is shown, from the values an event checks and
    /// from the log of a stopped copy.
    #[tokio::test]
    async fn a_retired_session_token_stays_withheld() {
        let mut provider = cleartext_opted_in_provider();
        for token in ["tok-OLD-123456", "tok-OLD-123456", "tok-NEW-123456"] {
            provider.retire_auth();
            provider.auth = Some(SwiftAuth {
                token: SecretString::from(token.to_string()),
                storage_url: format!("http://h/{token}"),
                obtained_at: Instant::now(),
            });
        }
        assert_eq!(provider.retired.len(), 1);
        for token in ["tok-OLD-123456", "tok-NEW-123456"] {
            let shown = provider.withhold_session(&format!("d/{token} failed"));
            assert_eq!(shown, "d/[REDACTED] failed");
            let line = provider.log_stopped_copy(&format!("d/{token}"), 1, 2);
            assert!(!line.contains(token), "{line}");
            let values = provider.session_values().unwrap();
            assert!(values.contains(&token.to_string()));
        }
        provider.disconnect().await.unwrap();
        let shown = provider.withhold_session("d/tok-NEW-123456");
        assert_eq!(shown, "d/[REDACTED]");
    }

    /// A new login during a copy retires the old token by itself.
    #[tokio::test]
    async fn a_renewed_login_retires_the_token_before_it() {
        use crate::providers::copy_stop::fixture;
        let (origin, _) = fixture::serve(|_, _| {
            let mut answer = fixture::reply(200, "");
            let headers = answer.headers_mut();
            headers.insert("x-storage-url", "http://127.0.0.1/v1/a".parse().unwrap());
            headers.insert("x-auth-token", "tok-NEW-123456".parse().unwrap());
            answer
        })
        .await;
        let mut provider = cleartext_opted_in_provider();
        provider.auth = Some(SwiftAuth {
            token: SecretString::from("tok-OLD-123456".to_string()),
            storage_url: format!("{origin}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        provider.auth_tempauth_v1(&origin).await.expect("login");
        assert_eq!(
            provider.withhold_session("tok-OLD-123456 tok-NEW-123456"),
            "[REDACTED] [REDACTED]"
        );
    }

    /// The same for a Keystone login (CodeRabbit on #1752).
    #[tokio::test]
    async fn a_renewed_keystone_login_retires_the_token_before_it() {
        use crate::providers::copy_stop::fixture;
        let (origin, _) = fixture::serve(|_, _| {
            fixture::reply(
                200,
                r#"{"access":{"token":{"id":"tok-NEW-123456"},"serviceCatalog":[{"type":"object-store","endpoints":[{"publicURL":"http://127.0.0.1/v1/AUTH_a"}]}]}}"#,
            )
        })
        .await;
        let mut provider = cleartext_opted_in_provider();
        provider.auth = Some(SwiftAuth {
            token: SecretString::from("tok-OLD-123456".to_string()),
            storage_url: format!("{origin}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        provider.auth_keystone_v2(&origin).await.expect("login");
        assert_eq!(
            provider.withhold_session("tok-OLD-123456 tok-NEW-123456"),
            "[REDACTED] [REDACTED]"
        );
        let values = provider.session_values().expect("session values");
        for token in ["tok-OLD-123456", "tok-NEW-123456"] {
            assert!(values.iter().any(|value| value == token), "{token}");
        }
    }

    /// CodeRabbit on #1752: a page that repeats the row of its marker does not
    /// make the copy meet its own object and stop there.
    #[tokio::test]
    async fn a_repeated_listing_row_is_copied_once() {
        use crate::providers::copy_stop::fixture;
        let (base, seen) = fixture::serve(|request, nth| {
            if request.starts_with("HEAD") {
                // The look before each write: there once it was written.
                let written = nth > 1 && request.contains("/c/e/");
                return fixture::reply(if written { 200 } else { 404 }, "");
            }
            if request.starts_with("PUT") {
                return fixture::reply(201, "");
            }
            let page = if !request.contains("prefix=d") || request.contains("marker=d%2Fc") {
                "[]"
            } else if request.contains("marker=d%2Fb") {
                r#"[{"name":"d/b","bytes":1},{"name":"d/c","bytes":1}]"#
            } else {
                r#"[{"name":"d/a","bytes":1},{"name":"d/b","bytes":1}]"#
            };
            fixture::reply(200, page)
        })
        .await;
        let mut provider = cleartext_opted_in_provider();
        provider.auth = Some(SwiftAuth {
            token: SecretString::from("test-token".to_string()),
            storage_url: format!("{base}/v1/AUTH_a"),
            obtained_at: Instant::now(),
        });
        provider.container = "c".to_string();
        provider
            .server_side_copy_observed("/d", "/e", seen.as_ref())
            .await
            .expect("copied");
        for name in ["a", "b", "c"] {
            assert_eq!(seen.count(&format!("PUT /v1/AUTH_a/c/e/{name}")), 1);
        }
    }
}
