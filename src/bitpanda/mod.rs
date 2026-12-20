//! Bitpanda Fusion: spot trading over the Fusion API. The only module that names Bitpanda.
//!
//! REST at `https://api.fusion.bitpanda.com`, authenticated by one API key in an `x-api-key`
//! header. This is Fusion's own key: one made for the Bitpanda Public API is refused.
//!
//! Fusion differs from the other brokers in three ways, and each shapes a part of this module:
//!
//! * It keeps **no client order id** and has no idempotency key, so an order whose reply was lost
//!   is found by its own terms (see [`lookup`]).
//! * It has no account stream; the stream is a poll of the orders that changed (see [`stream`]).
//! * It has no preview and no way to change an open order: a preview is worked out from the order
//!   book and the account's fee tier, and an order can only be cancelled.
//!
//! `docs/bitpanda.md` lists what was verified and what was inferred.

#[cfg(test)]
mod adapter_tests;
mod api;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
#[cfg(test)]
mod leak_tests;
mod lookup;
mod mapping;
mod orders;
pub mod signer;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::BitpandaConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, ID};

/// Where the Fusion API lives.
pub(crate) const BASE_URL: &str = "https://api.fusion.bitpanda.com";

pub struct Bitpanda;

impl Broker for Bitpanda {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        match mapping::pair_of(&market.symbol) {
            Some(pair) => ProductResolution::Market(ProductId::new(pair)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        BitpandaConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_with(source: &str, symbol: &str) -> ProductResolution {
        Bitpanda.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn charts_resolve_to_the_pair_they_name() {
        for (symbol, expected) in [
            ("BTC-EUR", "BTC-EUR"),
            ("btc/eur", "BTC-EUR"),
            ("ETH-CHF", "ETH-CHF"),
        ] {
            assert_eq!(
                resolve_with("bitpanda", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
    }

    #[test]
    fn other_sources_and_unsplit_symbols_are_never_guessed() {
        assert_eq!(
            resolve_with("coinbase", "BTC-EUR"),
            ProductResolution::OtherSource {
                expected: "bitpanda"
            }
        );
        for bad in ["", "BTC", "BTCEUR", "BTC-", "-EUR", "BTC EUR", "BTC-EUR-X"] {
            assert_eq!(
                resolve_with("bitpanda", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_host_is_fusions_own() {
        assert_eq!(BASE_URL, "https://api.fusion.bitpanda.com");
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::fake::BitpandaExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn bitpanda_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(BitpandaExchange::start()));
    }
}
