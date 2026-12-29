//! Speed limits for everything that goes through the server.
//!
//! Limits apply to the TCP connections themselves, below HTTP, so every
//! byte counts: pages, uploads, downloads and WebSockets alike. Each client
//! (an IP address) has an upload and a download limit shared by all its
//! connections, and the whole server has its own pair on top.
//!
//! Behind a reverse proxy every connection comes from the proxy's address.
//! For proxies listed in `server.trusted_proxies`, the client is the
//! address the proxy reports in a header (`server.client_ip_header`,
//! normally `X-Forwarded-For`) instead; the header is ignored from anyone
//! else, since it is trivial to fake.
//!
//! The limits use token buckets: each bucket fills at its rate, up to one
//! second's worth, and every byte read or written takes a token. When a
//! bucket is empty the connection waits until it refills.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, connect_info::Connected},
    http::{HeaderMap, HeaderName},
    middleware::Next,
    response::Response,
    serve::{IncomingStream, Listener},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::Sleep,
};

/// Most bytes moved per read or write call, so a waiting connection
/// doesn't get to move a large burst at once.
const CHUNK: usize = 16 * 1024;

/// Speeds in bytes per second; `None` means no limit.
#[derive(Clone, Copy, Debug)]
pub struct Rates {
    /// From the client to the server.
    pub upload: Option<u64>,
    /// From the server to the client.
    pub download: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
enum Direction {
    Upload,
    Download,
}

struct Bucket {
    /// Bytes per second.
    rate: f64,
    /// Most tokens it can hold: one second's worth.
    capacity: f64,
    state: Mutex<BucketState>,
}

struct BucketState {
    /// Can go below zero: a read or write takes what it moved, even if
    /// that was more than was left. The next one then waits longer.
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn new(bytes_per_sec: u64) -> Bucket {
        let rate = bytes_per_sec as f64;
        Bucket {
            rate,
            capacity: rate,
            state: Mutex::new(BucketState {
                tokens: rate,
                last: Instant::now(),
            }),
        }
    }

    fn refill(&self, state: &mut BucketState, now: Instant) {
        let elapsed = now.saturating_duration_since(state.last).as_secs_f64();
        state.tokens = (state.tokens + elapsed * self.rate).min(self.capacity);
        state.last = now;
    }

    /// How long until there are tokens again (zero if there are some now).
    fn wait(&self, now: Instant) -> Duration {
        let mut state = self.state.lock().unwrap();
        self.refill(&mut state, now);
        if state.tokens > 0.0 {
            Duration::ZERO
        } else {
            // Until a little more than zero, so we don't wake up for nothing.
            Duration::from_secs_f64((1.0 - state.tokens) / self.rate)
        }
    }

    /// Whether the bucket is empty (it may be in debt).
    fn over(&self, now: Instant) -> bool {
        !self.wait(now).is_zero()
    }

    fn take(&self, bytes: usize, now: Instant) {
        let mut state = self.state.lock().unwrap();
        self.refill(&mut state, now);
        state.tokens -= bytes as f64;
    }
}

/// An upload and a download bucket.
struct Buckets {
    upload: Option<Bucket>,
    download: Option<Bucket>,
}

impl Buckets {
    fn new(rates: Rates) -> Buckets {
        Buckets {
            upload: rates.upload.map(Bucket::new),
            download: rates.download.map(Bucket::new),
        }
    }

