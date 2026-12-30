//! Wisp's Media plugin with a second dock card that follows the lyrics.
//! Based on the Media plugin from https://github.com/SumirSeth/wisp-plugins.

// Clippy misses that ours is const already.
#![allow(clippy::missing_const_for_thread_local)]

mod clock;
mod display;
mod fonts;
mod http;
mod lookup;
mod lyrics;
mod marker;
mod media_source;
mod scrub;
mod ui;
use std::io;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use clock::Clock;
use display::{Content, Display};
use lookup::Song;
use lyrics::{Lyrics, REST, Steps};
use media_source::Picture;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use wisp_plugin_api::{
    self as api, Action, Art, Button, Buttons, Card, CardLayout, DockView, HoverCard, HoverRow, Icon, Menu, MenuItem,
    Message, Section, SettingValue, Swipe, SwipeKind, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "media-lyrics@wemeetagain416";
const PLAY: u16 = 1;
const PAUSE: u16 = 2;
const PREVIOUS: u16 = 3;
const NEXT: u16 = 4;

/// A click on a lyrics card: the window with all of them.
const OPEN: u16 = 5;

/// The lyrics card's place in the manifest's section list.
const LYRICS: Section = Section::new(1).unwrap();
/// The steps of the width setting.
const WIDTHS: usize = 4;
/// The room for text on a plain card without a picture, in DIPs, less a hair.
const CELL: f32 = 145.0;
/// Wisp's size for a card, less the gap around its highlight, and for a button.
/// Buttons stand right after their card, with no divider, so blank ones make
/// room for a longer line.
const CARD: f32 = 152.0;
const BUTTON: f32 = 28.0;
/// The icon the wide card starts with.
const MARKER: u16 = 1;
/// The room for the current line in the hover card.
const HOVER: f32 = 226.0;
/// Wisp drops a plugin that sends more than 32 views a second, and one change
/// here can send four.
const MIN_GAP: Duration = Duration::from_millis(150);
/// Lines shown around the current one in the lyrics hover card.
const BEFORE: usize = 2;
const AFTER: usize = 3;

/// The dock's shape, from the `layout` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Layout {
    #[default]
    Full,
    Compact,
    /// The cover and the buttons, without the room for a title.
    Slim,
}

/// Which lines show, from the `style` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lines {
    /// The current line alone.
    One,
    /// The current line, and the next one smaller below it.
    #[default]
    Next,
    /// The lines before and after too. Only the floating bar has room.
    Carousel,
}

/// User settings, applied as snapshots from Wisp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Options {
    layout: Layout,
    lines: Lines,
    /// The floating bar over the dock, instead of cards in it.
    floating: bool,
    /// How wide the lyrics are, from 1 to `WIDTHS`.
    width: usize,
    spotify_only: bool,
    /// Shows lyrics this much later, or earlier when negative.
    delay_ms: i64,
    /// Wisp's popup when the pointer rests on a card.
    popup: bool,
    /// The room for a wide card couldn't be found in the dock, so it is plain.
    plain: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            layout: Layout::Full,
            lines: Lines::Next,
            floating: false,
            width: 1,
            spotify_only: false,
            delay_ms: 0,
            popup: true,
            plain: false,
        }
    }
}

impl Options {
    /// Whether the dock card is wider than Wisp's own.
    fn wide(&self) -> bool {
        !self.floating && self.width > 1 && !self.plain
    }

    /// The blank buttons that make a wide card's room.
    fn blanks(&self) -> usize {
        2 * (self.width - 1)
    }

    /// Applies a full snapshot, reporting whether anything changed.
    fn apply(&mut self, settings: &api::Settings) -> bool {
        let before = *self;
        self.plain = false;
        for (key, value) in settings.iter() {
            match (key, value) {
                ("layout", SettingValue::Text(choice)) => {
                    self.layout = match choice.as_str() {
                        "compact" => Layout::Compact,
                        "slim" => Layout::Slim,
                        _ => Layout::Full,
                    };
                }
                ("style", SettingValue::Text(choice)) => {
                    (self.floating, self.lines) = match choice.as_str() {
                        "dock-one" => (false, Lines::One),
                        "bar-one" => (true, Lines::One),
                        "bar-next" => (true, Lines::Next),
                        "carousel" => (true, Lines::Carousel),
                        _ => (false, Lines::Next),
                    };
                }
                ("width", SettingValue::Text(choice)) => {
                    self.width = choice.as_str().parse().unwrap_or(1).clamp(1, WIDTHS);
                }
                ("players", SettingValue::Text(choice)) => {
                    self.spotify_only = choice.as_str() == "spotify";
                }
                ("popup", SettingValue::Toggle(on)) => self.popup = *on,
                ("delay", SettingValue::Number(delay)) => {
                    self.delay_ms = (*delay).clamp(-3_000, 3_000);
                }
                _ => {}
            }
        }
        *self != before
    }
}

#[allow(clippy::large_enum_variant)] // The input queue has a fixed capacity.
enum Event {
    Changed,
    Lyrics(Song, lookup::Answer),
    /// From the plugin's own windows.
    Told(ui::Tell),
    Request(Message),
    Disconnected,
}

/// How long the last song stays after its player goes quiet. Browsers and
/// playlists report nothing, or a song without a name, between two songs.
const HOLD: Duration = Duration::from_secs(3);

/// The song on show, kept through the gap before the next one.
#[derive(Default)]
struct Shown {
    state: Option<media_source::State>,
    /// When a gap ends and what the player reports counts again.
    until: Option<Instant>,
}

impl Shown {
    /// Reports whether `next` is on show now, rather than held back by a gap.
    fn update(&mut self, next: Option<media_source::State>, now: Instant) -> bool {
        let named = next.as_ref().is_some_and(|next| !next.track.title.is_empty() || !next.track.artist.is_empty());
        if !named && self.state.is_some() && now < *self.until.get_or_insert(now + HOLD) {
            return false;
        }
        self.state = next;
        self.until = None;
        true
    }

    /// The time left in a gap.
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.until.map(|until| until.saturating_duration_since(now))
    }
}

struct Apartment;

impl Apartment {
    fn init() -> windows::core::Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Wisp starts this companion with --pipe <name> [--data <path>]";
    let (Some(flag), Some(name)) = (args.next(), args.next()) else {
        return Err(usage.into());
    };
    let data = match (args.next(), args.next(), args.next()) {
        (None, None, None) => None,
        (Some(key), Some(path), None) if key == "--data" => Some(PathBuf::from(path)),
        _ => return Err(usage.into()),
    };
    if flag != "--pipe" || !name.to_string_lossy().starts_with(r"\\.\pipe\wisp-plugin-") {
        return Err("Expected a local Wisp plugin pipe".into());
    }
    run(wisp_plugin_pipe::Pipe::open(&name)?, data)
}

