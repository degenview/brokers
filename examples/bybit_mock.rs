//! A mock Bybit to try an application against, with no account and no money: the same stateful
//! fake the tests use, built from Bybit's published v5 specification.
//!
//!     cargo run --example bybit_mock --features testing,bybit
//!
//! It prints the REST and WebSocket addresses and the throwaway key and secret to paste into the
//! application's Bybit settings. It accepts only that key; nothing it does touches Bybit.

use degenview_brokers::bybit::fake::{API_KEY, BybitExchange, SECRET_KEY};

fn main() {
    let exchange = BybitExchange::start();
    // Like Bybit, push an order message for every order the REST calls create, amend or cancel.
    exchange.announce_rest_changes();
    println!("Mock Bybit running. Leave this window open.\n");
    println!("REST:      {}", exchange.rest.url());
    println!("WebSocket: {}\n", exchange.stream.url);
    println!("Start the application with:");
    println!(
        "  DEGENVIEW_MOCK_BROKER_URL={} DEGENVIEW_MOCK_BROKER_WS_URL={} \\",
        exchange.rest.url(),
        exchange.stream.url
    );
    println!("  cargo run --release --features dev-mock-broker\n");
    println!("API key (a throwaway; the mock accepts only this one):\n  {API_KEY}\n");
    println!("Secret key (a throwaway):\n  {SECRET_KEY}");
    std::thread::park();
}
