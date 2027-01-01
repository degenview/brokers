//! The account stream against the fake WebSocket server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Bitget;
use super::fake::{BitgetExchange, SECRET_KEY, credentials};
use crate::adapter::{Broker, Connection, Env, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{ClientOrderId, OrderDraft, OrderKind, ProductId, Side, TimeInForce};

#[derive(Default)]
struct Collector(Mutex<Vec<StreamEvent>>);

impl EventSink for Collector {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Collector {
    fn wait_for(&self, what: &str, ready: impl Fn(&[StreamEvent]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if ready(&self.0.lock().unwrap()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for {what}; saw {:?}",
            self.0.lock().unwrap()
        );
    }
}

fn connection(exchange: &BitgetExchange) -> Box<dyn Connection> {
    let env = Env::default()
        .with_loopback_base_url(exchange.rest.url())
        .with_loopback_ws_url(exchange.stream.url.clone())
        .with_stream_timing(StreamTiming::fast())
        .with_request_gap(Duration::from_millis(1));
    Bitget.connect(&credentials(), &env).expect("connect")
}

fn connected(events: &[StreamEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Connected))
        .count()
}

#[test]
fn it_logs_in_subscribes_pings_and_reports_orders() {
    let exchange = BitgetExchange::start();
    exchange.announce_rest_changes();
    let connection = connection(&exchange);
    let sink = Arc::new(Collector::default());
    let mut stream = connection.open_stream(sink.clone()).unwrap();
    sink.wait_for("the subscription", |e| connected(e) == 1);

    let requests = exchange.stream.requests();
    assert_eq!(requests[0]["op"], "login");
    assert!(!requests[0].to_string().contains(SECRET_KEY));
    assert_eq!(requests[1]["op"], "subscribe");
    assert_eq!(requests[1]["args"][0]["instType"], "UTA");
    assert_eq!(requests[1]["args"][0]["topic"], "order");

    let draft = OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.001".parse().unwrap(),
            price: "90000.00".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    connection
        .place(&draft, &ClientOrderId::new("mine"))
        .unwrap();
    sink.wait_for("the order", |events| {
        events
            .iter()
            .any(|e| matches!(e, StreamEvent::Orders { orders, .. } if orders.len() == 1))
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while exchange.stream.pings() == 0 {
        assert!(Instant::now() < deadline, "no ping was sent");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Pongs keep it alive past the silence limit.
    std::thread::sleep(StreamTiming::fast().max_silence * 4);
    assert_eq!(exchange.stream.connections(), 1);
    stream.stop();
}

#[test]
fn a_dropped_or_silent_connection_is_opened_again() {
    let exchange = BitgetExchange::start();
    let connection = connection(&exchange);
    let sink = Arc::new(Collector::default());
    let mut stream = connection.open_stream(sink.clone()).unwrap();
    sink.wait_for("the subscription", |e| connected(e) == 1);
    exchange.stream.drop_connections();
    sink.wait_for("the reconnect", |e| connected(e) == 2);
    exchange.stream.go_silent(true);
    sink.wait_for("the silence", |events| {
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Disconnected { .. }))
            .count()
            >= 2
    });
    exchange.stream.go_silent(false);
    sink.wait_for("the recovery", |e| connected(e) == 3);
    stream.stop();
}
