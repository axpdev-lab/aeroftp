// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Endpoint host predicates shared by more than one caller.

/// Whether an endpoint URL points at this machine's loopback interface
/// (127.0.0.0/8, `::1`, or `localhost`), so traffic to it never reaches a
/// network.
///
/// The name states the guarantee rather than the syntax, because the guarantee
/// is what both callers actually depend on and because a similarly named
/// predicate nearby promises something else. `providers::s3::is_local_s3_endpoint`
/// answers a *different* question: it also accepts `*.local` and `*.localhost`,
/// which are mDNS names on a LAN. That is right for deciding whether to accept
/// a self-signed certificate from a local bridge, and wrong for deciding whether
/// bytes stay off the wire, because a `.local` host is reached across a network
/// segment that other machines share. Keep the two apart: they look
/// interchangeable and are not.
///
/// Used to decide whether a self-signed certificate is acceptable on export to
/// rclone (which rejects the Filen Desktop gateway's IP-SAN-less certificate
/// unless `no_check_certificate` is set), and whether an `http://` S3 endpoint
/// needs the profile's explicit cleartext consent.
pub fn endpoint_stays_on_this_machine(endpoint: &str) -> bool {
    // The host the request reaches, from the URL parser (#1506 Requested 188):
    // splitting the text took `http://evil.com#@127.0.0.1` and
    // `http://evil.com\@127.0.0.1` for loopback, so an `http://` S3 endpoint
    // on another machine skipped its cleartext consent.
    let Some(host) = endpoint_host(endpoint) else {
        return false;
    };
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The host of an endpoint as the HTTP stack will connect to it, lowercase and
/// without brackets, or `None` when there is no host. A schemeless endpoint
/// (`host:port`, `host/path`) is read as `http://` first.
///
/// Every "is this host local or private" predicate must start here instead of
/// splitting strings: split-based extraction kept `?` and `#` in the host
/// (`evil.com?.local` read as a `.local` name), and prefix tests on the text
/// took `10.example.com` or `192.168.1.1.attacker.com` for private addresses
/// (#1506 Requested 188). The URL parser applies the same WHATWG rules reqwest
/// does, so the host judged here is the host the request reaches.
pub fn endpoint_host(endpoint: &str) -> Option<String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let url = url::Url::parse(&with_scheme).ok()?;
    let host = match url.host()? {
        url::Host::Domain(domain) => domain.to_ascii_lowercase(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    Some(host)
}

/// Whether `host` (as returned by [`endpoint_host`]) is a loopback, private
/// (RFC 1918) or link-local IP address, judged on the parsed address, never
/// on the text.
pub fn host_is_private_ip(host: &str) -> bool {
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// Splits an authority into its host part and the port written inside it,
/// if any. The port belongs to the host name: after the last `@` of any user
/// info, and after the `]` of an IPv6 literal. An unbracketed IPv6 literal
/// ends in what only looks like a port and is not split.
pub(crate) fn split_authority_port(authority: &str) -> (String, Option<u64>) {
    let at = authority.rfind('@').map_or(0, |i| i + 1);
    let (prefix, hostport) = authority.split_at(at);
    let colon = if hostport.starts_with('[') {
        hostport
            .find(']')
            .and_then(|close| hostport[close + 1..].starts_with(':').then_some(close + 1))
    } else {
        hostport.rfind(':')
    };
    let Some(colon) = colon else {
        return (authority.to_string(), None);
    };
    let port_text = &hostport[colon + 1..];
    let bare = &hostport[..colon];
    let splittable = !port_text.is_empty()
        && port_text.bytes().all(|b| b.is_ascii_digit())
        && !(bare.contains(':') && !bare.starts_with('['));
    match (splittable, port_text.parse::<u64>()) {
        (true, Ok(port)) => (format!("{prefix}{bare}"), Some(port)),
        _ => (authority.to_string(), None),
    }
}

/// Whether `server` is a URL with an HTTP or WebDAV scheme: its port
/// belongs to its authority and its slashes are not a path. The scheme is
/// read on the trimmed field, as `WebDavConfig::opened_url` trims `host`.
fn has_server_url_scheme(server: &str) -> bool {
    server.trim().split_once("://").is_some_and(|(scheme, _)| {
        matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "webdav" | "webdavs" | "dav" | "davs"
        )
    })
}

/// The one reading of a server field written without a scheme, for the URL
/// builders (`WebDavConfig::opened_url`, `jianguoyun_dav_folder::endpoint_url`,
/// `endpointUrl` in src/utils/legacyStartFolder.ts is its GUI twin): the
/// text without its port, and the port. A valid port after the host
/// (`host:port/path`) is the port; else one closing a path that has no
/// query or fragment (`host/path:port`, the form CloudPanel saves) is; a
/// `:digits` inside a query or fragment is part of it. The port belongs to
/// the host name, after any `user@` and after the `]` of a bracketed IPv6
/// literal, which keeps its brackets; an unbracketed IPv6 literal is never
/// split, its last group only looks like a port. A written port `0` is read
/// as written, and every reader takes it as no port (the default). A URL
/// with an HTTP or WebDAV scheme is returned as written.
pub(crate) fn read_server_field(server: &str) -> (String, Option<u16>) {
    if has_server_url_scheme(server) {
        return (server.to_string(), None);
    }
    let end = server.find(['/', '?', '#']).unwrap_or(server.len());
    let (authority, rest) = server.split_at(end);
    let (bare, written) = split_authority_port(authority);
    if let Some(port) = written.and_then(|port| u16::try_from(port).ok()) {
        return (format!("{bare}{rest}"), Some(port));
    }
    if rest.starts_with('/') && !rest.contains(['?', '#']) {
        if let Some(colon) = rest.rfind(':') {
            let digits = &rest[colon + 1..];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(port) = digits.parse::<u16>() {
                    return (format!("{authority}{}", &rest[..colon]), Some(port));
                }
            }
        }
    }
    (server.to_string(), None)
}

/// [`read_server_field`] for a reader that hands the host on to a builder
/// which reads it again (AeroCloud, AeroAgent and the AI worker set the
/// host and the port of a `ProviderConfig` apart, and the WebDAV builder
/// reads the host once more): when the text without the port would read as
/// another port (`h:80/dav:123` leaves `h/dav:123`), the field is kept as
/// written, its own port still in it, so the builder reads it the way this
/// did.
pub(crate) fn split_server_field(server: &str) -> (String, Option<u16>) {
    let (host, port) = read_server_field(server);
    if port.is_some() && read_server_field(&host).1.is_some() {
        return (server.to_string(), port);
    }
    (host, port)
}

/// A saved server field with the profile's port field written into it, for
/// the readers that take the pair as one string (AeroCloud's
/// `profile_creds`): the port goes into the authority, after the host name
/// and before any path, only when the field names no port of its own (a
/// port written in the field wins, as every reader takes it). A field with a
/// URL scheme, an empty one and one whose host is an unbracketed IPv6
/// literal are returned as written.
pub(crate) fn server_field_with_port(server: &str, port: Option<u64>) -> String {
    let Some(port) = port else {
        return server.to_string();
    };
    if server.is_empty() || server.contains("://") || read_server_field(server).1.is_some() {
        return server.to_string();
    }
    let end = server.find(['/', '?', '#']).unwrap_or(server.len());
    let (authority, rest) = server.split_at(end);
    let name = &authority[authority.rfind('@').map_or(0, |at| at + 1)..];
    if name.contains(':') && !(name.starts_with('[') && name.ends_with(']')) {
        return server.to_string();
    }
    format!("{authority}:{port}{rest}")
}

/// Whether a URL authority (`[userinfo@]host[:port]`) carries its own port
/// or port separator: after the last `@`, a bracketed IPv6 literal has one
/// after its `]` and any other name has one at a `:`. An unclosed bracket or
/// an unbracketed multi-colon host is left as written rather than split.
fn authority_has_port(authority: &str) -> bool {
    let name = &authority[authority.rfind('@').map_or(0, |at| at + 1)..];
    if name.starts_with('[') {
        return name
            .find(']')
            .is_none_or(|close| name[close + 1..].starts_with(':'));
    }
    name.contains(':')
}

/// The URL for a WebDAV server field that carries an HTTP or WebDAV scheme,
/// where `scheme` is the URL scheme it resolves to (`http` or `https`) and
/// `rest` is the text after the written `://`: `scheme://rest` with the port
/// field honored. A port in the URL's own authority wins. Otherwise a port
/// field other than `0` is written into the authority unless it is the
/// scheme's default port or the other scheme's default (`443` on an `http`
/// URL: the WebDAV port field's form default, so `http://nas/dav` on the
/// untouched field still opens port 80; `80` on an `https` URL: a common
/// leftover from a profile switched from `http` to `https`, so it still
/// opens port 443). `None`, `Some(0)` and either omitted default write no
/// suffix; paths, queries, fragments, user info and `{username}` placeholders
/// in `rest` stay byte for byte.
/// `webDavSchemeUrl` in `src/utils/legacyStartFolder.ts` is its TS twin.
pub(crate) fn webdav_scheme_url(scheme: &str, rest: &str, field_port: Option<u16>) -> String {
    let default_port: u16 = if scheme == "http" { 80 } else { 443 };
    let field_port = field_port.filter(|port| {
        *port != 0 && !(scheme == "http" && *port == 443) && !(scheme == "https" && *port == 80)
    });
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if let Some(port) = field_port.filter(|port| *port != default_port) {
        if !authority.is_empty() && !authority_has_port(authority) {
            return format!("{scheme}://{authority}:{port}{tail}");
        }
    }
    format!("{scheme}://{rest}")
}

/// Replace a WebDAV port retained by [`split_server_field`]. Both
/// `h:80/dav:123` and CloudPanel's `h/dav:123:80` name the path `/dav:123`.
/// Read the original port once, then put the job port in the authority so
/// the builder cannot read the collection suffix as a second port.
/// Full URLs keep their authority. With no embedded port, config.port applies.
pub(crate) fn with_job_port(server: &str, port: u16) -> String {
    let (text, embedded) = read_server_field(server);
    if embedded.is_none() {
        return text;
    }
    let end = text.find(['/', '?', '#']).unwrap_or(text.len());
    let (authority, rest) = text.split_at(end);
    format!("{authority}:{port}{rest}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round 12 on #1712: the port field goes after the host name only when
    /// the field names no port of its own, so a bracketed IPv6 literal and a
    /// path with a `:` keep it; a field the split never reads a port from
    /// (an unbracketed IPv6 literal, a URL) is left as written, as is an
    /// empty one.
    #[test]
    fn the_port_field_goes_after_the_host_name_only_when_the_field_names_none() {
        for (server, port, written) in [
            ("h.test", Some(8443), "h.test:8443"),
            ("h.test/dav", Some(8443), "h.test:8443/dav"),
            ("h.test/a:b", Some(8443), "h.test:8443/a:b"),
            (
                "h.test/dav?view=x:1",
                Some(8443),
                "h.test:8443/dav?view=x:1",
            ),
            ("u@h.test/dav", Some(8443), "u@h.test:8443/dav"),
            ("[::1]", Some(22), "[::1]:22"),
            ("[::1]/dav", Some(8443), "[::1]:8443/dav"),
            ("h.test:123/dav", Some(8443), "h.test:123/dav"),
            ("h.test/dav:123", Some(8443), "h.test/dav:123"),
            ("::1", Some(22), "::1"),
            ("2001:db8::1/dav", Some(8443), "2001:db8::1/dav"),
            ("https://h.test/dav", Some(8443), "https://h.test/dav"),
            ("", Some(8443), ""),
            ("h.test", None, "h.test"),
        ] {
            assert_eq!(server_field_with_port(server, port), written, "{server}");
        }
    }

    /// Round 12 on #1712: the host a reader hands on to the WebDAV builder,
    /// read again, names the text and the port the field named, so the
    /// builder opens what the reader read; `h.test:80/dav:123` keeps its own
    /// port, since `h.test/dav:123` would read as port 123.
    #[test]
    fn a_split_server_field_reads_back_to_what_it_named() {
        for (server, host, port) in [
            ("h.test/dav:123", "h.test/dav", Some(123)),
            ("h.test:123/dav", "h.test/dav", Some(123)),
            ("h.test:80/dav:123", "h.test:80/dav:123", Some(80)),
            ("h.test/dav:80:123", "h.test/dav:80:123", Some(123)),
            ("h.test/dav?view=x:123", "h.test/dav?view=x:123", None),
            ("[2001:db8::1]:123/dav", "[2001:db8::1]/dav", Some(123)),
            ("[2001:db8::1]/dav:123", "[2001:db8::1]/dav", Some(123)),
            ("2001:db8::1", "2001:db8::1", None),
            ("https://h.test:8443/dav", "https://h.test:8443/dav", None),
        ] {
            assert_eq!(
                split_server_field(server),
                (host.to_string(), port),
                "{server}"
            );
            let (again, again_port) = read_server_field(host);
            assert_eq!(again, read_server_field(server).0, "{server}");
            assert_eq!(again_port.or(port), port, "{server}");
        }
    }

    #[test]
    fn webdav_scheme_url_honors_the_port_field_in_the_authority() {
        for (scheme, rest, port, expected) in [
            ("https", "host/dav", Some(8443), "https://host:8443/dav"),
            ("http", "host/dav", Some(5005), "http://host:5005/dav"),
            ("http", "host/dav", Some(443), "http://host/dav"),
            ("http", "host/dav", Some(80), "http://host/dav"),
            ("http", "host/dav", None, "http://host/dav"),
            ("http", "host/dav", Some(0), "http://host/dav"),
            ("https", "host/dav", Some(443), "https://host/dav"),
            ("https", "host/dav", None, "https://host/dav"),
            ("https", "host/dav", Some(0), "https://host/dav"),
            ("https", "host/dav", Some(80), "https://host/dav"),
            ("https", "host:80/dav", Some(80), "https://host:80/dav"),
            (
                "https",
                "host:9443/dav",
                Some(8443),
                "https://host:9443/dav",
            ),
            ("https", "host:443/dav", None, "https://host:443/dav"),
            ("https", "[::1]/dav", Some(8443), "https://[::1]:8443/dav"),
            (
                "http",
                "[::1]:8080/dav",
                Some(8443),
                "http://[::1]:8080/dav",
            ),
            (
                "https",
                "user@host/dav",
                Some(8443),
                "https://user@host:8443/dav",
            ),
            (
                "https",
                "user:pw@host:9443/dav",
                Some(8443),
                "https://user:pw@host:9443/dav",
            ),
            (
                "https",
                "host/dav?x=1#frag",
                Some(8443),
                "https://host:8443/dav?x=1#frag",
            ),
            ("https", "host?x=1", Some(8443), "https://host:8443?x=1"),
            (
                "https",
                "host/remote.php/dav/files/{username}/",
                Some(8443),
                "https://host:8443/remote.php/dav/files/{username}/",
            ),
        ] {
            assert_eq!(
                webdav_scheme_url(scheme, rest, port),
                expected,
                "{scheme}://{rest} on {port:?}"
            );
        }
    }

    /// #1506 Requested 188: the host is what the URL parser says, so query,
    /// fragment, userinfo and port tricks cannot make a public host look local.
    #[test]
    fn a_padded_scheme_url_is_returned_whole_without_splitting_its_path_tail() {
        for field in [
            " https://h.test/dav:123",
            "https://h.test/dav:123 ",
            "\thttp://h.test:8443/dav:5005\n",
            " davs://h.test/dav:123 ",
        ] {
            assert_eq!(
                read_server_field(field),
                (field.to_string(), None),
                "{field:?}"
            );
        }
    }

    #[test]
    fn endpoint_host_is_the_host_the_request_reaches() {
        for (endpoint, host) in [
            ("https://Example.COM:8443/path", "example.com"),
            ("example.com:9000", "example.com"),
            ("evil.com?.local", "evil.com"),
            ("evil.com#.local", "evil.com"),
            ("http://user:pw@evil.com/x.local", "evil.com"),
            ("[::1]:1800", "::1"),
            (
                "http://192.168.1.1.attacker.com:8080",
                "192.168.1.1.attacker.com",
            ),
            ("10.0.0.5:1900", "10.0.0.5"),
        ] {
            assert_eq!(endpoint_host(endpoint).as_deref(), Some(host), "{endpoint}");
        }
        assert_eq!(endpoint_host(""), None);
    }

    #[test]
    fn private_ip_is_judged_on_the_address_not_the_text() {
        for private in [
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.50",
            "169.254.1.1",
            "127.0.0.1",
            "127.5.6.7",
            "::1",
        ] {
            assert!(host_is_private_ip(private), "{private}");
        }
        for public in [
            "10.example.com",
            "192.168.1.1.attacker.com",
            "172.20.0.1.x.com",
            "127.evil.com",
            "172.32.0.1",
            "8.8.8.8",
            "example.com",
        ] {
            assert!(!host_is_private_ip(public), "{public}");
        }
    }

    #[test]
    fn loopback_endpoints_stay_on_this_machine() {
        assert!(endpoint_stays_on_this_machine("https://127.0.0.1:1800"));
        assert!(endpoint_stays_on_this_machine("http://localhost:9000"));
        assert!(endpoint_stays_on_this_machine("https://127.0.0.1"));
        assert!(endpoint_stays_on_this_machine("https://[::1]:443"));
        assert!(endpoint_stays_on_this_machine(
            "https://127.5.6.7:8000/path"
        ));
    }

    #[test]
    fn routed_endpoints_do_not() {
        assert!(!endpoint_stays_on_this_machine(
            "https://storage.googleapis.com"
        ));
        assert!(!endpoint_stays_on_this_machine(
            "https://s3.eu-central-003.backblazeb2.com"
        ));
        // A bucket literally named "localhost" must not be misread: the host
        // here is the real endpoint, not the path segment.
        assert!(!endpoint_stays_on_this_machine(
            "https://s3.example.com/localhost"
        ));
    }

    /// The host is the one the URL parser reaches, so text after `#`, `?` or a
    /// backslash cannot pose as the userinfo of a loopback address.
    #[test]
    fn a_loopback_address_after_a_fragment_or_backslash_is_not_the_host() {
        for endpoint in [
            "http://evil.com#@127.0.0.1",
            "http://evil.com?@127.0.0.1",
            "http://evil.com\\@127.0.0.1:9000",
            "http://localhost.evil.com",
            "evil.com#@localhost",
        ] {
            assert!(!endpoint_stays_on_this_machine(endpoint), "{endpoint}");
        }
        assert!(endpoint_stays_on_this_machine("user:pw@127.0.0.1:9000"));
        assert!(endpoint_stays_on_this_machine("http://LOCALHOST:9000"));
    }

    /// The boundary against the other "local" predicate. An mDNS name is on a
    /// network, so it must answer false here even though it answers true to
    /// `is_local_s3_endpoint`. This test is the one that fails if the two are
    /// ever merged.
    #[test]
    fn mdns_and_lan_names_are_not_this_machine() {
        assert!(!endpoint_stays_on_this_machine("http://minio.local:9000"));
        assert!(!endpoint_stays_on_this_machine("http://nas.local"));
        assert!(!endpoint_stays_on_this_machine("http://minio.lan:9000"));
        assert!(!endpoint_stays_on_this_machine("http://192.168.1.10:9000"));
        assert!(!endpoint_stays_on_this_machine("http://10.0.0.5:9000"));
    }
}
