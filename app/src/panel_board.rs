//! The real panel: the 1.9" ST7789 of the LilyGo T-Display-S3 on the 8-bit i80 bus through `esp_lcd`
//! with DMA, backlight on LEDC, and the two buttons. Pins are the ones of LilyGo's `pin_config.h`; what the glass
//! really shows (orientation, offset) is checked on a real board.

use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use esp_idf_svc::sys::{self, esp};
use rh_fw_ui::gfx::{Frame, HEIGHT, WIDTH};

const PIN_POWER_ON: i32 = 15;
const PIN_BACKLIGHT: i32 = 38;
const PIN_RD: i32 = 9;
const PIN_WR: i32 = 8;
const PIN_DC: i32 = 7;
const PIN_CS: i32 = 6;
const PIN_RESET: i32 = 5;
const PINS_DATA: [i32; 8] = [39, 40, 41, 42, 45, 46, 47, 48];
const PIN_BUTTON_LEFT: i32 = 0;
const PIN_BUTTON_RIGHT: i32 = 14;
/// The ST7789 RAM is 240 x 320, the glass shows 170 of the 240 from row 35 once X and Y are swapped (landscape).
const Y_GAP: i32 = 35;
/// Landscape, 90 degrees from the glass's native portrait. Flip both mirrors to turn the picture by 180 degrees.
const MIRROR_X: bool = false;
const MIRROR_Y: bool = true;
const PIXEL_CLOCK_HZ: u32 = 20_000_000;
/// The frame goes out in strips through a small buffer in internal RAM. Read straight from PSRAM, the 20 MB/s the bus
/// pulls lost the race for PSRAM against Wi-Fi, lwIP and the relay buffers under load: the LCD FIFO ran dry, bytes went
/// missing, and the rest of the frame landed shifted and wrapped on the glass.
const STRIP_ROWS: usize = 10;
const FRAME_PIXELS: usize = (WIDTH * HEIGHT) as usize;
const STRIP_PIXELS: usize = WIDTH as usize * STRIP_ROWS;
const STRIP_BYTES: usize = STRIP_PIXELS * 2;
/// ST7789 "memory write continue": the next strip goes on where the previous one ended.
const LCD_CMD_RAMWRC: i32 = 0x3C;

/// Set by the driver when the last strip has left the DMA buffer (`on_color_trans_done`, in interrupt context).
static TRANSFER_DONE: AtomicBool = AtomicBool::new(true);
/// A strip takes about 0.3 ms on the bus; this long without the callback means the bus is stuck.
const TRANSFER_TIMEOUT: Duration = Duration::from_millis(200);

unsafe extern "C" fn on_color_trans_done(
    _io: sys::esp_lcd_panel_io_handle_t,
    _event: *mut sys::esp_lcd_panel_io_event_data_t,
    _context: *mut c_void,
) -> bool {
    TRANSFER_DONE.store(true, Ordering::Release);

    // No higher-priority task was woken.
    false
}

pub struct Panel {
    io: sys::esp_lcd_panel_io_handle_t,
    /// DMA-able strip in internal RAM (see `STRIP_ROWS`).
    strip: *mut u16,
}

// SAFETY: the panel is used from the screen thread only; the handle and the buffer are never shared.
unsafe impl Send for Panel {}

fn output(pin: i32, level: u32) -> Result<(), sys::EspError> {
    esp!(unsafe { sys::gpio_reset_pin(pin) })?;
    esp!(unsafe { sys::gpio_set_direction(pin, sys::gpio_mode_t_GPIO_MODE_OUTPUT) })?;
    esp!(unsafe { sys::gpio_set_level(pin, level) })
}

