//! AWDL on Linux: a monitor interface beside the computer's Wi-Fi connection,
//! or on a card without one, and `awdl0`, a network interface like any other,
//! whose packets travel through it.
//!
//! Whoever starts this talks to it over standard input and output, a line
//! at a time: `probe`, or `up`, which lasts until the input closes. Then
//! nothing remains; the kernel sees to that even if the program is killed.

use crate::{
    netlink::{self, check, scanning, visiting, Links, Scan, Station, Wifi},
    node::{Node, Out, SOCIAL},
    pace::Pace,
    wire::{self, link_local, Mac, Packet},
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, BufRead, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};
use tokio::{io::unix::AsyncFd, sync::oneshot, time::sleep_until};

const TAP: &str = "awdl0";
const MONITOR: &str = "fsawdl0";
const ANCHOR: &str = "fsawdl1";
const TAP_MTU: u32 = 1450;
/// In Mbit/s, which anyone in the room hears.
const ADVERT_RATE: u8 = 12;
/// A visit takes up to this long to begin. Others send what they have waiting
/// at the very start of a slot: whoever is late misses it.
const LEAD: u64 = 10_000;
/// The kernel holds everything back during visits, but for this module of
/// ours (linux-module/).
const MODULE: &str = "/sys/module/fileshare_awdl";
/// Frames handed to the card at once: it sends them in time.
const BURST: usize = 16;
/// On a card without a connection, how long to stay away once someone has
/// looked for networks: joining one may take the card to its channel, and
/// many are on one at a time only. Whoever comes later is refused, looks
/// again, and gets it then.
const AFTER_SCAN: u64 = 1_500_000;
/// Looking takes no longer than this, even if nobody says it's over.
const SCAN: u64 = 20_000_000;
/// How often others may look for networks just to list them. A desktop's Wi-Fi
/// settings do so all the time while they're open, for seconds each, which
/// would leave none for AirDrop.
const LOOK_EVERY: u64 = 60_000_000;
/// They wait while files are on their way: this long after the last of it...
const BUSY: u64 = 3_000_000;
/// ...but no longer than this altogether.
const LOOK_AT_LATEST: u64 = 300_000_000;
/// What the pace found out is kept here for the next connection, until the
/// computer restarts.
const KEPT: &str = "RUNTIME_DIRECTORY";
/// Seconds the station may be down before Wi-Fi counts as off: giving it
/// another address takes it down for a moment.
const DOWN: u32 = 3;

fn say(what: serde_json::Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{what}").and_then(|()| out.flush());
}

pub fn main() {
    let mut line = String::new();
    let _ = io::stdin().lock().take(64).read_line(&mut line);
    let result = match line.trim() {
        "probe" => {
            let mut probe = probe();
            probe["version"] = env!("CARGO_PKG_VERSION").into();
            say(json!({ "probe": probe }));
            Ok(())
        }
        "up" => up(),
        _ => Err(io::Error::other("say probe, or up")),
    };
    if let Err(e) = result {
        say(json!({ "failed": e.to_string() }));
        std::process::exit(1);
    }
}

fn channel(freq: u32) -> u8 {
    match freq {
        2484 => 14,
        0..2500 => (freq.saturating_sub(2407) / 5) as u8,
        // 6 GHz has numbers of its own, none of them AWDL's.
        5955.. => 0,
        _ => (freq.saturating_sub(5000) / 5) as u8,
    }
}

fn frequency(channel: u8) -> u32 {
    let base = if channel <= 14 { 2407 } else { 5000 };
    base + 5 * u32::from(channel)
}

/// The channel to visit others on: the nearest to `home`. Cards measure how to
/// correct what they hear for their own channel, and what's sent fast on one far
/// from it is lost. The 2.4 GHz one comes last: cards often share that band with
/// Bluetooth, which AirDrop keeps busy, and don't make room for a visit.
fn away(wifi: &mut Wifi, phy: u32, home: u8) -> Option<u8> {
    let can = std::path::Path::new(MODULE).exists();
    let may = |c: &u8| can && wifi.may_send(phy, frequency(*c)).unwrap_or(false);
    let near = |c: &u8| (*c <= 14, c.abs_diff(home));
    let nearest = SOCIAL.into_iter().filter(may).min_by_key(near);
    nearest.filter(|&c| c != home)
}

