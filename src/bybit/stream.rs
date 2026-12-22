//! Bybit's account stream: the private WebSocket's `order.spot` topic.
//!
//! Host `wss://stream.bybit.com/v5/private`. The first message is the authentication,
//! `{"op":"auth","args":[key, expires, signature]}`, the signature an HMAC-SHA256 of
//! `GET/realtime<expires>` (see [`super::signer::BybitSigner::socket_auth`]); the answer is
//! `{"success":true,"op":"auth"}`. Then one subscription to `order.spot`, acknowledged with
//! `{"success":true,"op":"subscribe"}`, after which every change of a spot order of the account
//! arrives as `{"topic":"order.spot","data":[{...}]}` with the fields REST lists.
//!
//! Only the order topic is subscribed to: the `execution` and `wallet` topics carry nothing this
//! crate's events can say (fills and balances are read when the runtime syncs), so they would only
//! be traffic.
//!
//! Bybit closes a connection that has had no message for a while and asks for a heartbeat of
//! `{"op":"ping"}` about every 20 seconds, answered by a message with `"op":"pong"` (see
//! [`keep_alive`]). It sends no snapshot when a subscription is made: a connection that opens (or
//! reopens) says [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything
//! missed while it was down is found. A change may arrive twice; the book ignores the repeat.
//!
//! Text that came from the server or the network is made safe to show before it leaves this
//! module: credentials removed, control characters dropped, cut short.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::mapping::live_order;
use super::signer::BybitSigner;
use super::wire::OrderDto;
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

pub(super) const WS_URL: &str = "wss://stream.bybit.com/v5/private";

/// The topic of the account's spot orders.
const TOPIC: &str = "order.spot";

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
    pub signer: Arc<BybitSigner>,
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
            .name("bybit-account-stream".to_owned())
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

/// The authentication message, signed now. The signature is made for this connection alone, so the
/// scrubber is told it before the message is sent: a server that quotes it back in a refusal cannot
/// get it into the reason that is shown.
pub(super) fn auth_message(signer: &BybitSigner, scrubber: &Scrubber) -> String {
    let (expires, signature) = signer.socket_auth();
    scrubber.learn(&signature);
    json!({
        "req_id": format!("auth-{}", REQUEST.fetch_add(1, Ordering::Relaxed)),
        "op": "auth",
        "args": [signer.api_key(), expires, signature],
    })
    .to_string()
}

/// The subscription to every spot order of the account.
pub(super) fn subscribe_message() -> String {
    json!({
        "req_id": format!("sub-{}", REQUEST.fetch_add(1, Ordering::Relaxed)),
        "op": "subscribe",
        "args": [TOPIC],
    })
    .to_string()
}

