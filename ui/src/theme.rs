//! Colours of the screen: the dark theme of the desktop app (`crates/rh-node-app/src/theme.rs`, `Theme::dark`), so the
//! board looks like the rest of RunHarvester. Translucent desktop tints (`ok_bg` ...) are pre-mixed with [`mix`].

use embedded_graphics::pixelcolor::{Rgb565, Rgb888};

pub const fn rgb(hex: u32) -> Rgb565 {
    Rgb565::new(
        ((hex >> 19) & 0x1f) as u8,
        ((hex >> 10) & 0x3f) as u8,
        ((hex >> 3) & 0x1f) as u8,
    )
}

pub const CANVAS: Rgb565 = rgb(0x0a0e14);
pub const SURFACE: Rgb565 = rgb(0x11161d);
pub const RAISED: Rgb565 = rgb(0x1a212b);
pub const BORDER: Rgb565 = rgb(0x29313c);
pub const TEXT: Rgb565 = rgb(0xf5f6f8);
pub const TEXT_2: Rgb565 = rgb(0xb8bec8);
pub const TEXT_3: Rgb565 = rgb(0x8a93a1);
pub const TEXT_OFF: Rgb565 = rgb(0x626b78);
pub const BRAND: Rgb565 = rgb(0xd8173a);
pub const ACCENT: Rgb565 = rgb(0xff647c);
pub const OK: Rgb565 = rgb(0x4ade80);
pub const WARN: Rgb565 = rgb(0xfdba74);
pub const ERR: Rgb565 = rgb(0xfda29b);
pub const ERR_SOLID: Rgb565 = rgb(0xb4232d);
pub const INFO: Rgb565 = rgb(0x60a5fa);
pub const CHART_DOWN: Rgb565 = rgb(0x60a5fa);
pub const CHART_UP: Rgb565 = rgb(0xe2e8f0);
pub const WHITE: Rgb565 = rgb(0xffffff);
/// The logo tile: vertical gradient (`LOGO_TILE_TOP`/`LOGO_TILE_BOTTOM` in `ui/widgets.rs`).
pub const LOGO_TOP: u32 = 0xff3347;
pub const LOGO_BOTTOM: u32 = 0xd90d22;

/// `amount` (0..=255) of `a` over `b`.
pub fn mix(a: Rgb565, b: Rgb565, amount: u8) -> Rgb565 {
    let (a, b) = (Rgb888::from(a), Rgb888::from(b));
    let amount = u32::from(amount);
    let blend = |x: u8, y: u8| ((u32::from(x) * amount + u32::from(y) * (255 - amount) + 127) / 255) as u8;

    Rgb888::new(blend(a.r(), b.r()), blend(a.g(), b.g()), blend(a.b(), b.b())).into()
}

use embedded_graphics::prelude::RgbColor;

/// What a status means to the eye (`Tone` of the desktop `view_model::status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Idle,
    Live,
    Info,
    Warn,
    Err,
}

impl Tone {
    /// Text and dot colour.
    pub fn fg(self) -> Rgb565 {
        match self {
            Self::Idle => TEXT_2,
            Self::Live => OK,
            Self::Info => INFO,
            Self::Warn => WARN,
            Self::Err => ERR,
        }
    }

    /// Tinted plate behind it, the way the desktop badges tint `*_bg` over the surface.
    pub fn bg(self) -> Rgb565 {
        mix(self.fg(), SURFACE, 38)
    }
}
