#!/bin/bash
# Ship the copyright file of every system library linuxdeploy bundled in an
# extracted AppImage AppDir (WebKitGTK, GTK, GLib, GStreamer, ...).
#
# THIRD-PARTY-NOTICES.md covers the Cargo and npm dependencies only. The
# libraries the AppImage bundles come from the Ubuntu packages of the build
# runner, and each package ships its terms in /usr/share/doc/<package>/
# copyright. For every bundled shared object this script finds the package
# that installed it and copies that file to usr/share/doc/<package>/copyright
# in the AppDir, and writes usr/share/doc/BUNDLED-LIBRARIES.txt naming the
# package and version of each library and the Ubuntu source package and
# version it was built from, the Launchpad page of that source version
# (https://launchpad.net/ubuntu/+source/<source>/<version>, the version with
# its epoch, as Launchpad names it), and the written offer of that source.
# The publish job keeps each source version in the release appimage-sources
# (scripts/archive-appimage-sources.py), which the offer names.
#
# The package is the one that installed the file the library was copied from.
# A file name installed by one package is that package's. A name several
# packages install is resolved by its path: the system path that ends with the
# library's path in the AppDir (a plugin folder), then the path the dynamic
# loader resolves for the name (ldconfig -p), which is where linuxdeploy
# copied it from. linuxdeploy rewrites the RPATH of what it bundles, so the
# bytes cannot be compared with the system file.
#
# It does not guess: a bundled library whose package cannot be found, or is
# not one package, or is one package that does not own the file the loader
# resolves the name to, or whose package ships no copyright file or has no version
# or source version,
# fails the build and is named; so does a folder of the AppDir that cannot be
# listed.
#
# Run on the system the libraries were bundled from, after the AppDir is
# final (patch-appimage-lib-fallback.sh moves them to usr/lib/fallback).
# Every source version listed must be proved through the signed Ubuntu
# archive chain, which the written offer names. The series is
# VERSION_CODENAME from /etc/os-release. For the series, series-updates
# and series-security pockets, in turn, the InRelease of that pocket is
# verified with gpgv against the Ubuntu archive keyring and only its
# verified cleartext is read; the SHA-256 and size it signs for each
# component's Sources.xz are checked after download, and the exact
# Package and Version stanza then signs the Directory and Checksums-Sha256
# of the .dsc, whose SHA-256, size, Source and Version must match dpkg.
# A pair absent from every current index is looked up through Launchpad's
# getPublishedSources only for its primary archive publication window; the
# same signed chain is then repeated against an in-window
# snapshot.ubuntu.com timestamp. Launchpad metadata alone, an unsigned
# text, or a pool file with no signed chain never verifies a pair. A
# signed chain whose current .dsc is named by the signed Sources but is
# not served there (404 or 410) is soft only: the pair stays eligible
# for the Launchpad window and a complete signed snapshot, and a
# snapshot missing the .dsc likewise leaves the next snapshot candidate
# to try. A bad signature, a Suite or Codename mismatch, malformed
# signed data, or a SHA-256 or size mismatch is fatal at once and never
# falls through to a later snapshot. Unless an earlier run verified the
# pair live (AEROFTP_DSC_CACHE, below), such a failure stops the build
# naming the broken chain link, never a silent pass. The log says for
# each source version whether it was verified live or taken from the
# cache, then the counts.
#
# AEROFTP_DSC_CACHE, optional: a file of source versions verified live
# through the signed chain in earlier runs, read and appended to (see
# dsc_problem). Records are "<series> <source> <version> <archive|snapshot>
# <UTC>", scoped to the VERSION_CODENAME series of this run: only a record
# for the current series in exactly that form is accepted, and only such a
# record is written. Legacy lines (no series) and records for another
# series are ignored, so a different series verifies live again. The build
# workflow keeps it in an Actions cache that only runs on main save.
#
# AEROFTP_DPKG_ADMINDIR, AEROFTP_LDCONFIG_P (a file with the output of
# ldconfig -p) and AEROFTP_DOC_ROOT replace /var/lib/dpkg, ldconfig and
# /usr/share/doc, for the tests only; so do AEROFTP_OS_RELEASE (the
# os-release file read for VERSION_CODENAME), AEROFTP_ARCHIVE_KEYRING (the
# keyring gpgv verifies InRelease against), AEROFTP_DSC_FETCH (a command
# run as `<command> <url> <file>` that writes the body to <file> and prints
# the HTTP status) and AEROFTP_DSC_BACKOFF (seconds, 5 by default) for the
# fetch. AEROFTP_APT_CACHE replaces apt-cache in the tests. Every bundled
# binary package must not be older than the effective official Ubuntu
# candidate from apt-cache policy (see appimage-apt-candidate.sh, sourced
# below): an installed effective official version wins even over a higher
# official version at a negative priority, and the highest official
# archive-backed version is only the fallback when the effective
# Candidate is a different third-party version or otherwise unusable.

set -euo pipefail

APPDIR="${1:?usage: bundle-appimage-lib-notices.sh <AppDir> <AeroFTP version>}"
VERSION="${2:?usage: bundle-appimage-lib-notices.sh <AppDir> <AeroFTP version>}"
ADMINDIR="${AEROFTP_DPKG_ADMINDIR:-/var/lib/dpkg}"
DOC_ROOT="${AEROFTP_DOC_ROOT:-/usr/share/doc}"
OUT_DOC="$APPDIR/usr/share/doc"
LIST="$OUT_DOC/BUNDLED-LIBRARIES.txt"

# Every shared object under usr/lib except AeroFTP's own folder, as a path
# relative to usr/lib. A folder find cannot read fails the build: a partial
# list would ship libraries without their terms.
if ! raw="$(cd "$APPDIR/usr/lib" && find . -path ./aeroftp -prune -o \( -type f -o -type l \) -name '*.so*' -print | LC_ALL=C sort)"; then
    echo "ERROR: could not list every library under $APPDIR/usr/lib" >&2
    exit 1
fi
LIBS=()
if [ -n "$raw" ]; then mapfile -t LIBS <<< "$raw"; fi
if [ "${#LIBS[@]}" -eq 0 ]; then
    echo "ERROR: no bundled libraries under $APPDIR/usr/lib" >&2
    exit 1
fi

if [ -n "${AEROFTP_LDCONFIG_P:-}" ]; then
    ldcache="$(cat "$AEROFTP_LDCONFIG_P")"
else
    ldcache="$(PATH="$PATH:/sbin:/usr/sbin" ldconfig -p)" || ldcache=""
fi

