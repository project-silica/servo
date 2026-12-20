#!/usr/bin/env bash
# Native Silica OS build & packaging script for Servo (`project-silica/servo`).
#
# Builds the dynamic PIE `servoshell` binary for `amd64-projectsilica-silica` against
# the Silica LLVM/mlibc sysroot and Mesa Zink/Venus GPU stack, verifies ELF target
# purity (PT_INTERP=/lib/ld.so, ET_DYN, zero Linux/glibc deps), and optionally
# signs `target/bundles/servo.pkg` via `pkgmake`.
#
# Usage:
#   ./servo/tools/build.sh [--debug|--release] [--bundle]
set -euo pipefail

SERVO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WS="$(cd "$SERVO_DIR/.." && pwd)"

PROFILE="release"
DO_BUNDLE=0
for arg in "$@"; do
  case "$arg" in
    --debug) PROFILE="dev" ;;
    --release) PROFILE="release" ;;
    --bundle) DO_BUNDLE=1 ;;
    -h|--help)
      echo "Usage: $0 [--debug|--release] [--bundle]"
      exit 0
      ;;
    *)
      echo "error: unknown argument '$arg'" >&2
      exit 2
      ;;
  esac
done

TARGET="amd64-projectsilica-silica"
SYSROOT="${SILICA_SYSROOT:-$WS/target/sysroot-$TARGET}"
LLVM_BIN="${SILICA_LLVM_BIN:-$WS/target/llvm-silica/bin}"
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WS/target/servo-target}"
MOZJS_VENDOR="$WS/target/servo-vendor/mozjs_sys"
AWSLC_VENDOR="$WS/target/servo-vendor/aws-lc-sys"
BINDGEN_VENDOR="$WS/target/servo-vendor/bindgen"
SQLITE_VENDOR="$WS/target/servo-vendor/libsqlite3-sys"

if [ ! -x "$LLVM_BIN/clang" ] || [ ! -d "$SYSROOT/include" ]; then
  echo "error: Silica LLVM/sysroot not found ($LLVM_BIN / $SYSROOT); run ./tools/init.sh first" >&2
  exit 1
fi

# Materialize patched upstream crates inside disposable target/ without storing
# their source in git. The copy is rebuilt whenever its patch changes.
prepare_crate() {
  local crate="$1" version="$2" patch_file="$3" out="$4" src
  cmp -s "$patch_file" "$out/.silica-patched" && return
  echo "[servo] preparing patched $crate in $out"
  src="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$crate-$version" 2>/dev/null | head -n1 || true)"
  if [ -z "$src" ]; then
    cargo fetch --manifest-path "$SERVO_DIR/Cargo.toml" --locked
    src="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$crate-$version" 2>/dev/null | head -n1 || true)"
  fi
  if [ -z "$src" ]; then
    echo "error: $crate-$version not found in cargo registry cache" >&2
    exit 1
  fi
  rm -rf "$out"
  mkdir -p "$(dirname "$out")"
  cp -a "$src" "$out"
  (cd "$out" && patch -p1 < "$patch_file")
  cp "$patch_file" "$out/.silica-patched"
}
prepare_crate mozjs_sys 153.8.0-0 "$SERVO_DIR/patches/mozjs_sys/0001-silica-native-target.patch" "$MOZJS_VENDOR"
prepare_crate aws-lc-sys 0.47.0 "$SERVO_DIR/patches/aws-lc-sys/0001-silica-target.patch" "$AWSLC_VENDOR"
prepare_crate bindgen 0.72.1 "$SERVO_DIR/patches/bindgen/0001-self-naming-template-layout.patch" "$BINDGEN_VENDOR"
prepare_crate libsqlite3-sys 0.36.0 "$SERVO_DIR/patches/libsqlite3-sys/0001-silica-native-files.patch" "$SQLITE_VENDOR"

CARGO_PROFILE_ARGS=()
OUT_SUBDIR="debug"
if [ "$PROFILE" = "release" ]; then
  CARGO_PROFILE_ARGS=(--release)
  OUT_SUBDIR="release"
fi

# Servo's own default features, without the gamepads Silica has no driver for.
FEATURES="bundled,default_tooling,js_jit,max_log_level,multiprocess,servo/default_web_features,webgl,webgpu,webxr"

