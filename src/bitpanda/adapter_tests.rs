//! The adapter against the fake exchange.

use std::sync::Arc;
use std::time::Duration;

use super::Bitpanda;
use super::fake::{COIN_MARKET, FakeFusion, MARKET, credentials};
use crate::adapter::{Broker, Connection, Env, SystemClock};
use crate::error::ErrorKind;
use crate::model::orders::{CancelOutcome, FillFilter, HistoryFilter};
use crate::model::pending::{MemoryJournal, PendingJournal as _, PendingSubmission};
use crate::model::test_support::d;
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, ProductId, Side,
    StopDirection, TimeInForce,
};
use crate::submit::{self, Reconciled, SETTLE, SETTLE_MS};
use crate::testing::FixedClock;

fn connect(exchange: &FakeFusion) -> Box<dyn Connection> {
    let env = Env::default()
        .with_clock(Arc::new(SystemClock))
        .with_loopback_base_url(exchange.url())
        .with_request_gap(Duration::from_millis(1));
    Bitpanda.connect(&credentials(), &env).expect("connects")
}

fn now() -> i64 {
    use crate::adapter::Clock as _;
    SystemClock.now_ms()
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

fn spend(amount: &str) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Quote(d(amount)),
        },
        approved: Default::default(),
        reduce_only: false,
    }
}

fn pending(draft: OrderDraft, created_ms: i64) -> PendingSubmission {
    PendingSubmission {
        broker: super::ID,
        account: crate::model::types::AccountId::new("key"),
        client_id: ClientOrderId::new("c-1"),
        draft,
        created_ms,
        expires_ms: None,
    }
}

#[test]
fn the_account_balances_markets_and_prices_are_read() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    assert!(
        connection.session().accounts[0]
            .id
            .as_str()
            .starts_with("key-")
    );
    assert!(connection.session().permissions.can_trade);
    assert!(
        connection.session().permissions.trade_unstated,
        "Fusion says no scopes, so nothing may claim the key can trade"
    );
    assert!(!connection.session().permissions.can_transfer);

    let balances = connection.balances().expect("balances");
    let of = |asset: &str| {
        balances
            .iter()
            .find(|b| b.asset == asset)
            .map(|b| (b.available, b.held))
    };
    assert_eq!(of("EUR"), Some((d("10000"), d("0"))));
    assert_eq!(of("BTC"), Some((d("0.4"), d("0.1"))));

    let products = connection.products().expect("markets");
    assert_eq!(products.len(), 1);
    assert_eq!(products[0].price_increment, d("0.01"));
    assert_eq!(products[0].quote_min, d("1"));
    assert_eq!(products[0].quote_max, None);
    assert!(connection.capabilities(&products[0]).quote_sized_market);
    assert!(!connection.capabilities(&products[0]).native_edit);

    let quote = connection.quote(&ProductId::new(MARKET)).expect("a price");
    assert_eq!((quote.bid, quote.ask), (Some(d("49990")), Some(d("50000"))));
    let fees = connection.fee_summary().expect("fees");
    assert_eq!(fees.taker_rate, Some(d("0.0025")));
}

#[test]
fn a_preview_is_an_estimate_from_the_book() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let preview = connection.preview(&spend("500")).expect("a preview");
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.estimated_average_price, Some(d("50000")));
    assert_eq!(preview.base_size, Some(d("0.01")));
    assert_eq!(preview.fees, Some(d("1.25")));
    assert_eq!(preview.order_total, Some(d("501.25")));
    assert!(preview.warnings[0].contains("estimate"));
    let sale = connection
        .preview(&limit(Side::Sell, "0.01", "60000"))
        .expect("a preview");
    assert_eq!(sale.order_total, Some(d("598.5")));
    assert_eq!(exchange.with_state(|s| s.place_requests), 0);
}

#[test]
fn a_preview_refuses_what_would_be_refused() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let wrong_stop = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Buy,
        kind: OrderKind::StopLimit {
            base_size: d("0.01"),
            stop_price: d("40000"),
            limit_price: d("40100"),
            direction: StopDirection::Up,
            tif: TimeInForce::GoodTilCancelled,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    for draft in [
        limit(Side::Buy, "1", "50000"),
        limit(Side::Sell, "0.45", "50000"),
        limit(Side::Buy, "0.000001", "50000"),
        wrong_stop,
    ] {
        let preview = connection.preview(&draft).expect("a preview");
        assert!(!preview.is_acceptable(), "{draft:?}");
    }
}

#[test]
fn an_order_is_placed_read_cancelled_and_its_fills_listed() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let placed = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    let order = connection.order(&placed.order_id).expect("the order");
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
    assert_eq!(connection.open_orders().expect("open").len(), 1);

    exchange.set_order(placed.order_id.as_str(), "partially-filled", "0.0004");
    let partial = connection.order(&placed.order_id).expect("the order");
    assert_eq!(partial.filled_size, d("0.0004"));
    assert_eq!(connection.open_orders().expect("open").len(), 1);

    let cancelled = connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .expect("a cancel");
    assert_eq!(cancelled[0].outcome, CancelOutcome::Requested);
    assert!(connection.open_orders().expect("open").is_empty());
    let again = connection
        .cancel(std::slice::from_ref(&placed.order_id))
        .expect("a cancel");
    assert_eq!(again[0].outcome, CancelOutcome::NotFound);

    let history = connection
        .order_history(&HistoryFilter::default(), None)
        .expect("history");
    assert_eq!(history.items.len(), 1);
    assert_eq!(history.items[0].status, OrderStatus::Cancelled);
    let fills = connection
        .fills(&FillFilter::default(), None)
        .expect("fills");
    assert_eq!(fills.items.len(), 1);
    assert_eq!(fills.items[0].size, d("0.0004"));
    assert_eq!(fills.items[0].fee, d("0.05"));
}

