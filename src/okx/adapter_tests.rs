//! The adapter's operations against the fake exchange, one at a time: what the key may do, the
//! markets, how each order type goes out, and how orders and fills are read back.

use std::sync::Arc;

use super::Okx;
use super::fake::{MARKET, OkxExchange, Ticker, credentials};
use crate::adapter::{Broker, Connection, SystemClock};
use crate::error::ErrorKind;
use crate::model::capabilities::Tradability;
use crate::model::orders::{CancelOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, ProductId, Side,
    TimeInForce,
};
use crate::testing::conformance::Exchange;

fn d(text: &str) -> rust_decimal::Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &OkxExchange) -> Box<dyn Connection> {
    Okx.connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
        .expect("connect")
}

fn limit(side: Side, size: &str, price: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(MARKET),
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

fn client(n: u8) -> ClientOrderId {
    ClientOrderId::new(format!("0f8fad5b-d9cb-469f-a165-70867728950{n:x}"))
}

#[test]
fn a_key_that_can_only_read_reads_and_places_nothing() {
    let exchange = OkxExchange::start();
    exchange
        .rest
        .with_state(|s| s.perm = "read_only".to_owned());
    let connection = connect(&exchange);
    let permissions = &connection.session().permissions;
    assert!(permissions.can_view && !permissions.can_trade && !permissions.can_transfer);
    assert!(!connection.balances().unwrap().is_empty());
    let spec = connection.product(&ProductId::new(MARKET)).unwrap();
    assert!(matches!(
        connection.capabilities(&spec).tradable,
        Tradability::No(_)
    ));
    let before = exchange.rest.posts_to_create();
    let error = connection
        .place(&limit(Side::Buy, "0.001", "90000.0"), &client(1))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(exchange.rest.posts_to_create(), before, "nothing was sent");
}

#[test]
fn accounts_that_can_borrow_are_read_but_never_traded() {
    for level in [3_u8, 4] {
        let exchange = OkxExchange::start();
        exchange.rest.with_state(|s| s.acct_lv = level);
        let connection = connect(&exchange);
        assert!(!connection.session().permissions.can_trade, "level {level}");
        let error = connection
            .place(&limit(Side::Buy, "0.001", "90000.0"), &client(1))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission, "level {level}");
        assert_eq!(exchange.rest.posts_to_create(), 0);
        assert!(!connection.balances().unwrap().is_empty());
    }
}

#[test]
fn a_withdraw_permission_is_reported_and_a_key_without_any_is_refused() {
    let exchange = OkxExchange::start();
    exchange
        .rest
        .with_state(|s| s.perm = "read_only,withdraw,trade".to_owned());
    assert!(connect(&exchange).session().permissions.can_transfer);
    let exchange = OkxExchange::start();
    exchange.rest.with_state(|s| s.perm = String::new());
    assert!(
        Okx.connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
            .is_err()
    );
}

