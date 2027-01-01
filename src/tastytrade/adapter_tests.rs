//! The tastytrade connection against the stateful fake (see `fake.rs`): what each call asks for,
//! what it makes of the answer, and the failures that must not repeat or hide an order.
//!
//! The fake's shapes are constructed from the developer documentation, not observed.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_decimal::Decimal;

use super::fake::{ACCOUNT, CLASS_MARKET, CLIENT_SECRET, MARKET, TastytradeExchange, credentials};
use super::{
    FIELD_ACCOUNT, FIELD_CLIENT_SECRET, FIELD_REFRESH_TOKEN, Tastytrade, TastytradeSandbox,
};
use crate::adapter::{Broker, Connection, SystemClock};
use crate::error::ErrorKind;
use crate::model::capabilities::Tradability;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::orders::{CancelOutcome, EditOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus, OrderType, ProductId,
    Side, StopDirection, TimeInForce,
};
use crate::testing::ManualClock;
use crate::testing::conformance::Exchange;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn connect(exchange: &TastytradeExchange) -> Box<dyn Connection> {
    exchange
        .broker()
        .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
        .expect("connects")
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
    }
}

fn place(connection: &dyn Connection, draft: &OrderDraft, client: &str) -> OrderId {
    connection
        .place(draft, &ClientOrderId::new(client))
        .expect("placed")
        .order_id
}

fn requests(exchange: &TastytradeExchange) -> Vec<String> {
    exchange.rest.with_state(|s| s.requests_seen.clone())
}

fn token_requests(exchange: &TastytradeExchange) -> usize {
    requests(exchange)
        .iter()
        .filter(|r| r.as_str() == "POST /oauth/token")
        .count()
}

#[test]
fn a_connection_names_its_account_and_what_it_may_do() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let session = connection.session();
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(!session.permissions.trade_unstated && !session.permissions.can_transfer);
    assert_eq!(session.accounts.len(), 1);
    assert_eq!(session.accounts[0].id, exchange.account());
    assert_eq!(session.accounts[0].label, format!("Individual ({ACCOUNT})"));
}

#[test]
fn several_accounts_need_their_number() {
    let exchange = TastytradeExchange::start();
    exchange
        .rest
        .with_state(|s| s.accounts = vec![ACCOUNT.to_owned(), "5WT00002".to_owned()]);
    let env = exchange.env(Arc::new(SystemClock));
    let error = Tastytrade
        .connect(&credentials(), &env)
        .err()
        .expect("nothing is guessed");
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("5WT00002"), "{error}");
    let named = credentials().with(FIELD_ACCOUNT, ACCOUNT);
    assert!(Tastytrade.connect(&named, &env).is_ok());
}

