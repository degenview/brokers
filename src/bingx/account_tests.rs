//! Connecting, reading the account and the markets, and what the key may do, against the fake
//! exchange (and, where the fake is too well behaved, a scripted server).

use super::fake::{API_KEY, FakeBingx, SECRET_KEY, UID, credentials};
use super::{Bingx, ID};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::capabilities::Tradability;
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderKind, OrderSize, OrderType, ProductId, Side, TimeInForce,
};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, Reply};
use rust_decimal::Decimal;

fn env(fake: &FakeBingx) -> Env {
    Env::default()
        .with_loopback_base_url(fake.url())
        .with_request_gap(std::time::Duration::from_millis(1))
}

fn connect(fake: &FakeBingx) -> Box<dyn Connection> {
    Bingx.connect(&credentials(), &env(fake)).expect("connect")
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

#[test]
fn connecting_measures_the_clock_reads_the_key_and_names_the_account() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let session = connection.session();
    assert_eq!(connection.broker(), ID);
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(!session.permissions.can_transfer && !session.permissions.trade_unstated);
    assert_eq!(session.accounts[0].id.as_str(), UID);

    let seen = fake.server.requests();
    let paths: Vec<_> = seen.iter().map(|r| r.path()).collect();
    assert_eq!(
        paths,
        [
            "/openApi/swap/v2/server/time",
            "/openApi/account/v1/uid",
            "/openApi/spot/v1/account/balance",
            "/openApi/v1/account/apiPermissions"
        ]
    );
    // The time is public: no key and no signature leave with it.
    assert!(seen[0].header("x-bx-apikey").is_none());
    assert!(!seen[0].target.contains("signature"));
    // Everything after is signed: the key in a header, the time and the signature in the query,
    // the parameters in the order they are signed, the signature last.
    for request in &seen[1..] {
        assert_eq!(request.header("x-bx-apikey"), Some(API_KEY));
        let names: Vec<&str> = request
            .query()
            .split('&')
            .filter_map(|pair| pair.split_once('=').map(|(name, _)| name))
            .collect();
        assert_eq!(names, ["timestamp", "signature"], "{}", request.target);
        let signature = request.query().rsplit_once("signature=").unwrap().1;
        assert_eq!(signature.len(), 64);
        assert!(!request.target.contains(SECRET_KEY) && !request.target.contains(API_KEY));
    }
}

#[test]
fn a_clock_that_is_off_is_corrected_by_what_bingx_says_the_time_is() {
    let fake = FakeBingx::start();
    // BingX's clock is an hour ahead of this computer's: uncorrected, every request is refused
    // (the fake enforces the window as BingX does).
    fake.with_state(|s| {
        s.clock_skew_ms = 3_600_000;
        s.enforce_window = true;
    });
    let connection = connect(&fake);
    connection.balances().expect("balances");
    let expected = now_ms() + 3_600_000;
    let stamps = fake.with_state(|s| s.timestamps_seen.clone());
    assert!(stamps.len() >= 3);
    for stamp in stamps {
        assert!(
            (stamp - expected).abs() < 5_000,
            "stamped {} ms from BingX's time",
            stamp - expected
        );
    }
}

#[test]
fn a_clock_the_fake_cannot_excuse_is_refused_with_advice_about_the_clock() {
    let fake = FakeBingx::start();
    fake.with_state(|s| s.enforce_window = true);
    let connection = connect(&fake);
    // The computer's clock jumps (here: BingX's moves) after the offset was measured.
    fake.with_state(|s| s.clock_skew_ms = 600_000);
    let error = connection.balances().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transient);
    assert!(error.to_string().contains("clock"), "{error}");
}

#[test]
fn missing_credentials_are_reported_without_a_network_call() {
    let fake = FakeBingx::start();
    let error = Bingx
        .connect(&Credentials::new(), &env(&fake))
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let half = Credentials::new().with("api_key", API_KEY);
    assert_eq!(
        Bingx.connect(&half, &env(&fake)).err().unwrap().kind,
        ErrorKind::Invalid
    );
    assert_eq!(fake.server.request_count(), 0);
}

