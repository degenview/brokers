//! Alpaca's account stream: the `trade_updates` stream of the trading WebSocket.
//!
//! Host `wss://api.alpaca.markets/stream` (paper: `wss://paper-api.alpaca.markets/stream`). The
//! first message is `{"action": "auth", "key": ..., "secret": ...}`, answered by
//! `{"stream": "authorization", "data": {"action": "authenticate", "status": "authorized"}}`; a
//! refusal says `"status": "unauthorized"` with `"action": "auth"` and a `message`, as seen against
//! the real service with a made-up key (2026-12-14), where the frame was binary. Then one request,
//! `{"action": "listen", "data": {"streams": ["trade_updates"]}}`, answered by
//! `{"stream": "listening", "data": {"streams": ["trade_updates"]}}`. After that every change of an
//! order arrives as `{"stream": "trade_updates", "data": {"event": "fill", "order": {...}, ...}}`,
//! the `order` being the same object REST lists, whose own `status` is what is read (the event
//! names say what happened, and the order says what it is now).
//!
//! The server sends its frames as text or as binary; both are JSON and both are read.
//!
//! An account that is not trading sends nothing for hours, so silence is not a sign of death
//! here. Liveness is the protocol's own: after half the silence limit with nothing heard a ping
//! is sent, and a connection that answers neither it nor anything else within the limit is
//! replaced. Alpaca sends no snapshot when it is subscribed: a connection that opens (or reopens)
//! says [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything missed
//! while it was down is found. An update may arrive twice; the book ignores the repeat.
//!
//! Text that came from the server or the network is made safe to show before it leaves this
//! module: credentials removed, control characters dropped, cut short.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::mapping::order_from;
use super::signer::AlpacaSigner;
use super::wire::OrderDto;
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

/// The longest reason that is shown for a dropped connection.
const REASON_LIMIT: usize = 200;
/// How long a connection may carry no data at all. The account may be quiet for days, so this is
/// far beyond any real gap; the ping is what tells a dead connection from a quiet one.
const DATA_SILENCE: Duration = Duration::from_secs(7 * 24 * 3600);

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
    pub signer: Arc<AlpacaSigner>,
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

/// The authentication message. The credential is already known to the scrubber, which is built
/// from both values.
pub(super) fn auth_message(signer: &AlpacaSigner) -> String {
    let (key, secret) = signer.parts();
    json!({"action": "auth", "key": key, "secret": secret}).to_string()
}

