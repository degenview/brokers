//! OKX's account stream: the private WebSocket's `orders` channel.
//!
//! Host `wss://ws.okx.com/ws/v5/private` (global; the US and EEA entities have their own, see
//! [`super::Region`]). The first message is a login, signed like a REST request
//! (see [`super::signer::OkxSigner::login`]); its answer is `{"event": "login", "code": "0"}`. A
//! refusal is an `error` event and then the server closes the socket. Then one subscription to
//! `{"channel": "orders", "instType": "SPOT"}`, answered by an `event: subscribe` acknowledgement,
//! after which every change of an order of the account arrives as
//! `{"arg": {...}, "data": [{...}]}` with the same fields REST lists.
//!
//! The server closes a connection that has had no message for 30 seconds, and sends none itself:
//! the keepalive is the text `ping`, answered with the text `pong` (see [`keep_alive`]). OKX
//! sends no snapshot when a subscription is made: a connection that opens (or reopens) says
//! [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything missed while
//! it was down is found. A change may arrive twice; the book ignores the repeat.
//!
//! Text that came from the server or the network is made safe to show before it leaves this
//! module: credentials removed, control characters dropped, cut short.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::amends::{self, Amends};
use super::mapping::order_from;
use super::signer::OkxSigner;
use super::wire::OrderDto;
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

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
    pub signer: Arc<OkxSigner>,
    pub amends: Arc<Amends>,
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
            .name("okx-account-stream".to_owned())
            .spawn(move || run(&config, sink.as_ref(), &stop, &reconnect))
            .expect("spawn the stream thread")
    };
    StreamHandle::new(stop, reconnect, thread)
}

