#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only
set -euo pipefail

if [[ ${TAURI_ENV_TARGET_TRIPLE:-} != x86_64-unknown-linux-gnu ]]; then
  exit 0
fi

# Tauri CLI 2.13.0 verifies this same digest when it reads its bundler cache.
sha256=7e94585bd146e20022df4fee574f10967840bae9ded3b5099a13b182cdb0d2f8
repo=tauri-apps/tauri-gstreamer-plugin
asset=libgsttauriasset-x86_64.so
release=gst-plugin-tauri-v0.0.2
plugin=libgsttauriasset.so
cache_dir="${XDG_CACHE_HOME:-$HOME/.cache}/tauri/gstreamer-1.0/x86_64"
mkdir -p "$cache_dir"
cd "$cache_dir"

verify() {
  printf '%s  %s\n' "$sha256" "$1" | sha256sum --check --status
}

if [[ -f "$plugin" ]] && verify "$plugin"; then
  exit 0
fi

tmp=$(mktemp ".${plugin}.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
urls=(
  "https://github.com/$repo/releases/download/$release/$asset"
  "https://api.github.com/repos/$repo/releases/assets/796794632"
)
for url in "${urls[@]}"; do
  if ! curl --fail --location --silent --show-error --retry 2 \
    --proto '=https' --proto-redir '=https' --connect-timeout 15 --max-time 60 \
    --header 'Accept: application/octet-stream' --output "$tmp" "$url"; then
    continue
  fi
  if verify "$tmp"; then
    chmod 644 "$tmp"
    mv -f "$tmp" "$plugin"
    exit 0
  fi
  echo "SHA-256 mismatch for $url" >&2
done

echo "Could not obtain a verified $asset from release $release" >&2
exit 1
