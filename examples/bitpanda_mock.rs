//! A mock Bitpanda Fusion to try an application against, with no account and no money: the same
//! stateful fake the tests use, built from Fusion's published specification.
//!
//!     cargo run --example bitpanda_mock --features testing,bitpanda
//!
//! It prints the address and the throwaway key to paste into the application's Bitpanda settings.
//! It accepts only that key; nothing it does touches Bitpanda.

use degenview_brokers::bitpanda::fake::{API_KEY, FakeFusion};

fn main() {
    let exchange = FakeFusion::start();
    println!("Mock Bitpanda Fusion running. Leave this window open.\n");
    println!("REST: {}\n", exchange.url());
    println!("Start the application with:");
    println!("  DEGENVIEW_MOCK_BROKER_URL={} \\", exchange.url());
    println!("  cargo run --release --features dev-mock-broker\n");
    println!("API key (a throwaway; the mock accepts only this one):\n  {API_KEY}");
    std::thread::park();
}
