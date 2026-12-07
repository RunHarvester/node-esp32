//! Dev commands read from the serial console: hand a refresh token to the board without a screen, tune
//! the emulator. The firmware runs `provision`, `api`, `dim`, `uistatus`, `memfloor` and `tlscheck` only in a
//! `dev-insecure` build; the product pairs through the device flow and sets Wi-Fi in the portal.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Short,
    Long,
    Both,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// `provision <refresh_token>` (dev-insecure builds only)
    Provision(String),
    /// `api <url>`: dev override of the API URL.
    Api(String),
    /// `limits <month_mb> <mbit_s>`: monthly traffic limit in MB and speed limit in Mbit/s per direction; 0 is no
    /// limit (the portal asks for the same two).
    Limits {
        month_mb: u64,
        mbit_s: u64,
    },
    /// `pause` / `resume`: what the long press of a button does.
    Pause,
    Resume,
    /// `memfloor <internal_kb> <psram_kb>`: dev override of the free-memory floor below which opens are refused.
    MemFloor {
        internal_kb: usize,
        psram_kb: usize,
    },
    /// `tlscheck <host>`: dev check of the `wss://` path: a TLS handshake with the certificate checked against the
    /// trust store, then one plain HTTPS `GET /` (no WebSocket upgrade); no credentials are sent.
    TlsCheck(String),
    /// `btn short|long|both`: a button gesture for builds without buttons (QEMU): short = either button,
    /// long = the right one for 0.8 s, both = both for 10 s.
    Btn(Press),
    /// `dim <seconds>`: dev override of the five minutes after which the screen dims (0 = back to the default).
    Dim(u64),
    /// `uistatus <name>`: dev only, makes the screen show a node status the fake backend cannot produce on demand
    /// (`revoked`, `update`, `signedout`, `replaced`, `connecting`, `online`). The name is checked by the firmware.
    UiStatus(String),
    /// A known command name with wrong arguments.
    Invalid(&'static str),
    /// Anything else. Only the length of the line is kept: a bare token pasted without `provision` is a secret.
    Unknown(usize),
}

/// `None` for an empty line.
pub fn parse(line: &str) -> Option<Command> {
    let line = line.trim();
    let (name, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let single = !rest.is_empty() && !rest.contains(char::is_whitespace);

    match name {
        "" => None,
        "provision" if single => Some(Command::Provision(rest.into())),
        "provision" => Some(Command::Invalid("provision")),
        "api" if single => Some(Command::Api(rest.into())),
        "api" => Some(Command::Invalid("api")),
        "pause" if rest.is_empty() => Some(Command::Pause),
        "resume" if rest.is_empty() => Some(Command::Resume),
        "pause" => Some(Command::Invalid("pause")),
        "resume" => Some(Command::Invalid("resume")),
        "limits" => match rest
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<Vec<u64>, _>>()
            .as_deref()
        {
            Ok(&[month_mb, mbit_s]) => Some(Command::Limits { month_mb, mbit_s }),
            _ => Some(Command::Invalid("limits")),
        },
        "memfloor" => match rest
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<Vec<usize>, _>>()
            .as_deref()
        {
            Ok(&[internal_kb, psram_kb]) => Some(Command::MemFloor { internal_kb, psram_kb }),
            _ => Some(Command::Invalid("memfloor")),
        },
        "btn" => match rest {
            "short" => Some(Command::Btn(Press::Short)),
            "long" => Some(Command::Btn(Press::Long)),
            "both" => Some(Command::Btn(Press::Both)),
            _ => Some(Command::Invalid("btn")),
        },
        "dim" => rest
            .parse()
            .map_or(Some(Command::Invalid("dim")), |secs| Some(Command::Dim(secs))),
        "uistatus" if single => Some(Command::UiStatus(rest.into())),
        "uistatus" => Some(Command::Invalid("uistatus")),
        "tlscheck" if single => Some(Command::TlsCheck(rest.into())),
        "tlscheck" => Some(Command::Invalid("tlscheck")),
        _ => Some(Command::Unknown(line.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dev_commands_and_never_keeps_the_text_of_unknown_input() {
        assert_eq!(parse("  "), None);
        assert_eq!(parse("provision tok-123\r"), Some(Command::Provision("tok-123".into())));
        // The portal replaced the `wifi` command: a mistyped password must not be echoed back.
        assert_eq!(parse("wifi Home secret-pass"), Some(Command::Unknown(21)));
        assert_eq!(
            parse("api http://10.0.2.2:3000"),
            Some(Command::Api("http://10.0.2.2:3000".into()))
        );

        assert_eq!(parse("pause"), Some(Command::Pause));
        assert_eq!(parse("resume\r"), Some(Command::Resume));
        assert_eq!(
            parse("limits 5000 8"),
            Some(Command::Limits {
                month_mb: 5000,
                mbit_s: 8
            })
        );
        assert_eq!(parse("limits 0 0"), Some(Command::Limits { month_mb: 0, mbit_s: 0 }));
        assert_eq!(
            parse("memfloor 20 300"),
            Some(Command::MemFloor {
                internal_kb: 20,
                psram_kb: 300
            })
        );
        assert_eq!(
            parse("tlscheck example.com"),
            Some(Command::TlsCheck("example.com".into()))
        );
        assert_eq!(parse("btn long"), Some(Command::Btn(Press::Long)));
        assert_eq!(parse("btn tap"), Some(Command::Invalid("btn")));
        assert_eq!(parse("dim 20"), Some(Command::Dim(20)));
        assert_eq!(parse("dim soon"), Some(Command::Invalid("dim")));
        assert_eq!(parse("uistatus revoked"), Some(Command::UiStatus("revoked".into())));
        assert_eq!(parse("limits 5000"), Some(Command::Invalid("limits")));
        assert_eq!(parse("limits ten 8"), Some(Command::Invalid("limits")));
        assert_eq!(parse("pause now"), Some(Command::Invalid("pause")));

        // Known name, wrong arguments: only the command name comes back.
        assert_eq!(parse("provision"), Some(Command::Invalid("provision")));
        assert_eq!(parse("provision two tokens"), Some(Command::Invalid("provision")));

        // A token pasted without `provision`, or a mistyped command: only the length comes back.
        assert_eq!(parse("secret-token-123"), Some(Command::Unknown(16)));
        assert_eq!(parse("provison secret-token"), Some(Command::Unknown(21)));
    }
}