    fn get(&self, direction: Direction) -> Option<&Bucket> {
        match direction {
            Direction::Upload => self.upload.as_ref(),
            Direction::Download => self.download.as_ref(),
        }
    }
}

/// One client's limits, for traffic outside the TCP connections.
#[derive(Clone)]
pub struct ClientLimits(Arc<Buckets>);

/// The server's limits and the buckets of the clients connected now.
pub struct Throttle {
    server: Buckets,
    client_rates: Rates,
    /// A client's buckets live as long as one of its connections does.
    clients: Mutex<Clients>,
    trusted_proxies: Vec<IpAddr>,
    /// Where trusted proxies put the client's address.
    client_ip_header: HeaderName,
}

struct Clients {
    by_ip: HashMap<IpAddr, Weak<Buckets>>,
    /// Forget disconnected clients once the map grows to this size.
    prune_at: usize,
}

impl Throttle {
    pub fn new(
        server: Rates,
        client: Rates,
        trusted_proxies: Vec<IpAddr>,
        client_ip_header: HeaderName,
    ) -> Throttle {
        Throttle {
            server: Buckets::new(server),
            client_rates: client,
            clients: Mutex::new(Clients {
                by_ip: HashMap::new(),
                prune_at: 1024,
            }),
            trusted_proxies: trusted_proxies
                .into_iter()
                .map(|ip| ip.to_canonical())
                .collect(),
            client_ip_header,
        }
    }

    // Packets outside the TCP connections (STUN and TURN over UDP) can't
    // be slowed down, only dropped: when over a limit they are (STUN and
    // TURN clients, and voice and video, cope with lost packets).

    /// Counts a received packet (from a known client, if given) against
    /// the upload limits. Returns whether to handle it.
    pub fn receive_packet(&self, client: Option<&ClientLimits>, bytes: usize) -> bool {
        let now = Instant::now();
        let buckets = [
            self.server.upload.as_ref(),
            client.and_then(|c| c.0.upload.as_ref()),
        ];
        // What arrived has used the bandwidth already.
        for bucket in buckets.into_iter().flatten() {
            bucket.take(bytes, now);
        }
        buckets.into_iter().flatten().all(|b| !b.over(now))
    }

    /// Whether a packet may be sent (to a known client, if given) without
    /// going over the download limits; if so, it is counted.
    pub fn send_packet(&self, client: Option<&ClientLimits>, bytes: usize) -> bool {
        let now = Instant::now();
        let buckets = [
            self.server.download.as_ref(),
            client.and_then(|c| c.0.download.as_ref()),
        ];
        if buckets.into_iter().flatten().any(|b| b.over(now)) {
            return false;
        }
        for bucket in buckets.into_iter().flatten() {
            bucket.take(bytes, now);
        }
        true
    }

    /// The limits of the client at `ip`, kept while the result is held.
    pub fn client_limits(&self, ip: IpAddr) -> ClientLimits {
        ClientLimits(self.client(ip.to_canonical()))
    }

    fn client(&self, ip: IpAddr) -> Arc<Buckets> {
        let mut clients = self.clients.lock().unwrap();
        if let Some(buckets) = clients.by_ip.get(&ip).and_then(Weak::upgrade) {
            return buckets;
        }
        let buckets = Arc::new(Buckets::new(self.client_rates));
        clients.by_ip.insert(ip, Arc::downgrade(&buckets));
        if clients.by_ip.len() >= clients.prune_at {
            clients.by_ip.retain(|_, b| b.strong_count() > 0);
            clients.prune_at = (clients.by_ip.len() * 2).max(1024);
        }
        buckets
    }

    /// The client behind a request: the connection's address, or for a
    /// trusted proxy, the last address in the client IP header that is not
    /// itself a trusted proxy. The header holds a comma-separated list of
    /// addresses (`X-Forwarded-For`) or a single one (e.g. `X-Real-IP`).
    fn client_ip(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        if !self.trusted_proxies.contains(&peer) {
            return peer;
        }
        let mut forwarded: Vec<&str> = Vec::new();
        for value in headers.get_all(&self.client_ip_header) {
            let Ok(value) = value.to_str() else {
                return peer;
            };
            forwarded.extend(value.split(','));
        }
        for entry in forwarded.iter().rev() {
            let Ok(ip) = entry.trim().parse::<IpAddr>() else {
                return peer; // garbled: don't guess
            };
            let ip = ip.to_canonical();
            if !self.trusted_proxies.contains(&ip) {
                return ip;
            }
        }
        peer
    }
}

/// One TCP connection's state: which client's buckets it uses. Behind a
/// proxy that can change from request to request.
pub struct Conn {
    peer: IpAddr,
    client: Mutex<(IpAddr, Arc<Buckets>)>,
    throttle: Arc<Throttle>,
}

impl Conn {
    fn wait(&self, direction: Direction) -> Duration {
        let now = Instant::now();
        let client = self.client.lock().unwrap().1.clone();
        let wait = |b: Option<&Bucket>| b.map_or(Duration::ZERO, |b| b.wait(now));
        wait(client.get(direction)).max(wait(self.throttle.server.get(direction)))
    }

