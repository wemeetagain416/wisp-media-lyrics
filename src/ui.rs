//! The plugin's own windows, on their own thread: the lyrics bar that
//! floats over the dock, and the window with all the lyrics. Both read the
//! same `Scene` and keep their own time from its clock.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::Lines as Shows;
use crate::clock::Clock;
use crate::fonts::Fonts;
use crate::lyrics::{Lyrics, REST, Steps, fit};
use crate::scrub::{self, Scrubber};

/// What there is to show.
#[derive(Clone, Default)]
pub struct Scene {
    pub title: String,
    pub artist: String,
    pub lyrics: Option<Arc<Lyrics>>,
    /// The song's lyrics are being looked up.
    pub looking: bool,
    /// A click on a line can move the song there.
    pub can_seek: bool,
    /// The bar in Wisp's popup, if the song can be moved.
    pub bar_in_popup: Option<scrub::Bar>,
    pub clock: Clock,
    pub delay_ms: i64,
    /// The lines and width of the words on the wide dock card, when it shows.
    pub card: Option<(Shows, f32)>,
    /// The floating bar's lines and width in DIPs, when it is wanted.
    pub bar: Option<(Shows, f32)>,
    pub dark: bool,
    pub accent: [u8; 3],
    /// Windows' animations are off.
    pub still: bool,
}

/// What the windows tell the rest of the plugin.
pub enum Tell {
    /// The song's bar in Wisp's popup is being dragged to this time, or no
    /// longer.
    Scrub(Option<u64>),
    /// The bar was let go at this time.
    Drop(u64),
    /// A click on the line that starts at this time.
    Seek(u64),
    /// The wide card isn't to be found in the dock.
    NoRoom,
}

pub struct Ui {
    scene: Arc<Mutex<Scene>>,
    panel: isize,
}

const WM_SCENE: u32 = WM_APP + 1;
const WM_OPEN: u32 = WM_APP + 2;
pub const WM_MOUSELEAVE: u32 = 0x02A3;

impl Ui {
    pub fn start(data: Option<PathBuf>, tell: impl Fn(Tell) + Send + 'static) -> Option<Self> {
        let scene = Arc::new(Mutex::new(Scene::default()));
        let (send, ready) = mpsc::channel();
        let shared = scene.clone();
        std::thread::Builder::new()
            .name("Wisp lyrics windows".into())
            .spawn(move || match App::new(shared, data, Box::new(tell)) {
                Ok(app) => {
                    let panel = app.panel.reel.hwnd;
                    APP.set(Some(app));
                    let _ = send.send(Some(panel.0 as isize));
                    let mut message = MSG::default();
                    // SAFETY: a plain message loop for this thread's windows.
                    unsafe {
                        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                }
                Err(error) => {
                    eprintln!("lyrics windows: {error}");
                    let _ = send.send(None);
                }
            })
            .ok()?;
        let panel = ready.recv().ok().flatten()?;
        Some(Self { scene, panel })
    }

    fn post(&self, message: u32) {
        // SAFETY: posting to a window that lives as long as the process.
        unsafe {
            let _ = PostMessageW(Some(HWND(self.panel as *mut _)), message, WPARAM(0), LPARAM(0));
        }
    }

    pub fn update(&self, scene: Scene) {
        if let Ok(mut shared) = self.scene.lock() {
            *shared = scene;
        }
        self.post(WM_SCENE);
    }

    /// Opens the lyrics window, brings it to the front, or closes it if it
    /// already is.
    pub fn open(&self) {
        self.post(WM_OPEN);
    }
}

// --- Shared by both windows ------------------------------------------------

const FRAME: Duration = Duration::from_millis(15);
const SLIDE: Duration = Duration::from_millis(240);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `act` on the app. Windows calls back into the window procedure during
/// some calls; those messages find the app busy and get default handling.
pub fn with_app(act: impl FnOnce(&mut App)) -> bool {
    APP.with(|app| match app.try_borrow_mut() {
        Ok(mut app) => app.as_mut().map(act).is_some(),
        Err(_) => false,
    })
}

/// Where the user put the windows, in screen pixels.
#[derive(Default, Serialize, Deserialize)]
struct Places {
    /// The middle of the bar's bottom edge.
    bar: Option<(i32, i32)>,
    /// Left, top, right, bottom.
    lyrics: Option<(i32, i32, i32, i32)>,
}

pub struct App {
    scene: Arc<Mutex<Scene>>,
    pub tell: Box<dyn Fn(Tell)>,
    fonts: Fonts,
    d2d: ID2D1Factory,
    file: Option<PathBuf>,
    places: Places,
    panel: Panel,
    card: InDock,
    pub scrubber: Scrubber,
    window: Option<Window>,
}

impl App {
    fn new(scene: Arc<Mutex<Scene>>, data: Option<PathBuf>, tell: Box<dyn Fn(Tell)>) -> Result<Self> {
        let file = data.map(|data| data.join("windows.json"));
        let places =
            file.as_ref().and_then(|file| serde_json::from_slice(&std::fs::read(file).ok()?).ok()).unwrap_or_default();
        // SAFETY: window classes and factories made and used on this thread.
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            for (name, procedure) in [
                (PANEL_CLASS, panel_procedure as unsafe extern "system" fn(_, _, _, _) -> _),
                (CARD_CLASS, card_procedure),
                (scrub::CLASS, scrub::procedure),
                (WINDOW_CLASS, window_procedure),
            ] {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    hInstance: instance,
                    lpszClassName: name,
                    hCursor: LoadCursorW(None, if name == scrub::CLASS { IDC_HAND } else { IDC_ARROW })?,
                    style: CS_HREDRAW | CS_VREDRAW,
                    ..Default::default()
                };
                if RegisterClassW(&class) == 0 {
                    return Err(windows::core::Error::from_thread());
                }
            }
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let panel = Panel::new(instance)?;
            let card = InDock::new(instance)?;
            let scrubber = Scrubber::default();
            Ok(Self { scene, tell, fonts: Fonts::new()?, d2d, file, places, panel, card, scrubber, window: None })
        }
    }

    fn save(&self) {
        if let (Some(file), Ok(bytes)) = (&self.file, serde_json::to_vec(&self.places)) {
            if let Some(folder) = file.parent() {
                let _ = std::fs::create_dir_all(folder);
            }
            let _ = std::fs::write(file, bytes);
        }
    }

    /// Brings both windows up to date and sets the timer for the next change.
    pub fn tick(&mut self) {
        let Ok(scene) = self.scene.lock().map(|scene| scene.clone()) else {
            return;
        };
        let now = Instant::now();
        let panel = self.panel.tick(&scene, &self.fonts, &self.d2d, self.places.bar, now);
        let card = self.card.tick(&scene, &self.fonts, &self.d2d, now).unwrap_or_else(|()| {
            (self.tell)(Tell::NoRoom);
            Some(GLANCE)
        });
        let window = self.window.as_mut().and_then(|window| window.tick(&scene, &self.fonts, &self.d2d, now));
        if let Some(tell) = self.scrubber.catch_up(now) {
            (self.tell)(tell);
        }
        let scrubber = self.scrubber.tick(&scene, now);
        // SAFETY: the panel window lives as long as the app.
        unsafe {
            match [panel, card, scrubber, window].into_iter().flatten().min() {
                Some(wait) => {
                    SetTimer(Some(self.panel.reel.hwnd), 1, wait.as_millis().clamp(10, 60_000) as u32, None);
                }
                None => {
                    let _ = KillTimer(Some(self.panel.reel.hwnd), 1);
                }
            }
        }
    }

    fn open(&mut self) {
        let shown = self.window.as_ref().filter(|window| window.shown()).map(|window| window.hwnd);
        // SAFETY: plain window calls.
        unsafe {
            if shown.is_some_and(|hwnd| GetForegroundWindow() == hwnd) {
                self.close();
                return;
            }
            if self.window.is_none() {
                match Window::new(self.places.lyrics) {
                    Ok(window) => self.window = Some(window),
                    Err(error) => eprintln!("lyrics window: {error}"),
                }
            }
            let Some(window) = &mut self.window else {
                return;
            };
            window.follow_now();
            let hwnd = window.hwnd;
            let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
            // A click on the dock doesn't let this process take the focus, but
            // the window still has to come out on top.
            for above in [HWND_TOPMOST, HWND_NOTOPMOST] {
                let _ = SetWindowPos(hwnd, Some(above), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        self.tick();
    }

    /// The line under the pointer, `y` pixels down the lyrics window.
    fn point_at(&mut self, y: Option<i32>) {
        let can_seek = self.scene.lock().is_ok_and(|scene| scene.can_seek);
        if let Some(window) = &mut self.window {
            let line = y.filter(|_| can_seek).and_then(|y| window.line_at(y));
            if window.pointed != line {
                window.pointed = line;
                self.tick();
            }
        }
    }

    /// Moves the song to the line that was clicked.
    fn click(&mut self, y: i32) {
        self.point_at(Some(y));
        let Some(window) = &mut self.window else {
            return;
        };
        let line = window.pointed.zip(window.lyrics.as_ref());
        if let Some(at) = line.and_then(|(line, lyrics)| lyrics.starts(line)) {
            window.by_hand = None;
            (self.tell)(Tell::Seek(at));
        }
    }

    fn close(&mut self) {
        self.keep_place();
        if let Some(window) = &mut self.window {
            window.rt = None;
            // SAFETY: hides our own window.
            unsafe {
                let _ = ShowWindow(window.hwnd, SW_HIDE);
            }
        }
    }

    fn keep_place(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let mut r = RECT::default();
        // SAFETY: reads our own window's place.
        unsafe {
            if IsIconic(window.hwnd).as_bool()
                || IsZoomed(window.hwnd).as_bool()
                || GetWindowRect(window.hwnd, &mut r).is_err()
            {
                return;
            }
        }
        let place = Some((r.left, r.top, r.right, r.bottom));
        if self.places.lyrics != place {
            self.places.lyrics = place;
            self.save();
        }
    }
}

fn ease(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

fn progress(since: Option<Instant>, length: Duration, now: Instant) -> f32 {
    since.map_or(1.0, |since| (now.saturating_duration_since(since).as_secs_f32() / length.as_secs_f32()).min(1.0))
}

fn rgb(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: f32::from(r) / 255.0, g: f32::from(g) / 255.0, b: f32::from(b) / 255.0, a }
}

fn text_color(dark: bool, a: f32) -> D2D1_COLOR_F {
    if dark { rgb(255, 255, 255, a) } else { rgb(20, 20, 24, a) }
}

fn monitor_at(x: i32, y: i32, flags: MONITOR_FROM_FLAGS) -> Option<(HMONITOR, MONITORINFO)> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `info` is a sized, writable MONITORINFO.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, flags);
        (!monitor.is_invalid() && GetMonitorInfoW(monitor, &mut info).as_bool()).then_some((monitor, info))
    }
}

