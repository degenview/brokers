//! OKX spot. The only module that names OKX.
//!
//! Base `https://www.okx.com` (REST, under `/api/v5`); the account stream is the private
//! WebSocket at `wss://ws.okx.com/ws/v5/private`. This is OKX's spot market for accounts
//! registered on okx.com: not margin, futures, swaps or options, and not the US (`us.okx.com`) or
//! EEA (`eea.okx.com`) services, whose keys work only on their own hosts. Authentication is an API
//! key, its secret key and the passphrase chosen with it: every private request carries all
//! three and a signature, an HMAC-SHA256 of the request, in headers (see [`signer`]).
//! `docs/okx.md` lists what was verified and what was inferred.

#[cfg(test)]
mod adapter_tests;
mod amends;
mod api;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
#[cfg(test)]
mod leak_tests;
mod mapping;
#[cfg(test)]
mod network_tests;
mod orders;
pub mod signer;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::OkxConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_PASSPHRASE, FIELD_SECRET_KEY, ID};

/// The production API host (accounts registered on okx.com).
pub(crate) const BASE_URL: &str = "https://www.okx.com";

pub struct Okx;

impl Broker for Okx {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTC-USDT` and `btc/usdt` are one market. A symbol without a separator (`BTCUSDT`) is
        // not read: where it splits into two assets is a guess, and a wrong guess trades another
        // market.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        OkxConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(source: &str, symbol: &str) -> ProductResolution {
        Okx.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn okx_charts_resolve_to_the_same_market_whatever_the_spelling() {
        for (symbol, expected) in [
            ("BTC-USDT", "BTC-USDT"),
            ("btc-usdt", "BTC-USDT"),
            ("ETH/BTC", "ETH-BTC"),
            ("1INCH-USDC", "1INCH-USDC"),
        ] {
            assert_eq!(
                resolve("okx", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(resolve("OKX", "BTC-USDT"), resolve("okx", "BTC-USDT"));
    }

    #[test]
    fn other_sources_and_odd_symbols_are_never_substituted() {
        assert_eq!(
            resolve("binance", "BTCUSDT"),
            ProductResolution::OtherSource { expected: "okx" }
        );
        for bad in [
            "",
            "BTC",
            "BTCUSDT",
            "BTC USDT",
            "BTC_USDT",
            "BTC-USDT-SWAP",
            "BTC-USDT.P",
        ] {
            assert_eq!(
                resolve("okx", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_is_real_money_with_three_secret_fields() {
        assert!(DESCRIPTOR.real_money);
        // Until a read-only key has been run against it (docs/okx.md, "What could not be tested live").
        assert!(DESCRIPTOR.experimental);
        assert_eq!(DESCRIPTOR.credential_fields.len(), 3);
        assert!(DESCRIPTOR.credential_fields.iter().all(|f| f.secret));
        assert_eq!(DESCRIPTOR.client_id.max_len, 36);
        assert!(!DESCRIPTOR.client_id.idempotent);
        assert_eq!(DESCRIPTOR.market_source, "okx");
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::fake::OkxExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn okx_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(OkxExchange::start()));
    }

    /// The same, with the exchange pushing every order as it is created and cancelled.
    #[test]
    fn okx_passes_the_suite_when_the_stream_announces_creations() {
        run_all(|| Box::new(OkxExchange::start_pushing()));
    }
}
