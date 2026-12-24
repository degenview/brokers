//! Connecting, reading the account and the markets, and what the key may do.

use std::time::Duration;

use rust_decimal::Decimal;

use super::fake::{API_KEY, FakeBitget, PASSPHRASE, SECRET_KEY, USER_ID, credentials};
use super::{Bitget, BitgetDemo, ID};
use crate::adapter::{Broker, Connection, Env};
use crate::error::ErrorKind;
use crate::model::capabilities::Tradability;
use crate::model::types::ProductId;
use crate::secret::Credentials;

fn env(fake: &FakeBitget) -> Env {
    Env::default()
        .with_loopback_base_url(fake.url())
        .with_request_gap(Duration::from_millis(1))
}

fn connect(fake: &FakeBitget) -> Box<dyn Connection> {
    Bitget.connect(&credentials(), &env(fake)).expect("connect")
}

#[test]
fn connecting_reads_the_clock_the_account_its_mode_and_balances() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    let session = connection.session();
    assert_eq!(connection.broker(), ID);
    assert!(session.permissions.can_view && session.permissions.can_trade);
    assert!(!session.permissions.can_transfer && !session.permissions.trade_unstated);
    assert_eq!(session.accounts[0].id.as_str(), USER_ID);

    let seen = fake.server.requests();
    let paths: Vec<_> = seen.iter().map(|r| r.path()).collect();
    assert_eq!(
        paths,
        [
            "/api/v2/public/time",
            "/api/v3/account/info",
            "/api/v3/account/settings",
            "/api/v3/account/assets"
        ]
    );
    // The time is public: no key leaves with it. Everything after is signed, the secret never sent.
    assert!(seen[0].header("access-key").is_none());
    for request in &seen[1..] {
        assert_eq!(request.header("access-key"), Some(API_KEY));
        assert_eq!(request.header("access-passphrase"), Some(PASSPHRASE));
        assert!(request.header("access-sign").is_some());
        assert!(!request.target.contains(SECRET_KEY));
    }
}

#[test]
fn a_clock_that_is_off_is_corrected_by_what_bitget_says_the_time_is() {
    let fake = FakeBitget::start();
    fake.with_state(|s| {
        s.clock_skew_ms = 3_600_000;
        s.enforce_window = true;
    });
    connect(&fake).balances().expect("balances");
}

#[test]
fn missing_credentials_are_reported_without_a_network_call() {
    let fake = FakeBitget::start();
    for credentials in [
        Credentials::new(),
        Credentials::new()
            .with("api_key", API_KEY)
            .with("secret_key", SECRET_KEY),
    ] {
        let error = Bitget.connect(&credentials, &env(&fake)).err().unwrap();
        assert_eq!(error.kind, ErrorKind::Invalid);
    }
    assert_eq!(fake.server.request_count(), 0);
}

#[test]
fn a_classic_account_is_refused_with_how_to_upgrade() {
    let fake = FakeBitget::start();
    fake.with_state(|s| s.classic_account = true);
    let error = Bitget.connect(&credentials(), &env(&fake)).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert!(
        error.to_string().contains("Unified Trading Account"),
        "{error}"
    );
}

#[test]
fn a_wrong_passphrase_and_a_wrong_secret_are_refused() {
    let fake = FakeBitget::start();
    for (field, value) in [("passphrase", "nope"), ("secret_key", "nope")] {
        let mut wrong = credentials();
        wrong = wrong.with(field, value);
        let error = Bitget.connect(&wrong, &env(&fake)).err().unwrap();
        assert_eq!(error.kind, ErrorKind::Auth, "{field}");
    }
}

#[test]
fn a_read_only_key_connects_and_cannot_trade_and_a_withdraw_key_is_flagged() {
    let fake = FakeBitget::start();
    fake.with_state(|s| s.view_only_key = true);
    let connection = connect(&fake);
    assert!(!connection.session().permissions.can_trade);
    let spec = connection.product(&ProductId::new("BTCUSDT")).unwrap();
    assert!(matches!(
        connection.capabilities(&spec).tradable,
        Tradability::No { .. }
    ));

    fake.with_state(|s| {
        s.view_only_key = false;
        s.can_withdraw = true;
    });
    assert!(connect(&fake).session().permissions.can_transfer);
}

#[test]
fn balances_markets_quotes_and_fees_are_read() {
    let fake = FakeBitget::start();
    let connection = connect(&fake);
    let balances = connection.balances().unwrap();
    assert_eq!(balances[1].asset, "BTC");
    assert_eq!(balances[1].held, Decimal::new(1, 1));
    assert_eq!(connection.products().unwrap().len(), 1);
    let id = ProductId::new("BTCUSDT");
    let quote = connection.quote(&id).unwrap();
    assert!(quote.bid < quote.ask && quote.time_ms > 0);
    let fees = connection.fee_summary().unwrap();
    assert_eq!(fees.taker_rate, Some(Decimal::new(1, 3)));
    let unknown = ProductId::new("ZZZUSDT");
    assert_eq!(
        connection.product(&unknown).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(
        connection.quote(&unknown).unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[test]
fn every_request_of_a_demo_account_says_demo_and_a_live_one_never_does() {
    for (broker, demo) in [(&Bitget as &dyn Broker, None), (&BitgetDemo, Some("1"))] {
        let fake = FakeBitget::start();
        let connection = broker
            .connect(&credentials(), &env(&fake))
            .expect("connect");
        assert_eq!(connection.broker(), broker.descriptor().id);
        connection
            .quote(&ProductId::new("BTCUSDT"))
            .expect("a public read");
        for request in fake.server.requests() {
            assert_eq!(request.header("paptrading"), demo, "{}", request.path());
        }
    }
}
