//! The frame buffer and the few drawing helpers the screens share. Shapes with soft edges (rounded corners, discs,
//! strokes) are painted from a signed distance, blended over the colour behind them, so no read-back is needed and
//! every screen function works on any `DrawTarget<Color = Rgb565>`.

use core::convert::Infallible;

use embedded_graphics::{
    mono_font::{MonoFont, MonoTextStyle},
    pixelcolor::{raw::RawU16, Rgb565},
    prelude::*,
    primitives::Rectangle,
    text::{Baseline, Text},
};

use crate::theme::mix;

pub const WIDTH: u32 = 320;
pub const HEIGHT: u32 = 170;

/// RGB565 pixels, native (little-endian `u16`) order: 320 x 170 x 2 = 108 800 bytes, in PSRAM on the board.
pub struct Frame {
    pixels: Vec<u16>,
}

impl Default for Frame {
    fn default() -> Self {
        Self::new()
    }
}

impl Frame {
    pub fn new() -> Self {
        Self {
            pixels: vec![0; (WIDTH * HEIGHT) as usize],
        }
    }

    pub fn pixels(&self) -> &[u16] {
        &self.pixels
    }

    /// The picture as the panel shows it with the backlight at `percent`: used where there is no backlight to dim
    /// (the QEMU panel and the host preview).
    pub fn dim_into(&self, out: &mut [u16], percent: u32) {
        dim_pixels(&self.pixels, out, percent);
    }
}

/// RGB565 `src` scaled to `percent` of its brightness into `out`.
pub fn dim_pixels(src: &[u16], out: &mut [u16], percent: u32) {
    for (out, pixel) in out.iter_mut().zip(src) {
        let scale = |value: u32| value * percent / 100;
        let (r, g, b) = (
            u32::from(pixel >> 11),
            u32::from((pixel >> 5) & 0x3f),
            u32::from(pixel & 0x1f),
        );

        *out = ((scale(r) << 11) | (scale(g) << 5) | scale(b)) as u16;
    }
}

impl OriginDimensions for Frame {
    fn size(&self) -> Size {
        Size::new(WIDTH, HEIGHT)
    }
}

impl DrawTarget for Frame {
    type Color = Rgb565;
    type Error = Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, pixels: I) -> Result<(), Infallible> {
        for Pixel(point, color) in pixels {
            if (0..WIDTH as i32).contains(&point.x) && (0..HEIGHT as i32).contains(&point.y) {
                self.pixels[point.y as usize * WIDTH as usize + point.x as usize] = RawU16::from(color).into_inner();
            }
        }

        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Infallible> {
        let area = area.intersection(&Rectangle::new(Point::zero(), self.size()));
        let raw = RawU16::from(color).into_inner();

        for y in area.rows() {
            let row = y as usize * WIDTH as usize;

            self.pixels[row + area.top_left.x as usize..row + area.top_left.x as usize + area.size.width as usize]
                .fill(raw);
        }

        Ok(())
    }
}

pub fn fill_rect<D: DrawTarget<Color = Rgb565>>(target: &mut D, x: i32, y: i32, w: u32, h: u32, color: Rgb565) {
    let _ = target.fill_solid(&Rectangle::new(Point::new(x, y), Size::new(w, h)), color);
}

