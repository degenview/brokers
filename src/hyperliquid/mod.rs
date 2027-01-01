//! Hyperliquid. The only module that names Hyperliquid.
//!
//! Four venues on `https://api.hyperliquid.xyz` (or the test network's host) and its WebSocket:
//!
//! * [`Hyperliquid`]: the spot markets, traded with an API wallet.
//! * [`HyperliquidTestnet`]: the same on the test network, with no real money.
//! * [`HyperliquidPerp`]: the perpetuals, those of the builders' exchanges included.
//! * [`HyperliquidPerpTestnet`]: Hyperliquid's own perpetuals on the test network.
//!
//! Hyperliquid is an exchange on its own blockchain. An account is an address, everything about it
//! is public, and there are no API keys: an action is signed with a private key (see `wallet.rs`).
//! The key used here is an **API wallet's**, which the account approves and which can trade but not
//! withdraw. The wallet's own key is refused. Nothing here transfers, withdraws or approves
//! anything: the only actions this module can make are `order`, `cancel` and `updateLeverage` (see
//! `action.rs`).

mod account;
pub(crate) mod action;
mod api;
mod approval;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
mod ledger;
mod mapping;
mod orders;
mod perp;
#[cfg(any(test, feature = "testing"))]
pub mod play;
mod stream;
pub(crate) mod wallet;
mod wire;

#[cfg(test)]
mod account_tests;
#[cfg(test)]
mod leak_tests;
#[cfg(test)]
mod live_shapes_tests;
#[cfg(test)]
mod orders_tests;
#[cfg(test)]
mod perp_tests;
#[cfg(test)]
mod perp_trading_tests;
#[cfg(test)]
mod stream_tests;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;
use wallet::{Address, Chain};

pub use connection::SpotConnection;
pub use descriptor::{
    DESCRIPTOR, FIELD_ACCOUNT, FIELD_API_WALLET_KEY, ID, PERP_DESCRIPTOR, PERP_ID,
    PERP_TESTNET_DESCRIPTOR, PERP_TESTNET_ID, TESTNET_DESCRIPTOR, TESTNET_ID,
};
pub use perp::PerpConnection;

/// Where a venue lives and what its actions are signed for.
pub(crate) struct Environment {
    pub descriptor: &'static Descriptor,
    pub base_url: &'static str,
    pub ws_url: &'static str,
    pub chain: Chain,
    /// Whether the perpetuals of builders' exchanges are covered.
    pub builders: bool,
}

pub(crate) static MAINNET: Environment = Environment {
    descriptor: &DESCRIPTOR,
    base_url: "https://api.hyperliquid.xyz",
    ws_url: "wss://api.hyperliquid.xyz/ws",
    chain: Chain::Mainnet,
    builders: true,
};

pub(crate) static TESTNET: Environment = Environment {
    descriptor: &TESTNET_DESCRIPTOR,
    base_url: "https://api.hyperliquid-testnet.xyz",
    ws_url: "wss://api.hyperliquid-testnet.xyz/ws",
    chain: Chain::Testnet,
    // The test network has dozens of them, and its lists of them take longer than a request may.
    builders: false,
};

pub(crate) static PERPS: Environment = Environment {
    descriptor: &PERP_DESCRIPTOR,
    ..MAINNET
};

pub(crate) static TESTNET_PERPS: Environment = Environment {
    descriptor: &PERP_TESTNET_DESCRIPTOR,
    ..TESTNET
};

/// What an account is called on screen: the ends of its address, which tell two of them apart.
fn account_label(address: &Address, sub_account: bool) -> String {
    if sub_account {
        format!("Sub-account {}", address.short())
    } else {
        address.short()
    }
}

/// The spot markets.
pub struct Hyperliquid;

/// The spot markets of the test network.
pub struct HyperliquidTestnet;

/// The perpetuals, Hyperliquid's own and the builders'.
pub struct HyperliquidPerp;

/// The perpetuals of the test network.
pub struct HyperliquidPerpTestnet;

/// Resolves a chart of Hyperliquid's to the market `read` finds in its symbol, if any.
fn resolve(market: &MarketRef, read: impl Fn(&str) -> Option<&str>) -> ProductResolution {
    let expected = DESCRIPTOR.market_source;
    if !market.source.eq_ignore_ascii_case(expected) {
        return ProductResolution::OtherSource { expected };
    }
    match read(&market.symbol) {
        Some(symbol) => ProductResolution::Market(ProductId::new(symbol)),
        None => ProductResolution::Unrecognised,
    }
}

impl Broker for Hyperliquid {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(market, mapping::spot_symbol)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        Ok(Box::new(SpotConnection::open(&MAINNET, credentials, env)?))
    }
}

