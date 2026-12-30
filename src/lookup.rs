//! Finds synced lyrics for a song on LRCLIB (https://lrclib.net), a free and
//! open lyrics database that needs no account, and keeps what it finds.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::http;
use crate::lyrics::Lyrics;

/// LRCLIB asks clients to say who they are.
const AGENT: &str =
    concat!("WispMediaLyrics/", env!("CARGO_PKG_VERSION"), " (plugin for https://github.com/SumirSeth/wisp)");
const LRCLIB: http::Server = http::Server { host: "lrclib.net", port: 443, secure: true };

/// LRCLIB's own tolerance between a song and its lyrics, in seconds.
const TOLERANCE: f64 = 2.0;
/// Songs kept on disk.
const MAX_SAVED: usize = 500;
/// How long "no lyrics" is believed. LRCLIB can find a song later.
const FORGET: Duration = Duration::from_secs(60 * 60);

/// What identifies a song.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Song {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub seconds: u32,
}

impl Song {
    /// `None` if there is too little to find the right lyrics with.
    pub fn new(title: &str, artist: &str, album: &str, duration_ms: u32) -> Option<Self> {
        let seconds = duration_ms.saturating_add(500) / 1000;
        let (title, artist) = (title.trim(), artist.trim());
        (!title.is_empty() && !artist.is_empty() && (1..=3600).contains(&seconds)).then(|| Self {
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.trim().to_owned(),
            seconds,
        })
    }

    /// Whether these are one song. Players can round its length differently.
    pub fn same(&self, other: &Self) -> bool {
        self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.seconds.abs_diff(other.seconds) <= 1
    }

    fn key(&self) -> String {
        format!("{}\n{}\n{}\n{}", self.title, self.artist, self.album, self.seconds)
    }
}

/// FNV-1a.
pub fn hash(parts: &[&str]) -> u64 {
    parts
        .iter()
        .flat_map(|part| part.bytes().chain([0xff]))
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Found(Arc<Lyrics>),
    /// No synced lyrics for this song.
    Missing,
    /// Couldn't ask. Worth another try, no sooner than this.
    Failed(Duration),
}

type Get<'a> = &'a mut dyn FnMut(&str) -> Option<http::Response>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(default)]
    duration: f64,
    #[serde(default)]
    instrumental: bool,
    synced_lyrics: Option<String>,
}

impl Record {
    fn distance(&self, song: &Song) -> f64 {
        (self.duration - f64::from(song.seconds)).abs()
    }
}

/// Asks for the exact song, then searches with a simpler title: "Song -
/// Remastered 2011" is often listed as "Song". `Ok(None)` means no lyrics.
fn find(song: &Song, get: Get) -> Result<Option<String>, Duration> {
    let exact = format!(
        "/api/get?track_name={}&artist_name={}&album_name={}&duration={}",
        encode(&song.title),
        encode(&song.artist),
        encode(&song.album),
        song.seconds
    );
    if let Some(body) = ask(get, &exact)? {
        let record: Record = serde_json::from_slice(&body).map_err(|_| Duration::ZERO)?;
        if record.instrumental {
            return Ok(None);
        }
        if let Some(lrc) = record.synced_lyrics.filter(|lrc| Lyrics::parse(lrc).is_some()) {
            return Ok(Some(lrc));
        }
    }
    let search = format!(
        "/api/search?track_name={}&artist_name={}",
        encode(simple_title(&song.title)),
        encode(first_artist(&song.artist))
    );
    let Some(body) = ask(get, &search)? else {
        return Ok(None);
    };
    let records: Vec<Record> = serde_json::from_slice(&body).map_err(|_| Duration::ZERO)?;
    Ok(records
        .into_iter()
        .filter(|record| record.distance(song) <= TOLERANCE)
        .filter(|record| record.synced_lyrics.as_deref().is_some_and(|lrc| Lyrics::parse(lrc).is_some()))
        .min_by(|a, b| a.distance(song).total_cmp(&b.distance(song)))
        .and_then(|record| record.synced_lyrics))
}

/// The body of a good answer; `None` if LRCLIB doesn't have it.
fn ask(get: Get, path: &str) -> Result<Option<Vec<u8>>, Duration> {
    let response = get(path).ok_or(Duration::ZERO)?;
    match response.status {
        200 => Ok(Some(response.body)),
        404 => Ok(None),
        429 => Err(response.retry_after.unwrap_or(Duration::from_secs(60)).max(Duration::from_secs(1))),
        _ => Err(response.retry_after.unwrap_or_default()),
    }
}

