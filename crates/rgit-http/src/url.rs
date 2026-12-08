// SPDX-License-Identifier: MIT
//! `http://` and `https://` URLs as the smart HTTP client needs them.
//!
//! The parser is deliberately small: scheme, optional `user[:password]@`
//! (percent-decoded), host (an IPv6 literal in brackets is kept without
//! them), optional port, and the rest of the URL (path and query) verbatim.
//! Request URLs are built by appending to the repository URL as described
//! in `gitprotocol-http(5)`, "URL Format".

use std::fmt;

use crate::error::Error;
use crate::messages;

/// `http` or `https`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    /// Plain HTTP.
    Http,
    /// HTTP over TLS.
    Https,
}

impl Scheme {
    /// The scheme name.
    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }

    /// The default port.
    pub fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }
}

/// A parsed HTTP(S) URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    /// Scheme.
    pub scheme: Scheme,
    /// Decoded user name, if the URL has a user part.
    pub user: Option<String>,
    /// Decoded password, if the URL has one.
    pub password: Option<String>,
    /// Host name or IP literal (IPv6 without brackets).
    pub host: String,
    /// Port as written.
    pub port: Option<u16>,
    /// Path and query, starting with `/`.
    pub path: String,
    /// The user information exactly as written (for faithful display).
    raw_userinfo: Option<String>,
}

