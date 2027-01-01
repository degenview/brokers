//! Orders against the fake exchange: what is sent, what each answer means, and what is read back.

use rust_decimal::Decimal;

use super::Binance;
use super::fake::{FakeBinance, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, ProductId, Side,
    StopDirection, TimeInForce,
};
use crate::testing::mock::{MockServer, Reply};

fn connect(fake: &FakeBinance) -> Box<dyn Connection> {
    Binance
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(fake.url())
                .with_request_gap(std::time::Duration::from_millis(1)),
        )
        .expect("connect")
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn limit(side: Side, price: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side,
        kind: OrderKind::Limit {
            base_size: d("0.001"),
            price: d(price),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
    }
}

fn place(connection: &dyn Connection, client: &str) -> OrderId {
    connection
        .place(&limit(Side::Buy, "90000.00"), &ClientOrderId::new(client))
        .expect("placed")
        .order_id
}

fn writes(fake: &FakeBinance, method: &str) -> usize {
    fake.with_state(|s| {
        s.requests_seen
            .iter()
            .filter(|r| r.as_str() == format!("{method} /api/v3/order"))
            .count()
    })
}

#[test]
fn an_order_is_sent_once_with_the_confirmed_digits_and_our_id() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let placed = connection
        .place(&limit(Side::Buy, "90000.10"), &ClientOrderId::new("cid-1"))
        .unwrap();
    assert_eq!(placed.order_id.as_str(), "BTCUSDT:1");
    assert_eq!(placed.side, Side::Buy);
    let request = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    assert_eq!(request.path(), "/api/v3/order");
    assert!(request.body.is_empty(), "the parameters are in the query");
    let query = request.query();
    for expected in [
        "symbol=BTCUSDT",
        "side=BUY",
        "type=LIMIT",
        "timeInForce=GTC",
        "quantity=0.001",
        "price=90000.10",
        "newClientOrderId=cid-1",
        "newOrderRespType=ACK",
    ] {
        assert!(query.contains(expected), "{expected} missing from {query}");
    }
    assert_eq!(writes(&fake, "POST"), 1);
}

#[test]
fn a_clear_refusal_is_a_rejection_in_binances_words_and_leaves_nothing() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.refuse_create = true);
    let error = connection
        .place(&limit(Side::Buy, "90000.00"), &ClientOrderId::new("c"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert_eq!(
        error.to_string(),
        "Account has insufficient balance for requested action."
    );
    assert_eq!(error.code.as_deref(), Some("-2010"));
    assert_eq!(fake.with_state(|s| s.orders.len()), 0);
}

#[test]
fn anything_that_may_have_reached_binance_is_an_unknown_outcome_and_sent_once() {
    for (name, arrange) in [
        (
            "the reply is lost",
            Box::new(|fake: &FakeBinance| fake.with_state(|s| s.drop_reply_after_create = true))
                as Box<dyn Fn(&FakeBinance)>,
        ),
        (
            "a 503 after creating",
            Box::new(|fake: &FakeBinance| fake.with_state(|s| s.status_after_create = Some(503))),
        ),
        (
            "a 400 that says -1007",
            Box::new(|fake: &FakeBinance| fake.with_state(|s| s.status_after_create = Some(400))),
        ),
    ] {
        let fake = FakeBinance::start();
        let connection = connect(&fake);
        arrange(&fake);
        let error = connection
            .place(&limit(Side::Buy, "90000.00"), &ClientOrderId::new("c"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutcomeUnknown, "{name}: {error:?}");
        assert_eq!(writes(&fake, "POST"), 1, "{name}: never sent twice");
        assert_eq!(fake.with_state(|s| s.orders.len()), 1, "{name}");
    }
}

#[test]
fn an_id_that_is_already_in_use_is_looked_up_not_refused() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    place(connection.as_ref(), "same-id");
    let error = connection
        .place(
            &limit(Side::Buy, "90000.00"),
            &ClientOrderId::new("same-id"),
        )
        .unwrap_err();
    assert_eq!(
        error.kind,
        ErrorKind::OutcomeUnknown,
        "the first one may be this order"
    );
}

#[test]
fn a_rate_limit_is_not_retried_for_an_order() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.rate_limit_next = 3);
    let error = connection
        .place(&limit(Side::Buy, "90000.00"), &ClientOrderId::new("c"))
        .unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::RateLimited { .. }),
        "{error:?}"
    );
    assert_eq!(writes(&fake, "POST"), 1);
}

