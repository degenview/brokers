//! BingX's account stream: the `spot.executionReport` data type of the user-data WebSocket.
//!
//! The address is `wss://open-api-ws.bingx.com/market?listenKey=<key>`. The listen key comes from
//! a REST call that needs the API key and no signature (see [`super::api::Api::create_listen_key`]);
//! it is valid for an hour and is extended with a `PUT` every half hour while the socket is up. The
//! key is as good as a credential for the stream, so it is made known to the scrubber at once and
//! never appears in a reason that is shown.
//!
//! What the live service does, as probed on 2026-12-22 (a made-up key, and the public market
//! stream):
//!
//! * **Every frame is a gzip-compressed binary message**, the server's pings and the answers to a
//!   subscription included; [`frame_text`] reads them (and a plain text frame as well).
//! * The server sends `{"ping": "<id>", "time": "..."}` about every 30 seconds, and the client
//!   answers `{"pong": "<id>", "time": "<the same>"}`, or BingX closes the connection. A WebSocket
//!   ping frame sent before any subscription made the server reset the connection, so none is sent:
//!   the server's own ping is the heartbeat, and silence for three times the stream timing's limit
//!   ends the connection.
//! * A subscription is `{"id": "...", "reqType": "sub", "dataType": "spot.executionReport"}` and is
//!   acknowledged with `{"code": 0, "id": "...", "msg": "SUCCESS"}`.
//! * A listen key BingX does not know is not refused at the handshake: the socket opens and says
//!   `{"code": 100401, "msg": "listenKey expired, ...", "dataType": "public.listenKeyExpired"}`,
//!   and an error with the same code for the subscription. Either ends the session, and the next one
//!   starts with a new key.
//!
//! What was **not** seen, because it needs a real key: an `executionReport` itself. Its fields are
//! read from the documentation (`s` market, `S` side, `o` type, `q` and `Q` size, `p` price, `X`
//! status, `i` order id, `C` client id, `z` filled, `Z` filled value, `T` time). A message carries
//! no creation time and no time in force. It is a change to one order: a connection that opens (or
//! reopens) says [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything
//! missed while it was down is found. A change may arrive twice; the book ignores the repeat.
//!
//! Text that came from the server or the network is made safe to show before it leaves this module:
//! credentials removed, control characters dropped, cut short.

use serde_json::{Value, json};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::api::Api;
use super::mapping::live_order;
use super::wire::{OrderDto, id_text};
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

pub(super) const WS_URL: &str = "wss://open-api-ws.bingx.com/market";

/// The data type of the account's spot orders.
const DATA_TYPE: &str = "spot.executionReport";

/// What BingX says when it ends a session's key.
const EXPIRED_CODE: i64 = 100_401;

/// The longest reason that is shown for a dropped connection.
const REASON_LIMIT: usize = 200;
/// The most a frame may hold once unpacked.
const MAX_FRAME_BYTES: u64 = 4 * 1024 * 1024;

/// How often the listen key is extended: BingX keeps one for an hour, and this is half of that, as
/// many times the stream timing's silence limit as make half an hour at its default of 20 seconds.
pub(super) fn keepalive_for(timing: StreamTiming) -> Duration {
    timing.max_silence * 90
}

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
    pub api: Arc<Api>,
    pub timing: StreamTiming,
    pub network: Arc<dyn Network>,
    /// How long a listen key is used before it is extended.
    pub keepalive: Duration,
}

pub(super) fn spawn(config: Config, sink: Arc<dyn EventSink>) -> StreamHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let reconnect = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        let reconnect = Arc::clone(&reconnect);
        std::thread::Builder::new()
            .name("bingx-account-stream".to_owned())
            .spawn(move || run(&config, sink.as_ref(), &stop, &reconnect))
            .expect("spawn the stream thread")
    };
    StreamHandle::new(stop, reconnect, thread)
}

