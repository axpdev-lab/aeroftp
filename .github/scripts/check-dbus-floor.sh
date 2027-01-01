#!/usr/bin/env bash
# Fails when AeroFTP compiles a zbus below 5.19.3 or a zvariant below 5.15.2.
#
# src-tauri/.cargo/audit.toml ignores RUSTSEC-2026-0724, -0740, -0741 and -0752 because
# the affected copies are in Cargo.lock only. cargo audit reads the lock and
# cannot tell whether a copy is compiled, and an ignore covers every version:
# this check holds both points. Remove it together with those ignores.
#
# Usage: check-dbus-floor.sh [crate directory]
set -euo pipefail
cd "${1:-src-tauri}"

tree=$(cargo tree --locked --target all --all-features -e normal,build,dev --prefix none)
bad=0
for floor in "zbus 5.19.3" "zvariant 5.15.2"; do
  read -r name min <<<"$floor"
  found=$(awk -v n="$name" '$1 == n && $2 ~ /^v[0-9]/ { sub(/^v/, "", $2); print $2 }' <<<"$tree" | sort -uV)
  if [ -z "$found" ]; then
    echo "::error::$name is not in the dependency tree: this check no longer sees what it guards"
    bad=1
  fi
  for version in $found; do
    if [ "$(printf '%s\n%s\n' "$min" "$version" | sort -V | head -n 1)" = "$min" ]; then
      echo "$name $version is compiled, at least $min: ok"
    else
      echo "::error::$name $version is compiled, below $min (see src-tauri/.cargo/audit.toml)"
      bad=1
    fi
  done
done
exit "$bad"
