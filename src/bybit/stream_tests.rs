//! The account stream against the fake WebSocket server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Bybit;
use super::fake::{FakeBybit, FakeStream, SECRET_KEY, credentials, order_push};
use crate::adapter::{Broker, Connection, Env, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::OrderStatus;
use crate::net::{Network, Proxy, ProxyProtocol, Route};
use crate::testing::network::ScriptedNetwork;

#[derive(Default)]
struct Collector(Mutex<Vec<StreamEvent>>);

impl EventSink for Collector {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Collector {
    fn events(&self) -> Vec<StreamEvent> {
        self.0.lock().unwrap().clone()
    }

    fn wait_for(&self, what: &str, mut ready: impl FnMut(&[StreamEvent]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if ready(&self.events()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}; saw {:?}", self.events());
    }
}

fn connection(rest: &FakeBybit, stream: &FakeStream) -> Box<dyn Connection> {
    connection_via(rest, stream, None)
}

fn connection_via(
    rest: &FakeBybit,
    stream: &FakeStream,
    network: Option<Arc<dyn Network>>,
) -> Box<dyn Connection> {
    let mut env = Env::default()
        .with_loopback_base_url(rest.url())
        .with_loopback_ws_url(stream.url.clone())
        .with_stream_timing(StreamTiming::fast())
        .with_request_gap(Duration::from_millis(1));
    if let Some(network) = network {
        env = env.with_network(network);
    }
    Bybit.connect(&credentials(), &env).unwrap()
}

fn connected_count(events: &[StreamEvent]) -> usize {
    events
        .iter()
        .filter(|e| **e == StreamEvent::Connected)
        .count()
}

fn ops(stream: &FakeStream, op: &str) -> Vec<serde_json::Value> {
    stream
        .requests()
        .into_iter()
        .filter(|request| request["op"] == op)
        .collect()
}

#[test]
fn logging_in_is_signed_and_connected_comes_before_any_order() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();

    sink.wait_for("connected", |e| connected_count(e) == 1);
    stream.push(&order_push(
        "BTCUSDT",
        5,
        "cid",
        "PartiallyFilled",
        "0.0004",
    ));
    sink.wait_for("the order", |e| {
        e.iter().any(|e| matches!(e, StreamEvent::Orders { .. }))
    });

    let events = sink.events();
    assert_eq!(events[0], StreamEvent::Connected);
    let StreamEvent::Orders { orders, snapshot } = events.last().unwrap() else {
        panic!("the last event is the order");
    };
    assert!(!snapshot, "Bybit sends no snapshot");
    assert_eq!(orders[0].id.as_str(), "BTCUSDT:5");
    assert_eq!(orders[0].status, OrderStatus::Open);
    assert_eq!(orders[0].filled_size.to_string(), "0.0004");

    // One login carrying the key and a signature but never the secret, then one subscription to
    // the spot orders alone.
    let logins = ops(&stream, "auth");
    assert_eq!(logins.len(), 1);
    assert_eq!(logins[0]["args"][0], super::fake::API_KEY);
    assert!(!stream.requests()[0].to_string().contains(SECRET_KEY));
    let subscriptions = ops(&stream, "subscribe");
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions[0]["args"], serde_json::json!(["order.spot"]));
    handle.stop();
}

#[test]
fn a_quiet_account_stays_connected_on_its_own_heartbeat() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    // Longer than twice the fast timing's silence limit, with nothing to say but heartbeats.
    std::thread::sleep(Duration::from_millis(1600));
    let events = sink.events();
    assert_eq!(events, [StreamEvent::Connected], "{events:?}");
    assert_eq!(stream.connections(), 1);
    assert!(
        ops(&stream, "ping").len() >= 3,
        "the client asks the server to answer"
    );
    handle.stop();
}

#[test]
fn a_dropped_connection_is_reported_and_logs_in_again_with_a_new_signature() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    stream.drop_connections();
    sink.wait_for("the drop and a new connection", |e| {
        connected_count(e) == 2
            && e.iter()
                .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
    });
    let logins = ops(&stream, "auth");
    assert_eq!(logins.len(), 2, "each connection logs in anew");
    assert_ne!(logins[0]["args"][2], logins[1]["args"][2]);
    assert_eq!(ops(&stream, "subscribe").len(), 2);
    handle.stop();
}

#[test]
fn a_dead_feed_is_noticed_and_replaced() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    stream.go_silent(true);
    sink.wait_for("the silence to be noticed", |e| {
        e.iter()
            .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
    });
    stream.go_silent(false);
    sink.wait_for("a new connection", |e| connected_count(e) == 2);
    handle.stop();
}

#[test]
fn a_login_that_never_gets_an_answer_is_never_called_connected() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    stream.go_silent(true);
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("the failure", |e| {
        e.iter()
            .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
    });
    assert_eq!(connected_count(&sink.events()), 0);
    handle.stop();
}

#[test]
fn junk_between_events_is_ignored() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    stream.push_raw("not json at all");
    stream.push_raw(r#"{"surprise":true}"#);
    stream.push_raw(r#"{"topic":"wallet","data":[{"accountType":"UNIFIED"}]}"#);
    stream.push(&order_push("BTCUSDT", 8, "cid", "New", "0"));
    sink.wait_for("the order after the junk", |e| {
        e.iter().any(|e| matches!(e, StreamEvent::Orders { .. }))
    });
    assert_eq!(connected_count(&sink.events()), 1, "nothing was dropped");
    handle.stop();
}

#[test]
fn stopping_returns_promptly_and_a_reconnect_request_connects_again_at_once() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    handle.reconnect();
    sink.wait_for("the second connection", |e| connected_count(e) == 2);
    let started = Instant::now();
    handle.stop();
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_route_that_changes_drops_the_socket_and_the_stream_reconnects() {
    let rest = FakeBybit::start();
    let stream = FakeStream::start();
    let network = Arc::new(ScriptedNetwork::new(Route::Direct));
    let sink = Arc::new(Collector::default());
    let mut handle = connection_via(&rest, &stream, Some(network.clone() as Arc<dyn Network>))
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    network.set_route(Route::Proxy(Proxy::new(
        ProxyProtocol::Http,
        "proxy.example",
        3128,
    )));
    sink.wait_for("the route change to be noticed", |e| {
        e.iter()
            .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
    });
    handle.stop();
}
