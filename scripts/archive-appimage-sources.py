#!/usr/bin/env python3
"""Keep the source of every library the AppImage bundles, for the written offer.

The AppImage bundles system libraries from Ubuntu packages (WebKitGTK, GTK,
GStreamer, ...). usr/share/doc/BUNDLED-LIBRARIES.txt in it lists the Ubuntu
source package and version of each one, with a written offer: for at least
three years we give the corresponding source to anyone who asks. Launchpad and
the Ubuntu snapshot archive are not ours to keep serving an old version for
that long, so the publish job keeps its own copy, in the GitHub release
`appimage-sources` of this repository:

- one asset per source version, `<source>_<version>.tar`, holding the `.dsc`
  and every file it lists, as the Ubuntu archive publishes them (each file
  checked against the SHA-256 and size in the `.dsc`);
- the record of what is kept, in an HTML comment of the release body: for each
  source version its asset, the SHA-256 and size of the asset, the first and
  the last AeroFTP release whose AppImage bundles it, and the date of that last
  release. The body is replaced in one request, so a run that stops halfway
  leaves the previous record whole; no state lives in an asset that a
  replacement deletes first;
- `SOURCES.json`, a copy of that record for people, written from it on every
  run.

A version already kept is not uploaded again: only its last release and date
move. A version that no AppImage released in the last three years (plus 30
days) bundles is deleted. A kept version whose asset is missing is archived
again, bundled now or not. A `.tar` asset the record does not name is a
leftover of a run that stopped before recording it, which therefore published
nothing that names it: it is deleted. So a version stays downloadable for at
least three years after the last release that ships it, which is what the
offer promises.

Every source version is proved through the signed Ubuntu archive chain
before it is archived: the series is `AEROFTP_SOURCE_SERIES` when that
production override is set, otherwise the `VERSION_CODENAME` of the runner
(`jammy` on CI), its pockets are the series, `<series>-updates` and
`<series>-security`, and each pocket's `InRelease` is verified with
`gpgv` against the Ubuntu archive keyring in the one operation that also
extracts its cleartext. The cleartext is used and cached only after its
`Suite` is the requested pocket and its `Codename` is the base series.
Hashes are read only from that verified cleartext: they name each
component's `Sources.xz` (from its by-hash path when the cleartext says
`Acquire-By-Hash: yes`), whose own SHA-256 and size are checked before
`xz -dc` decompresses it, and the stanza it carries for the exact source
and version gives the signed pool directory and the signed SHA-256 and
size of the `.dsc`. The `.dsc` is downloaded from that directory, checked
against the stanza, and its Source, Version and file list are checked as
before; every file it lists comes from the same signed directory and is
checked against the `.dsc`. When no current index lists the pair, or
every matching signed current directory lists it while its pool no
longer serves the `.dsc` or a later file it lists (HTTP 404/410, or
another error status or no answer after the bounded fetch retries),
Launchpad's `getPublishedSources` supplies only the publication
metadata (series, pocket and publication window) of the exact pair in
the primary archive: its `next_collection_link` pages are followed (each
next request rebuilt from the known endpoint plus a validated ws.start
offset, never verbatim), up to a bounded number of pages, and every page
read within that bound is collected before any snapshot is tried, with the exact filtering
applied across every page read. If a later page cannot be read after
the bounded fetch retries, or its link is malformed or its target is
rejected by the HTTP client, the candidates already collected are
still tried, and the pagination failure is reported when none of them
verifies; raw page links are never printed, because they can carry
credentials or other sensitive query values. A usable publication
window is not proof that its snapshots contain the source, so a
recoverable missing or transient snapshot failure on one page must
not stop a later page with a complete signed snapshot from being
tried.
The same signed chain is repeated against the
Ubuntu snapshot archive at a timestamp inside that window, trying later
timestamps in the window when a snapshot does not answer or does not
list the pair, or its signed stanza's pool does not serve the `.dsc` or
a later file it lists (HTTP 404/410, or another error status or no
answer after the bounded fetch retries); a pool file that was served is
discarded and the exact pair is restarted from a clean staging
directory, while a signature, identity, malformed signed data, SHA-256
or size failure is never retried that way and refuses at once. A
historical `Deleted` publication supplies a window only with a usable
`date_published`, with `date_removed` as its end when
`date_superseded` is absent, and a signed snapshot inside the window is
still the only proof. Ubuntu snapshot coverage starts on 1 March 2023,
so an older open window is intersected with that coverage. Launchpad
never supplies source bytes or hashes. A verified `InRelease` cleartext
and a parsed `Sources` index are cached for the run while their archive
root is active, so several source versions in one pocket, and alternate
directories under one root, do not download or verify the same index
twice; stale snapshot roots are discarded as the roots advance.

Usage: archive-appimage-sources.py <folder with this release's AppImage> <AeroFTP version>
Reads GITHUB_REPOSITORY, GITHUB_REF_NAME and GITHUB_SHA; gh reads GH_TOKEN.

The sources kept are those of the AppImage the release distributes. On a
re-run of a tag whose release already has its AppImage, the publish job keeps
the published one (it uploads with overwrite_files: false), and a rebuild can
bundle newer Ubuntu libraries: the list is then read from the published
AppImage, downloaded from the release, never from the rebuild. The publish job runs
it under a concurrency group shared by every tag, so two runs never write the
record at once.

The list is read without running the AppImage: a type 2 AppImage is an ELF
runtime with a squashfs image appended at the end of the ELF (the end of its
section header table), and unsquashfs reads that image at that offset. The
published AppImage is a download, and this job holds a token that can write
the releases: no code of it runs here, and unsquashfs runs with an
environment that holds no token. unsquashfs is squashfs-tools, which the
publish job installs.

Any step that cannot be done or checked stops with an error: the publish job
then does not publish, because the AppImage's offer names this release.
No AppImage in the folder (the Linux build failed) is not an error: nothing
of this release names the archive.

For the tests only: AEROFTP_SRC_FETCH (a command run as `<command> <url>
<file>` that writes the body to <file> and prints the HTTP status),
AEROFTP_SRC_BACKOFF (seconds between tries, 5 by default), AEROFTP_TODAY
(YYYY-MM-DD), AEROFTP_OS_RELEASE (the os-release file to read
VERSION_CODENAME from) and AEROFTP_ARCHIVE_KEYRING (the keyring gpgv
verifies InRelease files with, instead of the Ubuntu archive keyring).
Tests: .github/scripts/test_archive_appimage_sources.py
"""

from __future__ import annotations

import datetime as dt
import hashlib
import http.client
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import namedtuple
from pathlib import Path

TAG = 'appimage-sources'
MANIFEST = 'SOURCES.json'
LIST_IN_APPIMAGE = 'usr/share/doc/BUNDLED-LIBRARIES.txt'
ARCHIVE = 'https://archive.ubuntu.com/ubuntu'
SNAPSHOT = 'https://snapshot.ubuntu.com/ubuntu'
# Snapshots are available for any date and time after 1 March 2023.
SNAPSHOT_COVERAGE_START = dt.datetime(2023, 3, 1, tzinfo=dt.timezone.utc)
LAUNCHPAD_API = 'https://api.launchpad.net/1.0/ubuntu/+archive/primary?ws.op=getPublishedSources&exact_match=true'
# getPublishedSources answers are paged: follow at most this many pages.
LAUNCHPAD_PAGE_LIMIT = 10
COMPONENTS = ('main', 'universe', 'restricted', 'multiverse')
POCKET_SUFFIX = {'Release': '', 'Updates': '-updates', 'Security': '-security'}
# Per-run caches of the signed chain: verified InRelease cleartext by
# (archive root, pocket), and parsed Sources stanzas by (archive root,
# pocket, component). A pair in a cached index does not make the run
# download or verify that index again.
INRELEASE_CACHE: dict[tuple[str, str], str] = {}
SOURCES_CACHE: dict[tuple[str, str, str], dict[tuple[str, str], dict[str, list[str]] | None]] = {}


def discard_snapshot_caches_except(active_root: str) -> None:
    """Discard cached snapshot roots other than the active one, in both
    caches. The current archive root is never discarded here, and the
    active snapshot root stays cached for its alternate directories, so
    retention does not grow with every snapshot timestamp tried."""
    if not active_root.startswith(f'{SNAPSHOT}/'):
        return
    for cache in (INRELEASE_CACHE, SOURCES_CACHE):
        for key in [k for k in cache if k[0].startswith(f'{SNAPSHOT}/') and k[0] != active_root]:
            del cache[key]


Resolution = namedtuple('Resolution', ('root', 'pocket', 'timestamp', 'directory', 'checksums'))
# Three years, and 30 days of margin, after the last release that bundles it.
KEEP_AFTER_LAST_RELEASE = dt.timedelta(days=3 * 365 + 1 + 30)
STATE_OPEN = '<!-- appimage-sources-state'
STATE_CLOSE = '-->'
# GitHub refuses a release body over 125000 characters.
BODY_LIMIT = 120000
ENTRY_KEYS = ('source', 'version', 'asset', 'sha256', 'size', 'first_release', 'last_release', 'last_release_date')
NOTES = (
    'The source of every library the AeroFTP AppImage bundles, kept for the written offer in '
    '`usr/share/doc/BUNDLED-LIBRARIES.txt` of each AppImage. Each `<source>_<version>.tar` holds the '
    '`.dsc` of that Ubuntu source version and every file it lists, as the Ubuntu archive publishes '
    'them. `SOURCES.json` names the asset of each version, its SHA-256, and the AeroFTP releases that '
    'bundle it. A version is kept for at least three years after the last AeroFTP release whose '
    'AppImage bundles it. This is not an AeroFTP release: the AeroFTP downloads are in the releases '
    'named after a version.'
)


