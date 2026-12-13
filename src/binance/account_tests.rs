//! Connecting, reading the account and the markets, and what the key may do, against the fake
//! exchange (and, where the fake is too well behaved, a scripted server).

use super::fake::{API_KEY, FakeBinance, SECRET_KEY, UID, credentials};
use super::{Binance, ID};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::types::{OrderType, ProductId};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, Reply};

fn env(fake: &FakeBinance) -> Env {
    Env::default()
        .with_loopback_base_url(fake.url())
        .with_request_gap(std::time::Duration::from_millis(1))
}

fn connect(fake: &FakeBinance) -> Box<dyn Connection> {
    Binance
        .connect(&credentials(), &env(fake))
        .expect("connect")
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
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let session = connection.session();
    assert_eq!(connection.broker(), ID);
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(!session.permissions.can_transfer);
    assert_eq!(session.accounts[0].id.as_str(), UID.to_string());

    let seen = fake.server.requests();
    let paths: Vec<_> = seen.iter().map(|r| r.path()).collect();
    assert_eq!(
        paths,
        [
            "/api/v3/time",
            "/sapi/v1/account/apiRestrictions",
            "/api/v3/account"
        ]
    );
    // The time is public: no key and no signature leave with it.
    assert!(seen[0].header("x-mbx-apikey").is_none());
    assert!(!seen[0].query().contains("signature"));
    // Everything after is signed, with the key in the header and the signature last.
    for request in &seen[1..] {
        assert_eq!(request.header("x-mbx-apikey"), Some(API_KEY));
        let query = request.query();
        assert!(query.contains("recvWindow=5000&timestamp="), "{query}");
        assert!(
            query
                .rsplit_once("&signature=")
                .is_some_and(|(_, s)| s.len() == 64),
            "{query}"
        );
        assert!(!query.contains(SECRET_KEY) && !query.contains(API_KEY));
    }
}

#[test]
fn a_clock_that_is_off_is_corrected_by_what_binance_says_the_time_is() {
    let fake = FakeBinance::start();
    // Binance's clock is an hour ahead of this computer's: uncorrected, every request is refused.
    fake.with_state(|s| s.clock_skew_ms = 3_600_000);
    let connection = connect(&fake);
    connection.balances().expect("balances");
    let expected = now_ms() + 3_600_000;
    let stamps = fake.with_state(|s| s.timestamps_seen.clone());
    assert!(stamps.len() >= 3);
    for stamp in stamps {
        assert!(
            (stamp - expected).abs() < 5_000,
            "stamped {} ms from Binance's time",
            stamp - expected
        );
    }
}

#[test]
fn missing_credentials_are_reported_without_a_network_call() {
    let fake = FakeBinance::start();
    let error = Binance
        .connect(&Credentials::new(), &env(&fake))
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let half = Credentials::new().with("api_key", API_KEY);
    assert_eq!(
        Binance.connect(&half, &env(&fake)).err().unwrap().kind,
        ErrorKind::Invalid
    );
    assert_eq!(fake.server.request_count(), 0);
}

