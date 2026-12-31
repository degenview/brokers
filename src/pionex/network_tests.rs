//! The application decides how the network is reached (a proxy, its own name lookup) and hands the
//! crate a [`Network`]. Pionex's REST requests and its account stream must both go through it,
//! to Pionex's own hosts, and never around it.

use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Pionex;
use super::fake::{PionexExchange, SECRET_KEY, credentials};
use crate::adapter::{Broker, Env, SystemClock};
use crate::net::{Network, Proxy, ProxyProtocol, Route};
use crate::testing::conformance::Exchange;
use crate::testing::loopback::LoopbackServer;

/// Records what it is asked and refuses to connect anywhere.
#[derive(Default)]
struct Recording {
    route: Mutex<Option<Route>>,
    routes: Mutex<Vec<String>>,
    dials: Mutex<Vec<String>>,
    lookups: Mutex<Vec<String>>,
}

impl Network for Recording {
    fn route(&self, url: &str) -> Route {
        self.routes.lock().unwrap().push(url.to_owned());
        self.route.lock().unwrap().clone().unwrap_or(Route::Direct)
    }

    fn dial(&self, host: &str, port: u16, _timeout: Duration) -> io::Result<TcpStream> {
        self.dials.lock().unwrap().push(format!("{host}:{port}"));
        Err(io::Error::from(io::ErrorKind::ConnectionRefused))
    }

    fn resolve(
        &self,
        host: &str,
        _port: u16,
        _timeout: Duration,
    ) -> Option<io::Result<Vec<SocketAddr>>> {
        self.lookups.lock().unwrap().push(host.to_owned());
        // Pionex's own names are not found, so nothing can leave; any other name (a local
        // proxy, the fake exchange) is left to the system.
        host.ends_with("pionex.com")
            .then(|| Err(io::Error::from(io::ErrorKind::NotFound)))
    }
}

#[test]
fn rest_requests_ask_the_network_for_the_route_and_the_lookup_of_their_own_host() {
    let network = Arc::new(Recording::default());
    let env = Env::default().with_network(network.clone());
    let error = Pionex
        .connect(&credentials(), &env)
        .err()
        .expect("no network");
    assert!(!format!("{error:?}").contains(SECRET_KEY));
    let routes = network.routes.lock().unwrap().clone();
    assert!(
        routes
            .iter()
            .any(|url| url.starts_with("https://api.pionex.com")),
        "{routes:?}"
    );
    let lookups = network.lookups.lock().unwrap().clone();
    assert!(!lookups.is_empty(), "the application's resolver is asked");
    assert!(lookups.iter().all(|h| h == "api.pionex.com"), "{lookups:?}");
}

#[test]
fn rest_requests_go_through_a_proxy_when_the_network_names_one() {
    let seen = Arc::new(Mutex::new(String::new()));
    let server = {
        let seen = Arc::clone(&seen);
        // A read is tried again after a failure, so every attempt is answered the same way: by
        // closing, which is all that is wanted here.
        LoopbackServer::start(move |mut socket| {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // The request may arrive in pieces: read to the end of its first line.
            let mut got = Vec::new();
            let mut buffer = [0_u8; 256];
            while !got.windows(2).any(|w| w == b"\r\n") {
                match socket.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buffer[..n]),
                }
            }
            let mut seen = seen.lock().unwrap();
            if seen.is_empty() {
                *seen = String::from_utf8_lossy(&got).into_owned();
            }
        })
    };
    let network = Arc::new(Recording::default());
    *network.route.lock().unwrap() = Some(Route::Proxy(Proxy::new(
        ProxyProtocol::Http,
        "127.0.0.1",
        server.address().port(),
    )));
    let env = Env::default().with_network(network.clone());
    assert!(Pionex.connect(&credentials(), &env).is_err());
    let request = seen.lock().unwrap().clone();
    assert!(
        request.starts_with("CONNECT api.pionex.com:443"),
        "the tunnel is to Pionex's own host: {request:?}"
    );
    // The name is the proxy's to look up, and was not looked up here.
    assert!(
        !network
            .lookups
            .lock()
            .unwrap()
            .iter()
            .any(|h| h == "api.pionex.com"),
        "{:?}",
        network.lookups.lock().unwrap()
    );
}

#[test]
fn the_account_stream_dials_through_the_network_to_pionex_s_own_host() {
    let exchange = PionexExchange::start();
    let network = Arc::new(Recording::default());
    // REST goes to the fake exchange; the stream keeps Pionex's real address.
    let env = Env::default()
        .with_clock(Arc::new(SystemClock))
        .with_loopback_base_url(exchange.rest.url())
        .with_network(network.clone())
        .with_stream_timing(crate::adapter::StreamTiming::fast())
        .with_request_gap(Duration::from_millis(1));
    let connection = exchange
        .broker()
        .connect(&exchange.credentials(), &env)
        .unwrap();
    struct Quiet;
    impl crate::model::events::EventSink for Quiet {
        fn event(&self, _: crate::model::events::StreamEvent) {}
    }
    let mut handle = connection.open_stream(Arc::new(Quiet)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while network.dials.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.stop();
    assert_eq!(
        network.dials.lock().unwrap().first().map(String::as_str),
        Some("ws.pionex.com:443")
    );
    assert!(
        network
            .routes
            .lock()
            .unwrap()
            .iter()
            .any(|url| url.starts_with("wss://ws.pionex.com/ws?key="))
    );
}