#[test]
fn a_preview_tests_the_order_without_placing_it_and_estimates_from_the_book() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let preview = connection.preview(&limit(Side::Buy, "90000.00")).unwrap();
    assert!(preview.is_acceptable());
    assert_eq!(preview.best_bid, Some(d("89999.50")));
    assert_eq!(preview.best_ask, Some(d("90000.50")));
    assert_eq!(preview.quote_size, Some(d("90")));
    // Below the ask, so it rests: the account's maker rate of 0.15% on 90.
    assert_eq!(preview.fees, Some(d("0.135")));
    assert_eq!(preview.order_total, Some(d("90.135")));
    assert_eq!(writes(&fake, "POST"), 0, "the order itself is never posted");
    assert!(fake.with_state(|s| {
        s.requests_seen
            .contains(&"POST /api/v3/order/test".to_owned())
    }));
    assert_eq!(fake.with_state(|s| s.orders.len()), 0);
}

#[test]
fn a_preview_says_why_binance_would_refuse() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let off_tick = connection.preview(&limit(Side::Buy, "90000.005")).unwrap();
    assert!(!off_tick.is_acceptable());
    assert_eq!(off_tick.problems[0].code.as_deref(), Some("-1013"));
    assert!(off_tick.problems[0].text.contains("PRICE_FILTER"));

    let mut broke = limit(Side::Buy, "90000.00");
    if let OrderKind::Limit { base_size, .. } = &mut broke.kind {
        *base_size = d("99999");
    }
    let refused = connection.preview(&broke).unwrap();
    assert_eq!(refused.problems[0].code.as_deref(), Some("-2010"));
}

#[test]
fn a_preview_that_cannot_ask_binance_is_an_error_not_a_pass() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.revoked = true);
    let error = connection
        .preview(&limit(Side::Buy, "90000.00"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
}

#[test]
fn a_stop_and_a_post_only_order_use_binances_own_types() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let stop = OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side: Side::Sell,
        kind: OrderKind::StopLimit {
            base_size: d("0.001"),
            stop_price: d("85000.00"),
            limit_price: d("84900.00"),
            direction: StopDirection::Down,
            tif: TimeInForce::GoodTilCancelled,
        },
    };
    connection.place(&stop, &ClientOrderId::new("s")).unwrap();
    let mut maker = limit(Side::Buy, "80000.00");
    if let OrderKind::Limit { post_only, .. } = &mut maker.kind {
        *post_only = true;
    }
    connection.place(&maker, &ClientOrderId::new("m")).unwrap();
    let sent: Vec<String> = fake
        .server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.query().to_owned())
        .collect();
    assert!(sent[0].contains("type=STOP_LOSS_LIMIT") && sent[0].contains("stopPrice=85000.00"));
    assert!(sent[1].contains("type=LIMIT_MAKER") && !sent[1].contains("timeInForce"));
}

#[test]
fn a_quote_sized_market_buy_sends_the_amount_to_spend() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let spend = OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d("25")),
        },
    };
    connection.place(&spend, &ClientOrderId::new("q")).unwrap();
    let query = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap()
        .query()
        .to_owned();
    assert!(query.contains("type=MARKET") && query.contains("quoteOrderQty=25"));
    assert!(!query.contains("quantity="));
}

