//! Bitvavo's account stream: the `account` channel of the WebSocket API.
//!
//! Host `wss://ws.bitvavo.com/v2/`. The first message is
//! `{"action": "authenticate", "key": ..., "signature": ..., "timestamp": ..., "window": ...}`,
//! the signature being that of `timestamp + "GET" + "/v2/websocket"` (see [`super::signer`]),
//! answered by `{"event": "authenticate", "authenticated": true}`. Then one request,
//! `{"action": "subscribe", "channels": [{"name": "account", "markets": "*"}]}`, answered by
//! `{"event": "subscribed", "subscriptions": {"account": [...]}}`. After that every change of an
//! order arrives as `{"event": "order", ...}`, the order's fields beside the event name, whose own
//! `status` is what is read (the event names say what happened, and the order says what it is
//! now). Fills arrive as `{"event": "fill", ...}`; they are not read here: the order's
//! `filledAmount` says it, and the fills are read from the trades list.
//!
//! An error is `{"event": "error", "errorCode": 205, "error": "..."}` (or the same fields beside
//! an `action`): any message carrying an `errorCode` ends the connection, which is then replaced.
//!
//! An account that is not trading sends nothing for hours, so silence is not a sign of death
//! here. Liveness is the protocol's own: after half the silence limit with nothing heard a ping
//! is sent, and a connection that answers neither it nor anything else within the limit is
//! replaced. Bitvavo sends no snapshot when it is subscribed: a connection that opens (or
//! reopens) says [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything
//! missed while it was down is found. An update may arrive twice; the book ignores the repeat.
//!
//! Text that came from the server or the network is made safe to show before it leaves this
//! module: credentials removed, control characters dropped, cut short.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::mapping::order_from;
use super::signer::{BitvavoSigner, Login, WINDOW_MS};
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
    pub signer: Arc<BitvavoSigner>,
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

/// The authentication message. The key and the signature are already known to the scrubber (the
/// signature is learned when it is made, see `session`).
pub(super) fn auth_message(login: &Login) -> String {
    json!({
        "action": "authenticate",
        "key": login.api_key,
        "signature": login.signature,
        "timestamp": login.timestamp,
        "window": WINDOW_MS,
    })
    .to_string()
}

/// The subscription to the account's order updates, in every market. Bitvavo's AsyncAPI
/// specification (`accountSubscriptionRequest`) says: "You can subscribe to all currently listed
/// markets. Instead of an array of markets, use `*` as the value: `"markets": "*"`." No open-source
/// client was found that sends it (they list the markets), and it was not tried with a key, so a
/// refusal of it is reported as the failure it is (see `failure_at`), and an answer that does not
/// list the account channel is a failure too: the stream is never "connected" without events.
pub(super) fn subscribe_message() -> String {
    json!({"action": "subscribe", "channels": [{"name": "account", "markets": "*"}]}).to_string()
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
    // Signed again on every connection: a signature is good only for its own window.
    let login = config.signer.websocket_login();
    config.scrubber.learn(&login.signature);
    if let Err(error) = socket.send(Message::text(auth_message(&login))) {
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
                if let Err(error) = socket.send(Message::text(subscribe_message())) {
                    return Ended::Failed(format!("could not subscribe: {error}"));
                }
            }
            Handled::Subscribed if stage == Stage::Subscribing => {
                stage = Stage::Live;
                backoff.reset();
                sink.event(StreamEvent::Connected);
            }
            // What failed is told by where it happened: a refused subscription is a stream that
            // never opens (it is never "connected" without events), and it says so.
            Handled::Failed(reason) => return Ended::Failed(failure_at(stage, &reason)),
            _ => {}
        }
    }
}

