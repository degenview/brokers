//! The account stream against the fake WebSocket server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Pionex;
use super::fake::{API_KEY, PionexExchange, SECRET_KEY, credentials};
use crate::adapter::{Broker, Connection, Env, StreamHandle, StreamTiming};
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
    fn count(&self, wanted: impl Fn(&StreamEvent) -> bool) -> usize {
        self.0.lock().unwrap().iter().filter(|e| wanted(e)).count()
    }

    fn connected(&self) -> usize {
        self.count(|event| *event == StreamEvent::Connected)
    }

    fn gaps(&self) -> usize {
        self.count(|event| *event == StreamEvent::Gap)
    }

    fn reasons(&self) -> Vec<String> {
        let events = self.0.lock().unwrap();
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Disconnected { reason } => Some(reason.clone()),
                _ => None,
            })
            .collect()
    }

    fn statuses(&self) -> Vec<OrderStatus> {
        let events = self.0.lock().unwrap();
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Orders { orders, .. } => Some(orders),
                _ => None,
            })
            .flatten()
            .map(|order| order.status)
            .collect()
    }
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Setup {
    exchange: PionexExchange,
    connection: Box<dyn Connection>,
    sink: Arc<Collector>,
}

impl Setup {
    fn new() -> Self {
        Self::with(None)
    }

    fn with(network: Option<Arc<dyn Network>>) -> Self {
        let exchange = PionexExchange::start();
        let mut env = Env::default()
            .with_loopback_base_url(exchange.rest.url())
            .with_loopback_ws_url(exchange.stream.url.clone())
            .with_stream_timing(StreamTiming::fast())
            .with_request_gap(Duration::from_millis(1));
        if let Some(network) = network {
            env = env.with_network(network);
        }
        let connection = Pionex.connect(&credentials(), &env).unwrap();
        Self {
            exchange,
            connection,
            sink: Arc::new(Collector::default()),
        }
    }

    fn open(&self) -> StreamHandle {
        self.connection.open_stream(self.sink.clone()).unwrap()
    }

    fn open_and_wait(&self) -> StreamHandle {
        let handle = self.open();
        wait_for("connected", || self.sink.connected() == 1);
        handle
    }

    fn place(&self, market: &str, client: &str) -> crate::model::types::OrderId {
        let draft = OrderDraft {
            product: ProductId::new(market),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: "0.01".parse().unwrap(),
                price: "1000".parse().unwrap(),
                tif: TimeInForce::GoodTilCancelled,
                post_only: false,
            },
        };
        self.connection
            .place(&draft, &ClientOrderId::new(client))
            .unwrap()
            .order_id
    }
}

#[test]
fn the_address_is_signed_and_the_markets_in_use_are_followed_before_it_is_connected() {
    let setup = Setup::new();
    setup.place("ETH_USDT", "c-1");
    let mut handle = setup.open_and_wait();
    let target = setup.exchange.stream.targets().remove(0);
    assert!(target.starts_with(&format!("/ws?key={API_KEY}&timestamp=")));
    assert!(!target.contains(SECRET_KEY));
    let sent = setup.exchange.stream.requests();
    assert_eq!(sent[0], json!({"op": "SUBSCRIBE", "topic": "BALANCE"}));
    assert_eq!(setup.exchange.stream.followed(), ["ETH_USDT"]);
    assert_eq!(setup.sink.gaps(), 0);
    handle.stop();
}

#[test]
fn an_order_s_life_is_reported_and_a_market_met_later_is_followed_from_then_on() {
    let setup = Setup::new();
    setup.exchange.announce_rest_changes();
    let mut handle = setup.open_and_wait();
    let id = setup.place("BTC_USDT", "c-1");
    wait_for("the new order", || {
        setup.sink.statuses().contains(&OrderStatus::Open)
    });
    // What it did before it was followed was not reported: the account is read again.
    assert!(setup.sink.gaps() >= 1);
    assert_eq!(setup.exchange.stream.followed(), ["BTC_USDT"]);
    setup.connection.cancel(&[id]).unwrap();
    wait_for("the cancelled order", || {
        setup.sink.statuses().last() == Some(&OrderStatus::Cancelled)
    });
    assert_eq!(setup.sink.connected(), 1);
    handle.stop();
}

