//! Bitget's account stream: the `order` topic of the Unified Trading Account's private WebSocket at
//! `wss://ws.bitget.com/v3/ws/private`.
//!
//! A session is: connect, send `login` (see [`super::signer::BitgetSigner::login`]), wait for
//! `{"event": "login", "code": "0"}`, send `subscribe` for `{"instType": "UTA", "topic": "order"}`
//! and wait for `{"event": "subscribe"}`. The client sends the text `ping` and the server answers
//! `pong`; Bitget closes a connection it hears no ping from for two minutes.
//!
//! All of it is **inferred** from the documentation and other clients: no message of a logged-in
//! session was seen. The timestamp of the login is in seconds, as other clients send it (Bitget's
//! UTA page says milliseconds in one place and divides by 1000 in its sample).
//!
//! A message is a change to orders: a connection that opens (or reopens) says
//! [`StreamEvent::Connected`] and the runtime reads the orders, which is how anything missed while
//! it was down is found. Text that came from the server or the network is made safe to show before
//! it leaves this module.

use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::api::Api;
use super::mapping::live_order;
use super::wire::OrderDto;
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::LiveOrder;
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

pub(super) const WS_URL: &str = "wss://ws.bitget.com/v3/ws/private";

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
    pub api: Arc<Api>,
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
            .name("bitget-account-stream".to_owned())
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

fn session(
    config: &Config,
    scrubber: &Scrubber,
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
    let login = config.api.signer().login();
    scrubber.learn(&login.sign);
    let message = json!({"op": "login", "args": [{
        "apiKey": login.api_key, "passphrase": login.passphrase,
        "timestamp": login.timestamp, "sign": login.sign}]});
    if let Err(error) = socket.send(Message::text(message.to_string())) {
        return Ended::Failed(format!("could not log in: {error}"));
    }
    // Bitget's heartbeat is the text `ping`, sent here well inside the two minutes it allows.
    let silence = config.timing.max_silence * 3;
    let mut health = Health::new(silence)
        .with_ping(Duration::from_secs(24 * 3600), silence)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let deadline = Instant::now() + silence;
    let mut pinged = Instant::now();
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
            return Ended::Failed("the server did not answer the login".to_owned());
        }
        if pinged.elapsed() >= config.timing.max_silence {
            pinged = Instant::now();
            if let Err(error) = socket.send(Message::text("ping")) {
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
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        match handle(&value) {
            Handled::LoggedIn => {
                let message = json!({"op": "subscribe",
                    "args": [{"instType": "UTA", "topic": "order"}]});
                if let Err(error) = socket.send(Message::text(message.to_string())) {
                    return Ended::Failed(format!("could not subscribe: {error}"));
                }
            }
            Handled::Subscribed if !live => {
                live = true;
                backoff.reset();
                sink.event(StreamEvent::Connected);
            }
            Handled::Orders(orders) if live => sink.event(StreamEvent::Orders {
                orders,
                snapshot: false,
            }),
            Handled::Failed(reason) => return Ended::Failed(reason),
            _ => {}
        }
    }
}

#[derive(Debug, PartialEq)]
enum Handled {
    LoggedIn,
    Subscribed,
    Orders(Vec<LiveOrder>),
    Done,
    Failed(String),
}

/// A code as text, whether Bitget wrote it as a number or as text.
fn code_of(message: &Value) -> String {
    match message.get("code") {
        Some(Value::String(code)) => code.clone(),
        Some(Value::Number(code)) => code.to_string(),
        _ => String::new(),
    }
}

/// One message from the server.
fn handle(message: &Value) -> Handled {
    let event = message.get("event").and_then(Value::as_str);
    match event {
        Some("login") if matches!(code_of(message).as_str(), "" | "0") => return Handled::LoggedIn,
        Some("subscribe") => return Handled::Subscribed,
        Some("login" | "error") => {
            let reason = message
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Handled::Failed(format!(
                "the server refused the stream: {} {reason}",
                code_of(message)
            ));
        }
        _ => {}
    }
    if message.pointer("/arg/topic").and_then(Value::as_str) != Some("order") {
        return Handled::Done;
    }
    let orders: Vec<LiveOrder> = message
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| serde_json::from_value::<OrderDto>(row.clone()).ok())
        // A push names its category; one that does not is not known to be a spot order.
        .filter(|dto| !dto.category.is_empty())
        .filter_map(|dto| live_order(&dto))
        .collect();
    if orders.is_empty() {
        Handled::Done
    } else {
        Handled::Orders(orders)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_and_subscription_answers_are_told_apart() {
        assert_eq!(
            handle(&json!({"event": "login", "code": "0", "msg": ""})),
            Handled::LoggedIn
        );
        assert_eq!(
            handle(&json!({"event": "login", "code": 0})),
            Handled::LoggedIn
        );
        assert_eq!(
            handle(&json!({"event": "subscribe", "arg": {"instType": "UTA", "topic": "order"}})),
            Handled::Subscribed
        );
        for refused in [
            json!({"event": "error", "code": "30005", "msg": "error"}),
            json!({"event": "login", "code": "30005"}),
        ] {
            assert!(
                matches!(handle(&refused), Handled::Failed(reason) if reason.contains("30005"))
            );
        }
    }

    #[test]
    fn only_spot_orders_of_the_order_topic_are_read() {
        let push = |category: &str| {
            json!({"action": "update", "arg": {"instType": "UTA", "topic": "order"},
                "data": [{"category": category, "symbol": "BTCUSDT", "orderId": "7",
                    "side": "buy", "orderType": "limit", "qty": "1", "price": "2",
                    "orderStatus": "new"}]})
        };
        assert!(matches!(handle(&push("spot")), Handled::Orders(orders) if orders.len() == 1));
        assert_eq!(handle(&push("usdt-futures")), Handled::Done);
        assert_eq!(handle(&push("")), Handled::Done);
        assert_eq!(
            handle(&json!({"arg": {"topic": "account"}, "data": []})),
            Handled::Done
        );
    }

    #[test]
    fn a_reason_carries_no_key_and_is_cut() {
        let scrubber = Scrubber::new(["super-secret-key"]);
        let shown = safe_reason(
            &scrubber,
            &format!("failed super-secret-key {}", "x".repeat(400)),
        );
        assert!(!shown.contains("super-secret-key"));
        assert!(shown.chars().count() <= REASON_LIMIT + 1);
    }
}
