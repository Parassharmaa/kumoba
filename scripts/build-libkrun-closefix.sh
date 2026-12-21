#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -s) == Linux ]] || { echo 'Run this builder inside the Linux test host.' >&2; exit 2; }
mode=${1:-patched}
[[ "$mode" == stock || "$mode" == patched ]] || { echo 'usage: build-libkrun-closefix.sh [stock|patched]' >&2; exit 2; }
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
for tool in cargo curl tar patch flock sha256sum readelf gcc getconf; do
  command -v "$tool" >/dev/null || { printf 'Missing prerequisite: %s\n' "$tool" >&2; exit 2; }
done
patches="$PWD/patches/libkrun-2.0.0"
cache="$PWD/.local/libkrun-closefix"
mkdir -p "$cache"
exec 9>"$cache/build.lock"
flock -n 9 || { echo 'Another closefix build is running.' >&2; exit 1; }
rustfmt +1.99.0 --version
sha256sum -c "$patches/SHA256SUMS"
archive="$cache/libkrun-2.0.0.tar.gz"
if [[ ! -f "$archive" ]]; then
  curl --fail --location --retry 2 https://api.github.com/repos/libkrun/libkrun/tarball/v2.0.0 -o "$archive.partial"
  mv "$archive.partial" "$archive"
fi
printf '%s  %s\n' 4019c747f3aba923cc5ab575d8ba3669056cdced6d8a6286798c5ecd71c8ed21 "$archive" | sha256sum -c -
# The vsock chdir test encodes its absolute path in sockaddr_un.sun_path.
# A checkout under the Actions workspace exceeds Linux's 108-byte field.
source_dir=$(mktemp -d /tmp/krun.XXXXXXXX)
trap 'rm -rf -- "$source_dir"' EXIT
tar -xzf "$archive" --strip-components=1 -C "$source_dir"
imago=$(awk '/^name = "imago"$/ { getline; gsub(/"/, "", $3); print $3 }' "$source_dir/Cargo.lock")
[[ "$imago" == "$(<"$patches/imago-version")" ]] || { echo "libkrun links imago $imago; update patches/libkrun-2.0.0/imago-version and the imago dev-dependency of the kumoba crate to match" >&2; exit 1; }
patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0001-close-regressions.patch"
if [[ "$mode" == patched ]]; then
  patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0002-zero-credit-eof.patch"
  patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0003-snapshot.patch"
fi
patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0004-init-workspace.patch"
if [[ "$mode" == patched ]]; then
  patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0005-sparse-writes.patch"
  patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0006-vmgenid.patch"
  patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0009-virtiofs.patch"
  patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0010-check-restore.patch"
  patch -d "$source_dir" --fuzz=0 -p1 < "$patches/0011-arm-snapshot.patch"
fi
libc=$(getconf GNU_LIBC_VERSION | tr ' ' -)
export CARGO_TARGET_DIR="$cache/target-$mode-$libc"
cd "$source_dir"
# krun_init_src embeds CARGO_MANIFEST_DIR at compile time. The archive keeps
# old timestamps, so a restored target cache can point at yesterday's tempdir.
touch init/init-binary/src/lib.rs
cargo +1.99.0 test -p krun-devices --locked --features blk close_regressions -- --nocapture --test-threads=1
cargo +1.99.0 test -p krun-devices --locked --features blk
if [[ "$mode" == patched ]]; then
  cargo +1.99.0 test -p libkrun --locked --features blk,ffi snapshot
fi
cargo +1.99.0 build -p libkrun --release --locked --features blk,ffi
cargo +1.99.0 build -p krun-init-blob --release --locked --no-default-features --features ffi,libkrun-via-cdylib/ffier-dynlookup
output="$cache/$mode"
mkdir -p "$output"
cp "$CARGO_TARGET_DIR/release/libkrun_init.so" "$output/libkrun_init.so.0.next"
mv "$output/libkrun_init.so.0.next" "$output/libkrun_init.so.0"
cp "$CARGO_TARGET_DIR/release/libkrun.so" "$output/libkrun.so.2.next"
mv "$output/libkrun.so.2.next" "$output/libkrun.so.2"
{
  printf 'Upstream commit: 35010041be248e17d662730b1869d249151918e2\nMode: %s\nFeatures: blk, ffi, separate krun-init-blob\nSource: %s\n' "$mode" "$source_dir"
  rustc +1.99.0 -Vv
  gcc --version | head -1
  sha256sum "$archive" "$patches"/*.patch Cargo.lock init/init-binary/Cargo.lock "$output/libkrun.so.2" "$output/libkrun_init.so.0"
  if [[ "$mode" == patched && $(uname -m) == x86_64 ]]; then
    readelf --dyn-syms --wide "$output/libkrun.so.2" | grep -w kumoba_check_restore_v2
  fi
  readelf -d "$output/libkrun.so.2" | grep SONAME | grep -F '[libkrun.so.2]'
  readelf -d "$output/libkrun_init.so.0" | grep SONAME | grep -F '[libkrun_init.so.0]'
} > "$output/build-manifest.txt"
printf 'Built trusted override: %s\nManifest: %s\n' "$output/libkrun.so.2" "$output/build-manifest.txt"
