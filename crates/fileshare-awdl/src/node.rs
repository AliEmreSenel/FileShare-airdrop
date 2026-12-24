//! One node on the link: whom it follows, and when it may talk to whom. It's
//! told the time and what the radio hears, and touches neither.
//!
//! Time is cut into slots of 64 TU (65.5 ms), and every node announces the
//! channel it's on in each of sixteen. An iPhone gives AWDL three or four
//! of them until there's something to transfer.
//!
//! The radio belongs to the computer's Wi-Fi connection. Others are met in
//! the slots they spend on its channel: AWDL's own are 6, 44 and 149, and a
//! device adds its own network's. To meet the others too, the radio visits one
//! of AWDL's own, if it can, never for two slots in a row. Without a
//! connection it's on one of them all the time.

use crate::order::Order;
use crate::pace::Pace;
use crate::wire::{self, Advert, Election, Heard, Mac, Own, Packet, Sequence, SLOTS, TU};
use std::collections::{BTreeMap, VecDeque};

/// AWDL's own channels: each node is on all of them now and then.
pub const SOCIAL: [u8; 3] = [44, 6, 149];
/// The slot in which even those with nothing to do are on each of them.
const RESTING: [usize; 3] = [10, 8, 2];
const SLOT: u64 = 64 * TU;
/// How far data stays from where a slot begins and ends.
const GUARD: u64 = 3 * TU;
/// How long the radio is at home at least between two visits. By the clock we
/// follow it's a slot, but that is someone else's, who may set it any time.
const HOME: u64 = 48 * TU;
const ADVERT_EVERY: u64 = 110 * TU;
const SECOND: u64 = 1_000_000;
/// A busy iPhone can miss several slots.
const SILENT: u64 = 5 * SECOND;
/// Looking takes one slot in so many.
const SEARCH_ONE_IN: u64 = 4;
/// Packets that couldn't go for this long never do.
const STALE: u64 = 2 * SECOND;
/// Weaker than this is too far away for AirDrop (dBm).
const FAINT: i8 = -75;
/// Mbit/s for data, and from this near on (dBm).
const DATA_RATE: u8 = 24;
const CLOSE: i8 = -55;
const CLOSE_RATE: u8 = 54;
const MAX_PEERS: usize = 256;
const QUEUE: usize = 128;
const FAR: u32 = 10;
/// In the second byte of a frame: it was sent before, in vain.
const RETRY: u8 = 0x08;

#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    /// Broadcast what we say about ourselves.
    Advertise(Vec<u8>),
    /// At so many Mbit/s.
    Data(Vec<u8>, u8),
    /// Have the card confirm what this one sends, many frames at once, and
    /// then say so.
    Expect(Mac, Vec<u8>),
    /// For the computer.
    Deliver(Packet),
    /// Somebody can be reached, or no longer.
    Up(Mac),
    Down(Mac),
}

struct Peer {
    heard: u64,
    /// So close that a faster rate arrives as well.
    close: bool,
    /// Its clock: when a slot began, and which.
    clock: (i64, u16),
    election: Election,
    sequence: Sequence,
    full: bool,
    versioned: bool,
    /// The kinds of data it sends many frames of at once.
    orders: BTreeMap<u8, Order>,
}

impl Peer {
    /// It has introduced itself. Until then it doesn't count.
    fn known(&self) -> bool {
        self.full && self.versioned
    }
}

/// Leaves the computer's Wi-Fi its time. The slots do that too, but by a clock
/// that others have us follow, and they may say anything.
#[derive(Default)]
struct Visits {
    /// When the last one ends.
    until: u64,
}

impl Visits {
    /// Whether the radio may be away from `t` to `until`.
    fn may(&mut self, t: u64, until: u64) -> bool {
        if until <= self.until {
            // Still the same one.
            return true;
        }
        let may = t >= self.until + HOME && until - t <= SLOT;
        if may {
            self.until = until;
        }
        may
    }
}

