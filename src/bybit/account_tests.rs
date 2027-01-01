//! Connecting, reading the account and the markets, and what the key may do, against the fake
//! exchange (and, where the fake is too well behaved, a scripted server).

use super::fake::{API_KEY, FakeBybit, SECRET_KEY, UID, credentials};
use super::{Bybit, ID};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderKind, OrderSize, OrderType, ProductId, Side,
};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, Reply};

fn env(fake: &FakeBybit) -> Env {
    Env::default()
        .with_loopback_base_url(fake.url())
        .with_request_gap(std::time::Duration::from_millis(1))
}

fn connect(fake: &FakeBybit) -> Box<dyn Connection> {
    Bybit.connect(&credentials(), &env(fake)).expect("connect")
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

#[test]
fn connecting_measures_the_clock_reads_the_key_and_names_the_account() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let session = connection.session();
    assert_eq!(connection.broker(), ID);
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(!session.permissions.can_transfer && !session.permissions.trade_unstated);
    assert_eq!(session.accounts[0].id.as_str(), UID.to_string());

    let seen = fake.server.requests();
    let paths: Vec<_> = seen.iter().map(|r| r.path()).collect();
    assert_eq!(
        paths,
        [
            "/v5/market/time",
            "/v5/user/query-api",
            "/v5/account/wallet-balance"
        ]
    );
    // The time is public: no key and no signature leave with it.
    assert!(seen[0].header("x-bapi-api-key").is_none());
    assert!(seen[0].header("x-bapi-sign").is_none());
    // Everything after is signed, with the key, the time and the window in headers of their own.
    for request in &seen[1..] {
        assert_eq!(request.header("x-bapi-api-key"), Some(API_KEY));
        assert_eq!(request.header("x-bapi-recv-window"), Some("5000"));
        assert_eq!(request.header("x-bapi-sign").map(str::len), Some(64));
        assert!(request.header("x-bapi-timestamp").is_some());
        assert!(!request.target.contains(SECRET_KEY) && !request.target.contains(API_KEY));
    }
    assert_eq!(seen[2].query(), "accountType=UNIFIED");
}

#[test]
fn a_clock_that_is_off_is_corrected_by_what_bybit_says_the_time_is() {
    let fake = FakeBybit::start();
    // Bybit's clock is an hour ahead of this computer's: uncorrected, every request is refused
    // (the fake enforces the receive window as Bybit does).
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
            "stamped {} ms from Bybit's time",
            stamp - expected
        );
    }
}

#[test]
fn a_clock_the_fake_cannot_excuse_is_refused_with_advice_about_the_clock() {
    let fake = FakeBybit::start();
    fake.with_state(|s| s.enforce_window = true);
    let connection = connect(&fake);
    // The computer's clock jumps (here: Bybit's moves) after the offset was measured.
    fake.with_state(|s| s.clock_skew_ms = 600_000);
    let error = connection.balances().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transient);
    assert!(error.to_string().contains("clock"), "{error}");
}

#[test]
fn missing_credentials_are_reported_without_a_network_call() {
    let fake = FakeBybit::start();
    let error = Bybit
        .connect(&Credentials::new(), &env(&fake))
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let half = Credentials::new().with("api_key", API_KEY);
    assert_eq!(
        Bybit.connect(&half, &env(&fake)).err().unwrap().kind,
        ErrorKind::Invalid
    );
    assert_eq!(fake.server.request_count(), 0);
}

