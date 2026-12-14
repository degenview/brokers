//! The account stream against the fake WebSocket server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Kraken;
use super::fake::{
    FakeOrder, KrakenExchange, PRIVATE_KEY, canceled_event, create_event, credentials,
    filled_event, new_event, trade_event,
};
use crate::adapter::{Broker, Connection, Env, StreamTiming};
use crate::error::ErrorKind;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::OrderStatus;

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

fn connection(exchange: &KrakenExchange) -> Box<dyn Connection> {
    Kraken
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(exchange.rest.url())
                .with_loopback_ws_url(exchange.stream.url.clone())
                .with_stream_timing(StreamTiming::fast())
                .with_request_gap(Duration::from_millis(1)),
        )
        .unwrap()
}

fn connected_count(events: &[StreamEvent]) -> usize {
    events
        .iter()
        .filter(|e| **e == StreamEvent::Connected)
        .count()
}

fn orders_in(events: &[StreamEvent]) -> Vec<crate::model::types::LiveOrder> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Orders { orders, .. } => Some(orders.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn open_order(n: u32) -> FakeOrder {
    FakeOrder::limit(
        &format!("OFAKE{n:02}-AAAAA-BBBBBB"),
        &format!("{n:08x}-1111-4222-8333-444444444444"),
        "0.001",
        "90000.0",
    )
}

#[test]
fn subscribing_needs_a_token_and_connected_comes_only_after_the_acknowledgement() {
    let exchange = KrakenExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    assert_eq!(sink.events()[0], StreamEvent::Connected);

    let requests = exchange.stream.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "subscribe");
    assert_eq!(requests[0]["params"]["channel"], "executions");
    assert_eq!(requests[0]["params"]["snap_orders"], true);
    let token = requests[0]["params"]["token"].as_str().unwrap().to_owned();
    assert_eq!(exchange.rest.with_state(|s| s.tokens.clone()), [token]);
    assert!(!requests[0].to_string().contains(PRIVATE_KEY));
    handle.stop();
}

#[test]
fn a_refused_subscription_is_never_called_connected() {
    let exchange = KrakenExchange::start();
    exchange.stream.refuse_subscriptions(true);
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("the failure", |e| {
        e.iter()
            .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
    });
    assert_eq!(connected_count(&sink.events()), 0);
    handle.stop();
}

#[test]
fn the_snapshot_of_open_orders_arrives_marked_as_one() {
    let exchange = KrakenExchange::start();
    exchange.rest.with_state(|s| s.orders.push(open_order(1)));
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("the snapshot", |e| {
        e.iter()
            .any(|e| matches!(e, StreamEvent::Orders { snapshot: true, .. }))
    });
    let orders = orders_in(&sink.events());
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].id.as_str(), "OFAKE01-AAAAA-BBBBBB");
    assert_eq!(orders[0].product.as_str(), "BTC/USD");
    assert_eq!(orders[0].status, OrderStatus::Open);
    handle.stop();
}

#[test]
fn a_fill_and_the_end_of_an_order_arrive_as_partial_updates_that_are_merged() {
    let exchange = KrakenExchange::start();
    let order = open_order(1);
    exchange.rest.with_state(|s| s.orders.push(order.clone()));
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("the snapshot", |e| !orders_in(e).is_empty());

    exchange
        .stream
        .push_update(&[trade_event(&order.txid, "0.0004", "0.0004", "USD")]);
    sink.wait_for("the partial fill", |e| {
        orders_in(e)
            .iter()
            .any(|o| o.filled_size.to_string() == "0.0004")
    });
    let partial = orders_in(&sink.events()).pop().unwrap();
    assert_eq!(partial.status, OrderStatus::Open);
    assert_eq!(
        partial.size,
        Some(crate::model::types::OrderSize::Base(
            "0.001".parse().unwrap()
        ))
    );
    assert_eq!(
        partial.limit_price,
        Some("90000.0".parse().unwrap()),
        "kept from before"
    );

    exchange
        .stream
        .push_update(&[filled_event(&order.txid, "0.001")]);
    sink.wait_for("the fill", |e| {
        orders_in(e).iter().any(|o| o.status == OrderStatus::Filled)
    });
    assert_eq!(connected_count(&sink.events()), 1);
    assert!(!sink.events().contains(&StreamEvent::Gap));
    handle.stop();
}

#[test]
fn a_cancellation_arrives_with_its_reason() {
    let exchange = KrakenExchange::start();
    let order = open_order(1);
    exchange.rest.with_state(|s| s.orders.push(order.clone()));
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("the snapshot", |e| !orders_in(e).is_empty());
    exchange.stream.push_update(&[canceled_event(&order.txid)]);
    sink.wait_for("the cancellation", |e| {
        orders_in(e)
            .iter()
            .any(|o| o.status == OrderStatus::Cancelled)
    });
    handle.stop();
}