/// A failure reason with the step it happened in.
fn failure_at(stage: Stage, reason: &str) -> String {
    match stage {
        Stage::Authenticating => format!("authentication failed: {reason}"),
        Stage::Subscribing => {
            format!("the subscription to the account's order updates failed: {reason}")
        }
        Stage::Live => reason.to_owned(),
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Handled {
    /// The answer to our authentication: it was accepted.
    Authenticated,
    /// The answer to our subscription: it lists the account channel.
    Subscribed,
    Done,
    Failed(String),
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// One message from the server.
fn handle(message: &Value, stage: Stage, sink: &dyn EventSink) -> Handled {
    // Any message that carries an error code is an error, whatever else it says.
    if message.get("errorCode").is_some() {
        return Handled::Failed(refusal(message));
    }
    match text_of(message, "event") {
        "authenticate" => {
            return if message.get("authenticated").and_then(Value::as_bool) == Some(false) {
                Handled::Failed("the server refused the authentication".to_owned())
            } else {
                Handled::Authenticated
            };
        }
        "subscribed" => {
            let channels = message
                .get("subscriptions")
                .and_then(Value::as_object)
                .filter(|channels| channels.contains_key("account"));
            return if channels.is_some() {
                Handled::Subscribed
            } else if stage == Stage::Subscribing {
                // Asked for the account channel and not given it: nothing would ever arrive.
                Handled::Failed("the server did not subscribe the account channel".to_owned())
            } else {
                Handled::Done
            };
        }
        "order" => {}
        // Fills, unsubscriptions and whatever else is not ours.
        _ => return Handled::Done,
    }
    let Ok(dto) = serde_json::from_value::<OrderDto>(message.clone()) else {
        return Handled::Done;
    };
    if let Some(order) = order_from(&dto, None) {
        sink.event(StreamEvent::Orders {
            orders: vec![order],
            snapshot: false,
        });
    }
    Handled::Done
}

fn refusal(message: &Value) -> String {
    let code = message.get("errorCode").map(|code| match code {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    });
    let text = text_of(message, "error");
    match (code, text.is_empty()) {
        (None, true) => "the server reported an error: no reason given".to_owned(),
        (Some(code), true) => format!("the server reported an error ({code})"),
        (None, false) => format!("the server reported an error: {text}"),
        (Some(code), false) => format!("the server reported an error ({code}): {text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::SystemClock;
    use crate::model::types::OrderStatus;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn update(status: &str) -> Value {
        json!({"event": "order", "orderId": "61e69015-8549-4bfd-b9c3-01e75843f47d",
            "clientOrderId": "c1", "market": "BTC-EUR", "created": 1_548_684_420_771_i64,
            "updated": 1_548_684_420_771_i64, "status": status, "side": "buy", "orderType": "limit",
            "amount": "10", "amountRemaining": "10", "price": "150", "filledAmount": "0",
            "filledAmountQuote": "0", "timeInForce": "GTC", "operatorId": 1})
    }

    #[test]
    fn the_authentication_carries_the_key_and_the_signature_and_the_subscription_asks_for_the_account()
     {
        let signer = BitvavoSigner::new("THE-KEY", "the-secret", Arc::new(SystemClock));
        let message: Value =
            serde_json::from_str(&auth_message(&signer.websocket_login())).unwrap();
        assert_eq!(message["action"], "authenticate");
        assert_eq!(message["key"], "THE-KEY");
        assert_eq!(message["signature"].as_str().unwrap().len(), 64);
        assert!(message["timestamp"].as_i64().unwrap() > 0);
        assert_eq!(message["window"], 10_000);
        assert!(message.get("secret").is_none());
        let listen: Value = serde_json::from_str(&subscribe_message()).unwrap();
        assert_eq!(listen["action"], "subscribe");
        assert_eq!(listen["channels"][0]["name"], "account");
        assert_eq!(listen["channels"][0]["markets"], "*");
    }

    #[test]
    fn an_order_update_becomes_an_order_by_its_own_status() {
        let sink = Collect::default();
        for (status, expected) in [
            ("new", OrderStatus::Open),
            ("partiallyFilled", OrderStatus::Open),
            ("filled", OrderStatus::Filled),
            ("canceled", OrderStatus::Cancelled),
            // An immediate-or-cancel order that did not fill in full ends so, and is not working.
            ("canceledIOC", OrderStatus::Cancelled),
            ("expired", OrderStatus::Expired),
        ] {
            assert_eq!(handle(&update(status), Stage::Live, &sink), Handled::Done);
            let events = sink.0.lock().unwrap();
            let StreamEvent::Orders { orders, snapshot } = events.last().unwrap() else {
                panic!("an order event");
            };
            assert!(!snapshot);
            assert_eq!(orders[0].status, expected, "{status}");
            assert_eq!(
                orders[0].id.as_str(),
                "BTC-EUR:61e69015-8549-4bfd-b9c3-01e75843f47d"
            );
        }
    }

    #[test]
    fn what_is_not_an_order_update_raises_no_event() {
        let sink = Collect::default();
        for message in [
            json!({"hello": 1}),
            json!({"event": "order"}),
            json!({"event": "order", "orderId": "x", "market": "BTC-EUR", "side": "buy"}),
            json!({"event": "fill", "market": "BTC-EUR", "orderId": "61e69015-8549-4bfd-b9c3-01e75843f47d",
                "fillId": "f", "side": "buy", "amount": "1", "price": "2"}),
            json!({"event": "unsubscribed"}),
        ] {
            assert_eq!(
                handle(&message, Stage::Live, &sink),
                Handled::Done,
                "{message}"
            );
        }
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_answers_to_the_authentication_and_the_subscription_are_told_from_refusals() {
        let sink = Collect::default();
        let ok = json!({"event": "authenticate", "authenticated": true});
        assert_eq!(
            handle(&ok, Stage::Authenticating, &sink),
            Handled::Authenticated
        );
        let refused = json!({"event": "authenticate", "authenticated": false});
        assert!(matches!(
            handle(&refused, Stage::Authenticating, &sink),
            Handled::Failed(_)
        ));
        let listening = json!({"event": "subscribed", "subscriptions": {"account": ["BTC-EUR"]}});
        assert_eq!(
            handle(&listening, Stage::Subscribing, &sink),
            Handled::Subscribed
        );
        let none = json!({"event": "subscribed", "subscriptions": {}});
        assert!(matches!(
            handle(&none, Stage::Subscribing, &sink),
            Handled::Failed(_)
        ));
        let error =
            json!({"event": "error", "errorCode": 309, "error": "Your signature is invalid"});
        let Handled::Failed(reason) = handle(&error, Stage::Authenticating, &sink) else {
            panic!("an error is a lost connection");
        };
        assert!(
            reason.contains("309") && reason.contains("signature is invalid"),
            "{reason}"
        );
        let bare = json!({"action": "subscribe", "errorCode": "X1"});
        assert!(matches!(
            handle(&bare, Stage::Live, &sink),
            Handled::Failed(_)
        ));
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
