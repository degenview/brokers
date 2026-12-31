//! Placing, cancelling and reading orders and trades against the fake exchange.

use super::Pionex;
use super::fake::{FakePionex, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, FillFilter, HistoryFilter};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, ProductId, Side,
    TimeInForce,
};
use rust_decimal::Decimal;
use serde_json::json;
use std::time::Duration;

const CLIENT: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

fn connect(fake: &FakePionex) -> Box<dyn Connection> {
    Pionex
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(fake.url())
                .with_request_gap(Duration::from_millis(1)),
        )
        .expect("connect")
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn draft(side: Side, kind: OrderKind) -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTC_USDT"),
        side,
        kind,
    }
}

fn limit(price: &str, size: &str, tif: TimeInForce) -> OrderDraft {
    draft(
        Side::Buy,
        OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif,
            post_only: false,
        },
    )
}

fn market(side: Side, size: OrderSize) -> OrderDraft {
    draft(side, OrderKind::Market { size })
}

fn place(connection: &dyn Connection, client: &str) -> OrderId {
    connection
        .place(
            &limit("80000.00", "0.001", TimeInForce::GoodTilCancelled),
            &ClientOrderId::new(client),
        )
        .expect("place")
        .order_id
}

/// The bodies sent with `method` to the order endpoint.
fn bodies(fake: &FakePionex, method: &str) -> Vec<serde_json::Value> {
    fake.server
        .requests()
        .iter()
        .filter(|request| request.method == method)
        .map(|request| serde_json::from_str(&request.body).unwrap())
        .collect()
}

#[test]
fn an_order_goes_out_once_with_the_confirmed_digits_and_reads_back() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let placed = connection
        .place(
            &limit("80000.10", "0.00100", TimeInForce::GoodTilCancelled),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap();
    // An order's number is past 2^53 and keeps every digit.
    assert_eq!(placed.order_id.as_str(), "BTC_USDT:1797949790285000001");
    assert_eq!(
        bodies(&fake, "POST"),
        [
            json!({"clientOrderId": CLIENT, "symbol": "BTC_USDT", "side": "BUY", "type": "LIMIT",
            "size": "0.00100", "price": "80000.10", "IOC": false})
        ]
    );
    let order = connection.order(&placed.order_id).unwrap();
    assert_eq!(
        order.client_id.as_ref().map(ClientOrderId::as_str),
        Some(CLIENT)
    );
    assert_eq!(order.limit_price, Some(d("80000.1")));
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(connection.open_orders().unwrap(), [order]);
}

#[test]
fn market_orders_trade_and_an_immediate_order_that_meets_nothing_is_cancelled() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let status = |draft: &OrderDraft, client: &str| {
        let placed = connection
            .place(draft, &ClientOrderId::new(client))
            .unwrap();
        let order = connection.order(&placed.order_id).unwrap();
        (order.status, order.size, order.filled_size)
    };
    let spend = OrderSize::Quote(d("50"));
    assert_eq!(
        status(&market(Side::Buy, spend), "buy"),
        (OrderStatus::Filled, Some(spend), d("0.000555"))
    );
    let sell = OrderSize::Base(d("0.01"));
    assert_eq!(
        status(&market(Side::Sell, sell), "sell"),
        (OrderStatus::Filled, Some(sell), d("0.01"))
    );
    let ioc = limit("80000", "0.001", TimeInForce::ImmediateOrCancel);
    assert_eq!(status(&ioc, "ioc").0, OrderStatus::Cancelled);
}

#[test]
fn what_would_be_refused_is_not_sent() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let refused = |draft: &OrderDraft, client: &str| {
        connection
            .place(draft, &ClientOrderId::new(client))
            .unwrap_err()
    };
    let fine = limit("80000", "0.001", TimeInForce::GoodTilCancelled);
    for bad in ["", "has space", "a_b"] {
        assert_eq!(refused(&fine, bad).kind, ErrorKind::Invalid, "{bad:?}");
    }
    let too_much = market(Side::Sell, OrderSize::Base(d("101")));
    assert!(
        refused(&too_much, "c")
            .to_string()
            .contains("maximum of 100")
    );
    let killed = limit("80000", "0.001", TimeInForce::FillOrKill);
    assert_eq!(refused(&killed, "c").kind, ErrorKind::Unsupported);
    assert_eq!(fake.posts_to_create(), 0);
}

