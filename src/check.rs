//! `checkEnvelope` and `batchFit` from `@fissiongg/sdk`, in Rust.
//!
//! The plugin refuses to queue an envelope ingest would reject, so one bad
//! event is dropped alone instead of failing its whole batch. The verdict
//! must equal the TypeScript one for every case in `wire/cases.json`
//! (the `fixtures` tests below). Like the TypeScript, it judges the envelope as
//! the server's body parser leaves it: every string trimmed, and `null` when
//! nothing is left.

use serde_json::{Map, Value};

use crate::contract;

/// The first rule an envelope breaks: `field` is the dotted path the server
/// reports (`event.name`), `rule` its rule name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub field: String,
    pub rule: &'static str,
}

fn violation(field: &str, rule: &'static str) -> Option<Violation> {
    Some(Violation {
        field: field.to_owned(),
        rule,
    })
}

/// `String.prototype.trim`'s whitespace: ECMAScript WhiteSpace and
/// LineTerminator. Not `char::is_whitespace`, which adds U+0085 and drops
/// U+FEFF.
fn js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The server's JSON reviver (`WIRE_JSON_PARSING`): strings trimmed, empty
/// ones `null`. Keys are left alone.
fn as_server(value: Value) -> Value {
    match value {
        Value::String(s) => {
            let t = s.trim_matches(js_whitespace);
            if t.is_empty() {
                Value::Null
            } else {
                Value::String(t.to_owned())
            }
        }
        Value::Array(items) => Value::Array(items.into_iter().map(as_server).collect()),
        Value::Object(map) => {
            Value::Object(map.into_iter().map(|(k, v)| (k, as_server(v))).collect())
        }
        other => other,
    }
}

/// Length as JavaScript measures it, in UTF-16 code units.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The first `maxProperties*` limit a properties bag breaks.
pub fn check_properties(value: &Value) -> Option<&'static str> {
    fn walk(node: &Value, level: usize, keys: &mut usize, depth: &mut usize) {
        *depth = (*depth).max(level);
        if *depth > contract::MAX_PROPERTIES_DEPTH || *keys > contract::MAX_PROPERTIES_KEYS {
            return;
        }
        match node {
            Value::Array(items) => items.iter().for_each(|v| walk(v, level + 1, keys, depth)),
            Value::Object(map) => {
                for v in map.values() {
                    *keys += 1;
                    walk(v, level + 1, keys, depth);
                }
            }
            _ => {}
        }
    }
    let (mut keys, mut depth) = (0, 0);
    walk(value, 0, &mut keys, &mut depth);
    if keys > contract::MAX_PROPERTIES_KEYS {
        return Some("properties_too_many_keys");
    }
    if depth > contract::MAX_PROPERTIES_DEPTH {
        return Some("properties_too_deep");
    }
    let bytes = serde_json::to_string(value).map_or(usize::MAX, |s| s.len());
    (bytes > contract::MAX_PROPERTIES_BYTES).then_some("properties_too_large")
}

/// `Number(value)` for the JSON values a parsed body can hold. Strings here
/// are already trimmed and non-empty.
fn js_number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        Value::String(s) => {
            let radix = |p: &str, r| {
                s.strip_prefix(p)
                    .or_else(|| s.strip_prefix(&p.to_uppercase()))
                    .map(|d| (d, r))
            };
            if let Some((digits, r)) = radix("0x", 16)
                .or_else(|| radix("0o", 8))
                .or_else(|| radix("0b", 2))
            {
                return u64::from_str_radix(digits, r).map_or(f64::NAN, |n| n as f64);
            }
            // Rust accepts `inf` and `nan`, JavaScript only `Infinity`: both
            // are not finite, which is all the caller asks.
            s.parse::<f64>().unwrap_or(f64::NAN)
        }
        // `[]` is 0 and `[x]` is `Number(String(x))`; anything longer is NaN.
        Value::Array(items) => match items.as_slice() {
            [] => 0.0,
            [one] if !one.is_array() && !one.is_object() => js_number(one),
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}

enum Rule {
    /// A string, at most this many UTF-16 code units (`None`: a UUID).
    Str(Option<usize>),
    Type,
    Properties,
    Duration,
}

