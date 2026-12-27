//! The credential in a call's auth header, taken out of any text the call returns: an endpoint can echo the
//! request it refused. Shared by the host's curl path and the runtime. Why: #3791.

use crate::url_authority::{percent_decoded, secret_pairs, UrlAuthority};

/// Below this a value can be part of an ordinary word, and replacing it would mangle the message.
const SHORTEST_REDACTED: usize = 8;

const REDACTED: &str = "[redacted key]";

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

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

    /// Also the credentials in `url` itself, as spelled, decoded, and as the transport turns `user:password`
    /// into `Authorization: Basic`. Why: #3726.
    pub fn and_url(mut self, url: &str) -> Self {
        let userinfo = UrlAuthority::parse(url).and_then(|a| a.userinfo).unwrap_or_default();
        let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let pair = format!("{user}:{password}");
        // curl decodes the pair before it encodes it, ureq does not.
        let mut held = vec![base64(&pair), base64(&percent_decoded(&pair)), password.to_string(), percent_decoded(password)];
        for (name, value) in secret_pairs(url) {
            held.extend([format!("{name}={value}"), value.to_string(), percent_decoded(value)]);
        }
        self.spellings.extend(held.into_iter().filter(|s| s.len() >= SHORTEST_REDACTED));
        self
    }

    /// `None` when `text` does not hold the key, so a caller keeps its own typed error.
    pub fn redact(&self, text: &str) -> Option<String> {
        let held = self.spellings.iter().any(|s| text.contains(s.as_str()));
        held.then(|| self.spellings.iter().fold(text.to_string(), |t, s| t.replace(s.as_str(), REDACTED)))
    }
}

fn base64(text: &str) -> String {
    let encode = |three: &[u8]| {
        let bits = three.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - three.len()));
        let sextet = |at: usize| if at > three.len() { '=' } else { BASE64[(bits >> (18 - 6 * at)) as usize & 63] as char };
        [sextet(0), sextet(1), sextet(2), sextet(3)]
    };
    text.as_bytes().chunks(3).flat_map(encode).collect()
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

    /// Why: #3726.
    #[test]
    fn the_credentials_of_the_url_are_replaced_in_every_form_a_reply_can_hold() {
        let key = AuthKey::of_header(None).and_url("http://kain:s3cret%21pass@h/v1?room=long-room-name&access_token=to%2Dken-1&sig=ab");
        for (said, shown) in [
            ("GET /v1?room=long-room-name&access_token=to%2Dken-1", "GET /v1?room=long-room-name&[redacted key]"),
            ("bad to-ken-1", "bad [redacted key]"),
            ("Basic a2FpbjpzM2NyZXQlMjFwYXNz", "Basic [redacted key]"),
            ("Basic a2FpbjpzM2NyZXQhcGFzcw==", "Basic [redacted key]"),
            ("s3cret!pass or s3cret%21pass", "[redacted key] or [redacted key]"),
        ] {
            assert_eq!(key.redact(said).as_deref(), Some(shown));
        }
        assert_eq!(key.redact("long-room-name of kain is ab"), None);
        assert_eq!(AuthKey::of_header(None).and_url("http://h:1/v1").redact("Basic Og== http://h:1/v1"), None);
        let encoded = ["f", "fo", "foo", "foob"].map(base64);
        assert_eq!(encoded, ["Zg==", "Zm8=", "Zm9v", "Zm9vYg=="], "RFC 4648, section 10");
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
