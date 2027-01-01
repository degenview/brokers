//! The Alpaca connection against the stateful fake (see `fake.rs`): what each call asks for, what
//! it makes of the answer, and the failures that must not repeat or hide an order.
//!
//! The fake's shapes are constructed from the OpenAPI specification, not observed.

use std::sync::Arc;
use std::time::Duration;

use rust_decimal::Decimal;

use super::fake::{
    AlpacaExchange, FakeAlpaca, KEY_ID, MARKET, SECRET_KEY, WHOLE_MARKET, credentials,
};
use crate::adapter::{Clock, Connection, SystemClock};
use crate::error::ErrorKind;
use crate::model::capabilities::Tradability;
use crate::model::orders::{CancelOutcome, EditOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType, ProductId,
    Side, StopDirection, TimeInForce,
};
use crate::testing::conformance::Exchange;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &AlpacaExchange) -> Box<dyn Connection> {
    exchange
        .broker()
        .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
        .expect("connects")
}

fn limit(symbol: &str, side: Side, size: &str, price: &str, tif: TimeInForce) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(symbol),
        side,
        kind: OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

fn place(connection: &dyn Connection, draft: &OrderDraft, client: &str) -> OrderId {
    connection
        .place(draft, &ClientOrderId::new(client))
        .expect("placed")
        .order_id
}

fn rest(exchange: &AlpacaExchange) -> &FakeAlpaca {
    &exchange.rest
}

#[test]
fn both_environments_connect_and_say_what_the_key_can_do() {
    for paper in [false, true] {
        let exchange = AlpacaExchange::start(paper);
        let connection = connect(&exchange);
        let session = connection.session();
        assert!(session.permissions.can_view && session.permissions.can_trade);
        assert!(!session.permissions.can_transfer);
        assert_eq!(session.accounts.len(), 1);
        assert_eq!(session.accounts[0].id, exchange.account());
        assert_eq!(
            session.accounts[0].label,
            if paper {
                "Paper account"
            } else {
                "Brokerage account"
            }
        );
        assert_eq!(
            connection.broker().as_str(),
            if paper { "alpaca-paper" } else { "alpaca" }
        );
    }
}

#[test]
fn a_wrong_key_is_an_authentication_error_that_names_the_environment() {
    let exchange = AlpacaExchange::start(false);
    let wrong = crate::secret::Credentials::new()
        .with(super::FIELD_KEY_ID, KEY_ID)
        .with(super::FIELD_SECRET_KEY, "not-the-secret");
    let error = exchange
        .broker()
        .connect(&wrong, &exchange.env(Arc::new(SystemClock)))
        .err()
        .expect("refused");
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.to_string().contains("live account"), "{error}");
    let paper = AlpacaExchange::start(true);
    let error = paper
        .broker()
        .connect(&wrong, &paper.env(Arc::new(SystemClock)))
        .err()
        .expect("refused");
    assert!(error.to_string().contains("paper account"), "{error}");
}

#[test]
fn missing_fields_are_asked_for_before_anything_is_sent() {
    let exchange = AlpacaExchange::start(false);
    let only_key = crate::secret::Credentials::new().with(super::FIELD_KEY_ID, KEY_ID);
    let error = exchange
        .broker()
        .connect(&only_key, &exchange.env(Arc::new(SystemClock)))
        .err()
        .expect("refused");
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(rest(&exchange).server.request_count(), 0);
}