impl Url {
    /// Parse an absolute `http://` or `https://` URL.
    pub fn parse(input: &str) -> Result<Url, Error> {
        // The message does not repeat a password of the URL.
        let bad = || Error::InvalidUrl(without_userinfo(input));
        let (scheme, rest) = input.split_once("://").ok_or_else(bad)?;
        let scheme = if scheme.eq_ignore_ascii_case("http") {
            Scheme::Http
        } else if scheme.eq_ignore_ascii_case("https") {
            Scheme::Https
        } else {
            return Err(Error::UnsupportedScheme(scheme.to_string()));
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(end);
        // The authority becomes the `Host` field and, with a proxy, part
        // of the request line: nothing in it may end either.
        if authority.bytes().any(unsafe_in_request) {
            return Err(bad());
        }
        let tail = tail.split('#').next().unwrap_or("");
        let path = if tail.starts_with('/') {
            request_safe(tail)
        } else {
            request_safe(&format!("/{tail}"))
        };
        let (userinfo, hostport) = match authority.rfind('@') {
            Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
            None => (None, authority),
        };
        // No user name has a NUL in it: git (libcurl) refuses the URL. A
        // credential helper reading `username=` up to the NUL would look
        // up another user's password.
        if userinfo.is_some_and(|ui| has_escaped_nul(ui.split(':').next().unwrap_or(""))) {
            let mut url = without_userinfo(input);
            if !url.ends_with('/') {
                url.push('/');
            }
            return Err(Error::Access {
                url,
                status: None,
                reason: messages::BAD_URL_CREDENTIALS.to_string(),
                remote: Vec::new(),
            });
        }
        let (user, password) = match userinfo {
            Some(ui) => match ui.split_once(':') {
                Some((u, p)) => (Some(percent_decode(u)), Some(percent_decode(p))),
                None => (Some(percent_decode(ui)), None),
            },
            None => (None, None),
        };
        let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
            let close = v6.find(']').ok_or_else(bad)?;
            let host = &v6[..close];
            let after = &v6[close + 1..];
            let port = match after.strip_prefix(':') {
                Some(p) if !p.is_empty() => Some(p.parse().map_err(|_| bad())?),
                Some(_) => None,
                None if after.is_empty() => None,
                None => return Err(bad()),
            };
            (host.to_string(), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) if !p.is_empty() => {
                    (h.to_string(), Some(p.parse().map_err(|_| bad())?))
                }
                Some((h, _)) => (h.to_string(), None),
                None => (hostport.to_string(), None),
            }
        };
        if host.is_empty() {
            return Err(bad());
        }
        Ok(Url {
            scheme,
            user,
            password,
            host,
            port,
            path,
            raw_userinfo: userinfo.map(str::to_string),
        })
    }

    /// The effective port.
    pub fn port_or_default(&self) -> u16 {
        self.port.unwrap_or(self.scheme.default_port())
    }

    /// The host as written in a URL or `Host` header (IPv6 in brackets).
    pub fn host_for_url(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    /// `host[:port]` as in the `Host` header: the port only if the URL has
    /// one.
    pub fn authority(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{p}", self.host_for_url()),
            None => self.host_for_url(),
        }
    }

    /// `host:port` with the effective port (for `CONNECT` and sockets).
    pub fn host_port(&self) -> String {
        format!("{}:{}", self.host_for_url(), self.port_or_default())
    }

    /// The URL without user name and password.
    pub fn without_credentials(&self) -> Url {
        Url {
            user: None,
            password: None,
            raw_userinfo: None,
            ..self.clone()
        }
    }

    /// `scheme://host[:port]`, used as the credential prompt location.
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme.as_str(), self.authority())
    }

    /// Whether two URLs point to the same scheme, host and port.
    pub fn same_origin(&self, other: &Url) -> bool {
        self.scheme == other.scheme
            && self.host.eq_ignore_ascii_case(&other.host)
            && self.port_or_default() == other.port_or_default()
    }

    /// The repository URL with a trailing `/` removed.
    fn base_string(&self) -> String {
        let mut s = self.to_string();
        while s.ends_with('/') && s.len() > self.prefix_len() {
            s.pop();
        }
        s
    }

    fn prefix_len(&self) -> usize {
        let mut u = self.clone();
        u.path = String::new();
        u.to_string().len()
    }

    /// Append `suffix` (`info/refs?service=...` or `git-upload-pack`) to
    /// the repository URL: a trailing `/` is stripped first, and if the URL
    /// already has a query, the `?` of the suffix becomes `&`.
    pub fn join(&self, suffix: &str) -> Url {
        let base = self.base_string();
        let suffix = if self.path.contains('?') {
            suffix.replacen('?', "&", 1)
        } else {
            suffix.to_string()
        };
        let joined = format!("{base}/{suffix}");
        let mut out = Url::parse(&joined).unwrap_or_else(|_| self.clone());
        // Keep the user part exactly as the caller gave it.
        out.user = self.user.clone();
        out.password = self.password.clone();
        out.raw_userinfo = self.raw_userinfo.clone();
        out
    }

    /// The inverse of [`Url::join`]: if this URL ends in `/<suffix>`
    /// (with the same `?`/`&` rule), the repository URL in front of it.
    pub fn strip_suffix(&self, suffix: &str) -> Option<Url> {
        let s = self.to_string();
        for cand in [suffix.to_string(), suffix.replacen('?', "&", 1)] {
            if let Some(base) = s.strip_suffix(&format!("/{cand}")) {
                return Url::parse(base).ok();
            }
        }
        None
    }

    /// Resolve a `Location` header value against this URL.
    pub fn resolve(&self, location: &str) -> Result<Url, Error> {
        let location = location.trim();
        if location.contains("://") {
            return Url::parse(location);
        }
        if let Some(rest) = location.strip_prefix("//") {
            return Url::parse(&format!("{}://{rest}", self.scheme.as_str()));
        }
        let mut out = self.without_credentials();
        if location.starts_with('/') {
            out.path = location.to_string();
        } else if let Some(q) = location.strip_prefix('?') {
            let p = self.path.split('?').next().unwrap_or("/");
            out.path = format!("{p}?{q}");
        } else {
            let p = self.path.split('?').next().unwrap_or("/");
            let dir = &p[..p.rfind('/').map(|i| i + 1).unwrap_or(0)];
            out.path = format!("{dir}{location}");
        }
        // The server's text: see `request_safe`.
        out.path = request_safe(out.path.split('#').next().unwrap_or("/"));
        Ok(out)
    }

    /// The request target: the path and query as libcurl sends them,
    /// without `.` and `..` segments (see [`wire_path`]). The server
    /// resolves those segments anyway; what is sent, and what the
    /// settings of `http.<url>.*` are chosen by, must be the directory
    /// that is meant.
    pub fn target(&self) -> String {
        wire_path(&self.path)
    }

    /// The path as git compares it with the URL of a `http.<url>.*`
    /// section (see [`match_path`]).
    pub(crate) fn match_path(&self) -> String {
        match_path(self.path.split('?').next().unwrap_or(""))
    }

    /// The path without the leading `/` and without the query, as used in
    /// credential requests.
    pub fn credential_path(&self) -> String {
        let p = self.path.split('?').next().unwrap_or("");
        p.trim_start_matches('/').to_string()
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://", self.scheme.as_str())?;
        if let Some(ui) = &self.raw_userinfo {
            write!(f, "{ui}@")?;
        } else if let Some(u) = &self.user {
            write!(f, "{}", percent_encode(u))?;
            if let Some(p) = &self.password {
                write!(f, ":{}", percent_encode(p))?;
            }
            write!(f, "@")?;
        }
        write!(f, "{}{}", self.authority(), self.path)
    }
}

