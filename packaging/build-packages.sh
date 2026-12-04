#!/usr/bin/env bash
# Build the libsekka distribution package (.deb on Ubuntu 26.04, .rpm on Fedora 44/45).
#
#   bash packaging/build-packages.sh <out-dir>
#
# Run from the libsekka root, as root, inside a disposable container of the target
# distribution (ubuntu:26.04, fedora:44 or fedora:45). It installs the build dependencies
# with the distribution's package manager, Rust 1.100.1 through rustup, and pinned,
# SHA256-verified cargo-c and nFPM releases. It then installs libsekka into a staging root
# with `cargo cinstall` (into the distribution's libdir, so that ld.so finds the library
# without extra configuration) and packages it with packaging/nfpm.yaml. It writes exactly
# one file into <out-dir>:
#
#   libsekka_<version>-1.ubuntu26.04_amd64.deb   on Ubuntu 26.04
#   libsekka-<version>-1.fc<NN>.x86_64.rpm       on Fedora <NN> (44 or 45)
#
# The release inside the .deb stays 1~ubuntu26.04 (the tilde keeps dpkg's version order),
# but the file name uses a dot: GitHub replaces a tilde in a release asset name with a dot,
# so a dotted name keeps the asset, SHA256SUMS and the documentation in agreement.
#
# <version> is the [package] version of Cargo.toml. The source tree is not written to: cargo
# builds into a scratch directory.
set -euo pipefail

usage() {
  echo "usage: bash packaging/build-packages.sh <out-dir>" >&2
  exit 2
}
[ "$#" -eq 1 ] || usage
out_dir=$1

# Pinned tools. Bumping one of them means updating its SHA256 too.
rust_version=1.100.1
rustup_version=1.29.3
rustup_sha256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
cargo_c_version=0.10.28
cargo_c_sha256=debde8114216946e3f48cd8ec0c92e79734ec728baacd73e99d2889b56f18b3b
nfpm_version=2.49.0
nfpm_sha256=2afaa5ffb5e3493402e31e7c67a5a1fb42133e3f66fc315ca0051934125561c7

# This script installs packages system-wide, so it refuses to run anywhere but as root in a
# disposable container (or a GitHub Actions job).
if [ "$(id -u)" -ne 0 ] ||
  { [ ! -e /.dockerenv ] && [ ! -e /run/.containerenv ] && [ "${GITHUB_ACTIONS:-}" != "true" ]; }; then
  echo "build-packages.sh: must run as root inside a disposable container" >&2
  exit 1
fi

src_dir=$(pwd)
if [ ! -f "$src_dir/Cargo.toml" ] || [ ! -f "$src_dir/packaging/nfpm.yaml" ]; then
  echo "build-packages.sh: run from the libsekka root (Cargo.toml not found in $src_dir)" >&2
  exit 1
fi

# Supported targets only. Any other distribution or release stops here, before anything is
# installed: a package built against another release's libraries is not claimed to work.
# shellcheck source=/dev/null
. /etc/os-release
case "${ID:-}:${VERSION_ID:-}" in
  ubuntu:26.04)
    format=deb
    libdir=/usr/lib/x86_64-linux-gnu
    release="1~ubuntu${VERSION_ID}"
    ;;
  fedora:44 | fedora:45)
    format=rpm
    libdir=/usr/lib64
    release="1.fc${VERSION_ID}"
    ;;
  *)
    echo "build-packages.sh: unsupported distribution '${ID:-?} ${VERSION_ID:-?}'" \
      "(supported: ubuntu 26.04, fedora 44, fedora 45)" >&2
    exit 1
    ;;
esac

