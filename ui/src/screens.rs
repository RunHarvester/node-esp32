//! The screens, 320 x 170 landscape (the board stands on its long side), drawn into any RGB565 `DrawTarget`. Texts are English like the desktop
//! app; a state is always named in words, never by colour alone. Fonts: ProFont (readable on a 1.9" panel).

use embedded_graphics::{
    mono_font::MonoFont,
    pixelcolor::Rgb565,
    prelude::*,
    primitives::{Primitive, PrimitiveStyle, Triangle},
};
use profont::{
    PROFONT_10_POINT as P10, PROFONT_12_POINT as P12, PROFONT_14_POINT as P14, PROFONT_18_POINT as P18,
    PROFONT_9_POINT as P9,
};
use qrcodegen::{QrCode, QrCodeEcc};
use rh_fw_logic::{
    lte,
    model::{PauseReason, Snapshot, Status},
};

use crate::{
    format::{format_bytes, format_duration, format_megabits, format_month_day, format_usage},
    gfx::{
        card, disc, fill_rect, ring, round_rect, segment, shorten_middle, text, text_centered, text_right, HEIGHT,
        WIDTH,
    },
    logo,
    theme::{
        mix, rgb, Tone, ACCENT, BORDER, BRAND, CANVAS, CHART_DOWN, CHART_UP, ERR, ERR_SOLID, OK, RAISED, SURFACE, TEXT,
        TEXT_2, TEXT_3, TEXT_OFF, WARN, WHITE,
    },
    view::{AccessPoint, DeviceInfo, Pairing, Scene, REVOKED_SECS},
};

const M: i32 = 8;
/// The left and right columns below the header.
const LEFT_W: u32 = 150;
const RIGHT_X: i32 = 164;
const RIGHT_W: u32 = 148;
/// Text column next to a QR code on the left.
const QR_TEXT_X: i32 = 150;
/// Centre of the big disc of the full-screen states, and where their text starts.
const NOTICE_CENTRE: (f32, f32) = (68.0, 100.0);
const NOTICE_TEXT_X: i32 = 124;
const RADIUS: u32 = 8;
const SUNKEN: Rgb565 = rgb(0x0b0f15);

pub fn draw<D: DrawTarget<Color = Rgb565>>(target: &mut D, scene: &Scene) {
    match scene {
        Scene::Boot { phase, step } => boot(target, *phase, step),
        Scene::Main { snapshot, device } => main_screen(target, snapshot, device),
        Scene::Service { snapshot, device } => service(target, snapshot, device),
        Scene::Revoked { left_secs } => revoked(target, *left_secs),
        Scene::UpdateRequired => update_required(target),
        Scene::Pairing(pairing) => pairing_screen(target, pairing.as_ref()),
        Scene::NoWifi(access_point) => no_wifi(target, access_point),
    }
}

fn background<D: DrawTarget<Color = Rgb565>>(target: &mut D) {
    fill_rect(target, 0, 0, WIDTH, HEIGHT, CANVAS);
}

/// Logo, name, the chip temperature, and the signal bars when there is a radio link (Wi-Fi, or the LTE modem on its
/// own scale).
fn header<D: DrawTarget<Color = Rgb565>>(target: &mut D, rssi: Option<i32>, cellular: bool, chip_temp: Option<i32>) {
    logo::draw_tile(target, (M, 5), 20, CANVAS);
    text(target, "RunHarvester", (M + 27, 8), &P12, TEXT);

    if let Some(celsius) = chip_temp {
        text_right(
            target,
            &format!("{celsius}°C"),
            (WIDTH as i32 - M - 18, 9),
            &P10,
            TEXT_2,
        );
    }

    if let Some(rssi) = rssi {
        let lit = if cellular {
            lte::bars(rssi)
        } else {
            match rssi {
                -55.. => 4,
                -65..=-56 => 3,
                -75..=-66 => 2,
                -85..=-76 => 1,
                _ => 0,
            }
        };

        for bar in 0..4 {
            let height = 3 + 3 * bar as u32;

            fill_rect(
                target,
                WIDTH as i32 - M - 11 + 3 * bar,
                8 + 12 - height as i32,
                2,
                height,
                if bar < i32::from(lit) { TEXT_2 } else { BORDER },
            );
        }
    }
}

