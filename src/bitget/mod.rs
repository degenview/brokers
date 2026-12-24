//! Bitget spot. The only module that names Bitget.
//!
//! Base `https://api.bitget.com`, the Unified Trading Account (v3) API; the account stream is the
//! private WebSocket at `wss://ws.bitget.com/v3/ws/private` (see `stream.rs`). Spot only: no
//! margin, no futures, no transfers, deposits or withdrawals. A Classic account is refused when
//! connecting. Authentication is an API key, its secret and the passphrase chosen with the key:
//! every private request is signed with an HMAC-SHA256 (see [`signer`]).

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

#[cfg(test)]
mod account_tests;
#[cfg(test)]
mod leak_tests;
#[cfg(test)]
mod orders_tests;
#[cfg(test)]
mod stream_tests;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::BitgetConnection;
pub use descriptor::{
    DEMO_DESCRIPTOR, DEMO_ID, DESCRIPTOR, FIELD_API_KEY, FIELD_PASSPHRASE, FIELD_SECRET_KEY, ID,
};

/// The production API host.
pub(crate) const BASE_URL: &str = "https://api.bitget.com";

/// Where one of the two accounts lives. Demo trading has the same host and paths as the real
/// thing; a header on every request and another stream address make the difference.
pub(crate) struct Environment {
    pub descriptor: &'static Descriptor,
    /// What the account is called.
    pub label: &'static str,
    pub ws_url: &'static str,
    /// Whether this is demo trading, with simulated money.
    pub demo: bool,
}

pub(crate) static LIVE: Environment = Environment {
    descriptor: &DESCRIPTOR,
    label: "Unified account",
    ws_url: "wss://ws.bitget.com/v3/ws/private",
    demo: false,
};

pub(crate) static DEMO: Environment = Environment {
    descriptor: &DEMO_DESCRIPTOR,
    label: "Demo account",
    ws_url: "wss://wspap.bitget.com/v3/ws/private",
    demo: true,
};

pub struct Bitget;

/// Demo trading: the same adapter on Bitget's simulation, with its own keys.
pub struct BitgetDemo;

impl Broker for Bitget {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve_spot(market)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        Ok(Box::new(BitgetConnection::open(&LIVE, credentials, env)?))
    }
}

impl Broker for BitgetDemo {
    fn descriptor(&self) -> &'static Descriptor {
        &DEMO_DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve_spot(market)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        Ok(Box::new(BitgetConnection::open(&DEMO, credentials, env)?))
    }
}

fn resolve_spot(market: &MarketRef) -> ProductResolution {
    let expected = DESCRIPTOR.market_source;
    if !market.source.eq_ignore_ascii_case(expected) {
        return ProductResolution::OtherSource { expected };
    }
    // Bitget writes a spot market as `BTCUSDT`. A perpetual (`BTCUSDT.P`) is not a spot market
    // and is not read as one.
    match mapping::symbol_of(&market.symbol) {
        Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
        None => ProductResolution::Unrecognised,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(source: &str, symbol: &str) -> ProductResolution {
        Bitget.resolve_market(&MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        })
    }

    #[test]
    fn the_adapter_passes_the_conformance_suite() {
        use crate::testing::conformance::run_all;
        run_all(|| Box::new(fake::BitgetExchange::start()));
    }

    #[test]
    fn demo_trading_is_not_real_money_and_streams_from_its_own_host() {
        assert!(DESCRIPTOR.real_money && !DEMO_DESCRIPTOR.real_money);
        assert_ne!(DESCRIPTOR.id, DEMO_DESCRIPTOR.id);
        assert!(LIVE.ws_url.starts_with("wss://ws.bitget.com/"));
        assert!(DEMO.ws_url.starts_with("wss://wspap.bitget.com/"));
    }

    #[test]
    fn only_bitget_spot_markets_resolve() {
        let market = ProductResolution::Market(ProductId::new("BTCUSDT"));
        for symbol in ["BTCUSDT", "btcusdt", "BTC-USDT", "btc/usdt"] {
            assert_eq!(resolve("bitget", symbol), market, "{symbol}");
        }
        assert_eq!(
            resolve("binance", "BTCUSDT"),
            ProductResolution::OtherSource { expected: "bitget" }
        );
        // The shortest market Bitget lists.
        assert_ne!(resolve("bitget", "BTCU"), ProductResolution::Unrecognised);
        for symbol in ["BTC", "BTCUSDT.P", "", "BTC USDT"] {
            assert_eq!(
                resolve("bitget", symbol),
                ProductResolution::Unrecognised,
                "{symbol}"
            );
        }
    }
}
