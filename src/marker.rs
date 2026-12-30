//! The little lyrics icon at the start of the wide lyrics card. Wisp doesn't
//! tell a plugin where in the dock its card is, so the icon is also how the
//! plugin finds it: three bars in colours nothing else in the dock has in
//! this arrangement.

use wisp_plugin_api::{Error, IconFormat, IconImage};

/// The icon's side in its own pixels.
const SIDE: usize = 48;
/// The side Wisp draws an icon at, in DIPs.
pub const DRAWN: f32 = 18.0;

struct Bar {
    left: usize,
    right: usize,
    middle: usize,
    color: [u8; 3],
}

const QUIET: [u8; 3] = [118, 131, 146];
const LIT: [u8; 3] = [52, 211, 153];
/// The line before, the current line and the next one.
const BARS: [Bar; 3] = [
    Bar { left: 6, right: 34, middle: 8, color: QUIET },
    Bar { left: 6, right: 42, middle: 24, color: LIT },
    Bar { left: 6, right: 28, middle: 40, color: QUIET },
];
const THICK: usize = 10;

pub fn image() -> Result<IconImage, Error> {
    let mut pixels = vec![0; SIDE * SIDE * 4];
    let radius = THICK as f32 / 2.0;
    for bar in &BARS {
        for y in bar.middle - THICK / 2..bar.middle + THICK / 2 {
            for x in bar.left..bar.right {
                // Round ends: the distance past the end circles' middles.
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let past = (bar.left as f32 + radius - px).max(px - (bar.right as f32 - radius)).max(0.0);
                if past.hypot(py - bar.middle as f32) <= radius {
                    let at = (y * SIDE + x) * 4;
                    pixels[at..at + 3].copy_from_slice(&bar.color);
                    pixels[at + 3] = 255;
                }
            }
        }
    }
    IconImage::new(SIDE, IconFormat::Rgba, &pixels)
}

/// Finds the icon in a picture of the dock: `bgra` rows of `width` pixels,
/// where a DIP is `scale` pixels. Returns the icon's left edge.
pub fn find(bgra: &[u8], width: usize, scale: f32) -> Option<i32> {
    let height = bgra.len() / 4 / width.max(1);
    let unit = DRAWN * scale / SIDE as f32;
    let is = |x: f32, y: f32, color: [u8; 3]| {
        let (x, y) = (x.round(), y.round());
        if x < 0.0 || y < 0.0 || x >= width as f32 || y >= height as f32 {
            return false;
        }
        let at = (y as usize * width + x as usize) * 4;
        // The highlight under the pointer tints the icon.
        let near = |a: u8, b: u8| a.abs_diff(b) <= 26;
        near(bgra[at + 2], color[0]) && near(bgra[at + 1], color[1]) && near(bgra[at], color[2])
    };
    let [before, now, next] = &BARS;
    let long = (now.right - now.left) as f32 * unit;
    // Rows near the middle, where icons are.
    for y in height / 3..height - height / 3 {
        let mut x = 0;
        while x < width {
            let start = x;
            while x < width && is(x as f32, y as f32, now.color) {
                x += 1;
            }
            let run = (x - start) as f32;
            if run >= long * 0.8 && run <= long * 1.15 + 1.0 {
                let left = (start as f32 + run / 2.0) - (now.left + now.right) as f32 / 2.0 * unit;
                // This row may not be the bar's middle one.
                let found = [0.0, -1.0, 1.0, -2.0, 2.0].into_iter().any(|nudge| {
                    let spot = |bar: &Bar| {
                        let to = (bar.middle as f32 - now.middle as f32) * unit;
                        is(left + (bar.left + bar.right) as f32 / 2.0 * unit, y as f32 + nudge + to, bar.color)
                    };
                    spot(before) && spot(next)
                });
                if found {
                    return Some(left.round() as i32);
                }
            }
            x += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The icon as Wisp would draw it at `left` in a dock.
    fn dock(left: usize, scale: f32) -> (Vec<u8>, usize) {
        let (width, height) = (600, (56.0 * scale) as usize);
        let mut bgra = [40, 31, 32, 255].repeat(width * height);
        let icon = image().unwrap();
        let side = (DRAWN * scale).round() as usize;
        let top = (height - side) / 2;
        for y in 0..side {
            for x in 0..side {
                let from = |at: usize| ((at as f32 + 0.5) * SIDE as f32 / side as f32) as usize;
                let at = (from(y) * SIDE + from(x)) * 4;
                let pixel = &icon.pixels()[at..at + 4];
                if pixel[3] == 255 {
                    let to = ((top + y) * width + left + x) * 4;
                    bgra[to..to + 3].copy_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                }
            }
        }
        (bgra, width)
    }

    #[test]
    fn finds_the_icon_at_any_scale() {
        for scale in [1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0] {
            for left in [0, 13, 251, 540] {
                let (bgra, width) = dock(left, scale);
                let found = find(&bgra, width, scale).unwrap_or(-99);
                assert!((found - left as i32).abs() <= 1, "{scale}: {found} for {left}");
            }
        }
    }

    #[test]
    fn finds_the_icon_under_the_highlight() {
        for (tint, alpha) in [([242, 208, 217], 0.12), ([110, 57, 77], 0.1)] {
            let (mut bgra, width) = dock(251, 1.25);
            for pixel in bgra.chunks_exact_mut(4) {
                for (value, tint) in pixel.iter_mut().zip(tint) {
                    *value = (f32::from(*value) * (1.0 - alpha) + tint as f32 * alpha) as u8;
                }
            }
            assert!((find(&bgra, width, 1.25).unwrap() - 251).abs() <= 1);
        }
    }

    #[test]
    fn nothing_else_passes_for_it() {
        let (mut bgra, width) = dock(100, 1.25);
        assert_eq!(find(&[40; 600 * 70 * 4], width, 1.25), None);
        assert_eq!(find(&[], 0, 1.0), None);
        // A plain green bar, without the other two.
        for pixel in bgra.chunks_exact_mut(4) {
            if pixel[0] == QUIET[2] {
                pixel.fill(40);
            }
        }
        assert_eq!(find(&bgra, width, 1.25), None);
    }
}
