// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::borrow::Cow;

use russh::{kex, Preferred};

/// Shared SSH client policy. NIST ECDH gives standards-compliant servers an
/// efficient SHA-2 alternative to finite-field GEX without lowering its floor.
/// Legacy `ssh-rsa` (SHA-1 signatures) is the last host-key algorithm.
pub(crate) fn preferred() -> Preferred {
    with_ssh_rsa_last(with_larger_dh_groups(with_nist_ecdh(Preferred::default())))
}

/// The legacy `ssh-rsa` host-key algorithm (RSA with SHA-1 signatures).
pub(crate) const LEGACY_SSH_RSA: russh::keys::Algorithm =
    russh::keys::Algorithm::Rsa { hash: None };

/// Moves `ssh-rsa` behind every other host-key algorithm, the ML-DSA hybrids
/// of russh 0.66 included. A server picks the first algorithm of this list it
/// supports, so `ssh-rsa` is chosen only when the server offers nothing else.
/// The AeroRsync delta leg offers this same list without `ssh-rsa`, so its
/// list is a prefix of this one: on any server it negotiates the host key this
/// policy negotiated, or no key at all (classic fallback), never another key
/// that would fail its fingerprint pin.
fn with_ssh_rsa_last(mut preferred: Preferred) -> Preferred {
    let mut keys = preferred.key.to_vec();
    let before = keys.len();
    keys.retain(|algorithm| *algorithm != LEGACY_SSH_RSA);
    if keys.len() != before {
        keys.push(LEGACY_SSH_RSA);
    }
    preferred.key = Cow::Owned(keys);
    preferred
}

/// Offers `diffie-hellman-group15` to `group18` again, before `group14`. russh
/// 0.67 took them off its default list because they cost a server much CPU for
/// each exchange a stranger asks for. A client pays for one exchange with a
/// server it chose, and some hardened servers accept nothing else that russh
/// speaks, so without them an upgrade would lose those servers.
fn with_larger_dh_groups(mut preferred: Preferred) -> Preferred {
    let mut kex = preferred.kex.to_vec();
    let groups = [
        kex::DH_G18_SHA512,
        kex::DH_G17_SHA512,
        kex::DH_G16_SHA512,
        kex::DH_G15_SHA512,
    ];
    kex.retain(|name| !groups.contains(name));
    if let Some(at) = kex.iter().position(|name| *name == kex::DH_G14_SHA256) {
        kex.splice(at..at, groups);
    }
    preferred.kex = Cow::Owned(kex);
    preferred
}