/// Title and detail of the status plate: the state and its reason, in words.
fn plate(status: &Status) -> (&'static str, String, Tone) {
    match status {
        Status::Online => ("ONLINE", "Tunnel is open".to_owned(), Tone::Live),
        Status::Connecting => ("CONNECTING", "Opening a secure tunnel".to_owned(), Tone::Info),
        Status::Paused(PauseReason::Manual) => ("PAUSED", "Hold right to resume".to_owned(), Tone::Warn),
        Status::Paused(PauseReason::TrafficLimit { resume_at_unix }) => (
            "LIMIT REACHED",
            format!("Resumes {} (UTC)", format_month_day(*resume_at_unix)),
            Tone::Warn,
        ),
        Status::GatewayUnreachable { attempt, retry_in } => (
            "RECONNECTING",
            format!("Retry #{attempt} in {} s", retry_in.as_secs()),
            Tone::Warn,
        ),
        Status::Replaced => ("REPLACED", "Another link took over".to_owned(), Tone::Warn),
        Status::SignedOut => ("SIGNED OUT", "Pair this node again".to_owned(), Tone::Idle),
        Status::Revoked => ("REVOKED", "Access was revoked".to_owned(), Tone::Err),
        Status::UpdateRequired => ("UPDATE", "A new version is needed".to_owned(), Tone::Warn),
    }
}

fn triangle<D: DrawTarget<Color = Rgb565>>(target: &mut D, (x, y): (i32, i32), down: bool, color: Rgb565) {
    let points = if down {
        [Point::new(x, y), Point::new(x + 6, y), Point::new(x + 3, y + 5)]
    } else {
        [Point::new(x, y + 5), Point::new(x + 6, y + 5), Point::new(x + 3, y)]
    };

    let _ = Triangle::new(points[0], points[1], points[2])
        .into_styled(PrimitiveStyle::with_fill(color))
        .draw(target);
}

fn main_screen<D: DrawTarget<Color = Rgb565>>(target: &mut D, s: &Snapshot, device: &DeviceInfo) {
    background(target);
    header(target, device.rssi, device.cellular, device.chip_temp);

    let (title, detail, tone) = plate(&s.status);

    round_rect(target, (M, 30, LEFT_W, 26), RADIUS, tone.bg(), CANVAS);
    disc(target, (M as f32 + 14.0, 43.0), 4.0, tone.fg(), tone.bg());
    text(target, title, (M + 26, 36), &P12, tone.fg());
    text(target, &detail, (M, 60), &P9, TEXT_3);

    // Exit address with its country: what websites see.
    card(target, (RIGHT_X, 30, RIGHT_W, 26), RADIUS, SURFACE, BORDER, CANVAS);

    match &s.exit {
        Some(exit) => {
            round_rect(target, (RIGHT_X + 6, 35, 26, 16), 4, RAISED, SURFACE);
            text_centered_in(
                target,
                exit.country.as_deref().unwrap_or("??"),
                RIGHT_X + 6,
                26,
                37,
                &P9,
                TEXT_2,
            );
            // 15 characters fit the row: an IPv6 address is cut in the middle.
            text(target, &shorten_middle(&exit.ip, 15), (RIGHT_X + 38, 36), &P10, TEXT);
        }
        None => text(target, "Looking up IP...", (RIGHT_X + 10, 36), &P10, TEXT_3),
    }

    // Speed: down and up on the left, the last 60 s next to them.
    card(target, (M, 76, LEFT_W, 90), RADIUS, SURFACE, BORDER, CANVAS);

    for (y, label, value, down) in [(82, "Down", s.speed_down, true), (116, "Up", s.speed_up, false)] {
        triangle(target, (M + 10, y + 3), down, if down { CHART_DOWN } else { CHART_UP });
        text(target, label, (M + 20, y), &P9, TEXT_3);
        text(target, &format_megabits(value), (M + 10, y + 13), &P14, TEXT);
    }

    text(target, "Mbit/s", (M + 10, 151), &P9, TEXT_3);
    chart(target, (M + 66, 84, 76, 74), &s.history_down, &s.history_up);

    // Open tunnel streams, volumes and uptime.
    card(target, (RIGHT_X, 76, RIGHT_W, 90), RADIUS, SURFACE, BORDER, CANVAS);

    let (left, right) = (RIGHT_X + 10, RIGHT_X + RIGHT_W as i32 - 10);

    text(target, "Connections", (left, 83), &P9, TEXT_3);
    text_right(
        target,
        &format!("{}/{}", s.connections, s.max_connections),
        (right, 82),
        &P10,
        TEXT,
    );

    let slots = s.max_connections.max(1);
    let step = (right - left + 1) / slots as i32;

    for slot in 0..slots {
        let lit = slot < s.connections;

        fill_rect(
            target,
            left + slot as i32 * step,
            98,
            (step - 1).max(1) as u32,
            5,
            if lit { OK } else { BORDER },
        );
    }

    let month = match s.month_limit_bytes {
        Some(limit) => format_usage(s.month_bytes, limit),
        None => format_bytes(s.month_bytes),
    };

    for (row, label, value) in [
        (0, "Today", format_bytes(s.today_bytes)),
        (1, "Month", month),
        (2, "Uptime", format_duration(s.uptime.as_secs())),
    ] {
        let y = 108 + row * 18;

        // The row is 128 px wide: "999 MB / 100 GB" (90 px) still leaves the label its room.
        let (font, dy) = if value.len() > 13 { (&P9, 1) } else { (&P10, 0) };

        text(target, label, (left, y + 1), &P9, TEXT_3);
        text_right(target, &value, (right, y + dy), font, TEXT);
    }
}

