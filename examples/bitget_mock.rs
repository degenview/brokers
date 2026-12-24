//! A mock Bitget to try an application against, with no account and no money: the same stateful
//! fake the tests use, built from Bitget's published v3 reference.
//!
//!     cargo run --example bitget_mock --features testing,bitget
//!
//! It prints the REST and WebSocket addresses and the throwaway credentials to paste into the
//! application's Bitget settings. It accepts only those; nothing it does touches Bitget.

use degenview_brokers::bitget::fake::{API_KEY, BitgetExchange, PASSPHRASE, SECRET_KEY};

fn main() {
    let exchange = BitgetExchange::start();
    // Like Bitget, push an order report for every order the REST calls create or cancel.
    exchange.announce_rest_changes();
    println!("Mock Bitget running. Leave this window open.\n");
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
    println!("Secret key (a throwaway):\n  {SECRET_KEY}\n");
    println!("Passphrase (a throwaway):\n  {PASSPHRASE}");
    std::thread::park();
}
