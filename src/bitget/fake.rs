//! A stateful stand-in for Bitget's v3 REST API and private WebSocket, for tests. It keeps orders
//! and trades, checks the key, the passphrase and the signature of every private request the way
//! Bitget documents it, and replies in the documented shapes. Behaviour switches let a test model
//! the failures that matter: an order accepted whose reply is lost, a refusal, a rate limit, a
//! revoked key, a Classic account, a clock that is off.
//!
//! The shapes are **constructed from the documentation, not captured from the live service** (the
//! public market answers and error envelopes follow what was read live).

use std::collections::VecDeque;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signer::{BitgetSigner, is_public};
use super::{FIELD_API_KEY, FIELD_PASSPHRASE, FIELD_SECRET_KEY};
use crate::adapter::{Clock, SystemClock};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, RecordedRequest, Reply};

pub const API_KEY: &str = "bg_fakeBitgetKey0123456789";
pub const SECRET_KEY: &str = "fakeBitgetSecret-ZYXWVUTSRQPONMLKJIHGFEDCBA9876543210";
pub const PASSPHRASE: &str = "fakePassphrase123";
/// The account every fake belongs to.
pub const USER_ID: &str = "7264631750";
/// The first order number: past 2^53, as Bitget's are.
const FIRST_ORDER: i64 = 1_322_441_400_976_000_000;
pub const MARKET: &str = "BTCUSDT";
const PRICE: &str = "90000.00";
/// How far a request's timestamp may be from Bitget's clock.
const WINDOW_MS: i64 = 30_000;

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(FIELD_API_KEY, API_KEY)
        .with(FIELD_SECRET_KEY, SECRET_KEY)
        .with(FIELD_PASSPHRASE, PASSPHRASE)
}

fn signer() -> BitgetSigner {
    BitgetSigner::new(API_KEY, SECRET_KEY, PASSPHRASE, Arc::new(SystemClock))
}

#[derive(Clone, Debug)]
pub struct FakeOrder {
    pub id: i64,
    pub client: String,
    pub side: String,
    pub kind: String,
    pub price: String,
    pub quantity: String,
    /// The amount to spend of a market buy.
    pub amount: String,
    pub tif: String,
    pub status: String,
    pub executed: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl FakeOrder {
    fn is_open(&self) -> bool {
        matches!(self.status.as_str(), "new" | "live" | "partially_filled")
    }
}

#[derive(Clone, Debug)]
pub struct FakeTrade {
    pub id: i64,
    pub order_id: i64,
    pub side: String,
    pub quantity: String,
    pub fee_coin: String,
    pub time_ms: i64,
}

/// Where the REST fake announces what it changes: the fake stream's queue.
pub struct PushSink(Arc<StreamInner>);

pub struct State {
    pub orders: Vec<FakeOrder>,
    pub trades: Vec<FakeTrade>,
    next_id: i64,
    /// Create the order, then drop the connection without replying.
    pub drop_reply_after_create: bool,
    /// Refuse the next create as an account without the funds would be.
    pub refuse_create: bool,
    /// Answer the next N requests with HTTP 429.
    pub rate_limit_next: usize,
    /// Answer every private request as a revoked key would.
    pub revoked: bool,
    /// The key may read but not trade.
    pub view_only_key: bool,
    /// The key may withdraw (it should not).
    pub can_withdraw: bool,
    /// The account is a Classic account.
    pub classic_account: bool,
    /// Answer the next create with HTTP 400 and this code, having created nothing.
    pub fail_create: Option<String>,
    /// Find no order by its client id in `order-info`, as a lagging lookup would.
    pub miss_client_lookup: bool,
    /// Refuse every cancel as "order does not exist", whatever the order is.
    pub cancel_refused: bool,
    /// Announce each order the REST calls create, change or cancel on the fake stream.
    pub push_sink: Option<PushSink>,
    /// How far Bitget's clock is ahead of this computer's.
    pub clock_skew_ms: i64,
    /// Refuse a timestamp outside the window. Off by default: the conformance suite drives the
    /// connection with a clock it moves by hand, which this clock does not follow.
    pub enforce_window: bool,
    /// Answer these paths with a success that carries no list at all.
    pub omit_lists: Vec<String>,
    /// Fees are paid in this asset.
    pub fee_coin: String,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            orders: Vec::new(),
            trades: Vec::new(),
            next_id: 0,
            drop_reply_after_create: false,
            refuse_create: false,
            fail_create: None,
            miss_client_lookup: false,
            rate_limit_next: 0,
            revoked: false,
            view_only_key: false,
            can_withdraw: false,
            classic_account: false,
            cancel_refused: false,
            push_sink: None,
            clock_skew_ms: 0,
            enforce_window: false,
            omit_lists: Vec::new(),
            fee_coin: "BTC".to_owned(),
            requests_seen: Vec::new(),
        }
    }
}

