//! Kraken's account stream: the `executions` channel of the authenticated WebSocket API v2.
//!
//! Host `wss://ws-auth.kraken.com/v2`. Each connection first gets a **token** from the REST API
//! (`GetWebSocketsToken`, valid for fifteen minutes to start a subscription), then sends
//!
//! ```text
//! {"method":"subscribe","params":{"channel":"executions","token":"…","snap_orders":true,"snap_trades":false}}
//! ```
//!
//! and is acknowledged with `{"method":"subscribe","success":true,"result":{…}}`. Right after, a
//! `snapshot` message lists the account's open orders, and every change after that arrives as an
//! `update`. The token is a credential: it never leaves this module except inside that message, and
//! it is removed from every text that is shown.
//!
//! **Updates are partial.** An event carries only what changed (a `new` event has a status and an
//! id and nothing else; a `trade` event has the quantities of that fill and not the order's price).
//! So this module keeps what it has learned about each order on this connection and merges every
//! event into it; an order that is not known completely is not reported from here, and a
//! [`StreamEvent::Gap`] makes the runtime read it. Amounts arrive as JSON *numbers*, which are
//! quoted before they are parsed so that no price passes through a float.
//!
//! Kraken sends `{"channel":"heartbeat"}` about once a second after the first subscription, and
//! documents no deadline for it. The socket is considered dead after the configured silence (the
//! same figure every adapter uses) without any message.
//!
//! Text that came from the server or the network is made safe to show before it leaves this
//! module: credentials removed, control characters dropped, cut short.

use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;

use super::api::Api;
use super::mapping::{common_asset, normalise_client_id, symbol_of};
use super::wire::{WsToken, parse_decimal, parse_rfc3339_ms, quote_numbers};
use crate::adapter::{StreamHandle, StreamTiming};
use crate::model::events::{EventSink, StreamEvent};
use crate::model::types::{
    ClientOrderId, LiveOrder, OrderId, OrderSize, OrderStatus, OrderType, ProductId, Side,
    StopDirection, TimeInForce,
};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::ws::{self, Backoff, Health};

pub(super) const WS_URL: &str = "wss://ws-auth.kraken.com/v2";

/// The longest reason that is shown for a dropped connection.
const REASON_LIMIT: usize = 200;
/// How many orders are remembered on one connection.
const MAX_ORDERS: usize = 5000;
/// How many trade ids per order are remembered, so a repeated trade event is not counted twice.
const MAX_EXECS: usize = 500;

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
    /// The credentials, for scrubbing; the token of each connection is added to them.
    pub secrets: Vec<String>,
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
            .name("kraken-user-stream".to_owned())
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
            Ended::Failed(scrubber, reason) => {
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
    /// With the scrubber that knows this connection's token.
    Failed(Scrubber, String),
}

/// The id of the next request on a socket.
static REQUEST: AtomicU64 = AtomicU64::new(1);

