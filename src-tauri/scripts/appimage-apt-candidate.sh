#!/bin/bash
# The official Ubuntu candidate of a binary package, shared by the
# AppImage notices script and the build workflow resolver so both read
# apt-cache policy with exactly the same official and phasing rules.
# Source this file and call candidate_of <package>; it prints the
# version to be current against, or nothing when apt-cache cannot
# provide one. AEROFTP_APT_CACHE replaces apt-cache in the tests.
# AEROFTP_APT_OFFICIAL_SOURCELIST names the generated official source list
# as one path (AppImage recovery and, via GITHUB_ENV, the later notices
# gate), so the policy lookup reads exactly the index set the install uses;
# AEROFTP_APT_CACHE_OPTS remains as a word-split options string for the
# tests only.
#
# The effective "Candidate:" header is used when it has official Ubuntu
# backing, even when it is the installed version or is phased: phased
# rows carry a "(phased N%)" suffix, which is not part of the version,
# on the header and on table rows in both orders, "<version> (phased
# N%) <priority>" and Jammy's non-installed "<version> <priority>
# (phased N%)". An installed effective official version wins even over
# a higher official version at a negative priority. The effective
# candidate is used when its block is official-backed, or when it is
# backed only by the dpkg status row and has no repository row at all
# (APT intentionally holds an installed package there); a version held
# as candidate only by a third-party repository is never used.
# Only when the effective candidate is such a third-party version
# or otherwise unusable does the search fall back to the highest
# official Ubuntu version in the Version table.
#
# A version counts as official only when its exact Version table block
# has a Packages entry from an official archive.ubuntu.com or
# security.ubuntu.com repository, or from the supported runner mirror
# list row "mirror+file:/etc/apt/apt-mirrors.txt", whose suite token is
# exactly the build series, "<series>-updates" or "<series>-security":
# neither "<series>-backports" nor "<series>-proposed" is a supported
# pocket (neither signed source verifier searches them), so a version
# backed only by Backports or Proposed is never selected, while the
# same version with a Release, Updates or Security row stays eligible.
# Every third-party repository entry is excluded, and dpkg status backs
# only the installed version itself. The effective candidate is matched
# to a table block by string, never by number, so official 1.1 and
# third-party 1.10 are not the same version. Official versions found
# for the fallback are compared with dpkg semantics and the highest is
# printed. LC_ALL=C keeps the field name stable.
#
# A version block whose own priority is negative is never eligible:
# apt_preferences(5) gives such a version a priority below 0, which
# prevents installation, so it must not become a mandatory upgrade pin
# even when an official archive row backs it.
#
# Return status: 0 with no output when the policy lookup succeeded but
# no eligible version exists, so callers can skip that package and keep
# other upgrades; nonzero when the apt-cache policy lookup itself
# failed, so the failure is never silently turned into an empty result.

