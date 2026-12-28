#!/usr/bin/env bash
# Cross-build both release binaries without installing an Apple SDK.
set -euo pipefail

stubs=$(mktemp -d)
trap 'rm -rf "$stubs"' EXIT
export stubs
system=$(dirname "$(realpath "$(command -v zig)")")/lib/libc/darwin/libSystem.tbd
test -s "$system"
for lib in System c m; do
  ln -s "$system" "$stubs/lib$lib.tbd"
done

# Rust's Darwin stdlib also links iconv. Use cargo-zigbuild 0.25.1's text stubs.
base=https://raw.githubusercontent.com/rust-cross/cargo-zigbuild/24f340317f53a2f4b3faab871749b46cee760315/src/macos
for lib in libiconv.tbd libcharset.1.tbd; do
  curl --fail --silent --show-error --location --retry 3 "$base/$lib" -o "$stubs/$lib"
done
(cd "$stubs" && sha256sum -c - <<'SHA'
0382e6fd6cc2c31d5c6b9f8acb35457990fb29aa4ff9341d8852f5b718417539  libiconv.tbd
1ee64302f2ff33836c471b92082c188986bae732910423973f124fa515c47a4a  libcharset.1.tbd
SHA
)

# Zig compiles native dependencies. LLD understands the _strmatch export
# requested by crates/osh/build.rs, which Zig's linker rejects.
cat > "$stubs/cc" <<'CC'
#!/bin/sh
exec clang --target="$apple_target" -fuse-ld=lld -Wl,-Z -L"$stubs" "$@"
CC
chmod +x "$stubs/cc"
export RUSTFLAGS="-C linker=$stubs/cc"

build() {
  local cpu=$1 arch=$2 version=$3 target=$1-apple-darwin
  export apple_target="$arch-apple-macos$version" MACOSX_DEPLOYMENT_TARGET="$version"
  export CRATE_CC_NO_DEFAULTS=1 "CC_${cpu}_apple_darwin=zig cc -O3 -fPIC -target $cpu-macos.$version" "AR_${cpu}_apple_darwin=llvm-ar"
  if [[ ${mode} == clippy ]]; then
    cargo clippy --workspace --all-targets --locked --target "$target" -- -D warnings
    return
  fi
  cargo build --release --locked --bin osh --target "$target"
  local bin=${CARGO_TARGET_DIR:-target}/$target/release/osh
  file "$bin" | grep -F "Mach-O 64-bit $arch executable"
  llvm-objdump --macho --exports-trie "$bin" | grep -E '[[:space:]]_strmatch$'
  llvm-objdump --macho --private-headers "$bin" |
    awk '$1 == "minos" || $1 == "version" { print $2 }' | grep -Fx "$version"
}

mode=${1:-release}
build aarch64 arm64 11.0
build x86_64 x86_64 10.12
