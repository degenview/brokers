//! Kraken spot. The only module that names Kraken.
//!
//! Base `https://api.kraken.com` (REST, under `/0`); the account stream is the authenticated
//! WebSocket API v2 at `wss://ws-auth.kraken.com/v2`. This is Kraken's spot market, not margin,
//! futures (a separate exchange with other keys), Earn or staking. Authentication is an API key and
//! its private key: every private request is a form-encoded `POST` that starts with a `nonce`, and
//! carries the key in `API-Key` and an HMAC-SHA512 signature of the request in `API-Sign` (see
//! [`signer`]). `docs/kraken.md` lists what was verified and what was inferred.

mod api;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
mod mapping;
mod orders;
pub mod signer;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::KrakenConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_PRIVATE_KEY, ID};

/// The production API host.
pub(crate) const BASE_URL: &str = "https://api.kraken.com";

pub struct Kraken;

impl Broker for Kraken {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTC/USD`, `btc-usd` and `XBT/USD` are one market. A symbol without a separator
        // (`XBTUSD`) is not read: where it splits into two assets is a guess, and a wrong guess
        // trades another market.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        KrakenConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(source: &str, symbol: &str) -> ProductResolution {
        Kraken.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn kraken_charts_resolve_to_the_same_market_whatever_the_spelling() {
        for (symbol, expected) in [
            ("BTC/USD", "BTC/USD"),
            ("btc-usd", "BTC/USD"),
            ("XBT/USD", "BTC/USD"),
            ("XXBT/ZUSD", "BTC/USD"),
            ("XDG/EUR", "DOGE/EUR"),
            ("ETH/BTC", "ETH/BTC"),
            ("ETH/XBT", "ETH/BTC"),
        ] {
            assert_eq!(
                resolve("kraken", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(resolve("KRAKEN", "BTC/USD"), resolve("kraken", "BTC/USD"));
    }

    #[test]
    fn other_sources_and_odd_symbols_are_never_substituted() {
        assert_eq!(
            resolve("binance", "BTCUSDT"),
            ProductResolution::OtherSource { expected: "kraken" }
        );
        for bad in [
            "",
            "BTC",
            "XBTUSD",
            "BTCUSD",
            "BTC USD",
            "BTC_USD",
            "BTC/USD.F",
            "BTC/US$",
        ] {
            assert_eq!(
                resolve("kraken", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_is_real_money_with_two_secret_fields() {
        assert!(DESCRIPTOR.real_money);
        // Until a read-only key has been run against it (docs/kraken.md, "What could not be tested live").
        assert!(DESCRIPTOR.experimental);
        assert_eq!(DESCRIPTOR.credential_fields.len(), 2);
        assert!(DESCRIPTOR.credential_fields.iter().all(|f| f.secret));
        assert_eq!(
            DESCRIPTOR.credential_fields[1].kind,
            crate::adapter::FieldKind::Base64
        );
        assert_eq!(DESCRIPTOR.client_id.max_len, 36);
        assert!(!DESCRIPTOR.client_id.idempotent);
        assert_eq!(DESCRIPTOR.market_source, "kraken");
    }
}

#[cfg(test)]
mod account_tests;

#[cfg(test)]
mod orders_tests;

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
mod leak_tests;

#[cfg(test)]
mod published_examples_tests;

#[cfg(test)]
mod conformance_tests {
    use super::fake::KrakenExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn kraken_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(KrakenExchange::start()));
    }

    /// The same, with the exchange telling the stream about every order as it is created, as
    /// Kraken does: the stream then knows each order completely and needs no read to fill gaps.
    #[test]
    fn kraken_passes_the_suite_when_the_stream_announces_creations() {
        run_all(|| {
            let exchange = KrakenExchange::start();
            exchange.rest.with_state(|s| s.announce_creates = true);
            Box::new(exchange)
        });
    }
}