class Refused(Exception):
    pass


class Unavailable(Refused):
    """The host did not serve the file after every try: no answer, or an error
    status other than 404/410."""


class Miss(Exception):
    """One link of the signed chain does not list this pair (or could not be
    fetched): the search goes on to the next pocket, component or snapshot
    timestamp, and the reason is named if none of them lists it."""


class MissUnread(Miss):
    """A search that could not be read completely (transient fetch
    failures), as opposed to a completed search that found no match."""
class NotFound(Refused):
    """The host answered HTTP 404/410 for the file: it has no such file."""


def gh(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(['gh', *args], capture_output=True, text=True)


def today() -> dt.date:
    forced = os.environ.get('AEROFTP_TODAY')
    return dt.date.fromisoformat(forced) if forced else dt.datetime.now(dt.timezone.utc).date()


def bundled_sources(list_text: str) -> list[tuple[str, str]]:
    """The distinct (source, version) pairs of BUNDLED-LIBRARIES.txt."""
    head, sep, body = list_text.partition('\n\n')
    if not sep or 'Written offer:' not in head:
        raise Refused(f'{LIST_IN_APPIMAGE} does not have its header and its list')
    pairs = set()
    for line in body.splitlines():
        if not line.strip():
            continue
        fields = line.split(' ')
        # <library> <package> <version> <source> <source version> <Launchpad page>
        if len(fields) != 6 or not fields[5].startswith('https://launchpad.net/ubuntu/+source/'):
            raise Refused(f'cannot read this line of {LIST_IN_APPIMAGE}: {line!r}')
        pairs.add((fields[3], fields[4]))
    if not pairs:
        raise Refused(f'{LIST_IN_APPIMAGE} lists no library')
    return sorted(pairs)


def asset_name(source: str, version: str) -> str:
    # The file name of a Debian source drops the epoch. Characters GitHub may
    # rewrite in an asset name become `_`; the record keeps the exact pair.
    base = f'{source}_{version.split(":", 1)[-1]}'
    return re.sub(r'[^A-Za-z0-9._-]', '_', base) + '.tar'


def os_series() -> str:
    """The series whose pockets are searched. `AEROFTP_SOURCE_SERIES`,
    when set, is the explicit production override and takes precedence
    over /etc/os-release and over AEROFTP_OS_RELEASE; it is validated
    with the same series syntax as a VERSION_CODENAME. Without it, the
    series is VERSION_CODENAME of the runner, from /etc/os-release (or
    the AEROFTP_OS_RELEASE file the tests give): `jammy` on CI."""
    forced = os.environ.get('AEROFTP_SOURCE_SERIES')
    if forced is not None:
        series = forced.strip()
        if re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]*', series):
            return series
        raise Refused(
            'AEROFTP_SOURCE_SERIES is not a usable Ubuntu series name '
            '(expected a codename of letters, digits, dot, underscore or dash): '
            'cannot tell which Ubuntu series to search'
        )
    path = os.environ.get('AEROFTP_OS_RELEASE') or '/etc/os-release'
    try:
        text = Path(path).read_text(encoding='utf-8', errors='replace')
    except OSError as e:
        raise Refused(f'cannot read VERSION_CODENAME from {path}: {e.strerror or e}')
    for line in text.splitlines():
        key, sep, value = line.strip().partition('=')
        if sep and key.strip() == 'VERSION_CODENAME':
            series = value.strip().strip('"').strip("'")
            if re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]*', series):
                return series
            break
    raise Refused(f'{path} has no usable VERSION_CODENAME: cannot tell which Ubuntu series to search')


def pockets_for(series: str) -> tuple[str, ...]:
    """The pockets searched for a series, in order."""
    return (series, f'{series}-updates', f'{series}-security')


def parse_stanzas(text: str) -> list[tuple[dict[str, list[str]], bool]]:
    """Deb822 stanzas of `text` as (fields, duplicate) pairs: field names
    lowercased, continuation lines joined to their field. `duplicate` is
    True when any top-level field repeats in the stanza, which Debian
    control syntax does not permit: the callers refuse such a stanza
    instead of letting the last value win silently. Used only for the
    verified InRelease cleartext and for a Sources index whose hash the
    cleartext signed."""
    stanzas: list[tuple[dict[str, list[str]], bool]] = []
    current: dict[str, list[str]] = {}
    duplicate = False
    field: str | None = None
    for line in text.splitlines():
        if not line.strip():
            if current:
                stanzas.append((current, duplicate))
            current, field, duplicate = {}, None, False
        elif line[0] in ' \t' and field:
            current[field].append(line.strip())
        elif ':' in line:
            key, _, value = line.partition(':')
            field = key.strip().lower()
            # Every value of a repeated top-level field is kept, as the
            # shell verifier does: the callers refuse the stanza (or map
            # every pair it names to malformed) instead of letting the
            # last value win silently.
            if field in current:
                duplicate = True
                current[field].append(value.strip())
            else:
                current[field] = [value.strip()] if value.strip() else []
        else:
            field = None
    if current:
        stanzas.append((current, duplicate))
    return stanzas


def safe_relative(path: str) -> bool:
    """A plain relative path with no empty, `.` or `..` part and no backslash."""
    return bool(path) and not path.startswith('/') and '\\' not in path and all(
        part not in ('', '.', '..') for part in path.split('/')
    )


def fetch(url: str, out: Path, what: str = 'the Ubuntu archive', tries: int = 4) -> None:
    """The body of url into out, `tries` tries; a 404/410 refuses, any other failure
    is Unavailable. The socket timeout is per operation, so a large file still
    downloads."""
    backoff = float(os.environ.get('AEROFTP_SRC_BACKOFF', '5'))
    command = os.environ.get('AEROFTP_SRC_FETCH')
    for attempt in range(1, tries + 1):
        if command:
            done = subprocess.run([command, url, str(out)], capture_output=True, text=True)
            code = done.stdout.strip() if done.returncode == 0 else '000'
        else:
            try:
                with urllib.request.urlopen(url, timeout=30) as response, open(out, 'wb') as f:
                    shutil.copyfileobj(response, f)
                    received = f.tell()
                    declared = response.headers.get('Content-Length')
                code = str(response.status)
                # http.client does not raise for a sized read that ends
                # early: a body shorter than its declared Content-Length is
                # a transport failure, retried like one, and never reaches
                # the signed size and hash checks as if complete. (With
                # chunked transfer-encoding the header is absent and a
                # truncated chunk already raises IncompleteRead below.)
                if code == '200' and declared is not None and declared.strip().isdigit() and int(declared) != received:
                    code = '000'
            except urllib.error.HTTPError as e:
                code = str(e.code)
            except http.client.InvalidURL:
                # The real HTTP client rejects a malformed request target
                # (for example a space in the URL) with InvalidURL, whose
                # message quotes the target: never let it escape or print
                # a retry with it. One try is enough for a URL that can
                # never be valid, and the message keeps no URL at all.
                raise Unavailable(
                    f'{what} did not serve after {attempt} tries (malformed URL)'
                ) from None
            except (UnicodeEncodeError, ValueError):
                # A URL encoding or validation error can never become
                # valid on a retry, and its message can quote the target.
                raise Unavailable(
                    f'{what} did not serve after {attempt} tries (malformed URL)'
                ) from None
            except (http.client.HTTPException, urllib.error.URLError, OSError):
                # Transient response errors such as RemoteDisconnected
                # (both an HTTPException and an OSError) go through the
                # bounded retry below; this handler must stay after the
                # InvalidURL handler above.
                code = '000'
        if code == '200':
            return
        if code in ('404', '410'):
            raise NotFound(f'{what} has no {url} (HTTP {code})')
        if attempt < tries:
            time.sleep(attempt * backoff)
    raise Unavailable(f'{what} did not serve {url} after {tries} tries ({"no answer" if code == "000" else "last HTTP " + code})')


def check_inrelease_identity(text: str, url: str, pocket: str, series: str) -> None:
    """Refuse a signed InRelease cleartext that is not for this pocket of
    this series: its `Suite` must be the pocket and its `Codename` the
    base series. Checked before the cleartext is used or cached, so a
    correctly signed file for another series or pocket never supplies
    hashes here."""
    stanzas = parse_stanzas(text)
    first = stanzas[0][0] if stanzas else {}
    if stanzas and stanzas[0][1]:
        raise Refused(
            f'the verified InRelease at {url} repeats a top-level field in its signed stanza: '
            f'a valid signature does not make a duplicated field valid'
        )
    suite = ' '.join(first.get('suite', [])).strip()
    codename = ' '.join(first.get('codename', [])).strip()
    if suite != pocket or codename != series:
        raise Refused(
            f'the verified InRelease at {url} is signed for Suite {suite!r} Codename {codename!r}, '
            f'not for pocket {pocket!r} of series {series!r}: refusing to use it'
        )


