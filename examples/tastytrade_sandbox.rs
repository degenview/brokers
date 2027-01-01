//! The checklist for a tastytrade **sandbox** sign-in: reads, then orders in the sandbox's scripted
//! tickers. See `src/tastytrade/sandbox.rs` for what each check proves.
//!
//!     DEGENVIEW_TASTYTRADE_SANDBOX_SECRET=... DEGENVIEW_TASTYTRADE_SANDBOX_TOKEN=... \
//!         cargo run --example tastytrade_sandbox --features testing,tastytrade
//!
//! It talks to `api.cert.tastyworks.com` and `streamer.cert.tastyworks.com` only: the hosts are
//! fixed in the code and no address can be given. A sandbox user is made at developer.tastytrade.com;
//! a real login's credentials do not work there and are refused by the first check.

use degenview_brokers::tastytrade::sandbox::{
    SECRET_VARIABLE, TOKEN_VARIABLE, credentials_from_environment, run_checklist,
};

fn main() {
    let Some(credentials) = credentials_from_environment() else {
        eprintln!(
            "Set {SECRET_VARIABLE} and {TOKEN_VARIABLE} to a sandbox client secret and refresh token."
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
        std::process::exit(1);
    }
}