fn text_centered_in<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    s: &str,
    x: i32,
    width: i32,
    y: i32,
    font: &MonoFont,
    color: Rgb565,
) {
    text(
        target,
        s,
        (x + (width - crate::gfx::text_width(s, font)) / 2, y),
        font,
        color,
    );
}

/// Last 60 s of speed on one shared scale (never below 1 Mbit/s, like the desktop chart): download as bars, upload as
/// a line.
fn chart<D: DrawTarget<Color = Rgb565>>(target: &mut D, (x, y, w, h): (i32, i32, u32, u32), down: &[u64], up: &[u64]) {
    const SLOTS: usize = rh_fw_logic::model::HISTORY_SECS;
    const SCALE_FLOOR: u64 = 125_000;

    round_rect(target, (x, y, w, h), 4, SUNKEN, SURFACE);

    let top = down.iter().chain(up).copied().max().unwrap_or(0).max(SCALE_FLOOR) as f32;
    let inner = h as f32 - 4.0;
    let slot_x = |slot: usize| x + 2 + (slot * (w as usize - 4) / SLOTS) as i32;
    let first = SLOTS - down.len().min(SLOTS);
    let bar = mix(CHART_DOWN, SUNKEN, 150);

    for (i, value) in down.iter().rev().take(SLOTS).rev().enumerate() {
        let height = (*value as f32 / top * inner).ceil() as u32;
        let (left, right) = (slot_x(first + i), slot_x(first + i + 1));

        if height > 0 {
            fill_rect(
                target,
                left,
                y + h as i32 - 2 - height as i32,
                (right - left).max(1) as u32,
                height,
                bar,
            );
        }
    }

    let first_up = SLOTS - up.len().min(SLOTS);
    let point = |i: usize, value: u64| {
        (
            (slot_x(first_up + i) + slot_x(first_up + i + 1)) as f32 / 2.0,
            y as f32 + h as f32 - 2.0 - value as f32 / top * inner,
        )
    };
    let line_bg = mix(bar, SUNKEN, 128);
    let mut previous = None;

    for (i, value) in up.iter().rev().take(SLOTS).rev().enumerate() {
        let current = point(i, *value);

        if let Some(previous) = previous {
            segment(target, previous, current, 2.0, CHART_UP, line_bg);
        }

        previous = Some(current);
    }
}

