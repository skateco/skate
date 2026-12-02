#!/bin/bash
set -euo pipefail

if [[ -n "${DEBUG:-}" ]]; then
  set -x
fi

INSTALL_PATH=${INSTALL_PATH:-/usr/local/bin}
VERSION=${VERSION:-}

os=$(uname -o)
arch=$(uname -m)
vendor="unknown"

if [[ "$os" == "GNU/Linux" ]]; then
  os="linux-gnu"
elif [[ "$os" == "Darwin" ]]; then
  os="darwin"
  vendor="apple"
else
  echo "Unsupported OS: $os" >&2
  exit 1
fi

if [[ "$arch" == *"x86_64"* ]]; then
  arch="x86_64"
elif [[ "$arch" == *"aarch64"* ]]; then
  arch="aarch64"
elif [[ "$arch" == *"arm64"* ]]; then
  arch="aarch64"
else
  echo "Unsupported architecture: $arch" >&2
  exit 1
fi

triple="$arch-$vendor-$os"
archive_name="skatelet-$triple.tar.gz"
declare -a EXTRA_ARGS=()
if [[ -n "${GITHUB_TOKEN:-}" ]]; then
  EXTRA_ARGS=("-H" "Authorization: Bearer $GITHUB_TOKEN")
fi
if [[ -n "$VERSION" ]]; then
  install_url="https://github.com/skateco/skate/releases/download/${VERSION}/${archive_name}"
  release_description="$VERSION"
else
  install_url="https://github.com/skateco/skate/releases/latest/download/${archive_name}"
  release_description="latest stable"
fi

echo "Installing skatelet $release_description for $triple from $install_url"
tmpdir=$(mktemp -d)
trap 'rm -rf "$tmpdir"' EXIT
if ! curl ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"} -fSsL --retry 5 --retry-max-time 30 --retry-all-errors -o "$tmpdir/skatelet.tar.gz" "$install_url"; then
  echo "Failed to download skatelet $release_description asset for $triple: $install_url" >&2
  exit 1
fi
if ! tar -xf "$tmpdir/skatelet.tar.gz" -C "$tmpdir" || [[ ! -f "$tmpdir/skatelet" ]]; then
  echo "Invalid skatelet archive for $release_description ($archive_name)" >&2
  exit 1
fi

sudo install -m 0755 "$tmpdir/skatelet" "${INSTALL_PATH}/skatelet"
echo "Skatelet installed successfully in ${INSTALL_PATH}"