fn read_message(mut input: impl io::Read) -> io::Result<Message> {
    let mut frame = [0; api::HEADER + api::MAX_FRAME];
    let (header, payload) = frame.split_first_chunk_mut::<{ api::HEADER }>().unwrap();
    input.read_exact(header)?;
    let len = api::payload_len(*header).map_err(io::Error::other)?;
    input.read_exact(&mut payload[..len])?;
    api::decode(&frame[..api::HEADER + len]).map_err(io::Error::other)
}

fn write_message(message: &Message, mut output: impl io::Write) -> io::Result<()> {
    let mut frame = [0; api::HEADER + api::MAX_FRAME];
    let len = api::encode(message, &mut frame).map_err(io::Error::other)?;
    output.write_all(&frame[..len])
}

fn run(mut pipe: wisp_plugin_pipe::Pipe, data: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let tick = || started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let mut connection = Plugin::connected(5_000);
    let init = read_message(&mut pipe)?;
    let PluginEvent::Initialize(id) = connection.received(tick(), 5_000, ID, init)? else {
        return Err("Unexpected Wisp plugin handshake".into());
    };
    let (send, events) = mpsc::sync_channel(8);
    let reader = pipe.reader()?;
    let incoming = send.clone();
    let input = std::thread::Builder::new().name("Wisp media input".into()).spawn(move || {
        if let Ok(mut input) = reader.open() {
            while let Ok(request) = read_message(&mut input) {
                if incoming.send(Event::Request(request)).is_err() {
                    return;
                }
            }
        }
        let _ = incoming.send(Event::Disconnected);
    })?;

    let result = serve(&mut pipe, &mut connection, id, data, send, &events, tick);
    connection.close(tick());
    drop(events);
    pipe.stop();
    let _ = input.join();
    result
}

/// What is playing. The tests stand in for Windows here.
trait Player {
    fn snapshot(&mut self) -> Option<media_source::State>;
    fn action(&mut self, action: media_source::Action) -> bool;
    fn seek(&mut self, position_ms: u64) -> bool;
}

impl Player for media_source::Media {
    fn snapshot(&mut self) -> Option<media_source::State> {
        media_source::Media::snapshot(self)
    }

    fn action(&mut self, action: media_source::Action) -> bool {
        media_source::Media::action(self, action).unwrap_or(false)
    }

    fn seek(&mut self, position_ms: u64) -> bool {
        media_source::Media::seek(self, position_ms).unwrap_or(false)
    }
}

fn serve(
    mut pipe: &mut wisp_plugin_pipe::Pipe,
    connection: &mut Plugin,
    id: api::Number,
    data: Option<PathBuf>,
    send: mpsc::SyncSender<Event>,
    events: &mpsc::Receiver<Event>,
    tick: impl Fn() -> u64,
) -> Result<(), Box<dyn std::error::Error>> {
    write_message(&connection.reply(tick(), id, true)?, &mut pipe)?;
    // Handshake readiness should not depend on how soon a media app responds.
    write_message(&connection.view(None)?, &mut pipe)?;
    write_message(&connection.register_icon(MARKER, marker::image()?)?, &mut pipe)?;
    let _apartment = Apartment::init()?;
    let answers = send.clone();
    let clicks = send.clone();
    let screen = Screen {
        fonts: fonts::Fonts::new()?,
        ui: ui::Ui::start(data.clone(), move |tell| {
            // Only the steps of a drag may get lost: another follows.
            if matches!(tell, ui::Tell::Scrub(Some(_))) {
                let _ = clicks.try_send(Event::Told(tell));
            } else {
                let _ = clicks.send(Event::Told(tell));
            }
        }),
    };
    let songs = lookup::start(data, move |song, answer| {
        let _ = answers.send(Event::Lyrics(song, answer));
    })?;
    let changed = Arc::new(AtomicBool::new(false));
    let media = media_source::Media::new({
        let changed = changed.clone();
        move || {
            if !changed.swap(true, Ordering::AcqRel) {
                let _ = send.try_send(Event::Changed);
            }
        }
    })?;
    follow(pipe, connection, media, screen, &songs, events, &changed, tick)
}

/// The plugin's fonts and windows. The tests stand in for these too.
trait Windows {
    fn width(&self, text: &str, size: f32, bold: bool) -> f32;
    fn update(&self, scene: ui::Scene);
    /// Opens the window with all the lyrics. False if there is none.
    fn open(&self) -> bool;
}

struct Screen {
    fonts: fonts::Fonts,
    ui: Option<ui::Ui>,
}

impl Windows for Screen {
    fn width(&self, text: &str, size: f32, bold: bool) -> f32 {
        self.fonts.format(size, bold).map_or(0.0, |format| self.fonts.width(text, &format))
    }

    fn update(&self, scene: ui::Scene) {
        if let Some(ui) = &self.ui {
            ui.update(scene);
        }
    }

    fn open(&self) -> bool {
        self.ui.as_ref().map(ui::Ui::open).is_some()
    }
}

/// The lyrics cut into steps that fit a plain card.
struct Cut {
    lyrics: Arc<Lyrics>,
    steps: Steps,
}

fn title_width(windows: &impl Windows) -> impl Fn(&str) -> f32 {
    |text: &str| windows.width(text, 12.5, true)
}

fn small_width(windows: &impl Windows) -> impl Fn(&str) -> f32 {
    |text: &str| windows.width(text, 11.0, false)
}

/// The dock cards last sent to Wisp.
#[derive(Default)]
struct Published {
    media: Option<DockView>,
    lyrics: Option<Box<DockView>>,
    /// When the lyrics last changed.
    at: Option<Instant>,
}

