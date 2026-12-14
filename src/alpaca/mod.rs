//! Alpaca: US stocks and ETFs, over the Trading API (REST) and its `trade_updates` stream. The
//! only module that names Alpaca.
//!
//! Two environments share this adapter and differ only in their hosts and their descriptor: the
//! live account (`https://api.alpaca.markets`, `wss://api.alpaca.markets/stream`, real money) and
//! the paper account (`https://paper-api.alpaca.markets`, simulated money). A key belongs to one
//! of them and is refused by the other. Prices for the order ticket come from the market-data
//! API (`https://data.alpaca.markets`, the free IEX feed). Authentication is two headers carrying
//! the key ID and its secret (see [`signer`]).
//!
//! Not offered: crypto and options (Alpaca's other asset classes), short selling, extended-hours
//! trading, brackets and trailing stops. `docs/alpaca.md` lists what was verified and what was
//! inferred.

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
pub mod signer;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::AlpacaConnection;
pub use descriptor::{DESCRIPTOR, FIELD_KEY_ID, FIELD_SECRET_KEY, ID, PAPER_DESCRIPTOR, PAPER_ID};

/// Where one environment lives.
pub(crate) struct Environment {
    pub descriptor: &'static Descriptor,
    pub label: &'static str,
    /// The trading API.
    pub base_url: &'static str,
    /// The account stream.
    pub ws_url: &'static str,
    /// Whether orders here move real money.
    pub live: bool,
}

/// The market-data API both environments read prices from.
pub(crate) const DATA_URL: &str = "https://data.alpaca.markets";

pub(crate) static LIVE: Environment = Environment {
    descriptor: &DESCRIPTOR,
    label: "Alpaca",
    base_url: "https://api.alpaca.markets",
    ws_url: "wss://api.alpaca.markets/stream",
    live: true,
};

pub(crate) static PAPER: Environment = Environment {
    descriptor: &PAPER_DESCRIPTOR,
    label: "Alpaca Paper",
    base_url: "https://paper-api.alpaca.markets",
    ws_url: "wss://paper-api.alpaca.markets/stream",
    live: false,
};

fn resolve(descriptor: &'static Descriptor, market: &MarketRef) -> ProductResolution {
    let expected = descriptor.market_source;
    if !market.source.eq_ignore_ascii_case(expected) {
        return ProductResolution::OtherSource { expected };
    }
    // `aapl` and `AAPL` are one market. A crypto pair (`BTC/USD`), another spelling of a share
    // class (`BRK-B`) or anything else that is not a plain ticker is not read: it may be another
    // asset, and a wrong guess trades it.
    match mapping::symbol_of(&market.symbol) {
        Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
        None => ProductResolution::Unrecognised,
    }
}

/// The live account.
pub struct Alpaca;

impl Broker for Alpaca {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(&DESCRIPTOR, market)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        AlpacaConnection::open(&LIVE, credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

/// The paper-trading account: the same adapter on Alpaca's simulation, with its own keys.
pub struct AlpacaPaper;

impl Broker for AlpacaPaper {
    fn descriptor(&self) -> &'static Descriptor {
        &PAPER_DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(&PAPER_DESCRIPTOR, market)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        AlpacaConnection::open(&PAPER, credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_with(broker: &dyn Broker, source: &str, symbol: &str) -> ProductResolution {
        broker.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn stock_charts_resolve_to_the_same_ticker_whatever_the_case() {
        for broker in [&Alpaca as &dyn Broker, &AlpacaPaper] {
            for (symbol, expected) in [("AAPL", "AAPL"), ("aapl", "AAPL"), ("BRK.B", "BRK.B")] {
                assert_eq!(
                    resolve_with(broker, "alpaca", symbol),
                    ProductResolution::Market(ProductId::new(expected)),
                    "{symbol}"
                );
            }
            assert_eq!(
                resolve_with(broker, "ALPACA", "MSFT"),
                resolve_with(broker, "alpaca", "MSFT")
            );
        }
    }

    #[test]
    fn other_sources_and_other_spellings_are_never_substituted() {
        assert_eq!(
            resolve_with(&Alpaca, "yahoo", "AAPL"),
            ProductResolution::OtherSource { expected: "alpaca" }
        );
        for bad in ["", "BTC/USD", "BRK-B", "A B", "12", "AAPL240621C00200000X"] {
            assert_eq!(
                resolve_with(&Alpaca, "alpaca", bad),
                ProductResolution::Unrecognised,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn live_is_real_money_and_paper_is_not_and_both_say_they_are_unchecked() {
        assert!(DESCRIPTOR.real_money && !PAPER_DESCRIPTOR.real_money);
        assert!(DESCRIPTOR.experimental && PAPER_DESCRIPTOR.experimental);
        assert_ne!(DESCRIPTOR.id, PAPER_DESCRIPTOR.id);
        for descriptor in [&DESCRIPTOR, &PAPER_DESCRIPTOR] {
            assert_eq!(descriptor.credential_fields.len(), 2);
            assert!(descriptor.credential_fields.iter().all(|f| f.secret));
            assert_eq!(descriptor.client_id.max_len, 36);
            assert!(!descriptor.client_id.idempotent);
            assert_eq!(descriptor.market_source, "alpaca");
        }
        assert!(
            DESCRIPTOR
                .permission_note
                .contains("none can be restricted")
        );
    }

    #[test]
    fn the_hosts_are_alpacas_own() {
        assert_eq!(LIVE.base_url, "https://api.alpaca.markets");
        assert_eq!(PAPER.base_url, "https://paper-api.alpaca.markets");
        assert!(LIVE.ws_url.starts_with("wss://api.alpaca.markets/"));
        assert!(PAPER.ws_url.starts_with("wss://paper-api.alpaca.markets/"));
        assert_eq!(DATA_URL, "https://data.alpaca.markets");
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::fake::AlpacaExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn alpaca_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(AlpacaExchange::start(false)));
    }

    #[test]
    fn alpaca_paper_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(AlpacaExchange::start(true)));
    }
}
