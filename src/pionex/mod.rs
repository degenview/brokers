//! Pionex: spot trading over its Trade API and its private WebSocket. The only module that names
//! Pionex.
//!
//! REST at `https://api.pionex.com`, the account stream at `wss://ws.pionex.com/ws`.
//! Authentication is an API key and its secret: every private request carries the key, a
//! timestamp and an HMAC-SHA256 signature of the request (see [`signer`]). A key is made with
//! Enable reading and Enable trading; Enable transfer is never needed, never asked for, and
//! nothing in this module can move funds.
//!
//! Not offered: futures (Pionex marks that API as internal), trading bots, earn products,
//! transfers, and anything Pionex's spot API has no order type for (post-only, fill-or-kill, stop
//! orders, changing an order). `docs/pionex.md` lists what was verified and what was inferred.

#[cfg(test)]
mod account_tests;
mod api;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
#[cfg(test)]
mod leak_tests;
#[cfg(test)]
mod live_shapes_tests;
mod mapping;
mod memory;
#[cfg(test)]
mod network_tests;
mod orders;
#[cfg(test)]
mod orders_tests;
pub mod signer;
mod stream;
#[cfg(test)]
mod stream_tests;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::PionexConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_API_SECRET, ID};

/// The production API host.
pub(crate) const BASE_URL: &str = "https://api.pionex.com";
/// The production account stream.
pub(crate) const WS_URL: &str = "wss://ws.pionex.com/ws";

pub struct Pionex;

impl Broker for Pionex {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTCUSDT`, `BTC_USDT`, `BTC-USDT` and `btc/usdt` are one spot market. A perpetual
        // (`BTCUSDT.P`) is another market and is refused, never read as the spot one.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        PionexConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(source: &str, symbol: &str) -> ProductResolution {
        Pionex.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn pionex_charts_resolve_to_the_same_market() {
        for (symbol, expected) in [
            ("BTCUSDT", "BTC_USDT"),
            ("btc_usdt", "BTC_USDT"),
            ("BTC/USDT", "BTC_USDT"),
            ("ETH-BTC", "ETH_BTC"),
            ("ETHUSDC", "ETH_USDC"),
            ("8BALLUSDT", "8BALL_USDT"),
        ] {
            assert_eq!(
                resolve("pionex", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(resolve("PIONEX", "BTCUSDT"), resolve("pionex", "BTCUSDT"));
    }

    #[test]
    fn other_sources_perpetuals_and_odd_symbols_are_never_substituted() {
        assert_eq!(
            resolve("binance", "BTCUSDT"),
            ProductResolution::OtherSource { expected: "pionex" }
        );
        for bad in [
            "",
            "BTC",
            "USDT",
            "BTCUSDT.P",
            "BTC_USDT.P",
            "BTC_USDT_PERP",
            "BTCEUR",
            "BTC_EUR",
            "BTC USDT",
            "_USDT",
        ] {
            assert_eq!(
                resolve("pionex", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_is_real_money_with_two_secret_fields() {
        assert!(DESCRIPTOR.real_money && DESCRIPTOR.experimental);
        assert!(!DESCRIPTOR.positions && !DESCRIPTOR.read_only);
        assert_eq!(DESCRIPTOR.credential_fields.len(), 2);
        assert!(DESCRIPTOR.credential_fields.iter().all(|f| f.secret));
        assert_eq!(DESCRIPTOR.client_id.max_len, 64);
        assert!(!DESCRIPTOR.client_id.idempotent);
        assert_eq!(DESCRIPTOR.market_source, "pionex");
        assert_eq!(ID.as_str(), "pionex");
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::fake::PionexExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn pionex_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(PionexExchange::start()));
    }
}
