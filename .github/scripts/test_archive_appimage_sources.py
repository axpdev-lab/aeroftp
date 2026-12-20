"""Exercise scripts/archive-appimage-sources.py with a stub gh, a stub AppImage
and a stub signed Ubuntu archive.

The AppImage's written offer promises the source of each bundled library for
at least three years, and names the release `appimage-sources` that keeps it.
The publish job runs the script before it publishes: a source it could not
keep, or a release it could not read back, must stop the job, never pass.

The stub gh keeps the release in a folder (one file per asset, plus
release.json). The stub fetch serves an archive root laid out as the real
one (dists/<pocket>/InRelease, dists/<pocket>/<component>/source/Sources.xz
and pool/<component>/<prefix>/<source>/<file>), a snapshot tree keyed by
the timestamp in the URL (snapshot/<timestamp>/...), and the Launchpad
getPublishedSources API metadata. A throwaway ed25519 key generated for the
test class in a temporary GNUPGHOME clear-signs every fixture InRelease;
its exported public keyring reaches the script through
AEROFTP_ARCHIVE_KEYRING, and a second throwaway key signs the bad-signature
fixture. The key never enters the repository. The AppImage is never run: a
stub AppImage is an ELF header followed by a stub squashfs image that names the list
a test gives it, which the stub unsquashfs extracts at the offset the script
reads from the ELF header. One test extracts a real squashfs image with the real
unsquashfs when squashfs-tools is installed.
"""

from pathlib import Path
import datetime as dt
import hashlib
import http.client
import importlib.util
import io
import json
import lzma
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import urllib.parse


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'scripts/archive-appimage-sources.py'
REPO = 'axpdev-lab/aeroftp'

HEADER = (
    'Libraries this AppImage bundles. Each line: the library, ...\n'
    'The terms of each package are in usr/share/doc/<package>/copyright.\n'
    'Written offer: for at least three years ...\n'
    '\n'
)

STUB_GH = r'''#!/usr/bin/env python3
import json, os, shutil, sys
state = os.environ['STUB_STATE']
log = os.path.join(state, 'calls.log')
with open(log, 'a') as f:
    f.write(json.dumps(sys.argv[1:]) + '\n')
rel = os.path.join(state, 'release.json')
assets = os.path.join(state, 'assets')
fail = os.environ.get('STUB_FAIL', '')
args = sys.argv[1:]

def release():
    with open(rel) as f:
        r = json.load(f)
    r['assets'] = [{'name': n, 'size': os.path.getsize(os.path.join(assets, n))} for n in sorted(os.listdir(assets))]
    return r

tags = os.path.join(state, 'tags')
if args[:2] == ['api', '--include'] and not args[2].endswith('/releases/tags/appimage-sources'):
    # The AeroFTP release of the tag being published: state/tags/<tag>/ holds
    # its assets when it already exists.
    tag = args[2].rsplit('/', 1)[-1]
    if fail == 'tag-lookup':
        print('HTTP/2.0 502 Bad Gateway\nContent-Type: application/json\r\n\r\n{"message":"Bad Gateway"}')
        sys.exit(1)
    folder = os.path.join(tags, tag)
    if not os.path.isdir(folder):
        print('HTTP/2.0 404 Not Found\nContent-Type: application/json; charset=utf-8\r\n\r\n{"message":"Not Found","status":"404"}')
        sys.exit(1)
    r = {'tag_name': tag, 'body': '', 'assets': [{'name': n} for n in sorted(os.listdir(folder))]}
    print('HTTP/2.0 200 OK\nContent-Type: application/json; charset=utf-8\r\n\r\n' + json.dumps(r))
    sys.exit(0)
if args[:2] == ['release', 'download'] and args[2] != 'appimage-sources':
    if fail == 'tag-download':
        print('download refused', file=sys.stderr)
        sys.exit(1)
    name = args[args.index('--pattern') + 1]
    shutil.copyfile(os.path.join(tags, args[2], name), os.path.join(args[args.index('--dir') + 1], name))
    sys.exit(0)
if args[:2] == ['api', '--include']:
    if fail == 'lookup':
        print('HTTP/2.0 502 Bad Gateway\nContent-Type: application/json\r\n\r\n{"message":"Bad Gateway"}')
        sys.exit(1)
    if not os.path.exists(rel):
        print('HTTP/2.0 404 Not Found\nContent-Type: application/json; charset=utf-8\r\n\r\n{"message":"Not Found","status":"404"}')
        sys.exit(1)
    print('HTTP/2.0 200 OK\nContent-Type: application/json; charset=utf-8\r\nServer: github.com\r\n\r\n' + json.dumps(release()))
    sys.exit(0)
if args[:2] == ['release', 'create']:
    os.makedirs(assets, exist_ok=True)
    with open(args[args.index('--notes-file') + 1]) as f:
        body = f.read()
    with open(rel, 'w') as f:
        json.dump({'tag_name': args[2], 'prerelease': '--prerelease' in args, 'latest': '--latest=false' not in args, 'body': body}, f)
    sys.exit(0)
if args[:2] == ['release', 'edit']:
    if fail == 'edit':
        print('edit refused', file=sys.stderr)
        sys.exit(1)
    r = json.load(open(rel))
    with open(args[args.index('--notes-file') + 1]) as f:
        if fail != 'edit-lost':  # answers 0 and keeps the old body
            r['body'] = f.read()
    with open(rel, 'w') as f:
        json.dump(r, f)
    sys.exit(0)
if args[:2] == ['release', 'download']:
    name = args[args.index('--pattern') + 1]
    shutil.copyfile(os.path.join(assets, name), os.path.join(args[args.index('--dir') + 1], name))
    sys.exit(0)
if args[:2] == ['release', 'upload']:
    if fail == 'upload':
        print('upload refused', file=sys.stderr)
        sys.exit(1)
    if fail == 'manifest' and os.path.basename(args[3]) == 'SOURCES.json':
        # gh --clobber deletes the asset first, then the upload fails.
        if os.path.exists(os.path.join(assets, 'SOURCES.json')):
            os.remove(os.path.join(assets, 'SOURCES.json'))
        print('upload refused', file=sys.stderr)
        sys.exit(1)
    name = os.path.basename(args[3])
    if fail == 'manifest-lost' and name == 'SOURCES.json':
        sys.exit(0)  # answers 0 and stores nothing
    if fail == 'rename':
        name = name.replace('_', '.')  # as a host that rewrites asset names would
    shutil.copyfile(args[3], os.path.join(assets, name))
    sys.exit(0)
if args[:2] == ['release', 'delete-asset']:
    os.remove(os.path.join(assets, args[3]))
    sys.exit(0)
print('unexpected gh call: ' + ' '.join(args), file=sys.stderr)
sys.exit(2)
'''

STUB_FETCH = r'''#!/usr/bin/env python3
import json, os, shutil, sys, urllib.parse
url, out = sys.argv[1], sys.argv[2]
archive, snapshot = os.environ['STUB_ARCHIVE'], os.environ['STUB_SNAPSHOT']
fetched = os.environ.get('STUB_FETCHED')
if fetched:
    with open(fetched, 'a') as f:
        f.write(url + '\n')
# A hang file holds one substring per line: a URL that contains one answers 000.
hang = os.environ.get('STUB_HANG', '')
if hang and os.path.isfile(hang):
    with open(hang) as f:
        if any(line.strip() and line.strip() in url for line in f):
            print('000')
            sys.exit(0)
# A down file holds "<count> <substring>": that many matching tries answer 502.
down = os.environ.get('STUB_DOWN', '')
if down and os.path.isfile(down):
    with open(down) as f:
        parts = f.read().split(None, 1)
    count = int(parts[0]) if parts and parts[0].isdigit() else 0
    match = parts[1].strip() if len(parts) > 1 else ''
    if count > 0 and match in url:
        with open(down, 'w') as f:
            f.write(f'{count - 1} {match}\n')
        print('502')
        sys.exit(0)

def serve(local):
    if os.path.isfile(local):
        parent = os.path.dirname(out)
        if parent:
            os.makedirs(parent, exist_ok=True)
        shutil.copyfile(local, out)
        print('200')
    else:
        print('404')

prefix = 'https://archive.ubuntu.com/ubuntu/'
if url.startswith(prefix):
    serve(os.path.join(archive, url[len(prefix):]))
elif url.startswith('https://snapshot.ubuntu.com/ubuntu/'):
    serve(os.path.join(snapshot, url[len('https://snapshot.ubuntu.com/ubuntu/'):]))
elif url.startswith('https://api.launchpad.net/'):
    split = urllib.parse.urlsplit(url)
    params = urllib.parse.parse_qs(split.query)
    source = params.get('source_name', [''])[0]
    version = params.get('version', [''])[0]
    api_file = os.environ.get('STUB_LAUNCHPAD_API', '')
    entries = []
    if api_file and os.path.isfile(api_file):
        with open(api_file) as f:
            entries = json.load(f)
    chosen = [e for e in entries if e.get('source_package_name') == source and e.get('source_package_version') == version]
    # STUB_LAUNCHPAD_PAGE_SIZE pages the chosen entries by ws.start and
    # links each page to the next with next_collection_link, as the real
    # API does; unset (or 0) serves every chosen entry on one page.
    try:
        page_size = int(os.environ.get('STUB_LAUNCHPAD_PAGE_SIZE', '0'))
    except ValueError:
        page_size = 0
    try:
        start = int(params.get('ws.start', ['0'])[0])
    except ValueError:
        start = 0
    if start < 0:
        start = 0
    # STUB_LAUNCHPAD_RAW_PAGE serves the named file verbatim on every page
    # after the first (ws.start >= 1), so an unreadable later page can be
    # simulated, for example a document nested beyond json's limit.
    raw_page = os.environ.get('STUB_LAUNCHPAD_RAW_PAGE', '')
    if raw_page and os.path.isfile(raw_page) and start > 0:
        parent = os.path.dirname(out)
        if parent:
            os.makedirs(parent, exist_ok=True)
        shutil.copyfile(raw_page, out)
        print('200')
        sys.exit(0)
    page_entries = chosen[start:start + page_size] if page_size > 0 else chosen[start:]
    answer = {'total_size': len(chosen), 'entries': page_entries}
    if page_size > 0 and start + page_size < len(chosen):
        query = [(k, v) for k, v in urllib.parse.parse_qsl(split.query, keep_blank_values=True) if k != 'ws.start']
        query.append(('ws.start', str(start + page_size)))
        answer['next_collection_link'] = urllib.parse.urlunsplit(
            (split.scheme, split.netloc, split.path, urllib.parse.urlencode(query), split.fragment)
        )
    # STUB_LAUNCHPAD_MALFORMED_NEXT_LINK replaces the first page's
    # next_collection_link with the given value, so a malformed link
    # fixture needs no page size and no entries.
    malformed_link = os.environ.get('STUB_LAUNCHPAD_MALFORMED_NEXT_LINK', '')
    if malformed_link and start == 0:
        answer['next_collection_link'] = malformed_link
    parent = os.path.dirname(out)
    if parent:
        os.makedirs(parent, exist_ok=True)
    with open(out, 'w') as f:
        json.dump(answer, f)
    print('200')
else:
    print('404')
'''

# unsquashfs as the script runs it: `-no-xattrs -o <offset> -d <folder>
# <image> <path>`. The image at the offset is `hsqs` and the name of a list
# next to the state folder; the stub writes that list at <folder>/<path>. It
# reads nothing from its environment (the script gives it only PATH and a
# locale) and records the environment it got, and every call, in the state.
STUB_UNSQUASHFS = r'''#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.dirname(os.path.realpath(sys.argv[0])))
state = os.path.join(here, 'state')
with open(os.path.join(state, 'unsquashfs.log'), 'a') as f:
    f.write(json.dumps({'argv': sys.argv[1:], 'env': dict(os.environ)}) + '\n')
args = sys.argv[1:]
if args[0] != '-no-xattrs' or args[1] != '-o' or args[3] != '-d' or len(args) != 7:
    print('unexpected unsquashfs call: ' + ' '.join(args), file=sys.stderr)
    sys.exit(2)
offset, dest, image, path = int(args[2]), args[4], args[5], args[6]
with open(image, 'rb') as f:
    f.seek(offset)
    data = f.read()
if data[:4] != b'hsqs':
    print("Can't find a SQUASHFS superblock on " + image, file=sys.stderr)
    sys.exit(1)
kind, _, name = data[4:].decode().strip().partition(' ')
os.makedirs(os.path.join(dest, os.path.dirname(path)))
if kind == 'symlink':
    os.symlink(name, os.path.join(dest, path))
else:
    with open(os.path.join(here, name), 'rb') as src, open(os.path.join(dest, path), 'wb') as out:
        out.write(src.read())
'''


def elf_header(shoff, shentsize, shnum, bits=64, order='little'):
    """An ELF header whose section header table ends at shoff + shentsize * shnum."""
    if bits == 64:
        head = bytearray(64)
        head[0x28:0x30] = shoff.to_bytes(8, order)
        head[0x3A:0x3C] = shentsize.to_bytes(2, order)
        head[0x3C:0x3E] = shnum.to_bytes(2, order)
    else:
        head = bytearray(52)
        head[0x20:0x24] = shoff.to_bytes(4, order)
        head[0x2E:0x30] = shentsize.to_bytes(2, order)
        head[0x30:0x32] = shnum.to_bytes(2, order)
    head[:4] = b'\x7fELF'
    head[4] = 2 if bits == 64 else 1
    head[5] = 1 if order == 'little' else 2
    return bytes(head)


def stub_appimage(payload, bits=64, order='little'):
    """An AppImage of an ELF header, its section header table and a stub
    squashfs image: `payload` is `file <list>` or `symlink <target>`."""
    size = 64 if bits == 64 else 52
    return elf_header(size, 64, 3, bits, order) + bytes(64 * 3) + b'hsqs' + payload.encode() + b'\n'


# The AppImage of this build, and the one a release already distributes,
# each with its own list.
STUB_APPIMAGE = stub_appimage('file BUNDLED-LIBRARIES.txt')
STUB_PUBLISHED_APPIMAGE = stub_appimage('file PUBLISHED-BUNDLED-LIBRARIES.txt')


def sha(data):
    return hashlib.sha256(data).hexdigest()


SIGNERS = {
    'good': ('Good Archive', 'good-archive@example.invalid'),
    'bad': ('Bad Archive', 'bad-archive@example.invalid'),
}


# No class-level skip for gpg, gpgv or xz: the Checks runner supplies them,
# so their absence must fail visibly here rather than pass by skipping the
# whole class.
def make_signing_fixture(add_cleanup):
    """Create the throwaway gpg home, signing keys and archive keyring.

    `add_cleanup` is the caller's addClassCleanup: both cleanups are
    registered before the key export, so a failed export (setUpClass
    raises, unittest never calls tearDownClass) still releases the
    temporary gnupg home and kills the agent.
    """
    gnupg_tmp = tempfile.TemporaryDirectory()
    add_cleanup(gnupg_tmp.cleanup)
    gnupg_home = Path(gnupg_tmp.name) / 'gnupg'
    gnupg_home.mkdir()
    gnupg_home.chmod(0o700)

    def kill_gpg_agent():
        subprocess.run(
            ['gpg-connect-agent', 'killagent', '/bye'], capture_output=True,
            env={**os.environ, 'GNUPGHOME': str(gnupg_home)},
        )

    add_cleanup(kill_gpg_agent)
    for real, email in SIGNERS.values():
        done = subprocess.run(
            ['gpg', '--batch', '--pinentry-mode', 'loopback', '--passphrase', '',
             '--homedir', str(gnupg_home), '--quick-generate-key',
             f'{real} <{email}>', 'ed25519', 'sign', 'never'],
            capture_output=True, text=True,
        )
        if done.returncode != 0:
            raise AssertionError(f'cannot generate a throwaway signing key: {done.stderr.strip()}')
    exported = subprocess.run(
        ['gpg', '--batch', '--homedir', str(gnupg_home), '--export', SIGNERS['good'][1]],
        capture_output=True, check=True,
    )
    # Only the good key is in the keyring the script is given: an
    # InRelease signed with the bad key must not verify.
    keyring = Path(gnupg_tmp.name) / 'ubuntu-archive-keyring.gpg'
    keyring.write_bytes(exported.stdout)
    return gnupg_tmp, gnupg_home, keyring


