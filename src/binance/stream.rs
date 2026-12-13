//! Binance's account stream: the WebSocket API's `userDataStream.subscribe.signature`.
//!
//! Host `wss://ws-api.binance.com:443/ws-api/v3`. One JSON request, signed like a REST request
//! (HMAC-SHA256 of the parameters sorted by name), subscribes this connection to the account's
//! events; the answer is `{"id": …, "status": 200, "result": {"subscriptionId": 0}}` and events then
//! arrive as `{"subscriptionId": 0, "event": {"e": "executionReport", …}}`. No listen key has to be
//! created or kept alive, and the key never goes on a URL.
//!
//! The server pings every 20 seconds and expects a pong (the socket library answers). Those pings
//! are the only sign of life on a quiet account, so the stream allows twice the usual silence.
//! Binance sends no snapshot: a connection that opens (or reopens) says [`StreamEvent::Connected`]
//! and the runtime reads the orders, which is how anything missed while it was down is found.
//!
//! Text that came from the server or the network is made safe to show before it leaves this
//! module: credentials removed, control characters dropped, cut short.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tungstenite::Message;

use super::mapping::{live_order, raw_from_report};
use super::signer::{BinanceSigner, RECV_WINDOW_MS};
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

pub(super) const WS_URL: &str = "wss://ws-api.binance.com:443/ws-api/v3";

/// The longest reason that is shown for a dropped connection.
const REASON_LIMIT: usize = 200;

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
    pub scrubber: Scrubber,
    pub signer: Arc<BinanceSigner>,
    pub timing: StreamTiming,
    pub network: Arc<dyn Network>,
}

pub(super) fn spawn(config: Config, sink: Arc<dyn EventSink>) -> StreamHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let reconnect = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        let reconnect = Arc::clone(&reconnect);
        std::thread::Builder::new()
            .name("binance-user-stream".to_owned())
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
            Ended::Reconnect => continue,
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

/// The id of the next request on a socket, so an answer is matched to what was asked.
static REQUEST: AtomicU64 = AtomicU64::new(1);

