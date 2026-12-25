#!/bin/sh
# What AirDrop needs root for: a service that runs the Wi-Fi link, a rule that
# keeps NetworkManager off its interfaces, and a small kernel module for
# networks on a channel iPhones don't use.
#
#   sudo ./setup.sh            set it up for you, or update it
#   sudo ./setup.sh --remove   take it all away again
#
# FileShare runs it with your user ID when you set up AirDrop's helper there,
# and with --remove when you remove the helper or AirDrop.
set -eu

here=$(dirname "$(readlink -f "$0")")
units=/etc/systemd/system
rules=/etc/udev/rules.d/80-fileshare-awdl.rules
module=fileshare-awdl
version=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"$/\1/p' "$here/linux-module/dkms.conf")

fail() {
    echo "$1" >&2
    exit 1
}
[ "$(id -u)" = 0 ] || fail "Run it with sudo."
link=$here/fileshare-awdl-$(uname -m)

remove_module() {
    modprobe -r fileshare_awdl 2>/dev/null || true
    if [ -d "/var/lib/dkms/$module" ]; then
        dkms remove "$module/$version" --all >/dev/null 2>&1 || true
    fi
    rm -rf "/usr/src/$module-${version:?}"
}

if [ "${1:-}" = --remove ]; then
    systemctl disable --now fileshare-awdl.socket 2>/dev/null || true
    systemctl stop 'fileshare-awdl@*' 2>/dev/null || true
    rm -f "$units/fileshare-awdl.socket" "$units/fileshare-awdl@.service"
    rm -f "$rules" /usr/local/bin/fileshare-awdl /etc/modules-load.d/fileshare-awdl.conf
    # systemd leaves it, and FileShare takes it for the helper.
    rm -f /run/fileshare-awdl.sock
    systemctl daemon-reload
    remove_module
    exit 0
fi

user=${1:-${SUDO_UID:-}}
case $user in
    '' | 0 | *[!0-9]*) fail "Run it with sudo, from the account that uses FileShare." ;;
esac

[ -f "$link" ] || fail "This package has nothing for this computer's processor ($(uname -m))."

systemctl stop fileshare-awdl.socket 'fileshare-awdl@*' 2>/dev/null || true
install -m755 "$link" /usr/local/bin/fileshare-awdl
install -m644 "$here/systemd/fileshare-awdl@.service" "$units/"
sed "s/@USER@/$user/" "$here/systemd/fileshare-awdl.socket" >"$units/fileshare-awdl.socket"
chmod 644 "$units/fileshare-awdl.socket"
install -m644 "$here/systemd/80-fileshare-awdl.rules" "$rules"
udevadm control --reload
systemctl daemon-reload
systemctl enable --now fileshare-awdl.socket

# FileShare shows what follows NOTE.
if ! command -v dkms >/dev/null; then
    echo "NOTE: On some Wi-Fi networks this finds no iPhones. Install dkms and your kernel's headers, then set it up again."
    exit 0
fi
# Nothing to build if this kernel has it already.
if ! diff -rq "$here/linux-module" "/usr/src/$module-$version" >/dev/null 2>&1 ||
    ! dkms status "$module/$version" -k "$(uname -r)" | grep -q installed; then
    # Some systems delete the running kernel's files when they update it.
    if [ ! -d "/lib/modules/$(uname -r)/kernel" ]; then
        echo "NOTE: Linux was updated. Restart the computer, then set this up again: until then it finds no iPhones on some Wi-Fi networks."
        exit 0
    fi
    remove_module
    cp -r "$here/linux-module" "/usr/src/$module-$version"
    if ! dkms install "$module/$version" >&2; then
        echo "NOTE: The kernel module didn't build, so on some Wi-Fi networks this finds no iPhones. Install your kernel's headers, then set it up again."
        exit 0
    fi
fi
# The other kernels this computer can start need it too.
for kernel in /lib/modules/*/build; do
    kernel=${kernel%/build}
    [ -d "$kernel/kernel" ] || continue
    dkms install "$module/$version" -k "${kernel##*/}" >&2 || true
done
echo fileshare_awdl >/etc/modules-load.d/fileshare-awdl.conf
modprobe fileshare_awdl ||
    echo "NOTE: The kernel module didn't load. Restart the computer if its kernel was just updated."
