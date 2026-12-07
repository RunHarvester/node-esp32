//! LTE without esp-idf: which uplink the owner chose, what the A7670E answers to the AT commands
//! the firmware sends (the chat itself is `app/src/lte.rs`) and when the PPP address changing must end the tunnel.

use std::time::Duration;

use crate::store::{Store, UPLINK};

/// The PPP link carries the AT channel's only UART, so the signal is read by stepping out of data mode for a moment;
/// that costs a few seconds of traffic, so it happens this rarely.
pub const SIGNAL_REFRESH: Duration = Duration::from_secs(300);

/// The one network the node uses: chosen in the portal, kept in NVS, never switched by the firmware itself
/// (a silent switch would change the exit address under the pool's feet).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Uplink {
    #[default]
    Wifi,
    Lte,
}

impl Uplink {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Lte => "lte",
        }
    }

    /// Anything but `lte` is Wi-Fi: a node set up before LTE support has no stored choice.
    pub fn parse(text: &str) -> Self {
        if text.trim() == "lte" {
            Self::Lte
        } else {
            Self::Wifi
        }
    }

    pub fn load(store: &impl Store) -> Self {
        store
            .get(UPLINK)
            .ok()
            .flatten()
            .map_or(Self::Wifi, |text| Self::parse(&text))
    }
}

/// `+CSQ` signal quality, 0..=31 (99 = unknown, which is not a `Signal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signal(u8);

impl Signal {
    pub fn dbm(self) -> i32 {
        -113 + 2 * i32::from(self.0)
    }
}

/// 0..=4 bars for a cellular level in dBm (an LTE modem reports lower levels than a Wi-Fi radio at the same quality, so the
/// Wi-Fi scale of the screen does not fit).
pub fn bars(dbm: i32) -> u8 {
    match dbm {
        -75.. => 4,
        -85..=-76 => 3,
        -95..=-86 => 2,
        -105..=-96 => 1,
        _ => 0,
    }
}

/// The text after `tag` on the line of the answer that starts with it.
fn payload<'a>(response: &'a str, tag: &str) -> Option<&'a str> {
    response
        .lines()
        .find_map(|line| line.trim().strip_prefix(tag))
        .map(str::trim)
}

/// `+CSQ: 20,99`.
pub fn parse_csq(response: &str) -> Option<Signal> {
    let quality: u8 = payload(response, "+CSQ:")?.split(',').next()?.trim().parse().ok()?;

    (quality <= 31).then_some(Signal(quality))
}

/// `+COPS: 0,0,"Operator",7`: the operator's name, ASCII only (the screen font), at most 24 characters.
pub fn parse_cops(response: &str) -> Option<String> {
    let line = payload(response, "+COPS:")?;
    let name = line.split('"').nth(1)?;
    let name: String = name
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(24)
        .collect();

    (!name.trim().is_empty()).then_some(name)
}

/// What `+CEREG?` / `+CREG?` say about the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    NotRegistered,
    Searching,
    Denied,
    Home,
    Roaming,
    Unknown,
}

impl Registration {
    pub fn is_registered(self) -> bool {
        matches!(self, Self::Home | Self::Roaming)
    }
}

/// `+CEREG: 0,1` (`tag` is `+CEREG:` or `+CREG:`): the second field is the state.
pub fn parse_registration(response: &str, tag: &str) -> Option<Registration> {
    let state = payload(response, tag)?.split(',').nth(1)?.trim();

    Some(match state {
        "0" => Registration::NotRegistered,
        "1" => Registration::Home,
        "2" => Registration::Searching,
        "3" => Registration::Denied,
        "5" => Registration::Roaming,
        _ => Registration::Unknown,
    })
}

/// `+CPIN: READY`: the state of the SIM.
pub fn parse_sim(response: &str) -> Option<&str> {
    payload(response, "+CPIN:")
}

/// How an AT command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtEnd {
    Ok,
    /// `ERROR`, `+CME ERROR: ..`, `NO CARRIER`.
    Error(String),
    /// `CONNECT ..` after `ATD`/`ATO`: the line is a PPP stream from here on.
    Connect,
}

/// The most of a modem's answer that is kept while an AT command waits for its end.
pub const ANSWER_WINDOW: usize = 4096;

