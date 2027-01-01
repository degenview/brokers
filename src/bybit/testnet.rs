//! A checklist to run against **Bybit's testnet** with a testnet key of your own.
//!
//! Everything private in this adapter was built from Bybit's documentation and checked only against
//! a fake exchange; nothing was ever run with a key (see `docs/bybit.md`). This is what to run, once
//! somebody holds a testnet key, to find out how much of that was right:
//!
//! ```text
//! DEGENVIEW_BYBIT_TESTNET_KEY=... DEGENVIEW_BYBIT_TESTNET_SECRET=... \
//!     cargo run --example bybit_testnet --features testing,bybit
//! ```
//!
//! (or `cargo test --features testing,bybit -- --ignored testnet_checklist --nocapture`).
//!
//! # Where it can run
//!
//! Only on the testnet. The two hosts are constants of this module, [`connect`] ignores the
//! address override of [`Env`], and nothing here builds a connection any other way, so a
//! mainnet key and a mainnet address cannot be reached from here. (A mainnet key does not work on
//! the testnet; the first check says so.) The module exists only with the `testing` feature, which
//! the application does not enable.
//!
//! # What it does
//!
//! Read-only checks first (key, balances, markets, prices, fees, the order lists), then, if the key
//! can trade and the account holds enough test USDT, one **post-only limit buy at half the best
//! bid**, so that it cannot fill: it is placed, found, seen on the account stream, amended,
//! cancelled and looked up again as a cancelled order. The order is cancelled at the end whatever
//! failed. No funds are moved and no endpoint of withdrawal or transfer exists in this crate.
//!
//! Each check's result is a sentence naming what Bybit answered, so the documented facts the
//! adapter relies on can be struck from the "inferred" list in `docs/bybit.md` one by one.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_decimal::Decimal;

use super::connection::BybitConnection;
use super::descriptor::{FIELD_API_KEY, FIELD_SECRET_KEY};
use crate::adapter::{Connection, Env};
use crate::error::Result;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::orders::{CancelOutcome, EditOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, LiveOrder, OrderDraft, OrderId, OrderKind, OrderStatus, ProductId, Side,
    TimeInForce,
};
use crate::secret::Credentials;

/// The REST host of Bybit's testnet. Fixed.
pub const TESTNET_BASE_URL: &str = "https://api-testnet.bybit.com";
/// The private stream of Bybit's testnet. Fixed.
pub const TESTNET_WS_URL: &str = "wss://stream-testnet.bybit.com/v5/private";
/// The environment variable that holds the testnet API key.
pub const KEY_VARIABLE: &str = "DEGENVIEW_BYBIT_TESTNET_KEY";
/// The environment variable that holds the testnet secret key.
pub const SECRET_VARIABLE: &str = "DEGENVIEW_BYBIT_TESTNET_SECRET";

/// The market the order checks use.
const MARKET: &str = "BTCUSDT";
/// How long a check waits for something Bybit does on its own (the stream, a cancel taking effect).
const PATIENCE: Duration = Duration::from_secs(15);

/// Opens a connection to the **testnet**, whatever address `env` carries.
pub fn connect(credentials: &Credentials, env: &Env) -> Result<BybitConnection> {
    BybitConnection::open_at(credentials, env, TESTNET_BASE_URL, TESTNET_WS_URL)
}

/// The key and secret from the environment, if both are set.
pub fn credentials_from_environment() -> Option<Credentials> {
    let key = std::env::var(KEY_VARIABLE).ok().filter(|v| !v.is_empty())?;
    let secret = std::env::var(SECRET_VARIABLE)
        .ok()
        .filter(|v| !v.is_empty())?;
    Some(
        Credentials::new()
            .with(FIELD_API_KEY, key)
            .with(FIELD_SECRET_KEY, secret),
    )
}

/// One line of the report.
#[derive(Debug)]
pub struct Check {
    pub name: &'static str,
    /// What Bybit answered, or what went wrong.
    pub result: std::result::Result<String, String>,
}

impl Check {
    pub fn passed(&self) -> bool {
        self.result.is_ok()
    }
}

#[derive(Default)]
struct Report(Vec<Check>);

impl Report {
    fn add(&mut self, name: &'static str, result: std::result::Result<String, String>) -> bool {
        let ok = result.is_ok();
        self.0.push(Check { name, result });
        ok
    }

    /// Runs a check that reads a value; its text is what is reported.
    fn step<T>(
        &mut self,
        name: &'static str,
        run: impl FnOnce() -> std::result::Result<(T, String), String>,
    ) -> Option<T> {
        match run() {
            Ok((value, text)) => {
                self.add(name, Ok(text));
                Some(value)
            }
            Err(text) => {
                self.add(name, Err(text));
                None
            }
        }
    }
}

fn said<E: std::fmt::Display>(error: E) -> String {
    error.to_string()
}