def verified_inrelease(root: str, pocket: str, series: str = '') -> str:
    """The cleartext of the InRelease of `pocket` under `root`, verified and
    extracted in one gpgv operation, and checked to be signed for this
    pocket of `series` (the base series of the pocket when not given).
    Cached per run only after that check. A fetch failure is a Miss
    (another pocket or snapshot may still list the pair); a signature
    that does not verify with the Ubuntu archive keyring, or a signed
    identity for another pocket or series, refuses at once, naming the
    InRelease URL."""
    if not series:
        series = pocket.removesuffix('-updates').removesuffix('-security')
    discard_snapshot_caches_except(root)
    key = (root, pocket)
    if key in INRELEASE_CACHE:
        return INRELEASE_CACHE[key]
    url = f'{root}/dists/{pocket}/InRelease'
    keyring = os.environ.get('AEROFTP_ARCHIVE_KEYRING') or '/usr/share/keyrings/ubuntu-archive-keyring.gpg'
    gpgv = shutil.which('gpgv')
    if gpgv is None:
        raise Refused(f'gpgv is not installed: cannot verify the Ubuntu archive signature of {url}')
    with tempfile.TemporaryDirectory() as tmp:
        signed, cleartext = Path(tmp) / 'InRelease', Path(tmp) / 'InRelease.cleartext'
        try:
            fetch(url, signed)
        except Unavailable as e:
            raise MissUnread(str(e)) from e
        except Refused as e:
            raise Miss(str(e)) from e
        done = subprocess.run(
            [gpgv, '--keyring', keyring, '--output', str(cleartext), str(signed)],
            capture_output=True, text=True,
        )
        if done.returncode != 0 or not cleartext.is_file():
            detail = ' '.join((done.stderr or done.stdout).split())
            raise Refused(
                f'InRelease at {url} did not verify with the Ubuntu archive keyring {keyring}: '
                f'bad or missing signature' + (f' ({detail})' if detail else '')
            )
        text = cleartext.read_text(encoding='utf-8', errors='replace')
    check_inrelease_identity(text, url, pocket, series)
    INRELEASE_CACHE[key] = text
    return text


def inrelease_hashes(text: str, root: str, pocket: str) -> dict[str, tuple[str, int]]:
    """{path: (sha256, size)} of the SHA256 field of a verified InRelease
    cleartext. Nothing outside that cleartext is ever parsed for hashes."""
    url = f'{root}/dists/{pocket}/InRelease'
    sha256_fields = sum(
        1 for line in text.splitlines()
        if line[:7].lower() == 'sha256:' and (len(line) == 7 or line[7] in ' \t')
    )
    if sha256_fields > 1:
        raise Refused(f'the verified InRelease at {url} has {sha256_fields} SHA256 fields: duplicate field refused')
    stanzas = parse_stanzas(text)
    if not stanzas or 'sha256' not in stanzas[0][0]:
        raise Refused(f'the verified InRelease at {url} has no SHA256 field')
    if stanzas[0][1]:
        raise Refused(f'the verified InRelease at {url} repeats a top-level field in its signed stanza')
    hashes: dict[str, tuple[str, int]] = {}
    for entry in stanzas[0][0]['sha256']:
        parts = entry.split()
        if len(parts) != 3 or not re.fullmatch(r'[0-9a-f]{64}', parts[0]) or not parts[1].isdigit():
            raise Refused(f'cannot read this SHA256 line of the verified InRelease at {url}: {entry!r}')
        if not safe_relative(parts[2]):
            raise Refused(f'the verified InRelease at {url} names an unsafe path: {parts[2]!r}')
        if parts[2] in hashes:
            raise Refused(f'the verified InRelease at {url} lists {parts[2]} twice')
        hashes[parts[2]] = (parts[0], int(parts[1]))
    if not hashes:
        raise Refused(f'the verified InRelease at {url} has an empty SHA256 field')
    return hashes


def acquire_by_hash(text: str) -> bool:
    """Whether a verified InRelease cleartext advertises Acquire-By-Hash."""
    stanzas = parse_stanzas(text)
    if not stanzas:
        return False
    return ' '.join(stanzas[0][0].get('acquire-by-hash', [])).strip().lower() == 'yes'


def verified_sources(
    root: str, pocket: str, component: str, entry: tuple[str, int], by_hash: bool = False
) -> dict[tuple[str, str], dict[str, list[str]] | None]:
    """The stanzas of one component's Sources.xz, downloaded from under
    dists/<pocket>/ (from its by-hash path, named by the signed SHA-256,
    when the verified InRelease advertises Acquire-By-Hash, with the
    canonical `<component>/source/Sources.xz` tried only when that
    by-hash path answers HTTP 404/410; from the stable path otherwise),
    checked against the verified InRelease (SHA-256 and size, also for
    the canonical fallback), decompressed with `xz -dc` and parsed.
    Cached per run; a stanza pair seen twice maps to None. A transient
    fetch failure, or a file the signed InRelease names but the root
    does not serve (404/410 on both the by-hash and the canonical URL),
    is an incomplete read (MissUnread), so later pockets and snapshots are
    still tried; a signature failure or a hash or size mismatch of bytes
    that were served refuses at once."""
    discard_snapshot_caches_except(root)
    key = (root, pocket, component)
    if key in SOURCES_CACHE:
        return SOURCES_CACHE[key]
    want_sha, want_size = entry
    if by_hash:
        url = f'{root}/dists/{pocket}/{component}/source/by-hash/SHA256/{want_sha}'
    else:
        url = f'{root}/dists/{pocket}/{component}/source/Sources.xz'
    xz = shutil.which('xz')
    if xz is None:
        raise Refused(f'xz is not installed: cannot decompress the signed Sources.xz at {url}')
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'Sources.xz'
        try:
            fetch(url, path)
        except NotFound as e:
            # The signed InRelease names this index but the root serves
            # neither URL: the index was never read, so this is an
            # incomplete read, not a verified absence; later pockets and
            # snapshots are still tried. Signature, digest and size failures
            # below stay hard refusals.
            if not by_hash:
                raise MissUnread(
                    f'Sources.xz at {url} is named by the signed InRelease for {pocket} but is not served: {e}'
                ) from e
            url = f'{root}/dists/{pocket}/{component}/source/Sources.xz'
            try:
                fetch(url, path)
            except NotFound as fallback_error:
                raise MissUnread(
                    f'Sources.xz at {url} is named by the signed InRelease for {pocket} but is not served: '
                    f'{fallback_error}'
                ) from fallback_error
            except Unavailable as fallback_error:
                raise MissUnread(str(fallback_error)) from fallback_error
        except Unavailable as e:
            raise MissUnread(str(e)) from e
        except Refused as e:
            raise Refused(
                f'Sources.xz at {url} is named by the signed InRelease for {pocket} but is not served: {e}'
            ) from e
        got_sha, got_size = sha256(path), path.stat().st_size
        if (got_sha, got_size) != (want_sha, want_size):
            raise Refused(
                f'Sources.xz at {url} is {got_size} bytes with SHA-256 {got_sha}, '
                f'the verified InRelease for {pocket} says {want_size} bytes with {want_sha}'
            )
        done = subprocess.run([xz, '-dc', str(path)], capture_output=True)
    if done.returncode != 0:
        detail = ' '.join(done.stderr.decode('utf-8', errors='replace').split())
        raise Refused(f'cannot decompress Sources.xz at {url} with xz -dc' + (f': {detail}' if detail else ''))
    parsed: dict[tuple[str, str], dict[str, list[str]] | None] = {}
    for stanza, duplicate in parse_stanzas(done.stdout.decode('utf-8', errors='replace')):
        # An empty field parses as []: the `or` default keeps it a skip,
        # never an IndexError on a malformed signed index.
        packages = [p.strip() for p in (stanza.get('package') or []) if p.strip()]
        versions = [v.strip() for v in (stanza.get('version') or []) if v.strip()]
        if not packages or not versions:
            continue
        # A stanza with a repeated top-level field (two Package or two
        # Directory lines, say) is malformed, exactly as in the shell
        # verifier: map every pair it names to None so the caller refuses
        # it instead of letting the last value win silently.
        for package in packages:
            for version in versions:
                pair = (package, version)
                if pair in parsed or duplicate:
                    parsed[pair] = None
                else:
                    parsed[pair] = stanza
    SOURCES_CACHE[key] = parsed
    return parsed


