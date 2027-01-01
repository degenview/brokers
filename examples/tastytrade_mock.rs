//! A mock tastytrade to try an application against, with no account and no money: the same
//! stateful fake the tests use, constructed from the developer documentation.
//!
//!     cargo run --example tastytrade_mock --features testing,tastytrade
//!
//! It prints the REST and WebSocket addresses and the throwaway credentials to paste into the
//! application's tastytrade settings. It accepts only those; nothing it does touches tastytrade.
//! It lists AAPL besides its own `FAKE`, so that an AAPL chart can be traded from, and the
//! sandbox's scripted tickers: `TK` rests, `SWBI` fills at once, `NAT` is rejected. Every price is
//! 999.50 / 1000.50.

use degenview_brokers::tastytrade::fake::{CLIENT_SECRET, REFRESH_TOKEN, TastytradeExchange};

fn main() {
    let exchange = TastytradeExchange::start();
    exchange.announce_rest_changes();
    exchange.rest.with_state(|state| {
        state
            .listed
            .extend(["AAPL", "TK", "SWBI", "NAT"].map(str::to_owned));
    });
    println!("Mock tastytrade running. Leave this window open.\n");
    println!("REST:      {}", exchange.rest.url());
    println!("WebSocket: {}\n", exchange.stream.url);
    println!("Start the application with:");
    println!(
        "  DEGENVIEW_MOCK_BROKER_URL={} DEGENVIEW_MOCK_BROKER_WS_URL={} \\",
        exchange.rest.url(),
        exchange.stream.url
    );
    println!("  cargo run --release --features dev-mock-broker\n");
    println!("Client secret (a throwaway; the mock accepts only this one):\n  {CLIENT_SECRET}\n");
    println!("Refresh token (a throwaway):\n  {REFRESH_TOKEN}");
    std::thread::park();
}