/// Where the link runs.
struct Place {
    station: Station,
    channel: u8,
}

fn find(wifi: &mut Wifi) -> io::Result<Place> {
    let station = wifi.station()?;
    let station = station.ok_or_else(|| io::Error::other("AirDrop needs a Wi-Fi card."))?;
    let Some(freq) = station.freq else {
        if switched_off(&station.name) {
            return Err(io::Error::other("Turn on Wi-Fi: AirDrop uses its card."));
        }
        // The first is where devices spend the most time.
        let may = |c: &u8| wifi.may_send(station.phy, frequency(*c)).unwrap_or(false);
        let channel = SOCIAL.into_iter().find(may).ok_or_else(|| {
            io::Error::other("Connect to a Wi-Fi network first: without one, this card may not send where AirDrop is.")
        })?;
        return Ok(Place { station, channel });
    };
    let channel = channel(freq);
    if channel == 0 || !wifi.may_send(station.phy, freq)? {
        return Err(io::Error::other(
            "This Wi-Fi network is on a channel AirDrop can't use.",
        ));
    }
    Ok(Place { station, channel })
}

/// Wait until nobody looks for networks; where to hear of the next time.
/// Taking the channel in the middle of that would cut it short.
fn settle(wifi: &mut Wifi, station: &Station, freq: u32) -> io::Result<OwnedFd> {
    let events = wifi.events(true)?;
    // Refused if somebody does. Otherwise it's over soon, and then as good.
    match wifi.look(station.index, freq) {
        Err(e) if e.raw_os_error() != Some(libc::EBUSY) => return Ok(events),
        _ => {}
    }
    let until = Instant::now() + Duration::from_micros(SCAN);
    let mut event = vec![0; 16 << 10];
    while Instant::now() < until {
        match netlink::read(&events, &mut event) {
            Ok(n) if scanning(&event[..n], station.phy) == Some(Scan::Over) => break,
            Err(e) if would_block(&e) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
    Ok(events)
}

/// Whether the interface is, which it is too while it isn't connected.
fn is_up(station: &str) -> bool {
    let flags = std::fs::read_to_string(format!("/sys/class/net/{station}/flags"));
    let flags = flags.map(|f| i32::from_str_radix(f.trim().trim_start_matches("0x"), 16));
    matches!(flags, Ok(Ok(f)) if f & libc::IFF_UP != 0)
}

/// Whether Wi-Fi is off: by a key, in software, or its interface alone.
fn switched_off(station: &str) -> bool {
    if !is_up(station) {
        return true;
    }
    let card = std::fs::read_dir(format!("/sys/class/net/{station}/phy80211"));
    let mut switches = card.into_iter().flatten().flatten();
    switches.any(|s| {
        let off = |kind| std::fs::read(s.path().join(kind)).is_ok_and(|v| v.starts_with(b"1"));
        off("soft") || off("hard")
    })
}

fn probe() -> serde_json::Value {
    let mut wifi = match Wifi::new() {
        Ok(w) => w,
        Err(e) => return json!({ "problem": e.to_string() }),
    };
    let name = wifi.station().ok().flatten().map(|s| s.name);
    match find(&mut wifi) {
        Ok(Place { station, channel }) => json!({
            "station": name,
            "channel": channel,
            "visits": station.freq.is_some() && away(&mut wifi, station.phy, channel).is_some(),
        }),
        Err(e) => json!({ "station": name, "problem": e.to_string() }),
    }
}

/// A socket for raw frames through interface `index`.
fn air(index: u32) -> io::Result<OwnedFd> {
    let all = (libc::ETH_P_ALL as u16).to_be();
    let kind = libc::SOCK_RAW | libc::SOCK_NONBLOCK;
    let fd = netlink::socket(libc::AF_PACKET, kind, all.into())?;
    // SAFETY: all zeros is a valid sockaddr_ll.
    let mut at: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    at.sll_family = libc::AF_PACKET as u16;
    at.sll_protocol = all;
    at.sll_ifindex = index as i32;
    // SAFETY: the address has the length given, and lives through the call.
    check(unsafe {
        let len = size_of::<libc::sockaddr_ll>() as u32;
        libc::bind(fd.as_raw_fd(), (&raw const at).cast(), len)
    })?;
    for (level, option, value) in [
        (libc::SOL_PACKET, libc::PACKET_IGNORE_OUTGOING, 1),
        (libc::SOL_SOCKET, libc::SO_RCVBUF, 4 << 20),
        // What waits here longer than a slot leaves on the wrong channel.
        (libc::SOL_SOCKET, libc::SO_SNDBUF, 32 << 10),
    ] {
        let value: i32 = value;
        // SAFETY: the option is an i32, which lives through the call.
        check(unsafe {
            libc::setsockopt(fd.as_raw_fd(), level, option, (&raw const value).cast(), 4)
        })?;
    }
    Ok(fd)
}

/// A network interface whose other end is the descriptor returned; it goes
/// with it.
fn tap() -> io::Result<OwnedFd> {
    const TUNSETIFF: u64 = 0x4004_54ca;
    let options = libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: the path ends in a NUL; the descriptor is checked, and ours.
    let fd = unsafe {
        use std::os::fd::FromRawFd;
        OwnedFd::from_raw_fd(check(libc::open(c"/dev/net/tun".as_ptr(), options))?)
    };
    // A struct ifreq: its name, then flags.
    let mut request = [0u8; 40];
    request[..TAP.len()].copy_from_slice(TAP.as_bytes());
    let flags = (libc::IFF_TAP | libc::IFF_NO_PI) as u16;
    request[16..18].copy_from_slice(&flags.to_ne_bytes());
    // SAFETY: the kernel reads and writes one ifreq, which this is.
    let made = unsafe { libc::ioctl(fd.as_raw_fd(), TUNSETIFF as _, request.as_mut_ptr()) };
    check(made).map_err(|e| match e.raw_os_error() {
        Some(libc::EBUSY) => io::Error::other("AirDrop's radio is in use by another account."),
        _ => e,
    })?;
    Ok(fd)
}

fn index_of(name: &str) -> io::Result<u32> {
    let index = std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex"))?;
    index.trim().parse().map_err(io::Error::other)
}

fn up() -> io::Result<()> {
    let mut wifi = Wifi::new()?;
    let Place { station, channel } = find(&mut wifi)?;
    let tap = tap()?;
    let mut links = Links::new()?;
    let idle = station.freq.is_none();
    // Raw frames go out through the interface whose address they're from, on
    // its channel, and the card acknowledges what's sent to it.
    let mut events = None;
    let (via, mac) = if idle {
        events = Some(settle(&mut wifi, &station, frequency(channel))?);
        let (anchor, mac) = wifi.add_anchor(station.phy, ANCHOR)?;
        // Nothing but our frames goes there.
        let _ = std::fs::write(
            format!("/proc/sys/net/ipv6/conf/{ANCHOR}/disable_ipv6"),
            "1",
        );
        let up = links.set_up(anchor, mac, None);
        up.and_then(|()| wifi.anchor(anchor, mac, frequency(channel)))
            .map_err(|e| {
                io::Error::other(format!(
                    "Connect to a Wi-Fi network first: this card can't do AirDrop without one ({e})."
                ))
            })?;
        (ANCHOR.to_string(), mac)
    } else {
        (station.name.clone(), station.mac)
    };
    let monitor = wifi.add_monitor(station.phy, MONITOR)?;
    links.set_up(monitor, mac, None)?;
    let air = air(monitor)?;
    let index = index_of(TAP)?;
    // No address but ours.
    let _ = std::fs::write(format!("/proc/sys/net/ipv6/conf/{TAP}/addr_gen_mode"), "1");
    links.set_up(index, mac, Some(TAP_MTU))?;
    let address = link_local(mac);
    links.add_address(index, address)?;
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();

    let away = if idle {
        None
    } else {
        away(&mut wifi, station.phy, channel)
    };
    let _plain = (idle || away.is_some()).then(|| Plain::new(station.phy));
    let events = match events {
        Some(events) => events,
        None => wifi.events(false)?,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let running = async {
        let (closed, input) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            let _ = closed.send(());
        });
        let mut node = Node::new(mac, name.trim(), channel, away, 0);
        // A visit is something else than a stay.
        let mode = if away.is_some() { "visit" } else { "home" };
        let kept = std::env::var_os(KEPT).map(|dir| Path::new(&dir).join(mode));
        let known = kept.as_ref().and_then(|f| std::fs::read(f).ok());
        node.pace = Pace::new(known.and_then(|k| k.first().copied()));
        // It takes an access point.
        node.expects = idle;
        let radio = Radio {
            epoch: Instant::now(),
            node,
            kept,
            air: watch(air)?,
            tap: watch(tap)?,
            events: watch(events)?,
            visitor: visitor(station.index)?,
            asked_until: 0,
            home: channel,
            back_at: None,
            anchored: idle,
            look_at: LOOK_EVERY,
            busy_until: 0,
            stopped: false,
            expected: BTreeMap::new(),
            via,
            mac,
            unsent: VecDeque::new(),
            links,
            index,
            peers: BTreeSet::new(),
            station,
            wifi,
        };
        say(json!({ "up": { "index": index, "address": address } }));
        tokio::select! {
            r = radio.run() => r,
            _ = input => Ok(()),
        }
    };
    let result = rt.block_on(running);
    // The thread reading the input may never end.
    rt.shutdown_background();
    result
}

/// Frames sent without clearing the channel for them first, until dropped.
///
/// Left to itself, rtw89 does that (RTS/CTS) for anything longer than 64 µs,
/// some 120 bytes here, and during a visit nobody answers. With a size set, it
/// goes by that.
struct Plain(Option<(Wifi, u32)>);

const LARGEST: u32 = 4096;
const UNSET: u32 = u32::MAX;

impl Plain {
    fn new(phy: u32) -> Self {
        // Whoever set a size meant it, and short frames do get through.
        let set = || {
            let mut wifi = Wifi::new()?;
            if wifi.rts(phy)? == Some(UNSET) {
                wifi.set_rts(phy, LARGEST)?;
                return Ok(Some((wifi, phy)));
            }
            Ok::<_, io::Error>(None)
        };
        Self(set().unwrap_or(None))
    }
}

impl Drop for Plain {
    fn drop(&mut self) {
        if let Some((wifi, phy)) = &mut self.0 {
            let _ = wifi.set_rts(*phy, UNSET);
        }
    }
}

/// Asks for visits, which can take a while to be granted, on a thread of its
/// own.
fn visitor(station: u32) -> io::Result<mpsc::Sender<(u32, u32)>> {
    let mut wifi = Wifi::new()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((freq, millis)) = rx.recv() {
            // Busy, scanning say. There's another slot soon.
            let _ = wifi.visit(station, freq, millis);
        }
    });
    Ok(tx)
}

