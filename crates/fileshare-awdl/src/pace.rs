//! How fast others may send to us. A radio on a visit hears less well than at
//! home, and an iPhone that's told it can send fast does nothing else, even if
//! none of it arrives. So this starts with what always does, and allows more
//! for as long as that works.

const SECOND: u64 = 1_000_000;
/// The fastest there is, for one antenna.
pub const TOP: u8 = 7;
/// From this many frames a second on it's files. Falling silent after a few
/// words is normal.
const MANY: u32 = 50;
const FIRST_WAIT: u64 = 15 * SECOND;
const LONGEST: u64 = 480 * SECOND;
/// Seconds without a frame, after which they've simply finished. An iPhone takes
/// some four to come back from what doesn't work.
const OVER: u8 = 10;

pub struct Pace {
    /// The fastest modulation allowed (802.11n's MCS).
    pub level: u8,
    /// What was too fast isn't tried again before `until`, and each time it
    /// is in vain it takes twice as long.
    limit: u8,
    until: u64,
    wait: u64,
    /// The last second was the first at this level, or of a conversation: the
    /// other may not know yet, or have little to say.
    new: bool,
    silent: u8,
    first: u32,
    again: u32,
}

impl Pace {
    pub fn new() -> Self {
        Self {
            level: 0,
            limit: TOP,
            until: 0,
            wait: FIRST_WAIT,
            new: true,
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
    pub fn second(&mut self, now: u64) {
        let (first, again) = (self.first, self.again);
        (self.first, self.again) = (0, 0);
        if first + again == 0 {
            self.silent = self.silent.saturating_add(1);
            if self.silent >= OVER {
                *self = Self::new();
            } else if self.level > 0 {
                // An iPhone may insist on what doesn't work.
                self.back(now, 0);
            }
            return;
        }
        self.silent = 0;
        if std::mem::take(&mut self.new) {
            return;
        }
        if again > first && self.level > 0 {
            self.back(now, self.level - 1);
        } else if first + again >= MANY && again * 5 <= first {
            let limit = if now < self.until { self.limit } else { TOP };
            if self.level < limit {
                self.level += 1;
                self.new = true;
            }
        }
    }

    fn back(&mut self, now: u64, level: u8) {
        self.wait = (self.wait * 2).min(LONGEST);
        (self.limit, self.until) = (self.level - 1, now + self.wait);
        self.level = level;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two minutes with someone who always sends as fast as they may, of which
    /// up to `works` arrives: the seconds that were good, and the last level.
    fn run(works: u8) -> (u32, u8) {
        let mut pace = Pace::new();
        let mut good = 0;
        for s in 0..120 {
            if pace.level <= works {
                good += 1;
                (0..90).for_each(|i| pace.heard(i % 10 == 0));
            }
            pace.second(s * SECOND);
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
        let mut pace = Pace::new();
        let mut now = 0;
        let mut second = |pace: &mut Pace, first, again| {
            (0..first).for_each(|_| pace.heard(false));
            (0..again).for_each(|_| pace.heard(true));
            now += SECOND;
            pace.second(now);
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
        // Silence: start over, and then without the limit.
        assert_eq!(second(&mut pace, 0, 0), 0);
        (0..OVER).for_each(|_| _ = second(&mut pace, 0, 0));
        let levels = [(); 8].map(|()| second(&mut pace, 90, 4));
        assert_eq!(levels, [0, 1, 1, 2, 2, 3, 3, 4]);
    }
}
