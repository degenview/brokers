//! Bitvavo: spot trading in euro and USDC markets, over the v2 REST API and its account
//! WebSocket. The only module that names Bitvavo.
//!
//! REST at `https://api.bitvavo.com/v2`, the account stream at `wss://ws.bitvavo.com/v2/`.
//! Authentication is an API key and its secret: every private request carries the key, a
//! timestamp, a window and an HMAC-SHA256 signature of the request in headers (see [`signer`]).
//! A key is made with View and Trade digital assets; Withdraw is never needed, never asked for,
//! and nothing in this module can move funds.
//!
//! Not offered: staking, lending, withdrawals and deposits, and the order types Bitvavo has beyond
//! market, limit and stop-limit (its market-stops are shown and cancelled, not placed).
//! `docs/bitvavo.md` lists what was verified and what was inferred.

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
#[cfg(test)]
mod network_tests;
mod orders;
mod paging;
pub mod signer;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::BitvavoConnection;
pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_API_SECRET, ID};

/// Where Bitvavo lives. Paths carry the `/v2` themselves, since the signature covers it.
pub(crate) const BASE_URL: &str = "https://api.bitvavo.com";
/// The account stream.
pub(crate) const WS_URL: &str = "wss://ws.bitvavo.com/v2/";

pub struct Bitvavo;

impl Broker for Bitvavo {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        // `BTC-EUR` and `btc/eur` are one market. A name with no separator (`BTCEUR`) is not
        // read: where it splits into two assets is a guess, and a wrong guess trades another
        // market. A euro chart is never a USDC market.
        match mapping::symbol_of(&market.symbol) {
            Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
            None => ProductResolution::Unrecognised,
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        BitvavoConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_with(source: &str, symbol: &str) -> ProductResolution {
        Bitvavo.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn charts_resolve_to_the_same_market_whatever_the_spelling() {
        for (symbol, expected) in [
            ("BTC-EUR", "BTC-EUR"),
            ("btc-eur", "BTC-EUR"),
            ("BTC/EUR", "BTC-EUR"),
            ("ETH-USDC", "ETH-USDC"),
        ] {
            assert_eq!(
                resolve_with("bitvavo", symbol),
                ProductResolution::Market(ProductId::new(expected)),
                "{symbol}"
            );
        }
        assert_eq!(
            resolve_with("BITVAVO", "BTC-EUR"),
            resolve_with("bitvavo", "BTC-EUR")
        );
    }

    #[test]
    fn other_sources_and_other_spellings_are_never_substituted() {
        assert_eq!(
            resolve_with("binance", "BTC-EUR"),
            ProductResolution::OtherSource {
                expected: "bitvavo"
            }
        );
        for bad in ["", "BTCEUR", "BTC-", "BTC-EUR-X", "BTC EUR", "12"] {
            assert_eq!(
                resolve_with("bitvavo", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_is_real_money_unchecked_and_asks_for_two_secrets() {
        assert!(DESCRIPTOR.real_money && DESCRIPTOR.experimental);
        assert_eq!(DESCRIPTOR.id.as_str(), "bitvavo");
        assert_eq!(DESCRIPTOR.credential_fields.len(), 2);
        assert!(DESCRIPTOR.credential_fields.iter().all(|f| f.secret));
        assert_eq!(DESCRIPTOR.client_id.max_len, 36);
        assert!(!DESCRIPTOR.client_id.idempotent);
        assert_eq!(DESCRIPTOR.market_source, "bitvavo");
        assert!(DESCRIPTOR.permission_note.contains("Never tick Withdraw"));
        assert!(
            DESCRIPTOR
                .setup_steps
                .iter()
                .any(|step| step.contains("Do not tick Withdraw"))
        );
    }

    #[test]
    fn the_hosts_are_bitvavos_own() {
        assert_eq!(BASE_URL, "https://api.bitvavo.com");
        assert!(WS_URL.starts_with("wss://ws.bitvavo.com/"));
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::fake::BitvavoExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn bitvavo_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(BitvavoExchange::start()));
    }

    #[test]
    fn bitvavo_passes_the_suite_when_the_exchange_announces_its_own_changes() {
        run_all(|| Box::new(BitvavoExchange::start_pushing()));
    }
}
