//! Decides when to look lyrics up and what the lyrics card shows. No clocks,
//! threads or network here: the caller passes the time in.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::lookup::{Answer, Song};
use crate::lyrics::Lyrics;

/// A song stays on this long before its lyrics are looked up, so skipping
/// through a playlist asks for nothing. Players also report a new title and a
/// new length at slightly different times.
const SETTLE: Duration = Duration::from_millis(1_000);
/// How long the card waits for the next song's lyrics before it hides, so the
/// dock doesn't close and open between two songs.
const KEEP: Duration = Duration::from_secs(8);
/// Waits between tries when LRCLIB can't be reached.
const RETRIES: [Duration; 3] = [Duration::from_secs(15), Duration::from_secs(60), Duration::from_secs(300)];

#[derive(Default)]
enum State {
    /// No song, or no synced lyrics for it.
    #[default]
    Nothing,
    /// Look the song up at this time.
    Ask(Instant),
    Asked,
    Lyrics(Arc<Lyrics>),
}

#[derive(Default)]
pub struct Display {
    song: Option<Song>,
    state: State,
    tries: usize,
    keep_until: Option<Instant>,
}

/// What the card shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Hidden,
    /// Between songs, while the next one is looked up.
    Waiting,
    Lyrics(Arc<Lyrics>),
}

impl Display {
    pub fn play(&mut self, song: Option<Song>, now: Instant) {
        if match (&self.song, &song) {
            (Some(old), Some(new)) => old.same(new),
            (None, None) => true,
            _ => false,
        } {
            return;
        }
        let visible = self.content(now) != Content::Hidden;
        self.keep_until = match self.keep_until {
            _ if !visible || song.is_none() => None,
            Some(until) if until > now => Some(until),
            _ => Some(now + KEEP),
        };
        self.state = if song.is_some() { State::Ask(now + SETTLE) } else { State::Nothing };
        self.song = song;
        self.tries = 0;
    }

    /// The song to look up, once, when its time has come.
    pub fn take_question(&mut self, now: Instant) -> Option<Song> {
        match self.state {
            State::Ask(at) if at <= now => {
                self.state = State::Asked;
                self.song.clone()
            }
            _ => None,
        }
    }

    pub fn answer(&mut self, song: &Song, answer: Answer, now: Instant) {
        // An answer for a song that's gone.
        if !matches!(self.state, State::Asked) || self.song.as_ref() != Some(song) {
            return;
        }
        self.state = match answer {
            Answer::Found(lyrics) => State::Lyrics(lyrics),
            Answer::Missing => State::Nothing,
            Answer::Failed(wait) => match RETRIES.get(self.tries) {
                Some(&retry) => State::Ask(now + retry.max(wait)),
                None => State::Nothing,
            },
        };
        self.tries += 1;
        self.keep_until = None;
    }

    pub fn content(&self, now: Instant) -> Content {
        match &self.state {
            State::Lyrics(lyrics) => Content::Lyrics(lyrics.clone()),
            State::Ask(_) | State::Asked if self.keep_until.is_some_and(|until| now < until) => Content::Waiting,
            _ => Content::Hidden,
        }
    }

    /// Whether the song's lyrics are still being looked up.
    pub fn looking(&self) -> bool {
        matches!(self.state, State::Asked) || matches!(self.state, State::Ask(_) if self.tries == 0)
    }

    /// When something here changes on its own.
    pub fn next(&self, now: Instant) -> Option<Instant> {
        let ask = match self.state {
            State::Ask(at) => Some(at),
            _ => None,
        };
        let hide = self.keep_until.filter(|&until| until > now);
        ask.into_iter().chain(hide).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn song(title: &str) -> Song {
        Song::new(title, "Someone", "", 200_000).unwrap()
    }

    fn lyrics() -> Arc<Lyrics> {
        Arc::new(Lyrics::parse("[00:01.00]hi").unwrap())
    }

    #[test]
    fn asks_once_after_the_song_settles() {
        let start = Instant::now();
        let mut display = Display::default();
        display.play(Some(song("One")), start);
        assert_eq!(display.take_question(start + ms(500)), None);
        assert!(display.looking());
        // Skipped: the first song is never asked for.
        display.play(Some(song("Two")), start + ms(600));
        assert_eq!(display.take_question(start + ms(1_100)), None);
        assert_eq!(display.next(start + ms(1_100)), Some(start + ms(1_600)));
        assert_eq!(display.take_question(start + ms(1_600)), Some(song("Two")));
        assert_eq!(display.take_question(start + ms(1_700)), None);
        // The same song reported again, its length rounded differently.
        let mut rounded = song("Two");
        rounded.seconds += 1;
        display.play(Some(rounded), start + ms(1_800));
        display.answer(&song("Two"), Answer::Found(lyrics()), start + ms(2_000));
        assert_eq!(display.content(start + ms(2_000)), Content::Lyrics(lyrics()));
    }

    #[test]
    fn ignores_an_answer_for_the_last_song() {
        let start = Instant::now();
        let mut display = Display::default();
        display.play(Some(song("One")), start);
        display.take_question(start + SETTLE).unwrap();
        display.play(Some(song("Two")), start + ms(2_000));
        display.take_question(start + ms(3_000)).unwrap();
        display.answer(&song("One"), Answer::Found(lyrics()), start + ms(3_100));
        assert_eq!(display.content(start + ms(3_100)), Content::Hidden);
        display.answer(&song("Two"), Answer::Missing, start + ms(3_200));
        assert_eq!(display.content(start + ms(3_200)), Content::Hidden);
        assert!(!display.looking());
        assert_eq!(display.next(start + ms(3_200)), None);
    }

    #[test]
    fn stays_between_songs_but_not_forever() {
        let start = Instant::now();
        let mut display = Display::default();
        display.play(Some(song("One")), start);
        display.take_question(start + SETTLE).unwrap();
        display.answer(&song("One"), Answer::Found(lyrics()), start + SETTLE);
        display.play(Some(song("Two")), start + ms(10_000));
        assert_eq!(display.content(start + ms(10_100)), Content::Waiting);
        display.take_question(start + ms(11_000)).unwrap();
        assert_eq!(display.next(start + ms(11_000)), Some(start + ms(18_000)));
        assert_eq!(display.content(start + ms(18_000)), Content::Hidden);
        display.play(None, start + ms(19_000));
        assert_eq!(display.content(start + ms(19_000)), Content::Hidden);
    }

    #[test]
    fn retries_a_few_times_then_stops() {
        let mut now = Instant::now();
        let mut display = Display::default();
        display.play(Some(song("One")), now);
        now += SETTLE;
        for wait in [ms(15_000), ms(90_000), ms(300_000)] {
            display.take_question(now).unwrap();
            display.answer(&song("One"), Answer::Failed(if wait == ms(90_000) { wait } else { Duration::ZERO }), now);
            assert_eq!(display.next(now), Some(now + wait));
            now += wait;
        }
        display.take_question(now).unwrap();
        display.answer(&song("One"), Answer::Failed(Duration::ZERO), now);
        assert_eq!(display.next(now), None);
    }
}
