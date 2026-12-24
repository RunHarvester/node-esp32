//! Name resolution of the board: DNS over HTTPS to 1.1.1.1, then 8.8.8.8, answers kept for their
//! TTL, the system resolver only while neither DoH server answers (and DoH tried again after [`DOH_RETRY_AFTER`]). The
//! twin of `rh-node-core::dns` with the board's limits: one DoH request at a time, no AAAA (the board's
//! sockets are IPv4), a small cache. The ESP32-C3 has no room for a TLS handshake beside the tunnel's: it asks the system.
//!
//! The answers are not judged here: whoever resolves a name checks every address after the lookup, whichever resolver
//! gave it. Names are never logged.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::IpAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::api::{Method, Request, Transport};

pub const DOH_SERVERS: [&str; 2] = ["https://1.1.1.1/dns-query", "https://8.8.8.8/dns-query"];
pub const DOH_TIMEOUT: Duration = Duration::from_secs(3);
/// Both servers and the thread that talks to them: a lookup that takes longer counts as a failed DoH, so a stuck request
/// cannot hold the one-at-a-time turn, and with it every connection, for ever.
pub const DOH_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// After both DoH servers failed, every lookup goes to the system resolver for this long.
pub const DOH_RETRY_AFTER: Duration = Duration::from_secs(60);
pub const DNS_CACHE_MIN_TTL: Duration = Duration::from_secs(30);
pub const DNS_CACHE_MAX_TTL: Duration = Duration::from_secs(3600);
/// Not the node's 1024: short names cost under 512 B each and stay in internal RAM, where a board has about 80 KB to spare.
pub const ESP_DNS_CACHE_MAX_ENTRIES: usize = 128;

const DOH_CONTENT_TYPE: &str = "application/dns-message";

/// The addresses of a name and how long the resolver says they hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answers {
    pub addresses: Vec<IpAddr>,
    pub ttl: Duration,
}

type Lookup = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = io::Result<Answers>> + Send>> + Send + Sync>;

struct Cached {
    addresses: Vec<IpAddr>,
    expires: Instant,
}

pub struct Resolver {
    /// `None` asks the system only (the ESP32-C3).
    doh: Option<Lookup>,
    system: Lookup,
    retry_after: Duration,
    cache: Mutex<HashMap<String, Cached>>,
    /// While set and in the future, DoH is not asked.
    doh_down_until: Mutex<Option<Instant>>,
    /// DoH lookups one by one: each is a TLS handshake that competes with the tunnel's for internal RAM.
    one_at_a_time: tokio::sync::Mutex<()>,
}

impl Resolver {
    /// The system resolver alone.
    pub fn system() -> Self {
        Self::with_lookups(None, Arc::new(|host| Box::pin(system_lookup(host))), DOH_RETRY_AFTER)
    }

    /// DoH over `transport` (HTTPS with the certificate bundle), the system resolver as the stopgap.
    pub fn over_doh(transport: Arc<dyn Transport + Send + Sync>) -> Self {
        Self::with_lookups(
            Some(Arc::new(move |host| Box::pin(doh_lookup(transport.clone(), host)))),
            Arc::new(|host| Box::pin(system_lookup(host))),
            DOH_RETRY_AFTER,
        )
    }

    /// A resolver over chosen lookups (a test that has no network).
    pub fn with_lookups(doh: Option<Lookup>, system: Lookup, retry_after: Duration) -> Self {
        Self {
            doh,
            system,
            retry_after,
            cache: Mutex::default(),
            doh_down_until: Mutex::default(),
            one_at_a_time: tokio::sync::Mutex::new(()),
        }
    }

    /// The addresses of `host`. Empty when the name has none; an error only when no resolver could be asked.
    pub async fn lookup(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        let key = host.to_ascii_lowercase();

        if let Some(cached) = self.cached(&key) {
            return Ok(cached);
        }

        if let Some(doh) = self.doh.as_ref().filter(|_| self.doh_is_up()) {
            let _turn = self.one_at_a_time.lock().await;

            // The lookup that held the turn may have answered for this very name.
            if let Some(cached) = self.cached(&key) {
                return Ok(cached);
            }

            // Or it found DoH down: every lookup in the queue would wait for the same failure, one after another.
            if self.doh_is_up() {
                let asked = tokio::time::timeout(DOH_LOOKUP_TIMEOUT, doh(key.clone()))
                    .await
                    .unwrap_or_else(|_| Err(io::Error::other("DoH timed out")));

                match asked {
                    Ok(answers) => return Ok(self.keep(key, answers)),
                    Err(error) => {
                        log::debug!("DoH failed ({error}); the system resolver answers for a while");
                        *self.doh_down_until.lock().expect("doh lock") = Some(Instant::now() + self.retry_after);
                    }
                }
            }
        }

        let answers = (self.system)(key.clone()).await?;

        Ok(self.keep(key, answers))
    }

