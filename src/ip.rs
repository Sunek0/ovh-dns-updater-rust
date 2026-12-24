//! Public IPv4 detection.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::Read;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ureq::Agent;
use ureq::config::IpFamily;

use crate::log;
use crate::state::{ProviderFailure, StateStore};
use crate::util::{is_public_ipv4, lock, parse_ipv4, sanitize_url};

const TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_TTL: Duration = Duration::from_secs(30);
/// An address takes 15 bytes at most; the slack allows for surrounding whitespace.
const MAX_RESPONSE_BYTES: u64 = 64;

type Detection = Result<Ipv4Addr, String>;

pub struct IpService {
    agent: Agent,
    providers: Vec<String>,
    store: Arc<StateStore>,
    /// Number of finished detections, readable while one is running.
    finished: AtomicU64,
    last: Mutex<Option<(Detection, Instant)>>,
}

impl IpService {
    pub fn new(agent: Agent, providers: Vec<String>, store: Arc<StateStore>) -> Self {
        Self { agent, providers, store, finished: AtomicU64::new(0), last: Mutex::new(None) }
    }

    /// Returns the public address, from the cache unless `force` is set. Callers that arrive
    /// while a detection is running share its result.
    pub fn public_ip(&self, force: bool) -> Detection {
        let seen = self.finished.load(Ordering::SeqCst);
        let mut last = lock(&self.last);

        if let Some((result, at)) = &*last {
            if self.finished.load(Ordering::SeqCst) != seen {
                return result.clone();
            }
            if !force && result.is_ok() && at.elapsed() < CACHE_TTL {
                return result.clone();
            }
        }

        let result = self.detect();
        *last = Some((result.clone(), Instant::now()));
        self.finished.fetch_add(1, Ordering::SeqCst);
        result
    }

    fn detect(&self) -> Detection {
        let mut failures = Vec::new();
        for provider in shuffled(&self.providers) {
            let name = sanitize_url(provider);
            match self.ask(provider) {
                Ok(ip) => {
                    log!(Info, "Public IP detected", provider = name, ip = ip);
                    self.store.record_ip_detection(Some(name), failures);
                    return Ok(ip);
                }
                Err(error) => {
                    let error = error.replace(provider, name);
                    log!(
                        Warn,
                        "IP provider failed, trying the next one",
                        provider = name,
                        error = error
                    );
                    failures.push(ProviderFailure { provider: name.to_owned(), error });
                }
            }
        }
        self.store.record_ip_detection(None, failures);
        Err("Could not determine public IP from any provider".into())
    }

    fn ask(&self, provider: &str) -> Detection {
        // IPv4 only: over IPv6 a provider would answer with the wrong kind of address.
        let mut response = self
            .agent
            .get(provider)
            .config()
            .ip_family(IpFamily::Ipv4Only)
            .timeout_global(Some(TIMEOUT))
            .build()
            .call()
            .map_err(|err| err.to_string())?;

        // Redirects are not followed, so they end up here too: whoever answers decides which
        // address is written to the DNS records.
        if !response.status().is_success() {
            return Err(format!("Status {}", response.status().as_u16()));
        }

        let mut body = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|err| err.to_string())?;
        if body.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(format!("Response larger than {MAX_RESPONSE_BYTES} bytes"));
        }

        std::str::from_utf8(&body)
            .ok()
            .and_then(|text| parse_ipv4(text.trim()))
            .filter(|ip| is_public_ipv4(*ip))
            // The body is left out: it would end up in logs and in the UI.
            .ok_or_else(|| "Response is not a public IPv4 address".into())
    }
}

/// Fisher-Yates, to spread the load between providers.
fn shuffled(items: &[String]) -> Vec<&String> {
    let mut items: Vec<_> = items.iter().collect();
    for index in (1..items.len()).rev() {
        let random = RandomState::new().build_hasher().finish();
        items.swap(index, (random % (index as u64 + 1)) as usize);
    }
    items
}