#[test]
fn a_cancel_is_a_signed_delete_for_that_market_and_number() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "c1");
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    let request = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.method == "DELETE")
        .unwrap();
    assert!(request.query().starts_with("symbol=BTCUSDT&orderId=1&"));
    assert!(request.header("x-mbx-apikey").is_some());
}

#[test]
fn a_cancel_of_an_order_that_is_not_open_says_what_became_of_it() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let filled = place(connection.as_ref(), "a");
    let cancelled = place(connection.as_ref(), "b");
    fake.set_order(filled.as_str(), "FILLED", "0.001");
    connection.cancel(std::slice::from_ref(&cancelled)).unwrap();
    let results = connection
        .cancel(&[
            filled,
            cancelled,
            OrderId::new("BTCUSDT:999"),
            OrderId::new("garbled"),
        ])
        .unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);
    assert_eq!(results[1].outcome, CancelOutcome::NotFound);
    assert_eq!(results[2].outcome, CancelOutcome::NotFound);
    assert!(matches!(results[3].outcome, CancelOutcome::Rejected(_)));
}

#[test]
fn a_cancel_whose_answer_is_lost_is_unknown_and_a_dead_key_stops_the_rest() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let first = place(connection.as_ref(), "a");
    let second = place(connection.as_ref(), "b");
    fake.with_state(|s| s.status_for_next_write = Some(503));
    let results = connection.cancel(&[first, second.clone()]).unwrap();
    assert!(matches!(results[0].outcome, CancelOutcome::Unknown(_)));
    assert_eq!(results[1].outcome, CancelOutcome::Requested);

    fake.with_state(|s| s.revoked = true);
    let error = connection.cancel(&[second]).unwrap_err();
    assert_eq!(
        error.kind,
        ErrorKind::Auth,
        "nothing was done, so it is an error"
    );
}

#[test]
fn an_order_cannot_be_edited_in_place() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "c");
    let order = connection.order(&id).unwrap();
    let change = OrderChange {
        price: Some(d("89000")),
        ..OrderChange::default()
    };
    for error in [
        connection.preview_edit(&order, &change).unwrap_err(),
        connection.amend(&order, &change).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert!(error.to_string().contains("Cancel it"), "{error}");
    }
    assert_eq!(writes(&fake, "DELETE") + writes(&fake, "POST"), 1);
}

#[test]
fn one_order_is_read_by_market_and_number_and_a_missing_one_is_not_found() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "client-9");
    let order = connection.order(&id).unwrap();
    assert_eq!(order.id, id);
    assert_eq!(order.client_id.unwrap().as_str(), "client-9");
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.limit_price, Some(d("90000")));
    assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
    for missing in ["BTCUSDT:77", "not-an-id"] {
        let error = connection.order(&OrderId::new(missing)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{missing}");
    }
}

#[test]
fn open_orders_are_every_market_at_once_and_exclude_finished_ones() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let open = place(connection.as_ref(), "a");
    let done = place(connection.as_ref(), "b");
    fake.set_order(done.as_str(), "FILLED", "0.001");
    let orders = connection.open_orders().unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].id, open);
    let request = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == "/api/v3/openOrders")
        .unwrap();
    assert!(
        !request.query().contains("symbol="),
        "no market is named, so every market is listed"
    );
}

