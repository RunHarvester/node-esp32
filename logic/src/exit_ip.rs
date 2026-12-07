//! The address websites see when traffic leaves through this node, and its country: the same public trace endpoint as
//! `rh-node-core::exit_address()`, asked over the node's own connection. The HTTPS round trip is done by the firmware;
//! nothing about the jobs is sent.

pub const TRACE_HOST: &str = "www.cloudflare.com";
pub const TRACE_PATH: &str = "/cdn-cgi/trace";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitAddress {
    pub ip: String,
    /// ISO 3166 alpha-2, when the endpoint knows it.
    pub country: Option<String>,
}

/// The trace is `key=value` lines.
pub fn parse_trace(body: &str) -> Option<ExitAddress> {
    let value = |key: &str| {
        body.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };

    Some(ExitAddress {
        ip: value("ip")?,
        country: value("loc").filter(|code| code.len() == 2 && code != "XX"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ip_and_country_from_the_trace() {
        let trace = "fl=1\nh=www.cloudflare.com\nip=203.0.113.7\nts=1\nloc=HU\ntls=TLSv1.3\n";

        assert_eq!(
            parse_trace(trace),
            Some(ExitAddress {
                ip: "203.0.113.7".to_owned(),
                country: Some("HU".to_owned()),
            })
        );
        assert_eq!(parse_trace("loc=HU\n"), None);
        assert_eq!(parse_trace("ip=1.2.3.4\nloc=XX\n").unwrap().country, None);
    }
}
