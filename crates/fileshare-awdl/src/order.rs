//! Who sends many frames at once has them confirmed together, and those that
//! got lost sent again: after others that they belong before.

use crate::wire::Packet;
use std::collections::VecDeque;

/// As many as may be on their way at once.
pub const WINDOW: usize = 64;
/// Once a frame has waited this long for one before it, that one isn't coming.
/// Its sender may be on other channels for three slots in between.
const PATIENCE: u64 = 250_000;

pub struct Order {
    /// The number of the frame whose turn it is.
    next: u16,
    /// That one and those after it, as far as they're here, and since when.
    held: VecDeque<Option<(u64, Vec<Packet>)>>,
}

impl Order {
    pub fn new(next: u16) -> Self {
        Self {
            next,
            held: VecDeque::new(),
        }
    }

    /// Frame `seq` arrived: `out` gets what it was its turn for.
    pub fn take(&mut self, now: u64, seq: u16, packets: Vec<Packet>, out: &mut impl FnMut(Packet)) {
        let mut ahead = usize::from(seq.wrapping_sub(self.next) & 0xfff);
        if ahead >= 0x800 {
            // It was here before, or is too late.
            return;
        }
        while ahead >= WINDOW {
            self.step(out);
            ahead -= 1;
        }
        if self.held.len() <= ahead {
            self.held.resize_with(ahead + 1, || None);
        }
        self.held[ahead].get_or_insert((now, packets));
        self.flow(out);
    }

    /// Don't wait forever.
    pub fn tick(&mut self, now: u64, out: &mut impl FnMut(Packet)) {
        let long = |(at, _): &(u64, _)| now - at >= PATIENCE;
        while self.held.iter().flatten().any(long) {
            self.step(out);
        }
        self.flow(out);
    }

    /// No more will come: the card confirmed what's here, so nobody sends it
    /// again.
    pub fn end(mut self, out: &mut impl FnMut(Packet)) {
        while !self.held.is_empty() {
            self.step(out);
        }
    }

    fn flow(&mut self, out: &mut impl FnMut(Packet)) {
        while let Some(Some(_)) = self.held.front() {
            self.step(out);
        }
    }

    fn step(&mut self, out: &mut impl FnMut(Packet)) {
        let first = self.held.pop_front().flatten();
        first.into_iter().flat_map(|(_, p)| p).for_each(out);
        self.next = (self.next + 1) & 0xfff;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn everything_comes_in_order_and_once() {
        let packet = |n: u16| Packet {
            to: [0; 6],
            from: [0; 6],
            ip: n.to_be_bytes().to_vec(),
        };
        let mut order = Order::new(4094);
        let mut got = Vec::new();
        let mut take = |order: &mut Order, now, n: u16| {
            got.clear();
            let mut out = |p: Packet| got.push(u16::from_be_bytes([p.ip[0], p.ip[1]]));
            if n == 9999 {
                order.tick(now, &mut out);
            } else {
                order.take(now, n, vec![packet(n)], &mut out);
            }
            got.clone()
        };
        const NONE: [u16; 0] = [];
        assert_eq!(take(&mut order, 0, 4094), [4094]);
        assert_eq!(take(&mut order, 1, 0), NONE);
        assert_eq!(take(&mut order, 1, 1), NONE);
        assert_eq!(take(&mut order, 2, 4094), NONE);
        assert_eq!(take(&mut order, 3, 4095), [4095, 0, 1]);
        // One that never comes.
        assert_eq!(take(&mut order, 4, 3), NONE);
        assert_eq!(take(&mut order, 5, 9999), NONE);
        assert_eq!(take(&mut order, 4 + PATIENCE, 9999), [3]);
        // The sender went on without it.
        assert_eq!(take(&mut order, 9, 5), NONE);
        assert_eq!(take(&mut order, 9, 4 + WINDOW as u16), [5]);
        assert_eq!(take(&mut order, 9, 3), NONE);
        assert_eq!(take(&mut order, 9, 1000), [4 + WINDOW as u16]);
    }

    /// Ideally the computer can't tell that anything got lost on the way: what
    /// the card confirmed arrives in the order it was sent in, once, and soon.
    /// So in all that can happen, up to six steps of it:
    /// a frame arrives, any of seven, or time passes.
    #[test]
    fn whatever_happens_all_arrives_in_order_once_and_soon() {
        const FRAMES: [u16; 7] = [0, 1, 2, 3, 4, 5, 3 + WINDOW as u16];
        const STEPS: u32 = 6;
        let choices = FRAMES.len() + 1;
        for mut story in 0..choices.pow(STEPS) {
            // Numbers start over after 4095.
            let number = |n: u16| (4094 + n) & 0xfff;
            let mut order = Order::new(number(0));
            let (mut now, mut done) = (0, Vec::<u16>::new());
            // What arrived while its turn hadn't passed, and when.
            let mut arrived = BTreeMap::new();
            for _ in 0..STEPS {
                let chosen = FRAMES.get(story % choices).copied();
                story /= choices;
                let mut out = |p: Packet| done.push(u16::from_be_bytes([p.ip[0], p.ip[1]]));
                if let Some(n) = chosen {
                    let packet = Packet {
                        to: [0; 6],
                        from: [0; 6],
                        ip: n.to_be_bytes().to_vec(),
                    };
                    order.take(now, number(n), vec![packet], &mut out);
                    // Its turn passes for one that's far ahead, or after a wait.
                    let far = arrived.keys().any(|m| *m >= n + WINDOW as u16);
                    let passed = far || done.last().is_some_and(|last| *last > n);
                    if done.contains(&n) || !passed {
                        arrived.entry(n).or_insert(now);
                    } else {
                        let long = |(m, at): (&u16, &u64)| *m > n && now - at >= PATIENCE;
                        assert!(far || arrived.iter().any(long), "{n} was given up early");
                    }
                } else {
                    now += PATIENCE / 2;
                    order.tick(now, &mut out);
                }
                assert!(done.is_sorted_by(|a, b| a < b), "not in order: {done:?}");
                assert!(done.iter().all(|n| arrived.contains_key(n)));
                for (n, at) in &arrived {
                    let complete = (0..*n).all(|m| arrived.contains_key(&m));
                    if complete || now - at >= PATIENCE && chosen.is_none() {
                        assert!(done.contains(n), "{n} is still held after {}", now - at);
                    }
                }
            }
            order.end(&mut |p| done.push(u16::from_be_bytes([p.ip[0], p.ip[1]])));
            assert!(done.iter().eq(arrived.keys()), "{done:?} of {arrived:?}");
        }
    }
}
