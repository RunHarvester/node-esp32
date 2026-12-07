//! First start: the setup access point and portal run until the owner submits a network the node can
//! really join (a Wi-Fi network, or with the `lte` feature the LTE modem). A wrong password does not end the setup: the portal shows the error and stays up. The platform
//! side (the HTTP server, the radio, the buttons) is the [`Device`]; the order of events is here, testable on the host.

use crate::{
    lte::Uplink,
    portal::{self, Form},
    store::{Store, AP_PASS, LTE_APN, SETUP_DONE, UPLINK, WIFI_PASS, WIFI_SSID},
    Result,
};

pub trait Device {
    /// Blocks until the owner submits a valid form. `error` is why the previous one was not taken, for the page.
    fn wait_form(&mut self, error: Option<&str>) -> Form;
    /// Tries the network of the form: the Wi-Fi, or the LTE modem (the portal shows "connecting" meanwhile). The reason it failed, if it did.
    fn join(&mut self, form: &Form) -> std::result::Result<(), String>;
    /// The network works: the portal says so and the setup network goes away.
    fn done(&mut self);
}

/// The setup access point's name and password. The password is made once and kept in the store until the setup is
/// over, so a restart in the middle shows the same one.
pub fn access_point(store: &impl Store, mac: [u8; 6], random: impl FnMut() -> u32) -> Result<(String, String)> {
    let password = match store.get(AP_PASS)? {
        Some(password) => password,
        None => {
            let password = portal::ap_password(random);

            store.set(AP_PASS, &password)?;
            password
        }
    };

    Ok((portal::ap_name(mac), password))
}

/// Runs until a network joined; then Wi-Fi and limits are stored and `SETUP_DONE` is set (last, so a power cut in the
/// middle repeats the setup).
pub fn run(device: &mut impl Device, store: &impl Store) -> Result<()> {
    let mut error: Option<String> = None;

    let form = loop {
        let form = device.wait_form(error.as_deref());

        match device.join(&form) {
            Ok(()) => break form,
            Err(reason) => {
                log::warn!("setup: the network was not joined: {reason}");
                error = Some(reason);
            }
        }
    };

    // One network, chosen here; only its settings are written (a reset erases everything, so the other kind's
    // are not there; a half-finished earlier setup could have left some, and they are never read for this uplink).
    match form.uplink {
        Uplink::Wifi => {
            store.set(WIFI_SSID, &form.ssid)?;
            store.set(WIFI_PASS, &form.password)?;
        }
        Uplink::Lte => store.set(LTE_APN, &form.apn)?,
    }

    store.set(UPLINK, form.uplink.as_str())?;
    form.limits.save(store)?;
    store.set(SETUP_DONE, "1")?;

    // The node is set up now: a failure here must not fail the start, the leftover password is harmless.
    if let Err(error) = store.delete(AP_PASS) {
        log::warn!("setup: the access point password was not erased: {error}");
    }

    device.done();

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::{gate::Limits, store::MemoryStore};

    struct Owner {
        /// (typed password, does the network accept it)
        attempts: VecDeque<(&'static str, bool)>,
        /// The error each `wait_form` was given.
        shown: Vec<Option<String>>,
        done: bool,
    }

    impl Device for Owner {
        fn wait_form(&mut self, error: Option<&str>) -> Form {
            self.shown.push(error.map(str::to_owned));

            Form {
                ssid: "Home".into(),
                password: self.attempts[0].0.into(),
                limits: Limits {
                    month_mb: 50_000,
                    rate_kbit: 8000,
                },
                ..Default::default()
            }
        }

        fn join(&mut self, _: &Form) -> std::result::Result<(), String> {
            match self.attempts.pop_front().unwrap().1 {
                true => Ok(()),
                false => Err("Could not join: wrong password?".into()),
            }
        }

        fn done(&mut self) {
            self.done = true;
        }
    }

    /// A wrong Wi-Fi password sends the owner back to the form with the error and stores nothing; the right
    /// one stores the network and the limits and finishes the setup. The access point password survives restarts
    /// until then.
    #[test]
    fn wrong_wifi_password_returns_to_the_form_with_the_error() {
        let store = MemoryStore::default();
        let mac = [0, 0, 0, 0, 0x3F, 0xA2];
        let (name, password) = access_point(&store, mac, || 7).unwrap();

        assert_eq!(name, "RunHarvester-3FA2");
        assert_eq!(
            access_point(&store, mac, || 99).unwrap().1,
            password,
            "same password after a restart"
        );

        let mut owner = Owner {
            attempts: VecDeque::from([("wrong-pass", false), ("also-wrong", false), ("right-pass", true)]),
            shown: Vec::new(),
            done: false,
        };

        run(&mut owner, &store).unwrap();

        let error = Some("Could not join: wrong password?".to_owned());

        assert_eq!(owner.shown, [None, error.clone(), error]);
        assert!(owner.done);
        assert_eq!(store.get(WIFI_SSID).unwrap().as_deref(), Some("Home"));
        assert_eq!(store.get(WIFI_PASS).unwrap().as_deref(), Some("right-pass"));
        assert_eq!(
            Limits::load(&store),
            Limits {
                month_mb: 50_000,
                rate_kbit: 8000
            }
        );
        assert!(store.get(SETUP_DONE).unwrap().is_some());
        assert!(
            store.get(AP_PASS).unwrap().is_none(),
            "the access point password is gone with the setup"
        );
        assert_eq!(Uplink::load(&store), Uplink::Wifi);
    }

    /// The LTE choice stores the APN and the uplink and no Wi-Fi at all; the modem failing to
    /// register (no SIM, no coverage) sends the owner back to the form like a wrong Wi-Fi password.
    #[test]
    fn the_lte_choice_is_stored_without_wifi_after_the_modem_came_up() {
        struct Modem {
            tries: u32,
        }

        impl Device for Modem {
            fn wait_form(&mut self, _: Option<&str>) -> Form {
                Form {
                    uplink: Uplink::Lte,
                    apn: "internet".into(),
                    ..Default::default()
                }
            }

            fn join(&mut self, form: &Form) -> std::result::Result<(), String> {
                assert_eq!(form.uplink, Uplink::Lte);
                self.tries += 1;

                if self.tries < 2 {
                    Err("The SIM is not registered.".into())
                } else {
                    Ok(())
                }
            }

            fn done(&mut self) {}
        }

        let store = MemoryStore::default();
        let mut modem = Modem { tries: 0 };

        run(&mut modem, &store).unwrap();

        assert_eq!(modem.tries, 2);
        assert_eq!(Uplink::load(&store), Uplink::Lte);
        assert_eq!(store.get(LTE_APN).unwrap().as_deref(), Some("internet"));
        assert!(store.get(WIFI_SSID).unwrap().is_none() && store.get(WIFI_PASS).unwrap().is_none());
        assert!(store.get(SETUP_DONE).unwrap().is_some());
    }
}