#[test]
fn a_wrong_secret_or_key_is_an_authentication_error_that_echoes_neither() {
    let fake = FakeBingx::start();
    let wrong_secret = credentials().with("secret_key", "not-the-secret-key-at-all");
    let error = Bingx.connect(&wrong_secret, &env(&fake)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.to_string().contains("secret key"), "{error}");

    let wrong_key = credentials().with("api_key", "not-the-api-key-at-all-either");
    let error = Bingx.connect(&wrong_key, &env(&fake)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    let shown = format!("{error} {} {:?}", error.detail, error.code);
    assert!(!shown.contains("not-the-api-key") && !shown.contains("not-the-secret"));
}

#[test]
fn the_http_level_failures_are_told_apart() {
    for (status, kind) in [
        (401, ErrorKind::Auth),
        (403, ErrorKind::Permission),
        // A bare 404 is a wrong path, never "no such order".
        (404, ErrorKind::Invalid),
        (
            429,
            ErrorKind::RateLimited {
                retry_after_ms: None,
            },
        ),
    ] {
        let server = MockServer::start(move |request| {
            if request.path() == "/openApi/swap/v2/server/time" {
                Reply::json(
                    200,
                    r#"{"code":0,"msg":"","data":{"serverTime":1700000000000}}"#,
                )
            } else {
                Reply::json(status, "")
            }
        });
        let error = Bingx
            .connect(
                &credentials(),
                &Env::default()
                    .with_loopback_base_url(server.url.clone())
                    .with_request_gap(std::time::Duration::from_millis(1)),
            )
            .err()
            .unwrap();
        match kind {
            ErrorKind::RateLimited { .. } => {
                assert!(
                    matches!(error.kind, ErrorKind::RateLimited { .. }),
                    "{status}"
                );
            }
            kind => assert_eq!(error.kind, kind, "HTTP {status}: {error}"),
        }
    }
}

#[test]
fn a_rate_limit_code_in_a_200_answer_is_a_rate_limit_with_the_wait_it_names() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.rate_limit_next = 1);
    let error = connection.balances().unwrap_err();
    assert_eq!(
        error.kind,
        ErrorKind::RateLimited {
            retry_after_ms: Some(1000)
        },
        "{error:?}"
    );
}

