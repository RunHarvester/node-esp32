//! The setup portal without esp-idf: what the form accepts, the page, the names and password of the
//! setup access point, the Wi-Fi QR payload and the captive-portal DNS answer. The firmware serves the page over HTTP
//! (and, on the board, answers DNS) and joins the network; the checks here run on the host.

use crate::{
    gate::Limits,
    lte::{valid_apn, Uplink},
};

/// The monthly limit is typed in GB, kept in MB (`Limits`).
const MB_PER_GB: u64 = 1000;
const MAX_MONTH_GB: u64 = 100_000;
const MAX_MBIT_S: u64 = 1000;

/// No `0 O 1 l I`: the password is read from a screen and typed on a phone.
const PASSWORD_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZabcdefghjkmnpqrstuvwxyz";
pub const PASSWORD_LEN: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Form {
    /// The network the node uses from now on; Wi-Fi unless the owner chose the LTE modem.
    pub uplink: Uplink,
    pub ssid: String,
    pub password: String,
    /// Access point name of the LTE SIM, empty = the SIM's own (LTE only).
    pub apn: String,
    pub limits: Limits,
}

/// What the owner typed, as text, to show it again when the form was not taken (never the password).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Typed {
    pub uplink: String,
    pub ssid: String,
    pub apn: String,
    pub month_gb: String,
    pub mbit_s: String,
}

impl Typed {
    /// The empty form: no limits.
    pub fn initial() -> Self {
        Self {
            uplink: Uplink::Wifi.as_str().into(),
            ssid: String::new(),
            apn: String::new(),
            month_gb: "0".into(),
            mbit_s: "0".into(),
        }
    }

    pub fn from_body(body: &str) -> Self {
        Self {
            uplink: field(body, "uplink"),
            ssid: field(body, "ssid"),
            apn: field(body, "apn"),
            month_gb: field(body, "month_gb"),
            mbit_s: field(body, "mbit_s"),
        }
    }
}

fn field(body: &str, name: &str) -> String {
    url::form_urlencoded::parse(body.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

/// What the owner sees in the portal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// The form, with the reason the last submission was not taken.
    Form {
        error: Option<String>,
    },
    Connecting,
    Done,
}

/// `SSID` of the setup access point: `RunHarvester-XXXX`, XXXX the tail of the MAC.
pub fn ap_name(mac: [u8; 6]) -> String {
    format!("RunHarvester-{:02X}{:02X}", mac[4], mac[5])
}

/// A random WPA2 password for the setup access point (never an open access point).
pub fn ap_password(mut random: impl FnMut() -> u32) -> String {
    (0..PASSWORD_LEN)
        .map(|_| char::from(PASSWORD_ALPHABET[random() as usize % PASSWORD_ALPHABET.len()]))
        .collect()
}

/// The QR text that makes a phone join the access point. `\ ; , : "` are special in it and get a backslash.
pub fn wifi_qr(ssid: &str, password: &str) -> String {
    let escape = |text: &str| {
        text.chars().fold(String::new(), |mut out, c| {
            if matches!(c, '\\' | ';' | ',' | ':' | '"') {
                out.push('\\');
            }

            out.push(c);
            out
        })
    };

    format!("WIFI:T:WPA;S:{};P:{};;", escape(ssid), escape(password))
}

/// Reads the posted form. `wifi` is false where the network is not chosen by the owner (QEMU's Ethernet): the
/// network fields are then ignored altogether. `lte` is true where the firmware has the modem (the `lte` feature on the
/// board): the owner may then choose it, and the Wi-Fi fields are ignored for that choice.
pub fn parse_form(body: &str, wifi: bool, lte: bool) -> Result<Form, String> {
    let number = |name: &str, label: &str, max: u64| -> Result<u64, String> {
        let text = field(body, name);
        let text = text.trim();

        if text.is_empty() {
            return Ok(0);
        }

        text.parse::<u64>()
            .ok()
            .filter(|value| *value <= max)
            .ok_or_else(|| format!("{label} must be a whole number from 0 to {max} (0 = no limit)."))
    };
    let mut form = Form::default();

    if lte && Uplink::parse(&field(body, "uplink")) == Uplink::Lte {
        form.uplink = Uplink::Lte;
        form.apn = field(body, "apn").trim().to_owned();

        if !valid_apn(&form.apn) {
            return Err(
                "The APN is at most 63 letters, digits, dots, dashes or underscores (empty = the SIM's default)."
                    .into(),
            );
        }
    } else if wifi {
        form.ssid = field(body, "ssid");
        form.password = field(body, "password");

        if form.ssid.trim().is_empty() {
            return Err("Choose the Wi-Fi network.".into());
        }

        if form.ssid.len() > 32 {
            return Err("The network name is at most 32 bytes.".into());
        }

        if !form.password.is_empty() && !(8..=63).contains(&form.password.len()) {
            return Err("The Wi-Fi password is 8 to 63 characters (leave it empty for an open network).".into());
        }
    }

    form.limits = Limits {
        month_mb: number("month_gb", "The monthly limit (GB)", MAX_MONTH_GB)? * MB_PER_GB,
        rate_kbit: number("mbit_s", "The speed limit (Mbit/s)", MAX_MBIT_S)? * 1000,
    };

    Ok(form)
}

pub fn html_escape(text: &str) -> String {
    text.chars().fold(String::new(), |mut out, c| {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }

        out
    })
}