/// Percent-encodes everything but letters and digits.
fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Drops " - Remastered 2011", "(feat. Someone)" and the like.
fn simple_title(title: &str) -> &str {
    const NOTES: [&str; 11] =
        ["remaster", "feat", "ft.", "with ", "from ", "version", "edit", "mono", "stereo", "bonus", "mix"];
    let mut title = title;
    loop {
        let cut = [" - ", " (", " ["].iter().filter_map(|mark| title.rfind(mark)).max();
        match cut {
            Some(at) if at > 0 && NOTES.iter().any(|note| title[at..].to_lowercase().contains(note)) => {
                title = title[..at].trim_end();
            }
            _ => return title,
        }
    }
}

fn first_artist(artist: &str) -> &str {
    let first = artist.split([',', ';']).next().unwrap_or(artist).trim();
    if first.is_empty() { artist } else { first }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    song: String,
    synced: String,
}

/// Lyrics found before, one small file per song in the plugin's data folder.
struct Library {
    folder: Option<PathBuf>,
}

impl Library {
    fn path(&self, song: &Song) -> Option<PathBuf> {
        Some(self.folder.as_ref()?.join(format!("{:016x}.json", hash(&[&song.key()]))))
    }

    fn load(&self, song: &Song) -> Option<Lyrics> {
        let saved: Saved = serde_json::from_slice(&fs::read(self.path(song)?).ok()?).ok()?;
        (saved.song == song.key()).then(|| Lyrics::parse(&saved.synced)).flatten()
    }

    /// Best effort: a song that can't be saved is looked up again.
    fn save(&self, song: &Song, synced: &str) {
        let Some((folder, path)) = self.folder.as_ref().zip(self.path(song)) else {
            return;
        };
        let saved = Saved { song: song.key(), synced: synced.to_owned() };
        let Ok(bytes) = serde_json::to_vec(&saved) else {
            return;
        };
        let partial = path.with_extension("tmp");
        if fs::create_dir_all(folder).is_ok()
            && fs::write(&partial, bytes).is_ok()
            && fs::rename(&partial, &path).is_ok()
        {
            trim(folder, MAX_SAVED);
        }
    }
}

/// Deletes the oldest files past `keep`.
fn trim(folder: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    if files.len() > keep {
        files.sort();
        for (_, path) in &files[..files.len() - keep] {
            let _ = fs::remove_file(path);
        }
    }
}

struct Finder {
    library: Library,
    missing: HashMap<String, Instant>,
    /// LRCLIB asked us to wait until then.
    quiet_until: Option<Instant>,
}

impl Finder {
    fn answer(&mut self, song: &Song, get: Get, now: Instant) -> Answer {
        if let Some(lyrics) = self.library.load(song) {
            return Answer::Found(Arc::new(lyrics));
        }
        self.missing.retain(|_, at| now.saturating_duration_since(*at) < FORGET);
        if self.missing.contains_key(&song.key()) {
            return Answer::Missing;
        }
        if let Some(wait) =
            self.quiet_until.map(|until| until.saturating_duration_since(now)).filter(|wait| !wait.is_zero())
        {
            return Answer::Failed(wait);
        }
        match find(song, get) {
            Ok(Some(lrc)) => {
                self.library.save(song, &lrc);
                Lyrics::parse(&lrc).map_or(Answer::Missing, |lyrics| Answer::Found(Arc::new(lyrics)))
            }
            Ok(None) => {
                self.missing.insert(song.key(), now);
                Answer::Missing
            }
            Err(wait) => {
                if !wait.is_zero() {
                    self.quiet_until = Some(now + wait);
                }
                Answer::Failed(wait)
            }
        }
    }
}

