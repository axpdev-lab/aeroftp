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
# Every source version listed must be one of the Ubuntu archive, which the
# written offer names. Launchpad's API (getPublishedSources on the primary
# archive) must list that exact source and version as published at some
# time; when the API does not answer, the .dsc of that version is fetched
# from Launchpad, then from the archive's own pool
# (https://archive.ubuntu.com/ubuntu/pool, each component in turn, which
# keeps current versions only), and its Source and Version must be the ones
# dpkg gives. A library from a PPA or another repository, or a version the
# archive does not have, fails the build and is named. A source version none
# of them answers for fails the build too, never a silent pass, unless an
# earlier run verified it live (AEROFTP_DSC_CACHE, below). The log says for
# each source version whether it was verified live or taken from the cache,
# then the counts.
#
# AEROFTP_DSC_CACHE, optional: a file of source versions verified live in
# earlier runs, read and appended to (see dsc_problem). The build workflow
# keeps it in an Actions cache that only runs on main save.
#
# AEROFTP_DPKG_ADMINDIR, AEROFTP_LDCONFIG_P (a file with the output of
# ldconfig -p) and AEROFTP_DOC_ROOT replace /var/lib/dpkg, ldconfig and
# /usr/share/doc, for the tests only; so do AEROFTP_DSC_FETCH (a command run
# as `<command> <url> <file>` that writes the body to <file> and prints the
# HTTP status) and AEROFTP_DSC_BACKOFF (seconds, 5 by default) for the fetch.
# AEROFTP_APT_CACHE replaces apt-cache in the tests. Every bundled binary
# package must not be older than the Candidate in the current apt indexes.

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

# The Candidate of binary package $1 in the current apt indexes, or nothing
# when apt-cache cannot provide one. LC_ALL=C keeps the field name stable.
candidate_of() {
    LC_ALL=C "${AEROFTP_APT_CACHE:-apt-cache}" policy "$1" 2>/dev/null |
        awk '/^[ \t]*Candidate:/ { print $2; exit }'
}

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
            code="$(curl -sSL --connect-timeout 15 --max-time 30 -o "$out" -w '%{http_code}' "$url")" || code=000
        fi
        case "$code" in
            200) return 0 ;;
            404 | 410) return 1 ;;
        esac
        [ "$tries" -ge "$max" ] && return 2
        sleep $((tries * ${AEROFTP_DSC_BACKOFF:-5}))
    done
}

# Launchpad's API says whether a source version was ever published in the
# primary archive. It answers from Launchpad's application servers, which
# often still answer when the librarian that serves the .dsc hangs
# (2026-12-09: launchpadlibrarian.net timed out on every try while the API
# answered about one query in three, in under 2 s).
DSC_API="https://api.launchpad.net/1.0/ubuntu/+archive/primary?ws.op=getPublishedSources&exact_match=true"

# Exit status 0 when the API answer in the file $1 lists source $2 at
# version $3 as published in the primary archive at some time (Published,
# Pending, Superseded or Obsolete; never only Deleted), 1 when it does not,
# 2 when the file is no API answer.
api_lists() {
    python3 - "$1" "$2" "$3" <<'PY'
import json
import sys

try:
    with open(sys.argv[1], encoding='utf-8') as f:
        entries = json.load(f)['entries']
    listed = any(
        e.get('source_package_name') == sys.argv[2]
        and e.get('source_package_version') == sys.argv[3]
        and e.get('status') in ('Published', 'Pending', 'Superseded', 'Obsolete')
        for e in entries
    )
except (OSError, ValueError, KeyError, TypeError, AttributeError):
    sys.exit(2)
sys.exit(0 if listed else 1)
PY
}

# The Ubuntu archive's pool, which keeps the .dsc of every source version the
# archive publishes now (not the superseded ones) under
# pool/<component>/<folder>/<source>/.
DSC_POOL="https://archive.ubuntu.com/ubuntu/pool"

# The pool folder of a source package: lib and its next letter for a name
# that starts with lib, else its first letter (libsoup3 is in libs, glib2.0
# in g).
pool_prefix() {
    case "$1" in
        lib?*) echo "${1:0:4}" ;;
        *) echo "${1:0:1}" ;;
    esac
}

# The verified cache (AEROFTP_DSC_CACHE, optional): one line per source
# version this script verified live in an earlier run, "<source> <version>
# <api|dsc|pool> <UTC time>". A source version published once in the primary
# archive stays so, so a listed pair is accepted without the network, and
# the log says it came from the cache. Only a pair verified live in this run
# is appended, with how and when; a pair read from the cache is never
# written again. A line in another form is ignored.
DSC_CACHE="${AEROFTP_DSC_CACHE:-}"
declare -A DSC_CACHED=()
if [ -n "$DSC_CACHE" ] && [ -f "$DSC_CACHE" ]; then
    while read -r c_src c_ver c_via c_when c_rest; do
        case "$c_via" in api | dsc | pool) ;; *) continue ;; esac
        [ -n "$c_when" ] && [ -z "$c_rest" ] && DSC_CACHED["$c_src $c_ver"]="$c_via $c_when"
    done < "$DSC_CACHE"