fn scale_of(monitor: HMONITOR) -> f32 {
    let (mut x, mut y) = (96, 96);
    // SAFETY: both outputs are writable.
    unsafe {
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
    }
    x.max(48) as f32 / 96.0
}

/// Drawn without the graphics card: Wisp gives a plugin 128 MB, and a card's
/// driver can take most of that.
fn target_properties(alpha: D2D1_ALPHA_MODE) -> D2D1_RENDER_TARGET_PROPERTIES {
    D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: alpha },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    }
}

// --- Sliding lines ---------------------------------------------------------

/// How a place shows its lines, in DIPs.
struct Shape {
    shows: Shows,
    width: f32,
    height: f32,
    /// The room left of the text, and right of it.
    before: f32,
    after: f32,
    /// The middle of the current line.
    center: f32,
    /// From one line to the next.
    row: f32,
    size: f32,
    /// How much smaller the lines beside the current one are.
    smaller: f32,
    /// A panel of its own with centered lines, or words straight on the dock.
    panel: bool,
}

/// How solid a line is at `slot`: 0 is the current line, -1 the one before.
/// Lines fade in and out past the ones that show.
fn solid(shows: Shows, slot: f32) -> f32 {
    let far = slot.abs();
    let beside = match shows {
        Shows::One => 0.0,
        Shows::Next if slot < 0.0 => 0.0,
        Shows::Next | Shows::Carousel => 0.55,
    };
    if far <= 1.0 { 1.0 - (1.0 - beside) * far } else { beside * (2.0 - far).max(0.0) }
}

/// A see-through window whose lines slide up as the song goes on.
struct Reel {
    hwnd: HWND,
    /// Made when the lines show, and let go when they aren't wanted.
    rt: Option<ID2D1DCRenderTarget>,
    surface: Option<Surface>,
    lyrics: Option<Arc<Lyrics>>,
    width: f32,
    steps: Steps,
    layouts: HashMap<usize, IDWriteTextLayout>,
    /// The step in the middle, counted from 1. 0 is before the first line.
    current: usize,
    slid: Option<Instant>,
    visible: bool,
    /// The pointer is over the words in the dock.
    pointed: bool,
}

