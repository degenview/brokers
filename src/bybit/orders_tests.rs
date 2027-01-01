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
        approved: Default::default(),
        reduce_only: false,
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
            approved: Default::default(),
            reduce_only: false,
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
fn a_market_order_reads_back_in_the_unit_it_was_placed_in() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    for (n, (side, size, expected)) in [
        // A purchase sized in the base coin is not read as an amount to spend.
        (
            Side::Buy,
            OrderSize::Base(d("0.001")),
            OrderSize::Base(d("0.001")),
        ),
        (
            Side::Buy,
            OrderSize::Quote(d("50")),
            OrderSize::Quote(d("50")),
        ),
        (
            Side::Sell,
            OrderSize::Base(d("0.002")),
            OrderSize::Base(d("0.002")),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let placed = connection
            .place(
                &OrderDraft {
                    product: ProductId::new("BTCUSDT"),
                    side,
                    kind: OrderKind::Market { size },
                    approved: Default::default(),
                    reduce_only: false,
                },
                &ClientOrderId::new(format!("rb-{n}")),
            )
            .unwrap();
        let read = connection.order(&placed.order_id).unwrap();
        assert_eq!(read.size, Some(expected), "{side:?} {size:?}");
        assert_eq!(read.order_type, OrderType::Market);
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
    // Not found only after every list was read: the open orders, the recently closed ones, the
    // history, and the three statuses the history keeps back unless asked.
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
    assert_eq!(
        paths,
        [
            "/v5/order/realtime",
            "/v5/order/realtime",
            "/v5/order/history",
            "/v5/order/history",
            "/v5/order/history",
            "/v5/order/history"
        ]
    );
    let queries: Vec<String> = fake
        .server
        .requests()
        .into_iter()
        .skip(before)
        .map(|r| r.query().to_owned())
        .collect();
    assert!(queries[1].contains("openOnly=1"), "{queries:?}");
    for (query, status) in queries[3..]
        .iter()
        .zip(["Cancelled", "Rejected", "Deactivated"])
    {
        assert!(query.contains(&format!("orderStatus={status}")), "{query}");
    }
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
        approved: Default::default(),
        reduce_only: false,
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
    // Bybit writes a cursor already percent-encoded (`50%3A1672...`); it has to reach Bybit encoded
    // once, not twice, and signed as sent (the fake refuses a signature over any other text, and a
    // cursor that is still escaped after its one decoding).
    assert!(
        reads[1]
            .query()
            .contains("cursor=50%3A1672217748287%2C50%3A1672217748287%2B%2F%3D"),
        "{}",
        reads[1].query()
    );
}

#[test]
fn history_is_filtered_paged_and_kept_inside_the_week_bybit_answers() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    // Four filled and three cancelled orders: a unified account's plain history holds the filled
    // ones only, so a history that is not asked for the others would show four.
    for n in 0..7 {
        let id = place(connection.as_ref(), &format!("h-{n}"));
        let status = if n % 2 == 0 { "FILLED" } else { "CANCELLED" };
        fake.set_order(id.as_str(), status, if n % 2 == 0 { "0.001" } else { "0" });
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
    // Newest first across the lists, though the order of the orders' ends alternates.
    let number = |order: &LiveOrder| {
        order
            .id
            .as_str()
            .rsplit(':')
            .next()
            .unwrap()
            .parse::<i64>()
            .unwrap()
    };
    assert_eq!(
        first.items.iter().map(number).collect::<Vec<_>>(),
        [7, 6, 5, 4]
    );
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
    assert_eq!(
        second.items.iter().map(number).collect::<Vec<_>>(),
        [3, 2, 1]
    );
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

// ---- An answer without its list says nothing ----------------------------------------------------

#[test]
fn an_answer_without_its_list_never_passes_for_an_order_that_is_not_there() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "is-there");
    let absent = ClientOrderId::new("never-sent");
    let product = ProductId::new("BTCUSDT");
    // Bybit answers 200 for the lookups, in one list or in all of them, with no `result.list`. An
    // order that is not there is then not "not found": nothing was read.
    for omitted in [
        vec!["/v5/order/realtime", "/v5/order/history"],
        vec!["/v5/order/history"],
        vec!["/v5/order/realtime"],
    ] {
        fake.with_state(|s| s.omit_lists = omitted.iter().map(|p| (*p).to_owned()).collect());
        let error = connection.find_by_client_id(&absent, 0).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{omitted:?}: {error:?}");
        assert_eq!(
            connection
                .find_submission(&absent, &product, 0)
                .unwrap_err()
                .kind,
            ErrorKind::Invalid
        );
        assert_eq!(
            connection
                .order(&OrderId::new("BTCUSDT:999"))
                .unwrap_err()
                .kind,
            ErrorKind::Invalid,
            "an unreadable list is not NotFound"
        );
    }
    // Lists that are read still find what they hold.
    fake.with_state(|s| s.omit_lists = vec!["/v5/order/history".to_owned()]);
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("is-there"), 0)
            .unwrap()
            .is_some()
    );
    assert_eq!(connection.order(&id).unwrap().id, id);
    // The list reads of the account fail the same way instead of showing an empty account.
    fake.with_state(|s| {
        s.omit_lists = [
            "/v5/order/realtime",
            "/v5/order/history",
            "/v5/execution/list",
        ]
        .map(str::to_owned)
        .to_vec();
    });
    assert_eq!(
        connection.open_orders().unwrap_err().kind,
        ErrorKind::Invalid
    );
    assert_eq!(
        connection
            .order_history(&HistoryFilter::default(), None)
            .unwrap_err()
            .kind,
        ErrorKind::Invalid
    );
    assert_eq!(
        connection
            .fills(&FillFilter::default(), None)
            .unwrap_err()
            .kind,
        ErrorKind::Invalid
    );
    // The same lookups, answered properly, do say "not there".
    fake.with_state(|s| s.omit_lists.clear());
    assert!(connection.find_by_client_id(&absent, 0).unwrap().is_none());
    assert_eq!(
        connection
            .order(&OrderId::new("BTCUSDT:999"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn an_unconfirmed_order_stays_in_the_journal_while_lookups_come_back_without_lists() {
    use crate::model::pending::{MemoryJournal, PendingJournal, PendingSubmission};
    use crate::model::types::AccountId;
    use crate::submit::{Reconciled, SETTLE, reconcile};

    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let broker = Bybit.descriptor().id;
    let journal = MemoryJournal::new();
    let entry = PendingSubmission {
        broker,
        account: AccountId::new(super::fake::UID.to_string()),
        client_id: ClientOrderId::new("never-listed"),
        draft: limit(Side::Buy, "90000.00", "0.001"),
        created_ms: 0,
        expires_ms: None,
    };
    journal.record(&entry).unwrap();
    let late = SETTLE * 2;
    // Bybit answers 200 for both lookups, with no `result.list`.
    fake.with_state(|s| {
        s.omit_lists = vec![
            "/v5/order/realtime".to_owned(),
            "/v5/order/history".to_owned(),
        ];
    });
    let error = reconcile(connection.as_ref(), &journal, &entry, late).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error:?}");
    assert_eq!(
        journal.unresolved(broker).unwrap().len(),
        1,
        "not settled as not placed"
    );
    // Properly answered, the same lookups settle it.
    fake.with_state(|s| s.omit_lists.clear());
    assert!(matches!(
        reconcile(connection.as_ref(), &journal, &entry, late).unwrap(),
        Reconciled::NotPlaced
    ));
    assert!(journal.unresolved(broker).unwrap().is_empty());
}

// ---- Conditional orders ---------------------------------------------------------------------

fn cancel_bodies(fake: &FakeBybit) -> Vec<serde_json::Value> {
    bodies(fake, "/v5/order/cancel")
}

#[test]
fn a_conditional_order_is_cancelled_under_its_own_kind_of_order() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let stop = OrderId::new(fake.add_conditional("Stop"));
    let tpsl = OrderId::new(fake.add_conditional("tpslOrder"));
    let ordinary = place(connection.as_ref(), "plain");

    // They are all listed as open orders, the conditional ones as orders of another kind.
    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 3);
    assert_eq!(
        open.iter().find(|o| o.id == stop).unwrap().order_type,
        OrderType::Other
    );

    let results = connection
        .cancel(&[stop.clone(), tpsl.clone(), ordinary.clone()])
        .unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.outcome == CancelOutcome::Requested),
        "{results:?}"
    );
    assert_eq!(
        cancel_bodies(&fake),
        [
            serde_json::json!({"category": "spot", "symbol": "BTCUSDT", "orderId": "1",
                "orderFilter": "StopOrder"}),
            serde_json::json!({"category": "spot", "symbol": "BTCUSDT", "orderId": "2",
                "orderFilter": "tpslOrder"}),
            // An ordinary order is cancelled as before.
            serde_json::json!({"category": "spot", "symbol": "BTCUSDT", "orderId": "3"}),
        ]
    );
    assert!(
        connection.open_orders().unwrap().is_empty(),
        "none left live"
    );
}

