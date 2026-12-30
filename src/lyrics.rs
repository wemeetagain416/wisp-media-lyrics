//! Synced lyrics: reading the LRC format and finding the line for a moment in
//! the song.

/// Stands in for a stretch without words.
pub const REST: &str = "\u{266A}";

/// More than any song has. Bounds what a bad record can cost.
const MAX_LINES: usize = 2_000;
const MAX_LINE_BYTES: usize = 400;

/// A line too long for its place is shown in parts, paced as if it were sung
/// within this time, so a pause after it doesn't stretch the first part.
const MAX_SUNG_MS: u64 = 8_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lyrics {
    lines: Vec<(u64, String)>,
}

impl Lyrics {
    /// Reads LRC text. `None` if it has no timed words.
    pub fn parse(lrc: &str) -> Option<Self> {
        let mut offset = 0i64;
        let mut lines: Vec<(i64, String)> = Vec::new();
        for raw in lrc.lines() {
            let mut rest = raw.trim_start_matches('\u{feff}').trim();
            let mut times = Vec::new();
            while let Some((tag, after)) = rest.strip_prefix('[').and_then(|tail| tail.split_once(']')) {
                if let Some(time) = timestamp(tag) {
                    times.push(time);
                } else if let Some(value) = tag.strip_prefix("offset:") {
                    offset = value.trim().parse().unwrap_or(0);
                } else if times.is_empty() {
                    // Another tag, such as [ar:Name].
                } else {
                    // Words in brackets after the time, such as [Chorus].
                    break;
                }
                rest = after.trim_start();
            }
            if times.is_empty() {
                continue;
            }
            let words = clean(rest);
            for time in times {
                if lines.len() < MAX_LINES {
                    lines.push((time, words.clone()));
                }
            }
        }
        if lines.iter().all(|(_, words)| words.is_empty()) {
            return None;
        }
        lines.sort_by_key(|(time, _)| *time);
        // A positive offset makes the words come sooner.
        let mut lines: Vec<(u64, String)> =
            lines.into_iter().map(|(time, words)| (time.saturating_sub(offset).max(0) as u64, words)).collect();
        // Two lines at one moment, such as a translation: keep the first.
        lines.dedup_by_key(|(time, _)| *time);
        for (_, words) in &mut lines {
            if words.is_empty() {
                *words = REST.to_owned();
            }
        }
        Some(Self { lines })
    }

    /// The line being sung at `ms`; `None` before the first one.
    pub fn at(&self, ms: u64) -> Option<usize> {
        self.lines.partition_point(|(at, _)| *at <= ms).checked_sub(1)
    }

    /// When a line next starts after `ms`.
    pub fn next_after(&self, ms: u64) -> Option<u64> {
        let next = self.at(ms).map_or(0, |line| line + 1);
        self.lines.get(next).map(|(at, _)| *at)
    }

    pub fn line(&self, index: usize) -> Option<&str> {
        self.lines.get(index).map(|(_, words)| words.as_str())
    }

    /// When a line starts.
    pub fn starts(&self, index: usize) -> Option<u64> {
        self.lines.get(index).map(|(at, _)| *at)
    }

    pub fn lines(&self) -> impl ExactSizeIterator<Item = &str> {
        self.lines.iter().map(|(_, words)| words.as_str())
    }
}

/// `mm:ss`, `mm:ss.xx` or `mm:ss.xxx`, in milliseconds.
fn timestamp(tag: &str) -> Option<i64> {
    let (minutes, seconds) = tag.trim().split_once(':')?;
    let (seconds, fraction) = seconds.split_once(['.', ':']).unwrap_or((seconds, ""));
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if minutes.is_empty() || minutes.len() > 4 || seconds.is_empty() || seconds.len() > 2 {
        return None;
    }
    if !digits(minutes) || !digits(seconds) || !digits(fraction) {
        return None;
    }
    let fraction: i64 = format!("{fraction:0<3}")[..3].parse().ok()?;
    let (minutes, seconds): (i64, i64) = (minutes.parse().ok()?, seconds.parse().ok()?);
    (seconds < 60).then_some((minutes * 60 + seconds) * 1000 + fraction)
}

