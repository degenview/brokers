//! Placing, changing, cancelling and finding orders, and their history and fills.

use std::time::Duration;

use rust_decimal::Decimal;

use super::Bitget;
use super::fake::{FakeBitget, FakeOrder, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderKind, OrderSize, OrderStatus, ProductId, Side, TimeInForce,
};

const CLIENT: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

fn connect(fake: &FakeBitget) -> Box<dyn Connection> {
    let env = Env::default()
        .with_loopback_base_url(fake.url())
        .with_request_gap(Duration::from_millis(1));
    Bitget.connect(&credentials(), &env).expect("connect")
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn limit() -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: d("0.001"),
            price: d("90000.00"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

fn place(connection: &dyn Connection, client: &str) -> crate::model::types::OrderId {
    connection
        .place(&limit(), &ClientOrderId::new(client))
        .expect("place")
        .order_id
}

#[test]
fn an_order_is_placed_read_and_found_by_its_client_id() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    let order = connection.order(&id).unwrap();
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.client_id, Some(ClientOrderId::new(CLIENT)));
    assert_eq!(
        fake.with_state(|s| s.orders[0].client.clone()),
        "0f8fad5bd9cb469fa16570867728950e"
    );
    let found = connection
        .find_by_client_id(&ClientOrderId::new(CLIENT), 0)
        .unwrap()
        .expect("found");
    assert_eq!(found.id, id);
    assert_eq!(connection.open_orders().unwrap().len(), 1);
}

#[test]
fn an_order_never_sent_is_not_found_and_an_unreadable_list_is_not_proof() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    let client = ClientOrderId::new(CLIENT);
    assert_eq!(connection.find_by_client_id(&client, 0).unwrap(), None);
    fake.with_state(|s| {
        s.omit_lists = vec!["/api/v3/trade/history-orders".to_owned()];
    });
    assert!(connection.find_by_client_id(&client, 0).is_err());
}

#[test]
fn an_open_limit_order_is_changed_in_place() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    let order = connection.order(&id).unwrap();
    let change = OrderChange {
        price: Some(d("89000.00")),
        size: None,
        stop_price: None,
    };
    let preview = connection.preview_edit(&order, &change).unwrap();
    assert!(preview.problems.is_empty() && preview.fees.is_some());
    connection.amend(&order, &change).unwrap();
    let changed = connection.order(&id).unwrap();
    assert_eq!(changed.limit_price, Some(d("89000.00")));
    assert_eq!(changed.size, Some(OrderSize::Base(d("0.001"))));
    // Nothing to do is said so, and nothing is sent.
    assert_eq!(
        connection.amend(&changed, &change).unwrap_err().kind,
        ErrorKind::Invalid
    );
}

#[test]
fn a_cancel_is_requested_and_one_of_an_order_that_filled_says_so() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    let first = place(connection.as_ref(), CLIENT);
    let results = connection.cancel(std::slice::from_ref(&first)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    let second = place(connection.as_ref(), "second");
    fake.set_order(second.as_str(), "filled", "0.001");
    let results = connection.cancel(&[second]).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);
}

#[test]
fn a_read_only_key_sends_nothing() {
    let fake = FakeBitget::start();
    fake.with_state(|s| s.view_only_key = true);
    let connection = connect(&fake);
    let error = connection
        .place(&limit(), &ClientOrderId::new(CLIENT))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(fake.posts_to_create(), 0);
}

fn old_order(id: i64, days_ago: i64) -> FakeOrder {
    let now = crate::adapter::Clock::now_ms(&crate::adapter::SystemClock);
    let time = now - days_ago * 24 * 60 * 60 * 1000;
    FakeOrder {
        id,
        client: format!("c{id}"),
        side: "buy".to_owned(),
        kind: "limit".to_owned(),
        price: "90000".to_owned(),
        quantity: "0.001".to_owned(),
        amount: String::new(),
        tif: "gtc".to_owned(),
        status: "filled".to_owned(),
        executed: "0.001".to_owned(),
        created_ms: time,
        updated_ms: time,
    }
}

#[test]
fn history_is_walked_window_by_window_and_page_by_page() {
    let fake = FakeBitget::start();
    // Three in the newest window, one forty days back, one seventy-five days back.
    fake.with_state(|s| {
        s.orders = vec![
            old_order(5, 1),
            old_order(4, 2),
            old_order(3, 3),
            old_order(2, 40),
            old_order(1, 75),
        ];
    });
    let connection = connect(&fake);
    let filter = HistoryFilter {
        limit: 2,
        ..HistoryFilter::default()
    };
    let mut seen = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        let page = connection
            .order_history(&filter, cursor.as_deref())
            .unwrap();
        seen.extend(page.items.iter().map(|o| o.id.as_str().to_owned()));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, ["5", "4", "3", "2", "1"]);
}

#[test]
fn fills_are_read_with_their_fee_in_the_quote_asset() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    fake.set_order(id.as_str(), "filled", "0.001");
    for order in [None, Some(id.clone())] {
        let filter = FillFilter {
            order,
            ..FillFilter::default()
        };
        let page = connection.fills(&filter, None).unwrap();
        assert_eq!(page.items.len(), 1);
        // 0.000001 BTC at 90,000.
        assert_eq!(page.items[0].fee, d("0.09"));
        assert_eq!(page.items[0].order_id, id);
    }
}

#[test]
fn an_error_that_is_not_a_known_refusal_leaves_the_order_unknown() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    for (code, expected) in [
        ("40200", ErrorKind::OutcomeUnknown),
        ("40762", ErrorKind::Rejected),
    ] {
        fake.with_state(|s| s.fail_create = Some(code.to_owned()));
        let error = connection
            .place(&limit(), &ClientOrderId::new(CLIENT))
            .unwrap_err();
        assert_eq!(error.kind, expected, "{code}");
    }
}

#[test]
fn an_order_is_found_in_history_when_this_computers_clock_is_ahead() {
    let fake = FakeBitget::start();
    fake.with_state(|s| {
        s.clock_skew_ms = -3_600_000;
        s.miss_client_lookup = true;
        let mut order = old_order(1, 0);
        order.client = CLIENT.replace('-', "");
        order.created_ms -= 3_600_000;
        s.orders = vec![order];
    });
    let connection = connect(&fake);
    let sent_ms = crate::adapter::Clock::now_ms(&crate::adapter::SystemClock);
    let found = connection.find_by_client_id(&ClientOrderId::new(CLIENT), sent_ms);
    assert!(found.unwrap().is_some());
}

#[test]
fn an_open_order_that_cannot_be_read_is_not_reported_as_never_placed() {
    let fake = FakeBitget::start();
    fake.with_state(|s| {
        s.miss_client_lookup = true;
        let mut order = old_order(1, 0);
        order.client = CLIENT.replace('-', "");
        order.status = "live".to_owned();
        order.side = String::new();
        s.orders = vec![order];
    });
    let connection = connect(&fake);
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new(CLIENT), 0)
            .is_err()
    );
}
