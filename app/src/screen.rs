//! The screen thread: owns the panel and the buttons, builds the scene from the node model,
//! draws it into a frame buffer in PSRAM and flushes it about five times a second. Everything it decides (gestures,
//! dimming, which scene) is `rh-fw-ui` and tested on the host; this file only wires it to the hardware and the node.
//!
//! It starts before the network does, so the boot logo is on the glass from the first second. The node (`Shared`) is
//! attached once the runtime runs; until then the scene is the boot screen with the step the firmware reports.
//!
//! The thread does not touch flash (no NVS, no file system): what it shows that comes from flash (node id, network name)
//! is prepared by the caller and handed over with [`Screen::set_device`], so the stack lives in PSRAM (16 KB that cost no
//! internal RAM; the feature `internal-stack` takes 12 KB of internal RAM instead). The thread is pinned to the core of
//! the runtime thread: in QEMU, with the screen thread on the other core, the node panicked at an NVS commit in about
//! one boot in four (a double exception at the flash write, cause not found), pinned in one of fourteen (see README).

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use esp_idf_svc::sys;
#[cfg(feature = "qemu")]
use rh_fw_logic::serial::Press;
use rh_fw_logic::{model::Status, supervisor::Shared};
use rh_fw_ui::{
    gfx::Frame,
    input::{Action, Controller, Gesture},
    screens,
    view::{AccessPoint, DeviceInfo, Pairing, Scene},
};

use crate::panel::{self, Panel};

/// Redraw rate: five times a second is plenty for a status display and keeps the CPU free for the tunnel. A beat whose
/// scene paints the same picture as the last one ([`Scene::shows_same`]) is skipped.
const FRAME_INTERVAL: Duration = Duration::from_millis(200);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Length of one pulse of the boot logo.
const PULSE_MS: u64 = 1600;
/// Stack of the screen thread. Measured use in QEMU (with its panel code) 4.6 KB; 6 KB internal did not do better than
/// 12 KB in the boot test, but is not worth the doubt.
#[cfg(not(feature = "internal-stack"))]
const STACK_BYTES: usize = 16 * 1024;
#[cfg(feature = "internal-stack")]
const STACK_BYTES: usize = 12 * 1024;
/// Timing of draw and flush is logged every this many frames (30 s).
const REPORT_EVERY: u32 = 150;

#[derive(Default)]
struct Inner {
    step: String,
    node: Option<Shared>,
    device: DeviceInfo,
    pairing: Option<Pairing>,
    /// The setup network: while it is set the screen shows the "No Wi-Fi" screen with its QR, before and
    /// after the node is attached.
    setup: Option<AccessPoint>,
    /// The factory reset is running: the screen says so until the chip restarts.
    resetting: bool,
    gestures: VecDeque<Gesture>,
    /// Dev: a status to show instead of the real one (`uistatus`).
    forced: Option<Status>,
    dim_after: Option<Duration>,
}

#[derive(Clone)]
pub struct Screen {
    inner: Arc<Mutex<Inner>>,
    /// Something in `inner` the thread has to look at (gestures, dim delay); it does not lock for that otherwise.
    changed: Arc<AtomicBool>,
    /// Both buttons were held 10 s: the screen thread may not touch flash, the runtime does the erasing.
    reset: Arc<AtomicBool>,
}

impl Screen {
    pub fn start() -> Self {
        let screen = Self {
            inner: Arc::new(Mutex::new(Inner {
                step: "Starting".to_owned(),
                ..Inner::default()
            })),
            changed: Arc::default(),
            reset: Arc::default(),
        };
        let (inner, changed, reset) = (screen.inner.clone(), screen.changed.clone(), screen.reset.clone());

        // The next thread this one creates is pinned to the core of the runtime thread and gets its stack from PSRAM
        // (`CONFIG_FREERTOS_TASK_CREATE_ALLOW_EXT_MEM` and `CONFIG_SPIRAM_ALLOW_STACK_EXTERNAL_MEMORY` are on); the setting
        // is taken back right after.
        // SAFETY: plain pthread configuration calls for the calling thread.
        unsafe {
            let mut config = sys::esp_pthread_get_default_config();

            config.pin_to_core = esp_idf_svc::hal::cpu::core() as i32;
            config.thread_name = c"screen".as_ptr();
            // Same priority as the runtime thread (esp-idf's main task): a status display must not starve the tunnel.
            config.prio = 1;
            #[cfg(not(feature = "internal-stack"))]
            {
                config.stack_alloc_caps = sys::MALLOC_CAP_SPIRAM | sys::MALLOC_CAP_8BIT;
            }
            sys::esp_pthread_set_cfg(&config);
        }

        let spawned = thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn(move || run(inner, changed, reset));

        // SAFETY: back to the default configuration for every other thread.
        unsafe {
            sys::esp_pthread_set_cfg(&sys::esp_pthread_get_default_config());
        }

        spawned.expect("spawn screen thread");

        screen
    }

