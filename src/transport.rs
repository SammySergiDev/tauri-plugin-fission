//! `POST {endpoint}/v1/events/batch` with the rules of
//! `@fissiongg/sdk`:
//!
//! - 2xx with a JSON body: sent. A 2xx that is not JSON (a captive portal's
//!   page) is retried.
//! - 401 and 403: stop sending and keep the queue until the next launch.
//! - 402 `quota_exceeded` (Free's hard stop): keep the queue and send nothing
//!   until midnight UTC of the `resets` day in `x-fission-quota` (or the
//!   body's `periodEnd`), plus up to a minute of jitter; an hour when no day
//!   is given; never more than 35 days.
//! - 429: retry after `retry-after` seconds.
//! - any other 4xx: the server will never take the batch, so drop it.
//! - 5xx and network errors: retry with jittered backoff (1 s to 60 s).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{contract, envelope::now_ms};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    Drop(u16),
    AuthStop(u16),
    /// Retry; `Some` when the server said when.
    Retry(Option<Duration>),
    /// Over quota: hold everything for this long. Not a failure.
    Paused(Duration),
}

const QUOTA_PAUSE_FALLBACK: Duration = Duration::from_secs(60 * 60);
const QUOTA_PAUSE_MAX: Duration = Duration::from_secs(35 * 24 * 60 * 60);
const QUOTA_RESUME_JITTER_MS: u64 = 60_000;

/// Days since 1970-01-01 of a `YYYY-MM-DD` date.
fn days_from_civil(date: &str) -> Option<i64> {
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| date.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468)
}

/// How long a 402 pauses sending, as `quotaPauseUntil` in the SDK.
pub fn quota_pause(quota_header: Option<&str>, body: &str, now_ms: u64) -> Duration {
    let from_header = quota_header.and_then(|h| {
        h.split(';')
            .filter_map(|part| part.split_once('='))
            .find(|(k, _)| k.trim() == "resets")
            .map(|(_, v)| v.trim().to_owned())
    });
    let from_body = || {
        serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v["periodEnd"].as_str().map(str::to_owned))
    };
    let reset_ms = from_header
        .or_else(from_body)
        .and_then(|day| days_from_civil(&day))
        .and_then(|days| u64::try_from(days).ok())
        .map(|days| days * 86_400_000)
        .filter(|&at| at > now_ms);
    let pause = match reset_ms {
        Some(at) => Duration::from_millis(at - now_ms + jitter_ms(QUOTA_RESUME_JITTER_MS)),
        None => QUOTA_PAUSE_FALLBACK,
    };
    pause.min(QUOTA_PAUSE_MAX)
}

/// A pseudo-random value in `0..max`, from the clock's nanoseconds.
fn jitter_ms(max: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    u64::from(nanos) % max.max(1)
}

/// The decision for one response. `header` reads a response header.
pub fn classify(status: u16, body: &str, header: impl Fn(&str) -> Option<String>) -> Outcome {
    let retry_after = header("retry-after");
    match status {
        200..=299 if serde_json::from_str::<serde_json::Value>(body).is_ok() => Outcome::Sent,
        200..=299 => Outcome::Retry(None),
        401 | 403 => Outcome::AuthStop(status),
        402 => Outcome::Paused(quota_pause(
            header("x-fission-quota").as_deref(),
            body,
            now_ms(),
        )),
        429 => Outcome::Retry(
            retry_after
                .as_deref()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|s| Duration::from_secs(s.min(3600))),
        ),
        400..=499 => Outcome::Drop(status),
        _ => Outcome::Retry(None),
    }
}

/// Backoff after `failures` failed attempts in a row: doubling from 1 s,
/// capped at 60 s, with up to half of it taken off at random.
pub fn backoff(failures: u32) -> Duration {
    let full = 1000u64
        .saturating_mul(1 << failures.saturating_sub(1).min(6))
        .min(60_000);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    Duration::from_millis(full - (full / 2) * u64::from(nanos % 1000) / 1000)
}

pub struct Transport {
    agent: ureq::Agent,
    url: String,
    api_key: String,
}

impl Transport {
    pub fn new(endpoint: &str, api_key: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            agent,
            url: format!("{}/v1/events/batch", endpoint.trim_end_matches('/')),
            api_key: api_key.to_owned(),
        }
    }

    /// Sends serialized envelopes as one batch, waiting at most `timeout`.
    pub fn send(&self, envelopes: &[&str], timeout: Duration) -> Outcome {
        let body = format!(r#"{{"events":[{}]}}"#, envelopes.join(","));
        let response = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", self.api_key))
            .header(contract::SDK_VERSION_HEADER, SDK_VERSION)
            .header(contract::WIRE_VERSION_HEADER, contract::WIRE_VERSION)
            .send(body);
        match response {
            Ok(mut r) => {
                let status = r.status().as_u16();
                let headers = r.headers().clone();
                let text = r.body_mut().read_to_string().unwrap_or_default();
                classify(status, &text, |name| {
                    headers
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned)
                })
            }
            Err(e) => {
                log::debug!("fission: send failed: {e}");
                Outcome::Retry(None)
            }
        }
    }
}