#[test]
fn a_named_refusal_creates_nothing_and_a_missing_permission_says_so() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let order = limit("80000", "0.001", TimeInForce::GoodTilCancelled);
    fake.with_state(|s| s.refuse_create = true);
    let error = connection
        .place(&order, &ClientOrderId::new(CLIENT))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert!(error.to_string().contains("balance"), "{error}");
    fake.with_state(|s| s.view_only_key = true);
    let error = connection
        .place(&order, &ClientOrderId::new(CLIENT))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert!(fake.with_state(|s| s.orders.is_empty()));
}

#[test]
fn a_write_that_did_not_clearly_finish_is_unknown_and_never_repeated() {
    type Arrange = fn(&mut super::fake::State);
    let cases: [(&str, Arrange); 6] = [
        ("a lost reply", |s| s.drop_reply_after_create = true),
        ("a 500 after it was made", |s| {
            s.status_after_create = Some(500);
        }),
        ("a success that names no order", |s| {
            s.answer_next_write = Some(json!({"result": true, "data": {}}));
        }),
        ("a code never seen", |s| {
            s.answer_next_write =
                Some(json!({"result": false, "code": "SYSTEM_BUSY", "message": "busy"}));
        }),
        ("a 400 with a code never seen", |s| {
            s.status_after_create = Some(400);
        }),
        ("an answer that is not Pionex's", |s| {
            s.answer_next_write = Some(json!({"hello": 1}));
        }),
    ];
    for (name, arrange) in cases {
        let fake = FakePionex::start();
        let connection = connect(&fake);
        fake.with_state(arrange);
        let error = connection
            .place(
                &limit("80000", "0.001", TimeInForce::GoodTilCancelled),
                &ClientOrderId::new(CLIENT),
            )
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{name}: {error:?}");
        assert_eq!(fake.posts_to_create(), 1, "{name}: sent once");
    }
}

#[test]
fn an_id_already_taken_is_looked_up_and_not_called_a_refusal() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    let error = connection
        .place(
            &limit("80000", "0.001", TimeInForce::GoodTilCancelled),
            &ClientOrderId::new(CLIENT),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    let found = connection
        .find_by_client_id(&ClientOrderId::new(CLIENT), 0)
        .unwrap();
    assert_eq!(found.map(|order| order.id), Some(id));
}

#[test]
fn an_order_is_called_absent_only_when_its_market_s_orders_say_so_too() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    let find = |client: &str, since: i64| {
        connection.find_submission(
            &ClientOrderId::new(client),
            &ProductId::new("BTC_USDT"),
            since,
        )
    };
    fake.with_state(|s| s.client_id_lookup_blind = true);
    assert_eq!(find(CLIENT, 0).unwrap().map(|order| order.id), Some(id));
    assert!(find("another-one", 0).unwrap().is_none());
    // A list that came back without its orders is not "no orders".
    fake.with_state(|s| s.omit_lists = vec!["/api/v1/trade/allOrders".to_owned()]);
    assert!(find("another-one", 0).is_err());
    // Nor is a list that was refused, whatever the reason.
    fake.with_state(|s| s.omit_lists.clear());
    for code in ["MARKET_PARAMETER_ERROR", "TRADE_INVALID_SYMBOL"] {
        fake.with_state(|s| {
            s.refuse_reads = vec![("/api/v1/trade/allOrders".to_owned(), code.to_owned())];
        });
        assert!(find("another-one", 0).is_err(), "{code}");
    }
    // An id Pionex would never have taken was never sent.
    let before = fake.server.request_count();
    assert!(find("not an id", 0).unwrap().is_none());
    assert_eq!(fake.server.request_count(), before);
}

#[test]
fn a_lookup_reads_back_through_a_busy_market() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    fake.with_state(|s| {
        s.client_id_lookup_blind = true;
        for n in 0..450_i64 {
            s.add_order("BTC_USDT", "SELL", "95000", "0.001");
            let order = s.orders.last_mut().unwrap();
            order.created_ms = 1_700_000_000_000 + n;
            order.client = format!("order-{n}");
        }
    });
    let find = |client: &str| {
        connection
            .find_submission(
                &ClientOrderId::new(client),
                &ProductId::new("BTC_USDT"),
                1_700_000_000_000,
            )
            .unwrap()
    };
    assert!(find("order-3").is_some());
    assert!(find("order-9999").is_none());
}

