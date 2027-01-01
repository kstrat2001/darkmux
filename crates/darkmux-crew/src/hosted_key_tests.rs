//! A hosted call's API key never reaches the text of a failed call. Loopback servers and a made-up key only.
//! Why: #3791.

use super::*;
use std::io::Write;

const KEY: &str = "made-up-key-1234567890-1234567890-1234567890";

/// The whole request: closing on unread bytes would reset the connection under the reply.
pub(super) fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut got = Vec::new();
    let mut buf = [0u8; 8192];
    while let Ok(n @ 1..) = std::io::Read::read(stream, &mut buf) {
        got.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&got).into_owned();
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok());
        if body.len() >= length.unwrap_or(0usize) {
            break;
        }
    }
    String::from_utf8_lossy(&got).into_owned()
}

/// Answers every request with what `reply` makes of the request it read.
fn serve(reply: impl Fn(&str) -> String + Send + 'static) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let request = read_request(&mut stream);
            let _ = stream.write_all(reply(&request).as_bytes());
        }
    });
    format!("http://{addr}/v1/chat/completions")
}

pub(super) fn answer(status: u16, body: &str) -> String {
    format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

fn call(url: &str, header: &str, value: &str) -> anyhow::Error {
    let body = serde_json::json!({"model": "m", "messages": []});
    remote_chat_completion(url, &[(header.to_string(), value.to_string())], &body, 10, None).unwrap_err()
}

/// The header line carrying the key, as the server received it.
fn received(request: &str) -> String {
    request.lines().find(|l| l.contains(KEY)).expect("the request carries the key").to_string()
}

#[test]
fn an_endpoint_that_echoes_the_key_never_puts_it_in_the_error() {
    for (header, value) in [("api-key", KEY.to_string()), ("Authorization", format!("Bearer {KEY}"))] {
        for status in [200u16, 400, 401, 500] {
            let url = serve(move |r| {
                let doc = serde_json::json!({"error": {"message": format!("refused {}", received(r)), "code": 400}});
                answer(status, &doc.to_string())
            });
            let err = call(&url, header, &value);
            let text = format!("{err:#}");
            assert!(!text.contains(KEY) && !format!("{err:?}").contains(KEY), "{header} {status}: {text}");
            assert!(text.contains("refused") && text.contains("[redacted key]"), "{header} {status}: {text}");
        }
    }
}

/// Why: #3726.
#[test]
fn an_endpoint_that_echoes_the_request_never_puts_the_urls_credentials_in_the_error() {
    for status in [200u16, 401] {
        let url = serve(move |r| {
            let of_url = |l: &&str| l.starts_with("POST") || l.to_ascii_lowercase().starts_with("authorization");
            let said: Vec<&str> = r.lines().filter(of_url).collect();
            answer(status, &serde_json::json!({"error": {"message": said.join(" "), "code": 400}}).to_string())
        });
        let url = format!("{}?a=1&access_token={KEY}", url.replace("http://", "http://kain:s3cret%21pass@"));
        let text = format!("{:#}", call(&url, "X-Other", "x"));
        assert!(text.contains("?a=1&[redacted key]") && text.contains("Basic [redacted key]"), "{status}: {text}");
    }
}

/// `server` as an endpoint whose URL holds a user name and password, with this `auth`. Why: #3793.
fn endpoint_with_url_credentials(server: &str, auth: serde_json::Value) -> darkmux_types::ModelEndpoint {
    let url = server.replace("http://", "http://kain:s3cret%21pass@").replace("/chat/completions", "");
    serde_json::from_value(serde_json::json!({"url": url, "auth": auth})).unwrap()
}

const URL_BASIC: &str = "Basic a2FpbjpzM2NyZXQhcGFzcw==";

/// As curl 8.7.1 answers the same URL beside each `auth`: `Authorization` is sent once, `api-key` beside it. Why: #3793.
#[test]
#[serial_test::serial]
fn a_urls_credentials_are_sent_as_basic_and_keep_their_place_behind_the_auth_key() {
    darkmux_types::run_in_own_process!();
    let _state = darkmux_types::test_isolation::IsolatedState::new();
    unsafe { std::env::set_var("DARKMUX_TEST_3793_KEY", KEY) };
    let keyed = |kind: &str| serde_json::json!({"type": kind, "key_env": "DARKMUX_TEST_3793_KEY"});
    let (bearer, api_key) = (format!("Authorization: Bearer {KEY}"), format!("api-key: {KEY}"));
    let basic = format!("Authorization: {URL_BASIC}");
    for (auth, sent) in [
        (serde_json::Value::Null, vec![basic.as_str()]),
        (keyed("bearer"), vec![bearer.as_str()]),
        (keyed("api-key"), vec![api_key.as_str(), basic.as_str()]),
    ] {
        let (tx, rx) = std::sync::mpsc::channel();
        let url = serve(move |r| {
            let named = |l: &&str| l.starts_with("Authorization") || l.starts_with("api-key") || l.starts_with("Host");
            tx.send(r.lines().filter(named).map(str::to_string).collect::<Vec<_>>()).unwrap();
            answer(401, &serde_json::json!({"error": {"message": r.replace("\r\n", " "), "code": 401}}).to_string())
        });
        let ep = endpoint_with_url_credentials(&url, auth);
        let (to, headers) = (ep.chat_url().unwrap(), remote_auth_headers(&ep).unwrap());
        assert_eq!(to, url, "the URL itself holds no credential");
        let err = remote_chat_completion(&to, &headers, &serde_json::json!({"model": "m"}), 10, None).unwrap_err();
        let host = format!("Host: {}", origin(&url).trim_start_matches("http://"));
        let want: Vec<&str> = [host.as_str()].into_iter().chain(sent).collect();
        assert_eq!(rx.recv().unwrap(), want);
        let text = format!("{err:#} {err:?}");
        assert!(text.contains("[redacted key]"), "{text}");
        for secret in [KEY, "s3cret", "a2FpbjpzM2"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
    }
}

/// The program's arguments are in `ps`; its stdin is not. Why: #3793.
#[test]
fn a_urls_credentials_reach_the_runtime_only_over_stdin() {
    let mut registry: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
        "profiles": {"p": {"models": [{"id": "m", "endpoint": "proxy"}]}},
        "endpoints": {"proxy": {"url": "http://kain:s3cret%21pass@127.0.0.1:8080/v1"}},
        "internal": {"utility": {"id": "u", "n_ctx": 16384, "endpoint": "proxy"}},
    }))
    .unwrap();
    registry.materialize_endpoints();
    let profile = registry.profiles["p"].clone();
    let model = profile.models[0].clone();
    let brain = crate::target::target_for("p".into(), profile, model).unwrap();
    let utility = crate::target::utility_target_in(&registry).unwrap().unwrap();
    for kind in [darkmux_sandbox::BackendKind::Docker, darkmux_sandbox::BackendKind::Seatbelt] {
        let (chat_url, _) = agentic_brain_flags(Some(&brain), kind);
        let host = if kind.on_host() { "127.0.0.1" } else { "host.docker.internal" };
        let want = format!("http://{host}:8080/v1/chat/completions");
        assert_eq!((chat_url.as_deref(), url_for(&utility.chat_url, kind)), (Some(want.as_str()), want.clone()));
    }
    let brain = remote_auth_headers(&brain.endpoint).unwrap();
    let compactor = remote_auth_headers(&utility.endpoint).unwrap();
    let both = [("api-key".to_string(), "k".to_string()), brain[0].clone()];
    let blob: serde_json::Value = serde_json::from_str(&auth_headers_stdin_body(&both, &compactor)).unwrap();
    let basic = serde_json::json!({"header": "Authorization", "value": URL_BASIC});
    assert_eq!(blob, serde_json::json!({"header": "api-key", "value": "k", "also": basic, "compactor": basic}));
}

