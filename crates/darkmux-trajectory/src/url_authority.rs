//! The one URL authority parser every redactor splits through, so they cannot disagree. Fail-closed:
//! userinfo ends at the last `@`, except for an empty authority. Shared by the host and the runtime.
//! Why: #3074, #3726.

/// A URL split at `://` and at the last `@` (none for an empty authority).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrlAuthority<'a> {
    /// What precedes `://`.
    pub scheme: &'a str,
    /// Everything between `://` and the last `@`, or `None` with no `@`.
    pub userinfo: Option<&'a str>,
    /// Everything after the boundary: `host:port/path?query#fragment`.
    pub host_and_tail: &'a str,
}

impl<'a> UrlAuthority<'a> {
    /// `None` when `url` has no `scheme://`.
    pub fn parse(url: &'a str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        // An empty authority (`scheme:///path`, a unix socket) has nothing
        // to hold userinfo: an `@` after it is path or query.
        let (userinfo, host_and_tail) = match rest.rsplit_once('@') {
            Some((u, h)) if !rest.starts_with('/') => (Some(u), h),
            _ => (None, rest),
        };
        Some(Self { scheme, userinfo, host_and_tail })
    }

    /// `host:port`, ending at the first `/`, `?` or `#` of the tail. Empty
    /// for a unix-socket URL (`redis+unix:///tmp/x.sock`).
    pub fn hostport(&self) -> &'a str {
        let end = self.host_and_tail.find(['/', '?', '#']).unwrap_or(self.host_and_tail.len());
        &self.host_and_tail[..end]
    }

    /// The URL's `?query` (without the `?`, up to any `#`), when it has one.
    pub fn query(&self) -> Option<&'a str> {
        let (_, after) = self.host_and_tail.split_once('?')?;
        Some(after.split('#').next().unwrap_or(after))
    }
}

/// What a withheld credential reads. Plain ASCII that no JSON, URL or HTML encoder changes, so a printed
/// value is known again when it comes back. Why: #3726.
pub const REDACTED: &str = "redacted-by-darkmux";

/// A query name with one of these as a whole word names a credential: `X-Api-Key` does, `keyboard` does not.
const SECRET_WORDS: [&str; 37] = [
    "token", "accesstoken", "apitoken", "authtoken", "idtoken", "refreshtoken", "sessiontoken", "secret", "secrets", "clientsecret",
    "pass", "passwd", "password", "passphrase", "passcode", "pwd", "key", "apikey", "accesskey", "authkey", "privatekey",
    "secretkey", "sig", "signature", "auth", "oauth", "authorization", "cred", "creds", "credential", "credentials", "jwt",
    "session", "sessionid", "bearer", "cookie", "otp",
];

/// Too short or too common to look for beside another word.
const SECRET_NAMES: [&str; 4] = ["code", "sas", "pw", "sid"];

/// What an ssh clone URL always holds, on every host.
const PUBLIC_USER: &str = "git@";

/// `%41` as `A`, until nothing changes: a value may be encoded twice.
pub(crate) fn percent_decoded(text: &str) -> String {
    let mut text = text.to_string();
    while let Some(next) = decode_once(&text) {
        text = next;
    }
    text
}

/// `None` when `text` holds no `%XX`. Each pass is shorter, so decoding to the end terminates.
fn decode_once(text: &str) -> Option<String> {
    let out = decoded_bytes(text);
    (out.len() < text.len()).then(|| String::from_utf8_lossy(&out).into_owned())
}

