//! Netlink, as much of it as this needs: requests and their answers, for
//! interfaces, addresses and nl80211 (Wi-Fi).

use crate::wire::Mac;
use std::{
    io,
    net::Ipv6Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

const ACK: u16 = 0x5;
const DUMP: u16 = 0x301;
const CREATE: u16 = 0x500;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const HEAD: usize = 16;

pub fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

pub fn socket(family: i32, kind: i32, protocol: i32) -> io::Result<OwnedFd> {
    // SAFETY: no pointers; the descriptor is checked, and ours alone.
    unsafe {
        let fd = check(libc::socket(family, kind | libc::SOCK_CLOEXEC, protocol))?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

pub fn read(fd: &impl AsRawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: the buffer is as long as it says.
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

pub fn write(fd: &impl AsRawFd, buf: &[u8]) -> io::Result<()> {
    // SAFETY: the buffer is as long as it says.
    let n = unsafe { libc::write(fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether interface `name` is up, with `mac` for its address.
pub fn is_up_as(socket: &impl AsRawFd, name: &str, mac: Mac) -> io::Result<bool> {
    // A struct ifreq: its name, then the flags, or a sockaddr.
    let mut ask = [0u8; 40];
    ask[..name.len().min(15)].copy_from_slice(&name.as_bytes()[..name.len().min(15)]);
    let mut get = |what: libc::Ioctl| -> io::Result<[u8; 8]> {
        // SAFETY: the kernel reads and writes one ifreq, which this is.
        check(unsafe { libc::ioctl(socket.as_raw_fd(), what, ask.as_mut_ptr()) })?;
        Ok(ask[16..24].try_into().expect("eight bytes"))
    };
    let flags = get(libc::SIOCGIFFLAGS as _)?;
    let up = u16::from_ne_bytes([flags[0], flags[1]]) & libc::IFF_UP as u16 != 0;
    Ok(up && get(libc::SIOCGIFHWADDR as _)?[2..] == mac)
}

/// Attributes, being written.
#[derive(Default)]
pub struct Attrs(Vec<u8>);

impl Attrs {
    pub fn with(mut self, kind: u16, value: &[u8]) -> Self {
        self.0.extend((4 + value.len() as u16).to_ne_bytes());
        self.0.extend(kind.to_ne_bytes());
        self.0.extend(value);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        self
    }
    pub fn num(self, kind: u16, value: u32) -> Self {
        self.with(kind, &value.to_ne_bytes())
    }
}

/// And read.
pub fn attrs(mut b: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let len = usize::from(u16::from_ne_bytes(b.get(..2)?.try_into().ok()?));
        let kind = u16::from_ne_bytes(b.get(2..4)?.try_into().ok()?) & 0x3fff;
        let value = b.get(4..len)?;
        b = b.get(len.next_multiple_of(4)..).unwrap_or(&[]);
        Some((kind, value))
    })
}

pub fn attr(b: &[u8], kind: u16) -> Option<&[u8]> {
    attrs(b).find(|(k, _)| *k == kind).map(|(_, v)| v)
}

pub fn num(b: &[u8], kind: u16) -> Option<u32> {
    Some(u32::from_ne_bytes(
        attr(b, kind)?.get(..4)?.try_into().ok()?,
    ))
}

pub struct Netlink {
    fd: OwnedFd,
    seq: u32,
}

impl Netlink {
    pub fn new(protocol: i32) -> io::Result<Self> {
        let fd = socket(libc::AF_NETLINK, libc::SOCK_RAW, protocol)?;
        let wait = libc::timeval {
            tv_sec: 5,
            tv_usec: 0,
        };
        // SAFETY: the option is a timeval, which lives through the call.
        check(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const wait).cast(),
                size_of::<libc::timeval>() as u32,
            )
        })?;
        Ok(Self { fd, seq: 0 })
    }

    /// Send a request; the messages it's answered with.
    fn ask(
        &mut self,
        kind: u16,
        flags: u16,
        head: &[u8],
        attrs: Attrs,
    ) -> io::Result<Vec<Vec<u8>>> {
        self.seq += 1;
        let len = HEAD + head.len() + attrs.0.len();
        let mut m = (len as u32).to_ne_bytes().to_vec();
        m.extend(kind.to_ne_bytes());
        m.extend(flags.to_ne_bytes());
        m.extend(self.seq.to_ne_bytes());
        m.extend([0; 4]);
        m.extend(head);
        m.extend(attrs.0);
        write(&self.fd, &m)?;
        let mut out = Vec::new();
        let mut buf = vec![0; 64 << 10];
        loop {
            let n = read(&self.fd, &mut buf)?;
            for (kind, seq, body) in messages(&buf[..n]) {
                match kind {
                    _ if seq != self.seq => {}
                    NLMSG_ERROR => {
                        let e = body.get(..4).map_or(-libc::EIO, |b| {
                            i32::from_ne_bytes(b.try_into().expect("four bytes"))
                        });
                        return if e == 0 {
                            Ok(out)
                        } else {
                            Err(io::Error::from_raw_os_error(-e))
                        };
                    }
                    NLMSG_DONE => return Ok(out),
                    _ => out.push(body.to_vec()),
                }
            }
        }
    }
}

fn messages(mut b: &[u8]) -> impl Iterator<Item = (u16, u32, &[u8])> {
    std::iter::from_fn(move || {
        let len = u32::from_ne_bytes(b.get(..4)?.try_into().ok()?) as usize;
        let kind = u16::from_ne_bytes(b.get(4..6)?.try_into().ok()?);
        let seq = u32::from_ne_bytes(b.get(8..12)?.try_into().ok()?);
        let body = b.get(HEAD..len)?;
        b = b.get(len.next_multiple_of(4)..).unwrap_or(&[]);
        Some((kind, seq, body))
    })
}

// ---- interfaces ----------------------------------------------------------------

/// Interfaces and their addresses.
pub struct Links(Netlink);

impl Links {
    pub fn new() -> io::Result<Self> {
        Ok(Self(Netlink::new(libc::NETLINK_ROUTE)?))
    }

    pub fn set_up(&mut self, index: u32, mac: Mac, mtu: Option<u32>) -> io::Result<()> {
        let mut attrs = Attrs::default().with(libc::IFLA_ADDRESS, &mac);
        if let Some(mtu) = mtu {
            attrs = attrs.num(libc::IFLA_MTU, mtu);
        }
        let head = |flags: i32| {
            let mut h = vec![0; 4];
            h.extend(index.to_ne_bytes());
            h.extend(flags.to_ne_bytes());
            h.extend(libc::IFF_UP.to_ne_bytes());
            h
        };
        self.0.ask(libc::RTM_NEWLINK, ACK, &head(0), attrs)?;
        let up = head(libc::IFF_UP);
        self.0.ask(libc::RTM_NEWLINK, ACK, &up, Attrs::default())?;
        Ok(())
    }

    pub fn add_address(&mut self, index: u32, ip: Ipv6Addr) -> io::Result<()> {
        // A /64 on this link, with nobody asked whether it's taken.
        let mut head = vec![libc::AF_INET6 as u8, 64, 0, libc::RT_SCOPE_LINK];
        head.extend(index.to_ne_bytes());
        let attrs = Attrs::default()
            .with(libc::IFA_ADDRESS, &ip.octets())
            .num(libc::IFA_FLAGS, libc::IFA_F_NODAD);
        self.0.ask(libc::RTM_NEWADDR, CREATE | ACK, &head, attrs)?;
        Ok(())
    }

    /// Say where `ip` is, as nobody on the link answers that question.
    pub fn neighbour(&mut self, index: u32, ip: Ipv6Addr, mac: Mac, there: bool) -> io::Result<()> {
        let mut head = vec![libc::AF_INET6 as u8, 0, 0, 0];
        head.extend(index.to_ne_bytes());
        head.extend(libc::NUD_PERMANENT.to_ne_bytes());
        head.extend([0, 0]);
        let attrs = Attrs::default()
            .with(libc::NDA_DST, &ip.octets())
            .with(libc::NDA_LLADDR, &mac);
        let (kind, flags) = if there {
            (libc::RTM_NEWNEIGH, CREATE | ACK)
        } else {
            (libc::RTM_DELNEIGH, ACK)
        };
        self.0.ask(kind, flags, &head, attrs)?;
        Ok(())
    }
}

// ---- Wi-Fi -----------------------------------------------------------------------

// From linux/nl80211.h and linux/genetlink.h.
const CTRL: u16 = 0x10;
const CTRL_GET_FAMILY: u8 = 3;
const CTRL_FAMILY_ID: u16 = 1;
const CTRL_FAMILY_NAME: u16 = 2;
const CTRL_GROUPS: u16 = 7;
const CTRL_GROUP_NAME: u16 = 1;
const CTRL_GROUP_ID: u16 = 2;
const GET_WIPHY: u8 = 1;
const SET_WIPHY: u8 = 2;
const GET_INTERFACE: u8 = 5;
const NEW_INTERFACE: u8 = 7;
const START_AP: u8 = 15;
const STOP_AP: u8 = 16;
const NEW_STATION: u8 = 19;
const DEL_STATION: u8 = 20;
const TRIGGER_SCAN: u8 = 33;
const NEW_SCAN_RESULTS: u8 = 34;
const SCAN_ABORTED: u8 = 35;
const REMAIN_ON_CHANNEL: u8 = 55;
const ABORT_SCAN: u8 = 114;
const CANCEL_REMAIN_ON_CHANNEL: u8 = 56;
const WIPHY: u16 = 1;
const IFINDEX: u16 = 3;
const IFNAME: u16 = 4;
const IFTYPE: u16 = 5;
const MAC: u16 = 6;
const BEACON_INTERVAL: u16 = 12;
const DTIM_PERIOD: u16 = 13;
const BEACON_HEAD: u16 = 14;
const STATION_ID: u16 = 16;
const LISTEN_INTERVAL: u16 = 18;
const STATION_RATES: u16 = 19;
const STATION_FLAGS: u16 = 67;
const BANDS: u16 = 22;
const FREQ: u16 = 38;
const SCAN_FREQS: u16 = 44;
const SCAN_SSIDS: u16 = 45;
const SSID: u16 = 52;
const RTS_THRESHOLD: u16 = 64;
const DURATION: u16 = 87;
const HIDDEN_SSID: u16 = 126;
const SPLIT_DUMP: u16 = 174;
const SOCKET_OWNER: u16 = 204;
const BAND_FREQS: u16 = 1;
const FREQ_MHZ: u16 = 1;
const FREQ_DISABLED: u16 = 2;
const FREQ_LISTEN_ONLY: u16 = 3;
const FREQ_RADAR: u16 = 5;
const STATION: u32 = 2;
const ACCESS_POINT: u32 = 3;
const MONITOR: u32 = 6;

/// 6 to 54 Mbit/s, in units of 500 kbit/s.
const RATES: [u8; 8] = [0x0c, 0x12, 0x18, 0x24, 0x30, 0x48, 0x60, 0x6c];

/// The computer's Wi-Fi connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Station {
    pub index: u32,
    pub name: String,
    pub mac: Mac,
    pub phy: u32,
    /// In MHz, while connected.
    pub freq: Option<u32>,
}

pub struct Wifi {
    link: Netlink,
    family: u16,
    /// Where visits to other channels are announced.
    visits: u32,
    /// Where it's said that someone looks for networks.
    scans: u32,
}

impl Wifi {
    pub fn new() -> io::Result<Self> {
        let mut link = Netlink::new(libc::NETLINK_GENERIC)?;
        let name = Attrs::default().with(CTRL_FAMILY_NAME, b"nl80211\0");
        let about = link.ask(CTRL, ACK, &[CTRL_GET_FAMILY, 1, 0, 0], name)?;
        let about = about.first().and_then(|m| m.get(4..)).unwrap_or(&[]);
        let id = attr(about, CTRL_FAMILY_ID).and_then(|v| v.try_into().ok());
        let groups = attr(about, CTRL_GROUPS).unwrap_or(&[]);
        let group = |name: &[u8]| {
            let mut all = attrs(groups).map(|(_, g)| g);
            let group = all.find(|g| attr(g, CTRL_GROUP_NAME) == Some(name))?;
            num(group, CTRL_GROUP_ID)
        };
        let (Some(id), Some(visits), Some(scans)) = (id, group(b"mlme\0"), group(b"scan\0")) else {
            return Err(io::Error::other("this kernel has no Wi-Fi"));
        };
        let family = u16::from_ne_bytes(id);
        Ok(Self {
            link,
            family,
            visits,
            scans,
        })
    }

    fn ask(&mut self, command: u8, flags: u16, attrs: Attrs) -> io::Result<Vec<Vec<u8>>> {
        let answers = self
            .link
            .ask(self.family, flags, &[command, 0, 0, 0], attrs)?;
        let bodies = answers.into_iter().filter(|m| m.len() >= 4);
        Ok(bodies.map(|m| m[4..].to_vec()).collect())
    }

    /// The Wi-Fi interface in use, or one that could be.
    pub fn station(&mut self) -> io::Result<Option<Station>> {
        let all = self.ask(GET_INTERFACE, DUMP, Attrs::default())?;
        let stations = all.iter().filter(|m| num(m, IFTYPE) == Some(STATION));
        let read = stations.filter_map(|m| {
            let name = attr(m, IFNAME)?.strip_suffix(&[0])?;
            Some(Station {
                index: num(m, IFINDEX)?,
                name: String::from_utf8_lossy(name).into_owned(),
                mac: attr(m, MAC)?.try_into().ok()?,
                phy: num(m, WIPHY)?,
                freq: num(m, FREQ),
            })
        });
        Ok(read.max_by_key(|s| s.freq.is_some()))
    }

    /// Whether the card may send there without being asked to.
    pub fn may_send(&mut self, phy: u32, freq: u32) -> io::Result<bool> {
        let ask = Attrs::default().num(WIPHY, phy).with(SPLIT_DUMP, &[]);
        let parts = self.ask(GET_WIPHY, DUMP, ask)?;
        let parts = parts.iter().filter(|m| num(m, WIPHY) == Some(phy));
        let bands = parts.filter_map(|m| attr(m, BANDS)).flat_map(attrs);
        let freqs = bands
            .filter_map(|(_, b)| attr(b, BAND_FREQS))
            .flat_map(attrs);
        let mut here = freqs.filter(|(_, f)| num(f, FREQ_MHZ) == Some(freq));
        let bars = [FREQ_DISABLED, FREQ_LISTEN_ONLY, FREQ_RADAR];
        Ok(here.any(|(_, f)| bars.iter().all(|&b| attr(f, b).is_none())))
    }

    /// The size from which frames wait for the channel to be cleared for them
    /// (RTS/CTS). The largest number: none, or what the driver likes.
    pub fn rts(&mut self, phy: u32) -> io::Result<Option<u32>> {
        let ask = Attrs::default().num(WIPHY, phy).with(SPLIT_DUMP, &[]);
        let parts = self.ask(GET_WIPHY, DUMP, ask)?;
        let mut parts = parts.iter().filter(|m| num(m, WIPHY) == Some(phy));
        Ok(parts.find_map(|m| num(m, RTS_THRESHOLD)))
    }

    pub fn set_rts(&mut self, phy: u32, size: u32) -> io::Result<()> {
        let ask = Attrs::default().num(WIPHY, phy).num(RTS_THRESHOLD, size);
        self.ask(SET_WIPHY, ACK, ask).map(drop)
    }

    /// Add an interface to the card; its number and address. It lasts as long
    /// as this connection, however the program ends.
    fn add(&mut self, phy: u32, name: &str, kind: u32, mac: Option<Mac>) -> io::Result<(u32, Mac)> {
        let ask = match mac {
            Some(mac) => Attrs::default().with(MAC, &mac),
            None => Attrs::default(),
        };
        let ask = ask
            .num(WIPHY, phy)
            .with(IFNAME, format!("{name}\0").as_bytes())
            .num(IFTYPE, kind)
            .with(SOCKET_OWNER, &[]);
        let made = self.ask(NEW_INTERFACE, ACK, ask)?;
        let read = |m: &Vec<u8>| Some((num(m, IFINDEX)?, attr(m, MAC)?.try_into().ok()?));
        let made = made.iter().find_map(read);
        made.ok_or_else(|| io::Error::other("the new interface has no number"))
    }

    /// One that hears and sends raw frames, beside others.
    pub fn add_monitor(&mut self, phy: u32, name: &str) -> io::Result<u32> {
        Ok(self.add(phy, name, MONITOR, None)?.0)
    }

    /// One that can keep the card on a channel. Its address is made up: with
    /// the station's, frames could go out as the station's, on no channel.
    pub fn add_anchor(&mut self, phy: u32, name: &str) -> io::Result<(u32, Mac)> {
        let mut mac = [0; 6];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut mac)?;
        mac[0] = mac[0] & 0xfc | 2;
        self.add(phy, name, ACCESS_POINT, Some(mac))
    }

    /// Look for networks on one channel, by listening.
    pub fn look(&mut self, station: u32, freq: u32) -> io::Result<()> {
        let ask = Attrs::default()
            .num(IFINDEX, station)
            .with(SCAN_FREQS, &Attrs::default().num(0, freq).0);
        self.ask(TRIGGER_SCAN, ACK, ask).map(drop)
    }

    /// End someone's look for networks early.
    pub fn stop_looking(&mut self, station: u32) -> io::Result<()> {
        let ask = Attrs::default().num(IFINDEX, station);
        self.ask(ABORT_SCAN, ACK, ask).map(drop)
    }

    /// Keep the card on a channel, as an access point of no network that
    /// anyone would list or could join.
    pub fn anchor(&mut self, index: u32, mac: Mac, freq: u32) -> io::Result<()> {
        // To everyone, from us, at no time yet, once in 1000 TU, nothing.
        let mut beacon = vec![0x80, 0, 0, 0];
        beacon.extend([0xff; 6]);
        beacon.extend([mac, mac].concat());
        beacon.extend([0; 2 + 8]);
        beacon.extend(1000u16.to_le_bytes());
        beacon.extend([0; 2]);
        // No name, and 6 to 54 Mbit/s.
        beacon.extend([0, 0]);
        beacon.extend([1, 8, 0x8c, 0x12, 0x98, 0x24, 0xb0, 0x48, 0x60, 0x6c]);
        let ask = Attrs::default()
            .num(IFINDEX, index)
            .num(FREQ, freq)
            .num(BEACON_INTERVAL, 1000)
            .num(DTIM_PERIOD, 1)
            .num(HIDDEN_SSID, 1)
            .with(SSID, b"FileShare")
            .with(BEACON_HEAD, &beacon);
        self.ask(START_AP, ACK, ask).map(drop)
    }

    /// Make the card expect frames from `mac`, as from someone connected to
    /// that access point. Its gain is set by how strong they are then, and it
    /// confirms many at once. `id` is a number of its own, from 1 on.
    pub fn expect(&mut self, index: u32, mac: Mac, id: u16) -> io::Result<()> {
        // Authorised, with kinds of data, authenticated, associated.
        let flags: u32 = 1 << 1 | 1 << 3 | 1 << 5 | 1 << 7;
        let ask = Attrs::default()
            .num(IFINDEX, index)
            .with(MAC, &mac)
            .with(STATION_ID, &id.to_ne_bytes())
            .with(LISTEN_INTERVAL, &1u16.to_ne_bytes())
            .with(STATION_RATES, &RATES)
            .with(
                STATION_FLAGS,
                &[flags.to_ne_bytes(), flags.to_ne_bytes()].concat(),
            );
        self.ask(NEW_STATION, ACK, ask).map(drop)
    }

    pub fn expect_no_more(&mut self, index: u32, mac: Mac) -> io::Result<()> {
        let ask = Attrs::default().num(IFINDEX, index).with(MAC, &mac);
        self.ask(DEL_STATION, ACK, ask).map(drop)
    }

    pub fn release(&mut self, index: u32) -> io::Result<()> {
        let ask = Attrs::default().num(IFINDEX, index);
        self.ask(STOP_AP, ACK, ask).map(drop)
    }

    /// Visit a channel. The card keeps its connection, and the access point
    /// holds what comes in meanwhile.
    pub fn visit(&mut self, station: u32, freq: u32, millis: u32) -> io::Result<()> {
        let ask = Attrs::default()
            .num(IFINDEX, station)
            .num(FREQ, freq)
            .num(DURATION, millis);
        self.ask(REMAIN_ON_CHANNEL, ACK, ask).map(drop)
    }

    /// A socket that hears when visits begin and end, or when someone starts
    /// and stops looking for networks.
    pub fn events(&self, scans: bool) -> io::Result<OwnedFd> {
        let group = if scans { self.scans } else { self.visits };
        let kind = libc::SOCK_RAW | libc::SOCK_NONBLOCK;
        let fd = socket(libc::AF_NETLINK, kind, libc::NETLINK_GENERIC)?;
        // Without an address of its own it's passed over.
        // SAFETY: all zeros is a valid sockaddr_nl, which asks for any.
        check(unsafe {
            let mut any: libc::sockaddr_nl = std::mem::zeroed();
            any.nl_family = libc::AF_NETLINK as u16;
            let len = size_of::<libc::sockaddr_nl>() as u32;
            libc::bind(fd.as_raw_fd(), (&raw const any).cast(), len)
        })?;
        // SAFETY: the option is a u32, which lives through the call.
        check(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_NETLINK,
                libc::NETLINK_ADD_MEMBERSHIP,
                (&raw const group).cast(),
                4,
            )
        })?;
        Ok(fd)
    }
}

