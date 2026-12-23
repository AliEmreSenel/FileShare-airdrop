#!/bin/bash
# Try the link and the kernel module on simulated Wi-Fi cards, in a virtual
# machine with this computer's kernel: a mistake there can't crash this one.
# Takes a minute, and no privileges. Needs qemu, KVM, the kernel's headers, iw,
# wpa_supplicant and mkinitcpio's busybox (or BUSYBOX).
set -euo pipefail
here=$(dirname "$(readlink -f "$0")")
repo=$here/../..
modules=/usr/lib/modules/$(uname -r)
work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT

cd "$repo"
cargo build --quiet -p fileshare-awdl
cp -r linux-module "$work/module"
make -s -C "$modules/build" "M=$work/module" modules >/dev/null

root=$work/root
mkdir -p "$root"/{bin,lib/firmware,mod,usr,proc,sys,dev,run,tmp,var}
ln -s lib "$root/lib64"; ln -s ../lib "$root/usr/lib"; ln -s ../run "$root/var/run"
cp "${BUSYBOX:-/usr/lib/initcpio/busybox}" "$root/bin/busybox"
cp "${CARGO_TARGET_DIR:-target}/debug/fileshare-awdl" \
    $(command -v iw ip wpa_supplicant mount kmod ping) "$root/bin/"
ln -s kmod "$root/bin/insmod"
cc -O1 -o "$root/bin/inject" "$here/inject.c"
for l in $(ldd "$root"/bin/* 2>/dev/null | grep -o '/[^ :]*\.so[^ ]*' | sort -u); do
    cp -L "$l" "$root/lib/"
done
for m in rfkill libarc4 cfg80211 mac80211 tun mac80211_hwsim; do
    file=$(find "$modules/kernel" -name "$m.ko*" | head -1)
    case $file in
        *.zst) zstd -qdc "$file" >"$root/mod/$m.ko" ;;
        *.xz) xz -dc "$file" >"$root/mod/$m.ko" ;;
        *) cp "$file" "$root/mod/$m.ko" ;;
    esac
done
cp "$work/module/fileshare_awdl.ko" "$root/mod/"
cp /usr/lib/firmware/regulatory.db* "$root/lib/firmware/"
install -m755 "$here/init" "$root/init"
(cd "$root" && find . | cpio -o -H newc --quiet | zstd -q -1 >"$work/initrd")

timeout 120 qemu-system-x86_64 -enable-kvm -cpu host -smp 2 -m 768 \
    -nographic -no-reboot -nic none -kernel "$modules/vmlinuz" -initrd "$work/initrd" \
    -append "console=ttyS0 quiet loglevel=3 rdinit=/init" | tr -d '\r' | tee "$work/log" |
    grep --line-buffered -oE "(ok:|FAILED:|PASSED).*" || true
grep -q "^PASSED" "$work/log"