#[test]
fn a_wrong_secret_or_key_is_an_authentication_error_that_echoes_neither() {
    let fake = FakeBinance::start();
    let wrong_secret = credentials().with("secret_key", "not-the-secret-key-at-all");
    let error = Binance.connect(&wrong_secret, &env(&fake)).err().unwrap();
    assert_eq!(
        error.kind,
        ErrorKind::Auth,
        "-1022 is a plain 400 at Binance"
    );
    assert!(error.to_string().contains("secret key"), "{error}");

    let wrong_key = credentials().with("api_key", "not-the-api-key-at-all-either");
    let error = Binance.connect(&wrong_key, &env(&fake)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    let shown = format!("{error} {} {:?}", error.detail, error.code);
    assert!(!shown.contains("not-the-api-key") && !shown.contains("not-the-secret"));
}

#[test]
fn a_key_that_cannot_read_is_refused_and_one_that_cannot_trade_says_so() {
    let unreadable = MockServer::start(|request| match request.path() {
        "/api/v3/time" => Reply::json(200, r#"{"serverTime":1700000000000}"#),
        _ => Reply::json(
            200,
            r#"{"enableReading":false,"enableSpotAndMarginTrading":false}"#,
        ),
    });
    let error = Binance
        .connect(
            &credentials(),
            &Env::default().with_loopback_base_url(unreadable.url.clone()),
        )
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert!(error.to_string().contains("Enable Reading"), "{error}");

    let fake = FakeBinance::start();
    fake.with_state(|s| s.view_only_key = true);
    let connection = connect(&fake);
    assert!(!connection.session().permissions.can_trade);
    let spec = connection.products().unwrap().remove(0);
    let caps = connection.capabilities(&spec);
    assert!(!caps.is_tradable());
    assert!(
        caps.blocked_reason()
            .unwrap()
            .contains("Spot & Margin Trading"),
        "{:?}",
        caps.blocked_reason()
    );
}

#[test]
fn a_key_that_can_withdraw_is_flagged_because_it_never_needs_to() {
    let fake = FakeBinance::start();
    fake.with_state(|s| s.can_withdraw = true);
    assert!(connect(&fake).session().permissions.can_transfer);
}

#[test]
fn balances_keep_available_and_held_apart() {
    let fake = FakeBinance::start();
    let balances = connect(&fake).balances().unwrap();
    let by_asset = |asset: &str| balances.iter().find(|b| b.asset == asset).unwrap();
    assert_eq!(by_asset("BTC").available.to_string(), "0.50000000");
    assert_eq!(by_asset("BTC").held.to_string(), "0.10000000");
    assert_eq!(by_asset("BTC").total().to_string(), "0.60000000");
    assert_eq!(by_asset("USDT").available.to_string(), "10000.00000000");
    assert_eq!(by_asset("USDT").account.as_str(), UID.to_string());
}

#[test]
fn a_market_is_read_with_its_rules_and_what_it_takes() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let products = connection.products().unwrap();
    assert_eq!(products.len(), 1);
    let spec = &products[0];
    assert_eq!(spec.id.as_str(), "BTCUSDT");
    assert_eq!(spec.price_increment.to_string(), "0.01000000");
    assert_eq!(spec.base_increment.to_string(), "0.00001000");
    assert_eq!(spec.quote_min.to_string(), "5.00000000");
    let query = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == "/api/v3/exchangeInfo")
        .unwrap()
        .query()
        .to_owned();
    assert!(query.contains("permissions=SPOT"), "{query}");

    let caps = connection.capabilities(spec);
    assert!(caps.allows(OrderType::Market) && caps.allows(OrderType::Limit));
    assert!(caps.allows(OrderType::StopLimit));
    assert!(caps.quote_sized_market && caps.post_only);
    assert!(
        !caps.native_edit,
        "Binance changes an order only by replacing it"
    );

    let one = connection.product(&ProductId::new("BTCUSDT")).unwrap();
    assert_eq!(
        (&one.id, &one.price_increment),
        (&spec.id, &spec.price_increment)
    );
    let error = connection.product(&ProductId::new("NOPEUSDT")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn a_market_with_an_unstated_rule_is_not_offered_and_a_limit_only_one_says_so() {
    let server = MockServer::start(|request| match request.path() {
        "/api/v3/time" => Reply::json(200, r#"{"serverTime":1700000000000}"#),
        "/sapi/v1/account/apiRestrictions" => Reply::json(
            200,
            r#"{"enableReading":true,"enableSpotAndMarginTrading":true}"#,
        ),
        "/api/v3/account" => Reply::json(200, r#"{"canTrade":true,"uid":1,"balances":[]}"#),
        "/api/v3/exchangeInfo" => Reply::json(
            200,
            r#"{"symbols":[
                {"symbol":"AAAUSDT","status":"TRADING","baseAsset":"AAA","quoteAsset":"USDT","isSpotTradingAllowed":true,
                 "orderTypes":["LIMIT","LIMIT_MAKER"],
                 "filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","minQty":"1","maxQty":"100","stepSize":"1"},{"filterType":"NOTIONAL","minNotional":"10"}]},
                {"symbol":"BBBUSDT","status":"TRADING","baseAsset":"BBB","quoteAsset":"USDT","isSpotTradingAllowed":true,
                 "filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"}]}
            ]}"#,
        ),
        _ => Reply::json(404, "{}"),
    });
    let connection = Binance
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
    assert_eq!(caps.order_types, vec![OrderType::Limit]);
    assert!(!caps.quote_sized_market);
}

#[test]
fn the_best_prices_come_from_the_book_and_are_stamped_when_asked_for() {
    let fake = FakeBinance::start();
    let connection = connect(&fake);
    let before = now_ms();
    let quote = connection.quote(&ProductId::new("BTCUSDT")).unwrap();
    assert_eq!(quote.bid.unwrap().to_string(), "89999.50");
    assert_eq!(quote.ask.unwrap().to_string(), "90000.50");
    assert!(quote.time_ms >= before && quote.time_ms < before + 5_000);
    let request = fake
        .server
        .requests()
        .into_iter()
        .find(|r| r.path() == "/api/v3/ticker/bookTicker")
        .unwrap();
    assert_eq!(request.query(), "symbol=BTCUSDT");
    assert!(request.header("x-mbx-apikey").is_none(), "public");
}

#[test]
fn the_fee_summary_is_the_accounts_own_rates() {
    let fake = FakeBinance::start();
    let fees = connect(&fake).fee_summary().unwrap();
    assert_eq!(fees.tier, "Spot");
    assert_eq!(fees.maker_rate.unwrap().to_string(), "0.00150000");
    assert_eq!(fees.taker_rate.unwrap().to_string(), "0.00150000");
}