#[test]
fn a_key_that_cannot_trade_says_so_and_one_that_can_withdraw_is_flagged() {
    let fake = FakeBingx::start();
    fake.with_state(|s| s.view_only_key = true);
    let connection = connect(&fake);
    let permissions = connection.session().permissions;
    assert!(permissions.can_view && !permissions.can_trade && !permissions.trade_unstated);
    let spec = connection.product(&ProductId::new("BTC-USDT")).unwrap();
    assert_ne!(connection.capabilities(&spec).tradable, Tradability::Yes);
    // Nothing is sent for an order the key cannot place.
    let before = fake.server.request_count();
    let draft = OrderDraft {
        product: ProductId::new("BTC-USDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: d("0.001"),
            price: d("90000.00"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let error = connection
        .place(
            &draft,
            &ClientOrderId::new("0f8fad5b-d9cb-469f-a165-70867728950e"),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(fake.server.request_count(), before);

    let fake = FakeBingx::start();
    fake.with_state(|s| s.can_withdraw = true);
    assert!(connect(&fake).session().permissions.can_transfer);
}

#[test]
fn rights_are_read_from_the_restrictions_when_the_permissions_cannot_be() {
    let fake = FakeBingx::start();
    fake.with_state(|s| {
        s.permissions_endpoint_missing = true;
        s.view_only_key = true;
    });
    let permissions = connect(&fake).session().permissions;
    assert!(!permissions.can_trade && !permissions.trade_unstated);
    let fake = FakeBingx::start();
    fake.with_state(|s| {
        s.permissions_endpoint_missing = true;
        s.can_withdraw = true;
    });
    let permissions = connect(&fake).session().permissions;
    assert!(permissions.can_trade && permissions.can_transfer);
}

#[test]
fn a_key_whose_rights_cannot_be_read_is_not_said_to_be_allowed_to_trade() {
    let fake = FakeBingx::start();
    fake.with_state(|s| s.permissions_unreadable = true);
    let permissions = connect(&fake).session().permissions;
    assert!(permissions.trade_unstated, "{permissions:?}");
    assert!(!permissions.can_transfer);
}

#[test]
fn balances_split_what_is_free_from_what_orders_hold() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let balances = connection.balances().unwrap();
    let usdt = balances.iter().find(|b| b.asset == "USDT").unwrap();
    assert_eq!((usdt.available, usdt.held), (d("10000"), d("0")));
    let btc = balances.iter().find(|b| b.asset == "BTC").unwrap();
    assert_eq!((btc.available, btc.held), (d("0.5"), d("0.1")));
    assert_eq!(btc.account.as_str(), UID);
}

#[test]
fn a_market_is_read_with_its_rules_and_an_unknown_one_is_not_offered() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let spec = connection.product(&ProductId::new("BTC-USDT")).unwrap();
    assert_eq!((spec.base.as_str(), spec.quote.as_str()), ("BTC", "USDT"));
    assert_eq!(spec.price_increment, d("0.01"));
    assert_eq!(spec.base_increment, d("0.000001"));
    assert_eq!(connection.products().unwrap().len(), 1);
    let error = connection
        .product(&ProductId::new("NOPE-USDT"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn a_quote_has_the_book_and_the_last_price() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let quote = connection.quote(&ProductId::new("BTC-USDT")).unwrap();
    assert_eq!(quote.bid, Some(d("89999.5")));
    assert_eq!(quote.ask, Some(d("90000.5")));
    assert_eq!(quote.last, Some(d("90000")));
    assert!(quote.time_ms > 0);
    let error = connection.quote(&ProductId::new("NOPE-USDT")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

#[test]
fn what_can_be_placed_is_what_the_adapter_can_send() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let spec = connection.product(&ProductId::new("BTC-USDT")).unwrap();
    let caps = connection.capabilities(&spec);
    assert_eq!(caps.tradable, Tradability::Yes);
    assert_eq!(caps.order_types, [OrderType::Market, OrderType::Limit]);
    assert!(caps.post_only && caps.quote_sized_market);
    assert!(!caps.native_edit && !caps.atomic_replace && !caps.brackets);
    assert!(caps.stop_limit_tif.is_empty());
    let mut offline = spec.clone();
    offline.restrictions.offline = true;
    assert_ne!(connection.capabilities(&offline).tradable, Tradability::Yes);
}

#[test]
fn an_order_is_previewed_from_the_prices_and_the_fee_rates() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let limit = OrderDraft {
        product: ProductId::new("BTC-USDT"),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: d("0.01"),
            price: d("90000.00"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let preview = connection.preview(&limit).unwrap();
    // The price is below the ask, so it rests: the maker rate (0.0008 in the fake) is paid.
    assert_eq!(preview.quote_size, Some(d("900.0000")));
    assert_eq!(preview.fees, Some(d("0.7200000")));
    assert_eq!(preview.order_total, Some(d("900.7200000")));
    assert_eq!(preview.best_bid, Some(d("89999.5")));
    // Orders BingX cannot take are refused before anything is read or sent.
    let by_quantity = OrderDraft {
        kind: OrderKind::Market {
            size: OrderSize::Base(d("0.01")),
        },
        ..limit
    };
    assert_eq!(
        connection.preview(&by_quantity).unwrap_err().kind,
        ErrorKind::Unsupported
    );
}

#[test]
fn an_open_order_cannot_be_changed_in_place() {
    use crate::model::orders::OrderChange;
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let order = super::mapping::live_order(
        &serde_json::from_str(
            r#"{"symbol":"BTC-USDT","orderId":"1","side":"BUY","type":"LIMIT","status":"NEW",
            "price":"90000","origQty":"0.001"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let change = OrderChange {
        price: Some(d("1")),
        ..OrderChange::default()
    };
    assert_eq!(
        connection.preview_edit(&order, &change).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(
        connection.amend(&order, &change).unwrap_err().kind,
        ErrorKind::Unsupported
    );
}

#[test]
fn the_fee_schedule_is_the_reference_markets() {
    let fake = FakeBingx::start();
    let summary = connect(&fake).fee_summary().unwrap();
    assert_eq!(summary.maker_rate, Some(d("0.0008")));
    assert_eq!(summary.taker_rate, Some(d("0.001")));
}

#[test]
fn the_market_list_is_read_no_faster_than_bingx_allows() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    let started = std::time::Instant::now();
    for _ in 0..4 {
        connection.product(&ProductId::new("BTC-USDT")).unwrap();
    }
    // Four times the gap between requests (1 ms here), three waits between four reads.
    assert!(started.elapsed() >= std::time::Duration::from_millis(12));
}