#[test]
fn an_order_the_stream_never_heard_the_whole_of_asks_for_a_read_instead_of_guessing() {
    let exchange = KrakenExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    // An order placed elsewhere: only its status and id are said.
    exchange
        .stream
        .push_update(&[new_event("OELSEW-HERE0-AAAAAA")]);
    sink.wait_for("the gap", |e| e.contains(&StreamEvent::Gap));
    assert!(orders_in(&sink.events()).is_empty(), "nothing invented");
    // Told in full, it is reported.
    let full = open_order(2);
    exchange
        .stream
        .push_update(&[create_event(&full, "new", "new")]);
    sink.wait_for("the order", |e| !orders_in(e).is_empty());
    handle.stop();
}

#[test]
fn a_dropped_connection_is_reported_and_reconnected_with_a_fresh_token() {
    let exchange = KrakenExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    exchange.stream.drop_connections();
    sink.wait_for("the drop and a new connection", |e| {
        connected_count(e) == 2
            && e.iter()
                .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
    });
    let requests = exchange.stream.requests();
    assert_eq!(requests.len(), 2, "each connection subscribes anew");
    let tokens = exchange.rest.with_state(|s| s.tokens.clone());
    assert_eq!(tokens.len(), 2, "a token is made for each connection");
    assert_ne!(tokens[0], tokens[1]);
    assert_eq!(requests[1]["params"]["token"], tokens[1].as_str());
    handle.stop();
}

#[test]
fn a_quiet_account_stays_connected_on_the_servers_heartbeats() {
    let exchange = KrakenExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    // Longer than twice the fast timing's silence limit, with nothing to say but heartbeats.
    std::thread::sleep(Duration::from_millis(1600));
    assert_eq!(sink.events(), [StreamEvent::Connected]);
    assert_eq!(exchange.stream.connections(), 1);
    handle.stop();
}

/// Kraken is not known to send heartbeats on the private channel, so a quiet account must not
/// depend on them: the adapter asks, and the answer is what shows the connection alive.
#[test]
fn a_quiet_account_stays_connected_without_any_heartbeat_by_asking_for_a_pong() {
    let exchange = KrakenExchange::start();
    exchange.stream.stop_heartbeats();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    std::thread::sleep(Duration::from_millis(1600));
    assert_eq!(sink.events(), [StreamEvent::Connected]);
    assert_eq!(
        exchange.stream.connections(),
        1,
        "one connection the whole time"
    );
    let pings = exchange
        .stream
        .requests()
        .iter()
        .filter(|r| r["method"] == "ping")
        .count();
    assert!(pings >= 2, "it asked while quiet, not before: {pings}");
    handle.stop();
}

#[test]
fn a_feed_that_loses_its_heartbeat_is_noticed_and_replaced() {
    let exchange = KrakenExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    exchange.stream.go_silent(true);
    sink.wait_for("the silence to be noticed", |e| {
        e.iter()
            .any(|e| matches!(e, StreamEvent::Disconnected { .. }))
    });
    exchange.stream.go_silent(false);
    sink.wait_for("a new connection", |e| connected_count(e) == 2);
    handle.stop();
}

#[test]
fn junk_between_events_and_other_channels_are_ignored() {
    let exchange = KrakenExchange::start();
    let order = open_order(1);
    exchange.rest.with_state(|s| s.orders.push(order.clone()));
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("the snapshot", |e| !orders_in(e).is_empty());
    exchange.stream.push_raw("not json at all");
    exchange.stream.push_raw(r#"{"surprise":true}"#);
    exchange
        .stream
        .push_raw(r#"{"channel":"status","type":"update","data":[{"system":"maintenance"}]}"#);
    exchange.stream.push_raw(r#"{"method":"pong"}"#);
    exchange
        .stream
        .push_update(&[trade_event(&order.txid, "0.0004", "0.0004", "USD")]);
    sink.wait_for("the order after the junk", |e| {
        orders_in(e)
            .iter()
            .any(|o| o.filled_size.to_string() == "0.0004")
    });
    assert_eq!(connected_count(&sink.events()), 1, "nothing was dropped");
    handle.stop();
}

#[test]
fn without_the_websocket_permission_there_is_no_stream_and_no_token_asked_for() {
    let exchange = KrakenExchange::start();
    exchange
        .rest
        .with_state(|s| s.permissions.retain(|p| p != "create-ws-token"));
    let sink = Arc::new(Collector::default());
    let Err(error) = connection(&exchange).open_stream(sink) else {
        panic!("a stream without the permission");
    };
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(exchange.stream.connections(), 0);
}

#[test]
fn stopping_returns_promptly_and_a_reconnect_request_connects_again_at_once() {
    let exchange = KrakenExchange::start();
    let sink = Arc::new(Collector::default());
    let mut handle = connection(&exchange).open_stream(sink.clone()).unwrap();
    sink.wait_for("connected", |e| connected_count(e) == 1);
    handle.reconnect();
    sink.wait_for("the second connection", |e| connected_count(e) == 2);
    let started = Instant::now();
    handle.stop();
    assert!(started.elapsed() < Duration::from_secs(2));
}