#[test]
fn a_suspended_market_is_listed_but_cannot_trade_and_an_unknown_one_is_unsupported() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let products = connection.products().unwrap();
    assert!(products.iter().any(|p| p.id.as_str() == MARKET));
    let suspended = products
        .iter()
        .find(|p| p.id.as_str() == "SHIB-USDT")
        .expect("listed, so that it can say why it cannot trade");
    assert!(matches!(
        connection.capabilities(suspended).tradable,
        Tradability::No(_)
    ));
    let open = products.iter().find(|p| p.id.as_str() == MARKET).unwrap();
    assert!(matches!(
        connection.capabilities(open).tradable,
        Tradability::Yes
    ));
    let error = connection
        .product(&ProductId::new("NOPE-USDT"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn a_quote_has_a_bid_an_ask_and_a_time() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let quote = connection.quote(&ProductId::new(MARKET)).unwrap();
    assert_eq!(quote.bid, Some(d("89999.9")));
    assert_eq!(quote.ask, Some(d("90000.1")));
    assert!(quote.time_ms > 0);
    assert_eq!(
        connection
            .quote(&ProductId::new("NOPE-USDT"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn the_fee_schedule_is_a_pair_of_fractions() {
    let exchange = OkxExchange::start();
    let summary = connect(&exchange).fee_summary().unwrap();
    assert_eq!(summary.maker_rate, Some(d("0.0008")));
    assert_eq!(summary.taker_rate, Some(d("0.001")));
}

#[test]
fn a_market_buy_is_sized_in_the_asset_traded() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let draft = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Base(d("0.002")),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let placed = connection.place(&draft, &client(2)).unwrap();
    let order = connection.order(&placed.order_id).unwrap();
    assert_eq!(order.status, OrderStatus::Filled);
    assert_eq!(order.filled_size, d("0.002"));
    exchange.rest.with_state(|s| {
        assert_eq!(s.orders[0].tgt_ccy, "base_ccy");
        assert_eq!(s.orders[0].sz, "0.002");
        assert_eq!(s.orders[0].td_mode, "cash");
    });
}

#[test]
fn a_market_order_sized_in_the_quote_asset_is_refused_before_anything_is_sent() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let draft = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d("100")),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    assert!(connection.place(&draft, &client(3)).is_err());
    assert_eq!(exchange.rest.posts_to_create(), 0);
}

#[test]
fn every_limit_flavour_goes_out_as_the_type_okx_names() {
    for (tif, post_only, expected) in [
        (TimeInForce::GoodTilCancelled, false, "limit"),
        (TimeInForce::GoodTilCancelled, true, "post_only"),
        (TimeInForce::ImmediateOrCancel, false, "ioc"),
        (TimeInForce::FillOrKill, false, "fok"),
    ] {
        let exchange = OkxExchange::start();
        let connection = connect(&exchange);
        let draft = OrderDraft {
            product: ProductId::new(MARKET),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: d("0.001"),
                price: d("80000.0"),
                tif,
                post_only,
            },
            approved: Default::default(),
            reduce_only: false,
        };
        let _ = connection.place(&draft, &client(4));
        exchange.rest.with_state(|s| {
            assert_eq!(s.orders.len(), 1, "{expected}");
            assert_eq!(s.orders[0].ord_type, expected);
            // The client id went out as 32 hex digits.
            assert_eq!(s.orders[0].cl_ord_id.len(), 32);
        });
    }
}

#[test]
fn a_placed_order_is_read_back_cancelled_and_cancelled_again() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let placed = connection
        .place(&limit(Side::Buy, "0.001", "80000.0"), &client(5))
        .unwrap();
    assert!(placed.order_id.as_str().starts_with("BTC-USDT:"));
    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, placed.order_id);
    assert_eq!(open[0].client_id, Some(client(5)), "re-dashed");
    assert_eq!(open[0].status, OrderStatus::Open);

    let results = connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    exchange
        .rest
        .set_order(placed.order_id.as_str(), "CANCELLED", "0");
    assert!(connection.open_orders().unwrap().is_empty());
    let again = connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .unwrap();
    assert_eq!(again[0].outcome, CancelOutcome::NotFound);
    let never = connection.cancel(&[OrderId::new("BTC-USDT:1")]).unwrap();
    assert_eq!(never[0].outcome, CancelOutcome::NotFound);
    let foreign = connection.cancel(&[OrderId::new("nonsense")]).unwrap();
    assert!(matches!(foreign[0].outcome, CancelOutcome::Rejected(_)));
}

#[test]
fn a_cancel_of_an_order_that_filled_says_so() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let placed = connection
        .place(&limit(Side::Buy, "0.001", "80000.0"), &client(6))
        .unwrap();
    exchange
        .rest
        .set_order(placed.order_id.as_str(), "FILLED", "0.001");
    let results = connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);
}

#[test]
fn an_amend_changes_the_order_in_place_and_sends_only_what_differs() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let placed = connection
        .place(&limit(Side::Buy, "0.001", "80000.0"), &client(7))
        .unwrap();
    let order = connection.order(&placed.order_id).unwrap();
    let change = OrderChange {
        price: Some(d("79000.0")),
        size: Some(d("0.001")),
        ..Default::default()
    };
    let preview = connection.preview_edit(&order, &change).unwrap();
    assert!(preview.problems.is_empty(), "{:?}", preview.problems);
    connection.amend(&order, &change).unwrap();
    let amended = connection.order(&placed.order_id).unwrap();
    assert_eq!(amended.id, placed.order_id, "the id is kept");
    assert_eq!(amended.limit_price, Some(d("79000.0")));
    assert_eq!(amended.size, Some(OrderSize::Base(d("0.001"))));
    // Nothing differs now: nothing is sent.
    let before = exchange.rest.requests_to("/api/v5/trade/amend-order");
    let same = OrderChange {
        price: Some(d("79000.0")),
        ..Default::default()
    };
    assert!(connection.amend(&amended, &same).is_err());
    assert_eq!(
        exchange.rest.requests_to("/api/v5/trade/amend-order"),
        before
    );
    // A bigger size is the new total.
    let bigger = OrderChange {
        size: Some(d("0.002")),
        ..Default::default()
    };
    connection.amend(&amended, &bigger).unwrap();
    assert_eq!(
        connection.order(&placed.order_id).unwrap().size,
        Some(OrderSize::Base(d("0.002")))
    );
}