pub struct FakeBitget {
    pub server: MockServer,
    pub state: Arc<Mutex<State>>,
}

fn order_json(order: &FakeOrder) -> Value {
    let executed: Decimal = order.executed.parse().unwrap_or_default();
    let price: Decimal = order.price.parse().unwrap_or_default();
    let average = if executed > Decimal::ZERO {
        order.price.clone()
    } else {
        String::new()
    };
    json!({
        "orderId": order.id.to_string(), "clientOid": order.client, "category": "SPOT",
        "symbol": MARKET, "orderType": order.kind, "side": order.side, "price": order.price,
        "qty": order.quantity, "amount": order.amount, "cumExecQty": order.executed,
        "cumExecValue": (executed * price).to_string(), "avgPrice": average,
        "timeInForce": order.tif, "orderStatus": order.status, "cancelReason": "",
        "createdTime": order.created_ms.to_string(), "updatedTime": order.updated_ms.to_string()
    })
}

fn trade_json(trade: &FakeTrade) -> Value {
    json!({
        "execId": trade.id.to_string(), "orderId": trade.order_id.to_string(), "category": "SPOT",
        "symbol": MARKET, "side": trade.side, "execPrice": PRICE, "execQty": trade.quantity,
        "feeDetail": [{"feeCoin": trade.fee_coin, "fee": "0.000001"}], "tradeScope": "maker",
        "createdTime": trade.time_ms.to_string()
    })
}

/// What a conformance scenario calls a status, in Bitget's words.
fn bitget_status(status: &str, filled: &str) -> &'static str {
    match status {
        "FILLED" | "Filled" | "filled" => "filled",
        "CANCELLED" | "CANCELED" | "Cancelled" | "cancelled" => "cancelled",
        _ if filled.parse::<Decimal>().unwrap_or_default() > Decimal::ZERO => "partially_filled",
        _ => "new",
    }
}

fn envelope(status: u16, code: &str, msg: &str, data: &Value) -> Reply {
    Reply::json(
        status,
        json!({"code": code, "msg": msg, "requestTime": SystemClock.now_ms(), "data": data})
            .to_string(),
    )
}

fn success(data: &Value) -> Reply {
    envelope(200, "00000", "success", data)
}

/// A refusal as Bitget answers one: HTTP 400 and a code.
fn refusal(code: &str, msg: &str) -> Reply {
    envelope(400, code, msg, &Value::Null)
}

