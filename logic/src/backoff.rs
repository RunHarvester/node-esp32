//! Reconnect delays; same as `rh-node-core::backoff` (copied: that crate pulls reqwest and keyring).

use std::time::Duration;

pub const BACKOFF_BASE: Duration = Duration::from_secs(1);
pub const BACKOFF_CAP: Duration = Duration::from_secs(60);

/// Exponential delay capped at [`BACKOFF_CAP`], with "equal jitter": half fixed, half random.
/// `jitter` is in `0.0..=1.0`.
pub fn backoff_delay(attempt: u32, jitter: f64) -> Duration {
    let exponential = BACKOFF_BASE
        .saturating_mul(2u32.saturating_pow(attempt))
        .min(BACKOFF_CAP);
    let half = exponential / 2;

    half + half.mul_f64(jitter.clamp(0.0, 1.0))
}