# One line per library: its path relative to usr/lib, then its package, or
# "-" for none and "?" followed by the candidates for more than one. One pass
# over the dpkg file lists (dpkg -S scans them once per pattern: 80 s here).
if ! owners="$(
    for rel in "${LIBS[@]}"; do
        rel="${rel#./}"
        printf '%s\t%s\t%s\n' "$rel" "${rel##*/}" "${rel#fallback/}"
    done | LDCACHE="$ldcache" awk -F'\t' '
        function norm(p) { sub(/^\/usr\//, "/", p); return p }
        function distinct(list,    n, i, parts, seen, out, k, f) {
            n = split(list, parts, "\n"); out = ""; k = 0
            for (i = 1; i <= n; i++) {
                if (parts[i] == "") continue
                split(parts[i], f, "\t")
                if (!(f[2] in seen)) { seen[f[2]] = 1; out = out (k++ ? " " : "") f[2] }
            }
            return out
        }
        BEGIN {
            n = split(ENVIRON["LDCACHE"], ll, "\n")
            for (i = 1; i <= n; i++) {
                if (ll[i] !~ / => /) continue
                nm = ll[i]; sub(/^[ \t]+/, "", nm); sub(/[ \t].*/, "", nm)
                p = ll[i]; sub(/.* => /, "", p)
                ld[nm "\t" norm(p)] = 1
                ldname[nm] = 1
                ldpath[nm] = ldpath[nm] (ldpath[nm] == "" ? "" : " ") p
            }
        }
        NR == FNR { rel[++libs] = $1; name[libs] = $2; tail[libs] = $3; want[$2] = 1; next }
        # Only the library folders linuxdeploy copies from: an app under /opt
        # that carries its own copy of a library is not where it came from.
        /^(\/usr)?\/lib(32|64|x32)?\// {
            n = $0; sub(/.*\//, "", n)
            if (n in want) {
                pk = FILENAME; sub(/.*\//, "", pk); sub(/\.list$/, "", pk); sub(/:.*/, "", pk)
                cand[n] = cand[n] norm($0) "\t" pk "\n"
            }
        }
        END {
            for (i = 1; i <= libs; i++) {
                c = cand[name[i]]
                pkgs = distinct(c)
                if (pkgs == "") { print rel[i] "\t-"; continue }
                m = split(c, parts, "\n")
                # One package installed the name. A plugin in its own folder
                # came from the system path that ends with its AppDir path:
                # the package must own a file there, not only the name.
                if (pkgs !~ / /) {
                    if (tail[i] ~ /\//) {
                        at = 0
                        for (j = 1; j <= m; j++) {
                            split(parts[j], f, "\t")
                            if (parts[j] != "" && substr(f[1], length(f[1]) - length(tail[i])) == "/" tail[i]) at = 1
                        }
                        print rel[i] "\t" (at ? pkgs : "~" pkgs)
                        continue
                    }
                    # A library the loader resolves came from the path
                    # ldconfig gives: the package must own that file.
                    if (!(name[i] in ldname)) { print rel[i] "\t" pkgs; continue }
                    own = 0
                    for (j = 1; j <= m; j++) {
                        split(parts[j], f, "\t")
                        if (parts[j] != "" && ((name[i] "\t" f[1]) in ld)) own = 1
                    }
                    print rel[i] "\t" (own ? pkgs : "!" pkgs " " ldpath[name[i]])
                    continue
                }
                # Nested plugins are opened by path, never via the dynamic loader cache:
                # require a unique installed path ending with the AppDir subpath.
                if (tail[i] ~ /\//) {
                    byPath = ""
                    for (j = 1; j <= m; j++) {
                        split(parts[j], f, "\t")
                        if (parts[j] != "" && substr(f[1], length(f[1]) - length(tail[i])) == "/" tail[i]) byPath = byPath parts[j] "\n"
                    }
                    p = distinct(byPath)
                    if (p != "" && p !~ / /) { print rel[i] "\t" p; continue }
                    print rel[i] "\t? " pkgs
                    continue
                }
                # Flat library path: the path the dynamic loader resolves for the name.
                byLd = ""
                for (j = 1; j <= m; j++) {
                    split(parts[j], f, "\t")
                    if (parts[j] != "" && ((name[i] "\t" f[1]) in ld)) byLd = byLd parts[j] "\n"
                }
                p = distinct(byLd)
                if (p != "" && p !~ / /) { print rel[i] "\t" p; continue }
                print rel[i] "\t? " pkgs
            }
        }' - "$ADMINDIR"/info/*.list
)"; then
    echo "ERROR: could not read the owners of the libraries from $ADMINDIR" >&2
    exit 1
fi
declare -A OWNER=()
while IFS=$'\t' read -r rel pkg; do
    OWNER["$rel"]="$pkg"
done <<< "$owners"

# "<version> <source package> <source version> <Launchpad page of that
# source version>", empty when any is missing.
version_of() {
    dpkg-query --admindir="$ADMINDIR" -W -f='${Version}\t${source:Package}\t${source:Version}\n' "$1" 2>/dev/null |
        awk -F'\t' 'NR == 1 && $1 != "" && $2 != "" && $3 != "" { print $1 " " $2 " " $3 " https://launchpad.net/ubuntu/+source/" $2 "/" $3 }' || true
}

# candidate_of is shared with the build workflow resolver, so the
# notices and the resolver apply identical official and phasing rules
# (see appimage-apt-candidate.sh for the effective-candidate rule).
source "$(dirname -- "${BASH_SOURCE[0]}")/appimage-apt-candidate.sh"

# The body at the URL $1, into the file $2, in at most $3 tries (4 when
# omitted). Returns 0 when it is there, 1 when the server has no such file,
# 2 when no try got an answer. A try gives up after 30 s: from GitHub's
# runners Launchpad either answers in a few seconds or hangs until curl's
# timeout (curl 28), and a hung request is better tried again than waited on.
fetch_dsc() {
    local url="$1" out="$2" max="${3:-4}" code tries=0
    while :; do
        tries=$((tries + 1))
        if [ -n "${AEROFTP_DSC_FETCH:-}" ]; then
            code="$("$AEROFTP_DSC_FETCH" "$url" "$out")" || code=000
        else
            code="$(curl -sSL --globoff --connect-timeout 15 --max-time 30 -o "$out" -w '%{http_code}' "$url")" || code=000
        fi
        case "$code" in
            200) return 0 ;;
            404 | 410) return 1 ;;
        esac
        [ "$tries" -ge "$max" ] && return 2
        sleep $((tries * ${AEROFTP_DSC_BACKOFF:-5}))
    done
}

# Launchpad is used only for publication metadata when a pair is absent
# from every current signed index. It never supplies accepted hashes or a
# .dsc body by itself.
DSC_API="https://api.launchpad.net/1.0/ubuntu/+archive/primary?ws.op=getPublishedSources&exact_match=true"
ARCHIVE_BASE="https://archive.ubuntu.com/ubuntu"
SNAPSHOT_BASE_PREFIX="https://snapshot.ubuntu.com/ubuntu"
OS_RELEASE_FILE="${AEROFTP_OS_RELEASE:-/etc/os-release}"

# The series this build is running on (VERSION_CODENAME). A missing or
# malformed value leaves SERIES empty, and every source check then fails
# naming the file instead of guessing a pocket.
SERIES=""
if [ -f "$OS_RELEASE_FILE" ]; then
    while IFS= read -r os_line || [ -n "$os_line" ]; do
        case "$os_line" in
            VERSION_CODENAME=*)
                SERIES="${os_line#VERSION_CODENAME=}"
                SERIES="${SERIES%\"}"; SERIES="${SERIES#\"}"
                SERIES="${SERIES%\'}"; SERIES="${SERIES#\'}"
                break
                ;;
        esac
    done < "$OS_RELEASE_FILE"