/// What the modem sent since an AT command went out, kept as a sliding window. Stepping out of data mode takes seconds
/// (`+++` with its guard times), and meanwhile the UART ring fills with PPP frames (up to its 8 KB), ahead of the `OK`
/// that answers the escape: the answer must be found behind any amount of binary noise, with a bounded buffer.
#[derive(Debug, Default)]
pub struct Answer {
    window: Vec<u8>,
    /// Bytes of the window before this offset were looked at already (whole lines only).
    checked: usize,
}

impl Answer {
    /// Adds what was received. Returns how the command ended once a whole line says so; only new whole lines are looked
    /// at, and what falls out of the window is gone (its lines were looked at, or were noise).
    pub fn push(&mut self, received: &[u8]) -> Option<AtEnd> {
        self.window.extend_from_slice(received);

        if self.window.len() > ANSWER_WINDOW {
            let cut = self.window.len() - ANSWER_WINDOW;

            self.window.drain(..cut);
            self.checked = self.checked.saturating_sub(cut);
        }

        let complete = self.window.iter().rposition(|byte| *byte == b'\n')? + 1;

        if complete <= self.checked {
            return None;
        }

        let end = at_end(&String::from_utf8_lossy(&self.window[self.checked..complete]));

        self.checked = complete;

        end
    }

    /// The window as text: the lines of the answer (`+CSQ: ..`) are at its end.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.window).into_owned()
    }
}

/// Whether `received` holds a final answer already (None: keep reading).
pub fn at_end(received: &str) -> Option<AtEnd> {
    received.lines().map(str::trim).find_map(|line| match line {
        "OK" => Some(AtEnd::Ok),
        "ERROR" | "NO CARRIER" | "NO ANSWER" | "BUSY" => Some(AtEnd::Error(line.to_owned())),
        _ if line.starts_with("+CME ERROR") || line.starts_with("+CMS ERROR") => Some(AtEnd::Error(line.to_owned())),
        _ if line.starts_with("CONNECT") => Some(AtEnd::Connect),
        _ => None,
    })
}

/// The access point name goes into an AT command: letters, digits, dot, dash, underscore only (empty = the SIM's own).
pub fn valid_apn(apn: &str) -> bool {
    apn.len() <= 63
        && apn
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// What happened to the PPP address since the last look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkChange {
    Same,
    /// The first address, or one after a loss.
    Up,
    Lost,
    /// The operator handed out another address.
    Changed,
}

/// What the platform learns about the PPP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEvent {
    /// IPCP gave (or changed) the address.
    GotIp([u8; 4]),
    /// The session is over: a PPP status error (the peer stopped answering LCP echo, the connect failed, the user
    /// closed it) or the firmware taking the link down itself.
    Ended,
    /// The IDF's "address lost" event for the PPP netif. It is the only news when the *peer* ends the session
    /// (`PPPERR_CONNECT`: LCP terminate, PDP reset: no status event then), and for the others it comes late, after a
    /// 120 s timer. `netif_up` is whether the netif is up when the event is handled: a session that is up has an
    /// address, so such an event is a late one of an earlier session and means nothing; a netif that is down means this
    /// session is over. (In the peer-terminated case lwIP brings the netif down before the event is posted; the IDF's
    /// own timer raises the event only while the netif has no address.)
    Deassigned { netif_up: bool },
}

/// Follows the address of the PPP link; the node's "have I got a link" is [`IpWatch::ip`]. Every change but `Same` is
/// news for the tunnel: a lost or changed address kills the connections that were bound to it (the supervisor drops
/// the tunnel at once instead of waiting for the dead-peer timeout), and a new address is the moment to reconnect
/// (no forced rotation, just live through it).
#[derive(Debug, Default)]
pub struct IpWatch {
    last: Option<[u8; 4]>,
}

impl IpWatch {
    pub fn ip(&self) -> Option<[u8; 4]> {
        self.last
    }

    pub fn apply(&mut self, event: LinkEvent) -> LinkChange {
        self.observe(match event {
            LinkEvent::GotIp(ip) => Some(ip),
            LinkEvent::Ended | LinkEvent::Deassigned { netif_up: false } => None,
            // A late event while a session is up: nothing happened.
            LinkEvent::Deassigned { netif_up: true } => self.last,
        })
    }