impl Reel {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            rt: None,
            surface: None,
            lyrics: None,
            width: 0.0,
            steps: Steps::default(),
            layouts: HashMap::new(),
            current: 0,
            slid: None,
            visible: false,
            pointed: false,
        }
    }

    fn show(&mut self, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            // SAFETY: shows or hides our own window.
            unsafe {
                let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
            }
        }
    }

    fn put_away(&mut self) {
        self.show(false);
        (self.rt, self.surface) = (None, None);
    }

    /// Draws the song's current lines at `scale`, with the window's top left
    /// where `place` puts a window of that size. Returns when to draw again.
    #[allow(clippy::too_many_arguments)]
    fn play(
        &mut self,
        scene: &Scene,
        shape: &Shape,
        fonts: &Fonts,
        d2d: &ID2D1Factory,
        scale: f32,
        now: Instant,
        place: impl Fn(SIZE) -> POINT,
    ) -> Option<Duration> {
        self.cut(scene.lyrics.as_ref(), shape, fonts);
        if self.rt.is_none() {
            // SAFETY: a plain factory call.
            self.rt = unsafe { d2d.CreateDCRenderTarget(&target_properties(D2D1_ALPHA_MODE_PREMULTIPLIED)) }.ok();
        }
        let ms = scene.clock.lyrics_ms(scene.delay_ms, now);
        let current = self.steps.at(ms).map_or(0, |step| step + 1);
        if current != self.current {
            self.slid = (current == self.current + 1 && !scene.still && self.visible).then_some(now);
            self.current = current;
        }
        let t = progress(self.slid, SLIDE, now);
        if let Err(error) = self.draw(scene, shape, fonts, scale, ease(t), place) {
            eprintln!("lyrics lines: {error}");
            (self.rt, self.surface) = (None, None);
            return Some(Duration::from_secs(1));
        }
        self.show(true);
        if t < 1.0 {
            return Some(FRAME);
        }
        let next = self.steps.next_after(ms).filter(|_| scene.clock.playing());
        next.map(|at| scene.clock.until(at, scene.delay_ms, now))
    }

    /// Splits the lines again when the song or the width changes.
    fn cut(&mut self, lyrics: Option<&Arc<Lyrics>>, shape: &Shape, fonts: &Fonts) {
        let same = match (&self.lyrics, lyrics) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        if same && self.width == shape.width {
            return;
        }
        self.lyrics = lyrics.cloned();
        self.width = shape.width;
        self.layouts.clear();
        self.current = 0;
        self.slid = None;
        self.steps = match (lyrics, fonts.format(shape.size, true)) {
            (Some(lyrics), Ok(format)) => {
                let measure = |text: &str| fonts.width(text, &format);
                Steps::new(lyrics, |words| fit(words, shape.width - shape.before - shape.after, &measure))
            }
            _ => Steps::default(),
        };
    }

    fn layout(&mut self, step: usize, shape: &Shape, fonts: &Fonts) -> Result<Option<IDWriteTextLayout>> {
        if let Some(layout) = self.layouts.get(&step) {
            return Ok(Some(layout.clone()));
        }
        let words = match step.checked_sub(1) {
            None => Some(REST),
            Some(step) => self.steps.get(step).map(|step| step.text.as_str()),
        };
        let Some(words) = words else {
            return Ok(None);
        };
        let layout = fonts.layout(words, &fonts.format(shape.size, true)?, shape.width, shape.row)?;
        // SAFETY: plain layout settings.
        unsafe {
            if shape.panel {
                layout.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            }
            layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        }
        self.layouts.insert(step, layout.clone());
        Ok(Some(layout))
    }

    /// `t` runs from 0, one line behind, to 1, in place.
    fn draw(
        &mut self,
        scene: &Scene,
        shape: &Shape,
        fonts: &Fonts,
        scale: f32,
        t: f32,
        place: impl Fn(SIZE) -> POINT,
    ) -> Result<()> {
        let size = SIZE { cx: (shape.width * scale).round() as i32, cy: (shape.height * scale).round() as i32 };
        if self.surface.as_ref().is_none_or(|surface| surface.size != size) {
            self.surface = Some(Surface::new(size)?);
        }
        let mut lines = Vec::new();
        for step in self.current.saturating_sub(2)..=self.current + 1 {
            // 0 is the middle, -1 above, 1 below.
            let slot = step as f32 - self.current as f32 + (1.0 - t);
            if solid(shape.shows, slot) > 0.0
                && let Some(layout) = self.layout(step, shape, fonts)?
            {
                lines.push((slot, layout));
            }
        }
        let (Some(rt), Some(surface)) = (&self.rt, &self.surface) else {
            return Err(windows::core::Error::empty());
        };
        let (width, height) = (shape.width, shape.height);
        // SAFETY: the bitmap stays selected in its DC while the target draws.
        unsafe {
            rt.BindDC(surface.dc, &RECT { left: 0, top: 0, right: size.cx, bottom: size.cy })?;
            rt.SetDpi(96.0 * scale, 96.0 * scale);
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F::default()));
            let back = if scene.dark { rgb(32, 32, 38, 0.94) } else { rgb(248, 248, 250, 0.96) };
            let brush = rt.CreateSolidColorBrush(&back, None)?;
            let edge = if shape.panel { (6.0, 4.0) } else { (0.0, 0.0) };
            if shape.panel {
                let card = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: 0.5, top: 0.5, right: width - 0.5, bottom: height - 0.5 },
                    radiusX: 14.0,
                    radiusY: 14.0,
                };
                rt.FillRoundedRectangle(&card, &brush);
                brush.SetColor(&text_color(scene.dark, 0.14));
                rt.DrawRoundedRectangle(&card, &brush, 1.0, None);
            } else {
                // Windows sends the pointer to a see-through window only where
                // there is something, however faint.
                let whole = D2D_RECT_F { left: 0.0, top: 0.0, right: width, bottom: height };
                brush.SetColor(&text_color(scene.dark, 1.0 / 255.0));
                rt.FillRectangle(&whole, &brush);
                if self.pointed {
                    // Wisp's own highlight.
                    brush.SetColor(&if scene.dark { rgb(217, 208, 242, 0.12) } else { rgb(77, 57, 110, 0.1) });
                    rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: whole, radiusX: 6.0, radiusY: 6.0 }, &brush);
                }
            }
            rt.PushAxisAlignedClip(
                &D2D_RECT_F { left: edge.0, top: edge.1, right: width - edge.0, bottom: height - edge.1 },
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
            for (slot, layout) in lines {
                let zoom = 1.0 - shape.smaller * slot.abs().min(1.0);
                // Lines grow from their middle in the panel, and from where
                // they start in the dock.
                let from = if shape.panel { width / 2.0 } else { 0.0 };
                brush.SetColor(&text_color(scene.dark, solid(shape.shows, slot)));
                rt.SetTransform(
                    &(Matrix3x2::translation(-from, -shape.row / 2.0)
                        * Matrix3x2::scale(zoom, zoom)
                        * Matrix3x2::translation(
                            from + if shape.panel { 0.0 } else { shape.before },
                            shape.center + slot * shape.row,
                        )),
                );
                rt.DrawTextLayout(Vector2::default(), &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
            }
            rt.SetTransform(&Matrix3x2::identity());
            rt.PopAxisAlignedClip();
            rt.EndDraw(None, None)?;
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&place(size)),
                Some(&size),
                Some(surface.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        }
    }
}