fi
if ! [[ "$SERIES" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
    SERIES=""
fi
SERIES_POCKETS=()
if [ -n "$SERIES" ]; then
    SERIES_POCKETS=("$SERIES" "$SERIES-updates" "$SERIES-security")
fi

# Private per-run cache of verified InRelease cleartext and decompressed
# Sources indexes, removed on exit. Many source pairs share one pocket and
# component, so this avoids redownloading the same signed index per pair.
ARCHIVE_TMP="$(mktemp -d)" || { echo "ERROR: could not create a private temporary directory for the signed archive indexes" >&2; exit 1; }
trap 'rm -rf -- "$ARCHIVE_TMP"' EXIT
mkdir -p -- "$ARCHIVE_TMP/cache" "$ARCHIVE_TMP/work"

sanitize_key() {
    local s="$1"
    s="${s//[^A-Za-z0-9._-]/_}"
    printf '%s' "$s"
}

sha256_of() {
    sha256sum -- "$1" | awk '{ print $1 }'
}

# True when the verified cleartext InRelease $1 names the requested pocket
# $2: its Suite is the pocket itself and its Codename is the base series
# (the pocket without a -updates or -security suffix). A correctly signed
# InRelease for another pocket or series must not be cached or used.
inrelease_identity() {
    python3 - "$1" "$2" <<'PY'
import sys

pocket = sys.argv[2]
codename = pocket
for suffix in ("-updates", "-security"):
    if pocket.endswith(suffix):
        codename = pocket[: -len(suffix)]
        break
fields = {}
seen_identity = set()
try:
    with open(sys.argv[1], encoding="utf-8", errors="strict") as f:
        lines = f.read().splitlines()
except (OSError, UnicodeError):
    sys.exit(2)
for line in lines:
    if line.lower().startswith("sha256:") or not line.strip():
        break
    if line[0] in " \t":
        continue
    if ":" in line:
        name, value = line.split(":", 1)
        key = name.strip().lower()
        # Debian control syntax permits only one instance of each field
        # per stanza: a signed InRelease repeating Suite or Codename is
        # malformed, and a valid signature does not make it valid.
        if key in ("suite", "codename"):
            if key in seen_identity:
                sys.exit(2)
            seen_identity.add(key)
        fields[key] = value.strip()
sys.exit(0 if fields.get("suite") == pocket and fields.get("codename") == codename else 1)
PY
}

# True when the verified cleartext InRelease $1 advertises
# "Acquire-By-Hash: yes". Top-level fields are read throughout the
# verified stanza: the field can follow the checksum sections (a real
# Jammy InRelease puts it after them), whose continuation lines are not
# top-level fields.
inrelease_acquire_by_hash() {
    python3 - "$1" <<'PY'
import sys

fields = {}
try:
    with open(sys.argv[1], encoding="utf-8", errors="strict") as f:
        lines = f.read().splitlines()
except (OSError, UnicodeError):
    sys.exit(2)
for line in lines:
    if not line.strip():
        continue
    if line[0] in " \t":
        continue
    if ":" in line:
        name, value = line.split(":", 1)
        fields[name.strip().lower()] = value.strip()
sys.exit(0 if fields.get("acquire-by-hash", "").lower() == "yes" else 1)
PY
}

# The signed SHA256 entry for relative path $2 in the verified cleartext
# InRelease $1: prints "<sha256> <size>". Only the cleartext gpgv produced
# is parsed, never the signed file itself. Exit 1 when the entry is absent
# from the single nonempty SHA256 section (an ordinary miss, eligible for
# fallback), 2 when the signed entry is malformed, the exact path is listed
# twice, or the file does not carry exactly one nonempty top-level SHA256
# section (the whole file is scanned for a repeated or empty section before
# a row is accepted).
inrelease_entry() {
    python3 - "$1" "$2" <<'PY'
import re
import sys

try:
    with open(sys.argv[1], encoding="utf-8", errors="strict") as f:
        lines = f.read().splitlines()
except (OSError, UnicodeError):
    sys.exit(2)
target = sys.argv[2]
in_sha256 = False
sha256_sections = 0
sha256_rows = 0
found = None
for line in lines:
    if not line.strip():
        in_sha256 = False
        continue
    if line[0] not in " \t":
        # A top-level field: a second SHA256 section makes the signed file
        # malformed whether or not it repeats a row, so scan safely across
        # later fields instead of stopping at the next one. Continuation
        # rows of another field are never treated as checksum rows.
        if line.lower().startswith("sha256:"):
            sha256_sections += 1
            if sha256_sections > 1:
                sys.exit(2)
            in_sha256 = True
            rest = line.split(":", 1)[1].strip()
            if rest:
                line = " " + rest
            else:
                continue
        else:
            in_sha256 = False
            continue
    if not in_sha256:
        continue
    parts = line.split()
    sha256_rows += 1
    if target not in parts:
        continue
    if len(parts) != 3:
        sys.exit(2)
    digest, size, path = parts
    if path != target:
        continue
    if not re.fullmatch(r"[0-9a-fA-F]{64}", digest) or not size.isdigit():
        sys.exit(2)
    # Scan the whole SHA256 section before accepting the row: a second
    # row for the exact path is malformed even when this first row
    # matches the served bytes.
    if found is not None:
        sys.exit(2)
    found = f"{digest.lower()} {size}"
# Exactly one nonempty SHA256 section is required before an ordinary miss
# is reported: no section, an empty one or a repeated one is malformed
# signed metadata and stops the build rather than looking like a miss.
if sha256_sections != 1 or sha256_rows == 0:
    sys.exit(2)
if found is None:
    sys.exit(1)
print(found)
PY
}

# The stanza for source $2 at version $3 in the decompressed Sources file
# $1: prints "<Directory>\t<.dsc SHA-256>\t<.dsc size>" taken from its
# Checksums-Sha256 for the .dsc file $4. Exit 1 when no exact stanza is
# present, 2 when the stanza is malformed, duplicated, repeats a field,
# carries any malformed checksum row, or names an unsafe path.
sources_find() {
    python3 - "$1" "$2" "$3" "$4" <<'PY'
import re
import sys

def stanzas(text):
    fields = {}
    current = None
    duplicate = False
    def flush():
        if fields:
            yield {k: list(v) for k, v in fields.items()}, duplicate
    for line in text.splitlines():
        if not line.strip():
            yield from flush()
            fields = {}
            current = None
            duplicate = False
        elif line[0] in " \t" and current is not None:
            fields[current].append(line.strip())
        elif ":" in line:
            name, value = line.split(":", 1)
            current = name.strip().lower()
            if current in fields:
                # Debian control syntax permits only one instance of a
                # field per stanza: a second top-level field with the
                # same name makes the stanza malformed. Every value is
                # kept anyway, so the identity check below can still see
                # that this malformed stanza names the requested pair.
                duplicate = True
                fields[current].append(value.strip())
            else:
                fields[current] = [value.strip()] if value.strip() else []
        else:
            current = None
    yield from flush()

def one(fields, name):
    values = fields.get(name) or []
    return values[0].strip() if values else ""

def unsafe_directory(path):
    if not path.startswith("pool/"):
        return True
    if not re.fullmatch(r"[A-Za-z0-9.+_~/-]+", path):
        return True
    return any(seg in ("", ".", "..") for seg in path.split("/"))

try:
    with open(sys.argv[1], encoding="utf-8", errors="strict") as f:
        text = f.read()
except (OSError, UnicodeError):
    sys.exit(2)
src, ver, dsc_file = sys.argv[2], sys.argv[3], sys.argv[4]
matched = None
for fields, duplicate in stanzas(text):
    # Match on any identity value, not only the last: a malformed stanza
    # that repeats Package but still names the requested pair must be
    # rejected below, not skipped here as an ordinary miss.
    if src not in (fields.get("package") or []) or ver not in (fields.get("version") or []):
        continue
    # A signed Sources index with two exact Package/Version stanzas is
    # malformed for this pair, even when the first stanza names a .dsc
    # that verifies: never pick one of the duplicates. A matching
    # stanza with a repeated field (two Directory lines, say) is
    # malformed the same way: never let the last one win silently.
    if matched is not None or duplicate:
        sys.exit(2)
    matched = fields
    directory = one(fields, "directory")
    if not directory or unsafe_directory(directory):
        sys.exit(2)
    found = None
    listed = set()
    for entry in fields.get("checksums-sha256", []):
        parts = entry.split()
        # Every checksum row is validated before the .dsc row is
        # selected, as the release archiver does with the same signed
        # stanza: one malformed or unsafe row, or one filename listed
        # twice, makes the signed stanza malformed.
        if (
            len(parts) != 3
            or not re.fullmatch(r"[0-9a-fA-F]{64}", parts[0])
            or not parts[1].isdigit()
            or "/" in parts[2]
            or parts[2] in (".", "..")
            or "\\" in parts[2]
        ):
            sys.exit(2)
        if parts[2] in listed:
            sys.exit(2)
        listed.add(parts[2])
        if parts[2] != dsc_file:
            continue
        found = f"{directory}\t{parts[0].lower()}\t{parts[1]}"
    if found is None:
        sys.exit(2)
    print(found)
sys.exit(0 if matched is not None else 1)
PY
}

# "<Source>\t<Version>" of the .dsc in $1, exit 2 when either is absent.
# Plain and clear-signed forms are both read: the armor headers of a
# clear-signed .dsc are skipped (the blank line after them is not the end of
# the stanza), and parsing stops at the PGP signature.
dsc_source_version() {
    python3 - "$1" <<'PY'
import sys

try:
    with open(sys.argv[1], encoding="utf-8", errors="replace") as f:
        lines = f.read().splitlines()
except OSError:
    sys.exit(2)
fields = {}
current = None
in_armor = False
started = False
for line in lines:
    if line.startswith("-----BEGIN PGP SIGNATURE"):
        break
    if line.startswith("-----BEGIN PGP SIGNED MESSAGE"):
        in_armor = True
        continue
    if in_armor:
        if not line.strip():
            in_armor = False
        continue
    if line.startswith("- "):
        line = line[2:]
    if not line.strip():
        if started:
            break
        continue
    if line[0] in " \t" and current is not None:
        continue
    if ":" in line:
        name, value = line.split(":", 1)
        current = name.strip().lower()
        if current in ("source", "version") and current in fields:
            sys.exit(2)
        fields[current] = value.strip()
        started = True
    else:
        current = None
src = fields.get("source", "")
ver = fields.get("version", "")
if not src or not ver:
    sys.exit(2)
print(f"{src}\t{ver}")
PY
}

# Valid Launchpad publication windows for source $2 at version $3 on series
# $4 in the API answer $1: one "<YYYYMMDDTHHMMSSZ>\t<pocket>" line per
# candidate snapshot timestamp inside a publication window. A candidate is
# accepted only for the primary archive, the exact series and a Release,
# Updates or Security pocket. A Deleted publication qualifies only with a
# usable date_published, and its date_removed ends the window when
# date_superseded is absent. Candidates are intersected with Ubuntu
# snapshot coverage, which starts on 1 March 2023: an older window that
# reaches coverage gets the first covered timestamp inside it, and none is
# ever emitted outside the publication window. An open window (no
# superseding instant) has no middle to probe, and the signed snapshot
# index lags the Launchpad publication record by minutes to hours
# (measured 2026-12-11 on jammy-updates: the pair appeared between 15
# minutes and 6 hours after date_published), so its first probe is
# followed by wider ones, all still inside the open window, matching the
# Python archiver. No candidate later than the present instant is ever
# emitted, in any window: a future timestamp is not a fixed snapshot
# (snapshot.ubuntu.com serves the latest available state there). Exit 1
# when no entry qualifies, 2 when the file is no publication list, 3
# when a matching publication exists but its dates are missing or
# unusable, so no candidate can be named for it, 7 when a matching
# publication has usable dates but its window ends before snapshot
# coverage, so the publication exists yet no signed snapshot can verify
# it, and 8 when a matching publication's window opens only in the
# future, so no snapshot candidate can be named for it yet.
lp_candidates() {
    python3 - "$1" "$2" "$3" "$4" <<'PY'
import json
import sys
from datetime import datetime, timedelta, timezone

def parse_dt(value):
    if not isinstance(value, str) or not value.strip():
        return None
    text = value.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)

try:
    with open(sys.argv[1], encoding="utf-8") as f:
        entries = json.load(f)["entries"]
    if not isinstance(entries, list):
        raise TypeError("entries is not a list")
# RecursionError: a response nested past Python's JSON limit is an
# unreadable page (exit 2), exactly as in the release archiver, never a
# "no matching publication" (exit 1).
except (OSError, ValueError, KeyError, TypeError, AttributeError, RecursionError):
    sys.exit(2)
src, ver, series = sys.argv[2], sys.argv[3], sys.argv[4]
pockets = {
    "Release": series,
    "Updates": series + "-updates",
    "Security": series + "-security",
    series: series,
    series + "-updates": series + "-updates",
    series + "-security": series + "-security",
}
allowed_status = ("Published", "Pending", "Superseded", "Obsolete", "Deleted")
snapshot_coverage_start = datetime(2023, 3, 1, tzinfo=timezone.utc)
seen = set()
printed = False
matching_unusable = False
matching_dated = False
matching_outside = False
matching_future = False
now = datetime.now(timezone.utc)
for entry in entries:
    if not isinstance(entry, dict):
        continue
    if entry.get("source_package_name") != src or entry.get("source_package_version") != ver:
        continue
    archive = entry.get("archive_link") or entry.get("archive") or ""
    if not isinstance(archive, str) or not archive:
        continue
    archive = archive.rstrip("/")
    if archive != "primary" and not archive.endswith("/+archive/primary"):
        continue
    link = entry.get("distro_series_link") or entry.get("distroseries_link") or ""
    if isinstance(link, str) and link:
        entry_series = link.rstrip("/").rsplit("/", 1)[-1]
    else:
        entry_series = entry.get("series_name") or entry.get("series") or ""
    if entry_series != series:
        continue
    raw_pocket = entry.get("pocket")
    if not isinstance(raw_pocket, str):
        continue
    pocket = pockets.get(raw_pocket)
    if pocket is None:
        continue
    if entry.get("status") not in allowed_status:
        continue
    # From here the entry is a matching primary archive publication for
    # this series and pocket, so unusable or missing dates are reported
    # as such (exit 3) instead of looking like no publication at all.
    # Normalizing the timestamps (including the UTC conversion, which
    # overflows for an instant such as 9999-12-31T23:59:59-01:00) and
    # the whole-second alignment below stay inside this per-entry guard:
    # an overflow skips this entry only and cannot hide a later one.
    try:
        published = parse_dt(entry.get("date_published"))
        if published is None:
            matching_unusable = True
            continue
        matching_dated = True
        # A present but invalid end date (0, false, "", "garbage") is
        # invalid, not absent: only a truly absent date_superseded falls
        # back to date_removed. parse_dt returns None for any non-string
        # and for the empty string.
        raw_superseded = entry.get("date_superseded")
        superseded = parse_dt(raw_superseded) if raw_superseded is not None else None
        if raw_superseded is not None and superseded is None:
            matching_unusable = True
            continue
        if raw_superseded is None:
            raw_removed = entry.get("date_removed")
            removed = parse_dt(raw_removed) if raw_removed is not None else None
            if raw_removed is not None and removed is None:
                matching_unusable = True
                continue
            superseded = removed
        if superseded is not None and superseded <= published:
            matching_unusable = True
            continue
        # Snapshot timestamps name whole seconds, so align the window
        # first: the first whole second at or after publication and the
        # last whole second before superseding. Truncating a fractional
        # instant with strftime alone could name a second outside the
        # window. Arithmetic that overflows the representable date
        # range (9999-12-31 with a fractional part, aligned up a second)
        # skips this entry only; a later entry can still supply
        # candidates.
        first_whole = published.replace(microsecond=0)
        if published.microsecond:
            first_whole += timedelta(seconds=1)
        last_whole = None
        window_end = None
        if superseded is not None:
            last_whole = superseded.replace(microsecond=0)
            if last_whole == superseded:
                last_whole -= timedelta(seconds=1)
            if last_whole < first_whole:
                matching_unusable = True
                continue
            window_end = last_whole + timedelta(seconds=1)
        # A window that ends before snapshot coverage cannot be verified
        # by any signed snapshot (exit 7); a window that opens only in
        # the future cannot either (exit 8), and the two must not share
        # a status: the future-time guard below discards every candidate
        # of such a window.
        if last_whole is not None and last_whole < snapshot_coverage_start:
            matching_outside = True
        if first_whole > now:
            matching_future = True
        # Clamp the start to snapshot coverage before every offset, as
        # the Python archiver does: a bounded window that opens before
        # 1 March 2023 but ends inside coverage computes its midpoint
        # (and its +60s and +1s probes) from the first covered second,
        # not from the pre-coverage publication instant. The exact
        # coverage boundary stays the first probe when the window
        # straddles coverage, and the ordering within coverage is
        # otherwise unchanged.
        effective_start = first_whole
        if effective_start < snapshot_coverage_start:
            effective_start = snapshot_coverage_start
        candidates = []
        if first_whole < snapshot_coverage_start and (last_whole is None or snapshot_coverage_start <= last_whole):
            candidates.append(snapshot_coverage_start)
        candidates.append(effective_start + timedelta(seconds=60))
        if window_end is not None:
            # Midpoint of the exclusive window, as the Python archiver
            # computes it (window_end minus effective_start, halved):
            # for 1 January to 1 February that is 16 January
            # 12:00:00Z, not 11:59:59Z from halving the inclusive last
            # second.
            candidates.append(effective_start + timedelta(seconds=int((window_end - effective_start).total_seconds()) // 2))
            # 60 seconds before the exclusive window end, as the Python
            # archiver probes (window_end - 60s), not 60 seconds before
            # the inclusive last whole second.
            candidates.append(window_end - timedelta(seconds=60))
        else:
            # An open window has no end to probe near, and the signed
            # snapshot index lags the publication record by minutes to
            # hours, so the probes widen while staying inside the open
            # window, as the Python archiver computes them.
            for seconds in (900, 3600, 21600, 86400):
                candidates.append(effective_start + timedelta(seconds=seconds))
        candidates.append(effective_start + timedelta(seconds=1))
        candidates.append(effective_start)
    except OverflowError:
        matching_unusable = True
        continue
    for candidate in candidates:
        candidate = candidate.replace(microsecond=0)
        if candidate < first_whole:
            continue
        if candidate < snapshot_coverage_start:
            continue
        if last_whole is not None and candidate > last_whole:
            continue
        if candidate > now:
            # A future timestamp is not a fixed snapshot:
            # snapshot.ubuntu.com serves the latest available state at a
            # future stamp, so only moments up to the present are emitted.
            continue
        stamp = candidate.strftime("%Y%m%dT%H%M%SZ")
        key = (stamp, pocket)
        if key in seen:
            continue
        seen.add(key)
        print(f"{stamp}\t{pocket}")
        printed = True
sys.exit(0 if printed else 3 if matching_unusable else 8 if matching_future else 7 if matching_outside else 3 if matching_dated else 1)
PY
}

# The next_collection_link of the Launchpad answer in $1. Exit 0 and
# print the link when it is a string on the Launchpad API host with no
# whitespace or control characters; exit 1 when the answer has no next
# page (the link is absent or null, so the search completed); exit 2
# when a link is present but malformed (not a string, not on that host,
# or carrying characters no request target may carry), so the caller
# can keep pagination failure separate from a completed search. The
# link itself is never printed by the caller on any failure path.
# Rebuild a followed Launchpad pagination link from the known endpoint, the
# original filters and a validated ws.start offset only: an injected query
# parameter (for example a credential) in a next_collection_link never
# reaches the fetch. Prints the rebuilt URL, exit 2 when the link carries
# no usable offset.
lp_rebuild_next() {
    python3 - "$1" "$2" "$3" "$4" <<'PY'
import re
import sys
import urllib.parse

link, api_url, source, version = sys.argv[1:5]
parsed = urllib.parse.urlsplit(link)
query = urllib.parse.parse_qs(parsed.query)
start = query.get("ws.start", [])
if len(start) != 1 or not re.fullmatch(r"[1-9][0-9]*", start[0]):
    sys.exit(2)
# ':' stays raw in the version, exactly as the initial api_url builds it
print(f"{api_url}&source_name={urllib.parse.quote(source, safe='')}&version={urllib.parse.quote(version, safe=':')}&ws.start={start[0]}")
PY
}

lp_next_link() {
    python3 - "$1" <<'PY'
import json
import sys

try:
    with open(sys.argv[1], encoding="utf-8") as f:
        data = json.load(f)
# RecursionError: an unreadable page is exit 2, never "no next page" (1).
except (OSError, ValueError, AttributeError, RecursionError):
    sys.exit(2)
if not isinstance(data, dict):
    sys.exit(2)
link = data.get("next_collection_link")
if link is None:
    sys.exit(1)
if not isinstance(link, str) or not link.startswith("https://api.launchpad.net/"):
    sys.exit(2)
if any(ord(char) <= 32 or ord(char) == 127 for char in link):
    sys.exit(2)
print(link)
PY
}

# Globals set by verify_chain: CHAIN_POCKET is the dist pocket that held the
# stanza on success, CHAIN_PROBLEM names the failed link on failure and
# CHAIN_HARD is 1 when the signed chain itself is broken (a bad signature, a
# hash or size mismatch, a malformed signed stanza) rather than a download
# that simply did not answer or a .dsc that is not served.
CHAIN_POCKET=""
CHAIN_PROBLEM=""
CHAIN_HARD=0
# The snapshot base key ("snapshot-<timestamp>") whose decompressed
# Sources indexes are currently active in ARCHIVE_TMP, empty before the
# first snapshot and whenever the current archive is being searched.
ACTIVE_SNAPSHOT_KEY=""

# Bound ARCHIVE_TMP: when advancing to a new snapshot timestamp, delete
# the decompressed Sources indexes of inactive snapshot roots. The
# current archive indexes (archive-*) and every index of the active
# snapshot root (snapshot-<active timestamp>-*) are preserved, so the
# alternate pockets tried for the active root within the same
# verify_chain call, and later pairs that reuse the same active
# timestamp, keep their cached data. Only .sources files are removed;
# a root revisited later simply downloads and re-verifies its index.
prune_inactive_snapshot_indexes() {
    local active_key="$1" cached_file cached_name
    if [ "$active_key" = "$ACTIVE_SNAPSHOT_KEY" ]; then
        return 0
    fi
    ACTIVE_SNAPSHOT_KEY="$active_key"
    case "$active_key" in
        snapshot-*) ;;
        *) return 0 ;;
    esac
    for cached_file in "$ARCHIVE_TMP"/cache/snapshot-*.sources; do
        [ -e "$cached_file" ] || continue
        cached_name="$(basename -- "$cached_file")"
        case "$cached_name" in
            "$active_key"-*) ;;
            *) rm -f -- "$cached_file" ;;
        esac
    done
}

