//! Only the outer event and its immediate payload can establish a safe skip.
//! Keep JSON structure for serde, but validate long strings in small pieces.
use serde::Deserialize;
use serde_json::value::RawValue;

const FRAGMENT: usize = 4096;
// Even fully escaped keys and tags used below fit in this many bytes.
const TAG_LIMIT: usize = 128;

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: String,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Default)]
pub(crate) struct Projection {
    json: Vec<u8>,
    string: Vec<u8>,
    escape: u8,
    long: bool,
    invalid: bool,
}

impl Projection {
    pub(crate) fn push(&mut self, bytes: &[u8], limit: usize) {
        if self.invalid {
            return;
        }
        for &byte in bytes {
            if self.json.len() >= limit {
                self.invalid = true;
                return;
            }
            if self.string.is_empty() {
                if byte == b'"' {
                    self.string.push(byte);
                } else if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
                    if self.json.last() != Some(&b' ') {
                        self.json.push(b' ');
                    }
                } else {
                    self.json.push(byte);
                }
                continue;
            }
            if self.escape == 0 && byte == b'"' {
                self.string.push(byte);
                let token = if self.long || self.string.len() > TAG_LIMIT {
                    if !valid_string(&self.string) {
                        self.invalid = true;
                        return;
                    }
                    b"\"\"".as_slice()
                } else {
                    &self.string
                };
                if token.len() > limit - self.json.len() {
                    self.invalid = true;
                    return;
                }
                self.json.extend_from_slice(token);
                self.string.clear();
                self.long = false;
                continue;
            }
            // Split only before a new UTF-8 character and outside escapes.
            // A complete JSON unicode escape occupies six ASCII bytes.
            if self.string.len() >= FRAGMENT && self.escape == 0 && byte & 0xc0 != 0x80 {
                self.string.push(b'"');
                if !valid_string(&self.string) {
                    self.invalid = true;
                    return;
                }
                self.string.truncate(1);
                self.long = true;
            }
            // Invalid continuations cannot hold an unfinished fragment open.
            if self.string.len() > FRAGMENT + 6 {
                self.invalid = true;
                return;
            }
            self.escape = match (self.escape, byte) {
                (0, b'\\') => 1,
                (1, b'u') => 4,
                (0, _) => 0,
                (n, _) => n - 1,
            };
            self.string.push(byte);
        }
    }

    pub(crate) fn irrelevant(&self) -> bool {
        if self.invalid || !self.string.is_empty() {
            return false;
        }
        let Ok(text) = std::str::from_utf8(&self.json) else {
            return false;
        };
        if !text.trim_start().starts_with('{') {
            return false;
        }
        let Ok(row) = serde_json::from_str::<Envelope>(text) else {
            return false;
        };
        let payload = match row.payload {
            None => None,
            Some(raw) if raw.get().starts_with('{') => {
                let Ok(payload) = serde_json::from_str::<Payload>(raw.get()) else {
                    return false;
                };
                payload.kind
            }
            Some(_) => return false,
        };
        match (row.kind.as_str(), payload.as_deref()) {
            (
                _,
                Some(
                    "token_count"
                    | "token_usage_record"
                    | "thread_settings_applied"
                    | "turn_context"
                    | "session_meta",
                ),
            ) => false,
            ("compacted" | "response_item", _) | ("event_msg", Some("item_completed")) => true,
            _ => false,
        }
    }
}

fn valid_string(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .is_ok_and(|text| serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_bound_strings_and_reject_invalid_or_ambiguous_input() {
        for (part, expected) in [
            (br#"\\"#.as_slice(), true),
            (br#"\""#, true),
            (br#"\u4e2d"#, true),
            ("中文".as_bytes(), true),
            (&[0x80], false),
            (br#"\q"#, false),
        ] {
            let mut p = Projection::default();
            p.push(br#"{"type":"response_item","text":""#, 128);
            for _ in 0..10_000 {
                p.push(part, 128);
            }
            p.push(br#""}"#, 128);
            assert!(p.string.len() <= FRAGMENT + 8 && p.json.len() <= 128);
            assert_eq!(p.irrelevant(), expected, "{part:?}");
        }
        let mut p = Projection::default();
        p.push(br#"{"type":"compacted","items":["#, 128);
        p.push(&b"0,".repeat(1000), 128);
        p.push(b"0]}", 128);
        assert!(!p.irrelevant() && p.json.len() <= 128);
    }
}
