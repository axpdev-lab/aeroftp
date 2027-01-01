//! Whether a Jianguoyun account has a real top-level folder named `dav`.
//! See `profile_loader::is_legacy_jianguoyun_dav`: an old-preset profile and
//! a current one that starts in a real `dav` folder are identical in the saved
//! data, so the connect asks the server and saves the answer in the profile.

use serde_json::Value;
use std::time::Duration;

use crate::credential_store::CredentialStore;
use crate::providers::webdav::{CONFIRMED_COLLECTION, CONFIRMED_FILE, RESOURCETYPE_CONFIRMED};
use crate::providers::{ProviderConfig, ProviderError, ProviderFactory, StorageProvider};
use crate::user_partitions as users;

/// The derived profile key: "present" or "absent"; missing means unknown.
pub const FIELD: &str = "jianguoyunDavFolder";

/// The order of the stored answers: a counter every recorded answer moves
/// one step on ([`record`]), and every other write that changes the answer
/// moves too ([`forget_moved_answers`]). A probe records only when the
/// counter still holds the value it read with its profile, so an answer
/// recorded after that read (by a probe that answered later, or by another
/// writer) is never overwritten by this one, and a probe that read the
/// profile after it wins over it: the order does not depend on any clock.
pub const GENERATION: &str = "jianguoyunDavFolderGeneration";

/// How long a connect waits for its answer's write ([`record`]) before it
/// goes on: the write waits for another writer of the same list (up to the
/// profile-list lock's own minute) and keeps going on its own thread past
/// this, so a held lock never holds the connect.
pub const RECORD_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};

/// Shared budget for the probe connection and its subsequent `stat`.
/// A timeout writes nothing and the current rule (the stored answer, or the
/// old-preset fallback) decides the start folder.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// The wait [`settle_on`] gives the answer's write: [`RECORD_WAIT`]. A unit
/// test that queues the write behind a held profile list sets
/// [`QUEUED_WRITE_IN_TEST`] in its own child process and gets that short wait;
/// every other unit test waits as long as a write can take on a loaded
/// runner, so a slow machine never reads as a held lock (a write that took
/// over 100 ms failed `settle_records_only_certain_answers` and
/// `a_same_key_unlock_during_the_probe_refuses_the_deferred_write` under load).
fn record_wait() -> Duration {
    #[cfg(test)]
    if !QUEUED_WRITE_IN_TEST.load(std::sync::atomic::Ordering::SeqCst) {
        return Duration::from_secs(30);
    }
    RECORD_WAIT
}

/// Set by a unit test that holds the profile list while the write is
/// queued ([`record_wait`]). Only ever set inside an isolated child process,
/// so it never shortens the wait of another test.
#[cfg(test)]
pub(crate) static QUEUED_WRITE_IN_TEST: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// How long a write queued under [`QUEUED_WRITE_IN_TEST`] waits for the
/// profile list: the app's own minute, not the 300 ms of the other tests.
/// The test decides when the list is free, so on a loaded runner the write
/// must not give up before the test releases it.
#[cfg(test)]
pub(crate) const QUEUED_LOCK_WAIT: Duration = Duration::from_secs(60);

/// How long the [`RECORD_WAIT`] timeout path may spend reading the stored
/// profile for a winning answer ([`winning_answer`]): the write it races is
/// already late, so the check stays short and a miss is the safe answer.
/// No unit test expects a miss for lack of time, so there it has the time a
/// loaded runner needs.
const WINNER_CHECK_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(10)
} else {
    Duration::from_millis(300)
};

/// Whether a saved profile keeps its written start folder: an encrypted
/// folder is bound, or the server said the account has a real `dav` folder.
pub fn keeps_written_start(profile: &Value) -> bool {
    crate::profile_loader::profile_overlay_bound(profile)
        || profile.get(FIELD).and_then(|v| v.as_str()) == Some("present")
}

/// Whether the connect must ask the server: the profile matches the narrow
/// old-preset rule with no encrypted folder bound (whatever the field says,
/// so a folder created or removed since is seen at the next connect).
pub fn needs_probe(profile: &Value) -> bool {
    crate::profile_loader::profile_needs_jianguoyun_dav_probe(profile)
}

/// The server's certain answer, or None when there is none: `stat` on `/dav`
/// tells a real folder from a regular file of the same name (a certain "no
/// folder") only by the type the server confirmed in a 2xx propstat
/// ([`RESOURCETYPE_CONFIRMED`]): a `resourcetype` in a failed propstat leaves
/// the type unread, whatever it holds. A `NotFound` of `/dav` itself is a
/// certain "no folder"; a 404 after a redirect and any other error leave the
/// stored value as it was.
pub async fn probe(provider: &mut dyn StorageProvider) -> Option<bool> {
    // A WebDAV provider tells a 404 that answered `/dav` itself from one
    // that answered the target of a redirect (unknown); `stat` itself reads
    // both as `NotFound`, as its other callers need.
    let answer = match provider
        .as_any_mut()
        .downcast_mut::<crate::providers::webdav::WebDavProvider>()
    {
        Some(dav) => dav.stat_where_404_answered("/dav").await,
        None => provider.stat("/dav").await,
    };
    match answer {
        Ok(entry) => match entry
            .metadata
            .get(RESOURCETYPE_CONFIRMED)
            .map(String::as_str)
        {
            Some(CONFIRMED_COLLECTION) => Some(true),
            Some(CONFIRMED_FILE) => Some(false),
            _ => None,
        },
        Err(ProviderError::NotFound(_)) => Some(false),
        Err(_) => None,
    }
}

/// The endpoint an answer is about: the URL the connection opens
/// ([`endpoint_url`], from the server URL, the port and the WebDAV scheme
/// the connect reads from the profile's options) and the user name. Every
/// check that ties an answer to an endpoint compares this one value:
/// [`forget_moved_answers`], [`record`] and the GUI settle
/// (`user_partitions::SettleEndpoint`).
pub fn endpoint_of(profile: &Value) -> (Option<String>, Option<&str>) {
    let mut options = std::collections::HashMap::new();
    crate::profile_loader::apply_profile_options(&mut options, profile);
    let username = profile.get("username").and_then(Value::as_str);
    let host = filled_host(profile.get("host").and_then(Value::as_str), username);
    let url = host.and_then(|host| {
        // The host and port are read exactly as the connection reads them:
        // the port field is embedded into the server string only when the
        // host names no port of its own, and the factory's split parses the
        // pair back out (`cloud_provider_factory::profile_creds`), so a
        // port already written inside the host is not appended a second time
        // and a port written behind the path is read as the connection
        // reads it. The split is the one every reader shares
        // (`util::endpoint::split_server_field`): a bracketed IPv6 literal
        // keeps its brackets and its path.
        let server = crate::cloud_provider_factory::server_field_with_port(
            &host,
            profile.get("port").and_then(Value::as_u64),
        );
        let (parsed_host, embedded_port) = crate::cloud_provider_factory::parse_server_field_for(
            crate::providers::ProviderType::WebDav,
            &server,
        );
        // A URL with a scheme is kept whole by `server_field_with_port` and
        // `parse_server_field_for`: hand `endpoint_url` the port field too,
        // as `WebDavConfig::opened_url` reads it on the connect.
        let port = embedded_port
            .map(u64::from)
            .or_else(|| profile.get("port").and_then(Value::as_u64));
        endpoint_url(
            Some(parsed_host.as_str()),
            port,
            options.get("tls_mode").map(String::as_str),
        )
    });
    (url, username)
}

/// A server URL with its `{username}` template filled the way the client
/// fills it before it connects (`connection_manifest::expand_username_in_url`,
/// as the CLI and `WebDavConfig` do), so a saved template and the address it
/// expands to compare as one endpoint (review on #1712, M04). A URL without
/// the template is returned as written; one the user name cannot fill stays
/// as written too, so it never equals a filled address (that connect is
/// refused before it opens anything).
pub fn filled_host(host: Option<&str>, username: Option<&str>) -> Option<String> {
    let host = host?;
    Some(
        crate::connection_manifest::expand_username_in_url(host, username.unwrap_or(""))
            .unwrap_or_else(|_| host.to_string()),
    )
}

/// The authority without its port when the port is the scheme's default
/// (`:443` on `https`, `:80` on `http`): the connection opens the same URL
/// with or without it (`WebDavConfig::from_provider_config` composes both
/// spellings to one service), so the canonical form drops it. Any other
/// port, and every port of another scheme, stays as written.
fn without_default_port(authority: &str, scheme: &str) -> String {
    let default: u64 = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return authority.to_string(),
    };
    // The port belongs to the host name: after the last `@` of any
    // user info, and after the `]` of an IPv6 literal.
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
        return authority.to_string();
    };
    let port = &hostport[colon + 1..];
    if !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u64>().ok() == Some(default)
    {
        format!("{prefix}{}", &hostport[..colon])
    } else {
        authority.to_string()
    }
}

/// The URL a WebDAV connection opens, in one canonical spelling, as
/// `WebDavConfig::from_provider_config` composes it: a server URL with a
/// scheme names its own scheme (`webdav`/`dav` read as `http`,
/// `webdavs`/`davs` as `https`) and keeps a port in its authority; with no
/// port in its authority it takes the port argument by the same rule as
/// `WebDavConfig` (`util::endpoint::webdav_scheme_url`: default port, 443 on
/// http and 80 on https omitted, 0 and missing being the scheme default); a
/// URL without
/// a scheme takes the scheme `scheme` names (`http` or `https`), else the
/// default for the port (`https` for 443, `http` for 80),
/// else the scheme the WebDAV provider resolves for `auto` from the host
/// (`http` for a local or Filen host, `https` for everything else, exactly
/// as `WebDavConfig::from_provider_config` decides), and the port, a port
/// written inside the host winning over the separate field and a missing or
/// zero field being the default 443 the Jianguoyun preset uses. The scheme
/// and the host name are case-insensitive and are folded; a user name, path
/// or query around them can be case-sensitive and stays as written
/// (`profile_import_plan::same_target` reads a host the same way). So an edit
/// of the scheme, the port or the server names another endpoint, and a
/// change of case in the host name does not. A port equal to the resolved
/// scheme's default (`443` on `https`, `80` on `http`) is not spelled out, in
/// either spelling of the server URL, so `https://host/dav`,
/// `https://host:443/dav` and a bare `host/dav` on port 443 with `https` are
/// one endpoint; `:8443` stays distinct. `connectEndpoint` in
/// `src/utils/legacyStartFolder.ts` is its GUI twin.
pub fn endpoint_url(host: Option<&str>, port: Option<u64>, scheme: Option<&str>) -> Option<String> {
    let host = host?.trim();
    // `[scheme://]authority[/path...]`, the authority folded only in its
    // host name (after any `user@`). `\` ends the authority only on a URL
    // with a scheme: a schemeless field is split only at `/`, `?` or `#`, as
    // `WebDavConfig::opened_url` splits it.
    // The path keeps its case but not its trailing slashes: the WebDAV
    // builder (`WebDavProvider::build_url`) trims them before it appends a
    // request path, so `/dav` and `/dav/` open one collection (review on
    // #1712, M03). A query or fragment after it stays as written.
    let split = |rest: &str, scheme_url: bool| -> (String, String) {
        let seps: &[char] = if scheme_url {
            &['/', '\\', '?', '#']
        } else {
            &['/', '?', '#']
        };
        let end = rest.find(seps).unwrap_or(rest.len());
        let authority = &rest[..end];
        let name_start = authority.rfind('@').map_or(0, |at| at + 1);
        let path = &rest[end..];
        let tail = path.find(['?', '#']).unwrap_or(path.len());
        (
            format!(
                "{}{}",
                &authority[..name_start],
                authority[name_start..].to_ascii_lowercase()
            ),
            format!("{}{}", path[..tail].trim_end_matches('/'), &path[tail..]),
        )
    };
    if let Some((written, rest)) = host.split_once("://") {
        let lower = written.to_ascii_lowercase();
        let scheme = match lower.as_str() {
            "http" | "webdav" | "dav" => "http",
            "https" | "webdavs" | "davs" => "https",
            _ => {
                let scheme = lower;
                let (authority, path) = split(rest, true);
                let authority = without_default_port(&authority, &scheme);
                return Some(format!("{scheme}://{authority}{path}"));
            }
        };
        let with_port = crate::util::endpoint::webdav_scheme_url(
            scheme,
            rest,
            port.and_then(|p| u16::try_from(p).ok()),
        );
        let rest = with_port
            .split_once("://")
            .map(|(_, r)| r)
            .unwrap_or(&with_port);
        let (authority, path) = split(rest, true);
        let authority = without_default_port(&authority, scheme);
        return Some(format!("{scheme}://{authority}{path}"));
    }
    // A port written in the server field, after its host or closing its
    // path, wins over the port argument, read by the one rule every reader
    // of a server field shares (`util::endpoint::read_server_field`, the
    // WebDAV builder's): the argument is only embedded when the host carries
    // no port of its own. A written or argument port 0 is the default.
    let (host_text, embedded_port) = crate::util::endpoint::read_server_field(host);
    let (authority, path) = split(&host_text, false);
    let port = embedded_port
        .map(u64::from)
        .or(port)
        .filter(|p| *p != 0)
        .unwrap_or(443);
    // The scheme a schemeless host gets is the one the WebDAV provider
    // resolves (`WebDavConfig::from_provider_config`): an explicit
    // `http`/`https` wins, the default port picks its own scheme, and any
    // other port resolves from the host, `http` for a local or Filen host,
    // `https` for everything else. Spelling `auto` here would read one
    // endpoint as two when the provider resolves it.
    let scheme = match scheme.map(str::to_ascii_lowercase).as_deref() {
        Some("http") => "http",
        Some("https") => "https",
        _ if port == 443 => "https",
        _ if port == 80 => "http",
        _ if crate::providers::WebDavConfig::is_local_or_filen_host(host) => "http",
        _ => "https",
    };
    // The same suppression `WebDavConfig` applies: the default port of the
    // resolved scheme is not spelled out, so `host` + 443 + https and
    // `https://host` are one endpoint.
    let port_suffix = match (scheme, port) {
        ("https", 443) | ("http", 80) => String::new(),
        _ => format!(":{port}"),
    };
    Some(format!("{scheme}://{authority}{port_suffix}{path}"))
}