/// What that socket said about `station`: the frequency it's visiting now,
/// or that it's back.
pub fn visiting(b: &[u8], station: u32) -> Option<Option<u32>> {
    let about = messages(b).filter_map(|(_, _, m)| {
        let (head, m) = m.split_at_checked(4)?;
        match head[0] {
            _ if num(m, IFINDEX) != Some(station) => None,
            REMAIN_ON_CHANNEL => Some(num(m, FREQ)),
            CANCEL_REMAIN_ON_CHANNEL => Some(None),
            _ => None,
        }
    });
    about.last()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    /// Someone looks for networks: for one by its name, as to join it, or just
    /// for what there is.
    Begun {
        named: bool,
    },
    Over,
}

/// What it said about looking for networks with card `phy`.
pub fn scanning(b: &[u8], phy: u32) -> Option<Scan> {
    let about = messages(b).filter_map(|(_, _, m)| {
        let (head, m) = m.split_at_checked(4)?;
        match head[0] {
            _ if num(m, WIPHY) != Some(phy) => None,
            TRIGGER_SCAN => {
                let names = attr(m, SCAN_SSIDS).unwrap_or(&[]);
                let named = attrs(names).any(|(_, name)| !name.is_empty());
                Some(Scan::Begun { named })
            }
            NEW_SCAN_RESULTS | SCAN_ABORTED => Some(Scan::Over),
            _ => None,
        }
    });
    about.last()
}
