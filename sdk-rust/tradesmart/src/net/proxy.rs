//! HTTPS proxies from the environment: `https_proxy` / `HTTPS_PROXY` and `no_proxy` / `NO_PROXY`, read
//! through [`ProcessEnvironment`] (the lower-case name wins when both are set, as Python's standard library reads them), and
//! an own HTTP/1.1 `CONNECT` tunnel. hyper-util's tunnel lives in its legacy client (feature `client-legacy`) and its
//! matcher needs crates outside the dependency list, so neither is used.
//!
//! - Only `https` connections go through the proxy (the REST base, the script master and the stream are `https` /
//!   `wss`); a plain `http` URL (tests, a local mock) always connects directly, since `HTTP_PROXY` is not read.
//! - The proxy URL is `http://[user[:password]@]host[:port][/]` (port 80 when absent) or the same without the
//!   scheme. User and password are percent-decoded and sent once, as `Proxy-Authorization: Basic ...`, in the
//!   `CONNECT` request. Any other scheme (`https://`, `socks5://`) or a URL that cannot be read is **unsupported**:
//!   every `https` connection then fails in the connect phase (nothing sent), so traffic never silently bypasses a
//!   proxy the user set. The value is never logged or put in an error.
//! - `NO_PROXY` is a comma-separated list, case ignored: `*` (no proxy at all), a domain (`example.test`, also with
//!   a leading `.` or `*.`, matching the domain and its subdomains), an IP address (`127.0.0.1`, `::1`, `[::1]`), an
//!   IP network (`10.0.0.0/8`, `fd00::/8`), each optionally with `:port` (that port only).
//! - The tunnel: `CONNECT host:port HTTP/1.1` with `Host`, then the proxy's reply head is read byte by byte (so no byte
//!   of the tunnel is consumed), at most 8 KiB; any `2xx` opens the tunnel, anything else fails the connect.

use std::fmt;
use std::io;
use std::net::IpAddr;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use crate::env::ProcessEnvironment;
use crate::secret::Secret;

/// The error a connect returns (inside an `io::Error`) when the `HTTPS_PROXY` setting cannot be used; the transport
/// maps it to a `ConfigurationError` that names the setting, never its value.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnsupportedProxy;

impl fmt::Display for UnsupportedProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the HTTPS_PROXY setting is not an http:// proxy URL")
    }
}

impl std::error::Error for UnsupportedProxy {}

/// The longest proxy reply head read.
const MAX_REPLY_HEAD: usize = 8 * 1024;

/// The proxy settings of one connector, read once from the environment.
#[derive(Default)]
pub(crate) struct ProxySettings {
    /// The `https` proxy, if one is set.
    proxy: Option<ProxyUrl>,
    /// The hosts reached without the proxy.
    no_proxy: NoProxy,
}

/// The `https_proxy` setting.
enum ProxyUrl {
    /// An `http://` proxy.
    Http(Proxy),
    /// A setting that cannot be used: every `https` connection fails rather than going direct.
    Unsupported,
}

/// An HTTP proxy that tunnels `https` connections.
pub(crate) struct Proxy {
    /// The proxy's host (an IPv6 literal without brackets).
    pub(crate) host: String,
    /// The proxy's port.
    pub(crate) port: u16,
    /// The `Proxy-Authorization` value (`Basic ...`), if the URL has a user.
    authorization: Option<Secret>,
}

/// How a connection is opened.
pub(crate) enum Route<'a> {
    /// Straight to the host.
    Direct,
    /// Through a `CONNECT` tunnel of this proxy.
    Tunnel(&'a Proxy),
    /// The proxy setting cannot be used: the connection fails, nothing is sent.
    Unsupported,
}

impl fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let proxy = match &self.proxy {
            None => "none",
            Some(ProxyUrl::Http(_)) => "http",
            Some(ProxyUrl::Unsupported) => "unsupported",
        };
        f.debug_struct("ProxySettings")
            .field("proxy", &proxy)
            .field("no_proxy_entries", &self.no_proxy.entries.len())
            .field("no_proxy_all", &self.no_proxy.all)
            .finish()
    }
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("authorization", &self.authorization.as_ref().map(|_| "***"))
            .finish()
    }
}

impl fmt::Debug for Route<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct => f.write_str("Direct"),
            Self::Tunnel(p) => f.debug_tuple("Tunnel").field(p).finish(),
            Self::Unsupported => f.write_str("Unsupported"),
        }
    }
}

impl ProxySettings {
    /// No proxy: every connection is direct.
    pub(crate) fn none() -> Self {
        Self::default()
    }