    /// What the boot screen says the node is doing.
    pub fn step(&self, text: &str) {
        self.inner.lock().expect("screen lock").step = text.to_owned();
    }

    /// The tunnel exists: from now on the screen shows its state.
    pub fn attach(&self, node: Shared) {
        self.inner.lock().expect("screen lock").node = Some(node);
    }

    /// The device flow's code (shown while the node is signed out); `None` once it is gone.
    pub fn set_pairing(&self, pairing: Option<Pairing>) {
        self.inner.lock().expect("screen lock").pairing = pairing;
    }

    /// The setup network to join (the "No Wi-Fi" screen), `None` when the setup is over.
    pub fn set_setup(&self, access_point: Option<AccessPoint>) {
        self.inner.lock().expect("screen lock").setup = access_point;
    }

    /// Shows "Resetting..." (the revoke may take a few seconds); gives the screen thread a moment to draw it.
    pub fn show_resetting(&self) {
        self.inner.lock().expect("screen lock").resetting = true;
        thread::sleep(2 * FRAME_INTERVAL);
    }

    /// True once after the factory-reset gesture.
    pub fn take_reset(&self) -> bool {
        self.reset.swap(false, Ordering::AcqRel)
    }

    /// The facts of the service screen; read from flash and the radio by the caller, the screen thread cannot.
    pub fn set_device(&self, device: DeviceInfo) {
        self.inner.lock().expect("screen lock").device = device;
    }

    /// A gesture that came over serial (QEMU has no buttons).
    #[cfg(feature = "qemu")]
    pub fn press(&self, press: Press) {
        self.inner.lock().expect("screen lock").gestures.push_back(match press {
            Press::Short => Gesture::Short,
            Press::Long => Gesture::Long,
            Press::Both => Gesture::BothHeld,
        });
        self.changed.store(true, Ordering::Release);
    }

    #[cfg(feature = "dev-insecure")]
    pub fn set_dim_after(&self, after: Option<Duration>) {
        self.inner.lock().expect("screen lock").dim_after = after;
        self.changed.store(true, Ordering::Release);
    }

