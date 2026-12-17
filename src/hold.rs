// The pace of a held Up or Down key in the lists.
// SPDX-License-Identifier: GPL-3.0-or-later
//
// A held key repeats at the system's pace. On Omarchy that is 40 times a
// second after 250 ms, which is right for typing but far too fast for a
// file list: the rows fly past. So the window's key handler asks `Hold`
// about every Up or Down press and swallows the ones that come too soon:
// a longer wait, then half Omarchy's speed (a Mac's default, which is what
// makes Nimble Commander feel calm there, is slower still; the owner
// found that too slow here). GTK says nothing about repeats: a press of
// a key with no release of it in between is one. No timer of our own runs
// here; the system's repeats are counted and every so-many-th is let
// through, so the rhythm stays as even as the system's own, and a
// keyboard set slower than our pace simply keeps its pace.

use std::time::{Duration, Instant};

/// How long a key is held before the cursor starts to run.
const DELAY: Duration = Duration::from_millis(400);
/// The pace aimed at once it runs: on Omarchy every other repeat, 20 rows a
/// second. 55 ms and not 50, so that no common repeat rate (25, 30, 33, 40
/// or 50 a second) sits halfway between two counts, where the pace would
/// waver between them.
const INTERVAL: Duration = Duration::from_millis(55);
/// Presses of the held key further apart than this are not a stream of
/// repeats (a release that never reached us, or a slow keyboard): let through.
const STALE: Duration = Duration::from_millis(150);

#[derive(Default)]
pub struct Hold {
    held: Option<Held>,
}

struct Held {
    keycode: u32,
    /// When the key went down.
    since: Instant,
    /// The latest press seen, let through or not.
    last: Instant,
    /// Repeats seen so far.
    repeats: u32,
    /// For the average gap between the system's repeats.
    gap_sum: Duration,
    gaps: u32,
    /// Past the delay: the cursor runs.
    running: bool,
    /// Repeats seen since the last one let through.
    skipped: u32,
}

impl Hold {
    /// A press of a paced key arrived. True: act on it. False: it is a
    /// repeat that comes too soon; swallow it.
    pub fn press(&mut self, keycode: u32, now: Instant) -> bool {
        let held = match &mut self.held {
            Some(held) if held.keycode == keycode => held,
            _ => {
                self.held = Some(Held {
                    keycode,
                    since: now,
                    last: now,
                    repeats: 0,
                    gap_sum: Duration::ZERO,
                    gaps: 0,
                    running: false,
                    skipped: 0,
                });
                return true;
            }
        };
        let gap = now.saturating_duration_since(held.last);
        held.last = now;
        let first = held.repeats == 0;
        held.repeats += 1;
        let held_for = now.saturating_duration_since(held.since);
        // The first gap is the system's delay, not its repeat interval, so
        // it is not measured.
        if first {
            if held_for >= DELAY {
                held.running = true;
                held.skipped = 0;
                return true;
            }
            return false;
        }
        if gap > STALE {
            held.running = true;
            held.skipped = 0;
            return true;
        }
        held.gap_sum += gap;
        held.gaps += 1;
        let interval = held.gap_sum / held.gaps;
        if !held.running {
            // Half an interval of slack, so a repeat a hair early is not
            // held back a whole further step.
            if held_for + interval / 2 >= DELAY {
                held.running = true;
                held.skipped = 0;
                return true;
            }
            return false;
        }
        held.skipped += 1;
        let every = ((INTERVAL.as_secs_f64() / interval.as_secs_f64()).round() as u32).max(1);
        if held.skipped >= every {
            held.skipped = 0;
            return true;
        }
        false
    }

    /// The key went up.
    pub fn release(&mut self, keycode: u32) {
        if self.held.as_ref().is_some_and(|held| held.keycode == keycode) {
            self.held = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: u32 = 116;
    const OTHER: u32 = 111;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    /// A press at 0 and repeats at the given marks; the marks let through.
    fn through(hold: &mut Hold, t0: Instant, repeats: impl IntoIterator<Item = u64>) -> Vec<u64> {
        std::iter::once(0)
            .chain(repeats)
            .filter(|&ms| hold.press(KEY, at(t0, ms)))
            .collect()
    }

    #[test]
    fn omarchy_repeat_is_slowed() {
        let t0 = Instant::now();
        let got = through(&mut Hold::default(), t0, (250..=1000).step_by(25));
        assert_eq!(got, [0, 400, 450, 500, 550, 600, 650, 700, 750, 800, 850, 900, 950, 1000]);
    }

    /// Hyprland's own setting (25 a second after 600 ms) is no faster than
    /// our pace, so every repeat counts.
    #[test]
    fn hyprland_stock_repeat_keeps_its_pace() {
        let t0 = Instant::now();
        let got = through(&mut Hold::default(), t0, (600..=1000).step_by(40));
        assert_eq!(got, [0, 600, 640, 680, 720, 760, 800, 840, 880, 920, 960, 1000]);
    }

    /// A keyboard set faster than Omarchy's (50 a second after 200 ms).
    #[test]
    fn faster_keyboard_is_slowed() {
        let t0 = Instant::now();
        let got = through(&mut Hold::default(), t0, (200..=600).step_by(20));
        assert_eq!(got, [0, 400, 460, 520, 580]);
    }

    #[test]
    fn slow_keyboard_keeps_its_pace() {
        let t0 = Instant::now();
        let got = through(&mut Hold::default(), t0, [1000, 1200, 1400, 1600]);
        assert_eq!(got, [0, 1000, 1200, 1400, 1600]);
        let got = through(&mut Hold::default(), t0, [500, 600, 700, 800]);
        assert_eq!(got, [0, 500, 600, 700, 800]);
    }

    #[test]
    fn quick_taps_all_count() {
        let t0 = Instant::now();
        let mut hold = Hold::default();
        for ms in (0..300).step_by(30) {
            assert!(hold.press(KEY, at(t0, ms)));
            hold.release(KEY);
        }
    }

    #[test]
    fn another_key_takes_over() {
        let t0 = Instant::now();
        let mut hold = Hold::default();
        assert!(hold.press(KEY, t0));
        assert!(hold.press(OTHER, at(t0, 100)));
        hold.release(KEY);
        // Still held: its first repeat comes before the delay.
        assert!(!hold.press(OTHER, at(t0, 150)));
    }

    #[test]
    fn lost_release_is_forgiven() {
        let t0 = Instant::now();
        let mut hold = Hold::default();
        through(&mut hold, t0, (250..=1000).step_by(25));
        assert!(hold.press(KEY, at(t0, 3000)));
    }
}
