//! The account stream against the fake WebSocket server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Binance;
use super::fake::{FakeBinance, FakeStream, credentials, execution_report};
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

fn connection(rest: &FakeBinance, stream: &FakeStream) -> Box<dyn Connection> {
    connection_via(rest, stream, None)
}

fn connection_via(
    rest: &FakeBinance,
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
    Binance.connect(&credentials(), &env).unwrap()
}

fn connected_count(events: &[StreamEvent]) -> usize {
    events
        .iter()
        .filter(|e| **e == StreamEvent::Connected)
        .count()
}

#[test]
fn subscribing_is_signed_and_reports_connected_before_any_order() {
    let rest = FakeBinance::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();

    sink.wait_for("connected", |e| connected_count(e) == 1);
    stream.push(&execution_report(
        "BTCUSDT",
        5,
        "cid",
        "PARTIALLY_FILLED",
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
    assert!(!snapshot, "Binance sends no snapshot");
    assert_eq!(orders[0].id.as_str(), "BTCUSDT:5");
    assert_eq!(orders[0].status, OrderStatus::Open);
    assert_eq!(orders[0].filled_size.to_string(), "0.0004");

    // One subscribe request, of the kind that needs no listen key, carrying the key and a signature
    // but never the secret.
    let requests = stream.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "userDataStream.subscribe.signature");
    let sent = requests[0].to_string();
    assert!(!sent.contains(super::fake::SECRET_KEY), "{sent}");
    handle.stop();
}

#[test]
fn a_quiet_account_stays_connected_on_the_servers_pings() {
    let rest = FakeBinance::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    // Longer than twice the fast timing's silence limit, with nothing to say but pings.
    std::thread::sleep(Duration::from_millis(1600));
    let events = sink.events();
    assert_eq!(events, [StreamEvent::Connected], "{events:?}");
    assert_eq!(stream.connections(), 1);
    handle.stop();
}

#[test]
fn a_dropped_connection_is_reported_and_connected_again_with_a_new_subscription() {
    let rest = FakeBinance::start();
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
    assert_eq!(
        stream.requests().len(),
        2,
        "each connection subscribes anew"
    );
    handle.stop();
}

#[test]
fn a_dead_feed_is_noticed_and_replaced() {
    let rest = FakeBinance::start();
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
fn a_subscription_that_never_gets_an_answer_is_never_called_connected() {
    let rest = FakeBinance::start();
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
fn the_server_ending_the_subscription_reconnects() {
    let rest = FakeBinance::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    stream.push(&serde_json::json!({"e": "eventStreamTerminated", "E": 1}));
    sink.wait_for("a new connection", |e| connected_count(e) == 2);
    handle.stop();
}

#[test]
fn junk_between_events_is_ignored() {
    let rest = FakeBinance::start();
    let stream = FakeStream::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&rest, &stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    stream.push_raw("not json at all");
    stream.push_raw(r#"{"surprise":true}"#);
    stream.push(&serde_json::json!({"e": "balanceUpdate", "a": "BTC", "d": "1"}));
    stream.push(&execution_report("BTCUSDT", 8, "cid", "NEW", "0"));
    sink.wait_for("the order after the junk", |e| {
        e.iter().any(|e| matches!(e, StreamEvent::Orders { .. }))
    });
    assert_eq!(connected_count(&sink.events()), 1, "nothing was dropped");
    handle.stop();
}

#[test]
fn stopping_returns_promptly_and_a_reconnect_request_connects_again_at_once() {
    let rest = FakeBinance::start();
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
    let rest = FakeBinance::start();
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