    fn doh_is_up(&self) -> bool {
        self.doh_down_until
            .lock()
            .expect("doh lock")
            .is_none_or(|until| Instant::now() >= until)
    }

    fn cached(&self, key: &str) -> Option<Vec<IpAddr>> {
        let cache = self.cache.lock().expect("dns cache lock");

        cache
            .get(key)
            .filter(|cached| Instant::now() < cached.expires)
            .map(|cached| cached.addresses.clone())
    }

    fn keep(&self, key: String, answers: Answers) -> Vec<IpAddr> {
        let mut cache = self.cache.lock().expect("dns cache lock");
        let now = Instant::now();

        if cache.len() >= ESP_DNS_CACHE_MAX_ENTRIES {
            cache.retain(|_, cached| cached.expires > now);
        }

        if cache.len() < ESP_DNS_CACHE_MAX_ENTRIES {
            cache.insert(
                key,
                Cached {
                    addresses: answers.addresses.clone(),
                    expires: now + answers.ttl.clamp(DNS_CACHE_MIN_TTL, DNS_CACHE_MAX_TTL),
                },
            );
        }

        answers.addresses
    }
}

async fn system_lookup(host: String) -> io::Result<Answers> {
    let addresses = tokio::net::lookup_host((host.as_str(), 0))
        .await?
        .map(|address| address.ip())
        .collect();

    Ok(Answers {
        addresses,
        ttl: DNS_CACHE_MIN_TTL,
    })
}

/// Asks the DoH servers in turn for the A records; the first that answers wins. The HTTP client blocks, so each request
/// runs on tokio's blocking pool.
async fn doh_lookup(transport: Arc<dyn Transport + Send + Sync>, host: String) -> io::Result<Answers> {
    let Some(query) = wire::query(&host) else {
        // Not a name DNS can carry: it has no addresses, and no server is to blame for that.
        return Ok(Answers {
            addresses: Vec::new(),
            ttl: DNS_CACHE_MIN_TTL,
        });
    };
    let mut last = io::Error::other("no DoH server is configured");

    for server in DOH_SERVERS {
        let (transport, query) = (transport.clone(), query.clone());
        let asked = tokio::task::spawn_blocking(move || post(&*transport, server, query))
            .await
            .map_err(io::Error::other)
            .and_then(|answered| answered);

        match asked {
            Ok(answers) => return Ok(answers),
            Err(error) => last = error,
        }
    }

    Err(last)
}

fn post(transport: &dyn Transport, server: &str, query: Vec<u8>) -> io::Result<Answers> {
    let response = transport
        .send(&Request {
            timeout: Some(DOH_TIMEOUT),
            method: Method::Post,
            url: server.to_owned(),
            headers: vec![
                ("content-type", DOH_CONTENT_TYPE.to_owned()),
                ("accept", DOH_CONTENT_TYPE.to_owned()),
            ],
            body: query,
        })
        .map_err(io::Error::other)?;

    if !(200..300).contains(&response.status) {
        return Err(io::Error::other(format!("DoH server answered {}", response.status)));
    }

    wire::answers(&response.body).ok_or_else(|| io::Error::other("unreadable DoH answer"))
}

/// The little of RFC 1035 a DoH client needs: one A question out, A records in.
mod wire {
    use std::net::Ipv4Addr;

    use super::*;

    const TYPE_A: u16 = 1;
    const CLASS_IN: u16 = 1;
    const FLAG_RECURSION_DESIRED: u16 = 0x0100;
    const RCODE_MASK: u16 = 0x000f;
    const RCODE_SERVFAIL: u16 = 2;
    const RCODE_NXDOMAIN: u16 = 3;
    const RCODE_REFUSED: u16 = 5;
    const HEADER_BYTES: usize = 12;
    const MAX_LABEL_BYTES: usize = 63;
    const MAX_NAME_BYTES: usize = 253;
    const POINTER_MASK: u8 = 0xc0;

    /// A query for the A records of `host`; `None` when it is not a valid ASCII name.
    pub fn query(host: &str) -> Option<Vec<u8>> {
        let name = host.trim_end_matches('.');

        if name.is_empty() || name.len() > MAX_NAME_BYTES || !name.is_ascii() {
            return None;
        }

        // The id is zero: RFC 8484 asks for it, so that identical queries can share a cache.
        let mut packet = vec![0, 0];

        packet.extend_from_slice(&FLAG_RECURSION_DESIRED.to_be_bytes());
        packet.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);

        for label in name.split('.') {
            if label.is_empty() || label.len() > MAX_LABEL_BYTES {
                return None;
            }

            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }

        packet.push(0);
        packet.extend_from_slice(&TYPE_A.to_be_bytes());
        packet.extend_from_slice(&CLASS_IN.to_be_bytes());

