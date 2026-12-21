//! Previewing, placing, cancelling, amending and reading orders against the fake exchange.

use super::Bybit;
use super::fake::{FakeBybit, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, EditOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    OrderType, ProductId, Side, TimeInForce,
};

const CLIENT: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

fn connect(fake: &FakeBybit) -> Box<dyn Connection> {
    Bybit
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(fake.url())
                .with_request_gap(std::time::Duration::from_millis(1)),
        )
        .expect("connect")
}

fn d(text: &str) -> rust_decimal::Decimal {
    text.parse().unwrap()
}

fn limit(side: Side, price: &str, size: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side,
        kind: OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
    }
}

fn place(connection: &dyn Connection, client: &str) -> OrderId {
    connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new(client),
        )
        .expect("place")
        .order_id
}

fn bodies(fake: &FakeBybit, path: &str) -> Vec<serde_json::Value> {
    fake.server
        .requests()
        .into_iter()
        .filter(|r| r.path() == path)
        .map(|r| serde_json::from_str(&r.body).unwrap_or(serde_json::Value::Null))
        .collect()
}

#[test]
fn a_limit_order_goes_out_once_with_the_confirmed_digits_and_our_id() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let placed = connection
        .place(
            &limit(Side::Buy, "90000.10", "0.00100"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap();
    assert_eq!(placed.order_id.as_str(), "BTCUSDT:1");
    assert_eq!(placed.side, Side::Buy);
    let bodies = bodies(&fake, "/v5/order/create");
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0],
        serde_json::json!({"category": "spot", "symbol": "BTCUSDT", "side": "Buy",
            "isLeverage": 0, "orderFilter": "Order", "orderType": "Limit", "qty": "0.00100",
            "price": "90000.10", "timeInForce": "GTC", "orderLinkId": CLIENT})
    );
    // The signature covers the body exactly as it was sent: the fake checked it.
    let request = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == "/v5/order/create")
        .unwrap();
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert!(request.query().is_empty());
    let order = connection.order(&placed.order_id).unwrap();
    assert_eq!(order.client_id.unwrap().as_str(), CLIENT);
    assert_eq!(order.limit_price, Some(d("90000.10")));
    assert_eq!(order.status, OrderStatus::Open);
}

#[test]
fn market_orders_say_which_coin_their_size_is_in() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    for (size, unit) in [
        (OrderSize::Base(d("0.001")), "baseCoin"),
        (OrderSize::Quote(d("50")), "quoteCoin"),
    ] {
        let draft = OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side: Side::Buy,
            kind: OrderKind::Market { size },
        };
        connection
            .place(&draft, &ClientOrderId::new(format!("m-{unit}")))
            .unwrap();
        let sent = bodies(&fake, "/v5/order/create").pop().unwrap();
        assert_eq!(sent["orderType"], "Market");
        assert_eq!(sent["marketUnit"], unit);
        assert!(sent.get("price").is_none());
    }
}

#[test]
fn nothing_is_sent_by_a_key_that_cannot_trade_or_under_an_id_bybit_would_not_take() {
    let fake = FakeBybit::start();
    fake.with_state(|s| s.view_only_key = true);
    let connection = connect(&fake);
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new("c"),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(fake.posts_to_create(), 0);

    let fake = FakeBybit::start();
    let connection = connect(&fake);
    for bad in ["has a space", "", &"x".repeat(37)] {
        let error = connection
            .place(
                &limit(Side::Buy, "90000.00", "0.001"),
                &ClientOrderId::new(bad),
            )
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{bad:?}");
    }
    assert_eq!(fake.posts_to_create(), 0);
}

#[test]
fn a_write_is_never_repeated_and_what_its_failure_means_depends_on_the_cause() {
    // The order exists, the reply was lost: unknown, and sent once.
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.drop_reply_after_create = true);
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert_eq!(fake.posts_to_create(), 1);

    // A server error after the order was made: unknown as well.
    fake.with_state(|s| s.status_after_create = Some(503));
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new("second"),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert_eq!(fake.posts_to_create(), 2);

    // A refusal Bybit names: nothing was made.
    fake.with_state(|s| s.refuse_create = true);
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new("third"),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert_eq!(error.code.as_deref(), Some("170131"));
    assert_eq!(fake.posts_to_create(), 3);

    // The same id again while the first is open: Bybit says it is in use, which may be this very
    // order, so it is looked up and not retried.
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00", "0.001"),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert_eq!(error.code.as_deref(), Some("170141"));
}