/// Follows the player until Wisp disconnects.
#[allow(clippy::too_many_arguments)]
fn follow(
    pipe: &mut impl io::Write,
    connection: &mut Plugin,
    mut media: impl Player,
    windows: impl Windows,
    songs: &mpsc::Sender<Song>,
    events: &mpsc::Receiver<Event>,
    changed: &AtomicBool,
    tick: impl Fn() -> u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut options = Options::default();
    let mut shown = Shown::default();
    let mut clock = Clock::default();
    let mut display = Display::default();
    let mut published = Published::default();
    let mut cut: Option<Cut> = None;
    let mut look = Look::default();
    // Where the bar in the popup is being dragged to, and in which song.
    let mut held: Option<(u64, u64)> = None;
    changed.store(true, Ordering::Release);
    let mut refresh = true;
    loop {
        if changed.swap(false, Ordering::AcqRel) {
            let now = Instant::now();
            if shown.update(media.snapshot(), now)
                && let Some(state) = &shown.state
            {
                clock.update(track_id(state), state.stamp, state.age, state.playing, now);
            }
            refresh = true;
        }
        let now = Instant::now();
        if refresh {
            refresh = false;
            display.play(shown.state.as_ref().and_then(|state| song(state, options)), now);
            held = held.filter(|(song, _)| shown.state.as_ref().is_some_and(|state| track_id(state) == *song));
            let held = held.map(|(_, ms)| ms);
            publish(&mut shown.state, &clock, held, options, &mut published.media, connection, &mut *pipe)?;
        }
        if let Some(song) = display.take_question(now) {
            let _ = songs.send(song);
        }
        let content = display.content(now);
        windows.update(scene(&shown.state, &clock, &display, &content, options, &look));
        if options.floating {
            cut = None;
        } else if let Content::Lyrics(lyrics) = &content
            && cut.as_ref().is_none_or(|cut| !Arc::ptr_eq(&cut.lyrics, lyrics))
        {
            let measure = title_width(&windows);
            cut = Some(Cut {
                lyrics: lyrics.clone(),
                steps: Steps::new(lyrics, |words| lyrics::fit(words, CELL, &measure)),
            });
        }
        let wake = publish_lyrics(
            &shown.state,
            &clock,
            &content,
            cut.as_ref(),
            options,
            &windows,
            &mut published,
            connection,
            &mut *pipe,
        )?;

        let now = Instant::now();
        let gap = shown.wait(now);
        let next = [display.next(now), wake].into_iter().flatten().min();
        let next = next.map(|at| at.saturating_duration_since(now));
        let event = match [gap, next].into_iter().flatten().min() {
            None => events.recv().ok(),
            Some(wait) => match events.recv_timeout(wait) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // The gap is over: ask the player once more.
                    if shown.wait(Instant::now()).is_some_and(|left| left.is_zero()) {
                        changed.store(true, Ordering::Release);
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            },
        };
        let request = match event {
            None | Some(Event::Disconnected) => return Ok(()),
            Some(Event::Changed) => continue,
            Some(Event::Lyrics(song, answer)) => {
                display.answer(&song, answer, Instant::now());
                continue;
            }
            Some(Event::Told(ui::Tell::NoRoom)) => {
                options.plain = true;
                continue;
            }
            Some(Event::Told(ui::Tell::Scrub(ms))) => {
                held = shown.state.as_ref().map(track_id).zip(ms);
                refresh = true;
                continue;
            }
            Some(Event::Told(ui::Tell::Drop(ms))) => {
                // Not in a song that began meanwhile.
                if held.take().is_none_or(|(song, _)| shown.state.as_ref().is_some_and(|state| track_id(state) == song))
                    && media.seek(ms)
                {
                    clock.jump(ms, Instant::now());
                }
                refresh = true;
                continue;
            }
            Some(Event::Told(ui::Tell::Seek(ms))) => {
                // The line's time in the song, whose lyrics may run late.
                let ms = ms.saturating_add_signed(options.delay_ms);
                if media.seek(ms) {
                    clock.jump(ms, Instant::now());
                    refresh = true;
                }
                continue;
            }
            Some(Event::Request(request)) => request,
        };
        let now = tick();
        match connection.received(now, now.saturating_add(2_000), ID, request)? {
            PluginEvent::Activate { section, id, action, current: fresh } => {
                let accepted = if section == Section::FIRST {
                    fresh
                        && published.media.as_ref().is_some_and(|view| view.has_action(Action::Plugin(action)))
                        && action_from_id(action).is_some_and(|action| media.action(action))
                } else {
                    // The line can change under the pointer. It opens the same window.
                    action == OPEN && windows.open()
                };
                write_message(&connection.reply(tick(), id, accepted)?, &mut *pipe)?;
            }
            PluginEvent::Settings(settings) => {
                refresh = options.apply(&settings);
            }
            PluginEvent::Environment(environment) => {
                look = Look { dark: environment.dark, accent: environment.accent, still: environment.reduced_motion };
            }
            PluginEvent::Scroll { id, .. }
            | PluginEvent::TileActivate { id, .. }
            | PluginEvent::NotificationActivate { id, .. }
            | PluginEvent::ClockActivate { id, .. }
            | PluginEvent::OpenResult { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut *pipe)?;
            }
            PluginEvent::Shortcut { id, .. } => {
                write_message(&connection.shortcut_reply(tick(), id)?, &mut *pipe)?;
            }
            PluginEvent::Query { id, .. } => {
                write_message(
                    &Message::V01(api::Route::Results { id, done: true, items: api::LauncherItems::default() }),
                    &mut *pipe,
                )?;
            }
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
    }
}

/// How Wisp looks, for the plugin's own windows.
struct Look {
    dark: bool,
    accent: [u8; 3],
    still: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self { dark: true, accent: [76, 194, 255], still: false }
    }
}

fn scene(
    state: &Option<media_source::State>,
    clock: &Clock,
    display: &Display,
    content: &Content,
    options: Options,
    look: &Look,
) -> ui::Scene {
    let track = state.as_ref().map(|state| &state.track);
    ui::Scene {
        title: track.map_or_else(String::new, |track| text(&track.title, 400)),
        artist: track.map_or_else(String::new, |track| text(&track.artist, 400)),
        lyrics: match content {
            Content::Lyrics(lyrics) => Some(lyrics.clone()),
            _ => None,
        },
        looking: display.looking() && state.is_some(),
        can_seek: state.as_ref().is_some_and(|state| state.can_seek),
        bar_in_popup: state.as_ref().filter(|state| options.popup && state.can_seek && state.duration_ms > 0).map(
            |state| scrub::Bar {
                duration_ms: state.duration_ms.into(),
                cover: matches!(state.track.picture, Some(Picture::Art(_))),
                lines: popup_lines(state).count(),
            },
        ),
        clock: clock.clone(),
        delay_ms: options.delay_ms,
        bar: options.floating.then(|| (options.lines, [340.0, 500.0, 680.0, 900.0][options.width - 1])),
        card: (options.wide() && *content != Content::Hidden)
            .then(|| (options.lines, CARD + BUTTON * options.blanks() as f32)),
        dark: look.dark,
        accent: look.accent,
        still: look.still,
    }
}

fn track_id(state: &media_source::State) -> u64 {
    lookup::hash(&[&state.track.title, &state.track.artist, &state.track.album])
}

/// The song to find lyrics for, if this player's lyrics are wanted.
fn song(state: &media_source::State, options: Options) -> Option<Song> {
    let track = &state.track;
    let wanted = !track.video && (!options.spotify_only || state.app_id.to_ascii_lowercase().contains("spotify"));
    wanted.then(|| Song::new(&track.title, &track.artist, &track.album, state.duration_ms)).flatten()
}