/// Asks Bybit to answer, so that a quiet account is not taken for a dead connection and Bybit does
/// not close a connection it has not heard from. After half the silence limit with nothing heard,
/// `{"op":"ping"}` is sent; the `pong` that comes back is the proof of life.
fn keep_alive(
    socket: &mut ws::Socket,
    silence: Duration,
    heard: Instant,
    asked: &mut Instant,
) -> Result<(), tungstenite::Error> {
    let now = Instant::now();
    let half = silence / 2;
    if now.duration_since(heard) >= half && now.duration_since(*asked) >= half {
        *asked = now;
        socket.send(Message::text(json!({"op": "ping"}).to_string()))?;
    }
    Ok(())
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
    // Every connection logs in again with a signature of its own.
    if let Err(error) = socket.send(Message::text(auth_message(
        &config.signer,
        &config.scrubber,
    ))) {
        return Ended::Failed(format!("could not log in: {error}"));
    }
    let silence = config.timing.max_silence;
    // The socket library's own pings are not used: Bybit's heartbeat is its text `ping`.
    let mut health = Health::new(silence)
        .with_ping(Duration::from_secs(24 * 3600), silence)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let deadline = Instant::now() + silence;
    let mut heard = Instant::now();
    let mut asked = heard;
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
                "the server did not answer the login and subscription".to_owned(),
            );
        }
        if let Err(error) = keep_alive(&mut socket, silence, heard, &mut asked) {
            return Ended::Failed(format!("the connection failed: {error}"));
        }
        let message = match health.read(&mut socket) {
            Ok(Some(message)) => {
                heard = Instant::now();
                message
            }
            Ok(None) => continue,
            Err(error) => return Ended::Failed(format!("the connection failed: {error}")),
        };
        let text = match message {
            Message::Text(text) => text,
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
        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        match handle(&value, stage, sink) {
            Handled::LoggedIn if stage == Stage::Authenticating => {
                stage = Stage::Subscribing;
                if let Err(error) = socket.send(Message::text(subscribe_message())) {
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
    LoggedIn,
    /// The answer to our subscription: it was accepted.
    Subscribed,
    Done,
    Failed(String),
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// One message from the server.
fn handle(message: &Value, stage: Stage, sink: &dyn EventSink) -> Handled {
    match text_of(message, "op") {
        op @ ("auth" | "subscribe") => {
            let accepted = succeeded(message);
            return match (op, accepted) {
                ("auth", true) => Handled::LoggedIn,
                ("subscribe", true) => Handled::Subscribed,
                ("auth", false) => {
                    Handled::Failed(refusal("the server refused the login", message))
                }
                _ => Handled::Failed(refusal("the server refused the subscription", message)),
            };
        }
        // The heartbeat's answer is proof of life and nothing else.
        "pong" | "ping" => return Handled::Done,
        _ => {}
    }
    // A refusal that names no operation, while the stream is being set up.
    if succeeded_or_refused(message) == Some(false) {
        let what = match stage {
            Stage::Authenticating => "the server refused the login",
            Stage::Subscribing => "the server refused the subscription",
            Stage::Live => "the server reported an error",
        };
        return Handled::Failed(refusal(what, message));
    }
    if text_of(message, "topic") != TOPIC {
        return Handled::Done;
    }
    let Some(rows) = message.get("data").and_then(Value::as_array) else {
        return Handled::Done;
    };
    let orders: Vec<_> = rows
        .iter()
        .filter_map(|row| serde_json::from_value::<OrderDto>(row.clone()).ok())
        .filter(|dto| dto.category.is_empty() || dto.category == "spot")
        .filter_map(|dto| live_order(&dto))
        .collect();
    if !orders.is_empty() {
        sink.event(StreamEvent::Orders {
            orders,
            snapshot: false,
        });
    }
    Handled::Done
}

/// Whether an answer to a login or a subscription says it worked. Bybit's service says it with
/// `"success": true` (read live, 2026-12-22); ccxt also accepts an answer that has no `success` but
/// `"retCode": 0`, which is the shape of Bybit's REST envelope, so that is read too.
fn succeeded(message: &Value) -> bool {
    succeeded_or_refused(message) == Some(true)
}

/// `Some(true)` for a success, `Some(false)` for a refusal, `None` for a message that says neither.
fn succeeded_or_refused(message: &Value) -> Option<bool> {
    if let Some(success) = message.get("success").and_then(Value::as_bool) {
        return Some(success);
    }
    message
        .get("retCode")
        .and_then(Value::as_i64)
        .map(|code| code == 0)
}

fn refusal(what: &str, message: &Value) -> String {
    let mut reason = text_of(message, "ret_msg");
    if reason.is_empty() {
        reason = text_of(message, "retMsg");
    }
    if reason.is_empty() {
        what.to_owned()
    } else {
        format!("{what}: {reason}")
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

    fn signer() -> BybitSigner {
        BybitSigner::new("the-api-key", "the-secret-key", Arc::new(SystemClock))
    }

    #[test]
    fn the_login_is_signed_over_get_realtime_and_its_expiry() {
        let signer = signer();
        let scrubber = Scrubber::new(["the-api-key", "the-secret-key"]);
        let message: Value = serde_json::from_str(&auth_message(&signer, &scrubber)).unwrap();
        assert_eq!(message["op"], "auth");
        let args = message["args"].as_array().unwrap();
        assert_eq!(args[0], "the-api-key");
        let expires = args[1].as_i64().unwrap();
        assert!(expires > now_ms());
        let signature = args[2].as_str().unwrap();
        assert_eq!(signature, signer.sign(&format!("GET/realtime{expires}")));
        // The signature is one that never gets into text that is shown.
        assert!(
            !scrubber
                .scrub(&format!("quoted {signature}"))
                .contains(signature)
        );
        let subscribe: Value = serde_json::from_str(&subscribe_message()).unwrap();
        assert_eq!(subscribe["op"], "subscribe");
        assert_eq!(subscribe["args"], json!(["order.spot"]));
    }

    fn now_ms() -> i64 {
        use crate::adapter::Clock;
        SystemClock.now_ms()
    }

    fn push(status: &str, category: &str) -> Value {
        json!({"topic": "order.spot", "id": "1", "creationTime": 1, "data": [{
            "category": category, "symbol": "BTCUSDT", "orderId": "5", "orderLinkId": "cid",
            "side": "Buy", "orderType": "Limit", "timeInForce": "GTC", "price": "90000",
            "qty": "0.001", "orderStatus": status, "cumExecQty": "0", "cumExecValue": "0",
            "avgPrice": "", "createdTime": "10", "updatedTime": "11", "rejectReason": "EC_NoError"}]})
    }

    #[test]
    fn an_order_push_becomes_an_order_and_nothing_else_does() {
        let sink = Collect::default();
        assert_eq!(
            handle(&push("New", "spot"), Stage::Live, &sink),
            Handled::Done
        );
        // Another category of the same account is not a spot order.
        handle(&push("New", "linear"), Stage::Live, &sink);
        handle(&json!({"topic": "wallet", "data": []}), Stage::Live, &sink);
        handle(&json!({"op": "pong", "args": ["1"]}), Stage::Live, &sink);
        handle(&json!({"hello": 1}), Stage::Live, &sink);
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        let StreamEvent::Orders { orders, snapshot } = &events[0] else {
            panic!("an order event");
        };
        assert!(!snapshot);
        assert_eq!(orders[0].id.as_str(), "BTCUSDT:5");
    }

    #[test]
    fn the_answers_to_login_and_subscription_are_told_from_refusals() {
        let sink = Collect::default();
        let ok = |op: &str| json!({"success": true, "ret_msg": "", "op": op, "conn_id": "c"});
        assert_eq!(
            handle(&ok("auth"), Stage::Authenticating, &sink),
            Handled::LoggedIn
        );
        assert_eq!(
            handle(&ok("subscribe"), Stage::Subscribing, &sink),
            Handled::Subscribed
        );
        let refused = json!({"success": false, "ret_msg": "Params Error", "op": "auth"});
        let Handled::Failed(reason) = handle(&refused, Stage::Authenticating, &sink) else {
            panic!("a refusal");
        };
        assert!(
            reason.contains("login") && reason.contains("Params Error"),
            "{reason}"
        );
        let refused = json!({"success": false, "ret_msg": "handler not found", "op": "subscribe"});
        assert!(matches!(
            handle(&refused, Stage::Subscribing, &sink),
            Handled::Failed(reason) if reason.contains("subscription")
        ));
        // A refusal with no operation named, while setting up.
        let bare = json!({"success": false, "ret_msg": "Request not authorized"});
        assert!(matches!(
            handle(&bare, Stage::Authenticating, &sink),
            Handled::Failed(_)
        ));
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn an_answer_with_a_return_code_and_no_success_flag_is_read_by_its_code() {
        let sink = Collect::default();
        let ok = json!({"retCode": 0, "retMsg": "OK", "op": "auth", "connId": "c"});
        assert_eq!(handle(&ok, Stage::Authenticating, &sink), Handled::LoggedIn);
        let ok = json!({"retCode": 0, "retMsg": "OK", "op": "subscribe"});
        assert_eq!(handle(&ok, Stage::Subscribing, &sink), Handled::Subscribed);
        let refused = json!({"retCode": 10003, "retMsg": "API key is invalid.", "op": "auth"});
        assert_eq!(
            handle(&refused, Stage::Authenticating, &sink),
            Handled::Failed("the server refused the login: API key is invalid.".to_owned())
        );
        // An answer that says neither is not a login.
        let silent = json!({"op": "auth"});
        assert!(matches!(
            handle(&silent, Stage::Authenticating, &sink),
            Handled::Failed(_)
        ));
    }

    /// The messages Bybit's testnet sent to a made-up key (2026-12-22), as they came. Bybit does not
    /// close the socket after a refused login: the stream has to, or it would wait for ever.
    #[test]
    fn what_bybit_really_says_to_a_login_that_is_not_known() {
        let sink = Collect::default();
        let message = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let pong = message(include_str!("fixtures/ws_private_pong.json"));
        assert_eq!(handle(&pong, Stage::Live, &sink), Handled::Done);
        // A heartbeat before the login is answered all the same, and is no refusal.
        assert_eq!(handle(&pong, Stage::Authenticating, &sink), Handled::Done);
        let public = message(include_str!("fixtures/ws_public_pong.json"));
        assert_eq!(handle(&public, Stage::Live, &sink), Handled::Done);

        let refused = message(include_str!("fixtures/ws_private_auth_refused.json"));
        assert_eq!(
            handle(&refused, Stage::Authenticating, &sink),
            Handled::Failed("the server refused the login: API key is invalid.".to_owned())
        );
        for text in [
            include_str!("fixtures/ws_private_subscribe_unauthorized.json"),
            include_str!("fixtures/ws_private_subscribe_unknown_topic.json"),
        ] {
            assert!(matches!(
                handle(&message(text), Stage::Subscribing, &sink),
                Handled::Failed(reason) if reason.contains("subscription")
            ));
        }
        // A message of an operation Bybit does not know, naming it: still a refusal.
        assert!(matches!(
            handle(
                &message(include_str!("fixtures/ws_private_unknown_op.json")),
                Stage::Live,
                &sink
            ),
            Handled::Failed(_)
        ));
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
