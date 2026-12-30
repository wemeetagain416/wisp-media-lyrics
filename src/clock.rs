//! Where the song is right now. Players report a position only now and then,
//! so this runs a clock between reports.

use std::time::{Duration, Instant};

/// A reported position. Two equal stamps are the same report read twice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    pub position_ms: u32,
    /// When the player measured it, in 100 ns ticks. 0 when it doesn't say.
    pub measured: i64,
}

/// A report this recent belongs to the song that has just started, even if
/// the player named that song a moment later.
const SAME_CHANGE: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
pub struct Clock {
    song: u64,
    stamp: Option<Stamp>,
    /// When `stamp` arrived.
    arrived: Option<Instant>,
    /// The position at `at`.
    base_ms: u64,
    at: Option<Instant>,
    playing: bool,
}

impl Clock {
    /// Takes a snapshot of the player. `age` is how long ago the position was
    /// measured, if the player says.
    pub fn update(&mut self, song: u64, stamp: Stamp, age: Option<Duration>, playing: bool, now: Instant) {
        let new_song = song != self.song;
        if self.stamp != Some(stamp) {
            // A paused song doesn't move, however old its report is.
            let age = age.filter(|_| playing).unwrap_or_default();
            self.base_ms = u64::from(stamp.position_ms) + age.as_millis() as u64;
            self.stamp = Some(stamp);
            self.arrived = Some(now);
        } else if new_song && self.arrived.is_none_or(|at| now.duration_since(at) > SAME_CHANGE) {
            // The position still describes the last song. This one just began.
            self.base_ms = 0;
        } else {
            // Nothing new was measured. Keep time through a pause or resume.
            self.base_ms = self.position_ms(now);
        }
        self.song = song;
        self.at = Some(now);
        self.playing = playing;
    }

    pub fn position_ms(&self, now: Instant) -> u64 {
        let ran = match self.at {
            Some(at) if self.playing => now.saturating_duration_since(at).as_millis() as u64,
            _ => 0,
        };
        self.base_ms + ran
    }

    /// The song was just moved here. The player's own report follows.
    pub fn jump(&mut self, ms: u64, now: Instant) {
        self.base_ms = ms;
        self.at = Some(now);
    }

    /// Where the lyrics are: behind the song by `delay_ms`.
    pub fn lyrics_ms(&self, delay_ms: i64, now: Instant) -> u64 {
        self.position_ms(now).saturating_add_signed(-delay_ms)
    }

    /// How long until the lyrics reach `ms`.
    pub fn until(&self, ms: u64, delay_ms: i64, now: Instant) -> Duration {
        let at = ms.saturating_add_signed(delay_ms);
        Duration::from_millis(at.saturating_sub(self.position_ms(now)).max(5))
    }

    pub fn playing(&self) -> bool {
        self.playing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn stamp(position_ms: u32, measured: i64) -> Stamp {
        Stamp { position_ms, measured }
    }

    #[test]
    fn runs_between_reports_and_follows_a_seek() {
        let start = Instant::now();
        let mut clock = Clock::default();
        clock.update(1, stamp(10_000, 5), Some(ms(400)), true, start);
        assert_eq!(clock.position_ms(start), 10_400);
        assert_eq!(clock.position_ms(start + ms(2_000)), 12_400);
        clock.update(1, stamp(90_000, 6), Some(ms(0)), true, start + ms(2_000));
        assert_eq!(clock.position_ms(start + ms(2_500)), 90_500);
    }

    #[test]
    fn a_pause_does_not_count_even_when_the_player_repeats_an_old_report() {
        let start = Instant::now();
        let mut clock = Clock::default();
        let old = stamp(10_000, 5);
        clock.update(1, old, Some(ms(0)), true, start);
        clock.update(1, old, Some(ms(1_000)), false, start + ms(1_000));
        assert_eq!(clock.position_ms(start + ms(60_000)), 11_000);
        clock.update(1, old, Some(ms(60_000)), true, start + ms(60_000));
        assert_eq!(clock.position_ms(start + ms(60_500)), 11_500);
    }

    #[test]
    fn a_jump_counts_at_once_and_the_next_report_takes_over() {
        let start = Instant::now();
        let mut clock = Clock::default();
        let old = stamp(10_000, 5);
        clock.update(1, old, Some(ms(0)), true, start);
        clock.jump(60_000, start + ms(1_000));
        // The player repeats itself before it has moved.
        clock.update(1, old, Some(ms(1_100)), true, start + ms(1_100));
        assert_eq!(clock.position_ms(start + ms(1_500)), 60_500);
        clock.update(1, stamp(60_050, 6), Some(ms(0)), true, start + ms(1_600));
        assert_eq!(clock.position_ms(start + ms(1_600)), 60_050);
    }

    #[test]
    fn a_paused_report_has_no_age() {
        let start = Instant::now();
        let mut clock = Clock::default();
        clock.update(1, stamp(30_000, 5), Some(ms(600_000)), false, start);
        assert_eq!(clock.position_ms(start + ms(5_000)), 30_000);
    }

    #[test]
    fn a_new_song_starts_at_zero_until_its_own_report() {
        let start = Instant::now();
        let mut clock = Clock::default();
        let old = stamp(200_000, 5);
        clock.update(1, old, Some(ms(0)), true, start);
        clock.update(2, old, Some(ms(9_000)), true, start + ms(9_000));
        assert_eq!(clock.position_ms(start + ms(9_500)), 500);
        // The other order: the position arrives first, then the name.
        clock.update(2, stamp(0, 9), Some(ms(0)), true, start + ms(20_000));
        clock.update(3, stamp(0, 9), Some(ms(300)), true, start + ms(20_300));
        assert_eq!(clock.position_ms(start + ms(20_300)), 300);
    }
}