def signed_stanza(
    stanza: dict[str, list[str]], source: str, version: str, label: str
) -> tuple[str, dict[str, tuple[str, int]]]:
    """(Directory, {name: (sha256, size)}) of the signed Sources stanza of
    one source version. A malformed or unsafe Directory, or a malformed
    Checksums-Sha256 line, refuses: the stanza is signed, so a broken one
    is a broken link, never something to guess around."""

    def malformed(why: str) -> Refused:
        return Refused(f'the signed Sources entry for {source} {version} in {label} is malformed: {why}')

    directory = ' '.join(stanza.get('directory', [])).strip()
    parts = directory.split('/')
    if (
        not safe_relative(directory)
        or len(parts) < 4
        or parts[0] != 'pool'
        or parts[1] not in COMPONENTS
        or not all(re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9.+\-]*', part) for part in parts[2:])
    ):
        raise malformed(f'unsafe or missing Directory {directory!r}')
    checksums: dict[str, tuple[str, int]] = {}
    for entry in stanza.get('checksums-sha256', []):
        fields = entry.split()
        if len(fields) != 3 or not re.fullmatch(r'[0-9a-f]{64}', fields[0]) or not fields[1].isdigit():
            raise malformed(f'cannot read this Checksums-Sha256 line: {entry!r}')
        if '/' in fields[2] or fields[2] in ('.', '..') or '\\' in fields[2]:
            raise malformed(f'it lists a file outside its folder: {fields[2]!r}')
        if fields[2] in checksums:
            raise malformed(f'it lists {fields[2]} twice')
        checksums[fields[2]] = (fields[0], int(fields[1]))
    if not checksums:
        raise malformed('it lists no file under Checksums-Sha256')
    return directory, checksums


def iter_located_in_root(
    root: str, pockets: tuple[str, ...], source: str, version: str, series: str = ''
):
    """Yield every signed (pocket, directory, component, checksums) of
    the exact pair in one archive root, in search order: pockets in
    order, components in order within each pocket, hashes only from a
    verified InRelease signed for that pocket of `series`. Exhausting
    the iterator raises Miss naming every pocket that did not list it
    (MissUnread when any pocket could not be read at all), even when it
    yielded a match a caller has set aside; a broken signed link (bad
    signature, wrong identity, malformed signed data, hash or size
    mismatch) raises Refused at once and is never a Miss."""
    misses: list[str] = []
    unread: list[str] = []
    for pocket in pockets:
        pocket_unread = False
        try:
            text = verified_inrelease(root, pocket, series)
            hashes = inrelease_hashes(text, root, pocket)
        except MissUnread as e:
            unread.append(str(e))
            pocket_unread = True
            continue
        except Miss as e:
            misses.append(str(e))
            continue
        by_hash = acquire_by_hash(text)
        pocket_matched = False
        for component in COMPONENTS:
            entry = hashes.get(f'{component}/source/Sources.xz')
            if entry is None:
                continue
            try:
                sources = verified_sources(root, pocket, component, entry, by_hash)
            except MissUnread as e:
                unread.append(str(e))
                pocket_unread = True
                continue
            except Miss as e:
                misses.append(str(e))
                continue
            if (source, version) not in sources:
                continue
            stanza = sources[(source, version)]
            label = pocket if root == ARCHIVE else f'{pocket} at {root}'
            if stanza is None:
                raise Refused(f'the signed Sources index of {pocket} lists {source} {version} twice or in a stanza with a repeated field')
            directory, checksums = signed_stanza(stanza, source, version, label)
            pocket_matched = True
            yield pocket, directory, component, checksums
        if not pocket_matched and not pocket_unread:
            misses.append(f'no {source} {version} in the verified {pocket} index')
    details = '; '.join(misses + unread) if (misses or unread) else f'no pocket searched under {root}'
    if unread:
        raise MissUnread(details)
    raise Miss(details)


def locate_in_root(
    root: str, pockets: tuple[str, ...], source: str, version: str, series: str = ''
) -> tuple[str, str, str, dict[str, tuple[str, int]]]:
    """The first signed match of the exact pair in one archive root.
    Retained for compatibility: callers that must try every matching
    directory use iter_located_in_root instead."""
    return next(iter_located_in_root(root, pockets, source, version, series))


def entry_value(entry: dict, *names: str):
    for name in names:
        if entry.get(name) is not None:
            return entry[name]
    return None


def entry_series(entry: dict) -> str:
    raw = entry_value(
        entry, 'distro_series_link', 'distroseries_link', 'distro_series',
        'distro_series_name', 'series_name', 'series',
    )
    if isinstance(raw, dict):
        raw = entry_value(raw, 'name', 'display_name')
    if isinstance(raw, str):
        return raw.rstrip('/').rsplit('/', 1)[-1]
    return ''


def entry_pocket(entry: dict, series: str = '') -> str:
    raw = entry_value(entry, 'pocket')
    if isinstance(raw, dict):
        raw = entry_value(raw, 'name', 'display_name')
    if isinstance(raw, str):
        for pocket in POCKET_SUFFIX:
            if raw.lower() == pocket.lower():
                return pocket
        if series:
            for pocket, suffix in POCKET_SUFFIX.items():
                if raw == series + suffix:
                    return pocket
        if raw.endswith('-updates'):
            return 'Updates'
        if raw.endswith('-security'):
            return 'Security'
    return ''


def entry_in_primary(entry: dict) -> bool:
    raw = entry_value(entry, 'archive_link', 'archive')
    if isinstance(raw, dict):
        if raw.get('name') == 'primary':
            return True
        raw = entry_value(raw, 'self_link', 'web_link')
    return isinstance(raw, str) and (raw.rstrip('/') == 'primary' or raw.rstrip('/').endswith('/+archive/primary'))


def parse_launchpad_time(value) -> dt.datetime | None:
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        moment = dt.datetime.fromisoformat(value.strip().replace('Z', '+00:00'))
    except (ValueError, OverflowError):
        return None
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=dt.timezone.utc)
    return moment.astimezone(dt.timezone.utc)


def snapshot_timestamps(start: dt.datetime, end: dt.datetime | None) -> list[str]:
    """UTC timestamps inside a publication window, in the order they are
    tried: a minute after publication, the middle of the window, a minute
    before it was superseded, then closer to publication. An open window
    (no superseding instant) has no middle to probe, and the signed
    snapshot index lags the Launchpad publication record by minutes to
    hours (measured 2026-12-11 on jammy-updates: the pair appeared between
    15 minutes and 6 hours after date_published), so its first probes are
    followed by wider ones. No probe later than the present instant is
    ever emitted, in any window: a future timestamp is not a fixed snapshot
    (snapshot.ubuntu.com serves the latest available state there). A later
    one can be tried when an earlier snapshot does not verify the pair.
    Snapshot
    requests have whole-second precision, so the window is first reduced
    to whole seconds: the first whole second >= start and the last whole
    second < end. Only those whole seconds are ever formatted or tried,
    so a window from 12:00:00.500000Z to 12:00:01.400000Z tries only
    12:00:01Z, never 12:00:00Z. Ubuntu snapshot coverage starts on
    1 March 2023, so the candidates are also intersected with that
    coverage: a window that starts before it is tried from the first
    covered second inside the window, and no timestamp is ever emitted
    outside the publication window or before coverage starts. A window
    that straddles that boundary tries the exact boundary first."""
    if end is not None and end <= start:
        return []
    start = start.astimezone(dt.timezone.utc)
    floored_start = start.replace(microsecond=0)
    window_start = floored_start if floored_start == start else floored_start + dt.timedelta(seconds=1)
    window_end: dt.datetime | None = None
    if end is not None:
        end = end.astimezone(dt.timezone.utc)
        floored_end = end.replace(microsecond=0)
        last_whole = floored_end - dt.timedelta(seconds=1) if floored_end == end else floored_end
        if last_whole < window_start:
            return []
        window_end = last_whole + dt.timedelta(seconds=1)
    # Intersect with snapshot coverage: for a window that opens before
    # coverage starts, the candidates are anchored at the first covered
    # whole second inside the window, and that exact boundary is tried
    # first (not the boundary plus 60 seconds). Every other window
    # keeps its ordering. A window that ends at or before coverage
    # starts has no candidate.
    straddles_coverage = window_start < SNAPSHOT_COVERAGE_START
    effective_start = window_start
    if effective_start < SNAPSHOT_COVERAGE_START:
        if window_end is not None and window_end <= SNAPSHOT_COVERAGE_START:
            return []
        effective_start = SNAPSHOT_COVERAGE_START
    moments = [effective_start] if straddles_coverage else []
    moments.append(effective_start + dt.timedelta(seconds=60))
    if window_end is not None:
        moments.append(effective_start + (window_end - effective_start) / 2)
        moments.append(window_end - dt.timedelta(seconds=60))
    else:
        # An open window has no end to probe near, and the signed snapshot
        # index lags the publication record by minutes to hours, so the
        # probes widen while staying inside the open window.
        for seconds in (900, 3600, 21600, 86400):
            moments.append(effective_start + dt.timedelta(seconds=seconds))
    moments.append(effective_start + dt.timedelta(seconds=1))
    moments.append(effective_start)
    out: list[str] = []
    now = dt.datetime.now(dt.timezone.utc)
    for moment in moments:
        stamp_moment = moment.astimezone(dt.timezone.utc).replace(microsecond=0)
        if stamp_moment < window_start or stamp_moment < SNAPSHOT_COVERAGE_START or (
            window_end is not None and stamp_moment >= window_end
        ):
            continue
        if stamp_moment > now:
            # A future timestamp is not a fixed snapshot:
            # snapshot.ubuntu.com serves the latest available state at a
            # future stamp, so only moments up to the present are emitted.
            continue
        stamp = stamp_moment.strftime('%Y%m%dT%H%M%SZ')
        if stamp not in out:
            out.append(stamp)
    return out