#[test]
fn an_account_that_cannot_trade_says_why_and_nothing_is_sent() {
    let exchange = AlpacaExchange::start(false);
    rest(&exchange).with_state(|s| s.trading_blocked = true);
    let connection = connect(&exchange);
    assert!(!connection.session().permissions.can_trade);
    let spec = connection.product(&ProductId::new(MARKET)).unwrap();
    let capabilities = connection.capabilities(&spec);
    let Tradability::No(reason) = &capabilities.tradable else {
        panic!("blocked");
    };
    assert!(reason.contains("blocked trading"), "{reason}");
    let error = connection
        .place(&exchange.draft(), &ClientOrderId::new("c1"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(exchange.order_posts(), 0);
    // An account that is not active at all is the same.
    let inactive = AlpacaExchange::start(false);
    rest(&inactive).with_state(|s| s.account_status = "ACCOUNT_UPDATED".to_owned());
    assert!(!connect(&inactive).session().permissions.can_trade);
}

#[test]
fn balances_are_the_cash_and_the_long_positions_with_what_is_held() {
    let exchange = AlpacaExchange::start(false);
    let balances = connect(&exchange).balances().unwrap();
    assert_eq!(balances.len(), 2);
    let cash = balances.iter().find(|b| b.asset == "USD").unwrap();
    assert_eq!((cash.available, cash.held), (d("10000.00"), Decimal::ZERO));
    let shares = balances.iter().find(|b| b.asset == MARKET).unwrap();
    assert_eq!((shares.available, shares.held), (d("3"), d("2")));
}

#[test]
fn only_stocks_are_listed_and_the_rules_follow_whether_a_stock_splits() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let products = connection.products().unwrap();
    let ids: Vec<&str> = products.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, [MARKET, WHOLE_MARKET], "the crypto asset is left out");
    let split = connection.product(&ProductId::new(MARKET)).unwrap();
    assert_eq!(split.base_increment, d("0.000000001"));
    assert_eq!(split.quote, "USD");
    let whole = connection.product(&ProductId::new(WHOLE_MARKET)).unwrap();
    assert_eq!(whole.base_increment, Decimal::ONE);
    for unknown in ["ZZZZ", "BTC/USD", "../v2/account"] {
        let error = connection.product(&ProductId::new(unknown)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{unknown}");
    }
    // Nothing odd went to the server for the path-shaped one.
    assert!(
        rest(&exchange)
            .with_state(|s| s.requests_seen.clone())
            .iter()
            .all(|r| !r.contains("..")),
    );
}

#[test]
fn a_quote_comes_from_the_free_feed_and_is_stamped_by_alpaca() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    // The fake refuses any feed but the free one, as an account without the paid plan is.
    let quote = connection.quote(&ProductId::new(MARKET)).unwrap();
    assert_eq!(
        (quote.bid, quote.ask, quote.last),
        (Some(d("999.5")), Some(d("1000.5")), Some(d("1000")))
    );
    assert!(quote.time_ms > 1_600_000_000_000);
    assert_eq!(
        connection.quote(&ProductId::new("ZZZZ")).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        connection
            .quote(&ProductId::new("BTC/USD"))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn a_limit_order_goes_out_once_with_the_confirmed_digits_and_reads_back() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "0.5", "999.10", TimeInForce::Day);
    let id = place(connection.as_ref(), &draft, "client-1");
    assert!(super::mapping::is_order_id(id.as_str()));
    assert_eq!(exchange.order_posts(), 1);
    let body = rest(&exchange).with_state(|s| s.order_bodies[0].clone());
    assert_eq!(
        body,
        serde_json::json!({"symbol": MARKET, "side": "buy", "client_order_id": "client-1",
            "type": "limit", "time_in_force": "day", "qty": "0.5", "limit_price": "999.10"})
    );
    let order = connection.order(&id).unwrap();
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.limit_price, Some(d("999.10")));
    assert_eq!(order.size, Some(OrderSize::Base(d("0.5"))));
    assert_eq!(connection.open_orders().unwrap().len(), 1);
    let found = connection
        .find_by_client_id(&ClientOrderId::new("client-1"), 0)
        .unwrap()
        .expect("found by its own id");
    assert_eq!(found.id, id);
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("another"), 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_dollar_sized_market_buy_is_sent_as_a_notional_and_a_dollar_sell_is_never_sent() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let buy = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d("25.00")),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    place(connection.as_ref(), &buy, "m1");
    let body = rest(&exchange).with_state(|s| s.order_bodies[0].clone());
    assert_eq!(body["notional"], "25.00");
    assert_eq!(body["time_in_force"], "day");
    assert!(body.get("qty").is_none());
    let sell = OrderDraft {
        side: Side::Sell,
        ..buy
    };
    assert!(connection.place(&sell, &ClientOrderId::new("m2")).is_err());
    assert_eq!(exchange.order_posts(), 1, "refused before sending");
}

#[test]
fn what_alpaca_cannot_do_is_refused_before_anything_is_sent() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    // Part of a share lasting until cancelled.
    let gtc = limit(
        MARKET,
        Side::Buy,
        "0.5",
        "999",
        TimeInForce::GoodTilCancelled,
    );
    assert!(connection.place(&gtc, &ClientOrderId::new("a")).is_err());
    // A stop on the wrong side of the market for its direction.
    let stop = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Sell,
        kind: OrderKind::StopLimit {
            base_size: d("1"),
            stop_price: d("1100"),
            limit_price: d("1099"),
            direction: StopDirection::Up,
            tif: TimeInForce::GoodTilCancelled,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    assert!(connection.place(&stop, &ClientOrderId::new("b")).is_err());
    // An id that cannot be looked up again.
    assert!(
        connection
            .place(&exchange.draft(), &ClientOrderId::new("has space"))
            .is_err()
    );
    assert_eq!(exchange.order_posts(), 0);
}