# Prove source $3 at version $4 through the signed chain under base $1
# ("https://archive.ubuntu.com/ubuntu" or one snapshot root), searching the
# dist pockets named after it and caching cleartext and decompressed
# Sources under key $2 in the private temporary directory. Exit 0 when the
# exact stanza and its .dsc verify, 1 when no index in any searched pocket
# holds the pair, 2 when a chain link is broken or a download exhausts its
# retries.
verify_chain() {
    local base="$1" base_key="$2" src="$3" srcver="$4"
    shift 4
    local pockets=("$@")
    CHAIN_POCKET=""
    CHAIN_PROBLEM=""
    CHAIN_HARD=0
    case "$src" in
        "" | */* | *..*)
            CHAIN_PROBLEM="source $src $srcver has an unsafe source package name for the signed archive chain"
            CHAIN_HARD=1
            return 2
            ;;
    esac
    if [[ "$srcver" =~ [[:space:]/\\] ]]; then
        CHAIN_PROBLEM="source $src $srcver has an unsafe source version for the signed archive chain"
        CHAIN_HARD=1
        return 2
    fi
    # Advancing to a new snapshot timestamp prunes the decompressed
    # indexes of inactive snapshot roots before this root is searched;
    # the current archive and the active root are preserved (see
    # prune_inactive_snapshot_indexes).
    prune_inactive_snapshot_indexes "$base_key"
    local dsc_file="${src}_${srcver#*:}.dsc"
    local first_transient=""
    local pocket comp rel signed_hash signed_size entry st clear_file tmp_in clear_tmp inrelease_url expected_codename
    local sources_url canonical_url canonical_st sources_file tmp_xz tmp_plain actual_size actual_hash found dir_field dsc_hash dsc_size dsc_url tmp_dsc got got_src got_ver cache_tag pocket_key acquire_by_hash=0
    for pocket in "${pockets[@]}"; do
        pocket_key="$(sanitize_key "$base_key-$pocket")"
        clear_file="$ARCHIVE_TMP/cache/$pocket_key.clear"
        if [ ! -f "$clear_file" ]; then
            inrelease_url="$base/dists/$pocket/InRelease"
            tmp_in="$ARCHIVE_TMP/work/inrelease-$pocket_key.tmp"
            st=0
            fetch_dsc "$inrelease_url" "$tmp_in" || st=$?
            if [ "$st" -eq 1 ]; then
                # No such page: remove any staged bytes before moving on.
                rm -f -- "$tmp_in"
                # A pocket whose InRelease is not served was not read at
                # all: record it as a soft failure, so a later "absent"
                # verdict can say the pocket was unread, not verified
                # empty. A complete later pocket or snapshot still
                # succeeds above.
                first_transient="${first_transient:-source $src $srcver: the signed Ubuntu archive chain did not read $inrelease_url: that InRelease is not served}"
                continue
            fi
            if [ "$st" -ne 0 ]; then
                # Transient failure may have written partial bytes: remove
                # them before another root is tried.
                rm -f -- "$tmp_in"
                first_transient="${first_transient:-source $src $srcver: the signed Ubuntu archive chain is broken at $inrelease_url: the download did not answer after its retries}"
                continue
            fi
            clear_tmp="$ARCHIVE_TMP/work/clear-$pocket_key.tmp"
            if ! gpgv --keyring "${AEROFTP_ARCHIVE_KEYRING:-/usr/share/keyrings/ubuntu-archive-keyring.gpg}" --output "$clear_tmp" "$tmp_in" 2>/dev/null; then
                rm -f -- "$tmp_in" "$clear_tmp"
                CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $inrelease_url: gpgv rejected its signature against ${AEROFTP_ARCHIVE_KEYRING:-/usr/share/keyrings/ubuntu-archive-keyring.gpg}"
                CHAIN_HARD=1
                return 2
            fi
            expected_codename="$pocket"
            case "$expected_codename" in
                *-updates) expected_codename="${expected_codename%-updates}" ;;
                *-security) expected_codename="${expected_codename%-security}" ;;
            esac
            identity_status=0
            inrelease_identity "$clear_tmp" "$pocket" || identity_status=$?
            if [ "$identity_status" -ne 0 ]; then
                rm -f -- "$tmp_in" "$clear_tmp"
                if [ "$identity_status" -eq 2 ]; then
                    CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $inrelease_url: its signed InRelease repeats a Suite or Codename field"
                else
                    CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $inrelease_url: its signed Suite and Codename do not match the requested pocket $pocket and series $expected_codename"
                fi
                CHAIN_HARD=1
                return 2
            fi
            rm -f -- "$tmp_in"
            mv -- "$clear_tmp" "$clear_file"
        fi
        acquire_by_hash=0
        if inrelease_acquire_by_hash "$clear_file"; then
            acquire_by_hash=1
        fi
        for comp in main universe restricted multiverse; do
            rel="$comp/source/Sources.xz"
            sources_url="$base/dists/$pocket/$rel"
            entry=""
            st=0
            entry="$(inrelease_entry "$clear_file" "$rel" 2>/dev/null)" || st=$?
            if [ "$st" -eq 1 ]; then
                continue
            fi
            if [ "$st" -ne 0 ]; then
                CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $sources_url: its entry in the signed InRelease at $base/dists/$pocket/InRelease is malformed"
                CHAIN_HARD=1
                return 2
            fi
            read -r signed_hash signed_size <<< "$entry"
            canonical_url="$base/dists/$pocket/$rel"
            if [ "$acquire_by_hash" -eq 1 ]; then
                rel="$comp/source/by-hash/SHA256/$signed_hash"
                sources_url="$base/dists/$pocket/$rel"
            fi
            cache_tag="$(sanitize_key "$base_key-$pocket-$comp")"
            sources_file="$ARCHIVE_TMP/cache/$cache_tag.sources"
            if [ ! -f "$sources_file" ]; then
                tmp_xz="$ARCHIVE_TMP/work/sources-$cache_tag.xz.tmp"
                st=0
                fetch_dsc "$sources_url" "$tmp_xz" || st=$?
                if [ "$st" -eq 1 ] && [ "$acquire_by_hash" -eq 1 ]; then
                    # A by-hash Sources URL the server does not serve
                    # (404 or 410) falls back to the canonical Sources.xz
                    # of the same pocket and component. The downloaded
                    # bytes are accepted only when the signed SHA-256
                    # and size check below matches, so this cannot weaken
                    # the chain; a mismatch stays a hard failure there.
                    canonical_st=0
                    fetch_dsc "$canonical_url" "$tmp_xz" || canonical_st=$?
                    if [ "$canonical_st" -eq 0 ]; then
                        sources_url="$canonical_url"
                        st=0
                    elif [ "$canonical_st" -eq 1 ]; then
                        # Both the by-hash and canonical URLs return
                        # 404/410: the index is simply not served, so
                        # record a soft failure and keep searching later
                        # pockets and the snapshot fallback. Signature,
                        # digest and size failures below stay hard.
                        rm -f -- "$tmp_xz"
                        first_transient="${first_transient:-source $src $srcver: the signed InRelease for $pocket names $canonical_url but that file is not served (the by-hash URL $base/dists/$pocket/$comp/source/by-hash/SHA256/$signed_hash is not served either)}"
                        continue
                    else
                        # A terminally failed download may have written
                        # partial bytes: remove them before advancing,
                        # so they cannot accumulate in the work folder.
                        # Verified cache entries are never touched here.
                        rm -f -- "$tmp_xz"
                        first_transient="${first_transient:-source $src $srcver: the signed Ubuntu archive chain is broken at $canonical_url: the download did not answer after its retries}"
                        continue
                    fi
                fi
                if [ "$st" -eq 1 ]; then
                    # The canonical URL returns 404/410 with no by-hash
                    # URL advertised: not served is a soft failure, so
                    # later pockets and the snapshot fallback are tried.
                    rm -f -- "$tmp_xz"
                    first_transient="${first_transient:-source $src $srcver: the signed InRelease for $pocket names $sources_url but that file is not served}"
                    continue
                fi
                if [ "$st" -ne 0 ]; then
                    # Remove any partial bytes a terminally failed
                    # download wrote before advancing to the next
                    # component or snapshot (verified cache entries
                    # are preserved).
                    rm -f -- "$tmp_xz"
                    first_transient="${first_transient:-source $src $srcver: the signed Ubuntu archive chain is broken at $sources_url: the download did not answer after its retries}"
                    continue
                fi
                actual_size="$(stat -c %s -- "$tmp_xz")"
                actual_hash="$(sha256_of "$tmp_xz")"
                if [ "$actual_size" != "$signed_size" ] || [ "$actual_hash" != "$signed_hash" ]; then
                    rm -f -- "$tmp_xz"
                    CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $sources_url: its SHA-256 or size does not match the signed InRelease entry"
                    CHAIN_HARD=1
                    return 2
                fi
                tmp_plain="$ARCHIVE_TMP/work/sources-$cache_tag.tmp"
                if ! xz -dc -- "$tmp_xz" > "$tmp_plain" 2>/dev/null; then
                    rm -f -- "$tmp_xz" "$tmp_plain"
                    CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $sources_url: xz could not decompress the file the signed InRelease verified"
                    CHAIN_HARD=1
                    return 2
                fi
                rm -f -- "$tmp_xz"
                mv -- "$tmp_plain" "$sources_file"
            fi
            found=""
            st=0
            found="$(sources_find "$sources_file" "$src" "$srcver" "$dsc_file" 2>/dev/null)" || st=$?
            if [ "$st" -eq 1 ]; then
                continue
            fi
            if [ "$st" -ne 0 ]; then
                CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $sources_url: the exact stanza is malformed or duplicated, names an unsafe Directory, or has no signed .dsc checksum"
                CHAIN_HARD=1
                return 2
            fi
            IFS=$'\t' read -r dir_field dsc_hash dsc_size <<< "$found"
            if ! [[ "$dir_field" =~ ^pool/[A-Za-z0-9][A-Za-z0-9._+~-]*/[A-Za-z0-9][A-Za-z0-9._+~-]*/[A-Za-z0-9][A-Za-z0-9._+~-]*$ ]] || [[ "$dir_field" == *".."* ]]; then
                CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $sources_url: it names the unsafe Directory $dir_field"
                CHAIN_HARD=1
                return 2
            fi
            dsc_url="$base/$dir_field/$dsc_file"
            tmp_dsc="$ARCHIVE_TMP/work/dsc-$cache_tag-$(sanitize_key "$src").tmp"
            st=0
            fetch_dsc "$dsc_url" "$tmp_dsc" || st=$?
            if [ "$st" -eq 1 ]; then
                # A signed stanza naming a .dsc the server does not serve
                # (404 or 410) is not a broken signed chain: signature,
                # Suite/Codename and hash or size failures stay hard
                # above and below, but this pair stays eligible for the
                # Launchpad window and a complete signed snapshot, and a
                # snapshot missing the .dsc likewise leaves the next
                # snapshot candidate to try. The error body stays behind
                # no longer: remove it before another root is tried.
                rm -f -- "$tmp_dsc"
                first_transient="${first_transient:-source $src $srcver: $dsc_url is named by the signed Sources at $sources_url but is not served there, so that signed chain cannot verify it}"
                continue
            fi
            if [ "$st" -ne 0 ]; then
                # A terminally failed download may have written a partial
                # body: remove it before another root is tried, so failed
                # .dsc bodies cannot accumulate in the work folder.
                rm -f -- "$tmp_dsc"
                first_transient="${first_transient:-source $src $srcver: the signed Ubuntu archive chain is broken at $dsc_url: the download did not answer after its retries}"
                continue
            fi
            actual_size="$(stat -c %s -- "$tmp_dsc")"
            actual_hash="$(sha256_of "$tmp_dsc")"
            if [ "$actual_size" != "$dsc_size" ] || [ "$actual_hash" != "$dsc_hash" ]; then
                rm -f -- "$tmp_dsc"
                CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $dsc_url: it does not match the signed SHA-256 and size in $sources_url"
                CHAIN_HARD=1
                return 2
            fi
            got=""
            st=0
            got="$(dsc_source_version "$tmp_dsc" 2>/dev/null)" || st=$?
            if [ "$st" -ne 0 ]; then
                rm -f -- "$tmp_dsc"
                CHAIN_PROBLEM="source $src $srcver: the signed Ubuntu archive chain is broken at $dsc_url: it has no Source and Version matching the signed Sources at $sources_url"
                CHAIN_HARD=1
                return 2
            fi
            IFS=$'\t' read -r got_src got_ver <<< "$got"
            rm -f -- "$tmp_dsc"
            if [ "$got_src" != "$src" ] || [ "$got_ver" != "$srcver" ]; then
                CHAIN_PROBLEM="$dsc_url is source ${got_src:-?} ${got_ver:-?}, not $src $srcver"
                CHAIN_HARD=1
                return 2
            fi
            CHAIN_POCKET="$pocket"
            return 0
        done
    done
    if [ -n "$first_transient" ]; then
        CHAIN_PROBLEM="$first_transient"
        CHAIN_HARD=0
        return 2
    fi
    return 1
}