impl Broker for HyperliquidTestnet {
    fn descriptor(&self) -> &'static Descriptor {
        &TESTNET_DESCRIPTOR
    }

    /// A chart shows the real network. The test network has numbers of its own (`@107` is another
    /// pair there), so only a pair with a name is the same market.
    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(market, |symbol| {
            mapping::spot_symbol(symbol).filter(|symbol| !symbol.starts_with('@'))
        })
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        Ok(Box::new(SpotConnection::open(&TESTNET, credentials, env)?))
    }
}

impl Broker for HyperliquidPerp {
    fn descriptor(&self) -> &'static Descriptor {
        &PERP_DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(market, mapping::perp_symbol)
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        Ok(Box::new(PerpConnection::open(&PERPS, credentials, env)?))
    }
}

impl Broker for HyperliquidPerpTestnet {
    fn descriptor(&self) -> &'static Descriptor {
        &PERP_TESTNET_DESCRIPTOR
    }

    /// A perpetual has the same name on both networks, and is looked up by it. Builders' markets are
    /// not covered.
    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        resolve(market, |symbol| {
            mapping::perp_symbol(symbol).filter(|symbol| mapping::dex_of(symbol).is_empty())
        })
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        Ok(Box::new(PerpConnection::open(
            &TESTNET_PERPS,
            credentials,
            env,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn market(source: &str, symbol: &str) -> MarketRef {
        MarketRef {
            source: source.to_owned(),
            symbol: symbol.to_owned(),
        }
    }

    fn found(symbol: &str) -> ProductResolution {
        ProductResolution::Market(ProductId::new(symbol))
    }

    #[test]
    fn the_adapter_passes_the_conformance_suite() {
        use crate::testing::conformance::run_all;
        run_all(|| Box::new(fake::HyperliquidExchange::start()));
    }

    #[test]
    fn spot_and_perpetual_charts_go_to_their_own_venue_and_never_to_the_other() {
        for symbol in ["PURR/USDC", "@107", "@0"] {
            let chart = market("hyperliquid", symbol);
            assert_eq!(Hyperliquid.resolve_market(&chart), found(symbol));
            assert_eq!(
                HyperliquidPerp.resolve_market(&chart),
                ProductResolution::Unrecognised,
                "{symbol}"
            );
        }
        for symbol in ["BTC", "kPEPE", "xyz:TSLA"] {
            let chart = market("Hyperliquid", symbol);
            assert_eq!(HyperliquidPerp.resolve_market(&chart), found(symbol));
            assert_eq!(
                Hyperliquid.resolve_market(&chart),
                ProductResolution::Unrecognised,
                "{symbol}"
            );
        }
        for symbol in [
            "",
            "@",
            "@1x",
            "@01",
            "/USDC",
            "PURR/",
            "A/B/C",
            "PURR USDC",
            "#10",
        ] {
            for broker in [&Hyperliquid as &dyn Broker, &HyperliquidPerp] {
                assert_eq!(
                    broker.resolve_market(&market("hyperliquid", symbol)),
                    ProductResolution::Unrecognised,
                    "{symbol}"
                );
            }
        }
        assert_eq!(
            Hyperliquid.resolve_market(&market("binance", "PURR/USDC")),
            ProductResolution::OtherSource {
                expected: "hyperliquid"
            }
        );
    }

    /// `@107` is HYPE on the real network and something else on the test network.
    #[test]
    fn a_numbered_pair_is_not_looked_for_on_the_test_network() {
        assert_eq!(
            HyperliquidTestnet.resolve_market(&market("hyperliquid", "@107")),
            ProductResolution::Unrecognised
        );
        assert_eq!(
            HyperliquidTestnet.resolve_market(&market("hyperliquid", "PURR/USDC")),
            found("PURR/USDC")
        );
    }

    #[test]
    fn the_test_network_is_not_real_money_and_shares_nothing_with_the_real_one() {
        assert!(DESCRIPTOR.real_money && !TESTNET_DESCRIPTOR.real_money);
        assert_ne!(MAINNET.chain, TESTNET.chain);
        for (real, test) in [
            (MAINNET.base_url, TESTNET.base_url),
            (MAINNET.ws_url, TESTNET.ws_url),
        ] {
            assert!(real.contains("//api.hyperliquid.xyz"));
            assert!(test.contains("//api.hyperliquid-testnet.xyz"));
        }
    }

    #[test]
    fn every_venue_trades_with_an_api_wallet_and_two_hold_positions() {
        let venues = [
            (&DESCRIPTOR, false),
            (&TESTNET_DESCRIPTOR, false),
            (&PERP_DESCRIPTOR, true),
            (&PERP_TESTNET_DESCRIPTOR, true),
        ];
        for (venue, positions) in venues {
            assert!(!venue.read_only && venue.experimental, "{}", venue.id);
            assert_eq!(venue.positions, positions, "{}", venue.id);
            let secrets: Vec<_> = venue
                .credential_fields
                .iter()
                .filter(|f| f.secret)
                .collect();
            assert_eq!(secrets.len(), 1, "{}", venue.id);
        }
    }
}