# The [package] version of Cargo.toml: the first `version = "..."` inside [package].
version=$(awk '
  /^\[/ { in_pkg = ($0 == "[package]") }
  in_pkg && /^version[[:space:]]*=/ { gsub(/.*=[[:space:]]*"|".*/, ""); print; exit }
' Cargo.toml)
if [ -z "$version" ]; then
  echo "build-packages.sh: could not read the [package] version from Cargo.toml" >&2
  exit 1
fi
echo "build-packages.sh: libsekka $version-$release ($format) for $ID $VERSION_ID"

# (1) Build dependencies from the distribution.
if [ "$format" = deb ]; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update
  apt-get install -y --no-install-recommends ca-certificates curl gcc libc6-dev pkg-config
else
  dnf install -y ca-certificates curl gcc pkgconf-pkg-config
fi

# Download a URL to a file and check its SHA256.
fetch_verified() {
  local url=$1 dest=$2 sha256=$3
  curl -fsSL --retry 3 -o "$dest" "$url"
  echo "$sha256  $dest" | sha256sum -c
}

# (2) Rust through rustup (the distribution's Rust is too old), cargo-c and nFPM.
work=$(mktemp -d /tmp/libsekka-pkg.XXXXXX)
tools="$work/tools"
mkdir -p "$tools"
export RUSTUP_HOME="$work/rustup" CARGO_HOME="$work/cargo"
fetch_verified \
  "https://static.rust-lang.org/rustup/archive/$rustup_version/x86_64-unknown-linux-gnu/rustup-init" \
  "$tools/rustup-init" "$rustup_sha256"
chmod +x "$tools/rustup-init"
"$tools/rustup-init" -y --no-modify-path --profile minimal --default-toolchain "$rust_version"
# Pin the toolchain explicitly, whatever rust-toolchain file a parent directory may carry.
export RUSTUP_TOOLCHAIN="$rust_version"
export PATH="$CARGO_HOME/bin:$tools:$PATH"

fetch_verified \
  "https://github.com/lu-zero/cargo-c/releases/download/v$cargo_c_version/cargo-c-x86_64-unknown-linux-musl.tar.gz" \
  "$work/cargo-c.tar.gz" "$cargo_c_sha256"
tar -xzf "$work/cargo-c.tar.gz" -C "$CARGO_HOME/bin"
fetch_verified \
  "https://github.com/goreleaser/nfpm/releases/download/v$nfpm_version/nfpm_${nfpm_version}_Linux_x86_64.tar.gz" \
  "$work/nfpm.tar.gz" "$nfpm_sha256"
tar -xzf "$work/nfpm.tar.gz" -C "$tools" nfpm

rustc --version
cargo cinstall --version

# (3) Build and stage: the shared library, sekka.pc and the header with cargo-c, plus
# sekka-dict-tool. Only the cdylib is built (the package carries no static library).
stage="$work/stage"
export CARGO_TARGET_DIR="$work/target"
cargo cinstall --locked --release --library-type cdylib \
  --prefix=/usr --libdir="$libdir" --destdir="$stage"
cargo build --locked --release --bin sekka-dict-tool
install -Dm0755 "$CARGO_TARGET_DIR/release/sekka-dict-tool" "$stage/usr/bin/sekka-dict-tool"
install -Dm0644 LICENSE "$stage/usr/share/doc/libsekka/LICENSE"

# (4) Package. nFPM reads the staged files relative to the staging root.
mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
if [ "$format" = deb ]; then
  # nFPM's default name would carry the release's tilde; name the file explicitly instead.
  package="$out_dir/libsekka_${version}-${release/\~/.}_amd64.deb"
  target="$package"
else
  package="$out_dir/libsekka-${version}-${release}.x86_64.rpm"
  target="$out_dir/"
fi
(
  cd "$stage"
  SEKKA_VERSION="$version" SEKKA_RELEASE="$release" \
    nfpm package --config "$src_dir/packaging/nfpm.yaml" --packager "$format" --target "$target"
)

if [ ! -f "$package" ]; then
  echo "build-packages.sh: expected package $package was not written" >&2
  exit 1
fi
rm -rf "$work"
echo "build-packages.sh: wrote $package"