def launchpad_entry_matches(entry, source: str, version: str, series: str) -> bool:
    """Whether one getPublishedSources entry publishes the exact source
    and version in the primary archive for this series, in a Release,
    Updates or Security pocket. Publication metadata only."""
    if not isinstance(entry, dict):
        return False
    if entry_value(entry, 'source_package_name', 'source_name') != source:
        return False
    if entry_value(entry, 'source_package_version', 'version') != version:
        return False
    if entry.get('status') not in ('Published', 'Pending', 'Superseded', 'Obsolete', 'Deleted'):
        return False
    return entry_in_primary(entry) and entry_series(entry) == series and bool(entry_pocket(entry, series))


def launchpad_entry_stamps(entry: dict) -> list[str]:
    """The snapshot timestamps of one entry's publication window. A
    Deleted publication is accepted only on the same terms as any
    other: a usable date_published, and date_removed as its window end
    when date_superseded is absent. An entry whose window arithmetic
    overflows gives no timestamps rather than discarding the answer."""
    try:
        start = parse_launchpad_time(entry.get('date_published'))
        raw_end = entry.get('date_superseded')
        if raw_end is None:
            # date_removed ends the window only when date_superseded is
            # truly absent; a present but invalid value (0, false, "",
            # "garbage") is invalid, not absent: the shell verifier does
            # the same. parse_launchpad_time already returns None for any
            # non-string and for the empty string.
            raw_end = entry.get('date_removed')
        end = parse_launchpad_time(raw_end)
        bad_end = raw_end is not None and end is None
        return snapshot_timestamps(start, end) if start is not None and not bad_end else []
    except OverflowError:
        return []


def launchpad_entry_usable(entry, source: str, version: str, series: str) -> bool:
    """Whether one entry exact-matches and gives a usable window of
    snapshot timestamps to try."""
    return launchpad_entry_matches(entry, source, version, series) and bool(launchpad_entry_stamps(entry))


def launchpad_entries(source: str, version: str, series: str) -> tuple[list, str | None]:
    """(entries, pagination_failure) of Launchpad's getPublishedSources
    for the exact pair: publication metadata only. It is never proof,
    and no source byte or hash is ever taken from it. The answer is
    paged by `next_collection_link`, at most LAUNCHPAD_PAGE_LIMIT of
    them, and every page within that bound is collected before resolution
    starts. A followed link is never requested verbatim: each next
    request is rebuilt from the known API endpoint, the original filters
    and a validated ws.start offset only, so an injected query parameter
    (for example a credential) in a link never reaches the fetch. A usable publication window
    on an early page is not proof that its snapshots contain the
    source, so stopping at the first usable page would lose a later
    page whose snapshot is complete after a recoverable missing or
    transient snapshot failure.

    If a later page cannot be read (its fetch fails after the bounded
    retries, it cannot be parsed, it has no list of entries, or it
    carries a malformed or repeated `next_collection_link`), or more
    pages are needed than the page limit allows, the entries already
    collected are kept and the failure is returned as
    `pagination_failure`, so a complete snapshot from an earlier page
    can still succeed; the caller reports that failure when no
    collected candidate verifies. A link with illegal request-target
    characters (a space, a control or a non-ASCII character) is
    rejected before the HTTP client sees it, and a transport URL
    validation error is caught as the same kind of redacted failure,
    because the client's message quotes the target. No failure message
    here prints a raw `next_collection_link` value or a followed-link
    URL, because either can carry credentials or sensitive query
    values: every
    message keeps only the page number and the source and version."""
    url = (
        f'{LAUNCHPAD_API}&source_name={urllib.parse.quote(source, safe="")}'
        f'&version={urllib.parse.quote(version, safe="")}'
    )
    entries: list = []
    pagination_failure: str | None = None
    seen_urls: set[str] = set()
    for page in range(1, LAUNCHPAD_PAGE_LIMIT + 1):
        context = f'page {page} for {source} {version}'
        if url in seen_urls:
            pagination_failure = (
                f'the Launchpad getPublishedSources answer repeats a page link ({context})'
            )
            break
        seen_urls.add(url)
        with tempfile.TemporaryDirectory() as tmp:
            body = Path(tmp) / 'getPublishedSources.json'
            try:
                fetch(url, body, what='Launchpad getPublishedSources')
            except (http.client.HTTPException, UnicodeEncodeError, ValueError):
                # A transport URL validation error quotes the request
                # target in its message: report only the page, never the
                # followed link. Kept candidates from earlier pages are
                # still tried by the caller.
                pagination_failure = (
                    f'the Launchpad getPublishedSources answer ({context}) '
                    'has a malformed request target'
                )
                break
            except Refused as e:
                # The fetch message names the URL it fetched, which for
                # a followed page is the raw next_collection_link: keep
                # only its try count or HTTP code, never the URL.
                message = str(e)
                tries = re.search(r'after (\d+) tries \(([^)]*)\)$', message)
                http_match = re.search(r'\(HTTP (\d+)\)$', message)
                if tries:
                    detail = f'did not serve after {tries.group(1)} tries ({tries.group(2)})'
                elif http_match:
                    detail = f'has no such page (HTTP {http_match.group(1)})'
                else:
                    detail = 'could not be read'
                pagination_failure = f'Launchpad getPublishedSources ({context}) {detail}'
                break
            try:
                data = json.loads(body.read_text(encoding='utf-8', errors='replace'))
                page_entries = data['entries']
                next_link = data.get('next_collection_link')
            except (OSError, ValueError, KeyError, TypeError, AttributeError, RecursionError) as e:
                # A page nested beyond the parser's recursion limit is an
                # unreadable page like any other: the entries collected
                # from earlier pages are kept and tried by the caller.
                pagination_failure = (
                    f'the Launchpad getPublishedSources answer ({context}) cannot be read: {e}'
                )
                break
        if not isinstance(page_entries, list):
            pagination_failure = (
                f'the Launchpad getPublishedSources answer ({context}) has no list of entries'
            )
            break
        entries.extend(page_entries)
        if next_link is None:
            break
        if not isinstance(next_link, str) or not next_link.strip():
            pagination_failure = (
                f'the Launchpad getPublishedSources answer ({context}) has a malformed '
                'next_collection_link'
            )
            break
        next_url = next_link.strip()
        try:
            parsed = urllib.parse.urlsplit(next_url)
            # Scheme and host are not enough: a space, a control character
            # or a non-ASCII byte in the request target passes urlsplit
            # but the HTTP client rejects it (InvalidURL quotes the whole
            # target). Reject those characters here, before any client
            # sees the link; a legitimate page link is percent-encoded
            # ASCII.
            malformed = (
                parsed.scheme != 'https'
                or parsed.netloc != 'api.launchpad.net'
                or any(ord(char) <= 32 or ord(char) == 127 or ord(char) > 126 for char in next_url)
            )
        except ValueError:
            malformed = True
        if malformed:
            pagination_failure = (
                f'the Launchpad getPublishedSources answer ({context}) has a malformed '
                'next_collection_link'
            )
            break
        if page == LAUNCHPAD_PAGE_LIMIT:
            pagination_failure = (
                f'the Launchpad getPublishedSources answer needs more than '
                f'{LAUNCHPAD_PAGE_LIMIT} pages to supply a usable publication of '
                f'{source} {version} ({context})'
            )
            break
        # Rebuild the next request from the known API endpoint, the
        # original filters and a validated pagination offset only: a
        # credential or any other injected query parameter in a followed
        # link never reaches the fetch boundary.
        query = urllib.parse.parse_qs(parsed.query)
        start = query.get('ws.start', [])
        if len(start) != 1 or not re.fullmatch(r'[1-9][0-9]*', start[0]):
            pagination_failure = (
                f'the Launchpad getPublishedSources answer ({context}) has a malformed '
                'next_collection_link'
            )
            break
        url = (
            f'{LAUNCHPAD_API}&source_name={urllib.parse.quote(source, safe="")}'
            f'&version={urllib.parse.quote(version, safe="")}&ws.start={start[0]}'
        )
    return entries, pagination_failure