/// Collects what the account stream says.
#[derive(Default)]
struct Events(Mutex<Vec<StreamEvent>>);

impl EventSink for Events {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    }
}

impl Events {
    fn wait_for(&self, what: impl Fn(&StreamEvent) -> bool) -> bool {
        let until = Instant::now() + PATIENCE;
        while Instant::now() < until {
            if self
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(&what)
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        false
    }

    fn describe(&self) -> String {
        format!(
            "{:?}",
            self.0.lock().unwrap_or_else(|e| e.into_inner()).as_slice()
        )
    }
}

/// `value` rounded down to a multiple of `step`.
fn floor_to(value: Decimal, step: Decimal) -> Decimal {
    if step > Decimal::ZERO {
        (value / step).floor() * step
    } else {
        value
    }
}

/// `value` rounded up to a multiple of `step`.
fn ceil_to(value: Decimal, step: Decimal) -> Decimal {
    if step > Decimal::ZERO {
        (value / step).ceil() * step
    } else {
        value
    }
}

/// Runs the whole checklist. Reports every check, in order; a check that cannot be made because an
/// earlier one failed is not reported.
pub fn run_checklist(credentials: &Credentials) -> Vec<Check> {
    let env = Env::default();
    let mut report = Report::default();

    // 1. The key, and what a wrong secret says. A key that is not for the testnet stops here.
    let wrong = Credentials::new()
        .with(
            FIELD_API_KEY,
            credentials.get(FIELD_API_KEY).unwrap_or_default(),
        )
        .with(FIELD_SECRET_KEY, "not-the-secret");
    report.add(
        "a wrong secret is refused",
        match connect(&wrong, &env) {
            Ok(_) => Err("Bybit accepted a made-up secret".to_owned()),
            Err(error) => Ok(format!(
                "kind {:?}, code {:?}, text: {}",
                error.kind, error.code, error.user_text
            )),
        },
    );
    let Some(connection) = report.step("the key connects", || {
        let connection = connect(credentials, &env).map_err(said)?;
        let session = connection.session();
        let text = format!(
            "{} account(s), can trade {}, can transfer {} (should be false), trade unstated {}",
            session.accounts.len(),
            session.permissions.can_trade,
            session.permissions.can_transfer,
            session.permissions.trade_unstated
        );
        Ok((connection, text))
    }) else {
        return report.0;
    };

    // 2. Reads.
    let balances = report.step("balances", || {
        let balances = connection.balances().map_err(said)?;
        let text = balances
            .iter()
            .map(|b| format!("{} available {} held {}", b.asset, b.available, b.held))
            .collect::<Vec<_>>()
            .join("; ");
        Ok((
            balances,
            format!("{} coin(s): {text}", text.matches(';').count() + 1),
        ))
    });
    let market = ProductId::new(MARKET);
    let spec = report.step("the market's rules", || {
        let spec = connection.product(&market).map_err(said)?;
        let text = format!(
            "tick {}, size step {}, minimum size {}, minimum amount {}",
            spec.price_increment, spec.base_increment, spec.base_min, spec.quote_min
        );
        Ok((spec, text))
    });
    let quote = report.step("the best prices", || {
        let quote = connection.quote(&market).map_err(said)?;
        let text = format!(
            "bid {:?}, ask {:?}, last {:?}",
            quote.bid, quote.ask, quote.last
        );
        Ok((quote, text))
    });
    report.step("the fee schedule", || {
        let fees = connection.fee_summary().map_err(said)?;
        Ok(((), format!("{fees:?}")))
    });
    report.step("open orders", || {
        let open = connection.open_orders().map_err(said)?;
        Ok(((), format!("{} open order(s)", open.len())))
    });
    report.step("history, every status", || {
        let page = connection
            .order_history(&HistoryFilter::default(), None)
            .map_err(said)?;
        Ok((
            (),
            format!("{} order(s) on the first page", page.items.len()),
        ))
    });
    report.step("history, cancelled only", || {
        let page = connection
            .order_history(
                &HistoryFilter {
                    statuses: vec![OrderStatus::Cancelled],
                    ..HistoryFilter::default()
                },
                None,
            )
            .map_err(said)?;
        Ok(((), format!("{} cancelled order(s)", page.items.len())))
    });
    report.step("fills", || {
        let page = connection
            .fills(&FillFilter::default(), None)
            .map_err(said)?;
        Ok((
            (),
            format!("{} fill(s) on the first page", page.items.len()),
        ))
    });
    report.step("a client id nobody used is not found", || {
        let found = connection
            .find_by_client_id(&ClientOrderId::new("dv-never-used"), 0)
            .map_err(said)?;
        match found {
            None => Ok(((), "no such order, every list read".to_owned())),
            Some(order) => Err(format!("found {order:?}")),
        }
    });

    // 3. One order that cannot fill.
    if !connection.session().permissions.can_trade {
        report.add(
            "the order checks",
            Err("skipped: the key cannot trade (create a testnet key with Spot Trade)".to_owned()),
        );
        return report.0;
    }
    let (Some(spec), Some(quote)) = (spec, quote) else {
        return report.0;
    };
    let Some(bid) = quote.bid.or(quote.last) else {
        report.add("the order checks", Err("skipped: no price".to_owned()));
        return report.0;
    };
    let price = floor_to(bid / Decimal::from(2), spec.price_increment);
    let size = ceil_to(
        (spec.quote_min * Decimal::new(15, 1) / price).max(spec.base_min),
        spec.base_increment,
    );
    let cost = price * size;
    let usdt = balances
        .as_ref()
        .and_then(|b| b.iter().find(|b| b.asset == spec.quote))
        .map_or(Decimal::ZERO, |b| b.available);
    if usdt < cost {
        report.add(
            "the order checks",
            Err(format!(
                "skipped: the order would cost {cost} {} and {usdt} is available (the testnet faucet gives test coins)",
                spec.quote
            )),
        );
        return report.0;
    }
    order_checks(
        &mut report,
        &connection,
        &spec.id,
        price,
        size,
        spec.price_increment,
    );
    report.0
}

fn order_checks(
    report: &mut Report,
    connection: &BybitConnection,
    market: &ProductId,
    price: Decimal,
    size: Decimal,
    tick: Decimal,
) {
    // The stream first, so that the order's own push is seen.
    let events = Arc::new(Events::default());
    let stream = connection.open_stream(Arc::clone(&events) as Arc<dyn EventSink>);
    match &stream {
        Ok(_) => {
            let connected = events.wait_for(|e| matches!(e, StreamEvent::Connected));
            report.add(
                "the account stream logs in and subscribes",
                if connected {
                    Ok("connected (login and `order.spot` accepted)".to_owned())
                } else {
                    Err(format!(
                        "no Connected within {PATIENCE:?}: {}",
                        events.describe()
                    ))
                },
            );
        }
        Err(error) => {
            report.add(
                "the account stream logs in and subscribes",
                Err(said(error)),
            );
        }
    }

    let draft = OrderDraft {
        product: market.clone(),
        side: Side::Buy,
        kind: OrderKind::Limit {
            base_size: size,
            price,
            tif: TimeInForce::GoodTilCancelled,
            post_only: true,
        },
        approved: Default::default(),
        reduce_only: false,
    };
    let client_id = ClientOrderId::new(format!("dv-testnet-{}", now_ms()));
    report.step("a preview", || {
        let preview = connection.preview(&draft).map_err(said)?;
        Ok((
            (),
            format!("total {:?}, fees {:?}", preview.order_total, preview.fees),
        ))
    });
    let Some(id) = report.step("a post-only limit buy at half the bid is placed", || {
        let placed = connection.place(&draft, &client_id).map_err(said)?;
        Ok((
            placed.order_id.clone(),
            format!("{size} at {price}: order {}", placed.order_id),
        ))
    }) else {
        return;
    };

    let mut order: Option<LiveOrder> = report.step("the order is read back", || {
        let order = connection.order(&id).map_err(said)?;
        let text = format!(
            "{:?}, post-only {}, limit {:?}, size {:?}",
            order.status, order.post_only, order.limit_price, order.size
        );
        Ok((order, text))
    });
    report.step("it is found by its client id", || {
        let found = connection
            .find_by_client_id(&client_id, now_ms() - 60_000)
            .map_err(said)?;
        match found {
            Some(order) if order.id == id => Ok(((), "found in the order lists".to_owned())),
            other => Err(format!("{other:?}")),
        }
    });
    report.step("it is among the open orders", || {
        let open = connection.open_orders().map_err(said)?;
        if open.iter().any(|o| o.id == id) {
            Ok(((), format!("{} open order(s)", open.len())))
        } else {
            Err("not listed".to_owned())
        }
    });
    if stream.is_ok() {
        let pushed = events.wait_for(|e| {
            matches!(e, StreamEvent::Orders { orders, .. } if orders.iter().any(|o| o.id == id))
        });
        report.add(
            "the stream pushes the order",
            if pushed {
                Ok("an order event for it arrived".to_owned())
            } else {
                Err(format!(
                    "nothing within {PATIENCE:?}: {}",
                    events.describe()
                ))
            },
        );
    }

    // The amend.
    let new_price = floor_to(price * Decimal::new(9, 1), tick);
    if let Some(current) = order.as_ref() {
        report.step("the order is amended in place", || {
            let outcome = connection
                .amend(
                    current,
                    &OrderChange {
                        price: Some(new_price),
                        ..OrderChange::default()
                    },
                )
                .map_err(said)?;
            if outcome != EditOutcome::Native {
                return Err(format!("{outcome:?}"));
            }
            let after = connection.order(&id).map_err(said)?;
            if after.limit_price == Some(new_price) {
                Ok((
                    (),
                    format!("price {price} to {new_price}, same id {}", after.id),
                ))
            } else {
                Err(format!("price is {:?}", after.limit_price))
            }
        });
        order = connection.order(&id).ok();
    }
    let _ = order;

    // The cancel, and the order afterwards as a cancelled order.
    report.step("the order is cancelled", || {
        let results = connection.cancel(std::slice::from_ref(&id)).map_err(said)?;
        match results.first().map(|r| &r.outcome) {
            Some(CancelOutcome::Requested) => {}
            other => return Err(format!("{other:?}")),
        }
        let until = Instant::now() + PATIENCE;
        loop {
            let order = connection.order(&id).map_err(said)?;
            if order.status == OrderStatus::Cancelled {
                return Ok(((), "cancelled".to_owned()));
            }
            if Instant::now() > until {
                return Err(format!("still {:?}", order.status));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    report.step(
        "a cancelled order is in the history (it is hidden unless asked)",
        || {
            let page = connection
                .order_history(
                    &HistoryFilter {
                        statuses: vec![OrderStatus::Cancelled],
                        ..HistoryFilter::default()
                    },
                    None,
                )
                .map_err(said)?;
            if page.items.iter().any(|o| o.id == id) {
                Ok((
                    (),
                    format!("{} cancelled order(s) listed", page.items.len()),
                ))
            } else {
                Err("the cancelled order is not listed".to_owned())
            }
        },
    );
    report.step("a cancelled order is still found by its client id", || {
        let found = connection
            .find_by_client_id(&client_id, now_ms() - 60_000)
            .map_err(said)?;
        match found {
            Some(order) if order.status == OrderStatus::Cancelled => {
                Ok(((), "found, cancelled".to_owned()))
            }
            other => Err(format!("{other:?}")),
        }
    });
    report.step("cancelling it again says it is gone", || {
        let results = connection.cancel(std::slice::from_ref(&id)).map_err(said)?;
        match results.first().map(|r| &r.outcome) {
            Some(CancelOutcome::NotFound) => Ok(((), "NotFound".to_owned())),
            other => Err(format!("{other:?}")),
        }
    });
    // Whatever failed above, nothing is left resting on the account.
    cancel_leftover(connection, &id);
    if let Ok(mut stream) = stream {
        stream.stop();
    }
}

fn cancel_leftover(connection: &BybitConnection, id: &OrderId) {
    if let Ok(order) = connection.order(id)
        && order.status == OrderStatus::Open
    {
        let _ = connection.cancel(std::slice::from_ref(id));
    }
}

fn now_ms() -> i64 {
    use crate::adapter::{Clock, SystemClock};
    SystemClock.now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hosts_are_the_testnets_and_the_address_override_does_not_reach_them() {
        assert_eq!(TESTNET_BASE_URL, "https://api-testnet.bybit.com");
        assert_eq!(TESTNET_WS_URL, "wss://stream-testnet.bybit.com/v5/private");
        for host in [TESTNET_BASE_URL, TESTNET_WS_URL] {
            assert!(host.contains("-testnet.bybit.com"), "{host}");
            assert!(!crate::http::is_loopback_url(host));
        }
    }

    #[test]
    fn prices_and_sizes_are_put_on_the_markets_steps() {
        let step = Decimal::new(1, 1);
        assert_eq!(
            floor_to(Decimal::new(225_057, 1) / Decimal::from(2), step).to_string(),
            "11252.8"
        );
        assert_eq!(
            ceil_to(Decimal::new(10_001, 4), Decimal::new(1, 3)).to_string(),
            "1.001"
        );
        assert_eq!(floor_to(Decimal::ONE, Decimal::ZERO), Decimal::ONE);
    }

    /// Runs against Bybit's testnet with the key in the environment. Never runs on its own.
    #[test]
    #[ignore = "needs DEGENVIEW_BYBIT_TESTNET_KEY and DEGENVIEW_BYBIT_TESTNET_SECRET (a testnet key)"]
    fn testnet_checklist() {
        let credentials = credentials_from_environment()
            .expect("set DEGENVIEW_BYBIT_TESTNET_KEY and DEGENVIEW_BYBIT_TESTNET_SECRET");
        let checks = run_checklist(&credentials);
        let mut failed = 0;
        for check in &checks {
            match &check.result {
                Ok(text) => println!("ok     {}: {text}", check.name),
                Err(text) => {
                    failed += 1;
                    println!("FAILED {}: {text}", check.name);
                }
            }
        }
        assert_eq!(failed, 0, "{failed} check(s) failed");
    }
}