/// The body quote is cut at 200 characters: a cut key must not leave its first half behind.
#[test]
fn a_key_the_quote_cuts_in_half_is_redacted_whole() {
    let url = serve(|r| {
        assert!(r.contains(KEY));
        answer(502, &format!("{}{KEY} tail", "x".repeat(180)))
    });
    for (url, key) in [(url.clone(), KEY), (format!("{url}?token={KEY}"), "x")] {
        let text = format!("{:#}", call(&url, "api-key", key));
        assert!(text.contains("xxx") && !text.contains("made-up-key"), "{text}");
    }
}

/// The key arrives spelled with JSON escapes, so it appears only once the body is parsed.
#[test]
fn a_key_that_appears_only_in_the_parsed_error_is_redacted_and_charged_the_same() {
    for (status, spent) in [(500u16, true), (400, false)] {
        let url = serve(move |r| {
            assert!(r.contains(KEY));
            answer(status, &format!(r#"{{"error":{{"message":"refused {}"}}}}"#, KEY.replace('-', "\\u002d")))
        });
        let err = call(&url, "api-key", KEY);
        let text = format!("{err:#}");
        assert!(text.contains("refused [redacted key]"), "{text}");
        assert_eq!(call_may_have_spent(&err), spent, "HTTP {status}");
    }
}

#[test]
fn a_retryable_failure_is_redacted_and_stays_retryable() {
    let key = darkmux_trajectory::AuthKey::of_header(Some(KEY));
    let text = format!("slow down {KEY}");
    assert!(matches!(without_key(HostedCallError::RateLimited(text.clone()), &key),
        HostedCallError::RateLimited(m) if m == "slow down [redacted key]"));
    assert!(matches!(without_key(HostedCallError::ServerShed(text.clone()), &key),
        HostedCallError::ServerShed(m) if m == "slow down [redacted key]"));
    let plain = without_key(HostedCallError::Other(anyhow!("{text}")), &key);
    assert!(matches!(plain, HostedCallError::Other(e) if format!("{e:#}") == "slow down [redacted key]"));
    let other = without_key(HostedCallError::RateLimited("slow down".into()), &key);
    assert!(matches!(other, HostedCallError::RateLimited(m) if m == "slow down"));
}

/// A reply that holds the key is still the model's reply: only errors are rewritten.
#[test]
fn a_good_reply_is_returned_as_it_came() {
    let url = serve(|_| answer(200, &serde_json::json!({"choices": [{"message": {"content": KEY}}]}).to_string()));
    let body = serde_json::json!({"model": "m", "messages": []});
    let reply = remote_chat_completion(&url, &[("api-key".into(), KEY.into())], &body, 10, None).unwrap();
    assert_eq!(reply.pointer("/choices/0/message/content").and_then(|c| c.as_str()), Some(KEY));
}

/// A live call with a hostile curlrc: no trace file, no headers in the error.
#[test]
#[serial_test::serial]
fn a_hosted_call_never_reads_the_users_curlrc() {
    darkmux_types::run_in_own_process!();
    let home = tempfile::TempDir::new().unwrap();
    let trace = home.path().join("trace");
    std::fs::write(home.path().join(".curlrc"), format!("verbose\ntrace-ascii = \"{}\"\n", trace.display())).unwrap();
    // SAFETY: its own process, and serial.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("CURL_HOME", home.path());
    }
    let text = format!("{:#}", call(&serve(|_| String::new()), "Authorization", &format!("Bearer {KEY}")));
    assert!(!trace.exists(), "curl read the curlrc");
    assert!(text.contains("curl exit 52") && !text.contains(KEY), "{text}");
}

#[test]
fn curl_gets_q_first_and_its_stderr_loses_auth_headers() {
    for streams in [false, true] {
        let args = curl_args(30, std::path::Path::new("/tmp/cfg"), streams);
        assert_eq!(args.first().map(String::as_str), Some("-q"), "{args:?}");
    }
    let noisy = "> Authorization: Bearer made-up-one\n> api-key: made-up-two\n> X-API-Key: made-up-three\n\
                 curl: (52) Empty reply from server";
    let msg = describe_curl_failure("https://example.invalid/v1/chat", 52, noisy);
    assert!(!msg.contains("made-up"), "{msg}");
    assert!(msg.contains("Empty reply from server"), "{msg}");
}

/// A line break inside a value would start a new curl option.
#[test]
fn a_line_break_in_the_key_cannot_add_a_curl_option() {
    let (tx, rx) = std::sync::mpsc::channel();
    let url = serve(move |r| {
        let _ = tx.send(r.to_string());
        answer(400, "{}")
    });
    call(&url, "api-key", &format!("{KEY}\nheader = X-Injected:yes\n#"));
    let request = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(!request.lines().any(|l| l.to_ascii_lowercase().starts_with("x-injected")), "{request}");
}

/// Only these proxy variables are set. The caller runs in its own process, and serial.
fn set_proxy_env(vars: &[(&str, &str)]) {
    // SAFETY: the caller's own process, and serial.
    unsafe {
        for name in ["http_proxy", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "no_proxy", "NO_PROXY"] {
            std::env::remove_var(name);
        }
        for (name, value) in vars {
            std::env::set_var(name, value);
        }
    }
}

/// A server whose reply says `who` answered, and the requests it got.
fn named_server(who: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let url = serve(move |r| {
        let _ = tx.send(r.to_string());
        answer(200, &serde_json::json!({"choices": [{"message": {"content": who}}]}).to_string())
    });
    (url, rx)
}

fn answered_by(url: &str, auth: Option<&(String, String)>) -> String {
    let body = serde_json::json!({"model": "m", "messages": []});
    let reply = remote_chat_completion(url, auth.map(std::slice::from_ref).unwrap_or_default(), &body, 10, None).unwrap();
    reply.pointer("/choices/0/message/content").and_then(|c| c.as_str()).unwrap().to_string()
}

fn origin(url: &str) -> &str {
    url.trim_end_matches("/v1/chat/completions")
}

/// Why: #3963.
#[test]
#[serial_test::serial]
fn only_a_keyed_plain_http_call_skips_the_environments_proxy() {
    darkmux_types::run_in_own_process!();
    let (proxy, at_proxy) = named_server("proxy");
    let (endpoint, _at_endpoint) = named_server("endpoint");
    for var in ["http_proxy", "all_proxy", "ALL_PROXY"] {
        set_proxy_env(&[(var, origin(&proxy))]);
        for (header, value) in [("api-key", KEY.to_string()), ("Authorization", format!("Bearer {KEY}"))] {
            assert_eq!(answered_by(&endpoint, Some(&(header.to_string(), value))), "endpoint", "{var} {header}");
        }
        let with_userinfo = endpoint.replacen("http://", &format!("http://user:{KEY}@"), 1);
        assert_eq!(answered_by(&with_userinfo, None), "endpoint", "{var} userinfo");
        assert!(at_proxy.try_recv().is_err(), "{var}: the proxy saw a keyed request");
        assert_eq!(answered_by(&endpoint, None), "proxy", "{var}: a keyless request keeps the proxy");
        assert!(at_proxy.try_recv().is_ok(), "{var}");
    }
}

/// Why: #3963.
#[test]
#[serial_test::serial]
fn a_keyed_https_call_keeps_the_proxy_which_sees_only_connect() {
    darkmux_types::run_in_own_process!();
    let (proxy, at_proxy) = named_server("proxy");
    set_proxy_env(&[("https_proxy", origin(&proxy))]);
    let text = format!("{:#}", call("https://endpoint.invalid/v1/chat/completions", "api-key", KEY));
    let request = at_proxy.recv_timeout(Duration::from_secs(10)).expect("the proxy was asked");
    assert!(request.starts_with("CONNECT endpoint.invalid:443") && !request.contains(KEY), "{request}");
    assert!(!text.contains("no key over plain http"), "{text}");
}

/// Why: #3963.
#[test]
#[serial_test::serial]
fn a_keyed_call_that_cannot_connect_says_why_no_proxy_was_used() {
    darkmux_types::run_in_own_process!();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let proxy = "http://proxyuser:proxypass@127.0.0.1:9";
    set_proxy_env(&[("http_proxy", proxy)]);
    let err = call(&format!("http://user:userpass@{closed}/v1/chat/completions"), "api-key", KEY);
    let text = format!("{err:#}");
    assert!(text.contains(&format!("could not connect to http://redacted-by-darkmux@{closed}/")), "{text}");
    assert!(text.contains("`http_proxy` is set") && text.contains("`https://`"), "{text}");
    for secret in [KEY, "userpass", "proxyuser", "proxypass"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    assert!(!call_may_have_spent(&err), "nothing was sent");
}