    fn take(&self, direction: Direction, bytes: usize) {
        let now = Instant::now();
        let client = self.client.lock().unwrap().1.clone();
        for bucket in [client.get(direction), self.throttle.server.get(direction)]
            .into_iter()
            .flatten()
        {
            bucket.take(bytes, now);
        }
    }

    fn set_client(&self, ip: IpAddr) {
        let mut client = self.client.lock().unwrap();
        if client.0 != ip {
            *client = (ip, self.throttle.client(ip));
        }
    }
}

/// Accepts TCP connections and wraps them in [`ThrottledStream`].
pub struct ThrottledListener {
    inner: TcpListener,
    throttle: Arc<Throttle>,
}

impl ThrottledListener {
    pub fn new(inner: TcpListener, throttle: Arc<Throttle>) -> Self {
        ThrottledListener { inner, throttle }
    }
}

impl Listener for ThrottledListener {
    type Io = ThrottledStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // Retries and logs accept errors.
        let (stream, addr) = Listener::accept(&mut self.inner).await;
        let peer = addr.ip().to_canonical();
        let conn = Arc::new(Conn {
            peer,
            client: Mutex::new((peer, self.throttle.client(peer))),
            throttle: self.throttle.clone(),
        });
        let stream = ThrottledStream {
            inner: stream,
            conn,
            read_sleep: None,
            write_sleep: None,
        };
        (stream, addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A TCP connection that waits whenever its client or the server is over
/// its speed limit.
pub struct ThrottledStream {
    inner: TcpStream,
    conn: Arc<Conn>,
    read_sleep: Option<Pin<Box<Sleep>>>,
    write_sleep: Option<Pin<Box<Sleep>>>,
}

impl ThrottledStream {
    fn poll_allowed(&mut self, cx: &mut Context, direction: Direction) -> Poll<()> {
        let slot = match direction {
            Direction::Upload => &mut self.read_sleep,
            Direction::Download => &mut self.write_sleep,
        };
        loop {
            if let Some(sleep) = slot {
                ready!(sleep.as_mut().poll(cx));
                *slot = None;
            }
            let wait = self.conn.wait(direction);
            if wait.is_zero() {
                return Poll::Ready(());
            }
            *slot = Some(Box::pin(tokio::time::sleep(wait)));
        }
    }
}

impl AsyncRead for ThrottledStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut ReadBuf,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_allowed(cx, Direction::Upload));
        let max = buf.remaining().min(CHUNK);
        let mut limited = buf.take(max);
        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut limited))?;
        let n = limited.filled().len();
        // SAFETY: the inner stream initialized and filled these `n` bytes.
        unsafe { buf.assume_init(n) };
        buf.advance(n);
        this.conn.take(Direction::Upload, n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ThrottledStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_allowed(cx, Direction::Download));
        let max = buf.len().min(CHUNK);
        let n = ready!(Pin::new(&mut this.inner).poll_write(cx, &buf[..max]))?;
        this.conn.take(Direction::Download, n);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Gives request handlers access to their connection.
#[derive(Clone)]
pub struct ConnInfo(Arc<Conn>);

impl Connected<IncomingStream<'_, ThrottledListener>> for ConnInfo {
    fn connect_info(stream: IncomingStream<'_, ThrottledListener>) -> Self {
        ConnInfo(stream.io().conn.clone())
    }
}

/// The client a request comes from (behind a trusted proxy: the real one).
#[derive(Clone, Copy, Debug)]
pub struct ClientIp(pub IpAddr);

