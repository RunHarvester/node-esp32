//! Free-memory floor: below it a new proxied connection is refused instead of risking a reboot.

use std::sync::Mutex;

/// Free bytes of the two heaps that matter on the board.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Free {
    pub internal: usize,
    pub psram: usize,
}

impl Free {
    fn below(&self, floor: &Free) -> bool {
        self.internal < floor.internal || self.psram < floor.psram
    }
}

/// What a new connection needs at least: lwIP and TLS state in internal RAM, stream and relay buffers in PSRAM.
pub const DEFAULT_FLOOR: Free = Free {
    internal: 32 * 1024,
    psram: 256 * 1024,
};

/// This build is for the ESP32-C3 (RISC-V, no PSRAM, about 400 KB of RAM) and not for the ESP32-S3.
/// The target decides, so one source tree cannot be built with the other chip's limits.
pub const IS_SMALL_BOARD: bool = cfg!(target_arch = "riscv32");

pub struct MemoryGuard {
    probe: Box<dyn Fn() -> Free + Send + Sync>,
    floor: Mutex<Free>,
}

impl MemoryGuard {
    pub fn new(probe: impl Fn() -> Free + Send + Sync + 'static, floor: Free) -> Self {
        Self {
            probe: Box::new(probe),
            floor: Mutex::new(floor),
        }
    }

    pub fn floor(&self) -> Free {
        *self.floor.lock().expect("floor lock")
    }

    pub fn set_floor(&self, floor: Free) {
        *self.floor.lock().expect("floor lock") = floor;
    }

    /// The free memory when it is below the floor.
    pub fn shortage(&self) -> Option<Free> {
        self.shortage_below(self.floor())
    }

    /// The free memory when it is below `floor`: what a bigger consumer than a connection (a UDP association) needs.
    pub fn shortage_below(&self, floor: Free) -> Option<Free> {
        let free = (self.probe)();

        free.below(&floor).then_some(free)
    }
}
