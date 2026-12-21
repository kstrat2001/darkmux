//! The one URL authority parser both redactors split through, so they cannot disagree. Fail-closed:
//! userinfo ends at the last `@`, except for an empty authority. Why: #3074.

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

#[cfg(test)]
mod tests {
    use super::*;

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
