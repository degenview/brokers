//! A mock Pionex to try an application against, with no account and no money: the same stateful
//! fake the tests use, built from Pionex's published documentation.
//!
//!     cargo run --example pionex_mock --features testing,pionex
//!
//! It prints the REST and WebSocket addresses and the throwaway key and secret to paste into the
//! application's Pionex settings. It accepts only that key; nothing it does touches Pionex.

use degenview_brokers::pionex::fake::{API_KEY, PionexExchange, SECRET_KEY};

fn main() {
    let exchange = PionexExchange::start();
    exchange.announce_rest_changes();
    println!("Mock Pionex running. Leave this window open.\n");
    println!("REST:      {}", exchange.rest.url());
    println!("WebSocket: {}\n", exchange.stream.url);
    println!("Start the application with:");
    println!(
        "  DEGENVIEW_MOCK_BROKER_URL={} DEGENVIEW_MOCK_BROKER_WS_URL={} \\",
        exchange.rest.url(),
        exchange.stream.url
    );
    println!("  cargo run --release --features dev-mock-broker\n");
    println!("API key:\n  {API_KEY}\n");
    println!("API secret (a throwaway; the mock accepts only this one):\n  {SECRET_KEY}");
    std::thread::park();
}
