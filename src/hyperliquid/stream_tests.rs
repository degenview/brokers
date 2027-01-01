//! The account stream against the fake WebSocket server.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use super::Hyperliquid;
use super::fake::{ACCOUNT, API_WALLET_KEY, HyperliquidExchange, MARKET, credentials};
use crate::adapter::{Broker, Connection, StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{
    ClientOrderId, LiveOrder, OrderDraft, OrderKind, OrderSize, OrderStatus, OrderType, ProductId,
    Side,
};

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

    fn orders(&self) -> Vec<LiveOrder> {
        told(&self.0.lock().unwrap())
    }
}

/// Every order the events told of, in order.
fn told(events: &[StreamEvent]) -> Vec<LiveOrder> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Orders { orders, .. } => Some(orders.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn open(exchange: &HyperliquidExchange) -> (Box<dyn Connection>, Arc<Collector>, StreamHandle) {
    let connection = Hyperliquid
        .connect(&credentials(), &exchange.env())
        .expect("connect");
    let sink = Arc::new(Collector::default());
    let stream = connection.open_stream(sink.clone()).unwrap();
    (connection, sink, stream)
}

fn connected(events: &[StreamEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Connected))
        .count()
}

fn gaps(events: &[StreamEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Gap))
        .count()
}

fn market(size: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Base(size.parse().unwrap()),
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

#[test]
fn it_subscribes_with_the_address_alone_pings_and_reports_orders() {
    let exchange = HyperliquidExchange::start();
    exchange.announce_rest_changes();
    let (connection, sink, mut stream) = open(&exchange);
    sink.wait_for("the subscription", |e| connected(e) == 1);
    let requests = exchange.stream.requests();
    assert_eq!(
        requests[..2],
        [
            json!({"method": "subscribe", "subscription": {"type": "orderUpdates", "user": ACCOUNT}}),
            json!({"method": "subscribe", "subscription": {"type": "userFills", "user": ACCOUNT}}),
        ]
    );
    assert!(!format!("{requests:?}").contains(&API_WALLET_KEY[2..]));

    let id = ClientOrderId::new("00000000-0000-4000-8000-000000000001");
    let draft = crate::testing::conformance::Exchange::draft(&exchange);
    let placed = connection.place(&draft, &id).unwrap();
    sink.wait_for("the order", |e| !told(e).is_empty());
    let first = sink.orders().remove(0);
    assert_eq!((first.id, first.client_id), (placed.order_id, Some(id)));
    // The message does not say what kind of order it is; it was read.
    assert_eq!(first.order_type, OrderType::Limit);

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

/// The order's last state comes before its trades, and has no price until they are here.
#[test]
fn a_market_order_is_told_as_one_and_with_its_price() {
    let exchange = HyperliquidExchange::start();
    exchange.announce_rest_changes();
    let (connection, sink, mut stream) = open(&exchange);
    sink.wait_for("the subscription", |e| connected(e) == 1);
    let id = ClientOrderId::new("00000000-0000-4000-8000-000000000002");
    connection.place(&market("1"), &id).unwrap();
    sink.wait_for("the price", |e| {
        told(e)
            .last()
            .is_some_and(|o| o.average_price == Some("90016".parse().unwrap()))
    });
    for order in sink.orders() {
        // Never the bound it was sent with.
        assert_eq!(
            (order.order_type, order.limit_price),
            (OrderType::Market, None)
        );
        assert_eq!(order.status, OrderStatus::Filled);
    }
    stream.stop();
}

/// All that comes when somebody trades with a resting order is the trade.
#[test]
fn a_resting_order_that_trades_in_part_is_told_from_the_trade_alone() {
    let exchange = HyperliquidExchange::start();
    let (connection, sink, mut stream) = open(&exchange);
    sink.wait_for("the subscription", |e| connected(e) == 1);
    let id = ClientOrderId::new("00000000-0000-4000-8000-000000000003");
    let draft = crate::testing::conformance::Exchange::draft(&exchange);
    let placed = connection.place(&draft, &id).unwrap();
    connection.open_orders().unwrap();
    for filled in ["0.0004", "0.0007"] {
        exchange.rest.set_order(&placed.order_id.0, "OPEN", filled);
        // The trade may have been listed before the message about it comes.
        connection
            .fills(&crate::model::orders::FillFilter::default(), None)
            .unwrap();
        exchange.announce_last_fill();
        sink.wait_for("the partial fill", |e| {
            told(e).last().is_some_and(|order| {
                order.status == OrderStatus::Open
                    && order.filled_size == filled.parse().unwrap()
                    && order.average_price.is_some()
            })
        });
    }
    // The same trade again asks nothing and tells nothing new.
    let asked = exchange.rest.count("orderStatus");
    let before = sink.orders().len();
    exchange.announce_last_fill();
    sink.wait_for("the repeat", |e| told(e).len() > before);
    assert_eq!(exchange.rest.count("orderStatus"), asked);
    assert_eq!(gaps(&sink.0.lock().unwrap()), 0);
    stream.stop();
}

#[test]
fn past_trades_and_other_markets_are_no_news_and_what_cannot_be_read_is_read_again() {
    let exchange = HyperliquidExchange::start();
    let (_connection, sink, mut stream) = open(&exchange);
    sink.wait_for("the subscription", |e| connected(e) == 1);
    let fill = json!({"coin": MARKET, "px": "1", "sz": "1", "side": "B", "time": 1, "oid": 9,
        "tid": 1, "fee": "0", "feeToken": "USDC"});
    let order = |coin: &str, oid: u64| {
        json!([{"order": {"coin": coin, "side": "B", "limitPx": "1", "sz": "1", "origSz": "1",
            "oid": oid, "timestamp": 1}, "status": "open", "statusTimestamp": 1}])
    };
    exchange.stream.push(
        "userFills",
        &json!({"isSnapshot": true, "user": ACCOUNT, "fills": [fill]}),
    );
    exchange.stream.push("orderUpdates", &order("BTC", 5));
    exchange.stream.push("somethingNew", &json!({}));
    // An order that is not to be found yet: its kind is unknown, so everything is read again.
    exchange.stream.push("orderUpdates", &order(MARKET, 6));
    sink.wait_for("the unknown order", |e| gaps(e) == 1);
    exchange
        .stream
        .push("orderUpdates", &json!([{"order": {"coin": MARKET}}]));
    sink.wait_for("the unreadable message", |e| gaps(e) == 2);
    assert!(sink.orders().is_empty());
    stream.stop();
}

#[test]
fn a_dropped_silent_or_refusing_connection_is_opened_again() {
    let exchange = HyperliquidExchange::start();
    let (_connection, sink, mut stream) = open(&exchange);
    sink.wait_for("the subscription", |e| connected(e) == 1);
    let downs = |events: &[StreamEvent]| {
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Disconnected { .. }))
            .count()
    };
    exchange.stream.drop_connections();
    sink.wait_for("the reconnect", |e| connected(e) == 2);
    exchange.stream.go_silent(true);
    sink.wait_for("the silence", |e| downs(e) >= 2);
    exchange.stream.go_silent(false);
    sink.wait_for("the recovery", |e| connected(e) == 3);

    exchange.stream.refuse_subscriptions(true);
    exchange.stream.drop_connections();
    sink.wait_for("the refusal", |events| {
        events.iter().any(|e| {
            matches!(e, StreamEvent::Disconnected { reason } if reason.contains("refused the stream"))
        })
    });
    exchange.stream.refuse_subscriptions(false);
    sink.wait_for("the subscription after it", |e| connected(e) == 4);
    stream.stop();
}
