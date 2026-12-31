//! Connecting, reading the account and the markets, and what the key may do, against the fake
//! exchange.

use super::connection::account_fingerprint;
use super::fake::{API_KEY, FakePionex, SECRET_KEY, credentials};
use super::{ID, Pionex};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::types::{ClientOrderId, OrderDraft, OrderKind, OrderType, ProductId, TifKind};
use crate::model::types::{Side, TimeInForce};
use crate::secret::Credentials;
use rust_decimal::Decimal;
use std::time::{Duration, Instant};

fn env(fake: &FakePionex) -> Env {
    Env::default()
        .with_loopback_base_url(fake.url())
        .with_request_gap(Duration::from_millis(1))
}

fn connect(fake: &FakePionex) -> Box<dyn Connection> {
    Pionex.connect(&credentials(), &env(fake)).expect("connect")
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

#[test]
fn connecting_reads_the_balances_and_the_markets_and_names_the_account() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    assert_eq!(connection.broker(), ID);
    let session = connection.session();
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(!session.permissions.can_transfer);
    assert!(
        session.permissions.trade_unstated,
        "Pionex says nothing about what a key may do"
    );
    let account = session.accounts[0].id.as_str();
    assert_eq!(account, account_fingerprint(API_KEY));
    assert!(account.starts_with("key-") && !account.contains(API_KEY));

    let seen = fake.server.requests();
    let paths: Vec<_> = seen.iter().map(|request| request.path()).collect();
    assert_eq!(
        paths,
        ["/api/v1/account/balances", "/api/v1/common/symbols"]
    );
    assert_eq!(seen[0].header("pionex-key"), Some(API_KEY));
    assert_eq!(seen[0].header("pionex-signature").map(str::len), Some(64));
    assert!(!seen[0].target.contains(SECRET_KEY) && !seen[0].target.contains(API_KEY));
    // The market list is public: no key and no signature leave with it.
    assert!(seen[1].header("pionex-key").is_none());
    assert!(seen[1].header("pionex-signature").is_none());

    // The list just read is the one whoever connected gets.
    assert_eq!(connection.products().unwrap().len(), 4);
    assert_eq!(fake.server.request_count(), 2);
}

#[test]
fn missing_credentials_are_reported_without_a_network_call() {
    let fake = FakePionex::start();
    for missing in [
        Credentials::new(),
        Credentials::new().with("api_key", API_KEY),
    ] {
        let error = Pionex.connect(&missing, &env(&fake)).err().unwrap();
        assert_eq!(error.kind, ErrorKind::Invalid);
    }
    assert_eq!(fake.server.request_count(), 0);
}

#[test]
fn a_wrong_key_and_a_wrong_secret_are_told_apart() {
    let fake = FakePionex::start();
    let wrong = |field: &str, says: &str| {
        let error = Pionex
            .connect(
                &credentials().with(field, "nothing-of-the-kind"),
                &env(&fake),
            )
            .err()
            .unwrap();
        assert_eq!(error.kind, ErrorKind::Auth, "{field}");
        assert!(error.to_string().contains(says), "{error}");
    };
    wrong("api_key", "does not know this API key");
    wrong("api_secret", "API secret belongs to this API key");
}

#[test]
fn a_clock_that_is_off_is_corrected_by_the_time_pionex_answers_with() {
    let fake = FakePionex::start();
    fake.with_state(|s| {
        s.enforce_window = true;
        s.clock_skew_ms = 3_600_000;
    });
    // The first request is refused for its time, and the answer says what the time is.
    let connection = connect(&fake);
    assert_eq!(
        fake.seen()[..2],
        [
            "GET /api/v1/account/balances",
            "GET /api/v1/account/balances"
        ]
    );
    // The clock jumps again: a read corrects itself, an order is refused with nothing done.
    fake.with_state(|s| s.clock_skew_ms = -3_600_000);
    connection.balances().unwrap();
    fake.with_state(|s| s.clock_skew_ms = 0);
    let draft = OrderDraft {
        product: ProductId::new("BTC_USDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: d("0.001"),
            price: d("80000"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
    };
    let error = connection
        .place(&draft, &ClientOrderId::new("c-1"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert!(error.to_string().contains("clock"), "{error}");
    assert_eq!(fake.posts_to_create(), 1);
    // That refusal corrected the clock as well.
    connection
        .place(&draft, &ClientOrderId::new("c-1"))
        .unwrap();
}

#[test]
fn balances_are_what_is_free_and_what_open_orders_hold() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    fake.with_state(|s| {
        s.add_order("BTC_USDT", "BUY", "80000", "0.01");
        s.holdings.push(("ETH".to_owned(), Decimal::ZERO));
    });
    let balances = connection.balances().unwrap();
    let shown: Vec<_> = balances
        .iter()
        .map(|b| (b.asset.as_str(), b.available, b.held))
        .collect();
    assert_eq!(
        shown,
        [
            ("USDT", d("9200"), d("800")),
            ("BTC", d("0.5"), Decimal::ZERO)
        ]
    );
    // An answer without the list is no empty account.
    fake.with_state(|s| s.omit_lists = vec!["/api/v1/account/balances".to_owned()]);
    assert!(connection.balances().is_err());
}

#[test]
fn a_market_offers_what_pionex_has_and_an_unknown_one_is_refused() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let spec = connection.product(&ProductId::new("BTC_USDT")).unwrap();
    let caps = connection.capabilities(&spec);
    assert_eq!(caps.order_types, [OrderType::Market, OrderType::Limit]);
    assert_eq!(
        caps.tif,
        [TifKind::GoodTilCancelled, TifKind::ImmediateOrCancel]
    );
    assert!(caps.quote_sized_market);
    assert!(!caps.post_only && !caps.native_edit && !caps.atomic_replace && !caps.brackets);
    for unknown in ["NOPE_USDT", "BTCUSDT", "BTC_USDT_PERP"] {
        let error = connection.product(&ProductId::new(unknown)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{unknown}");
        let error = connection.quote(&ProductId::new(unknown)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{unknown}");
    }
    let quote = connection.quote(&ProductId::new("BTC_USDT")).unwrap();
    assert_eq!(
        (quote.bid, quote.ask, quote.last),
        (Some(d("89999.5")), Some(d("90000.5")), Some(d("90000")))
    );
    assert_eq!(
        connection.fee_summary().unwrap_err().kind,
        ErrorKind::Unsupported
    );
}

#[test]
fn after_a_rate_limit_no_read_is_sent_into_the_ban() {
    let fake = FakePionex::start();
    let connection = connect(&fake);
    let before = fake.server.request_count();
    fake.with_state(|s| s.rate_limit_next = 1);
    let started = Instant::now();
    for _ in 0..3 {
        let error = connection.balances().unwrap_err();
        let ErrorKind::RateLimited {
            retry_after_ms: Some(wait),
        } = error.kind
        else {
            panic!("rate limited: {error:?}");
        };
        assert!((50_000..=60_000).contains(&wait), "{wait}");
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    // Nor is an order, which would only make the ban longer; it says that nothing was sent.
    let order = OrderDraft {
        product: ProductId::new("BTC_USDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: "0.001".parse().unwrap(),
            price: "80000".parse().unwrap(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
    };
    let error = connection
        .place(&order, &ClientOrderId::new("c-1"))
        .unwrap_err();
    assert!(error.to_string().contains("nothing was sent"), "{error}");
    assert_eq!(fake.server.request_count(), before + 1);
}