        Some(packet)
    }

    /// The addresses of a response and the lowest TTL among them; no addresses for a name that does not exist or that the
    /// server will not or cannot answer (SERVFAIL, REFUSED): that is about the name, and a client must not be able to
    /// send the whole board to the system resolver by asking for such a name. `None`: an answer that is not one.
    pub fn answers(packet: &[u8]) -> Option<Answers> {
        let flags = u16::from_be_bytes(packet.get(2..4)?.try_into().ok()?);
        let questions = u16::from_be_bytes(packet.get(4..6)?.try_into().ok()?);
        let records = u16::from_be_bytes(packet.get(6..8)?.try_into().ok()?);
        let mut offset = HEADER_BYTES;
        let none = Answers {
            addresses: Vec::new(),
            ttl: DNS_CACHE_MIN_TTL,
        };

        match flags & RCODE_MASK {
            0 => {}
            RCODE_NXDOMAIN | RCODE_SERVFAIL | RCODE_REFUSED => return Some(none),
            _ => return None,
        }

        for _ in 0..questions {
            offset = skip_name(packet, offset)? + 4;
        }

        let mut addresses = Vec::new();
        let mut ttl = DNS_CACHE_MAX_TTL;

        for _ in 0..records {
            offset = skip_name(packet, offset)?;

            let header = packet.get(offset..offset + 10)?;
            let record_type = u16::from_be_bytes([header[0], header[1]]);
            let record_ttl = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
            let length = usize::from(u16::from_be_bytes([header[8], header[9]]));
            let data = packet.get(offset + 10..offset + 10 + length)?;

            offset += 10 + length;

            if record_type == TYPE_A && data.len() == 4 {
                addresses.push(IpAddr::V4(Ipv4Addr::new(data[0], data[1], data[2], data[3])));
                ttl = ttl.min(Duration::from_secs(u64::from(record_ttl)));
            }
        }

        Some(if addresses.is_empty() {
            none
        } else {
            Answers { addresses, ttl }
        })
    }

    /// The offset after the (possibly compressed) name at `offset`.
    fn skip_name(packet: &[u8], mut offset: usize) -> Option<usize> {
        loop {
            let length = *packet.get(offset)?;

            if length & POINTER_MASK == POINTER_MASK {
                return Some(offset + 2);
            }

            if length == 0 {
                return Some(offset + 1);
            }

            offset += 1 + usize::from(length);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const SHORT_RETRY: Duration = Duration::from_millis(80);

    fn answering(addresses: &[&str], calls: &Arc<AtomicUsize>) -> Lookup {
        let addresses: Vec<IpAddr> = addresses.iter().map(|address| address.parse().unwrap()).collect();
        let calls = calls.clone();

        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);

            let addresses = addresses.clone();

            Box::pin(async move {
                Ok(Answers {
                    addresses,
                    ttl: DNS_CACHE_MIN_TTL,
                })
            })
        })
    }

    fn failing(calls: &Arc<AtomicUsize>) -> Lookup {
        let calls = calls.clone();

        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);

            Box::pin(async { Err(io::Error::other("unreachable")) })
        })
    }

    /// With DoH down the system resolver answers, DoH is left alone for a while and then tried again.
    #[tokio::test]
    async fn when_doh_is_down_the_system_resolver_answers_and_doh_is_retried_later() {
        let (doh_calls, system_calls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let resolver = Resolver::with_lookups(
            Some(failing(&doh_calls)),
            answering(&["93.184.216.34"], &system_calls),
            SHORT_RETRY,
        );

        assert_eq!(
            resolver.lookup("a.example").await.unwrap(),
            ["93.184.216.34".parse::<IpAddr>().unwrap()]
        );
        resolver.lookup("b.example").await.unwrap();
        resolver.lookup("c.example").await.unwrap();

        assert_eq!(
            doh_calls.load(Ordering::SeqCst),
            1,
            "DoH is not hammered while it is down"
        );
        assert_eq!(system_calls.load(Ordering::SeqCst), 3);

        tokio::time::sleep(SHORT_RETRY * 2).await;
        resolver.lookup("d.example").await.unwrap();

        assert_eq!(
            doh_calls.load(Ordering::SeqCst),
            2,
            "DoH is tried again after the pause"
        );
    }

    /// Lookups that queued for the turn behind the one that found DoH down must not each wait for DoH to fail again.
    #[tokio::test]
    async fn queued_lookups_skip_doh_once_the_first_one_found_it_down() {
        let (doh_calls, system_calls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let calls = doh_calls.clone();
        let resolver = Resolver::with_lookups(
            Some(Arc::new(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);

                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(10)).await;

                    Err(io::Error::other("unreachable"))
                })
            })),
            answering(&["93.184.216.34"], &system_calls),
            DOH_RETRY_AFTER,
        );

        let (first, second, third) = tokio::join!(
            resolver.lookup("a.example"),
            resolver.lookup("b.example"),
            resolver.lookup("c.example")
        );

        assert!([first, second, third].iter().all(|answer| answer.is_ok()));
        assert_eq!(doh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(system_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn answers_are_kept_for_their_ttl_and_a_working_doh_never_reaches_the_system_resolver() {
        let (doh_calls, system_calls) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let resolver = Resolver::with_lookups(
            Some(answering(&["1.2.3.4"], &doh_calls)),
            failing(&system_calls),
            SHORT_RETRY,
        );

        resolver.lookup("Cached.Example").await.unwrap();
        resolver.lookup("cached.example").await.unwrap();

        assert_eq!(
            (doh_calls.load(Ordering::SeqCst), system_calls.load(Ordering::SeqCst)),
            (1, 0)
        );
    }

    /// The two DoH servers are asked in turn: the second only when the first fails, and the cache keeps its answer.
    #[tokio::test]
    async fn doh_asks_cloudflare_then_google_with_one_request_at_a_time() {
        struct Servers(Mutex<Vec<String>>);

        impl Transport for Servers {
            fn send(&self, request: &Request) -> Result<crate::api::Response, String> {
                self.0.lock().unwrap().push(request.url.clone());

                if request.url != DOH_SERVERS[1] {
                    return Err("no route".into());
                }

                let query = request.body.clone();
                let mut response = vec![0, 0, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];

                response.extend_from_slice(&query[12..]);
                response.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0x01, 0x2c, 0, 4, 93, 184, 216, 34]);

                Ok(crate::api::Response {
                    status: 200,
                    body: response,
                })
            }
        }

        let servers = Arc::new(Servers(Mutex::default()));
        let resolver = Resolver::over_doh(servers.clone());

        assert_eq!(
            resolver.lookup("example.com").await.unwrap(),
            ["93.184.216.34".parse::<IpAddr>().unwrap()]
        );
        resolver.lookup("example.com").await.unwrap();

        assert_eq!(
            *servers.0.lock().unwrap(),
            DOH_SERVERS,
            "one request per server, the second lookup is cached"
        );
    }

    /// A name the DoH server answers with SERVFAIL has no addresses; it is not a reason to leave DoH, or one client could
    /// move the whole board to the system resolver for a minute with a name of its choice.
    #[tokio::test]
    async fn a_servfail_name_has_no_addresses_and_does_not_take_doh_down() {
        struct Servfail(AtomicUsize);

        impl Transport for Servfail {
            fn send(&self, request: &Request) -> Result<crate::api::Response, String> {
                self.0.fetch_add(1, Ordering::SeqCst);

                let mut response = vec![0, 0, 0x81, 0x82, 0, 1, 0, 0, 0, 0, 0, 0];

                response.extend_from_slice(&request.body[12..]);

                Ok(crate::api::Response {
                    status: 200,
                    body: response,
                })
            }
        }

        let servfail = Arc::new(Servfail(AtomicUsize::new(0)));
        let resolver = Resolver::over_doh(servfail.clone());

        assert!(resolver.lookup("broken.example").await.unwrap().is_empty());
        assert!(resolver.lookup("other.example").await.unwrap().is_empty());

        assert_eq!(
            servfail.0.load(Ordering::SeqCst),
            2,
            "DoH asked for both names, never the system resolver"
        );
    }

    #[test]
    fn queries_and_answers_follow_rfc_1035() {
        let query = wire::query("example.com").unwrap();

        assert_eq!(&query[..4], [0, 0, 1, 0], "id zero, recursion desired");
        assert_eq!(&query[12..], b"\x07example\x03com\x00\x00\x01\x00\x01");
        assert!(wire::query("bad..name").is_none());
        assert!(wire::query("münchen.de").is_none());

        // The answer of a server: the question, then one A record whose name is a pointer to the question.
        let mut response = vec![0, 0, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];

        response.extend_from_slice(&query[12..]);
        response.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0x01, 0x2c, 0, 4, 93, 184, 216, 34]);

        assert_eq!(
            wire::answers(&response).unwrap(),
            Answers {
                addresses: vec!["93.184.216.34".parse().unwrap()],
                ttl: Duration::from_secs(300),
            }
        );

        // NXDOMAIN, SERVFAIL and REFUSED are answers without addresses; a format error is not an answer.
        for rcode in [0x83, 0x82, 0x85] {
            response[3] = rcode;
            assert!(wire::answers(&response).unwrap().addresses.is_empty(), "{rcode:#x}");
        }

        response[3] = 0x81;
        assert!(wire::answers(&response).is_none());
        assert!(wire::answers(&response[..9]).is_none());
    }
}