#[test]
fn a_grant_without_the_trade_scope_or_an_account_without_the_authority_places_nothing() {
    for change in [
        |s: &mut super::fake::State| s.scope = "read openid".to_owned(),
        |s: &mut super::fake::State| s.authority = "read-only".to_owned(),
        |s: &mut super::fake::State| s.frozen = true,
    ] {
        let exchange = TastytradeExchange::start();
        exchange.rest.with_state(change);
        let connection = connect(&exchange);
        assert!(!connection.session().permissions.can_trade);
        let spec = connection.product(&ProductId::new(MARKET)).unwrap();
        assert!(matches!(
            connection.capabilities(&spec).tradable,
            Tradability::No(_)
        ));
        let error = connection
            .place(&exchange.draft(), &ClientOrderId::new("c1"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert_eq!(exchange.order_posts(), 0);
    }
}

#[test]
fn a_refused_sign_in_is_an_authentication_error_and_is_not_repeated() {
    let exchange = TastytradeExchange::start();
    let clock = Arc::new(ManualClock::new(0));
    let env = exchange.env(clock.clone());
    let connection = Tastytrade.connect(&credentials(), &env).unwrap();
    exchange.revoke_key();
    for _ in 0..3 {
        assert_eq!(connection.balances().unwrap_err().kind, ErrorKind::Auth);
    }
    // One token request at the start, one refused: tastytrade blocks an address that keeps asking.
    assert_eq!(token_requests(&exchange), 2);
    clock.advance(super::signer::REFUSAL_PAUSE_MS + 1);
    assert!(connection.balances().is_err());
    assert_eq!(token_requests(&exchange), 3);
}

#[test]
fn a_wrong_secret_fails_to_connect() {
    let exchange = TastytradeExchange::start();
    let wrong = credentials().with(FIELD_REFRESH_TOKEN, "not-the-refresh-token");
    let error = Tastytrade
        .connect(&wrong, &exchange.env(Arc::new(SystemClock)))
        .err()
        .expect("refused");
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.to_string().contains("refresh token"), "{error}");
    assert!(!error.to_string().contains(CLIENT_SECRET));
    let missing = crate::secret::Credentials::new().with(FIELD_CLIENT_SECRET, CLIENT_SECRET);
    let before = exchange.rest.server.request_count();
    let error = Tastytrade
        .connect(&missing, &exchange.env(Arc::new(SystemClock)))
        .err()
        .expect("refused");
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(exchange.rest.server.request_count(), before);
}

#[test]
fn an_access_token_is_reused_until_it_is_about_to_end() {
    let exchange = TastytradeExchange::start();
    let clock = Arc::new(ManualClock::new(0));
    let connection = Tastytrade
        .connect(&credentials(), &exchange.env(clock.clone()))
        .unwrap();
    connection.balances().unwrap();
    assert_eq!(token_requests(&exchange), 1);
    clock.advance(14 * 60 * 1000 + 1);
    connection.balances().unwrap();
    assert_eq!(token_requests(&exchange), 2);
}

#[test]
fn balances_are_the_cash_and_the_long_shares_less_what_is_being_sold() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    place(
        connection.as_ref(),
        &limit(Side::Sell, "2", "1100.00"),
        "s1",
    );
    let balances = connection.balances().unwrap();
    assert_eq!(
        balances.len(),
        2,
        "the option position is not a holding here"
    );
    let cash = balances.iter().find(|b| b.asset == "USD").unwrap();
    assert_eq!((cash.available, cash.held), (d("10000.00"), Decimal::ZERO));
    let shares = balances.iter().find(|b| b.asset == MARKET).unwrap();
    assert_eq!((shares.available, shares.held), (d("3"), d("2")));
}

#[test]
fn stocks_are_listed_without_indices_and_a_share_class_keeps_its_slash() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let ids: Vec<String> = connection
        .products()
        .unwrap()
        .into_iter()
        .map(|p| p.id.0)
        .collect();
    assert_eq!(ids, [MARKET, CLASS_MARKET]);
    let class = connection.product(&ProductId::new(CLASS_MARKET)).unwrap();
    assert_eq!(class.price_increment, d("0.01"));
    assert!(
        requests(&exchange)
            .iter()
            .any(|r| r.ends_with("/instruments/equities/FAKE%2FB"))
    );
    for unknown in ["ZZZZ", "EUR/USD", "../customers"] {
        let error = connection.product(&ProductId::new(unknown)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{unknown}");
    }
}

#[test]
fn the_sandbox_reads_no_prices() {
    let exchange = TastytradeExchange::start();
    let connection = TastytradeSandbox
        .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
        .unwrap();
    let error = connection.quote(&ProductId::new(MARKET)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert!(
        !requests(&exchange)
            .iter()
            .any(|r| r.contains("market-data"))
    );
    // The order is still checked by the dry run.
    assert!(
        connection
            .preview(&limit(Side::Buy, "1", "1000.00"))
            .unwrap()
            .is_acceptable()
    );
}

#[test]
fn a_preview_is_the_brokers_dry_run_and_places_nothing() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let preview = connection
        .preview(&limit(Side::Buy, "2", "1000.00"))
        .unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.fees, Some(d("0.02")));
    assert_eq!(preview.order_total, Some(d("2000.02")));
    assert!(preview.warnings[0].contains("next valid session"));
    exchange.rest.with_state(|s| s.refuse_dry_run = true);
    let refused = connection
        .preview(&limit(Side::Buy, "2", "1000.00"))
        .unwrap();
    assert!(!refused.is_acceptable());
    assert!(
        refused.problems[0]
            .text
            .contains("insufficient buying power"),
        "{:?}",
        refused.problems
    );
    assert_eq!(exchange.order_posts(), 0);
    assert_eq!(exchange.orders_created(), 0);
    // What cannot be an order at all asks nothing.
    let dry_runs = |e: &TastytradeExchange| {
        requests(e)
            .iter()
            .filter(|r| r.ends_with("dry-run"))
            .count()
    };
    let before = dry_runs(&exchange);
    let odd = connection
        .preview(&limit(Side::Buy, "0.5", "1000.00"))
        .unwrap();
    assert!(!odd.is_acceptable());
    assert_eq!(dry_runs(&exchange), before);
}

