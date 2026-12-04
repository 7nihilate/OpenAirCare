#!/usr/bin/env bash
# Build the OpenAirCare Live ISO: a bootable USB image that starts the app.
# Run as root on Debian 13 (trixie), on a Linux filesystem (not /mnt/c).
# See LIVE-USB.md for what the image is, and --help for the options.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(dirname "$HERE")

BINARY=""
RESOURCES=""
OUT=$PWD
WORK=${TMPDIR:-/var/tmp}/openaircare-live
VERSION=""
SNAPSHOT=""
BACKPORTS=true
INSTALL_DEPS=0
MAX_MB=900

HOST_PACKAGES=(live-build debootstrap xorriso squashfs-tools libcap2-bin ca-certificates rsync)

die() { printf 'build.sh: %s\n' "$*" >&2; exit 1; }
say() { printf '\n== %s\n' "$*"; }

usage() {
  cat <<EOF
Usage: live/build.sh --binary PATH [options]

  --binary PATH     the x86_64 release build of openaircare to put in the image
                    (the file inside a release archive, or target/release/openaircare)
  --resources DIR   the app's fonts and icons, as written by collect-resources.sh
                    (default: the "resources" directory beside the binary)
  --out DIR         where the ISO goes (default: the current directory)
  --work DIR        build directory, kept between runs as a package cache
                    (default: $WORK)
  --version X       version in the file name (default: from Cargo.toml)
  --snapshot STAMP  take every package from snapshot.debian.org at this time,
                    for example 20261201T000000Z, so the image can be rebuilt
                    exactly. Default: the current Debian mirrors.
  --no-backports    use the trixie kernel and firmware, not the backports ones
  --max-mb N        fail when the ISO is larger than N MB (default: $MAX_MB)
  --install-deps    apt-get install what this script needs: ${HOST_PACKAGES[*]}
  --help

Writes openaircare-live-VERSION-amd64.iso, its .sha256 and the package list.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) shift; BINARY=${1:-} ;;
    --resources) shift; RESOURCES=${1:-} ;;
    --out) shift; OUT=${1:-} ;;
    --work) shift; WORK=${1:-} ;;
    --version) shift; VERSION=${1:-} ;;
    --snapshot) shift; SNAPSHOT=${1:-} ;;
    --no-backports) BACKPORTS=false ;;
    --max-mb) shift; MAX_MB=${1:-} ;;
    --install-deps) INSTALL_DEPS=1 ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (try --help)" ;;
  esac
  shift
done

[[ "$(id -u)" -eq 0 ]] || die "run as root (live-build builds a chroot)"
[[ -n "$BINARY" ]] || die "--binary PATH is required (try --help)"
[[ -f "$BINARY" ]] || die "no such file: $BINARY"
BINARY=$(readlink -f "$BINARY")
head -c 4 "$BINARY" | grep -q ELF || die "$BINARY is not a Linux program"
[[ -n "$RESOURCES" ]] || RESOURCES=$(dirname "$BINARY")/resources
[[ -f "$RESOURCES/makepad_widgets/resources/IBMPlexSans-Text.ttf" ]]   || die "no fonts in $RESOURCES: run ./collect-resources.sh DIR where the app was built and pass --resources DIR (without them the app shows no text)"
RESOURCES=$(readlink -f "$RESOURCES")
mkdir -p "$OUT" "$WORK"
OUT=$(readlink -f "$OUT")
WORK=$(readlink -f "$WORK")
case "$(stat -f -c %T "$WORK")" in
  v9fs | 9p | drvfs | fuseblk | ntfs* | vfat | exfat)
    die "$WORK is on a Windows filesystem; pass --work with a directory inside Linux" ;;
esac

if [[ -z "$VERSION" ]]; then
  VERSION=$(sed -n '/^\[workspace.package\]/,/^\[/ s/^version *= *"\(.*\)"/\1/p' "$REPO/Cargo.toml" | head -1)
  [[ -n "$VERSION" ]] || die "cannot read the version from Cargo.toml; pass --version"
fi

if [[ "$INSTALL_DEPS" == 1 ]]; then
  say "Installing build tools"
  apt-get update
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${HOST_PACKAGES[@]}"
fi
for cmd in lb debootstrap xorriso unsquashfs getcap rsync; do
  command -v "$cmd" >/dev/null || die "'$cmd' is not installed (run again with --install-deps)"
done

# ---------------------------------------------------------------- config
say "Preparing the build tree in $WORK"
cd "$WORK"
if [[ -d .build ]]; then
  lb clean