pub struct Node {
    addr: Mac,
    name: String,
    /// The channel of the computer's Wi-Fi connection, or ours without any.
    home: u8,
    /// The one other channel the radio visits.
    away: Option<u8>,
    /// Where the radio is; 0 when it's elsewhere.
    pub here: u8,
    /// Whether the card can be told whom to expect frames from, and confirms
    /// many at once then.
    pub expects: bool,
    /// When the slot of quarter `count` began.
    began: i64,
    count: u16,
    election: Election,
    /// The channel we're on in each slot, while following someone.
    slots: Option<Sequence>,
    visits: Visits,
    peers: BTreeMap<Mac, Peer>,
    waiting: VecDeque<(u64, Packet)>,
    /// From those who haven't introduced themselves: an answer couldn't
    /// reach them yet.
    early: VecDeque<(u64, Packet)>,
    /// How fast others may send.
    pub pace: Pace,
    seq: u16,
    data_count: u16,
    next_advert: u64,
    next_full: u64,
    next_second: u64,
}

impl Node {
    pub fn new(addr: Mac, name: &str, home: u8, away: Option<u8>, now: u64) -> Self {
        Self {
            addr,
            name: name.into(),
            home,
            away,
            here: home,
            expects: false,
            began: now as i64,
            count: 0,
            election: Election::own(addr),
            slots: None,
            visits: Visits::default(),
            peers: BTreeMap::new(),
            waiting: VecDeque::new(),
            early: VecDeque::new(),
            pace: Pace::new(None),
            seq: 0,
            data_count: 0,
            next_advert: now,
            next_full: now,
            next_second: now + SECOND,
        }
    }

    // ---- time ---------------------------------------------------------------

    fn since(&self, t: u64) -> u64 {
        (t as i64 - self.began).max(0) as u64
    }

    /// Slots counted so far, by the clock we follow.
    fn slot(&self, t: u64) -> u64 {
        u64::from(self.count / 4) + self.since(t) / SLOT
    }

    /// Until the next slot.
    fn left(&self, t: u64) -> u64 {
        SLOT - self.since(t) % SLOT
    }

    // ---- channels -----------------------------------------------------------

    /// The channel to be on in slot `slot`: home, but for visits.
    fn channel(&self, slot: u64) -> u8 {
        if let Some(slots) = self.slots {
            return slots[slot as usize % SLOTS];
        }
        // A different one of the sixteen each time round.
        let turn = slot + slot / SLOTS as u64;
        let looking = self.away.filter(|_| turn.is_multiple_of(SEARCH_ONE_IN));
        looking.unwrap_or(self.home)
    }

    /// The channel the radio has to visit at `t`, if any, and when that
    /// slot ends.
    pub fn visit(&mut self, t: u64) -> (Option<u8>, u64) {
        let (c, until) = (self.channel(self.slot(t)), t + self.left(t));
        let away = c != self.home && self.visits.may(t, until);
        (away.then_some(c), until)
    }

    /// Where we'll be, to meet one who is there. First the slot they keep when
    /// they fall silent, or we'd lose them then.
    fn meet(&self, theirs: Sequence) -> Sequence {
        let mut ours = [self.home; SLOTS];
        let social = SOCIAL.iter().position(|c| self.away == Some(*c));
        let first = social.map_or(0, |i| RESTING[i]);
        for i in (first..first + SLOTS).map(|i| i % SLOTS) {
            let beside = [ours[(i + SLOTS - 1) % SLOTS], ours[(i + 1) % SLOTS]];
            if self.away == Some(theirs[i]) && !beside.contains(&theirs[i]) {
                ours[i] = theirs[i];
            }
        }
        ours
    }

    // ---- in -----------------------------------------------------------------