#[test]
fn an_order_goes_out_once_with_the_confirmed_digits_and_reads_back() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), &limit(Side::Buy, "3", "999.10"), "c-1");
    assert_eq!(exchange.order_posts(), 1);
    let body = exchange.rest.with_state(|s| s.order_bodies[0].clone());
    assert_eq!(body["price"], "999.10");
    assert_eq!(body["external-identifier"], "c-1");
    assert_eq!(
        body["advanced-instructions"]["strict-position-effect-validation"],
        true
    );
    let order = connection.order(&id).unwrap();
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.size, Some(OrderSize::Base(d("3"))));
    assert_eq!(connection.open_orders().unwrap().len(), 1);
    let found = connection
        .find_by_client_id(&ClientOrderId::new("c-1"), 0)
        .unwrap()
        .expect("found by our id");
    assert_eq!(found.id, id);
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("never"), 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn order_requests_name_their_version_on_the_live_service_only() {
    for (broker, expected) in [
        (&Tastytrade as &dyn Broker, Some("20261012".to_owned())),
        (&TastytradeSandbox, None),
    ] {
        let exchange = TastytradeExchange::start();
        let connection = broker
            .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
            .unwrap();
        place(connection.as_ref(), &exchange.draft(), "c1");
        connection.open_orders().unwrap();
        let versions = exchange.rest.with_state(|s| s.versions.clone());
        assert!(!versions.is_empty());
        assert!(versions.iter().all(|v| *v == expected), "{versions:?}");
    }
}

#[test]
fn every_page_of_todays_orders_is_read() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    for n in 0..5 {
        place(connection.as_ref(), &exchange.draft(), &format!("c{n}"));
    }
    exchange.rest.with_state(|s| s.live_page = 2);
    assert_eq!(connection.open_orders().unwrap().len(), 5);
    // The oldest is on the last page, and is still found by its id.
    assert!(
        connection
            .find_by_client_id(&ClientOrderId::new("c0"), 0)
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_token_refused_on_a_write_is_replaced_for_the_next_request() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    exchange
        .rest
        .with_state(|s| s.status_for_next_write = Some(401));
    let error = connection
        .place(&exchange.draft(), &ClientOrderId::new("c1"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert_eq!(exchange.order_posts(), 1, "not sent again");
    let before = token_requests(&exchange);
    connection.balances().unwrap();
    assert_eq!(token_requests(&exchange), before + 1);
}

#[test]
fn a_failed_write_is_never_repeated_and_stays_unknown() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    exchange
        .rest
        .with_state(|s| s.status_after_create = Some(500));
    let error = connection
        .place(&exchange.draft(), &ClientOrderId::new("c1"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert_eq!(exchange.order_posts(), 1);
    exchange.refuse_next_order();
    let error = connection
        .place(&exchange.draft(), &ClientOrderId::new("c2"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert_eq!(
        error.to_string(),
        "tastytrade refused the order: Account has insufficient buying power."
    );
}

#[test]
fn a_cancel_is_requested_and_a_cancel_of_a_filled_order_says_so() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), &exchange.draft(), "c1");
    let results = connection.cancel(std::slice::from_ref(&id)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::Requested);
    assert_eq!(
        connection.order(&id).unwrap().status,
        OrderStatus::CancelQueued
    );
    let filled = place(connection.as_ref(), &exchange.draft(), "c2");
    exchange.change_order(filled.as_str(), "FILLED", "10", false);
    let results = connection.cancel(std::slice::from_ref(&filled)).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::AlreadyFilled);
    let results = connection.cancel(&[OrderId::new("999999")]).unwrap();
    assert_eq!(results[0].outcome, CancelOutcome::NotFound);
}

#[test]
fn only_the_price_of_an_order_is_changed() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let id = place(connection.as_ref(), &limit(Side::Buy, "4", "990.00"), "c1");
    let order = connection.order(&id).unwrap();
    for change in [
        OrderChange {
            size: Some(d("5")),
            ..OrderChange::default()
        },
        OrderChange {
            stop_price: Some(d("980")),
            ..OrderChange::default()
        },
    ] {
        let error = connection.amend(&order, &change).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{change:?}");
    }
    assert!(connection.amend(&order, &OrderChange::default()).is_err());
    let change = OrderChange {
        price: Some(d("991.00")),
        ..OrderChange::default()
    };
    let preview = connection.preview_edit(&order, &change).unwrap();
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    assert_eq!(preview.order_total, Some(d("3964.00")));
    assert!(exchange.rest.with_state(|s| s.patch_bodies.is_empty()));
    let EditOutcome::ReplacedAtomically(new) = connection.amend(&order, &change).unwrap() else {
        panic!("replaced under a new id");
    };
    assert_eq!(
        connection.order(&new).unwrap().limit_price,
        Some(d("991.00"))
    );
    let old = connection.order(&id).unwrap();
    assert!(old.was_replaced());
    assert_eq!(connection.replacement_of(&old).unwrap(), Some(new));
}