/// A small window that floats over others and never takes the focus.
pub unsafe fn floating(class: PCWSTR, name: PCWSTR, instance: HINSTANCE) -> Result<HWND> {
    // SAFETY: the class is registered on this thread.
    unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            name,
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

// --- The floating bar ------------------------------------------------------

const PANEL_CLASS: PCWSTR = w!("WispMediaLyrics.Bar");

fn bar_shape(shows: Shows, width: f32) -> Shape {
    let (height, center) = match shows {
        Shows::One => (46.0, 23.0),
        Shows::Next => (70.0, 23.0),
        Shows::Carousel => (96.0, 48.0),
    };
    Shape { shows, width, height, before: 22.0, after: 22.0, center, row: 29.0, size: 18.0, smaller: 0.28, panel: true }
}

struct Drag {
    from: POINT,
    anchor: (i32, i32),
    moved: bool,
}

struct Panel {
    reel: Reel,
    /// Where the dock last was, for when it hides itself.
    dock: Option<(i32, i32)>,
    anchor: (i32, i32),
    drag: Option<Drag>,
}

impl Panel {
    unsafe fn new(instance: HINSTANCE) -> Result<Self> {
        // SAFETY: as `floating` asks.
        let hwnd = unsafe { floating(PANEL_CLASS, w!("Lyrics bar"), instance)? };
        Ok(Self { reel: Reel::new(hwnd), dock: None, anchor: (0, 0), drag: None })
    }

    fn tick(
        &mut self,
        scene: &Scene,
        fonts: &Fonts,
        d2d: &ID2D1Factory,
        place: Option<(i32, i32)>,
        now: Instant,
    ) -> Option<Duration> {
        let Some((shows, width)) = scene.bar else {
            self.reel.put_away();
            return None;
        };
        if (scene.lyrics.is_none() && !scene.looking) || !scene.clock.playing() {
            self.reel.show(false);
            return None;
        }
        // Out of the way of full-screen apps and of Wisp's launcher, which
        // opens where the bar is.
        if fullscreen() || dock().is_some_and(|(window, _)| in_front(window)) {
            self.reel.show(false);
            return Some(GLANCE);
        }
        self.anchor = self.place(place);
        let (monitor, info) = monitor_at(self.anchor.0, self.anchor.1, MONITOR_DEFAULTTONEAREST)?;
        let (scale, screen) = (scale_of(monitor), info.rcMonitor);
        let room = (screen.right - screen.left) as f32 / scale - 24.0;
        let (x, y) = self.anchor;
        let next = self.reel.play(scene, &bar_shape(shows, width.min(room)), fonts, d2d, scale, now, |size| POINT {
            x: (x - size.cx / 2).clamp(screen.left, (screen.right - size.cx).max(screen.left)),
            y: (y - size.cy).clamp(screen.top, (screen.bottom - size.cy).max(screen.top)),
        });
        Some(next.unwrap_or(GLANCE).min(GLANCE))
    }

    /// Where the user dragged it, or just above the middle of the dock.
    fn place(&mut self, place: Option<(i32, i32)>) -> (i32, i32) {
        if let Some((x, y)) = place.filter(|&(x, y)| monitor_at(x, y - 1, MONITOR_DEFAULTTONULL).is_some()) {
            return (x, y);
        }
        if let Some((r, monitor)) = resting_dock() {
            self.dock = Some(((r.left + r.right) / 2, r.top - (8.0 * scale_of(monitor)) as i32));
        }
        self.dock.unwrap_or_else(|| {
            monitor_at(0, 0, MONITOR_DEFAULTTOPRIMARY).map_or((0, 0), |(monitor, info)| {
                let work = info.rcWork;
                ((work.left + work.right) / 2, work.bottom - (72.0 * scale_of(monitor)) as i32)
            })
        })
    }
}

// --- The words on the wide dock card ---------------------------------------

const CARD_CLASS: PCWSTR = w!("WispMediaLyrics.Card");
/// Wisp's dock is this high, in DIPs, whatever size its icons are set to.
const DOCK: f32 = 56.0;
/// From the left of the card's highlight to its icon. The words' window covers
/// the whole card, so that the pointer meets one card and not two halves.
const BEFORE_ICON: f32 = 19.0 - crate::marker::DRAWN / 2.0;
/// How long to look for the card before giving up on it.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long the words stay when the card is lost from view.
const BLINK: Duration = Duration::from_millis(200);
/// How long to watch closely after the dock moved.
const STIR: Duration = Duration::from_millis(400);

fn card_shape(shows: Shows, width: f32) -> Shape {
    // The rows match Wisp's own title and second line.
    let center = if shows == Shows::One { 23.0 } else { 14.5 };
    Shape {
        shows,
        width,
        height: 46.0,
        before: 45.0,
        after: 10.0,
        center,
        row: 17.5,
        size: 12.5,
        smaller: 0.12,
        panel: false,
    }
}

struct InDock {
    reel: Reel,
    /// Tells when the dock's window moves, shows or hides.
    hook: Option<(HWND, HWINEVENTHOOK)>,
    /// The dock's place when the card was last found.
    rest: Option<RECT>,
    found: Option<(i32, i32)>,
    stirred: Option<Instant>,
    /// Since when the card should be in view but isn't.
    missing: Option<Instant>,
    /// The card has been found before, so it will turn up again: a locked
    /// screen or a window over the dock hides it for a while.
    known: bool,
}

impl InDock {
    unsafe fn new(instance: HINSTANCE) -> Result<Self> {
        // SAFETY: as `floating` asks.
        let hwnd = unsafe { floating(CARD_CLASS, w!("Lyrics in the dock"), instance)? };
        Ok(Self {
            reel: Reel::new(hwnd),
            hook: None,
            rest: None,
            found: None,
            stirred: None,
            missing: None,
            known: false,
        })
    }

    /// `Err` when the card can't be found though the dock is in plain view.
    fn tick(
        &mut self,
        scene: &Scene,
        fonts: &Fonts,
        d2d: &ID2D1Factory,
        now: Instant,
    ) -> std::result::Result<Option<Duration>, ()> {
        let Some((shows, width)) = scene.card else {
            self.reel.put_away();
            self.watch(None);
            (self.found, self.missing) = (None, None);
            return Ok(None);
        };
        self.revive();
        // The dock keeps the words while it is hidden, as by a full-screen app.
        // Let go of, they would come back behind it.
        // SAFETY: a plain query.
        let hidden =
            || self.hook.map(|(window, _)| window).filter(|window| unsafe { IsWindow(Some(*window)) }.as_bool());
        self.watch(dock().map(|(window, _)| window).or_else(hidden));
        // The dock comes to the front with its menus too, without changing.
        let same = dock().map(|(_, r)| r).filter(|r| self.reel.visible && self.rest == Some(*r));
        let Some(r) = same.or_else(|| resting_dock().map(|(r, _)| r)) else {
            // Hidden, or the launcher is open.
            self.reel.show(false);
            (self.found, self.missing) = (None, None);
            return Ok(Some(GLANCE));
        };
        let scale = (r.bottom - r.top) as f32 / DOCK;
        // A menu can cover the icon, which is still there.
        let covered = || self.found.filter(|_| self.reel.visible && menu_open());
        let found = look_for_card(&r, scale).or_else(covered);
        if found != self.found {
            self.stirred = Some(now);
        }
        self.found = found;
        let Some((x, y)) = found else {
            let since = *self.missing.get_or_insert(now);
            // One look can miss it while the dock draws itself.
            if now.duration_since(since) > BLINK {
                self.reel.show(false);
            }
            return match now.duration_since(since) > PATIENCE {
                false => Ok(Some(Duration::from_millis(60))),
                true if self.known => Ok(Some(GLANCE)),
                true => Err(()),
            };
        };
        self.missing = None;
        self.known = true;
        self.rest = Some(r);
        let left = x - (BEFORE_ICON * scale).round() as i32;
        let next = self.reel.play(scene, &card_shape(shows, width), fonts, d2d, scale, now, |size| POINT {
            x: left,
            y: y + (r.bottom - r.top - size.cy) / 2,
        });
        self.keep_in_front();
        let stirring = self.stirred.is_some_and(|at| now.duration_since(at) < STIR);
        let glance = if stirring { FRAME } else { GLANCE };
        Ok(Some(next.unwrap_or(glance).min(glance)))
    }

    /// Puts the words in front of the dock if they aren't. Windows sees to that
    /// only when the dock is brought forward, not when it takes the words on.
    fn keep_in_front(&self) {
        let Some((dock, _)) = self.hook else { return };
        if !in_front_of(self.reel.hwnd, dock) {
            // SAFETY: orders our own window.
            unsafe {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
                let _ = SetWindowPos(self.reel.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            }
        }
    }

    /// Makes the window again if it went away with a dock that owned it.
    fn revive(&mut self) {
        // SAFETY: the class is registered on this thread.
        unsafe {
            if !IsWindow(Some(self.reel.hwnd)).as_bool()
                && let Ok(instance) = GetModuleHandleW(None)
                && let Ok(hwnd) = floating(CARD_CLASS, w!("Lyrics in the dock"), instance.into())
            {
                self.reel = Reel::new(hwnd);
                self.watch(None);
            }
        }
    }

    /// Follows the dock's window, or stops.
    fn watch(&mut self, dock: Option<HWND>) {
        if self.hook.map(|(window, _)| window) == dock {
            return;
        }
        // SAFETY: the hook runs on this thread's message loop.
        unsafe {
            if let Some((_, hook)) = self.hook.take() {
                let _ = UnhookWinEvent(hook);
            }
            // For a window without a parent, this sets its owner. Windows keeps
            // an owned window in front of its owner, and Wisp brings the dock
            // forward with every popup.
            SetWindowLongPtrW(self.reel.hwnd, GWLP_HWNDPARENT, dock.map_or(0, |window| window.0 as isize));
            if let Some(window) = dock {
                let mut process = 0;
                GetWindowThreadProcessId(window, Some(&mut process));
                let hook = SetWinEventHook(
                    EVENT_OBJECT_SHOW,
                    EVENT_OBJECT_LOCATIONCHANGE,
                    None,
                    Some(dock_stirred),
                    process,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                );
                self.hook = Some((window, hook));
            }
        }
    }
}

unsafe extern "system" fn dock_stirred(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if object != OBJID_WINDOW.0 || ![EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE].contains(&event)
    {
        return;
    }
    with_app(|app| {
        if app.card.hook.is_some_and(|(dock, _)| dock == window) {
            app.card.stirred = Some(Instant::now());
            app.tick();
        }
    });
}

/// Finds the wide card by its icon, reading only the dock's own strip of the
/// screen. Returns the icon's left edge and the dock's top.
fn look_for_card(r: &RECT, scale: f32) -> Option<(i32, i32)> {
    let size = SIZE { cx: r.right - r.left, cy: r.bottom - r.top };
    let strip = Surface::new(size).ok()?;
    // SAFETY: copies into our own bitmap, whose pixels are read before it goes.
    unsafe {
        let screen = GetDC(None);
        let copied = BitBlt(strip.dc, 0, 0, size.cx, size.cy, Some(screen), r.left, r.top, SRCCOPY);
        ReleaseDC(None, screen);
        copied.ok()?;
        let _ = GdiFlush();
        let pixels = std::slice::from_raw_parts(strip.bits.cast::<u8>(), (size.cx * size.cy * 4) as usize);
        crate::marker::find(pixels, size.cx as usize, scale).map(|x| (r.left + x, r.top))
    }
}

/// Wisp's dock along the bottom, in view and at rest: not the open launcher, a
/// dock on its way out, or one down a side.
fn resting_dock() -> Option<(RECT, HMONITOR)> {
    let (window, r) = dock()?;
    let (width, height) = (r.right - r.left, r.bottom - r.top);
    let (monitor, info) = monitor_at((r.left + r.right) / 2, r.top, MONITOR_DEFAULTTONULL)?;
    let resting = width > height && height as f32 <= 110.0 * scale_of(monitor) && height > 0;
    (resting && r.bottom <= info.rcMonitor.bottom && !in_front(window)).then_some((r, monitor))
}

/// How often the shown bar looks for a full-screen app or a dock that moved.
pub const GLANCE: Duration = Duration::from_millis(300);

/// Wisp's dock and where it is. The dock shares the launcher's window unless
/// the launcher opens in the middle of the screen.
fn dock() -> Option<(HWND, RECT)> {
    [w!("Wisp.Dock"), w!("Wisp.Launcher"), w!("Wisp.Nightly.Launcher")].into_iter().find_map(|class| {
        // SAFETY: reads another window's place.
        unsafe {
            let window = FindWindowW(class, None).ok()?;
            let mut r = RECT::default();
            GetWindowRect(window, &mut r).ok()?;
            IsWindowVisible(window).as_bool().then_some((window, r))
        }
    })
}

/// Whether `window` is anywhere in front of `other`.
pub fn in_front_of(window: HWND, other: HWND) -> bool {
    // SAFETY: plain queries. Other apps' windows can come and go meanwhile, so
    // the number of steps is limited.
    unsafe {
        let mut at = other;
        for _ in 0..500 {
            match GetWindow(at, GW_HWNDPREV) {
                Ok(before) if before == window => return true,
                Ok(before) => at = before,
                Err(_) => return false,
            }
        }
    }
    false
}

/// Whether any app shows a menu.
fn menu_open() -> bool {
    // SAFETY: looks for a window of Windows' own menu class.
    unsafe { FindWindowW(w!("#32768"), None).is_ok_and(|menu| IsWindowVisible(menu).as_bool()) }
}

fn in_front(window: HWND) -> bool {
    // SAFETY: a plain query.
    unsafe { GetForegroundWindow() == window }
}

/// A bitmap in memory with see-through pixels.
struct Surface {
    dc: HDC,
    /// The pixels, for as long as the surface lives.
    bits: *const std::ffi::c_void,
    bitmap: HBITMAP,
    before: HGDIOBJ,
    size: SIZE,
}

impl Surface {
    fn new(size: SIZE) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the DC and bitmap are released together on drop.
        unsafe {
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let dc = CreateCompatibleDC(None);
            let before = SelectObject(dc, bitmap.into());
            Ok(Self { dc, bits, bitmap, before, size })
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: made in `new`, released once.
        unsafe {
            SelectObject(self.dc, self.before);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Whether the app in front fills its screen, such as a game or a video. A
/// maximized window still has its caption.
fn fullscreen() -> bool {
    // SAFETY: reads another window's style and place.
    unsafe {
        let front = GetForegroundWindow();
        if front.is_invalid() || GetWindowLongW(front, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        let mut name = [0; 32];
        let length = GetClassNameW(front, &mut name).max(0) as usize;
        if ["Progman", "WorkerW", "Wisp.Dock"].contains(&String::from_utf16_lossy(&name[..length]).as_str()) {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(front, &mut r).is_err() {
            return false;
        }
        monitor_at((r.left + r.right) / 2, (r.top + r.bottom) / 2, MONITOR_DEFAULTTONULL).is_some_and(|(_, info)| {
            let screen = info.rcMonitor;
            r.left <= screen.left && r.top <= screen.top && r.right >= screen.right && r.bottom >= screen.bottom
        })
    }
}

/// Asks for WM_MOUSELEAVE once the pointer leaves `hwnd`.
pub fn tell_when_left(hwnd: HWND) {
    let mut leave = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: `leave` is sized and names our own window.
    unsafe {
        let _ = TrackMouseEvent(&mut leave);
    }
}

/// Lets the dock show the card's menu, as if this window weren't over it.
fn show_menu(dock: HWND) {
    let mut point = POINT::default();
    // SAFETY: passes a click on to the window below it.
    unsafe {
        if GetCursorPos(&mut point).is_err() || !ScreenToClient(dock, &mut point).as_bool() {
            return;
        }
        let mut process = 0;
        GetWindowThreadProcessId(dock, Some(&mut process));
        // A menu closes on a click elsewhere only if its app is in front.
        let _ = AllowSetForegroundWindow(process);
        let place = (point.y as u16 as isize) << 16 | point.x as u16 as isize;
        let _ = PostMessageW(Some(dock), WM_RBUTTONUP, WPARAM(0), LPARAM(place));
    }
}

unsafe extern "system" fn card_procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let point = |pointed: bool| {
        with_app(|app| {
            if app.card.reel.pointed != pointed {
                app.card.reel.pointed = pointed;
                app.tick();
            }
        })
    };
    let handled = match message {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            tell_when_left(hwnd);
            point(true)
        }
        WM_MOUSELEAVE => point(false),
        WM_LBUTTONUP => with_app(App::open),
        WM_RBUTTONUP => {
            let mut dock = None;
            with_app(|app| dock = app.card.hook.map(|(window, _)| window));
            if let Some(dock) = dock {
                show_menu(dock);
            }
            true
        }
        _ => false,
    };
    if handled {
        return LRESULT(0);
    }
    // SAFETY: default handling for our own window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn panel_procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let cursor = || {
        let mut point = POINT::default();
        // SAFETY: `point` is writable.
        unsafe {
            let _ = GetCursorPos(&mut point);
        }
        point
    };
    let handled = match message {
        WM_SCENE | WM_TIMER => with_app(App::tick),
        WM_OPEN => with_app(App::open),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            // SAFETY: follows the pointer until the button is up.
            unsafe { SetCapture(hwnd) };
            with_app(|app| {
                app.panel.drag = Some(Drag { from: cursor(), anchor: app.panel.anchor, moved: false });
            })
        }
        WM_MOUSEMOVE => with_app(|app| {
            let Some(drag) = &mut app.panel.drag else {
                return;
            };
            let to = cursor();
            let (x, y) = (to.x - drag.from.x, to.y - drag.from.y);
            drag.moved |= x.abs() > 4 || y.abs() > 4;
            if drag.moved {
                app.places.bar = Some((drag.anchor.0 + x, drag.anchor.1 + y));
                app.tick();
            }
        }),
        WM_LBUTTONUP => {
            // SAFETY: ends the capture above.
            unsafe {
                let _ = ReleaseCapture();
            }
            with_app(|app| match app.panel.drag.take() {
                Some(drag) if drag.moved => app.save(),
                Some(_) => app.open(),
                None => {}
            })
        }
        // Back over the dock.
        WM_RBUTTONUP => with_app(|app| {
            app.places.bar = None;
            app.save();
            app.tick();
        }),
        _ => false,
    };
    if handled {
        return LRESULT(0);
    }
    // SAFETY: default handling for our own window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

// --- All the lyrics --------------------------------------------------------

const WINDOW_CLASS: PCWSTR = w!("WispMediaLyrics.Lyrics");
const MARGIN: f32 = 32.0;
const BIG: f32 = 21.0;
const LINE_GAP: f32 = 14.0;
/// After scrolling by hand, the song takes over again this much later.
const HANDS_OFF: Duration = Duration::from_secs(4);
const GLOW: Duration = Duration::from_millis(220);

struct Placed {
    layout: IDWriteTextLayout,
    top: f32,
    height: f32,
}

/// What the text was laid out for.
#[derive(PartialEq)]
struct Page {
    title: String,
    artist: String,
    note: &'static str,
    can_seek: bool,
    width: f32,
}

struct Window {
    hwnd: HWND,
    rt: Option<ID2D1HwndRenderTarget>,
    dark: Option<bool>,
    page: Option<Page>,
    lyrics: Option<Arc<Lyrics>>,
    /// Title, artist, then a note when there are no lyrics.
    head: Vec<Placed>,
    lines: Vec<Placed>,
    foot: Option<Placed>,
    bottom: f32,
    current: Option<usize>,
    before: Option<usize>,
    lit: Option<Instant>,
    scroll: f32,
    /// Jump to the line instead of gliding there.
    jump: bool,
    by_hand: Option<(f32, Instant)>,
    /// The line under the pointer, when a click would do something.
    pointed: Option<usize>,
    ticked: Instant,
}

impl Window {
    fn new(place: Option<(i32, i32, i32, i32)>) -> Result<Self> {
        // SAFETY: the class is registered on this thread.
        unsafe {
            let place = place.filter(|&(left, top, right, _)| {
                // Its title bar has to be on a screen, to move it.
                monitor_at((left + right) / 2, top + 10, MONITOR_DEFAULTTONULL).is_some()
            });
            let (left, top, right, bottom) = place.unwrap_or_else(|| {
                let mut at = POINT::default();
                let _ = GetCursorPos(&mut at);
                let Some((monitor, info)) = monitor_at(at.x, at.y, MONITOR_DEFAULTTONEAREST) else {
                    return (80, 80, 560, 760);
                };
                let (work, scale) = (info.rcWork, scale_of(monitor));
                let width = ((480.0 * scale) as i32).min(work.right - work.left);
                let height = ((680.0 * scale) as i32).min(work.bottom - work.top - (80.0 * scale) as i32);
                let left = (work.left + work.right - width) / 2;
                let top = (work.top + work.bottom - height) / 2 - (24.0 * scale) as i32;
                (left, top, left + width, top + height)
            });
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                WINDOW_CLASS,
                w!("Lyrics"),
                WS_OVERLAPPEDWINDOW,
                left,
                top,
                right - left,
                bottom - top,
                None,
                None,
                Some(instance),
                None,
            )?;
            if let Ok(icon) =
                CreateIconFromResourceEx(include_bytes!("../icon.png"), true, 0x0003_0000, 0, 0, LR_DEFAULTCOLOR)
            {
                for size in [ICON_BIG, ICON_SMALL] {
                    SendMessageW(hwnd, WM_SETICON, Some(WPARAM(size as usize)), Some(LPARAM(icon.0 as isize)));
                }
            }
            Ok(Self {
                hwnd,
                rt: None,
                dark: None,
                page: None,
                lyrics: None,
                head: Vec::new(),
                lines: Vec::new(),
                foot: None,
                bottom: 0.0,
                current: None,
                before: None,
                lit: None,
                scroll: 0.0,
                jump: true,
                by_hand: None,
                pointed: None,
                ticked: Instant::now(),
            })
        }
    }

    fn shown(&self) -> bool {
        // SAFETY: reads our own window's state.
        unsafe { IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() }
    }

    fn follow_now(&mut self) {
        self.by_hand = None;
        self.jump = !self.shown();
    }

    /// The drawing area in pixels, and the scale.
    fn area(&self) -> (D2D_SIZE_U, f32) {
        let mut r = RECT::default();
        // SAFETY: reads our own window.
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
            let scale = GetDpiForWindow(self.hwnd).max(48) as f32 / 96.0;
            (D2D_SIZE_U { width: r.right.max(1) as u32, height: r.bottom.max(1) as u32 }, scale)
        }
    }

    fn tick(&mut self, scene: &Scene, fonts: &Fonts, d2d: &ID2D1Factory, now: Instant) -> Option<Duration> {
        if !self.shown() {
            return None;
        }
        let (size, scale) = self.area();
        let (width, height) = (size.width as f32 / scale, size.height as f32 / scale);
        if let Err(error) = self.lay_out(scene, fonts, width) {
            eprintln!("lyrics window: {error}");
            return Some(Duration::from_secs(1));
        }
        let ms = scene.clock.lyrics_ms(scene.delay_ms, now);
        let current = scene.lyrics.as_ref().and_then(|lyrics| lyrics.at(ms));
        if current != self.current {
            self.before = std::mem::replace(&mut self.current, current);
            self.lit = (!scene.still).then_some(now);
        }
        let last = (self.bottom - height).max(0.0);
        self.by_hand = self.by_hand.filter(|(_, until)| now < *until);
        let goal = match (self.by_hand, self.current.and_then(|line| self.lines.get(line))) {
            (Some((goal, _)), _) => goal,
            (None, Some(line)) => line.top + line.height / 2.0 - height * 0.42,
            (None, None) => 0.0,
        }
        .clamp(0.0, last);
        let elapsed = now.saturating_duration_since(self.ticked).min(FRAME * 2).as_secs_f32();
        self.ticked = now;
        let left = goal - self.scroll;
        if std::mem::take(&mut self.jump) || scene.still || left.abs() < 0.4 {
            self.scroll = goal;
        } else {
            self.scroll += left * (1.0 - (-elapsed / 0.09).exp());
        }
        let glow = progress(self.lit, GLOW, now);
        if let Err(error) = self.draw(scene, d2d, size, scale, glow) {
            if error.code() != D2DERR_RECREATE_TARGET {
                eprintln!("lyrics window: {error}");
            }
            self.rt = None;
            return Some(Duration::from_millis(100));
        }
        if glow < 1.0 || self.scroll != goal {
            return Some(FRAME);
        }
        let next = scene.lyrics.as_ref().filter(|_| scene.clock.playing()).and_then(|lyrics| lyrics.next_after(ms));
        let next = next.map(|at| scene.clock.until(at, scene.delay_ms, now));
        let hand = self.by_hand.map(|(_, until)| until.saturating_duration_since(now));
        [next, hand].into_iter().flatten().min()
    }

    fn lay_out(&mut self, scene: &Scene, fonts: &Fonts, width: f32) -> Result<()> {
        let page = Page {
            title: scene.title.clone(),
            artist: scene.artist.clone(),
            note: match &scene.lyrics {
                Some(_) if scene.can_seek => "",
                Some(_) => "This player doesn't let you jump to a line.",
                None if scene.title.is_empty() => "Nothing is playing",
                None if scene.looking => "Looking for lyrics\u{2026}",
                None => "No synced lyrics for this song",
            },
            can_seek: scene.can_seek,
            width,
        };
        let same = match (&self.lyrics, &scene.lyrics) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        if same && self.page.as_ref() == Some(&page) {
            return Ok(());
        }
        // A narrower window keeps its place; another song starts over.
        self.jump = true;
        if !same {
            (self.current, self.before, self.by_hand, self.pointed) = (None, None, None, None);
        }
        let room = (width - 2.0 * MARGIN).max(40.0);
        let mut top = 28.0;
        let mut place = |text: &str, size: f32, bold: bool, gap: f32| -> Result<Placed> {
            let layout = fonts.layout(text, &fonts.format(size, bold)?, room, 1e5)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: `metrics` outlives the call.
            unsafe { layout.GetMetrics(&mut metrics)? };
            let placed = Placed { layout, top, height: metrics.height };
            top += metrics.height + gap;
            Ok(placed)
        };
        self.head.clear();
        self.lines.clear();
        for (text, size, bold, gap) in [
            (&*page.title, 15.0, true, 2.0),
            (&*page.artist, 13.0, false, 26.0),
            (page.note, if scene.lyrics.is_some() { 11.5 } else { 16.0 }, false, 22.0),
        ] {
            if !text.is_empty() {
                self.head.push(place(text, size, bold, gap)?);
            }
        }
        if let Some(lyrics) = &scene.lyrics {
            for words in lyrics.lines() {
                self.lines.push(place(words, BIG, true, LINE_GAP)?);
            }
            place(" ", 13.0, false, 0.0)?;
            self.foot = Some(place("Lyrics from LRCLIB", 11.5, false, 60.0)?);
        } else {
            self.foot = None;
        }
        self.bottom = top;
        let title = match (&*page.title, &*page.artist) {
            ("", _) => "Lyrics".to_owned(),
            (title, "") => title.to_owned(),
            (title, artist) => format!("{title} \u{2013} {artist}"),
        };
        // SAFETY: the text is copied.
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(title));
        }
        self.lyrics = scene.lyrics.clone();
        self.page = Some(page);
        Ok(())
    }

    fn draw(&mut self, scene: &Scene, d2d: &ID2D1Factory, size: D2D_SIZE_U, scale: f32, glow: f32) -> Result<()> {
        // SAFETY: the target belongs to our own window and this thread.
        unsafe {
            if self.dark != Some(scene.dark) {
                self.dark = Some(scene.dark);
                let dark = BOOL::from(scene.dark);
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    (&raw const dark).cast(),
                    size_of::<BOOL>() as u32,
                );
            }
            let rt = match &self.rt {
                Some(rt) => rt,
                None => self.rt.insert(d2d.CreateHwndRenderTarget(
                    &target_properties(D2D1_ALPHA_MODE_IGNORE),
                    &D2D1_HWND_RENDER_TARGET_PROPERTIES { hwnd: self.hwnd, pixelSize: size, ..Default::default() },
                )?),
            };
            if rt.GetPixelSize() != size {
                rt.Resize(&size)?;
            }
            rt.SetDpi(96.0 * scale, 96.0 * scale);
            rt.BeginDraw();
            rt.Clear(Some(&if scene.dark { rgb(30, 30, 35, 1.0) } else { rgb(250, 250, 252, 1.0) }));
            let brush = rt.CreateSolidColorBrush(&text_color(scene.dark, 1.0), None)?;
            let height = size.height as f32 / scale;
            let write = |placed: &Placed, alpha: f32| {
                let y = placed.top - self.scroll;
                if y < height && y + placed.height > 0.0 {
                    brush.SetColor(&text_color(scene.dark, alpha));
                    rt.DrawTextLayout(
                        Vector2 { X: MARGIN, Y: y },
                        &placed.layout,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                    );
                }
            };
            for (index, placed) in self.head.iter().enumerate() {
                write(placed, if index == 0 { 0.95 } else { 0.6 });
            }
            for (index, placed) in self.lines.iter().enumerate() {
                let rest = if self.current.is_some_and(|current| index < current) { 0.3 } else { 0.5 };
                let alpha = if self.current == Some(index) {
                    0.5 + 0.5 * glow
                } else if self.before == Some(index) {
                    1.0 + (rest - 1.0) * glow
                } else if self.pointed == Some(index) {
                    0.8
                } else {
                    rest
                };
                write(placed, alpha);
            }
            if let Some(foot) = &self.foot {
                write(foot, 0.4);
            }
            if let Some(line) = self.current.and_then(|line| self.lines.get(line)) {
                let [r, g, b] = scene.accent;
                brush.SetColor(&rgb(r, g, b, glow));
                let top = line.top - self.scroll + 3.0;
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: MARGIN - 16.0,
                            top,
                            right: MARGIN - 12.0,
                            bottom: top + line.height - 6.0,
                        },
                        radiusX: 2.0,
                        radiusY: 2.0,
                    },
                    &brush,
                );
            }
            rt.EndDraw(None, None)
        }
    }

    /// The line `y` pixels down the window. The gaps belong to the lines too.
    fn line_at(&self, y: i32) -> Option<usize> {
        let y = y as f32 / self.area().1 + self.scroll;
        let gap = LINE_GAP / 2.0;
        self.lines.iter().position(|line| (line.top - gap..line.top + line.height + gap).contains(&y))
    }

    /// Scrolls by hand for a while.
    fn scroll_by(&mut self, distance: f32) {
        let (size, scale) = self.area();
        let last = (self.bottom - size.height as f32 / scale).max(0.0);
        let from = self.by_hand.map_or(self.scroll, |(goal, _)| goal);
        self.by_hand = Some(((from + distance).clamp(0.0, last), Instant::now() + HANDS_OFF));
    }
}

