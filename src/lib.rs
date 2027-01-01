//! A venue-neutral trading model and broker adapters for DegenView.
//!
//! The crate has no user interface, no database and no async runtime. It talks to the application
//! through small traits ([`SecretStore`], [`model::pending::PendingJournal`], [`Waker`],
//! [`NoticeSink`] and [`Clock`]), so the application decides where secrets and records live.
//!
//! * [`model`] is pure: decimal types, order drafts, validation, capabilities.
//! * [`Broker`] / [`Connection`] are what an exchange implements; [`registry`] lists them.
//! * `coinbase` (feature `coinbase`) is the first adapter: Coinbase Advanced Trade, spot.
//! * `binance` (feature `binance`): Binance spot, over its REST and WebSocket APIs.
//! * `kraken` (feature `kraken`): Kraken spot, over its REST API and WebSocket v2.
//! * `okx` (feature `okx`): OKX spot, over its v5 REST API and private WebSocket.
//! * `alpaca` (feature `alpaca`): Alpaca US stocks and ETFs (live and paper), over its Trading API.
//! * `bitvavo` (feature `bitvavo`): Bitvavo spot (EUR and USDC markets), over its v2 REST API and
//!   account WebSocket.
//! * `robinhood` (feature `robinhood`): Robinhood crypto (US dollar markets), over its Crypto
//!   Trading API; its account is polled, as it has no stream.
//! * `bitpanda` (feature `bitpanda`): Bitpanda Fusion spot, over its REST API; its account is
//!   polled, as it has no stream.
//! * `bybit` (feature `bybit`): Bybit spot, over its v5 REST API and private WebSocket.
//! * `bingx` (feature `bingx`): BingX spot, over its REST API and user-data WebSocket, and BingX
//!   USDT-M perpetual futures, read only (margin, positions, orders, fills), real and demo.
//! * `bitget` (feature `bitget`): Bitget spot (Unified Trading Account), over its REST API and
//!   private WebSocket.
//! * `hyperliquid` (feature `hyperliquid`): Hyperliquid spot and perpetuals, signed with an API
//!   wallet's key, over its info and exchange endpoints and its WebSocket.
//!
//! Rules every adapter keeps: no credential is ever logged, formatted or returned in an error;
//! an order is never rounded silently; nothing here can move funds off the exchange.
//!
//! Venues with positions ([`Descriptor::positions`]) report them as the exchange gives them (see
//! [`model::position`]); a venue marked [`Descriptor::read_only`] is never sent anything.

pub mod adapter;
pub mod auth;
pub mod edit_session;
pub mod error;
pub mod http;
pub mod model;
pub mod net;
pub mod registry;
pub mod runtime;
pub mod scrub;
pub mod secret;
pub mod submit;
pub mod ws;

#[cfg(feature = "alpaca")]
pub mod alpaca;
#[cfg(feature = "binance")]
pub mod binance;
#[cfg(feature = "bingx")]
pub mod bingx;
#[cfg(feature = "bitget")]
pub mod bitget;
#[cfg(feature = "bitpanda")]
pub mod bitpanda;
#[cfg(feature = "bitvavo")]
pub mod bitvavo;
#[cfg(feature = "bybit")]
pub mod bybit;
#[cfg(feature = "coinbase")]
pub mod coinbase;
#[cfg(feature = "hyperliquid")]
pub mod hyperliquid;
#[cfg(feature = "kraken")]
pub mod kraken;
#[cfg(feature = "okx")]
pub mod okx;
#[cfg(feature = "robinhood")]
pub mod robinhood;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(any(feature = "coinbase", feature = "bitpanda", feature = "bingx"))]
mod time;

pub use adapter::{
    AccountModel, Broker, ClientIdRules, Clock, Connection, CredentialField, Descriptor, Env,
    FieldChoice, FieldKind, MarketRef, ProductResolution, Session, StreamHandle, StreamTiming,
    SystemClock,
};
pub use error::{BrokerError, ErrorKind, Result};
pub use model::capabilities::{Capabilities, MarginCaps, Tradability};
pub use model::position::{
    Closes, LeverageChange, MarginMode, MarginSummary, MarginTerms, MarketMargin, Position,
    PositionPreview, PositionSide,
};
pub use model::types::*;
pub use model::validate;
pub use net::{Direct, Network, Proxy, ProxyCredentials, ProxyProtocol, Route};
pub use runtime::{
    BrokerRuntime, BrokerSnapshot, LookedUp, NoticeSink, OrderBlock, Pending, PendingState,
    PendingView, RuntimeConfig, Status, Waker,
};
pub use rust_decimal::Decimal;
pub use secret::{Credentials, MemorySecretStore, SecretStore, SecretStoreError};