fn service<D: DrawTarget<Color = Rgb565>>(target: &mut D, s: &Snapshot, device: &DeviceInfo) {
    background(target);
    header(target, device.rssi, device.cellular, device.chip_temp);
    text(target, "SERVICE", (M, 30), &P9, TEXT_3);

    let dash = || "-".to_owned();
    let rows = [
        ("Firmware", shorten_middle(&format!("v{}", device.version), 12)),
        (
            "Node ID",
            device.node_id.as_deref().map_or_else(dash, |id| shorten_middle(id, 12)),
        ),
        (
            if device.cellular { "Operator" } else { "Network" },
            device
                .network
                .as_deref()
                .map_or_else(dash, |name| shorten_middle(name, 12)),
        ),
        ("Signal", device.rssi.map_or_else(dash, |rssi| format!("{rssi} dBm"))),
        ("RAM free", format_bytes(device.internal_free as u64)),
        ("PSRAM free", format_bytes(device.psram_free as u64)),
        ("Last reset", shorten_middle(&device.reset_reason, 12)),
        ("Uptime", format_duration(s.uptime.as_secs())),
    ];

    const ROWS_W: u32 = 196;

    card(
        target,
        (M, 44, ROWS_W, rows.len() as u32 * 14 + 10),
        RADIUS,
        SURFACE,
        BORDER,
        CANVAS,
    );

    for (i, (label, value)) in rows.iter().enumerate() {
        let y = 50 + i as i32 * 14;

        text(target, label, (M + 10, y + 1), &P9, TEXT_3);
        text_right(target, value, (M + ROWS_W as i32 - 10, y), &P10, TEXT);
    }

    let keys_x = M + ROWS_W as i32 + 6;

    card(
        target,
        (keys_x, 44, WIDTH - keys_x as u32 - M as u32, 122),
        RADIUS,
        SURFACE,
        BORDER,
        CANVAS,
    );

    for (i, (keys, action)) in [
        ("Press", "next screen"),
        ("Hold right", "pause"),
        ("Both 10s", "factory reset"),
    ]
    .iter()
    .enumerate()
    {
        let y = 54 + i as i32 * 38;

        text(target, keys, (keys_x + 10, y), &P9, TEXT_2);
        text(target, action, (keys_x + 10, y + 14), &P9, TEXT_3);
    }
}

/// A big disc with a glyph, the title and a few lines of explanation: the shape of the full-screen states.
fn notice<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    disc_color: Rgb565,
    title: &str,
    title_color: Rgb565,
    lines: &[&str],
) {
    background(target);
    header(target, None, false, None);
    disc(target, NOTICE_CENTRE, 34.0, mix(disc_color, CANVAS, 50), CANVAS);
    disc(target, NOTICE_CENTRE, 27.0, disc_color, mix(disc_color, CANVAS, 50));
    text(target, title, (NOTICE_TEXT_X, 44), &P14, title_color);

    for (i, line) in lines.iter().enumerate() {
        text(target, line, (NOTICE_TEXT_X, 70 + i as i32 * 15), &P9, TEXT_2);
    }
}

/// Shown for [`REVOKED_SECS`], then the pairing screen.
fn revoked<D: DrawTarget<Color = Rgb565>>(target: &mut D, left_secs: u64) {
    notice(
        target,
        ERR_SOLID,
        "Access revoked",
        ERR,
        &["This node was removed", "from your RunHarvester", "account."],
    );

    let (cx, cy) = NOTICE_CENTRE;

    for (from, to) in [((-8.0, -8.0), (8.0, 8.0)), ((8.0, -8.0), (-8.0, 8.0))] {
        segment(
            target,
            (cx + from.0, cy + from.1),
            (cx + to.0, cy + to.1),
            4.0,
            WHITE,
            ERR_SOLID,
        );
    }

    let (x, w) = (NOTICE_TEXT_X - 8, WIDTH - (NOTICE_TEXT_X - 8) as u32 - M as u32);

    card(target, (x, 120, w, 44), RADIUS, SURFACE, BORDER, CANVAS);
    text(
        target,
        &format!("Pairing screen in {left_secs} s"),
        (x + 10, 128),
        &P9,
        TEXT_2,
    );
    fill_rect(target, x + 10, 148, w - 20, 4, BORDER);
    fill_rect(
        target,
        x + 10,
        148,
        (w - 20) * left_secs.min(REVOKED_SECS) as u32 / REVOKED_SECS as u32,
        4,
        ERR,
    );
}

fn update_required<D: DrawTarget<Color = Rgb565>>(target: &mut D) {
    notice(
        target,
        WARN,
        "Update required",
        WARN,
        &["The gateway needs a newer", "firmware version."],
    );

    let (cx, cy) = NOTICE_CENTRE;
    let mut arrow = |from: (f32, f32), to: (f32, f32)| {
        segment(
            target,
            (cx + from.0, cy + from.1),
            (cx + to.0, cy + to.1),
            4.0,
            CANVAS,
            WARN,
        )
    };

    arrow((0.0, 12.0), (0.0, -12.0));
    arrow((-10.0, -2.0), (0.0, -12.0));
    arrow((10.0, -2.0), (0.0, -12.0));
}