unsafe extern "system" fn window_procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let y = i32::from((lparam.0 >> 16) as i16);
    let scroll = |distance: f32| {
        with_app(|app| {
            if let Some(window) = &mut app.window {
                window.scroll_by(distance);
            }
            app.tick();
        })
    };
    let handled = match message {
        WM_CLOSE => {
            // Hidden, not destroyed: it opens again with the next click.
            with_app(App::close);
            true
        }
        WM_PAINT => {
            // SAFETY: the tick below draws the whole window.
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            with_app(App::tick)
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_SIZE => {
            with_app(App::tick);
            false
        }
        WM_EXITSIZEMOVE => with_app(App::keep_place),
        WM_MOUSEMOVE => {
            tell_when_left(hwnd);
            with_app(|app| app.point_at(Some(y)))
        }
        WM_MOUSELEAVE => with_app(|app| app.point_at(None)),
        WM_LBUTTONUP => with_app(|app| app.click(y)),
        // A hand over a line that can be clicked.
        WM_SETCURSOR if lparam.0 as u16 == HTCLIENT as u16 => {
            let mut hand = false;
            with_app(|app| hand = app.window.as_ref().is_some_and(|window| window.pointed.is_some()));
            // SAFETY: a system cursor.
            unsafe {
                SetCursor(LoadCursorW(None, if hand { IDC_HAND } else { IDC_ARROW }).ok());
            }
            true
        }
        WM_MOUSEWHEEL => scroll(-f32::from((wparam.0 >> 16) as u16 as i16) / 120.0 * 100.0),
        WM_KEYDOWN => match VIRTUAL_KEY(wparam.0 as u16) {
            VK_ESCAPE => with_app(App::close),
            VK_UP => scroll(-50.0),
            VK_DOWN => scroll(50.0),
            VK_PRIOR => scroll(-400.0),
            VK_NEXT => scroll(400.0),
            VK_HOME => scroll(-1e6),
            VK_END => scroll(1e6),
            _ => false,
        },
        WM_GETMINMAXINFO => {
            // SAFETY: Windows passes a MINMAXINFO with this message.
            unsafe {
                let scale = GetDpiForWindow(hwnd).max(48) as f32 / 96.0;
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT { x: (280.0 * scale) as i32, y: (240.0 * scale) as i32 };
            }
            true
        }
        WM_DPICHANGED => {
            // SAFETY: Windows passes the new place with this message.
            unsafe {
                let r = *(lparam.0 as *const RECT);
                let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
            }
            true
        }
        _ => false,
    };
    if handled {
        return LRESULT(0);
    }
    // SAFETY: default handling for our own window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_beside_the_current_one_show_only_where_wanted() {
        for (shows, before, after) in [(Shows::One, 0.0, 0.0), (Shows::Next, 0.0, 0.55), (Shows::Carousel, 0.55, 0.55)]
        {
            assert_eq!(solid(shows, 0.0), 1.0);
            assert_eq!((solid(shows, -1.0), solid(shows, 1.0)), (before, after));
            assert_eq!((solid(shows, -2.0), solid(shows, 2.0)), (0.0, 0.0));
        }
    }
}
