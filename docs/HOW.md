# How it works

AirDrop finds devices over Bluetooth LE and transfers over AWDL, Apple's own
direct Wi-Fi link: a service found by mDNS (`_airdrop._tcp`) takes HTTPS
requests that carry a CPIO archive. Apple documents only the outline
([Apple Platform Security][apple-sec]). The rest is known from research by the
Secure Mobile Networking Lab at TU Darmstadt, whose [OWL][owl] and
[OpenDrop][opendrop] showed it can be done; none of their code is in here.

A third party can't have an identity signed by Apple, so it can only take part
while a device is set to *Everyone for 10 Minutes*. Google's Quick Share does
the same ([9to5Google][9to5]).

## The requests

In `fileshare-airdrop`. A BLE advertisement in Apple's format
wakes devices, `_airdrop._tcp` in mDNS says who takes files, and HTTPS
requests do the rest: `/Discover`, `/Ask` (answered once the user decided)
and `/Upload`, a cpio archive in gzip or DVZip. Files are staged next to their
destination, then renamed to a name that doesn't exist yet. Paths that would
leave the folder are refused.

## The link

In `fileshare-awdl`. Apple's devices divide time into slots of a
sixteenth of a second, sixteen to a round, and tell each other which channel
they're on in each. They synchronise on the clock of the device that wins an
election. We take part through a monitor interface next to the station
interface, with the same address, so that the card acknowledges what is sent
to us. The connection stays up, and the devices on the link appear on an
interface of their own, `awdl0`.

### Without a network

A card that isn't connected is on no channel, and Linux sends raw frames only
for an interface that has one. So we add an access point on channel 44: it
has no name, answers nobody and says once a second that it's there. With that
the card is where Apple's devices spend the most time, all the time.

Many cards are on one channel at a time, so with the access point there the
computer couldn't join a network. We're silent while anyone looks for networks,
which comes before joining one, and then the access point is gone for a moment.
It isn't taken away sooner: the Realtek driver cuts the search short then, and
sends nothing any more until the interface is made anew. Once
the computer has joined, the link starts over beside that connection. With
Wi-Fi off there is no link.

An iPhone asks whether it may send many frames at once and have them confirmed
together (802.11's *block ack*). A card confirms them only if it knows the
sender. For an access point that's a station, so we add the iPhone as one and
say yes. What's missing of such a batch comes again later, after others, so
`order.rs` puts the frames back in order. Before the access point goes away,
the iPhone is told that this is over.

Desktops look for networks just to list them. That takes seconds in which
nothing arrives, so we stop it: for a minute after the last time, and during a
transfer for up to five. A search for one network by its name, which comes
before joining it, always goes ahead.

### Beside a network

The card stays on its network's channel, and devices visit that when it is
one they use: 6, 44 or 149, or their own network's. Otherwise we go to them.
The driver is asked to *remain on channel* 44 or 149, whichever is nearer to the
network's, for a slot, at most every other one, and the access point holds the
computer's traffic meanwhile. What made that work:

* Linux holds back all data during such a visit, and also waits for the
  card's queues to drain, which on the Realtek tried takes 100 ms: longer than
  the visit. The module in `linux-module` lets AWDL's frames through
  and shortens the wait while the link is in use. Nothing in user space can.
  Without the module there are no visits.
* A visiting card hears badly, whatever the distance: the Realtek driver leaves
  the receive gain as it was set for the network's access point. A strong one
  nearby leaves room for the slowest modulations only, and an iPhone told that
  we can do more may send nothing else. So we announce one antenna, 20 MHz and
  the slowest modulation, then one more at a time for as long as nearly
  everything arrives at the first attempt (`pace.rs`). A step too far silences
  the iPhone for four to nine seconds, so the next connection knows of it, and
  tries again only after a minute of files.
* The Realtek driver clears the channel (RTS/CTS) before any frame longer than
  64 µs, some 120 bytes, and nobody answers that during a visit. It stops when
  a size is set for it (`iw phy ... set rts`), so while the link is up one is.
  It also reserves the channel (CTS-to-self) before frames of more than 1024
  bytes. No setting changes that, and during a visit they never leave, so we
  send files in segments of 900 bytes.
* A visit has to be asked for some 10 ms ahead: an iPhone sends what it has
  waiting at the very start of a slot.
* An iPhone with nothing to say keeps a single slot on each channel (44 in the
  eleventh). Of the slots it offers during a transfer we first take that one,
  or we'd lose it as soon as it falls silent.
* Only one channel, the nearer: the Realtek driver calibrates the card for the
  network's channel, not for visits.
* Not channel 6 if 44 or 149 is allowed: Bluetooth, which AirDrop keeps
  busy, shares the 2.4 GHz band and often the antenna. On the Realtek hardly
  a frame got through there.

## How fast

With an RTL8852AE on channel 36, its access point a hand's breadth away and the
iPhone on another network, files arrived at 150 KB/s and left at 300 KB/s: the
visits take at most half of the time, and that card had to stay with the slowest
modulation. Without a network it stays with the slowest one too, but all of the
time: some 330 KB/s each way at once. There our own frames leave at 54 Mbit/s
instead of 24 once the iPhone is close (-55 dBm).

## One rule for safety

A raw frame may only be sent from the address of
an interface that is up: with any other, the Realtek driver of Linux 7.3
crashes the kernel. `fileshare-awdl` checks before each frame. An interface can
go away right after that, so the kernel module checks again where it can't, and
drops the frame. Without a network the address is that of our own access point,
which nobody else touches.

None of this is tried on a real computer first: `tests/vm/run.sh` runs the link
and the module on simulated cards in a virtual machine.

## What it keeps to

Anyone nearby can send anything. Each of these says what should be so, and is
checked against the code in every case there is, within the limits given, by
[Kani](https://model-checking.github.io/kani/) or by a test that goes through
them all.

| Always | Checked | Where |
| --- | --- | --- |
| The computer's Wi-Fi doesn't notice: the radio is never away for longer than a slot, and then home for most of one, whatever clock others announce. | From any state, for good (Kani) | `node.rs` |
| Nothing is sent from another address, and what's delivered was for us and from who sent it. | Every kind of frame, each byte set to anything | `node.rs` |
| Nothing heard stops the link. | The same, and all bytes up to the lengths in the proofs (Kani) | `node.rs`, `wire.rs` |
| What the card confirmed is delivered: in order, once, and at most 250 ms after it came. | All orders of six events | `order.rs` |
| Others are told a speed there is. | From any state (Kani) | `pace.rs` |
| Only what was offered and accepted is written, as the kind it was, under the name shown, in the folder chosen. | All names of up to three parts out of six, offered and sent | `receive.rs` |
| A damaged archive or message is refused and nothing more. | Each byte, set to others | `archive.rs`, `messages.rs` |
| Files go to the device chosen, though others have its name. | | `tests.rs` |

That nothing is saved after a no is up to FileShare's list of transfers, and is
checked there.

## Not there

AirDrop with contacts, sending links to web pages, resuming what broke off.

Not for Windows: this needs raw Wi-Fi frames sent beside a connection, and
Windows' own drivers never let programs send any ([Wireshark][ws]).

[apple-sec]: https://support.apple.com/guide/security/airdrop-security-sec2261183f4/web
[owl]: https://github.com/seemoo-lab/owl
[opendrop]: https://pypi.org/project/opendrop/
[9to5]: https://9to5google.com/2025/11/20/android-quick-share-airdrop-pixel-10/
[ws]: https://www.wireshark.org/lists/wireshark-dev/201604/msg00203.html