#[test]
fn a_kind_of_order_with_no_cancel_filter_is_refused_before_anything_is_sent() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let oco = OrderId::new(fake.add_conditional("OcoOrder"));
    let results = connection.cancel(std::slice::from_ref(&oco)).unwrap();
    let CancelOutcome::Rejected(text) = &results[0].outcome else {
        panic!("{results:?}");
    };
    assert!(
        text.contains("OcoOrder") && text.contains("Bybit"),
        "{text}"
    );
    assert!(cancel_bodies(&fake).is_empty(), "no cancel was sent");
}

#[test]
fn a_cancel_that_cannot_find_out_what_the_order_is_sends_nothing() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let stop = OrderId::new(fake.add_conditional("Stop"));
    fake.with_state(|s| s.omit_lists = vec!["/v5/order/realtime".to_owned()]);
    assert!(connection.cancel(std::slice::from_ref(&stop)).is_err());
    assert!(cancel_bodies(&fake).is_empty());
}

// ---- History -----------------------------------------------------------------------------------

fn history_requests(fake: &FakeBybit) -> Vec<String> {
    fake.server
        .requests()
        .into_iter()
        .filter(|r| r.path() == "/v5/order/history")
        .map(|r| r.query().to_owned())
        .collect()
}

/// Nine orders that ended in the four ways a unified account's history keeps apart.
fn ended_orders(fake: &FakeBybit, connection: &dyn Connection) -> Vec<String> {
    let statuses = ["Filled", "Cancelled", "Rejected", "Deactivated"];
    (0..9)
        .map(|n| {
            let id = place(connection, &format!("e-{n}"));
            let number: i64 = id.as_str().rsplit(':').next().unwrap().parse().unwrap();
            fake.with_state(|s| {
                let order = s.orders.iter_mut().find(|o| o.id == number).unwrap();
                order.status = statuses[n % 4].to_owned();
            });
            id.as_str().to_owned()
        })
        .collect()
}