#[test]
fn a_lost_order_is_found_by_its_id_in_any_market_or_in_the_one_it_was_sent_to() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.drop_reply_after_create = true);
    let _ = connection.place(
        &limit(Side::Buy, "90000.00", "0.001"),
        &ClientOrderId::new(CLIENT),
    );
    let wanted = ClientOrderId::new(CLIENT);
    let found = connection.find_by_client_id(&wanted, 0).unwrap().unwrap();
    assert_eq!(found.id.as_str(), "BTCUSDT:1");
    let in_market = connection
        .find_submission(&wanted, &ProductId::new("BTCUSDT"), 0)
        .unwrap()
        .unwrap();
    assert_eq!(in_market.id, found.id);
    assert!(
        connection
            .find_submission(&wanted, &ProductId::new("ETHUSDT"), 0)
            .unwrap()
            .is_none()
    );
    // Not found only after the live list and the history were both read.
    let before = fake.server.request_count();
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("never-sent"), 0)
            .unwrap()
            .is_none()
    );
    let paths: Vec<String> = fake
        .server
        .requests()
        .into_iter()
        .skip(before)
        .map(|r| r.path().to_owned())
        .collect();
    assert_eq!(paths, ["/v5/order/realtime", "/v5/order/history"]);
    // A closed order is still found (by the history, or the live list's recent closed orders).
    fake.set_order(found.id.as_str(), "FILLED", "0.001");
    assert_eq!(
        connection
            .find_by_client_id(&wanted, 0)
            .unwrap()
            .unwrap()
            .status,
        OrderStatus::Filled
    );
    // An id Bybit could not have taken is not looked for.
    let before = fake.server.request_count();
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("has space"), 0)
            .unwrap()
            .is_none()
    );
    assert_eq!(fake.server.request_count(), before);
}

#[test]
fn a_cancel_is_requested_and_what_it_cannot_do_is_told_apart() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "c1");
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    assert_eq!(
        bodies(&fake, "/v5/order/cancel")[0],
        serde_json::json!({"category": "spot", "symbol": "BTCUSDT", "orderId": "1"})
    );
    assert_eq!(
        connection.order(&id).unwrap().status,
        OrderStatus::Cancelled
    );
    // Cancelling it again: Bybit has no such open order, the order says it was cancelled.
    assert_eq!(
        connection.cancel(std::slice::from_ref(&id)).unwrap()[0].outcome,
        CancelOutcome::NotFound
    );

    let filled = place(connection.as_ref(), "c2");
    fake.set_order(filled.as_str(), "FILLED", "0.001");
    assert_eq!(
        connection.cancel(std::slice::from_ref(&filled)).unwrap()[0].outcome,
        CancelOutcome::AlreadyFilled
    );
    // Not an order of Bybit's.
    let foreign = OrderId::new("not-ours");
    assert!(matches!(
        connection.cancel(&[foreign]).unwrap()[0].outcome,
        CancelOutcome::Rejected(_)
    ));
    // A server error: the order may be cancelled, said so.
    let third = place(connection.as_ref(), "c3");
    fake.with_state(|s| s.status_for_next_write = Some(502));
    assert!(matches!(
        connection.cancel(&[third]).unwrap()[0].outcome,
        CancelOutcome::Unknown(_)
    ));
}

#[test]
fn an_order_is_changed_in_place_and_only_what_differs_is_sent() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "c1");
    let order = connection.order(&id).unwrap();

    let change = OrderChange {
        price: Some(d("89500.50")),
        size: Some(d("0.001")),
        stop_price: None,
    };
    assert_eq!(
        connection.amend(&order, &change).unwrap(),
        EditOutcome::Native
    );
    assert_eq!(
        bodies(&fake, "/v5/order/amend")[0],
        serde_json::json!({"category": "spot", "symbol": "BTCUSDT", "orderId": "1",
            "price": "89500.50"}),
        "the size is the same, so it is not sent"
    );
    let changed = connection.order(&id).unwrap();
    assert_eq!(changed.limit_price, Some(d("89500.50")));
    assert_eq!(changed.id, id, "the order keeps its number");

    let bigger = OrderChange {
        size: Some(d("0.002")),
        ..OrderChange::default()
    };
    connection.amend(&changed, &bigger).unwrap();
    assert_eq!(bodies(&fake, "/v5/order/amend")[1]["qty"], "0.002");
    assert!(bodies(&fake, "/v5/order/amend")[1].get("price").is_none());

    // Nothing to change, a stop price on a limit order, and a changed order that is not a limit
    // order are refused before anything is sent.
    let before = fake.server.request_count();
    for (order, change) in [
        (&changed, OrderChange::default()),
        (
            &changed,
            OrderChange {
                stop_price: Some(d("1")),
                ..OrderChange::default()
            },
        ),
        (
            &changed,
            OrderChange {
                price: changed.limit_price,
                ..OrderChange::default()
            },
        ),
    ] {
        assert_eq!(
            connection.amend(order, &change).unwrap_err().kind,
            ErrorKind::Invalid
        );
    }
    let market = LiveOrder {
        order_type: OrderType::Market,
        ..changed.clone()
    };
    assert_eq!(
        connection
            .amend(
                &market,
                &OrderChange {
                    price: Some(d("1")),
                    ..OrderChange::default()
                }
            )
            .unwrap_err()
            .kind,
        ErrorKind::Unsupported
    );
    assert_eq!(fake.server.request_count(), before);
}