/// The subscription to the account's order updates.
pub(super) fn listen_message() -> String {
    json!({"action": "listen", "data": {"streams": ["trade_updates"]}}).to_string()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    /// The authentication was sent and not yet answered.
    Authenticating,
    /// Authenticated; the subscription was sent and not yet acknowledged.
    Subscribing,
    Live,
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
    if let Err(error) = socket.send(Message::text(auth_message(&config.signer))) {
        return Ended::Failed(format!("could not authenticate: {error}"));
    }
    let silence = config.timing.max_silence;
    let mut health = Health::new(DATA_SILENCE)
        .with_ping(silence / 2, silence)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let deadline = Instant::now() + silence;
    let mut stage = Stage::Authenticating;
    loop {
        if stop.load(Ordering::Acquire) {
            let _ = socket.close(None);
            return Ended::Stopped;
        }
        if reconnect.swap(false, Ordering::AcqRel) {
            let _ = socket.close(None);
            return Ended::Reconnect;
        }
        if stage != Stage::Live && Instant::now() >= deadline {
            return Ended::Failed(
                "the server did not answer the authentication and subscription".to_owned(),
            );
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
        match handle(&value, stage, sink) {
            Handled::Authenticated if stage == Stage::Authenticating => {
                stage = Stage::Subscribing;
                if let Err(error) = socket.send(Message::text(listen_message())) {
                    return Ended::Failed(format!("could not subscribe: {error}"));
                }
            }
            Handled::Subscribed if stage == Stage::Subscribing => {
                stage = Stage::Live;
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
    /// The answer to our authentication: it was accepted.
    Authenticated,
    /// The answer to our subscription: it lists the order stream.
    Subscribed,
    Done,
    Failed(String),
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// One message from the server.
fn handle(message: &Value, stage: Stage, sink: &dyn EventSink) -> Handled {
    let data = message.get("data").unwrap_or(&Value::Null);
    match text_of(message, "stream") {
        "authorization" => {
            return if text_of(data, "status") == "authorized" {
                Handled::Authenticated
            } else {
                Handled::Failed(refusal("the server refused the authentication", data))
            };
        }
        "listening" => {
            let streams = data.get("streams").and_then(Value::as_array);
            return if streams.is_some_and(|s| s.iter().any(|s| s.as_str() == Some("trade_updates")))
            {
                Handled::Subscribed
            } else if stage == Stage::Subscribing {
                // Asked for the order stream and not given it: nothing would ever arrive.
                Handled::Failed("the server did not subscribe the order stream".to_owned())
            } else {
                Handled::Done
            };
        }
        "trade_updates" => {}
        _ => {
            // An error is `{"stream": ..., "data": {"error_message": ...}}` or an action-level
            // `{"action": "error"...}`; anything else is not ours.
            if data.get("error_message").is_some() {
                return Handled::Failed(refusal("the server reported an error", data));
            }
            return Handled::Done;
        }
    }
    let Some(order) = data.get("order") else {
        return Handled::Done;
    };
    let Ok(dto) = serde_json::from_value::<OrderDto>(order.clone()) else {
        return Handled::Done;
    };
    if let Some(order) = order_from(&dto) {
        sink.event(StreamEvent::Orders {
            orders: vec![order],
            snapshot: false,
        });
    }
    Handled::Done
}

fn refusal(what: &str, data: &Value) -> String {
    let status = text_of(data, "status");
    // An authentication refusal says why in `message` (`code=401, message=Unauthorized`); an error
    // in `error_message`.
    let message = Some(text_of(data, "message"))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| text_of(data, "error_message"));
    match (status.is_empty(), message.is_empty()) {
        (true, true) => format!("{what}: no reason given"),
        (false, true) => format!("{what} ({status})"),
        (true, false) => format!("{what}: {message}"),
        (false, false) => format!("{what} ({status}): {message}"),
    }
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

    fn update(event: &str, status: &str) -> Value {
        json!({"stream": "trade_updates", "data": {"event": event, "timestamp": "2022-02-02T18:55:09Z",
            "order": {"id": "61e69015-8549-4bfd-b9c3-01e75843f47d", "client_order_id": "c1",
            "symbol": "AAPL", "side": "buy", "type": "limit", "status": status,
            "time_in_force": "gtc", "qty": "10", "filled_qty": "0", "limit_price": "150",
            "asset_class": "us_equity"}}})
    }

    #[test]
    fn the_authentication_carries_both_values_and_the_subscription_asks_for_orders_only() {
        let signer = AlpacaSigner::new("PKTESTKEYID000000", "the-secret-value");
        let message: Value = serde_json::from_str(&auth_message(&signer)).unwrap();
        assert_eq!(message["action"], "auth");
        assert_eq!(message["key"], "PKTESTKEYID000000");
        assert_eq!(message["secret"], "the-secret-value");
        let listen: Value = serde_json::from_str(&listen_message()).unwrap();
        assert_eq!(listen["action"], "listen");
        assert_eq!(listen["data"]["streams"], json!(["trade_updates"]));
    }

    #[test]
    fn an_order_update_becomes_an_order_by_its_own_status() {
        let sink = Collect::default();
        for (event, status, expected) in [
            ("new", "new", OrderStatus::Open),
            ("fill", "filled", OrderStatus::Filled),
            ("canceled", "canceled", OrderStatus::Cancelled),
            ("replaced", "replaced", OrderStatus::Cancelled),
        ] {
            assert_eq!(
                handle(&update(event, status), Stage::Live, &sink),
                Handled::Done
            );
            let events = sink.0.lock().unwrap();
            let StreamEvent::Orders { orders, snapshot } = events.last().unwrap() else {
                panic!("an order event");
            };
            assert!(!snapshot);
            assert_eq!(orders[0].status, expected, "{event}");
        }
    }

    #[test]
    fn what_is_not_an_order_update_raises_no_event() {
        let sink = Collect::default();
        for message in [
            json!({"hello": 1}),
            json!({"stream": "trade_updates", "data": {"event": "new"}}),
            json!({"stream": "trade_updates", "data": {"order": {"nothing": 1}}}),
            json!({"stream": "account_updates", "data": {}}),
            json!({"stream": "trade_updates", "data": {"order": {"id": "a", "symbol": "BTC/USD",
                "side": "buy", "asset_class": "crypto"}}}),
        ] {
            assert_eq!(handle(&message, Stage::Live, &sink), Handled::Done);
        }
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_answers_to_the_authentication_and_the_subscription_are_told_from_refusals() {
        let sink = Collect::default();
        let ok = json!({"stream": "authorization", "data": {"action": "authenticate", "status": "authorized"}});
        assert_eq!(
            handle(&ok, Stage::Authenticating, &sink),
            Handled::Authenticated
        );
        // As the real service answers a made-up key (observed 2026-12-14).
        let refused = json!({"stream": "authorization", "data": {"action": "auth",
            "message": "code=401, message=Unauthorized", "status": "unauthorized"}});
        let Handled::Failed(reason) = handle(&refused, Stage::Authenticating, &sink) else {
            panic!("a refusal");
        };
        assert!(
            reason.contains("authentication")
                && reason.contains("unauthorized")
                && reason.contains("code=401"),
            "{reason}"
        );
        let listening = json!({"stream": "listening", "data": {"streams": ["trade_updates"]}});
        assert_eq!(
            handle(&listening, Stage::Subscribing, &sink),
            Handled::Subscribed
        );
        let none = json!({"stream": "listening", "data": {"streams": []}});
        assert!(matches!(
            handle(&none, Stage::Subscribing, &sink),
            Handled::Failed(_)
        ));
        let error = json!({"stream": "x", "data": {"error_message": "too many connections"}});
        let Handled::Failed(reason) = handle(&error, Stage::Live, &sink) else {
            panic!("an error is a lost connection");
        };
        assert!(reason.contains("too many connections"), "{reason}");
    }

    #[test]
    fn a_reason_is_scrubbed_flattened_and_cut() {
        let scrubber = Scrubber::new(["the-secret-value"]);
        assert_eq!(
            safe_reason(&scrubber, "bad\nkey the-secret-value\there"),
            "bad key [redacted] here"
        );
        let long = "x".repeat(500);
        assert_eq!(
            safe_reason(&scrubber, &long).chars().count(),
            REASON_LIMIT + 1
        );
    }
}