fn query_of(request: &RecordedRequest) -> Vec<(String, String)> {
    request
        .query()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn value_of<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// Checks the key, the passphrase, the timestamp and the signature as Bitget documents them.
fn authenticate(request: &RecordedRequest, state: &State) -> Option<Reply> {
    if state.revoked || request.header("access-key") != Some(API_KEY) {
        return Some(refusal("40037", "Apikey does not exist"));
    }
    if request.header("access-passphrase") != Some(PASSPHRASE) {
        return Some(refusal("40012", "apikey/password is incorrect"));
    }
    let timestamp = request.header("access-timestamp").unwrap_or_default();
    let server_now = SystemClock.now_ms() + state.clock_skew_ms;
    if state.enforce_window
        && (timestamp.parse::<i64>().unwrap_or(0) - server_now).abs() > WINDOW_MS
    {
        return Some(refusal("40008", "Request timestamp expired"));
    }
    let expected = signer().sign(&BitgetSigner::payload(
        timestamp,
        &request.method,
        request.path(),
        request.query(),
        &request.body,
    ));
    if request.header("access-sign") != Some(&expected) {
        return Some(refusal("40009", "sign signature error"));
    }
    None
}

impl FakeBitget {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let server = MockServer::start(move |request| {
            let mut state = shared.lock().expect("fake state");
            state
                .requests_seen
                .push(format!("{} {}", request.method, request.path()));
            if state.rate_limit_next > 0 {
                state.rate_limit_next -= 1;
                return envelope(429, "429", "Too Many Requests", &Value::Null);
            }
            if !is_public(request.path())
                && let Some(refused) = authenticate(request, &state)
            {
                return refused;
            }
            route(&mut state, request)
        });
        Self { server, state }
    }

    pub fn url(&self) -> &str {
        &self.server.url
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().expect("fake state"))
    }

    /// Changes an order on the exchange (as if it traded or was cancelled) without telling any
    /// stream. Adds a trade when the filled amount grows.
    pub fn set_order(&self, id: &str, status: &str, filled: &str) {
        self.with_state(|state| {
            let index = state
                .orders
                .iter()
                .position(|o| o.id.to_string() == id)
                .expect("a known order");
            let before: Decimal = state.orders[index].executed.parse().unwrap_or_default();
            let after: Decimal = filled.parse().unwrap_or_default();
            state.orders[index].status = bitget_status(status, filled).to_owned();
            state.orders[index].executed = filled.to_owned();
            state.orders[index].updated_ms = SystemClock.now_ms();
            if after > before {
                let trade_id = i64::try_from(state.trades.len()).unwrap_or(0) + 1;
                let trade = FakeTrade {
                    id: trade_id,
                    order_id: state.orders[index].id,
                    side: state.orders[index].side.clone(),
                    quantity: (after - before).to_string(),
                    fee_coin: state.fee_coin.clone(),
                    time_ms: SystemClock.now_ms(),
                };
                state.trades.push(trade);
            }
        });
    }

    pub fn posts_to_create(&self) -> usize {
        self.with_state(|s| {
            s.requests_seen
                .iter()
                .filter(|r| r.as_str() == "POST /api/v3/trade/place-order")
                .count()
        })
    }
}

fn market_row() -> Value {
    json!({
        "symbol": MARKET, "category": "SPOT", "baseCoin": "BTC", "quoteCoin": "USDT",
        "minOrderQty": "0", "maxOrderQty": "0", "pricePrecision": "2", "quantityPrecision": "6",
        "quotePrecision": "8", "minOrderAmount": "1", "maxMarketOrderAmount": "1000000",
        "status": "online", "isReality": "no"
    })
}

fn assets_json(state: &State) -> Value {
    let held: Decimal = state
        .orders
        .iter()
        .filter(|o| o.is_open() && o.side == "buy")
        .map(|o| {
            o.price.parse::<Decimal>().unwrap_or_default()
                * o.quantity.parse::<Decimal>().unwrap_or_default()
        })
        .sum();
    json!({"assets": [
        {"coin": "USDT", "available": (Decimal::from(10_000) - held).to_string(),
         "locked": held.to_string()},
        {"coin": "BTC", "available": "0.5", "locked": "0.1"}
    ]})
}

fn announce(state: &State, id: i64) {
    let Some(sink) = &state.push_sink else {
        return;
    };
    if let Some(order) = state.orders.iter().find(|o| o.id == id) {
        push_orders(&sink.0, &order_json(order));
    }
}

