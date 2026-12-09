//! Opening one byte stream to a host: the [`Connect`] seam the pool uses, the real TCP + TLS connector and, in tests,
//! an in-memory one.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use http::uri::Authority;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::proxy::{self, ProxySettings, Route};
use super::tls;

/// A byte stream the pool can run an HTTP/1.1 connection over.
pub(crate) trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + ?Sized> Io for T {}

/// An open connection, TLS or plain.
pub(crate) type BoxedIo = Box<dyn Io>;

/// Opens a connection to `authority`, with TLS when `tls` is true. The pool bounds the whole call (DNS, TCP and the
/// TLS handshake) by the connect timeout.
pub(crate) trait Connect: Send + Sync + 'static {
    /// Opens one connection.
    fn connect<'a>(
        &'a self,
        authority: &'a Authority,
        tls: bool,
    ) -> BoxFuture<'a, io::Result<BoxedIo>>;
}

/// The real connector: a TCP connection with `TCP_NODELAY` over the host's addresses tried in turn ([`tcp_connect`]:
/// families alternating, the next one 250 ms after the previous, the first to connect winning) (to the host, or to
/// the environment's proxy and
/// through a `CONNECT` tunnel for `https`, [`proxy`]), then rustls ([`tls::client_config`]) for `https`.
pub(crate) struct TcpTlsConnect {
    tls: TlsConnector,
    proxy: ProxySettings,
}

impl TcpTlsConnect {
    /// A connector trusting the operating system's store plus `extra_roots` (tests only), with no proxy.
    pub(crate) fn new(extra_roots: &[CertificateDer<'static>]) -> Result<Self, rustls::Error> {
        Ok(Self {
            tls: TlsConnector::from(tls::client_config(extra_roots)?),
            proxy: ProxySettings::none(),
        })
    }

    /// The same connector opening `https` connections through `proxy` ([`ProxySettings::from_env`]).
    pub(crate) fn with_proxy(mut self, proxy: ProxySettings) -> Self {
        self.proxy = proxy;
        self
    }
}

/// How long one connection attempt runs alone before the next address is tried as well (RFC 8305's recommended
/// "connection attempt delay").
pub(crate) const STAGGER: Duration = Duration::from_millis(250);

/// `addrs` with the address families alternating, starting with the family of the first (RFC 8305 §4); each family
/// keeps its resolver order.
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addrs.first() else {
        return addrs;
    };
    let first_v6 = first.is_ipv6();
    let (mut same, mut other): (VecDeque<_>, VecDeque<_>) =
        addrs.into_iter().partition(|a| a.is_ipv6() == first_v6);
    let mut out = Vec::with_capacity(same.len() + other.len());
    while !same.is_empty() || !other.is_empty() {
        out.extend(same.pop_front());
        out.extend(other.pop_front());
    }
    out
}

/// The first of `addrs` (interleaved by family) that `connect` reaches. Attempts overlap: the next address starts
/// [`STAGGER`] after the previous one, or at once when that one fails; the first success wins and the attempts
/// still running are dropped (their sockets closed). With every attempt failed, the last error; with no address,
/// `NotFound`. The caller bounds the whole (the pool's connect timeout).
async fn connect_first<T, F, Fut>(addrs: Vec<SocketAddr>, connect: F) -> io::Result<T>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut waiting = interleave(addrs).into_iter();
    let mut running = FuturesUnordered::new();
    let mut last_error = None;
    let mut next_start = pin!(tokio::time::sleep(STAGGER));
    loop {
        if running.is_empty() {
            let Some(addr) = waiting.next() else {
                return Err(last_error.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "the host resolved to no address")
                }));
            };
            running.push(connect(addr));
            next_start
                .as_mut()
                .reset(tokio::time::Instant::now() + STAGGER);
        }
        let more = waiting.len() > 0;
        let step = poll_fn(|cx| {
            if let Poll::Ready(Some(result)) = running.poll_next_unpin(cx) {
                return Poll::Ready(Some(result));
            }
            if more && next_start.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await;
        match step {
            Some(Ok(connected)) => return Ok(connected),
            Some(Err(error)) => {
                last_error = Some(error);
                // A failure starts the next address at once (when none is running, the loop's head does).
                let next = if running.is_empty() {
                    None
                } else {
                    waiting.next()
                };
                if let Some(addr) = next {
                    running.push(connect(addr));
                    next_start
                        .as_mut()
                        .reset(tokio::time::Instant::now() + STAGGER);
                }
            }
            None => {
                if let Some(addr) = waiting.next() {
                    running.push(connect(addr));
                }
                next_start
                    .as_mut()
                    .reset(tokio::time::Instant::now() + STAGGER);
            }
        }
    }
}