/// The words alone: no word-by-word times such as `<00:12.34>`, no control
/// characters, single spaces.
fn clean(words: &str) -> String {
    let mut plain = String::new();
    let mut rest = words;
    while let Some(open) = rest.find('<') {
        plain.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        match tail.split_once('>') {
            Some((tag, after)) if timestamp(tag).is_some() => rest = after,
            _ => {
                plain.push('<');
                rest = tail;
            }
        }
    }
    plain.push_str(rest);
    let mut out = String::new();
    for word in plain.split(|c: char| c.is_whitespace() || c.is_control()).filter(|word| !word.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out.truncate(out.floor_char_boundary(MAX_LINE_BYTES));
    out.trim_end().to_owned()
}

/// One step of a one-line display: a line, or part of a long one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub at_ms: u64,
    /// The lyric line this belongs to.
    pub line: usize,
    pub text: String,
}

/// A song cut into steps that fit where they are shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Steps(Vec<Step>);

impl Steps {
    /// `take` returns the words that fit in one step, and the rest.
    pub fn new(lyrics: &Lyrics, take: impl Fn(&str) -> usize) -> Self {
        let mut steps = Vec::new();
        for (line, (start, words)) in lyrics.lines.iter().enumerate() {
            let mut parts = Vec::new();
            let mut rest = words.as_str();
            while !rest.is_empty() {
                let cut = match take(rest) {
                    // Always move on, even in a place too small for a letter.
                    0 => rest.chars().next().map_or(0, char::len_utf8),
                    cut => cut,
                };
                parts.push(rest[..cut].trim_end());
                rest = rest[cut..].trim_start();
            }
            let next = lyrics.lines.get(line + 1);
            let sung = next.map_or(MAX_SUNG_MS, |(next, _)| next - start).min(MAX_SUNG_MS);
            let length = |part: &str| part.chars().count() as u64;
            let total = parts.iter().map(|part| length(part)).sum::<u64>().max(1);
            let mut before = 0;
            for part in parts {
                steps.push(Step { at_ms: start + sung * before / total, line, text: part.to_owned() });
                before += length(part);
            }
        }
        Self(steps)
    }

    /// The step at `ms`; `None` before the first line.
    pub fn at(&self, ms: u64) -> Option<usize> {
        self.0.partition_point(|step| step.at_ms <= ms).checked_sub(1)
    }

    /// When the display next changes after `ms`.
    pub fn next_after(&self, ms: u64) -> Option<u64> {
        let next = self.at(ms).map_or(0, |step| step + 1);
        self.0.get(next).map(|step| step.at_ms)
    }

    pub fn get(&self, index: usize) -> Option<&Step> {
        self.0.get(index)
    }
}

