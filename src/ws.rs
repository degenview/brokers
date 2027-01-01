//! Blocking WebSocket plumbing for account streams: bounded connects through the consumer's
//! [`Network`], read deadlines, heartbeat checks, route-change detection and jittered reconnect
//! pacing. Modelled on the DegenView application's market-feed helper so both behave alike; it
//! has no dependency on the application.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use tungstenite::{HandshakeError, Message, WebSocket, stream::MaybeTlsStream};

use crate::net::{Network, Route, dial_failure};

pub type Socket = WebSocket<MaybeTlsStream<TimedStream>>;

/// A TCP connection whose reads and writes give up after a time-out, with
/// [`io::ErrorKind::WouldBlock`]: the kind after which `tungstenite` and `rustls` carry on where
/// they were.
///
/// The time-out is not the socket's own (`SO_RCVTIMEO`), after which Windows calls a connection
/// indeterminate and wants it closed ([Microsoft]). Seen on Windows 10: when bytes arrive just as
/// a receive runs out of time, they can be taken off the connection although the receive fails
/// (with `WSA_IO_PENDING`, error 997), and its outcome is written to the caller's stack after the
/// call has returned. That leaves a hole in the stream and a corrupted stack. So the socket never
/// blocks, and the waiting is done by polling it.
///
/// [Microsoft]: https://learn.microsoft.com/windows/win32/winsock/sol-socket-socket-options
#[derive(Debug)]
pub struct TimedStream {
    stream: TcpStream,
    timeout: Duration,
}

impl TimedStream {
    fn new(stream: TcpStream, timeout: Duration) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self { stream, timeout })
    }

    /// Refuses zero, as a socket does: a caller that reads in a loop would never rest.
    fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a time-out of zero",
            ));
        }
        self.timeout = timeout;
        Ok(())
    }

    /// The outcome of `attempt`, made again whenever the socket reports `readiness` until it no
    /// longer would block or the time is up.
    fn when_ready<T>(
        &self,
        readiness: PollFlags,
        mut attempt: impl FnMut(&TcpStream) -> io::Result<T>,
    ) -> io::Result<T> {
        let started = Instant::now();
        let mut reported_ready = false;
        loop {
            match attempt(&self.stream) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                outcome => return outcome,
            }
            let left = self.timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if reported_ready {
                // Reported for something `attempt` cannot use, such as urgent data or the far end
                // having stopped sending while we wait to write. It is reported again at once.
                std::thread::sleep(left.min(FALSE_ALARM_PAUSE));
            }
            let wait = Timespec::try_from(left.min(LONGEST_POLL)).map_err(io::Error::other)?;
            reported_ready = match poll(&mut [PollFd::new(&self.stream, readiness)], Some(&wait)) {
                Ok(ready) => ready > 0,
                Err(Errno::INTR) => false,
                Err(error) => return Err(error.into()),
            };
        }
    }
}

impl Read for TimedStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.when_ready(PollFlags::IN, |mut stream| stream.read(buffer))
    }
}

