//! Pionex's account stream: the `BALANCE` and `ORDER` topics of the private WebSocket.
//!
//! The address is `wss://ws.pionex.com/ws` with the key, a timestamp and a signature in its query
//! (see [`PionexSigner::stream_query`]), signed anew for every connection. The signature is made
//! known to the scrubber at once and never appears in a reason that is shown.
//!
//! What the live service does, as probed on 2026-12-31 (the private address with a made-up key, and
//! the public market stream):
//!
//! * Every message is JSON in a **binary** frame.
//! * A sign-in that is refused is an HTTP 200 answer to the handshake, with the refusal as JSON,
//!   where a WebSocket would answer 101.
//! * The server sends `{"op": "PING", "timestamp": …}` every 15 seconds, and closes the connection
//!   after three that got no `{"op": "PONG", "timestamp": …}`. That is the heartbeat: no WebSocket
//!   ping is sent, and silence for three times the stream timing's limit ends the connection.
//! * About ten messages in a second end the connection (close code 1008), so one subscription is
//!   sent at a time, each after the answer to the last.
//! * A refused subscription is `{"type": "ERROR", "code": …}` and the connection goes on.
//!
//! What was **not** seen, because it needs a real key: the messages of `ORDER` and `BALANCE`. They
//! are read as the documentation gives them.
//!
//! **Orders are per market.** `ORDER` names one market, so the stream follows the markets the
//! account is known to use (see [`super::memory`]) and adds each one learned while it is up. What
//! happened in a market before it was followed was not reported, so the runtime is then told to read
//! the account again ([`StreamEvent::Gap`]). `BALANCE` covers every coin: when what is frozen of one
//! changes and no order in a followed market explains it, an order moved in some other market, and
//! that is a gap too.
//!
//! A message carries no amount of a market buy. When that leaves unclear how the order ended, the
//! account is read again instead of guessing.
//!
//! Text that came from the server or the network is made safe to show before it leaves this module:
//! credentials removed, control characters dropped, cut short.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::Message;

use super::api::Api;
use super::connection::lock;
use super::mapping::live_order;
use super::memory::Memory;
use super::signer::PionexSigner;
use super::wire::{BalanceDto, OrderDto, list_of, read_rows};
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::OrderStatus;
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health, Socket};

/// The longest reason that is shown for a dropped connection.
const REASON_LIMIT: usize = 200;
/// Pionex takes 100 topics on a connection, and `BALANCE` is one.
const MAX_MARKETS: usize = 99;

pub(super) struct Config {
    pub url: String,
    pub api: Arc<Api>,
    pub signer: Arc<PionexSigner>,
    pub timing: StreamTiming,
    pub network: Arc<dyn Network>,
    pub memory: Arc<Mutex<Memory>>,
}

impl Config {
    /// The pause between two subscriptions: 250 ms at the default timing. Pionex allows a connection
    /// five messages a second, and the answers to its pings are among them.
    fn pause(&self) -> Duration {
        self.timing.max_silence / 80
    }

    /// How long an order message may take to explain a change of what is frozen: 2 seconds at the
    /// default timing. Pionex sends order changes every 250 ms.
    fn settle(&self) -> Duration {
        self.timing.max_silence / 10
    }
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

pub(super) fn spawn(config: Config, sink: Arc<dyn EventSink>) -> StreamHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let reconnect = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        let reconnect = Arc::clone(&reconnect);
        std::thread::Builder::new()
            .name("pionex-account-stream".to_owned())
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

/// What is subscribed to: the balances (`None`) or the orders of one market.
type Topic = Option<String>;

fn subscribe_message(topic: &Topic) -> String {
    match topic {
        None => json!({"op": "SUBSCRIBE", "topic": "BALANCE"}),
        Some(market) => json!({"op": "SUBSCRIBE", "topic": "ORDER", "symbol": market}),
    }
    .to_string()
}

/// The subscriptions of one connection: asked for one at a time, in order.
struct Subscriptions {
    waiting: VecDeque<Topic>,
    /// The one sent and not answered yet, and when it was sent.
    asked: Option<(Topic, Instant)>,
    last_sent: Option<Instant>,
    /// Every market asked for on this connection, refused ones included.
    markets: BTreeSet<String>,
    /// The memory's revision that `markets` was taken from.
    revision: Option<u64>,
}

impl Subscriptions {
    fn new() -> Self {
        Self {
            waiting: VecDeque::from([None]),
            asked: None,
            last_sent: None,
            markets: BTreeSet::new(),
            revision: None,
        }
    }

