// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::borrow::Cow;

use russh::{kex, Preferred};

/// Shared SSH client policy. NIST ECDH gives standards-compliant servers an
/// efficient SHA-2 alternative to finite-field GEX without lowering its floor.
pub(crate) fn preferred() -> Preferred {
    with_nist_ecdh(Preferred::default())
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
        assert!(keys.starts_with(&[
            "ssh-ed25519",
            "ecdsa-sha2-nistp256",
            "ecdsa-sha2-nistp384",
            "ecdsa-sha2-nistp521",
            "rsa-sha2-512",
            "rsa-sha2-256",
            "ssh-rsa",
        ]));
    }

    /// Post-quantum hybrids come first, so a server that supports one never
    /// settles for a classical exchange: ML-KEM for OpenSSH 9.9 and later,
    /// sntrup761 for OpenSSH 9.0 to 9.8. The hybrid host and user keys of
    /// russh 0.66 stay advertised, after every classical key type, so a
    /// server keeps presenting the host key it presented before.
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
        let last_classical = keys
            .iter()
            .rposition(|name| !name.contains("mldsa"))
            .expect("classical host keys");
        for hybrid in ["ssh-mldsa44-ed25519", "ssh-mldsa87-p384"] {
            let at = keys.iter().position(|name| *name == hybrid);
            assert!(
                matches!(at, Some(i) if i > last_classical),
                "{hybrid} missing or ahead of a classical key: {keys:?}"
            );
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
