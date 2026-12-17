#!/usr/bin/env bash
# Regression test for the rpm branch of src-tauri/resources/aeroftp-update-helper,
# requested by Greptile thread 4752938007 on PR #1647: the helper must run
# `rpm --import` of the shipped key before `rpm -U`, and a failed import must
# stop the update.
#
# One `docker run --rm fedora:45` (rpm 6, _pkgverify_level=all verifies every
# package). Inside the container: install rpm-build/rpm-sign/gnupg2, generate
# a throwaway key, build and sign two dummy rpms (aeroftp 1.0 and 2.0) that
# ship the throwaway public key at /usr/lib/aeroftp/RPM-GPG-KEY-aeroftp.asc,
# install 1.0, remove the key from the rpm db, then run three cases:
#   C1 stock helper: rc 0 and version 2.0 (only the helper's import can do it)
#   C2 helper copy with the import block removed by sed: rc != 0, NOKEY,
#      version stays 1.0 (proves the container really verifies signatures,
#      so C1 is not vacuous)
#   C3 key re-imported into the rpm db, then the key file replaced with
#      garbage: the import fails and stops the update (rc != 0, version stays
#      1.0). With the key in the db, rpm -U alone would succeed, so only a
#      failed import can stop it (an `|| true` on the import turns C3 red).
# The helper is mounted read-only and never modified. HELPER overrides only
# which helper file is mounted, for the external mutation check
# (HELPER=<helper from origin/main> must turn C1 red).
set -euo pipefail

cd "$(dirname "$0")/.."

HELPER=${HELPER:-src-tauri/resources/aeroftp-update-helper}
if [ ! -f "$HELPER" ]; then
    echo "error: helper not found: $HELPER (set HELPER=<path> to override)" >&2
    exit 1
fi
HELPER_ABS="$(readlink -f "$HELPER")"

docker run --rm -i \
    -v "$HELPER_ABS":/helper:ro \
    fedora:45 \
    bash -s <<'CONTAINER'
set -euo pipefail

echo "== setup: dnf install rpm-build rpm-sign gnupg2 =="
dnf install -y -q rpm-build rpm-sign gnupg2

export GNUPGHOME
GNUPGHOME="$(mktemp -d)"
chmod 700 "$GNUPGHOME"

echo "== throwaway signing key (never the project key) =="
gpg --batch --pinentry-mode loopback --passphrase '' \
    --quick-gen-key "AeroFTP Throwaway Test <test@invalid>" rsa3072 sign never
GPG_FPR="$(gpg --batch --with-colons --list-secret-keys | sed -n 's/^fpr:\{9\}\([0-9A-F]*\):.*/\1/p' | head -n 1)"
gpg --batch --armor --export "$GPG_FPR" > /tmp/pub.asc
printf '' > "$GNUPGHOME/pass"

echo "== dummy rpms aeroftp 1.0 and 2.0, each shipping the public key =="
mkdir -p /tmp/rpmbuild/BUILD /tmp/rpmbuild/RPMS /tmp/rpmbuild/SOURCES /tmp/rpmbuild/SPECS /tmp/rpmbuild/SRPMS
for v in 1.0 2.0; do
    cat > /tmp/rpmbuild/SPECS/aeroftp.spec <<SPEC
Name: aeroftp
Version: $v
Release: 1
Summary: dummy package for the update helper regression test
License: GPL-3.0-only
BuildArch: noarch
%description
Ships the throwaway public key and a version file, like the real aeroftp
rpm ships /usr/lib/aeroftp/RPM-GPG-KEY-aeroftp.asc.
%install
mkdir -p %{buildroot}/usr/lib/aeroftp
cp /tmp/pub.asc %{buildroot}/usr/lib/aeroftp/RPM-GPG-KEY-aeroftp.asc
echo $v > %{buildroot}/usr/lib/aeroftp/version
%files
/usr/lib/aeroftp/RPM-GPG-KEY-aeroftp.asc
/usr/lib/aeroftp/version
SPEC
    rpmbuild -bb --define "_topdir /tmp/rpmbuild" /tmp/rpmbuild/SPECS/aeroftp.spec >/dev/null
done
RPM10=/tmp/rpmbuild/RPMS/noarch/aeroftp-1.0-1.noarch.rpm
RPM20=/tmp/rpmbuild/RPMS/noarch/aeroftp-2.0-1.noarch.rpm