#[test]
fn a_refused_order_is_a_refusal_and_a_failed_write_is_never_repeated() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    exchange.refuse_next_order();
    let refused = connection
        .place(&exchange.draft(), &ClientOrderId::new("r1"))
        .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Rejected);
    assert!(
        refused.to_string().contains("insufficient buying power"),
        "{refused}"
    );
    assert_eq!(exchange.orders_created(), 0);

    rest(&exchange).with_state(|s| s.status_after_create = Some(500));
    let failed = connection
        .place(&exchange.draft(), &ClientOrderId::new("r2"))
        .unwrap_err();
    assert_eq!(failed.kind, ErrorKind::OutcomeUnknown);
    assert_eq!(
        exchange.order_posts(),
        2,
        "one attempt each, never repeated"
    );

    exchange.rate_limit_next(1);
    let limited = connection
        .place(&exchange.draft(), &ClientOrderId::new("r3"))
        .unwrap_err();
    assert!(
        matches!(limited.kind, ErrorKind::RateLimited { .. }),
        "{limited:?}"
    );
    assert_eq!(exchange.order_posts(), 3);

    // A reused id may be this very order: it is looked up, not called a refusal.
    let dup = connection
        .place(&exchange.draft(), &ClientOrderId::new("r2"))
        .unwrap_err();
    assert_eq!(dup.kind, ErrorKind::OutcomeUnknown);
}

#[test]
fn a_cancel_is_requested_and_a_cancel_of_a_filled_order_says_so() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), &exchange.draft(), "k1");
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    assert_eq!(
        connection.order(&id).unwrap().status,
        OrderStatus::CancelQueued
    );

    let filled = place(connection.as_ref(), &exchange.draft(), "k2");
    exchange.change_order(filled.as_str(), "FILLED", "0.001", false);
    let results = connection.cancel(&[filled]).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);

    // An id that is not a UUID never reaches a path; an unknown UUID is "not found".
    let before = rest(&exchange).server.request_count();
    let results = connection.cancel(&[OrderId::new("../v2/account")]).unwrap();
    assert!(matches!(results[0].outcome, CancelOutcome::Rejected(_)));
    assert_eq!(rest(&exchange).server.request_count(), before);
    let results = connection
        .cancel(&[OrderId::new("11111111-1111-4111-8111-111111111111")])
        .unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::NotFound);
}

#[test]
fn changing_a_whole_share_order_replaces_it_and_the_old_one_ends_without_a_notice() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let draft = limit(
        MARKET,
        Side::Buy,
        "2",
        "900.00",
        TimeInForce::GoodTilCancelled,
    );
    let id = place(connection.as_ref(), &draft, "e1");
    let order = connection.order(&id).unwrap();
    let change = OrderChange {
        price: Some(d("910.50")),
        size: Some(d("3")),
        stop_price: None,
    };
    let preview = connection.preview_edit(&order, &change).unwrap();
    assert!(preview.problems.is_empty(), "{:?}", preview.problems);
    assert_eq!(preview.quote_size, Some(d("2731.50")));
    let outcome = connection.amend(&order, &change).unwrap();
    let EditOutcome::ReplacedAtomically(new_id) = outcome else {
        panic!("a replacement");
    };
    assert_ne!(new_id, id);
    // Every figure is sent, so the new order is exactly what was reviewed.
    assert_eq!(
        rest(&exchange).with_state(|s| s.patch_bodies[0].clone()),
        serde_json::json!({"qty": "3", "limit_price": "910.50"})
    );
    let old = connection.order(&id).unwrap();
    assert_eq!(old.status, OrderStatus::Cancelled);
    assert!(old.was_replaced());
    let new = connection.order(&new_id).unwrap();
    assert_eq!(
        (new.size, new.limit_price),
        (Some(OrderSize::Base(d("3"))), Some(d("910.50")))
    );
    assert_eq!(connection.open_orders().unwrap().len(), 1);
    // Nothing to change, and a change that is not one, are refused before sending.
    let same = OrderChange {
        price: new.limit_price,
        size: None,
        stop_price: None,
    };
    assert!(connection.amend(&new, &same).is_err());
    assert!(connection.amend(&new, &OrderChange::default()).is_err());
    assert_eq!(rest(&exchange).with_state(|s| s.patch_bodies.len()), 1);
}

#[test]
fn a_stop_limit_is_changed_with_its_stop_and_other_orders_are_not_edited() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let stop = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Sell,
        kind: OrderKind::StopLimit {
            base_size: d("2"),
            stop_price: d("900"),
            limit_price: d("890"),
            direction: StopDirection::Down,
            tif: TimeInForce::GoodTilCancelled,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let id = place(connection.as_ref(), &stop, "s1");
    let order = connection.order(&id).unwrap();
    assert_eq!(order.order_type, OrderType::StopLimit);
    assert_eq!(order.stop_direction, Some(StopDirection::Down));
    let change = OrderChange {
        price: None,
        size: None,
        stop_price: Some(d("880")),
    };
    connection.amend(&order, &change).unwrap();
    assert_eq!(
        rest(&exchange).with_state(|s| s.patch_bodies[0].clone()),
        serde_json::json!({"qty": "2", "limit_price": "890", "stop_price": "880"})
    );

    // A market order, an order for part of a share, and one that is not open yet.
    let market = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Base(d("1")),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let market_id = place(connection.as_ref(), &market, "s2");
    let any = OrderChange {
        price: Some(d("1")),
        size: None,
        stop_price: None,
    };
    let market_order = connection.order(&market_id).unwrap();
    assert!(connection.amend(&market_order, &any).is_err());
    let part = place(connection.as_ref(), &exchange.draft(), "s3");
    let part_order = connection.order(&part).unwrap();
    let error = connection.amend(&part_order, &any).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert!(error.to_string().contains("whole shares"), "{error}");
    assert_eq!(rest(&exchange).with_state(|s| s.patch_bodies.len()), 1);
}

