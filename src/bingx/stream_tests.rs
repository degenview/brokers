//! The account stream against the fake WebSocket server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Bingx;
use super::fake::{BingxExchange, FakeBingx, FakeStream, SECRET_KEY, credentials};
use crate::adapter::{Broker, Connection, Env, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderKind, OrderStatus, ProductId, Side, TimeInForce,
};
use crate::net::{Network, Proxy, ProxyProtocol, Route};
use crate::testing::network::ScriptedNetwork;
use serde_json::json;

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
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if ready(&self.events()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}; saw {:?}", self.events());
    }
}

fn connection(rest: &FakeBingx, stream: &FakeStream) -> Box<dyn Connection> {
    connection_with(rest, stream, StreamTiming::fast(), None)
}

fn connection_with(
    rest: &FakeBingx,
    stream: &FakeStream,
    timing: StreamTiming,
    network: Option<Arc<dyn Network>>,
) -> Box<dyn Connection> {
    let mut env = Env::default()
        .with_loopback_base_url(rest.url())
        .with_loopback_ws_url(stream.url.clone())
        .with_stream_timing(timing)
        .with_request_gap(Duration::from_millis(1));
    if let Some(network) = network {
        env = env.with_network(network);
    }
    Bingx.connect(&credentials(), &env).unwrap()
}

fn connected_count(events: &[StreamEvent]) -> usize {
    events
        .iter()
        .filter(|e| **e == StreamEvent::Connected)
        .count()
}

fn disconnected(events: &[StreamEvent]) -> bool {
    events
        .iter()
        .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
}

/// A report in the shape of BingX's documentation.
fn report(id: i64, client: &str, status: &str, filled: &str) -> serde_json::Value {
    json!({"e": "executionReport", "E": 1_700_000_000_000_i64, "s": "BTC-USDT", "S": "BUY",
        "o": "LIMIT", "q": 0.001, "p": 90000.0, "x": "TRADE", "X": status, "i": id, "C": client,
        "l": 0, "z": filled.parse::<f64>().unwrap(), "L": 0, "n": 0, "N": "USDT", "Z": 0, "Y": 0,
        "Q": 0, "T": 1_700_000_000_000_i64})
}

fn subscriptions(stream: &FakeStream) -> Vec<serde_json::Value> {
    stream
        .requests()
        .into_iter()
        .filter(|request| request["reqType"] == "sub")
        .collect()
}

#[test]
fn the_stream_subscribes_to_the_orders_and_says_connected_before_any_order() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    exchange
        .stream
        .push(&report(5, "cid", "PARTIALLY_FILLED", "0.0004"));
    sink.wait_for("the order", |e| {
        e.iter().any(|e| matches!(e, StreamEvent::Orders { .. }))
    });
    let events = sink.events();
    assert_eq!(events[0], StreamEvent::Connected);
    let StreamEvent::Orders { orders, snapshot } = events.last().unwrap() else {
        panic!("the last event is the order");
    };
    assert!(!snapshot, "BingX sends no snapshot");
    assert_eq!(orders[0].id.as_str(), "BTC-USDT:5");
    assert_eq!(orders[0].status, OrderStatus::Open);
    assert_eq!(orders[0].filled_size.to_string(), "0.0004");

    // One subscription, to the spot orders alone, and the key is only in the address.
    let subscribed = subscriptions(&exchange.stream);
    assert_eq!(subscribed.len(), 1);
    assert_eq!(subscribed[0]["dataType"], "spot.executionReport");
    assert!(
        !exchange.stream.requests()[0]
            .to_string()
            .contains(SECRET_KEY)
    );
    let keys = exchange.stream.keys_seen();
    assert_eq!(keys.len(), 1);
    assert!(keys[0].starts_with("fakeListenKey"), "{keys:?}");
    handle.stop();
}

