// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

//! Where a bucket lives, for a service whose bucket listing spans every region
//! while each bucket answers only on its own regional endpoint.
//!
//! Telnyx lists every bucket of the account from any regional endpoint and
//! answers GetBucketLocation from any of them, but serves a bucket's objects
//! only on the endpoint of its region: from another region a bucket that
//! exists answers "not found". The Quick Connect Fetch offered such a bucket
//! with the form still on its default region, and the connection then failed
//! with a bare "Bucket not found" (owner live test, 2026-12-21). Discovery now
//! reports each bucket's region, and a "not found" names it.

use super::*;

/// Hosts whose regional endpoint must match the bucket's region, with a
/// GetBucketLocation that answers from any region.
const REGION_BOUND_HOST_SUFFIXES: &[&str] = &[".telnyxcloudstorage.com"];

/// A GetBucketLocation answer is one short element; anything larger is not one.
const MAX_LOCATION_BODY: u64 = 64 * 1024;

/// Whether `endpoint` is a service where a bucket answers only in its region
/// and its location can be asked from anywhere (Telnyx).
pub(super) fn endpoint_binds_bucket_region(endpoint: &str) -> bool {
    let host = endpoint
        .trim()
        .split_once("://")
        .map_or(endpoint.trim(), |(_, rest)| rest)
        .split(['/', ':', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    REGION_BOUND_HOST_SUFFIXES
        .iter()
        .any(|suffix| host.ends_with(suffix))
}

/// The region in a GetBucketLocation reply, or `None` when the reply names
/// none (AWS answers an empty element for its oldest region; nothing is
/// guessed here).
pub(super) fn parse_location_constraint(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut inside = false;
    let mut value = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(event)) if event.name().as_ref() == "LocationConstraint" => {
                inside = true;
            }
            Ok(Event::Text(text)) if inside => {
                value.push_str(text.as_ref());
            }
            Ok(Event::GeneralRef(name)) if inside => {
                // An unknown reference leaves the region unreadable: naming
                // what remains would be a guess.
                value.push_str(&super::super::xml_text::xml_entity_to_str(name.as_ref())?);
            }
            Ok(Event::End(event)) if event.name().as_ref() == "LocationConstraint" => break,
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// How long the regions of a discovered list may take. They are an extra: the
/// list is already here, and one lookup that stalls must not lose it.
pub(crate) const REGION_LOOKUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether `region` has the form of a region name (`eu-central-1`, `auto`).
/// No list of names: a service adds regions on its own.
fn is_region_name(region: &str) -> bool {
    region.len() <= 63
        && region.starts_with(|c: char| c.is_ascii_alphanumeric())
        && region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Bucket names this lookup puts in a URL path: the S3 naming rules (lowercase
/// letters, digits, dots and hyphens). Anything else is not asked about.
fn is_plain_bucket_name(bucket: &str) -> bool {
    !bucket.is_empty()
        && bucket.len() <= 63
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

/// The "not found" of a bucket that exists in another region.
pub(super) fn bucket_in_other_region_message(
    bucket: &str,
    configured: &str,
    found: &str,
) -> String {
    format!(
        "Bucket '{bucket}' not found in region {configured}: it is in {found}. \
         Choose that region in the profile."
    )
}

impl S3Provider {
    /// GetBucketLocation for `bucket` on the configured endpoint. `Ok(None)`
    /// when the service names no region or the name cannot be asked about.
    pub async fn bucket_region(&self, bucket: &str) -> Result<Option<String>, ProviderError> {
        use sha2::{Digest, Sha256};

        if !is_plain_bucket_name(bucket) {
            return Ok(None);
        }
        self.require_endpoint_for_placeholder_region()?;
        self.ensure_fresh_credentials().await?;
        let url = format!(
            "{}/{bucket}?location=",
            self.endpoint().trim_end_matches('/')
        );
        let payload_hash = hex::encode(Sha256::digest(b""));
        let mut headers = HashMap::new();
        let authorization = self.sign_request("GET", &url, &mut headers, &payload_hash)?;
        let mut request = self.client.get(&url);
        for (key, value) in &headers {
            request = request.header(key, value);
        }
        let request = request
            .header("Authorization", authorization)
            .build()
            .map_err(|e| {
                ProviderError::NetworkError(format!("GetBucketLocation build failed: {e}"))
            })?;
        let response = crate::providers::send_with_retry(
            &self.client,
            request,
            &crate::providers::HttpRetryConfig::default(),
        )
        .await
        .map_http_err(|e| ProviderError::NetworkError(format!("GetBucketLocation failed: {e}")))?;
        let status = response.status();
        let body = crate::providers::response_bytes_with_limit(response, MAX_LOCATION_BODY)
            .await
            .map_err(|e| {
                ProviderError::ServerError(format!("GetBucketLocation response rejected: {e}"))
            })?;
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "GetBucketLocation failed ({status})"
            )));
        }
        Ok(parse_location_constraint(&String::from_utf8_lossy(&body))
            .filter(|region| is_region_name(region) && !self.repeats_a_sent_secret(region)))
    }

    /// Whether `region`, the server's text on its way to the form and to an
    /// error message, holds a value this session sent, in any case. An
    /// unknown one it may hold (`missing_token`) counts too.
    fn repeats_a_sent_secret(&self, region: &str) -> bool {
        let sent = self.sent_secrets();
        let region = region.to_ascii_lowercase();
        sent.missing_token
            || sent.values.iter().any(|value| {
                !value.is_empty() && region.contains(value.to_ascii_lowercase().as_str())
            })
    }

    /// For a region-bound service, the region of each discovered bucket, in
    /// the order given. A bucket whose location cannot be read within `limit`
    /// gets `None`: the picker still offers it, and the form keeps its region.
    pub async fn discovered_bucket_regions(
        &self,
        buckets: &[String],
        limit: std::time::Duration,
    ) -> Vec<Option<String>> {
        /// More buckets than this are listed without regions: one request per
        /// bucket must not turn a Fetch into a long wait.
        const MAX_REGION_LOOKUPS: usize = 50;
        if !endpoint_binds_bucket_region(&self.endpoint()) || buckets.len() > MAX_REGION_LOOKUPS {
            return vec![None; buckets.len()];
        }
        self.bucket_regions_within(buckets, limit).await
    }

    /// Each lookup has the whole `limit`, and they run together, so one that
    /// stalls costs its own region only.
    async fn bucket_regions_within(
        &self,
        buckets: &[String],
        limit: std::time::Duration,
    ) -> Vec<Option<String>> {
        let lookups = buckets.iter().map(|bucket| async move {
            tokio::time::timeout(limit, self.bucket_region(bucket))
                .await
                .ok()?
                .ok()
                .flatten()
        });
        futures_util::future::join_all(lookups).await
    }

    /// The message for a bucket that answered "not found": on a region-bound
    /// service, when the bucket exists in another region, it names that region.
    /// The region is an extra here too: a lookup that stalls past
    /// [`REGION_LOOKUP_LIMIT`] leaves the plain message.
    pub(super) async fn bucket_not_found_message(&self) -> String {
        self.bucket_not_found_message_within(REGION_LOOKUP_LIMIT)
            .await
    }

    async fn bucket_not_found_message_within(&self, limit: std::time::Duration) -> String {
        let bucket = &self.config.bucket;
        if endpoint_binds_bucket_region(&self.endpoint()) {
            if let Ok(Ok(Some(found))) =
                tokio::time::timeout(limit, self.bucket_region(bucket)).await
            {
                if !found.eq_ignore_ascii_case(&self.config.region) {
                    return bucket_in_other_region_message(bucket, &self.config.region, &found);
                }
            }
        }
        format!("Bucket '{bucket}' not found")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_telnyx_hosts_bind_a_bucket_to_its_region() {
        for endpoint in [
            "https://us-central-1.telnyxcloudstorage.com",
            "https://EU-CENTRAL-1.TelnyxCloudStorage.com/",
            "eu-central-1.telnyxcloudstorage.com:443",
        ] {
            assert!(endpoint_binds_bucket_region(endpoint), "{endpoint}");
        }
        for endpoint in [
            "https://s3.eu-central-1.strg.net",
            "https://telnyxcloudstorage.com.example.org",
            "https://nottelnyxcloudstorage.com",
            "http://127.0.0.1:9000",
        ] {
            assert!(!endpoint_binds_bucket_region(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn a_location_reply_gives_its_region_and_an_empty_one_gives_none() {
        assert_eq!(
            parse_location_constraint(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <LocationConstraint xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">eu-central-1</LocationConstraint>"
            ),
            Some("eu-central-1".to_string())
        );
        // Any character may come as a reference.
        assert_eq!(
            parse_location_constraint(
                "<LocationConstraint>eu&#45;central&#x2d;1</LocationConstraint>"
            ),
            Some("eu-central-1".to_string())
        );
        assert_eq!(
            parse_location_constraint("<LocationConstraint>eu&foo;1</LocationConstraint>"),
            None
        );
        assert_eq!(parse_location_constraint("<LocationConstraint/>"), None);
        assert_eq!(
            parse_location_constraint("<LocationConstraint>  </LocationConstraint>"),
            None
        );
        assert_eq!(
            parse_location_constraint("<Error><Code>NoSuchBucket</Code></Error>"),
            None
        );
    }

    #[test]
    fn the_other_region_message_names_both_regions_and_what_to_do() {
        let message =
            bucket_in_other_region_message("aeroftp-telnyx", "us-central-1", "eu-central-1");
        assert!(message.contains("'aeroftp-telnyx'"));
        assert!(message.contains("us-central-1") && message.contains("eu-central-1"));
        assert!(message.contains("Choose that region in the profile"));
    }

    /// A loopback service that answers GetBucketLocation with `region` and
    /// records each request's path and query. The bucket `stalled` gets no
    /// answer.
    async fn spawn_location_server(
        region: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let log = Arc::clone(&log);
                async move {
                    let target =
                        format!("{}?{}", req.uri().path(), req.uri().query().unwrap_or(""));
                    log.lock().unwrap().push(target.clone());
                    if target.starts_with("/stalled?") {
                        std::future::pending::<()>().await;
                    }
                    axum::response::Response::builder()
                        .status(200)
                        .body(axum::body::Body::from(format!(
                            "<LocationConstraint>{region}</LocationConstraint>"
                        )))
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn bucket_region_asks_the_location_of_that_bucket() {
        let (endpoint, seen) = spawn_location_server("eu-central-1").await;
        let provider = super::super::tests::make_provider(Some(&endpoint));
        assert_eq!(
            provider.bucket_region("aeroftp-telnyx").await.unwrap(),
            Some("eu-central-1".to_string())
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["/aeroftp-telnyx?location=".to_string()]
        );
        // A name outside the S3 rules is never put in a request path.
        assert_eq!(provider.bucket_region("../other").await.unwrap(), None);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// The region goes to the form and into the "not found" message, so a
    /// reply that repeats the key this session sent, or is no region name,
    /// gives none.
    #[tokio::test]
    async fn a_location_reply_that_repeats_the_key_or_names_no_region_gives_none() {
        for (reply, expected) in [
            ("eu-central-1", Some("eu-central-1")),
            ("KEY0199abcdef", None),
            ("eu-key0199ABCDEF-1", None),
            ("eu central 1", None),
            ("-eu", None),
            (
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                None,
            ),
        ] {
            let (endpoint, _) = spawn_location_server(reply).await;
            let mut provider = super::super::tests::make_provider(Some(&endpoint));
            // A session token is a sent secret on any host; the access key is
            // one on a Telnyx host only, which a loopback server is not.
            provider.config.session_token = Some("KEY0199abcdef".to_string().into());
            assert_eq!(
                provider.bucket_region("data").await.unwrap().as_deref(),
                expected,
                "{reply}"
            );
        }
    }

    /// One lookup that never answers costs that bucket's region, not the list.
    #[tokio::test]
    async fn a_stalled_location_leaves_the_other_regions() {
        let (endpoint, _) = spawn_location_server("eu-central-1").await;
        let provider = super::super::tests::make_provider(Some(&endpoint));
        let buckets = ["data".to_string(), "stalled".to_string()];
        let regions = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            provider.bucket_regions_within(&buckets, std::time::Duration::from_secs(2)),
        )
        .await
        .expect("the stalled lookup is given up");
        assert_eq!(regions, vec![Some("eu-central-1".to_string()), None]);
    }

    /// A provider whose Telnyx host answers from the loopback service at
    /// `endpoint`.
    fn telnyx_provider_on(endpoint: &str) -> S3Provider {
        let address: std::net::SocketAddr = endpoint.trim_start_matches("http://").parse().unwrap();
        let host = "us-central-1.telnyxcloudstorage.com";
        let mut provider =
            super::super::tests::make_provider(Some(&format!("http://{host}:{}", address.port())));
        provider.client = reqwest::Client::builder()
            .no_proxy()
            .resolve(host, address)
            .build()
            .unwrap();
        // A public name over plain http is signed for only with this consent.
        provider.config.allow_cleartext_endpoint = true;
        provider
    }

    /// The region of a reply goes to the bucket list and into the "not found"
    /// message: one that repeats the account key must reach neither.
    #[tokio::test]
    async fn a_region_that_repeats_the_key_reaches_neither_the_list_nor_the_message() {
        for (reply, listed, message) in [
            (
                "eu-central-1",
                Some("eu-central-1"),
                "Bucket 'test-bucket' not found in region us-east-1: it is in eu-central-1. \
                 Choose that region in the profile.",
            ),
            ("eu-key0199ABCDEF-1", None, "Bucket 'test-bucket' not found"),
        ] {
            let (endpoint, seen) = spawn_location_server(reply).await;
            let mut provider = telnyx_provider_on(&endpoint);
            provider.config.access_key_id = "KEY0199abcdef".to_string();
            let regions = provider
                .discovered_bucket_regions(&["data".to_string()], REGION_LOOKUP_LIMIT)
                .await;
            let not_found = provider.bucket_not_found_message().await;
            // Compared together, so a failure shows both.
            assert_eq!(
                (regions, not_found.as_str()),
                (vec![listed.map(str::to_string)], message),
                "{reply}"
            );
            // Both asked the service: neither answer is a lookup not made.
            assert_eq!(
                *seen.lock().unwrap(),
                ["/data?location=", "/test-bucket?location="],
                "{reply}"
            );
        }
    }

    /// A Telnyx host made to answer from the loopback service: the "not found"
    /// names the other region, and a lookup that never answers leaves the
    /// plain message instead of holding the connect.
    #[tokio::test]
    async fn a_stalled_location_leaves_the_plain_not_found() {
        let (endpoint, _) = spawn_location_server("eu-central-1").await;
        let mut provider = telnyx_provider_on(&endpoint);
        let limit = std::time::Duration::from_secs(2);
        let elsewhere = provider.bucket_not_found_message_within(limit).await;
        assert!(elsewhere.contains("it is in eu-central-1"), "{elsewhere}");

        provider.config.bucket = "stalled".to_string();
        let plain = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            provider.bucket_not_found_message_within(limit),
        )
        .await
        .expect("the stalled lookup is given up");
        assert_eq!(plain, "Bucket 'stalled' not found");
    }

    #[tokio::test]
    async fn discovery_asks_no_region_outside_a_region_bound_service() {
        let (endpoint, seen) = spawn_location_server("eu-central-1").await;
        let provider = super::super::tests::make_provider(Some(&endpoint));
        let regions = provider
            .discovered_bucket_regions(&["a".to_string(), "b".to_string()], REGION_LOOKUP_LIMIT)
            .await;
        assert_eq!(regions, vec![None, None]);
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(
            provider.bucket_not_found_message().await,
            "Bucket 'test-bucket' not found"
        );
        assert!(seen.lock().unwrap().is_empty());
    }
}