/// How many bytes of `words` fit in `width`, breaking at a space, or inside a
/// word that is wider than the place, as in Japanese or Chinese.
pub fn fit(words: &str, width: f32, measure: &dyn Fn(&str) -> f32) -> usize {
    if measure(words) <= width {
        return words.len();
    }
    // Widths only grow with more text, so look for the last break that fits.
    let last = |breaks: Vec<usize>| {
        breaks.partition_point(|&at| measure(words[..at].trim_end()) <= width).checked_sub(1).map(|i| breaks[i])
    };
    let spaces = words.char_indices().filter(|&(i, c)| i > 0 && c == ' ').map(|(i, _)| i);
    last(spaces.collect()).or_else(|| last(words.char_indices().map(|(i, _)| i).skip(1).collect())).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every line in these tests is made up.
    const SONG: &str = "[ar:Nobody]\n[00:05.00]First words here\n[00:09.50] \n[00:12.250]Last words here\n";

    /// Every letter is 10 wide.
    fn wide(text: &str) -> f32 {
        text.chars().count() as f32 * 10.0
    }

    fn whole(lyrics: &Lyrics) -> Steps {
        Steps::new(lyrics, str::len)
    }

    #[test]
    fn follows_the_song_line_by_line() {
        let lyrics = Lyrics::parse(SONG).unwrap();
        let steps = whole(&lyrics);
        let words = |ms| steps.at(ms).map(|step| steps.get(step).unwrap().text.as_str());
        assert_eq!((words(4_999), lyrics.at(4_999)), (None, None));
        assert_eq!((steps.next_after(0), lyrics.next_after(0)), (Some(5_000), Some(5_000)));
        assert_eq!(words(5_000), Some("First words here"));
        assert_eq!(words(9_500), Some(REST));
        assert_eq!(words(12_250), Some("Last words here"));
        assert_eq!((steps.at(900_000), lyrics.at(900_000)), (Some(2), Some(2)));
        assert_eq!((steps.next_after(12_250), lyrics.next_after(12_250)), (None, None));
    }

    #[test]
    fn reads_repeats_offsets_word_times_and_messy_files() {
        let lyrics = Lyrics::parse("[offset:+500]\r\n[00:10.0][00:01.5]Again <00:01.90>and\tagain\r\n").unwrap();
        assert_eq!(lyrics.at(1_000), Some(0));
        assert_eq!(lyrics.line(0), Some("Again and again"));
        assert_eq!(lyrics.next_after(1_000), Some(9_500));
        let lyrics = Lyrics::parse("\u{feff}[00:01]a <3 b\nno time\n[00:02.5][Chorus] go\n[99:99]bad").unwrap();
        assert_eq!(lyrics.line(0), Some("a <3 b"));
        assert_eq!(lyrics.line(1), Some("[Chorus] go"));
        assert_eq!(lyrics.line(2), None);
        for nothing in ["", "just words", "[00:01.00]\n[00:02.00] ", "[ar:Name]"] {
            assert_eq!(Lyrics::parse(nothing), None, "{nothing:?}");
        }
    }

    #[test]
    fn a_long_line_is_shown_in_parts_without_losing_words() {
        let line = "this is a very long made up line that could never fit in one step";
        let lyrics = Lyrics::parse(&format!("[00:10.00]{line}\n[00:14.00]next")).unwrap();
        let steps = Steps::new(&lyrics, |words| fit(words, 200.0, &wide));
        let parts: Vec<_> = steps.0.iter().filter(|step| step.line == 0).collect();
        assert!(parts.len() >= 3);
        assert_eq!(parts[0].at_ms, 10_000);
        assert!(parts.windows(2).all(|pair| pair[0].at_ms < pair[1].at_ms));
        assert!(parts.last().unwrap().at_ms < 14_000);
        let joined: Vec<_> = parts.iter().map(|step| step.text.as_str()).collect();
        assert_eq!(joined.join(" "), line);
        // A place too small for one letter still ends.
        assert!(Steps::new(&lyrics, |_| 0).0.len() > 40);
    }

    #[test]
    fn breaks_at_a_space_or_inside_a_long_word() {
        assert_eq!(fit("one two three", 100.0, &wide), 7);
        assert_eq!(fit("short", 100.0, &wide), 5);
        assert_eq!(fit(&"\u{3042}".repeat(25), 100.0, &wide), 10 * 3);
        assert_eq!(fit("abc", 5.0, &wide), 0);
    }

    #[test]
    fn huge_input_stays_bounded() {
        let lyrics = Lyrics::parse(&format!("[00:01.00]{}\n", "word ".repeat(50_000)).repeat(3)).unwrap();
        assert_eq!(lyrics.lines.len(), 1);
        assert!(lyrics.lines[0].1.len() <= MAX_LINE_BYTES);
    }
}
