//! The account stream: `orderUpdates` and `userFills` of Hyperliquid's WebSocket.
//!
//! The account's address is enough to subscribe: nothing is signed or logged in. Each subscription
//! is answered with `{"channel": "subscriptionResponse"}`; `{"channel": "error"}` answers one that
//! cannot be read. The server closes a connection it has sent nothing for 60 seconds, so a
//! `{"method": "ping"}` goes out well inside that and is answered with `{"channel": "pong"}`. All
//! of this was read live on 2026-12-29.
//!
//! `orderUpdates` starts with no list of what is open, so a connection that opens (or reopens)
//! says [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything missed
//! while it was down is found. Nor does it say that a resting order traded in part: that is only in
//! `userFills`, so the order is then read.

use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::account::Account;
use super::mapping::{Kind, dex_of};
use super::wire::{FillDto, OrderStateDto};
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::net::Network;
use crate::ws::{self, Backoff, Health};

/// The longest reason that is shown for a dropped connection.
const REASON_LIMIT: usize = 200;
/// The most trades of one message whose orders are read one by one.
const MANY_FILLS: usize = 20;
const CHANNELS: [&str; 2] = ["orderUpdates", "userFills"];

/// Told that something changed on one perpetuals exchange, or (`None`) that anything may have.
pub(super) type OnChange = Arc<dyn Fn(Option<&str>) + Send + Sync>;

pub(super) struct Config {
    pub url: String,
    pub account: Arc<Account>,
    pub timing: StreamTiming,
    pub network: Arc<dyn Network>,
    /// For the perpetuals venue, which reads its account again instead of following each order.
    pub on_change: Option<OnChange>,
}

#[derive(Deserialize)]
struct FillsDto {
    fills: Vec<FillDto>,
}

fn safe_reason(account: &Account, text: &str) -> String {
    let cleaned: String = account
        .api
        .scrubber()
        .scrub(text)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > REASON_LIMIT {
        let mut cut: String = cleaned.chars().take(REASON_LIMIT).collect();
        cut.push('…');
        cut
    } else {
        cleaned
    }
}

pub(super) fn spawn(config: Config, sink: Arc<dyn EventSink>) -> StreamHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let reconnect = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        let reconnect = Arc::clone(&reconnect);
        std::thread::Builder::new()
            .name("hyperliquid-account-stream".to_owned())
            .spawn(move || run(&config, sink.as_ref(), &stop, &reconnect))
            .expect("spawn the stream thread")
    };
    StreamHandle::new(stop, reconnect, thread)
}

fn run(config: &Config, sink: &dyn EventSink, stop: &AtomicBool, reconnect: &AtomicBool) {
    let mut backoff = Backoff::with(config.timing.backoff_initial, config.timing.backoff_max);
    while !stop.load(Ordering::Acquire) {
        match session(config, sink, stop, reconnect, &mut backoff) {
            Ended::Stopped => return,
            // A requested reconnect starts again at once.
            Ended::Reconnect => {}
            Ended::Failed(reason) => {
                sink.event(StreamEvent::Disconnected {
                    reason: safe_reason(&config.account, &reason),
                });
                backoff.wait(stop);
            }
        }
    }
}

enum Ended {
    Stopped,
    Reconnect,
    Failed(String),
}