#[test]
fn the_preview_works_out_the_figures_and_names_what_would_be_refused() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let draft = limit(MARKET, Side::Buy, "2", "1000.00", TimeInForce::Day);
    let preview = connection.preview(&draft).unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.order_total, Some(d("2000.00")));
    assert_eq!(
        (preview.best_bid, preview.best_ask),
        (Some(d("999.5")), Some(d("1000.5")))
    );
    assert_eq!(preview.fees, Some(Decimal::ZERO));
    // Previewing places nothing.
    assert_eq!(exchange.order_posts(), 0);

    rest(&exchange).with_state(|s| s.buying_power = "100.00".to_owned());
    let preview = connection.preview(&draft).unwrap();
    assert!(
        preview
            .problems
            .iter()
            .any(|p| p.text.contains("buying power")),
        "{:?}",
        preview.problems
    );

    // More than the account holds to sell: 3 of the 5 shares are available.
    let sell = limit(MARKET, Side::Sell, "4", "1000.00", TimeInForce::Day);
    let preview = connection.preview(&sell).unwrap();
    assert!(
        preview
            .problems
            .iter()
            .any(|p| p.text.contains("3 FAKE available")),
        "{:?}",
        preview.problems
    );

    // What cannot be made at all is said now.
    let gtc = limit(
        MARKET,
        Side::Buy,
        "0.5",
        "999",
        TimeInForce::GoodTilCancelled,
    );
    assert!(!connection.preview(&gtc).unwrap().is_acceptable());

    rest(&exchange).with_state(|s| s.market_open = false);
    let preview = connection.preview(&draft).unwrap();
    assert!(
        preview.warnings.iter().any(|w| w.contains("closed")),
        "{:?}",
        preview.warnings
    );
}

#[test]
fn capabilities_follow_the_stock() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let split = connection.capabilities(&connection.product(&ProductId::new(MARKET)).unwrap());
    assert_eq!(split.tradable, Tradability::Yes);
    assert!(split.quote_sized_market && split.native_edit && split.atomic_replace);
    assert!(!split.post_only && !split.brackets);
    assert_eq!(
        split.order_types,
        [OrderType::Market, OrderType::Limit, OrderType::StopLimit]
    );
    let whole =
        connection.capabilities(&connection.product(&ProductId::new(WHOLE_MARKET)).unwrap());
    assert!(!whole.quote_sized_market, "dollars buy part of a share");
}

#[test]
fn history_pages_by_the_last_order_and_filters_by_product_and_status() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let mut ids = Vec::new();
    for n in 0..5 {
        ids.push(place(
            connection.as_ref(),
            &limit(
                MARKET,
                Side::Buy,
                "1",
                &format!("{}.00", 900 + n),
                TimeInForce::GoodTilCancelled,
            ),
            &format!("h{n}"),
        ));
    }
    place(
        connection.as_ref(),
        &limit(
            WHOLE_MARKET,
            Side::Buy,
            "1",
            "10.00",
            TimeInForce::GoodTilCancelled,
        ),
        "w",
    );
    exchange.change_order(ids[0].as_str(), "FILLED", "1", false);
    let filter = HistoryFilter {
        product: Some(ProductId::new(MARKET)),
        limit: 2,
        ..HistoryFilter::default()
    };
    let first = connection.order_history(&filter, None).unwrap();
    assert_eq!(first.items.len(), 2);
    assert!(first.items.iter().all(|o| o.product.as_str() == MARKET));
    let cursor = first.next_cursor.expect("more to read");
    let second = connection.order_history(&filter, Some(&cursor)).unwrap();
    assert_eq!(second.items.len(), 2);
    let third = connection
        .order_history(&filter, second.next_cursor.as_deref())
        .unwrap();
    assert_eq!(third.items.len(), 1);
    assert!(third.next_cursor.is_none());
    let mut seen: Vec<_> = first
        .items
        .iter()
        .chain(&second.items)
        .chain(&third.items)
        .map(|o| o.id.clone())
        .collect();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 5, "each order once");

    let filled = connection
        .order_history(
            &HistoryFilter {
                statuses: vec![OrderStatus::Filled],
                limit: 50,
                ..HistoryFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(filled.items.len(), 1);
    assert_eq!(filled.items[0].id, ids[0]);
    // A cursor that is not an order's id is ignored, not sent.
    let garbage = connection
        .order_history(&HistoryFilter::default(), Some("o:../etc"))
        .unwrap();
    assert!(!garbage.items.is_empty());
}

#[test]
fn open_orders_are_all_read_across_pages() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    for n in 0..3 {
        place(connection.as_ref(), &exchange.draft(), &format!("o{n}"));
    }
    assert_eq!(connection.open_orders().unwrap().len(), 3);
}

