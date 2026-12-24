//! Small pure helpers.

use std::net::Ipv4Addr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

const REDACTED: &str = "[redacted]";

/// Locks a mutex even if another thread panicked while holding it.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wall clock, in milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// Formats epoch milliseconds like JavaScript's `Date.toISOString()`.
pub fn iso(ms: i64) -> String {
    let (days, in_day) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Civil-from-days, by Howard Hinnant.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (secs, millis) = (in_day / 1000, in_day % 1000);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// Strict dotted quad: no leading zeros, no surrounding whitespace.
pub fn parse_ipv4(value: &str) -> Option<Ipv4Addr> {
    value.parse().ok()
}

/// True for globally routable addresses. A captive portal or a broken provider answering with a
/// private address must never reach OVH.
pub fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

/// Percent-encodes like JavaScript's `encodeURIComponent`, which is what OVH signatures expect.
pub fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Removes the query and fragment from a URL before it is logged or shown.
pub fn sanitize_url(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// Replaces every secret in a message, raw or percent-encoded, with a fixed marker.
pub fn redact(message: &str, secrets: &[String]) -> String {
    let mut out = message.to_owned();
    for secret in secrets.iter().filter(|secret| secret.len() >= 8) {
        out = out.replace(secret.as_str(), REDACTED);
        out = out.replace(&encode_component(secret), REDACTED);
    }
    out
}

/// Compares two secrets without revealing through timing where they differ.
pub fn secret_eq(left: &str, right: &str) -> bool {
    if left.is_empty() || left.len() != right.len() {
        return false;
    }
    let diff = left
        .bytes()
        .zip(right.bytes())
        .fold(0u8, |diff, (a, b)| std::hint::black_box(diff | (a ^ b)));
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_iso_dates() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(iso(1_798_761_599_999), "2026-12-31T23:59:59.999Z");
    }

    #[test]
    fn rejects_malformed_ipv4() {
        for bad in ["", "1.1.1", "256.1.1.1", "01.1.1.1", " 1.1.1.1", "1.1.1.1.1", "::1"] {
            assert!(parse_ipv4(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn tells_public_from_reserved_addresses() {
        for reserved in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!is_public_ipv4(reserved.parse().unwrap()), "{reserved}");
        }
        for public in
            ["1.1.1.1", "100.63.0.1", "100.128.0.1", "172.32.0.1", "192.0.1.1", "223.1.1.1"]
        {
            assert!(is_public_ipv4(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn redacts_raw_and_encoded_secrets() {
        let secrets = vec!["s3cret/key+1".to_owned(), "short".to_owned()];
        assert_eq!(
            redact("a s3cret/key+1 b s3cret%2Fkey%2B1 short", &secrets),
            "a [redacted] b [redacted] short"
        );
    }

    #[test]
    fn compares_secrets() {
        assert!(secret_eq("abc", "abc"));
        assert!(!secret_eq("abc", "abd"));
        assert!(!secret_eq("abc", "abcd"));
        assert!(!secret_eq("", ""));
    }
}