struct Radio {
    epoch: Instant,
    node: Node,
    kept: Option<PathBuf>,
    air: AsyncFd<OwnedFd>,
    tap: AsyncFd<OwnedFd>,
    events: AsyncFd<OwnedFd>,
    visitor: mpsc::Sender<(u32, u32)>,
    /// Slots up to here have had their visit, if any.
    asked_until: u64,
    home: u8,
    /// Without a connection: when to return to that channel, having left it.
    back_at: Option<u64>,
    /// And whether the card is kept on it.
    anchored: bool,
    /// When others may look for networks again, and whether they were just
    /// stopped.
    look_at: u64,
    stopped: bool,
    /// Until when a transfer counts as going on.
    busy_until: u64,
    /// Whom the card was told to expect, and by what number.
    expected: BTreeMap<Mac, u16>,
    /// The interface that frames go out through, and its address.
    via: String,
    mac: Mac,
    /// The card had no room for these yet.
    unsent: VecDeque<Vec<u8>>,
    links: Links,
    index: u32,
    peers: BTreeSet<Mac>,
    station: Station,
    /// Holds the monitor interface.
    wifi: Wifi,
}

fn changed() -> io::Error {
    io::Error::other("The Wi-Fi connection changed.")
}

fn would_block(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::ENOBUFS))
}

