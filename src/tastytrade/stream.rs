//! tastytrade's account streamer (`wss://streamer.tastyworks.com`, sandbox
//! `wss://streamer.cert.tastyworks.com`).
//!
//! The first message is `{"action": "connect", "value": [account], "auth-token": "Bearer ...",
//! "request-id": 1}`, answered by `{"status": "ok", "action": "connect", ...}`. A heartbeat
//! (`{"action": "heartbeat", "auth-token": ...}`) follows every few seconds; every message carries
//! the access token, so a new one is taken when the old one is about to end. Changes arrive as
//! `{"type": "Order", "data": {...}}`, the `data` being the same object REST lists.
//!
//! No snapshot is sent on connecting: a connection that opens (or reopens) says
//! [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything missed while
//! it was down is found. An update may arrive twice; the book ignores the repeat.
//!
//! Text that came from the server or the network is made safe to show before it leaves this
//! module: credentials removed, control characters dropped, cut short.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::mapping::order_from;
use super::signer::TastytradeSigner;
use super::wire::OrderDto;
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

/// The longest reason that is shown for a dropped connection.
const REASON_LIMIT: usize = 200;
/// How long a connection may carry no data at all. Heartbeats are answered, so the ping is the
/// only other thing needed to tell a dead connection from a quiet one.
const DATA_SILENCE: Duration = Duration::from_secs(7 * 24 * 3600);
/// tastytrade takes a heartbeat every two seconds to a minute.
const LONGEST_HEARTBEAT: Duration = Duration::from_secs(20);