    /// The settings of `env`: `https_proxy` (else `HTTPS_PROXY`) and `no_proxy` (else `NO_PROXY`); a blank value
    /// counts as unset.
    pub(crate) fn from_env(env: &dyn ProcessEnvironment) -> Self {
        let var = |lower: &str, upper: &str| {
            env.var(lower)
                .filter(|v| !v.trim().is_empty())
                .or_else(|| env.var(upper).filter(|v| !v.trim().is_empty()))
        };
        Self {
            proxy: var("https_proxy", "HTTPS_PROXY").map(|v| parse_proxy(v.trim())),
            no_proxy: var("no_proxy", "NO_PROXY")
                .map(|v| parse_no_proxy(&v))
                .unwrap_or_default(),
        }
    }

    /// How to reach `host` (an IPv6 literal without brackets) on `port`; `tls` is true for an `https` connection.
    pub(crate) fn route(&self, host: &str, port: u16, tls: bool) -> Route<'_> {
        let Some(proxy) = &self.proxy else {
            return Route::Direct;
        };
        if !tls || self.no_proxy.matches(host, port) {
            return Route::Direct;
        }
        match proxy {
            ProxyUrl::Http(p) => Route::Tunnel(p),
            ProxyUrl::Unsupported => Route::Unsupported,
        }
    }
}

/// Reads a proxy URL (see the module documentation).
fn parse_proxy(text: &str) -> ProxyUrl {
    let rest = match text.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
        Some(_) => return ProxyUrl::Unsupported,
        None => text,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    let Some((host, port)) = split_host_port(hostport, 80) else {
        return ProxyUrl::Unsupported;
    };
    let authorization = match userinfo {
        None => None,
        Some(info) => {
            let (user, password) = info.split_once(':').unwrap_or((info, ""));
            let (Some(user), Some(password)) = (percent_decode(user), percent_decode(password))
            else {
                return ProxyUrl::Unsupported;
            };
            let mut pair = Zeroizing::new(Vec::with_capacity(user.len() + password.len() + 1));
            pair.extend_from_slice(&user);
            pair.push(b':');
            pair.extend_from_slice(&password);
            // The encoded pair is the credential too: wiped when dropped, like the pair.
            let encoded = Zeroizing::new(base64(&pair));
            Some(Secret::new(format!("Basic {}", encoded.as_str())))
        }
    };
    ProxyUrl::Http(Proxy {
        host,
        port,
        authorization,
    })
}

/// `host[:port]` or `[v6][:port]` → the host (no brackets, not empty) and the port (`default` when absent).
fn split_host_port(text: &str, default: u16) -> Option<(String, u16)> {
    let (host, port) = if let Some(inner) = text.strip_prefix('[') {
        let (host, after) = inner.split_once(']')?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':')?),
        };
        (host, port)
    } else {
        match text.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, Some(p)),
            Some(_) => return None,
            None => (text, None),
        }
    };
    if host.is_empty() || host.contains(['@', ' ']) {
        return None;
    }
    let port = match port {
        None => default,
        Some(p) => p.parse().ok()?,
    };
    Some((host.to_owned(), port))
}

/// Percent-decodes `text` (`%XX`, either case); `None` for a broken escape.
fn percent_decode(text: &str) -> Option<Zeroizing<Vec<u8>>> {
    let bytes = text.as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let hi = hex(*bytes.get(i + 1)?)?;
            let lo = hex(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    Some(out)
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Standard base64 with padding (RFC 4648 §4), for the `Basic` credentials.
pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let symbol = |index: u32| {
        ALPHABET
            .get((index & 63) as usize)
            .map_or('=', |&b| char::from(b))
    };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk.first().copied().map_or(0, u32::from);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(symbol(n >> 18));
        out.push(symbol(n >> 12));
        out.push(if chunk.len() > 1 { symbol(n >> 6) } else { '=' });
        out.push(if chunk.len() > 2 { symbol(n) } else { '=' });
    }
    out
}

/// The `no_proxy` list.
#[derive(Default)]
struct NoProxy {
    /// `*`: no host uses the proxy.
    all: bool,
    entries: Vec<NoProxyEntry>,
}

/// One `no_proxy` entry, with the port it is limited to.
struct NoProxyEntry {
    host: NoProxyHost,
    port: Option<u16>,
}

enum NoProxyHost {
    /// An IP address.
    Ip(IpAddr),
    /// An IP network: address and prefix length.
    Net(IpAddr, u8),
    /// A domain and its subdomains (lower case, no leading dot).
    Domain(String),
}

