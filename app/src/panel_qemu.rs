//! The QEMU panel: the virtual RGB panel of `espressif/esp_lcd_qemu_rgb`. The emulated panel reads the pixels of
//! `draw_bitmap` from guest memory but cannot see PSRAM (a frame handed over from there comes out black), so the frame
//! goes out in strips through a small buffer in internal RAM, as the component's own LVGL example does, and only the strips
//! that changed (every call spins until the emulator has taken the strip, which costs emulated time the tunnel needs).
//! QEMU has no backlight: a low backlight is shown by dimming the pixels in software. There are no buttons: `btn` serial
//! commands stand in for them.

use esp_idf_svc::sys::{self, esp};
use rh_fw_ui::gfx::{dim_pixels, Frame, HEIGHT, WIDTH};

/// `esp_lcd_rgb_qemu_config_t` of `esp_lcd_qemu_rgb.h`. The managed component is built and linked through
/// `extra_components.toml` but esp-idf-sys makes no bindings for managed components, so its one call is declared here.
#[repr(C)]
struct QemuRgbConfig {
    width: u32,
    height: u32,
    /// `RGB_QEMU_BPP_16` = 16 (RGB565), `RGB_QEMU_BPP_32` = 32.
    bpp: u32,
}

extern "C" {
    fn esp_lcd_new_rgb_qemu(config: *const QemuRgbConfig, panel: *mut sys::esp_lcd_panel_handle_t) -> sys::esp_err_t;
}

/// Rows per `draw_bitmap`: 320 x 3 x 2 = 1920 bytes. Just under the 2 KB below which `malloc` stays in internal RAM
/// (`CONFIG_SPIRAM_MALLOC_ALWAYSINTERNAL`, the emulated panel cannot read PSRAM): keep it under 2048.
const STRIP_ROWS: usize = 3;

pub struct Panel {
    handle: sys::esp_lcd_panel_handle_t,
    strip: Vec<u16>,
    /// What the emulated panel shows now, and at which backlight; `None` before the first frame.
    shown: Vec<u16>,
    shown_percent: Option<u32>,
}

// SAFETY: the panel is used from the screen thread only.
unsafe impl Send for Panel {}

impl Panel {
    pub fn new() -> anyhow::Result<Self> {
        let config = QemuRgbConfig {
            width: WIDTH,
            height: HEIGHT,
            bpp: 16,
        };
        let mut handle = std::ptr::null_mut();

        esp!(unsafe { esp_lcd_new_rgb_qemu(&config, &mut handle) })?;

        Ok(Self {
            handle,
            strip: vec![0; WIDTH as usize * STRIP_ROWS],
            shown: vec![0; (WIDTH * HEIGHT) as usize],
            shown_percent: None,
        })
    }

    pub fn flush(&mut self, frame: &Frame, percent: u32) -> anyhow::Result<()> {
        let width = WIDTH as usize;
        let all = self.shown_percent != Some(percent);

        for top in (0..HEIGHT as usize).step_by(STRIP_ROWS) {
            let rows = STRIP_ROWS.min(HEIGHT as usize - top);
            let range = top * width..(top + rows) * width;

            if !all && frame.pixels()[range.clone()] == self.shown[range.clone()] {
                continue;
            }

            dim_pixels(
                &frame.pixels()[range.clone()],
                &mut self.strip[..rows * width],
                percent.min(100),
            );
            self.shown[range.clone()].copy_from_slice(&frame.pixels()[range]);

            // Returns when the emulated panel has taken the strip.
            esp!(unsafe {
                sys::esp_lcd_panel_draw_bitmap(
                    self.handle,
                    0,
                    top as i32,
                    WIDTH as i32,
                    (top + rows) as i32,
                    self.strip.as_ptr() as *const _,
                )
            })?;
        }

        self.shown_percent = Some(percent);

        Ok(())
    }
}

pub fn buttons() -> (bool, bool) {
    (false, false)
}