fn watch(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: it owns the descriptor, which stays open and the same.
    Ok(unsafe { AsyncFd::register(fd) }?)
}

/// The next thing to read, without losing any when dropped.
async fn next(fd: &AsyncFd<OwnedFd>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut ready = fd.readable().await?;
        if let Ok(read) = ready.try_io(|fd| netlink::read(fd.get_ref(), buf)) {
            return read;
        }
    }
}

impl Radio {
    fn now(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    async fn run(mut self) -> io::Result<()> {
        let mut out = Vec::new();
        let (mut frame, mut packet) = (vec![0; 16 << 10], vec![0; 4 << 10]);
        let mut event = vec![0; 16 << 10];
        let mut second = tokio::time::interval(Duration::from_secs(1));
        let mut down = 0;
        let mut known = self.node.pace.known;
        loop {
            let now = self.now();
            let room = if self.unsent.is_empty() { BURST } else { 0 };
            let next_poll = self.node.poll(now, room, &mut out);
            let next_visit = self.visit(now);
            self.act(&mut out)?;
            // More may be waiting than went; a full card takes no hint.
            let soon = now + 1_000;
            let more = !self.unsent.is_empty() || !self.node.room();
            let at = next_poll
                .min(next_visit)
                .min(if more { soon } else { u64::MAX });
            let wake = self.epoch + Duration::from_micros(at.max(now + 100));
            tokio::select! {
                n = next(&self.air, &mut frame) => {
                    if let Some((f, signal)) = wire::radiotap(&frame[..n?]) {
                        let now = self.now();
                        self.node.heard(now, signal, f, &mut out);
                    }
                }
                n = next(&self.tap, &mut packet), if self.node.room() => {
                    if let Some(p) = Packet::from_ethernet(&packet[..n?]) {
                        let now = self.now();
                        if !wire::multicast(p.to) {
                            self.busy_until = now + BUSY;
                        }
                        self.node.send(now, p);
                    }
                }
                n = next(&self.events, &mut event) => self.happened(&event[..n?], &mut out)?,
                () = sleep_until(wake.into()) => {}
                _ = second.tick() => {
                    if let Some(kept) = self.kept.as_ref().filter(|_| known != self.node.pace.known) {
                        known = self.node.pace.known;
                        let _ = std::fs::write(kept, known.as_slice());
                    }
                    let now = self.wifi.station()?;
                    let same = match (&now, self.station.freq) {
                        // Without a connection its address comes and goes.
                        (Some(now), None) => now.freq.is_none() && now.phy == self.station.phy,
                        _ => now.as_ref() == Some(&self.station),
                    };
                    down = if is_up(&self.station.name) { 0 } else { down + 1 };
                    // Switching Wi-Fi off takes down ours as well.
                    let ours = netlink::is_up_as(self.air.get_ref(), &self.via, self.mac)?;
                    if !same || !ours || down > DOWN {
                        return Err(changed());
                    }
                }
            }
            self.come_back();
        }
    }

    /// The radio is elsewhere now, or somebody else wants it.
    fn happened(&mut self, event: &[u8], out: &mut Vec<Out>) -> io::Result<()> {
        if self.station.freq.is_some() {
            match visiting(event, self.station.index) {
                Some(Some(freq)) => self.node.here = channel(freq),
                Some(None) => self.node.here = self.home,
                None => {}
            }
            return Ok(());
        }
        let Some(scan) = scanning(event, self.station.phy) else {
            return Ok(());
        };
        let now = self.now();
        self.node.here = 0;
        let away = match scan {
            Scan::Begun { named } => {
                let busy = self.busy_until.min(self.look_at + LOOK_AT_LATEST);
                let stop = self.anchored && !named && now < self.look_at.max(busy);
                self.stopped = stop && self.wifi.stop_looking(self.station.index).is_ok();
                SCAN
            }
            Scan::Over if std::mem::take(&mut self.stopped) => 0,
            Scan::Over => {
                self.look_at = now + LOOK_EVERY;
                // Only once it's over: rtw89 would cut it short, and then not
                // send anything any more.
                if self.anchored {
                    for f in self.node.expect_nobody(out) {
                        let _ = self.transmit(&wire::with_radiotap(&f, ADVERT_RATE));
                    }
                    self.expected.clear();
                    self.wifi.release(index_of(ANCHOR)?)?;
                    self.anchored = false;
                }
                AFTER_SCAN
            }
        };
        self.back_at = Some(now + away);
        Ok(())
    }

    /// Return to the channel when it's time.
    fn come_back(&mut self) {
        let now = self.now();
        if self.back_at.is_none_or(|at| now < at) {
            return;
        }
        if !self.anchored {
            let anchor = index_of(ANCHOR);
            let there = anchor.and_then(|a| self.wifi.anchor(a, self.mac, frequency(self.home)));
            if there.is_err() {
                // The computer is joining a network.
                self.back_at = Some(now + 1_000_000);
                return;
            }
            self.anchored = true;
        }
        self.node.here = self.home;
        self.back_at = None;
    }

    /// Ask for the visit the next slot needs, in time; when to look again.
    fn visit(&mut self, now: u64) -> u64 {
        let then = now + LEAD;
        if then >= self.asked_until {
            let (channel, until) = self.node.visit(then);
            self.asked_until = until;
            if let Some(channel) = channel {
                let millis = ((until - now) / 1000) as u32;
                let _ = self.visitor.send((frequency(channel), millis));
            }
        }
        self.asked_until - LEAD
    }

    /// Send a frame, if the card is still as it was. The kernel would send
    /// one from an address that's no longer the card's without an interface,
    /// and the rtw89 driver doesn't check for that (as of 7.3): it would
    /// crash. Reconnecting can change the address, but takes much longer than
    /// what's between the check and the write.
    fn transmit(&self, frame: &[u8]) -> io::Result<()> {
        if !netlink::is_up_as(self.air.get_ref(), &self.via, self.mac)? {
            return Err(changed());
        }
        match netlink::write(self.air.get_ref(), frame) {
            Err(e) if e.raw_os_error() == Some(libc::ENETDOWN) => Err(changed()),
            Err(e) if !would_block(&e) => {
                eprintln!("a frame was refused: {e}");
                Ok(())
            }
            r => r,
        }
    }

    /// Have the card expect frames from `mac`, if it doesn't yet.
    fn expect(&mut self, mac: Mac) -> io::Result<()> {
        if !self.expected.contains_key(&mac) {
            let free = |id: &u16| self.expected.values().all(|taken| taken != id);
            let id = (1..).find(free).expect("they're few");
            self.wifi.expect(index_of(ANCHOR)?, mac, id)?;
            self.expected.insert(mac, id);
        }
        Ok(())
    }

    fn act(&mut self, out: &mut Vec<Out>) -> io::Result<()> {
        let mut changed = false;
        for o in out.drain(..) {
            match o {
                // Old by the time there's room.
                Out::Advertise(f) => match self.transmit(&wire::with_radiotap(&f, ADVERT_RATE)) {
                    Err(e) if !would_block(&e) => return Err(e),
                    _ => {}
                },
                Out::Data(f, rate) => self.unsent.push_back(wire::with_radiotap(&f, rate)),
                Out::Expect(mac, answer) => {
                    if let Err(e) = self.expect(mac) {
                        eprintln!("the card can't expect many frames at once: {e}");
                        self.node.expects = false;
                        continue;
                    }
                    let _ = self.transmit(&wire::with_radiotap(&answer, ADVERT_RATE));
                }
                Out::Deliver(p) => {
                    let _ = netlink::write(self.tap.get_ref(), &p.ethernet());
                }
                Out::Up(mac) => {
                    self.links
                        .neighbour(self.index, link_local(mac), mac, true)?;
                    self.peers.insert(mac);
                    changed = true;
                }
                Out::Down(mac) => {
                    let _ = self
                        .links
                        .neighbour(self.index, link_local(mac), mac, false);
                    self.peers.remove(&mac);
                    if self.expected.remove(&mac).is_some() {
                        let _ = self.wifi.expect_no_more(index_of(ANCHOR)?, mac);
                    }
                    changed = true;
                }
            }
        }
        if changed {
            let all: Vec<_> = self.peers.iter().map(|m| link_local(*m)).collect();
            say(json!({ "peers": all }));
        }
        while let Some(f) = self.unsent.front() {
            match self.transmit(f) {
                Err(e) if would_block(&e) => break,
                Err(e) => return Err(e),
                Ok(()) => drop(self.unsent.pop_front()),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_have_frequencies() {
        for (c, f) in [(6, 2437), (36, 5180), (44, 5220), (149, 5745)] {
            assert_eq!(channel(f), c);
        }
        assert_eq!(channel(5975), 0);
    }
}