    /// Queues the markets the account is known to use that were not asked for yet.
    fn follow(&mut self, memory: &Memory) {
        if self.revision.replace(memory.revision()) == Some(memory.revision()) {
            return;
        }
        for market in memory.order_markets(MAX_MARKETS) {
            if self.markets.len() < MAX_MARKETS && self.markets.insert(market.clone()) {
                self.waiting.push_back(Some(market));
            }
        }
    }

    fn next(&mut self, pause: Duration) -> Option<Topic> {
        if self.asked.is_some() || self.last_sent.is_some_and(|sent| sent.elapsed() < pause) {
            return None;
        }
        let topic = self.waiting.pop_front()?;
        let now = Instant::now();
        self.asked = Some((topic.clone(), now));
        self.last_sent = Some(now);
        Some(topic)
    }

    fn all_answered(&self) -> bool {
        self.waiting.is_empty() && self.asked.is_none()
    }
}

/// One connection's dealings with the messages it gets.
struct Feed<'a> {
    memory: &'a Mutex<Memory>,
    sink: &'a dyn EventSink,
    settle: Duration,
    subscriptions: Subscriptions,
    /// The last message of each market: Pionex repeats it every few seconds.
    last: HashMap<String, Value>,
    /// When an order message last came.
    order_seen: Option<Instant>,
    /// What is frozen changed, and nothing explained it yet.
    unexplained: Option<Instant>,
    /// Pionex's time when this connection began.
    since_ms: i64,
    /// An order ended in a way its message does not tell.
    unclear: bool,
}

fn session(
    config: &Config,
    scrubber: &Scrubber,
    sink: &dyn EventSink,
    stop: &AtomicBool,
    reconnect: &AtomicBool,
    backoff: &mut Backoff,
) -> Ended {
    let (query, signature) = config.signer.stream_query(config.api.server_now_ms());
    scrubber.learn(&signature);
    let url = format!("{}?{query}", config.url);
    let (mut socket, route) =
        match ws::connect(&url, config.timing.read_timeout, config.network.as_ref()) {
            Ok(connected) => connected,
            // Pionex answers a sign-in it does not accept like any other request: HTTP 200.
            Err(error) if error.contains("HTTP error: 200") => {
                return Ended::Failed(
                    "Pionex refused the sign-in to the account stream".to_owned(),
                );
            }
            Err(error) => return Ended::Failed(format!("could not connect: {error}")),
        };
    let silence = config.timing.max_silence * 3;
    let mut health = Health::new(silence)
        .with_ping(Duration::from_secs(24 * 3600), silence)
        .watch_route(Arc::clone(&config.network), &url, route);
    let mut feed = Feed {
        memory: &config.memory,
        sink,
        settle: config.settle(),
        subscriptions: Subscriptions::new(),
        last: HashMap::new(),
        order_seen: None,
        unexplained: None,
        since_ms: config.api.server_now_ms(),
        unclear: false,
    };
    let mut live = false;
    // The last read of the open orders whose rest was asked for.
    let mut rounds = 0;
    // Whether every subscription asked for so far has been answered.
    let mut settled = false;
    loop {
        if stop.load(Ordering::Acquire) {
            let _ = socket.close(None);
            return Ended::Stopped;
        }
        if reconnect.swap(false, Ordering::AcqRel) {
            let _ = socket.close(None);
            return Ended::Reconnect;
        }
        feed.subscriptions.follow(&lock(&config.memory));
        if let Some(topic) = feed.subscriptions.next(config.pause()) {
            settled = false;
            if let Err(error) = send(&mut socket, subscribe_message(&topic)) {
                return error;
            }
        }
        if feed
            .subscriptions
            .asked
            .as_ref()
            .is_some_and(|(_, sent)| sent.elapsed() > silence)
        {
            return Ended::Failed("the server did not answer a subscription".to_owned());
        }
        if !settled && feed.subscriptions.all_answered() {
            settled = true;
            if live {
                // A market followed only now: what it did before was not reported.
                sink.event(StreamEvent::Gap);
            } else {
                live = true;
                backoff.reset();
                // What happened while there was no stream may be in any market.
                lock(&config.memory).look_again();
                sink.event(StreamEvent::Connected);
            }
        }
        if live {
            // The runtime takes a gap for "connected", so none is sent before.
            let moved = feed.moved_elsewhere();
            let mut again = std::mem::take(&mut feed.unclear) || moved;
            {
                let mut memory = lock(&config.memory);
                if moved {
                    memory.look_again();
                }
                // A read takes a few markets, so that an order or a cancel is not held up by it:
                // the rest is asked for in further ones.
                if rounds != memory.rounds() {
                    rounds = memory.rounds();
                    again |= memory.more_to_ask();
                }
            }
            if again {
                sink.event(StreamEvent::Gap);
            }
        }
        let message = match health.read(&mut socket) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(error) => return Ended::Failed(format!("the connection failed: {error}")),
        };
        let bytes = match &message {
            Message::Binary(bytes) => &bytes[..],
            Message::Text(text) => text.as_str().as_bytes(),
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
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        match feed.handle(&value) {
            Handled::Done => {}
            Handled::Ping => {
                let pong = json!({"op": "PONG", "timestamp": value["timestamp"]});
                if let Err(error) = send(&mut socket, pong.to_string()) {
                    return error;
                }
            }
            Handled::Failed(reason) => return Ended::Failed(reason),
        }
    }
}