    /// The radio heard an 802.11 frame.
    pub fn heard(&mut self, now: u64, signal: Option<i8>, frame: &[u8], out: &mut Vec<Out>) {
        match wire::parse(frame) {
            Some(Heard::Advert(from, a)) if from != self.addr && !wire::multicast(from) => {
                if signal.is_none_or(|s| s >= FAINT) {
                    self.introduced(now, signal, from, a, out);
                }
            }
            Some(Heard::Data(from, mut packets, order)) if from != self.addr => {
                let us = self.addr;
                let to_us = frame[4..10] == us;
                if to_us {
                    self.pace.heard(frame[1] & RETRY != 0);
                }
                // From themselves, and for us.
                packets.retain(|p| p.from == from && (p.to == us || wire::multicast(p.to)));
                let mut peer = self.peers.get_mut(&from);
                if let Some(p) = &mut peer {
                    p.heard = now;
                }
                let mut deliver = |p| out.push(Out::Deliver(p));
                match peer.filter(|p| p.known()) {
                    Some(peer) => {
                        let order = order.filter(|_| to_us);
                        let order = order.and_then(|(k, n)| Some((peer.orders.get_mut(&k)?, n)));
                        match order {
                            Some((order, n)) => order.take(now, n, packets, &mut deliver),
                            None => packets.into_iter().for_each(deliver),
                        }
                    }
                    None => {
                        let room = QUEUE - self.early.len();
                        let packets = packets.into_iter().take(room);
                        self.early.extend(packets.map(|p| (now, p)));
                    }
                }
            }
            Some(Heard::Many(from, asked)) if self.expects && frame[4..10] == self.addr => {
                let seq = self.seq();
                if let Some(peer) = self.peers.get_mut(&from).filter(|p| p.known()) {
                    if let Some(old) = peer.orders.insert(asked.kind, Order::new(asked.first)) {
                        old.end(&mut |p| out.push(Out::Deliver(p)));
                    }
                    out.push(Out::Expect(from, wire::many(from, self.addr, seq, asked)));
                }
            }
            _ => {}
        }
    }

    fn introduced(
        &mut self,
        now: u64,
        signal: Option<i8>,
        from: Mac,
        a: Advert,
        out: &mut Vec<Out>,
    ) {
        if self.peers.len() >= MAX_PEERS && !self.peers.contains_key(&from) {
            // Made-up peers can't keep a real one out.
            let oldest = self.peers.iter().min_by_key(|(_, p)| p.heard);
            let oldest = *oldest.expect("there are many").0;
            self.forget(oldest, out);
        }
        let peer = self.peers.entry(from).or_insert_with(|| Peer {
            heard: now,
            close: false,
            clock: (now as i64, 0),
            election: Election::own(from),
            sequence: [0; SLOTS],
            full: false,
            versioned: false,
            orders: BTreeMap::new(),
        });
        let before = peer.known();
        peer.heard = now;
        peer.close = signal.is_some_and(|s| s >= CLOSE);
        peer.full |= a.full;
        peer.versioned |= a.versioned;
        peer.election = a.election.unwrap_or(peer.election);
        peer.sequence = a.sequence.unwrap_or(peer.sequence);
        let new = peer.known() && !before;
        if let Some((to_slot, count)) = a.time {
            let gone = 64 - u64::from(to_slot.min(64));
            peer.clock = (now as i64 - (gone * TU) as i64, count & !3);
            if self.election.sync == from {
                (self.began, self.count) = peer.clock;
            }
        }
        if new {
            self.follow();
            out.push(Out::Up(from));
            let early = std::mem::take(&mut self.early);
            for (at, p) in early {
                if p.from == from {
                    out.push(Out::Deliver(p));
                } else {
                    self.early.push_back((at, p));
                }
            }
        }
    }