#[test]
fn history_is_the_latest_orders_of_the_markets_in_use_newest_first() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let a = place(connection.as_ref(), "a");
    let b = place(connection.as_ref(), "b");
    fake.set_order(a.as_str(), "FILLED", "0.001");
    let all = connection
        .order_history(&HistoryFilter::default(), None)
        .unwrap();
    let ids: Vec<&str> = all.items.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, [b.as_str(), a.as_str()]);
    assert!(all.next_cursor.is_none(), "Binance has no older page");
    let filled = connection
        .order_history(
            &HistoryFilter {
                statuses: vec![OrderStatus::Filled],
                product: Some(ProductId::new("BTCUSDT")),
                limit: 5,
                ..HistoryFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(filled.items.len(), 1);
    assert_eq!(filled.items[0].id, a);
    assert!(
        connection
            .order_history(&HistoryFilter::default(), Some("2"))
            .unwrap()
            .items
            .is_empty()
    );
}

#[test]
fn fills_are_newest_first_with_fees_in_the_quote_asset() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "a");
    fake.set_order(id.as_str(), "OPEN", "0.0004");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let page = connection.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].size, d("0.0006"));
    assert_eq!(page.items[1].size, d("0.0004"));
    assert_eq!(page.items[0].order_id, id);
    assert_eq!(page.items[0].id, "BTCUSDT:2");
    // The fake charges 0.000001 BTC a trade, at 90000.
    assert_eq!(page.items[0].fee, d("0.09"));
    let one = connection
        .fills(
            &FillFilter {
                order: Some(id),
                limit: 1,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(one.items.len(), 1);
    // A fee paid in BNB is not converted.
    fake.with_state(|s| s.fee_asset = "BNB".to_owned());
    let id = place(connection.as_ref(), "b");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let latest = connection.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(latest.items[0].fee, Decimal::ZERO);
}

#[test]
fn an_order_is_found_by_the_id_we_chose_in_its_market() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "find-me");
    let found = connection
        .find_submission(
            &ClientOrderId::new("find-me"),
            &ProductId::new("BTCUSDT"),
            0,
        )
        .unwrap()
        .expect("found");
    assert_eq!(found.id, id);
    assert!(
        connection
            .find_submission(&ClientOrderId::new("other"), &ProductId::new("BTCUSDT"), 0)
            .unwrap()
            .is_none()
    );
    // Without a market there is no honest answer: searching the markets this session happens to
    // know would call a live order in any other "not found".
    let error = connection
        .find_by_client_id(&ClientOrderId::new("find-me"), 0)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn a_lookup_that_fails_is_an_error_not_an_absence() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    place(connection.as_ref(), "x");
    fake.with_state(|s| s.revoked = true);
    let error = connection
        .find_submission(&ClientOrderId::new("x"), &ProductId::new("BTCUSDT"), 0)
        .unwrap_err();
    assert_ne!(error.kind, ErrorKind::NotFound);
}

#[test]
fn a_cancel_that_may_have_gone_through_is_unknown_not_rejected() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "c");
    // Binance's -1007 ("execution status unknown") comes as a plain 400.
    fake.with_state(|s| s.status_for_next_write = Some(400));
    let results = connection.cancel(&[id]).unwrap();
    assert!(
        matches!(results[0].outcome, CancelOutcome::Unknown(_)),
        "{:?}",
        results[0].outcome
    );
}

