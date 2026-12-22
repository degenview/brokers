//! A mock BingX to try an application against, with no account and no money: the same stateful
//! fake the tests use, built from BingX's published spot API reference.
//!
//!     cargo run --example bingx_mock --features testing,bingx
//!
//! It prints the REST and WebSocket addresses and the throwaway key and secret to paste into the
//! application's BingX settings. It accepts only that key; nothing it does touches BingX.

use degenview_brokers::bingx::fake::{API_KEY, BingxExchange, SECRET_KEY};

fn main() {
    let exchange = BingxExchange::start();
    // Like BingX, push an order report for every order the REST calls create or cancel.
    exchange.announce_rest_changes();
    println!("Mock BingX running. Leave this window open.\n");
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
