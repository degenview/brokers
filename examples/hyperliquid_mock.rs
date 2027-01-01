//! A mock Hyperliquid on this computer, to try an application against for as long as wanted, with no
//! account, no money and no network: the stateful fake the tests use, with prices that move and
//! balances that change.
//!
//!     cargo run --example hyperliquid_mock --features testing,hyperliquid
//!
//! # What it serves
//!
//! One process and **one address for every venue at once**: `hyperliquid` (spot), `hyperliquid-perp`
//! (perpetuals), and both of the test network, side by side, on the same play account. It takes the
//! signatures of either network, each with that network's own numbers for the markets.
//!
//! * Spot: UBTC/USDC (`@142`), HYPE/USDC (`@107`), PURR/USDC.
//! * Perpetuals: BTC (at most 40x) and ETH (25x), cross or isolated; SOL (10x), isolated only.
//! * 10,000 USDC of margin, and 10,000 USDC, 0.5 UBTC, 10 HYPE and 5,000 PURR on spot.
//!
//! # What the application needs
//!
//! DegenView has a single mock address for all of live trading, which is why this is one process:
//!
//! * a build with the `dev-mock-broker` feature: a release build without it does not contain the
//!   override at all, and one with it accepts a loopback address only;
//! * `DEGENVIEW_MOCK_BROKER_URL` and `DEGENVIEW_MOCK_BROKER_WS_URL`: the addresses printed below;
//! * `DEGENVIEW_NO_KEYCHAIN=1`, so that nothing is read from or saved to the system's secret store.
//!   **Every** broker the application connects goes to the mock address while it is set, so use a
//!   profile without saved brokers.
//!
//! The charts are not part of it: they show Hyperliquid's public prices if there is a network, and
//! those are not the mock's.
//!
//! # Controls
//!
//! Type a command here, or fetch it from the control address, which listens on this computer only,
//! with `/` for spaces: `price BTC 85000` or `http://127.0.0.1:<port>/price/BTC/85000`. A `/` in a
//! market's name is written `%2F`. `help` lists them. They act on the mock and nothing else.

use std::io::BufRead;
use std::sync::Arc;

use degenview_brokers::hyperliquid::fake::{ACCOUNT, API_WALLET_KEY, HyperliquidExchange};
use degenview_brokers::hyperliquid::play::HELP;
use degenview_brokers::testing::mock::{MockServer, Reply};

fn main() {
    let exchange = Arc::new(HyperliquidExchange::start_play());
    let control = {
        let exchange = Arc::clone(&exchange);
        MockServer::start(move |request| {
            let line = request.path().replace('/', " ").replace("%2F", "/");
            Reply::Respond {
                status: 200,
                headers: vec![(
                    "Content-Type".to_owned(),
                    "text/plain; charset=utf-8".to_owned(),
                )],
                body: format!("{}\n", exchange.command(&line)),
                delay: None,
            }
        })
    };
    println!("Mock Hyperliquid running. Leave this window open.\n");
    println!("DEGENVIEW_MOCK_BROKER_URL={}", exchange.rest.url());
    println!("DEGENVIEW_MOCK_BROKER_WS_URL={}", exchange.stream.url);
    println!("DEGENVIEW_NO_KEYCHAIN=1");
    println!("Control: {}\n", control.url);
    println!("The same for every Hyperliquid venue:");
    println!("  Account address: {ACCOUNT}");
    println!("  API wallet private key: {API_WALLET_KEY}");
    println!("  (published by the official SDK's tests; worth nothing anywhere)\n");
    println!("{HELP}\n");
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        println!("{}\n", exchange.command(&line));
    }
    // Started without a terminal: the control address is all there is.
    loop {
        std::thread::park();
    }
}