/// Paints `color` over `bg` with the coverage that follows from `distance` (negative inside, in pixels) for every
/// pixel of the box.
fn paint<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    (x0, y0, x1, y1): (i32, i32, i32, i32),
    color: Rgb565,
    bg: Rgb565,
    distance: impl Fn(f32, f32) -> f32,
) {
    let _ = target.draw_iter(
        (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .filter_map(|(x, y)| {
                let coverage = (0.5 - distance(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);

                (coverage > 0.0).then(|| Pixel(Point::new(x, y), mix(color, bg, (coverage * 255.0) as u8)))
            }),
    );
}

/// Distance to the rounded rectangle with the given centre, half sizes and corner radius.
pub fn round_rect_distance(px: f32, py: f32, (cx, cy): (f32, f32), (hw, hh): (f32, f32), radius: f32) -> f32 {
    let (qx, qy) = ((px - cx).abs() - (hw - radius), (py - cy).abs() - (hh - radius));

    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

/// Rounded rectangle with soft corners over `bg`.
pub fn round_rect<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    (x, y, w, h): (i32, i32, u32, u32),
    radius: u32,
    color: Rgb565,
    bg: Rgb565,
) {
    let r = radius.min(w / 2).min(h / 2);
    let (ri, wi, hi) = (r as i32, w as i32, h as i32);
    let centre = (x as f32 + w as f32 / 2.0, y as f32 + h as f32 / 2.0);
    let half = (w as f32 / 2.0, h as f32 / 2.0);

    fill_rect(target, x + ri, y, w - 2 * r, h, color);
    fill_rect(target, x, y + ri, r, h - 2 * r, color);
    fill_rect(target, x + wi - ri, y + ri, r, h - 2 * r, color);

    for (cx, cy) in [(x, y), (x + wi - ri, y), (x, y + hi - ri), (x + wi - ri, y + hi - ri)] {
        paint(target, (cx, cy, cx + ri, cy + ri), color, bg, |px, py| {
            round_rect_distance(px, py, centre, half, r as f32)
        });
    }
}

/// A card: `border` outline, `fill` inside, over the screen colour `parent`.
pub fn card<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    (x, y, w, h): (i32, i32, u32, u32),
    radius: u32,
    fill: Rgb565,
    border: Rgb565,
    parent: Rgb565,
) {
    round_rect(target, (x, y, w, h), radius, border, parent);
    round_rect(
        target,
        (x + 1, y + 1, w - 2, h - 2),
        radius.saturating_sub(1),
        fill,
        border,
    );
}

pub fn disc<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    (cx, cy): (f32, f32),
    radius: f32,
    color: Rgb565,
    bg: Rgb565,
) {
    let reach = radius.ceil() as i32 + 1;
    let (ix, iy) = (cx as i32, cy as i32);

    paint(
        target,
        (ix - reach, iy - reach, ix + reach + 1, iy + reach + 1),
        color,
        bg,
        |px, py| (px - cx).hypot(py - cy) - radius,
    );
}

pub fn ring<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    (cx, cy): (f32, f32),
    radius: f32,
    thickness: f32,
    color: Rgb565,
    bg: Rgb565,
) {
    let reach = (radius + thickness).ceil() as i32 + 1;
    let (ix, iy) = (cx as i32, cy as i32);

    paint(
        target,
        (ix - reach, iy - reach, ix + reach + 1, iy + reach + 1),
        color,
        bg,
        |px, py| ((px - cx).hypot(py - cy) - radius).abs() - thickness / 2.0,
    );
}

/// A stroke with round ends.
pub fn segment<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    (ax, ay): (f32, f32),
    (bx, by): (f32, f32),
    width: f32,
    color: Rgb565,
    bg: Rgb565,
) {
    let reach = width.ceil() as i32 + 1;
    let (x0, x1) = (ax.min(bx) as i32 - reach, ax.max(bx) as i32 + reach + 1);
    let (y0, y1) = (ay.min(by) as i32 - reach, ay.max(by) as i32 + reach + 1);
    let (dx, dy) = (bx - ax, by - ay);
    let length_sq = (dx * dx + dy * dy).max(f32::EPSILON);

    paint(target, (x0, y0, x1, y1), color, bg, |px, py| {
        let t = (((px - ax) * dx + (py - ay) * dy) / length_sq).clamp(0.0, 1.0);

        (px - (ax + t * dx)).hypot(py - (ay + t * dy)) - width / 2.0
    });
}

pub fn text_width(text: &str, font: &MonoFont) -> i32 {
    text.chars().count() as i32 * (font.character_size.width + font.character_spacing) as i32
}

/// `text` with its top-left corner at (x, y).
pub fn text<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    text: &str,
    (x, y): (i32, i32),
    font: &MonoFont,
    color: Rgb565,
) {
    let _ = Text::with_baseline(text, Point::new(x, y), MonoTextStyle::new(font, color), Baseline::Top).draw(target);
}

pub fn text_right<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    s: &str,
    (right, y): (i32, i32),
    font: &MonoFont,
    color: Rgb565,
) {
    text(target, s, (right - text_width(s, font), y), font, color);
}

/// Centred on the screen's vertical axis.
pub fn text_centered<D: DrawTarget<Color = Rgb565>>(target: &mut D, s: &str, y: i32, font: &MonoFont, color: Rgb565) {
    text(target, s, ((WIDTH as i32 - text_width(s, font)) / 2, y), font, color);
}

/// Shortens the middle with `..` so the start and the end (of an id) both stay readable.
pub fn shorten_middle(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();

    if chars.len() <= max || max < 5 {
        return s.to_owned();
    }

    let tail = (max - 2) / 2;
    let head = max - 2 - tail;

    format!(
        "{}..{}",
        chars[..head].iter().collect::<String>(),
        chars[chars.len() - tail..].iter().collect::<String>()
    )
}