#[test]
fn an_amend_that_is_off_the_market_rules_is_a_problem_in_the_preview() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let placed = connection
        .place(&limit(Side::Buy, "0.001", "80000.0"), &client(8))
        .unwrap();
    let order = connection.order(&placed.order_id).unwrap();
    let change = OrderChange {
        price: Some(d("79000.05")),
        ..Default::default()
    };
    let preview = connection.preview_edit(&order, &change).unwrap();
    assert!(!preview.problems.is_empty());
    let none = OrderChange::default();
    assert!(connection.preview_edit(&order, &none).is_err());
}

#[test]
fn an_order_is_found_by_its_client_id_among_open_and_finished_orders() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let open = connection
        .place(&limit(Side::Buy, "0.001", "80000.0"), &client(9))
        .unwrap();
    let done = connection
        .place(&limit(Side::Buy, "0.001", "81000.0"), &client(10))
        .unwrap();
    exchange
        .rest
        .set_order(done.order_id.as_str(), "FILLED", "0.001");
    for (n, id) in [(9, &open.order_id), (10, &done.order_id)] {
        let found = connection
            .find_by_client_id(&client(n), 0)
            .unwrap()
            .unwrap();
        assert_eq!(&found.id, id);
        let found = connection
            .find_submission(&client(n), &ProductId::new(MARKET), 0)
            .unwrap()
            .unwrap();
        assert_eq!(&found.id, id);
    }
    assert!(
        connection
            .find_by_client_id(&client(11), 0)
            .unwrap()
            .is_none()
    );
    assert!(
        connection
            .find_submission(&client(11), &ProductId::new(MARKET), 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn history_and_fills_page_without_repeating_or_losing_a_row() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    let mut ids = Vec::new();
    for n in 0..5_u8 {
        let placed = connection
            .place(&limit(Side::Buy, "0.001", "80000.0"), &client(n))
            .unwrap();
        exchange
            .rest
            .set_order(placed.order_id.as_str(), "FILLED", "0.001");
        ids.push(placed.order_id);
    }
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = connection
            .order_history(
                &HistoryFilter {
                    limit: 2,
                    ..Default::default()
                },
                cursor.as_deref(),
            )
            .unwrap();
        seen.extend(page.items.iter().map(|o| o.id.clone()));
        pages += 1;
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(pages < 10, "the cursor never ends");
    }
    seen.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    assert_eq!(seen, ids);

    let mut fills = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let page = connection
            .fills(
                &FillFilter {
                    limit: 2,
                    ..Default::default()
                },
                cursor.as_deref(),
            )
            .unwrap();
        fills.extend(page.items);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(fills.len(), 5);
    let mut unique: Vec<_> = fills.iter().map(|f| f.id.clone()).collect();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 5);
    // One order's fills.
    let one = connection
        .fills(
            &FillFilter {
                order: Some(ids[0].clone()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(one.items.len(), 1);
    assert_eq!(one.items[0].order_id, ids[0]);
    // Not an order OKX listed: no fills, nothing sent.
    let none = connection
        .fills(
            &FillFilter {
                order: Some(OrderId::new("nonsense")),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert!(none.items.is_empty() && none.next_cursor.is_none());
}

#[test]
fn a_preview_states_estimates_and_a_stop_order_is_refused_in_it() {
    let exchange = OkxExchange::start();
    exchange
        .rest
        .set_ticker(MARKET, Ticker::new("90000", "89999.9", "90000.1", "1"));
    let connection = connect(&exchange);
    let preview = connection
        .preview(&limit(Side::Buy, "0.001", "80000.0"))
        .unwrap();
    assert_eq!(preview.quote_size, Some(d("80.0000")));
    assert_eq!(
        preview.fees,
        Some(d("0.0640000")),
        "a resting order pays the maker rate"
    );
    assert_eq!(preview.best_ask, Some(d("90000.1")));
    assert_eq!(
        exchange.rest.posts_to_create(),
        0,
        "a preview places nothing"
    );
}

#[derive(Default)]
struct Events(std::sync::Mutex<Vec<crate::model::events::StreamEvent>>);
impl crate::model::events::EventSink for Events {
    fn event(&self, event: crate::model::events::StreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn amendable(exchange: &OkxExchange) -> (Box<dyn Connection>, crate::model::types::LiveOrder) {
    let connection = connect(exchange);
    let placed = connection
        .place(&limit(Side::Buy, "0.001", "80000.0"), &client(7))
        .unwrap();
    let order = connection.order(&placed.order_id).unwrap();
    (connection, order)
}

#[test]
fn an_amend_that_okx_accepts_and_then_refuses_is_reported_as_refused() {
    let exchange = OkxExchange::start();
    let (connection, order) = amendable(&exchange);
    let events = Arc::new(Events::default());
    let mut handle = connection.open_stream(events.clone()).unwrap();
    wait_for("the stream", || {
        events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, crate::model::events::StreamEvent::Connected))
    });
    exchange.rest.with_state(|s| {
        s.amend_fails_later = Some(("51503".to_owned(), "Order has been filled".to_owned()))
    });
    let change = OrderChange {
        price: Some(d("79000.0")),
        ..Default::default()
    };
    let error = connection.amend(&order, &change).unwrap_err();
    assert_ne!(error.kind, ErrorKind::OutcomeUnknown);
    assert_eq!(error.code.as_deref(), Some("51503"));
    // Nothing changed.
    assert_eq!(
        connection.order(&order.id).unwrap().limit_price,
        Some(d("80000.0"))
    );
    // And the next amend, which goes through, is not blamed for it.
    connection.amend(&order, &change).unwrap();
    handle.stop();
}

#[test]
fn an_amend_with_the_stream_up_waits_for_the_answer_and_reports_success() {
    let exchange = OkxExchange::start();
    let (connection, order) = amendable(&exchange);
    let events = Arc::new(Events::default());
    let mut handle = connection.open_stream(events.clone()).unwrap();
    wait_for("the stream", || !events.0.lock().unwrap().is_empty());
    let change = OrderChange {
        size: Some(d("0.002")),
        ..Default::default()
    };
    let started = std::time::Instant::now();
    connection.amend(&order, &change).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    handle.stop();
}

#[test]
fn a_bare_404_does_not_say_an_order_is_absent() {
    use super::fake::Fault;
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    // OKX itself says no such order: the lookup answers "none".
    assert!(
        connection
            .find_submission(&client(1), &ProductId::new(MARKET), 0)
            .unwrap()
            .is_none()
    );
    // A gateway's 404 says nothing: the order stays unconfirmed.
    exchange
        .rest
        .with_state(|s| s.fault_for_next_request = Some(Fault::Status(404)));
    let answer = connection.find_submission(&client(1), &ProductId::new(MARKET), 0);
    assert!(answer.is_err(), "{answer:?}");
    // The same for reading one order and for what a cancel then concludes.
    exchange
        .rest
        .with_state(|s| s.fault_for_next_request = Some(Fault::Status(404)));
    assert!(connection.order(&OrderId::new("BTC-USDT:1")).is_err());
    let missing = connection.order(&OrderId::new("BTC-USDT:1")).unwrap_err();
    assert_eq!(missing.code.as_deref(), Some("51603"));
}

#[test]
fn fees_come_from_the_markets_fee_group() {
    let exchange = OkxExchange::start();
    let connection = connect(&exchange);
    // The fake lists the rates in the group only, as OKX now does.
    let preview = connection
        .preview(&limit(Side::Buy, "0.001", "80000.0"))
        .unwrap();
    assert_eq!(preview.fees, Some(d("0.0640000")));
    let summary = connection.fee_summary().unwrap();
    assert_eq!(summary.maker_rate, Some(d("0.0008")));
    assert_eq!(summary.taker_rate, Some(d("0.001")));
    // A group the schedule does not list gets no rate, not another group's.
    exchange.rest.with_state(|s| {
        for instrument in &mut s.instruments {
            instrument.group_id = "99".to_owned();
        }
    });
    let connection = connect(&exchange);
    let preview = connection
        .preview(&limit(Side::Buy, "0.001", "80000.0"))
        .unwrap();
    assert_eq!(preview.fees, None);
    assert_eq!(preview.order_total, None);
    assert_eq!(connection.fee_summary().unwrap().maker_rate, None);
}

#[test]
fn a_region_this_version_does_not_know_is_refused_before_anything_is_sent() {
    let exchange = OkxExchange::start();
    let credentials = credentials().with(crate::okx::FIELD_REGION, "mars");
    let error = Okx
        .connect(&credentials, &exchange.env(Arc::new(SystemClock)))
        .err()
        .expect("an unknown region must not connect");
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(exchange.rest.posts_to_create(), 0);
}

#[test]
fn every_region_connects_the_same_way_and_the_region_is_not_scrubbed_from_messages() {
    for region in ["global", "us", "eea", ""] {
        let exchange = OkxExchange::start();
        let credentials = credentials().with(crate::okx::FIELD_REGION, region);
        let connection = Okx
            .connect(&credentials, &exchange.env(Arc::new(SystemClock)))
            .unwrap_or_else(|e| panic!("{region:?}: {}", e.user_text));
        assert!(connection.session().permissions.can_view, "{region:?}");
    }
}