#[test]
fn a_wrong_secret_or_key_is_an_authentication_error_that_echoes_neither() {
    let fake = FakeBybit::start();
    let wrong_secret = credentials().with("secret_key", "not-the-secret-key-at-all");
    let error = Bybit.connect(&wrong_secret, &env(&fake)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.to_string().contains("secret key"), "{error}");

    let wrong_key = credentials().with("api_key", "not-the-api-key-at-all-either");
    let error = Bybit.connect(&wrong_key, &env(&fake)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    let shown = format!("{error} {} {:?}", error.detail, error.code);
    assert!(!shown.contains("not-the-api-key") && !shown.contains("not-the-secret"));
}

#[test]
fn the_http_level_failures_are_told_apart() {
    for (status, kind) in [
        (401, ErrorKind::Auth),
        (403, ErrorKind::Permission),
        // A bare 404 is a wrong path or a mode the account does not have, never "no such order".
        (404, ErrorKind::Invalid),
        (
            429,
            ErrorKind::RateLimited {
                retry_after_ms: None,
            },
        ),
    ] {
        let server = MockServer::start(move |request| {
            if request.path() == "/v5/market/time" {
                Reply::json(
                    200,
                    r#"{"retCode":0,"retMsg":"OK","result":{},"time":1700000000000}"#,
                )
            } else {
                Reply::json(status, "")
            }
        });
        let error = Bybit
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
fn a_rate_limit_code_in_a_200_answer_is_a_rate_limit() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.rate_limit_next = 1);
    let error = connection.balances().unwrap_err();
    assert!(
        matches!(
            error.kind,
            ErrorKind::RateLimited {
                retry_after_ms: Some(_)
            }
        ),
        "{error:?}"
    );
}

#[test]
fn a_key_that_cannot_trade_says_so_and_one_that_can_withdraw_is_flagged() {
    let fake = FakeBybit::start();
    fake.with_state(|s| s.view_only_key = true);
    let connection = connect(&fake);
    assert!(connection.session().permissions.can_view);
    assert!(!connection.session().permissions.can_trade);
    let spec = connection.products().unwrap().remove(0);
    let caps = connection.capabilities(&spec);
    assert!(!caps.is_tradable());
    assert!(
        caps.blocked_reason().unwrap().contains("Spot Trade"),
        "{:?}",
        caps.blocked_reason()
    );

    let fake = FakeBybit::start();
    fake.with_state(|s| s.can_withdraw = true);
    assert!(connect(&fake).session().permissions.can_transfer);
}

/// A server whose key information has the shape a changed API might send.
fn scripted(info: &'static str) -> MockServer {
    MockServer::start(move |request| match request.path() {
        "/v5/market/time" => Reply::json(
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{},"time":1700000000000}"#,
        ),
        "/v5/user/query-api" => Reply::json(
            200,
            format!(r#"{{"retCode":0,"retMsg":"OK","result":{info},"time":1}}"#),
        ),
        "/v5/account/wallet-balance" => Reply::json(
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"coin":[]}]},"time":1}"#,
        ),
        _ => Reply::json(404, "{}"),
    })
}

#[test]
fn a_key_that_does_not_state_its_permissions_is_not_taken_to_trade() {
    let server = scripted(r#"{"readOnly":0,"userID":7,"uta":1}"#);
    let connection = Bybit
        .connect(
            &credentials(),
            &Env::default().with_loopback_base_url(server.url.clone()),
        )
        .unwrap();
    let permissions = &connection.session().permissions;
    assert!(permissions.can_trade && permissions.trade_unstated);

    let read_only = scripted(
        r#"{"readOnly":1,"userID":7,"uta":1,"permissions":{"Spot":["SpotTrade"],"Wallet":[]}}"#,
    );
    let connection = Bybit
        .connect(
            &credentials(),
            &Env::default().with_loopback_base_url(read_only.url.clone()),
        )
        .unwrap();
    assert!(!connection.session().permissions.can_trade, "readOnly wins");

    let nameless = scripted(r#"{"readOnly":0,"uta":1}"#);
    let error = Bybit
        .connect(
            &credentials(),
            &Env::default().with_loopback_base_url(nameless.url.clone()),
        )
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("which account"), "{error}");
}

#[test]
fn balances_keep_available_and_held_apart() {
    let fake = FakeBybit::start();
    let balances = connect(&fake).balances().unwrap();
    let by_asset = |asset: &str| balances.iter().find(|b| b.asset == asset).unwrap();
    // A unified account's wallet states the total and what open orders lock.
    assert_eq!(by_asset("BTC").available.to_string(), "0.5");
    assert_eq!(by_asset("BTC").held.to_string(), "0.1");
    assert_eq!(by_asset("BTC").total().to_string(), "0.6");
    assert_eq!(by_asset("USDT").available.to_string(), "10000");
    assert_eq!(by_asset("USDT").account.as_str(), UID.to_string());
}

#[test]
fn a_unified_balance_is_called_available_only_on_bybits_word_or_proof() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let figures = |connection: &dyn Connection| -> Vec<(String, String, String)> {
        connection
            .balances()
            .unwrap()
            .into_iter()
            .map(|b| {
                (
                    b.asset,
                    b.available.normalize().to_string(),
                    b.held.normalize().to_string(),
                )
            })
            .collect()
    };
    let row = |asset: &str, available: &str, held: &str| {
        (asset.to_owned(), available.to_owned(), held.to_owned())
    };
    // Nothing but open orders uses funds (the account's margin and borrowing are stated, zero):
    // the balance less what the orders lock is free.
    assert_eq!(
        figures(connection.as_ref()),
        [row("USDT", "10000", "0"), row("BTC", "0.5", "0.1")]
    );
    // Margin is in use and Bybit gives no figure of what is free: none of it is called available,
    // for funds may be reserved that the wallet does not say.
    fake.with_state(|s| s.margin_in_use = true);
    assert_eq!(
        figures(connection.as_ref()),
        [row("USDT", "0", "10000"), row("BTC", "0", "0.6")]
    );
    // Bybit's own figure is used, with margin or without.
    fake.with_state(|s| s.reports_withdrawable = true);
    assert_eq!(
        figures(connection.as_ref()),
        [row("USDT", "9000", "1000"), row("BTC", "0.45", "0.15")]
    );
    fake.with_state(|s| s.margin_in_use = false);
    assert_eq!(
        figures(connection.as_ref()),
        [row("USDT", "9000", "1000"), row("BTC", "0.45", "0.15")]
    );
}