const STYLE: &str = "body{margin:0;padding:20px;background:#0f1419;color:#e6edf3;font:16px/1.4 system-ui,sans-serif}\
main{max-width:420px;margin:0 auto}h1{font-size:22px;margin:0 0 4px}p.sub{color:#8b98a5;margin:0 0 20px}\
label{display:block;margin:14px 0 4px;font-weight:600}input,select{box-sizing:border-box;width:100%;padding:10px;border-radius:8px;\
border:1px solid #30363d;background:#161b22;color:#e6edf3;font-size:16px}small{color:#8b98a5}\
button{margin-top:22px;width:100%;padding:12px;border:0;border-radius:8px;background:#2f81f7;color:#fff;font-size:16px;\
font-weight:600}.err{background:#3d1a1a;border:1px solid #8b3030;padding:10px;border-radius:8px;margin-bottom:12px}\
.ok{background:#12301f;border:1px solid #2d6a3f;padding:10px;border-radius:8px}";

/// The portal page for `stage`. `networks` are the scanned names (board), `last` what was typed before.
pub fn page(stage: &Stage, networks: &[String], wifi: bool, lte: bool, last: &Typed) -> String {
    let (refresh, body) = match stage {
        Stage::Connecting => (
            "<meta http-equiv=\"refresh\" content=\"3\">",
            "<p class=\"sub\">Connecting to the network...</p><p>This page updates by itself. If your phone leaves \
             this setup network, join it again to see the result.</p>"
                .to_owned(),
        ),
        Stage::Done => (
            "",
            "<p class=\"ok\">Connected. Pairing continues on the node's screen: scan its QR code with your phone.</p>"
                .to_owned(),
        ),
        Stage::Form { error } => ("", form(error.as_deref(), networks, wifi, lte, last)),
    };

    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width,initial-scale=1\">{refresh}<title>RunHarvester Node setup</title>\
         <style>{STYLE}</style></head><body><main><h1>RunHarvester Node</h1>{body}</main></body></html>"
    )
}

fn form(error: Option<&str>, networks: &[String], wifi: bool, lte: bool, last: &Typed) -> String {
    let error = error.map_or(String::new(), |text| {
        format!("<div class=\"err\">{}</div>", html_escape(text))
    });
    let options: String = networks
        .iter()
        .map(|name| format!("<option value=\"{}\">", html_escape(name)))
        .collect();
    let network = if wifi {
        format!(
            "<label for=\"ssid\">Wi-Fi network</label><input id=\"ssid\" name=\"ssid\" list=\"nets\" maxlength=\"32\" \
             autocomplete=\"off\" value=\"{ssid}\"><datalist id=\"nets\">{options}</datalist>\
             <label for=\"password\">Wi-Fi password</label><input id=\"password\" name=\"password\" type=\"password\" \
             maxlength=\"63\" autocomplete=\"off\"><small>Empty for an open network.</small>\
             <p><small><a href=\"/?rescan=1\" style=\"color:#8b98a5\">Search for networks again</a></small></p>",
            ssid = html_escape(&last.ssid)
        )
    } else {
        "<p><small>The emulator uses its Ethernet: the Wi-Fi fields are ignored.</small></p>\
         <input type=\"hidden\" name=\"ssid\" value=\"\">"
            .to_owned()
    };

    // With the modem built in, the owner picks the network; the other kind's fields are ignored.
    let (channel, apn) = if lte {
        let selected = |uplink: Uplink| {
            if last.uplink == uplink.as_str() {
                " selected"
            } else {
                ""
            }
        };

        (
            format!(
                "<label for=\"uplink\">Connection</label><select id=\"uplink\" name=\"uplink\">\
                 <option value=\"wifi\"{wifi_selected}>Wi-Fi</option><option value=\"lte\"{lte_selected}>LTE modem</option></select>",
                wifi_selected = selected(Uplink::Wifi),
                lte_selected = selected(Uplink::Lte),
            ),
            format!(
                "<label for=\"apn\">LTE access point name (APN)</label><input id=\"apn\" name=\"apn\" maxlength=\"63\" \
                 autocomplete=\"off\" value=\"{apn}\"><small>LTE only. Empty = the SIM's default.</small>",
                apn = html_escape(&last.apn)
            ),
        )
    } else {
        (String::new(), String::new())
    };

    format!(
        "<p class=\"sub\">Set up this node.</p>{error}<form method=\"post\" action=\"/save\">{channel}{network}{apn}\
         <label for=\"month_gb\">Monthly traffic limit, GB</label><input id=\"month_gb\" name=\"month_gb\" \
         inputmode=\"numeric\" value=\"{month}\"><small>0 = no limit.</small>\
         <label for=\"mbit_s\">Speed limit, Mbit/s</label><input id=\"mbit_s\" name=\"mbit_s\" inputmode=\"numeric\" \
         value=\"{rate}\"><small>0 = no limit. Per direction.</small><button type=\"submit\">Save and connect</button></form>",
        month = html_escape(&last.month_gb),
        rate = html_escape(&last.mbit_s),
    )
}

