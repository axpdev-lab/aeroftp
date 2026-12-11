#!/usr/bin/env bash
# Bounded recovery for a failed AppImage dependency upgrade, run by the
# "Refresh indexes and reselect vanished AppImage pins" step: finish an
# interrupted dpkg, refresh every index successfully, repair against the
# refreshed official sources only (isolated archive directory, no
# removals), require a clean dpkg audit, then reselect the pins with the
# same selector the first attempt used.
set -euo pipefail
export LC_ALL=C
here="$(dirname "${BASH_SOURCE[0]}")"
action_helper="$here/../../.github/actions/apt-install/apt-install.sh"
select_script="${AEROFTP_SELECT_SCRIPT:-$here/appimage-select-upgrades.sh}"

# 1. A cleanly interrupted unpack is finished first, tolerating failure:
#    apt refuses to run while dpkg is interrupted, and with a missing
#    dependency this first configure fails, so it must not stop the step.
sudo dpkg --configure -a || true

# 2. Refresh the runner indexes; every source must refresh successfully, so
#    a stale index cannot reproduce the same vanished pin.
sudo apt-get update --error-on=any

# 3. Bounded repair of an interrupted upgrade against the refreshed
#    official sources only, through the same helper the install path uses
#    (same generated source list, isolated -official archive directory),
#    refusing removals.
APT_OFFICIAL_SOURCES_ONLY=true bash "$action_helper" fix-broken

# 4. Finish configuration strictly, then require a clean audit: the audit's
#    exit status is checked in its own assignment, not only its output.
sudo dpkg --configure -a
audit_out="$(sudo dpkg --audit)" || {
  echo "::error::dpkg --audit itself failed; refusing to reselect against a half-configured package set"
  exit 1
}
if [ -n "$audit_out" ]; then
  echo "::error::dpkg still reports unfinished work after the repair: $audit_out"
  exit 1
fi

# 5. Reselect the pins with the same selector the first attempt used.
bash "$select_script"