#[test]
fn a_spend_sized_order_keeps_its_unit() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let placed = connection
        .place(&spend("25"), &ClientOrderId::new("c-1"))
        .expect("placed");
    let order = connection.order(&placed.order_id).expect("the order");
    assert_eq!(order.size, Some(OrderSize::Quote(d("25"))));
}

#[test]
fn an_upstream_error_leaves_the_outcome_unknown() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    exchange.with_state(|s| s.upstream_error_after_create = true);
    let error = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect_err("unknown");
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
}

/// An order placed behind the connection's back: its reply was lost.
fn lost(connection: &dyn Connection, exchange: &FakeFusion, draft: &OrderDraft) {
    exchange.with_state(|s| s.drop_reply_after_create = true);
    connection
        .place(draft, &ClientOrderId::new("c-1"))
        .expect_err("lost");
}

#[test]
fn a_lost_order_is_found_by_its_terms_even_when_the_clocks_disagree() {
    let exchange = FakeFusion::start();
    exchange.with_state(|s| s.clock_ahead_ms = -3_600_000);
    let connection = connect(&exchange);
    let draft = limit(Side::Buy, "0.001", "50000");
    let sent = now();
    lost(connection.as_ref(), &exchange, &draft);
    let found = connection
        .find_pending(&pending(draft, sent), 0)
        .expect("a lookup")
        .expect("found");
    assert_eq!(found.status, OrderStatus::Open);
}

#[test]
fn another_order_is_never_taken_for_the_lost_one() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let draft = limit(Side::Buy, "0.001", "50000");
    let sent = now();
    // The same terms, placed and answered for another submission: it is not the lost one.
    connection
        .place(&draft, &ClientOrderId::new("c-0"))
        .expect("placed");
    // Other terms.
    lost(
        connection.as_ref(),
        &exchange,
        &limit(Side::Buy, "0.001", "49000"),
    );
    assert!(
        connection
            .find_pending(&pending(draft.clone(), sent), 0)
            .expect("a lookup")
            .is_none()
    );
    // And one sent long after the lost order was recorded is not it either.
    assert!(
        connection
            .find_pending(&pending(draft, sent - 2 * SETTLE_MS), 0)
            .expect("a lookup")
            .is_none()
    );
}

#[test]
fn a_lookup_that_cannot_read_the_time_keeps_the_record() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    exchange.with_state(|s| s.revoked = true);
    assert!(
        connection
            .find_pending(&pending(limit(Side::Buy, "0.001", "50000"), now()), 0)
            .is_err()
    );
}

#[test]
fn a_retried_order_whose_reply_is_lost_is_waited_for_again() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let journal = MemoryJournal::new();
    let draft = limit(Side::Buy, "0.001", "50000");
    let account = connection.session().accounts[0].id.clone();
    let entry = PendingSubmission {
        account,
        created_ms: now() - 2 * SETTLE_MS,
        ..pending(draft, 0)
    };
    journal.record(&entry).unwrap();
    exchange.with_state(|s| s.drop_reply_after_create = true);
    let sent = now();
    let rules = super::DESCRIPTOR.client_id;
    let error = submit::retry(
        connection.as_ref(),
        &journal,
        &rules,
        &entry,
        SETTLE,
        &FixedClock(sent),
    )
    .expect_err("lost again");
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    let kept = journal.unresolved(super::ID).unwrap();
    assert_eq!(kept[0].created_ms, sent);
    assert!(matches!(
        submit::reconcile(
            connection.as_ref(),
            &journal,
            &kept[0],
            Duration::from_secs(1)
        )
        .unwrap(),
        Reconciled::Placed(_)
    ));
}

#[test]
fn a_read_only_key_is_refused_as_a_permission_and_nothing_stays_unconfirmed() {
    let exchange = FakeFusion::start();
    exchange.with_state(|s| s.read_only = true);
    let connection = connect(&exchange);
    let error = connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect_err("refused");
    assert_eq!(error.kind, ErrorKind::Permission);
    exchange.with_state(|s| assert!(s.orders.is_empty()));
}

#[test]
fn an_order_id_that_is_no_uuid_reaches_no_path() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let before = exchange.requests().len();
    let error = connection
        .order(&OrderId::new("../balances"))
        .expect_err("refused");
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert_eq!(exchange.requests().len(), before);
}

#[test]
fn a_fee_in_a_coin_is_not_rounded_to_cents() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    let draft = OrderDraft {
        product: ProductId::new(COIN_MARKET),
        ..limit(Side::Buy, "1", "0.05")
    };
    let preview = connection.preview(&draft).expect("a preview");
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.fees, Some(d("0.000125")));
    assert_eq!(preview.order_total, Some(d("0.050125")));
}

#[test]
fn a_row_answered_twice_across_pages_is_listed_once() {
    let exchange = FakeFusion::start();
    let connection = connect(&exchange);
    connection
        .place(
            &limit(Side::Buy, "0.001", "50000"),
            &ClientOrderId::new("c-1"),
        )
        .expect("placed");
    exchange.with_state(|state| {
        let moved = state.orders[0].clone();
        state.orders.push(moved);
        state.page_size = 1;
    });
    assert_eq!(connection.open_orders().expect("open").len(), 1);
}