echo "[servo] building servoshell ($TARGET, profile=$PROFILE)..."
(
  cd "$SERVO_DIR"
  CARGO_TARGET_DIR="$CARGO_TARGET_DIR" \
    "$WS/os/tools/silica-cargo.sh" build \
      --target "$TARGET" \
      "${CARGO_PROFILE_ARGS[@]}" \
      --config "patch.crates-io.mozjs_sys.path=\"$MOZJS_VENDOR\"" \
      --config "patch.crates-io.aws-lc-sys.path=\"$AWSLC_VENDOR\"" \
      --config "patch.crates-io.bindgen.path=\"$BINDGEN_VENDOR\"" \
      --config "patch.crates-io.libsqlite3-sys.path=\"$SQLITE_VENDOR\"" \
      --bin servoshell \
      --no-default-features \
      --features "$FEATURES"
)

BIN="$CARGO_TARGET_DIR/$TARGET/$OUT_SUBDIR/servoshell"
if [ ! -f "$BIN" ]; then
  echo "error: expected binary missing at $BIN" >&2
  exit 1
fi

echo "[servo] verifying ELF dynamic PIE & target purity..."
READELF="$LLVM_BIN/llvm-readelf"
if [ -x "$READELF" ]; then
  "$READELF" -h "$BIN" | grep -q "DYN" || { echo "error: servoshell is not ET_DYN PIE" >&2; exit 1; }
  "$READELF" -l "$BIN" | grep -q "ld-silica.so" || { echo "error: servoshell PT_INTERP is not ld-silica.so" >&2; exit 1; }
  if "$READELF" -d "$BIN" | grep -E "ld-linux|GLIBC|libwayland|libX11|libfontconfig|libgstreamer"; then
    echo "error: forbidden foreign shared library dependency detected in servoshell" >&2
    exit 1
  fi
fi

echo "[servo] built -> $BIN ($(ls -lh "$BIN" | awk '{print $5}'))"

if [ "$DO_BUNDLE" -eq 1 ]; then
  # Built here, so that what signs is what the checkout says.
  PKGMAKE="$WS/target/host-tools/release/pkgmake"
  (cd "$WS/os" && RUSTC_WRAPPER="" CARGO_TARGET_DIR="$WS/target/host-tools" cargo build --release -q -p silica-host --bin pkgmake)
  SEED="${SILICA_BOOT_SEED:-$WS/target/keys/boot.seed}"
  if [ ! -f "$SEED" ]; then
    echo "error: no signing seed at $SEED: ./tools/boot.sh --system makes one" >&2
    exit 1
  fi
  BUNDLE_DIR="$WS/target/bundles/servo.pkg"
  STAGE="$WS/target/servo-bundle-stage"
  rm -rf "$STAGE" "$BUNDLE_DIR"
  mkdir -p "$STAGE/bin" "$STAGE/resources" "$BUNDLE_DIR/files"
  cp "$BIN" "$STAGE/bin/servoshell"
  if [ -x "$LLVM_BIN/llvm-strip" ]; then
    "$LLVM_BIN/llvm-strip" --strip-unneeded "$STAGE/bin/servoshell"
  fi
  cp "$SERVO_DIR/silica-app.toml" "$STAGE/silica-app.toml"
  cp -a "$SERVO_DIR/resources/." "$STAGE/resources/"
  # What decodes video and sound is a program of its own, which is given
  # nothing but the stream: built here for the same reason.
  echo "[servo] building media-decoder..."
  (cd "$WS/media" && CARGO_TARGET_DIR="$WS/target/media-target" \
    "$WS/os/tools/silica-cargo.sh" build --release --target "$TARGET" -p media-decoder)
  cp "$WS/target/media-target/$TARGET/release/media-decoder" "$STAGE/media-decoder.elf"
  cp -a "$STAGE/." "$BUNDLE_DIR/files/"
  "$PKGMAKE" keys "$SEED" "$BUNDLE_DIR/pkg.keys"
  "$PKGMAKE" bundle "$SEED" servo "$STAGE" "$BUNDLE_DIR/manifest" "$BUNDLE_DIR/sig"
  echo "[servo] signed pkgstore bundle written to $BUNDLE_DIR"
fi
