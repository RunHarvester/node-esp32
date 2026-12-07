//! Renders every screen of `demo::gallery()` to PNG: `<name>.png` (x1), `<name>-x3.png`, and `all.png`, a contact sheet.
//!
//!   cargo run --example preview -- <output dir>

use std::{fs::File, io::BufWriter, path::Path};

use rh_fw_ui::{
    demo,
    gfx::{Frame, HEIGHT, WIDTH},
    screens,
};

fn expand(pixel: u16) -> [u8; 3] {
    let (r, g, b) = ((pixel >> 11) as u8, ((pixel >> 5) & 0x3f) as u8, (pixel & 0x1f) as u8);

    [r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2]
}

fn rgb(pixels: &[u16]) -> Vec<u8> {
    pixels.iter().flat_map(|pixel| expand(*pixel)).collect()
}

/// Nearest-neighbour: every source pixel becomes a `scale` x `scale` block.
fn scaled(rgb: &[u8], (w, h): (usize, usize), scale: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * scale * scale * 3);

    for y in 0..h * scale {
        for x in 0..w * scale {
            let at = ((y / scale) * w + x / scale) * 3;

            out.extend_from_slice(&rgb[at..at + 3]);
        }
    }

    out
}

fn write(path: &Path, rgb: &[u8], (w, h): (usize, usize)) {
    let mut encoder = png::Encoder::new(
        BufWriter::new(File::create(path).expect("create png")),
        w as u32,
        h as u32,
    );

    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .expect("png header")
        .write_image_data(rgb)
        .expect("png data");
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: preview <output dir>");
    let dir = Path::new(&dir);
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let shots = demo::gallery();
    let (columns, gap) = (3, 12);
    let rows = shots.len().div_ceil(columns);
    let sheet_size = (columns * (w + gap) + gap, rows * (h + gap) + gap);
    let mut sheet = vec![24u8; sheet_size.0 * sheet_size.1 * 3];

    std::fs::create_dir_all(dir).expect("create output dir");

    for (index, shot) in shots.iter().enumerate() {
        let mut frame = Frame::new();
        let mut shown = vec![0u16; w * h];

        screens::draw(&mut frame, &shot.scene);
        frame.dim_into(&mut shown, shot.backlight_percent);

        let image = rgb(&shown);

        write(&dir.join(format!("{}.png", shot.name)), &image, (w, h));
        write(
            &dir.join(format!("{}-x3.png", shot.name)),
            &scaled(&image, (w, h), 3),
            (w * 3, h * 3),
        );

        let (left, top) = (gap + (index % columns) * (w + gap), gap + (index / columns) * (h + gap));

        for row in 0..h {
            let from = ((top + row) * sheet_size.0 + left) * 3;

            sheet[from..from + w * 3].copy_from_slice(&image[row * w * 3..(row + 1) * w * 3]);
        }
    }

    write(&dir.join("all.png"), &sheet, sheet_size);
    println!("{} screens in {}", shots.len(), dir.display());
}