/// One page of `rows` (newest first) from `cursor` on: rows older than the cursor, as many as
/// `limit`, and the smallest id on the page as the next cursor.
fn paged<T>(
    rows: Vec<&T>,
    params: &[(String, String)],
    id: impl Fn(&T) -> i64,
    json: impl Fn(&T) -> Value,
) -> Reply {
    let limit: usize = value_of(params, "limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(100);
    let before: i64 = value_of(params, "cursor")
        .and_then(|c| c.parse().ok())
        .unwrap_or(i64::MAX);
    let mut rows: Vec<&T> = rows.into_iter().filter(|row| id(row) < before).collect();
    rows.sort_by_key(|row| std::cmp::Reverse(id(row)));
    rows.truncate(limit);
    let cursor = rows
        .last()
        .map(|row| id(row).to_string())
        .unwrap_or_default();
    success(&json!({
        "list": rows.iter().map(|row| json(row)).collect::<Vec<_>>(), "cursor": cursor
    }))
}

fn within(params: &[(String, String)], time_ms: i64) -> bool {
    let bound = |name| value_of(params, name).and_then(|t: &str| t.parse::<i64>().ok());
    bound("startTime").is_none_or(|start| time_ms >= start)
        && bound("endTime").is_none_or(|end| time_ms <= end)
}

fn route(state: &mut State, request: &RecordedRequest) -> Reply {
    let method = request.method.as_str();
    let path = request.path();
    let params = query_of(request);
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    if method == "GET" && state.omit_lists.iter().any(|omitted| omitted == path) {
        return success(&json!({}));
    }
    let unknown_market = value_of(&params, "symbol").filter(|symbol| *symbol != MARKET);
    match (method, path) {
        ("GET", "/api/v2/public/time") => success(&json!({
            "serverTime": (SystemClock.now_ms() + state.clock_skew_ms).to_string()
        })),
        ("GET", "/api/v3/account/info") => {
            let mut permissions = vec!["uta_mgt"];
            if !state.view_only_key {
                permissions.push("uta_trade");
            }
            if state.can_withdraw {
                permissions.push("withdraw");
            }
            success(&json!({
                "userId": USER_ID, "permissions": permissions,
                "permType": if state.view_only_key { "read-only" } else { "read-and-write" }
            }))
        }
        ("GET", "/api/v3/account/settings") if state.classic_account => {
            refusal("25245", "The account is not the unified account mode")
        }
        ("GET", "/api/v3/account/settings") => success(&json!({
            "uid": USER_ID, "accountMode": "unified"
        })),
        ("GET", "/api/v3/account/assets") => success(&assets_json(state)),
        ("GET", "/api/v3/account/fee-rate") => success(&json!({
            "makerFeeRate": "0.0008", "takerFeeRate": "0.001"
        })),
        ("GET", "/api/v3/market/instruments" | "/api/v3/market/tickers")
            if unknown_market.is_some() =>
        {
            refusal(
                "25100",
                &format!(
                    "Trading pair {} does not exist",
                    unknown_market.unwrap_or_default()
                ),
            )
        }
        ("GET", "/api/v3/market/instruments") => success(&json!([market_row()])),
        ("GET", "/api/v3/market/tickers") => success(&json!([{
            "symbol": MARKET, "category": "SPOT", "lastPrice": "90000", "bid1Price": "89999.5",
            "ask1Price": "90000.5", "ts": SystemClock.now_ms().to_string()
        }])),
        ("POST", "/api/v3/trade/place-order") => create(state, &body),
        ("POST", "/api/v3/trade/cancel-order") => cancel(state, &body),
        ("POST", "/api/v3/trade/modify-order") => modify(state, &body),
        ("GET", "/api/v3/trade/order-info") => {
            let found = state.orders.iter().find(|o| {
                value_of(&params, "orderId").is_some_and(|id| id == o.id.to_string())
                    || value_of(&params, "clientOid")
                        .is_some_and(|id| id == o.client && !state.miss_client_lookup)
            });
            match found {
                Some(order) => success(&order_json(order)),
                None => refusal("40109", "The data of the order cannot be found"),
            }
        }
        ("GET", "/api/v3/trade/unfilled-orders") => paged(
            state.orders.iter().filter(|o| o.is_open()).collect(),
            &params,
            |o| o.id,
            order_json,
        ),
        ("GET", "/api/v3/trade/history-orders") => paged(
            state
                .orders
                .iter()
                .filter(|o| !o.is_open() && within(&params, o.created_ms))
                .collect(),
            &params,
            |o| o.id,
            order_json,
        ),
        ("GET", "/api/v3/trade/fills") => paged(
            state
                .trades
                .iter()
                .filter(|t| {
                    within(&params, t.time_ms)
                        && value_of(&params, "orderId")
                            .is_none_or(|id| id == t.order_id.to_string())
                })
                .collect(),
            &params,
            |t| t.id,
            trade_json,
        ),
        _ => refusal("40404", "Request URL NOT FOUND"),
    }
}

fn text(body: &Value, name: &str) -> String {
    body.get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn create(state: &mut State, body: &Value) -> Reply {
    if state.refuse_create {
        state.refuse_create = false;
        return refusal("25202", "Insufficient balance");
    }
    if let Some(code) = state.fail_create.take() {
        return refusal(&code, "Server upgrade");
    }
    let client = text(body, "clientOid");
    if client.len() > 32 {
        return refusal("40304", "clientOid length cannot greater than 32");
    }
    if !client.is_empty()
        && state
            .orders
            .iter()
            .any(|o| o.client == client && o.is_open())
    {
        return refusal("25212", "Duplicate clientOid");
    }
    let kind = text(body, "orderType");
    let market_buy = kind == "market" && text(body, "side") == "buy";
    state.next_id += 1;
    let now = SystemClock.now_ms();
    let order = FakeOrder {
        id: FIRST_ORDER + state.next_id,
        client,
        side: text(body, "side"),
        price: text(body, "price"),
        quantity: if market_buy {
            "0".to_owned()
        } else {
            text(body, "qty")
        },
        amount: if market_buy {
            text(body, "qty")
        } else {
            String::new()
        },
        tif: text(body, "timeInForce"),
        kind,
        status: "new".to_owned(),
        executed: "0".to_owned(),
        created_ms: now,
        updated_ms: now,
    };
    let (id, client) = (order.id, order.client.clone());
    state.orders.push(order);
    announce(state, id);
    if state.drop_reply_after_create {
        state.drop_reply_after_create = false;
        return Reply::Drop;
    }
    success(&json!({"orderId": id.to_string(), "clientOid": client}))
}

fn open_order<'a>(state: &'a mut State, body: &Value) -> Option<&'a mut FakeOrder> {
    let id = text(body, "orderId");
    state
        .orders
        .iter_mut()
        .find(|o| o.id.to_string() == id && o.is_open())
}

