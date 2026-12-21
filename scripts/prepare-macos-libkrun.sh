#!/usr/bin/env bash
# Build the private VMM for Linux guests. Does not install anything globally.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/host-env.sh
[[ "$host_os" == macos ]] || { echo 'Apple silicon only' >&2; exit 2; }
cache="$PWD/.local/libkrun-closefix"
patches="$PWD/patches/libkrun-2.0.0"
out="$PWD/.local/lib"
mkdir -p "$cache" "$out" .local/downloads
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$cache/target-macos}"
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
work=$(mktemp -d /tmp/krun.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
download() {
  local url=$1 archive=$2 digest=$3
  if [[ ! -f "$archive" ]]; then
    curl --fail --location --retry 2 "$url" -o "$work/download"
    printf '%s  %s\n' "$digest" "$work/download" | verify_sha256
    mv "$work/download" "$archive"
  fi
  printf '%s  %s\n' "$digest" "$archive" | verify_sha256
}
archive="$cache/libkrun-2.0.0.tar.gz"
download https://api.github.com/repos/libkrun/libkrun/tarball/v2.0.0 "$archive" \
  4019c747f3aba923cc5ab575d8ba3669056cdced6d8a6286798c5ecd71c8ed21
fw=.local/downloads/libkrunfw-6.1.1-prebuilt-aarch64.tgz
download https://github.com/libkrun/libkrunfw/releases/download/v6.1.1/libkrunfw-prebuilt-aarch64.tgz "$fw" \
  5fcb9f1c9f988644cf75e5e0f631245119b842fb60eee3b2378742a6bc620e8b
tar -xzf "$fw" -C "$work"
make -C "$work/libkrunfw" libkrunfw.6.dylib
mkdir "$work/src"
tar -xzf "$archive" --strip-components=1 -C "$work/src"
verify_sha256 < "$patches/SHA256SUMS"
while read -r _ file; do
  (cd "$work/src" && git apply "$OLDPWD/$file")
done < "$patches/SHA256SUMS"
cd "$work/src"
# Refresh the path embedded by krun_init_src when reusing a Cargo cache.
touch init/init-binary/src/lib.rs
profile=${KUMOBA_LIBKRUN_PROFILE:-release}
case "$profile" in release) dir=release ;; dev) dir=debug ;; *) exit 2 ;; esac
cargo +1.99.0 test --locked -p krun-hvf vtimer_tests
cargo +1.99.0 test --locked -p krun-devices --features blk snapshot
cargo +1.99.0 test --locked -p krun-devices --features blk close_regressions -- --test-threads=1
cargo +1.99.0 test --locked -p libkrun --features blk,ffi snapshot
if [[ $(sysctl -n kern.hv_support 2>/dev/null || true) == 1 ]] && (( $(sw_vers -productVersion | cut -d. -f1) >= 15 )); then
  cargo +1.99.0 test --locked -p libkrun --features blk,ffi snapshot_simd_round_trip -- --ignored
else
  echo 'HVF SIMD hardware test unavailable on this host' >&2
fi
cargo +1.99.0 build --locked -p libkrun --profile "$profile" --features blk,ffi
# Use Rust's bundled linker for the Linux init binary, avoiding a Homebrew LLVM dependency.
RUSTFLAGS='-C linker=rust-lld' cargo +1.99.0 build --locked --manifest-path init/init-binary/Cargo.toml \
  --bin krun-init --target "$guest_target" --profile "$profile"
KRUN_INIT_BINARY_PATH="$CARGO_TARGET_DIR/$guest_target/$dir/krun-init" \
  cargo +1.99.0 build -p krun-init-blob --locked --profile "$profile" --no-default-features --features ffi,libkrun-via-cdylib/ffier-dynlookup
nm -gU "$CARGO_TARGET_DIR/$dir/libkrun.dylib" | grep -F ' _krun_kumoba_arm_parked_restore_v2'
install -m 0644 "$CARGO_TARGET_DIR/$dir/libkrun.dylib" "$out/libkrun.2.dylib"
install -m 0644 "$CARGO_TARGET_DIR/$dir/libkrun_init.dylib" "$out/libkrun_init.0.dylib"
install -m 0644 "$work/libkrunfw/libkrunfw.6.dylib" "$out/"