#[test]
fn fills_are_read_newest_first_by_order_and_across_pages() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let a = place(connection.as_ref(), &exchange.draft(), "f1");
    let b = place(connection.as_ref(), &exchange.draft(), "f2");
    exchange.change_order(a.as_str(), "OPEN", "0.0004", false);
    exchange.change_order(a.as_str(), "FILLED", "0.001", false);
    exchange.change_order(b.as_str(), "FILLED", "0.001", false);
    let all = connection
        .fills(
            &FillFilter {
                limit: 50,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(all.items.len(), 3);
    assert!(all.items.windows(2).all(|w| w[0].time_ms >= w[1].time_ms));
    assert_eq!(all.items[0].order_id, b);
    assert_eq!(all.items[0].price, d("1000.00"));
    assert_eq!(all.items[0].fee, Decimal::ZERO);
    let of_a = connection
        .fills(
            &FillFilter {
                order: Some(a.clone()),
                limit: 50,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(of_a.items.len(), 2);
    assert_eq!(
        of_a.items.iter().map(|f| f.size).sum::<Decimal>(),
        d("0.001")
    );
    let page = connection
        .fills(
            &FillFilter {
                limit: 2,
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(page.items.len(), 2);
    let rest_of = connection
        .fills(
            &FillFilter {
                limit: 2,
                ..FillFilter::default()
            },
            page.next_cursor.as_deref(),
        )
        .unwrap();
    assert_eq!(rest_of.items.len(), 1);
    // An id that is not an order's has no fills and sends nothing.
    let before = rest(&exchange).server.request_count();
    let none = connection
        .fills(
            &FillFilter {
                order: Some(OrderId::new("not-an-order")),
                ..FillFilter::default()
            },
            None,
        )
        .unwrap();
    assert!(none.items.is_empty());
    assert_eq!(rest(&exchange).server.request_count(), before);
}

#[test]
fn the_fee_summary_is_commission_free() {
    let exchange = AlpacaExchange::start(false);
    let fees = connect(&exchange).fee_summary().unwrap();
    assert_eq!(
        (fees.maker_rate, fees.taker_rate),
        (Some(Decimal::ZERO), Some(Decimal::ZERO))
    );
}

#[test]
fn the_stream_says_connected_then_reads_updates_sent_as_binary_frames() {
    use crate::model::events::{EventSink, StreamEvent};
    use std::sync::Mutex;
    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    let wait = |ready: &dyn Fn(&[StreamEvent]) -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if ready(&sink.0.lock().unwrap()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out");
    };
    wait(&|events| events.iter().any(|e| matches!(e, StreamEvent::Connected)));
    // The client authenticated and then asked for the order stream, in that order.
    let requests = exchange.stream.requests();
    assert_eq!(requests[0]["action"], "auth");
    assert_eq!(requests[0]["key"], KEY_ID);
    assert_eq!(requests[0]["secret"], SECRET_KEY);
    assert_eq!(requests[1]["action"], "listen");
    assert_eq!(
        requests[1]["data"]["streams"],
        serde_json::json!(["trade_updates"])
    );
    let id = place(connection.as_ref(), &exchange.draft(), "st1");
    exchange.change_order(id.as_str(), "FILLED", "0.001", true);
    wait(&|events| {
        events.iter().any(|e| {
            matches!(e, StreamEvent::Orders { orders, .. }
                if orders.iter().any(|o| o.id == id && o.status == OrderStatus::Filled))
        })
    });
    handle.stop();
    let _ = SystemClock.now_ms();
}

/// The answers the real service gave a made-up key (observed 2026-12-14): the trading API a JSON
/// `{"message": "unauthorized."}` without a code, the data API an HTML page from its gateway.
#[test]
fn the_real_services_answers_to_a_made_up_key_are_authentication_errors() {
    use crate::testing::mock::{MockServer, Reply};
    let server = MockServer::start(|request| match request.path() {
        p if p.starts_with("/v2/stocks/") => Reply::json(
            401,
            "<html>\r\n<head><title>401 Authorization Required</title></head>\r\n<body>\r\n<center><h1>401 Authorization Required</h1></center>\r\n<hr><center>nginx</center>\r\n</body>\r\n</html>\r\n",
        ),
        _ => Reply::json(401, r#"{"message": "unauthorized."}"#),
    });
    let env = crate::adapter::Env::default()
        .with_loopback_base_url(server.url.clone())
        .with_request_gap(Duration::from_millis(1));
    for broker in [
        &super::Alpaca as &dyn crate::adapter::Broker,
        &super::AlpacaPaper,
    ] {
        let error = broker.connect(&credentials(), &env).err().expect("refused");
        assert_eq!(error.kind, ErrorKind::Auth, "{error:?}");
        assert!(!format!("{error:?}").contains(SECRET_KEY));
    }
    // The account answers, the data gateway refuses.
    let error = {
        let server = MockServer::start(|request| match request.path() {
            "/v2/account" => Reply::json(
                200,
                r#"{"id":"a","status":"ACTIVE","currency":"USD","cash":"1","buying_power":"1"}"#,
            ),
            "/v2/positions" => Reply::json(200, "[]"),
            _ => Reply::json(401, "<html><body>401 Authorization Required</body></html>"),
        });
        let env = crate::adapter::Env::default()
            .with_loopback_base_url(server.url.clone())
            .with_request_gap(Duration::from_millis(1));
        let connection =
            crate::adapter::Broker::connect(&super::Alpaca, &credentials(), &env).unwrap();
        connection.quote(&ProductId::new("AAPL")).unwrap_err()
    };
    assert_eq!(error.kind, ErrorKind::Auth);
}

/// An answer that is not the order asked for proves nothing about it: only Alpaca's own "not
/// found" lets the journal conclude the order was never placed.
#[test]
fn a_lookup_answered_with_something_unreadable_leaves_the_order_unconfirmed() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), &exchange.draft(), "lookup-1");
    let client = ClientOrderId::new("lookup-1");
    assert!(connection.find_by_client_id(&client, 0).unwrap().is_some());
    rest(&exchange).with_state(|s| s.unreadable.push(id.as_str().to_owned()));
    let error = connection.find_by_client_id(&client, 0).unwrap_err();
    assert_ne!(error.kind, ErrorKind::NotFound);
    // Alpaca's own answer for an order it does not have is still "absent".
    assert_eq!(
        connection
            .find_by_client_id(&ClientOrderId::new("never-sent"), 0)
            .unwrap(),
        None
    );
}

/// One row that cannot be read on a full page must not end the list: the next page is asked for
/// from the page's own last row.
#[test]
fn one_unreadable_row_on_a_full_page_does_not_cut_the_open_orders_short() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let template = place(connection.as_ref(), &exchange.draft(), "page-0");
    let ids: Vec<String> = rest(&exchange).with_state(|state| {
        let model = state.orders[0].clone();
        for n in 1..=500 {
            let mut order = model.clone();
            order.id = format!("00000000-0000-4000-8000-{:012x}", n + 10_000);
            order.client_id = format!("page-{n}");
            state.orders.push(order);
        }
        state.orders.iter().map(|o| o.id.clone()).collect()
    });
    assert_eq!(ids.len(), 501);
    // The last row of the first page (ids run newest first) cannot be read.
    let mut sorted = ids.clone();
    sorted.sort();
    sorted.reverse();
    rest(&exchange).with_state(|s| s.unreadable.push(sorted[499].clone()));
    let open = connection.open_orders().unwrap();
    assert_eq!(open.len(), 500, "501 orders, one unreadable");
    assert!(open.iter().any(|o| o.id == template));
}

/// After an edit whose answer was lost, the new order is found from the old one.
#[test]
fn the_order_that_replaced_another_is_named_from_the_old_one() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let id = place(
        connection.as_ref(),
        &limit(
            MARKET,
            Side::Buy,
            "2",
            "900.00",
            TimeInForce::GoodTilCancelled,
        ),
        "replace-1",
    );
    rest(&exchange).set_order(id.as_str(), "OPEN", "0");
    let order = connection.order(&id).unwrap();
    assert_eq!(connection.replacement_of(&order).unwrap(), None);
    let change = OrderChange {
        price: Some(d("910.00")),
        size: None,
        stop_price: None,
    };
    let EditOutcome::ReplacedAtomically(new_id) = connection.amend(&order, &change).unwrap() else {
        panic!("an atomic replace");
    };
    let old = connection.order(&id).unwrap();
    assert!(old.was_replaced());
    assert_eq!(connection.replacement_of(&old).unwrap(), Some(new_id));
}

/// A sale only closes a position, and a sale made larger must still be covered by free shares.
#[test]
fn a_sale_is_sent_as_closing_only_and_cannot_be_made_larger_than_the_free_shares() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    // The fake account holds 5 shares, 3 of them free.
    let sell = limit(
        MARKET,
        Side::Sell,
        "2",
        "950.00",
        TimeInForce::GoodTilCancelled,
    );
    let id = place(connection.as_ref(), &sell, "sale-1");
    let buy = limit(
        MARKET,
        Side::Buy,
        "1",
        "900.00",
        TimeInForce::GoodTilCancelled,
    );
    place(connection.as_ref(), &buy, "buy-1");
    let bodies = rest(&exchange).with_state(|s| s.order_bodies.clone());
    assert_eq!(bodies[0]["position_intent"], "sell_to_close");
    assert!(
        bodies[1].get("position_intent").is_none(),
        "a purchase says nothing"
    );
    rest(&exchange).set_order(id.as_str(), "OPEN", "0");
    let order = connection.order(&id).unwrap();
    // 2 -> 5 adds 3, which the 3 free shares cover; 2 -> 6 adds 4, which they do not.
    let too_big = OrderChange {
        price: None,
        size: Some(d("6")),
        stop_price: None,
    };
    let error = connection.amend(&order, &too_big).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("short"), "{error}");
    let preview = connection.preview_edit(&order, &too_big).unwrap();
    assert!(!preview.is_acceptable());
    assert_eq!(rest(&exchange).with_state(|s| s.patch_bodies.len()), 0);
    let covered = OrderChange {
        price: None,
        size: Some(d("5")),
        stop_price: None,
    };
    assert!(
        connection
            .preview_edit(&order, &covered)
            .unwrap()
            .is_acceptable()
    );
}