#[test]
fn an_amend_bybit_refuses_leaves_the_order_as_it_was() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "c1");
    fake.set_order(id.as_str(), "PARTIAL", "0.0006");
    let order = connection.order(&id).unwrap();
    // A total below what has filled.
    let error = connection
        .amend(
            &order,
            &OrderChange {
                size: Some(d("0.0005")),
                ..OrderChange::default()
            },
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert_eq!(error.code.as_deref(), Some("170313"));
    // An order that has since filled or been cancelled.
    fake.set_order(id.as_str(), "CANCELLED", "0.0006");
    let gone = connection
        .amend(
            &order,
            &OrderChange {
                price: Some(d("1.00")),
                ..OrderChange::default()
            },
        )
        .unwrap_err();
    assert_eq!(gone.kind, ErrorKind::NotFound);
}

#[test]
fn an_edit_is_previewed_against_the_markets_rules_before_it_is_sent() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "c1");
    let order = connection.order(&id).unwrap();
    let good = connection
        .preview_edit(
            &order,
            &OrderChange {
                price: Some(d("89000.00")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    assert!(good.is_acceptable());
    assert_eq!(good.quote_size, Some(d("89.000")));
    let off = connection
        .preview_edit(
            &order,
            &OrderChange {
                price: Some(d("89000.005")),
                ..OrderChange::default()
            },
        )
        .unwrap();
    assert!(!off.is_acceptable());
    assert_eq!(off.problems[0].code.as_deref(), Some("PRICE_OFF_INCREMENT"));
}

#[test]
fn a_preview_is_an_estimate_from_the_book_and_the_fee_rates_and_asks_bybit_nothing() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let preview = connection
        .preview(&limit(Side::Buy, "90000.00", "2"))
        .unwrap();
    // 2 x 90000 = 180000; the resting buy is below the ask, so it pays the maker rate 0.0008.
    assert_eq!(preview.quote_size, Some(d("180000.00")));
    assert_eq!(preview.fees, Some(d("144")));
    assert_eq!(preview.order_total, Some(d("180144")));
    assert_eq!(preview.best_bid, Some(d("89999.50")));
    assert!(preview.is_acceptable() && preview.warnings.is_empty());
    assert_eq!(fake.posts_to_create(), 0, "there is no order test to call");
    assert!(
        fake.server.requests().iter().all(|r| r.method == "GET"),
        "a preview only reads"
    );
    // A stop order cannot be made here and is said so now.
    let stop = OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side: Side::Sell,
        kind: OrderKind::StopLimit {
            base_size: d("1"),
            stop_price: d("1"),
            limit_price: d("1"),
            direction: crate::model::types::StopDirection::Down,
            tif: TimeInForce::GoodTilCancelled,
        },
    };
    assert_eq!(
        connection.preview(&stop).unwrap_err().kind,
        ErrorKind::Unsupported
    );
}

#[test]
fn open_orders_are_read_to_the_end_page_by_page() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    for n in 0..120 {
        place(connection.as_ref(), &format!("c-{n}"));
    }
    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 120);
    let mut ids: Vec<_> = open.iter().map(|o| o.id.as_str().to_owned()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 120, "no order twice");
    let reads: Vec<_> = fake
        .server
        .requests()
        .into_iter()
        .filter(|r| r.path() == "/v5/order/realtime")
        .collect();
    assert_eq!(reads.len(), 3);
    assert!(reads[0].query().contains("limit=50") && !reads[0].query().contains("cursor"));
    assert!(
        reads[1].query().contains("cursor=page%3A50"),
        "{}",
        reads[1].query()
    );
}