#[test]
fn a_404_is_not_proof_that_an_order_does_not_exist() {
    // Only Binance's own -2013 says so. A bare 404 is a wrong path or a proxy.
    let server = MockServer::start(|request| match request.path() {
        "/api/v3/time" => Reply::json(200, r#"{"serverTime":1700000000000}"#),
        "/sapi/v1/account/apiRestrictions" => Reply::json(
            200,
            r#"{"enableReading":true,"enableSpotAndMarginTrading":true}"#,
        ),
        "/api/v3/account" => Reply::json(200, r#"{"canTrade":true,"uid":1,"balances":[]}"#),
        _ => Reply::json(404, "{}"),
    });
    let connection = Binance
        .connect(
            &credentials(),
            &Env::default().with_loopback_base_url(server.url.clone()),
        )
        .unwrap();
    let error = connection
        .find_submission(&ClientOrderId::new("x"), &ProductId::new("BTCUSDT"), 0)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

fn trade_queries(fake: &FakeBinance, path: &str) -> Vec<String> {
    fake.server
        .requests()
        .into_iter()
        .filter(|r| r.path() == path)
        .map(|r| r.query().to_owned())
        .collect()
}

fn param(query: &str, key: &str) -> Option<i64> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
        .and_then(|v| v.parse().ok())
}

#[test]
fn a_range_of_more_than_a_day_is_asked_a_day_at_a_time() {
    const DAY: i64 = 86_400_000;
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    place(connection.as_ref(), "a");
    let end = 10 * DAY;
    let filter = HistoryFilter {
        start_ms: Some(end - 3 * DAY),
        end_ms: Some(end),
        product: Some(ProductId::new("BTCUSDT")),
        limit: 50,
        ..HistoryFilter::default()
    };
    connection.order_history(&filter, None).unwrap();
    let queries = trade_queries(&fake, "/api/v3/allOrders");
    assert!(queries.len() >= 3, "{queries:?}");
    for query in &queries {
        let (start, stop) = (
            param(query, "startTime").unwrap(),
            param(query, "endTime").unwrap(),
        );
        assert!(stop - start < DAY, "{query}");
        assert!(start >= end - 3 * DAY && stop <= end, "{query}");
    }
    assert_eq!(param(&queries[0], "endTime"), Some(end), "newest first");

    // The same for fills, and never more than the cap, however long the range.
    let filter = FillFilter {
        start_ms: Some(0),
        end_ms: Some(end),
        product: Some(ProductId::new("BTCUSDT")),
        ..FillFilter::default()
    };
    connection.fills(&filter, None).unwrap();
    let queries = trade_queries(&fake, "/api/v3/myTrades");
    assert_eq!(queries.len(), 7);
    for query in &queries {
        assert!(param(query, "endTime").unwrap() - param(query, "startTime").unwrap() < DAY);
    }
}

#[test]
fn fills_of_one_order_never_send_a_time_range_and_are_cut_to_it_here() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "a");
    fake.set_order(id.as_str(), "OPEN", "0.0004");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let all = connection
        .fills(
            &FillFilter {
                order: Some(id.clone()),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(all.items.len(), 2);
    let latest = all.items[0].time_ms;
    let some = connection
        .fills(
            &FillFilter {
                order: Some(id),
                start_ms: Some(latest),
                end_ms: Some(latest + 1_000),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(some.items.len(), 1);
    for query in trade_queries(&fake, "/api/v3/myTrades") {
        assert!(
            !query.contains("startTime") && !query.contains("endTime"),
            "{query}"
        );
    }
}

#[test]
fn an_account_without_a_number_is_refused_rather_than_given_a_shared_one() {
    let server = MockServer::start(|request| match request.path() {
        "/api/v3/time" => Reply::json(200, r#"{"serverTime":1700000000000}"#),
        "/sapi/v1/account/apiRestrictions" => Reply::json(
            200,
            r#"{"enableReading":true,"enableSpotAndMarginTrading":true}"#,
        ),
        _ => Reply::json(200, r#"{"canTrade":true,"balances":[]}"#),
    });
    let error = Binance
        .connect(
            &credentials(),
            &Env::default().with_loopback_base_url(server.url.clone()),
        )
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
}

fn executions_after(
    connection: &dyn Connection,
    after: Option<&str>,
    limit: u32,
) -> crate::error::Result<crate::model::orders::Executions> {
    connection.executions_after(&ProductId::new("BTCUSDT"), after, limit)
}

#[test]
fn every_execution_is_read_oldest_first_by_a_connection_that_never_saw_the_market() {
    let fake = FakeBinance::start();
    let id = place(connect(&fake).as_ref(), "a");
    for filled in ["0.0002", "0.0004", "0.0006", "0.0008", "0.001"] {
        fake.set_order(id.as_str(), "OPEN", filled);
    }
    // A new session knows of no market: the latest-fills list is empty, the history is not.
    let connection = connect(&fake);
    let latest = connection.fills(&FillFilter::default(), None).unwrap();
    assert!(latest.items.is_empty());

    let mut seen: Vec<String> = Vec::new();
    loop {
        let page =
            executions_after(connection.as_ref(), seen.last().map(String::as_str), 2).unwrap();
        seen.extend(page.items.iter().map(|e| e.fill.id.clone()));
        if !page.more {
            break;
        }
    }
    assert_eq!(seen.len(), 5);
    let numbers: Vec<i64> = seen
        .iter()
        .map(|id| id.rsplit(':').next().unwrap().parse().unwrap())
        .collect();
    assert!(numbers.is_sorted_by(|a, b| a < b), "{numbers:?}");

    // Nothing new, then only what is new.
    let last = seen.last().unwrap();
    let page = executions_after(connection.as_ref(), Some(last), 0).unwrap();
    assert!(page.items.is_empty() && !page.more);
    let id = place(connection.as_ref(), "b");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let page = executions_after(connection.as_ref(), Some(last), 0).unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].fill.order_id, id);
    for query in trade_queries(&fake, "/api/v3/myTrades") {
        assert!(!query.contains("startTime"), "{query}");
    }
}

#[test]
fn an_execution_keeps_the_fee_in_the_asset_it_was_paid_in() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.fee_asset = "BNB".to_owned());
    let id = place(connection.as_ref(), "a");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let page = executions_after(connection.as_ref(), None, 0).unwrap();
    assert_eq!(page.items[0].fee_asset, "BNB");
    assert_eq!(page.items[0].fee_paid, d("0.000001"));
    assert_eq!(page.items[0].fill.fee, Decimal::ZERO);
}

#[test]
fn a_history_with_an_execution_that_cannot_be_read_is_an_error_not_a_gap() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "a");
    fake.set_order(id.as_str(), "OPEN", "0.0004");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    let number = fake.with_state(|s| {
        s.trades[0].price = "?".to_owned();
        s.trades[0].id
    });
    let error = executions_after(connection.as_ref(), None, 0).unwrap_err();
    let named = format!("trade BTCUSDT:{number}");
    assert!(error.user_text.contains(&named), "{}", error.user_text);
}

