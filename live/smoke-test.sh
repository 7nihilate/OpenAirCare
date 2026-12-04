#!/usr/bin/env bash
# Boot the OpenAirCare Live ISO in QEMU and wait until the app has a window.
# No Bluetooth and no real graphics card are involved: this checks that the
# image boots through its real boot loader and that the session starts.
# The session reports on the first serial port (openaircare-session):
#   OPENAIRCARE-LIVE: window created (secure boot on|off)   OpenGL ES 3 works
#   OPENAIRCARE-LIVE: window up (secure boot on|off)        the window is shown
set -euo pipefail

ISO=""
MODES=()
TIMEOUT=1800
MEM=3072
STAGE=""

die() { printf 'smoke-test.sh: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<EOF
Usage: live/smoke-test.sh ISO [--bios] [--uefi] [--secure-boot]
                          [--timeout SECONDS] [--wait-for-frame]

Boots the ISO headless, one mode after the other, and passes when the
session reports the app's window on the serial port. Default: legacy BIOS,
UEFI, and UEFI with Secure Boot enforcing Microsoft's keys, as on a Windows
PC. Needs qemu-system-x86_64, and ovmf for the UEFI modes.

With KVM a mode passes once the window is on screen. Without KVM
everything is emulated and the app's first frame alone takes a quarter of
an hour, so a mode passes once the window is created (the graphics stack
works); --wait-for-frame waits for it to be shown anyway.

On failure a screenshot of the virtual screen is saved beside the ISO.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bios) MODES+=(bios) ;;
    --uefi) MODES+=(uefi) ;;
    --secure-boot) MODES+=(secure-boot) ;;
    --timeout) shift; TIMEOUT=${1:-} ;;
    --wait-for-frame) STAGE=up ;;
    -h | --help) usage; exit 0 ;;
    -*) die "unknown option: $1" ;;
    *) ISO=$1 ;;
  esac
  shift
done
[[ -n "$ISO" && -f "$ISO" ]] || { usage >&2; exit 1; }
[[ "${#MODES[@]}" -gt 0 ]] || MODES=(secure-boot uefi bios)
command -v qemu-system-x86_64 >/dev/null || die "qemu-system-x86_64 is not installed"

find_ovmf() {
  local f
  for f in /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/ovmf/OVMF.fd \
    /usr/share/edk2/ovmf/OVMF_CODE.fd /usr/share/qemu/OVMF.fd; do
    [[ -f "$f" ]] && { printf '%s\n' "$f"; return; }
  done
  return 1
}

accel=(-accel tcg,thread=multi -cpu max)
if [[ -w /dev/kvm ]]; then
  accel=(-accel kvm -cpu host)
  STAGE=up
fi
[[ -n "$STAGE" ]] || STAGE=created
cpus=$(nproc 2>/dev/null || echo 4)
((cpus > 8)) && cpus=8
((cpus < 2)) && cpus=2

# Save the virtual screen through QEMU's monitor (bash can open TCP).
screendump() {
  local port=$1 out=$2
  { exec 5<>"/dev/tcp/127.0.0.1/$port"; } 2>/dev/null || return 1
  printf 'screendump %s\n' "$out" >&5
  sleep 3
  exec 5>&-
  [[ -s "$out" ]]
}

run_mode() {
  local mode=$1 dir log pid waited=0 result=timeout shot=""
  local want="OPENAIRCARE-LIVE: window $STAGE"
  local port=$((45000 + RANDOM % 5000))
  dir=$(mktemp -d)
  log=$dir/serial.log
  local args=(
    -m "$MEM" -smp "$cpus" "${accel[@]}"
    -drive "file=$ISO,media=cdrom,readonly=on"
    -boot d -display none -no-reboot
    -serial "file:$log" -monitor "telnet:127.0.0.1:$port,server,nowait"
  )
  if [[ "$mode" == secure-boot ]]; then
    # Firmware that enforces Secure Boot, with Microsoft's keys enrolled.
    local sb_code=/usr/share/OVMF/OVMF_CODE_4M.secboot.fd sb_vars=/usr/share/OVMF/OVMF_VARS_4M.ms.fd
    [[ -f "$sb_code" && -f "$sb_vars" ]] || die "no Secure Boot firmware found ($sb_code, $sb_vars: Debian's ovmf package)"
    cp "$sb_vars" "$dir/vars.fd"
    args+=(
      -machine q35,smm=on
      -global driver=cfi.pflash01,property=secure,value=on
      -drive "if=pflash,format=raw,unit=0,readonly=on,file=$sb_code"
      -drive "if=pflash,format=raw,unit=1,file=$dir/vars.fd"
    )
    # The session reports what the firmware said, so a boot that slipped
    # through with Secure Boot off does not count.
    want+=" (secure boot on)"
  fi
  if [[ "$mode" == uefi ]]; then
    local code vars
    code=$(find_ovmf) || die "no UEFI firmware found (install the ovmf package)"
    args+=(-drive "if=pflash,format=raw,readonly=on,file=$code")
    vars=${code/CODE/VARS}
    if [[ "$vars" != "$code" && -f "$vars" ]]; then
      cp "$vars" "$dir/vars.fd"
      args+=(-drive "if=pflash,format=raw,file=$dir/vars.fd")
    fi
  fi

  printf '%s: booting (%s, %s CPUs, waiting up to %s s for "window %s")\n' \
    "$mode" "${accel[1]}" "$cpus" "$TIMEOUT" "$STAGE"
  qemu-system-x86_64 "${args[@]}" &
  pid=$!
  while kill -0 "$pid" 2>/dev/null && ((waited < TIMEOUT)); do
    if grep -qF "$want" "$log" 2>/dev/null; then
      result=pass
      break
    fi
    if grep -q 'OPENAIRCARE-LIVE: session failed' "$log" 2>/dev/null; then
      result="the session reported that the app could not start"
      break
    fi
    sleep 5
    waited=$((waited + 5))
  done

  if [[ "$result" != pass ]]; then
    shot=${ISO%.iso}-smoke-$mode.ppm
    screendump "$port" "$shot" || shot=""
  fi
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true

  if [[ "$result" == pass ]]; then
    printf '%s: PASS after about %s s: %s\n' "$mode" "$waited" "$(grep -aF "$want" "$log" | head -1 | tr -d '\r')"
    rm -rf "$dir"
    return 0
  fi
  if [[ "$result" == timeout ]] && grep -q 'OPENAIRCARE-LIVE: window created' "$log" 2>/dev/null; then
    result="the app created its window but it was not shown within $TIMEOUT s"
  elif [[ "$result" == timeout ]]; then
    result="nothing within $TIMEOUT s"
  fi
  printf '%s: FAIL (%s). Session reports:\n' "$mode" "$result" >&2
  grep -a 'OPENAIRCARE-LIVE' "$log" >&2 || echo "  (none: the session did not start)" >&2
  echo "Last serial output:" >&2
  tail -n 15 "$log" >&2 2>/dev/null || true
  [[ -n "$shot" ]] && printf 'Screenshot of the virtual screen: %s\n' "$shot" >&2
  rm -rf "$dir"
  return 1
}

status=0
for mode in "${MODES[@]}"; do
  run_mode "$mode" || status=1
done
exit "$status"
