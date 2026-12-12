#!/usr/bin/env bash
# Bounded recovery for a failed AppImage dependency upgrade, run by the
# "Refresh indexes and reselect vanished AppImage pins" step: finish an
# interrupted dpkg, refresh the official indexes, repair against the
# refreshed official sources only (isolated archive directory, no
# removals), require a clean dpkg audit, then reselect the pins with the
# same selector the first attempt used. Refresh, selection, repair and
# retry all read the same generated official source list, so a pin the
# selector sees is exactly one the retry install can see, and an
# unrelated configured repository cannot stop the recovery.
set -euo pipefail
export LC_ALL=C
export APT_OFFICIAL_SOURCES_ONLY=true
here="$(dirname "${BASH_SOURCE[0]}")"
action_helper="$here/../../.github/actions/apt-install/apt-install.sh"
select_script="${AEROFTP_SELECT_SCRIPT:-$here/appimage-select-upgrades.sh}"

# 1. A cleanly interrupted unpack is finished first, tolerating failure:
#    apt refuses to run while dpkg is interrupted, and with a missing
#    dependency this first configure fails, so it must not stop the step.
sudo dpkg --configure -a || true

# 2. Refresh the official indexes; every official source must refresh
#    successfully, so a stale index cannot reproduce the same vanished
#    pin. Only the generated official list is refreshed; unrelated
#    configured repositories are not consulted and cannot fail the step.
bash "$action_helper" update-official

# The AppImage notices gate later in this job must validate against the
# same official list the recovery used, so a pin the retry installed is
# never rejected by a candidate read from the full source list. The path
# travels as one value: a space in RUNNER_TEMP must not split it.
if [ -n "${GITHUB_ENV:-}" ]; then
  printf 'AEROFTP_APT_OFFICIAL_SOURCELIST=%s\n' \
    "$(bash "$action_helper" official-list-path)" >> "$GITHUB_ENV"
fi

# 3. Bounded repair of an interrupted upgrade against the refreshed
#    official sources only, through the same helper the install path uses
#    (same generated source list, isolated -official archive directory),
#    refusing removals.
bash "$action_helper" fix-broken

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

# 5. Reselect the pins with the same selector the first attempt used,
#    reading the same official source list the repair and the retry use.
bash "$select_script"