/// A TCP connection to `host:port` with `TCP_NODELAY`: the name resolved once (an IP literal as is), then the
/// addresses tried as [`connect_first`] does.
async fn tcp_connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    let tcp = connect_first(addrs, TcpStream::connect).await?;
    tcp.set_nodelay(true)?;
    Ok(tcp)
}

/// The host of `authority` without the brackets of an IPv6 literal.
fn host_of(authority: &Authority) -> &str {
    let host = authority.host();
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

impl Connect for TcpTlsConnect {
    fn connect<'a>(
        &'a self,
        authority: &'a Authority,
        tls: bool,
    ) -> BoxFuture<'a, io::Result<BoxedIo>> {
        Box::pin(async move {
            let host = host_of(authority);
            let port = authority.port_u16().unwrap_or(if tls { 443 } else { 80 });
            let tcp = match self.proxy.route(host, port, tls) {
                Route::Direct => tcp_connect(host, port).await?,
                Route::Tunnel(proxy) => {
                    let mut tcp = tcp_connect(&proxy.host, proxy.port).await?;
                    let target = format!("{}:{port}", authority.host());
                    proxy::tunnel(&mut tcp, &target, proxy).await?;
                    tcp
                }
                Route::Unsupported => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        proxy::UnsupportedProxy,
                    ));
                }
            };
            if !tls {
                let io: BoxedIo = Box::new(tcp);
                return Ok(io);
            }
            let name = ServerName::try_from(host.to_owned())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let stream = self.tls.connect(name, tcp).await?;
            let io: BoxedIo = Box::new(stream);
            Ok(io)
        })
    }
}

/// An in-memory connector: every connect makes a `tokio::io::duplex` pair and hands the server half to the test.
#[cfg(test)]
pub(crate) struct DuplexConnect {
    servers: tokio::sync::mpsc::UnboundedSender<tokio::io::DuplexStream>,
    connects: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl DuplexConnect {
    /// The connector and the receiver of the server halves.
    pub(crate) fn new() -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<tokio::io::DuplexStream>,
    ) {
        let (servers, rx) = tokio::sync::mpsc::unbounded_channel();
        let connector = Self {
            servers,
            connects: std::sync::atomic::AtomicUsize::new(0),
        };
        (connector, rx)
    }

