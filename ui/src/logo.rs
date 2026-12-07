//! The RunHarvester mark on its tile, as `logo_tile` of the desktop app draws it (`ui/widgets.rs`): a white glyph on a
//! rounded tile with a vertical red gradient.
//!
//! The glyph is `LOGO` of `crates/rh-node-app/src/icons.rs`, rasterised once on the host (resvg, 512 x 512 viewBox ->
//! 128 x 128) into `assets/logo128.alpha`: 8-bit coverage, 16 KB. Any size is drawn by averaging that mask.

use embedded_graphics::{pixelcolor::Rgb565, prelude::*};

use crate::{
    gfx::round_rect_distance,
    theme::{mix, rgb, LOGO_BOTTOM, LOGO_TOP, WHITE},
};

const MASK: &[u8; 128 * 128] = include_bytes!("../assets/logo128.alpha");
const MASK_SIZE: usize = 128;
/// Corner radius and glyph size as fractions of the tile, as on the desktop.
const TILE_RADIUS: f32 = 0.225;
const TILE_GLYPH: f32 = 0.9;

/// Coverage 0..=255 of the glyph at pixel (x, y) of a `size` x `size` glyph box: the mask cells under the pixel,
/// averaged.
fn glyph_coverage(x: usize, y: usize, size: usize) -> u32 {
    let range = |i: usize| {
        let (from, to) = (i * MASK_SIZE / size, ((i + 1) * MASK_SIZE).div_ceil(size));

        from..to.max(from + 1).min(MASK_SIZE)
    };
    let (mut sum, mut count) = (0u32, 0u32);

    for row in range(y) {
        for column in range(x) {
            sum += u32::from(MASK[row * MASK_SIZE + column]);
            count += 1;
        }
    }

    sum / count.max(1)
}

/// Draws the tile with its top-left corner at (x, y), `size` pixels square, over the colour `bg`.
pub fn draw_tile<D: DrawTarget<Color = Rgb565>>(target: &mut D, (x, y): (i32, i32), size: u32, bg: Rgb565) {
    // Equal whole-pixel margins, like the desktop: a fractional one makes the mark look off-centre.
    let margin = ((size as f32 * (1.0 - TILE_GLYPH)) / 2.0).round() as usize;
    let glyph = size as usize - 2 * margin;
    let centre = (size as f32 / 2.0, size as f32 / 2.0);
    let radius = size as f32 * TILE_RADIUS;
    let (top, bottom) = (rgb(LOGO_TOP), rgb(LOGO_BOTTOM));

    let _ = target.draw_iter(
        (0..size as usize)
            .flat_map(|row| (0..size as usize).map(move |column| (column, row)))
            .filter_map(|(column, row)| {
                let distance = round_rect_distance(column as f32 + 0.5, row as f32 + 0.5, centre, centre, radius);
                let tile = (0.5 - distance).clamp(0.0, 1.0);

                if tile <= 0.0 {
                    return None;
                }

                let gradient = mix(bottom, top, (row * 255 / (size as usize - 1).max(1)) as u8);
                let in_glyph = column >= margin && row >= margin && column < margin + glyph && row < margin + glyph;
                let covered = if in_glyph {
                    glyph_coverage(column - margin, row - margin, glyph)
                } else {
                    0
                };
                let colour = mix(WHITE, gradient, covered as u8);

                Some(Pixel(
                    Point::new(x + column as i32, y + row as i32),
                    mix(colour, bg, (tile * 255.0) as u8),
                ))
            }),
    );
}
