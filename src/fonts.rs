//! Wisp's fonts, for measuring text the way the dock draws it and for the
//! plugin's own windows.

use windows::Win32::Graphics::DirectWrite::*;
use windows::core::{BOOL, HSTRING, PCWSTR, Result, w};

pub struct Fonts {
    factory: IDWriteFactory,
    family: PCWSTR,
}

impl Fonts {
    pub fn new() -> Result<Self> {
        // SAFETY: plain factory calls with static strings.
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut fonts = None;
            factory.GetSystemFontCollection(&mut fonts, false)?;
            let modern = w!("Segoe UI Variable Text");
            let (mut index, mut exists) = (0, BOOL(0));
            if let Some(fonts) = fonts {
                fonts.FindFamilyName(modern, &mut index, &mut exists)?;
            }
            Ok(Self { factory, family: if exists.as_bool() { modern } else { w!("Segoe UI") } })
        }
    }

    pub fn format(&self, size: f32, bold: bool) -> Result<IDWriteTextFormat> {
        let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
        // SAFETY: the family is a static string.
        unsafe {
            self.factory.CreateTextFormat(
                self.family,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
        }
    }

    pub fn layout(&self, text: &str, format: &IDWriteTextFormat, width: f32, height: f32) -> Result<IDWriteTextLayout> {
        // SAFETY: the text is copied into the layout.
        unsafe { self.factory.CreateTextLayout(&HSTRING::from(text), format, width, height) }
    }

    /// How wide `text` is on one line. Zero if it can't be measured.
    pub fn width(&self, text: &str, format: &IDWriteTextFormat) -> f32 {
        let measure = || -> Result<f32> {
            let layout = self.layout(text, format, 1e5, 100.0)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: `metrics` outlives the call.
            unsafe { layout.GetMetrics(&mut metrics)? };
            Ok(metrics.widthIncludingTrailingWhitespace)
        };
        measure().unwrap_or(0.0)
    }
}
