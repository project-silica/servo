#!/usr/bin/env bash
# End-to-end Silica Desktop QEMU verification for `silica-browser.pkg` (Servo v0.9.0):
# 1. Builds Silica OS desktop services + host tools (`image`, `gptdisk`).
# 2. Boots a real Silica Desktop QEMU VM (`--mem 2048 --smp 4 --vga std`) with a
#    fresh 256 MiB GPT data disk and `pkg.keys` provisioned in the boot archive.
# 3. Streams `silica-browser.pkg` over real Silica `netd` TCP into `pkgstore`
#    (`begin` -> `need` -> `put` -> `commit`, verified with Ed25519 + ML-DSA-87).
# 4. Logs into `sessiond`, launches dynamically discovered `servo`, verifies
#    real mouse-click New Tab creation, canonical Silica window controls,
#    optical glass, Maximize/Close, captures the live composited desktop frame,
#    and verifies live Capability Shield O(1) revocation of `audio:play`.
set -euo pipefail

SERVO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WS_ROOT="$(cd "$SERVO_ROOT/.." && pwd)"
PKG_DIR="${1:-$WS_ROOT/target/bundles/silica-browser.pkg}"
WORK="$WS_ROOT/target/servo-qemu-verify"
export SILICA_CONTAINED=1

[ -f "$PKG_DIR/manifest" ] && [ -f "$PKG_DIR/sig" ] && [ -f "$PKG_DIR/pkg.keys" ] || {
  echo "ERROR: missing packed bundle at $PKG_DIR (run ./packaging/pack.sh first)" >&2
  exit 1
}

mkdir -p "$WORK"

# Build host HTTP server + guest verifier.
CARGO_TARGET_DIR="$WS_ROOT/target/servo-qemu-tools" cargo build \
  --manifest-path "$SERVO_ROOT/tests/silica-qemu/host-server/Cargo.toml" --release --quiet
CARGO_TARGET_DIR="$WS_ROOT/target/servo-qemu-tools" RUSTC_WRAPPER="" cargo +silica-x86_64 build \
  --manifest-path "$SERVO_ROOT/tests/silica-qemu/guest-verify/Cargo.toml" \
  --release --target x86_64-unknown-silica --quiet

HOST_SRV="$WS_ROOT/target/servo-qemu-tools/release/servo-qemu-host-server"
GUEST_ELF="$WS_ROOT/target/servo-qemu-tools/x86_64-unknown-silica/release/servoverify"

# Build Silica kernel + loader + system services + image/gptdisk tools using os/tools/lib.
# Invoke via a subshell whose $0 sits inside os/tools so common.sh resolves MANIFEST & WS cleanly.
bash -uo pipefail -c '
  . "$1/os/tools/lib/common.sh"
  . "$1/os/tools/lib/build.sh"
  WORK="$2"
  PKG_DIR="$3"
  GUEST_ELF="$4"
  new_run
  log="$WORK/build.log"
  t=$(build_image_tool "$log") || { cat "$log"; exit 1; }
  l=$(build_loader "$log.loader" x86_64) || { cat "$log.loader"; exit 1; }
  k=$(build_kernel x86_64 "$log.kernel") || { cat "$log.kernel"; exit 1; }
  sys=$(build_system x86_64 "$log.system") || { cat "$log.system"; exit 1; }
  gptdisk=$(host_tool gptdisk "$log.gpt") || { cat "$log.gpt"; exit 1; }

  cp "$sys/services.desktop.list" "$WORK/services.verify.list"
  printf "%s\n" \
    "servoverify program=servoverify memory=25 needs=silica.pkg.Store:read+import,silica.session.Manager:observe+control,silica.ui.Compositor:surface+shell+a11y,silica.net.Tcp:observe,silica.net.Tcp:connect start=boot restart=never" \
    >> "$WORK/services.verify.list"

  entries=(--ramdisk-entry "root=$sys/init.elf")
  for f in "$sys"/*.elf; do
    n=$(basename "$f" .elf)
    case "$n" in init|*.debug|*check|systest) continue ;; esac
    entries+=(--ramdisk-entry "$n=$f")
  done
  entries+=(
    --ramdisk-entry "servoverify=$GUEST_ELF"
    --ramdisk-entry "drivers=$sys/drivers.list"
    --ramdisk-entry "services=$WORK/services.verify.list"
    --ramdisk-entry "pkg.keys=$PKG_DIR/pkg.keys"
  )

  printf "checks=\n" > "$WORK/CMDLINE.TXT"
  "$t" --out "$WORK/servo-verify.img" --sign "$(boot_seed)" --epoch 0 \
    "EFI/BOOT/BOOTX64.EFI=$l" "SILICA/KERNEL.ELF=$k" "SILICA/CMDLINE.TXT=$WORK/CMDLINE.TXT" "${entries[@]}" >"$WORK/image.log" 2>&1 || { cat "$WORK/image.log"; exit 1; }

  "$gptdisk" "$WORK/data.img" data 256 || exit 1
' "$WS_ROOT/os/tools/servo-verify.sh" "$WS_ROOT" "$WORK" "$PKG_DIR" "$GUEST_ELF"

# Start host HTTP server serving silica-browser.pkg on 127.0.0.1:18080 (guest 10.0.2.2:18080).
"$HOST_SRV" "127.0.0.1:18080" "$PKG_DIR" >"$WORK/http.log" 2>&1 &
SRV_PID=$!
trap 'kill "$SRV_PID" 2>/dev/null || true' EXIT
sleep 0.3

# Boot real Silica Desktop VM (2 GiB RAM, 4 vCPUs, VGA, virtio-blk data disk, user-net, HDA).
SERIAL="$WORK/serial.log"
rm -f "$SERIAL"
set +e
"$WS_ROOT/os/tools/qemu.sh" --arch x86_64 --image "$WORK/servo-verify.img" --serial "$SERIAL" \
  --no-exit-device --smp 4 --mem 2048 --vga std --timeout 180 \
  --drive "d0=$WORK/data.img" \
  --device "virtio-blk-pci,drive=d0,disable-legacy=on,iommu_platform=on" \
  --audiodev none,id=snd0 --device ich9-intel-hda --device hda-duplex,audiodev=snd0 \
  --net user >"$WORK/qemu.log" 2>&1 &
QEMU_PID=$!

# Stop QEMU as soon as servoverify prints PASS or ERROR (or timeout).
RESULT=1
for _ in $(seq 1 180); do
  if [ -f "$SERIAL" ]; then
    if grep -q "SERVO-SILICA-QEMU: PASS" "$SERIAL"; then
      RESULT=0
      break
    fi
    if grep -qE "ERROR: (servoverify|kernel|init):" "$SERIAL"; then
      RESULT=1
      break
    fi
  fi
  if ! kill -0 "$QEMU_PID" 2>/dev/null; then
    break
  fi
  sleep 1
done
kill "$QEMU_PID" 2>/dev/null || true
wait "$QEMU_PID" 2>/dev/null || true
set -e

echo "=== Silica Desktop + Servo QEMU Serial Log (tail) ==="
tr -d '\r\0' < "$SERIAL" | tail -n 120
exit $RESULT
