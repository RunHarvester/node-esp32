//! Pairing and factory reset at run time: the node without a sign-in asks for a device code and waits for the
//! owner to approve it in the dashboard; both buttons held 10 s wipe the node.

use std::time::{Duration, Instant};

use rh_fw_logic::{
    account::Account,
    api::Api,
    device_flow::{DeviceAuth, Flow, Outcome},
    model::Status,
    store::Store,
    supervisor::Shared,
};
use rh_fw_ui::view::Pairing;

use crate::screen::Screen;

/// After a failed request (network, server) the same code is asked about again after this long.
const RETRY: Duration = Duration::from_secs(10);
const WATCH: Duration = Duration::from_millis(500);

/// Whenever the node has no sign-in (first start, a lost sign-in, a revoked device) it pairs again: shows a code, polls
/// until the owner approves it, stores the tokens and wakes the supervisor. Never returns.
pub async fn pair<S: Store, A: Api + DeviceAuth>(account: &Account<S, A>, shared: &Shared, screen: &Screen) {
    loop {
        while !matches!(shared.model.status(Instant::now()), Status::SignedOut | Status::Revoked) {
            tokio::time::sleep(WATCH).await;
        }

        let tokens = approved(account.api(), screen).await;

        screen.set_pairing(None);

        match account.provision(&tokens.refresh_token) {
            Ok(()) => {
                log::info!("pairing: approved, the tokens are stored");
                shared.wake.notify_one();
            }
            Err(error) => log::error!("pairing: the tokens could not be stored: {error}"),
        }

        // The supervisor leaves the signed-out state on the wake-up; do not look before it had the time.
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// Codes and polls (`slow_down` and a dead code are handled by the flow) until the tokens come.
async fn approved<A: DeviceAuth>(api: &A, screen: &Screen) -> rh_fw_logic::api::TokenSet {
    let mut flow = Flow::new(api);

    loop {
        let wait = match flow.step(Instant::now()) {
            Ok(Outcome::NewCode { user_code, uri, wait }) => {
                log::info!("pairing: code {user_code} is on the screen");
                screen.set_pairing(Some(Pairing { uri, user_code }));
                wait
            }
            Ok(Outcome::Wait(wait)) => wait,
            Ok(Outcome::Granted(tokens)) => return tokens,
            Err(error) => {
                log::warn!("pairing: {error}; trying again");
                RETRY
            }
        };

        tokio::time::sleep(wait).await;
    }
}

/// Waits for the gesture of the screen thread, then wipes the node (see [`factory_reset`]).
pub async fn watch_reset<S: Store, A: Api>(account: &Account<S, A>, screen: &Screen) {
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;

        if screen.take_reset() {
            factory_reset(account, screen);
        }
    }
}

/// Revokes the sign-in on the server if it can (best effort, at most `rh_fw_logic::api::REVOKE_TIMEOUT`), erases everything
/// the node stored (tokens, device key, Wi-Fi, limits, counters) and restarts into the setup.
///
/// Only namespaces of the `nvs` partition are erased (ours, and the driver's through `esp_wifi_restore`). Never the
/// `nvs_keys` partition and nothing else on the flash: a product board keeps the key of its encrypted `nvs` there, and without it the partition could not be read again. For the same reason there is no whole-flash erase.
pub fn factory_reset<S: Store, A: Api>(account: &Account<S, A>, screen: &Screen) -> ! {
    log::warn!("factory reset: revoking the sign-in and erasing the node");
    screen.show_resetting();

    if let Err(error) = account.sign_out() {
        log::warn!("factory reset: the sign-in could not be erased one by one: {error}");
    }

    if let Err(error) = account.store().erase_all() {
        log::error!("factory reset: the storage was not erased: {error}");
    }

    #[cfg(feature = "board")]
    // SAFETY: drops the Wi-Fi settings the driver keeps in its own NVS namespace; fails harmlessly when it is not up.
    unsafe {
        esp_idf_svc::sys::esp_wifi_restore();
    }

    log::warn!("factory reset: done, restarting");

    // SAFETY: restarts the chip.
    unsafe { esp_idf_svc::sys::esp_restart() };

    #[allow(unreachable_code)]
    loop {}
}
