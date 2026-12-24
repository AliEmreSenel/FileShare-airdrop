//! AWDL on the air: 802.11 frames, and what action frames say about the
//! node that sends them. Apple publishes none of this; see
//! docs/HOW.md.

use std::net::Ipv6Addr;

pub type Mac = [u8; 6];
/// A time unit in µs: what 802.11 counts in.
pub const TU: u64 = 1024;
/// A node says which channel it's on in each of these.
pub const SLOTS: usize = 16;
pub type Sequence = [u8; SLOTS];

const EVERYONE: Mac = [0xff; 6];
/// The network every AWDL frame belongs to.
const BSSID: Mac = [0x00, 0x25, 0x00, 0xff, 0x94, 0x73];
const APPLE: [u8; 3] = [0x00, 0x17, 0xf2];
const HEADER: usize = 24;
/// How frames of data begin: SNAP, then AWDL's own header, in which only
/// the sequence number changes.
const SNAP: [u8; 8] = [0xaa, 0xaa, 0x03, 0x00, 0x17, 0xf2, 0x08, 0x00];
const IPV6: [u8; 2] = [0x86, 0xdd];
const MAX_PACKETS: usize = 64;

pub fn multicast(mac: Mac) -> bool {
    mac[0] & 1 == 1
}

/// The address a node has on the link, which follows from its MAC address.
pub fn link_local(m: Mac) -> Ipv6Addr {
    let mut o = [0; 16];
    o[..2].copy_from_slice(&[0xfe, 0x80]);
    o[8..].copy_from_slice(&[m[0] ^ 2, m[1], m[2], 0xff, 0xfe, m[3], m[4], m[5]]);
    o.into()
}

/// Whom a node follows. Everyone on the link ends up with the clock of the
/// one with the highest metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Election {
    pub master: Mac,
    /// The node it takes the time from, on the way to the master.
    pub sync: Mac,
    /// Steps to the master.
    pub distance: u32,
    pub metric: u32,
    pub counter: u32,
}

/// The metric nodes start with. Apple's have more.
const METRIC: u32 = 60;

impl Election {
    pub fn own(addr: Mac) -> Self {
        Self {
            master: addr,
            sync: addr,
            distance: 0,
            metric: METRIC,
            counter: 0,
        }
    }
}

/// What an action frame says about its sender.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Advert {
    /// Of the kind that introduces its sender in full.
    pub full: bool,
    /// TU to its next slot, and its count of quarter slots.
    pub time: Option<(u16, u16)>,
    pub election: Option<Election>,
    pub sequence: Option<Sequence>,
    /// It said what version it speaks, and what it is.
    pub versioned: bool,
}

/// An Ethernet frame's worth of IPv6.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub to: Mac,
    pub from: Mac,
    pub ip: Vec<u8>,
}

impl Packet {
    pub fn from_ethernet(frame: &[u8]) -> Option<Self> {
        let (header, ip) = frame.split_at_checked(14)?;
        (header[12..] == IPV6).then(|| Self {
            to: mac(header, 0).unwrap(),
            from: mac(header, 6).unwrap(),
            ip: ip.to_vec(),
        })
    }