class ArchiveAppImageSources(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        missing = [tool for tool in ('gpg', 'gpgv', 'xz') if not shutil.which(tool)]
        if missing:
            raise AssertionError(
                'gpg, gpgv and xz are required to sign and verify the fixture archive; '
                f'missing: {", ".join(missing)}'
            )
        cls.gnupg_tmp, cls.gnupg_home, cls.keyring = make_signing_fixture(cls.addClassCleanup)

    def test_a_failed_key_export_still_releases_the_fixture(self):
        # The export is the last fallible step of make_signing_fixture; when
        # it fails, both cleanups must already be registered, and running
        # them (LIFO, as addClassCleanup does) must really release the
        # temporary gnupg home: unittest skips tearDownClass after a failed
        # setUpClass, so this is the only thing that kills the agent.
        import unittest.mock
        registered = []
        created = []
        real_run = subprocess.run
        real_td = tempfile.TemporaryDirectory

        agent_homes = []

        def failing_run(cmd, *args, **kwargs):
            if '--export' in cmd:
                raise subprocess.CalledProcessError(2, cmd, stderr='forced export failure')
            if cmd and cmd[0] == 'gpg-connect-agent':
                # Record the target home, then let the real shutdown run:
                # removing the temporary home alone does not prove the
                # agent stopped.
                agent_homes.append(kwargs.get('env', {}).get('GNUPGHOME'))
                return real_run(cmd, *args, **kwargs)
            return real_run(cmd, *args, **kwargs)

        def spy_td(*args, **kwargs):
            td = real_td(*args, **kwargs)
            created.append(td.name)
            return td

        with unittest.mock.patch('subprocess.run', failing_run), \
                unittest.mock.patch('tempfile.TemporaryDirectory', spy_td):
            try:
                with self.assertRaises(subprocess.CalledProcessError):
                    make_signing_fixture(registered.append)
                self.assertEqual(len(registered), 2, "tmp cleanup and agent kill must be registered before the export")
                self.assertEqual(len(created), 1)
            finally:
                # The cleanups run even when an assertion above fails.
                for fn in reversed(registered):
                    fn()
            self.assertFalse(os.path.exists(created[0]), "the cleanups must release the temporary gnupg home")
            self.assertEqual(agent_homes, [str(Path(created[0]) / 'gnupg')], "the agent kill must target the fixture GNUPGHOME, not the ambient one")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.state = self.dir / 'state'
        self.state.mkdir()
        self.archive = self.dir / 'archive'
        self.archive.mkdir()
        self.snapshot = self.dir / 'snapshot'
        self.snapshot.mkdir()
        self.hang = self.dir / 'hang'
        self.down = self.dir / 'down'
        self.launchpad_api = self.dir / 'launchpad-api.json'
        self.launchpad_api.write_text('[]')
        self.launchpad_entries = []
        # {(pocket, component, source, version): entry} for each archive
        # root. An entry holds its signed Directory, the files of the
        # version and the .dsc name: refresh_indexes rebuilds Sources.xz
        # and the signed InRelease from it.
        self.current_registry = {}
        self.snapshot_registries = {}
        self.os_release = self.dir / 'os-release'
        self.os_release.write_text('NAME="Ubuntu"\nVERSION_CODENAME=jammy\n')
        self.bin = self.dir / 'bin'
        self.bin.mkdir()
        for name, body in (('gh', STUB_GH), ('fetch', STUB_FETCH), ('unsquashfs', STUB_UNSQUASHFS)):
            (self.bin / name).write_text(body)
            (self.bin / name).chmod(0o755)
        self.release_dir = self.dir / 'release-assets' / 'appimage'
        self.release_dir.mkdir(parents=True)
        self.appimage = self.release_dir / 'AeroFTP_9.8.7_amd64.AppImage'
        self.appimage.write_bytes(STUB_APPIMAGE)  # 0644: never run
        self.list = self.dir / 'BUNDLED-LIBRARIES.txt'

    def tearDown(self):
        self.tmp.cleanup()

    def dsc_text(self, source, version, files, dsc_source=None, dsc_version=None, signed=False):
        lines = [
            f'Format: 3.0 (quilt)',
            f'Source: {dsc_source or source}',
            f'Version: {dsc_version or version}',
            'Checksums-Sha256:',
            *[f' {sha(data)} {len(data)} {name}' for name, data in files.items()],
        ]
        body = '\n'.join(lines) + '\n'
        if signed:
            body = (
                '-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA512\n\n' + body
                + '\n-----BEGIN PGP SIGNATURE-----\nVersion: GnuPG v1\n\niQIcBAEBCgAGBQJ\n-----END PGP SIGNATURE-----\n'
            )
        return body

    def pool_directory(self, source, component):
        prefix = source[:4] if source.startswith('lib') and len(source) > 3 else source[0]
        return f'pool/{component}/{prefix}/{source}'

    def register_source(self, root, registry, source, version, files, pocket, component,
                          dsc_source=None, dsc_version=None, dsc_signed=False):
        """One source version in one archive root: its files and .dsc in the
        pool directory the signed stanza will name, listed in the registry
        refresh_indexes signs. The .dsc fixture may itself be clear-signed
        text; the script reads it as the pool publishes it."""
        directory = self.pool_directory(source, component)
        folder = root / directory
        folder.mkdir(parents=True, exist_ok=True)
        for name, data in files.items():
            (folder / name).write_bytes(data)
        dsc_name = f'{source}_{version.split(":", 1)[-1]}.dsc'
        dsc_body = self.dsc_text(source, version, files, dsc_source, dsc_version, dsc_signed).encode()
        (folder / dsc_name).write_bytes(dsc_body)
        checksums = {name: (sha(data), len(data)) for name, data in files.items()}
        checksums[dsc_name] = (sha(dsc_body), len(dsc_body))
        registry[(pocket, component, source, version)] = {
            'directory': directory,
            'dsc_name': dsc_name,
            'checksums': checksums,
        }

    def sign_inrelease(self, cleartext, signed_path, signer='good'):
        done = subprocess.run(
            ['gpg', '--batch', '--yes', '--pinentry-mode', 'loopback', '--passphrase', '',
             '--homedir', str(self.gnupg_home),
             '--local-user', SIGNERS[signer][1], '--clearsign', '--output', str(signed_path), str(cleartext)],
            capture_output=True, text=True,
            env={**os.environ, 'GNUPGHOME': str(self.gnupg_home)},
        )
        if done.returncode != 0:
            raise AssertionError(f'cannot clear-sign a fixture InRelease: {done.stderr}')

    def refresh_indexes(self, root, registry, signer='good', wrong_signed_hash_pocket=None,
                        wrong_signed_size_pocket=None, acquire_by_hash_pockets=(),
                        signed_suite=None, signed_codename=None,
                        repeated_package_sources=(), empty_package_sources=()):
        """Rebuild every Sources.xz and InRelease of one archive root from
        its registry, then clear-sign the InRelease files. The cleartext
        carries the real Ubuntu identity fields: Suite is the pocket and
        Codename its base series, unless signed_suite/signed_codename say
        otherwise. With wrong_signed_hash_pocket, that pocket's signed
        SHA-256 for its first Sources.xz is wrong while its signed size
        stays right; with wrong_signed_size_pocket its signed size is one
        too large while the digest stays right: in both the signature
        stays valid, the entry it carries is wrong. For a pocket in
        acquire_by_hash_pockets the cleartext advertises Acquire-By-Hash:
        yes and the same body is also served under its by-hash path."""
        pockets = {}
        for (pocket, component, source, version), entry in sorted(registry.items()):
            pockets.setdefault(pocket, {}).setdefault(component, []).append((source, version, entry))
        scratch = self.dir / f'refresh-{root.name}'
        scratch.mkdir(exist_ok=True)
        for pocket, components in pockets.items():
            hashes = []
            for component, stanzas in sorted(components.items()):
                lines = []
                for source, version, entry in sorted(stanzas):
                    # repeated_package_sources adds a second Package line
                    # (a malformed stanza naming the pair twice);
                    # empty_package_sources emits an empty Package field.
                    lines += [
                        f'Package: {source}' if source not in empty_package_sources else 'Package:',
                        f'Version: {version}',
                        f'Directory: {entry["directory"]}',
                        'Checksums-Sha256:',
                        *[f' {digest} {size} {name}' for name, (digest, size) in sorted(entry['checksums'].items())],
                        *( [f'Package: other-{source}'] if source in repeated_package_sources else [] ),
                        '',
                    ]
                sources = root / 'dists' / pocket / component / 'source'
                sources.mkdir(parents=True, exist_ok=True)
                body = lzma.compress(('\n'.join(lines) + '\n').encode(), format=lzma.FORMAT_XZ)
                (sources / 'Sources.xz').write_bytes(body)
                if pocket in acquire_by_hash_pockets:
                    by_hash = sources / 'by-hash' / 'SHA256' / sha(body)
                    by_hash.parent.mkdir(parents=True, exist_ok=True)
                    by_hash.write_bytes(body)
                hashes.append((sha(body), len(body), f'{component}/source/Sources.xz'))
            hashes.sort(key=lambda item: item[2])
            if pocket == wrong_signed_hash_pocket and hashes:
                digest, size, path = hashes[0]
                hashes[0] = (('0' if digest[0] != '0' else '1') + digest[1:], size, path)
            if pocket == wrong_signed_size_pocket and hashes:
                digest, size, path = hashes[0]
                hashes[0] = (digest, size + 1, path)
            codename = pocket.removesuffix('-updates').removesuffix('-security')
            clear = [
                'Origin: Ubuntu', 'Label: Ubuntu',
                f'Suite: {signed_suite or pocket}', f'Codename: {signed_codename or codename}',
                *(["Acquire-By-Hash: yes"] if pocket in acquire_by_hash_pockets else []),
                'Date: Mon, 01 Jan 2024 00:00:00 UTC', 'SHA256:',
                *[f' {digest} {size} {path}' for digest, size, path in hashes],
                '',
            ]
            clear_path = scratch / f'InRelease.{pocket}.cleartext'
            clear_path.write_text('\n'.join(clear) + '\n')
            signed_path = root / 'dists' / pocket / 'InRelease'
            signed_path.parent.mkdir(parents=True, exist_ok=True)
            self.sign_inrelease(clear_path, signed_path, signer)

    def refresh_current(self, **kwargs):
        self.refresh_indexes(self.archive, self.current_registry, **kwargs)

    def publish_source(self, source, version, files, pocket='jammy', component='main',
                       dsc_source=None, dsc_version=None, signed=False, acquire_by_hash=False):
        """A source version in the current stub archive: its .dsc lists
        files {name: bytes}, and the signed indexes name them."""
        self.register_source(
            self.archive, self.current_registry, source, version, files, pocket, component,
            dsc_source, dsc_version, signed,
        )
        self.refresh_current(
            acquire_by_hash_pockets=(pocket,) if acquire_by_hash else (),
        )

    def publish_snapshot(self, source, version, files, timestamp, pocket='jammy-updates', component='main'):
        """A source version that only a signed snapshot at `timestamp` lists."""
        registry = self.snapshot_registries.setdefault(timestamp, {})
        self.register_source(self.snapshot / timestamp, registry, source, version, files, pocket, component)
        self.refresh_indexes(self.snapshot / timestamp, registry)

    def current_entry(self, source, version, pocket='jammy', component='main'):
        return self.current_registry[(pocket, component, source, version)]

    def pool_file(self, source, name, component='main', root=None):
        return (root or self.archive) / self.pool_directory(source, component) / name

    def launchpad_publication(self, source, version, series='jammy', pocket='Updates', status='Superseded',
                              date_published='2024-01-01T00:00:00+00:00', date_superseded='2024-02-01T00:00:00+00:00',
                              component='main', date_removed=None):
        """One getPublishedSources entry the stub API answers with."""
        entry = {
            'source_package_name': source,
            'source_package_version': version,
            'status': status,
            'pocket': pocket,
            'component_name': component,
            'date_published': date_published,
            'date_superseded': date_superseded,
            'distro_series_link': f'https://api.launchpad.net/1.0/ubuntu/{series}',
            'archive_link': 'https://api.launchpad.net/1.0/ubuntu/+archive/primary',
        }
        if date_removed is not None:
            entry['date_removed'] = date_removed
        self.launchpad_entries.append(entry)
        self.launchpad_api.write_text(json.dumps(self.launchpad_entries))

    def bundle(self, *lines):
        self.list.write_text(HEADER + ''.join(
            f'usr/lib/{lib} {pkg} 1.0 {src} {ver} https://launchpad.net/ubuntu/+source/{src}/{ver}\n'
            for lib, pkg, src, ver in lines
        ))

    def run_script(self, version='9.8.7', today='2026-11-20', folder=None, cwd=None, **env):
        # An inherited AEROFTP_SOURCE_SERIES must not leak into the child:
        # the fixture publishes only the os-release series (jammy), and a
        # developer shell exporting noble would otherwise search noble.
        # Only an explicit per-test **env override may set the series.
        child_env = {k: v for k, v in os.environ.items() if k != 'AEROFTP_SOURCE_SERIES'}
        return subprocess.run(
            ['python3', str(SCRIPT), folder or str(self.release_dir), version],
            cwd=cwd,
            env={
                **child_env,
                'PATH': f'{self.bin}:{os.environ["PATH"]}',
                'GITHUB_REPOSITORY': REPO,
                'GITHUB_REF_NAME': f'v{version}',
                'STUB_PUBLISHED_LIST': str(self.dir / 'PUBLISHED-BUNDLED-LIBRARIES.txt'),
                'GITHUB_SHA': 'a' * 40,
                'STUB_STATE': str(self.state),
                'STUB_ARCHIVE': str(self.archive),
                'STUB_SNAPSHOT': str(self.snapshot),
                'STUB_FETCHED': str(self.dir / 'fetched'),
                'STUB_HANG': str(self.hang),
                'STUB_DOWN': str(self.down),
                'STUB_LAUNCHPAD_API': str(self.launchpad_api),
                'STUB_LIST': str(self.list),
                'AEROFTP_SRC_FETCH': str(self.bin / 'fetch'),
                'AEROFTP_SRC_BACKOFF': '0',
                'AEROFTP_TODAY': today,
                'AEROFTP_OS_RELEASE': str(self.os_release),
                'AEROFTP_ARCHIVE_KEYRING': str(self.keyring),
                'AEROFTP_DSC_CACHE': '',
                **env,
            },
            capture_output=True,
            text=True,
        )

    def assets(self):
        folder = self.state / 'assets'
        return sorted(p.name for p in folder.iterdir()) if folder.exists() else []

    def manifest(self):
        return json.loads((self.state / 'assets' / 'SOURCES.json').read_text())

    def record(self):
        body = json.loads((self.state / 'release.json').read_text())['body']
        start = body.index('<!-- appimage-sources-state') + len('<!-- appimage-sources-state')
        return json.loads(body[start:body.index('-->', start)])

    def calls(self):
        log = self.state / 'calls.log'
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def fetched(self):
        log = self.dir / 'fetched'
        return log.read_text().splitlines() if log.exists() else []

    def ok(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def refused(self, result, pattern):
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertRegex(result.stderr, pattern)

    def two_sources(self):
        self.publish_source('gtk+3.0', '3.24.33-1ubuntu2', {
            'gtk+3.0_3.24.33.orig.tar.xz': b'gtk orig',
            'gtk+3.0_3.24.33-1ubuntu2.debian.tar.xz': b'gtk debian',
        })
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'}, signed=True)
        self.bundle(
            ('fallback/libgtk-3.so.0', 'libgtk-3-0', 'gtk+3.0', '3.24.33-1ubuntu2'),
            ('fallback/libgdk-3.so.0', 'libgtk-3-0', 'gtk+3.0', '3.24.33-1ubuntu2'),
            ('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'),
        )

    def test_a_first_release_creates_the_archive_with_one_checked_tar_per_source_version(self):
        self.two_sources()
        result = self.run_script()
        self.ok(result)
        self.assertIn('archived gtk+3.0 3.24.33-1ubuntu2 verified by the archive signature (jammy)', result.stdout)
        self.assertIn('archived libxi 2:1.8-1build1 verified by the archive signature (jammy)', result.stdout)
        # The signed chain, and nothing else: no Launchpad source file and
        # no pool-only guess is fetched, and the archiver never consults
        # the build-time verified cache.
        self.assertNotIn('AEROFTP_DSC_CACHE', SCRIPT.read_text())
        fetched = self.fetched()
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy/InRelease', fetched)
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy/main/source/Sources.xz', fetched)
        self.assertFalse([u for u in fetched if '+sourcefiles' in u])
        # Both pairs live in one pocket and component: its verified index
        # and its Sources are fetched once for the whole run.
        self.assertEqual(fetched.count('https://archive.ubuntu.com/ubuntu/dists/jammy/InRelease'), 1)
        self.assertEqual(fetched.count('https://archive.ubuntu.com/ubuntu/dists/jammy/main/source/Sources.xz'), 1)
        release = json.loads((self.state / 'release.json').read_text())
        self.assertEqual((release['tag_name'], release['prerelease'], release['latest']), ('appimage-sources', True, False))
        # Two libraries of one source are one asset; `+` and the epoch do not
        # reach the asset name, the record keeps the exact version.
        self.assertEqual(self.assets(), ['SOURCES.json', 'gtk_3.0_3.24.33-1ubuntu2.tar', 'libxi_1.8-1build1.tar'])
        record = self.record()
        self.assertEqual([(e['source'], e['version'], e['asset']) for e in record], [
            ('gtk+3.0', '3.24.33-1ubuntu2', 'gtk_3.0_3.24.33-1ubuntu2.tar'),
            ('libxi', '2:1.8-1build1', 'libxi_1.8-1build1.tar'),
        ])
        # The copy for people is the record.
        self.assertEqual(self.manifest()['sources'], record)
        for e in record:
            data = (self.state / 'assets' / e['asset']).read_bytes()
            self.assertEqual((e['sha256'], e['size']), (sha(data), len(data)))
            self.assertEqual((e['first_release'], e['last_release'], e['last_release_date']), ('9.8.7', '9.8.7', '2026-11-20'))
            with tarfile.open(fileobj=io.BytesIO(data)) as tar:
                members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
            # The .dsc and every file it lists, byte for byte as published
            # in the pool directory the signed stanza names.
            entry = self.current_entry(e['source'], e['version'])
            published = self.archive / entry['directory']
            folder = e['asset'][:-len('.tar')]
            self.assertEqual(members, {f'{folder}/{p.name}': p.read_bytes() for p in published.iterdir()})

    def test_the_tar_of_a_source_version_is_the_same_bytes_on_every_run(self):
        self.two_sources()
        self.ok(self.run_script())
        first = (self.state / 'assets' / 'gtk_3.0_3.24.33-1ubuntu2.tar').read_bytes()
        (self.state / 'assets' / 'gtk_3.0_3.24.33-1ubuntu2.tar').unlink()
        self.ok(self.run_script(version='9.8.8'))
        self.assertEqual((self.state / 'assets' / 'gtk_3.0_3.24.33-1ubuntu2.tar').read_bytes(), first)

    def test_a_later_release_uploads_only_new_versions_and_extends_the_ones_it_bundles_again(self):
        self.two_sources()
        self.ok(self.run_script())
        self.publish_source('gtk+3.0', '3.24.33-1ubuntu3', {'gtk+3.0_3.24.33.orig.tar.xz': b'gtk orig', 'gtk+3.0_3.24.33-1ubuntu3.debian.tar.xz': b'gtk debian 3'})
        self.bundle(
            ('fallback/libgtk-3.so.0', 'libgtk-3-0', 'gtk+3.0', '3.24.33-1ubuntu3'),
            ('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'),
        )
        before = len(self.calls())
        self.ok(self.run_script(version='9.8.8', today='2026-12-20'))
        uploads = [c[3].rsplit('/', 1)[-1] for c in self.calls()[before:] if c[:2] == ['release', 'upload']]
        self.assertEqual(uploads, ['gtk_3.0_3.24.33-1ubuntu3.tar', 'SOURCES.json'])
        entries = {(e['source'], e['version']): e for e in self.record()}
        self.assertEqual(len(entries), 3)
        old = entries[('gtk+3.0', '3.24.33-1ubuntu2')]
        self.assertEqual((old['last_release'], old['last_release_date']), ('9.8.7', '2026-11-20'))
        # Bundled again: its three years now count from the later release.
        xi = entries[('libxi', '2:1.8-1build1')]
        self.assertEqual((xi['first_release'], xi['last_release'], xi['last_release_date']), ('9.8.7', '9.8.8', '2026-12-20'))
        self.assertIn('gtk_3.0_3.24.33-1ubuntu2.tar', self.assets())

    def test_a_version_goes_three_years_and_30_days_after_the_last_release_that_bundles_it(self):
        self.two_sources()
        self.ok(self.run_script())
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        # Three years after 2026-11-20 is 2029-11-20, and 30 days more: still
        # kept that day, deleted the day after.
        self.ok(self.run_script(version='9.9.0', today='2029-12-20'))
        self.assertIn('gtk_3.0_3.24.33-1ubuntu2.tar', self.assets())
        self.ok(self.run_script(version='9.9.1', today='2029-12-21'))
        self.assertNotIn('gtk_3.0_3.24.33-1ubuntu2.tar', self.assets())
        self.assertEqual([e['source'] for e in self.record()], ['libxi'])
        # A version still bundled is never deleted, whatever its first release.
        self.assertIn('libxi_1.8-1build1.tar', self.assets())

    def test_a_file_that_does_not_match_its_dsc_stops_the_job_and_records_nothing(self):
        self.two_sources()
        self.pool_file('gtk+3.0', 'gtk+3.0_3.24.33.orig.tar.xz').write_bytes(b'tampered')
        self.refused(self.run_script(), r'gtk\+3\.0_3\.24\.33\.orig\.tar\.xz of gtk\+3\.0 3\.24\.33-1ubuntu2 is 8 bytes')
        self.assertEqual(self.record(), [])
        self.assertNotIn('SOURCES.json', self.assets())

    def test_a_file_with_the_wrong_size_for_its_dsc_stops_the_job(self):
        self.two_sources()
        self.pool_file('gtk+3.0', 'gtk+3.0_3.24.33.orig.tar.xz').write_bytes(b'tampered!')
        self.refused(
            self.run_script(),
            r'gtk\+3\.0_3\.24\.33\.orig\.tar\.xz of gtk\+3\.0 3\.24\.33-1ubuntu2 is 9 bytes with SHA-256 [0-9a-f]+, '
            r'the \.dsc says 8 bytes with [0-9a-f]+',
        )
        self.assertEqual(self.record(), [])

    def test_an_inrelease_signed_by_another_key_stops_the_job(self):
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        self.refresh_current(signer='bad')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(
            self.run_script(),
            r'InRelease at https://archive\.ubuntu\.com/ubuntu/dists/jammy/InRelease did not verify '
            r'with the Ubuntu archive keyring',
        )
        self.assertEqual(self.record(), [])

    def test_an_altered_sources_xz_stops_the_job(self):
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        (self.archive / 'dists/jammy/main/source/Sources.xz').write_bytes(b'altered')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(
            self.run_script(),
            r'Sources\.xz at https://archive\.ubuntu\.com/ubuntu/dists/jammy/main/source/Sources\.xz is 7 bytes '
            r'with SHA-256 [0-9a-f]+, the verified InRelease for jammy says \d+ bytes with [0-9a-f]+',
        )

    def test_a_wrong_hash_in_the_signed_inrelease_stops_the_job(self):
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        # The signature is valid; the SHA-256 it signs for Sources.xz is
        # wrong while the size it signs stays the file's own size.
        self.refresh_current(wrong_signed_hash_pocket='jammy')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(
            result,
            r'Sources\.xz at https://archive\.ubuntu\.com/ubuntu/dists/jammy/main/source/Sources\.xz is (\d+) bytes '
            r'with SHA-256 ([0-9a-f]+), the verified InRelease for jammy says (\d+) bytes with ([0-9a-f]+)',
        )
        got_size, got_digest, signed_size, signed_digest = re.search(
            r'is (\d+) bytes with SHA-256 ([0-9a-f]+), the verified InRelease for jammy says (\d+) bytes with ([0-9a-f]+)',
            result.stderr,
        ).groups()
        self.assertEqual(got_size, signed_size)
        self.assertNotEqual(got_digest, signed_digest)

    def test_a_wrong_size_in_the_signed_inrelease_stops_the_job(self):
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        # The signature is valid; the size it signs for Sources.xz is one
        # too large while the SHA-256 it signs stays the file's own.
        self.refresh_current(wrong_signed_size_pocket='jammy')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(
            result,
            r'Sources\.xz at https://archive\.ubuntu\.com/ubuntu/dists/jammy/main/source/Sources\.xz is (\d+) bytes '
            r'with SHA-256 ([0-9a-f]+), the verified InRelease for jammy says (\d+) bytes with ([0-9a-f]+)',
        )
        got_size, got_digest, signed_size, signed_digest = re.search(
            r'is (\d+) bytes with SHA-256 ([0-9a-f]+), the verified InRelease for jammy says (\d+) bytes with ([0-9a-f]+)',
            result.stderr,
        ).groups()
        self.assertEqual(int(signed_size), int(got_size) + 1)
        self.assertEqual(got_digest, signed_digest)

    def test_a_signed_inrelease_for_another_pocket_or_series_stops_the_job(self):
        self.publish_source(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'}, pocket='jammy-updates',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        # Correctly signed, but for the base pocket, not jammy-updates.
        self.refresh_current(signed_suite='jammy', signed_codename='jammy')
        result = self.run_script()
        self.refused(
            result,
            r"the verified InRelease at https://archive\.ubuntu\.com/ubuntu/dists/jammy-updates/InRelease "
            r"is signed for Suite 'jammy' Codename 'jammy', not for pocket 'jammy-updates' of series 'jammy'",
        )
        self.assertFalse([u for u in self.fetched() if 'api.launchpad.net' in u])
        self.assertEqual(self.record(), [])
        # Correctly signed, but for another series altogether.
        self.refresh_current(signed_suite='noble-updates', signed_codename='noble')
        self.refused(
            self.run_script(),
            r"the verified InRelease at https://archive\.ubuntu\.com/ubuntu/dists/jammy-updates/InRelease "
            r"is signed for Suite 'noble-updates' Codename 'noble', not for pocket 'jammy-updates' of series 'jammy'",
        )
        self.assertEqual(self.record(), [])

    def test_acquire_by_hash_fetches_the_signed_sources_from_its_by_hash_path(self):
        self.publish_source(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi generation A'}, acquire_by_hash=True,
        )
        stable = self.archive / 'dists/jammy/main/source/Sources.xz'
        signed_digest = sha(stable.read_bytes())
        # The stable path now serves a different generation; only the
        # by-hash path named by the signed digest serves generation A.
        stable.write_bytes(lzma.compress(b'Package: decoy\nVersion: 9.9\n\n', format=lzma.FORMAT_XZ))
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        by_hash_url = f'https://archive.ubuntu.com/ubuntu/dists/jammy/main/source/by-hash/SHA256/{signed_digest}'
        stable_url = 'https://archive.ubuntu.com/ubuntu/dists/jammy/main/source/Sources.xz'
        self.assertIn(by_hash_url, self.fetched())
        self.assertNotIn(stable_url, self.fetched())
        data = (self.state / 'assets' / 'libxi_1.8-1build1.tar').read_bytes()
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
        published = self.archive / self.current_entry('libxi', '2:1.8-1build1')['directory']
        self.assertEqual(members, {f'libxi_1.8-1build1/{p.name}': p.read_bytes() for p in published.iterdir()})

    def test_a_missing_by_hash_sources_falls_back_to_a_canonical_copy_matching_the_signed_hash(self):
        self.publish_source(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi canonical'}, acquire_by_hash=True,
        )
        stable = self.archive / 'dists/jammy/main/source/Sources.xz'
        signed_digest = sha(stable.read_bytes())
        # The by-hash path the signed digest names answers 404; the
        # canonical path still serves the bytes whose SHA-256 and size
        # are the signed ones, because refresh_indexes wrote the same
        # body to both paths.
        (stable.parent / 'by-hash' / 'SHA256' / signed_digest).unlink()
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        by_hash_url = f'https://archive.ubuntu.com/ubuntu/dists/jammy/main/source/by-hash/SHA256/{signed_digest}'
        stable_url = 'https://archive.ubuntu.com/ubuntu/dists/jammy/main/source/Sources.xz'
        fetched = self.fetched()
        self.assertIn(by_hash_url, fetched)
        self.assertIn(stable_url, fetched)
        self.assertLess(fetched.index(by_hash_url), fetched.index(stable_url))
        data = (self.state / 'assets' / 'libxi_1.8-1build1.tar').read_bytes()
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
        published = self.archive / self.current_entry('libxi', '2:1.8-1build1')['directory']
        self.assertEqual(members, {f'libxi_1.8-1build1/{p.name}': p.read_bytes() for p in published.iterdir()})

    def test_a_dsc_that_disagrees_with_the_signed_sources_entry_stops_the_job(self):
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        # The .dsc on disk is no longer the .dsc the signed stanza lists.
        dsc = self.pool_file('libxi', 'libxi_1.8-1build1.dsc')
        dsc.write_bytes(dsc.read_bytes() + b'# tampered\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(
            self.run_script(),
            r'the \.dsc libxi_1\.8-1build1\.dsc of libxi 2:1\.8-1build1 is \d+ bytes with SHA-256 [0-9a-f]+, '
            r'the signed Sources entry in jammy says \d+ bytes with [0-9a-f]+',
        )

    def test_a_dsc_and_signed_sources_with_the_same_files_name_each_differing_file(self):
        # Sources and the .dsc list identical filenames, but the signed
        # entry disagrees on one file's SHA-256 only, another's size
        # only, and a third's SHA-256 and size. The refusal names each
        # differing file and which of the two differs for it.
        files = {
            'libxi_1.8.orig.tar.gz': b'xi orig',
            'libxi_1.8-1build1.debian.tar.xz': b'xi debian',
            'libxi_1.8-1build1.diff.gz': b'xi diff',
        }
        self.publish_source('libxi', '2:1.8-1build1', files)
        entry = self.current_entry('libxi', '2:1.8-1build1')
        debian_digest, debian_size = entry['checksums']['libxi_1.8-1build1.debian.tar.xz']
        entry['checksums']['libxi_1.8.orig.tar.gz'] = (sha(b'zz orig'), len(files['libxi_1.8.orig.tar.gz']))
        entry['checksums']['libxi_1.8-1build1.debian.tar.xz'] = (debian_digest, debian_size + 1)
        entry['checksums']['libxi_1.8-1build1.diff.gz'] = (
            sha(b'zz diff!'), len(files['libxi_1.8-1build1.diff.gz']) + 2,
        )
        self.refresh_current()
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(
            result,
            r'the signed Sources entry for libxi 2:1\.8-1build1 in jammy and its \.dsc disagree: '
            r'libxi_1\.8-1build1\.debian\.tar\.xz \(size differs\); '
            r'libxi_1\.8-1build1\.diff\.gz \(SHA-256 and size differ\); '
            r'libxi_1\.8\.orig\.tar\.gz \(SHA-256 differs\)',
        )
        self.assertIn('libxi_1.8.orig.tar.gz (SHA-256 differs)', result.stderr)
        self.assertIn('libxi_1.8-1build1.debian.tar.xz (size differs)', result.stderr)
        self.assertIn('libxi_1.8-1build1.diff.gz (SHA-256 and size differ)', result.stderr)
        self.assertEqual(self.record(), [])
        # When the filename lists themselves differ, the filename-list
        # diagnostic is preserved instead.
        entry['checksums']['extra_1.0.tar.gz'] = (sha(b'extra'), 5)
        self.refresh_current()
        result = self.run_script()
        dsc_name = 'libxi_1.8-1build1.dsc'
        signed_names = sorted(name for name in entry['checksums'] if name != dsc_name)
        self.refused(
            result,
            r'the signed Sources entry for libxi 2:1\.8-1build1 in jammy and its \.dsc disagree on '
            r'the files they list: Sources lists ',
        )
        self.assertIn(f'Sources lists {signed_names}', result.stderr)
        self.assertIn(f'the .dsc lists {sorted(files)}', result.stderr)

    def test_unsigned_hashes_outside_the_verified_cleartext_supply_nothing(self):
        # A decoy source is properly published, so the signed jammy
        # InRelease exists and lists only its (empty for libxi) main index.
        self.publish_source('decoy', '1.0-1', {'decoy_1.0.orig.tar.gz': b'decoy'})
        # A forged index for libxi, with its pool files, is described only
        # by hashes in an unsigned Release file beside the InRelease.
        directory = self.pool_directory('libxi', 'universe')
        folder = self.archive / directory
        folder.mkdir(parents=True)
        (folder / 'libxi_1.8.orig.tar.gz').write_bytes(b'xi forged')
        dsc_body = self.dsc_text('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi forged'}).encode()
        (folder / 'libxi_1.8-1build1.dsc').write_bytes(dsc_body)
        checksums = {
            'libxi_1.8.orig.tar.gz': (sha(b'xi forged'), len(b'xi forged')),
            'libxi_1.8-1build1.dsc': (sha(dsc_body), len(dsc_body)),
        }
        stanza = '\n'.join([
            'Package: libxi', 'Version: 2:1.8-1build1', f'Directory: {directory}', 'Checksums-Sha256:',
            *[f' {digest} {size} {name}' for name, (digest, size) in sorted(checksums.items())], '',
        ]) + '\n'
        forged = self.archive / 'dists/jammy/universe/source'
        forged.mkdir(parents=True)
        body = lzma.compress(stanza.encode(), format=lzma.FORMAT_XZ)
        (forged / 'Sources.xz').write_bytes(body)
        (self.archive / 'dists/jammy/Release').write_text(
            f'SHA256:\n {sha(body)} {len(body)} universe/source/Sources.xz\n'
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(), r'cannot prove libxi 2:1\.8-1build1 from the signed Ubuntu archive chain')
        fetched = self.fetched()
        self.assertFalse([u for u in fetched if u.endswith('/dists/jammy/Release')])
        self.assertFalse([u for u in fetched if 'universe/source/Sources.xz' in u])

    def test_a_checksum_in_the_downloaded_inrelease_outside_the_verified_cleartext_is_ignored(self):
        # A decoy source is properly published, so the signed jammy
        # InRelease exists and lists only its (empty for libxi) main index.
        self.publish_source('decoy', '1.0-1', {'decoy_1.0.orig.tar.gz': b'decoy'})
        # A forged index for libxi, with its pool files, is described by a
        # checksum appended to the downloaded InRelease file after the
        # signature armor: outside the cleartext gpgv verifies and
        # extracts, so it must supply nothing, exactly as a hash in no
        # verified cleartext at all would supply nothing.
        directory = self.pool_directory('libxi', 'universe')
        folder = self.archive / directory
        folder.mkdir(parents=True)
        (folder / 'libxi_1.8.orig.tar.gz').write_bytes(b'xi forged')
        dsc_body = self.dsc_text('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi forged'}).encode()
        (folder / 'libxi_1.8-1build1.dsc').write_bytes(dsc_body)
        checksums = {
            'libxi_1.8.orig.tar.gz': (sha(b'xi forged'), len(b'xi forged')),
            'libxi_1.8-1build1.dsc': (sha(dsc_body), len(dsc_body)),
        }
        stanza = '\n'.join([
            'Package: libxi', 'Version: 2:1.8-1build1', f'Directory: {directory}', 'Checksums-Sha256:',
            *[f' {digest} {size} {name}' for name, (digest, size) in sorted(checksums.items())], '',
        ]) + '\n'
        forged = self.archive / 'dists/jammy/universe/source'
        forged.mkdir(parents=True)
        body = lzma.compress(stanza.encode(), format=lzma.FORMAT_XZ)
        (forged / 'Sources.xz').write_bytes(body)
        inrelease = self.archive / 'dists/jammy/InRelease'
        with inrelease.open('a') as f:
            f.write(f'\nSHA256:\n {sha(body)} {len(body)} universe/source/Sources.xz\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(), r'cannot prove libxi 2:1\.8-1build1 from the signed Ubuntu archive chain')
        fetched = self.fetched()
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy/InRelease', fetched)
        self.assertFalse([u for u in fetched if 'universe/source/Sources.xz' in u])
        self.assertEqual(self.record(), [])

    def test_duplicated_publication_rows_search_each_snapshot_root_once(self):
        # Two identical publication rows must not multiply the snapshot
        # InRelease fetches: each snapshot root is searched once per source
        # version, however many rows repeat its stamps (the fetched log is
        # cumulative, so the second run must add exactly the first run's
        # count, not double it).
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(), r'cannot prove libxi 2:1\.8-1build1')
        single = [u for u in self.fetched() if u.startswith('https://snapshot.ubuntu.com/ubuntu/') and u.endswith('/InRelease')]
        self.assertTrue(single, self.fetched())
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.refused(self.run_script(), r'cannot prove libxi 2:1\.8-1build1')
        both = [u for u in self.fetched() if u.startswith('https://snapshot.ubuntu.com/ubuntu/') and u.endswith('/InRelease')]
        self.assertEqual(len(both), 2 * len(single), 'the duplicated row must not refetch any snapshot root')

    def test_distinct_publication_windows_are_each_searched(self):
        # Control for the dedup above: two rows with different windows each
        # search their own stamps, and the snapshot of the second window
        # verifies the pair.
        self.launchpad_publication(
            'libxi', '2:1.8-1build1',
            date_published='2024-01-01T00:00:00+00:00', date_superseded='2024-02-01T00:00:00+00:00',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1',
            date_published='2024-03-01T00:00:00+00:00', date_superseded='2024-04-01T00:00:00+00:00',
        )
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240316T120000Z', pocket='jammy-updates',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn('snapshot 20240316T120000Z', result.stdout)

    def test_a_superseded_pair_absent_from_the_current_indexes_succeeds_through_a_signed_snapshot(self):
        # The window is 2024-01-01 to 2024-02-01: the middle timestamp is
        # 2024-01-16T12:00:00Z, and only a snapshot there lists the pair.
        # The script tries the timestamp just after publication first
        # (404 here), then this later one inside the window.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        self.assertEqual([(e['source'], e['version']) for e in self.record()], [('libxi', '2:1.8-1build1')])
        data = (self.state / 'assets' / 'libxi_1.8-1build1.tar').read_bytes()
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
        published = self.snapshot / '20240116T120000Z' / self.pool_directory('libxi', 'main')
        self.assertEqual(members, {f'libxi_1.8-1build1/{p.name}': p.read_bytes() for p in published.iterdir()})
        fetched = self.fetched()
        # Launchpad supplied metadata only: its API was asked, no
        # Launchpad file was fetched, and every snapshot timestamp tried
        # lies inside the publication window.
        self.assertTrue(any(u.startswith('https://api.launchpad.net/') for u in fetched))
        self.assertFalse([u for u in fetched if '+sourcefiles' in u])
        stamps = [u.split('/')[4] for u in fetched if u.startswith('https://snapshot.ubuntu.com/')]
        self.assertTrue(stamps)
        for stamp in stamps:
            moment = dt.datetime.strptime(stamp, '%Y%m%dT%H%M%SZ').replace(tzinfo=dt.timezone.utc)
            self.assertLessEqual(dt.datetime(2024, 1, 1, tzinfo=dt.timezone.utc), moment)
            self.assertLess(moment, dt.datetime(2024, 2, 1, tzinfo=dt.timezone.utc))
        self.assertLess(stamps[0], '20240116T120000Z')

    def test_a_current_index_whose_pool_stops_serving_a_later_file_is_resolved_through_a_signed_snapshot(self):
        # The signed current index still lists the pair, and the first
        # file downloads, but the later file it lists is gone (404).
        self.publish_source('libxi', '2:1.8-1build1', {
            'libxi_1.8.orig.tar.gz': b'xi orig current',
            'libxi_1.8-1build1.debian.tar.xz': b'xi debian current',
        })
        self.pool_file('libxi', 'libxi_1.8-1build1.debian.tar.xz').unlink()
        # A complete signed snapshot inside the publication window lists
        # the same pair, with its own bytes for both files.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig snapshot',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian snapshot',
            },
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        data = (self.state / 'assets' / 'libxi_1.8-1build1.tar').read_bytes()
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
        published = self.snapshot / '20240116T120000Z' / self.pool_directory('libxi', 'main')
        self.assertEqual(members, {f'libxi_1.8-1build1/{p.name}': p.read_bytes() for p in published.iterdir()})
        fetched = self.fetched()
        self.assertIn(
            'https://archive.ubuntu.com/ubuntu/pool/main/libx/libxi/libxi_1.8-1build1.debian.tar.xz',
            fetched,
        )
        self.assertTrue(any(u.startswith('https://snapshot.ubuntu.com/') for u in fetched))

    def test_an_incomplete_first_signed_snapshot_is_set_aside_for_a_later_complete_one(self):
        # The window is 2024-01-01 to 2024-02-01: the first timestamp tried
        # is one minute after publication (20240101T000100Z) and the middle
        # one is 20240116T120000Z. The first snapshot's signed stanza lists
        # both files and its pool serves the .dsc and the first file, but
        # the later file is gone (404): that partial staging is discarded
        # and the next signed snapshot in the window, which is complete,
        # produces the tar.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig first snapshot',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian first snapshot',
            },
            timestamp='20240101T000100Z', pocket='jammy-updates',
        )
        first_pool = self.snapshot / '20240101T000100Z' / self.pool_directory('libxi', 'main')
        (first_pool / 'libxi_1.8-1build1.debian.tar.xz').unlink()
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig second snapshot',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian second snapshot',
            },
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        data = (self.state / 'assets' / 'libxi_1.8-1build1.tar').read_bytes()
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
        published = self.snapshot / '20240116T120000Z' / self.pool_directory('libxi', 'main')
        self.assertEqual(members, {f'libxi_1.8-1build1/{p.name}': p.read_bytes() for p in published.iterdir()})
        fetched = self.fetched()
        # The first snapshot was tried first and served the first file
        # before the later one answered 404; the complete second snapshot
        # served every file the tar holds.
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/pool/main/libx/libxi/libxi_1.8.orig.tar.gz',
            fetched,
        )
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/pool/main/libx/libxi/libxi_1.8-1build1.debian.tar.xz',
            fetched,
        )
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240116T120000Z/pool/main/libx/libxi/libxi_1.8-1build1.debian.tar.xz',
            fetched,
        )

    def test_a_first_signed_snapshot_whose_pool_fails_transiently_after_retries_is_set_aside_for_a_later_one(self):
        # The window is 2024-01-01 to 2024-02-01: the first timestamp tried
        # is one minute after publication (20240101T000100Z) and the middle
        # one is 20240116T120000Z. The first snapshot's signed stanza lists
        # the pair, but its .dsc answers HTTP 502 on every try: the
        # flaky-fetch stub serves four 502s for that URL and the bounded
        # fetch tries four times, so that resolution fails transiently
        # after its retries. Its staging is
        # discarded and the next signed snapshot in the window, which is
        # complete, produces the tar.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig first snapshot',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian first snapshot',
            },
            timestamp='20240101T000100Z', pocket='jammy-updates',
        )
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig second snapshot',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian second snapshot',
            },
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.down.write_text(
            '4 20240101T000100Z/pool/main/libx/libxi/libxi_1.8-1build1.dsc\n'
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        data = (self.state / 'assets' / 'libxi_1.8-1build1.tar').read_bytes()
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
        published = self.snapshot / '20240116T120000Z' / self.pool_directory('libxi', 'main')
        self.assertEqual(members, {f'libxi_1.8-1build1/{p.name}': p.read_bytes() for p in published.iterdir()})
        fetched = self.fetched()
        # The bounded fetch tried the first snapshot's .dsc four times and
        # every try answered 502; no file the .dsc lists was fetched from
        # that snapshot, and the complete second snapshot served them all.
        first_dsc = 'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/pool/main/libx/libxi/libxi_1.8-1build1.dsc'
        self.assertEqual([u for u in fetched if u == first_dsc], [first_dsc] * 4)
        self.assertEqual(self.down.read_text().split()[0], '0')
        self.assertNotIn(
            'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/pool/main/libx/libxi/libxi_1.8.orig.tar.gz',
            fetched,
        )
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240116T120000Z/pool/main/libx/libxi/libxi_1.8-1build1.dsc',
            fetched,
        )

    def test_a_fractional_publication_window_uses_the_whole_second_inside_it(self):
        # 12:00:00.500000Z to 12:00:01.400000Z: the only whole second at
        # request precision inside the window is 12:00:01Z, never 12:00:00Z.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240101T120001Z', pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1',
            date_published='2024-01-01T12:00:00.500000+00:00',
            date_superseded='2024-01-01T12:00:01.400000+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn('verified by the archive signature (jammy-updates, snapshot 20240101T120001Z)', result.stdout)
        stamps = {u.split('/')[4] for u in self.fetched() if u.startswith('https://snapshot.ubuntu.com/')}
        self.assertEqual(stamps, {'20240101T120001Z'})

    def test_an_overflowing_publication_entry_is_skipped_for_a_later_valid_fractional_one(self):
        # 9999-12-31T23:59:59.5Z rounded up to a whole second overflows the
        # representable range: only that entry is skipped, the rest of the
        # Launchpad answer stands, and the later valid fractional window
        # (12:00:00.500000Z to 12:00:01.400000Z, whose only whole second is
        # 12:00:01Z) still resolves through its snapshot.
        self.launchpad_publication(
            'libxi', '2:1.8-1build1',
            date_published='9999-12-31T23:59:59.5+00:00',
            date_superseded=None,
        )
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240101T120001Z', pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1',
            date_published='2024-01-01T12:00:00.500000+00:00',
            date_superseded='2024-01-01T12:00:01.400000+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertNotIn('OverflowError', result.stderr)
        self.assertIn('verified by the archive signature (jammy-updates, snapshot 20240101T120001Z)', result.stdout)
        stamps = {u.split('/')[4] for u in self.fetched() if u.startswith('https://snapshot.ubuntu.com/')}
        self.assertEqual(stamps, {'20240101T120001Z'})

    def test_an_invalid_first_snapshot_refuses_at_once_without_using_a_later_valid_one(self):
        # Integrity failures are fatal in snapshot iteration: the first
        # timestamp tried (one minute after publication) has an InRelease
        # signed by another key, and the complete later snapshot inside
        # the window must not be used to paper over it.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig first snapshot'},
            timestamp='20240101T000100Z', pocket='jammy-updates',
        )
        self.refresh_indexes(
            self.snapshot / '20240101T000100Z',
            self.snapshot_registries['20240101T000100Z'],
            signer='bad',
        )
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig second snapshot'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(
            result,
            r'InRelease at https://snapshot\.ubuntu\.com/ubuntu/20240101T000100Z/dists/jammy-updates/InRelease '
            r'did not verify with the Ubuntu archive keyring',
        )
        fetched = self.fetched()
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/dists/jammy-updates/InRelease',
            fetched,
        )
        self.assertFalse([u for u in fetched if '20240116T120000Z' in u])
        self.assertEqual(self.record(), [])

    def test_a_second_complete_current_signed_directory_is_tried_before_launchpad(self):
        # Two signed current directories list the pair. The first
        # (jammy/main) serves its .dsc and first file but its later file
        # is gone (404); the second (jammy-updates/universe) is complete.
        # Launchpad is unavailable, so success can only come from trying
        # every matching current directory before asking it at all.
        self.publish_source('libxi', '2:1.8-1build1', {
            'libxi_1.8.orig.tar.gz': b'xi orig first current',
            'libxi_1.8-1build1.debian.tar.xz': b'xi debian first current',
        }, pocket='jammy', component='main')
        self.pool_file('libxi', 'libxi_1.8-1build1.debian.tar.xz').unlink()
        self.publish_source('libxi', '2:1.8-1build1', {
            'libxi_1.8.orig.tar.gz': b'xi orig second current',
            'libxi_1.8-1build1.debian.tar.xz': b'xi debian second current',
        }, pocket='jammy-updates', component='universe')
        self.hang.write_text('api.launchpad.net\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature (jammy-updates)',
            result.stdout,
        )
        data = (self.state / 'assets' / 'libxi_1.8-1build1.tar').read_bytes()
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            members = {m.name: tar.extractfile(m).read() for m in tar.getmembers() if m.isfile()}
        entry = self.current_entry('libxi', '2:1.8-1build1', pocket='jammy-updates', component='universe')
        published = self.archive / entry['directory']
        self.assertEqual(members, {f'libxi_1.8-1build1/{p.name}': p.read_bytes() for p in published.iterdir()})
        fetched = self.fetched()
        self.assertIn(
            'https://archive.ubuntu.com/ubuntu/pool/main/libx/libxi/libxi_1.8-1build1.debian.tar.xz',
            fetched,
        )
        self.assertIn(
            'https://archive.ubuntu.com/ubuntu/pool/universe/libx/libxi/libxi_1.8.orig.tar.gz',
            fetched,
        )
        self.assertFalse([u for u in fetched if 'api.launchpad.net' in u])

    def test_a_deleted_publication_recovers_through_a_signed_snapshot_inside_its_removal_window(self):
        # A historical Deleted publication with a usable date_published
        # and no date_superseded: date_removed ends the window, and a
        # signed snapshot at its middle is still the only proof used.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', status='Deleted',
            date_published='2024-01-01T00:00:00+00:00', date_superseded=None,
            date_removed='2024-02-01T00:00:00+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        self.assertEqual([(e['source'], e['version']) for e in self.record()], [('libxi', '2:1.8-1build1')])

    def test_a_deleted_publication_without_a_publication_date_is_rejected(self):
        # Deleted is never accepted on date_removed alone: without a
        # usable date_published there is no window to search, and no
        # snapshot is asked for, even though one would list the pair.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', status='Deleted',
            date_published=None, date_superseded=None,
            date_removed='2024-02-01T00:00:00+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'no usable publication window')
        self.assertIn('date_published missing', result.stderr)
        self.assertIn('date_superseded missing', result.stderr)
        self.assertIn('date_removed usable', result.stderr)
        self.assertNotIn("date_removed='2024-02-01T00:00:00+00:00'", result.stderr)
        self.assertFalse([u for u in self.fetched() if 'snapshot.ubuntu.com' in u])
        self.assertEqual(self.record(), [])

    def test_an_invalid_launchpad_date_is_named_without_printing_its_value(self):
        # A malformed date_published carrying a dummy credential must be
        # named only as invalid: its raw value never reaches stderr.
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', status='Published',
            date_published='not-a-date?oauth_token=dummy-secret-invalid-date',
            date_superseded='2024-02-01T00:00:00+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'no usable publication window')
        self.assertIn('date_published invalid', result.stderr)
        self.assertIn('date_superseded usable', result.stderr)
        self.assertNotIn('dummy-secret-invalid-date', result.stderr)
        self.assertEqual(self.record(), [])

    def test_an_overflowing_launchpad_date_is_an_invalid_redacted_value(self):
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', status='Published',
            date_published='9999-12-31T23:59:59-01:00',
            date_superseded=None,
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'no usable publication window')
        self.assertIn('date_published invalid', result.stderr)
        self.assertNotIn('9999-12-31T23:59:59-01:00', result.stderr)
        self.assertEqual(self.record(), [])

    def test_an_open_window_before_snapshot_coverage_is_tried_from_the_first_covered_timestamp(self):
        # Ubuntu snapshot coverage starts on 1 March 2023. An open
        # window published in January 2023 must be intersected with that
        # coverage: the first usable covered timestamp inside the window
        # (20230301T000000Z) is tried, and no timestamp before coverage
        # or outside the window is ever emitted.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20230301T000000Z', pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', status='Published',
            date_published='2023-01-15T00:00:00+00:00', date_superseded=None,
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20230301T000000Z)',
            result.stdout,
        )
        fetched = self.fetched()
        stamps = [u.split('/')[4] for u in fetched if u.startswith('https://snapshot.ubuntu.com/')]
        self.assertTrue(stamps)
        self.assertEqual(stamps[0], '20230301T000000Z')
        self.assertEqual(
            next(u for u in fetched if u.startswith('https://snapshot.ubuntu.com/')),
            'https://snapshot.ubuntu.com/ubuntu/20230301T000000Z/dists/jammy-updates/InRelease',
        )
        self.assertIn('20230301T000000Z', stamps)
        for stamp in stamps:
            moment = dt.datetime.strptime(stamp, '%Y%m%dT%H%M%SZ').replace(tzinfo=dt.timezone.utc)
            self.assertGreaterEqual(moment, dt.datetime(2023, 3, 1, tzinfo=dt.timezone.utc))
            self.assertGreaterEqual(moment, dt.datetime(2023, 1, 15, tzinfo=dt.timezone.utc))

    def test_snapshot_cache_retention_keeps_only_the_active_snapshot_root_and_the_current_archive(self):
        # As snapshot roots advance, stale snapshot roots leave both
        # caches; the active root (for its alternate directories) and
        # the current archive root stay.
        import importlib.util
        spec = importlib.util.spec_from_file_location('archive_appimage_sources_under_test', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        old_root = f'{module.SNAPSHOT}/20240101T000100Z'
        active_root = f'{module.SNAPSHOT}/20240116T120000Z'
        module.INRELEASE_CACHE.update({
            (module.ARCHIVE, 'jammy'): 'current cleartext',
            (old_root, 'jammy-updates'): 'stale cleartext',
            (active_root, 'jammy-updates'): 'active cleartext',
        })
        module.SOURCES_CACHE.update({
            (module.ARCHIVE, 'jammy', 'main'): {},
            (old_root, 'jammy-updates', 'main'): {},
            (active_root, 'jammy-updates', 'main'): {},
        })
        module.discard_snapshot_caches_except(active_root)
        self.assertEqual(set(module.INRELEASE_CACHE), {
            (module.ARCHIVE, 'jammy'),
            (active_root, 'jammy-updates'),
        })
        self.assertEqual(set(module.SOURCES_CACHE), {
            (module.ARCHIVE, 'jammy', 'main'),
            (active_root, 'jammy-updates', 'main'),
        })

    def test_a_snapshot_that_never_answers_fails_at_the_snapshot_link(self):
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.hang.write_text('snapshot.ubuntu.com\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'cannot prove libxi 2:1\.8-1build1 through the Ubuntu snapshot archive')
        self.assertRegex(result.stderr, r'the snapshot link of the chain')
        self.assertRegex(result.stderr, r'snapshot \d{8}T\d{6}Z \(https://snapshot\.ubuntu\.com/ubuntu/\d{8}T\d{6}Z/')

    def test_a_publication_without_a_usable_window_fails_rather_than_guessing(self):
        self.launchpad_publication(
            'libxi', '2:1.8-1build1',
            date_published='2024-01-01T00:00:00+00:00', date_superseded='2024-01-01T00:00:00+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(), r'no usable publication window')
        self.assertFalse([u for u in self.fetched() if 'snapshot.ubuntu.com' in u])

    def test_a_dsc_of_another_source_or_version_stops_the_job(self):
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi'}, dsc_version='2:1.8-1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(), r'the \.dsc of libxi 2:1\.8-1build1 is source libxi 2:1\.8-1')
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi'}, dsc_source='libxi-other')
        self.refused(self.run_script(), r'the \.dsc of libxi 2:1\.8-1build1 is source libxi-other 2:1\.8-1build1')

    def test_a_dsc_listing_the_same_file_twice_is_rejected_before_the_tar(self):
        # The authenticated .dsc lists the orig file twice with identical
        # metadata, and the signed stanza names that .dsc: the duplicate
        # must still be rejected before any tar is built. Restoring the
        # single-row .dsc is the retained unique-row success control.
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        entry = self.current_entry('libxi', '2:1.8-1build1')
        dsc_name = 'libxi_1.8-1build1.dsc'
        dsc_path = self.pool_file('libxi', 'libxi_1.8-1build1.dsc')
        original_dsc = dsc_path.read_bytes()
        original_checksum = entry['checksums'][dsc_name]
        row = f" {sha(b'xi orig')} {len(b'xi orig')} libxi_1.8.orig.tar.gz\n"
        duplicate_dsc = (
            'Format: 3.0 (quilt)\nSource: libxi\nVersion: 2:1.8-1build1\nChecksums-Sha256:\n'
            + row + row
        ).encode()
        dsc_path.write_bytes(duplicate_dsc)
        entry['checksums'][dsc_name] = (sha(duplicate_dsc), len(duplicate_dsc))
        self.refresh_current()
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'the \.dsc of libxi 2:1\.8-1build1 lists libxi_1\.8\.orig\.tar\.gz twice')
        self.assertEqual(self.record(), [])
        dsc_path.write_bytes(original_dsc)
        entry['checksums'][dsc_name] = original_checksum
        self.refresh_current()
        self.ok(self.run_script())
        self.assertEqual([(e['source'], e['version']) for e in self.record()], [('libxi', '2:1.8-1build1')])

    def test_a_version_no_signed_index_or_launchpad_publication_lists_stops_the_job(self):
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        # Pool bytes alone prove nothing: files sit in the pool directory,
        # but no signed index names them and Launchpad lists no publication.
        folder = self.archive / self.pool_directory('libxi', 'main')
        folder.mkdir(parents=True)
        (folder / 'libxi_1.8.orig.tar.gz').write_bytes(b'xi orig')
        (folder / 'libxi_1.8-1build1.dsc').write_text(
            self.dsc_text('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        )
        self.refused(
            self.run_script(),
            r'Launchpad lists no publication of it in the primary archive for series jammy',
        )
        fetched = self.fetched()
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy/InRelease', fetched)
        self.assertFalse([u for u in fetched if '+sourcefiles' in u])
        self.assertFalse([u for u in fetched if '/pool/' in u])

    def test_an_archive_answer_that_fails_twice_is_retried_by_the_bounded_fetch(self):
        self.two_sources()
        # Two 502 answers, then the third try of the same InRelease answers.
        self.down.write_text('2 archive.ubuntu.com\n')
        self.ok(self.run_script())
        self.assertEqual(self.down.read_text().split()[0], '0')

    def test_a_pair_in_a_later_pocket_and_component_is_found_by_the_signed_search(self):
        self.publish_source(
            'gtk+3.0', '3.24.33-1ubuntu2',
            {'gtk+3.0_3.24.33.orig.tar.xz': b'gtk orig'},
            pocket='jammy-updates', component='universe',
        )
        self.bundle(('fallback/libgtk-3.so.0', 'libgtk-3-0', 'gtk+3.0', '3.24.33-1ubuntu2'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived gtk+3.0 3.24.33-1ubuntu2 verified by the archive signature (jammy-updates)',
            result.stdout,
        )
        fetched = self.fetched()
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy-updates/InRelease', fetched)
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy-updates/universe/source/Sources.xz', fetched)
        self.assertIn('https://archive.ubuntu.com/ubuntu/pool/universe/g/gtk+3.0/gtk+3.0_3.24.33.orig.tar.xz', fetched)

    def test_a_transient_snapshot_failure_is_retried_then_a_later_timestamp_succeeds(self):
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        # The first snapshot timestamp answers 502 twice (the bounded fetch
        # retries the same InRelease), then has no snapshot; the middle
        # timestamp of the window lists the pair.
        self.down.write_text('2 snapshot.ubuntu.com\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn('verified by the archive signature (jammy-updates, snapshot 20240116T120000Z)', result.stdout)
        first_url = 'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/dists/jammy-updates/InRelease'
        self.assertEqual([u for u in self.fetched() if u == first_url], [first_url] * 3)

    def test_a_usable_jammy_publication_on_the_second_launchpad_page_is_found(self):
        # With a page size of one, page one carries only a publication
        # of the same pair for another series (noble), which the exact
        # series filtering rejects, and page two carries the usable
        # jammy publication. Following next_collection_link across the
        # pages finds it, and the signed snapshot inside its window
        # (the middle timestamp, 20240116T120000Z) is the proof.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1', series='noble')
        self.launchpad_publication('libxi', '2:1.8-1build1', series='jammy')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(STUB_LAUNCHPAD_PAGE_SIZE='1')
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        self.assertEqual([(e['source'], e['version']) for e in self.record()], [('libxi', '2:1.8-1build1')])
        launchpad_urls = [u for u in self.fetched() if u.startswith('https://api.launchpad.net/')]
        self.assertEqual(len(launchpad_urls), 2)
        self.assertNotIn('ws.start=', launchpad_urls[0])
        self.assertIn('ws.start=1', launchpad_urls[1])

    def test_a_usable_but_incomplete_first_launchpad_page_falls_through_to_a_complete_second_page(self):
        # Page one carries a usable jammy publication whose January to
        # February window has no snapshot listing the pair (a recoverable
        # miss), and page two carries a March publication whose middle
        # timestamp, 20240316T120000Z, lists it completely. The usable
        # first window is not proof that its snapshots contain the source,
        # so pagination must continue to the second page.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240316T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1', series='jammy')
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', series='jammy',
            date_published='2024-03-01T00:00:00+00:00',
            date_superseded='2024-04-01T00:00:00+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(STUB_LAUNCHPAD_PAGE_SIZE='1')
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240316T120000Z)',
            result.stdout,
        )
        self.assertEqual([(e['source'], e['version']) for e in self.record()], [('libxi', '2:1.8-1build1')])
        fetched = self.fetched()
        launchpad_urls = [u for u in fetched if u.startswith('https://api.launchpad.net/')]
        self.assertEqual(len(launchpad_urls), 2)
        # The first page's window was really tried before the second
        # page's complete snapshot succeeded.
        self.assertIn('https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/dists/jammy-updates/InRelease', fetched)

    def test_a_complete_first_launchpad_page_succeeds_when_the_second_page_never_answers(self):
        # Page one carries a usable jammy publication whose middle
        # snapshot timestamp, 20240116T120000Z, lists the pair
        # completely. Page two (ws.start=1) never answers, so the
        # bounded fetch fails it after four tries; the candidates
        # already collected from page one must still be tried, and the
        # complete page-one snapshot succeeds.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1', series='jammy')
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', series='jammy',
            date_published='2024-03-01T00:00:00+00:00',
            date_superseded='2024-04-01T00:00:00+00:00',
        )
        self.hang.write_text('ws.start=1\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(STUB_LAUNCHPAD_PAGE_SIZE='1')
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        self.assertEqual([(e['source'], e['version']) for e in self.record()], [('libxi', '2:1.8-1build1')])
        launchpad_urls = [u for u in self.fetched() if u.startswith('https://api.launchpad.net/')]
        self.assertEqual(len([u for u in launchpad_urls if 'ws.start=' not in u]), 1)
        # The followed second page was retried by the bounded fetch.
        self.assertEqual(len([u for u in launchpad_urls if 'ws.start=1' in u]), 4)

    def test_a_signed_inrelease_with_two_sha256_fields_is_refused(self):
        # A duplicate top-level SHA256 field must be refused, not silently
        # resolved to the last one: the shell verifier rejects the same file.
        self.publish_source('libxi', '2:1.8-1build1', {
            'libxi_1.8.orig.tar.gz': b'xi orig',
            'libxi_1.8-1build1.debian.tar.xz': b'xi debian',
        }, pocket='jammy', component='main')
        inrelease = self.archive / 'dists' / 'jammy' / 'InRelease'
        clear_path = self.dir / 'InRelease.jammy.cleartext'
        # rebuild the cleartext with a second, valid SHA256 section appended
        done = subprocess.run(
            ['gpgv', '--keyring', str(self.keyring), '--output', str(clear_path), str(inrelease)],
            capture_output=True, text=True,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        text = clear_path.read_text(encoding='utf-8')
        sha_line = next(l for l in text.splitlines() if l.startswith('SHA256:'))
        doubled = text.replace('\n\n', '\n' + sha_line + '\n\n', 1)
        doubled_path = self.dir / 'InRelease.jammy.doubled'
        doubled_path.write_text(doubled, encoding='utf-8')
        self.sign_inrelease(doubled_path, inrelease, 'good')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'has 2 SHA256 fields|repeats a top-level field')

    def test_a_signed_sources_stanza_with_a_repeated_directory_is_refused(self):
        # A signed Sources stanza repeating a top-level field (two
        # Directory lines for the exact pair, say) is malformed: the
        # archiver must refuse it, never let the second value win, even
        # when files at that directory would match the signed checksums.
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        entry = self.current_entry('libxi', '2:1.8-1build1')
        entry['directory'] = f'{entry["directory"]}\nDirectory: pool/main/libx/libxi-other'
        self.refresh_current()
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(), r'lists libxi 2:1\.8-1build1 twice or in a stanza with a repeated field')

    def test_a_signed_sources_stanza_with_a_repeated_package_naming_the_pair_is_refused(self):
        # A stanza repeating Package but still naming the requested pair
        # (Package: libxi ... Package: other-libxi) is malformed, exactly
        # as in the shell verifier: refuse it, never treat it as an ordinary
        # miss that a later snapshot could verify.
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        self.refresh_current(repeated_package_sources={'libxi'})
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(), r'lists libxi 2:1\.8-1build1 twice or in a stanza with a repeated field')

    def test_a_signed_sources_stanza_with_an_empty_package_field_is_skipped_cleanly(self):
        # An empty Package field parses as [] and must be skipped as
        # before, never an IndexError traceback on a malformed signed
        # index: the run fails with a readable refusal.
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        self.refresh_current(empty_package_sources={'libxi'})
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'cannot prove libxi 2:1\.8-1build1')
        self.assertNotIn('Traceback', result.stderr)

    def test_a_present_but_invalid_date_superseded_is_invalid_not_absent(self):
        # date_superseded present but invalid (numeric 0, false, empty
        # string) must not fall back to date_removed nor open the window:
        # the window is unusable, exactly as in the shell verifier. Only a
        # truly absent (null) date_superseded falls back to date_removed
        # (covered by the test below). Each value runs alone: the fixture's
        # publication rows accumulate, so a shared run could pass on the
        # first row's message alone.
        for bad in (0, False, ''):
            with self.subTest(bad=bad):
                self.launchpad_entries.clear()
                self.launchpad_api.write_text(json.dumps(self.launchpad_entries))
                self.launchpad_publication(
                    'libxi', '2:1.8-1build1',
                    date_published='2024-01-01T00:00:00+00:00',
                    date_superseded=bad,
                    date_removed='2024-06-01T00:00:00+00:00',
                )
                self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
                self.refused(self.run_script(), r'date_superseded invalid')

    def test_a_published_row_with_a_truly_absent_end_date_opens_the_window(self):
        # Control asked by the review: date_superseded really absent (null)
        # on a Published row keeps the open window, and the signed snapshot
        # inside it verifies.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240101T001500Z', pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', status='Published',
            date_published='2024-01-01T00:00:00+00:00',
            date_superseded=None, date_removed=None,
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn('snapshot 20240101T001500Z', result.stdout)

    def test_date_removed_ends_the_window_of_a_superseded_publication_without_date_superseded(self):
        # Superseded with date_removed but no date_superseded: the window
        # ends at date_removed (as the shell verifier computes it). The
        # signed snapshot sits 60 seconds after publication, exactly where
        # an open window would probe it, and date_removed is 30 seconds
        # after publication: with the removal date the resolver must refuse
        # without fetching that snapshot; without the removal date the same
        # fixture must resolve through it.
        snapshot_ts = '20240101T000100Z'
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian',
            },
            timestamp=snapshot_ts, pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1',
            date_published='2024-01-01T00:00:00+00:00',
            date_superseded=None,
            date_removed='2024-01-01T00:00:30+00:00',
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        # The only signed snapshot (00:01:00Z) is past the window end
        # (00:00:30Z), so nothing can verify the pair, and that snapshot is
        # never fetched.
        self.refused(result, r'cannot prove libxi 2:1\.8-1build1')
        self.assertNotIn(
            f'https://snapshot.ubuntu.com/ubuntu/{snapshot_ts}/dists/jammy-updates/main/source/Sources.xz',
            self.fetched(),
        )
        # Control: the same fixture without date_removed opens the window,
        # the +60s probe finds the snapshot, and the pair verifies, so the
        # refusal above came from the removal date alone.
        del self.launchpad_entries[-1]['date_removed']
        self.launchpad_api.write_text(json.dumps(self.launchpad_entries))
        result = self.run_script()
        self.ok(result)
        self.assertIn(f'snapshot {snapshot_ts}', result.stdout)

    def test_an_unread_current_index_is_kept_alongside_a_pool_failure_in_the_refusal(self):
        # The current jammy index lists the pair but its pool does not serve
        # the .dsc (HTTP 404), and the current jammy-updates index cannot be
        # read at all (its signed InRelease names a Sources.xz that is not
        # served). The final refusal must keep both details: either could
        # have hidden another copy of the pair.
        self.publish_source('libxi', '2:1.8-1build1', {
            'libxi_1.8.orig.tar.gz': b'xi orig',
            'libxi_1.8-1build1.debian.tar.xz': b'xi debian',
        }, pocket='jammy', component='main')
        self.publish_source('libxi', '2:1.8-1build1', {
            'libxi_1.8.orig.tar.gz': b'xi orig updates',
        }, pocket='jammy-updates', component='main')
        self.pool_file('libxi', 'libxi_1.8-1build1.dsc').unlink()
        (self.archive / 'dists' / 'jammy-updates' / 'main' / 'source' / 'Sources.xz').unlink()
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'cannot prove libxi 2:1\.8-1build1')
        self.assertIn('current signed archive search did not yield a complete source', result.stderr)
        self.assertIn('listed it but its pool does not serve', result.stderr)
        self.assertIn('is named by the signed InRelease for jammy-updates but is not served', result.stderr)
        self.assertNotIn('the current indexes do not list it', result.stderr)

    def test_a_page_nested_beyond_the_parser_limit_is_an_unreadable_page_and_page_one_still_verifies(self):
        # json.loads raises RecursionError on a page nested beyond its
        # recursion limit: that is an unreadable page like any other. Page
        # one carries the pair with a bounded window whose midpoint snapshot
        # lists it completely, and its next link pages to a page two that is
        # that over-nested document: the entries collected from page one are
        # kept and the page-one candidate still verifies the pair.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', pocket='Release', status='Published',
            date_published='2024-01-01T00:00:00+00:00', date_superseded=None,
        )
        deep = self.dir / 'deep-page.json'
        deep.write_text('[' * 100000 + ']' * 100000, encoding='utf-8')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(
            STUB_LAUNCHPAD_PAGE_SIZE='1',
            STUB_LAUNCHPAD_RAW_PAGE=str(deep),
        )
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        self.assertNotIn('RecursionError', result.stderr)

    def test_an_open_window_finds_a_snapshot_index_that_lags_publication_by_an_hour(self):
        # Measured live on 2026-12-11: a still-Published jammy-updates pair
        # appears in the signed snapshot index only hours after
        # date_published (15 minutes to 6 hours across the probed packages), so
        # the open-window probes must reach well past +60 seconds.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240101T010000Z', pocket='jammy-updates',
        )
        self.launchpad_publication(
            'libxi', '2:1.8-1build1', status='Published',
            date_published='2024-01-01T00:00:00+00:00', date_superseded=None,
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn('snapshot 20240101T010000Z', result.stdout)

    def test_snapshot_timestamps_of_open_and_bounded_windows(self):
        # Unit-level pin of the probe sets: an open window probes +60s, then
        # +15min, +1h, +6h and +1day, then +1s and +0s, all inside the open
        # window; a bounded window keeps its +60s, midpoint, end-60s, +1s, +0s
        # probes and gains nothing extra.
        import importlib.util
        spec = importlib.util.spec_from_file_location('archive_appimage_sources_under_test', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        start = dt.datetime(2024, 1, 1, tzinfo=dt.timezone.utc)
        self.assertEqual(module.snapshot_timestamps(start, None), [
            '20240101T000100Z',
            '20240101T001500Z',
            '20240101T010000Z',
            '20240101T060000Z',
            '20240102T000000Z',
            '20240101T000001Z',
            '20240101T000000Z',
        ])
        bounded = module.snapshot_timestamps(start, dt.datetime(2024, 2, 1, tzinfo=dt.timezone.utc))
        self.assertEqual(bounded, [
            '20240101T000100Z',
            '20240116T120000Z',
            '20240131T235900Z',
            '20240101T000001Z',
            '20240101T000000Z',
        ])
        # No probe later than the present instant is ever emitted, in any
        # window: a future timestamp is not a fixed snapshot
        # (snapshot.ubuntu.com serves the latest available state there).
        # Published two hours ago, +3600s is still in the past and stays,
        # while +21600s and +86400s are in the future and are dropped.
        recent = (dt.datetime.now(dt.timezone.utc) - dt.timedelta(hours=2)).replace(microsecond=0)
        now = dt.datetime.now(dt.timezone.utc)
        open_recent = module.snapshot_timestamps(recent, None)
        for stamp in open_recent:
            moment = dt.datetime.strptime(stamp, '%Y%m%dT%H%M%SZ').replace(tzinfo=dt.timezone.utc)
            self.assertLessEqual(moment, now, stamp)
        self.assertIn((recent + dt.timedelta(seconds=3600)).strftime('%Y%m%dT%H%M%SZ'), open_recent)
        self.assertNotIn((recent + dt.timedelta(seconds=21600)).strftime('%Y%m%dT%H%M%SZ'), open_recent)
        self.assertNotIn((recent + dt.timedelta(seconds=86400)).strftime('%Y%m%dT%H%M%SZ'), open_recent)

    def test_a_current_signed_index_that_serves_no_sources_is_reported_unread(self):
        # The current jammy InRelease verifies and names Sources.xz, but the
        # file answers 404 on every URL: the index was never read, so the
        # refusal must report an incomplete current search, not claim the
        # indexes do not list the pair. Signature, digest and size failures
        # stay fatal.
        self.publish_source('libxi', '2:1.8-1build1', {
            'libxi_1.8.orig.tar.gz': b'xi orig',
            'libxi_1.8-1build1.debian.tar.xz': b'xi debian',
        }, pocket='jammy', component='main')
        index = self.archive / 'dists' / 'jammy' / 'main' / 'source'
        (index / 'Sources.xz').unlink()
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.refused(result, r'cannot prove libxi 2:1\.8-1build1 from the signed Ubuntu archive chain')
        self.assertIn('the current indexes could not be read completely', result.stderr)
        self.assertNotIn('the current indexes do not list it', result.stderr)
        self.assertIn('is named by the signed InRelease', result.stderr)

    def test_an_invalid_series_override_is_refused_without_printing_its_value(self):
        # A credential-shaped override is rejected by format, and the
        # error names the variable and the expected shape, never the value.
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(AEROFTP_SOURCE_SERIES='dummy-secret-series;oauth_token=x')
        self.refused(result, r'AEROFTP_SOURCE_SERIES is not a usable Ubuntu series name')
        self.assertNotIn('dummy-secret-series', result.stdout + result.stderr)

    def test_a_signed_snapshot_whose_index_is_not_served_is_a_miss_for_a_later_snapshot(self):
        # The first in-window snapshot serves a valid signed InRelease
        # that names Sources.xz, but the file itself answers 404: that is
        # a search miss, and the complete later snapshot must verify the
        # pair. Signature, digest and size failures would stay fatal.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig first snapshot',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian first snapshot',
            },
            timestamp='20240101T000100Z', pocket='jammy-updates',
        )
        first_index = self.snapshot / '20240101T000100Z' / 'dists' / 'jammy-updates' / 'main' / 'source'
        (first_index / 'Sources.xz').unlink()
        by_hash = first_index / 'by-hash' / 'SHA256'
        if by_hash.exists():
            for f in by_hash.iterdir():
                f.unlink()
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {
                'libxi_1.8.orig.tar.gz': b'xi orig second snapshot',
                'libxi_1.8-1build1.debian.tar.xz': b'xi debian second snapshot',
            },
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script()
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        fetched = self.fetched()
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/dists/jammy-updates/InRelease',
            fetched,
        )
        # The unserved index of the first snapshot was attempted (and
        # answered 404) before the search moved on.
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240101T000100Z/dists/jammy-updates/main/source/Sources.xz',
            fetched,
        )
        self.assertIn(
            'https://snapshot.ubuntu.com/ubuntu/20240116T120000Z/dists/jammy-updates/main/source/Sources.xz',
            fetched,
        )

    def test_a_launchpad_pagination_failure_is_named_and_no_followed_link_is_printed(self):
        # The collected jammy publication's January to February window
        # has no snapshot listing the pair, and the followed second
        # page never answers. No collected candidate verifies, so the
        # refusal must keep the pagination failure context (page,
        # source, version and the bounded-fetch outcome) while never
        # printing the followed link, which carries a dummy secret.
        self.launchpad_publication('libxi', '2:1.8-1build1', series='jammy')
        secret_link = (
            'https://api.launchpad.net/1.0/ubuntu/+archive/primary'
            '?ws.op=getPublishedSources&exact_match=true&source_name=libxi'
            '&version=2%3A1.8-1build1&ws.start=1&oauth_token=dummy-secret-launchpad-page2'
        )
        self.hang.write_text('ws.start=1\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(STUB_LAUNCHPAD_MALFORMED_NEXT_LINK=secret_link)
        self.refused(
            result,
            r'Launchpad pagination did not complete '
            r'\(Launchpad getPublishedSources \(page 2 for libxi 2:1\.8-1build1\) '
            r'did not serve after 4 tries \(no answer\)\)',
        )
        self.assertNotIn('dummy-secret-launchpad-page2', result.stderr)
        self.assertNotIn(secret_link, result.stderr)
        self.assertEqual(self.record(), [])
        launchpad_urls = [u for u in self.fetched() if u.startswith('https://api.launchpad.net/')]
        # The followed link is rebuilt from the known endpoint, the
        # original filters and a validated offset only: the injected
        # credential never reaches the fetch boundary, while page 2 is
        # still retried by the bounded fetch.
        self.assertEqual(len([u for u in launchpad_urls if 'ws.start=1' in u]), 4)
        self.assertNotIn('dummy-secret-launchpad-page2', ''.join(launchpad_urls))

    def test_a_nonmatching_first_page_with_a_failed_second_page_is_an_incomplete_search(self):
        # Page one carries only a noble publication, which the jammy
        # filter rejects, and page two never answers. The unread page
        # could contain a jammy publication, so the refusal must report
        # the incomplete search and must not claim that Launchpad lists
        # no publication.
        self.launchpad_publication('libxi', '2:1.8-1build1', series='noble')
        self.launchpad_publication('libxi', '2:1.8-1build1', series='noble')
        self.hang.write_text('ws.start=1\n')
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(STUB_LAUNCHPAD_PAGE_SIZE='1')
        self.refused(
            result,
            r'the Launchpad publication search did not complete '
            r'\(Launchpad getPublishedSources \(page 2 for libxi 2:1\.8-1build1\) '
            r'did not serve after 4 tries \(no answer\)\)',
        )
        self.assertNotIn('Launchpad lists no publication of it', result.stderr)
        self.assertEqual(self.record(), [])

    def test_a_next_link_without_a_valid_ws_start_is_malformed(self):
        # The next request is rebuilt from the known endpoint plus a
        # validated ws.start offset only; a link that carries no usable
        # offset is malformed, whatever else its query holds.
        self.launchpad_publication('libxi', '2:1.8-1build1', series='jammy')
        no_start = 'https://api.launchpad.net/1.0/ubuntu/+archive/primary?ws.op=getPublishedSources&exact_match=true&source_name=libxi&version=2%3A1.8-1build1&oauth_token=dummy-secret-no-start'
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(STUB_LAUNCHPAD_MALFORMED_NEXT_LINK=no_start)
        self.refused(result, r'has a malformed next_collection_link')
        self.assertNotIn('dummy-secret-no-start', result.stdout + result.stderr)
        launchpad_urls = [u for u in self.fetched() if u.startswith('https://api.launchpad.net/')]
        self.assertNotIn('dummy-secret-no-start', ''.join(launchpad_urls))

    def test_a_malformed_next_collection_link_is_refused_with_the_page_named(self):
        # The stub serves `https://[` as the first page's
        # next_collection_link: urlsplit raises ValueError for it, which
        # must become the Refused diagnostic naming the source and page,
        # not a traceback. The raw link value is never printed, because
        # it can carry credentials: the dummy secret in this fixture
        # must not reach stderr.
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(
            STUB_LAUNCHPAD_MALFORMED_NEXT_LINK='https://[?oauth_token=dummy-secret-malformed-link',
        )
        self.refused(
            result,
            r'the Launchpad getPublishedSources answer \(page 1 for libxi 2:1\.8-1build1\) '
            r'has a malformed next_collection_link',
        )
        self.assertIn('cannot prove libxi 2:1.8-1build1 from the signed Ubuntu archive chain', result.stderr)
        self.assertNotIn('dummy-secret-malformed-link', result.stderr)
        self.assertNotIn('https://[', result.stderr)
        self.assertEqual(self.record(), [])

    def test_a_space_in_a_later_page_link_is_rejected_before_the_client_and_the_first_page_candidate_still_verifies(self):
        # Page one carries a usable jammy publication whose middle
        # snapshot timestamp lists the pair completely, and its
        # next_collection_link is on the right host but contains an
        # unescaped space and a dummy secret. The real HTTP client
        # rejects such a request target with InvalidURL quoting the
        # whole target, so the link must be rejected before the client
        # and the complete page-one candidate must still verify, with
        # no raw query or secret in the output.
        self.publish_snapshot(
            'libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'},
            timestamp='20240116T120000Z', pocket='jammy-updates',
        )
        self.launchpad_publication('libxi', '2:1.8-1build1', series='jammy')
        secret_link = (
            'https://api.launchpad.net/1.0/ubuntu/+archive/primary'
            '?ws.op=getPublishedSources&exact_match=true&source_name=libxi'
            '&version=2%3A1.8-1build1&ws.start=1&oauth_token=dummy-secret-space-link has space'
        )
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(STUB_LAUNCHPAD_MALFORMED_NEXT_LINK=secret_link)
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature '
            '(jammy-updates, snapshot 20240116T120000Z)',
            result.stdout,
        )
        self.assertNotIn('dummy-secret-space-link', result.stdout + result.stderr)
        self.assertNotIn(secret_link, result.stdout + result.stderr)
        launchpad_urls = [u for u in self.fetched() if u.startswith('https://api.launchpad.net/')]
        self.assertEqual(len(launchpad_urls), 1)
        # The real HTTP client does reject this target, before any
        # network traffic: putrequest validates the request line.
        connection = http.client.HTTPSConnection('api.launchpad.net', timeout=5)
        try:
            with self.assertRaises(http.client.InvalidURL):
                connection.putrequest(
                    'GET',
                    '/1.0/ubuntu/+archive/primary?oauth_token=dummy-secret-space-link has space',
                )
        finally:
            connection.close()

    def test_fetch_turns_a_real_http_client_url_rejection_into_a_redacted_unavailable(self):
        # Without the stub fetch, fetch() must catch the real HTTP
        # client's InvalidURL for a space in the target and refuse as
        # Unavailable with no URL at all in the message, never leaking
        # the quoted target or the dummy secret.
        spec = importlib.util.spec_from_file_location('archive_appimage_sources', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        previous_fetch = os.environ.pop('AEROFTP_SRC_FETCH', None)
        previous_backoff = os.environ.get('AEROFTP_SRC_BACKOFF')
        os.environ['AEROFTP_SRC_BACKOFF'] = '0'
        try:
            with self.assertRaises(module.Unavailable) as caught:
                module.fetch(
                    'https://api.launchpad.net/1.0/ubuntu/+archive/primary'
                    '?oauth_token=dummy-secret-space-link has space',
                    self.dir / 'body.json',
                    what='Launchpad getPublishedSources',
                )
        finally:
            if previous_fetch is not None:
                os.environ['AEROFTP_SRC_FETCH'] = previous_fetch
            if previous_backoff is None:
                os.environ.pop('AEROFTP_SRC_BACKOFF', None)
            else:
                os.environ['AEROFTP_SRC_BACKOFF'] = previous_backoff
        self.assertNotIn('dummy-secret-space-link', str(caught.exception))
        self.assertNotIn('api.launchpad.net', str(caught.exception))

    def test_fetch_retries_a_disconnect_then_succeeds(self):
        # RemoteDisconnected is both an HTTPException and an OSError:
        # it must go through the bounded retry path, not the one-attempt
        # malformed-URL failure kept for InvalidURL above.
        spec = importlib.util.spec_from_file_location('archive_appimage_sources_disconnect', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        previous_fetch = os.environ.pop('AEROFTP_SRC_FETCH', None)
        previous_backoff = os.environ.get('AEROFTP_SRC_BACKOFF')
        os.environ['AEROFTP_SRC_BACKOFF'] = '0'
        calls = []

        class FakeResponse(io.BytesIO):
            status = 200
            headers = {}

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

        real_urlopen = module.urllib.request.urlopen

        def flaky_urlopen(url, timeout=30):
            calls.append(url)
            if len(calls) == 1:
                raise http.client.RemoteDisconnected('remote disconnected')
            return FakeResponse(b'body-bytes')

        module.urllib.request.urlopen = flaky_urlopen
        try:
            out = self.dir / 'fetched-body'
            module.fetch('https://archive.ubuntu.com/ubuntu/test-file', out)
        finally:
            module.urllib.request.urlopen = real_urlopen
            if previous_fetch is not None:
                os.environ['AEROFTP_SRC_FETCH'] = previous_fetch
            if previous_backoff is None:
                os.environ.pop('AEROFTP_SRC_BACKOFF', None)
            else:
                os.environ['AEROFTP_SRC_BACKOFF'] = previous_backoff
        self.assertEqual(len(calls), 2)
        self.assertEqual(out.read_bytes(), b'body-bytes')

    def test_fetch_retries_a_body_shorter_than_its_content_length(self):
        # http.client does not raise for a sized read that ends early:
        # a body shorter than its declared Content-Length is a transport
        # failure and is retried, never returned as a complete body.
        spec = importlib.util.spec_from_file_location('archive_appimage_sources_short', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        previous_fetch = os.environ.pop('AEROFTP_SRC_FETCH', None)
        previous_backoff = os.environ.get('AEROFTP_SRC_BACKOFF')
        os.environ['AEROFTP_SRC_BACKOFF'] = '0'
        calls = []

        class FakeResponse(io.BytesIO):
            status = 200

            def __init__(self, body, headers):
                super().__init__(body)
                self.headers = headers

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

        real_urlopen = module.urllib.request.urlopen

        def short_then_full_urlopen(url, timeout=30):
            calls.append(url)
            if len(calls) == 1:
                return FakeResponse(b'body', {'Content-Length': '10'})
            return FakeResponse(b'body-bytes', {'Content-Length': '10'})

        module.urllib.request.urlopen = short_then_full_urlopen
        try:
            out = self.dir / 'fetched-short-body'
            module.fetch('https://archive.ubuntu.com/ubuntu/test-file', out)
        finally:
            module.urllib.request.urlopen = real_urlopen
            if previous_fetch is not None:
                os.environ['AEROFTP_SRC_FETCH'] = previous_fetch
            if previous_backoff is None:
                os.environ.pop('AEROFTP_SRC_BACKOFF', None)
            else:
                os.environ['AEROFTP_SRC_BACKOFF'] = previous_backoff
        self.assertEqual(len(calls), 2)
        self.assertEqual(out.read_bytes(), b'body-bytes')

    def test_fetch_gives_up_on_a_body_that_stays_short(self):
        # A body that never reaches its declared Content-Length exhausts
        # the bounded retries as Unavailable, so the caller moves to the
        # next signed directory or snapshot like any transport failure.
        spec = importlib.util.spec_from_file_location('archive_appimage_sources_short2', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        previous_fetch = os.environ.pop('AEROFTP_SRC_FETCH', None)
        previous_backoff = os.environ.get('AEROFTP_SRC_BACKOFF')
        os.environ['AEROFTP_SRC_BACKOFF'] = '0'
        calls = []

        class FakeResponse(io.BytesIO):
            status = 200

            def __init__(self, body, headers):
                super().__init__(body)
                self.headers = headers

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

        real_urlopen = module.urllib.request.urlopen

        def always_short_urlopen(url, timeout=30):
            calls.append(url)
            return FakeResponse(b'body', {'Content-Length': '10'})

        module.urllib.request.urlopen = always_short_urlopen
        try:
            out = self.dir / 'fetched-always-short'
            with self.assertRaises(module.Unavailable):
                module.fetch('https://archive.ubuntu.com/ubuntu/test-file', out)
        finally:
            module.urllib.request.urlopen = real_urlopen
            if previous_fetch is not None:
                os.environ['AEROFTP_SRC_FETCH'] = previous_fetch
            if previous_backoff is None:
                os.environ.pop('AEROFTP_SRC_BACKOFF', None)
            else:
                os.environ['AEROFTP_SRC_BACKOFF'] = previous_backoff
        self.assertEqual(len(calls), 4)

    def test_an_explicit_source_series_overrides_the_runner_os_release(self):
        # The host os-release says noble, but the explicit production
        # override AEROFTP_SOURCE_SERIES=jammy wins: the jammy pockets
        # are searched and the pair is archived from the signed jammy
        # index, with no noble pocket ever asked for. This is what lets
        # a supported ubuntu-latest publisher archive a Jammy AppImage.
        self.os_release.write_text('NAME="Ubuntu"\nVERSION_CODENAME=noble\n')
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        result = self.run_script(AEROFTP_SOURCE_SERIES='jammy')
        self.ok(result)
        self.assertIn(
            'archived libxi 2:1.8-1build1 verified by the archive signature (jammy)',
            result.stdout,
        )
        fetched = self.fetched()
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy/InRelease', fetched)
        self.assertFalse([u for u in fetched if 'noble' in u])

    def test_an_inherited_source_series_does_not_change_the_jammy_fixture(self):
        # The fixture's os-release says jammy. An inherited
        # AEROFTP_SOURCE_SERIES=noble in the test process environment
        # must be removed before the per-test overrides, so the child
        # still searches jammy and archives the pair; only an explicit
        # per-test override changes the series (here to noble, which
        # the fixture does not publish, so the run refuses).
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        previous = os.environ.get('AEROFTP_SOURCE_SERIES')
        os.environ['AEROFTP_SOURCE_SERIES'] = 'noble'
        try:
            # The explicit per-test override runs first, while nothing
            # is kept yet: noble changes the series, the fixture has no
            # noble index, and the run refuses having searched noble.
            explicit = self.run_script(AEROFTP_SOURCE_SERIES='noble')
            self.refused(explicit, r'cannot prove libxi 2:1\.8-1build1 from the signed Ubuntu archive chain')
            self.assertTrue([u for u in self.fetched() if '/dists/noble/InRelease' in u])
            before = len(self.fetched())
            inherited = self.run_script()
        finally:
            if previous is None:
                os.environ.pop('AEROFTP_SOURCE_SERIES', None)
            else:
                os.environ['AEROFTP_SOURCE_SERIES'] = previous
        self.ok(inherited)
        self.assertIn('verified by the archive signature (jammy)', inherited.stdout)
        self.assertFalse([u for u in self.fetched()[before:] if 'noble' in u])

    def test_launchpad_api_that_never_answers_is_named_when_no_current_index_lists_the_pair(self):
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.hang.write_text('api.launchpad.net\n')
        result = self.run_script()
        self.assertIn('the current indexes do not list it', result.stderr)
        self.refused(
            result,
            r'Launchpad getPublishedSources could not supply a publication window '
            r'\(Launchpad getPublishedSources \(page 1 for libxi 2:1\.8-1build1\) '
            r'did not serve after 4 tries \(no answer\)\)',
        )

    def test_an_archive_that_never_answers_refuses_naming_the_inrelease_links(self):
        self.two_sources()
        self.hang.write_text('archive.ubuntu.com\n')
        result = self.run_script()
        self.refused(result, r'cannot prove gtk\+3\.0 3\.24\.33-1ubuntu2 from the signed Ubuntu archive chain')
        self.assertIn('https://archive.ubuntu.com/ubuntu/dists/jammy/InRelease', result.stderr)
        self.assertRegex(result.stderr, r'Launchpad lists no publication of it in the primary archive for series jammy')
        # Every current InRelease request timed out: the search was
        # incomplete, so the diagnostic says the indexes could not be
        # read completely, not that they do not list the pair.
        self.assertIn('the current indexes could not be read completely', result.stderr)
        self.assertNotIn('the current indexes do not list it', result.stderr)

    def test_a_kept_pair_is_not_fetched_again(self):
        self.two_sources()
        self.ok(self.run_script())
        fetched = self.fetched()
        self.ok(self.run_script(version='9.8.8', today='2026-12-01'))
        self.assertEqual(self.fetched(), fetched)

    def test_a_release_it_cannot_read_or_write_stops_the_job(self):
        self.two_sources()
        self.refused(self.run_script(STUB_FAIL='lookup'), r'cannot look up the release appimage-sources: HTTP/2\.0 502')
        self.refused(self.run_script(STUB_FAIL='upload'), r'cannot upload gtk_3\.0_3\.24\.33-1ubuntu2\.tar')
        self.refused(self.run_script(STUB_FAIL='edit'), r'cannot write the record to the release appimage-sources')

    def test_the_release_is_read_back_after_the_upload(self):
        # An asset the release does not hold under the name the record gives
        # would make the offer name a file nobody can download.
        self.two_sources()
        self.refused(
            self.run_script(STUB_FAIL='rename'),
            r'the release appimage-sources does not hold gtk_3\.0_3\.24\.33-1ubuntu2\.tar at \d+ bytes after the upload \(it has no such asset\)',
        )

    def test_a_record_the_body_did_not_keep_stops_the_job(self):
        self.two_sources()
        self.refused(self.run_script(STUB_FAIL='edit-lost'), r'the body of the release appimage-sources does not hold the record just written')

    def test_a_copy_for_people_the_release_did_not_keep_stops_the_job(self):
        self.two_sources()
        self.refused(self.run_script(STUB_FAIL='manifest-lost'), r'the release appimage-sources has no SOURCES\.json after the upload')

    def test_a_first_run_that_stops_halfway_is_completed_by_the_next(self):
        self.publish_source('gtk+3.0', '3.24.33-1ubuntu2', {
            'gtk+3.0_3.24.33.orig.tar.xz': b'gtk orig',
            'gtk+3.0_3.24.33-1ubuntu2.debian.tar.xz': b'gtk debian',
        })
        self.bundle(
            ('fallback/libgtk-3.so.0', 'libgtk-3-0', 'gtk+3.0', '3.24.33-1ubuntu2'),
            ('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'),
        )
        self.refused(self.run_script(), r'cannot prove libxi 2:1\.8-1build1 from the signed Ubuntu archive chain')
        # gtk was uploaded before the stop, and the record does not name it yet.
        self.assertEqual(self.assets(), ['gtk_3.0_3.24.33-1ubuntu2.tar'])
        self.assertEqual(self.record(), [])
        self.publish_source('libxi', '2:1.8-1build1', {'libxi_1.8.orig.tar.gz': b'xi orig'})
        self.ok(self.run_script())
        self.assertEqual([e['source'] for e in self.record()], ['gtk+3.0', 'libxi'])
        self.assertEqual(self.assets(), ['SOURCES.json', 'gtk_3.0_3.24.33-1ubuntu2.tar', 'libxi_1.8-1build1.tar'])

    def test_the_record_survives_a_lost_or_failed_copy_for_people(self):
        self.two_sources()
        self.ok(self.run_script())
        written = self.record()
        # gh --clobber deletes SOURCES.json before uploading the new one; the
        # upload fails: the job stops, and the record in the body is whole.
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(version='9.8.8', today='2026-12-01', STUB_FAIL='manifest'), r'cannot upload SOURCES\.json')
        self.assertNotIn('SOURCES.json', self.assets())
        after = {e['source']: e for e in self.record()}
        self.assertEqual(after['gtk+3.0'], written[0])
        self.ok(self.run_script(version='9.8.8', today='2026-12-01'))
        self.assertEqual(self.manifest()['sources'], self.record())
        self.assertEqual({e['source']: e['last_release_date'] for e in self.record()}, {'gtk+3.0': '2026-11-20', 'libxi': '2026-12-01'})

    def test_a_release_with_source_assets_but_no_record_is_not_guessed(self):
        self.two_sources()
        self.ok(self.run_script())
        release = json.loads((self.state / 'release.json').read_text())
        release['body'] = 'edited by hand'
        (self.state / 'release.json').write_text(json.dumps(release))
        self.refused(self.run_script(version='9.8.8'), r'has source assets but its body has no record')

    def test_a_kept_version_the_release_lost_is_archived_again_with_its_dates(self):
        self.two_sources()
        self.ok(self.run_script())
        # This AppImage no longer bundles gtk, whose three years still run.
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        for name in ('gtk_3.0_3.24.33-1ubuntu2.tar', 'libxi_1.8-1build1.tar'):
            (self.state / 'assets' / name).unlink()
        result = self.run_script(version='9.8.8', today='2027-01-10')
        self.ok(result)
        self.assertIn('does not hold gtk_3.0_3.24.33-1ubuntu2.tar', result.stdout)
        self.assertIn('gtk_3.0_3.24.33-1ubuntu2.tar', self.assets())
        self.assertIn('libxi_1.8-1build1.tar', self.assets())
        gtk = {e['source']: e for e in self.record()}['gtk+3.0']
        self.assertEqual((gtk['first_release'], gtk['last_release'], gtk['last_release_date']), ('9.8.7', '9.8.7', '2026-11-20'))

    def test_a_kept_version_it_cannot_archive_again_stops_the_job(self):
        self.two_sources()
        self.ok(self.run_script())
        self.bundle(('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        (self.state / 'assets' / 'gtk_3.0_3.24.33-1ubuntu2.tar').unlink()
        self.pool_file('gtk+3.0', 'gtk+3.0_3.24.33-1ubuntu2.dsc').unlink()
        result = self.run_script(version='9.8.8')
        self.refused(
            result,
            r'the signed Ubuntu archive \(jammy\) has no .*gtk\+3\.0_3\.24\.33-1ubuntu2\.dsc \(HTTP 404\)',
        )
        # The index did list it, so the diagnosis is neutral about the
        # indexes and names the missing pool file instead.
        self.assertIn('current signed archive search did not yield a complete source', result.stderr)
        self.assertNotIn('the current indexes do not list it', result.stderr)
        self.assertIn('gtk+3.0', [e['source'] for e in self.record()])

    def test_a_tar_the_record_does_not_name_is_deleted_and_other_assets_stay(self):
        self.two_sources()
        self.ok(self.run_script())
        (self.state / 'assets' / 'leftover_1.0.tar').write_bytes(b'from a run that stopped')
        (self.state / 'assets' / 'README.txt').write_bytes(b'not a source')
        self.ok(self.run_script(version='9.8.8'))
        self.assertNotIn('leftover_1.0.tar', self.assets())
        self.assertIn('README.txt', self.assets())

    def test_a_list_it_cannot_read_stops_the_job(self):
        self.list.write_text(HEADER + 'usr/lib/libfoo.so.1 libfoo1 1.0 foo\n')
        self.refused(self.run_script(), r'cannot read this line of usr/share/doc/BUNDLED-LIBRARIES\.txt')
        self.list.write_text('no header\n')
        self.refused(self.run_script(), r'does not have its header and its list')

    def test_no_appimage_in_the_release_is_nothing_to_keep(self):
        self.appimage.unlink()
        result = self.run_script()
        self.ok(result)
        self.assertIn('nothing to keep', result.stdout)
        self.assertEqual(self.calls(), [])

    def test_the_publish_job_keeps_the_sources_before_it_publishes_one_tag_at_a_time(self):
        workflow = (ROOT / '.github/workflows/build.yml').read_text()
        job = workflow[workflow.index('\n  publish-github-release:'):workflow.index('\n  build-snap:')]
        keep = job.index('python3 scripts/archive-appimage-sources.py release-assets/appimage "${GITHUB_REF_NAME#v}"')
        self.assertLess(job.index('Pair AppImage .zsync with the published AppImage'), keep)
        self.assertLess(keep, job.index('Upload binaries to GitHub Release'))
        step = job[job.rindex('- name:', 0, keep):keep]
        self.assertIn('GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}', step)
        self.assertNotIn('continue-on-error', step)
        # unsquashfs, which reads the list without running the AppImage, is
        # installed before, in a step that holds no token.
        install = job.index('- name: Install squashfs-tools for the AppImage sources')
        self.assertLess(install, keep)
        install_step = job[install:job.index('- name:', install + 1)]
        self.assertIn('sudo apt-get install -y --no-install-recommends squashfs-tools', install_step)
        self.assertNotIn('GH_TOKEN', install_step)
        # Every tag's publish job shares one group, never cancelled: two runs
        # never write the record at once.
        # queue: max keeps every waiting tag: with the default single queue a
        # third tag would cancel the second one's pending publication.
        self.assertRegex(job, r'\n    concurrency:\n      group: appimage-sources-archive\n      cancel-in-progress: false\n      queue: max\n')

    def publish_appimage(self, tag, *lines):
        """The release `tag` already distributes an AppImage whose list is `lines`."""
        folder = self.state / 'tags' / tag
        folder.mkdir(parents=True)
        (folder / self.appimage.name).write_bytes(STUB_PUBLISHED_APPIMAGE)
        (self.dir / 'PUBLISHED-BUNDLED-LIBRARIES.txt').write_text(HEADER + ''.join(
            f'usr/lib/{lib} {pkg} 1.0 {src} {ver} https://launchpad.net/ubuntu/+source/{src}/{ver}\n'
            for lib, pkg, src, ver in lines
        ))

    def test_a_rerun_keeps_the_sources_of_the_published_appimage_not_of_the_rebuild(self):
        self.two_sources()
        self.publish_source('gtk+3.0', '3.24.33-1ubuntu3', {'gtk+3.0_3.24.33-1ubuntu3.debian.tar.xz': b'gtk debian 3'})
        # The release already has the AppImage built with ubuntu2; the rerun's
        # build bundles ubuntu3, which this release never distributes.
        self.publish_appimage('v9.8.7', ('fallback/libgtk-3.so.0', 'libgtk-3-0', 'gtk+3.0', '3.24.33-1ubuntu2'))
        self.bundle(('fallback/libgtk-3.so.0', 'libgtk-3-0', 'gtk+3.0', '3.24.33-1ubuntu3'))
        result = self.run_script()
        self.ok(result)
        self.assertIn('keeping the sources of the published one', result.stdout)
        self.assertEqual([(e['source'], e['version']) for e in self.record()], [('gtk+3.0', '3.24.33-1ubuntu2')])
        self.assertEqual(self.assets(), ['SOURCES.json', 'gtk_3.0_3.24.33-1ubuntu2.tar'])
        downloads = [c for c in self.calls() if c[:3] == ['release', 'download', 'v9.8.7']]
        self.assertEqual(len(downloads), 1)
        self.assertEqual(downloads[0][downloads[0].index('--pattern') + 1], self.appimage.name)

    def test_a_release_without_its_appimage_yet_keeps_the_sources_of_this_build(self):
        self.two_sources()
        # The release exists (another platform was uploaded) but not the AppImage.
        (self.state / 'tags' / 'v9.8.7').mkdir(parents=True)
        (self.state / 'tags' / 'v9.8.7' / 'AeroFTP_9.8.7_x64-setup.exe').write_text('exe')
        self.ok(self.run_script())
        self.assertEqual([e['source'] for e in self.record()], ['gtk+3.0', 'libxi'])
        self.assertFalse([c for c in self.calls() if c[:3] == ['release', 'download', 'v9.8.7']])

    def test_a_published_appimage_it_cannot_look_up_or_download_stops_the_job(self):
        self.two_sources()
        self.refused(self.run_script(STUB_FAIL='tag-lookup'), r'cannot look up the release v9\.8\.7: HTTP/2\.0 502')
        self.assertFalse((self.state / 'release.json').exists())
        self.publish_appimage('v9.8.7', ('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        self.refused(self.run_script(STUB_FAIL='tag-download'), r'cannot download the published AeroFTP_9\.8\.7_amd64\.AppImage of v9\.8\.7')
        self.assertFalse((self.state / 'release.json').exists())


    # An AppImage that writes a marker when it runs, and otherwise answers the
    # `--appimage-extract` the script once ran it with: a published AppImage
    # is a download, and the job holds a token that writes the releases.
    def runnable_appimage(self, marker, list_path):
        script = (
            f'#!/bin/sh\nenv > "{marker}"\n'
            f'mkdir -p "squashfs-root/$(dirname "$2")"\ncp "{list_path}" "squashfs-root/$2"\n'
        )
        return script.encode()

    def test_the_appimage_is_never_run_published_or_rebuilt(self):
        self.two_sources()
        marker = self.dir / 'ran'
        # The published AppImage of a rerun.
        self.publish_appimage('v9.8.7', ('fallback/libXi.so.6', 'libxi6', 'libxi', '2:1.8-1build1'))
        published = self.state / 'tags' / 'v9.8.7' / self.appimage.name
        published.write_bytes(self.runnable_appimage(marker, self.dir / 'PUBLISHED-BUNDLED-LIBRARIES.txt'))
        published.chmod(0o755)
        self.refused(self.run_script(GH_TOKEN='dummy-token-value'), r'AeroFTP_9\.8\.7_amd64\.AppImage is not an ELF AppImage')
        self.assertFalse(marker.exists(), 'the published AppImage ran')
        self.assertFalse((self.state / 'release.json').exists())
        # This build's AppImage, when the release has none yet.
        shutil.rmtree(self.state / 'tags')
        self.appimage.write_bytes(self.runnable_appimage(marker, self.list))
        self.appimage.chmod(0o755)
        self.refused(self.run_script(GH_TOKEN='dummy-token-value'), r'is not an ELF AppImage')
        self.assertFalse(marker.exists(), 'the AppImage of this build ran')
        self.assertFalse((self.state / 'release.json').exists())

    def test_the_extractor_gets_no_token_and_reads_at_the_end_of_the_elf(self):
        self.two_sources()
        self.ok(self.run_script(GH_TOKEN='dummy-token-value', GITHUB_TOKEN='dummy-token-value'))
        calls = [json.loads(line) for line in (self.state / 'unsquashfs.log').read_text().splitlines()]
        self.assertEqual(len(calls), 1)
        argv, env = calls[0]['argv'], calls[0]['env']
        # The 64-byte header, then three 64-byte section headers.
        self.assertEqual(argv[:3], ['-no-xattrs', '-o', str(64 + 64 * 3)])
        self.assertEqual(argv[-1], 'usr/share/doc/BUNDLED-LIBRARIES.txt')
        self.assertEqual(sorted(env), ['LC_ALL', 'PATH'])
        self.assertFalse([k for k, v in env.items() if 'dummy-token-value' in v])
        self.assertEqual([e['source'] for e in self.record()], ['gtk+3.0', 'libxi'])

    def test_the_workflows_relative_folder_is_read_from_the_extractors_folder(self):
        # The workflow passes release-assets/appimage from the checkout, and
        # unsquashfs runs in the job's temporary folder: the image it gets
        # must still name this build's AppImage.
        self.two_sources()
        self.ok(self.run_script(folder='release-assets/appimage', cwd=self.dir))
        argv = json.loads((self.state / 'unsquashfs.log').read_text().splitlines()[-1])['argv']
        self.assertEqual(argv[5], str(self.appimage))
        self.assertEqual([e['source'] for e in self.record()], ['gtk+3.0', 'libxi'])

    def test_the_offset_follows_a_last_section_that_ends_after_the_section_header_table(self):
        # As appimage_get_elf_size of type2-runtime computes it: the table
        # ends at 256, its last section runs from 256 to 576, and the squashfs
        # image starts at 576, not at the end of the table.
        self.two_sources()
        for bits, order in ((64, 'little'), (64, 'big'), (32, 'little'), (32, 'big')):
            size = 64 if bits == 64 else 52
            table_end = size + 64 * 3
            last = bytearray(64)
            if bits == 64:
                last[0x18:0x20] = table_end.to_bytes(8, order)
                last[0x20:0x28] = (320).to_bytes(8, order)
            else:
                last[0x10:0x14] = table_end.to_bytes(4, order)
                last[0x14:0x18] = (320).to_bytes(4, order)
            self.appimage.write_bytes(
                elf_header(size, 64, 3, bits, order) + bytes(64 * 2) + bytes(last) + bytes(320) + b'hsqsfile BUNDLED-LIBRARIES.txt\n'
            )
            self.ok(self.run_script())
            argv = json.loads((self.state / 'unsquashfs.log').read_text().splitlines()[-1])['argv']
            self.assertEqual(argv[2], str(table_end + 320), (bits, order))
        # A last section header the file cuts short is refused, not guessed.
        self.appimage.write_bytes(elf_header(64, 64, 3) + bytes(64 * 2) + bytes(8))
        self.refused(self.run_script(), r'has no squashfs image at the end of its ELF runtime: cannot read its last section header')

    def test_the_offset_is_read_from_32_and_64_bit_headers_of_either_byte_order(self):
        self.two_sources()
        for bits, order in ((64, 'big'), (32, 'little'), (32, 'big')):
            self.appimage.write_bytes(stub_appimage('file BUNDLED-LIBRARIES.txt', bits, order))
            self.ok(self.run_script())
            argv = json.loads((self.state / 'unsquashfs.log').read_text().splitlines()[-1])['argv']
            self.assertEqual(argv[2], str((64 if bits == 64 else 52) + 64 * 3), (bits, order))

    def test_an_appimage_without_a_squashfs_image_at_the_end_of_its_elf_is_refused(self):
        self.two_sources()
        self.appimage.write_bytes(elf_header(64, 64, 3) + bytes(64 * 3) + b'not squashfs')
        self.refused(self.run_script(), r'has no squashfs image at the end of its ELF runtime \(offset 256\)')
        self.appimage.write_bytes(elf_header(10 ** 9, 64, 3))
        self.refused(self.run_script(), r'has no squashfs image at the end of its ELF runtime')
        self.appimage.write_bytes(b'\x7fELF')
        self.refused(self.run_script(), r'is not an ELF AppImage')
        # Only the lookup of the tag's release: the archive is not touched.
        self.assertFalse((self.state / 'unsquashfs.log').exists())
        self.assertEqual({c[2].rsplit('/', 1)[-1] for c in self.calls()}, {'v9.8.7'})
        self.assertFalse((self.state / 'release.json').exists())

    def test_a_list_that_is_a_link_out_of_the_image_is_refused(self):
        # The link names a readable list: only the check of the path stops it.
        self.two_sources()
        self.appimage.write_bytes(stub_appimage(f'symlink {self.list}'))
        self.refused(self.run_script(), r'cannot extract usr/share/doc/BUNDLED-LIBRARIES\.txt from AeroFTP_9\.8\.7_amd64\.AppImage: it is not a regular file of the image')
        self.assertFalse((self.state / 'release.json').exists())

    def test_without_unsquashfs_the_job_stops_before_any_call(self):
        self.two_sources()
        bare = self.dir / 'bare-bin'
        bare.mkdir()
        shutil.copy(self.bin / 'gh', bare / 'gh')
        result = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.release_dir), '9.8.7'],
            env={'PATH': str(bare), 'GITHUB_REPOSITORY': REPO, 'GITHUB_REF_NAME': 'v9.8.7', 'GITHUB_SHA': 'a' * 40, 'STUB_STATE': str(self.state)},
            capture_output=True, text=True,
        )
        self.refused(result, r'unsquashfs \(squashfs-tools\) is not installed')
        self.assertEqual(self.calls(), [])

    @unittest.skipUnless(shutil.which('unsquashfs'), 'squashfs-tools is not installed')
    def test_each_install_step_of_squashfs_tools_passes_with_the_real_unsquashfs(self):
        # The steps run under `set -e`: a check of the installed tool that
        # exits nonzero (`unsquashfs -version` without an image) stops the
        # job after a good install. Each step runs as written, with apt-get
        # behind a stub sudo and the real unsquashfs on PATH.
        stub = self.dir / 'sudo-bin'
        stub.mkdir()
        (stub / 'sudo').write_text('#!/bin/sh\nexit 0\n')
        (stub / 'sudo').chmod(0o755)
        for workflow, name in (
            ('build.yml', 'Install squashfs-tools for the AppImage sources'),
            ('checks.yml', 'Install squashfs-tools for the AppImage sources test'),
        ):
            lines = (ROOT / '.github/workflows' / workflow).read_text().splitlines()
            at = lines.index(next(l for l in lines if l.strip() == f'- name: {name}'))
            run = next(k for k in range(at + 1, len(lines)) if lines[k].strip() == 'run: |')
            indent = len(lines[run]) - len(lines[run].lstrip()) + 2
            body = []
            for line in lines[run + 1:]:
                if line.strip() and len(line) - len(line.lstrip()) < indent:
                    break
                body.append(line[indent:])
            self.assertIn('squashfs-tools', '\n'.join(body), workflow)
            done = subprocess.run(
                ['bash', '-e', '-c', '\n'.join(body)],
                env={**os.environ, 'PATH': f'{stub}:{os.environ["PATH"]}'},
                capture_output=True, text=True,
            )
            self.assertEqual(done.returncode, 0, f'{workflow}: {done.stdout}{done.stderr}')

    @unittest.skipUnless(shutil.which('mksquashfs') and shutil.which('unsquashfs'), 'squashfs-tools is not installed')
    def test_a_real_squashfs_image_appended_to_an_elf_is_read_with_the_real_unsquashfs(self):
        self.two_sources()
        root = self.dir / 'image-root'
        (root / 'usr/share/doc').mkdir(parents=True)
        shutil.copy(self.list, root / 'usr/share/doc/BUNDLED-LIBRARIES.txt')
        image = self.dir / 'image.squashfs'
        subprocess.run(['mksquashfs', str(root), str(image), '-quiet', '-noappend', '-all-root'], check=True, capture_output=True)
        self.appimage.write_bytes(elf_header(64, 64, 3) + bytes(64 * 3) + image.read_bytes())
        (self.bin / 'unsquashfs').unlink()
        self.ok(self.run_script())
        self.assertEqual([e['source'] for e in self.record()], ['gtk+3.0', 'libxi'])


if __name__ == '__main__':
    unittest.main()