impl Write for TimedStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.when_ready(PollFlags::OUT, |mut stream| stream.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// How often an open socket asks the network whether its route changed.
const ROUTE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// The most one poll waits; systems refuse very long ones. A longer time-out polls again.
const LONGEST_POLL: Duration = Duration::from_secs(3600);
/// The rest after a poll that reported a socket ready which was not.
const FALSE_ALARM_PAUSE: Duration = Duration::from_millis(1);

/// Splits `ws(s)://host[:port]/path` into the pieces `connect` needs.
pub fn host_and_port(url: &str) -> Option<(String, u16)> {
    let (secure, rest) = if let Some(rest) = url.strip_prefix("wss://") {
        (true, rest)
    } else {
        (false, url.strip_prefix("ws://")?)
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => {
            (host.trim_matches(['[', ']']).to_owned(), port.parse().ok()?)
        }
        _ => (authority.to_owned(), if secure { 443 } else { 80 }),
    };
    (!host.is_empty()).then_some((host, port))
}

/// Opens a WebSocket with every network step bounded, and `read_timeout` set on the stream so a
/// quiet socket returns to the caller instead of blocking.
///
/// The TCP connection comes from `network` (direct, or tunnelled through a proxy); TLS is then
/// negotiated end to end with the host in `url`. A failed dial over a proxy is reported by its kind
/// only, never its text. Also returns the route in force when connecting,
/// which [`Health::watch_route`] compares against later.
pub fn connect(
    url: &str,
    read_timeout: Duration,
    network: &dyn Network,
) -> Result<(Socket, Route), String> {
    let (host, port) = host_and_port(url).ok_or_else(|| "not a WebSocket address".to_owned())?;
    let route = network.route(url);
    let stream = network
        .dial(&host, port, CONNECT_TIMEOUT)
        .map_err(|error| dial_failure(&route, &error))?;
    let stream = TimedStream::new(stream, CONNECT_TIMEOUT).map_err(|error| error.to_string())?;
    let mut socket = handshake(url, stream)?;
    set_timeout(&mut socket, read_timeout).map_err(|error| error.to_string())?;
    Ok((socket, route))
}

fn handshake(url: &str, stream: TimedStream) -> Result<Socket, String> {
    match tungstenite::client_tls(url, stream) {
        Ok((socket, _)) => Ok(socket),
        Err(HandshakeError::Interrupted(_)) => {
            Err("the server did not answer the handshake".to_owned())
        }
        Err(HandshakeError::Failure(error)) => Err(error.to_string()),
    }
}

fn set_timeout(socket: &mut Socket, timeout: Duration) -> io::Result<()> {
    let stream = match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream,
        MaybeTlsStream::Rustls(stream) => &mut stream.sock,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported TLS stream",
            ));
        }
    };
    stream.set_timeout(timeout)
}

/// Tracks whether a socket is alive: pings after a quiet spell, fails when nothing (not even a
/// pong) comes back, and when no *data* has arrived for too long.
pub struct Health {
    last_message: Instant,
    last_data: Instant,
    ping_sent: Option<Instant>,
    max_data_silence: Duration,
    ping_after: Duration,
    pong_timeout: Duration,
    route_watch: Option<RouteWatch>,
}

impl Health {
    pub fn new(max_data_silence: Duration) -> Self {
        let now = Instant::now();
        Self {
            last_message: now,
            last_data: now,
            ping_sent: None,
            max_data_silence,
            ping_after: Duration::from_secs(15),
            pong_timeout: Duration::from_secs(10),
            route_watch: None,
        }
    }

    #[must_use]
    pub fn with_ping(mut self, ping_after: Duration, pong_timeout: Duration) -> Self {
        self.ping_after = ping_after;
        self.pong_timeout = pong_timeout;
        self
    }

    /// Fails the socket when the route `network` gives for `url` is no longer `route` (the one the
    /// socket connected over), checked at most once a second. The stream's reconnect logic then
    /// connects again over the new route.
    #[must_use]
    pub fn watch_route(mut self, network: Arc<dyn Network>, url: &str, route: Route) -> Self {
        self.route_watch = Some(RouteWatch::new(network, url, route, ROUTE_CHECK_INTERVAL));
        self
    }

    /// A message, or `None` when the read timed out and the socket is still believed healthy. An
    /// error means the socket is dead (closed, failed, or silent for too long).
    // `tungstenite::Error` is large, but it is the error type the socket API hands back.
    #[allow(clippy::result_large_err)]
    pub fn read(&mut self, socket: &mut Socket) -> tungstenite::Result<Option<Message>> {
        if self
            .route_watch
            .as_mut()
            .is_some_and(RouteWatch::has_changed)
        {
            return Err(tungstenite::Error::Io(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the network route changed",
            )));
        }
        match socket.read() {
            Ok(Message::Pong(_)) => {
                self.last_message = Instant::now();
                self.ping_sent = None;
                Ok(None)
            }
            Ok(message) => {
                let now = Instant::now();
                self.last_message = now;
                self.last_data = now;
                self.ping_sent = None;
                Ok(Some(message))
            }
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                self.on_timeout(socket)
            }
            Err(error) => Err(error),
        }
    }

    #[allow(clippy::result_large_err)]
    fn on_timeout(&mut self, socket: &mut Socket) -> tungstenite::Result<Option<Message>> {
        let now = Instant::now();
        if now.duration_since(self.last_data) >= self.max_data_silence
            || self
                .ping_sent
                .is_some_and(|sent| now.duration_since(sent) >= self.pong_timeout)
        {
            return Err(tungstenite::Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "websocket heartbeat timed out",
            )));
        }
        if self.ping_sent.is_none() && now.duration_since(self.last_message) >= self.ping_after {
            socket.send(Message::Ping(Vec::new().into()))?;
            self.ping_sent = Some(now);
        }
        Ok(None)
    }
}

