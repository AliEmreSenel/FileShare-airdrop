# AirDrop for FileShare

A [FileShare](https://github.com/AliEmreSenel/FileShare) module for Linux that
sends files to iPhones, iPads and Macs nearby, and receives from them, over
AirDrop. The computer's Wi-Fi stays connected, and the Apple device can be on
any Wi-Fi network or none.

**Unofficial.** Not made, approved or supported by Apple. AirDrop, iPhone, iPad
and Mac are Apple's trademarks and only say here what this works with. It's
written from public research on the protocol, contains nothing of Apple's, and
may stop working with any update of theirs.

## Install

In FileShare's settings, under *Modules*, add `AliEmreSenel/FileShare-airdrop`.
Or:

```sh
fsh module install AliEmreSenel/FileShare-airdrop
```

Then set up its *helper* there (`fsh module helper airdrop on`), once. It asks
for your password: the Wi-Fi link needs a small service that may send raw Wi-Fi
frames, and a kernel module for [some networks](#the-kernel-module). See
[`setup.sh`](setup.sh) for all it does.

## Use

- **Send**: *Look for Apple devices*, then pick one, as with any device in
  FileShare. On the command line: `fsh module use airdrop look`, then
  `fsh send FILE --to "airdrop://NAME"`.
- **Receive**: *Receive for 10 minutes*, or always (a switch in the settings).
  Then share from the iPhone and pick this computer. You're asked before
  anything is saved.

The Apple device has to be unlocked and set to **Everyone for 10 Minutes**
(Settings › General › AirDrop). *Contacts Only* needs an identity signed by
Apple. So neither side knows who the other really is: the name is what the
device says.

## What it takes

- Linux with systemd and BlueZ, and a Bluetooth adapter that's on.
- A Wi-Fi card whose driver uses mac80211 and has monitor mode: most Intel,
  Realtek, MediaTek and Atheros ones. Tried with a Realtek RTL8852AE.
- The card may be connected to a Wi-Fi network or not, but Wi-Fi has to be on.
  While it isn't connected and AirDrop is in use, the list of networks is
  brought up to date once a minute only, and later still during a transfer.

A firewall has to let in 8771/tcp and 5353/udp on the interface `awdl0`.

### The kernel module

Apple devices meet on channels 6, 44 and 149. When the computer's network is
on another, the card has to visit those for a moment at a time, and Linux holds
back all data during such visits. The [module](linux-module/fileshare_awdl.c)
lets just these frames through. Setting up builds it if `dkms` and the kernel's
headers are there, and rebuilds follow each new kernel. Without it, only
devices that come to your network's channel are found.

## Remove

Remove it in FileShare's settings, or `fsh module remove airdrop`. Its helper
goes first, which asks for your password.

## Build

The module is WebAssembly, the Wi-Fi link an ordinary program. This needs
Rust's `wasm32-wasip2` target and clang.

```sh
./package.sh
fsh module install dist/FileShare-airdrop.tar.gz
```

| | |
| --- | --- |
| `crates/fileshare-airdrop` | The module FileShare runs: waking devices over Bluetooth, finding them, AirDrop's requests |
| `crates/fileshare-awdl` | The Wi-Fi link, a service of its own because it needs privileges |
| `linux-module` | The kernel module |
| `tests/vm` | Both on simulated Wi-Fi cards in a virtual machine: `tests/vm/run.sh` |

[How it works](docs/HOW.md), and what it took.

## License

AGPL-3.0-or-later. The kernel module: GPL-2.0.
