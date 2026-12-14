//! Binance spot. The only module that names Binance.
//!
//! Base `https://api.binance.com`; the account stream is the WebSocket API at
//! `wss://ws-api.binance.com`. This is not Binance.US, which has other hosts and its own keys, and
//! not futures. Authentication is an API key and its secret: every private request carries the key
//! in `X-MBX-APIKEY` and a signature, an HMAC-SHA256 of the query string, as its last parameter
//! (see [`signer`]).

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

pub use connection::BinanceConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_SECRET_KEY, ID};

/// The production API host.
pub(crate) const BASE_URL: &str = "https://api.binance.com";

pub struct Binance;

impl Broker for Binance {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTCUSDT`, `btc/usdt` and `BTC-USDT` are one market. A bare asset is not read as a market:
        // Binance has no default quote asset, and choosing one would trade something else.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        BinanceConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(source: &str, symbol: &str) -> ProductResolution {
        Binance.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn binance_charts_resolve_to_the_same_market() {
        for (symbol, expected) in [
            ("BTCUSDT", "BTCUSDT"),
            ("btcusdt", "BTCUSDT"),
            ("ETH/BTC", "ETHBTC"),
            ("SOL-USDC", "SOLUSDC"),
        ] {
            assert_eq!(
                resolve("binance", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(resolve("BINANCE", "BTCUSDT"), resolve("binance", "BTCUSDT"));
    }

    #[test]
    fn other_sources_and_odd_symbols_are_never_substituted() {
        assert_eq!(
            resolve("coinbase", "BTC-USD"),
            ProductResolution::OtherSource {
                expected: "binance"
            }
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
                resolve("binance", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_is_real_money_with_two_secret_fields() {
        assert!(DESCRIPTOR.real_money);
        assert!(!DESCRIPTOR.experimental);
        assert_eq!(DESCRIPTOR.credential_fields.len(), 2);
        assert!(DESCRIPTOR.credential_fields.iter().all(|f| f.secret));
        assert_eq!(DESCRIPTOR.client_id.max_len, 36);
        assert!(!DESCRIPTOR.client_id.idempotent);
    }
}

#[cfg(test)]
mod account_tests;

#[cfg(test)]
mod orders_tests;

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
mod conformance_tests {
    use super::fake::BinanceExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn binance_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(BinanceExchange::start()));
    }
}

#[cfg(test)]
mod leak_tests;
