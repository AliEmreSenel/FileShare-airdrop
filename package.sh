#!/bin/sh
# Build the plugin's package: dist/FileShare-airdrop-linux-<arch>.tar.gz
set -eu
cd "$(dirname "$0")"

cargo build --release
built=${CARGO_TARGET_DIR:-target}/release
arch=$(uname -m)
out=dist/package
rm -rf "$PWD/dist/package"
mkdir -p "$out"
cp "$built/fileshare-airdrop" "$built/fileshare-awdl" "$out/"
cp -r plugin.json setup.sh systemd linux-module README.md LICENSE "$out/"
tar -C "$out" --owner=0 --group=0 --sort=name -czf "dist/FileShare-airdrop-linux-$arch.tar.gz" \
    $(ls "$out")
rm -rf "$PWD/dist/package"
echo "dist/FileShare-airdrop-linux-$arch.tar.gz"