#[test]
fn the_heartbeat_is_answered_with_its_own_id_and_a_quiet_account_stays_connected() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    // Longer than the silence limit (three times the fast timing's 600 ms would be 1.8 s), with
    // nothing to say but the server's pings.
    std::thread::sleep(Duration::from_millis(2200));
    let events = sink.events();
    assert_eq!(events, [StreamEvent::Connected], "{events:?}");
    assert_eq!(exchange.stream.connections(), 1);
    assert!(exchange.stream.pongs() >= 5, "{}", exchange.stream.pongs());
    let pong = exchange
        .stream
        .requests()
        .into_iter()
        .find(|r| r.get("pong").is_some())
        .unwrap();
    assert_eq!(pong["pong"], "fake-ping-1");
    assert_eq!(pong["time"], "2026-12-22T22:25:53.437+0800");
    handle.stop();
}

#[test]
fn an_expired_key_ends_the_session_and_the_next_one_gets_a_new_key() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    exchange.stream.reject_keys(true);
    exchange.stream.drop_connections();
    sink.wait_for("the refusal", disconnected);
    exchange.stream.reject_keys(false);
    sink.wait_for("a new connection", |e| connected_count(e) == 2);
    let keys = exchange.stream.keys_seen();
    assert!(keys.len() >= 2);
    assert!(keys.windows(2).all(|pair| pair[0] != pair[1]), "{keys:?}");
    let reasons: Vec<String> = sink
        .events()
        .into_iter()
        .filter_map(|e| match e {
            StreamEvent::Disconnected { reason } => Some(reason),
            _ => None,
        })
        .collect();
    assert!(
        reasons.iter().all(|r| !r.contains("fakeListenKey")),
        "{reasons:?}"
    );
    handle.stop();
}

#[test]
fn a_dropped_connection_is_reported_and_connects_again_with_a_new_key() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    exchange.stream.drop_connections();
    sink.wait_for("the drop and a new connection", |e| {
        connected_count(e) == 2 && disconnected(e)
    });
    let keys = exchange.stream.keys_seen();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    assert_eq!(subscriptions(&exchange.stream).len(), 2);
    handle.stop();
}

#[test]
fn the_key_is_extended_while_the_stream_is_up_and_never_deleted() {
    let exchange = BingxExchange::start();
    // The extension comes every 90 silence limits: with a short one it comes within seconds.
    let timing = StreamTiming {
        read_timeout: Duration::from_millis(10),
        max_silence: Duration::from_millis(20),
        backoff_initial: Duration::from_millis(30),
        backoff_max: Duration::from_millis(120),
    };
    exchange.stream.ping_every(Duration::from_millis(10));
    let sink = Arc::new(Collector::default());
    let mut handle = connection_with(&exchange.rest, &exchange.stream, timing, None)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) >= 1);
    let started = Instant::now();
    while exchange.rest.with_state(|s| s.keys_extended.is_empty()) {
        assert!(started.elapsed() < Duration::from_secs(8), "no extension");
        std::thread::sleep(Duration::from_millis(20));
    }
    let keys = exchange.stream.keys_seen();
    let extended = exchange.rest.with_state(|s| s.keys_extended.clone());
    assert!(keys.contains(&extended[0]), "{keys:?} {extended:?}");
    let methods: Vec<String> = exchange
        .rest
        .with_state(|s| s.requests_seen.clone())
        .into_iter()
        .filter(|r| r.contains("userDataStream"))
        .collect();
    assert!(
        methods.iter().all(|m| !m.starts_with("DELETE")),
        "{methods:?}"
    );
    // An extension answered with the status alone is an extension: the stream goes on.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !sink.events().iter().any(|event| matches!(
            event,
            StreamEvent::Disconnected { reason } if reason.contains("extend")
        )),
        "the stream was dropped over the extension"
    );
    handle.stop();
}

#[test]
fn a_dead_feed_is_noticed_and_replaced() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    exchange.stream.go_silent(true);
    sink.wait_for("the silence to be noticed", disconnected);
    exchange.stream.go_silent(false);
    sink.wait_for("a new connection", |e| connected_count(e) == 2);
    handle.stop();
}