/// The subscription request, signed now.
pub(super) fn subscribe_message(signer: &BinanceSigner, id: &str) -> String {
    let timestamp = signer.timestamp_ms();
    // The signature covers the parameters sorted by name, joined as a query string.
    let payload = format!(
        "apiKey={}&recvWindow={RECV_WINDOW_MS}&timestamp={timestamp}",
        signer.api_key()
    );
    json!({
        "id": id,
        "method": "userDataStream.subscribe.signature",
        "params": {
            "apiKey": signer.api_key(),
            "recvWindow": RECV_WINDOW_MS,
            "timestamp": timestamp,
            "signature": signer.sign(&payload),
        },
    })
    .to_string()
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
    let id = format!("subscribe-{}", REQUEST.fetch_add(1, Ordering::Relaxed));
    if let Err(error) = socket.send(Message::text(subscribe_message(&config.signer, &id))) {
        return Ended::Failed(format!("could not subscribe: {error}"));
    }
    // The server pings every 20 seconds, so a healthy socket is never silent for longer than twice
    // the usual allowance.
    let silence = config.timing.max_silence * 2;
    let mut health = Health::new(silence)
        .with_ping(config.timing.max_silence, config.timing.max_silence / 2)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let mut subscribed = false;
    loop {
        if stop.load(Ordering::Acquire) {
            let _ = socket.close(None);
            return Ended::Stopped;
        }
        if reconnect.swap(false, Ordering::AcqRel) {
            let _ = socket.close(None);
            return Ended::Reconnect;
        }
        let message = match health.read(&mut socket) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(error) => return Ended::Failed(format!("the connection failed: {error}")),
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => {
                return Ended::Failed("the server closed the connection".to_owned());
            }
            _ => continue,
        };
        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        match handle(&value, &id, sink) {
            Handled::Subscribed if !subscribed => {
                subscribed = true;
                backoff.reset();
                sink.event(StreamEvent::Connected);
            }
            Handled::Failed(reason) => return Ended::Failed(reason),
            Handled::Subscribed | Handled::Done => {}
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Handled {
    /// The answer to our subscription: it was accepted.
    Subscribed,
    Done,
    Failed(String),
}

/// One message from the server.
fn handle(message: &Value, subscribe_id: &str, sink: &dyn EventSink) -> Handled {
    // An answer to a request: ours, or a refusal of it.
    if message.get("id").and_then(Value::as_str) == Some(subscribe_id) {
        let status = message.get("status").and_then(Value::as_i64).unwrap_or(0);
        if status == 200 {
            return Handled::Subscribed;
        }
        let error = message.get("error");
        let text = error
            .and_then(|e| e.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("no reason given");
        let code = error
            .and_then(|e| e.get("code"))
            .and_then(Value::as_i64)
            .map(|c| format!(" ({c})"))
            .unwrap_or_default();
        return Handled::Failed(format!(
            "the server refused the subscription with status {status}{code}: {text}"
        ));
    }
    let Some(event) = message.get("event") else {
        return Handled::Done;
    };
    match event.get("e").and_then(Value::as_str) {
        Some("executionReport") => {
            if let Some(order) = raw_from_report(event).and_then(|raw| live_order(&raw)) {
                sink.event(StreamEvent::Orders {
                    orders: vec![order],
                    snapshot: false,
                });
            }
            Handled::Done
        }
        // The subscription ended on the server's side: connect and subscribe again.
        Some("eventStreamTerminated") => {
            Handled::Failed("the server ended the subscription".to_owned())
        }
        _ => Handled::Done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SystemClock;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn signer() -> BinanceSigner {
        BinanceSigner::new("the-api-key", "the-secret-key", Arc::new(SystemClock))
    }

    #[test]
    fn the_subscription_is_signed_over_the_sorted_parameters() {
        let signer = signer();
        let message: Value = serde_json::from_str(&subscribe_message(&signer, "s-1")).unwrap();
        assert_eq!(message["id"], "s-1");
        assert_eq!(message["method"], "userDataStream.subscribe.signature");
        let params = &message["params"];
        let timestamp = params["timestamp"].as_i64().unwrap();
        assert_eq!(params["apiKey"], "the-api-key");
        assert_eq!(params["recvWindow"], 5000);
        assert_eq!(
            params["signature"].as_str().unwrap(),
            signer.sign(&format!(
                "apiKey=the-api-key&recvWindow=5000&timestamp={timestamp}"
            ))
        );
    }

    fn report(status: &str) -> Value {
        json!({"subscriptionId": 0, "event": {
            "e": "executionReport", "s": "BTCUSDT", "c": "cid", "S": "BUY", "o": "LIMIT",
            "f": "GTC", "q": "0.001", "p": "90000", "P": "0", "X": status, "r": "NONE",
            "i": 5, "z": "0", "Z": "0", "T": 10, "O": 9, "w": true, "Q": "0"}})
    }

    #[test]
    fn an_execution_report_becomes_an_order_and_nothing_else_does() {
        let sink = Collect::default();
        assert_eq!(handle(&report("NEW"), "s", &sink), Handled::Done);
        let stray =
            json!({"subscriptionId": 0, "event": {"e": "outboundAccountPosition", "B": []}});
        assert_eq!(handle(&stray, "s", &sink), Handled::Done);
        assert_eq!(handle(&json!({"hello": 1}), "s", &sink), Handled::Done);
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        let StreamEvent::Orders { orders, snapshot } = &events[0] else {
            panic!("an order event");
        };
        assert!(!snapshot);
        assert_eq!(orders[0].id.as_str(), "BTCUSDT:5");
    }

    #[test]
    fn the_answer_to_the_subscription_is_told_from_a_refusal() {
        let sink = Collect::default();
        let ok = json!({"id": "s", "status": 200, "result": {"subscriptionId": 0}});
        assert_eq!(handle(&ok, "s", &sink), Handled::Subscribed);
        let refused =
            json!({"id": "s", "status": 401, "error": {"code": -2015, "msg": "Invalid API-key"}});
        let Handled::Failed(reason) = handle(&refused, "s", &sink) else {
            panic!("a refusal");
        };
        assert!(
            reason.contains("401") && reason.contains("-2015"),
            "{reason}"
        );
        // Another request's answer is not ours.
        let other = json!({"id": "other", "status": 400});
        assert_eq!(handle(&other, "s", &sink), Handled::Done);
        let ended = json!({"subscriptionId": 0, "event": {"e": "eventStreamTerminated", "E": 1}});
        assert!(matches!(handle(&ended, "s", &sink), Handled::Failed(_)));
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_reason_is_scrubbed_flattened_and_cut() {
        let scrubber = Scrubber::new(["the-api-key"]);
        assert_eq!(
            safe_reason(&scrubber, "bad\nkey the-api-key\there"),
            "bad key [redacted] here"
        );
        let long = "x".repeat(500);
        assert_eq!(
            safe_reason(&scrubber, &long).chars().count(),
            REASON_LIMIT + 1
        );
    }
}