#[cfg(test)]
mod guard_tests {
    use std::fs;
    use std::path::Path;

    /// Every `.rs` file under `dir`, with its text. An adapter's own module (where its name
    /// belongs) is left out unless `with_adapters`.
    fn sources(dir: &Path, with_adapters: bool, out: &mut Vec<(String, String)>) {
        for entry in fs::read_dir(dir).expect("read the source tree") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                if !with_adapters
                    && path.file_name().is_some_and(|name| {
                        name == "coinbase"
                            || name == "binance"
                            || name == "kraken"
                            || name == "okx"
                            || name == "alpaca"
                            || name == "bitvavo"
                            || name == "robinhood"
                            || name == "bitpanda"
                            || name == "bybit"
                            || name == "bingx"
                            || name == "bitget"
                            || name == "hyperliquid"
                    })
                {
                    continue;
                }
                sources(&path, with_adapters, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let text = fs::read_to_string(&path).expect("read a source file");
                // Forward slashes on every platform, so the comparisons below hold on Windows too.
                out.push((path.display().to_string().replace('\\', "/"), text));
            }
        }
    }

    /// The model, the traits, the HTTP and WebSocket layers, the runtime and the test support know
    /// no exchange by name: adding one must not touch them. Only the crate root and the registry,
    /// which list the adapters, may.
    #[test]
    fn generic_modules_name_no_exchange() {
        let mut files = Vec::new();
        sources(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            false,
            &mut files,
        );
        assert!(files.len() > 10, "the guard must actually read the tree");
        for (path, text) in files {
            if path.ends_with("src/lib.rs") || path.ends_with("src/registry.rs") {
                continue;
            }
            let lower = text.to_lowercase();
            for name in [
                "coinbase",
                "binance",
                "kraken",
                "okx",
                "alpaca",
                "bitvavo",
                "robinhood",
                "bitpanda",
                "bybit",
                "bingx",
                "bitget",
                "hyperliquid",
            ] {
                assert!(
                    !lower.contains(name),
                    "{path} names `{name}`; broker-specific code belongs in that broker's module"
                );
            }
        }
    }

    /// crates.io refuses a crate with more than five keywords (it answered 400 when 0.5.0 was
    /// published), and refuses it at publish time, after the release is cut.
    #[test]
    fn the_manifest_has_at_most_five_keywords() {
        let manifest = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .expect("read the manifest");
        let line = manifest
            .lines()
            .find(|line| line.starts_with("keywords"))
            .expect("the manifest lists keywords");
        let count = line.matches('"').count() / 2;
        assert!((1..=5).contains(&count), "{count} keywords: {line}");
    }

    /// Every connection is made through [`crate::net::Network`], so a proxy setting reaches all of
    /// them. Only the network and HTTP layers may open a socket or build an HTTP agent; test
    /// support (the `testing` directory, fake exchanges, everything after `#[cfg(test)]`) may do
    /// what it likes.
    #[test]
    fn connections_are_only_opened_through_the_network_port() {
        const FORBIDDEN: [&str; 7] = [
            "Agent::new_with_config",
            "Agent::with_parts",
            "TcpStream::connect",
            "Agent::config_builder",
            "Agent::new_with_defaults",
            "ureq::get(",
            "ureq::post(",
        ];
        let mut files = Vec::new();
        sources(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            true,
            &mut files,
        );
        assert!(files.len() > 10, "the guard must actually read the tree");
        for (path, text) in files {
            let is_test_support = path.contains("/src/testing/")
                || path.ends_with("_tests.rs")
                || path.ends_with("/fake.rs");
            if is_test_support || path.ends_with("/net.rs") || path.ends_with("/http.rs") {
                continue;
            }
            let production = text.split("#[cfg(test)]").next().unwrap_or("");
            for call in FORBIDDEN {
                assert!(
                    !production.contains(call),
                    "{path} uses `{call}`; connections go through `net::Network` (or `http`)"
                );
            }
        }
    }
}
