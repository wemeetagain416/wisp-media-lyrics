//! Dragging the song's bar in Wisp's popup. The popup is Wisp's own and tells
//! its plugin nothing of the pointer, so an invisible window lies over the bar
//! and takes it. Wisp still draws the bar: while it is dragged, the plugin
//! tells Wisp that the song is where the pointer is.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::ui::{GLANCE, Scene, Tell, WM_MOUSELEAVE, floating, in_front_of, tell_when_left, with_app};

pub const CLASS: PCWSTR = w!("WispMediaLyrics.Scrub");

/// Wisp takes 32 views a second at most, and the lyrics need some of them.
const STEP: Duration = Duration::from_millis(60);

// Wisp's popup for a plugin, in DIPs.
const WIDTH: f32 = 272.0;
const PAD: f32 = 12.0;
const COVER: f32 = 56.0;
const TITLE: f32 = 18.0;
const LINE: f32 = 15.0;
const GAP: f32 = 10.0;
/// The row with the bar, which is the last one, and the bar's middle in it.
const ROW: f32 = 30.0;
const MIDDLE: f32 = 8.5;
/// From the popup's side to where the bar begins and ends.
const SIDE: f32 = 16.0;
/// How far from the bar it can still be grabbed.
const REACH: f32 = 8.0;

/// What the popup shows of the song, which decides its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub duration_ms: u64,
    pub cover: bool,
    /// Below the title.
    pub lines: usize,
}

impl Bar {
    fn height(self) -> f32 {
        let text = TITLE + self.lines as f32 * LINE;
        PAD + if self.cover { text.max(COVER) } else { text } + GAP + ROW + PAD
    }
}

/// Where the bar in a popup at `popup` is.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Track {
    left: f32,
    right: f32,
    middle: f32,
    scale: f32,
}

impl Track {
    /// Nothing if a popup of that size isn't the song's.
    fn find(popup: &RECT, bar: Bar) -> Option<Self> {
        let (width, height) = ((popup.right - popup.left) as f32, (popup.bottom - popup.top) as f32);
        let scale = width / WIDTH;
        let same = scale >= 0.9 && (height - bar.height() * scale).abs() <= 2.0;
        same.then_some(Self {
            left: popup.left as f32 + SIDE * scale,
            right: popup.right as f32 - SIDE * scale,
            middle: popup.bottom as f32 - (PAD + ROW - MIDDLE) * scale,
            scale,
        })
    }

    fn area(&self) -> RECT {
        let reach = REACH * self.scale;
        RECT {
            left: (self.left - reach) as i32,
            top: (self.middle - reach) as i32,
            right: (self.right + reach) as i32,
            bottom: (self.middle + reach) as i32,
        }
    }

    /// The song's time under a pointer at `x`.
    fn time(&self, x: i32, duration_ms: u64) -> u64 {
        let part = (x as f32 - self.left) / (self.right - self.left).max(1.0);
        (f64::from(part.clamp(0.0, 1.0)) * duration_ms as f64) as u64
    }

    /// Whether the bar's knob, in Wisp's accent color, is on screen where the
    /// song is. The popup's size alone can fit another plugin's.
    fn shows(&self, scene: &Scene, duration_ms: u64, now: Instant) -> bool {
        let part = scene.clock.position_ms(now) as f32 / duration_ms.max(1) as f32;
        let knob = self.left + (self.right - self.left) * part.min(1.0);
        // SAFETY: reads a few pixels of the screen.
        unsafe {
            let screen = GetDC(None);
            let found = (-6..=6).any(|step| {
                let x = knob + step as f32 * self.scale;
                let color = GetPixel(screen, x as i32, self.middle as i32).0;
                let near = |shift: u32, wanted: u8| ((color >> shift & 255) as u8).abs_diff(wanted) <= 40;
                color != CLR_INVALID && (0..3).all(|part| near(part as u32 * 8, scene.accent[part]))
            });
            ReleaseDC(None, screen);
            found
        }
    }
}

struct Drag {
    track: Track,
    duration_ms: u64,
    told: Option<(Instant, u64)>,
}

#[derive(Default)]
pub struct Scrubber {
    window: Option<HWND>,
    /// Tells when one of Wisp's windows moves, shows or hides.
    hook: Option<(u32, HWINEVENTHOOK)>,
    popup: Option<HWND>,
    /// The bar under the invisible window, while that shows.
    over: Option<(Track, u64)>,
    drag: Option<Drag>,
}

