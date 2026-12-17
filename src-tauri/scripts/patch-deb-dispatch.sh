#!/bin/bash
# Rewrite a Tauri .deb so /usr/bin contains only dispatcher entrypoints.

set -euo pipefail

DEB="${1:?usage: patch-deb-dispatch.sh <package.deb>}"
if [ ! -f "$DEB" ]; then
    echo "ERROR: package not found: $DEB" >&2
    exit 1
fi

WORK="$(mktemp -d)"
cleanup() {
    rm -rf "$WORK"
}
trap cleanup EXIT

dpkg-deb -R "$DEB" "$WORK/pkg"

BIN_DIR="$WORK/pkg/usr/bin"
LIB_DIR="$WORK/pkg/usr/lib/aeroftp"
mkdir -p "$BIN_DIR" "$LIB_DIR"

if [ ! -x "$BIN_DIR/aeroftp" ]; then
    echo "ERROR: Tauri GUI payload not found at usr/bin/aeroftp" >&2
    exit 1
fi
if [ ! -x "$LIB_DIR/aeroftp-cli" ]; then
    echo "ERROR: CLI payload not found at usr/lib/aeroftp/aeroftp-cli" >&2
    exit 1
fi
if [ ! -x "$LIB_DIR/aeroftp-dispatch" ]; then
    echo "ERROR: dispatcher payload not found at usr/lib/aeroftp/aeroftp-dispatch" >&2
    exit 1
fi

if cmp -s "$BIN_DIR/aeroftp" "$LIB_DIR/aeroftp-dispatch"; then
    if [ ! -x "$LIB_DIR/aeroftp.bin" ]; then
        echo "ERROR: package already uses dispatcher at usr/bin/aeroftp but usr/lib/aeroftp/aeroftp.bin is missing" >&2
        exit 1
    fi
else
    mv -f "$BIN_DIR/aeroftp" "$LIB_DIR/aeroftp.bin"
fi
install -m 0755 "$LIB_DIR/aeroftp-dispatch" "$BIN_DIR/aeroftp"
rm -f \
    "$BIN_DIR/aeroftp-cli" \
    "$BIN_DIR/aeroftp-dispatch" \
    "$BIN_DIR/aerorsync_serve" \
    "$BIN_DIR/seed_test_profiles" \
    "$BIN_DIR/seed_axpbuntu_lab"
ln -sfn aeroftp "$BIN_DIR/aftp"
ln -sfn aeroftp "$BIN_DIR/aeroftp-cli"

# Bake the URL handlers into the payload desktop file as well, so they stay
# registered when a repack (Flatpak or AUR) never runs the deb postinst script.
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
URL_SCHEMES="$SCRIPT_DIR/../installer/url-schemes.json"

add_url_mime_types() {
    node - "$1" "$URL_SCHEMES" <<'NODE'
const fs = require("fs");
const [desktop, schemesPath] = process.argv.slice(2);
const schemes = JSON.parse(fs.readFileSync(schemesPath, "utf8"))
    .map((scheme) => "x-scheme-handler/" + scheme);
const lines = fs.readFileSync(desktop, "utf8").split("\n");
let inEntry = false;
let sawEntry = false;
let mimeIndex = -1;
let insertIndex = -1;
lines.forEach((line, index) => {
    const trimmed = line.trim();
    if (trimmed.startsWith("[")) {
        if (inEntry && insertIndex < 0) insertIndex = index;
        inEntry = trimmed === "[Desktop Entry]";
        if (inEntry) sawEntry = true;
    } else if (inEntry && mimeIndex < 0 && /^MimeType\s*=/.test(trimmed)) {
        mimeIndex = index;
    }
});
if (sawEntry) {
    if (mimeIndex >= 0) {
        const line = lines[mimeIndex];
        const entries = line.slice(line.indexOf("=") + 1).split(";").map((entry) => entry.trim()).filter(Boolean);
        for (const scheme of schemes) {
            if (!entries.includes(scheme)) entries.push(scheme);
        }
        lines[mimeIndex] = "MimeType=" + entries.join(";") + ";";
    } else {
        if (insertIndex < 0) insertIndex = lines[lines.length - 1] === "" ? lines.length - 1 : lines.length;
        lines.splice(insertIndex, 0, "MimeType=" + schemes.join(";") + ";");
    }
    fs.writeFileSync(desktop, lines.join("\n"));
}
NODE
}

for desktop in \
    "$WORK/pkg/usr/share/applications/AeroFTP.desktop" \
    "$WORK/pkg/usr/share/applications/app.aeroftp.AeroFTP.desktop" \
    "$WORK/pkg/usr/share/applications/aeroftp.desktop"
do
    [ -f "$desktop" ] || continue
    if grep -q '^Exec=' "$desktop"; then
        sed -i 's|^Exec=.*|Exec=/usr/bin/aeroftp --desktop-open %U|' "$desktop"
    else
        echo 'Exec=/usr/bin/aeroftp --desktop-open %U' >> "$desktop"
    fi
    add_url_mime_types "$desktop"
done

(
    cd "$WORK/pkg"
    find . -path './DEBIAN' -prune -o -type f -printf '%P\n' |
        sort |
        while IFS= read -r file; do
            md5sum "$file"
        done > DEBIAN/md5sums
)

dpkg-deb --root-owner-group -b "$WORK/pkg" "$DEB" >/dev/null
echo "Patched Debian dispatcher layout: $DEB"
