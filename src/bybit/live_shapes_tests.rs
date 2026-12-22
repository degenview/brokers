//! What Bybit's live service answered, replayed.
//!
//! The files in `fixtures/` are bodies captured on 2026-12-22 from the public market endpoints of
//! `api.bybit.com`, and from `api-testnet.bybit.com` and its WebSocket answering a request that
//! carried a made-up key. They hold no credential. They show only the public shapes and the error
//! envelopes: nothing that needs a real key was ever read (see `docs/bybit.md`).

use super::Bybit;
use super::api::classify;
use super::fake::{FakeBybit, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::testing::mock::{MockServer, Reply};

fn connect(fake: &FakeBybit) -> Box<dyn Connection> {
    Bybit
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(fake.url())
                .with_request_gap(std::time::Duration::from_millis(1)),
        )
        .expect("connect")
}

fn d(text: &str) -> rust_decimal::Decimal {
    text.parse().unwrap()
}

#[test]
fn the_live_market_list_gives_real_trading_rules() {
    let fake = FakeBybit::start();
    fake.with_state(|s| s.live_market_data = true);
    let connection = connect(&fake);
    let spec = connection
        .product(&crate::model::types::ProductId::new("BTCUSDT"))
        .unwrap();
    assert_eq!(spec.base, "BTC");
    assert_eq!(spec.quote, "USDT");
    assert_eq!(spec.price_increment, d("0.1"));
    assert_eq!(spec.base_increment, d("0.000001"));
    assert_eq!(spec.quote_increment, d("0.0000001"));
    assert_eq!(spec.base_min, d("0.000001"));
    assert_eq!(spec.quote_min, d("5"));
    assert_eq!(spec.base_max, Some(d("210")));
    assert_eq!(spec.quote_max, Some(d("8000000")));
    // The list of all markets: every one of the first three carries every rule.
    assert_eq!(connection.products().unwrap().len(), 3);
    // An unknown symbol is an empty list, which is "not a market", not a failure to read.
    let error = connection
        .product(&crate::model::types::ProductId::new("NOPEUSDT"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn live_prices_read_with_and_without_a_book() {
    let fake = FakeBybit::start();
    fake.with_state(|s| s.live_market_data = true);
    let connection = connect(&fake);
    let quote = connection
        .quote(&crate::model::types::ProductId::new("BTCUSDT"))
        .unwrap();
    assert_eq!(quote.bid, Some(d("45068.8")));
    assert_eq!(quote.ask, Some(d("45068.9")));
    assert_eq!(quote.last, Some(d("45068.9")));
    assert_eq!(quote.time_ms, 1_797_895_145_318, "Bybit's own stamp");
    // A market with no book states its bid and ask as empty text: only the last price is known.
    let thin = connection
        .quote(&crate::model::types::ProductId::new("USDTBRL"))
        .unwrap();
    assert_eq!((thin.bid, thin.ask), (None, None));
    assert_eq!(thin.last, Some(d("5.7026")));
    // The tickers answer an unknown symbol with code 10001.
    let error = connection
        .quote(&crate::model::types::ProductId::new("NOPEUSDT"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

#[test]
fn bybits_real_refusals_of_a_made_up_key_are_told_apart() {
    let text = |name: &str| -> serde_json::Value {
        let file = match name {
            "bad_key" => include_str!("fixtures/error_post_bad_key.json"),
            "query_api" => include_str!("fixtures/error_query_api_bad_key.json"),
            "missing" => include_str!("fixtures/error_post_missing_key.json"),
            "category" => include_str!("fixtures/error_illegal_category.json"),
            _ => unreachable!(),
        };
        serde_json::from_str(file).unwrap()
    };
    for name in ["bad_key", "query_api"] {
        let answer = text(name);
        assert_eq!(answer["retCode"], 10003);
        for write in [false, true] {
            let error = classify(
                answer["retCode"].as_i64().unwrap(),
                answer["retMsg"].as_str().unwrap(),
                write,
            );
            assert_eq!(error.kind, ErrorKind::Auth, "{name} write={write}");
            assert!(error.to_string().contains("API key"), "{error}");
        }
    }
    // A request with no key at all is a parameter error: refused before anything happened.
    let missing = text("missing");
    assert_eq!(missing["retCode"], 10001);
    assert!(missing["retMsg"].as_str().unwrap().contains("apiKey"));
    assert_eq!(
        classify(10001, missing["retMsg"].as_str().unwrap(), true).kind,
        ErrorKind::Rejected
    );
    assert_eq!(text("category")["retMsg"], "Illegal category");
}

#[test]
fn connecting_with_a_key_bybit_does_not_know_is_an_authentication_error() {
    // Bybit's testnet answered the key information of an unknown key with HTTP 200 and the code.
    let server = MockServer::start(|request| match request.path() {
        "/v5/market/time" => Reply::json(200, include_str!("fixtures/time_testnet.json")),
        "/v5/user/query-api" => {
            Reply::json(200, include_str!("fixtures/error_query_api_bad_key.json"))
        }
        _ => Reply::json(404, "{}"),
    });
    let error = Bybit
        .connect(
            &credentials(),
            &Env::default()
                .with_loopback_base_url(&server.url)
                .with_request_gap(std::time::Duration::from_millis(1)),
        )
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
}

#[test]
fn a_key_that_stops_working_is_one_whether_bybit_answers_401_or_with_the_code() {
    let fake = FakeBybit::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.revoked = true);
    // GET of an account endpoint: HTTP 401 with an empty body (read live on the testnet).
    let error = connection.balances().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth, "{error:?}");
    assert!(error.to_string().contains("credentials"), "{error}");
    let error = connection.open_orders().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    // POST: HTTP 200 with the code.
    let error = connection.cancel(&[crate::model::types::OrderId::new("BTCUSDT:1")]);
    assert_eq!(error.unwrap_err().kind, ErrorKind::Auth);
}