# The verified cache (AEROFTP_DSC_CACHE, optional): one line per source
# version this script verified live through the signed chain in an earlier
# run, "<series> <source> <version> <archive|snapshot> <UTC time in exact
# YYYY-MM-DDTHH:MM:SSZ form>". A pair
# is accepted without the network, and the log says it came from the
# cache, only when the record names the current VERSION_CODENAME series
# in exactly that form. Only a pair verified live in this run is appended,
# with the current series, how and when; a pair read from the cache is
# never written again. Lines in another form, other-series records and
# legacy api, dsc or pool lines included, are ignored and verify live.
# True only for an exact UTC timestamp "YYYY-MM-DDTHH:MM:SSZ" naming a
# real calendar second: the field shape is checked here and the date
# itself (month, day including leap years, hour, minute, second) with
# Python. A malformed value is not a cache record, so its pair verifies
# live instead of being taken from the cache.
valid_dsc_cache_timestamp() {
    [[ "$1" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]] || return 1
    python3 - "$1" <<'PY'
import sys
from datetime import datetime

try:
    datetime.strptime(sys.argv[1], "%Y-%m-%dT%H:%M:%SZ")
except ValueError:
    sys.exit(1)
PY
}

DSC_CACHE="${AEROFTP_DSC_CACHE:-}"
declare -A DSC_CACHED=()
if [ -n "$DSC_CACHE" ] && [ -f "$DSC_CACHE" ]; then
    while read -r c_series c_src c_ver c_via c_when c_rest; do
        [ -n "$SERIES" ] && [ "$c_series" = "$SERIES" ] || continue
        case "$c_via" in archive | snapshot) ;; *) continue ;; esac
        [ -z "$c_rest" ] && valid_dsc_cache_timestamp "$c_when" && DSC_CACHED["$c_src $c_ver"]="$c_via $c_when"
    done < "$DSC_CACHE"