/// The answer to an edit is lost but Alpaca made it: the old order is read, ends as replaced, and
/// the runtime goes on to the order that replaced it, which it would otherwise never have loaded.
#[test]
fn a_lost_answer_to_an_edit_still_brings_in_the_order_that_replaced_it() {
    a_lost_answer_to_an_edit(None);
}

/// The same, when the read that says what replaced the order fails twice over (once for each way
/// the runtime comes to read the old order, a read being tried three times): the lookup stays
/// pending and is made again, since the replacement (already filled) is on no list of open orders.
#[test]
fn a_failed_lookup_of_the_replacement_is_made_again() {
    a_lost_answer_to_an_edit(Some(8));
}

fn a_lost_answer_to_an_edit(fail_replaced_lookups_through: Option<u32>) {
    use crate::adapter::Env;
    use crate::model::orders::EditPreview;
    use crate::model::pending::MemoryJournal;
    use crate::runtime::{BrokerRuntime, NoticeSink, RuntimeConfig, Waker};

    struct Quiet;
    impl Waker for Quiet {
        fn wake(&self) {}
    }
    impl NoticeSink for Quiet {
        fn notice(&self, _: crate::model::reducer::Notice) {}
    }
    fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < deadline {
            if ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    let exchange = AlpacaExchange::start(false);
    let env: Env = exchange.env(Arc::new(SystemClock));
    let config = RuntimeConfig::new(
        env,
        Arc::new(MemoryJournal::new()),
        Arc::new(Quiet),
        Arc::new(Quiet),
    )
    .fast();
    let runtime = BrokerRuntime::start(exchange.broker(), exchange.credentials(), config);
    wait_until("the runtime to go live", || runtime.snapshot().is_live());
    let account = runtime.snapshot().account.clone().expect("an account").id;
    let placed = runtime
        .submit(
            limit(
                MARKET,
                Side::Buy,
                "2",
                "900.00",
                TimeInForce::GoodTilCancelled,
            ),
            account.clone(),
        )
        .wait()
        .expect("placed");
    wait_until("the order to be open", || {
        runtime
            .snapshot()
            .orders
            .iter()
            .any(|v| v.order.id == placed.order_id && v.order.status == OrderStatus::Open)
    });
    let change = OrderChange {
        price: Some(d("910.00")),
        size: None,
        stop_price: None,
    };
    let preview: EditPreview = runtime
        .preview_edit(placed.order_id.clone(), change)
        .wait()
        .expect("previewed");
    rest(&exchange).with_state(|s| {
        s.status_after_replace = Some(500);
        s.fill_replacement = true;
        s.fail_replaced_lookups_through = fail_replaced_lookups_through;
    });
    let base = preview.base.expect("the order it was worked out for");
    let error = runtime
        .amend(placed.order_id.clone(), change, base)
        .wait()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    wait_until("the replacing order to be loaded", || {
        runtime.snapshot().orders.iter().any(|v| {
            v.order.id != placed.order_id
                && v.order.limit_price == Some(d("910.00"))
                && v.order.status == OrderStatus::Filled
        })
    });
    runtime.stop();
}

/// A sale that Alpaca does not say closes a position cannot be changed: the change would keep what
/// it does to the position, and a price alone (no added shares) is enough to make it fill.
#[test]
fn a_sale_that_opens_a_position_cannot_be_changed_but_a_closing_one_can() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let sell = limit(
        MARKET,
        Side::Sell,
        "2",
        "950.00",
        TimeInForce::GoodTilCancelled,
    );
    let id = place(connection.as_ref(), &sell, "intent-1");
    rest(&exchange).set_order(id.as_str(), "OPEN", "0");
    let reprice = OrderChange {
        price: Some(d("940.00")),
        size: None,
        stop_price: None,
    };
    for intent in [Some("sell_to_open"), None] {
        rest(&exchange).with_state(|s| {
            s.orders[0].position_intent = intent.map(str::to_owned);
            s.patch_bodies.clear();
        });
        let order = connection.order(&id).unwrap();
        let error = connection.amend(&order, &reprice).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{intent:?}");
        assert!(error.to_string().contains("short"), "{error}");
        assert!(
            rest(&exchange).with_state(|s| s.patch_bodies.is_empty()),
            "nothing is sent for {intent:?}"
        );
        let preview = connection.preview_edit(&order, &reprice).unwrap();
        assert!(!preview.is_acceptable(), "{intent:?}");
        assert!(
            preview
                .problems
                .iter()
                .any(|p| p.code.as_deref() == Some("OPENS_POSITION"))
        );
    }
    rest(&exchange).with_state(|s| s.orders[0].position_intent = Some("sell_to_close".to_owned()));
    let order = connection.order(&id).unwrap();
    assert!(
        connection
            .preview_edit(&order, &reprice)
            .unwrap()
            .is_acceptable()
    );
    assert!(matches!(
        connection.amend(&order, &reprice).unwrap(),
        EditOutcome::ReplacedAtomically(_)
    ));
}