fi
DSC_LIVE=0
DSC_FROM_CACHE=0
# Set once Launchpad (API and .dsc) answered no try for one source version:
# the next ones skip it and go to the pool, so an outage costs minutes, not
# hours. A version the pool lacks still gets one more .dsc try.
DSC_LAUNCHPAD_DOWN=0
# Set once the API alone answered no try: the next source versions go to
# the .dsc directly instead of waiting on the API again.
DSC_API_DOWN=0

# Sets DSC_PROBLEM: empty when the source version is the Ubuntu archive's,
# else why not. Each source version is checked once (in this shell, not a
# subshell, so the cache holds).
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
    local file="${src}_${srcver#*:}.dsc"
    local url="https://launchpad.net/ubuntu/+archive/primary/+sourcefiles/$src/$srcver/$file"
    local api_url="$DSC_API&source_name=${src//+/%2B}&version=${srcver//+/%2B}"
    local body problem="" status=2 via="" where="Launchpad's $url" api=0 listed=0 dsc_tried=0
    body="$(mktemp)"
    if [ "$DSC_LAUNCHPAD_DOWN" -eq 0 ] && [ "$DSC_API_DOWN" -eq 0 ]; then
        fetch_dsc "$api_url" "$body" 6 || api=$?
        if [ "$api" -eq 0 ]; then
            api_lists "$body" "$src" "$srcver" || listed=$?
            if [ "$listed" -eq 0 ]; then
                status=0
                via=api
            elif [ "$listed" -eq 1 ]; then
                status=1
                problem="source $src $srcver is not in the Ubuntu archive (Launchpad lists no publication of it in the primary archive: $api_url): a PPA, another repository, or a version the archive does not have"
            fi
        else
            DSC_API_DOWN=1
        fi
    fi
    if [ "$status" -eq 2 ]; then
        # The API did not answer: the .dsc from Launchpad, then from the
        # first component of the archive's pool that has it. A 404 in every
        # component is no proof that the archive lacks it, only that it
        # cannot be checked, so the status stays 2.
        if [ "$DSC_LAUNCHPAD_DOWN" -eq 0 ]; then
            dsc_tried=1
            status=0
            fetch_dsc "$url" "$body" || status=$?
            if [ "$status" -eq 0 ]; then
                via=dsc
            elif [ "$status" -eq 1 ]; then
                problem="source $src $srcver is not in the Ubuntu archive (Launchpad has no $url): a PPA, another repository, or a version the archive does not have"
            else
                DSC_LAUNCHPAD_DOWN=1
            fi
        fi
        if [ "$status" -eq 2 ]; then
            local comp pool_url pool_status
            for comp in main universe restricted multiverse; do
                pool_url="$DSC_POOL/$comp/$(pool_prefix "$src")/$src/$file"
                pool_status=0
                fetch_dsc "$pool_url" "$body" 2 || pool_status=$?
                if [ "$pool_status" -eq 0 ]; then
                    status=0
                    via=pool
                    where="the Ubuntu archive's $pool_url"
                    break
                fi
            done
        fi
        if [ "$status" -eq 2 ] && [ "$dsc_tried" -eq 0 ]; then
            # The pool lacks it and Launchpad was only presumed down, from
            # another source version: one more try there before the build
            # stops, so a passing failure does not refuse a version only
            # Launchpad still has.
            status=0
            fetch_dsc "$url" "$body" 1 || status=$?
            if [ "$status" -eq 0 ]; then
                via=dsc
                where="Launchpad's $url"
            elif [ "$status" -eq 1 ]; then
                problem="source $src $srcver is not in the Ubuntu archive (Launchpad has no $url): a PPA, another repository, or a version the archive does not have"
            fi
        fi
        if [ "$status" -eq 0 ]; then
            local got_src got_ver
            # The field value is all after the first colon: a version keeps
            # its epoch ("2:1.7-0ubuntu1").
            got_src="$(awk 'tolower($0) ~ /^source:/ { sub(/^[^:]*:[ \t]*/, ""); print; exit }' "$body" | tr -d '\r')"
            got_ver="$(awk 'tolower($0) ~ /^version:/ { sub(/^[^:]*:[ \t]*/, ""); print; exit }' "$body" | tr -d '\r')"
            if [ "$got_src" != "$src" ] || [ "$got_ver" != "$srcver" ]; then
                problem="$where is source ${got_src:-?} ${got_ver:-?}, not $src $srcver"
            fi
        elif [ "$status" -eq 2 ]; then
            problem="source $src $srcver is a new pair (not in the verified cache) and Launchpad did not answer (its API $api_url, then $url), and no component of the Ubuntu archive's pool $DSC_POOL answered with $file: the source cannot be checked, so the build stops; run it again when Launchpad answers"
        fi
    fi
    rm -f -- "$body"
    if [ -z "$problem" ]; then
        echo "source $src $srcver: verified live ($via)"
        DSC_LIVE=$((DSC_LIVE + 1))
        if [ -n "$DSC_CACHE" ]; then
            mkdir -p -- "$(dirname -- "$DSC_CACHE")"
            printf '%s %s %s %s\n' "$src" "$srcver" "$via" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >> "$DSC_CACHE"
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