echo "== sign both rpms; rpm -K must say digests signatures OK =="
rpm --import /tmp/pub.asc
for r in "$RPM10" "$RPM20"; do
    rpmsign --addsign \
        --define "__gpg $(command -v gpg)" \
        --define "_gpg_name $GPG_FPR" \
        --define "_gpg_sign_cmd_extra_args --batch --pinentry-mode loopback --passphrase-file $GNUPGHOME/pass" \
        "$r"
    rpm -K "$r" | grep -q "digests signatures OK"
done

# Clean slate for every case: aeroftp 1.0 installed, its shipped key file on
# disk, but the key itself removed from the rpm db. Only a helper-side
# rpm --import of /usr/lib/aeroftp/RPM-GPG-KEY-aeroftp.asc can bring it back.
fresh_v1_without_key() {
    rpm -e aeroftp >/dev/null 2>&1 || true
    rm -rf /usr/lib/aeroftp
    local keys
    keys="$(rpm -qa gpg-pubkey 2>/dev/null || true)"
    if [ -n "$keys" ]; then rpm -e $keys; fi
    rpm --import /tmp/pub.asc
    rpm -i "$RPM10"
    keys="$(rpm -qa gpg-pubkey 2>/dev/null || true)"
    if [ -n "$keys" ]; then rpm -e $keys; fi
    [ "$(cat /usr/lib/aeroftp/version)" = "1.0" ]
    [ -z "$(rpm -qa gpg-pubkey 2>/dev/null || true)" ]
}

mkdir -p /tmp/u
UPDATE=/tmp/u/aeroftp-2.0-1.noarch.rpm
cp "$RPM20" "$UPDATE"
SUM="$(sha256sum < "$UPDATE")"
SUM="${SUM%% *}"

FAIL=0

echo "== C1: stock helper updates 1.0 -> 2.0 =="
fresh_v1_without_key
rc=0; bash /helper "$UPDATE" "$SUM" >/tmp/c1.log 2>&1 || rc=$?
ver="$(cat /usr/lib/aeroftp/version)"
if [ "$rc" -eq 0 ] && [ "$ver" = "2.0" ]; then
    echo "C1 ok (rc=0, version=$ver)"
else
    echo "C1 FAIL (rc=$rc, version=$ver)"; sed 's/^/  C1| /' /tmp/c1.log; FAIL=1
fi

echo "== C2: helper without the import block must fail (NOKEY) =="
sed '/if \[ -f \/usr\/lib\/aeroftp\/RPM-GPG-KEY-aeroftp\.asc \]; then/,/^        fi$/d' /helper > /tmp/helper-noimport
bash -n /tmp/helper-noimport
fresh_v1_without_key
rc=0; bash /tmp/helper-noimport "$UPDATE" "$SUM" >/tmp/c2.log 2>&1 || rc=$?
ver="$(cat /usr/lib/aeroftp/version)"
if [ "$rc" -ne 0 ] && [ "$ver" = "1.0" ] && grep -qiE 'NOKEY|not verified|cannot be verified|signature' /tmp/c2.log; then
    echo "C2 ok (rc=$rc, version=$ver)"
else
    echo "C2 FAIL (rc=$rc, version=$ver)"; sed 's/^/  C2| /' /tmp/c2.log; FAIL=1
fi

echo "== C3: corrupted key file, failed import must stop the update =="
fresh_v1_without_key
rpm --import /tmp/pub.asc
echo "this is not a key" > /usr/lib/aeroftp/RPM-GPG-KEY-aeroftp.asc
rc=0; bash /helper "$UPDATE" "$SUM" >/tmp/c3.log 2>&1 || rc=$?
ver="$(cat /usr/lib/aeroftp/version)"
if [ "$rc" -ne 0 ] && [ "$ver" = "1.0" ] && grep -qiE 'import|key|pubkey' /tmp/c3.log; then
    echo "C3 ok (rc=$rc, version=$ver)"
else
    echo "C3 FAIL (rc=$rc, version=$ver)"; sed 's/^/  C3| /' /tmp/c3.log; FAIL=1
fi

if [ "$FAIL" -ne 0 ]; then
    echo "RESULT: FAIL"
    exit 1
fi
echo "RESULT: C1, C2, C3 all ok"
CONTAINER