/// How many dots the segment is, if it is a dot segment: `.` or `..`,
/// each dot also written `%2e`.
fn dot_segment(segment: &str) -> Option<usize> {
    let b = segment.as_bytes();
    let (mut i, mut dots) = (0, 0);
    while i < b.len() {
        if b[i] == b'.' {
            i += 1;
        } else if b[i] == b'%'
            && b.get(i + 1) == Some(&b'2')
            && matches!(b.get(i + 2), Some(b'e' | b'E'))
        {
            i += 3;
        } else {
            return None;
        }
        dots += 1;
        if dots > 2 {
            return None;
        }
    }
    (dots > 0).then_some(dots)
}

/// `path` (absolute, without a query) without its `.` and `..` segments
/// (RFC 3986, 5.2.4).
fn remove_dot_segments(path: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut slash_at_end = false;
    let mut segments = path.strip_prefix('/').unwrap_or(path).split('/').peekable();
    while let Some(segment) = segments.next() {
        let last = segments.peek().is_none();
        match dot_segment(segment) {
            Some(dots) => {
                if dots == 2 {
                    kept.pop();
                }
                slash_at_end = last;
            }
            None => kept.push(segment),
        }
    }
    let mut out = String::with_capacity(path.len());
    for segment in &kept {
        out.push('/');
        out.push_str(segment);
    }
    if slash_at_end || kept.is_empty() {
        out.push('/');
    }
    out
}

/// `text` with the hexadecimal digits of its `%XX` escapes in capitals;
/// with `unreserved`, escapes of letters, digits, `-`, `.`, `_` and `~`
/// are replaced by the character.
fn normalize_escapes(text: &str, unreserved: bool) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match escape_at(&b[i..]) {
            Some(v) if unreserved && (v.is_ascii_alphanumeric() || b"-._~".contains(&v)) => {
                out.push(v);
                i += 3;
            }
            Some(_) => {
                out.push(b'%');
                out.push(b[i + 1].to_ascii_uppercase());
                out.push(b[i + 2].to_ascii_uppercase());
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    // Only ASCII bytes were changed, at ASCII positions.
    String::from_utf8_lossy(&out).into_owned()
}

/// A path with its query as libcurl sends it: the path without `.` and
/// `..` segments and with the escapes in capitals, the query as it is.
pub(crate) fn wire_path(path: &str) -> String {
    let (path, query) = match path.find('?') {
        Some(i) => path.split_at(i),
        None => (path, ""),
    };
    let mut out = remove_dot_segments(&normalize_escapes(path, false));
    out.push_str(query);
    out
}

/// A path (without query) as git compares it with the URL of a
/// configuration section: escapes of unreserved characters resolved, the
/// others in capitals (`%2F` is not a slash), no `.` and `..` segments.
/// `https://host/trusted/../other` is not below `https://host/trusted/`.
pub(crate) fn match_path(path: &str) -> String {
    let path = normalize_escapes(path, true);
    if path.starts_with('/') {
        remove_dot_segments(&path)
    } else {
        path
    }
}

/// A byte that would end the request target or a header line it is
/// written into: a control character or a space.
fn unsafe_in_request(b: u8) -> bool {
    b <= 0x20 || b == 0x7f
}

/// `path` as it can stand in a request line: control characters and
/// spaces as `%XX` escapes (libcurl sends them so as well). A URL from a
/// command line, a `.gitmodules` file or a `Location` field with a line
/// break in it must not add header lines, or a second request, to what is
/// sent.
fn request_safe(path: &str) -> String {
    if !path.bytes().any(unsafe_in_request) {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len() + 8);
    for c in path.chars() {
        if c.is_ascii() && unsafe_in_request(c as u8) {
            out.push_str(&format!("%{:02X}", c as u8));
        } else {
            out.push(c);
        }
    }
    out
}

/// The value of the escape `%XX` that `b` starts with.
fn escape_at(b: &[u8]) -> Option<u8> {
    let digit = |c: u8| (c as char).to_digit(16);
    match b {
        [b'%', h, l, ..] => Some((digit(*h)? * 16 + digit(*l)?) as u8),
        _ => None,
    }
}

/// Whether `s` has the escape of a NUL (`%00`) in it.
fn has_escaped_nul(s: &str) -> bool {
    let b = s.as_bytes();
    (0..b.len()).any(|i| escape_at(&b[i..]) == Some(0))
}

/// `url` without the user information of its authority: what a message
/// about a URL that cannot be used may show.
pub(crate) fn without_userinfo(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, url),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let host = authority
        .rfind('@')
        .map_or(authority, |i| &authority[i + 1..]);
    match scheme {
        Some(scheme) => format!("{scheme}://{host}{tail}"),
        None => format!("{host}{tail}"),
    }
}