impl Panel {
    pub fn new() -> anyhow::Result<Self> {
        // The LCD supply first, RD stays high (the bus only writes).
        output(PIN_POWER_ON, 1)?;
        output(PIN_RD, 1)?;

        for pin in [PIN_BUTTON_LEFT, PIN_BUTTON_RIGHT] {
            esp!(unsafe { sys::gpio_reset_pin(pin) })?;
            esp!(unsafe { sys::gpio_set_direction(pin, sys::gpio_mode_t_GPIO_MODE_INPUT) })?;
            esp!(unsafe { sys::gpio_set_pull_mode(pin, sys::gpio_pull_mode_t_GPIO_PULLUP_ONLY) })?;
        }

        // Backlight: PWM on LEDC, dark until the first frame is there.
        let mut timer: sys::ledc_timer_config_t = unsafe { std::mem::zeroed() };

        timer.speed_mode = sys::ledc_mode_t_LEDC_LOW_SPEED_MODE;
        timer.duty_resolution = sys::ledc_timer_bit_t_LEDC_TIMER_8_BIT;
        timer.timer_num = sys::ledc_timer_t_LEDC_TIMER_0;
        timer.freq_hz = 5_000;
        timer.clk_cfg = sys::soc_periph_ledc_clk_src_legacy_t_LEDC_AUTO_CLK;
        esp!(unsafe { sys::ledc_timer_config(&timer) })?;

        let mut channel: sys::ledc_channel_config_t = unsafe { std::mem::zeroed() };

        channel.gpio_num = PIN_BACKLIGHT;
        channel.speed_mode = sys::ledc_mode_t_LEDC_LOW_SPEED_MODE;
        channel.channel = sys::ledc_channel_t_LEDC_CHANNEL_0;
        channel.timer_sel = sys::ledc_timer_t_LEDC_TIMER_0;
        channel.intr_type = sys::ledc_intr_type_t_LEDC_INTR_DISABLE;
        esp!(unsafe { sys::ledc_channel_config(&channel) })?;

        let mut bus_config: sys::esp_lcd_i80_bus_config_t = unsafe { std::mem::zeroed() };

        bus_config.dc_gpio_num = PIN_DC;
        bus_config.wr_gpio_num = PIN_WR;
        bus_config.clk_src = sys::soc_periph_lcd_clk_src_t_LCD_CLK_SRC_DEFAULT;
        bus_config.data_gpio_nums[..8].copy_from_slice(&PINS_DATA);
        bus_config.bus_width = 8;
        bus_config.max_transfer_bytes = STRIP_BYTES;
        bus_config.__bindgen_anon_1.dma_burst_size = 64;

        let mut bus = ptr::null_mut();

        esp!(unsafe { sys::esp_lcd_new_i80_bus(&bus_config, &mut bus) })?;

        let mut io_config: sys::esp_lcd_panel_io_i80_config_t = unsafe { std::mem::zeroed() };

        io_config.cs_gpio_num = PIN_CS;
        io_config.pclk_hz = PIXEL_CLOCK_HZ;
        io_config.trans_queue_depth = 4;
        io_config.lcd_cmd_bits = 8;
        io_config.lcd_param_bits = 8;
        io_config.dc_levels.set_dc_data_level(1);
        // The frame is native (little-endian) RGB565, the ST7789 wants the high byte first.
        io_config.flags.set_swap_color_bytes(1);

        let mut io = ptr::null_mut();

        esp!(unsafe { sys::esp_lcd_new_panel_io_i80(bus, &io_config, &mut io) })?;

        // A strip is one transaction (`max_transfer_bytes`), so the callback means "strip buffer free again".
        let callbacks = sys::esp_lcd_panel_io_callbacks_t {
            on_color_trans_done: Some(on_color_trans_done),
        };

        esp!(unsafe { sys::esp_lcd_panel_io_register_event_callbacks(io, &callbacks, ptr::null_mut()) })?;

        let mut panel_config: sys::esp_lcd_panel_dev_config_t = unsafe { std::mem::zeroed() };

        panel_config.reset_gpio_num = PIN_RESET;
        panel_config.__bindgen_anon_1.rgb_ele_order = sys::lcd_rgb_element_order_t_LCD_RGB_ELEMENT_ORDER_RGB;
        panel_config.bits_per_pixel = 16;

        let mut handle = ptr::null_mut();

        esp!(unsafe { sys::esp_lcd_new_panel_st7789(io, &panel_config, &mut handle) })?;
        esp!(unsafe { sys::esp_lcd_panel_reset(handle) })?;
        esp!(unsafe { sys::esp_lcd_panel_init(handle) })?;
        esp!(unsafe { sys::esp_lcd_panel_invert_color(handle, true) })?;
        esp!(unsafe { sys::esp_lcd_panel_swap_xy(handle, true) })?;
        esp!(unsafe { sys::esp_lcd_panel_mirror(handle, MIRROR_X, MIRROR_Y) })?;

        // The window is the whole visible area and never changes, so it is set once here; every frame then starts with
        // RAMWR (back to the window's corner) and goes on with RAMWRC. `esp_lcd_panel_draw_bitmap` sent CASET and RASET
        // per frame as back-to-back DMA transactions; under network load the second one found the first one's
        // descriptor not yet written back and failed ("gdma-link: lli full"), and the driver started it anyway.
        for (command, first, last) in [
            (sys::LCD_CMD_CASET, 0, WIDTH as i32 - 1),
            (sys::LCD_CMD_RASET, Y_GAP, Y_GAP + HEIGHT as i32 - 1),
        ] {
            let range = [(first >> 8) as u8, first as u8, (last >> 8) as u8, last as u8];

            esp!(unsafe { sys::esp_lcd_panel_io_tx_param(io, command as i32, range.as_ptr().cast(), range.len()) })?;
        }

        let strip =
            unsafe { sys::esp_lcd_i80_alloc_draw_buffer(io, STRIP_BYTES, sys::MALLOC_CAP_INTERNAL) } as *mut u16;

        anyhow::ensure!(!strip.is_null(), "no internal DMA memory for the screen strip");

        let mut panel = Self { io, strip };

        // Black first, then the glass is switched on.
        panel.send(&vec![0; FRAME_PIXELS])?;
        esp!(unsafe { sys::esp_lcd_panel_disp_on_off(handle, true) })?;

        Ok(panel)
    }

