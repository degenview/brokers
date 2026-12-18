//! What stands in for an account stream. Robinhood pushes nothing, so a thread asks for the
//! orders that changed and reports them as a stream would: what it says is only ever what
//! Robinhood answered, and each change once. Balances and fills are read by the runtime when an
//! order moves.
//!
//! One read every five seconds is 12 of the 100 requests a minute Robinhood allows.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::api::{self, Api};
use super::connection::rows_of;
use super::mapping::order_from;
use super::wire::{OrderDto, iso_time};
use crate::adapter::{Clock, StreamHandle, StreamTiming};
use crate::error::{ErrorKind, Result};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{LiveOrder, OrderId};
use crate::ws::Backoff;

/// The page size of a poll.
pub const POLL_PAGE: &str = "50";
/// The poll interval, in read timeouts of the stream's timing (one second in production).
const INTERVAL_READS: u32 = 5;
/// How far back the first poll looks: enough for a computer whose clock is off by minutes.
const FIRST_LOOKBACK_MS: i64 = 6 * 60 * 1000;
/// How much of what was already seen each poll asks for again: a change that shows up late,
/// behind a newer one, is still read. What it repeats is not reported twice.
const OVERLAP_MS: i64 = 5 * 60 * 1000;
/// How often the thread looks at its flags while it waits.
const SLICE: Duration = Duration::from_millis(20);

pub struct Config {
    pub api: Arc<Api>,
    pub account: String,
    pub clock: Arc<dyn Clock>,
    pub timing: StreamTiming,
}

pub fn spawn(config: Config, sink: Arc<dyn EventSink>) -> StreamHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let reconnect = Arc::new(AtomicBool::new(false));
    let thread = {
        let (stop, reconnect) = (Arc::clone(&stop), Arc::clone(&reconnect));
        std::thread::spawn(move || run(&config, sink.as_ref(), &stop, &reconnect))
    };
    StreamHandle::new(stop, reconnect, thread)
}

fn changed_since(config: &Config, since_ms: i64) -> Result<Vec<LiveOrder>> {
    let since = iso_time(since_ms);
    let rows = config.api.list(
        api::ORDERS,
        &[
            ("account_number", &config.account),
            ("updated_at_start", &since),
            ("limit", POLL_PAGE),
        ],
    )?;
    Ok(rows_of::<OrderDto>(rows)
        .iter()
        .filter_map(order_from)
        .collect())
}

fn run(config: &Config, sink: &dyn EventSink, stop: &AtomicBool, reconnect: &AtomicBool) {
    let mut since = config.clock.now_ms() - FIRST_LOOKBACK_MS;
    let mut backoff = Backoff::with(config.timing.backoff_initial, config.timing.backoff_max);
    let interval = config.timing.read_timeout * INTERVAL_READS;
    let mut connected = false;
    let mut first = true;
    let mut attempt = 0_u32;
    // What was last reported of each order the next poll will ask for again: the runtime takes a
    // finished order it is told of as news, so one told twice is balances and fills read twice.
    let mut told: HashMap<OrderId, LiveOrder> = HashMap::new();
    while !stop.load(Ordering::SeqCst) {
        let asked = reconnect.swap(false, Ordering::SeqCst);
        match changed_since(config, since) {
            Ok(mut orders) => {
                backoff.reset();
                if !connected || asked {
                    connected = true;
                    sink.event(StreamEvent::Connected);
                }
                if let Some(latest) = orders.iter().filter_map(|o| o.updated_ms).max() {
                    since = since.max(latest - OVERLAP_MS);
                }
                orders.retain(|order| told.get(&order.id) != Some(order));
                told.extend(orders.iter().map(|o| (o.id.clone(), o.clone())));
                told.retain(|_, order| order.updated_ms.is_none_or(|at| at >= since));
                if !orders.is_empty() {
                    sink.event(StreamEvent::Orders {
                        orders,
                        snapshot: first,
                    });
                }
                first = false;
                wait(interval, stop, reconnect);
            }
            Err(error) => {
                if matches!(error.kind, ErrorKind::Auth | ErrorKind::Permission) {
                    // The runtime reads the account, learns the same and stops.
                    sink.event(StreamEvent::Gap);
                } else {
                    connected = false;
                    sink.event(StreamEvent::Disconnected {
                        reason: error.user_text.clone(),
                    });
                }
                attempt = attempt.wrapping_add(1);
                let told = match error.kind {
                    ErrorKind::RateLimited {
                        retry_after_ms: Some(ms),
                    } => Duration::from_millis(ms),
                    _ => Duration::ZERO,
                };
                wait(
                    backoff
                        .next_delay(attempt.wrapping_mul(0x9E37_79B9))
                        .max(told),
                    stop,
                    reconnect,
                );
            }
        }
    }
}

/// Waits, ending early when the stream is to stop or to start over.
fn wait(how_long: Duration, stop: &AtomicBool, reconnect: &AtomicBool) {
    let until = Instant::now() + how_long;
    while Instant::now() < until
        && !stop.load(Ordering::SeqCst)
        && !reconnect.load(Ordering::SeqCst)
    {
        std::thread::sleep(SLICE);
    }
}