fn safe_reason(scrubber: &Scrubber, text: &str) -> String {
    let cleaned: String = scrubber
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

pub(super) struct Config {
    pub url: String,
    pub account: String,
    pub scrubber: Scrubber,
    pub signer: Arc<TastytradeSigner>,
    pub timing: StreamTiming,
    pub network: Arc<dyn Network>,
    pub name: &'static str,
}

pub(super) fn spawn(config: Config, sink: Arc<dyn EventSink>) -> StreamHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let reconnect = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        let reconnect = Arc::clone(&reconnect);
        std::thread::Builder::new()
            .name(config.name.to_owned())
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
                // The one place a reason leaves this module, whatever produced it.
                sink.event(StreamEvent::Disconnected {
                    reason: safe_reason(&config.scrubber, &reason),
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

fn connect_message(account: &str, token: &str) -> String {
    json!({"action": "connect", "value": [account], "auth-token": format!("Bearer {token}"),
        "request-id": 1})
    .to_string()
}

fn heartbeat_message(token: &str, request_id: u64) -> String {
    json!({"action": "heartbeat", "auth-token": format!("Bearer {token}"),
        "request-id": request_id})
    .to_string()
}

fn session(
    config: &Config,
    sink: &dyn EventSink,
    stop: &AtomicBool,
    reconnect: &AtomicBool,
    backoff: &mut Backoff,
) -> Ended {
    // Signed in before connecting: a refused sign-in is not repeated (see the signer).
    let token = match config.signer.token() {
        Ok(token) => token,
        Err(error) => return Ended::Failed(error.to_string()),
    };
    let (mut socket, route) = match ws::connect(
        &config.url,
        config.timing.read_timeout,
        config.network.as_ref(),
    ) {
        Ok(connected) => connected,
        Err(error) => return Ended::Failed(format!("could not connect: {error}")),
    };
    if let Err(error) = socket.send(Message::text(connect_message(&config.account, &token))) {
        return Ended::Failed(format!("could not subscribe: {error}"));
    }
    let silence = config.timing.max_silence;
    let mut health = Health::new(DATA_SILENCE)
        .with_ping(silence / 2, silence)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let beat = (silence / 3).min(LONGEST_HEARTBEAT);
    let deadline = Instant::now() + silence;
    let mut next_beat = Instant::now() + beat;
    let mut live = false;
    // 1 was the subscription's.
    let mut request_id = 1;
    loop {
        if stop.load(Ordering::Acquire) {
            let _ = socket.close(None);
            return Ended::Stopped;
        }
        if reconnect.swap(false, Ordering::AcqRel) {
            let _ = socket.close(None);
            return Ended::Reconnect;
        }
        if !live && Instant::now() >= deadline {
            return Ended::Failed("the server did not answer the subscription".to_owned());
        }
        // Only after the account is connected, as tastytrade requires.
        if live && Instant::now() >= next_beat {
            next_beat = Instant::now() + beat;
            let token = match config.signer.token() {
                Ok(token) => token,
                Err(error) => return Ended::Failed(error.to_string()),
            };
            request_id += 1;
            if let Err(error) = socket.send(Message::text(heartbeat_message(&token, request_id))) {
                return Ended::Failed(format!("the connection failed: {error}"));
            }
        }
        let message = match health.read(&mut socket) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(error) => return Ended::Failed(format!("the connection failed: {error}")),
        };
        let bytes: Vec<u8> = match message {
            Message::Text(text) => text.as_str().as_bytes().to_vec(),
            Message::Binary(bytes) => bytes.to_vec(),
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
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        match handle(&value, sink) {
            Handled::Connected if !live => {
                live = true;
                backoff.reset();
                sink.event(StreamEvent::Connected);
            }
            Handled::Failed(reason) => return Ended::Failed(reason),
            _ => {}
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Handled {
    /// The account was subscribed.
    Connected,
    Done,
    Failed(String),
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// One message from the server.
fn handle(message: &Value, sink: &dyn EventSink) -> Handled {
    // Several messages may come wrapped in one.
    if let Some(batch) = message.get("results").and_then(Value::as_array) {
        let mut answer = Handled::Done;
        for one in batch {
            match handle(one, sink) {
                Handled::Done => {}
                failed @ Handled::Failed(_) => return failed,
                connected => answer = connected,
            }
        }
        return answer;
    }
    match text_of(message, "status") {
        "error" => {
            let why = text_of(message, "message");
            return Handled::Failed(format!(
                "the server reported an error: {}",
                if why.is_empty() {
                    "no reason given"
                } else {
                    why
                }
            ));
        }
        "ok" if text_of(message, "action") == "connect" => return Handled::Connected,
        _ => {}
    }
    if text_of(message, "type") == "Order"
        && let Some(data) = message.get("data")
        && let Ok(dto) = serde_json::from_value::<OrderDto>(data.clone())
        && let Some(order) = order_from(&dto)
    {
        sink.event(StreamEvent::Orders {
            orders: vec![order],
            snapshot: false,
        });
    }
    Handled::Done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::OrderStatus;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[test]
    fn both_messages_carry_the_token_and_the_first_names_the_account() {
        let connect: Value = serde_json::from_str(&connect_message("5WT00001", "tok")).unwrap();
        assert_eq!(connect["action"], "connect");
        assert_eq!(connect["value"], json!(["5WT00001"]));
        assert_eq!(connect["auth-token"], "Bearer tok");
        let beat: Value = serde_json::from_str(&heartbeat_message("tok", 2)).unwrap();
        assert_eq!(beat["request-id"], 2);
        assert_eq!(beat["action"], "heartbeat");
        assert_eq!(beat["auth-token"], "Bearer tok");
    }

    #[test]
    fn messages_wrapped_together_are_each_read() {
        let sink = Collect::default();
        let order = |id: u32| {
            json!({"type": "Order", "data": {"id": id, "status": "Live", "order-type": "Limit",
                "legs": [{"instrument-type": "Equity", "symbol": "AAPL",
                    "action": "Buy to Open", "quantity": 1, "remaining-quantity": 1}]}})
        };
        let batch = json!({"results": [{"status": "ok", "action": "connect"}, order(1), order(2)]});
        assert_eq!(handle(&batch, &sink), Handled::Connected);
        assert_eq!(sink.0.lock().unwrap().len(), 2);
    }

    #[test]
    fn an_order_message_becomes_an_order_and_other_messages_raise_nothing() {
        let sink = Collect::default();
        let order = json!({"type": "Order", "timestamp": 1, "data": {"id": 7, "status": "Filled",
            "order-type": "Limit", "time-in-force": "Day", "legs": [{"instrument-type": "Equity",
            "symbol": "AAPL", "action": "Buy to Open", "quantity": "1"}]}});
        assert_eq!(handle(&order, &sink), Handled::Done);
        let StreamEvent::Orders { orders, snapshot } = sink.0.lock().unwrap().pop().unwrap() else {
            panic!("an order event");
        };
        assert!(!snapshot);
        assert_eq!(orders[0].status, OrderStatus::Filled);
        for other in [
            json!({"status": "ok", "action": "heartbeat"}),
            json!({"type": "AccountBalance", "data": {}}),
            json!({"type": "Order", "data": {"nothing": 1}}),
        ] {
            assert_eq!(handle(&other, &sink), Handled::Done);
        }
        assert!(sink.0.lock().unwrap().is_empty());
        assert_eq!(
            handle(&json!({"status": "ok", "action": "connect"}), &sink),
            Handled::Connected
        );
        let refused = json!({"status": "error", "action": "connect", "message": "no access"});
        assert!(matches!(handle(&refused, &sink), Handled::Failed(r) if r.contains("no access")));
    }

    #[test]
    fn a_reason_is_scrubbed_flattened_and_cut() {
        let scrubber = Scrubber::new(["the-secret-value"]);
        assert_eq!(
            safe_reason(&scrubber, "bad\nkey the-secret-value\there"),
            "bad key [redacted] here"
        );
        assert_eq!(
            safe_reason(&scrubber, &"x".repeat(500)).chars().count(),
            REASON_LIMIT + 1
        );
    }
}