candidate_of() {
    local versions="" version="" best="" effective_official="" lookup_status=0
    local series="${AEROFTP_SOURCE_SERIES:-}" os_line=""
    if [ -z "$series" ]; then
        local os_release="${AEROFTP_OS_RELEASE:-/etc/os-release}"
        if [ -f "$os_release" ]; then
            while IFS= read -r os_line || [ -n "$os_line" ]; do
                case "$os_line" in
                    VERSION_CODENAME=*)
                        series="${os_line#VERSION_CODENAME=}"
                        series="${series%\"}"; series="${series#\"}"
                        series="${series%\'}"; series="${series#\'}"
                        break
                        ;;
                esac
            done < "$os_release"
        fi
    fi
    if ! [[ "$series" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
        series=""
    fi
    versions="$(
        set -o pipefail
        # The official source list travels as one path, never as a joined
        # option string: a RUNNER_TEMP with a space would split a string
        # export and the policy lookup would read a different list than the
        # depends closure and the install. AEROFTP_APT_CACHE_OPTS remains
        # as a word-split fallback for the tests only; the
        # AEROFTP_APT_CACHE path itself stays quoted.
        apt_opts=()
        if [ -n "${AEROFTP_APT_OFFICIAL_SOURCELIST:-}" ]; then
            apt_opts=(-o "Dir::Etc::sourcelist=${AEROFTP_APT_OFFICIAL_SOURCELIST}" -o Dir::Etc::sourceparts=)
        elif [ -n "${AEROFTP_APT_CACHE_OPTS:-}" ]; then
            read -r -a apt_opts <<< "${AEROFTP_APT_CACHE_OPTS}"
        fi
        LC_ALL=C "${AEROFTP_APT_CACHE:-apt-cache}" ${apt_opts[@]+"${apt_opts[@]}"} policy "$1" 2>/dev/null |
            awk -v series="$series" '
                function flush_block() {
                    # A negative block priority prevents installation
                    # (apt_preferences(5)), so such a version is never
                    # eligible, even when an official row backs it.
                    if (block != "" && block != "(none)" && official && !neg) {
                        print block
                    }
                    # The effective candidate is official-backed only when its
                    # block has an official row, or when it is backed only by
                    # the dpkg status row with NO repository row at all: a
                    # version installed from a third-party repo and held there
                    # must not pass as the official candidate.
                    if (block != "" && block != "(none)" && !neg && effective != "" && effective != "(none)" && ("v" block) == ("v" effective) && (official || (saw_status && !saw_repo))) {
                        effective_official = 1
                    }
                    saw_status = 0
                    saw_repo = 0
                    neg = 0
                }
                /^[ \t]*Installed:/ { installed = $2; next }
                /^[ \t]*Candidate:/ { effective = $2; next }
                /^[ \t]*Version table:/ { in_table = 1; next }
                !in_table { next }
                {
                    if ($1 == "***") {
                        flush_block()
                        block = $2; official = 0; neg = ($3 + 0 < 0); next
                    }
                    if (NF >= 2 && $1 ~ /^-?[0-9]+$/ && ($2 ~ /^[A-Za-z][A-Za-z0-9+.-]*:\/\// || $2 == "mirror+file:/etc/apt/apt-mirrors.txt" || $2 ~ /\.(archive|security)\.ubuntu\.com(\/|$)/ || $2 == "/var/lib/dpkg/status")) {
                        # A Packages row names its pocket as the suite
                        # token before the component ("jammy-updates/main"):
                        # only the exact build series, its Updates and its
                        # Security pockets are supported. Backports and
                        # Proposed rows never back a version on their own,
                        # while another row of the same block in a supported
                        # pocket still makes the version eligible.
                        eligible_pocket = 0
                        for (i = 1; i <= NF; i++) {
                            if ($i ~ /^[^\/]+\/[^\/]+$/) {
                                split($i, pocket_parts, "/")
                                if (pocket_parts[1] == series || pocket_parts[1] == series "-updates" || pocket_parts[1] == series "-security") eligible_pocket = 1
                            }
                        }
                        # A Packages row counts only at a non-negative row
                        # priority: with rows of mixed priority apt-cache
                        # shows the block at the highest row priority, so
                        # the block line alone cannot exclude a version
                        # whose only official row is pinned below zero.
                        if (block != "" && $2 == "/var/lib/dpkg/status") saw_status = 1
                        if (block != "" && $2 != "/var/lib/dpkg/status") saw_repo = 1
                        row_neg = ($1 + 0 < 0)
                        if (block != "" && !row_neg && $2 == "mirror+file:/etc/apt/apt-mirrors.txt" && eligible_pocket) official = 1
                        if (block != "" && !row_neg && $2 != "/var/lib/dpkg/status" && eligible_pocket) {
                            for (i = 1; i <= NF; i++) {
                                host = $i
                                sub(/^[A-Za-z][A-Za-z0-9+.-]*:\/\//, "", host)
                                sub(/\/.*/, "", host)
                                sub(/:.*/, "", host)
                                if (host == "archive.ubuntu.com" || host == "security.ubuntu.com" || host ~ /\.(archive|security)\.ubuntu\.com$/) official = 1
                            }
                        }
                        next
                    }
                    if (NF == 2 && $2 ~ /^-?[0-9]+$/) {
                        flush_block()
                        block = $1; official = 0; neg = ($2 + 0 < 0); next
                    }
                    if (NF == 4 && $2 == "(phased" && $3 ~ /^[0-9]+%\)$/ && $4 ~ /^-?[0-9]+$/) {
                        flush_block()
                        block = $1; official = 0; neg = ($4 + 0 < 0); next
                    }
                    if (NF == 4 && $2 ~ /^-?[0-9]+$/ && $3 == "(phased" && $4 ~ /^[0-9]+%\)$/) {
                        flush_block()
                        block = $1; official = 0; neg = ($2 + 0 < 0); next
                    }
                }
                END {
                    flush_block()
                    if (effective_official && effective != "" && effective != "(none)") print "__effective__ " effective
                }
            '
    )" || lookup_status=$?
    if [ "$lookup_status" -ne 0 ]; then
        return "$lookup_status"
    fi
    while IFS= read -r version || [ -n "$version" ]; do
        [ -n "$version" ] || continue
        case "$version" in
            "__effective__ "*) effective_official="${version#__effective__ }"; continue ;;
        esac
        if [ -z "$best" ] || dpkg --compare-versions "$version" gt "$best"; then
            best="$version"
        fi
    done <<< "$versions"
    if [ -n "$effective_official" ]; then
        printf '%s\n' "$effective_official"
    elif [ -n "$best" ]; then
        printf '%s\n' "$best"
    fi
    return 0
}