pub(super) fn subscribe_message(token: &str, id: u64) -> String {
    json!({
        "method": "subscribe",
        "params": {
            "channel": "executions",
            "token": token,
            "snap_orders": true,
            // Past trades would arrive as events of orders this connection knows nothing else
            // about, and an order is built from what is known of it.
            "snap_trades": false,
        },
        "req_id": id,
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
    let base = Scrubber::new(config.secrets.iter().map(String::as_str));
    // A token per connection: Kraken lets a token start a subscription once it is made.
    let token: WsToken = match config
        .api
        .read("GetWebSocketsToken", &[])
        .and_then(|value| {
            serde_json::from_value::<WsToken>(value).map_err(|_| {
                crate::error::BrokerError::new(
                    crate::error::ErrorKind::Invalid,
                    "Kraken sent a WebSocket token that could not be read.",
                )
            })
        }) {
        Ok(token) if !token.token.is_empty() => token,
        Ok(_) => {
            return Ended::Failed(base, "Kraken sent no WebSocket token".to_owned());
        }
        Err(error) => {
            return Ended::Failed(base, format!("could not get a WebSocket token: {error}"));
        }
    };
    let scrubber = Scrubber::new(
        config
            .secrets
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(token.token.as_str())),
    );
    let (mut socket, route) = match ws::connect(
        &config.url,
        config.timing.read_timeout,
        config.network.as_ref(),
    ) {
        Ok(connected) => connected,
        Err(error) => return Ended::Failed(scrubber, format!("could not connect: {error}")),
    };
    let id = REQUEST.fetch_add(1, Ordering::Relaxed);
    if let Err(error) = socket.send(Message::text(subscribe_message(&token.token, id))) {
        return Ended::Failed(scrubber, format!("could not subscribe: {error}"));
    }
    let silence = config.timing.max_silence;
    let mut health = Health::new(silence)
        .with_ping(silence / 2, silence / 2)
        .watch_route(Arc::clone(&config.network), &config.url, route);
    let subscribe_deadline = Instant::now() + silence;
    let mut subscribed = false;
    let mut book = ExecutionBook::default();
    // When anything last arrived and when we last asked Kraken to answer, for `keep_alive`.
    let mut heard = Instant::now();
    let mut asked = heard;
    loop {
        if stop.load(Ordering::Acquire) {
            let _ = socket.close(None);
            return Ended::Stopped;
        }
        if reconnect.swap(false, Ordering::AcqRel) {
            let _ = socket.close(None);
            return Ended::Reconnect;
        }
        if !subscribed && Instant::now() >= subscribe_deadline {
            return Ended::Failed(
                scrubber,
                "the server did not answer the subscription".to_owned(),
            );
        }
        if let Err(error) = keep_alive(&mut socket, silence, heard, &mut asked) {
            return Ended::Failed(scrubber, format!("the connection failed: {error}"));
        }
        let message = match health.read(&mut socket) {
            Ok(Some(message)) => {
                heard = Instant::now();
                message
            }
            Ok(None) => continue,
            Err(error) => {
                return Ended::Failed(scrubber, format!("the connection failed: {error}"));
            }
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => {
                return Ended::Failed(scrubber, "the server closed the connection".to_owned());
            }
            _ => continue,
        };
        // Numbers are made text before anything reads them as a float.
        let Ok(value) = serde_json::from_str::<Value>(&quote_numbers(text.as_str())) else {
            continue;
        };
        match handle(&value, &mut book, sink) {
            Handled::Subscribed if !subscribed => {
                subscribed = true;
                backoff.reset();
                sink.event(StreamEvent::Connected);
            }
            Handled::Failed(reason) => return Ended::Failed(scrubber, reason),
            Handled::Subscribed | Handled::Done => {}
        }
    }
}

/// Asks Kraken to answer, so that a quiet account is not taken for a dead connection.
///
/// Kraken sends `heartbeat` messages about once a second on a *public* subscription, but nothing
/// says it does so on the private `executions` channel, and a connection that has only made the
/// subscription has none (seen: forty quiet seconds on `ws-auth` with nothing after `status`).
/// Its own `{"method":"ping"}` is answered with `{"method":"pong"}` there (seen), so a ping after
/// half the silence limit makes the answer the proof of life, whatever the heartbeats do.
fn keep_alive(
    socket: &mut crate::ws::Socket,
    silence: Duration,
    heard: Instant,
    asked: &mut Instant,
) -> Result<(), tungstenite::Error> {
    let now = Instant::now();
    let half = silence / 2;
    if now.duration_since(heard) >= half && now.duration_since(*asked) >= half {
        *asked = now;
        let id = REQUEST.fetch_add(1, Ordering::Relaxed);
        socket.send(Message::text(
            json!({"method": "ping", "req_id": id}).to_string(),
        ))?;
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum Handled {
    /// The answer to our subscription: it was accepted.
    Subscribed,
    Done,
    Failed(String),
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// One message from the server.
fn handle(message: &Value, book: &mut ExecutionBook, sink: &dyn EventSink) -> Handled {
    if message.get("method").and_then(Value::as_str) == Some("subscribe") {
        // Numbers were quoted, so booleans are the only non-text values left.
        if message.get("success").and_then(Value::as_bool) == Some(true) {
            return Handled::Subscribed;
        }
        let reason = text_of(message, "error");
        return Handled::Failed(format!(
            "the server refused the subscription: {}",
            if reason.is_empty() {
                "no reason given"
            } else {
                reason
            }
        ));
    }
    if text_of(message, "channel") != "executions" {
        // Heartbeats, status messages and answers to other requests.
        return Handled::Done;
    }
    let snapshot = text_of(message, "type") == "snapshot";
    let Some(items) = message.get("data").and_then(Value::as_array) else {
        return Handled::Done;
    };
    let applied = book.apply(items);
    if !applied.orders.is_empty() {
        sink.event(StreamEvent::Orders {
            orders: applied.orders,
            snapshot,
        });
    }
    if applied.incomplete {
        // Something happened to an order this connection was never told the whole of.
        sink.event(StreamEvent::Gap);
    }
    Handled::Done
}

/// What one batch of events came to.
#[derive(Default)]
struct Applied {
    orders: Vec<LiveOrder>,
    /// An event concerned an order that is not known completely.
    incomplete: bool,
}

/// Everything learned about one order from the stream.
#[derive(Clone, Default)]
struct OrderState {
    cl_ord_id: String,
    symbol: String,
    side: Option<Side>,
    kind: String,
    qty: Option<Decimal>,
    /// A market order sized in the quote asset (`cash_order_qty`) has this instead of `qty`.
    cash_qty: Option<Decimal>,
    limit_price: Option<Decimal>,
    stop_price: Option<Decimal>,
    triggered: bool,
    tif: String,
    post_only: bool,
    status: Option<OrderStatus>,
    cum_qty: Decimal,
    cum_cost: Decimal,
    avg_price: Option<Decimal>,
    fees: Decimal,
    created_ms: Option<i64>,
    updated_ms: Option<i64>,
    reason: Option<String>,
    executions: HashSet<String>,
}

fn dec(item: &Value, key: &str) -> Option<Decimal> {
    item.get(key)
        .and_then(Value::as_str)
        .and_then(parse_decimal)
}

fn status_of(text: &str, filled: Decimal) -> Option<OrderStatus> {
    Some(match text {
        "pending_new" => OrderStatus::Pending,
        "new" | "partially_filled" => OrderStatus::Open,
        // An order reported filled with nothing filled is not believed to be.
        "filled" if filled > Decimal::ZERO => OrderStatus::Filled,
        "filled" => OrderStatus::Unknown,
        "canceled" | "cancelled" => OrderStatus::Cancelled,
        "expired" => OrderStatus::Expired,
        _ => return None,
    })
}

impl OrderState {
    fn merge(&mut self, item: &Value) {
        let text = |key: &str| {
            Some(text_of(item, key))
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        if let Some(value) = text("cl_ord_id") {
            self.cl_ord_id = value;
        }
        if let Some(value) = text("symbol") {
            self.symbol = value;
        }
        if let Some(value) = text("order_type") {
            self.kind = value;
        }
        if let Some(value) = text("time_in_force") {
            self.tif = value;
        }
        match text_of(item, "side") {
            "buy" => self.side = Some(Side::Buy),
            "sell" => self.side = Some(Side::Sell),
            _ => {}
        }
        if let Some(value) = dec(item, "order_qty") {
            self.qty = Some(value);
        }
        if let Some(value) = dec(item, "cash_order_qty") {
            self.cash_qty = Some(value);
        }
        if let Some(value) = dec(item, "limit_price") {
            self.limit_price = Some(value);
        }
        // Fills only accumulate: an event that arrives late must not take back what a later one
        // already reported.
        if let Some(value) = dec(item, "cum_qty") {
            self.cum_qty = self.cum_qty.max(value);
        }
        if let Some(value) = dec(item, "cum_cost") {
            self.cum_cost = self.cum_cost.max(value);
        }
        if let Some(value) = dec(item, "avg_price").filter(|v| *v > Decimal::ZERO) {
            self.avg_price = Some(value);
        }
        if let Some(post_only) = item.get("post_only").and_then(Value::as_bool) {
            self.post_only = post_only;
        }
        if let Some(triggers) = item.get("triggers") {
            if let Some(price) = dec(triggers, "price").filter(|v| *v > Decimal::ZERO) {
                self.stop_price = Some(price);
            }
            match text_of(triggers, "status") {
                "triggered" => self.triggered = true,
                "untriggered" => self.triggered = false,
                _ => {}
            }
        }
        // A finished order stays finished.
        if let Some(status) = status_of(text_of(item, "order_status"), self.cum_qty)
            && !self.status.is_some_and(OrderStatus::is_terminal)
        {
            self.status = Some(status);
        }
        if let Some(reason) = text("reason") {
            self.reason = super::mapping::reason_text(&reason);
        }
        let when = parse_rfc3339_ms(text_of(item, "timestamp"));
        if let Some(when) = when {
            self.updated_ms = Some(self.updated_ms.map_or(when, |old| old.max(when)));
            if matches!(text_of(item, "exec_type"), "pending_new" | "new")
                && self.created_ms.is_none()
            {
                self.created_ms = Some(when);
            }
        }
        if text_of(item, "exec_type") == "trade" {
            self.add_trade_fees(item, when);
        }
    }

    /// The fees of one trade are added once, whatever number of times the event is repeated.
    fn add_trade_fees(&mut self, item: &Value, when: Option<i64>) {
        let key = {
            let id = text_of(item, "exec_id");
            if id.is_empty() {
                format!(
                    "{}|{}|{}",
                    when.unwrap_or_default(),
                    text_of(item, "last_qty"),
                    text_of(item, "last_price")
                )
            } else {
                id.to_owned()
            }
        };
        if self.executions.len() >= MAX_EXECS || !self.executions.insert(key) {
            return;
        }
        let quote = symbol_of(&self.symbol)
            .and_then(|s| s.split_once('/').map(|(_, q)| q.to_owned()))
            .unwrap_or_default();
        let price = dec(item, "last_price");
        for fee in item
            .get("fees")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(amount) = dec(fee, "qty") else {
                continue;
            };
            if common_asset(text_of(fee, "asset")).as_deref() == Some(quote.as_str()) {
                self.fees = self.fees.checked_add(amount).unwrap_or(self.fees);
            } else if let Some(price) = price {
                // A fee in the asset bought is turned into the quote asset at the trade's own
                // price: an approximation, until the order is read again.
                if let Some(converted) = amount.checked_mul(price) {
                    self.fees = self.fees.checked_add(converted).unwrap_or(self.fees);
                }
            }
        }
    }

    /// The order, when everything an order needs is known.
    fn to_order(&self, id: &str) -> Option<LiveOrder> {
        let side = self.side?;
        let status = self.status?;
        let size = match (self.qty, self.cash_qty) {
            (Some(qty), _) if qty > Decimal::ZERO => OrderSize::Base(qty),
            (None, Some(cash)) if cash > Decimal::ZERO => OrderSize::Quote(cash),
            _ => return None,
        };
        let (order_type, limit_price, stop_price) = match self.kind.as_str() {
            "market" => (OrderType::Market, None, None),
            "limit" => (OrderType::Limit, Some(self.limit_price?), None),
            "stop-loss-limit" | "take-profit-limit" => (
                OrderType::StopLimit,
                Some(self.limit_price?),
                Some(self.stop_price?),
            ),
            _ => (OrderType::Other, self.limit_price, self.stop_price),
        };
        if self.symbol.is_empty() {
            return None;
        }
        let product = symbol_of(&self.symbol).unwrap_or_else(|| self.symbol.clone());
        let tif = match (order_type, self.tif.to_ascii_lowercase().as_str()) {
            (OrderType::Market, _) => None,
            (_, "gtc" | "") => Some(TimeInForce::GoodTilCancelled),
            (_, "ioc") => Some(TimeInForce::ImmediateOrCancel),
            (_, "fok") => Some(TimeInForce::FillOrKill),
            // A good-til-date order's end is not in these events; the order is read instead.
            _ => None,
        };
        let stop_direction = match (self.kind.as_str(), side) {
            ("stop-loss-limit", Side::Sell) | ("take-profit-limit", Side::Buy) => {
                Some(StopDirection::Down)
            }
            ("stop-loss-limit", Side::Buy) | ("take-profit-limit", Side::Sell) => {
                Some(StopDirection::Up)
            }
            _ => None,
        };
        let average_price = self.avg_price.or_else(|| {
            (self.cum_qty > Decimal::ZERO)
                .then(|| self.cum_cost.checked_div(self.cum_qty))
                .flatten()
        });
        Some(LiveOrder {
            id: OrderId::new(id),
            client_id: (!self.cl_ord_id.is_empty())
                .then(|| ClientOrderId::new(normalise_client_id(&self.cl_ord_id))),
            product: ProductId::new(product),
            side,
            order_type,
            status,
            tif,
            size: Some(size),
            limit_price,
            stop_price,
            stop_direction,
            post_only: self.post_only,
            filled_size: self.cum_qty,
            filled_value: self.cum_cost,
            average_price,
            fees: self.fees,
            created_ms: self.created_ms,
            updated_ms: self.updated_ms,
            reason: self.reason.clone(),
            acts_on: Default::default(),
            stop_triggered: order_type == OrderType::StopLimit
                && (self.triggered || self.cum_qty > Decimal::ZERO),
        })
    }
}

/// What this connection has learned about each order.
#[derive(Default)]
struct ExecutionBook {
    orders: HashMap<String, OrderState>,
}

impl ExecutionBook {
    fn apply(&mut self, items: &[Value]) -> Applied {
        let mut applied = Applied::default();
        // The last state of each order in this batch is the one reported.
        let mut touched: Vec<String> = Vec::new();
        for item in items {
            let id = text_of(item, "order_id");
            if id.is_empty() {
                continue;
            }
            if self.orders.len() >= MAX_ORDERS && !self.orders.contains_key(id) {
                self.forget_finished();
            }
            self.orders.entry(id.to_owned()).or_default().merge(item);
            if !touched.iter().any(|t| t == id) {
                touched.push(id.to_owned());
            }
        }
        for id in touched {
            match self.orders.get(&id).and_then(|state| state.to_order(&id)) {
                Some(order) => applied.orders.push(order),
                None => applied.incomplete = true,
            }
        }
        applied
    }

    fn forget_finished(&mut self) {
        self.orders
            .retain(|_, state| !state.status.is_some_and(|status| status.is_terminal()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<StreamEvent>>);
    impl EventSink for Collect {
        fn event(&self, event: StreamEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn message(kind: &str, items: Value) -> Value {
        // As the connection sees it: numbers already quoted.
        let text = json!({"channel": "executions", "type": kind, "data": items}).to_string();
        serde_json::from_str(&quote_numbers(&text)).unwrap()
    }

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn full(id: &str) -> Value {
        json!({"order_id": id, "cl_ord_id": "0f8fad5bd9cb469fa16570867728950e", "symbol": "BTC/USD",
            "side": "buy", "order_type": "limit", "order_qty": 0.001, "limit_price": 90000.1,
            "time_in_force": "gtc", "order_status": "new", "exec_type": "new",
            "cum_qty": 0, "timestamp": "2026-12-13T10:00:00.250000Z"})
    }

    fn orders(book: &mut ExecutionBook, kind: &str, items: Value) -> (Vec<LiveOrder>, bool) {
        let sink = Collect::default();
        let mut book_ref = std::mem::take(book);
        let handled = handle(&message(kind, items), &mut book_ref, &sink);
        *book = book_ref;
        assert_eq!(handled, Handled::Done);
        let mut found = Vec::new();
        let mut gap = false;
        for event in sink.0.lock().unwrap().iter() {
            match event {
                StreamEvent::Orders { orders, .. } => found.extend(orders.clone()),
                StreamEvent::Gap => gap = true,
                _ => {}
            }
        }
        (found, gap)
    }

    #[test]
    fn a_full_order_is_reported_in_common_names_with_its_exact_digits() {
        let mut book = ExecutionBook::default();
        let (found, gap) = orders(&mut book, "snapshot", json!([full("O1")]));
        assert!(!gap);
        let order = &found[0];
        assert_eq!(order.id.as_str(), "O1");
        assert_eq!(order.product.as_str(), "BTC/USD");
        assert_eq!(order.limit_price, Some(d("90000.1")));
        assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(
            order.client_id.as_ref().map(ClientOrderId::as_str),
            Some("0f8fad5b-d9cb-469f-a165-70867728950e"),
            "a UUID is put into the form this crate writes"
        );
        assert_eq!(order.created_ms, Some(1_797_156_000_250));
    }

    /// The three messages Kraken's `executions` page shows for one order, with its figures
    /// (rebuilt from the page's field lists: the page was read as text, not downloaded as JSON).
    /// Notable in them: `pending_new` carries no `cl_ord_id` and no `cum_qty`; `new` carries almost
    /// nothing; and the trade says `partially_filled` although `cum_qty` equals `order_qty`.
    #[test]
    fn the_documented_sequence_of_one_sell_order_is_followed() {
        let mut book = ExecutionBook::default();
        let pending = json!({"order_id": "OK4GJX-KSTLS-7DZZO5", "order_userref": 3,
            "symbol": "BTC/USD", "order_qty": 0.005, "cum_cost": 0.0, "time_in_force": "GTC",
            "exec_type": "pending_new", "side": "sell", "order_type": "limit",
            "limit_price_type": "static", "limit_price": 26500.0, "stop_price": 0.0,
            "order_status": "pending_new", "fee_usd_equiv": 0.0, "fee_ccy_pref": "fciq",
            "timestamp": "2023-09-22T10:33:05.709950Z"});
        let (found, _) = orders(&mut book, "update", json!([pending]));
        assert_eq!(
            found.len(),
            1,
            "an order Kraken has accepted for checking is shown"
        );
        assert_eq!(found[0].status, OrderStatus::Pending);
        assert_eq!(found[0].size, Some(OrderSize::Base(d("0.005"))));
        assert_eq!(found[0].limit_price, Some(d("26500")));

        let live = json!({"timestamp": "2023-09-22T10:33:05.709993Z", "order_status": "new",
            "exec_type": "new", "order_userref": 3, "order_id": "OK4GJX-KSTLS-7DZZO5"});
        let (found, _) = orders(&mut book, "update", json!([live]));
        assert_eq!(found[0].status, OrderStatus::Open);
        assert_eq!(
            found[0].limit_price,
            Some(d("26500")),
            "what `new` omits is kept"
        );
        assert_eq!(found[0].product.as_str(), "BTC/USD");

        let trade = json!({"order_id": "OK4GJX-KSTLS-7DZZO5", "order_userref": 3,
            "exec_id": "TGBB7L-HT5LX-J3BZ4A", "exec_type": "trade", "trade_id": 62887576,
            "symbol": "BTC/USD", "side": "sell", "last_qty": 0.005, "last_price": 26599.9,
            "liquidity_ind": "t", "cost": 132.9995, "order_type": "limit",
            "order_status": "partially_filled", "cum_qty": 0.005, "cum_cost": 132.9995,
            "avg_price": 26599.9, "fee_usd_equiv": 0.3458,
            "fees": [{"asset": "USD", "qty": 0.3458}],
            "timestamp": "2023-09-22T10:33:05.723120Z"});
        let (found, _) = orders(&mut book, "update", json!([trade]));
        assert_eq!(found[0].filled_size, d("0.005"));
        assert_eq!(found[0].average_price, Some(d("26599.9")));
        assert_eq!(found[0].fees, d("0.3458"));
        assert_eq!(
            found[0].status,
            OrderStatus::Open,
            "not finished until Kraken says `filled`, whatever the quantity"
        );
    }

    #[test]
    fn a_partial_update_is_merged_into_what_is_known_of_the_order() {
        let mut book = ExecutionBook::default();
        orders(&mut book, "snapshot", json!([full("O1")]));
        // A trade event carries the fill and the totals, and nothing about the order.
        let trade = json!({"order_id": "O1", "exec_type": "trade", "order_status": "partially_filled",
            "exec_id": "E1", "last_qty": 0.0004, "last_price": 90000.1, "cum_qty": 0.0004,
            "cum_cost": 36.00004, "avg_price": 90000.1,
            "fees": [{"asset": "USD", "qty": 0.09}], "timestamp": "2026-12-13T10:00:01.000000Z"});
        let (found, gap) = orders(&mut book, "update", json!([trade.clone()]));
        assert!(!gap);
        let order = &found[0];
        assert_eq!(order.filled_size, d("0.0004"));
        assert_eq!(order.filled_value, d("36.00004"));
        assert_eq!(order.average_price, Some(d("90000.1")));
        assert_eq!(
            order.limit_price,
            Some(d("90000.1")),
            "still the order's price"
        );
        assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
        assert_eq!(order.fees, d("0.09"));
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.updated_ms, Some(1_797_156_001_000));
        // The same event again changes nothing, the fee included.
        let (found, _) = orders(&mut book, "update", json!([trade]));
        assert_eq!(found[0].fees, d("0.09"));
        assert_eq!(found[0].filled_size, d("0.0004"));
        // And the end.
        let filled = json!({"order_id": "O1", "exec_type": "filled", "order_status": "filled",
            "cum_qty": 0.001, "cum_cost": 90.0001, "timestamp": "2026-12-13T10:00:02.000000Z"});
        let (found, _) = orders(&mut book, "update", json!([filled]));
        assert_eq!(found[0].status, OrderStatus::Filled);
        assert_eq!(found[0].filled_size, d("0.001"));
    }

    #[test]
    fn the_amounts_are_the_digits_kraken_wrote_not_a_float() {
        let mut book = ExecutionBook::default();
        let mut item = full("O1");
        item["order_qty"] = json!(0);
        // Written out as Kraken would: more digits than a float keeps.
        let text = json!({"channel": "executions", "type": "snapshot", "data": [item]}).to_string();
        let text = text.replace("\"order_qty\":0,", "\"order_qty\":0.123456789012345678,");
        let value: Value = serde_json::from_str(&quote_numbers(&text)).unwrap();
        let sink = Collect::default();
        handle(&value, &mut book, &sink);
        let events = sink.0.lock().unwrap();
        let StreamEvent::Orders { orders, .. } = &events[0] else {
            panic!("an order");
        };
        assert_eq!(
            orders[0].size,
            Some(OrderSize::Base(d("0.123456789012345678")))
        );
    }

    #[test]
    fn what_is_not_known_completely_is_not_reported_and_asks_for_a_read() {
        let mut book = ExecutionBook::default();
        let new = json!({"order_id": "O9", "order_status": "new", "exec_type": "new",
            "timestamp": "2026-12-13T10:00:00.000000Z"});
        let (found, gap) = orders(&mut book, "update", json!([new]));
        assert!(found.is_empty());
        assert!(gap, "an order the stream was never told the whole of");
        // Learning the rest later completes it.
        let (found, gap) = orders(&mut book, "update", json!([full("O9")]));
        assert!(!gap);
        assert_eq!(found[0].id.as_str(), "O9");
    }

    #[test]
    fn a_stop_limit_needs_both_prices_and_a_market_order_none() {
        let mut book = ExecutionBook::default();
        let mut stop = full("S1");
        stop["order_type"] = json!("stop-loss-limit");
        stop["side"] = json!("sell");
        let (found, gap) = orders(&mut book, "snapshot", json!([stop.clone()]));
        assert!(found.is_empty() && gap, "no trigger price yet");
        stop["triggers"] = json!({"reference": "last", "price": 85000.0, "status": "untriggered"});
        let (found, _) = orders(&mut book, "update", json!([stop]));
        assert_eq!(found[0].order_type, OrderType::StopLimit);
        assert_eq!(found[0].stop_price, Some(d("85000")));
        assert_eq!(found[0].stop_direction, Some(StopDirection::Down));
        assert!(!found[0].stop_triggered);
        let trigger = json!({"order_id": "S1", "triggers": {"status": "triggered"},
            "order_status": "new", "exec_type": "status"});
        let (found, _) = orders(&mut book, "update", json!([trigger]));
        assert!(found[0].stop_triggered);

        let mut market = full("M1");
        market["order_type"] = json!("market");
        market.as_object_mut().unwrap().remove("limit_price");
        let (found, gap) = orders(&mut book, "update", json!([market]));
        assert!(!gap);
        assert_eq!(found[0].order_type, OrderType::Market);
        assert_eq!(found[0].tif, None);
    }

    #[test]
    fn an_old_event_never_undoes_a_newer_one() {
        let mut book = ExecutionBook::default();
        orders(&mut book, "snapshot", json!([full("O1")]));
        let fill = json!({"order_id": "O1", "exec_type": "filled", "order_status": "filled",
            "cum_qty": 0.001, "cum_cost": 90.0001});
        orders(&mut book, "update", json!([fill]));
        let stale = json!({"order_id": "O1", "exec_type": "trade", "order_status": "partially_filled",
            "exec_id": "E0", "cum_qty": 0.0004, "cum_cost": 36.0, "last_price": 90000.1});
        let (found, _) = orders(&mut book, "update", json!([stale]));
        assert_eq!(
            found[0].status,
            OrderStatus::Filled,
            "a finished order stays finished"
        );
        assert_eq!(
            found[0].filled_size,
            d("0.001"),
            "the filled amount never goes down"
        );
    }

    #[test]
    fn a_fee_in_the_asset_bought_is_turned_into_the_quote_asset_at_the_trades_price() {
        let mut book = ExecutionBook::default();
        orders(&mut book, "snapshot", json!([full("O1")]));
        let trade = json!({"order_id": "O1", "exec_type": "trade", "order_status": "partially_filled",
            "exec_id": "E1", "last_qty": 0.001, "last_price": 90000.0, "cum_qty": 0.001,
            "cum_cost": 90.0, "fees": [{"asset": "XBT", "qty": 0.000002}]});
        let (found, _) = orders(&mut book, "update", json!([trade]));
        assert_eq!(found[0].fees, d("0.18"));
    }

    #[test]
    fn other_channels_and_other_answers_are_ignored_and_a_refusal_is_not() {
        let sink = Collect::default();
        let mut book = ExecutionBook::default();
        for ignored in [
            json!({"channel": "heartbeat"}),
            json!({"channel": "status", "type": "update", "data": [{"system": "online"}]}),
            json!({"method": "pong", "success": true}),
            json!({"hello": 1}),
        ] {
            assert_eq!(
                handle(&ignored, &mut book, &sink),
                Handled::Done,
                "{ignored}"
            );
        }
        let ack =
            json!({"method": "subscribe", "success": true, "result": {"channel": "executions"}});
        assert_eq!(handle(&ack, &mut book, &sink), Handled::Subscribed);
        let refused = json!({"method": "subscribe", "success": false, "error": "EGeneral:Invalid arguments:token"});
        let Handled::Failed(reason) = handle(&refused, &mut book, &sink) else {
            panic!("a refusal");
        };
        assert!(reason.contains("Invalid arguments"), "{reason}");
        assert!(sink.0.lock().unwrap().is_empty());
    }

    /// Messages captured from the real `wss://ws-auth.kraken.com/v2` on 2026-12-14, subscribing
    /// to `executions` with a token that was not valid. The status message arrives first, with the
    /// scheduled maintenance windows; the refusal names the session.
    #[test]
    fn what_the_real_service_sent_to_a_bad_token_is_read_as_a_refusal() {
        let sink = Collect::default();
        let mut book = ExecutionBook::default();
        let status: Value = serde_json::from_str(&quote_numbers(
            r#"{"channel":"status","type":"update","data":[{"version":"2.0.10","system":"online","api_version":"v2","connection_id":8224903012735564214,"upcoming_maintenance":[{"affected_services":["spot_trading","spot_fix","spot_rest","spot_ws"],"cancel_before_utc":"2026-12-14T09:55:00.000000Z","event_id":84,"expected_end_utc":"2026-12-14T11:00:00.000000Z","expected_start_utc":"2026-12-14T10:00:00.000000Z"}]}]}"#,
        ))
        .unwrap();
        assert_eq!(handle(&status, &mut book, &sink), Handled::Done);
        let refusal: Value = serde_json::from_str(&quote_numbers(
            r#"{"channel":"executions","error":"ESession:Invalid session","method":"subscribe","status":"error","success":false,"time_in":"2026-12-14T09:07:13.153948Z","time_out":"2026-12-14T09:07:13.154646Z"}"#,
        ))
        .unwrap();
        let Handled::Failed(reason) = handle(&refusal, &mut book, &sink) else {
            panic!("the real refusal must end this connection so the next one gets a new token");
        };
        assert!(reason.contains("ESession:Invalid session"), "{reason}");
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_subscription_carries_the_token_and_asks_for_open_orders_only() {
        let message: Value = serde_json::from_str(&subscribe_message("tok", 3)).unwrap();
        assert_eq!(message["method"], "subscribe");
        assert_eq!(message["params"]["channel"], "executions");
        assert_eq!(message["params"]["token"], "tok");
        assert_eq!(message["params"]["snap_orders"], true);
        assert_eq!(message["params"]["snap_trades"], false);
        assert_eq!(message["req_id"], 3);
    }

    /// Whatever arrives on the socket, reading it must not panic, and must not invent an order:
    /// real and documented messages, cut short, with one character changed, or with a value of the
    /// wrong type, 30 000 times over (a fixed seed, so a failure repeats).
    #[test]
    fn damaged_messages_never_panic_the_reader() {
        let seeds = [
            r#"{"channel":"executions","type":"snapshot","sequence":1,"data":[{"order_id":"O1","cl_ord_id":"0f8fad5bd9cb469fa16570867728950e","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":0.001,"limit_price":90000.1,"time_in_force":"gtc","order_status":"new","exec_type":"new","cum_qty":0,"timestamp":"2026-12-13T10:00:00.250000Z"}]}"#,
            r#"{"channel":"executions","type":"update","sequence":9,"data":[{"order_id":"O1","exec_type":"trade","order_status":"partially_filled","exec_id":"E1","last_qty":0.005,"last_price":26599.9,"cum_qty":0.005,"cum_cost":132.9995,"avg_price":26599.9,"fees":[{"asset":"USD","qty":0.3458}],"triggers":{"price":85000.0,"status":"untriggered"},"timestamp":"2023-09-22T10:33:05.723120Z"}]}"#,
            r#"{"method":"subscribe","success":false,"error":"ESession:Invalid session","status":"error"}"#,
            r#"{"channel":"status","type":"update","data":[{"system":"online","upcoming_maintenance":[{"event_id":84}]}]}"#,
        ];
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let sink = Collect::default();
        let mut book = ExecutionBook::default();
        for round in 0..30_000_u32 {
            let seed = seeds[(next() % seeds.len() as u64) as usize];
            let mut bytes = seed.as_bytes().to_vec();
            match next() % 4 {
                0 => bytes.truncate((next() % bytes.len() as u64) as usize),
                1 => {
                    let at = (next() % bytes.len() as u64) as usize;
                    bytes[at] = b" {}[]\":,0-.eE9az"[(next() % 16) as usize];
                }
                2 => {
                    let at = (next() % bytes.len() as u64) as usize;
                    let end = (at + (next() % 12) as usize).min(bytes.len());
                    bytes.drain(at..end);
                }
                _ => {
                    let at = (next() % bytes.len() as u64) as usize;
                    bytes.splice(at..at, b"null".iter().copied());
                }
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if let Ok(value) = serde_json::from_str::<Value>(&quote_numbers(&text)) {
                let _ = handle(&value, &mut book, &sink);
            }
            if round % 1_000 == 0 {
                sink.0.lock().unwrap().clear();
            }
        }
    }

    /// Sequences other clients recorded from the real `executions` channel (2025 and 2026; the
    /// frames here are written out by hand to the shapes they showed, not copied). Each was once
    /// read wrongly or worth keeping: a market buy sized in the quote asset (`cash_order_qty`,
    /// which made every frame a "gap" and so a re-read of everything), an order that is `filled`
    /// with no `trade` before it, and an edit (`amended`) that carries only the new quantity.
    #[test]
    fn sequences_recorded_from_the_real_channel_are_followed() {
        // A market buy of 5 USD: no `order_qty` at all, and sparse `new` and `filled` frames.
        let mut book = ExecutionBook::default();
        let pending = json!({"order_id": "OOP3PS", "symbol": "BTC/USD", "cash_order_qty": 5.0,
            "cum_cost": 0.0, "time_in_force": "GTC", "exec_type": "pending_new", "side": "buy",
            "order_type": "market", "order_userref": 0, "limit_price": 0.0, "stop_price": 0.0,
            "order_status": "pending_new", "fee_usd_equiv": 0.0, "fee_ccy_pref": "fciq",
            "timestamp": "2025-02-12T06:51:00.856210Z"});
        let (found, gap) = orders(&mut book, "update", json!([pending]));
        assert!(!gap, "an order sized in the quote asset is a whole order");
        assert_eq!(found[0].size, Some(OrderSize::Quote(d("5"))));
        assert_eq!(found[0].order_type, OrderType::Market);
        let new = json!({"timestamp": "2025-02-12T06:51:00.856210Z", "order_status": "new",
            "exec_type": "new", "order_userref": 0, "order_id": "OOP3PS"});
        let (found, gap) = orders(&mut book, "update", json!([new]));
        assert!(!gap);
        assert_eq!(found[0].status, OrderStatus::Open);
        let trade = json!({"order_id": "OOP3PS", "order_userref": 0, "exec_id": "TEAD5R",
            "exec_type": "trade", "trade_id": 79789750, "symbol": "BTC/USD", "side": "buy",
            "last_qty": 5.218e-05, "last_price": 95815.7, "liquidity_ind": "t", "cost": 5.0,
            "order_type": "market", "order_status": "partially_filled", "cum_qty": 5.218e-05,
            "cum_cost": 5.0, "avg_price": 95822.2, "fee_usd_equiv": 0.02,
            "fees": [{"asset": "USD", "qty": 0.02}], "timestamp": "2025-02-12T06:51:00.856210Z"});
        let (found, _) = orders(&mut book, "update", json!([trade]));
        assert_eq!(
            found[0].filled_size,
            d("0.00005218"),
            "an exponent keeps its digits"
        );
        assert_eq!(found[0].fees, d("0.02"));
        let filled = json!({"timestamp": "2025-02-12T06:51:00.856210Z", "order_status": "filled",
            "exec_type": "filled", "cum_qty": 5.218e-05, "cum_cost": 5.0, "fee_usd_equiv": 0.02,
            "avg_price": 95822.2, "order_userref": 0, "order_id": "OOP3PS"});
        let (found, _) = orders(&mut book, "update", json!([filled]));
        assert_eq!(found[0].status, OrderStatus::Filled);

        // A market sell that is reported `filled` without any `trade` before it (a gap in the
        // sequence numbers): the order is filled, and its fee is not known from this frame.
        let mut book = ExecutionBook::default();
        let pending = json!({"order_id": "ONUNU3", "symbol": "BTC/USD", "order_qty": 0.00005,
            "cum_cost": 0.0, "time_in_force": "GTC", "exec_type": "pending_new", "side": "sell",
            "order_type": "market", "order_status": "pending_new",
            "timestamp": "2025-02-12T07:05:38.800000Z"});
        orders(&mut book, "update", json!([pending]));
        let filled = json!({"timestamp": "2025-02-12T07:05:38.827395Z", "order_status": "filled",
            "exec_type": "filled", "cum_qty": 5e-05, "cum_cost": 4.79315, "fee_usd_equiv": 0.01917,
            "avg_price": 95863.0, "order_userref": 0, "order_id": "ONUNU3"});
        let (found, gap) = orders(&mut book, "update", json!([filled]));
        assert!(!gap);
        assert_eq!(found[0].status, OrderStatus::Filled);
        assert_eq!(found[0].filled_size, d("0.00005"));
        assert_eq!(found[0].average_price, Some(d("95863")));

        // An edit in the book: only the new quantity is in the frame, and the same order is
        // announced again, whole, when a second subscription starts.
        let mut book = ExecutionBook::default();
        orders(&mut book, "update", json!([full("OCAP16")]));
        let amended = json!({"order_id": "OCAP16", "exec_type": "amended", "order_status": "new",
            "order_qty": 0.002, "limit_price": 90010.5, "amended": true, "reason": "User requested",
            "timestamp": "2025-02-12T07:10:00.000000Z"});
        let (found, _) = orders(&mut book, "update", json!([amended]));
        assert_eq!(found[0].size, Some(OrderSize::Base(d("0.002"))));
        assert_eq!(found[0].limit_price, Some(d("90010.5")));
        assert_eq!(found[0].status, OrderStatus::Open);
        let canceled = json!({"order_id": "OCAP16", "exec_type": "canceled",
            "order_status": "canceled", "cancel_reason": "User requested",
            "reason": "User requested", "cum_qty": 0.0, "avg_price": 0.0});
        let (found, _) = orders(&mut book, "update", json!([canceled]));
        assert_eq!(found[0].status, OrderStatus::Cancelled);
        assert_eq!(
            found[0].average_price, None,
            "an average of zero is no price"
        );
    }

    /// An order reported `filled` while nothing of it is known to have filled is not believed to be
    /// filled: it is shown as unknown, and the next read of the order says what it is.
    #[test]
    fn a_filled_report_with_nothing_filled_is_not_believed() {
        let mut book = ExecutionBook::default();
        orders(&mut book, "update", json!([full("O1")]));
        let filled = json!({"order_id": "O1", "exec_type": "filled", "order_status": "filled",
            "timestamp": "2026-12-14T10:00:00.000000Z"});
        let (found, _) = orders(&mut book, "update", json!([filled]));
        assert_eq!(found[0].status, OrderStatus::Unknown);
        assert_eq!(found[0].filled_size, Decimal::ZERO);
    }

    #[test]
    fn a_reason_is_scrubbed_flattened_and_cut() {
        let scrubber = Scrubber::new(["the-api-key", "the-ws-token"]);
        assert_eq!(
            safe_reason(&scrubber, "bad\nkey the-api-key\there the-ws-token"),
            "bad key [redacted] here [redacted]"
        );
        let long = "x".repeat(500);
        assert_eq!(
            safe_reason(&scrubber, &long).chars().count(),
            REASON_LIMIT + 1
        );
    }
}
