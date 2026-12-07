//! The node's screen: everything that does not need esp-idf, so it runs and is tested on the host.
//!
//! * [`screens::draw`] paints a [`view::Scene`] into any RGB565 `DrawTarget` (320 x 170, [`gfx::Frame`] is one).
//! * [`input::Controller`] turns the two buttons (or serial gestures) into page changes and actions and keeps the
//!   dimming.
//! * `cargo run --example preview -- <dir>` renders every screen to PNG, see [`demo`].
//!
//! The firmware (`app/src/screen.rs`) owns the panel: it builds the scene from the node model, draws it into a
//! [`gfx::Frame`] and flushes that to the ST7789 (board) or the QEMU RGB panel.

pub mod demo;
pub mod format;
pub mod gfx;
pub mod input;
pub mod logo;
pub mod screens;
pub mod theme;
pub mod view;
