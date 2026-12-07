//! OAuth device flow (RFC 8628) for pairing the node with an account: ask for a code, show it, poll
//! the token endpoint until the owner approves it in the dashboard. The client is a small state machine so it runs
//! in host tests against a fake; the firmware only sleeps between steps and shows what the steps return.

use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::{api::TokenSet, Result};

/// RFC 8628 3.5: every `slow_down` makes the polling interval five seconds longer.
pub const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
/// The server's numbers are not trusted blindly: a huge value would overflow `Instant` arithmetic.
const MAX_EXPIRES: u64 = 3600;
const MAX_INTERVAL: u64 = 300;

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    /// What the QR code on the screen carries; the plain URI when the server has no complete one.
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    #[serde(default = "default_expires_in")]
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_expires_in() -> u64 {
    600
}

fn default_interval() -> u64 {
    5
}

/// What one poll of the token endpoint says. On a device grant HTTP 400 is an answer, not a lost sign-in.
#[derive(Debug)]
pub enum Poll {
    Granted(TokenSet),
    Pending,
    SlowDown,
    /// `expired_token`, and `invalid_grant` (the server no longer knows the code).
    Expired,
    Denied,
}

pub trait DeviceAuth {
    fn start(&self) -> Result<DeviceCode>;
    fn poll(&self, device_code: &str) -> Result<Poll>;
}

#[derive(Debug)]
pub enum Outcome {
    /// A fresh code: show it (the first one, or after the old one expired or was refused), then wait `wait`.
    NewCode {
        user_code: String,
        uri: String,
        wait: Duration,
    },
    Wait(Duration),
    Granted(TokenSet),
}

struct Active {
    code: DeviceCode,
    interval: Duration,
    expires: Instant,
}

pub struct Flow<'a, A: DeviceAuth> {
    api: &'a A,
    active: Option<Active>,
}

impl<'a, A: DeviceAuth> Flow<'a, A> {
    pub fn new(api: &'a A) -> Self {
        Self { api, active: None }
    }

    /// One request. An error (network, server) keeps the code, so the caller may simply try again later.
    pub fn step(&mut self, now: Instant) -> Result<Outcome> {
        let Some(active) = self.active.as_mut() else {
            return self.begin(now);
        };

        if now >= active.expires {
            return self.begin(now);
        }

        match self.api.poll(&active.code.device_code)? {
            Poll::Granted(tokens) => {
                self.active = None;
                Ok(Outcome::Granted(tokens))
            }
            Poll::Pending => Ok(Outcome::Wait(active.interval)),
            Poll::SlowDown => {
                active.interval = (active.interval + SLOW_DOWN_STEP).min(Duration::from_secs(MAX_INTERVAL));
                Ok(Outcome::Wait(active.interval))
            }
            // An expired or refused code is replaced by a new one at once.
            Poll::Expired | Poll::Denied => self.begin(now),
        }
    }

    fn begin(&mut self, now: Instant) -> Result<Outcome> {
        let code = self.api.start()?;
        let interval = Duration::from_secs(code.interval.clamp(1, MAX_INTERVAL));
        let outcome = Outcome::NewCode {
            user_code: code.user_code.clone(),
            uri: code
                .verification_uri_complete
                .clone()
                .unwrap_or_else(|| code.verification_uri.clone()),
            wait: interval,
        };

        self.active = Some(Active {
            expires: now + Duration::from_secs(code.expires_in.min(MAX_EXPIRES)),
            interval,
            code,
        });

        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque};

    use super::*;
    use crate::Error;

    /// Answers the polls from a script and hands out codes `code-1`, `code-2`, ...
    struct Script {
        polls: RefCell<VecDeque<Result<Poll>>>,
        started: RefCell<u32>,
        expires_in: u64,
    }

    impl Script {
        fn new(polls: Vec<Result<Poll>>) -> Self {
            Self {
                polls: RefCell::new(polls.into()),
                started: RefCell::new(0),
                expires_in: 600,
            }
        }
    }

    impl DeviceAuth for Script {
        fn start(&self) -> Result<DeviceCode> {
            let n = {
                *self.started.borrow_mut() += 1;
                *self.started.borrow()
            };

            Ok(DeviceCode {
                device_code: format!("device-{n}"),
                user_code: format!("CODE-{n}"),
                verification_uri: "https://example.test/device".into(),
                verification_uri_complete: Some(format!("https://example.test/device?user_code=CODE-{n}")),
                expires_in: self.expires_in,
                interval: 5,
            })
        }

        fn poll(&self, device_code: &str) -> Result<Poll> {
            assert!(device_code.starts_with("device-"));
            self.polls.borrow_mut().pop_front().expect("unexpected poll")
        }
    }

    fn tokens() -> TokenSet {
        TokenSet {
            access_token: "access".into(),
            refresh_token: "refresh".into(),
            expires_in: 900,
        }
    }

    /// Pending -> token; `slow_down` adds 5 s each time; an expired or refused code (and a code past its
    /// lifetime) is replaced by a new one; a failed request keeps the code.
    #[test]
    fn polls_until_approved_slows_down_and_replaces_dead_codes() {
        let script = Script::new(vec![
            Ok(Poll::Pending),
            Ok(Poll::SlowDown),
            Ok(Poll::SlowDown),
            Err(Error::Transport("offline".into())),
            Ok(Poll::Pending),
            Ok(Poll::Expired),
            Ok(Poll::Denied),
            Ok(Poll::Granted(tokens())),
        ]);
        let mut flow = Flow::new(&script);
        let now = Instant::now();
        let secs = |step: Result<Outcome>| match step.unwrap() {
            Outcome::Wait(wait) => wait.as_secs(),
            other => panic!("expected a wait, got {other:?}"),
        };

        match flow.step(now).unwrap() {
            Outcome::NewCode { user_code, uri, wait } => {
                assert_eq!(user_code, "CODE-1");
                assert_eq!(uri, "https://example.test/device?user_code=CODE-1");
                assert_eq!(wait, Duration::from_secs(5));
            }
            other => panic!("expected a code, got {other:?}"),
        }

        assert_eq!(secs(flow.step(now)), 5, "pending");
        assert_eq!(secs(flow.step(now)), 10, "slow_down");
        assert_eq!(secs(flow.step(now)), 15, "slow_down again");
        assert!(flow.step(now).is_err(), "a network error is reported");
        assert_eq!(secs(flow.step(now)), 15, "the code and the interval survive it");

        // Expired: a new code at once, and the interval starts again at the server's value.
        assert!(matches!(flow.step(now).unwrap(), Outcome::NewCode { user_code, .. } if user_code == "CODE-2"));
        // Refused: another one.
        assert!(matches!(flow.step(now).unwrap(), Outcome::NewCode { user_code, .. } if user_code == "CODE-3"));
        assert!(matches!(flow.step(now).unwrap(), Outcome::Granted(_)));
        assert_eq!(*script.started.borrow(), 3);

        // A server that sends absurd numbers does not make the node panic.
        let mut silly = Script::new(vec![]);

        silly.expires_in = u64::MAX;
        assert!(matches!(Flow::new(&silly).step(now).unwrap(), Outcome::NewCode { .. }));

        // A code that outlived `expires_in` is replaced without asking the server.
        let script = Script::new(vec![]);
        let mut flow = Flow::new(&script);

        flow.step(now).unwrap();
        assert!(matches!(
            flow.step(now + Duration::from_secs(601)).unwrap(),
            Outcome::NewCode { user_code, .. } if user_code == "CODE-2"
        ));
    }
}
