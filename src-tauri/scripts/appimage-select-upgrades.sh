#!/usr/bin/env bash
# Select installed AppImage dependency packages whose official Ubuntu
# candidate is newer and print them as exact package=candidate pins on
# the `packages` output. build.yml runs this in the "Select AppImage
# dependency upgrades" step and, after a failed upgrade, once more in
# the bounded refresh-and-reselect retry, so both steps share exactly
# the same selection logic.
set -euo pipefail
export LC_ALL=C
source "$(dirname "${BASH_SOURCE[0]}")/appimage-apt-candidate.sh"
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
if ! dependency_list="$(apt-cache depends --recurse --no-recommends --no-suggests --no-conflicts --no-breaks --no-replaces --no-enhances --no-pre-depends "${roots[@]}")"; then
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
  query_output="$(dpkg-query -W -f='${db:Status-Abbrev} ${Package}\n' "$package" 2>/dev/null)" || query_status=$?
  if [ "$query_status" -eq 1 ]; then
    continue
  fi
  if [ "$query_status" -ne 0 ]; then
    echo "::error::Could not query installed status of AppImage dependency $package (dpkg-query exited $query_status)"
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