def iter_signed_resolutions(
    source: str, version: str, from_snapshot_only: bool = False, current_note: str = ''
):
    """Yield each signed resolution of one source version in the order it
    is tried: every matching signed directory of the current archive
    first, then, for each Launchpad publication window and each snapshot
    timestamp in it, every matching signed directory of that snapshot.
    With `from_snapshot_only`, the current indexes are skipped and
    `current_note` names why (a signed current index whose pool no
    longer serves a file it names). A caller that tried a resolution and
    found its pool missing a file (NotFound), or not serving it after
    the bounded fetch retries (Unavailable), resumes this generator
    with `send()` carrying that note for a current resolution (named in
    the failure messages), and moves on to the next matching directory
    or snapshot; any other resume value after a current resolution is
    treated as that pool note as well. A broken signed link (a bad
    signature, a wrong Suite or Codename, malformed signed data, or a
    signed hash or size mismatch) is not a Miss: it raises Refused at
    once and is never retried with a later directory or snapshot.
    Exhaustion raises Refused naming the exact missing or broken link."""
    series = os_series()
    current_lead = 'the current indexes do not list it'
    current_detail = ''
    if from_snapshot_only:
        current_detail = current_note
        if current_note:
            current_lead = 'current signed archive search did not yield a complete source'
    else:
        pool_notes: list[str] = []
        found_current = False
        try:
            for pocket, directory, _component, checksums in iter_located_in_root(
                ARCHIVE, pockets_for(series), source, version, series
            ):
                found_current = True
                sent = yield Resolution(ARCHIVE, pocket, None, directory, checksums)
                pool_notes.append(sent if isinstance(sent, str) and sent else (
                    f'the current index in {pocket} listed it but its pool does not serve '
                    'a file it names'
                ))
        except MissUnread as miss:
            if not found_current:
                current_lead = 'the current indexes could not be read completely'
                current_detail = str(miss)
            else:
                # A pool failure on an earlier current index and an
                # unreadable later one are both kept: either could have
                # hidden another copy, so the final refusal names both.
                current_lead = 'current signed archive search did not yield a complete source'
                current_detail = '; '.join(pool_notes + [str(miss)])
        except Miss as miss:
            if not found_current:
                current_detail = str(miss)
            else:
                current_lead = 'current signed archive search did not yield a complete source'
                current_detail = '; '.join(pool_notes)
    current_clause = current_lead + (f' ({current_detail})' if current_detail else '')
    entries, pagination_failure = launchpad_entries(source, version, series)
    pagination_clause = (
        f'; Launchpad pagination did not complete ({pagination_failure})' if pagination_failure else ''
    )
    if pagination_failure and not entries:
        raise Refused(
            f'cannot prove {source} {version} from the signed Ubuntu archive chain: '
            f'{current_clause}; '
            f'Launchpad getPublishedSources could not supply a publication window ({pagination_failure})'
        )
    matching = [
        entry for entry in entries
        if launchpad_entry_matches(entry, source, version, series)
    ]
    if not matching:
        if pagination_failure:
            raise Refused(
                f'cannot prove {source} {version} from the signed Ubuntu archive chain: '
                f'{current_clause}; the Launchpad publication search did not complete '
                f'({pagination_failure}), so no completed search can claim that no '
                f'publication of it exists in the primary archive for series {series} '
                f'(pocket Release, Updates or Security)'
            )
        raise Refused(
            f'cannot prove {source} {version} from the signed Ubuntu archive chain: '
            f'{current_clause}; Launchpad lists no publication of it '
            f'in the primary archive for series {series} (pocket Release, Updates or Security)'
        )
    window_problems: list[str] = []
    snapshot_problems: list[str] = []
    usable = False
    # Each snapshot root is searched once per source version, however
    # many publication rows repeat its stamps: a root already searched
    # (even one that ended in MissUnread) is skipped, so duplicate rows
    # cannot multiply the InRelease fetches and their backoff sleeps.
    searched_stamps: set[str] = set()
    for entry in matching:
        pocket_name = entry_pocket(entry, series)
        pocket = series + POCKET_SUFFIX[pocket_name]
        # launchpad_entry_stamps is where the window of an entry is
        # read (date_removed ends a Deleted window when
        # date_superseded is absent, an overflowing window gives no
        # timestamps); the signed snapshot inside a usable window
        # remains the only proof.
        stamps = launchpad_entry_stamps(entry)
        if not stamps:
            def date_state(field_name: str) -> str:
                raw = entry.get(field_name)
                # Only a truly absent (null) field is 'missing': a present
                # but empty or otherwise unusable value is 'invalid', the
                # same classification launchpad_entry_stamps applies.
                if raw is None:
                    return 'missing'
                try:
                    return 'usable' if parse_launchpad_time(raw) is not None else 'invalid'
                except OverflowError:
                    return 'invalid'

            window_problems.append(
                f'the pocket {pocket_name} entry gives no usable publication window '
                f'(status={entry.get("status")!r}, date_published {date_state("date_published")}, '
                f'date_superseded {date_state("date_superseded")}, date_removed {date_state("date_removed")})'
            )
            continue
        usable = True
        # The publication pocket first, then the other pockets of the
        # series: a snapshot is searched as the current archive is, with
        # the pocket Launchpad published it in tried first.
        try_pockets = (pocket,) + tuple(p for p in pockets_for(series) if p != pocket)
        for stamp in stamps:
            if stamp in searched_stamps:
                continue
            searched_stamps.add(stamp)
            root = f'{SNAPSHOT}/{stamp}'
            discard_snapshot_caches_except(root)
            try:
                for found_pocket, directory, _component, checksums in iter_located_in_root(
                    root, try_pockets, source, version, series
                ):
                    # Resuming here means the caller set this directory
                    # aside for a missing or transient pool file: move on
                    # to the next matching directory under this same
                    # snapshot root, whose caches stay active.
                    yield Resolution(root, found_pocket, stamp, directory, checksums)
            except MissUnread as e:
                snapshot_problems.append(f'snapshot {stamp} ({root}/, pocket {pocket}) could not be read completely: {e}')
                continue
            except Miss as e:
                snapshot_problems.append(f'snapshot {stamp} ({root}/, pocket {pocket}): {e}')
                continue
            # A Refused here is a broken signed link at this timestamp
            # (a bad signature, a wrong Suite or Codename, malformed
            # signed data, or a signed hash or size mismatch): it is
            # fatal and propagates at once, never collected while a
            # later snapshot succeeds. Only a Miss, or a missing or
            # transient pool file after the bounded fetch retries (the
            # resume above), advances to another directory or timestamp.
    if not usable:
        raise Refused(
            f'cannot prove {source} {version} from the signed Ubuntu archive chain: '
            f'{current_clause}; Launchpad lists it in the primary archive '
            f'for series {series}, but {"; ".join(window_problems)}; failing rather than guessing a snapshot time'
            f'{pagination_clause}'
        )
    raise Refused(
        f'cannot prove {source} {version} through the Ubuntu snapshot archive (the snapshot link of the chain): '
        f'{current_clause}; no snapshot inside the Launchpad publication window verified it '
        f'({"; ".join(snapshot_problems)}){pagination_clause}'
    )


def resolve_signed_source(
    source: str, version: str, from_snapshot_only: bool = False, current_note: str = ''
) -> Resolution:
    """The first signed resolution of one source version: see
    iter_signed_resolutions for the order and the failure messages."""
    return next(iter_signed_resolutions(source, version, from_snapshot_only, current_note))


def resolution_label(resolution: Resolution) -> str:
    if resolution.timestamp is None:
        return resolution.pocket
    return f'{resolution.pocket}, snapshot {resolution.timestamp}'


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, 'rb') as f:
        for block in iter(lambda: f.read(1 << 20), b''):
            h.update(block)
    return h.hexdigest()


def dsc_files(dsc: str, source: str, version: str) -> list[tuple[str, str, int]]:
    """(name, sha256, size) of every file the .dsc lists; its Source and Version checked."""
    fields = {}
    current = None
    for line in dsc.splitlines():
        # The armor of a signed .dsc can carry its own `Version:` header.
        if line.startswith('-----BEGIN PGP SIGNATURE-----'):
            break
        if line.startswith((' ', '\t')) and current:
            fields[current].append(line.strip())
        elif ':' in line and not line.startswith('-----'):
            key, _, value = line.partition(':')
            current = key.strip().lower()
            fields[current] = [value.strip()] if value.strip() else []
        else:
            current = None
    got = (' '.join(fields.get('source', [])), ' '.join(fields.get('version', [])))
    if got != (source, version):
        raise Refused(f'the .dsc of {source} {version} is source {got[0] or "?"} {got[1] or "?"}')
    files = []
    seen_files: set[str] = set()
    for entry in fields.get('checksums-sha256', []):
        parts = entry.split()
        if len(parts) != 3 or not re.fullmatch(r'[0-9a-f]{64}', parts[0]) or not parts[1].isdigit():
            raise Refused(f'cannot read this Checksums-Sha256 line of the .dsc of {source} {version}: {entry!r}')
        if '/' in parts[2] or parts[2] in ('.', '..'):
            raise Refused(f'the .dsc of {source} {version} lists a file outside its folder: {parts[2]!r}')
        if parts[2] in seen_files:
            raise Refused(f'the .dsc of {source} {version} lists {parts[2]} twice')
        seen_files.add(parts[2])
        files.append((parts[2], parts[0], int(parts[1])))
    if not files:
        raise Refused(f'the .dsc of {source} {version} lists no file under Checksums-Sha256')
    return files


