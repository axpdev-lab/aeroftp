#!/usr/bin/env bash
# Select installed AppImage dependency packages whose official Ubuntu
# candidate is newer and print them as exact package=candidate pins on
# the `packages` output. build.yml runs this in the "Select AppImage
# dependency upgrades" step and, after a failed upgrade, once more in
# the bounded refresh-and-reselect retry, so both steps share exactly
# the same selection logic; in the retry APT_OFFICIAL_SOURCES_ONLY=true
# makes the selection read the same generated official source list as the
# refresh, the repair and the retry install.
set -euo pipefail
export LC_ALL=C
here="$(dirname "${BASH_SOURCE[0]}")"
source "$here/appimage-apt-candidate.sh"
# In the official-sources-only recovery the selection reads the same
# generated official source list as the refresh, the repair and the
# retry install, so a selected pin is exactly one the retry can see.
apt_source_opts=()
if [ "${APT_OFFICIAL_SOURCES_ONLY:-false}" = 'true' ]; then
  official_sourcelist="$(bash "$here/../../.github/actions/apt-install/apt-install.sh" official-list-path)"
  apt_source_opts=(-o "Dir::Etc::sourcelist=$official_sourcelist" -o Dir::Etc::sourceparts=)
  # One path, not a joined option string: a space in RUNNER_TEMP must not
  # split the list path for the policy lookups in candidate_of.
  export AEROFTP_APT_OFFICIAL_SOURCELIST="$official_sourcelist"
fi
roots=(
  libwebkit2gtk-4.1-dev
  libappindicator3-dev
  librsvg2-dev
  libfuse3-dev
  libacl1-dev
  libwebkit2gtk-4.1-0
  libayatana-appindicator3-1
  libappindicator3-1
  librsvg2-2
  librsvg2-common
  libgtk-3-0
  gstreamer1.0-gl
)
# The closure keeps the Pre-Depends edges: a bundled library whose
# owning package is reachable from the roots only through Pre-Depends
# must still get its pin when a newer official version exists.
if ! dependency_list="$(apt-cache "${apt_source_opts[@]}" depends --recurse --no-recommends --no-suggests --no-conflicts --no-breaks --no-replaces --no-enhances "${roots[@]}")"; then
  echo "::error::Could not resolve the AppImage dependency closure"
  exit 1
fi
candidate_list="$(printf '%s\n' "$dependency_list" | awk '/^[[:alnum:]][[:alnum:].+:-]*$/ { print $1 }')"
candidates=()
if [ -n "$candidate_list" ]; then
  mapfile -t candidates <<< "$candidate_list"
fi
installed=()
for package in "${candidates[@]}"; do
  query_status=0
  # ${binary:Package} keeps an architecture qualifier end to end: native
  # Multi-Arch: same packages print libfoo:amd64 and foreign ones
  # libfoo:i386, so the pin always names exactly what was queried.
  query_output="$(dpkg-query -W -f='${db:Status-Abbrev} ${binary:Package}\n' "$package" 2>/dev/null)" || query_status=$?
  if [ "$query_status" -eq 1 ]; then
    continue
  fi
  if [ "$query_status" -ne 0 ]; then
    echo "::error::Could not query installed status of AppImage dependency $package (dpkg-query exited $query_status)"
    exit 1
  fi
  # A package dpkg still knows but that is not installed (rc, un, pn)
  # is skipped as before. An installed package in an incomplete state
  # (desired action i with a status other than i, or an error flag), on
  # any line, fails the selection loudly: skipping it silently could
  # leave a half-upgraded library in the bundle.
  # ${db:Status-Abbrev} is want, package state, error flag (dpkg-query(1)):
  # a row is fine only when the package state is i (installed) and the
  # error flag is not R (reinstreq); an incomplete state (U unpacked, F
  # half-configured, H half-installed, W/t triggers) or a reinstreq flag
  # fails on any line, whatever the desired action.
  bad_state="$(printf '%s\n' "$query_output" | awk '
    {
      s = $1
      state = substr(s, 2, 1); err = substr(s, 3, 1)
      if (state == "i" && err != "R") next
      if (state ~ /[UFHWt]/ || err == "R") print s
    }')"
  if [ -n "$bad_state" ]; then
    echo "::error::AppImage dependency $package is in dpkg state $bad_state, not a clean installed state: refusing to select upgrades against a half-configured package"
    exit 1
  fi
  installed_package="$(printf '%s\n' "$query_output" | awk '$1 == "ii" { print $2 }')"
  if [ -n "$installed_package" ]; then
    installed+=("$installed_package")
  fi
done
if [ "${#installed[@]}" -gt 0 ]; then
  installed_list="$(printf '%s\n' "${installed[@]}" | LC_ALL=C sort -u)"
  mapfile -t installed <<< "$installed_list"
fi
upgrades=()
for package in "${installed[@]}"; do
  installed_version="$(dpkg-query -W -f='${Version}' "$package")"
  candidate_status=0
  candidate="$(candidate_of "$package")" || candidate_status=$?
  if [ "$candidate_status" -ne 0 ]; then
    echo "::error::Could not determine the official Ubuntu candidate for AppImage dependency $package (apt-cache policy exited $candidate_status)"
    exit 1
  fi
  if [ -n "$candidate" ] && [ "$candidate" != '(none)' ] && dpkg --compare-versions "$installed_version" lt "$candidate"; then
    upgrades+=("$package=$candidate")
  fi
done
printf 'AppImage dependency upgrades: %s of %s installed packages\n' "${#upgrades[@]}" "${#installed[@]}"
printf 'packages=%s\n' "${upgrades[*]}" >> "$GITHUB_OUTPUT"
