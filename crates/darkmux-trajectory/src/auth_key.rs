//! The credential in a call's auth header, taken out of any text the call returns: an endpoint can echo the
//! request it refused. Shared by the host's curl path and the runtime. Why: #3791.

/// Below this a value can be part of an ordinary word, and replacing it would mangle the message.
const SHORTEST_REDACTED: usize = 8;

const REDACTED: &str = "[redacted key]";

/// No `Debug` or `Display`: it holds a live secret.
pub struct AuthKey {
    spellings: Vec<String>,
}

impl AuthKey {
    pub fn of_header(value: Option<&str>) -> Self {
        let value = value.unwrap_or_default().trim();
        let key = match value.split_once(char::is_whitespace) {
            Some((scheme, key)) if scheme.eq_ignore_ascii_case("bearer") => key.trim(),
            _ => value,
        };
        if key.len() < SHORTEST_REDACTED {
            return Self { spellings: Vec::new() };
        }
        let escaped = serde_json::Value::from(key).to_string();
        let escaped = escaped[1..escaped.len() - 1].to_string();
        // Some servers also escape `/` in JSON.
        let mut spellings = vec![escaped.replace('/', "\\/"), escaped, key.to_string()];
        spellings.dedup();
        Self { spellings }
    }

    /// `None` when `text` does not hold the key, so a caller keeps its own typed error.
    pub fn redact(&self, text: &str) -> Option<String> {
        let held = self.spellings.iter().any(|s| text.contains(s.as_str()));
        held.then(|| self.spellings.iter().fold(text.to_string(), |t, s| t.replace(s.as_str(), REDACTED)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "made-up/key+1234567890";

    fn redact(header: &str, text: &str) -> Option<String> {
        AuthKey::of_header(Some(header)).redact(text)
    }

    #[test]
    fn the_key_is_replaced_wherever_it_appears_with_or_without_its_scheme() {
        for header in [KEY.to_string(), format!("Bearer {KEY}"), format!("bearer  {KEY}\n")] {
            assert_eq!(
                redact(&header, &format!("x-api-key: {KEY}\nfolded\n  {KEY}, again")).as_deref(),
                Some("x-api-key: [redacted key]\nfolded\n  [redacted key], again"),
            );
        }
    }

    #[test]
    fn the_key_as_json_escapes_it_is_replaced_too() {
        assert_eq!(redact(KEY, r#"{"m":"made-up\/key+1234567890"}"#).as_deref(), Some(r#"{"m":"[redacted key]"}"#));
        assert_eq!(redact("quo\"ted-key", r#"{"m":"quo\"ted-key"}"#).as_deref(), Some(r#"{"m":"[redacted key]"}"#));
    }

    #[test]
    fn text_without_the_key_is_left_to_its_caller() {
        assert_eq!(redact(KEY, "HTTP 401: bad key"), None);
    }

    #[test]
    fn an_absent_empty_or_short_key_never_touches_the_message() {
        let text = "an error: the model a returned no bearer reply";
        assert_eq!(AuthKey::of_header(None).redact(text), None);
        for header in ["", "   ", "Bearer ", "Bearer", "a", "Bearer e", "returne"] {
            assert_eq!(redact(header, text), None, "{header:?}");
        }
        assert_eq!(redact("returned", text).as_deref(), Some("an error: the model a [redacted key] no bearer reply"));
    }
}