def archive_with_resolution(source: str, version: str, work: Path, resolution: Resolution) -> Path:
    """The tar of one source version under one signed resolution: its .dsc
    and every file it lists, from the directory the signed Sources stanza
    names, each checked against the signed entry or the .dsc that the
    entry verified."""
    label = resolution_label(resolution)
    name = asset_name(source, version)
    folder = work / name[: -len('.tar')]
    folder.mkdir()
    dsc_name = f'{source}_{version.split(":", 1)[-1]}.dsc'
    directory_url = f'{resolution.root}/{resolution.directory}'
    signed_dsc = resolution.checksums.get(dsc_name)
    if signed_dsc is None:
        raise Refused(
            f'the signed Sources entry for {source} {version} in {label} '
            f'does not list {dsc_name} under Checksums-Sha256'
        )
    fetch(f'{directory_url}/{dsc_name}', folder / dsc_name, what=f'the signed Ubuntu archive ({label})')
    got_sha, got_size = sha256(folder / dsc_name), (folder / dsc_name).stat().st_size
    if (got_sha, got_size) != signed_dsc:
        raise Refused(
            f'the .dsc {dsc_name} of {source} {version} is {got_size} bytes with SHA-256 {got_sha}, '
            f'the signed Sources entry in {label} says {signed_dsc[1]} bytes with {signed_dsc[0]}'
        )
    listed = dsc_files((folder / dsc_name).read_text(encoding='utf-8', errors='replace'), source, version)
    listed_names = [file_name for file_name, _want_sha, _want_size in listed]
    if len(listed_names) != len(set(listed_names)):
        raise Refused(f'the .dsc of {source} {version} lists a file twice')
    signed_files = {file_name: value for file_name, value in resolution.checksums.items() if file_name != dsc_name}
    dsc_map = {file_name: (want_sha, want_size) for file_name, want_sha, want_size in listed}
    if signed_files != dsc_map:
        if set(signed_files) != set(dsc_map):
            raise Refused(
                f'the signed Sources entry for {source} {version} in {label} and its .dsc disagree on '
                f'the files they list: Sources lists {sorted(signed_files)}, the .dsc lists {sorted(dsc_map)}'
            )
        differing = []
        for file_name in sorted(signed_files):
            signed_sha, signed_size = signed_files[file_name]
            dsc_sha, dsc_size = dsc_map[file_name]
            if signed_sha == dsc_sha and signed_size == dsc_size:
                continue
            if signed_sha != dsc_sha and signed_size != dsc_size:
                what = 'SHA-256 and size differ'
            elif signed_sha != dsc_sha:
                what = 'SHA-256 differs'
            else:
                what = 'size differs'
            differing.append(f'{file_name} ({what})')
        raise Refused(
            f'the signed Sources entry for {source} {version} in {label} and its .dsc disagree: '
            f'{"; ".join(differing)}'
        )
    names = [dsc_name]
    for file_name, want_sha, want_size in listed:
        fetch(f'{directory_url}/{file_name}', folder / file_name, what=f'the signed Ubuntu archive ({label})')
        got_sha, got_size = sha256(folder / file_name), (folder / file_name).stat().st_size
        if (got_sha, got_size) != (want_sha, want_size):
            raise Refused(
                f'{file_name} of {source} {version} is {got_size} bytes with SHA-256 {got_sha}, '
                f'the .dsc says {want_size} bytes with {want_sha}'
            )
        names.append(file_name)
    tar_path = work / name

    def plain(info: tarfile.TarInfo) -> tarfile.TarInfo:
        info.uid = info.gid = 0
        info.uname = info.gname = ''
        info.mtime = 0
        info.mode = 0o755 if info.isdir() else 0o644
        return info

    with tarfile.open(tar_path, 'w', format=tarfile.PAX_FORMAT) as tar:
        tar.add(folder, arcname=folder.name, recursive=False, filter=plain)
        for file_name in sorted(names):
            tar.add(folder / file_name, arcname=f'{folder.name}/{file_name}', filter=plain)
    shutil.rmtree(folder)
    print(f'archived {source} {version} verified by the archive signature ({label})')
    return tar_path


def clear_staging(work: Path, source: str, version: str) -> None:
    """Discard the partial staging folder (and tar, if one was started) of
    one source version, leaving `work` clean for the next resolution."""
    name = asset_name(source, version)
    shutil.rmtree(work / name[: -len('.tar')], ignore_errors=True)
    (work / name).unlink(missing_ok=True)


def archive(source: str, version: str, work: Path) -> Path:
    """The tar of one source version, proved through the signed chain. A
    signed index can remain cached while its pool stops serving its
    `.dsc` or a later file it lists, or does not serve one after the
    bounded fetch retries (HTTP 404/410, or another error status or no
    answer): then the staging folder is discarded, the exact pair moves
    on to the next signed resolution (the next matching current
    directory before Launchpad is asked at all, then the next signed
    snapshot resolution inside its publication window), and the tar is
    restarted clean, until one resolution produces a complete tar. That
    applies to the current archive (whose pool can stop serving a file
    its signed index still lists, or fail it transiently after the
    bounded retries) and to every snapshot resolution in turn. A
    signature, identity, malformed signed data, SHA-256 or size failure
    is not retried through another resolution: it refuses at once."""
    resolutions = iter_signed_resolutions(source, version)
    started = False
    sent = None
    snapshot_pool_problems: list[str] = []
    while True:
        try:
            resolution = resolutions.send(sent) if started else next(resolutions)
            started = True
        except Refused as e:
            if snapshot_pool_problems:
                raise Refused(
                    f'{e}; a signed snapshot was set aside because its pool does not serve '
                    f'a file it names ({"; ".join(snapshot_pool_problems)})'
                ) from e
            raise
        try:
            return archive_with_resolution(source, version, work, resolution)
        except (NotFound, Unavailable) as e:
            clear_staging(work, source, version)
            if resolution.timestamp is None:
                sent = (
                    f'the current index in {resolution.pocket} listed it but its pool does not serve '
                    f'a file it names ({e})'
                )
            else:
                sent = None
                snapshot_pool_problems.append(f'{resolution_label(resolution)}: {e}')


def release_by_tag(repo: str, tag: str) -> dict | None:
    """The release `tag` with its body and assets, or None when it does not exist."""
    done = gh('api', '--include', f'repos/{repo}/releases/tags/{tag}')
    status = done.stdout.split('\n', 1)[0]
    if done.returncode != 0:
        if re.match(r'^HTTP/[0-9.]+ 404(\s|$)', status):
            return None
        raise Refused(f'cannot look up the release {tag}: {status or done.stderr.strip()}')
    body = re.split(r'\r?\n\r?\n', done.stdout, maxsplit=1)
    try:
        release = json.loads(body[1]) if len(body) == 2 else None
    except json.JSONDecodeError:
        release = None
    if (
        not isinstance(release, dict)
        or release.get('tag_name') != tag
        or not isinstance(release.get('body') or '', str)
        or not isinstance(release.get('assets'), list)
        or not all(isinstance(a, dict) and isinstance(a.get('name'), str) for a in release['assets'])
    ):
        raise Refused(f'cannot read the release {tag}, its body and its assets from gh api --include')
    return release


def lookup(repo: str) -> dict | None:
    """The archive release with its body and assets, or None when it does not exist."""
    return release_by_tag(repo, TAG)


def distributed_appimage(repo: str, tag: str, built: Path, work: Path) -> Path:
    """The AppImage the release `tag` distributes: the one already published
    under the same name, downloaded, or this build's when there is none yet."""
    release = release_by_tag(repo, tag)
    if release is None or built.name not in {a['name'] for a in release['assets']}:
        return built
    folder = work / 'published'
    folder.mkdir()
    done = gh('release', 'download', tag, '--repo', repo, '--pattern', built.name, '--dir', str(folder), '--clobber')
    published = folder / built.name
    if done.returncode != 0 or not published.is_file():
        raise Refused(f'cannot download the published {built.name} of {tag}: {done.stderr.strip()}')
    print(f'{tag} already distributes {built.name}: keeping the sources of the published one, not of this rebuild')
    return published


def squashfs_offset(image: Path) -> int:
    """Where the squashfs image of a type 2 AppImage starts: the end of its
    ELF runtime, as the runtime itself computes it (appimage_get_elf_size in
    type2-runtime's runtime.c): the later of the end of the section header
    table (e_shoff + e_shentsize * e_shnum) and the end of the last section
    it lists (sh_offset + sh_size), since an ELF ends with either. Read from
    the file, never by running it."""
    with image.open('rb') as f:
        head = f.read(64)
        if len(head) < 52 or head[:4] != b'\x7fELF' or head[4] not in (1, 2) or head[5] not in (1, 2):
            raise Refused(f'{image.name} is not an ELF AppImage: cannot find its squashfs image without running it')
        order = 'little' if head[5] == 1 else 'big'
        if head[4] == 2:
            if len(head) < 64:
                raise Refused(f'{image.name} has a truncated ELF header')
            shoff, shentsize, shnum = (int.from_bytes(head[a:b], order) for a, b in ((0x28, 0x30), (0x3A, 0x3C), (0x3C, 0x3E)))
            # sh_offset and sh_size of an Elf64_Shdr.
            fields = ((0x18, 0x20), (0x20, 0x28))
        else:
            shoff, shentsize, shnum = (int.from_bytes(head[a:b], order) for a, b in ((0x20, 0x24), (0x2E, 0x30), (0x30, 0x32)))
            # sh_offset and sh_size of an Elf32_Shdr.
            fields = ((0x10, 0x14), (0x14, 0x18))
        offset = shoff + shentsize * shnum
        if shnum > 0:
            f.seek(shoff + shentsize * (shnum - 1))
            last = f.read(fields[1][1])
            if len(last) < fields[1][1]:
                raise Refused(f'{image.name} has no squashfs image at the end of its ELF runtime: cannot read its last section header')
            sh_offset, sh_size = (int.from_bytes(last[a:b], order) for a, b in fields)
            offset = max(offset, sh_offset + sh_size)
        f.seek(offset)
        if offset <= 0 or f.read(4) != b'hsqs':
            raise Refused(f'{image.name} has no squashfs image at the end of its ELF runtime (offset {offset})')
    return offset


