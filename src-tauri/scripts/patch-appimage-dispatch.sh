#!/bin/bash
# Patch an extracted AppImage AppDir to use the AeroFTP dispatcher layout.

set -euo pipefail

APPDIR="${1:?usage: patch-appimage-dispatch.sh <AppDir> <repo-root>}"
REPO_ROOT="${2:?usage: patch-appimage-dispatch.sh <AppDir> <repo-root>}"

BIN_DIR="$APPDIR/usr/bin"
LIB_DIR="$APPDIR/usr/lib/aeroftp"
GUI_SRC="$BIN_DIR/aeroftp"
CLI_SRC="$REPO_ROOT/src-tauri/target/release/aeroftp-dispatch-bundle/aeroftp-cli"
DISPATCH_SRC="$REPO_ROOT/src-tauri/target/release/aeroftp-dispatch-bundle/aeroftp-dispatch"

# Mirrors REQUIRED_DESKTOP_MIMES in deb-postinst.sh; the URL schemes come from
# src-tauri/installer/url-schemes.json and are checked by
# scripts/check-url-schemes.mjs.
REQUIRED_DESKTOP_MIMES="application/x-aerovault application/x-aeroftp application/x-aeroftp-keystore application/x-aerozip application/x-aeroftp-script application/zip application/x-7z-compressed application/vnd.rar application/x-rar-compressed application/x-tar application/x-compressed-tar application/gzip application/x-xz application/x-bzip2 x-scheme-handler/ftp x-scheme-handler/ftps x-scheme-handler/ftpes x-scheme-handler/sftp x-scheme-handler/scp x-scheme-handler/webdav x-scheme-handler/webdavs x-scheme-handler/dav x-scheme-handler/davs x-scheme-handler/s3"

if [ ! -x "$GUI_SRC" ]; then
    echo "ERROR: AppImage GUI payload not found at $GUI_SRC" >&2
    exit 1
fi
if [ ! -x "$CLI_SRC" ]; then
    echo "ERROR: CLI payload not found at $CLI_SRC" >&2
    exit 1
fi
if [ ! -x "$DISPATCH_SRC" ]; then
    echo "ERROR: dispatcher payload not found at $DISPATCH_SRC" >&2
    exit 1
fi

mkdir -p "$LIB_DIR"
if cmp -s "$GUI_SRC" "$DISPATCH_SRC"; then
    if [ ! -x "$LIB_DIR/aeroftp.bin" ]; then
        echo "ERROR: AppImage already uses dispatcher at usr/bin/aeroftp but usr/lib/aeroftp/aeroftp.bin is missing" >&2
        exit 1
    fi
else
    mv -f "$GUI_SRC" "$LIB_DIR/aeroftp.bin"
fi
install -m 0755 "$DISPATCH_SRC" "$BIN_DIR/aeroftp"
install -m 0755 "$CLI_SRC" "$LIB_DIR/aeroftp-cli"
install -m 0755 "$DISPATCH_SRC" "$LIB_DIR/aeroftp-dispatch"
rm -f \
    "$BIN_DIR/aeroftp-dispatch" \
    "$BIN_DIR/aerorsync_serve" \
    "$BIN_DIR/seed_test_profiles" \
    "$BIN_DIR/seed_axpbuntu_lab"
ln -sfn aeroftp "$BIN_DIR/aftp"
ln -sfn aeroftp "$BIN_DIR/aeroftp-cli"

find "$APPDIR" "$APPDIR/usr/share/applications" -maxdepth 1 -name '*.desktop' -print0 2>/dev/null |
while IFS= read -r -d '' desktop; do
    if grep -q '^Exec=' "$desktop"; then
        sed -i 's|^Exec=.*|Exec=aeroftp --desktop-open %U|' "$desktop"
    else
        echo 'Exec=aeroftp --desktop-open %U' >> "$desktop"
    fi

    # The AppImage has no postinstall step, so every MIME type the installers
    # would add (AeroFTP formats, archives and the URL schemes from
    # src-tauri/installer/url-schemes.json) is merged here, keeping any tokens
    # Tauri already generated.
    if grep -q '^MimeType=' "$desktop"; then
        MIME_LINE="$(grep -m1 '^MimeType=' "$desktop" | sed 's/^MimeType=//; s/;*$//')"
        for MIME in $REQUIRED_DESKTOP_MIMES; do
            case ";$MIME_LINE;" in
                *";$MIME;"*) ;;
                *) MIME_LINE="${MIME_LINE:+$MIME_LINE;}$MIME" ;;
            esac
        done
        sed -i "s|^MimeType=.*|MimeType=$MIME_LINE;|" "$desktop"
    else
        MIME_LINE=""
        for MIME in $REQUIRED_DESKTOP_MIMES; do
            MIME_LINE="${MIME_LINE:+$MIME_LINE;}$MIME"
        done
        echo "MimeType=$MIME_LINE;" >> "$desktop"
    fi

    # Tauri's bundle category enum maps to Categories=Utility;. A transfer client
    # belongs under Network;FileTransfer;. The AppImage has no postinstall, so set
    # it here at build time (mirrors deb-postinst.sh for .deb/.rpm).
    if grep -q '^Categories=' "$desktop"; then
        sed -i 's|^Categories=.*|Categories=Network;FileTransfer;|' "$desktop"
    else
        echo 'Categories=Network;FileTransfer;' >> "$desktop"
    fi
    if ! grep -q '^Keywords=' "$desktop"; then
        echo 'Keywords=ftp;sftp;ftps;webdav;s3;transfer;file;sync;cloud;encryption;' >> "$desktop"
    fi
done

echo "AppImage dispatcher layout installed:"
echo "  usr/bin/aeroftp -> dispatcher"
echo "  usr/bin/aftp -> aeroftp"
echo "  usr/bin/aeroftp-cli -> aeroftp"
echo "  usr/lib/aeroftp/aeroftp.bin"
echo "  usr/lib/aeroftp/aeroftp-cli"