fn publish(
    state: &mut Option<media_source::State>,
    clock: &Clock,
    held: Option<u64>,
    options: Options,
    current: &mut Option<DockView>,
    connection: &mut Plugin,
    pipe: impl io::Write,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(state) = state.as_mut().filter(|state| state.duration_ms > 0) {
        state.position_ms = clock.position_ms(Instant::now()).min(state.duration_ms.into()) as u32;
    }
    let next = state.as_ref().map(|state| view(state, held, options)).transpose()?;
    if next != *current {
        write_message(&connection.view(next.clone())?, pipe)?;
        *current = next;
    }
    Ok(())
}

/// Brings the lyrics card up to date, and returns when to look at it again.
#[allow(clippy::too_many_arguments)]
fn publish_lyrics(
    state: &Option<media_source::State>,
    clock: &Clock,
    content: &Content,
    cut: Option<&Cut>,
    options: Options,
    windows: &impl Windows,
    published: &mut Published,
    connection: &mut Plugin,
    pipe: impl io::Write,
) -> Result<Option<Instant>, Box<dyn std::error::Error>> {
    let now = Instant::now();
    let position = clock.lyrics_ms(options.delay_ms, now);
    // Lyrics cut for the last song don't count.
    let cut = cut.filter(|cut| matches!(content, Content::Lyrics(lyrics) if Arc::ptr_eq(lyrics, &cut.lyrics)));
    let next = match state {
        Some(state) if !options.floating && *content != Content::Hidden => {
            Some(Box::new(lyrics_view(state, cut, position, options, windows)?))
        }
        _ => None,
    };
    if next != published.lyrics {
        if let Some(ready) = published.at.map(|at| at + MIN_GAP).filter(|ready| *ready > now) {
            return Ok(Some(ready));
        }
        write_message(&connection.section_view(LYRICS, next.as_deref().cloned())?, pipe)?;
        published.lyrics = next;
        published.at = Some(now);
    }
    Ok(cut
        .filter(|_| clock.playing())
        .and_then(|cut| cut.steps.next_after(position))
        .map(|at| now + clock.until(at, options.delay_ms, now)))
}

/// The lyrics card: the current line and, if wanted, the next one below it. A
/// wide card is only the room for them: `ui` writes the lines there.
fn lyrics_view(
    state: &media_source::State,
    cut: Option<&Cut>,
    position: u64,
    options: Options,
    windows: &impl Windows,
) -> Result<DockView, api::Error> {
    let at = cut.and_then(|cut| cut.steps.at(position));
    let words =
        |step: Option<usize>| cut.zip(step).and_then(|(cut, step)| cut.steps.get(step)).map(|step| step.text.as_str());
    // Wisp has no empty text.
    let row = |words: &str| {
        let words = text(words, api::MAX_TITLE);
        Text::new(if words.is_empty() { "\u{a0}" } else { &words })
    };
    let (title, subtitle) = if options.wide() {
        (row("")?, None)
    } else {
        let next = || words(Some(at.map_or(0, |at| at + 1))).unwrap_or("");
        (row(words(at).unwrap_or(REST))?, (options.lines == Lines::Next).then(|| row(next())).transpose()?)
    };
    let card = Card {
        title,
        subtitle,
        app: None,
        art: None,
        icon: options.wide().then_some(Icon::Custom(MARKER)),
        action: Some(Action::Plugin(OPEN)),
        scroll: None,
        swipe: None,
        graph: None,
        layout: CardLayout::Full,
        indicator: false,
    };
    let mut menu = Menu::default();
    menu.push(menu_item("Show all lyrics", Icon::Note, OPEN, true)?)?;
    menu.push(MenuItem::default())?;
    let mut view = DockView::card_only(Text::new("Lyrics")?, card, menu);
    if options.wide() {
        let mut buttons = Buttons::default();
        for _ in 0..options.blanks() {
            buttons.push(Button {
                icon: Icon::Label(Text::new("\u{a0}")?),
                action: Some(Action::Plugin(OPEN)),
                ..Button::default()
            })?;
        }
        let card = view.card.take();
        view = DockView::new(view.tooltip, buttons, view.menu)?;
        view.card = card;
    }
    if options.popup {
        view.hover = Some(lyrics_hover(state, cut, at, windows)?);
    } else {
        view.tooltip = no_popup()?;
    }
    Ok(view)
}

/// Wisp trims a tooltip and shows none that is blank.
fn no_popup() -> Result<Text<{ api::MAX_TOOLTIP }>, api::Error> {
    Text::new("\u{a0}")
}

/// The lines around the current one.
fn lyrics_hover(
    state: &media_source::State,
    cut: Option<&Cut>,
    at: Option<usize>,
    windows: &impl Windows,
) -> Result<HoverCard, api::Error> {
    let label = |value: &str| Text::new(&text(value, api::MAX_LABEL));
    let mut hover = HoverCard::new(label(&state.track.title).or_else(|_| Text::new("Lyrics"))?);
    let Some(cut) = cut else {
        return Ok(hover);
    };
    let current = at.and_then(|at| cut.steps.get(at)).map(|step| step.line);
    let line = |index: usize| cut.lyrics.line(index).and_then(|words| label(words).ok());
    if let Some(current) = current {
        for text in (current.saturating_sub(BEFORE)..current).filter_map(line) {
            hover.push(HoverRow::Line { text })?;
        }
    }
    let words = current.and_then(|line| cut.lyrics.line(line)).unwrap_or(REST);
    let first = lyrics::fit(words, HOVER, &small_width(windows));
    for part in [&words[..first], &words[first..]] {
        if let Ok(text) = label(part) {
            hover.push(HoverRow::IconText { icon: Icon::Note, text })?;
        }
    }
    // The first line to come: after the current one, or the song's first.
    let after = current.map_or(0, |line| line + 1);
    for text in (after..after + AFTER).filter_map(line) {
        hover.push(HoverRow::Line { text })?;
    }
    Ok(hover)
}

fn text(value: &str, max: usize) -> String {
    let mut clean: String = value
        .chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| if matches!(ch, '\u{2028}' | '\u{2029}') { ' ' } else { ch })
        .collect();
    clean.truncate(clean.floor_char_boundary(max));
    clean.trim().to_owned()
}

/// The artist and album, as far as they are known.
fn popup_lines(state: &media_source::State) -> impl Iterator<Item = Text<{ api::MAX_LABEL }>> {
    [&state.track.artist, &state.track.album]
        .into_iter()
        .filter_map(|value| Text::optional(&text(value, api::MAX_LABEL)))
}