def extract_list(image: Path, work: Path) -> Path:
    """LIST_IN_APPIMAGE from the squashfs image of `image`, extracted with
    unsquashfs: the AppImage is not run. unsquashfs gets only PATH and a
    locale, so no token of this job reaches it, and the list must be a
    regular file of the image at its own path: a symbolic link, the list's or
    a folder's above it, would make this job read a file of the runner
    instead."""
    offset = squashfs_offset(image)
    # unsquashfs runs in `work`: a path relative to this job's folder (the
    # workflow passes release-assets/appimage) would name nothing there.
    image, work = image.absolute(), work.absolute()
    unsquashfs = shutil.which('unsquashfs')
    if unsquashfs is None:
        raise Refused('unsquashfs (squashfs-tools) is not installed: the list is read from the AppImage without running it')
    root = work / 'squashfs-root'
    extracted = subprocess.run(
        [unsquashfs, '-no-xattrs', '-o', str(offset), '-d', str(root), str(image), LIST_IN_APPIMAGE],
        cwd=work, capture_output=True, text=True,
        env={'PATH': os.environ.get('PATH', os.defpath), 'LC_ALL': 'C'},
    )
    list_path = root / LIST_IN_APPIMAGE
    try:
        inside = list_path.resolve() == root.resolve() / LIST_IN_APPIMAGE
    except (OSError, RuntimeError):  # a loop of symbolic links
        inside = False
    if extracted.returncode != 0 or not inside or not list_path.is_file():
        detail = extracted.stderr.strip() if extracted.returncode != 0 else 'it is not a regular file of the image'
        raise Refused(f'cannot extract {LIST_IN_APPIMAGE} from {image.name}: {detail}')
    return list_path


def read_state(body: str) -> list[dict] | None:
    """The record in the release body, or None when the body has none."""
    start = body.find(STATE_OPEN)
    if start < 0:
        return None
    end = body.find(STATE_CLOSE, start)
    try:
        if end < 0:
            raise ValueError('the record has no end')
        entries = json.loads(body[start + len(STATE_OPEN):end])
        if not isinstance(entries, list):
            raise ValueError('the record is not a list')
        for e in entries:
            if not isinstance(e, dict) or set(e) != set(ENTRY_KEYS):
                raise ValueError(f'an entry does not have exactly {ENTRY_KEYS}: {e!r}')
            if not all(isinstance(e[k], str) for k in ENTRY_KEYS if k != 'size') or not isinstance(e['size'], int):
                raise ValueError(f'an entry has a field of the wrong type: {e!r}')
            dt.date.fromisoformat(e['last_release_date'])
    except ValueError as e:
        raise Refused(f'cannot read the record in the body of the release {TAG}: {e}') from e
    return entries


def render_body(entries: list[dict]) -> str:
    state = json.dumps(entries, ensure_ascii=False, separators=(',', ':'), sort_keys=True)
    body = f'{NOTES}\n\n{STATE_OPEN}\n{state}\n{STATE_CLOSE}\n'
    if len(body) > BODY_LIMIT:
        raise Refused(f'the record of the release {TAG} is {len(body)} characters, over the {BODY_LIMIT} a release body takes')
    return body


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print('usage: archive-appimage-sources.py <folder with the AppImage> <AeroFTP version>', file=sys.stderr)
        return 2
    folder, version = Path(argv[1]), argv[2]
    repo = os.environ['GITHUB_REPOSITORY']
    appimages = sorted(folder.glob('*.AppImage')) if folder.is_dir() else []
    if not appimages:
        print(f'No AppImage in {folder}: this release names no source archive, nothing to keep')
        return 0
    if len(appimages) > 1:
        raise Refused(f'more than one AppImage in {folder}: {[a.name for a in appimages]}')
    if shutil.which('unsquashfs') is None:
        raise Refused('unsquashfs (squashfs-tools) is not installed: the list is read from the AppImage without running it')
    when = today()
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        source = distributed_appimage(repo, os.environ['GITHUB_REF_NAME'], appimages[0], work)
        list_path = extract_list(source, work)
        needed = bundled_sources(list_path.read_text(encoding='utf-8'))

        release = lookup(repo)
        if release is None:
            notes = work / 'notes.md'
            notes.write_text(render_body([]), encoding='utf-8')
            created = gh(
                'release', 'create', TAG, '--repo', repo, '--target', os.environ['GITHUB_SHA'],
                '--title', 'Source of the libraries the AppImage bundles', '--notes-file', str(notes),
                '--prerelease', '--latest=false',
            )
            if created.returncode != 0:
                raise Refused(f'cannot create the release {TAG}: {created.stderr.strip()}')
            release = lookup(repo)
            if release is None:
                raise Refused(f'the release {TAG} is not there after its creation')
        state = read_state(release.get('body') or '')
        sizes = {a['name']: a.get('size') for a in release['assets']}
        if state is None:
            if any(name.endswith('.tar') for name in sizes):
                raise Refused(f'the release {TAG} has source assets but its body has no record: cannot tell which source each one is')
            state = []
        entries = {(e['source'], e['version']): e for e in state}

        taken = {e['asset']: key for key, e in entries.items()}
        for key in needed:
            name = asset_name(*key)
            if taken.get(name, key) != key:
                raise Refused(f'{key[0]} {key[1]} and {taken[name][0]} {taken[name][1]} would share the asset name {name}')
            taken[name] = key

        # A kept version the release lost goes back, whether this AppImage
        # bundles it or only an earlier one still within its three years.
        missing = set()
        for key, e in entries.items():
            expiring = key not in needed and dt.date.fromisoformat(e['last_release_date']) + KEEP_AFTER_LAST_RELEASE < when
            if not expiring and sizes.get(e['asset']) != e['size']:
                print(f'::warning::the release {TAG} does not hold {e["asset"]} at {e["size"]} bytes; archiving {key[0]} {key[1]} again')
                missing.add(key)

        uploaded = 0
        for key in sorted((set(needed) - set(entries)) | missing):
            tar_path = archive(key[0], key[1], work)
            done = gh('release', 'upload', TAG, str(tar_path), '--repo', repo, '--clobber')
            if done.returncode != 0:
                raise Refused(f'cannot upload {tar_path.name} to the release {TAG}: {done.stderr.strip()}')
            entry = entries.get(key) or {'first_release': version, 'last_release': version, 'last_release_date': when.isoformat()}
            entry.update(source=key[0], version=key[1], asset=tar_path.name, sha256=sha256(tar_path), size=tar_path.stat().st_size)
            entries[key] = entry
            tar_path.unlink()
            uploaded += 1
        for key in needed:
            entries[key].update(last_release=version, last_release_date=when.isoformat())

        expired = sorted(
            key for key, e in entries.items()
            if dt.date.fromisoformat(e['last_release_date']) + KEEP_AFTER_LAST_RELEASE < when
        )
        for key in expired:
            del entries[key]
        record = [{k: entries[key][k] for k in ENTRY_KEYS} for key in sorted(entries)]

        # The record first, in one request: from here on it names only assets
        # that are there. Then the assets it no longer names go.
        notes = work / 'notes.md'
        notes.write_text(render_body(record), encoding='utf-8')
        done = gh('release', 'edit', TAG, '--repo', repo, '--notes-file', str(notes))
        if done.returncode != 0:
            raise Refused(f'cannot write the record to the release {TAG}: {done.stderr.strip()}')
        named = {e['asset'] for e in record}
        stale = sorted(name for name in sizes if name.endswith('.tar') and name not in named)
        for name in stale:
            done = gh('release', 'delete-asset', TAG, name, '--repo', repo, '--yes')
            if done.returncode != 0:
                raise Refused(f'cannot delete {name}, which the record no longer names, from the release {TAG}: {done.stderr.strip()}')
        (work / MANIFEST).write_text(
            json.dumps({'about': NOTES, 'sources': record}, indent=2, ensure_ascii=False) + '\n', encoding='utf-8'
        )
        done = gh('release', 'upload', TAG, str(work / MANIFEST), '--repo', repo, '--clobber')
        if done.returncode != 0:
            raise Refused(f'cannot upload {MANIFEST} to the release {TAG}: {done.stderr.strip()}')

        # What the release holds now, read back: the record as written, every
        # asset it names at its size, and its copy for people.
        final = lookup(repo)
        if final is None or read_state(final.get('body') or '') != record:
            raise Refused(f'the body of the release {TAG} does not hold the record just written')
        held = {a['name']: a.get('size') for a in final['assets']}
        for e in record:
            if held.get(e['asset']) != e['size']:
                raise Refused(
                    f'the release {TAG} does not hold {e["asset"]} at {e["size"]} bytes after the upload '
                    f'(it has {held.get(e["asset"], "no such asset")})'
                )
        if MANIFEST not in held:
            raise Refused(f'the release {TAG} has no {MANIFEST} after the upload')
    print(
        f'Source archive {TAG}: {len(needed)} source versions bundled by AeroFTP {version}, '
        f'{uploaded} uploaded, {len(record)} kept, {len(stale)} deleted'
    )
    return 0


if __name__ == '__main__':
    try:
        sys.exit(main(sys.argv))
    except Refused as e:
        print(f'::error::{e}', file=sys.stderr)
        sys.exit(1)
