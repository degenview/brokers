//! What BingX's live service answered, replayed.
//!
//! The files in `fixtures/` named `symbols_*`, `ticker24hr_*`, `server_time_*` and `error_*` are
//! bodies captured on 2026-12-22 from the public market endpoints of `open-api.bingx.com` and from
//! its private endpoints answering a request that carried a made-up key. The `ws_*` files are
//! frames its WebSocket sent, unpacked: the heartbeat and the acknowledgement of a subscription
//! were read on the public market stream, the refusals on a connection with a made-up listen key.
//! They hold no credential. They show only the public shapes and the error envelopes: nothing that needs a real
//! key was ever read (see `docs/bingx.md`).

use super::Bingx;
use super::api::classify;
use super::fake::{FakeBingx, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::types::ProductId;
use crate::testing::mock::{MockServer, Reply};

fn connect(fake: &FakeBingx) -> Box<dyn Connection> {
    Bingx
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
    let fake = FakeBingx::start();
    fake.with_state(|s| s.live_market_data = true);
    let connection = connect(&fake);
    let spec = connection.product(&ProductId::new("BTC-USDT")).unwrap();
    assert_eq!((spec.base.as_str(), spec.quote.as_str()), ("BTC", "USDT"));
    assert_eq!(spec.price_increment, d("0.01"));
    assert_eq!(spec.base_increment, d("0.000001"));
    assert_eq!(spec.base_min, d("0.0001826"));
    assert_eq!(spec.base_max, Some(d("18.2663756")));
    assert_eq!(spec.quote_min, d("0.5"));
    assert_eq!(spec.quote_max, Some(d("7588825.16352942")));
    assert!(spec.restrictions.blocked_reason().is_none());
    // An unknown symbol is `"symbols": null`: "not a market", not a failure to read.
    let error = connection
        .product(&ProductId::new("NOPE-USDT"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn the_live_list_keeps_a_market_that_is_shut_and_one_the_api_may_not_trade() {
    let fake = FakeBingx::start();
    fake.with_state(|s| s.live_market_data = true);
    let connection = connect(&fake);
    let products = connection.products().unwrap();
    let find = |name: &str| products.iter().find(|p| p.id.as_str() == name);
    assert!(find("BTC-USDT").is_some());
    // Status 0: offline. The API states `false`: not tradable through the API.
    let taker = find("TAKER-USDT").expect("an offline market is still listed");
    assert!(taker.restrictions.offline);
    let re = find("RE-USDT").expect("a market closed to the API is still listed");
    assert!(re.restrictions.trading_disabled);
    assert!(connection.capabilities(re).tradable != crate::model::capabilities::Tradability::Yes);
    // A name with a dash inside the base cannot be split with certainty: never guessed.
    assert!(find("ZK-OLD-USDT").is_none());
}

#[test]
fn the_live_ticker_has_a_book_and_the_time_bingx_stamped() {
    let fake = FakeBingx::start();
    fake.with_state(|s| s.live_market_data = true);
    let connection = connect(&fake);
    let quote = connection.quote(&ProductId::new("BTC-USDT")).unwrap();
    assert_eq!(quote.bid, Some(d("45271.02")));
    assert_eq!(quote.ask, Some(d("45271.04")));
    assert_eq!(quote.last, Some(d("45276")));
    assert_eq!(quote.time_ms, 1_797_949_789_826, "BingX's own stamp");
    // An unknown symbol is code 100204 in a 200.
    let error = connection.quote(&ProductId::new("NOPE-USDT")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

#[test]
fn bingxs_real_refusals_of_a_made_up_key_are_told_apart() {
    let parse = |text: &str| -> serde_json::Value { serde_json::from_str(text).unwrap() };
    let bad = parse(include_str!("fixtures/error_bad_key.json"));
    let missing = parse(include_str!("fixtures/error_missing_key.json"));
    for answer in [&bad, &missing] {
        assert_eq!(answer["code"], 100_413);
        for write in [false, true] {
            let error = classify(
                answer["code"].as_i64().unwrap(),
                answer["msg"].as_str().unwrap(),
                write,
            );
            assert_eq!(error.kind, ErrorKind::Auth, "write={write}");
            assert!(error.to_string().contains("API key"), "{error}");
        }
    }
    // A wrong method or an endpoint that is not there: our mistake, refused before anything
    // happened, never an outcome that is unknown.
    for text in [
        include_str!("fixtures/error_wrong_method.json"),
        include_str!("fixtures/error_no_such_endpoint.json"),
    ] {
        let answer = parse(text);
        assert_eq!(answer["code"], 100_400);
        let error = classify(100_400, answer["msg"].as_str().unwrap(), true);
        assert_eq!(error.kind, ErrorKind::Rejected);
    }
}

#[test]
fn connecting_with_a_key_bingx_does_not_know_is_an_authentication_error() {
    // BingX answered every private endpoint of an unknown key with HTTP 200 and the code.
    let server = MockServer::start(|request| match request.path() {
        "/openApi/swap/v2/server/time" => {
            Reply::json(200, include_str!("fixtures/server_time_swap.json"))
        }
        _ => Reply::json(200, include_str!("fixtures/error_bad_key.json")),
    });
    let error = Bingx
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
fn a_key_that_stops_working_is_one_whether_bingx_answers_404_or_with_the_code() {
    let fake = FakeBingx::start();
    let connection = connect(&fake);
    fake.with_state(|s| s.revoked = true);
    // A read: HTTP 200 with code 100413.
    let error = connection.balances().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth, "{error:?}");
    assert_eq!(connection.open_orders().unwrap_err().kind, ErrorKind::Auth);
    // A write: the same code. A refusal of the key is known to have changed nothing.
    let results = connection.cancel(&[crate::model::types::OrderId::new("BTC-USDT:1")]);
    assert_eq!(results.unwrap_err().kind, ErrorKind::Auth);
}

#[test]
fn the_server_time_of_the_swap_market_is_milliseconds_and_the_spot_one_seconds() {
    let swap: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/server_time_swap.json")).unwrap();
    let spot: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/server_time_spot.json")).unwrap();
    let ms = swap["data"]["serverTime"].as_i64().unwrap();
    let seconds = spot["data"]["serverTime"].as_i64().unwrap();
    assert!(ms > 1_000_000_000_000, "{ms}");
    assert!(seconds < 100_000_000_000, "{seconds}");
}