fn run(config: &Config, sink: &dyn EventSink, stop: &AtomicBool, reconnect: &AtomicBool) {
    let mut backoff = Backoff::with(config.timing.backoff_initial, config.timing.backoff_max);
    while !stop.load(Ordering::Acquire) {
        let ended = session(config, sink, stop, reconnect, &mut backoff);
        // Whatever ended it, no amend result is to be expected until it is subscribed again.
        config.amends.set_live(false);
        match ended {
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

/// The login message, signed now. The signature is made for this login alone, so the scrubber is
/// told it before the message is sent: a server that quotes it back in a refusal cannot get it
/// into the reason that is shown.
pub(super) fn login_message(signer: &OkxSigner, scrubber: &Scrubber) -> String {
    let login = signer.login();
    scrubber.learn(&login.sign);
    json!({
        "op": "login",
        "args": [{
            "apiKey": login.api_key,
            "passphrase": login.passphrase,
            "timestamp": login.timestamp,
            "sign": login.sign,
        }],
    })
    .to_string()
}

/// The subscription to every spot order of the account.
pub(super) fn subscribe_message() -> String {
    json!({
        "op": "subscribe",
        "args": [{"channel": "orders", "instType": "SPOT"}],
    })
    .to_string()
}

/// Asks OKX to answer, so that a quiet account is not taken for a dead connection and OKX does not
/// close a connection it has not heard from in 30 seconds. After half the silence limit with
/// nothing heard, the text `ping` is sent; the `pong` that comes back is the proof of life.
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
        socket.send(Message::text("ping"))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    /// The login was sent and not yet answered.
    LoggingIn,
    /// Logged in; the subscription was sent and not yet acknowledged.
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
    if let Err(error) = socket.send(Message::text(login_message(
        &config.signer,
        &config.scrubber,
    ))) {
        return Ended::Failed(format!("could not log in: {error}"));
    }
    let silence = config.timing.max_silence;
    // The socket library's own pings are not used: OKX answers only its own text `ping`.
    let mut health = Health::new(silence)
        .with_ping(Duration::from_secs(24 * 3600), silence)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let deadline = Instant::now() + silence;
    let mut heard = Instant::now();
    let mut asked = heard;
    let mut stage = Stage::LoggingIn;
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
        // The keepalive's answer is not JSON.
        if text.as_str() == "pong" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        match handle(&value, stage, sink, &config.amends) {
            Handled::LoggedIn if stage == Stage::LoggingIn => {
                stage = Stage::Subscribing;
                if let Err(error) = socket.send(Message::text(subscribe_message())) {
                    return Ended::Failed(format!("could not subscribe: {error}"));
                }
            }
            Handled::Subscribed if stage == Stage::Subscribing => {
                stage = Stage::Live;
                config.amends.set_live(true);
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
    /// The answer to our login: it was accepted.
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
fn handle(message: &Value, stage: Stage, sink: &dyn EventSink, amends: &Amends) -> Handled {
    match text_of(message, "event") {
        "login" => {
            return if text_of(message, "code") == "0" {
                Handled::LoggedIn
            } else {
                Handled::Failed(refusal("the server refused the login", message))
            };
        }
        "subscribe" => {
            let channel = message.get("arg").map_or("", |arg| text_of(arg, "channel"));
            return if channel == "orders" {
                Handled::Subscribed
            } else {
                Handled::Done
            };
        }
        "error" => {
            let what = match stage {
                Stage::LoggingIn => "the server refused the login",
                Stage::Subscribing => "the server refused the subscription",
                Stage::Live => "the server reported an error",
            };
            return Handled::Failed(refusal(what, message));
        }
        // OKX limits the connections that may hold one channel. Past the limit it ends the
        // subscription (after acknowledging it) and the socket stays open and silent: this
        // connection no longer carries order updates, so it is replaced and the orders re-read.
        "channel-conn-count-error" => {
            return Handled::Failed(refusal("the server ended the orders subscription", message));
        }
        // Notices (an upgrade is coming, a port is retiring) and connection counts: the server
        // closes the socket when it must, and the stream connects again.
        "notice" | "channel-conn-count" | "unsubscribe" => {
            return Handled::Done;
        }
        _ => {}
    }
    let channel = message.get("arg").map_or("", |arg| text_of(arg, "channel"));
    if channel != "orders" {
        return Handled::Done;
    }
    let Some(rows) = message.get("data").and_then(Value::as_array) else {
        return Handled::Done;
    };
    let dtos: Vec<OrderDto> = rows
        .iter()
        .filter_map(|row| serde_json::from_value::<OrderDto>(row.clone()).ok())
        .collect();
    // The answer to an amend arrives on the push that carries its `reqId`.
    for dto in &dtos {
        match dto.amend_result.as_str() {
            "" => {}
            "0" => amends.record(&dto.req_id, amends::Result::Applied),
            other => amends.record(
                &dto.req_id,
                amends::Result::Refused {
                    code: dto.code.clone(),
                    msg: dto.msg.clone(),
                    cancelled: other == "1",
                },
            ),
        }
    }
    let orders: Vec<_> = dtos.iter().filter_map(order_from).collect();
    if !orders.is_empty() {
        sink.event(StreamEvent::Orders {
            orders,
            snapshot: false,
        });
    }
    Handled::Done
}

fn refusal(what: &str, message: &Value) -> String {
    let code = text_of(message, "code");
    let msg = text_of(message, "msg");
    match (code.is_empty(), msg.is_empty()) {
        (true, true) => format!("{what}: no reason given"),
        (false, true) => format!("{what} ({code})"),
        (true, false) => format!("{what}: {msg}"),
        (false, false) => format!("{what} ({code}): {msg}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::OrderStatus;
    use crate::okx::signer::FixedClock;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn signer() -> OkxSigner {
        OkxSigner::new(
            "the-api-key",
            "the-secret-key",
            "the-passphrase",
            Arc::new(FixedClock(1_704_876_947_123)),
        )
    }

    #[test]
    fn the_login_is_signed_over_whole_seconds_and_the_verify_path() {
        let signer = signer();
        let message: Value =
            serde_json::from_str(&login_message(&signer, &Scrubber::default())).unwrap();
        assert_eq!(message["op"], "login");
        let args = &message["args"][0];
        assert_eq!(args["apiKey"], "the-api-key");
        assert_eq!(args["passphrase"], "the-passphrase");
        assert_eq!(args["timestamp"], "1704876947");
        assert_eq!(
            args["sign"].as_str().unwrap(),
            signer.sign("1704876947GET/users/self/verify")
        );
    }

    #[test]
    fn the_logins_signature_is_taken_out_of_any_reason_that_quotes_it() {
        let signer = signer();
        let scrubber = Scrubber::new(["the-api-key"]);
        let message: Value = serde_json::from_str(&login_message(&signer, &scrubber)).unwrap();
        let sign = message["args"][0]["sign"].as_str().unwrap().to_owned();
        for quoted in [
            sign.clone(),
            sign.replace('/', "\\/"),
            sign.replace('+', "%2B")
                .replace('/', "%2F")
                .replace('=', "%3D"),
        ] {
            let shown = safe_reason(&scrubber, &format!("login failed for sign {quoted} at"));
            assert!(!shown.contains(&sign[..20]), "{shown}");
        }
    }

    #[test]
    fn an_amend_answer_is_recorded_for_the_amend_that_waits() {
        let amends = Amends::default();
        let sink = Collect::default();
        let mut applied = push("live");
        applied["data"][0]["reqId"] = json!("r1");
        applied["data"][0]["amendResult"] = json!("0");
        let mut refused = push("live");
        refused["data"][0]["reqId"] = json!("r2");
        refused["data"][0]["amendResult"] = json!("-1");
        refused["data"][0]["code"] = json!("51503");
        refused["data"][0]["msg"] = json!("gone");
        for message in [&applied, &refused, &push("live")] {
            handle(message, Stage::Live, &sink, &amends);
        }
        let none = std::time::Duration::ZERO;
        assert_eq!(amends.wait("r1", none), Some(amends::Result::Applied));
        assert_eq!(
            amends.wait("r2", none),
            Some(amends::Result::Refused {
                code: "51503".into(),
                msg: "gone".into(),
                cancelled: false
            })
        );
        assert_eq!(amends.wait("", none), None);
    }

    #[test]
    fn the_subscription_asks_for_spot_orders_only() {
        let message: Value = serde_json::from_str(&subscribe_message()).unwrap();
        assert_eq!(message["op"], "subscribe");
        assert_eq!(message["args"][0]["channel"], "orders");
        assert_eq!(message["args"][0]["instType"], "SPOT");
        assert_eq!(message["args"].as_array().unwrap().len(), 1);
    }

    fn push(state: &str) -> Value {
        json!({"arg": {"channel": "orders", "instType": "SPOT", "instId": "BTC-USDT"},
            "data": [{"instId": "BTC-USDT", "ordId": "5", "clOrdId": "", "ordType": "limit",
            "side": "buy", "px": "90000", "sz": "0.001", "state": state, "accFillSz": "0",
            "avgPx": "0", "fee": "0", "feeCcy": "", "cTime": "9", "uTime": "10"}]})
    }

    #[test]
    fn an_order_push_becomes_an_order_and_nothing_else_does() {
        let sink = Collect::default();
        assert_eq!(
            handle(&push("live"), Stage::Live, &sink, &Amends::default()),
            Handled::Done
        );
        let account = json!({"arg": {"channel": "account"}, "data": [{"details": []}]});
        assert_eq!(
            handle(&account, Stage::Live, &sink, &Amends::default()),
            Handled::Done
        );
        assert_eq!(
            handle(&json!({"hello": 1}), Stage::Live, &sink, &Amends::default()),
            Handled::Done
        );
        // A row that is not an order is skipped, not an error.
        let junk = json!({"arg": {"channel": "orders"}, "data": [{"nothing": 1}, 7]});
        assert_eq!(
            handle(&junk, Stage::Live, &sink, &Amends::default()),
            Handled::Done
        );
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        let StreamEvent::Orders { orders, snapshot } = &events[0] else {
            panic!("an order event");
        };
        assert!(!snapshot);
        assert_eq!(orders[0].id.as_str(), "BTC-USDT:5");
        assert_eq!(orders[0].status, OrderStatus::Open);
    }

    #[test]
    fn the_answers_to_the_login_and_the_subscription_are_told_from_refusals() {
        let sink = Collect::default();
        let ok = json!({"event": "login", "code": "0", "msg": "", "connId": "a"});
        assert_eq!(
            handle(&ok, Stage::LoggingIn, &sink, &Amends::default()),
            Handled::LoggedIn
        );
        let refused = json!({"event": "error", "code": "60032", "msg": "API key doesn't exist"});
        let Handled::Failed(reason) = handle(&refused, Stage::LoggingIn, &sink, &Amends::default())
        else {
            panic!("a refusal");
        };
        assert!(
            reason.contains("login") && reason.contains("60032"),
            "{reason}"
        );
        let bad_login = json!({"event": "login", "code": "60009", "msg": "Login failed."});
        assert!(matches!(
            handle(&bad_login, Stage::LoggingIn, &sink, &Amends::default()),
            Handled::Failed(_)
        ));
        let sub = json!({"event": "subscribe", "arg": {"channel": "orders", "instType": "SPOT"}});
        assert_eq!(
            handle(&sub, Stage::Subscribing, &sink, &Amends::default()),
            Handled::Subscribed
        );
        let other = json!({"event": "subscribe", "arg": {"channel": "account"}});
        assert_eq!(
            handle(&other, Stage::Subscribing, &sink, &Amends::default()),
            Handled::Done
        );
        let not_logged_in = json!({"event": "error", "code": "60011", "msg": "Please log in"});
        let Handled::Failed(reason) = handle(
            &not_logged_in,
            Stage::Subscribing,
            &sink,
            &Amends::default(),
        ) else {
            panic!("a refusal");
        };
        assert!(reason.contains("subscription"), "{reason}");
        // OKX ends a subscription past its connection limit: this connection carries no orders.
        let ended = json!({"event": "channel-conn-count-error", "channel": "orders",
            "connCount": "20", "connId": "abc"});
        let Handled::Failed(reason) = handle(&ended, Stage::Live, &sink, &Amends::default()) else {
            panic!("a subscription that was ended is a lost connection");
        };
        assert!(reason.contains("ended the orders subscription"), "{reason}");
        for notice in [
            json!({"event": "notice", "code": "64008", "msg": "upgrade"}),
            json!({"event": "channel-conn-count", "channel": "orders", "connCount": "2"}),
        ] {
            assert_eq!(
                handle(&notice, Stage::Live, &sink, &Amends::default()),
                Handled::Done
            );
        }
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