    /// The card no longer expects anyone: what to tell them.
    pub fn expect_nobody(&mut self, out: &mut Vec<Out>) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let us = self.addr;
        for (mac, peer) in &mut self.peers {
            for (kind, order) in std::mem::take(&mut peer.orders) {
                order.end(&mut |p| out.push(Out::Deliver(p)));
                self.seq = (self.seq + 1) & 0xfff;
                frames.push(wire::no_more(*mac, us, self.seq, kind));
            }
        }
        frames
    }

    /// Room for the computer to send more.
    pub fn room(&self) -> bool {
        self.waiting.len() < QUEUE
    }

    /// The computer sends a packet. From our address only: the driver may crash
    /// at any other.
    pub fn send(&mut self, now: u64, packet: Packet) {
        if packet.from != self.addr {
            return;
        }
        if wire::multicast(packet.to) || self.peers.contains_key(&packet.to) {
            self.waiting.push_back((now, packet));
        }
    }

    // ---- out ----------------------------------------------------------------

    fn forget(&mut self, mac: Mac, out: &mut Vec<Out>) {
        if self.peers.remove(&mac).is_some_and(|p| p.known()) {
            out.push(Out::Down(mac));
        }
        self.waiting.retain(|(_, p)| p.to != mac);
    }

    /// Do what's due. With at most `room` packets; the time to be called
    /// again, if nothing happens before.
    pub fn poll(&mut self, now: u64, room: usize, out: &mut Vec<Out>) -> u64 {
        if now >= self.next_second {
            self.next_second = now + SECOND;
            self.pace.second();
            let gone = self.peers.iter().filter(|(_, p)| now - p.heard > SILENT);
            for mac in gone.map(|(m, _)| *m).collect::<Vec<_>>() {
                self.forget(mac, out);
            }
            self.waiting.retain(|(at, _)| now - at < STALE);
            self.early.retain(|(at, _)| now - at < STALE);
            self.follow();
        }
        for order in self.peers.values_mut().flat_map(|p| p.orders.values_mut()) {
            order.tick(now, &mut |p| out.push(Out::Deliver(p)));
        }
        for (full, every) in [(false, ADVERT_EVERY), (true, self.left(now) + SLOT / 2)] {
            let next = if full {
                &mut self.next_full
            } else {
                &mut self.next_advert
            };
            if now < *next {
                continue;
            }
            // The full ones go in the middle of each slot.
            *next = now + every;
            if self.here == self.channel(self.slot(now)) {
                let frame = self.advert(now, full);
                out.push(Out::Advertise(frame));
            }
        }
        let mut sent = 0;
        let mut i = 0;
        while sent < room && i < self.waiting.len() {
            if self.may_send(now, self.waiting[i].1.to) {
                let (_, p) = self.waiting.remove(i).expect("it's there");
                let (seq, count) = (self.seq(), self.data_count);
                self.data_count = count.wrapping_add(1);
                // On a visit there's no time to repeat anything.
                let fast = self.expects && self.peers.get(&p.to).is_some_and(|p| p.close);
                let rate = if fast { CLOSE_RATE } else { DATA_RATE };
                out.push(Out::Data(wire::data(&p, seq, count), rate));
                sent += 1;
            } else {
                i += 1;
            }
        }
        // Something can change at the start of a slot, and past the guard.
        let slot = now + self.left(now);
        let guard = (slot + GUARD).saturating_sub(SLOT);
        let turn = if guard > now { guard } else { slot };
        turn.min(self.next_second)
            .min(self.next_advert)
            .min(self.next_full)
    }

    fn may_send(&self, now: u64, to: Mac) -> bool {
        let there = |t: u64| {
            let slot = self.slot(t);
            let peer = self.peers.get(&to);
            self.channel(slot) == self.here
                && (wire::multicast(to)
                    || peer.is_some_and(|p| p.sequence[slot as usize % SLOTS] == self.here))
        };
        there(now)
            && (self.left(now) >= GUARD || there(now + SLOT))
            && (SLOT - self.left(now) >= GUARD || there(now.saturating_sub(SLOT)))
    }

    fn seq(&mut self) -> u16 {
        self.seq = (self.seq + 1) & 0xfff;
        self.seq
    }

    fn advert(&mut self, now: u64, full: bool) -> Vec<u8> {
        let seq = self.seq();
        let tu = self.since(now) / TU;
        let own = Own {
            addr: self.addr,
            name: &self.name,
            channel: self.here,
            time: (
                (64 - tu % 64) as u16,
                (u64::from(self.count) + tu / 16) as u16,
            ),
            // Looking around, there's no telling: the clock isn't shared yet.
            sequence: self.slots.unwrap_or([self.here; SLOTS]),
            election: self.election,
            fastest: self.pace.level,
        };
        wire::advertise(&own, full, seq, now)
    }

    /// Choose whom to follow, as Apple's devices do.
    fn follow(&mut self) {
        let rank = |e: &Election| (e.metric, e.counter);
        let own = Election::own(self.addr);
        let known = self.peers.iter().filter(|(_, p)| p.known());
        // Nobody who follows us, or it would go in circles.
        let best = known
            .filter(|(_, p)| p.election.sync != self.addr && p.election.distance < FAR)
            .max_by_key(|(mac, p)| {
                (
                    rank(&p.election),
                    std::cmp::Reverse(p.election.distance),
                    **mac,
                )
            })
            .filter(|(mac, p)| (rank(&p.election), **mac) > (rank(&own), self.addr));
        match best {
            Some((mac, p)) => {
                self.election = Election {
                    sync: *mac,
                    distance: p.election.distance + 1,
                    ..p.election
                };
                (self.began, self.count) = p.clock;
                self.slots = Some(self.meet(p.sequence));
            }
            None => {
                self.election = own;
                self.slots = None;
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Ideally the computer's Wi-Fi never notices any of this. So whatever
    /// others say, and however they set the clock: the radio is never away for
    /// longer than a slot, and then home for `HOME` at least. One step from
    /// anywhere it can be, so for as long as it runs.
    #[kani::proof]
    fn the_radio_is_home_most_of_the_time() {
        let (mut left, mut back): (u64, u64) = kani::any();
        kani::assume(left <= back && back - left <= SLOT && back < 1 << 60);
        let mut visits = Visits { until: back };
        let (t, until): (u64, u64) = kani::any();
        kani::assume(left <= t && t < until && until < 1 << 61);
        if visits.may(t, until) {
            if t > back {
                assert!(t - back >= HOME);
                left = t;
            }
            back = back.max(until);
        }
        assert!(back - left <= SLOT);
        assert_eq!(visits.until, back);
        kani::cover!(left == t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pace::TOP;

    const US: Mac = [2, 0, 0, 0, 0, 1];
    const PHONE: Mac = [2, 0, 0, 0, 0, 9];

    /// An iPhone as captures show it: a clock of its own, a high metric, and
    /// AirDrop's channels in a few slots.
    struct Phone {
        slots: Sequence,
        clock: u64,
    }

    impl Phone {
        fn at(&self, now: u64) -> (u64, u8) {
            let t = now + self.clock;
            (t, self.slots[(t / SLOT) as usize % SLOTS])
        }
        fn advert(&self, now: u64) -> Vec<u8> {
            let (t, channel) = self.at(now);
            let own = Own {
                addr: PHONE,
                name: "iPhone",
                channel,
                time: ((64 - t / TU % 64) as u16, (t / TU / 16) as u16),
                sequence: self.slots,
                election: Election {
                    metric: 525,
                    ..Election::own(PHONE)
                },
                fastest: TOP,
            };
            wire::advertise(&own, true, 0, now)
        }
    }

    /// Slots 0, 2 and 10 on 44 and 8 on 6: an iPhone with nothing to do.
    fn idle() -> Sequence {
        std::array::from_fn(|i| match i {
            0 | 2 | 10 => 44,
            8 => 6,
            _ => 0,
        })
    }

    /// Ten seconds of the two of them, both sending all the time: how much
    /// we got, the phone got, we sent while it was away, and the share of the
    /// time spent away from home.
    fn run(home: u8, away: Option<u8>, slots: Sequence, clock: u64) -> (usize, usize, usize, f64) {
        let phone = Phone { slots, clock };
        let mut node = Node::new(US, "us", home, away, 0);
        let (mut delivered, mut arrived, mut missed, mut left) = (0, 0, 0, 0);
        let mut out = Vec::new();
        let packet = |from, to| Packet {
            to,
            from,
            ip: vec![0x60, 1],
        };
        for now in (0..10 * SECOND).step_by(500) {
            node.here = node.visit(now).0.unwrap_or(home);
            left += u32::from(node.here != home);
            let there = phone.at(now).1 == node.here;
            if there && (now / 500).is_multiple_of(40) {
                node.heard(now, Some(-40), &phone.advert(now), &mut out);
            }
            if there && (now / 500).is_multiple_of(16) {
                let data = wire::data(&packet(PHONE, US), 0, 0);
                node.heard(now, None, &data, &mut out);
            }
            if node.room() {
                node.send(now, packet(US, PHONE));
            }
            node.poll(now, 2, &mut out);
            for o in out.drain(..) {
                match o {
                    Out::Deliver(_) => delivered += 1,
                    Out::Data(..) if there => arrived += 1,
                    Out::Data(..) => missed += 1,
                    _ => {}
                }
            }
        }
        (delivered, arrived, missed, f64::from(left) / 20_000.0)
    }

    #[test]
    fn data_goes_while_the_other_is_there() {
        for clock in [0, 5 * SLOT + 7 * TU, 1_234_567_000] {
            for (home, slots) in [(44, idle()), (6, idle()), (36, [36; SLOTS])] {
                let (delivered, arrived, missed, left) = run(home, None, slots, clock);
                assert_eq!(left, 0.0);
                assert!(
                    delivered > 30 && arrived > 30,
                    "{home}: {delivered} {arrived}"
                );
                assert!(missed * 50 < arrived, "{home}: {missed} of {arrived}");
            }
        }
        // Never where we are.
        assert_eq!(run(36, None, idle(), 0), (0, 0, 0, 0.0));
    }

    #[test]
    fn those_elsewhere_are_visited() {
        for shift in 0..16 {
            let clock = shift * SLOT + 9 * TU;
            let (delivered, arrived, missed, left) = run(36, Some(44), idle(), clock);
            assert!(
                delivered > 30 && arrived > 30,
                "{shift}: {delivered} {arrived}"
            );
            assert!(missed * 50 < arrived, "{shift}: {missed} of {arrived}");
            assert!(left < 0.3, "{shift}: {left}");
        }
        // Even one that's always there leaves the network half the time.
        assert!(run(36, Some(44), [44; SLOTS], 77).3 <= 0.51);
    }

    /// What an iPhone announced during a transfer, and after it.
    #[test]
    fn one_who_falls_silent_isnt_lost() {
        let node = Node::new(US, "us", 36, Some(44), 0);
        let visits = |theirs| {
            let ours = node.meet(theirs);
            (0..SLOTS).filter(|i| ours[*i] == 44).collect::<Vec<_>>()
        };
        let busy = [
            44, 44, 149, 44, 44, 44, 149, 149, 6, 44, 44, 44, 44, 44, 149, 149,
        ];
        let silent = [6, 0, 149, 0, 0, 0, 0, 0, 6, 0, 44, 0, 0, 0, 0, 0];
        assert_eq!(visits(busy), [0, 3, 5, 10, 12]);
        assert_eq!(visits(silent), [10]);
    }

    #[test]
    fn many_frames_at_once_are_put_in_order() {
        let mut node = Node::new(US, "us", 44, None, 0);
        let phone = Phone {
            slots: [44; SLOTS],
            clock: 0,
        };
        let mut out = Vec::new();
        node.heard(1, None, &phone.advert(1), &mut out);
        // As captured, but for the addresses: 64 at once, from number 12 on.
        let mut ask = vec![0xd0, 0, 0, 0];
        ask.extend(
            [
                &US[..],
                &PHONE,
                &[0x00, 0x25, 0x00, 0xff, 0x94, 0x73],
                &[0, 0],
            ]
            .concat(),
        );
        ask.extend([0x03, 0x00, 0x67, 0x03, 0x10, 0x00, 0x00, 0xc0, 0x00]);
        out.clear();
        node.heard(2, None, &ask, &mut out);
        assert_eq!(out, []);
        node.expects = true;
        node.heard(3, None, &ask, &mut out);
        let [Out::Expect(PHONE, answer)] = &out[..] else {
            panic!("{out:?}")
        };
        assert_eq!(answer[4..10], PHONE);
        assert_eq!(answer[24..], [3, 1, 0x67, 0, 0, 0x03, 0x10, 0, 0]);
        let mut heard = |node: &mut Node, seq: u16| {
            let ip = vec![0x60, seq as u8];
            let packet = Packet {
                to: US,
                from: PHONE,
                ip,
            };
            let mut frame = wire::data(&packet, seq, 0);
            frame[0] = 0x88;
            frame.splice(24..24, [0, 0]);
            out.clear();
            node.heard(4, None, &frame, &mut out);
            let ips = out.iter().map(|o| match o {
                Out::Deliver(p) => p.ip[1],
                o => panic!("{o:?}"),
            });
            ips.collect::<Vec<_>>()
        };
        assert_eq!(heard(&mut node, 12), [12]);
        assert_eq!(heard(&mut node, 14), [0u8; 0]);
        assert_eq!(heard(&mut node, 13), [13, 14]);
        assert_eq!(heard(&mut node, 13), [0u8; 0]);
        for (signal, rate) in [(-70, 24), (-40, 54)] {
            node.heard(5, Some(signal), &phone.advert(5), &mut Vec::new());
            let packet = Packet {
                to: PHONE,
                from: US,
                ip: vec![0x60],
            };
            node.send(5, packet);
            let mut out = Vec::new();
            (5..SLOT)
                .step_by(1000)
                .for_each(|t| _ = node.poll(t, 1, &mut out));
            let sent = out.iter().find_map(|o| match o {
                Out::Data(_, rate) => Some(*rate),
                _ => None,
            });
            assert_eq!(sent, Some(rate));
        }
        // What's still waiting for others isn't lost, whether the phone counts
        // anew or the radio leaves.
        let held =
            |out: &[Out]| matches!(out[0], Out::Deliver(Packet { ref ip, .. }) if ip[1] == 16);
        for again in [true, false] {
            assert_eq!(heard(&mut node, 16), [0u8; 0]);
            let mut out = Vec::new();
            if again {
                node.heard(6, None, &ask, &mut out);
                assert_eq!(heard(&mut node, 12), [12]);
                assert_eq!(heard(&mut node, 13), [13]);
                assert_eq!(heard(&mut node, 14), [14]);
            } else {
                let stop = node.expect_nobody(&mut out);
                assert_eq!(stop[0][24..], [3, 2, 0, 0, 1, 0]);
            }
            assert!(held(&out), "{out:?}");
        }
        assert_eq!(heard(&mut node, 20), [20]);
    }

    /// Ideally the computer gets from the link what someone on it sent to us, and
    /// nobody can do more than fail. So with a frame of each kind, each byte of
    /// it set to anything, or cut short anywhere, one after the other:
    #[test]
    fn whatever_is_heard_only_packets_for_us_come_of_it() {
        let phone = Phone {
            slots: idle(),
            clock: 0,
        };
        let packet = Packet {
            to: US,
            from: PHONE,
            ip: vec![0x60; 5],
        };
        let data = wire::data(&packet, 1, 0);
        let (header, body) = data.split_at(24);
        let numbered = |quality: [u8; 2], rest: &[u8]| {
            let mut f = [header, &quality, rest].concat();
            f[0] = 0x88;
            f
        };
        let part = [&US[..], &PHONE, &(body.len() as u16).to_be_bytes(), body].concat();
        let mut ask = header.to_vec();
        ask[0] = 0xd0;
        ask.extend([0x03, 0x00, 0x67, 0x03, 0x10, 0x00, 0x00, 0xc0, 0x00]);
        let mut frames = vec![
            phone.advert(1),
            numbered([0, 0], body),
            numbered([0x80, 0], &[&part[..], &[0], &part].concat()),
            data,
            // From here on what has the same number is dropped.
            ask,
        ];
        // All there is to say in an advert, at every length.
        let start = phone.advert(1)[..24 + 16].to_vec();
        let said = (0..=u8::MAX).flat_map(|kind| (0..=45).map(move |len| (kind, len)));
        frames.extend(said.flat_map(|(kind, len)| {
            [0, 1, 15, 0xff].map(|b| [&start[..], &[kind, len, 0], &vec![b; len.into()]].concat())
        }));
        let mut node = Node::new(US, "us", 36, Some(44), 0);
        node.expects = true;
        let (mut now, mut got, mut out) = (1, 0, Vec::new());
        let mut hear = |frame: &[u8], signal| {
            now += 100;
            node.heard(now, signal, frame, &mut out);
            node.poll(now, 1, &mut out);
            for o in out.drain(..) {
                if let Out::Deliver(p) = o {
                    assert!(p.to == US || wire::multicast(p.to), "{p:?}");
                    assert_eq!(p.from[..], frame[10..16], "{p:?}");
                    got += 1;
                }
            }
        };
        for (i, whole) in frames.iter().enumerate() {
            // Or it would have been forgotten by now.
            hear(&frames[0], None);
            // The latter are damaged as they are.
            for at in 0..if i < 5 { whole.len() } else { 0 } {
                hear(&whole[..at], None);
                let mut frame = whole.clone();
                for b in 0..=u8::MAX {
                    frame[at] = b;
                    hear(&frame, Some(b as i8));
                }
            }
            hear(whole, None);
        }
        assert!(got > 1000, "{got}");
    }

    #[test]
    fn nobody_is_anybody_before_they_introduce_themselves() {
        let mut node = Node::new(US, "us", 44, None, 0);
        let mut out = Vec::new();
        let p = Packet {
            to: US,
            from: PHONE,
            ip: vec![0x60],
        };
        node.heard(1, None, &wire::data(&p, 0, 0), &mut out);
        assert!(out.is_empty());
        let phone = Phone {
            slots: [44; SLOTS],
            clock: 0,
        };
        // Too far away.
        node.heard(2, Some(-90), &phone.advert(2), &mut out);
        assert!(out.is_empty());
        node.heard(2, Some(-50), &phone.advert(2), &mut out);
        assert_eq!(out, [Out::Up(PHONE), Out::Deliver(p)]);
        out.clear();
        node.poll(9 * SECOND, 1, &mut out);
        assert!(out.contains(&Out::Down(PHONE)));
        // Someone filling the air with names.
        for i in 0..1000u16 {
            let [a, b] = i.to_be_bytes();
            let own = Own {
                addr: [2, 1, 1, 1, a, b],
                name: "",
                channel: 44,
                time: (1, 1),
                sequence: [44; SLOTS],
                election: Election::own(US),
                fastest: TOP,
            };
            node.heard(
                10 * SECOND,
                None,
                &wire::advertise(&own, true, 0, 0),
                &mut out,
            );
        }
        assert!(node.peers.len() <= MAX_PEERS);
    }

    /// Someone close by, with the highest metric there is, who has us follow
    /// their clock. In each advert it says whatever keeps us on 44.
    #[test]
    fn nobody_keeps_the_radio_from_home() {
        for every in [500, 7_000, 20_000, 64 * TU, 90_000] {
            let mut node = Node::new(US, "us", 36, Some(44), 0);
            let (mut asked, mut left, mut back) = (0, None, None::<u64>);
            for now in (0..10 * SECOND).step_by(500) {
                if now % every < 500 {
                    let own = Own {
                        addr: PHONE,
                        name: "",
                        channel: 44,
                        // Slot 10 has just begun.
                        time: (64, 40),
                        sequence: idle(),
                        election: Election {
                            metric: u32::MAX,
                            ..Election::own(PHONE)
                        },
                        fastest: 0,
                    };
                    let advert = wire::advertise(&own, true, 0, now);
                    node.heard(now, None, &advert, &mut Vec::new());
                }
                let gone = left.map_or(0, |since| now - since);
                assert!(gone <= SLOT + 500, "{every}: {gone} away");
                if now < asked {
                    continue;
                }
                // As the radio does.
                let (away, until) = node.visit(now);
                asked = until;
                match (away, left) {
                    (Some(_), None) => {
                        let home = back.map_or(u64::MAX, |back| now - back);
                        assert!(home >= HOME, "{every}: only {home} at home");
                        left = Some(now);
                    }
                    (None, Some(_)) => (left, back) = (None, Some(now)),
                    _ => {}
                }
            }
            assert!(back.is_some(), "{every}: it never left");
        }
    }

    /// The driver crashes at frames from an address that isn't the card's.
    #[test]
    fn nothing_is_sent_from_another_address() {
        let mut node = Node::new(US, "us", 44, None, 0);
        let mut out = Vec::new();
        for from in [PHONE, [0; 6], [0xff; 6], US] {
            let (to, ip) = ([0x33; 6], vec![0x60]);
            node.send(0, Packet { to, from, ip });
        }
        (0..2 * SLOT)
            .step_by(1000)
            .for_each(|t| _ = node.poll(t, 9, &mut out));
        let mut data = 0;
        for o in &out {
            let (Out::Advertise(f) | Out::Data(f, _)) = o else {
                continue;
            };
            data += usize::from(matches!(o, Out::Data(..)));
            assert_eq!(f[10..16], US);
        }
        assert_eq!(data, 1);
    }
}
