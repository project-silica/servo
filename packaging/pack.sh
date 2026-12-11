#!/usr/bin/env sh
# Package real upstream Servo (servoshell + servo-net + media-decoder + fonts)
# into a dual-signed (Ed25519 + ML-DSA-87) Silica `pkgstore` bundle.
#
# Usage:
#   ./packaging/pack.sh [out-dir] [seed-file]
set -eu

SERVO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WS_ROOT="$(cd "$SERVO_ROOT/.." && pwd)"
OUT_DIR="${1:-$WS_ROOT/target/bundles/silica-browser.pkg}"
SEED_FILE="${2:-}"

SERVO_BIN="$SERVO_ROOT/target/x86_64-unknown-silica/release/servoshell"
NET_BIN="$SERVO_ROOT/target/x86_64-unknown-silica/release/servo-net"
MEDIA_BIN="$WS_ROOT/media/target/x86_64-unknown-silica/release/media-decoder"

for f in "$SERVO_BIN" "$NET_BIN" "$MEDIA_BIN"; do
  if [ ! -f "$f" ]; then
    echo "ERROR: missing built binary: $f" >&2
    exit 1
  fi
done

HOST_TARGET="$WS_ROOT/target/host-tools"
CARGO_TARGET_DIR="$HOST_TARGET" cargo build --manifest-path "$WS_ROOT/os/host-tools/Cargo.toml" --bin pkgmake --bin silica-sdk --offline --quiet
PKGMAKE="$HOST_TARGET/debug/pkgmake"
SILICA_SDK="$HOST_TARGET/debug/silica-sdk"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR/files/bin" "$OUT_DIR/files/fonts"

cp "$SERVO_ROOT/packaging/silica-app.toml" "$OUT_DIR/files/silica-app.toml"
llvm-strip --strip-all -o "$OUT_DIR/files/bin/servo" "$SERVO_BIN"
llvm-strip --strip-all -o "$OUT_DIR/files/bin/servo-net" "$NET_BIN"
llvm-strip --strip-all -o "$OUT_DIR/files/bin/media-decoder" "$MEDIA_BIN"

# Bundle open-source DejaVu TTF fonts for crisp UI + web typography inside `/bundle/fonts/`.
FONT_COUNT=0
for font in \
  /usr/share/fonts/TTF/DejaVuSans.ttf \
  /usr/share/fonts/TTF/DejaVuSans-Bold.ttf \
  /usr/share/fonts/TTF/DejaVuSansMono.ttf \
  /usr/share/fonts/TTF/DejaVuSerif.ttf \
  /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf \
  /usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf \
  /usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf \
  /usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf; do
  if [ -f "$font" ]; then
    base="$(basename "$font")"
    if [ ! -f "$OUT_DIR/files/fonts/$base" ]; then
      cp "$font" "$OUT_DIR/files/fonts/$base"
      FONT_COUNT=$((FONT_COUNT + 1))
    fi
  fi
done
if [ "$FONT_COUNT" -eq 0 ]; then
  echo "WARNING: no DejaVu TTF fonts found on host; Servo will use built-in fallback fonts" >&2
fi

if [ -z "$SEED_FILE" ]; then
  SEED_FILE="$OUT_DIR/.dev-seed"
  head -c 32 /dev/zero | tr '\0' 'S' > "$SEED_FILE"
  CLEAN_SEED=1
else
  CLEAN_SEED=0
fi

"$PKGMAKE" keys "$SEED_FILE" "$OUT_DIR/pkg.keys"
BUNDLE_ID=$("$PKGMAKE" bundle "$SEED_FILE" "servo-0.9.0" "$OUT_DIR/files" "$OUT_DIR/manifest" "$OUT_DIR/sig")
if [ "$CLEAN_SEED" -eq 1 ]; then
  rm -f "$SEED_FILE"
fi

"$SILICA_SDK" verify "$OUT_DIR" "$OUT_DIR/pkg.keys"
echo "SILICA BROWSER BUNDLE READY: $OUT_DIR (id=$BUNDLE_ID)"
ls -lh "$OUT_DIR/files/bin/"