    /// Waits until the strip buffer is free: the DMA may still be reading the last strip.
    fn wait(&self) -> anyhow::Result<()> {
        let waiting = Instant::now();

        while !TRANSFER_DONE.load(Ordering::Acquire) {
            anyhow::ensure!(
                waiting.elapsed() < TRANSFER_TIMEOUT,
                "the previous strip never left the bus"
            );
            thread::sleep(Duration::from_millis(1));
        }

        Ok(())
    }

    /// Sends a whole frame strip by strip through the internal buffer.
    fn send(&mut self, pixels: &[u16]) -> anyhow::Result<()> {
        for (index, rows) in pixels.chunks(STRIP_PIXELS).enumerate() {
            self.wait()?;

            // SAFETY: `strip` holds STRIP_PIXELS pixels, `rows` at most that many, and no transfer is running.
            unsafe { ptr::copy_nonoverlapping(rows.as_ptr(), self.strip, rows.len()) };

            let command = if index == 0 {
                sys::LCD_CMD_RAMWR as i32
            } else {
                LCD_CMD_RAMWRC
            };

            TRANSFER_DONE.store(false, Ordering::Release);

            if let Err(error) = esp!(unsafe {
                sys::esp_lcd_panel_io_tx_color(self.io, command, self.strip as *const _, rows.len() * 2)
            }) {
                TRANSFER_DONE.store(true, Ordering::Release);

                return Err(error.into());
            }
        }

        Ok(())
    }

    /// Shows `frame` and sets the backlight to `percent`.
    pub fn flush(&mut self, frame: &Frame, percent: u32) -> anyhow::Result<()> {
        self.send(frame.pixels())?;

        let duty = percent.min(100) * 255 / 100;

        esp!(unsafe {
            sys::ledc_set_duty(
                sys::ledc_mode_t_LEDC_LOW_SPEED_MODE,
                sys::ledc_channel_t_LEDC_CHANNEL_0,
                duty,
            )
        })?;
        esp!(unsafe {
            sys::ledc_update_duty(sys::ledc_mode_t_LEDC_LOW_SPEED_MODE, sys::ledc_channel_t_LEDC_CHANNEL_0)
        })?;

        Ok(())
    }
}

/// `(left, right)` = GPIO0, GPIO14; `true` while pressed (the pins are pulled up, a press pulls them low).
pub fn buttons() -> (bool, bool) {
    // SAFETY: plain pin level reads.
    unsafe {
        (
            sys::gpio_get_level(PIN_BUTTON_LEFT) == 0,
            sys::gpio_get_level(PIN_BUTTON_RIGHT) == 0,
        )
    }
}