impl Scrubber {
    /// Returns when to look again, if a popup is open.
    pub fn tick(&mut self, scene: &Scene, now: Instant) -> Option<Duration> {
        if self.drag.is_some() {
            // Windows forgets the bounds when another window comes to front.
            self.keep_in();
            return Some(STEP);
        }
        let Some(bar) = scene.bar_in_popup else {
            self.hide();
            self.listen(None);
            return None;
        };
        // SAFETY: looks up a window by its class and name.
        let popup = unsafe { FindWindowW(w!("Wisp.DockPopup"), w!("Wisp Dock tooltip")) }.ok();
        self.listen(popup);
        let mut place = RECT::default();
        // SAFETY: plain queries of another window.
        let open = popup
            .filter(|popup| unsafe { IsWindowVisible(*popup).as_bool() && GetWindowRect(*popup, &mut place).is_ok() });
        let Some(popup) = open else {
            self.hide();
            return None;
        };
        // With a cover, nothing else Wisp shows has this size.
        let track = Track::find(&place, bar).filter(|track| {
            bar.cover || self.over.is_some_and(|(old, _)| old == *track) || track.shows(scene, bar.duration_ms, now)
        });
        match track {
            Some(track) => self.show(popup, track, bar.duration_ms),
            None => self.hide(),
        }
        Some(GLANCE)
    }

    fn show(&mut self, popup: HWND, track: Track, duration_ms: u64) {
        let Some(window) = self.window() else { return };
        let was = self.over.replace((track, duration_ms));
        // SAFETY: owns, orders and places our own window.
        unsafe {
            if GetWindow(window, GW_OWNER).ok() != Some(popup) {
                // Windows keeps it in front of the popup from now on.
                SetWindowLongPtrW(window, GWLP_HWNDPARENT, popup.0 as isize);
            }
            if was.is_none_or(|(old, _)| old != track) || !in_front_of(window, popup) {
                let r = track.area();
                let flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
                let (width, height) = (r.right - r.left, r.bottom - r.top);
                let _ = SetWindowPos(window, Some(HWND_TOPMOST), r.left, r.top, width, height, flags);
            }
        }
        self.popup = Some(popup);
    }

    fn hide(&mut self) {
        if self.over.take().is_some()
            && let Some(window) = self.window
        {
            // SAFETY: hides our own window.
            unsafe {
                let _ = ShowWindow(window, SW_HIDE);
            }
        }
    }

    /// The invisible window. Windows takes it away with a popup that owned it.
    fn window(&mut self) -> Option<HWND> {
        // SAFETY: the class is registered on this thread.
        unsafe {
            if self.window.is_none_or(|window| !IsWindow(Some(window)).as_bool()) {
                let instance = GetModuleHandleW(None).ok()?;
                let window = floating(CLASS, w!("Song position"), instance.into()).ok()?;
                // As faint as Windows allows for a window that takes the pointer.
                let _ = SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA);
                self.window = Some(window);
            }
        }
        self.window
    }

    fn listen(&mut self, popup: Option<HWND>) {
        let mut process = 0;
        // SAFETY: the hook runs on this thread's message loop.
        unsafe {
            if let Some(popup) = popup {
                GetWindowThreadProcessId(popup, Some(&mut process));
            }
            if self.hook.map_or(0, |(process, _)| process) == process {
                return;
            }
            if let Some((_, hook)) = self.hook.take() {
                let _ = UnhookWinEvent(hook);
            }
            if process != 0 {
                let (first, last) = (EVENT_OBJECT_SHOW, EVENT_OBJECT_LOCATIONCHANGE);
                let hook = SetWinEventHook(first, last, None, Some(stirred), process, 0, WINEVENT_OUTOFCONTEXT);
                self.hook = Some((process, hook));
            }
        }
    }

    fn grab(&mut self, x: i32, now: Instant) -> Option<Tell> {
        let (track, duration_ms) = self.over?;
        self.drag = Some(Drag { track, duration_ms, told: None });
        self.drag_to(x, now)
    }

    /// Something to tell unless it is too soon after the last step.
    fn drag_to(&mut self, x: i32, now: Instant) -> Option<Tell> {
        let drag = self.drag.as_mut()?;
        let to = drag.track.time(x, drag.duration_ms);
        if drag.told.is_some_and(|(at, ms)| ms == to || now.duration_since(at) < STEP) {
            return None;
        }
        drag.told = Some((now, to));
        Some(Tell::Scrub(Some(to)))
    }

    /// Wisp closes the popup once the pointer is off it, so a drag can't leave
    /// it. Going past the ends of the bar would do so easily.
    fn keep_in(&self) {
        let mut place = RECT::default();
        if let (Some(_), Some(popup)) = (&self.drag, self.popup) {
            // SAFETY: asks for the place of a window and bounds the pointer to
            // it until the button is up.
            unsafe {
                if GetWindowRect(popup, &mut place).is_ok() {
                    let _ = ClipCursor(Some(&place));
                }
            }
        }
    }

    /// The last step of a pointer that stopped soon after the one before.
    pub fn catch_up(&mut self, now: Instant) -> Option<Tell> {
        self.drag.as_ref()?;
        self.drag_to(cursor().x, now)
    }

    fn drop_at(&mut self, x: i32) -> Option<Tell> {
        self.drag.take().map(|drag| Tell::Drop(drag.track.time(x, drag.duration_ms)))
    }
}