/// Middleware: works out the real client of each request, counts the
/// connection against that client's limits, and records it for handlers.
pub async fn identify_client(
    ConnectInfo(ConnInfo(conn)): ConnectInfo<ConnInfo>,
    mut request: Request,
    next: Next,
) -> Response {
    let ip = conn.throttle.client_ip(conn.peer, request.headers());
    conn.set_client(ip);
    request.extensions_mut().insert(ClientIp(ip));
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn bucket_allows_a_burst_then_its_rate() {
        let bucket = Bucket::new(1000);
        let start = Instant::now();
        assert!(bucket.wait(start).is_zero());
        bucket.take(1500, start); // 500 bytes of debt
        let wait = bucket.wait(start);
        assert!((0.49..0.52).contains(&wait.as_secs_f64()), "{wait:?}");
        // After a long time it holds at most one second's worth.
        let later = start + Duration::from_secs(60);
        bucket.take(1000, later);
        assert!(!bucket.wait(later).is_zero());
    }

    fn headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for v in values {
            headers.append("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        }
        headers
    }

    #[test]
    fn forwarded_for_is_only_trusted_from_trusted_proxies() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let unlimited = Rates {
            upload: None,
            download: None,
        };
        let throttle = Throttle::new(
            unlimited,
            unlimited,
            vec![ip("127.0.0.1"), ip("10.0.0.2")],
            HeaderName::from_static("x-forwarded-for"),
        );

        // Not from a proxy: the header is ignored.
        assert_eq!(
            throttle.client_ip(ip("1.2.3.4"), &headers(&["9.9.9.9"])),
            ip("1.2.3.4")
        );
        // From the proxy: the address it appended (the last one).
        let proxy = ip("127.0.0.1");
        assert_eq!(
            throttle.client_ip(proxy, &headers(&["9.9.9.9"])),
            ip("9.9.9.9")
        );
        assert_eq!(
            throttle.client_ip(proxy, &headers(&["6.6.6.6, 9.9.9.9"])),
            ip("9.9.9.9")
        );
        assert_eq!(
            throttle.client_ip(proxy, &headers(&["6.6.6.6", "9.9.9.9"])),
            ip("9.9.9.9")
        );
        // A chain of trusted proxies is skipped.
        assert_eq!(
            throttle.client_ip(proxy, &headers(&["9.9.9.9, 10.0.0.2"])),
            ip("9.9.9.9")
        );
        // Missing or garbled: the proxy itself.
        assert_eq!(throttle.client_ip(proxy, &headers(&[])), proxy);
        assert_eq!(
            throttle.client_ip(proxy, &headers(&["9.9.9.9, nonsense"])),
            proxy
        );
        // IPv4 written as IPv6 (as connections may report it) is the same address.
        let mapped = ip("::ffff:127.0.0.1").to_canonical();
        assert_eq!(
            throttle.client_ip(mapped, &headers(&["9.9.9.9"])),
            ip("9.9.9.9")
        );
    }

    #[test]
    fn client_ip_header_can_be_renamed() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let unlimited = Rates {
            upload: None,
            download: None,
        };
        let throttle = Throttle::new(
            unlimited,
            unlimited,
            vec![ip("127.0.0.1")],
            HeaderName::from_static("x-real-ip"),
        );
        let proxy = ip("127.0.0.1");
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("6.6.6.6"));
        assert_eq!(
            throttle.client_ip(proxy, &headers),
            proxy,
            "other headers are ignored"
        );
        headers.insert("x-real-ip", HeaderValue::from_static("9.9.9.9"));
        assert_eq!(throttle.client_ip(proxy, &headers), ip("9.9.9.9"));
    }

    #[test]
    fn packets_count_against_the_server_limits() {
        let rates = Rates {
            upload: Some(1000),
            download: Some(1000),
        };
        let throttle = Throttle::new(
            rates,
            rates,
            vec![],
            HeaderName::from_static("x-forwarded-for"),
        );
        let mut answered = 0;
        for _ in 0..100 {
            answered +=
                (throttle.receive_packet(None, 20) && throttle.send_packet(None, 32)) as usize;
        }
        // One second's worth: 1000 bytes of replies (32 each), a few more
        // while the buckets go slightly negative.
        assert!((30..=33).contains(&answered), "{answered}");
    }
}