fi
DSC_LIVE=0
DSC_FROM_CACHE=0

# Try the snapshot candidates in $1 (newline-separated "stamp<TAB>pocket"
# lines) for source $2 version $3, in order. Sets TRY_OK=1 with
# FOUND_POCKET/FOUND_TS when one verifies, TRY_HARD=1 with
# TRY_HARD_PROBLEM when the signed chain is broken at once (which must
# stop any later candidate), and otherwise TRY_TRIED (the roots tried)
# and TRY_PROBLEM (the last soft chain problem).
try_snapshot_candidates() {
    TRY_OK=0 TRY_HARD=0 TRY_TRIED="" TRY_PROBLEM="" FOUND_POCKET="" FOUND_TS=""
    local cand_ts="" cand_pocket="" snap_status=0 pocket_try=""
    local try_pockets=()
    while IFS=$'\t' read -r cand_ts cand_pocket; do
        [ -n "$cand_ts" ] || continue
        TRY_TRIED="${TRY_TRIED:+$TRY_TRIED }$SNAPSHOT_BASE_PREFIX/$cand_ts/"
        try_pockets=("$cand_pocket")
        for pocket_try in "${SERIES_POCKETS[@]}"; do
            [ "$pocket_try" = "$cand_pocket" ] || try_pockets+=("$pocket_try")
        done
        # Advancing to this snapshot timestamp prunes the decompressed
        # indexes of inactive snapshot roots; every pocket tried below
        # shares this active root.
        prune_inactive_snapshot_indexes "snapshot-$cand_ts"
        snap_status=0
        verify_chain "$SNAPSHOT_BASE_PREFIX/$cand_ts" "snapshot-$cand_ts" "$2" "$3" "${try_pockets[@]}" || snap_status=$?
        if [ "$snap_status" -eq 0 ]; then
            TRY_OK=1
            FOUND_POCKET="$CHAIN_POCKET"
            FOUND_TS="$cand_ts"
            return 0
        elif [ "$snap_status" -eq 2 ] && [ "$CHAIN_HARD" -eq 1 ]; then
            # A broken signed chain is fatal at once: a bad signature, a
            # Suite or Codename mismatch, malformed signed data or a hash
            # or size mismatch must not fall through to a later snapshot.
            # Only missing or transient downloads and a 404 or 410 pool
            # file (soft) may advance to the next candidate.
            TRY_HARD=1
            TRY_HARD_PROBLEM="$CHAIN_PROBLEM"
            return 0
        elif [ "$snap_status" -eq 2 ]; then
            TRY_PROBLEM="$CHAIN_PROBLEM"
        fi
    done <<< "$1"
    return 0
}

