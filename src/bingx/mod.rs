//! BingX spot. The only module that names BingX.
//!
//! Base `https://open-api.bingx.com`; the account stream is the user-data WebSocket at
//! `wss://open-api-ws.bingx.com/market` with a listen key (see `stream.rs`). This is the spot API
//! only: no perpetual futures, no standard futures, no transfers or withdrawals. Authentication is
//! an API key and its secret: every private request carries the key in a header, a timestamp and a
//! signature, an HMAC-SHA256 of the request's sorted parameters (see [`signer`]).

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

pub use connection::BingxConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_SECRET_KEY, ID};

/// The production API host.
pub(crate) const BASE_URL: &str = "https://open-api.bingx.com";

pub struct Bingx;

impl Broker for Bingx {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTC-USDT`, `btc/usdt` and `BTCUSDT` are one market. A bare coin is not read as a market:
        // choosing a quote asset for it would trade something else. A perpetual (`BTCUSDT.P`) is not
        // a spot market and is not read as one.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        BingxConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(source: &str, symbol: &str) -> ProductResolution {
        Bingx.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn bingx_charts_resolve_to_the_same_market() {
        for (symbol, expected) in [
            ("BTC-USDT", "BTC-USDT"),
            ("btcusdt", "BTC-USDT"),
            ("ETH/BTC", "ETH-BTC"),
            ("SOL-USDC", "SOL-USDC"),
        ] {
            assert_eq!(
                resolve("bingx", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(resolve("BINGX", "BTC-USDT"), resolve("bingx", "BTC-USDT"));
    }

    #[test]
    fn other_sources_perpetuals_and_odd_symbols_are_never_substituted() {
        assert_eq!(
            resolve("coinbase", "BTC-USD"),
            ProductResolution::OtherSource { expected: "bingx" }
        );
        for bad in [
            "",
            "BTC",
            "BTC USDT",
            "BTCUSDT.P",
            "BTC_USDT",
            "ZK-OLD-USDT",
            "BTCUSDT-PERP-X!",
        ] {
            assert_eq!(
                resolve("bingx", bad),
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
        assert_eq!(DESCRIPTOR.market_source, "bingx");
        assert_eq!(ID.as_str(), "bingx");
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
    use super::fake::BingxExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn bingx_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(BingxExchange::start()));
    }
}