/// Transient marker `profile_import_plan` sets on a profile an overwrite
/// import gave its own `dav` answer to: [`forget_moved_answers`] reads it and
/// removes it, so it never reaches the stored list. It tells an answer the
/// imported file states apart from the one the stored profile carried over,
/// which a moved endpoint must drop.
pub const STATED_FIELD: &str = "jianguoyunDavFolderStatedByImport";

/// Drops an answer a profile carried over from another endpoint. A write that
/// moves a saved profile to another server URL, scheme, port or user (a GUI or
/// CLI edit)
/// keeps every field it does not touch, this one included, so an answer about
/// the old endpoint would be read for the new one when the next probe gives
/// none. A profile whose endpoint changed keeps only an answer that differs
/// from the one it had, or one the imported file states for it
/// ([`STATED_FIELD`]); the same unstated answer is the old one carried over,
/// and the next connect asks again.
pub fn forget_moved_answers(previous: &[Value], profiles: &mut [Value]) {
    for profile in profiles.iter_mut() {
        // The import marker is read here and never persists.
        let stated = profile
            .as_object_mut()
            .is_some_and(|object| object.remove(STATED_FIELD) == Some(Value::Bool(true)));
        let Some(id) = profile.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(before) = previous
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
        else {
            continue;
        };
        if endpoint_of(before) == endpoint_of(profile) && anonymous(before) == anonymous(profile) {
            continue;
        }
        let carried = !stated
            && profile
                .get(FIELD)
                .is_some_and(|answer| before.get(FIELD) == Some(answer));
        if carried {
            if let Some(object) = profile.as_object_mut() {
                object.remove(FIELD);
            }
        }
    }
    keep_generations(previous, profiles);
}

thread_local! {
    /// The step [`record`] is writing on this thread now: the profile id and
    /// the [`GENERATION`] it sets. Only [`record`] sets it, around its own
    /// list write, so [`keep_generations`] can tell its trusted step from a
    /// counter a list writer sent; nothing serialized can claim it.
    static RECORDING: std::cell::RefCell<Option<(String, u64)>> =
        const { std::cell::RefCell::new(None) };
}

/// Clears [`RECORDING`] when [`record`]'s list write ends, however it ends.
struct RecordingStep;

impl Drop for RecordingStep {
    fn drop(&mut self) {
        RECORDING.with(|step| step.borrow_mut().take());
    }
}

/// The [`GENERATION`] every written profile stores: the stored counter, not
/// the one a writer sent (a GUI list read earlier, an imported file), moved
/// one step on when the write changes the answer. [`record`]'s own step is
/// kept, so a write never moves the counter back, including its first step
/// on a profile that has an answer and no counter yet (an imported or
/// duplicated one): a confirmation of that answer must still outrank a probe
/// that read the profile before it (review on #1712, M05).
fn keep_generations(previous: &[Value], profiles: &mut [Value]) {
    for profile in profiles.iter_mut() {
        let id = profile.get("id").and_then(Value::as_str);
        let before = id.and_then(|id| {
            previous
                .iter()
                .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
        });
        let stored = before
            .and_then(|p| p.get(GENERATION))
            .and_then(Value::as_u64);
        let written = profile.get(GENERATION).and_then(Value::as_u64);
        // A profile new to the list has no earlier reading a probe could
        // hold: it starts with no counter.
        let changed = before.is_some_and(|p| p.get(FIELD) != profile.get(FIELD));
        let recorded = before.is_some()
            && RECORDING.with(|step| {
                step.borrow().as_ref().is_some_and(|(recorded_id, step)| {
                    id == Some(recorded_id.as_str())
                        && written == Some(*step)
                        && *step == stored.unwrap_or(0).saturating_add(1)
                })
            });
        let generation = match (stored, written) {
            _ if recorded => written,
            (stored, _) if changed => Some(stored.unwrap_or(0).saturating_add(1)),
            (stored, _) => stored,
        };
        if let Some(object) = profile.as_object_mut() {
            match generation {
                Some(generation) => {
                    object.insert(GENERATION.to_string(), Value::from(generation));
                }
                None => {
                    object.remove(GENERATION);
                }
            }
        }
    }
}

/// The stored form of an answer, for a value read from outside (an imported
/// backup): `present` and `absent` are the only values the probe writes, and
/// anything else is no answer.
pub fn answer_value(value: &str) -> Option<&'static str> {
    match value {
        "present" => Some("present"),
        "absent" => Some("absent"),
        _ => None,
    }
}

/// Set the field on an in-memory profile.
pub fn apply(profile: &mut Value, present: bool) {
    profile[FIELD] = Value::from(if present { "present" } else { "absent" });
}

/// Whether two readings of a saved profile name one probe target: the same
/// endpoint ([`endpoint_of`]), probe eligibility, provider and written folder. An
/// answer is stored, and a probed connection handed over, only while the
/// saved profile still names the target it was probed for.
pub fn same_target(a: &Value, b: &Value) -> bool {
    endpoint_of(a) == endpoint_of(b)
        && anonymous(a) == anonymous(b)
        && needs_probe(a) == needs_probe(b)
        && a.get("providerId").and_then(|v| v.as_str())
            == b.get("providerId").and_then(|v| v.as_str())
        && start_folder(a) == start_folder(b)
}

/// The start folder a profile names, as the loader reads it: the
/// `{username}` template filled with the profile's user name (`/{username}/`
/// of user `dav` is `/dav/`, review on #1712, D3), a trailing slash no other
/// folder (`/dav` and `/dav/` are one, I4365), a missing path the root. The
/// stored dav answer plays no part: it is what the comparison decides on.
pub(crate) fn start_folder(profile: &Value) -> String {
    let text = |key: &str| profile.get(key).and_then(|v| v.as_str()).unwrap_or("");
    filled_start_folder(text("initialPath"), text("username"))
}