    fn observe(&mut self, ip: Option<[u8; 4]>) -> LinkChange {
        let change = match (self.last, ip) {
            (before, now) if before == now => LinkChange::Same,
            (None, Some(_)) => LinkChange::Up,
            (Some(_), None) => LinkChange::Lost,
            (Some(_), Some(_)) => LinkChange::Changed,
            (None, None) => LinkChange::Same,
        };

        self.last = ip;

        change
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;

    #[test]
    fn the_modem_answers_are_read() {
        // A real chat: echo, the data line, an empty line, OK.
        let csq = "AT+CSQ\r\r\n+CSQ: 20,99\r\n\r\nOK\r\n";

        assert_eq!(parse_csq(csq).map(Signal::dbm), Some(-73));
        assert_eq!(bars(-73), 4);
        assert_eq!((bars(-80), bars(-90), bars(-100), bars(-110)), (3, 2, 1, 0));
        assert_eq!(parse_csq("+CSQ: 99,99\r\nOK").map(Signal::dbm), None, "99 = unknown");
        assert_eq!(parse_csq("+CSQ: 0,99\r\nOK").map(Signal::dbm), Some(-113));
        assert_eq!(parse_csq("+CME ERROR: 10"), None);

        assert_eq!(
            parse_cops("+COPS: 0,0,\"Beeline\",7\r\n\r\nOK\r\n").as_deref(),
            Some("Beeline")
        );
        assert_eq!(parse_cops("+COPS: 0\r\nOK"), None, "not registered: no name");
        assert_eq!(
            parse_cops("+COPS: 0,0,\"\u{41e}\u{43f}\u{435}\u{440}\u{430}\u{442}\u{43e}\u{440} X\",7").as_deref(),
            Some(" X")
        );

        assert_eq!(
            parse_registration("+CEREG: 0,1\r\nOK", "+CEREG:"),
            Some(Registration::Home)
        );
        assert_eq!(
            parse_registration("+CEREG: 2,5,\"1A2B\",\"01\",7\r\nOK", "+CEREG:"),
            Some(Registration::Roaming)
        );
        assert_eq!(
            parse_registration("+CEREG: 0,2", "+CEREG:").map(Registration::is_registered),
            Some(false)
        );
        assert_eq!(parse_registration("+CEREG: 0,1", "+CREG:"), None);
        assert_eq!(parse_sim("+CPIN: READY\r\nOK"), Some("READY"));

        // OK ends a chat only as a whole line; the echo of a command that merely contains it does not.
        assert_eq!(at_end("AT+COPS?\r\r\n+COPS: 0\r\n"), None);
        assert_eq!(at_end("\r\nOK\r\n"), Some(AtEnd::Ok));
        assert_eq!(
            at_end("+CME ERROR: 10\r\n"),
            Some(AtEnd::Error("+CME ERROR: 10".into()))
        );
        assert_eq!(at_end("ATD*99#\r\r\nCONNECT 3600000\r\n"), Some(AtEnd::Connect));
        assert_eq!(at_end("NO CARRIER\r\n"), Some(AtEnd::Error("NO CARRIER".into())));

        assert!(valid_apn("") && valid_apn("internet.mts.ru") && valid_apn("a-b_c"));
        assert!(!valid_apn("a\"b") && !valid_apn("x\r\nAT") && !valid_apn(&"x".repeat(64)));
    }

    /// The uplink is what the owner stored, Wi-Fi when nothing (or nonsense) is stored; the firmware never
    /// changes it.
    #[test]
    fn the_uplink_comes_from_the_settings() {
        let store = MemoryStore::default();

        assert_eq!(Uplink::load(&store), Uplink::Wifi, "a node set up before LTE support");

        store.set(UPLINK, Uplink::Lte.as_str()).unwrap();
        assert_eq!(Uplink::load(&store), Uplink::Lte);

        store.set(UPLINK, "carrier-pigeon").unwrap();
        assert_eq!(Uplink::load(&store), Uplink::Wifi);
        assert_eq!(Uplink::parse(Uplink::Wifi.as_str()), Uplink::Wifi);
    }

    /// A new address from the operator, or the end of the session, is a change the tunnel has to hear about;
    /// the same address twice is not. The end of the session clears the link at once, whichever way it came (a PPP
    /// status error or the firmware's own take-down), and its echo (the user close that follows a take-down) is not a
    /// second change.
    #[test]
    fn the_operator_changing_the_address_is_noticed() {
        use LinkEvent::{Ended, GotIp};

        let mut watch = IpWatch::default();
        let (a, b) = ([10, 64, 3, 7], [10, 77, 1, 2]);

        assert_eq!((watch.apply(Ended), watch.ip()), (LinkChange::Same, None));
        assert_eq!((watch.apply(GotIp(a)), watch.ip()), (LinkChange::Up, Some(a)));
        assert_eq!(watch.apply(GotIp(a)), LinkChange::Same);
        assert_eq!((watch.apply(GotIp(b)), watch.ip()), (LinkChange::Changed, Some(b)));

        // A dead peer (or a failed signal read that took the link down): no address, one `Lost`, and the keeper sees it.
        assert_eq!((watch.apply(Ended), watch.ip()), (LinkChange::Lost, None));
        assert_eq!(
            watch.apply(Ended),
            LinkChange::Same,
            "the PPP status event after our own take-down"
        );
        assert_eq!((watch.apply(GotIp(b)), watch.ip()), (LinkChange::Up, Some(b)));
    }

    /// The peer ends the session (LCP terminate, PDP reset): the only news is the IDF's "address lost" event,
    /// and with the netif down it is `Lost`. The same event arriving late, while a newer session is up, changes nothing.
    #[test]
    fn the_address_lost_event_counts_only_while_no_session_is_up() {
        use LinkEvent::{Deassigned, GotIp};

        let mut watch = IpWatch::default();
        let (a, b) = ([10, 64, 3, 7], [10, 77, 1, 2]);

        assert_eq!(watch.apply(GotIp(a)), LinkChange::Up);
        assert_eq!(
            (watch.apply(Deassigned { netif_up: false }), watch.ip()),
            (LinkChange::Lost, None)
        );
        assert_eq!(
            watch.apply(Deassigned { netif_up: false }),
            LinkChange::Same,
            "its late twin"
        );

        // A new session; the stale event of the old one arrives after its address.
        assert_eq!(watch.apply(GotIp(b)), LinkChange::Up);
        assert_eq!(
            (watch.apply(Deassigned { netif_up: true }), watch.ip()),
            (LinkChange::Same, Some(b))
        );
        assert_eq!(
            (watch.apply(Deassigned { netif_up: false }), watch.ip()),
            (LinkChange::Lost, None)
        );
    }

    /// The escape (`+++`) is answered only after seconds, behind whatever PPP the ring collected meanwhile: the answer
    /// is found behind 16 KB of binary noise (no newlines in a PPP stream, but also some with), the buffer stays
    /// bounded, and the data line of the answer is still in the window.
    #[test]
    fn the_answer_is_found_behind_ppp_noise_with_a_bounded_buffer() {
        // Deterministic noise: PPP-looking bytes (flags 0x7e, escapes 0x7d) and a stray newline now and then.
        let mut seed = 12_345u32;
        let noise: Vec<u8> = (0..16 * 1024)
            .map(|i| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);

                match (seed >> 16) % 40 {
                    0 => 0x7e,
                    1 => 0x7d,
                    2 if i % 997 == 0 => b'\n',
                    r => 0x80 | (r as u8),
                }
            })
            .collect();

        for junk in [8 * 1024, 16 * 1024] {
            let mut answer = Answer::default();
            let mut ended = None;

            for chunk in noise[..junk].chunks(128) {
                assert_eq!(answer.push(chunk), None, "noise is not an answer");
            }

            assert!(answer.window.len() <= ANSWER_WINDOW);

            for chunk in b"\r\n+CSQ: 20,99\r\n\r\nOK\r\n".chunks(7) {
                ended = ended.or(answer.push(chunk));
            }

            assert_eq!(ended, Some(AtEnd::Ok), "{junk} bytes of noise");
            assert!(answer.window.len() <= ANSWER_WINDOW);
            assert_eq!(parse_csq(&answer.text()).map(Signal::dbm), Some(-73));
        }

        // Errors and CONNECT end it the same way; a final line only counts once it is whole.
        let mut answer = Answer::default();

        assert_eq!(answer.push(b"\r\nNO CARR"), None);
        assert_eq!(answer.push(b"IER\r\n"), Some(AtEnd::Error("NO CARRIER".into())));
        assert_eq!(
            Answer::default().push(b"\r\nCONNECT 150000000\r\n"),
            Some(AtEnd::Connect)
        );
    }
}