fn session(
    config: &Config,
    sink: &dyn EventSink,
    stop: &AtomicBool,
    reconnect: &AtomicBool,
    backoff: &mut Backoff,
) -> Ended {
    let (mut socket, route) = match ws::connect(
        &config.url,
        config.timing.read_timeout,
        config.network.as_ref(),
    ) {
        Ok(connected) => connected,
        Err(error) => return Ended::Failed(format!("could not connect: {error}")),
    };
    for channel in CHANNELS {
        let message = json!({"method": "subscribe", "subscription": {
            "type": channel, "user": config.account.address.to_string()}});
        if let Err(error) = socket.send(Message::text(message.to_string())) {
            return Ended::Failed(format!("could not subscribe: {error}"));
        }
    }
    let silence = config.timing.max_silence * 3;
    let mut health = Health::new(silence)
        .with_ping(Duration::from_secs(24 * 3600), silence)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let deadline = Instant::now() + silence;
    let mut pinged = Instant::now();
    let mut answered = 0;
    loop {
        if stop.load(Ordering::Acquire) {
            let _ = socket.close(None);
            return Ended::Stopped;
        }
        if reconnect.swap(false, Ordering::AcqRel) {
            let _ = socket.close(None);
            return Ended::Reconnect;
        }
        if answered < CHANNELS.len() && Instant::now() >= deadline {
            return Ended::Failed("the server did not answer the subscription".to_owned());
        }
        if pinged.elapsed() >= config.timing.max_silence {
            pinged = Instant::now();
            if let Err(error) = socket.send(Message::text(r#"{"method":"ping"}"#)) {
                return Ended::Failed(format!("the connection failed: {error}"));
            }
        }
        let message = match health.read(&mut socket) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(error) => return Ended::Failed(format!("the connection failed: {error}")),
        };
        let text = match &message {
            Message::Text(text) => text.as_str(),
            Message::Close(frame) => {
                return Ended::Failed(match frame {
                    Some(frame) => format!(
                        "the server closed the connection ({} {})",
                        u16::from(frame.code),
                        frame.reason
                    ),
                    None => "the server closed the connection".to_owned(),
                });
            }
            _ => continue,
        };
        let Ok(mut value) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let data = value.get_mut("data").map(Value::take).unwrap_or_default();
        match value.get("channel").and_then(Value::as_str) {
            Some("subscriptionResponse") if answered < CHANNELS.len() => {
                answered += 1;
                if answered == CHANNELS.len() {
                    backoff.reset();
                    if let Some(on_change) = &config.on_change {
                        on_change(None);
                    }
                    sink.event(StreamEvent::Connected);
                }
            }
            Some("error") => {
                let reason = data.as_str().unwrap_or_default();
                return Ended::Failed(format!("the server refused the stream: {reason}"));
            }
            Some("orderUpdates") => {
                if let Some(event) = orders(config, data) {
                    sink.event(event);
                }
            }
            Some("userFills") => {
                if let Some(event) = fills(config, data) {
                    sink.event(event);
                }
            }
            _ => {}
        }
    }
}

/// Notes which perpetuals exchanges these markets are on. `None` when there is none among them.
fn changed<'a>(on_change: &OnChange, coins: impl Iterator<Item = &'a str>) -> Option<StreamEvent> {
    let mut any = false;
    for coin in coins.filter(|coin| Kind::Perp.owns(coin)) {
        any = true;
        on_change(Some(dex_of(coin)));
    }
    any.then_some(StreamEvent::Gap)
}

fn orders(config: &Config, data: Value) -> Option<StreamEvent> {
    let Ok(rows) = serde_json::from_value::<Vec<OrderStateDto>>(data) else {
        // Something changed that cannot be read here: everything is read again instead.
        return Some(everything(config));
    };
    if let Some(on_change) = &config.on_change {
        return changed(on_change, rows.iter().map(|row| row.order.coin.as_str()));
    }
    match config.account.streamed_orders(rows) {
        Ok(orders) if orders.is_empty() => None,
        Ok(orders) => Some(StreamEvent::Orders {
            orders,
            snapshot: false,
        }),
        Err(_) => Some(StreamEvent::Gap),
    }
}

fn fills(config: &Config, data: Value) -> Option<StreamEvent> {
    // The first message lists past trades, which are no news. They are read all the same: an
    // order's average price is made of them.
    let snapshot = data.get("isSnapshot").and_then(Value::as_bool) == Some(true);
    let Ok(FillsDto { fills }) = serde_json::from_value(data) else {
        return (!snapshot).then(|| everything(config));
    };
    if snapshot {
        // Nothing is read for these: the runtime has just listed the orders, or is about to.
        config.account.note_fills(&fills);
        return None;
    }
    if let Some(on_change) = &config.on_change {
        return changed(on_change, fills.iter().map(|fill| fill.coin.as_str()));
    }
    // So many at once are read together, not one by one.
    if fills.len() > MANY_FILLS {
        config.account.note_fills(&fills);
        return Some(StreamEvent::Gap);
    }
    match config.account.streamed_fills(&fills) {
        Ok(orders) if orders.is_empty() => None,
        Ok(orders) => Some(StreamEvent::Orders {
            orders,
            snapshot: false,
        }),
        Err(_) => Some(StreamEvent::Gap),
    }
}

fn everything(config: &Config) -> StreamEvent {
    if let Some(on_change) = &config.on_change {
        on_change(None);
    }
    StreamEvent::Gap
}