fn parse_no_proxy(text: &str) -> NoProxy {
    let mut list = NoProxy::default();
    for item in text.split(',') {
        let item = item.trim().to_ascii_lowercase();
        if item.is_empty() {
            continue;
        }
        if item == "*" {
            list.all = true;
            continue;
        }
        if let Some(entry) = parse_entry(&item) {
            list.entries.push(entry);
        }
    }
    list
}

fn parse_entry(item: &str) -> Option<NoProxyEntry> {
    if let Some((addr, prefix)) = item.split_once('/') {
        let addr: IpAddr = addr.trim_matches(['[', ']']).parse().ok()?;
        let prefix: u8 = prefix.parse().ok()?;
        let bits = if addr.is_ipv4() { 32 } else { 128 };
        return (prefix <= bits).then_some(NoProxyEntry {
            host: NoProxyHost::Net(addr, prefix),
            port: None,
        });
    }
    if let Ok(ip) = item.parse::<IpAddr>() {
        return Some(NoProxyEntry {
            host: NoProxyHost::Ip(ip),
            port: None,
        });
    }
    let (host, port) = split_host_port(item, 0)?;
    let port = (port != 0).then_some(port);
    let host = match host.parse::<IpAddr>() {
        Ok(ip) => NoProxyHost::Ip(ip),
        Err(_) => {
            let domain = host
                .strip_prefix("*.")
                .or_else(|| host.strip_prefix('.'))
                .unwrap_or(&host)
                .trim_end_matches('.');
            if domain.is_empty() {
                return None;
            }
            NoProxyHost::Domain(domain.to_owned())
        }
    };
    Some(NoProxyEntry { host, port })
}

impl NoProxy {
    fn matches(&self, host: &str, port: u16) -> bool {
        if self.all {
            return true;
        }
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let ip = host.parse::<IpAddr>().ok();
        self.entries.iter().any(|entry| {
            entry.port.is_none_or(|p| p == port)
                && match (&entry.host, ip) {
                    (NoProxyHost::Ip(a), Some(b)) => *a == b,
                    (NoProxyHost::Net(net, prefix), Some(b)) => in_network(*net, *prefix, b),
                    (NoProxyHost::Domain(d), None) => {
                        host == *d
                            || host
                                .strip_suffix(d.as_str())
                                .is_some_and(|rest| rest.ends_with('.'))
                    }
                    _ => false,
                }
        })
    }
}

/// Whether `ip` is in `net/prefix` (both of the same family).
fn in_network(net: IpAddr, prefix: u8, ip: IpAddr) -> bool {
    match (net, ip) {
        (IpAddr::V4(n), IpAddr::V4(a)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            u32::from(n) & mask == u32::from(a) & mask
        }
        (IpAddr::V6(n), IpAddr::V6(a)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            u128::from(n) & mask == u128::from(a) & mask
        }
        _ => false,
    }
}

