//! Bybit spot. The only module that names Bybit.
//!
//! Base `https://api.bybit.com` (the global site: the regional sites, such as the EU, the
//! Netherlands, Turkey and Kazakhstan, have other hosts and other keys, and are not supported); the
//! account stream is the private WebSocket at `wss://stream.bybit.com/v5/private`. This is the
//! v5 API's `spot` category only: no derivatives, margin or options. Authentication is an API key
//! and its secret: every private request carries the key, a timestamp, a receive window and a
//! signature, an HMAC-SHA256 of those and the request's query or body, in headers (see [`signer`]).

mod api;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
mod history;
mod mapping;
mod orders;
pub mod signer;
mod stream;
#[cfg(feature = "testing")]
pub mod testnet;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::BybitConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_SECRET_KEY, ID};

/// The production API host.
pub(crate) const BASE_URL: &str = "https://api.bybit.com";

pub struct Bybit;

impl Broker for Bybit {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTCUSDT`, `btc/usdt` and `BTC-USDT` are one market. A bare coin is not read as a market:
        // Bybit has no default quote coin, and choosing one would trade something else. A
        // perpetual (`BTCUSDT.P`) is not a spot market and is not read as one.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        BybitConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(source: &str, symbol: &str) -> ProductResolution {
        Bybit.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn bybit_charts_resolve_to_the_same_market() {
        for (symbol, expected) in [
            ("BTCUSDT", "BTCUSDT"),
            ("btcusdt", "BTCUSDT"),
            ("ETH/BTC", "ETHBTC"),
            ("SOL-USDC", "SOLUSDC"),
        ] {
            assert_eq!(
                resolve("bybit", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(resolve("BYBIT", "BTCUSDT"), resolve("bybit", "BTCUSDT"));
    }

    #[test]
    fn other_sources_perpetuals_and_odd_symbols_are_never_substituted() {
        assert_eq!(
            resolve("coinbase", "BTC-USD"),
            ProductResolution::OtherSource { expected: "bybit" }
        );
        for bad in [
            "",
            "BTC",
            "BTC USDT",
            "BTCUSDT.P",
            "BTC_USDT",
            "BTCUSDT-PERP-X!",
        ] {
            assert_eq!(
                resolve("bybit", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_is_real_money_with_two_secret_fields() {
        assert!(DESCRIPTOR.real_money);
        assert!(DESCRIPTOR.experimental);
        assert_eq!(DESCRIPTOR.credential_fields.len(), 2);
        assert!(DESCRIPTOR.credential_fields.iter().all(|f| f.secret));
        assert_eq!(DESCRIPTOR.client_id.max_len, 36);
        assert!(!DESCRIPTOR.client_id.idempotent);
        assert_eq!(DESCRIPTOR.market_source, "bybit");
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
mod live_shapes_tests;

#[cfg(test)]
mod conformance_tests {
    use super::fake::BybitExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn bybit_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(BybitExchange::start()));
    }
}