    /// How many connections were opened.
    pub(crate) fn connects(&self) -> usize {
        self.connects.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
impl Connect for DuplexConnect {
    fn connect<'a>(
        &'a self,
        _authority: &'a Authority,
        _tls: bool,
    ) -> BoxFuture<'a, io::Result<BoxedIo>> {
        Box::pin(async move {
            self.connects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (client, server) = tokio::io::duplex(64 * 1024);
            self.servers.send(server).map_err(|_| {
                io::Error::new(io::ErrorKind::ConnectionRefused, "no in-memory server")
            })?;
            let io: BoxedIo = Box::new(client);
            Ok(io)
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use std::io;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{STAGGER, connect_first, host_of, interleave};
    use http::uri::Authority;
    use tokio::time::Instant;

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[test]
    fn the_addresses_alternate_between_families_starting_with_the_first() {
        let v6 = |n: u16| addr(&format!("[2001:db8::{n}]:443"));
        let v4 = |n: u8| addr(&format!("192.0.2.{n}:443"));
        assert_eq!(
            interleave(vec![v6(1), v6(2), v6(3), v4(1), v4(2)]),
            [v6(1), v4(1), v6(2), v4(2), v6(3)]
        );
        assert_eq!(interleave(vec![v4(1), v6(1), v4(2)]), [v4(1), v6(1), v4(2)]);
        assert_eq!(interleave(vec![v4(1), v4(2)]), [v4(1), v4(2)]);
        assert!(interleave(Vec::new()).is_empty());
    }

    /// A fake connect's answer for one address: connected after a delay (to that address), refused at once, or never.
    #[derive(Clone, Copy)]
    enum Answer {
        After(Duration),
        Fails,
        Never,
    }

    type Started = Arc<Mutex<Vec<(SocketAddr, Duration)>>>;

    async fn run(
        plan: Vec<(SocketAddr, Answer)>,
    ) -> (
        io::Result<SocketAddr>,
        Duration,
        Vec<(SocketAddr, Duration)>,
    ) {
        let started: Started = Arc::default();
        let begun = Instant::now();
        let addrs = plan.iter().map(|(a, _)| *a).collect();
        let log = started.clone();
        let connect = move |a: SocketAddr| {
            let answer = plan.iter().find(|(p, _)| *p == a).unwrap().1;
            log.lock().unwrap().push((a, begun.elapsed()));
            async move {
                match answer {
                    Answer::After(d) => {
                        tokio::time::sleep(d).await;
                        Ok(a)
                    }
                    Answer::Fails => {
                        Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
                    }
                    Answer::Never => std::future::pending().await,
                }
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(60), connect_first(addrs, connect))
            .await
            .unwrap_or_else(|_| panic!("no address answered within 60 s"));
        let took = begun.elapsed();
        let started = started.lock().unwrap().clone();
        (result, took, started)
    }

    #[tokio::test(start_paused = true)]
    async fn an_address_that_never_answers_does_not_hold_up_the_next() {
        let (first, second) = (addr("[2001:db8::1]:443"), addr("192.0.2.1:443"));
        let (result, took, started) = run(vec![
            (first, Answer::Never),
            (second, Answer::After(Duration::from_millis(10))),
        ])
        .await;
        assert_eq!(result.unwrap(), second);
        assert_eq!(took, STAGGER + Duration::from_millis(10));
        assert_eq!(started, [(first, Duration::ZERO), (second, STAGGER)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_address_starts_the_next_at_once_and_the_first_answer_wins() {
        let a = addr("192.0.2.1:443");
        let b = addr("192.0.2.2:443");
        let c = addr("192.0.2.3:443");
        let (result, took, started) = run(vec![
            (a, Answer::Fails),
            (b, Answer::After(Duration::from_secs(1))),
            (c, Answer::After(Duration::from_millis(100))),
        ])
        .await;
        // `a` fails at once, so `b` starts at 0; `c` starts 250 ms later and answers first, at 350 ms.
        assert_eq!(result.unwrap(), c);
        assert_eq!(took, STAGGER + Duration::from_millis(100));
        assert_eq!(
            started,
            [(a, Duration::ZERO), (b, Duration::ZERO), (c, STAGGER)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn when_every_address_fails_the_last_error_is_returned() {
        let (result, _, _) = run(vec![
            (addr("192.0.2.1:443"), Answer::Fails),
            (addr("192.0.2.2:443"), Answer::Fails),
        ])
        .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
        let none = connect_first(Vec::new(), |_| async { Ok::<(), io::Error>(()) })
            .await
            .unwrap_err();
        assert_eq!(none.kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn the_real_connector_reaches_a_loopback_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move { listener.accept().await.map(|_| ()) });
        let tcp = super::tcp_connect("localhost", port).await.unwrap();
        assert!(tcp.nodelay().unwrap());
        accept.await.unwrap().unwrap();
    }

    #[test]
    fn host_of_strips_the_brackets_of_an_ipv6_literal() {
        assert_eq!(host_of(&Authority::from_static("[::1]:8080")), "::1");
        assert_eq!(host_of(&Authority::from_static("127.0.0.1:1")), "127.0.0.1");
        assert_eq!(
            host_of(&Authority::from_static("example.test")),
            "example.test"
        );
    }
}