/// Each `%XX` decoded once; a `%` that starts none stays.
pub(crate) fn decoded_bytes(text: &str) -> Vec<u8> {
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
    let (bytes, mut out, mut at) = (text.as_bytes(), Vec::new(), 0);
    while at < bytes.len() {
        match (bytes[at], hex(bytes.get(at + 1)), hex(bytes.get(at + 2))) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            (byte, ..) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    out
}

fn names_a_secret(key: &str) -> bool {
    let name = percent_decoded(key);
    let mut parts = name.split(|c: char| !c.is_alphabetic());
    let is_secret = |word: &str| SECRET_WORDS.contains(&word.to_lowercase().as_str());
    parts.any(|part| is_secret(part) || cased_words(part).iter().any(|word| is_secret(word)))
        || SECRET_NAMES.contains(&name.to_lowercase().trim_matches(|c: char| !c.is_alphabetic()))
}

/// `AWSAccessKey` as `AWS`, `Access`, `Key`.
fn cased_words(part: &str) -> Vec<String> {
    let chars: Vec<char> = part.chars().collect();
    let mut words = vec![String::new()];
    for (at, c) in chars.iter().enumerate() {
        let after_lower = at > 0 && chars[at - 1].is_lowercase();
        let before_lower = chars.get(at + 1).is_some_and(|next| next.is_lowercase());
        if c.is_uppercase() && (after_lower || before_lower) {
            words.push(String::new());
        }
        words.last_mut().expect("never empty").push(*c);
    }
    words
}

/// Whether `text` holds the placeholder, percent-encoded or in another case included.
pub fn holds_redacted(text: &str) -> bool {
    percent_decoded(text).to_ascii_lowercase().contains(REDACTED)
}

/// Every `name=value` of `url`'s query whose name says it is a credential.
pub(crate) fn secret_pairs(url: &str) -> impl Iterator<Item = (&str, &str)> {
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let named = |pair| str::split_once(pair, '=').filter(|(name, _)| names_a_secret(name));
    query.split(['&', '#']).filter_map(named)
}

/// `text` with the value of every credential in a query or fragment withheld, up to the next `&`: a `?`, `;`
/// or `#` inside one may be part of it.
pub fn redact_query(text: &str) -> String {
    text.split('&').map(redact_pairs).collect::<Vec<_>>().join("&")
}

fn redact_pairs(between_ampersands: &str) -> String {
    let mut at = 0;
    while at <= between_ampersands.len() {
        let rest = &between_ampersands[at..];
        let end = rest.find(['?', ';', '#']).unwrap_or(rest.len());
        if let Some((key, _)) = rest[..end].split_once('=').filter(|(key, _)| names_a_secret(key)) {
            return format!("{}{key}={REDACTED}", &between_ampersands[..at]);
        }
        at += end + 1;
    }
    between_ampersands.to_string()
}

/// A value known to be a URL or an address, as a view, a status or an error may print it. The whole userinfo
/// goes (in `https://token@host` the name is the secret), except the public `git`. Why: #3726.
pub fn redact_url(url: &str) -> String {
    let (scheme, userinfo, rest) = match UrlAuthority::parse(url) {
        Some(a) => (format!("{}://", a.scheme), a.userinfo, a.host_and_tail),
        None => match url.rsplit_once('@') {
            Some((userinfo, rest)) => (String::new(), Some(userinfo), rest),
            None => (String::new(), None, url),
        },
    };
    let shown = match userinfo {
        None => String::new(),
        Some(user) if PUBLIC_USER.strip_suffix('@') == Some(user) => PUBLIC_USER.to_string(),
        Some(_) => format!("{REDACTED}@"),
    };
    format!("{scheme}{shown}{}", redact_query(rest))
}

/// Free text (an error, a note) with every URL in it as [`redact_url`] prints it. Why: #3726.
pub fn redact_urls_in(text: &str) -> String {
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '`' | '<' | '>');
    text.split_inclusive(ends)
        .map(|piece| {
            let word = piece.trim_end_matches(ends);
            let after = &piece[word.len()..];
            if word.contains("://") { format!("{}{after}", redact_url(word)) } else { piece.to_string() }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3726.
    #[test]
    fn a_printed_url_keeps_its_address_and_loses_its_credentials() {
        const R: &str = REDACTED;
        for (url, shown) in [
            ("http://127.0.0.1:8790/events", "http://127.0.0.1:8790/events".to_string()),
            ("https://h/v1?api-version=2024-10-21&room=5", "https://h/v1?api-version=2024-10-21&room=5".into()),
            ("http://h:1/e?room=5&token=s3cret&x=1", format!("http://h:1/e?room=5&token={R}&x=1")),
            ("http://kain:s3cret@10.0.0.2:1234/v1", format!("http://{R}@10.0.0.2:1234/v1")),
            ("http://kain:s3/cret@10.0.0.2:1234/v1", format!("http://{R}@10.0.0.2:1234/v1")),
            ("https://s3cret@h/x?auth=s3cret", format!("https://{R}@h/x?auth={R}")),
            ("kain:s3cret@10.0.0.2:1234", format!("{R}@10.0.0.2:1234")),
            ("s3cret@10.0.0.2:1234", format!("{R}@10.0.0.2:1234")),
            ("git@github.com:o/r.git", "git@github.com:o/r.git".into()),
            ("ssh://git@github.com/o/r.git", "ssh://git@github.com/o/r.git".into()),
            ("file:///Users/k@in/out", "file:///Users/k@in/out".into()),
        ] {
            assert_eq!(redact_url(url), shown);
        }
    }

    #[test]
    fn a_query_name_that_holds_a_secret_word_hides_its_value() {
        for name in ["private_token", "access_token", "api-key", "X-Api-Key", "x_goog_signature", "client_secret", "passwd",
            "PassWord", "code", "sas", "pw", "sid", "sig", "%74oken", "%2574oken", "api%5Fkey", "to%6Ben", "auth[token]",
            "apikey", "APIKEY", "APIKey", "accessToken", "accesstoken", "AWSAccessKeyId", "X-Amz-Credential", "session", "sessionid", "auth",
            "key2", "user.password", "ToKeN", "userTOKEN", "SASToken", "apitoken"] {
            let shown = redact_url(&format!("http://h/e?a=1&{name}=s3cret"));
            assert_eq!(shown, format!("http://h/e?a=1&{name}={REDACTED}"));
        }
        for name in ["room", "api-version", "encoding", "page", "100%", "signal", "design", "author", "keyboard", "passage", "monkey",
            "max_tokens", "error_code", ""] {
            let url = format!("http://h/e?{name}=5");
            assert_eq!(redact_url(&url), url);
        }
    }

    #[test]
    fn a_value_is_hidden_to_the_next_ampersand_whatever_it_holds() {
        for (tail, shown) in [
            ("token=s3?s3cret", format!("token={REDACTED}")),
            ("token=s3;s3cret=1", format!("token={REDACTED}")),
            ("token=s3#s3cret&room=5", format!("token={REDACTED}&room=5")),
            ("room=5;token=s3cret", format!("room=5;token={REDACTED}")),
            ("room=5?token=s3cret", format!("room=5?token={REDACTED}")),
            ("room=5#access_token=s3cret", format!("room=5#access_token={REDACTED}")),
            ("token=s3=s3cret==", format!("token={REDACTED}")),
        ] {
            assert_eq!(redact_url(&format!("http://h/e?{tail}")), format!("http://h/e?{shown}"));
        }
    }

    #[test]
    fn every_url_in_a_text_is_redacted_and_nothing_else_is() {
        let text = "GET \"http://kain:s3cret@h:1/v1\" failed:\n  `https://h/e?key=s3cret` token=5 a@b {x}\n";
        let shown = format!("GET \"http://{REDACTED}@h:1/v1\" failed:\n  `https://h/e?key={REDACTED}` token=5 a@b {{x}}\n");
        assert_eq!(redact_urls_in(text), shown);
        assert_eq!(redact_urls_in(""), "");
    }

    /// Why: #3726.
    #[test]
    fn the_placeholder_is_known_again_after_any_encoder() {
        assert_eq!(serde_json::to_string(REDACTED).unwrap(), format!("\"{REDACTED}\""));
        let encoded = |s: &str| s.bytes().map(|b| format!("%{b:02x}")).collect::<String>();
        for held in [format!("Bearer {REDACTED}"), encoded(REDACTED), encoded(&encoded(REDACTED)), REDACTED.to_uppercase()] {
            assert!(holds_redacted(&held), "{held}");
        }
        for free in ["", "redacted", "100%", "%zz%4", "http://h/%C3%A9"] {
            assert!(!holds_redacted(free), "{free}");
        }
    }

    #[test]
    fn splits_at_the_last_at_whatever_the_password_holds() {
        for pw in ["p#ss", "p/ss", "p?ss", "a#b/c?d", "p@ss"] {
            let url = format!("redis://kain:{pw}@real.host:6379/0");
            let a = UrlAuthority::parse(&url).unwrap();
            assert_eq!(a.userinfo, Some(format!("kain:{pw}").as_str()), "{pw}");
            assert_eq!(a.hostport(), "real.host:6379", "{pw}");
        }
    }

    #[test]
    fn no_userinfo_and_unix_socket_shapes() {
        let a = UrlAuthority::parse("redis://h:6379/2").unwrap();
        assert_eq!((a.userinfo, a.hostport()), (None, "h:6379"));
        let u = UrlAuthority::parse("redis+unix:///tmp/x.sock?pass=s3&db=1#f").unwrap();
        assert_eq!((u.scheme, u.hostport(), u.query()), ("redis+unix", "", Some("pass=s3&db=1")));
        assert_eq!(UrlAuthority::parse("garbage"), None);
    }

    /// Why: #3074.
    #[test]
    fn an_at_in_a_unix_socket_query_is_not_a_userinfo_boundary() {
        for url in ["redis+unix:///tmp/x.sock?password=p@ss", "redis+unix:///tmp/x.sock?pass=a:b@c&db=1"] {
            let a = UrlAuthority::parse(url).unwrap();
            assert_eq!(a.userinfo, None, "{url}");
            assert_eq!(a.hostport(), "", "{url}");
            assert_eq!(a.host_and_tail, &url["redis+unix://".len()..], "{url}");
        }
        let a = UrlAuthority::parse("redis+unix://:s3cret@/tmp/x.sock").unwrap();
        assert_eq!((a.userinfo, a.host_and_tail), (Some(":s3cret"), "/tmp/x.sock"));
    }
}
