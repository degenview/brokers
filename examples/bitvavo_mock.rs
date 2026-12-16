//! A mock Bitvavo to try an application against, with no account and no money: the same stateful
//! fake the tests use, built from Bitvavo's published specification.
//!
//!     cargo run --example bitvavo_mock --features testing,bitvavo
//!
//! It prints the REST and WebSocket addresses and the throwaway key and secret to paste into the
//! application's Bitvavo settings. It accepts only that key; nothing it does touches Bitvavo.

use degenview_brokers::bitvavo::fake::{API_KEY, API_SECRET, BitvavoExchange};

fn main() {
    let exchange = BitvavoExchange::start_pushing();
    println!("Mock Bitvavo running. Leave this window open.\n");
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
    println!("API secret (a throwaway; the mock accepts only this one):\n  {API_SECRET}");
    std::thread::park();
}