#[test]
fn a_cancel_names_the_order_by_market_and_number_and_is_only_a_request() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    let outcome = |ids: &[OrderId]| connection.cancel(ids).unwrap().remove(0).outcome;
    assert_eq!(outcome(std::slice::from_ref(&id)), CancelOutcome::Requested);
    assert_eq!(
        bodies(&fake, "DELETE"),
        [json!({"symbol": "BTC_USDT", "orderId": 1_797_949_790_285_000_001_u64})]
    );
    assert_eq!(
        connection.order(&id).unwrap().status,
        OrderStatus::Cancelled
    );
    // Again: the order says it is over. One that filled says that, one never heard of nothing.
    assert_eq!(outcome(&[id]), CancelOutcome::NotFound);
    let filled = place(connection.as_ref(), "c-2");
    fake.set_order(filled.as_str(), false, "0.001");
    assert_eq!(outcome(&[filled]), CancelOutcome::AlreadyFilled);
    assert_eq!(
        outcome(&[OrderId::new("BTC_USDT:7")]),
        CancelOutcome::NotFound
    );
    assert!(matches!(
        outcome(&[OrderId::new("junk")]),
        CancelOutcome::Rejected(_)
    ));
    // Refused though the order is open: the refusal stands.
    let open = place(connection.as_ref(), "c-3");
    fake.with_state(|s| s.cancel_refused = true);
    assert!(matches!(outcome(&[open]), CancelOutcome::Rejected(_)));
}

#[test]
fn open_orders_made_elsewhere_are_found_by_what_they_freeze() {
    let fake = FakePionex::start();
    fake.with_state(|s| s.holdings.push(("ETH".to_owned(), d("2"))));
    let connection = connect(&fake);
    let markets = || -> Vec<String> {
        connection.balances().unwrap();
        let mut markets: Vec<String> = connection
            .open_orders()
            .unwrap()
            .iter()
            .map(|order| order.product.as_str().to_owned())
            .collect();
        markets.sort();
        markets
    };
    // Nothing is frozen and nothing was ever traded: no market is asked.
    assert!(markets().is_empty());
    assert!(
        !fake
            .seen()
            .contains(&"GET /api/v1/trade/openOrders".to_owned())
    );
    // A sale freezes the coin sold, which names its markets.
    fake.with_state(|s| s.add_order("ETH_BTC", "SELL", "0.04", "1"));
    assert_eq!(markets(), ["ETH_BTC"]);
    // A buy of a coin that is not held names nothing: the busiest markets are searched, two in
    // each round, until it turns up.
    fake.with_state(|s| s.add_order("SOL_USDT", "BUY", "100", "3"));
    let mut rounds = 0;
    while markets() != ["ETH_BTC", "SOL_USDT"] {
        rounds += 1;
        assert!(rounds < 3, "found within every market of the coin");
    }
    // Every order is accounted for: no more searching.
    let tickers = |fake: &FakePionex| {
        fake.seen()
            .iter()
            .filter(|request| *request == "GET /api/v1/market/tickers")
            .count()
    };
    let before = tickers(&fake);
    markets();
    assert_eq!(tickers(&fake), before);
}

#[test]
fn a_search_asks_again_for_a_market_whose_read_failed() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    fake.with_state(|s| {
        s.add_order("SOL_USDT", "BUY", "100", "3");
        s.fail_open_orders_of = Some("SOL_USDT".to_owned());
    });
    connection.balances().unwrap();
    let mut failures = 0;
    for _ in 0..6 {
        match connection.open_orders() {
            Ok(orders) if !orders.is_empty() => {
                assert_eq!(failures, 1);
                return;
            }
            Ok(_) => {}
            Err(_) => failures += 1,
        }
    }
    panic!("the order was given up");
}

#[test]
fn every_attempt_of_a_read_spends_its_weight() {
    let fake = FakePionex::start();
    let unit = Duration::from_millis(100);
    let connection = Pionex
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(fake.url())
                .with_request_gap(unit),
        )
        .expect("connect");
    fake.with_state(|s| s.bad_gateway = true);
    let filter = FillFilter {
        product: Some(ProductId::new("BTC_USDT")),
        ..FillFilter::default()
    };
    let started = std::time::Instant::now();
    connection.fills(&filter, None).unwrap_err();
    // Three attempts of weight five; five of the fifteen may go at once.
    assert!(started.elapsed() >= unit * 10);
}

#[test]
fn a_market_pionex_dropped_holds_no_orders_and_does_not_fail_the_rest() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    place(connection.as_ref(), CLIENT);
    // An order read in a market that is not listed (any more).
    fake.with_state(|s| {
        let id = s.add_order("GONE_USDT", "SELL", "1", "1");
        assert_eq!(id, 1_797_949_790_285_000_002);
        s.orders.last_mut().unwrap().symbol = "GONE_USDT".to_owned();
    });
    fake.with_state(|s| s.orders[1].client = "gone".to_owned());
    connection
        .find_by_client_id(&ClientOrderId::new("gone"), 0)
        .unwrap()
        .expect("read by its id");
    assert_eq!(connection.open_orders().unwrap().len(), 1);
}