#[test]
fn what_a_balance_calls_available_never_exceeds_what_open_orders_leave() {
    use super::connection::split_balance;
    use super::wire::CoinDto;
    use rust_decimal::Decimal;
    let coin = |locked: &str, withdrawable: &str, borrowed: &str| CoinDto {
        coin: "BTC".to_owned(),
        wallet_balance: "1".to_owned(),
        locked: locked.to_owned(),
        available_to_withdraw: withdrawable.to_owned(),
        borrow_amount: borrowed.to_owned(),
        ..CoinDto::default()
    };
    let total = Decimal::ONE;
    let zero = Some(Decimal::ZERO);
    let split = |coin: &CoinDto, margin| {
        let (a, h) = split_balance(coin, total, margin);
        (a.to_string(), h.to_string())
    };
    // A figure bigger than the balance less the locked part is cut to it.
    assert_eq!(
        split(&coin("0.25", "0.9", "0"), zero),
        ("0.75".into(), "0.25".into())
    );
    // Borrowing, or an account whose margin is not stated, is no proof that nothing else is
    // reserved.
    assert_eq!(
        split(&coin("0.25", "", "0.1"), zero),
        ("0".into(), "1".into())
    );
    assert_eq!(
        split(&coin("0.25", "", "0"), None),
        ("0".into(), "1".into())
    );
    assert_eq!(
        split(&coin("0.25", "", "0"), zero),
        ("0.75".into(), "0.25".into())
    );
    // More locked than the balance (a stale figure) leaves nothing, and never a negative amount.
    assert_eq!(split(&coin("2", "", "0"), zero), ("0".into(), "1".into()));
}

