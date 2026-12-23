#!/bin/sh
# Build the module's package: dist/FileShare-airdrop.tar.gz
# ARCHS: the processors its Wi-Fi link is built for, or just this computer's.
set -eu
cd "$(dirname "$0")"

built=${CARGO_TARGET_DIR:-target}
out=dist/package
rm -rf "$PWD/dist/package"
mkdir -p "$out"
cargo build --release -p fileshare-airdrop --target wasm32-wasip2
cp "$built/wasm32-wasip2/release/fileshare-airdrop.wasm" "$out/module.wasm"
for arch in ${ARCHS:-$(uname -m)}; do
    cargo build --release -p fileshare-awdl --target "$arch-unknown-linux-gnu"
    cp "$built/$arch-unknown-linux-gnu/release/fileshare-awdl" "$out/fileshare-awdl-$arch"
done
cp -r module.json setup.sh systemd linux-module README.md LICENSE "$out/"
tar -C "$out" --owner=0 --group=0 --sort=name -czf dist/FileShare-airdrop.tar.gz \
    $(ls "$out")
rm -rf "$PWD/dist/package"
echo dist/FileShare-airdrop.tar.gz
