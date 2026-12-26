#!/usr/bin/env bash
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
  echo "error: the compiler and the C library for Silica are not in $LLVM_BIN and $SYSROOT" >&2
  exit 1
fi

handed() {
  local tool
  tool=$(command -v "${!1:-}") || { echo "error: $1 must name $2" >&2; return 1; }
  realpath -s "$tool"
}
SILICA_CARGO=$(handed SILICA_CARGO "the cargo that builds for Silica")
if [ "$DO_BUNDLE" -eq 1 ]; then
  SILICA_PKGMAKE=$(handed SILICA_PKGMAKE "pkgmake, which signs a package")
fi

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

FEATURES="bundled,default_tooling,js_jit,max_log_level,multiprocess,servo/default_web_features,webgl,webgpu,webxr"

echo "[servo] building servoshell ($TARGET, profile=$PROFILE)..."
(
  cd "$SERVO_DIR"
  CARGO_TARGET_DIR="$CARGO_TARGET_DIR" \
    "$SILICA_CARGO" build \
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
  SEED="${SILICA_BOOT_SEED:-$WS/target/keys/boot.seed}"
  if [ ! -f "$SEED" ]; then
    echo "error: no signing seed at $SEED: SILICA_BOOT_SEED names one" >&2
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
  echo "[servo] building media-decoder..."
  (cd "$WS/media" && CARGO_TARGET_DIR="$WS/target/media-target" \
    "$SILICA_CARGO" build --release --target "$TARGET" -p media-decoder)
  cp "$WS/target/media-target/$TARGET/release/media-decoder" "$STAGE/media-decoder.elf"
  cp -a "$STAGE/." "$BUNDLE_DIR/files/"
  "$SILICA_PKGMAKE" keys "$SEED" "$BUNDLE_DIR/pkg.keys"
  "$SILICA_PKGMAKE" bundle "$SEED" servo "$STAGE" "$BUNDLE_DIR/manifest" "$BUNDLE_DIR/sig"
  echo "[servo] signed pkgstore bundle written to $BUNDLE_DIR"
fi
