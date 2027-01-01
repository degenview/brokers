//! A checklist to run against **tastytrade's sandbox** with a sandbox sign-in of your own.
//!
//! The adapter was written from the documentation and checked against a fake (see
//! `docs/tastytrade.md`). This is what to run to find out how much of that was right:
//!
//! ```text
//! DEGENVIEW_TASTYTRADE_SANDBOX_SECRET=... DEGENVIEW_TASTYTRADE_SANDBOX_TOKEN=... \\
//!     cargo run --example tastytrade_sandbox --features testing,tastytrade
//! ```
//!
//! # Where it can run
//!
//! Only on the sandbox: it connects through [`TastytradeSandbox`] with a default [`Env`], so no
//! address can be given and a real login cannot be reached from here. The module exists only with
//! the `testing` feature, which the application does not enable.
//!
//! # What it does
//!
//! Reads first. Then, if the sign-in can trade, one-share orders in the sandbox's scripted
//! tickers: `TK` (rests: placed, found, its price changed, cancelled), `SWBI` (fills at once:
//! bought, then sold) and `NAT` (rejected). Whatever is left working in them is cancelled at the
//! end. The sandbox resets every day.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_decimal::Decimal;

use super::TastytradeSandbox;
use super::descriptor::{FIELD_ACCOUNT, FIELD_CLIENT_SECRET, FIELD_REFRESH_TOKEN};
use crate::adapter::{Broker, Clock, Connection, Env, SystemClock};
use crate::error::ErrorKind;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::orders::{CancelOutcome, EditOutcome, FillFilter, HistoryFilter, OrderChange};
use crate::model::types::{
    ClientOrderId, LiveOrder, OrderDraft, OrderId, OrderKind, OrderStatus, ProductId, Side,
    TimeInForce,
};
use crate::secret::Credentials;

/// The environment variable that holds the sandbox client secret.
pub const SECRET_VARIABLE: &str = "DEGENVIEW_TASTYTRADE_SANDBOX_SECRET";
/// The environment variable that holds the sandbox refresh token.
pub const TOKEN_VARIABLE: &str = "DEGENVIEW_TASTYTRADE_SANDBOX_TOKEN";
/// The environment variable that names the account, for a login with several.
pub const ACCOUNT_VARIABLE: &str = "DEGENVIEW_TASTYTRADE_SANDBOX_ACCOUNT";

const RESTING: &str = "TK";
const FILLING: &str = "SWBI";
const REJECTING: &str = "NAT";
/// How long a check waits for something tastytrade does on its own.
const PATIENCE: Duration = Duration::from_secs(20);

/// The secret and token from the environment, if both are set.
pub fn credentials_from_environment() -> Option<Credentials> {
    let read = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let mut credentials = Credentials::new()
        .with(FIELD_CLIENT_SECRET, read(SECRET_VARIABLE)?)
        .with(FIELD_REFRESH_TOKEN, read(TOKEN_VARIABLE)?);
    if let Some(account) = read(ACCOUNT_VARIABLE) {
        credentials.set(FIELD_ACCOUNT, account);
    }
    Some(credentials)
}

/// One line of the report.
#[derive(Debug)]
pub struct Check {
    pub name: &'static str,
    /// What tastytrade answered, or what went wrong.
    pub result: Result<String, String>,
}

#[derive(Default)]
struct Report(Vec<Check>);

impl Report {
    fn step<T>(
        &mut self,
        name: &'static str,
        run: impl FnOnce() -> Result<(T, String), String>,
    ) -> Option<T> {
        match run() {
            Ok((value, text)) => {
                self.0.push(Check {
                    name,
                    result: Ok(text),
                });
                Some(value)
            }
            Err(text) => {
                self.0.push(Check {
                    name,
                    result: Err(text),
                });
                None
            }
        }
    }
}

fn said(error: crate::error::BrokerError) -> String {
    format!(
        "{:?}: {error} (code {:?}; {})",
        error.kind, error.code, error.detail
    )
}

#[derive(Default)]
struct Events(Mutex<Vec<StreamEvent>>);

impl EventSink for Events {
    fn event(&self, event: StreamEvent) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    }
}