fn send(socket: &mut Socket, text: String) -> Result<(), Ended> {
    socket
        .send(Message::text(text))
        .map_err(|error| Ended::Failed(format!("the connection failed: {error}")))
}

#[derive(Debug, Eq, PartialEq)]
enum Handled {
    Done,
    /// The server's heartbeat, to be answered.
    Ping,
    Failed(String),
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn refusal(what: &str, message: &Value) -> String {
    [text_of(message, "code"), text_of(message, "message")]
        .into_iter()
        .filter(|part| !part.is_empty())
        .fold(what.to_owned(), |text, part| format!("{text}: {part}"))
}

impl Feed<'_> {
    /// One message from the server.
    fn handle(&mut self, message: &Value) -> Handled {
        match text_of(message, "op") {
            "PING" => return Handled::Ping,
            "CLOSE" => {
                return Handled::Failed(refusal("the server is closing the connection", message));
            }
            _ => {}
        }
        match text_of(message, "type") {
            "SUBSCRIBED" => {
                let answers = |topic: &Topic| match topic {
                    None => text_of(message, "topic") == "BALANCE",
                    Some(market) => {
                        text_of(message, "topic") == "ORDER" && text_of(message, "symbol") == market
                    }
                };
                self.subscriptions
                    .asked
                    .take_if(|(topic, _)| answers(topic));
                return Handled::Done;
            }
            "ERROR" => {
                return match self.subscriptions.asked.take() {
                    // One market that is not followed is still read with the rest of the account.
                    Some((Some(_), _)) => Handled::Done,
                    Some((None, _)) => Handled::Failed(refusal(
                        "the subscription to the account's balances failed",
                        message,
                    )),
                    None => Handled::Failed(refusal("the server reported an error", message)),
                };
            }
            _ => {}
        }
        let Some(data) = message.get("data") else {
            return Handled::Done;
        };
        match text_of(message, "topic") {
            "BALANCE" => self.balances(data),
            "ORDER" => self.orders(text_of(message, "symbol"), data),
            _ => {}
        }
        Handled::Done
    }

    fn balances(&mut self, data: &Value) {
        let rows: Vec<BalanceDto> = list_of(data, "balances")
            .map(|rows| read_rows(rows))
            .unwrap_or_default();
        let moved = lock(self.memory).update_balances(&rows);
        let explained = self
            .order_seen
            .is_some_and(|seen| seen.elapsed() < self.settle);
        if moved && !explained {
            self.unexplained.get_or_insert_with(Instant::now);
        }
    }

    /// Whether what is frozen changed a while ago and no order message has explained it. Says so
    /// once.
    fn moved_elsewhere(&mut self) -> bool {
        self.unexplained
            .take_if(|since| since.elapsed() >= self.settle)
            .is_some()
    }