#[test]
fn history_is_filtered_paged_and_kept_inside_the_week_bybit_answers() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    for n in 0..7 {
        let id = place(connection.as_ref(), &format!("h-{n}"));
        if n % 2 == 0 {
            fake.set_order(id.as_str(), "FILLED", "0.001");
        }
    }
    let first = connection
        .order_history(
            &HistoryFilter {
                limit: 4,
                ..HistoryFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(first.items.len(), 4);
    let cursor = first.next_cursor.clone().expect("another page");
    let second = connection
        .order_history(
            &HistoryFilter {
                limit: 4,
                ..HistoryFilter::default()
            },
            Some(&cursor),
        )
        .unwrap();
    assert_eq!(second.items.len(), 3);
    assert_eq!(second.next_cursor, None);

    let filled = connection
        .order_history(
            &HistoryFilter {
                statuses: vec![OrderStatus::Filled],
                ..HistoryFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(filled.items.len(), 4);
    assert!(filled.items.iter().all(|o| o.status == OrderStatus::Filled));

    // A month asked for is cut to its newest week, which is all Bybit answers for.
    let day = 86_400_000_i64;
    let end = 40 * day;
    connection
        .order_history(
            &HistoryFilter {
                start_ms: Some(0),
                end_ms: Some(end),
                ..HistoryFilter::default()
            },
            None,
        )
        .unwrap();
    let query = fake
        .server
        .requests()
        .into_iter()
        .rfind(|r| r.path() == "/v5/order/history")
        .unwrap()
        .query()
        .to_owned();
    assert!(
        query.contains(&format!("startTime={}", end - 7 * day)),
        "{query}"
    );
    assert!(query.contains(&format!("endTime={end}")), "{query}");
}

#[test]
fn fills_carry_their_fee_in_the_quote_coin_and_who_made_them() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "f-1");
    fake.set_order(id.as_str(), "PARTIAL", "0.0004");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let page = connection
        .fills(
            &FillFilter {
                order: Some(id.clone()),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(
        page.items[0].time_ms >= page.items[1].time_ms,
        "newest first"
    );
    let fill = &page.items[1];
    assert_eq!(fill.order_id, id);
    assert_eq!(fill.size, d("0.0004"));
    assert_eq!(fill.price, d("90000.00"));
    assert_eq!(fill.liquidity, Some(Liquidity::Maker));
    // The fake's fee is 0.000001 BTC, paid in the base coin: 0.000001 x 90000 in USDT.
    assert_eq!(fill.fee, d("0.09"));
    let query = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == "/v5/execution/list")
        .unwrap()
        .query()
        .to_owned();
    assert!(
        query.contains("orderId=1") && query.contains("symbol=BTCUSDT"),
        "{query}"
    );

    // An order that is not Bybit's has no fills, and nothing is asked.
    let before = fake.server.request_count();
    let none = connection
        .fills(
            &FillFilter {
                order: Some(OrderId::new("not-ours")),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert!(none.items.is_empty() && none.next_cursor.is_none());
    assert_eq!(fake.server.request_count(), before);
}

#[test]
fn fills_are_paged_by_bybits_cursor() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "p-1");
    for step in 1..=5 {
        fake.set_order(id.as_str(), "PARTIAL", &format!("0.000{step}"));
    }
    let filter = FillFilter {
        limit: 2,
        ..FillFilter::default()
    };
    let first = connection.fills(&filter, None).unwrap();
    assert_eq!(first.items.len(), 2);
    let second = connection
        .fills(&filter, first.next_cursor.as_deref())
        .unwrap();
    let third = connection
        .fills(&filter, second.next_cursor.as_deref())
        .unwrap();
    assert_eq!((second.items.len(), third.items.len()), (2, 1));
    assert_eq!(third.next_cursor, None);
    let mut seen: Vec<_> = [first, second, third]
        .iter()
        .flat_map(|p| p.items.iter().map(|f| f.id.clone()))
        .collect();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 5);
}

#[test]
fn a_read_of_an_order_that_is_not_there_is_not_found() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    for id in ["BTCUSDT:999", "no-colon"] {
        assert_eq!(
            connection.order(&OrderId::new(id)).unwrap_err().kind,
            ErrorKind::NotFound,
            "{id}"
        );
    }
}