impl Events {
    fn wait_for(&self, what: impl Fn(&StreamEvent) -> bool) -> Result<(), String> {
        let until = Instant::now() + PATIENCE;
        loop {
            let seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if seen.iter().any(&what) {
                return Ok(());
            }
            if Instant::now() > until {
                return Err(format!(
                    "nothing within {PATIENCE:?}: {:?}",
                    seen.as_slice()
                ));
            }
            drop(seen);
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Reads the order until `done` says so.
fn wait_order(
    connection: &dyn Connection,
    id: &OrderId,
    done: impl Fn(&LiveOrder) -> bool,
) -> Result<LiveOrder, String> {
    let until = Instant::now() + PATIENCE;
    loop {
        let order = connection.order(id).map_err(said)?;
        if done(&order) {
            return Ok(order);
        }
        if Instant::now() > until {
            return Err(format!("still {:?} after {PATIENCE:?}", order.status));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn limit(symbol: &str, side: Side, price: Decimal) -> OrderDraft {
    OrderDraft {
        product: ProductId::new(symbol),
        side,
        kind: OrderKind::Limit {
            base_size: Decimal::ONE,
            price,
            tif: TimeInForce::Day,
            post_only: false,
        },
    }
}

/// Runs the whole checklist against the sandbox. Reports every check, in order; a check that
/// cannot be made because an earlier one failed is not reported. A refused sign-in is tried once:
/// tastytrade blocks an address that keeps failing.
pub fn run_checklist(credentials: &Credentials) -> Vec<Check> {
    let mut report = Report::default();
    let connection = report.step("the sign-in connects", || {
        let connection = TastytradeSandbox
            .connect(credentials, &Env::default())
            .map_err(said)?;
        let session = connection.session();
        let text = format!(
            "{}; can trade {}, trade unstated {} (false means the token states its scopes)",
            session
                .accounts
                .first()
                .map_or_else(String::new, |a| a.label.clone()),
            session.permissions.can_trade,
            session.permissions.trade_unstated
        );
        Ok((connection, text))
    });
    if let Some(connection) = connection {
        checks(connection.as_ref(), &mut report);
    }
    report.0
}

/// Everything after the sign-in.
fn checks(connection: &dyn Connection, report: &mut Report) {
    reads(connection, report);
    if !connection.session().permissions.can_trade {
        report.step::<()>("the order checks", || {
            Err("skipped: the sign-in cannot trade (grant the trade scope)".to_owned())
        });
        return;
    }
    let events = Arc::new(Events::default());
    let stream = report.step("the account streamer answers the subscription", || {
        let stream = connection
            .open_stream(Arc::clone(&events) as Arc<dyn EventSink>)
            .map_err(said)?;
        events.wait_for(|e| matches!(e, StreamEvent::Connected))?;
        Ok((stream, "connected".to_owned()))
    });
    resting_order(connection, report, &events, stream.is_some());
    filling_orders(connection, report);
    rejected_order(connection, report);
    if stream.is_some() {
        report.step("the streamer stayed connected", || {
            let seen = events.0.lock().unwrap_or_else(|e| e.into_inner());
            match seen
                .iter()
                .find(|e| matches!(e, StreamEvent::Disconnected { .. }))
            {
                Some(dropped) => Err(format!("{dropped:?}")),
                None => Ok(((), "no disconnect".to_owned())),
            }
        });
    }
    if let Some(mut stream) = stream {
        stream.stop();
    }
    report.step("nothing is left working in the test tickers", || {
        let left: Vec<OrderId> = connection
            .open_orders()
            .map_err(said)?
            .into_iter()
            .filter(|o| [RESTING, FILLING, REJECTING].contains(&o.product.as_str()))
            .map(|o| o.id)
            .collect();
        if left.is_empty() {
            return Ok(((), "none".to_owned()));
        }
        let results = connection.cancel(&left).map_err(said)?;
        Err(format!("cancelled what was left: {results:?}"))
    });
}

fn reads(connection: &dyn Connection, report: &mut Report) {
    report.step("balances", || {
        let balances = connection.balances().map_err(said)?;
        let text: Vec<String> = balances
            .iter()
            .map(|b| format!("{} available {} held {}", b.asset, b.available, b.held))
            .collect();
        Ok(((), text.join("; ")))
    });
    for (name, symbol) in [("a stock's rules", "AAPL"), ("a share class", "BRK/B")] {
        report.step(name, || {
            let spec = connection.product(&ProductId::new(symbol)).map_err(said)?;
            Ok((
                (),
                format!(
                    "{symbol}: tick {}, step {}",
                    spec.price_increment, spec.base_increment
                ),
            ))
        });
    }
    report.step("the list of stocks, every page", || {
        let products = connection.products().map_err(said)?;
        Ok(((), format!("{} stocks", products.len())))
    });
    report.step("no prices in the sandbox", || {
        match connection.quote(&ProductId::new("AAPL")) {
            Err(error) if error.kind == ErrorKind::Unsupported => {
                Ok(((), "not asked for".to_owned()))
            }
            other => Err(format!("{other:?}")),
        }
    });
    report.step("open orders", || {
        let open = connection.open_orders().map_err(said)?;
        Ok(((), format!("{} open", open.len())))
    });
    report.step("order history", || {
        let page = connection
            .order_history(&HistoryFilter::default(), None)
            .map_err(said)?;
        Ok((
            (),
            format!(
                "{} on the first page, more {}",
                page.items.len(),
                page.next_cursor.is_some()
            ),
        ))
    });
    report.step("fills", || {
        let page = connection
            .fills(&FillFilter::default(), None)
            .map_err(said)?;
        Ok(((), format!("{} on the first page", page.items.len())))
    });
    report.step("a client id nobody used is not found", || match connection
        .find_by_client_id(&ClientOrderId::new("dv-never-used"), 0)
        .map_err(said)?
    {
        None => Ok(((), "every list read".to_owned())),
        Some(order) => Err(format!("found {order:?}")),
    });
}

fn resting_order(
    connection: &dyn Connection,
    report: &mut Report,
    events: &Events,
    streaming: bool,
) {
    let draft = limit(RESTING, Side::Buy, Decimal::ONE);
    let client = ClientOrderId::new(format!("dv-sandbox-{}", SystemClock.now_ms()));
    report.step("a dry run is accepted", || {
        let preview = connection.preview(&draft).map_err(said)?;
        if preview.is_acceptable() {
            Ok((
                (),
                format!(
                    "total {:?}, fees {:?}, warnings {:?}",
                    preview.order_total, preview.fees, preview.warnings
                ),
            ))
        } else {
            Err(format!("{:?}", preview.problems))
        }
    });
    let Some(id) = report.step("a resting limit order is placed", || {
        let placed = connection.place(&draft, &client).map_err(said)?;
        Ok((
            placed.order_id.clone(),
            format!("order {}", placed.order_id),
        ))
    }) else {
        return;
    };
    let order = report.step("it is read back as working", || {
        let order = wait_order(connection, &id, |o| o.status == OrderStatus::Open)?;
        let text = format!("limit {:?}, size {:?}", order.limit_price, order.size);
        Ok((order, text))
    });
    report.step("it is found by our id", || {
        match connection
            .find_by_client_id(&client, SystemClock.now_ms() - 60_000)
            .map_err(said)?
        {
            Some(found) if found.id == id => Ok(((), "found".to_owned())),
            other => Err(format!("{other:?}")),
        }
    });
    if streaming {
        report.step("the streamer pushes it", || {
            events.wait_for(|e| {
                matches!(e, StreamEvent::Orders { orders, .. } if orders.iter().any(|o| o.id == id))
            })?;
            Ok(((), "an order message arrived".to_owned()))
        });
    }
    let mut working = id.clone();
    if let Some(order) = order {
        let price = Decimal::new(101, 2);
        let replaced = report.step("its price is changed", || {
            let outcome = connection
                .amend(
                    &order,
                    &OrderChange {
                        price: Some(price),
                        ..OrderChange::default()
                    },
                )
                .map_err(said)?;
            let new = match &outcome {
                EditOutcome::ReplacedAtomically(new) => new.clone(),
                _ => id.clone(),
            };
            wait_order(connection, &new, |o| o.limit_price == Some(price))?;
            Ok((new, format!("{outcome:?}")))
        });
        if let Some(new) = replaced {
            if new != id {
                report.step("the old order names its replacement", || {
                    let old = wait_order(connection, &id, |o| !o.status.is_working())?;
                    let named = connection.replacement_of(&old).map_err(said)?;
                    if named.as_ref() == Some(&new) {
                        Ok(((), format!("{:?}, {:?}", old.status, old.reason)))
                    } else {
                        Err(format!(
                            "names {named:?}; status {:?}, {:?}",
                            old.status, old.reason
                        ))
                    }
                });
            }
            working = new;
        }
    }
    report.step("it is cancelled", || {
        let results = connection
            .cancel(std::slice::from_ref(&working))
            .map_err(said)?;
        match results.first().map(|r| &r.outcome) {
            Some(CancelOutcome::Requested) => {}
            other => return Err(format!("{other:?}")),
        }
        wait_order(connection, &working, |o| o.status == OrderStatus::Cancelled)?;
        Ok(((), "cancelled".to_owned()))
    });
    report.step("cancelling it again says it is gone", || {
        let results = connection
            .cancel(std::slice::from_ref(&working))
            .map_err(said)?;
        Ok(((), format!("{:?}", results.first().map(|r| &r.outcome))))
    });
}

fn filling_orders(connection: &dyn Connection, report: &mut Report) {
    for (name, side) in [
        ("one share is bought and fills", Side::Buy),
        ("that share is sold to close", Side::Sell),
    ] {
        let done = report.step(name, || {
            let client = ClientOrderId::new(format!("dv-sandbox-{}", SystemClock.now_ms()));
            let placed = connection
                .place(&limit(FILLING, side, Decimal::from(5)), &client)
                .map_err(said)?;
            let order = wait_order(connection, &placed.order_id, |o| {
                o.status == OrderStatus::Filled
            })?;
            let filter = FillFilter {
                order: Some(order.id.clone()),
                ..FillFilter::default()
            };
            let fills = connection.fills(&filter, None).map_err(said)?;
            if fills.items.is_empty() {
                return Err("filled, but no fill is listed".to_owned());
            }
            let text: Vec<String> = fills
                .items
                .iter()
                .map(|f| format!("{} at {}", f.size, f.price))
                .collect();
            Ok(((), text.join(", ")))
        });
        if done.is_none() {
            return;
        }
    }
}

fn rejected_order(connection: &dyn Connection, report: &mut Report) {
    report.step("a rejected order is reported as one", || {
        let client = ClientOrderId::new(format!("dv-sandbox-{}", SystemClock.now_ms()));
        match connection.place(&limit(REJECTING, Side::Buy, Decimal::ONE), &client) {
            Err(error) if error.kind == ErrorKind::Rejected => {
                Ok(((), format!("refused at once: {}", said(error))))
            }
            Err(error) => Err(said(error)),
            Ok(placed) => {
                let order = wait_order(connection, &placed.order_id, |o| {
                    o.status == OrderStatus::Failed
                })?;
                Ok(((), format!("{:?}: {:?}", order.status, order.reason)))
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tastytrade::fake::{TastytradeExchange, credentials};
    use crate::testing::conformance::Exchange;

    /// The checklist itself, run against the fake with the sandbox's tickers listed: what it
    /// reports there is what is expected of the sandbox.
    #[test]
    fn the_checklist_passes_against_the_fake() {
        let exchange = TastytradeExchange::start();
        exchange.rest.with_state(|state| {
            state.listed = ["FAKE", "AAPL", "BRK/B", RESTING, FILLING, REJECTING]
                .map(str::to_owned)
                .to_vec();
        });
        exchange.announce_rest_changes();
        let connection = TastytradeSandbox
            .connect(&credentials(), &exchange.env(Arc::new(SystemClock)))
            .unwrap();
        let mut report = Report::default();
        checks(connection.as_ref(), &mut report);
        let failed: Vec<&Check> = report.0.iter().filter(|c| c.result.is_err()).collect();
        assert!(failed.is_empty(), "{failed:#?}");
        assert!(report.0.len() > 20, "every check ran: {:#?}", report.0);
    }
}