/// [`start_folder`] of a folder `written` for user `username`: filled as
/// `connection_manifest::expand_username_in_path` fills it (as written when
/// the name cannot fill it), without its trailing slashes.
pub(crate) fn filled_start_folder(written: &str, username: &str) -> String {
    crate::connection_manifest::expand_username_in_path(written, username)
        .unwrap_or_else(|_| written.to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Whether `profile` connects anonymously (its effective `anonymous` option,
/// as the connect reads it from the options). An answer is about the
/// authentication mode it was recorded in: an anonymous session can see
/// another tree than the account's (review on #1712, M08).
pub fn anonymous(profile: &Value) -> bool {
    let mut options = std::collections::HashMap::new();
    crate::profile_loader::apply_profile_options(&mut options, profile);
    options.get("anonymous").is_some_and(|v| v == "true")
}

/// Whether two readings of a saved profile build one connection: the same
/// probe target ([`same_target`]), protocol and connection options as the
/// connect applies them (`profile_loader::apply_profile_options`), so a
/// certificate check turned on during a probe is another connection (review
/// on #1712). The probe's own settlement ([`FIELD`], [`GENERATION`]) is not
/// part of it: it may change in between.
pub fn same_connection(a: &Value, b: &Value) -> bool {
    let options = |profile: &Value| {
        let mut options = std::collections::HashMap::new();
        crate::profile_loader::apply_profile_options(&mut options, profile);
        options
    };
    same_target(a, b)
        && a.get("protocol").and_then(Value::as_str) == b.get("protocol").and_then(Value::as_str)
        && options(a) == options(b)
}

/// What [`record`] did with an answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Recorded {
    /// Stored in the saved profile.
    Written,
    /// Not stored: an answer was recorded (or the answer changed) after the
    /// probe read its profile ([`GENERATION`]); the stored one, which won,
    /// is given (None for no stored answer).
    Superseded(Option<bool>),
    /// Not stored: the saved profile is gone or names another endpoint
    /// (an edit landed during the probe), so the answer is about a target
    /// the profile no longer opens.
    Moved,
}

/// The answer a profile's [`FIELD`] names: `present` or `absent`; anything
/// else, or no field, is no answer.
pub fn stored_answer(profile: &Value) -> Option<bool> {
    match profile.get(FIELD).and_then(Value::as_str) {
        Some("present") => Some(true),
        Some("absent") => Some(false),
        _ => None,
    }
}

/// Store the answer in the saved profile `probed` names, in the list it was
/// read from: `users::cli_update_server_profiles_for_user` for a user account
/// (the legacy owner's for a connection that began with no account, once
/// accounts exist), else the legacy `config_server_profiles` list under
/// `users::ProfileListLock`. Written only while the stored profile still
/// names the endpoint the probe ran against ([`endpoint_of`] plus
/// `providerId` and `initialPath`) and its [`GENERATION`] is still the one
/// `probed` was read with; the write moves the counter one step on.
pub fn record(
    store: &CredentialStore,
    user_id: Option<i64>,
    probed: &Value,
    present: bool,
) -> Result<Recorded, String> {
    let profile_id = probed.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let read_with = probed.get(GENERATION).and_then(Value::as_u64);
    // The connection the probe ran with, not only its target (review on
    // #1712): an answer read with a check the profile has turned on since
    // is not recorded for it.
    let same_endpoint = |profile: &Value| same_connection(profile, probed);
    let mut outcome = Recorded::Moved;
    let mut write = |profiles: &mut Vec<Value>| {
        let Some(profile) = profiles
            .iter_mut()
            .find(|profile| profile.get("id").and_then(|v| v.as_str()) == Some(profile_id))
        else {
            outcome = Recorded::Moved;
            return false;
        };
        if !same_endpoint(profile) {
            tracing::debug!(
                "jianguoyun dav probe: profile {profile_id} changed endpoint during the probe; answer not recorded"
            );
            outcome = Recorded::Moved;
            return false;
        }
        let stored = profile.get(GENERATION).and_then(Value::as_u64);
        if stored != read_with {
            tracing::debug!(
                "jianguoyun dav probe: profile {profile_id} holds a later answer; answer not recorded"
            );
            outcome = Recorded::Superseded(stored_answer(profile));
            return false;
        }
        // A counter that cannot move one step on (a restored backup can
        // carry the maximum) cannot order this write after another probe
        // that read the same snapshot: the answer is left as stored and the
        // connect opens with it, as for a later answer (review on #1712).
        let Some(step) = stored.unwrap_or(0).checked_add(1) else {
            tracing::debug!(
                "jianguoyun dav probe: profile {profile_id} cannot order another answer; answer not recorded"
            );
            outcome = Recorded::Superseded(stored_answer(profile));
            return false;
        };
        apply(profile, present);
        profile[GENERATION] = Value::from(step);
        RECORDING.with(|recording| *recording.borrow_mut() = Some((profile_id.to_string(), step)));
        outcome = Recorded::Written;
        true
    };
    let _step = RecordingStep;
    // A connection that began with no account (`None`, or
    // `LEGACY_ONLY_ACCOUNT` from a capture that names it) read its profile
    // from the legacy list; once accounts exist that list is the legacy
    // owner's (`users::captured_list_owner`), so the answer goes there, never
    // to the legacy blob, which then mirrors whichever account is active.
    let target = users::captured_list_owner(user_id.unwrap_or(users::LEGACY_ONLY_ACCOUNT))?;
    if target != users::LEGACY_ONLY_ACCOUNT {
        users::cli_update_server_profiles_for_user(store, target, &mut write)?;
    } else {
        // Read and written under the lock of the list it stands in for.
        let _lock = users::ProfileListLock::acquire_for_path(&users::cli_db_path()?)?;
        match store.get("config_server_profiles") {
            Ok(raw) => {
                let mut profiles: Vec<Value> =
                    serde_json::from_str(&raw).map_err(|_| "Invalid saved profiles")?;
                if write(&mut profiles) {
                    store
                        .store(
                            "config_server_profiles",
                            &serde_json::to_string(&profiles).map_err(|e| e.to_string())?,
                        )
                        .map_err(|e| e.to_string())?;
                }
            }
            // No list was ever saved: there is no profile the answer could
            // belong to, the same outcome as a moved target.
            Err(crate::credential_store::CredentialError::NotFound(_)) => {}
            // Any other read failure (a locked or undecryptable vault) is a
            // persistence failure, not a moved target: report it sanitized,
            // never the raw vault error.
            Err(_) => {
                return Err("the saved profile list could not be read".to_string());
            }
        }
    }
    Ok(outcome)
}

/// The answer the stored profile holds now, when its [`GENERATION`] moved
/// past the one `probed` was read with while this probe's write still
/// waited past [`RECORD_WAIT`]: another answer was recorded first and is
/// the one the connect must open with. `None` when the stored profile
/// cannot be read in time or shows no later generation - the order is then
/// not established and the caller must not apply its uncommitted answer.
/// The read takes no [`users::ProfileListLock`]: it only has to see whether
/// a generation moved, never to write.
fn winning_answer(
    store: &CredentialStore,
    user_id: Option<i64>,
    probed: &Value,
) -> Option<Option<bool>> {
    let profile_id = probed.get("id").and_then(|v| v.as_str())?;
    let read_with = probed.get(GENERATION).and_then(Value::as_u64);
    let target = users::captured_list_owner(user_id.unwrap_or(users::LEGACY_ONLY_ACCOUNT)).ok()?;
    let profiles = if target != users::LEGACY_ONLY_ACCOUNT {
        users::cli_list_server_profiles_for_user(store, target).ok()?
    } else {
        let raw = store.get("config_server_profiles").ok()?;
        serde_json::from_str::<Vec<Value>>(&raw).ok()?
    };
    let stored = profiles
        .iter()
        .find(|profile| profile.get("id").and_then(|v| v.as_str()) == Some(profile_id))?;
    if !same_target(stored, probed) {
        return None;
    }
    let moved = match (stored.get(GENERATION).and_then(Value::as_u64), read_with) {
        (Some(stored), Some(read)) => stored > read,
        (Some(_), None) => true,
        _ => false,
    };
    moved.then(|| stored_answer(stored))
}

/// What a connect's settle decided ([`settle_before_connect`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Settled {
    /// The answer applied to the in-memory profile: the probe's, or the
    /// stored one when that one won ([`Recorded::Superseded`]); None when
    /// the profile was not probed or the probe gave no answer.
    pub answer: Option<bool>,
    /// Whether the probe ran at all (the profile matched [`needs_probe`]).
    pub probed: bool,
    /// A stored positive answer belonged to another login or endpoint.
    /// The caller must recalculate placement without persisting a negative.
    pub ignored_foreign_answer: bool,
    /// The saved profile was gone or named another endpoint when the
    /// answer was to be stored ([`Recorded::Moved`]).
    pub moved: bool,
    /// The applied answer is not (yet) the saved one: its write failed, or
    /// was still waiting at [`RECORD_WAIT`]: it goes on on its own thread and
    /// lands only if the list lock frees while the process still runs; if
    /// not, the answer is not saved and the next connect asks again
    /// ([`needs_probe`] does not read the stored answer). On that timeout
    /// the stored profile is read once more within [`WINNER_CHECK_WAIT`]: a
    /// generation that moved names the answer that won and
    /// [`Settled::answer`] is it; when the order cannot be established the
    /// uncommitted answer is not applied and the profile keeps the answer
    /// it was read with.
    /// The reason, for a caller that must tell it apart.
    pub unsaved: Option<String>,
}

/// The endpoint the connection `config` opens, in [`endpoint_url`]'s
/// canonical spelling: its host, port and WebDAV scheme (the `tls_mode`
/// option, as [`endpoint_of`] reads it from a saved profile).
fn endpoint_url_of_config(config: &ProviderConfig) -> Option<String> {
    endpoint_url(
        filled_host(Some(config.host.as_str()), config.username.as_deref()).as_deref(),
        config.port.map(u64::from),
        config.extra.get("tls_mode").map(String::as_str),
    )
}

/// Whether `config` opens the endpoint `profile` names, as [`endpoint_of`]
/// and the connect's own fields ([`endpoint_url_of_config`]) spell it: a
/// stored answer is about that endpoint only, so a connection whose
/// overrides open another one must not read it (review on #1712, I4341).
pub fn answers_for_config(profile: &Value, config: &ProviderConfig) -> bool {
    let named = endpoint_of(profile).0;
    named.is_some()
        && named == endpoint_url_of_config(config)
        && anonymous(profile) == config_is_anonymous(config)
}

/// Whether the connection `config` opens skips authentication, as the
/// WebDAV provider reads it (`extra.anonymous == "true"`): an override of
/// that option opens another tree than the profile's answer is about
/// (review on #1712, I4341 and M08).
pub fn config_is_anonymous(config: &ProviderConfig) -> bool {
    config.extra.get("anonymous").is_some_and(|v| v == "true")
}

/// Ask the server, on a short-lived connection at the account root, whether
/// the account has a real top-level `dav` folder, before the real provider
/// is built, so the real provider opens the right root from the start. Only
/// for profiles that need it (`needs_probe`); the connection and its `stat`
/// share one [`PROBE_DEADLINE`] ([`discover`]). A certain answer is
/// recorded ([`record`]) on a blocking thread of its own, and the connect
/// waits for that write at most [`RECORD_WAIT`]. The write can continue on
/// its own thread after this deadline, landing only
/// if the process still runs when the list lock frees; before applying the
/// uncommitted answer the stored profile is read once within
/// [`WINNER_CHECK_WAIT`] for a generation that moved - a known winner is
/// applied instead, an unestablished order keeps the stored answer
/// ([`Settled::unsaved`] says why either way); the wait is a
/// plain await, so a caller's timeout ends it. The profile gets the answer
/// [`Settled::answer`] names. The caller recomputes the start folder from the
/// (possibly updated) profile afterwards.
pub async fn settle_before_connect(
    config: &ProviderConfig,
    store: &CredentialStore,
    user_id: Option<i64>,
    profile: &mut Value,
) -> Settled {
    if !needs_probe(profile) {
        return Settled::default();
    }
    if let Some(foreign) = forget_foreign_answer(config, profile) {
        return foreign;
    }
    let mut probe_config = config.clone();
    probe_config.initial_path = Some("/".to_string());
    let Ok(mut provider) = ProviderFactory::create(&probe_config) else {
        return Settled {
            probed: true,
            ..Settled::default()
        };
    };
    settle_on(provider.as_mut(), store, user_id, profile).await
}

/// For a connection `config` that does not open the endpoint `profile`
/// names, or not as its user: the saved answer describes a different service
/// or login, so it is dropped from this connection's copy (the saved profile
/// keeps it), and the [`Settled`] that says so is returned; `None` when the
/// connection is the profile's own. A caller that never probes (a list whose
/// account is unknown) still needs this check: skipping the probe must not
/// leave the provider rooted at another endpoint's or user's `/dav` (review
/// on #1712, M13).
pub fn forget_foreign_answer(config: &ProviderConfig, profile: &mut Value) -> Option<Settled> {
    if probes_the_profiles_user(config, profile)
        && endpoint_of(profile).0 == endpoint_url_of_config(config)
        && anonymous(profile) == config_is_anonymous(config)
    {
        return None;
    }
    let ignored_foreign_answer = stored_answer(profile) == Some(true);
    if ignored_foreign_answer {
        if let Some(fields) = profile.as_object_mut() {
            fields.remove(FIELD);
        }
    }
    Some(Settled {
        ignored_foreign_answer,
        ..Settled::default()
    })
}

/// Whether `config` connects as the user `profile` names. A stored
/// credential can carry a user name of its own (a JSON credential from
/// `--credential-json`, a mode duplicate given another `--username`, an
/// imported backup, a user name edited with the password left blank), and the
/// connection logs in as that user: an answer about that account would be
/// stored on, and read for, a profile that names another one (review on
/// #1712). Such a profile is not probed and cannot lend its answer.
fn probes_the_profiles_user(config: &ProviderConfig, profile: &Value) -> bool {
    let named = profile
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("");
    let probed = config.username.as_deref().unwrap_or("");
    if probed == named {
        return true;
    }
    tracing::debug!(
        "jianguoyun dav probe: the stored credential names another user than the profile; not probed"
    );
    false
}

/// [`settle_before_connect`] on a provider already built at the account
/// root: connect it and ask ([`discover`]), disconnect it, then record a
/// certain answer and apply the one [`Settled::answer`] names.
pub(crate) async fn settle_on(
    provider: &mut dyn StorageProvider,
    store: &CredentialStore,
    user_id: Option<i64>,
    profile: &mut Value,
) -> Settled {
    if !needs_probe(profile) {
        return Settled::default();
    }
    let mut settled = Settled {
        probed: true,
        ..Settled::default()
    };
    let answer = discover(provider).await;
    let _ = provider.disconnect().await;
    let Some(answer) = answer else {
        return settled;
    };
    // The write is not part of the discovery budget: it waits only for
    // another writer of the same list, on its own thread.
    let write_store = store.reopen();
    let probed = profile.clone();
    let read_with = probed.clone();
    let write = tokio::task::spawn_blocking(move || record(&write_store, user_id, &probed, answer));
    settled.answer = Some(answer);
    match tokio::time::timeout(record_wait(), write).await {
        Ok(Ok(Ok(Recorded::Written))) => {}
        // A later answer won: it is the one this connect opens with.
        Ok(Ok(Ok(Recorded::Superseded(winner)))) => settled.answer = winner,
        // The answer is about the endpoint this connect opens, which the
        // saved profile no longer names: applied here, never stored.
        Ok(Ok(Ok(Recorded::Moved))) => settled.moved = true,
        Ok(Ok(Err(e))) => {
            tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
            settled.unsaved = Some(e);
        }
        Ok(Err(e)) => {
            let e = format!("the answer's write stopped: {e}");
            tracing::warn!("Could not record the Jianguoyun dav folder answer: {e}");
            settled.unsaved = Some(e);
        }
        Err(_) => {
            settled.unsaved =
                Some("the answer's write is still waiting for the profile list".to_string());
            // The queued write can still lose to an answer recorded after
            // the probe read its profile, and that answer is the one this
            // connect must open with: within a small budget, read the
            // stored profile's generation. A moved generation names the
            // winner; when the order cannot be established the uncommitted
            // answer is not applied and the profile keeps the answer it
            // was read with (review on #1712).
            let check_store = store.reopen();
            let read_for_check = read_with.clone();
            let winner = tokio::time::timeout(
                WINNER_CHECK_WAIT,
                tokio::task::spawn_blocking(move || {
                    winning_answer(&check_store, user_id, &read_for_check)
                }),
            )
            .await;
            settled.answer = match winner {
                Ok(Ok(Some(winner))) => winner,
                _ => stored_answer(&read_with),
            };
        }
    }
    match settled.answer {
        Some(answer) => apply(profile, answer),
        None => {
            if let Some(object) = profile.as_object_mut() {
                object.remove(FIELD);
            }
        }
    }
    settled
}

/// The short-lived connection and its `stat`, within ONE [`PROBE_DEADLINE`]
/// together: a slow connect leaves the `stat` only what is left of it, so
/// the real connection never waits for the probe longer than that budget.
/// `None` (unknown) past it or on any failure.
async fn discover(provider: &mut dyn StorageProvider) -> Option<bool> {
    tokio::time::timeout(PROBE_DEADLINE, async {
        provider.connect().await.ok()?;
        probe(provider).await
    })
    .await
    .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::providers::{ProviderError, ProviderType, RemoteEntry};
    use async_trait::async_trait;

    /// What `stat` answers the probe, scripted per test.
    enum StatScript {
        /// A directory named `dav`: a certain "present".
        Dir,
        /// A regular file named `dav`, its `resourcetype` confirmed by a
        /// 2xx propstat: a certain "absent".
        File,
        /// Not a collection, but `resourcetype` came back in a failed
        /// propstat: unknown.
        TypeUnread,
        /// A collection read from a failed `resourcetype` propstat: unknown.
        DirTypeUnread,
        /// `NotFound`: a certain "absent".
        Missing,
        /// A connect failure: unknown.
        ConnectFails,
        /// An auth failure: unknown.
        AuthFails,
        /// A server error: unknown.
        ServerFails,
        /// A timeout: unknown.
        TimesOut,
        /// A `stat` that never answers inside the deadline.
        Stalls,
    }

    /// The smallest provider the probe needs: `stat` answers what the test
    /// scripts, everything else is unreachable.
    struct ProbeProvider {
        stat: StatScript,
        cds: Vec<String>,
        /// How long `connect` takes.
        connect_takes: Duration,
        /// Every path `stat` was asked for.
        stats: Vec<String>,
    }

    impl ProbeProvider {
        fn scripted(stat: StatScript) -> Self {
            Self {
                stat,
                cds: vec![],
                connect_takes: Duration::ZERO,
                stats: vec![],
            }
        }
    }

    #[async_trait]
    impl StorageProvider for ProbeProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::WebDav
        }
        fn display_name(&self) -> String {
            "probe".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            tokio::time::sleep(self.connect_takes).await;
            if matches!(self.stat, StatScript::ConnectFails) {
                return Err(ProviderError::ConnectionFailed("down".into()));
            }
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, _p: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            Ok(vec![])
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, p: &str) -> Result<(), ProviderError> {
            self.cds.push(p.to_string());
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _r: &str,
            _l: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("download".into()))
        }
        async fn download_to_bytes(&mut self, _r: &str) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::NotSupported("download".into()))
        }
        async fn upload(
            &mut self,
            _l: &str,
            _r: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("upload".into()))
        }
        async fn mkdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("mkdir".into()))
        }
        async fn delete(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("delete".into()))
        }
        async fn rmdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir".into()))
        }
        async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir".into()))
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".into()))
        }
        async fn prepare_file_move(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("move".into()))
        }
        async fn stat(&mut self, p: &str) -> Result<RemoteEntry, ProviderError> {
            self.stats.push(p.to_string());
            match self.stat {
                StatScript::Dir => {
                    let mut entry = RemoteEntry::directory("dav".into(), p.into());
                    entry.metadata.insert(
                        RESOURCETYPE_CONFIRMED.to_string(),
                        CONFIRMED_COLLECTION.to_string(),
                    );
                    Ok(entry)
                }
                StatScript::DirTypeUnread => Ok(RemoteEntry::directory("dav".into(), p.into())),
                StatScript::File => {
                    let mut entry = RemoteEntry::file("dav".into(), p.into(), 3);
                    entry.metadata.insert(
                        RESOURCETYPE_CONFIRMED.to_string(),
                        CONFIRMED_FILE.to_string(),
                    );
                    Ok(entry)
                }
                StatScript::TypeUnread => Ok(RemoteEntry::file("dav".into(), p.into(), 0)),
                StatScript::Missing => Err(ProviderError::NotFound(p.into())),
                StatScript::ConnectFails => Err(ProviderError::ConnectionFailed("down".into())),
                StatScript::AuthFails => Err(ProviderError::AuthenticationFailed("denied".into())),
                StatScript::ServerFails => Err(ProviderError::ServerError("500".into())),
                StatScript::TimesOut => Err(ProviderError::Timeout),
                StatScript::Stalls => {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Ok(RemoteEntry::directory("dav".into(), p.into()))
                }
            }
        }
        async fn size(&mut self, _p: &str) -> Result<u64, ProviderError> {
            Err(ProviderError::NotFound(_p.to_string()))
        }
        async fn exists(&mut self, _p: &str) -> Result<bool, ProviderError> {
            Err(ProviderError::NotSupported("exists".into()))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("probe".into())
        }
    }

    /// The old-preset profile shape: `/dav` start folder under a `/dav`
    /// server URL, no overlay bound, no field yet.
    fn candidate(extra: Value) -> Value {
        let mut profile = serde_json::json!({
            "id": "srv_probe",
            "providerId": "jianguoyun",
            "protocol": "webdav",
            "host": "https://dav.jianguoyun.com/dav",
            "username": "a@b.c",
            "initialPath": "/dav/",
        });
        if let (Some(dst), Some(src)) = (profile.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        profile
    }

    /// M03 (review on #1712): a trailing slash on the collection path is
    /// one endpoint with the bare path, as the WebDAV builder trims it, in
    /// both directions and for both a fresh answer (the settle's
    /// `SettleEndpoint`) and a stored one ([`endpoint_of`]). Another path,
    /// a non-default port and another login stay distinct; a query stays.
    #[test]
    fn a_trailing_slash_does_not_make_another_endpoint() {
        let url = |host: &str, port: Option<u64>| endpoint_url(Some(host), port, None).unwrap();
        assert_eq!(
            url("https://dav.example.test/dav/", None),
            url("https://dav.example.test/dav", None)
        );
        assert_eq!(
            url("https://dav.example.test/dav//", None),
            "https://dav.example.test/dav"
        );
        assert_eq!(
            url("dav.example.test/dav/", Some(443)),
            url("https://dav.example.test/dav", None)
        );
        assert_eq!(
            url("https://dav.example.test/", None),
            url("https://dav.example.test", None)
        );
        assert_eq!(
            url("https://dav.example.test/dav/?x=1", None),
            "https://dav.example.test/dav?x=1"
        );
        assert_ne!(
            url("https://dav.example.test/dav/", None),
            url("https://dav.example.test/dav2", None)
        );
        assert_ne!(
            url("https://dav.example.test/dav/", None),
            url("https://dav.example.test/", None)
        );
        assert_ne!(
            url("https://dav.example.test:8443/dav/", None),
            url("https://dav.example.test/dav", None)
        );
        for (saved, connect) in [
            (
                "https://dav.example.test/dav",
                "https://dav.example.test/dav/",
            ),
            (
                "https://dav.example.test/dav/",
                "https://dav.example.test/dav",
            ),
        ] {
            let profile = candidate(serde_json::json!({ "host": saved, FIELD: "present" }));
            let endpoint = |host: &str, username: &str| users::SettleEndpoint {
                anonymous: false,
                host: Some(host.to_string()),
                port: None,
                scheme: None,
                username: Some(username.to_string()),
            };
            assert!(
                endpoint(connect, "a@b.c").describes(&profile),
                "{saved} {connect}"
            );
            assert!(
                !endpoint(connect, "b@c.d").describes(&profile),
                "{saved} {connect}"
            );
            assert!(
                !endpoint("https://dav.example.test/other/", "a@b.c").describes(&profile),
                "{saved}"
            );
            let edited = candidate(serde_json::json!({ "host": connect, FIELD: "present" }));
            assert_eq!(
                endpoint_of(&edited),
                endpoint_of(&profile),
                "{saved} {connect}"
            );
        }
    }

    /// The default port of the resolved scheme is not spelled out: the
    /// spellings of one endpoint compare equal, a non-default port stays
    /// distinct (review on #1712).
    #[test]
    fn the_default_port_is_not_part_of_the_endpoint() {
        let url = |host: &str, port: Option<u64>, scheme: Option<&str>| {
            endpoint_url(Some(host), port, scheme).unwrap()
        };
        // `https://host/dav`, `https://host:443/dav` and a bare `host/dav`
        // on port 443 with https are one endpoint.
        assert_eq!(
            url("https://dav.example.test/dav", None, None),
            "https://dav.example.test/dav"
        );
        assert_eq!(
            url("https://dav.example.test:443/dav", None, None),
            "https://dav.example.test/dav"
        );
        assert_eq!(
            url("dav.example.test/dav", Some(443), Some("https")),
            "https://dav.example.test/dav"
        );
        assert_eq!(
            url("dav.example.test/dav", None, None),
            "https://dav.example.test/dav"
        );
        // The port spelled inside a schemeless host folds the same way.
        assert_eq!(
            url("dav.example.test:443/dav", Some(443), Some("https")),
            "https://dav.example.test/dav"
        );
        // http's default is 80, not 443.
        assert_eq!(
            url("http://dav.example.test:80/dav", None, None),
            "http://dav.example.test/dav"
        );
        assert_eq!(
            url("dav.example.test/dav", Some(80), Some("http")),
            "http://dav.example.test/dav"
        );
        // A non-default port is another endpoint, spelled or bare.
        assert_eq!(
            url("https://dav.example.test:8443/dav", None, None),
            "https://dav.example.test:8443/dav"
        );
        assert_eq!(
            url("dav.example.test/dav", Some(8443), Some("https")),
            "https://dav.example.test:8443/dav"
        );
        assert_ne!(
            url("dav.example.test/dav", Some(8443), Some("https")),
            url("https://dav.example.test/dav", None, None)
        );
        // A port that is not the scheme's default stays spelled out.
        assert_eq!(
            url("http://dav.example.test:443/dav", None, None),
            "http://dav.example.test:443/dav"
        );
        assert_eq!(
            url("dav.example.test/dav", Some(443), Some("http")),
            "http://dav.example.test:443/dav"
        );
    }

    /// A schemeless server field containing a backslash is kept whole by
    /// `WebDavConfig::opened_url` (its schemeless branch cuts the authority
    /// only at `/`, `?` or `#`): `endpoint_url` spells the same endpoint URL,
    /// and a `\` after a written scheme still ends the authority.
    #[test]
    fn a_schemeless_backslash_field_matches_the_webdav_url_builder() {
        for (host, port, expected) in [
            (
                "files.example\\dav",
                Some(8443u16),
                "https://files.example\\dav:8443",
            ),
            (
                "files.example\\dav",
                Some(443),
                "https://files.example\\dav",
            ),
            ("files.example\\dav", None, "https://files.example\\dav"),
            (
                "files.example:8443\\dav",
                Some(8443),
                "https://files.example:8443\\dav:8443",
            ),
        ] {
            let cfg = ProviderConfig {
                name: "t".into(),
                provider_type: crate::providers::ProviderType::WebDav,
                host: host.to_string(),
                port,
                username: Some("alice".into()),
                password: None,
                initial_path: None,
                extra: std::collections::HashMap::new(),
            };
            let mut profile_with_port = serde_json::json!({
                "protocol": "webdav", "host": host, "username": "alice",
            });
            if let Some(p) = port {
                profile_with_port["port"] = serde_json::json!(p);
            }
            assert_eq!(
                endpoint_url(Some(host), port.map(u64::from), None).as_deref(),
                Some(expected),
                "endpoint_url {host} on {port:?}"
            );
            assert_eq!(
                crate::providers::WebDavConfig::opened_url(&cfg)
                    .ok()
                    .as_deref(),
                Some(expected),
                "opened_url {host} on {port:?}"
            );
            assert_eq!(
                endpoint_of(&profile_with_port).0.as_deref(),
                Some(expected),
                "endpoint_of {host} on {port:?}"
            );
        }
        // A backslash after a scheme is a path separator.
        assert_eq!(
            endpoint_url(Some("https://files.example\\DAV"), Some(8443), None).as_deref(),
            Some("https://files.example:8443\\DAV")
        );
    }

    /// An edit that moves a profile to another server URL or user drops the
    /// answer it carried, an edit of anything else keeps it, and an import's
    /// own different answer for the new endpoint stays.
    #[test]
    fn an_endpoint_edit_forgets_the_answer_about_the_old_endpoint() {
        let before = vec![serde_json::json!({
            "id": "srv", "host": "https://files.example.test/one/dav",
            "username": "a@b.c", "name": "Dav", FIELD: "present",
        })];
        let edit = |host: &str, username: &str, answer: Option<&str>| {
            let mut p = serde_json::json!({
                "id": "srv", "host": host, "username": username, "name": "Renamed",
            });
            if let Some(a) = answer {
                p[FIELD] = serde_json::json!(a);
            }
            let mut list = vec![p];
            forget_moved_answers(&before, &mut list);
            list.remove(0)
        };
        let one = "https://files.example.test/one/dav";
        let two = "https://files.example.test/two/dav";
        assert!(edit(two, "a@b.c", Some("present")).get(FIELD).is_none());
        assert!(edit(one, "x@y.z", Some("present")).get(FIELD).is_none());
        assert_eq!(edit(one, "a@b.c", Some("present"))[FIELD], "present");
        assert_eq!(edit(two, "a@b.c", Some("absent"))[FIELD], "absent");
        // A server URL with a scheme and no port in its authority takes the
        // port field: a custom port edit moves the endpoint and drops the
        // answer, while the default 443 keeps it.
        let mut port_field = vec![serde_json::json!({
            "id": "srv", "host": one, "port": 8443, "username": "a@b.c", FIELD: "present",
        })];
        forget_moved_answers(&before, &mut port_field);
        assert!(port_field[0].get(FIELD).is_none());
        let mut default_port_field = vec![serde_json::json!({
            "id": "srv", "host": one, "port": 443, "username": "a@b.c", FIELD: "present",
        })];
        forget_moved_answers(&before, &mut default_port_field);
        assert_eq!(default_port_field[0][FIELD], "present");
        // Without a scheme the port field chooses the service: a port-only
        // edit names another one, and no port is the default 443.
        let bare = |port: Option<u64>| {
            let mut p = serde_json::json!({
                "id": "srv", "host": "files.example.test/one/dav", "username": "a@b.c",
                FIELD: "present",
            });
            if let Some(port) = port {
                p["port"] = serde_json::json!(port);
            }
            p
        };
        let mut moved_port = vec![bare(Some(8443))];
        forget_moved_answers(&[bare(None)], &mut moved_port);
        assert!(moved_port[0].get(FIELD).is_none());
        let mut default_port = vec![bare(Some(443))];
        forget_moved_answers(&[bare(None)], &mut default_port);
        assert_eq!(default_port[0][FIELD], "present");
        // The WebDAV scheme of a bare host chooses the service too: a
        // scheme-only edit names another one (review on #1712), and an
        // explicit https on 443 is the default it already had.
        let with_scheme = |scheme: &str| {
            let mut p = bare(None);
            p["options"] = serde_json::json!({ "webdavScheme": scheme });
            p
        };
        let mut to_http = vec![with_scheme("http")];
        forget_moved_answers(&[bare(None)], &mut to_http);
        assert!(to_http[0].get(FIELD).is_none());
        let mut to_https = vec![with_scheme("https")];
        forget_moved_answers(&[bare(None)], &mut to_https);
        assert_eq!(to_https[0][FIELD], "present");
        // The case of the scheme and the host name is not another endpoint
        // (an import that respells it is the same target), the path's is.
        let mut respelled = vec![serde_json::json!({
            "id": "srv", "host": "HTTPS://Files.Example.TEST/one/dav",
            "username": "a@b.c", FIELD: "present",
        })];
        forget_moved_answers(&before, &mut respelled);
        assert_eq!(respelled[0][FIELD], "present");
        let mut path_case = vec![serde_json::json!({
            "id": "srv", "host": "https://files.example.test/ONE/dav",
            "username": "a@b.c", FIELD: "present",
        })];
        forget_moved_answers(&before, &mut path_case);
        assert!(path_case[0].get(FIELD).is_none());
        // A new profile, absent from the previous list, keeps what it has.
        let mut fresh = vec![serde_json::json!({"id": "new", "host": two, FIELD: "present"})];
        forget_moved_answers(&before, &mut fresh);
        assert_eq!(fresh[0][FIELD], "present");
    }

    /// A port written inside the host is not appended a second time: a
    /// profile can keep the port both in `host` (`dav...:8443/dav`) and in
    /// `port`, and the connection parses the host with `parse_server_field`
    /// (`cloud_provider_factory::profile_creds`), so the stored answer
    /// still matches the endpoint the connection opens. A real port
    /// override still names another endpoint and drops the answer.
    /// The endpoint spelling is shared with the GUI (`endpointUrl` in
    /// src/utils/legacyStartFolder.ts): both read one case table, so a full
    /// URL keeps its own port on both sides and `https://host:8443` and
    /// `https://host:9443` stay two endpoints (review on #1712, 4899232709).
    #[test]
    fn the_endpoint_spelling_matches_the_shared_case_table() {
        let table: Value =
            serde_json::from_str(include_str!("../../src/shared/endpoint-cases.json")).unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(cases.len() > 10);
        for case in cases {
            let mut profile = serde_json::json!({
                "host": case["server"],
                "port": case["port"],
                "username": "a@b.c",
            });
            if let Some(scheme) = case.get("scheme") {
                profile["options"] = serde_json::json!({ "webdavScheme": scheme });
            }
            assert_eq!(
                endpoint_of(&profile).0.as_deref(),
                case["url"].as_str(),
                "{case}"
            );
        }
    }

    /// A full server URL keeps its port and its query through the write
    /// (review on #1712): an edit of the explicit port, or of a port-like
    /// tail in the query, names another endpoint and drops the answer; the
    /// unchanged URL keeps it.
    #[test]
    fn a_full_url_edit_of_its_port_or_query_drops_the_answer() {
        for (before, after) in [
            (
                "https://dav.example.test:8443",
                "https://dav.example.test:9443",
            ),
            (
                "https://dav.example.test/dav?view=team:8443",
                "https://dav.example.test/dav?view=team",
            ),
        ] {
            let saved = |host: &str| {
                candidate(serde_json::json!({ "host": host, "port": 443, FIELD: "present" }))
            };
            let profile = saved(before);
            let mut kept = vec![saved(before)];
            forget_moved_answers(std::slice::from_ref(&profile), &mut kept);
            assert_eq!(kept[0][FIELD], "present", "{before} unchanged");
            let mut moved = vec![saved(after)];
            forget_moved_answers(std::slice::from_ref(&profile), &mut moved);
            assert!(
                moved[0].get(FIELD).is_none(),
                "{before} -> {after}: {}",
                moved[0]
            );
        }
    }

    #[test]
    fn a_port_written_in_the_host_is_one_endpoint() {
        let profile = candidate(serde_json::json!({
            "host": "dav.jianguoyun.com:8443/dav",
            "port": 8443,
            "options": { "webdavScheme": "https" },
            FIELD: "present",
        }));
        assert_eq!(
            endpoint_of(&profile).0.as_deref(),
            Some("https://dav.jianguoyun.com:8443/dav")
        );
        // The connection: `parse_server_field` strips the embedded port, and
        // the port field is not embedded because the host carries a `:`.
        let config = |port: u16| ProviderConfig {
            name: "dav".into(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: "dav.jianguoyun.com/dav".into(),
            port: Some(port),
            username: Some("a@b.c".into()),
            password: None,
            initial_path: Some("/".into()),
            extra: [("tls_mode".to_string(), "https".to_string())]
                .into_iter()
                .collect(),
        };
        assert!(answers_for_config(&profile, &config(8443)));
        assert!(!answers_for_config(&profile, &config(9443)));
        // Through the write: a real port override drops the answer, the same
        // port in both spellings keeps it.
        let mut kept = vec![profile.clone()];
        forget_moved_answers(std::slice::from_ref(&profile), &mut kept);
        assert_eq!(kept[0][FIELD], "present");
        let mut moved = vec![candidate(serde_json::json!({
            "host": "dav.jianguoyun.com:9443/dav", "port": 9443,
            "options": { "webdavScheme": "https" }, FIELD: "present",
        }))];
        forget_moved_answers(std::slice::from_ref(&profile), &mut moved);
        assert!(moved[0].get(FIELD).is_none(), "{}", moved[0]);
    }

    /// A saved host without scheme on a non-default port already opens
    /// HTTPS (the WebDAV provider resolves `auto` to `https` for a public
    /// host), so an explicit `https` is the same endpoint and keeps the
    /// answer; an override that really changes the scheme drops it.
    #[test]
    fn an_inferred_https_endpoint_is_not_another_endpoint_under_explicit_https() {
        let profile = candidate(serde_json::json!({
            "host": "dav.example.org/dav", "port": 8443, FIELD: "present",
        }));
        let config = |tls_mode: Option<&str>| {
            let mut extra = std::collections::HashMap::new();
            if let Some(mode) = tls_mode {
                extra.insert("tls_mode".to_string(), mode.to_string());
            }
            ProviderConfig {
                name: "dav".into(),
                provider_type: crate::providers::ProviderType::WebDav,
                host: "dav.example.org/dav".into(),
                port: Some(8443),
                username: Some("a@b.c".into()),
                password: None,
                initial_path: Some("/".into()),
                extra,
            }
        };
        assert_eq!(
            endpoint_of(&profile).0.as_deref(),
            Some("https://dav.example.org:8443/dav")
        );
        // Inferred (no tls_mode) and explicit https are one endpoint.
        assert!(answers_for_config(&profile, &config(None)));
        assert!(answers_for_config(&profile, &config(Some("https"))));
        assert!(forget_foreign_answer(&config(None), &mut profile.clone()).is_none());
        assert!(forget_foreign_answer(&config(Some("https")), &mut profile.clone()).is_none());
        // An override that really changes the scheme drops the answer.
        assert!(!answers_for_config(&profile, &config(Some("http"))));
        let mut read = profile.clone();
        let foreign =
            forget_foreign_answer(&config(Some("http")), &mut read).expect("another scheme");
        assert!(foreign.ignored_foreign_answer);
        assert!(read.get(FIELD).is_none());
        // A local host resolves `auto` to http the same way the provider
        // does, and the comparison follows it.
        let local = candidate(serde_json::json!({
            "host": "127.0.0.1:1900/dav", "port": 1900, FIELD: "present",
        }));
        assert_eq!(
            endpoint_of(&local).0.as_deref(),
            Some("http://127.0.0.1:1900/dav")
        );
        let local_config = ProviderConfig {
            name: "dav".into(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: "127.0.0.1/dav".into(),
            port: Some(1900),
            username: Some("a@b.c".into()),
            password: None,
            initial_path: Some("/".into()),
            extra: std::collections::HashMap::new(),
        };
        assert!(answers_for_config(&local, &local_config));
        let mut read = local.clone();
        assert!(forget_foreign_answer(&local_config, &mut read).is_none());
    }

    #[test]
    fn keeps_written_start_reads_the_field() {
        assert!(!keeps_written_start(&candidate(serde_json::json!({}))));
        assert!(keeps_written_start(&candidate(serde_json::json!({
            FIELD: "present"
        }))));
        assert!(!keeps_written_start(&candidate(serde_json::json!({
            FIELD: "absent"
        }))));
        // An encrypted folder bound keeps the folder whatever the field says.
        let bound = candidate(serde_json::json!({
            "aeroCryptOverlay": {"enabled": true},
            FIELD: "absent"
        }));
        assert!(keeps_written_start(&bound));
    }

    #[test]
    fn needs_probe_matches_only_the_old_preset_shape() {
        assert!(needs_probe(&candidate(serde_json::json!({}))));
        // Whatever the field says, the probe runs again next connect.
        assert!(needs_probe(&candidate(
            serde_json::json!({ FIELD: "present" })
        )));
        assert!(needs_probe(&candidate(
            serde_json::json!({ FIELD: "absent" })
        )));
        // A subfolder of /dav, a bound overlay, a host without /dav and
        // another provider never probe.
        assert!(!needs_probe(&candidate(serde_json::json!({
            "initialPath": "/dav/projects"
        }))));
        assert!(!needs_probe(&candidate(serde_json::json!({
            "aeroCryptOverlay": {"enabled": true}
        }))));
        assert!(!needs_probe(&candidate(serde_json::json!({
            "host": "https://dav.jianguoyun.com"
        }))));
        assert!(!needs_probe(&candidate(serde_json::json!({
            "providerId": "webdav"
        }))));
        // The probe is a WebDAV `stat`: another protocol carrying the
        // Jianguoyun provider id (an edited `.aeroftp` import) never probes.
        assert!(!needs_probe(&candidate(serde_json::json!({
            "protocol": "sftp"
        }))));
        assert!(!needs_probe(&candidate(serde_json::json!({
            "protocol": ""
        }))));
    }

    #[tokio::test]
    async fn probe_returns_only_certain_answers() {
        // A directory is "present"; a regular file of the same name and a
        // NotFound are both a certain "absent".
        let mut dir = ProbeProvider::scripted(StatScript::Dir);
        assert_eq!(probe(&mut dir).await, Some(true));
        let mut file = ProbeProvider::scripted(StatScript::File);
        assert_eq!(probe(&mut file).await, Some(false));
        let mut missing = ProbeProvider::scripted(StatScript::Missing);
        assert_eq!(probe(&mut missing).await, Some(false));
        // A failed `resourcetype` propstat says nothing about the type.
        for stat in [
            StatScript::TypeUnread,
            StatScript::DirTypeUnread,
            StatScript::ConnectFails,
            StatScript::AuthFails,
            StatScript::ServerFails,
            StatScript::TimesOut,
        ] {
            let mut provider = ProbeProvider::scripted(stat);
            assert_eq!(probe(&mut provider).await, None);
        }
    }

    /// A `stat` that outlives the deadline is an unknown answer: `settle`
    /// returns None and writes nothing, so the stored value stays as it was.
    #[tokio::test(start_paused = true)]
    async fn settle_gives_up_when_the_probe_outlives_the_deadline() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::settle_gives_up_when_the_probe_outlives_the_deadline",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav deadline fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav deadline fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let mut provider = ProbeProvider::scripted(StatScript::Stalls);
        let mut profile = profile;
        assert_eq!(
            settle_on(&mut provider, &store, None, &mut profile)
                .await
                .answer,
            None
        );
        assert_eq!(profile[FIELD], Value::from("present"));
        let raw = store.get("config_server_profiles").unwrap();
        let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(profiles[0][FIELD], Value::from("present"));
        CredentialStore::clear_cache();
    }

    /// Escape during the answer's write, on the real settle and record path:
    /// another writer holds the profile-list lock, `stat` has answered and
    /// the write found the lock held and waits for it
    /// (`users::PROFILE_LIST_LOCK_BLOCKED` says so), and the
    /// GUI's settle wait (`settle_detached`) ends at the cancel instead of at
    /// the lock. Once the lock is free the certain answer still lands, in the
    /// background (review on #1712). The queued write waits up to
    /// [`QUEUED_LOCK_WAIT`], so a cancel that waited for it would take that.
    #[test]
    fn escape_during_the_answers_lock_wait_ends_the_settle_and_the_write_still_lands() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::escape_during_the_answers_lock_wait_ends_the_settle_and_the_write_still_lands",
        ) {
            return;
        }
        QUEUED_WRITE_IN_TEST.store(true, std::sync::atomic::Ordering::SeqCst);
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav lock fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav lock fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        // No account: the legacy list is the only list (`record` with no
        // captured account writes the legacy owner's list once one exists).
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let registry = crate::provider_commands::ConnectionCancelRegistry::default();
            // Another writer holds the list: the answer's write must wait.
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            // Told when the answer's write finds the lock held and starts to
            // wait. `record` runs only after `stat` answered, so this one
            // signal says both.
            let (blocked_tx, blocked_rx) = tokio::sync::oneshot::channel();
            *users::PROFILE_LIST_LOCK_BLOCKED.lock().unwrap() = Some(Box::new(move || {
                let _ = blocked_tx.send(());
            }));
            let (wrote_tx, wrote_rx) = tokio::sync::oneshot::channel();
            let mut provider = ProbeProvider::scripted(StatScript::Missing);
            let settle_store = CredentialStore::from_cache().unwrap();
            let mut settled = profile.clone();
            let detached = crate::user_partitions::settle_detached(
                &registry,
                Some("dav-token"),
                crate::user_partitions::SETTLE_WAIT,
                async move {
                    let answer = settle_on(&mut provider, &settle_store, None, &mut settled)
                        .await
                        .answer;
                    let _ = wrote_tx.send(answer);
                    Ok(answer)
                },
            );
            let cancel = async {
                // `stat` answered and the write is blocked on the held lock.
                tokio::time::timeout(Duration::from_secs(5), blocked_rx)
                    .await
                    .expect("the answer's write never blocked on the held lock")
                    .unwrap();
                registry.cancel("dav-token");
                std::time::Instant::now()
            };
            let (outcome, cancelled_at) = tokio::join!(detached, cancel);
            assert_eq!(
                outcome,
                Err(crate::provider_commands::CONNECT_CANCELLED.to_string())
            );
            assert!(
                cancelled_at.elapsed() < QUEUED_LOCK_WAIT / 2,
                "the cancel waited for the write: {:?}",
                cancelled_at.elapsed()
            );
            // The cancel came back while the lock is still held: the queued
            // write has not landed yet.
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            assert_eq!(profiles[0][FIELD], "present", "landed under the held lock");
            // The other writer finishes; the certain answer still lands.
            drop(held);
            let wrote = tokio::time::timeout(Duration::from_secs(5), wrote_rx)
                .await
                .expect("the answer's write never finished after the lock was free");
            // Cancelled while the lock was held, the write had not landed.
            // The detached settle then reports a certain answer of either
            // order (review on #1712, M07): the stored "present" when its
            // winner read ran before the queued write committed, the
            // "absent" that write saved when it ran after. Never none.
            let answer = wrote.unwrap();
            assert!(
                matches!(answer, Some(true) | Some(false)),
                "the detached settle gave no certain answer: {answer:?}"
            );
            // The write goes on on its own thread past the settle's wait
            // (`RECORD_WAIT`) and lands once the lock is free.
            let landed = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let raw = store.get("config_server_profiles").unwrap();
                    let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                    if profiles[0][FIELD] == "absent" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert!(landed.is_ok(), "the certain answer never landed");
        });
        CredentialStore::clear_cache();
    }

    /// A connection that began with no account (either capture form) read
    /// its profile from the legacy owner's list: its answer lands there, and
    /// the legacy blob,
    /// which mirrors the other account now active, is left as it was
    /// (review on #1712).
    #[test]
    fn a_legacy_only_answer_lands_in_the_legacy_owners_list() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_legacy_only_answer_lands_in_the_legacy_owners_list",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav owner fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav owner fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let mut conn = users::open_or_init_cli().unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        let owner = users::get_active_user(&conn)
            .unwrap()
            .expect("first account");
        let second = users::create_user(&mut conn, &root_key, "Second", None, None, None).unwrap();
        assert_eq!(
            users::nonprofile_secret_owner_unpersisted(&conn).unwrap(),
            Some(owner.id)
        );
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        users::cli_replace_server_profiles_for_user(
            &store,
            owner.id,
            std::slice::from_ref(&profile),
        )
        .unwrap();
        users::cli_replace_server_profiles_for_user(
            &store,
            second.id,
            std::slice::from_ref(&profile),
        )
        .unwrap();
        users::set_active_user(&conn, second.id).unwrap();
        let mirror = serde_json::to_string(&vec![profile.clone()]).unwrap();
        store.store("config_server_profiles", &mirror).unwrap();

        assert_eq!(
            record(&store, Some(users::LEGACY_ONLY_ACCOUNT), &profile, false),
            Ok(Recorded::Written)
        );

        let owners = users::cli_list_server_profiles_for_user(&store, owner.id).unwrap();
        assert_eq!(owners[0][FIELD], Value::from("absent"));
        // A capture of no account at all (`None`, the MCP factory before any
        // account existed) lands in the same list once accounts exist.
        assert_eq!(
            record(&store, None, &owners[0], true),
            Ok(Recorded::Written)
        );
        let owners = users::cli_list_server_profiles_for_user(&store, owner.id).unwrap();
        assert_eq!(owners[0][FIELD], Value::from("present"));
        let seconds = users::cli_list_server_profiles_for_user(&store, second.id).unwrap();
        assert_eq!(seconds[0][FIELD], Value::from("present"));
        assert_eq!(store.get("config_server_profiles").unwrap(), mirror);
        CredentialStore::clear_cache();
    }

    /// The connection and the `stat` share one budget: a connect that takes
    /// 9 of its 10 seconds leaves a stalled `stat` one second, so the real
    /// connection starts 10 seconds after the probe began, not 19. A prompt
    /// answer after the same slow connect still counts.
    #[tokio::test(start_paused = true)]
    async fn the_probe_connect_and_stat_share_one_deadline() {
        let slow = |stat| {
            let mut provider = ProbeProvider::scripted(stat);
            provider.connect_takes = PROBE_DEADLINE - Duration::from_secs(1);
            provider
        };
        let started = tokio::time::Instant::now();
        assert_eq!(discover(&mut slow(StatScript::Stalls)).await, None);
        assert_eq!(started.elapsed(), PROBE_DEADLINE);
        assert_eq!(discover(&mut slow(StatScript::Dir)).await, Some(true));
    }

    /// The stored answers are ordered by the counter the probe read with its
    /// profile, never by a clock: of two probes that read the same profile,
    /// the one that records first stays and the other, whatever it saw and
    /// however late it finishes, is not written; a probe that reads the
    /// profile after a record wins over it. A writer that sends an older or
    /// no counter (a GUI list read earlier) never moves it back, and one that
    /// changes the answer moves it on, so a probe that read before that
    /// write does not overwrite it either.
    #[test]
    fn an_answer_recorded_after_the_probe_read_is_never_overwritten() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::an_answer_recorded_after_the_probe_read_is_never_overwritten",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav order fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav order fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        // No account: the legacy list is the only list.
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let stored = || {
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            profiles[0].clone()
        };
        let answer = |p: &Value| (p[FIELD].clone(), p[GENERATION].clone());
        // Two probes read the same profile. The one that records first (the
        // folder is gone) stays; the other finishes late with the "present"
        // it saw earlier and is not written: the stored answer won.
        assert_eq!(record(&store, None, &profile, false), Ok(Recorded::Written));
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(1)));
        assert_eq!(
            record(&store, None, &profile, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(1)));
        // A probe that read the profile after that record wins over it.
        let read_later = stored();
        assert_eq!(
            record(&store, None, &read_later, true),
            Ok(Recorded::Written)
        );
        assert_eq!(answer(&stored()), (Value::from("present"), Value::from(2)));
        // A writer that sends an older counter, or none, with the same
        // answer leaves it where it is.
        let before = vec![stored()];
        for sent in [Some(1), None] {
            let mut written = vec![stored()];
            match sent {
                Some(n) => written[0][GENERATION] = Value::from(n),
                None => {
                    written[0].as_object_mut().unwrap().remove(GENERATION);
                }
            }
            forget_moved_answers(&before, &mut written);
            assert_eq!(
                answer(&written[0]),
                (Value::from("present"), Value::from(2))
            );
        }
        // One that changes the answer moves it on: a probe that read before
        // that write is not written over it.
        let mut changed = vec![stored()];
        changed[0][FIELD] = Value::from("absent");
        changed[0].as_object_mut().unwrap().remove(GENERATION);
        forget_moved_answers(&before, &mut changed);
        assert_eq!(answer(&changed[0]), (Value::from("absent"), Value::from(3)));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&changed).unwrap(),
            )
            .unwrap();
        assert_eq!(
            record(&store, None, &read_later, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        // A probe that confirms the stored answer moves the counter on too:
        // two probes read "absent"; the first sees it again and records it,
        // the second finishes late with the "present" it saw before that, and
        // the newer confirmation stays.
        let confirmed = stored();
        assert_eq!(
            record(&store, None, &confirmed, false),
            Ok(Recorded::Written)
        );
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(4)));
        assert_eq!(
            record(&store, None, &confirmed, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        assert_eq!(answer(&stored()), (Value::from("absent"), Value::from(4)));
        CredentialStore::clear_cache();
    }

    /// A prompt, certain answer while another writer holds the profile list:
    /// the connect (the CLI's and the MCP pool's foreground settle) waits for
    /// the write at most [`RECORD_WAIT`], goes on with the stored answer
    /// marked unsaved (the uncommitted one is not applied while the order is
    /// unestablished), and the write lands once the list is free
    /// (review on #1712).
    #[test]
    fn a_held_profile_list_delays_the_connect_at_most_the_record_wait() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_held_profile_list_delays_the_connect_at_most_the_record_wait",
        ) {
            return;
        }
        QUEUED_WRITE_IN_TEST.store(true, std::sync::atomic::Ordering::SeqCst);
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav wait fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav wait fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({ FIELD: "present" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Missing);
            let mut mine = profile.clone();
            let started = std::time::Instant::now();
            let settled = settle_on(&mut provider, &store, None, &mut mine).await;
            let waited = started.elapsed();
            // The queued write waits up to `QUEUED_LOCK_WAIT`; the connect
            // waited the record wait only.
            assert!(
                waited >= RECORD_WAIT && waited < QUEUED_LOCK_WAIT / 2,
                "{waited:?}"
            );
            // No generation moved while the write waited, so the order is
            // not established: the connect opens with the stored answer,
            // not the uncommitted one (review on #1712).
            assert_eq!(settled.answer, Some(true));
            assert_eq!(mine[FIELD], Value::from("present"));
            assert!(settled.unsaved.is_some(), "{settled:?}");
            drop(held);
            let landed = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let raw = store.get("config_server_profiles").unwrap();
                    let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                    if profiles[0][FIELD] == "absent" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert!(landed.is_ok(), "the certain answer never landed");
        });
        CredentialStore::clear_cache();
    }

    /// The deferred write is bound to the vault generation it was reopened
    /// under (review on #1712): with the profile list held past
    /// [`RECORD_WAIT`], releasing it while the vault stays open still saves
    /// the answer; locking the vault first makes the queued write fail and
    /// the profile keeps its stored answer.
    #[test]
    fn a_deferred_write_is_refused_once_the_vault_locked() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_deferred_write_is_refused_once_the_vault_locked",
        ) {
            return;
        }
        QUEUED_WRITE_IN_TEST.store(true, std::sync::atomic::Ordering::SeqCst);
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav generation fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav generation fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let stored_field = |store: &CredentialStore| {
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            profiles[0].get(FIELD).cloned().unwrap_or(Value::Null)
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // The list lock frees while the vault stays open: the certain
            // answer still lands.
            let profile = candidate(serde_json::json!({ FIELD: "present" }));
            store
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![profile.clone()]).unwrap(),
                )
                .unwrap();
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Missing);
            let mut mine = profile.clone();
            let settled = settle_on(&mut provider, &store, None, &mut mine).await;
            assert!(settled.unsaved.is_some(), "{settled:?}");
            // The order was not established: the stored "present" answer is
            // kept, the uncommitted "absent" is not applied.
            assert_eq!(settled.answer, Some(true));
            assert_eq!(mine[FIELD], Value::from("present"));
            drop(held);
            let landed = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if stored_field(&store) == "absent" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert!(
                landed.is_ok(),
                "the answer never landed with the vault open"
            );

            // The vault is locked while the list lock is still held: the
            // queued write is refused and the profile keeps "present".
            let profile = candidate(serde_json::json!({ FIELD: "present" }));
            store
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![profile.clone()]).unwrap(),
                )
                .unwrap();
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Missing);
            let mut mine = profile.clone();
            // The write store `reopen`s inside `settle_on` and captures the
            // vault generation while the vault is still open.
            let settled = settle_on(&mut provider, &store, None, &mut mine).await;
            assert!(settled.unsaved.is_some(), "{settled:?}");
            assert_eq!(settled.answer, Some(true));
            assert_eq!(mine[FIELD], Value::from("present"));
            // Locking the vault while the write still waits on the list
            // lock invalidates the generation the deferred write captured.
            CredentialStore::clear_cache();
            drop(held);
        });
        // Dropping the runtime joins the outstanding blocking write, so an
        // assertion cannot pass just because the worker has not run yet.
        drop(rt);
        assert_eq!(stored_field(&store), "present");
        CredentialStore::clear_cache();
    }

    /// A probe whose answer lost to one recorded after it read its profile
    /// opens with the winning answer, not its own (review on #1712): the
    /// approval check and the start folder read the stored answer.
    #[tokio::test]
    async fn a_probe_that_lost_opens_with_the_winning_answer() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_probe_that_lost_opens_with_the_winning_answer",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav winner fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav winner fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({}));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        // Another connection records "present" while this probe (which read
        // the profile before it) still runs and then sees no folder.
        assert_eq!(record(&store, None, &profile, true), Ok(Recorded::Written));
        let mut mine = profile.clone();
        let mut provider = ProbeProvider::scripted(StatScript::Missing);
        let settled = settle_on(&mut provider, &store, None, &mut mine).await;
        assert_eq!(settled.answer, Some(true));
        assert_eq!(mine[FIELD], Value::from("present"));
        assert!(!settled.moved && settled.unsaved.is_none());
        CredentialStore::clear_cache();
    }

    /// A probe whose write is still queued past [`RECORD_WAIT`] does not
    /// open with its uncommitted answer (review on #1712): the bounded
    /// generation check finds the answer recorded first and the connect
    /// opens with it; when no winner can be established the profile keeps
    /// the answer it was read with. The write that lands before the
    /// deadline is pinned by `a_probe_that_lost_opens_with_the_winning_answer`.
    #[test]
    fn a_late_probe_write_opens_with_the_winning_or_stored_answer() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_late_probe_write_opens_with_the_winning_or_stored_answer",
        ) {
            return;
        }
        QUEUED_WRITE_IN_TEST.store(true, std::sync::atomic::Ordering::SeqCst);
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav late fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav late fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let stored_field = |store: &CredentialStore| {
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            profiles[0].get(FIELD).cloned().unwrap_or(Value::Null)
        };
        let runtime = || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
        };
        let rt = runtime();
        rt.block_on(async {
            // Probe B records "absent" first; probe A read the profile
            // before that write, saw "present", and its write is held past
            // RECORD_WAIT on the list lock. The generation check finds the
            // winner: A opens with "absent".
            let profile = candidate(serde_json::json!({}));
            store
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![profile.clone()]).unwrap(),
                )
                .unwrap();
            assert_eq!(record(&store, None, &profile, false), Ok(Recorded::Written));
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Dir);
            let mut mine = profile.clone();
            let settled = settle_on(&mut provider, &store, None, &mut mine).await;
            assert!(settled.unsaved.is_some(), "{settled:?}");
            assert_eq!(settled.answer, Some(false));
            assert_eq!(mine[FIELD], Value::from("absent"));
            drop(held);
        });
        // A's queued write ends as Superseded; the stored answer stays.
        // Dropping the runtime joins that write, so it cannot reach the
        // profile laid down next either.
        drop(rt);
        assert_eq!(stored_field(&store), Value::from("absent"));

        let rt = runtime();
        rt.block_on(async {
            // No winner: the stored generation never moved, so the order
            // is not established and A's uncommitted "present" is not
            // applied - the profile keeps the answer it was read with.
            let profile = candidate(serde_json::json!({}));
            store
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![profile.clone()]).unwrap(),
                )
                .unwrap();
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Dir);
            let mut mine = profile.clone();
            let settled = settle_on(&mut provider, &store, None, &mut mine).await;
            assert!(settled.unsaved.is_some(), "{settled:?}");
            assert_eq!(settled.answer, None);
            assert!(mine.get(FIELD).is_none(), "{mine}");
            assert_eq!(stored_field(&store), Value::Null);
            drop(held);
        });
        CredentialStore::clear_cache();
    }

    /// In an account's list, where every write passes through
    /// [`keep_generations`], a probe that confirms the stored answer moves the
    /// counter on: a probe that read the profile before that confirmation
    /// and saw the opposite is not written over it (review on #1712).
    #[test]
    fn a_confirmed_answer_in_an_account_outranks_an_older_probe() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_confirmed_answer_in_an_account_outranks_an_older_probe",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav confirm fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav confirm fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let conn = users::open_or_init_cli().unwrap();
        let owner = users::get_active_user(&conn)
            .unwrap()
            .expect("first account");
        let profile = candidate(serde_json::json!({}));
        users::cli_replace_server_profiles_for_user(
            &store,
            owner.id,
            std::slice::from_ref(&profile),
        )
        .unwrap();
        let stored = || {
            let profiles = users::mcp_list_server_profiles(&store, Some(owner.id)).unwrap();
            let p = profiles
                .into_iter()
                .find(|p| p["id"] == "srv_probe")
                .unwrap();
            (p[FIELD].clone(), p[GENERATION].clone())
        };
        assert_eq!(
            record(&store, Some(owner.id), &profile, false),
            Ok(Recorded::Written)
        );
        assert_eq!(stored(), (Value::from("absent"), Value::from(1)));
        // Two probes read "absent" at counter 1; the first sees it again.
        let read = users::mcp_list_server_profiles(&store, Some(owner.id))
            .unwrap()
            .into_iter()
            .find(|p| p["id"] == "srv_probe")
            .unwrap();
        assert_eq!(
            record(&store, Some(owner.id), &read, false),
            Ok(Recorded::Written)
        );
        assert_eq!(stored(), (Value::from("absent"), Value::from(2)));
        // The second finishes late with the "present" it saw before.
        assert_eq!(
            record(&store, Some(owner.id), &read, true),
            Ok(Recorded::Superseded(Some(false)))
        );
        assert_eq!(stored(), (Value::from("absent"), Value::from(2)));
        CredentialStore::clear_cache();
    }

    /// M05 (review on #1712): an account profile with an answer and no
    /// counter (an imported or duplicated one). A probe that confirms the
    /// answer moves the counter to 1, so a probe that read the profile
    /// before the confirmation loses with its opposite answer, and the row
    /// really stored keeps the confirmation. An ordinary list write that
    /// sends a counter for the same profile is not trusted with it.
    #[test]
    fn a_first_confirmation_of_a_counterless_answer_outranks_an_older_probe() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_first_confirmation_of_a_counterless_answer_outranks_an_older_probe",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav first fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav first fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let conn = users::open_or_init_cli().unwrap();
        let owner = users::get_active_user(&conn)
            .unwrap()
            .expect("first account");
        let stored = || {
            let profiles = users::mcp_list_server_profiles(&store, Some(owner.id)).unwrap();
            let p = profiles
                .into_iter()
                .find(|p| p["id"] == "srv_probe")
                .unwrap();
            (p[FIELD].clone(), p[GENERATION].clone())
        };
        users::cli_replace_server_profiles_for_user(
            &store,
            owner.id,
            &[candidate(serde_json::json!({ FIELD: "present" }))],
        )
        .unwrap();
        assert_eq!(stored(), (Value::from("present"), Value::Null));
        // Control: a list writer sends a counter with the answer unchanged;
        // the stored profile keeps having none.
        users::cli_update_server_profiles_for_user(&store, owner.id, |profiles| {
            profiles[0][GENERATION] = Value::from(1);
            true
        })
        .unwrap();
        assert_eq!(stored(), (Value::from("present"), Value::Null));
        // Two probes read "present" with no counter; the later one confirms
        // first.
        let read = users::mcp_list_server_profiles(&store, Some(owner.id))
            .unwrap()
            .into_iter()
            .find(|p| p["id"] == "srv_probe")
            .unwrap();
        assert_eq!(
            record(&store, Some(owner.id), &read, true),
            Ok(Recorded::Written)
        );
        assert_eq!(stored(), (Value::from("present"), Value::from(1)));
        // The older probe finishes with the "absent" it saw: it loses.
        assert_eq!(
            record(&store, Some(owner.id), &read, false),
            Ok(Recorded::Superseded(Some(true)))
        );
        assert_eq!(stored(), (Value::from("present"), Value::from(1)));
        CredentialStore::clear_cache();
    }

    /// A list writer's higher counter is not trusted: an import carrying
    /// 1000, or u64::MAX, over a stored 1 leaves the stored counter at 1,
    /// while `record`'s own step still moves it on after that. The
    /// counter's increment saturates instead of overflowing at u64::MAX.
    #[test]
    fn a_list_writer_cannot_raise_the_stored_generation() {
        let before = vec![candidate(
            serde_json::json!({ FIELD: "present", GENERATION: 1 }),
        )];
        for sent in [1000u64, u64::MAX] {
            let mut written = vec![candidate(
                serde_json::json!({ FIELD: "present", GENERATION: sent }),
            )];
            forget_moved_answers(&before, &mut written);
            assert_eq!(written[0][GENERATION], Value::from(1), "sent {sent}");
        }
        // `record`'s own step (RECORDING) still wins after the import: a
        // probe that read the profile at counter 1 records and moves it to 2.
        let mut written = vec![candidate(
            serde_json::json!({ FIELD: "present", GENERATION: 2 }),
        )];
        RECORDING.with(|step| *step.borrow_mut() = Some(("srv_probe".to_string(), 2)));
        forget_moved_answers(&before, &mut written);
        RECORDING.with(|step| step.borrow_mut().take());
        assert_eq!(written[0][GENERATION], Value::from(2));
        // The recorded comparison saturates at u64::MAX instead of
        // overflowing.
        let maxed = vec![candidate(
            serde_json::json!({ FIELD: "present", GENERATION: u64::MAX }),
        )];
        let mut written = vec![candidate(
            serde_json::json!({ FIELD: "absent", GENERATION: u64::MAX }),
        )];
        RECORDING.with(|step| *step.borrow_mut() = Some(("srv_probe".to_string(), u64::MAX)));
        forget_moved_answers(&maxed, &mut written);
        RECORDING.with(|step| step.borrow_mut().take());
        assert_eq!(written[0][FIELD], Value::from("absent"));
        assert_eq!(written[0][GENERATION], Value::from(u64::MAX));
    }

    /// A profile whose stored counter is u64::MAX (a restored backup can
    /// carry it) neither overflows nor lets a probe overwrite its answer:
    /// the counter cannot order one probe's write after another's, so no
    /// write is recorded (review on #1712).
    #[test]
    fn a_record_at_the_max_generation_does_not_overflow() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_record_at_the_max_generation_does_not_overflow",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav max fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav max fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({ FIELD: "present", GENERATION: u64::MAX }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        // Two probes read the same saturated snapshot: neither can order its
        // write after the other, so neither changes the stored answer or
        // reports it written; each opens with the stored answer.
        for _ in 0..2 {
            assert_eq!(
                record(&store, None, &profile, false),
                Ok(Recorded::Superseded(stored_answer(&profile)))
            );
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            assert_eq!(profiles[0][FIELD], Value::from("present"));
            assert_eq!(profiles[0][GENERATION], Value::from(u64::MAX));
        }
        CredentialStore::clear_cache();
    }

    /// I4365 (review on #1712): an old backup's "absent" imported over a
    /// profile that holds "present" keeps "present", so a probe that gives
    /// no answer after the import still opens the real `dav` folder.
    #[tokio::test]
    async fn an_inconclusive_probe_after_an_import_opens_the_current_answer() {
        let current = candidate(serde_json::json!({ FIELD: "present", GENERATION: 2 }));
        let backup = candidate(serde_json::json!({ FIELD: "absent" }));
        let mut merged = crate::profile_import_plan::overwrite_profile(&current, &backup);
        assert_eq!(merged[FIELD], "present");
        let store =
            CredentialStore::from_verified_key(std::path::Path::new("/nonexistent"), &[7; 32]);
        let mut provider = ProbeProvider::scripted(StatScript::ServerFails);
        let settled = settle_on(&mut provider, &store, None, &mut merged).await;
        assert!(settled.probed && settled.answer.is_none(), "{settled:?}");
        assert_eq!(merged[FIELD], "present");
        assert!(keeps_written_start(&merged));
    }

    /// M08 (review on #1712): an answer belongs to the authentication mode
    /// it was recorded in. A write that changes only `options.anonymous`
    /// drops the carried answer, a write that keeps the mode keeps it, and
    /// a connection in the other mode does not read it.
    #[test]
    fn an_answer_is_bound_to_its_authentication_mode() {
        let before =
            candidate(serde_json::json!({ FIELD: "present", "options": { "anonymous": false } }));
        let mut anonymous_edit = vec![candidate(
            serde_json::json!({ FIELD: "present", "options": { "anonymous": true } }),
        )];
        forget_moved_answers(std::slice::from_ref(&before), &mut anonymous_edit);
        assert!(
            anonymous_edit[0].get(FIELD).is_none(),
            "{}",
            anonymous_edit[0]
        );
        let mut same_mode = vec![candidate(serde_json::json!({
            FIELD: "present", "name": "renamed", "options": { "anonymous": false }
        }))];
        forget_moved_answers(std::slice::from_ref(&before), &mut same_mode);
        assert_eq!(same_mode[0][FIELD], "present");
        assert!(!same_target(&before, &anonymous_edit[0]));
        let config = |anonymous: bool| ProviderConfig {
            name: "dav".into(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: "https://dav.jianguoyun.com/dav".into(),
            port: None,
            username: Some("a@b.c".into()),
            password: None,
            initial_path: Some("/".into()),
            extra: [("anonymous".to_string(), anonymous.to_string())]
                .into_iter()
                .collect(),
        };
        let mut read = before.clone();
        assert_eq!(forget_foreign_answer(&config(false), &mut read), None);
        assert_eq!(read[FIELD], "present");
        let foreign = forget_foreign_answer(&config(true), &mut read).expect("another mode");
        assert!(foreign.ignored_foreign_answer);
        assert!(read.get(FIELD).is_none());
    }

    /// M14 (review on #1712): the deferred write is bound to the vault
    /// session the connect's store came from, not to the one open when the
    /// discovery ends. A lock and an unlock with the same key during the
    /// probe refuse the write; an uninterrupted session saves it.
    #[test]
    fn a_same_key_unlock_during_the_probe_refuses_the_deferred_write() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_same_key_unlock_during_the_probe_refuses_the_deferred_write",
        ) {
            return;
        }
        let _guard = users::test_lock();
        const MASTER: &str = "synthetic dav session fixture";
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password(MASTER).unwrap();
        CredentialStore::unlock_with_master(MASTER, None).unwrap();
        let stored_field = || {
            let store = CredentialStore::from_cache().unwrap();
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            profiles[0].get(FIELD).cloned().unwrap_or(Value::Null)
        };
        let lay_down = || {
            CredentialStore::from_cache()
                .unwrap()
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![candidate(
                        serde_json::json!({ FIELD: "present" }),
                    )])
                    .unwrap(),
                )
                .unwrap();
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // Control: the session stays open, the certain answer is saved.
        lay_down();
        let store = CredentialStore::from_cache().unwrap();
        let mut mine = candidate(serde_json::json!({ FIELD: "present" }));
        let settled = rt.block_on(async {
            let mut provider = ProbeProvider::scripted(StatScript::File);
            settle_on(&mut provider, &store, None, &mut mine).await
        });
        assert_eq!(settled.unsaved, None, "{settled:?}");
        assert_eq!(settled.answer, Some(false));
        assert_eq!(stored_field(), "absent");
        // The connect took its store, then the vault locked and opened
        // again with the same key before the discovery ended.
        lay_down();
        let store = CredentialStore::from_cache().unwrap();
        CredentialStore::clear_cache();
        CredentialStore::unlock_with_master(MASTER, None).unwrap();
        let mut mine = candidate(serde_json::json!({ FIELD: "present" }));
        let settled = rt.block_on(async {
            let mut provider = ProbeProvider::scripted(StatScript::File);
            settle_on(&mut provider, &store, None, &mut mine).await
        });
        let unsaved = settled.unsaved.clone().expect("the write was refused");
        assert!(unsaved.contains("deferred write is refused"), "{unsaved}");
        assert_eq!(stored_field(), "present");
        drop(rt);
        CredentialStore::clear_cache();
    }

    /// M06 and M15 (review on #1712): a deferred write to a device-wrapped
    /// account (no passphrase of its own), queued on the profile list lock,
    /// commits only while the vault session it was bound to is open. The
    /// vault lock completes while the write waits; released afterwards,
    /// the write is refused and the stored answer and counter stay as they
    /// were, also when the vault was opened again with the same key. With
    /// the vault open throughout, the queued write lands.
    #[test]
    fn a_queued_account_write_is_refused_once_the_vault_locked() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_queued_account_write_is_refused_once_the_vault_locked",
        ) {
            return;
        }
        QUEUED_WRITE_IN_TEST.store(true, std::sync::atomic::Ordering::SeqCst);
        let _env = crate::test_env::lock();
        let _guard = users::test_lock();
        const MASTER: &str = "synthetic dav account lock fixture";
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password(MASTER).unwrap();
        CredentialStore::unlock_with_master(MASTER, None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        let conn = users::open_or_init_cli().unwrap();
        let owner = users::get_active_user(&conn)
            .unwrap()
            .expect("first account");
        assert!(
            !owner.has_passphrase,
            "the fixture account is device-wrapped"
        );
        let stored = || {
            let store = CredentialStore::from_cache().unwrap();
            let profiles = users::mcp_list_server_profiles(&store, Some(owner.id)).unwrap();
            let p = profiles
                .into_iter()
                .find(|p| p["id"] == "srv_probe")
                .unwrap();
            (p[FIELD].clone(), p[GENERATION].clone())
        };
        // `between` runs once the write is queued on the held lock, before
        // the lock is released; the write's result is returned with the
        // answer and counter stored before it.
        let queued_write = |between: &dyn Fn()| {
            let store = CredentialStore::from_cache().unwrap();
            users::cli_replace_server_profiles_for_user(
                &store,
                owner.id,
                &[candidate(serde_json::json!({ FIELD: "present" }))],
            )
            .unwrap();
            let read = users::mcp_list_server_profiles(&store, Some(owner.id))
                .unwrap()
                .into_iter()
                .find(|p| p["id"] == "srv_probe")
                .unwrap();
            let before = (read[FIELD].clone(), read[GENERATION].clone());
            let held =
                users::ProfileListLock::acquire_for_path(&users::cli_db_path().unwrap()).unwrap();
            let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
            *users::PROFILE_LIST_LOCK_BLOCKED.lock().unwrap() = Some(Box::new(move || {
                let _ = blocked_tx.send(());
            }));
            let write_store = store.reopen();
            let owner_id = owner.id;
            let worker =
                std::thread::spawn(move || record(&write_store, Some(owner_id), &read, false));
            blocked_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the write never queued on the held lock");
            between();
            drop(held);
            (worker.join().unwrap(), before)
        };
        // Control: the vault stays open, the queued write lands.
        let (written, before) = queued_write(&|| {});
        assert_eq!(written, Ok(Recorded::Written));
        assert_eq!(before, (Value::from("present"), Value::Null));
        assert_eq!(stored(), (Value::from("absent"), Value::from(1)));
        // The vault locks while the write is queued; the lock completes.
        let (refused, before) = queued_write(&|| {
            let started = std::time::Instant::now();
            CredentialStore::clear_cache();
            assert!(
                started.elapsed() < QUEUED_LOCK_WAIT / 2,
                "the vault lock waited for the queued write"
            );
        });
        let error = refused.expect_err("the write committed after the vault locked");
        assert!(error.contains("deferred write is refused"), "{error}");
        CredentialStore::unlock_with_master(MASTER, None).unwrap();
        assert_eq!(stored(), before);
        // The vault locks and opens again with the same key: still refused.
        let (refused, before) = queued_write(&|| {
            CredentialStore::clear_cache();
            CredentialStore::unlock_with_master(MASTER, None).unwrap();
        });
        let error = refused.expect_err("the write committed in another session");
        assert!(error.contains("deferred write is refused"), "{error}");
        assert_eq!(stored(), before);
        CredentialStore::clear_cache();
    }

    /// A stored credential that names another user than the profile is not
    /// probed: the connection would log in as that user, and its answer would
    /// be stored on a profile that names another account (review on #1712).
    /// The same profile with a credential for its own user is probed.
    #[tokio::test]
    async fn a_credential_for_another_user_is_not_probed() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_credential_for_another_user_is_not_probed",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav user fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav user fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({ "host": "http://127.0.0.1:9/dav" }));
        let config_as = |user: &str| ProviderConfig {
            name: "dav".into(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: "http://127.0.0.1:9/dav".into(),
            port: Some(9),
            username: Some(user.into()),
            password: Some("pw".into()),
            initial_path: Some("/".into()),
            extra: Default::default(),
        };
        let mut other = profile.clone();
        let settled = settle_before_connect(&config_as("b@c.d"), &store, None, &mut other).await;
        assert_eq!(settled, Settled::default());
        assert_eq!(other, profile);
        for config in [
            config_as("b@c.d"),
            ProviderConfig {
                host: "https://127.0.0.1:9/dav".into(),
                ..config_as("a@b.c")
            },
        ] {
            let mut previously_present = profile.clone();
            apply(&mut previously_present, true);
            let result =
                settle_before_connect(&config, &store, None, &mut previously_present).await;
            assert!(!result.probed);
            assert_eq!(
                crate::profile_loader::profile_start_folder(&previously_present),
                "/"
            );
        }
        // Control: the profile's own user is probed (the closed port gives
        // no answer, so nothing is applied).
        let mut own = profile.clone();
        let settled = settle_before_connect(&config_as("a@b.c"), &store, None, &mut own).await;
        assert!(settled.probed, "{settled:?}");
        assert_eq!(settled.answer, None);
        CredentialStore::clear_cache();
    }

    /// A record of another protocol that carries the Jianguoyun provider id
    /// (an edited `.aeroftp` import) is never probed: the gate requires the
    /// WebDAV protocol, so `settle` leaves the provider untouched, stores no
    /// `jianguoyunDavFolder` answer and applies none; the WebDAV record with
    /// the same shape still is probed and recorded (review on #1712).
    #[tokio::test]
    async fn an_sftp_record_is_never_probed() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::an_sftp_record_is_never_probed",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav protocol fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav protocol fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let sftp = candidate(serde_json::json!({ "protocol": "sftp" }));
        let webdav = candidate(serde_json::json!({}));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![webdav.clone()]).unwrap(),
            )
            .unwrap();
        // The SFTP record: `settle` returns before the provider is asked,
        // so no `stat` runs and no answer is stored or applied.
        let mut provider = ProbeProvider::scripted(StatScript::Dir);
        let mut profile = sftp.clone();
        let settled = settle_on(&mut provider, &store, None, &mut profile).await;
        assert_eq!(settled, Settled::default());
        assert!(provider.stats.is_empty(), "{:?}", provider.stats);
        assert_eq!(profile, sftp);
        let raw = store.get("config_server_profiles").unwrap();
        let stored: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored, vec![webdav.clone()]);
        // Control: the WebDAV record with the same shape is probed and its
        // certain answer is recorded.
        let mut provider = ProbeProvider::scripted(StatScript::Dir);
        let mut profile = webdav.clone();
        let settled = settle_on(&mut provider, &store, None, &mut profile).await;
        assert_eq!(settled.answer, Some(true));
        assert_eq!(provider.stats, vec!["/dav".to_string()]);
        assert_eq!(profile[FIELD], Value::from("present"));
        CredentialStore::clear_cache();
    }

    /// A probe whose saved profile moved to another endpoint while it ran
    /// reports the move: its answer is applied to the connection that opened
    /// the old endpoint and is never stored on the profile that now names
    /// another one (review on #1712).
    #[tokio::test]
    async fn a_probe_whose_profile_moved_reports_the_move() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_probe_whose_profile_moved_reports_the_move",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav moved fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav moved fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({}));
        // The profile now names another server URL.
        let edited = candidate(serde_json::json!({ "host": "https://dav.example.test/dav" }));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![edited.clone()]).unwrap(),
            )
            .unwrap();
        let mut mine = profile.clone();
        let mut provider = ProbeProvider::scripted(StatScript::Dir);
        let settled = settle_on(&mut provider, &store, None, &mut mine).await;
        assert!(settled.moved, "{settled:?}");
        assert_eq!(settled.answer, Some(true));
        assert!(settled.unsaved.is_none(), "{settled:?}");
        let raw = store.get("config_server_profiles").unwrap();
        let stored: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored, vec![edited]);
        // A protocol edit or a newly bound overlay also ends eligibility,
        // even when URL and username did not change.
        for change in [
            serde_json::json!({"protocol": "sftp"}),
            serde_json::json!({"aeroCryptOverlay": {"enabled": true}}),
        ] {
            let edited = candidate(change);
            let list = serde_json::json!([edited]).to_string();
            store.store("config_server_profiles", &list).unwrap();
            assert_eq!(record(&store, None, &profile, true), Ok(Recorded::Moved));
            assert_eq!(store.get("config_server_profiles").unwrap(), list);
        }
        CredentialStore::clear_cache();
    }

    /// `settle` on a real store in the isolated fixture child: the certain
    /// answers land in the saved profile and the in-memory one; an error
    /// answer writes nothing and a stored "present" stays "present".
    #[test]
    fn settle_records_only_certain_answers() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::settle_records_only_certain_answers",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav folder fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav folder fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        // No account: the legacy list is the only list (`record` with no
        // captured account writes the legacy owner's list once one exists).
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            async fn run(
                store: &CredentialStore,
                stat: StatScript,
                field: Option<&str>,
            ) -> (Option<bool>, Value, Option<String>, ProbeProvider) {
                let mut profile = candidate(serde_json::json!({}));
                if let Some(field) = field {
                    profile[FIELD] = Value::from(field);
                }
                store
                    .store(
                        "config_server_profiles",
                        &serde_json::to_string(&vec![profile.clone()]).unwrap(),
                    )
                    .unwrap();
                let mut provider = ProbeProvider::scripted(stat);
                let got = settle_on(&mut provider, store, None, &mut profile)
                    .await
                    .answer;
                let raw = store.get("config_server_profiles").unwrap();
                let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                let stored = profiles[0]
                    .get(FIELD)
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (got, profile, stored, provider)
            }

            // Certain answers: recorded and applied. A directory is "present";
            // a regular file named `dav` and a NotFound are both "absent".
            let (got, profile, stored, _) = run(&store, StatScript::Dir, None).await;
            assert_eq!(got, Some(true));
            assert_eq!(profile[FIELD], Value::from("present"));
            assert_eq!(stored.as_deref(), Some("present"));
            for stat in [StatScript::File, StatScript::Missing] {
                let (got, profile, stored, _) = run(&store, stat, Some("present")).await;
                assert_eq!(got, Some(false));
                assert_eq!(profile[FIELD], Value::from("absent"));
                assert_eq!(stored.as_deref(), Some("absent"));
            }

            // A connect failure: the `stat` is never reached and no answer
            // is written or applied, a stored "present" stays "present".
            {
                let (got, profile, stored, provider) =
                    run(&store, StatScript::ConnectFails, Some("present")).await;
                assert_eq!(got, None);
                assert_eq!(profile[FIELD], Value::from("present"));
                assert_eq!(stored.as_deref(), Some("present"));
                assert!(provider.stats.is_empty(), "{:?}", provider.stats);
            }

            // An error answer: nothing recorded, nothing applied, a stored
            // "present" stays "present".
            for stat in [
                StatScript::AuthFails,
                StatScript::ServerFails,
                StatScript::TimesOut,
            ] {
                let (got, profile, stored, _) = run(&store, stat, Some("present")).await;
                assert_eq!(got, None);
                assert_eq!(profile[FIELD], Value::from("present"));
                assert_eq!(stored.as_deref(), Some("present"));
            }

            // The endpoint moved while the probe ran: the stored profile
            // names another host, so the answer is not recorded (the
            // in-memory profile still gets it for this connect).
            {
                let mut probed = candidate(serde_json::json!({}));
                probed["host"] = Value::from("https://elsewhere.example/dav");
                store
                    .store(
                        "config_server_profiles",
                        &serde_json::to_string(&vec![candidate(serde_json::json!({}))]).unwrap(),
                    )
                    .unwrap();
                let mut provider = ProbeProvider::scripted(StatScript::Dir);
                let got = settle_on(&mut provider, &store, None, &mut probed)
                    .await
                    .answer;
                assert_eq!(got, Some(true));
                assert_eq!(probed[FIELD], Value::from("present"));
                let raw = store.get("config_server_profiles").unwrap();
                let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
                assert!(profiles[0].get(FIELD).is_none());
            }

            // A profile that does not match the old-preset rule is never
            // probed: even a server that would answer "yes" records nothing.
            let mut other = candidate(serde_json::json!({ "initialPath": "/dav/projects" }));
            other["id"] = Value::from("srv_other");
            store
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![other.clone()]).unwrap(),
                )
                .unwrap();
            let mut provider = ProbeProvider::scripted(StatScript::Dir);
            assert_eq!(
                settle_on(&mut provider, &store, None, &mut other)
                    .await
                    .answer,
                None
            );
            let raw = store.get("config_server_profiles").unwrap();
            let profiles: Vec<Value> = serde_json::from_str(&raw).unwrap();
            assert!(profiles[0].get(FIELD).is_none());
            assert!(other.get(FIELD).is_none());
        });
    }

    /// A missing profile list and a failed read of it are different
    /// outcomes: with no `config_server_profiles` ever saved the answer is
    /// `Moved` (no profile names the endpoint), while a vault that cannot
    /// decrypt the list is a persistence failure the settle reports as
    /// `unsaved`, never `moved` (review on #1712).
    #[tokio::test]
    async fn a_missing_list_is_moved_but_a_failed_read_is_unsaved() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "jianguoyun_dav_folder::tests::a_missing_list_is_moved_but_a_failed_read_is_unsaved",
        ) {
            return;
        }
        let _guard = users::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav read fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic dav read fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let profile = candidate(serde_json::json!({ FIELD: "present" }));

        // No list was ever saved: the answer is about a target no profile
        // names, the `Moved` outcome.
        let mut provider = ProbeProvider::scripted(StatScript::Missing);
        let mut mine = profile.clone();
        let settled = settle_on(&mut provider, &store, None, &mut mine).await;
        assert!(settled.moved, "{settled:?}");
        assert!(settled.unsaved.is_none(), "{settled:?}");
        assert_eq!(settled.answer, Some(false));

        // A list that exists but cannot be decrypted: the read fails, so
        // the answer is a persistence failure reported sanitized, not a
        // moved target.
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![profile.clone()]).unwrap(),
            )
            .unwrap();
        store.corrupt_entry_for_test("config_server_profiles");
        let mut provider = ProbeProvider::scripted(StatScript::Missing);
        let mut mine = profile.clone();
        let settled = settle_on(&mut provider, &store, None, &mut mine).await;
        assert!(!settled.moved, "{settled:?}");
        assert_eq!(
            settled.unsaved.as_deref(),
            Some("the saved profile list could not be read")
        );
        assert_eq!(settled.answer, Some(false));
        CredentialStore::clear_cache();
    }
}