#[test]
fn history_holds_the_orders_bybit_keeps_back_and_pages_through_them_in_order() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let ids = ended_orders(&fake, connection.as_ref());
    // Plain history alone leaves out all but the filled ones, as Bybit's does.
    let plain_only = fake.server.request_count();
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = connection
            .order_history(
                &HistoryFilter {
                    limit: 2,
                    ..HistoryFilter::default()
                },
                cursor.as_deref(),
            )
            .unwrap();
        assert!(page.items.len() <= 2);
        seen.extend(page.items.iter().map(|o| o.id.as_str().to_owned()));
        pages += 1;
        assert!(pages < 20, "the pages end");
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let mut expected = ids.clone();
    expected.reverse();
    assert_eq!(seen, expected, "every order once, newest first");
    let queries = history_requests(&fake);
    assert!(queries.len() > 4 && plain_only > 0);
    for status in ["Cancelled", "Rejected", "Deactivated"] {
        assert!(
            queries
                .iter()
                .any(|q| q.contains(&format!("orderStatus={status}"))),
            "{status} was asked for: {queries:?}"
        );
    }
    assert!(
        queries.iter().any(|q| !q.contains("orderStatus")),
        "the plain history was read too: {queries:?}"
    );
}

#[test]
fn history_asks_only_for_the_statuses_it_is_filtered_by() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    ended_orders(&fake, connection.as_ref());
    let ask = |statuses: Vec<OrderStatus>| {
        let before = history_requests(&fake).len();
        let page = connection
            .order_history(
                &HistoryFilter {
                    statuses,
                    limit: 50,
                    ..HistoryFilter::default()
                },
                None,
            )
            .unwrap();
        (page, history_requests(&fake)[before..].to_vec())
    };
    // Cancelled: the cancelled and the deactivated ones, and the plain list for the orders that
    // were partly filled before they were cancelled.
    let (page, queries) = ask(vec![OrderStatus::Cancelled]);
    assert_eq!(page.items.len(), 4, "two cancelled, two deactivated");
    assert!(
        page.items
            .iter()
            .all(|o| o.status == OrderStatus::Cancelled)
    );
    assert_eq!(queries.len(), 3, "{queries:?}");
    assert!(!queries.iter().any(|q| q.contains("Rejected")));
    // Failed: Bybit's `Rejected`, and nothing else.
    let (page, queries) = ask(vec![OrderStatus::Failed]);
    assert_eq!(page.items.len(), 2);
    assert_eq!(queries.len(), 1);
    assert!(queries[0].contains("orderStatus=Rejected"), "{queries:?}");
    // Filled: the plain list alone.
    let (page, queries) = ask(vec![OrderStatus::Filled]);
    assert_eq!(page.items.len(), 3);
    assert_eq!(queries.len(), 1);
    assert!(!queries[0].contains("orderStatus"), "{queries:?}");
}

#[test]
fn a_cursor_of_another_list_is_refused_not_guessed_at() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let error = connection
        .order_history(&HistoryFilter::default(), Some("page:2"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
}

#[test]
fn a_classic_accounts_history_is_read_whole_and_never_asked_by_status() {
    let fake = FakeBybit::start();
    fake.with_state(|s| s.classic = true);
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "classic");
    fake.set_order(id.as_str(), "CANCELLED", "0");
    let page = connection
        .order_history(&HistoryFilter::default(), None)
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].status, OrderStatus::Cancelled);
    let queries = history_requests(&fake);
    assert_eq!(queries.len(), 1);
    assert!(!queries[0].contains("orderStatus"), "{queries:?}");
}