/// `held` is where the bar in the popup is being dragged to.
fn view(state: &media_source::State, held: Option<u64>, options: Options) -> Result<DockView, api::Error> {
    let (title, artist) = (text(&state.track.title, api::MAX_TITLE), text(&state.track.artist, api::MAX_TITLE));
    let tooltip = match (title.as_str(), artist.as_str()) {
        ("", "") => "Now playing".to_owned(),
        (title, "") => title.to_owned(),
        ("", artist) => artist.to_owned(),
        (title, artist) => format!("{title} \u{2014} {artist}"),
    };
    let (title, subtitle) = match (Text::new(&title), Text::new(&artist)) {
        (Ok(title), artist) => (title, artist.ok()),
        (Err(_), Ok(artist)) => (artist, None),
        (Err(_), Err(_)) => (Text::new("Now playing")?, None),
    };
    let (icon, toggle) = if state.playing { (Icon::Pause, PAUSE) } else { (Icon::Play, PLAY) };
    let compact = options.layout == Layout::Compact;
    let slim = options.layout == Layout::Slim;
    let card = Card {
        title,
        subtitle,
        // A logo in place of art is often the browser's, not the site's, so
        // the card shows its music note instead of either.
        app: (state.track.picture != Some(Picture::Logo))
            .then(|| Text::optional(&text(&state.app_id, api::MAX_APP_ID)))
            .flatten(),
        art: match &state.track.picture {
            Some(Picture::Art(rgb)) => Art::new(media_source::ART as usize, rgb).ok(),
            _ => None,
        },
        icon: None,
        action: if compact { state.can_toggle.then_some(Action::Plugin(toggle)) } else { Some(Action::OpenNow) },
        scroll: None,
        swipe: if compact { compact_swipe(state) } else { None },
        graph: None,
        layout: if compact || slim { CardLayout::Compact } else { CardLayout::Full },
        indicator: compact && state.playing,
    };
    let mut menu = Menu::default();
    if compact {
        menu.push(menu_item("Previous", Icon::Previous, PREVIOUS, state.can_previous)?)?;
        menu.push(menu_item("Next", Icon::Next, NEXT, state.can_next)?)?;
        menu.push(MenuItem::Separator)?;
    }
    menu.push(MenuItem::default())?;
    let hover_title = Text::new(&text(&state.track.title, api::MAX_LABEL)).or_else(|_| Text::new("Now playing"))?;
    let mut hover = HoverCard::new(hover_title);
    for line in popup_lines(state) {
        hover.push(HoverRow::Line { text: line })?;
    }
    if state.duration_ms > 0 {
        hover.push(HoverRow::Timeline {
            position_ms: held.map_or(state.position_ms, |ms| ms as u32).min(state.duration_ms),
            duration_ms: state.duration_ms,
            playing: state.playing && held.is_none(),
        })?;
    }
    let tooltip = Text::new(&text(&tooltip, api::MAX_TOOLTIP))?;
    let mut view = if compact {
        DockView::card_only(tooltip, card, menu)
    } else {
        let mut buttons = Buttons::default();
        for (icon, action, allowed) in [
            (Icon::Previous, PREVIOUS, state.can_previous),
            (icon, toggle, state.can_toggle),
            (Icon::Next, NEXT, state.can_next),
        ] {
            buttons.push(Button {
                icon,
                action: allowed.then_some(Action::Plugin(action)),
                scroll: None,
                badge: None,
                graph: None,
            })?;
        }
        let mut view = DockView::new(tooltip, buttons, menu)?;
        view.card = Some(card);
        view
    };
    if options.popup {
        view.hover = Some(hover);
    } else {
        view.tooltip = no_popup()?;
    }
    Ok(view)
}

fn menu_item(label: &str, icon: Icon, action: u16, enabled: bool) -> Result<MenuItem, api::Error> {
    Ok(MenuItem::Item {
        label: Text::new(label)?,
        icon: Some(icon),
        action: Action::Plugin(action),
        checked: false,
        disabled: !enabled,
    })
}

/// The skips a compact card offers, only for the actions the session allows.
fn compact_swipe(state: &media_source::State) -> Option<Swipe> {
    let swipe = Swipe {
        previous: state.can_previous.then_some(PREVIOUS),
        next: state.can_next.then_some(NEXT),
        kind: SwipeKind::Tracks,
    };
    (swipe.previous.is_some() || swipe.next.is_some()).then_some(swipe)
}

