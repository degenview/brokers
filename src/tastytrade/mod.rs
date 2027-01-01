//! tastytrade: US stocks and ETFs, over the tastytrade Open API (REST) and its account streamer.
//! The only module that names tastytrade.
//!
//! Two environments share this adapter and differ only in their hosts and their descriptor: the
//! live account (`https://api.tastyworks.com`, `wss://streamer.tastyworks.com`, real money) and
//! the sandbox (`https://api.cert.tastyworks.com`, simulated money, no prices). Sign-in is OAuth
//! 2.0 with the user's own application (see [`signer`]); a sign-in belongs to one environment.
//!
//! Orders are checked by tastytrade's dry run before they are offered for confirmation. Whole
//! shares; market, limit and stop-limit; day or good-till-cancelled; a sale only closes a
//! position; an edit changes the price only.
//!
//! Not offered: options, futures and crypto, short selling, fractional shares, extended hours and
//! complex orders. `docs/tastytrade.md` lists what was verified and what was inferred.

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
#[cfg(any(test, feature = "testing"))]
pub mod sandbox;
pub mod signer;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::TastytradeConnection;
pub use descriptor::{
    DESCRIPTOR, FIELD_ACCOUNT, FIELD_CLIENT_SECRET, FIELD_REFRESH_TOKEN, ID, SANDBOX_DESCRIPTOR,
    SANDBOX_ID,
};

/// Where one environment lives.
pub(crate) struct Environment {
    pub descriptor: &'static Descriptor,
    pub label: &'static str,
    pub base_url: &'static str,
    /// The account streamer.
    pub ws_url: &'static str,
    pub stream_name: &'static str,
    /// Whether `/market-data` answers here. The sandbox's does not.
    pub has_quotes: bool,
    /// Whether order requests name the version of the order API. The sandbox is reported not to
    /// take the header.
    pub versioned: bool,
}

pub(crate) static LIVE: Environment = Environment {
    descriptor: &DESCRIPTOR,
    label: "tastytrade",
    base_url: "https://api.tastyworks.com",
    ws_url: "wss://streamer.tastyworks.com",
    stream_name: "tastytrade-account-stream",
    has_quotes: true,
    versioned: true,
};

pub(crate) static SANDBOX: Environment = Environment {
    descriptor: &SANDBOX_DESCRIPTOR,
    label: "tastytrade Sandbox",
    base_url: "https://api.cert.tastyworks.com",
    ws_url: "wss://streamer.cert.tastyworks.com",
    stream_name: "tastytrade-sandbox-account-stream",
    has_quotes: false,
    versioned: false,
};

fn resolve(descriptor: &'static Descriptor, market: &MarketRef) -> ProductResolution {
    let expected = descriptor.market_source;
    if !market.source.eq_ignore_ascii_case(expected) {
        return ProductResolution::OtherSource { expected };
    }
    // dxFeed also carries futures, currencies, crypto and indices of other venues: only a plain
    // stock ticker is read, and whether it is a stock tastytrade lists is checked before any order.
    match mapping::symbol_of(&market.symbol) {
        Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
        None => ProductResolution::Unrecognised,
    }
}

/// The live account.
pub struct Tastytrade;

impl Broker for Tastytrade {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(&DESCRIPTOR, market)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        TastytradeConnection::open(&LIVE, credentials, env)
            .map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

/// The sandbox: the same adapter on tastytrade's simulation, with its own sign-in.
pub struct TastytradeSandbox;

impl Broker for TastytradeSandbox {
    fn descriptor(&self) -> &'static Descriptor {
        &SANDBOX_DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(&SANDBOX_DESCRIPTOR, market)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        TastytradeConnection::open(&SANDBOX, credentials, env)
            .map(|c| Box::new(c) as Box<dyn Connection>)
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
    fn stock_charts_resolve_and_other_markets_never_do() {
        for broker in [&Tastytrade as &dyn Broker, &TastytradeSandbox] {
            for (symbol, expected) in [("AAPL", "AAPL"), ("aapl", "AAPL"), ("BRK/B", "BRK/B")] {
                assert_eq!(
                    resolve_with(broker, "dxfeed", symbol),
                    ProductResolution::Market(ProductId::new(expected)),
                    "{symbol}"
                );
            }
            for bad in ["", "EUR/USD", "BTC/USD:CXDXF", "/ES:XCME", "HSI:HK"] {
                assert_eq!(
                    resolve_with(broker, "dxfeed", bad),
                    ProductResolution::Unrecognised,
                    "{bad:?}"
                );
            }
        }
        assert_eq!(
            resolve_with(&Tastytrade, "yahoo", "AAPL"),
            ProductResolution::OtherSource { expected: "dxfeed" }
        );
    }

    #[test]
    fn live_is_real_money_and_the_sandbox_is_not() {
        assert!(DESCRIPTOR.real_money && !SANDBOX_DESCRIPTOR.real_money);
        for descriptor in [&DESCRIPTOR, &SANDBOX_DESCRIPTOR] {
            assert!(descriptor.experimental);
            // The account number may be left blank.
            assert_eq!(
                descriptor.missing_fields(&Credentials::new()),
                [FIELD_CLIENT_SECRET, FIELD_REFRESH_TOKEN]
            );
        }
    }

    #[test]
    fn the_hosts_are_tastytrades_own() {
        assert_eq!(LIVE.base_url, "https://api.tastyworks.com");
        assert_eq!(SANDBOX.base_url, "https://api.cert.tastyworks.com");
        assert_eq!(LIVE.ws_url, "wss://streamer.tastyworks.com");
        assert_eq!(SANDBOX.ws_url, "wss://streamer.cert.tastyworks.com");
    }
}

#[cfg(test)]
mod conformance_tests {
    use super::fake::TastytradeExchange;
    use crate::testing::conformance::run_all;

    #[test]
    fn tastytrade_passes_the_shared_conformance_suite() {
        run_all(|| Box::new(TastytradeExchange::start()));
    }
}
