#!/usr/bin/env bash
# Native Silica OS build & packaging script for Servo (`project-silica/servo`).
#
# Builds the dynamic PIE `servoshell` binary for `x86_64-unknown-silica` against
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

TARGET="x86_64-unknown-silica"
SYSROOT="${SILICA_SYSROOT:-$WS/target/sysroot-$TARGET}"
LLVM_BIN="${SILICA_LLVM_BIN:-$WS/target/llvm-silica/bin}"
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WS/target/servo-target}"
MOZJS_VENDOR="$WS/target/servo-vendor/mozjs_sys"
AWSLC_VENDOR="$WS/target/servo-vendor/aws-lc-sys"

if [ ! -x "$LLVM_BIN/clang" ] || [ ! -d "$SYSROOT/include" ]; then
  echo "error: Silica LLVM/sysroot not found ($LLVM_BIN / $SYSROOT); run ./tools/init.sh first" >&2
  exit 1
fi

# Materialize patched mozjs_sys cleanly inside disposable target/ without storing
# 170 MiB of upstream SpiderMonkey source in git.
if [ ! -f "$MOZJS_VENDOR/.silica-patched" ]; then
  echo "[servo] preparing patched mozjs_sys in $MOZJS_VENDOR"
  cargo fetch --manifest-path "$SERVO_DIR/Cargo.toml" --locked >/dev/null 2>&1 || true
  MOZJS_SRC="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/mozjs_sys-153.8.0-0 2>/dev/null | head -n1 || true)"
  if [ -z "$MOZJS_SRC" ]; then
    echo "error: mozjs_sys-153.8.0-0 not found in cargo registry cache" >&2
    exit 1
  fi
  rm -rf "$MOZJS_VENDOR"
  mkdir -p "$(dirname "$MOZJS_VENDOR")"
  cp -a "$MOZJS_SRC" "$MOZJS_VENDOR"
  (cd "$MOZJS_VENDOR" && patch -p1 < "$SERVO_DIR/patches/mozjs_sys/0001-silica-native-target.patch")
  touch "$MOZJS_VENDOR/.silica-patched"
fi

if [ ! -f "$AWSLC_VENDOR/.silica-patched" ]; then
  echo "[servo] preparing patched aws-lc-sys in $AWSLC_VENDOR"
  cargo fetch --manifest-path "$SERVO_DIR/Cargo.toml" --locked >/dev/null 2>&1 || true
  AWSLC_SRC="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/aws-lc-sys-0.47.0 2>/dev/null | head -n1 || true)"
  if [ -z "$AWSLC_SRC" ]; then
    echo "error: aws-lc-sys-0.47.0 not found in cargo registry cache" >&2
    exit 1
  fi
  rm -rf "$AWSLC_VENDOR"
  mkdir -p "$(dirname "$AWSLC_VENDOR")"
  cp -a "$AWSLC_SRC" "$AWSLC_VENDOR"
  (cd "$AWSLC_VENDOR" && patch -p1 < "$SERVO_DIR/patches/aws-lc-sys/0001-silica-getentropy.patch")
  touch "$AWSLC_VENDOR/.silica-patched"
fi

CARGO_PROFILE_ARGS=()
OUT_SUBDIR="debug"
if [ "$PROFILE" = "release" ]; then
  CARGO_PROFILE_ARGS=(--release)
  OUT_SUBDIR="release"
fi

FEATURES="bundled,default_tooling,js_jit,multiprocess,webgl,webgpu,subtlecrypto"

echo "[servo] building servoshell ($TARGET, profile=$PROFILE)..."
(
  cd "$SERVO_DIR"
  CARGO_TARGET_DIR="$CARGO_TARGET_DIR" \
    cargo +silica-x86_64 build \
      --target "$TARGET" \
      "${CARGO_PROFILE_ARGS[@]}" \
      --config "patch.crates-io.mozjs_sys.path=\"$MOZJS_VENDOR\"" \
      --config "patch.crates-io.aws-lc-sys.path=\"$AWSLC_VENDOR\"" \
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
  PKGMAKE=""
  for cand in "$WS/target/host-tools/release/pkgmake" "$WS/target/host-tools/debug/pkgmake"; do
    if [ -x "$cand" ]; then
      PKGMAKE="$cand"
      break
    fi
  done
  SEED="${SILICA_BOOT_SEED:-$WS/target/keys/boot.seed}"
  if [ -x "$PKGMAKE" ] && [ -f "$SEED" ]; then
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
    # Bundle isolated media-decoder if built in sibling project-silica/media.
    for dec in "$WS/target/media-target/$TARGET/release/media-decoder" "$WS/target/media-target/$TARGET/debug/media-decoder"; do
      if [ -f "$dec" ]; then
        cp "$dec" "$STAGE/media-decoder.elf"
        break
      fi
    done
    cp -a "$STAGE/." "$BUNDLE_DIR/files/"
    "$PKGMAKE" keys "$SEED" "$BUNDLE_DIR/pkg.keys"
    "$PKGMAKE" bundle "$SEED" servo "$STAGE" "$BUNDLE_DIR/manifest" "$BUNDLE_DIR/sig"
    echo "[servo] signed pkgstore bundle written to $BUNDLE_DIR"
  else
    echo "warning: skipping --bundle (pkgmake or boot.seed not built yet)" >&2
  fi
fi