#[test]
fn history_pages_through_every_market_without_a_repeat() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    fake.with_state(|s| {
        s.holdings.push(("ETH".to_owned(), d("2")));
        for n in 0..23_i64 {
            let market = if n % 3 == 0 { "ETH_USDT" } else { "BTC_USDT" };
            s.add_order(market, "BUY", "10", "1");
            let order = s.orders.last_mut().unwrap();
            // Some share a millisecond.
            order.created_ms = 1_700_000_000_000 + n / 2;
            order.open = false;
        }
    });
    connection.balances().unwrap();
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = connection
            .order_history(
                &HistoryFilter {
                    limit: 4,
                    ..HistoryFilter::default()
                },
                cursor.as_deref(),
            )
            .unwrap();
        seen.extend(page.items.into_iter().map(|order| order.id));
        if cursor.is_none() {
            // A market that becomes known between two pages is not in this list.
            fake.with_state(|s| {
                s.add_order("SOL_USDT", "BUY", "10", "1");
                let order = s.orders.last_mut().unwrap();
                order.created_ms = 1_600_000_000_000;
                order.open = false;
            });
            let sol = HistoryFilter {
                product: Some(ProductId::new("SOL_USDT")),
                ..HistoryFilter::default()
            };
            assert_eq!(connection.order_history(&sol, None).unwrap().items.len(), 1);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
        assert!(seen.len() < 60, "the pages end");
    }
    let total = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!((total, seen.len()), (23, 23));
    assert!(
        connection
            .order_history(&HistoryFilter::default(), Some("junk"))
            .is_err()
    );
}

#[test]
fn trades_are_listed_for_an_order_and_for_the_account() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    fake.set_order(id.as_str(), true, "0.0004");
    fake.set_order(id.as_str(), false, "0.001");
    connection
        .place(
            &market(Side::Sell, OrderSize::Base(d("0.01"))),
            &ClientOrderId::new("sale"),
        )
        .unwrap();
    let all = connection.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(all.items.len(), 3);
    assert!(all.next_cursor.is_none());
    let ours = FillFilter {
        order: Some(id.clone()),
        ..FillFilter::default()
    };
    let fills = connection.fills(&ours, None).unwrap().items;
    let sizes: Decimal = fills.iter().map(|fill| fill.size).sum();
    assert_eq!((fills.len(), sizes), (2, d("0.001")));
    assert!(fills.iter().all(|fill| fill.order_id == id));
    // A buy's fee is taken in the coin bought: shown at what that was worth.
    assert_eq!(fills[0].fee, d("0.09"));
}

#[test]
fn an_order_with_more_trades_than_one_answer_holds_is_read_to_its_first() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), CLIENT);
    for n in 1..=250 {
        fake.set_order(id.as_str(), true, &Decimal::new(n, 6).to_string());
    }
    let ours = FillFilter {
        order: Some(id),
        ..FillFilter::default()
    };
    let mut ids = std::collections::BTreeSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..4 {
        let page = connection.fills(&ours, cursor.as_deref()).unwrap();
        ids.extend(page.items.into_iter().map(|fill| fill.id));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!((ids.len(), cursor), (250, None));
}

#[test]
fn a_preview_is_an_estimate_that_states_no_fee_and_places_nothing() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let preview = connection
        .preview(&limit("80000", "0.01", TimeInForce::GoodTilCancelled))
        .unwrap();
    assert!(preview.is_acceptable(), "{preview:?}");
    assert_eq!(preview.quote_size, Some(d("800")));
    assert_eq!((preview.fees, preview.order_total), (None, None));
    assert!(preview.warnings.iter().any(|text| text.contains("fee")));

    let dear = connection
        .preview(&limit("99999", "1", TimeInForce::GoodTilCancelled))
        .unwrap();
    assert_eq!(
        dear.problems[0].code.as_deref(),
        Some("INSUFFICIENT_BALANCE")
    );
    assert!(dear.warnings[0].contains("1.1 times"), "{dear:?}");
    let sale = connection
        .preview(&market(Side::Sell, OrderSize::Base(d("0.00001"))))
        .unwrap();
    assert!(sale.problems[0].text.contains("minimum"), "{sale:?}");
    let post_only = draft(
        Side::Buy,
        OrderKind::Limit {
            base_size: d("1"),
            price: d("1"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: true,
        },
    );
    assert!(connection.preview(&post_only).is_err());
    assert_eq!(fake.posts_to_create(), 0);
}