unsafe extern "system" fn stirred(_: HWINEVENTHOOK, event: u32, window: HWND, object: i32, _: i32, _: u32, _: u32) {
    if object == OBJID_WINDOW.0 && [EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE].contains(&event)
    {
        with_app(|app| {
            // SAFETY: looks up a window by its class and name.
            let popup = unsafe { FindWindowW(w!("Wisp.DockPopup"), w!("Wisp Dock tooltip")) };
            if popup.is_ok_and(|popup| popup == window) {
                app.tick();
            }
        });
    }
}

fn cursor() -> POINT {
    let mut point = POINT::default();
    // SAFETY: `point` is writable.
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    point
}

pub unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    /// Closes Wisp's popup once the pointer is off it. Wisp noticed the
    /// pointer leave when it came over here, and asks no more by itself.
    fn left() {
        let mut popup = None;
        with_app(|app| popup = app.scrubber.popup);
        // SAFETY: tells Wisp's window what Windows would have.
        unsafe {
            let _ = PostMessageW(popup, WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
        }
    }
    let act = |act: &dyn Fn(&mut Scrubber) -> Option<Tell>| {
        with_app(|app| {
            if let Some(tell) = act(&mut app.scrubber) {
                (app.tell)(tell);
            }
        });
    };
    match message {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            // SAFETY: follows the pointer until the button is up.
            unsafe { SetCapture(hwnd) };
            act(&|scrubber| scrubber.grab(cursor().x, Instant::now()));
            with_app(|app| {
                app.scrubber.keep_in();
                app.tick();
            });
        }
        WM_MOUSEMOVE => {
            tell_when_left(hwnd);
            act(&|scrubber| scrubber.drag_to(cursor().x, Instant::now()));
        }
        WM_LBUTTONUP => {
            act(&|scrubber| scrubber.drop_at(cursor().x));
            // SAFETY: ends the capture above.
            unsafe {
                let _ = ReleaseCapture();
            }
            with_app(|app| app.tick());
            // The pointer may have ended up anywhere.
            left();
        }
        // The end of a drag, or another window took the pointer in the middle.
        WM_CAPTURECHANGED => {
            // SAFETY: undoes `keep_in`.
            unsafe {
                let _ = ClipCursor(None);
            }
            act(&|scrubber| scrubber.drag.take().map(|_| Tell::Scrub(None)));
        }
        WM_MOUSELEAVE => {
            let mut dragging = false;
            with_app(|app| dragging = app.scrubber.drag.is_some());
            if !dragging {
                left();
            }
        }
        // SAFETY: default handling for our own window.
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SONG: Bar = Bar { duration_ms: 200_000, cover: true, lines: 2 };

    fn popup(width: i32, height: i32) -> RECT {
        RECT { left: 100, top: 500, right: 100 + width, bottom: 500 + height }
    }

    #[test]
    fn knows_the_songs_popup_by_its_size() {
        // As Wisp measures it at 100, 125 and 150%.
        for (scale, width, height) in [(1.0, 272, 120), (1.25, 340, 150), (1.5, 408, 180)] {
            let track = Track::find(&popup(width, height), SONG).unwrap();
            assert_eq!(track.scale, scale);
            assert_eq!(track.time(track.left as i32 - 50, 200_000), 0);
            assert_eq!(track.time(track.right as i32 + 50, 200_000), 200_000);
            let middle = track.time(100 + width / 2, 200_000);
            assert!(middle.abs_diff(100_000) < 1_000, "{middle}");
            let area = track.area();
            assert!(area.left > 100 && area.right < 100 + width && area.bottom < 500 + height);
        }
        // The weather, a tooltip, a popup without a cover.
        for (width, height) in [(272, 250), (180, 28), (272, 112), (272, 136)] {
            assert_eq!(Track::find(&popup(width, height), SONG), None);
        }
        assert!(Track::find(&popup(272, 112), Bar { cover: false, ..SONG }).is_some());
        assert!(Track::find(&popup(272, 97), Bar { cover: false, lines: 1, ..SONG }).is_some());
    }

    #[test]
    fn a_drag_tells_its_steps_and_its_end() {
        let track = Track::find(&popup(272, 120), SONG).unwrap();
        let mut scrubber = Scrubber { over: Some((track, 200_000)), ..Scrubber::default() };
        let now = Instant::now();
        assert!(scrubber.drag_to(200, now).is_none(), "only moving over it");
        assert!(matches!(scrubber.grab(116, now), Some(Tell::Scrub(Some(0)))));
        assert!(scrubber.drag_to(150, now + STEP / 2).is_none(), "too soon");
        assert!(matches!(scrubber.drag_to(176, now + STEP), Some(Tell::Scrub(Some(50_000)))));
        assert!(scrubber.drag_to(176, now + STEP * 3).is_none(), "the same place");
        assert!(matches!(scrubber.drop_at(236), Some(Tell::Drop(100_000))));
        assert!(scrubber.drop_at(236).is_none());
        let mut nothing = Scrubber::default();
        assert!(nothing.grab(150, now).is_none());
    }
}