#[test]
fn a_trade_of_another_market_is_no_place_to_continue_from() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    for after in ["ETHUSDT:1", "1", ""] {
        let error = executions_after(connection.as_ref(), Some(after), 0).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{after}");
    }
    assert!(trade_queries(&fake, "/api/v3/myTrades").is_empty());
}

#[test]
fn an_execution_with_a_part_missing_is_an_error_not_a_made_up_row() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let id = place(connection.as_ref(), "a");
    fake.set_order(id.as_str(), "FILLED", "0.001");
    for field in [
        "id",
        "orderId",
        "price",
        "qty",
        "commission",
        "commissionAsset",
        "time",
        "isBuyer",
        "isMaker",
    ] {
        fake.with_state(|s| s.trade_without = Some(field));
        let answer = executions_after(connection.as_ref(), None, 0);
        assert!(answer.is_err(), "without {field}");
    }
    fake.with_state(|s| s.trade_without = None);
    assert!(executions_after(connection.as_ref(), None, 0).is_ok());
}

#[test]
fn a_fee_is_not_reported_as_nothing_because_the_market_could_not_be_looked_up() {
    let fake = FakeBinance::start();
    let id = place(connect(&fake).as_ref(), "a");
    fake.set_order(id.as_str(), "FILLED", "0.001");

    // Binance could not be asked: the page is refused, and right once it can be.
    fake.with_state(|s| s.market_info_status = Some(503));
    let connection = connect(&fake);
    assert!(executions_after(connection.as_ref(), None, 0).is_err());
    fake.with_state(|s| s.market_info_status = None);
    let page = executions_after(connection.as_ref(), None, 0).unwrap();
    assert_eq!(page.items[0].fill.fee, d("0.09"), "0.000001 BTC at 90000");

    // Binance no longer has the market: its trades are still read, with the fee as it was taken.
    fake.with_state(|s| s.market_info_status = Some(400));
    let page = executions_after(connect(&fake).as_ref(), None, 0).unwrap();
    assert_eq!(page.items[0].fee_paid, d("0.000001"));
    assert_eq!(page.items[0].fee_asset, "BTC");
}
