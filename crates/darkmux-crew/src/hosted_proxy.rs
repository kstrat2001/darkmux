//! Which hosted calls skip the environment's proxy, and what a failed one says about it. Why: #3963.

/// A proxy reads a plain-http request whole; over https it sees only `CONNECT`.
pub(crate) fn sends_key_in_clear(url: &str, has_auth_header: bool) -> bool {
    let https = url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    !https && (has_auth_header || split_userinfo(url).is_some())
}

pub(crate) fn noproxy_line(key_in_clear: bool) -> &'static str {
    if key_in_clear { "noproxy = \"*\"\n" } else { "" }
}

/// `url` without its userinfo, which curl sends as a credential.
pub(crate) fn shown_url(url: &str) -> String {
    split_userinfo(url).map_or_else(|| url.to_string(), |(scheme, rest)| format!("{scheme}://{rest}"))
}

/// Empty unless the call never connected and a proxy variable is set. Names the variable, never its value.
pub(crate) fn skipped_note(key_in_clear: bool, exit: i32, stderr: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    if !key_in_clear || !never_connected(exit, stderr) {
        return String::new();
    }
    proxy_variable(env).map_or_else(String::new, |var| {
        format!(
            " `{var}` is set, but darkmux sends no key over plain http through a proxy, which could read it. An \
             `https://` URL uses the proxy (`https_proxy` or `ALL_PROXY`)."
        )
    })
}

/// The scheme and what follows the userinfo, or `None` with no userinfo.
fn split_userinfo(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let at = authority.rfind('@')?;
    Some((scheme, &rest[at + 1..]))
}

/// curl exits 28 for a timeout at any stage; only its message says which.
fn never_connected(exit: i32, stderr: &str) -> bool {
    match exit {
        6 | 7 => true,
        28 => ["Connection timed out", "Resolving timed out", "Failed to connect"].iter().any(|m| stderr.contains(m)),
        _ => false,
    }
}

/// The ones curl reads for plain http: it ignores `HTTP_PROXY`, and an empty one is unset.
fn proxy_variable(env: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    ["http_proxy", "all_proxy", "ALL_PROXY"].into_iter().find(|&v| env(v).is_some_and(|x| !x.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFUSED: &str = "curl: (7) Failed to connect to 127.0.0.1 port 9";

    fn note(key_in_clear: bool, exit: i32, stderr: &str) -> String {
        skipped_note(key_in_clear, exit, stderr, &|name| {
            (name == "http_proxy").then(|| "http://proxyuser:proxypass@proxy.invalid:3128".to_string())
        })
    }

    #[test]
    fn only_a_credential_over_plain_http_is_in_clear() {
        for (url, header, clear) in [
            ("http://h/v1", true, true),
            ("HTTP://h/v1", true, true),
            ("http://h/v1", false, false),
            ("https://h/v1", true, false),
            ("HTTPS://h/v1", true, false),
            ("http://user:pass@h/v1", false, true),
            ("https://user:pass@h/v1", false, false),
            ("http://h/models@latest/v1", false, false),
        ] {
            assert_eq!(sends_key_in_clear(url, header), clear, "{url} header={header}");
        }
    }

    #[test]
    fn a_shown_url_loses_only_its_userinfo() {
        assert_eq!(shown_url("http://user:pass@h:1/v1?a=b"), "http://h:1/v1?a=b");
        assert_eq!(shown_url("http://h/models@latest/v1"), "http://h/models@latest/v1");
    }

    #[test]
    fn the_variable_is_the_one_curl_reads() {
        for (vars, want) in [
            (&[("no_proxy", "x")][..], None),
            (&[("http_proxy", "p"), ("ALL_PROXY", "p")][..], Some("http_proxy")),
            (&[("http_proxy", ""), ("ALL_PROXY", "p")][..], Some("ALL_PROXY")),
            (&[("HTTP_PROXY", "p"), ("https_proxy", "p")][..], None),
        ] {
            let got = proxy_variable(&|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string()));
            assert_eq!(got, want, "{vars:?}");
        }
    }

    #[test]
    fn the_note_names_the_variable_and_never_its_value() {
        let text = note(true, 7, REFUSED);
        for part in ["`http_proxy` is set", "no key over plain http", "`https://`"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("proxypass") && !text.contains("proxyuser"), "{text}");
        assert_eq!(note(false, 7, REFUSED), "", "a request that kept the proxy");
    }

    #[test]
    fn only_a_call_that_never_connected_gets_the_note() {
        for (exit, stderr, noted) in [
            (6, "curl: (6) Could not resolve host: h", true),
            (7, REFUSED, true),
            (28, "curl: (28) Connection timed out after 2003 milliseconds", true),
            (28, "curl: (28) Resolving timed out after 2003 milliseconds", true),
            (28, "curl: (28) Operation timed out after 2000 milliseconds with 0 bytes received", false),
            (52, "curl: (52) Empty reply from server", false),
        ] {
            assert_eq!(!note(true, exit, stderr).is_empty(), noted, "{stderr}");
        }
    }
}