fn check_field(
    field: &str,
    value: Option<&Value>,
    required: bool,
    rule: Rule,
) -> Option<Violation> {
    let value = match value {
        None | Some(Value::Null) => {
            return if required {
                violation(field, "required")
            } else {
                None
            }
        }
        Some(v) => v,
    };
    match rule {
        Rule::Str(max) => {
            let Some(s) = value.as_str() else {
                return violation(field, "string");
            };
            match max {
                Some(max) if js_len(s) > max => violation(field, "maxLength"),
                None if !is_wire_uuid(s) => violation(field, "uuid"),
                _ => None,
            }
        }
        Rule::Type => match value.as_str() {
            Some(t) if contract::EVENT_TYPES.contains(&t) => None,
            _ => violation(field, "enum"),
        },
        Rule::Properties => {
            if !value.is_object() {
                return violation(field, "object");
            }
            check_properties(value).and_then(|rule| violation(field, rule))
        }
        Rule::Duration => {
            let n = js_number(value);
            if !n.is_finite() {
                violation(field, "number")
            } else if n < contract::MIN_DURATION_MS as f64 {
                violation(field, "min")
            } else {
                None
            }
        }
    }
}

/// A UUID the server accepts as an envelope `id`: versions 1 to 8 with the
/// RFC 4122 variant, or the nil and max UUIDs, in either case.
pub fn is_wire_uuid(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if lower == "00000000-0000-0000-0000-000000000000"
        || lower == "ffffffff-ffff-ffff-ffff-ffffffffffff"
    {
        return true;
    }
    let b = lower.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
        && (b'1'..=b'8').contains(&b[14])
        && matches!(b[19], b'8' | b'9' | b'a' | b'b')
}

fn check_parsed(envelope: &Value) -> Option<Violation> {
    let Some(env) = envelope.as_object() else {
        return violation("", "object");
    };
    let get = |m: &Map<String, Value>, k: &str| m.get(k).filter(|v| !v.is_null()).cloned();
    let fields = [
        ("id", true, Rule::Str(None)),
        (
            "userId",
            true,
            Rule::Str(Some(contract::MAX_USER_ID_LENGTH)),
        ),
        (
            "sessionId",
            false,
            Rule::Str(Some(contract::MAX_SESSION_ID_LENGTH)),
        ),
        (
            "appVersion",
            false,
            Rule::Str(Some(contract::MAX_APP_VERSION_LENGTH)),
        ),
        (
            "timestamp",
            true,
            Rule::Str(Some(contract::MAX_TIMESTAMP_LENGTH)),
        ),
    ];
    for (field, required, rule) in fields {
        if let Some(v) = check_field(field, get(env, field).as_ref(), required, rule) {
            return Some(v);
        }
    }
    let Some(event) = get(env, "event") else {
        return violation("event", "required");
    };
    let Some(event) = event.as_object() else {
        return violation("event", "object");
    };
    let fields = [
        ("type", true, Rule::Type),
        ("name", false, Rule::Str(Some(contract::MAX_NAME_LENGTH))),
        ("properties", false, Rule::Properties),
        ("durationMs", false, Rule::Duration),
        (
            "parentEventId",
            false,
            Rule::Str(Some(contract::MAX_PARENT_EVENT_ID_LENGTH)),
        ),
    ];
    for (field, required, rule) in fields {
        let path = format!("event.{field}");
        if let Some(v) = check_field(&path, get(event, field).as_ref(), required, rule) {
            return Some(v);
        }
    }
    None
}

/// `checkEnvelopeJson`: the first rule a serialized envelope breaks, or
/// `None` when ingest will accept it.
pub fn check_envelope_json(json: &str) -> Option<Violation> {
    match serde_json::from_str::<Value>(json) {
        Ok(value) => check_parsed(&as_server(value)),
        Err(_) => violation("", "object"),
    }
}