/// One row Alpaca sent that cannot be read does not make a full page look like the last one.
#[test]
fn one_unreadable_row_on_a_full_page_does_not_cut_the_order_history_short() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let ids: Vec<OrderId> = (0..3)
        .map(|n| place(connection.as_ref(), &exchange.draft(), &format!("hist-{n}")))
        .collect();
    // Newest first, two to a page: the first page is the third and second orders.
    rest(&exchange).with_state(|s| s.unreadable.push(ids[1].as_str().to_owned()));
    let filter = HistoryFilter {
        limit: 2,
        ..HistoryFilter::default()
    };
    let first = connection.order_history(&filter, None).unwrap();
    assert_eq!(first.items.len(), 1, "one of the two rows is unreadable");
    let cursor = first.next_cursor.expect("the page was full: there is more");
    let second = connection.order_history(&filter, Some(&cursor)).unwrap();
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].id, ids[0]);
    assert!(second.next_cursor.is_none());
}

/// The same for fills.
#[test]
fn one_unreadable_row_on_a_full_page_does_not_cut_the_fills_short() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    let a = place(connection.as_ref(), &exchange.draft(), "fill-a");
    let b = place(connection.as_ref(), &exchange.draft(), "fill-b");
    let c = place(connection.as_ref(), &exchange.draft(), "fill-c");
    for (n, id) in [&a, &b, &c].into_iter().enumerate() {
        std::thread::sleep(Duration::from_millis(5 + n as u64));
        exchange.change_order(id.as_str(), "FILLED", "0.001", false);
    }
    // Newest first, two to a page: the second row of the first page cannot be read.
    let second_row = rest(&exchange).with_state(|s| {
        let mut fills = s.fills.clone();
        fills.sort_by_key(|f| std::cmp::Reverse(f.time_ms));
        fills[1].id.clone()
    });
    rest(&exchange).with_state(|s| s.unreadable_fills.push(second_row));
    let filter = FillFilter {
        limit: 2,
        ..FillFilter::default()
    };
    let first = connection.fills(&filter, None).unwrap();
    assert_eq!(first.items.len(), 1);
    let cursor = first.next_cursor.expect("the page was full: there is more");
    let second = connection.fills(&filter, Some(&cursor)).unwrap();
    assert_eq!(second.items.len(), 1);
    assert!(second.next_cursor.is_none());
}

/// Whatever calls `place` directly, only a stock or ETF is sent: a crypto pair, or a ticker Alpaca
/// does not list as a stock, reaches no request.
#[test]
fn an_order_for_anything_but_a_listed_stock_is_not_sent() {
    let exchange = AlpacaExchange::start(false);
    let connection = connect(&exchange);
    for symbol in ["BTC/USD", "BTCUSD", "aapl"] {
        let draft = limit(
            symbol,
            Side::Buy,
            "1",
            "900.00",
            TimeInForce::GoodTilCancelled,
        );
        let error = connection
            .place(&draft, &ClientOrderId::new("direct-1"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{symbol}: {error}");
        assert!(
            rest(&exchange).with_state(|s| s.order_bodies.is_empty()),
            "{symbol} reached the exchange"
        );
    }
}
