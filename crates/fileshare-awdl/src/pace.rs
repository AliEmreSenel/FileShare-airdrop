//! How fast others may send to us. A radio on a visit hears less well than at
//! home, and an iPhone that's told it can send fast does nothing else, even if
//! none of it arrives. So this starts with what always does, and allows more
//! for as long as that works. A step too far costs many seconds, so what is
//! `known` to work is kept for the next connection.

/// The fastest there is, for one antenna.
pub const TOP: u8 = 7;
/// From this many frames a second on it's files. Falling silent after a few
/// words is normal.
const MANY: u32 = 50;
/// Seconds of files before trying again what didn't work. Each time it is in
/// vain it takes twice as long.
const FIRST_WAIT: u32 = 60;
/// Seconds without a frame, after which they've simply finished. An iPhone takes
/// four to nine to come back from what doesn't work.
const OVER: u8 = 10;

pub struct Pace {
    /// The fastest modulation allowed (802.11n's MCS).
    pub level: u8,
    /// The fastest that works, if a faster one didn't.
    pub known: Option<u8>,
    wait: u32,
    /// Seconds of files at this level.
    good: u32,
    /// The last second was the first at this level, or of a conversation: the
    /// other may not know yet, or have little to say.
    new: bool,
    /// The level at which it fell silent.
    fell: u8,
    silent: u8,
    first: u32,
    again: u32,
}

impl Pace {
    pub fn new(known: Option<u8>) -> Self {
        Self {
            level: 0,
            known,
            wait: FIRST_WAIT,
            good: 0,
            new: true,
            fell: 0,
            silent: 0,
            first: 0,
            again: 0,
        }
    }

    /// Someone's frame arrived, at the first attempt or not.
    pub fn heard(&mut self, again: bool) {
        *if again {
            &mut self.again
        } else {
            &mut self.first
        } += 1;
    }

    /// To be called every second.
    pub fn second(&mut self) {
        let (first, again) = (self.first, self.again);
        (self.first, self.again) = (0, 0);
        if first + again == 0 {
            self.silent = self.silent.saturating_add(1);
            if self.silent >= OVER {
                *self = Self::new(self.known);
            } else if self.level > 0 {
                // An iPhone may insist on what doesn't work.
                self.fell = self.level;
                self.go(0);
            }
            return;
        }
        self.silent = 0;
        let fell = std::mem::take(&mut self.fell);
        if fell > 0 {
            // It hadn't finished.
            self.failed(fell);
        }
        if std::mem::take(&mut self.new) {
            return;
        }
        if again > first && self.level > 0 {
            self.failed(self.level);
            self.go(self.level - 1);
        } else if first + again >= MANY && again * 5 <= first {
            self.good += 1;
            if self.known.is_some_and(|k| self.level > k) {
                self.known = None;
            }
            let enough = self.known != Some(self.level) || self.good >= self.wait;
            if self.level < TOP && enough {
                self.go(self.level + 1);
            }
        }
    }

    fn go(&mut self, level: u8) {
        (self.level, self.good, self.new) = (level, 0, level > self.level);
    }

    fn failed(&mut self, level: u8) {
        self.known = Some(level - 1);
        self.wait = self.wait.saturating_mul(2);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// From anything it can come to in a second it comes to another such: it
    /// never allows more than there is, and never remembers as working what
    /// just didn't.
    #[kani::proof]
    fn it_stays_within_what_there_is() {
        let mut pace = Pace {
            level: kani::any(),
            known: kani::any(),
            wait: kani::any(),
            good: kani::any(),
            new: kani::any(),
            fell: kani::any(),
            silent: kani::any(),
            first: kani::any(),
            again: kani::any(),
        };
        let fine = |p: &Pace| p.level <= TOP && p.fell <= TOP && p.known.is_none_or(|k| k < TOP);
        kani::assume(fine(&pace));
        // A second has fewer frames than that, and a stay fewer seconds.
        kani::assume(pace.first < 1 << 24 && pace.again < 1 << 24 && pace.good < u32::MAX);
        let (level, first, again) = (pace.level, pace.first, pace.again);
        pace.second();
        assert!(fine(&pace));
        assert!(pace.level <= level + 1);
        if again > first {
            assert!(pace.level <= level);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two minutes with someone who always sends as fast as they may, of which
    /// up to `works` arrives: the seconds that were good, and the last level.
    fn run(works: u8) -> (u32, u8) {
        let mut pace = Pace::new(None);
        let mut good = 0;
        for _ in 0..120 {
            if pace.level <= works {
                good += 1;
                (0..90).for_each(|i| pace.heard(i % 10 == 0));
            }
            pace.second();
        }
        (good, pace.level)
    }

    #[test]
    fn it_settles_on_what_works() {
        assert_eq!(run(7), (120, 7));
        for works in 0..7 {
            let (good, level) = run(works);
            assert!(good >= 110 && level <= works + 1, "{works}: {good} {level}");
        }
    }

    #[test]
    fn a_pause_is_no_failure() {
        let mut pace = Pace::new(None);
        let second = |pace: &mut Pace, first, again| {
            (0..first).for_each(|_| pace.heard(false));
            (0..again).for_each(|_| pace.heard(true));
            pace.second();
            pace.level
        };
        // A few words, and a while later the transfer.
        assert_eq!(second(&mut pace, 25, 2), 0);
        assert_eq!(second(&mut pace, 31, 1), 0);
        assert_eq!(second(&mut pace, 0, 0), 0);
        assert_eq!(second(&mut pace, 0, 0), 0);
        let levels = [(); 6].map(|()| second(&mut pace, 90, 4));
        assert_eq!(levels, [1, 1, 2, 2, 3, 3]);
        // Mostly repetitions, however few: a step back, for a while.
        assert_eq!(second(&mut pace, 1, 3), 2);
        assert_eq!(second(&mut pace, 90, 4), 2);
        // Silence: start over, but not beyond what worked.
        assert_eq!(second(&mut pace, 0, 0), 0);
        (0..OVER).for_each(|_| _ = second(&mut pace, 0, 0));
        let levels = [(); 8].map(|()| second(&mut pace, 90, 4));
        assert_eq!(levels, [0, 1, 1, 2, 2, 2, 2, 2]);
        assert_eq!(pace.known, Some(2));
    }

    #[test]
    fn what_failed_is_remembered() {
        let second = |pace: &mut Pace, frames| {
            (0..frames).for_each(|_| pace.heard(false));
            pace.second();
            pace.level
        };
        // It worked, and that was all.
        let mut pace = Pace::new(None);
        (0..20).for_each(|_| _ = second(&mut pace, 90));
        assert_eq!(pace.level, TOP);
        (0..60).for_each(|_| _ = second(&mut pace, 0));
        assert_eq!(pace.known, None);
        // Nothing for a while, and then the rest.
        let mut pace = Pace::new(None);
        let levels = [90, 90, 0, 0, 0, 90].map(|n| second(&mut pace, n));
        assert_eq!((levels, pace.known), ([0, 1, 0, 0, 0, 0], Some(0)));
        // The next connection only tries it again if there's a lot to send.
        let mut pace = Pace::new(pace.known);
        let tried = (1..).find(|_| second(&mut pace, 90) > 0);
        assert_eq!(tried, Some(1 + FIRST_WAIT));
        (0..2).for_each(|_| _ = second(&mut pace, 90));
        assert_eq!((pace.level, pace.known), (2, None));
    }
}