/// `batchFit`: how many envelopes from the front of the queue fit one batch
/// request, given their serialized sizes. At least one when there is one, so
/// an envelope too large on its own is sent and refused alone.
pub fn batch_fit(sizes: &[usize], batch_size: usize) -> usize {
    let cap = sizes
        .len()
        .min(batch_size.clamp(1, contract::MAX_BATCH_EVENTS));
    // `{"events":[` and `]}` plus a comma between envelopes.
    let overhead = |count: usize| 13 + count.saturating_sub(1);
    let mut bytes = 0;
    for (n, size) in sizes.iter().take(cap).enumerate() {
        bytes += size;
        if n > 0 && bytes + overhead(n + 1) > contract::MAX_REQUEST_BYTES {
            return n;
        }
    }
    cap
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn trims_like_javascript() {
        assert_eq!(as_server(json!("\u{FEFF} a \u{3000}")), json!("a"));
        assert_eq!(as_server(json!("\u{85}a")), json!("\u{85}a"));
        assert_eq!(as_server(json!({ " k ": "  " })), json!({ " k ": null }));
    }

    #[test]
    fn number_coerces_like_javascript() {
        assert_eq!(js_number(&json!("12")), 12.0);
        assert_eq!(js_number(&json!("0x10")), 16.0);
        assert_eq!(js_number(&json!(true)), 1.0);
        assert_eq!(js_number(&json!([])), 0.0);
        assert_eq!(js_number(&json!(["7"])), 7.0);
        assert!(js_number(&json!("Infinity")).is_infinite());
        assert!(js_number(&json!("abc")).is_nan());
        assert!(js_number(&json!({})).is_nan());
        assert!(js_number(&json!([1, 2])).is_nan());
    }

    #[test]
    fn batch_fit_caps_count_and_bytes() {
        assert_eq!(batch_fit(&[], 20), 0);
        assert_eq!(batch_fit(&[10; 30], 20), 20);
        assert_eq!(batch_fit(&[10; 30], 0), 1);
        assert_eq!(batch_fit(&[10; 900], 1000), contract::MAX_BATCH_EVENTS);
        let big = contract::MAX_REQUEST_BYTES / 2;
        assert_eq!(batch_fit(&[big, big, 1], 20), 1);
        assert_eq!(batch_fit(&[contract::MAX_REQUEST_BYTES * 2], 20), 1);
    }

    #[test]
    fn uuid_rules() {
        assert!(is_wire_uuid("0190a1b2-c3d4-7e5f-8a6b-7c8d9e0f1a2b"));
        assert!(is_wire_uuid("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF"));
        assert!(!is_wire_uuid("0190a1b2-c3d4-9e5f-8a6b-7c8d9e0f1a2b"));
        assert!(!is_wire_uuid("0190a1b2c3d47e5f8a6b7c8d9e0f1a2b"));
    }
}

/// `wire/*.json`, generated from `@fissiongg/sdk`: Rust must
/// serialize and judge envelopes exactly as the SDK does.
#[cfg(test)]
mod fixtures {
    use serde_json::Value;

    use super::*;
    use crate::envelope::Envelope;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/wire/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn envelopes_round_trip_to_the_same_bytes() {
        let file = fixture("envelopes.json");
        let envelopes = file["envelopes"].as_array().unwrap();
        assert!(!envelopes.is_empty());
        for e in envelopes {
            let json = e["json"].as_str().unwrap();
            let envelope: Envelope = serde_json::from_str(json).unwrap();
            assert_eq!(
                serde_json::to_string(&envelope).unwrap(),
                json,
                "{}",
                e["label"]
            );
            assert_eq!(check_envelope_json(json), None, "{}", e["label"]);
        }
    }

    #[test]
    fn verdicts_equal_check_envelope() {
        let file = fixture("cases.json");
        let cases = file["cases"].as_array().unwrap();
        assert!(cases.len() > 40);
        for case in cases {
            let json = serde_json::to_string(&case["envelope"]).unwrap();
            let got = check_envelope_json(&json).map(|v| (v.field, v.rule.to_owned()));
            let want = case["verdict"].as_object().map(|v| {
                (
                    v["field"].as_str().unwrap().to_owned(),
                    v["rule"].as_str().unwrap().to_owned(),
                )
            });
            assert_eq!(got, want, "{}", case["label"]);
        }
    }
}