fn action_from_id(id: u16) -> Option<media_source::Action> {
    use media_source::Action::*;
    match id {
        PLAY => Some(Play),
        PAUSE => Some(Pause),
        PREVIOUS => Some(Previous),
        NEXT => Some(Next),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_with_unicode_line_breaks_does_not_invalidate_the_view() {
        let mut state = fixture();
        Arc::get_mut(&mut state.track).unwrap().title = "Track\u{2028}name".into();
        let dock = view(&state, None, Options::default()).unwrap();
        assert_eq!(dock.card.unwrap().title.as_str(), "Track name");
    }

    #[test]
    fn a_gap_between_songs_keeps_the_last_one_until_the_next() {
        let title = |shown: &Shown| shown.state.as_ref().map(|state| state.track.title.clone());
        let song = |title: &str| {
            let mut state = fixture();
            let track = Arc::get_mut(&mut state.track).unwrap();
            track.title = title.into();
            track.artist.clear();
            Some(state)
        };
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut shown = Shown::default();
        shown.update(None, start);
        assert!(shown.state.is_none() && shown.wait(start).is_none());

        shown.update(song("One"), start);
        // Several reports in one gap share its end.
        shown.update(None, after(100));
        shown.update(song(""), after(1_500));
        assert_eq!(title(&shown).as_deref(), Some("One"));
        assert_eq!(shown.wait(after(1_500)), Some(Duration::from_millis(1_600)));
        shown.update(song("Two"), after(1_600));
        assert_eq!(title(&shown).as_deref(), Some("Two"));
        assert!(shown.wait(after(1_600)).is_none());

        // A player that stays quiet leaves, and one without names still shows.
        shown.update(None, after(2_000));
        shown.update(None, after(5_000));
        assert!(shown.state.is_none() && shown.wait(after(5_000)).is_none());
        shown.update(song(""), after(6_000));
        assert_eq!(title(&shown).as_deref(), Some(""));
    }

    fn fixture() -> media_source::State {
        media_source::State {
            track: Arc::new(media_source::Track {
                title: "Track".into(),
                artist: "Artist name".into(),
                album: "Album name".into(),
                picture: None,
                video: false,
            }),
            position_ms: 83_400,
            duration_ms: 225_000,
            stamp: clock::Stamp { position_ms: 83_400, measured: 1 },
            age: None,
            app_id: "fixture.exe".into(),
            playing: true,
            can_toggle: true,
            can_next: true,
            can_previous: true,
            can_seek: true,
        }
    }

    #[test]
    fn options_apply_snapshots() {
        let mut options = Options::default();
        assert_eq!(options.layout, Layout::Full);
        let mut settings = api::Settings::default();
        settings.push("layout", SettingValue::text("compact").unwrap()).unwrap();
        assert!(options.apply(&settings));
        assert_eq!(options.layout, Layout::Compact);
        assert!(!options.apply(&settings));
        let mut settings = api::Settings::default();
        settings.push("layout", SettingValue::text("full").unwrap()).unwrap();
        assert!(options.apply(&settings));
        assert_eq!(options.layout, Layout::Full);
    }

    #[test]
    fn compact_view_is_one_slot_with_toggle_and_menu_track_controls() {
        let state = fixture();
        let compact = view(&state, None, Options { layout: Layout::Compact, ..Options::default() }).unwrap();
        let card = compact.card.as_ref().unwrap();
        assert_eq!(card.layout, CardLayout::Compact);
        assert!(card.indicator);
        assert_eq!(card.action, Some(Action::Plugin(PAUSE)));
        assert_eq!(card.scroll, None);
        assert_eq!(card.swipe, Some(Swipe { previous: Some(PREVIOUS), next: Some(NEXT), kind: SwipeKind::Tracks }));
        assert!(compact.buttons().is_empty());
        assert_eq!(compact.scroll_at(0), None);
        assert!(compact.has_action(Action::Plugin(PAUSE)));
        let items: Vec<_> = compact.menu.iter().collect();
        assert_eq!(items.len(), 4);
        assert!(matches!(
            items[0],
            MenuItem::Item { label, icon: Some(Icon::Previous), action: Action::Plugin(PREVIOUS), disabled: false, .. }
                if label.as_str() == "Previous"
        ));
        assert!(matches!(
            items[1],
            MenuItem::Item { label, icon: Some(Icon::Next), action: Action::Plugin(NEXT), disabled: false, .. }
                if label.as_str() == "Next"
        ));
        assert!(matches!(items[2], MenuItem::Separator));
        assert!(items[3].action() == Some(Action::OpenNow));

        let mut paused = fixture();
        paused.playing = false;
        let paused = view(&paused, None, Options { layout: Layout::Compact, ..Options::default() }).unwrap();
        let card = paused.card.as_ref().unwrap();
        assert!(!card.indicator);
        assert_eq!(card.action, Some(Action::Plugin(PLAY)));

        let mut blocked = state;
        blocked.can_toggle = false;
        blocked.can_next = false;
        blocked.can_previous = false;
        let blocked = view(&blocked, None, Options { layout: Layout::Compact, ..Options::default() }).unwrap();
        assert_eq!(blocked.card.as_ref().unwrap().action, None);
        assert_eq!(blocked.card.as_ref().unwrap().swipe, None);
        let items: Vec<_> = blocked.menu.iter().collect();
        assert!(matches!(items[1], MenuItem::Item { disabled: true, .. }));
        assert_eq!(items[1].action(), None);
    }

    #[test]
    fn full_view_keeps_three_buttons_without_a_wheel_action() {
        let view = view(&fixture(), None, Options::default()).unwrap();
        let card = view.card.as_ref().unwrap();
        assert_eq!(card.layout, CardLayout::Full);
        assert!(!card.indicator);
        assert_eq!(card.action, Some(Action::OpenNow));
        assert_eq!(card.scroll, None);
        assert_eq!(card.swipe, None);
        assert_eq!(view.buttons().len(), 3);
        assert_eq!(view.action_at(0), Some(Action::OpenNow));
        assert_eq!(view.scroll_at(0), None);
        assert_eq!(view.menu.iter().len(), 1);
    }

    #[test]
    fn compact_swipe_offers_only_allowed_actions() {
        let state = fixture();
        assert_eq!(
            compact_swipe(&state),
            Some(Swipe { previous: Some(PREVIOUS), next: Some(NEXT), kind: SwipeKind::Tracks })
        );
        let mut blocked = state;
        blocked.can_previous = false;
        assert_eq!(compact_swipe(&blocked), Some(Swipe { previous: None, next: Some(NEXT), kind: SwipeKind::Tracks }));
        blocked.can_next = false;
        assert_eq!(compact_swipe(&blocked), None);
    }

    #[test]
    fn hover_shows_track_metadata_and_optional_timeline() {
        let mut fake = fixture();
        let first = view(&fake, None, Options::default()).unwrap();
        let card = first.hover.unwrap();
        assert_eq!(card.title.as_str(), "Track");
        let mut rows = card.rows();
        for expected in ["Artist name", "Album name"] {
            assert!(matches!(rows.next(), Some(HoverRow::Line { text })
                if text.as_str() == expected));
        }
        assert!(matches!(
            rows.next(),
            Some(HoverRow::Timeline { position_ms: 83_400, duration_ms: 225_000, playing: true })
        ));
        assert!(rows.next().is_none());

        Arc::get_mut(&mut fake.track).unwrap().album.clear();
        fake.position_ms = 300_000;
        fake.playing = false;
        let paused = view(&fake, None, Options::default()).unwrap().hover.unwrap();
        let rows: Vec<_> = paused.rows().collect();
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0], HoverRow::Line { text } if text.as_str() == "Artist name"));
        assert!(matches!(rows[1], HoverRow::Timeline { position_ms: 225_000, duration_ms: 225_000, playing: false }));

        Arc::get_mut(&mut fake.track).unwrap().artist.clear();
        fake.duration_ms = 0;
        assert_eq!(view(&fake, None, Options::default()).unwrap().hover.unwrap().rows().len(), 0);
    }

    // --- Lyrics. Every line below is made up. ---

    const LRC: &str = "[00:00.30]First words\n[00:00.60]Second words that are long enough to need another row\n[00:01.00]\n[00:01.20]Third\n[00:01.40]Fourth\n[00:01.60]Fifth";

    fn found() -> Arc<Lyrics> {
        Arc::new(Lyrics::parse(LRC).unwrap())
    }

    /// Letters are 7 wide on the current row and 6 below it.
    struct FakeWindows(Arc<std::sync::Mutex<Vec<&'static str>>>);

    impl Windows for FakeWindows {
        fn width(&self, text: &str, _: f32, bold: bool) -> f32 {
            text.chars().count() as f32 * if bold { 7.0 } else { 6.0 }
        }

        fn update(&self, scene: ui::Scene) {
            if scene.lyrics.is_some() {
                self.0.lock().unwrap().push("lyrics");
            }
        }

        fn open(&self) -> bool {
            self.0.lock().unwrap().push("open");
            true
        }
    }

    fn lyrics_at(at: u64, options: Options) -> DockView {
        let windows = FakeWindows(Default::default());
        let (lyrics, measure) = (found(), title_width(&windows));
        let steps = Steps::new(&lyrics, |words| lyrics::fit(words, CELL, &measure));
        lyrics_view(&fixture(), Some(&Cut { lyrics, steps }), at, options, &windows).unwrap()
    }

    fn rows(view: &DockView) -> (&str, Option<&str>) {
        let card = view.card.as_ref().unwrap();
        (card.title.as_str(), card.subtitle.as_ref().map(|text| text.as_str()))
    }

    fn hover_text(view: &DockView) -> Vec<String> {
        view.hover
            .as_ref()
            .unwrap()
            .rows()
            .map(|row| match row {
                HoverRow::Line { text } => text.as_str().to_owned(),
                HoverRow::IconText { text, .. } => format!("> {}", text.as_str()),
                _ => panic!("unexpected row"),
            })
            .collect()
    }

    #[test]
    fn the_next_words_wait_below_and_then_move_up() {
        let at = |ms| {
            let view = lyrics_at(ms, Options::default());
            let (current, next) = rows(&view);
            (current.to_owned(), next.unwrap().to_owned())
        };
        assert_eq!(at(0), (REST.into(), "First words".into()));
        // The card holds about 20 letters, so a long line comes in parts.
        assert_eq!(at(300), ("First words".into(), "Second words that".into()));
        assert_eq!(at(600), ("Second words that".into(), "are long enough to".into()));
        assert_eq!(at(1_600), ("Fifth".into(), "\u{a0}".into()));
        let one = lyrics_at(300, Options { lines: Lines::One, ..Options::default() });
        assert_eq!(rows(&one), ("First words", None));
    }

    #[test]
    fn a_wide_card_is_one_section_of_blank_room() {
        for (width, blanks) in [(2, 2), (3, 4), (4, 6)] {
            let options = Options { width, ..Options::default() };
            let view = lyrics_at(300, options);
            assert_eq!(rows(&view), ("\u{a0}", None));
            assert_eq!(view.card.as_ref().unwrap().icon, Some(Icon::Custom(MARKER)));
            assert_eq!(view.buttons().len(), blanks);
            assert!((0..view.parts()).all(|part| view.action_at(part) == Some(Action::Plugin(OPEN))));
            // Without a place to write, it is an ordinary card with words.
            let plain = lyrics_at(300, Options { plain: true, ..options });
            assert_eq!(rows(&plain), ("First words", Some("Second words that")));
            assert!(plain.buttons().is_empty());
        }
    }

    #[test]
    fn the_popup_can_be_off() {
        for view in [
            lyrics_at(300, Options { popup: false, ..Options::default() }),
            view(&fixture(), None, Options { popup: false, ..Options::default() }).unwrap(),
        ] {
            assert!(view.hover.is_none() && view.tooltip.as_str().trim().is_empty());
        }
        // The wide card then stays the same from line to line.
        let wide = Options { width: 4, popup: false, ..Options::default() };
        assert_eq!(lyrics_at(300, wide), lyrics_at(1_700, wide));
    }

    #[test]
    fn the_hover_card_shows_the_lines_around() {
        let view = lyrics_at(1_200, Options::default());
        assert_eq!(
            hover_text(&view),
            ["Second words that are long enough to need another row", REST, "> Third", "Fourth", "Fifth"]
        );
        assert_eq!(view.hover.as_ref().unwrap().title.as_str(), "Track");
        assert!(view.has_action(Action::Plugin(OPEN)));
    }

    #[test]
    fn the_slim_layout_keeps_the_cover_and_buttons() {
        let view = view(&fixture(), None, Options { layout: Layout::Slim, ..Options::default() }).unwrap();
        assert_eq!(view.card.as_ref().unwrap().layout, CardLayout::Compact);
        assert_eq!(view.card.as_ref().unwrap().action, Some(Action::OpenNow));
        assert_eq!(view.buttons().len(), 3);
    }

    #[test]
    fn looks_up_only_music_from_wanted_players() {
        let mut state = fixture();
        let any = Options::default();
        let spotify = Options { spotify_only: true, ..any };
        assert!(song(&state, any).is_some());
        assert!(song(&state, spotify).is_none());
        for id in ["Spotify.exe", "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"] {
            state.app_id = id.into();
            assert!(song(&state, spotify).is_some());
        }
        Arc::get_mut(&mut state.track).unwrap().video = true;
        assert!(song(&state, any).is_none());
    }

    #[test]
    fn lyrics_settings_apply_and_stay_in_range() {
        let mut settings = api::Settings::default();
        settings.push("players", SettingValue::text("spotify").unwrap()).unwrap();
        settings.push("delay", SettingValue::Number(-90_000)).unwrap();
        for (key, value) in [("style", "carousel"), ("width", "9")] {
            settings.push(key, SettingValue::text(value).unwrap()).unwrap();
        }
        let mut options = Options::default();
        assert!(options.apply(&settings));
        assert!(options.spotify_only);
        assert_eq!(options.delay_ms, -3_000);
        assert_eq!((options.lines, options.width), (Lines::Carousel, WIDTHS));
    }

    struct FakePlayer(Arc<std::sync::Mutex<Option<media_source::State>>>);

    impl Player for FakePlayer {
        fn snapshot(&mut self) -> Option<media_source::State> {
            let state = self.0.lock().unwrap();
            state.as_ref().map(|state| media_source::State {
                track: state.track.clone(),
                app_id: state.app_id.clone(),
                ..*state
            })
        }

        fn action(&mut self, _: media_source::Action) -> bool {
            true
        }

        fn seek(&mut self, position_ms: u64) -> bool {
            assert_eq!(position_ms, 1_600);
            true
        }
    }

    /// Plays a pretend song through the real loop and reads what it sends with
    /// Wisp's own protocol checks.
    #[test]
    fn plays_a_song_from_start_to_finish() {
        let mut host = api::lifecycle::Host::starting(1, 60_000, true);
        let mut plugin = Plugin::connected(60_000);
        let hello = host.connected(0, api::PluginId::parse(ID).unwrap()).unwrap();
        let PluginEvent::Initialize(id) = plugin.received(0, 60_000, ID, hello).unwrap() else {
            panic!("no handshake");
        };
        let mut wire = Vec::new();
        write_message(&plugin.reply(0, id, true).unwrap(), &mut wire).unwrap();

        let mut playing = fixture();
        playing.stamp.position_ms = 0;
        let player = Arc::new(std::sync::Mutex::new(Some(playing)));
        let (songs, asked) = mpsc::channel::<Song>();
        let (send, events) = mpsc::sync_channel(8);
        let changed = Arc::new(AtomicBool::new(false));
        let script = std::thread::spawn({
            let (player, changed) = (player.clone(), changed.clone());
            move || {
                let song = asked.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!((song.title.as_str(), song.seconds), ("Track", 225));
                // The lookup took so long that the first lines went by; then
                // someone seeks back to the start.
                send.send(Event::Lyrics(song, lookup::Answer::Found(found()))).unwrap();
                // A click on the last line in the window.
                send.send(Event::Told(ui::Tell::Seek(1_600))).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                std::thread::sleep(Duration::from_millis(100));
                player.lock().unwrap().as_mut().unwrap().stamp.measured = 2;
                changed.store(true, Ordering::Release);
                send.send(Event::Changed).unwrap();
                std::thread::sleep(Duration::from_millis(2_000));
                // A click, on a view that has just been replaced.
                let click = api::Route::Activate {
                    section: Section::new(1).unwrap(),
                    id: api::Number::new(2).unwrap(),
                    revision: api::Number::MIN,
                    action: OPEN,
                };
                send.send(Event::Request(Message::V01(click))).unwrap();
                *player.lock().unwrap() = None;
                changed.store(true, Ordering::Release);
                send.send(Event::Changed).unwrap();
                std::thread::sleep(HOLD + Duration::from_millis(300));
                send.send(Event::Disconnected).unwrap();
            }
        });
        let start = Instant::now();
        let mut pipe = Timed(start, Vec::new(), wire);
        let asked_of_windows = Arc::new(std::sync::Mutex::new(Vec::new()));
        follow(
            &mut pipe,
            &mut plugin,
            FakePlayer(player),
            FakeWindows(asked_of_windows.clone()),
            &songs,
            &events,
            &changed,
            || 0,
        )
        .unwrap();
        script.join().unwrap();

        let Timed(_, times, wire) = pipe;
        let mut wire = wire.as_slice();
        let (mut shown, mut views, mut clicked) = (Vec::new(), 0, false);
        while !wire.is_empty() {
            let message = read_message(&mut wire).unwrap();
            if let Message::V01(api::Route::Activated { accepted, .. }) = message {
                clicked = accepted;
                views += 1;
                continue;
            }
            if let api::lifecycle::HostEvent::View(revision, view) = host.received(1, 0, message).unwrap() {
                if revision.section.index() == 1 {
                    let title = |view: DockView| view.card.unwrap().title.as_str().to_owned();
                    shown.push((view.map(title), times[views]));
                }
                views += 1;
            }
        }
        let words: Vec<_> = shown.iter().map(|(words, _)| words.as_deref()).collect();
        let restart = words.iter().position(|words| *words == Some("First words")).unwrap();
        assert_eq!(words[words.len() - 4..], [Some("Third"), Some("Fourth"), Some("Fifth"), None], "{shown:?}");
        assert!(clicked);
        // The click on the last line showed it at once, before the seek back.
        assert!(words[..restart].contains(&Some("Fifth")), "{shown:?}");
        let asked = asked_of_windows.lock().unwrap();
        assert!(asked.contains(&"open") && asked.contains(&"lyrics"));
        // The lines came at their own pace: 0.3 s in to 1.6 s in.
        let (first, fifth) = (shown[restart].1, shown[words.len() - 2].1);
        let took = (fifth - first).as_millis();
        assert!((1_200..1_450).contains(&took), "{took} ms, {shown:?}");
    }

    /// Notes where the song is moved to.
    struct Movable(FakePlayer, Arc<std::sync::Mutex<Vec<u64>>>);

    impl Player for Movable {
        fn snapshot(&mut self) -> Option<media_source::State> {
            self.0.snapshot()
        }
        fn action(&mut self, _: media_source::Action) -> bool {
            true
        }
        fn seek(&mut self, position_ms: u64) -> bool {
            self.1.lock().unwrap().push(position_ms);
            true
        }
    }

    #[test]
    fn a_drag_moves_the_bar_and_then_the_song() {
        let mut host = api::lifecycle::Host::starting(1, 60_000, true);
        let mut plugin = Plugin::connected(60_000);
        let hello = host.connected(0, api::PluginId::parse(ID).unwrap()).unwrap();
        let PluginEvent::Initialize(id) = plugin.received(0, 60_000, ID, hello).unwrap() else {
            panic!("no handshake");
        };
        let mut wire = Vec::new();
        write_message(&plugin.reply(0, id, true).unwrap(), &mut wire).unwrap();
        let player = FakePlayer(Arc::new(std::sync::Mutex::new(Some(fixture()))));
        let seeks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (songs, _asked) = mpsc::channel::<Song>();
        let (send, events) = mpsc::sync_channel(8);
        for tell in [
            ui::Tell::Scrub(Some(100_000)),
            ui::Tell::Scrub(Some(150_000)),
            // Let go of outside: back to where the song is.
            ui::Tell::Scrub(None),
            ui::Tell::Scrub(Some(20_000)),
            ui::Tell::Drop(30_000),
        ] {
            send.send(Event::Told(tell)).unwrap();
        }
        send.send(Event::Disconnected).unwrap();
        let windows = FakeWindows(Arc::default());
        let player = Movable(player, seeks.clone());
        follow(&mut wire, &mut plugin, player, windows, &songs, &events, &AtomicBool::new(false), || 0).unwrap();
        assert_eq!(*seeks.lock().unwrap(), [30_000], "only at the end");

        let (mut wire, mut bars) = (wire.as_slice(), Vec::new());
        while !wire.is_empty() {
            let message = read_message(&mut wire).unwrap();
            if let api::lifecycle::HostEvent::View(revision, Some(view)) = host.received(1, 0, message).unwrap()
                && revision.section == Section::FIRST
            {
                // The button doesn't turn into Play for the length of a drag.
                assert_eq!(view.buttons()[1].icon, Icon::Pause);
                bars.extend(view.hover.unwrap().rows().filter_map(|row| match row {
                    HoverRow::Timeline { position_ms, playing, .. } => Some((position_ms / 1_000, *playing)),
                    _ => None,
                }));
            }
        }
        assert_eq!(bars, [(83, true), (100, false), (150, false), (83, true), (20, false), (30, true)]);
    }

    /// Notes when each message is written.
    struct Timed(Instant, Vec<Duration>, Vec<u8>);

    impl io::Write for Timed {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.1.push(self.0.elapsed());
            self.2.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