#[test]
fn a_subscription_that_is_never_answered_is_never_called_connected() {
    let exchange = BingxExchange::start();
    exchange.stream.go_silent(true);
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("the failure", disconnected);
    assert_eq!(connected_count(&sink.events()), 0);
    handle.stop();
}

#[test]
fn a_key_that_cannot_be_had_ends_the_session_without_leaking_it() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let connection = connection(&exchange.rest, &exchange.stream);
    exchange.rest.with_state(|s| s.revoked = true);
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    sink.wait_for("the failure", disconnected);
    assert_eq!(exchange.stream.connections(), 0, "no socket without a key");
    assert_eq!(connected_count(&sink.events()), 0);
    handle.stop();
}

#[test]
fn junk_between_events_is_ignored() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
        .open_stream(sink.clone())
        .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    exchange.stream.push_raw("not json at all");
    exchange.stream.push_raw(r#"{"surprise":true}"#);
    exchange
        .stream
        .push_raw(r#"{"code":0,"dataType":"spot.account.update","data":{"E":1}}"#);
    exchange.stream.push(&report(8, "cid", "NEW", "0"));
    sink.wait_for("the order after the junk", |e| {
        e.iter().any(|e| matches!(e, StreamEvent::Orders { .. }))
    });
    assert_eq!(connected_count(&sink.events()), 1, "nothing was dropped");
    assert_eq!(sink.events().len(), 2);
    handle.stop();
}

#[test]
fn stopping_returns_promptly_and_a_reconnect_request_connects_again_at_once() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange.rest, &exchange.stream)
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
    let exchange = BingxExchange::start();
    let network = Arc::new(ScriptedNetwork::new(Route::Direct));
    let sink = Arc::new(Collector::default());
    let mut handle = connection_with(
        &exchange.rest,
        &exchange.stream,
        StreamTiming::fast(),
        Some(network.clone() as Arc<dyn Network>),
    )
    .open_stream(sink.clone())
    .unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    network.set_route(Route::Proxy(Proxy::new(
        ProxyProtocol::Http,
        "proxy.example",
        3128,
    )));
    sink.wait_for("the route change to be noticed", disconnected);
    handle.stop();
}

#[test]
fn what_the_rest_calls_change_is_announced_on_the_stream_like_bingx_does() {
    let exchange = BingxExchange::start();
    exchange.announce_rest_changes();
    let sink = Arc::new(Collector::default());
    let connection = connection(&exchange.rest, &exchange.stream);
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    let draft = OrderDraft {
        product: ProductId::new("BTC-USDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.001".parse().unwrap(),
            price: "80000.00".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let placed = connection
        .place(&draft, &ClientOrderId::new("announce_1"))
        .unwrap();
    let statuses = |sink: &Collector| -> Vec<OrderStatus> {
        sink.events()
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Orders { orders, .. } => Some(orders),
                _ => None,
            })
            .flatten()
            .filter(|o| o.id == placed.order_id)
            .map(|o| o.status)
            .collect()
    };
    sink.wait_for("the new order", |_| !statuses(&sink).is_empty());
    assert_eq!(statuses(&sink)[0], OrderStatus::Open);
    connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .unwrap();
    sink.wait_for("the cancelled order", |_| {
        statuses(&sink).contains(&OrderStatus::Cancelled)
    });
    handle.stop();
}

#[test]
fn the_rest_fake_is_silent_on_the_stream_until_asked_to_announce() {
    let exchange = BingxExchange::start();
    let sink = Arc::new(Collector::default());
    let connection = connection(&exchange.rest, &exchange.stream);
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    let draft = OrderDraft {
        product: ProductId::new("BTC-USDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.001".parse().unwrap(),
            price: "80000.00".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    connection
        .place(&draft, &ClientOrderId::new("quiet_1"))
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        sink.events()
            .iter()
            .all(|e| !matches!(e, StreamEvent::Orders { .. }))
    );
    handle.stop();
}