/// The answer of the captive-portal DNS server: every name resolves to `ip` (the node), so a phone that joined the
/// setup network opens the portal. Only the first question is answered; anything but an `A` question gets an empty
/// answer (no address), anything that is not a query gets none.
pub fn dns_reply(query: &[u8], ip: [u8; 4]) -> Option<Vec<u8>> {
    // Header: id, flags, 1 question and nothing else; a response or an opcode other than 0 is not ours.
    if query.len() < 12 || query[2] & 0xF8 != 0 || u16::from_be_bytes([query[4], query[5]]) != 1 {
        return None;
    }

    let mut end = 12;

    loop {
        let len = *query.get(end)? as usize;

        end += 1;

        if len == 0 {
            break;
        }

        if len & 0xC0 != 0 {
            return None;
        }

        end += len;
    }

    let question = query.get(12..end + 4)?;
    let is_a = question[question.len() - 4..] == [0, 1, 0, 1];
    let mut reply = Vec::with_capacity(question.len() + 28);

    reply.extend_from_slice(&query[..2]);
    reply.extend_from_slice(&[0x81, 0x80, 0, 1, 0, u8::from(is_a), 0, 0, 0, 0]);
    reply.extend_from_slice(question);

    if is_a {
        // Pointer to the name at offset 12, type A, class IN, TTL 60, 4 bytes of address.
        reply.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        reply.extend_from_slice(&ip);
    }

    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_checks_the_network_and_the_limits() {
        let ok = parse_form("ssid=Home+Net&password=pass%26word1&month_gb=50&mbit_s=8", true, false).unwrap();

        assert_eq!((ok.ssid.as_str(), ok.password.as_str()), ("Home Net", "pass&word1"));
        assert_eq!(
            ok.limits,
            Limits {
                month_mb: 50_000,
                rate_kbit: 8000
            }
        );

        // Empty limits mean "no limit"; an open network has no password.
        assert_eq!(
            parse_form("ssid=Cafe&password=&month_gb=&mbit_s=", true, false)
                .unwrap()
                .limits,
            Limits::default()
        );

        for bad in [
            "ssid=&password=password1",
            "ssid=%20%20&password=password1",
            "ssid=Home&password=short",
            "ssid=Home&password=password1&month_gb=-5",
            "ssid=Home&password=password1&month_gb=ten",
            "ssid=Home&password=password1&mbit_s=100000",
            &format!("ssid={}&password=password1", "x".repeat(33)),
        ] {
            assert!(parse_form(bad, true, false).is_err(), "{bad}");
        }

        // Without a Wi-Fi choice (QEMU) the network fields are ignored, the limits still count.
        let qemu = parse_form("ssid=&password=x&month_gb=3&mbit_s=2", false, false).unwrap();

        assert_eq!(
            (qemu.ssid.as_str(), qemu.limits.month_mb, qemu.limits.rate_kbit),
            ("", 3000, 2000)
        );
        assert!(parse_form("month_gb=many", false, false).is_err());

        // A refused form comes back with what was typed (not the password).
        assert_eq!(
            Typed::from_body("ssid=Home&password=secret12&month_gb=ten&mbit_s=8"),
            Typed {
                uplink: String::new(),
                ssid: "Home".into(),
                apn: String::new(),
                month_gb: "ten".into(),
                mbit_s: "8".into()
            }
        );
    }

    /// With the modem built in the owner picks LTE (no Wi-Fi fields needed, the APN is checked because it
    /// goes into an AT command); without the modem the choice is not in the form and a posted `uplink=lte` is ignored.
    #[test]
    fn the_owner_can_choose_the_lte_modem_when_the_firmware_has_one() {
        let lte = parse_form("uplink=lte&ssid=&apn=internet.mts.ru&month_gb=5&mbit_s=0", true, true).unwrap();

        assert_eq!(
            (lte.uplink, lte.apn.as_str(), lte.ssid.as_str()),
            (Uplink::Lte, "internet.mts.ru", "")
        );
        assert_eq!(lte.limits.month_mb, 5000);
        assert_eq!(
            parse_form("uplink=lte", true, true).unwrap().apn,
            "",
            "no APN = the SIM's default"
        );
        assert!(
            parse_form("uplink=lte&apn=a%22%0D%0AAT%2BCFUN%3D0", true, true).is_err(),
            "AT injection"
        );

        // Wi-Fi still needs its network; the LTE fields do not matter then.
        assert!(parse_form("uplink=wifi&ssid=&apn=x", true, true).is_err());
        assert_eq!(
            parse_form("uplink=wifi&ssid=Home&apn=%22", true, true).unwrap().uplink,
            Uplink::Wifi
        );
        assert_eq!(
            parse_form("uplink=lte&ssid=Home", true, false).unwrap().uplink,
            Uplink::Wifi
        );

        let typed = Typed {
            uplink: "lte".into(),
            apn: "a\"b".into(),
            ..Typed::initial()
        };
        let with_modem = page(&Stage::Form { error: None }, &[], true, true, &typed);

        assert!(with_modem.contains("value=\"lte\" selected") && with_modem.contains("value=\"a&quot;b\""));
        assert!(!page(&Stage::Form { error: None }, &[], true, false, &typed).contains("uplink"));
    }

    #[test]
    fn access_point_name_password_and_qr() {
        assert_eq!(ap_name([0, 1, 2, 3, 0x3F, 0xA2]), "RunHarvester-3FA2");

        let mut n = 0u32;
        let password = ap_password(|| {
            n = n.wrapping_mul(2_654_435_761).wrapping_add(12_345);
            n
        });

        assert_eq!(password.len(), PASSWORD_LEN);
        assert!(password.bytes().all(|b| PASSWORD_ALPHABET.contains(&b)));
        assert!(!password.contains(['0', 'O', '1', 'l', 'I']));

        assert_eq!(
            wifi_qr("RunHarvester-3FA2", "R8kq2mXwT4"),
            "WIFI:T:WPA;S:RunHarvester-3FA2;P:R8kq2mXwT4;;"
        );
        assert_eq!(
            wifi_qr(r#"a;b,c:d"e\f"#, "p;w"),
            r#"WIFI:T:WPA;S:a\;b\,c\:d\"e\\f;P:p\;w;;"#
        );
    }

    #[test]
    fn the_page_escapes_what_a_stranger_can_name() {
        let html = page(
            &Stage::Form {
                error: Some("<b>bad</b>".into()),
            },
            &["\"><script>alert(1)</script>".into()],
            true,
            false,
            &Typed {
                ssid: "x\" onfocus=\"y".into(),
                ..Typed::initial()
            },
        );

        assert!(!html.contains("<script>") && !html.contains("<b>bad") && !html.contains("onfocus=\"y"));
    }

    #[test]
    fn dns_answers_every_name_with_the_node_address() {
        // example.com, type A, class IN.
        let mut query = vec![0xAB, 0xCD, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];

        query.extend_from_slice(b"\x07example\x03com\x00\x00\x01\x00\x01");

        let reply = dns_reply(&query, [192, 168, 71, 1]).unwrap();

        assert_eq!(&reply[..2], &[0xAB, 0xCD]);
        assert_eq!(&reply[6..8], &[0, 1], "one answer");
        assert_eq!(&reply[reply.len() - 4..], &[192, 168, 71, 1]);

        // AAAA gets no address; garbage gets nothing.
        let n = query.len();

        query[n - 3] = 0x1C;
        assert_eq!(&dns_reply(&query, [1, 2, 3, 4]).unwrap()[6..8], &[0, 0]);
        assert!(dns_reply(&[1, 2, 3], [1, 2, 3, 4]).is_none());
    }
}
