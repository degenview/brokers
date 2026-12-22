//! The checklist for a Bybit **testnet** key: reads, then one post-only limit order that cannot
//! fill, placed, amended and cancelled. See `src/bybit/testnet.rs` for what each check proves.
//!
//!     DEGENVIEW_BYBIT_TESTNET_KEY=... DEGENVIEW_BYBIT_TESTNET_SECRET=... \
//!         cargo run --example bybit_testnet --features testing,bybit
//!
//! It talks to `api-testnet.bybit.com` and `stream-testnet.bybit.com` only: the hosts are fixed in
//! the code and no address can be given. A testnet key is made on testnet.bybit.com (its own
//! sign-up); a key of bybit.com does not work there and is refused by the first check.

use degenview_brokers::bybit::testnet::{
    KEY_VARIABLE, SECRET_VARIABLE, credentials_from_environment, run_checklist,
};

fn main() {
    let Some(credentials) = credentials_from_environment() else {
        eprintln!(
            "Set {KEY_VARIABLE} and {SECRET_VARIABLE} to a Bybit testnet key and its secret."
        );
        std::process::exit(2);
    };
    let mut failed = 0;
    for check in run_checklist(&credentials) {
        match check.result {
            Ok(text) => println!("ok      {}: {text}", check.name),
            Err(text) => {
                failed += 1;
                println!("FAILED  {}: {text}", check.name);
            }
        }
    }
    if failed > 0 {
        eprintln!("{failed} check(s) failed.");
        std::process::exit(1);
    }
}