fi
rm -rf config
rsync -a "$HERE/config/" config/
# A Windows checkout may have changed the line endings; bash and live-build
# reject CRLF.
find config -type f -exec sed -i 's/\r$//' {} +
chmod 755 config/hooks/normal/* config/includes.chroot/usr/local/bin/*

inc=config/includes.chroot
install -D -m 755 "$BINARY" "$inc/usr/bin/openaircare"
# Fonts and icons, where the app looks on a system-wide install.
mkdir -p "$inc/usr/share/openaircare/resources"
rsync -a --delete "$RESOURCES/" "$inc/usr/share/openaircare/resources/"
find "$inc/usr/share/openaircare/resources" -type d -exec chmod 755 {} +
find "$inc/usr/share/openaircare/resources" -type f -exec chmod 644 {} +
# The build hook sources setup.sh for the Bluetooth identity.
install -D -m 644 "$REPO/setup.sh" "$inc/usr/share/openaircare/setup.sh"
sed -i 's/\r$//' "$inc/usr/share/openaircare/setup.sh"
for doc in README.md SETUP.md LIVE-USB.md LICENSE; do
  [[ -f "$REPO/$doc" ]] && install -D -m 644 "$REPO/$doc" "$inc/usr/share/openaircare/$doc"
done
printf 'OpenAirCare Live %s\nSource: https://github.com/brettpreston/OpenAirCare\n' "$VERSION" \
  > "$inc/usr/share/openaircare/VERSION"

mirror_args=()
apt_options="--yes"
if [[ -n "$SNAPSHOT" ]]; then
  main=https://snapshot.debian.org/archive/debian/$SNAPSHOT/
  security=https://snapshot.debian.org/archive/debian-security/$SNAPSHOT/
  mirror_args=(
    --mirror-bootstrap "$main" --mirror-chroot "$main" --mirror-binary "$main"
    --mirror-chroot-security "$security" --mirror-binary-security "$security"
  )
  # Old snapshots carry expired Release files by design.
  apt_options="--yes -o Acquire::Check-Valid-Until=false"
fi
if [[ "$BACKPORTS" != true ]]; then
  rm -f config/archives/backports.pref.chroot
fi

lb config \
  --distribution trixie \
  --architectures amd64 \
  --archive-areas "main contrib non-free non-free-firmware" \
  --backports "$BACKPORTS" \
  --binary-images iso-hybrid \
  --bootloaders "grub-efi,syslinux" \
  --uefi-secure-boot enable \
  --debian-installer none \
  --memtest none \
  --linux-flavours amd64 \
  --firmware-chroot false \
  --firmware-binary false \
  --apt-recommends false \
  --apt-indices false \
  --apt-options "$apt_options" \
  --chroot-squashfs-compression-type xz \
  --bootappend-live "boot=live components quiet" \
  --image-name openaircare-live \
  --iso-application "OpenAirCare Live" \
  --iso-publisher "OpenAirCare; https://github.com/brettpreston/OpenAirCare" \
  --iso-volume "OPENAIRCARE" \
  --zsync false \
  "${mirror_args[@]}"

# ----------------------------------------------------------------- build
say "Building (this downloads several hundred MB the first time)"
lb build 2>&1 | tee "$WORK/build.log"

built=$(ls -1 "$WORK"/openaircare-live-amd64*.iso 2>/dev/null | head -1)
[[ -n "$built" ]] || die "live-build finished without an ISO; see $WORK/build.log"

# ---------------------------------------------------------------- checks
say "Checking the image"
check=$(mktemp -d)
trap 'rm -rf "$check"' EXIT
listing=$(xorriso -indev "$built" -find / -type f 2>/dev/null)
for path in /live/filesystem.squashfs /isolinux/isolinux.bin /boot/grub/grub.cfg; do
  grep -qF "'$path'" <<<"$listing" || die "the ISO has no $path"
done
grep -qiE "'/EFI/boot/bootx64\.efi'" <<<"$listing" || die "the ISO has no UEFI boot loader (/EFI/boot/bootx64.efi)"
xorriso -osirrox on -indev "$built" -extract /boot/grub/grub.cfg "$check/grub.cfg" >/dev/null 2>&1
grep -q 'menuentry "OpenAirCare"' "$check/grub.cfg" || die "the boot menu was not replaced"
# What matters is the squashfs as shipped: file capabilities are extended
# attributes, and those are the first thing a packing step can drop.
xorriso -osirrox on -indev "$built" -extract /live/filesystem.squashfs "$check/fs.squashfs" >/dev/null 2>&1
unsquashfs -q -n -d "$check/root" "$check/fs.squashfs" usr/bin/openaircare etc/bluetooth/main.conf >/dev/null
caps=$(getcap "$check/root/usr/bin/openaircare")
[[ "$caps" == *cap_net_admin* && "$caps" == *cap_net_raw* ]] \
  || die "the app lost its Bluetooth socket permission in the image (getcap: ${caps:-none})"
grep -q '^DeviceID = bluetooth:004C:0000:0000' "$check/root/etc/bluetooth/main.conf" \
  || die "the Apple vendor ID is not in the image's /etc/bluetooth/main.conf"

size_mb=$(($(stat -c %s "$built") / 1024 / 1024))
[[ "$size_mb" -le "$MAX_MB" ]] || die "the ISO is $size_mb MB, over the $MAX_MB MB budget (--max-mb)"

# ---------------------------------------------------------------- output
name=openaircare-live-$VERSION-amd64
mv "$built" "$OUT/$name.iso"
(cd "$OUT" && sha256sum "$name.iso" > "$name.iso.sha256")
packages=$(ls -1 "$WORK"/*.packages 2>/dev/null | head -1)
[[ -n "$packages" ]] && cp "$packages" "$OUT/$name.packages.txt"

say "Done"
echo "  $OUT/$name.iso  ($size_mb MB)"
echo "  $OUT/$name.iso.sha256"
[[ -n "$packages" ]] && echo "  $OUT/$name.packages.txt  (every Debian package and version in the image)"
[[ -n "$SNAPSHOT" ]] && echo "  packages from snapshot.debian.org at $SNAPSHOT"
echo "Test it without hardware: live/smoke-test.sh $OUT/$name.iso"