/// What the `x-fission-sdk-version` header carries, so ingest can tell the
/// plugin from the npm SDK.
pub const SDK_VERSION: &str = concat!("tauri-plugin-fission/", env!("CARGO_PKG_VERSION"));

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<String> {
        None
    }

    fn retry_after(value: &'static str) -> impl Fn(&str) -> Option<String> {
        move |name| (name == "retry-after").then(|| value.to_owned())
    }

    #[test]
    fn classifies_like_the_sdk() {
        assert_eq!(classify(202, r#"{"accepted":1}"#, none), Outcome::Sent);
        assert_eq!(
            classify(200, "<html>wifi login</html>", none),
            Outcome::Retry(None)
        );
        assert_eq!(classify(401, "", none), Outcome::AuthStop(401));
        assert_eq!(classify(403, "", none), Outcome::AuthStop(403));
        assert_eq!(
            classify(429, "", retry_after(" 7 ")),
            Outcome::Retry(Some(Duration::from_secs(7)))
        );
        assert_eq!(
            classify(429, "", retry_after("Wed, 21 Oct 2026 07:28:00 GMT")),
            Outcome::Retry(None)
        );
        assert_eq!(classify(400, "{}", none), Outcome::Drop(400));
        assert_eq!(classify(413, "{}", none), Outcome::Drop(413));
        assert_eq!(classify(500, "", none), Outcome::Retry(None));
        assert_eq!(classify(503, "", none), Outcome::Retry(None));
        assert!(matches!(classify(402, "{}", none), Outcome::Paused(_)));
    }

    #[test]
    fn a_402_pauses_until_the_reset_day() {
        // 2026-12-06T12:00:00Z; the period resets 2027-01-01T00:00:00Z.
        let now = 1_796_558_400_000;
        let until_reset = Duration::from_millis(1_798_761_600_000 - now);
        let minute = Duration::from_secs(60);
        let header = Some("level=over; events=400000; included=250000; pct=160; resets=2027-01-01");
        let pause = quota_pause(header, "", now);
        assert!(
            pause >= until_reset && pause < until_reset + minute,
            "{pause:?}"
        );
        // The body's periodEnd when the header has no day.
        let body = r#"{"error":"quota_exceeded","periodEnd":"2027-01-01"}"#;
        let pause = quota_pause(None, body, now);
        assert!(
            pause >= until_reset && pause < until_reset + minute,
            "{pause:?}"
        );
        // No day, a past day or a garbled one: an hour.
        assert_eq!(quota_pause(None, "{}", now), QUOTA_PAUSE_FALLBACK);
        assert_eq!(
            quota_pause(Some("resets=2026-01-01"), "", now),
            QUOTA_PAUSE_FALLBACK
        );
        assert_eq!(
            quota_pause(Some("resets=2027-13-01"), "", now),
            QUOTA_PAUSE_FALLBACK
        );
        // Never more than 35 days.
        assert_eq!(
            quota_pause(Some("resets=2099-01-01"), "", now),
            QUOTA_PAUSE_MAX
        );
        assert_eq!(days_from_civil("1970-01-01"), Some(0));
        assert_eq!(days_from_civil("2000-03-01"), Some(11_017));
    }

    #[test]
    fn backoff_doubles_to_a_minute_with_jitter() {
        for (failures, full) in [(1, 1000), (2, 2000), (3, 4000), (7, 60_000), (40, 60_000)] {
            let d = backoff(failures).as_millis() as u64;
            assert!(d > full / 2 && d <= full, "{failures}: {d}");
        }
    }

    #[test]
    fn sdk_version_fits_the_header_ingest_reads() {
        // The ingest endpoint drops values over 32 bytes.
        assert!(SDK_VERSION.len() <= 32);
    }

    #[test]
    fn talks_to_a_server_like_the_sdk() {
        use crate::test_support::{ok, Server};
        let html = || (200, vec![], "<html>wifi login</html>".to_owned());
        let server = Server::start(vec![
            ok(),
            (400, vec![], r#"{"error":"invalid_payload"}"#.into()),
            (401, vec![], "{}".into()),
            (429, vec![("retry-after", "3".to_owned())], "{}".into()),
            (
                402,
                vec![(
                    "x-fission-quota",
                    "level=over; resets=2099-01-01".to_owned(),
                )],
                "{}".into(),
            ),
            (500, vec![], "oops".into()),
            html(),
        ]);
        let transport = Transport::new(&format!("{}/", server.url), "fis_test");
        let batch = [r#"{"a":1}"#, r#"{"b":"é"}"#];
        let t = Duration::from_secs(5);
        assert_eq!(transport.send(&batch, t), Outcome::Sent);
        assert_eq!(transport.send(&batch, t), Outcome::Drop(400));
        assert_eq!(transport.send(&batch, t), Outcome::AuthStop(401));
        assert_eq!(
            transport.send(&batch, t),
            Outcome::Retry(Some(Duration::from_secs(3)))
        );
        assert_eq!(transport.send(&batch, t), Outcome::Paused(QUOTA_PAUSE_MAX));
        assert_eq!(transport.send(&batch, t), Outcome::Retry(None));
        assert_eq!(transport.send(&batch, t), Outcome::Retry(None));

        let r = &server.requests()[0];
        assert_eq!(
            (r.method.as_str(), r.path.as_str()),
            ("POST", "/v1/events/batch")
        );
        assert_eq!(r.body, r#"{"events":[{"a":1},{"b":"é"}]}"#);
        assert_eq!(r.header("content-type"), Some("application/json"));
        assert_eq!(r.header("authorization"), Some("Bearer fis_test"));
        assert_eq!(r.header(contract::SDK_VERSION_HEADER), Some(SDK_VERSION));
        assert_eq!(
            r.header(contract::WIRE_VERSION_HEADER),
            Some(contract::WIRE_VERSION)
        );
    }

    #[test]
    fn a_network_error_is_retried() {
        // Nothing listens on a port that was just freed.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let transport = Transport::new(&format!("http://127.0.0.1:{port}"), "fis_test");
        assert_eq!(
            transport.send(&["{}"], Duration::from_secs(2)),
            Outcome::Retry(None)
        );
    }
}
