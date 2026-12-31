//! What Pionex's live service answered, replayed.
//!
//! The files in `fixtures/` are bodies **recorded** on 2026-12-31: from the public market endpoints
//! of `api.pionex.com`, from its private endpoints answering a `GET` without a key, without a
//! signature or with a made-up key, and from `ws.pionex.com` refusing a sign-in with a made-up key.
//! `ws_invalid_topic.json` is a frame of the public market socket, asked for a private topic.
//! `symbols_selection.json` holds nine rows of the 387 that were listed. None holds a credential.
//! Nothing that needs a real key was ever read (see `docs/pionex.md`).

use super::Pionex;
use super::fake::{FakePionex, credentials};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::types::ProductId;
use crate::testing::mock::{MockServer, Reply};
use rust_decimal::Decimal;
use std::time::Duration;

fn env(url: &str) -> Env {
    Env::default()
        .with_loopback_base_url(url)
        .with_request_gap(Duration::from_millis(1))
}

fn connect() -> (FakePionex, Box<dyn Connection>) {
    let fake = FakePionex::start();
    fake.with_state(|s| s.live_market_data = true);
    let connection = Pionex.connect(&credentials(), &env(fake.url())).unwrap();
    (fake, connection)
}

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

#[test]
fn the_live_market_list_gives_real_trading_rules() {
    let (_fake, connection) = connect();
    let spec = connection.product(&ProductId::new("BTC_USDT")).unwrap();
    assert_eq!((spec.base.as_str(), spec.quote.as_str()), ("BTC", "USDT"));
    assert_eq!(
        (spec.price_increment, spec.base_increment),
        (d("0.01"), d("0.000001"))
    );
    assert_eq!(
        (spec.base_min, spec.base_max),
        (d("0.000001"), Some(d("1000")))
    );
    assert_eq!(spec.quote_min, d("10"));
    assert!(spec.restrictions.blocked_reason().is_none());
    let error = connection
        .product(&ProductId::new("NOPE_USDT"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[test]
fn every_live_row_is_read_and_a_market_that_is_off_is_kept_as_such() {
    let (_fake, connection) = connect();
    let products = connection.products().unwrap();
    assert_eq!(products.len(), 9);
    let ball = products
        .iter()
        .find(|p| p.id.as_str() == "8BALL_USDT")
        .unwrap();
    // The coin it trades is called something else than the market.
    assert_eq!(ball.base, "EIGHTBALL");
    assert_eq!(ball.display_name, "8BALL/USDT");
    assert!(ball.restrictions.trading_disabled);
}

#[test]
fn the_live_prices_are_read() {
    let (_fake, connection) = connect();
    let quote = connection.quote(&ProductId::new("BTC_USDT")).unwrap();
    assert_eq!(
        (quote.bid, quote.ask, quote.last),
        (
            Some(d("50920.87")),
            Some(d("50920.88")),
            Some(d("50916.88"))
        )
    );
    let error = connection.quote(&ProductId::new("NOPE_USDT")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
}

#[test]
fn the_live_refusals_in_a_200_are_credential_errors() {
    for body in [
        include_str!("fixtures/error_no_key.json"),
        include_str!("fixtures/error_no_signature.json"),
        include_str!("fixtures/error_unknown_key.json"),
        include_str!("fixtures/error_unknown_key_trade.json"),
    ] {
        let server = MockServer::start(move |_| Reply::json(200, body));
        let error = Pionex
            .connect(&credentials(), &env(&server.url))
            .err()
            .unwrap();
        assert_eq!(error.kind, ErrorKind::Auth, "{body}");
        assert_eq!(server.request_count(), 1, "not tried again");
    }
    // A stream's refusal of an old timestamp has the code a REST answer has.
    let old = include_str!("fixtures/ws_old_timestamp.json");
    let code = serde_json::from_str::<serde_json::Value>(old).unwrap()["code"].clone();
    assert_eq!(
        super::api::classify(code.as_str().unwrap(), "", false).kind,
        ErrorKind::Transient
    );
}

#[test]
fn a_path_pionex_does_not_have_is_never_no_such_order() {
    let server =
        MockServer::start(|_| Reply::json(404, include_str!("fixtures/error_unknown_path.json")));
    let error = Pionex
        .connect(&credentials(), &env(&server.url))
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
}
