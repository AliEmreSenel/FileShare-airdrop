//! Who sends many frames at once has them confirmed together, and those that
//! got lost sent again: after others that they belong before.

use crate::wire::Packet;
use std::collections::VecDeque;

/// As many as may be on their way at once.
pub const WINDOW: usize = 64;
/// A frame that's still missing after this long isn't coming. Its sender may
/// be on other channels for three slots in between.
const PATIENCE: u64 = 250_000;

pub struct Order {
    /// The number of the frame whose turn it is.
    next: u16,
    /// That one and those after it, as far as they're here.
    held: VecDeque<Option<Vec<Packet>>>,
    /// Since when it has been waited for.
    since: u64,
}

impl Order {
    pub fn new(next: u16) -> Self {
        Self {
            next,
            held: VecDeque::new(),
            since: 0,
        }
    }

    /// Frame `seq` arrived: `out` gets what it was its turn for.
    pub fn take(&mut self, now: u64, seq: u16, packets: Vec<Packet>, out: &mut impl FnMut(Packet)) {
        let mut ahead = usize::from(seq.wrapping_sub(self.next) & 0xfff);
        if ahead >= 0x800 {
            // It was here before, or is too late.
            return;
        }
        if self.held.is_empty() {
            self.since = now;
        }
        while ahead >= WINDOW {
            self.step(now, out);
            ahead -= 1;
        }
        if self.held.len() <= ahead {
            self.held.resize_with(ahead + 1, || None);
        }
        self.held[ahead] = Some(packets);
        self.flow(now, out);
    }

    /// Don't wait forever.
    pub fn tick(&mut self, now: u64, out: &mut impl FnMut(Packet)) {
        if !self.held.is_empty() && now - self.since >= PATIENCE {
            while let Some(None) = self.held.front() {
                self.step(now, out);
            }
            self.flow(now, out);
        }
    }

    fn flow(&mut self, now: u64, out: &mut impl FnMut(Packet)) {
        while let Some(Some(_)) = self.held.front() {
            self.step(now, out);
        }
    }

    fn step(&mut self, now: u64, out: &mut impl FnMut(Packet)) {
        let first = self.held.pop_front().flatten();
        first.into_iter().flatten().for_each(out);
        self.next = (self.next + 1) & 0xfff;
        self.since = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