/// Notices that the route a connection was made over is no longer the one in force.
struct RouteWatch {
    network: Arc<dyn Network>,
    url: String,
    route: Route,
    interval: Duration,
    last_check: Option<Instant>,
}

impl RouteWatch {
    fn new(network: Arc<dyn Network>, url: &str, route: Route, interval: Duration) -> Self {
        Self {
            network,
            url: url.to_owned(),
            route,
            interval,
            last_check: None,
        }
    }

    /// Whether the network now names another route. Asks at most once per interval; in between
    /// the answer is "no".
    fn has_changed(&mut self) -> bool {
        let now = Instant::now();
        if self
            .last_check
            .is_some_and(|last| now.duration_since(last) < self.interval)
        {
            return false;
        }
        self.last_check = Some(now);
        self.network.route(&self.url) != self.route
    }
}

/// Reconnect pacing: doubles from `initial` to `max` with 75-125% jitter, and wakes early when
/// asked to stop.
pub struct Backoff {
    initial: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new() -> Self {
        Self::with(Duration::from_secs(1), Duration::from_secs(30))
    }

    pub fn with(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            next: initial,
        }
    }

    pub fn reset(&mut self) {
        self.next = self.initial;
    }

    /// The delay the next wait will use, jitter applied.
    pub fn next_delay(&mut self, random: u32) -> Duration {
        let delay = jittered(self.next, random);
        self.next = (self.next * 2).min(self.max);
        delay
    }

    /// Sleeps one backoff step, in short slices so `stop` is noticed.
    pub fn wait(&mut self, stop: &AtomicBool) {
        let mut bytes = [0_u8; 4];
        let random = if getrandom::fill(&mut bytes).is_ok() {
            u32::from_le_bytes(bytes)
        } else {
            0
        };
        let delay = self.next_delay(random);
        let started = Instant::now();
        while !stop.load(Ordering::Acquire) {
            let remaining = delay.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

fn jittered(delay: Duration, random: u32) -> Duration {
    delay.mul_f64(f64::from(75 + random % 51) / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{Proxy, ProxyProtocol};
    use crate::testing::network::ScriptedNetwork;

    #[test]
    fn urls_split_into_host_and_port() {
        assert_eq!(
            host_and_port("wss://stream.example.com"),
            Some(("stream.example.com".to_owned(), 443))
        );
        assert_eq!(
            host_and_port("ws://127.0.0.1:8123/x"),
            Some(("127.0.0.1".to_owned(), 8123))
        );
        assert_eq!(host_and_port("ws://[::1]:9"), Some(("::1".to_owned(), 9)));
        assert_eq!(host_and_port("http://example.com"), None);
        assert_eq!(host_and_port("wss://"), None);
    }

    fn proxy_route() -> Route {
        Route::Proxy(Proxy::new(ProxyProtocol::Http, "proxy.example", 3128))
    }

    fn connect_error(network: &ScriptedNetwork) -> String {
        match connect("ws://127.0.0.1:9", Duration::from_secs(1), network) {
            Ok(_) => panic!("the dial was meant to fail"),
            Err(error) => error,
        }
    }

    #[test]
    fn a_dial_failure_over_a_proxy_never_quotes_the_network() {
        let text = "407 Proxy Authentication Required for alice:pw1";
        let network = ScriptedNetwork::new(proxy_route()).failing_dial(text);
        let error = connect_error(&network);
        assert!(!error.contains("pw1") && !error.contains("407"), "{error}");
        assert!(error.contains("permission denied"), "{error}");
    }

    #[test]
    fn a_dial_failure_without_a_proxy_keeps_the_text() {
        let network = ScriptedNetwork::new(Route::Direct).failing_dial("no route to host");
        assert_eq!(connect_error(&network), "no route to host");
    }

    #[test]
    fn backoff_doubles_to_its_ceiling_with_bounded_jitter() {
        let mut backoff = Backoff::with(Duration::from_secs(1), Duration::from_secs(8));
        let mut centers = Vec::new();
        for _ in 0..6 {
            let low = backoff.next;
            let delay = backoff.next_delay(25);
            assert!(delay >= low.mul_f64(0.75) && delay <= low.mul_f64(1.25));
            centers.push(low.as_secs());
        }
        assert_eq!(centers, [1, 2, 4, 8, 8, 8]);
        backoff.reset();
        assert_eq!(backoff.next, Duration::from_secs(1));
    }

    #[test]
    fn a_waiting_backoff_returns_at_once_when_stopped() {
        let stop = AtomicBool::new(true);
        let started = Instant::now();
        Backoff::with(Duration::from_secs(30), Duration::from_secs(30)).wait(&stop);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    use std::net::TcpListener;

    /// A plain WebSocket server on loopback that accepts one client and then holds it open until
    /// the returned sender is dropped. Returns its `ws://` address.
    fn quiet_server() -> (String, std::sync::mpsc::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("ws://{}", listener.local_addr().unwrap());
        let (release, held) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _socket = tungstenite::accept(stream);
                let _ = held.recv();
            }
        });
        (address, release)
    }

    fn other_route() -> Route {
        Route::Proxy(Proxy::new(ProxyProtocol::Http, "proxy.example", 3128))
    }

    #[test]
    fn a_connection_is_dialled_through_the_network_and_reports_its_route() {
        let (url, _release) = quiet_server();
        let network = ScriptedNetwork::new(Route::Direct);
        let (_socket, route) = connect(&url, Duration::from_millis(50), &network).unwrap();
        assert_eq!(route, Route::Direct);
        let port = url.rsplit(':').next().unwrap().parse().unwrap();
        assert_eq!(network.dialled(), [("127.0.0.1".to_owned(), port)]);
    }

    #[test]
    fn a_failed_dial_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        drop(listener);
        let network = ScriptedNetwork::new(Route::Direct);
        assert!(connect(&url, Duration::from_millis(50), &network).is_err());
    }

    #[test]
    fn a_route_watch_notices_a_change_and_asks_only_once_per_interval() {
        let network = Arc::new(ScriptedNetwork::new(Route::Direct));
        let mut watch = RouteWatch::new(
            network.clone(),
            "wss://stream.example.com",
            Route::Direct,
            Duration::from_secs(3600),
        );
        assert!(!watch.has_changed());
        network.set_route(other_route());
        // Within the interval the network is not asked again.
        assert!(!watch.has_changed());
        assert_eq!(network.routes_asked(), 1);

        let mut eager = RouteWatch::new(
            network.clone(),
            "wss://stream.example.com",
            Route::Direct,
            Duration::ZERO,
        );
        assert!(eager.has_changed());
    }

    #[test]
    fn a_socket_whose_route_changed_fails_its_next_read() {
        let (url, _release) = quiet_server();
        let network = Arc::new(ScriptedNetwork::new(Route::Direct));
        let (mut socket, route) =
            connect(&url, Duration::from_millis(50), network.as_ref()).unwrap();
        let mut health =
            Health::new(Duration::from_secs(60)).watch_route(network.clone(), &url, route);

        // Same route: the read just times out.
        assert!(matches!(health.read(&mut socket), Ok(None)));
        // A watch checks at most once a second, so a fresh one sees the change on its first read.
        network.set_route(other_route());
        let mut health =
            Health::new(Duration::from_secs(60)).watch_route(network.clone(), &url, Route::Direct);
        let error = health.read(&mut socket).unwrap_err();
        assert!(
            matches!(&error, tungstenite::Error::Io(io) if io.kind() == io::ErrorKind::ConnectionAborted),
            "{error:?}"
        );
    }

    /// Both ends of a connection on loopback, `timeout` on the first.
    fn timed_pair(timeout: Duration) -> (TimedStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let far = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        far.set_nodelay(true).unwrap();
        let near = TimedStream::new(listener.accept().unwrap().0, timeout).unwrap();
        (near, far)
    }

    #[test]
    fn a_read_that_runs_out_of_time_leaves_the_stream_whole() {
        let (mut near, mut far) = timed_pair(Duration::from_millis(50));
        let mut buffer = [0_u8; 16];
        let started = Instant::now();
        let error = near.read(&mut buffer).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(started.elapsed() >= Duration::from_millis(50));

        near.timeout = Duration::from_secs(5);
        far.write_all(b"fill").unwrap();
        assert_eq!(near.read(&mut buffer).unwrap(), 4);
        assert_eq!(&buffer[..4], b"fill");
        drop(far);
        assert_eq!(near.read(&mut buffer).unwrap(), 0, "the end of the stream");
    }

    #[test]
    fn a_read_returns_as_soon_as_something_arrives() {
        let (mut near, mut far) = timed_pair(Duration::from_secs(30));
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            far.write_all(b"fill").unwrap();
            far
        });
        let started = Instant::now();
        assert_eq!(near.read(&mut [0; 16]).unwrap(), 4);
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(sender.join().unwrap());
    }

    #[test]
    fn a_write_nobody_reads_runs_out_of_time() {
        let (mut near, _far) = timed_pair(Duration::from_millis(50));
        let block = vec![0_u8; 1 << 20];
        let error = (0..1000)
            .find_map(|_| near.write(&block).err())
            .expect("the buffers between the two fill up");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn a_time_out_may_be_very_long_but_not_zero() {
        let (mut near, mut far) = timed_pair(Duration::from_secs(5));
        let error = near.set_timeout(Duration::ZERO).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        near.set_timeout(Duration::MAX).unwrap();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            far.write_all(b"fill").unwrap();
            far
        });
        assert_eq!(near.read(&mut [0; 16]).unwrap(), 4);
        drop(sender.join().unwrap());
    }

    /// The far end has stopped sending, which some systems report to a poll for writing over and
    /// over although nothing can be written.
    #[test]
    fn waiting_for_a_socket_wrongly_reported_ready_does_not_spin() {
        let (near, far) = timed_pair(Duration::from_millis(200));
        far.shutdown(std::net::Shutdown::Write).unwrap();
        let attempts = std::cell::Cell::new(0);
        let error = near
            .when_ready(PollFlags::OUT, |_| -> io::Result<()> {
                attempts.set(attempts.get() + 1);
                Err(io::ErrorKind::WouldBlock.into())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(attempts.get() <= 210, "{} attempts", attempts.get());
    }

    #[test]
    fn a_server_that_never_answers_the_handshake_is_said_to() {
        let (near, _far) = timed_pair(Duration::from_millis(50));
        let error = handshake("ws://127.0.0.1:9", near).err().unwrap();
        assert_eq!(error, "the server did not answer the handshake");
    }

    /// The socket's own time-out is what must not be relied on (see [`TimedStream`]).
    #[test]
    fn a_connected_socket_never_waits_in_a_receive() {
        let (url, _release) = quiet_server();
        let network = ScriptedNetwork::new(Route::Direct);
        let (socket, _) = connect(&url, Duration::from_secs(30), &network).unwrap();
        let MaybeTlsStream::Plain(stream) = socket.get_ref() else {
            panic!("a plain connection");
        };
        let started = Instant::now();
        let error = (&stream.stream).read(&mut [0; 16]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// Many connections whose far end sends on the clock tick on which the near end's read runs
    /// out of time. With the socket's own time-out, Windows loses some of what is sent and crashes
    /// the process.
    #[test]
    #[ignore = "a race: twelve seconds with four hundred threads"]
    fn nothing_is_lost_when_data_arrives_as_a_read_runs_out_of_time() {
        const WAIT: Duration = Duration::from_millis(5);
        let until = Instant::now() + Duration::from_secs(12);
        let readers: Vec<_> = (0..200_u32)
            .map(|seed| {
                let (mut near, mut far) = timed_pair(WAIT);
                std::thread::spawn(move || {
                    let sender = std::thread::spawn(move || {
                        // The same kind of wait as the reader's, so both wake together.
                        let (mut clock, _quiet) = timed_pair(WAIT);
                        let mut next = 0_u64;
                        while Instant::now() < until {
                            let _ = clock.read(&mut [0]);
                            for _ in 0..(next as u32 ^ seed).wrapping_mul(0x9E37_79B9) % 400 {
                                std::hint::spin_loop();
                            }
                            far.write_all(&next.to_le_bytes()).unwrap();
                            next += 1;
                        }
                        next
                    });
                    let mut received = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    loop {
                        match near.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(length) => received.extend_from_slice(&buffer[..length]),
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                            Err(error) => panic!("{error}"),
                        }
                    }
                    let sent = sender.join().unwrap();
                    let expected: Vec<u8> = (0..sent).flat_map(u64::to_le_bytes).collect();
                    assert!(
                        received == expected,
                        "{sent} messages sent, not all received"
                    );
                })
            })
            .collect();
        let lost = readers
            .into_iter()
            .map(std::thread::JoinHandle::join)
            .filter(Result::is_err)
            .count();
        assert_eq!(lost, 0, "connections that lost data or failed");
    }
}
