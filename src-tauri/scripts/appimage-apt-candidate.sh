#!/bin/bash
# The official Ubuntu candidate of a binary package, shared by the
# AppImage notices script and the build workflow resolver so both read
# apt-cache policy with exactly the same official and phasing rules.
# Source this file and call candidate_of <package>; it prints the
# version to be current against, or nothing when apt-cache cannot
# provide one. AEROFTP_APT_CACHE replaces apt-cache in the tests.
#
# The effective "Candidate:" header is used when it has official Ubuntu
# backing, even when it is the installed version or is phased: phased
# rows carry a "(phased N%)" suffix, which is not part of the version,
# on the header and on table rows in both orders, "<version> (phased
# N%) <priority>" and Jammy's non-installed "<version> <priority>
# (phased N%)". An installed effective official version wins even over
# a higher official version at a negative priority. When the effective
# candidate is the installed version it is used even when backed only
# by dpkg status, because APT intentionally holds the package there.
# Only when the effective candidate is a different third-party version
# or otherwise unusable does the search fall back to the highest
# official Ubuntu version in the Version table.
#
# A version counts as official only when its exact Version table block
# has a Packages entry from an official archive.ubuntu.com or
# security.ubuntu.com repository, or from the supported runner mirror
# list row "mirror+file:/etc/apt/apt-mirrors.txt", in a Release, Updates
# or Security pocket: a "<series>-backports" row is not a supported
# pocket (neither signed source verifier searches it), so a version
# backed only by Backports is never selected, while the same version
# with a Release, Updates or Security row stays eligible. Every
# third-party repository entry is excluded, and dpkg status backs only the
# installed version itself. The effective candidate is matched to a
# table block by string, never by number, so official 1.1 and
# third-party 1.10 are not the same version. Official versions found
# for the fallback are compared with dpkg semantics and the highest is
# printed. LC_ALL=C keeps the field name stable.

candidate_of() {
    local versions="" version="" best="" effective_official=""
    versions="$(
        set -o pipefail
        LC_ALL=C "${AEROFTP_APT_CACHE:-apt-cache}" policy "$1" 2>/dev/null |
            awk '
                function flush_block() {
                    if (block != "" && block != "(none)" && official) {
                        print block
                    }
                    if (block != "" && block != "(none)" && effective != "" && effective != "(none)" && ("v" block) == ("v" effective) && (official || saw_status || (installed != "" && installed != "(none)" && ("v" block) == ("v" installed)))) {
                        effective_official = 1
                    }
                    saw_status = 0
                }
                /^[ \t]*Installed:/ { installed = $2; next }
                /^[ \t]*Candidate:/ { effective = $2; next }
                /^[ \t]*Version table:/ { in_table = 1; next }
                !in_table { next }
                {
                    if ($1 == "***") {
                        flush_block()
                        block = $2; official = 0; next
                    }
                    if (NF >= 2 && $1 ~ /^-?[0-9]+$/ && ($2 ~ /^[A-Za-z][A-Za-z0-9+.-]*:\/\// || $2 == "mirror+file:/etc/apt/apt-mirrors.txt" || $2 ~ /\.(archive|security)\.ubuntu\.com(\/|$)/ || $2 == "/var/lib/dpkg/status")) {
                        # A Packages row names its pocket as the token
                        # before the component ("jammy-backports/main"):
                        # Backports is not a supported pocket, so such a
                        # row never backs a version on its own. Another
                        # row of the same block in Release, Updates or
                        # Security still makes the version eligible.
                        backports = 0
                        for (i = 1; i <= NF; i++) {
                            if ($i ~ /-backports\//) backports = 1
                        }
                        if (block != "" && $2 == "/var/lib/dpkg/status") saw_status = 1
                        if (block != "" && $2 == "mirror+file:/etc/apt/apt-mirrors.txt" && !backports) official = 1
                        if (block != "" && $2 != "/var/lib/dpkg/status") {
                            for (i = 1; i <= NF; i++) {
                                host = $i
                                sub(/^[A-Za-z][A-Za-z0-9+.-]*:\/\//, "", host)
                                sub(/\/.*/, "", host)
                                sub(/:.*/, "", host)
                                if (!backports && (host == "archive.ubuntu.com" || host == "security.ubuntu.com" || host ~ /\.(archive|security)\.ubuntu\.com$/)) official = 1
                            }
                        }
                        next
                    }
                    if (NF == 2 && $2 ~ /^-?[0-9]+$/) {
                        flush_block()
                        block = $1; official = 0; next
                    }
                    if (NF == 4 && $2 == "(phased" && $3 ~ /^[0-9]+%\)$/ && $4 ~ /^-?[0-9]+$/) {
                        flush_block()
                        block = $1; official = 0; next
                    }
                    if (NF == 4 && $2 ~ /^-?[0-9]+$/ && $3 == "(phased" && $4 ~ /^[0-9]+%\)$/) {
                        flush_block()
                        block = $1; official = 0; next
                    }
                }
                END {
                    flush_block()
                    if (effective_official && effective != "" && effective != "(none)") print "__effective__ " effective
                }
            '
    )" || versions=""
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
}