/// A QR code of `data` with its top-left corner at (left, top), no wider than `max_px` including a 2-module quiet zone
/// on a white plate.
fn qr<D: DrawTarget<Color = Rgb565>>(target: &mut D, data: &str, (left, top): (i32, i32), max_px: u32) {
    const QUIET: i32 = 2;

    let Ok(code) = QrCode::encode_text(data, QrCodeEcc::Medium) else {
        return;
    };
    let modules = code.size();
    let scale = (max_px as i32 / (modules + 2 * QUIET)).max(1);
    let side = (modules + 2 * QUIET) * scale;

    round_rect(target, (left, top, side as u32, side as u32), 6, WHITE, CANVAS);

    for y in 0..modules {
        for x in 0..modules {
            if code.get_module(x, y) {
                fill_rect(
                    target,
                    left + (x + QUIET) * scale,
                    top + (y + QUIET) * scale,
                    scale as u32,
                    scale as u32,
                    CANVAS,
                );
            }
        }
    }
}

/// The device flow's code: the QR carries the complete verification URI, the code is typed as a fallback.
fn pairing_screen<D: DrawTarget<Color = Rgb565>>(target: &mut D, pairing: Option<&Pairing>) {
    background(target);
    header(target, None, false, None);

    let Some(pairing) = pairing else {
        text_centered(target, "Not linked yet", 56, &P14, TEXT);

        for (i, line) in ["The pairing code shows up here", "once the node is online."]
            .iter()
            .enumerate()
        {
            text_centered(target, line, 90 + i as i32 * 16, &P9, TEXT_2);
        }

        return;
    };

    qr(target, &pairing.uri, (M, 30), 132);

    text(target, "Pair this node", (QR_TEXT_X, 32), &P12, TEXT);
    text(target, "Your code", (QR_TEXT_X, 58), &P9, TEXT_3);
    text(target, &pairing.user_code, (QR_TEXT_X, 72), &P18, TEXT);
    text(target, "Scan with your phone", (QR_TEXT_X, 104), &P9, TEXT_2);
    text(target, "to link this node", (QR_TEXT_X, 118), &P9, TEXT_2);
    text(target, "Waiting for approval...", (QR_TEXT_X, 150), &P9, TEXT_3);
}

/// The setup access point: the name, the password and the QR that joins it.
fn no_wifi<D: DrawTarget<Color = Rgb565>>(target: &mut D, access_point: &AccessPoint) {
    background(target);
    header(target, None, false, None);
    qr(
        target,
        &rh_fw_logic::portal::wifi_qr(&access_point.ssid, &access_point.password),
        (M, 30),
        132,
    );

    text(target, "No Wi-Fi", (QR_TEXT_X, 32), &P12, WARN);
    text(target, "Join this network", (QR_TEXT_X, 56), &P9, TEXT_3);
    text(
        target,
        &shorten_middle(&access_point.ssid, 26),
        (QR_TEXT_X, 69),
        &P10,
        TEXT,
    );
    text(target, "Password", (QR_TEXT_X, 90), &P9, TEXT_3);
    text(
        target,
        &shorten_middle(&access_point.password, 26),
        (QR_TEXT_X, 103),
        &P10,
        TEXT,
    );
    text(target, "The setup page opens", (QR_TEXT_X, 134), &P9, TEXT_3);
    text(target, "by itself", (QR_TEXT_X, 148), &P9, TEXT_3);
}

/// The logo with ripples (`phase` 0..1 loops) and what the node is doing now.
fn boot<D: DrawTarget<Color = Rgb565>>(target: &mut D, phase: f32, step: &str) {
    const SIZE: u32 = 76;
    const TEXT_X: i32 = 176;
    let centre = (88.0, 88.0);

    background(target);

    for offset in [0.0, 0.5] {
        let p = (phase + offset).fract();

        ring(
            target,
            centre,
            48.0 + 24.0 * p,
            2.0,
            mix(BRAND, CANVAS, ((1.0 - p) * 150.0) as u8),
            CANVAS,
        );
    }

    logo::draw_tile(target, (88 - SIZE as i32 / 2, 88 - SIZE as i32 / 2), SIZE, CANVAS);
    text(target, "RunHarvester", (TEXT_X, 52), &P14, TEXT);
    text(target, "NODE", (TEXT_X, 74), &P9, ACCENT);
    text(target, step, (TEXT_X, 100), &P9, TEXT_2);

    for dot in 0..3 {
        let active = (phase * 3.0) as i32 == dot;

        disc(
            target,
            ((TEXT_X + 3 + dot * 14) as f32, 128.0),
            3.0,
            if active { ACCENT } else { TEXT_OFF },
            CANVAS,
        );
    }
}