# Sets DSC_PROBLEM: empty when the source version is verified through the
# signed Ubuntu archive chain, else why not, naming the failed chain link.
# Each source version is checked once (in this shell, not a subshell, so
# the cache holds).
declare -A DSC_CHECKED=()
DSC_PROBLEM=""
dsc_problem() {
    local src="$1" srcver="$2" key="$1 $2"
    if [ -n "${DSC_CHECKED[$key]+x}" ]; then
        DSC_PROBLEM="${DSC_CHECKED[$key]}"
        return
    fi
    if [ -n "${DSC_CACHED[$key]+x}" ]; then
        local cached="${DSC_CACHED[$key]}"
        echo "source $src $srcver: from the verified cache (verified by ${cached%% *} at ${cached#* })"
        DSC_FROM_CACHE=$((DSC_FROM_CACHE + 1))
        DSC_CHECKED[$key]=""
        DSC_PROBLEM=""
        return
    fi
    local problem="" via="" found_pocket="" found_ts="" st=0 soft_current=""
    local api_url="$DSC_API&source_name=${src//+/%2B}&version=${srcver//+/%2B}"
    if [ -z "$SERIES" ]; then
        problem="source $src $srcver cannot be checked: VERSION_CODENAME is missing or malformed in $OS_RELEASE_FILE, so no signed Ubuntu archive pocket can be searched"
    else
        verify_chain "$ARCHIVE_BASE" "archive" "$src" "$srcver" "${SERIES_POCKETS[@]}" || st=$?
        if [ "$st" -eq 0 ]; then
            via="archive"
            found_pocket="$CHAIN_POCKET"
        elif [ "$st" -eq 2 ] && [ "$CHAIN_HARD" -eq 1 ]; then
            problem="$CHAIN_PROBLEM"
        else
            if [ "$st" -eq 2 ]; then
                soft_current="$CHAIN_PROBLEM"
            fi
            # When the current signed chain listed the pair but could not
            # verify it, the failure lead says that instead of claiming
            # the indexes do not list the pair at all.
            local absent_lead
            if [ -n "$soft_current" ]; then
                absent_lead="the current signed chain did not verify source $src $srcver ($soft_current)"
            else
                absent_lead="source $src $srcver is absent from every current signed Ubuntu archive index (${SERIES_POCKETS[*]})"
            fi
            local body="$ARCHIVE_TMP/work/lp-$(sanitize_key "$src-$srcver").json"
            local api_status=0
            fetch_dsc "$api_url" "$body" 6 || api_status=$?
            if [ "$api_status" -eq 1 ]; then
                if [ -n "$soft_current" ]; then
                    problem="$soft_current; Launchpad supplied no fallback candidate for it ($api_url)"
                else
                    problem="source $src $srcver is not in the Ubuntu archive (Launchpad has no publication of it in the primary archive: $api_url): a PPA, another repository, or a version the archive does not have"
                fi
            elif [ "$api_status" -ne 0 ]; then
                problem="$absent_lead, and Launchpad did not answer (its API $api_url), so the signed chain cannot be checked: the build stops; run it again when Launchpad answers"
            else
                local cand="" cand_status=0 snap_ok=0
                local tried="" last_chain_problem="" last_chain_hard_problem=""
                local new_cand="" c_ts="" c_pk=""
                # Follow next_collection_link for at most five pages, applying
                # the same lp_candidates filters and dates to every page and
                # collecting their candidates in page order. Each page's
                # candidates are tried before the next page is fetched, so a
                # complete signed snapshot from an earlier page never waits
                # for the retries of a page it does not need.
                # Pagination failure is tracked apart from candidate and
                # snapshot resolution: lp_incomplete_reason names the
                # page and the outcome only (never a followed link,
                # which can carry credentials), and is reported only
                # when no collected candidate verifies. A complete
                # signed snapshot from an earlier page still succeeds.
                local lp_url="$api_url" lp_next="" lp_rebuilt="" lp_page_cand="" lp_page_status=0 lp_fetch_status=0 lp_next_status=0 lp_malformed=0 lp_unusable=0 lp_outside=0 lp_future=0 lp_pages=0 lp_capped=0 lp_next_bad=0 lp_incomplete_reason=""
                while [ -n "$lp_url" ] && [ "$lp_pages" -lt 5 ]; do
                    lp_pages=$((lp_pages + 1))
                    if [ "$lp_pages" -gt 1 ]; then
                        lp_fetch_status=0
                        fetch_dsc "$lp_url" "$body" 6 2>/dev/null || lp_fetch_status=$?
                        if [ "$lp_fetch_status" -ne 0 ]; then
                            if [ "$lp_fetch_status" -eq 1 ]; then
                                lp_incomplete_reason="page $lp_pages has no such page"
                            else
                                lp_incomplete_reason="page $lp_pages did not answer after its retries"
                            fi
                            break
                        fi
                    fi
                    lp_next=""
                    lp_next_status=0
                    lp_next="$(lp_next_link "$body" 2>/dev/null)" || lp_next_status=$?
                    lp_page_status=0
                    lp_page_cand="$(lp_candidates "$body" "$src" "$srcver" "$SERIES" 2>/dev/null)" || lp_page_status=$?
                    case "$lp_page_status" in
                        0)
                            if [ -n "$lp_page_cand" ]; then
                                # Deduplicate across pages before trying:
                                # the same stamp/pocket on two pages is
                                # verified once, not twice with its retries.
                                new_cand=""
                                while IFS=$'\t' read -r c_ts c_pk; do
                                    [ -n "$c_ts" ] || continue
                                    # Herestring, not a pipe: under pipefail a
                                    # grep -q that closes early could fail the
                                    # pipeline and let a duplicate through.
                                    if [ -n "$cand" ] && grep -qxF -- "$c_ts	$c_pk" <<< "$cand"; then
                                        continue
                                    fi
                                    if [ -n "$cand" ]; then
                                        cand="$cand