/// Starts the lookup thread. Send it songs; `done` gets each answer. If songs
/// pile up, only the newest is looked up.
pub fn start(
    data: Option<PathBuf>,
    done: impl Fn(Song, Answer) + Send + 'static,
) -> std::io::Result<mpsc::Sender<Song>> {
    let (send, songs) = mpsc::channel::<Song>();
    std::thread::Builder::new().name("Wisp lyrics lookup".into()).spawn(move || {
        let mut finder = Finder {
            library: Library { folder: data.map(|data| data.join("lyrics")) },
            missing: HashMap::new(),
            quiet_until: None,
        };
        let mut get = |path: &str| http::get(&LRCLIB, AGENT, path).ok();
        while let Ok(song) = songs.recv() {
            let song = songs.try_iter().last().unwrap_or(song);
            let answer = finder.answer(&song, &mut get, Instant::now());
            done(song, answer);
        }
    })?;
    Ok(send)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song() -> Song {
        Song::new("Made Up - Remastered 2011", "Someone, Another", "Al&bum", 200_400).unwrap()
    }

    fn reply(status: u32, body: &str) -> Option<http::Response> {
        Some(http::Response { status, retry_after: None, body: body.into() })
    }

    fn finder(folder: Option<PathBuf>) -> Finder {
        Finder { library: Library { folder }, missing: HashMap::new(), quiet_until: None }
    }

    #[test]
    fn asks_for_the_exact_song_first() {
        let mut asked = Vec::new();
        let found = find(&song(), &mut |path| {
            asked.push(path.to_owned());
            reply(200, r#"{"id":1,"duration":200.0,"instrumental":false,"syncedLyrics":"[00:01.00]hi"}"#)
        });
        assert_eq!(found, Ok(Some("[00:01.00]hi".into())));
        assert_eq!(
            asked,
            [
                "/api/get?track_name=Made%20Up%20-%20Remastered%202011&artist_name=Someone%2C%20Another&album_name=Al%26bum&duration=200"
            ]
        );
    }

    #[test]
    fn then_searches_and_takes_the_closest_synced_version() {
        let mut asked = Vec::new();
        let found = find(&song(), &mut |path| {
            asked.push(path.to_owned());
            if path.starts_with("/api/get") {
                return reply(404, "{}");
            }
            reply(
                200,
                r#"[{"duration":230,"syncedLyrics":"[00:01.00]live"},{"duration":202,"syncedLyrics":"[00:01.00]close"},
                    {"duration":200,"syncedLyrics":null},{"duration":199.6,"syncedLyrics":"[00:01.00]closest"}]"#,
            )
        });
        assert_eq!(found, Ok(Some("[00:01.00]closest".into())));
        assert_eq!(asked[1], "/api/search?track_name=Made%20Up&artist_name=Someone");
    }

    #[test]
    fn instrumentals_and_wrong_lengths_have_no_lyrics() {
        let instrumental = r#"{"duration":200,"instrumental":true,"syncedLyrics":null}"#;
        assert_eq!(find(&song(), &mut |_| reply(200, instrumental)), Ok(None));
        let wrong = r#"[{"duration":260,"syncedLyrics":"[00:01.00]live"}]"#;
        let mut get = |path: &str| {
            if path.starts_with("/api/get") { reply(404, "") } else { reply(200, wrong) }
        };
        assert_eq!(find(&song(), &mut get), Ok(None));
    }

    #[test]
    fn a_busy_server_is_left_alone() {
        let mut finder = finder(None);
        let now = Instant::now();
        let mut calls = 0;
        let mut busy = |_: &str| {
            calls += 1;
            Some(http::Response { status: 429, retry_after: Some(Duration::from_secs(30)), body: Vec::new() })
        };
        assert_eq!(finder.answer(&song(), &mut busy, now), Answer::Failed(Duration::from_secs(30)));
        let other = Song::new("Other", "Someone", "", 100_000).unwrap();
        let later = now + Duration::from_secs(10);
        assert_eq!(finder.answer(&other, &mut busy, later), Answer::Failed(Duration::from_secs(20)));
        assert_eq!(calls, 1);
        // Offline, and an answer that isn't JSON, are worth a retry, not a "no".
        let after = now + Duration::from_secs(31);
        assert_eq!(finder.answer(&other, &mut |_| None, after), Answer::Failed(Duration::ZERO));
        assert_eq!(finder.answer(&other, &mut |_| reply(200, "<html>"), after), Answer::Failed(Duration::ZERO));
    }

    #[test]
    fn remembers_answers() {
        let folder = std::env::temp_dir().join(format!("wisp-lyrics-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let now = Instant::now();
        let hit = r#"{"duration":200,"syncedLyrics":"[00:01.00]hi"}"#;
        let found = finder(Some(folder.clone())).answer(&song(), &mut |_| reply(200, hit), now);
        assert!(matches!(found, Answer::Found(_)));
        // A new run reads the file. A damaged one is looked up again.
        let mut again = finder(Some(folder.clone()));
        assert_eq!(again.answer(&song(), &mut |_| panic!("asked again"), now), found);
        fs::write(again.library.path(&song()).unwrap(), "damaged").unwrap();
        assert_eq!(again.answer(&song(), &mut |_| None, now), Answer::Failed(Duration::ZERO));
        let other = Song::new("Other", "Someone", "", 100_000).unwrap();
        assert_eq!(again.answer(&other, &mut |_| reply(404, ""), now), Answer::Missing);
        assert_eq!(again.answer(&other, &mut |_| panic!("asked again"), now), Answer::Missing);
        for i in 0..5 {
            fs::write(folder.join(format!("{i}.json")), "x").unwrap();
        }
        trim(&folder, 3);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 3);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn simplifies_only_what_is_safe() {
        for (title, simple) in [
            ("Song - Remastered 2011", "Song"),
            ("Song (feat. Someone) - Radio Edit", "Song"),
            ("Song [Live Version]", "Song"),
            ("Song (Part Two)", "Song (Part Two)"),
            ("(With Brackets)", "(With Brackets)"),
            ("Up - Down", "Up - Down"),
        ] {
            assert_eq!(simple_title(title), simple);
        }
        assert_eq!(Song::new("Title", "", "", 1_000), None);
        assert_eq!(Song::new("Title", "Artist", "", 0), None);
    }
}
