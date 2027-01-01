//! What stands in for an account stream. CIAPI pushes account events over Lightstreamer, which
//! is not spoken here, so a thread reads the working orders and positions and says to read the
//! account again when they differ from the last look.
//!
//! One look every ten seconds is a handful of reads; the host allows 500 in five seconds.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::connection::Reader;
use crate::adapter::{StreamHandle, StreamTiming};
use crate::error::{ErrorKind, Result};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::position::Position;
use crate::model::types::LiveOrder;
use crate::ws::Backoff;

/// The poll interval, in read timeouts of the stream's timing (one second in production).
const INTERVAL_READS: u32 = 10;
/// How often the thread looks at its flags while it waits.
const SLICE: Duration = Duration::from_millis(20);

pub struct Config {
    pub(super) reader: Arc<Reader>,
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

/// What is compared between two looks.
type Look = (Vec<Position>, Vec<LiveOrder>);

fn look(config: &Config) -> Result<Look> {
    Ok((config.reader.positions()?, config.reader.open_orders()?))
}

fn run(config: &Config, sink: &dyn EventSink, stop: &AtomicBool, reconnect: &AtomicBool) {
    let mut backoff = Backoff::with(config.timing.backoff_initial, config.timing.backoff_max);
    let interval = config.timing.read_timeout * INTERVAL_READS;
    let mut seen: Option<Look> = None;
    let mut connected = false;
    let mut attempt = 0_u32;
    while !stop.load(Ordering::SeqCst) {
        let asked = reconnect.swap(false, Ordering::SeqCst);
        match look(config) {
            Ok(now) => {
                backoff.reset();
                if !connected || asked {
                    // The runtime reads the account again when it sees this.
                    connected = true;
                    sink.event(StreamEvent::Connected);
                } else if seen.as_ref() != Some(&now) {
                    sink.event(StreamEvent::Gap);
                }
                seen = Some(now);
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
                let asked_wait = match error.kind {
                    ErrorKind::RateLimited {
                        retry_after_ms: Some(ms),
                    } => Duration::from_millis(ms),
                    _ => Duration::ZERO,
                };
                wait(
                    backoff
                        .next_delay(attempt.wrapping_mul(0x9E37_79B9))
                        .max(asked_wait),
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