    pub fn ethernet(&self) -> Vec<u8> {
        [&self.to[..], &self.from, &IPV6, &self.ip].concat()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Heard {
    Advert(Mac, Advert),
    /// And in what order: the kind of data it is, whose frames are numbered.
    Data(Mac, Vec<Packet>, Option<(u8, u16)>),
    Many(Mac, Many),
}

/// Someone asks to send many frames at once, to be confirmed together (802.11's
/// ADDBA).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Many {
    token: u8,
    /// The kind of data.
    pub kind: u8,
    /// The number of the first frame.
    pub first: u16,
}

fn mac(b: &[u8], at: usize) -> Option<Mac> {
    b.get(at..at + 6)?.try_into().ok()
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Read an 802.11 frame. `None` for all that isn't AWDL, or is damaged.
pub fn parse(frame: &[u8]) -> Option<Heard> {
    let (header, body) = frame.split_at_checked(HEADER)?;
    let from = mac(header, 10)?;
    // Encrypted, or a fragment.
    if mac(header, 16)? != BSSID || header[1] & 0x44 != 0 || header[22] & 0xf != 0 {
        return None;
    }
    let seq = le16(header, 22)? >> 4;
    match header[0] {
        0xd0 if body.starts_with(&[3, 0]) => {
            let many = Many {
                token: *body.get(2)?,
                kind: (le16(body, 3)? >> 2 & 0xf) as u8,
                first: le16(body, 7)? >> 4,
            };
            Some(Heard::Many(from, many))
        }
        0xd0 => {
            let ours = body.first() == Some(&127)
                && body.get(1..4)? == APPLE
                && body.get(4..6)? == [8, 0x10];
            let full = match body.get(6)? {
                0 => false,
                3 => true,
                _ => return None,
            };
            ours.then_some(())?;
            Some(Heard::Advert(from, advert(full, body.get(16..)?)?))
        }
        // Neither to nor from an access point.
        0x08 | 0x88 if header[1] & 3 == 0 => {
            let to = mac(header, 4)?;
            if header[0] == 0x08 {
                let packets = packet(to, from, body)?.into_iter().collect();
                return Some(Heard::Data(from, packets, None));
            }
            let quality = le16(body, 0)?;
            let order = Some(((quality & 0xf) as u8, seq));
            let mut rest = &body[2..];
            if quality & 0x80 == 0 {
                let packets = packet(to, from, rest)?.into_iter().collect();
                return Some(Heard::Data(from, packets, order));
            }
            // Several packets in one frame, each padded to four bytes.
            let mut packets = Vec::new();
            for _ in 0..MAX_PACKETS {
                let len = usize::from(u16::from_be_bytes(rest.get(12..14)?.try_into().ok()?));
                let inner = rest.get(14..14 + len)?;
                packets.extend(packet(mac(rest, 0)?, mac(rest, 6)?, inner)?);
                match rest.get((14 + len).next_multiple_of(4)..) {
                    Some(more) if !more.is_empty() => rest = more,
                    _ => return Some(Heard::Data(from, packets, order)),
                }
            }
            None
        }
        _ => None,
    }
}

/// The packet in a frame's body; `Some(None)` when it isn't IPv6.
#[allow(clippy::option_option)]
fn packet(to: Mac, from: Mac, body: &[u8]) -> Option<Option<Packet>> {
    let (header, ip) = body.split_at_checked(16)?;
    // The vendor varies.
    if header[..3] != SNAP[..3] || header[6..8] != SNAP[6..] {
        return None;
    }
    let ip = ip.to_vec();
    Some((header[14..] == IPV6).then_some(Packet { to, from, ip }))
}

fn advert(full: bool, mut b: &[u8]) -> Option<Advert> {
    let mut a = Advert {
        full,
        ..Advert::default()
    };
    let mut v2 = false;
    while b.len() >= 3 {
        let len = usize::from(le16(b, 1)?);
        let (kind, v) = (b[0], b.get(3..3 + len)?);
        b = &b[3 + len..];
        match kind {
            4 => a.time = Some((le16(v, 1)?, le16(v, 29)?)),
            // Superseded by 24 where both are sent. Its sender's own clock
            // is all we can take the time from.
            5 if !v2 => {
                a.election = Some(Election {
                    master: mac(v, 5)?,
                    sync: mac(v, 5)?,
                    distance: u32::from(*v.get(3)?),
                    metric: le32(v, 11)?,
                    counter: 0,
                });
            }
            24 => {
                v2 = true;
                a.election = Some(Election {
                    master: mac(v, 0)?,
                    sync: mac(v, 6)?,
                    counter: le32(v, 12)?,
                    distance: le32(v, 16)?,
                    metric: le32(v, 20)?,
                });
            }
            18 => a.sequence = Some(sequence(v)?),
            21 => a.versioned = *v.first()? != 0 && *v.get(1)? != 0,
            _ => {}
        }
    }
    // iPhones pad some frames with a zero or two.
    b.iter().all(|&z| z == 0).then_some(a)
}

fn sequence(v: &[u8]) -> Option<Sequence> {
    // Sixteen slots, none repeated, four windows each.
    if *v.first()? != 15 || *v.get(2)? != 0 || *v.get(3)? != 3 {
        return None;
    }
    // Where the channel is in each entry, and its size.
    let (at, size) = match v.get(1)? {
        0 => (0, 1),
        1 => (1, 2),
        3 => (0, 2),
        _ => return None,
    };
    let slots = v.get(6..6 + SLOTS * size)?;
    Some(std::array::from_fn(|i| slots[i * size + at]))
}

/// What we say about ourselves.
pub struct Own<'a> {
    pub addr: Mac,
    pub name: &'a str,
    /// The channel we're on.
    pub channel: u8,
    pub time: (u16, u16),
    pub sequence: Sequence,
    pub election: Election,
    /// The fastest modulation others may use to send to us (MCS 0 to 7).
    pub fastest: u8,
}

fn header(kind: u8, to: Mac, from: Mac, seq: u16) -> Vec<u8> {
    let mut out = vec![kind, 0, 0, 0];
    out.extend([to, from, BSSID].concat());
    out.extend((seq << 4).to_le_bytes());
    out
}

pub fn advertise(own: &Own, full: bool, seq: u16, now: u64) -> Vec<u8> {
    let mut out = header(0xd0, EVERYONE, own.addr, seq);
    out.push(127);
    out.extend(APPLE);
    out.extend([8, 0x10, if full { 3 } else { 0 }, 0]);
    // When it was sent, and when it should have been.
    out.extend((now as u32).to_le_bytes());
    out.extend((now as u32).to_le_bytes());

    let mut put = |kind: u8, v: &[&[u8]]| {
        let v = v.concat();
        out.push(kind);
        out.extend((v.len() as u16).to_le_bytes());
        out.extend(v);
    };
    let e = &own.election;
    let (to_slot, count) = own.time;
    let mut slots = vec![15, 3, 0, 3, 0xff, 0xff];
    for c in own.sequence {
        // With the class of channels it's in: 2.4 or 5 GHz.
        slots.extend([
            c,
            if c == 0 {
                0
            } else if c <= 14 {
                0x51
            } else {
                0x80
            },
        ]);
    }
    let left = to_slot.saturating_sub(48).min(16).to_le_bytes();
    let count = count.to_le_bytes();
    let metric = e.metric.to_le_bytes();
    let own_metric = METRIC.to_le_bytes();
    put(
        4,
        &[
            &[own.channel],
            &to_slot.to_le_bytes(),
            &[own.channel, 0, 16, 0, 110, 0, 0x00, 0x18, 16, 0, 16, 0],
            &left,
            &[3, 3, 3, 3],
            &e.master,
            &[4, 0],
            &count,
            &count,
            &slots,
            &[0, 0],
        ],
    );
    let distance = e.distance.min(255) as u8;
    put(
        5,
        &[
            &[0, 0, 0, distance, 0],
            &e.master,
            &metric,
            &own_metric,
            &[0, 0],
        ],
    );
    put(18, &[&slots, &[0, 0, 0]]);
    put(
        24,
        &[
            &e.master,
            &e.sync,
            &e.counter.to_le_bytes(),
            &e.distance.to_le_bytes(),
            &metric,
            &own_metric,
            &[0; 12],
        ],
    );
    put(6, &[&[0; 9]]);
    // One antenna and 20 MHz: a visiting radio hears nothing wider. Then which
    // modulations may be used, a bit for each.
    let fast = 0xff >> (7 - own.fastest.min(7));
    put(7, &[&[0, 0, 0xac, 0x01, 0x1b, fast, 0, 0]]);
    if full {
        let name: String = own.name.chars().filter(char::is_ascii).take(63).collect();
        put(
            16,
            &[&[3, name.len() as u8], name.as_bytes(), &[0xc0, 0x0c]],
        );
    }
    let social = match own.channel {
        6 => 1,
        44 => 2,
        _ => 4,
    };
    put(
        12,
        &[&[0x24, 0x8f], b"X0\0", &[social, 0], &own.addr, &[0, 0]],
    );
    // Version 3.4, a Mac.
    put(21, &[&[0x34, 1]]);
    out
}

/// Yes to someone who asks to send many frames at once.
pub fn many(to: Mac, from: Mac, seq: u16, asked: Many) -> Vec<u8> {
    let mut out = header(0xd0, to, from, seq);
    out.extend([3, 1, asked.token, 0, 0]);
    // With several packets to a frame, confirmed right away, for good.
    let how = 3 | u16::from(asked.kind) << 2 | (crate::order::WINDOW as u16) << 6;
    out.extend(how.to_le_bytes());
    out.extend([0, 0]);
    out
}

/// And no longer.
pub fn no_more(to: Mac, from: Mac, seq: u16, kind: u8) -> Vec<u8> {
    let mut out = header(0xd0, to, from, seq);
    out.extend([3, 2]);
    out.extend((u16::from(kind) << 12).to_le_bytes());
    // Unspecified.
    out.extend([1, 0]);
    out
}

pub fn data(packet: &Packet, seq: u16, count: u16) -> Vec<u8> {
    let mut out = header(0x08, packet.to, packet.from, seq);
    out.extend(SNAP);
    out.extend([0x03, 0x04]);
    out.extend(count.to_le_bytes());
    out.extend([0, 0]);
    out.extend(IPV6);
    out.extend(&packet.ip);
    out
}

/// What monitor interfaces put before each frame they capture: the frame,
/// and how strong it was in dBm.
pub fn radiotap(b: &[u8]) -> Option<(&[u8], Option<i8>)> {
    let len = usize::from(le16(b, 2)?);
    let (head, mut frame) = b.split_at_checked(len)?;
    let present = le32(head, 4)?;
    let mut at = 4;
    while le32(head, at)? >> 31 == 1 {
        at += 4;
    }
    at += 4;
    let (mut flags, mut signal) = (0, None);
    // Timestamp, flags, rate, channel, hopping, signal: alignment and size.
    for (bit, (align, size)) in [(8, 8), (1, 1), (1, 1), (2, 4), (1, 2), (1, 1)]
        .iter()
        .enumerate()
    {
        if present >> bit & 1 == 1 {
            at = usize::next_multiple_of(at, *align);
            match bit {
                1 => flags = *head.get(at)?,
                5 => signal = Some(*head.get(at)? as i8),
                _ => {}
            }
            at += size;
        }
    }
    if flags & 0x40 != 0 {
        return None;
    }
    if flags & 0x10 != 0 {
        frame = frame.get(..frame.len().checked_sub(4)?)?;
    }
    Some((frame, signal))
}

/// What they want before each frame they send: its rate, in Mbit/s.
pub fn with_radiotap(frame: &[u8], rate: u8) -> Vec<u8> {
    let mut out = vec![0, 0, 9, 0, 4, 0, 0, 0, rate * 2];
    out.extend(frame);
    out
}

/// Anyone in range can send anything. Ideally that never stops the link: these
/// end, without a panic, for all bytes there are.
#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn no_capture_stops_the_link() {
        let b: [u8; 26] = kani::any();
        let len = kani::any_where(|n| *n <= b.len());
        if let Some((frame, _)) = radiotap(&b[..len]) {
            // What it leaves is the frame's own, without what's before it.
            assert!(frame.len() + 8 <= len);
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn no_sequence_stops_the_link() {
        let v: [u8; 40] = kani::any();
        let len = kani::any_where(|n| *n <= v.len());
        let _ = sequence(&v[..len]);
    }

    /// Several things said in one.
    #[kani::proof]
    #[kani::unwind(6)]
    fn no_short_advert_stops_the_link() {
        let b: [u8; 11] = kani::any();
        let len = kani::any_where(|n| *n <= b.len());
        let _ = advert(kani::any(), &b[..len]);
    }

    /// One of them, long enough for all we read of it. A test in `node` has the
    /// other lengths.
    #[kani::proof]
    #[kani::unwind(18)]
    fn nothing_said_stops_the_link() {
        let mut b: [u8; 3 + 38] = kani::any();
        (b[1], b[2]) = (38, 0);
        let _ = advert(kani::any(), &b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Mac = [2, 0, 0, 0, 0, 1];
    const B: Mac = [2, 0, 0, 0, 0, 2];

    #[test]
    fn frames_say_what_was_put_in_them() {
        let mut sequence = [0; SLOTS];
        (sequence[0], sequence[8]) = (44, 6);
        let election = Election {
            master: B,
            sync: B,
            distance: 1,
            metric: 525,
            counter: 7,
        };
        let own = Own {
            addr: A,
            name: "host",
            channel: 44,
            time: (17, 1234),
            sequence,
            election,
            fastest: 7,
        };
        let frame = advertise(&own, true, 5, 99);
        let said = Advert {
            full: true,
            time: Some((17, 1234)),
            election: Some(election),
            sequence: Some(sequence),
            versioned: true,
        };
        assert_eq!(parse(&frame), Some(Heard::Advert(A, said)));
        let padded = [&frame[..], &[0, 0]].concat();
        assert!(parse(&padded).is_some());
        for cut in 0..frame.len() {
            let _ = parse(&frame[..cut]);
        }

        let packet = Packet {
            to: B,
            from: A,
            ip: vec![0x60, 1, 2],
        };
        let sent = data(&packet, 1, 2);
        assert_eq!(
            parse(&sent),
            Some(Heard::Data(A, vec![packet.clone()], None))
        );
        assert_eq!(
            Packet::from_ethernet(&packet.ethernet()),
            Some(packet.clone())
        );

        // Two packets in one frame.
        let one = [
            &B[..],
            &A,
            &19u16.to_be_bytes(),
            &sent[HEADER..],
            &[0, 0, 0],
        ]
        .concat();
        let two = [&sent[..HEADER], &[0x80, 0], &one, &one[..one.len() - 3]].concat();
        let two = [&[0x88], &two[1..]].concat();
        assert_eq!(
            parse(&two),
            Some(Heard::Data(A, vec![packet.clone(), packet], Some((0, 1))))
        );
    }

    #[test]
    fn radiotap_is_taken_off() {
        // Flags with a checksum at the end, channel, signal.
        let head = [0, 0, 14, 0, 0x2a, 0, 0, 0, 0x10, 0, 0x64, 0x14, 0, 0];
        let mut b = head.to_vec();
        b[2] = 15;
        b.push(-40i8 as u8);
        b.extend([1, 2, 3, 9, 9, 9, 9]);
        assert_eq!(radiotap(&b), Some((&[1, 2, 3][..], Some(-40))));
        assert_eq!(
            radiotap(&with_radiotap(&[1, 2], 12)),
            Some((&[1, 2][..], None))
        );
        assert_eq!(radiotap(&b[..9]), None);
    }

    #[test]
    fn addresses_follow_from_macs() {
        let ip = link_local([0x86, 0x08, 0x04, 0x8a, 0x2b, 0xf4]);
        assert_eq!(ip.to_string(), "fe80::8408:4ff:fe8a:2bf4");
    }
}