fn with_nist_ecdh(mut preferred: Preferred) -> Preferred {
    let mut kex = preferred.kex.to_vec();
    let ecdh_at = kex
        .iter()
        .position(|name| *name == kex::DH_GEX_SHA256)
        .or_else(|| {
            let markers = [
                kex::EXTENSION_SUPPORT_AS_CLIENT,
                kex::EXTENSION_SUPPORT_AS_SERVER,
                kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
                kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
            ];
            kex.iter().position(|name| markers.contains(name))
        })
        .unwrap_or(kex.len());
    kex.splice(
        ecdh_at..ecdh_at,
        [
            kex::ECDH_SHA2_NISTP256,
            kex::ECDH_SHA2_NISTP384,
            kex::ECDH_SHA2_NISTP521,
        ],
    );
    preferred.kex = Cow::Owned(kex);
    preferred
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_policy_adds_nist_ecdh_without_changing_the_other_kex_choices() {
        let configured = preferred();
        let names: Vec<&str> = configured.kex.iter().map(|name| name.as_ref()).collect();
        assert_eq!(
            names,
            [
                "mlkem768x25519-sha256",
                "sntrup761x25519-sha512",
                "sntrup761x25519-sha512@openssh.com",
                "curve25519-sha256",
                "curve25519-sha256@libssh.org",
                "ecdh-sha2-nistp256",
                "ecdh-sha2-nistp384",
                "ecdh-sha2-nistp521",
                "diffie-hellman-group-exchange-sha256",
                "diffie-hellman-group18-sha512",
                "diffie-hellman-group17-sha512",
                "diffie-hellman-group16-sha512",
                "diffie-hellman-group15-sha512",
                "diffie-hellman-group14-sha256",
                "ext-info-c",
                "ext-info-s",
                "kex-strict-c-v00@openssh.com",
                "kex-strict-s-v00@openssh.com",
            ]
        );
    }

    /// russh 0.66 makes 3DES, DSA and sntrup opt-in. The shared client must
    /// keep advertising the same cipher list as 0.65, and must not grow a
    /// legacy algorithm just because the crate bumped. sntrup is enabled on
    /// purpose (post-quantum hybrid, see `russh_offers_every_post_quantum_hybrid_before_classical_kex`).
    #[test]
    fn shared_policy_keeps_legacy_algorithms_opt_in() {
        let configured = preferred();
        let ciphers: Vec<&str> = configured.cipher.iter().map(|name| name.as_ref()).collect();
        assert_eq!(
            ciphers,
            [
                "chacha20-poly1305@openssh.com",
                "aes256-gcm@openssh.com",
                "aes256-ctr",
                "aes192-ctr",
                "aes128-ctr",
            ]
        );
        let keys: Vec<&str> = configured.key.iter().map(|algo| algo.as_str()).collect();
        assert!(keys.iter().all(|name| *name != "ssh-dss"));
        assert_eq!(
            keys,
            [
                "ssh-ed25519",
                "ecdsa-sha2-nistp256",
                "ecdsa-sha2-nistp384",
                "ecdsa-sha2-nistp521",
                "rsa-sha2-512",
                "rsa-sha2-256",
                "ssh-mldsa44-ed25519",
                "ssh-mldsa87-p384",
                "ssh-rsa",
            ]
        );
    }

    /// Post-quantum hybrids come first, so a server that supports one never
    /// settles for a classical exchange: ML-KEM for OpenSSH 9.9 and later,
    /// sntrup761 for OpenSSH 9.0 to 9.8. The hybrid host and user keys of
    /// russh 0.66 stay advertised after every classical key type except the
    /// legacy `ssh-rsa`, which is last (see `with_ssh_rsa_last`).
    #[test]
    fn russh_offers_every_post_quantum_hybrid_before_classical_kex() {
        let configured = preferred();
        let kex: Vec<&str> = configured.kex.iter().map(|name| name.as_ref()).collect();
        let first_classical = kex
            .iter()
            .position(|name| name.starts_with("curve25519"))
            .expect("curve25519 stays as fallback");
        for pq in [
            "mlkem768x25519-sha256",
            "sntrup761x25519-sha512",
            "sntrup761x25519-sha512@openssh.com",
        ] {
            let at = kex.iter().position(|name| *name == pq);
            assert!(
                matches!(at, Some(i) if i < first_classical),
                "{pq} missing or after classical kex: {kex:?}"
            );
        }
        let keys: Vec<&str> = configured.key.iter().map(|algo| algo.as_str()).collect();
        assert_eq!(keys.last(), Some(&"ssh-rsa"), "{keys:?}");
        let last_modern_classical = keys
            .iter()
            .rposition(|name| !name.contains("mldsa") && *name != "ssh-rsa")
            .expect("classical host keys");
        for hybrid in ["ssh-mldsa44-ed25519", "ssh-mldsa87-p384"] {
            let at = keys.iter().position(|name| *name == hybrid);
            assert!(
                matches!(at, Some(i) if i > last_modern_classical && i < keys.len() - 1),
                "{hybrid} missing, ahead of a classical key or after ssh-rsa: {keys:?}"
            );
        }
    }

    struct AnyServer;

    impl russh::server::Handler for AnyServer {
        type Error = russh::Error;
    }

    struct AcceptAnyHostKey;

    impl russh::client::Handler for AcceptAnyHostKey {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _key: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    /// Connects with the shared policy to an in-process server whose only key
    /// exchange is `kex`; returns the handshake outcome.
    async fn handshake_with_a_server_offering_only(kex: kex::Name) -> Result<(), russh::Error> {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand_010::rng(), russh::keys::Algorithm::Ed25519)
                .expect("host key");
        let config = std::sync::Arc::new({
            let mut config = russh::server::Config::default();
            config.keys = vec![host_key];
            config.preferred = Preferred {
                kex: Cow::Owned(vec![
                    kex,
                    kex::EXTENSION_SUPPORT_AS_SERVER,
                    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
                ]),
                ..Preferred::default()
            };
            config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _ = russh::server::run_stream(config, stream, AnyServer).await;
            }
        });
        let client = std::sync::Arc::new({
            let mut config = russh::client::Config::default();
            config.preferred = preferred();
            config
        });
        russh::client::connect(client, addr, AcceptAnyHostKey)
            .await
            .map(drop)
    }

    /// A real sntrup761x25519 exchange under both names, against a server
    /// that offers nothing else, the way an OpenSSH 9.0 to 9.8 server is
    /// reached after ML-KEM. The list order alone would stay green if the
    /// exchange itself broke in a russh or sntrup-kem bump; this runs it
    /// (the portable scalar path, the only one russh compiles in).
    #[tokio::test]
    async fn a_server_offering_only_sntrup761_is_reached() {
        for name in [
            kex::SNTRUP761X25519_SHA512,
            kex::SNTRUP761X25519_SHA512_OPENSSH,
        ] {
            handshake_with_a_server_offering_only(name)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", name.as_ref()));
        }
        // Control: a server whose only exchange is one the shared policy does
        // not offer is not reached, so the handshake above did negotiate the
        // server's single exchange.
        let refused = handshake_with_a_server_offering_only(kex::MLKEM768NISTP256_SHA256).await;
        assert!(
            refused.is_err(),
            "a kex outside the shared policy was negotiated"
        );
    }

    /// russh 0.67 no longer offers these by default: a server that accepts only
    /// one of them must still be reached.
    #[tokio::test]
    async fn a_server_offering_only_a_larger_dh_group_is_reached() {
        for name in [
            kex::DH_G15_SHA512,
            kex::DH_G16_SHA512,
            kex::DH_G17_SHA512,
            kex::DH_G18_SHA512,
        ] {
            handshake_with_a_server_offering_only(name)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", name.as_ref()));
        }
    }

    #[test]
    fn without_gex_nist_ecdh_still_precedes_the_extension_markers() {
        let configured = with_nist_ecdh(Preferred {
            kex: Cow::Borrowed(&[
                kex::CURVE25519,
                kex::EXTENSION_SUPPORT_AS_CLIENT,
                kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
            ]),
            ..Default::default()
        });
        let names: Vec<&str> = configured.kex.iter().map(|name| name.as_ref()).collect();
        assert_eq!(
            names,
            [
                "curve25519-sha256",
                "ecdh-sha2-nistp256",
                "ecdh-sha2-nistp384",
                "ecdh-sha2-nistp521",
                "ext-info-c",
                "kex-strict-c-v00@openssh.com",
            ]
        );
    }
}
