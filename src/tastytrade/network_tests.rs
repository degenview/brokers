//! The application decides how the network is reached (a proxy, its own name lookup) and hands the
//! crate a [`Network`]. tastytrade's REST requests and its account stream must both go through it, to
//! tastytrade's own hosts, and never around it.

use std::io::{self, Read};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::fake::{TastytradeExchange, credentials};
use super::{Tastytrade, TastytradeSandbox};
use crate::adapter::{Broker, Env, SystemClock};
use crate::net::{Network, Proxy, ProxyProtocol, Route};
use crate::testing::conformance::Exchange;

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
        // tastytrade's own names are not found, so nothing can leave; any other name (a local proxy,
        // the fake exchange) is left to the system.
        (host.ends_with("tastyworks.com")).then(|| Err(io::Error::from(io::ErrorKind::NotFound)))
    }
}

#[test]
fn rest_requests_ask_the_network_for_the_route_and_the_lookup_of_their_own_host() {
    for (broker, host) in [
        (&Tastytrade as &dyn Broker, "api.tastyworks.com"),
        (&TastytradeSandbox, "api.cert.tastyworks.com"),
    ] {
        let network = Arc::new(Recording::default());
        let env = Env::default().with_network(network.clone());
        let error = broker
            .connect(&credentials(), &env)
            .err()
            .expect("no network");
        assert!(!format!("{error:?}").contains(super::fake::REFRESH_TOKEN));
        let routes = network.routes.lock().unwrap().clone();
        assert!(
            routes
                .iter()
                .any(|url| url.starts_with(&format!("https://{host}"))),
            "{routes:?}"
        );
        let lookups = network.lookups.lock().unwrap().clone();
        assert!(!lookups.is_empty(), "the application's resolver is asked");
        assert!(lookups.iter().all(|h| h == host), "{lookups:?}");
    }
}

#[test]
fn rest_requests_go_through_a_proxy_when_the_network_names_one() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(String::new()));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread = {
        let seen = Arc::clone(&seen);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            // A read is tried again after a failure, so every attempt is answered the same way:
            // by closing, which is all that is wanted here.
            for attempt in 0..8 {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut got = Vec::new();
                let mut buffer = [0_u8; 256];
                while !got.windows(2).any(|w| w == b"\r\n") {
                    match socket.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => got.extend_from_slice(&buffer[..n]),
                    }
                }
                if attempt == 0 {
                    *seen.lock().unwrap() = String::from_utf8_lossy(&got).into_owned();
                }
                if done.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
            }
        })
    };
    let network = Arc::new(Recording::default());
    *network.route.lock().unwrap() = Some(Route::Proxy(Proxy::new(
        ProxyProtocol::Http,
        "127.0.0.1",
        port,
    )));
    let env = Env::default().with_network(network.clone());
    assert!(Tastytrade.connect(&credentials(), &env).is_err());
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    // Wake the thread if it is still waiting for a further attempt.
    let _ = TcpStream::connect(("127.0.0.1", port));
    thread.join().unwrap();
    let request = seen.lock().unwrap().clone();
    assert!(
        request.starts_with("CONNECT api.tastyworks.com:443"),
        "the tunnel is to tastytrade's own host: {request:?}"
    );
    // The name is the proxy's to look up, and was not looked up here.
    assert!(
        !network
            .lookups
            .lock()
            .unwrap()
            .iter()
            .any(|h| h == "api.tastyworks.com"),
        "{:?}",
        network.lookups.lock().unwrap()
    );
}

#[test]
fn the_account_stream_dials_through_the_network_to_its_own_host() {
    for (broker, host) in [
        (&Tastytrade as &dyn Broker, "streamer.tastyworks.com"),
        (&TastytradeSandbox, "streamer.cert.tastyworks.com"),
    ] {
        let exchange = TastytradeExchange::start();
        let network = Arc::new(Recording::default());
        // REST goes to the fake exchange; the stream keeps its real address.
        let env = Env::default()
            .with_clock(Arc::new(SystemClock))
            .with_loopback_base_url(exchange.rest.url())
            .with_network(network.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(Duration::from_millis(1));
        let connection = broker.connect(&exchange.credentials(), &env).unwrap();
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
            Some(format!("{host}:443").as_str())
        );
        assert!(
            network
                .routes
                .lock()
                .unwrap()
                .iter()
                .any(|url| *url == format!("wss://{host}"))
        );
    }
}