    #[cfg(feature = "dev-insecure")]
    pub fn force_status(&self, status: Option<Status>) {
        self.inner.lock().expect("screen lock").forced = status;
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn run(inner: Arc<Mutex<Inner>>, changed: Arc<AtomicBool>, reset: Arc<AtomicBool>) {
    let mut panel = match Panel::new() {
        Ok(panel) => panel,
        Err(error) => {
            log::error!("screen: panel not available: {error}");
            return;
        }
    };
    let mut frame = Frame::new();
    let started = Instant::now();
    let elapsed_ms = || started.elapsed().as_millis() as u64;
    let mut controller = Controller::new(0);
    let mut next_frame = Instant::now();
    let mut last_name = String::new();
    let mut last_dimmed = false;
    let mut drawn_page = controller.page();
    let mut drawn_percent = 100;
    let mut drawn_scene: Option<Scene> = None;
    let mut frames = 0u32;
    // Total and worst time of drawing and of flushing since the last report.
    let mut timing = [Duration::ZERO; 4];

    log::info!("screen: panel up, frame {} B", frame.pixels().len() * 2);

    loop {
        let now = elapsed_ms();
        let (left, right) = panel::buttons();
        let mut actions: Vec<Action> = controller.poll(now, left, right).into_iter().collect();

        if changed.swap(false, Ordering::Acquire) {
            let (gestures, dim) = {
                let mut inner = inner.lock().expect("screen lock");

                (std::mem::take(&mut inner.gestures), inner.dim_after)
            };

            controller.set_dim_timeout(dim.map_or(rh_fw_ui::input::DIM_AFTER_MS, |after| after.as_millis() as u64));

            for gesture in gestures {
                actions.extend(controller.inject(now, gesture));
            }
        }

        for action in actions {
            match action {
                Action::TogglePause => {
                    let node = inner.lock().expect("screen lock").node.clone();

                    if let Some(node) = node {
                        let paused = !node.gate.manual_paused();

                        node.set_manual_pause(paused, unix_now());
                        log::info!("{}", if paused { "paused by the owner" } else { "resumed" });
                    }
                }
                Action::FactoryReset => {
                    log::warn!("factory reset requested (both buttons held 10 s)");
                    reset.store(true, Ordering::Release);
                }
            }
        }

        if controller.dimmed() != last_dimmed {
            last_dimmed = controller.dimmed();
            log::info!("screen: {}", if last_dimmed { "dimmed" } else { "awake" });
        }

        // A change of page or brightness is shown at once, the rest on the five-per-second beat.
        let forced = controller.page() != drawn_page || controller.backlight_percent() != drawn_percent;

        if Instant::now() >= next_frame || forced {
            next_frame = Instant::now() + FRAME_INTERVAL;
            drawn_page = controller.page();
            drawn_percent = controller.backlight_percent();

            let drawing = Instant::now();
            let scene = {
                let inner = inner.lock().expect("screen lock");

                match (&inner.setup, &inner.node) {
                    _ if inner.resetting => Scene::Boot {
                        phase: (now % PULSE_MS) as f32 / PULSE_MS as f32,
                        step: "Resetting...".to_owned(),
                    },
                    (Some(access_point), _) => Scene::NoWifi(access_point.clone()),
                    (None, Some(node)) => {
                        let mut snapshot = node.model.snapshot(Instant::now());

                        if let Some(status) = inner.forced.clone() {
                            snapshot.status = status;
                        }

                        controller.scene(now, snapshot, inner.device.clone(), inner.pairing.clone())
                    }
                    (None, None) => Scene::Boot {
                        phase: (now % PULSE_MS) as f32 / PULSE_MS as f32,
                        step: inner.step.clone(),
                    },
                }
            };
            if !forced && drawn_scene.as_ref().is_some_and(|drawn| drawn.shows_same(&scene)) {
                thread::sleep(POLL_INTERVAL);
                continue;
            }

            let name = scene.name();

            if name != last_name {
                log::info!("screen: {name}");
                last_name = name.to_owned();
            }

            screens::draw(&mut frame, &scene);

            let flushing = Instant::now();

            // A failed flush leaves `drawn_scene` empty, so the next beat tries again.
            drawn_scene = None;

            match panel.flush(&frame, controller.backlight_percent()) {
                Ok(()) => drawn_scene = Some(scene),
                Err(error) => log::warn!("screen: flush failed: {error}"),
            }

            let (draw, flush) = (flushing - drawing, flushing.elapsed());

            timing[0] += draw;
            timing[1] = timing[1].max(draw);
            timing[2] += flush;
            timing[3] = timing[3].max(flush);
            frames += 1;

            if frames == 25 || frames % REPORT_EVERY == 0 {
                // SAFETY: reads the stack mark of the calling task.
                let free = unsafe { sys::uxTaskGetStackHighWaterMark(std::ptr::null_mut()) };
                let counted = if frames == 25 { 25 } else { REPORT_EVERY } as u128;

                log::info!(
                    "screen: {frames} frames, draw {} ms (max {}), flush {} ms (max {}), stack never below {free} B free of {STACK_BYTES}",
                    timing[0].as_millis() / counted,
                    timing[1].as_millis(),
                    timing[2].as_millis() / counted,
                    timing[3].as_millis()
                );
                timing = [Duration::ZERO; 4];
            }
        }

        thread::sleep(POLL_INTERVAL);
    }
}
