#!/bin/sh
# Downloads the pinned cloudflared release that the app bundles as a sidecar
# and verifies each file against the SHA-256 published in the release notes.
# A new version is adopted only after it passes the service-token probe in
# deploy/UPLOAD_TUNNEL.md.
set -eu
version=2026.10.6
linux_sha256=1d356dac769d0dbf62ebe588c4034824bbff98d5790c2f844cc99e0e2f57462d
windows_sha256=d521b3bf68982165f0d06d76732f22d9a105ef057ff3ae4c0986f3a23190950f
base="https://github.com/cloudflare/cloudflared/releases/download/$version"
dir="$(cd "$(dirname "$0")/.." && pwd)/src-tauri/binaries"
mkdir -p "$dir"

fetch() {
  asset=$1 target=$2 expected=$3
  if [ -f "$dir/$target" ] && echo "$expected  $dir/$target" | sha256sum -c --status; then
    echo "ok       $target"
    return
  fi
  tmp="$dir/.$target.download"
  curl -fsSL --retry 3 -o "$tmp" "$base/$asset"
  if ! echo "$expected  $tmp" | sha256sum -c --status; then
    rm -f "$tmp"
    echo "checksum mismatch for $asset $version; nothing was installed" >&2
    exit 1
  fi
  chmod 0755 "$tmp"
  mv "$tmp" "$dir/$target"
  echo "fetched  $target"
}

fetch cloudflared-linux-amd64 cloudflared-x86_64-unknown-linux-gnu "$linux_sha256"
fetch cloudflared-windows-amd64.exe cloudflared-x86_64-pc-windows-msvc.exe "$windows_sha256"