fn cancel(state: &mut State, body: &Value) -> Reply {
    let missing = || refusal("25204", "Order does not exist");
    if state.cancel_refused {
        return missing();
    }
    let Some(order) = open_order(state, body) else {
        return missing();
    };
    order.status = "cancelled".to_owned();
    order.updated_ms = SystemClock.now_ms();
    let id = order.id;
    announce(state, id);
    success(&json!({"orderId": id.to_string()}))
}

fn modify(state: &mut State, body: &Value) -> Reply {
    let Some(order) = open_order(state, body) else {
        return refusal("25204", "Order does not exist");
    };
    for (name, field) in [("qty", &mut order.quantity), ("price", &mut order.price)] {
        let value = text(body, name);
        if !value.is_empty() {
            *field = value;
        }
    }
    order.updated_ms = SystemClock.now_ms();
    let id = order.id;
    announce(state, id);
    success(&json!({"orderId": id.to_string()}))
}

/// The private WebSocket.
pub struct FakeStream {
    pub url: String,
    inner: Arc<StreamInner>,
    thread: Option<JoinHandle<()>>,
    address: String,
}

struct StreamInner {
    stop: AtomicBool,
    generation: AtomicU64,
    connections: AtomicU64,
    pings: AtomicU64,
    requests: Mutex<Vec<Value>>,
    outbox: Mutex<VecDeque<String>>,
    silent: AtomicBool,
}