/// Opens a `CONNECT` tunnel to `target` (`host:port`, an IPv6 host in brackets) over `io`, a connection to `proxy`.
/// On success the next byte on `io` is the target's; any other reply than `2xx` fails (the error names the status
/// only, never a credential).
pub(crate) async fn tunnel<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    target: &str,
    proxy: &Proxy,
) -> io::Result<()> {
    let mut head = Zeroizing::new(Vec::with_capacity(128));
    head.extend_from_slice(b"CONNECT ");
    head.extend_from_slice(target.as_bytes());
    head.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    head.extend_from_slice(target.as_bytes());
    head.extend_from_slice(b"\r\n");
    if let Some(auth) = &proxy.authorization {
        head.extend_from_slice(b"Proxy-Authorization: ");
        head.extend_from_slice(auth.expose().as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    io.write_all(&head).await?;
    io.flush().await?;
    let mut reply = Vec::with_capacity(256);
    while !reply.ends_with(b"\r\n\r\n") {
        if reply.len() >= MAX_REPLY_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the proxy's reply head is too long",
            ));
        }
        reply.push(io.read_u8().await?);
    }
    let status = reply
        .split(|&b| b == b'\r')
        .next()
        .and_then(|line| std::str::from_utf8(line).ok())
        .and_then(|line| {
            let mut parts = line.split(' ');
            let version = parts.next()?;
            let code: u16 = parts.next()?.parse().ok()?;
            version.starts_with("HTTP/1.").then_some(code)
        });
    match status {
        Some(code) if (200..300).contains(&code) => Ok(()),
        Some(code) => Err(io::Error::other(format!(
            "the proxy refused the tunnel (HTTP {code})"
        ))),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the proxy's reply is not HTTP/1.1",
        )),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{ProxySettings, Route, base64, tunnel};
    use crate::testsupport::test_env;

    fn settings(vars: &[(&str, &str)]) -> ProxySettings {
        let mut env = test_env();
        for (k, v) in vars {
            env.set(k, v);
        }
        ProxySettings::from_env(&env)
    }

    /// `(host, port)` of the tunnel `route` picks, or `None` for a direct connection.
    fn via(s: &ProxySettings, host: &str, port: u16, tls: bool) -> Option<(String, u16)> {
        match s.route(host, port, tls) {
            Route::Direct => None,
            Route::Tunnel(p) => Some((p.host.clone(), p.port)),
            Route::Unsupported => Some(("unsupported".to_owned(), 0)),
        }
    }

    #[test]
    fn base64_of_the_rfc_4648_vectors() {
        for (input, output) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), output, "{input:?}");
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xbf]), "+/+/");
    }

    #[test]
    fn no_proxy_variable_means_direct() {
        let s = settings(&[]);
        assert_eq!(via(&s, "v2api.example.test", 443, true), None);
        let s = settings(&[("HTTPS_PROXY", "  ")]);
        assert_eq!(via(&s, "v2api.example.test", 443, true), None);
    }

    #[test]
    fn https_proxy_is_used_for_https_only() {
        let s = settings(&[("HTTPS_PROXY", "http://proxy.example.test:3128")]);
        assert_eq!(
            via(&s, "v2api.example.test", 443, true),
            Some(("proxy.example.test".to_owned(), 3128))
        );
        assert_eq!(via(&s, "v2api.example.test", 80, false), None);
    }

    #[test]
    fn the_lower_case_variables_win_as_in_python() {
        let s = settings(&[
            ("HTTPS_PROXY", "http://upper.example.test:1"),
            ("https_proxy", "http://lower.example.test:2"),
        ]);
        assert_eq!(
            via(&s, "a.example.test", 443, true),
            Some(("lower.example.test".to_owned(), 2))
        );
        let s = settings(&[
            ("https_proxy", "http://lower.example.test:2"),
            ("NO_PROXY", "a.example.test"),
            ("no_proxy", "b.example.test"),
        ]);
        assert!(via(&s, "a.example.test", 443, true).is_some());
        assert_eq!(via(&s, "b.example.test", 443, true), None);
    }

    #[test]
    fn a_proxy_url_without_a_scheme_or_port_is_http_on_port_80() {
        let s = settings(&[("HTTPS_PROXY", "proxy.example.test")]);
        assert_eq!(
            via(&s, "a.example.test", 443, true),
            Some(("proxy.example.test".to_owned(), 80))
        );
        let s = settings(&[("HTTPS_PROXY", "http://[::1]:8080/")]);
        assert_eq!(
            via(&s, "a.example.test", 443, true),
            Some(("::1".to_owned(), 8080))
        );
    }

    #[test]
    fn a_proxy_that_is_not_http_is_unsupported_not_ignored() {
        for url in [
            "https://proxy.example.test:443",
            "socks5://proxy.example.test:1080",
            "http://",
            "http://proxy.example.test:notaport",
        ] {
            let s = settings(&[("HTTPS_PROXY", url)]);
            assert!(
                matches!(s.route("a.example.test", 443, true), Route::Unsupported),
                "{url}"
            );
        }
    }

    #[test]
    fn no_proxy_entries() {
        let proxy = ("HTTPS_PROXY", "http://proxy.example.test:3128");
        let cases: &[(&str, &str, u16, bool)] = &[
            // (NO_PROXY, host, port, bypassed)
            ("*", "anything.example.test", 443, true),
            ("example.test", "example.test", 443, true),
            ("example.test", "api.example.test", 443, true),
            ("example.test", "badexample.test", 443, false),
            (".example.test", "api.example.test", 443, true),
            (".example.test", "example.test", 443, true),
            ("*.example.test", "api.example.test", 443, true),
            ("EXAMPLE.test", "Api.Example.TEST", 443, true),
            ("other.test, example.test", "api.example.test", 443, true),
            ("example.test:8443", "api.example.test", 443, false),
            ("example.test:8443", "api.example.test", 8443, true),
            ("127.0.0.1", "127.0.0.1", 443, true),
            ("127.0.0.1", "127.0.0.2", 443, false),
            ("127.0.0.1:9", "127.0.0.1", 443, false),
            ("10.0.0.0/8", "10.1.2.3", 443, true),
            ("10.0.0.0/8", "11.1.2.3", 443, false),
            ("::1", "::1", 443, true),
            ("[::1]", "::1", 443, true),
            ("fd00::/8", "fd12::1", 443, true),
            ("fd00::/8", "fe80::1", 443, false),
            ("", "api.example.test", 443, false),
            (" , ", "api.example.test", 443, false),
        ];
        for &(no_proxy, host, port, bypassed) in cases {
            let s = settings(&[proxy, ("NO_PROXY", no_proxy)]);
            assert_eq!(
                via(&s, host, port, true).is_none(),
                bypassed,
                "NO_PROXY={no_proxy:?} host={host} port={port}"
            );
        }
    }

    #[test]
    fn the_debug_form_never_shows_the_credentials() {
        let s = settings(&[("HTTPS_PROXY", "http://user:s3cr3t@proxy.example.test:3128")]);
        let text = format!("{s:?}");
        assert!(!text.contains("s3cr3t") && !text.contains("user"), "{text}");
    }

    async fn run_tunnel(
        reply: &'static [u8],
        vars: &[(&str, &str)],
    ) -> (std::io::Result<()>, String) {
        let s = settings(vars);
        let Route::Tunnel(proxy) = s.route("api.example.test", 443, true) else {
            panic!("no tunnel");
        };
        let (mut client, mut server) = tokio::io::duplex(4096);
        let peer = tokio::spawn(async move {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0u8; 1];
                if server.read(&mut byte).await.unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            server.write_all(reply).await.unwrap();
            // Bytes after the reply head belong to the tunnel: they must stay unread by the client.
            server.write_all(b"TUNNEL").await.unwrap();
            String::from_utf8(head).unwrap()
        });
        let result = tunnel(&mut client, "api.example.test:443", proxy).await;
        let head = peer.await.unwrap();
        if result.is_ok() {
            let mut rest = [0u8; 6];
            client.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest, b"TUNNEL");
        }
        (result, head)
    }

    const PROXY: (&str, &str) = ("HTTPS_PROXY", "http://127.0.0.1:3128");

    #[tokio::test]
    async fn a_tunnel_sends_one_connect_and_accepts_any_2xx() {
        for reply in [
            &b"HTTP/1.1 200 Connection established\r\n\r\n"[..],
            b"HTTP/1.0 200 OK\r\nProxy-Agent: x\r\n\r\n",
        ] {
            let (result, head) = run_tunnel(reply, &[PROXY]).await;
            result.unwrap();
            assert_eq!(
                head,
                "CONNECT api.example.test:443 HTTP/1.1\r\nHost: api.example.test:443\r\n\r\n"
            );
        }
    }

    #[tokio::test]
    async fn proxy_credentials_go_in_one_basic_header() {
        let (result, head) = run_tunnel(
            b"HTTP/1.1 200 OK\r\n\r\n",
            &[("HTTPS_PROXY", "http://us%65r:p%40ss@127.0.0.1:3128")],
        )
        .await;
        result.unwrap();
        // user:p@ss
        assert!(
            head.contains("\r\nProxy-Authorization: Basic dXNlcjpwQHNz\r\n"),
            "{head}"
        );
    }

    #[tokio::test]
    async fn a_refused_or_broken_tunnel_is_an_error_that_shows_no_secret() {
        for reply in [
            &b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n"[..],
            b"HTTP/1.1 502 Bad Gateway\r\n\r\n",
            b"SSH-2.0-OpenSSH\r\n\r\n",
        ] {
            let (result, _) = run_tunnel(
                reply,
                &[("HTTPS_PROXY", "http://user:s3cr3t@127.0.0.1:3128")],
            )
            .await;
            let err = result.unwrap_err();
            assert!(!err.to_string().contains("s3cr3t"), "{err}");
        }
    }

    #[tokio::test]
    async fn a_proxy_that_closes_or_sends_an_endless_head_fails() {
        let s = settings(&[PROXY]);
        let Route::Tunnel(proxy) = s.route("api.example.test", 443, true) else {
            panic!("no tunnel");
        };
        let (mut client, server) = tokio::io::duplex(4096);
        drop(server);
        assert!(
            tunnel(&mut client, "api.example.test:443", proxy)
                .await
                .is_err()
        );

        let (mut client, mut server) = tokio::io::duplex(1 << 16);
        let feeder = tokio::spawn(async move {
            let mut sink = [0u8; 256];
            let _ = server.read(&mut sink).await;
            let line = vec![b'a'; 1024];
            while server.write_all(&line).await.is_ok() {}
        });
        assert!(
            tunnel(&mut client, "api.example.test:443", proxy)
                .await
                .is_err()
        );
        drop(client);
        feeder.await.unwrap();
    }
}