    fn orders(&mut self, market: &str, data: &Value) {
        if self.last.get(market) == Some(data) {
            return;
        }
        self.last.insert(market.to_owned(), data.clone());
        let rows = match data {
            Value::Array(rows) => rows.as_slice(),
            one => std::slice::from_ref(one),
        };
        // Pionex also sends a market's last order when it is only idle: one that has not changed
        // since this connection began is what there was, and no news.
        let (mut news, mut known) = (Vec::new(), Vec::new());
        let mut unclear = false;
        {
            let mut memory = lock(self.memory);
            for mut dto in read_rows::<OrderDto>(rows) {
                if dto.symbol.is_empty() {
                    market.clone_into(&mut dto.symbol);
                }
                let step = memory.rules(&dto.symbol).map(|rules| rules.base_step);
                let Some(order) = live_order(&dto, step) else {
                    continue;
                };
                memory.note_order(&order);
                let new = order.updated_ms.is_some_and(|at| at >= self.since_ms);
                if order.status == OrderStatus::Unknown {
                    unclear |= new;
                } else if new {
                    news.push(order);
                } else {
                    known.push(order);
                }
            }
        }
        if !news.is_empty() || unclear {
            self.order_seen = Some(Instant::now());
            self.unexplained = None;
        }
        self.unclear |= unclear;
        for (orders, snapshot) in [(known, true), (news, false)] {
            if !orders.is_empty() {
                self.sink.event(StreamEvent::Orders { orders, snapshot });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    impl Collect {
        fn take(&self) -> Vec<StreamEvent> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    fn feed<'a>(memory: &'a Mutex<Memory>, sink: &'a Collect) -> Feed<'a> {
        Feed {
            memory,
            sink,
            settle: Duration::from_millis(30),
            subscriptions: Subscriptions::new(),
            last: HashMap::new(),
            order_seen: None,
            unexplained: None,
            since_ms: 1_700_000_000_000,
            unclear: false,
        }
    }

    fn order(status: &str, filled: &str) -> Value {
        json!({"topic": "ORDER", "symbol": "BTC_USDT", "timestamp": 1_797_949_790_999_i64,
            "data": {"orderId": 42, "symbol": "BTC_USDT", "type": "LIMIT", "side": "BUY",
                "price": "90000", "size": "0.001", "filledSize": filled, "filledAmount": "36",
                "fee": "0", "feeCoin": "BTC", "status": status, "IOC": false,
                "clientOrderId": "c-1", "createTime": 1_797_949_790_285_i64,
                "updateTime": 1_797_949_790_999_i64}})
    }

    fn balance(frozen: &str) -> Value {
        json!({"topic": "BALANCE", "timestamp": 1, "data": {"balances": [
            {"coin": "USDT", "free": "100", "frozen": frozen}], "timestamp": 1}})
    }

    #[test]
    fn an_order_message_becomes_an_order_and_its_repeat_nothing() {
        let (memory, sink) = (Mutex::default(), Collect::default());
        let mut feed = feed(&memory, &sink);
        assert_eq!(feed.handle(&order("OPEN", "0.0004")), Handled::Done);
        let events = sink.take();
        let [StreamEvent::Orders { orders, snapshot }] = &events[..] else {
            panic!("one order event: {events:?}");
        };
        assert!(!snapshot);
        assert_eq!(orders[0].id.as_str(), "BTC_USDT:42");
        assert_eq!(orders[0].status, OrderStatus::Open);
        assert_eq!(orders[0].filled_size.to_string(), "0.0004");
        // The market is one the account uses from here on.
        assert_eq!(lock(&memory).order_markets(9), ["BTC_USDT"]);
        // Pionex says it again every few seconds, with a new time of its own.
        let mut again = order("OPEN", "0.0004");
        again["timestamp"] = json!(1_797_949_795_999_i64);
        feed.handle(&again);
        assert!(sink.take().is_empty());
        feed.handle(&order("CLOSED", "0.001"));
        assert_eq!(sink.take().len(), 1);
    }

    #[test]
    fn a_market_buy_whose_end_is_unclear_is_read_again() {
        let (memory, sink) = (Mutex::default(), Collect::default());
        let mut message = order("CLOSED", "0.0004");
        message["data"]["type"] = json!("MARKET");
        message["data"]["size"] = json!("");
        let mut feed = feed(&memory, &sink);
        feed.handle(&message);
        // The session says so once it is connected.
        assert!(feed.unclear && sink.take().is_empty());
    }

    #[test]
    fn a_market_s_last_order_from_before_the_connection_is_no_news() {
        let (memory, sink) = (Mutex::default(), Collect::default());
        let mut feed = feed(&memory, &sink);
        feed.since_ms = 1_797_949_791_000;
        feed.handle(&order("CLOSED", "0.001"));
        let mut later = order("CLOSED", "0.001");
        later["data"]["orderId"] = json!(43);
        later["data"]["updateTime"] = json!(1_797_949_791_000_i64);
        feed.handle(&later);
        let snapshots: Vec<bool> = sink
            .take()
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Orders { snapshot, .. } => Some(*snapshot),
                _ => None,
            })
            .collect();
        assert_eq!(snapshots, [true, false]);
    }

    #[test]
    fn frozen_money_that_no_order_explains_is_a_gap_once() {
        let (memory, sink) = (Mutex::default(), Collect::default());
        let mut feed = feed(&memory, &sink);
        let wait = || std::thread::sleep(Duration::from_millis(40));
        feed.handle(&balance("0"));
        wait();
        assert!(!feed.moved_elsewhere(), "nothing is frozen");
        feed.handle(&balance("50"));
        assert!(!feed.moved_elsewhere(), "an order message may follow");
        wait();
        assert!(feed.moved_elsewhere());
        assert!(!feed.moved_elsewhere());
        // An order in a followed market is the explanation, before or after.
        feed.handle(&balance("60"));
        feed.handle(&order("OPEN", "0"));
        feed.handle(&balance("70"));
        wait();
        assert!(!feed.moved_elsewhere());
    }

    #[test]
    fn markets_are_followed_one_at_a_time_and_a_refused_one_is_skipped() {
        let (memory, sink) = (Mutex::new(Memory::default()), Collect::default());
        let mut feed = feed(&memory, &sink);
        lock(&memory).saw_order_in("BTC_USDT", 1);
        feed.subscriptions.follow(&lock(&memory));
        assert_eq!(feed.subscriptions.next(Duration::ZERO), Some(None));
        assert_eq!(
            feed.subscriptions.next(Duration::ZERO),
            None,
            "not before the first is answered"
        );
        feed.handle(&json!({"type": "SUBSCRIBED", "topic": "BALANCE"}));
        assert!(!feed.subscriptions.all_answered());
        assert_eq!(
            feed.subscriptions.next(Duration::ZERO),
            Some(Some("BTC_USDT".to_owned()))
        );
        // The answer to something else is not the answer to this.
        feed.handle(&json!({"type": "SUBSCRIBED", "topic": "ORDER", "symbol": "ETH_USDT"}));
        assert!(!feed.subscriptions.all_answered());
        let refused = json!({"type": "ERROR", "code": "INVALID_SYMBOL", "message": "symbol error"});
        assert_eq!(feed.handle(&refused), Handled::Done);
        assert!(feed.subscriptions.all_answered());
        // It is not asked for again on this connection, and a new market is.
        lock(&memory).saw_order_in("BTC_USDT", 1);
        lock(&memory).saw_order_in("ETH_USDT", 1);
        feed.subscriptions.follow(&lock(&memory));
        assert_eq!(
            feed.subscriptions.next(Duration::ZERO),
            Some(Some("ETH_USDT".to_owned()))
        );
    }

    #[test]
    fn a_heartbeat_is_answered_and_a_refusal_ends_the_session() {
        let (memory, sink) = (Mutex::default(), Collect::default());
        let mut feed = feed(&memory, &sink);
        assert_eq!(
            feed.handle(&json!({"op": "PING", "timestamp": 1})),
            Handled::Ping
        );
        let closing = json!({"op": "CLOSE", "timestamp": 1});
        assert!(matches!(feed.handle(&closing), Handled::Failed(_)));
        // As the live service refuses a topic.
        let error = serde_json::from_str(include_str!("fixtures/ws_invalid_topic.json")).unwrap();
        feed.subscriptions.next(Duration::ZERO);
        let Handled::Failed(reason) = feed.handle(&error) else {
            panic!("no balances, no stream");
        };
        assert!(reason.contains("INVALID_TOPIC"), "{reason}");
        assert!(sink.take().is_empty());
    }

    #[test]
    fn a_reason_carries_no_key_and_is_cut() {
        let scrubber = Scrubber::new(["super-secret-key"]);
        scrubber.learn("0123456789abcdef");
        let shown = safe_reason(
            &scrubber,
            &format!("super-secret-key\n0123456789abcdef {}", "x".repeat(400)),
        );
        assert!(!shown.contains("super-secret-key") && !shown.contains("0123456789abcdef"));
        assert!(shown.chars().count() <= REASON_LIMIT + 1);
    }
}
