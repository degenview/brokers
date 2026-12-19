//! Robinhood: spot crypto trading in US dollars, over the Robinhood Crypto Trading API. The only
//! module that names Robinhood.
//!
//! REST at `https://trading.robinhood.com`. Every request is signed with the Ed25519 key the user
//! made (see [`signer`]). The API covers crypto only: stocks and options have no public API.
//!
//! It has two versions. Version 2 charges fee tiers and is open to "customers in eligible
//! jurisdictions"; version 1 prices a spread into the quote instead. An account that reports a fee
//! tier uses version 2 for what differs between them (markets, prices, estimates, placing and
//! cancelling), any other account version 1; reads are always version 2, which the documentation
//! says every account has (see [`api::Tier`]).
//!
//! Robinhood has no account stream, no order preview and no way to change an open order. The
//! stream is a poll of the orders that changed (see [`stream`]), a preview is worked out from
//! Robinhood's estimated price and labelled an estimate, and an order can only be cancelled.
//! `docs/robinhood.md` lists what was verified and what was inferred.

#[cfg(test)]
mod adapter_tests;
mod api;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
#[cfg(test)]
mod leak_tests;
mod mapping;
mod orders;
mod prices;
pub mod signer;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::RobinhoodConnection;
pub use descriptor::{
    DESCRIPTOR, FIELD_API_KEY, FIELD_ORDERS, FIELD_PRIVATE_KEY, ID, ORDERS_WITHOUT_FEE_TIERS,
};

/// Where Robinhood's trading API lives.
pub(crate) const BASE_URL: &str = "https://trading.robinhood.com";

pub struct Robinhood;

impl Broker for Robinhood {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTC-USD`, `btc/usd` and the bare `BTCUSD` of Robinhood's own app are one market: every
        // market here is in US dollars, so the split is not a guess.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        RobinhoodConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_with(source: &str, symbol: &str) -> ProductResolution {
        Robinhood.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn charts_resolve_to_the_same_market_whatever_the_spelling() {
        for (symbol, expected) in [
            ("BTC-USD", "BTC-USD"),
            ("btc-usd", "BTC-USD"),
            ("BTC/USD", "BTC-USD"),
            ("BTCUSD", "BTC-USD"),
            ("dogeusd", "DOGE-USD"),
        ] {
            assert_eq!(
                resolve_with("robinhood", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(
            resolve_with("ROBINHOOD", "BTC-USD"),
            resolve_with("robinhood", "BTC-USD")
        );
    }

    #[test]
    fn other_sources_and_other_quotes_are_never_substituted() {
        assert_eq!(
            resolve_with("coinbase", "BTC-USD"),
            ProductResolution::OtherSource {
                expected: "robinhood"
            }
        );
        for bad in [
            "", "USD", "BTC", "BTC-", "-USD", "BTC-EUR", "BTC-USDT", "BTCUSDT", "BTC USD",
        ] {
            assert_eq!(
                resolve_with("robinhood", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_is_real_money_unchecked_and_asks_for_two_secrets() {
        assert!(DESCRIPTOR.real_money && DESCRIPTOR.experimental);
        assert_eq!(DESCRIPTOR.id.as_str(), "robinhood");
        let secrets: Vec<_> = DESCRIPTOR
            .credential_fields
            .iter()
            .filter(|f| f.secret)
            .map(|f| f.key)
            .collect();
        assert_eq!(secrets, ["api_key", "private_key"]);
        // Which order action the key has is chosen, with a default, so it is never missing.
        assert_eq!(DESCRIPTOR.credential_fields.len(), 3);
        assert_eq!(DESCRIPTOR.client_id.max_len, 36);
        assert!(!DESCRIPTOR.client_id.idempotent);
        assert_eq!(DESCRIPTOR.market_source, "robinhood");
    }

    #[test]
    fn the_host_is_robinhoods_own() {
        assert_eq!(BASE_URL, "https://trading.robinhood.com");
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::fake::RobinhoodExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn robinhood_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(RobinhoodExchange::start()));
    }

    #[test]
    fn robinhood_passes_the_suite_without_fee_tiers() {
        run_all(|| Box::new(RobinhoodExchange::start_without_fee_tiers()));
    }
}
