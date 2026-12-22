//! The envelope as `@fissiongg/sdk` defines it. Field order is the
//! order of `EventEnvelope` and `AnalyticsEvent` there, so a serialized
//! envelope has the same bytes `JSON.stringify` writes
//! (`wire/envelopes.json` holds the two to that).

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Free-form properties, in insertion order.
pub type Properties = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub id: String,
    pub user_id: String,
    /// Serialized as `null` when absent, as the SDK does.
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    pub timestamp: String,
    pub event: Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// One of `contract::EVENT_TYPES`.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<Properties>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_event_id: Option<String>,
}

impl Event {
    pub fn new(kind: &str, name: Option<&str>, properties: Properties) -> Self {
        Self {
            kind: kind.to_owned(),
            name: name.map(str::to_owned),
            properties: Some(properties),
            duration_ms: None,
            parent_event_id: None,
        }
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `ms` since the epoch as `Date.prototype.toISOString` writes it:
/// `2026-12-06T12:00:00.000Z`.
pub fn iso8601(ms: u64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{:03}Z",
        ms % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_matches_to_iso_string() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00.000Z");
        // new Date(1796558400000).toISOString()
        assert_eq!(iso8601(1_796_558_400_000), "2026-12-06T12:00:00.000Z");
        // A leap day and milliseconds.
        assert_eq!(iso8601(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(iso8601(4_107_542_399_999), "2100-02-28T23:59:59.999Z");
    }

    #[test]
    fn absent_optionals_are_omitted_and_a_missing_session_is_null() {
        let envelope = Envelope {
            id: "i".into(),
            user_id: "u".into(),
            session_id: None,
            app_version: None,
            timestamp: "t".into(),
            event: Event {
                kind: "custom".into(),
                name: Some("n".into()),
                properties: None,
                duration_ms: None,
                parent_event_id: None,
            },
        };
        assert_eq!(
            serde_json::to_string(&envelope).unwrap(),
            r#"{"id":"i","userId":"u","sessionId":null,"timestamp":"t","event":{"type":"custom","name":"n"}}"#
        );
    }
}