fn run(config: &Config, sink: &dyn EventSink, stop: &AtomicBool, reconnect: &AtomicBool) {
    let scrubber = config.api.scrubber();
    let mut backoff = Backoff::with(config.timing.backoff_initial, config.timing.backoff_max);
    while !stop.load(Ordering::Acquire) {
        match session(config, &scrubber, sink, stop, reconnect, &mut backoff) {
            Ended::Stopped => return,
            // A requested reconnect starts again at once.
            Ended::Reconnect => continue,
            Ended::Failed(reason) => {
                // The one place a reason leaves this module, whatever produced it.
                sink.event(StreamEvent::Disconnected {
                    reason: safe_reason(&scrubber, &reason),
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

/// The subscription to every spot order of the account, and the id its answer will carry.
pub(super) fn subscribe_message() -> (String, String) {
    let id = format!("dv-sub-{}", REQUEST.fetch_add(1, Ordering::Relaxed));
    let message = json!({"id": id, "reqType": "sub", "dataType": DATA_TYPE}).to_string();
    (id, message)
}

/// The text of one frame: BingX's gzip-compressed binary frames, or a plain text one.
pub(super) fn frame_text(message: &Message) -> Option<String> {
    match message {
        Message::Text(text) => Some(text.as_str().to_owned()),
        Message::Binary(bytes) => {
            let mut text = String::new();
            let unpacked = flate2::read::GzDecoder::new(&bytes[..])
                .take(MAX_FRAME_BYTES)
                .read_to_string(&mut text);
            match unpacked {
                Ok(_) => Some(text),
                // Not compressed after all.
                Err(_) => String::from_utf8(bytes.to_vec()).ok(),
            }
        }
        _ => None,
    }
}

fn session(
    config: &Config,
    scrubber: &Scrubber,
    sink: &dyn EventSink,
    stop: &AtomicBool,
    reconnect: &AtomicBool,
    backoff: &mut Backoff,
) -> Ended {
    // Every connection has a key of its own: the signature-less call is cheap, and a key that
    // BingX ended is never reused.
    let key = match config.api.create_listen_key() {
        Ok(key) => key,
        Err(error) => return Ended::Failed(format!("could not get a key for the stream: {error}")),
    };
    scrubber.learn(&key);
    let url = format!("{}?listenKey={key}", config.url);
    let (mut socket, route) =
        match ws::connect(&url, config.timing.read_timeout, config.network.as_ref()) {
            Ok(connected) => connected,
            Err(error) => return Ended::Failed(format!("could not connect: {error}")),
        };
    let (subscription, message) = subscribe_message();
    if let Err(error) = socket.send(Message::text(message)) {
        return Ended::Failed(format!("could not subscribe: {error}"));
    }
    // BingX's heartbeat is its own `ping` message, about every 30 seconds: the silence that ends a
    // connection is longer than that, and no WebSocket ping is sent.
    let silence = config.timing.max_silence * 3;
    let mut health = Health::new(silence)
        .with_ping(Duration::from_secs(24 * 3600), silence)
        .watch_route(Arc::clone(&config.network), &url, route);
    let deadline = Instant::now() + silence;
    let mut extended = Instant::now();
    let mut live = false;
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
        if extended.elapsed() >= config.keepalive {
            if let Err(error) = config.api.extend_listen_key(&key) {
                return Ended::Failed(format!("could not extend the stream's key: {error}"));
            }
            extended = Instant::now();
        }
        let message = match health.read(&mut socket) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(error) => return Ended::Failed(format!("the connection failed: {error}")),
        };
        if let Message::Close(frame) = &message {
            return Ended::Failed(match frame {
                Some(frame) => format!(
                    "the server closed the connection ({} {})",
                    u16::from(frame.code),
                    frame.reason
                ),
                None => "the server closed the connection".to_owned(),
            });
        }
        let Some(text) = frame_text(&message) else {
            continue;
        };
        if text.trim().eq_ignore_ascii_case("ping") {
            if let Err(error) = socket.send(Message::text("Pong")) {
                return Ended::Failed(format!("the connection failed: {error}"));
            }
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match handle(&value, &subscription, sink) {
            Handled::Ping(answer) => {
                if let Err(error) = socket.send(Message::text(answer.to_string())) {
                    return Ended::Failed(format!("the connection failed: {error}"));
                }
            }
            Handled::Subscribed if !live => {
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
    /// The server's heartbeat, and the answer to send.
    Ping(Value),
    /// The answer to our subscription: it was accepted.
    Subscribed,
    Done,
    Failed(String),
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The order an `executionReport` describes, in the shape the order lists use.
pub(super) fn report_order(data: &Value) -> OrderDto {
    let text = |key: &str| data.get(key).map(id_text).unwrap_or_default();
    let time = match text("T") {
        stamped if !stamped.is_empty() && stamped != "0" => stamped,
        _ => text("E"),
    };
    OrderDto {
        symbol: text("s"),
        order_id: text("i"),
        client_order_id: text("C"),
        price: text("p"),
        orig_qty: text("q"),
        executed_qty: text("z"),
        cummulative_quote_qty: text("Z"),
        status: text("X"),
        kind: text("o"),
        side: text("S"),
        orig_quote_order_qty: text("Q"),
        update_time: time,
        ..OrderDto::default()
    }
}

/// One message from the server.
fn handle(message: &Value, subscription: &str, sink: &dyn EventSink) -> Handled {
    // The heartbeat: answered with the same id and time.
    if let Some(id) = message.get("ping") {
        return Handled::Ping(
            json!({"pong": id, "time": message.get("time").cloned().unwrap_or(Value::Null)}),
        );
    }
    if text_of(message, "dataType") == "public.listenKeyExpired" {
        return Handled::Failed(refusal("the stream's key expired", message));
    }
    if let Some(code) = message.get("code").and_then(Value::as_i64) {
        // A data message carries `"code": 0` too (read live on the market stream).
        if code == 0 {
            if text_of(message, "id") == subscription {
                return Handled::Subscribed;
            }
        } else {
            let what = if code == EXPIRED_CODE {
                "the stream's key expired"
            } else {
                "the server reported an error"
            };
            return Handled::Failed(refusal(what, message));
        }
    }
    if text_of(message, "dataType") != DATA_TYPE {
        return Handled::Done;
    }
    let Some(data) = message.get("data").filter(|data| data.is_object()) else {
        return Handled::Done;
    };
    if let Some(order) = live_order(&report_order(data)) {
        sink.event(StreamEvent::Orders {
            orders: vec![order],
            snapshot: false,
        });
    }
    Handled::Done
}

fn refusal(what: &str, message: &Value) -> String {
    let reason = text_of(message, "msg");
    if reason.is_empty() {
        what.to_owned()
    } else {
        format!("{what}: {reason}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn gzip(text: &str) -> Message {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        Message::Binary(encoder.finish().unwrap().into())
    }

    fn report(status: &str, filled: &str) -> Value {
        json!({"code": 0, "dataType": "spot.executionReport", "data": {
            "e": "executionReport", "E": 1_797_949_790_285_i64, "s": "BTC-USDT", "S": "BUY",
            "o": "LIMIT", "q": 0.001, "p": 90000, "x": "TRADE", "X": status, "i": 1_797_949_790_285_123_456_i64,
            "C": "0f8fad5b_d9cb_469f_a165_70867728950e", "l": 0.0004, "z": filled, "L": 90000,
            "n": 0, "N": "USDT", "Z": 36, "Y": 36, "Q": 0, "T": 1_797_949_790_999_i64}})
    }

    #[test]
    fn frames_are_gzip_binary_and_plain_text_is_read_too() {
        let ping = r#"{"ping":"2a7fbc","time":"2026-12-22T22:25:53.437+0800"}"#;
        assert_eq!(frame_text(&gzip(ping)).as_deref(), Some(ping));
        assert_eq!(frame_text(&Message::text(ping)).as_deref(), Some(ping));
        // Binary that is not compressed is read as text; binary that is not text is nothing.
        assert_eq!(
            frame_text(&Message::Binary(ping.as_bytes().to_vec().into())).as_deref(),
            Some(ping)
        );
        assert_eq!(frame_text(&Message::Binary(vec![0xff, 0xfe].into())), None);
        assert_eq!(frame_text(&Message::Ping(Vec::new().into())), None);
    }

    #[test]
    fn the_heartbeat_is_answered_with_its_own_id_and_time() {
        let sink = Collect::default();
        let ping: Value = serde_json::from_str(include_str!("fixtures/ws_ping.json")).unwrap();
        let Handled::Ping(answer) = handle(&ping, "dv-sub-1", &sink) else {
            panic!("a ping is answered");
        };
        assert_eq!(answer["pong"], ping["ping"]);
        assert_eq!(answer["time"], ping["time"]);
    }

    #[test]
    fn only_the_answer_to_our_own_subscription_goes_live() {
        let sink = Collect::default();
        let ack = json!({"code": 0, "id": "dv-sub-1", "msg": "SUCCESS", "timestamp": 1});
        assert_eq!(handle(&ack, "dv-sub-1", &sink), Handled::Subscribed);
        assert_eq!(handle(&ack, "dv-sub-2", &sink), Handled::Done);
    }

    #[test]
    fn an_ended_key_or_a_refusal_ends_the_session() {
        let sink = Collect::default();
        for fixture in [
            include_str!("fixtures/ws_listenkey_expired.json"),
            include_str!("fixtures/ws_subscribe_refused.json"),
        ] {
            let message: Value = serde_json::from_str(fixture).unwrap();
            let Handled::Failed(reason) = handle(&message, "dv-sub-1", &sink) else {
                panic!("refused: {fixture}");
            };
            assert!(reason.contains("listenKey expired"), "{reason}");
        }
        let other = json!({"code": 100_500, "msg": "busy"});
        assert!(matches!(handle(&other, "x", &sink), Handled::Failed(_)));
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn an_execution_report_becomes_an_order_and_nothing_else_does() {
        let sink = Collect::default();
        assert_eq!(
            handle(&report("PARTIALLY_FILLED", "0.0004"), "x", &sink),
            Handled::Done
        );
        handle(
            &json!({"dataType": "ACCOUNT_UPDATE", "data": {}}),
            "x",
            &sink,
        );
        handle(&json!({"hello": 1}), "x", &sink);
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        let StreamEvent::Orders { orders, snapshot } = &events[0] else {
            panic!("an order event");
        };
        assert!(!snapshot);
        let order = &orders[0];
        assert_eq!(order.id.as_str(), "BTC-USDT:1797949790285123456");
        assert_eq!(order.status, crate::model::types::OrderStatus::Open);
        assert_eq!(order.filled_size.to_string(), "0.0004");
        assert_eq!(
            order.client_id.as_ref().map(|id| id.as_str()),
            Some("0f8fad5b-d9cb-469f-a165-70867728950e")
        );
        assert_eq!(order.updated_ms, Some(1_797_949_790_999));
    }

    #[test]
    fn a_report_without_a_client_id_has_none() {
        let sink = Collect::default();
        let mut message = report("NEW", "0");
        message["data"].as_object_mut().unwrap().remove("C");
        handle(&message, "x", &sink);
        let events = sink.0.lock().unwrap();
        let StreamEvent::Orders { orders, .. } = &events[0] else {
            panic!("an order event");
        };
        assert!(orders[0].client_id.is_none());
    }

    #[test]
    fn a_reason_carries_no_key_and_is_cut() {
        let scrubber = Scrubber::new(["super-secret-key"]);
        scrubber.learn("listen-key-123456");
        let shown = safe_reason(
            &scrubber,
            &format!(
                "failed super-secret-key listen-key-123456 {}",
                "x".repeat(400)
            ),
        );
        assert!(!shown.contains("super-secret-key") && !shown.contains("listen-key-123456"));
        assert!(shown.chars().count() <= REASON_LIMIT + 1);
    }
}