fn push_orders(inner: &StreamInner, order: &Value) {
    let mut row = order.clone();
    row["category"] = json!("spot");
    let message = json!({"action": "update", "arg": {"instType": "UTA", "topic": "order"},
        "data": [row], "ts": SystemClock.now_ms()});
    inner
        .outbox
        .lock()
        .expect("outbox")
        .push_back(message.to_string());
}

impl FakeStream {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("address").to_string();
        let inner = Arc::new(StreamInner {
            stop: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            pings: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
            outbox: Mutex::new(VecDeque::new()),
            silent: AtomicBool::new(false),
        });
        let shared = Arc::clone(&inner);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if shared.stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || serve_socket(stream, &shared));
            }
        });
        Self {
            url: format!("ws://{address}/v3/ws/private"),
            inner,
            thread: Some(thread),
            address,
        }
    }

    /// The JSON requests clients sent, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.inner.requests.lock().expect("requests").clone()
    }

    pub fn connections(&self) -> u64 {
        self.inner.connections.load(Ordering::SeqCst)
    }

    /// How many `ping` messages clients sent.
    pub fn pings(&self) -> u64 {
        self.inner.pings.load(Ordering::SeqCst)
    }

    /// Where the REST fake announces its changes.
    pub fn sink(&self) -> PushSink {
        PushSink(Arc::clone(&self.inner))
    }

    /// Closes every open connection (the client should reconnect).
    pub fn drop_connections(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// From now on, say nothing: no answer, no pong.
    pub fn go_silent(&self, silent: bool) {
        self.inner.silent.store(silent, Ordering::SeqCst);
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(&self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The answer to one request of the stream, and whether it logged the client in.
fn stream_answer(request: &Value) -> (Value, bool) {
    let arg = &request["args"][0];
    match request["op"].as_str() {
        Some("login") => {
            let timestamp = arg["timestamp"].as_str().unwrap_or_default();
            let expected = signer().sign(&format!("{timestamp}GET/user/verify"));
            if arg["apiKey"] == API_KEY
                && arg["passphrase"] == PASSPHRASE
                && arg["sign"] == expected.as_str()
            {
                (json!({"event": "login", "code": "0", "msg": ""}), true)
            } else {
                (
                    json!({"event": "error", "code": "30005", "msg": "error"}),
                    false,
                )
            }
        }
        _ => (json!({"event": "subscribe", "arg": arg}), false),
    }
}

fn serve_socket(stream: std::net::TcpStream, inner: &StreamInner) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    inner.connections.fetch_add(1, Ordering::SeqCst);
    let generation = inner.generation.load(Ordering::SeqCst);
    let (mut logged_in, mut subscribed) = (false, false);
    let started = Instant::now();
    loop {
        if inner.stop.load(Ordering::SeqCst)
            || inner.generation.load(Ordering::SeqCst) != generation
            // A test that forgot to stop its stream does not keep a thread for ever.
            || started.elapsed() > Duration::from_secs(300)
        {
            let _ = socket.close(None);
            let _ = socket.flush();
            return;
        }
        let silent = inner.silent.load(Ordering::SeqCst);
        let reply = match socket.read() {
            Ok(tungstenite::Message::Text(text)) if text.as_str() == "ping" => {
                inner.pings.fetch_add(1, Ordering::SeqCst);
                Some("pong".to_owned())
            }
            Ok(tungstenite::Message::Text(text)) => serde_json::from_str::<Value>(text.as_str())
                .ok()
                .map(|request| {
                    inner
                        .requests
                        .lock()
                        .expect("requests")
                        .push(request.clone());
                    let (answer, accepted) = stream_answer(&request);
                    logged_in |= accepted;
                    subscribed |= logged_in && request["op"] == "subscribe";
                    answer.to_string()
                }),
            Ok(tungstenite::Message::Close(_)) => return,
            Ok(_) => None,
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(_) => return,
        };
        if silent {
            continue;
        }
        if let Some(reply) = reply
            && socket.send(tungstenite::Message::text(reply)).is_err()
        {
            return;
        }
        if subscribed {
            let next = inner.outbox.lock().expect("outbox").pop_front();
            if let Some(text) = next
                && socket.send(tungstenite::Message::text(text)).is_err()
            {
                return;
            }
        }
    }
}

/// The fake REST API and stream together, as the conformance suite drives them.
pub struct BitgetExchange {
    pub rest: FakeBitget,
    pub stream: FakeStream,
}

impl BitgetExchange {
    pub fn start() -> Self {
        Self {
            rest: FakeBitget::start(),
            stream: FakeStream::start(),
        }
    }

    /// From now on the REST fake announces every order it creates, changes or cancels on the
    /// stream, as Bitget does. Off by default: the conformance suite announces by hand.
    pub fn announce_rest_changes(&self) {
        let sink = self.stream.sink();
        self.rest.with_state(|s| s.push_sink = Some(sink));
    }

    fn announce(&self, id: &str, status: &str, filled: &str) {
        let mut order = self
            .rest
            .with_state(|s| s.orders.iter().find(|o| o.id.to_string() == id).cloned())
            .expect("a known order");
        order.status = bitget_status(status, filled).to_owned();
        order.executed = filled.to_owned();
        order.updated_ms = SystemClock.now_ms();
        push_orders(&self.stream.inner, &order_json(&order));
    }
}

impl crate::testing::conformance::Exchange for BitgetExchange {
    fn broker(&self) -> &'static dyn crate::adapter::Broker {
        &super::Bitget
    }

    fn credentials(&self) -> Credentials {
        credentials()
    }

    fn account(&self) -> crate::model::types::AccountId {
        crate::model::types::AccountId::new(USER_ID)
    }

    fn env(&self, clock: Arc<dyn Clock>) -> crate::adapter::Env {
        crate::adapter::Env::default()
            .with_clock(clock)
            .with_loopback_base_url(self.rest.url())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_stream_timing(crate::adapter::StreamTiming::fast())
            .with_request_gap(Duration::from_millis(2))
    }

    fn draft(&self) -> crate::model::types::OrderDraft {
        use crate::model::types::{OrderDraft, OrderKind, ProductId, Side, TimeInForce};
        OrderDraft {
            product: ProductId::new(MARKET),
            side: Side::Buy,
            kind: OrderKind::Limit {
                base_size: "0.001".parse().expect("decimal"),
                price: PRICE.parse().expect("decimal"),
                tif: TimeInForce::GoodTilCancelled,
                post_only: false,
            },
        }
    }

    fn off_increment_draft(&self) -> crate::model::types::OrderDraft {
        use crate::model::types::OrderKind;
        let mut draft = self.draft();
        if let OrderKind::Limit { price, .. } = &mut draft.kind {
            *price = "90000.005".parse().expect("decimal");
        }
        draft
    }

    fn lose_next_order_reply(&self) {
        self.rest.with_state(|s| s.drop_reply_after_create = true);
    }

    fn refuse_next_order(&self) {
        self.rest.with_state(|s| s.refuse_create = true);
    }

    fn orders_created(&self) -> usize {
        self.rest.with_state(|s| s.orders.len())
    }

    fn order_posts(&self) -> usize {
        self.rest.posts_to_create()
    }

    fn order_ids(&self) -> Vec<String> {
        self.rest
            .with_state(|s| s.orders.iter().map(|o| o.id.to_string()).collect())
    }

    fn change_order(&self, id: &str, status: &str, filled: &str, announce: bool) {
        self.rest.set_order(id, status, filled);
        if announce {
            self.announce(id, status, filled);
        }
    }

    fn announce_again(&self, id: &str, status: &str, filled: &str) {
        self.announce(id, status, filled);
    }

    fn cancel_will_fail_because_filled(&self) {
        self.rest.with_state(|s| s.cancel_refused = true);
    }

    fn drop_stream(&self) {
        self.stream.drop_connections();
    }

    fn stream_connections(&self) -> u64 {
        self.stream.connections()
    }

    fn revoke_key(&self) {
        self.rest.with_state(|s| s.revoked = true);
    }

    fn rate_limit_next(&self, requests: usize) {
        self.rest.with_state(|s| s.rate_limit_next = requests);
    }
}
