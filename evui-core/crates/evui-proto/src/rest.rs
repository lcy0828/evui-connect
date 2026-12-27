//! When to ask the phone for a whole picture although none is missing.
//!
//! Its virtual display can stop feeding the encoder a few pictures before things come to rest. The phone then repeats
//! the last one it has, and the car is left with the step before the last, such as the cover over an app that has long
//! been drawn, until something else moves. Asked for a whole picture, the phone draws everything once more.

use std::time::Duration;
use tokio::time::Instant;

/// How long nothing has moved. After a tap the next page may take its time, and its last step can get lost as well.
const AT_REST: [Duration; 4] = [Duration::from_millis(350), Duration::from_millis(1_200), Duration::from_secs(3), Duration::from_secs(6)];
/// How long a tap counts as the reason for what moves.
const TAP_LASTS: Duration = Duration::from_secs(10);
/// Without a tap: a song's progress moves every second, which is no reason to ask every second.
const PAUSE: Duration = Duration::from_secs(10);
/// What the request itself brings along is no movement.
const ECHO: Duration = Duration::from_millis(800);
/// The phone repeats a still picture every second.
const REPEATED_AFTER_US: u64 = 900_000;

pub struct Rest {
    moved: Instant,
    tapped: Option<Instant>,
    /// How often it was asked for since things last moved, and when.
    times: usize,
    asked: Option<Instant>,
    deaf_until: Instant,
    stamp_us: u64,
    /// Pictures in quick succession.
    run: u32,
}

impl Rest {
    /// Nothing to ask for until the first picture is here.
    pub fn new(now: Instant) -> Self {
        Self { moved: now, tapped: None, times: 1, asked: None, deaf_until: now, stamp_us: 0, run: 0 }
    }

    /// A finger was lifted, or a key pressed.
    pub fn tap(&mut self, now: Instant) {
        (self.moved, self.tapped, self.times, self.deaf_until) = (now, Some(now), 0, now);
    }

    pub fn picture(&mut self, now: Instant, stamp_us: u64) {
        let first = self.stamp_us == 0;
        let soon = stamp_us.saturating_sub(self.stamp_us) < REPEATED_AFTER_US;
        (self.stamp_us, self.run) = (stamp_us, if soon { self.run + 1 } else { 0 });
        if first || self.run >= 2 && now >= self.deaf_until {
            (self.moved, self.times) = (now, 0);
        }
    }

    /// When to ask, unless something moves before.
    pub fn due(&self) -> Option<Instant> {
        if self.tapped.is_some_and(|at| self.moved - at < TAP_LASTS) {
            return AT_REST.get(self.times).map(|rest| self.moved + *rest);
        }
        let at = (self.times == 0).then(|| self.moved + AT_REST[0])?;
        Some(self.asked.map_or(at, |last| at.max(last + PAUSE)))
    }

    pub fn asked(&mut self, now: Instant) {
        self.times += 1;
        (self.asked, self.deaf_until) = (Some(now), now + ECHO);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pictures from `from` on, one every 33 ms, and when the last one came.
    fn moves(rest: &mut Rest, start: Instant, from_ms: u64, count: u64) -> Instant {
        let at = |i: u64| from_ms + i * 33;
        for i in 0..count {
            rest.picture(start + Duration::from_millis(at(i)), 5_000_000 + at(i) * 1_000);
        }
        start + Duration::from_millis(at(count - 1))
    }

    #[test]
    fn waits_for_the_first_picture_however_long_it_takes() {
        let start = Instant::now();
        let mut rest = Rest::new(start);
        assert_eq!(rest.due(), None);
        let first = moves(&mut rest, start, 4_000, 1);
        assert_eq!(rest.due(), Some(first + AT_REST[0]));
    }

    #[test]
    fn asks_once_when_things_have_come_to_rest() {
        let start = Instant::now();
        let mut rest = Rest::new(start);
        let last = moves(&mut rest, start, 1_000, 30);
        assert_eq!(rest.due(), Some(last + AT_REST[0]));
        rest.asked(last + AT_REST[0]);
        assert_eq!(rest.due(), None);
    }

    #[test]
    fn the_answer_and_a_repeated_picture_do_not_make_it_ask_again() {
        let start = Instant::now();
        let mut rest = Rest::new(start);
        moves(&mut rest, start, 0, 10);
        rest.asked(start + Duration::from_millis(700));
        moves(&mut rest, start, 750, 6);
        for second in 2..12 {
            rest.picture(start + Duration::from_secs(second), 5_000_000 + second * 1_000_000);
        }
        assert_eq!(rest.due(), None);
    }

    #[test]
    fn asks_again_for_a_slow_page_after_a_tap() {
        let start = Instant::now();
        let mut rest = Rest::new(start);
        rest.tap(start);
        for wait in AT_REST {
            assert_eq!(rest.due(), Some(start + wait));
            rest.asked(start + wait);
        }
        assert_eq!(rest.due(), None);
        rest.tap(start + Duration::from_secs(20));
        let last = moves(&mut rest, start, 20_100, 20);
        assert_eq!(rest.due(), Some(last + AT_REST[0]), "what the tap set in motion counts at once");
    }

    #[test]
    fn something_that_keeps_moving_a_little_is_asked_for_now_and_then() {
        let start = Instant::now();
        let mut rest = Rest::new(start);
        let last = moves(&mut rest, start, 0, 3);
        rest.asked(last + AT_REST[0]);
        moves(&mut rest, start, 2_000, 3);
        assert_eq!(rest.due(), Some(last + AT_REST[0] + PAUSE));
    }
}