$c_ts	$c_pk"
                                    else
                                        cand="$c_ts	$c_pk"
                                    fi
                                    new_cand="${new_cand:+$new_cand$'\n'}$c_ts	$c_pk"
                                done <<< "$lp_page_cand"
                                if [ -n "$new_cand" ]; then
                                    # Try this page's candidates now, before
                                    # any later page is fetched.
                                    try_snapshot_candidates "$new_cand" "$src" "$srcver"
                                    tried="${tried:+$tried }$TRY_TRIED"
                                    if [ "$TRY_OK" -eq 1 ]; then
                                        snap_ok=1
                                        via="snapshot"
                                        found_pocket="$FOUND_POCKET"
                                        found_ts="$FOUND_TS"
                                        break
                                    fi
                                    if [ "$TRY_HARD" -eq 1 ]; then
                                        last_chain_hard_problem="$TRY_HARD_PROBLEM"
                                        break
                                    fi
                                    # Keep the last nonempty soft problem: a
                                    # later page with only absent candidates
                                    # must not erase the real reason.
                                    [ -n "$TRY_PROBLEM" ] && last_chain_problem="$TRY_PROBLEM"
                                fi
                            fi
                            ;;
                        2)
                            lp_malformed=1
                            lp_incomplete_reason="page $lp_pages is not a publication list"
                            ;;
                        3) lp_unusable=1 ;;
                        7) lp_outside=1 ;;
                        8) lp_future=1 ;;
                    esac
                    if [ "$lp_page_status" -eq 2 ]; then
                        break
                    fi
                    if [ "$lp_next_status" -eq 1 ]; then
                        # No next page: the search completed.
                        break
                    fi
                    if [ "$lp_next_status" -eq 2 ]; then
                        lp_next_bad=1
                        lp_incomplete_reason="page $lp_pages has a malformed next_collection_link"
                        break
                    fi
                    lp_rebuilt=""
                    lp_rebuilt="$(lp_rebuild_next "$lp_next" "$DSC_API" "$src" "$srcver")" || {
                        lp_next_bad=1
                        lp_incomplete_reason="page $lp_pages has a next_collection_link without a valid ws.start"
                        break
                    }
                    if [ "$lp_rebuilt" = "$lp_url" ]; then
                        lp_next_bad=1
                        lp_incomplete_reason="page $lp_pages repeats its next_collection_link"
                        break
                    fi
                    lp_url="$lp_rebuilt"
                    # Still another page after the fifth: the search is
                    # capped, not completed, so a later "no publication"
                    # verdict must not be claimed for the unseen pages.
                    if [ "$lp_pages" -ge 5 ]; then
                        lp_capped=1
                        lp_incomplete_reason="the search hit the five-page cap after page 5"
                        break
                    fi
                done
                if [ -n "$cand" ]; then
                    cand="$(printf '%s\n' "$cand" | awk '!seen[$0]++')"
                    cand_status=0
                elif [ "$lp_malformed" -eq 1 ]; then
                    cand_status=2
                elif [ -n "$lp_incomplete_reason" ] && [ "$lp_fetch_status" -ne 0 ]; then
                    cand_status=4
                elif [ "$lp_capped" -eq 1 ]; then
                    cand_status=5
                elif [ "$lp_next_bad" -eq 1 ]; then
                    cand_status=6
                elif [ "$lp_unusable" -eq 1 ]; then
                    cand_status=3
                elif [ "$lp_future" -eq 1 ]; then
                    cand_status=8
                elif [ "$lp_outside" -eq 1 ]; then
                    cand_status=7
                else
                    cand_status=1
                fi
                if [ "$cand_status" -eq 4 ]; then
                    # Report the failed page and its outcome only: the
                    # followed link can carry credentials in its query.
                    problem="$absent_lead, and the Launchpad publication search did not complete (Launchpad $lp_incomplete_reason), so the signed chain cannot be checked and no completed search is claimed: the build stops; run it again when Launchpad answers"
                elif [ "$cand_status" -eq 5 ]; then
                    problem="$absent_lead, and the Launchpad publication search hit the five-page cap (5 pages searched, page 6 was not read), so no in-window signed snapshot candidate could be confirmed from the pages beyond the cap and the build stops"
                elif [ "$cand_status" -eq 6 ]; then
                    problem="$absent_lead, and the Launchpad publication search did not complete (Launchpad $lp_incomplete_reason), so the signed chain cannot be checked and no completed search is claimed: the build stops"
                elif [ "$cand_status" -eq 1 ]; then
                    if [ -n "$soft_current" ]; then
                        problem="$soft_current; Launchpad supplied no fallback candidate for it ($api_url)"
                    else
                        problem="source $src $srcver is not in the Ubuntu archive (Launchpad lists no publication of it in the primary archive for $SERIES: $api_url): a PPA, another repository, or a version the archive does not have"
                    fi
                elif [ "$cand_status" -eq 3 ]; then
                    problem="source $src $srcver has a matching publication in the primary archive for $SERIES but no usable publication date: its missing or unusable date_published, date_superseded or date_removed in the Launchpad answer at $api_url names no in-window signed snapshot, so the signed chain cannot be checked and the build stops"
                    [ -n "$soft_current" ] && problem="$problem; the current chain already failed at $soft_current"
                elif [ "$cand_status" -eq 7 ]; then
                    problem="source $src $srcver has a matching publication in the primary archive for $SERIES, but every publication window ends before Ubuntu snapshot coverage (2023-03-01), so no signed snapshot can verify it ($api_url)"
                    [ -n "$soft_current" ] && problem="$problem; the current chain already failed at $soft_current"
                elif [ "$cand_status" -eq 8 ]; then
                    problem="source $src $srcver has a matching publication in the primary archive for $SERIES, but its publication window opens only in the future, so no signed snapshot can verify it yet ($api_url)"
                    [ -n "$soft_current" ] && problem="$problem; the current chain already failed at $soft_current"
                elif [ "$cand_status" -ne 0 ]; then
                    problem="$absent_lead, and the Launchpad answer at $api_url is not a publication list, so the signed chain cannot be checked"
                elif [ "$snap_ok" -ne 1 ]; then
                    # Every collected candidate was already tried inside the
                    # pagination loop, before any later page was fetched.
                    if [ -n "$last_chain_hard_problem" ]; then
                        problem="source $src $srcver was published in a primary archive publication window for $SERIES, but no in-window signed snapshot verified it (tried $tried): $last_chain_hard_problem"
                    elif [ -n "$last_chain_problem" ]; then
                        problem="source $src $srcver was published in a primary archive publication window for $SERIES, but no in-window signed snapshot verified it (tried $tried): $last_chain_problem"
                    else
                        problem="source $src $srcver was published in a primary archive publication window for $SERIES, but it is absent from the snapshots tried (tried $tried): the signed snapshot chain is broken or absent, so the build stops"
                    fi
                    # No collected candidate verified: name the incomplete
                    # pagination too, when a later page was never read. A
                    # complete page-one snapshot keeps its success above
                    # without this reason.
                    if [ -n "$lp_incomplete_reason" ]; then
                        problem="$problem; the Launchpad publication search did not complete (Launchpad $lp_incomplete_reason), so later pages were not read"
                    fi
                    [ -n "$soft_current" ] && problem="$problem; the current chain already failed at $soft_current"
                fi
            fi
            rm -f -- "$body"
        fi
    fi
    if [ -z "$problem" ]; then
        if [ "$via" = "snapshot" ]; then
            echo "source $src $srcver: verified by the archive signature ($found_pocket, snapshot $found_ts)"
        else
            echo "source $src $srcver: verified by the archive signature ($found_pocket)"
        fi
        DSC_LIVE=$((DSC_LIVE + 1))
        if [ -n "$DSC_CACHE" ]; then
            mkdir -p -- "$(dirname -- "$DSC_CACHE")"
            printf '%s %s %s %s %s\n' "$SERIES" "$src" "$srcver" "$via" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >> "$DSC_CACHE"
        fi
    fi
    DSC_CHECKED[$key]="$problem"
    DSC_PROBLEM="$problem"
}

declare -A CANDIDATE=()

mkdir -p "$OUT_DOC"
missing=()
declare -A lines=()
for rel in "${LIBS[@]}"; do
    rel="${rel#./}"
    pkg="${OWNER[$rel]:--}"
    if [ "$pkg" = "-" ]; then
        missing+=("$rel: no package installed it")
        continue
    fi
    if [ "${pkg:0:1}" = "!" ]; then
        # "!<package> <the path(s) the loader resolves the name to>"
        sole="${pkg#!}"
        missing+=("$rel: only package ${sole%% *} installs that name, but the loader resolves it (ldconfig -p) to ${sole#* }, a file that package does not own")
        continue
    fi
    if [ "${pkg:0:1}" = "~" ]; then
        missing+=("$rel: only package ${pkg#\~} installs that name, but at no path ending in /${rel#fallback/}, so it is not where this file came from")
        continue
    fi
    if [ "${pkg:0:1}" = "?" ]; then
        missing+=("$rel: installed under that name by more than one package (${pkg#\? }), and neither its path nor ldconfig names one")
        continue
    fi
    src="$DOC_ROOT/$pkg/copyright"
    if [ ! -f "$src" ]; then
        missing+=("$rel: package $pkg ships no $src")
        continue
    fi
    version="$(version_of "$pkg")"
    if [ -z "$version" ]; then
        missing+=("$rel: package $pkg has no version or source version in $ADMINDIR")
        continue
    fi
    read -r installed_version src_pkg src_ver _ <<< "$version"
    if [ -z "${CANDIDATE[$pkg]+x}" ]; then
        candidate="$(candidate_of "$pkg")" || candidate=""
        CANDIDATE[$pkg]="$candidate"
    fi
    candidate="${CANDIDATE[$pkg]}"
    if [ -z "$candidate" ] || [ "$candidate" = '(none)' ]; then
        missing+=("$rel: package $pkg has no usable Ubuntu archive candidate from apt-cache policy; cannot prove the installed version is current")
        continue
    fi
    if dpkg --compare-versions "$installed_version" lt "$candidate"; then
        missing+=("$rel: package $pkg is installed at $installed_version, older than the Ubuntu archive candidate $candidate; upgrade it before bundling")
        continue
    fi
    dsc_problem "$src_pkg" "$src_ver"
    if [ -n "$DSC_PROBLEM" ]; then
        missing+=("$rel: package $pkg: $DSC_PROBLEM")
        continue
    fi
    mkdir -p "$OUT_DOC/$pkg"
    cp -L -- "$src" "$OUT_DOC/$pkg/copyright"
    chmod 644 "$OUT_DOC/$pkg/copyright"
    lines["usr/lib/$rel"]="$pkg $version"
done
echo "Source versions: $DSC_LIVE verified live, $DSC_FROM_CACHE from the verified cache"

if [ "${#missing[@]}" -gt 0 ]; then
    echo "ERROR: the AppImage would bundle libraries without their copyright file, or whose source is not one of the Ubuntu archive:" >&2
    printf '  %s\n' "${missing[@]}" >&2
    exit 1
fi

{
    echo "Libraries this AppImage bundles. Each line: the library, the Ubuntu package that provides it and its version, then the Ubuntu source package it was built from, its version, and the Launchpad page of that source version."
    echo "The terms of each package are in usr/share/doc/<package>/copyright."
    echo "Written offer: for at least three years from the date of the AeroFTP $VERSION release, anyone who asks can obtain from us the complete corresponding source code of each library listed here, at the source package version listed, for a charge no more than our cost of providing it. Ask at dev@aeroftp.app, the contact published in SECURITY.md of https://github.com/axpdev-lab/aeroftp. We keep that source, as the Ubuntu archive publishes it, in the release https://github.com/axpdev-lab/aeroftp/releases/tag/appimage-sources until at least three years after the last AeroFTP release that bundles it, where anyone can download it: SOURCES.json there names the file of each source version and its SHA-256."
    echo
    while IFS= read -r path; do
        echo "$path ${lines[$path]}"
    done < <(printf '%s\n' "${!lines[@]}" | LC_ALL=C sort)
} > "$LIST"
chmod 644 "$LIST"
echo "Copied the copyright files of $(printf '%s\n' "${lines[@]}" | cut -d' ' -f1 | sort -u | wc -l) packages for ${#LIBS[@]} bundled libraries"