/// Decode `%XX` escapes; invalid escapes and `%00` are kept as written
/// (as git does: no component of a URL has a NUL in it).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match escape_at(&b[i..]) {
            Some(v) if v != 0 => {
                out.push(v);
                i += 3;
            }
            _ => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Escape characters that cannot appear in the user information.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic() {
        let u = Url::parse("https://u%40h:p%3Aw@example.com:8443/a/b.git/?x").unwrap();
        assert_eq!(u.scheme, Scheme::Https);
        assert_eq!(u.user.as_deref(), Some("u@h"));
        assert_eq!(u.password.as_deref(), Some("p:w"));
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, Some(8443));
        assert_eq!(u.path, "/a/b.git/?x");
        assert_eq!(
            u.to_string(),
            "https://u%40h:p%3Aw@example.com:8443/a/b.git/?x"
        );
        assert_eq!(
            u.without_credentials().to_string(),
            "https://example.com:8443/a/b.git/?x"
        );
    }

    #[test]
    fn parse_ipv6_and_errors() {
        let u = Url::parse("http://[::1]:99/r").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.authority(), "[::1]:99");
        assert!(Url::parse("ftp://x/y").is_err());
        assert!(Url::parse("http:///y").is_err());
        assert!(Url::parse("nonsense").is_err());
    }

    #[test]
    fn join_strips_slash_and_handles_query() {
        let u = Url::parse("http://example.com/git/repo.git/").unwrap();
        assert_eq!(
            u.join("info/refs?service=git-upload-pack").to_string(),
            "http://example.com/git/repo.git/info/refs?service=git-upload-pack"
        );
        let u = Url::parse("http://example.com/daemon.cgi?svc=git&q=").unwrap();
        assert_eq!(
            u.join("info/refs?service=git-receive-pack").to_string(),
            "http://example.com/daemon.cgi?svc=git&q=/info/refs&service=git-receive-pack"
        );
        let j = u.join("info/refs?service=git-receive-pack");
        assert_eq!(
            j.strip_suffix("info/refs?service=git-receive-pack")
                .unwrap()
                .to_string(),
            "http://example.com/daemon.cgi?svc=git&q="
        );
    }

    #[test]
    fn resolve_locations() {
        let u = Url::parse("http://a:1/x/y/info/refs?service=s").unwrap();
        assert_eq!(u.resolve("/z").unwrap().to_string(), "http://a:1/z");
        assert_eq!(u.resolve("w").unwrap().to_string(), "http://a:1/x/y/info/w");
        assert_eq!(u.resolve("//b/c").unwrap().to_string(), "http://b/c");
        assert_eq!(u.resolve("https://c/d").unwrap().to_string(), "https://c/d");
    }

    #[test]
    fn percent() {
        assert_eq!(percent_decode("a%2fb%zz%"), "a/b%zz%");
        assert_eq!(percent_encode("a@b c"), "a%40b%20c");
    }

    // A URL (of a command line, of `.gitmodules`) or a `Location` field
    // with a line break must not add lines to the request it is written
    // into.
    #[test]
    fn nothing_ends_the_request_line() {
        let u = Url::parse("http://h/a HTTP/1.1\r\nX-Injected: yes\r\nX-Foo: /").unwrap();
        assert_eq!(
            u.path,
            "/a%20HTTP/1.1%0D%0AX-Injected:%20yes%0D%0AX-Foo:%20/"
        );
        assert_eq!(
            Url::parse("http://h/a\tb\x7f\0c").unwrap().path,
            "/a%09b%7F%00c"
        );
        // What needs no escape is kept, escapes are not escaped again.
        let plain = "http://h/a%20b/c%2Fd?x=1&y=\u{e9}";
        assert_eq!(Url::parse(plain).unwrap().to_string(), plain);
        for bad in [
            "http://h\r\nX: y/p",
            "http://h x/p",
            "http://u\n@h/p",
            "http://h:80\r/p",
            "http://[::1\n]/p",
            "http://h\0/p",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad:?}");
        }
        let base = Url::parse("http://h/dir/info/refs?service=x").unwrap();
        for (location, path) in [
            ("/t\rX-Injected: yes", "/t%0DX-Injected:%20yes"),
            ("t HTTP/1.1\tX: 1", "/dir/info/t%20HTTP/1.1%09X:%201"),
            ("?a b", "/dir/info/refs?a%20b"),
            ("http://other/p q", "/p%20q"),
            ("//other/p\rq", "/p%0Dq"),
        ] {
            assert_eq!(base.resolve(location).unwrap().path, path, "{location:?}");
        }
        assert!(base.resolve("http://o\rther/p").is_err());
    }
    // What git 2.56 with libcurl sends for these paths (observed).
    #[test]
    fn request_targets_have_no_dot_segments() {
        for (path, target) in [
            ("/trusted/../evil/repo/info/refs", "/evil/repo/info/refs"),
            ("/trusted/%2e%2e/evil/repo", "/evil/repo"),
            ("/trusted/%2E./evil/repo", "/evil/repo"),
            ("/trusted/./x", "/trusted/x"),
            ("/trusted/%2e/x", "/trusted/x"),
            ("/a/b/../info/refs", "/a/info/refs"),
            ("/a/b/..", "/a/"),
            ("/a/b/.", "/a/b/"),
            ("/../../x", "/x"),
            ("/a//b", "/a//b"),
            ("/a/.../b", "/a/.../b"),
            ("/a/..b/c", "/a/..b/c"),
            ("/a/b/..%2e/c", "/a/b/..%2E/c"),
            ("/a/b/%2e%2e%2e/c", "/a/b/%2E%2E%2E/c"),
            ("/a/b/..;p/c", "/a/b/..;p/c"),
            (
                "/a/b/..?q=../x/info/refs&s=%2f",
                "/a/?q=../x/info/refs&s=%2f",
            ),
            ("/trusted/..%2Fevil", "/trusted/..%2Fevil"),
            ("/trusted/%2e%2e%2fevil", "/trusted/%2E%2E%2Fevil"),
            ("/x%2fy/z%3a%c3%a9", "/x%2Fy/z%3A%C3%A9"),
            ("/a%zzb/%2", "/a%zzb/%2"),
            ("/~user/%7euser/a%5fb", "/~user/%7Euser/a%5Fb"),
            ("/", "/"),
            ("/a/", "/a/"),
        ] {
            let url = Url::parse(&format!("http://h{path}")).unwrap();
            assert_eq!(url.target(), target, "{path}");
            // What the user wrote is what is shown.
            assert_eq!(url.to_string(), format!("http://h{path}"));
        }
        assert_eq!(match_path("/%74rusted/%2e%2e/a%2Fb%2f/%7e"), "/a%2Fb%2F/~");
        assert_eq!(match_path(""), "");
    }
    #[test]
    fn errors_do_not_show_the_password() {
        for bad in [
            "http://uu:URLPASS@127.0.0.1:39499:bad/x",
            "http://uu:URLPASS@[::1/x",
            "http://uu:URLPASS@h:99999/x",
            "http://uu:URL PASS@h/x",
        ] {
            let message = Url::parse(bad).unwrap_err().to_string();
            assert!(!message.contains("PASS"), "{message}");
            assert!(!message.contains("uu"), "{message}");
        }
        assert_eq!(
            Url::parse("http://uu:URLPASS@127.0.0.1:39499:bad/x")
                .unwrap_err()
                .to_string(),
            "invalid URL 'http://127.0.0.1:39499:bad/x'"
        );
        assert_eq!(without_userinfo("a:b@h:1/p@q"), "h:1/p@q");
        assert_eq!(without_userinfo("socks5://h/p"), "socks5://h/p");
    }

    // git 2.56: `%00` is never a NUL; in the user name the URL is refused
    // ("error extracting credentials from URL").
    #[test]
    fn no_nul_from_an_escape() {
        assert_eq!(percent_decode("a%00b%41%2"), "a%00bA%2");
        assert_eq!(percent_decode("%+1%-1%4g%41"), "%+1%-1%4gA");
        let error = Url::parse("http://us%00er:pw@h/auth").unwrap_err();
        assert_eq!(
            error.to_string(),
            "unable to access 'http://h/auth/': error extracting credentials from URL"
        );
        let url = Url::parse("http://user:pa%00ss@h/au%00th").unwrap();
        assert_eq!(url.password.as_deref(), Some("pa%00ss"));
        assert_eq!(url.path, "/au%00th");
    }
}