#[test]
fn an_order_made_elsewhere_in_an_unknown_market_shows_as_a_gap() {
    let setup = Setup::new();
    let mut handle = setup.open_and_wait();
    // The balances alone say that something froze 30 USDT.
    setup.exchange.stream.push(
        &json!({"topic": "BALANCE", "data": {"balances": [{"coin": "USDT", "free": "9970",
            "frozen": "30"}], "timestamp": 1}, "timestamp": 1}),
    );
    wait_for("the gap", || setup.sink.gaps() == 1);
    handle.stop();
}

#[test]
fn a_market_that_cannot_be_followed_does_not_keep_the_stream_from_connecting() {
    let setup = Setup::new();
    setup.place("ETH_USDT", "c-1");
    setup.place("BTC_USDT", "c-2");
    setup.exchange.stream.refuse_market("BTC_USDT");
    let mut handle = setup.open_and_wait();
    assert_eq!(setup.exchange.stream.followed().len(), 2);
    assert_eq!(setup.exchange.stream.connections(), 1);
    handle.stop();
}

#[test]
fn a_quiet_account_stays_connected_on_the_heartbeat_alone() {
    let setup = Setup::new();
    let mut handle = setup.open_and_wait();
    // Longer than the silence limit (three times the fast timing's 600 ms).
    std::thread::sleep(Duration::from_millis(2200));
    assert_eq!(setup.exchange.stream.connections(), 1);
    assert!(setup.sink.reasons().is_empty());
    let pongs = setup
        .exchange
        .stream
        .requests()
        .iter()
        .filter(|request| request["op"] == "PONG" && request["timestamp"].is_i64())
        .count();
    assert!(pongs >= 5, "{pongs}");
    handle.stop();
}

#[test]
fn a_dead_feed_and_a_dropped_one_are_replaced_with_a_new_signature() {
    let setup = Setup::new();
    let mut handle = setup.open_and_wait();
    setup.exchange.stream.go_silent(true);
    wait_for("the silence to be noticed", || {
        !setup.sink.reasons().is_empty()
    });
    setup.exchange.stream.go_silent(false);
    wait_for("a new connection", || setup.sink.connected() == 2);
    setup.exchange.stream.drop_connections();
    wait_for("another", || setup.sink.connected() == 3);
    let targets = setup.exchange.stream.targets();
    assert!(targets.windows(2).all(|pair| pair[0] != pair[1]));
    handle.stop();
}

#[test]
fn a_refused_sign_in_is_named_shows_no_signature_and_is_tried_again() {
    let setup = Setup::new();
    setup.exchange.stream.refuse_sign_in(true);
    let mut handle = setup.open();
    wait_for("the refusal", || !setup.sink.reasons().is_empty());
    assert_eq!(setup.sink.connected(), 0);
    let reason = setup.sink.reasons().remove(0);
    assert!(reason.contains("refused the sign-in"), "{reason}");
    setup.exchange.stream.refuse_sign_in(false);
    wait_for("connected", || setup.sink.connected() == 1);
    handle.stop();
}

#[test]
fn a_reconnect_and_a_stop_are_prompt() {
    let setup = Setup::new();
    let mut handle = setup.open_and_wait();
    handle.reconnect();
    wait_for("the second connection", || setup.sink.connected() == 2);
    let started = Instant::now();
    handle.stop();
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_route_that_changes_drops_the_socket() {
    let network = Arc::new(ScriptedNetwork::new(Route::Direct));
    let setup = Setup::with(Some(network.clone()));
    let mut handle = setup.open_and_wait();
    network.set_route(Route::Proxy(Proxy::new(
        ProxyProtocol::Http,
        "proxy.example",
        3128,
    )));
    wait_for("the route change to be noticed", || {
        !setup.sink.reasons().is_empty()
    });
    handle.stop();
}