#[test]
fn a_classic_account_reads_its_spot_wallet_and_gets_limit_orders_only() {
    let fake = FakeBybit::start();
    fake.with_state(|s| s.classic = true);
    let connection = connect(&fake);
    let balances = connection.balances().unwrap();
    let btc = balances.iter().find(|b| b.asset == "BTC").unwrap();
    assert_eq!(
        (btc.available.to_string(), btc.held.to_string()),
        ("0.5".into(), "0.1".into())
    );
    let seen = fake.server.requests();
    assert!(
        seen.iter()
            .filter(|r| r.path() == "/v5/account/wallet-balance")
            .all(|r| r.query() == "accountType=SPOT")
    );
    let spec = connection.products().unwrap().remove(0);
    let caps = connection.capabilities(&spec);
    assert_eq!(caps.order_types, vec![OrderType::Limit]);
    assert!(!caps.quote_sized_market);
    // A market order is refused before it is sent.
    let market = OrderDraft {
        product: ProductId::new("BTCUSDT"),
        side: Side::Buy,
        kind: OrderKind::Market {
            size: OrderSize::Base("0.001".parse().unwrap()),
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let error = connection
        .place(&market, &ClientOrderId::new("c1"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert_eq!(fake.posts_to_create(), 0);
}

#[test]
fn a_market_is_read_with_its_rules_and_what_it_takes() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let products = connection.products().unwrap();
    assert_eq!(products.len(), 1);
    let spec = &products[0];
    assert_eq!(spec.id.as_str(), "BTCUSDT");
    assert_eq!(spec.price_increment.to_string(), "0.01");
    assert_eq!(spec.base_increment.to_string(), "0.000001");
    assert_eq!(spec.quote_min.to_string(), "5");
    assert_eq!(spec.base_min.to_string(), "0.000048");
    let list = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == "/v5/market/instruments-info")
        .unwrap();
    assert_eq!(list.query(), "category=spot");
    assert!(list.header("x-bapi-api-key").is_none(), "public");

    let caps = connection.capabilities(spec);
    assert!(caps.allows(OrderType::Market) && caps.allows(OrderType::Limit));
    assert!(!caps.allows(OrderType::StopLimit));
    assert!(caps.quote_sized_market && caps.post_only && caps.native_edit);
    assert!(!caps.atomic_replace);

    let one = connection.product(&ProductId::new("BTCUSDT")).unwrap();
    assert_eq!(
        (&one.id, &one.price_increment),
        (&spec.id, &spec.price_increment)
    );
    let error = connection.product(&ProductId::new("NOPEUSDT")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn a_market_with_an_unstated_rule_is_not_offered_and_a_halted_one_says_so() {
    let server = MockServer::start(|request| match request.path() {
        "/v5/market/time" => Reply::json(
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{},"time":1700000000000}"#,
        ),
        "/v5/user/query-api" => Reply::json(
            200,
            r#"{"retCode":0,"result":{"readOnly":0,"userID":1,"uta":1,"permissions":{"Spot":["SpotTrade"]}}}"#,
        ),
        "/v5/account/wallet-balance" => Reply::json(200, r#"{"retCode":0,"result":{"list":[]}}"#),
        "/v5/market/instruments-info" => Reply::json(
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"spot","list":[
                {"symbol":"AAAUSDT","baseCoin":"AAA","quoteCoin":"USDT","status":"Closed",
                 "lotSizeFilter":{"basePrecision":"1","quotePrecision":"0.01","minOrderQty":"1","maxOrderQty":"100","minOrderAmt":"10","maxOrderAmt":"1000"},
                 "priceFilter":{"tickSize":"0.1"}},
                {"symbol":"BBBUSDT","baseCoin":"BBB","quoteCoin":"USDT","status":"Trading",
                 "priceFilter":{"tickSize":"0.1"}}
            ]},"time":1}"#,
        ),
        _ => Reply::json(404, "{}"),
    });
    let connection = Bybit
        .connect(
            &credentials(),
            &Env::default().with_loopback_base_url(server.url.clone()),
        )
        .unwrap();
    let products = connection.products().unwrap();
    let ids: Vec<_> = products.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        ["AAAUSDT"],
        "the market missing its lot size is dropped"
    );
    let caps = connection.capabilities(&products[0]);
    assert!(
        !caps.is_tradable(),
        "a market that is not trading cannot be traded"
    );
}

#[test]
fn the_best_prices_come_from_the_tickers_and_carry_bybits_time() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    let before = now_ms();
    let quote = connection.quote(&ProductId::new("BTCUSDT")).unwrap();
    assert_eq!(quote.bid.unwrap().to_string(), "89999.50");
    assert_eq!(quote.ask.unwrap().to_string(), "90000.50");
    assert_eq!(quote.last.unwrap().to_string(), "90000.00");
    assert!(quote.time_ms >= before && quote.time_ms < before + 5_000);
    let request = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == "/v5/market/tickers")
        .unwrap();
    assert_eq!(request.query(), "category=spot&symbol=BTCUSDT");
    assert!(request.header("x-bapi-api-key").is_none(), "public");
}

#[test]
fn the_fee_summary_is_the_accounts_own_rates() {
    let fake = FakeBybit::start();
    let fees = connect(&fake).fee_summary().unwrap();
    assert_eq!(fees.tier, "No VIP");
    assert_eq!(fees.maker_rate.unwrap().to_string(), "0.0008");
    assert_eq!(fees.taker_rate.unwrap().to_string(), "0.001");
}