#[test]
fn a_stop_limit_keeps_its_stop_when_its_price_changes() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let draft = OrderDraft {
        product: ProductId::new(MARKET),
        side: Side::Sell,
        kind: OrderKind::StopLimit {
            base_size: d("1"),
            stop_price: d("900.00"),
            limit_price: d("899.00"),
            direction: StopDirection::Down,
            tif: TimeInForce::Day,
        },
    };
    let id = place(connection.as_ref(), &draft, "c1");
    let order = connection.order(&id).unwrap();
    assert_eq!(order.stop_price, Some(d("900.00")));
    let change = OrderChange {
        price: Some(d("898.00")),
        ..OrderChange::default()
    };
    connection.amend(&order, &change).unwrap();
    let body = exchange.rest.with_state(|s| s.patch_bodies[0].clone());
    assert_eq!(body["order-type"], "Stop Limit");
    assert_eq!(body["stop-trigger"], "900.00");
    assert_eq!(body["price"], "898.00");
    assert_eq!(body["price-effect"], "Credit");
}

#[test]
fn fills_and_history_are_read_from_the_orders() {
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let first = place(connection.as_ref(), &exchange.draft(), "c1");
    let second = place(connection.as_ref(), &exchange.draft(), "c2");
    exchange.change_order(first.as_str(), "OPEN", "4", false);
    exchange.change_order(first.as_str(), "FILLED", "10", false);
    let fills = connection.fills(&FillFilter::default(), None).unwrap();
    assert_eq!(fills.items.len(), 2);
    assert_eq!(fills.items.iter().map(|f| f.size).sum::<Decimal>(), d("10"));
    let of_second = FillFilter {
        order: Some(second),
        ..FillFilter::default()
    };
    assert!(connection.fills(&of_second, None).unwrap().items.is_empty());

    let one_at_a_time = HistoryFilter {
        limit: 1,
        ..HistoryFilter::default()
    };
    let page = connection.order_history(&one_at_a_time, None).unwrap();
    assert_eq!(page.items.len(), 1);
    let next = page.next_cursor.expect("a second page");
    let last = connection
        .order_history(&one_at_a_time, Some(&next))
        .unwrap();
    assert_eq!(last.items[0].id, first);
    assert!(last.next_cursor.is_none());
    let finished = HistoryFilter {
        statuses: vec![OrderStatus::Filled],
        ..HistoryFilter::default()
    };
    assert_eq!(
        connection
            .order_history(&finished, None)
            .unwrap()
            .items
            .len(),
        1
    );
}

#[test]
fn the_stream_subscribes_the_account_and_keeps_sending_heartbeats() {
    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }
    let exchange = TastytradeExchange::start();
    let connection = connect(&exchange);
    let sink = Arc::new(Collect::default());
    let mut handle = connection.open_stream(sink.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let beats = || {
        exchange
            .stream
            .requests()
            .iter()
            .filter(|r| r["action"] == "heartbeat")
            .count()
    };
    while beats() < 2 {
        assert!(Instant::now() < deadline, "two heartbeats");
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.stop();
    let first = exchange.stream.requests()[0].clone();
    assert_eq!(first["action"], "connect");
    assert_eq!(first["value"][0], ACCOUNT);
    let events = sink.0.lock().unwrap();
    assert!(events.contains(&StreamEvent::Connected));
    assert_eq!(exchange.stream.connections(), 1, "heartbeats keep it alive");
}
